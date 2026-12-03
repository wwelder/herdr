//! HerdrUp's feed: cards scripts write to `<config>/feeds/<source>/<id>.json`, and
//! the owner's answers to them. `feed.list` serves the cards unparsed (the app reads
//! them); `feed.act` records an answer in `<id>.reply.json` and runs the source's
//! `on-reply` handler. The script owns the card and herdr owns the reply, so the two
//! never write the same file. `feed.ask` is herdr writing a card itself, for an agent:
//! its answer goes back to the asking pane as a prompt.
//!
//! What the owner has dealt with is kept here too, so every device that reads this machine
//! shows the same. It all lives in `<feeds>/.herdr/`, a folder of herdr's own that only the
//! owner can read, whatever the sources' folders allow: `feed.mark` records the cards they
//! have read in `read`, and an answered card is read. herdr keeps its own copy of each
//! answered card and its answer in `answered/<source>/<id>@<n>.json` (+ `.reply.json`), so
//! the owner can still read both after the card's script has taken the card away. A publisher
//! does nothing for this and may delete or rewrite its card once it has read the answer. An
//! answered card leaves the Feed [`ANSWERED_KEEP`] after its answer.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::api::schema::{
    ErrorBody, ErrorResponse, FeedActParams, FeedCardInfo, FeedMarkParams, ResponseResult,
    SuccessResponse,
};

/// A card is served whole, up to this size; a larger one is listed with an error.
const CARD_MAX_BYTES: u64 = 256 * 1024;
// ponytail: newest-written first with a flat cap, so a flood of info cards could push an
// old unanswered one out; rank answerable cards first if that ever happens.
const MAX_CARDS: usize = 300;
/// How long `on-reply` may run before it is stopped and the answer withdrawn.
const HANDLER_TIMEOUT: Duration = Duration::from_secs(60);
/// The most of the handler's output kept, from its end.
const OUTPUT_MAX_CHARS: usize = 2000;
const REPLY_SUFFIX: &str = ".reply.json";
/// How long an answered card stays in the Feed after its answer.
const ANSWERED_KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// herdr's own folder under the feeds folder. Hidden, so never a source, and outside every
/// source's own folder, which its script may rewrite or empty. Private to the owner.
const STATE_DIR: &str = ".herdr";
/// herdr's copies of answered cards, in [`STATE_DIR`].
const ANSWERED_DIR: &str = "answered";
/// The cards the owner has read, in [`STATE_DIR`]: one JSON `["<source>","<id>"]` a line,
/// oldest first, so any name a folder can hold fits.
const READ_FILE: &str = "read";
/// The longest name `feed.mark` takes: longer than any file name.
const MARK_NAME_MAX: usize = 1024;
// ponytail: the newest 3000 marks; older ones fall off and show unread again (HerdrUp kept
// the same number on the phone). A mark outlives its card, so an id used again starts read.
const READ_MARKS_MAX: usize = 3000;
/// The most cards one `feed.mark` takes: more than a whole `feed.list`.
const MARK_MAX_CARDS: usize = 1000;

pub(crate) fn feeds_dir() -> PathBuf {
    crate::config::config_dir().join("feeds")
}

/// `feed.list`: every `<source>/<id>.json` under `dir`, most recently written first, with
/// its reply and whether the owner has read it. Hidden files (a script's `.id.json.tmp`
/// before its rename) are skipped, so a card is never read half written. A missing folder is
/// an empty list.
///
/// An answered card whose script has taken it away is served from herdr's copy, as
/// `<id>/<n>`: no file is named that, so it is never also a script's card. `<n>` is the Unix
/// second of the answer, or the next one free. While the script's card still carries the
/// answer, that card is the one served and its copy is not: that is the newest copy of the
/// id, and only if it holds the very reply the card has now. A card takes a new answer only
/// once the last one is gone, so an older copy is always an earlier answer, however alike.
/// Answered cards are served for [`ANSWERED_KEEP`] after the answer: herdr's copy is deleted
/// after that (at the next answer), a script's own card is only no longer listed.
pub(crate) fn list(dir: &Path, now: OffsetDateTime) -> Vec<FeedCardInfo> {
    let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
    let mut found = scan_dated(dir);
    let answered_live: std::collections::HashMap<(String, String), String> = found
        .iter()
        .filter_map(|(_, card)| {
            let reply = card.reply.clone()?;
            Some(((card.source.clone(), card.id.clone()), reply))
        })
        .collect();
    found.retain(|(_, card)| {
        card.reply
            .as_deref()
            .and_then(answered_at)
            .is_none_or(|at| at > oldest)
    });
    let kept: Vec<(SystemTime, FeedCardInfo, String, i64)> =
        scan_dated(&dir.join(STATE_DIR).join(ANSWERED_DIR))
            .into_iter()
            .filter_map(|(modified, card)| {
                let (id, at) = kept_name(&card.id)?;
                Some((modified, card, id, at))
            })
            .collect();
    let mut newest: std::collections::HashMap<(String, String), i64> =
        std::collections::HashMap::new();
    for (_, card, id, at) in &kept {
        let newest = newest
            .entry((card.source.clone(), id.clone()))
            .or_insert(*at);
        *newest = (*newest).max(*at);
    }
    for (modified, mut card, id, at) in kept {
        let key = (card.source.clone(), id);
        let still_live =
            newest.get(&key) == Some(&at) && answered_live.get(&key) == card.reply.as_ref();
        if card.reply.is_some() && at > oldest && !still_live {
            card.id = format!("{}/{at}", key.1);
            found.push((modified, card));
        }
    }
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    found.truncate(MAX_CARDS);
    let marks = read_marks(dir);
    found
        .into_iter()
        .map(|(_, mut card)| {
            card.read =
                card.reply.is_some() || marks.contains(&(card.source.clone(), card.id.clone()));
            card
        })
        .collect()
}

/// The card id and `<n>` of one of herdr's copies, from its file name `<id>@<n>`.
fn kept_name(name: &str) -> Option<(String, i64)> {
    let (id, at) = name.rsplit_once('@')?;
    Some((id.to_owned(), at.parse().ok()?))
}

/// Every card under `dir`, newest-written first, uncapped.
fn scan(dir: &Path) -> Vec<FeedCardInfo> {
    let mut found = scan_dated(dir);
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    found.into_iter().map(|(_, card)| card).collect()
}

/// Every card under `dir` with when its file was last written, in no order.
fn scan_dated(dir: &Path) -> Vec<(SystemTime, FeedCardInfo)> {
    let mut found: Vec<(SystemTime, FeedCardInfo)> = Vec::new();
    for source in names(dir) {
        let source_dir = dir.join(&source);
        if !source_dir.is_dir() {
            continue;
        }
        for file in names(&source_dir) {
            let Some(id) = file.strip_suffix(".json") else {
                continue;
            };
            if file.ends_with(REPLY_SUFFIX) {
                continue;
            }
            let path = source_dir.join(&file);
            let modified = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let (card, error) = match read_capped(&path) {
                Ok(text) => (Some(text), None),
                Err(error) => (None, Some(error)),
            };
            let reply =
                std::fs::read_to_string(source_dir.join(format!("{id}{REPLY_SUFFIX}"))).ok();
            found.push((
                modified,
                FeedCardInfo {
                    source: source.clone(),
                    id: id.to_owned(),
                    card,
                    reply,
                    error,
                    read: false,
                },
            ));
        }
    }
    found
}

/// When a reply file says the owner answered, in Unix seconds.
fn answered_at(reply: &str) -> Option<i64> {
    let reply: serde_json::Value = serde_json::from_str(reply).ok()?;
    OffsetDateTime::parse(reply["at"].as_str()?, &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp)
}

/// The `(source, id)` of every card the owner marked read.
fn read_marks(dir: &Path) -> std::collections::HashSet<(String, String)> {
    std::fs::read_to_string(dir.join(STATE_DIR).join(READ_FILE))
        .map(|text| text.lines().filter_map(mark_of).collect())
        .unwrap_or_default()
}

/// One line of the read file.
fn mark_of(line: &str) -> Option<(String, String)> {
    serde_json::from_str(line).ok()
}

/// `feed.mark`: the owner has read `cards` (or, with `read: false`, has not), on whichever
/// device. Kept under a lock in herdr's own folder, so every device that lists the feed agrees.
///
/// Any reference `feed.list` serves is taken, so a client can send a whole listing back: a
/// name is only ever compared with the names listed, never opened. One of herdr's copies of
/// an answered card (`<id>/<n>`) is always read, so a mark for it is taken and not kept.
pub(crate) fn mark(dir: &Path, params: &FeedMarkParams) -> Result<(), ErrorBody> {
    if params.cards.len() > MARK_MAX_CARDS {
        return Err(error(
            "invalid_params",
            format!("at most {MARK_MAX_CARDS} cards at a time"),
        ));
    }
    let named = |name: &str| !name.is_empty() && name.len() <= MARK_NAME_MAX;
    if !params
        .cards
        .iter()
        .all(|card| named(&card.source) && named(&card.id))
    {
        return Err(error(
            "invalid_params",
            format!("source and id must be names of at most {MARK_NAME_MAX} bytes"),
        ));
    }
    // Sorted, and each card once however often it was named.
    let keys: std::collections::BTreeSet<(String, String)> = params
        .cards
        .iter()
        .filter(|card| !card.id.contains('/'))
        .map(|card| (card.source.clone(), card.id.clone()))
        .collect();
    let state = dir.join(STATE_DIR);
    with_lock(&dir.join(".herdr.lock"), || {
        private_dir(&state)?;
        let path = state.join(READ_FILE);
        let mut marks: Vec<(String, String)> = match std::fs::read_to_string(&path) {
            Ok(text) => text.lines().filter_map(mark_of).collect(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        marks.retain(|mark| !keys.contains(mark));
        if params.read {
            marks.extend(keys.iter().cloned());
        }
        let excess = marks.len().saturating_sub(READ_MARKS_MAX);
        marks.drain(..excess);
        let mut text = String::new();
        for (source, id) in &marks {
            text.push_str(&serde_json::json!([source, id]).to_string());
            text.push('\n');
        }
        write_private(&path, text.as_bytes())
    })
    .map_err(|write| error("feed_write_failed", write.to_string()))
}

/// herdr's own copy of an answered card and its answer (see [`list`]), written once the
/// answer stands. Copies older than [`ANSWERED_KEEP`] are deleted on the way.
///
/// The copies are the owner's alone, whatever the source's folder allows: a publisher may
/// have made its source private, and this folder is not its to protect.
fn keep_answered(
    dir: &Path,
    params: &FeedActParams,
    card: &str,
    reply: &[u8],
    now: OffsetDateTime,
) -> std::io::Result<()> {
    let state = dir.join(STATE_DIR);
    let root = state.join(ANSWERED_DIR);
    with_lock(&dir.join(".herdr.lock"), || {
        let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
        for source in names(&root) {
            for file in names(&root.join(&source)) {
                let answered = file
                    .strip_suffix(REPLY_SUFFIX)
                    .or_else(|| file.strip_suffix(".json"))
                    .and_then(kept_name);
                if answered.is_some_and(|(_, at)| at <= oldest) {
                    let _ = std::fs::remove_file(root.join(&source).join(&file));
                }
            }
        }
        let kept = root.join(&params.source);
        private_dir(&state)?;
        private_dir(&root)?;
        private_dir(&kept)?;
        // One name per answer, later than every copy this id already has: [`list`] takes the
        // newest copy of an id for the answer its card carries now.
        let after = names(&kept)
            .iter()
            .filter_map(|file| {
                let name = file
                    .strip_suffix(REPLY_SUFFIX)
                    .or_else(|| file.strip_suffix(".json"))?;
                kept_name(name).filter(|(id, _)| *id == params.id)
            })
            .map(|(_, at)| at + 1)
            .max();
        let at = after.map_or(now.unix_timestamp(), |after| {
            after.max(now.unix_timestamp())
        });
        let name = format!("{}@{at}", params.id);
        // The reply first: a copy is listed once its card is there, and only with its reply.
        write_private(&kept.join(format!("{name}{REPLY_SUFFIX}")), reply)?;
        write_private(&kept.join(format!("{name}.json")), card.as_bytes())
    })
}

/// A folder of herdr's own under the feeds folder, for the owner alone.
fn private_dir(path: &Path) -> std::io::Result<()> {
    match crate::platform::create_remote_private_dir(path) {
        Err(exists) if exists.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        created => created,
    }
}

/// Replaces `path` with `bytes` through a temp file beside it that only the owner can read,
/// on every platform, so a reader never sees half of it. The caller holds the lock that
/// keeps two writers apart.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    // What a write that died left behind: the temp file is created new.
    let _ = std::fs::remove_file(&temp);
    let written = crate::platform::create_config_temporary(&temp, true)
        .and_then(|mut file| file.write_all(bytes))
        .and_then(|()| crate::platform::replace_file(&temp, path));
    if written.is_err() {
        let _ = std::fs::remove_file(&temp);
    }
    written
}

/// How many cards still wait for the owner: they ask something (`actions` or `input`)
/// and have no reply, no `outcome` and have not expired. HerdrUp's `FeedEntry.isPending`
/// is the same rule; the Live Activity shows this count.
///
/// Uncapped: an old open question behind `MAX_CARDS` newer cards still counts.
pub(crate) fn pending_count(dir: &Path, now: OffsetDateTime) -> usize {
    scan(dir)
        .iter()
        .filter_map(|info| waiting(info, now))
        .count()
}

/// The card, when it still waits for the owner (see [`pending_count`]).
fn waiting(info: &FeedCardInfo, now: OffsetDateTime) -> Option<Card> {
    if info.reply.is_some() {
        return None;
    }
    let card = serde_json::from_str::<Card>(info.card.as_deref()?).ok()?;
    let expired = card.expires.as_deref().is_some_and(|expires| {
        OffsetDateTime::parse(expires, &Rfc3339).is_ok_and(|expires| now >= expires)
    });
    ((!card.actions.is_empty() || card.input.is_some()) && card.outcome.is_none() && !expired)
        .then_some(card)
}

/// A card that appeared since the last look and waits for the owner: HerdrUp's one push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewCard {
    pub source: String,
    pub id: String,
    pub title: String,
    pub body: String,
    /// `"urgent": true` in the card: the push is Time Sensitive.
    pub urgent: bool,
}

/// The waiting cards whose `<source>/<id>` `seen` has never recorded, once each: every
/// card id under `dir` is added to `seen` (one per line) under a lock, so of the sessions
/// that look at the same feeds only one gets a card. A card edited, re-published or
/// answered is not new; an archived card has left `dir`. With no `seen` file yet this
/// records what is there and returns nothing, so a first start pushes no backlog.
// ponytail: `seen` keeps every id it was given; about 40 bytes a card, so years of cards
// are a few MB. Drop ids gone from `dir` for a month if it ever matters.
pub(crate) fn new_cards(dir: &Path, seen: &Path, now: OffsetDateTime) -> Vec<NewCard> {
    let claimed = with_lock(&seen.with_file_name(".feeds-pushed.lock"), || {
        let known = match std::fs::read_to_string(seen) {
            Ok(text) => Some(text),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => None,
            Err(err) => return Err(err),
        };
        let cards = scan(dir);
        let mut ids: std::collections::BTreeSet<String> = known
            .iter()
            .flat_map(|text| text.lines())
            .map(str::to_owned)
            .collect();
        // One id per line: a name with a line break would never match itself again, so it
        // is skipped (never pushed) rather than pushed on every look.
        let fresh: Vec<FeedCardInfo> = cards
            .into_iter()
            .map(|info| (format!("{}/{}", info.source, info.id), info))
            .filter(|(key, _)| !key.contains(['\n', '\r']))
            .filter_map(|(key, info)| ids.insert(key).then_some(info))
            .collect();
        if fresh.is_empty() && known.is_some() {
            return Ok(Vec::new());
        }
        let mut text = ids.into_iter().collect::<Vec<_>>().join("\n");
        text.push('\n');
        let temp = seen.with_file_name(format!(".feeds-pushed.{}.tmp", std::process::id()));
        std::fs::write(&temp, text)?;
        std::fs::rename(&temp, seen)?;
        Ok(if known.is_some() { fresh } else { Vec::new() })
    });
    let fresh = match claimed {
        Ok(fresh) => fresh,
        Err(err) => {
            tracing::warn!(error = %err, "feed: couldn't record the cards seen; no card push");
            return Vec::new();
        }
    };
    fresh
        .iter()
        .filter_map(|info| {
            let card = waiting(info, now)?;
            let text = |value: &Option<serde_json::Value>| {
                value
                    .as_ref()
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            };
            Some(NewCard {
                source: info.source.clone(),
                id: info.id.clone(),
                body: text(&card.summary)
                    .or_else(|| text(&card.body))
                    .unwrap_or_default(),
                title: card.title,
                urgent: card.urgent == Some(serde_json::Value::Bool(true)),
            })
        })
        .collect()
}

fn with_lock<T>(path: &Path, operation: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path)?;
    lock.lock()?;
    operation()
}

/// `feed.act`, answered on the API connection thread so a slow handler never holds up
/// the app loop.
pub(crate) fn act_response(request_id: String, params: &FeedActParams) -> String {
    match act(
        &feeds_dir(),
        params,
        HANDLER_TIMEOUT,
        OffsetDateTime::now_utc(),
    ) {
        Ok(output) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedAct { output },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.act response serializes")
}

/// `feed.mark` and `feed.pending`, answered on the API connection thread like `feed.act`:
/// they read and write files, which the app loop should not wait for.
pub(crate) fn mark_response(request_id: String, params: &FeedMarkParams) -> String {
    match mark(&feeds_dir(), params) {
        Ok(()) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedMarked {},
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.mark response serializes")
}

pub(crate) fn pending_response(request_id: String) -> String {
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::FeedPending {
            pending: pending_count(&feeds_dir(), OffsetDateTime::now_utc()),
        },
    })
    .expect("feed.pending response serializes")
}

/// `feed.ask`: writes `card` as `<source>/<id>.json` for the owner to answer, stamped
/// with `date` (when it has none) and `asker`, the pane the answer goes back to. Returns
/// the new id. The card must ask something: `actions` (each with an `id` and a
/// `label`) or `input`.
pub(crate) fn ask(
    dir: &Path,
    source: &str,
    mut card: serde_json::Value,
    asker: Option<serde_json::Value>,
    now: OffsetDateTime,
) -> Result<String, ErrorBody> {
    if !is_name(source) {
        return Err(error("invalid_params", "source must be a plain file name"));
    }
    let checked: Card = serde_json::from_value(card.clone())
        .map_err(|parse| error("invalid_params", format!("card: {parse}")))?;
    let Some(object) = card.as_object_mut() else {
        return Err(error("invalid_params", "card must be a JSON object"));
    };
    if checked.title.trim().is_empty() {
        return Err(error("invalid_params", "card needs a title"));
    }
    if checked.actions.is_empty() && checked.input.is_none() {
        return Err(error(
            "invalid_params",
            "card must ask something: actions, input, or both",
        ));
    }
    if checked
        .actions
        .iter()
        .any(|action| action.id.trim().is_empty() || action.label.trim().is_empty())
    {
        return Err(error(
            "invalid_params",
            "every action needs an id and a label",
        ));
    }
    if let Some(expires) = &checked.expires {
        OffsetDateTime::parse(expires, &Rfc3339)
            .map_err(|parse| error("invalid_params", format!("expires: {parse}")))?;
    }
    object.remove("outcome");
    object
        .entry("date")
        .or_insert_with(|| serde_json::json!(stamp(now)));
    match asker {
        Some(asker) => object.insert("asker".into(), asker),
        None => object.remove("asker"),
    };
    let bytes = serde_json::to_vec_pretty(&card).expect("card serializes");
    if bytes.len() as u64 > CARD_MAX_BYTES {
        return Err(error("invalid_params", "card is larger than 256 KiB"));
    }
    let id = crate::persist::gram::new_id().replacen("gram-", "ask-", 1);
    let source_dir = dir.join(source);
    std::fs::create_dir_all(&source_dir)
        .map_err(|create| error("feed_write_failed", create.to_string()))?;
    write_once(&source_dir.join(format!("{id}.json")), &bytes)?;
    Ok(id)
}

/// What `feed.act` checks of a card; the app reads the rest.
#[derive(Deserialize)]
struct Card {
    #[serde(default)]
    title: String,
    #[serde(default)]
    actions: Vec<CardAction>,
    /// The text field's placeholder: present when the card takes text.
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    expires: Option<String>,
    /// Set by the card's script once it settled the question some other way.
    #[serde(default)]
    outcome: Option<serde_json::Value>,
    /// Set by `feed.ask`: the agent waiting for the answer.
    #[serde(default)]
    asker: Option<Asker>,
    /// What a new card's push says under the title: `summary`, else `body`. Loose
    /// types, so a card that writes something else here still parses.
    #[serde(default)]
    summary: Option<serde_json::Value>,
    #[serde(default)]
    body: Option<serde_json::Value>,
    /// `true` makes the new card's push Time Sensitive.
    #[serde(default)]
    urgent: Option<serde_json::Value>,
}

#[derive(Deserialize)]
struct CardAction {
    id: String,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct Asker {
    session: String,
    pane_id: String,
    #[serde(default)]
    agent: String,
}

/// Checks the answer against the card, writes `<id>.reply.json` once, then runs
/// `<source>/on-reply <card path>` with the reply on stdin. A handler that fails or
/// overruns `timeout` withdraws the reply, so the card is still open to a retry. An answer
/// that stands is also kept in herdr's own copy of the card ([`keep_answered`]).
fn act(
    dir: &Path,
    params: &FeedActParams,
    timeout: Duration,
    now: OffsetDateTime,
) -> Result<Option<String>, ErrorBody> {
    let mut answered = None;
    let output = answer(dir, params, timeout, now, &mut answered)?;
    if let Some((card, reply)) = answered {
        // The answer is recorded either way; without the copy the card only leaves the
        // Feed when its script removes it, as it did before.
        if let Err(err) = keep_answered(dir, params, &card, &reply, now) {
            tracing::warn!(error = %err, "feed: couldn't keep a copy of the answered card");
        }
    }
    Ok(output)
}

/// [`act`] without the copy: `answered` gets the card as the owner saw it and their reply
/// once the reply file is written.
fn answer(
    dir: &Path,
    params: &FeedActParams,
    timeout: Duration,
    now: OffsetDateTime,
    answered: &mut Option<(String, Vec<u8>)>,
) -> Result<Option<String>, ErrorBody> {
    if !is_name(&params.source) || !is_name(&params.id) || params.id.ends_with(".reply") {
        return Err(error(
            "invalid_params",
            "source and id must be plain file names",
        ));
    }
    let source_dir = dir.join(&params.source);
    let card_path = source_dir.join(format!("{}.json", params.id));
    let text = read_capped(&card_path).map_err(|message| {
        error(
            "feed_card_not_found",
            format!("{}/{}: {message}", params.source, params.id),
        )
    })?;
    let card: Card = serde_json::from_str(&text)
        .map_err(|parse| error("feed_card_invalid", parse.to_string()))?;
    let card_text = text;
    let text = params
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    match &params.action {
        Some(action) if !card.actions.iter().any(|offered| &offered.id == action) => {
            return Err(error(
                "feed_invalid_action",
                format!("the card has no action {action:?}"),
            ));
        }
        None if text.is_none() => {
            return Err(error("invalid_params", "an action or text is required"));
        }
        _ => {}
    }
    let handler = source_dir.join("on-reply");
    if text.is_some() && card.input.is_none() {
        if card.actions.is_empty() {
            return Err(error("invalid_params", "the card takes no text"));
        }
        // The owner may answer a card that offered only choices in their own words: an
        // asking agent reads them, and so does a script that reads the reply file. A
        // handler was written for the choices alone; it would report success and the
        // words would be lost.
        if is_executable(&handler) {
            return Err(error(
                "invalid_params",
                "this card is answered by a script that takes only its choices",
            ));
        }
    }
    if let Some(expires) = &card.expires {
        let expires = OffsetDateTime::parse(expires, &Rfc3339)
            .map_err(|parse| error("feed_card_invalid", format!("expires: {parse}")))?;
        if now >= expires {
            return Err(error("feed_expired", "the card has expired"));
        }
    }

    let reply = serde_json::to_vec(&serde_json::json!({
        "action": params.action,
        "text": text,
        "at": stamp(now),
    }))
    .expect("reply serializes");
    let reply_path = source_dir.join(format!("{}{REPLY_SUFFIX}", params.id));
    write_once(&reply_path, &reply)?;
    *answered = Some((card_text, reply.clone()));

    if is_executable(&handler) {
        return run_handler(&handler, &card_path, &reply, timeout).map_err(|message| {
            let _ = std::fs::remove_file(&reply_path);
            error("feed_handler_failed", message)
        });
    }
    let Some(asker) = &card.asker else {
        return Ok(None);
    };
    let label = params.action.as_ref().map(|action| {
        card.actions
            .iter()
            .find(|offered| &offered.id == action)
            .map_or(action.as_str(), |offered| offered.label.as_str())
    });
    // Words alone, on a card that offered choices: the owner picked none of them.
    let label = label.or((!card.actions.is_empty()).then_some("none of the choices you offered"));
    let prompt = answer_prompt(&params.source, &params.id, &card.title, label, text);
    let agent = if asker.agent.is_empty() {
        asker.pane_id.as_str()
    } else {
        asker.agent.as_str()
    };
    match deliver(asker, &prompt, timeout) {
        Ok(()) => Ok(Some(format!("Sent to {agent}"))),
        // The answer stays: the card is closed with why, rather than left asking.
        Err(why) => {
            let outcome = format!("Not delivered: {agent} {why}");
            let _ = set_outcome(&card_path, &outcome);
            Ok(Some(outcome))
        }
    }
}

/// The prompt the asking agent gets: which card, and what the owner chose and wrote.
fn answer_prompt(
    source: &str,
    id: &str,
    title: &str,
    label: Option<&str>,
    text: Option<&str>,
) -> String {
    let mut prompt =
        format!("[HerdrUp] The owner answered your question {source}/{id} \"{title}\":");
    if let Some(label) = label {
        prompt.push_str(&format!(" {label}."));
    }
    if let Some(text) = text {
        prompt.push_str(&format!(" They wrote: \"{text}\""));
    }
    prompt
}

/// Submits `prompt` to the asking pane with `herdr --session <session> agent prompt`:
/// a CLI call rather than in-process, since the asker may be in another session's daemon.
fn deliver(asker: &Asker, prompt: &str, timeout: Duration) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|exe| format!("couldn't be reached ({exe})"))?;
    let mut child = Command::new(exe)
        .args([
            "--session",
            &asker.session,
            "agent",
            "prompt",
            &asker.pane_id,
            prompt,
        ])
        // The daemon's own socket must not override `--session`.
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_SESSION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|spawn| format!("couldn't be reached ({spawn})"))?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("didn't take the answer in time".into());
            }
            Err(wait) => return Err(format!("couldn't be reached ({wait})")),
        }
    };
    let stdout = stdout
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    let stderr = stderr
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    // The CLI prints an error response (and may still exit 0) when the pane is gone.
    let refused = [&stdout, &stderr].into_iter().find_map(|said| {
        serde_json::from_str::<serde_json::Value>(said)
            .ok()
            .and_then(|response| response["error"]["message"].as_str().map(str::to_owned))
    });
    if status.success() && refused.is_none() {
        return Ok(());
    }
    let said = refused.unwrap_or_else(|| [stdout.trim(), stderr.trim()].join(" "));
    Err(format!("couldn't be reached ({})", tail(said.trim())))
}

/// Records `outcome` in the card herdr wrote (`feed.ask`), atomically.
fn set_outcome(card_path: &Path, outcome: &str) -> std::io::Result<()> {
    let mut card: serde_json::Value = serde_json::from_slice(&std::fs::read(card_path)?)?;
    if let Some(object) = card.as_object_mut() {
        object.insert("outcome".into(), serde_json::json!(outcome));
    }
    let name = card_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("card");
    let temp = card_path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::to_vec_pretty(&card)?)?;
    std::fs::rename(&temp, card_path)
}

/// Whole seconds: every ISO 8601 reader takes them.
fn stamp(now: OffsetDateTime) -> String {
    now.replace_nanosecond(0)
        .unwrap_or(now)
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// Writes `bytes` to `path` only if nothing is there yet, atomically: a temp file is
/// hard-linked into place, which fails when `path` exists. A double tap can't answer
/// twice, and a script never reads half a reply.
fn write_once(path: &Path, bytes: &[u8]) -> Result<(), ErrorBody> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("reply");
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let temp = path.with_file_name(format!(".{name}.{}.{nanos}.tmp", std::process::id()));
    std::fs::write(&temp, bytes).map_err(|write| error("feed_write_failed", write.to_string()))?;
    let linked = std::fs::hard_link(&temp, path);
    let _ = std::fs::remove_file(&temp);
    match linked {
        Ok(()) => Ok(()),
        Err(link) if link.kind() == std::io::ErrorKind::AlreadyExists => Err(error(
            "feed_already_answered",
            "this card was already answered",
        )),
        Err(link) => Err(error("feed_write_failed", link.to_string())),
    }
}

fn run_handler(
    handler: &Path,
    card: &Path,
    reply: &[u8],
    timeout: Duration,
) -> Result<Option<String>, String> {
    let mut child = Command::new(handler)
        .arg(card)
        .current_dir(handler.parent().unwrap_or(Path::new("/")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|spawn| format!("on-reply didn't start: {spawn}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        // A few hundred bytes: the pipe holds them even if the handler never reads.
        let _ = stdin.write_all(reply);
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "on-reply ran longer than {} s and was stopped",
                    timeout.as_secs()
                ));
            }
            Err(wait) => return Err(wait.to_string()),
        }
    };
    // Something the handler left running in the background may still hold its pipes.
    let collect = |pipe: mpsc::Receiver<String>| {
        pipe.recv_timeout(Duration::from_secs(2))
            .unwrap_or_default()
    };
    let (stdout, stderr) = (collect(stdout), collect(stderr));
    if status.success() {
        let output = tail(&stdout);
        return Ok((!output.is_empty()).then_some(output));
    }
    let said = if stderr.trim().is_empty() {
        &stdout
    } else {
        &stderr
    };
    Err(format!("on-reply failed ({status}): {}", tail(said)))
}

/// Reads a pipe to its end (at most 1 MiB) on its own thread, so a chatty handler never
/// blocks on a full pipe while we wait for it.
fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe {
            let _ = pipe.take(1024 * 1024).read_to_end(&mut bytes);
        }
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    rx
}

fn tail(text: &str) -> String {
    let text = text.trim();
    let count = text.chars().count();
    if count <= OUTPUT_MAX_CHARS {
        return text.to_owned();
    }
    format!(
        "…{}",
        text.chars()
            .skip(count - OUTPUT_MAX_CHARS)
            .collect::<String>()
    )
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// A plain file name: not empty, not hidden, no separators.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
}

/// Visible entry names of `dir`, sorted; none when it can't be read.
fn names(dir: &Path) -> Vec<String> {
    let Ok(read_dir) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    let mut names: Vec<String> = read_dir
        .flatten()
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| !name.starts_with('.'))
        .collect();
    names.sort();
    names
}

fn read_capped(path: &Path) -> Result<String, String> {
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => Err("not a file".to_owned()),
        Ok(meta) if meta.len() > CARD_MAX_BYTES => {
            Err(format!("larger than {} KiB", CARD_MAX_BYTES / 1024))
        }
        Ok(_) => std::fs::read_to_string(path).map_err(|read| read.to_string()),
        Err(missing) => Err(missing.to_string()),
    }
}

fn error(code: &str, message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        code: code.to_owned(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("herdr-feed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn params(id: &str, action: Option<&str>, text: Option<&str>) -> FeedActParams {
        FeedActParams {
            source: "kg".to_owned(),
            id: id.to_owned(),
            action: action.map(str::to_owned),
            text: text.map(str::to_owned),
        }
    }

    fn at(rfc3339: &str) -> OffsetDateTime {
        OffsetDateTime::parse(rfc3339, &Rfc3339).unwrap()
    }

    const NOW: &str = "2026-11-05T12:00:00Z";
    const CARD: &str = r#"{"title":"Add?","actions":[{"id":"add","label":"Add"},{"id":"skip","label":"Skip"}],"input":"Why?","expires":"2026-11-06T00:00:00Z"}"#;

    #[test]
    fn pending_counts_open_questions_only() {
        let dir = temp_dir("pending");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("open.json"), CARD).unwrap();
        std::fs::write(kg.join("answered.json"), CARD).unwrap();
        std::fs::write(kg.join("answered.reply.json"), r#"{"action":"add"}"#).unwrap();
        std::fs::write(kg.join("settled.json"), r#"{"input":"?","outcome":"done"}"#).unwrap();
        std::fs::write(kg.join("info.json"), r#"{"title":"just news"}"#).unwrap();
        std::fs::write(kg.join("text.json"), r#"{"input":"Why?"}"#).unwrap();
        assert_eq!(pending_count(&dir, at(NOW)), 2);
        assert_eq!(
            pending_count(&dir, at("2026-11-06T00:00:00Z")),
            1,
            "an expired card no longer waits"
        );
    }

    #[test]
    fn new_cards_are_new_ids_that_wait_once_and_a_first_look_pushes_no_backlog() {
        let dir = temp_dir("new-cards");
        let fleet = dir.join("fleet");
        std::fs::create_dir_all(&fleet).unwrap();
        let seen = dir.join("feeds-pushed");
        std::fs::write(fleet.join("old.json"), CARD).unwrap();
        assert_eq!(
            new_cards(&dir, &seen, at(NOW)),
            vec![],
            "the backlog is only recorded"
        );

        std::fs::write(
            fleet.join("q-1.json"),
            r#"{"title":"Ship?","summary":"PR 7 is green","input":"Say","urgent":true}"#,
        )
        .unwrap();
        std::fs::write(
            fleet.join("q-2.json"),
            r#"{"title":"Merge?","body":"b","actions":[{"id":"y","label":"Yes"}]}"#,
        )
        .unwrap();
        std::fs::write(fleet.join("digest.json"), r#"{"title":"news"}"#).unwrap();
        std::fs::write(fleet.join("done.json"), CARD).unwrap();
        std::fs::write(fleet.join("done.reply.json"), r#"{"action":"add"}"#).unwrap();
        let mut added = new_cards(&dir, &seen, at(NOW));
        added.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            added,
            vec![
                NewCard {
                    source: "fleet".into(),
                    id: "q-1".into(),
                    title: "Ship?".into(),
                    body: "PR 7 is green".into(),
                    urgent: true,
                },
                NewCard {
                    source: "fleet".into(),
                    id: "q-2".into(),
                    title: "Merge?".into(),
                    body: "b".into(),
                    urgent: false,
                },
            ],
            "info and answered cards never push"
        );

        // Re-published, edited, or turned into a question later: not new.
        std::fs::write(
            fleet.join("q-1.json"),
            r#"{"title":"Ship now?","input":"Say"}"#,
        )
        .unwrap();
        std::fs::write(fleet.join("digest.json"), r#"{"title":"news","input":"?"}"#).unwrap();
        assert_eq!(new_cards(&dir, &seen, at(NOW)), vec![]);
    }

    #[test]
    fn list_serves_cards_with_their_replies_newest_first() {
        let dir = temp_dir("list");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::create_dir_all(dir.join("oura")).unwrap();
        std::fs::write(kg.join("a.json"), CARD).unwrap();
        std::fs::write(kg.join("a.reply.json"), r#"{"action":"add"}"#).unwrap();
        std::fs::write(kg.join(".b.json.tmp"), "{").unwrap();
        std::fs::write(kg.join("on-reply"), "#!/bin/sh").unwrap();
        std::fs::write(dir.join("oura").join("night.json"), "{}").unwrap();
        std::fs::write(
            dir.join("oura").join("big.json"),
            vec![b' '; CARD_MAX_BYTES as usize + 1],
        )
        .unwrap();
        std::fs::write(dir.join("stray.json"), "{}").unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        std::fs::File::options()
            .write(true)
            .open(kg.join("a.json"))
            .unwrap()
            .set_modified(old)
            .unwrap();

        let cards = list(&dir, at(NOW));
        let keys: Vec<String> = cards
            .iter()
            .map(|card| format!("{}/{}", card.source, card.id))
            .collect();
        assert_eq!(keys, vec!["oura/big", "oura/night", "kg/a"]);
        assert_eq!(cards[0].error.as_deref(), Some("larger than 256 KiB"));
        assert_eq!(cards[1].card.as_deref(), Some("{}"));
        assert_eq!(cards[1].reply, None);
        assert_eq!(cards[2].reply.as_deref(), Some(r#"{"action":"add"}"#));
        assert!(list(&dir.join("missing"), at(NOW)).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_mark_is_served_to_every_lister_and_an_answered_card_is_read() {
        let dir = temp_dir("marks");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("news.json"), r#"{"title":"news"}"#).unwrap();
        std::fs::write(kg.join("more.json"), r#"{"title":"more"}"#).unwrap();
        std::fs::write(kg.join("asked.json"), CARD).unwrap();
        std::fs::write(kg.join("asked.reply.json"), r#"{"action":"add"}"#).unwrap();
        let read = |dir: &Path| -> Vec<String> {
            let mut read: Vec<String> = list(dir, at(NOW))
                .into_iter()
                .filter(|card| card.read)
                .map(|card| card.id)
                .collect();
            read.sort();
            read
        };
        let cards = |ids: &[&str], read: bool| FeedMarkParams {
            cards: ids
                .iter()
                .map(|id| crate::api::schema::FeedCardRef {
                    source: "kg".to_owned(),
                    id: (*id).to_owned(),
                })
                .collect(),
            read,
        };
        assert_eq!(read(&dir), vec!["asked"], "answered is read, unasked");

        mark(&dir, &cards(&["news", "more", "news"], true)).unwrap();
        assert_eq!(read(&dir), vec!["asked", "more", "news"]);
        mark(&dir, &cards(&["more", "gone"], false)).unwrap();
        assert_eq!(read(&dir), vec!["asked", "news"]);
        assert_eq!(
            std::fs::read_to_string(dir.join(".herdr/read")).unwrap(),
            "[\"kg\",\"news\"]\n",
            "one line a card, however often it was marked"
        );

        // Every reference `feed.list` can serve is taken, so a whole listing can be sent
        // back: a long name, one of herdr's copies of an answered card (always read, so not
        // kept), and a name no file has.
        let long = "名".repeat(80);
        std::fs::write(kg.join(format!("{long}.json")), r#"{"title":"long"}"#).unwrap();
        // (300 bytes: a name APFS and NTFS hold, and one this test does not ask the disk for.)
        let longer = "名".repeat(100);
        mark(
            &dir,
            &cards(&[&long, &longer, "asked/1793880000", "../nowhere"], true),
        )
        .unwrap();
        assert_eq!(read(&dir), vec!["asked", "news", long.as_str()]);
        assert!(std::fs::read_to_string(dir.join(".herdr/read"))
            .unwrap()
            .contains(&longer));
        assert!(!std::fs::read_to_string(dir.join(".herdr/read"))
            .unwrap()
            .contains("1793880000"));
        assert!(!dir.join("nowhere").exists());
        #[cfg(unix)]
        {
            // A line break in a file's name is one mark, not two lines.
            std::fs::write(kg.join("two\nlines.json"), r#"{"title":"two"}"#).unwrap();
            mark(&dir, &cards(&["two\nlines"], true)).unwrap();
            assert_eq!(
                read(&dir),
                vec!["asked", "news", "two\nlines", long.as_str()]
            );
        }

        assert_eq!(
            mark(&dir, &cards(&[""], true)).unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            mark(&dir, &cards(&[&"x".repeat(1025)], true))
                .unwrap_err()
                .code,
            "invalid_params"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answered_card_outlives_its_script_removing_it_and_leaves_after_thirty_days() {
        let dir = temp_dir("answered");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        let ids = |now: &str| -> Vec<String> {
            list(&dir, at(now))
                .into_iter()
                .map(|card| card.id)
                .collect()
        };

        act(
            &dir,
            &params("q", Some("add"), None),
            Duration::from_secs(5),
            at(NOW),
        )
        .unwrap();
        assert_eq!(ids(NOW), vec!["q"], "the script's card, not a second copy");

        // The publisher has read the answer and takes its card and the reply away.
        std::fs::remove_file(kg.join("q.json")).unwrap();
        std::fs::remove_file(kg.join("q.reply.json")).unwrap();
        let stamp = at(NOW).unix_timestamp();
        let kept = list(&dir, at(NOW));
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].id, format!("q/{stamp}"));
        assert_eq!(kept[0].card.as_deref(), Some(CARD));
        assert!(kept[0]
            .reply
            .as_deref()
            .unwrap()
            .contains(r#""action":"add""#));
        assert!(kept[0].read);
        assert_eq!(pending_count(&dir, at(NOW)), 0);

        // The same id asked again is a new question beside the old answer.
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        let mut both = ids(NOW);
        both.sort();
        assert_eq!(both, vec!["q".to_owned(), format!("q/{stamp}")]);
        assert_eq!(pending_count(&dir, at(NOW)), 1);

        // Answered again within the same second, with the same answer: while its script
        // keeps the card, the first answer is still history and only the second is the card.
        act(
            &dir,
            &params("q", Some("add"), None),
            Duration::from_secs(5),
            at(NOW),
        )
        .unwrap();
        let mut both = ids(NOW);
        both.sort();
        assert_eq!(both, vec!["q".to_owned(), format!("q/{stamp}")]);
        // And with the card gone, both answers are history.
        std::fs::remove_file(kg.join("q.json")).unwrap();
        std::fs::remove_file(kg.join("q.reply.json")).unwrap();
        let mut answers = ids(NOW);
        answers.sort();
        assert_eq!(
            answers,
            vec![format!("q/{stamp}"), format!("q/{}", stamp + 1)]
        );
        let second = dir
            .join(".herdr/answered/kg")
            .join(format!("q@{}.json", stamp + 1));
        std::fs::remove_file(&second).unwrap();
        std::fs::remove_file(second.with_extension("reply.json")).unwrap();

        // An answer herdr has no copy of (its script wrote the reply itself) hides nothing.
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        std::fs::write(kg.join("q.reply.json"), format!(r#"{{"at":"{NOW}"}}"#)).unwrap();
        let mut served = ids(NOW);
        served.sort();
        assert_eq!(served, vec!["q".to_owned(), format!("q/{stamp}")]);
        std::fs::remove_file(kg.join("q.json")).unwrap();
        std::fs::remove_file(kg.join("q.reply.json")).unwrap();

        // A script's own card with a name like a copy's file is one more card.
        std::fs::write(kg.join(format!("q@{stamp}.json")), r#"{"title":"mine"}"#).unwrap();
        let mut served = ids(NOW);
        served.sort();
        assert_eq!(served, vec![format!("q/{stamp}"), format!("q@{stamp}")]);
        std::fs::remove_file(kg.join(format!("q@{stamp}.json"))).unwrap();

        assert_eq!(ids("2026-12-05T11:59:59Z"), vec![format!("q/{stamp}")]);
        assert!(ids("2026-12-05T12:00:00Z").is_empty(), "thirty days on");

        // A card its script keeps is no longer listed either, and the next answer
        // deletes herdr's old copy.
        std::fs::write(kg.join("old.json"), CARD).unwrap();
        std::fs::write(kg.join("old.reply.json"), format!(r#"{{"at":"{NOW}"}}"#)).unwrap();
        std::fs::write(kg.join("r.json"), r#"{"input":"?"}"#).unwrap();
        let later = "2026-12-06T12:00:00Z";
        act(
            &dir,
            &params("r", None, Some("yes")),
            Duration::from_secs(5),
            at(later),
        )
        .unwrap();
        assert_eq!(ids(later), vec!["r"]);
        assert_eq!(
            names(&dir.join(".herdr/answered/kg")),
            vec![
                format!("r@{}.json", at(later).unix_timestamp()),
                format!("r@{}.reply.json", at(later).unix_timestamp()),
            ]
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn what_herdr_keeps_of_a_private_source_is_the_owners_alone() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::set_permissions(&kg, std::fs::Permissions::from_mode(0o700)).unwrap();
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        act(
            &dir,
            &params("q", Some("add"), None),
            Duration::from_secs(5),
            at(NOW),
        )
        .unwrap();
        mark(
            &dir,
            &FeedMarkParams {
                cards: vec![crate::api::schema::FeedCardRef {
                    source: "kg".to_owned(),
                    id: "q".to_owned(),
                }],
                read: true,
            },
        )
        .unwrap();
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        let kept = dir.join(".herdr/answered/kg");
        assert_eq!(mode(&dir.join(".herdr")), 0o700);
        assert_eq!(mode(&dir.join(".herdr/answered")), 0o700);
        assert_eq!(mode(&kept), 0o700);
        let files = names(&kept);
        assert_eq!(files.len(), 2);
        for file in files {
            assert_eq!(mode(&kept.join(file)), 0o600);
        }
        assert_eq!(mode(&dir.join(".herdr/read")), 0o600);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_withdrawn_answer_keeps_no_copy() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("withdrawn");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        std::fs::write(kg.join("on-reply"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(kg.join("on-reply"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let failed = act(
            &dir,
            &params("q", Some("add"), None),
            Duration::from_secs(5),
            at(NOW),
        );
        assert_eq!(failed.unwrap_err().code, "feed_handler_failed");
        assert!(names(&dir.join(".herdr/answered")).is_empty());
        assert_eq!(pending_count(&dir, at(NOW)), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn act_records_one_answer_and_refuses_what_the_card_does_not_offer() {
        let dir = temp_dir("act");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("a.json"), CARD).unwrap();
        std::fs::write(kg.join("info.json"), r#"{"title":"Sleep"}"#).unwrap();
        let act = |p: FeedActParams, now: &str| act(&dir, &p, HANDLER_TIMEOUT, at(now));
        let code = |result: Result<Option<String>, ErrorBody>| result.unwrap_err().code;

        assert_eq!(
            code(act(params("../a", Some("add"), None), NOW)),
            "invalid_params"
        );
        assert_eq!(
            code(act(params("nope", Some("add"), None), NOW)),
            "feed_card_not_found"
        );
        assert_eq!(
            code(act(params("a", Some("buy"), None), NOW)),
            "feed_invalid_action"
        );
        assert_eq!(
            code(act(params("a", None, Some("  ")), NOW)),
            "invalid_params"
        );
        assert_eq!(
            code(act(params("info", None, Some("hi")), NOW)),
            "invalid_params"
        );
        // Choices only: the owner may still answer in their own words.
        std::fs::write(
            kg.join("pick.json"),
            r#"{"title":"Which?","actions":[{"id":"a","label":"A"},{"id":"b","label":"B"}]}"#,
        )
        .unwrap();
        assert_eq!(
            act(params("pick", None, Some("neither, try C")), NOW).unwrap(),
            None
        );
        let reply: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(kg.join("pick.reply.json")).unwrap())
                .unwrap();
        assert_eq!(reply["action"], serde_json::Value::Null);
        assert_eq!(reply["text"], "neither, try C");
        assert_eq!(
            code(act(params("a", Some("add"), None), "2026-11-06T00:00:00Z")),
            "feed_expired"
        );

        assert_eq!(
            act(
                params("a", Some("skip"), Some(" dup ")),
                "2026-11-05T12:00:00.25Z"
            )
            .unwrap(),
            None
        );
        let reply: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(kg.join("a.reply.json")).unwrap())
                .unwrap();
        assert_eq!(reply["action"], "skip");
        assert_eq!(reply["text"], "dup");
        assert_eq!(reply["at"], "2026-11-05T12:00:00Z");
        assert_eq!(
            code(act(params("a", Some("add"), None), NOW)),
            "feed_already_answered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_or_slow_handler_withdraws_the_answer() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("handler");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("a.json"), CARD).unwrap();
        let handler = kg.join("on-reply");
        let install = |script: &str| {
            std::fs::write(&handler, script).unwrap();
            std::fs::set_permissions(&handler, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let run = |timeout| act(&dir, &params("a", Some("add"), None), timeout, at(NOW));

        install("#!/bin/sh\necho broker down >&2\nexit 3\n");
        let failed = run(HANDLER_TIMEOUT).unwrap_err();
        assert_eq!(failed.code, "feed_handler_failed");
        assert!(
            failed.message.ends_with("broker down"),
            "{}",
            failed.message
        );
        assert!(!kg.join("a.reply.json").exists());

        install("#!/bin/sh\nsleep 5\n");
        assert_eq!(
            run(Duration::from_millis(200)).unwrap_err().code,
            "feed_handler_failed"
        );
        assert!(!kg.join("a.reply.json").exists());

        // A handler takes text only on a card that asked for it.
        std::fs::write(
            kg.join("pick.json"),
            r#"{"title":"Which?","actions":[{"id":"a","label":"A"}]}"#,
        )
        .unwrap();
        install("#!/bin/sh\nexit 0\n");
        let refused = act(
            &dir,
            &params("pick", None, Some("neither")),
            HANDLER_TIMEOUT,
            at(NOW),
        )
        .unwrap_err();
        assert_eq!(refused.code, "invalid_params");
        assert!(!kg.join("pick.reply.json").exists());

        install("#!/bin/sh\nread reply\necho \"$1\" >/dev/null\necho \"ordered: $reply\"\n");
        let output = run(HANDLER_TIMEOUT).unwrap().unwrap();
        assert!(
            output.starts_with("ordered: {\"action\":\"add\""),
            "{output}"
        );
        assert!(kg.join("a.reply.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_writes_a_question_for_the_asker_and_refuses_one_that_asks_nothing() {
        let dir = temp_dir("ask");
        let asker = serde_json::json!({"session": "work", "pane_id": "w1:p2", "agent": "jarvis"});
        let card: serde_json::Value = serde_json::from_str(CARD).unwrap();
        let mut stale = card.clone();
        stale["outcome"] = serde_json::json!("done already");
        let id = ask(&dir, "agents", stale, Some(asker.clone()), at(NOW)).unwrap();
        assert!(id.starts_with("ask-"), "{id}");
        let written: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.join("agents").join(format!("{id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(written["title"], "Add?");
        assert_eq!(written["date"], NOW);
        assert_eq!(written["asker"], asker);
        assert!(written.get("outcome").is_none());

        let refused = |card: serde_json::Value, source: &str| {
            ask(&dir, source, card, None, at(NOW)).unwrap_err().code
        };
        assert_eq!(
            refused(serde_json::json!({"title": "FYI"}), "agents"),
            "invalid_params"
        );
        assert_eq!(
            refused(
                serde_json::json!({"actions": [{"id": "ok", "label": "OK"}]}),
                "agents"
            ),
            "invalid_params"
        );
        assert_eq!(
            refused(
                serde_json::json!({"title": "Go?", "actions": [{"id": "ok"}]}),
                "agents"
            ),
            "invalid_params"
        );
        assert_eq!(
            refused(serde_json::json!(["not", "a", "card"]), "agents"),
            "invalid_params"
        );
        assert_eq!(refused(card.clone(), "../etc"), "invalid_params");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answer_the_asker_cannot_take_closes_the_card_with_why() {
        let dir = temp_dir("asker-gone");
        let card = serde_json::json!({
            "title": "Deploy?",
            "actions": [{"id": "yes", "label": "Deploy"}],
            "input": "Note",
        });
        // No herdr session `nowhere` exists here (and under test the executable is the
        // test runner, which refuses the arguments): delivery fails either way.
        let asker =
            serde_json::json!({"session": "nowhere", "pane_id": "w9:p9", "agent": "jarvis"});
        let id = ask(&dir, "agents", card, Some(asker), at(NOW)).unwrap();
        let mut answer = params(&id, Some("yes"), Some("carefully"));
        answer.source = "agents".to_owned();
        let output = act(&dir, &answer, Duration::from_secs(10), at(NOW))
            .unwrap()
            .unwrap();
        assert!(
            output.starts_with("Not delivered: jarvis couldn't be reached"),
            "{output}"
        );
        let card_path = dir.join("agents").join(format!("{id}.json"));
        let card: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&card_path).unwrap()).unwrap();
        assert_eq!(card["outcome"], output.as_str());
        assert!(dir
            .join("agents")
            .join(format!("{id}{REPLY_SUFFIX}"))
            .exists());
        assert_eq!(
            answer_prompt("agents", &id, "Deploy?", Some("Deploy"), Some("carefully")),
            format!("[HerdrUp] The owner answered your question agents/{id} \"Deploy?\": Deploy. They wrote: \"carefully\"")
        );
        // Words alone on a card with choices: the asker is told no choice was picked.
        let again = ask(
            &dir,
            "agents",
            serde_json::json!({"title": "Deploy?", "actions": [{"id": "yes", "label": "Deploy"}]}),
            Some(serde_json::json!({"session": "nowhere", "pane_id": "w9:p9", "agent": "jarvis"})),
            at(NOW),
        )
        .unwrap();
        let mut words = params(&again, None, Some("wait for the fix"));
        words.source = "agents".to_owned();
        assert!(act(&dir, &words, Duration::from_secs(10), at(NOW))
            .unwrap()
            .is_some_and(|output| output.starts_with("Not delivered")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
