use std::path::{Path, PathBuf};

use time::OffsetDateTime;

use super::*;
use crate::api::feed::{act, list, pending_count, HANDLER_TIMEOUT};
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

/// The name of message `token`'s record about card `id`.
fn named(token: &str, id: &str) -> String {
    record_name(token, &card_key(id))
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
    let sources = crate::api::feed::names(dir);
    let sources: Vec<&str> = sources
        .iter()
        .map(String::as_str)
        .filter(|name| dir.join(name).is_dir())
        .collect();
    let gathered = gather(dir, &sources, &|_, _| true, &|_, _| true, now());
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
    std::fs::write(kept(source, &named(token, "q")), record.to_string()).unwrap();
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
    assert!(receipts::lookup(dir, "fleet", "q", Some("g1")).is_none());
    // It is kept and listed, and the card can still be answered.
    assert_eq!(all(dir), vec![message.clone()]);
    assert_eq!(about(dir, "fleet", "q", now()).unwrap(), vec![message]);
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
        texts(&about(dir, "kg", "q", now()).unwrap()),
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
    assert_eq!(
        about(dir, "kg", "a/q", now()).unwrap_err().code,
        "invalid_params"
    );
    assert_eq!(
        about(dir, "kg", "q.reply", now()).unwrap_err().code,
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
    assert_eq!(
        texts(&about(dir, "kg", "q", now()).unwrap()),
        ["first", "second"]
    );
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
    let messages = about(dir, "kg", "q", now()).unwrap();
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
    std::fs::create_dir(kept(&kg, &named("1800000001-00000000000000a7", "q"))).unwrap();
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
    let messages = about(dir, "kg", "q", now()).unwrap();
    assert_eq!(messages.len(), MAX_PER_CARD);
    assert_eq!(messages[0].text, "2", "the oldest went");
    assert_eq!(
        texts(&messages[MAX_PER_CARD - 2..]),
        ["one more", "and another"]
    );
    for left in [
        "1800000001-00000000000000a7",
        "1700000000-00000000000000a8",
        "1700000000-00000000000000a9",
    ] {
        assert!(kept(&kg, &named(left, "q")).exists(), "{left}");
    }
    assert_eq!(
        texts(&about(dir, "kg", "other", now()).unwrap()),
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
    assert!(!kept(&kg, &named(&message.message, "q")).exists());
    for left in ["1700000000-00000000000000a6", "1700000000-00000000000000a1"] {
        assert!(kept(&kg, &named(left, "q")).exists(), "{left}");
    }
}

#[test]
fn a_record_herdr_did_not_write_is_not_listed() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "mine", now());
    let written = std::fs::read_to_string(kept(&kg, &named(&message.message, "q"))).unwrap();
    // Another card's name, another token, a bad version, too large, another source's: none
    // is a message of `q`.
    std::fs::write(kept(&kg, &named(&message.message, "other")), &written).unwrap();
    forged(&kg, "1800000001-00000000000000a1", &|record| {
        record["v"] = 2.into()
    });
    forged(&kg, "1800000001-00000000000000a2", &|record| {
        record["text"] = "x".repeat(RECORD_MAX_BYTES as usize).into()
    });
    forged(&kg, "1800000001-00000000000000a6", &|record| {
        record["source"] = "fleet".into()
    });
    std::fs::create_dir(kept(&kg, &named("1800000001-00000000000000a7", "q"))).unwrap();
    forged(&kg, "1800000001-00000000000000a3", &|record| {
        record["text"] = "another token's".into()
    });
    std::fs::write(
        kept(&kg, &named("1800000001-00000000000000a4", "q")),
        &written,
    )
    .unwrap();
    std::fs::write(
        kept(&kg, &format!("not-a-token@{}.json", card_key("q"))),
        &written,
    )
    .unwrap();
    assert_eq!(texts(&all(dir)), ["mine", "another token's"]);
    std::fs::remove_file(kept(&kg, &named("1800000001-00000000000000a3", "q"))).unwrap();
    #[cfg(unix)]
    {
        // A link to a record is not one.
        let token = "1800000001-00000000000000a5";
        let elsewhere = dir.join("record.json");
        let mut record: serde_json::Value = serde_json::from_str(&written).unwrap();
        record["message"] = token.into();
        std::fs::write(&elsewhere, record.to_string()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, kept(&kg, &named(token, "q"))).unwrap();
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
    let (messages, error) = listed(dir, &cards, now());
    let messages = messages.unwrap();
    assert_eq!(error, None);
    assert_eq!(texts(&messages), ["about q", "about r", "about fleet's q"]);
    // A card not listed (past the cap, or another source's) brings no messages; an entry of
    // the card's thread (`q/<answer>`) brings its card's.
    let mut only = cards
        .into_iter()
        .find(|card| card.source == "kg" && card.id == "q")
        .unwrap();
    only.id = "q/1800000000-00000000000000ab".to_owned();
    assert_eq!(texts(&listed(dir, &[only], now()).0.unwrap()), ["about q"]);
}

#[test]
fn what_a_write_cut_short_left_is_removed() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "kept", now());
    let temps = [
        format!(".{}.4242.tmp", named("1800000001-00000000000000cd", "q")),
        format!(".{}.4242.tmp", named(&message.message, "q")),
    ];
    for temp in &temps {
        std::fs::write(kept(&kg, temp), "{").unwrap();
    }
    // Not herdr's: left alone, folders named like its entries too.
    let files = [
        "notes.txt",
        ".notes.4242.tmp",
        ".1-@q.json.1.tmp",
        // Named by the card's id, not its key: not herdr's.
        ".1800000001-00000000000000cd@q.json.4242.tmp",
    ];
    let temp_folder = format!(".{}.1.tmp", named("1800000001-00000000000000ce", "q"));
    let folders = [
        "x@q",
        "2026-12@notes",
        temp_folder.as_str(),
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
    let held = store_in(&source, false).unwrap();
    assert!(held.lock(Lock::TryWrite).unwrap());
    tick(dir, later(KEEP_SECS));
    assert_eq!(std::fs::read_dir(store_of(&kg)).unwrap().count(), 1);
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
    let snapshots = receipts::store(&kg).join(receipts::CARDS);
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
    // ... and no messages, not an error.
    assert!(about(dir, "plain", "q", now()).unwrap().is_empty());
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
    assert!(is_token(&answer_id(now())));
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
fn a_linked_herdr_or_store_is_neither_written_read_nor_tidied() {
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
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "kept", now());
    // The store moved elsewhere and linked back: not used, and said.
    let moved = root.0.join("moved");
    std::fs::rename(store_of(&kg), &moved).unwrap();
    std::os::unix::fs::symlink(&moved, store_of(&kg)).unwrap();
    assert_eq!(refused(dir, &params("kg", "q", "hi")), "feed_write_failed");
    assert_eq!(
        about(dir, "kg", "q", now()).unwrap_err().code,
        "feed_read_failed"
    );
    let (messages, error) = listed(dir, &list(dir, now()), now());
    let messages = messages.unwrap();
    assert!(messages.is_empty());
    assert!(error.is_some_and(|error| error.contains("kg")));
    tick(dir, later(KEEP_SECS));
    assert!(moved.join(named(&message.message, "q")).exists());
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
    assert_eq!(
        about(dir, "kg", "q", now()).unwrap_err().code,
        "feed_read_failed"
    );
    let (messages, error) = listed(dir, &list(dir, now()), now());
    let messages = messages.unwrap();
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
    let record = kept(&kg, &named(&message.message, "q"));
    let _mode = Mode::set(&record, 0o000, 0o600);
    if std::fs::read(&record).is_ok() {
        return; // Root reads it anyway.
    }
    assert_eq!(
        about(dir, "kg", "q", now()).unwrap_err().code,
        "feed_read_failed"
    );
    assert_eq!(refused(dir, &params("kg", "q", "hi")), "feed_read_failed");
    // It stays, and holds up no other: an old message listed after it still goes.
    std::fs::write(kg.join("r.json"), "{}").unwrap();
    let after = say(dir, "kg", "r", "listed after it", later(1));
    assert!(named(&after.message, "r") > named(&message.message, "q"));
    tick(dir, later(KEEP_SECS + 1));
    assert!(record.exists());
    assert!(!kept(&kg, &named(&after.message, "r")).exists());
    // Once its name says it is past its time, it is not read, and blocks nothing.
    assert!(about(dir, "kg", "q", later(KEEP_SECS + 1))
        .unwrap()
        .is_empty());
    say(dir, "kg", "q", "new", later(KEEP_SECS + 1));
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
    assert_eq!(
        texts(&about(dir, "kg", "q", now()).unwrap()),
        ["first", "second"]
    );
    tick(dir, later(KEEP_SECS + 1));
    assert!(all(dir).is_empty());
    assert!(kept(&kg, "odd\\name").exists());
}

#[test]
fn any_card_feed_list_lists_takes_messages_however_long_its_id() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    // 240 bytes: longer than any record name could carry with a token beside it.
    let long = "名".repeat(80);
    let kg = legacy(dir, "kg");
    std::fs::write(kg.join(format!("{long}.json")), r#"{"title":"long"}"#).unwrap();
    let odd = legacy(dir, "a\\b");
    std::fs::write(odd.join("c\\d.json"), r#"{"title":"odd"}"#).unwrap();
    let cards = list(dir, now());
    for (source, id) in [("kg", long.as_str()), ("a\\b", "c\\d")] {
        assert!(
            cards
                .iter()
                .any(|card| card.source == source && card.id == id),
            "{source}/{id} is listed"
        );
        let message = say(dir, source, id, "about it", now());
        assert_eq!((message.source.as_str(), message.id.as_str()), (source, id));
        assert_eq!(texts(&about(dir, source, id, now()).unwrap()), ["about it"]);
    }
    let (messages, error) = listed(dir, &cards, now());
    let messages = messages.unwrap();
    assert_eq!(error, None);
    assert_eq!(messages.len(), 2);
    // Each record's name is short whatever the id.
    for entry in std::fs::read_dir(store_of(&kg)).unwrap() {
        assert!(entry.unwrap().file_name().len() <= 80);
    }
    let too_long = "x".repeat(NAME_MAX_BYTES + 1);
    assert_eq!(
        refused(dir, &params("kg", &too_long, "hi")),
        "invalid_params"
    );
}

/// A record of message `token` about `q`, sent at `sent` nanoseconds, as herdr writes it.
fn sent_at(source: &Path, token: &str, sent: i64) {
    forged(source, token, &|record| {
        record["text"] = token.into();
        record["sent"] = sent.into();
    });
}

#[test]
fn a_card_shows_only_its_newest_messages_wherever_they_are_read() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let base = 1_800_000_000_000_000_000_i64;
    std::fs::create_dir_all(store_of(&kg)).unwrap();
    // One more than a card keeps, as a write whose trimming failed leaves them.
    let tokens: Vec<String> = (0..=MAX_PER_CARD)
        .map(|n| format!("1800000000-{n:016x}"))
        .collect();
    for (n, token) in tokens.iter().enumerate() {
        sent_at(&kg, token, base + n as i64);
    }
    let shown = about(dir, "kg", "q", now()).unwrap();
    assert_eq!(shown.len(), MAX_PER_CARD);
    assert_eq!(shown[0].message, tokens[1], "the oldest is not shown");
    let (messages, _) = listed(dir, &list(dir, now()), now());
    let messages = messages.unwrap();
    assert_eq!(messages, shown);
    // The tick removes it, though none is old.
    tick(dir, now());
    assert!(!kept(&kg, &named(&tokens[0], "q")).exists());
    assert!(kept(&kg, &named(&tokens[1], "q")).exists());
    assert_eq!(about(dir, "kg", "q", now()).unwrap(), shown);
    // A message sent with the clock behind all of them is refused, and nothing goes.
    assert_eq!(
        discuss(dir, &params("kg", "q", "late"), later(-60))
            .unwrap_err()
            .code,
        "feed_write_failed"
    );
    assert_eq!(about(dir, "kg", "q", now()).unwrap(), shown);
    // One sent now takes the oldest's place.
    say(dir, "kg", "q", "now", later(1));
    let shown = about(dir, "kg", "q", now()).unwrap();
    assert_eq!(shown.len(), MAX_PER_CARD);
    assert_eq!(shown[0].message, tokens[2]);
    assert!(!kept(&kg, &named(&tokens[1], "q")).exists());
}

#[cfg(target_os = "macos")]
#[test]
fn nothing_in_the_store_inherits_access_from_above_it() {
    use std::process::Command;
    let acl = |path: &Path| {
        let output = Command::new("ls").arg("-led").arg(path).output().unwrap();
        assert!(output.status.success());
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .skip(1)
            .collect::<Vec<_>>()
            .join("\n")
    };
    let allow = |path: &Path| {
        assert!(Command::new("chmod")
            .args([
                "+a",
                "everyone allow read,write,file_inherit,directory_inherit"
            ])
            .arg(path)
            .status()
            .unwrap()
            .success());
    };
    let root = TestDir::new();
    let dir = root.0.as_path();
    // A `.herdr` that passes access on, and a store herdr makes in it.
    let kg = legacy(dir, "kg");
    allow(&kg);
    std::fs::create_dir(kg.join(STATE_DIR)).unwrap();
    assert!(!acl(&kg.join(STATE_DIR)).is_empty());
    let message = say(dir, "kg", "q", "private", now());
    // A store made before that inherited access: made private before anything is written.
    let fleet = legacy(dir, "fleet");
    allow(&fleet);
    std::fs::create_dir_all(store_of(&fleet)).unwrap();
    assert!(!acl(&store_of(&fleet)).is_empty());
    let other = say(dir, "fleet", "q", "private too", now());
    // The tick coming first makes nothing in it.
    let team = legacy(dir, "team");
    allow(&team);
    std::fs::create_dir_all(store_of(&team)).unwrap();
    tick(dir, now());
    assert_eq!(std::fs::read_dir(store_of(&team)).unwrap().count(), 0);
    for (source, token) in [(&kg, &message.message), (&fleet, &other.message)] {
        for path in [store_of(source), kept(source, &named(token, "q"))] {
            assert!(acl(&path).is_empty(), "{} inherited access", path.display());
        }
    }
}

#[test]
fn a_store_is_owner_only_however_it_was_made() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    std::fs::create_dir_all(store_of(&kg)).unwrap();
    std::fs::set_permissions(store_of(&kg), std::fs::Permissions::from_mode(0o755)).unwrap();
    let message = say(dir, "kg", "q", "private", now());
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&store_of(&kg)), 0o700);
    assert_eq!(mode(&kept(&kg, &named(&message.message, "q"))), 0o600);
    // The tick, coming first to a store made otherwise, makes nothing in it and leaves it be:
    // the first message makes it private.
    let fleet = legacy(dir, "fleet");
    std::fs::create_dir_all(store_of(&fleet)).unwrap();
    std::fs::set_permissions(store_of(&fleet), std::fs::Permissions::from_mode(0o755)).unwrap();
    tick(dir, now());
    assert_eq!(mode(&store_of(&fleet)), 0o755);
    assert_eq!(std::fs::read_dir(store_of(&fleet)).unwrap().count(), 0);
    say(dir, "fleet", "q", "private now", now());
    assert_eq!(mode(&store_of(&fleet)), 0o700);
    // Locking it made nothing in it.
    assert_eq!(
        std::fs::read_dir(store_of(&kg)).unwrap().count(),
        1,
        "only the record"
    );
}

#[test]
fn a_reader_reads_the_store_whole_never_halfway_through_a_change() {
    let root = TestDir::new();
    let dir = root.0.clone();
    let kg = legacy(&dir, "kg");
    say(&dir, "kg", "q", "first", now());
    let source = Dir::open(&kg, &[], false).unwrap();
    let held = store_in(&source, false).unwrap();
    assert!(held.lock(Lock::TryWrite).unwrap());
    let (sent, read) = std::sync::mpsc::channel();
    let reader = {
        let dir = dir.clone();
        std::thread::spawn(move || {
            let _ = sent.send(about(&dir, "kg", "q", now()));
        })
    };
    assert!(
        read.recv_timeout(std::time::Duration::from_millis(300))
            .is_err(),
        "a reader waits while the store is changed"
    );
    drop(held);
    let messages = read.recv().unwrap().unwrap();
    assert_eq!(texts(&messages), ["first"]);
    reader.join().unwrap();
}

#[test]
fn a_message_past_its_time_is_not_served_though_it_is_still_there() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "old", now());
    let at = later(KEEP_SECS);
    assert!(about(dir, "kg", "q", at).unwrap().is_empty());
    assert_eq!(listed(dir, &list(dir, at), at).0, Some(Vec::new()));
    assert!(kept(&kg, &named(&message.message, "q")).exists());
    assert_eq!(
        texts(&about(dir, "kg", "q", later(KEEP_SECS - 1)).unwrap()),
        ["old"]
    );
}

#[test]
fn a_host_that_keeps_messages_always_says_so_in_the_listing() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    assert_eq!(listed(dir, &[], now()), (Some(Vec::new()), None));
    legacy(dir, "kg");
    assert_eq!(
        listed(dir, &list(dir, now()), now()),
        (Some(Vec::new()), None)
    );
}

#[test]
fn a_reader_waits_only_so_long_for_a_store_held_by_another() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    say(dir, "kg", "q", "kept", now());
    let source = Dir::open(&kg, &[], false).unwrap();
    let held = store_in(&source, false).unwrap();
    assert!(held.lock(Lock::TryWrite).unwrap());
    let started = std::time::Instant::now();
    assert_eq!(
        about(dir, "kg", "q", now()).unwrap_err().code,
        "feed_read_failed"
    );
    assert!(started.elapsed() >= LOCK_WAIT);
    let (messages, error) = listed(dir, &list(dir, now()), now());
    assert_eq!(messages, Some(Vec::new()));
    assert!(error.is_some_and(|error| error.contains("busy")));
}
