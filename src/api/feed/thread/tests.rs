use super::*;
use crate::api::schema::{
    FeedActParams, FeedCardRef, FeedFollowupParams, FeedReceiptStatus, FeedTraceParams,
};
use serde_json::json;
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
    assert_eq!(deployed.seq, Some(3));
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
    assert_eq!(summary(head).events, 1);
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
    assert!(cards
        .iter()
        .all(|card| summary(card).head && summary(card).events == 0));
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
    // Reading never writes.
    assert_eq!(snapshot(dir), before);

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
fn post_keeps_a_work_card_and_records_each_change_of_its_work() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let growth = plain(dir, "growth");
    let t = now();
    let post = |id: Option<&str>, card: serde_json::Value| {
        post_card(dir, "growth", id, card, Some("growth-orch"), t)
    };
    let (id, created) = post(
        None,
        json!({"title": "TJ campaign", "work": {"state": "moving", "progress": "drafting", "priority": 2}}),
    )
    .unwrap();
    assert!(created);
    assert!(id.starts_with("card-"), "{id}");
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(growth.join(format!("{id}.json"))).unwrap()).unwrap();
    assert_eq!(written["by"], "growth-orch");
    assert_eq!(written["date"], stamp(t).as_str());
    assert_eq!(
        summary(find(&list(dir, t), "growth", &id)).bucket,
        FeedBucket::Moving
    );

    let update = |work: serde_json::Value| {
        post(Some(&id), json!({"title": "TJ campaign", "work": work})).unwrap()
    };
    assert_eq!(
        update(json!({"state": "blocked", "blocked_on": "you: approve the budget"})),
        (id.clone(), false)
    );
    assert_eq!(
        summary(find(&list(dir, t), "growth", &id)).bucket,
        FeedBucket::NeedsYou
    );
    update(json!({"state": "moving", "progress": "live"}));
    update(json!({"state": "moving", "progress": "live"}));
    update(json!({"state": "moving", "progress": "CTR 2%"}));
    update(json!({"state": "done", "ended_at": stamp(t)}));
    let thread = thread_of(dir, "growth", &id, t).unwrap();
    assert_eq!(
        kinds(&thread),
        ["moving", "blocked", "moving", "progress", "done"]
    );
    assert_eq!(thread.events[1].text, "you: approve the budget");
    assert!(thread.events.iter().all(|event| event.by == "growth-orch"));
    assert_eq!(thread.bucket, FeedBucket::Settled);

    let refused = |id: Option<&str>, card: serde_json::Value| post(id, card).unwrap_err().code;
    assert_eq!(refused(None, question("Ask?", None)), "invalid_params");
    assert_eq!(
        refused(None, json!({"work": {"state": "moving"}})),
        "invalid_params"
    );
    assert_eq!(
        refused(None, json!({"title": "x", "work": {"state": "paused"}})),
        "invalid_params"
    );
    assert_eq!(
        refused(Some("nothing"), json!({"title": "x"})),
        "feed_card_not_found"
    );
    write(
        &growth.join("script.json"),
        json!({"title": "the script's"}),
    );
    assert_eq!(
        refused(Some("script"), json!({"title": "x"})),
        "feed_not_herdr_card"
    );
    // A card rewritten by anyone else is no longer herdr's to update, and the tick drops
    // herdr's record of it.
    let path = growth.join(format!("{id}.json"));
    write(&path, json!({"title": "the publisher's now"}));
    let theirs = std::fs::read(&path).unwrap();
    assert_eq!(
        refused(Some(&id), json!({"title": "x"})),
        "feed_not_herdr_card"
    );
    assert_eq!(std::fs::read(&path).unwrap(), theirs);
    super::super::prune_traces(dir, now());
    assert!(!growth.join(STATE_DIR).join("own").join(&id).exists());
    managed(dir, "fleet");
    assert_eq!(
        post_card(dir, "fleet", None, json!({"title": "x"}), None, t)
            .unwrap_err()
            .code,
        "feed_source_published"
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
    let listed = |id: &str| {
        list(dir, now())
            .iter()
            .any(|card| card.id == id || card.id.starts_with(&format!("{id}/")))
    };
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
    assert_eq!(summary(find(&cards, "agents", &id)).events, 1);
    // Thirty days after that step it goes again, and the tick drops the timeline once
    // nothing else is kept of the thread.
    age(&trace::path(&agents, &id), secs(31 * DAY));
    assert!(!listed(&id));
    super::super::prune_traces(dir, now());
    assert!(
        trace::path(&agents, &id).exists(),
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
    super::super::prune_traces(dir, now());
    assert!(!trace::path(&agents, &id).exists());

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
        receipts::answers(&fleet, "fleet", "ws").is_empty(),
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
            }],
            read: true,
        },
    )
    .unwrap();

    // The publisher asks again under the same id.
    write(&fleet.join("q.json"), question("Ship the fix?", Some("g2")));
    let pushed = new_cards(dir, &seen, t + secs(5));
    assert_eq!(pushed.len(), 1);
    assert!(!read_marks(&fleet).iter().any(|id| id == "q"));
    assert!(!find(&list(dir, t + secs(5)), "fleet", "q").read);
    assert!(new_cards(dir, &seen, t + secs(10)).is_empty());
    let steps = trace::read(&fleet, "q").events;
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
    assert_eq!(asked, [(true, Some(1)), (false, Some(2))]);
}

fn reopen_as(
    dir: &Path,
    source: &str,
    id: &str,
    title: &str,
    at: OffsetDateTime,
) -> Result<work::Reopened, ErrorBody> {
    reopen_card(dir, source, id, question(title, None), Some("w1"), None, at)
}

/// `at` in RFC 3339 to the nanosecond.
fn exact(at: OffsetDateTime) -> String {
    at.format(&Rfc3339).unwrap()
}

#[test]
fn reopen_asks_again_in_herdrs_folder_and_every_round_stays_on_its_thread() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let agents = plain(dir, "agents");
    let seen = dir.join("pushed");
    let t = now() - secs(7200);
    let id = ask_with_mode(dir, "agents", question("Merge PR 36?", None), None, t, true).unwrap();
    assert!(
        new_cards(dir, &seen, t).is_empty(),
        "the first look records the backlog"
    );
    let reopen = |title: &str, at: OffsetDateTime| {
        reopen_card(
            dir,
            "agents",
            &id,
            question(title, None),
            Some("w1"),
            Some("CI failed after merge"),
            at,
        )
    };
    assert_eq!(reopen("Again?", t).unwrap_err().code, "feed_round_open");
    let first = answer(dir, "agents", &id, t + secs(60));
    mark(
        dir,
        &FeedMarkParams {
            cards: vec![FeedCardRef {
                source: "agents".into(),
                id: id.clone(),
            }],
            read: true,
        },
    )
    .unwrap();

    let second = reopen("Merge after the fix?", t + secs(120)).unwrap();
    assert_eq!(second.round, 2);
    assert!(second.generation.starts_with(&format!("{id}.r2-")));
    let waiting = receipts::waiting_dir(&agents).join(format!("{id}.json"));
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&waiting).unwrap()).unwrap();
    assert_eq!(written["receipt_generation"], second.generation.as_str());
    assert_eq!(written["round"], 2);
    assert!(written.get("asker").is_none());
    assert!(!agents.join(format!("{id}.json")).exists());
    let cards = list(dir, t + secs(120));
    let head = find(&cards, "agents", &id);
    assert_eq!(head.state, FeedState::Unanswered);
    assert!(!head.read, "a new round is unread");
    assert_eq!(
        head.question
            .as_ref()
            .map(|question| question.generation.as_str()),
        Some(second.generation.as_str())
    );
    assert_eq!(summary(head).bucket, FeedBucket::NeedsYou);
    assert_eq!(summary(head).rounds, 2);
    let earlier = find(&cards, "agents", &format!("{id}/{first}"));
    assert!(!summary(earlier).head);
    assert_eq!(summary(earlier).round, 1);
    assert_eq!(pending_count(dir, t + secs(120)), 1);
    // The new round is pushed once, as a new question.
    let pushed = new_cards(dir, &seen, t + secs(120));
    assert_eq!(pushed.len(), 1);
    assert_eq!(
        pushed[0].generation.as_deref(),
        Some(second.generation.as_str())
    );
    assert!(new_cards(dir, &seen, t + secs(120)).is_empty());
    assert_eq!(
        reopen("Again?", t + secs(130)).unwrap_err().code,
        "feed_round_open"
    );
    // Each round's answer is read under its own generation.
    assert!(receipts::lookup(dir, "agents", &id, Some(&second.generation)).is_none());
    assert_eq!(
        receipts::lookup(dir, "agents", &id, Some(&id)).unwrap()["answer"],
        first.as_str()
    );
    let answered = answer(dir, "agents", &id, t + secs(180));
    assert_eq!(
        receipts::lookup(dir, "agents", &id, Some(&second.generation)).unwrap()["answer"],
        answered.as_str()
    );
    let third = reopen("Revert?", t + secs(240)).unwrap();
    assert_eq!(third.round, 3);
    let last = answer(dir, "agents", &id, t + secs(300));

    let thread = thread_of(dir, "agents", &id, now()).unwrap();
    let generations: Vec<Option<&str>> = thread
        .rounds
        .iter()
        .map(|round| round.generation.as_deref())
        .collect();
    assert_eq!(
        generations,
        [
            Some(id.as_str()),
            Some(second.generation.as_str()),
            Some(third.generation.as_str())
        ]
    );
    let answers: Vec<Option<&str>> = thread
        .rounds
        .iter()
        .map(|round| round.answer.as_deref())
        .collect();
    assert_eq!(
        answers,
        [
            Some(first.as_str()),
            Some(answered.as_str()),
            Some(last.as_str())
        ]
    );
    assert_eq!(
        kinds(&thread),
        ["asked", "answered", "reopened", "asked", "answered", "reopened", "asked", "answered"]
    );
    let reopened: Vec<Option<u32>> = thread
        .events
        .iter()
        .filter(|event| event.kind == "reopened")
        .map(|event| event.round)
        .collect();
    assert_eq!(reopened, [Some(2), Some(3)]);
    assert!(thread.events.iter().any(|event| event.kind == "reopened"
        && event.text == "CI failed after merge"
        && event.by == "w1"));
}

#[test]
fn reopen_never_touches_a_card_in_the_source_folder_nor_a_publishers_thread() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let agents = plain(dir, "agents");
    let t = now() - secs(600);
    // A `feed ask` card without --wait is answered once, in the source folder.
    let id = ask(dir, "agents", question("Merge?", None), None, t).unwrap();
    answer(dir, "agents", &id, t + secs(10));
    let before = snapshot(&agents);
    assert_eq!(
        reopen_as(dir, "agents", &id, "Again?", now())
            .unwrap_err()
            .code,
        "feed_not_herdr_card"
    );
    assert_eq!(snapshot(&agents), before, "nothing in the folder changed");

    // A publisher's card, and its thread once the publisher removed it.
    let fleet = managed(dir, "fleet");
    let mut lookalike = question("Deploy?", Some("ask-deploy"));
    lookalike["asker"] = json!({"session": "s", "pane_id": "w1:p1", "agent": "x"});
    write(&fleet.join("ask-deploy.json"), lookalike);
    answer(dir, "fleet", "ask-deploy", t);
    assert_eq!(
        reopen_as(dir, "fleet", "ask-deploy", "Again?", now())
            .unwrap_err()
            .code,
        "feed_not_herdr_card"
    );
    // Answered beside its card, as one with an asker is: once the card is gone nothing herdr
    // asked is kept.
    std::fs::remove_file(fleet.join("ask-deploy.json")).unwrap();
    assert_eq!(
        reopen_as(dir, "fleet", "ask-deploy", "Again?", now())
            .unwrap_err()
            .code,
        "feed_card_not_found"
    );
    // Answered in herdr's store, by the publisher's generation: still the publisher's.
    write(&fleet.join("ws.json"), question("Ship?", Some("g1")));
    answer(dir, "fleet", "ws", t);
    std::fs::remove_file(fleet.join("ws.json")).unwrap();
    assert_eq!(
        reopen_as(dir, "fleet", "ws", "Again?", now())
            .unwrap_err()
            .code,
        "feed_not_herdr_card"
    );
    for id in ["ask-deploy", "ws"] {
        assert!(!receipts::waiting_dir(&fleet)
            .join(format!("{id}.json"))
            .exists());
    }
    assert_eq!(
        reopen_as(dir, "fleet", "nothing", "Again?", now())
            .unwrap_err()
            .code,
        "feed_card_not_found"
    );

    // A card herdr did not post is never updated by `feed.post`, whatever it is named.
    let kg = plain(dir, "kg");
    write(&kg.join("card-x.json"), json!({"title": "the script's"}));
    assert_eq!(
        post_card(
            dir,
            "kg",
            Some("card-x"),
            json!({"title": "mine"}),
            None,
            now()
        )
        .unwrap_err()
        .code,
        "feed_not_herdr_card"
    );
}

#[test]
fn reopen_never_drops_the_only_record_of_a_round() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let agents = plain(dir, "agents");
    let t = now() - secs(DAY);
    // Never answered and expired: its question is all there is of it.
    let mut expiring = question("Before noon?", None);
    expiring["expires"] = json!(stamp(t + secs(60)));
    let id = ask_with_mode(dir, "agents", expiring, None, t, true).unwrap();
    let waiting = receipts::waiting_dir(&agents).join(format!("{id}.json"));
    let before = std::fs::read(&waiting).unwrap();
    assert_eq!(
        reopen_as(dir, "agents", &id, "Now?", now())
            .unwrap_err()
            .code,
        "feed_round_unanswered"
    );
    assert_eq!(std::fs::read(&waiting).unwrap(), before);

    // An answer under the id this herdr can't read: the new round could not be answered.
    let id = ask_with_mode(dir, "agents", question("Rotate?", None), None, t, true).unwrap();
    answer(dir, "agents", &id, t + secs(10));
    std::fs::write(
        receipts::store(&agents).join(format!("{}-00000000000000cc@{id}.json", t.unix_timestamp())),
        b"{\"v\":9}",
    )
    .unwrap();
    assert_eq!(
        reopen_as(dir, "agents", &id, "Again?", now())
            .unwrap_err()
            .code,
        "feed_answer_unreadable"
    );
    assert!(!receipts::waiting_dir(&agents)
        .join(format!("{id}.json"))
        .exists());
    // A question that is past already is refused before anything is written.
    let id = ask_with_mode(dir, "agents", question("Ship?", None), None, t, true).unwrap();
    answer(dir, "agents", &id, t + secs(10));
    let mut past = question("Ship now?", None);
    past["expires"] = json!(stamp(now() - secs(60)));
    assert_eq!(
        reopen_card(dir, "agents", &id, past, None, None, now())
            .unwrap_err()
            .code,
        "invalid_params"
    );
}

#[test]
fn two_reopens_at_once_ask_one_new_round() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    plain(dir, "agents");
    let t = now() - secs(60);
    let id = ask_with_mode(dir, "agents", question("Rotate?", None), None, t, true).unwrap();
    answer(dir, "agents", &id, t);
    let results: Vec<Result<work::Reopened, ErrorBody>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..4)
            .map(|n| {
                let id = id.clone();
                scope.spawn(move || reopen_as(dir, "agents", &id, &format!("Now {n}?"), now()))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| handle.join().unwrap())
            .collect()
    });
    let asked: Vec<&work::Reopened> = results
        .iter()
        .filter_map(|result| result.as_ref().ok())
        .collect();
    assert_eq!(asked.len(), 1, "{results:?}");
    assert!(results
        .iter()
        .filter_map(|result| result.as_ref().err())
        .all(|refused| refused.code == "feed_round_open"));
    let waiting = receipts::waiting_dir(&dir.join("agents")).join(format!("{id}.json"));
    let written: serde_json::Value =
        serde_json::from_slice(&std::fs::read(waiting).unwrap()).unwrap();
    assert_eq!(written["receipt_generation"], asked[0].generation.as_str());
}

#[test]
fn a_leftover_answered_question_gives_way_to_the_round_asked_again() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let agents = plain(dir, "agents");
    let t = now() - secs(60);
    let id = ask_with_mode(dir, "agents", question("Rotate?", None), None, t, true).unwrap();
    let question_path = receipts::waiting_dir(&agents).join(format!("{id}.json"));
    let asked = std::fs::read(&question_path).unwrap();
    answer(dir, "agents", &id, t);
    // A server that died after the answer left the question behind.
    std::fs::write(&question_path, asked).unwrap();
    let again = reopen_as(dir, "agents", &id, "Rotate the other key?", t + secs(10)).unwrap();
    let cards = list(dir, t + secs(10));
    let head = find(&cards, "agents", &id);
    assert_eq!(
        head.question
            .as_ref()
            .map(|question| question.generation.as_str()),
        Some(again.generation.as_str())
    );
    let answered = answer(dir, "agents", &id, t + secs(20));
    assert_eq!(
        receipts::lookup(dir, "agents", &id, Some(&again.generation)).unwrap()["answer"],
        answered.as_str()
    );
}

#[test]
fn a_legacy_answer_is_written_as_before_with_its_exact_moment() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("q.json"), question("Add?", Some("g1")));
    let at = now() - secs(60) + Duration::from_millis(250);
    let first = answer(dir, "kg", "q", at);
    let reply_path = kg.join(format!("q{REPLY_SUFFIX}"));
    let reply: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&reply_path).unwrap()).unwrap();
    assert_eq!(reply["at"], stamp(at).as_str(), "whole seconds, as before");
    assert_eq!(
        reply["at_ns"].as_i64().map(i128::from),
        Some(at.unix_timestamp_nanos())
    );
    assert_eq!(reply["answer"], first.as_str());
    assert!(reply.get("receipt_generation").is_none());

    // A publisher asking again beside the old reply: the reply still answers the card, as
    // before, and nothing of it is removed.
    write(
        &kg.join("q.json"),
        question("Add the other one?", Some("g2")),
    );
    assert!(find(&list(dir, now()), "kg", "q").reply.is_some());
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
    assert_eq!(refused.code, "feed_already_answered");
    assert_eq!(std::fs::read(&reply_path).unwrap(), replied);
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
fn rounds_and_steps_in_one_second_keep_their_order() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let t = now();
    // Managed answers in one second: by their sequence, not their random tokens.
    let fleet = managed(dir, "fleet");
    for generation in ["g1", "g2", "g3"] {
        write(&fleet.join("q.json"), question("Ship?", Some(generation)));
        answer(dir, "fleet", "q", t);
    }
    let generations = |thread: &FeedThread| -> Vec<Option<String>> {
        thread
            .rounds
            .iter()
            .map(|round| round.generation.clone())
            .collect()
    };
    let thread = thread_of(dir, "fleet", "q", t).unwrap();
    assert_eq!(
        generations(&thread),
        [Some("g1".into()), Some("g2".into()), Some("g3".into())]
    );

    // Legacy answers in one second: by the moment each was given.
    let kg = plain(dir, "kg");
    for (n, generation) in ["g1", "g2", "g3", "g4"].into_iter().enumerate() {
        write(&kg.join("q.json"), question("Add?", Some(generation)));
        answer(
            dir,
            "kg",
            "q",
            t + Duration::from_millis(100 + 200 * n as u64),
        );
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

    // Answered, a step, asked again and answered, in one second: each when it happened,
    // the step asking again before the question it asked.
    plain(dir, "agents");
    let id = ask_with_mode(dir, "agents", question("Merge?", None), None, t, true).unwrap();
    answer(dir, "agents", &id, t + Duration::from_millis(100));
    let mut note = step(&format!("agents/{id}"), "note", "CI is red");
    note.at = Some(exact(t + Duration::from_millis(200)));
    trace_step(dir, &note, t + secs(1)).unwrap();
    let second = reopen_as(
        dir,
        "agents",
        &id,
        "Merge now?",
        t + Duration::from_millis(300),
    )
    .unwrap();
    answer(dir, "agents", &id, t + Duration::from_millis(400));
    let thread = thread_of(dir, "agents", &id, t + secs(1)).unwrap();
    assert_eq!(
        generations(&thread),
        [Some(id.clone()), Some(second.generation.clone())]
    );
    assert_eq!(
        kinds(&thread),
        ["asked", "answered", "note", "reopened", "asked", "answered"]
    );
    // A step with no round of its own stays where it happened.
    assert_eq!(thread.events[2].round, Some(1));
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
    age(&trace::path(&fleet, "q"), secs(40 * DAY));
    super::super::prune_traces(dir, now());
    assert!(trace::path(&fleet, "q").exists());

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
    assert!(kept_answers(&kg, "b").is_empty());
    // One staged and never published is no answer.
    write(&state.join(format!("{token}@c.json")), question("x", None));
    assert!(kept_answers(&kg, "c").is_empty());
}

#[test]
fn a_timeline_never_grows_past_its_byte_cap() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = plain(dir, "kg");
    write(&kg.join("note.json"), json!({"title": "Busy"}));
    trace_step(dir, &step("kg/note", "note", "first"), now()).unwrap();
    let file = trace::path(&kg, "note");
    let mut text = std::fs::read_to_string(&file).unwrap();
    let target = trace::MAX_BYTES as usize - 100;
    while text.len() + 1001 < target {
        text.push_str(&"x".repeat(1000));
        text.push('\n');
    }
    text.push_str(&"x".repeat(target - text.len() - 1));
    text.push('\n');
    assert_eq!(text.len(), target);
    std::fs::write(&file, &text).unwrap();
    assert_eq!(
        trace_step(dir, &step("kg/note", "note", &"y".repeat(500)), now())
            .unwrap_err()
            .code,
        "feed_trace_full"
    );
    assert!(std::fs::metadata(&file).unwrap().len() <= trace::MAX_BYTES);
}
fn follow_up(
    dir: &Path,
    source: &str,
    id: &str,
    text: &str,
    at: OffsetDateTime,
) -> Result<FollowedUp, ErrorBody> {
    followup(
        dir,
        &FeedFollowupParams {
            source: source.into(),
            id: id.into(),
            text: text.into(),
            generation: None,
        },
        HANDLER_TIMEOUT,
        at,
    )
}

/// An `on-reply` that appends what it is given to `woke.log` beside it.
#[cfg(unix)]
fn logging_hook(source: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let hook = source.join("on-reply");
    std::fs::write(&hook, "#!/bin/sh\ncat >> woke.log\necho >> woke.log\n").unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn the_owner_follows_up_on_any_card_as_often_as_they_like() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let t = now() - secs(600);
    write(&fleet.join("ws.json"), question("Ship?", Some("g1")));
    let token = answer(dir, "fleet", "ws", t);
    #[cfg(unix)]
    logging_hook(&fleet);
    record_receipt(
        dir,
        "fleet/ws",
        &token,
        FeedReceiptStatus::Done,
        "shipped",
        "w1",
        t + secs(10),
    )
    .unwrap();
    assert_eq!(
        summary(find(
            &list(dir, t + secs(20)),
            "fleet",
            &format!("ws/{token}")
        ))
        .bucket,
        FeedBucket::Settled
    );

    // Settled, and followed up twice in one second: neither is refused or replaces anything.
    let first = follow_up(dir, "fleet", "ws", "also bump the version", t + secs(60)).unwrap();
    let second = follow_up(dir, "fleet", "ws/anything", "and tell growth", t + secs(60)).unwrap();
    assert_eq!(second.id, "ws");
    assert_ne!(first.answer, second.answer);
    assert!(first.generation.starts_with("followup-"));
    let cards = list(dir, t + secs(70));
    let listed = find(&cards, "fleet", &format!("ws/{}", first.answer));
    assert_eq!(listed.state, FeedState::AnsweredWaiting);
    assert_eq!(
        summary(listed).bucket,
        FeedBucket::Moving,
        "the asker is on it"
    );
    assert_eq!(
        find(&cards, "fleet", &format!("ws/{token}")).state,
        FeedState::Done
    );
    let thread = thread_of(dir, "fleet", "ws", t + secs(70)).unwrap();
    assert_eq!(thread.rounds.len(), 1);
    let followed: Vec<Option<&str>> = thread
        .followups
        .iter()
        .map(|followup| followup.answer.as_deref())
        .collect();
    assert_eq!(
        followed,
        [Some(first.answer.as_str()), Some(second.answer.as_str())]
    );
    assert_eq!(
        kinds(&thread),
        ["asked", "answered", "receipt", "followup", "followup"]
    );
    assert_eq!(thread.events[3].text, "also bump the version");
    assert_eq!(thread.events[3].meta["state"], "answered_waiting");

    // The publisher reads a follow-up as it reads an answer, and receipts it.
    let reply = receipts::lookup(dir, "fleet", "ws", Some(&first.generation)).unwrap();
    assert_eq!(reply["followup"], true);
    assert_eq!(reply["follows"], "g1");
    assert_eq!(reply["text"], "also bump the version");
    assert_eq!(reply["answer"], first.answer.as_str());
    #[cfg(unix)]
    {
        let woke = std::fs::read_to_string(fleet.join("woke.log")).unwrap();
        assert!(woke.contains("also bump the version") && woke.contains("and tell growth"));
    }
    for followed in [&first, &second] {
        record_receipt(
            dir,
            "fleet/ws",
            &followed.answer,
            FeedReceiptStatus::Done,
            "done",
            "w1",
            t + secs(80),
        )
        .unwrap();
    }
    let thread = thread_of(dir, "fleet", "ws", t + secs(90)).unwrap();
    assert_eq!(thread.bucket, FeedBucket::Settled);
    assert_eq!(thread.followups[1].state, FeedState::Done);

    // An open question takes a follow-up too, and stays open.
    write(
        &fleet.join("ws.json"),
        question("Ship the fix?", Some("g2")),
    );
    follow_up(dir, "fleet", "ws", "the fix is in PR 37", t + secs(100)).unwrap();
    let cards = list(dir, t + secs(100));
    assert_eq!(find(&cards, "fleet", "ws").state, FeedState::Unanswered);
    assert_eq!(
        summary(find(&cards, "fleet", "ws")).bucket,
        FeedBucket::NeedsYou
    );

    let refused = |id: &str, text: &str| follow_up(dir, "fleet", id, text, now()).unwrap_err().code;
    assert_eq!(refused("ws", "  "), "invalid_params");
    assert_eq!(refused("ws", &"x".repeat(9 * 1024)), "invalid_params");
    assert_eq!(refused("nothing", "hello"), "feed_card_not_found");
    assert_eq!(refused("../x", "hello"), "invalid_params");
}

#[test]
fn a_follow_up_goes_to_the_asking_pane_and_never_wakes_a_plain_sources_hook() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let agents = plain(dir, "agents");
    #[cfg(unix)]
    logging_hook(&agents);
    let t = now() - secs(600);
    // A plain source's hook was written for its cards' choices: a follow-up is no choice.
    write(
        &agents.join("digest.json"),
        json!({"title": "Weekly digest"}),
    );
    let kept = follow_up(dir, "agents", "digest", "drop the Meta section", t).unwrap();
    assert!(kept.output.is_none());
    assert!(!agents.join("woke.log").exists());
    let listed = find(&list(dir, t), "agents", &format!("digest/{}", kept.answer)).clone();
    assert_eq!(listed.state, FeedState::AnsweredWaiting);

    // A card a pane asked the old way: the follow-up is delivered to that pane, and how that
    // went is its receipt (here the pane can't be reached).
    std::fs::remove_file(agents.join("on-reply")).ok();
    let asker = json!({"session": "nowhere", "pane_id": "w9:p9", "agent": "w9"});
    let id = ask(dir, "agents", question("Merge?", None), Some(asker), t).unwrap();
    let sent = follow_up(dir, "agents", &id, "wait for CI", t + secs(10)).unwrap();
    assert!(sent
        .output
        .as_deref()
        .unwrap()
        .starts_with("Not delivered: w9"));
    let cards = list(dir, t + secs(10));
    let listed = find(&cards, "agents", &format!("{id}/{}", sent.answer));
    assert_eq!(listed.state, FeedState::Failed);
    assert_eq!(listed.receipt.as_ref().unwrap().by, "herdr");
    assert_eq!(
        summary(listed).bucket,
        FeedBucket::NeedsYou,
        "its question is still open"
    );
}
