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

fn kinds(dir: &Path, source: &str, id: &str, at: OffsetDateTime) -> Vec<(String, bool)> {
    thread_of(dir, source, id, at)
        .unwrap()
        .events
        .into_iter()
        .map(|event| (event.kind, event.derived))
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
    let steps: Vec<(&str, Option<u32>, bool)> = thread
        .events
        .iter()
        .map(|event| (event.kind.as_str(), event.round, event.derived))
        .collect();
    // Each question is dated by its card's file: the first as its answer kept it.
    assert_eq!(
        steps,
        [
            ("asked", Some(1), true),
            ("answered", Some(1), false),
            ("merged", Some(1), false),
            ("receipt", Some(1), false),
            ("asked", Some(2), true),
        ]
    );
    assert_eq!(thread.events[1].text, "Yes: go");
    assert_eq!(thread.events[3].meta["status"], "done");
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
    assert!(full.events.iter().all(|event| event.derived));
    // Answering works as before, the step left out of a timeline herdr won't grow.
    answer(dir, "fleet", "q", later(90));
    assert_eq!(
        std::fs::metadata(timeline::path(&fleet, "q"))
            .unwrap()
            .len(),
        3 * 1024 * 1024
    );
    assert!(kinds(dir, "fleet", "q", later(90)).contains(&("answered".to_owned(), true)));
}

#[test]
fn answers_from_before_timelines_are_shown_once() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("old.json"), CARD).unwrap();
    touch(&kg.join("old.json"), later(-2 * 3600));
    std::fs::write(
        kg.join("old.reply.json"),
        r#"{"action":"yes","at":"2027-01-15T07:00:00Z","answer":"1800000000-0000000000000001"}"#,
    )
    .unwrap();
    assert_eq!(
        kinds(dir, "kg", "old", now()),
        [("asked".to_owned(), true), ("answered".to_owned(), true)]
    );
    // One herdr answered records it: shown once, as recorded.
    std::fs::write(kg.join("new.json"), CARD).unwrap();
    touch(&kg.join("new.json"), later(-60));
    answer(dir, "kg", "new", now());
    assert_eq!(
        kinds(dir, "kg", "new", now()),
        [("asked".to_owned(), true), ("answered".to_owned(), false)]
    );
    // A receipt taken again is recorded once.
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    let token = answer(dir, "fleet", "q", now());
    for _ in 0..2 {
        record_receipt(
            dir,
            "fleet/q",
            &token,
            FeedReceiptStatus::Failed,
            "blocked",
            "w12",
            later(10),
        )
        .unwrap();
    }
    let steps = kinds(dir, "fleet", "q", later(20));
    assert_eq!(
        steps.iter().filter(|(kind, _)| kind == "receipt").count(),
        1
    );
    assert_eq!(
        served(dir, "fleet", &format!("q/{token}"), later(20))
            .thread
            .unwrap()
            .bucket,
        FeedBucket::Blocked
    );
}

#[cfg(unix)]
#[test]
fn an_answer_a_handler_takes_back_records_nothing() {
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
    assert!(!timeline::path(&kg, "q").exists());
}

#[test]
fn trace_checks_its_fields_keys_and_card() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    let code = |params: &FeedTraceParams| trace_step(dir, params, now()).unwrap_err().code;
    for kind in ["asked", "answered", "receipt"] {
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
    assert_eq!(kinds(dir, "fleet", "q", now()).len(), 3);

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
    let recorded: Vec<&str> = events
        .iter()
        .filter(|event| !event.derived)
        .map(|event| event.text.as_str())
        .collect();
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
        .filter(|event| !event.derived)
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
        "feed_trace_failed"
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
            asked.derived,
            asked.generation.as_deref()
        ),
        ("asked", false, Some("g1"))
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
    assert_eq!(summary("late").bucket, FeedBucket::Blocked);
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
    timeline::remove_quiet(&looked, &path, |_| true);
    assert!(path.exists());
    // The file it opened, still there and quiet, it removes.
    let looked = std::fs::File::open(&path).unwrap();
    timeline::remove_quiet(&looked, &path, |_| true);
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
    // The answer stands, shown from what is kept.
    assert!(kinds(dir, "kg", "q", now()).contains(&("answered".to_owned(), true)));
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
    // The publisher's card only informs; the question waiting under its id is open.
    std::fs::write(fleet.join("q.json"), r#"{"title":"status"}"#).unwrap();
    touch(&fleet.join("q.json"), later(-60));
    let waiting = receipts::create_waiting_dir(&fleet).unwrap();
    std::fs::write(waiting.join("q.json"), CARD.replace("\"g1\"", "\"w1\"")).unwrap();
    touch(&waiting.join("q.json"), later(-30));
    let both: Vec<FeedCardInfo> = list(dir, now())
        .into_iter()
        .filter(|card| card.id == "q")
        .collect();
    assert_eq!(both.len(), 2);
    let mut rounds: Vec<u32> = both
        .iter()
        .map(|card| {
            let summary = card.thread.as_ref().unwrap();
            assert!(summary.head);
            assert_eq!(summary.rounds, 2);
            assert_eq!(summary.bucket, FeedBucket::NeedsYou);
            summary.round
        })
        .collect();
    rounds.sort_unstable();
    assert_eq!(rounds, [1, 2]);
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
    // Two receipts in one second that say different things are two steps.
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    let token = answer(dir, "fleet", "q", now());
    for text in ["blocked on CI", "blocked on review"] {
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
    assert_eq!(receipts, ["blocked on CI", "blocked on review"]);

    // A question with no generation asked again under its id is pushed once; the round
    // asked again still shows it was asked.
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
    let asked: Vec<(Option<u32>, bool)> = thread
        .events
        .iter()
        .filter(|event| event.kind == "asked")
        .map(|event| (event.round, event.derived))
        .collect();
    assert!(asked.contains(&(Some(1), false)), "{asked:?}");
    assert!(asked.contains(&(Some(2), true)), "{asked:?}");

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
    for source in [&a, &b] {
        std::fs::write(source.join("q.json"), CARD).unwrap();
    }
    trace_step(dir, &trace("b/q", "note", "b's"), now()).unwrap();
    std::fs::create_dir_all(a.join(STATE_DIR)).unwrap();
    std::os::unix::fs::symlink(
        b.join(STATE_DIR).join("timeline"),
        a.join(STATE_DIR).join("timeline"),
    )
    .unwrap();
    // a's card is gone: b's timeline of the same id must not go with it.
    std::fs::remove_file(a.join("q.json")).unwrap();
    std::fs::write(a.join("r.json"), CARD).unwrap();
    let month = std::time::SystemTime::now() + Duration::from_secs(31 * 24 * 60 * 60);
    timeline::prune(dir, month);
    assert!(timeline::path(&b, "q").exists());
    assert!(thread_of(dir, "a", "r", now())
        .unwrap()
        .timeline_error
        .is_some());
    assert!(served(dir, "a", "r", now()).thread.unwrap().last.is_none());
    assert_eq!(
        trace_step(dir, &trace("a/r", "note", "x"), now())
            .unwrap_err()
            .code,
        "feed_read_failed"
    );
    // Only herdr's own names are ever removed.
    let stray = b.join(STATE_DIR).join("timeline").join("notes.jsonl");
    std::fs::write(&stray, b"").unwrap();
    timeline::prune(dir, month);
    assert!(stray.exists());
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
        .filter(|event| !event.derived)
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

#[test]
fn history_is_rebuilt_from_every_answer_kept() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    // A managed answer keeps when its question's card was written: its asking shows even
    // once the publisher has removed the card.
    let fleet = managed(dir, "fleet");
    std::fs::write(fleet.join("q.json"), CARD).unwrap();
    touch(&fleet.join("q.json"), later(-600));
    answer(dir, "fleet", "q", now());
    std::fs::remove_file(fleet.join("q.json")).unwrap();
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    let asked = thread
        .events
        .iter()
        .find(|event| event.kind == "asked")
        .unwrap();
    assert!(asked.derived);
    assert_eq!(asked.round, Some(1));
    assert_eq!(
        asked.at,
        super::time_stamp(later(-600).unix_timestamp()).unwrap()
    );
    // A reply an older herdr wrote, with no answer token, still shows.
    let kg = plain(dir, "kg");
    std::fs::write(kg.join("old.json"), CARD).unwrap();
    std::fs::write(
        kg.join("old.reply.json"),
        r#"{"action":"yes","text":"fine","at":"2027-01-15T07:00:00Z"}"#,
    )
    .unwrap();
    let answered: Vec<(String, Option<String>)> = thread_of(dir, "kg", "old", now())
        .unwrap()
        .events
        .into_iter()
        .filter(|event| event.kind == "answered")
        .map(|event| (event.text, event.answer))
        .collect();
    assert_eq!(answered, [("Yes: fine".to_owned(), None)]);
}

#[cfg(unix)]
#[test]
fn a_receipt_the_timeline_missed_shows_beside_an_earlier_one() {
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
    let receipts: Vec<(String, bool)> = thread_of(dir, "fleet", "q", later(30))
        .unwrap()
        .events
        .into_iter()
        .filter(|event| event.kind == "receipt")
        .map(|event| (event.text, event.derived))
        .collect();
    assert_eq!(
        receipts,
        [
            ("blocked on CI".to_owned(), false),
            ("blocked on review".to_owned(), true)
        ]
    );
}

#[test]
fn a_question_without_a_generation_is_matched_to_its_own_round() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let dated = |title: &str, date: &str| {
        format!(r#"{{"title":"{title}","date":"{date}","actions":[{{"id":"yes","label":"Yes"}}]}}"#)
    };
    std::fs::write(kg.join("b.json"), dated("One?", "2027-01-15T07:00:00Z")).unwrap();
    answer(dir, "kg", "b", now());
    std::fs::remove_file(kg.join("b.reply.json")).unwrap();
    std::fs::write(kg.join("b.json"), dated("Two?", "2027-01-15T08:10:00Z")).unwrap();
    // Round 2 was pushed (recorded); round 1 never was.
    timeline::record(
        &kg,
        &timeline::Step {
            id: "b",
            at: later(600),
            kind: "asked",
            by: "kg",
            text: "Two?",
            generation: None,
            answer: None,
            meta: BTreeMap::new(),
            key: None,
        },
        later(600),
    );
    let asked: Vec<(Option<u32>, bool, String)> = thread_of(dir, "kg", "b", later(700))
        .unwrap()
        .events
        .into_iter()
        .filter(|event| event.kind == "asked")
        .map(|event| (event.round, event.derived, event.text))
        .collect();
    assert_eq!(
        asked,
        [
            (Some(1), true, "One?".to_owned()),
            (Some(2), false, "Two?".to_owned())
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
        .filter(|event| !event.derived)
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
    // Ids as long as file names allow have threads too.
    let long = "l".repeat(200);
    std::fs::write(kg.join(format!("{long}.json")), CARD).unwrap();
    trace_step(dir, &trace(&format!("kg/{long}"), "note", "long"), now()).unwrap();
    assert_eq!(thread_of(dir, "kg", &long, now()).unwrap().id, long);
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
    let summary = served(dir, "fleet", "w", later(300)).thread.unwrap();
    assert_eq!(
        summary.updated_at,
        super::time_stamp(later(200).unix_timestamp())
    );
    // A scheduled wait's end is not since when it waits.
    assert_eq!(summary.bucket, FeedBucket::Blocked);
    assert_ne!(summary.since.as_deref(), Some("2027-02-01T00:00:00Z"));
}
