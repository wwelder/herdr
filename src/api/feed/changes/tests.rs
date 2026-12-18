use std::path::PathBuf;

use super::*;

/// The Feed's folder with source `fleet` holding card `q`, and herdr's stores, in a temp
/// folder removed when dropped.
struct Feed {
    root: PathBuf,
    feeds: PathBuf,
    messages: PathBuf,
    requests: PathBuf,
    orders: PathBuf,
}

impl Feed {
    fn new() -> Self {
        let root = std::env::temp_dir().join(crate::persist::gram::new_id());
        let feeds = root.join("feeds");
        std::fs::create_dir_all(feeds.join("fleet")).unwrap();
        std::fs::write(feeds.join("fleet").join("q.json"), "{}").unwrap();
        let state = root.join("state");
        Self {
            messages: state.join("feed-messages"),
            requests: state.join("feed-requests"),
            orders: state.join("feed-orders"),
            root,
            feeds,
        }
    }

    fn look(&self) -> Look {
        look(&self.feeds, &self.messages, &self.requests, &self.orders)
    }

    fn source(&self, name: &str) -> PathBuf {
        self.feeds.join(name)
    }

    /// What changed while `change` ran. It runs a little after the look before it, past a
    /// tick of the file system's clock, which can be several milliseconds long.
    fn changes(&self, change: impl FnOnce()) -> Vec<(String, Option<String>, FeedChangeKind)> {
        let was = self.look();
        std::thread::sleep(std::time::Duration::from_millis(25));
        change();
        changes(&was, &self.look())
    }
}

impl Drop for Feed {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

fn card(source: &str, id: &str) -> (String, Option<String>, FeedChangeKind) {
    (source.to_owned(), Some(id.to_owned()), FeedChangeKind::Card)
}

fn whole(source: &str, kind: FeedChangeKind) -> (String, Option<String>, FeedChangeKind) {
    (source.to_owned(), None, kind)
}

#[test]
fn an_event_names_its_source_card_and_kind() {
    let hub = EventHub::default();
    announce(&hub, "fleet", Some("q"), FeedChangeKind::Answer);
    announce(&hub, OWNER, None, FeedChangeKind::Request);
    let sent: Vec<serde_json::Value> = hub
        .events_after(0)
        .into_iter()
        .map(|(_, event)| serde_json::to_value(event).unwrap())
        .collect();
    assert_eq!(
        sent,
        [
            serde_json::json!({"event": "feed_changed", "data": {
                "type": "feed_changed", "source": "fleet", "id": "q", "kind": "answer"}}),
            serde_json::json!({"event": "feed_changed", "data": {
                "type": "feed_changed", "source": "owner", "kind": "request"}}),
        ]
    );
    assert_eq!(EventKind::FeedChanged.dot_name(), "feed.changed");
}

#[test]
fn a_look_names_each_card_whose_file_was_written_or_removed() {
    let feed = Feed::new();
    let fleet = feed.source("fleet");
    assert_eq!(feed.changes(|| {}), []);
    assert_eq!(
        feed.changes(|| {
            std::fs::write(fleet.join("q.json"), r#"{"title":"again"}"#).unwrap();
            std::fs::write(fleet.join("r.json"), "{}").unwrap();
        }),
        [card("fleet", "q"), card("fleet", "r")]
    );
    assert_eq!(
        feed.changes(|| std::fs::remove_file(fleet.join("r.json")).unwrap()),
        [card("fleet", "r")]
    );
    // A reply written beside a card is the card's.
    assert_eq!(
        feed.changes(|| std::fs::write(fleet.join("q.reply.json"), "{}").unwrap()),
        [card("fleet", "q")]
    );
    // What is no card file is not looked at: a hidden temp file, a handler, a note.
    assert_eq!(
        feed.changes(|| {
            std::fs::write(fleet.join(".s.json.tmp"), "{").unwrap();
            std::fs::write(fleet.join("on-reply"), "#!/bin/sh").unwrap();
            std::fs::write(fleet.join("notes.txt"), "").unwrap();
        }),
        []
    );
}

#[test]
fn many_cards_at_once_are_one_change_of_their_source() {
    let feed = Feed::new();
    let fleet = feed.source("fleet");
    assert_eq!(
        feed.changes(|| {
            for n in 0..=CARDS_MAX {
                std::fs::write(fleet.join(format!("c{n}.json")), "{}").unwrap();
            }
        }),
        [whole("fleet", FeedChangeKind::Card)]
    );
    assert_eq!(
        feed.changes(|| {
            for n in 0..CARDS_MAX {
                std::fs::remove_file(fleet.join(format!("c{n}.json"))).unwrap();
            }
        }),
        (0..CARDS_MAX)
            .map(|n| format!("c{n}"))
            .collect::<std::collections::BTreeSet<_>>()
            .into_iter()
            .map(|id| card("fleet", &id))
            .collect::<Vec<_>>()
    );
}

#[test]
fn a_source_that_comes_or_goes_is_a_change_and_a_file_beside_them_is_none() {
    let feed = Feed::new();
    assert_eq!(
        feed.changes(|| std::fs::create_dir(feed.source("sre")).unwrap()),
        [whole("sre", FeedChangeKind::Card)]
    );
    assert_eq!(
        feed.changes(|| std::fs::remove_dir(feed.source("sre")).unwrap()),
        [whole("sre", FeedChangeKind::Card)]
    );
    assert_eq!(
        feed.changes(|| {
            std::fs::write(feed.source("notes"), "").unwrap();
            std::fs::create_dir(feed.source(".hidden")).unwrap();
        }),
        []
    );
    // No Feed at all is nothing to say.
    let gone = Feed::new();
    std::fs::remove_dir_all(&gone.feeds).unwrap();
    assert_eq!(gone.changes(|| {}), []);
}

#[test]
fn what_herdr_keeps_for_a_source_and_the_requests_are_seen_by_their_folders() {
    let feed = Feed::new();
    let state = feed.source("fleet").join(super::STATE_DIR);
    assert_eq!(
        feed.changes(|| std::fs::create_dir(&state).unwrap()),
        [whole("fleet", FeedChangeKind::State)]
    );
    assert_eq!(
        feed.changes(|| std::fs::create_dir_all(state.join(RECEIPTS).join(CARDS)).unwrap()),
        [whole("fleet", FeedChangeKind::State)]
    );
    // A question's images come and go as a folder of their own.
    std::fs::create_dir(state.join(super::IMAGES_DIR)).unwrap();
    let images = state.join(super::IMAGES_DIR).join("q");
    assert_eq!(
        feed.changes(|| std::fs::create_dir(&images).unwrap()),
        [whole("fleet", FeedChangeKind::State)]
    );
    assert_eq!(
        feed.changes(|| std::fs::remove_dir(&images).unwrap()),
        [whole("fleet", FeedChangeKind::State)]
    );
    assert_eq!(
        feed.changes(|| {
            std::fs::create_dir_all(feed.messages.join(messages::key("fleet"))).unwrap()
        }),
        [whole("fleet", FeedChangeKind::Message)]
    );
    assert_eq!(
        feed.changes(|| std::fs::create_dir_all(&feed.requests).unwrap()),
        [whole(OWNER, FeedChangeKind::Request)]
    );
    // The owner's order of the source's cards, set or set again.
    std::fs::create_dir_all(&feed.orders).unwrap();
    let order = feed.orders.join(format!("{}.json", messages::key("fleet")));
    assert_eq!(
        feed.changes(|| std::fs::write(&order, "1").unwrap()),
        [whole("fleet", FeedChangeKind::Order)]
    );
    let next = feed.orders.join("next");
    std::fs::write(&next, "2").unwrap();
    assert_eq!(
        feed.changes(|| std::fs::rename(&next, &order).unwrap()),
        [whole("fleet", FeedChangeKind::Order)]
    );
    // Another source's messages are not this one's.
    assert_eq!(
        feed.changes(|| std::fs::create_dir_all(feed.messages.join(messages::key("sre"))).unwrap()),
        []
    );
    // An order of a source not here (one that went while it was set, say) is served all the
    // same: announced as the whole Feed's, its source unknown by name.
    let gone = feed.orders.join(format!("{}.json", messages::key("sre")));
    assert_eq!(
        feed.changes(|| std::fs::write(&gone, "1").unwrap()),
        [whole(ALL, FeedChangeKind::All)]
    );
    std::fs::remove_dir_all(feed.feeds.join("fleet")).unwrap();
    assert_eq!(
        feed.changes(|| std::fs::write(&order, "3").unwrap()),
        [whole(ALL, FeedChangeKind::All)]
    );
    // Nothing else in the store is an order: its lock, a write cut short.
    assert_eq!(
        feed.changes(|| {
            std::fs::write(feed.orders.join(".lock"), "").unwrap();
            std::fs::write(
                feed.orders
                    .join(format!(".{}.json.1.tmp", messages::key("fleet"))),
                "4",
            )
            .unwrap();
        }),
        []
    );
}

#[test]
fn every_card_file_is_compared_however_many_there_are() {
    let feed = Feed::new();
    let fleet = feed.source("fleet");
    for n in 0..2500 {
        std::fs::write(fleet.join(format!("a{n:05}.json")), "{}").unwrap();
    }
    // The last by name, rewritten where it is: the folder's own time does not change.
    assert_eq!(
        feed.changes(|| std::fs::write(fleet.join("a02499.json"), "{\n}").unwrap()),
        [card("fleet", "a02499")]
    );
}

#[test]
fn a_source_put_in_receipt_mode_or_taken_out_is_a_change() {
    let feed = Feed::new();
    let marker = feed.source("fleet").join(MODE_MARKER);
    assert_eq!(
        feed.changes(|| std::fs::write(&marker, b"").unwrap()),
        [whole("fleet", FeedChangeKind::State)]
    );
    assert_eq!(
        feed.changes(|| std::fs::remove_file(&marker).unwrap()),
        [whole("fleet", FeedChangeKind::State)]
    );
}

#[test]
fn a_watchers_first_look_says_the_whole_feed_may_have_changed_then_what_did() {
    let feed = Feed::new();
    let hub = EventHub::default();
    let said = |hub: &EventHub| -> Vec<serde_json::Value> {
        hub.events_after(0)
            .into_iter()
            .map(|(_, event)| serde_json::to_value(event.data).unwrap())
            .collect()
    };
    let all = serde_json::json!({"type": "feed_changed", "source": "*", "kind": "all"});
    // Even of an empty Feed: one listed before it may have held what has gone since.
    let empty = Feed::new();
    std::fs::remove_dir_all(&empty.feeds).unwrap();
    let mut watcher = Watcher::new();
    watcher.step(&hub, empty.look());
    assert_eq!(said(&hub), std::slice::from_ref(&all));
    let hub = EventHub::default();
    let mut watcher = Watcher::new();
    watcher.step(&hub, feed.look());
    assert_eq!(said(&hub), [all]);
    // Then only what changes.
    watcher.step(&hub, feed.look());
    assert_eq!(said(&hub).len(), 1);
    std::fs::create_dir(feed.source("sre")).unwrap();
    std::fs::write(feed.source("sre").join("r.json"), "{}").unwrap();
    watcher.step(&hub, feed.look());
    assert_eq!(
        said(&hub)[1],
        serde_json::json!({"type": "feed_changed", "source": "sre", "kind": "card"})
    );
    std::fs::write(feed.source("sre").join("s.json"), "{}").unwrap();
    watcher.step(&hub, feed.look());
    assert_eq!(
        said(&hub)[2],
        serde_json::json!({"type": "feed_changed", "source": "sre", "id": "s", "kind": "card"})
    );
}

#[test]
fn past_so_many_changes_a_look_says_only_that_the_whole_feed_may_have() {
    let feed = Feed::new();
    let sources = ["a", "b", "c", "d"];
    for source in sources {
        std::fs::create_dir(feed.source(source)).unwrap();
    }
    // Each source's cards are few enough to be named, but all of them are too many.
    let changed = feed.changes(|| {
        for source in sources {
            for n in 0..CARDS_MAX {
                std::fs::write(feed.source(source).join(format!("c{n}.json")), "{}").unwrap();
            }
        }
    });
    assert!(sources.len() * CARDS_MAX > LOOK_MAX);
    assert_eq!(changed, [whole(ALL, FeedChangeKind::All)]);
    // So do more sources coming at once than one look names, however few their cards.
    let changed = feed.changes(|| {
        for n in 0..=LOOK_MAX {
            std::fs::create_dir(feed.source(&format!("s{n}"))).unwrap();
        }
    });
    assert_eq!(changed, [whole(ALL, FeedChangeKind::All)]);
}

#[cfg(unix)]
#[test]
fn a_card_replaced_by_one_of_the_same_size_and_time_is_still_seen() {
    let feed = Feed::new();
    let fleet = feed.source("fleet");
    let modified = std::fs::metadata(fleet.join("q.json"))
        .unwrap()
        .modified()
        .unwrap();
    let temp = fleet.join(".q.json.tmp");
    // As long as the card it replaces, `{}`.
    std::fs::write(&temp, b"[]").unwrap();
    std::fs::File::options()
        .write(true)
        .open(&temp)
        .unwrap()
        .set_modified(modified)
        .unwrap();
    assert_eq!(
        feed.changes(|| std::fs::rename(&temp, fleet.join("q.json")).unwrap()),
        [card("fleet", "q")]
    );
}

#[test]
fn herdrs_own_feed_writes_are_announced_when_they_succeed_and_only_then() {
    use crate::api::schema::{
        FeedActParams, FeedActShownParams, FeedCardRef, FeedCreateParams, FeedDiscussParams,
        FeedMarkParams, FeedOrderParams, FeedReceiptParams, FeedReceiptStatus,
    };
    let _guard = crate::config::test_config_env_lock().lock().unwrap();
    let root = std::env::temp_dir().join(crate::persist::gram::new_id());
    let previous = ["XDG_CONFIG_HOME", "XDG_STATE_HOME"].map(std::env::var_os);
    std::env::set_var("XDG_CONFIG_HOME", root.join("config"));
    std::env::set_var("XDG_STATE_HOME", root.join("state"));
    let feeds = super::super::feeds_dir();
    let kg = feeds.join("kg");
    std::fs::create_dir_all(&kg).unwrap();
    std::fs::write(kg.join(".receipt-mode"), b"").unwrap();
    let card =
        r#"{"title":"Ship?","receipt_generation":"g1","actions":[{"id":"yes","label":"Yes"}]}"#;
    std::fs::write(kg.join("q.json"), card).unwrap();
    std::fs::write(kg.join("r.json"), card).unwrap();
    let shown = |revision: String| FeedActShownParams {
        source: "kg".into(),
        id: "r".into(),
        revision,
        generation: "g1".into(),
        action: Some("yes".into()),
        text: None,
        images: None,
    };
    let hub = EventHub::default();
    let said = |hub: &EventHub| -> Vec<(String, Option<String>, FeedChangeKind)> {
        hub.events_after(0)
            .into_iter()
            .filter_map(|(_, event)| match event.data {
                EventData::FeedChanged { source, id, kind } => Some((source, id, kind)),
                _ => None,
            })
            .collect()
    };
    let ok = |response: String| {
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert!(response.get("result").is_some(), "{response}");
        response
    };
    let refused = |response: String| {
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert!(response.get("error").is_some(), "{response}");
    };
    let act = |id: &str| FeedActParams {
        source: "kg".into(),
        id: id.into(),
        generation: Some("g1".into()),
        action: Some("yes".into()),
        text: None,
        images: None,
    };
    let discuss = |id: &str| FeedDiscussParams {
        source: "kg".into(),
        id: id.into(),
        text: "why?".into(),
        generation: None,
        images: None,
    };
    let create = |source: &str| FeedCreateParams {
        source: source.into(),
        title: "Look at it".into(),
        body: String::new(),
        images: None,
    };
    let mark = FeedMarkParams {
        cards: vec![FeedCardRef {
            source: "kg".into(),
            id: "other".into(),
        }],
        read: true,
    };

    // What fails announces nothing.
    refused(super::super::act_response("1".into(), &act("gone"), &hub));
    refused(super::super::discuss_response(
        "2".into(),
        &discuss("gone"),
        &hub,
    ));
    refused(super::super::create_response(
        "3".into(),
        &create("sre"),
        &hub,
    ));
    let receipt = |answer: &str| FeedReceiptParams {
        card: "kg/q".into(),
        answer: answer.into(),
        status: FeedReceiptStatus::Done,
        text: "shipped".into(),
        by: "test".into(),
    };
    refused(super::super::receipt_response(
        "4".into(),
        &receipt("1800000000-00000000000000ab"),
        &hub,
    ));
    let order = |source: &str, base: Option<&str>| FeedOrderParams {
        source: source.into(),
        order: vec!["q".into()],
        base_order_at: base.map(str::to_owned),
        shown_none: false,
    };
    refused(super::super::order_response(
        "4a".into(),
        &order("sre", None),
        &hub,
    ));
    refused(super::super::order_response(
        "4b".into(),
        &order("kg", Some("2026-01-01T00:00:00Z")),
        &hub,
    ));
    refused(super::super::act_shown_response(
        "4c".into(),
        &shown("0".repeat(64)),
        &hub,
    ));
    assert_eq!(said(&hub), []);

    ok(super::super::act_response("5".into(), &act("q"), &hub));
    ok(super::super::act_shown_response(
        "5a".into(),
        &shown(super::super::revision(card)),
        &hub,
    ));
    ok(super::super::discuss_response(
        "6".into(),
        &discuss("q"),
        &hub,
    ));
    ok(super::super::mark_response("7".into(), &mark, &hub));
    // Marking again what is marked changes nothing, so says nothing.
    ok(super::super::mark_response("8".into(), &mark, &hub));
    let created = ok(super::super::create_response(
        "9".into(),
        &create("kg"),
        &hub,
    ));
    let request = created["result"]["request"]["request"]
        .as_str()
        .unwrap()
        .to_owned();
    let answer = super::super::list(&feeds, time::OffsetDateTime::now_utc())
        .into_iter()
        .find(|card| card.id.starts_with("q/"))
        .and_then(|card| card.answer)
        .unwrap();
    ok(super::super::receipt_response(
        "10".into(),
        &receipt(&answer),
        &hub,
    ));
    // The same receipt again is kept as it was, and so is said once.
    ok(super::super::receipt_response(
        "11".into(),
        &receipt(&answer),
        &hub,
    ));
    let ordered = ok(super::super::order_response(
        "12".into(),
        &order("kg", None),
        &hub,
    ));
    assert_eq!(ordered["result"]["type"], "feed_ordered");
    assert_eq!(ordered["result"]["order"], serde_json::json!(["q"]));
    // The same order again is kept as it was, and so is said once.
    let again = ok(super::super::order_response(
        "13".into(),
        &order("kg", ordered["result"]["order_at"].as_str()),
        &hub,
    ));
    assert_eq!(again["result"]["order_at"], ordered["result"]["order_at"]);
    // The listing carries it, as `feed.orders` serves it.
    let listed: serde_json::Value =
        serde_json::from_str(&super::super::list_response("14".into())).unwrap();
    let kept = serde_json::json!([{
        "source": "kg", "order": ["q"], "order_at": ordered["result"]["order_at"],
    }]);
    assert_eq!(listed["result"]["orders"], kept);
    let served: serde_json::Value =
        serde_json::from_str(&super::super::orders_response("15".into())).unwrap();
    assert_eq!(served["result"]["orders"], kept);
    let q = || Some("q".to_owned());
    assert_eq!(
        said(&hub),
        [
            ("kg".to_owned(), q(), FeedChangeKind::Answer),
            (
                "kg".to_owned(),
                Some("r".to_owned()),
                FeedChangeKind::Answer
            ),
            ("kg".to_owned(), q(), FeedChangeKind::Message),
            ("kg".to_owned(), None, FeedChangeKind::Read),
            (OWNER.to_owned(), Some(request), FeedChangeKind::Request),
            ("kg".to_owned(), q(), FeedChangeKind::Receipt),
            ("kg".to_owned(), None, FeedChangeKind::Order),
        ]
    );

    for (name, value) in ["XDG_CONFIG_HOME", "XDG_STATE_HOME"].iter().zip(previous) {
        match value {
            Some(value) => std::env::set_var(name, value),
            None => std::env::remove_var(name),
        }
    }
    let _ = std::fs::remove_dir_all(root);
}
