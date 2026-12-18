//! A card's timeline: the order of record of its thread, kept by herdr alone in
//! `<source>/.herdr/thread/<key>/`, where `<key>` is a hash of the exact card id (so no
//! two ids share a timeline, on any file system, however long they are) and the `id` file
//! names the id. Each round asked under the id has its own segment, `<n>.jsonl`, named by
//! the `seq` of its first step; steps on no round go in `0.jsonl`. One JSON object a line,
//! appended, never rewritten; a line this herdr can't read is counted and kept.
//!
//! Every write goes under the source's timeline lock, each step with the thread's next
//! `seq`, and steps are read in that order: nothing is merged by time when a thread is
//! read. Whoever takes the lock first records what the files say happened and the
//! timeline does not have yet ([`super::thread::touch`]), so what follows from it comes
//! after it.
//!
//! A write herdr makes on a thread (an answer, a receipt) is a redo-log transaction: its
//! step goes in pending, naming the file the write makes; then the file is written; then
//! `commit` (or `abort`) goes in. Only a committed step is read. A pending step a writer
//! left (it died, or the disk filled) is decided by the next lock holder: committed when
//! its file is there, aborted when not. A writer that finishes outside the lock (a card's
//! handler runs meanwhile) holds `inflight/<seq>.lock` until it does, and its step waits.
use super::*;
use crate::api::schema::FeedTraceEvent;
use serde::Serialize;
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;

const DIR: &str = "thread";
const LOCK: &str = ".lock";
const ID_FILE: &str = "id";
const SEQ_FILE: &str = "seq";
const INFLIGHT: &str = "inflight";
const SUFFIX: &str = ".jsonl";
/// The format of a line. One in another format is counted as unreadable and kept.
const VERSION: u32 = 2;
/// The most steps (and bytes) a publisher records on one round, or on no round.
pub(super) const MAX_LINES: usize = 1000;
pub(super) const MAX_BYTES: u64 = 1024 * 1024;
/// The most failed receipts one answer takes; its `done` always goes.
pub(super) const RECEIPTS_MAX: usize = 100;
const TEXT_MAX: usize = 8 * 1024;
const BY_MAX: usize = 256;
const KEY_MAX: usize = 128;
const META_MAX_KEYS: usize = 16;
const META_KEY_MAX: usize = 32;
const META_VALUE_MAX: usize = 512;
const KIND_MAX: usize = 32;
/// How far ahead of the clock a step's `at` may be.
const FUTURE_SLACK_SECS: i64 = 5 * 60;
/// The kinds only herdr records: what it saw asked, answered and receipted, and (kept for
/// what herdr writes on a thread itself) asking again, follow-ups and deliveries.
pub(super) const RESERVED: [&str; 6] = [
    "asked",
    "answered",
    "receipt",
    "reopened",
    "followup",
    "delivered",
];

/// The meta key of an answered step that says how it was answered (`managed`).
pub(super) const MODE: &str = "mode";

/// The meta key of a receipt step that names the receipt it records ([`receipt_id`]).
pub(super) const RECEIPT_ID: &str = "receipt";

/// What identifies a receipt, all of it: its status, words, asker and time.
pub(super) fn receipt_id(receipt: &crate::api::schema::FeedReceipt) -> String {
    let status = match receipt.status {
        crate::api::schema::FeedReceiptStatus::Done => "done",
        crate::api::schema::FeedReceiptStatus::Failed => "failed",
    };
    let mut digest = Sha256::new();
    for part in [status, &receipt.text, &receipt.by, &receipt.at] {
        digest.update((part.len() as u64).to_be_bytes());
        digest.update(part.as_bytes());
    }
    hex(&digest.finalize()[..16])
}

/// What the keys herdr gives its own steps start with; a publisher's key may not, so no
/// publisher step stands in for one of herdr's.
pub(super) const OWN_KEY: &str = "herdr:";

#[derive(Serialize, Deserialize, Clone)]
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
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    derived: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pending: Option<Pending>,
}

/// A step written ahead of the file its write makes.
#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Pending {
    /// The files (under the source folder, with what they hold) the write makes: the step
    /// stands when any of them is there.
    pub(super) observe: Vec<Observed>,
    /// Finished outside the timeline lock, holding `inflight/<seq>.lock` meanwhile.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub(super) inflight: bool,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub(super) struct Observed {
    pub(super) path: String,
    pub(super) sha256: String,
}

impl Observed {
    /// The file at `path` (under `source`) holding `bytes`.
    pub(super) fn file(source: &Path, path: &Path, bytes: &[u8]) -> Self {
        Self {
            path: path
                .strip_prefix(source)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned(),
            sha256: hex(&Sha256::digest(bytes)),
        }
    }

    /// Whether the file is there with its bytes; an error other than its absence says
    /// nothing either way.
    fn there(&self, source: &Path) -> std::io::Result<bool> {
        match std::fs::read(source.join(&self.path)) {
            Ok(bytes) => Ok(hex(&Sha256::digest(&bytes)) == self.sha256),
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(false),
            Err(err) => Err(err),
        }
    }
}

#[derive(Deserialize)]
struct Control {
    #[serde(default)]
    commit: Option<u64>,
    #[serde(default)]
    abort: Option<u64>,
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Where a step stands.
#[derive(Clone, Debug)]
pub(super) enum Standing {
    Stands,
    Pending(Pending),
    Aborted,
}

/// A step as recorded: its event, the round (segment) it is on and where it stands.
#[derive(Clone)]
pub(super) struct Recorded {
    pub(super) event: FeedTraceEvent,
    pub(super) segment: u64,
    pub(super) standing: Standing,
}

impl Recorded {
    pub(super) fn stands(&self) -> bool {
        matches!(self.standing, Standing::Stands)
    }

    /// Stands, or may yet: what binds a step to a round counts it.
    pub(super) fn counts(&self) -> bool {
        !matches!(self.standing, Standing::Aborted)
    }

    fn publisher(&self) -> bool {
        !RESERVED.contains(&self.event.kind.as_str())
    }
}

/// One round on the timeline: its segment, its generation and the answers given to it.
#[derive(Clone, Debug, Default)]
pub(super) struct Round {
    pub(super) segment: u64,
    pub(super) generation: Option<String>,
    pub(super) answers: Vec<String>,
    /// The answer an `asked` herdr recorded with it names (a round with no generation).
    asked_for: Option<String>,
    /// The `seq` of its newest `answered` step.
    pub(super) answered_seq: Option<u64>,
}

/// A thread's timeline as read.
#[derive(Default, Clone)]
pub(super) struct Timeline {
    /// Every step, in `seq` order.
    pub(super) steps: Vec<Recorded>,
    pub(super) unreadable: u32,
    last_seq: u64,
    /// When a line was last written, in Unix seconds (the files' time).
    written: Option<i64>,
    /// Segments whose last line ends without a line break (a write cut short).
    torn: std::collections::BTreeSet<u64>,
    /// Each segment's lines this herdr can't read, and its size in bytes.
    unread_in: BTreeMap<u64, usize>,
    sizes: BTreeMap<u64, u64>,
    /// When each segment was last written, in Unix seconds.
    modified: BTreeMap<u64, i64>,
    /// The bytes of each segment's publisher steps and lines this herdr can't read: what a
    /// publisher's room is measured by (herdr's own steps and controls take none of it).
    room_used: BTreeMap<u64, u64>,
    /// Segments with lines another version of herdr wrote: never dropped by this one.
    foreign: std::collections::BTreeSet<u64>,
    /// Something of the thread could not be read (its folder, its id, a segment): nothing
    /// is recorded on it or dropped from it until it can.
    pub(super) failed: bool,
}

impl Timeline {
    /// The steps that stand, in their order of record.
    #[cfg(test)]
    pub(super) fn events(&self) -> Vec<FeedTraceEvent> {
        self.steps
            .iter()
            .filter(|step| step.stands())
            .map(|step| step.event.clone())
            .collect()
    }

    /// The rounds, oldest first: every step but an aborted one counts, so a step binds to
    /// an answer being finished.
    pub(super) fn rounds(&self) -> Vec<Round> {
        self.rounds_where(Recorded::counts)
    }

    /// The rounds of the steps that stand, oldest first.
    pub(super) fn standing_rounds(&self) -> Vec<Round> {
        self.rounds_where(Recorded::stands)
    }

    /// A round is a segment with a question or answer on it (`asked`, `answered`,
    /// `reopened`) that `keep` takes: a segment left with only what followed from steps
    /// taken back is no round, and what is on it is on none.
    fn rounds_where(&self, keep: fn(&Recorded) -> bool) -> Vec<Round> {
        let opens = |step: &&Recorded| {
            matches!(step.event.kind.as_str(), "asked" | "answered" | "reopened")
        };
        let segments: std::collections::BTreeSet<u64> = self
            .steps
            .iter()
            .filter(|step| keep(step) && step.segment > 0)
            .filter(opens)
            .map(|step| step.segment)
            .collect();
        let mut rounds: BTreeMap<u64, Round> = BTreeMap::new();
        for step in self
            .steps
            .iter()
            .filter(|step| keep(step) && segments.contains(&step.segment))
        {
            let round = rounds.entry(step.segment).or_insert_with(|| Round {
                segment: step.segment,
                ..Round::default()
            });
            if round.generation.is_none() {
                round.generation.clone_from(&step.event.generation);
            }
            match step.event.kind.as_str() {
                "asked" => {
                    if round.asked_for.is_none() {
                        round.asked_for.clone_from(&step.event.answer);
                    }
                }
                "answered" => {
                    if let Some(answer) = &step.event.answer {
                        if !round.answers.contains(answer) {
                            round.answers.push(answer.clone());
                        }
                    }
                    round.answered_seq = step.event.seq;
                }
                _ => {}
            }
        }
        rounds.into_values().collect()
    }

    /// `event` as every response shows it: an answer it names that was taken back (aborted,
    /// never standing) is named by nothing.
    pub(super) fn projected(&self, event: &FeedTraceEvent) -> FeedTraceEvent {
        project(event, &self.withdrawn())
    }

    /// The answers taken back: answered only by steps that were aborted.
    pub(super) fn withdrawn(&self) -> std::collections::HashSet<&str> {
        let answered = |aborted: bool| -> std::collections::HashSet<&str> {
            self.steps
                .iter()
                .filter(|step| {
                    step.event.kind == "answered"
                        && matches!(step.standing, Standing::Aborted) == aborted
                })
                .filter_map(|step| step.event.answer.as_deref())
                .collect()
        };
        let counting = answered(false);
        answered(true)
            .into_iter()
            .filter(|answer| !counting.contains(answer))
            .collect()
    }

    /// The newest round asked or answered under `generation`.
    pub(super) fn newest_of(&self, generation: &str) -> Option<Round> {
        self.rounds()
            .into_iter()
            .rev()
            .find(|round| round.generation.as_deref() == Some(generation))
    }

    /// The round `answer` answered.
    pub(super) fn round_of(&self, answer: &str) -> Option<Round> {
        self.rounds()
            .into_iter()
            .find(|round| round.answers.iter().any(|given| given == answer))
    }

    /// The round answered last.
    pub(super) fn answered_last(&self) -> Option<Round> {
        self.rounds()
            .into_iter()
            .filter(|round| round.answered_seq.is_some())
            .max_by_key(|round| round.answered_seq)
    }

    /// The newest receipt recorded for `answer`, by what identifies it ([`receipt_id`]).
    pub(super) fn last_receipt(&self, answer: &str) -> Option<&str> {
        self.steps
            .iter()
            .rev()
            .filter(|step| step.counts())
            .find(|step| {
                step.event.kind == "receipt" && step.event.answer.as_deref() == Some(answer)
            })
            .map(|step| step.event.meta.get(RECEIPT_ID).map_or("", String::as_str))
    }

    pub(super) fn receipts_of(&self, answer: &str) -> usize {
        self.steps
            .iter()
            .filter(|step| {
                step.counts()
                    && step.event.kind == "receipt"
                    && step.event.answer.as_deref() == Some(answer)
            })
            .count()
    }

    /// The step recorded with `key`, unless aborted.
    pub(super) fn keyed(&self, key: &str) -> Option<&Recorded> {
        self.steps
            .iter()
            .find(|step| step.counts() && step.event.key.as_deref() == Some(key))
    }

    fn unread(&mut self, segment: u64) {
        self.unreadable += 1;
        *self.unread_in.entry(segment).or_default() += 1;
    }

    /// When a step was last recorded, in Unix seconds, by what its lines say; by the files'
    /// time when a line can't be read or dated.
    pub(super) fn newest(&self) -> Option<i64> {
        let counted: Vec<&Recorded> = self.steps.iter().filter(|step| step.counts()).collect();
        let dated: Vec<i64> = counted
            .iter()
            .filter_map(|step| recorded_at(step))
            .collect();
        if self.unreadable > 0 || dated.len() < counted.len() {
            return self.written.max(dated.iter().copied().max());
        }
        dated.into_iter().max()
    }

    /// Whether anything is recorded (a step aborted is not).
    pub(super) fn is_empty(&self) -> bool {
        !self.steps.iter().any(Recorded::counts) && self.unreadable == 0
    }

    /// Every segment there is, read or not.
    pub(super) fn segments(&self) -> Vec<u64> {
        let mut segments: Vec<u64> = self
            .sizes
            .keys()
            .copied()
            .chain(self.unread_in.keys().copied())
            .chain(self.steps.iter().map(|step| step.segment))
            .collect();
        segments.sort_unstable();
        segments.dedup();
        segments
    }

    /// Whether all of the timeline was read and is decided: nothing failed, no line this
    /// herdr can't read or of another version, none cut short, no step pending. Nothing is
    /// dropped from a timeline that is not whole, so no step is dropped on a guess about
    /// what a line it can't read said.
    pub(super) fn whole(&self) -> bool {
        !self.failed
            && self.unreadable == 0
            && self.foreign.is_empty()
            && self.torn.is_empty()
            && !self
                .steps
                .iter()
                .any(|step| matches!(step.standing, Standing::Pending(_)))
    }

    /// Whether nothing on segment `segment` was recorded since `oldest`.
    pub(super) fn settled(&self, segment: u64, oldest: i64) -> bool {
        self.steps
            .iter()
            .filter(|step| step.segment == segment && step.counts())
            .all(|step| recorded_at(step).is_some_and(|at| at <= oldest))
    }
}

/// Which round a new step goes on.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Target {
    /// A round of its own, from this step on.
    NewRound,
    Round(u64),
    /// No round.
    Thread,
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
    /// What herdr noticed after the fact: `at` is when the files say it happened.
    pub(super) derived: bool,
}

pub(super) fn dir(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(DIR)
}

/// The folder of the thread `id`: named by a hash of the exact id.
fn thread_dir(source: &Path, id: &str) -> PathBuf {
    dir(source).join(hex(&Sha256::digest(id.as_bytes())[..16]))
}

/// The folder of the thread `id`.
#[cfg(test)]
pub(super) fn folder(source: &Path, id: &str) -> PathBuf {
    thread_dir(source, id)
}

/// The segment of the thread `id`'s steps on no round, its folder made.
#[cfg(test)]
pub(super) fn path(source: &Path, id: &str) -> PathBuf {
    let folder = thread_dir(source, id);
    std::fs::create_dir_all(&folder).unwrap();
    std::fs::write(folder.join(ID_FILE), id).unwrap();
    folder.join(format!("0{SUFFIX}"))
}

/// The threads with a timeline in `source`, by id, with their folders.
pub(super) fn ids(source: &Path) -> std::io::Result<Vec<(String, PathBuf)>> {
    Ok(try_names(&dir(source))?
        .into_iter()
        .filter_map(|key| {
            let folder = dir(source).join(key);
            let id = std::fs::read_to_string(folder.join(ID_FILE)).ok()?;
            (thread_dir(source, &id) == folder).then_some((id, folder))
        })
        .collect())
}

/// The timeline of the thread `id` of `source`, without a lock: only committed steps are
/// read as standing. A missing timeline is an empty one.
pub(super) fn read(source: &Path, id: &str) -> Timeline {
    let folder = thread_dir(source, id);
    let failed = || Timeline {
        failed: true,
        ..Timeline::default()
    };
    match std::fs::read_to_string(folder.join(ID_FILE)) {
        Ok(named) if named == id => {}
        // Another id under the same key, or a damaged one: nothing of it is this thread's.
        Ok(_) => return failed(),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => {
            // A folder with no id holds nothing written (the id goes first), unless it
            // can't be listed or holds lines anyway.
            return match listed(&folder) {
                Ok(None) => Timeline::default(),
                Ok(Some(files)) if !files.iter().any(|file| file.ends_with(SUFFIX)) => {
                    Timeline::default()
                }
                _ => failed(),
            };
        }
        Err(_) => return failed(),
    }
    let mut timeline = Timeline::default();
    let mut controls: Vec<(u64, bool)> = Vec::new();
    let files = match listed(&folder) {
        Ok(Some(files)) => files,
        // Gone since its id was read, or not listed whole: it can't be told.
        _ => return failed(),
    };
    for file in files {
        let Some(segment) = file
            .strip_suffix(SUFFIX)
            .and_then(|number| number.parse::<u64>().ok())
        else {
            continue;
        };
        let path = folder.join(&file);
        let Ok(bytes) = std::fs::read(&path) else {
            timeline.unread(segment);
            timeline.failed = true;
            continue;
        };
        let written = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|modified| modified.duration_since(SystemTime::UNIX_EPOCH).ok())
            .map(|since| since.as_secs() as i64);
        timeline.written = timeline.written.max(written);
        if let Some(written) = written {
            timeline.modified.insert(segment, written);
        }
        timeline.sizes.insert(segment, bytes.len() as u64);
        if bytes.last().is_some_and(|last| *last != b'\n') {
            timeline.torn.insert(segment);
        }
        for line in bytes.split(|byte| *byte == b'\n') {
            if line.iter().all(u8::is_ascii_whitespace) {
                continue;
            }
            let size = line.len() as u64 + 1;
            let unread = |timeline: &mut Timeline| {
                timeline.unread(segment);
                *timeline.room_used.entry(segment).or_default() += size;
            };
            let Ok(value) = serde_json::from_slice::<serde_json::Value>(line) else {
                unread(&mut timeline);
                continue;
            };
            if value["v"] != VERSION {
                unread(&mut timeline);
                if value.get("v").is_some_and(|version| version.is_u64()) {
                    timeline.foreign.insert(segment);
                }
                continue;
            }
            if value.get("commit").is_some() || value.get("abort").is_some() {
                match serde_json::from_value::<Control>(value) {
                    Ok(Control {
                        commit: Some(seq), ..
                    }) => controls.push((seq, true)),
                    Ok(Control {
                        abort: Some(seq), ..
                    }) => controls.push((seq, false)),
                    _ => unread(&mut timeline),
                }
                continue;
            }
            match serde_json::from_value::<Line>(value) {
                Ok(parsed) => {
                    timeline.last_seq = timeline.last_seq.max(parsed.seq);
                    if !RESERVED.contains(&parsed.kind.as_str()) {
                        *timeline.room_used.entry(segment).or_default() += size;
                    }
                    timeline.steps.push(recorded(parsed, segment));
                }
                Err(_) => unread(&mut timeline),
            }
        }
    }
    for (seq, commit) in controls {
        if let Some(step) = timeline
            .steps
            .iter_mut()
            .find(|step| step.event.seq == Some(seq))
        {
            if matches!(step.standing, Standing::Pending(_)) {
                step.standing = if commit {
                    Standing::Stands
                } else {
                    Standing::Aborted
                };
            }
        }
    }
    if let Some(seq) = std::fs::read_to_string(folder.join(SEQ_FILE))
        .ok()
        .and_then(|seq| seq.trim().parse::<u64>().ok())
    {
        timeline.last_seq = timeline.last_seq.max(seq);
    }
    timeline.steps.sort_by_key(|step| step.event.seq);
    timeline
}

/// `event` with no answer named when it names one `withdrawn` ([`Timeline::withdrawn`]).
pub(super) fn project(
    event: &FeedTraceEvent,
    withdrawn: &std::collections::HashSet<&str>,
) -> FeedTraceEvent {
    let mut event = event.clone();
    if event
        .answer
        .as_deref()
        .is_some_and(|answer| withdrawn.contains(answer))
    {
        event.answer = None;
    }
    event
}

/// Every entry name of `folder`, sorted, hidden ones too; none when it is not there, an
/// error when it can't be listed whole.
fn listed(folder: &Path) -> std::io::Result<Option<Vec<String>>> {
    let entries = match std::fs::read_dir(folder) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let mut files = Vec::new();
    for entry in entries {
        files.push(entry?.file_name().to_string_lossy().into_owned());
    }
    files.sort();
    Ok(Some(files))
}

/// The line that records `event` as standing.
fn line_of(event: &FeedTraceEvent) -> Line {
    Line {
        v: VERSION,
        seq: event.seq.unwrap_or_default(),
        at: event.at.clone(),
        recorded_at: event
            .recorded_at
            .clone()
            .unwrap_or_else(|| event.at.clone()),
        kind: event.kind.clone(),
        by: event.by.clone(),
        text: event.text.clone(),
        generation: event.generation.clone(),
        answer: event.answer.clone(),
        meta: event.meta.clone(),
        key: event.key.clone(),
        derived: event.derived,
        pending: None,
    }
}

/// When a step was recorded, in Unix seconds.
fn recorded_at(step: &Recorded) -> Option<i64> {
    let at = step.event.recorded_at.as_deref().unwrap_or(&step.event.at);
    OffsetDateTime::parse(at, &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp)
}

fn recorded(line: Line, segment: u64) -> Recorded {
    let standing = match line.pending.clone() {
        Some(pending) => Standing::Pending(pending),
        None => Standing::Stands,
    };
    Recorded {
        event: FeedTraceEvent {
            seq: Some(line.seq),
            at: line.at,
            recorded_at: Some(line.recorded_at),
            kind: line.kind,
            by: line.by,
            text: line.text,
            round: None,
            generation: line.generation,
            answer: line.answer,
            meta: line.meta,
            key: line.key,
            derived: line.derived,
        },
        segment,
        standing,
    }
}

/// The timeline lock of a source, held, on one thread: every write to the timelines of the
/// source's threads goes under it, and so does the write that makes a step herdr records
/// stand (an answer, a receipt). Taken after the answers' store lock, never before.
pub(super) struct Log<'a> {
    source: &'a Path,
    id: &'a str,
    folder: PathBuf,
    pub(super) timeline: Timeline,
}

/// Runs `f` holding the timeline lock of `source`, on the thread `id`, after deciding what
/// a writer left pending.
pub(super) fn locked<T>(
    source: &Path,
    id: &str,
    f: impl FnOnce(&mut Log<'_>) -> std::io::Result<T>,
) -> std::io::Result<T> {
    private_dir(&source.join(STATE_DIR))?;
    private_dir(&dir(source))?;
    with_lock(&dir(source).join(LOCK), || {
        let timeline = read(source, id);
        if timeline.failed {
            return Err(std::io::Error::other(
                "the card's timeline can't be read; nothing is recorded on it until it can",
            ));
        }
        let mut log = Log {
            source,
            id,
            folder: thread_dir(source, id),
            timeline,
        };
        // Nothing goes after a step whose fate can't be told yet.
        if !log.recover() {
            return Err(std::io::Error::other(
                "a step on the card's timeline can't be decided yet; nothing is recorded on it \
                 until it can",
            ));
        }
        f(&mut log)
    })
}

/// How much room a step may take: a publisher's is refused once its round is full; herdr's
/// own always go (they are bounded by what can happen to a round).
#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Room {
    Publisher,
    Own,
}

/// A step written ahead, to be committed or aborted.
#[derive(Clone, Copy, Debug)]
pub(super) struct Prepared {
    pub(super) seq: u64,
    pub(super) segment: u64,
}

impl Log<'_> {
    fn failed(err: std::io::Error) -> ErrorBody {
        error("feed_write_failed", err.to_string())
    }

    /// Writes `bytes` at the end of segment `segment`, making the thread's folder first.
    fn write_line(&mut self, segment: u64, bytes: &[u8]) -> std::io::Result<()> {
        if !self.folder.join(ID_FILE).is_file() {
            private_dir(&self.folder)?;
            write_private(&self.folder.join(ID_FILE), self.id.as_bytes())?;
        }
        let file = self.folder.join(format!("{segment}{SUFFIX}"));
        if !file.exists() {
            create_private(&file, b"")?;
        }
        let mut out = std::fs::OpenOptions::new().append(true).open(&file)?;
        let mut line = Vec::with_capacity(bytes.len() + 2);
        // A line a crash cut short stays on its own line, counted as unreadable.
        if self.timeline.torn.remove(&segment) {
            line.push(b'\n');
        }
        line.extend_from_slice(bytes);
        line.push(b'\n');
        out.write_all(&line)
    }

    /// The next step's `seq`.
    pub(super) fn next_seq(&self) -> u64 {
        self.timeline.last_seq + 1
    }

    /// Records `step` on `target`, standing now or (with `pending`) once committed. A step
    /// with a key recorded before returns that one, and `true`.
    pub(super) fn record(
        &mut self,
        step: NewStep,
        target: Target,
        room: Room,
        pending: Option<Pending>,
        now: OffsetDateTime,
    ) -> Result<(FeedTraceEvent, bool), ErrorBody> {
        if let Some(key) = &step.key {
            if let Some(found) = self.timeline.keyed(key) {
                return Ok((self.timeline.projected(&found.event), true));
            }
        }
        let seq = self.next_seq();
        let segment = match target {
            Target::NewRound => seq,
            Target::Round(segment) => segment,
            Target::Thread => 0,
        };
        let line = Line {
            v: VERSION,
            seq,
            at: precise(step.at.unwrap_or(now)),
            recorded_at: precise(now),
            kind: step.kind,
            by: step.by,
            text: step.text,
            generation: step.generation,
            answer: step.answer,
            meta: step.meta,
            key: step.key,
            derived: step.derived,
            pending,
        };
        let bytes = serde_json::to_vec(&line).map_err(|err| Self::failed(err.into()))?;
        if room == Room::Publisher {
            // A publisher's steps on the round, and lines no one can read, count.
            let lines = self
                .timeline
                .steps
                .iter()
                .filter(|step| step.segment == segment && step.publisher())
                .count()
                + self.timeline.unread_in.get(&segment).copied().unwrap_or(0);
            let used = self.timeline.room_used.get(&segment).copied().unwrap_or(0);
            if lines >= MAX_LINES || used + bytes.len() as u64 + 1 > MAX_BYTES {
                return Err(error(
                    "feed_trace_full",
                    format!("this round's timeline is full ({MAX_LINES} steps or 1 MiB)"),
                ));
            }
        }
        self.write_line(segment, &bytes).map_err(Self::failed)?;
        *self.timeline.sizes.entry(segment).or_default() += bytes.len() as u64 + 1;
        if !RESERVED.contains(&line.kind.as_str()) {
            *self.timeline.room_used.entry(segment).or_default() += bytes.len() as u64 + 1;
        }
        self.timeline.last_seq = seq;
        // The counter outlives a segment pruned; a write lost here is made up by the lines.
        let _ = write_private(&self.folder.join(SEQ_FILE), seq.to_string().as_bytes());
        let recorded = recorded(line, segment);
        let event = recorded.event.clone();
        self.timeline.steps.push(recorded);
        Ok((event, false))
    }

    /// Records `step` pending: it stands once [`Log::commit`]ted, or once the next lock
    /// holder finds a file of `observe` there.
    pub(super) fn prepare(
        &mut self,
        step: NewStep,
        target: Target,
        pending: Pending,
        now: OffsetDateTime,
    ) -> Result<Prepared, ErrorBody> {
        let (event, duplicate) = self.record(step, target, Room::Own, Some(pending), now)?;
        if duplicate {
            return Err(error(
                "feed_already_answered",
                "this answer is already on the card's timeline",
            ));
        }
        let seq = event.seq.unwrap_or_default();
        let segment = self
            .timeline
            .steps
            .iter()
            .find(|step| step.event.seq == Some(seq))
            .map_or(0, |step| step.segment);
        Ok(Prepared { seq, segment })
    }

    /// Holds the lock that keeps the pending step `seq` waiting while it is finished outside
    /// the timeline lock; released when the returned file is dropped.
    pub(super) fn hold(&self, seq: u64) -> std::io::Result<std::fs::File> {
        let folder = self.folder.join(INFLIGHT);
        private_dir(&self.folder)?;
        private_dir(&folder)?;
        let mut options = std::fs::OpenOptions::new();
        options.create(true).truncate(false).write(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let lock = options.open(folder.join(format!("{seq}.lock")))?;
        lock.lock()?;
        Ok(lock)
    }

    /// Writes whether the pending step `prepared` stands; returns whether that was written.
    fn control(&mut self, prepared: Prepared, commit: bool) -> bool {
        let line = if commit {
            serde_json::json!({"v": VERSION, "commit": prepared.seq})
        } else {
            serde_json::json!({"v": VERSION, "abort": prepared.seq})
        };
        let written = match self.write_line(prepared.segment, line.to_string().as_bytes()) {
            Ok(()) => {
                if let Some(step) = self
                    .timeline
                    .steps
                    .iter_mut()
                    .find(|step| step.event.seq == Some(prepared.seq))
                {
                    step.standing = if commit {
                        Standing::Stands
                    } else {
                        Standing::Aborted
                    };
                }
                true
            }
            // The next lock holder decides it by its file.
            Err(err) => {
                tracing::warn!(
                    id = %self.id,
                    error = %err,
                    "feed: couldn't finish a step; the next look decides it"
                );
                false
            }
        };
        let _ = std::fs::remove_file(
            self.folder
                .join(INFLIGHT)
                .join(format!("{}.lock", prepared.seq)),
        );
        written
    }

    /// The write the pending step stands for is done: it stands.
    pub(super) fn commit(&mut self, prepared: Prepared) {
        let _ = self.control(prepared, true);
    }

    /// The write the pending step stands for did not happen: it is never read.
    pub(super) fn abort(&mut self, prepared: Prepared) {
        let _ = self.control(prepared, false);
    }

    /// Rewrites the segments holding steps taken back without them (and without the lines
    /// that decided its steps): what is left stands as it did, and is shown as it was
    /// ([`project`]): a step naming an answer taken back is written naming none, before the
    /// step that answer was is dropped, so no answer taken back is ever shown again. Only
    /// when every segment to rewrite was read whole and holds nothing pending; a segment left
    /// with nothing goes.
    pub(super) fn compact(&mut self) {
        let withdrawn: std::collections::HashSet<String> = self
            .timeline
            .withdrawn()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let withdrawn_ref: std::collections::HashSet<&str> =
            withdrawn.iter().map(String::as_str).collect();
        let steps = &self.timeline.steps;
        let in_segment = |segment: u64| steps.iter().filter(move |step| step.segment == segment);
        let aborted: Vec<u64> = self
            .timeline
            .segments()
            .into_iter()
            .filter(|&segment| {
                in_segment(segment).any(|step| matches!(step.standing, Standing::Aborted))
            })
            .collect();
        // Named by a step that stands: rewritten first, so it is shown as withdrawn still.
        let naming: Vec<u64> = self
            .timeline
            .segments()
            .into_iter()
            .filter(|segment| !aborted.contains(segment))
            .filter(|&segment| {
                in_segment(segment).any(|step| {
                    step.stands()
                        && step
                            .event
                            .answer
                            .as_deref()
                            .is_some_and(|answer| withdrawn_ref.contains(answer))
                })
            })
            .collect();
        if aborted.is_empty() {
            return;
        }
        let whole = |segment: &u64| {
            !in_segment(*segment).any(|step| matches!(step.standing, Standing::Pending(_)))
                && self.timeline.unread_in.get(segment).copied().unwrap_or(0) == 0
                && !self.timeline.foreign.contains(segment)
                && !self.timeline.torn.contains(segment)
        };
        if !naming.iter().chain(&aborted).all(whole) {
            return;
        }
        // The counter first: a sequence number dropped with its step is never used again.
        if let Err(err) = write_private(
            &self.folder.join(SEQ_FILE),
            self.timeline.last_seq.to_string().as_bytes(),
        ) {
            tracing::warn!(id = %self.id, error = %err, "feed: couldn't compact a timeline");
            return;
        }
        for segment in naming.into_iter().chain(aborted) {
            let mut text = Vec::new();
            let mut kept = 0;
            for step in self
                .timeline
                .steps
                .iter()
                .filter(|step| step.segment == segment && step.stands())
            {
                let event = project(&step.event, &withdrawn_ref);
                let Ok(line) = serde_json::to_vec(&line_of(&event)) else {
                    return;
                };
                text.extend_from_slice(&line);
                text.push(b'\n');
                kept += 1;
            }
            let file = self.folder.join(format!("{segment}{SUFFIX}"));
            let done = if kept == 0 {
                std::fs::remove_file(&file)
            } else {
                write_private(&file, &text)
            };
            if let Err(err) = done {
                tracing::warn!(id = %self.id, error = %err, "feed: couldn't compact a timeline");
                return;
            }
            for step in self.timeline.steps.iter_mut() {
                if step.segment == segment {
                    step.event = project(&step.event, &withdrawn_ref);
                }
            }
            self.timeline
                .steps
                .retain(|step| step.segment != segment || step.stands());
            if kept == 0 {
                self.timeline.sizes.remove(&segment);
            } else {
                self.timeline.sizes.insert(segment, text.len() as u64);
            }
        }
    }

    /// Decides each step a writer left pending and no longer finishes: committed when a
    /// file its write makes is there, aborted when none is.
    ///
    /// Returns whether every step was decided or is still held by its writer: when a file or
    /// lock can't be looked at, or a decision can't be written, it is not.
    fn recover(&mut self) -> bool {
        let mut conclusive = true;
        let left: Vec<(Prepared, Pending)> = self
            .timeline
            .steps
            .iter()
            .filter_map(|step| match &step.standing {
                Standing::Pending(pending) => Some((
                    Prepared {
                        seq: step.event.seq.unwrap_or_default(),
                        segment: step.segment,
                    },
                    pending.clone(),
                )),
                _ => None,
            })
            .collect();
        for (prepared, pending) in left {
            if pending.inflight {
                match self.in_flight(prepared.seq) {
                    Ok(true) => continue,
                    Ok(false) => {}
                    Err(_) => {
                        conclusive = false;
                        continue;
                    }
                }
            }
            let looked: Vec<std::io::Result<bool>> = pending
                .observe
                .iter()
                .map(|observed| observed.there(self.source))
                .collect();
            let decided = if looked.iter().any(|there| matches!(there, Ok(true))) {
                self.control(prepared, true)
            } else if looked.iter().all(Result::is_ok) {
                self.control(prepared, false)
            } else {
                // A file could not be looked at: it stays pending until it can.
                false
            };
            conclusive &= decided;
        }
        conclusive
    }

    /// Whether a writer still holds the pending step `seq`.
    fn in_flight(&self, seq: u64) -> std::io::Result<bool> {
        let path = self.folder.join(INFLIGHT).join(format!("{seq}.lock"));
        let lock = match std::fs::OpenOptions::new().write(true).open(path) {
            Ok(lock) => lock,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err),
        };
        match lock.try_lock() {
            Ok(()) => Ok(false),
            Err(std::fs::TryLockError::WouldBlock) => Ok(true),
            Err(std::fs::TryLockError::Error(err)) => Err(err),
        }
    }

    /// The round an answer to `generation` goes on: the round asked for it by name, else
    /// the newest round asked under its generation and not answered yet, else one of its own.
    pub(super) fn answer_target(&self, generation: Option<&str>, answer: &str) -> Target {
        let rounds = self.timeline.rounds();
        if let Some(round) = rounds
            .iter()
            .find(|round| round.asked_for.as_deref() == Some(answer))
        {
            return Target::Round(round.segment);
        }
        generation
            .and_then(|generation| {
                rounds.iter().rev().find(|round| {
                    round.generation.as_deref() == Some(generation)
                        && round.answers.is_empty()
                        && round.asked_for.is_none()
                })
            })
            .map_or(Target::NewRound, |round| Target::Round(round.segment))
    }

    /// The round of `answer`, for what follows from it.
    pub(super) fn answer_round(&self, answer: &str) -> Target {
        self.timeline
            .round_of(answer)
            .map_or(Target::Thread, |round| Target::Round(round.segment))
    }

    /// Whether a receipt for `answer` with `status` still has room: a failed one up to
    /// [`RECEIPTS_MAX`]; `done` always.
    pub(super) fn receipt_room(&self, answer: &str, done: bool) -> Result<(), ErrorBody> {
        if done || self.timeline.receipts_of(answer) < RECEIPTS_MAX {
            return Ok(());
        }
        Err(error(
            "feed_trace_full",
            format!("this answer already took {RECEIPTS_MAX} receipts; only done goes now"),
        ))
    }

    /// Removes the segments of `rounds` (`0` included only when every other goes too) and,
    /// with nothing left, the thread's folder.
    pub(super) fn remove_rounds(&mut self, segments: &[u64]) {
        for segment in segments {
            let _ = std::fs::remove_file(self.folder.join(format!("{segment}{SUFFIX}")));
            self.timeline.sizes.remove(segment);
            self.timeline.unread_in.remove(segment);
        }
        self.timeline
            .steps
            .retain(|step| !segments.contains(&step.segment));
        // With no segment left, the thread's own files go, and its folder once nothing
        // else (a file another version wrote) is in it.
        if self.timeline.segments().is_empty() {
            let _ = std::fs::remove_dir(self.folder.join(INFLIGHT));
            let _ = std::fs::remove_file(self.folder.join(SEQ_FILE));
            let only_id = std::fs::read_dir(&self.folder).is_ok_and(|entries| {
                entries
                    .flatten()
                    .all(|entry| entry.file_name().as_os_str() == ID_FILE)
            });
            if only_id {
                let _ = std::fs::remove_file(self.folder.join(ID_FILE));
                let _ = std::fs::remove_dir(&self.folder);
            }
            self.timeline = Timeline::default();
        }
    }
}

/// The steps herdr records itself.
pub(super) mod steps {
    use super::*;

    /// The question `generation` (or, with none, the one `answer` answered) asked at `at`.
    pub(in crate::api::feed) fn asked(
        generation: Option<&str>,
        answer: Option<&str>,
        by: &str,
        title: &str,
        at: OffsetDateTime,
        derived: bool,
    ) -> NewStep {
        let mut text: String = title.trim().chars().take(512).collect();
        if text.is_empty() {
            text = "asked".to_owned();
        }
        let key = match (generation, answer) {
            (Some(generation), _) => Some(format!("{OWN_KEY}asked:{generation}")),
            (None, Some(answer)) => Some(format!("{OWN_KEY}asked-for:{answer}")),
            (None, None) => None,
        };
        NewStep {
            at: Some(at),
            kind: "asked".to_owned(),
            by: by.chars().take(BY_MAX).collect(),
            text,
            generation: generation.map(str::to_owned),
            answer: if generation.is_none() {
                answer.map(str::to_owned)
            } else {
                None
            },
            meta: BTreeMap::new(),
            key,
            derived,
        }
    }

    /// The owner's answer `answer`, given at `at`: a managed one (its asker owes a receipt,
    /// `meta.mode` `managed`) or one written beside its card.
    pub(in crate::api::feed) fn answered(
        generation: Option<&str>,
        answer: &str,
        text: &str,
        at: OffsetDateTime,
        managed: bool,
        derived: bool,
    ) -> NewStep {
        NewStep {
            at: Some(at),
            kind: "answered".to_owned(),
            by: "owner".to_owned(),
            text: text.chars().take(TEXT_MAX).collect(),
            generation: generation.map(str::to_owned),
            answer: Some(answer.to_owned()),
            meta: if managed {
                BTreeMap::from([(MODE.to_owned(), "managed".to_owned())])
            } else {
                BTreeMap::new()
            },
            key: Some(format!("{OWN_KEY}answered:{answer}")),
            derived,
        }
    }

    /// The receipt `receipt` taken for `answer` (at `at`): every one is a step of its own,
    /// naming the receipt it records.
    pub(in crate::api::feed) fn receipt(
        generation: Option<&str>,
        answer: &str,
        receipt: &crate::api::schema::FeedReceipt,
        at: OffsetDateTime,
        derived: bool,
    ) -> NewStep {
        let status = match receipt.status {
            crate::api::schema::FeedReceiptStatus::Done => "done",
            crate::api::schema::FeedReceiptStatus::Failed => "failed",
        };
        NewStep {
            at: Some(at),
            kind: "receipt".to_owned(),
            by: receipt.by.chars().take(BY_MAX).collect(),
            // Its words whole (a receipt takes no more than a step does); its status in
            // `meta.status`.
            text: receipt.text.clone(),
            generation: generation.map(str::to_owned),
            answer: Some(answer.to_owned()),
            meta: BTreeMap::from([
                ("status".to_owned(), status.to_owned()),
                (RECEIPT_ID.to_owned(), receipt_id(receipt)),
            ]),
            key: None,
            derived,
        }
    }
}

/// `at` in RFC 3339, to the nanosecond.
fn precise(at: OffsetDateTime) -> String {
    at.to_offset(time::UtcOffset::UTC)
        .format(&Rfc3339)
        .unwrap_or_else(|_| stamp(at))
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
        derived: false,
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
