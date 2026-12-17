//! Writing to a card's thread: a step on its timeline (`feed.trace`), a card that stands for
//! a piece of work and asks nothing (`feed.post`), the owner's order of a source's cards
//! (`feed.order`) and a new round of a question herdr asked (`feed.reopen`).
//!
//! herdr never rewrites a card on the strength of what the card says. `feed.reopen` asks in
//! herdr's own folder only, under an id whose every answered question herdr asked there
//! itself (its own answer records say so), and never while a card stands under the id in
//! the source folder: the publisher's folder stays the publisher's. `feed.post` creates a
//! card under a new id and updates it only while it is, byte for byte, the card herdr last
//! wrote there (`.herdr/own/<id>` holds its sha256); a publisher's card under that id, or
//! the card rewritten by anyone else, is left alone. Posts take one lock per source.
use super::*;
use crate::api::schema::{FeedCardRef, FeedTraceEvent, FeedTraceParams};
use sha2::{Digest, Sha256};

/// herdr's record of the cards `feed.post` wrote: the sha256 of each card's bytes, by id.
const OWN_DIR: &str = "own";
/// Taken around every change `feed.post` makes, and around pruning its records.
const CARDS_LOCK: &str = ".cards.lock";
/// The fields of a card that make up a question or its answer: `feed.post` never writes
/// them, and `feed.reopen` sets its own.
const QUESTION_FIELDS: [&str; 9] = [
    "actions",
    "input",
    "receipt_generation",
    "receipt_mode",
    "asker",
    "expires",
    "images",
    "outcome",
    "round",
];

fn own_dir(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(OWN_DIR)
}

fn digest(bytes: &[u8]) -> String {
    Sha256::digest(bytes)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

/// Records that `bytes` is the card herdr wrote as `id` of `source`.
fn claim(source: &Path, id: &str, bytes: &[u8]) -> std::io::Result<()> {
    private_dir(&source.join(STATE_DIR))?;
    private_dir(&own_dir(source))?;
    write_private(&own_dir(source).join(id), digest(bytes).as_bytes())
}

/// Whether `current` is, byte for byte, the card herdr last wrote as `id` of `source`.
fn owns(source: &Path, id: &str, current: &[u8]) -> bool {
    is_name(id)
        && std::fs::read_to_string(own_dir(source).join(id))
            .is_ok_and(|recorded| recorded.trim() == digest(current))
}

/// Drops herdr's record of each card it posted in `source` that is gone or was rewritten
/// by someone else, under the posts' lock.
pub(super) fn prune_own(source: &Path) {
    if !own_dir(source).is_dir() {
        return;
    }
    let _ = with_lock(&source.join(STATE_DIR).join(CARDS_LOCK), || {
        for id in names(&own_dir(source)) {
            let stale = match std::fs::read(source.join(format!("{id}.json"))) {
                Ok(current) => !owns(source, &id, &current),
                Err(err) => err.kind() == std::io::ErrorKind::NotFound,
            };
            if stale {
                let _ = std::fs::remove_file(own_dir(source).join(&id));
            }
        }
        Ok(())
    });
}

fn failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// `feed.trace`: records a step on card `params.card` (`SOURCE/ID`). A step sent again with
/// the same `key` returns the one recorded, whatever has changed since.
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
    if let Some(key) = step.key.as_deref() {
        if let Some(found) = trace::read(&source_dir, id)
            .events
            .into_iter()
            .find(|event| event.key.as_deref() == Some(key))
        {
            return Ok((found, true));
        }
    }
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

/// Replaces `path` with `bytes` through a temp file of its own beside it, so a reader never
/// sees half of a card. A card is the source's, readable as its folder is, so it is not
/// made private.
fn replace_card(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("card");
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let temp = path.with_file_name(format!(".{name}.{}.{nanos}.post.tmp", std::process::id()));
    std::fs::write(&temp, bytes)
        .and_then(|()| std::fs::rename(&temp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
}

/// The card at `path`: None when there is none, an error when it can't be read.
fn read_card(path: &Path) -> Result<Option<(Vec<u8>, serde_json::Value)>, ErrorBody> {
    let unreadable = |why: String| error("feed_card_invalid", why);
    match std::fs::symlink_metadata(path) {
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(unreadable(err.to_string())),
        Ok(_) => {}
    }
    let raw = read_capped(path).map_err(unreadable)?;
    let card = serde_json::from_str(&raw).map_err(|parse| unreadable(parse.to_string()))?;
    Ok(Some((raw.into_bytes(), card)))
}

fn generation_of(card: &serde_json::Value) -> Option<String> {
    card["receipt_generation"]
        .as_str()
        .filter(|generation| is_name(generation))
        .map(str::to_owned)
}

/// `feed.post`: writes a card that asks nothing (no push) for herdr to keep in `source`,
/// such as the card of a piece of work with its `work` block, and returns its id and
/// whether it is new. With `id`, updates a card `feed.post` wrote, while it is still the
/// card herdr wrote. A change of the work is recorded as a step.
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
            "a posted card asks nothing: ask with feed ask --wait, and again with feed reopen",
        ));
    }
    checked_work(&serde_json::Value::Object(object.clone()))?;
    if let Some(id) = id {
        if !is_name(id) || id.ends_with(".reply") {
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
        let path = source_dir.join(format!("{id}.json"));
        write_once(&path, &bytes)?;
        if let Err(err) = claim(source_dir, &id, &bytes) {
            // Created just now under a new id: nobody else's, so it goes.
            let _ = std::fs::remove_file(&path);
            return Err(failed(err));
        }
        if let Some(work) = object.get("work") {
            record_work(source_dir, &id, None, work, by, now);
        }
        return Ok((id, true));
    };
    let path = source_dir.join(format!("{id}.json"));
    let Some((raw, current)) = read_card(&path)? else {
        return Err(error(
            "feed_card_not_found",
            format!("{source}/{id}: no card herdr posted is live under this id"),
        ));
    };
    if !owns(source_dir, id, &raw) {
        return Err(error(
            "feed_not_herdr_card",
            "this card is not the one feed.post last wrote under this id: its publisher writes it",
        ));
    }
    if !object.contains_key("date") {
        if let Some(date) = current.get("date") {
            object.insert("date".into(), date.clone());
        }
    }
    let bytes = serde_json::to_vec_pretty(&object).expect("card serializes");
    if bytes.len() as u64 > CARD_MAX_BYTES {
        return Err(error("invalid_params", "card is larger than 256 KiB"));
    }
    replace_card(&path, &bytes).map_err(failed)?;
    if let Err(err) = claim(source_dir, id, &bytes) {
        // The card is written; without the record it is only never updated again.
        tracing::warn!(id = %id, error = %err, "feed: couldn't record the posted card");
    }
    if let Some(work) = object.get("work") {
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

/// `feed.reopen`: asks the owner again under the id of a question herdr asked in its own
/// folder (`feed ask --wait`, or an earlier `feed.reopen`), keeping every earlier round and
/// step. The new round is a question in herdr's folder too, answered through `feed.reply`
/// under the generation returned, as `feed ask --wait`'s is.
///
/// Refused (nothing changes) when a card stands under the id in the source folder
/// (`feed_not_herdr_card`: that card is its publisher's, and a `feed ask` card without
/// `--wait` is answered once), when any answered question under the id was not herdr's own
/// or none was answered (`feed_not_herdr_card`, `feed_card_not_found`), when an answer under
/// it can't be read here (`feed_answer_unreadable`, as `feed.act` would refuse the new
/// round), while its question is open (`feed_round_open`), or when that question was never
/// answered (`feed_round_unanswered`): its card is all that is kept of it.
pub(crate) fn reopen(
    dir: &Path,
    source: &str,
    id: &str,
    card: serde_json::Value,
    by: Option<&str>,
    why: Option<&str>,
    now: OffsetDateTime,
) -> Result<Reopened, ErrorBody> {
    if !is_name(source) || !is_name(id) || id.ends_with(".reply") {
        return Err(error(
            "invalid_params",
            "source and id must be plain file names",
        ));
    }
    let source_dir = dir.join(source);
    if !source_dir.is_dir() {
        return Err(error(
            "feed_card_not_found",
            format!("{source}: no such source"),
        ));
    }
    let object = checked_question(card)?;
    checked_work(&serde_json::Value::Object(object.clone()))?;
    if let Some(expires) = object.get("expires").and_then(|expires| expires.as_str()) {
        if OffsetDateTime::parse(expires, &Rfc3339).is_ok_and(|expires| now >= expires) {
            return Err(error("invalid_params", "expires is already past"));
        }
    }
    // Refused before anything is written, and checked again under the lock.
    not_published(&source_dir, id)?;
    receipts::create_waiting_dir(&source_dir).map_err(failed)?;
    let request = Reopen {
        source_dir: &source_dir,
        source,
        id,
        by,
        now,
    };
    // Under the store lock: an answer saves its record and retires its question under it.
    let (generation, round, by, title) =
        receipts::with_store_lock(&source_dir, || Ok(request.run(object))).map_err(failed)??;
    let _ = mark(
        dir,
        &FeedMarkParams {
            cards: vec![FeedCardRef {
                source: source.to_owned(),
                id: id.to_owned(),
            }],
            read: false,
        },
    );
    let text = why
        .map(str::trim)
        .filter(|why| !why.is_empty())
        .map(|why| why.chars().take(8 * 1024).collect())
        .unwrap_or_else(|| format!("asked again (round {round})"));
    let step = trace::NewStep {
        at: Some(now),
        kind: "reopened".to_owned(),
        by: by.clone(),
        text,
        generation: Some(generation.clone()),
        answer: None,
        meta: Default::default(),
        key: Some(format!("reopened:{generation}")),
    };
    if let Err(err) = trace::append(&source_dir, id, step, now) {
        tracing::warn!(id = %id, error = %err.message, "feed: couldn't record the reopened step");
    }
    trace::record_asked(&source_dir, id, &generation, &by, &title, now, now);
    Ok(Reopened { generation, round })
}

struct Reopen<'a> {
    source_dir: &'a Path,
    source: &'a str,
    id: &'a str,
    by: Option<&'a str>,
    now: OffsetDateTime,
}

/// Refuses an id a card stands under in the source folder: that card is its publisher's.
fn not_published(source_dir: &Path, id: &str) -> Result<(), ErrorBody> {
    if read_card(&source_dir.join(format!("{id}.json")))?.is_some() {
        return Err(error(
            "feed_not_herdr_card",
            "a card stands under this id in the source folder: its publisher asks again by \
             writing it with a new receipt_generation, and a card asked without --wait is \
             answered once; ask a new card with feed ask --wait",
        ));
    }
    Ok(())
}

impl Reopen<'_> {
    /// Checks and writes the new round, under the store lock: its generation, its number,
    /// who asked and its title.
    fn run(
        &self,
        mut object: serde_json::Map<String, serde_json::Value>,
    ) -> Result<(String, u32, String, String), ErrorBody> {
        let (source_dir, id) = (self.source_dir, self.id);
        let question_path = receipts::waiting_dir(source_dir).join(format!("{id}.json"));
        not_published(source_dir, id)?;
        let answers = receipts::strict_answers(source_dir, self.source, id)?;
        if let Some((_, question)) = read_card(&question_path)? {
            let asked = generation_of(&question);
            let answered = asked
                .as_deref()
                .is_some_and(|asked| answers.iter().any(|answer| answer.generation == asked));
            if !answered {
                return Err(
                    if thread::answerable(&question, self.now.unix_timestamp()) {
                        error(
                            "feed_round_open",
                            "the card's question is still open: the owner answers it first",
                        )
                    } else {
                        error(
                            "feed_round_unanswered",
                            "the card's question was never answered, and its card is all that is \
                         kept of it: ask a new card",
                        )
                    },
                );
            }
            // Answered, and left for the tick to retire: its record stands for it.
            std::fs::remove_file(&question_path).map_err(failed)?;
        }
        let rounds: Vec<&receipts::Answered> =
            answers.iter().filter(|answer| !answer.followup).collect();
        if rounds.is_empty() {
            return Err(error(
                "feed_card_not_found",
                format!(
                    "{}/{id}: no answered question herdr asked is kept under this id",
                    self.source
                ),
            ));
        }
        if rounds.iter().any(|answer| !answer.question) {
            return Err(error(
                "feed_not_herdr_card",
                "herdr did not ask this card in its own folder (or answered it before it \
                 recorded that): its publisher asks again by writing it with a new \
                 receipt_generation; otherwise ask a new card with feed ask --wait",
            ));
        }
        let mut generations: Vec<&str> = rounds
            .iter()
            .map(|answer| answer.generation.as_str())
            .collect();
        generations.sort_unstable();
        generations.dedup();
        let round = generations.len() as u32 + 1;
        let generation = format!("{id}.r{round}-{}", &answer_id(self.now)[11..17]);
        if !is_name(&generation) {
            return Err(error(
                "invalid_params",
                "the card id is too long to ask again under",
            ));
        }
        for field in ["outcome", "asker", "receipt_mode", "images", "reopens"] {
            object.remove(field);
        }
        object
            .entry("date")
            .or_insert_with(|| serde_json::json!(stamp(self.now)));
        let by = self
            .by
            .map(str::trim)
            .filter(|by| !by.is_empty())
            .unwrap_or(self.source)
            .chars()
            .take(256)
            .collect::<String>();
        object.insert("by".into(), serde_json::json!(by));
        object.insert("receipt_generation".into(), serde_json::json!(generation));
        object.insert("round".into(), serde_json::json!(round));
        let bytes = serde_json::to_vec_pretty(&object).expect("card serializes");
        if bytes.len() as u64 > CARD_MAX_BYTES {
            return Err(error("invalid_params", "card is larger than 256 KiB"));
        }
        write_once(&question_path, &bytes)?;
        let title = object["title"].as_str().unwrap_or_default().to_owned();
        Ok((generation, round, by, title))
    }
}
