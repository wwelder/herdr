//! A card's thread: every card `feed.list` lists under one id (the live card, and the
//! answers kept as `<id>/<answer>`), and what its timeline recorded ([`super::timeline`]).
//!
//! Everything here reads what `feed.list` read, and decides nothing: the bucket a thread
//! sorts into and its rounds come from the cards and answers as listed; its steps are what
//! the timeline recorded, as it recorded them, and nothing else.

use std::collections::HashMap;
use std::path::Path;
use std::time::SystemTime;

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::timeline::{self, Line};
use super::{answer_of, answer_time, answered_at, error, is_name, names, stamp};
use crate::api::schema::{
    ErrorBody, FeedBucket, FeedCardInfo, FeedReceiptStatus, FeedRound, FeedState, FeedThread,
    FeedThreadSummary, FeedWork, FeedWorkState,
};

/// How much of a `work` text field is kept.
const WORK_TEXT_MAX: usize = 1024;
/// What `blocked_on` starts with when the work waits for the owner.
const OWNER_PREFIXES: [&str; 3] = ["you:", "你:", "owner:"];

/// The id of the thread a listed card belongs to: its id up to `/<answer>`.
pub(super) fn thread_id(card: &FeedCardInfo) -> &str {
    card.id
        .split_once('/')
        .map_or(card.id.as_str(), |(id, _)| id)
}

/// The answer a listed card carries: a kept or managed answer's token, or the one in the
/// reply beside a live card.
fn answer_token(card: &FeedCardInfo) -> Option<String> {
    card.answer
        .clone()
        .or_else(|| card.id.split_once('/').map(|(_, answer)| answer.to_owned()))
        .or_else(|| card.reply.as_deref().and_then(answer_of))
}

/// When the card was answered, in Unix seconds.
fn answered_secs(card: &FeedCardInfo) -> Option<i64> {
    card.reply
        .as_deref()
        .and_then(answered_at)
        .or_else(|| answer_token(card).as_deref().and_then(answer_time))
}

fn seconds(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => i64::try_from(since.as_secs()).unwrap_or(i64::MAX),
        Err(before) => -i64::try_from(before.duration().as_secs()).unwrap_or(i64::MAX),
    }
}

fn time_stamp(seconds: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(seconds).ok().map(stamp)
}

fn parse_secs(at: &str) -> Option<i64> {
    OffsetDateTime::parse(at, &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp)
}

fn card_json(card: &FeedCardInfo) -> Option<serde_json::Value> {
    serde_json::from_str(card.card.as_deref()?).ok()
}

/// The question a listed card asks or answered: its `question`, else its card's
/// `receipt_generation`.
fn generation(card: &FeedCardInfo) -> Option<String> {
    card.question
        .as_ref()
        .map(|question| question.generation.clone())
        .or_else(|| {
            card_json(card)?["receipt_generation"]
                .as_str()
                .filter(|generation| is_name(generation))
                .map(str::to_owned)
        })
}

/// A card's `work` block: the fields of the right type, and why any was not taken. One
/// whose `state` is not moving, blocked or done is no work at all.
pub(super) fn parse_work(value: &serde_json::Value) -> (Option<FeedWork>, Option<String>) {
    let Some(object) = value.as_object() else {
        return (None, Some("work must be an object".to_owned()));
    };
    let state = match object.get("state").and_then(|state| state.as_str()) {
        Some("moving") => FeedWorkState::Moving,
        Some("blocked") => FeedWorkState::Blocked,
        Some("done") => FeedWorkState::Done,
        _ => {
            return (
                None,
                Some("work.state must be moving, blocked or done".to_owned()),
            )
        }
    };
    let mut dropped: Vec<&str> = Vec::new();
    let mut text = |key: &'static str| -> Option<String> {
        let value = object.get(key)?;
        if value.is_null() {
            return None;
        }
        match value.as_str().map(str::trim) {
            Some(text) if !text.is_empty() => {
                Some(text.chars().take(WORK_TEXT_MAX).collect::<String>())
            }
            Some(_) => None,
            None => {
                dropped.push(key);
                None
            }
        }
    };
    let blocked_on = text("blocked_on");
    let progress = text("progress");
    let next = text("next");
    let eta = text("eta");
    let agent = text("agent");
    let mut times = |key: &'static str| -> Option<String> {
        let value = object.get(key)?;
        if value.is_null() {
            return None;
        }
        match value
            .as_str()
            .map(str::trim)
            .filter(|raw| OffsetDateTime::parse(raw, &Rfc3339).is_ok())
        {
            Some(at) => Some(at.to_owned()),
            None => {
                dropped.push(key);
                None
            }
        }
    };
    let blocked_since = times("blocked_since");
    let until = times("until");
    let progress_at = times("progress_at");
    let verified_at = times("verified_at");
    let delivered_at = times("delivered_at");
    let ended_at = times("ended_at");
    let priority = match object.get("priority") {
        None | Some(serde_json::Value::Null) => None,
        Some(serde_json::Value::Number(number)) if number.as_f64().is_some_and(f64::is_finite) => {
            Some(number.clone())
        }
        Some(_) => {
            dropped.push("priority");
            None
        }
    };
    let work = FeedWork {
        state,
        priority,
        blocked_on,
        blocked_since,
        until,
        progress,
        progress_at,
        verified_at,
        next,
        eta,
        agent,
        delivered_at,
        ended_at,
    };
    let why = (!dropped.is_empty()).then(|| {
        format!(
            "work fields of the wrong type were left out: {}",
            dropped.join(", ")
        )
    });
    (Some(work), why)
}

/// Whether the work waits for the owner: blocked on `you:` (or `你:`, `owner:`).
fn on_owner(work: &FeedWork) -> bool {
    work.state == FeedWorkState::Blocked
        && work.blocked_on.as_deref().is_some_and(|on| {
            let on = on.trim_start().to_lowercase();
            OWNER_PREFIXES.iter().any(|prefix| on.starts_with(prefix))
        })
}

/// The managed answers' sequences `feed.list` gathered, by source and listed id: they order
/// two answers to one id given in the same second, as `feed.reply` orders them.
pub(super) type Sequences = HashMap<(String, String), u64>;

/// The longest name taken: past any file system's, within any request.
const NAME_BYTES_MAX: usize = 4096;

/// Whether `name` can be a card's (or a source's) name as `feed.list` lists them: one
/// visible name in a folder. Whether it is one is told from the names in its folder.
pub(super) fn is_card_name(name: &str) -> bool {
    !(name.is_empty()
        || name.len() > NAME_BYTES_MAX
        || name.starts_with('.')
        || name.contains(['/', '\0'])
        || (cfg!(windows) && name.contains('\\')))
}

/// Whether `folder` holds an entry named exactly `name`: on a file system that takes names
/// in any case, another spelling is another card.
pub(super) fn has_entry(folder: &Path, name: &str) -> bool {
    std::fs::read_dir(folder)
        .is_ok_and(|entries| entries.flatten().any(|entry| entry.file_name() == name))
}

/// One card of a thread.
struct Member<'a> {
    /// Its place in what the thread was built from.
    index: usize,
    modified: SystemTime,
    card: &'a FeedCardInfo,
    /// When it was answered, in Unix seconds.
    answered: Option<i64>,
    /// Live under the thread's id (not an answer kept as `<id>/<answer>`).
    live: bool,
}

/// One thread: its cards in round order (by answer, then by the managed answer's sequence;
/// an open question last), and which of them is its head.
struct Group<'a> {
    members: Vec<Member<'a>>,
    head: usize,
}

/// The cards of `found` grouped by `(source, thread id)`. A thread's head is the live card
/// `feed.act` answers under its id: a question waiting there before the publisher's own
/// card; with none live, its newest answer.
fn groups<'a>(
    dir: &Path,
    found: &'a [(SystemTime, FeedCardInfo)],
    sequences: &Sequences,
) -> HashMap<(&'a str, &'a str), Group<'a>> {
    let mut grouped: HashMap<(&str, &str), Vec<Member<'a>>> = HashMap::new();
    for (index, (modified, card)) in found.iter().enumerate() {
        grouped
            .entry((card.source.as_str(), thread_id(card)))
            .or_default()
            .push(Member {
                index,
                modified: *modified,
                card,
                answered: answered_secs(card),
                live: !card.id.contains('/'),
            });
    }
    grouped
        .into_iter()
        .map(|((source, id), mut members)| {
            members.sort_by_key(|member| {
                let sequence = sequences
                    .get(&(member.card.source.clone(), member.card.id.clone()))
                    .copied();
                (
                    member.answered.is_none(),
                    member.answered.unwrap_or(0),
                    sequence.unwrap_or(0),
                    member.modified,
                )
            });
            let live: Vec<usize> = (0..members.len())
                .filter(|index| members[*index].live)
                .collect();
            let head = match live.as_slice() {
                [] => members.len() - 1,
                [only] => *only,
                several => {
                    let waiting = waiting_question(dir, source, id);
                    several
                        .iter()
                        .copied()
                        .find(|index| waiting.is_some() && members[*index].card.card == waiting)
                        .unwrap_or(several[0])
                }
            };
            ((source, id), Group { members, head })
        })
        .collect()
}

/// The question waiting under `id` in `source`, as `feed.list` read it.
fn waiting_question(dir: &Path, source: &str, id: &str) -> Option<String> {
    let waiting = super::receipts::waiting_dir(&dir.join(source));
    let name = format!("{id}.json");
    has_entry(&waiting, &name)
        .then(|| super::read_capped(&waiting.join(name)).ok())
        .flatten()
}

/// The `work` block of each live card of `group` (an answer's is what it was when answered:
/// not the thread's now), and why any of it was not taken.
fn works(group: &Group<'_>) -> Vec<(Option<FeedWork>, Option<String>)> {
    group
        .members
        .iter()
        .map(|member| {
            if member.live {
                work_of(member.card)
            } else {
                (None, None)
            }
        })
        .collect()
}

/// The bucket of a thread and since when it is in it, from its cards and its live cards'
/// work: a question open on any of them first.
fn bucket(
    group: &Group<'_>,
    works: &[(Option<FeedWork>, Option<String>)],
) -> (FeedBucket, Option<String>) {
    let head = group.members[group.head].card;
    let work = || works.iter().filter_map(|(work, _)| work.as_ref());
    let answered = |member: &Member<'_>| member.answered.and_then(time_stamp);
    if let Some(open) = group
        .members
        .iter()
        .find(|member| member.card.state == FeedState::Unanswered)
    {
        return (FeedBucket::NeedsYou, time_stamp(seconds(open.modified)));
    }
    if let Some(work) = work().find(|work| on_owner(work)) {
        return (FeedBucket::NeedsYou, work.blocked_since.clone());
    }
    if let Some(owed) = group
        .members
        .iter()
        .find(|member| matches!(member.card.state, FeedState::Overdue | FeedState::Failed))
    {
        let since = match &owed.card.receipt {
            Some(receipt) if receipt.status == FeedReceiptStatus::Failed => {
                Some(receipt.at.clone())
            }
            // Overdue from the moment its receipt was due.
            _ => answer_token(owed.card)
                .as_deref()
                .and_then(answer_time)
                .and_then(|at| time_stamp(at.saturating_add(super::receipts::OVERDUE_SECS))),
        };
        return (FeedBucket::Blocked, since);
    }
    // A scheduled wait's `until` is when it ends, never since when it is blocked.
    if let Some(work) = work().find(|work| work.state == FeedWorkState::Blocked) {
        return (FeedBucket::Blocked, work.blocked_since.clone());
    }
    if head.error.is_some() {
        return (FeedBucket::Blocked, None);
    }
    if let Some(work) = work().find(|work| work.state == FeedWorkState::Moving) {
        return (FeedBucket::Moving, work.progress_at.clone());
    }
    if let Some(acting) = group
        .members
        .iter()
        .find(|member| member.card.state == FeedState::AnsweredWaiting)
    {
        return (FeedBucket::Moving, answered(acting));
    }
    (FeedBucket::Settled, None)
}

/// The newest activity of a thread: answers, receipts, its live cards' work times, when its
/// timeline last recorded a step (the newest of its steps), and for a card without work its
/// file's time (a publisher with work rewrites its card on every touch).
fn updated(
    group: &Group<'_>,
    works: &[(Option<FeedWork>, Option<String>)],
    last: Option<&Line>,
) -> Option<String> {
    let mut newest: Option<i64> = None;
    let mut seen = |at: Option<i64>| {
        if let Some(at) = at {
            newest = Some(newest.map_or(at, |newest| newest.max(at)));
        }
    };
    for (member, (work, _)) in group.members.iter().zip(works) {
        seen(member.answered);
        seen(
            member
                .card
                .receipt
                .as_ref()
                .and_then(|receipt| parse_secs(&receipt.at)),
        );
        match work {
            None => seen(Some(seconds(member.modified))),
            Some(work) => {
                for at in [
                    &work.ended_at,
                    &work.delivered_at,
                    &work.progress_at,
                    &work.verified_at,
                    &work.blocked_since,
                ] {
                    seen(at.as_deref().and_then(parse_secs));
                }
            }
        }
    }
    seen(last.and_then(|line| parse_secs(&line.recorded_at)));
    newest.and_then(time_stamp)
}

/// A card's `work` block, and why any of it was not taken.
fn work_of(card: &FeedCardInfo) -> (Option<FeedWork>, Option<String>) {
    card_json(card)
        .and_then(|card| card.get("work").filter(|work| !work.is_null()).cloned())
        .map_or((None, None), |work| parse_work(&work))
}

/// The `thread` summary of each card of `found` (what `feed.list` lists), in its order.
pub(super) fn summaries(
    dir: &Path,
    found: &[(SystemTime, FeedCardInfo)],
    sequences: &Sequences,
) -> Vec<Option<FeedThreadSummary>> {
    let mut timelines: HashMap<&str, std::collections::HashSet<String>> = HashMap::new();
    let mut out = vec![None; found.len()];
    for ((source, id), group) in groups(dir, found, sequences) {
        let present = timelines
            .entry(source)
            .or_insert_with(|| timeline::present(&dir.join(source)));
        let last = timeline::has(present, id)
            .then(|| timeline::last(&dir.join(source), id))
            .flatten();
        let works = works(&group);
        let (bucket, since) = bucket(&group, &works);
        let updated_at = updated(&group, &works, last.as_ref());
        let rounds = u32::try_from(group.members.len()).unwrap_or(u32::MAX);
        let head_priority = works[group.head]
            .0
            .as_ref()
            .and_then(|work| work.priority.clone());
        for (round, (member, (work, work_error))) in
            group.members.iter().zip(works.iter()).enumerate()
        {
            let is_head = round == group.head;
            out[member.index] = Some(FeedThreadSummary {
                id: id.to_owned(),
                head: is_head,
                round: u32::try_from(round + 1).unwrap_or(u32::MAX),
                rounds,
                bucket,
                since: since.clone().or_else(|| updated_at.clone()),
                updated_at: updated_at.clone(),
                priority: match work {
                    Some(work) => work.priority.clone(),
                    None if !member.live => head_priority.clone(),
                    None => None,
                },
                work: work.clone(),
                work_error: work_error.clone(),
                last: is_head
                    .then(|| last.as_ref().map(|line| line.event(None)))
                    .flatten(),
            });
        }
    }
    out
}

/// What the owner's answer in `reply` (to `card`) says: the label of the action picked,
/// then the words.
pub(super) fn answer_text(card: Option<&serde_json::Value>, reply: &serde_json::Value) -> String {
    let action = reply["action"].as_str().map(|action| {
        card.and_then(|card| card["actions"].as_array())
            .and_then(|actions| {
                actions
                    .iter()
                    .find(|offered| offered["id"].as_str() == Some(action))
            })
            .and_then(|offered| offered["label"].as_str())
            .filter(|label| !label.is_empty())
            .unwrap_or(action)
            .to_owned()
    });
    let words = reply["text"]
        .as_str()
        .map(str::trim)
        .filter(|words| !words.is_empty());
    let text = match (action, words) {
        (Some(action), Some(words)) => format!("{action}: {words}"),
        (Some(action), None) => action,
        (None, Some(words)) => words.to_owned(),
        (None, None) => "answered".to_owned(),
    };
    timeline::clipped(&text).to_owned()
}

/// `feed.thread`: the thread of card `id` (or of the kept answer `<id>/<answer>`) of
/// `source`, from `found` (what `feed.list` gathered, before its cap) and its timeline.
/// `head_info` makes the head card, at its place in `found`, as `feed.list` lists it.
pub(super) fn thread(
    dir: &Path,
    source: &str,
    id: &str,
    found: &[(SystemTime, FeedCardInfo)],
    sequences: &Sequences,
    head_info: impl FnOnce(usize, &FeedCardInfo) -> FeedCardInfo,
) -> Result<FeedThread, ErrorBody> {
    let id = id.split_once('/').map_or(id, |(id, _)| id);
    if !is_card_name(source) || !is_card_name(id) || id.ends_with(".reply") {
        return Err(error(
            "invalid_params",
            "source and id must be plain file names",
        ));
    }
    let not_found = || {
        error(
            "feed_card_not_found",
            format!("{source}/{id}: no card, answer or timeline is kept under that id"),
        )
    };
    // Under exactly its name, as `feed.list` finds sources: on a file system that takes
    // names in any case, another spelling is not the source.
    if !names(dir).iter().any(|name| name == source) {
        return Err(not_found());
    }
    let source_dir = dir.join(source);
    let read = timeline::read(&source_dir, id);
    let grouped = groups(dir, found, sequences);
    let group = grouped.get(&(source, id));
    if group.is_none()
        && read.lines.is_empty()
        && read.unreadable == 0
        && read.failed.is_none()
        && !timeline::exists(&source_dir, id).unwrap_or(true)
    {
        return Err(not_found());
    }
    let mut rounds = Vec::new();
    let mut bucket_of = (FeedBucket::Settled, None);
    let mut head = None;
    if let Some(group) = group {
        bucket_of = bucket(group, &works(group));
        let head_member = &group.members[group.head];
        head = Some(head_info(head_member.index, head_member.card));
        for (index, member) in group.members.iter().enumerate() {
            let reply = member
                .card
                .reply
                .as_deref()
                .and_then(|reply| serde_json::from_str::<serde_json::Value>(reply).ok());
            rounds.push(FeedRound {
                round: u32::try_from(index + 1).unwrap_or(u32::MAX),
                generation: generation(member.card),
                card_id: member.card.id.clone(),
                answer: answer_token(member.card),
                state: member.card.state,
                receipt: member.card.receipt.clone(),
                answered_at: member.answered.and_then(time_stamp),
                text: reply
                    .as_ref()
                    .map(|reply| answer_text(card_json(member.card).as_ref(), reply)),
            });
        }
    }
    // Only by what a step names: the round with its answer, else the only one with its
    // question.
    let round_of = |line: &Line| -> Option<u32> {
        if let Some(answer) = &line.answer {
            return rounds
                .iter()
                .find(|round| round.answer.as_ref() == Some(answer))
                .map(|round| round.round);
        }
        let generation = line.generation.as_ref()?;
        let mut asking = rounds
            .iter()
            .filter(|round| round.generation.as_ref() == Some(generation));
        match (asking.next(), asking.next()) {
            (Some(only), None) => Some(only.round),
            _ => None,
        }
    };
    let events = read
        .lines
        .iter()
        .enumerate()
        .map(|(index, line)| {
            let mut event = line.event(Some(u64::try_from(index + 1).unwrap_or(u64::MAX)));
            event.round = round_of(line);
            event
        })
        .collect();
    Ok(FeedThread {
        source: source.to_owned(),
        id: id.to_owned(),
        head,
        bucket: bucket_of.0,
        rounds,
        events,
        unreadable: read.unreadable,
        truncated: read.truncated,
        timeline_error: read.failed,
    })
}

#[cfg(test)]
mod tests;
