#![cfg(unix)]

//! Exercise the hidden SSH and host entry points with an isolated JSON API.
use std::fs;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::UnixListener;
use tokio::process::Command;
use tokio::time::timeout;

fn command(root: &Path) -> Command {
    let mut cmd = Command::new(env!("CARGO_BIN_EXE_herdr"));
    cmd.env_clear()
        .env("HOME", root)
        .env("XDG_CONFIG_HOME", root)
        .env("XDG_STATE_HOME", root)
        .kill_on_drop(true);
    cmd
}

async fn response(stream: &mut (impl tokio::io::AsyncRead + Unpin), expected: u8) -> Value {
    loop {
        let kind = stream.read_u8().await.unwrap();
        let len = stream.read_u32_le().await.unwrap();
        assert!(len <= 1024 * 1024);
        let mut body = vec![0; len as usize];
        stream.read_exact(&mut body).await.unwrap();
        if kind == expected {
            return serde_json::from_slice(&body).unwrap();
        }
        assert_eq!(kind, b'S');
    }
}

async fn voice_commands(root: &Path) {
    let app = if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    };
    let call_id = format!("{:032x}", std::process::id());
    let state = root.join("s".repeat(120));
    let dir = state.join(app).join("voice");
    let socket = root.join("stub.sock");
    let api = UnixListener::bind(&socket).unwrap();
    let (requests, mut seen) = tokio::sync::mpsc::channel(8);
    let expected_call = call_id.clone();
    let stub = tokio::spawn(async move {
        loop {
            let mut stream = BufReader::new(api.accept().await.unwrap().0);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "voice.call.pane");
            assert_eq!(request["params"]["call_id"], expected_call);
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_millis() as u64;
            let deadline = request["params"]["deadline_unix_ms"].as_u64().unwrap();
            assert!(deadline > now && deadline <= now + 2000);
            assert_eq!(
                request["params"]["target"],
                json!({
                    "terminal_id":"t-stable", "pin":{"pid":42, "start":123456, "executable":"/test/agy"}
                })
            );
            let result = match request["params"]["action"].as_str().unwrap() {
                "snapshot" => {
                    json!({"pane_id":"w2:p3","text":"● Live 00:01 · listening · You: welcome · f6 mute · f7 hang up","working":true})
                }
                action => {
                    requests.send(json!(action)).await.unwrap();
                    json!({})
                }
            };
            let reply = json!({"id": request["id"], "result": result});
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    });

    let mut host = command(root)
        .args([
            "voice-call-host",
            "--call-id",
            &call_id,
            "--pane",
            "w1:p1",
            "--terminal-id",
            "t-stable",
            "--agent-pid",
            "42",
            "--agent-start",
            "123456",
            "--agent-executable",
            "/test/agy",
            "--agent-label",
            "fleet",
            "--port",
            "0",
            "--dir",
        ])
        .arg(&dir)
        .arg("--api-socket")
        .arg(&socket)
        .spawn()
        .unwrap();
    assert_eq!(seen.recv().await.unwrap(), "start");
    // The optional --active lookup uses the host registry. The returned
    // --call command must also work in a fresh SSH environment without it.
    let mut active = command(root)
        .env("XDG_STATE_HOME", &state)
        .args(["voice-attach", "--active"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let initial = response(active.stdout.as_mut().unwrap(), b'S').await;
    assert_eq!(initial["call_id"], call_id);
    assert_eq!(initial["state"], "starting");

    let mut phone = command(root)
        .args(["voice-attach", "--call", &call_id])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let mut stdout = phone.stdout.take().unwrap();
    let mut stdin = phone.stdin.take().unwrap();
    let mut initial = response(&mut stdout, b'S').await;
    assert_eq!(initial["call_id"], call_id);
    assert_eq!(initial["state"], "starting");
    assert!(active.wait().await.unwrap().success());
    while initial["user_caption"].is_null() {
        initial = response(&mut stdout, b'S').await;
    }
    assert_eq!(initial["user_caption"], "welcome");
    assert_eq!(initial["agy_muted"], false);
    assert_eq!(initial["pane_id"], "w2:p3");
    let status: Value =
        serde_json::from_slice(&fs::read(dir.join(format!("{call_id}.json"))).unwrap()).unwrap();
    assert_eq!(status["pane_id"], "w2:p3");
    stdin
        .write_all(b"C\x0d\0\0\0{\"op\":\"mute\"}")
        .await
        .unwrap();
    assert_eq!(seen.recv().await.unwrap(), "mute");
    stdin
        .write_all(b"C\x0f\0\0\0{\"op\":\"hangup\"}")
        .await
        .unwrap();
    assert_eq!(seen.recv().await.unwrap(), "stop");
    loop {
        let state = response(&mut stdout, b'S').await;
        if state["state"] == "ended" {
            assert_eq!(state["reason"], "hangup");
            break;
        }
    }
    assert!(host.wait().await.unwrap().success());
    assert!(phone.wait().await.unwrap().success());
    stub.abort();
    assert!(dir.join(format!("{call_id}.log")).is_file());
    for id in [call_id.as_str(), "unknown"] {
        let result = command(root)
            .args(["voice-attach", "--call", id])
            .output()
            .await
            .unwrap();
        assert_eq!(result.status.code(), Some(2));
        let mut bytes = result.stdout.as_slice();
        assert_eq!(
            response(&mut bytes, b'S').await,
            json!({"v":1,"call_id":id,"state":"ended","reason":"no_such_call"})
        );
        assert!(bytes.is_empty());
    }
}

#[tokio::test]
async fn voice_hidden_commands_use_supplied_socket_and_pipe_framed_bytes() {
    let root = std::env::temp_dir().join(format!("vh-{}", std::process::id()));
    fs::create_dir(&root).unwrap();
    let result = timeout(Duration::from_secs(8), voice_commands(&root)).await;
    fs::remove_dir_all(root).unwrap();
    result.unwrap();
}
