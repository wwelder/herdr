use std::cell::Cell;
use std::path::{Path, PathBuf};

use time::OffsetDateTime;

use super::super::{act, list, pending_count, HANDLER_TIMEOUT, REPLY_SUFFIX};
use super::*;
use crate::api::schema::{FeedActParams, FeedState};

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

const CARD: &str =
    r#"{"title":"Ship?","receipt_generation":"g1","actions":[{"id":"yes","label":"Yes"}]}"#;

/// A source in receipt mode with card `q`.
fn managed(dir: &Path, name: &str) -> PathBuf {
    let source = dir.join(name);
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join(".receipt-mode"), b"").unwrap();
    std::fs::write(source.join("q.json"), CARD).unwrap();
    source
}

/// A source answered the old way, with card `q`.
fn legacy(dir: &Path, name: &str) -> PathBuf {
    let source = dir.join(name);
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("q.json"),
        r#"{"title":"Ship?","actions":[{"id":"yes","label":"Yes"}]}"#,
    )
    .unwrap();
    source
}

/// Where `source` keeps its messages.
fn store_of(source: &Path) -> PathBuf {
    source.join(STATE_DIR).join(STORE)
}

/// Entry `name` of `source`'s store.
fn kept(source: &Path, name: &str) -> PathBuf {
    store_of(source).join(name)
}

fn params(source: &str, id: &str, text: &str) -> FeedDiscussParams {
    FeedDiscussParams {
        source: source.to_owned(),
        id: id.to_owned(),
        text: text.to_owned(),
        generation: None,
    }
}

fn send(
    dir: &Path,
    params: &FeedDiscussParams,
    at: OffsetDateTime,
) -> Result<(FeedMessage, Option<String>), ErrorBody> {
    discuss(dir, params, HANDLER_TIMEOUT, &|| at)
}

fn say(dir: &Path, source: &str, id: &str, text: &str, at: OffsetDateTime) -> FeedMessage {
    send(dir, &params(source, id, text), at).unwrap().0
}

fn refused(dir: &Path, params: &FeedDiscussParams) -> String {
    send(dir, params, now()).unwrap_err().code
}

fn tick_at(dir: &Path, at: OffsetDateTime) {
    tick(dir, &|| at);
}

fn answer(dir: &Path, source: &str, generation: Option<&str>, at: OffsetDateTime) {
    act(
        dir,
        &FeedActParams {
            source: source.to_owned(),
            id: "q".to_owned(),
            generation: generation.map(str::to_owned),
            action: Some("yes".to_owned()),
            text: None,
        },
        HANDLER_TIMEOUT,
        at,
    )
    .unwrap();
}

/// Every message kept in the source folders under `dir`, oldest first; none may fail to be
/// read.
fn all(dir: &Path) -> Vec<FeedMessage> {
    let sources = super::super::names(dir);
    let sources: Vec<&str> = sources
        .iter()
        .map(String::as_str)
        .filter(|name| dir.join(name).is_dir())
        .collect();
    let gathered = gather(dir, &sources, &|_, _| true);
    assert_eq!(gathered.errors, Vec::<String>::new());
    gathered.messages
}

fn texts(messages: &[FeedMessage]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message.text.as_str())
        .collect()
}

#[test]
fn a_message_answers_nothing_and_changes_no_card() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let before = list(dir, now());
    assert_eq!(pending_count(dir, now()), 1);
    let (message, output) = send(
        dir,
        &FeedDiscussParams {
            generation: Some("g1".to_owned()),
            ..params("fleet", "q", "Why staging first?")
        },
        now() + time::Duration::milliseconds(300),
    )
    .unwrap();
    assert_eq!(output, None, "no on-message: nothing ran");
    assert!(is_token(&message.message));
    // Served to the second, as every Feed time.
    assert_eq!(message.at, "2027-01-15T08:00:00Z");
    assert_eq!(
        (
            message.source.as_str(),
            message.id.as_str(),
            message.generation.as_deref()
        ),
        ("fleet", "q", Some("g1"))
    );
    assert_eq!(message.wake, None);
    // The card is as it was: still asking, still pending, never answered.
    assert_eq!(list(dir, now()), before);
    assert_eq!(list(dir, now())[0].state, FeedState::Unanswered);
    assert_eq!(pending_count(dir, now()), 1);
    assert!(!fleet.join(format!("q{REPLY_SUFFIX}")).exists());
    // Nothing to wake: no wake is kept, and the tick runs nothing.
    tick_at(dir, later(3600));
    assert!(!kept(&fleet, &wake_name(&message.message, "q")).exists());
    assert!(super::super::receipts::lookup(dir, "fleet", "q", Some("g1")).is_none());
    // It is kept and listed, and the card can still be answered.
    assert_eq!(all(dir), vec![message.clone()]);
    assert_eq!(about(dir, "fleet", "q").unwrap(), vec![message]);
    answer(dir, "fleet", Some("g1"), later(1));
    assert_eq!(list(dir, later(1))[0].state, FeedState::AnsweredWaiting);
}

#[test]
fn a_follow_up_goes_on_an_answered_card_and_on_one_whose_card_is_gone() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    say(dir, "kg", "q", "first", now());
    answer(dir, "kg", None, later(1));
    say(dir, "kg", "q", "after the answer", later(2));
    // The publisher read the answer and removed its card and reply: herdr's kept answer
    // is still the card's.
    std::fs::remove_file(kg.join("q.json")).unwrap();
    std::fs::remove_file(kg.join(format!("q{REPLY_SUFFIX}"))).unwrap();
    say(dir, "kg", "q", "and later still", later(3));
    assert_eq!(
        texts(&about(dir, "kg", "q").unwrap()),
        ["first", "after the answer", "and later still"]
    );
    for (source, id) in [("kg", "other"), ("nowhere", "q")] {
        assert_eq!(
            refused(dir, &params(source, id, "hi")),
            "feed_card_not_found",
            "{source}/{id}"
        );
    }
}

#[test]
fn what_a_message_must_be() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    legacy(dir, "kg");
    let long = "é".repeat(TEXT_MAX_CHARS + 1);
    for bad in [
        params("kg", "q", ""),
        params("kg", "q", " \n\t"),
        params("kg", "q", &long),
        params("../kg", "q", "hi"),
        params("kg", ".q", "hi"),
        params("kg", "a/q", "hi"),
        params("kg", "q.reply", "hi"),
        FeedDiscussParams {
            generation: Some("a/b".to_owned()),
            ..params("kg", "q", "hi")
        },
    ] {
        assert_eq!(refused(dir, &bad), "invalid_params", "{bad:?}");
    }
    assert!(all(dir).is_empty());
    say(dir, "kg", "q", &"é".repeat(TEXT_MAX_CHARS), now());
    assert_eq!(about(dir, "kg", "a/q").unwrap_err().code, "invalid_params");
    assert_eq!(
        about(dir, "kg", "q.reply").unwrap_err().code,
        "invalid_params"
    );
}

#[test]
fn messages_are_listed_oldest_first_by_when_they_were_sent() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    legacy(dir, "kg");
    managed(dir, "fleet");
    let sent = now() + time::Duration::milliseconds(300);
    say(
        dir,
        "kg",
        "q",
        "second",
        sent + time::Duration::milliseconds(400),
    );
    say(dir, "kg", "q", "first", sent);
    say(dir, "fleet", "q", "elsewhere", later(9));
    assert_eq!(texts(&about(dir, "kg", "q").unwrap()), ["first", "second"]);
    // Across sources too, oldest first.
    assert_eq!(texts(&all(dir)), ["first", "second", "elsewhere"]);
    // Sent within one second: served alike, to the second, and still in the order sent.
    let root = TestDir::new();
    let dir = root.0.as_path();
    legacy(dir, "kg");
    for n in (0..6).rev() {
        say(
            dir,
            "kg",
            "q",
            &n.to_string(),
            now() + time::Duration::milliseconds(n * 100),
        );
    }
    let messages = about(dir, "kg", "q").unwrap();
    assert_eq!(texts(&messages), ["0", "1", "2", "3", "4", "5"]);
    assert!(messages
        .iter()
        .all(|message| message.at == "2027-01-15T08:00:00Z"));
}

#[test]
fn a_card_takes_at_most_its_share_of_messages_and_only_its_own_count() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    std::fs::write(kg.join("other.json"), "{}").unwrap();
    let first = say(dir, "kg", "q", "0", now());
    // Named as records of `q` but not its messages: a folder, another source's record, a
    // record of another version. None is counted.
    std::fs::create_dir(kept(&kg, "1800000001-00000000000000a7@q.json")).unwrap();
    let written = std::fs::read_to_string(kept(&kg, &record_name(&first.message, "q"))).unwrap();
    for (token, field, value) in [
        (
            "1800000001-00000000000000a8",
            "source",
            serde_json::json!("fleet"),
        ),
        ("1800000001-00000000000000a9", "v", serde_json::json!(2)),
    ] {
        let mut record: serde_json::Value = serde_json::from_str(&written).unwrap();
        record["message"] = token.into();
        record[field] = value;
        std::fs::write(kept(&kg, &record_name(token, "q")), record.to_string()).unwrap();
    }
    for n in 1..MAX_PER_CARD {
        say(dir, "kg", "q", &n.to_string(), now());
    }
    assert_eq!(
        refused(dir, &params("kg", "q", "one more")),
        "feed_messages_full"
    );
    say(dir, "kg", "other", "another card has room", now());
}

#[cfg(unix)]
fn install(path: &Path, script: &str) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::write(path, script).unwrap();
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[cfg(unix)]
#[test]
fn on_message_is_woken_with_each_message_and_on_reply_never() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    install(&kg.join("on-reply"), "#!/bin/sh\ntouch replied\n");
    install(
        &kg.join("on-message"),
        "#!/bin/sh\ncat > got.json\nprintf '%s' \"$1\" > arg\necho seen\n",
    );
    let (message, output) = send(dir, &params("kg", "q", "Why?"), now()).unwrap();
    assert_eq!(output.as_deref(), Some("seen"));
    assert!(!kg.join("replied").exists(), "a message is never an answer");
    let got: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(kg.join("got.json")).unwrap()).unwrap();
    assert_eq!(got["kind"], "message");
    assert_eq!(got["source"], "kg");
    assert_eq!(got["id"], "q");
    assert_eq!(got["message"], message.message.as_str());
    assert_eq!(got["text"], "Why?");
    let arg = PathBuf::from(std::fs::read_to_string(kg.join("arg")).unwrap());
    assert_eq!(arg, kept(&kg, &record_name(&message.message, "q")));
    let wake = message.wake.unwrap();
    assert_eq!(wake.status, FeedWakeStatus::Woken);
    assert_eq!((wake.attempts, wake.detail.as_deref()), (1, Some("seen")));
    // Woken once: the tick leaves it alone.
    std::fs::remove_file(kg.join("got.json")).unwrap();
    tick_at(dir, later(3600));
    assert!(!kg.join("got.json").exists());
}

#[cfg(unix)]
#[test]
fn a_failed_wake_is_tried_again_until_it_works_and_given_up_after_a_day() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    install(&kg.join("on-message"), "#!/bin/sh\necho busy >&2\nexit 1\n");
    let (message, output) = send(dir, &params("kg", "q", "hi"), now()).unwrap();
    assert!(output.is_some_and(|output| output.contains("on-message failed")));
    let wake = |dir: &Path| about(dir, "kg", "q").unwrap()[0].wake.clone().unwrap();
    assert_eq!(message.wake.unwrap().attempts, 1);
    tick_at(dir, later(30));
    assert_eq!(wake(dir).attempts, 1, "not due yet");
    tick_at(dir, later(61));
    assert_eq!(
        (wake(dir).status, wake(dir).attempts),
        (FeedWakeStatus::Pending, 2)
    );
    install(&kg.join("on-message"), "#!/bin/sh\necho ok\n");
    tick_at(dir, later(61 + 121));
    assert_eq!(
        (wake(dir).status, wake(dir).attempts),
        (FeedWakeStatus::Woken, 3)
    );
    // After a day it is given up without running the program again, whatever it would do.
    let give_up = super::super::receipts::WAKE_GIVE_UP_SECS;
    install(&kg.join("on-message"), "#!/bin/sh\nexit 1\n");
    std::fs::remove_dir_all(store_of(&kg)).unwrap();
    say(dir, "kg", "q", "again", now());
    install(&kg.join("on-message"), "#!/bin/sh\ntouch ran\n");
    tick_at(dir, later(give_up + 1));
    assert_eq!(
        (wake(dir).status, wake(dir).attempts),
        (FeedWakeStatus::Failed, 1)
    );
    tick_at(dir, later(give_up + 4000));
    assert_eq!(wake(dir).attempts, 1, "a failed wake is not tried again");
    assert!(!kg.join("ran").exists());
    // The first wake runs however late: a message whose server stopped before its first
    // attempt began is woken once when a server runs again.
    let token = about(dir, "kg", "q").unwrap()[0].message.clone();
    std::fs::write(
        kept(&kg, &wake_name(&token, "q")),
        serde_json::to_vec(&super::super::receipts::first_wake(now())).unwrap(),
    )
    .unwrap();
    tick_at(dir, later(3 * give_up));
    assert!(kg.join("ran").exists());
    assert_eq!(
        (wake(dir).status, wake(dir).attempts),
        (FeedWakeStatus::Woken, 1)
    );
}

#[cfg(unix)]
#[test]
fn each_wake_reads_the_clock_when_it_is_decided() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    install(&kg.join("on-message"), "#!/bin/sh\nexit 1\n");
    say(dir, "kg", "q", "one", now());
    say(dir, "kg", "q", "two", now());
    // Both failed once and are due again. The first program run lasts until past the day:
    // the second message is decided then, and given up without running.
    install(
        &kg.join("on-message"),
        "#!/bin/sh\nbasename \"$1\" >> ran.log\nexit 1\n",
    );
    let calls = Cell::new(0_u32);
    let clock = || {
        calls.set(calls.get() + 1);
        if kg.join("ran.log").exists() {
            later(super::super::receipts::WAKE_GIVE_UP_SECS + 1)
        } else {
            later(120)
        }
    };
    tick(dir, &clock);
    let ran = std::fs::read_to_string(kg.join("ran.log")).unwrap();
    assert_eq!(ran.lines().count(), 1, "{ran}");
    assert!(calls.get() >= 2);
    let wakes: Vec<FeedWakeStatus> = about(dir, "kg", "q")
        .unwrap()
        .into_iter()
        .map(|message| message.wake.unwrap().status)
        .collect();
    assert!(wakes.contains(&FeedWakeStatus::Failed), "{wakes:?}");
}

#[test]
fn messages_go_once_they_are_old_and_herdr_no_longer_knows_their_card() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "kept a while", now());
    // Another card's kept answer, whose name ends as `q`'s would, keeps nothing of `q`.
    std::fs::write(
        kg.join(STATE_DIR)
            .join("1800000000-00000000000000ab@team@q.json"),
        "{}",
    )
    .unwrap();
    let month = KEEP_SECS + 60;
    tick_at(dir, later(month));
    assert_eq!(all(dir).len(), 1, "its card is still there");
    std::fs::remove_file(kg.join("q.json")).unwrap();
    tick_at(dir, later(KEEP_SECS - 60));
    assert_eq!(all(dir).len(), 1, "not old enough yet");
    tick_at(dir, later(month));
    assert!(all(dir).is_empty());
    assert!(!kept(&kg, &record_name(&message.message, "q")).exists());
    assert!(!kept(&kg, &lock_name(&message.message, "q")).exists());
    // A receipt's snapshot of the card is herdr knowing it.
    std::fs::write(kg.join("q.json"), "{}").unwrap();
    let message = say(dir, "kg", "q", "kept by its snapshot", now());
    std::fs::remove_file(kg.join("q.json")).unwrap();
    let snapshots = super::super::receipts::store(&kg).join(super::super::receipts::CARDS);
    std::fs::create_dir_all(snapshots.join("1800000000-00000000000000ab@q")).unwrap();
    tick_at(dir, later(month));
    assert_eq!(texts(&all(dir)), ["kept by its snapshot"]);
    std::fs::remove_dir_all(snapshots).unwrap();
    tick_at(dir, later(month));
    assert!(!kept(&kg, &record_name(&message.message, "q")).exists());
}

#[cfg(unix)]
#[test]
fn a_message_is_not_removed_before_its_first_wake_runs() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    // Sent while its source had an on-message, before any server woke it.
    install(&kg.join("on-message"), "#!/bin/sh\nexit 1\n");
    let message = say(dir, "kg", "q", "never woken", now());
    std::fs::write(
        kept(&kg, &wake_name(&message.message, "q")),
        serde_json::to_vec(&super::super::receipts::first_wake(now())).unwrap(),
    )
    .unwrap();
    std::fs::remove_file(kg.join("q.json")).unwrap();
    install(&kg.join("on-message"), "#!/bin/sh\ntouch ran\n");
    let month = later(KEEP_SECS + 60);
    tick_at(dir, month);
    assert!(kg.join("ran").exists(), "woken first");
    assert_eq!(
        all(dir)[0].wake.as_ref().map(|wake| wake.status),
        Some(FeedWakeStatus::Woken)
    );
    tick_at(dir, month);
    assert!(all(dir).is_empty(), "then removed");
}

#[test]
fn a_record_herdr_did_not_write_is_neither_listed_nor_removed() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "mine", now());
    // Another card's name, another token, a bad version, too large: none is a message of
    // `q`.
    let written = std::fs::read_to_string(kept(&kg, &record_name(&message.message, "q"))).unwrap();
    std::fs::write(kept(&kg, &record_name(&message.message, "other")), &written).unwrap();
    let as_token = |token: &str, change: &dyn Fn(&mut serde_json::Value)| {
        let mut record: serde_json::Value = serde_json::from_str(&written).unwrap();
        record["message"] = token.into();
        change(&mut record);
        std::fs::write(kept(&kg, &record_name(token, "q")), record.to_string()).unwrap();
    };
    as_token("1800000001-00000000000000a1", &|record| {
        record["v"] = 2.into()
    });
    as_token("1800000001-00000000000000a2", &|record| {
        record["text"] = "x".repeat(RECORD_MAX_BYTES as usize).into()
    });
    as_token("1800000001-00000000000000a6", &|record| {
        record["source"] = "fleet".into()
    });
    // A folder named as a record is not a message.
    std::fs::create_dir(kept(&kg, "1800000001-00000000000000a7@q.json")).unwrap();
    as_token("1800000001-00000000000000a3", &|record| {
        record["text"] = "another token's".into()
    });
    std::fs::write(kept(&kg, "1800000001-00000000000000a4@q.json"), &written).unwrap();
    std::fs::write(kept(&kg, "not-a-token@q.json"), &written).unwrap();
    assert_eq!(texts(&all(dir)), ["mine", "another token's"]);
    std::fs::remove_file(kept(&kg, "1800000001-00000000000000a3@q.json")).unwrap();
    #[cfg(unix)]
    {
        // A link to a record is not one.
        let token = "1800000001-00000000000000a5";
        let elsewhere = dir.join("record.json");
        let mut record: serde_json::Value = serde_json::from_str(&written).unwrap();
        record["message"] = token.into();
        std::fs::write(&elsewhere, record.to_string()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, kept(&kg, &record_name(token, "q"))).unwrap();
    }
    assert_eq!(texts(&all(dir)), ["mine"]);
    // Old, with the card gone: herdr's own message goes, and nothing it didn't write.
    std::fs::remove_file(kg.join("q.json")).unwrap();
    tick_at(dir, later(KEEP_SECS + 60));
    assert!(all(dir).is_empty());
    for left in [
        "1800000001-00000000000000a1@q.json",
        "1800000001-00000000000000a6@q.json",
        "1800000001-00000000000000a4@q.json",
    ] {
        assert!(kept(&kg, left).exists(), "{left}");
    }
}

#[test]
fn only_the_listed_cards_messages_are_listed() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    std::fs::write(kg.join("r.json"), "{}").unwrap();
    managed(dir, "fleet");
    say(dir, "kg", "q", "about q", now());
    say(dir, "kg", "r", "about r", later(1));
    say(dir, "fleet", "q", "about fleet's q", later(2));
    let cards = list(dir, now());
    let (messages, error) = listed(dir, &cards);
    assert_eq!(error, None);
    assert_eq!(texts(&messages), ["about q", "about r", "about fleet's q"]);
    // A card not listed (past the cap, or another source's) brings no messages; an entry of
    // the card's thread (`q/<answer>`) brings its card's.
    let mut only = cards
        .into_iter()
        .find(|card| card.source == "kg" && card.id == "q")
        .unwrap();
    only.id = "q/1800000000-00000000000000ab".to_owned();
    assert_eq!(texts(&listed(dir, &[only]).0), ["about q"]);
}

#[test]
fn what_a_discuss_cut_short_left_is_swept() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "kept", now());
    std::fs::write(kept(&kg, &wake_name(&message.message, "q")), "{}").unwrap();
    let cut = "1800000001-00000000000000cd";
    std::fs::write(kept(&kg, &wake_name(cut, "q")), "{}").unwrap();
    std::fs::write(kept(&kg, &lock_name(cut, "q")), "").unwrap();
    // Temp files of writes that never finished.
    let temps = [
        format!(".{cut}@q.json.4242.tmp"),
        format!(".{}@q.wake.4242.tmp", message.message),
    ];
    for temp in &temps {
        std::fs::write(kept(&kg, temp), "{").unwrap();
    }
    // Not herdr's: left alone, folders named like its entries too.
    let files = ["notes.txt", ".notes.4242.tmp"];
    let folders = [
        "x@q",
        "2026-12@notes",
        "1-@notes",
        "1800000001-00000000000000ce@q.lock",
        "1800000001-00000000000000cf@q",
    ];
    for name in files {
        std::fs::write(kept(&kg, name), "mine").unwrap();
    }
    for name in folders {
        std::fs::create_dir(kept(&kg, name)).unwrap();
    }
    tick_at(dir, now());
    for temp in &temps {
        assert!(!kept(&kg, temp).exists(), "{temp}");
    }
    assert!(!kept(&kg, &wake_name(cut, "q")).exists());
    assert!(!kept(&kg, &lock_name(cut, "q")).exists());
    for name in files.iter().chain(&folders) {
        assert!(kept(&kg, name).exists(), "{name}");
    }
    assert!(kept(&kg, &wake_name(&message.message, "q")).exists());
    assert_eq!(texts(&all(dir)), ["kept"]);
}

#[test]
fn a_source_or_card_is_found_by_its_exact_name_and_a_lookup_that_fails_is_said() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    // Named otherwise only by case: not this source's card, wherever case is ignored too.
    for (source, id) in [("KG", "q"), ("kg", "Q")] {
        assert_eq!(
            refused(dir, &params(source, id, "hi")),
            "feed_card_not_found",
            "{source}/{id}"
        );
    }
    std::fs::remove_file(kg.join("q.json")).unwrap();
    // Another card's kept answer, a name that is no token, a card's reply, a folder named
    // as a card: not card `q`.
    std::fs::create_dir_all(kg.join(STATE_DIR)).unwrap();
    std::fs::write(
        kg.join(STATE_DIR)
            .join("1800000000-00000000000000ab@team@q.json"),
        "{}",
    )
    .unwrap();
    std::fs::write(kg.join(STATE_DIR).join("2026-12@q.json"), "{}").unwrap();
    std::fs::write(kg.join("q.reply.json"), "{}").unwrap();
    std::fs::create_dir(kg.join("q.json")).unwrap();
    assert_eq!(
        refused(dir, &params("kg", "q", "hi")),
        "feed_card_not_found"
    );
    // Its own kept answer is.
    std::fs::write(
        kg.join(STATE_DIR)
            .join("1800000000-00000000000000ab@q.json"),
        "{}",
    )
    .unwrap();
    say(dir, "kg", "q", "found", now());
    // A `.herdr` that is a file holds no record of it.
    let plain = legacy(dir, "plain");
    std::fs::remove_file(plain.join("q.json")).unwrap();
    std::fs::write(plain.join(STATE_DIR), "not a folder").unwrap();
    assert_eq!(
        refused(dir, &params("plain", "q", "hi")),
        "feed_card_not_found"
    );
    // A lookup that fails is not "no card".
    #[cfg(unix)]
    {
        let broken = legacy(dir, "broken");
        std::fs::remove_file(broken.join("q.json")).unwrap();
        std::os::unix::fs::symlink(root.0.join("elsewhere"), broken.join(STATE_DIR)).unwrap();
        assert_eq!(
            refused(dir, &params("broken", "q", "hi")),
            "feed_read_failed"
        );
    }
}

#[test]
fn a_token_is_exactly_what_herdr_mints() {
    assert!(is_token(&super::super::answer_id(now())));
    assert!(is_token("1800000000-00000000000000ab"));
    assert!(is_token("0-0123456789abcdef"));
    for bad in [
        "2026-12",
        "1-",
        "-1-0123456789abcdef",
        "01-0123456789abcdef",
        "1-0123456789ABCDEF",
        "1-0123456789abcde",
        "1-0123456789abcdef0",
        "1-0123456789abcdeg",
        "99999999999999999999-0123456789abcdef",
        "1@-0123456789abcdef",
        "",
    ] {
        assert!(!is_token(bad), "{bad}");
    }
}

#[cfg(unix)]
#[test]
fn a_linked_herdr_or_store_is_neither_written_read_nor_swept() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    // A linked `.herdr` gets no store made in it.
    let linked = legacy(dir, "linked");
    let elsewhere = root.0.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, linked.join(STATE_DIR)).unwrap();
    assert_eq!(
        refused(dir, &params("linked", "q", "hi")),
        "feed_write_failed"
    );
    assert!(!elsewhere.join(STORE).exists());
    // The store moved elsewhere and linked back: not used, and said.
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "kept", now());
    let moved = root.0.join("moved");
    std::fs::rename(store_of(&kg), &moved).unwrap();
    std::os::unix::fs::symlink(&moved, store_of(&kg)).unwrap();
    assert_eq!(refused(dir, &params("kg", "q", "hi")), "feed_write_failed");
    assert_eq!(about(dir, "kg", "q").unwrap_err().code, "feed_read_failed");
    let (messages, error) = listed(dir, &list(dir, now()));
    assert!(messages.is_empty());
    assert!(error.is_some_and(|error| error.contains("kg")));
    std::fs::remove_file(kg.join("q.json")).unwrap();
    tick_at(dir, later(KEEP_SECS + 60));
    assert!(moved.join(record_name(&message.message, "q")).exists());
}

#[cfg(unix)]
#[test]
fn a_store_moved_while_on_message_runs_redirects_nothing() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let decoy = root.0.join("decoy");
    std::fs::create_dir(&decoy).unwrap();
    // The program moves the store away and links a decoy in its place.
    install(
        &kg.join("on-message"),
        &format!(
            "#!/bin/sh\nmv .herdr/messages moved && ln -s '{}' .herdr/messages\necho done\n",
            decoy.display()
        ),
    );
    let (message, output) = send(dir, &params("kg", "q", "hi"), now()).unwrap();
    assert_eq!(output.as_deref(), Some("done"));
    // How the wake went is written in the store herdr opened, wherever it is now.
    let wake: FeedWake = serde_json::from_slice(
        &std::fs::read(kg.join("moved").join(wake_name(&message.message, "q"))).unwrap(),
    )
    .unwrap();
    assert_eq!(wake.status, FeedWakeStatus::Woken);
    assert_eq!(
        message.wake.map(|wake| wake.status),
        Some(FeedWakeStatus::Woken)
    );
    assert_eq!(std::fs::read_dir(&decoy).unwrap().count(), 0);
}

#[cfg(unix)]
#[test]
fn nothing_is_made_read_or_locked_through_a_link_or_a_fifo() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    // A linked store lock is not followed.
    let kg = legacy(dir, "kg");
    say(dir, "kg", "q", "first", now());
    let target = root.0.join("lock-target");
    std::fs::remove_file(kept(&kg, STORE_LOCK)).unwrap();
    std::os::unix::fs::symlink(&target, kept(&kg, STORE_LOCK)).unwrap();
    assert_eq!(refused(dir, &params("kg", "q", "hi")), "feed_write_failed");
    assert!(!target.exists());
    std::fs::remove_file(kept(&kg, STORE_LOCK)).unwrap();
    // A FIFO or a link where a wake is kept is not waited on or read: listing goes on.
    install(&kg.join("on-message"), "#!/bin/sh\necho ok\n");
    let (message, _) = send(dir, &params("kg", "q", "woken"), now()).unwrap();
    let wake = kept(&kg, &wake_name(&message.message, "q"));
    std::fs::remove_file(&wake).unwrap();
    let made = std::process::Command::new("mkfifo")
        .arg(&wake)
        .status()
        .unwrap();
    assert!(made.success());
    let (done, listed) = std::sync::mpsc::channel();
    let feeds = dir.to_path_buf();
    std::thread::spawn(move || {
        let _ = done.send(about(&feeds, "kg", "q").unwrap());
    });
    let messages = listed
        .recv_timeout(std::time::Duration::from_secs(10))
        .expect("listing waited on a FIFO");
    let shown = messages.iter().find(|shown| shown.text == "woken").unwrap();
    assert_eq!(
        shown.wake.as_ref().and_then(|wake| wake.detail.as_deref()),
        Some("the wake record can't be read")
    );
    std::fs::remove_file(&wake).unwrap();
    let written = root.0.join("wake.json");
    std::fs::write(&written, r#"{"status":"woken","attempts":7}"#).unwrap();
    std::os::unix::fs::symlink(&written, &wake).unwrap();
    let shown = about(dir, "kg", "q").unwrap();
    let shown = shown.iter().find(|shown| shown.text == "woken").unwrap();
    assert_eq!(shown.wake.as_ref().map(|wake| wake.attempts), Some(0));
}

/// Sets a folder's or file's mode while it lives, then makes it the owner's again.
#[cfg(unix)]
struct Mode<'a>(&'a Path, u32);

#[cfg(unix)]
impl<'a> Mode<'a> {
    fn set(path: &'a Path, mode: u32) -> Self {
        Self::chmod(path, mode);
        Self(path, 0o700)
    }

    fn set_file(path: &'a Path, mode: u32) -> Self {
        Self::chmod(path, mode);
        Self(path, 0o600)
    }

    fn chmod(path: &Path, mode: u32) {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    }
}

#[cfg(unix)]
impl Drop for Mode<'_> {
    fn drop(&mut self) {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(self.0, std::fs::Permissions::from_mode(self.1));
    }
}

#[cfg(unix)]
#[test]
fn a_store_that_cant_be_read_is_said_and_takes_no_message() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    say(dir, "kg", "q", "kept", now());
    let store = store_of(&kg);
    let _mode = Mode::set(&store, 0o000);
    if std::fs::read_dir(&store).is_ok() {
        return; // Root reads it anyway.
    }
    assert_eq!(about(dir, "kg", "q").unwrap_err().code, "feed_read_failed");
    let (messages, error) = listed(dir, &list(dir, now()));
    assert!(messages.is_empty());
    assert!(error.is_some());
    assert!(send(dir, &params("kg", "q", "hi"), now()).is_err());
}

#[cfg(unix)]
#[test]
fn a_message_whose_record_cant_be_removed_keeps_its_wake() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    install(&kg.join("on-message"), "#!/bin/sh\necho ok\n");
    let message = say(dir, "kg", "q", "kept", now());
    std::fs::remove_file(kg.join("q.json")).unwrap();
    let store = store_of(&kg);
    {
        let _mode = Mode::set(&store, 0o500);
        if std::fs::write(store.join("probe"), "").is_ok() {
            return; // Root writes it anyway.
        }
        tick_at(dir, later(KEEP_SECS + 60));
    }
    assert_eq!(texts(&all(dir)), ["kept"]);
    assert!(kept(&kg, &wake_name(&message.message, "q")).exists());
    tick_at(dir, later(KEEP_SECS + 60));
    assert!(all(dir).is_empty());
    assert!(!kept(&kg, &wake_name(&message.message, "q")).exists());
}

#[test]
fn a_message_is_removed_record_first() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let source = Dir::open(&kg, &[], false).unwrap();
    std::fs::create_dir_all(store_of(&kg)).unwrap();
    let store = store_in(&source, false).unwrap();
    // A record that can't be removed (here a folder with something in it) keeps its wake.
    let token = "1800000001-00000000000000ab";
    std::fs::create_dir_all(kept(&kg, &record_name(token, "q")).join("inside")).unwrap();
    std::fs::write(kept(&kg, &wake_name(token, "q")), "{}").unwrap();
    assert!(!remove(&store, "q", token));
    assert!(kept(&kg, &wake_name(token, "q")).exists());
    std::fs::remove_dir_all(kept(&kg, &record_name(token, "q"))).unwrap();
    assert!(remove(&store, "q", token));
    assert!(!kept(&kg, &wake_name(token, "q")).exists());
}

#[cfg(unix)]
#[test]
fn a_store_name_herdr_would_never_write_blocks_nothing() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    say(dir, "kg", "q", "first", now());
    // A legal name on unix that is no plain file name.
    std::fs::write(kept(&kg, "odd\\name"), "mine").unwrap();
    say(dir, "kg", "q", "second", later(1));
    assert_eq!(texts(&about(dir, "kg", "q").unwrap()), ["first", "second"]);
    tick_at(dir, later(2));
    assert!(kept(&kg, "odd\\name").exists());
}

#[cfg(unix)]
#[test]
fn a_record_that_cant_be_read_is_said_and_stops_counting() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "kept", now());
    let record = kept(&kg, &record_name(&message.message, "q"));
    let _mode = Mode::set_file(&record, 0o000);
    if std::fs::read(&record).is_ok() {
        return; // Root reads it anyway.
    }
    assert_eq!(about(dir, "kg", "q").unwrap_err().code, "feed_read_failed");
    assert_eq!(refused(dir, &params("kg", "q", "hi")), "feed_read_failed");
}

#[cfg(unix)]
#[test]
fn only_an_executable_on_message_is_woken() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    std::fs::write(kg.join("on-message"), "#!/bin/sh\ntouch ran\n").unwrap();
    std::fs::set_permissions(
        kg.join("on-message"),
        std::fs::Permissions::from_mode(0o600),
    )
    .unwrap();
    let (message, output) = send(dir, &params("kg", "q", "hi"), now()).unwrap();
    assert_eq!((message.wake, output), (None, None));
    assert!(!kg.join("ran").exists());
}

#[cfg(unix)]
#[test]
fn a_wake_that_cant_be_read_is_a_first_one_and_none_is_nothing_to_wake() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    install(&kg.join("on-message"), "#!/bin/sh\nexit 1\n");
    let message = say(dir, "kg", "q", "hi", now());
    install(&kg.join("on-message"), "#!/bin/sh\necho >> ran\n");
    let wake = kept(&kg, &wake_name(&message.message, "q"));
    let day = super::super::receipts::WAKE_GIVE_UP_SECS;
    // Its state lost to garbage two days on: woken once all the same, as a first attempt.
    std::fs::write(&wake, "{").unwrap();
    tick_at(dir, later(2 * day));
    tick_at(dir, later(2 * day + 4000));
    assert_eq!(
        std::fs::read_to_string(kg.join("ran"))
            .unwrap()
            .lines()
            .count(),
        1
    );
    // No state at all: nothing to wake, even when it is old enough for the tick to look at
    // it while its card is still there.
    std::fs::remove_file(kg.join("ran")).unwrap();
    std::fs::remove_file(&wake).unwrap();
    tick_at(dir, later(3 * day));
    tick_at(dir, later(KEEP_SECS + 60));
    assert!(!kg.join("ran").exists());
    assert_eq!(texts(&all(dir)), ["hi"]);
}
