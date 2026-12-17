//! Writing to a card's thread: a step on its timeline (`feed.trace`), a card that stands for
//! a piece of work and asks nothing (`feed.post`), the owner's order of a source's cards
//! (`feed.order`) and a new round under the id of a card herdr wrote (`feed.reopen`).
//!
//! herdr rewrites only cards it wrote itself, and knows them by its own record of them in
//! `.herdr/own/<id>` (made with the card by `feed.ask` and `feed.post`), never by what a card
//! says. A publisher's card is the publisher's, and so is a receipt-mode source's folder: a
//! publisher asks again by writing its card with a new `receipt_generation`, and records
//! steps with `feed.trace`. Every change herdr makes to a card it wrote is made under one
//! lock per source, so two never interleave.
use super::*;
use crate::api::schema::{FeedCardRef, FeedTraceEvent, FeedTraceParams};

/// herdr's record of the cards it wrote, one empty file per id.
const OWN_DIR: &str = "own";
/// Taken around every change herdr makes to a card it wrote.
const CARDS_LOCK: &str = ".cards.lock";
/// The fields of a card that make up its question: `feed.post` never writes them.
const QUESTION_FIELDS: [&str; 10] = [
    "actions",
    "input",
    "receipt_generation",
    "receipt_mode",
    "asker",
    "expires",
    "images",
    "outcome",
    "round",
    "reopens",
];

fn own_dir(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(OWN_DIR)
}

/// Records that herdr wrote the card `id` of `source`, before it writes it.
pub(super) fn mark_own(source: &Path, id: &str) -> std::io::Result<()> {
    private_dir(&source.join(STATE_DIR))?;
    private_dir(&own_dir(source))?;
    match create_private(&own_dir(source).join(id), b"") {
        Err(exists) if exists.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        created => created,
    }
}

/// Whether herdr wrote the card `id` of `source`.
pub(super) fn owns(source: &Path, id: &str) -> bool {
    is_name(id) && own_dir(source).join(id).is_file()
}

/// The ids herdr recorded writing in `source`.
pub(super) fn owned(source: &Path) -> Vec<String> {
    names(&own_dir(source))
}

pub(super) fn disown(source: &Path, id: &str) {
    let _ = std::fs::remove_file(own_dir(source).join(id));
}

fn failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// `feed.trace`: records a step on card `params.card` (`SOURCE/ID`).
pub(crate) fn trace(
    dir: &Path,
    params: &FeedTraceParams,
    now: OffsetDateTime,
) -> Result<(FeedTraceEvent, bool), ErrorBody> {
    let (source, id) = params
        .card
        .split_once('/')
        .filter(|(source, id)| is_name(source) && is_name(id) && !id.ends_with(".reply"))
        .ok_or_else(|| error("invalid_params", "card must be SOURCE/ID"))?;
    let mut step = trace::checked(
        &params.kind,
        &params.text,
        &params.by,
        params.at.as_deref(),
        &params.meta,
        params.key.as_deref(),
        now,
    )?;
    let source_dir = dir.join(source);
    if !source_dir.is_dir() || !thread::exists(&source_dir, id) {
        return Err(error(
            "feed_card_not_found",
            format!("{source}/{id}: no card, answer or step is kept under this id"),
        ));
    }
    if let Some(generation) = &params.generation {
        if !is_name(generation) {
            return Err(error("invalid_params", "generation must be a plain name"));
        }
    }
    let round = thread::resolve_round(
        &source_dir,
        source,
        id,
        params.answer.as_deref(),
        params.generation.as_deref(),
        now,
    )?;
    step.generation = round.generation;
    step.answer = round.answer;
    trace::append(&source_dir, id, step, now)
}

fn checked_work(card: &serde_json::Value) -> Result<(), ErrorBody> {
    match card.get("work") {
        None | Some(serde_json::Value::Null) => Ok(()),
        Some(work) => match thread::parse_work(work) {
            (Some(_), _) => Ok(()),
            (None, why) => Err(error(
                "invalid_params",
                why.unwrap_or_else(|| "work is not valid".to_owned()),
            )),
        },
    }
}

/// Replaces `path` with `bytes` through a temp file beside it, so a reader never sees half
/// of a card. A card is the source's, readable as its folder is, so it is not made private.
fn replace_card(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("card");
    let temp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&temp, bytes)
        .and_then(|()| std::fs::rename(&temp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
}

fn read_card(path: &Path) -> Result<Option<(String, serde_json::Value)>, ErrorBody> {
    if !path.is_file() {
        return Ok(None);
    }
    let raw = read_capped(path).map_err(|why| error("feed_card_invalid", why))?;
    let card = serde_json::from_str(&raw)
        .map_err(|parse| error("feed_card_invalid", parse.to_string()))?;
    Ok(Some((raw, card)))
}

fn generation_of(card: &serde_json::Value) -> Option<String> {
    card["receipt_generation"]
        .as_str()
        .filter(|generation| is_name(generation))
        .map(str::to_owned)
}

/// `feed.post`: writes a card that asks nothing (no push) for herdr to keep in `source`,
/// such as the card of a piece of work with its `work` block, and returns its id and
/// whether it is new. With `id`, updates a card herdr wrote. A card that asks something
/// (one `feed.reopen` asked on) takes only its work from an update, so the owner answers
/// the question as it was asked. A change of the work is recorded as a step.
pub(crate) fn post(
    dir: &Path,
    source: &str,
    id: Option<&str>,
    card: serde_json::Value,
    by: Option<&str>,
    now: OffsetDateTime,
) -> Result<(String, bool), ErrorBody> {
    if !is_name(source) {
        return Err(error("invalid_params", "source must be a plain file name"));
    }
    let source_dir = dir.join(source);
    if receipts::mode_enabled(&source_dir) {
        return Err(error(
            "feed_source_published",
            "this source is in receipt mode: its publisher writes its cards",
        ));
    }
    let serde_json::Value::Object(mut object) = card else {
        return Err(error("invalid_params", "card must be a JSON object"));
    };
    if object
        .get("title")
        .and_then(|title| title.as_str())
        .is_none_or(|title| title.trim().is_empty())
    {
        return Err(error("invalid_params", "card needs a title"));
    }
    if thread::asks(&serde_json::Value::Object(object.clone())) {
        return Err(error(
            "invalid_params",
            "a posted card asks nothing: ask with feed ask, or again with feed reopen",
        ));
    }
    checked_work(&serde_json::Value::Object(object.clone()))?;
    if let Some(id) = id {
        if !is_name(id) || id.len() > trace::ID_MAX {
            return Err(error("invalid_params", "id must be a plain file name"));
        }
    }
    let by = by
        .map(str::trim)
        .filter(|by| !by.is_empty())
        .unwrap_or(source)
        .chars()
        .take(256)
        .collect::<String>();
    for field in QUESTION_FIELDS {
        object.remove(field);
    }
    object.insert("by".into(), serde_json::json!(by));
    std::fs::create_dir_all(&source_dir).map_err(failed)?;
    let state = source_dir.join(STATE_DIR);
    private_dir(&state).map_err(failed)?;
    with_lock(&state.join(CARDS_LOCK), || {
        Ok(post_locked(&source_dir, source, id, object, &by, now))
    })
    .map_err(failed)?
}

fn post_locked(
    source_dir: &Path,
    source: &str,
    id: Option<&str>,
    mut object: serde_json::Map<String, serde_json::Value>,
    by: &str,
    now: OffsetDateTime,
) -> Result<(String, bool), ErrorBody> {
    let Some(id) = id else {
        object
            .entry("date")
            .or_insert_with(|| serde_json::json!(stamp(now)));
        let id = crate::persist::gram::new_id().replacen("gram-", "card-", 1);
        let bytes = serde_json::to_vec_pretty(&object).expect("card serializes");
        if bytes.len() as u64 > CARD_MAX_BYTES {
            return Err(error("invalid_params", "card is larger than 256 KiB"));
        }
        mark_own(source_dir, &id).map_err(failed)?;
        write_once(&source_dir.join(format!("{id}.json")), &bytes)?;
        if let Some(work) = object.get("work") {
            record_work(source_dir, &id, None, work, by, now);
        }
        return Ok((id, true));
    };
    let path = source_dir.join(format!("{id}.json"));
    let current = read_card(&path)?;
    if !owns(source_dir, id) {
        return Err(match current {
            Some(_) => error(
                "feed_not_herdr_card",
                "this card's publisher writes it, not herdr",
            ),
            None => error(
                "feed_card_not_found",
                format!("{source}/{id}: no such card"),
            ),
        });
    }
    let Some((_, current)) = current else {
        return Err(error(
            "feed_card_not_found",
            format!("{source}/{id}: no card herdr wrote is live under this id"),
        ));
    };
    let next = if thread::asks(&current) {
        // A question stays as it was asked: only its work changes.
        let mut next = current.as_object().cloned().unwrap_or_default();
        if let Some(work) = object.get("work") {
            next.insert("work".into(), work.clone());
        }
        next
    } else {
        if !object.contains_key("date") {
            if let Some(date) = current.get("date") {
                object.insert("date".into(), date.clone());
            }
        }
        object
    };
    let bytes = serde_json::to_vec_pretty(&next).expect("card serializes");
    if bytes.len() as u64 > CARD_MAX_BYTES {
        return Err(error("invalid_params", "card is larger than 256 KiB"));
    }
    replace_card(&path, &bytes).map_err(failed)?;
    if let Some(work) = next.get("work") {
        record_work(source_dir, id, current.get("work"), work, by, now);
    }
    Ok((id.to_owned(), false))
}

/// Records what changed in a card's work: a new state (with why it is blocked, or what
/// moved), or new progress.
fn record_work(
    source: &Path,
    id: &str,
    before: Option<&serde_json::Value>,
    after: &serde_json::Value,
    by: &str,
    now: OffsetDateTime,
) {
    let (Some(after), _) = thread::parse_work(after) else {
        return;
    };
    let before = before.and_then(|before| thread::parse_work(before).0);
    let state = |work: &crate::api::schema::FeedWork| match work.state {
        crate::api::schema::FeedWorkState::Moving => "moving",
        crate::api::schema::FeedWorkState::Blocked => "blocked",
        crate::api::schema::FeedWorkState::Done => "done",
    };
    let kind = if before.as_ref().map(state) != Some(state(&after)) {
        state(&after)
    } else if before.as_ref().and_then(|before| before.progress.clone()) != after.progress
        && after.progress.is_some()
    {
        "progress"
    } else if before.as_ref().and_then(|before| before.blocked_on.clone()) != after.blocked_on
        && after.blocked_on.is_some()
    {
        "blocked"
    } else {
        return;
    };
    let text = match kind {
        "blocked" => after.blocked_on.clone(),
        "moving" | "progress" => after.progress.clone().or_else(|| after.next.clone()),
        _ => None,
    }
    .unwrap_or_else(|| kind.to_owned());
    let step = trace::NewStep {
        at: None,
        kind: kind.to_owned(),
        by: by.to_owned(),
        text: text.chars().take(8 * 1024).collect(),
        generation: None,
        answer: None,
        meta: Default::default(),
        key: None,
    };
    if let Err(err) = trace::append(source, id, step, now) {
        tracing::warn!(id = %id, error = %err.message, "feed: couldn't record a work step");
    }
}

/// `feed.order`: the order the owner wants `source`'s cards in, top first, kept in its
/// `.herdr/` until the publisher takes it (a card's `work.order_at`, the `order_at` returned
/// here, to the nanosecond, so a newer drag in the same second still counts).
pub(crate) fn order(
    dir: &Path,
    source: &str,
    ids: &[String],
    now: OffsetDateTime,
) -> Result<String, ErrorBody> {
    if !is_name(source) {
        return Err(error("invalid_params", "source must be a plain file name"));
    }
    if ids.len() > MARK_MAX_CARDS || ids.iter().any(|id| !is_name(id)) {
        return Err(error(
            "invalid_params",
            format!("order takes at most {MARK_MAX_CARDS} plain card ids"),
        ));
    }
    let source_dir = dir.join(source);
    if !source_dir.is_dir() {
        return Err(error(
            "feed_card_not_found",
            format!("{source}: no such source"),
        ));
    }
    let mut seen = std::collections::HashSet::new();
    let ids: Vec<String> = ids
        .iter()
        .filter(|id| seen.insert(id.as_str()))
        .cloned()
        .collect();
    let state = source_dir.join(STATE_DIR);
    private_dir(&state)
        .and_then(|()| {
            with_lock(&state.join(".lock"), || {
                // Never older than the order it replaces, whatever the clock did.
                let previous = thread::read_order(&source_dir)
                    .order_at
                    .and_then(|at| OffsetDateTime::parse(&at, &Rfc3339).ok());
                let at = match previous {
                    Some(previous) if previous >= now => {
                        previous + std::time::Duration::from_nanos(1)
                    }
                    _ => now,
                };
                let at = at.format(&Rfc3339).unwrap_or_else(|_| stamp(now));
                let order = thread::Order {
                    order: ids,
                    order_at: Some(at.clone()),
                    by: Some("owner".to_owned()),
                };
                write_private(
                    &state.join(thread::ORDER_FILE),
                    &serde_json::to_vec_pretty(&order)?,
                )?;
                Ok(at)
            })
        })
        .map_err(failed)
}

/// A new round, as `feed.reopen` asked for it.
#[derive(Debug)]
pub(crate) struct Reopened {
    pub(crate) generation: String,
    pub(crate) round: u32,
}

/// `feed.reopen`: asks the owner again under the id of a card herdr wrote, keeping its
/// earlier rounds and steps (and its work, unless the new card brings its own).
///
/// The round asked now must be over and kept: answered, with its card and answer kept by
/// herdr (else `feed_reply_not_kept`); a question still open is refused (`feed_round_open`),
/// and so is one never answered (`feed_round_unanswered`), whose card is its only record.
/// The new question lives where the card does: without `wait` it is the card in the source
/// folder, answered like `feed.ask`'s (back to `asker`), its earlier reply file removed once
/// the new card is in place; with `wait` it is a question in herdr's folder that
/// `feed.reply` reads, refused while a card in the source folder stands for the thread
/// (`feed_reopen_mode`).
#[allow(clippy::too_many_arguments)] // ponytail: feed.ask's arguments, plus the thread's.
pub(crate) fn reopen(
    dir: &Path,
    source: &str,
    id: &str,
    card: serde_json::Value,
    asker: Option<serde_json::Value>,
    by: Option<&str>,
    why: Option<&str>,
    wait: bool,
    now: OffsetDateTime,
) -> Result<Reopened, ErrorBody> {
    if !is_name(source) || !is_name(id) || id.ends_with(".reply") || id.len() > trace::ID_MAX {
        return Err(error(
            "invalid_params",
            "source and id must be plain file names",
        ));
    }
    let source_dir = dir.join(source);
    if !wait && receipts::mode_enabled(&source_dir) {
        return Err(error(
            "feed_wait_required",
            "this source is in receipt mode: reopen with --wait, which returns the answer and its token",
        ));
    }
    if !source_dir.is_dir() || !thread::exists(&source_dir, id) {
        return Err(error(
            "feed_card_not_found",
            format!("{source}/{id}: nothing is kept under this id to reopen"),
        ));
    }
    if !owns(&source_dir, id) {
        return Err(error(
            "feed_not_herdr_card",
            "herdr did not write this card: its publisher asks again by writing it with a new receipt_generation",
        ));
    }
    let object = checked_question(card)?;
    let state = source_dir.join(STATE_DIR);
    private_dir(&state).map_err(failed)?;
    let request = Reopen {
        dir,
        source_dir: &source_dir,
        source,
        id,
        asker,
        by,
        why,
        wait,
        now,
    };
    with_lock(&state.join(CARDS_LOCK), || Ok(request.run(object))).map_err(failed)?
}

struct Reopen<'a> {
    dir: &'a Path,
    source_dir: &'a Path,
    source: &'a str,
    id: &'a str,
    asker: Option<serde_json::Value>,
    by: Option<&'a str>,
    why: Option<&'a str>,
    wait: bool,
    now: OffsetDateTime,
}

impl Reopen<'_> {
    /// That the round `card` asks is over and kept: answered (a managed answer, or a reply
    /// file answering the generation it asks, with herdr's copies of the card and reply).
    fn check_over(
        &self,
        card: &serde_json::Value,
        managed: &[receipts::Answered],
        reply: Option<&str>,
    ) -> Result<(), ErrorBody> {
        if !thread::asks(card) {
            return Ok(());
        }
        let generation = generation_of(card);
        let answered_managed = generation
            .as_deref()
            .is_some_and(|generation| managed.iter().any(|answer| answer.generation == generation));
        let reply = reply.filter(|reply| reply_answers(reply, generation.as_deref()));
        if !answered_managed && reply.is_none() {
            return Err(if thread::answerable(card, self.now.unix_timestamp()) {
                error(
                    "feed_round_open",
                    "the card's question is still open: the owner answers it first",
                )
            } else {
                error(
                    "feed_round_unanswered",
                    "the card's question was never answered, and its card is all that is kept of it: ask a new card",
                )
            });
        }
        if let Some(reply) = reply {
            let kept = answer_of(reply).is_some_and(|answer| {
                let kept = self.source_dir.join(STATE_DIR);
                kept.join(format!("{answer}@{}.json", self.id)).is_file()
                    && kept
                        .join(format!("{answer}@{}{REPLY_SUFFIX}", self.id))
                        .is_file()
            });
            if !kept {
                return Err(error(
                    "feed_reply_not_kept",
                    "herdr kept no copy of the earlier question and its answer, so it isn't replaced",
                ));
            }
        }
        Ok(())
    }

    fn run(
        &self,
        mut object: serde_json::Map<String, serde_json::Value>,
    ) -> Result<Reopened, ErrorBody> {
        let (source_dir, id) = (self.source_dir, self.id);
        let live_path = source_dir.join(format!("{id}.json"));
        let question_path = receipts::waiting_dir(source_dir).join(format!("{id}.json"));
        let reply_path = source_dir.join(format!("{id}{REPLY_SUFFIX}"));
        let public = read_card(&live_path)?;
        let waiting = read_card(&question_path)?;
        if self.wait && public.is_some() {
            return Err(error(
                "feed_reopen_mode",
                "this card stands in the source folder: reopen it without --wait",
            ));
        }
        let managed = receipts::answers(source_dir, self.source, id);
        let kept = thread::kept_answers(source_dir, id);
        let reply = std::fs::read_to_string(&reply_path).ok();
        if let Some((_, question)) = &waiting {
            self.check_over(question, &managed, None)?;
        }
        if let Some((_, card)) = &public {
            self.check_over(card, &managed, reply.as_deref())?;
        }
        let previous = public
            .as_ref()
            .or(waiting.as_ref())
            .and_then(|(_, card)| generation_of(card))
            .or_else(|| {
                managed
                    .iter()
                    .max_by_key(|answer| answer.sequence)
                    .map(|answer| answer.generation.clone())
            });
        let mut generations: Vec<String> = managed
            .iter()
            .map(|answer| answer.generation.clone())
            .chain(kept.iter().filter_map(|kept| kept.generation.clone()))
            .chain(
                public
                    .as_ref()
                    .filter(|(_, card)| thread::asks(card))
                    .and_then(|(_, card)| generation_of(card)),
            )
            .collect();
        generations.sort();
        generations.dedup();
        let round = generations.len().max(managed.len().max(kept.len())) as u32 + 1;
        let suffix = format!(".r{round}-{}", &answer_id(self.now)[11..17]);
        let generation = format!("{id}{suffix}");
        if !is_name(&generation) {
            return Err(error(
                "invalid_params",
                "the card id is too long to ask again under",
            ));
        }
        object.remove("outcome");
        object
            .entry("date")
            .or_insert_with(|| serde_json::json!(stamp(self.now)));
        if !object.contains_key("work") {
            if let Some(work) = public.as_ref().and_then(|(_, card)| card.get("work")) {
                object.insert("work".into(), work.clone());
            }
        }
        match self.asker.clone().filter(|_| !self.wait) {
            Some(asker) => object.insert("asker".into(), asker),
            None => object.remove("asker"),
        };
        if self.wait {
            object.remove("receipt_mode");
        } else {
            object.insert("receipt_mode".into(), serde_json::json!(false));
        }
        object.insert("receipt_generation".into(), serde_json::json!(generation));
        object.insert("round".into(), serde_json::json!(round));
        object.insert(
            "reopens".into(),
            serde_json::json!(previous.as_deref().unwrap_or(id)),
        );
        let by = self
            .by
            .map(str::trim)
            .filter(|by| !by.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                object
                    .get("asker")
                    .and_then(|asker| asker["agent"].as_str())
                    .filter(|agent| !agent.is_empty())
                    .map(str::to_owned)
            })
            .unwrap_or_else(|| self.source.to_owned());
        object.insert("by".into(), serde_json::json!(by));
        // A card that carried images listed them for its own question.
        object.remove("images");
        let bytes = serde_json::to_vec_pretty(&object).expect("card serializes");
        if bytes.len() as u64 > CARD_MAX_BYTES {
            return Err(error("invalid_params", "card is larger than 256 KiB"));
        }
        if self.wait {
            // Under the store lock, as an answer retires the question it answered.
            receipts::with_store_lock(source_dir, || {
                receipts::create_waiting_dir(source_dir)?;
                replace_card(&question_path, &bytes)
            })
            .map_err(failed)?;
        } else {
            if let Some((_, question)) = &waiting {
                // An answered question the tick had yet to retire: it goes first, as
                // `feed.act` would take it for the card.
                let answered = generation_of(question);
                receipts::with_store_lock(source_dir, || {
                    if read_card(&question_path)
                        .ok()
                        .flatten()
                        .is_some_and(|(_, there)| generation_of(&there) == answered)
                    {
                        std::fs::remove_file(&question_path)?;
                    }
                    Ok(())
                })
                .map_err(failed)?;
            }
            replace_card(&live_path, &bytes).map_err(failed)?;
            if reply.is_some() {
                if let Err(remove) = std::fs::remove_file(&reply_path) {
                    // The new question could take no answer beside it: the earlier card
                    // goes back.
                    let _ = match &public {
                        Some((raw, _)) => replace_card(&live_path, raw.as_bytes()),
                        None => std::fs::remove_file(&live_path),
                    };
                    return Err(failed(remove));
                }
            }
        }
        let _ = mark(
            self.dir,
            &FeedMarkParams {
                cards: vec![FeedCardRef {
                    source: self.source.to_owned(),
                    id: id.to_owned(),
                }],
                read: false,
            },
        );
        let text = self
            .why
            .map(str::trim)
            .filter(|why| !why.is_empty())
            .map(|why| why.chars().take(8 * 1024).collect())
            .unwrap_or_else(|| format!("asked again (round {round})"));
        let step = trace::NewStep {
            at: None,
            kind: "reopened".to_owned(),
            by: by.chars().take(256).collect(),
            text,
            generation: Some(generation.clone()),
            answer: None,
            meta: Default::default(),
            key: Some(format!("reopened:{generation}")),
        };
        if let Err(err) = trace::append(source_dir, id, step, self.now) {
            tracing::warn!(id = %id, error = %err.message, "feed: couldn't record the reopened step");
        }
        Ok(Reopened { generation, round })
    }
}
