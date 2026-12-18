use super::*;
use crate::api::schema::{PaneMoveDestination, PaneMoveParams, SplitDirection};
use crate::terminal::TurnOrigin;
use crate::workspace::Workspace;
use serde_json::Value;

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
                agent_pid: 0,
                agent_start: 0,
            },
            rx,
        }
    }

    fn call(&mut self, action: VoiceAction) -> Value {
        let (tx, rx) = std::sync::mpsc::channel();
        self.app.handle_voice_pane(
            "v".into(),
            VoicePaneParams {
                target: self.target.clone(),
                action,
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
    let before = f.call(VoiceAction::Snapshot);
    let screen = before["result"]["text"].as_str().unwrap();
    assert!(screen.contains("\x1b["));
    let parsed = crate::voice::Snapshot::parse(screen);
    assert_eq!(parsed.agent_caption.as_deref(), Some("Actual answer"));
    assert_eq!(parsed.user_caption.as_deref(), Some("hello"));
    assert_eq!(parsed.muted, Some(false));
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
    let after = f.call(VoiceAction::Snapshot);
    assert!(after["result"]["pane_id"].is_string(), "{after}");
    assert_ne!(before["result"]["pane_id"], after["result"]["pane_id"]);
    assert_eq!(
        after["result"]["pane_id"], moved["result"]["move_result"]["pane"]["pane_id"],
        "{moved}"
    );
    f.app.state.assert_invariants_for_test();
    f.call(VoiceAction::Unmute);
    assert!(f.rx.try_recv().is_err());
    f.call(VoiceAction::Mute);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(1), f.rx.recv())
            .await
            .unwrap()
            .unwrap()
            .as_ref(),
        b"\x1b[17~"
    );
    f.assert_owner();
}

#[tokio::test]
async fn voice_prompts_are_owner_input_and_still_refuse_drafts() {
    for (action, expected) in [
        (VoiceAction::Start, "/voice live"),
        (VoiceAction::Stop, "/voice stop"),
    ] {
        let mut f = Fixture::new(&[RULE, "\x1b[94m>\x1b[39m ", RULE, "? for shortcuts\x1b[2;3H"]);
        let response = f.call(action);
        assert!(response["result"].is_object(), "{response}");
        assert_eq!(f.rx.try_recv().unwrap(), expected);
        assert_eq!(f.rx.try_recv().unwrap().as_ref(), b"\r");
        f.assert_owner();
        let mut draft = Fixture::new(&[
            RULE,
            "\x1b[94m>\x1b[39m draft",
            RULE,
            "? for shortcuts\x1b[2;3H",
        ]);
        assert_eq!(draft.call(action)["error"]["code"], "input_box_has_text");
        assert!(draft.rx.try_recv().is_err());
    }
}

#[tokio::test]
async fn voice_rejects_lost_or_replaced_agent_on_every_action() {
    let mut f = Fixture::new(&[RULE, ">", RULE, LIVE, RULE]);
    for action in [
        VoiceAction::Start,
        VoiceAction::Snapshot,
        VoiceAction::Mute,
        VoiceAction::Unmute,
        VoiceAction::Stop,
    ] {
        f.target.agent_start = 1;
        assert_eq!(f.call(action)["error"]["code"], "agent_changed");
        f.target.agent_start = 0;
        for agent in [Some(Agent::Pi), None] {
            f.app
                .state
                .terminals
                .get_mut(f.target.terminal_id.as_str())
                .unwrap()
                .set_detected_state(agent, AgentState::Idle);
            assert_eq!(f.call(action)["error"]["code"], "agent_changed");
        }
        f.app
            .state
            .terminals
            .get_mut(f.target.terminal_id.as_str())
            .unwrap()
            .set_detected_state(Some(Agent::Antigravity), AgentState::Idle);
    }
    assert!(f.rx.try_recv().is_err());
}
