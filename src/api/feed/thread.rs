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

/// An RFC 3339 time in Unix nanoseconds.
fn precise(at: &str) -> Option<i128> {
    OffsetDateTime::parse(at, &Rfc3339)
        .ok()
        .map(OffsetDateTime::unix_timestamp_nanos)
}

fn nanos(time: SystemTime) -> i128 {
    match time.duration_since(SystemTime::UNIX_EPOCH) {
        Ok(since) => since.as_nanos() as i128,
        Err(before) => -(before.duration().as_nanos() as i128),
    }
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
    /// The same, to the nanosecond where herdr recorded it.
    answered_ns: Option<i128>,
    /// A managed answer's sequence among the answers to its id.
    sequence: Option<u64>,
    /// The round herdr numbered the question (`round` in a card herdr asked again).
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
        let answered_ns = answered.map(|second| {
            card.reply
                .as_deref()
                .map_or(i128::from(second) * NANOS, |reply| {
                    super::answered_ns(reply, answer.as_deref().unwrap_or_default())
                })
        });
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
            answered_ns,
        }
    }

    /// When it was asked as far as its card says, to the nanosecond: its `date`, else when
    /// its file was written; never after its answer.
    fn asked_ns(&self) -> i128 {
        let asked = stated_ns(self.parsed.as_ref()).unwrap_or_else(|| nanos(self.modified));
        self.answered_ns
            .map_or(asked, |answered| asked.min(answered))
    }

    /// The owner's words in its reply, or what they chose.
    fn reply_text(&self) -> String {
        self.card.reply.as_deref().map_or_else(
            || "answered".to_owned(),
            |reply| answer_text(self.parsed.as_ref(), reply),
        )
    }
}

/// The `date` a card states, to the nanosecond.
fn stated_ns(card: Option<&serde_json::Value>) -> Option<i128> {
    card.and_then(|card| card["date"].as_str())
        .and_then(precise)
}

/// Unix nanoseconds as RFC 3339, to the nanosecond.
fn stamp_ns(at: i128) -> String {
    OffsetDateTime::from_unix_timestamp_nanos(at)
        .ok()
        .and_then(|at| at.format(&Rfc3339).ok())
        .unwrap_or_default()
}

fn second_of(at: i128) -> i64 {
    at.div_euclid(NANOS) as i64
}

/// Members in the order they happened when nothing better is known: answered ones by when
/// (in one second, by herdr's numbering of the rounds, then the answers' sequence), then
/// open ones by when written, the live card last.
fn in_order(members: &[Member<'_>], mut chosen: Vec<usize>) -> Vec<usize> {
    chosen.sort_by_key(|&at| {
        let member = &members[at];
        (
            member.answered.is_none(),
            member.answered_ns.unwrap_or_else(|| nanos(member.modified)),
            member.numbered.unwrap_or(1),
            member.sequence.unwrap_or(0),
            member.live,
            member.card.id.clone(),
        )
    });
    chosen
}

/// One step of a thread, with the member (round) it is about.
#[derive(Clone)]
struct Step {
    event: FeedTraceEvent,
    member: Option<usize>,
}

/// What goes first among derived steps of one moment: a question before its answer, an
/// answer before its receipt, then the rest.
fn cause(kind: &str) -> u8 {
    match kind {
        "reopened" => 0,
        "asked" => 1,
        "answered" => 2,
        "receipt" => 3,
        _ => 4,
    }
}

fn receipt_status(receipt: &crate::api::schema::FeedReceipt) -> &'static str {
    match receipt.status {
        crate::api::schema::FeedReceiptStatus::Done => "done",
        crate::api::schema::FeedReceiptStatus::Failed => "failed",
    }
}

/// A thread's steps in their order of record. What herdr recorded on its timeline (the
/// steps callers sent and, from this version on, each round it saw asked, each answer it
/// saved and each receipt it recorded) goes in the order recorded. What happened before
/// herdr recorded such things (rounds answered and receipts taken by an older herdr) is
/// derived from what herdr keeps, ordered by time, and goes among the recorded steps by
/// time; such a step is `derived`.
fn timeline(
    members: &[Member<'_>],
    rounds: &[usize],
    trace: &trace::Trace,
    source: &str,
) -> Vec<Step> {
    let recorded = |kind: &str, wanted: &dyn Fn(&FeedTraceEvent) -> bool| {
        trace
            .events
            .iter()
            .any(|event| event.kind == kind && wanted(event))
    };
    let mut derived: Vec<(i128, u8, usize, FeedTraceEvent)> = Vec::new();
    let step =
        |at: i128, kind: &str, by: String, text: String, member: &Member<'_>| FeedTraceEvent {
            seq: None,
            at: stamp_ns(at),
            recorded_at: None,
            kind: kind.to_owned(),
            by,
            text,
            round: None,
            generation: member.generation.clone(),
            answer: None,
            meta: BTreeMap::new(),
            key: None,
            derived: true,
        };
    for &at in rounds {
        let member = &members[at];
        let generation = member.generation.as_deref();
        if !generation.is_some_and(|generation| {
            recorded("asked", &|event| {
                event.generation.as_deref() == Some(generation)
            })
        }) {
            let title = member
                .parsed
                .as_ref()
                .and_then(|card| card["title"].as_str())
                .filter(|title| !title.trim().is_empty())
                .unwrap_or("asked")
                .to_owned();
            let when = member.asked_ns();
            let asked = step(
                when,
                "asked",
                asked_by(member.parsed.as_ref(), source),
                title,
                member,
            );
            derived.push((when, cause("asked"), at, asked));
        }
        let answer = member.answer.as_deref();
        let is_answer =
            |event: &FeedTraceEvent| answer.is_some() && event.answer.as_deref() == answer;
        if let (Some(_), Some(when)) = (member.card.reply.as_deref(), member.answered_ns) {
            if !recorded("answered", &is_answer) {
                let mut answered = step(
                    when,
                    "answered",
                    "owner".to_owned(),
                    member.reply_text(),
                    member,
                );
                answered.answer = member.answer.clone();
                derived.push((when, cause("answered"), at, answered));
            }
        }
        if let Some(receipt) = &member.card.receipt {
            let status = receipt_status(receipt);
            // herdr records every receipt it takes: one recorded for the answer means the
            // rest are too.
            if !recorded("receipt", &is_answer) {
                // Never before the answer it is for.
                let when = precise(&receipt.at)
                    .unwrap_or(i128::MIN)
                    .max(member.answered_ns.unwrap_or(i128::MIN));
                let mut taken = step(
                    when,
                    "receipt",
                    receipt.by.clone(),
                    format!("{status}: {}", receipt.text),
                    member,
                );
                taken.at = receipt.at.clone();
                taken.answer = member.answer.clone();
                taken.meta = BTreeMap::from([("status".to_owned(), status.to_owned())]);
                derived.push((when, cause("receipt"), at, taken));
            }
        }
    }
    derived.sort_by_key(|(when, cause, at, _)| {
        let member = &members[*at];
        (
            *when,
            *cause,
            member.numbered.unwrap_or(1),
            member.sequence.unwrap_or(0),
        )
    });
    // The round a recorded step is about: by its answer, else the newest round asked under
    // its generation.
    let member_of = |event: &FeedTraceEvent| -> Option<usize> {
        if let Some(answer) = event.answer.as_deref() {
            return rounds
                .iter()
                .copied()
                .find(|&at| members[at].answer.as_deref() == Some(answer));
        }
        let generation = event.generation.as_deref()?;
        rounds
            .iter()
            .copied()
            .filter(|&at| members[at].generation.as_deref() == Some(generation))
            .max_by_key(|&at| {
                let member = &members[at];
                (member.live, member.answered_ns)
            })
    };
    let recorded: Vec<Step> = trace
        .events
        .iter()
        .map(|event| Step {
            member: member_of(event),
            event: event.clone(),
        })
        .collect();
    // What happened before the timeline began goes first, by time; what nobody recorded
    // since (a question no push or step has recorded yet) after what was, by time. A step's
    // own `at` never moves it.
    let began = trace
        .events
        .iter()
        .filter_map(|event| precise(event.recorded_at.as_deref().unwrap_or(&event.at)))
        .min();
    let (before, after): (Vec<_>, Vec<_>) = derived
        .into_iter()
        .partition(|(when, ..)| began.is_none_or(|began| *when < began));
    let wrap = |(_, _, member, event): (i128, u8, usize, FeedTraceEvent)| Step {
        event,
        member: Some(member),
    };
    before
        .into_iter()
        .map(wrap)
        .chain(recorded)
        .chain(after.into_iter().map(wrap))
        .collect()
}

/// A thread worked out from its members.
struct Built {
    head: usize,
    /// The members that are rounds, oldest first.
    rounds: Vec<usize>,
    /// Each round's asked time, in Unix seconds.
    asked: Vec<Option<i64>>,
    /// Its steps in their order of record, each with its round number.
    steps: Vec<Step>,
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

/// The card live under a thread's id when the listing left it out, with when its file
/// was written.
struct Live {
    card: serde_json::Value,
    modified: SystemTime,
}

/// The card live under `id` when the listing left it out: a receipt-mode card whose
/// question was answered is listed as its answer, while its publisher keeps it and its
/// work up to date.
fn live_card(source: &Path, id: &str, members: &[Member<'_>]) -> Option<Live> {
    if members.iter().any(|member| member.live) || !is_name(id) {
        return None;
    }
    let path = source.join(format!("{id}.json"));
    let modified = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()?;
    let card = read_capped(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())?;
    Some(Live { card, modified })
}

/// A thread worked out from its members, its timeline and (see [`live_card`]) the card live
/// under its id. Its work, and the date it states, are the live card's: a thread with no
/// live card has no work.
fn build(members: &[Member<'_>], trace: &trace::Trace, live: Option<&Live>, source: &str) -> Built {
    let candidates = in_order(
        members,
        (0..members.len()).filter(|&at| members[at].round).collect(),
    );
    let mut steps = timeline(members, &candidates, trace, source);
    // Rounds go in the order their first step was recorded.
    let mut first: HashMap<usize, usize> = HashMap::new();
    for (index, step) in steps.iter().enumerate() {
        if let Some(member) = step.member {
            first.entry(member).or_insert(index);
        }
    }
    let mut rounds = candidates.clone();
    rounds.sort_by_key(|at| {
        (
            first.get(at).copied().unwrap_or(usize::MAX),
            candidates.iter().position(|candidate| candidate == at),
        )
    });
    let numbers: HashMap<usize, u32> = rounds
        .iter()
        .enumerate()
        .map(|(place, &at)| (at, place as u32 + 1))
        .collect();
    for step in &mut steps {
        step.event.round = step.member.and_then(|member| numbers.get(&member).copied());
    }
    let asked: Vec<Option<i64>> = rounds
        .iter()
        .map(|&at| {
            steps
                .iter()
                .find(|step| step.member == Some(at) && step.event.kind == "asked")
                .and_then(|step| precise(&step.event.at))
                .map(second_of)
        })
        .collect();
    let head = members
        .iter()
        .position(|member| member.live)
        .or_else(|| rounds.last().copied())
        .unwrap_or(0);
    let head_member = &members[head];
    // The card the thread's publisher keeps: the head when it is live, else the live card;
    // with neither, the newest round's card dates the thread, and there is no work.
    let (current, current_modified, kept_live) = match (head_member.live, live) {
        (false, Some(live)) => (Some(&live.card), live.modified, true),
        (live, _) => (head_member.parsed.as_ref(), head_member.modified, live),
    };
    let current_dated = stated_ns(current)
        .map(second_of)
        .unwrap_or_else(|| seconds(current_modified));
    let (work, work_error) = match current
        .filter(|_| kept_live)
        .and_then(|card| card.get("work"))
        .filter(|work| !work.is_null())
    {
        Some(value) => parse_work(value),
        None => (None, None),
    };
    // Every round counts: an asker owing a receipt for any of them holds the thread, the
    // longest owed first; one still working on any keeps it moving.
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
    let newest_step = trace
        .events
        .iter()
        .filter_map(|event| parse_time(&event.at))
        .max();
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
        // Its newest progress: what the work says, else the newest step, else its card.
        (
            FeedBucket::Moving,
            work.as_ref()
                .and_then(|work| work.progress_at.as_deref())
                .and_then(parse_time)
                .or(newest_step)
                .or(Some(current_dated)),
        )
    } else if !working.is_empty() {
        (FeedBucket::Moving, working.iter().max().copied())
    } else {
        (FeedBucket::Settled, None)
    };
    let mut updated: Option<i64> = None;
    let mut seen = |at: Option<i64>| {
        if let Some(at) = at {
            updated = Some(updated.map_or(at, |updated| updated.max(at)));
        }
    };
    for step in &steps {
        seen(precise(&step.event.at).map(second_of));
    }
    if let Some(work) = &work {
        for at in [&work.ended_at, &work.delivered_at, &work.progress_at] {
            seen(at.as_deref().and_then(parse_time));
        }
    }
    // The date its card states counts; when its file was written, only when nothing else
    // says when it last moved.
    seen(stated_ns(current).map(second_of));
    let updated = updated.or_else(|| Some(seconds(current_modified)));
    // Closed by its newest `closed` step, unless after it in the timeline a round was
    // answered, asked again, or seen asked; other steps leave it closed. A question known
    // only from its card (a derived `asked`, placed by the card's date or file time) does
    // not reopen it: a publisher editing its card is no new question.
    let closed = steps
        .iter()
        .rposition(|step| step.event.kind == "closed")
        .is_some_and(|closed| {
            steps
                .iter()
                .rposition(|step| match step.event.kind.as_str() {
                    "answered" | "reopened" => true,
                    "asked" => !step.event.derived,
                    _ => false,
                })
                .is_none_or(|activity| closed > activity)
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
        steps,
        work,
        work_error,
        bucket,
        since,
        updated,
        events: trace.events.len() as u32,
        last: trace.events.last().cloned(),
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
        let built = build(&members, &trace, live.as_ref(), source);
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
/// names first, ranked 1 to n in its order, then the others with a priority of their own,
/// after every card it names, in their own order. Every round of a thread shares its head's
/// priority; other sources' cards are never touched.
fn apply_order(
    source_dir: &Path,
    source: &str,
    found: &mut [(SystemTime, FeedCardInfo)],
    heads: &[(usize, String)],
) {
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
    let own = |index: usize| {
        found[index]
            .1
            .thread
            .as_ref()?
            .priority
            .as_ref()
            .and_then(serde_json::Number::as_f64)
    };
    // The priorities of the cards it does not name, each ranked once, lowest first.
    let mut others: Vec<f64> = heads
        .iter()
        .filter(|(_, id)| !order.order.contains(id))
        .filter_map(|(index, _)| own(*index))
        .collect();
    others.sort_by(f64::total_cmp);
    others.dedup_by(|a, b| a.total_cmp(b).is_eq());
    let listed = order.order.len();
    let mut by_thread: HashMap<String, Option<serde_json::Number>> = HashMap::new();
    for (index, id) in heads {
        let priority = match order.order.iter().position(|named| named == id) {
            Some(place) => Some(place + 1),
            None => own(*index).and_then(|own| {
                others
                    .iter()
                    .position(|other| other.total_cmp(&own).is_eq())
                    .map(|rank| listed + rank + 1)
            }),
        };
        by_thread.insert(
            id.clone(),
            priority.map(|priority| serde_json::Number::from(priority as u64)),
        );
    }
    for (_, card) in found.iter_mut().filter(|(_, card)| card.source == source) {
        if let Some(thread) = card.thread.as_mut() {
            if let Some(priority) = by_thread.get(&thread.id) {
                thread.priority = priority.clone();
            }
        }
    }
}

/// The thread `id` of `source` out of the cards `feed.list` would list, uncapped, with its
/// rounds and every step, recorded and derived, in their order of record ([`timeline`]).
/// None when nothing of it is kept.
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
    let built = build(&members, &trace, live.as_ref(), source);
    let mut rounds: Vec<FeedRound> = built
        .rounds
        .iter()
        .enumerate()
        .map(|(place, &member_at)| {
            let member = &members[member_at];
            let card = member.card;
            FeedRound {
                round: place as u32 + 1,
                generation: member.generation.clone(),
                card_id: card.id.clone(),
                card: card.card.clone(),
                reply: card.reply.clone(),
                answer: member.answer.clone(),
                state: card.state,
                receipt: card.receipt.clone(),
                asked_at: built.asked[place].and_then(time_stamp),
                answered_at: member.answered.and_then(time_stamp),
            }
        })
        .collect();
    let mut events: Vec<FeedTraceEvent> =
        built.steps.iter().map(|step| step.event.clone()).collect();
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
    Some(FeedThread {
        source: source.to_owned(),
        id: id.to_owned(),
        bucket: head
            .thread
            .as_ref()
            .map_or(FeedBucket::Settled, |thread| thread.bucket),
        head: Some(head),
        work: built.work.clone(),
        rounds,
        events,
        unreadable: trace.unreadable,
        truncated,
    })
}

/// Records the question `card` (as written at `written`) asked under `id` of `source`, once,
/// when it asks something and names its round by a generation.
pub(super) fn record_question(
    log: &trace::Log<'_>,
    source: &Path,
    id: &str,
    card: &serde_json::Value,
    written: OffsetDateTime,
    now: OffsetDateTime,
) {
    let Some(generation) = card["receipt_generation"]
        .as_str()
        .filter(|generation| is_name(generation))
    else {
        return;
    };
    if !asks(card) {
        return;
    }
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if let Err(err) = log.asked(
        id,
        generation,
        &asked_by(Some(card), source_name),
        card["title"].as_str().unwrap_or_default(),
        written,
        now,
    ) {
        tracing::warn!(id = %id, error = %err.message, "feed: couldn't record a question asked");
    }
}

/// Records the question live under `id` of `source` now as asked, when nothing yet
/// answered it: what follows from it (a publisher's step) then goes after it. A round
/// answered before herdr recorded timelines is history, derived when read, not asked anew.
pub(super) fn record_live_question(
    log: &trace::Log<'_>,
    source: &Path,
    id: &str,
    now: OffsetDateTime,
) {
    if !is_name(id) {
        return;
    }
    let live = [
        (
            receipts::waiting_dir(source).join(format!("{id}.json")),
            false,
        ),
        (source.join(format!("{id}.json")), true),
    ]
    .into_iter()
    .find_map(|(path, public)| {
        let card: serde_json::Value = serde_json::from_str(&read_capped(&path).ok()?).ok()?;
        let written = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .map_or(now, OffsetDateTime::from);
        Some((card, written, public))
    });
    let Some((card, written, public)) = live else {
        return;
    };
    let Some(generation) = card["receipt_generation"].as_str() else {
        return;
    };
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let answered = receipts::answers(source, source_name, id)
        .iter()
        .any(|answer| answer.generation == generation)
        || kept_answers(source, id)
            .iter()
            .any(|kept| kept.generation.as_deref() == Some(generation))
        || (public && source.join(format!("{id}{REPLY_SUFFIX}")).exists());
    if !answered {
        record_question(log, source, id, &card, written, now);
    }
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
pub(super) fn answer_text(card: Option<&serde_json::Value>, reply: &str) -> String {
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
/// asks a question that can still be answered and was not.
pub(super) fn keeps(source: &Path, id: &str, oldest: i64, now: OffsetDateTime) -> bool {
    if !is_name(id) {
        return false;
    }
    // A step lately, or an answer still owing its receipt however old: the thread goes on.
    if trace::newest(source, id).is_some_and(|at| at > oldest)
        || receipts::has_unresolved(source, id)
    {
        return true;
    }
    // The card in the source folder, beside which a reply answers it, and the question in
    // herdr's, which is never beside one.
    let cards: Vec<(serde_json::Value, Option<i64>, bool)> = [
        (source.join(format!("{id}.json")), true),
        (
            receipts::waiting_dir(source).join(format!("{id}.json")),
            false,
        ),
    ]
    .into_iter()
    .filter_map(|(path, public)| {
        let card = serde_json::from_str(&read_capped(&path).ok()?).ok()?;
        let modified = std::fs::metadata(&path)
            .and_then(|meta| meta.modified())
            .ok()
            .map(seconds);
        Some((card, modified, public))
    })
    .collect();
    if cards
        .iter()
        .any(|(card, modified, _)| work_going(card, *modified, oldest))
    {
        return true;
    }
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let replied = source.join(format!("{id}{REPLY_SUFFIX}")).exists();
    cards.iter().any(|(card, _, public)| {
        answerable(card, now.unix_timestamp())
            && !(*public && replied)
            && !card["receipt_generation"]
                .as_str()
                .is_some_and(|generation| {
                    receipts::answers(source, source_name, id)
                        .iter()
                        .any(|answer| answer.generation == generation)
                        || kept_answers(source, id)
                            .iter()
                            .any(|kept| kept.generation.as_deref() == Some(generation))
                })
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
    /// Where its `answered` step is in the timeline, when herdr recorded one: the order of
    /// record goes before any clock.
    logged: Option<u64>,
    at: i128,
    numbered: u64,
    sequence: u64,
}

/// The round a step on `id` belongs to: the one `answer` answered, else the one asked as
/// `generation`, else the newest round. That is the question live under the id, answered
/// or not, open or not. A card in the source folder with a reply beside it is the round
/// that reply answered; one that asks with no generation and no reply is an open round with
/// nothing to name it by, so the step is left unbound. With no question live, the newest
/// answer.
pub(super) fn resolve_round(
    source: &Path,
    source_name: &str,
    id: &str,
    answer: Option<&str>,
    generation: Option<&str>,
) -> Result<RoundRef, ErrorBody> {
    let recorded = trace::read(source, id);
    let logged = |token: &str| {
        recorded
            .events
            .iter()
            .filter(|event| event.kind == "answered" && event.answer.as_deref() == Some(token))
            .filter_map(|event| event.seq)
            .max()
    };
    let answers: Vec<Answer> = receipts::answers(source, source_name, id)
        .into_iter()
        .map(|answer| Answer {
            logged: logged(&answer.answer),
            at: answer.at_ns,
            numbered: answer.round.unwrap_or(1),
            sequence: answer.sequence,
            generation: Some(answer.generation),
            token: answer.answer,
        })
        .chain(kept_answers(source, id).into_iter().map(|kept| Answer {
            logged: logged(&kept.answer),
            at: kept.at_ns,
            numbered: 1,
            sequence: 0,
            generation: kept.generation,
            token: kept.answer,
        }))
        .collect();
    let newest = |answers: &mut dyn Iterator<Item = &Answer>| {
        answers
            .max_by_key(|answer| {
                (
                    answer.logged.is_some(),
                    answer.logged,
                    answer.at,
                    answer.numbered,
                    answer.sequence,
                )
            })
            .map(|answer| RoundRef {
                generation: answer.generation.clone(),
                answer: Some(answer.token.clone()),
            })
    };
    let unbound = || RoundRef {
        generation: None,
        answer: None,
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
    let rounds = || answers.iter();
    let live = receipts::live_generation(source, id);
    if let Some(generation) = generation {
        let answered =
            newest(&mut rounds().filter(|answer| answer.generation.as_deref() == Some(generation)));
        if answered.is_none() && live.as_deref() != Some(generation) {
            return Err(not_found());
        }
        return Ok(RoundRef {
            generation: Some(generation.to_owned()),
            answer: answered.and_then(|answered| answered.answer),
        });
    }
    let public_path = source.join(format!("{id}.json"));
    // The reply beside a card answers it, kept by herdr or not.
    let replied = || {
        std::fs::read_to_string(source.join(format!("{id}{REPLY_SUFFIX}")))
            .ok()
            .and_then(|reply| answer_of(&reply))
    };
    if let Some(live) = live {
        let answered = newest(
            &mut rounds().filter(|answer| answer.generation.as_deref() == Some(live.as_str())),
        )
        .and_then(|answered| answered.answer)
        .or_else(|| public_path.exists().then(replied).flatten());
        return Ok(RoundRef {
            generation: Some(live),
            answer: answered,
        });
    }
    if public_path.exists() {
        let replied = replied();
        let public = read_capped(&public_path)
            .ok()
            .and_then(|raw| serde_json::from_str::<serde_json::Value>(&raw).ok());
        if let Some(token) = replied {
            return Ok(RoundRef {
                generation: public.as_ref().and_then(|card| {
                    card["receipt_generation"]
                        .as_str()
                        .filter(|generation| is_name(generation))
                        .map(str::to_owned)
                }),
                answer: Some(token),
            });
        }
        if public.as_ref().is_none_or(asks) {
            return Ok(unbound());
        }
    }
    Ok(newest(&mut rounds()).unwrap_or_else(unbound))
}

/// An answer herdr kept of a thread the old way.
pub(super) struct KeptAnswer {
    pub(super) answer: String,
    /// The generation its card asked.
    pub(super) generation: Option<String>,
    /// When it was given, to the nanosecond where herdr recorded it.
    pub(super) at_ns: i128,
}

/// The answers herdr kept of exactly `id` the old way ([`super::load_kept`]).
pub(super) fn kept_answers(source: &Path, id: &str) -> Vec<KeptAnswer> {
    let state = source.join(STATE_DIR);
    names(&state)
        .into_iter()
        .filter_map(|file| {
            let (answer, rest) = file.split_once('@')?;
            if rest.strip_suffix(".json")? != id {
                return None;
            }
            let archive = super::load_kept(&state, answer, id)?;
            Some(KeptAnswer {
                answer: answer.to_owned(),
                generation: archive.card["receipt_generation"]
                    .as_str()
                    .filter(|generation| is_name(generation))
                    .map(str::to_owned),
                at_ns: super::answered_ns(&archive.reply, answer),
            })
        })
        .collect()
}

/// Drops the traces of threads with nothing else left (no live card or question, no kept
/// answer, readable or not) and no step since `oldest`.
pub(super) fn prune_traces(source: &Path, oldest: i64) {
    for id in trace::ids(source) {
        let gone = || {
            trace::newest(source, &id).is_some_and(|at| at <= oldest)
                && !source.join(format!("{id}.json")).exists()
                && !receipts::waiting_dir(source)
                    .join(format!("{id}.json"))
                    .exists()
                && !receipts::has_records(source, &id)
                && kept_answers(source, &id).is_empty()
        };
        if gone() {
            trace::remove_if(source, &id, gone);
        }
    }
}

#[cfg(test)]
mod tests;
