use std::path::{Path, PathBuf};

use serde_json::json;
use time::OffsetDateTime;

use super::super::{act, list, HANDLER_TIMEOUT};
use super::*;
use crate::api::schema::{FeedActParams, FeedCardInfo, FeedState};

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

fn card_with(history: serde_json::Value) -> String {
    json!({"title": "Ship?", "history": history}).to_string()
}

fn step_at(at: &str, kind: &str) -> FeedHistoryStep {
    FeedHistoryStep {
        at: at.to_owned(),
        kind: kind.to_owned(),
        text: None,
        by: None,
        generation: None,
        re: None,
    }
}

fn kinds(steps: &[FeedHistoryStep]) -> Vec<&str> {
    steps.iter().map(|step| step.kind.as_str()).collect()
}

#[test]
fn a_card_without_history_has_none_and_nothing_to_say() {
    assert_eq!(of(r#"{"title":"Ship?"}"#), (Vec::new(), None));
    assert_eq!(
        of(r#"{"title":"Ship?","history":null}"#),
        (Vec::new(), None)
    );
    assert_eq!(of(r#"{"title":"Ship?","history":[]}"#), (Vec::new(), None));
    // A card that is no JSON object, whole, has no history to show, and says so.
    for card in [
        "not json",
        "",
        r#"[{"at":"2026-12-18T08:00:00Z","kind":"note"}]"#,
        r#"[[{"at":"2026-12-18T08:00:00Z","kind":"note"}]]"#,
        r#"{"history":[{"at":"2026-12-18T08:00:00Z","kind":"note"}]"#,
        r#"{"history":[{"at":"2026-12-18T08:00:00Z","kind":"note"}]} x"#,
        r#"{"history":[{"at":"2026-12-18T08:00:00Z","kind":"note"},]}"#,
        r#"{"history":[{"at":"2026-12-18T08:00:00Z","kind":"note"}],}"#,
        r#"{"history" [{"at":"2026-12-18T08:00:00Z","kind":"note"}]}"#,
        r#"{history:[{"at":"2026-12-18T08:00:00Z","kind":"note"}]}"#,
        r#"{1:2,"history":[{"at":"2026-12-18T08:00:00Z","kind":"note"}]}"#,
        r#"{"history":[{"at":"2026-12-18T08:00:00Z","kind":"note"}] "title":"x"}"#,
        r#"{"history":[{"at":"2026-12-18T08:00:00Z","kind":"note"}truex]}"#,
    ] {
        let (steps, error) = of(card);
        assert!(steps.is_empty(), "{card}");
        assert_eq!(error.as_deref(), Some(NO_OBJECT), "{card}");
    }
    // Which `history` to show is not guessed.
    assert_eq!(
        of(r#"{"history":[],"history":[{"at":"2026-12-18T08:00:00Z","kind":"note"}]}"#),
        (
            Vec::new(),
            Some("history is given more than once".to_owned())
        )
    );
    // Nor is a key that can't be decoded taken for it, or for anything.
    assert_eq!(
        of(r#"{"\ud800":1,"history":[{"at":"2026-12-18T08:00:00Z","kind":"note"}],"\ud800":2}"#),
        (vec![step_at("2026-12-18T08:00:00Z", "note")], None)
    );
}

#[test]
fn steps_are_served_in_the_publishers_order_as_written() {
    let card = card_with(json!([
        {"at": "2026-12-18T09:00:00Z", "kind": "deployed", "text": "Deployed to prod", "by": "fleet", "generation": "g1", "re": "1800000000-00000000000000ab"},
        {"at": "2026-12-18T08:00:00Z", "kind": "merged", "text": "PR #7 merged"},
        {"at": "2026-12-18T08:30:00Z", "kind": "note", "extra": "ignored"},
    ]));
    let (steps, error) = of(&card);
    assert_eq!(error, None);
    assert_eq!(
        steps,
        vec![
            FeedHistoryStep {
                at: "2026-12-18T09:00:00Z".to_owned(),
                kind: "deployed".to_owned(),
                text: Some("Deployed to prod".to_owned()),
                by: Some("fleet".to_owned()),
                generation: Some("g1".to_owned()),
                re: Some("1800000000-00000000000000ab".to_owned()),
            },
            FeedHistoryStep {
                text: Some("PR #7 merged".to_owned()),
                ..step_at("2026-12-18T08:00:00Z", "merged")
            },
            step_at("2026-12-18T08:30:00Z", "note"),
        ],
        "not sorted by time: the publisher's order is the history's"
    );
}

#[test]
fn times_are_served_to_the_second_in_utc() {
    let card = card_with(json!([
        {"at": "2026-12-18T00:30:15.987654321-08:00", "kind": "note"},
        {"at": "2026-12-18t08:30:15z", "kind": "note"},
    ]));
    let (steps, error) = of(&card);
    assert_eq!(error, None);
    assert_eq!(steps[0].at, "2026-12-18T08:30:15Z");
    assert_eq!(steps[1].at, "2026-12-18T08:30:15Z");
}

#[test]
fn a_time_that_cant_be_written_in_utc_leaves_its_step_out_without_panicking() {
    let card = card_with(json!([
        {"at": "9999-12-31T23:59:59-23:59", "kind": "note"},
        {"at": "0000-01-01T00:00:00+23:59", "kind": "note"},
        {"at": "2026-12-18T08:00:00Z", "kind": "note"},
    ]));
    let (steps, error) = of(&card);
    assert_eq!(steps, vec![step_at("2026-12-18T08:00:00Z", "note")]);
    assert_eq!(
        error.as_deref(),
        Some("2 of 3 steps can't be shown (the first, step 1: `at` is out of range)")
    );
}

#[test]
fn steps_that_dont_fit_are_left_out_and_said() {
    let long = "x".repeat(MAX_TEXT_CHARS + 1);
    let cases = [
        (json!("a step"), "not an object"),
        (json!({"kind": "note"}), "no `at`"),
        (json!({"at": 5, "kind": "note"}), "`at` is not text"),
        (
            json!({"at": "yesterday", "kind": "note"}),
            "`at` is not an RFC 3339 time",
        ),
        (json!({"at": "2026-12-18T08:00:00Z"}), "no `kind`"),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "Merged"}),
            "`kind` is not a lowercase word",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "1st"}),
            "`kind` is not a lowercase word",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "a b"}),
            "`kind` is not a lowercase word",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "x".repeat(33)}),
            "`kind` is not a lowercase word",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "text": 3}),
            "`text` is not text",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "text": long}),
            "`text` is longer than 2000",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "by": ""}),
            "`by` is empty",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "by": " \t\n"}),
            "`by` is empty",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "by": "b".repeat(65)}),
            "`by` is empty or longer",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "generation": "a/b"}),
            "`generation` is not",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "generation": "g".repeat(129)}),
            "`generation` is not",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "re": 1}),
            "`re` is not text",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "re": "a/b"}),
            "`re` is not a message's token",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "re": "1800000000-ab@q"}),
            "`re` is not a message's token",
        ),
        (
            json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "re": "not-a-time"}),
            "`re` is not a message's token",
        ),
    ];
    for (bad, why) in cases {
        let card = card_with(json!([bad.clone(), {"at": "2026-12-18T08:00:00Z", "kind": "note"}]));
        let (steps, error) = of(&card);
        assert_eq!(
            steps,
            vec![step_at("2026-12-18T08:00:00Z", "note")],
            "{bad}"
        );
        let error = error.unwrap_or_else(|| panic!("{bad}: nothing said"));
        assert!(
            error.starts_with(&format!(
                "1 of 2 steps can't be shown (the first, step 1: {why}"
            )),
            "{bad}: {error}"
        );
    }
    // At the bounds, a step is shown.
    let card = card_with(json!([{
        "at": "2026-12-18T08:00:00Z",
        "kind": format!("a{}", "-".repeat(31)),
        "text": "é".repeat(MAX_TEXT_CHARS),
        "by": "中".repeat(MAX_BY_CHARS),
        "generation": "g".repeat(128),
    }]));
    let (steps, error) = of(&card);
    assert_eq!((steps.len(), error), (1, None));
    // A field left null is a field left out.
    let card = card_with(json!([{
        "at": "2026-12-18T08:00:00Z",
        "kind": "note",
        "text": null,
        "by": null,
        "generation": null,
    }]));
    assert_eq!(
        of(&card),
        (vec![step_at("2026-12-18T08:00:00Z", "note")], None)
    );
    // Pretty-printed, as a publisher may write it.
    let card =
        "{\n  \"history\": [\n    {\"at\": \"2026-12-18T08:00:00Z\", \"kind\": \"note\"}\n  ]\n}";
    assert_eq!(
        of(card),
        (vec![step_at("2026-12-18T08:00:00Z", "note")], None)
    );
    assert_eq!(of(&format!(" \r\n\t{card}")).0.len(), 1);
    // A step that is a list is no step, even one whose items would fill its fields.
    let card = card_with(json!([["2026-12-18T08:00:00Z", "note"]]));
    assert_eq!(
        of(&card).1.as_deref(),
        Some("1 of 1 steps can't be shown (the first, step 1: not an object)")
    );
    assert_eq!(
        of(&card_with(json!({"at": "x"}))),
        (Vec::new(), Some("history is not a list".to_owned()))
    );
}

#[test]
fn only_the_last_steps_are_served() {
    let many: Vec<_> = (0..MAX_STEPS + 5)
        .map(|n| json!({"at": "2026-12-18T08:00:00Z", "kind": "note", "text": n.to_string()}))
        .chain([json!({"kind": "note"})])
        .collect();
    let (steps, error) = of(&card_with(json!(many)));
    assert_eq!(steps.len(), MAX_STEPS);
    assert_eq!(steps[0].text.as_deref(), Some("5"));
    assert_eq!(steps[MAX_STEPS - 1].text.as_deref(), Some("104"));
    assert_eq!(
        error.as_deref(),
        Some(
            "1 of 106 steps can't be shown (the first, step 106: no `at`); only the last 100 of 105 steps are shown"
        )
    );
}

fn managed(dir: &Path, name: &str) -> PathBuf {
    let source = dir.join(name);
    std::fs::create_dir(&source).unwrap();
    std::fs::write(source.join(".receipt-mode"), b"").unwrap();
    source
}

fn listed(dir: &Path) -> Vec<FeedCardInfo> {
    list(dir, now())
}

fn answer(dir: &Path, source: &str, id: &str, generation: &str) {
    act(
        dir,
        &FeedActParams {
            source: source.to_owned(),
            id: id.to_owned(),
            generation: Some(generation.to_owned()),
            revision: None,
            action: Some("yes".to_owned()),
            text: None,
        },
        HANDLER_TIMEOUT,
        now(),
    )
    .unwrap();
}

#[test]
fn a_card_asked_again_carries_its_history_and_each_answer_keeps_the_one_it_was_answered_with() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let fleet = managed(dir, "fleet");
    let asked = json!({"at": "2026-12-18T08:00:00Z", "kind": "asked", "generation": "g1"});
    let card = |generation: &str, history: serde_json::Value| {
        json!({
            "title": "Ship?",
            "receipt_generation": generation,
            "actions": [{"id": "yes", "label": "Yes"}],
            "history": history,
        })
        .to_string()
    };
    std::fs::write(fleet.join("q.json"), card("g1", json!([asked]))).unwrap();
    let first = listed(dir);
    assert_eq!(kinds(&first[0].history), ["asked"]);
    answer(dir, "fleet", "q", "g1");

    // The publisher asks again under the same id and carries its history forward.
    std::fs::write(
        fleet.join("q.json"),
        card(
            "g2",
            json!([
                asked,
                {"at": "2026-12-18T09:00:00Z", "kind": "merged", "generation": "g1"},
                {"at": "2026-12-18T10:00:00Z", "kind": "asked", "generation": "g2"},
            ]),
        ),
    )
    .unwrap();
    let cards = listed(dir);
    let thread: Vec<_> = cards
        .iter()
        .filter(|card| card.source == "fleet" && card.id.split('/').next() == Some("q"))
        .collect();
    assert_eq!(thread.len(), 2, "{cards:?}");
    let now_asking = thread.iter().find(|card| card.id == "q").unwrap();
    assert_eq!(now_asking.state, FeedState::Unanswered);
    assert_eq!(kinds(&now_asking.history), ["asked", "merged", "asked"]);
    let answered = thread.iter().find(|card| card.id != "q").unwrap();
    assert_eq!(answered.question.as_ref().unwrap().generation, "g1");
    assert_eq!(
        kinds(&answered.history),
        ["asked"],
        "the answer keeps the card, and its history, as the owner answered it"
    );
}

#[test]
fn a_history_changes_nothing_herdr_decides() {
    let root = TestDir::new();
    let dir = root.0.as_path();
    let with = dir.join("with");
    let without = dir.join("without");
    for source in [&with, &without] {
        std::fs::create_dir(source).unwrap();
    }
    let plain = r#"{"title":"Ship?","input":"Why?","actions":[{"id":"yes","label":"Yes"}]}"#;
    std::fs::write(without.join("q.json"), plain).unwrap();
    std::fs::write(
        with.join("q.json"),
        r#"{"title":"Ship?","input":"Why?","actions":[{"id":"yes","label":"Yes"}],"history":[{"at":"2026-12-18T08:00:00Z","kind":"asked"},"broken"]}"#,
    )
    .unwrap();
    let cards = listed(dir);
    let shape = |card: &FeedCardInfo| {
        let mut card = card.clone();
        card.source.clear();
        card.card = None;
        card.history.clear();
        card.history_error = None;
        // The revision says which bytes the card is, history and all.
        card.revision = None;
        card
    };
    assert_eq!(shape(&cards[0]), shape(&cards[1]));
    assert_eq!(super::super::pending_count(dir, now()), 2);
    for source in ["with", "without"] {
        act(
            dir,
            &FeedActParams {
                source: source.to_owned(),
                id: "q".to_owned(),
                generation: None,
                revision: None,
                action: Some("yes".to_owned()),
                text: None,
            },
            HANDLER_TIMEOUT,
            now(),
        )
        .unwrap();
    }
    let cards = listed(dir);
    assert_eq!(shape(&cards[0]).state, shape(&cards[1]).state);
    assert_eq!(super::super::pending_count(dir, now()), 0);
}

#[test]
fn nothing_else_in_the_card_keeps_its_history_from_being_read() {
    let deep = format!("{}{}", "[".repeat(200), "]".repeat(200));
    let card = format!(
        r#"{{"title":"Ship?","huge":1e400,"deep":{deep},"odd":"\ud800","history":[
            {{"at":"2026-12-18T08:00:00Z","kind":"merged","extra":{{"\ud800":1e400,"d":{deep}}}}},
            {{"at":"2026-12-18T09:00:00Z","kind":"note","text":{{"$serde_json::private::RawValue":"null"}}}},
            {{"at":"2026-12-18T10:00:00Z","kind":"note","by":[1e400,{deep}]}},
            {{"at":"2026-12-18T11:00:00Z","at":"2026-12-18T11:00:00Z","kind":"note"}},
            {{"at":"2026-12-18T12:00:00Z","kind":"note","by":null,"by":"x"}},
            {{"at":"2026-12-18T13:00:00Z","kind":"note","extra":{deep}}}
        ]}}"#
    );
    let (steps, error) = of(&card);
    assert_eq!(
        steps,
        vec![
            step_at("2026-12-18T08:00:00Z", "merged"),
            step_at("2026-12-18T13:00:00Z", "note"),
        ]
    );
    assert_eq!(
        error.as_deref(),
        Some("4 of 6 steps can't be shown (the first, step 2: `text` is not text)")
    );
    for (n, why) in [
        (4, "`at` is given more than once"),
        (5, "`by` is given more than once"),
    ] {
        let line = card.lines().nth(n).unwrap().trim().trim_end_matches(',');
        let (_, error) = of(&format!(r#"{{"history":[{line}]}}"#));
        assert_eq!(
            error.as_deref(),
            Some(format!("1 of 1 steps can't be shown (the first, step 1: {why})").as_str())
        );
    }
}

#[test]
fn a_step_that_cant_be_decoded_leaves_out_only_itself() {
    for (item, why) in [
        (
            r#"{"at":"2026-12-18T09:00:00Z","kind":"note","text":1e400}"#,
            "it can't be read (",
        ),
        (
            r#"{"at":"2026-12-18T09:00:00Z","kind":"note","by":"\ud800"}"#,
            "it can't be read (",
        ),
        (
            r#"{"at":"2026-12-18T09:00:00Z","kind":"note","\ud800":1}"#,
            "it can't be read (",
        ),
        (
            r#"{"at":"2026-12-18T09:00:00Z","kind":"note","text":{"\ud800":1}}"#,
            "it can't be read (",
        ),
        ("1e400", "not an object"),
        (r#""\ud800""#, "not an object"),
    ] {
        let card = format!(
            r#"{{"history":[{{"at":"2026-12-18T08:00:00Z","kind":"note"}},{item},{{"at":"2026-12-18T10:00:00Z","kind":"note"}}]}}"#
        );
        let (steps, error) = of(&card);
        assert_eq!(
            steps,
            vec![
                step_at("2026-12-18T08:00:00Z", "note"),
                step_at("2026-12-18T10:00:00Z", "note"),
            ],
            "{item}"
        );
        let error = error.unwrap();
        assert!(
            error.starts_with(&format!(
                "1 of 3 steps can't be shown (the first, step 2: {why}"
            )),
            "{item}: {error}"
        );
    }
}

#[test]
fn a_step_repeating_its_fields_is_refused_at_once() {
    let mut item = String::from(r#"{"kind":"note""#);
    for _ in 0..5000 {
        item.push_str(r#","at":"2026-12-18T08:00:00Z""#);
    }
    for _ in 0..5000 {
        item.push_str(r#","by":"x""#);
    }
    item.push('}');
    let (steps, error) = of(&format!(r#"{{"history":[{item}]}}"#));
    assert!(steps.is_empty());
    assert_eq!(
        error.as_deref(),
        Some("1 of 1 steps can't be shown (the first, step 1: `at` is given more than once)")
    );
}

#[test]
fn a_time_must_have_its_date_and_time_apart_by_t() {
    for at in [
        "2026-12-18X08:00:00Z",
        "2026-12-18 08:00:00Z",
        "2026-12-18_08:00:00Z",
        "2026-12-18é08:00:00Z",
    ] {
        let (steps, error) = of(&card_with(json!([{"at": at, "kind": "note"}])));
        assert!(steps.is_empty(), "{at}");
        assert_eq!(
            error.as_deref(),
            Some("1 of 1 steps can't be shown (the first, step 1: `at` is not an RFC 3339 time)"),
            "{at}"
        );
    }
}
