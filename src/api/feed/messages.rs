//! The owner's messages about a card: what the owner says with `feed.discuss` without
//! answering it, a discussion on a card still open or a follow-up on one answered or done.
//!
//! The owner's words are herdr's, what an agent did is its publisher's. herdr writes each
//! message once, `<source>/.herdr/messages/<token>@<id>.json`, and never changes it. A message
//! never answers its card: the card, its answer and its state stay as they are, and nothing
//! herdr decides reads a message. herdr runs nothing for one either: a publisher reads its
//! messages (`feed.messages`, `feed.list`) and replies with a step in its card's `history`
//! whose `re` is the message's token.
//!
//! The store is passive. A message is written once, under the store's lock; a card keeps its
//! newest [`MAX_PER_CARD`] messages, the oldest going when another comes, and a message goes
//! [`KEEP_SECS`] after it was sent. Nothing else removes one, and nothing is decided from
//! whether its card is still there.
//!
//! The store is herdr's alone, used only through a handle to it ([`Dir`]): nothing in it is
//! opened, made or removed through a link. Its entries are known by their exact names and
//! types ([`entry`]), and a message is one only when its record reads as one herdr wrote for
//! that source and card ([`read`]): only those are counted, listed and removed. A store that
//! can't be read is said, never taken for an empty one. A source is found by its exact name
//! and opened once ([`Feeds`]), and its card is looked up relative to that folder.

use std::collections::HashSet;
use std::path::Path;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::dir::{Dir, Kind};
use super::{answer_id, error, is_name, STATE_DIR};
use crate::api::schema::{ErrorBody, FeedCardInfo, FeedDiscussParams, FeedMessage};

/// herdr's folder for messages, in a source's [`STATE_DIR`].
const STORE: &str = "messages";
/// The store's lock: held while a message is written or removed, so the store has one
/// writer at a time.
const STORE_LOCK: &str = ".lock";
const VERSION: u32 = 1;
/// The longest message, in characters.
const TEXT_MAX_CHARS: usize = 4000;
/// The most messages kept for one card: its newest.
const MAX_PER_CARD: usize = 200;
/// The largest record read back: the text fits well within it.
const RECORD_MAX_BYTES: u64 = 64 * 1024;
/// How long a message is kept after it was sent: 90 days.
const KEEP_SECS: i64 = 90 * 24 * 60 * 60;

/// One message as herdr keeps it, written once.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    v: u32,
    source: String,
    id: String,
    message: String,
    /// When it was sent, to the second, as every Feed time is served.
    at: String,
    /// When it was sent, in nanoseconds since the Unix epoch: the order of messages sent in
    /// the same second.
    sent: i64,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<String>,
}

/// A token as herdr mints them ([`answer_id`]): Unix seconds, `-`, then 16 lowercase hex
/// digits. It names exactly one message.
pub(super) fn is_token(token: &str) -> bool {
    token_time(token).is_some()
}

/// When the message `token` names was sent, in Unix seconds; none for anything that is not
/// a token as herdr mints them.
fn token_time(token: &str) -> Option<i64> {
    let (seconds, random) = token.split_once('-')?;
    let plain_seconds = !seconds.is_empty()
        && seconds.bytes().all(|byte| byte.is_ascii_digit())
        && (seconds == "0" || !seconds.starts_with('0'));
    let plain_random = random.len() == 16
        && random
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'));
    if !plain_seconds || !plain_random {
        return None;
    }
    seconds.parse().ok()
}

/// An id a card can have in `feed.list`: a plain name that is not a card's reply
/// (`<id>.reply.json`).
fn is_card_id(id: &str) -> bool {
    is_name(id) && !format!("{id}.json").ends_with(super::REPLY_SUFFIX)
}

fn record_name(token: &str, id: &str) -> String {
    format!("{token}@{id}.json")
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// What an entry of the store is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// `<token>@<id>.json`: the message.
    Record,
    /// `.<token>@<id>.json.<pid>.tmp`: what [`Dir::write`] leaves when it is cut short.
    Temp,
}

/// One entry of a message store, as herdr names it.
struct Entry {
    part: Part,
    token: String,
    id: String,
    name: String,
}

/// What the store entry `name` of kind `kind` is; none for anything herdr does not write
/// there (a folder, a link, another name), which is then neither read, counted nor removed.
fn entry(name: &str, kind: Kind) -> Option<Entry> {
    if kind != Kind::File {
        return None;
    }
    let (part, record) = match name.strip_prefix('.') {
        Some(hidden) => {
            let (written, pid) = hidden.strip_suffix(".tmp")?.rsplit_once('.')?;
            if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            (Part::Temp, written)
        }
        None => (Part::Record, name),
    };
    let (token, id) = record.strip_suffix(".json")?.split_once('@')?;
    (is_token(token) && is_card_id(id)).then(|| Entry {
        part,
        token: token.to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
    })
}

fn not_there(err: &std::io::Error) -> bool {
    matches!(
        err.kind(),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
    )
}

/// The Feed's folder, with the names of its sources exactly as listed: on a filesystem that
/// ignores case, `KG` is not `kg`.
struct Feeds<'a> {
    dir: &'a Path,
    names: HashSet<String>,
}

impl<'a> Feeds<'a> {
    /// The Feed's folder `dir`; one that isn't there has no sources. Any other error is said.
    fn open(dir: &'a Path) -> std::io::Result<Self> {
        let names = match Dir::open(dir, &[], false).and_then(|feeds| feeds.entries()) {
            Ok(entries) => entries.into_iter().map(|(name, _)| name).collect(),
            Err(err) if not_there(&err) => HashSet::new(),
            Err(err) => return Err(err),
        };
        Ok(Self { dir, names })
    }

    /// The sources' names, visible ones only, sorted.
    fn sources(&self) -> Vec<&str> {
        let mut names: Vec<&str> = self
            .names
            .iter()
            .map(String::as_str)
            .filter(|name| is_name(name))
            .collect();
        names.sort_unstable();
        names
    }

    /// Source `name`, opened once (it may be a link to its folder): none when no entry is
    /// named exactly that or it is no folder.
    fn source(&self, name: &str) -> std::io::Result<Option<Dir>> {
        if !is_name(name) || !self.names.contains(name) {
            return Ok(None);
        }
        match Dir::open(&self.dir.join(name), &[], false) {
            Ok(source) => Ok(Some(source)),
            Err(err) if not_there(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }
}

/// The message store of `source`, made owner-only first when `create`.
fn store_in(source: &Dir, create: bool) -> std::io::Result<Dir> {
    source.sub(STATE_DIR, create)?.sub(STORE, create)
}

/// A source's message store; none when it has none. One that is there but can't be opened
/// as herdr's (a link, not a folder, unreadable) is an error.
fn open_store(source: &Dir) -> std::io::Result<Option<Dir>> {
    match store_in(source, false) {
        Ok(store) => Ok(Some(store)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

fn entries(store: &Dir) -> std::io::Result<Vec<Entry>> {
    Ok(store
        .entries()?
        .into_iter()
        .filter_map(|(name, kind)| entry(&name, kind))
        .collect())
}

/// The record of message `token` about `id` in `store`: none when there is none or it is
/// not one herdr wrote there for `source_name` (another source's, another version, a name
/// that disagrees, not a regular file, too large). An error reading it is said.
fn read(store: &Dir, source_name: &str, id: &str, token: &str) -> std::io::Result<Option<Record>> {
    let bytes = match store.read(&record_name(token, id), RECORD_MAX_BYTES) {
        Ok(Some(bytes)) => bytes,
        Ok(None) => return Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => return Ok(None),
        Err(err) => return Err(err),
    };
    Ok(serde_json::from_slice::<Record>(&bytes)
        .ok()
        .filter(|record| {
            record.v == VERSION
                && record.source == source_name
                && record.id == id
                && record.message == token
        }))
}

/// The messages in `store` of `source_name` about the cards `wanted` takes, each record read
/// and checked ([`read`]), oldest first. Only a record whose name says it is about a wanted
/// card is read.
fn records(
    store: &Dir,
    source_name: &str,
    wanted: &dyn Fn(&str) -> bool,
) -> std::io::Result<Vec<Record>> {
    let mut found = Vec::new();
    for entry in entries(store)? {
        if entry.part == Part::Record && wanted(&entry.id) {
            if let Some(record) = read(store, source_name, &entry.id, &entry.token)? {
                found.push(record);
            }
        }
    }
    found.sort_by(|a, b| (a.sent, &a.message).cmp(&(b.sent, &b.message)));
    Ok(found)
}

fn info(record: Record) -> FeedMessage {
    FeedMessage {
        source: record.source,
        id: record.id,
        message: record.message,
        at: record.at,
        text: record.text,
        generation: record.generation,
    }
}

/// What [`gather`] found: the messages, oldest first, and the sources whose messages can't
/// be read, with why.
struct Gathered {
    messages: Vec<FeedMessage>,
    errors: Vec<String>,
}

/// The messages kept under `dir` in `sources` about the cards `wanted` takes, oldest first
/// across them all. A store or record that can't be read is said in `errors`.
fn gather(dir: &Path, sources: &[&str], wanted: &dyn Fn(&str, &str) -> bool) -> Gathered {
    let feeds = match Feeds::open(dir) {
        Ok(feeds) => feeds,
        Err(err) => {
            return Gathered {
                messages: Vec::new(),
                errors: vec![format!("the Feed's folder: {err}")],
            }
        }
    };
    let mut found: Vec<Record> = Vec::new();
    let mut errors = Vec::new();
    for &source_name in sources {
        let store = feeds
            .source(source_name)
            .and_then(|source| source.map(|source| open_store(&source)).transpose());
        let read = store.and_then(|store| match store.flatten() {
            None => Ok(Vec::new()),
            Some(store) => records(&store, source_name, &|id| wanted(source_name, id)),
        });
        match read {
            Ok(records) => found.extend(records),
            Err(err) => errors.push(format!("{source_name}: {err}")),
        }
    }
    found.sort_by(|a, b| (a.sent, &a.source, &a.message).cmp(&(b.sent, &b.source, &b.message)));
    Gathered {
        messages: found.into_iter().map(info).collect(),
        errors,
    }
}

fn unreadable(errors: &[String]) -> String {
    format!("messages can't be read for {}", errors.join("; "))
}

/// The messages about the cards `feed.list` lists (an entry's card is its `id` up to any
/// `/`), oldest first, and why any source's can't be listed.
pub(super) fn listed(dir: &Path, cards: &[FeedCardInfo]) -> (Vec<FeedMessage>, Option<String>) {
    let listed: HashSet<(&str, &str)> = cards
        .iter()
        .map(|card| {
            let id = card
                .id
                .split_once('/')
                .map_or(card.id.as_str(), |(id, _)| id);
            (card.source.as_str(), id)
        })
        .collect();
    let mut sources: Vec<&str> = listed.iter().map(|(source, _)| *source).collect();
    sources.sort_unstable();
    sources.dedup();
    let gathered = gather(dir, &sources, &|source, id| listed.contains(&(source, id)));
    let error = (!gathered.errors.is_empty()).then(|| unreadable(&gathered.errors));
    (gathered.messages, error)
}

/// `feed.messages`: the messages about card `id` of `source`, oldest first. A store that
/// can't be read is an error, never an empty list.
pub(super) fn about(dir: &Path, source: &str, id: &str) -> Result<Vec<FeedMessage>, ErrorBody> {
    if !is_name(source) || !is_card_id(id) {
        return Err(error(
            "invalid_params",
            "source must be a plain name and id a card's",
        ));
    }
    let gathered = gather(dir, &[source], &|_, of| of == id);
    if !gathered.errors.is_empty() {
        return Err(error("feed_read_failed", unreadable(&gathered.errors)));
    }
    Ok(gathered.messages)
}

/// The entries of the folder reached from `dir` through the folders `names` (each herdr's,
/// not a link); none when one of them isn't there or is a file. Any other error (one that is
/// a link, say) is said.
fn entries_under(dir: &Dir, names: &[&str]) -> std::io::Result<Vec<(String, Kind)>> {
    match names.split_first() {
        None => dir.entries(),
        Some((first, rest)) => match dir.sub(first, false) {
            Ok(sub) => entries_under(&sub, rest),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            // A file holds no records; a link is not herdr's folder, and is said.
            Err(err) if dir.kind(first)? == Some(Kind::File) => {
                drop(err);
                Ok(Vec::new())
            }
            Err(err) => Err(err),
        },
    }
}

/// One folder of a source where a card may be known: its path from the source, which of
/// its names are the card's, and of what kind.
type Lookup<'a> = (&'a [&'a str], &'a dyn Fn(&str) -> bool, Kind);

/// Whether herdr knows card `id` of `source`, each record found by its exact name as listed
/// (on a filesystem that ignores case, `Q.json` is not `q.json`): the card (a file, or a link
/// to one), its waiting question, an answer kept for it, a receipt of it or the card's
/// snapshot (`<token>@<id>.json`, `<token>@<id>`). Which cards take messages. An error is
/// said, not taken for either.
fn card_known(source: &Dir, id: &str) -> std::io::Result<bool> {
    use super::receipts::{CARDS, QUESTIONS, STORE as RECEIPTS};
    let card = format!("{id}.json");
    for (name, kind) in source.entries()? {
        if name == card {
            let followed = match kind {
                Kind::Other => source.kind_followed(&name)?,
                kind => Some(kind),
            };
            if followed == Some(Kind::File) {
                return Ok(true);
            }
        }
    }
    let of_card = |stem: &str| {
        stem.split_once('@')
            .is_some_and(|(token, of)| of == id && is_token(token))
    };
    let answer = |name: &str| name.strip_suffix(".json").is_some_and(of_card);
    let waiting = |name: &str| name == card;
    let lists: [Lookup; 4] = [
        (&[STATE_DIR, RECEIPTS, QUESTIONS], &waiting, Kind::File),
        (&[STATE_DIR], &answer, Kind::File),
        (&[STATE_DIR, RECEIPTS], &answer, Kind::File),
        (&[STATE_DIR, RECEIPTS, CARDS], &of_card, Kind::Folder),
    ];
    for (names, matches, wanted) in lists {
        if entries_under(source, names)?
            .iter()
            .any(|(name, kind)| *kind == wanted && matches(name))
        {
            return Ok(true);
        }
    }
    Ok(false)
}

/// The store's lock, taken: the one writer of `store`.
fn lock_store(store: &Dir) -> std::io::Result<std::fs::File> {
    let lock = store.lock_file(STORE_LOCK)?;
    lock.lock()?;
    Ok(lock)
}

/// `feed.discuss`: keeps what the owner said about a card, sent `now`. The card is not
/// touched and nothing runs. When the card already has [`MAX_PER_CARD`] messages, its oldest
/// go once the new one is written.
pub(super) fn discuss(
    dir: &Path,
    params: &FeedDiscussParams,
    now: OffsetDateTime,
) -> Result<FeedMessage, ErrorBody> {
    let invalid = |message: &str| error("invalid_params", message);
    if !is_name(&params.source) || !is_card_id(&params.id) {
        return Err(invalid("source must be a plain name and id a card's"));
    }
    if params.text.trim().is_empty() {
        return Err(invalid("text is required"));
    }
    if params.text.chars().count() > TEXT_MAX_CHARS {
        return Err(invalid(&format!(
            "text is longer than {TEXT_MAX_CHARS} characters"
        )));
    }
    if params
        .generation
        .as_deref()
        .is_some_and(|generation| !is_name(generation))
    {
        return Err(invalid("generation must be a receipt_generation"));
    }
    let shown = format!("{}/{}", params.source, params.id);
    let lookup_failed = |err: std::io::Error| {
        error(
            "feed_read_failed",
            format!("couldn't look for card {shown}: {err}"),
        )
    };
    let not_found = || {
        error(
            "feed_card_not_found",
            format!("no card {shown} on this machine"),
        )
    };
    let source = Feeds::open(dir)
        .and_then(|feeds| feeds.source(&params.source))
        .map_err(lookup_failed)?
        .ok_or_else(not_found)?;
    if !card_known(&source, &params.id).map_err(lookup_failed)? {
        return Err(not_found());
    }
    let store = store_in(&source, true).map_err(write_failed)?;
    let _lock = lock_store(&store).map_err(write_failed)?;
    let kept = records(&store, &params.source, &|id| id == params.id).map_err(|err| {
        error(
            "feed_read_failed",
            format!("couldn't read the messages of {shown}: {err}"),
        )
    })?;
    let token = answer_id(now);
    let record = Record {
        v: VERSION,
        source: params.source.clone(),
        id: params.id.clone(),
        message: token.clone(),
        at: super::stamp(now),
        sent: i64::try_from(now.unix_timestamp_nanos()).unwrap_or(i64::MAX),
        text: params.text.clone(),
        generation: params.generation.clone(),
    };
    let bytes = serde_json::to_vec(&record).map_err(write_failed)?;
    store
        .write(&record_name(&token, &record.id), &bytes)
        .map_err(write_failed)?;
    // The newest are kept: the oldest go only once the new message is there.
    let over = (kept.len() + 1).saturating_sub(MAX_PER_CARD);
    for old in kept.iter().take(over) {
        if let Err(err) = store.remove_file(&record_name(&old.message, &old.id)) {
            tracing::warn!(source = %params.source, id = %params.id, error = %err, "feed: an old message couldn't be removed");
        }
    }
    Ok(info(record))
}

/// The Feed host's work on messages, on every server's tick, under each store's lock (a
/// store another server holds waits for the next tick): what a write cut short left is
/// removed, and so is each message sent [`KEEP_SECS`] ago or more. Only a record that reads
/// as herdr's for that source and card is removed.
pub(super) fn tick(dir: &Path, now: OffsetDateTime) {
    let feeds = match Feeds::open(dir) {
        Ok(feeds) => feeds,
        Err(err) => {
            tracing::debug!(error = %err, "feed: the Feed's folder can't be listed");
            return;
        }
    };
    for source_name in feeds.sources() {
        let store = feeds
            .source(source_name)
            .and_then(|source| source.map(|source| open_store(&source)).transpose());
        let store = match store {
            Ok(Some(Some(store))) => store,
            Ok(_) => continue,
            Err(err) => {
                tracing::debug!(source = %source_name, error = %err, "feed: a message store can't be opened");
                continue;
            }
        };
        if let Err(err) = tidy(&store, source_name, now) {
            tracing::debug!(source = %source_name, error = %err, "feed: a message store can't be tidied");
        }
    }
}

/// [`tick`]'s work on one store.
fn tidy(store: &Dir, source_name: &str, now: OffsetDateTime) -> std::io::Result<()> {
    let lock = store.lock_file(STORE_LOCK)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(err)) => return Err(err),
    }
    for entry in entries(store)? {
        let gone = match entry.part {
            // Every write is made under the lock held here: a temp file now is one whose
            // write was cut short.
            Part::Temp => Ok(true),
            Part::Record
                if token_time(&entry.token)
                    .is_some_and(|at| now.unix_timestamp().saturating_sub(at) >= KEEP_SECS) =>
            {
                read(store, source_name, &entry.id, &entry.token).map(|record| record.is_some())
            }
            Part::Record => Ok(false),
        };
        let removed = gone.and_then(|gone| match gone {
            true => store.remove_file(&entry.name),
            false => Ok(()),
        });
        if let Err(err) = removed {
            tracing::debug!(source = %source_name, name = %entry.name, error = %err, "feed: a message store entry can't be tidied");
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
