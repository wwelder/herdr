//! A card's timeline: the steps recorded on it after (or between) the owner's answers, one
//! JSON object a line in `<source>/.herdr/trace/<id>.jsonl`, under the question's own id so
//! every round asked under it shares one timeline. Append-only: herdr never rewrites or
//! truncates a line, and a line it can't read (another format, damaged) is counted and kept.
//! The file goes only with its thread (see [`super::thread::prune_traces`]).
//!
//! The timeline is the thread's order of record: lines go in under the trace lock, each
//! with the next `seq`, and are read in that order. Besides the steps callers send, herdr
//! records its own as they happen: `asked` when it first pushes a new round, `answered`
//! when it saves an answer and `receipt` when it records one, each keyed so it is recorded
//! once. What happened before herdr recorded such steps is derived when the thread is read
//! ([`super::thread`]), so cards answered before timelines existed have one too.
use super::*;
use crate::api::schema::FeedTraceEvent;
use serde::Serialize;
use std::collections::BTreeMap;

const DIR: &str = "trace";
const SUFFIX: &str = ".jsonl";
const LOCK: &str = ".lock";
/// The format of a line. One in another format is counted as unreadable and kept.
const VERSION: u32 = 1;
pub(super) const MAX_LINES: usize = 1000;
pub(super) const MAX_BYTES: u64 = 1024 * 1024;
const TEXT_MAX: usize = 8 * 1024;
const BY_MAX: usize = 256;
const KEY_MAX: usize = 128;
/// So `<id>.jsonl` fits a file name.
pub(super) const ID_MAX: usize = 200;
const META_MAX_KEYS: usize = 16;
const META_KEY_MAX: usize = 32;
const META_VALUE_MAX: usize = 512;
const KIND_MAX: usize = 32;
/// How far ahead of the clock a step's `at` may be.
const FUTURE_SLACK_SECS: i64 = 5 * 60;
/// The kinds only herdr records: what it saw asked, answered (and an answer withdrawn when
/// its handler refused it) and receipted, and (kept for what herdr writes on a thread
/// itself) asking again, follow-ups and deliveries.
pub(super) const RESERVED: [&str; 7] = [
    "asked",
    "answered",
    "withdrawn",
    "receipt",
    "reopened",
    "followup",
    "delivered",
];

/// What the keys herdr gives its own steps start with; a publisher's key may not, so no
/// publisher step stands in for one of herdr's.
pub(super) const OWN_KEY: &str = "herdr:";

#[derive(Serialize, Deserialize)]
struct Line {
    v: u32,
    seq: u64,
    at: String,
    recorded_at: String,
    kind: String,
    by: String,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    answer: Option<String>,
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    meta: BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    key: Option<String>,
}

impl Line {
    fn event(self) -> FeedTraceEvent {
        FeedTraceEvent {
            seq: Some(self.seq),
            at: self.at,
            recorded_at: Some(self.recorded_at),
            kind: self.kind,
            by: self.by,
            text: self.text,
            round: None,
            generation: self.generation,
            answer: self.answer,
            meta: self.meta,
            key: self.key,
            derived: false,
        }
    }
}

/// A step to record, checked.
pub(super) struct NewStep {
    pub(super) at: Option<OffsetDateTime>,
    pub(super) kind: String,
    pub(super) by: String,
    pub(super) text: String,
    pub(super) generation: Option<String>,
    pub(super) answer: Option<String>,
    pub(super) meta: BTreeMap<String, String>,
    pub(super) key: Option<String>,
}

/// What a thread's trace holds.
#[derive(Default)]
pub(super) struct Trace {
    pub(super) events: Vec<FeedTraceEvent>,
    pub(super) unreadable: u32,
}

pub(super) fn dir(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(DIR)
}

pub(super) fn path(source: &Path, id: &str) -> PathBuf {
    dir(source).join(format!("{id}{SUFFIX}"))
}

/// The ids of the threads with a trace in `source`.
pub(super) fn ids(source: &Path) -> Vec<String> {
    names(&dir(source))
        .into_iter()
        .filter_map(|file| file.strip_suffix(SUFFIX).map(str::to_owned))
        .filter(|id| is_name(id))
        .collect()
}

/// When a step was last recorded on the thread, in Unix seconds, by what its lines say
/// (herdr records an answer at the moment it was given); by the file's time when no line
/// can be read.
pub(super) fn newest(source: &Path, id: &str) -> Option<i64> {
    let file = path(source, id);
    let modified = std::fs::metadata(&file)
        .and_then(|meta| meta.modified())
        .ok()?;
    let written = modified
        .duration_since(SystemTime::UNIX_EPOCH)
        .ok()
        .map(|since| since.as_secs() as i64);
    let Ok(bytes) = std::fs::read(&file) else {
        return written;
    };
    let parsed = parse(&bytes);
    // A line this herdr can't read (or date) may be the newest: then the file's time counts.
    if parsed.events.len() < line_count(&bytes) {
        return written;
    }
    parsed
        .events
        .iter()
        .filter_map(|event| {
            let at = event.recorded_at.as_deref().unwrap_or(&event.at);
            OffsetDateTime::parse(at, &Rfc3339).ok()
        })
        .map(OffsetDateTime::unix_timestamp)
        .max()
        .or(written)
}

/// The thread's steps in the order they were recorded. A missing trace is an empty one.
pub(super) fn read(source: &Path, id: &str) -> Trace {
    let Ok(bytes) = std::fs::read(path(source, id)) else {
        return Trace::default();
    };
    parse(&bytes)
}

fn parse(bytes: &[u8]) -> Trace {
    let mut trace = Trace::default();
    for line in bytes.split(|byte| *byte == b'\n') {
        if line.iter().all(u8::is_ascii_whitespace) {
            continue;
        }
        match serde_json::from_slice::<serde_json::Value>(line) {
            Ok(value) if value["v"] == VERSION => match serde_json::from_value::<Line>(value) {
                Ok(line) => trace.events.push(line.event()),
                Err(_) => trace.unreadable += 1,
            },
            _ => trace.unreadable += 1,
        }
    }
    trace
}

fn line_count(bytes: &[u8]) -> usize {
    bytes
        .split(|byte| *byte == b'\n')
        .filter(|line| !line.iter().all(u8::is_ascii_whitespace))
        .count()
}

/// Records `step` on the thread `id` of `source` under the trace lock: the step back, and
/// whether it was there already (a step with its `key`), in which case nothing is written.
pub(super) fn append(
    source: &Path,
    id: &str,
    step: NewStep,
    now: OffsetDateTime,
) -> Result<(FeedTraceEvent, bool), ErrorBody> {
    if id.len() > ID_MAX || !is_name(id) {
        return Err(error(
            "invalid_params",
            format!("the card id must be a plain name of at most {ID_MAX} bytes"),
        ));
    }
    let failed = |err: std::io::Error| error("feed_write_failed", err.to_string());
    private_dir(&source.join(STATE_DIR)).map_err(failed)?;
    private_dir(&dir(source)).map_err(failed)?;
    let file = path(source, id);
    with_lock(&dir(source).join(LOCK), || {
        let existing = match std::fs::read(&file) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err),
        };
        if let Some(key) = &step.key {
            if let Some(found) = parse(&existing)
                .events
                .into_iter()
                .find(|event| event.key.as_deref() == Some(key))
            {
                return Ok(Ok((found, true)));
            }
        }
        let count = line_count(&existing);
        let full = || {
            Ok(Err(error(
                "feed_trace_full",
                format!("this card's timeline is full ({MAX_LINES} steps or 1 MiB)"),
            )))
        };
        if count >= MAX_LINES {
            return full();
        }
        let line = Line {
            v: VERSION,
            seq: count as u64 + 1,
            at: precise(step.at.unwrap_or(now)),
            recorded_at: precise(now),
            kind: step.kind,
            by: step.by,
            text: step.text,
            generation: step.generation,
            answer: step.answer,
            meta: step.meta,
            key: step.key,
        };
        let mut bytes = Vec::new();
        // A line a crash cut short stays on its own line, counted as unreadable.
        if existing.last().is_some_and(|last| *last != b'\n') {
            bytes.push(b'\n');
        }
        serde_json::to_writer(&mut bytes, &line)?;
        bytes.push(b'\n');
        if (existing.len() + bytes.len()) as u64 > MAX_BYTES {
            return full();
        }
        if !file.exists() {
            create_private(&file, b"")?;
        }
        let mut out = std::fs::OpenOptions::new().append(true).open(&file)?;
        out.write_all(&bytes)?;
        Ok(Ok((line.event(), false)))
    })
    .map_err(failed)?
}

/// `at` in RFC 3339 as given, to the nanosecond: steps within one second keep their order.
fn precise(at: OffsetDateTime) -> String {
    at.to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .unwrap_or_else(|_| stamp(at))
}

/// Removes the trace of `id`, under the trace lock, when `gone` still says the thread is
/// gone once the lock is held.
pub(super) fn remove_if(source: &Path, id: &str, gone: impl FnOnce() -> bool) {
    let _ = with_lock(&dir(source).join(LOCK), || {
        if gone() {
            let _ = std::fs::remove_file(path(source, id));
        }
        Ok(())
    });
}

/// A step's fields as a caller sent them, checked: a short lowercase `kind` that is not
/// herdr's own, nonempty `text` (up to 8 KiB) and `by` (up to 256 bytes), `at` no later
/// than a few minutes from now, at most 16 `meta` entries and a `key` of at most 128 bytes.
#[allow(clippy::too_many_arguments)] // ponytail: the wire fields one by one, checked once here.
pub(super) fn checked(
    kind: &str,
    text: &str,
    by: &str,
    at: Option<&str>,
    meta: &BTreeMap<String, String>,
    key: Option<&str>,
    now: OffsetDateTime,
) -> Result<NewStep, ErrorBody> {
    let invalid = |message: String| error("invalid_params", message);
    if !valid_kind(kind) {
        return Err(invalid(format!(
            "kind must be a lowercase word of at most {KIND_MAX} bytes (letters, digits, - and _)"
        )));
    }
    if RESERVED.contains(&kind) {
        return Err(invalid(format!(
            "{kind} steps are herdr's own: they come from the cards and answers it keeps"
        )));
    }
    let (text, by) = (text.trim(), by.trim());
    if text.is_empty() || text.len() > TEXT_MAX || by.is_empty() || by.len() > BY_MAX {
        return Err(invalid(
            "nonempty text (up to 8 KiB) and by (up to 256 bytes) are required".to_owned(),
        ));
    }
    let at = match at {
        None => None,
        Some(raw) => {
            let at = OffsetDateTime::parse(raw, &Rfc3339)
                .map_err(|parse| invalid(format!("at: {parse}")))?;
            if at.unix_timestamp() > now.unix_timestamp() + FUTURE_SLACK_SECS {
                return Err(invalid("at is in the future".to_owned()));
            }
            Some(at)
        }
    };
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
            || key.contains(['\n', '\r'])
            || key.starts_with(OWN_KEY)
        {
            return Err(invalid(format!(
                "key must be one line of at most {KEY_MAX} bytes, not starting with {OWN_KEY}"
            )));
        }
    }
    Ok(NewStep {
        at,
        kind: kind.to_owned(),
        by: by.to_owned(),
        text: text.to_owned(),
        generation: None,
        answer: None,
        meta: meta
            .iter()
            .map(|(key, value)| (key.clone(), value.trim().to_owned()))
            .collect(),
        key: key.map(str::to_owned),
    })
}

fn valid_kind(kind: &str) -> bool {
    let mut bytes = kind.bytes();
    kind.len() <= KIND_MAX
        && bytes.next().is_some_and(|first| first.is_ascii_lowercase())
        && bytes.all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || byte == b'-' || byte == b'_'
        })
}

/// The `asked` step herdr records when the round `generation` of `id` is first pushed.
pub(super) fn record_asked(
    source: &Path,
    id: &str,
    generation: &str,
    by: &str,
    title: &str,
    at: OffsetDateTime,
    now: OffsetDateTime,
) {
    let mut text: String = title.trim().chars().take(512).collect();
    if text.is_empty() {
        text = "asked".to_owned();
    }
    let step = NewStep {
        at: Some(at.min(now)),
        kind: "asked".to_owned(),
        by: by.chars().take(BY_MAX).collect(),
        text,
        generation: Some(generation.to_owned()),
        answer: None,
        meta: BTreeMap::new(),
        key: Some(format!("{OWN_KEY}asked:{generation}")),
    };
    record(source, id, step, now);
}

/// Records a step herdr took itself, keyed so a retry records it once; a timeline that is
/// full or can't be written only loses the step (the thread derives it instead).
fn hex_digest(parts: &[&[u8]]) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    for part in parts {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part);
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn record(source: &Path, id: &str, step: NewStep, now: OffsetDateTime) {
    if let Err(err) = append(source, id, step, now) {
        tracing::warn!(id = %id, kind = %err.code, error = %err.message, "feed: couldn't record a step");
    }
}

/// The `answered` step herdr records when it saves the owner's answer `answer` to `id`.
pub(super) fn record_answered(
    source: &Path,
    id: &str,
    generation: Option<&str>,
    answer: &str,
    text: &str,
    now: OffsetDateTime,
) {
    let step = NewStep {
        at: Some(now),
        kind: "answered".to_owned(),
        by: "owner".to_owned(),
        text: text.chars().take(TEXT_MAX).collect(),
        generation: generation.map(str::to_owned),
        answer: Some(answer.to_owned()),
        meta: BTreeMap::new(),
        key: Some(format!("{OWN_KEY}answered:{answer}")),
    };
    record(source, id, step, now);
}

/// The `withdrawn` step herdr records when the answer `answer` it recorded was taken back
/// (its handler refused it): the timeline then reads as if it had never been given.
pub(super) fn record_withdrawn(
    source: &Path,
    id: &str,
    generation: Option<&str>,
    answer: &str,
    why: &str,
    now: OffsetDateTime,
) {
    let step = NewStep {
        at: Some(now),
        kind: "withdrawn".to_owned(),
        by: "herdr".to_owned(),
        text: why.chars().take(TEXT_MAX).collect(),
        generation: generation.map(str::to_owned),
        answer: Some(answer.to_owned()),
        meta: BTreeMap::new(),
        key: Some(format!("{OWN_KEY}withdrawn:{answer}")),
    };
    record(source, id, step, now);
}

/// The `receipt` step herdr records when it records a receipt for `answer`.
#[allow(clippy::too_many_arguments)] // ponytail: one step's fields, set once here.
pub(super) fn record_receipt(
    source: &Path,
    id: &str,
    generation: Option<&str>,
    answer: &str,
    status: &str,
    text: &str,
    by: &str,
    now: OffsetDateTime,
) {
    let step = NewStep {
        at: Some(now),
        kind: "receipt".to_owned(),
        by: by.chars().take(BY_MAX).collect(),
        text: format!("{status}: {text}").chars().take(TEXT_MAX).collect(),
        generation: generation.map(str::to_owned),
        answer: Some(answer.to_owned()),
        meta: BTreeMap::from([("status".to_owned(), status.to_owned())]),
        // Every receipt accepted is a step; the same one sent again is recorded once.
        key: Some(format!(
            "{OWN_KEY}receipt:{answer}:{status}:{}",
            &hex_digest(&[text.as_bytes(), by.as_bytes()])[..16]
        )),
    };
    record(source, id, step, now);
}
