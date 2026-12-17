//! A card's thread: everything kept under one card id, `(source, id)`. The live card (if
//! there is one) is the thread's head; every question asked under the id is a round, told
//! apart by its `receipt_generation`, and an answered round stays listed as `<id>/<answer>`.
//! The steps recorded on the thread are its [`trace`]; the owner's answers and the askers'
//! receipts are steps too, derived from what herdr keeps, so nothing is copied.
//!
//! The thread also says where it sorts in the owner's Feed ([`FeedBucket`]): an open
//! question, or work blocked on the owner, first; then work blocked on someone or something
//! else, or an answer its asker owes a receipt for; then work moving; then what is settled.
//! A card says what work it stands for in its `work` block, which its publisher writes.
use super::*;
use crate::api::schema::{
    FeedBucket, FeedRound, FeedState, FeedThread, FeedThreadSummary, FeedTraceEvent, FeedWork,
    FeedWorkState,
};
use serde::Serialize;
use std::collections::{BTreeMap, HashMap};

/// The owner's order of a source's cards (`feed.order`), in its `.herdr/`.
pub(super) const ORDER_FILE: &str = "order.json";
/// The most rounds and steps `feed.thread` returns, and the rounds it returns cards of.
const THREAD_MAX_ROUNDS: usize = 50;
const THREAD_MAX_CARDS: usize = 10;
const THREAD_MAX_EVENTS: usize = 500;
/// The longest text a `work` field keeps.
const WORK_TEXT_MAX: usize = 2048;
/// What `blocked_on` starts with when the work waits for the owner.
const OWNER_PREFIXES: [&str; 5] = ["you:", "you：", "你:", "你：", "owner:"];

#[derive(Serialize, Deserialize, Default)]
pub(super) struct Order {
    #[serde(default)]
    pub(super) order: Vec<String>,
    #[serde(default)]
    pub(super) order_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(super) by: Option<String>,
}

pub(super) fn read_order(source: &Path) -> Order {
    std::fs::read(source.join(STATE_DIR).join(ORDER_FILE))
        .ok()
        .and_then(|bytes| serde_json::from_slice(&bytes).ok())
        .unwrap_or_default()
}

/// The question id a listed card belongs to: a kept answer's `<id>/<answer>` is its
/// question's `<id>`.
pub(super) fn question_id(card: &FeedCardInfo) -> String {
    match &card.question {
        Some(question) => question.id.clone(),
        None => card
            .id
            .split_once('/')
            .map_or(card.id.as_str(), |(id, _)| id)
            .to_owned(),
    }
}

fn parse_time(at: &str) -> Option<i64> {
    OffsetDateTime::parse(at, &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp)
}

fn seconds(time: SystemTime) -> i64 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => since.as_secs() as i64,
        Err(before) => -(before.duration().as_secs() as i64),
    }
}

fn time_stamp(seconds: i64) -> Option<String> {
    OffsetDateTime::from_unix_timestamp(seconds).ok().map(stamp)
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
        match value.as_str().and_then(|raw| {
            OffsetDateTime::parse(raw.trim(), &Rfc3339)
                .ok()
                .map(|_| raw.trim().to_owned())
        }) {
            Some(at) => Some(at),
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
    let order_at = times("order_at");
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
        order_at,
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

/// The sequence of each managed answer `feed.list` lists, by source and listed id: it orders
/// two answers to one id given in the same second.
pub(super) type Sequences = HashMap<(String, String), u64>;

/// Whether the card asks the owner something: actions, or text.
pub(super) fn asks(card: &serde_json::Value) -> bool {
    card["actions"]
        .as_array()
        .is_some_and(|actions| !actions.is_empty())
        || card.get("input").is_some_and(|input| !input.is_null())
}

/// Whether the card's question can still be answered at `now` (Unix seconds): it asks, its
/// publisher did not settle it, and it has not expired.
pub(super) fn answerable(card: &serde_json::Value, now: i64) -> bool {
    asks(card)
        && card.get("outcome").is_none_or(serde_json::Value::is_null)
        && card["expires"]
            .as_str()
            .and_then(parse_time)
            .is_none_or(|expires| now < expires)
}

/// One card of a thread as `feed.list` found it.
struct Member<'a> {
    modified: SystemTime,
    card: &'a FeedCardInfo,
    parsed: Option<serde_json::Value>,
    generation: Option<String>,
    answer: Option<String>,
    /// When the owner answered, in Unix seconds.
    answered: Option<i64>,
    /// A managed answer's sequence among the answers to its id.
    sequence: Option<u64>,
    /// The round herdr numbered the question (`round` in a card `feed.reopen` wrote).
    numbered: Option<u64>,
    live: bool,
    /// The card asks something or was answered: it is a round.
    round: bool,
}

impl<'a> Member<'a> {
    fn new(modified: SystemTime, card: &'a FeedCardInfo, sequences: &Sequences) -> Self {
        let parsed = card
            .card
            .as_deref()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok());
        let generation = card
            .question
            .as_ref()
            .map(|question| question.generation.clone())
            .or_else(|| {
                parsed.as_ref()?["receipt_generation"]
                    .as_str()
                    .filter(|generation| is_name(generation))
                    .map(str::to_owned)
            });
        let answer = card
            .answer
            .clone()
            .or_else(|| card.reply.as_deref().and_then(answer_of));
        let answered = card
            .reply
            .as_deref()
            .and_then(answered_at)
            .or_else(|| answer.as_deref().and_then(answer_time));
        let asks = parsed.as_ref().is_some_and(asks);
        Self {
            modified,
            live: !card.id.contains('/'),
            round: answer.is_some() || card.reply.is_some() || asks,
            sequence: sequences
                .get(&(card.source.clone(), card.id.clone()))
                .copied(),
            numbered: parsed.as_ref().and_then(|card| card["round"].as_u64()),
            card,
            parsed,
            generation,
            answer,
            answered,
        }
    }

    /// The card's own `date`, else when its file was written.
    fn dated(&self) -> i64 {
        self.parsed
            .as_ref()
            .and_then(|card| card["date"].as_str())
            .and_then(parse_time)
            .unwrap_or_else(|| seconds(self.modified))
    }
}

/// A thread worked out from its members.
struct Built {
    head: usize,
    /// The members that are rounds, oldest first.
    rounds: Vec<usize>,
    /// Each round's asked time.
    asked: Vec<Option<i64>>,
    work: Option<FeedWork>,
    work_error: Option<String>,
    bucket: FeedBucket,
    since: Option<i64>,
    updated: Option<i64>,
    priority: Option<serde_json::Number>,
    events: u32,
    last: Option<FeedTraceEvent>,
    closed: bool,
}

/// The card live under `id` when the listing left it out: a receipt-mode card whose
/// question was answered is listed as its answer, while its publisher keeps it and its
/// work up to date.
fn live_card(source: &Path, id: &str, members: &[Member<'_>]) -> Option<serde_json::Value> {
    if members.iter().any(|member| member.live) || !is_name(id) {
        return None;
    }
    read_capped(&source.join(format!("{id}.json")))
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())
}

/// A thread worked out from its members, its steps and (see [`live_card`]) the card live
/// under its id. Its work is the live card's: a thread with no live card has none.
fn build(members: &[Member<'_>], trace: &trace::Trace, live: Option<&serde_json::Value>) -> Built {
    // Answered rounds by when they were answered, then the open ones by when written. In
    // the same second, by herdr's numbering of the rounds, then by the answers' sequence,
    // and the live card's round last: it is the newest.
    let mut rounds: Vec<usize> = (0..members.len()).filter(|&at| members[at].round).collect();
    rounds.sort_by_key(|&at| {
        let member = &members[at];
        (
            member.answered.is_none(),
            member.answered.unwrap_or_else(|| seconds(member.modified)),
            member.numbered.unwrap_or(1),
            member.sequence.unwrap_or(0),
            member.live,
            member.card.id.clone(),
        )
    });
    let asked_steps: HashMap<&str, i64> = trace
        .events
        .iter()
        .filter(|event| event.kind == "asked")
        .filter_map(|event| Some((event.generation.as_deref()?, parse_time(&event.at)?)))
        .collect();
    let asked: Vec<Option<i64>> = rounds
        .iter()
        .map(|&at| {
            let member = &members[at];
            member
                .generation
                .as_deref()
                .and_then(|generation| asked_steps.get(generation).copied())
                .or_else(|| Some(member.dated()))
                .map(|asked| {
                    member
                        .answered
                        .map_or(asked, |answered| asked.min(answered))
                })
        })
        .collect();
    let head = members
        .iter()
        .position(|member| member.live)
        .or_else(|| rounds.last().copied())
        .unwrap_or(0);
    let head_member = &members[head];
    let live_parsed = if head_member.live {
        head_member.parsed.as_ref()
    } else {
        live
    };
    let (work, work_error) = match live_parsed
        .and_then(|card| card.get("work"))
        .filter(|work| !work.is_null())
    {
        Some(value) => parse_work(value),
        None => (None, None),
    };
    // Every round counts: an asker owing a receipt for any answer holds the thread, the
    // longest owed first; one still working on any answer keeps it moving.
    let answered_in = |states: &[FeedState]| {
        rounds
            .iter()
            .map(|&at| &members[at])
            .filter(|member| states.contains(&member.card.state))
            .map(|member| member.answered.unwrap_or_else(|| seconds(member.modified)))
            .collect::<Vec<i64>>()
    };
    let owed = answered_in(&[FeedState::Overdue, FeedState::Failed]);
    let working = answered_in(&[FeedState::AnsweredWaiting]);
    let open_round = rounds
        .iter()
        .rposition(|&at| members[at].card.state == FeedState::Unanswered);
    let head_card = head_member.card;
    let (bucket, since) = if head_card.state == FeedState::Unanswered || open_round.is_some() {
        (
            FeedBucket::NeedsYou,
            open_round.and_then(|round| asked[round]),
        )
    } else if work.as_ref().is_some_and(on_owner) {
        (
            FeedBucket::NeedsYou,
            work.as_ref()
                .and_then(|work| work.blocked_since.as_deref())
                .and_then(parse_time),
        )
    } else if !owed.is_empty() {
        (FeedBucket::Blocked, owed.iter().min().copied())
    } else if work
        .as_ref()
        .is_some_and(|work| work.state == FeedWorkState::Blocked)
    {
        let work = work.as_ref();
        (
            FeedBucket::Blocked,
            work.and_then(|work| work.blocked_since.as_deref().or(work.until.as_deref()))
                .and_then(parse_time),
        )
    } else if head_card.error.is_some() {
        (FeedBucket::Blocked, Some(seconds(head_member.modified)))
    } else if work
        .as_ref()
        .is_some_and(|work| work.state == FeedWorkState::Moving)
    {
        (
            FeedBucket::Moving,
            work.as_ref()
                .and_then(|work| work.progress_at.as_deref())
                .and_then(parse_time),
        )
    } else if !working.is_empty() {
        (FeedBucket::Moving, working.iter().max().copied())
    } else {
        (FeedBucket::Settled, None)
    };
    let steps: Vec<&FeedTraceEvent> = trace
        .events
        .iter()
        .filter(|event| event.kind != "asked")
        .collect();
    let last = steps
        .iter()
        .max_by_key(|event| (parse_time(&event.at), event.seq))
        .map(|event| (*event).clone());
    let mut updated: Option<i64> = None;
    let mut seen = |at: Option<i64>| {
        if let Some(at) = at {
            updated = Some(updated.map_or(at, |updated| updated.max(at)));
        }
    };
    for event in &trace.events {
        seen(parse_time(&event.at));
    }
    for &at in &rounds {
        let member = &members[at];
        seen(member.answered);
        seen(
            member
                .card
                .receipt
                .as_ref()
                .and_then(|receipt| parse_time(&receipt.at)),
        );
    }
    for asked in &asked {
        seen(*asked);
    }
    match &work {
        Some(work) => {
            seen(work.ended_at.as_deref().and_then(parse_time));
            seen(work.delivered_at.as_deref().and_then(parse_time));
        }
        None => seen(Some(head_member.dated())),
    }
    let newest_round_at = rounds.last().map(|&at| {
        members[at]
            .answered
            .or(asked[rounds.len() - 1])
            .unwrap_or(0)
    });
    let closed = last.as_ref().is_some_and(|last| {
        last.kind == "closed"
            && parse_time(&last.at).unwrap_or(i64::MIN) >= newest_round_at.unwrap_or(i64::MIN)
    });
    let since = match bucket {
        FeedBucket::Settled => updated,
        _ => since,
    };
    Built {
        head,
        priority: work.as_ref().and_then(|work| work.priority.clone()),
        rounds,
        asked,
        work,
        work_error,
        bucket,
        since,
        updated,
        events: steps.len() as u32,
        last,
        closed,
    }
}

/// Each member's round number, 1 for the oldest round; 0 for a member that is no round.
fn round_numbers(built: &Built, members: usize) -> Vec<u32> {
    let mut numbers = vec![0; members];
    for (number, &at) in built.rounds.iter().enumerate() {
        numbers[at] = number as u32 + 1;
    }
    numbers
}

fn summary(built: &Built, id: &str, head: bool, round: u32) -> FeedThreadSummary {
    FeedThreadSummary {
        id: id.to_owned(),
        head,
        round,
        rounds: built.rounds.len() as u32,
        events: built.events,
        updated_at: built.updated.and_then(time_stamp),
        last: built.last.clone(),
        closed: built.closed,
        bucket: built.bucket,
        since: built.since.and_then(time_stamp),
        priority: built.priority.clone(),
        work: built.work.clone(),
        work_error: built.work_error.clone(),
    }
}

/// Groups the listed cards by thread, in a stable order.
fn groups(found: &[(SystemTime, FeedCardInfo)]) -> BTreeMap<(String, String), Vec<usize>> {
    let mut groups: BTreeMap<(String, String), Vec<usize>> = BTreeMap::new();
    for (at, (_, card)) in found.iter().enumerate() {
        groups
            .entry((card.source.clone(), question_id(card)))
            .or_default()
            .push(at);
    }
    groups
}

/// Sets every listed card's `thread`: its round, its thread's bucket, the keys it sorts by
/// and the newest step. Heads are the cards a client shows; it folds the others into them.
pub(super) fn annotate(
    dir: &Path,
    found: &mut [(SystemTime, FeedCardInfo)],
    sequences: &Sequences,
) {
    let groups = groups(found);
    let mut summaries: Vec<(usize, FeedThreadSummary)> = Vec::new();
    let mut heads_by_source: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    for ((source, id), at) in &groups {
        let source_dir = dir.join(source);
        let trace = if is_name(id) {
            trace::read(&source_dir, id)
        } else {
            trace::Trace::default()
        };
        let members: Vec<Member<'_>> = at
            .iter()
            .map(|&at| Member::new(found[at].0, &found[at].1, sequences))
            .collect();
        let live = live_card(&source_dir, id, &members);
        let built = build(&members, &trace, live.as_ref());
        let numbers = round_numbers(&built, members.len());
        for (member, &index) in at.iter().enumerate() {
            let head = member == built.head;
            if head {
                heads_by_source
                    .entry(source.clone())
                    .or_default()
                    .push((index, id.clone()));
            }
            summaries.push((index, summary(&built, id, head, numbers[member])));
        }
    }
    for (index, summary) in summaries {
        found[index].1.thread = Some(summary);
    }
    for (source, heads) in heads_by_source {
        apply_order(&dir.join(&source), &source, found, &heads);
    }
}

/// Puts the listed cards in the owner's order: what needs the owner first, then what is
/// blocked, then what is moving, then what is settled. In the first three, by priority
/// (cards without one after); then questions newest first, blocks oldest first (with
/// scheduled waits after, soonest first) and moving work by its newest progress. What is
/// settled goes newest first. A thread's cards stay together, its head first, then its
/// rounds newest first.
pub(super) fn sort(found: &mut [(SystemTime, FeedCardInfo)]) {
    let mut newest: HashMap<(String, String), SystemTime> = HashMap::new();
    for (modified, card) in found.iter() {
        let at = newest
            .entry((card.source.clone(), question_id(card)))
            .or_insert(*modified);
        *at = (*at).max(*modified);
    }
    let newest_of = |card: &FeedCardInfo| {
        newest
            .get(&(card.source.clone(), question_id(card)))
            .copied()
            .unwrap_or(SystemTime::UNIX_EPOCH)
    };
    found.sort_by(|(a_modified, a), (b_modified, b)| {
        let (Some(at), Some(bt)) = (a.thread.as_ref(), b.thread.as_ref()) else {
            return b_modified.cmp(a_modified);
        };
        rank(at.bucket)
            .cmp(&rank(bt.bucket))
            .then_with(|| within(at, bt))
            .then_with(|| newest_of(b).cmp(&newest_of(a)))
            .then_with(|| a.source.cmp(&b.source))
            .then_with(|| at.id.cmp(&bt.id))
            .then_with(|| bt.head.cmp(&at.head))
            .then_with(|| bt.round.cmp(&at.round))
            .then_with(|| b_modified.cmp(a_modified))
    });
}

fn rank(bucket: FeedBucket) -> u8 {
    match bucket {
        FeedBucket::NeedsYou => 0,
        FeedBucket::Blocked => 1,
        FeedBucket::Moving => 2,
        FeedBucket::Settled => 3,
    }
}

/// Two threads of one bucket, in the bucket's order.
fn within(a: &FeedThreadSummary, b: &FeedThreadSummary) -> std::cmp::Ordering {
    use std::cmp::Ordering;
    let time = |at: &Option<String>| at.as_deref().and_then(parse_time);
    // Something known before nothing; then `order` of the two.
    let known = |a: Option<i64>, b: Option<i64>, order: fn(&i64, &i64) -> Ordering| match (a, b) {
        (Some(a), Some(b)) => order(&a, &b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    let newest_first = |a: &i64, b: &i64| b.cmp(a);
    if a.bucket == FeedBucket::Settled {
        return known(time(&a.updated_at), time(&b.updated_at), newest_first);
    }
    let priority = |thread: &FeedThreadSummary| {
        thread
            .priority
            .as_ref()
            .and_then(serde_json::Number::as_f64)
    };
    let by_priority = match (priority(a), priority(b)) {
        (Some(a), Some(b)) => a.total_cmp(&b),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    };
    by_priority.then_with(|| match a.bucket {
        FeedBucket::Blocked => {
            let scheduled = |thread: &FeedThreadSummary| {
                thread
                    .work
                    .as_ref()
                    .and_then(|work| work.until.as_deref())
                    .and_then(parse_time)
            };
            match (scheduled(a), scheduled(b)) {
                (None, None) => known(time(&a.since), time(&b.since), i64::cmp),
                (Some(_), None) => Ordering::Greater,
                (None, Some(_)) => Ordering::Less,
                (Some(a), Some(b)) => a.cmp(&b),
            }
        }
        _ => known(time(&a.since), time(&b.since), newest_first),
    })
}

/// The owner's order of `source`'s cards, while it is newer than the order the publisher
/// last applied (the newest `work.order_at` of its cards, to the nanosecond): the cards it
/// names first, in its order, then the others by their own priority. Every round of a
/// thread shares its head's priority; other sources' cards are never touched.
fn apply_order(
    source_dir: &Path,
    source: &str,
    found: &mut [(SystemTime, FeedCardInfo)],
    heads: &[(usize, String)],
) {
    let precise = |at: &str| OffsetDateTime::parse(at, &Rfc3339).ok();
    let order = read_order(source_dir);
    let Some(order_at) = order.order_at.as_deref().and_then(precise) else {
        return;
    };
    let applied = heads
        .iter()
        .filter_map(|(index, _)| {
            found[*index]
                .1
                .thread
                .as_ref()?
                .work
                .as_ref()?
                .order_at
                .as_deref()
                .and_then(precise)
        })
        .max();
    if applied.is_some_and(|applied| applied >= order_at) {
        return;
    }
    let listed = order.order.len() as f64;
    let mut by_thread: HashMap<String, Option<serde_json::Number>> = HashMap::new();
    for (index, id) in heads {
        let Some(thread) = found[*index].1.thread.as_ref() else {
            continue;
        };
        let priority = match order.order.iter().position(|named| named == id) {
            Some(place) => Some(place as f64 + 1.0),
            None => thread
                .priority
                .as_ref()
                .and_then(serde_json::Number::as_f64)
                .map(|own| listed + own),
        };
        by_thread.insert(id.clone(), priority.and_then(number));
    }
    for (_, card) in found.iter_mut().filter(|(_, card)| card.source == source) {
        if let Some(thread) = card.thread.as_mut() {
            if let Some(priority) = by_thread.get(&thread.id) {
                thread.priority = priority.clone();
            }
        }
    }
}

/// `value` as JSON: a whole number as an integer, as a publisher writes one.
fn number(value: f64) -> Option<serde_json::Number> {
    if value.fract() == 0.0 && value.abs() < 9.0e15 {
        Some(serde_json::Number::from(value as i64))
    } else {
        serde_json::Number::from_f64(value)
    }
}

/// The thread `id` of `source` out of the cards `feed.list` would list, uncapped, with its
/// rounds and every step, recorded and derived. None when nothing of it is kept.
pub(super) fn thread(
    dir: &Path,
    found: &mut [(SystemTime, FeedCardInfo)],
    sequences: &Sequences,
    source: &str,
    id: &str,
) -> Option<FeedThread> {
    annotate(dir, found, sequences);
    let at: Vec<usize> = (0..found.len())
        .filter(|&at| found[at].1.source == source && question_id(&found[at].1) == id)
        .collect();
    let source_dir = dir.join(source);
    let trace = trace::read(&source_dir, id);
    if at.is_empty() {
        // Only steps are left: a thread with no card and no round.
        if trace.events.is_empty() && trace.unreadable == 0 {
            return None;
        }
        let mut events = trace.events;
        sort_events(&mut events);
        let truncated = events.len() > THREAD_MAX_EVENTS;
        if truncated {
            events.drain(..events.len() - THREAD_MAX_EVENTS);
        }
        return Some(FeedThread {
            source: source.to_owned(),
            id: id.to_owned(),
            head: None,
            bucket: FeedBucket::Settled,
            work: None,
            rounds: Vec::new(),
            events,
            unreadable: trace.unreadable,
            truncated,
        });
    }
    let members: Vec<Member<'_>> = at
        .iter()
        .map(|&at| Member::new(found[at].0, &found[at].1, sequences))
        .collect();
    let live = live_card(&source_dir, id, &members);
    let built = build(&members, &trace, live.as_ref());
    let numbers = round_numbers(&built, members.len());
    let round_of_generation: HashMap<&str, u32> = built
        .rounds
        .iter()
        .filter_map(|&member| Some((members[member].generation.as_deref()?, numbers[member])))
        .collect();
    let round_of_answer: HashMap<&str, u32> = built
        .rounds
        .iter()
        .filter_map(|&member| Some((members[member].answer.as_deref()?, numbers[member])))
        .collect();
    let mut events: Vec<FeedTraceEvent> = trace
        .events
        .iter()
        .cloned()
        .map(|mut event| {
            event.round = event
                .answer
                .as_deref()
                .and_then(|answer| round_of_answer.get(answer).copied())
                .or_else(|| {
                    event
                        .generation
                        .as_deref()
                        .and_then(|generation| round_of_generation.get(generation).copied())
                });
            event
        })
        .collect();
    let asked_recorded: Vec<&str> = trace
        .events
        .iter()
        .filter(|event| event.kind == "asked")
        .filter_map(|event| event.generation.as_deref())
        .collect();
    let mut rounds: Vec<FeedRound> = Vec::new();
    for (place, &member_at) in built.rounds.iter().enumerate() {
        let member = &members[member_at];
        let round = place as u32 + 1;
        let card = member.card;
        let parsed = member.parsed.as_ref();
        let title = parsed
            .and_then(|card| card["title"].as_str())
            .unwrap_or_default()
            .to_owned();
        let asked_at = built.asked[place].and_then(time_stamp);
        let recorded = member
            .generation
            .as_deref()
            .is_some_and(|generation| asked_recorded.contains(&generation));
        if !recorded {
            if let Some(at) = &asked_at {
                events.push(FeedTraceEvent {
                    seq: None,
                    at: at.clone(),
                    recorded_at: None,
                    kind: "asked".to_owned(),
                    by: asked_by(parsed, source),
                    text: if title.is_empty() {
                        "asked".to_owned()
                    } else {
                        title.clone()
                    },
                    round: Some(round),
                    generation: member.generation.clone(),
                    answer: None,
                    meta: BTreeMap::new(),
                    key: None,
                    derived: true,
                });
            }
        }
        if let (Some(reply), Some(answered)) = (card.reply.as_deref(), member.answered) {
            if let Some(at) = time_stamp(answered) {
                events.push(FeedTraceEvent {
                    seq: None,
                    at,
                    recorded_at: None,
                    kind: "answered".to_owned(),
                    by: "owner".to_owned(),
                    text: answer_text(parsed, reply),
                    round: Some(round),
                    generation: member.generation.clone(),
                    answer: member.answer.clone(),
                    meta: BTreeMap::new(),
                    key: None,
                    derived: true,
                });
            }
        }
        if let Some(receipt) = &card.receipt {
            let status = match receipt.status {
                crate::api::schema::FeedReceiptStatus::Done => "done",
                crate::api::schema::FeedReceiptStatus::Failed => "failed",
            };
            events.push(FeedTraceEvent {
                seq: None,
                at: receipt.at.clone(),
                recorded_at: None,
                kind: "receipt".to_owned(),
                by: receipt.by.clone(),
                text: format!("{status}: {}", receipt.text),
                round: Some(round),
                generation: member.generation.clone(),
                answer: member.answer.clone(),
                meta: BTreeMap::from([("status".to_owned(), status.to_owned())]),
                key: None,
                derived: true,
            });
        }
        rounds.push(FeedRound {
            round,
            generation: member.generation.clone(),
            card_id: card.id.clone(),
            card: card.card.clone(),
            reply: card.reply.clone(),
            answer: member.answer.clone(),
            state: card.state,
            receipt: card.receipt.clone(),
            asked_at,
            answered_at: member.answered.and_then(time_stamp),
        });
    }
    sort_events(&mut events);
    let mut truncated = false;
    if rounds.len() > THREAD_MAX_ROUNDS {
        rounds.drain(..rounds.len() - THREAD_MAX_ROUNDS);
        truncated = true;
    }
    let keep_cards = rounds.len().saturating_sub(THREAD_MAX_CARDS);
    for round in &mut rounds[..keep_cards] {
        if round.card.take().is_some() {
            truncated = true;
        }
    }
    if events.len() > THREAD_MAX_EVENTS {
        events.drain(..events.len() - THREAD_MAX_EVENTS);
        truncated = true;
    }
    let mut head = found[at[built.head]].1.clone();
    if let Some(thread) = head.thread.as_mut() {
        thread.head = true;
    }
    let head = Some(head);
    Some(FeedThread {
        source: source.to_owned(),
        id: id.to_owned(),
        bucket: head
            .as_ref()
            .and_then(|head| head.thread.as_ref())
            .map_or(FeedBucket::Settled, |thread| thread.bucket),
        work: built.work.clone(),
        head,
        rounds,
        events,
        unreadable: trace.unreadable,
        truncated,
    })
}

/// A thread's steps in the order they happened. Steps in the same second go by round, then
/// as one causes the next (asked again, asked, answered, receipt, then what came after),
/// then in the order recorded.
fn sort_events(events: &mut [FeedTraceEvent]) {
    let cause = |kind: &str| match kind {
        "reopened" => 0,
        "asked" => 1,
        "answered" => 2,
        "receipt" => 3,
        _ => 4,
    };
    events.sort_by_key(|event| {
        (
            parse_time(&event.at).unwrap_or(i64::MIN),
            event.round.unwrap_or(0),
            cause(&event.kind),
            event.seq,
        )
    });
}

/// Who asked: the asking agent, else the card's `by`, else its source.
pub(super) fn asked_by(card: Option<&serde_json::Value>, source: &str) -> String {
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

/// What the owner answered: the label of the action picked and their words.
fn answer_text(card: Option<&serde_json::Value>, reply: &str) -> String {
    let reply: serde_json::Value = serde_json::from_str(reply).unwrap_or_default();
    let action = reply["action"].as_str().map(|action| {
        card.and_then(|card| card["actions"].as_array())
            .and_then(|actions| {
                actions
                    .iter()
                    .find(|offered| offered["id"].as_str() == Some(action))
            })
            .and_then(|offered| offered["label"].as_str())
            .unwrap_or(action)
            .to_owned()
    });
    let words = reply["text"]
        .as_str()
        .map(str::trim)
        .filter(|words| !words.is_empty());
    match (action, words) {
        (Some(action), Some(words)) => format!("{action}: {words}"),
        (Some(action), None) => action,
        (None, Some(words)) => words.to_owned(),
        (None, None) => "answered".to_owned(),
    }
}

/// Whether the thread `id` of `source` keeps its old rounds past [`ANSWERED_KEEP`]: a step
/// was recorded on it since `oldest`, its live card's work still goes on, or its live card
/// asks a question that can still be answered and no kept answer answers.
pub(super) fn keeps(source: &Path, id: &str, oldest: i64, now: OffsetDateTime) -> bool {
    if !is_name(id) {
        return false;
    }
    if trace::modified(source, id).is_some_and(|at| seconds(at) > oldest) {
        return true;
    }
    let cards: Vec<(serde_json::Value, Option<i64>)> = [
        source.join(format!("{id}.json")),
        receipts::waiting_dir(source).join(format!("{id}.json")),
    ]
    .iter()
    .filter_map(|path| {
        let card = serde_json::from_str(&read_capped(path).ok()?).ok()?;
        let modified = std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok()
            .map(seconds);
        Some((card, modified))
    })
    .collect();
    if cards
        .iter()
        .any(|(card, modified)| work_going(card, *modified, oldest))
    {
        return true;
    }
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let reply = std::fs::read_to_string(source.join(format!("{id}{REPLY_SUFFIX}"))).ok();
    cards.iter().any(|(card, _)| {
        answerable(card, now.unix_timestamp()) && {
            let generation = card["receipt_generation"].as_str();
            let answered = generation.is_some_and(|generation| {
                receipts::answers(source, source_name, id)
                    .iter()
                    .any(|answer| answer.generation == generation)
                    || kept_answers(source, id)
                        .iter()
                        .any(|kept| kept.generation.as_deref() == Some(generation))
            });
            !answered
                && !reply
                    .as_deref()
                    .is_some_and(|reply| reply_answers(reply, generation))
        }
    })
}

/// Whether a card's work still goes on: it is not done, or it ended since `oldest` (by its
/// times, else by when its card was last written).
fn work_going(card: &serde_json::Value, modified: Option<i64>, oldest: i64) -> bool {
    let Some(value) = card.get("work").filter(|work| !work.is_null()) else {
        return false;
    };
    let (Some(work), _) = parse_work(value) else {
        return false;
    };
    work.state != FeedWorkState::Done
        || [&work.ended_at, &work.delivered_at, &work.progress_at]
            .into_iter()
            .flatten()
            .filter_map(|at| parse_time(at))
            .max()
            .or(modified)
            .is_some_and(|ended| ended > oldest)
}

/// Whether anything of the thread `id` of `source` is kept: its live card or question, an
/// answer herdr keeps (one this herdr can't read included), or a recorded step.
pub(super) fn exists(source: &Path, id: &str) -> bool {
    source.join(format!("{id}.json")).is_file()
        || receipts::waiting_dir(source)
            .join(format!("{id}.json"))
            .is_file()
        || receipts::has_records(source, id)
        || !kept_answers(source, id).is_empty()
        || trace::path(source, id).is_file()
}

/// A round of the thread, for binding a step to it: its generation and answer.
pub(super) struct RoundRef {
    pub(super) generation: Option<String>,
    pub(super) answer: Option<String>,
}

/// An answer to a card, kept either way, as a round to bind a step to.
struct Answer {
    token: String,
    generation: Option<String>,
    at: i64,
    numbered: u64,
    sequence: u64,
}

/// The round a step on `id` belongs to: the one `answer` answered, else the one asked as
/// `generation`, else the newest: the question live under the id (none for a question
/// that names no generation: the step is left unbound), else the newest answer.
pub(super) fn resolve_round(
    source: &Path,
    source_name: &str,
    id: &str,
    answer: Option<&str>,
    generation: Option<&str>,
    now: OffsetDateTime,
) -> Result<RoundRef, ErrorBody> {
    let answers: Vec<Answer> = receipts::answers(source, source_name, id)
        .into_iter()
        .map(|answer| Answer {
            at: answer_time(&answer.answer).unwrap_or(0),
            numbered: answer.round.unwrap_or(1),
            sequence: answer.sequence,
            generation: Some(answer.generation),
            token: answer.answer,
        })
        .chain(kept_answers(source, id).into_iter().map(|kept| Answer {
            at: kept.at,
            numbered: kept.round.unwrap_or(1),
            sequence: 0,
            generation: kept.generation,
            token: kept.answer,
        }))
        .collect();
    let newest = |answers: &mut dyn Iterator<Item = &Answer>| {
        answers
            .max_by_key(|answer| (answer.at, answer.numbered, answer.sequence))
            .map(|answer| answer.token.clone())
    };
    let not_found = || {
        error(
            "feed_round_not_found",
            "no round of this card matches the answer or generation",
        )
    };
    if let Some(answer) = answer {
        let found = answers
            .iter()
            .find(|kept| kept.token == answer)
            .ok_or_else(not_found)?;
        return Ok(RoundRef {
            generation: found.generation.clone(),
            answer: Some(answer.to_owned()),
        });
    }
    let live = receipts::live_generation(source, id);
    if let Some(generation) = generation {
        let answered = newest(
            &mut answers
                .iter()
                .filter(|answer| answer.generation.as_deref() == Some(generation)),
        );
        if answered.is_none() && live.as_deref() != Some(generation) {
            return Err(not_found());
        }
        return Ok(RoundRef {
            generation: Some(generation.to_owned()),
            answer: answered,
        });
    }
    if let Some(live) = live {
        let answer = newest(
            &mut answers
                .iter()
                .filter(|answer| answer.generation.as_deref() == Some(live.as_str())),
        );
        return Ok(RoundRef {
            generation: Some(live),
            answer,
        });
    }
    // A question live under the id that names no generation is a round of its own, which
    // no answer kept yet belongs to.
    let unnamed = read_capped(&source.join(format!("{id}.json")))
        .ok()
        .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok())
        .is_some_and(|card| {
            let reply = std::fs::read_to_string(source.join(format!("{id}{REPLY_SUFFIX}"))).ok();
            answerable(&card, now.unix_timestamp()) && reply.is_none()
        });
    if unnamed {
        return Ok(RoundRef {
            generation: None,
            answer: None,
        });
    }
    let token = newest(&mut answers.iter());
    Ok(RoundRef {
        generation: token.as_ref().and_then(|token| {
            answers
                .iter()
                .find(|answer| &answer.token == token)
                .and_then(|answer| answer.generation.clone())
        }),
        answer: token,
    })
}

/// An answer herdr kept the old way, as `.herdr/<answer>@<id>.json` beside its reply.
pub(super) struct KeptAnswer {
    pub(super) answer: String,
    /// The generation its card asked.
    pub(super) generation: Option<String>,
    /// When it was given, in Unix seconds.
    pub(super) at: i64,
    /// The round herdr numbered its question.
    pub(super) round: Option<u64>,
}

/// The answers herdr kept of exactly `id` the old way, each with both its card and its
/// reply (one staged and never published is not an answer).
pub(super) fn kept_answers(source: &Path, id: &str) -> Vec<KeptAnswer> {
    let state = source.join(STATE_DIR);
    names(&state)
        .into_iter()
        .filter_map(|file| {
            let (answer, rest) = file.split_once('@')?;
            if rest.strip_suffix(".json")? != id {
                return None;
            }
            let at = answer_time(answer)?;
            if !state.join(format!("{answer}@{id}{REPLY_SUFFIX}")).is_file() {
                return None;
            }
            let card = read_capped(&state.join(&file))
                .ok()
                .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
            Some(KeptAnswer {
                answer: answer.to_owned(),
                generation: card.as_ref().and_then(|card| {
                    card["receipt_generation"]
                        .as_str()
                        .filter(|generation| is_name(generation))
                        .map(str::to_owned)
                }),
                round: card.as_ref().and_then(|card| card["round"].as_u64()),
                at,
            })
        })
        .collect()
}

/// Drops what herdr keeps for threads of `source` nothing else is kept of any more: their
/// timelines, once no step came since `oldest`, and its record of the cards it wrote.
pub(super) fn prune_traces(source: &Path, oldest: i64) {
    let nothing_else = |id: &str| {
        !source.join(format!("{id}.json")).exists()
            && !receipts::waiting_dir(source)
                .join(format!("{id}.json"))
                .exists()
            && !receipts::has_records(source, id)
            && kept_answers(source, id).is_empty()
    };
    for id in trace::ids(source) {
        let gone = || {
            trace::modified(source, &id).is_some_and(|at| seconds(at) <= oldest)
                && nothing_else(&id)
        };
        if gone() {
            trace::remove_if(source, &id, gone);
        }
    }
    for id in work::owned(source) {
        if nothing_else(&id) && !trace::path(source, &id).exists() {
            work::disown(source, &id);
        }
    }
}

#[cfg(test)]
mod tests;
