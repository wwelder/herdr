//! The message store on unix: `<source>/.herdr/messages/`, herdr's alone, used only through
//! a handle to it ([`Dir`]): nothing in it is opened, made or removed through a link, and it
//! passes no other access on to what herdr makes in it.
//!
//! A message is `<token>@<card>.json`, where `<card>` is a digest of its card's id
//! ([`card_key`]): any id `feed.list` lists fits, however long. Its entries are known by their
//! exact names and types ([`entry`]), and a message is one only when its record reads as one
//! herdr wrote for that source, card and token ([`read`]): only those are counted, listed and
//! removed. A card's messages are those sent within [`KEEP_SECS`], and of those its newest
//! [`MAX_PER_CARD`] ([`current`]), wherever they are read; the others go when the card next
//! takes a message or on the tick.
//!
//! The store is locked through its own handle, so locking makes nothing in it; it needs a
//! filesystem whose `flock` locks folders (a local one). A reader reads it whole under a
//! shared lock, so it never sees a write half done, and waits for a lock at most
//! [`LOCK_WAIT`]. Whoever changes it gets it only through [`Changing`], locked alone: the
//! owner's `feed.discuss` makes it owner-only and passing no access on first, before it
//! writes anything; the tick only removes, and makes nothing. A store that can't be read is
//! said, never taken for an empty one. A source is found by its exact name and
//! opened once ([`Feeds`]), and its card is looked up relative to that folder.

use std::collections::{HashMap, HashSet};
use std::path::Path;

use serde::{Deserialize, Serialize};
use sha2::{Digest as _, Sha256};
use time::OffsetDateTime;

use super::{is_token, token_time};
use crate::api::feed::dir::{Dir, Kind, Lock};
use crate::api::feed::{answer_id, error, is_name, receipts, stamp, REPLY_SUFFIX, STATE_DIR};
use crate::api::schema::{ErrorBody, FeedCardInfo, FeedDiscussParams, FeedMessage};

/// herdr's folder for messages, in a source's [`STATE_DIR`].
const STORE: &str = "messages";
const VERSION: u32 = 1;
/// The longest message, in characters.
const TEXT_MAX_CHARS: usize = 4000;
/// The most messages kept for one card: its newest.
const MAX_PER_CARD: usize = 200;
/// The longest source name or card id taken, in bytes: more than any file name holds.
const NAME_MAX_BYTES: usize = 1024;
/// The largest record read back: the text and names fit well within it.
const RECORD_MAX_BYTES: u64 = 64 * 1024;
/// How long a message is kept after it was sent: 90 days.
const KEEP_SECS: i64 = 90 * 24 * 60 * 60;
/// The longest a request waits for a store another holds: then it is said to be busy.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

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

impl Record {
    /// Where the record sits among its card's messages: by when it was sent, then by token.
    fn order(&self) -> (i64, &str) {
        (self.sent, &self.message)
    }
}

/// A name `feed.list` can list a source by: a visible folder name.
fn is_source(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= NAME_MAX_BYTES
        && !name.starts_with('.')
        && !name.contains(['/', '\0'])
}

/// An id `feed.list` can list a card by: a visible file name less `.json`, not a card's reply
/// (`<id>.reply.json`).
fn is_card_id(id: &str) -> bool {
    is_source(id) && !format!("{id}.json").ends_with(REPLY_SUFFIX)
}

/// What names card `id` in the store: 32 lowercase hex digits of its SHA-256, so a record's
/// name stays short whatever the id. The record says the id itself.
fn card_key(id: &str) -> String {
    Sha256::digest(id.as_bytes())[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn is_card_key(key: &str) -> bool {
    key.len() == 32
        && key
            .bytes()
            .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
}

fn record_name(token: &str, key: &str) -> String {
    format!("{token}@{key}.json")
}

fn write_failed(err: impl std::fmt::Display) -> ErrorBody {
    error("feed_write_failed", err.to_string())
}

/// What an entry of the store is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Part {
    /// `<token>@<card>.json`: the message.
    Record,
    /// `.<token>@<card>.json.<pid>.tmp`: what [`Dir::write`] leaves when it is cut short.
    Temp,
}

/// One entry of a message store, as herdr names it.
struct Entry {
    part: Part,
    token: String,
    key: String,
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
    let (token, key) = record.strip_suffix(".json")?.split_once('@')?;
    (is_token(token) && is_card_key(key)).then(|| Entry {
        part,
        token: token.to_owned(),
        key: key.to_owned(),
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
            .filter(|name| is_source(name))
            .collect();
        names.sort_unstable();
        names
    }

    /// Source `name`, opened once (it may be a link to its folder): none when no entry is
    /// named exactly that or it is no folder.
    fn source(&self, name: &str) -> std::io::Result<Option<Dir>> {
        if !is_source(name) || !self.names.contains(name) {
            return Ok(None);
        }
        match Dir::open(&self.dir.join(name), &[], false) {
            Ok(source) => Ok(Some(source)),
            Err(err) if not_there(&err) => Ok(None),
            Err(err) => Err(err),
        }
    }
}

/// The message store of `source`, made first when `create`.
fn store_in(source: &Dir, create: bool) -> std::io::Result<Dir> {
    source.sub(STATE_DIR, create)?.sub(STORE, create)
}

/// Folder `name` in `dir`, herdr's and not a link: none when it isn't there or is a file,
/// which holds no records. Any other error (a link, say) is said.
fn folder(dir: &Dir, name: &str) -> std::io::Result<Option<Dir>> {
    match dir.sub(name, false) {
        Ok(sub) => Ok(Some(sub)),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(err) if dir.kind(name)? == Some(Kind::File) => {
            drop(err);
            Ok(None)
        }
        Err(err) => Err(err),
    }
}

/// A source's message store; none when it has none. One that is there but can't be opened
/// as herdr's (a link, unreadable) is an error.
fn open_store(source: &Dir) -> std::io::Result<Option<Dir>> {
    match folder(source, STATE_DIR)? {
        Some(state) => folder(&state, STORE),
        None => Ok(None),
    }
}

/// Locks `store` (`how`), waiting at most [`LOCK_WAIT`] for another to let it go.
fn lock_within(store: &Dir, how: Lock) -> std::io::Result<()> {
    let deadline = std::time::Instant::now() + LOCK_WAIT;
    while !store.lock(how)? {
        if std::time::Instant::now() >= deadline {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                "the message store is busy",
            ));
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    Ok(())
}

/// A message store opened to change, locked against every other reader and writer: the only
/// way anything is removed from a store, and, once made private, written to it.
struct Changing {
    store: Dir,
    private: bool,
}

impl Changing {
    /// `store` for `feed.discuss`: made private first ([`Dir::keep_private`]; one made by
    /// hand, by an older herdr or before it could be made private is made so now, before
    /// anything is written in it), then locked alone.
    fn to_write(store: Dir) -> std::io::Result<Self> {
        store.keep_private()?;
        lock_within(&store, Lock::TryWrite)?;
        Ok(Self {
            store,
            private: true,
        })
    }

    /// `store` for the tick, which only removes: locked alone, or none while another holds
    /// it.
    fn to_tidy(store: Dir) -> std::io::Result<Option<Self>> {
        Ok(store.lock(Lock::TryWrite)?.then_some(Self {
            store,
            private: false,
        }))
    }

    /// Writes `name` ([`Dir::write`]), only into a store made private.
    fn write(&self, name: &str, bytes: &[u8]) -> std::io::Result<()> {
        if !self.private {
            return Err(std::io::Error::other(
                "the message store was not made private",
            ));
        }
        self.store.write(name, bytes)
    }
}

impl std::ops::Deref for Changing {
    type Target = Dir;

    fn deref(&self) -> &Dir {
        &self.store
    }
}

fn entries(store: &Dir) -> std::io::Result<Vec<Entry>> {
    Ok(store
        .entries()?
        .into_iter()
        .filter_map(|(name, kind)| entry(&name, kind))
        .collect())
}

/// The record of message `token` about the card `key` names in `store`: none when there is
/// none or it is not one herdr wrote there for `source_name` (another source's, another
/// version, another card's, a token that disagrees, not a regular file, too large). An error
/// reading it is said.
fn read(store: &Dir, source_name: &str, key: &str, token: &str) -> std::io::Result<Option<Record>> {
    let bytes = match store.read(&record_name(token, key), RECORD_MAX_BYTES) {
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
                && record.message == token
                && is_card_id(&record.id)
                && card_key(&record.id) == key
        }))
}

/// Every message in `store` of `source_name` about the cards whose keys `wanted` takes and
/// not [`expired`] at `now`, each record read and checked ([`read`]), in no order.
fn records(
    store: &Dir,
    source_name: &str,
    wanted: &dyn Fn(&str) -> bool,
    now: OffsetDateTime,
) -> std::io::Result<Vec<Record>> {
    let mut found = Vec::new();
    for entry in entries(store)? {
        // One sent too long ago, as its name says, is not read: no longer a message, it
        // can't keep the others from being read.
        if entry.part == Part::Record && wanted(&entry.key) && !expired(&entry.token, now) {
            if let Some(record) = read(store, source_name, &entry.key, &entry.token)? {
                found.push(record);
            }
        }
    }
    Ok(found)
}

/// Whether message `token` was sent [`KEEP_SECS`] before `now` or longer.
fn expired(token: &str, now: OffsetDateTime) -> bool {
    token_time(token).is_some_and(|at| now.unix_timestamp().saturating_sub(at) >= KEEP_SECS)
}

/// Each card's messages among `records` at `now`: of those not [`expired`], its newest
/// [`MAX_PER_CARD`], oldest first; then the others, which are no longer its messages.
fn current(records: Vec<Record>, now: OffsetDateTime) -> (Vec<Record>, Vec<Record>) {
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
        let past = card.len().saturating_sub(MAX_PER_CARD);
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
    }
}

/// What [`gather`] found: the messages, oldest first, and the sources whose messages can't
/// be read, with why.
struct Gathered {
    messages: Vec<FeedMessage>,
    errors: Vec<String>,
}

/// The messages at `now` kept under `dir` in `sources` about the cards `wanted` takes (by
/// source and id), oldest first across them all; `keys` takes the keys of those cards. Each
/// store is read whole under a shared lock. A store or record that can't be read is said in
/// `errors`.
fn gather(
    dir: &Path,
    sources: &[&str],
    keys: &dyn Fn(&str, &str) -> bool,
    wanted: &dyn Fn(&str, &str) -> bool,
    now: OffsetDateTime,
) -> Gathered {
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
            Some(store) => {
                lock_within(&store, Lock::TryRead)?;
                records(&store, source_name, &|key| keys(source_name, key), now)
            }
        });
        match read {
            Ok(records) => {
                let (kept, _) = current(
                    records
                        .into_iter()
                        .filter(|record| wanted(source_name, &record.id))
                        .collect(),
                    now,
                );
                found.extend(kept);
            }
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

/// The messages at `now` about the cards `feed.list` lists (an entry's card is its `id` up
/// to any `/`), oldest first, and why any source's can't be listed. Always some: this host
/// keeps messages.
pub(in crate::api::feed) fn listed(
    dir: &Path,
    cards: &[FeedCardInfo],
    now: OffsetDateTime,
) -> (Option<Vec<FeedMessage>>, Option<String>) {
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
    let keys: HashSet<(&str, String)> = listed
        .iter()
        .map(|(source, id)| (*source, card_key(id)))
        .collect();
    let mut sources: Vec<&str> = listed.iter().map(|(source, _)| *source).collect();
    sources.sort_unstable();
    sources.dedup();
    let gathered = gather(
        dir,
        &sources,
        &|source, key| keys.contains(&(source, key.to_owned())),
        &|source, id| listed.contains(&(source, id)),
        now,
    );
    let error = (!gathered.errors.is_empty()).then(|| unreadable(&gathered.errors));
    (Some(gathered.messages), error)
}

/// `feed.messages`: the messages at `now` about card `id` of `source`, oldest first. A store
/// that can't be read is an error, never an empty list.
pub(in crate::api::feed) fn about(
    dir: &Path,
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
    let key = card_key(id);
    let gathered = gather(dir, &[source], &|_, of| of == key, &|_, of| of == id, now);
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
        Some((first, rest)) => match folder(dir, first)? {
            Some(sub) => entries_under(&sub, rest),
            None => Ok(Vec::new()),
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
    use receipts::{CARDS, QUESTIONS, STORE as RECEIPTS};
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

/// Removes `records` from `store`, saying in the log any that can't be.
fn remove(store: &Changing, source_name: &str, records: &[Record]) {
    for record in records {
        let name = record_name(&record.message, &card_key(&record.id));
        if let Err(err) = store.remove_file(&name) {
            tracing::warn!(source = %source_name, name = %name, error = %err, "feed: a message couldn't be removed");
        }
    }
}

/// `feed.discuss`: keeps what the owner said about a card, sent `now`. The card is not
/// touched and nothing runs. Once it is written, the card's messages past its newest
/// [`MAX_PER_CARD`] go.
pub(in crate::api::feed) fn discuss(
    dir: &Path,
    params: &FeedDiscussParams,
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
    let store = store_in(&source, true)
        .and_then(Changing::to_write)
        .map_err(write_failed)?;
    let key = card_key(&params.id);
    let mut all = records(&store, &params.source, &|of| of == key, now)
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
    };
    all.push(record.clone());
    let (_, over) = current(all, now);
    if over.iter().any(|old| old.message == token) {
        return Err(error(
            "feed_write_failed",
            format!(
                "card {shown} has {MAX_PER_CARD} messages sent after this one: is the clock behind?"
            ),
        ));
    }
    let bytes = serde_json::to_vec(&record).map_err(write_failed)?;
    store
        .write(&record_name(&token, &key), &bytes)
        .map_err(write_failed)?;
    // The newest are kept: the others go only once the new message is there.
    remove(&store, &params.source, &over);
    Ok(info(record))
}

/// The Feed host's work on messages, on every server's tick, each store taken to change
/// ([`Changing`]; one another holds waits for the next tick): what a write cut short left is
/// removed, and so is each message no longer its card's ([`current`]). Only a record that
/// reads as herdr's for that source and card is removed.
pub(in crate::api::feed) fn tick(dir: &Path, now: OffsetDateTime) {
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
        let store = store.and_then(|store| match store.flatten() {
            Some(store) => Changing::to_tidy(store),
            None => Ok(None),
        });
        let store = match store {
            Ok(Some(store)) => store,
            Ok(None) => continue,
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
fn tidy(store: &Changing, source_name: &str, now: OffsetDateTime) -> std::io::Result<()> {
    let mut cards: HashMap<String, Vec<Entry>> = HashMap::new();
    for entry in entries(store)? {
        match entry.part {
            // Every write is made under the lock held here: a temp file now is one whose
            // write was cut short.
            Part::Temp => {
                if let Err(err) = store.remove_file(&entry.name) {
                    tracing::debug!(source = %source_name, name = %entry.name, error = %err, "feed: a cut-short write can't be removed");
                }
            }
            Part::Record => cards.entry(entry.key.clone()).or_default().push(entry),
        }
    }
    for (_, card) in cards {
        // Read only when something of the card may go.
        if card.len() <= MAX_PER_CARD && !card.iter().any(|entry| expired(&entry.token, now)) {
            continue;
        }
        let mut found = Vec::new();
        for entry in &card {
            match read(store, source_name, &entry.key, &entry.token) {
                Ok(Some(record)) => found.push(record),
                Ok(None) => {}
                Err(err) => {
                    tracing::debug!(source = %source_name, name = %entry.name, error = %err, "feed: a message can't be read");
                }
            }
        }
        remove(store, source_name, &current(found, now).1);
    }
    Ok(())
}

#[cfg(test)]
mod tests;
