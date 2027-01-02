//! The owner's messages about a card: what the owner says with `feed.discuss` without
//! answering it, a discussion on a card still open or a follow-up on one answered or done,
//! or on a request of his no card has taken on yet ([`super::requests`]).
//!
//! The owner's words are herdr's, what an agent did is its publisher's. herdr keeps each
//! message once, in its own state folder ([`super::messages_dir`]), never in a source's
//! folder, and never changes it. A message never answers its card: the card, its answer and
//! its state stay as they are, and nothing herdr decides reads a message. Once a message is
//! kept, herdr wakes the source's `on-message` program with it, if the source keeps one
//! ([`super::on_message`]), and nothing else; a publisher also reads its messages
//! (`feed.messages`, `feed.list`), and replies with a step in its card's `history` whose
//! `re` is the message's token.
//!
//! A message on a request is kept as one about a card is, its card's id the request's token
//! and its source the request's, and stays so: wherever a card published for the request
//! (`from` is `owner/<request>`) has its messages read, those of the request are with them
//! ([`of_request`]).
//!
//! The store is `<store>/<source>/<token>@<card>.json`, where `<source>` and `<card>` are
//! digests of the source's name and the card's id ([`key`]): any source and card `feed.list`
//! lists fits, on every OS. Folders and files are made for the owner alone as herdr's other
//! private ones are ([`super::private_dir`], [`super::create_private`],
//! [`super::write_private`]): a file takes no access from the folders above it. The store and
//! each source's folder are used only as folders of the owner's, never through a link
//! ([`source_folder`]), and a record is read only as a regular file of the owner's. A message
//! is one only when its record reads as one herdr wrote for that source, card and token
//! ([`read`]).
//!
//! A card's messages are those sent within [`KEEP_SECS`], and of those its newest
//! [`MAX_PER_CARD`] ([`current`]), wherever they are read; `feed.list` carries each card's
//! newest [`LIST_PER_CARD`] of them, so a long thread can't make the listing too large. Those
//! past its newest go when the card next takes a message, and every other on the tick.
//! Nothing is removed for any other reason: not whether the card is still there.
//!
//! Each source's folder has one lock, `.lock` ([`lock_of`]), made again if it is missing. A
//! writer (`feed.discuss`, the tick) opens it to write and holds it alone; a reader opens it
//! only to read, shares it and reads the folder whole, so it never sees a change half done.
//! A request waits at most [`LOCK_WAIT`] for it, all of a listing's sources together; a
//! source still busy then is said, never taken for one with no messages. The tick makes no
//! store and no folder, and in a folder no more than its lock.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;

use super::owner_images::Claimed;
use super::{
    answer_id, create_private, error, is_name, private_dir, receipts, requests, stamp,
    write_private, REPLY_SUFFIX, STATE_DIR,
};
use crate::api::schema::{
    ErrorBody, FeedCardImage, FeedCardInfo, FeedDiscussParams, FeedMessage, FeedRequest,
};

/// A source's folder's lock.
pub(super) const LOCK: &str = ".lock";
const VERSION: u32 = 1;
/// The longest message, in characters.
const TEXT_MAX_CHARS: usize = 4000;
/// The most messages kept for one card: its newest.
const MAX_PER_CARD: usize = 200;
/// The most messages `feed.list` carries for one card: its newest. `feed.messages` serves all
/// it keeps.
const LIST_PER_CARD: usize = 20;
/// The longest source name or card id taken, in bytes: more than any file name holds.
const NAME_MAX_BYTES: usize = 1024;
/// The largest record read back: the text and names fit well within it.
const RECORD_MAX_BYTES: u64 = 64 * 1024;
/// How long a message is kept after it was sent: 90 days.
pub(super) const KEEP_SECS: i64 = 90 * 24 * 60 * 60;
/// The longest a request waits for sources another holds: then they are said to be busy.
pub(super) const LOCK_WAIT: Duration = Duration::from_secs(5);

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
    /// The images the owner sent with it, kept under its token.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    images: Vec<FeedCardImage>,
}

impl Record {
    /// Where the record sits among its card's messages: by when it was sent, then by token.
    fn order(&self) -> (i64, &str) {
        (self.sent, &self.message)
    }
}

/// A token as herdr mints them ([`answer_id`]): Unix seconds, `-`, then 16 lowercase hex
/// digits. It names exactly one message, or one answer.
pub(crate) fn is_token(token: &str) -> bool {
    token_time(token).is_some()
}

/// When `token` was minted, in Unix seconds; none for anything that is not a token as herdr
/// mints them.
pub(super) fn minted(token: &str) -> Option<i64> {
    token_time(token)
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

/// Whether message `token` was sent [`KEEP_SECS`] before `now` or longer.
pub(super) fn expired(token: &str, now: OffsetDateTime) -> bool {
    token_time(token).is_some_and(|at| now.unix_timestamp().saturating_sub(at) >= KEEP_SECS)
}

/// A name `feed.list` can list a source by: a visible folder name.
pub(super) fn is_source(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX_BYTES
        && !name.starts_with('.')
        && !name.contains(['/', '\0'])
}

/// An id `feed.list` can list a card by: a visible file name less `.json`, not a card's reply
/// (`<id>.reply.json`).
pub(super) fn is_card_id(id: &str) -> bool {
    is_source(id) && !format!("{id}.json").ends_with(REPLY_SUFFIX)
}

/// What names a source or card in the store: 32 lowercase hex digits of the SHA-256 of
/// `name`, so a file name is short and plain whatever the name. The record says the names.
pub(super) fn key(name: &str) -> String {
    Sha256::digest(name.as_bytes())[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

pub(super) fn is_key(key: &str) -> bool {
    key.len() == 32
        && key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn record_name(token: &str, card: &str) -> String {
    format!("{token}@{card}.json")
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// What an entry of a source's folder is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// `<token>@<card>.json`: the message.
    Record,
    /// `.<token>@<card>.json.<pid>.tmp`: what [`write_private`] leaves when it is cut short.
    Temp,
}

/// One entry of a source's folder, as herdr names it.
struct Entry {
    part: Part,
    token: String,
    card: String,
    path: PathBuf,
}

/// The entries of `folder` herdr names, regular files only; none when it isn't there.
fn entries(folder: &Path) -> std::io::Result<Vec<Entry>> {
    let read = match std::fs::read_dir(folder) {
        Ok(read) => read,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut found = Vec::new();
    for item in read {
        let item = item?;
        if !item.file_type()?.is_file() {
            continue;
        }
        let Ok(name) = item.file_name().into_string() else {
            continue;
        };
        if let Some((part, token, card)) = entry(&name) {
            found.push(Entry {
                part,
                token,
                card,
                path: item.path(),
            });
        }
    }
    Ok(found)
}

/// What the entry `name` is; none for anything herdr does not write there.
fn entry(name: &str) -> Option<(Part, String, String)> {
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
    let (token, card) = record.strip_suffix(".json")?.split_once('@')?;
    (is_token(token) && is_key(card)).then(|| (part, token.to_owned(), card.to_owned()))
}

/// The record at `path` of message `token` about the card `card` names, of a source `source`
/// takes: none when it is not one herdr wrote there (another source's, another card's, another
/// version, a token that disagrees, too large, a link, no regular file, another user's). An
/// error reading it is said. The one way a record is read: listing, counting and removing
/// all go by it.
fn read(
    path: &Path,
    source: &dyn Fn(&str) -> bool,
    card: &str,
    token: &str,
) -> std::io::Result<Option<Record>> {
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
                && is_source(&record.source)
                && source(&record.source)
                && record.message == token
                && is_card_id(&record.id)
                && key(&record.id) == card
                && super::owner_images::are_images(&record.images)
        }))
}

/// Each card's messages among `records` at `now`: of those not [`expired`], its newest
/// `per_card`, oldest first; then the others. With [`MAX_PER_CARD`], the others are no longer
/// its messages.
fn current(
    records: Vec<Record>,
    now: OffsetDateTime,
    per_card: usize,
) -> (Vec<Record>, Vec<Record>) {
    let (mut over, records): (Vec<Record>, Vec<Record>) = records
        .into_iter()
        .partition(|record| expired(&record.message, now));
    let mut by_card: HashMap<String, Vec<Record>> = HashMap::new();
    for record in records {
        by_card.entry(record.id.clone()).or_default().push(record);
    }
    let mut kept = Vec::new();
    for (_, mut card) in by_card {
        card.sort_by(|a, b| a.order().cmp(&b.order()));
        let past = card.len().saturating_sub(per_card);
        kept.extend(card.split_off(past));
        over.extend(card);
    }
    kept.sort_by(|a, b| a.order().cmp(&b.order()));
    (kept, over)
}

fn info(record: Record) -> FeedMessage {
    FeedMessage {
        source: record.source,
        id: record.id,
        message: record.message,
        at: record.at,
        text: record.text,
        generation: record.generation,
        images: record.images,
    }
}

/// Waits until `deadline` for `take` to lock, trying at least once.
pub(super) fn lock_by(
    deadline: Instant,
    take: impl Fn() -> Result<(), std::fs::TryLockError>,
) -> std::io::Result<()> {
    loop {
        match take() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
            Err(std::fs::TryLockError::WouldBlock) if Instant::now() >= deadline => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "busy: another holds its lock",
                ))
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }
}

/// The messages of `source` kept in `store`, about the cards whose keys `wanted` takes and
/// not [`expired`] at `now`, each record read and checked ([`read`]), in no order: read under
/// the source's lock, shared, taken by `deadline`. A source with no messages has none.
fn records(
    store: &Path,
    source: &str,
    wanted: &dyn Fn(&str) -> bool,
    now: OffsetDateTime,
    deadline: Instant,
) -> std::io::Result<Vec<Record>> {
    let Some(folder) = source_folder(store, &key(source))? else {
        // No message has been kept for it.
        return Ok(Vec::new());
    };
    let lock = lock_of(&folder, false)?;
    lock_by(deadline, || lock.try_lock_shared())?;
    locked_records(&folder, source, wanted, now)
}

/// The folder in `store` of the source whose key is `source_key`, when there is one. `store`
/// and it must be folders of the owner's, not links ([`crate::platform::own_folder`]):
/// anything else there is an error, never followed, read or changed.
fn source_folder(store: &Path, source_key: &str) -> std::io::Result<Option<PathBuf>> {
    if !crate::platform::own_folder(store)? {
        return Ok(None);
    }
    let folder = store.join(source_key);
    Ok(crate::platform::own_folder(&folder)?.then_some(folder))
}

/// The lock of a source's `folder`, made for the owner alone if it isn't there (a folder
/// restored without it, say), and opened only as a regular file of the owner's: never through
/// a link, nor waited on as a FIFO ([`crate::platform::open_own_file`]). Every reader and
/// writer takes it here. A writer, who locks it alone, opens it to `write` too, as an
/// exclusive lock on an NFS mount needs; a reader only reads it, so a lock restored read-only
/// still lets messages be read.
pub(super) fn lock_of(folder: &Path, write: bool) -> std::io::Result<File> {
    let path = folder.join(LOCK);
    match create_private(&path, b"") {
        Err(err) if err.kind() != std::io::ErrorKind::AlreadyExists => return Err(err),
        _ => {}
    }
    crate::platform::open_own_file(&path, write).map_err(|err| {
        if err.kind() == std::io::ErrorKind::InvalidData {
            std::io::Error::new(err.kind(), format!("its lock is {err}"))
        } else {
            err
        }
    })
}

/// [`records`] for one who holds the lock of `folder`.
fn locked_records(
    folder: &Path,
    source: &str,
    wanted: &dyn Fn(&str) -> bool,
    now: OffsetDateTime,
) -> std::io::Result<Vec<Record>> {
    let mut found = Vec::new();
    for entry in entries(folder)? {
        // One sent too long ago, as its name says, is not read: no longer a message, it
        // can't keep the others from being read.
        if entry.part == Part::Record && wanted(&entry.card) && !expired(&entry.token, now) {
            if let Some(record) = read(&entry.path, &|of| of == source, &entry.card, &entry.token)?
            {
                found.push(record);
            }
        }
    }
    Ok(found)
}

/// The messages at `now` kept in `store` of the cards `wanted` takes, by source and id, each
/// card's newest `per_card`, oldest first across them all, the sources read by one
/// `deadline`; and the sources whose messages can't be read, with why.
fn gather(
    store: &Path,
    wanted: &HashSet<(&str, &str)>,
    now: OffsetDateTime,
    deadline: Instant,
    per_card: usize,
) -> (Vec<FeedMessage>, Vec<String>) {
    let mut sources: Vec<&str> = wanted.iter().map(|(source, _)| *source).collect();
    sources.sort_unstable();
    sources.dedup();
    let mut found: Vec<Record> = Vec::new();
    let mut errors = Vec::new();
    for source in sources {
        let keys: HashSet<String> = wanted
            .iter()
            .filter(|(of, _)| *of == source)
            .map(|(_, id)| key(id))
            .collect();
        match records(store, source, &|card| keys.contains(card), now, deadline) {
            Ok(records) => {
                let (kept, _) = current(
                    records
                        .into_iter()
                        .filter(|record| wanted.contains(&(source, record.id.as_str())))
                        .collect(),
                    now,
                    per_card,
                );
                found.extend(kept);
            }
            Err(err) => errors.push(format!("{source}: {err}")),
        }
    }
    found.sort_by(|a, b| (a.sent, &a.source, &a.message).cmp(&(b.sent, &b.source, &b.message)));
    (found.into_iter().map(info).collect(), errors)
}

fn unreadable(errors: &[String]) -> String {
    format!("messages can't be read for {}", errors.join("; "))
}

/// Whose messages are also those of the card `text`: the request in the store `requests` it
/// was published for, as the source it was sent to and its token.
// ponytail: found by the request's own record, so messages sent on one in its last days stop
// showing on its card when it goes (after 90 days, or past the newest kept), before they do.
fn of_request(
    requests: &Path,
    text: &str,
    now: OffsetDateTime,
) -> std::io::Result<Option<(String, String)>> {
    let Some(token) = requests::taken_by(text) else {
        return Ok(None);
    };
    Ok(requests::sent_to(requests, &token, now)?.map(|source| (source, token)))
}

/// The messages at `now` about the cards `feed.list` lists (an entry's card is its `id` up
/// to any `/`), about the requests of the store `requests` they were published for, and about
/// those it lists as `waiting`: each card's and request's newest [`LIST_PER_CARD`], oldest
/// first, and why any source's can't be listed, its sources read by `deadline`. Always some:
/// this host keeps messages.
pub(super) fn listed(
    store: &Path,
    requests: &Path,
    cards: &[FeedCardInfo],
    waiting: &[FeedRequest],
    now: OffsetDateTime,
    deadline: Instant,
) -> (Option<Vec<FeedMessage>>, Option<String>) {
    let mut taken: Vec<(String, String)> = Vec::new();
    let mut unlinked = Vec::new();
    for card in cards {
        match of_request(requests, card.card.as_deref().unwrap_or_default(), now) {
            Ok(request) => taken.extend(request),
            Err(err) => unlinked.push(format!("{}/{}'s request: {err}", card.source, card.id)),
        }
    }
    let wanted: HashSet<(&str, &str)> = cards
        .iter()
        .map(|card| {
            let id = card
                .id
                .split_once('/')
                .map_or(card.id.as_str(), |(id, _)| id);
            (card.source.as_str(), id)
        })
        .chain(
            taken
                .iter()
                .map(|(source, id)| (source.as_str(), id.as_str())),
        )
        .chain(
            waiting
                .iter()
                .map(|request| (request.source.as_str(), request.request.as_str())),
        )
        .collect();
    let (messages, mut errors) = gather(store, &wanted, now, deadline, LIST_PER_CARD);
    errors.extend(unlinked);
    (
        Some(messages),
        (!errors.is_empty()).then(|| unreadable(&errors)),
    )
}

/// `feed.messages`: the messages at `now` about card `id` of `source` under the Feed's folder
/// `feeds`, or request `id`, oldest first; a card's with those of the request in `requests` it
/// was published for, as any file of it says ([`card_files`]). A source whose messages can't be
/// read is an error, never an empty list.
pub(super) fn about(
    feeds: &Path,
    store: &Path,
    requests: &Path,
    source: &str,
    id: &str,
    now: OffsetDateTime,
) -> Result<Vec<FeedMessage>, ErrorBody> {
    if !is_source(source) || !is_card_id(id) {
        return Err(error(
            "invalid_params",
            "source must be a source's name and id a card's",
        ));
    }
    let failed = |err: std::io::Error| {
        error(
            "feed_read_failed",
            format!("couldn't look for the request of {source}/{id}: {err}"),
        )
    };
    let mut taken = HashSet::new();
    for file in card_files(feeds, source, id).map_err(failed)? {
        // One that can't be read, or went meanwhile, names no request; `feed.list` says so.
        let Ok(text) = std::fs::read_to_string(&file) else {
            continue;
        };
        // An answer kept in receipt mode holds its card's text as a field.
        let kept = serde_json::from_str::<serde_json::Value>(&text)
            .ok()
            .and_then(|kept| kept["card"].as_str().map(str::to_owned));
        for text in kept.iter().chain([&text]) {
            taken.extend(of_request(requests, text, now).map_err(failed)?);
        }
    }
    let mut wanted = HashSet::from([(source, id)]);
    wanted.extend(
        taken
            .iter()
            .map(|(source, id)| (source.as_str(), id.as_str())),
    );
    let deadline = Instant::now() + LOCK_WAIT;
    let (messages, errors) = gather(store, &wanted, now, deadline, MAX_PER_CARD);
    if !errors.is_empty() {
        return Err(error("feed_read_failed", unreadable(&errors)));
    }
    Ok(messages)
}

/// The names in `folder`; none when it isn't there or is no folder. Any other error is said.
pub(super) fn names(folder: &Path) -> std::io::Result<Vec<String>> {
    let read = match std::fs::read_dir(folder) {
        Ok(read) => read,
        Err(err)
            if matches!(
                err.kind(),
                std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory
            ) =>
        {
            return Ok(Vec::new())
        }
        Err(err) => return Err(err),
    };
    let mut found = Vec::new();
    for item in read {
        if let Ok(name) = item?.file_name().into_string() {
            found.push(name);
        }
    }
    Ok(found)
}

/// Whether `path` is a folder (`true`) or a regular file (`false`), a link followed; none for
/// anything else or nothing there. Any other error is said.
fn kind(path: &Path) -> std::io::Result<Option<bool>> {
    match std::fs::metadata(path) {
        Ok(meta) if meta.is_dir() => Ok(Some(true)),
        Ok(meta) if meta.is_file() => Ok(Some(false)),
        Ok(_) => Ok(None),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) => Err(err),
    }
}

/// Whether `folder` holds an entry `matches` takes that is a folder (`is_folder`) or a
/// regular file, each found by its exact name as listed: on a filesystem that ignores case,
/// `Q.json` is not `q.json`.
pub(super) fn holds(
    folder: &Path,
    matches: &dyn Fn(&str) -> bool,
    is_folder: bool,
) -> std::io::Result<bool> {
    for name in names(folder)? {
        if matches(&name) && kind(&folder.join(&name))? == Some(is_folder) {
            return Ok(true);
        }
    }
    Ok(false)
}

/// A folder where a card may be known, which of its names are the card's, and whether those
/// are folders.
type Lookup<'a> = (PathBuf, &'a dyn Fn(&str) -> bool, bool);

/// Whether herdr knows card `id` of `source` ([`card_files`]). Which cards take messages.
pub(super) fn card_known(feeds: &Path, source: &str, id: &str) -> std::io::Result<bool> {
    Ok(!card_files(feeds, source, id)?.is_empty())
}

/// What there is of card `id` of `source` under the Feed's folder `feeds`: the card's
/// file, its waiting question, the answers kept for it (old-style or in receipt mode) and the card's snapshots
/// (`<token>@<id>.json`, `<token>@<id>`, a folder); with none of them, its answers put away. Only reads; an error is said, not taken
/// for nothing there.
fn card_files(feeds: &Path, source: &str, id: &str) -> std::io::Result<Vec<PathBuf>> {
    use receipts::{CARDS, QUESTIONS, STORE as RECEIPTS};
    let mut found = Vec::new();
    if !holds(feeds, &|name| name == source, true)? {
        return Ok(found);
    }
    let folder = feeds.join(source);
    let card = format!("{id}.json");
    let of_card = |stem: &str| {
        stem.split_once('@')
            .is_some_and(|(token, of)| of == id && is_token(token))
    };
    let answer = |name: &str| name.strip_suffix(".json").is_some_and(of_card);
    let waiting = |name: &str| name == card;
    let state = folder.join(STATE_DIR);
    let receipts = state.join(RECEIPTS);
    let lists: [Lookup; 5] = [
        (folder, &waiting, false),
        (receipts.join(QUESTIONS), &waiting, false),
        (state, &answer, false),
        (receipts.clone(), &answer, false),
        (receipts.join(CARDS), &of_card, true),
    ];
    let mut look = |(folder, matches, is_folder): Lookup| {
        for name in names(&folder)?.into_iter().filter(|name| matches(name)) {
            let path = folder.join(name);
            if kind(&path)? == Some(is_folder) {
                found.push(path);
            }
        }
        std::io::Result::Ok(found.len())
    };
    let mut count = 0;
    for list in lists {
        count = look(list)?;
    }
    if count == 0 {
        for (_, month) in super::archive::months(&feeds.join(source))? {
            for folder in super::archive::records(&month) {
                look((folder, &answer, false))?;
            }
        }
    }
    Ok(found)
}

/// Makes `store` a folder for the owner alone, with the folders above it, if it isn't there;
/// one that is no folder of the owner's, or a link, is neither followed nor changed, and is
/// `gone`. Every writer to one of herdr's stores of the owner's words comes through here.
pub(super) fn own_store(store: &Path, gone: &str) -> std::io::Result<()> {
    if let Some(parent) = store.parent() {
        std::fs::create_dir_all(parent)?;
    }
    private_dir(store)?;
    if !crate::platform::own_folder(store)? {
        return Err(std::io::Error::new(std::io::ErrorKind::NotFound, gone));
    }
    // A store made otherwise is made the owner's alone.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        std::fs::set_permissions(store, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// The folder of `source` in `store`, made private (with the store) if it isn't there, and
/// its lock, taken alone by `deadline`.
fn take(store: &Path, source: &str, deadline: Instant) -> std::io::Result<(PathBuf, File)> {
    const GONE: &str = "the message store is gone";
    let gone = || std::io::Error::new(std::io::ErrorKind::NotFound, GONE);
    own_store(store, GONE)?;
    let source_key = key(source);
    private_dir(&store.join(&source_key))?;
    let folder = source_folder(store, &source_key)?.ok_or_else(gone)?;
    let lock = lock_of(&folder, true)?;
    lock_by(deadline, || lock.try_lock())?;
    Ok((folder, lock))
}

/// Removes `records` from `folder`, saying in the log any that can't be.
fn remove(folder: &Path, records: &[Record]) {
    for record in records {
        let path = folder.join(record_name(&record.message, &key(&record.id)));
        if let Err(err) = std::fs::remove_file(&path) {
            if err.kind() != std::io::ErrorKind::NotFound {
                tracing::warn!(path = %path.display(), error = %err, "feed: a message couldn't be removed");
            }
        }
    }
}

/// `feed.discuss`: keeps in `store` what the owner said about a card of the Feed's folder
/// `feeds`, or about a request in `requests` sent to that source, whether or not a card has
/// taken it on by now, sent `now`. The card and the source's folder are not touched and nothing runs
/// here: `feed.discuss` wakes `on-message` once this returns ([`super::on_message`]).
/// Once it is written, the card's messages past its newest [`MAX_PER_CARD`] go.
pub(super) fn discuss(
    feeds: &Path,
    store: &Path,
    requests: &Path,
    params: &FeedDiscussParams,
    images: Option<&Claimed>,
    now: OffsetDateTime,
) -> Result<FeedMessage, ErrorBody> {
    let invalid = |message: &str| error("invalid_params", message);
    if !is_source(&params.source) || !is_card_id(&params.id) {
        return Err(invalid("source must be a source's name and id a card's"));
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
    let known = card_known(feeds, &params.source, &params.id).and_then(|known| {
        Ok(known
            || requests::sent_to(requests, &params.id, now)?
                .is_some_and(|source| source == params.source))
    });
    let known = known.map_err(|err| {
        error(
            "feed_read_failed",
            format!("couldn't look for card {shown}: {err}"),
        )
    })?;
    if !known {
        return Err(error(
            "feed_card_not_found",
            format!("no card {shown} on this machine"),
        ));
    }
    let (folder, _lock) =
        take(store, &params.source, Instant::now() + LOCK_WAIT).map_err(write_failed)?;
    let card = key(&params.id);
    let mut all = locked_records(&folder, &params.source, &|of| of == card, now)
        .map_err(|err| {
            error(
                "feed_read_failed",
                format!("couldn't read the messages of {shown}: {err}"),
            )
        })?
        .into_iter()
        .filter(|record| record.id == params.id)
        .collect::<Vec<_>>();
    let token = answer_id(now);
    let record = Record {
        v: VERSION,
        source: params.source.clone(),
        id: params.id.clone(),
        message: token.clone(),
        at: stamp(now),
        sent: i64::try_from(now.unix_timestamp_nanos()).unwrap_or(i64::MAX),
        text: params.text.clone(),
        generation: params.generation.clone(),
        images: images
            .map(|claimed| claimed.images.clone())
            .unwrap_or_default(),
    };
    all.push(record.clone());
    let (_, over) = current(all, now, MAX_PER_CARD);
    if over.iter().any(|old| old.message == token) {
        return Err(error(
            "feed_write_failed",
            format!(
                "card {shown} has {MAX_PER_CARD} messages sent after this one: is the clock behind?"
            ),
        ));
    }
    let bytes = serde_json::to_vec(&record).map_err(write_failed)?;
    // The images are kept first: a record never names images that aren't there.
    if let Some(claimed) = images {
        claimed.attach(&token).map_err(write_failed)?;
    }
    write_private(&folder.join(record_name(&token, &card)), &bytes).map_err(|err| {
        if let Some(claimed) = images {
            claimed.detach(&token);
        }
        write_failed(err)
    })?;
    // The newest are kept: the others go only once the new message is there.
    remove(&folder, &over);
    Ok(info(record))
}

/// The Feed host's work on messages, on every server's tick, each source's folder in `store`
/// under its lock (one another holds waits for the next tick): what a write cut short left
/// is removed, so is every message its name says was sent [`KEEP_SECS`] ago or more, and so
/// is each past its card's newest [`MAX_PER_CARD`].
pub(super) fn tick(store: &Path, now: OffsetDateTime) {
    let sources = match crate::platform::own_folder(store).and_then(|_| std::fs::read_dir(store)) {
        Ok(read) => read,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return,
        Err(err) => {
            tracing::debug!(error = %err, "feed: the message store can't be listed");
            return;
        }
    };
    for item in sources.flatten() {
        let Some(source_key) = item
            .file_name()
            .to_str()
            .filter(|name| is_key(name))
            .map(str::to_owned)
        else {
            continue;
        };
        let tidied = source_folder(store, &source_key).and_then(|folder| match folder {
            Some(folder) => tidy(&folder, now),
            None => Ok(()),
        });
        if let Err(err) = tidied {
            tracing::debug!(folder = %item.path().display(), error = %err, "feed: a source's messages can't be tidied");
        }
    }
}

/// [`tick`]'s work on one source's folder.
fn tidy(folder: &Path, now: OffsetDateTime) -> std::io::Result<()> {
    let lock = lock_of(folder, true)?;
    match lock.try_lock() {
        Ok(()) => {}
        Err(std::fs::TryLockError::WouldBlock) => return Ok(()),
        Err(std::fs::TryLockError::Error(err)) => return Err(err),
    }
    let mut cards: HashMap<String, Vec<Entry>> = HashMap::new();
    for entry in entries(folder)? {
        // Every write is made under the lock held here, so a temp file now is one whose
        // write was cut short; a record whose name says it is too old is no message, whatever
        // it holds.
        if entry.part == Part::Temp || expired(&entry.token, now) {
            if let Err(err) = std::fs::remove_file(&entry.path) {
                tracing::debug!(path = %entry.path.display(), error = %err, "feed: an old message can't be removed");
            }
        } else {
            cards.entry(entry.card.clone()).or_default().push(entry);
        }
    }
    // The folder's name is its source's key: a record of a source with another key is not one
    // of this folder's, read as everywhere else ([`read`]).
    let of_folder = folder
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default()
        .to_owned();
    let source = |name: &str| key(name) == of_folder;
    for (_, card) in cards {
        if card.len() <= MAX_PER_CARD {
            continue;
        }
        let mut found = Vec::new();
        for entry in &card {
            match read(&entry.path, &source, &entry.card, &entry.token) {
                Ok(Some(record)) => found.push(record),
                Ok(None) => {}
                Err(err) => {
                    tracing::debug!(path = %entry.path.display(), error = %err, "feed: a message can't be read");
                }
            }
        }
        remove(folder, &current(found, now, MAX_PER_CARD).1);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
