use super::*;
use crate::api::schema::{FeedActParams, FeedCardRef, FeedReceiptStatus, FeedTraceParams};
use serde_json::json;
use std::io::Write as _;
use std::time::Duration;

const DAY: u64 = 24 * 60 * 60;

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

/// Now, to the second: what herdr compares with file times is real time.
fn now() -> OffsetDateTime {
    OffsetDateTime::from_unix_timestamp(OffsetDateTime::now_utc().unix_timestamp()).unwrap()
}

fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

fn plain(dir: &Path, name: &str) -> PathBuf {
    let source = dir.join(name);
    std::fs::create_dir_all(&source).unwrap();
    source
}

/// A source in receipt mode.
fn managed(dir: &Path, name: &str) -> PathBuf {
    let source = plain(dir, name);
    std::fs::write(source.join(".receipt-mode"), b"").unwrap();
    source
}

fn write(path: &Path, value: serde_json::Value) {
    std::fs::write(path, serde_json::to_vec(&value).unwrap()).unwrap();
}

fn age_all(folder: &Path, by: Duration) {
    for entry in std::fs::read_dir(folder).unwrap().flatten() {
        if entry.path().is_file() {
            age(&entry.path(), by);
        }
    }
}

fn age(path: &Path, by: Duration) {
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(SystemTime::now() - by)
        .unwrap();
}

fn question(title: &str, generation: Option<&str>) -> serde_json::Value {
    let mut card = json!({
        "title": title,
        "actions": [{"id": "yes", "label": "Yes"}, {"id": "no", "label": "No"}],
    });
    if let Some(generation) = generation {
        card["receipt_generation"] = json!(generation);
    }
    card
}

fn find<'a>(cards: &'a [FeedCardInfo], source: &str, id: &str) -> &'a FeedCardInfo {
    cards
        .iter()
        .find(|card| card.source == source && card.id == id)
        .unwrap_or_else(|| panic!("{source}/{id} is not listed"))
}

fn summary(card: &FeedCardInfo) -> &FeedThreadSummary {
    card.thread
        .as_ref()
        .expect("every listed card has its thread")
}

/// The thread ids of the listed heads, in the order listed.
fn heads(cards: &[FeedCardInfo]) -> Vec<String> {
    cards
        .iter()
        .filter_map(|card| card.thread.as_ref())
        .filter(|thread| thread.head)
        .map(|thread| thread.id.clone())
        .collect()
}

/// Answers `source/id` "yes" with the generation the app shows for it; returns the answer.
fn answer(dir: &Path, source: &str, id: &str, at: OffsetDateTime) -> String {
    let generation = list(dir, at)
        .into_iter()
        .find(|card| card.source == source && card.id == id)
        .unwrap_or_else(|| panic!("{source}/{id} is not listed to answer"))
        .question
        .map(|question| question.generation);
    act(
        dir,
        &FeedActParams {
            source: source.into(),
            id: id.into(),
            generation: generation.clone(),
            action: Some("yes".into()),
            text: Some("go ahead".into()),
        },
        HANDLER_TIMEOUT,
        at,
    )
    .unwrap();
    receipts::lookup(dir, source, id, generation.as_deref())
        .unwrap()
        .and_then(|reply| reply["answer"].as_str().map(str::to_owned))
        .or_else(|| {
            std::fs::read_to_string(dir.join(source).join(format!("{id}{REPLY_SUFFIX}")))
                .ok()
                .as_deref()
                .and_then(answer_of)
        })
        .expect("the answer has an id")
}

fn step(card: &str, kind: &str, text: &str) -> FeedTraceParams {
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

fn kinds(thread: &FeedThread) -> Vec<&str> {
    thread
        .events
        .iter()
        .map(|event| event.kind.as_str())
        .collect()
}

/// Every file under `dir` with its bytes.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut files = BTreeMap::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(next) = todo.pop() {
        for entry in std::fs::read_dir(&next).unwrap() {
            let path = entry.unwrap().path();
            if path.is_dir() {
                todo.push(path);
            } else {
                files.insert(path.clone(), std::fs::read(&path).unwrap());
            }
        }
    }
    files
}

#[test]
fn a_timeline_appends_in_order_dedups_by_key_and_keeps_what_it_cannot_read() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("note.json"), json!({"title": "Shipped"}));
    let mut merged = step("kg/note", "merged", "PR merged");
    merged.meta.insert("pr".into(), "wwelder/herdr#36".into());
    merged.key = Some("merged:36".into());
    let (first, duplicate) = trace_step(dir, &merged, now()).unwrap();
    assert!(!duplicate);
    assert_eq!(first.seq, Some(1));
    assert_eq!(first.meta["pr"], "wwelder/herdr#36");
    assert!(!first.derived);
    // The same key again is the step already recorded, not a second one.
    let mut again = merged.clone();
    again.text = "merged again".into();
    let (found, duplicate) = trace_step(dir, &again, now()).unwrap();
    assert!(duplicate);
    assert_eq!(found.text, "PR merged");

    // A line a crash cut short is kept, counted, and never joined to the next step.
    let file = trace::path(&kg, "note");
    std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(br#"{"v":1,"seq":"#)
        .unwrap();
    let (deployed, _) = trace_step(dir, &step("kg/note", "deployed", "live on r2"), now()).unwrap();
    assert_eq!(deployed.seq, Some(2));
    let thread = thread_of(dir, "kg", "note", now()).unwrap();
    assert_eq!(thread.unreadable, 1);
    assert_eq!(kinds(&thread), ["merged", "deployed"]);
    assert_eq!(
        std::fs::read_to_string(&file).unwrap().lines().count(),
        3,
        "nothing is rewritten"
    );
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&file).unwrap().permissions().mode();
        assert_eq!(mode & 0o077, 0, "the timeline is herdr's alone");
    }

    let refused = |params: FeedTraceParams| trace_step(dir, &params, now()).unwrap_err().code;
    for kind in [
        "answered",
        "asked",
        "receipt",
        "followup",
        "Merged",
        "two words",
        "",
    ] {
        assert_eq!(
            refused(step("kg/note", kind, "x")),
            "invalid_params",
            "{kind}"
        );
    }
    assert_eq!(refused(step("kg/note", "note", "  ")), "invalid_params");
    let mut future = step("kg/note", "note", "x");
    future.at = Some(stamp(now() + secs(3600)));
    assert_eq!(refused(future), "invalid_params");
    let mut meta = step("kg/note", "note", "x");
    meta.meta.insert("PR".into(), "1".into());
    assert_eq!(refused(meta), "invalid_params");
    assert_eq!(refused(step("kg", "note", "x")), "invalid_params");
    assert_eq!(refused(step("kg/../x", "note", "x")), "invalid_params");
    assert_eq!(
        refused(step("kg/missing", "note", "x")),
        "feed_card_not_found"
    );
    let mut unknown = step("kg/note", "note", "x");
    unknown.answer = Some("1-00".into());
    assert_eq!(refused(unknown), "feed_round_not_found");

    // A full timeline refuses more, and says so.
    write(&kg.join("full.json"), json!({"title": "Busy"}));
    trace_step(dir, &step("kg/full", "note", "first"), now()).unwrap();
    std::fs::write(trace::path(&kg, "full"), "x\n".repeat(trace::MAX_LINES)).unwrap();
    assert_eq!(refused(step("kg/full", "note", "x")), "feed_trace_full");
}

#[test]
fn steps_after_done_join_the_answered_round_and_outlive_the_card() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let card = fleet.join("ws-1.json");
    let mut asking = question("Ship feed threads?", Some("g1"));
    asking["work"] =
        json!({"state": "blocked", "blocked_on": "you: approve the design", "priority": 2});
    write(&card, asking);
    let t0 = now() - secs(3600);
    let open = list(dir, t0);
    assert_eq!(
        summary(find(&open, "fleet", "ws-1")).bucket,
        FeedBucket::NeedsYou
    );

    let token = answer(dir, "fleet", "ws-1", t0);
    // The publisher keeps the card, and its work, up to date under the answered generation.
    write(
        &card,
        json!({
            "title": "Ship feed threads?",
            "receipt_generation": "g1",
            "work": {"state": "moving", "progress": "building", "progress_at": stamp(t0 + secs(60)), "priority": 2},
        }),
    );
    record_receipt(
        dir,
        "fleet/ws-1",
        &token,
        FeedReceiptStatus::Done,
        "PR merged",
        "w12",
        t0 + secs(600),
    )
    .unwrap();
    // A step after the receipt belongs to the newest round: the answer it followed.
    let mut deployed = step("fleet/ws-1", "deployed", "live on r2 and the hosts");
    deployed.at = Some(stamp(t0 + secs(1200)));
    let (event, _) = trace_step(dir, &deployed, now()).unwrap();
    assert_eq!(event.answer.as_deref(), Some(token.as_str()));
    assert_eq!(event.generation.as_deref(), Some("g1"));

    let thread = thread_of(dir, "fleet", "ws-1", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "answered", "receipt", "deployed"]);
    assert_eq!(thread.rounds.len(), 1);
    assert_eq!(thread.rounds[0].answer.as_deref(), Some(token.as_str()));
    assert_eq!(thread.rounds[0].state, FeedState::Done);
    assert!(thread.events.iter().all(|event| event.round == Some(1)));
    assert_eq!(thread.events[1].text, "Yes: go ahead");
    assert_eq!(thread.events[2].by, "w12");
    // The work is the live card's, though the listing shows the card as its answer.
    assert_eq!(thread.bucket, FeedBucket::Moving);
    assert_eq!(
        thread
            .work
            .as_ref()
            .and_then(|work| work.progress.as_deref()),
        Some("building")
    );
    let listed = list(dir, now());
    let head = find(&listed, "fleet", &format!("ws-1/{token}"));
    assert!(summary(head).head);
    assert_eq!(
        summary(head).events,
        4,
        "asked, answered, receipt and deployed, as recorded"
    );
    assert_eq!(
        summary(head).last.as_ref().map(|last| last.kind.as_str()),
        Some("deployed")
    );

    // The publisher drops the card: the answer and the timeline stay, and take steps.
    std::fs::remove_file(&card).unwrap();
    trace_step(dir, &step("fleet/ws-1", "note", "follow-up filed"), now()).unwrap();
    let thread = thread_of(dir, "fleet", "ws-1", now()).unwrap();
    assert_eq!(thread.bucket, FeedBucket::Settled, "no live card, no work");
    assert_eq!(thread.events.last().unwrap().text, "follow-up filed");
}

#[test]
fn herdr_state_from_before_threads_lists_as_before_and_reads_as_threads() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let state = kg.join(STATE_DIR);
    std::fs::create_dir(&state).unwrap();
    let t = now() - secs(DAY);
    // Answered by a herdr from before answers had ids: a reply file and nothing kept.
    write(&kg.join("old.json"), question("Old?", None));
    write(
        &kg.join("old.reply.json"),
        json!({"action": "yes", "at": stamp(t)}),
    );
    // Answered by the herdr before threads: the reply carries the answer, herdr kept copies.
    let kept = format!("{}-00000000000000a1", t.unix_timestamp() + 60);
    let reply =
        json!({"action": "no", "text": "not yet", "at": stamp(t + secs(60)), "answer": kept});
    write(&kg.join("q.json"), question("Add?", None));
    write(&kg.join("q.reply.json"), reply.clone());
    write(
        &state.join(format!("{kept}@q.json")),
        question("Add?", None),
    );
    write(&state.join(format!("{kept}@q.reply.json")), reply);
    // A kept answer whose card its script removed.
    let gone = format!("{}-00000000000000b2", t.unix_timestamp() + 120);
    write(
        &state.join(format!("{gone}@gone.json")),
        question("Gone?", None),
    );
    write(
        &state.join(format!("{gone}@gone.reply.json")),
        json!({"action": "yes", "at": stamp(t + secs(120)), "answer": gone}),
    );
    write(&kg.join("info.json"), json!({"title": "news"}));
    std::fs::write(state.join(READ_FILE), "\"info\"\n").unwrap();
    let before = snapshot(dir);

    let cards = list(dir, now());
    let mut ids: Vec<&str> = cards.iter().map(|card| card.id.as_str()).collect();
    ids.sort_unstable();
    let gone_id = format!("gone/{gone}");
    assert_eq!(ids, [gone_id.as_str(), "info", "old", "q"]);
    assert!(cards.iter().all(|card| card.read));
    assert!(cards
        .iter()
        .all(|card| summary(card).bucket == FeedBucket::Settled));
    assert!(cards.iter().all(|card| summary(card).head));
    // Listing records what the files say happened, once: each answer with its question.
    let events = |id: &str| summary(find(&cards, "kg", id)).events;
    assert_eq!(
        (events("q"), events("old"), events(&gone_id), events("info")),
        (2, 2, 2, 0)
    );
    assert_eq!(summary(find(&cards, "kg", "q")).rounds, 1);
    assert_eq!(summary(find(&cards, "kg", "info")).rounds, 0);

    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "answered"]);
    assert!(thread.events.iter().all(|event| event.derived));
    assert_eq!(thread.events[1].text, "No: not yet");
    assert_eq!(thread.events[1].answer.as_deref(), Some(kept.as_str()));
    let thread = thread_of(dir, "kg", &gone_id, now()).unwrap();
    assert_eq!(thread.id, "gone");
    assert_eq!(thread.rounds.len(), 1);
    assert_eq!(
        thread_of(dir, "kg", "nothing", now()).unwrap_err().code,
        "feed_card_not_found"
    );
    // Reading writes only herdr's own timelines, and only what they did not have yet.
    let after = snapshot(dir);
    let timelines = state.join("thread");
    let outside = |files: &BTreeMap<PathBuf, Vec<u8>>| -> BTreeMap<PathBuf, Vec<u8>> {
        files
            .iter()
            .filter(|(path, _)| !path.starts_with(&timelines))
            .map(|(path, bytes)| (path.clone(), bytes.clone()))
            .collect()
    };
    assert_eq!(outside(&after), outside(&before));
    list(dir, now());
    thread_of(dir, "kg", "q", now()).unwrap();
    // Nothing more is recorded; the stamp of the timelines' lock moves with each holder.
    let stamped = |mut files: BTreeMap<PathBuf, Vec<u8>>| {
        files.remove(&timelines.join(".stamp"));
        files
    };
    assert_eq!(stamped(snapshot(dir)), stamped(after));

    // A card without a thread is served as before: no `thread` key.
    assert!(serde_json::to_value(FeedCardInfo::default())
        .unwrap()
        .get("thread")
        .is_none());
    let served = serde_json::to_value(find(&cards, "kg", "q")).unwrap();
    assert_eq!(served["thread"]["bucket"], "settled");
    assert!(served["thread"].get("work").is_none());
}

#[test]
fn feed_list_puts_what_needs_the_owner_first_then_blocked_moving_and_settled() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now();
    let work = |state: &str, extra: serde_json::Value| {
        let mut work = json!({"state": state});
        work.as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        work
    };
    let card = |id: &str, work: serde_json::Value| {
        write(
            &fleet.join(format!("{id}.json")),
            json!({"title": id, "work": work}),
        );
    };
    write(&fleet.join("ask.json"), question("Ship?", Some("g-ask")));
    card(
        "approve",
        work(
            "blocked",
            json!({"blocked_on": "you: approve rollout", "priority": 3}),
        ),
    );
    card(
        "vendor",
        work(
            "blocked",
            json!({"blocked_on": "Apple review", "blocked_since": stamp(t - secs(7200)), "priority": 1}),
        ),
    );
    card(
        "stuck",
        work(
            "blocked",
            json!({"blocked_on": "worker: flaky CI", "blocked_since": stamp(t - secs(3600)), "priority": 1}),
        ),
    );
    card(
        "later",
        work(
            "blocked",
            json!({"blocked_on": "waiting for CI at 14:00", "blocked_since": stamp(t - secs(9000)), "until": stamp(t + secs(3600)), "priority": 1}),
        ),
    );
    card(
        "build",
        work(
            "moving",
            json!({"progress": "compiling", "progress_at": stamp(t - secs(60)), "priority": 2}),
        ),
    );
    card(
        "docs",
        work(
            "moving",
            json!({"progress": "writing", "progress_at": stamp(t - secs(10))}),
        ),
    );
    card(
        "shipped",
        work("done", json!({"ended_at": stamp(t - secs(100))})),
    );
    card("broken", json!({"state": "paused"}));
    // Done with no time in its work: its stated date, not when its file was written.
    write(
        &fleet.join("filed.json"),
        json!({"title": "filed", "date": stamp(t - secs(200)), "work": {"state": "done"}}),
    );
    write(
        &fleet.join("news.json"),
        json!({"title": "digest", "date": stamp(t - secs(50))}),
    );
    // Answered a while ago and no receipt yet: the asker owes one.
    write(
        &fleet.join("merge.json"),
        question("Merge?", Some("g-merge")),
    );
    answer(dir, "fleet", "merge", t - secs(1000));
    // Answered just now: the asker is on it.
    write(
        &fleet.join("deploy.json"),
        question("Deploy?", Some("g-deploy")),
    );
    answer(dir, "fleet", "deploy", t - secs(30));

    let cards = list(dir, t);
    assert_eq!(
        heads(&cards),
        [
            "approve", "ask", // needs you: by priority, unprioritised last
            "vendor", "stuck", "later",
            "merge", // blocked: oldest first, scheduled waits after
            "build", "docs", "deploy", // moving: by priority, then newest progress
            "broken", "news", "shipped", "filed", // settled: newest first
        ]
    );
    let bucket = |id: &str| summary(find(&cards, "fleet", id)).bucket;
    assert_eq!(bucket("approve"), FeedBucket::NeedsYou);
    assert_eq!(bucket("later"), FeedBucket::Blocked);
    assert_eq!(bucket("shipped"), FeedBucket::Settled);
    let broken = summary(find(&cards, "fleet", "broken"));
    assert!(broken.work.is_none());
    assert!(broken.work_error.as_deref().unwrap().contains("work.state"));
    let vendor = summary(find(&cards, "fleet", "vendor"));
    assert_eq!(
        vendor.since.as_deref(),
        Some(stamp(t - secs(7200)).as_str())
    );
    assert_eq!(
        vendor
            .priority
            .as_ref()
            .and_then(serde_json::Number::as_u64),
        Some(1)
    );
}

#[test]
fn the_owners_order_ranks_cards_until_the_publisher_takes_it() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now();
    let publish = |priorities: [(&str, f64); 3], order_at: Option<String>| {
        for (id, priority) in priorities {
            let mut work = json!({"state": "moving", "priority": priority});
            if let Some(order_at) = &order_at {
                work["order_at"] = json!(order_at);
            }
            write(
                &fleet.join(format!("{id}.json")),
                json!({"title": id, "work": work}),
            );
        }
    };
    publish([("a", 1.0), ("b", 2.0), ("c", 3.0)], None);
    assert_eq!(heads(&list(dir, t)), ["a", "b", "c"]);

    // The owner drags c to the top, then a.
    let at = order_cards(dir, "fleet", &["c".into(), "a".into(), "c".into()], t).unwrap();
    assert_eq!(at, stamp(t));
    let kept: serde_json::Value =
        serde_json::from_slice(&std::fs::read(fleet.join(STATE_DIR).join(ORDER_FILE)).unwrap())
            .unwrap();
    assert_eq!(kept["order"], json!(["c", "a"]));
    assert_eq!(kept["by"], "owner");
    let cards = list(dir, t);
    assert_eq!(heads(&cards), ["c", "a", "b"]);
    let priority = |cards: &[FeedCardInfo], id: &str| {
        summary(find(cards, "fleet", id))
            .priority
            .as_ref()
            .and_then(serde_json::Number::as_f64)
    };
    assert_eq!(priority(&cards, "c"), Some(1.0));
    assert_eq!(
        priority(&cards, "b"),
        Some(3.0),
        "after the ones the owner placed"
    );
    let served = serde_json::to_value(find(&cards, "fleet", "c")).unwrap();
    assert_eq!(
        served["thread"]["priority"],
        json!(1),
        "a rank is a whole number"
    );

    // The publisher takes the order into its own priorities: from then on they rule.
    publish([("c", 1.0), ("a", 2.0), ("b", 3.0)], Some(stamp(t)));
    assert_eq!(heads(&list(dir, t)), ["c", "a", "b"]);
    publish([("c", 2.0), ("a", 3.0), ("b", 1.0)], Some(stamp(t)));
    assert_eq!(heads(&list(dir, t)), ["b", "c", "a"]);

    assert_eq!(
        order_cards(dir, "fleet", &["../x".into()], t)
            .unwrap_err()
            .code,
        "invalid_params"
    );
    assert_eq!(
        order_cards(dir, "nowhere", &["a".into()], t)
            .unwrap_err()
            .code,
        "feed_card_not_found"
    );
}

#[test]
fn a_going_thread_keeps_its_old_rounds_and_a_finished_one_ages_out() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let agents = plain(dir, "agents");
    let old = now() - secs(40 * DAY);
    let id = ask(dir, "agents", question("Migrate?", None), None, old).unwrap();
    let first = answer(dir, "agents", &id, old + secs(60));
    let listed_at = |id: &str, at: OffsetDateTime| {
        list(dir, at)
            .iter()
            .any(|card| card.id == id || card.id.starts_with(&format!("{id}/")))
    };
    let listed = |id: &str| listed_at(id, now());
    assert!(
        !listed(&id),
        "thirty days on, a finished thread ages out as before"
    );

    // A step today brings the whole thread back, its answer included.
    trace_step(
        dir,
        &step(&format!("agents/{id}"), "note", "rolled back"),
        now(),
    )
    .unwrap();
    let cards = list(dir, now());
    assert!(find(&cards, "agents", &id).reply.is_some());
    assert_eq!(
        summary(find(&cards, "agents", &id)).events,
        3,
        "its question and answer, recorded when answered, and the step"
    );
    // Thirty days after that step it goes again, and the tick drops the timeline once
    // nothing else is kept of the thread.
    let later = now() + secs(31 * DAY);
    assert!(!listed_at(&id, later));
    super::super::prune_traces(dir, later);
    assert!(
        trace::folder(&agents, &id).exists(),
        "its card is still there"
    );
    std::fs::remove_file(agents.join(format!("{id}.json"))).unwrap();
    std::fs::remove_file(agents.join(format!("{id}{REPLY_SUFFIX}"))).unwrap();
    for file in [
        format!("{first}@{id}.json"),
        format!("{first}@{id}{REPLY_SUFFIX}"),
    ] {
        std::fs::remove_file(agents.join(STATE_DIR).join(file)).unwrap();
    }
    super::super::prune_traces(dir, later);
    assert!(!trace::folder(&agents, &id).exists());

    // A live card whose work goes on keeps its old answers; once the work ended a month
    // ago, they go.
    let fleet = managed(dir, "fleet");
    write(&fleet.join("ws.json"), question("Start?", Some("g1")));
    let token = answer(dir, "fleet", "ws", old);
    record_receipt(
        dir,
        "fleet/ws",
        &token,
        FeedReceiptStatus::Done,
        "started",
        "w1",
        old + secs(60),
    )
    .unwrap();
    let going = |work: serde_json::Value| {
        write(
            &fleet.join("ws.json"),
            json!({"title": "Migration", "receipt_generation": "g2", "work": work}),
        );
    };
    going(json!({"state": "moving", "progress": "half way"}));
    receipts::tick(dir, now());
    let cards = list(dir, now());
    let kept = find(&cards, "fleet", &format!("ws/{token}"));
    assert_eq!(kept.state, FeedState::Done);
    assert_eq!(summary(kept).bucket, FeedBucket::Moving);
    going(json!({"state": "done", "ended_at": stamp(now() - secs(31 * DAY))}));
    receipts::tick(dir, now());
    assert!(!list(dir, now())
        .iter()
        .any(|card| card.id.starts_with("ws/")));
    assert!(
        receipts::records(&fleet, "fleet", "ws")
            .unwrap()
            .answered
            .is_empty(),
        "the tick dropped it"
    );
}

#[test]
fn the_cap_only_drops_what_is_settled() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    for n in 0..MAX_CARDS + 5 {
        write(
            &kg.join(format!("n{n}.json")),
            json!({"title": format!("news {n}")}),
        );
    }
    let fleet = managed(dir, "fleet");
    let ws = fleet.join("ws.json");
    write(
        &ws,
        json!({"title": "old but moving", "work": {"state": "moving"}}),
    );
    age(&ws, secs(DAY));
    let cards = list(dir, now());
    assert_eq!(cards.len(), MAX_CARDS + 1);
    assert_eq!(cards[0].id, "ws");
}

#[test]
fn a_new_round_is_recorded_as_asked_and_reads_as_unread() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let seen = dir.join("pushed");
    let t = now();
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    assert!(new_cards(dir, &seen, t).is_empty());
    answer(dir, "fleet", "q", t);
    mark(
        dir,
        &FeedMarkParams {
            cards: vec![FeedCardRef {
                source: "fleet".into(),
                id: "q".into(),
                generation: None,
            }],
            read: true,
        },
    )
    .unwrap();

    // The publisher asks again under the same id.
    write(&fleet.join("q.json"), question("Ship the fix?", Some("g2")));
    let pushed = new_cards(dir, &seen, t + secs(5));
    assert_eq!(pushed.len(), 1);
    // The bare mark an older herdr reads stays; this herdr's own marks are for g1 alone.
    assert!(!read_marks(&fleet)
        .iter()
        .any(|mark| !mark.bare && mark.id == "q" && mark.generation.as_deref() != Some("g1")));
    assert!(!find(&list(dir, t + secs(5)), "fleet", "q").read);
    assert!(new_cards(dir, &seen, t + secs(10)).is_empty());
    let steps: Vec<FeedTraceEvent> = trace::read(&fleet, "q")
        .events()
        .into_iter()
        .filter(|step| step.kind == "asked" && step.generation.as_deref() == Some("g2"))
        .collect();
    assert_eq!(steps.len(), 1);
    assert_eq!(steps[0].kind, "asked");
    assert_eq!(steps[0].generation.as_deref(), Some("g2"));
    assert_eq!(steps[0].by, "fleet");
    assert_eq!(steps[0].text, "Ship the fix?");
    let thread = thread_of(dir, "fleet", "q", t + secs(5)).unwrap();
    assert_eq!(thread.rounds.len(), 2);
    let asked: Vec<(bool, Option<u32>)> = thread
        .events
        .iter()
        .filter(|event| event.kind == "asked")
        .map(|event| (event.derived, event.round))
        .collect();
    // The first round was recorded when it was answered, before any push saw it.
    assert_eq!(asked, [(false, Some(1)), (false, Some(2))]);
}

/// `at` in RFC 3339 to the nanosecond.
fn exact(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap()
}

#[test]
fn a_legacy_answer_is_written_as_before_and_recorded_on_its_timeline() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Add?", Some("g1")));
    let at = now() - secs(60) + Duration::from_millis(250);
    let first = answer(dir, "kg", "q", at);
    let reply_path = kg.join(format!("q{REPLY_SUFFIX}"));
    let reply: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&reply_path).unwrap()).unwrap();
    let mut keys: Vec<&str> = reply
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    keys.sort_unstable();
    assert_eq!(
        keys,
        ["action", "answer", "at", "text"],
        "the reply master writes"
    );
    assert_eq!(reply["at"], stamp(at).as_str());
    // The timeline has it to the nanosecond, once.
    let recorded = trace::read(&kg, "q").events();
    assert_eq!(recorded.len(), 2, "the question, then its answer");
    assert_eq!(recorded[0].kind, "asked");
    assert_eq!(recorded[1].kind, "answered");
    assert_eq!(recorded[1].at, exact(at));
    assert_eq!(recorded[1].answer.as_deref(), Some(first.as_str()));
    assert_eq!(recorded[1].generation.as_deref(), Some("g1"));
    assert_eq!(recorded[1].text, "Yes: go ahead");

    // A publisher asking again beside the old reply: by herdr's copy of the card it
    // answered, the reply is the first question's, so it answers no other; it holds the
    // place an answer to the new one takes, and nothing of it is removed.
    write(
        &kg.join("q.json"),
        question("Add the other one?", Some("g2")),
    );
    let listed = list(dir, now());
    let card = find(&listed, "kg", "q");
    assert!(card.reply.is_none());
    assert_eq!(card.error.as_deref(), Some(receipts::REPLY_OCCUPIED));
    let replied = std::fs::read(&reply_path).unwrap();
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
    )
    .unwrap_err();
    assert_eq!(refused.code, "feed_reply_occupied");
    assert_eq!(std::fs::read(&reply_path).unwrap(), replied);
    // Its history is the first question's.
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(thread.rounds[0].generation.as_deref(), Some("g1"));
    assert_eq!(thread.rounds[0].answer.as_deref(), Some(first.as_str()));
    // Once the publisher takes the reply, the new question is answered; both rounds stay.
    std::fs::remove_file(&reply_path).unwrap();
    let second = answer(dir, "kg", "q", now());
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    let answers: Vec<Option<&str>> = thread
        .rounds
        .iter()
        .map(|round| round.answer.as_deref())
        .collect();
    assert_eq!(answers, [Some(first.as_str()), Some(second.as_str())]);
}

#[test]
fn the_timeline_is_the_order_of_record_and_older_history_goes_by_time() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let t = now();
    let generations = |thread: &FeedThread| -> Vec<Option<String>> {
        thread
            .rounds
            .iter()
            .map(|round| round.generation.clone())
            .collect()
    };
    // Managed answers and their receipts in one second: in the order herdr took them.
    let fleet = managed(dir, "fleet");
    let mut tokens = Vec::new();
    for generation in ["g1", "g2", "g3"] {
        write(&fleet.join("q.json"), question("Ship?", Some(generation)));
        let token = answer(dir, "fleet", "q", t);
        record_receipt(
            dir,
            "fleet/q",
            &token,
            FeedReceiptStatus::Done,
            "ok",
            "w1",
            t,
        )
        .unwrap();
        tokens.push(token);
    }
    let thread = thread_of(dir, "fleet", "q", t).unwrap();
    assert_eq!(
        generations(&thread),
        [Some("g1".into()), Some("g2".into()), Some("g3".into())]
    );
    assert_eq!(
        kinds(&thread),
        [
            "asked", "answered", "receipt", "asked", "answered", "receipt", "asked", "answered",
            "receipt"
        ]
    );
    let rounds: Vec<Option<u32>> = thread.events.iter().map(|event| event.round).collect();
    assert_eq!(
        rounds,
        [1, 1, 1, 2, 2, 2, 3, 3, 3].map(Some),
        "each step on its own round"
    );
    assert!(thread
        .events
        .iter()
        .filter(|event| event.kind != "asked")
        .all(|event| !event.derived));

    // Legacy answers in one second: as recorded, whatever their tokens say.
    let kg = plain(dir, "kg");
    for generation in ["g1", "g2", "g3", "g4"] {
        write(&kg.join("q.json"), question("Add?", Some(generation)));
        answer(dir, "kg", "q", t);
        if generation != "g4" {
            std::fs::remove_file(kg.join(format!("q{REPLY_SUFFIX}"))).unwrap();
        }
    }
    let thread = thread_of(dir, "kg", "q", t + secs(1)).unwrap();
    assert_eq!(
        generations(&thread),
        [
            Some("g1".into()),
            Some("g2".into()),
            Some("g3".into()),
            Some("g4".into())
        ]
    );

    // A step sent late with an earlier time goes where it was recorded; history from
    // before herdr recorded steps goes before, by time.
    let old = t - secs(DAY);
    let state = kg.join(STATE_DIR);
    let kept = format!("{}-00000000000000a1", old.unix_timestamp());
    write(
        &state.join(format!("{kept}@p.json")),
        question("Old?", Some("p1")),
    );
    write(
        &state.join(format!("{kept}@p{REPLY_SUFFIX}")),
        json!({"action": "yes", "at": stamp(old), "answer": kept}),
    );
    write(&kg.join("p.json"), question("New?", Some("p2")));
    age(&kg.join("p.json"), secs(60));
    let fresh = answer(dir, "kg", "p", t);
    let mut late = step("kg/p", "note", "CI was red an hour ago");
    late.at = Some(exact(t - secs(3600)));
    trace_step(dir, &late, t).unwrap();
    let thread = thread_of(dir, "kg", "p", t).unwrap();
    assert_eq!(
        kinds(&thread),
        ["asked", "answered", "asked", "answered", "note"]
    );
    let derived: Vec<bool> = thread.events.iter().map(|event| event.derived).collect();
    assert_eq!(derived, [true, true, false, false, false]);
    assert_eq!(thread.events[3].answer.as_deref(), Some(fresh.as_str()));
    assert_eq!(thread.events[4].round, Some(2), "bound to the newest round");
}

#[test]
fn a_read_mark_is_for_the_round_read() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let read = |id: &str| find(&list(dir, now()), "fleet", id).read;
    let set = |id: &str, generation: Option<&str>, read: bool| {
        mark(
            dir,
            &FeedMarkParams {
                cards: vec![FeedCardRef {
                    source: "fleet".into(),
                    id: id.into(),
                    generation: generation.map(str::to_owned),
                }],
                read,
            },
        )
        .unwrap();
    };
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    set("q", None, true);
    assert!(read("q"));
    let state = fleet.join(STATE_DIR);
    let marks = |file: &str| {
        std::fs::read_to_string(state.join(file))
            .unwrap_or_default()
            .trim()
            .to_owned()
    };
    // The round's own mark, and the bare one an older herdr reads.
    assert_eq!(marks(ROUNDS_READ_FILE), r#"{"generation":"g1","id":"q"}"#);
    assert_eq!(
        marks(READ_FILE),
        r#""q""#,
        "an older herdr reads it as read too"
    );
    // An older herdr marking another card rewrites `read` with bare ids alone: the round's
    // own mark is kept apart, so it stays.
    std::fs::write(state.join(READ_FILE), "\"q\"\n\"other\"\n").unwrap();
    assert!(read("q"));
    std::fs::write(state.join(READ_FILE), "\"other\"\n").unwrap();
    assert!(read("q"));
    // A bare mark is no round's: a new round is unread at once, with no push scan between.
    std::fs::write(state.join(READ_FILE), "\"q\"\n").unwrap();
    write(&fleet.join("q.json"), question("Ship the fix?", Some("g2")));
    assert!(!read("q"));
    // A mark for the round the owner read, arriving after a newer one was asked, leaves the
    // newer one unread and the bare mark (the live round's) alone.
    set("q", Some("g1"), true);
    assert!(!read("q"));
    assert_eq!(marks(READ_FILE), r#""q""#);
    set("q", Some("g2"), true);
    assert!(read("q"));
    // Taken back, the live round's bare mark goes too.
    set("q", Some("g2"), false);
    assert!(!read("q"));
    assert_eq!(marks(READ_FILE), "");

    // A question with no generation under an id this herdr marked is read by its own mark
    // alone, whatever bare mark is there; and a generation's is not read by that one.
    set("q", Some("g2"), true);
    write(&fleet.join("q.json"), question("Plain?", None));
    assert_eq!(marks(READ_FILE), r#""q""#);
    assert!(!read("q"));
    set("q", None, true);
    assert!(read("q"));
    assert!(marks(ROUNDS_READ_FILE).contains(r#"{"generation":null,"id":"q"}"#));
    write(&fleet.join("q.json"), question("Ship it now?", Some("g3")));
    assert!(!read("q"));
    // An older herdr's mark stands for a question with no generation of an id this herdr
    // never marked, and for no generation's.
    write(&fleet.join("p.json"), question("Plain?", None));
    std::fs::write(state.join(READ_FILE), "\"q\"\n\"p\"\n").unwrap();
    assert!(read("p"));
    write(&fleet.join("p.json"), question("Ship p?", Some("g1")));
    assert!(!read("p"));

    // Past the cap the oldest marks go, and a bare mark with the last of this herdr's marks
    // of its id, so it never stands alone for what was read.
    let filler: String = (0..READ_MARKS_MAX)
        .map(|n| format!("{{\"generation\":null,\"id\":\"f{n}\"}}\n"))
        .collect();
    std::fs::write(
        state.join(ROUNDS_READ_FILE),
        format!("{{\"generation\":\"g3\",\"id\":\"q\"}}\n{filler}"),
    )
    .unwrap();
    std::fs::write(state.join(READ_FILE), "\"q\"\n").unwrap();
    set("new", None, true);
    assert_eq!(marks(READ_FILE), r#""new""#);
    assert!(!marks(ROUNDS_READ_FILE).contains(r#""id":"q""#));
    write(&fleet.join("q.json"), question("Plain again?", None));
    assert!(!read("q"));
}

#[test]
fn every_reader_takes_a_kept_answer_the_same_way() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let state = kg.join(STATE_DIR);
    std::fs::create_dir_all(&state).unwrap();
    let t = now() - secs(60);
    let kept = |answer: &str, id: &str, card: &str| {
        std::fs::write(state.join(format!("{answer}@{id}.json")), card).unwrap();
        write(
            &state.join(format!("{answer}@{id}{REPLY_SUFFIX}")),
            json!({"action": "yes", "at": stamp(t), "answer": answer}),
        );
    };
    let good = format!("{}-00000000000000a1", t.unix_timestamp());
    kept(&good, "ok", &question("Fine?", None).to_string());
    // Cut short: the reply is whole, the card is not.
    let cut = format!("{}-00000000000000a2", t.unix_timestamp());
    kept(&cut, "cut", r#"{"title": "Cut"#);
    // A second past what herdr counts in.
    let huge = "99999999999999999999-00000000000000a3";
    kept(huge, "huge", &question("Huge?", None).to_string());
    let listed: Vec<String> = list(dir, now()).into_iter().map(|card| card.id).collect();
    assert_eq!(listed, [format!("ok/{good}")]);
    assert_eq!(kept_answers(&kg, "ok").unwrap().0.len(), 1);
    assert!(kept_answers(&kg, "cut").unwrap().0.is_empty());
    assert!(kept_answers(&kg, "huge").unwrap().0.is_empty());
    assert_eq!(
        trace_step(dir, &step("kg/cut", "note", "x"), now())
            .unwrap_err()
            .code,
        "feed_card_not_found"
    );
}

#[test]
fn a_step_binds_to_the_reply_beside_its_card_and_closed_stays_closed() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    // Answered, with nothing kept of it, and the question taken off the card since.
    write(
        &kg.join("q.json"),
        json!({"title": "Shipped", "receipt_generation": "g2"}),
    );
    let token = format!("{}-00000000000000b1", now().unix_timestamp());
    write(
        &kg.join(format!("q{REPLY_SUFFIX}")),
        json!({"action": "yes", "at": stamp(now()), "answer": token}),
    );
    let (bound, _) = trace_step(dir, &step("kg/q", "note", "deployed"), now()).unwrap();
    assert_eq!(bound.answer, Some(token));
    assert_eq!(bound.generation.as_deref(), Some("g2"));
    // An open question with no generation and no reply: nothing names its round.
    write(&kg.join("open.json"), question("Open?", None));
    let (unbound, _) = trace_step(dir, &step("kg/open", "note", "x"), now()).unwrap();
    assert!(unbound.answer.is_none() && unbound.generation.is_none());

    // Closed, then its publisher edits the card: still closed.
    write(&kg.join("w.json"), question("Approve?", None));
    let mut close = step("kg/w", "closed", "settled by the publisher");
    close.at = Some(exact(now()));
    trace_step(dir, &close, now()).unwrap();
    let mut edited = question("Approve? (edited)", None);
    edited["body"] = json!("more words");
    write(&kg.join("w.json"), edited);
    assert!(summary(find(&list(dir, now()), "kg", "w")).closed);
}

#[test]
fn a_publisher_card_updated_after_its_answer_dates_the_thread() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now();
    let mut asking = question("Ship?", Some("g1"));
    asking["date"] = json!(stamp(t - secs(10 * DAY)));
    write(&fleet.join("ws.json"), asking);
    let token = answer(dir, "fleet", "ws", t - secs(10 * DAY));
    record_receipt(
        dir,
        "fleet/ws",
        &token,
        FeedReceiptStatus::Done,
        "ok",
        "w1",
        t - secs(10 * DAY),
    )
    .unwrap();
    write(
        &fleet.join("older.json"),
        json!({"title": "older", "date": stamp(t - secs(DAY))}),
    );
    // The publisher finishes the work today under the same generation, saying only its date.
    write(
        &fleet.join("ws.json"),
        json!({"title": "Shipped", "receipt_generation": "g1", "date": stamp(t), "work": {"state": "done"}}),
    );
    let cards = list(dir, t);
    let order: Vec<&str> = heads(&cards)
        .into_iter()
        .map(|id| if id == "ws" { "ws" } else { "older" })
        .collect();
    assert_eq!(order, ["ws", "older"]);
    assert_eq!(
        summary(find(&cards, "fleet", &format!("ws/{token}")))
            .updated_at
            .as_deref(),
        Some(stamp(t).as_str())
    );
}

#[test]
fn a_thread_of_steps_alone_reads_without_a_card() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("note.json"), json!({"title": "Shipped"}));
    trace_step(dir, &step("kg/note", "deployed", "live"), now()).unwrap();
    std::fs::remove_file(kg.join("note.json")).unwrap();
    let thread = thread_of(dir, "kg", "note", now()).unwrap();
    assert!(thread.head.is_none());
    assert!(thread.rounds.is_empty());
    assert_eq!(kinds(&thread), ["deployed"]);
}

#[test]
fn an_earlier_round_still_owing_a_receipt_holds_the_thread() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now();
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    answer(dir, "fleet", "q", t - secs(3000));
    write(&fleet.join("q.json"), question("Ship the fix?", Some("g2")));
    let second = answer(dir, "fleet", "q", t - secs(100));
    record_receipt(
        dir,
        "fleet/q",
        &second,
        FeedReceiptStatus::Done,
        "shipped",
        "w1",
        t - secs(50),
    )
    .unwrap();
    let cards = list(dir, t);
    assert!(cards
        .iter()
        .filter(|card| card.source == "fleet")
        .all(|card| summary(card).bucket == FeedBucket::Blocked));
}

#[test]
fn an_order_ranks_only_its_own_sources_cards() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let t = now();
    for name in ["fleet", "growth"] {
        let source = plain(dir, name);
        for (id, priority) in [("ws-1", 2), ("ws-2", 1)] {
            write(
                &source.join(format!("{id}.json")),
                json!({"title": id, "work": {"state": "moving", "priority": priority}}),
            );
        }
    }
    order_cards(dir, "fleet", &["ws-1".into()], t).unwrap();
    let cards = list(dir, t);
    let priority = |source: &str, id: &str| {
        summary(find(&cards, source, id))
            .priority
            .as_ref()
            .and_then(serde_json::Number::as_i64)
    };
    assert_eq!(
        (priority("fleet", "ws-1"), priority("fleet", "ws-2")),
        (Some(1), Some(2))
    );
    assert_eq!(
        (priority("growth", "ws-1"), priority("growth", "ws-2")),
        (Some(2), Some(1))
    );
    // A second drag in the same second is newer than the first, which the publisher took.
    let first = order_cards(dir, "fleet", &["ws-2".into()], t).unwrap();
    let second = order_cards(dir, "fleet", &["ws-1".into()], t).unwrap();
    assert!(
        OffsetDateTime::parse(&second, &Rfc3339).unwrap()
            > OffsetDateTime::parse(&first, &Rfc3339).unwrap()
    );
    for (id, priority) in [("ws-1", 2), ("ws-2", 1)] {
        write(
            &dir.join("fleet").join(format!("{id}.json")),
            json!({"title": id, "work": {"state": "moving", "priority": priority, "order_at": first}}),
        );
    }
    assert_eq!(heads(&list(dir, t))[..2], ["ws-1", "ws-2"]);
}

#[test]
fn cards_the_owner_did_not_place_go_after_those_they_did() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = plain(dir, "fleet");
    let t = now();
    for (id, priority) in [("a", 5.0), ("b", -1.0), ("c", 0.0)] {
        write(
            &fleet.join(format!("{id}.json")),
            json!({"title": id, "work": {"state": "moving", "priority": priority}}),
        );
    }
    order_cards(dir, "fleet", &["a".into()], t).unwrap();
    let cards = list(dir, t);
    assert_eq!(heads(&cards), ["a", "b", "c"]);
    let priority = |id: &str| {
        summary(find(&cards, "fleet", id))
            .priority
            .as_ref()
            .and_then(serde_json::Number::as_u64)
    };
    assert_eq!(
        (priority("a"), priority("b"), priority("c")),
        (Some(1), Some(2), Some(3))
    );
}

#[test]
fn what_this_herdr_cannot_read_and_what_ended_long_ago_are_judged_apart() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    // An answer a newer herdr stored: its timeline stays with it.
    write(&fleet.join("q.json"), json!({"title": "Ship?"}));
    trace_step(dir, &step("fleet/q", "note", "x"), now()).unwrap();
    std::fs::remove_file(fleet.join("q.json")).unwrap();
    let store = fleet.join(STATE_DIR).join("receipts");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(
        store.join(format!(
            "{}-00000000000000aa@q.json",
            now().unix_timestamp()
        )),
        b"{\"v\":9}",
    )
    .unwrap();
    age_all(&trace::folder(&fleet, "q"), secs(40 * DAY));
    super::super::prune_traces(dir, now());
    assert!(trace::folder(&fleet, "q").exists());

    // An expired question and work done with no time keep nothing past thirty days.
    let kg = plain(dir, "kg");
    let mut expired = question("Before noon?", Some("g1"));
    expired["expires"] = json!(stamp(now() - secs(DAY)));
    let card = kg.join("old.json");
    write(&card, expired);
    let oldest = (now() - secs(30 * DAY)).unix_timestamp();
    assert!(!keeps(&kg, "old", oldest, now()));
    write(&card, json!({"title": "done", "work": {"state": "done"}}));
    assert!(keeps(&kg, "old", oldest, now()), "written just now");
    age(&card, secs(31 * DAY));
    assert!(!keeps(&kg, "old", oldest, now()));

    // Another card's kept answer is never this card's.
    let state = kg.join(STATE_DIR);
    std::fs::create_dir_all(&state).unwrap();
    let token = format!("{}-00000000000000bb", now().unix_timestamp());
    write(
        &state.join(format!("{token}@a@b.json")),
        question("x", None),
    );
    write(
        &state.join(format!("{token}@a@b{REPLY_SUFFIX}")),
        json!({"action": "yes"}),
    );
    assert!(kept_answers(&kg, "b").unwrap().0.is_empty());
    // One staged and never published is no answer.
    write(&state.join(format!("{token}@c.json")), question("x", None));
    assert!(kept_answers(&kg, "c").unwrap().0.is_empty());
}

#[cfg(unix)]
#[test]
fn what_follows_from_a_question_or_answer_is_recorded_after_it() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    // The handler sees the answer on the timeline before it runs, the question before it.
    let handler = kg.join("on-reply");
    let seen = dir.join("seen-by-handler");
    std::fs::write(
        &handler,
        format!(
            "#!/bin/sh\ncat '{}'/*.jsonl > '{}'\n",
            trace::folder(&kg, "q").display(),
            seen.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&handler, std::fs::Permissions::from_mode(0o755)).unwrap();
    write(&kg.join("q.json"), question("Add?", Some("g1")));
    act(
        dir,
        &FeedActParams {
            source: "kg".into(),
            id: "q".into(),
            generation: Some("g1".into()),
            action: Some("yes".into()),
            text: None,
        },
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
    let seen = std::fs::read_to_string(&seen).unwrap();
    let kinds_seen: Vec<String> = seen
        .lines()
        .map(|line| {
            serde_json::from_str::<serde_json::Value>(line).unwrap()["kind"]
                .as_str()
                .unwrap()
                .to_owned()
        })
        .collect();
    assert_eq!(kinds_seen, ["asked", "answered"]);

    // A handler that refuses the answer takes it back: the timeline reads as unanswered.
    std::fs::write(&handler, "#!/bin/sh\nexit 3\n").unwrap();
    std::fs::remove_file(kg.join(format!("q{REPLY_SUFFIX}"))).unwrap();
    write(&kg.join("q.json"), question("Add again?", Some("g2")));
    let refused = act(
        dir,
        &FeedActParams {
            source: "kg".into(),
            id: "q".into(),
            generation: Some("g2".into()),
            action: Some("yes".into()),
            text: None,
        },
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap_err();
    assert_eq!(refused.code, "feed_handler_failed");
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "answered", "asked"]);
    // Taken back also when the card is gone and only the timeline is left.
    std::fs::remove_file(kg.join("q.json")).unwrap();
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(
        thread
            .events
            .iter()
            .filter(|event| event.kind == "answered" || event.kind == "withdrawn")
            .count(),
        1
    );
}

#[test]
fn a_publishers_step_comes_after_the_question_it_follows() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    // A publisher's step before the push scan saw the question: the question goes first.
    let fleet = managed(dir, "fleet");
    write(&fleet.join("ws.json"), question("Ship?", Some("w1")));
    trace_step(dir, &step("fleet/ws", "progress", "building"), now()).unwrap();
    new_cards(dir, &dir.join("pushed"), now());
    let thread = thread_of(dir, "fleet", "ws", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "progress"]);
    assert!(thread.events.iter().all(|event| !event.derived));
}

#[test]
fn older_history_keeps_its_question_before_its_answer() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    // Answered before herdr recorded steps: nothing of it is on the timeline.
    let old = now() - secs(3 * DAY);
    let state = kg.join(STATE_DIR);
    std::fs::create_dir_all(&state).unwrap();
    let kept = format!("{}-00000000000000c1", old.unix_timestamp());
    let mut card = question("Old?", Some("p1"));
    card["date"] = json!(stamp(old - secs(60)));
    write(&state.join(format!("{kept}@p.json")), card);
    write(
        &state.join(format!("{kept}@p{REPLY_SUFFIX}")),
        json!({"action": "yes", "at": stamp(old), "answer": kept}),
    );
    trace_step(dir, &step("kg/p", "progress", "rolled out"), now()).unwrap();
    let thread = thread_of(dir, "kg", "p", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "answered", "progress"]);
}

#[test]
fn a_step_with_no_round_named_goes_to_the_round_answered_last() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let t = now();
    let mut tokens = Vec::new();
    for generation in ["g1", "g2", "g3"] {
        write(&kg.join("q.json"), question("Add?", Some(generation)));
        tokens.push(answer(dir, "kg", "q", t));
        std::fs::remove_file(kg.join(format!("q{REPLY_SUFFIX}"))).unwrap();
    }
    std::fs::remove_file(kg.join("q.json")).unwrap();
    let (bound, _) = trace_step(dir, &step("kg/q", "note", "x"), t).unwrap();
    assert_eq!(bound.answer.as_deref(), Some(tokens[2].as_str()));
    assert_eq!(bound.generation.as_deref(), Some("g3"));
}

#[test]
fn a_late_mark_changes_only_its_own_round() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let read = || find(&list(dir, now()), "fleet", "q").read;
    let mark_as = |generation: Option<&str>, read: bool| {
        mark(
            dir,
            &FeedMarkParams {
                cards: vec![FeedCardRef {
                    source: "fleet".into(),
                    id: "q".into(),
                    generation: generation.map(str::to_owned),
                }],
                read,
            },
        )
        .unwrap();
    };
    write(&fleet.join("q.json"), question("Ship?", Some("g2")));
    mark_as(Some("g2"), true);
    // A device that saw only g1 marks it, late, unread and read again: g2 stays read.
    mark_as(Some("g1"), false);
    assert!(read());
    mark_as(Some("g1"), true);
    assert!(read());
    mark_as(Some("g2"), false);
    assert!(!read());

    // A card with no generation the owner read before the push scan saw it stays read.
    let kg = plain(dir, "kg");
    write(&kg.join("n.json"), question("Plain?", None));
    let seen = dir.join("pushed");
    new_cards(dir, &seen, now());
    write(&kg.join("m.json"), question("Another?", None));
    mark(
        dir,
        &FeedMarkParams {
            cards: vec![FeedCardRef {
                source: "kg".into(),
                id: "m".into(),
                generation: None,
            }],
            read: true,
        },
    )
    .unwrap();
    assert_eq!(new_cards(dir, &seen, now()).len(), 1);
    assert!(find(&list(dir, now()), "kg", "m").read);
}

#[test]
fn an_answer_owing_its_receipt_keeps_its_whole_thread() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now();
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let first = answer(dir, "fleet", "q", t - secs(45 * DAY));
    record_receipt(
        dir,
        "fleet/q",
        &first,
        FeedReceiptStatus::Done,
        "ok",
        "w1",
        t - secs(45 * DAY),
    )
    .unwrap();
    write(&fleet.join("q.json"), question("Ship again?", Some("g2")));
    let second = answer(dir, "fleet", "q", t - secs(35 * DAY));
    std::fs::remove_file(fleet.join("q.json")).unwrap();
    age_all(&trace::folder(&fleet, "q"), secs(35 * DAY));
    receipts::tick(dir, t);
    let listed: Vec<String> = list(dir, t)
        .into_iter()
        .filter(|card| card.source == "fleet")
        .map(|card| card.id)
        .collect();
    assert!(listed.contains(&format!("q/{first}")), "{listed:?}");
    assert!(listed.contains(&format!("q/{second}")), "{listed:?}");
}

#[test]
fn every_receipt_taken_is_a_step_and_herdrs_keys_are_its_own() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", now());
    for text in ["tests red", "tests red", "deploy blocked", "tests red"] {
        record_receipt(
            dir,
            "fleet/q",
            &token,
            FeedReceiptStatus::Failed,
            text,
            "w1",
            now(),
        )
        .unwrap();
    }
    let receipts: Vec<String> = trace::read(&fleet, "q")
        .events()
        .into_iter()
        .filter(|event| event.kind == "receipt")
        .map(|event| format!("{}: {}", event.meta["status"], event.text))
        .collect();
    assert_eq!(
        receipts,
        [
            "failed: tests red",
            "failed: deploy blocked",
            "failed: tests red"
        ],
        "every change taken, the same one sent again once"
    );
    let mut own = step("fleet/q", "note", "x");
    own.key = Some("herdr:asked:g1".into());
    assert_eq!(
        trace_step(dir, &own, now()).unwrap_err().code,
        "invalid_params"
    );
}

#[test]
fn history_from_before_the_timeline_goes_first_whatever_a_step_says_its_time_was() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let old = now() - secs(3 * DAY);
    let state = kg.join(STATE_DIR);
    std::fs::create_dir_all(&state).unwrap();
    let kept = format!("{}-00000000000000d1", old.unix_timestamp());
    write(
        &state.join(format!("{kept}@p.json")),
        question("Old?", Some("p1")),
    );
    write(
        &state.join(format!("{kept}@p{REPLY_SUFFIX}")),
        json!({"action": "yes", "at": stamp(old), "answer": kept}),
    );
    // Closed, saying it was closed before the answer: it still comes after it.
    let mut close = step("kg/p", "closed", "settled");
    close.at = Some(exact(old - secs(DAY)));
    trace_step(dir, &close, now()).unwrap();
    let thread = thread_of(dir, "kg", "p", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "answered", "closed"]);
    assert!(summary(find(&list(dir, now()), "kg", &format!("p/{kept}"))).closed);
}

#[test]
fn herdrs_own_steps_go_on_a_timeline_full_for_publishers() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    for n in 0..trace::MAX_LINES {
        let mut filler = step("fleet/q", "note", "x");
        filler.key = Some(format!("n{n}"));
        if trace_step(dir, &filler, now()).is_err() {
            break;
        }
    }
    assert_eq!(
        trace_step(dir, &step("fleet/q", "note", "one more"), now())
            .unwrap_err()
            .code,
        "feed_trace_full"
    );
    let token = answer(dir, "fleet", "q", now());
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Done,
        "ok",
        "w1",
        now(),
    )
    .unwrap();
    let recorded = trace::read(&fleet, "q").events();
    let last: Vec<&str> = recorded
        .iter()
        .rev()
        .take(2)
        .map(|event| event.kind.as_str())
        .collect();
    assert_eq!(last, ["receipt", "answered"]);
}

#[test]
fn a_step_a_writer_left_pending_stands_by_its_file() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), json!({"title": "Notes"}));
    let made = kg.join("made.json");
    let other = kg.join("other.json");
    let pending = |path: &Path, bytes: &[u8], inflight: bool| trace::Pending {
        observe: vec![trace::Observed::file(&kg, path, bytes)],
        inflight,
    };
    let note = |text: &str| {
        trace::checked("note", text, "w1", None, &Default::default(), None, now()).unwrap()
    };
    let texts = || -> Vec<String> {
        trace::read(&kg, "q")
            .events()
            .into_iter()
            .map(|event| event.text)
            .collect()
    };
    let look = || trace::locked(&kg, "q", |_| Ok(())).unwrap();
    // A writer died before its file was there: its step is never read, and stays aborted.
    trace::locked(&kg, "q", |log| {
        log.prepare(
            note("lost"),
            trace::Target::Thread,
            pending(&made, b"x", false),
            now(),
        )
        .unwrap();
        Ok(())
    })
    .unwrap();
    assert!(texts().is_empty(), "a pending step is not read");
    look();
    std::fs::write(&made, b"x").unwrap();
    look();
    assert!(texts().is_empty(), "aborted stays aborted");
    // A writer died after its file was there: its step stands.
    trace::locked(&kg, "q", |log| {
        log.prepare(
            note("made"),
            trace::Target::Thread,
            pending(&made, b"x", false),
            now(),
        )
        .unwrap();
        Ok(())
    })
    .unwrap();
    look();
    assert_eq!(texts(), ["made"]);
    // A writer still finishing its step holds it: it waits, whatever is there meanwhile.
    std::fs::write(&other, b"y").unwrap();
    let held = trace::locked(&kg, "q", |log| {
        let held = log.hold(log.next_seq())?;
        log.prepare(
            note("held"),
            trace::Target::Thread,
            pending(&other, b"y", true),
            now(),
        )
        .unwrap();
        Ok(held)
    })
    .unwrap();
    look();
    assert_eq!(texts(), ["made"]);
    drop(held);
    look();
    assert_eq!(texts(), ["made", "held"]);
}

#[test]
fn a_mark_with_no_round_to_name_changes_no_other_round() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let mark_as = |generation: Option<&str>, read: bool| {
        mark(
            dir,
            &FeedMarkParams {
                cards: vec![FeedCardRef {
                    source: "fleet".into(),
                    id: "q".into(),
                    generation: generation.map(str::to_owned),
                }],
                read,
            },
        )
        .unwrap();
    };
    write(&fleet.join("q.json"), question("Ship?", Some("g2")));
    mark_as(Some("g2"), true);
    // The card is being replaced: a late unread naming no round finds none live.
    std::fs::remove_file(fleet.join("q.json")).unwrap();
    mark_as(None, false);
    write(&fleet.join("q.json"), question("Ship?", Some("g2")));
    assert!(find(&list(dir, now()), "fleet", "q").read);

    // A question with no generation replacing one that had one keeps what the owner read
    // of it before the push scan saw it.
    let kg = plain(dir, "kg");
    let seen = dir.join("pushed");
    write(&kg.join("r.json"), question("First?", Some("r1")));
    new_cards(dir, &seen, now());
    write(&kg.join("r.json"), question("Plain now?", None));
    mark(
        dir,
        &FeedMarkParams {
            cards: vec![FeedCardRef {
                source: "kg".into(),
                id: "r".into(),
                generation: None,
            }],
            read: true,
        },
    )
    .unwrap();
    assert_eq!(new_cards(dir, &seen, now()).len(), 1);
    assert!(find(&list(dir, now()), "kg", "r").read);
}

#[test]
fn history_the_files_keep_is_recorded_before_what_follows_it() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let state = kg.join(STATE_DIR);
    std::fs::create_dir_all(&state).unwrap();
    // Two questions with no generation answered a minute apart before timelines.
    let t = now() - secs(DAY);
    for (minute, title) in [(0, "First?"), (1, "Second?")] {
        let token = format!(
            "{}-00000000000000c{minute}",
            (t + secs(60 * minute)).unix_timestamp()
        );
        write(
            &state.join(format!("{token}@q.json")),
            question(title, None),
        );
        write(
            &state.join(format!("{token}@q{REPLY_SUFFIX}")),
            json!({"action": "yes", "at": stamp(t + secs(60 * minute)), "answer": token}),
        );
    }
    write(&kg.join("q.json"), json!({"title": "Done"}));
    trace_step(dir, &step("kg/q", "closed", "settled"), now()).unwrap();
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(
        kinds(&thread),
        ["asked", "answered", "asked", "answered", "closed"]
    );
    let rounds: Vec<Option<u32>> = thread.events.iter().map(|event| event.round).collect();
    assert_eq!(rounds, [Some(1), Some(1), Some(2), Some(2), Some(2)]);
    assert!(
        find(&list(dir, now()), "kg", "q")
            .thread
            .as_ref()
            .unwrap()
            .closed
    );
}

#[test]
fn a_question_replaced_before_its_answer_keeps_its_round() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let seen = dir.join("pushed");
    let kg = plain(dir, "kg");
    new_cards(dir, &seen, now());
    write(&kg.join("q.json"), question("First?", Some("g1")));
    assert_eq!(new_cards(dir, &seen, now()).len(), 1);
    // Replaced before anyone answered: what the push scan records is the card as it is.
    write(&kg.join("q.json"), question("Second?", Some("g2")));
    write(&kg.join("q.json"), question("Third?", Some("g3")));
    assert_eq!(new_cards(dir, &seen, now()).len(), 1);
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    let generations: Vec<Option<String>> = thread
        .rounds
        .iter()
        .map(|round| round.generation.clone())
        .collect();
    assert_eq!(generations, [Some("g1".into()), Some("g3".into())]);
    assert_eq!(thread.rounds[0].state, FeedState::Expired);
    let mut late = step("kg/q", "note", "about the first");
    late.generation = Some("g1".into());
    let (bound, _) = trace_step(dir, &late, now()).unwrap();
    assert_eq!(bound.round, None);
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(thread.events.last().unwrap().round, Some(1));
    // With its card gone, the timeline alone still has both rounds.
    std::fs::remove_file(kg.join("q.json")).unwrap();
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(thread.rounds.len(), 2);
}

#[test]
fn a_receipt_an_older_herdr_wrote_is_recorded_and_done_always_goes() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", now());
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Failed,
        "tests red",
        "w1",
        now(),
    )
    .unwrap();
    // An older herdr sharing the folder records done without a step.
    let receipt = fleet
        .join(STATE_DIR)
        .join("receipts")
        .join(format!("{token}@q.receipt"));
    std::fs::write(
        &receipt,
        serde_json::to_vec(
            &json!({"status": "done", "text": "shipped", "at": stamp(now()), "by": "w2"}),
        )
        .unwrap(),
    )
    .unwrap();
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    let receipts: Vec<String> = thread
        .events
        .iter()
        .filter(|event| event.kind == "receipt")
        .map(|event| format!("{}: {}", event.meta["status"], event.text))
        .collect();
    assert_eq!(receipts, ["failed: tests red", "done: shipped"]);

    // Failed receipts have a cap; done always goes.
    write(&fleet.join("r.json"), question("Deploy?", Some("h1")));
    let token = answer(dir, "fleet", "r", now());
    for n in 0..trace::RECEIPTS_MAX {
        record_receipt(
            dir,
            "fleet/r",
            &token,
            FeedReceiptStatus::Failed,
            &format!("try {n}"),
            "w1",
            now(),
        )
        .unwrap();
    }
    let refused = record_receipt(
        dir,
        "fleet/r",
        &token,
        FeedReceiptStatus::Failed,
        "once more",
        "w1",
        now(),
    )
    .unwrap_err();
    assert_eq!(refused.code, "feed_trace_full");
    record_receipt(
        dir,
        "fleet/r",
        &token,
        FeedReceiptStatus::Done,
        "ok",
        "w1",
        now(),
    )
    .unwrap();
}

#[test]
fn a_long_id_has_a_thread_like_any_other() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let long = "名".repeat(80);
    write(&kg.join(format!("{long}.json")), json!({"title": "long"}));
    trace_step(dir, &step(&format!("kg/{long}"), "note", "x"), now()).unwrap();
    let thread = thread_of(dir, "kg", &long, now()).unwrap();
    assert_eq!(kinds(&thread), ["note"]);
    assert_eq!(summary(find(&list(dir, now()), "kg", &long)).events, 1);
}

#[test]
fn an_older_herdrs_read_mark_is_a_plain_questions_and_can_be_taken_back() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", None));
    std::fs::create_dir_all(kg.join(STATE_DIR)).unwrap();
    std::fs::write(kg.join(STATE_DIR).join(READ_FILE), "\"q\"\n").unwrap();
    assert!(find(&list(dir, now()), "kg", "q").read);
    let unread = |generation: Option<&str>| FeedMarkParams {
        cards: vec![FeedCardRef {
            source: "kg".into(),
            id: "q".into(),
            generation: generation.map(str::to_owned),
        }],
        read: false,
    };
    mark(dir, &unread(None)).unwrap();
    assert!(!find(&list(dir, now()), "kg", "q").read);
    // A generation's card is not read by it: the owner reads it again once, on this herdr.
    write(&kg.join("g.json"), question("Ship g?", Some("g1")));
    std::fs::write(kg.join(STATE_DIR).join(READ_FILE), "\"g\"\n").unwrap();
    assert!(!find(&list(dir, now()), "kg", "g").read);

    // Once this herdr marks a round of the id, its own marks alone say what was read: a
    // late mark naming an old round leaves the question with no generation to be marked
    // here.
    write(&kg.join("p.json"), question("Plain?", None));
    std::fs::write(kg.join(STATE_DIR).join(READ_FILE), "\"p\"\n").unwrap();
    let mut late = unread(Some("old"));
    late.cards[0].id = "p".into();
    late.read = true;
    mark(dir, &late).unwrap();
    assert!(!find(&list(dir, now()), "kg", "p").read);
    mark(dir, &{
        let mut plain = unread(None);
        plain.cards[0].id = "p".into();
        plain.read = true;
        plain
    })
    .unwrap();
    assert!(find(&list(dir, now()), "kg", "p").read);
}

#[test]
fn retention_keeps_what_this_herdr_cannot_read_or_another_version_wrote() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now() - secs(40 * DAY);
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let first = answer(dir, "fleet", "q", t);
    write(&fleet.join("q.json"), question("Ship again?", Some("g2")));
    answer(dir, "fleet", "q", t + secs(60));
    // The first answer's record is damaged: still kept, so its round is too.
    let record = fleet
        .join(STATE_DIR)
        .join("receipts")
        .join(format!("{first}@q.json"));
    std::fs::write(&record, b"{").unwrap();
    age_all(&fleet, secs(40 * DAY));
    prune_traces(&fleet, now().unix_timestamp() - (30 * DAY) as i64);
    let rounds = trace::read(&fleet, "q").rounds();
    assert_eq!(rounds.len(), 2, "{rounds:?}");

    // Nothing is dropped from a thread while its card is there, however old its rounds; once
    // nothing else of the card is kept, the whole thread goes, unless a line of another
    // version is on it (what that line says can't be told).
    let kg = plain(dir, "kg");
    let t = now() - secs(40 * DAY);
    for generation in ["p1", "p2", "p3"] {
        write(&kg.join("p.json"), question("Add?", Some(generation)));
        answer(dir, "kg", "p", t);
        std::fs::remove_file(kg.join(format!("p{REPLY_SUFFIX}"))).unwrap();
    }
    for file in names(&kg.join(STATE_DIR)) {
        if file.contains("@p.") {
            std::fs::remove_file(kg.join(STATE_DIR).join(file)).unwrap();
        }
    }
    let rounds = trace::read(&kg, "p").rounds();
    let first = trace::folder(&kg, "p").join(format!("{}.jsonl", rounds[0].segment));
    let whole = std::fs::read(&first).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&first)
        .unwrap()
        .write_all(b"{\"v\":3,\"seq\":99}\n")
        .unwrap();
    age_all(&kg, secs(40 * DAY));
    let oldest = now().unix_timestamp() - (30 * DAY) as i64;
    let left = || -> Vec<u64> {
        trace::read(&kg, "p")
            .rounds()
            .iter()
            .map(|round| round.segment)
            .collect()
    };
    prune_traces(&kg, oldest);
    assert_eq!(left().len(), 3);
    std::fs::write(&first, &whole).unwrap();
    age_all(&kg, secs(40 * DAY));
    prune_traces(&kg, oldest);
    assert_eq!(left().len(), 3, "its card is still there");
    std::fs::remove_file(kg.join("p.json")).unwrap();
    std::fs::OpenOptions::new()
        .append(true)
        .open(&first)
        .unwrap()
        .write_all(b"{\"v\":3,\"seq\":99}\n")
        .unwrap();
    age_all(&kg, secs(40 * DAY));
    prune_traces(&kg, oldest);
    assert_eq!(left().len(), 3);
    std::fs::write(&first, whole).unwrap();
    age_all(&trace::folder(&kg, "p"), secs(40 * DAY));
    prune_traces(&kg, oldest);
    assert!(left().is_empty());
    assert!(!trace::folder(&kg, "p").exists());
}

#[test]
fn an_answer_that_waited_for_the_lock_while_its_card_was_replaced_is_refused() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    list(dir, now());
    let waiting = trace::locked(&kg, "q", |_| {
        let dir = dir.to_path_buf();
        let act = std::thread::spawn(move || {
            act(
                &dir,
                &FeedActParams {
                    source: "kg".into(),
                    id: "q".into(),
                    generation: Some("g1".into()),
                    action: Some("yes".into()),
                    text: None,
                },
                HANDLER_TIMEOUT,
                now(),
            )
        });
        std::thread::sleep(Duration::from_millis(500));
        write(&kg.join("q.json"), question("Something else?", Some("g2")));
        Ok(act)
    })
    .unwrap();
    let refused = waiting.join().unwrap().unwrap_err();
    assert_eq!(refused.code, "feed_card_changed");
    assert!(!kg.join(format!("q{REPLY_SUFFIX}")).exists());
}

#[test]
fn a_reply_beside_a_card_its_managed_answer_answered_is_nobodys_answer() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", now());
    std::fs::write(
        fleet.join(format!("q{REPLY_SUFFIX}")),
        br#"{"action":"no"}"#,
    )
    .unwrap();
    list(dir, now());
    let (note, _) = trace_step(dir, &step("fleet/q", "note", "on it"), now()).unwrap();
    assert_eq!(note.answer.as_deref(), Some(token.as_str()));
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "answered", "note"]);
}

#[test]
fn an_answer_being_finished_stays_on_its_round_and_a_withdrawn_one_is_named_by_nothing() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    list(dir, now());
    let token = format!("{}-00000000000000aa", now().unix_timestamp());
    let reply =
        serde_json::to_vec(&json!({"action": "yes", "at": stamp(now()), "answer": token})).unwrap();
    let reply_path = kg.join(format!("q{REPLY_SUFFIX}"));
    // A handler still running on the answer: its step is pending, its lock held.
    let held = trace::locked(&kg, "q", |log| {
        let held = log.hold(log.next_seq())?;
        let step = trace::steps::answered(Some("g1"), &token, "Yes", now(), true, false);
        let target = log.answer_target(Some("g1"), &token);
        let pending = trace::Pending {
            observe: vec![trace::Observed::file(&kg, &reply_path, &reply)],
            inflight: true,
        };
        log.prepare(step, target, pending, now()).unwrap();
        Ok(held)
    })
    .unwrap();
    std::fs::write(&reply_path, &reply).unwrap();
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(thread.rounds.len(), 1, "{:?}", thread.rounds);
    assert_eq!(thread.rounds[0].answer.as_deref(), Some(token.as_str()));
    let mut keyed = step("kg/q", "note", "on it");
    keyed.key = Some("w12:on-it".into());
    let (note, _) = trace_step(dir, &keyed, now()).unwrap();
    assert_eq!(note.answer.as_deref(), Some(token.as_str()));
    // The handler refused it: the reply goes, and the answer never stood.
    std::fs::remove_file(&reply_path).unwrap();
    drop(held);
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "note"]);
    assert_eq!(thread.rounds.len(), 1);
    assert_eq!(thread.events[1].answer, None);
    // Sent again, the step is the one recorded, as every response shows it.
    let (again, duplicate) = trace_step(dir, &keyed, now()).unwrap();
    assert!(duplicate);
    assert_eq!(again.answer, None);
    // Retention rewrites nothing: the answer taken back stays named by nothing, by its
    // lines as written.
    let folder = trace::folder(&kg, "q");
    let lines = || -> String {
        names(&folder)
            .iter()
            .filter(|file| file.ends_with(".jsonl"))
            .map(|file| std::fs::read_to_string(folder.join(file)).unwrap())
            .collect()
    };
    let before = lines();
    prune_traces(&kg, now().unix_timestamp() - (30 * DAY) as i64);
    assert_eq!(lines(), before);
    assert!(before.contains("\"abort\""));
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "note"]);
    assert_eq!(thread.events[1].answer, None);
    let (again, duplicate) = trace_step(dir, &keyed, now()).unwrap();
    assert!(duplicate);
    assert_eq!(again.answer, None);
}

#[test]
fn nothing_is_recorded_on_a_timeline_that_cannot_be_read() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    trace_step(dir, &step("kg/q", "note", "first"), now()).unwrap();
    std::fs::write(trace::folder(&kg, "q").join("id"), "another").unwrap();
    let refused = trace_step(dir, &step("kg/q", "note", "second"), now()).unwrap_err();
    assert_eq!(refused.code, "feed_write_failed");
    assert_eq!(
        thread_of(dir, "kg", "q", now()).unwrap_err().code,
        "feed_write_failed"
    );
}

#[test]
fn the_same_words_for_two_questions_are_two_answers() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let reply = kg.join(format!("q{REPLY_SUFFIX}"));
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    std::fs::write(&reply, br#"{"action":"yes"}"#).unwrap();
    list(dir, now());
    std::fs::remove_file(&reply).unwrap();
    write(&kg.join("q.json"), question("Ship again?", Some("g2")));
    list(dir, now());
    std::fs::write(&reply, br#"{"action":"yes"}"#).unwrap();
    list(dir, now());
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "answered", "asked", "answered"]);
    assert_eq!(thread.rounds.len(), 2);
    assert_ne!(thread.events[1].answer, thread.events[3].answer);
}

#[test]
fn a_question_with_no_generation_is_asked_with_its_answer_and_a_first_scan_records_questions() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", None));
    let token = answer(dir, "kg", "q", now());
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(kinds(&thread), ["asked", "answered"]);
    assert!(thread.events.iter().all(|event| !event.derived));
    assert_eq!(thread.events[0].answer.as_deref(), Some(token.as_str()));
    // One round: the answer is on the round asked with it.
    let rounds = trace::read(&kg, "q").rounds();
    assert_eq!(rounds.len(), 1, "{rounds:?}");
    assert_eq!(rounds[0].answers, std::slice::from_ref(&token));
    assert_eq!(thread.events[0].round, thread.events[1].round);

    // The first push scan pushes nothing, but records what it saw asked.
    write(&kg.join("p.json"), question("First?", Some("p1")));
    let seen = dir.join("pushed");
    assert!(new_cards(dir, &seen, now()).is_empty());
    write(&kg.join("p.json"), question("Second?", Some("p2")));
    new_cards(dir, &seen, now());
    let thread = thread_of(dir, "kg", "p", now()).unwrap();
    assert_eq!(thread.rounds.len(), 2);
}

#[test]
fn every_receipt_the_files_keep_is_recorded_by_all_it_says_and_a_bare_round_says_how_it_went() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", now());
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Failed,
        "tests red",
        "w1",
        now(),
    )
    .unwrap();
    // Another asker, the same words, from an older herdr: another receipt.
    let receipts = fleet.join(STATE_DIR).join("receipts");
    std::fs::write(
        receipts.join(format!("{token}@q.receipt")),
        serde_json::to_vec(
            &json!({"status": "failed", "text": "tests red", "at": stamp(now()), "by": "w2"}),
        )
        .unwrap(),
    )
    .unwrap();
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Done,
        "shipped",
        "w2",
        now(),
    )
    .unwrap();
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    let by: Vec<&str> = thread
        .events
        .iter()
        .filter(|event| event.kind == "receipt")
        .map(|event| event.by.as_str())
        .collect();
    assert_eq!(by, ["w1", "w2", "w2"]);

    // With nothing kept of the round but its timeline, it is done, by its receipt.
    for file in names(&receipts) {
        if file.starts_with(&token) {
            std::fs::remove_file(receipts.join(file)).unwrap();
        }
    }
    write(&fleet.join("q.json"), question("Next?", Some("g2")));
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    assert_eq!(thread.rounds[0].state, FeedState::Done);
    assert_eq!(
        thread.rounds[0]
            .receipt
            .as_ref()
            .map(|receipt| receipt.text.as_str()),
        Some("shipped")
    );
}

#[test]
fn an_answer_refused_before_it_is_written_leaves_the_timeline_as_it_was() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    answer(dir, "kg", "q", now());
    list(dir, now());
    let before = snapshot(&trace::folder(&kg, "q"));
    let again = act(
        dir,
        &FeedActParams {
            source: "kg".into(),
            id: "q".into(),
            generation: Some("g1".into()),
            action: Some("yes".into()),
            text: None,
        },
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap_err();
    assert_eq!(again.code, "feed_already_answered");
    assert_eq!(snapshot(&trace::folder(&kg, "q")), before);
}

#[test]
fn a_source_with_any_name_feed_list_lists_takes_every_thread_operation() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let source = "s".repeat(200);
    let folder = plain(dir, &source);
    write(&folder.join("q.json"), json!({"title": "Notes"}));
    trace_step(dir, &step(&format!("{source}/q"), "note", "x"), now()).unwrap();
    assert_eq!(
        kinds(&thread_of(dir, &source, "q", now()).unwrap()),
        ["note"]
    );
    order_cards(dir, &source, &["q".to_owned()], now()).unwrap();
}

/// Takes every permission off `path`; false when that doesn't keep this process out (it
/// runs as root), so a test has nothing to show.
#[cfg(unix)]
fn shut(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o000)).unwrap();
    if path.is_dir() {
        std::fs::read_dir(path).is_err()
    } else {
        std::fs::File::open(path).is_err()
    }
}

#[cfg(unix)]
fn open_up(path: &Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
#[test]
fn nothing_is_dropped_or_recorded_on_part_of_what_is_kept() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let t = now() - secs(40 * DAY);
    for generation in ["p1", "p2", "p3"] {
        write(&kg.join("p.json"), question("Add?", Some(generation)));
        answer(dir, "kg", "p", t);
        std::fs::remove_file(kg.join(format!("p{REPLY_SUFFIX}"))).unwrap();
    }
    // Nothing else of the card is kept: only its timeline.
    let state = kg.join(STATE_DIR);
    for file in names(&state) {
        if file.contains("@p.") {
            std::fs::remove_file(state.join(file)).unwrap();
        }
    }
    std::fs::remove_file(kg.join("p.json")).unwrap();
    let oldest = now().unix_timestamp() - (30 * DAY) as i64;
    let rounds = || trace::read(&kg, "p").rounds().len();
    let first = trace::folder(&kg, "p").join(format!(
        "{}.jsonl",
        trace::read(&kg, "p").rounds()[0].segment
    ));
    age_all(&trace::folder(&kg, "p"), secs(40 * DAY));

    // A folder of what herdr keeps can't be listed: nothing goes, nothing is recorded.
    let store = state.join("receipts");
    std::fs::create_dir_all(&store).unwrap();
    if !shut(&store) {
        return;
    }
    prune_traces(&kg, oldest);
    assert_eq!(rounds(), 3);
    assert_eq!(
        trace_step(dir, &step("kg/p", "note", "x"), now())
            .unwrap_err()
            .code,
        "feed_write_failed"
    );
    open_up(&store);

    // A line that can't be read (a damaged control line too) may say something is kept.
    let whole = std::fs::read(&first).unwrap();
    for damaged in [&b"{\"v\":2,\"seq\":"[..], b"{\"v\":2,\"commit\":\"x\"}"] {
        let mut bytes = whole.clone();
        bytes.extend_from_slice(damaged);
        bytes.push(b'\n');
        std::fs::write(&first, bytes).unwrap();
        age_all(&trace::folder(&kg, "p"), secs(40 * DAY));
        prune_traces(&kg, oldest);
        assert_eq!(rounds(), 3, "{}", String::from_utf8_lossy(damaged));
    }
    std::fs::write(&first, &whole).unwrap();
    age_all(&trace::folder(&kg, "p"), secs(40 * DAY));
    prune_traces(&kg, oldest);
    assert_eq!(rounds(), 0);

    // A record of an answer that can't be read: nothing is recorded on its thread.
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", now());
    let record = fleet
        .join(STATE_DIR)
        .join("receipts")
        .join(format!("{token}@q.json"));
    assert!(shut(&record));
    assert_eq!(
        trace_step(dir, &step("fleet/q", "note", "x"), now())
            .unwrap_err()
            .code,
        "feed_write_failed"
    );
    open_up(&record);
    trace_step(dir, &step("fleet/q", "note", "x"), now()).unwrap();
}

#[cfg(unix)]
#[test]
fn a_step_whose_fate_cannot_be_told_holds_everything_after_it() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    list(dir, now());
    let token = format!("{}-00000000000000ab", now().unix_timestamp());
    let reply_path = kg.join(format!("q{REPLY_SUFFIX}"));
    let seq = trace::locked(&kg, "q", |log| {
        let seq = log.next_seq();
        let _held = log.hold(seq)?;
        let step = trace::steps::answered(Some("g1"), &token, "Yes", now(), false, false);
        let target = log.answer_target(Some("g1"), &token);
        let pending = trace::Pending {
            observe: vec![trace::Observed::file(&kg, &reply_path, b"{}")],
            inflight: true,
        };
        log.prepare(step, target, pending, now()).unwrap();
        Ok(seq)
    })
    .unwrap();
    // Its writer's lock can't be looked at: whether it still runs can't be told.
    let lock = trace::folder(&kg, "q")
        .join("inflight")
        .join(format!("{seq}.lock"));
    if !shut(&lock) {
        return;
    }
    assert_eq!(
        trace_step(dir, &step("kg/q", "note", "x"), now())
            .unwrap_err()
            .code,
        "feed_write_failed"
    );
    open_up(&lock);
    // Now it can: no writer, no reply, so it never stood, and the step goes after it.
    let (note, _) = trace_step(dir, &step("kg/q", "note", "x"), now()).unwrap();
    assert_eq!(note.answer, None);
}

#[test]
fn every_answer_is_admitted_as_things_stand_under_the_lock() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let act_on = |source: &str| {
        let dir = dir.to_path_buf();
        let source = source.to_owned();
        std::thread::spawn(move || {
            act(
                &dir,
                &FeedActParams {
                    source,
                    id: "q".into(),
                    generation: Some("g1".into()),
                    action: Some("yes".into()),
                    text: None,
                },
                HANDLER_TIMEOUT,
                now(),
            )
        })
    };
    // A managed answer waiting for the lock while a reply that answers it is written.
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    list(dir, now());
    let waiting = trace::locked(&fleet, "q", |_| {
        let act = act_on("fleet");
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(
            fleet.join(format!("q{REPLY_SUFFIX}")),
            br#"{"action":"no"}"#,
        )
        .unwrap();
        Ok(act)
    })
    .unwrap();
    assert_eq!(
        waiting.join().unwrap().unwrap_err().code,
        "feed_already_answered"
    );
    assert!(receipts::records(&fleet, "fleet", "q")
        .unwrap()
        .tokens
        .is_empty());

    // An answer written beside its card, waiting while a managed answer to its question is
    // recorded.
    let kg = managed(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "kg", "q", now());
    let record = kg
        .join(STATE_DIR)
        .join("receipts")
        .join(format!("{token}@q.json"));
    let bytes = std::fs::read(&record).unwrap();
    std::fs::remove_file(&record).unwrap();
    std::fs::remove_file(kg.join(".receipt-mode")).unwrap();
    let waiting = trace::locked(&kg, "q", |_| {
        let act = act_on("kg");
        std::thread::sleep(Duration::from_millis(500));
        std::fs::write(&record, &bytes).unwrap();
        Ok(act)
    })
    .unwrap();
    assert_eq!(
        waiting.join().unwrap().unwrap_err().code,
        "feed_already_answered"
    );
    assert!(!kg.join(format!("q{REPLY_SUFFIX}")).exists());
}

#[test]
fn a_reply_is_read_one_way_for_the_round_it_answers() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", now());
    write(&fleet.join("q.json"), question("Ship again?", Some("g2")));
    // A stray reply to the first round, which its managed answer answered: nobody's answer,
    // with the second round live.
    std::fs::write(
        fleet.join(format!("q{REPLY_SUFFIX}")),
        br#"{"action":"no","receipt_generation":"g1"}"#,
    )
    .unwrap();
    list(dir, now());
    let answered: Vec<Option<String>> = trace::read(&fleet, "q")
        .events()
        .into_iter()
        .filter(|event| event.kind == "answered")
        .map(|event| event.answer)
        .collect();
    assert_eq!(answered, [Some(token)]);

    // A reply that says nothing of when: given when it was written.
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    let reply = kg.join(format!("q{REPLY_SUFFIX}"));
    std::fs::write(&reply, br#"{"action":"yes"}"#).unwrap();
    age(&reply, secs(2 * DAY));
    list(dir, now());
    let at = trace::read(&kg, "q")
        .events()
        .into_iter()
        .find(|event| event.kind == "answered")
        .map(|event| OffsetDateTime::parse(&event.at, &Rfc3339).unwrap())
        .unwrap();
    let written = now() - secs(2 * DAY);
    assert!((at - written).abs() < time::Duration::minutes(1), "{at}");
}

#[test]
fn a_question_is_recorded_whichever_herdr_pushed_it() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("p.json"), question("First?", Some("p1")));
    let seen = dir.join("pushed");
    std::fs::write(&seen, "kg/p/p1\n").unwrap();
    new_cards(dir, &seen, now());
    assert!(trace::read(&kg, "p").newest_of("p1").is_some());
}

#[cfg(unix)]
#[test]
fn an_answer_to_a_question_with_no_generation_taken_back_leaves_no_round() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", None));
    std::fs::write(kg.join("on-reply"), "#!/bin/sh\nexit 1\n").unwrap();
    std::fs::set_permissions(kg.join("on-reply"), std::fs::Permissions::from_mode(0o755)).unwrap();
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
    )
    .unwrap_err();
    assert_eq!(refused.code, "feed_handler_failed");
    assert!(trace::read(&kg, "q").rounds().is_empty());
}

#[test]
fn herdrs_own_lines_take_none_of_a_publishers_room() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "kg", "q", now());
    let segment = trace::read(&kg, "q").round_of(&token).unwrap().segment;
    let file = trace::folder(&kg, "q").join(format!("{segment}.jsonl"));
    // A megabyte of herdr's own steps on the round (receipts it took).
    let text = "x".repeat(8000);
    let mut lines = String::new();
    for n in 0..140 {
        lines.push_str(
            &json!({
                "v": 2, "seq": 1000 + n, "at": stamp(now()), "recorded_at": stamp(now()),
                "kind": "receipt", "by": "w1", "text": text, "answer": token,
                "meta": {"status": "failed"}
            })
            .to_string(),
        );
        lines.push('\n');
    }
    std::fs::OpenOptions::new()
        .append(true)
        .open(&file)
        .unwrap()
        .write_all(lines.as_bytes())
        .unwrap();
    assert!(std::fs::metadata(&file).unwrap().len() > 1024 * 1024);
    let mut note = step("kg/q", "note", "still room");
    note.answer = Some(token);
    trace_step(dir, &note, now()).unwrap();
}

#[test]
fn a_card_that_cannot_be_read_keeps_what_was_answered_under_its_id() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now() - secs(40 * DAY);
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", t);
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Done,
        "ok",
        "w1",
        t,
    )
    .unwrap();
    // The publisher is rewriting the card: what it asks can't be told meanwhile.
    std::fs::write(fleet.join("q.json"), b"{").unwrap();
    receipts::tick(dir, now());
    let record = receipts::store(&fleet).join(format!("{token}@q.json"));
    assert!(record.exists(), "the done answer is kept");
    // Written again as it was: still answered.
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let again = act(
        dir,
        &FeedActParams {
            source: "fleet".into(),
            id: "q".into(),
            generation: Some("g1".into()),
            action: Some("no".into()),
            text: None,
        },
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap_err();
    assert_eq!(again.code, "feed_already_answered");
}

#[test]
fn an_answer_is_refused_when_how_or_whether_it_may_be_given_changed_while_it_waited() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let reply = kg.join(format!("q{REPLY_SUFFIX}"));
    // Each change is made while the answer waits for the thread's lock.
    let refused = |generation: &str, change: &dyn Fn()| -> ErrorBody {
        let waiting = trace::locked(&kg, "q", |_| {
            let dir = dir.to_path_buf();
            let generation = generation.to_owned();
            let act = std::thread::spawn(move || {
                act(
                    &dir,
                    &FeedActParams {
                        source: "kg".into(),
                        id: "q".into(),
                        generation: Some(generation),
                        action: Some("yes".into()),
                        text: None,
                    },
                    HANDLER_TIMEOUT,
                    now(),
                )
            });
            std::thread::sleep(Duration::from_millis(500));
            change();
            Ok(act)
        })
        .unwrap();
        waiting.join().unwrap().unwrap_err()
    };
    // Its source was put in receipt mode.
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    list(dir, now());
    let mode = kg.join(".receipt-mode");
    let err = refused("g1", &|| std::fs::write(&mode, b"").unwrap());
    assert_eq!(err.code, "feed_card_changed");
    assert!(!reply.exists());
    std::fs::remove_file(&mode).unwrap();
    // A `feed ask --wait` question took its id.
    let waiting = receipts::waiting_dir(&kg).join("q.json");
    let err = refused("g1", &|| {
        std::fs::create_dir_all(waiting.parent().unwrap()).unwrap();
        write(&waiting, question("Asked?", Some("w1")));
    });
    assert_eq!(err.code, "feed_card_changed");
    assert!(!reply.exists());
    std::fs::remove_file(&waiting).unwrap();
    // It expired.
    let mut expiring = question("Soon?", Some("g2"));
    expiring["expires"] = json!(stamp(now() + secs(1)));
    write(&kg.join("q.json"), expiring);
    let err = refused("g2", &|| std::thread::sleep(Duration::from_millis(1500)));
    assert_eq!(err.code, "feed_expired");
    assert!(!reply.exists());
}

#[test]
fn listing_and_history_take_a_reply_beside_a_card_one_way() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", now());
    // Replaced by a question posted without receipts, beside a reply naming the round its
    // managed answer answered: nobody's answer, to every reader.
    let mut plain_question = question("Plain?", None);
    plain_question["receipt_mode"] = json!(false);
    write(&fleet.join("q.json"), plain_question);
    write(
        &fleet.join(format!("q{REPLY_SUFFIX}")),
        json!({"action": "no", "receipt_generation": "g1"}),
    );
    assert!(find(&list(dir, now()), "fleet", "q").reply.is_none());
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    let answers: Vec<Option<&str>> = thread
        .events
        .iter()
        .filter(|event| event.kind == "answered")
        .map(|event| event.answer.as_deref())
        .collect();
    assert_eq!(answers, [Some(token.as_str())]);
    // A managed record that can't be read: no reply beside the card is told to be anyone's.
    write(
        &fleet.join(format!("q{REPLY_SUFFIX}")),
        json!({"action": "no"}),
    );
    std::fs::write(
        receipts::store(&fleet).join(format!("{token}@q.json")),
        b"{",
    )
    .unwrap();
    assert!(find(&list(dir, now()), "fleet", "q").reply.is_none());
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    assert_eq!(
        thread
            .events
            .iter()
            .filter(|event| event.kind == "answered")
            .count(),
        1
    );
}

#[test]
fn a_question_seen_before_it_asks_is_recorded_once_it_does() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let seen = dir.join("pushed");
    write(
        &kg.join("w.json"),
        json!({"title": "Work", "receipt_generation": "g1", "work": {"state": "moving"}}),
    );
    new_cards(dir, &seen, now());
    assert!(trace::read(&kg, "w").newest_of("g1").is_none());
    write(&kg.join("w.json"), question("Approve?", Some("g1")));
    new_cards(dir, &seen, now());
    assert!(trace::read(&kg, "w").newest_of("g1").is_some());
}

#[cfg(unix)]
#[test]
fn what_cannot_be_read_is_not_written_over_or_numbered_past() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", now());
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Failed,
        "broke",
        "w1",
        now(),
    )
    .unwrap();
    // A receipt that can't be read could be the done one: none is written over it.
    let receipt = receipts::store(&fleet).join(format!("{token}@q.receipt"));
    let before = std::fs::read(&receipt).unwrap();
    if !shut(&receipt) {
        return;
    }
    assert!(record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Done,
        "ok",
        "w1",
        now(),
    )
    .is_err());
    open_up(&receipt);
    assert_eq!(std::fs::read(&receipt).unwrap(), before);
    // The counter the lines are numbered by can't be read: nothing is recorded.
    let seq = trace::folder(&fleet, "q").join("seq");
    assert!(seq.exists());
    assert!(shut(&seq));
    assert_eq!(
        trace_step(dir, &step("fleet/q", "note", "x"), now())
            .unwrap_err()
            .code,
        "feed_write_failed"
    );
    open_up(&seq);
    trace_step(dir, &step("fleet/q", "note", "x"), now()).unwrap();

    // The receipt of an answer this herdr can't read (another version's) is taken all the
    // same.
    let other = format!("{}-00000000000000c1", now().unix_timestamp());
    std::fs::write(
        receipts::store(&fleet).join(format!("{other}@r.json")),
        br#"{"v":99}"#,
    )
    .unwrap();
    write(
        &receipts::store(&fleet).join(format!("{other}@r.receipt")),
        json!({"status": "failed", "text": "broke", "by": "w2", "at": stamp(now())}),
    );
    thread::touch(&fleet, "r", now(), |_, _| Ok(())).unwrap();
    let steps = trace::read(&fleet, "r").events();
    assert!(
        steps.iter().any(|step| step.kind == "receipt"
            && step.answer.as_deref() == Some(other.as_str())
            && step.meta.get("status").map(String::as_str) == Some("failed")),
        "{steps:?}"
    );

    // A receipt that is not a regular file is no receipt, and listing does not wait on it.
    std::fs::remove_file(&receipt).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&receipt)
        .status()
        .is_ok_and(|status| status.success());
    if made {
        list(dir, now());
    }
}

#[test]
fn a_managed_round_only_the_timeline_keeps_waits_for_its_receipt_then_is_overdue() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now();
    let mut tokens = Vec::new();
    for (id, at) in [("fresh", t), ("late", t - secs(20 * 60))] {
        write(
            &fleet.join(format!("{id}.json")),
            question("Ship?", Some("g1")),
        );
        tokens.push(answer(dir, "fleet", id, at));
        // Only the timeline keeps it.
        std::fs::remove_file(fleet.join(format!("{id}.json"))).unwrap();
    }
    for (id, token) in ["fresh", "late"].iter().zip(&tokens) {
        std::fs::remove_file(receipts::store(&fleet).join(format!("{token}@{id}.json"))).unwrap();
    }
    let fresh = thread_of(dir, "fleet", "fresh", t).unwrap();
    assert_eq!(fresh.rounds[0].state, FeedState::AnsweredWaiting);
    assert_eq!(fresh.bucket, FeedBucket::Moving);
    let late = thread_of(dir, "fleet", "late", t).unwrap();
    assert_eq!(late.rounds[0].state, FeedState::Overdue);
    assert_eq!(late.bucket, FeedBucket::Blocked);
}

#[test]
fn a_receipt_this_herdr_cannot_read_is_never_taken_for_none() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", now());
    // Another version's done receipt: not one this herdr reads, and not written over.
    let receipt = receipts::store(&fleet).join(format!("{token}@q.receipt"));
    let other = br#"{"status":"done","text":"ok","by":"w1","at":"later"}"#;
    std::fs::write(&receipt, other).unwrap();
    assert!(record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Failed,
        "broke",
        "w1",
        now(),
    )
    .is_err());
    assert_eq!(std::fs::read(&receipt).unwrap(), other);
    // What it says can't be told: its thread is kept.
    assert!(!keeps_nothing(&fleet, "q"));
    // Its answer is read all the same: a reply beside the next question is taken one way
    // by listing and history.
    write(&fleet.join("q.json"), question("Ship again?", Some("g2")));
    let next = format!("{}-00000000000000d1", now().unix_timestamp());
    write(
        &fleet.join(format!("q{REPLY_SUFFIX}")),
        json!({"action": "yes", "at": stamp(now()), "answer": next}),
    );
    assert!(find(&list(dir, now()), "fleet", "q").reply.is_some());
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    assert!(thread
        .events
        .iter()
        .any(|event| event.kind == "answered" && event.answer.as_deref() == Some(next.as_str())));
}

/// Whether retention would drop what is kept of the thread `id` of `source` now.
fn keeps_nothing(source: &Path, id: &str) -> bool {
    !thread::keeps(source, id, now().unix_timestamp() + 60, now())
}

#[test]
fn an_answer_is_dropped_only_once_what_its_files_say_is_recorded() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now() - secs(40 * DAY);
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", t);
    // Its done receipt written by an older herdr, which recorded no step.
    write(
        &receipts::store(&fleet).join(format!("{token}@q.receipt")),
        json!({"status": "done", "text": "shipped", "by": "w1", "at": stamp(t)}),
    );
    std::fs::remove_file(fleet.join("q.json")).unwrap();
    std::fs::remove_file(fleet.join(format!("q{REPLY_SUFFIX}"))).ok();
    age_all(&receipts::store(&fleet), secs(40 * DAY));
    age_all(&trace::folder(&fleet, "q"), secs(40 * DAY));
    // Recorded first, so it is kept another while; then it goes, its receipt recorded.
    let record = receipts::store(&fleet).join(format!("{token}@q.json"));
    receipts::tick(dir, now());
    assert!(record.exists());
    receipts::tick(dir, now() + secs(31 * DAY));
    assert!(!record.exists());
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    assert_eq!(thread.rounds.len(), 1);
    assert_eq!(thread.rounds[0].state, FeedState::Done);
}

#[cfg(unix)]
#[test]
fn a_reply_that_is_no_file_holds_nothing_up() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    let made = std::process::Command::new("mkfifo")
        .arg(kg.join(format!("q{REPLY_SUFFIX}")))
        .status()
        .is_ok_and(|status| status.success());
    if !made {
        return;
    }
    assert!(find(&list(dir, now()), "kg", "q").reply.is_none());
    trace_step(dir, &step("kg/q", "note", "x"), now()).unwrap();
    assert!(thread_of(dir, "kg", "q", now()).is_ok());
}

#[test]
fn a_reply_is_read_whole_and_one_that_cannot_be_read_holds_its_card() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    // An answer longer than a card is read as the answer it is.
    write(&kg.join("long.json"), question("Long?", None));
    let words = "w".repeat(300 * 1024);
    act(
        dir,
        &FeedActParams {
            source: "kg".into(),
            id: "long".into(),
            generation: None,
            action: Some("yes".into()),
            text: Some(words),
        },
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
    let listed = list(dir, now());
    assert!(find(&listed, "kg", "long").reply.is_some());
    // A reply that is not text: whether it answers can't be told, by any reader.
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    std::fs::write(kg.join(format!("q{REPLY_SUFFIX}")), [0xff, 0xfe, 0x00]).unwrap();
    let card = find(&list(dir, now()), "kg", "q").clone();
    assert!(card.reply.is_none());
    assert_eq!(card.error.as_deref(), Some(receipts::REPLY_UNREADABLE));
    let ask = |generation: Option<&str>| {
        act(
            dir,
            &FeedActParams {
                source: "kg".into(),
                id: "q".into(),
                generation: generation.map(str::to_owned),
                action: Some("yes".into()),
                text: None,
            },
            HANDLER_TIMEOUT,
            now(),
        )
        .unwrap_err()
        .code
    };
    assert_eq!(ask(Some("g1")), "feed_reply_unreadable");
    // Answered the managed way after its source's switch: still not.
    std::fs::write(kg.join(".receipt-mode"), b"").unwrap();
    assert_eq!(ask(Some("g1")), "feed_reply_unreadable");
}

#[test]
fn a_step_left_pending_is_decided_before_it_is_shown_or_taken_again() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", now());
    // A writer saved its receipt and died before committing it.
    let receipt = crate::api::schema::FeedReceipt {
        status: FeedReceiptStatus::Done,
        text: "shipped".into(),
        by: "w1".into(),
        at: stamp(now()),
    };
    let bytes = serde_json::to_vec(&receipt).unwrap();
    let path = receipts::store(&fleet).join(format!("{token}@q.receipt"));
    trace::locked(&fleet, "q", |log| {
        let step = trace::steps::receipt(Some("g1"), &token, &receipt, now(), false);
        let target = log.answer_round(&token);
        let pending = trace::Pending {
            observe: vec![trace::Observed::file(&fleet, &path, &bytes)],
            inflight: false,
        };
        log.prepare(step, target, pending, now()).unwrap();
        std::fs::write(&path, &bytes).unwrap();
        Ok(())
    })
    .unwrap();
    assert!(trace::read(&fleet, "q").pending());
    // Listing decides it: what is shown is what stands.
    list(dir, now());
    let timeline = trace::read(&fleet, "q");
    assert!(!timeline.pending());
    assert!(timeline
        .events()
        .iter()
        .any(|step| step.kind == "receipt" && step.answer.as_deref() == Some(token.as_str())));

    // The same receipt sent again after its sender died: decided before it is taken.
    let second = trace::locked(&fleet, "q", |log| {
        let mut again = receipt.clone();
        again.status = FeedReceiptStatus::Failed;
        let step = trace::steps::receipt(Some("g1"), &token, &again, now(), false);
        let target = log.answer_round(&token);
        let pending = trace::Pending {
            observe: vec![trace::Observed::file(&fleet, &path, &bytes)],
            inflight: false,
        };
        log.prepare(step, target, pending, now()).unwrap();
        Ok(())
    });
    second.unwrap();
    assert!(trace::read(&fleet, "q").pending());
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Done,
        "shipped",
        "w1",
        now(),
    )
    .unwrap();
    assert!(!trace::read(&fleet, "q").pending());
}

#[test]
fn an_answer_asked_again_while_retention_waited_is_kept() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now() - secs(40 * DAY);
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "q", t);
    record_receipt(
        dir,
        "fleet/q",
        &token,
        FeedReceiptStatus::Done,
        "ok",
        "w1",
        t,
    )
    .unwrap();
    std::fs::remove_file(fleet.join("q.json")).unwrap();
    // The publisher asks g1 again while retention waits for the thread's lock.
    let pruning = trace::locked(&fleet, "q", |_| {
        let dir = dir.to_path_buf();
        let tick = std::thread::spawn(move || receipts::tick(&dir, now() + secs(31 * DAY)));
        std::thread::sleep(Duration::from_millis(500));
        write(&fleet.join("q.json"), question("Ship?", Some("g1")));
        Ok(tick)
    })
    .unwrap();
    pruning.join().unwrap();
    assert!(receipts::store(&fleet)
        .join(format!("{token}@q.json"))
        .exists());
}

#[test]
fn a_mark_taken_back_takes_the_bare_one_written_beside_it() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let set = |generation: Option<&str>, read: bool| {
        mark(
            dir,
            &FeedMarkParams {
                cards: vec![FeedCardRef {
                    source: "fleet".into(),
                    id: "q".into(),
                    generation: generation.map(str::to_owned),
                }],
                read,
            },
        )
        .unwrap();
    };
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    set(None, true);
    // Replaced by a question with no generation; a late unread for g1 arrives.
    let mut plain_question = question("Plain?", None);
    plain_question["receipt_mode"] = json!(false);
    write(&fleet.join("q.json"), plain_question);
    set(Some("g1"), false);
    assert!(!find(&list(dir, now()), "fleet", "q").read);
    assert_eq!(
        std::fs::read_to_string(fleet.join(STATE_DIR).join(READ_FILE))
            .unwrap()
            .trim(),
        ""
    );
}

#[test]
fn a_thread_is_removed_all_at_once_or_not_at_all() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", None));
    let mut old = step("kg/q", "note", "x");
    old.at = Some(exact(now() - secs(40 * DAY)));
    trace_step(dir, &old, now() - secs(40 * DAY)).unwrap();
    std::fs::remove_file(kg.join("q.json")).unwrap();
    let folder = trace::folder(&kg, "q");
    let oldest = now().unix_timestamp() - (30 * DAY) as i64;
    // A file another version wrote keeps it as it is.
    std::fs::write(folder.join("other"), b"x").unwrap();
    age_all(&folder, secs(40 * DAY));
    prune_traces(&kg, oldest);
    assert!(folder.exists());
    std::fs::remove_file(folder.join("other")).unwrap();
    // What a write of its own that died left is its own.
    std::fs::write(folder.join(".seq.4242.tmp"), b"1").unwrap();
    age_all(&folder, secs(40 * DAY));
    // A removal cut short left its folder retired: finished on the next pass.
    let retired = trace::dir(&kg).join(".retired-1");
    std::fs::create_dir_all(&retired).unwrap();
    std::fs::write(retired.join("id"), "q").unwrap();
    prune_traces(&kg, oldest);
    assert!(!folder.exists());
    assert!(!retired.exists());
    assert!(trace::ids(&kg).unwrap().is_empty());
}

#[test]
fn a_look_taken_while_herdr_writes_is_taken_again_or_under_the_locks() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let fleet = managed(dir, "fleet");
    write(&kg.join("p.json"), question("Plain?", None));
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    write(&fleet.join("m.json"), question("Merge?", Some("g1")));
    list(dir, now());
    let stamps = || ["kg", "fleet"].map(|source| trace::lock_stamp(&dir.join(source)).unwrap());
    for (source, id) in [("kg", "p"), ("kg", "q"), ("fleet", "m")] {
        // Cards read, then an answer given however it is: the stamps say a look then is not
        // one to take.
        let before = stamps();
        assert!(before.iter().flatten().all(|stamp| stamp % 2 == 0));
        let (mut found, sequences) = crate::api::feed::collect(dir, now(), None);
        answer(dir, source, id, now());
        annotate(dir, &mut found, &sequences, now(), true);
        assert_ne!(stamps(), before, "{source}/{id}");
        // A look taken again shows it answered, in one round.
        // A managed answer is listed as `<id>/<answer>`, its card no longer.
        let listed = list(dir, now());
        let cards: Vec<&FeedCardInfo> = listed
            .iter()
            .filter(|card| {
                card.source == source
                    && card
                        .id
                        .split_once('/')
                        .map_or(card.id.as_str(), |(id, _)| id)
                        == id
            })
            .collect();
        assert_eq!(cards.len(), 1, "{source}/{id}");
        assert_ne!(cards[0].state, FeedState::Unanswered, "{source}/{id}");
        assert_eq!(summary(cards[0]).rounds, 1, "{source}/{id}");
    }
    // A holder that died left its stamp odd: the look is taken under the locks, which set
    // it even.
    std::fs::write(trace::dir(&kg).join(".stamp"), "7").unwrap();
    let listed = list(dir, now());
    assert_ne!(find(&listed, "kg", "q").state, FeedState::Unanswered);
    assert!(trace::lock_stamp(&kg)
        .unwrap()
        .is_some_and(|stamp| stamp % 2 == 0));
}

#[test]
fn a_reply_holds_only_a_card_that_waits_and_it_is_pushed_once_cleared() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let seen = dir.join("pushed");
    assert!(new_cards(dir, &seen, now()).is_empty());
    // Beside a card that asks nothing, or no longer can be answered, a reply holds nothing.
    let mut info = question("FYI", None);
    info["actions"] = json!([]);
    write(&kg.join("info.json"), info);
    let mut expired = question("Late?", Some("g1"));
    expired["expires"] = json!(stamp(now() - secs(DAY)));
    write(&kg.join("late.json"), expired);
    write(&kg.join("q.json"), question("Ship?", Some("g2")));
    for id in ["info", "late", "q"] {
        std::fs::write(kg.join(format!("{id}{REPLY_SUFFIX}")), [0xff, 0xfe]).unwrap();
    }
    let listed = list(dir, now());
    assert_eq!(find(&listed, "kg", "info").error, None);
    assert_eq!(find(&listed, "kg", "late").error, None);
    assert_eq!(
        find(&listed, "kg", "q").error.as_deref(),
        Some(receipts::REPLY_UNREADABLE)
    );
    // Held, it is not pushed; once its publisher clears the reply, it is.
    assert!(new_cards(dir, &seen, now()).is_empty());
    std::fs::remove_file(kg.join(format!("q{REPLY_SUFFIX}"))).unwrap();
    let pushed = new_cards(dir, &seen, now());
    assert_eq!(pushed.len(), 1);
    assert_eq!(pushed[0].id, "q");
}

#[test]
fn a_reply_answers_the_question_recorded_for_it_and_history_shows_that_question() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    let first = answer(dir, "kg", "q", now());
    // Written over under the same question: history shows the question as answered.
    write(&kg.join("q.json"), question("Ship it now?", Some("g1")));
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert!(thread.rounds[0]
        .card
        .as_deref()
        .is_some_and(|card| card.contains("\"Ship?\"")));
    // herdr's copy of the card is gone: the timeline still says which question the reply
    // answers, so it answers no other.
    for file in names(&kg.join(STATE_DIR)) {
        if file.starts_with(&format!("{first}@")) {
            std::fs::remove_file(kg.join(STATE_DIR).join(file)).unwrap();
        }
    }
    write(&kg.join("q.json"), question("Ship the other?", Some("g2")));
    let listed = list(dir, now());
    let card = find(&listed, "kg", "q");
    assert!(card.reply.is_none());
    assert_eq!(card.error.as_deref(), Some(receipts::REPLY_OCCUPIED));
    let thread = thread_of(dir, "kg", "q", now()).unwrap();
    assert_eq!(thread.rounds[0].generation.as_deref(), Some("g1"));
    assert!(thread.rounds[0].card.is_none());
    // The g2 question is recorded though a reply holds it from being answered.
    assert!(trace::read(&kg, "q")
        .events()
        .iter()
        .any(|step| step.kind == "asked" && step.generation.as_deref() == Some("g2")));
}

#[test]
fn the_copy_of_a_card_its_reply_still_answers_outlives_its_keep() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let old = now() - secs(40 * DAY);
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    let first = answer(dir, "kg", "q", old);
    write(&kg.join("r.json"), question("Merge?", None));
    // Answering another card drops the answers kept past their keep, not this one.
    answer(dir, "kg", "r", now());
    assert!(kg.join(STATE_DIR).join(format!("{first}@q.json")).exists());
    // Once its reply is taken, it goes.
    std::fs::remove_file(kg.join(format!("q{REPLY_SUFFIX}"))).unwrap();
    std::fs::remove_file(kg.join("q.json")).unwrap();
    age_all(&trace::folder(&kg, "q"), secs(40 * DAY));
    write(&kg.join("s.json"), question("Tag?", None));
    answer(dir, "kg", "s", now());
    assert!(!kg.join(STATE_DIR).join(format!("{first}@q.json")).exists());
}

#[test]
fn the_head_is_the_live_questions_answer() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    answer(dir, "fleet", "q", now() - secs(60));
    write(&fleet.join("q.json"), question("Ship again?", Some("g2")));
    answer(dir, "fleet", "q", now());
    // The publisher puts the g1 card back: its answer stands for the thread.
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    let thread = thread_of(dir, "fleet", "q", now()).unwrap();
    let head = thread.head.unwrap();
    assert_eq!(
        head.question.map(|question| question.generation).as_deref(),
        Some("g1")
    );
}

#[cfg(unix)]
#[test]
fn a_source_that_cannot_be_listed_is_never_taken_for_one_with_no_card() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    write(&fleet.join("q.json"), question("Ship?", Some("g1")));
    answer(dir, "fleet", "q", now());
    write(&fleet.join("q.json"), question("Ship again?", Some("g2")));
    // Searchable, not listable: whether a card is live under the id can't be told. (As root
    // every folder can be listed: nothing to see.)
    std::fs::set_permissions(&fleet, std::fs::Permissions::from_mode(0o311)).unwrap();
    if std::fs::read_dir(&fleet).is_ok() {
        std::fs::set_permissions(&fleet, std::fs::Permissions::from_mode(0o755)).unwrap();
        return;
    }
    let looked = receipts::lookup(dir, "fleet", "q", None);
    // With the question named, the live card is not looked for.
    let named = receipts::lookup(dir, "fleet", "q", Some("g1"));
    std::fs::set_permissions(&fleet, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(named.unwrap().is_some());
    assert_eq!(looked.unwrap_err().code, "feed_read_failed");
    assert!(receipts::lookup(dir, "fleet", "q", None).unwrap().is_none());
}

#[cfg(unix)]
#[test]
fn a_timeline_file_that_is_no_file_holds_nothing_up() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    list(dir, now());
    let segment = trace::folder(&kg, "q").join("1.jsonl");
    std::fs::remove_file(&segment).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&segment)
        .status()
        .is_ok_and(|status| status.success());
    if !made {
        return;
    }
    // Read as one that can't be read: listed, and nothing is written on it.
    assert!(trace::read(&kg, "q").failed);
    find(&list(dir, now()), "kg", "q");
    let refused = act(
        dir,
        &FeedActParams {
            source: "kg".into(),
            id: "q".into(),
            generation: Some("g1".into()),
            action: Some("yes".into()),
            text: None,
        },
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap_err();
    assert_eq!(refused.code, "feed_write_failed");
}

#[test]
fn a_listing_records_a_question_a_reply_holds() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    answer(dir, "kg", "q", now());
    write(&kg.join("q.json"), question("Ship the other?", Some("g2")));
    let listed = list(dir, now());
    assert_eq!(
        find(&listed, "kg", "q").error.as_deref(),
        Some(receipts::REPLY_OCCUPIED)
    );
    assert!(trace::read(&kg, "q")
        .events()
        .iter()
        .any(|step| step.kind == "asked" && step.generation.as_deref() == Some("g2")));
}

#[test]
fn a_reply_left_where_its_card_was_keeps_what_it_answered() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    let old = now() - secs(40 * DAY);
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    let first = answer(dir, "kg", "q", old);
    // The publisher takes the card and leaves the reply.
    std::fs::remove_file(kg.join("q.json")).unwrap();
    age_all(&trace::folder(&kg, "q"), secs(40 * DAY));
    write(&kg.join("r.json"), question("Merge?", None));
    answer(dir, "kg", "r", now());
    prune_traces(&kg, now().unix_timestamp() - (30 * DAY) as i64);
    // Its copy and its timeline stay, so asked again under g2 it answers no new question.
    assert!(kg.join(STATE_DIR).join(format!("{first}@q.json")).exists());
    assert!(trace::folder(&kg, "q").exists());
    write(&kg.join("q.json"), question("Ship the other?", Some("g2")));
    assert_eq!(
        find(&list(dir, now()), "kg", "q").error.as_deref(),
        Some(receipts::REPLY_OCCUPIED)
    );
}

#[test]
fn a_stamp_that_is_not_one_holds_nothing_up() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Ship?", Some("g1")));
    list(dir, now());
    let stamp = trace::dir(&kg).join(".stamp");
    // Cut short, or not a file: written anew by the next holder, and by a look under the locks.
    std::fs::write(&stamp, b"").unwrap();
    answer(dir, "kg", "q", now());
    assert!(trace::lock_stamp(&kg)
        .unwrap()
        .is_some_and(|stamp| stamp % 2 == 0));
    std::fs::remove_file(&stamp).unwrap();
    std::fs::create_dir(&stamp).unwrap();
    find(&list(dir, now()), "kg", "q");
    assert!(trace::lock_stamp(&kg)
        .unwrap()
        .is_some_and(|stamp| stamp % 2 == 0));
    // A stray file among the sources is no source.
    std::fs::write(dir.join("notes.txt"), b"x").unwrap();
    find(&list(dir, now()), "kg", "q");
}
