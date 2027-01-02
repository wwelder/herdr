//! The owner's requests: what the owner asks a source to take on with `feed.create` ("+ New
//! Card"), the way one opens a ticket.
//!
//! Like the owner's messages ([`super::messages`]), a request is the owner's words, so herdr
//! keeps it once, in its own state folder ([`super::requests_dir`]), never in a source's
//! folder, and never changes it. herdr runs and wakes nothing for one: a source reads the
//! requests (`feed.requests`, `feed.list`) and takes one on by publishing a card of its own
//! whose `from` is `owner/<request>`. herdr serves that card as any other and marks nothing on
//! the request, which stays as the owner sent it; `feed.list` leaves out a request while any
//! card on disk was published for it ([`Taken`]), listed or not, and `feed.requests` serves
//! it all the same.
//!
//! The store is one folder of the owner's, `<store>/<token>.json`, made and checked as the
//! message store is ([`own_store`]), with one lock, `.lock`, taken the same way
//! ([`lock_of`]): a writer holds it alone, a reader shares it, and a request waits at most
//! [`LOCK_WAIT`] for it. A record is read only as a regular file of the owner's that reads as
//! one herdr wrote under its name ([`read`]).
//!
//! The requests kept are those sent within [`KEEP_SECS`](super::messages::KEEP_SECS), and
//! of those the newest [`MAX_KEPT`] ([`current`]); `feed.list` carries the newest
//! [`LIST_MAX`] of them no card has taken on. Those past the newest go when a request is next opened, and every
//! other on the tick.

use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::time::Instant;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::messages::{
    expired, holds, is_source, is_token, lock_by, lock_of, own_store, LOCK_WAIT,
};
use super::owner_images::Claimed;
use super::{answer_id, error, stamp, write_private};
use crate::api::schema::{ErrorBody, FeedCardImage, FeedCreateParams, FeedRequest};

const VERSION: u32 = 1;
/// The longest title, in characters.
const TITLE_MAX_CHARS: usize = 200;
/// The longest body, in characters.
const BODY_MAX_CHARS: usize = 4000;
/// The most requests kept: the newest.
const MAX_KEPT: usize = 200;
/// The most requests `feed.list` carries: the newest not taken on. `feed.requests` serves all kept.
const LIST_MAX: usize = 50;
/// The largest record read back: the title and body fit well within it.
const RECORD_MAX_BYTES: u64 = 64 * 1024;
const GONE: &str = "the request store is gone";

/// One request as herdr keeps it, written once.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Record {
    v: u32,
    request: String,
    source: String,
    title: String,
    body: String,
    /// When it was sent, to the second, as every Feed time is served.
    at: String,
    /// When it was sent, in nanoseconds since the Unix epoch: the order of requests sent in
    /// the same second.
    sent: i64,
    /// The images the owner sent with it, kept under its token.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    images: Vec<FeedCardImage>,
}

impl Record {
    /// Where the record sits among the requests: by when it was sent, then by token.
    fn order(&self) -> (i64, &str) {
        (self.sent, &self.request)
    }

    fn info(self) -> FeedRequest {
        FeedRequest {
            request: self.request,
            source: self.source,
            title: self.title,
            body: self.body,
            at: self.at,
            images: self.images,
        }
    }
}

/// What a title and body must be; none when they are fine.
fn refusal(title: &str, body: &str) -> Option<String> {
    if title.trim().is_empty() {
        Some("title is required".to_owned())
    } else if title.chars().count() > TITLE_MAX_CHARS {
        Some(format!("title is longer than {TITLE_MAX_CHARS} characters"))
    } else if body.chars().count() > BODY_MAX_CHARS {
        Some(format!("body is longer than {BODY_MAX_CHARS} characters"))
    } else {
        None
    }
}

fn record_name(token: &str) -> String {
    format!("{token}.json")
}

/// What an entry of the store is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// `<token>.json`: the request.
    Record,
    /// `.<token>.json.<pid>.tmp`: what [`write_private`] leaves when it is cut short.
    Temp,
}

struct Entry {
    part: Part,
    token: String,
    path: PathBuf,
}

/// What the entry `name` is; none for anything herdr does not write there.
fn entry(name: &str) -> Option<(Part, String)> {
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
    let token = record.strip_suffix(".json")?;
    is_token(token).then(|| (part, token.to_owned()))
}

/// The entries of `store` herdr names, regular files only.
fn entries(store: &Path) -> std::io::Result<Vec<Entry>> {
    let mut found = Vec::new();
    for item in std::fs::read_dir(store)? {
        let item = item?;
        if !item.file_type()?.is_file() {
            continue;
        }
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if let Some((part, token)) = entry(&name) {
            found.push(Entry {
                part,
                token,
                path: item.path(),
            });
        }
    }
    Ok(found)
}

/// The record at `path` of request `token`: none when it is not one herdr wrote there
/// (another version, a token that disagrees, a title or body herdr would refuse, too large, a
/// link, no regular file, another user's). An error reading it is said. The one way a record
/// is read.
fn read(path: &Path, token: &str) -> std::io::Result<Option<Record>> {
    use std::io::Read as _;
    let mut bytes = Vec::new();
    match crate::platform::open_own_file(path, false) {
        Ok(file) => file.take(RECORD_MAX_BYTES + 1).read_to_end(&mut bytes)?,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::InvalidData
            ) =>
        {
            return Ok(None)
        }
        Err(err) => return Err(err),
    };
    if bytes.len() as u64 > RECORD_MAX_BYTES {
        return Ok(None);
    }
    Ok(serde_json::from_slice::<Record>(&bytes)
        .ok()
        .filter(|record| {
            record.v == VERSION
                && record.request == token
                && is_source(&record.source)
                && refusal(&record.title, &record.body).is_none()
                && super::owner_images::are_images(&record.images)
        }))
}

/// The requests among `records` at `now`: of those not [`expired`], the newest [`MAX_KEPT`],
/// newest first; then the others, which are no longer kept.
fn current(records: Vec<Record>, now: OffsetDateTime) -> (Vec<Record>, Vec<Record>) {
    let (mut over, mut kept): (Vec<Record>, Vec<Record>) = records
        .into_iter()
        .partition(|record| expired(&record.request, now));
    kept.sort_by(|a, b| b.order().cmp(&a.order()));
    if kept.len() > MAX_KEPT {
        over.extend(kept.split_off(MAX_KEPT));
    }
    (kept, over)
}

/// The requests kept in `store` at `now`, for one who holds its lock, each read and checked
/// ([`read`]), in no order. One whose name says it was sent too long ago is not read.
fn locked(store: &Path, now: OffsetDateTime) -> std::io::Result<Vec<Record>> {
    let mut found = Vec::new();
    for entry in entries(store)? {
        if entry.part == Part::Record && !expired(&entry.token, now) {
            if let Some(record) = read(&entry.path, &entry.token)? {
                found.push(record);
            }
        }
    }
    Ok(found)
}

/// The requests kept in `store` at `now`, newest first, read under its lock, shared, taken
/// by `deadline`. No store is no requests; one that is no folder of the owner's, or a link,
/// is an error, never followed.
fn kept(store: &Path, now: OffsetDateTime, deadline: Instant) -> std::io::Result<Vec<Record>> {
    if !crate::platform::own_folder(store)? {
        return Ok(Vec::new());
    }
    let lock = lock_of(store, false)?;
    lock_by(deadline, || lock.try_lock_shared())?;
    Ok(current(locked(store, now)?, now).0)
}

fn unreadable(err: std::io::Error) -> String {
    format!("requests can't be read: {err}")
}

/// The requests cards were published for: the `<request>` of each card's `from`,
/// `owner/<request>`.
#[derive(Debug, Default)]
pub(super) struct Taken(HashSet<String>);

impl Taken {
    /// Notes the request the card `text` was published for, when it names one. Space around
    /// `from` is not part of it.
    pub(super) fn note(&mut self, text: &str) {
        self.0.extend(taken_by(text));
    }

    #[cfg(test)]
    pub(super) fn has(&self, request: &str) -> bool {
        self.0.contains(request)
    }

    /// Notes `request`, known from a card put away.
    pub(super) fn add(&mut self, request: String) {
        self.0.insert(request);
    }
}

/// The request the card `text` was published for, when it names one: its token.
pub(super) fn taken_by(text: &str) -> Option<String> {
    // Most cards name none: they are not parsed.
    if !text.contains("\"from\"") {
        return None;
    }
    let card = serde_json::from_str::<serde_json::Value>(text).ok()?;
    let (owner, request) = card["from"].as_str()?.trim().split_once('/')?;
    (owner == super::changes::OWNER).then(|| request.to_owned())
}

/// The source request `token` was sent to, while it is kept in `store`; none for anything
/// else. Read without the store's lock: a record is written whole and never changed.
pub(super) fn sent_to(
    store: &Path,
    token: &str,
    now: OffsetDateTime,
) -> std::io::Result<Option<String>> {
    if !is_token(token) || expired(token, now) || !crate::platform::own_folder(store)? {
        return Ok(None);
    }
    Ok(read(&store.join(record_name(token)), token)?.map(|record| record.source))
}

/// What `feed.list` carries of the requests at `now`: the newest [`LIST_MAX`] not `taken`,
/// newest first, and why they can't be listed, when they can't, read by `deadline`. Always some: this host
/// keeps requests.
pub(super) fn listed(
    store: &Path,
    taken: &Taken,
    now: OffsetDateTime,
    deadline: Instant,
) -> (Option<Vec<FeedRequest>>, Option<String>) {
    match kept(store, now, deadline) {
        Ok(records) => (
            Some(
                records
                    .into_iter()
                    .filter(|record| !taken.0.contains(&record.request))
                    .take(LIST_MAX)
                    .map(Record::info)
                    .collect(),
            ),
            None,
        ),
        Err(err) => (Some(Vec::new()), Some(unreadable(err))),
    }
}

/// `feed.requests`: every request kept at `now`, newest first. A store that can't be read is
/// an error, never an empty list.
pub(super) fn all(store: &Path, now: OffsetDateTime) -> Result<Vec<FeedRequest>, ErrorBody> {
    kept(store, now, Instant::now() + LOCK_WAIT)
        .map(|records| records.into_iter().map(Record::info).collect())
        .map_err(|err| error("feed_read_failed", unreadable(err)))
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// Removes `records` from `store`, saying in the log any that can't be.
fn remove(store: &Path, records: &[Record]) {
    for record in records {
        let path = store.join(record_name(&record.request));
        if let Err(err) = std::fs::remove_file(&path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), error = %err, "feed: a request couldn't be removed");
            }
        }
    }
}

/// `feed.create`: keeps in `store` what the owner asked a source of the Feed's folder `feeds`
/// to take on, sent `now`. No source's folder is touched and nothing runs. Once it is written,
/// the requests past the newest [`MAX_KEPT`] go.
pub(super) fn create(
    feeds: &Path,
    store: &Path,
    params: &FeedCreateParams,
    images: Option<&Claimed>,
    now: OffsetDateTime,
) -> Result<FeedRequest, ErrorBody> {
    let invalid = |message: &str| error("invalid_params", message);
    if !is_source(&params.source) {
        return Err(invalid("source must be a source's name"));
    }
    if let Some(refused) = refusal(&params.title, &params.body) {
        return Err(invalid(&refused));
    }
    let known = holds(feeds, &|name| name == params.source, true).map_err(|err| {
        error(
            "feed_read_failed",
            format!("couldn't look for source {}: {err}", params.source),
        )
    })?;
    if !known {
        return Err(error(
            "feed_source_not_found",
            format!("no source {} on this machine", params.source),
        ));
    }
    own_store(store, GONE).map_err(write_failed)?;
    let lock = lock_of(store, true).map_err(write_failed)?;
    lock_by(Instant::now() + LOCK_WAIT, || lock.try_lock()).map_err(write_failed)?;
    let mut all = locked(store, now).map_err(|err| error("feed_read_failed", unreadable(err)))?;
    let token = answer_id(now);
    let record = Record {
        v: VERSION,
        request: token.clone(),
        source: params.source.clone(),
        title: params.title.clone(),
        body: params.body.clone(),
        at: stamp(now),
        sent: i64::try_from(now.unix_timestamp_nanos()).unwrap_or(i64::MAX),
        images: images
            .map(|claimed| claimed.images.clone())
            .unwrap_or_default(),
    };
    all.push(record.clone());
    let (_, over) = current(all, now);
    if over.iter().any(|old| old.request == token) {
        return Err(error(
            "feed_write_failed",
            format!("{MAX_KEPT} requests were sent after this one: is the clock behind?"),
        ));
    }
    let bytes = serde_json::to_vec(&record).map_err(write_failed)?;
    // The images are kept first: a record never names images that aren't there.
    if let Some(claimed) = images {
        claimed.attach(&token).map_err(write_failed)?;
    }
    write_private(&store.join(record_name(&token)), &bytes).map_err(|err| {
        if let Some(claimed) = images {
            claimed.detach(&token);
        }
        write_failed(err)
    })?;
    // The newest are kept: the others go only once the new request is there.
    remove(store, &over);
    Ok(record.info())
}

/// The Feed host's work on requests, on every server's tick, under the store's lock (one
/// another holds waits for the next tick): what a write cut short left is removed, so is
/// every request its name says was sent [`KEEP_SECS`](super::messages::KEEP_SECS) ago or
/// more, and so is each past the newest [`MAX_KEPT`]. The tick makes no store, and in it no
/// more than its lock.
pub(super) fn tick(store: &Path, now: OffsetDateTime) {
    if let Err(err) = tidy(store, now) {
        tracing::debug!(error = %err, "feed: the requests can't be tidied");
    }
}

fn tidy(store: &Path, now: OffsetDateTime) -> std::io::Result<()> {
    match crate::platform::own_folder(store) {
        Ok(true) => {}
        Ok(false) => return Ok(()),
        Err(err) => return Err(err),
    }
    let lock = lock_of(store, true)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(err)) => return Err(err),
    }
    let mut records = Vec::new();
    for entry in entries(store)? {
        // Every write is made under the lock held here, so a temp file now is one whose
        // write was cut short; a record whose name says it is too old is no request, whatever
        // it holds.
        if entry.part == Part::Temp || expired(&entry.token, now) {
            if let Err(err) = std::fs::remove_file(&entry.path) {
                tracing::debug!(path = %entry.path.display(), error = %err, "feed: an old request can't be removed");
            }
        } else {
            records.push(entry);
        }
    }
    if records.len() <= MAX_KEPT {
        return Ok(());
    }
    let mut found = Vec::new();
    for entry in &records {
        match read(&entry.path, &entry.token) {
            Ok(Some(record)) => found.push(record),
            Ok(None) => {}
            Err(err) => {
                tracing::debug!(path = %entry.path.display(), error = %err, "feed: a request can't be read");
            }
        }
    }
    remove(store, &current(found, now).1);
    Ok(())
}

#[cfg(test)]
mod tests;
