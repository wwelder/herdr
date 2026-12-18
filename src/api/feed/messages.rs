//! The owner's messages about a card: what the owner says with `feed.discuss` without
//! answering it, a discussion on a card still open or a follow-up on one answered or done.
//!
//! The owner's words are herdr's, what an agent did is its publisher's. herdr writes each
//! message once, `<source>/.herdr/messages/<token>@<id>.json`, and never changes it. A message
//! never answers its card: the card, its answer and its state stay as they are, and nothing
//! herdr decides reads a message. A publisher replies with a step in its card's `history`
//! whose `re` is the message's token.
//!
//! A source with an `on-message` program has it woken with each message, the record's path
//! as its argument and the message on stdin: at least once, then again with backoff until it
//! exits 0, for a day. Not `on-reply`, whose programs take what they read as the owner's
//! answer. A source without one keeps its messages for `feed.messages`.
//!
//! A card's messages are kept while herdr knows the card ([`card_known`]) and at least
//! [`KEEP_SECS`]; then the tick removes them, never before a first wake that never ran.
//!
//! The store is herdr's alone, used only through a handle to it ([`Dir`]): nothing in it is
//! opened, made or removed through a link, and a store moved and linked back while a hook
//! runs redirects nothing. Its entries are known by their exact names and types
//! ([`entry`]), and a message is one only when its record reads as one herdr wrote for that
//! source and card ([`read`]): only those are counted, listed, woken and removed. A store
//! that can't be read is said, never taken for an empty one. A source is found by its exact
//! name and opened once ([`Feeds`]), and its card is looked up relative to that folder.

use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::dir::{Dir, Kind};
use super::{answer_id, error, is_executable, is_name, STATE_DIR};
use crate::api::schema::{
    ErrorBody, FeedCardInfo, FeedDiscussParams, FeedMessage, FeedWake, FeedWakeStatus,
};

/// herdr's folder for messages, in a source's [`STATE_DIR`].
const STORE: &str = "messages";
/// The store's lock: held while a message is written and while the store is swept.
const STORE_LOCK: &str = ".lock";
/// The program a source wakes with each message.
const HOOK: &str = "on-message";
const VERSION: u32 = 1;
/// The longest message, in characters.
const TEXT_MAX_CHARS: usize = 4000;
/// The most messages kept for one card.
const MAX_PER_CARD: usize = 200;
/// The largest record read back: the text fits well within it.
const RECORD_MAX_BYTES: u64 = 64 * 1024;
/// The largest wake state read back.
const WAKE_MAX_BYTES: u64 = 16 * 1024;
/// A message is kept at least this long, and longer while herdr knows its card.
const KEEP_SECS: i64 = super::ANSWERED_KEEP.as_secs() as i64;

/// The clock a decision reads, read when the decision is taken, under the lock it needs.
pub(super) type Clock<'a> = &'a dyn Fn() -> OffsetDateTime;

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
    /// Whether the source had an `on-message` program to wake when the message was sent.
    #[serde(default)]
    wake: bool,
}

/// A token as herdr mints them ([`answer_id`]): Unix seconds, `-`, then 16 lowercase hex
/// digits. It names exactly one message.
pub(super) fn is_token(token: &str) -> bool {
    token_time(token).is_some()
}

/// When the message (or answer) `token` names was sent, in Unix seconds; none for anything
/// that is not a token as herdr mints them.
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

fn wake_name(token: &str, id: &str) -> String {
    format!("{token}@{id}.wake")
}

fn lock_name(token: &str, id: &str) -> String {
    format!("{token}@{id}.lock")
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// What an entry of the store is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// `<token>@<id>.json`: the message.
    Record,
    /// `<token>@<id>.wake`: how waking `on-message` with it went.
    Wake,
    /// `<token>@<id>.lock`: held while it is woken or removed.
    Lock,
    /// `.<token>@<id>.json.<pid>.tmp` or the same of its wake: what [`Dir::write`] leaves
    /// when it is cut short.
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
    let (part, stem) = if let Some(hidden) = name.strip_prefix('.') {
        let (written, pid) = hidden.strip_suffix(".tmp")?.rsplit_once('.')?;
        if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let stem = written
            .strip_suffix(".json")
            .or_else(|| written.strip_suffix(".wake"))?;
        (Part::Temp, stem)
    } else {
        [
            (".json", Part::Record),
            (".wake", Part::Wake),
            (".lock", Part::Lock),
        ]
        .into_iter()
        .find_map(|(suffix, part)| Some((part, name.strip_suffix(suffix)?)))?
    };
    let (token, id) = stem.split_once('@')?;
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
/// and checked ([`read`]). Only a record whose name says it is about a wanted card is read.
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
    Ok(found)
}

fn info(store: &Dir, source_name: &str, record: Record) -> FeedMessage {
    let wake = record
        .wake
        .then(|| load_wake(store, &record.id, &record.message).unwrap_or_else(unreadable_wake));
    FeedMessage {
        source: source_name.to_owned(),
        id: record.id,
        message: record.message,
        at: record.at,
        text: record.text,
        generation: record.generation,
        wake,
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
    let mut found: Vec<(i64, FeedMessage)> = Vec::new();
    let mut errors = Vec::new();
    let feeds = match Feeds::open(dir) {
        Ok(feeds) => feeds,
        Err(err) => {
            errors.push(format!("the Feed's folder: {err}"));
            return Gathered {
                messages: Vec::new(),
                errors,
            };
        }
    };
    for &source_name in sources {
        let store = feeds
            .source(source_name)
            .and_then(|source| source.map(|source| open_store(&source)).transpose());
        let read = store.and_then(|store| match store.flatten() {
            None => Ok(Vec::new()),
            Some(store) => Ok(records(&store, source_name, &|id| wanted(source_name, id))?
                .into_iter()
                .map(|record| (record.sent, info(&store, source_name, record)))
                .collect()),
        });
        match read {
            Ok(messages) => found.extend(messages),
            Err(err) => errors.push(format!("{source_name}: {err}")),
        }
    }
    found.sort_by(|(a_sent, a), (b_sent, b)| {
        (a_sent, &a.source, &a.message).cmp(&(b_sent, &b.source, &b.message))
    });
    Gathered {
        messages: found.into_iter().map(|(_, message)| message).collect(),
        errors,
    }
}

fn unreadable(errors: &[String]) -> String {
    format!("messages can't be read for {}", errors.join("; "))
}

/// The messages about the cards `feed.list` lists (an entry's card is its `id` up to any
/// `/`), oldest first, and why any source's can't be listed.
pub(super) fn listed(dir: &Path, cards: &[FeedCardInfo]) -> (Vec<FeedMessage>, Option<String>) {
    let listed: std::collections::HashSet<(&str, &str)> = cards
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
/// snapshot (`<token>@<id>.json`, `<token>@<id>`). The one rule for which cards take
/// messages and how long their messages are kept. An error is said, not taken for either.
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

/// `feed.discuss`: keeps what the owner said about a card, then wakes the source's
/// `on-message` once if it has one. The card is not touched. Returns the message and what
/// `on-message` printed.
pub(super) fn discuss(
    dir: &Path,
    params: &FeedDiscussParams,
    timeout: Duration,
    clock: Clock,
) -> Result<(FeedMessage, Option<String>), ErrorBody> {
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
    let lock = store.lock_file(STORE_LOCK).map_err(write_failed)?;
    lock.lock().map_err(write_failed)?;
    let kept = records(&store, &params.source, &|id| id == params.id)
        .map_err(|err| {
            error(
                "feed_read_failed",
                format!("couldn't count the messages of {shown}: {err}"),
            )
        })?
        .len();
    if kept >= MAX_PER_CARD {
        return Err(error(
            "feed_messages_full",
            format!("this card already has {MAX_PER_CARD} messages"),
        ));
    }
    let now = clock();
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
        wake: is_executable(&source.path().join(HOOK)),
    };
    // The wake is due before the message exists, so no message is ever left unwoken.
    let written = (|| {
        if record.wake {
            write_wake(&store, &record, &super::receipts::first_wake(now))?;
        }
        store.write(
            &record_name(&token, &record.id),
            &serde_json::to_vec(&record)?,
        )
    })();
    if let Err(err) = written {
        remove(&store, &record.id, &token);
        return Err(write_failed(err));
    }
    drop(lock);
    let output = if record.wake {
        match wake(&source, &store, &record, timeout, clock) {
            Woke::Ran(Ok(output)) => output,
            Woke::Ran(Err(why)) | Woke::Unrecorded(why) => Some(format!(
                "Message saved; on-message failed ({why}). herdr wakes it again."
            )),
            Woke::Busy => Some("Message saved; on-message is being woken.".to_owned()),
            Woke::Skipped => None,
        }
    } else {
        None
    };
    Ok((info(&store, &params.source, record), output))
}

/// How waking `on-message` with one message went: `<token>@<id>.wake`, written only by the
/// holder of the message's lock (or by the call that creates the message, before the
/// message exists). None when there is none, so nothing to wake; one that can't be read is
/// [`unreadable_wake`].
fn load_wake(store: &Dir, id: &str, token: &str) -> Option<FeedWake> {
    match store.read(&wake_name(token, id), WAKE_MAX_BYTES) {
        Ok(None) => None,
        Ok(Some(bytes)) => {
            Some(serde_json::from_slice(&bytes).unwrap_or_else(|_| unreadable_wake()))
        }
        Err(_) => Some(unreadable_wake()),
    }
}

/// Whether a wake in `state` is one whose first attempt never began.
fn first_due(state: &FeedWake) -> bool {
    state.status == FeedWakeStatus::Pending && state.attempts == 0
}

/// What is shown, and done, for a wake whose state can't be read: a first attempt, due now.
fn unreadable_wake() -> FeedWake {
    FeedWake {
        status: FeedWakeStatus::Pending,
        attempts: 0,
        at: None,
        next: None,
        detail: Some("the wake record can't be read".to_owned()),
    }
}

fn write_wake(store: &Dir, record: &Record, wake: &FeedWake) -> std::io::Result<()> {
    store.write(
        &wake_name(&record.message, &record.id),
        &serde_json::to_vec(wake)?,
    )
}

/// What a wake did with one message.
enum Woke {
    /// Another server holds the message right now.
    Busy,
    /// Not due, done, or given up.
    Skipped,
    /// `on-message` ran: what it said, or why it failed.
    Ran(Result<Option<String>, String>),
    /// The attempt couldn't be recorded, so `on-message` didn't run: why.
    Unrecorded(String),
}

/// What `on-message` reads on stdin: the message.
fn payload(record: &Record) -> Vec<u8> {
    serde_json::to_vec(&serde_json::json!({
        "kind": "message",
        "source": record.source,
        "id": record.id,
        "message": record.message,
        "at": record.at,
        "text": record.text,
        "generation": record.generation,
    }))
    .unwrap_or_default()
}

/// The lock of message `token` about `id`, taken; none while another server holds it.
fn lock_message(store: &Dir, id: &str, token: &str) -> Result<Option<std::fs::File>, String> {
    let lock = store
        .lock_file(&lock_name(token, id))
        .map_err(|err| err.to_string())?;
    match lock.try_lock() {
        Ok(()) => Ok(Some(lock)),
        Err(std::fs::TryLockError::WouldBlock) => Ok(None),
        Err(std::fs::TryLockError::Error(err)) => Err(err.to_string()),
    }
}

/// Wakes `on-message` with `record` once, if it is due, holding the message's lock.
fn wake(source: &Dir, store: &Dir, record: &Record, timeout: Duration, clock: Clock) -> Woke {
    match lock_message(store, &record.id, &record.message) {
        Ok(Some(_lock)) => wake_locked(source, store, record, timeout, clock),
        Ok(None) => Woke::Busy,
        Err(why) => Woke::Ran(Err(why)),
    }
}

/// Runs the source's `on-message` once for `record` when it is due; the caller holds the
/// message's lock. The clock is read here, under it. The attempt is recorded before the
/// program starts, so one that is cut short runs again. The first attempt runs however
/// late; after that, a message older than a day is given up without running the program.
/// What it reads and writes goes through the store's handle, so a store moved away while
/// the program runs redirects nothing.
fn wake_locked(
    source: &Dir,
    store: &Dir,
    record: &Record,
    timeout: Duration,
    clock: Clock,
) -> Woke {
    let now = clock();
    let Some(mut state) = load_wake(store, &record.id, &record.message) else {
        return Woke::Skipped;
    };
    let first = first_due(&state);
    if state.status != FeedWakeStatus::Pending {
        return Woke::Skipped;
    }
    let expired = token_time(&record.message).is_none_or(|at| {
        now.unix_timestamp().saturating_sub(at) >= super::receipts::WAKE_GIVE_UP_SECS
    });
    if expired && !first {
        state.status = FeedWakeStatus::Failed;
        state.next = None;
        if let Err(err) = write_wake(store, record, &state) {
            tracing::warn!(error = %err, "feed: couldn't record that on-message was given up");
        }
        return Woke::Skipped;
    }
    let due = state
        .next
        .as_deref()
        .and_then(super::receipts::parse_stamp)
        .is_none_or(|next| next <= now.unix_timestamp());
    if !due {
        return Woke::Skipped;
    }
    state.attempts = state.attempts.saturating_add(1);
    state.at = Some(super::stamp(now));
    state.next = Some(super::stamp(now + super::receipts::backoff(state.attempts)));
    state.detail = None;
    if let Err(err) = write_wake(store, record, &state) {
        return Woke::Unrecorded(format!("couldn't record the attempt: {err}"));
    }
    let result = super::run_hook(
        &source.path().join(HOOK),
        HOOK,
        &store.path().join(record_name(&record.message, &record.id)),
        &payload(record),
        timeout,
    );
    match &result {
        Ok(output) => {
            state.status = FeedWakeStatus::Woken;
            state.next = None;
            state.detail = output.clone();
        }
        Err(why) => {
            if expired {
                state.status = FeedWakeStatus::Failed;
                state.next = None;
            }
            state.detail = Some(why.clone());
        }
    }
    if let Err(err) = write_wake(store, record, &state) {
        tracing::warn!(error = %err, "feed: couldn't record how waking on-message went");
    }
    Woke::Ran(result)
}

/// Removes message `token` about `id`: its record first and, only once the record is gone,
/// its wake, so a listed message never loses it. False when the record is still there.
fn remove(store: &Dir, id: &str, token: &str) -> bool {
    match store.remove_file(&record_name(token, id)) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    let _ = store.remove_file(&wake_name(token, id));
    true
}

/// Says what a wake that went wrong did, for the log.
fn report(source_name: &str, id: &str, woke: &Woke) {
    match woke {
        Woke::Ran(Err(why)) => {
            tracing::warn!(source = %source_name, id = %id, why = %why, "feed: on-message failed; it is woken again later");
        }
        Woke::Unrecorded(why) => {
            tracing::warn!(source = %source_name, id = %id, why = %why, "feed: on-message wasn't woken");
        }
        Woke::Ran(Ok(_)) | Woke::Busy | Woke::Skipped => {}
    }
}

/// What one tick knows of a source's cards: whether herdr knows each, looked up once.
type Known = HashMap<String, Option<bool>>;

/// One message's turn on the tick, decided under its lock from its record read then, with
/// the clock read then. A record that isn't one herdr wrote here for this source is left
/// alone. A first wake that never began runs before anything else, whatever the message's
/// age; the message is removed on a later turn, or now if that attempt can't even be
/// recorded. Otherwise a message past [`KEEP_SECS`] whose card herdr no longer knows is
/// removed, and a wake that is due runs (or, past a day, is given up).
fn tend(
    source: &Dir,
    source_name: &str,
    store: &Dir,
    entry: &Entry,
    clock: Clock,
    known: &mut Known,
) {
    let lock = match lock_message(store, &entry.id, &entry.token) {
        Ok(Some(lock)) => lock,
        Ok(None) => return,
        Err(why) => {
            tracing::debug!(source = %source_name, name = %entry.name, why = %why, "feed: a message can't be locked");
            return;
        }
    };
    let record = match read(store, source_name, &entry.id, &entry.token) {
        Ok(Some(record)) => record,
        Ok(None) => return,
        Err(err) => {
            tracing::debug!(source = %source_name, name = %entry.name, error = %err, "feed: a message can't be read");
            return;
        }
    };
    let first = record.wake
        && load_wake(store, &record.id, &record.message).is_some_and(|state| first_due(&state));
    if first {
        let woke = wake_locked(source, store, &record, super::HANDLER_TIMEOUT, clock);
        report(source_name, &record.id, &woke);
        if !matches!(woke, Woke::Unrecorded(_)) {
            return;
        }
    }
    let old = token_time(&record.message)
        .is_some_and(|at| clock().unix_timestamp().saturating_sub(at) >= KEEP_SECS);
    let mut unknown = || {
        *known
            .entry(record.id.clone())
            .or_insert_with(|| card_known(source, &record.id).ok())
            == Some(false)
    };
    if old && unknown() {
        if remove(store, &record.id, &record.message) {
            let _ = store.remove_file(&lock_name(&record.message, &record.id));
        }
    } else if record.wake && !first {
        let woke = wake_locked(source, store, &record, super::HANDLER_TIMEOUT, clock);
        report(source_name, &record.id, &woke);
    }
    drop(lock);
}

/// Whether message `entry` may have something to do on this tick, judged without its lock
/// from the store's names and its wake as read now: it is old enough to go, or its wake
/// waits and is due. [`tend`] decides again under the lock.
fn worth_a_turn(store: &Dir, entry: &Entry, wakes: &HashSet<String>, clock: Clock) -> bool {
    let now = clock().unix_timestamp();
    if token_time(&entry.token).is_some_and(|at| now.saturating_sub(at) >= KEEP_SECS) {
        return true;
    }
    if !wakes.contains(&wake_name(&entry.token, &entry.id)) {
        return false;
    }
    load_wake(store, &entry.id, &entry.token).is_some_and(|state| {
        state.status == FeedWakeStatus::Pending
            && state
                .next
                .as_deref()
                .and_then(super::receipts::parse_stamp)
                .is_none_or(|next| next <= now)
    })
}

/// Removes what a `feed.discuss` or a wake cut short left: a wake or a lock beside no record,
/// and the temp files of a write that never finished. Under the store lock, which
/// `feed.discuss` holds until its record is written; a temp file only while its message's
/// lock is held here too, since a wake writes under that one.
fn sweep(store: &Dir) {
    let Ok(lock) = store.lock_file(STORE_LOCK) else {
        return;
    };
    if lock.lock().is_err() {
        return;
    }
    let Ok(entries) = entries(store) else {
        return;
    };
    for entry in entries {
        match entry.part {
            Part::Record => {}
            Part::Wake | Part::Lock => {
                if store
                    .absent(&record_name(&entry.token, &entry.id))
                    .unwrap_or(false)
                {
                    let _ = store.remove_file(&entry.name);
                }
            }
            Part::Temp => {
                if let Ok(Some(_held)) = lock_message(store, &entry.id, &entry.token) {
                    let _ = store.remove_file(&entry.name);
                }
            }
        }
    }
}

/// The Feed host's work on messages, on every server's tick: what was cut short is swept,
/// then each message that may have something to do has its turn ([`tend`]).
pub(super) fn tick(dir: &Path, clock: Clock) {
    let feeds = match Feeds::open(dir) {
        Ok(feeds) => feeds,
        Err(err) => {
            tracing::debug!(error = %err, "feed: the Feed's folder can't be listed");
            return;
        }
    };
    for source_name in feeds.sources() {
        let store = feeds.source(source_name).and_then(|source| match source {
            Some(source) => Ok(open_store(&source)?.map(|store| (source, store))),
            None => Ok(None),
        });
        let (source, store) = match store {
            Ok(Some(opened)) => opened,
            Ok(None) => continue,
            Err(err) => {
                tracing::debug!(source = %source_name, error = %err, "feed: a message store can't be opened");
                continue;
            }
        };
        sweep(&store);
        let entries = match entries(&store) {
            Ok(entries) => entries,
            Err(err) => {
                tracing::debug!(source = %source_name, error = %err, "feed: a message store can't be listed");
                continue;
            }
        };
        let wakes: HashSet<String> = entries
            .iter()
            .filter(|entry| entry.part == Part::Wake)
            .map(|entry| entry.name.clone())
            .collect();
        let mut known = Known::new();
        for entry in entries.iter().filter(|entry| entry.part == Part::Record) {
            if worth_a_turn(&store, entry, &wakes, clock) {
                tend(&source, source_name, &store, entry, clock, &mut known);
            }
        }
    }
}

#[cfg(test)]
mod tests;
