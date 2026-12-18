use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use time::OffsetDateTime;

use super::super::timeline;
use super::super::{
    act, list, new_cards, pending_count, receipts, record_receipt, thread_of, trace_step,
    HANDLER_TIMEOUT, STATE_DIR,
};
use crate::api::schema::{
    FeedActParams, FeedBucket, FeedCardInfo, FeedReceiptStatus, FeedState, FeedTraceParams,
};

const CARD: &str =
    r#"{"title":"Ship?","receipt_generation":"g1","actions":[{"id":"yes","label":"Yes"}]}"#;

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        let path = std::env::temp_dir().join(crate::persist::gram::new_id());
        std::fs::create_dir(&path).unwrap();
        Self(path)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(1_800_000_000).unwrap()
}

fn later(seconds: i64) -> OffsetDateTime {
    now() + time::Duration::seconds(seconds)
}

/// A source in receipt mode.
fn managed(dir: &Path, name: &str) -> PathBuf {
    let source = dir.join(name);
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join(".receipt-mode"), b"").unwrap();
    source
}

fn plain(dir: &Path, name: &str) -> PathBuf {
    let source = dir.join(name);
    std::fs::create_dir(&source).unwrap();
    source
}

fn served(dir: &Path, source: &str, id: &str, at: OffsetDateTime) -> FeedCardInfo {
    list(dir, at)
        .into_iter()
        .find(|card| card.source == source && card.id == id)
        .unwrap_or_else(|| panic!("{source}/{id} is not listed"))
}

/// Answers the card with what the app shows for it; returns the answer's token.
fn answer(dir: &Path, source: &str, id: &str, at: OffsetDateTime) -> String {
    let generation = served(dir, source, id, at)
        .question
        .map(|question| question.generation);
    act(
        dir,
        &FeedActParams {
            source: source.into(),
            id: id.into(),
            generation: generation.clone(),
            action: Some("yes".into()),
            text: Some("go".into()),
        },
        HANDLER_TIMEOUT,
        at,
    )
    .unwrap();
    match receipts::lookup(dir, source, id, generation.as_deref()) {
        Some(reply) => reply["answer"].as_str().unwrap().to_owned(),
        None => {
            let reply =
                std::fs::read_to_string(dir.join(source).join(format!("{id}.reply.json"))).unwrap();
            super::answer_of(&reply).unwrap()
        }
    }
}

/// Sets when the file at `path` was last written, in the tests' time.
fn touch(path: &Path, at: OffsetDateTime) {
    let at = std::time::SystemTime::UNIX_EPOCH
        + Duration::from_secs(u64::try_from(at.unix_timestamp()).unwrap());
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

fn trace(card: &str, kind: &str, text: &str) -> FeedTraceParams {
    FeedTraceParams {
        card: card.into(),
        kind: kind.into(),
        text: text.into(),
        by: "w12".into(),
        at: None,
        generation: None,
        answer: None,
        meta: BTreeMap::new(),
        key: None,
    }
}

fn kinds(dir: &Path, source: &str, id: &str, at: OffsetDateTime) -> Vec<String> {
    thread_of(dir, source, id, at)
        .unwrap()
        .events
        .into_iter()
        .map(|event| event.kind)
        .collect()
}

/// Everything `feed.list` says but the thread summaries.
fn without_threads(cards: Vec<FeedCardInfo>) -> Vec<FeedCardInfo> {
    cards
        .into_iter()
        .map(|card| FeedCardInfo {
            thread: None,
            ..card
        })
        .collect()
}

#[test]
fn a_thread_shows_every_round_with_its_answer_receipt_and_steps() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    touch(&fleet.join("q.json"), later(-60));
    let first = answer(dir, "fleet", "q", now());
    let mut merged = trace("fleet/q", "merged", "PR #36 merged");
    merged.answer = Some(first.clone());
    merged.meta.insert("pr".into(), "wwelder/herdr#36".into());
    trace_step(dir, &merged, later(60)).unwrap();
    record_receipt(
        dir,
        "fleet/q",
        &first,
        FeedReceiptStatus::Done,
        "shipped",
        "w12",
        later(120),
    )
    .unwrap();
    // Asked again under the same id.
    std::fs::write(fleet.join("q.json"), CARD.replace("\"g1\"", "\"g2\"")).unwrap();
    touch(&fleet.join("q.json"), later(150));

    let thread = thread_of(dir, "fleet", "q", later(180)).unwrap();
    assert_eq!(thread.bucket, FeedBucket::NeedsYou);
    assert_eq!(thread.rounds.len(), 2);
    assert_eq!(thread.rounds[0].card_id, format!("q/{first}"));
    assert_eq!(thread.rounds[0].state, FeedState::Done);
    assert_eq!(thread.rounds[1].card_id, "q");
    assert_eq!(thread.rounds[1].generation.as_deref(), Some("g2"));
    assert_eq!(thread.head.as_ref().unwrap().id, "q");
    assert_eq!(thread.rounds[0].text.as_deref(), Some("Yes: go"));
    assert_eq!(thread.rounds[1].text, None);
    // What the timeline recorded, as it recorded it.
    let steps: Vec<(Option<u64>, &str, Option<u32>)> = thread
        .events
        .iter()
        .map(|event| (event.seq, event.kind.as_str(), event.round))
        .collect();
    assert_eq!(
        steps,
        [
            (Some(1), "answered", Some(1)),
            (Some(2), "merged", Some(1)),
            (Some(3), "receipt", Some(1)),
        ]
    );
    assert_eq!(thread.events[0].text, "Yes: go");
    assert_eq!(thread.events[2].meta["status"], "done");
    // The kept answer's id finds the same thread.
    assert_eq!(
        thread_of(dir, "fleet", &format!("q/{first}"), later(180))
            .unwrap()
            .rounds,
        thread.rounds
    );

    // Listing: the live card heads the thread; the answer folds into it.
    let head = served(dir, "fleet", "q", later(180)).thread.unwrap();
    assert!(head.head);
    assert_eq!((head.round, head.rounds), (2, 2));
    assert_eq!(head.bucket, FeedBucket::NeedsYou);
    assert_eq!(head.last.unwrap().kind, "receipt");
    let kept = served(dir, "fleet", &format!("q/{first}"), later(180))
        .thread
        .unwrap();
    assert!(!kept.head);
    assert_eq!(kept.id, "q");
    assert_eq!(kept.bucket, FeedBucket::NeedsYou);
}

#[test]
fn a_timeline_changes_nothing_herdr_decides() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let kg = plain(dir, "kg");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    std::fs::write(fleet.join("r.json"), CARD.replace("\"g1\"", "\"r1\"")).unwrap();
    std::fs::write(kg.join("a.json"), CARD).unwrap();
    answer(dir, "fleet", "r", now());
    let seen = dir.join("seen");
    new_cards(dir, &seen, now());
    let before = without_threads(list(dir, later(60)));
    let pending = pending_count(dir, later(60));

    // Steps on every card, and timelines damaged every way.
    for card in ["fleet/q", "fleet/r", "kg/a"] {
        trace_step(dir, &trace(card, "note", "looked"), later(30)).unwrap();
    }
    std::fs::write(timeline::path(&kg, "a"), b"garbage\n{\"v\":9}\n{cut").unwrap();
    std::fs::write(timeline::path(&fleet, "q"), vec![b'x'; 3 * 1024 * 1024]).unwrap();

    assert_eq!(without_threads(list(dir, later(60))), before);
    assert_eq!(pending_count(dir, later(60)), pending);
    assert!(new_cards(dir, &seen, later(60)).is_empty());
    let thread = thread_of(dir, "kg", "a", later(60)).unwrap();
    assert_eq!(thread.unreadable, 2);
    let full = thread_of(dir, "fleet", "q", later(60)).unwrap();
    assert!(full.truncated);
    assert!(full.events.is_empty());
    // Answering works as before, the step left out of a timeline herdr won't grow; the
    // answer is in its round.
    answer(dir, "fleet", "q", later(90));
    assert_eq!(
        std::fs::metadata(timeline::path(&fleet, "q"))
            .unwrap()
            .len(),
        3 * 1024 * 1024
    );
    let thread = thread_of(dir, "fleet", "q", later(90)).unwrap();
    assert!(thread.events.is_empty());
    assert_eq!(thread.rounds[0].text.as_deref(), Some("Yes: go"));
}

#[test]
fn answers_from_before_timelines_show_in_their_rounds() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("old.json"), CARD).unwrap();
    std::fs::write(
        kg.join("old.reply.json"),
        r#"{"action":"yes","at":"2027-01-15T07:00:00Z","answer":"1800000000-0000000000000001"}"#,
    )
    .unwrap();
    // Nothing recorded, and nothing made up: the answer is in its round.
    let thread = thread_of(dir, "kg", "old", now()).unwrap();
    assert!(thread.events.is_empty());
    assert_eq!(thread.rounds[0].text.as_deref(), Some("Yes"));
    assert_eq!(
        thread.rounds[0].answered_at.as_deref(),
        Some("2027-01-15T07:00:00Z")
    );
    // A reply an older herdr wrote, with no answer token, too.
    std::fs::write(kg.join("older.json"), CARD).unwrap();
    std::fs::write(
        kg.join("older.reply.json"),
        r#"{"action":"yes","text":"fine","at":"2027-01-15T07:00:00Z"}"#,
    )
    .unwrap();
    let thread = thread_of(dir, "kg", "older", now()).unwrap();
    assert!(thread.events.is_empty());
    assert_eq!(thread.rounds[0].text.as_deref(), Some("Yes: fine"));
    assert_eq!(thread.rounds[0].answer, None);
    // One herdr answered is recorded once.
    std::fs::write(kg.join("new.json"), CARD).unwrap();
    answer(dir, "kg", "new", now());
    assert_eq!(kinds(dir, "kg", "new", now()), ["answered"]);
    // A receipt taken again was stored once, and is recorded once.
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    let token = answer(dir, "fleet", "q", now());
    for at in [later(10), later(70)] {
        record_receipt(
            dir,
            "fleet/q",
            &token,
            FeedReceiptStatus::Failed,
            "blocked",
            "w12",
            at,
        )
        .unwrap();
    }
    assert_eq!(kinds(dir, "fleet", "q", later(80)), ["answered", "receipt"]);
    assert_eq!(
        served(dir, "fleet", &format!("q/{token}"), later(80))
            .thread
            .unwrap()
            .bucket,
        FeedBucket::Blocked
    );
}

#[cfg(unix)]
#[test]
fn an_answer_a_handler_takes_back_is_shown_withdrawn() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("q.json"), CARD).unwrap();
    std::fs::write(kg.join("on-reply"), "#!/bin/sh\nexit 3\n").unwrap();
    std::fs::set_permissions(kg.join("on-reply"), std::fs::Permissions::from_mode(0o700)).unwrap();
    let refused = act(
        dir,
        &FeedActParams {
            source: "kg".into(),
            id: "q".into(),
            generation: None,
            action: Some("yes".into()),
            text: None,
        },
        HANDLER_TIMEOUT,
        now(),
    );
    assert_eq!(refused.unwrap_err().code, "feed_handler_failed");
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    let steps: Vec<(&str, Option<&str>)> = thread
        .events
        .iter()
        .map(|event| (event.kind.as_str(), event.answer.as_deref()))
        .collect();
    let answer = thread.events[0].answer.as_deref();
    assert!(answer.is_some());
    assert_eq!(steps, [("answered", answer), ("withdrawn", answer)]);
    assert!(thread.events[1].text.contains("on-reply"));
    assert_eq!(served(dir, "kg", "q", now()).state, FeedState::Unanswered);
}

#[test]
fn trace_checks_its_fields_keys_and_card() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    let code = |params: &FeedTraceParams| trace_step(dir, params, now()).unwrap_err().code;
    for kind in timeline::OWN_KINDS {
        assert_eq!(code(&trace("fleet/q", kind, "x")), "invalid_params");
    }
    assert_eq!(code(&trace("fleet/q", "Merged", "x")), "invalid_params");
    assert_eq!(code(&trace("fleet/q", "note", "  ")), "invalid_params");
    let mut future = trace("fleet/q", "note", "x");
    future.at = Some("2030-01-01T00:00:00Z".into());
    assert_eq!(code(&future), "invalid_params");
    let mut own = trace("fleet/q", "note", "x");
    own.key = Some("herdr:answered:1".into());
    assert_eq!(code(&own), "invalid_params");
    assert_eq!(
        code(&trace("fleet/none", "note", "x")),
        "feed_card_not_found"
    );
    assert_eq!(code(&trace("Fleet/q", "note", "x")), "feed_card_not_found");
    assert_eq!(code(&trace("fleet", "note", "x")), "invalid_params");

    // Without a round named, the round its card asks now.
    let (event, duplicate) = trace_step(dir, &trace("fleet/q", "progress", "half"), now()).unwrap();
    assert!(!duplicate);
    assert_eq!(event.generation.as_deref(), Some("g1"));
    // A key makes it idempotent.
    let mut keyed = trace("fleet/q", "deployed", "v1");
    keyed.key = Some("mini2:deploy#1".into());
    let (first, _) = trace_step(dir, &keyed, now()).unwrap();
    keyed.text = "v1 again".into();
    let (again, duplicate) = trace_step(dir, &keyed, later(5)).unwrap();
    assert!(duplicate);
    assert_eq!(again, first);
    assert_eq!(kinds(dir, "fleet", "q", now()), ["progress", "deployed"]);

    // With its card gone, a thread with a timeline still takes steps.
    std::fs::remove_file(fleet.join("q.json")).unwrap();
    trace_step(dir, &trace("fleet/q", "closed", "done"), later(10)).unwrap();
    assert!(thread_of(dir, "fleet", "q", later(10))
        .unwrap()
        .head
        .is_none());

    // A publisher fills at most 1 MiB.
    let line = String::from_utf8(
        std::fs::read(timeline::path(&fleet, "q"))
            .unwrap()
            .split(|byte| *byte == b'\n')
            .next()
            .unwrap()
            .to_vec(),
    )
    .unwrap();
    let mut filler = String::new();
    while filler.len() < 1024 * 1024 {
        filler.push_str(&line);
        filler.push('\n');
    }
    std::fs::write(timeline::path(&fleet, "q"), filler).unwrap();
    assert_eq!(code(&trace("fleet/q", "note", "x")), "feed_trace_full");
}

#[test]
fn ids_that_differ_only_in_case_keep_their_own_timelines() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("q.json"), CARD).unwrap();
    std::fs::write(kg.join("q2.json"), CARD).unwrap();
    assert_ne!(timeline::path(&kg, "q"), timeline::path(&kg, "Q"));
    trace_step(dir, &trace("kg/q", "note", "lower"), now()).unwrap();
    // A line of another card in its file is not its.
    let mut other = std::fs::read_to_string(timeline::path(&kg, "q")).unwrap();
    other = other.replace("\"id\":\"q\"", "\"id\":\"q2\"");
    std::fs::OpenOptions::new()
        .append(true)
        .open(timeline::path(&kg, "q"))
        .unwrap()
        .write_all(other.as_bytes())
        .unwrap();
    let events = thread_of(dir, "kg", "q", now()).unwrap().events;
    let recorded: Vec<&str> = events.iter().map(|event| event.text.as_str()).collect();
    assert_eq!(recorded, ["lower"]);
    assert_eq!(
        thread_of(dir, "Kg", "q", now()).unwrap_err().code,
        "feed_card_not_found"
    );
}

use std::io::Write as _;

#[test]
fn a_cut_short_line_is_ended_by_the_next_step() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("q.json"), CARD).unwrap();
    trace_step(dir, &trace("kg/q", "note", "one"), now()).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(timeline::path(&kg, "q"))
        .unwrap()
        .write_all(b"{\"v\":1,\"id\":\"q\",\"at\":")
        .unwrap();
    // Being written, or cut short: not yet a line.
    assert_eq!(thread_of(dir, "kg", "q", now()).unwrap().unreadable, 0);
    trace_step(dir, &trace("kg/q", "note", "two"), later(1)).unwrap();
    let thread = thread_of(dir, "kg", "q", later(1)).unwrap();
    assert_eq!(thread.unreadable, 1);
    let texts: Vec<&str> = thread
        .events
        .iter()
        .map(|event| event.text.as_str())
        .collect();
    assert_eq!(texts, ["one", "two"]);
    assert_eq!(
        served(dir, "kg", "q", later(1))
            .thread
            .unwrap()
            .last
            .unwrap()
            .text,
        "two"
    );
}

#[cfg(unix)]
#[test]
fn a_timeline_that_is_no_file_holds_nothing_up() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("q.json"), CARD).unwrap();
    trace_step(dir, &trace("kg/q", "note", "one"), now()).unwrap();
    let path = timeline::path(&kg, "q");
    std::fs::remove_file(&path).unwrap();
    let fifo = std::ffi::CString::new(path.to_str().unwrap()).unwrap();
    assert_eq!(unsafe { libc::mkfifo(fifo.as_ptr(), 0o600) }, 0);

    let started = std::time::Instant::now();
    assert!(served(dir, "kg", "q", now()).thread.unwrap().last.is_none());
    assert!(thread_of(dir, "kg", "q", now())
        .unwrap()
        .timeline_error
        .is_some());
    assert_eq!(
        trace_step(dir, &trace("kg/q", "note", "x"), now())
            .unwrap_err()
            .code,
        "feed_read_failed"
    );
    // The answer stands; its step is left out.
    answer(dir, "kg", "q", now());
    assert_eq!(
        served(dir, "kg", "q", now()).state,
        FeedState::LegacyAnswered
    );
    assert!(started.elapsed() < Duration::from_secs(5));
}

#[test]
fn an_asked_step_is_recorded_once_when_the_question_is_pushed() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let seen = dir.join("seen");
    new_cards(dir, &seen, now());
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    assert_eq!(new_cards(dir, &seen, later(5)).len(), 1);
    assert!(new_cards(dir, &seen, later(10)).is_empty());
    let thread = thread_of(dir, "fleet", "q", later(10)).unwrap();
    assert_eq!(thread.events.len(), 1);
    let asked = &thread.events[0];
    assert_eq!(
        (
            asked.kind.as_str(),
            asked.round,
            asked.generation.as_deref()
        ),
        ("asked", Some(1), Some("g1"))
    );
    assert_eq!(asked.text, "Ship?");
}

#[test]
fn old_timelines_go_only_once_nothing_else_of_their_card_is_kept() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    for id in ["gone", "live", "dropped"] {
        std::fs::write(kg.join(format!("{id}.json")), CARD).unwrap();
        trace_step(dir, &trace(&format!("kg/{id}"), "note", "x"), now()).unwrap();
    }
    std::fs::remove_file(kg.join("gone.json")).unwrap();
    std::fs::remove_file(kg.join("dropped.json")).unwrap();
    let unknown = kg.join(STATE_DIR).join("timeline").join("0000.jsonl");
    std::fs::write(&unknown, b"not a step\n").unwrap();
    let month = std::time::SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60);
    // Not quiet for a month: kept.
    timeline::prune(dir, std::time::SystemTime::now() + Duration::from_secs(5));
    assert!(timeline::path(&kg, "gone").exists());
    timeline::prune(dir, month);
    assert!(!timeline::path(&kg, "gone").exists());
    assert!(!timeline::path(&kg, "dropped").exists());
    assert!(timeline::path(&kg, "live").exists());
    assert!(unknown.exists());
    // An answer kept of a card keeps its timeline too.
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    answer(dir, "fleet", "q", now());
    std::fs::remove_file(fleet.join("q.json")).unwrap();
    timeline::prune(dir, month);
    assert!(timeline::path(&fleet, "q").exists());
}

#[test]
fn buckets_follow_the_cards_and_their_work() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let card = |id: &str, work: &str| {
        std::fs::write(
            fleet.join(format!("{id}.json")),
            format!(r#"{{"title":"{id}","work":{work}}}"#),
        )
        .unwrap();
    };
    card(
        "mine",
        r#"{"state":"blocked","blocked_on":"you: pick a name"}"#,
    );
    card(
        "vendor",
        r#"{"state":"blocked","blocked_on":"AutoDL","blocked_since":"2027-01-15T06:00:00Z"}"#,
    );
    card(
        "going",
        r#"{"state":"moving","priority":2,"progress_at":"2027-01-15T07:00:00Z","eta":7}"#,
    );
    card("shipped", r#"{"state":"done"}"#);
    card("odd", r#"{"state":"paused"}"#);
    std::fs::write(fleet.join("ask.json"), CARD).unwrap();
    std::fs::write(fleet.join("late.json"), CARD.replace("\"g1\"", "\"l1\"")).unwrap();
    std::fs::write(fleet.join("acting.json"), CARD.replace("\"g1\"", "\"a1\"")).unwrap();
    answer(dir, "fleet", "late", now());
    answer(dir, "fleet", "acting", later(20 * 60));
    let at = later(20 * 60 + 5);
    let summary = |id: &str| {
        list(dir, at)
            .into_iter()
            .find(|card| card.source == "fleet" && card.id.split('/').next() == Some(id))
            .unwrap()
            .thread
            .unwrap()
    };
    assert_eq!(summary("mine").bucket, FeedBucket::NeedsYou);
    assert_eq!(summary("ask").bucket, FeedBucket::NeedsYou);
    let vendor = summary("vendor");
    assert_eq!(vendor.bucket, FeedBucket::Blocked);
    assert_eq!(vendor.since.as_deref(), Some("2027-01-15T06:00:00Z"));
    // Overdue from when its receipt was due, not from its answer.
    let late = summary("late");
    assert_eq!(late.bucket, FeedBucket::Blocked);
    assert_eq!(late.since.as_deref(), Some("2027-01-15T08:15:00Z"));
    let going = summary("going");
    assert_eq!(going.bucket, FeedBucket::Moving);
    assert_eq!(going.priority.unwrap().as_u64(), Some(2));
    assert!(going.work_error.unwrap().contains("eta"));
    assert_eq!(summary("acting").bucket, FeedBucket::Moving);
    assert_eq!(summary("shipped").bucket, FeedBucket::Settled);
    let odd = summary("odd");
    assert_eq!(odd.bucket, FeedBucket::Settled);
    assert!(odd.work.is_none());
    assert!(odd.work_error.is_some());
}

#[cfg(unix)]
#[test]
fn retention_never_removes_a_timeline_written_after_it_looked() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("q.json"), CARD).unwrap();
    trace_step(dir, &trace("kg/q", "note", "old"), now()).unwrap();
    let path = timeline::path(&kg, "q");
    // One server's retention opened the old file; another removed it, and a step made a new
    // one in its place.
    let looked = std::fs::File::open(&path).unwrap();
    std::fs::remove_file(&path).unwrap();
    trace_step(dir, &trace("kg/q", "note", "new"), later(1)).unwrap();
    timeline::remove_for_test(&kg, "q", &looked);
    assert!(path.exists());
    // Moved aside (still a file somewhere) and replaced: the new one is not its to remove.
    let looked = std::fs::File::open(&path).unwrap();
    std::fs::rename(&path, path.with_extension("old")).unwrap();
    trace_step(dir, &trace("kg/q", "note", "newer"), later(2)).unwrap();
    timeline::remove_for_test(&kg, "q", &looked);
    assert!(path.exists());
    // The file it opened, still there and quiet, it removes.
    let looked = std::fs::File::open(&path).unwrap();
    timeline::remove_for_test(&kg, "q", &looked);
    assert!(!path.exists());
}

#[cfg(unix)]
#[test]
fn a_timeline_held_by_a_stuck_writer_holds_up_no_answer() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("q.json"), CARD).unwrap();
    trace_step(dir, &trace("kg/q", "note", "one"), now()).unwrap();
    let held = std::fs::File::open(timeline::path(&kg, "q")).unwrap();
    held.lock().unwrap();
    let started = std::time::Instant::now();
    answer(dir, "kg", "q", now());
    assert!(started.elapsed() < Duration::from_secs(5));
    assert_eq!(
        trace_step(dir, &trace("kg/q", "note", "two"), now())
            .unwrap_err()
            .code,
        "feed_trace_failed"
    );
    drop(held);
    // The answer stands, in its round; its step is missing, not made up.
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(kinds(dir, "kg", "q", now()), ["note"]);
    assert_eq!(thread.rounds[0].text.as_deref(), Some("Yes: go"));
}

#[test]
fn a_listed_thread_always_has_its_head_listed() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    let first = answer(dir, "fleet", "q", now());
    // Asked again, then pushed past the cap by newer cards; the overdue answer stays listed.
    std::fs::write(fleet.join("q.json"), CARD.replace("\"g1\"", "\"g2\"")).unwrap();
    let old = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000);
    std::fs::File::options()
        .write(true)
        .open(fleet.join("q.json"))
        .unwrap()
        .set_modified(old)
        .unwrap();
    for n in 0..300 {
        std::fs::write(fleet.join(format!("news-{n}.json")), r#"{"title":"news"}"#).unwrap();
    }
    let cards = list(dir, later(20 * 60));
    assert!(!cards.iter().any(|card| card.id == "q"));
    let overdue = cards
        .iter()
        .find(|card| card.id == format!("q/{first}"))
        .unwrap();
    assert_eq!(overdue.state, FeedState::Overdue);
    let summary = overdue.thread.as_ref().unwrap();
    assert!(summary.head);
    assert_eq!((summary.round, summary.rounds), (1, 1));
    assert_eq!(summary.bucket, FeedBucket::Blocked);
    // Its thread still has both rounds.
    assert_eq!(
        thread_of(dir, "fleet", "q", later(20 * 60))
            .unwrap()
            .rounds
            .len(),
        2
    );
}

#[test]
fn every_card_listed_under_one_id_has_its_thread() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    // The publisher's card tells of its work; the question waiting under its id asks.
    std::fs::write(
        fleet.join("q.json"),
        r#"{"title":"status","work":{"state":"moving","progress":"half"}}"#,
    )
    .unwrap();
    touch(&fleet.join("q.json"), later(-60));
    let waiting = receipts::create_waiting_dir(&fleet).unwrap();
    let question = CARD.replace("\"g1\"", "\"w1\"").replace(
        "\"title\"",
        r#""work":{"state":"blocked","blocked_on":"you: pick"},"title""#,
    );
    std::fs::write(waiting.join("q.json"), &question).unwrap();
    // Written after the publisher's card: the head is told by what `feed.act` answers, not
    // by time.
    touch(&waiting.join("q.json"), later(-30));
    let both: Vec<FeedCardInfo> = list(dir, now())
        .into_iter()
        .filter(|card| card.id == "q")
        .collect();
    assert_eq!(both.len(), 2);
    let mut seen: Vec<(u32, bool, Option<String>)> = both
        .iter()
        .map(|card| {
            let summary = card.thread.as_ref().unwrap();
            assert_eq!(summary.rounds, 2);
            assert_eq!(summary.bucket, FeedBucket::NeedsYou);
            // Each card its own work, and the waiting question, which `feed.act` answers,
            // its head.
            let work = summary.work.as_ref().unwrap();
            let asks = card.card.as_deref() == Some(question.as_str());
            assert_eq!(summary.head, asks);
            assert_eq!(
                work.state,
                if asks {
                    crate::api::schema::FeedWorkState::Blocked
                } else {
                    crate::api::schema::FeedWorkState::Moving
                }
            );
            (summary.round, summary.head, work.blocked_on.clone())
        })
        .collect();
    seen.sort();
    assert_eq!(seen.iter().filter(|(_, head, _)| *head).count(), 1);
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    assert_eq!(
        thread.head.unwrap().card.as_deref(),
        Some(question.as_str())
    );
    // A step traced on the id is about the question `feed.act` answers: the waiting one,
    // even beside a question of the publisher's own.
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    let (event, _) = trace_step(dir, &trace("fleet/q", "note", "x"), now()).unwrap();
    assert_eq!(event.generation.as_deref(), Some("w1"));
}

#[test]
fn receipts_and_questions_asked_again_each_show() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    // Receipts in one second are recorded as they were stored: A, B, then A again.
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    let token = answer(dir, "fleet", "q", now());
    for text in ["blocked on CI", "blocked on review", "blocked on CI"] {
        record_receipt(
            dir,
            "fleet/q",
            &token,
            FeedReceiptStatus::Failed,
            text,
            "w12",
            later(10),
        )
        .unwrap();
    }
    let receipts: Vec<String> = thread_of(dir, "fleet", "q", later(10))
        .unwrap()
        .events
        .into_iter()
        .filter(|event| event.kind == "receipt")
        .map(|event| event.text)
        .collect();
    assert_eq!(
        receipts,
        ["blocked on CI", "blocked on review", "blocked on CI"]
    );

    // A question with no generation asked again under its id is pushed once.
    let kg = plain(dir, "kg");
    let seen = dir.join("seen");
    new_cards(dir, &seen, now());
    let bare = r#"{"title":"Ship?","actions":[{"id":"yes","label":"Yes"}]}"#;
    std::fs::write(kg.join("b.json"), bare).unwrap();
    assert_eq!(new_cards(dir, &seen, later(1)).len(), 1);
    answer(dir, "kg", "b", later(10));
    std::fs::remove_file(kg.join("b.reply.json")).unwrap();
    std::fs::write(kg.join("b.json"), bare.replace("Ship?", "Ship now?")).unwrap();
    assert!(new_cards(dir, &seen, later(20)).is_empty());
    let thread = thread_of(dir, "kg", "b", later(20)).unwrap();
    assert_eq!(thread.rounds.len(), 2);
    assert_eq!(kinds(dir, "kg", "b", later(20)), ["asked", "answered"]);

    let mut ancient = trace("fleet/q", "note", "x");
    ancient.at = Some("0000-01-01T00:00:00+01:00".into());
    assert_eq!(
        trace_step(dir, &ancient, now()).unwrap_err().code,
        "invalid_params"
    );
}

#[test]
fn a_timeline_whose_first_step_was_never_written_still_goes() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    for id in ["empty", "cut"] {
        std::fs::write(kg.join(format!("{id}.json")), CARD).unwrap();
        trace_step(dir, &trace(&format!("kg/{id}"), "note", "x"), now()).unwrap();
        std::fs::remove_file(kg.join(format!("{id}.json"))).unwrap();
    }
    std::fs::write(timeline::path(&kg, "empty"), b"").unwrap();
    let whole = std::fs::read(timeline::path(&kg, "cut")).unwrap();
    let mut cut = b"{\"v\":1,\"id\":\"cu\n".to_vec();
    cut.extend(whole);
    std::fs::write(timeline::path(&kg, "cut"), cut).unwrap();
    let month = std::time::SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60);
    timeline::prune(dir, month);
    assert!(!timeline::path(&kg, "empty").exists());
    assert!(!timeline::path(&kg, "cut").exists());
}

#[cfg(unix)]
#[test]
fn a_timelines_folder_that_is_not_herdrs_own_is_never_used() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let a = plain(dir, "a");
    let b = plain(dir, "b");
    let c = plain(dir, "c");
    for source in [&a, &b, &c] {
        std::fs::write(source.join("q.json"), CARD).unwrap();
    }
    trace_step(dir, &trace("b/q", "note", "b's"), now()).unwrap();
    // a's timelines' folder is b's; c's herdr folder is b's.
    std::fs::create_dir_all(a.join(STATE_DIR)).unwrap();
    std::os::unix::fs::symlink(
        b.join(STATE_DIR).join("timeline"),
        a.join(STATE_DIR).join("timeline"),
    )
    .unwrap();
    std::os::unix::fs::symlink(b.join(STATE_DIR), c.join(STATE_DIR)).unwrap();
    // a's card is gone: b's timeline of the same id must not go with it.
    std::fs::remove_file(a.join("q.json")).unwrap();
    std::fs::write(a.join("r.json"), CARD).unwrap();
    let month = std::time::SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60);
    timeline::prune(dir, month);
    assert!(timeline::path(&b, "q").exists());
    for (source, id) in [("a", "r"), ("c", "q")] {
        assert!(thread_of(dir, source, id, now())
            .unwrap()
            .timeline_error
            .is_some());
        assert!(served(dir, source, id, now())
            .thread
            .unwrap()
            .last
            .is_none());
        assert_eq!(
            trace_step(dir, &trace(&format!("{source}/{id}"), "note", "x"), now())
                .unwrap_err()
                .code,
            "feed_read_failed"
        );
    }
    // Nothing of a's or c's was written into b's.
    assert_eq!(kinds(dir, "b", "q", now()), ["note"]);
    assert_eq!(
        std::fs::read_dir(b.join(STATE_DIR).join("timeline"))
            .unwrap()
            .count(),
        1
    );
    // Only herdr's own names are ever removed.
    let stray = b.join(STATE_DIR).join("timeline").join("notes.jsonl");
    std::fs::write(&stray, b"").unwrap();
    timeline::prune(dir, month);
    assert!(stray.exists());
}

#[cfg(unix)]
#[test]
fn a_timeline_linked_from_another_source_is_never_used() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let a = plain(dir, "a");
    let b = plain(dir, "b");
    for source in [&a, &b] {
        std::fs::write(source.join("q.json"), CARD).unwrap();
    }
    trace_step(dir, &trace("b/q", "note", "b's"), now()).unwrap();
    trace_step(dir, &trace("a/r", "note", "a's"), now()).unwrap_err();
    std::fs::write(a.join("r.json"), CARD).unwrap();
    trace_step(dir, &trace("a/r", "note", "a's"), now()).unwrap();
    // b's timeline of q is a's of q too, under another name.
    std::fs::hard_link(timeline::path(&b, "q"), timeline::path(&a, "q")).unwrap();
    assert!(thread_of(dir, "a", "q", now())
        .unwrap()
        .timeline_error
        .is_some());
    assert!(thread_of(dir, "b", "q", now())
        .unwrap()
        .timeline_error
        .is_some());
    assert!(trace_step(dir, &trace("a/q", "note", "x"), now()).is_err());
    assert_eq!(kinds(dir, "a", "r", now()), ["note"]);
    // A link in a timeline's place is refused the same way.
    std::fs::remove_file(timeline::path(&a, "q")).unwrap();
    std::os::unix::fs::symlink(timeline::path(&b, "q"), timeline::path(&a, "q")).unwrap();
    assert!(thread_of(dir, "a", "q", now())
        .unwrap()
        .timeline_error
        .is_some());
    assert_eq!(kinds(dir, "b", "q", now()), ["note"]);
}

#[cfg(unix)]
#[test]
fn an_answer_herdr_could_not_save_is_shown_withdrawn() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    // The store takes its lock, and the answer is checked, but can't be written.
    let store = receipts::store(&fleet);
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join(".lock"), b"").unwrap();
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o500)).unwrap();
    let refused = act(
        dir,
        &FeedActParams {
            source: "fleet".into(),
            id: "q".into(),
            generation: Some("g1".into()),
            action: Some("yes".into()),
            text: None,
        },
        HANDLER_TIMEOUT,
        now(),
    );
    std::fs::set_permissions(&store, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert_eq!(refused.unwrap_err().code, "feed_write_failed");
    assert_eq!(kinds(dir, "fleet", "q", now()), ["answered", "withdrawn"]);
    assert_eq!(
        served(dir, "fleet", "q", now()).state,
        FeedState::Unanswered
    );
}

#[cfg(unix)]
#[test]
fn an_answer_is_recorded_before_on_reply_hears_of_it() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    // A hook that records a step of its own as soon as it is woken.
    let line = r#"{"v":1,"id":"q","at":"2027-01-15T08:00:00Z","recorded_at":"2027-01-15T08:00:00Z","kind":"note","by":"hook","text":"took it"}"#;
    let script = format!(
        "#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' '{line}' >> '{}'\n",
        timeline::path(&fleet, "q").display()
    );
    std::fs::write(fleet.join("on-reply"), script).unwrap();
    std::fs::set_permissions(
        fleet.join("on-reply"),
        std::fs::Permissions::from_mode(0o700),
    )
    .unwrap();
    act(
        dir,
        &FeedActParams {
            source: "fleet".into(),
            id: "q".into(),
            generation: Some("g1".into()),
            action: Some("yes".into()),
            text: None,
        },
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
    let recorded: Vec<(Option<u64>, String)> = thread_of(dir, "fleet", "q", now())
        .unwrap()
        .events
        .into_iter()
        .map(|event| (event.seq, event.kind))
        .collect();
    assert_eq!(
        recorded,
        [
            (Some(1), "answered".to_owned()),
            (Some(2), "note".to_owned())
        ]
    );
}

#[cfg(unix)]
#[test]
fn a_legacy_answer_is_recorded_before_its_handler_runs() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("q.json"), CARD).unwrap();
    // A handler that records a step of its own while it runs.
    let line = r#"{"v":1,"id":"q","at":"2027-01-15T08:00:00Z","recorded_at":"2027-01-15T08:00:00Z","kind":"progress","by":"hook","text":"started"}"#;
    let script = format!(
        "#!/bin/sh\ncat > /dev/null\nprintf '%s\\n' '{line}' >> '{}'\n",
        timeline::path(&kg, "q").display()
    );
    std::fs::write(kg.join("on-reply"), script).unwrap();
    std::fs::set_permissions(kg.join("on-reply"), std::fs::Permissions::from_mode(0o700)).unwrap();
    act(
        dir,
        &FeedActParams {
            source: "kg".into(),
            id: "q".into(),
            generation: None,
            action: Some("yes".into()),
            text: None,
        },
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
    assert_eq!(kinds(dir, "kg", "q", now()), ["answered", "progress"]);
}

#[cfg(unix)]
#[test]
fn a_step_kept_from_its_timeline_is_missing_not_made_up() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    let token = answer(dir, "fleet", "q", now());
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Failed,
        "blocked on CI",
        "w12",
        later(10),
    )
    .unwrap();
    // The next one is stored while its step can't be recorded.
    let held = std::fs::File::open(timeline::path(&fleet, "q")).unwrap();
    held.lock().unwrap();
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Failed,
        "blocked on review",
        "w12",
        later(20),
    )
    .unwrap();
    drop(held);
    // Taken again, it was stored before: nothing new to record, at a later time least of all.
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Failed,
        "blocked on review",
        "w12",
        later(60),
    )
    .unwrap();
    let thread = thread_of(dir, "fleet", "q", later(70)).unwrap();
    let receipts: Vec<&str> = thread
        .events
        .iter()
        .filter(|event| event.kind == "receipt")
        .map(|event| event.text.as_str())
        .collect();
    assert_eq!(receipts, ["blocked on CI"]);
    // The round says what the answer's receipt is.
    assert_eq!(
        thread.rounds[0].receipt.as_ref().unwrap().text,
        "blocked on review"
    );
}

#[test]
fn a_step_names_its_round_only_by_its_answer_or_question() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    let first = answer(dir, "fleet", "q", now());
    std::fs::write(fleet.join("q.json"), CARD.replace("\"g1\"", "\"g2\"")).unwrap();
    let mut named = trace("fleet/q", "note", "of the first answer");
    named.answer = Some(first.clone());
    trace_step(dir, &named, later(1)).unwrap();
    let mut asked = trace("fleet/q", "note", "of the second question");
    asked.generation = Some("g2".into());
    trace_step(dir, &asked, later(2)).unwrap();
    let mut gone = trace("fleet/q", "note", "of an answer no longer kept");
    gone.answer = Some("1700000000-00000000000000aa".into());
    trace_step(dir, &gone, later(3)).unwrap();
    let mut neither = trace("fleet/q", "note", "of nothing named");
    neither.generation = Some("g9".into());
    trace_step(dir, &neither, later(4)).unwrap();
    let rounds: Vec<(String, Option<u32>)> = thread_of(dir, "fleet", "q", later(5))
        .unwrap()
        .events
        .into_iter()
        .filter(|event| event.kind == "note")
        .map(|event| (event.text, event.round))
        .collect();
    assert_eq!(
        rounds,
        [
            ("of the first answer".to_owned(), Some(1)),
            ("of the second question".to_owned(), Some(2)),
            ("of an answer no longer kept".to_owned(), None),
            ("of nothing named".to_owned(), None),
        ]
    );
}

#[test]
fn answers_given_in_one_second_keep_the_order_they_were_given_in() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    touch(&fleet.join("q.json"), later(-60));
    answer(dir, "fleet", "q", now());
    // Asked again in place, its file's time kept, and answered in the same second.
    std::fs::write(fleet.join("q.json"), CARD.replace("\"g1\"", "\"g2\"")).unwrap();
    touch(&fleet.join("q.json"), later(-60));
    let second = answer(dir, "fleet", "q", now());
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    let generations: Vec<Option<String>> = thread
        .rounds
        .iter()
        .map(|round| round.generation.clone())
        .collect();
    assert_eq!(generations, [Some("g1".to_owned()), Some("g2".to_owned())]);
    assert_eq!(thread.head.unwrap().id, format!("q/{second}"));
}

#[test]
fn a_whole_step_left_without_its_line_end_counts_once() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("q.json"), CARD).unwrap();
    let mut keyed = trace("kg/q", "deployed", "v1");
    keyed.key = Some("deploy#1".into());
    trace_step(dir, &keyed, now()).unwrap();
    // Its writer died before the line end.
    let path = timeline::path(&kg, "q");
    let bytes = std::fs::read(&path).unwrap();
    std::fs::write(&path, &bytes[..bytes.len() - 1]).unwrap();
    let (_, duplicate) = trace_step(dir, &keyed, later(1)).unwrap();
    assert!(duplicate);
    trace_step(dir, &trace("kg/q", "note", "after"), later(2)).unwrap();
    let thread = thread_of(dir, "kg", "q", later(2)).unwrap();
    assert_eq!(thread.unreadable, 0);
    let texts: Vec<&str> = thread
        .events
        .iter()
        .map(|event| event.text.as_str())
        .collect();
    assert_eq!(texts, ["v1", "after"]);
}

#[test]
fn only_files_of_exactly_a_card_keep_its_thread() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    // A card named `team@q`, or `q.v2`, is not card `q`.
    std::fs::write(kg.join("team@q.json"), CARD).unwrap();
    std::fs::write(kg.join("q.v2.json"), CARD).unwrap();
    assert_eq!(
        trace_step(dir, &trace("kg/q", "note", "x"), now())
            .unwrap_err()
            .code,
        "feed_card_not_found"
    );
    std::fs::write(kg.join("q.json"), CARD).unwrap();
    trace_step(dir, &trace("kg/q", "note", "x"), now()).unwrap();
    std::fs::remove_file(kg.join("q.json")).unwrap();
    let month = std::time::SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60);
    timeline::prune(dir, month);
    assert!(!timeline::path(&kg, "q").exists());
    // Ids as long as the file system allows have threads too.
    let long = "中".repeat(80);
    std::fs::write(kg.join(format!("{long}.json")), CARD).unwrap();
    trace_step(dir, &trace(&format!("kg/{long}"), "note", "long"), now()).unwrap();
    assert_eq!(thread_of(dir, "kg", &long, now()).unwrap().id, long);
    // Names are told from the folder, not from a length or a character the system allows.
    assert!(super::is_card_name(&"中".repeat(100)));
    assert!(!super::is_card_name(&"x".repeat(4097)));
    for bad in ["", ".hidden", "a/b", "a\0b"] {
        assert!(!super::is_card_name(bad), "{bad:?}");
    }
    #[cfg(unix)]
    {
        let odd = plain(dir, "k\\g");
        std::fs::write(odd.join("a\\b.json"), CARD).unwrap();
        trace_step(dir, &trace("k\\g/a\\b", "note", "odd"), now()).unwrap();
        assert_eq!(kinds(dir, "k\\g", "a\\b", now()), ["note"]);
    }
}

#[test]
fn a_thread_is_as_new_as_its_newest_recorded_step() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(
        fleet.join("w.json"),
        r#"{"title":"w","work":{"state":"blocked","blocked_on":"vendor","until":"2027-02-01T00:00:00Z"}}"#,
    )
    .unwrap();
    trace_step(dir, &trace("fleet/w", "note", "now"), later(100)).unwrap();
    let mut backdated = trace("fleet/w", "note", "a week ago");
    backdated.at = Some("2027-01-08T08:00:00Z".into());
    trace_step(dir, &backdated, later(200)).unwrap();
    // A step whose writer read the clock before the last one was recorded is not recorded
    // before it.
    trace_step(dir, &trace("fleet/w", "note", "slow"), later(150)).unwrap();
    let recorded: Vec<String> = thread_of(dir, "fleet", "w", later(300))
        .unwrap()
        .events
        .into_iter()
        .map(|event| event.recorded_at.unwrap())
        .collect();
    let at = |seconds| {
        later(seconds)
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap()
    };
    assert_eq!(recorded, [at(100), at(200), at(200)]);
    let summary = served(dir, "fleet", "w", later(300)).thread.unwrap();
    assert_eq!(
        summary.updated_at,
        super::time_stamp(later(200).unix_timestamp())
    );
    // A scheduled wait's end is not since when it waits.
    assert_eq!(summary.bucket, FeedBucket::Blocked);
    assert_ne!(summary.since.as_deref(), Some("2027-02-01T00:00:00Z"));
}

#[test]
fn a_damaged_time_on_a_timeline_holds_nothing_up() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    trace_step(dir, &trace("fleet/q", "note", "one"), now()).unwrap();
    // A line a writer could never have written: its time can't even be told in UTC, and
    // another far ahead of any clock.
    for recorded in ["9999-12-31T23:59:59-23:59", "9000-01-01T00:00:00Z"] {
        let line = format!(
            r#"{{"v":1,"id":"q","at":"{recorded}","recorded_at":"{recorded}","kind":"note","by":"x","text":"odd"}}"#
        );
        std::fs::OpenOptions::new()
            .append(true)
            .open(timeline::path(&fleet, "q"))
            .unwrap()
            .write_all(format!("{line}\n").as_bytes())
            .unwrap();
        let (event, _) = trace_step(dir, &trace("fleet/q", "note", "after"), later(5)).unwrap();
        assert_eq!(
            event.recorded_at.as_deref(),
            Some(
                later(5)
                    .format(&time::format_description::well_known::Rfc3339)
                    .unwrap()
                    .as_str()
            )
        );
    }
    // Answering records its step as before.
    answer(dir, "fleet", "q", later(10));
    assert_eq!(
        kinds(dir, "fleet", "q", later(10))
            .last()
            .map(String::as_str),
        Some("answered")
    );
}

#[test]
fn a_long_last_step_is_still_found() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("q.json"), CARD).unwrap();
    trace_step(dir, &trace("kg/q", "note", "short"), now()).unwrap();
    let long = "x".repeat(8 * 1024);
    trace_step(dir, &trace("kg/q", "note", &long), later(1)).unwrap();
    assert_eq!(
        served(dir, "kg", "q", later(1))
            .thread
            .unwrap()
            .last
            .unwrap()
            .text,
        long
    );
}
