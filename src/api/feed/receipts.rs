//! Receipt sidecars are keyed by the answer, not by the publisher's current card.
use super::*;
use crate::api::schema::{FeedReceipt, FeedReceiptStatus, FeedState};

const OVERDUE_SECS: i64 = 15 * 60;
const TEXT_MAX: usize = 8 * 1024;
const BY_MAX: usize = 256;

pub(super) struct ManagedAnswer {
    pub(super) id: String,
    at: i64,
}

impl ManagedAnswer {
    pub(super) fn parse(reply: &str) -> Option<Self> {
        let value: serde_json::Value = serde_json::from_str(reply).ok()?;
        if value["receipt_required"].as_bool() != Some(true) {
            return None;
        }
        let id = value["answer"].as_str()?;
        let (at, random) = id.rsplit_once('-')?;
        if random.len() != 16 || !random.bytes().all(|byte| byte.is_ascii_hexdigit()) {
            return None;
        }
        Some(Self {
            id: id.to_owned(),
            at: at.parse().ok()?,
        })
    }

    fn overdue(&self, now: OffsetDateTime) -> bool {
        now.unix_timestamp().saturating_sub(self.at) >= OVERDUE_SECS
    }
}

pub(super) fn path(source: &Path, id: &str, answer: &str, suffix: &str) -> PathBuf {
    source
        .join(STATE_DIR)
        .join(format!("{answer}@{id}{suffix}"))
}

fn read_receipt(source: &Path, id: &str, answer: &str) -> Option<FeedReceipt> {
    let receipt: FeedReceipt =
        serde_json::from_str(&read_capped(&path(source, id, answer, ".receipt")).ok()?).ok()?;
    if !valid(&receipt.text, TEXT_MAX) || !valid(&receipt.by, BY_MAX) {
        return None;
    }
    parse_stamp(&receipt.at)?;
    Some(receipt)
}

fn parse_stamp(at: &str) -> Option<i64> {
    Some(OffsetDateTime::parse(at, &Rfc3339).ok()?.unix_timestamp())
}

pub(super) fn source_lock(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(".answers.lock")
}

/// Decorates a card before its kept key is rewritten for the public listing.
pub(super) fn decorate(source: &Path, card: &mut FeedCardInfo, now: OffsetDateTime) {
    card.state = match card.reply.as_deref() {
        Some(reply) => {
            let Some(answer) = ManagedAnswer::parse(reply) else {
                card.state = FeedState::LegacyAnswered;
                return;
            };
            card.receipt = read_receipt(source, &card.id, &answer.id);
            card.delivery_error =
                read_capped(&path(source, &card.id, &answer.id, ".delivery")).ok();
            match card.receipt.as_ref().map(|receipt| receipt.status) {
                Some(FeedReceiptStatus::Done) => FeedState::Done,
                Some(FeedReceiptStatus::Failed) => FeedState::Failed,
                None if answer.overdue(now) => FeedState::Overdue,
                None => FeedState::AnsweredWaiting,
            }
        }
        None if waiting(card, now).is_some() => FeedState::Unanswered,
        None if card
            .card
            .as_deref()
            .and_then(|raw| serde_json::from_str::<Card>(raw).ok())
            .is_some_and(|card| card.expired(now)) =>
        {
            FeedState::Expired
        }
        None => FeedState::Informational,
    };
}

pub(super) fn old(card: &FeedCardInfo, oldest: i64) -> bool {
    match card.state {
        FeedState::Done => card
            .receipt
            .as_ref()
            .and_then(|receipt| parse_stamp(&receipt.at)),
        FeedState::LegacyAnswered => card.reply.as_deref().and_then(answered_at),
        _ => None,
    }
    .is_some_and(|at| at <= oldest)
}

pub(super) fn active(state: FeedState) -> bool {
    matches!(
        state,
        FeedState::AnsweredWaiting | FeedState::Overdue | FeedState::Failed
    )
}

/// Delete finished snapshots on the next answer in this source. Keep a done receipt
/// while the live reply still refers to it, otherwise that reply would look open again.
pub(super) fn prune(source: &Path, now: OffsetDateTime) {
    let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
    for (answer, id) in kept_replies(source) {
        if answer_time(&answer).is_none_or(|at| at > oldest) {
            continue;
        }
        let reply = read_capped(&path(source, &id, &answer, REPLY_SUFFIX)).ok();
        let is_managed = reply.as_deref().and_then(ManagedAnswer::parse).is_some();
        if is_managed
            && !read_receipt(source, &id, &answer).is_some_and(|receipt| {
                receipt.status == FeedReceiptStatus::Done
                    && parse_stamp(&receipt.at).is_some_and(|at| at <= oldest)
            })
        {
            continue;
        }
        if is_managed
            && read_capped(&source.join(format!("{id}{REPLY_SUFFIX}")))
                .ok()
                .as_deref()
                .and_then(answer_of)
                .as_deref()
                == Some(answer.as_str())
        {
            continue;
        }
        for suffix in [".json", REPLY_SUFFIX, ".receipt", ".delivery", ".overdue"] {
            let _ = std::fs::remove_file(path(source, &id, &answer, suffix));
        }
    }
    // Uncommitted stages have no final reply and should not accumulate forever.
    let kept = source.join(STATE_DIR);
    for file in names(&kept) {
        let Some(key) = file.strip_suffix(".reply.json.staged") else {
            continue;
        };
        let Some((answer, id)) = key.split_once('@') else {
            continue;
        };
        if answer_time(answer).is_some_and(|at| at <= oldest) {
            let _ = std::fs::remove_file(kept.join(&file));
            let _ = std::fs::remove_file(path(source, id, answer, ".json"));
        }
    }
}

/// Only the filenames here. The ticker usually needs neither the card nor its reply.
pub(super) fn kept_replies(source: &Path) -> impl Iterator<Item = (String, String)> {
    names(&source.join(STATE_DIR))
        .into_iter()
        .filter_map(|file| {
            let (answer, id) = file.strip_suffix(REPLY_SUFFIX)?.split_once('@')?;
            answer_time(answer)?;
            Some((answer.to_owned(), id.to_owned()))
        })
}

fn valid(value: &str, max: usize) -> bool {
    !value.trim().is_empty() && value.len() <= max
}

pub(crate) fn record(
    dir: &Path,
    reference: &str,
    answer: &str,
    status: FeedReceiptStatus,
    text: &str,
    by: &str,
    now: OffsetDateTime,
) -> Result<FeedReceipt, ErrorBody> {
    let (source, id) = reference
        .split_once('/')
        .filter(|(source, id)| is_name(source) && is_name(id) && !id.ends_with(".reply"))
        .ok_or_else(|| error("invalid_params", "card must be SOURCE/ID"))?;
    if !is_name(answer) || !valid(text, TEXT_MAX) || !valid(by, BY_MAX) {
        return Err(error(
            "invalid_params",
            "answer, nonempty text (up to 8 KiB) and by (up to 256 bytes) are required",
        ));
    }
    let source = dir.join(source);
    if !source.join(STATE_DIR).is_dir() {
        return Err(error(
            "feed_answer_not_found",
            "no kept answer matches the card and token",
        ));
    }
    with_lock(&source_lock(&source), || {
        let is_answer = read_capped(&path(&source, id, answer, REPLY_SUFFIX))
            .ok()
            .and_then(|raw| ManagedAnswer::parse(&raw))
            .is_some_and(|recorded| recorded.id == answer);
        if !is_answer {
            return Ok(Err(error(
                "feed_answer_not_found",
                "no kept answer matches the card and token",
            )));
        }
        let receipt = FeedReceipt {
            status,
            text: text.trim().to_owned(),
            by: by.trim().to_owned(),
            at: stamp(now),
        };
        if let Some(previous) = read_receipt(&source, id, answer) {
            if previous.status == status
                && previous.text == receipt.text
                && previous.by == receipt.by
            {
                return Ok(Ok(previous));
            }
            if previous.status == FeedReceiptStatus::Done {
                return Ok(Err(error(
                    "feed_already_done",
                    "the answer already has a done receipt",
                )));
            }
        }
        write_private(
            &path(&source, id, answer, ".receipt"),
            &serde_json::to_vec(&receipt)?,
        )?;
        Ok(Ok(receipt))
    })
    .map_err(|err| error("feed_write_failed", err.to_string()))?
}

pub(super) fn note_delivery_error(source: &Path, id: &str, answer: &str, text: &str) {
    if let Err(err) = with_lock(&source_lock(source), || {
        write_private(&path(source, id, answer, ".delivery"), text.as_bytes())
    }) {
        tracing::warn!(error = %err, "feed: couldn't keep answer delivery error");
    }
}

/// Claims each alert at most once across ticks, sessions and restarts. The state is
/// checked again under the receipt lock before claiming, not when scanning candidates.
pub(crate) fn claim_overdue(dir: &Path, now: OffsetDateTime) -> Vec<NewCard> {
    let mut claimed = Vec::new();
    for source in names(dir) {
        let source_dir = dir.join(&source);
        for (answer, id) in kept_replies(&source_dir) {
            let marker = path(&source_dir, &id, &answer, ".overdue");
            if answer_time(&answer)
                .is_none_or(|at| now.unix_timestamp().saturating_sub(at) < OVERDUE_SECS)
                || marker.exists()
                || read_receipt(&source_dir, &id, &answer).is_some()
            {
                continue;
            }
            let result = with_lock(&source_lock(&source_dir), || {
                let overdue = read_capped(&path(&source_dir, &id, &answer, REPLY_SUFFIX))
                    .ok()
                    .as_deref()
                    .and_then(ManagedAnswer::parse)
                    .is_some_and(|reply| reply.id == answer && reply.overdue(now));
                if !overdue || read_receipt(&source_dir, &id, &answer).is_some() {
                    return Ok(false);
                }
                match create_private(&marker, b"") {
                    Ok(()) => Ok(true),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(false),
                    Err(err) => Err(err),
                }
            });
            match result {
                Ok(true) => {
                    let has_live_reply =
                        read_capped(&source_dir.join(format!("{id}{REPLY_SUFFIX}")))
                            .ok()
                            .as_deref()
                            .and_then(answer_of)
                            .as_deref()
                            == Some(answer.as_str());
                    let body = read_capped(&path(&source_dir, &id, &answer, ".json"))
                        .ok()
                        .and_then(|raw| serde_json::from_str::<Card>(&raw).ok())
                        .map_or_else(String::new, |card| card.title.chars().take(200).collect());
                    let id = if has_live_reply {
                        id
                    } else {
                        format!("{id}/{answer}")
                    };
                    claimed.push(NewCard {
                        source: source.clone(),
                        id,
                        title: "你的回复 15 分钟没人执行".to_owned(),
                        body,
                        urgent: false,
                        overdue_answer: Some(answer),
                    });
                }
                Ok(false) => {}
                Err(err) => {
                    tracing::warn!(error = %err, "feed: couldn't claim the overdue reply alert")
                }
            }
        }
    }
    claimed
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const CARD: &str = r#"{"title":"Ship?","actions":[{"id":"yes","label":"Yes"}]}"#;

    struct TestDir(PathBuf);

    impl TestDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(crate::persist::gram::new_id());
            std::fs::create_dir(&path).unwrap();
            Self(path)
        }
    }

    impl Drop for TestDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn now() -> OffsetDateTime {
        OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
    }

    fn answer(dir: &Path, source: &str, id: &str, at: OffsetDateTime) -> String {
        act(
            dir,
            &FeedActParams {
                source: source.into(),
                id: id.into(),
                action: Some("yes".into()),
                text: None,
            },
            HANDLER_TIMEOUT,
            at,
        )
        .unwrap();
        let reply = waited_reply(dir, source, id).unwrap();
        assert_eq!(reply["receipt_required"], true);
        reply["answer"].as_str().unwrap().to_owned()
    }

    #[test]
    fn receipt_states_outlive_publisher_cleanup_and_close_only_with_done() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("morning-brief");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let view = |at| list(dir, at).remove(0);
        assert_eq!(view(now()).state, FeedState::Unanswered);
        assert_eq!(pending_count(dir, now()), 1);
        let token = answer(dir, "morning-brief", "q", now());
        assert_eq!(view(now()).state, FeedState::AnsweredWaiting);
        assert_eq!(pending_count(dir, now()), 0);
        std::fs::remove_file(source.join("q.json")).unwrap();
        std::fs::remove_file(source.join("q.reply.json")).unwrap();

        let threshold = now() + Duration::from_secs(900);
        assert_eq!(
            view(threshold - Duration::from_secs(1)).state,
            FeedState::AnsweredWaiting
        );
        let overdue = view(threshold);
        assert_eq!(overdue.id, format!("q/{token}"));
        assert_eq!(overdue.state, FeedState::Overdue);
        assert!(overdue.read);
        assert_eq!(
            waited_reply(dir, "morning-brief", "q").unwrap()["answer"],
            token
        );

        let much_later = threshold + ANSWERED_KEEP;
        assert_eq!(view(much_later).state, FeedState::Overdue);
        let record_at =
            |status, text, at| record(dir, "morning-brief/q", &token, status, text, "worker", at);
        let failed =
            record_at(FeedReceiptStatus::Failed, "Broker unavailable", much_later).unwrap();
        assert_eq!(view(much_later).state, FeedState::Failed);
        assert_eq!(view(much_later).receipt, Some(failed.clone()));
        assert_eq!(
            failed,
            record_at(
                FeedReceiptStatus::Failed,
                "Broker unavailable",
                much_later + Duration::from_secs(1)
            )
            .unwrap()
        );
        assert!(claim_overdue(dir, much_later).is_empty());

        let done = record_at(
            FeedReceiptStatus::Done,
            "Placed, reference test-1",
            much_later,
        )
        .unwrap();
        assert_eq!(view(much_later).state, FeedState::Done);
        assert_eq!(view(much_later).receipt, Some(done));
        assert_eq!(
            record_at(FeedReceiptStatus::Failed, "Never mind", much_later)
                .unwrap_err()
                .code,
            "feed_already_done"
        );
        assert_eq!(
            view(much_later + ANSWERED_KEEP - Duration::from_secs(1)).state,
            FeedState::Done
        );
        assert!(list(dir, much_later + ANSWERED_KEEP).is_empty());
    }

    #[test]
    fn receipt_requires_nonempty_evidence_and_the_exact_answer_when_an_id_is_reused() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("fleet");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let first = answer(dir, "fleet", "q", now());
        std::fs::remove_file(source.join("q.reply.json")).unwrap();
        let second = answer(dir, "fleet", "q", now());
        let apply = |reference, answer, text| {
            record(
                dir,
                reference,
                answer,
                FeedReceiptStatus::Done,
                text,
                "worker",
                now(),
            )
        };
        assert_eq!(
            apply("fleet/q", &first, "  ").unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            apply("../q", &first, "done").unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            apply("fleet/q", "../other", "done").unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            apply("fleet/other", &first, "done").unwrap_err().code,
            "feed_answer_not_found"
        );
        apply("fleet/q", &first, "Only the first").unwrap();
        let cards = list(dir, now());
        let current = cards.iter().find(|card| card.id == "q").unwrap();
        assert_eq!(current.state, FeedState::AnsweredWaiting);
        assert_eq!(answer_of(current.reply.as_deref().unwrap()), Some(second));
        assert_eq!(
            cards
                .iter()
                .find(|card| card.id == format!("q/{first}"))
                .unwrap()
                .state,
            FeedState::Done
        );
    }

    #[test]
    fn one_overdue_claim_across_tickers_and_no_alert_for_legacy_expired_or_completed() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("seeding");
        std::fs::create_dir(&source).unwrap();
        for id in ["waiting", "done", "failed", "legacy"] {
            std::fs::write(source.join(format!("{id}.json")), CARD).unwrap();
        }
        let first = answer(dir, "seeding", "waiting", now());
        for (id, status) in [
            ("done", FeedReceiptStatus::Done),
            ("failed", FeedReceiptStatus::Failed),
        ] {
            let token = answer(dir, "seeding", id, now());
            record(
                dir,
                &format!("seeding/{id}"),
                &token,
                status,
                "Observed outcome",
                "judge",
                now(),
            )
            .unwrap();
        }
        std::fs::write(
            source.join("legacy.reply.json"),
            json!({
                "action": "yes", "at": stamp(now()), "answer": answer_id(now())
            })
            .to_string(),
        )
        .unwrap();
        std::fs::write(
            source.join("expired.json"),
            json!({
                "title": "Deadline", "input": "Yes?", "expires": stamp(now())
            })
            .to_string(),
        )
        .unwrap();
        assert_eq!(pending_count(dir, now()), 0);
        assert!(list(dir, now())
            .iter()
            .any(|card| card.state == FeedState::LegacyAnswered));
        assert!(list(dir, now())
            .iter()
            .any(|card| card.state == FeedState::Expired));
        assert!(claim_overdue(dir, now() + Duration::from_secs(899)).is_empty());
        std::fs::remove_file(source.join("waiting.reply.json")).unwrap();
        std::fs::remove_file(source.join("waiting.json")).unwrap();
        let threshold = now() + Duration::from_secs(900);
        let alerts = std::thread::scope(|scope| {
            let second = scope.spawn(|| claim_overdue(dir, threshold));
            let mut first = claim_overdue(dir, threshold);
            first.extend(second.join().unwrap());
            first
        });
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].id, format!("waiting/{first}"));
        assert_eq!(alerts[0].overdue_answer.as_deref(), Some(first.as_str()));
        assert!(claim_overdue(dir, threshold + Duration::from_secs(20)).is_empty());
        assert!(list(dir, threshold)
            .iter()
            .any(|card| card.state == FeedState::Overdue));
    }

    #[test]
    fn done_live_card_does_not_reopen_after_prune() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("agents");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let token = answer(dir, "agents", "q", now());
        record(
            dir,
            "agents/q",
            &token,
            FeedReceiptStatus::Done,
            "done",
            "worker",
            now(),
        )
        .unwrap();
        let later = now() + ANSWERED_KEEP;
        prune(&source, later);
        assert!(list(dir, later).is_empty());
        assert!(claim_overdue(dir, later).is_empty());
        assert_eq!(pending_count(dir, later), 0);
        assert!(path(&source, "q", &token, ".receipt").is_file());
    }
}
