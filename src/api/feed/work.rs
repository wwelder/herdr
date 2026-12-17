//! Writing to a card's thread: a step on its timeline (`feed.trace`), a card that stands for
//! a piece of work and asks nothing (`feed.post`), the owner's order of a source's cards
//! (`feed.order`) and a new round under the id of a card herdr wrote (`feed.reopen`).
//!
//! herdr writes only cards it wrote itself (`feed.ask`, `feed.post`, `feed.reopen`); a
//! publisher's card is the publisher's, and so is a receipt-mode source's folder, which
//! its publisher keeps in step with its own state. A publisher asks again by writing its
//! card with a new `receipt_generation`, and records steps with `feed.trace`.
use super::*;
use crate::api::schema::{FeedCardRef, FeedTraceEvent, FeedTraceParams};

/// The marker herdr sets in the cards it writes, so it knows them again.
const HERDR_CARD: &str = "herdr_card";
/// The fields of a card that make up its question: an update by `feed.post` keeps them.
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
const POST_LOCK: &str = ".post.lock";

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
    if !source_dir.is_dir() || !thread::exists(&source_dir, source, id) {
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

/// Whether the card `raw` is one herdr wrote: it carries herdr's marker, or it is a
/// `feed.ask` card from before the marker (an asking pane, or herdr's `ask-` id).
fn herdr_wrote(id: &str, raw: &serde_json::Value) -> bool {
    raw[HERDR_CARD] == serde_json::Value::Bool(true)
        || (id.starts_with("ask-")
            && (raw.get("asker").is_some() || raw["receipt_generation"] == id))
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
fn replace_card(path: &Path, bytes: &[u8]) -> Result<(), ErrorBody> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("card");
    let temp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&temp, bytes)
        .and_then(|()| std::fs::rename(&temp, path))
        .map_err(|write| {
            let _ = std::fs::remove_file(&temp);
            error("feed_write_failed", write.to_string())
        })
}

/// `feed.post`: writes a card that asks nothing (no push) for herdr to keep in `source`,
/// such as the card of a piece of work with its `work` block, and returns its id and
/// whether it is new. With `id`, updates a card herdr wrote, keeping the question it asks;
/// a change of its work is recorded as a step.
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
    if object
        .get("actions")
        .and_then(|actions| actions.as_array())
        .is_some_and(|actions| !actions.is_empty())
        || object.get("input").is_some_and(|input| !input.is_null())
    {
        return Err(error(
            "invalid_params",
            "a posted card asks nothing: ask with feed ask, or again with feed reopen",
        ));
    }
    checked_work(&serde_json::Value::Object(object.clone()))?;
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
    object.insert(HERDR_CARD.into(), serde_json::json!(true));
    object.insert("by".into(), serde_json::json!(by));
    std::fs::create_dir_all(&source_dir)
        .map_err(|create| error("feed_write_failed", create.to_string()))?;
    let Some(id) = id else {
        object
            .entry("date")
            .or_insert_with(|| serde_json::json!(stamp(now)));
        let id = crate::persist::gram::new_id().replacen("gram-", "card-", 1);
        let bytes = serde_json::to_vec_pretty(&object).expect("card serializes");
        if bytes.len() as u64 > CARD_MAX_BYTES {
            return Err(error("invalid_params", "card is larger than 256 KiB"));
        }
        write_once(&source_dir.join(format!("{id}.json")), &bytes)?;
        if let Some(work) = object.get("work") {
            record_work(&source_dir, &id, None, work, &by, now);
        }
        return Ok((id, true));
    };
    if !is_name(id) || id.len() > trace::ID_MAX {
        return Err(error("invalid_params", "id must be a plain file name"));
    }
    let path = source_dir.join(format!("{id}.json"));
    let state = source_dir.join(STATE_DIR);
    private_dir(&state).map_err(|create| error("feed_write_failed", create.to_string()))?;
    let previous_work = with_lock(&state.join(POST_LOCK), || {
        let current: serde_json::Value = match read_capped(&path) {
            Ok(raw) => serde_json::from_str(&raw).unwrap_or_default(),
            Err(why) => {
                return Ok(Err(error(
                    "feed_card_not_found",
                    format!("{source}/{id}: {why}"),
                )))
            }
        };
        if !herdr_wrote(id, &current) {
            return Ok(Err(error(
                "feed_not_herdr_card",
                "this card's publisher writes it, not herdr",
            )));
        }
        for field in QUESTION_FIELDS {
            if let Some(kept) = current.get(field) {
                object.insert(field.into(), kept.clone());
            }
        }
        if !object.contains_key("date") {
            if let Some(date) = current.get("date") {
                object.insert("date".into(), date.clone());
            }
        }
        let bytes = serde_json::to_vec_pretty(&object).expect("card serializes");
        if bytes.len() as u64 > CARD_MAX_BYTES {
            return Ok(Err(error("invalid_params", "card is larger than 256 KiB")));
        }
        Ok(replace_card(&path, &bytes).map(|()| current.get("work").cloned()))
    })
    .map_err(|write| error("feed_write_failed", write.to_string()))??;
    if let Some(work) = object.get("work") {
        record_work(&source_dir, id, previous_work.as_ref(), work, &by, now);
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
/// `.herdr/` until the publisher takes it (a card's `work.order_at`). Returns when.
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
    let at = stamp(now);
    let state = source_dir.join(STATE_DIR);
    let order = thread::Order {
        order: ids,
        order_at: Some(at.clone()),
        by: Some("owner".to_owned()),
    };
    private_dir(&state)
        .and_then(|()| {
            with_lock(&state.join(".lock"), || {
                write_private(
                    &state.join(thread::ORDER_FILE),
                    &serde_json::to_vec_pretty(&order)?,
                )
            })
        })
        .map_err(|write| error("feed_write_failed", write.to_string()))?;
    Ok(at)
}

/// A new round, as `feed.reopen` asked for it.
#[derive(Debug)]
pub(crate) struct Reopened {
    pub(crate) generation: String,
    pub(crate) round: u32,
}

/// `feed.reopen`: asks the owner again under the id of a card herdr wrote, keeping its
/// earlier rounds and steps (and its work, unless the new card brings its own). Refused
/// while the card's current question is still open. Without `wait` the answer goes back to
/// `asker` like `feed.ask`'s; the earlier answer's reply file goes (herdr kept a copy of
/// it), so the card reads as open. With `wait` the question is one `feed.reply` reads.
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
    if !source_dir.is_dir() || !thread::exists(&source_dir, source, id) {
        return Err(error(
            "feed_card_not_found",
            format!("{source}/{id}: nothing is kept under this id to reopen"),
        ));
    }
    let mut object = checked_question(card)?;
    let live_path = source_dir.join(format!("{id}.json"));
    let question_path = receipts::waiting_dir(&source_dir).join(format!("{id}.json"));
    let current_path = [&question_path, &live_path]
        .into_iter()
        .find(|path| path.is_file());
    let current: Option<serde_json::Value> = match current_path {
        Some(path) => Some(
            read_capped(path)
                .ok()
                .and_then(|raw| serde_json::from_str(&raw).ok())
                .ok_or_else(|| {
                    error("feed_card_invalid", "the card under this id can't be read")
                })?,
        ),
        None => None,
    };
    match &current {
        Some(current) if !herdr_wrote(id, current) => {
            return Err(error(
                "feed_not_herdr_card",
                "this card's publisher writes it: ask again by writing it with a new receipt_generation",
            ))
        }
        None if !(id.starts_with("ask-") || id.starts_with("card-")) => {
            return Err(error(
                "feed_not_herdr_card",
                "no card herdr wrote is kept under this id",
            ))
        }
        _ => {}
    }
    let answers = receipts::answers(&source_dir, source, id);
    let kept = thread::kept_answers(&source_dir, id);
    let reply_path = source_dir.join(format!("{id}{REPLY_SUFFIX}"));
    let previous = current.as_ref().and_then(|current| {
        current["receipt_generation"]
            .as_str()
            .filter(|generation| is_name(generation))
            .map(str::to_owned)
    });
    // The question the card asks now must have been answered (or settled some other way).
    if let (Some(current), Some(path)) = (&current, current_path) {
        let asks = current["actions"]
            .as_array()
            .is_some_and(|actions| !actions.is_empty())
            || current.get("input").is_some_and(|input| !input.is_null());
        let settled = current
            .get("outcome")
            .is_some_and(|outcome| !outcome.is_null())
            || current["expires"]
                .as_str()
                .and_then(|expires| OffsetDateTime::parse(expires, &Rfc3339).ok())
                .is_some_and(|expires| now >= expires);
        let answered = previous
            .as_ref()
            .is_some_and(|generation| answers.iter().any(|(asked, _, _)| asked == generation))
            || (path == &live_path && reply_path.is_file());
        if asks && !settled && !answered {
            return Err(error(
                "feed_round_open",
                "the card's question is still open: the owner answers it first",
            ));
        }
    }
    // The answer the reply file holds is kept in herdr's own folder; without that copy the
    // reply file is the only record of it, and it stays.
    if !wait && reply_path.is_file() {
        let kept_copy = std::fs::read_to_string(&reply_path)
            .ok()
            .as_deref()
            .and_then(answer_of)
            .is_some_and(|answer| {
                source_dir
                    .join(STATE_DIR)
                    .join(format!("{answer}@{id}{REPLY_SUFFIX}"))
                    .is_file()
            });
        if !kept_copy {
            return Err(error(
                "feed_reply_not_kept",
                "the earlier answer's reply file is the only copy of it, so the card can't be asked again here",
            ));
        }
    }
    let mut generations: Vec<String> = answers
        .iter()
        .map(|(generation, _, _)| generation.clone())
        .chain(
            kept.iter()
                .filter_map(|(_, generation, _)| generation.clone()),
        )
        .collect();
    generations.extend(previous.clone());
    generations.sort();
    generations.dedup();
    let rounds = generations.len().max(answers.len().max(kept.len())) as u32;
    let round = rounds + 1;
    let suffix = format!(".r{round}-{}", &answer_id(now)[11..17]);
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
        .or_insert_with(|| serde_json::json!(stamp(now)));
    if !object.contains_key("work") {
        if let Some(work) = current.as_ref().and_then(|current| current.get("work")) {
            object.insert("work".into(), work.clone());
        }
    }
    match asker.filter(|_| !wait) {
        Some(asker) => object.insert("asker".into(), asker),
        None => object.remove("asker"),
    };
    if wait {
        object.remove("receipt_mode");
    } else {
        object.insert("receipt_mode".into(), serde_json::json!(false));
    }
    object.insert("receipt_generation".into(), serde_json::json!(generation));
    object.insert("round".into(), serde_json::json!(round));
    if let Some(previous) = &previous {
        object.insert("reopens".into(), serde_json::json!(previous));
    }
    object.insert(HERDR_CARD.into(), serde_json::json!(true));
    let by = by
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
        .unwrap_or_else(|| source.to_owned());
    object.insert("by".into(), serde_json::json!(by));
    // A card that carried images listed them for its own question; the new one asks
    // without them.
    object.remove("images");
    let bytes = serde_json::to_vec_pretty(&object).expect("card serializes");
    if bytes.len() as u64 > CARD_MAX_BYTES {
        return Err(error("invalid_params", "card is larger than 256 KiB"));
    }
    let target = if wait {
        receipts::create_waiting_dir(&source_dir)
            .map_err(|create| error("feed_write_failed", create.to_string()))?
            .join(format!("{id}.json"))
    } else {
        live_path.clone()
    };
    if !wait {
        let _ = std::fs::remove_file(&reply_path);
    }
    replace_card(&target, &bytes)?;
    if wait && current_path == Some(&live_path) {
        // The question lives in herdr's folder now; the old card would list beside it.
        let _ = std::fs::remove_file(&live_path);
    }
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
        at: None,
        kind: "reopened".to_owned(),
        by: by.chars().take(256).collect(),
        text,
        generation: Some(generation.clone()),
        answer: None,
        meta: Default::default(),
        key: Some(format!("reopened:{generation}")),
    };
    if let Err(err) = trace::append(&source_dir, id, step, now) {
        tracing::warn!(id = %id, error = %err.message, "feed: couldn't record the reopened step");
    }
    Ok(Reopened { generation, round })
}
