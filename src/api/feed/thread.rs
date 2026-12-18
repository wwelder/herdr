//! A card's thread: every card `feed.list` lists under one id (the live card, and the
//! answers kept as `<id>/<answer>`), and what its timeline recorded ([`super::timeline`]).
//!
//! Everything here reads what `feed.list` read, and decides nothing: the bucket a thread
//! sorts into and the history `feed.thread` shows come from the cards and answers as
//! listed, and the steps from the timeline only add to what is shown.

use std::collections::HashMap;
use std::path::Path;
use std::time::SystemTime;

use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use super::timeline::{self, Line};
use super::{answer_of, answer_time, answered_at, error, is_name, names, stamp};
use crate::api::schema::{
    ErrorBody, FeedBucket, FeedCardInfo, FeedReceiptStatus, FeedRound, FeedState, FeedThread,
    FeedThreadSummary, FeedTraceEvent, FeedWork, FeedWorkState,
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

/// Whether `name` can be a card's (or a source's) name as `feed.list` finds them: a visible
/// file name.
pub(super) fn is_card_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 255
        && !name.starts_with('.')
        && !name.contains(['/', '\\', '\0'])
}

/// One listed card of a thread.
struct Member<'a> {
    /// Its place in what the thread was built from.
    index: usize,
    modified: SystemTime,
    card: &'a FeedCardInfo,
    /// When it was answered, in Unix seconds.
    answered: Option<i64>,
}

/// One thread as listed: its cards in round order (by answer, then by the managed answer's
/// sequence; an open question last), and which of them is its head.
struct Group<'a> {
    members: Vec<Member<'a>>,
    head: usize,
}

impl Group<'_> {
    /// The time a step of round `index` (0 first) falls in: after the answer before it, up
    /// to its own answer (Unix seconds).
    fn window(&self, index: usize) -> (Option<i64>, Option<i64>) {
        let before = index
            .checked_sub(1)
            .and_then(|before| self.members[before].answered);
        (before, self.members[index].answered)
    }

    /// The round (0 first) a step at `at` falls in by time: the first answered at or after
    /// it, else the last.
    fn round_at(&self, at: i64) -> usize {
        (0..self.members.len())
            .find(|index| in_window(Some(at), self.window(*index)))
            .unwrap_or(self.members.len() - 1)
    }
}

fn in_window(at: Option<i64>, (after, until): (Option<i64>, Option<i64>)) -> bool {
    at.is_some_and(|at| {
        after.is_none_or(|after| at > after) && until.is_none_or(|until| at <= until)
    })
}

/// The listed cards of `found` grouped by `(source, thread id)`.
fn groups<'a>(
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
            });
    }
    grouped
        .into_iter()
        .map(|(key, mut members)| {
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
            let head = members
                .iter()
                .position(|member| !member.card.id.contains('/'))
                .unwrap_or(members.len() - 1);
            (key, Group { members, head })
        })
        .collect()
}

/// The bucket of a thread and since when it is in it, from its listed cards and its head's
/// work: a question open on any of its cards first.
fn bucket(group: &Group<'_>, work: Option<&FeedWork>) -> (FeedBucket, Option<String>) {
    let head = group.members[group.head].card;
    let answered = |member: &Member<'_>| member.answered.and_then(time_stamp);
    if let Some(open) = group
        .members
        .iter()
        .find(|member| member.card.state == FeedState::Unanswered)
    {
        return (FeedBucket::NeedsYou, time_stamp(seconds(open.modified)));
    }
    if let Some(work) = work.filter(|work| on_owner(work)) {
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
            _ => answered(owed),
        };
        return (FeedBucket::Blocked, since);
    }
    // A scheduled wait's `until` is when it ends, never since when it is blocked.
    if let Some(work) = work.filter(|work| work.state == FeedWorkState::Blocked) {
        return (FeedBucket::Blocked, work.blocked_since.clone());
    }
    if head.error.is_some() {
        return (FeedBucket::Blocked, None);
    }
    if let Some(work) = work.filter(|work| work.state == FeedWorkState::Moving) {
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

/// The newest activity of a thread: answers, receipts, its work's times, when its timeline
/// last recorded a step (whatever the step says it happened at), and for a card without
/// work its file's time (a publisher with work rewrites its card on every touch).
fn updated(group: &Group<'_>, work: Option<&FeedWork>, last: Option<&Line>) -> Option<String> {
    let mut newest: Option<i64> = None;
    let mut seen = |at: Option<i64>| {
        if let Some(at) = at {
            newest = Some(newest.map_or(at, |newest| newest.max(at)));
        }
    };
    for member in &group.members {
        seen(member.answered);
        seen(
            member
                .card
                .receipt
                .as_ref()
                .and_then(|receipt| parse_secs(&receipt.at)),
        );
        if work.is_none() {
            seen(Some(seconds(member.modified)));
        }
    }
    if let Some(work) = work {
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
    seen(last.and_then(|line| parse_secs(&line.recorded_at)));
    newest.and_then(time_stamp)
}

/// The head's `work` block, and why any of it was not taken.
fn work_of(head: &FeedCardInfo) -> (Option<FeedWork>, Option<String>) {
    card_json(head)
        .and_then(|card| card.get("work").filter(|work| !work.is_null()).cloned())
        .map_or((None, None), |work| parse_work(&work))
}

/// The `thread` summary of each card of `found` (what `feed.list` lists), in its order. A
/// card live under its thread's id heads it; the head carries the thread's work and last
/// step.
pub(super) fn summaries(
    dir: &Path,
    found: &[(SystemTime, FeedCardInfo)],
    sequences: &Sequences,
) -> Vec<Option<FeedThreadSummary>> {
    let mut timelines: HashMap<&str, std::collections::HashSet<String>> = HashMap::new();
    let mut out = vec![None; found.len()];
    for ((source, id), group) in groups(found, sequences) {
        let present = timelines
            .entry(source)
            .or_insert_with(|| timeline::present(&dir.join(source)));
        let last = timeline::has(present, id)
            .then(|| timeline::last(&dir.join(source), id))
            .flatten();
        let (work, work_error) = work_of(group.members[group.head].card);
        let (bucket, since) = bucket(&group, work.as_ref());
        let updated_at = updated(&group, work.as_ref(), last.as_ref());
        let rounds = u32::try_from(group.members.len()).unwrap_or(u32::MAX);
        let live = group.members[group.head].card.id == id;
        for (round, member) in group.members.iter().enumerate() {
            // A publisher's card and a waiting question under one id are both live as it.
            let is_head = if live {
                member.card.id == id
            } else {
                round == group.head
            };
            out[member.index] = Some(FeedThreadSummary {
                id: id.to_owned(),
                head: is_head,
                round: u32::try_from(round + 1).unwrap_or(u32::MAX),
                rounds,
                bucket,
                since: since.clone().or_else(|| updated_at.clone()),
                updated_at: updated_at.clone(),
                priority: work.as_ref().and_then(|work| work.priority.clone()),
                work: is_head.then(|| work.clone()).flatten(),
                work_error: is_head.then(|| work_error.clone()).flatten(),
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

/// Who asked the card: its asking agent, else its `by`, else its source.
fn asker(card: Option<&serde_json::Value>, source: &str) -> String {
    let named = |value: &serde_json::Value| {
        value
            .as_str()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map(str::to_owned)
    };
    card.and_then(|card| {
        named(&card["asker"]["agent"])
            .or_else(|| named(&card["asker"]["pane_id"]))
            .or_else(|| named(&card["by"]))
    })
    .unwrap_or_else(|| source.to_owned())
}

/// The order steps derived from the files at one time show in: asked, answered, receipt.
fn rank(kind: &str) -> u8 {
    match kind {
        "asked" => 0,
        "answered" => 1,
        "receipt" => 2,
        _ => 3,
    }
}

/// The steps the listed cards of a thread tell of that its timeline has no step for: each
/// matched to what the timeline recorded of that very occurrence (an answer by its token, a
/// receipt by its identity, a question by its generation, or without one, by the round it
/// was asked in).
fn derived(source: &str, group: &Group<'_>, lines: &[Line]) -> Vec<FeedTraceEvent> {
    let mut events = Vec::new();
    for (index, member) in group.members.iter().enumerate() {
        let card = member.card;
        let round = u32::try_from(index + 1).ok();
        let json = card_json(card);
        let question = generation(card);
        let answer = answer_token(card);
        let window = group.window(index);
        let recorded_asked = lines.iter().any(|line| {
            line.kind == "asked"
                && line.generation == question
                && (question.is_some() || in_window(parse_secs(&line.at), window))
        });
        let asks = json.as_ref().is_some_and(|json| {
            json["actions"]
                .as_array()
                .is_some_and(|actions| !actions.is_empty())
                || json.get("input").is_some_and(|input| !input.is_null())
        });
        // When the card says it was written; else, for a live card, its file's time; for a
        // managed answer, the time its question's file had when it was answered. A legacy
        // answer's copy was written when it was answered, which tells nothing of the asking.
        let asked_at = json
            .as_ref()
            .and_then(|json| json["date"].as_str())
            .filter(|date| OffsetDateTime::parse(date, &Rfc3339).is_ok())
            .map(str::to_owned)
            .or_else(|| {
                (!card.id.contains('/') || card.answer.is_some())
                    .then(|| time_stamp(seconds(member.modified)))
                    .flatten()
            });
        if let (false, true, Some(at)) = (recorded_asked, asks, asked_at) {
            events.push(FeedTraceEvent {
                seq: None,
                at,
                recorded_at: None,
                kind: "asked".to_owned(),
                by: asker(json.as_ref(), source),
                text: json
                    .as_ref()
                    .and_then(|json| json["title"].as_str())
                    .map(|title| timeline::clipped(title).to_owned())
                    .unwrap_or_default(),
                round,
                generation: question.clone(),
                answer: None,
                meta: Default::default(),
                key: None,
                derived: true,
            });
        }
        let reply = card
            .reply
            .as_deref()
            .and_then(|reply| serde_json::from_str::<serde_json::Value>(reply).ok());
        if let Some(reply) = &reply {
            // A reply an older herdr wrote has no token: this herdr never recorded it.
            let recorded = answer.as_ref().is_some_and(|answer| {
                lines.iter().any(|line| {
                    line.kind == "answered" && line.answer.as_deref() == Some(answer.as_str())
                })
            });
            let at = reply["at"]
                .as_str()
                .filter(|at| OffsetDateTime::parse(at, &Rfc3339).is_ok())
                .map(str::to_owned)
                .or_else(|| answer.as_deref().and_then(answer_time).and_then(time_stamp));
            if let (false, Some(at)) = (recorded, at) {
                events.push(FeedTraceEvent {
                    seq: None,
                    at,
                    recorded_at: None,
                    kind: "answered".to_owned(),
                    by: "owner".to_owned(),
                    text: answer_text(json.as_ref(), reply),
                    round,
                    generation: question.clone(),
                    answer: answer.clone(),
                    meta: Default::default(),
                    key: None,
                    derived: true,
                });
            }
        }
        if let (Some(answer), Some(receipt)) = (&answer, &card.receipt) {
            let key = super::receipts::receipt_key(answer, receipt);
            if !lines
                .iter()
                .any(|line| line.kind == "receipt" && line.key.as_deref() == Some(key.as_str()))
            {
                events.push(FeedTraceEvent {
                    seq: None,
                    at: receipt.at.clone(),
                    recorded_at: None,
                    kind: "receipt".to_owned(),
                    by: receipt.by.clone(),
                    text: timeline::clipped(&receipt.text).to_owned(),
                    round,
                    generation: question.clone(),
                    answer: Some(answer.clone()),
                    meta: [(
                        "status".to_owned(),
                        super::receipts::status_name(receipt.status).to_owned(),
                    )]
                    .into(),
                    key: None,
                    derived: true,
                });
            }
        }
    }
    events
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
    let grouped = groups(found, sequences);
    let group = grouped.get(&(source, id));
    if group.is_none()
        && read.lines.is_empty()
        && read.unreadable == 0
        && read.failed.is_none()
        && !timeline::path(&source_dir, id).exists()
    {
        return Err(not_found());
    }
    let mut rounds = Vec::new();
    // Derived steps first among steps at one time, then recorded ones in recorded order.
    let mut events: Vec<((u8, u64), FeedTraceEvent)> = Vec::new();
    let mut bucket_of = (FeedBucket::Settled, None);
    let mut head = None;
    if let Some(group) = group {
        let head_member = &group.members[group.head];
        bucket_of = bucket(group, work_of(head_member.card).0.as_ref());
        head = Some(head_info(head_member.index, head_member.card));
        for (index, member) in group.members.iter().enumerate() {
            rounds.push(FeedRound {
                round: u32::try_from(index + 1).unwrap_or(u32::MAX),
                generation: generation(member.card),
                card_id: member.card.id.clone(),
                answer: answer_token(member.card),
                state: member.card.state,
                receipt: member.card.receipt.clone(),
                answered_at: member.answered.and_then(time_stamp),
            });
        }
        events.extend(
            derived(source, group, &read.lines)
                .into_iter()
                .map(|event| ((0, u64::from(rank(&event.kind))), event)),
        );
    }
    // By the answer or question it names, else by when it happened.
    let round_of = |line: &Line| -> Option<u32> {
        if line.answer.is_some() || line.generation.is_some() {
            return rounds
                .iter()
                .find(|round| line.answer.is_some() && round.answer == line.answer)
                .or_else(|| {
                    rounds.iter().find(|round| {
                        line.generation.is_some() && round.generation == line.generation
                    })
                })
                .map(|round| round.round);
        }
        let group = group?;
        let at = parse_secs(&line.at)?;
        u32::try_from(group.round_at(at) + 1).ok()
    };
    for (index, line) in read.lines.iter().enumerate() {
        let seq = u64::try_from(index + 1).unwrap_or(u64::MAX);
        let mut event = line.event(Some(seq));
        event.round = round_of(line);
        events.push(((1, seq), event));
    }
    // By when each happened; at one time, derived steps (asked, answered, receipt), then
    // recorded ones in the order the timeline recorded them.
    events.sort_by_key(|(order, event)| {
        let at = OffsetDateTime::parse(&event.at, &Rfc3339)
            .map_or(i128::MAX, OffsetDateTime::unix_timestamp_nanos);
        (at, *order)
    });
    Ok(FeedThread {
        source: source.to_owned(),
        id: id.to_owned(),
        head,
        bucket: bucket_of.0,
        rounds,
        events: events.into_iter().map(|(_, event)| event).collect(),
        unreadable: read.unreadable,
        truncated: read.truncated,
        timeline_error: read.failed,
    })
}

#[cfg(test)]
mod tests;
