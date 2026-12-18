use super::*;
use crate::api::schema::{AgyPin, VoiceTarget};
use crate::api::schema::{PaneMoveDestination, PaneMoveParams, SplitDirection};
use crate::detect::Agent;
use crate::terminal::TurnOrigin;
use crate::workspace::Workspace;
use bytes::Bytes;
use serde_json::Value;
use std::time::Duration;

struct Fixture {
    app: App,
    target: VoiceTarget,
    rx: tokio::sync::mpsc::Receiver<Bytes>,
}

impl Fixture {
    fn new(rows: &[&str]) -> Self {
        let (_, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("voice"), Workspace::test_new("other")];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        let pane = app.state.workspaces[0].tabs[0].root_pane;
        let terminal = app.state.workspaces[0].terminal_id(pane).unwrap().clone();
        app.state
            .terminals
            .get_mut(&terminal)
            .unwrap()
            .set_detected_state(Some(Agent::Antigravity), AgentState::Idle);
        let (runtime, rx) = TerminalRuntime::test_with_channel(80, 24);
        runtime.test_process_pty_bytes(rows.join("\r\n").as_bytes());
        app.terminal_runtimes.insert(terminal.clone(), runtime);
        Self {
            app,
            target: VoiceTarget {
                terminal_id: terminal.to_string(),
                pin: AgyPin {
                    pid: 0,
                    start: 0,
                    executable: "/test/agy".into(),
                },
            },
            rx,
        }
    }

    fn snapshot(&self) -> Value {
        serde_json::from_str(
            &self
                .app
                .handle_voice_snapshot("v".into(), self.target.clone()),
        )
        .unwrap()
    }

    fn start(&mut self) -> Value {
        let (tx, rx) = std::sync::mpsc::channel();
        let dir = crate::guest::store::tests::TempDir::new("voice-app");
        std::fs::create_dir_all(&dir.0).unwrap();
        let path = dir.0.join("active.lock");
        std::fs::write(&path, "call").unwrap();
        let lock = std::fs::File::open(&path).unwrap();
        lock.try_lock().unwrap();
        let call = crate::voice::BoundCall {
            dir: dir.0.clone(),
            call_id: "call".into(),
            pid: std::process::id(),
        };
        crate::voice::CallStatus {
            v: 1,
            call_id: call.call_id.clone(),
            pane_id: "w1:p1".into(),
            agent: "agy".into(),
            pid: call.pid,
            port: 1,
            state: "starting".into(),
            attached: false,
            muted: false,
            started_unix_ms: 1,
            ended_unix_ms: None,
            reason: None,
            stopping: false,
            agy_stop_confirmed: None,
        }
        .save(&dir.0)
        .unwrap();
        self.app.handle_voice_call_start(
            "v".into(),
            VoiceCallStartParams {
                target: "agy".into(),
                ready: Some((self.target.clone(), call)),
            },
            tx,
        );
        serde_json::from_str(&rx.recv_timeout(Duration::from_secs(2)).unwrap()).unwrap()
    }

    fn assert_owner(&self) {
        let terminal = self
            .app
            .state
            .terminals
            .get(self.target.terminal_id.as_str())
            .unwrap();
        assert_eq!(terminal.turn_origin, Some(TurnOrigin::Mine));
        assert_eq!(terminal.other_prompts.len(), 0);
    }
}

const RULE: &str = "────────────────────────────────────────";
const LIVE: &str = "  ● Live 00:06 · listening · You: hello · f6 mute · f7 hang up";

#[tokio::test]
async fn voice_snapshot_preserves_ansi_through_the_api_and_follows_a_moved_terminal() {
    let mut f = Fixture::new(&[
        "  ⎿  🎤 Started voice chat",
        "  Actual answer",
        "\x1b[1;38;5;4m> blue user turn that runs beyond the right margin of an eighty column terminal so the next physical row has no marker\x1b[0m",
        "\x1b[1;38;5;4m  wrapped without a marker\x1b[0m",
        "\x1b[38;5;7m  plain-looking call notice\x1b[0m",
        RULE,
        ">",
        RULE,
        LIVE,
        RULE,
        "? for shortcuts",
    ]);
    let before = f.snapshot();
    let screen = before["result"]["text"].as_str().unwrap();
    assert!(screen.contains("\x1b["));
    let live = serde_json::from_value(before["result"]["agy_live"].clone()).unwrap();
    let parsed = crate::voice::Snapshot::parse(screen, live);
    assert_eq!(parsed.agent_caption.as_deref(), Some("Actual answer"));
    assert_eq!(parsed.user_caption.as_deref(), Some("hello"));
    let other = f.app.state.workspaces[1].tabs[0].root_pane;
    let moved = f.app.handle_pane_move(
        "m".into(),
        PaneMoveParams {
            pane_id: before["result"]["pane_id"].as_str().unwrap().to_owned(),
            destination: PaneMoveDestination::Tab {
                tab_id: f.app.public_tab_id(1, 0).unwrap(),
                target_pane_id: f.app.public_pane_id(1, other),
                split: SplitDirection::Down,
                ratio: None,
            },
            focus: false,
        },
    );
    let moved: Value = serde_json::from_str(&moved).unwrap();
    let after = f.snapshot();
    assert!(after["result"]["pane_id"].is_string(), "{after}");
    assert_ne!(before["result"]["pane_id"], after["result"]["pane_id"]);
    assert_eq!(
        after["result"]["pane_id"], moved["result"]["move_result"]["pane"]["pane_id"],
        "{moved}"
    );
    f.app.state.assert_invariants_for_test();
    assert!(f.rx.try_recv().is_err());
}

#[tokio::test]
async fn voice_caption_preserves_full_graphemes_from_the_current_tray() {
    for caption in [
        "cafe\u{301}",
        "\u{1f469}\u{200d}\u{1f4bb}",
        "\u{915}\u{93f}",
    ] {
        let row = LIVE.replace("hello", caption);
        // Push the earlier tray into history so the physical row has a
        // different index from its row in the terminal's full buffer.
        let mut rows = vec![RULE, ">", RULE, LIVE, RULE, "? for shortcuts"];
        rows.extend([""; 24]);
        rows.extend([
            RULE,
            ">",
            RULE,
            "  ● Agent(Worker) running",
            &row,
            RULE,
            "? for shortcuts",
        ]);
        let f = Fixture::new(&rows);
        let snapshot = f.snapshot();
        let result = &snapshot["result"];
        let live = serde_json::from_value(result["agy_live"].clone()).unwrap();
        let parsed = crate::voice::Snapshot::parse(result["text"].as_str().unwrap(), live);
        assert_eq!(parsed.user_caption.as_deref(), Some(caption), "{snapshot}");
    }
}

#[tokio::test]
async fn voice_start_is_one_owner_prompt_and_refuses_drafts_and_unread_boxes() {
    let mut f = Fixture::new(&[RULE, "\x1b[94m>\x1b[39m ", RULE, "? for shortcuts\x1b[2;3H"]);
    let response = f.start();
    assert!(response["result"].is_object(), "{response}");
    assert_eq!(f.rx.try_recv().unwrap().as_ref(), b"/voice live\r");
    assert!(f.rx.try_recv().is_err());
    f.assert_owner();
    // Even before agy redraws the box, recent input prevents a second write.
    assert_eq!(f.start()["error"]["code"], "input_box_has_text");
    assert!(f.rx.try_recv().is_err());
    let mut draft = Fixture::new(&[
        RULE,
        "\x1b[94m>\x1b[39m draft",
        RULE,
        "? for shortcuts\x1b[2;3H",
    ]);
    assert_eq!(draft.start()["error"]["code"], "input_box_has_text");
    assert!(draft.rx.try_recv().is_err());
    let mut unread = Fixture::new(&["no input box"]);
    assert_eq!(unread.start()["error"]["code"], "input_box_unread");
    assert!(unread.rx.try_recv().is_err());
}

#[tokio::test]
async fn voice_start_ignores_a_quoted_live_row_above_the_current_box() {
    let mut f = Fixture::new(&[
        RULE,
        "> old",
        RULE,
        LIVE,
        RULE,
        "? for shortcuts",
        "The previous status was",
        LIVE,
        RULE,
        "> ",
        RULE,
        "? for shortcuts\x1b[10;3H",
    ]);
    assert_eq!(f.snapshot()["result"]["agy_live"], "inactive");
    assert!(f.start()["result"].is_object());
    assert_eq!(f.rx.try_recv().unwrap().as_ref(), b"/voice live\r");
    assert!(f.rx.try_recv().is_err());
}

#[tokio::test]
async fn voice_start_treats_an_incomplete_or_unrecognized_tray_as_unreadable() {
    for row in ["", "  ● Live 00:14 · speaking", "  ● Other", "? for short"] {
        let mut f = Fixture::new(&[RULE, "> ", RULE, row, "\x1b[2;3H"]);
        assert_eq!(f.snapshot()["result"]["agy_live"], "unknown", "{row}");
        assert_eq!(f.start()["error"]["code"], "input_box_unread", "{row}");
        assert!(f.rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn voice_start_refuses_a_live_row_below_an_empty_box_without_writing() {
    for row in [
        LIVE,
        "  ● Live 00:14 · speaking · esc hang up",
        "  ● Live 00:15 · muted · f7 hang up",
    ] {
        let mut f = Fixture::new(&[
            RULE,
            "\x1b[94m>\x1b[39m ",
            RULE,
            row,
            RULE,
            "? for shortcuts\x1b[2;3H",
        ]);
        assert_eq!(f.start()["error"]["code"], "voice_agy_live");
        assert!(f.rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn voice_snapshot_rejects_pending_replacement_and_missing_terminal() {
    let mut f = Fixture::new(&[RULE, ">", RULE, LIVE, RULE]);
    let terminal = f
        .app
        .state
        .terminals
        .get_mut(f.target.terminal_id.as_str())
        .unwrap();
    terminal.begin_managed_agent(
        "replacement".into(),
        Agent::Antigravity,
        std::time::Instant::now(),
        Duration::from_millis(100),
        Duration::from_secs(1),
    );
    assert!(terminal.managed_agent_launch_pending());
    assert_eq!(f.snapshot()["error"]["code"], "agent_changed");
    assert_eq!(f.start()["error"]["code"], "agent_changed");
    f.target.terminal_id = "gone".into();
    assert_eq!(f.snapshot()["error"]["code"], "agent_changed");
}

#[tokio::test]
async fn voice_rejects_a_changed_process_before_prompt_or_snapshot() {
    let mut f = Fixture::new(&[RULE, ">", RULE, LIVE, RULE]);
    let original = f.target.pin.clone();
    for pin in [
        AgyPin {
            start: 1,
            ..original.clone()
        },
        AgyPin {
            pid: 1,
            ..original.clone()
        },
        AgyPin {
            executable: "/bin/sh".into(),
            ..original
        },
    ] {
        f.target.pin = pin;
        assert_eq!(f.start()["error"]["code"], "agent_changed");
        assert_eq!(f.snapshot()["error"]["code"], "agent_changed");
    }
    assert!(f.rx.try_recv().is_err());
}
