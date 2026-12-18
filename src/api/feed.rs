//! HerdrUp's feed: cards scripts write to `<config>/feeds/<source>/<id>.json`, and
//! the owner's answers to them. `feed.list` serves the cards unparsed (the app reads
//! them); `feed.act` records an answer in `<id>.reply.json` and runs the source's
//! `on-reply` handler. The script owns the card and herdr owns the reply, so the two
//! never write the same file. `feed.ask` is herdr writing a card itself, for an agent:
//! its answer goes back to the asking pane as a prompt.
//!
//! What the owner has dealt with is kept here too, so every device that reads this machine
//! shows the same. All of it lives inside the source's own folder, in the hidden
//! `<source>/.herdr/`, beside the reply file herdr already writes there, so nobody reaches it
//! who cannot reach the source. `feed.mark` records the cards the owner has read in
//! `.herdr/read`, and an answered card is read. Every answer gets an id, written into its
//! reply file, and herdr keeps its own copy of the card as the owner saw it and of the
//! reply under that id (`.herdr/<answer>@<id>.json` + `.reply.json`), so the owner can still
//! read both after the card's script has deleted or rewritten its own. A publisher does
//! nothing for this and may delete or rewrite its card and reply once it has read the
//! answer; it only leaves hidden entries alone.
//!
//! A source in receipt mode (its `.receipt-mode`, or a `feed ask --wait` question) works
//! differently, see [`receipts`]: the answer is one record its asker pulls, no reply file
//! and no pane prompt, and it stays active until the asker records a receipt. Done and
//! pre-receipt history is kept for [`ANSWERED_KEEP`]. A question keeps the mode it was
//! posted in: one `feed.ask` wrote without `--wait` (`receipt_mode: false`, or an older
//! herdr's card with an `asker`) is answered the way it was asked, marker or not.
//!
//! Everything kept under one card id is one thread ([`thread`]): the live card, every round
//! asked under the id (each its own `receipt_generation`) and its answer, and the steps
//! recorded on it since (`feed.trace`). Its timeline, herdr's alone, is kept in
//! `.herdr/thread/<key>/` (`<key>` a hash of the id, one `<n>.jsonl` segment a round, see
//! [`trace`]); herdr records there itself when a round is asked, answered and receipted,
//! so the timeline is the order of record. Nothing is dropped from it while anything else
//! of the card is kept. This herdr's read marks, each for the question read, are kept
//! beside `read` in `.herdr/read-rounds`. A card may say what work it stands for in a
//! `work` block; `feed.list` sorts what needs the owner first, then what is blocked, then
//! what is moving, then what is settled. herdr keeps the owner's order of a source's cards
//! (`feed.order`, see [`work`]). A thread still going keeps its earlier answers past
//! [`ANSWERED_KEEP`].

mod images;
mod receipts;
mod thread;
mod trace;
mod work;

pub(crate) use images::PendingImages;

pub(crate) use receipts::{claim_overdue, overdue_sent, overdue_unsent, record as record_receipt};
pub(crate) use work::{order as order_cards, trace as trace_step};

use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant, SystemTime};

use serde::Deserialize;
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::api::schema::{
    ErrorBody, ErrorResponse, FeedActParams, FeedAskWaitParams, FeedBucket, FeedCardInfo,
    FeedImageParams, FeedMarkParams, FeedOrderParams, FeedReceiptParams, FeedRecoverParams,
    FeedReplyParams, FeedThread, FeedThreadParams, FeedTraceParams, FeedWake, ResponseResult,
    SuccessResponse,
};

/// A card is served whole, up to this size; a larger one is listed with an error.
const CARD_MAX_BYTES: u64 = 256 * 1024;
/// The most a reply file is read of: far more than any answer's text, which was never capped
/// as a card is; `feed.act` writes none larger.
const REPLY_MAX_BYTES: u64 = 16 * 1024 * 1024;
/// What a file of herdr's own state is read within: answers it keeps, timelines' rounds,
/// orders, read marks and what was pushed.
const STATE_MAX_BYTES: u64 = 64 << 20;
/// What a small file of herdr's own is read within: a timeline's id or counter, a claim, a
/// wake.
const SMALL_MAX_BYTES: u64 = 64 << 10;
// ponytail: newest-written first with a flat cap, so a flood of info cards could push an
// old unanswered one out; rank answerable cards first if that ever happens.
const MAX_CARDS: usize = 300;
/// How long `on-reply` may run before it is stopped and the answer withdrawn.
const HANDLER_TIMEOUT: Duration = Duration::from_secs(60);
/// The most of the handler's output kept, from its end.
const OUTPUT_MAX_CHARS: usize = 2000;
const REPLY_SUFFIX: &str = ".reply.json";
/// How long completed cards stay after their done receipt (legacy cards: the answer).
const ANSWERED_KEEP: Duration = Duration::from_secs(30 * 24 * 60 * 60);
/// herdr's own folder inside a source's folder. Hidden, so nothing in it is a card of the
/// source, and it is exactly as private as the script made its folder.
const STATE_DIR: &str = ".herdr";
/// The cards of a source the owner has read, in its [`STATE_DIR`]: one JSON string (the
/// card's id) a line, oldest first, so any name a folder can hold fits.
const READ_FILE: &str = "read";
/// This herdr's read marks, each for the question read (`{"id", "generation"}` lines, with
/// `null` for a question with no generation), apart from `read`, whose bare ids an older
/// herdr reads and rewrites whole ([`Mark`]).
const ROUNDS_READ_FILE: &str = "read-rounds";
/// The longest name `feed.mark` takes: longer than any file name.
const MARK_NAME_MAX: usize = 1024;
// ponytail: the newest 3000 marks of a source; older ones fall off and show unread again (HerdrUp kept
// the same number on the phone). A mark outlives its card, so an id used again starts read.
const READ_MARKS_MAX: usize = 3000;
/// The most references one `feed.mark` takes, and the most bytes their names may hold in
/// all: a request within both fits the 1 MiB frame. A client marks more in several.
const MARK_MAX_CARDS: usize = 1000;
const MARK_MAX_NAME_BYTES: usize = 512 * 1024;
/// How often every server does the Feed host's background work ([`receipts::tick`]).
const TICK: Duration = Duration::from_secs(20);

pub(crate) fn feeds_dir() -> PathBuf {
    crate::config::config_dir().join("feeds")
}

/// Starts the Feed host's background work on this server: every [`TICK`], retention and
/// the `on-reply` wakes that are due ([`receipts::tick`]). Every server sharing the feeds
/// folder runs it; each answer's lock keeps two from waking it at once.
pub(crate) fn start_ticker() {
    let spawned = crate::thread_spawn::spawn_named("herdr-feed", || loop {
        receipts::tick(&feeds_dir(), OffsetDateTime::now_utc());
        prune_traces(&feeds_dir(), OffsetDateTime::now_utc());
        images::prune_now_and_then(&feeds_dir());
        std::thread::sleep(TICK);
    });
    if let Err(err) = spawned {
        tracing::warn!(error = %err, "failed to start the feed ticker");
    }
}

/// Removes, whole, the timelines of threads nothing else is kept of any more, a while after
/// their last step ([`thread::prune_traces`]).
fn prune_traces(dir: &Path, now: OffsetDateTime) {
    let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
    for source in names(dir) {
        thread::prune_traces(&dir.join(&source), oldest);
    }
}

/// `feed.list`: every `<source>/<id>.json` under `dir`, with its reply, whether the owner
/// has read it and its thread ([`thread::annotate`]), in the owner's order
/// ([`thread::sort`]): what needs the owner, what is blocked, what is moving, then what is
/// settled, newest first. Hidden files (a script's `.id.json.tmp`
/// before its rename) are skipped, so a card is never read half written. A missing folder is
/// an empty list.
///
/// An answered card is also served from herdr's own copy of it, as `<id>/<answer>`: no file
/// is named that, so it is never also a script's card, and `<answer>` is the id the answer
/// got when it was given. Not while the script's card still carries that answer as its
/// answer (its reply file names the same id and answers its question): then the card is the
/// one served.
/// Active answers do not age out. Done receipts and legacy answers are listed for
/// [`ANSWERED_KEEP`], or while their thread goes on. The cap ([`MAX_CARDS`]) is on settled
/// cards only: it never hides an unresolved answer or a thread that is not settled.
pub(crate) fn list(dir: &Path, now: OffsetDateTime) -> Vec<FeedCardInfo> {
    let mut found = consistent(dir, now);
    thread::sort(&mut found);
    let mut ordinary = 0;
    found
        .into_iter()
        .filter(|(_, card)| {
            // The cap is for what is settled: a question, an unresolved answer or work
            // moving or blocked is always listed, with every round of its thread.
            let unsettled = card
                .thread
                .as_ref()
                .is_some_and(|thread| thread.bucket != FeedBucket::Settled);
            if receipts::active(card.state) || unsettled {
                true
            } else {
                ordinary += 1;
                ordinary <= MAX_CARDS
            }
        })
        .map(|(_, card)| card)
        .collect()
}

/// How many looks [`consistent`] takes before it takes one under the locks.
const LOOKS: usize = 3;

/// Every card `feed.list` lists with its thread, from one look at what herdr wrote: its cards,
/// answers, receipts and timelines as they stood together. A look is taken as it is when every
/// source's timelines' stamp ([`trace::lock_stamp`]) was even before it and the same after it, so
/// nothing herdr changes was being changed while it looked; else it is taken again, and at
/// last with every source's lock held ([`trace::holding`]). Only the first look records what
/// the cards say a timeline has not got, so no look is spoiled by its own recording. What a
/// publisher writes meanwhile is newer cards, which their timelines record next.
fn consistent(dir: &Path, now: OffsetDateTime) -> Vec<(SystemTime, FeedCardInfo)> {
    let sources: Vec<String> = names(dir)
        .into_iter()
        .filter(|source| dir.join(source).is_dir())
        .collect();
    let stamps = || -> Option<Vec<(&String, Option<u64>)>> {
        sources
            .iter()
            .map(|source| {
                let stamp = trace::lock_stamp(&dir.join(source)).ok()?;
                stamp
                    .is_none_or(|stamp| stamp % 2 == 0)
                    .then_some((source, stamp))
            })
            .collect()
    };
    for look in 0..LOOKS {
        let Some(before) = stamps() else {
            continue;
        };
        let (mut found, sequences) = collect(dir, now, None);
        thread::annotate(dir, &mut found, &sequences, now, look == 0);
        if stamps().is_some_and(|after| after == before) {
            return found;
        }
    }
    trace::holding(dir, &sources, || {
        let (mut found, sequences) = collect(dir, now, None);
        thread::annotate(dir, &mut found, &sequences, now, false);
        found
    })
}

/// `feed.thread`: the thread `id` of `source` (see [`thread`]), with every round
/// `feed.list` would list, not capped as `feed.list` caps settled cards. A long thread is
/// served with its newest rounds, cards and steps (`truncated`).
pub(crate) fn thread_of(
    dir: &Path,
    source: &str,
    id: &str,
    now: OffsetDateTime,
) -> Result<FeedThread, ErrorBody> {
    let id = id.split_once('/').map_or(id, |(id, _)| id);
    if !is_source_name(source) || !is_card_name(id) {
        return Err(error(
            "invalid_params",
            "source and id must be plain file names",
        ));
    }
    let not_found = || {
        error(
            "feed_card_not_found",
            format!("{source}/{id}: no card, answer or step is kept under this id"),
        )
    };
    let Some(source_dir) = exact_source(dir, source)? else {
        return Err(not_found());
    };
    // One look under its source's timelines' lock, so nothing herdr writes there changes
    // meanwhile, once what its files say happened is recorded: the cards, its timeline and
    // its head's summary all come from it. A card a publisher writes after the record is
    // newer than its timeline, as a listing can show, and is recorded next.
    thread::touch(&source_dir, id, now, |log, _| {
        let (mut found, sequences) = collect(dir, now, Some(source));
        Ok(thread::thread(
            dir,
            &mut found,
            &sequences,
            source,
            id,
            &log.timeline,
            now,
        ))
    })
    .map_err(|err| error("feed_write_failed", err.to_string()))?
    .ok_or_else(not_found)
}

/// Every card `feed.list` lists, uncapped and in no order, with its state, read mark and
/// images, and the sequence of each managed answer listed (by source and listed id).
/// Answers past [`ANSWERED_KEEP`] are left out unless their thread is still going
/// ([`thread::keeps`]).
fn collect(
    dir: &Path,
    now: OffsetDateTime,
    only: Option<&str>,
) -> (Vec<(SystemTime, FeedCardInfo)>, thread::Sequences) {
    let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
    let mut keeping: std::collections::HashMap<(String, String), bool> =
        std::collections::HashMap::new();
    let mut keeps = |source: &str, id: &str| {
        *keeping
            .entry((source.to_owned(), id.to_owned()))
            .or_insert_with(|| thread::keeps(&dir.join(source), id, oldest, now))
    };
    let mut sequences = thread::Sequences::new();
    let mut found = scan_dated(dir, only, now);
    let managed = receipts::all(dir, only);
    receipts::reconcile(dir, &managed, &mut found, now);
    // The answers the scripts' own cards carry now, by source, card and answer id.
    let live: std::collections::HashSet<(String, String, String)> = found
        .iter()
        .filter_map(|(_, card)| {
            let answer = answer_of(card.reply.as_deref()?)?;
            Some((card.source.clone(), card.id.clone(), answer))
        })
        .collect();
    found.retain(|(_, card)| {
        card.reply
            .as_deref()
            .and_then(answered_at)
            .is_none_or(|at| at > oldest)
            || keeps(&card.source, &card.id)
    });
    let mut marks: std::collections::HashMap<String, Vec<Mark>> = std::collections::HashMap::new();
    for source in names(dir)
        .into_iter()
        .filter(|source| only.is_none_or(|only| only == source))
    {
        let source_dir = dir.join(&source);
        for (modified, mut card, answer) in scan_kept(&source_dir, &source) {
            let fresh =
                answer_time(&answer).is_some_and(|at| at > oldest) || keeps(&source, &card.id);
            if fresh && !live.contains(&(source.clone(), card.id.clone(), answer.clone())) {
                card.id = format!("{}/{answer}", card.id);
                found.push((modified, card));
            }
        }
        marks.insert(source.clone(), read_marks(&source_dir));
    }
    for (_, card) in &mut found {
        receipts::decorate_legacy(card, now);
    }
    for saved in &managed.saved {
        let card = saved.info(dir, now, oldest).or_else(|| {
            keeps(&saved.source, saved.id())
                .then(|| saved.info(dir, now, i64::MIN))
                .flatten()
        });
        if let Some(card) = card {
            sequences.insert((card.source.clone(), card.id.clone()), saved.sequence());
            found.push((saved.modified, card));
        }
    }
    for unreadable in &managed.unreadable {
        let card = unreadable.info(dir, now, oldest).or_else(|| {
            keeps(&unreadable.source, unreadable.id())
                .then(|| unreadable.info(dir, now, i64::MIN))
                .flatten()
        });
        if let Some(card) = card {
            found.push((unreadable.modified, card));
        }
    }
    for (_, card) in &mut found {
        card.read = card.reply.is_some()
            || marks
                .get(&card.source)
                .is_some_and(|marks| is_read(marks, &card.id, listed_generation(card).as_deref()));
        card.images = images::held(dir, card);
    }
    (found, sequences)
}

/// The answered cards herdr kept for the source in `source_dir`, each with when its card was
/// written and the id of its answer. One whose card or reply can no longer be read is left out.
fn scan_kept(source_dir: &Path, source: &str) -> Vec<(SystemTime, FeedCardInfo, String)> {
    let kept = source_dir.join(STATE_DIR);
    let mut found = Vec::new();
    let listed: std::collections::HashSet<String> = names(&kept).into_iter().collect();
    for file in &listed {
        let Some(name) = file.strip_suffix(".json") else {
            continue;
        };
        if file.ends_with(REPLY_SUFFIX) {
            continue;
        }
        let Some((answer, id)) = name.split_once('@') else {
            continue;
        };
        let Ok(Some(archive)) = try_load_listed(&kept, answer, id, Some(&listed)) else {
            continue;
        };
        let path = kept.join(file);
        let modified = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .unwrap_or(SystemTime::UNIX_EPOCH);
        found.push((
            modified,
            FeedCardInfo {
                source: source.to_owned(),
                id: id.to_owned(),
                card: Some(archive.raw),
                reply: Some(archive.reply),
                read: true,
                ..Default::default()
            },
            answer.to_owned(),
        ));
    }
    found
}

/// An answer herdr kept the old way: its card as written and as parsed, and its reply.
pub(super) struct KeptArchive {
    pub(super) raw: String,
    pub(super) card: serde_json::Value,
    pub(super) reply: String,
}

/// The answer `answer` to `id` kept in `state` (a source's `.herdr/`), the one way every
/// reader takes it: named as herdr names them, its card a JSON object, its reply carrying
/// that answer's id. Anything else (one staged and never published, or damaged) is no answer.
pub(super) fn load_kept(state: &Path, answer: &str, id: &str) -> Option<KeptArchive> {
    try_load_kept(state, answer, id).ok().flatten()
}

/// [`load_kept`], with an error when a file of it can't be read (as opposed to not being
/// there, or not being one herdr keeps).
pub(super) fn try_load_kept(
    state: &Path,
    answer: &str,
    id: &str,
) -> std::io::Result<Option<KeptArchive>> {
    try_load_listed(state, answer, id, None)
}

/// [`try_load_kept`], its names checked against `listed` (the names of `state` as listed,
/// so a listing of them is not read again for each) when given.
pub(super) fn try_load_listed(
    state: &Path,
    answer: &str,
    id: &str,
    listed: Option<&std::collections::HashSet<String>>,
) -> std::io::Result<Option<KeptArchive>> {
    if !kept_name(answer, id) {
        return Ok(None);
    }
    let card_name = format!("{answer}@{id}.json");
    let reply_name = format!("{answer}@{id}{REPLY_SUFFIX}");
    let card_path = state.join(&card_name);
    let reply_path = state.join(&reply_name);
    // Under exactly its names: another spelling is another card's answer.
    let exact = match listed {
        Some(listed) => listed.contains(&card_name) && listed.contains(&reply_name),
        None => named_exactly(&card_path)? && named_exactly(&reply_path)?,
    };
    if !exact {
        return Ok(None);
    }
    match std::fs::metadata(&card_path) {
        Ok(meta) if !meta.is_file() || meta.len() > CARD_MAX_BYTES => return Ok(None),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let Some(raw) = try_read(&card_path)? else {
        return Ok(None);
    };
    let Some((raw, card)) = String::from_utf8(raw).ok().and_then(|raw| {
        let card = serde_json::from_str::<serde_json::Value>(&raw)
            .ok()
            .filter(serde_json::Value::is_object)?;
        Some((raw, card))
    }) else {
        return Ok(None);
    };
    // Read within what herdr's own files are read within, not capped as a card is: an
    // answer's text is longer than a card may be.
    let Some(reply) = try_read(&reply_path)? else {
        return Ok(None);
    };
    let Ok(reply) = String::from_utf8(reply) else {
        return Ok(None);
    };
    Ok((answer_of(&reply).as_deref() == Some(answer)).then_some(KeptArchive { raw, card, reply }))
}

/// Whether `<answer>@<id>` names what herdr keeps of an answer: an answer id as herdr makes
/// them (the second, then 16 hex digits) and a plain card id.
fn kept_name(answer: &str, id: &str) -> bool {
    is_name(id)
        && !id.ends_with(".reply")
        && answer.split_once('-').is_some_and(|(second, random)| {
            !second.is_empty()
                && second.bytes().all(|byte| byte.is_ascii_digit())
                && second.parse::<i64>().is_ok()
                && random.len() == 16
                && random.bytes().all(|byte| byte.is_ascii_hexdigit())
        })
}

/// A new answer's id: the Unix second it was given, then 64 random bits. It is written into
/// the reply file and names what herdr keeps of the answer, so the two are known to be one
/// answer without comparing names, words or times.
fn answer_id(now: OffsetDateTime) -> String {
    let mut random = [0u8; 8];
    if getrandom::getrandom(&mut random).is_err() {
        // ponytail: without system randomness the clock and the pid stand in; what is kept
        // is created exclusively either way.
        let nanos = SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |since| since.as_nanos() as u64);
        random = (nanos ^ (u64::from(std::process::id()) << 32)).to_le_bytes();
    }
    format!(
        "{}-{:016x}",
        now.unix_timestamp(),
        u64::from_le_bytes(random)
    )
}

/// When the answer with this id was given, in Unix seconds.
fn answer_time(answer: &str) -> Option<i64> {
    answer.rsplit_once('-')?.0.parse().ok()
}

/// When the answer `answer` with reply `reply` was given, in Unix nanoseconds: the reply's
/// `at`, else the second its id names. Only for answers herdr did not record on the
/// thread's timeline, which orders the rest.
fn answered_ns(reply: &str, answer: &str) -> i128 {
    let reply: serde_json::Value = serde_json::from_str(reply).unwrap_or_default();
    reply["at"]
        .as_str()
        .and_then(|at| OffsetDateTime::parse(at, &Rfc3339).ok())
        .map(OffsetDateTime::unix_timestamp_nanos)
        .or_else(|| answer_time(answer).map(|second| i128::from(second) * NANOS))
        .unwrap_or(0)
}

const NANOS: i128 = 1_000_000_000;

/// The answer id a reply file carries; none in one from a herdr before answers had ids, or
/// one a script wrote itself.
fn answer_of(reply: &str) -> Option<String> {
    let reply: serde_json::Value = serde_json::from_str(reply).ok()?;
    reply["answer"].as_str().map(str::to_owned)
}

/// Every card under `dir`, newest-written first, uncapped, bound to managed answers as
/// `feed.list` binds them.
fn scan(dir: &Path, now: OffsetDateTime) -> Vec<FeedCardInfo> {
    let mut found = scan_dated(dir, None, now);
    let managed = receipts::all(dir, None);
    receipts::reconcile(dir, &managed, &mut found, now);
    found.sort_by_key(|(modified, _)| std::cmp::Reverse(*modified));
    found.into_iter().map(|(_, card)| card).collect()
}

/// Every card under `dir` (of the source `only`, with one) with when its file was last
/// written, in no order.
fn scan_dated(
    dir: &Path,
    only: Option<&str>,
    now: OffsetDateTime,
) -> Vec<(SystemTime, FeedCardInfo)> {
    let mut found: Vec<(SystemTime, FeedCardInfo)> = Vec::new();
    for source in names(dir)
        .into_iter()
        .filter(|source| only.is_none_or(|only| only == source))
    {
        let source_dir = dir.join(&source);
        if !source_dir.is_dir() {
            continue;
        }
        let waiting_dir = receipts::waiting_dir(&source_dir);
        let listed = names(&source_dir);
        // A reply is read under exactly its card's name, never another spelling of it.
        let replies: std::collections::HashSet<String> = listed
            .iter()
            .filter(|file| file.ends_with(REPLY_SUFFIX))
            .cloned()
            .collect();
        let live = listed
            .into_iter()
            .map(|file| (source_dir.join(&file), file, true));
        let blocking = names(&waiting_dir)
            .into_iter()
            .map(|file| (waiting_dir.join(&file), file, false));
        for (path, file, visible_mirror) in live.chain(blocking) {
            let Some(id) = file.strip_suffix(".json") else {
                continue;
            };
            if file.ends_with(REPLY_SUFFIX) {
                continue;
            }
            let modified = std::fs::metadata(&path)
                .and_then(|meta| meta.modified())
                .unwrap_or(SystemTime::UNIX_EPOCH);
            let (card, error) = match read_capped(&path) {
                Ok(text) => (Some(text), None),
                Err(error) => (None, Some(error)),
            };
            let reply_name = format!("{id}{REPLY_SUFFIX}");
            let mut reply_unreadable = false;
            let reply = if visible_mirror && replies.contains(&reply_name) {
                match try_read_capped(&source_dir.join(reply_name), REPLY_MAX_BYTES) {
                    // Gone since the folder was listed: none.
                    Ok(None) => None,
                    Ok(Some(bytes)) => String::from_utf8(bytes)
                        .inspect_err(|_| reply_unreadable = true)
                        .ok(),
                    Err(_) => {
                        reply_unreadable = true;
                        None
                    }
                }
            } else {
                None
            };
            let mut info = FeedCardInfo {
                source: source.clone(),
                id: id.to_owned(),
                card,
                reply,
                error,
                ..Default::default()
            };
            // A reply there that can't be read holds a card that waits all the same: whether
            // it answers it can't be told ([`receipts::reply_reading`]).
            if reply_unreadable && waiting(&info, now).is_some() {
                info.error = Some(receipts::REPLY_UNREADABLE.to_owned());
            }
            found.push((modified, info));
        }
    }
    found
}

/// When a reply file says the owner answered, in Unix seconds.
fn answered_at(reply: &str) -> Option<i64> {
    let reply: serde_json::Value = serde_json::from_str(reply).ok()?;
    OffsetDateTime::parse(reply["at"].as_str()?, &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp)
}

/// The read marks of the cards in `source_dir`: both files' ([`Mark`]).
fn read_marks(source_dir: &Path) -> Vec<Mark> {
    let state = source_dir.join(STATE_DIR);
    // This herdr's own first, then the bare ones that mirror them ([`edit_marks`]).
    [ROUNDS_READ_FILE, READ_FILE]
        .iter()
        .flat_map(|file| {
            try_read_text(&state.join(file), STATE_MAX_BYTES)
                .ok()
                .flatten()
                .map(|text| text.lines().filter_map(mark_of).collect::<Vec<Mark>>())
                .unwrap_or_default()
        })
        .collect()
}

/// One read mark. This herdr's own say which question was read: `{"id": …, "generation":
/// …}` in `read-rounds`, with `null` for a question with no generation. A bare id in `read`
/// is what an older herdr reads and writes; this herdr writes it beside its own for the
/// question live now, so an older one shows it read too, and reads it back only for a
/// question with no generation whose id has none of its own marks (an older herdr marked
/// it).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Mark {
    id: String,
    generation: Option<String>,
    /// A bare id, in `read`.
    bare: bool,
}

impl Mark {
    fn bare(id: &str) -> Self {
        Self {
            id: id.to_owned(),
            generation: None,
            bare: true,
        }
    }

    /// This herdr's mark for the question `generation` (or with none, the one with none).
    fn own(id: &str, generation: Option<&str>) -> Self {
        Self {
            id: id.to_owned(),
            generation: generation.map(str::to_owned),
            bare: false,
        }
    }
}

/// One line of a read file: `"<id>"` (in `read`), or `{"id": …, "generation": … | null}`
/// (in `read-rounds`).
fn mark_of(line: &str) -> Option<Mark> {
    match serde_json::from_str::<serde_json::Value>(line).ok()? {
        serde_json::Value::String(id) => Some(Mark::bare(&id)),
        serde_json::Value::Object(mark) => {
            let generation = match mark.get("generation")? {
                serde_json::Value::Null => None,
                generation => Some(generation.as_str()?),
            };
            Some(Mark::own(mark.get("id")?.as_str()?, generation))
        }
        _ => None,
    }
}

fn mark_line(mark: &Mark) -> String {
    if mark.bare {
        serde_json::json!(mark.id).to_string()
    } else {
        serde_json::json!({"id": mark.id, "generation": mark.generation}).to_string()
    }
}

/// Whether the owner read the question listed now under `id`, asked under `generation`: by
/// this herdr's mark for it; for a question with no generation, also by an older herdr's
/// bare mark when this herdr has no mark of the id.
fn is_read(marks: &[Mark], id: &str, generation: Option<&str>) -> bool {
    marks.contains(&Mark::own(id, generation))
        || (generation.is_none()
            && marks.contains(&Mark::bare(id))
            && !marks.iter().any(|mark| !mark.bare && mark.id == id))
}

/// The generation a listed card asks under: its question's, else its card's.
fn listed_generation(card: &FeedCardInfo) -> Option<String> {
    card.question
        .as_ref()
        .map(|question| question.generation.clone())
        .or_else(|| card.card.as_deref().and_then(receipts::card_generation))
}

/// Changes the read marks of the source in `source_dir` under its lock. Each file keeps its
/// newest [`READ_MARKS_MAX`]; a bare mark goes with the last of this herdr's marks of its
/// id (taken back or past the cap), so it never outlives what it was written beside. A file is written only when what it
/// holds changed, so `read` stays as an older herdr wrote it otherwise.
fn edit_marks(source_dir: &Path, edit: impl FnOnce(&mut Vec<Mark>)) -> std::io::Result<()> {
    let state = source_dir.join(STATE_DIR);
    private_dir(&state)?;
    with_lock(&state.join(".lock"), || {
        let mut marks: Vec<Mark> = Vec::new();
        for file in [ROUNDS_READ_FILE, READ_FILE] {
            if let Some(text) = try_read_text(&state.join(file), STATE_MAX_BYTES)? {
                marks.extend(text.lines().filter_map(mark_of));
            }
        }
        let of_kind = |marks: &[Mark], bare: bool| -> Vec<Mark> {
            marks
                .iter()
                .filter(|mark| mark.bare == bare)
                .cloned()
                .collect()
        };
        let before = (of_kind(&marks, true), of_kind(&marks, false));
        edit(&mut marks);
        let mut own = of_kind(&marks, false);
        own.drain(..own.len().saturating_sub(READ_MARKS_MAX));
        // A bare mark goes with the last of this herdr's marks of its id, taken back or
        // past the cap: it never stands alone for what this herdr marked.
        let gone: std::collections::HashSet<&str> = before
            .1
            .iter()
            .map(|mark| mark.id.as_str())
            .filter(|id| !own.iter().any(|kept| kept.id == *id))
            .collect();
        let mut bare: Vec<Mark> = of_kind(&marks, true)
            .into_iter()
            .filter(|mark| !gone.contains(mark.id.as_str()))
            .collect();
        bare.drain(..bare.len().saturating_sub(READ_MARKS_MAX));
        // The bare file mirrors this herdr's marks for an older herdr: what it loses goes
        // first and what it gains last, so when one write stands without the next (a crash,
        // a failed write) no bare mark this herdr wrote stands without its own mark. Readers
        // read the own marks first ([`read_marks`]), so one between the writes of a mark
        // taken back reads it whole; one between the writes of a mark made may see the bare
        // mark alone, which marks read only the question live now.
        let losing: Vec<Mark> = before
            .0
            .iter()
            .filter(|mark| bare.contains(mark))
            .cloned()
            .collect();
        let mut written = before.0.clone();
        for (file, kept) in [
            (READ_FILE, &losing),
            (ROUNDS_READ_FILE, &own),
            (READ_FILE, &bare),
        ] {
            let was = if file == READ_FILE {
                &written
            } else {
                &before.1
            };
            if kept == was {
                continue;
            }
            let mut text = String::new();
            for mark in kept {
                text.push_str(&mark_line(mark));
                text.push('\n');
            }
            write_private(&state.join(file), text.as_bytes())?;
            if file == READ_FILE {
                written.clone_from(kept);
            }
        }
        Ok(())
    })
}

/// `feed.mark`: the owner has read `cards` (or, with `read: false`, has not), on whichever
/// device. Kept under a lock in each source's own folder, so every device that lists the
/// feed agrees.
///
/// At most [`MARK_MAX_CARDS`] references a request, each name at most [`MARK_NAME_MAX`]
/// bytes and all of them at most [`MARK_MAX_NAME_BYTES`], so a request within them fits
/// the transport's frame; a client sends more in several. A
/// source is only ever one of the folders that are there, so a name is never made into a
/// path of its own; an id is only compared with the ids listed. A mark for a source that is
/// not there is dropped, and so is one for a kept answer (`<id>/<answer>`), which is read
/// (a client need not send those).
pub(crate) fn mark(dir: &Path, params: &FeedMarkParams) -> Result<(), ErrorBody> {
    let name_bytes: usize = params
        .cards
        .iter()
        .map(|card| card.source.len() + card.id.len())
        .sum();
    if params.cards.len() > MARK_MAX_CARDS || name_bytes > MARK_MAX_NAME_BYTES {
        return Err(error(
            "invalid_params",
            format!(
                "at most {MARK_MAX_CARDS} cards and {} KiB of names per request",
                MARK_MAX_NAME_BYTES / 1024
            ),
        ));
    }
    let named = |name: &str| !name.is_empty() && name.len() <= MARK_NAME_MAX;
    if !params
        .cards
        .iter()
        .all(|card| named(&card.source) && named(&card.id))
    {
        return Err(error(
            "invalid_params",
            format!("source and id must be names of at most {MARK_NAME_MAX} bytes"),
        ));
    }
    if params.cards.iter().any(|card| {
        card.generation
            .as_deref()
            .is_some_and(|generation| !named(generation))
    }) {
        return Err(error(
            "invalid_params",
            format!("a generation must be a name of at most {MARK_NAME_MAX} bytes"),
        ));
    }
    // Sorted, and each round once however often it was named.
    type Named<'a> = std::collections::BTreeSet<(&'a str, Option<&'a str>)>;
    let mut by_source: std::collections::BTreeMap<String, Named<'_>> =
        std::collections::BTreeMap::new();
    for source in names(dir) {
        let ids: Named<'_> = params
            .cards
            .iter()
            .filter(|card| card.source == source && !card.id.contains('/'))
            .map(|card| (card.id.as_str(), card.generation.as_deref()))
            .collect();
        if !ids.is_empty() && exact_source(dir, &source)?.is_some() {
            by_source.insert(source, ids);
        }
    }
    for (source, ids) in by_source {
        let source_dir = dir.join(&source);
        // Each question named: the generation named, else the one live now (with none, the
        // question with none). Each with whether it is the one live now.
        let rounds: Vec<(String, Option<String>, bool)> = ids
            .iter()
            .map(|(id, generation)| {
                let live = if is_card_name(id) {
                    receipts::live_round(&source_dir, id)
                        .map_err(|err| error("feed_read_failed", err.to_string()))?
                } else {
                    None
                };
                let generation = generation
                    .map(str::to_owned)
                    .or_else(|| live.clone().flatten());
                let is_live = live.is_some_and(|live| live == generation);
                Ok(((*id).to_owned(), generation, is_live))
            })
            .collect::<Result<_, ErrorBody>>()?;
        edit_marks(&source_dir, |marks| {
            for (id, generation, is_live) in &rounds {
                let own = Mark::own(id, generation.as_deref());
                marks.retain(|mark| *mark != own);
                if params.read {
                    marks.push(own);
                }
                // The bare mark an older herdr reads follows the question live now.
                if *is_live || generation.is_none() {
                    marks.retain(|mark| *mark != Mark::bare(id));
                    if params.read {
                        marks.push(Mark::bare(id));
                    }
                }
            }
        })
        .map_err(|write| error("feed_write_failed", write.to_string()))?;
    }
    Ok(())
}

/// What herdr keeps of one answer (see [`list`]), in the source's [`STATE_DIR`] under the
/// answer's id: its own copy of the card as the owner saw it, and of the reply. Both are
/// written from what herdr already holds, for the owner alone, before the reply is there
/// for the script to see; nothing is read again from files the script may be changing.
struct Kept {
    card: PathBuf,
    reply: PathBuf,
    /// The reply's copy until the answer stands: under this name it is not listed, and it
    /// is deleted with the old answers if herdr dies before the answer stands.
    staged: PathBuf,
}

impl Kept {
    /// Writes the copies. Each is created new, never over another; one that fails takes
    /// back what it wrote. Kept answers older than [`ANSWERED_KEEP`] are deleted on the way.
    fn stage(
        dir: &Path,
        params: &FeedActParams,
        answer: &str,
        card: &[u8],
        reply: &[u8],
        now: OffsetDateTime,
    ) -> std::io::Result<Self> {
        let oldest = now.unix_timestamp() - ANSWERED_KEEP.as_secs() as i64;
        for source in names(dir) {
            let source_dir = dir.join(&source);
            let state = source_dir.join(STATE_DIR);
            let mut expired: std::collections::BTreeMap<String, Vec<String>> =
                std::collections::BTreeMap::new();
            for file in names(&state) {
                let Some((answer, rest)) = file.split_once('@') else {
                    continue;
                };
                let id = [".reply.json.staged", REPLY_SUFFIX, ".json"]
                    .iter()
                    .find_map(|suffix| rest.strip_suffix(suffix))
                    .unwrap_or(rest);
                if answer_time(answer).is_some_and(|at| at <= oldest) {
                    expired.entry(id.to_owned()).or_default().push(file.clone());
                }
            }
            // A thread still going keeps its earlier answers; decided and removed under the
            // thread's lock once what they say is recorded, so no step is recorded on them in
            // between and nothing of them is lost.
            for (id, files) in expired {
                if !is_card_name(&id) {
                    continue;
                }
                let _ = thread::touch(&source_dir, &id, now, |_, live| {
                    if !thread::keeps(&source_dir, &id, oldest, now) {
                        // Not the copy of the card a reply still beside it answered: it
                        // stays the question that reply answers while the reply does.
                        let beside = live.beside().map(|answer| format!("{answer}@"));
                        for file in files.iter().filter(|file| {
                            !beside
                                .as_deref()
                                .is_some_and(|prefix| file.starts_with(prefix))
                        }) {
                            let _ = std::fs::remove_file(state.join(file));
                        }
                    }
                    Ok(())
                });
            }
        }
        let state = dir.join(&params.source).join(STATE_DIR);
        private_dir(&state)?;
        let name = format!("{answer}@{}", params.id);
        let kept = Self {
            card: state.join(format!("{name}.json")),
            reply: state.join(format!("{name}{REPLY_SUFFIX}")),
            staged: state.join(format!("{name}{REPLY_SUFFIX}.staged")),
        };
        create_private(&kept.card, card)?;
        if let Err(err) = create_private(&kept.staged, reply) {
            let _ = std::fs::remove_file(&kept.card);
            return Err(err);
        }
        Ok(kept)
    }

    /// The answer stands: the kept answer is listed from here on (it is once its reply has
    /// its name).
    fn publish(&self) -> std::io::Result<()> {
        std::fs::rename(&self.staged, &self.reply)
    }

    /// The answer does not stand, or was withdrawn: nothing of it is kept.
    fn discard(&self) {
        for path in [&self.staged, &self.reply, &self.card] {
            let _ = std::fs::remove_file(path);
        }
    }
}

/// herdr's own folder in a source's folder, made if it is not there.
fn private_dir(path: &Path) -> std::io::Result<()> {
    match crate::platform::create_remote_private_dir(path) {
        Err(exists) if exists.kind() == std::io::ErrorKind::AlreadyExists => Ok(()),
        created => created,
    }
}

/// Creates `path` with `bytes`, for the owner alone on every platform, and only if nothing
/// is there yet. A write that fails leaves nothing behind.
fn create_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = crate::platform::create_config_temporary(path, true)?;
    file.write_all(bytes).inspect_err(|_| {
        let _ = std::fs::remove_file(path);
    })
}

/// Replaces `path` with `bytes` through a temp file beside it that only the owner can read,
/// so a reader never sees half of it. The caller holds the lock that keeps two writers apart.
fn write_private(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("file");
    let temp = path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    // What a write that died left behind: the temp file is created new.
    let _ = std::fs::remove_file(&temp);
    create_private(&temp, bytes)
        .and_then(|()| crate::platform::replace_file(&temp, path))
        .inspect_err(|_| {
            let _ = std::fs::remove_file(&temp);
        })
}

/// How many cards still wait for the owner: they ask something (`actions` or `input`)
/// and have no reply, no `outcome` and have not expired. HerdrUp's `FeedEntry.isPending`
/// is the same rule; the Live Activity shows this count.
///
/// Uncapped: an old open question behind `MAX_CARDS` newer cards still counts.
pub(crate) fn pending_count(dir: &Path, now: OffsetDateTime) -> usize {
    scan(dir, now)
        .iter()
        .filter_map(|info| waiting(info, now))
        .count()
}

/// The card, when it still waits for the owner (see [`pending_count`]). One served with an
/// error can't be answered.
fn waiting(info: &FeedCardInfo, now: OffsetDateTime) -> Option<Card> {
    if info.reply.is_some() || info.error.is_some() {
        return None;
    }
    let card = serde_json::from_str::<Card>(info.card.as_deref()?).ok()?;
    ((!card.actions.is_empty() || card.input.is_some())
        && card.outcome.is_none()
        && !card.expired(now))
    .then_some(card)
}

/// Whether a listed card asks the owner something (actions, or an input).
fn asks_listed(info: &FeedCardInfo) -> bool {
    info.card
        .as_deref()
        .and_then(|card| serde_json::from_str::<Card>(card).ok())
        .is_some_and(|card| !card.actions.is_empty() || card.input.is_some())
}

/// A card that appeared since the last look and waits for the owner: HerdrUp's one push.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct NewCard {
    pub source: String,
    pub id: String,
    pub title: String,
    pub body: String,
    /// `"urgent": true` in the card: the push is Time Sensitive.
    pub urgent: bool,
    /// The question's generation, when it has one.
    pub generation: Option<String>,
    /// A receipt reminder is not a new question.
    pub overdue_answer: Option<String>,
}

/// The waiting cards whose `<source>/<id>` `seen` has never recorded, once each: every
/// card id under `dir` is added to `seen` (one per line) under a lock, so of the sessions
/// that look at the same feeds only one gets a card. A card edited, re-published or
/// answered is not new; an archived card has left `dir`. With no `seen` file yet this
/// records what is there and returns nothing, so a first start pushes no backlog.
// ponytail: `seen` keeps every id it was given; about 40 bytes a card, so years of cards
// are a few MB. Drop ids gone from `dir` for a month if it ever matters.
pub(crate) fn new_cards(dir: &Path, seen: &Path, now: OffsetDateTime) -> Vec<NewCard> {
    let claimed = with_lock(&seen.with_file_name(".feeds-pushed.lock"), || {
        let known = try_read_text(seen, STATE_MAX_BYTES)?;
        let cards = scan(dir, now);
        // Each question asked and not answered beside it: what its timeline records.
        let questions: Vec<(String, String, String)> = cards
            .iter()
            .filter(|info| info.reply.is_none() && asks_listed(info))
            .filter_map(|info| {
                let question = info.question.as_ref()?;
                Some((
                    info.source.clone(),
                    info.id.clone(),
                    question.generation.clone(),
                ))
            })
            .collect();
        let mut ids: std::collections::BTreeSet<String> = known
            .iter()
            .flat_map(|text| text.lines())
            .map(str::to_owned)
            .collect();
        // One id per line: a name with a line break would never match itself again, so it
        // is skipped (never pushed) rather than pushed on every look.
        let fresh: Vec<FeedCardInfo> = cards
            .into_iter()
            // A card a reply beside it holds is not taken as seen: it is pushed once that
            // reply is cleared.
            .filter(|info| {
                !info.error.as_deref().is_some_and(|error| {
                    error == receipts::REPLY_OCCUPIED || error == receipts::REPLY_UNREADABLE
                })
            })
            .map(|info| (push_key(&info), info))
            .filter(|(key, _)| !key.contains(['\n', '\r']))
            .filter_map(|(key, info)| ids.insert(key).then_some(info))
            .collect();
        if fresh.is_empty() && known.is_some() {
            return Ok((Vec::new(), true, questions));
        }
        let mut text = ids.into_iter().collect::<Vec<_>>().join("\n");
        text.push('\n');
        let temp = seen.with_file_name(format!(".feeds-pushed.{}.tmp", std::process::id()));
        std::fs::write(&temp, text)?;
        std::fs::rename(&temp, seen)?;
        Ok((fresh, known.is_some(), questions))
    });
    let (fresh, pushing, questions) = match claimed {
        Ok(claimed) => claimed,
        Err(err) => {
            tracing::warn!(error = %err, "feed: couldn't record the cards seen; no card push");
            return Vec::new();
        }
    };
    questions_asked(dir, &questions, now);
    if !pushing {
        return Vec::new();
    }
    let new: Vec<NewCard> = fresh
        .iter()
        .filter_map(|info| {
            let card = waiting(info, now)?;
            let text = |value: &Option<serde_json::Value>| {
                value
                    .as_ref()
                    .and_then(|value| value.as_str())
                    .map(str::to_owned)
            };
            Some(NewCard {
                source: info.source.clone(),
                id: info.id.clone(),
                body: text(&card.summary)
                    .or_else(|| text(&card.body))
                    .unwrap_or_default(),
                title: card.title,
                urgent: card.urgent == Some(serde_json::Value::Bool(true)),
                generation: info
                    .question
                    .as_ref()
                    .map(|question| question.generation.clone()),
                overdue_answer: None,
            })
        })
        .collect();
    new
}

/// The questions (a source's folder, the id, the generation) this server found recorded on
/// their timelines: none is looked at again.
// ponytail: a few hundred bytes a question for as long as the server runs.
static QUESTIONS_RECORDED: std::sync::Mutex<std::collections::BTreeSet<(PathBuf, String, String)>> =
    std::sync::Mutex::new(std::collections::BTreeSet::new());

/// Records on its thread each question listed (`(source, id, generation)`) its timeline has
/// not got, as its card stands under the lock: on every look, whichever herdr pushed it. A
/// question is looked at again on each look until its timeline has it.
fn questions_asked(dir: &Path, questions: &[(String, String, String)], now: OffsetDateTime) {
    for (source, id, generation) in questions {
        let source_dir = dir.join(source);
        let key = (source_dir.clone(), id.clone(), generation.clone());
        if QUESTIONS_RECORDED
            .lock()
            .is_ok_and(|recorded| recorded.contains(&key))
        {
            continue;
        }
        let recorded = thread::touch(&source_dir, id, now, |log, _| {
            Ok(log.timeline.newest_of(generation).is_some())
        });
        match recorded {
            Ok(true) => {
                if let Ok(mut recorded) = QUESTIONS_RECORDED.lock() {
                    recorded.insert(key);
                }
            }
            Ok(false) => {}
            Err(err) => tracing::warn!(error = %err, "feed: couldn't record a question asked"),
        }
    }
}

/// What `new_cards` records for a card: `<source>/<id>`, then `/<generation>` when the card
/// has one that is not its id, so a question asked again under the same id with a new
/// `receipt_generation` is new. No name holds a `/`, so no two questions share a key.
/// herdr's own cards use their id as generation and keep the key they always had.
fn push_key(info: &FeedCardInfo) -> String {
    match &info.question {
        Some(question) if question.generation != info.id => {
            format!("{}/{}/{}", info.source, info.id, question.generation)
        }
        _ => format!("{}/{}", info.source, info.id),
    }
}

fn with_lock<T>(path: &Path, operation: impl FnOnce() -> std::io::Result<T>) -> std::io::Result<T> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = open_lock(path, true)?;
    lock.lock()?;
    operation()
}

/// `feed.act`, answered on the API connection thread so a slow handler never holds up
/// the app loop.
pub(crate) fn act_response(request_id: String, params: &FeedActParams) -> String {
    match act(
        &feeds_dir(),
        params,
        HANDLER_TIMEOUT,
        OffsetDateTime::now_utc(),
    ) {
        Ok(output) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedAct { output },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.act response serializes")
}

/// `feed.mark` and `feed.pending`, answered on the API connection thread like `feed.act`:
/// they read and write files, which the app loop should not wait for.
pub(crate) fn mark_response(request_id: String, params: &FeedMarkParams) -> String {
    match mark(&feeds_dir(), params) {
        Ok(()) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedMarked {},
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.mark response serializes")
}

pub(crate) fn pending_response(request_id: String) -> String {
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result: ResponseResult::FeedPending {
            pending: pending_count(&feeds_dir(), OffsetDateTime::now_utc()),
        },
    })
    .expect("feed.pending response serializes")
}

/// `feed.image`: a chunk of an image a card lists ([`images`]).
pub(crate) fn image_response(request_id: String, params: &FeedImageParams) -> String {
    match images::chunk(
        &feeds_dir(),
        &params.source,
        &params.id,
        &params.sha256,
        params.offset,
    ) {
        Ok((mime, size, bytes)) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedImage {
                sha256: params.sha256.clone(),
                mime: mime.to_owned(),
                size,
                offset: params.offset,
                data_base64: base64::Engine::encode(
                    &base64::engine::general_purpose::STANDARD,
                    bytes,
                ),
            },
        })
        .expect("feed.image response serializes"),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        })
        .expect("feed.image error serializes"),
    }
}

/// Takes the staged uploads a `feed.ask_images` names ([`images::claim`]).
pub(crate) fn claim_images(
    source: &str,
    uploads: &[crate::api::schema::FeedImageUpload],
) -> Result<PendingImages, ErrorBody> {
    images::claim(&feeds_dir(), source, uploads)
}

pub(crate) const MAX_CARD_IMAGES: usize = images::MAX_IMAGES;

pub(crate) fn reply_response(request_id: String, params: &FeedReplyParams) -> String {
    match receipts::lookup(
        &feeds_dir(),
        &params.source,
        &params.id,
        params.generation.as_deref(),
    ) {
        Ok(reply) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedReply { reply },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.reply response serializes")
}

pub(crate) fn receipt_response(request_id: String, params: &FeedReceiptParams) -> String {
    match record_receipt(
        &feeds_dir(),
        &params.card,
        &params.answer,
        params.status,
        &params.text,
        &params.by,
        OffsetDateTime::now_utc(),
    ) {
        Ok(receipt) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedReceipt {
                card: params.card.clone(),
                answer: params.answer.clone(),
                receipt,
            },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.receipt response serializes")
}

/// `feed.recover` on the server that owns the answer (see [`receipts::recover`]).
pub(crate) fn recover_wake(
    dir: &Path,
    params: &FeedRecoverParams,
    now: OffsetDateTime,
) -> Result<(FeedWake, Option<String>), ErrorBody> {
    receipts::recover(dir, &params.card, &params.answer, HANDLER_TIMEOUT, now)
}

pub(crate) fn recover_response(request_id: String, params: &FeedRecoverParams) -> String {
    match recover_wake(&feeds_dir(), params, OffsetDateTime::now_utc()) {
        Ok((wake, output)) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedRecovered {
                card: params.card.clone(),
                answer: params.answer.clone(),
                wake,
                output,
            },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.recover response serializes")
}

fn respond(request_id: String, result: Result<ResponseResult, ErrorBody>) -> String {
    match result {
        Ok(result) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result,
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed response serializes")
}

/// `feed.trace`, on the Feed server ([`work::trace`]).
pub(crate) fn trace_response(request_id: String, params: &FeedTraceParams) -> String {
    respond(
        request_id,
        trace_step(&feeds_dir(), params, OffsetDateTime::now_utc())
            .map(|(event, duplicate)| ResponseResult::FeedTraced { event, duplicate }),
    )
}

/// `feed.thread` ([`thread_of`]).
pub(crate) fn thread_response(request_id: String, params: &FeedThreadParams) -> String {
    respond(
        request_id,
        thread_of(
            &feeds_dir(),
            &params.source,
            &params.id,
            OffsetDateTime::now_utc(),
        )
        .map(|thread| ResponseResult::FeedThread {
            thread: Box::new(thread),
        }),
    )
}

/// `feed.list` ([`list`]).
pub(crate) fn list_response(request_id: String) -> String {
    respond(
        request_id,
        Ok(ResponseResult::FeedList {
            cards: list(&feeds_dir(), OffsetDateTime::now_utc()),
        }),
    )
}

/// `feed.order` ([`work::order`]).
pub(crate) fn order_response(request_id: String, params: &FeedOrderParams) -> String {
    respond(
        request_id,
        order_cards(
            &feeds_dir(),
            &params.source,
            &params.order,
            OffsetDateTime::now_utc(),
        )
        .map(|order_at| ResponseResult::FeedOrdered {
            source: params.source.clone(),
            order_at,
        }),
    )
}

pub(crate) fn ask_wait_response(request_id: String, params: FeedAskWaitParams) -> String {
    let source = params.source.unwrap_or_else(|| "agents".to_owned());
    match ask_with_images(
        &feeds_dir(),
        &source,
        params.card,
        None,
        OffsetDateTime::now_utc(),
        true,
        params.pending_images,
    ) {
        Ok(id) => serde_json::to_string(&SuccessResponse {
            id: request_id,
            result: ResponseResult::FeedAsked { source, id },
        }),
        Err(error) => serde_json::to_string(&ErrorResponse {
            id: request_id,
            error,
        }),
    }
    .expect("feed.ask_wait response serializes")
}

/// `feed.ask`: writes `card` as `<source>/<id>.json` for the owner to answer, stamped
/// with `date` (when it has none), `asker`, the pane the answer goes back to, and
/// `receipt_generation`, which herdr mints so an answer binds to this question alone.
/// Returns the new id. The card must ask something: `actions` (each with an `id` and a
/// `label`) or `input`. A source in receipt mode types into no pane: it takes only
/// blocking questions (`wait`), whose asker reads the answer with `feed.reply`. Any other
/// question is written with `receipt_mode: false`, so a source switched to receipt mode
/// while it is open still answers it the way it was asked.
#[cfg(test)]
pub(crate) fn ask(
    dir: &Path,
    source: &str,
    card: serde_json::Value,
    asker: Option<serde_json::Value>,
    now: OffsetDateTime,
) -> Result<String, ErrorBody> {
    ask_with_mode(dir, source, card, asker, now, false)
}

#[cfg(test)]
pub(crate) fn ask_with_mode(
    dir: &Path,
    source: &str,
    card: serde_json::Value,
    asker: Option<serde_json::Value>,
    now: OffsetDateTime,
    wait: bool,
) -> Result<String, ErrorBody> {
    ask_with_images(dir, source, card, asker, now, wait, None)
}

/// [`ask_with_mode`] with the images `feed.ask_images` took ([`images::claim`]): they go to
/// the question's own folder as its card is written, or are removed when it is not.
pub(crate) fn ask_with_images(
    dir: &Path,
    source: &str,
    card: serde_json::Value,
    asker: Option<serde_json::Value>,
    now: OffsetDateTime,
    wait: bool,
    images: Option<PendingImages>,
) -> Result<String, ErrorBody> {
    let asked = ask_inner(dir, source, card, asker, now, wait, images.as_ref());
    if asked.is_err() {
        if let Some(images) = &images {
            images.discard();
        }
    }
    asked
}

fn ask_inner(
    dir: &Path,
    source: &str,
    mut card: serde_json::Value,
    asker: Option<serde_json::Value>,
    now: OffsetDateTime,
    wait: bool,
    images: Option<&PendingImages>,
) -> Result<String, ErrorBody> {
    if !is_name(source) {
        return Err(error("invalid_params", "source must be a plain file name"));
    }
    if !wait && receipts::mode_enabled(&dir.join(source)) {
        return Err(error(
            "feed_wait_required",
            "this source is in receipt mode: ask with --wait, which returns the answer and its token",
        ));
    }
    check_question(&card)?;
    let Some(object) = card.as_object_mut() else {
        return Err(error("invalid_params", "card must be a JSON object"));
    };
    object.remove("outcome");
    object
        .entry("date")
        .or_insert_with(|| serde_json::json!(stamp(now)));
    match asker.filter(|_| !wait) {
        Some(asker) => object.insert("asker".into(), asker),
        None => object.remove("asker"),
    };
    if wait {
        object.remove("receipt_mode");
    } else {
        object.insert("receipt_mode".into(), serde_json::json!(false));
    }
    let id = crate::persist::gram::new_id().replacen("gram-", "ask-", 1);
    object.insert("receipt_generation".into(), serde_json::json!(id));
    // An ask with images lists what `feed.ask_images` took, in place of any the card
    // brought; an ask without is written as it always was.
    if let Some(images) = images {
        object.insert(
            "images".into(),
            serde_json::Value::Array(images.entries.clone()),
        );
    }
    let bytes = serde_json::to_vec_pretty(&card).expect("card serializes");
    if bytes.len() as u64 > CARD_MAX_BYTES {
        return Err(error("invalid_params", "card is larger than 256 KiB"));
    }
    let source_dir = dir.join(source);
    // On a file system that takes a name in any case, the folder of another spelling is not
    // this source's: its answers are read under exactly this one ([`exact_source`]).
    if source_dir.exists() && exact_source(dir, source)?.is_none() {
        return Err(error(
            "invalid_params",
            "a source of that name is there under another spelling",
        ));
    }
    std::fs::create_dir_all(&source_dir)
        .map_err(|create| error("feed_write_failed", create.to_string()))?;
    let questions = if wait {
        receipts::create_waiting_dir(&source_dir)
            .map_err(|create| error("feed_write_failed", create.to_string()))?
    } else {
        source_dir.clone()
    };
    if let Some(images) = images {
        images::attach(&source_dir, &id, images)
            .map_err(|attach| error("feed_write_failed", attach.to_string()))?;
    }
    let written = write_once(&questions.join(format!("{id}.json")), &bytes);
    if written.is_err() && images.is_some() {
        images::detach(&source_dir, &id);
    }
    written?;
    Ok(id)
}

/// Checks that `card` is a question herdr can write: an object with a title that asks
/// something (actions, each with an id and a label, and/or input), and a valid `expires`.
fn check_question(card: &serde_json::Value) -> Result<(), ErrorBody> {
    let checked: Card = serde_json::from_value(card.clone())
        .map_err(|parse| error("invalid_params", format!("card: {parse}")))?;
    if !card.is_object() {
        return Err(error("invalid_params", "card must be a JSON object"));
    }
    if checked.title.trim().is_empty() {
        return Err(error("invalid_params", "card needs a title"));
    }
    if checked.actions.is_empty() && checked.input.is_none() {
        return Err(error(
            "invalid_params",
            "card must ask something: actions, input, or both",
        ));
    }
    if checked
        .actions
        .iter()
        .any(|action| action.id.trim().is_empty() || action.label.trim().is_empty())
    {
        return Err(error(
            "invalid_params",
            "every action needs an id and a label",
        ));
    }
    if let Some(expires) = &checked.expires {
        OffsetDateTime::parse(expires, &Rfc3339)
            .map_err(|parse| error("invalid_params", format!("expires: {parse}")))?;
    }
    Ok(())
}

/// What `feed.act` checks of a card; the app reads the rest.
#[derive(Deserialize)]
struct Card {
    #[serde(default)]
    title: String,
    #[serde(default)]
    actions: Vec<CardAction>,
    /// The text field's placeholder: present when the card takes text.
    #[serde(default)]
    input: Option<String>,
    #[serde(default)]
    expires: Option<String>,
    /// Set by the card's script once it settled the question some other way.
    #[serde(default)]
    outcome: Option<serde_json::Value>,
    /// Set by `feed.ask`: the agent waiting for the answer.
    #[serde(default)]
    asker: Option<Asker>,
    /// `false` (set by `feed.ask` without `--wait`): the question was posted to be
    /// answered with a reply file or a pane prompt, whatever its source's marker says now.
    /// Loose type: anything but `false` leaves it to the marker.
    #[serde(default)]
    receipt_mode: Option<serde_json::Value>,
    /// Names one question under a reused id in receipt mode. Loose type, so a card that
    /// writes something else here still parses (and has no valid generation).
    #[serde(default)]
    receipt_generation: Option<serde_json::Value>,
    /// What a new card's push says under the title: `summary`, else `body`. Loose
    /// types, so a card that writes something else here still parses.
    #[serde(default)]
    summary: Option<serde_json::Value>,
    #[serde(default)]
    body: Option<serde_json::Value>,
    /// `true` makes the new card's push Time Sensitive.
    #[serde(default)]
    urgent: Option<serde_json::Value>,
}

impl Card {
    /// Whether the card was posted to be answered the old way: `receipt_mode: false`, or
    /// an asking pane (receipt mode never writes one; an older herdr wrote no mode).
    fn posted_without_receipts(&self) -> bool {
        self.receipt_mode == Some(serde_json::Value::Bool(false)) || self.asker.is_some()
    }

    /// The card's receipt generation, when it is a plain identifier.
    fn generation(&self) -> Option<&str> {
        self.receipt_generation
            .as_ref()?
            .as_str()
            .filter(|generation| is_name(generation))
    }

    fn expired(&self, now: OffsetDateTime) -> bool {
        self.expires_at().is_some_and(|expires| now >= expires)
    }

    /// When it expires, when it says so.
    fn expires_at(&self) -> Option<OffsetDateTime> {
        OffsetDateTime::parse(self.expires.as_deref()?, &Rfc3339).ok()
    }
}

#[derive(Deserialize)]
struct CardAction {
    id: String,
    #[serde(default)]
    label: String,
}

#[derive(Deserialize)]
struct Asker {
    session: String,
    pane_id: String,
    #[serde(default)]
    agent: String,
}

impl Asker {
    fn name(&self) -> &str {
        if self.agent.is_empty() {
            &self.pane_id
        } else {
            &self.agent
        }
    }
}

/// Checks the answer against the card, writes `<id>.reply.json` once, then runs
/// `<source>/on-reply <card path>` with the reply on stdin, or delivers a pane prompt.
/// In receipt mode (the source's `.receipt-mode`, or a blocking question) the answer is
/// a record bound to the card's `receipt_generation`, which the app must send: no reply
/// file, no pane prompt, and `on-reply` is woken until it takes it (see [`receipts`]).
/// Waking is never a receipt. A card posted without receipts keeps the old way.
fn act(
    dir: &Path,
    params: &FeedActParams,
    timeout: Duration,
    now: OffsetDateTime,
) -> Result<Option<String>, ErrorBody> {
    // Its question's expiry counts from here, whatever cleanup and locks take after.
    let started = std::time::Instant::now();
    if !is_name(&params.source) || !is_name(&params.id) || params.id.ends_with(".reply") {
        return Err(error(
            "invalid_params",
            "source and id must be plain file names",
        ));
    }
    let Some(source_dir) = exact_source(dir, &params.source)? else {
        return Err(error(
            "feed_card_not_found",
            format!("{}/{}: no such source", params.source, params.id),
        ));
    };
    let blocking_path = receipts::waiting_dir(&source_dir).join(format!("{}.json", params.id));
    let blocking = blocking_path.is_file();
    let card_path = if blocking {
        blocking_path
    } else {
        source_dir.join(format!("{}.json", params.id))
    };
    let text = read_capped(&card_path).map_err(|message| {
        error(
            "feed_card_not_found",
            format!("{}/{}: {message}", params.source, params.id),
        )
    })?;
    let card: Card = serde_json::from_str(&text)
        .map_err(|parse| error("feed_card_invalid", parse.to_string()))?;
    if let Some(shown) = &params.generation {
        if card.generation() != Some(shown.as_str()) {
            return Err(error(
                "feed_card_changed",
                "the card was asked again since it was shown; answer the question it asks now",
            ));
        }
    }
    let card_text = text;
    let text = params
        .text
        .as_deref()
        .map(str::trim)
        .filter(|text| !text.is_empty());
    match &params.action {
        Some(action) if !card.actions.iter().any(|offered| &offered.id == action) => {
            return Err(error(
                "feed_invalid_action",
                format!("the card has no action {action:?}"),
            ));
        }
        None if text.is_none() => {
            return Err(error("invalid_params", "an action or text is required"));
        }
        _ => {}
    }
    let handler = source_dir.join("on-reply");
    if text.is_some() && card.input.is_none() {
        if card.actions.is_empty() {
            return Err(error("invalid_params", "the card takes no text"));
        }
        // The owner may answer a card that offered only choices in their own words: an
        // asking agent reads them, and so does a script that reads the reply file. A
        // handler was written for the choices alone; it would report success and the
        // words would be lost.
        if !blocking && is_executable(&handler) {
            return Err(error(
                "invalid_params",
                "this card is answered by a script that takes only its choices",
            ));
        }
    }
    if let Some(expires) = &card.expires {
        let expires = OffsetDateTime::parse(expires, &Rfc3339)
            .map_err(|parse| error("feed_card_invalid", format!("expires: {parse}")))?;
        if now >= expires {
            return Err(error("feed_expired", "the card has expired"));
        }
    }

    let answer = answer_id(now);
    if blocking || (!card.posted_without_receipts() && receipts::mode_enabled(&source_dir)) {
        let Some(generation) = card.generation() else {
            return Err(error("feed_card_invalid", receipts::MISSING_GENERATION));
        };
        if params.generation.is_none() {
            return Err(error(
                "invalid_params",
                "this card's source is in receipt mode: send the generation the card was shown with",
            ));
        }
        let reply = serde_json::to_vec(&serde_json::json!({
            "source": params.source,
            "id": params.id,
            "action": params.action,
            "text": text,
            "at": stamp(now),
            "answer": answer,
            "receipt_required": true,
            "receipt_generation": generation,
        }))
        .expect("reply serializes");
        if reply.len() as u64 > CARD_MAX_BYTES {
            return Err(error("invalid_params", "the reply is larger than 256 KiB"));
        }
        return receipts::answer(
            &source_dir,
            receipts::NewAnswer {
                card_path: &card_path,
                id: &params.id,
                card: &card_text,
                generation,
                answer: &answer,
                reply: &reply,
                question: blocking,
                // A blocking ask's asker reads the answer with `feed.reply`: nothing to wake.
                wake: !blocking && is_executable(&handler),
                started,
            },
            now,
            timeout,
        );
    }

    let reply = serde_json::to_vec(&serde_json::json!({
        "action": params.action,
        "text": text,
        "at": stamp(now),
        "answer": answer,
    }))
    .expect("reply serializes");
    // Every reader reads a reply up to this, so none is written larger.
    if reply.len() as u64 > REPLY_MAX_BYTES {
        return Err(error("invalid_params", "the reply is larger than 16 MiB"));
    }
    // The answer is recorded either way; without what herdr keeps, the card only leaves the
    // Feed when its script removes it, as it did before.
    let mut kept = Kept::stage(dir, params, &answer, card_text.as_bytes(), &reply, now)
        .inspect_err(|err| tracing::warn!(error = %err, "feed: couldn't keep the answered card"))
        .ok();
    let reply_path = source_dir.join(format!("{}{REPLY_SUFFIX}", params.id));
    let value = serde_json::from_str::<serde_json::Value>(&card_text).ok();
    let card_written = std::fs::metadata(&card_path)
        .and_then(|meta| meta.modified())
        .map_or(now, OffsetDateTime::from);
    let handled = is_executable(&handler);
    // Written ahead, under the timeline lock, once what the files say happened is recorded:
    // the question as the owner saw it, then the answer pending, then the reply. The answer
    // stands once the reply (or what herdr keeps of it) is there; with a handler, once the
    // handler took it, and meanwhile its step waits on a lock of its own.
    let pending = trace::Pending {
        observe: std::iter::once(trace::Observed::file(&source_dir, &reply_path, &reply))
            .chain(
                kept.as_ref()
                    .map(|kept| trace::Observed::file(&source_dir, &kept.reply, &reply)),
            )
            .collect(),
        inflight: handled,
    };
    let question = receipts::Question {
        card_path: &card_path,
        card: &card_text,
        value: value.as_ref(),
        written: card_written,
        id: &params.id,
        generation: card.generation(),
        beside: true,
        started,
    };
    let logged = receipts::answering(&source_dir, &question, false, now, |log, _, deadline| {
        let text = thread::answer_text(value.as_ref(), &String::from_utf8_lossy(&reply));
        // A question with no generation is asked, as the owner saw it, with its answer, and
        // the answer goes on that round.
        let asked = card.generation().is_none().then(|| {
            let by = thread::asked_by(value.as_ref(), &params.source);
            trace::steps::asked(None, Some(&answer), &by, &card.title, card_written, false)
        });
        let answered = trace::steps::answered(card.generation(), &answer, &text, now, false, false);
        let mut prepared: Vec<trace::Prepared> = Vec::new();
        let mut held: Vec<std::fs::File> = Vec::new();
        for (step, asks) in asked
            .into_iter()
            .map(|step| (step, true))
            .chain([(answered, false)])
        {
            if handled {
                held.push(log.hold(log.next_seq())?);
            }
            let target = match (asks, prepared.first()) {
                (true, _) => trace::Target::NewRound,
                (false, Some(asked)) => trace::Target::Round(asked.segment),
                (false, None) => log.answer_target(card.generation(), &answer),
            };
            match log.prepare(step, target, pending.clone(), now) {
                Ok(step) => prepared.push(step),
                Err(refused) => {
                    for step in prepared {
                        log.abort(step);
                    }
                    return Ok(Err(refused));
                }
            }
        }
        // Unexpired as it is published ([`receipts::Deadline`]).
        if let Err(refused) = deadline
            .check()
            .and_then(|()| write_once(&reply_path, &reply))
        {
            for step in prepared {
                log.abort(step);
            }
            return Ok(Err(refused));
        }
        if let Some(unpublished) = kept.take_if(|kept| kept.publish().is_err()) {
            tracing::warn!("feed: couldn't keep the answered card");
            unpublished.discard();
        }
        if !handled {
            for step in &prepared {
                log.commit(*step);
            }
        }
        Ok(Ok((prepared, held)))
    });
    let (prepared, held) = match logged {
        Ok(logged) => logged,
        Err(refused) => {
            if let Some(kept) = &kept {
                kept.discard();
            }
            return Err(refused);
        }
    };

    if handled {
        let handled = run_handler(&handler, &card_path, &reply, timeout);
        if handled.is_err() {
            // What was kept goes first, so it is never listed beside a card open again.
            if let Some(kept) = &kept {
                kept.discard();
            }
            let _ = std::fs::remove_file(&reply_path);
        }
        // Gone with the handler's refusal, the reply and what was kept: the next look
        // aborts the answer if this can't.
        let finished = trace::locked(&source_dir, &params.id, |log| {
            for step in &prepared {
                if handled.is_ok() {
                    log.commit(*step);
                } else {
                    log.abort(*step);
                }
            }
            Ok(())
        });
        if let Err(err) = finished {
            tracing::warn!(error = %err, "feed: couldn't finish an answer's step");
        }
        drop(held);
        return handled.map_err(|why| error("feed_handler_failed", why));
    }
    let Some(asker) = &card.asker else {
        return Ok(None);
    };
    let prompt = card_prompt(
        &params.source,
        &params.id,
        &card,
        params.action.as_deref(),
        text,
    );
    match deliver(asker, &prompt, timeout) {
        Ok(()) => Ok(Some(format!("Sent to {}", asker.name()))),
        // The answer stays: the card is closed with why, rather than left asking.
        Err(why) => {
            let outcome = format!("Not delivered: {} {why}", asker.name());
            let _ = set_outcome(&card_path, &outcome);
            Ok(Some(outcome))
        }
    }
}

/// The prompt an asking pane gets for the owner's answer to `card`: the label of the
/// action picked, or that none was, and the owner's words.
fn card_prompt(
    source: &str,
    id: &str,
    card: &Card,
    action: Option<&str>,
    text: Option<&str>,
) -> String {
    let label = action.map(|action| {
        card.actions
            .iter()
            .find(|offered| offered.id == action)
            .map_or(action, |offered| offered.label.as_str())
    });
    // Words alone, on a card that offered choices: the owner picked none of them.
    let label = label.or((!card.actions.is_empty()).then_some("none of the choices you offered"));
    answer_prompt(source, id, &card.title, label, text)
}

/// The prompt the asking agent gets: which card, and what the owner chose and wrote.
fn answer_prompt(
    source: &str,
    id: &str,
    title: &str,
    label: Option<&str>,
    text: Option<&str>,
) -> String {
    let mut prompt =
        format!("[HerdrUp] The owner answered your question {source}/{id} \"{title}\":");
    if let Some(label) = label {
        prompt.push_str(&format!(" {label}."));
    }
    if let Some(text) = text {
        prompt.push_str(&format!(" They wrote: \"{text}\""));
    }
    prompt
}

/// Submits `prompt` to the asking pane with `herdr --session <session> agent prompt`:
/// a CLI call rather than in-process, since the asker may be in another session's daemon.
fn deliver(asker: &Asker, prompt: &str, timeout: Duration) -> Result<(), String> {
    let exe = std::env::current_exe().map_err(|exe| format!("couldn't be reached ({exe})"))?;
    let mut child = Command::new(exe)
        .args([
            "--session",
            &asker.session,
            "agent",
            "prompt",
            &asker.pane_id,
            prompt,
        ])
        // The daemon's own socket must not override `--session`.
        .env_remove("HERDR_SOCKET_PATH")
        .env_remove("HERDR_SESSION")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|spawn| format!("couldn't be reached ({spawn})"))?;
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err("didn't take the answer in time".into());
            }
            Err(wait) => return Err(format!("couldn't be reached ({wait})")),
        }
    };
    let stdout = stdout
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    let stderr = stderr
        .recv_timeout(Duration::from_secs(2))
        .unwrap_or_default();
    // The CLI prints an error response (and may still exit 0) when the pane is gone.
    let refused = [&stdout, &stderr].into_iter().find_map(|said| {
        serde_json::from_str::<serde_json::Value>(said)
            .ok()
            .and_then(|response| response["error"]["message"].as_str().map(str::to_owned))
    });
    if status.success() && refused.is_none() {
        return Ok(());
    }
    let said = refused.unwrap_or_else(|| [stdout.trim(), stderr.trim()].join(" "));
    Err(format!("couldn't be reached ({})", tail(said.trim())))
}

/// Records `outcome` in the card herdr wrote (`feed.ask`), atomically.
fn set_outcome(card_path: &Path, outcome: &str) -> std::io::Result<()> {
    let bytes = try_read_capped(card_path, CARD_MAX_BYTES)?
        .ok_or_else(|| std::io::Error::from(std::io::ErrorKind::NotFound))?;
    let mut card: serde_json::Value = serde_json::from_slice(&bytes)?;
    if let Some(object) = card.as_object_mut() {
        object.insert("outcome".into(), serde_json::json!(outcome));
    }
    let name = card_path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("card");
    let temp = card_path.with_file_name(format!(".{name}.{}.tmp", std::process::id()));
    std::fs::write(&temp, serde_json::to_vec_pretty(&card)?)?;
    std::fs::rename(&temp, card_path)
}

/// Whole seconds: every ISO 8601 reader takes them.
fn stamp(now: OffsetDateTime) -> String {
    now.replace_nanosecond(0)
        .unwrap_or(now)
        .format(&Rfc3339)
        .unwrap_or_default()
}

/// Writes `bytes` to `path` only if nothing is there yet, atomically: a temp file is
/// hard-linked into place, which fails when `path` exists. A double tap can't answer
/// twice, and a script never reads half a reply.
fn write_once(path: &Path, bytes: &[u8]) -> Result<(), ErrorBody> {
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("reply");
    let nanos = SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |since| since.as_nanos());
    let temp = path.with_file_name(format!(".{name}.{}.{nanos}.tmp", std::process::id()));
    std::fs::write(&temp, bytes).map_err(|write| error("feed_write_failed", write.to_string()))?;
    let linked = std::fs::hard_link(&temp, path);
    let _ = std::fs::remove_file(&temp);
    match linked {
        Ok(()) => Ok(()),
        Err(link) if link.kind() == std::io::ErrorKind::AlreadyExists => Err(error(
            "feed_already_answered",
            "this card was already answered",
        )),
        Err(link) => Err(error("feed_write_failed", link.to_string())),
    }
}

/// Runs `handler <card>` with `reply` on stdin and stops it after `timeout`. The
/// deadline covers writing stdin too: it is written on its own thread, so a handler that
/// never reads a large reply can't hold the caller.
fn run_handler(
    handler: &Path,
    card: &Path,
    reply: &[u8],
    timeout: Duration,
) -> Result<Option<String>, String> {
    let mut child = Command::new(handler)
        .arg(card)
        .current_dir(handler.parent().unwrap_or(Path::new("/")))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|spawn| format!("on-reply didn't start: {spawn}"))?;
    if let Some(mut stdin) = child.stdin.take() {
        let reply = reply.to_vec();
        // Ends when the handler reads it all, exits or is stopped.
        std::thread::spawn(move || {
            let _ = stdin.write_all(&reply);
        });
    }
    let stdout = drain(child.stdout.take());
    let stderr = drain(child.stderr.take());
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => std::thread::sleep(Duration::from_millis(50)),
            Ok(None) => {
                let _ = child.kill();
                let _ = child.wait();
                return Err(format!(
                    "on-reply ran longer than {} s and was stopped",
                    timeout.as_secs()
                ));
            }
            Err(wait) => return Err(wait.to_string()),
        }
    };
    // Something the handler left running in the background may still hold its pipes.
    let collect = |pipe: mpsc::Receiver<String>| {
        pipe.recv_timeout(Duration::from_secs(2))
            .unwrap_or_default()
    };
    let (stdout, stderr) = (collect(stdout), collect(stderr));
    if status.success() {
        let output = tail(&stdout);
        return Ok((!output.is_empty()).then_some(output));
    }
    let said = if stderr.trim().is_empty() {
        &stdout
    } else {
        &stderr
    };
    Err(format!("on-reply failed ({status}): {}", tail(said)))
}

/// Reads a pipe to its end (at most 1 MiB) on its own thread, so a chatty handler never
/// blocks on a full pipe while we wait for it.
fn drain(pipe: Option<impl Read + Send + 'static>) -> mpsc::Receiver<String> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut bytes = Vec::new();
        if let Some(pipe) = pipe {
            let _ = pipe.take(1024 * 1024).read_to_end(&mut bytes);
        }
        let _ = tx.send(String::from_utf8_lossy(&bytes).into_owned());
    });
    rx
}

fn tail(text: &str) -> String {
    let text = text.trim();
    let count = text.chars().count();
    if count <= OUTPUT_MAX_CHARS {
        return text.to_owned();
    }
    format!(
        "…{}",
        text.chars()
            .skip(count - OUTPUT_MAX_CHARS)
            .collect::<String>()
    )
}

#[cfg(unix)]
fn is_executable(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .is_ok_and(|meta| meta.is_file() && meta.permissions().mode() & 0o111 != 0)
}

#[cfg(not(unix))]
fn is_executable(path: &Path) -> bool {
    path.is_file()
}

/// A plain file name: not empty, not hidden, no separators.
fn is_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 128
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
}

/// A card id as `feed.list` lists it: the visible name of a file (how long one may be is
/// the file system's to say, by its own rules).
fn is_card_name(name: &str) -> bool {
    is_source_name(name)
}

/// A source as `feed.list` lists it: a visible folder name (a backslash is a separator only
/// on Windows). How long one may be is the file system's to say.
fn is_source_name(name: &str) -> bool {
    !name.is_empty()
        && !name.starts_with('.')
        && !name.contains(['/', '\0'])
        && (!cfg!(windows) || !name.contains('\\'))
}

/// Visible entry names of `dir`, sorted; none when it can't be read.
fn names(dir: &Path) -> Vec<String> {
    try_names(dir).unwrap_or_default()
}

/// Visible entry names of `dir`, sorted; none when it is not there, an error when it can't
/// be listed whole. What decides from a folder's names (history, binding, retention) lists
/// it this way, so nothing is decided on part of it.
fn try_names(dir: &Path) -> std::io::Result<Vec<String>> {
    let read_dir = match std::fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut names = Vec::new();
    for entry in read_dir {
        if let Ok(name) = entry?.file_name().into_string() {
            if !name.starts_with('.') {
                names.push(name);
            }
        }
    }
    names.sort();
    Ok(names)
}

/// Reads the file at `path` whole: none when it is not there, an error when it can't be
/// told.
fn try_read(path: &Path) -> std::io::Result<Option<Vec<u8>>> {
    try_read_capped(path, STATE_MAX_BYTES)
}

/// [`try_read_capped`] as text: one that is not UTF-8 is not one.
fn try_read_text(path: &Path, max: u64) -> std::io::Result<Option<String>> {
    try_read_capped(path, max)?
        .map(|bytes| {
            String::from_utf8(bytes)
                .map_err(|err| std::io::Error::new(std::io::ErrorKind::InvalidData, err))
        })
        .transpose()
}

/// Opens the lock file at `path` (made when `create`) to write, as [`read_regular`] reads:
/// never waiting to open it, and only when it is a regular file.
fn open_lock(path: &Path, create: bool) -> std::io::Result<std::fs::File> {
    let mut options = std::fs::OpenOptions::new();
    options.create(create).truncate(false).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600).custom_flags(libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a regular file",
        ));
    }
    Ok(file)
}

/// Reads the regular file at `path`, at most `max` bytes of it, with what the file it read
/// says of itself: none when it is not there; an [`std::io::ErrorKind::InvalidData`]
/// error when it is there but not a regular file or larger (it is looked at before it is
/// opened, and opened without waiting: opening a pipe would wait for a writer); the error
/// when it can't be read.
fn read_regular(path: &Path, max: u64) -> std::io::Result<Option<(Vec<u8>, std::fs::Metadata)>> {
    use std::io::Read as _;
    let not_one = || {
        std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "not a regular file within its size",
        )
    };
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() || meta.len() > max => return Err(not_one()),
        Ok(_) => {}
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    }
    let mut options = std::fs::OpenOptions::new();
    options.read(true);
    // Swapped for a pipe since it was looked at: still not waited on.
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::custom_flags(&mut options, libc::O_NONBLOCK);
    let file = match options.open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let meta = file.metadata()?;
    if !meta.is_file() || meta.len() > max {
        return Err(not_one());
    }
    let mut bytes = Vec::new();
    file.take(max + 1).read_to_end(&mut bytes)?;
    if bytes.len() as u64 > max {
        return Err(not_one());
    }
    Ok(Some((bytes, meta)))
}

/// [`read_regular`], the bytes alone.
fn try_read_capped(path: &Path, max: u64) -> std::io::Result<Option<Vec<u8>>> {
    Ok(read_regular(path, max)?.map(|(bytes, _)| bytes))
}

/// Whether `err` says a file is there but is not one to read ([`read_regular`]).
fn not_one(err: &std::io::Error) -> bool {
    err.kind() == std::io::ErrorKind::InvalidData
}

/// The folder of `source` under `dir` when it is there under exactly that name: on a file
/// system that takes a name in any case, another spelling of it is not it. An error when
/// that can't be told, never taken for its absence.
fn exact_source(dir: &Path, source: &str) -> Result<Option<PathBuf>, ErrorBody> {
    if !is_source_name(source) {
        return Ok(None);
    }
    let source_dir = dir.join(source);
    match named_exactly(&source_dir) {
        Ok(true) if source_dir.is_dir() => Ok(Some(source_dir)),
        Ok(_) => Ok(None),
        Err(err) => Err(error("feed_read_failed", err.to_string())),
    }
}

/// Whether the file at `path` is there under exactly that name, not another spelling of it
/// that a case-insensitive file system (on any platform) would open instead: by its
/// folder's entries, as `feed.list` finds cards. An error when the folder can't be listed.
fn named_exactly(path: &Path) -> std::io::Result<bool> {
    let (Some(parent), Some(name)) = (path.parent(), path.file_name()) else {
        return Ok(false);
    };
    let entries = match std::fs::read_dir(parent) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err),
    };
    for entry in entries {
        if entry?.file_name().as_os_str() == name {
            return Ok(true);
        }
    }
    Ok(false)
}

fn read_capped(path: &Path) -> Result<String, String> {
    match std::fs::metadata(path) {
        Ok(meta) if !meta.is_file() => Err("not a file".to_owned()),
        Ok(meta) if meta.len() > CARD_MAX_BYTES => {
            Err(format!("larger than {} KiB", CARD_MAX_BYTES / 1024))
        }
        Ok(_) => match try_read_text(path, CARD_MAX_BYTES) {
            Ok(Some(text)) => Ok(text),
            Ok(None) => Err("gone".to_owned()),
            Err(read) => Err(read.to_string()),
        },
        Err(missing) => Err(missing.to_string()),
    }
}

fn error(code: &str, message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        code: code.to_owned(),
        message: message.into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("herdr-feed-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn params(id: &str, action: Option<&str>, text: Option<&str>) -> FeedActParams {
        FeedActParams {
            source: "kg".to_owned(),
            id: id.to_owned(),
            generation: None,
            action: action.map(str::to_owned),
            text: text.map(str::to_owned),
        }
    }

    fn at(rfc3339: &str) -> OffsetDateTime {
        OffsetDateTime::parse(rfc3339, &Rfc3339).unwrap()
    }

    const NOW: &str = "2026-11-05T12:00:00Z";
    const CARD: &str = r#"{"title":"Add?","actions":[{"id":"add","label":"Add"},{"id":"skip","label":"Skip"}],"input":"Why?","expires":"2026-11-06T00:00:00Z"}"#;

    #[test]
    fn pending_counts_open_questions_only() {
        let dir = temp_dir("pending");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("open.json"), CARD).unwrap();
        std::fs::write(kg.join("answered.json"), CARD).unwrap();
        std::fs::write(kg.join("answered.reply.json"), r#"{"action":"add"}"#).unwrap();
        std::fs::write(kg.join("settled.json"), r#"{"input":"?","outcome":"done"}"#).unwrap();
        std::fs::write(kg.join("info.json"), r#"{"title":"just news"}"#).unwrap();
        std::fs::write(kg.join("text.json"), r#"{"input":"Why?"}"#).unwrap();
        assert_eq!(pending_count(&dir, at(NOW)), 2);
        assert_eq!(
            pending_count(&dir, at("2026-11-06T00:00:00Z")),
            1,
            "an expired card no longer waits"
        );
    }

    #[test]
    fn new_cards_are_new_ids_that_wait_once_and_a_first_look_pushes_no_backlog() {
        let dir = temp_dir("new-cards");
        let fleet = dir.join("fleet");
        std::fs::create_dir_all(&fleet).unwrap();
        let seen = dir.join("feeds-pushed");
        std::fs::write(fleet.join("old.json"), CARD).unwrap();
        assert_eq!(
            new_cards(&dir, &seen, at(NOW)),
            vec![],
            "the backlog is only recorded"
        );

        std::fs::write(
            fleet.join("q-1.json"),
            r#"{"title":"Ship?","summary":"PR 7 is green","input":"Say","urgent":true}"#,
        )
        .unwrap();
        std::fs::write(
            fleet.join("q-2.json"),
            r#"{"title":"Merge?","body":"b","actions":[{"id":"y","label":"Yes"}]}"#,
        )
        .unwrap();
        std::fs::write(fleet.join("digest.json"), r#"{"title":"news"}"#).unwrap();
        std::fs::write(fleet.join("done.json"), CARD).unwrap();
        std::fs::write(fleet.join("done.reply.json"), r#"{"action":"add"}"#).unwrap();
        let mut added = new_cards(&dir, &seen, at(NOW));
        added.sort_by(|a, b| a.id.cmp(&b.id));
        assert_eq!(
            added,
            vec![
                NewCard {
                    source: "fleet".into(),
                    id: "q-1".into(),
                    title: "Ship?".into(),
                    body: "PR 7 is green".into(),
                    urgent: true,
                    generation: None,
                    overdue_answer: None,
                },
                NewCard {
                    source: "fleet".into(),
                    id: "q-2".into(),
                    title: "Merge?".into(),
                    body: "b".into(),
                    urgent: false,
                    generation: None,
                    overdue_answer: None,
                },
            ],
            "info and answered cards never push"
        );

        // Re-published, edited, or turned into a question later: not new.
        std::fs::write(
            fleet.join("q-1.json"),
            r#"{"title":"Ship now?","input":"Say"}"#,
        )
        .unwrap();
        std::fs::write(fleet.join("digest.json"), r#"{"title":"news","input":"?"}"#).unwrap();
        assert_eq!(new_cards(&dir, &seen, at(NOW)), vec![]);
    }

    #[test]
    fn list_serves_cards_with_their_replies_newest_first() {
        let dir = temp_dir("list");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::create_dir_all(dir.join("oura")).unwrap();
        std::fs::write(kg.join("a.json"), CARD).unwrap();
        std::fs::write(kg.join("a.reply.json"), r#"{"action":"add"}"#).unwrap();
        std::fs::write(kg.join(".b.json.tmp"), "{").unwrap();
        std::fs::write(kg.join("on-reply"), "#!/bin/sh").unwrap();
        std::fs::write(dir.join("oura").join("night.json"), "{}").unwrap();
        std::fs::write(
            dir.join("oura").join("big.json"),
            vec![b' '; CARD_MAX_BYTES as usize + 1],
        )
        .unwrap();
        std::fs::write(dir.join("stray.json"), "{}").unwrap();
        let old = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000);
        std::fs::File::options()
            .write(true)
            .open(kg.join("a.json"))
            .unwrap()
            .set_modified(old)
            .unwrap();

        let cards = list(&dir, at(NOW));
        let keys: Vec<String> = cards
            .iter()
            .map(|card| format!("{}/{}", card.source, card.id))
            .collect();
        assert_eq!(keys, vec!["oura/big", "oura/night", "kg/a"]);
        assert_eq!(cards[0].error.as_deref(), Some("larger than 256 KiB"));
        assert_eq!(cards[1].card.as_deref(), Some("{}"));
        assert_eq!(cards[1].reply, None);
        assert_eq!(cards[2].reply.as_deref(), Some(r#"{"action":"add"}"#));
        assert!(list(&dir.join("missing"), at(NOW)).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_read_mark_is_served_to_every_lister_and_an_answered_card_is_read() {
        let dir = temp_dir("marks");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("news.json"), r#"{"title":"news"}"#).unwrap();
        std::fs::write(kg.join("more.json"), r#"{"title":"more"}"#).unwrap();
        std::fs::write(kg.join("asked.json"), CARD).unwrap();
        std::fs::write(kg.join("asked.reply.json"), r#"{"action":"add"}"#).unwrap();
        let read = |dir: &Path| -> Vec<String> {
            let mut read: Vec<String> = list(dir, at(NOW))
                .into_iter()
                .filter(|card| card.read)
                .map(|card| card.id)
                .collect();
            read.sort();
            read
        };
        let cards = |ids: &[&str], read: bool| FeedMarkParams {
            cards: ids
                .iter()
                .map(|id| crate::api::schema::FeedCardRef {
                    source: "kg".to_owned(),
                    id: (*id).to_owned(),
                    generation: None,
                })
                .collect(),
            read,
        };
        assert_eq!(read(&dir), vec!["asked"], "answered is read, unasked");

        mark(&dir, &cards(&["news", "more", "news"], true)).unwrap();
        assert_eq!(read(&dir), vec!["asked", "more", "news"]);
        mark(&dir, &cards(&["more", "gone"], false)).unwrap();
        assert_eq!(read(&dir), vec!["asked", "news"]);
        let kept = || std::fs::read_to_string(kg.join(".herdr/read")).unwrap();
        assert_eq!(
            kept(),
            "\"news\"\n",
            "one line a card, however often it was marked"
        );

        // Every reference `feed.list` can serve is taken, so a whole listing can be sent
        // back: a long name, a kept answer (always read, so not recorded), and a name no
        // file has (300 bytes: one APFS and NTFS hold, and this test does not ask the disk).
        let long = "名".repeat(80);
        let longer = "名".repeat(100);
        std::fs::write(kg.join(format!("{long}.json")), r#"{"title":"long"}"#).unwrap();
        mark(
            &dir,
            &cards(&[&long, &longer, "asked/1793880000-00000000000000aa"], true),
        )
        .unwrap();
        assert_eq!(read(&dir), vec!["asked", "news", long.as_str()]);
        assert!(kept().contains(&longer));
        assert!(!kept().contains("1793880000"));
        #[cfg(unix)]
        {
            // A line break in a file's name is one mark, not two lines.
            std::fs::write(kg.join("two\nlines.json"), r#"{"title":"two"}"#).unwrap();
            mark(&dir, &cards(&["two\nlines"], true)).unwrap();
            assert_eq!(
                read(&dir),
                vec!["asked", "news", "two\nlines", long.as_str()]
            );
        }

        // A source is only ever one of the folders that are there: a mark for any other
        // name is dropped, and nothing is written outside a source's own folder.
        std::fs::write(dir.join("stray"), "").unwrap();
        let before = kept();
        for source in ["..", "../kg", "kg/../kg", "nope", "stray", ".herdr"] {
            mark(
                &dir,
                &FeedMarkParams {
                    cards: vec![crate::api::schema::FeedCardRef {
                        source: source.to_owned(),
                        id: "x".to_owned(),
                        generation: None,
                    }],
                    read: true,
                },
            )
            .unwrap();
        }
        assert_eq!(kept(), before);
        let mut entries: Vec<String> = std::fs::read_dir(&dir)
            .unwrap()
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
        entries.sort();
        assert_eq!(entries, vec!["kg", "stray"]);
        assert!(dir.join("stray").is_file());

        assert_eq!(
            mark(&dir, &cards(&[""], true)).unwrap_err().code,
            "invalid_params"
        );
        assert_eq!(
            mark(&dir, &cards(&[&"x".repeat(1025)], true))
                .unwrap_err()
                .code,
            "invalid_params"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answered_card_outlives_its_script_removing_it_and_leaves_after_thirty_days() {
        let dir = temp_dir("answered");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        let ids = |now: &str| -> Vec<String> {
            let mut ids: Vec<String> = list(&dir, at(now))
                .into_iter()
                .map(|card| card.id)
                .collect();
            ids.sort();
            ids
        };
        let answer = |id: &str, now: &str| -> String {
            act(
                &dir,
                &params(id, Some("add"), None),
                Duration::from_secs(5),
                at(now),
            )
            .unwrap();
            answer_of(&std::fs::read_to_string(kg.join(format!("{id}.reply.json"))).unwrap())
                .expect("the reply names its answer")
        };
        // What a script does once it has read the answer.
        let take_away = |id: &str| {
            std::fs::remove_file(kg.join(format!("{id}.json"))).unwrap();
            std::fs::remove_file(kg.join(format!("{id}.reply.json"))).unwrap();
        };

        let first = answer("q", NOW);
        assert!(first.starts_with(&format!("{}-", at(NOW).unix_timestamp())));
        assert_eq!(ids(NOW), vec!["q"], "the script's card, not a second one");

        // Answered once: a second answer is refused, and nothing of it is kept.
        let again = act(
            &dir,
            &params("q", Some("skip"), None),
            Duration::from_secs(5),
            at(NOW),
        );
        assert_eq!(again.unwrap_err().code, "feed_already_answered");
        // The card's and the reply's copies, beside the answer's timeline.
        assert_eq!(
            names(&kg.join(".herdr")),
            [
                format!("{first}@q.json"),
                format!("{first}@q.reply.json"),
                "thread".to_owned()
            ]
        );

        // The script reads the answer, removes the reply and writes its next question over
        // the same file. The first answer keeps the question it was given to, and the same
        // id is a new question beside it.
        const NEXT: &str =
            r#"{"title":"Add the next one?","actions":[{"id":"add","label":"Add"}]}"#;
        std::fs::remove_file(kg.join("q.reply.json")).unwrap();
        std::fs::write(kg.join("q.json"), NEXT).unwrap();
        let card = |id: &str| {
            list(&dir, at(NOW))
                .into_iter()
                .find(|card| card.id == id)
                .unwrap_or_else(|| panic!("{id} is listed"))
        };
        assert_eq!(ids(NOW), vec!["q".to_owned(), format!("q/{first}")]);
        let kept = card(&format!("q/{first}"));
        assert_eq!(kept.card.as_deref(), Some(CARD));
        assert!(kept.reply.as_deref().unwrap().contains(r#""action":"add""#));
        assert!(kept.read);
        assert_eq!(card("q").card.as_deref(), Some(NEXT));
        assert_eq!(pending_count(&dir, at(NOW)), 1);

        // Answered again within the same second, with the same answer: its own answer, and
        // while the script keeps the card only the first one is history.
        let second = answer("q", NOW);
        assert_ne!(first, second);
        assert_eq!(ids(NOW), vec!["q".to_owned(), format!("q/{first}")]);
        assert_eq!(pending_count(&dir, at(NOW)), 0);

        // The publisher has read the answer and takes its card and the reply away.
        take_away("q");
        let mut answers = vec![format!("q/{first}"), format!("q/{second}")];
        answers.sort();
        assert_eq!(ids(NOW), answers);
        assert_eq!(card(&format!("q/{first}")).card.as_deref(), Some(CARD));
        assert_eq!(card(&format!("q/{second}")).card.as_deref(), Some(NEXT));

        // An answer herdr kept nothing of (its script wrote the reply itself, or a herdr
        // from before answers had ids did) hides nothing.
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        std::fs::write(kg.join("q.reply.json"), format!(r#"{{"at":"{NOW}"}}"#)).unwrap();
        let mut served = answers.clone();
        served.push("q".to_owned());
        served.sort();
        assert_eq!(ids(NOW), served);
        take_away("q");

        // A name that differs only in case is the same name to some disks; each answer is
        // still kept under its own id, and none replaces another.
        std::fs::write(kg.join("Q.json"), CARD).unwrap();
        let third = answer("Q", NOW);
        take_away("Q");
        answers.push(format!("Q/{third}"));
        answers.sort();
        assert_eq!(ids(NOW), answers);

        assert_eq!(ids("2026-12-05T11:59:59Z"), answers);
        assert!(ids("2026-12-05T12:00:00Z").is_empty(), "thirty days on");

        // A card its script keeps is no longer listed either, and the next answer deletes
        // what herdr kept.
        std::fs::write(kg.join("old.json"), CARD).unwrap();
        std::fs::write(kg.join("old.reply.json"), format!(r#"{{"at":"{NOW}"}}"#)).unwrap();
        std::fs::write(kg.join("r.json"), r#"{"input":"?"}"#).unwrap();
        let later = "2026-12-06T12:00:00Z";
        act(
            &dir,
            &params("r", None, Some("yes")),
            Duration::from_secs(5),
            at(later),
        )
        .unwrap();
        assert_eq!(ids(later), vec!["r"]);
        let mut kept = names(&kg.join(".herdr"));
        kept.retain(|file| file != "thread");
        assert_eq!(kept.len(), 2, "{kept:?}");
        let stamp = format!("{}-", at(later).unix_timestamp());
        assert!(kept
            .iter()
            .all(|file| file.starts_with(&stamp) && file.contains("@r.")));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn what_herdr_keeps_is_the_owners_alone_inside_the_sources_own_folder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("private");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        std::fs::write(kg.join("news.json"), r#"{"title":"news"}"#).unwrap();
        act(
            &dir,
            &params("q", Some("add"), None),
            Duration::from_secs(5),
            at(NOW),
        )
        .unwrap();
        mark(
            &dir,
            &FeedMarkParams {
                cards: vec![crate::api::schema::FeedCardRef {
                    source: "kg".to_owned(),
                    id: "news".to_owned(),
                    generation: None,
                }],
                read: true,
            },
        )
        .unwrap();

        // Nothing is kept anywhere but in the source's own folder.
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        let state = kg.join(".herdr");
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&state), 0o700);
        // The card's copy, the reply's copy, the read marks (an older herdr's file and this
        // one's) and the timeline, each the owner's alone though the script's own files are
        // not.
        let kept = names(&state);
        assert_eq!(kept.len(), 5, "{kept:?}");
        for file in kept.iter().filter(|file| *file != "thread") {
            assert_eq!(mode(&state.join(file)), 0o600, "{file}");
        }
        assert_eq!(mode(&state.join("thread")), 0o700);
        for thread in names(&state.join("thread")) {
            let thread = state.join("thread").join(&thread);
            assert_eq!(mode(&thread), 0o700);
            for file in names(&thread) {
                assert_eq!(mode(&thread.join(&file)), 0o600, "{file}");
            }
        }
        assert_eq!(mode(&kg.join("q.json")) & 0o044, 0o044);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_withdrawn_answer_keeps_nothing() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("withdrawn");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("q.json"), CARD).unwrap();
        std::fs::write(kg.join("on-reply"), "#!/bin/sh\nexit 1\n").unwrap();
        std::fs::set_permissions(kg.join("on-reply"), std::fs::Permissions::from_mode(0o755))
            .unwrap();
        let failed = act(
            &dir,
            &params("q", Some("add"), None),
            Duration::from_secs(5),
            at(NOW),
        );
        assert_eq!(failed.unwrap_err().code, "feed_handler_failed");
        // Only the timeline, where the answer never stood.
        assert_eq!(names(&kg.join(".herdr")), ["thread"]);
        assert!(trace::read(&kg, "q").events().is_empty());
        assert!(!kg.join("q.reply.json").exists());
        assert_eq!(pending_count(&dir, at(NOW)), 1);
        assert_eq!(list(&dir, at(NOW)).len(), 1);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn act_records_one_answer_and_refuses_what_the_card_does_not_offer() {
        let dir = temp_dir("act");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("a.json"), CARD).unwrap();
        std::fs::write(kg.join("info.json"), r#"{"title":"Sleep"}"#).unwrap();
        let act = |p: FeedActParams, now: &str| act(&dir, &p, HANDLER_TIMEOUT, at(now));
        let code = |result: Result<Option<String>, ErrorBody>| result.unwrap_err().code;

        assert_eq!(
            code(act(params("../a", Some("add"), None), NOW)),
            "invalid_params"
        );
        assert_eq!(
            code(act(params("nope", Some("add"), None), NOW)),
            "feed_card_not_found"
        );
        assert_eq!(
            code(act(params("a", Some("buy"), None), NOW)),
            "feed_invalid_action"
        );
        assert_eq!(
            code(act(params("a", None, Some("  ")), NOW)),
            "invalid_params"
        );
        assert_eq!(
            code(act(params("info", None, Some("hi")), NOW)),
            "invalid_params"
        );
        // Choices only: the owner may still answer in their own words.
        std::fs::write(
            kg.join("pick.json"),
            r#"{"title":"Which?","actions":[{"id":"a","label":"A"},{"id":"b","label":"B"}]}"#,
        )
        .unwrap();
        assert_eq!(
            act(params("pick", None, Some("neither, try C")), NOW).unwrap(),
            None
        );
        let reply: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(kg.join("pick.reply.json")).unwrap())
                .unwrap();
        assert_eq!(reply["action"], serde_json::Value::Null);
        assert_eq!(reply["text"], "neither, try C");
        assert_eq!(
            code(act(params("a", Some("add"), None), "2026-11-06T00:00:00Z")),
            "feed_expired"
        );

        assert_eq!(
            act(
                params("a", Some("skip"), Some(" dup ")),
                "2026-11-05T12:00:00.25Z"
            )
            .unwrap(),
            None
        );
        let reply: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(kg.join("a.reply.json")).unwrap())
                .unwrap();
        assert_eq!(reply["action"], "skip");
        assert_eq!(reply["text"], "dup");
        assert_eq!(reply["at"], "2026-11-05T12:00:00Z");
        assert_eq!(
            code(act(params("a", Some("add"), None), NOW)),
            "feed_already_answered"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_failing_or_slow_handler_withdraws_the_answer() {
        use std::os::unix::fs::PermissionsExt;
        let dir = temp_dir("handler");
        let kg = dir.join("kg");
        std::fs::create_dir_all(&kg).unwrap();
        std::fs::write(kg.join("a.json"), CARD).unwrap();
        let handler = kg.join("on-reply");
        let install = |script: &str| {
            std::fs::write(&handler, script).unwrap();
            std::fs::set_permissions(&handler, std::fs::Permissions::from_mode(0o755)).unwrap();
        };
        let run = |timeout| act(&dir, &params("a", Some("add"), None), timeout, at(NOW));

        install("#!/bin/sh\necho broker down >&2\nexit 3\n");
        let failed = run(HANDLER_TIMEOUT).unwrap_err();
        assert_eq!(failed.code, "feed_handler_failed");
        assert!(
            failed.message.ends_with("broker down"),
            "{}",
            failed.message
        );
        assert!(!kg.join("a.reply.json").exists());

        install("#!/bin/sh\nsleep 5\n");
        assert_eq!(
            run(Duration::from_millis(200)).unwrap_err().code,
            "feed_handler_failed"
        );
        assert!(!kg.join("a.reply.json").exists());

        // A handler takes text only on a card that asked for it.
        std::fs::write(
            kg.join("pick.json"),
            r#"{"title":"Which?","actions":[{"id":"a","label":"A"}]}"#,
        )
        .unwrap();
        install("#!/bin/sh\nexit 0\n");
        let refused = act(
            &dir,
            &params("pick", None, Some("neither")),
            HANDLER_TIMEOUT,
            at(NOW),
        )
        .unwrap_err();
        assert_eq!(refused.code, "invalid_params");
        assert!(!kg.join("pick.reply.json").exists());

        install("#!/bin/sh\nread reply\necho \"$1\" >/dev/null\necho \"ordered: $reply\"\n");
        let output = run(HANDLER_TIMEOUT).unwrap().unwrap();
        assert!(
            output.starts_with("ordered: {\"action\":\"add\""),
            "{output}"
        );
        assert!(kg.join("a.reply.json").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ask_writes_a_question_for_the_asker_and_refuses_one_that_asks_nothing() {
        let dir = temp_dir("ask");
        let asker = serde_json::json!({"session": "work", "pane_id": "w1:p2", "agent": "jarvis"});
        let card: serde_json::Value = serde_json::from_str(CARD).unwrap();
        let mut stale = card.clone();
        stale["outcome"] = serde_json::json!("done already");
        let id = ask(&dir, "agents", stale, Some(asker.clone()), at(NOW)).unwrap();
        assert!(id.starts_with("ask-"), "{id}");
        let written: serde_json::Value = serde_json::from_slice(
            &std::fs::read(dir.join("agents").join(format!("{id}.json"))).unwrap(),
        )
        .unwrap();
        assert_eq!(written["title"], "Add?");
        assert_eq!(written["date"], NOW);
        assert_eq!(written["asker"], asker);
        assert_eq!(written["receipt_generation"], id.as_str());
        assert!(written.get("outcome").is_none());

        let refused = |card: serde_json::Value, source: &str| {
            ask(&dir, source, card, None, at(NOW)).unwrap_err().code
        };
        assert_eq!(
            refused(serde_json::json!({"title": "FYI"}), "agents"),
            "invalid_params"
        );
        assert_eq!(
            refused(
                serde_json::json!({"actions": [{"id": "ok", "label": "OK"}]}),
                "agents"
            ),
            "invalid_params"
        );
        assert_eq!(
            refused(
                serde_json::json!({"title": "Go?", "actions": [{"id": "ok"}]}),
                "agents"
            ),
            "invalid_params"
        );
        assert_eq!(
            refused(serde_json::json!(["not", "a", "card"]), "agents"),
            "invalid_params"
        );
        assert_eq!(refused(card.clone(), "../etc"), "invalid_params");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_answer_the_asker_cannot_take_closes_the_card_with_why() {
        let dir = temp_dir("asker-gone");
        let card = serde_json::json!({
            "title": "Deploy?",
            "actions": [{"id": "yes", "label": "Deploy"}],
            "input": "Note",
        });
        // No herdr session `nowhere` exists here (and under test the executable is the
        // test runner, which refuses the arguments): delivery fails either way.
        let asker =
            serde_json::json!({"session": "nowhere", "pane_id": "w9:p9", "agent": "jarvis"});
        let id = ask(&dir, "agents", card, Some(asker), at(NOW)).unwrap();
        let mut answer = params(&id, Some("yes"), Some("carefully"));
        answer.source = "agents".to_owned();
        let output = act(&dir, &answer, Duration::from_secs(10), at(NOW))
            .unwrap()
            .unwrap();
        assert!(
            output.starts_with("Not delivered: jarvis couldn't be reached"),
            "{output}"
        );
        let card_path = dir.join("agents").join(format!("{id}.json"));
        let card: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&card_path).unwrap()).unwrap();
        assert_eq!(card["outcome"], output.as_str());
        assert!(dir
            .join("agents")
            .join(format!("{id}{REPLY_SUFFIX}"))
            .exists());
        assert_eq!(
            answer_prompt("agents", &id, "Deploy?", Some("Deploy"), Some("carefully")),
            format!("[HerdrUp] The owner answered your question agents/{id} \"Deploy?\": Deploy. They wrote: \"carefully\"")
        );
        // Words alone on a card with choices: the asker is told no choice was picked.
        let again = ask(
            &dir,
            "agents",
            serde_json::json!({"title": "Deploy?", "actions": [{"id": "yes", "label": "Deploy"}]}),
            Some(serde_json::json!({"session": "nowhere", "pane_id": "w9:p9", "agent": "jarvis"})),
            at(NOW),
        )
        .unwrap();
        let mut words = params(&again, None, Some("wait for the fix"));
        words.source = "agents".to_owned();
        assert!(act(&dir, &words, Duration::from_secs(10), at(NOW))
            .unwrap()
            .is_some_and(|output| output.starts_with("Not delivered")));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
