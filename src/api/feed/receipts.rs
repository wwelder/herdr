//! The legacy answer-history pruner does not enter this managed store.
use super::*;
use crate::api::schema::{FeedReceipt, FeedReceiptStatus, FeedState};
use serde::Serialize;

const STORE: &str = "receipts";
const OVERDUE_SECS: i64 = 15 * 60;
const TEXT_MAX: usize = 8 * 1024;
const BY_MAX: usize = 256;

#[derive(Serialize, Deserialize)]
pub(super) struct Saved {
    pub(super) source: String,
    id: String,
    answer: String,
    /// Orders reissued IDs even when two answers have the same displayed timestamp.
    sequence: u64,
    generation: Option<String>,
    mirror: bool,
    pub(super) modified: SystemTime,
    card: String,
    reply: String,
}

impl Saved {
    fn overdue(&self, now: OffsetDateTime) -> bool {
        answer_time(&self.answer)
            .is_some_and(|at| now.unix_timestamp().saturating_sub(at) >= OVERDUE_SECS)
    }

    pub(super) fn info(
        &self,
        dir: &Path,
        now: OffsetDateTime,
        oldest: i64,
    ) -> Option<FeedCardInfo> {
        let source = dir.join(&self.source);
        let receipt = read_receipt(&source, &self.id, &self.answer);
        let state = match receipt.as_ref().map(|receipt| receipt.status) {
            Some(FeedReceiptStatus::Done) => {
                if receipt
                    .as_ref()
                    .and_then(|receipt| parse_stamp(&receipt.at))
                    .is_some_and(|at| at <= oldest)
                {
                    return None;
                }
                FeedState::Done
            }
            Some(FeedReceiptStatus::Failed) => FeedState::Failed,
            None if self.overdue(now) => FeedState::Overdue,
            None => FeedState::AnsweredWaiting,
        };
        Some(FeedCardInfo {
            source: self.source.clone(),
            id: format!("{}/{}", self.id, self.answer),
            card: Some(self.card.clone()),
            reply: Some(self.reply.clone()),
            error: None,
            read: true,
            state,
            receipt,
            delivery_error: read_capped(&path(&source, &self.id, &self.answer, ".delivery"))
                .ok()
                .or_else(|| {
                    (self.mirror
                        && !path(&source, &self.id, &self.answer, ".handoff").exists()
                        && active(state))
                    .then(|| "Answer saved; delivery is pending reconciliation.".to_owned())
                }),
        })
    }
}

pub(super) fn mode_enabled(source: &Path) -> bool {
    source.join(".receipt-mode").is_file()
}

pub(super) fn waiting_dir(source: &Path) -> PathBuf {
    store(source).join("questions")
}

pub(super) fn create_waiting_dir(source: &Path) -> std::io::Result<PathBuf> {
    private_dir(&source.join(STATE_DIR))?;
    private_dir(&store(source))?;
    let waiting = waiting_dir(source);
    private_dir(&waiting)?;
    Ok(waiting)
}

fn generation(raw: &str) -> Option<Option<String>> {
    Some(serde_json::from_str::<Card>(raw).ok()?.receipt_generation)
}

fn store(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(STORE)
}

fn path(source: &Path, id: &str, answer: &str, suffix: &str) -> PathBuf {
    store(source).join(format!("{answer}@{id}{suffix}"))
}

fn with_store_lock<T>(source: &Path, f: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    with_lock(&store(source).join(".lock"), f)
}

fn read_saved(source: &Path, source_name: &str, id: &str, answer: &str) -> Option<Saved> {
    let value: Saved =
        serde_json::from_slice(&std::fs::read(path(source, id, answer, ".json")).ok()?).ok()?;
    (value.source == source_name
        && value.id == id
        && value.answer == answer
        && answer_of(&value.reply).as_deref() == Some(answer))
    .then_some(value)
}

fn saved_keys(source: &Path) -> impl Iterator<Item = (String, String)> {
    names(&store(source)).into_iter().filter_map(|file| {
        let (answer, id) = file.strip_suffix(".json")?.split_once('@')?;
        answer_time(answer)?;
        Some((answer.to_owned(), id.to_owned()))
    })
}

fn saved_in<'a>(source: &'a Path, source_name: &'a str) -> impl Iterator<Item = Saved> + 'a {
    saved_keys(source).filter_map(move |(answer, id)| read_saved(source, source_name, &id, &answer))
}

pub(super) fn all(dir: &Path) -> Vec<Saved> {
    names(dir)
        .into_iter()
        .flat_map(|source| saved_in(&dir.join(&source), &source).collect::<Vec<_>>())
        .collect()
}

/// Only an explicit generation change can reopen a reused raw card ID.
pub(super) fn covered(saved: &[Saved], card: &FeedCardInfo) -> bool {
    let token = card.reply.as_deref().and_then(answer_of);
    let generation = card.card.as_deref().and_then(generation);
    saved.iter().any(|saved| {
        saved.source == card.source
            && saved.id == card.id
            && (token.as_deref() == Some(saved.answer.as_str())
                || generation.as_ref() == Some(&saved.generation))
    })
}

pub(super) fn lookup(dir: &Path, source: &str, id: &str) -> Option<serde_json::Value> {
    if !is_name(source) || !is_name(id) {
        return None;
    }
    let source_dir = dir.join(source);
    let live_path = source_dir.join(format!("{id}.json"));
    let live_generation = if live_path.exists() {
        Some(generation(&read_capped(&live_path).ok()?)?)
    } else {
        None
    };
    saved_for(&source_dir, source, id)
        .filter(|saved| {
            live_generation
                .as_ref()
                .is_none_or(|current| current == &saved.generation)
        })
        .max_by_key(|saved| saved.sequence)
        .and_then(|saved| serde_json::from_str(&saved.reply).ok())
}

/// A previously managed generation stays answered if the rollout marker is removed.
pub(super) fn already_committed(source: &Path, id: &str, generation: Option<&str>) -> bool {
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    saved_for(source, source_name, id).any(|saved| saved.generation.as_deref() == generation)
}

fn saved_for<'a>(
    source: &'a Path,
    source_name: &'a str,
    id: &'a str,
) -> impl Iterator<Item = Saved> + 'a {
    saved_keys(source)
        .filter(move |(_, saved_id)| saved_id == id)
        .filter_map(move |(answer, id)| read_saved(source, source_name, &id, &answer))
}

/// Commit one file atomically before presenting the answer to any poller or hook.
/// There is no automatic redelivery if the mirror or delivery is interrupted: a
/// consumer may already have run. The authoritative reply remains retrievable.
pub(super) fn commit(
    source: &Path,
    id: &str,
    card: &str,
    answer: &str,
    reply: &[u8],
    now: OffsetDateTime,
    mirror: bool,
) -> Result<Option<String>, ErrorBody> {
    let card_path = if mirror {
        source.to_path_buf()
    } else {
        waiting_dir(source)
    }
    .join(format!("{id}.json"));
    let reply_path = source.join(format!("{id}{REPLY_SUFFIX}"));
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let Some(generation) = generation(card) else {
        return Err(error("feed_card_invalid", "could not read card generation"));
    };
    private_dir(&source.join(STATE_DIR))
        .and_then(|()| private_dir(&store(source)))
        .map_err(|err| error("feed_write_failed", err.to_string()))?;
    with_store_lock(source, || {
        let modified = std::fs::metadata(&card_path)?.modified()?;
        if (mirror && reply_path.try_exists()?)
            || already_committed(source, id, generation.as_deref())
        {
            return Ok(Err(error(
                "feed_already_answered",
                "this card was already answered",
            )));
        }
        if !read_capped(&card_path).is_ok_and(|text| text == card) {
            return Ok(Err(error(
                "feed_card_changed",
                "the card changed before the answer was saved",
            )));
        }
        prune(source, source_name, now);
        let record = Saved {
            source: source_name.to_owned(),
            id: id.to_owned(),
            answer: answer.to_owned(),
            generation,
            mirror,
            sequence: saved_for(source, source_name, id)
                .map(|saved| saved.sequence)
                .max()
                .unwrap_or(0)
                .saturating_add(1),
            modified,
            card: card.to_owned(),
            reply: String::from_utf8_lossy(reply).into_owned(),
        };
        write_private(
            &path(source, id, answer, ".json"),
            &serde_json::to_vec(&record)?,
        )?;
        if !mirror {
            // A committed record remains readable if an interruption leaves this input in place.
            let _ = std::fs::remove_file(&card_path);
            return Ok(Ok(None));
        }
        if let Err(err) = publish_mirror(source, id, answer, reply) {
            if err.code == "feed_already_answered" {
                // A legacy server raced us and its mirror won.
                std::fs::remove_file(path(source, id, answer, ".json"))?;
                return Ok(Err(err));
            }
            let message = format!("Answer saved; mirror delivery is pending: {}", err.message);
            let _ = write_private(&path(source, id, answer, ".delivery"), message.as_bytes());
            return Ok(Ok(Some(message)));
        }
        Ok(Ok(None))
    })
    .map_err(|err| error("feed_write_failed", err.to_string()))?
}

fn publish_mirror(source: &Path, id: &str, answer: &str, reply: &[u8]) -> Result<(), ErrorBody> {
    let handoff = path(source, id, answer, ".handoff");
    write_private(&handoff, b"started")
        .map_err(|err| error("feed_write_failed", err.to_string()))?;
    let result = write_once(&source.join(format!("{id}{REPLY_SUFFIX}")), reply);
    if result.is_err() {
        // A returned write error means no publication by this attempt. A killed process
        // cannot make that assertion, and deliberately leaves the at-risk marker.
        let _ = std::fs::remove_file(&handoff);
    }
    result
}

/// Explicitly resume a poller's mirror. Never repeat a hook or pane prompt automatically.
/// The caller must reconcile an ambiguous interruption before allowing a second attempt.
pub(crate) fn recover(
    dir: &Path,
    reference: &str,
    answer: &str,
    confirmed: bool,
) -> Result<(), ErrorBody> {
    let (source, id) = reference
        .split_once('/')
        .filter(|(source, id)| is_name(source) && is_name(id))
        .ok_or_else(|| error("invalid_params", "card must be SOURCE/ID"))?;
    if !is_name(answer) {
        return Err(error("invalid_params", "an exact answer token is required"));
    }
    let source_dir = dir.join(source);
    let missing = || {
        error(
            "feed_answer_not_found",
            "no managed answer matches the card and token",
        )
    };
    if !store(&source_dir).is_dir() {
        return Err(missing());
    }
    with_store_lock(&source_dir, || {
        let Some(saved) = read_saved(&source_dir, source, id, answer) else {
            return Ok(Err(missing()));
        };
        if !saved.mirror
            || read_receipt(&source_dir, id, answer)
                .is_some_and(|receipt| receipt.status == FeedReceiptStatus::Done)
        {
            return Ok(Err(error(
                "feed_recovery_unavailable",
                "this answer is not awaiting a live reply mirror",
            )));
        }
        let live = source_dir.join(format!("{id}.json"));
        if read_capped(&live).ok().as_deref().and_then(generation) != Some(saved.generation) {
            return Ok(Err(error(
                "feed_card_changed",
                "the original live card generation is no longer present",
            )));
        }
        let reply_path = source_dir.join(format!("{id}{REPLY_SUFFIX}"));
        if reply_path.try_exists()? {
            let same = std::fs::read_to_string(reply_path)
                .ok()
                .as_deref()
                .and_then(answer_of)
                .as_deref()
                == Some(answer);
            return Ok(if same {
                Ok(())
            } else {
                Err(error(
                    "feed_already_answered",
                    "a different live reply already exists",
                ))
            });
        }
        if path(&source_dir, id, answer, ".handoff").exists() && !confirmed {
            return Ok(Err(error(
                "feed_delivery_uncertain",
                "verify the asker did not already execute the answer before requesting redelivery",
            )));
        }
        let result = publish_mirror(&source_dir, id, answer, saved.reply.as_bytes());
        if result.is_ok() {
            let _ = std::fs::remove_file(path(&source_dir, id, answer, ".delivery"));
        }
        Ok(result)
    })
    .map_err(|err| error("feed_write_failed", err.to_string()))?
}

fn parse_stamp(at: &str) -> Option<i64> {
    Some(OffsetDateTime::parse(at, &Rfc3339).ok()?.unix_timestamp())
}

fn read_receipt(source: &Path, id: &str, answer: &str) -> Option<FeedReceipt> {
    let receipt: FeedReceipt =
        serde_json::from_str(&read_capped(&path(source, id, answer, ".receipt")).ok()?).ok()?;
    (valid(&receipt.text, TEXT_MAX)
        && valid(&receipt.by, BY_MAX)
        && parse_stamp(&receipt.at).is_some())
    .then_some(receipt)
}

pub(super) fn decorate_legacy(card: &mut FeedCardInfo, now: OffsetDateTime) {
    card.state = if card.reply.is_some() {
        FeedState::LegacyAnswered
    } else if waiting(card, now).is_some() {
        FeedState::Unanswered
    } else if card
        .card
        .as_deref()
        .and_then(|raw| serde_json::from_str::<Card>(raw).ok())
        .is_some_and(|card| card.expired(now))
    {
        FeedState::Expired
    } else {
        FeedState::Informational
    };
}

pub(super) fn active(state: FeedState) -> bool {
    matches!(
        state,
        FeedState::AnsweredWaiting | FeedState::Overdue | FeedState::Failed
    )
}

fn prune(source: &Path, source_name: &str, now: OffsetDateTime) {
    let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
    for (answer, id) in saved_keys(source) {
        if !read_receipt(source, &id, &answer).is_some_and(|receipt| {
            receipt.status == FeedReceiptStatus::Done
                && parse_stamp(&receipt.at).is_some_and(|at| at <= oldest)
        }) {
            continue;
        }
        let Some(saved) = read_saved(source, source_name, &id, &answer) else {
            continue;
        };
        let live = source.join(format!("{id}.json"));
        let same_live =
            read_capped(&live).ok().as_deref().and_then(generation) == Some(saved.generation);
        let live_token = std::fs::read_to_string(source.join(format!("{id}{REPLY_SUFFIX}")))
            .ok()
            .as_deref()
            .and_then(answer_of);
        if same_live || live_token.as_deref() == Some(answer.as_str()) {
            continue;
        }
        for suffix in [".json", ".receipt", ".delivery", ".overdue", ".handoff"] {
            let _ = std::fs::remove_file(path(source, &id, &answer, suffix));
        }
    }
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
    let source_dir = dir.join(source);
    let absent = || {
        error(
            "feed_answer_not_found",
            "no managed answer matches the card and token",
        )
    };
    if !store(&source_dir).is_dir() {
        return Err(absent());
    }
    with_store_lock(&source_dir, || {
        if read_saved(&source_dir, source, id, answer).is_none() {
            return Ok(Err(absent()));
        }
        let receipt = FeedReceipt {
            status,
            text: text.trim().to_owned(),
            by: by.trim().to_owned(),
            at: stamp(now),
        };
        if let Some(previous) = read_receipt(&source_dir, id, answer) {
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
            &path(&source_dir, id, answer, ".receipt"),
            &serde_json::to_vec(&receipt)?,
        )?;
        Ok(Ok(receipt))
    })
    .map_err(|err| error("feed_write_failed", err.to_string()))?
}

pub(super) fn note_delivery_error(source: &Path, id: &str, answer: &str, text: &str) {
    if let Err(err) = with_store_lock(source, || {
        write_private(&path(source, id, answer, ".delivery"), text.as_bytes())
    }) {
        tracing::warn!(error = %err, "feed: couldn't keep answer delivery error");
    }
}

pub(crate) fn claim_overdue(dir: &Path, now: OffsetDateTime) -> Vec<NewCard> {
    let mut claimed = Vec::new();
    for source in names(dir) {
        let source_dir = dir.join(&source);
        for (answer, id) in saved_keys(&source_dir) {
            let marker = path(&source_dir, &id, &answer, ".overdue");
            if answer_time(&answer)
                .is_none_or(|at| now.unix_timestamp().saturating_sub(at) < OVERDUE_SECS)
                || marker.exists()
                || read_receipt(&source_dir, &id, &answer).is_some()
            {
                continue;
            }
            let result = with_store_lock(&source_dir, || {
                let Some(saved) = read_saved(&source_dir, &source, &id, &answer) else {
                    return Ok(None);
                };
                if read_receipt(&source_dir, &id, &answer).is_some() {
                    return Ok(None);
                }
                match create_private(&marker, b"") {
                    Ok(()) => Ok(Some(saved.card)),
                    Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => Ok(None),
                    Err(err) => Err(err),
                }
            });
            match result {
                Ok(Some(card)) => {
                    let body = serde_json::from_str::<Card>(&card)
                        .ok()
                        .map_or_else(String::new, |card| card.title.chars().take(200).collect());
                    claimed.push(NewCard {
                        source: source.clone(),
                        id: format!("{id}/{answer}"),
                        title: "你的回复 15 分钟未确认执行".to_owned(),
                        body,
                        urgent: false,
                        overdue_answer: Some(answer),
                    });
                }
                Ok(None) => {}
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
        let reply = lookup(dir, source, id).unwrap();
        assert_eq!(reply["receipt_required"], true);
        reply["answer"].as_str().unwrap().to_owned()
    }

    #[test]
    fn receipt_states_outlive_publisher_cleanup_and_close_only_with_done() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("morning-brief");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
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
        assert_eq!(lookup(dir, "morning-brief", "q").unwrap()["answer"], token);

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
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let first = answer(dir, "fleet", "q", now());
        std::fs::remove_file(source.join("q.reply.json")).unwrap();
        std::fs::write(
            source.join("q.json"),
            CARD.replace("Ship?", "Ship the next one?").replacen(
                "{",
                "{\"receipt_generation\":\"second\",",
                1,
            ),
        )
        .unwrap();
        assert!(lookup(dir, "fleet", "q").is_none());
        let second = answer(dir, "fleet", "q", now());
        assert_ne!(first, second);
        assert_eq!(lookup(dir, "fleet", "q").unwrap()["answer"], second);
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
        let current = cards
            .iter()
            .find(|card| card.id == format!("q/{second}"))
            .unwrap();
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
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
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
    fn committed_snapshot_wins_over_a_missing_or_rewritten_mirror() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("fleet");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let token = answer(dir, "fleet", "q", now());
        let canonical = lookup(dir, "fleet", "q").unwrap();
        std::fs::write(
            source.join("q.reply.json"),
            json!({"answer": token, "action": "forged"}).to_string(),
        )
        .unwrap();
        assert_eq!(lookup(dir, "fleet", "q"), Some(canonical));
        assert_eq!(list(dir, now())[0].state, FeedState::AnsweredWaiting);
        std::fs::remove_file(source.join("q.reply.json")).unwrap();
        assert_eq!(list(dir, now()).len(), 1);
        assert_eq!(pending_count(dir, now()), 0);
        let params = FeedActParams {
            source: "fleet".into(),
            id: "q".into(),
            action: Some("yes".into()),
            text: None,
        };
        assert_eq!(
            act(dir, &params, HANDLER_TIMEOUT, now()).unwrap_err().code,
            "feed_already_answered"
        );
        let next = now() + ANSWERED_KEEP + Duration::from_secs(1);
        // Simulate a legacy server pruning history while answering another card.
        std::fs::remove_file(source.join(".receipt-mode")).unwrap();
        std::fs::write(source.join("q2.json"), CARD).unwrap();
        act(
            dir,
            &FeedActParams {
                id: "q2".into(),
                ..params
            },
            HANDLER_TIMEOUT,
            next,
        )
        .unwrap();
        let alerts = claim_overdue(dir, next);
        assert_eq!(alerts.len(), 1);
        assert_eq!(alerts[0].id, format!("q/{token}"));
    }

    #[cfg(unix)]
    #[test]
    fn blocking_ask_uses_only_the_server_reply_route() {
        use std::os::unix::fs::PermissionsExt;
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("source");
        std::fs::create_dir(&source).unwrap();
        let handler = source.join("on-reply");
        std::fs::write(&handler, "#!/bin/sh\ntouch called\n").unwrap();
        std::fs::set_permissions(&handler, std::fs::Permissions::from_mode(0o700)).unwrap();
        let id = ask_with_mode(
            dir,
            "source",
            serde_json::from_str(CARD).unwrap(),
            None,
            now(),
            true,
        )
        .unwrap();
        assert!(!source.join(format!("{id}.json")).exists());
        assert!(waiting_dir(&source).join(format!("{id}.json")).is_file());
        assert_eq!(pending_count(dir, now()), 1);
        let token = answer(dir, "source", &id, now());
        assert!(!source.join("called").exists());
        assert!(!source.join(format!("{id}{REPLY_SUFFIX}")).exists());
        assert!(!waiting_dir(&source).join(format!("{id}.json")).exists());
        assert_eq!(pending_count(dir, now()), 0);
        assert_eq!(lookup(dir, "source", &id).unwrap()["answer"], token);
    }

    #[test]
    fn recovery_keeps_the_answer_and_distinguishes_pending_from_uncertain_delivery() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("fleet");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
        std::fs::write(source.join("q.json"), CARD).unwrap();
        let token = answer(dir, "fleet", "q", now());
        let reply = source.join("q.reply.json");
        std::fs::remove_file(&reply).unwrap();
        assert_eq!(
            recover(dir, "fleet/q", &token, false).unwrap_err().code,
            "feed_delivery_uncertain"
        );
        std::fs::remove_file(path(&source, "q", &token, ".handoff")).unwrap();
        assert!(list(dir, now())[0].delivery_error.is_some());
        recover(dir, "fleet/q", &token, false).unwrap();
        assert_eq!(
            answer_of(&std::fs::read_to_string(&reply).unwrap()).as_deref(),
            Some(token.as_str())
        );
        assert!(list(dir, now())[0].delivery_error.is_none());
        std::fs::remove_file(reply).unwrap();
        std::fs::write(source.join("q.json"), CARD.replace("Ship?", "Edited title")).unwrap();
        assert_eq!(
            pending_count(dir, now()),
            0,
            "editing the same generation doesn't reopen it"
        );
        recover(dir, "fleet/q", &token, true).unwrap();
    }

    #[test]
    fn done_live_card_does_not_reopen_after_prune() {
        let root = TestDir::new();
        let dir = root.0.as_path();
        let source = dir.join("agents");
        std::fs::create_dir(&source).unwrap();
        std::fs::write(source.join(".receipt-mode"), b"").unwrap();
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
        prune(&source, "agents", later);
        assert!(list(dir, later).is_empty());
        assert!(claim_overdue(dir, later).is_empty());
        assert_eq!(pending_count(dir, later), 0);
        assert!(path(&source, "q", &token, ".receipt").is_file());
    }
}
