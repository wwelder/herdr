use super::*;
use crate::api::server::remote_gate::test_app;
use crate::detect::{Agent, AgentState};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::fs::{self, File};

struct FakeHost {
    app: test_app::Harness,
    mic: Option<Option<String>>,
    verified: bool,
    replaced: bool,
    draft: bool,
    live: bool,
    lookups: Cell<usize>,
    spawns: Cell<usize>,
    end_reason: Option<&'static str>,
    socket_error: bool,
    ignore_stop: bool,
    lock: RefCell<Option<File>>,
    legacy: bool,
    attach: RefCell<Option<voice::executable::AttachExecutable>>,
    stops: RefCell<Vec<&'static str>>,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_millis() as u64
}

fn fixture(id: &str, started: u64) -> CallStatus {
    CallStatus {
        v: 1,
        call_id: id.into(),
        pane_id: "w2:p1".into(),
        agent: "fleet".into(),
        port: voice::voice_port(),
        pid: std::process::id(),
        state: "listening".into(),
        attached: true,
        muted: false,
        started_unix_ms: started,
        ended_unix_ms: None,
        reason: None,
        stopping: false,
        agy_stop_confirmed: None,
    }
}

impl FakeHost {
    fn new() -> Self {
        let app = test_app::start("voice");
        app.with_granted_terminal(|terminal| {
            // Changing the harness's Pi occupant releases its name. Give the
            // new agy occupant a matching session before naming it.
            terminal.set_detected_state(Some(Agent::Antigravity), AgentState::Idle);
            terminal.set_persisted_agent_session(crate::agent_resume::PersistedAgentSession {
                source: "herdr".into(),
                agent: "agy".into(),
                session_ref: crate::agent_resume::AgentSessionRef::id("voice-test").unwrap(),
            });
            terminal.set_agent_name("llm-opt".into());
        });
        Self {
            app,
            mic: Some(Some(format!("127.0.0.1:{}", voice::voice_port()))),
            verified: true,
            replaced: false,
            draft: false,
            live: false,
            lookups: Cell::default(),
            spawns: Cell::default(),
            end_reason: None,
            socket_error: false,
            ignore_stop: false,
            lock: RefCell::default(),
            legacy: false,
            attach: RefCell::default(),
            stops: RefCell::default(),
        }
    }

    fn hold(&self, id: &str) {
        let path = self.app.dir.0.join("active.lock");
        fs::create_dir_all(&self.app.dir.0).unwrap();
        fs::write(&path, id).unwrap();
        let lock = File::open(path).unwrap();
        lock.try_lock().unwrap();
        self.lock.replace(Some(lock));
    }

    fn write(&self, call: &CallStatus) {
        let dir = &self.app.dir.0;
        fs::create_dir_all(dir).unwrap();
        fs::write(
            dir.join(format!("{}.json", call.call_id)),
            serde_json::to_vec(call).unwrap(),
        )
        .unwrap();
    }

    fn request(&self, method: &str, params: Value) -> Value {
        let request = serde_json::from_value(json!({
            "method": format!("voice.call.{method}"), "params": params, "id": "test"
        }))
        .unwrap();
        let response = handle_with(request, &self.app.api_tx, self);
        let value: Value = serde_json::from_str(&response).unwrap();
        assert_eq!(value["id"], "test");
        if value.get("result").is_some() {
            serde_json::from_str::<SuccessResponse>(&response).unwrap();
        }
        value
    }

    fn start(&self, target: &str) -> Value {
        self.request("start", json!({"target": target}))
    }

    fn end(&self, call_id: &str) {
        self.attach.take();
        let mut call = voice::read_status(&self.app.dir.0, call_id).unwrap();
        call.state = "ended".into();
        call.ended_unix_ms = Some(now_ms());
        call.reason = Some("hangup".into());
        self.write(&call);
    }
}

impl CallHost for FakeHost {
    fn dir(&self) -> io::Result<PathBuf> {
        Ok(self.app.dir.0.clone())
    }

    fn foreground(&self, _: Option<u32>) -> Result<Foreground, Failure> {
        self.lookups.set(self.lookups.get() + 1);
        if !self.verified {
            return Err(Failure::Error(
                "voice_not_agy",
                "cannot verify the foreground agy process".into(),
            ));
        }
        Ok(Foreground {
            pin: AgyPin {
                pid: 0,
                start: u64::from(self.replaced),
                executable: "/test/agy".into(),
            },
            microphone: self.mic.clone(),
        })
    }

    fn spawn(&self, command: Command) -> io::Result<u32> {
        self.spawns.set(self.spawns.get() + 1);
        assert_eq!(
            command.get_program(),
            std::env::current_exe().unwrap().as_os_str()
        );
        let args: Vec<_> = command
            .get_args()
            .map(|arg| arg.to_str().unwrap())
            .collect();
        let (tx, rx) = std::sync::mpsc::channel();
        self.app
            .with_granted_terminal(move |terminal| tx.send(terminal.id.to_string()).unwrap());
        let terminal_id = rx.recv().unwrap();
        let id = args[2];
        assert_eq!(id.len(), 32);
        assert!(id.bytes().all(|b| b.is_ascii_hexdigit()));
        assert_eq!(
            args,
            [
                "voice-call-host",
                "--call-id",
                id,
                "--pane",
                &self.app.pane_ids[0],
                "--agent-label",
                "llm-opt",
                "--terminal-id",
                &terminal_id,
                "--agent-pid",
                "0",
                "--agent-start",
                if self.replaced { "1" } else { "0" },
                "--agent-executable",
                "/test/agy",
                "--port",
                &voice::voice_port().to_string(),
                "--dir",
                self.app.dir.0.to_str().unwrap(),
                "--api-socket",
                crate::api::socket_path().to_str().unwrap(),
            ]
        );
        let mut call = fixture(id, now_ms());
        call.pane_id = args[4].into();
        call.agent = args[6].into();
        call.state = "starting".into();
        if let Some(reason) = self.end_reason {
            if reason == "busy" {
                self.hold("winner");
                self.write(&fixture("winner", now_ms()));
            }
            call.state = "ended".into();
            call.reason = Some(reason.into());
            call.ended_unix_ms = Some(now_ms());
        } else {
            self.hold(id);
            if !self.legacy {
                self.attach
                    .replace(Some(voice::executable::AttachExecutable::create(
                        &self.app.dir.0,
                        id,
                    )?));
            }
            // Draw the box only after the server has spawned the host.
            let draft = if self.draft { "draft" } else { "" };
            let live = self.live;
            self.app.control.send(Box::new(move |app| {
                let pane = app.state.workspaces[0].tabs[0].root_pane;
                let runtime = app.state.runtime_for_pane_in_workspace(&app.terminal_runtimes, 0, pane).unwrap();
                let rule = "─".repeat(40);
                let tray = if live {
                    format!("  ● Live 00:14 · listening · esc hang up\r\n{rule}\r\n")
                } else {
                    String::new()
                };
                runtime.test_process_pty_bytes(format!("{rule}\r\n\x1b[94m>\x1b[39m {draft}\r\n{rule}\r\n{tray}? for shortcuts\x1b[2;3H").as_bytes());
            })).unwrap();
        }
        self.write(&call);
        Ok(call.pid)
    }

    fn hangup(&self, dir: &Path, call_id: &str) -> io::Result<()> {
        assert_eq!(dir, self.app.dir.0);
        self.stops.borrow_mut().push("hangup");
        if self.socket_error {
            return Err(io::ErrorKind::ConnectionRefused.into());
        }
        if !self.ignore_stop {
            self.end(call_id);
        }
        Ok(())
    }

    fn terminate(&self, pid: u32, call_id: &str) -> io::Result<()> {
        assert_eq!(pid, std::process::id());
        self.stops.borrow_mut().push("terminate");
        if self.ignore_stop {
            return Err(io::ErrorKind::PermissionDenied.into());
        }
        self.end(call_id);
        Ok(())
    }
}

#[test]
fn checks_target_and_agent_before_environment_then_busy_before_spawn() {
    let mut host = FakeHost::new();
    host.hold("active");
    host.write(&fixture("active", now_ms()));
    let correct = host.mic.take();
    host.mic = Some(None);
    assert_eq!(host.start("absent")["error"]["code"], "agent_not_found");
    host.verified = false;
    assert_eq!(host.start("other-agent")["error"]["code"], "voice_not_agy");
    assert_eq!(
        host.start(&host.app.pane_ids[1])["error"]["code"],
        "voice_not_agy"
    );
    assert_eq!(host.lookups.get(), 2);
    host.verified = true;

    let missing = host.start("llm-opt");
    assert_eq!(missing["error"]["code"], "voice_needs_restart");
    let message = missing["error"]["message"].as_str().unwrap();
    assert!(message.contains("agy --conversation <id>"));
    assert!(message.contains(&format!(
        "ANTIGRAVITY_MIC=127.0.0.1:{}",
        voice::voice_port()
    )));
    host.mic = Some(Some("192.0.2.1:47130".into()));
    assert_eq!(
        host.start("llm-opt")["error"]["code"],
        "voice_needs_restart"
    );
    host.mic = correct;
    let busy = host.start("llm-opt");
    assert_eq!(busy["error"]["code"], "voice_busy");
    assert_eq!(
        busy["error"]["data"],
        json!({"active_call_id":"active","active_pane_id":"w2:p1"})
    );
    assert_eq!(host.spawns.get(), 0);
}

#[test]
fn voice_executable_prefers_the_serving_update_over_a_stale_install() {
    let dir = crate::guest::store::tests::TempDir::new("voice-update");
    let build = dir.0.join("updates/2026-12-17-0123456789ab");
    fs::create_dir_all(&build).unwrap();
    let serving = build.join("herdr");
    let installed = dir.0.join("herdr");
    fs::write(&serving, b"voice").unwrap();
    fs::write(&installed, b"pre-voice").unwrap();
    assert_eq!(
        voice_executable(serving.clone(), || Ok(installed)).unwrap(),
        serving
    );
}

#[test]
fn voice_executable_uses_the_replacement_for_a_deleted_image() {
    let dir = crate::guest::store::tests::TempDir::new("voice-replaced");
    fs::create_dir_all(&dir.0).unwrap();
    let installed = dir.0.join("herdr");
    fs::write(&installed, b"replacement").unwrap();
    for gone in [
        dir.0.join("updates/old/herdr"),
        dir.0.join("herdr (deleted)"),
    ] {
        assert_eq!(
            voice_executable(gone, || Ok(installed.clone())).unwrap(),
            installed
        );
    }
}

#[test]
fn unreadable_environment_allows_start_by_pane_and_returns_attach_command() {
    let mut host = FakeHost::new();
    host.mic = None;
    let result = &host.start(&host.app.pane_ids[0])["result"];
    assert_eq!(host.spawns.get(), 1);
    assert_eq!(
        host.app.pty_text(0, Duration::from_millis(50)),
        "/voice live\r"
    );
    assert_eq!(
        host.app.granted_turn_origin(),
        (Some(crate::terminal::TurnOrigin::Mine), 0)
    );
    let id = result["call_id"].as_str().unwrap();
    let attach = host.app.dir.0.join("bin").join(format!("herdr-{id}"));
    assert!(attach.is_file());
    assert_eq!(
        result,
        &json!({
            "type":"voice_call_started", "call_id":id, "pane_id":host.app.pane_ids[0],
            "agent":"llm-opt", "state":"starting", "port":voice::voice_port(),
            "attach":[attach,"voice-attach","--call",id]
        })
    );
    assert_eq!(
        host.request("stop", json!({"call_id":id}))["result"]["state"],
        "ended"
    );
    assert!(!attach.exists());
}

#[test]
fn voice_start_cancels_a_legacy_host_without_an_attach_executable_before_writing() {
    let mut host = FakeHost::new();
    host.legacy = true;
    assert_eq!(host.start("llm-opt")["error"]["code"], "voice_start_failed");
    assert_eq!(*host.stops.borrow(), ["hangup"]);
    assert!(host.app.pty.try_recv().is_err());
}

#[test]
fn voice_status_and_start_clean_orphans_but_preserve_a_starting_or_stopping_host() {
    let host = FakeHost::new();
    host.hold("current");
    let dir = &host.app.dir.0;
    let bin = dir.join("bin");
    crate::platform::ensure_remote_ssh_config_dir(&bin).unwrap();
    let link = |id| voice::executable::path(dir, id);
    for id in ["current", "crashed", "no-status"] {
        fs::write(link(id), b"exe").unwrap();
    }
    fs::write(bin.join("other"), b"unrelated").unwrap();
    host.write(&fixture("crashed", now_ms()));
    // Current host has its lock but no status yet. A different host died
    // before its first save, and a third left a stale live status.
    let status = host.request("status", json!({}));
    assert_eq!(status["result"]["calls"][0]["reason"], "host_died");
    assert!(!link("crashed").exists());
    assert!(!link("no-status").exists());
    assert!(link("current").exists());
    host.write(&CallStatus {
        stopping: true,
        ..fixture("current", now_ms())
    });
    assert_eq!(host.start("llm-opt")["error"]["code"], "voice_busy");
    assert!(link("current").exists());
    drop(host.lock.take());
    assert_eq!(host.start("llm-opt")["result"]["state"], "starting");
    assert!(!link("current").exists());
    assert!(bin.join("other").exists());
}

#[test]
fn voice_start_rejects_a_host_that_stops_before_or_after_the_write() {
    for before in [true, false] {
        let host = FakeHost::new();
        // Interpose at the app handoff and at the PTY receipt, without sleeps.
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<crate::api::ApiRequestMessage>();
        let app = host.app.api_tx.clone();
        let bridge = std::thread::spawn(move || {
            app.send(rx.blocking_recv().unwrap()).unwrap(); // probe
            let mut msg = rx.blocking_recv().unwrap();
            let Method::VoiceCallStart(params) = &msg.request.method else {
                panic!()
            };
            let (_, bound) = params.ready.clone().unwrap();
            let end = || {
                let mut call = voice::read_status(&bound.dir, &bound.call_id).unwrap();
                call.state = "ended".into();
                call.reason = Some("hangup".into());
                call.ended_unix_ms = Some(now_ms());
                call.save(&bound.dir).unwrap();
            };
            if before {
                end();
            }
            let (receipt, result) = std::sync::mpsc::channel();
            let reply = std::mem::replace(&mut msg.respond_to, receipt);
            app.send(msg).unwrap();
            let response = result.recv_timeout(Duration::from_secs(2)).unwrap();
            if !before {
                end();
            }
            reply.send(response).unwrap();
        });
        let request = serde_json::from_value(json!({
            "method": "voice.call.start", "params": {"target":"llm-opt"}, "id":"test"
        }))
        .unwrap();
        let reply: Value = serde_json::from_str(&handle_with(request, &tx, &host)).unwrap();
        bridge.join().unwrap();
        assert_eq!(reply["error"]["code"], "voice_call_ended", "{reply}");
        if before {
            assert_eq!(*host.stops.borrow(), ["hangup"]);
        } else {
            let (_, bytes) = host.app.pty.recv_timeout(Duration::from_secs(1)).unwrap();
            assert_eq!(bytes.as_ref(), b"/voice live\r");
        }
        assert!(host.app.pty.try_recv().is_err());
    }
}

#[test]
fn voice_bound_call_requires_the_matching_live_host_record_and_lock() {
    let host = FakeHost::new();
    let call = fixture("original", now_ms());
    let bound = voice::BoundCall {
        dir: host.app.dir.0.clone(),
        call_id: call.call_id.clone(),
        pid: call.pid,
    };
    host.hold("original");
    assert!(!bound.live());
    host.write(&call);
    assert!(bound.live());
    host.write(&CallStatus {
        stopping: true,
        ..call.clone()
    });
    assert!(!bound.live());
    assert_eq!(host.start("llm-opt")["error"]["code"], "voice_busy");
    host.write(&CallStatus {
        pid: u32::MAX,
        ..call.clone()
    });
    assert!(!bound.live());
    host.write(&call);
    drop(host.lock.take());
    assert!(!bound.live());
    host.hold("new");
    assert!(!bound.live());
}

#[test]
fn held_lock_covers_host_startup_and_an_unlocked_file_does_not_block_start() {
    let host = FakeHost::new();
    fs::create_dir_all(&host.app.dir.0).unwrap();
    let path = host.app.dir.0.join("active.lock");
    fs::write(&path, "starting\n").unwrap();
    let lock = File::open(path).unwrap();
    lock.try_lock().unwrap();
    let busy = host.start("llm-opt");
    assert_eq!(busy["error"]["code"], "voice_busy");
    assert_eq!(busy["error"]["data"]["active_call_id"], "starting");
    assert_eq!(host.spawns.get(), 0);
    drop(lock);
    assert_eq!(host.start("llm-opt")["result"]["state"], "starting");
}

#[test]
fn maps_host_start_failures_including_losing_a_concurrent_start() {
    let mut host = FakeHost::new();
    host.end_reason = Some("port_in_use");
    assert_eq!(host.start("llm-opt")["error"]["code"], "voice_port_in_use");
    host.end_reason = Some("error:bind");
    assert_eq!(host.start("llm-opt")["error"]["code"], "voice_start_failed");
    host.end_reason = Some("agent_changed");
    assert_eq!(host.start("llm-opt")["error"]["code"], "agent_changed");
    assert!(host.app.pty.try_recv().is_err());
    host.end_reason = Some("busy");
    let busy = host.start("llm-opt");
    assert_eq!(busy["error"]["code"], "voice_busy");
    assert_eq!(
        busy["error"]["data"],
        json!({"active_call_id":"winner","active_pane_id":"w2:p1"})
    );
    assert_eq!(host.spawns.get(), 4);
}

#[test]
fn stop_uses_socket_then_falls_back_and_is_idempotent() {
    for socket_error in [false, true] {
        let mut host = FakeHost::new();
        host.socket_error = socket_error;
        host.hold("active");
        host.write(&fixture("active", now_ms()));
        for _ in 0..2 {
            let reply = host.request("stop", json!({"call_id":"active"}));
            assert_eq!(
                reply["result"],
                json!({
                    "type":"voice_call_stopped","call_id":"active","state":"ended"
                })
            );
        }
        let expected = if socket_error {
            vec!["hangup", "terminate"]
        } else {
            vec!["hangup"]
        };
        assert_eq!(*host.stops.borrow(), expected);
    }
}

#[test]
fn status_filters_by_id_and_end_time_and_reports_dead_hosts_newest_first() {
    let host = FakeHost::new();
    let now = now_ms();
    let all = || host.request("status", json!({}))["result"].clone();
    assert_eq!(
        all(),
        json!({"type":"voice_call_status","calls":[],"port":voice::voice_port()})
    );
    let live = fixture("active", now - DAY_MS * 2);
    host.hold("active");
    host.write(&live);
    let mut expired = fixture("old", now - DAY_MS * 3);
    expired.state = "ended".into();
    expired.ended_unix_ms = Some(now - DAY_MS - 1);
    host.write(&expired);
    let mut recent = fixture("recent", now - DAY_MS - 1);
    recent.state = "ended".into();
    recent.ended_unix_ms = Some(now - 10);
    recent.reason = Some("hangup".into());
    recent.pid = u32::MAX;
    host.write(&recent);
    let mut dead = fixture("gone", now - 5);
    dead.pid = u32::MAX;
    host.write(&dead);
    let result = all();
    let calls = result["calls"].as_array().unwrap();
    assert_eq!(calls.len(), 3);
    assert_eq!(calls[0]["call_id"], "gone");
    assert_eq!(calls[0]["state"], "ended");
    assert_eq!(calls[0]["reason"], "host_died");
    assert_eq!(calls[0]["agy_stop_confirmed"], false);
    assert_eq!(
        host.request("stop", json!({"call_id":"gone"}))["result"]["agy_stop_confirmed"],
        false
    );
    assert_eq!(calls[0]["attached"], false);
    assert!(calls[0]["ended_unix_ms"].is_u64());
    assert_eq!(calls[1], json!(recent));
    assert_eq!(calls[2], json!(live));
    assert_eq!(
        host.request("status", json!({"call_id":"recent"}))["result"]["calls"],
        json!([recent])
    );
    assert_eq!(
        host.request("status", json!({"call_id":"old"}))["result"]["calls"],
        json!([])
    );
    assert_eq!(
        host.request("stop", json!({"call_id":"gone"}))["result"]["state"],
        "ended"
    );
    assert!(host.stops.borrow().is_empty());
}

#[test]
fn stop_refuses_unknown_and_invalid_ids_without_signalling_anything() {
    let host = FakeHost::new();
    assert_eq!(
        host.request("stop", json!({"call_id":"missing"}))["error"]["code"],
        "voice_call_not_found"
    );
    for method in ["stop", "status"] {
        for id in ["", "../elsewhere", "/absolute", "nested/id", "thing.sock"] {
            assert_eq!(
                host.request(method, json!({"call_id":id}))["error"]["code"],
                "invalid_params"
            );
        }
    }
    assert!(host.stops.borrow().is_empty());
}

#[test]
fn voice_status_does_not_retire_a_host_publishing_its_final_record() {
    let host = FakeHost::new();
    let call = fixture("finishing", now_ms());
    host.write(&call);
    let previous = File::open(host.app.dir.0.join("finishing.json")).unwrap();
    previous.lock().unwrap();
    assert_eq!(check_host(&host.app.dir.0, call.clone()).unwrap(), call);
    host.end(&call.call_id);
    drop(previous);
    assert_eq!(
        check_host(&host.app.dir.0, call).unwrap().reason.as_deref(),
        Some("hangup")
    );
}

#[test]
fn normal_exit_wins_a_race_with_a_live_snapshot_and_a_dead_host_allows_a_new_start() {
    let host = FakeHost::new();
    let mut snapshot = fixture("previous", now_ms());
    snapshot.pid = u32::MAX;
    host.write(&snapshot);
    host.end(&snapshot.call_id);
    let final_call = check_host(&host.app.dir.0, snapshot).unwrap();
    assert_eq!(final_call.reason.as_deref(), Some("hangup"));
    let mut orphan = fixture("orphan", now_ms());
    orphan.pid = u32::MAX;
    host.write(&orphan);
    assert_eq!(host.start("llm-opt")["result"]["state"], "starting");
}

#[test]
fn reused_pid_cannot_revive_an_orphan_or_hang_up_another_call() {
    let host = FakeHost::new();
    host.write(&fixture("stale", now_ms()));
    fs::write(host.app.dir.0.join("active.lock"), "stale").unwrap();
    assert_eq!(host.start("llm-opt")["result"]["state"], "starting");
    let read = |id| voice::read_status(&host.app.dir.0, id).unwrap();
    assert_eq!(read("stale").reason.as_deref(), Some("host_died"));
    host.write(&fixture("unrelated", now_ms()));
    assert_eq!(
        host.request("stop", json!({"call_id":"unrelated"}))["result"]["state"],
        "ended"
    );
    assert!(host.stops.borrow().is_empty());
    let retired = read("unrelated");
    assert_eq!(retired.reason.as_deref(), Some("host_died"));
    drop(host.lock.take());
    host.hold("unrelated");
    assert_eq!(
        host.request("status", json!({"call_id":"unrelated"}))["result"]["calls"],
        json!([retired])
    );
}

#[test]
fn unconfirmed_hangup_reports_timeout() {
    let mut host = FakeHost::new();
    host.ignore_stop = true;
    host.hold("active");
    host.write(&fixture("active", now_ms()));
    for socket_error in [false, true] {
        host.socket_error = socket_error;
        assert!(matches!(
            stop("active", &host, Duration::ZERO),
            Err(Failure::Error("timeout", _))
        ));
    }
    assert_eq!(*host.stops.borrow(), ["hangup", "hangup", "terminate"]);
}

#[test]
fn voice_start_cancels_bound_host_and_preserves_prompt_error() {
    for replaced in [false, true] {
        let mut host = FakeHost::new();
        host.replaced = replaced;
        host.draft = true;
        let error = host.start("llm-opt");
        let code = if replaced {
            "agent_changed"
        } else {
            "input_box_has_text"
        };
        assert_eq!(error["error"]["code"], code, "{error}");
        assert_eq!(*host.stops.borrow(), ["hangup"]);
        assert!(host.app.pty.try_recv().is_err());
    }
}

#[test]
fn voice_start_cancels_bound_host_when_agy_is_still_live() {
    let mut host = FakeHost::new();
    host.live = true;
    let error = host.start("llm-opt");
    assert_eq!(error["error"]["code"], "voice_agy_live", "{error}");
    assert_eq!(*host.stops.borrow(), ["hangup"]);
    assert!(host.app.pty.try_recv().is_err());
}
