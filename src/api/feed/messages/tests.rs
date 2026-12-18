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

fn say(dir: &Path, source: &str, id: &str, text: &str, at: OffsetDateTime) -> FeedMessage {
    discuss(dir, &params(source, id, text), at).unwrap()
}

fn refused(dir: &Path, params: &FeedDiscussParams) -> String {
    discuss(dir, params, now()).unwrap_err().code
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

/// A record of message `token` about `q`, as herdr writes it, with `change` made to it.
fn forged(source: &Path, token: &str, change: &dyn Fn(&mut serde_json::Value)) {
    let mut record = serde_json::json!({
        "v": VERSION,
        "source": source.file_name().unwrap().to_str().unwrap(),
        "id": "q",
        "message": token,
        "at": "2027-01-15T08:00:00Z",
        "sent": 1_800_000_000_000_000_000_i64,
        "text": "forged",
    });
    change(&mut record);
    std::fs::write(kept(source, &record_name(token, "q")), record.to_string()).unwrap();
}

#[test]
fn a_message_answers_nothing_and_changes_no_card() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let before = list(dir, now());
    assert_eq!(pending_count(dir, now()), 1);
    let message = discuss(
        dir,
        &FeedDiscussParams {
            generation: Some("g1".to_owned()),
            ..params("fleet", "q", "Why staging first?")
        },
        now() + time::Duration::milliseconds(300),
    )
    .unwrap();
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
    // The card is as it was: still asking, still pending, never answered.
    assert_eq!(list(dir, now()), before);
    assert_eq!(list(dir, now())[0].state, FeedState::Unanswered);
    assert_eq!(pending_count(dir, now()), 1);
    assert!(!fleet.join(format!("q{REPLY_SUFFIX}")).exists());
    tick(dir, later(3600));
    assert!(super::super::receipts::lookup(dir, "fleet", "q", Some("g1")).is_none());
    // It is kept and listed, and the card can still be answered.
    assert_eq!(all(dir), vec![message.clone()]);
    assert_eq!(about(dir, "fleet", "q").unwrap(), vec![message]);
    answer(dir, "fleet", Some("g1"), later(1));
    assert_eq!(list(dir, later(1))[0].state, FeedState::AnsweredWaiting);
}

#[cfg(unix)]
#[test]
fn herdr_runs_nothing_for_a_message() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    for program in ["on-reply", "on-message"] {
        std::fs::write(
            kg.join(program),
            format!("#!/bin/sh\ntouch ran-{program}\n"),
        )
        .unwrap();
        std::fs::set_permissions(kg.join(program), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    say(dir, "kg", "q", "Why?", now());
    tick(dir, later(60));
    tick(dir, later(3 * 86_400));
    for program in ["on-reply", "on-message"] {
        assert!(!kg.join(format!("ran-{program}")).exists(), "{program}");
    }
    assert_eq!(texts(&all(dir)), ["Why?"]);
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
fn a_card_keeps_its_newest_messages_and_only_its_own_count() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    std::fs::write(kg.join("other.json"), "{}").unwrap();
    say(dir, "kg", "other", "another card's", now());
    for n in 0..MAX_PER_CARD {
        say(
            dir,
            "kg",
            "q",
            &n.to_string(),
            now() + time::Duration::milliseconds(n as i64),
        );
    }
    // Named as records of `q` but not its messages: a folder, another source's record, a
    // record of another version. None is counted, and none goes.
    std::fs::create_dir(kept(&kg, "1800000001-00000000000000a7@q.json")).unwrap();
    forged(&kg, "1700000000-00000000000000a8", &|record| {
        record["source"] = "fleet".into()
    });
    forged(&kg, "1700000000-00000000000000a9", &|record| {
        record["v"] = 2.into()
    });
    let newest = later(1);
    say(dir, "kg", "q", "one more", newest);
    say(
        dir,
        "kg",
        "q",
        "and another",
        newest + time::Duration::seconds(1),
    );
    let messages = about(dir, "kg", "q").unwrap();
    assert_eq!(messages.len(), MAX_PER_CARD);
    assert_eq!(messages[0].text, "2", "the oldest went");
    assert_eq!(
        texts(&messages[MAX_PER_CARD - 2..]),
        ["one more", "and another"]
    );
    for left in [
        "1800000001-00000000000000a7@q.json",
        "1700000000-00000000000000a8@q.json",
        "1700000000-00000000000000a9@q.json",
    ] {
        assert!(kept(&kg, left).exists(), "{left}");
    }
    assert_eq!(
        texts(&about(dir, "kg", "other").unwrap()),
        ["another card's"]
    );
}

#[test]
fn messages_go_by_age_alone() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "kept a while", now());
    // Records herdr did not write are not removed, however old their names.
    forged(&kg, "1700000000-00000000000000a6", &|record| {
        record["source"] = "fleet".into()
    });
    forged(&kg, "1700000000-00000000000000a1", &|record| {
        record["message"] = "1700000000-00000000000000ff".into()
    });
    // The card going changes nothing.
    std::fs::remove_file(kg.join("q.json")).unwrap();
    tick(dir, later(KEEP_SECS - 60));
    assert_eq!(texts(&all(dir)), ["kept a while"]);
    // Nor does it staying.
    std::fs::write(kg.join("q.json"), "{}").unwrap();
    tick(dir, later(KEEP_SECS));
    assert!(all(dir).is_empty());
    assert!(!kept(&kg, &record_name(&message.message, "q")).exists());
    for left in [
        "1700000000-00000000000000a6@q.json",
        "1700000000-00000000000000a1@q.json",
    ] {
        assert!(kept(&kg, left).exists(), "{left}");
    }
}

#[test]
fn a_record_herdr_did_not_write_is_not_listed() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "mine", now());
    let written = std::fs::read_to_string(kept(&kg, &record_name(&message.message, "q"))).unwrap();
    // Another card's name, another token, a bad version, too large, another source's: none
    // is a message of `q`.
    std::fs::write(kept(&kg, &record_name(&message.message, "other")), &written).unwrap();
    forged(&kg, "1800000001-00000000000000a1", &|record| {
        record["v"] = 2.into()
    });
    forged(&kg, "1800000001-00000000000000a2", &|record| {
        record["text"] = "x".repeat(RECORD_MAX_BYTES as usize).into()
    });
    forged(&kg, "1800000001-00000000000000a6", &|record| {
        record["source"] = "fleet".into()
    });
    std::fs::create_dir(kept(&kg, "1800000001-00000000000000a7@q.json")).unwrap();
    forged(&kg, "1800000001-00000000000000a3", &|record| {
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
fn what_a_write_cut_short_left_is_removed() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "kept", now());
    let temps = [
        ".1800000001-00000000000000cd@q.json.4242.tmp".to_owned(),
        format!(".{}@q.json.4242.tmp", message.message),
    ];
    for temp in &temps {
        std::fs::write(kept(&kg, temp), "{").unwrap();
    }
    // Not herdr's: left alone, folders named like its entries too.
    let files = ["notes.txt", ".notes.4242.tmp", ".1-@q.json.1.tmp"];
    let folders = [
        "x@q",
        "2026-12@notes",
        ".1800000001-00000000000000ce@q.json.1.tmp",
        "1800000001-00000000000000cf@q",
    ];
    for name in files {
        std::fs::write(kept(&kg, name), "mine").unwrap();
    }
    for name in folders {
        std::fs::create_dir(kept(&kg, name)).unwrap();
    }
    tick(dir, now());
    for temp in &temps {
        assert!(!kept(&kg, temp).exists(), "{temp}");
    }
    for name in files.iter().chain(&folders) {
        assert!(kept(&kg, name).exists(), "{name}");
    }
    assert_eq!(texts(&all(dir)), ["kept"]);
}

#[test]
fn a_store_another_holds_is_left_for_the_next_tick() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    say(dir, "kg", "q", "old", now());
    let source = Dir::open(&kg, &[], false).unwrap();
    let store = store_in(&source, false).unwrap();
    let held = lock_store(&store).unwrap();
    tick(dir, later(KEEP_SECS));
    assert_eq!(texts(&all(dir)), ["old"]);
    drop(held);
    tick(dir, later(KEEP_SECS));
    assert!(all(dir).is_empty());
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
    // A receipt's snapshot of it is.
    let snapshots = super::super::receipts::store(&kg).join(super::super::receipts::CARDS);
    std::fs::create_dir_all(snapshots.join("1800000000-00000000000000ab@q")).unwrap();
    say(dir, "kg", "q", "found by its snapshot", now());
    std::fs::remove_dir_all(snapshots).unwrap();
    // So is its own kept answer.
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
fn a_linked_herdr_store_or_lock_is_neither_written_read_nor_tidied() {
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
    // A linked store lock is not followed.
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "kept", now());
    let target = root.0.join("lock-target");
    std::fs::remove_file(kept(&kg, STORE_LOCK)).unwrap();
    std::os::unix::fs::symlink(&target, kept(&kg, STORE_LOCK)).unwrap();
    assert_eq!(refused(dir, &params("kg", "q", "hi")), "feed_write_failed");
    tick(dir, later(KEEP_SECS));
    assert!(!target.exists());
    assert!(kept(&kg, &record_name(&message.message, "q")).exists());
    std::fs::remove_file(kept(&kg, STORE_LOCK)).unwrap();
    // The store moved elsewhere and linked back: not used, and said.
    let moved = root.0.join("moved");
    std::fs::rename(store_of(&kg), &moved).unwrap();
    std::os::unix::fs::symlink(&moved, store_of(&kg)).unwrap();
    assert_eq!(refused(dir, &params("kg", "q", "hi")), "feed_write_failed");
    assert_eq!(about(dir, "kg", "q").unwrap_err().code, "feed_read_failed");
    let (messages, error) = listed(dir, &list(dir, now()));
    assert!(messages.is_empty());
    assert!(error.is_some_and(|error| error.contains("kg")));
    tick(dir, later(KEEP_SECS));
    assert!(moved.join(record_name(&message.message, "q")).exists());
}

/// Sets a folder's or file's mode while it lives, then makes it the owner's again.
#[cfg(unix)]
struct Mode<'a>(&'a Path, u32);

#[cfg(unix)]
impl<'a> Mode<'a> {
    fn set(path: &'a Path, mode: u32, back: u32) -> Self {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
        Self(path, back)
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
    let _mode = Mode::set(&store, 0o000, 0o700);
    if std::fs::read_dir(&store).is_ok() {
        return; // Root reads it anyway.
    }
    assert_eq!(about(dir, "kg", "q").unwrap_err().code, "feed_read_failed");
    let (messages, error) = listed(dir, &list(dir, now()));
    assert!(messages.is_empty());
    assert!(error.is_some());
    assert!(discuss(dir, &params("kg", "q", "hi"), now()).is_err());
}

#[cfg(unix)]
#[test]
fn a_record_that_cant_be_read_is_said_and_nothing_is_written_past_it() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "kept", now());
    let record = kept(&kg, &record_name(&message.message, "q"));
    let _mode = Mode::set(&record, 0o000, 0o600);
    if std::fs::read(&record).is_ok() {
        return; // Root reads it anyway.
    }
    assert_eq!(about(dir, "kg", "q").unwrap_err().code, "feed_read_failed");
    assert_eq!(refused(dir, &params("kg", "q", "hi")), "feed_read_failed");
    // It stays, and holds up no other: an old message listed after it still goes.
    std::fs::write(kg.join("r.json"), "{}").unwrap();
    let after = say(dir, "kg", "r", "listed after it", later(1));
    assert!(record_name(&after.message, "r") > record_name(&message.message, "q"));
    tick(dir, later(KEEP_SECS + 1));
    assert!(record.exists());
    assert!(!kept(&kg, &record_name(&after.message, "r")).exists());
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
    tick(dir, later(KEEP_SECS + 1));
    assert!(all(dir).is_empty());
    assert!(kept(&kg, "odd\\name").exists());
}
