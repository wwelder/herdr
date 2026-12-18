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

use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::images::{self, PendingImages};
use super::{answer_id, answer_time, error, is_name, names, private_dir, write_private};
use super::{with_lock, STATE_DIR};
use crate::api::schema::{
    ErrorBody, FeedCardImage, FeedDiscussParams, FeedMessage, FeedWake, FeedWakeStatus,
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

/// A message's token as herdr makes them (as an answer's): it names exactly one message.
pub(super) fn is_token(token: &str) -> bool {
    is_name(token) && !token.contains('@') && answer_time(token).is_some()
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

fn path(source: &Path, id: &str, token: &str, suffix: &str) -> PathBuf {
    store(source).join(format!("{token}@{id}{suffix}"))
}

/// The folder of a message's images.
pub(super) fn folder(source: &Path, id: &str, token: &str) -> PathBuf {
    path(source, id, token, "")
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// Every `(token, id)` of a message kept in `source`, from the names of its records.
fn keys(source: &Path) -> Vec<(String, String)> {
    if !has_store(source) {
        return Vec::new();
    }
    names(&store(source))
        .into_iter()
        .filter_map(|name| {
            let (token, id) = name.strip_suffix(".json")?.split_once('@')?;
            (is_token(token) && is_name(id)).then(|| (token.to_owned(), id.to_owned()))
        })
        .collect()
}

/// The record of message `token` about `id`; none when there is none or it can't be read
/// as one herdr wrote.
fn read(source: &Path, id: &str, token: &str) -> Option<Record> {
    let path = path(source, id, token, ".json");
    let meta = std::fs::symlink_metadata(&path).ok()?;
    if !meta.is_file() || meta.len() > RECORD_MAX_BYTES {
        return None;
    }
    let record: Record = serde_json::from_slice(&std::fs::read(path).ok()?).ok()?;
    (record.v == VERSION && record.id == id && record.message == token).then_some(record)
}

fn info(source: &Path, source_name: &str, record: Record) -> FeedMessage {
    let wake = record
        .wake
        .then(|| read_wake(source, &record.id, &record.message));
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

/// The messages kept about `id` in `source`, oldest first, in the order they were sent.
fn of(source: &Path, source_name: &str, id: Option<&str>) -> Vec<FeedMessage> {
    let mut found: Vec<Record> = keys(source)
        .into_iter()
        .filter(|(_, of)| id.is_none_or(|id| id == of))
        .filter_map(|(token, id)| read(source, &id, &token))
        .collect();
    found.sort_by(|a, b| a.sent.cmp(&b.sent).then_with(|| a.message.cmp(&b.message)));
    found
        .into_iter()
        .map(|record| info(source, source_name, record))
        .collect()
}

/// The messages about the cards `feed.list` lists (an entry's card is its `id` up to any
/// `/`), by source, each source's oldest first.
pub(super) fn listed(dir: &Path, cards: &[crate::api::schema::FeedCardInfo]) -> Vec<FeedMessage> {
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
    sources
        .into_iter()
        .filter(|source| is_name(source))
        .flat_map(|source| {
            of(&dir.join(source), source, None)
                .into_iter()
                .filter(|message| listed.contains(&(source, message.id.as_str())))
        })
        .collect()
}

/// `feed.messages`: the messages about card `id` of `source`, oldest first.
pub(super) fn about(dir: &Path, source: &str, id: &str) -> Result<Vec<FeedMessage>, ErrorBody> {
    if !is_name(source) || !is_name(id) {
        return Err(error("invalid_params", "source and id must be plain names"));
    }
    Ok(of(&dir.join(source), source, Some(id)))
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
    if !is_name(&params.source) || !is_name(&params.id) {
        return Err(invalid("source and id must be plain names"));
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
    if !source.is_dir() || !images::has_record(&source, &params.id) {
        return Err(error(
            "feed_card_not_found",
            format!("no card {}/{} on this machine", params.source, params.id),
        ));
    }
    private_dir(&source.join(STATE_DIR))
        .and_then(|()| private_dir(&store(&source)))
        .map_err(write_failed)?;
    if !has_store(&source) {
        return Err(write_failed(format!(
            "{} is not a directory",
            store(&source).display()
        )));
    }
    let record = with_lock(&store(&source).join(".lock"), || {
        if keys(&source)
            .iter()
            .filter(|(_, id)| *id == params.id)
            .count()
            >= MAX_PER_CARD
        {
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
/// holder of the message's lock (or by the call that creates the message). One that can't be
/// read is due now.
fn read_wake(source: &Path, id: &str, token: &str) -> FeedWake {
    std::fs::read(path(source, id, token, ".wake"))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or(FeedWake {
            status: FeedWakeStatus::Pending,
            attempts: 0,
            at: None,
            next: None,
            detail: Some("the wake record can't be read".to_owned()),
        })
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
    /// Not due.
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
/// cut short runs again.
fn wake(source: &Path, record: &Record, timeout: Duration, now: OffsetDateTime) -> Woke {
    let lock = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path(source, &record.id, &record.message, ".lock"))
    {
        Ok(lock) => lock,
        Err(err) => return Woke::Ran(Err(err.to_string())),
    };
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Woke::Busy,
        Err(std::fs::TryLockError::Error(err)) => return Woke::Ran(Err(err.to_string())),
    }
    let mut state = read_wake(source, &record.id, &record.message);
    let due = state.status == FeedWakeStatus::Pending
        && state
            .next
            .as_deref()
            .and_then(super::receipts::parse_stamp)
            .is_none_or(|next| next <= now.unix_timestamp());
    if !due {
        return Woke::Skipped;
    }
    state.attempts = state.attempts.saturating_add(1);
    state.status = FeedWakeStatus::Pending;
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
            if answer_time(&record.message).is_some_and(|at| {
                now.unix_timestamp().saturating_sub(at) >= super::receipts::WAKE_GIVE_UP_SECS
            }) {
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

/// Removes everything of message `token` about `id`: its record first, so it is never
/// listed without the rest.
fn remove(source: &Path, id: &str, token: &str) {
    let _ = std::fs::remove_file(path(source, id, token, ".json"));
    let _ = std::fs::remove_dir_all(folder(source, id, token));
    let _ = std::fs::remove_file(path(source, id, token, ".wake"));
}

/// Removes what a `feed.discuss` cut short left beside no record: a wake, a lock or an images
/// folder. Under the store lock, which `feed.discuss` holds until its record is written.
fn sweep(source: &Path) {
    if !has_store(source) {
        return;
    }
    let store = store(source);
    let _ = with_lock(&store.join(".lock"), || {
        for name in names(&store) {
            let leftover = store.join(&name);
            let (stem, folder) = match [".wake", ".lock"]
                .iter()
                .find_map(|suffix| name.strip_suffix(suffix))
            {
                Some(stem) => (stem, false),
                None if std::fs::symlink_metadata(&leftover).is_ok_and(|meta| meta.is_dir()) => {
                    (name.as_str(), true)
                }
                None => continue,
            };
            let Some((token, id)) = stem.split_once('@') else {
                continue;
            };
            if is_token(token) && is_name(id) && !path(source, id, token, ".json").exists() {
                let _ = if folder {
                    std::fs::remove_dir_all(leftover)
                } else {
                    std::fs::remove_file(leftover)
                };
            }
        }
        Ok(())
    });
}

/// The Feed host's work on messages, on every server's tick: each message past [`KEEP_SECS`]
/// whose card has nothing left is removed, and each wake that is due is run.
pub(super) fn tick(dir: &Path, now: OffsetDateTime) {
    for source_name in names(dir) {
        let source = dir.join(&source_name);
        if !has_store(&source) {
            continue;
        }
        sweep(&source);
        for (token, id) in keys(&source) {
            let old = answer_time(&token)
                .is_some_and(|at| now.unix_timestamp().saturating_sub(at) >= KEEP_SECS);
            if old && !images::has_record(&source, &id) {
                // Not while a server is waking it: its lock is held until all is removed.
                let held = std::fs::OpenOptions::new()
                    .write(true)
                    .open(path(&source, &id, &token, ".lock"))
                    .ok();
                if held.as_ref().is_some_and(|lock| lock.try_lock().is_err()) {
                    continue;
                }
                remove(&source, &id, &token);
                let _ = std::fs::remove_file(path(&source, &id, &token, ".lock"));
                drop(held);
                continue;
            }
            let Some(record) = read(&source, &id, &token) else {
                continue;
            };
            if !record.wake {
                continue;
            }
            if let Woke::Ran(Err(why)) = wake(&source, &record, super::HANDLER_TIMEOUT, now) {
                tracing::warn!(source = %source_name, id = %id, why = %why, "feed: on-message failed; it is woken again later");
            }
        }
    }
}

#[cfg(test)]
mod tests;
