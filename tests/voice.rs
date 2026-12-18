#![cfg(herdr_voice)]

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

// Pin the live test process. No terminal, agent or Herdr server is involved.
#[cfg(target_os = "linux")]
fn own_start_token() -> u64 {
    fs::read_to_string("/proc/self/stat")
        .unwrap()
        .rsplit_once(')')
        .unwrap()
        .1
        .split_whitespace()
        .nth(19)
        .unwrap()
        .parse()
        .unwrap()
}

#[cfg(target_os = "macos")]
fn own_start_token() -> u64 {
    let mut info = std::mem::MaybeUninit::<libc::proc_bsdinfo>::uninit();
    let size = std::mem::size_of_val(&info) as libc::c_int;
    // SAFETY: the kernel writes into the sized buffer for our own process.
    let info = unsafe {
        assert_eq!(
            libc::proc_pidinfo(
                std::process::id() as _,
                libc::PROC_PIDTBSDINFO,
                0,
                info.as_mut_ptr().cast(),
                size
            ),
            size
        );
        info.assume_init()
    };
    info.pbi_start_tvsec * 1_000_000 + info.pbi_start_tvusec
}

async fn voice_commands(root: &Path, agent_changed: bool) {
    let app = if cfg!(debug_assertions) {
        "herdr-dev"
    } else {
        "herdr"
    };
    let call_id = format!("{:031x}{}", std::process::id(), u8::from(agent_changed));
    let state = root.join("s".repeat(120));
    let dir = state.join(app).join("voice");
    let socket = root.join("stub.sock");
    let api = UnixListener::bind(&socket).unwrap();
    let (requests, mut seen) = tokio::sync::mpsc::channel(8);
    let pid = std::process::id();
    let start = own_start_token();
    let exe = std::env::current_exe().unwrap();
    let expected = json!({
        "terminal_id":"t-stable", "pin":{"pid":pid, "start":start, "executable":exe}
    });
    let (change, changed) = tokio::sync::watch::channel(false);
    let stub = tokio::spawn(async move {
        loop {
            let mut stream = BufReader::new(api.accept().await.unwrap().0);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "voice.call.snapshot");
            assert_eq!(request["params"], expected);
            let _ = requests.try_send(());
            let result = json!({"pane_id":"w2:p3","text":"● Live 00:01 · listening · You: welcome · f6 mute · f7 hang up","working":true});
            let reply = if *changed.borrow() {
                json!({"id": request["id"], "error":{"code":"agent_changed","message":"terminal replaced"}})
            } else {
                json!({"id": request["id"], "result": result})
            };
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
            &pid.to_string(),
            "--agent-start",
            &start.to_string(),
            "--agent-executable",
            exe.to_str().unwrap(),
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
    seen.recv().await.unwrap();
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
    assert_eq!(initial["muted"], false);
    assert_eq!(initial["pane_id"], "w2:p3");
    let status: Value =
        serde_json::from_slice(&fs::read(dir.join(format!("{call_id}.json"))).unwrap()).unwrap();
    assert_eq!(status["pane_id"], "w2:p3");
    stdin
        .write_all(b"C\x0d\0\0\0{\"op\":\"mute\"}")
        .await
        .unwrap();
    while response(&mut stdout, b'S').await["muted"] != true {}
    let reason = if agent_changed {
        // The pinned test process remains alive while the app rejects the
        // terminal. The host must honor that response across the API socket.
        change.send(true).unwrap();
        "agent_changed"
    } else {
        stdin
            .write_all(b"C\x0f\0\0\0{\"op\":\"hangup\"}")
            .await
            .unwrap();
        "hangup"
    };
    loop {
        let state = response(&mut stdout, b'S').await;
        if state["state"] == "ended" {
            assert_eq!(state["reason"], reason);
            break;
        }
    }
    assert!(host.wait().await.unwrap().success());
    assert!(phone.wait().await.unwrap().success());
    stub.abort();
    assert!(stub.await.unwrap_err().is_cancelled());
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
    isolated_commands(false).await;
}

#[tokio::test]
async fn voice_hidden_host_honors_agent_changed_while_pid_is_alive() {
    isolated_commands(true).await;
}

async fn isolated_commands(agent_changed: bool) {
    let root = std::env::temp_dir().join(format!(
        "vh-{}-{}",
        std::process::id(),
        u8::from(agent_changed)
    ));
    fs::create_dir(&root).unwrap();
    let result = timeout(Duration::from_secs(8), voice_commands(&root, agent_changed)).await;
    fs::remove_dir_all(root).unwrap();
    result.unwrap();
}
