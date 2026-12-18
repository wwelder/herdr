#![cfg(herdr_voice)]

//! Exercise the hidden SSH and host entry points with an isolated JSON API.
use std::fs;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpStream, UnixListener};
use tokio::process::Command;
use tokio::time::timeout;

fn command(root: &Path, executable: &Path) -> Command {
    let mut cmd = Command::new(executable);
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

async fn audio_legs(port: u16) -> (TcpStream, TcpStream) {
    let addr = (std::net::Ipv4Addr::LOCALHOST, port);
    let mic = TcpStream::connect(addr).await.unwrap();
    let mut speaker = TcpStream::connect(addr).await.unwrap();
    speaker
        .write_all(b"JETSKI-AUDIO/1 speaker rate=24000\n")
        .await
        .unwrap();
    let mut reply = [0; 19];
    speaker.read_exact(&mut reply).await.unwrap();
    assert_eq!(&reply, b"\nJETSKI-AUDIO/1 OK\n");
    (mic, speaker)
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
    // This is the socket owner's image, never a program to launch.
    let exe = std::env::current_exe().unwrap();
    let expected = json!({
        "terminal_id":"t-stable", "pin":{"pid":pid, "start":start, "executable":exe}
    });
    let inactive = |text: String| Some((text, json!("inactive")));
    let active_screen = |text: String| {
        Some((
            text,
            json!({"live":"Live 00:01 · listening · You: welcome · f6 mute · f7 hang up"}),
        ))
    };
    let (screen, current) = tokio::sync::watch::channel(inactive(String::new()));
    let stub = tokio::spawn(async move {
        loop {
            let mut stream = BufReader::new(api.accept().await.unwrap().0);
            let mut line = String::new();
            stream.read_line(&mut line).await.unwrap();
            let request: Value = serde_json::from_str(&line).unwrap();
            assert_eq!(request["method"], "voice.call.snapshot");
            assert_eq!(request["params"], expected);
            let reply = if let Some((text, live)) = current.borrow().as_ref() {
                json!({"id": request["id"], "result":{"pane_id":"w2:p3","text":text,"working":false,"agy_live":live}})
            } else {
                json!({"id": request["id"], "error":{"code":"agent_changed","message":"terminal replaced"}})
            };
            let _ = requests.try_send(());
            stream
                .write_all(format!("{reply}\n").as_bytes())
                .await
                .unwrap();
        }
    });

    // Start the host from an update, then let another update delete it.
    let binary = Path::new(env!("CARGO_BIN_EXE_herdr"));
    let build = root.join("updates/old");
    fs::create_dir_all(&build).unwrap();
    let serving = build.join("herdr");
    if fs::hard_link(binary, &serving).is_err() {
        fs::copy(binary, &serving).unwrap();
    }
    let launch = |exe_path: &Path, id: &str, port: u16| {
        command(root, exe_path)
            .args([
                "voice-call-host",
                "--call-id",
                id,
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
                &port.to_string(),
                "--dir",
            ])
            .arg(&dir)
            .arg("--api-socket")
            .arg(&socket)
            .spawn()
            .unwrap()
    };
    let mut host = launch(&serving, &call_id, 0);
    seen.recv().await.unwrap(); // pre-write baseline
                                // The public start waits for the bound host to publish its status.
    while !dir.join(format!("{call_id}.json")).exists() {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let attach = dir.join("bin").join(format!("herdr-{call_id}"));
    let pinned = fs::metadata(&attach).unwrap();
    let original = fs::metadata(&serving).unwrap();
    assert_eq!(
        (pinned.dev(), pinned.ino()),
        (original.dev(), original.ino())
    );
    fs::remove_dir_all(build).unwrap();
    let started = "> /voice\nStarted voice chat · 10:23PM";
    let live = "● Live 00:01 · listening · You: welcome · f6 mute · f7 hang up";
    screen
        .send(active_screen(format!("{started}\n{live}")))
        .unwrap();
    // The optional --active lookup uses the host registry. The returned
    // --call command must also work in a fresh SSH environment without it.
    let mut active = command(root, binary)
        .env("XDG_STATE_HOME", &state)
        .args(["voice-attach", "--active"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .unwrap();
    let initial = response(active.stdout.as_mut().unwrap(), b'S').await;
    assert_eq!(initial["call_id"], call_id);
    assert_eq!(initial["state"], "starting");

    let mut phone = command(root, &attach)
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
    let port = status["port"].as_u64().unwrap() as u16;
    let stopped =
        format!("{started}\n> /voice\nStopped voice chat · 00:03: the microphone stopped");
    let reason = if agent_changed {
        // The pinned test process remains alive while the app rejects the
        // terminal. The host must honor that response across the API socket.
        screen.send(None).unwrap();
        "agent_changed"
    } else {
        let (mut mic, mut speaker) = audio_legs(port).await;
        mic.read_exact(&mut [0; 640]).await.unwrap();
        stdin
            .write_all(b"C\x0f\0\0\0{\"op\":\"hangup\"}")
            .await
            .unwrap();
        // A phone can finish its SSH upload immediately after hangup.
        // The half-closed attachment must still receive the final S.
        stdin.shutdown().await.unwrap();
        drop(stdin);
        mic.read_to_end(&mut Vec::new()).await.unwrap();
        speaker.read_to_end(&mut Vec::new()).await.unwrap();
        // Leave the row live through several fresh post-close snapshots.
        while seen.try_recv().is_ok() {}
        for _ in 0..3 {
            seen.recv().await.unwrap();
        }
        assert!(matches!(
            fs::File::open(dir.join("active.lock"))
                .unwrap()
                .try_lock_shared(),
            Err(fs::TryLockError::WouldBlock)
        ));
        let status: Value =
            serde_json::from_slice(&fs::read(dir.join(format!("{call_id}.json"))).unwrap())
                .unwrap();
        assert_ne!(status["state"], "ended");
        screen.send(inactive(stopped.clone())).unwrap();
        "hangup"
    };
    loop {
        let state = response(&mut stdout, b'S').await;
        if state["state"] == "ended" {
            assert_eq!(state["reason"], reason);
            if !agent_changed {
                assert_eq!(state["agy_stop_confirmed"], true);
            }
            break;
        }
    }
    assert!(!attach.exists());
    if !agent_changed {
        // Redial immediately on the same port, before reaping the old host.
        // The previous stop stays on screen. Both starts have the same time.
        while seen.try_recv().is_ok() {}
        let next = format!("{call_id}-redial");
        let mut redial = launch(binary, &next, port);
        seen.recv().await.unwrap();
        while !dir.join(format!("{next}.json")).exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let mut second = command(root, &dir.join("bin").join(format!("herdr-{next}")))
            .args(["voice-attach", "--call", &next])
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let out = second.stdout.as_mut().unwrap();
        let initial = response(out, b'S').await;
        assert_eq!(initial["state"], "starting");
        assert_eq!(initial["call_id"], next);
        screen
            .send(active_screen(format!("{stopped}\n{started}\n{live}")))
            .unwrap();
        let (mut mic, _speaker) = audio_legs(port).await;
        loop {
            let state = response(out, b'S').await;
            assert_ne!(state["state"], "ended", "{state}");
            if state["state"] == "listening" && state["user_caption"] == "welcome" {
                break;
            }
        }
        mic.read_exact(&mut [0; 640]).await.unwrap();
        second
            .stdin
            .as_mut()
            .unwrap()
            .write_all(b"C\x0f\0\0\0{\"op\":\"hangup\"}")
            .await
            .unwrap();
        mic.read_to_end(&mut Vec::new()).await.unwrap();
        screen
            .send(inactive(format!("{stopped}\n{stopped}")))
            .unwrap();
        loop {
            let state = response(out, b'S').await;
            if state["state"] == "ended" {
                assert_eq!(state["reason"], "hangup");
                assert_eq!(state["agy_stop_confirmed"], true);
                break;
            }
        }
        assert!(redial.wait().await.unwrap().success());
        assert!(second.wait().await.unwrap().success());
    }
    assert!(host.wait().await.unwrap().success());
    assert!(phone.wait().await.unwrap().success());
    stub.abort();
    assert!(stub.await.unwrap_err().is_cancelled());
    assert!(dir.join(format!("{call_id}.log")).is_file());
    for id in [call_id.as_str(), "unknown"] {
        let result = command(root, binary)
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
async fn voice_hidden_commands_pipe_frames_and_redial_after_the_live_row_clears() {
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
