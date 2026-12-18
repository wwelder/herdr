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
        let answer = card.answer.clone().or_else(|| {
            card.reply
                .as_deref()
                .map(|reply| reply_token(reply, generation.as_deref()))
        });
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
}

/// The `date` a card states, to the nanosecond.
fn stated_ns(card: Option<&serde_json::Value>) -> Option<i128> {
    card.and_then(|card| card["date"].as_str())
        .and_then(precise)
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

/// One round of a thread as shown: its round on the timeline, the card `feed.list` lists
/// for it, or both.
struct RoundView {
    member: Option<usize>,
    log: Option<trace::Round>,
}

/// A thread worked out from its members and its timeline.
struct Built {
    head: usize,
    /// Its rounds: those on the timeline in their order of record, then any listed card that
    /// is a round the timeline has not got (a question with no generation, an answer this
    /// herdr can't read).
    rounds: Vec<RoundView>,
    /// Each round's asked and answered time, in Unix seconds.
    asked: Vec<Option<i64>>,
    answered: Vec<Option<i64>>,
    /// Its steps that stand, in their order of record, each with its round number.
    events: Vec<FeedTraceEvent>,
    work: Option<FeedWork>,
    work_error: Option<String>,
    bucket: FeedBucket,
    since: Option<i64>,
    updated: Option<i64>,
    priority: Option<serde_json::Number>,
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
    if members.iter().any(|member| member.live) || !is_card_name(id) {
        return None;
    }
    let path = source.join(format!("{id}.json"));
    let modified = std::fs::metadata(&path)
        .and_then(|meta| meta.modified())
        .ok()?;
    // Under exactly its name: another spelling is another card's.
    if !named_exactly(&path).unwrap_or(false) {
        return None;
    }
    let card = read_capped(&path)
        .ok()
        .and_then(|raw| serde_json::from_str(&raw).ok())?;
    Some(Live { card, modified })
}

/// When the first step of `kind` on round `segment` happened, in Unix seconds.
fn first_at(timeline: &trace::Timeline, segment: u64, kind: &str) -> Option<i64> {
    timeline
        .steps
        .iter()
        .find(|step| step.stands() && step.segment == segment && step.event.kind == kind)
        .and_then(|step| parse_time(&step.event.at))
}

/// A thread worked out from its members, its timeline and (see [`live_card`]) the card live
/// under its id. Its rounds and steps are the timeline's, in its order; the listed cards
/// say what each round's card, answer and state are. Its work, and the date it states, are
/// the live card's: a thread with no live card has no work.
fn build(
    members: &[Member<'_>],
    timeline: &trace::Timeline,
    live: Option<&Live>,
    now: OffsetDateTime,
) -> Built {
    // A round whose answer is still being finished counts, so its card stays on it; one with
    // nothing standing yet is shown only for a card that stands for it.
    let standing: Vec<u64> = timeline
        .standing_rounds()
        .iter()
        .map(|round| round.segment)
        .collect();
    let log_rounds: Vec<trace::Round> = timeline
        .rounds()
        .into_iter()
        .filter(|round| {
            standing.contains(&round.segment)
                || members.iter().any(|member| {
                    member
                        .answer
                        .as_ref()
                        .is_some_and(|answer| round.answers.contains(answer))
                })
        })
        .collect();
    let live_member = members.iter().position(|member| member.live);
    // A live question not answered yet is the newest round asked under its generation, while
    // that round has no answer.
    let live_round = live_member.and_then(|at| {
        let member = &members[at];
        if member.answer.is_some() {
            return None;
        }
        let generation = member.generation.as_deref()?;
        log_rounds
            .iter()
            .rposition(|round| round.generation.as_deref() == Some(generation))
            .filter(|&place| log_rounds[place].answers.is_empty())
    });
    let mut used = vec![false; members.len()];
    let mut rounds: Vec<RoundView> = Vec::new();
    for (place, round) in log_rounds.iter().enumerate() {
        let member = (0..members.len())
            .find(|&at| {
                !used[at]
                    && members[at]
                        .answer
                        .as_ref()
                        .is_some_and(|answer| round.answers.contains(answer))
            })
            .or_else(|| live_member.filter(|&at| live_round == Some(place) && !used[at]));
        if let Some(at) = member {
            used[at] = true;
        }
        rounds.push(RoundView {
            member,
            log: Some(round.clone()),
        });
    }
    let rest = in_order(
        members,
        (0..members.len())
            .filter(|&at| members[at].round && !used[at])
            .collect(),
    );
    rounds.extend(rest.into_iter().map(|at| RoundView {
        member: Some(at),
        log: None,
    }));
    let numbers: HashMap<u64, u32> = rounds
        .iter()
        .enumerate()
        .filter_map(|(place, view)| Some((view.log.as_ref()?.segment, place as u32 + 1)))
        .collect();
    let events = shown_events(timeline, &numbers);
    let asked: Vec<Option<i64>> = rounds
        .iter()
        .map(|view| {
            view.log
                .as_ref()
                .and_then(|round| first_at(timeline, round.segment, "asked"))
                .or_else(|| view.member.map(|at| second_of(members[at].asked_ns())))
        })
        .collect();
    let answered: Vec<Option<i64>> = rounds
        .iter()
        .map(|view| {
            view.member.and_then(|at| members[at].answered).or_else(|| {
                view.log
                    .as_ref()
                    .and_then(|round| first_at(timeline, round.segment, "answered"))
            })
        })
        .collect();
    let head = live_member
        .or_else(|| rounds.iter().rev().find_map(|view| view.member))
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
    // Every round counts, one only the timeline keeps too: an asker owing a receipt for any
    // of them holds the thread, the longest owed first; one still working on any keeps it
    // moving.
    let answered_in = |states: &[FeedState]| {
        rounds
            .iter()
            .enumerate()
            .filter_map(|(place, view)| match view.member {
                Some(at) => {
                    let member = &members[at];
                    states
                        .contains(&member.card.state)
                        .then(|| member.answered.unwrap_or_else(|| seconds(member.modified)))
                }
                None => {
                    let (_, _, state) = log_state(view.log.as_ref(), timeline, now);
                    states.contains(&state).then_some(answered[place]).flatten()
                }
            })
            .collect::<Vec<i64>>()
    };
    let owed = answered_in(&[FeedState::Overdue, FeedState::Failed]);
    let working = answered_in(&[FeedState::AnsweredWaiting]);
    let open_round = rounds.iter().rposition(|view| {
        view.member
            .is_some_and(|at| members[at].card.state == FeedState::Unanswered)
    });
    let head_card = head_member.card;
    let newest_step = events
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
    for event in &events {
        seen(parse_time(&event.at));
    }
    for at in asked.iter().chain(&answered) {
        seen(*at);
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
    // Closed by its newest `closed` step, unless after it in the timeline's order a round
    // was asked, asked again or answered; other steps leave it closed.
    let closed = events
        .iter()
        .rposition(|event| event.kind == "closed")
        .is_some_and(|closed| {
            events
                .iter()
                .rposition(|event| matches!(event.kind.as_str(), "answered" | "reopened" | "asked"))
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
        answered,
        events,
        work,
        work_error,
        bucket,
        since,
        updated,
        closed,
    }
}

/// The steps that stand, in their order of record, each with its round number, as every
/// response shows them ([`trace::Timeline::projected`]).
fn shown_events(timeline: &trace::Timeline, numbers: &HashMap<u64, u32>) -> Vec<FeedTraceEvent> {
    let withdrawn = timeline.withdrawn();
    timeline
        .steps
        .iter()
        .filter(|step| step.stands())
        .map(|step| {
            let mut event = trace::project(&step.event, &withdrawn);
            event.round = numbers.get(&step.segment).copied();
            event
        })
        .collect()
}

/// Each member's round number, 1 for the oldest round; 0 for a member that is no round.
fn round_numbers(built: &Built, members: usize) -> Vec<u32> {
    let mut numbers = vec![0; members];
    for (place, view) in built.rounds.iter().enumerate() {
        if let Some(at) = view.member {
            numbers[at] = place as u32 + 1;
        }
    }
    numbers
}

fn summary(built: &Built, id: &str, head: bool, round: u32) -> FeedThreadSummary {
    FeedThreadSummary {
        id: id.to_owned(),
        head,
        round,
        rounds: built.rounds.len() as u32,
        events: built.events.len() as u32,
        updated_at: built.updated.and_then(time_stamp),
        last: built.events.last().cloned(),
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
/// A thread whose files say more than its timeline has is recorded first ([`touch`]).
/// Returns whether a listed card was read before an answer its timeline has ([`stale`]):
/// what was listed is to be read again.
pub(super) fn annotate(
    dir: &Path,
    found: &mut [(SystemTime, FeedCardInfo)],
    sequences: &Sequences,
    now: OffsetDateTime,
) -> bool {
    annotate_with(dir, found, sequences, now, None).1
}

/// [`annotate`]; with `given`, only the threads of its source, and its own thread with the
/// timeline given (read under its lock, which is held: nothing is recorded meanwhile). Its
/// thread as built is returned.
fn annotate_with(
    dir: &Path,
    found: &mut [(SystemTime, FeedCardInfo)],
    sequences: &Sequences,
    now: OffsetDateTime,
    given: Option<(&str, &str, &trace::Timeline)>,
) -> (Option<Built>, bool) {
    let groups = groups(found);
    let mut stale_any = false;
    let mut summaries: Vec<(usize, FeedThreadSummary)> = Vec::new();
    let mut heads_by_source: BTreeMap<String, Vec<(usize, String)>> = BTreeMap::new();
    let mut wanted = None;
    for ((source, id), at) in &groups {
        if given.is_some_and(|(only, _, _)| only != source) {
            continue;
        }
        let source_dir = dir.join(source);
        let members: Vec<Member<'_>> = at
            .iter()
            .map(|&at| Member::new(found[at].0, &found[at].1, sequences))
            .collect();
        let timeline = match given {
            Some((_, wanted_id, timeline)) if wanted_id == id => timeline.clone(),
            _ => current(&source_dir, id, &members, now, given.is_none()),
        };
        stale_any |= given.is_none() && stale(&source_dir, id, &members, &timeline);
        let live = live_card(&source_dir, id, &members);
        let built = build(&members, &timeline, live.as_ref(), now);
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
        if given.is_some_and(|(_, wanted_id, _)| wanted_id == id) {
            wanted = Some(built);
        }
    }
    for (index, summary) in summaries {
        found[index].1.thread = Some(summary);
    }
    for (source, heads) in heads_by_source {
        apply_order(&dir.join(&source), &source, found, &heads);
    }
    (wanted, stale_any)
}

/// Whether the cards of the thread were read before an answer its timeline has, however it
/// was given: a card is listed waiting on its question while the timeline has an answer to
/// that question (its generation, or none) no listed card shows, and the files hold that
/// answer now as listing reads them. Listed after it, the card is served answered. An answer
/// whose files are gone is not looked for, so nothing is read again for it.
fn stale(source: &Path, id: &str, members: &[Member<'_>], timeline: &trace::Timeline) -> bool {
    let waiting: Vec<Option<&str>> = members
        .iter()
        .filter(|member| {
            member.live
                && member.round
                && member.answer.is_none()
                && member.card.reply.is_none()
                && member.card.error.is_none()
        })
        .map(|member| member.generation.as_deref())
        .collect();
    if waiting.is_empty() {
        return false;
    }
    let unshown: Vec<&str> = timeline
        .steps
        .iter()
        .filter(|step| {
            step.stands()
                && step.event.kind == "answered"
                && waiting.contains(&step.event.generation.as_deref())
        })
        .filter_map(|step| step.event.answer.as_deref())
        .filter(|answer| {
            !members
                .iter()
                .any(|member| member.answer.as_deref() == Some(*answer))
        })
        .collect();
    if unshown.is_empty() {
        return false;
    }
    files(source, id).is_ok_and(|files| {
        let shown = files.shown();
        unshown.iter().any(|answer| shown.contains(*answer))
    })
}

/// Under the thread's lock ([`touch`]), records what the files say now: after a look at the
/// cards, so the timeline has at least what that look saw.
pub(super) fn refresh(
    log: &mut trace::Log<'_>,
    source: &Path,
    id: &str,
    now: OffsetDateTime,
) -> std::io::Result<()> {
    let files = files(source, id)?;
    import(log, &files, source, now).map_err(|err| std::io::Error::other(err.message))
}

/// The timeline of `id`, with what its listed cards say happened and it has not got yet
/// recorded first when `record` allows.
fn current(
    source: &Path,
    id: &str,
    members: &[Member<'_>],
    now: OffsetDateTime,
    record: bool,
) -> trace::Timeline {
    if !is_card_name(id) {
        return trace::Timeline::default();
    }
    let timeline = trace::read(source, id);
    if !record || !behind(&timeline, members) {
        return timeline;
    }
    touch(source, id, now, |log, _| Ok(log.timeline.clone())).unwrap_or(timeline)
}

/// Whether the listed cards of a thread say something happened its timeline has not got:
/// an answer, a receipt or a question asked under a generation. A card served with an error
/// (one this herdr can't read) says nothing.
fn behind(timeline: &trace::Timeline, members: &[Member<'_>]) -> bool {
    // A step left pending is decided under the lock, so what is shown is what stands.
    timeline.pending()
        || members
            .iter()
            .filter(|member| member.card.error.is_none())
            .any(|member| match &member.answer {
                Some(answer) => {
                    timeline.round_of(answer).is_none()
                        || member
                            .card
                            .receipt
                            .as_ref()
                            .is_some_and(|receipt| receipt_owed(timeline, answer, receipt))
                }
                None => {
                    member.live
                        && member.parsed.as_ref().is_some_and(asks)
                        && member
                            .generation
                            .as_deref()
                            .is_some_and(|generation| timeline.newest_of(generation).is_none())
                }
            })
}

/// Whether `receipt`, the newest the files keep for `answer`, is one its timeline has not
/// got and has room for.
fn receipt_owed(
    timeline: &trace::Timeline,
    answer: &str,
    receipt: &crate::api::schema::FeedReceipt,
) -> bool {
    timeline.last_receipt(answer) != Some(trace::receipt_id(receipt).as_str())
        && (receipt.status == crate::api::schema::FeedReceiptStatus::Done
            || timeline.receipts_of(answer) < trace::RECEIPTS_MAX)
}

/// The newest receipt the timeline recorded for `answer`.
fn timeline_receipt(
    timeline: &trace::Timeline,
    answer: &str,
) -> Option<crate::api::schema::FeedReceipt> {
    let step = timeline.steps.iter().rev().find(|step| {
        step.stands()
            && step.event.kind == "receipt"
            && step.event.answer.as_deref() == Some(answer)
    })?;
    let status = match step.event.meta.get("status").map(String::as_str) {
        Some("done") => crate::api::schema::FeedReceiptStatus::Done,
        Some("failed") => crate::api::schema::FeedReceiptStatus::Failed,
        _ => return None,
    };
    Some(crate::api::schema::FeedReceipt {
        status,
        text: step.event.text.clone(),
        at: step.event.at.clone(),
        by: step.event.by.clone(),
    })
}

/// A round only the timeline keeps: its answer, its receipt and its state by the rules a
/// listed answer's goes by (a managed answer with no receipt waits for one, then is
/// overdue).
fn log_state(
    round: Option<&trace::Round>,
    timeline: &trace::Timeline,
    now: OffsetDateTime,
) -> (
    Option<String>,
    Option<crate::api::schema::FeedReceipt>,
    FeedState,
) {
    let answer = round.and_then(|round| round.answers.last().cloned());
    // What its asker did, by the receipts the timeline recorded.
    let receipt = answer
        .as_deref()
        .and_then(|answer| timeline_receipt(timeline, answer));
    let managed = answer.as_deref().is_some_and(|answer| {
        timeline.steps.iter().any(|step| {
            step.stands()
                && step.event.kind == "answered"
                && step.event.answer.as_deref() == Some(answer)
                && step.event.meta.get(trace::MODE).map(String::as_str) == Some("managed")
        })
    });
    let state = match (&answer, &receipt) {
        (_, Some(receipt)) if receipt.status == crate::api::schema::FeedReceiptStatus::Done => {
            FeedState::Done
        }
        (_, Some(_)) => FeedState::Failed,
        (Some(answer), None) if managed => receipts::unreceipted_state(answer, now),
        (Some(_), None) => FeedState::LegacyAnswered,
        (None, None) => FeedState::Expired,
    };
    (answer, receipt, state)
}

/// A round of the timeline no listed card stands for any more (its card replaced before
/// it was answered, or what was kept of its answer gone).
fn log_round(
    id: &str,
    place: usize,
    built: &Built,
    round: Option<&trace::Round>,
    timeline: &trace::Timeline,
    now: OffsetDateTime,
) -> FeedRound {
    let (answer, receipt, state) = log_state(round, timeline, now);
    FeedRound {
        round: place as u32 + 1,
        generation: round.and_then(|round| round.generation.clone()),
        card_id: answer
            .as_ref()
            .map_or_else(|| id.to_owned(), |answer| format!("{id}/{answer}")),
        card: None,
        reply: None,
        state,
        answer,
        receipt,
        asked_at: built.asked[place].and_then(time_stamp),
        answered_at: built.answered[place].and_then(time_stamp),
    }
}

/// The thread `id` of `source` out of the cards `feed.list` would list, uncapped, with its
/// rounds and every step that stands, in their order of record, from `timeline` (read
/// under its lock, which the caller holds): its head's summary and its details come from
/// the one build. None when nothing of it is kept.
pub(super) fn thread(
    dir: &Path,
    found: &mut [(SystemTime, FeedCardInfo)],
    sequences: &Sequences,
    source: &str,
    id: &str,
    timeline: &trace::Timeline,
    now: OffsetDateTime,
) -> Option<FeedThread> {
    let at: Vec<usize> = (0..found.len())
        .filter(|&at| found[at].1.source == source && question_id(&found[at].1) == id)
        .collect();
    let built = if at.is_empty() {
        // Only the timeline is left: its rounds, with no card.
        if timeline.is_empty() {
            return None;
        }
        None
    } else {
        annotate_with(dir, found, sequences, now, Some((source, id, timeline))).0
    };
    let members: Vec<Member<'_>> = at
        .iter()
        .map(|&at| Member::new(found[at].0, &found[at].1, sequences))
        .collect();
    let built = match built {
        Some(built) => built,
        None if members.is_empty() => {
            let empty = build_bare(timeline, now);
            return Some(finish(
                source, id, None, &empty, timeline, &members, None, now,
            ));
        }
        None => return None,
    };
    let mut head = found[at[built.head]].1.clone();
    if let Some(thread) = head.thread.as_mut() {
        thread.head = true;
    }
    Some(finish(
        source,
        id,
        Some(head),
        &built,
        timeline,
        &members,
        built.work.clone(),
        now,
    ))
}

/// A thread with no listed card: its timeline's rounds and steps alone, held by an answer
/// still owing its receipt or moving while one is waited for, as a listed thread is.
fn build_bare(timeline: &trace::Timeline, now: OffsetDateTime) -> Built {
    let rounds: Vec<RoundView> = timeline
        .standing_rounds()
        .into_iter()
        .map(|round| RoundView {
            member: None,
            log: Some(round),
        })
        .collect();
    let numbers: HashMap<u64, u32> = rounds
        .iter()
        .enumerate()
        .filter_map(|(place, view)| Some((view.log.as_ref()?.segment, place as u32 + 1)))
        .collect();
    let events = shown_events(timeline, &numbers);
    let at = |kind: &str| -> Vec<Option<i64>> {
        rounds
            .iter()
            .map(|view| {
                view.log
                    .as_ref()
                    .and_then(|round| first_at(timeline, round.segment, kind))
            })
            .collect()
    };
    let answered = at("answered");
    let answered_in = |states: &[FeedState]| -> Vec<i64> {
        rounds
            .iter()
            .enumerate()
            .filter(|(_, view)| states.contains(&log_state(view.log.as_ref(), timeline, now).2))
            .filter_map(|(place, _)| answered[place])
            .collect()
    };
    let owed = answered_in(&[FeedState::Overdue, FeedState::Failed]);
    let working = answered_in(&[FeedState::AnsweredWaiting]);
    let (bucket, since) = if !owed.is_empty() {
        (FeedBucket::Blocked, owed.iter().min().copied())
    } else if !working.is_empty() {
        (FeedBucket::Moving, working.iter().max().copied())
    } else {
        (FeedBucket::Settled, None)
    };
    Built {
        head: 0,
        asked: at("asked"),
        answered,
        rounds,
        events,
        work: None,
        work_error: None,
        bucket,
        since,
        updated: None,
        priority: None,
        closed: false,
    }
}

#[allow(clippy::too_many_arguments)]
fn finish(
    source: &str,
    id: &str,
    head: Option<FeedCardInfo>,
    built: &Built,
    timeline: &trace::Timeline,
    members: &[Member<'_>],
    work: Option<FeedWork>,
    now: OffsetDateTime,
) -> FeedThread {
    let mut rounds: Vec<FeedRound> = built
        .rounds
        .iter()
        .enumerate()
        .map(|(place, view)| match view.member {
            Some(member_at) => {
                let member = &members[member_at];
                let card = member.card;
                FeedRound {
                    round: place as u32 + 1,
                    // The round's own, as recorded; its card's when it recorded none.
                    generation: view
                        .log
                        .as_ref()
                        .and_then(|round| round.generation.clone())
                        .or_else(|| member.generation.clone()),
                    card_id: card.id.clone(),
                    card: card.card.clone(),
                    reply: card.reply.clone(),
                    answer: member.answer.clone(),
                    state: card.state,
                    receipt: card.receipt.clone(),
                    asked_at: built.asked[place].and_then(time_stamp),
                    answered_at: built.answered[place].and_then(time_stamp),
                }
            }
            None => log_round(id, place, built, view.log.as_ref(), timeline, now),
        })
        .collect();
    let mut events = built.events.clone();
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
    FeedThread {
        source: source.to_owned(),
        id: id.to_owned(),
        bucket: head
            .as_ref()
            .and_then(|head| head.thread.as_ref())
            .map_or(built.bucket, |thread| thread.bucket),
        head,
        work,
        rounds,
        events,
        unreadable: timeline.unreadable,
        truncated,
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

/// Runs `f` under the thread's timeline lock once what the files say happened is recorded
/// ([`import`]), with the reading of the files that was recorded from ([`Files`]): what
/// `f` decides by is what history was made of. Nothing is recorded after history that
/// could not be read.
pub(super) fn touch<T>(
    source: &Path,
    id: &str,
    now: OffsetDateTime,
    f: impl FnOnce(&mut trace::Log<'_>, &Files) -> std::io::Result<T>,
) -> std::io::Result<T> {
    trace::locked(source, id, |log| {
        let files = files(source, id)?;
        import(log, &files, source, now).map_err(|err| std::io::Error::other(err.message))?;
        f(log, &files)
    })
}

/// What the files say happened on a thread, to record.
enum Fact {
    Asked {
        generation: Option<String>,
        answer: Option<String>,
        by: String,
        title: String,
        /// History (asked before an answer the files keep), not a question live now.
        derived: bool,
    },
    Answered {
        generation: Option<String>,
        answer: String,
        text: String,
        /// A managed answer: its asker owes a receipt.
        managed: bool,
    },
    Receipt {
        generation: Option<String>,
        answer: String,
        receipt: crate::api::schema::FeedReceipt,
    },
}

/// An answer the files keep: a managed one, one kept the old way, or the reply beside the
/// card.
struct Given {
    token: String,
    generation: Option<String>,
    /// The card it answered, as the owner saw it, when known.
    card: Option<serde_json::Value>,
    reply: String,
    at: i128,
    tie: (u64, u64),
    receipt: Option<crate::api::schema::FeedReceipt>,
    managed: bool,
}

/// The answers the files keep of the thread.
fn given(files: &Files) -> Vec<Given> {
    let mut given: Vec<Given> = files
        .records
        .answered
        .iter()
        .map(|answer| Given {
            at: answer.at_ns,
            tie: (answer.round.unwrap_or(1), answer.sequence),
            card: serde_json::from_str(&answer.card).ok(),
            generation: Some(answer.generation.clone()),
            token: answer.answer.clone(),
            reply: answer.reply.clone(),
            receipt: answer.receipt.clone(),
            managed: true,
        })
        .collect();
    for kept in &files.kept {
        if given.iter().any(|known| known.token == kept.answer) {
            continue;
        }
        given.push(Given {
            at: kept.at_ns,
            tie: (1, 0),
            generation: kept.generation.clone(),
            card: Some(kept.card.clone()),
            token: kept.answer.clone(),
            reply: kept.reply.clone(),
            receipt: None,
            managed: false,
        });
    }
    if let Some(reply) = &files.reply {
        let token = reply_token(&reply.text, reply.generation.as_deref());
        if !given.iter().any(|known| known.token == token) {
            // A reply that says when it was given, else when it was written.
            let at = match answered_ns(&reply.text, &token) {
                0 => nanos(reply.modified),
                at => at,
            };
            given.push(Given {
                at,
                tie: (1, 0),
                generation: reply.generation.clone(),
                card: reply
                    .applies
                    .then(|| files.card.as_ref().map(|(card, _)| card.clone()))
                    .flatten(),
                token,
                reply: reply.text.clone(),
                receipt: None,
                managed: false,
            });
        }
    }
    given
}

/// The reply beside a card in the source folder: what it says, the generation it answers
/// (the one it names, else the card's), whether it answers the card there now (it names no
/// generation, or the card's) and when it was written.
pub(super) struct LiveReply {
    pub(super) text: String,
    pub(super) generation: Option<String>,
    pub(super) applies: bool,
    pub(super) modified: SystemTime,
}

/// What the files keep of a thread, read whole: history, binding and retention all decide
/// from one reading, and a file or folder that can't be read (as opposed to not being
/// there) fails it, so nothing is decided on part of them.
pub(super) struct Files {
    /// The managed answers.
    records: receipts::Records,
    /// The answers kept the old way this herdr can read, and every one's answer by its
    /// files' names.
    kept: Vec<KeptAnswer>,
    kept_tokens: Vec<String>,
    /// herdr's waiting question, and the card in the source folder, each with when it was
    /// written, when there under exactly its name and readable as a card.
    waiting: Option<(serde_json::Value, SystemTime)>,
    card: Option<(serde_json::Value, SystemTime)>,
    /// Whether either is there, readable or not.
    live: bool,
    /// Whether either is there but can't be read as a card, or a reply beside the card is
    /// there but can't be read: what it asks, or whether it was answered, can't be told.
    unclassified: bool,
    /// The reply beside the card, under exactly its name, as every reader of it takes it:
    /// none once the question it answers (the generation it names, else the card's) has a
    /// managed answer (`feed.list` lists that one), or while a managed record of the id
    /// can't be read, so it can't be told.
    reply: Option<LiveReply>,
}

impl Files {
    /// The generations of the questions live under the id: herdr's waiting question's and
    /// its card's.
    pub(super) fn live_generations(&self) -> Vec<String> {
        [&self.waiting, &self.card]
            .into_iter()
            .flatten()
            .filter_map(|(card, _)| generation_of(card))
            .collect()
    }

    /// Whether anything of the thread is kept in the files: a live card or question, or an
    /// answer, readable or not.
    pub(super) fn kept(&self) -> bool {
        self.live || !self.tokens().is_empty()
    }

    /// The answers `feed.list` shows from the files: the managed and kept ones this herdr
    /// can read, and the reply beside the card when it answers it.
    fn shown(&self) -> std::collections::HashSet<String> {
        self.records
            .answered
            .iter()
            .map(|answer| answer.answer.clone())
            .chain(self.kept.iter().map(|kept| kept.answer.clone()))
            .chain(
                self.reply
                    .as_ref()
                    .filter(|reply| reply.applies)
                    .map(|reply| reply_token(&reply.text, reply.generation.as_deref())),
            )
            .collect()
    }

    /// Every answer the files keep, by their names, read or not.
    fn tokens(&self) -> std::collections::HashSet<String> {
        self.records
            .tokens
            .iter()
            .chain(&self.kept_tokens)
            .cloned()
            .chain(
                self.reply
                    .as_ref()
                    .map(|reply| reply_token(&reply.text, reply.generation.as_deref())),
            )
            .collect()
    }
}

/// Reads what the files keep of the thread `id` of `source` ([`Files`]).
pub(super) fn files(source: &Path, id: &str) -> std::io::Result<Files> {
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    if !is_card_name(id) {
        return Ok(Files {
            records: receipts::Records::default(),
            kept: Vec::new(),
            kept_tokens: Vec::new(),
            waiting: None,
            card: None,
            live: false,
            unclassified: false,
            reply: None,
        });
    }
    let records = receipts::records(source, source_name, id)?;
    let (kept, kept_tokens) = kept_answers(source, id)?;
    // Each folder listed once: a file is there under exactly its name when listed so.
    let in_source = entries(source)?;
    let waiting_dir = receipts::waiting_dir(source);
    let (waiting_there, waiting) = read_card(
        &waiting_dir.join(format!("{id}.json")),
        &entries(&waiting_dir)?,
    )?;
    let (card_there, card) = read_card(&source.join(format!("{id}.json")), &in_source)?;
    let mut reply = None;
    let mut reply_unreadable = false;
    let reply_path = source.join(format!("{id}{REPLY_SUFFIX}"));
    // Beside a card file, readable or not, as `feed.list` lists it.
    if card_there && in_source.contains(std::ffi::OsStr::new(&format!("{id}{REPLY_SUFFIX}"))) {
        // As listing reads it, up to what `feed.act` writes, from a regular file; its time
        // from the file read. One there that can't be read leaves what the card asks untold.
        let read = match read_regular(&reply_path, REPLY_MAX_BYTES) {
            Ok(read) => read.map(|(bytes, meta)| (String::from_utf8(bytes).ok(), meta)),
            Err(err) if not_one(&err) => {
                reply_unreadable = true;
                None
            }
            Err(err) => return Err(err),
        };
        match read {
            None => {}
            Some((None, _)) => reply_unreadable = true,
            Some((Some(text), meta)) => {
                let modified = meta.modified()?;
                let card_generation = card.as_ref().and_then(|(card, _)| generation_of(card));
                // As every reader reads it ([`receipts::reply_reading`]).
                reply = receipts::reply_reading(
                    card_generation.as_deref(),
                    &text,
                    |token| {
                        kept.iter()
                            .find(|kept| kept.answer == token)
                            .map(|kept| kept.generation.clone())
                    },
                    |answered| {
                        records
                            .answered
                            .iter()
                            .any(|answer| answer.generation == answered)
                    },
                    records.damaged,
                )
                .map(|(generation, applies)| LiveReply {
                    applies,
                    generation,
                    text,
                    modified,
                });
            }
        }
    }
    Ok(Files {
        records,
        kept,
        kept_tokens,
        live: waiting_there || card_there,
        unclassified: (waiting_there && waiting.is_none())
            || (card_there && card.is_none())
            || reply_unreadable,
        waiting,
        card,
        reply,
    })
}

/// Every entry name of `dir` (none when it is not there); an error when it can't be listed
/// whole.
fn entries(dir: &Path) -> std::io::Result<std::collections::HashSet<std::ffi::OsString>> {
    let read_dir = match std::fs::read_dir(dir) {
        Ok(read_dir) => read_dir,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Default::default()),
        Err(err) => return Err(err),
    };
    read_dir
        .map(|entry| entry.map(|entry| entry.file_name()))
        .collect()
}

/// The card at `path`: whether a file is there under exactly that name (listed in its
/// folder's `listed` entries), and the card it holds when it is one (an object within a
/// card's size).
fn read_card(
    path: &Path,
    listed: &std::collections::HashSet<std::ffi::OsString>,
) -> std::io::Result<(bool, Option<(serde_json::Value, SystemTime)>)> {
    if !path.file_name().is_some_and(|name| listed.contains(name)) {
        return Ok((false, None));
    }
    let meta = match std::fs::metadata(path) {
        Ok(meta) => meta,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok((false, None)),
        Err(err) => return Err(err),
    };
    if !meta.is_file() {
        return Ok((false, None));
    }
    if meta.len() > CARD_MAX_BYTES {
        return Ok((true, None));
    }
    let bytes = match read_regular(path, CARD_MAX_BYTES) {
        Ok(Some((bytes, _))) => bytes,
        Ok(None) => return Ok((false, None)),
        // Changed since it was looked at: there, and what it asks can't be told.
        Err(err) if not_one(&err) => return Ok((true, None)),
        Err(err) => return Err(err),
    };
    let card = serde_json::from_slice::<serde_json::Value>(&bytes)
        .ok()
        .filter(serde_json::Value::is_object);
    Ok((
        true,
        card.map(|card| (card, meta.modified().unwrap_or(SystemTime::UNIX_EPOCH))),
    ))
}

/// The generation a card asks under, as `feed.list` reads it ([`receipts::card_generation`]).
fn generation_of(card: &serde_json::Value) -> Option<String> {
    receipts::value_generation(card)
}

/// The answer id a reply stands for: the one it carries, else (a reply from before answers
/// had ids, or one a script wrote) one made from its bytes and the generation it answers
/// (the one it names, else its card's), the same every time: the same words for two
/// questions are two answers.
pub(super) fn reply_token(reply: &str, card_generation: Option<&str>) -> String {
    use sha2::{Digest, Sha256};
    answer_of(reply).unwrap_or_else(|| {
        let generation = receipts::reply_generation(reply)
            .or_else(|| card_generation.map(str::to_owned))
            .unwrap_or_default();
        let mut digest = Sha256::new();
        digest.update((generation.len() as u64).to_be_bytes());
        digest.update(generation.as_bytes());
        digest.update(reply.as_bytes());
        let digest = digest.finalize();
        let hex: String = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("reply-{hex}")
    })
}

/// The questions live on the thread: herdr's waiting question, then the card in the source
/// folder, each with when it was written and whether a reply beside it answers it.
fn live_questions(files: &Files) -> Vec<(&serde_json::Value, SystemTime, bool)> {
    let replied = files.reply.as_ref().is_some_and(|reply| reply.applies);
    files
        .waiting
        .iter()
        .map(|(card, modified)| (card, *modified, false))
        .chain(
            files
                .card
                .iter()
                .map(|(card, modified)| (card, *modified, replied)),
        )
        .collect()
}

fn time_of(nanos: i128) -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp_nanos(nanos).unwrap_or(OffsetDateTime::UNIX_EPOCH)
}

/// Records on the thread `id` of `source`, after everything recorded before, what its files
/// say happened and its timeline has not got: answers given and receipts taken (by an older
/// herdr, before timelines, or before a write herdr was making was finished), and each
/// question asked under a new generation. Among themselves they go in the order the files
/// say they happened, each question before its answer and each answer before its receipts;
/// each is `derived`, its `at` when the files say. Whoever records a step on the thread
/// first runs this, under the lock ([`touch`]), so what follows from a file is recorded
/// after it.
fn import(
    log: &mut trace::Log<'_>,
    files: &Files,
    source: &Path,
    now: OffsetDateTime,
) -> Result<(), ErrorBody> {
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let mut facts: Vec<(i128, u8, (u64, u64), Fact)> = Vec::new();
    let given = given(files);
    for answer in &given {
        if log.timeline.round_of(&answer.token).is_none() {
            let text = answer_text(answer.card.as_ref(), &answer.reply);
            if let Some(card) = &answer.card {
                let asked = stated_ns(Some(card)).unwrap_or(answer.at).min(answer.at);
                facts.push((
                    asked,
                    0,
                    answer.tie,
                    Fact::Asked {
                        generation: answer.generation.clone(),
                        answer: Some(answer.token.clone()),
                        by: asked_by(Some(card), source_name),
                        title: card["title"].as_str().unwrap_or_default().to_owned(),
                        derived: true,
                    },
                ));
            }
            facts.push((
                answer.at,
                1,
                answer.tie,
                Fact::Answered {
                    generation: answer.generation.clone(),
                    answer: answer.token.clone(),
                    text,
                    managed: answer.managed,
                },
            ));
        }
        if let Some(receipt) = &answer.receipt {
            let at = precise(&receipt.at).unwrap_or(answer.at).max(answer.at);
            facts.push((
                at,
                2,
                answer.tie,
                Fact::Receipt {
                    generation: answer.generation.clone(),
                    answer: answer.token.clone(),
                    receipt: receipt.clone(),
                },
            ));
        }
    }
    // The receipts of answers this herdr can't read are taken all the same.
    for (answer, receipt) in &files.records.unread_receipts {
        let at = precise(&receipt.at).unwrap_or(0);
        facts.push((
            at,
            2,
            (u64::MAX, 0),
            Fact::Receipt {
                generation: None,
                answer: answer.clone(),
                receipt: receipt.clone(),
            },
        ));
    }
    for (card, modified, replied) in live_questions(files) {
        let Some(generation) = generation_of(card) else {
            continue;
        };
        if replied
            || !asks(card)
            || given
                .iter()
                .any(|answer| answer.generation.as_deref() == Some(generation.as_str()))
        {
            continue;
        }
        let asked = stated_ns(Some(card))
            .unwrap_or_else(|| nanos(modified))
            .min(now.unix_timestamp_nanos());
        facts.push((
            asked,
            0,
            (u64::MAX, 0),
            Fact::Asked {
                generation: Some(generation),
                answer: None,
                by: asked_by(Some(card), source_name),
                title: card["title"].as_str().unwrap_or_default().to_owned(),
                derived: false,
            },
        ));
    }
    facts.sort_by_key(|(at, cause, tie, _)| (*at, *cause, *tie));
    for (at, _, _, fact) in facts {
        record_fact(log, fact, time_of(at), now)?;
    }
    Ok(())
}

/// Records one fact, unless the timeline has it.
fn record_fact(
    log: &mut trace::Log<'_>,
    fact: Fact,
    at: OffsetDateTime,
    now: OffsetDateTime,
) -> Result<(), ErrorBody> {
    let at = at.min(now);
    let (step, target) = match fact {
        Fact::Asked {
            generation,
            answer,
            by,
            title,
            derived,
        } => {
            // A generation is asked once; a question with none, once for its answer.
            if let Some(generation) = &generation {
                if log.timeline.newest_of(generation).is_some() {
                    return Ok(());
                }
            }
            let answer = if generation.is_none() { answer } else { None };
            if generation.is_none() && answer.is_none() {
                return Ok(());
            }
            (
                trace::steps::asked(
                    generation.as_deref(),
                    answer.as_deref(),
                    &by,
                    &title,
                    at,
                    derived,
                ),
                trace::Target::NewRound,
            )
        }
        Fact::Answered {
            generation,
            answer,
            text,
            managed,
        } => {
            if log.timeline.round_of(&answer).is_some() {
                return Ok(());
            }
            let target = log.answer_target(generation.as_deref(), &answer);
            (
                trace::steps::answered(generation.as_deref(), &answer, &text, at, managed, true),
                target,
            )
        }
        Fact::Receipt {
            generation,
            answer,
            receipt,
        } => {
            // Recorded once, and within the room any receipt has.
            if !receipt_owed(&log.timeline, &answer, &receipt) {
                return Ok(());
            }
            let target = log.answer_round(&answer);
            (
                trace::steps::receipt(generation.as_deref(), &answer, &receipt, at, true),
                target,
            )
        }
    };
    log.record(step, target, trace::Room::Own, None, now)
        .map(|_| ())
}

/// Records the question `card` (written at `written`) the owner is answering, when its
/// generation was never asked on the timeline: what they answer goes after it.
pub(super) fn question_seen(
    log: &mut trace::Log<'_>,
    source: &Path,
    card: &serde_json::Value,
    written: OffsetDateTime,
    now: OffsetDateTime,
) -> Result<(), ErrorBody> {
    let Some(generation) = generation_of(card) else {
        return Ok(());
    };
    if !asks(card) {
        return Ok(());
    }
    let source_name = source
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_default();
    let fact = Fact::Asked {
        generation: Some(generation),
        answer: None,
        by: asked_by(Some(card), source_name),
        title: card["title"].as_str().unwrap_or_default().to_owned(),
        derived: false,
    };
    let at = stated_ns(Some(card)).map_or(written, time_of);
    record_fact(log, fact, at, now)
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

/// Whether the thread `id` of `source` keeps its old answers past [`ANSWERED_KEEP`]: a step
/// was recorded on it since `oldest`, an answer still owes its receipt, its live card's
/// work still goes on, or its live card asks a question that can still be answered and
/// was not; and whenever its files or timeline can't all be read, or a card is there that
/// can't be read as one, so nothing is dropped on a guess.
pub(super) fn keeps(source: &Path, id: &str, oldest: i64, now: OffsetDateTime) -> bool {
    if !is_card_name(id) {
        return false;
    }
    let timeline = trace::read(source, id);
    if !timeline.whole()
        || timeline.newest().is_some_and(|at| at > oldest)
        || receipts::has_unresolved(source, id)
    {
        return true;
    }
    let Ok(files) = files(source, id) else {
        return true;
    };
    files.records.damaged
        || files.records.receipt_unreadable
        || files.unclassified
        || live_questions(&files)
            .into_iter()
            .any(|(card, modified, replied)| {
                work_going(card, Some(seconds(modified)), oldest)
                    || (answerable(card, now.unix_timestamp())
                        && !replied
                        && !generation_of(card).is_some_and(|generation| {
                            files
                                .records
                                .answered
                                .iter()
                                .any(|answer| answer.generation == generation)
                                || files.kept.iter().any(|kept| {
                                    kept.generation.as_deref() == Some(generation.as_str())
                                })
                        }))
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

/// Whether anything of the thread is kept: its live card or question, a managed answer
/// (one this herdr can't read included), an answer kept the old way (as every reader takes
/// one, [`super::load_kept`]), or its timeline.
pub(super) fn exists(files: &Files, timeline: &trace::Timeline) -> bool {
    files.live || !files.records.tokens.is_empty() || !files.kept.is_empty() || !timeline.is_empty()
}

/// A round of the thread, for binding a step to it: its generation and answer.
pub(super) struct RoundRef {
    pub(super) generation: Option<String>,
    pub(super) answer: Option<String>,
}

/// The round a step on `id` belongs to, on the timeline (with what the files say recorded
/// first: the caller holds the lock, after [`touch`]): the one `answer` answered, else the
/// newest asked as `generation`, else the question live under the id, answered or not, open
/// or not; one that asks with no generation and no reply is an open round with nothing to
/// name it by, so the step is left on no round. With no question live, the round answered
/// last.
pub(super) fn resolve_round(
    log: &trace::Log<'_>,
    files: &Files,
    answer: Option<&str>,
    generation: Option<&str>,
) -> Result<(RoundRef, trace::Target), ErrorBody> {
    let timeline = &log.timeline;
    let not_found = || {
        error(
            "feed_round_not_found",
            "no round of this card matches the answer or generation",
        )
    };
    let bound = |round: Option<trace::Round>| match round {
        Some(round) => (
            RoundRef {
                answer: round.answers.last().cloned(),
                generation: round.generation,
            },
            trace::Target::Round(round.segment),
        ),
        None => (
            RoundRef {
                generation: None,
                answer: None,
            },
            trace::Target::Thread,
        ),
    };
    if let Some(answer) = answer {
        let round = timeline.round_of(answer).ok_or_else(not_found)?;
        return Ok((
            RoundRef {
                generation: round.generation,
                answer: Some(answer.to_owned()),
            },
            trace::Target::Round(round.segment),
        ));
    }
    if let Some(generation) = generation {
        let round = timeline.newest_of(generation).ok_or_else(not_found)?;
        return Ok(bound(Some(round)));
    }
    if let Some((card, _)) = &files.waiting {
        if let Some(generation) = generation_of(card) {
            return Ok(bound(timeline.newest_of(&generation)));
        }
    }
    if let Some(reply) = files.reply.as_ref().filter(|reply| reply.applies) {
        return Ok(bound(
            timeline.round_of(&reply_token(&reply.text, reply.generation.as_deref())),
        ));
    }
    if let Some((card, _)) = &files.card {
        if let Some(round) =
            generation_of(card).and_then(|generation| timeline.newest_of(&generation))
        {
            return Ok(bound(Some(round)));
        }
        if asks(card) {
            return Ok(bound(None));
        }
    }
    Ok(bound(timeline.answered_last()))
}

/// An answer herdr kept of a thread the old way.
pub(super) struct KeptAnswer {
    pub(super) answer: String,
    /// The generation its card asked.
    pub(super) generation: Option<String>,
    /// When it was given, to the nanosecond where herdr recorded it.
    pub(super) at_ns: i128,
    pub(super) card: serde_json::Value,
    pub(super) reply: String,
}

/// The answers herdr kept of exactly `id` the old way ([`super::load_kept`]) this herdr can
/// read, and every one's answer by its files' names; an error when one can't be read.
fn kept_answers(source: &Path, id: &str) -> std::io::Result<(Vec<KeptAnswer>, Vec<String>)> {
    let state = source.join(STATE_DIR);
    let mut kept = Vec::new();
    let mut tokens = Vec::new();
    for file in try_names(&state)? {
        let Some((answer, rest)) = file.split_once('@') else {
            continue;
        };
        let card = rest
            .strip_suffix(".json")
            .filter(|_| !rest.ends_with(REPLY_SUFFIX));
        let of = rest.strip_suffix(REPLY_SUFFIX).or(card);
        if of != Some(id) {
            continue;
        }
        if !tokens.iter().any(|token| token == answer) {
            tokens.push(answer.to_owned());
        }
        if card.is_none() {
            continue;
        }
        if let Some(archive) = super::try_load_kept(&state, answer, id)? {
            kept.push(KeptAnswer {
                answer: answer.to_owned(),
                generation: generation_of(&archive.card),
                at_ns: super::answered_ns(&archive.reply, answer),
                card: archive.card,
                reply: archive.reply,
            });
        }
    }
    Ok((kept, tokens))
}

/// Under each thread's lock: removes the whole timeline of a thread nothing else of is kept
/// (no live, waiting or posted card, no answer kept, readable or not) with no step since
/// `oldest`. Only on whole evidence: a thread whose files or timeline can't all be read
/// ([`Files`], [`trace::Timeline::whole`]) is kept. Nothing is ever dropped from the
/// timeline of a thread something else of is kept.
pub(super) fn prune_traces(source: &Path, oldest: i64) {
    let ids = match trace::ids(source) {
        Ok(ids) => ids,
        Err(err) => {
            tracing::warn!(error = %err, "feed: couldn't list the timelines to prune");
            return;
        }
    };
    // What a removal cut short.
    trace::sweep(source);
    for (id, _) in ids {
        // A thread written to since `oldest` stays, without a look under its lock.
        if trace::written_since(source, &id, oldest) {
            continue;
        }
        let pruned = trace::locked(source, &id, |log| {
            let files = files(source, &id)?;
            let timeline = &log.timeline;
            if timeline.whole()
                && timeline.newest().is_none_or(|at| at <= oldest)
                && !files.kept()
                && !receipts::has_records(source, &id)
            {
                log.remove()?;
            }
            Ok(())
        });
        if let Err(err) = pruned {
            tracing::warn!(error = %err, "feed: couldn't prune a timeline");
        }
    }
}

#[cfg(test)]
mod tests;
