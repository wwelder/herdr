//! The owner's messages about a card: what the owner says with `feed.discuss` without
//! answering it, a discussion on a card still open or a follow-up on one answered or done.
//!
//! The owner's words are herdr's, what an agent did is its publisher's. herdr writes each
//! message once, `<source>/.herdr/messages/<token>@<id>.json`, with its images in the folder
//! `<token>@<id>/` beside it, and never changes it. A message never answers its card: the
//! card, its answer and its state stay as they are, and nothing herdr decides reads a message.
//! A publisher replies with a step in its card's `history` whose `re` is the message's token.
//!
//! A source with an `on-message` program has it woken with each message, the record's path
//! as its argument and the message on stdin: at least once, then again with backoff until it
//! exits 0, for a day. Not `on-reply`, whose programs take what they read as the owner's
//! answer. A source without one keeps its messages for `feed.messages`.
//!
//! A card's messages are kept while anything of the card is (its card, its waiting question,
//! a kept answer or receipt: [`super::images::has_record`]) and at least [`KEEP_SECS`]; then
//! the tick removes them.
//!
//! The store is herdr's alone. Its entries are known by their exact names and types
//! ([`entry`]); nothing else in it is read, counted or removed. Nothing is read, written or
//! locked through a link, and a store or `.herdr` that is a link is not used at all.

use std::fs::{File, OpenOptions};
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::images::{self, PendingImages};
use super::{answer_id, error, is_name, names, private_dir, write_private, STATE_DIR};
use crate::api::schema::{
    ErrorBody, FeedCardImage, FeedCardInfo, FeedDiscussParams, FeedMessage, FeedWake,
    FeedWakeStatus,
};

/// herdr's folder for messages, in a source's [`STATE_DIR`].
const STORE: &str = "messages";
/// The program a source wakes with each message.
const HOOK: &str = "on-message";
const VERSION: u32 = 1;
/// The longest message, in characters.
const TEXT_MAX_CHARS: usize = 4000;
/// The most messages kept for one card.
const MAX_PER_CARD: usize = 200;
/// The largest record read back: the text, its images and their names fit well within it.
const RECORD_MAX_BYTES: u64 = 64 * 1024;
/// The largest wake state read back.
const WAKE_MAX_BYTES: u64 = 16 * 1024;
/// A message is kept at least this long, and longer while anything of its card is.
const KEEP_SECS: i64 = super::ANSWERED_KEEP.as_secs() as i64;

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
    #[serde(default)]
    images: Vec<FeedCardImage>,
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

pub(super) fn store(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(STORE)
}

/// Whether `source` has a message store herdr made: its `.herdr` and the store are folders,
/// not links (a source folder may be a link). Nothing is read, written or removed through
/// one that isn't.
fn has_store(source: &Path) -> bool {
    images::is_real_dir(&source.join(STATE_DIR)) && images::is_real_dir(&store(source))
}

/// The source's message store, made if it isn't there. `.herdr` is checked to be a folder,
/// not a link, before anything is made in it.
fn make_store(source: &Path) -> std::io::Result<PathBuf> {
    for dir in [source.join(STATE_DIR), store(source)] {
        private_dir(&dir)?;
        if !images::is_real_dir(&dir) {
            return Err(std::io::Error::other(format!(
                "{} is not a directory",
                dir.display()
            )));
        }
    }
    Ok(store(source))
}

fn path(source: &Path, id: &str, token: &str, suffix: &str) -> PathBuf {
    store(source).join(format!("{token}@{id}{suffix}"))
}

/// The folder of a message's images.
fn folder(source: &Path, id: &str, token: &str) -> PathBuf {
    path(source, id, token, "")
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// Whether nothing is at `path`. An error other than "not there" is not taken for absence.
fn absent(path: &Path) -> bool {
    matches!(std::fs::symlink_metadata(path), Err(err) if err.kind() == std::io::ErrorKind::NotFound)
}

/// Makes `options` refuse a link at `path` and never wait on a FIFO there.
#[cfg(unix)]
fn no_follow(options: &mut OpenOptions, _path: &Path) -> std::io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt as _;
    options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    Ok(())
}

#[cfg(not(unix))]
fn no_follow(_options: &mut OpenOptions, path: &Path) -> std::io::Result<()> {
    match std::fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(std::io::Error::other("a link")),
        _ => Ok(()),
    }
}

/// Opens `path` with `options` only if it is a regular file there, not a link to one.
fn open_regular(path: &Path, options: &mut OpenOptions) -> std::io::Result<File> {
    no_follow(options, path)?;
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::other("not a regular file"));
    }
    Ok(file)
}

/// The bytes of the regular file at `path`, if it holds at most `max`.
fn read_bounded(path: &Path, max: u64) -> Option<Vec<u8>> {
    let file = open_regular(path, OpenOptions::new().read(true)).ok()?;
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes).ok()?;
    (bytes.len() as u64 <= max).then_some(bytes)
}

/// The lock file at `path`, made if it isn't there.
fn open_lock(path: &Path) -> std::io::Result<File> {
    open_regular(
        path,
        OpenOptions::new().create(true).truncate(false).write(true),
    )
}

/// Runs `operation` holding the store's lock, which keeps a message being written and the
/// sweep of what one cut short left apart. The store must be herdr's ([`has_store`]).
fn with_store_lock<T>(
    source: &Path,
    operation: impl FnOnce() -> std::io::Result<T>,
) -> std::io::Result<T> {
    let lock = open_lock(&store(source).join(".lock"))?;
    lock.lock()?;
    operation()
}

/// What an entry of the store is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    /// `<token>@<id>.json`, a file: the message.
    Record,
    /// `<token>@<id>.wake`, a file: how waking `on-message` with it went.
    Wake,
    /// `<token>@<id>.lock`, a file: held while it is woken or removed.
    Lock,
    /// `<token>@<id>`, a folder: its images.
    Images,
    /// `.<token>@<id>.json.<pid>.tmp` or the same of its wake, a file: what [`write_private`]
    /// leaves when it is cut short.
    Temp,
}

/// One entry of a message store, as herdr names it.
struct Entry {
    kind: Kind,
    token: String,
    id: String,
    name: String,
}

/// What the store entry `name` of type `file_type` is; none for anything herdr does not
/// write there, which is then neither read, counted nor removed.
fn entry(name: &str, file_type: std::fs::FileType) -> Option<Entry> {
    let (kind, stem) = if file_type.is_dir() {
        (Kind::Images, name)
    } else if !file_type.is_file() {
        return None;
    } else if let Some(hidden) = name.strip_prefix('.') {
        let (written, pid) = hidden.strip_suffix(".tmp")?.rsplit_once('.')?;
        if pid.is_empty() || !pid.bytes().all(|byte| byte.is_ascii_digit()) {
            return None;
        }
        let stem = written
            .strip_suffix(".json")
            .or_else(|| written.strip_suffix(".wake"))?;
        (Kind::Temp, stem)
    } else {
        [
            (".json", Kind::Record),
            (".wake", Kind::Wake),
            (".lock", Kind::Lock),
        ]
        .into_iter()
        .find_map(|(suffix, kind)| Some((kind, name.strip_suffix(suffix)?)))?
    };
    let (token, id) = stem.split_once('@')?;
    (is_token(token) && is_card_id(id)).then(|| Entry {
        kind,
        token: token.to_owned(),
        id: id.to_owned(),
        name: name.to_owned(),
    })
}

/// Every entry herdr wrote in `source`'s message store; none when it has no store herdr made.
fn entries(source: &Path) -> Vec<Entry> {
    if !has_store(source) {
        return Vec::new();
    }
    let Ok(read) = std::fs::read_dir(store(source)) else {
        return Vec::new();
    };
    let mut found: Vec<Entry> = read
        .flatten()
        .filter_map(|item| entry(item.file_name().to_str()?, item.file_type().ok()?))
        .collect();
    found.sort_by(|a, b| a.name.cmp(&b.name));
    found
}

/// The record of message `token` about `id` in `source` (named `source_name`); none when
/// there is none or it is not one herdr wrote there.
fn read(source: &Path, source_name: &str, id: &str, token: &str) -> Option<Record> {
    let bytes = read_bounded(&path(source, id, token, ".json"), RECORD_MAX_BYTES)?;
    let record: Record = serde_json::from_slice(&bytes).ok()?;
    (record.v == VERSION
        && record.source == source_name
        && record.id == id
        && record.message == token)
        .then_some(record)
}

fn info(source: &Path, source_name: &str, record: Record) -> FeedMessage {
    let wake = record
        .wake
        .then(|| load_wake(source, &record.id, &record.message).unwrap_or_else(unreadable_wake));
    FeedMessage {
        source: source_name.to_owned(),
        id: record.id,
        message: record.message,
        at: record.at,
        text: record.text,
        generation: record.generation,
        images: record.images,
        wake,
    }
}

/// The messages kept under `dir` in `sources` about the cards `wanted` takes, oldest first
/// across them all. A record is read only when its name says it is about a wanted card.
fn gather(dir: &Path, sources: &[&str], wanted: &dyn Fn(&str, &str) -> bool) -> Vec<FeedMessage> {
    let mut found: Vec<(&str, Record)> = Vec::new();
    for &source_name in sources {
        if !is_name(source_name) {
            continue;
        }
        let source = dir.join(source_name);
        for entry in entries(&source) {
            if entry.kind == Kind::Record && wanted(source_name, &entry.id) {
                if let Some(record) = read(&source, source_name, &entry.id, &entry.token) {
                    found.push((source_name, record));
                }
            }
        }
    }
    found.sort_by(|(a_source, a), (b_source, b)| {
        a.sent
            .cmp(&b.sent)
            .then_with(|| a_source.cmp(b_source))
            .then_with(|| a.message.cmp(&b.message))
    });
    found
        .into_iter()
        .map(|(source_name, record)| info(&dir.join(source_name), source_name, record))
        .collect()
}

/// The messages about the cards `feed.list` lists (an entry's card is its `id` up to any
/// `/`), oldest first.
pub(super) fn listed(dir: &Path, cards: &[FeedCardInfo]) -> Vec<FeedMessage> {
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
    gather(dir, &sources, &|source, id| listed.contains(&(source, id)))
}

/// `feed.messages`: the messages about card `id` of `source`, oldest first.
pub(super) fn about(dir: &Path, source: &str, id: &str) -> Result<Vec<FeedMessage>, ErrorBody> {
    if !is_name(source) || !is_card_id(id) {
        return Err(error(
            "invalid_params",
            "source must be a plain name and id a card's",
        ));
    }
    Ok(gather(dir, &[source], &|_, of| of == id))
}

/// The folder of message `token` about `id` of `source` (named `source_name`), when the
/// message lists image `sha256`: `feed.image` serves a message's own images only.
pub(super) fn image_folder(
    source: &Path,
    source_name: &str,
    id: &str,
    token: &str,
    sha256: &str,
) -> Option<PathBuf> {
    if !has_store(source) {
        return None;
    }
    let record = read(source, source_name, id, token)?;
    record
        .images
        .iter()
        .any(|image| image.sha256 == sha256)
        .then(|| folder(source, id, token))
}

/// Whether herdr knows card `id` of `source`, each record found by its exact name: the card,
/// its waiting question, or an answer kept for it or a receipt of it. An error other than
/// "not there" is said rather than taken for either.
fn card_known(source: &Path, id: &str) -> std::io::Result<bool> {
    let card = format!("{id}.json");
    for path in [
        source.join(&card),
        super::receipts::waiting_dir(source).join(&card),
    ] {
        match std::fs::metadata(&path) {
            Ok(meta) if meta.is_file() => return Ok(true),
            Ok(_) => {}
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
    }
    let answer_of = |name: &str| {
        name.strip_suffix(".json")
            .and_then(|stem| stem.split_once('@'))
            .is_some_and(|(answer, of)| of == id && is_token(answer))
    };
    for dir in [source.join(STATE_DIR), super::receipts::store(source)] {
        let read = match std::fs::read_dir(&dir) {
            Ok(read) => read,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err),
        };
        for item in read {
            let item = item?;
            if item.file_name().to_str().is_some_and(answer_of) && item.file_type()?.is_file() {
                return Ok(true);
            }
        }
    }
    Ok(false)
}

/// `feed.discuss`: keeps what the owner said about a card, with the images `pending` holds
/// for it, then wakes the source's `on-message` once if it has one. The card is not touched.
/// Returns the message and what `on-message` printed.
pub(super) fn discuss(
    dir: &Path,
    params: &FeedDiscussParams,
    pending: Option<&PendingImages>,
    timeout: Duration,
    now: OffsetDateTime,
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
    let source = dir.join(&params.source);
    let not_found = || {
        error(
            "feed_card_not_found",
            format!("no card {}/{} on this machine", params.source, params.id),
        )
    };
    if !source.is_dir() {
        return Err(not_found());
    }
    match card_known(&source, &params.id) {
        Ok(true) => {}
        Ok(false) => return Err(not_found()),
        Err(err) => {
            return Err(error(
                "feed_read_failed",
                format!(
                    "couldn't look for card {}/{}: {err}",
                    params.source, params.id
                ),
            ))
        }
    }
    make_store(&source).map_err(write_failed)?;
    let record = with_store_lock(&source, || {
        let kept = entries(&source)
            .iter()
            .filter(|entry| entry.kind == Kind::Record && entry.id == params.id)
            .count();
        if kept >= MAX_PER_CARD {
            return Ok(Err(error(
                "feed_messages_full",
                format!("this card already has {MAX_PER_CARD} messages"),
            )));
        }
        let token = answer_id(now);
        let images = match pending {
            None => Vec::new(),
            Some(pending) => {
                images::attach_to(&source, pending, &folder(&source, &params.id, &token))?;
                pending
                    .entries
                    .iter()
                    .filter_map(|entry| serde_json::from_value(entry.clone()).ok())
                    .collect()
            }
        };
        let record = Record {
            v: VERSION,
            source: params.source.clone(),
            id: params.id.clone(),
            message: token.clone(),
            at: super::stamp(now),
            sent: i64::try_from(now.unix_timestamp_nanos()).unwrap_or(i64::MAX),
            text: params.text.clone(),
            generation: params.generation.clone(),
            images,
            wake: source.join(HOOK).is_file(),
        };
        // The wake is due before the message exists, so no message is ever left unwoken.
        let written = (|| {
            if record.wake {
                write_wake(&source, &record, &super::receipts::first_wake(now))?;
            }
            write_private(
                &path(&source, &record.id, &token, ".json"),
                &serde_json::to_vec(&record)?,
            )
        })();
        if let Err(err) = written {
            remove(&source, &record.id, &token);
            return Err(err);
        }
        Ok(Ok(record))
    })
    .map_err(write_failed)??;
    let output = if record.wake {
        match wake(&source, &record, timeout, now) {
            Woke::Ran(Ok(output)) => output,
            Woke::Ran(Err(why)) => Some(format!(
                "Message saved; on-message failed ({why}). herdr wakes it again."
            )),
            Woke::Busy => Some("Message saved; on-message is being woken.".to_owned()),
            Woke::Skipped => None,
        }
    } else {
        None
    };
    Ok((info(&source, &params.source, record), output))
}

/// How waking `on-message` with one message went: `<token>@<id>.wake`, written only by the
/// holder of the message's lock (or by the call that creates the message, before the
/// message exists). None when it can't be read.
fn load_wake(source: &Path, id: &str, token: &str) -> Option<FeedWake> {
    let bytes = read_bounded(&path(source, id, token, ".wake"), WAKE_MAX_BYTES)?;
    serde_json::from_slice(&bytes).ok()
}

/// What is shown, and done, for a wake whose state can't be read: due now.
fn unreadable_wake() -> FeedWake {
    FeedWake {
        status: FeedWakeStatus::Pending,
        attempts: 0,
        at: None,
        next: None,
        detail: Some("the wake record can't be read".to_owned()),
    }
}

fn write_wake(source: &Path, record: &Record, wake: &FeedWake) -> std::io::Result<()> {
    write_private(
        &path(source, &record.id, &record.message, ".wake"),
        &serde_json::to_vec(wake)?,
    )
}

/// What [`wake`] did with one message.
enum Woke {
    /// Another server is running `on-message` for it right now.
    Busy,
    /// Not due, done, or given up.
    Skipped,
    /// `on-message` ran: what it said, or why it failed.
    Ran(Result<Option<String>, String>),
}

/// What `on-message` reads on stdin: the message, with where each image is.
fn payload(source: &Path, record: &Record) -> Vec<u8> {
    let images: Vec<serde_json::Value> = record
        .images
        .iter()
        .map(|image| {
            serde_json::json!({
                "sha256": image.sha256,
                "mime": image.mime,
                "size": image.size,
                "name": image.name,
                "path": folder(source, &record.id, &record.message).join(&image.sha256),
            })
        })
        .collect();
    serde_json::to_vec(&serde_json::json!({
        "kind": "message",
        "source": record.source,
        "id": record.id,
        "message": record.message,
        "at": record.at,
        "text": record.text,
        "generation": record.generation,
        "images": images,
    }))
    .unwrap_or_default()
}

/// Runs the source's `on-message` once for `record` when it is due, unless another server is
/// running it right now. The attempt is recorded before the program starts, so one that is
/// cut short runs again. The first attempt runs however late; after that, a message older
/// than a day is given up without running the program.
fn wake(source: &Path, record: &Record, timeout: Duration, now: OffsetDateTime) -> Woke {
    let lock = match open_lock(&path(source, &record.id, &record.message, ".lock")) {
        Ok(lock) => lock,
        Err(err) => return Woke::Ran(Err(err.to_string())),
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Woke::Busy,
        Err(std::fs::TryLockError::Error(err)) => return Woke::Ran(Err(err.to_string())),
    }
    let loaded = load_wake(source, &record.id, &record.message);
    let first = loaded.as_ref().is_some_and(|state| state.attempts == 0);
    let mut state = loaded.unwrap_or_else(unreadable_wake);
    if state.status != FeedWakeStatus::Pending {
        return Woke::Skipped;
    }
    let expired = token_time(&record.message).is_none_or(|at| {
        now.unix_timestamp().saturating_sub(at) >= super::receipts::WAKE_GIVE_UP_SECS
    });
    if expired && !first {
        state.status = FeedWakeStatus::Failed;
        state.next = None;
        if let Err(err) = write_wake(source, record, &state) {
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
    if let Err(err) = write_wake(source, record, &state) {
        return Woke::Ran(Err(format!("couldn't record the attempt: {err}")));
    }
    let result = super::run_hook(
        &source.join(HOOK),
        HOOK,
        &path(source, &record.id, &record.message, ".json"),
        &payload(source, record),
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
    if let Err(err) = write_wake(source, record, &state) {
        tracing::warn!(error = %err, "feed: couldn't record how waking on-message went");
    }
    Woke::Ran(result)
}

/// Removes message `token` about `id`: its record first and, only once the record is gone,
/// its images and wake, so a listed message never loses them. False when the record is still
/// there.
fn remove(source: &Path, id: &str, token: &str) -> bool {
    match std::fs::remove_file(path(source, id, token, ".json")) {
        Ok(()) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => return false,
    }
    let _ = std::fs::remove_dir_all(folder(source, id, token));
    let _ = std::fs::remove_file(path(source, id, token, ".wake"));
    true
}

/// Removes an old message whose card is gone, unless a server is waking it: the message's
/// lock is held until all of it is removed.
fn retire(source: &Path, id: &str, token: &str) {
    let Ok(lock) = open_lock(&path(source, id, token, ".lock")) else {
        return;
    };
    if lock.try_lock().is_err() {
        return;
    }
    if remove(source, id, token) {
        let _ = std::fs::remove_file(path(source, id, token, ".lock"));
    }
}

/// Removes what a `feed.discuss` or a wake cut short left: a wake, a lock or an images folder
/// beside no record, and the temp files of a write that never finished. Under the store
/// lock, which `feed.discuss` holds until its record is written; a temp file only while its
/// message's lock is free too, since a wake writes under that one.
fn sweep(source: &Path) {
    if !has_store(source) {
        return;
    }
    let _ = with_store_lock(source, || {
        for entry in entries(source) {
            let at = store(source).join(&entry.name);
            let lock = path(source, &entry.id, &entry.token, ".lock");
            match entry.kind {
                Kind::Record => {}
                Kind::Images | Kind::Wake | Kind::Lock
                    if absent(&path(source, &entry.id, &entry.token, ".json")) =>
                {
                    let _ = if entry.kind == Kind::Images {
                        std::fs::remove_dir_all(at)
                    } else {
                        std::fs::remove_file(at)
                    };
                }
                Kind::Images | Kind::Wake | Kind::Lock => {}
                Kind::Temp => {
                    if open_lock(&lock).is_ok_and(|lock| lock.try_lock().is_ok()) {
                        let _ = std::fs::remove_file(at);
                    }
                }
            }
        }
        Ok(())
    });
}

/// The Feed host's work on messages, on every server's tick: what was cut short is swept,
/// each message past [`KEEP_SECS`] whose card has nothing left is removed, and each wake
/// that is due is run.
pub(super) fn tick(dir: &Path, now: OffsetDateTime) {
    for source_name in names(dir) {
        let source = dir.join(&source_name);
        if !has_store(&source) {
            continue;
        }
        sweep(&source);
        for entry in entries(&source) {
            if entry.kind != Kind::Record {
                continue;
            }
            let old = token_time(&entry.token)
                .is_some_and(|at| now.unix_timestamp().saturating_sub(at) >= KEEP_SECS);
            if old && !images::has_record(&source, &entry.id) {
                retire(&source, &entry.id, &entry.token);
                continue;
            }
            let Some(record) = read(&source, &source_name, &entry.id, &entry.token) else {
                continue;
            };
            if !record.wake {
                continue;
            }
            if let Woke::Ran(Err(why)) = wake(&source, &record, super::HANDLER_TIMEOUT, now) {
                tracing::warn!(source = %source_name, id = %entry.id, why = %why, "feed: on-message failed; it is woken again later");
            }
        }
    }
}

#[cfg(test)]
mod tests;
