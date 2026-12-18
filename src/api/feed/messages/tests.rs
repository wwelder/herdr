use std::path::{Path, PathBuf};

use time::OffsetDateTime;

use super::super::{act, list, pending_count, HANDLER_TIMEOUT, REPLY_SUFFIX};
use super::*;
use crate::api::schema::{FeedActParams, FeedImageUpload, FeedState};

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

fn params(source: &str, id: &str, text: &str) -> FeedDiscussParams {
    FeedDiscussParams {
        source: source.to_owned(),
        id: id.to_owned(),
        text: text.to_owned(),
        generation: None,
        images: Vec::new(),
    }
}

fn say(dir: &Path, source: &str, id: &str, text: &str, at: OffsetDateTime) -> FeedMessage {
    discuss(dir, &params(source, id, text), None, HANDLER_TIMEOUT, at)
        .unwrap()
        .0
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

/// Every message kept under `dir`: by source, each source's oldest first.
fn all(dir: &Path) -> Vec<FeedMessage> {
    let sources = names(dir);
    let sources: Vec<&str> = sources.iter().map(String::as_str).collect();
    gather(dir, &sources, &|_, _| true)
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
    let message = discuss(
        dir,
        &FeedDiscussParams {
            generation: Some("g1".to_owned()),
            ..params("fleet", "q", "Why staging first?")
        },
        None,
        HANDLER_TIMEOUT,
        now() + time::Duration::milliseconds(300),
    )
    .unwrap();
    assert_eq!(message.1, None, "no on-message: nothing ran");
    let message = message.0;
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
    tick(dir, later(3600));
    assert!(!path(&fleet, "q", &message.message, ".wake").exists());
    assert!(!path(&fleet, "q", &message.message, ".lock").exists());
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
            discuss(dir, &params(source, id, "hi"), None, HANDLER_TIMEOUT, now())
                .unwrap_err()
                .code,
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
        assert_eq!(
            discuss(dir, &bad, None, HANDLER_TIMEOUT, now())
                .unwrap_err()
                .code,
            "invalid_params",
            "{bad:?}"
        );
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
fn a_card_takes_at_most_its_share_of_messages() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    legacy(dir, "kg");
    std::fs::write(dir.join("kg").join("other.json"), "{}").unwrap();
    say(dir, "kg", "q", "0", now());
    // A folder named as a record of `q` is not one of its messages.
    std::fs::create_dir(path(
        &dir.join("kg"),
        "q",
        "1800000001-00000000000000a7",
        ".json",
    ))
    .unwrap();
    for n in 1..MAX_PER_CARD {
        say(dir, "kg", "q", &n.to_string(), now());
    }
    assert_eq!(
        discuss(
            dir,
            &params("kg", "q", "one more"),
            None,
            HANDLER_TIMEOUT,
            now()
        )
        .unwrap_err()
        .code,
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
    let (message, output) = discuss(
        dir,
        &params("kg", "q", "Why?"),
        None,
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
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
    assert_eq!(arg, path(&kg, "q", &message.message, ".json"));
    let wake = message.wake.unwrap();
    assert_eq!(wake.status, FeedWakeStatus::Woken);
    assert_eq!((wake.attempts, wake.detail.as_deref()), (1, Some("seen")));
    // Woken once: the tick leaves it alone.
    std::fs::remove_file(kg.join("got.json")).unwrap();
    tick(dir, later(3600));
    assert!(!kg.join("got.json").exists());
}

#[cfg(unix)]
#[test]
fn a_failed_wake_is_tried_again_until_it_works_and_given_up_after_a_day() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    install(&kg.join("on-message"), "#!/bin/sh\necho busy >&2\nexit 1\n");
    let (message, output) =
        discuss(dir, &params("kg", "q", "hi"), None, HANDLER_TIMEOUT, now()).unwrap();
    assert!(output.is_some_and(|output| output.contains("on-message failed")));
    let wake = |dir: &Path| about(dir, "kg", "q").unwrap()[0].wake.clone().unwrap();
    assert_eq!(message.wake.unwrap().attempts, 1);
    tick(dir, later(30));
    assert_eq!(wake(dir).attempts, 1, "not due yet");
    tick(dir, later(61));
    assert_eq!(
        (wake(dir).status, wake(dir).attempts),
        (FeedWakeStatus::Pending, 2)
    );
    install(&kg.join("on-message"), "#!/bin/sh\necho ok\n");
    tick(dir, later(61 + 121));
    assert_eq!(
        (wake(dir).status, wake(dir).attempts),
        (FeedWakeStatus::Woken, 3)
    );
    // After a day it is given up without running the program again, whatever it would do.
    let give_up = super::super::receipts::WAKE_GIVE_UP_SECS;
    install(&kg.join("on-message"), "#!/bin/sh\nexit 1\n");
    std::fs::remove_dir_all(store(&kg)).unwrap();
    say(dir, "kg", "q", "again", now());
    install(&kg.join("on-message"), "#!/bin/sh\ntouch ran\n");
    tick(dir, later(give_up + 1));
    assert_eq!(
        (wake(dir).status, wake(dir).attempts),
        (FeedWakeStatus::Failed, 1)
    );
    tick(dir, later(give_up + 4000));
    assert_eq!(wake(dir).attempts, 1, "a failed wake is not tried again");
    assert!(!kg.join("ran").exists());
    // The first wake runs however late: a message whose server stopped before its first
    // attempt began is woken once when a server runs again.
    let token = about(dir, "kg", "q").unwrap()[0].message.clone();
    std::fs::write(
        path(&kg, "q", &token, ".wake"),
        serde_json::to_vec(&super::super::receipts::first_wake(now())).unwrap(),
    )
    .unwrap();
    tick(dir, later(3 * give_up));
    assert!(kg.join("ran").exists());
    assert_eq!(
        (wake(dir).status, wake(dir).attempts),
        (FeedWakeStatus::Woken, 1)
    );
}

/// A whole 2x2 PNG.
const PNG: &[u8] = b"\x89PNG\x0d\x0a\x1a\x0a\x00\x00\x00\x0dIHDR\x00\x00\x00\x02\x00\x00\x00\x02\x08\x02\x00\x00\x00\xfd\xd4\x9as\x00\x00\x00\x11IDATx\xdac\xf8\xcf\xc0\x00D\x0c`\xf2?\x00\x1b\xf2\x03\xfd\x8e\x08\xd4\xaf\x00\x00\x00\x00IEND\xaeB`\x82";

fn pending_png(dir: &Path, root: &Path, source: &str) -> PendingImages {
    std::fs::create_dir_all(root.join("staging")).unwrap();
    std::fs::write(root.join("staging").join("u1"), PNG).unwrap();
    let staging = root.join("staging");
    images::claim_with(
        dir,
        source,
        &[FeedImageUpload {
            upload_id: "u1".to_owned(),
            name: "shot.png".to_owned(),
        }],
        move |id| Some(staging.join(id)),
    )
    .unwrap()
}

#[test]
fn a_messages_images_are_its_own() {
    let root = TestDir::new();
    let feeds = root.0.join("feeds");
    std::fs::create_dir(&feeds).unwrap();
    let dir = feeds.as_path();
    legacy(dir, "kg");
    let pending = pending_png(dir, &root.0, "kg");
    let (message, _) = discuss(
        dir,
        &params("kg", "q", "see this"),
        Some(&pending),
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
    assert_eq!(message.images.len(), 1);
    let image = &message.images[0];
    assert_eq!(
        (image.mime.as_str(), image.name.as_str()),
        ("image/png", "shot.png")
    );
    assert_eq!(about(dir, "kg", "q").unwrap()[0].images, message.images);
    let (mime, size, bytes) =
        images::chunk(dir, "kg", "q", Some(&message.message), &image.sha256, 0).unwrap();
    assert_eq!(
        (mime, size, bytes.as_slice()),
        ("image/png", PNG.len() as u64, PNG)
    );
    // Not the card's: its question holds no images, and none of the message's are served
    // as the question's.
    assert!(list(dir, now())[0].images.is_empty());
    assert_eq!(
        images::chunk(dir, "kg", "q", None, &image.sha256, 0)
            .unwrap_err()
            .code,
        "not_found"
    );
    assert_eq!(
        images::chunk(dir, "kg", "q", Some("1-x@y"), &image.sha256, 0)
            .unwrap_err()
            .code,
        "invalid_params"
    );
    // Images taken for another source are not a message's.
    managed(dir, "fleet");
    let pending = pending_png(dir, &root.0, "fleet");
    assert_eq!(
        discuss(
            dir,
            &params("kg", "q", "wrong images"),
            Some(&pending),
            HANDLER_TIMEOUT,
            now()
        )
        .unwrap_err()
        .code,
        "feed_write_failed"
    );
    assert!(pending.dir.exists());
    pending.discard();
    assert_eq!(about(dir, "kg", "q").unwrap().len(), 1);
    // A message that isn't kept takes its images with it.
    let pending = pending_png(dir, &root.0, "kg");
    let refused = discuss(
        dir,
        &params("kg", "gone", "lost"),
        Some(&pending),
        HANDLER_TIMEOUT,
        now(),
    );
    assert!(refused.is_err());
    pending.discard();
    assert!(!pending.dir.exists());
}

#[test]
fn messages_go_once_they_are_old_and_nothing_of_their_card_is_left() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let pending = pending_png(dir, &root.0, "kg");
    let (message, _) = discuss(
        dir,
        &params("kg", "q", "kept a while"),
        Some(&pending),
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
    let month = KEEP_SECS + 60;
    tick(dir, later(month));
    assert_eq!(all(dir).len(), 1, "its card is still there");
    std::fs::remove_file(kg.join("q.json")).unwrap();
    tick(dir, later(KEEP_SECS - 60));
    assert_eq!(all(dir).len(), 1, "not old enough yet");
    tick(dir, later(month));
    assert!(all(dir).is_empty());
    assert!(!folder(&kg, "q", &message.message).exists());
    assert!(!path(&kg, "q", &message.message, ".json").exists());
}

#[test]
fn a_record_herdr_did_not_write_is_not_listed() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let message = say(dir, "kg", "q", "mine", now());
    let store = store(&kg);
    // Another card's name, another token, a bad version, too large: none is a message of
    // `q`.
    let written = std::fs::read_to_string(path(&kg, "q", &message.message, ".json")).unwrap();
    std::fs::write(
        store.join(format!("{}@other.json", message.message)),
        &written,
    )
    .unwrap();
    let as_token = |token: &str, change: &dyn Fn(&mut serde_json::Value)| {
        let mut record: serde_json::Value = serde_json::from_str(&written).unwrap();
        record["message"] = token.into();
        change(&mut record);
        std::fs::write(path(&kg, "q", token, ".json"), record.to_string()).unwrap();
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
    // A folder named as a record is neither a message nor counted as one.
    std::fs::create_dir(path(&kg, "q", "1800000001-00000000000000a7", ".json")).unwrap();
    as_token("1800000001-00000000000000a3", &|record| {
        record["text"] = "another token's".into()
    });
    std::fs::write(store.join("1800000001-00000000000000a4@q.json"), &written).unwrap();
    std::fs::write(store.join("not-a-token@q.json"), &written).unwrap();
    assert_eq!(texts(&all(dir)), ["mine", "another token's"]);
    std::fs::remove_file(path(&kg, "q", "1800000001-00000000000000a3", ".json")).unwrap();
    #[cfg(unix)]
    {
        // A link to a record is not one.
        let token = "1800000001-00000000000000a5";
        let elsewhere = dir.join("record.json");
        let mut record: serde_json::Value = serde_json::from_str(&written).unwrap();
        record["message"] = token.into();
        std::fs::write(&elsewhere, record.to_string()).unwrap();
        std::os::unix::fs::symlink(&elsewhere, path(&kg, "q", token, ".json")).unwrap();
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
    assert_eq!(
        texts(&listed(dir, &cards)),
        ["about q", "about r", "about fleet's q"]
    );
    // A card not listed (past the cap, or another source's) brings no messages; an entry of
    // the card's thread (`q/<answer>`) brings its card's.
    let mut only = cards
        .into_iter()
        .find(|card| card.source == "kg" && card.id == "q")
        .unwrap();
    only.id = "q/1800000000-00000000000000ab".to_owned();
    assert_eq!(texts(&listed(dir, &[only])), ["about q"]);
}

#[test]
fn what_a_discuss_cut_short_left_is_swept() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let kept = say(dir, "kg", "q", "kept", now());
    std::fs::create_dir(folder(&kg, "q", &kept.message)).unwrap();
    std::fs::write(path(&kg, "q", &kept.message, ".wake"), "{}").unwrap();
    let cut = "1800000001-00000000000000cd";
    std::fs::create_dir(folder(&kg, "q", cut)).unwrap();
    std::fs::write(folder(&kg, "q", cut).join("image"), PNG).unwrap();
    std::fs::write(path(&kg, "q", cut, ".wake"), "{}").unwrap();
    std::fs::write(path(&kg, "q", cut, ".lock"), "").unwrap();
    // Folders named like a lock or a wake are images folders (of cards `q.lock`, `q.wake.d`).
    std::fs::create_dir(path(&kg, "q", cut, ".wake.d")).unwrap();
    std::fs::create_dir(store(&kg).join("1800000001-00000000000000ce@q.lock")).unwrap();
    // Temp files of writes that never finished.
    let temps = [
        format!(".{cut}@q.json.4242.tmp"),
        format!(".{}@q.wake.4242.tmp", kept.message),
    ];
    for temp in &temps {
        std::fs::write(store(&kg).join(temp), "{").unwrap();
    }
    // Not herdr's: left alone.
    std::fs::write(store(&kg).join("notes.txt"), "mine").unwrap();
    std::fs::create_dir(store(&kg).join("x@q")).unwrap();
    std::fs::create_dir(store(&kg).join("2026-12@notes")).unwrap();
    std::fs::create_dir(store(&kg).join("1-@notes")).unwrap();
    std::fs::write(store(&kg).join(".notes.4242.tmp"), "mine").unwrap();
    tick(dir, now());
    assert!(!path(&kg, "q", cut, ".wake.d").exists());
    assert!(!store(&kg)
        .join("1800000001-00000000000000ce@q.lock")
        .exists());
    for temp in &temps {
        assert!(!store(&kg).join(temp).exists(), "{temp}");
    }
    for mine in ["2026-12@notes", "1-@notes", ".notes.4242.tmp"] {
        assert!(store(&kg).join(mine).exists(), "{mine}");
    }
    assert!(!folder(&kg, "q", cut).exists());
    assert!(!path(&kg, "q", cut, ".wake").exists());
    assert!(!path(&kg, "q", cut, ".lock").exists());
    assert!(folder(&kg, "q", &kept.message).exists());
    assert!(path(&kg, "q", &kept.message, ".wake").exists());
    assert!(store(&kg).join("notes.txt").exists());
    assert!(store(&kg).join("x@q").exists());
    assert_eq!(texts(&all(dir)), ["kept"]);
}

#[cfg(unix)]
#[test]
fn a_linked_store_is_neither_written_read_nor_swept() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    let elsewhere = root.0.join("elsewhere");
    let kept = say(dir, "kg", "q", "kept", now());
    // The store moved elsewhere and linked back: its message and a folder like a leftover.
    std::fs::rename(store(&kg), &elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, store(&kg)).unwrap();
    let leftover = elsewhere.join("1800000001-00000000000000cd@q");
    std::fs::create_dir(&leftover).unwrap();
    assert!(all(dir).is_empty());
    assert_eq!(
        discuss(dir, &params("kg", "q", "hi"), None, HANDLER_TIMEOUT, now())
            .unwrap_err()
            .code,
        "feed_write_failed"
    );
    std::fs::remove_file(kg.join("q.json")).unwrap();
    tick(dir, later(KEEP_SECS + 60));
    assert!(leftover.exists());
    assert!(elsewhere.join(format!("{}@q.json", kept.message)).exists());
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

#[test]
fn a_card_is_found_by_its_records_exact_names_and_a_lookup_that_fails_is_said() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = dir.join("kg");
    std::fs::create_dir_all(kg.join(STATE_DIR)).unwrap();
    // Another card's kept answer, and a card's reply, are not card `q`.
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
        discuss(dir, &params("kg", "q", "hi"), None, HANDLER_TIMEOUT, now())
            .unwrap_err()
            .code,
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
    // A lookup that fails is not "no card".
    let broken = legacy(dir, "broken");
    std::fs::remove_file(broken.join("q.json")).unwrap();
    std::fs::write(broken.join(STATE_DIR), "not a folder").unwrap();
    assert_eq!(
        discuss(
            dir,
            &params("broken", "q", "hi"),
            None,
            HANDLER_TIMEOUT,
            now()
        )
        .unwrap_err()
        .code,
        "feed_read_failed"
    );
}

#[cfg(unix)]
#[test]
fn nothing_is_made_read_or_locked_through_a_link_or_a_fifo() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    // A linked `.herdr` gets no store made in it.
    let linked = legacy(dir, "linked");
    let elsewhere = root.0.join("elsewhere");
    std::fs::create_dir(&elsewhere).unwrap();
    std::os::unix::fs::symlink(&elsewhere, linked.join(STATE_DIR)).unwrap();
    assert_eq!(
        discuss(
            dir,
            &params("linked", "q", "hi"),
            None,
            HANDLER_TIMEOUT,
            now()
        )
        .unwrap_err()
        .code,
        "feed_write_failed"
    );
    assert!(!elsewhere.join(STORE).exists());
    // A linked store lock is not followed.
    let kg = legacy(dir, "kg");
    say(dir, "kg", "q", "first", now());
    let target = root.0.join("lock-target");
    std::fs::remove_file(store(&kg).join(".lock")).unwrap();
    std::os::unix::fs::symlink(&target, store(&kg).join(".lock")).unwrap();
    assert_eq!(
        discuss(dir, &params("kg", "q", "hi"), None, HANDLER_TIMEOUT, now())
            .unwrap_err()
            .code,
        "feed_write_failed"
    );
    assert!(!target.exists());
    std::fs::remove_file(store(&kg).join(".lock")).unwrap();
    // A FIFO or a link where a wake is kept is not waited on or read: listing goes on.
    install(&kg.join("on-message"), "#!/bin/sh\necho ok\n");
    let (message, _) = discuss(
        dir,
        &params("kg", "q", "woken"),
        None,
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
    let wake = path(&kg, "q", &message.message, ".wake");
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

#[cfg(unix)]
#[test]
fn a_message_whose_record_cant_be_removed_keeps_its_images_and_wake() {
    use std::os::unix::fs::PermissionsExt;
    let root = TestDir::new();
    let dir = root.0.as_path();
    let kg = legacy(dir, "kg");
    install(&kg.join("on-message"), "#!/bin/sh\necho ok\n");
    let pending = pending_png(dir, &root.0, "kg");
    let (message, _) = discuss(
        dir,
        &params("kg", "q", "kept"),
        Some(&pending),
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
    std::fs::remove_file(kg.join("q.json")).unwrap();
    let set = |mode: u32| {
        std::fs::set_permissions(store(&kg), std::fs::Permissions::from_mode(mode)).unwrap()
    };
    set(0o500);
    tick(dir, later(KEEP_SECS + 60));
    set(0o700);
    assert_eq!(texts(&all(dir)), ["kept"]);
    assert!(folder(&kg, "q", &message.message)
        .join(&message.images[0].sha256)
        .exists());
    assert!(path(&kg, "q", &message.message, ".wake").exists());
    tick(dir, later(KEEP_SECS + 60));
    assert!(all(dir).is_empty());
    assert!(!folder(&kg, "q", &message.message).exists());
}

#[test]
fn a_message_serves_only_the_images_its_record_lists_under_its_own_source() {
    let root = TestDir::new();
    let feeds = root.0.join("feeds");
    std::fs::create_dir(&feeds).unwrap();
    let dir = feeds.as_path();
    let kg = legacy(dir, "kg");
    let pending = pending_png(dir, &root.0, "kg");
    let (message, _) = discuss(
        dir,
        &params("kg", "q", "see this"),
        Some(&pending),
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
    let sha256 = message.images[0].sha256.clone();
    assert!(images::chunk(dir, "kg", "q", Some(&message.message), &sha256, 0).is_ok());
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&kg, dir.join("alias")).unwrap();
        assert_eq!(
            images::chunk(dir, "alias", "q", Some(&message.message), &sha256, 0)
                .unwrap_err()
                .code,
            "not_found"
        );
    }
    let record = path(&kg, "q", &message.message, ".json");
    let mut written: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&record).unwrap()).unwrap();
    written["images"] = serde_json::json!([]);
    std::fs::write(&record, written.to_string()).unwrap();
    assert_eq!(
        images::chunk(dir, "kg", "q", Some(&message.message), &sha256, 0)
            .unwrap_err()
            .code,
        "not_found"
    );
}

/// Points the config folder, so the Feed's and Gram's staging, at a scratch folder.
struct ConfigHome {
    previous: Option<std::ffi::OsString>,
    dir: TestDir,
    _lock: std::sync::MutexGuard<'static, ()>,
}

impl ConfigHome {
    fn new() -> Self {
        let lock = crate::config::test_config_env_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let dir = TestDir::new();
        let previous = std::env::var_os("XDG_CONFIG_HOME");
        std::env::set_var("XDG_CONFIG_HOME", &dir.0);
        Self {
            previous,
            dir,
            _lock: lock,
        }
    }
}

impl Drop for ConfigHome {
    fn drop(&mut self) {
        match self.previous.take() {
            Some(value) => std::env::set_var("XDG_CONFIG_HOME", value),
            None => std::env::remove_var("XDG_CONFIG_HOME"),
        }
    }
}

#[test]
fn images_uploaded_here_go_with_a_message_and_a_refused_one_discards_them() {
    use base64::Engine as _;
    let config = ConfigHome::new();
    let _ = &config.dir;
    let feeds = super::super::feeds_dir();
    std::fs::create_dir_all(&feeds).unwrap();
    legacy(&feeds, "kg");
    let upload = |id: &str| {
        let response: serde_json::Value =
            serde_json::from_str(&super::super::upload_chunk_response(
                "r".to_owned(),
                &crate::api::schema::GramUploadChunkParams {
                    upload_id: id.to_owned(),
                    offset: 0,
                    data_base64: base64::engine::general_purpose::STANDARD.encode(PNG),
                },
            ))
            .unwrap();
        assert!(response.get("error").is_none(), "{response}");
    };
    let staged = |id: &str| {
        crate::persist::gram_files::staged_upload_path(id)
            .unwrap()
            .exists()
    };
    let send = |id: &str, source: &str, card: &str| -> serde_json::Value {
        serde_json::from_str(&super::super::discuss_response(
            "r".to_owned(),
            &FeedDiscussParams {
                images: vec![FeedImageUpload {
                    upload_id: id.to_owned(),
                    name: "shot.png".to_owned(),
                }],
                ..params(source, card, "see this")
            },
        ))
        .unwrap()
    };
    upload("feed-test-1");
    assert!(staged("feed-test-1"));
    let sent = send("feed-test-1", "kg", "q");
    assert_eq!(
        sent["result"]["message"]["images"][0]["name"], "shot.png",
        "{sent}"
    );
    assert!(!staged("feed-test-1"));
    upload("feed-test-2");
    // Refused after its images were taken, and before.
    let refused = send("feed-test-2", "kg", "gone");
    assert_eq!(refused["error"]["code"], "feed_card_not_found");
    assert!(!staged("feed-test-2"));
    upload("feed-test-4");
    let refused = send("feed-test-4", "nowhere", "q");
    assert_eq!(refused["error"]["code"], "feed_card_not_found");
    assert!(!staged("feed-test-4"));
    let bad: serde_json::Value = serde_json::from_str(&super::super::upload_chunk_response(
        "r".to_owned(),
        &crate::api::schema::GramUploadChunkParams {
            upload_id: "feed-test-3".to_owned(),
            offset: 0,
            data_base64: "not base64!".to_owned(),
        },
    ))
    .unwrap();
    assert_eq!(bad["error"]["code"], "invalid_params");
}
