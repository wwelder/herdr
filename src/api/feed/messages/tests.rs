use std::path::{Path, PathBuf};

use time::OffsetDateTime;

use super::*;
use crate::api::feed::{act, list, pending_count, HANDLER_TIMEOUT};
use crate::api::schema::{FeedActParams, FeedReceiptStatus, FeedState};

/// The Feed's folder and herdr's message store, in a temp folder removed when dropped.
struct Feed {
    root: PathBuf,
    feeds: PathBuf,
    store: PathBuf,
}

impl Feed {
    fn new() -> Self {
        let root = std::env::temp_dir().join(crate::persist::gram::new_id());
        let feeds = root.join("feeds");
        std::fs::create_dir_all(&feeds).unwrap();
        let store = root.join("state").join("feed-messages");
        Self { root, feeds, store }
    }

    fn say(&self, source: &str, id: &str, text: &str, at: OffsetDateTime) -> FeedMessage {
        discuss(
            &self.feeds,
            &self.store,
            &self.requests(),
            &params(source, id, text),
            None,
            at,
        )
        .unwrap()
    }

    /// herdr's request store.
    fn requests(&self) -> PathBuf {
        self.root.join("state").join("feed-requests")
    }

    fn refused(&self, params: &FeedDiscussParams) -> String {
        discuss(
            &self.feeds,
            &self.store,
            &self.requests(),
            params,
            None,
            now(),
        )
        .unwrap_err()
        .code
    }

    fn about(
        &self,
        source: &str,
        id: &str,
        at: OffsetDateTime,
    ) -> Result<Vec<FeedMessage>, ErrorBody> {
        about(&self.feeds, &self.store, &self.requests(), source, id, at)
    }

    /// What `feed.list` says of messages at `at`.
    fn listing(&self, at: OffsetDateTime) -> (Option<Vec<FeedMessage>>, Option<String>) {
        listed(
            &self.store,
            &self.requests(),
            &list(&self.feeds, at),
            &[],
            at,
            Instant::now() + LOCK_WAIT,
        )
    }

    fn tick(&self, at: OffsetDateTime) {
        tick(&self.store, at);
    }

    /// The folder of `source`'s messages.
    fn folder(&self, source: &str) -> PathBuf {
        self.store.join(key(source))
    }

    /// Entry `name` of `source`'s messages.
    fn kept(&self, source: &str, name: &str) -> PathBuf {
        self.folder(source).join(name)
    }

    /// Every message kept, oldest first; none may fail to be read.
    fn all(&self) -> Vec<FeedMessage> {
        let mut cards: Vec<(String, String)> = Vec::new();
        for folder in std::fs::read_dir(&self.store).into_iter().flatten() {
            for record in std::fs::read_dir(folder.unwrap().path())
                .into_iter()
                .flatten()
            {
                let record = std::fs::read(record.unwrap().path()).unwrap_or_default();
                if let Ok(record) = serde_json::from_slice::<Record>(&record) {
                    cards.push((record.source, record.id));
                }
            }
        }
        let wanted = cards
            .iter()
            .map(|(source, id)| (source.as_str(), id.as_str()))
            .collect();
        let (messages, errors) = gather(&self.store, &wanted, now(), Instant::now(), MAX_PER_CARD);
        assert_eq!(errors, Vec::<String>::new());
        messages
    }

    /// A record of message `token` about `q` of `source`, as herdr writes it, with `change`
    /// made to it.
    fn forged(&self, source: &str, token: &str, change: &dyn Fn(&mut serde_json::Value)) {
        let mut record = serde_json::json!({
            "v": VERSION,
            "source": source,
            "id": "q",
            "message": token,
            "at": "2027-01-15T08:00:00Z",
            "sent": 1_800_000_000_000_000_000_i64,
            "text": "forged",
        });
        change(&mut record);
        std::fs::create_dir_all(self.folder(source)).unwrap();
        std::fs::write(self.kept(source, LOCK), b"").unwrap();
        std::fs::write(self.kept(source, &named(token, "q")), record.to_string()).unwrap();
    }

    /// Holds `source`'s lock alone, as a writer does, while it lives.
    fn hold(&self, source: &str) -> File {
        let lock = File::open(self.kept(source, LOCK)).unwrap();
        lock.lock().unwrap();
        lock
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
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
fn managed(feed: &Feed, name: &str) -> PathBuf {
    let source = feed.feeds.join(name);
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join(".receipt-mode"), b"").unwrap();
    std::fs::write(source.join("q.json"), CARD).unwrap();
    source
}

/// A source answered the old way, with card `q`.
fn legacy(feed: &Feed, name: &str) -> PathBuf {
    let source = feed.feeds.join(name);
    std::fs::create_dir(&source).unwrap();
    std::fs::write(
        source.join("q.json"),
        r#"{"title":"Ship?","actions":[{"id":"yes","label":"Yes"}]}"#,
    )
    .unwrap();
    source
}

/// The name of message `token`'s record about card `id`.
fn named(token: &str, id: &str) -> String {
    record_name(token, &key(id))
}

fn params(source: &str, id: &str, text: &str) -> FeedDiscussParams {
    FeedDiscussParams {
        source: source.to_owned(),
        id: id.to_owned(),
        text: text.to_owned(),
        generation: None,
        images: None,
    }
}

fn answer(feed: &Feed, source: &str, generation: Option<&str>, at: OffsetDateTime) {
    act(
        &feed.feeds,
        &FeedActParams {
            source: source.to_owned(),
            id: "q".to_owned(),
            generation: generation.map(str::to_owned),
            action: Some("yes".to_owned()),
            text: None,
            images: None,
        },
        HANDLER_TIMEOUT,
        at,
    )
    .unwrap();
}

fn texts(messages: &[FeedMessage]) -> Vec<&str> {
    messages
        .iter()
        .map(|message| message.text.as_str())
        .collect()
}

/// Every path under `folder`, sorted, as a tree's shape.
fn tree(folder: &Path) -> Vec<PathBuf> {
    let mut found = Vec::new();
    for item in std::fs::read_dir(folder).unwrap() {
        let path = item.unwrap().path();
        if path.is_dir() {
            found.extend(tree(&path));
        }
        found.push(path);
    }
    found.sort();
    found
}

#[test]
fn a_message_answers_nothing_and_changes_no_card() {
    let feed = Feed::new();
    let fleet = managed(&feed, "fleet");
    let before = list(&feed.feeds, now());
    let shape = tree(&fleet);
    assert_eq!(pending_count(&feed.feeds, now()), 1);
    let message = discuss(
        &feed.feeds,
        &feed.store,
        &feed.requests(),
        &FeedDiscussParams {
            generation: Some("g1".to_owned()),
            ..params("fleet", "q", "Why staging first?")
        },
        None,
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
    // The card is as it was: still asking, still pending, never answered; and nothing was
    // made in the source's folder.
    assert_eq!(list(&feed.feeds, now()), before);
    assert_eq!(list(&feed.feeds, now())[0].state, FeedState::Unanswered);
    assert_eq!(pending_count(&feed.feeds, now()), 1);
    assert_eq!(tree(&fleet), shape);
    feed.tick(later(3600));
    assert!(receipts::lookup(&feed.feeds, "fleet", "q", Some("g1")).is_none());
    // It is kept and listed, and the card can still be answered.
    assert_eq!(feed.all(), vec![message.clone()]);
    assert_eq!(feed.about("fleet", "q", now()).unwrap(), vec![message]);
    answer(&feed, "fleet", Some("g1"), later(1));
    assert_eq!(
        list(&feed.feeds, later(1))[0].state,
        FeedState::AnsweredWaiting
    );
}

#[test]
fn messages_are_kept_in_herdrs_own_folder_never_a_sources() {
    let feed = Feed::new();
    let kg = legacy(&feed, "kg");
    let shape = tree(&kg);
    let message = feed.say("kg", "q", "mine", now());
    assert_eq!(tree(&kg), shape, "the source's folder is as it was");
    assert!(!kg.join(STATE_DIR).exists());
    assert!(feed.kept("kg", &named(&message.message, "q")).is_file());
    // A source whose folder is a link elsewhere: nothing is made there either.
    #[cfg(unix)]
    {
        let elsewhere = feed.root.join("elsewhere");
        std::fs::create_dir(&elsewhere).unwrap();
        std::fs::write(elsewhere.join("q.json"), "{}").unwrap();
        std::os::unix::fs::symlink(&elsewhere, feed.feeds.join("linked")).unwrap();
        let shape = tree(&elsewhere);
        feed.say("linked", "q", "about the linked one", now());
        assert_eq!(tree(&elsewhere), shape);
        assert_eq!(
            texts(&feed.about("linked", "q", now()).unwrap()),
            ["about the linked one"]
        );
        // A source named otherwise has messages of its own, wherever its folder is.
        std::os::unix::fs::symlink(&elsewhere, feed.feeds.join("again")).unwrap();
        assert!(feed.about("again", "q", now()).unwrap().is_empty());
    }
}

#[cfg(unix)]
#[test]
fn keeping_a_message_runs_nothing_itself() {
    // feed.discuss wakes on-message once the message is kept (on_message); keeping it runs
    // nothing, and nothing ever runs on-reply for a message.
    use std::os::unix::fs::PermissionsExt;
    let feed = Feed::new();
    let kg = legacy(&feed, "kg");
    for program in ["on-reply", "on-message"] {
        std::fs::write(
            kg.join(program),
            format!("#!/bin/sh\ntouch ran-{program}\n"),
        )
        .unwrap();
        std::fs::set_permissions(kg.join(program), std::fs::Permissions::from_mode(0o700)).unwrap();
    }
    feed.say("kg", "q", "Why?", now());
    feed.tick(later(60));
    feed.tick(later(3 * 86_400));
    for program in ["on-reply", "on-message"] {
        assert!(!kg.join(format!("ran-{program}")).exists(), "{program}");
    }
    assert_eq!(texts(&feed.all()), ["Why?"]);
}

#[test]
fn a_follow_up_goes_on_an_answered_card_and_on_one_whose_card_is_gone() {
    let feed = Feed::new();
    let kg = legacy(&feed, "kg");
    feed.say("kg", "q", "first", now());
    answer(&feed, "kg", None, later(1));
    feed.say("kg", "q", "after the answer", later(2));
    // The publisher read the answer and removed its card and reply: herdr's kept answer
    // is still the card's.
    std::fs::remove_file(kg.join("q.json")).unwrap();
    std::fs::remove_file(kg.join(format!("q{REPLY_SUFFIX}"))).unwrap();
    feed.say("kg", "q", "and later still", later(3));
    assert_eq!(
        texts(&feed.about("kg", "q", now()).unwrap()),
        ["first", "after the answer", "and later still"]
    );
    for (source, id) in [("kg", "other"), ("nowhere", "q")] {
        assert_eq!(
            feed.refused(&params(source, id, "hi")),
            "feed_card_not_found",
            "{source}/{id}"
        );
    }
}

#[test]
fn what_a_message_must_be() {
    let feed = Feed::new();
    legacy(&feed, "kg");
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
        assert_eq!(feed.refused(&bad), "invalid_params", "{bad:?}");
    }
    assert!(feed.all().is_empty());
    assert!(
        !feed.store.exists(),
        "nothing is made for a request refused"
    );
    feed.say("kg", "q", &"é".repeat(TEXT_MAX_CHARS), now());
    for (source, id) in [("kg", "a/q"), ("kg", "q.reply"), ("../kg", "q")] {
        assert_eq!(
            feed.about(source, id, now()).unwrap_err().code,
            "invalid_params"
        );
    }
}

#[test]
fn messages_are_listed_oldest_first_by_when_they_were_sent() {
    let feed = Feed::new();
    legacy(&feed, "kg");
    managed(&feed, "fleet");
    let sent = now() + time::Duration::milliseconds(300);
    feed.say(
        "kg",
        "q",
        "second",
        sent + time::Duration::milliseconds(400),
    );
    feed.say("kg", "q", "first", sent);
    feed.say("fleet", "q", "elsewhere", later(9));
    assert_eq!(
        texts(&feed.about("kg", "q", now()).unwrap()),
        ["first", "second"]
    );
    // Across sources too, oldest first.
    assert_eq!(texts(&feed.all()), ["first", "second", "elsewhere"]);
    // Sent within one second: served alike, to the second, and still in the order sent.
    let feed = Feed::new();
    legacy(&feed, "kg");
    for n in (0..6).rev() {
        feed.say(
            "kg",
            "q",
            &n.to_string(),
            now() + time::Duration::milliseconds(n * 100),
        );
    }
    let messages = feed.about("kg", "q", now()).unwrap();
    assert_eq!(texts(&messages), ["0", "1", "2", "3", "4", "5"]);
    assert!(messages
        .iter()
        .all(|message| message.at == "2027-01-15T08:00:00Z"));
}

#[test]
fn a_card_keeps_its_newest_messages_and_only_its_own_count() {
    let feed = Feed::new();
    let kg = legacy(&feed, "kg");
    std::fs::write(kg.join("other.json"), "{}").unwrap();
    feed.say("kg", "other", "another card's", now());
    for n in 0..MAX_PER_CARD {
        feed.say(
            "kg",
            "q",
            &n.to_string(),
            now() + time::Duration::milliseconds(n as i64),
        );
    }
    // Named as records of `q` but not its messages: a folder, another source's record, a
    // record of another version, each sent after all of them. None is counted, and none goes.
    let newer = 1_900_000_000_000_000_000_i64;
    std::fs::create_dir(feed.kept("kg", &named("1800000001-00000000000000a7", "q"))).unwrap();
    feed.forged("kg", "1800000000-00000000000000a8", &|record| {
        record["source"] = "fleet".into();
        record["sent"] = newer.into();
    });
    feed.forged("kg", "1800000000-00000000000000a9", &|record| {
        record["v"] = 2.into();
        record["sent"] = newer.into();
    });
    let newest = later(1);
    feed.say("kg", "q", "one more", newest);
    feed.say(
        "kg",
        "q",
        "and another",
        newest + time::Duration::seconds(1),
    );
    let messages = feed.about("kg", "q", now()).unwrap();
    assert_eq!(messages.len(), MAX_PER_CARD);
    assert_eq!(messages[0].text, "2", "the oldest went");
    assert_eq!(
        texts(&messages[MAX_PER_CARD - 2..]),
        ["one more", "and another"]
    );
    // The tick reads them as everywhere else: the card has its 200, and none of them goes.
    feed.tick(later(2));
    assert_eq!(feed.about("kg", "q", now()).unwrap(), messages);
    for left in [
        "1800000001-00000000000000a7",
        "1800000000-00000000000000a8",
        "1800000000-00000000000000a9",
    ] {
        assert!(feed.kept("kg", &named(left, "q")).exists(), "{left}");
    }
    assert_eq!(
        texts(&feed.about("kg", "other", now()).unwrap()),
        ["another card's"]
    );
}

#[test]
fn messages_go_by_age_alone() {
    let feed = Feed::new();
    let kg = legacy(&feed, "kg");
    let message = feed.say("kg", "q", "kept a while", now());
    // Named as a record but not one herdr wrote: it goes by its name's age as well.
    feed.forged("kg", "1700000000-00000000000000a6", &|record| {
        record["source"] = "fleet".into()
    });
    // The card going changes nothing.
    std::fs::remove_file(kg.join("q.json")).unwrap();
    feed.tick(later(KEEP_SECS - 60));
    assert_eq!(texts(&feed.all()), ["kept a while"]);
    assert!(feed.kept("kg", &named(&message.message, "q")).exists());
    assert!(!feed
        .kept("kg", &named("1700000000-00000000000000a6", "q"))
        .exists());
    // Nor does it staying.
    std::fs::write(kg.join("q.json"), "{}").unwrap();
    feed.tick(later(KEEP_SECS));
    assert!(feed.all().is_empty());
    assert!(!feed.kept("kg", &named(&message.message, "q")).exists());
}

#[test]
fn a_record_herdr_did_not_write_is_not_listed() {
    let feed = Feed::new();
    legacy(&feed, "kg");
    let message = feed.say("kg", "q", "mine", now());
    let written = std::fs::read_to_string(feed.kept("kg", &named(&message.message, "q"))).unwrap();
    // Another card's name, another token, a bad version, too large, another source's: none
    // is a message of `q`.
    std::fs::write(feed.kept("kg", &named(&message.message, "other")), &written).unwrap();
    feed.forged("kg", "1800000001-00000000000000a1", &|record| {
        record["v"] = 2.into()
    });
    feed.forged("kg", "1800000001-00000000000000a2", &|record| {
        record["text"] = "x".repeat(RECORD_MAX_BYTES as usize).into()
    });
    feed.forged("kg", "1800000001-00000000000000a6", &|record| {
        record["source"] = "fleet".into()
    });
    // Images not as herdr lists them: too many, a bad name, a type it never takes, too large,
    // one twice.
    let image = |sha256: &str, mime: &str, size: u64| serde_json::json!({"sha256": sha256, "mime": mime, "size": size, "name": "x.png"});
    let a = "a".repeat(64);
    let bad = [
        (0..5)
            .map(|n| image(&n.to_string().repeat(64), "image/png", 10))
            .collect::<Vec<_>>(),
        vec![image("ABC", "image/png", 10)],
        vec![image(&a, "image/gif", 10)],
        vec![image(&a, "image/png", 5 * 1024 * 1024 + 1)],
        vec![image(&a, "image/png", 10), image(&a, "image/jpeg", 10)],
    ];
    for (n, images) in bad.into_iter().enumerate() {
        feed.forged("kg", &format!("1800000001-00000000000000b{n}"), &|record| {
            record["images"] = serde_json::Value::Array(images.clone())
        });
    }
    std::fs::create_dir(feed.kept("kg", &named("1800000001-00000000000000a7", "q"))).unwrap();
    feed.forged("kg", "1800000001-00000000000000a3", &|record| {
        record["text"] = "another token's".into()
    });
    std::fs::write(
        feed.kept("kg", &named("1800000001-00000000000000a4", "q")),
        &written,
    )
    .unwrap();
    std::fs::write(
        feed.kept("kg", &format!("not-a-token@{}.json", key("q"))),
        &written,
    )
    .unwrap();
    assert_eq!(texts(&feed.all()), ["mine", "another token's"]);
    std::fs::remove_file(feed.kept("kg", &named("1800000001-00000000000000a3", "q"))).unwrap();
    #[cfg(unix)]
    {
        // A link to a record is not one.
        let token = "1800000001-00000000000000a5";
        let elsewhere = feed.root.join("record.json");
        let mut record: serde_json::Value = serde_json::from_str(&written).unwrap();
        record["message"] = token.into();
        std::fs::write(&elsewhere, record.to_string()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, feed.kept("kg", &named(token, "q"))).unwrap();
    }
    assert_eq!(texts(&feed.all()), ["mine"]);
}

#[test]
fn only_the_listed_cards_messages_are_listed() {
    let feed = Feed::new();
    let kg = legacy(&feed, "kg");
    std::fs::write(kg.join("r.json"), "{}").unwrap();
    managed(&feed, "fleet");
    feed.say("kg", "q", "about q", now());
    feed.say("kg", "r", "about r", later(1));
    feed.say("fleet", "q", "about fleet's q", later(2));
    let cards = list(&feed.feeds, now());
    let (messages, error) = listed(
        &feed.store,
        &feed.requests(),
        &cards,
        &[],
        now(),
        Instant::now() + LOCK_WAIT,
    );
    assert_eq!(error, None);
    assert_eq!(
        texts(&messages.unwrap()),
        ["about q", "about r", "about fleet's q"]
    );
    // A card not listed (past the cap, or another source's) brings no messages; an entry of
    // the card's thread (`q/<answer>`) brings its card's.
    let mut only = cards
        .into_iter()
        .find(|card| card.source == "kg" && card.id == "q")
        .unwrap();
    only.id = "q/1800000000-00000000000000ab".to_owned();
    assert_eq!(
        texts(
            &listed(
                &feed.store,
                &feed.requests(),
                &[only],
                &[],
                now(),
                Instant::now() + LOCK_WAIT
            )
            .0
            .unwrap()
        ),
        ["about q"]
    );
}

#[test]
fn what_a_write_cut_short_left_is_removed() {
    let feed = Feed::new();
    legacy(&feed, "kg");
    let message = feed.say("kg", "q", "kept", now());
    let temps = [
        format!(".{}.4242.tmp", named("1800000001-00000000000000cd", "q")),
        format!(".{}.4242.tmp", named(&message.message, "q")),
    ];
    for temp in &temps {
        std::fs::write(feed.kept("kg", temp), "{").unwrap();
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
        std::fs::write(feed.kept("kg", name), "mine").unwrap();
    }
    for name in folders {
        std::fs::create_dir(feed.kept("kg", name)).unwrap();
    }
    feed.tick(now());
    for temp in &temps {
        assert!(!feed.kept("kg", temp).exists(), "{temp}");
    }
    for name in files.iter().chain(&folders) {
        assert!(feed.kept("kg", name).exists(), "{name}");
    }
    assert_eq!(texts(&feed.all()), ["kept"]);
}

#[test]
fn a_store_another_holds_is_left_for_the_next_tick() {
    let feed = Feed::new();
    legacy(&feed, "kg");
    feed.say("kg", "q", "old", now());
    let held = feed.hold("kg");
    feed.tick(later(KEEP_SECS));
    assert_eq!(std::fs::read_dir(feed.folder("kg")).unwrap().count(), 2);
    drop(held);
    feed.tick(later(KEEP_SECS));
    assert!(feed.all().is_empty());
    // The tick makes no store, and in a source's folder no more than its lock.
    let fresh = Feed::new();
    fresh.tick(now());
    assert!(!fresh.store.exists());
    std::fs::create_dir_all(fresh.folder("kg")).unwrap();
    fresh.tick(now());
    let made: Vec<_> = std::fs::read_dir(fresh.folder("kg"))
        .unwrap()
        .map(|item| item.unwrap().file_name())
        .collect();
    assert_eq!(made, [LOCK]);
}

#[test]
fn a_source_or_card_is_found_by_its_exact_name_and_a_lookup_that_fails_is_said() {
    let feed = Feed::new();
    let kg = legacy(&feed, "kg");
    // Named otherwise only by case: not this source's card, wherever case is ignored too.
    for (source, id) in [("KG", "q"), ("kg", "Q")] {
        assert_eq!(
            feed.refused(&params(source, id, "hi")),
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
        feed.refused(&params("kg", "q", "hi")),
        "feed_card_not_found"
    );
    // A receipt's snapshot of it is.
    let snapshots = receipts::store(&kg).join(receipts::CARDS);
    std::fs::create_dir_all(snapshots.join("1800000000-00000000000000ab@q")).unwrap();
    feed.say("kg", "q", "found by its snapshot", now());
    std::fs::remove_dir_all(snapshots).unwrap();
    // So is its own kept answer.
    std::fs::write(
        kg.join(STATE_DIR)
            .join("1800000000-00000000000000ab@q.json"),
        "{}",
    )
    .unwrap();
    feed.say("kg", "q", "found", now());
    // A `.herdr` that is a file holds no record of it, and a source that is a file is none.
    let plain = legacy(&feed, "plain");
    std::fs::remove_file(plain.join("q.json")).unwrap();
    std::fs::write(plain.join(STATE_DIR), "not a folder").unwrap();
    std::fs::write(feed.feeds.join("file"), "not a folder").unwrap();
    for source in ["plain", "file"] {
        assert_eq!(
            feed.refused(&params(source, "q", "hi")),
            "feed_card_not_found",
            "{source}"
        );
    }
    #[cfg(unix)]
    {
        // A card that is a link to a file is one.
        let linked = legacy(&feed, "linked");
        std::fs::rename(linked.join("q.json"), feed.root.join("card.json")).unwrap();
        std::os::unix::fs::symlink(feed.root.join("card.json"), linked.join("q.json")).unwrap();
        feed.say("linked", "q", "found through its link", now());
        // A lookup that fails is not "no card".
        let broken = legacy(&feed, "broken");
        std::fs::remove_file(broken.join("q.json")).unwrap();
        let state = broken.join(STATE_DIR);
        std::fs::create_dir(&state).unwrap();
        let _mode = Mode::set(&state, 0o000, 0o700);
        if std::fs::read_dir(&state).is_err() {
            assert_eq!(
                feed.refused(&params("broken", "q", "hi")),
                "feed_read_failed"
            );
        }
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
    let feed = Feed::new();
    legacy(&feed, "kg");
    feed.say("kg", "q", "kept", now());
    let folder = feed.folder("kg");
    let _mode = Mode::set(&folder, 0o000, 0o700);
    if std::fs::read_dir(&folder).is_ok() {
        return; // Root reads it anyway.
    }
    assert_eq!(
        feed.about("kg", "q", now()).unwrap_err().code,
        "feed_read_failed"
    );
    let (messages, error) = feed.listing(now());
    assert!(messages.unwrap().is_empty());
    assert!(error.is_some_and(|error| error.contains("kg")));
    assert!(discuss(
        &feed.feeds,
        &feed.store,
        &feed.requests(),
        &params("kg", "q", "hi"),
        None,
        now()
    )
    .is_err());
}

#[cfg(unix)]
#[test]
fn a_record_that_cant_be_read_is_said_and_nothing_is_written_past_it() {
    let feed = Feed::new();
    let kg = legacy(&feed, "kg");
    let message = feed.say("kg", "q", "kept", now());
    let record = feed.kept("kg", &named(&message.message, "q"));
    let _mode = Mode::set(&record, 0o000, 0o600);
    if std::fs::read(&record).is_ok() {
        return; // Root reads it anyway.
    }
    assert_eq!(
        feed.about("kg", "q", now()).unwrap_err().code,
        "feed_read_failed"
    );
    assert_eq!(feed.refused(&params("kg", "q", "hi")), "feed_read_failed");
    // Another card's messages are not held up by it.
    std::fs::write(kg.join("r.json"), "{}").unwrap();
    feed.say("kg", "r", "another card", later(1));
    assert_eq!(
        texts(&feed.about("kg", "r", later(1)).unwrap()),
        ["another card"]
    );
    // Once its name says it is past its time, it is not read, and blocks nothing; the tick
    // removes it unread.
    assert!(feed
        .about("kg", "q", later(KEEP_SECS + 1))
        .unwrap()
        .is_empty());
    feed.say("kg", "q", "new", later(KEEP_SECS + 1));
    feed.tick(later(KEEP_SECS + 1));
    assert!(!record.exists());
}

#[cfg(unix)]
#[test]
fn a_store_name_herdr_would_never_write_blocks_nothing() {
    let feed = Feed::new();
    legacy(&feed, "kg");
    feed.say("kg", "q", "first", now());
    // A legal name on unix that is no plain file name.
    std::fs::write(feed.kept("kg", "odd\\name"), "mine").unwrap();
    feed.say("kg", "q", "second", later(1));
    assert_eq!(
        texts(&feed.about("kg", "q", now()).unwrap()),
        ["first", "second"]
    );
    feed.tick(later(KEEP_SECS + 1));
    assert!(feed.all().is_empty());
    assert!(feed.kept("kg", "odd\\name").exists());
}

#[test]
fn any_card_feed_list_lists_takes_messages_however_long_its_id() {
    let feed = Feed::new();
    // 240 bytes: longer than any record name could carry with a token beside it.
    let long = "名".repeat(80);
    let kg = legacy(&feed, "kg");
    std::fs::write(kg.join(format!("{long}.json")), r#"{"title":"long"}"#).unwrap();
    let odd_source = if cfg!(windows) { "a b" } else { "a\\b" };
    let odd_card = if cfg!(windows) { "c d" } else { "c\\d" };
    let odd = legacy(&feed, odd_source);
    std::fs::write(odd.join(format!("{odd_card}.json")), r#"{"title":"odd"}"#).unwrap();
    let cards = list(&feed.feeds, now());
    for (source, id) in [("kg", long.as_str()), (odd_source, odd_card)] {
        assert!(
            cards
                .iter()
                .any(|card| card.source == source && card.id == id),
            "{source}/{id} is listed"
        );
        let message = feed.say(source, id, "about it", now());
        assert_eq!((message.source.as_str(), message.id.as_str()), (source, id));
        assert_eq!(texts(&feed.about(source, id, now()).unwrap()), ["about it"]);
    }
    let (messages, error) = listed(
        &feed.store,
        &feed.requests(),
        &cards,
        &[],
        now(),
        Instant::now() + LOCK_WAIT,
    );
    assert_eq!(error, None);
    assert_eq!(messages.unwrap().len(), 2);
    // Each name in the store is short whatever the source or card.
    for path in tree(&feed.store) {
        assert!(path.file_name().unwrap().len() <= 80, "{}", path.display());
    }
    let too_long = "x".repeat(NAME_MAX_BYTES + 1);
    assert_eq!(
        feed.refused(&params("kg", &too_long, "hi")),
        "invalid_params"
    );
}

#[test]
fn a_card_shows_only_its_newest_messages_wherever_they_are_read() {
    let feed = Feed::new();
    legacy(&feed, "kg");
    let base = 1_800_000_000_000_000_000_i64;
    // One more than a card keeps, as a write whose trimming failed leaves them.
    let tokens: Vec<String> = (0..=MAX_PER_CARD)
        .map(|n| format!("1800000000-{n:016x}"))
        .collect();
    for (n, token) in tokens.iter().enumerate() {
        feed.forged("kg", token, &|record| {
            record["text"] = token.as_str().into();
            record["sent"] = (base + n as i64).into();
        });
    }
    let shown = feed.about("kg", "q", now()).unwrap();
    assert_eq!(shown.len(), MAX_PER_CARD);
    assert_eq!(shown[0].message, tokens[1], "the oldest is not shown");
    assert_eq!(
        feed.listing(now()).0.unwrap(),
        shown[MAX_PER_CARD - LIST_PER_CARD..]
    );
    // The tick removes it, though none is old.
    feed.tick(now());
    assert!(!feed.kept("kg", &named(&tokens[0], "q")).exists());
    assert!(feed.kept("kg", &named(&tokens[1], "q")).exists());
    assert_eq!(feed.about("kg", "q", now()).unwrap(), shown);
    // A message sent with the clock behind all of them is refused, and nothing goes.
    assert_eq!(
        discuss(
            &feed.feeds,
            &feed.store,
            &feed.requests(),
            &params("kg", "q", "late"),
            None,
            later(-60)
        )
        .unwrap_err()
        .code,
        "feed_write_failed"
    );
    assert_eq!(feed.about("kg", "q", now()).unwrap(), shown);
    // One sent now takes the oldest's place.
    feed.say("kg", "q", "now", later(1));
    let shown = feed.about("kg", "q", now()).unwrap();
    assert_eq!(shown.len(), MAX_PER_CARD);
    assert_eq!(shown[0].message, tokens[2]);
    assert!(!feed.kept("kg", &named(&tokens[1], "q")).exists());
}

#[cfg(target_os = "macos")]
#[test]
fn nothing_kept_inherits_access_from_above_it() {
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
    let feed = Feed::new();
    legacy(&feed, "kg");
    // A state folder that passes access on to all made in it.
    let state = feed.store.parent().unwrap();
    std::fs::create_dir_all(state).unwrap();
    assert!(Command::new("chmod")
        .args([
            "+a",
            "everyone allow read,write,file_inherit,directory_inherit"
        ])
        .arg(state)
        .status()
        .unwrap()
        .success());
    let message = feed.say("kg", "q", "private", now());
    for path in [
        feed.kept("kg", &named(&message.message, "q")),
        feed.kept("kg", LOCK),
    ] {
        assert!(acl(&path).is_empty(), "{} inherited access", path.display());
    }
}

#[cfg(unix)]
#[test]
fn a_store_is_owner_only_however_it_was_made() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let feed = Feed::new();
    legacy(&feed, "kg");
    // The tick, coming first to a store made otherwise, leaves it be.
    std::fs::create_dir_all(&feed.store).unwrap();
    std::fs::set_permissions(&feed.store, std::fs::Permissions::from_mode(0o755)).unwrap();
    feed.tick(now());
    assert_eq!(mode(&feed.store), 0o755);
    // The first message makes it the owner's alone.
    let message = feed.say("kg", "q", "private", now());
    assert_eq!(mode(&feed.store), 0o700);
    assert_eq!(mode(&feed.folder("kg")), 0o700);
    assert_eq!(mode(&feed.kept("kg", &named(&message.message, "q"))), 0o600);
    assert_eq!(mode(&feed.kept("kg", LOCK)), 0o600);
}

#[test]
fn a_reader_reads_the_store_whole_never_halfway_through_a_change() {
    let feed = Feed::new();
    legacy(&feed, "kg");
    feed.say("kg", "q", "first", now());
    let held = feed.hold("kg");
    let (sent, read) = std::sync::mpsc::channel();
    let reader = {
        let (feeds, store, requests) = (feed.feeds.clone(), feed.store.clone(), feed.requests());
        std::thread::spawn(move || {
            let _ = sent.send(about(&feeds, &store, &requests, "kg", "q", now()));
        })
    };
    assert!(
        read.recv_timeout(Duration::from_millis(300)).is_err(),
        "a reader waits while the store is changed"
    );
    drop(held);
    let messages = read.recv().unwrap().unwrap();
    assert_eq!(texts(&messages), ["first"]);
    reader.join().unwrap();
}

#[test]
fn a_message_past_its_time_is_not_served_though_it_is_still_there() {
    let feed = Feed::new();
    legacy(&feed, "kg");
    let message = feed.say("kg", "q", "old", now());
    let at = later(KEEP_SECS);
    assert!(feed.about("kg", "q", at).unwrap().is_empty());
    assert_eq!(feed.listing(at).0, Some(Vec::new()));
    assert!(feed.kept("kg", &named(&message.message, "q")).exists());
    assert_eq!(
        texts(&feed.about("kg", "q", later(KEEP_SECS - 1)).unwrap()),
        ["old"]
    );
}

#[test]
fn the_listing_carries_each_cards_newest_messages_and_feed_messages_all_of_them() {
    let feed = Feed::new();
    let kg = legacy(&feed, "kg");
    std::fs::write(kg.join("r.json"), "{}").unwrap();
    let count = LIST_PER_CARD + 5;
    for n in 0..count {
        feed.say(
            "kg",
            "q",
            &n.to_string(),
            now() + time::Duration::milliseconds(n as i64),
        );
    }
    feed.say("kg", "r", "r's", now());
    let all = feed.about("kg", "q", now()).unwrap();
    assert_eq!(all.len(), count);
    let listed = feed.listing(now()).0.unwrap();
    assert_eq!(listed.len(), LIST_PER_CARD + 1);
    assert_eq!(texts(&listed)[0], "r's");
    assert_eq!(listed[1..], all[count - LIST_PER_CARD..]);
}

#[cfg(unix)]
#[test]
fn only_a_regular_file_of_the_owners_is_opened_as_a_record() {
    let feed = Feed::new();
    std::fs::create_dir_all(&feed.store).unwrap();
    let fifo = feed.store.join("fifo");
    assert!(std::process::Command::new("mkfifo")
        .arg(&fifo)
        .status()
        .unwrap()
        .success());
    let file = feed.store.join("file");
    std::fs::write(&file, "{}").unwrap();
    let link = feed.store.join("link");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    // Neither waited on nor followed.
    for path in [&fifo, &link, &feed.store] {
        assert_eq!(
            crate::platform::open_own_file(path, false)
                .unwrap_err()
                .kind(),
            std::io::ErrorKind::InvalidData,
            "{}",
            path.display()
        );
    }
    assert!(crate::platform::open_own_file(&file, true).is_ok());
    assert!(
        read(&fifo, &|_| true, &key("q"), "1800000000-00000000000000ab")
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_host_that_keeps_messages_always_says_so_in_the_listing() {
    let feed = Feed::new();
    assert_eq!(
        listed(
            &feed.store,
            &feed.requests(),
            &[],
            &[],
            now(),
            Instant::now() + LOCK_WAIT
        ),
        (Some(Vec::new()), None)
    );
    legacy(&feed, "kg");
    assert_eq!(feed.listing(now()), (Some(Vec::new()), None));
}

#[test]
fn a_request_waits_only_so_long_for_sources_held_by_another_all_together() {
    let feed = Feed::new();
    let busy = ["a", "b", "c"];
    for source in busy.iter().chain(&["free"]) {
        legacy(&feed, source);
        feed.say(source, "q", source, now());
    }
    let held: Vec<File> = busy.iter().map(|source| feed.hold(source)).collect();
    let started = Instant::now();
    assert_eq!(
        feed.about("a", "q", now()).unwrap_err().code,
        "feed_read_failed"
    );
    assert!(started.elapsed() >= LOCK_WAIT);
    assert_eq!(feed.refused(&params("a", "q", "hi")), "feed_write_failed");
    // A listing waits for them all at once, not for each in turn, and still lists the
    // sources free to be read.
    let started = Instant::now();
    let (messages, error) = feed.listing(now());
    let waited = started.elapsed();
    assert!(waited >= LOCK_WAIT, "{waited:?}");
    assert!(waited < LOCK_WAIT * 2, "{waited:?}");
    assert_eq!(texts(&messages.unwrap()), ["free"]);
    let error = error.unwrap();
    for source in busy {
        assert!(error.contains(&format!("{source}: busy")), "{error}");
    }
    drop(held);
    assert_eq!(feed.listing(now()).0.unwrap().len(), 4);
}

#[test]
fn a_publishers_reply_shows_on_the_answer_while_it_keeps_the_card() {
    let feed = Feed::new();
    let fleet = managed(&feed, "fleet");
    answer(&feed, "fleet", Some("g1"), now());
    let message = feed.say("fleet", "q", "Why staging first?", later(1));
    let card = |generation: &str| {
        serde_json::json!({
            "title": "Ship?",
            "receipt_generation": generation,
            "actions": [{"id": "yes", "label": "Yes"}],
            "history": [{
                "at": "2027-01-15T08:00:05Z",
                "kind": "reply",
                "text": "Staging catches the migration.",
                "re": message.message,
            }],
        })
        .to_string()
    };
    // The publisher answers the message on the card it keeps under the generation answered.
    std::fs::write(fleet.join("q.json"), card("g1")).unwrap();
    let answered = |at| {
        list(&feed.feeds, at)
            .into_iter()
            .find(|card| card.source == "fleet" && card.id.starts_with("q/"))
            .unwrap()
    };
    let shown = answered(later(2));
    assert_eq!(shown.history.len(), 1);
    assert_eq!(
        shown.history[0].re.as_deref(),
        Some(message.message.as_str())
    );
    // The card is still the one the owner answered.
    assert_eq!(shown.card.as_deref(), Some(CARD));
    // So it stays once the asker says it is done.
    let token = shown.answer.clone().unwrap();
    crate::api::feed::record_receipt(
        &feed.feeds,
        "fleet/q",
        &token,
        FeedReceiptStatus::Done,
        "shipped",
        "fleet",
        later(3),
    )
    .unwrap();
    assert_eq!(answered(later(4)).history, shown.history);
    // Asked again under another generation: the answer has the history it had when answered,
    // and the new question the publisher's.
    std::fs::write(fleet.join("q.json"), card("g2")).unwrap();
    assert!(answered(later(5)).history.is_empty());
    let asked = list(&feed.feeds, later(5))
        .into_iter()
        .find(|card| card.source == "fleet" && card.id == "q")
        .unwrap();
    assert_eq!(asked.history, shown.history);
}

#[cfg(unix)]
#[test]
fn a_store_or_source_folder_that_is_no_folder_of_the_owners_is_never_followed() {
    use std::os::unix::fs::PermissionsExt;
    let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    let set = |path: &Path, mode: u32| {
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
    };
    let feed = Feed::new();
    legacy(&feed, "kg");
    std::fs::create_dir_all(feed.store.parent().unwrap()).unwrap();
    // A file where the store goes: refused, and left as it was.
    std::fs::write(&feed.store, "mine").unwrap();
    set(&feed.store, 0o644);
    assert_eq!(feed.refused(&params("kg", "q", "hi")), "feed_write_failed");
    assert_eq!(mode(&feed.store), 0o644);
    assert_eq!(
        feed.about("kg", "q", now()).unwrap_err().code,
        "feed_read_failed"
    );
    std::fs::remove_file(&feed.store).unwrap();
    // A link to a folder elsewhere: neither followed nor changed.
    let elsewhere = feed.root.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    set(&elsewhere, 0o755);
    std::os::unix::fs::symlink(&elsewhere, &feed.store).unwrap();
    assert_eq!(feed.refused(&params("kg", "q", "hi")), "feed_write_failed");
    let (messages, error) = feed.listing(now());
    assert!(messages.unwrap().is_empty());
    assert!(error.is_some_and(|error| error.contains("kg")));
    feed.tick(now());
    assert_eq!(mode(&elsewhere), 0o755);
    assert_eq!(std::fs::read_dir(&elsewhere).unwrap().count(), 0);
    std::fs::remove_file(&feed.store).unwrap();
    // A source's folder that is a link: the same, and the tick leaves what it reaches alone.
    let message = feed.say("kg", "q", "kept", now());
    let moved = feed.root.join("moved");
    std::fs::rename(feed.folder("kg"), &moved).unwrap();
    std::os::unix::fs::symlink(&moved, feed.folder("kg")).unwrap();
    assert_eq!(feed.refused(&params("kg", "q", "hi")), "feed_write_failed");
    assert_eq!(
        feed.about("kg", "q", now()).unwrap_err().code,
        "feed_read_failed"
    );
    feed.tick(later(KEEP_SECS));
    assert!(moved.join(named(&message.message, "q")).exists());
}

#[test]
fn a_missing_lock_is_made_again_and_one_that_is_no_file_is_said() {
    let feed = Feed::new();
    legacy(&feed, "kg");
    let message = feed.say("kg", "q", "kept", now());
    // Restored without its lock: still read, and still tidied.
    std::fs::remove_file(feed.kept("kg", LOCK)).unwrap();
    assert_eq!(texts(&feed.about("kg", "q", now()).unwrap()), ["kept"]);
    std::fs::remove_file(feed.kept("kg", LOCK)).unwrap();
    assert_eq!(texts(&feed.listing(now()).0.unwrap()), ["kept"]);
    std::fs::remove_file(feed.kept("kg", LOCK)).unwrap();
    feed.tick(later(KEEP_SECS));
    assert!(!feed.kept("kg", &named(&message.message, "q")).exists());
    #[cfg(unix)]
    {
        // A FIFO in its place is neither waited on nor taken for a lock.
        feed.say("kg", "q", "again", now());
        std::fs::remove_file(feed.kept("kg", LOCK)).unwrap();
        assert!(std::process::Command::new("mkfifo")
            .arg(feed.kept("kg", LOCK))
            .status()
            .unwrap()
            .success());
        let started = Instant::now();
        assert_eq!(
            feed.about("kg", "q", now()).unwrap_err().code,
            "feed_read_failed"
        );
        assert_eq!(feed.refused(&params("kg", "q", "hi")), "feed_write_failed");
        let (_, error) = feed.listing(now());
        assert!(error.is_some_and(|error| error.contains("lock")));
        feed.tick(now());
        assert!(started.elapsed() < LOCK_WAIT);
    }
}

#[cfg(unix)]
#[test]
fn a_lock_restored_read_only_still_lets_messages_be_read() {
    use std::os::unix::fs::PermissionsExt as _;
    let feed = Feed::new();
    legacy(&feed, "kg");
    feed.say("kg", "q", "kept", now());
    let lock = feed.kept("kg", LOCK);
    std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o400)).unwrap();
    // Readers only read the lock and share it.
    assert_eq!(texts(&feed.about("kg", "q", now()).unwrap()), ["kept"]);
    let (messages, error) = feed.listing(now());
    assert_eq!(texts(&messages.unwrap()), ["kept"]);
    assert_eq!(error, None);
    // A writer opens it to write as well, and says it can't rather than keep a message
    // unlocked: unless the test runs as root, which writes any file.
    // SAFETY: geteuid takes no pointers and has no preconditions.
    if unsafe { libc::geteuid() } != 0 {
        assert_eq!(feed.refused(&params("kg", "q", "hi")), "feed_write_failed");
    }
    assert_eq!(texts(&feed.about("kg", "q", now()).unwrap()), ["kept"]);
}

#[test]
fn a_message_on_a_request_waits_with_it_and_goes_with_the_card_that_takes_it_on() {
    let feed = Feed::new();
    for source in ["fleet", "kg"] {
        std::fs::create_dir_all(feed.feeds.join(source)).unwrap();
    }
    let request = requests::create(
        &feed.feeds,
        &feed.requests(),
        &crate::api::schema::FeedCreateParams {
            source: "fleet".into(),
            title: "look into it".into(),
            body: String::new(),
            images: None,
        },
        None,
        now(),
    )
    .unwrap();
    let token = request.request.clone();
    // Nothing has taken it on: it takes a message, listed while the request is.
    let early = feed.say("fleet", &token, "and this too", later(1));
    assert_eq!((&early.source, &early.id), (&request.source, &token));
    assert_eq!(
        texts(&feed.about("fleet", &token, now()).unwrap()),
        ["and this too"]
    );
    let listing = |waiting: &[FeedRequest]| {
        let cards = list(&feed.feeds, now());
        let by = Instant::now() + LOCK_WAIT;
        let (messages, error) = listed(&feed.store, &feed.requests(), &cards, waiting, now(), by);
        assert_eq!(error, None);
        messages.unwrap()
    };
    assert_eq!(
        texts(&listing(std::slice::from_ref(&request))),
        ["and this too"]
    );
    assert!(listing(&[]).is_empty());
    // Not one of another source, nor one herdr never kept.
    let gone = "1800000000-0123456789abcdef";
    for (source, id) in [
        ("kg", token.as_str()),
        ("fleet", gone),
        ("fleet", "../fleet"),
    ] {
        assert!(["feed_card_not_found", "invalid_params"]
            .contains(&feed.refused(&params(source, id, "x")).as_str()));
    }
    // A card takes it on, here another source's: the message is read with the card's own, and
    // so is one a device that still showed the request sends after.
    let card = serde_json::json!({"title": "on it", "from": format!("owner/{token}")});
    std::fs::write(feed.feeds.join("kg").join("q.json"), card.to_string()).unwrap();
    let own = feed.say("kg", "q", "about the card", later(2));
    let late = feed.say("fleet", &token, "sent as it was taken", later(3));
    let all = [early.clone(), own, late.clone()];
    assert_eq!(feed.about("kg", "q", now()).unwrap(), all);
    assert_eq!(listing(&[]), all);
    assert_eq!(feed.about("fleet", &token, now()).unwrap(), [early, late]);
    // So are they once the card is answered and its publisher takes its file away, in receipt
    // mode or not.
    for (source, generation) in [("old", None), ("managed", Some("g1"))] {
        let folder = feed.feeds.join(source);
        std::fs::create_dir_all(&folder).unwrap();
        let mut card: serde_json::Value = serde_json::from_str(CARD).unwrap();
        card["from"] = format!("owner/{token}").into();
        if generation.is_some() {
            std::fs::write(folder.join(".receipt-mode"), b"").unwrap();
        } else {
            card.as_object_mut().unwrap().remove("receipt_generation");
        }
        std::fs::write(folder.join("q.json"), card.to_string()).unwrap();
        answer(&feed, source, generation, now());
        for file in ["q.json", "q.reply.json"] {
            let _ = std::fs::remove_file(folder.join(file));
        }
        assert_eq!(
            texts(&feed.about(source, "q", now()).unwrap()),
            ["and this too", "sent as it was taken"],
            "{source}"
        );
    }
}
