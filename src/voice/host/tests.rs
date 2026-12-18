use super::*;
use crate::voice::pane::Snapshot;
use crate::voice::{list_statuses, read_status, send_hangup, CallStatus};
use serde_json::{json, Value};
use std::os::unix::fs::PermissionsExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Mutex;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpStream, UnixStream};
use tokio::time::sleep;

const WAIT: Duration = Duration::from_secs(4);
const GRACE: Duration = Duration::from_millis(350);
fn call_id(dir: &Path) -> &str {
    dir.file_name().unwrap().to_str().unwrap()
}

fn endpoint(dir: &Path, control: bool) -> PathBuf {
    crate::platform::voice_socket_path(call_id(dir), control).unwrap()
}

fn timing() -> Timing {
    Timing {
        connect: Duration::from_secs(2),
        grace: GRACE,
        stop: Duration::from_millis(80),
        poll: Duration::from_millis(30),
    }
}

#[derive(Default)]
struct FakePane {
    prompts: Mutex<Vec<VoiceAction>>,
    changed: AtomicBool,
    deny_peer: AtomicBool,
    lookup_delay: Duration,
    ignore_toggles: AtomicBool,
    toggles: AtomicUsize,
    screen: Mutex<Snapshot>,
    refused: bool,
}

impl Pane for FakePane {
    fn verify_peer(&self, peer: std::net::SocketAddr, local: std::net::SocketAddr) -> bool {
        std::thread::sleep(self.lookup_delay);
        !self.deny_peer.load(Ordering::Relaxed)
            && crate::platform::voice_peer_in_pane(peer, local, std::process::id()) == Some(true)
    }

    fn command(&self, action: VoiceAction) -> io::Result<()> {
        if matches!(action, VoiceAction::Mute | VoiceAction::Unmute) {
            self.toggles.fetch_add(1, Ordering::Relaxed);
            if !self.ignore_toggles.load(Ordering::Relaxed) {
                self.screen.lock().unwrap().muted = Some(action == VoiceAction::Mute);
            }
            return Ok(());
        }
        self.prompts.lock().unwrap().push(action);
        if self.refused {
            return Err(io::Error::other("input_box_not_empty"));
        }
        Ok(())
    }

    fn snapshot(&self) -> io::Result<Snapshot> {
        if self.changed.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::NotFound, "agent_changed"));
        }
        Ok(self.screen.lock().unwrap().clone())
    }
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "v-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        ensure_dir(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

struct Host {
    dir: TempDir,
    api: Arc<FakePane>,
    task: tokio::task::JoinHandle<io::Result<i32>>,
    port: u16,
}

fn state(id: &str, port: u16) -> State {
    State::new(id.into(), "w1:p2".into(), "fleet".into(), port)
}

async fn wait_status(dir: &Path, name: &str) -> CallStatus {
    timeout(WAIT, async {
        loop {
            if let Ok(status) = read_status(dir, call_id(dir)) {
                if status.state == name {
                    return status;
                }
                assert_ne!(status.state, "ended", "{status:?}");
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap()
}

impl Host {
    async fn start() -> Self {
        let dir = TempDir::new();
        let api = Arc::new(FakePane::default());
        let path = dir.0.clone();
        let pane = api.clone();
        let task =
            tokio::spawn(
                async move { serve(&path, state(call_id(&path), 0), pane, timing()).await },
            );
        let status = wait_status(&dir.0, "starting").await;
        assert!(!status.attached);
        assert_eq!(
            fs::read_to_string(dir.0.join("active.lock")).unwrap(),
            call_id(&dir.0)
        );
        for (path, mode) in [
            (dir.0.clone(), 0o700),
            (endpoint(&dir.0, false), 0o600),
            (endpoint(&dir.0, true), 0o600),
            (dir.0.join(format!("{}.json", call_id(&dir.0))), 0o600),
        ] {
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                mode
            );
        }
        Self {
            dir,
            api,
            task,
            port: status.port,
        }
    }

    async fn attach(&self) -> UnixStream {
        UnixStream::connect(endpoint(&self.dir.0, false))
            .await
            .unwrap()
    }

    async fn agy(&self) -> (TcpStream, TcpStream) {
        let addr = (Ipv4Addr::LOCALHOST, self.port);
        let mic = TcpStream::connect(addr).await.unwrap();
        let mut speaker = TcpStream::connect(addr).await.unwrap();
        speaker
            .write_all(b"JETSKI-AUDIO/1 speaker rate=24000\n")
            .await
            .unwrap();
        let mut reply = [0; 19];
        timeout(WAIT, speaker.read_exact(&mut reply))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(&reply, b"\nJETSKI-AUDIO/1 OK\n");
        (mic, speaker)
    }

    async fn ended(self, reason: &str, stop: bool) {
        assert_eq!(timeout(WAIT, self.task).await.unwrap().unwrap().unwrap(), 0);
        let status = read_status(&self.dir.0, call_id(&self.dir.0)).unwrap();
        assert_eq!(status.reason.as_deref(), Some(reason));
        assert_eq!(status.state, "ended");
        assert!(!status.attached);
        assert!(status.ended_unix_ms.unwrap() >= status.started_unix_ms);
        assert!(!endpoint(&self.dir.0, false).exists());
        assert!(!endpoint(&self.dir.0, true).exists());
        fs::File::open(self.dir.0.join("active.lock"))
            .unwrap()
            .try_lock()
            .unwrap();
        let mut expected = vec![VoiceAction::Start];
        if stop {
            expected.push(VoiceAction::Stop);
        }
        assert_eq!(*self.api.prompts.lock().unwrap(), expected);
    }
}

async fn phone_frame(phone: &mut UnixStream, expected: u8) -> Vec<u8> {
    timeout(WAIT, async {
        loop {
            let (kind, payload) = frames::read(phone, false).await.unwrap();
            if kind == expected {
                return payload;
            }
        }
    })
    .await
    .unwrap()
}

async fn phone_state(phone: &mut UnixStream, name: &str) -> Value {
    timeout(WAIT, async {
        loop {
            let status: Value = serde_json::from_slice(&phone_frame(phone, b'S').await).unwrap();
            if status["state"] == name {
                return status;
            }
        }
    })
    .await
    .unwrap()
}

async fn control(phone: &mut UnixStream, body: Value) {
    phone
        .write_all(&frames::json(b'C', &body).unwrap())
        .await
        .unwrap();
}

async fn chunk(mic: &mut TcpStream) -> [u8; 640] {
    let mut data = [0; 640];
    timeout(WAIT, mic.read_exact(&mut data))
        .await
        .unwrap()
        .unwrap();
    data
}

#[tokio::test]
async fn duplex_call_keeps_mic_alive_across_reconnect_then_expires() {
    let host = Host::start().await;
    let mut phone = host.attach().await;
    let starting = phone_state(&mut phone, "starting").await;
    assert_eq!(starting["mic_rate"], 16000);
    assert_eq!(starting["call_id"], call_id(&host.dir.0));
    assert_eq!(starting["agent"], "fleet");
    let (mut mic, mut speaker) = host.agy().await;
    let listening = phone_state(&mut phone, "listening").await;
    assert_eq!(listening["speaker_rate"], 24000);
    for _ in 0..3 {
        assert_eq!(chunk(&mut mic).await, [0; 640]);
    }
    phone
        .write_all(&frames::encode(b'M', &[7; 640]).unwrap())
        .await
        .unwrap();
    timeout(WAIT, async { while chunk(&mut mic).await != [7; 640] {} })
        .await
        .unwrap();
    assert_eq!(chunk(&mut mic).await, [0; 640]);

    let pcm = vec![5; 8640];
    speaker
        .write_all(&frames::encode(b'A', &pcm).unwrap())
        .await
        .unwrap();
    assert_eq!(phone_frame(&mut phone, b'A').await, pcm);
    phone_state(&mut phone, "speaking").await;
    drop(phone);
    let status = wait_status(&host.dir.0, "reconnecting").await;
    assert!(!status.attached);
    speaker
        .write_all(&frames::encode(b'A', &[9; 42]).unwrap())
        .await
        .unwrap();
    for _ in 0..3 {
        assert_eq!(chunk(&mut mic).await, [0; 640]);
    }
    let mut phone = host.attach().await;
    let (kind, _) = timeout(WAIT, frames::read(&mut phone, false))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(kind, b'S');
    speaker
        .write_all(&frames::encode(b'A', &[8; 42]).unwrap())
        .await
        .unwrap();
    assert_eq!(phone_frame(&mut phone, b'A').await, [8; 42]);
    sleep(GRACE + Duration::from_millis(80)).await;
    control(&mut phone, json!({"op":"ping", "t":12345})).await;
    assert_eq!(phone_frame(&mut phone, b'P').await, br#"{"t":12345}"#);
    drop(phone);
    wait_status(&host.dir.0, "reconnecting").await;
    host.ended("connection_lost", true).await;
}

#[tokio::test]
async fn newest_attach_mute_caption_and_phone_hangup() {
    let host = Host::start().await;
    let (mut mic, _speaker) = host.agy().await;
    let mut old = host.attach().await;
    phone_state(&mut old, "listening").await;
    old.write_all(b"M\x80\x02").await.unwrap();
    let mut phone = host.attach().await;
    control(&mut phone, json!({"op":"ping", "t":9})).await;
    phone_state(&mut phone, "listening").await;
    assert_eq!(phone_frame(&mut phone, b'P').await, br#"{"t":9}"#);
    timeout(WAIT, old.read_to_end(&mut Vec::new()))
        .await
        .unwrap()
        .unwrap();

    host.api.screen.lock().unwrap().muted = Some(false);
    for _ in 0..2 {
        control(&mut phone, json!({"op":"mute"})).await;
    }
    assert_eq!(phone_state(&mut phone, "muted").await["muted"], true);
    phone
        .write_all(&frames::encode(b'M', &[7; 640]).unwrap())
        .await
        .unwrap();
    for _ in 0..4 {
        assert_eq!(chunk(&mut mic).await, [0; 640]);
    }
    assert_eq!(host.api.toggles.load(Ordering::Relaxed), 1);
    control(&mut phone, json!({"op":"unmute"})).await;
    phone_state(&mut phone, "listening").await;
    timeout(WAIT, async {
        while host.api.toggles.load(Ordering::Relaxed) < 2 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    *host.api.screen.lock().unwrap() = Snapshot {
        working: true,
        live: true,
        user_caption: Some("hi".into()),
        agent_caption: Some("hello".into()),
        ..Snapshot::default()
    };
    let status = phone_state(&mut phone, "thinking").await;
    assert_eq!(status["user_caption"], "hi");
    assert_eq!(status["agent_caption"], "hello");
    assert_eq!(host.api.toggles.load(Ordering::Relaxed), 2);
    control(&mut phone, json!({"op":"hangup"})).await;
    assert_eq!(phone_state(&mut phone, "ended").await["reason"], "hangup");
    host.ended("hangup", true).await;
}

#[tokio::test]
async fn busy_lock_duplicate_leg_and_registry_stop() {
    let host = Host::start().await;
    let (_mic, _speaker) = host.agy().await;
    let mut phone = host.attach().await;
    phone_state(&mut phone, "listening").await;
    let duplicate = serve(&host.dir.0, state("second", 0), host.api.clone(), timing())
        .await
        .unwrap();
    assert_eq!(duplicate, 3);
    assert_eq!(
        fs::read_to_string(host.dir.0.join("active.lock")).unwrap(),
        call_id(&host.dir.0)
    );
    let calls = list_statuses(&host.dir.0).unwrap();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].reason.as_deref(), Some("busy"));
    let mut extra = TcpStream::connect((Ipv4Addr::LOCALHOST, host.port))
        .await
        .unwrap();
    extra
        .write_all(b"JETSKI-AUDIO/1 speaker rate=24000\n")
        .await
        .unwrap();
    let mut reply = Vec::new();
    timeout(WAIT, extra.read_to_end(&mut reply))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(reply, b"\nJETSKI-AUDIO/1 ERR busy\n");
    send_hangup(&host.dir.0, call_id(&host.dir.0)).unwrap();
    assert_eq!(phone_state(&mut phone, "ended").await["reason"], "hangup");
    host.ended("hangup", true).await;
}

#[tokio::test]
async fn agy_disconnect_or_stop_row_does_not_submit_stop() {
    for cause in ["mic", "speaker", "row"] {
        let host = Host::start().await;
        let mut phone = host.attach().await;
        let (mic, speaker) = host.agy().await;
        phone_state(&mut phone, "listening").await;
        match cause {
            "mic" => drop(mic),
            "speaker" => drop(speaker),
            _ => host.api.screen.lock().unwrap().stopped = true,
        }
        assert_eq!(
            phone_state(&mut phone, "ended").await["reason"],
            "agy_ended"
        );
        host.ended("agy_ended", false).await;
    }
}

#[tokio::test]
async fn bind_refusal_and_startup_failures_are_terminal() {
    let dir = TempDir::new();
    let busy = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
    let api = Arc::new(FakePane::default());
    let code = serve(
        &dir.0,
        state(call_id(&dir.0), busy.local_addr().unwrap().port()),
        api.clone(),
        timing(),
    )
    .await
    .unwrap();
    assert_eq!(code, 4);
    assert!(api.prompts.lock().unwrap().is_empty());
    assert_eq!(
        read_status(&dir.0, call_id(&dir.0))
            .unwrap()
            .reason
            .as_deref(),
        Some("port_in_use")
    );
    let draft = Arc::new(FakePane {
        refused: true,
        ..FakePane::default()
    });
    assert_eq!(
        serve(&dir.0, state("draft", 0), draft, timing())
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        read_status(&dir.0, "draft").unwrap().reason.as_deref(),
        Some("error:input_box_not_empty")
    );
    let short = Timing {
        connect: Duration::from_millis(80),
        ..timing()
    };
    serve(&dir.0, state("missing", 0), api, short)
        .await
        .unwrap();
    assert_eq!(
        read_status(&dir.0, "missing").unwrap().reason.as_deref(),
        Some("agy_did_not_connect")
    );
    assert!(read_status(&dir.0, "../other").is_err());
    assert!(send_hangup(&dir.0, "../other").is_err());
}

#[tokio::test]
async fn oversized_phone_frame_only_drops_the_attachment() {
    let host = Host::start().await;
    let mut phone = host.attach().await;
    let (mut mic, _speaker) = host.agy().await;
    phone_state(&mut phone, "listening").await;
    // 3202 bytes. Refuse on the header alone, before reading a payload.
    phone.write_all(b"M\x82\x0c\0\0").await.unwrap();
    let error = phone_state(&mut phone, "reconnecting").await;
    assert_eq!(
        error["reason"],
        "error:M frame requires an even length of 2 to 3200 bytes"
    );
    wait_status(&host.dir.0, "reconnecting").await;
    assert_eq!(chunk(&mut mic).await, [0; 640]);
    let mut replacement = host.attach().await;
    phone_state(&mut replacement, "listening").await;
    let heartbeat = phone_state(&mut replacement, "listening").await;
    assert!(heartbeat["elapsed_ms"].as_u64().unwrap() > 0);
    control(&mut replacement, json!({"op":"hangup"})).await;
    host.ended("hangup", true).await;
}

#[tokio::test]
async fn reconnect_cannot_displace_a_pending_control_hangup() {
    let host = Host::start().await;
    let (_mic, _speaker) = host.agy().await;
    wait_status(&host.dir.0, "reconnecting").await;
    let mut stop = UnixStream::connect(endpoint(&host.dir.0, true))
        .await
        .unwrap();
    stop.write_all(b"C\x0f").await.unwrap();
    let mut phone = host.attach().await;
    phone_state(&mut phone, "listening").await;
    stop.write_all(b"\0\0\0{\"op\":\"hangup\"}").await.unwrap();
    assert_eq!(phone_state(&mut phone, "ended").await["reason"], "hangup");
    host.ended("hangup", true).await;
}

#[tokio::test]
async fn agent_change_ends_without_prompting_the_new_occupant() {
    let host = Host::start().await;
    let mut phone = host.attach().await;
    let (_mic, _speaker) = host.agy().await;
    phone_state(&mut phone, "listening").await;
    host.api.changed.store(true, Ordering::Relaxed);
    assert_eq!(
        phone_state(&mut phone, "ended").await["reason"],
        "agent_changed"
    );
    host.ended("agent_changed", false).await;
}

#[tokio::test]
async fn unverified_and_timed_out_legs_never_exchange_audio() {
    for (delay, deny) in [(350, true), (1150, false)] {
        let pane = Arc::new(FakePane {
            deny_peer: AtomicBool::new(deny),
            lookup_delay: Duration::from_millis(delay),
            ..FakePane::default()
        });
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let addr = listener.local_addr().unwrap();
        let mut legs = Legs::new();
        let call = state("test", 0);
        legs.mic.push(&[42; 640]);
        let mut mic = TcpStream::connect(addr).await.unwrap();
        legs.accept(listener.accept().await.unwrap().0, pane.clone(), &call);
        let mut speaker = TcpStream::connect(addr).await.unwrap();
        legs.accept(listener.accept().await.unwrap().0, pane, &call);
        speaker
            .write_all(b"JETSKI-AUDIO/1 speaker rate=24000\nA\x02\0\0\0xx")
            .await
            .unwrap();
        assert_eq!(chunk(&mut mic).await, [0; 640]);
        for _ in 0..2 {
            let result = timeout(WAIT, legs.pending.join_next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(result, Err(err) if err.kind() == io::ErrorKind::PermissionDenied));
        }
        let mut bytes = Vec::new();
        mic.read_to_end(&mut bytes).await.unwrap();
        let prefix = bytes
            .strip_suffix(b"\nJETSKI-AUDIO/1 ERR unverified\n")
            .unwrap();
        assert!(prefix.iter().all(|b| *b == 0));
        assert_eq!(legs.mic.next(), [42; 640]);
        assert!(legs.running.is_empty());
        assert!(legs.audio.try_recv().is_err());
    }
}

#[test]
fn mute_waits_for_consistent_live_evidence_and_bounds_retries() {
    let mut gate = Mute {
        desired: true,
        ..Mute::default()
    };
    let now = Instant::now();
    for row in [
        "starting",
        "● Live 00:01 · listening",
        "● Live 00:01 · muted · f6 mute · esc hang up",
        "● Live 00:01 · listening · f6 unmute · f7 hang up",
    ] {
        assert_eq!(gate.observe(&Snapshot::parse(row), now), None);
    }
    let live = Snapshot::parse("● Live 00:06 · listening · You: hello · f6 mute · f7 hang up");
    let muted = Snapshot::parse("● Live 00:35 · muted · f6 unmute · esc hang up");
    assert_eq!(gate.observe(&live, now), Some(VoiceAction::Mute));
    assert_eq!(gate.observe(&live, now + Mute::RETRY), None, "frozen row");
    gate.rearm(true);
    assert_eq!(
        gate.observe(&live, now + Mute::RETRY),
        Some(VoiceAction::Mute)
    );
    assert_eq!(gate.observe(&muted, now + Mute::RETRY), None);

    let mut unmute = Mute::default();
    assert_eq!(unmute.observe(&live, now), None);
    for attempt in 0..8 {
        let mut stale = muted.clone();
        stale.live_clock = Some(format!("00:{attempt:02}"));
        let at = now + Mute::RETRY * attempt;
        assert_eq!(unmute.observe(&stale, at), Some(VoiceAction::Unmute));
        stale.live_clock = Some("changed".into());
        assert_eq!(
            unmute.observe(&stale, at + Duration::from_millis(1499)),
            None
        );
    }
    assert_eq!(unmute.observe(&live, now + Mute::RETRY * 8), None);
}

#[tokio::test]
async fn voice_unmute_mismatch_is_visible_and_recovers_after_ignored_retries() {
    let host = Host::start().await;
    let mut phone = host.attach().await;
    let (_mic, _speaker) = host.agy().await;
    let initial = phone_state(&mut phone, "listening").await;
    assert!(initial["agy_muted"].is_null());
    host.api.ignore_toggles.store(true, Ordering::Relaxed);
    *host.api.screen.lock().unwrap() =
        Snapshot::parse("● Live 00:35 · muted · f6 unmute · esc hang up");
    let mismatch = phone_state(&mut phone, "listening").await;
    assert_eq!(mismatch["muted"], false);
    assert_eq!(mismatch["agy_muted"], true);
    timeout(WAIT, async {
        while host.api.toggles.load(Ordering::Relaxed) == 0 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    // Same intent and frozen row. A new attachment can request a retry.
    host.api.ignore_toggles.store(false, Ordering::Relaxed);
    let mut phone = host.attach().await;
    assert_eq!(
        phone_state(&mut phone, "listening").await["agy_muted"],
        true
    );
    timeout(WAIT, async {
        while phone_state(&mut phone, "listening").await["agy_muted"] != false {}
    })
    .await
    .unwrap();
    assert_eq!(host.api.toggles.load(Ordering::Relaxed), 2);
    control(&mut phone, json!({"op":"hangup"})).await;
    host.ended("hangup", true).await;
}

#[tokio::test]
async fn ignored_mute_then_unmute_does_not_toggle_an_unmuted_agent() {
    let host = Host::start().await;
    let mut phone = host.attach().await;
    let (mut mic, _speaker) = host.agy().await;
    phone_state(&mut phone, "listening").await;
    host.api.ignore_toggles.store(true, Ordering::Relaxed);
    control(&mut phone, json!({"op":"mute"})).await;
    phone_state(&mut phone, "muted").await;
    phone
        .write_all(&frames::encode(b'M', &[7; 640]).unwrap())
        .await
        .unwrap();
    assert_eq!(chunk(&mut mic).await, [0; 640]);
    assert_eq!(host.api.toggles.load(Ordering::Relaxed), 0);
    host.api.screen.lock().unwrap().muted = Some(false);
    timeout(WAIT, async {
        while host.api.toggles.load(Ordering::Relaxed) < 1 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    control(&mut phone, json!({"op":"unmute"})).await;
    phone_state(&mut phone, "listening").await;
    sleep(Duration::from_millis(100)).await;
    assert_eq!(host.api.toggles.load(Ordering::Relaxed), 1);
    control(&mut phone, json!({"op":"hangup"})).await;
    host.ended("hangup", true).await;
}

#[tokio::test]
async fn voice_speaker_fin_drains_every_accepted_frame_before_ended() {
    let host = Host::start().await;
    let mut phone = host.attach().await;
    let (_mic, mut speaker) = host.agy().await;
    phone_state(&mut phone, "listening").await;
    let mut burst = Vec::new();
    for n in 1..=4 {
        burst.extend(frames::encode(b'A', &[n; 8640]).unwrap());
    }
    speaker.write_all(&burst).await.unwrap();
    speaker.shutdown().await.unwrap();
    timeout(WAIT, async {
        let mut next = 1;
        loop {
            let (kind, payload) = frames::read(&mut phone, false).await.unwrap();
            if kind == b'A' {
                assert_eq!(payload, vec![next; 8640]);
                next += 1;
            } else {
                assert_eq!(kind, b'S');
                let frame: Value = serde_json::from_slice(&payload).unwrap();
                if frame["state"] == "ended" {
                    assert_eq!(frame["reason"], "agy_ended");
                    assert_eq!(next, 5);
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    host.ended("agy_ended", false).await;
}

#[tokio::test]
async fn voice_natural_drain_respects_existing_phone_queue_and_hangup_skips_tail() {
    for natural in [true, false] {
        let (local, mut peer) = UnixStream::pair().unwrap();
        let phone = Phone::new(local);
        let (tx, mut rx) = tokio::sync::mpsc::channel(4);
        assert!(phone.send(frames::encode(b'A', b"first").unwrap()));
        tx.try_send(b"last".to_vec()).unwrap();
        let end = frames::json(b'S', &json!({"state":"ended"})).unwrap();
        phone.finish(end, natural.then_some(&mut rx)).await;
        assert_eq!(
            frames::read(&mut peer, false).await.unwrap(),
            (b'A', b"first".to_vec())
        );
        if natural {
            assert_eq!(
                frames::read(&mut peer, false).await.unwrap(),
                (b'A', b"last".to_vec())
            );
        }
        assert_eq!(frames::read(&mut peer, false).await.unwrap().0, b'S');
    }
}
