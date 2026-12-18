//! Each card's timeline: the steps that happened to it, one JSON line each, in the order
//! herdr heard of them, in `<source>/.herdr/timeline/<hash of the id>.jsonl`.
//!
//! A timeline only records history. herdr appends a step once it has answered a card
//! (`answered`), taken an asker's receipt (`receipt`) or pushed a new question (`asked`), and
//! a publisher appends its own with `feed.trace`. Nothing herdr decides reads it: listing,
//! answering, receipts, retention, pushes and read marks work from the cards and answers as
//! they did before timelines. `feed.thread`, and the `thread` summary `feed.list` gives each
//! card, read it to show what happened, beside what the cards and answers still on disk say.
//! A step a crash or a full disk loses is missing from that history; it never changes what
//! herdr does.
//!
//! A timeline is only ever appended to, one whole line per write under the file's lock, and
//! is removed whole once nothing else of its card is kept and nothing was recorded on it for
//! [`super::ANSWERED_KEEP`]. It is read only from a regular file, without waiting and within
//! a bound every writer keeps below.

use std::collections::BTreeMap;
use std::io::{Read as _, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::{Instant, SystemTime};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::{error, names, private_dir, stamp, ANSWERED_KEEP, STATE_DIR};
use crate::api::schema::{ErrorBody, FeedTraceEvent};

/// The timelines' folder inside herdr's own folder of a source.
const DIR: &str = "timeline";
const VERSION: u32 = 1;
/// A publisher's step is refused once the timeline holds this much.
const PUBLISHER_MAX: u64 = 1024 * 1024;
/// herdr's own steps stop here (it says so in its log): past what publishers may fill.
const OWN_MAX: u64 = 2 * 1024 * 1024;
/// The longest line written: a step's fields within their limits, escaped.
const LINE_MAX: u64 = 128 * 1024;
/// What a reader reads of a timeline: all any writer writes.
const READ_MAX: u64 = OWN_MAX + LINE_MAX;
/// What `feed.list` reads from the end of a timeline for its last step.
const TAIL_MAX: u64 = 2 * LINE_MAX;
pub(super) const TEXT_MAX: usize = 8 * 1024;
const BY_MAX: usize = 256;
const KEY_MAX: usize = 128;
const META_MAX_KEYS: usize = 16;
const META_KEY_MAX: usize = 32;
const META_VALUE_MAX: usize = 512;
const KIND_MAX: usize = 32;
const NAME_MAX: usize = 128;
/// How far ahead of now a step's `at` may be.
const FUTURE_SLACK_SECS: i64 = 5 * 60;
/// Kinds only herdr records.
pub(super) const OWN_KINDS: [&str; 3] = ["asked", "answered", "receipt"];
/// Keys only herdr gives its steps.
const OWN_KEY: &str = "herdr:";
/// How long a writer waits for a timeline's lock before it leaves its step out: a holder
/// that hangs (a stopped `herdr feed trace --local`) never holds up an answer or a push.
const LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(2);
/// How often a server looks for timelines to remove.
const PRUNE_EVERY: std::time::Duration = std::time::Duration::from_secs(60 * 60);

/// One line of a timeline.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(super) struct Line {
    pub(super) v: u32,
    /// The card's id exactly: another id that hashed the same, or another spelling of it
    /// on a file system that takes names in any case, is never taken for it.
    pub(super) id: String,
    pub(super) at: String,
    pub(super) recorded_at: String,
    pub(super) kind: String,
    pub(super) by: String,
    pub(super) text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) answer: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub(super) meta: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) key: Option<String>,
}

impl Line {
    /// The step as clients read it, `seq` its place among the card's recorded steps.
    pub(super) fn event(&self, seq: Option<u64>) -> FeedTraceEvent {
        FeedTraceEvent {
            seq,
            at: self.at.clone(),
            recorded_at: Some(self.recorded_at.clone()),
            kind: self.kind.clone(),
            by: self.by.clone(),
            text: self.text.clone(),
            round: None,
            generation: self.generation.clone(),
            answer: self.answer.clone(),
            meta: self.meta.clone(),
            key: self.key.clone(),
            derived: false,
        }
    }
}

/// A step to record, as its writer gives it.
pub(super) struct Step<'a> {
    pub(super) id: &'a str,
    pub(super) at: OffsetDateTime,
    pub(super) kind: &'a str,
    pub(super) by: &'a str,
    pub(super) text: &'a str,
    pub(super) generation: Option<&'a str>,
    pub(super) answer: Option<&'a str>,
    pub(super) meta: BTreeMap<String, String>,
    pub(super) key: Option<String>,
}

/// What a timeline says of one card.
#[derive(Debug, Default)]
pub(super) struct Recorded {
    /// The card's steps, in the order they were recorded.
    pub(super) lines: Vec<Line>,
    /// Lines this herdr can't read: another format, or damaged.
    pub(super) unreadable: u32,
    /// The timeline is longer than herdr reads.
    pub(super) truncated: bool,
    /// Why it could not be read at all.
    pub(super) failed: Option<String>,
}

/// What appending a step did.
pub(super) enum Appended {
    New(Line),
    /// A step with the same key was there: that one.
    Duplicate(Line),
    /// The timeline holds as much as the writer may add.
    Full,
}

fn folder(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(DIR)
}

/// Whether the timelines' folder of `source` is there and herdr's own: it and herdr's
/// folder each a real folder, not a link to somewhere else (another source's timelines).
/// An error when one is there and is not.
fn own_folder(source: &Path) -> std::io::Result<bool> {
    for path in [source.join(STATE_DIR), folder(source)] {
        match std::fs::symlink_metadata(&path) {
            Ok(meta) if meta.is_dir() => {}
            Ok(_) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::InvalidData,
                    "herdr's timelines' folder is not a folder of its own",
                ))
            }
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        }
    }
    Ok(true)
}

/// Whether `name` is one herdr gives a timeline ([`file_name`]).
fn is_timeline_name(name: &str) -> bool {
    name.strip_suffix(".jsonl").is_some_and(|hex| {
        hex.len() == 32
            && hex
                .bytes()
                .all(|byte| matches!(byte, b'0'..=b'9' | b'a'..=b'f'))
    })
}

/// The timeline's file name: a hash of the exact id, so ids that differ only in case get
/// different files on any file system, and every id fits a file name.
fn file_name(id: &str) -> String {
    let digest = Sha256::digest(id.as_bytes());
    let hex: String = digest[..16]
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect();
    format!("{hex}.jsonl")
}

pub(super) fn path(source: &Path, id: &str) -> PathBuf {
    folder(source).join(file_name(id))
}

fn not_regular() -> std::io::Error {
    std::io::Error::new(std::io::ErrorKind::InvalidData, "not a regular file")
}

/// Opens a timeline without waiting on it (a pipe put in its place opens and is refused),
/// and only when it is a regular file.
fn open(path: &Path, write: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    if write {
        options.append(true).create(true);
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options
            .mode(0o600)
            .custom_flags(libc::O_NONBLOCK | libc::O_NOFOLLOW);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(not_regular());
    }
    Ok(file)
}

/// Whether the file open as `meta` was removed since it was opened (by retention).
fn removed(meta: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        meta.nlink() == 0
    }
    #[cfg(not(unix))]
    {
        let _ = meta;
        false
    }
}

/// Whether `a` and `b` describe one file.
fn same_file(a: &std::fs::Metadata, b: &std::fs::Metadata) -> bool {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        a.dev() == b.dev() && a.ino() == b.ino()
    }
    #[cfg(not(unix))]
    {
        a.len() == b.len() && a.modified().ok() == b.modified().ok()
    }
}

/// At most `max` bytes of `file` from `from`, and whether there was more.
fn read_from(file: &mut std::fs::File, from: u64, max: u64) -> std::io::Result<(Vec<u8>, bool)> {
    file.seek(SeekFrom::Start(from))?;
    let mut bytes = Vec::new();
    std::io::Read::by_ref(file)
        .take(max + 1)
        .read_to_end(&mut bytes)?;
    let more = bytes.len() as u64 > max;
    bytes.truncate(max as usize);
    Ok((bytes, more))
}

/// The lines of `bytes`: each ended one, and what follows the last line end when it is a
/// whole step (one whose writer died before its line end: the next writer ends it). Anything
/// else there is being written, was cut short, or is where a read stopped: not yet a line.
fn lines_of(bytes: &[u8]) -> Vec<&[u8]> {
    let mut pieces: Vec<&[u8]> = bytes.split(|byte| *byte == b'\n').collect();
    if let Some(rest) = pieces.pop() {
        if serde_json::from_slice::<Line>(rest).is_ok_and(|line| line.v == VERSION) {
            pieces.push(rest);
        }
    }
    pieces
}

/// The lines of `bytes` for `id` ([`lines_of`]), and how many this herdr can't read.
fn parse(bytes: &[u8], id: &str) -> (Vec<Line>, u32) {
    let mut lines = Vec::new();
    let mut unreadable = 0;
    for piece in lines_of(bytes) {
        if piece.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<Line>(piece) {
            Ok(line) if line.v == VERSION => {
                if line.id == id {
                    lines.push(line);
                }
            }
            _ => unreadable += 1,
        }
    }
    (lines, unreadable)
}

/// What the timeline of `id` in `source` says, as far as herdr reads.
pub(super) fn read(source: &Path, id: &str) -> Recorded {
    match own_folder(source) {
        Ok(true) => {}
        Ok(false) => return Recorded::default(),
        Err(err) => {
            return Recorded {
                failed: Some(err.to_string()),
                ..Recorded::default()
            }
        }
    }
    let mut file = match open(&path(source, id), false) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Recorded::default(),
        Err(err) => {
            return Recorded {
                failed: Some(err.to_string()),
                ..Recorded::default()
            }
        }
    };
    match read_from(&mut file, 0, READ_MAX) {
        Ok((bytes, more)) => {
            let (lines, unreadable) = parse(&bytes, id);
            Recorded {
                lines,
                unreadable,
                truncated: more,
                failed: None,
            }
        }
        Err(err) => Recorded {
            failed: Some(err.to_string()),
            ..Recorded::default()
        },
    }
}

/// The step the timeline of `id` recorded last, read from its end: for `feed.list`, which
/// reads one for each card. None when there is none, or it can't be read.
pub(super) fn last(source: &Path, id: &str) -> Option<Line> {
    if !own_folder(source).ok()? {
        return None;
    }
    let mut file = open(&path(source, id), false).ok()?;
    let len = file.metadata().ok()?.len();
    let from = len.saturating_sub(TAIL_MAX);
    let (bytes, _) = read_from(&mut file, from, TAIL_MAX).ok()?;
    let mut pieces = lines_of(&bytes);
    // From the middle of the file, what comes before the first line end is part of a line.
    if from > 0 && !pieces.is_empty() {
        pieces.remove(0);
    }
    pieces.into_iter().rev().find_map(|piece| {
        serde_json::from_slice::<Line>(piece)
            .ok()
            .filter(|line| line.v == VERSION && line.id == id)
    })
}

/// Takes the lock of `file`, waiting at most [`LOCK_WAIT`].
fn lock(file: &std::fs::File) -> std::io::Result<()> {
    let started = Instant::now();
    loop {
        match file.try_lock() {
            Ok(()) => return Ok(()),
            Err(std::fs::TryLockError::WouldBlock) if started.elapsed() < LOCK_WAIT => {
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            Err(std::fs::TryLockError::WouldBlock) => {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::WouldBlock,
                    "the card's timeline is held by another writer",
                ))
            }
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
    }
}

/// The names of the timelines of `source` that are there, to look only at those.
pub(super) fn present(source: &Path) -> std::collections::HashSet<String> {
    if !own_folder(source).unwrap_or(false) {
        return std::collections::HashSet::new();
    }
    names(&folder(source)).into_iter().collect()
}

/// Whether `present` (from [`present`]) holds the timeline of `id`.
pub(super) fn has(present: &std::collections::HashSet<String>, id: &str) -> bool {
    present.contains(&file_name(id))
}

/// Appends `step` to its card's timeline in `source`, unless it holds `max` bytes or more
/// with it, or a step with its key is there. Under the file's lock, so two writers never
/// interleave and a key is looked for and written at once; one whole line, ended, after
/// ending a line a writer that died left cut short.
fn append(
    source: &Path,
    step: &Step<'_>,
    now: OffsetDateTime,
    max: u64,
) -> std::io::Result<Appended> {
    let line = Line {
        v: VERSION,
        id: step.id.to_owned(),
        at: precise(step.at),
        recorded_at: precise(now),
        kind: step.kind.to_owned(),
        by: step.by.to_owned(),
        text: step.text.to_owned(),
        generation: step.generation.map(str::to_owned),
        answer: step.answer.map(str::to_owned),
        meta: step.meta.clone(),
        key: step.key.clone(),
    };
    let mut bytes = serde_json::to_vec(&line)?;
    bytes.push(b'\n');
    if bytes.len() as u64 > LINE_MAX {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "the step is longer than a timeline line may be",
        ));
    }
    private_dir(&source.join(STATE_DIR))?;
    private_dir(&folder(source))?;
    own_folder(source)?;
    let path = path(source, step.id);
    // Retention may remove the file between opening and locking it: then it is opened anew.
    for _ in 0..3 {
        let mut file = open(&path, true)?;
        lock(&file)?;
        let meta = file.metadata()?;
        if removed(&meta) {
            continue;
        }
        if let Some(key) = &line.key {
            let (read, _) = read_from(&mut file, 0, READ_MAX)?;
            let (lines, _) = parse(&read, step.id);
            if let Some(found) = lines
                .into_iter()
                .find(|found| found.key.as_ref() == Some(key))
            {
                return Ok(Appended::Duplicate(found));
            }
        }
        // A line a writer that died left without its end is ended first.
        let mut out = Vec::with_capacity(bytes.len() + 1);
        if meta.len() > 0 {
            let (end, _) = read_from(&mut file, meta.len() - 1, 1)?;
            if end != b"\n" {
                out.push(b'\n');
            }
        }
        out.extend_from_slice(&bytes);
        if meta.len() + out.len() as u64 > max {
            return Ok(Appended::Full);
        }
        file.write_all(&out)?;
        return Ok(Appended::New(line));
    }
    Err(std::io::Error::other(
        "the timeline was removed each time it was opened",
    ))
}

/// Records one of herdr's own steps, after what it tells of happened. A step that can't be
/// recorded is said in herdr's log and left out of the history: nothing else depends on it.
pub(super) fn record(source: &Path, step: &Step<'_>, now: OffsetDateTime) {
    match append(source, step, now, OWN_MAX) {
        Ok(Appended::New(_) | Appended::Duplicate(_)) => {}
        Ok(Appended::Full) => {
            tracing::warn!(
                id = step.id,
                kind = step.kind,
                "feed: the card's timeline is full; step not recorded"
            );
        }
        Err(err) => {
            tracing::warn!(id = step.id, kind = step.kind, error = %err, "feed: couldn't record a step on the card's timeline");
        }
    }
}

/// Up to [`TEXT_MAX`] bytes of `text`, cut at a character.
pub(super) fn clipped(text: &str) -> &str {
    if text.len() <= TEXT_MAX {
        return text;
    }
    let mut end = TEXT_MAX;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// A publisher's step (`feed.trace`), checked, recorded on the timeline of `id` in `source`.
/// Returns the step and whether one with its key was there already.
#[allow(clippy::too_many_arguments)] // ponytail: the wire fields one by one, checked once here.
pub(super) fn trace(
    source: &Path,
    id: &str,
    kind: &str,
    text: &str,
    by: &str,
    at: Option<&str>,
    generation: Option<&str>,
    answer: Option<&str>,
    meta: &BTreeMap<String, String>,
    key: Option<&str>,
    now: OffsetDateTime,
) -> Result<(Line, bool), ErrorBody> {
    let invalid = |message: String| error("invalid_params", message);
    if !valid_kind(kind) {
        return Err(invalid(format!(
            "kind must be a lowercase word of at most {KIND_MAX} bytes (letters, digits, - and _)"
        )));
    }
    if OWN_KINDS.contains(&kind) {
        return Err(invalid(format!(
            "{kind} steps are herdr's own: it records them as they happen"
        )));
    }
    let (text, by) = (text.trim(), by.trim());
    if text.is_empty() || text.len() > TEXT_MAX || by.is_empty() || by.len() > BY_MAX {
        return Err(invalid(
            "nonempty text (up to 8 KiB) and by (up to 256 bytes) are required".to_owned(),
        ));
    }
    let at = match at {
        None => now,
        Some(raw) => {
            let at = OffsetDateTime::parse(raw, &Rfc3339)
                .map_err(|parse| invalid(format!("at: {parse}")))?;
            if at.unix_timestamp() > now.unix_timestamp() + FUTURE_SLACK_SECS {
                return Err(invalid("at is in the future".to_owned()));
            }
            if at.unix_timestamp() < 0 {
                return Err(invalid("at is before 1970".to_owned()));
            }
            at
        }
    };
    for (name, value) in [("generation", generation), ("answer", answer)] {
        if value.is_some_and(|value| {
            value.is_empty() || value.len() > NAME_MAX || value.chars().any(char::is_control)
        }) {
            return Err(invalid(format!(
                "{name} must be one line of 1 to {NAME_MAX} bytes"
            )));
        }
    }
    if meta.len() > META_MAX_KEYS
        || meta.iter().any(|(key, value)| {
            key.is_empty()
                || key.len() > META_KEY_MAX
                || !key
                    .bytes()
                    .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
                || value.trim().is_empty()
                || value.len() > META_VALUE_MAX
        })
    {
        return Err(invalid(format!(
            "meta takes at most {META_MAX_KEYS} entries: lowercase keys (a-z, _) of at most \
             {META_KEY_MAX} bytes, nonempty values of at most {META_VALUE_MAX} bytes"
        )));
    }
    if let Some(key) = key {
        if key.is_empty()
            || key.len() > KEY_MAX
            || key.chars().any(char::is_control)
            || key.starts_with(OWN_KEY)
        {
            return Err(invalid(format!(
                "key must be one line of at most {KEY_MAX} bytes, not starting with {OWN_KEY}"
            )));
        }
    }
    let step = Step {
        id,
        at,
        kind,
        by,
        text,
        generation,
        answer,
        meta: meta
            .iter()
            .map(|(key, value)| (key.clone(), value.trim().to_owned()))
            .collect(),
        key: key.map(str::to_owned),
    };
    match append(source, &step, now, PUBLISHER_MAX) {
        Ok(Appended::New(line)) => Ok((line, false)),
        Ok(Appended::Duplicate(line)) => Ok((line, true)),
        Ok(Appended::Full) => Err(error(
            "feed_trace_full",
            "the card's timeline holds all the steps it takes from publishers (1 MiB)",
        )),
        Err(err) => Err(error("feed_trace_failed", err.to_string())),
    }
}

fn valid_kind(kind: &str) -> bool {
    let mut bytes = kind.bytes();
    kind.len() <= KIND_MAX
        && bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
}

/// `at` in RFC 3339, to the nanosecond.
fn precise(at: OffsetDateTime) -> String {
    at.to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .unwrap_or_else(|_| stamp(at))
}

/// Removes, now and then, the timelines nothing else of their card is kept beside
/// ([`prune`]).
pub(crate) fn prune_now_and_then(feeds: &Path) {
    static LAST: std::sync::Mutex<Option<Instant>> = std::sync::Mutex::new(None);
    {
        let mut last = LAST.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if last.is_some_and(|at| at.elapsed() < PRUNE_EVERY) {
            return;
        }
        *last = Some(Instant::now());
    }
    prune(feeds, SystemTime::now());
}

/// Removes each timeline nothing was recorded on for [`ANSWERED_KEEP`] whose card has
/// nothing else kept: no file in the source's folder, its questions' folder, herdr's kept
/// answers or its answer store names the card. A source whose folders can't all be listed,
/// and a timeline whose card can't be told from its first line, are left as they are.
pub(crate) fn prune(feeds: &Path, now: SystemTime) {
    for source_name in names(feeds) {
        let source = feeds.join(&source_name);
        let timelines = folder(&source);
        if !own_folder(&source).unwrap_or(false) {
            continue;
        }
        let Ok(kept) = kept_ids(&source) else {
            continue;
        };
        let Ok(entries) = std::fs::read_dir(&timelines) else {
            continue;
        };
        for entry in entries.flatten() {
            let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
                continue;
            };
            if !is_timeline_name(&name) {
                continue;
            }
            let path = timelines.join(&name);
            let quiet = |meta: &std::fs::Metadata| {
                meta.modified()
                    .is_ok_and(|at| now.duration_since(at).unwrap_or_default() > ANSWERED_KEEP)
            };
            if !std::fs::symlink_metadata(&path).is_ok_and(|meta| meta.is_file() && quiet(&meta)) {
                continue;
            }
            let Ok(mut file) = open(&path, false) else {
                continue;
            };
            let Ok((bytes, _)) = read_from(&mut file, 0, 2 * LINE_MAX) else {
                continue;
            };
            // Empty: its first step was never written (a crash, a full disk).
            if !bytes.is_empty() {
                let Some(id) = first_id(&bytes) else {
                    continue;
                };
                if file_name(&id) != name || kept.contains(&id) {
                    continue;
                }
            }
            remove_quiet(&file, &path, |meta| {
                quiet(meta) && (!bytes.is_empty() || meta.len() == 0)
            });
        }
    }
}

/// Removes the timeline open as `file` from `path`: under its lock, while it is still quiet
/// (a writer that took the lock first has written) and still the file at `path` (another
/// server's retention may have removed it, and a writer made a new one there, which is not
/// this one to remove).
pub(super) fn remove_quiet(
    file: &std::fs::File,
    path: &Path,
    quiet: impl Fn(&std::fs::Metadata) -> bool,
) {
    // Taken now or never: a writer holding it is writing.
    if file.try_lock().is_err()
        || !file.metadata().is_ok_and(|meta| {
            quiet(&meta)
                && !removed(&meta)
                && std::fs::symlink_metadata(path).is_ok_and(|there| same_file(&meta, &there))
        })
    {
        return;
    }
    if let Err(err) = std::fs::remove_file(path) {
        tracing::warn!(error = %err, "feed: couldn't remove a card's old timeline");
    }
}

/// The id the first whole line herdr can read in `bytes` (a timeline's start) names: one a
/// writer that died left cut short is passed over.
fn first_id(bytes: &[u8]) -> Option<String> {
    lines_of(bytes).into_iter().find_map(|piece| {
        serde_json::from_slice::<Line>(piece)
            .ok()
            .filter(|line| line.v == VERSION)
            .map(|line| line.id)
    })
}

/// The ids of the cards anything is kept of in `source`, each read from the names of the
/// folder it is kept in: its card or a reply in the source's folder (`<id>.json`,
/// `<id>.reply.json`), a question waiting in herdr's questions' folder (`<id>.json`), and
/// the answers herdr keeps (`<answer>@<id>.json`, `<answer>@<id>.reply.json`) and stores
/// (`<answer>@<id>` and a suffix, and the answered card, `cards/<answer>@<id>`). An error
/// when one of the folders can't be listed.
pub(super) fn kept_ids(source: &Path) -> std::io::Result<std::collections::HashSet<String>> {
    let listed = |folder: &Path| -> std::io::Result<Vec<String>> {
        match std::fs::read_dir(folder) {
            Ok(entries) => entries
                .map(|entry| entry.map(|entry| entry.file_name().to_string_lossy().into_owned()))
                .collect(),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(Vec::new()),
            Err(err) => Err(err),
        }
    };
    let answered = |name: &str, suffixes: &[&str]| -> Option<String> {
        let (answer, rest) = name.split_once('@')?;
        super::answer_time(answer)?;
        suffixes
            .iter()
            .find_map(|suffix| rest.strip_suffix(suffix))
            .filter(|id| !id.is_empty())
            .map(str::to_owned)
    };
    let mut ids = std::collections::HashSet::new();
    for name in listed(source)? {
        if name.starts_with('.') {
            continue;
        }
        if let Some(id) = name
            .strip_suffix(super::REPLY_SUFFIX)
            .or_else(|| name.strip_suffix(".json"))
        {
            ids.insert(id.to_owned());
        }
    }
    for name in listed(&super::receipts::waiting_dir(source))? {
        if let Some(id) = name
            .strip_suffix(".json")
            .filter(|_| !name.starts_with('.'))
        {
            ids.insert(id.to_owned());
        }
    }
    for name in listed(&source.join(STATE_DIR))? {
        ids.extend(answered(&name, &[super::REPLY_SUFFIX, ".json"]));
    }
    let store = super::receipts::store(source);
    for name in listed(&store)? {
        ids.extend(answered(
            &name,
            &[".json", ".receipt", ".wake", ".overdue", ".lock"],
        ));
    }
    for name in listed(&store.join(super::receipts::CARDS))? {
        ids.extend(answered(&name, &[""]));
    }
    Ok(ids)
}

/// Whether anything of card `id` is kept in `source` ([`kept_ids`]), its timeline
/// included. An error when that can't be told.
pub(super) fn kept(source: &Path, id: &str) -> std::io::Result<bool> {
    if own_folder(source)? && path(source, id).exists() {
        return Ok(true);
    }
    Ok(kept_ids(source)?.contains(id))
}
