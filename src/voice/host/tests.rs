use super::*;
use crate::voice::{executable, list_statuses, read_status, send_hangup, CallStatus};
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
        poll: Duration::from_millis(30),
        stop: Duration::from_millis(750),
    }
}

#[derive(Default)]
struct FakePane {
    snapshots: AtomicUsize,
    changed: AtomicBool,
    unavailable: AtomicBool,
    deny_peer: AtomicBool,
    lookup_delay: Duration,
    screen: Mutex<Snapshot>,
}

impl Pane for FakePane {
    fn verify_peer(&self, peer: std::net::SocketAddr, local: std::net::SocketAddr) -> bool {
        std::thread::sleep(self.lookup_delay);
        !self.deny_peer.load(Ordering::Relaxed)
            && crate::platform::voice_peer_matches(peer, local, std::process::id())
    }

    fn checked_snapshot(&self) -> crate::voice::pane::PaneCheck {
        self.snapshots.fetch_add(1, Ordering::Relaxed);
        if self.changed.load(Ordering::Relaxed) {
            return Err(PaneError::AgentChanged);
        }
        Ok(
            (!self.unavailable.load(Ordering::Relaxed))
                .then(|| self.screen.lock().unwrap().clone()),
        )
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
        Self::start_with_timing(timing()).await
    }

    async fn start_with_timing(timing: Timing) -> Self {
        let dir = TempDir::new();
        let api = Arc::new(FakePane::default());
        api.screen.lock().unwrap().live = AgyLive::Inactive;
        let path = dir.0.clone();
        let pane = api.clone();
        let task =
            tokio::spawn(async move { serve(&path, state(call_id(&path), 0), pane, timing).await });
        let status = wait_status(&dir.0, "starting").await;
        assert!(!status.attached);
        assert!(executable::path(&dir.0, call_id(&dir.0)).is_file());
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

    async fn ended(self, reason: &str) -> CallStatus {
        assert_eq!(timeout(WAIT, self.task).await.unwrap().unwrap().unwrap(), 0);
        let status = read_status(&self.dir.0, call_id(&self.dir.0)).unwrap();
        assert_eq!(status.reason.as_deref(), Some(reason));
        assert_eq!(status.state, "ended");
        assert!(!status.attached);
        assert!(status.ended_unix_ms.unwrap() >= status.started_unix_ms);
        assert!(!endpoint(&self.dir.0, false).exists());
        assert!(!endpoint(&self.dir.0, true).exists());
        assert!(!executable::path(&self.dir.0, &status.call_id).exists());
        fs::File::open(self.dir.0.join("active.lock"))
            .unwrap()
            .try_lock()
            .unwrap();
        status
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
    assert_eq!(
        host.ended("connection_lost").await.agy_stop_confirmed,
        Some(true)
    );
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
    control(&mut phone, json!({"op":"unmute"})).await;
    assert_eq!(phone_state(&mut phone, "listening").await["muted"], false);
    phone
        .write_all(&frames::encode(b'M', &[5; 640]).unwrap())
        .await
        .unwrap();
    timeout(WAIT, async { while chunk(&mut mic).await != [5; 640] {} })
        .await
        .unwrap();
    *host.api.screen.lock().unwrap() = Snapshot {
        working: true,
        live: AgyLive::Live("Live 00:02 · listening".into()),
        user_caption: Some("hi".into()),
        agent_caption: Some("hello".into()),
        ..Snapshot::default()
    };
    let status = phone_state(&mut phone, "thinking").await;
    assert_eq!(status["user_caption"], "hi");
    assert_eq!(status["agent_caption"], "hello");
    // This pane never drops its live row. The host must still release the
    // lock and mark both the terminal record and the phone frame unconfirmed.
    let at = Instant::now();
    control(&mut phone, json!({"op":"hangup"})).await;
    let end = phone_state(&mut phone, "ended").await;
    assert!(at.elapsed() >= timing().stop);
    assert_eq!(end["reason"], "hangup");
    assert_eq!(end["agy_stop_confirmed"], false);
    assert_eq!(host.ended("hangup").await.agy_stop_confirmed, Some(false));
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
    let end = phone_state(&mut phone, "ended").await;
    assert_eq!(end["reason"], "hangup");
    assert_eq!(end["agy_stop_confirmed"], true);
    host.ended("hangup").await;
}

#[tokio::test]
async fn voice_control_stop_closes_legs_but_holds_lock_until_agy_settles() {
    let host = Host::start().await;
    let mut phone = host.attach().await;
    let (mut mic, mut speaker) = host.agy().await;
    phone_state(&mut phone, "listening").await;
    *host.api.screen.lock().unwrap() = Snapshot::parse(
        "Started voice chat · 7:33PM",
        AgyLive::Live("Live 00:03 · speaking · esc hang up".into()),
    );
    phone_state(&mut phone, "speaking").await;
    let dir = &host.dir.0;
    let id = call_id(dir);
    send_hangup(dir, id).unwrap();
    timeout(WAIT, async {
        mic.read_to_end(&mut Vec::new()).await.unwrap();
        speaker.read_to_end(&mut Vec::new()).await.unwrap();
        let calls = host.api.snapshots.load(Ordering::Relaxed);
        while host.api.snapshots.load(Ordering::Relaxed) < calls + 2 {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    let status = read_status(dir, id).unwrap();
    assert_ne!(status.state, "ended");
    assert!(status.stopping);
    assert_eq!(crate::voice::locked_call(dir).unwrap().as_deref(), Some(id));
    assert!(!crate::voice::BoundCall {
        dir: dir.clone(),
        call_id: id.to_owned(),
        pid: status.pid
    }
    .live());

    let mut reconnected = host.attach().await;
    timeout(WAIT, phone.read_to_end(&mut Vec::new()))
        .await
        .unwrap()
        .unwrap();
    *host.api.screen.lock().unwrap() = Snapshot::parse(
        "Stopped voice chat · 00:03: the microphone stopped",
        AgyLive::Inactive,
    );
    let end = phone_state(&mut reconnected, "ended").await;
    assert_eq!(end["agy_stop_confirmed"], true);
    assert_eq!(end["reason"], "hangup");
    assert_eq!(host.ended("hangup").await.agy_stop_confirmed, Some(true));
}

async fn reconnect_during_teardown(host: &Host, old: &mut UnixStream) -> UnixStream {
    let dir = &host.dir.0;
    let id = call_id(dir);
    timeout(WAIT, async {
        while !read_status(dir, id).unwrap().stopping {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();

    executable::cleanup(dir).unwrap();
    assert!(executable::path(dir, id).is_file());
    let mut phone = host.attach().await;
    let initial = timeout(
        Duration::from_millis(400),
        phone_state(&mut phone, "listening"),
    )
    .await
    .unwrap();
    assert_eq!(initial["call_id"], id);
    timeout(WAIT, old.read_to_end(&mut Vec::new()))
        .await
        .unwrap()
        .unwrap();
    control(&mut phone, json!({"op":"ping", "t":1234})).await;
    assert_eq!(phone_frame(&mut phone, b'P').await, br#"{"t":1234}"#);
    control(&mut phone, json!({"op":"hello", "client":"herdrup/test"})).await;
    let hello = timeout(
        Duration::from_millis(400),
        phone_state(&mut phone, "listening"),
    )
    .await
    .unwrap();
    assert_eq!(hello["call_id"], id);
    let heartbeat = timeout(
        Duration::from_millis(1300),
        phone_state(&mut phone, "listening"),
    )
    .await
    .unwrap();
    assert!(heartbeat["elapsed_ms"].as_u64() >= hello["elapsed_ms"].as_u64());
    assert!(read_status(dir, id).unwrap().stopping);
    phone
}

#[tokio::test]
async fn voice_reconnect_during_stop_serves_controls_and_waits_for_confirmation() {
    let host = Host::start_with_timing(Timing {
        stop: Duration::from_secs(3),
        ..timing()
    })
    .await;
    let mut old = host.attach().await;
    let (_mic, _speaker) = host.agy().await;
    phone_state(&mut old, "listening").await;
    host.api.screen.lock().unwrap().live = AgyLive::Unknown;
    control(&mut old, json!({"op":"hangup"})).await;
    let mut phone = reconnect_during_teardown(&host, &mut old).await;
    // An idempotent hangup cannot bypass or restart confirmation.
    control(&mut phone, json!({"op":"hangup"})).await;
    control(&mut phone, json!({"op":"ping", "t":7})).await;
    assert_eq!(phone_frame(&mut phone, b'P').await, br#"{"t":7}"#);
    host.api.screen.lock().unwrap().live = AgyLive::Inactive;
    let end = phone_state(&mut phone, "ended").await;
    assert_eq!(end["reason"], "hangup");
    assert_eq!(end["agy_stop_confirmed"], true);
    host.ended("hangup").await;
}

#[tokio::test]
async fn voice_reconnect_during_natural_drain_receives_tail_and_final_state() {
    let host = Host::start().await;
    let mut old = host.attach().await;
    let (mic, mut speaker) = host.agy().await;
    phone_state(&mut old, "listening").await;
    drop(mic);
    let mut phone = reconnect_during_teardown(&host, &mut old).await;
    speaker
        .write_all(&frames::encode(b'A', &[42; 640]).unwrap())
        .await
        .unwrap();
    speaker.shutdown().await.unwrap();
    assert_eq!(phone_frame(&mut phone, b'A').await, [42; 640]);
    let end = phone_state(&mut phone, "ended").await;
    assert_eq!(end["reason"], "agy_ended");
    assert!(end.get("agy_stop_confirmed").is_none());
    host.ended("agy_ended").await;
}

#[tokio::test]
async fn voice_drain_without_a_phone_accepts_a_reconnect_and_hangup() {
    let host = Host::start().await;
    let mut old = host.attach().await;
    let (mic, _speaker) = host.agy().await;
    phone_state(&mut old, "listening").await;
    drop(old);
    wait_status(&host.dir.0, "reconnecting").await;
    drop(mic);
    timeout(WAIT, async {
        while !read_status(&host.dir.0, call_id(&host.dir.0))
            .unwrap()
            .stopping
        {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let mut phone = host.attach().await;
    phone_state(&mut phone, "listening").await;
    control(&mut phone, json!({"op":"hangup"})).await;
    phone.shutdown().await.unwrap();
    let end = phone_state(&mut phone, "ended").await;
    assert_eq!(end["reason"], "hangup");
    host.ended("hangup").await;
}

#[tokio::test]
async fn voice_leg_protocol_failure_is_a_host_stop_not_a_natural_end() {
    let host = Host::start().await;
    let mut phone = host.attach().await;
    let (mut mic, _speaker) = host.agy().await;
    phone_state(&mut phone, "listening").await;
    // A mic is receive-only on the agy side. A protocol error makes the
    // host close it without any evidence that agy has left live mode.
    host.api.screen.lock().unwrap().live = AgyLive::Live("Live 00:02 · listening".into());
    mic.write_all(b"X").await.unwrap();
    let end = phone_state(&mut phone, "ended").await;
    assert_eq!(end["reason"], "error:unexpected mic input");
    assert_eq!(end["agy_stop_confirmed"], false);
    assert_eq!(host.task.await.unwrap().unwrap(), 1);
    assert!(!executable::path(&host.dir.0, call_id(&host.dir.0)).exists());
}

#[tokio::test]
async fn voice_stop_retries_blank_resize_frames_until_inactive_or_timeout() {
    for redraw in [true, false] {
        let host = Host::start().await;
        let mut phone = host.attach().await;
        phone_state(&mut phone, "starting").await;
        *host.api.screen.lock().unwrap() = Snapshot::default();
        control(&mut phone, json!({"op":"hangup"})).await;
        let dir = &host.dir.0;
        let id = call_id(dir);
        timeout(WAIT, async {
            while !read_status(dir, id).unwrap().stopping {
                sleep(Duration::from_millis(5)).await;
            }
            let count = host.api.snapshots.load(Ordering::Relaxed);
            while host.api.snapshots.load(Ordering::Relaxed) < count + 2 {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        assert!(read_status(dir, id).unwrap().stopping);
        if redraw {
            host.api.screen.lock().unwrap().live = AgyLive::Inactive;
        }
        assert_eq!(
            phone_state(&mut phone, "ended").await["agy_stop_confirmed"],
            redraw
        );
        assert_eq!(host.ended("hangup").await.agy_stop_confirmed, Some(redraw));
    }
}

#[tokio::test]
async fn voice_stop_needs_a_positive_snapshot_or_lost_pin() {
    for changed in [true, false] {
        let host = Host::start().await;
        host.api.unavailable.store(true, Ordering::Relaxed);
        let dir = &host.dir.0;
        let id = call_id(dir);
        send_hangup(dir, id).unwrap();
        timeout(WAIT, async {
            while !read_status(dir, id).unwrap().stopping {
                sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .unwrap();
        host.api.changed.store(changed, Ordering::Relaxed);
        assert_eq!(host.ended("hangup").await.agy_stop_confirmed, Some(changed));
    }
}

#[tokio::test]
async fn voice_control_stop_releases_port_and_lock_before_slow_phone_flush() {
    let host = Host::start().await;
    let (_mic, _speaker) = host.agy().await;
    let mut phone = host.attach().await;
    phone_state(&mut phone, "listening").await;
    // Fill the writer with a frame larger than the socket send buffer.
    // Reading just its header proves the writer started and leaves it blocked.
    host.api.screen.lock().unwrap().agent_caption = Some("x".repeat(950_000));
    timeout(WAIT, async {
        loop {
            let _kind = phone.read_u8().await.unwrap();
            let size = phone.read_u32_le().await.unwrap() as usize;
            if size >= 950_000 {
                break;
            }
            phone.read_exact(&mut vec![0; size]).await.unwrap();
        }
    })
    .await
    .unwrap();
    let dir = host.dir.0.clone();
    send_hangup(&dir, call_id(&dir)).unwrap();
    let status = wait_status(&dir, "ended").await;
    assert_eq!(status.reason.as_deref(), Some("hangup"));
    assert!(!host.task.is_finished());
    assert!(!executable::path(&dir, call_id(&dir)).exists());
    let next = format!("{}-redial", call_id(&dir));
    let redial = next.clone();
    let port = host.port;
    let second = tokio::spawn(async move {
        serve(
            &dir,
            state(&redial, port),
            Arc::new(FakePane::default()),
            timing(),
        )
        .await
    });
    let status = timeout(WAIT, async {
        loop {
            if let Ok(status) = read_status(&host.dir.0, &next) {
                break status;
            }
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    assert_eq!(status.state, "starting", "{status:?}");
    send_hangup(&host.dir.0, &next).unwrap();
    assert_eq!(timeout(WAIT, second).await.unwrap().unwrap().unwrap(), 0);
    drop(phone);
    host.ended("hangup").await;
}

#[tokio::test]
async fn agy_disconnect_or_stop_row_ends_the_call() {
    for cause in ["mic", "speaker", "row"] {
        let host = Host::start().await;
        let mut phone = host.attach().await;
        let (mic, speaker) = host.agy().await;
        phone_state(&mut phone, "listening").await;
        match cause {
            "mic" => drop(mic),
            "speaker" => drop(speaker),
            _ => {
                *host.api.screen.lock().unwrap() = Snapshot {
                    working: true,
                    ..Snapshot::parse(
                        "Started voice chat · 7:33PM",
                        AgyLive::Live("Live 00:02 · listening".into()),
                    )
                };
                phone_state(&mut phone, "thinking").await;
                *host.api.screen.lock().unwrap() =
                    Snapshot::parse("Stopped voice chat · 00:04", AgyLive::Inactive);
            }
        }
        assert_eq!(
            phone_state(&mut phone, "ended").await["reason"],
            "agy_ended"
        );
        assert_eq!(host.ended("agy_ended").await.agy_stop_confirmed, None);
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
    assert_eq!(
        read_status(&dir.0, call_id(&dir.0))
            .unwrap()
            .reason
            .as_deref(),
        Some("port_in_use")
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
        Some("agy_start_timeout")
    );
    assert!(!executable::path(&dir.0, "missing").exists());
    assert!(read_status(&dir.0, "../other").is_err());
    assert!(send_hangup(&dir.0, "../other").is_err());
}

#[tokio::test]
async fn voice_start_needs_both_a_new_notice_and_audio_connections() {
    for connected in [false, true] {
        let host = Host::start().await;
        let mut phone = host.attach().await;
        phone_state(&mut phone, "starting").await;
        let _legs = if connected {
            let legs = host.agy().await;
            phone_state(&mut phone, "listening").await;
            Some(legs)
        } else {
            *host.api.screen.lock().unwrap() =
                Snapshot::parse("Started voice chat · 7:33PM", AgyLive::Inactive);
            None
        };
        host.ended(if connected {
            "agy_start_timeout"
        } else {
            "agy_did_not_connect"
        })
        .await;
    }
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
    host.ended("hangup").await;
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
    host.ended("hangup").await;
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
    host.ended("agent_changed").await;
}

#[tokio::test]
async fn voice_heartbeat_checks_terminal_when_caption_poll_is_idle() {
    let dir = TempDir::new();
    let path = dir.0.clone();
    let pane = Arc::new(FakePane::default());
    let api = pane.clone();
    let task = tokio::spawn(async move {
        serve(
            &path,
            state(call_id(&path), 0),
            api,
            Timing {
                poll: Duration::from_secs(60),
                ..timing()
            },
        )
        .await
    });
    wait_status(&dir.0, "starting").await;
    pane.changed.store(true, Ordering::Relaxed);
    let status = wait_status(&dir.0, "ended").await;
    assert_eq!(status.reason.as_deref(), Some("agent_changed"));
    task.await.unwrap().unwrap();
}

#[tokio::test]
async fn voice_audio_admission_needs_a_positive_terminal_check_in_both_directions() {
    for changed in [false, true] {
        let pane = Arc::new(FakePane::default());
        pane.changed.store(changed, Ordering::Relaxed);
        pane.unavailable.store(!changed, Ordering::Relaxed);
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mut legs = Legs::new();
        for speaker in [false, true] {
            let mut stream = TcpStream::connect(listener.local_addr().unwrap())
                .await
                .unwrap();
            legs.accept(listener.accept().await.unwrap().0, pane.clone());
            if speaker {
                stream
                    .write_all(b"JETSKI-AUDIO/1 speaker rate=24000\n")
                    .await
                    .unwrap();
            }
            let admission = legs.pending.join_next().await.unwrap().unwrap().unwrap();
            if changed {
                assert!(matches!(admission, Admission::End(PaneError::AgentChanged)));
            } else {
                assert!(matches!(admission, Admission::Unavailable));
            }
            assert_eq!(stream.read(&mut [0; 1]).await.unwrap(), 0);
        }
    }
}

#[tokio::test]
async fn voice_transient_snapshot_outage_keeps_existing_legs_until_identity_loss() {
    let host = Host::start().await;
    let mut phone = host.attach().await;
    let (mut mic, _speaker) = host.agy().await;
    phone_state(&mut phone, "listening").await;
    host.api.unavailable.store(true, Ordering::Relaxed);
    sleep(Duration::from_millis(100)).await;
    assert_eq!(chunk(&mut mic).await, [0; 640]);
    host.api.changed.store(true, Ordering::Relaxed);
    host.ended("agent_changed").await;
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
        legs.mic.push(&[42; 640]);
        let mut mic = TcpStream::connect(addr).await.unwrap();
        legs.accept(listener.accept().await.unwrap().0, pane.clone());
        let mut speaker = TcpStream::connect(addr).await.unwrap();
        legs.accept(listener.accept().await.unwrap().0, pane.clone());
        let mut malformed = TcpStream::connect(addr).await.unwrap();
        legs.accept(listener.accept().await.unwrap().0, pane);
        malformed.write_all(b"other\n").await.unwrap();
        speaker
            .write_all(b"JETSKI-AUDIO/1 speaker rate=24000\nA\x02\0\0\0xx")
            .await
            .unwrap();
        for _ in 0..3 {
            let result = timeout(WAIT, legs.pending.join_next())
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert!(matches!(result, Err(err) if err.kind() == io::ErrorKind::PermissionDenied));
        }
        let mut bytes = Vec::new();
        mic.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
        // The unverified speaker has queued data, so close can also reset it.
        let _ = speaker.read_to_end(&mut bytes).await;
        assert!(bytes.is_empty());
        malformed.read_to_end(&mut bytes).await.unwrap();
        assert!(bytes.is_empty());
        assert_eq!(legs.mic.next(), [42; 640]);
        assert!(legs.running.is_empty());
        assert!(legs.audio.try_recv().is_err());
    }
}

#[tokio::test]
async fn voice_speaker_fin_drains_every_accepted_frame_before_ended() {
    drain_speaker(false).await;
    drain_speaker(true).await;
}

async fn drain_speaker(mic_first: bool) {
    let host = Host::start().await;
    let mut phone = host.attach().await;
    let (mic, mut speaker) = host.agy().await;
    phone_state(&mut phone, "listening").await;
    let mut burst = Vec::new();
    for n in 1..=6 {
        burst.extend(frames::encode(b'A', &[n; 8640]).unwrap());
    }
    // More than the four-slot queue. Mic EOF must leave the speaker reader
    // alive until it drains the socket, including the final frame.
    if mic_first {
        drop(mic);
        sleep(Duration::from_millis(50)).await;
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
                    assert_eq!(next, 7);
                    break;
                }
            }
        }
    })
    .await
    .unwrap();
    host.ended("agy_ended").await;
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
        drop(tx);
        if natural {
            assert!(Phone::forward_tail(Some(&phone), &mut rx).await.unwrap());
            assert!(!Phone::forward_tail(Some(&phone), &mut rx).await.unwrap());
        }
        phone.finish(end).await;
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

#[tokio::test]
async fn voice_hangup_interrupts_a_natural_drain() {
    for api in [false, true] {
        let host = Host::start().await;
        let mut phone = host.attach().await;
        let (mic, _speaker) = host.agy().await;
        phone_state(&mut phone, "listening").await;
        drop(mic);
        sleep(Duration::from_millis(50)).await;
        if api {
            send_hangup(&host.dir.0, call_id(&host.dir.0)).unwrap();
        } else {
            control(&mut phone, json!({"op":"hangup"})).await;
        }
        let end = timeout(Duration::from_secs(1), phone_state(&mut phone, "ended"))
            .await
            .unwrap();
        assert_eq!(end["reason"], "hangup");
        host.ended("hangup").await;
    }
}

fn inactive(text: &str) -> Snapshot {
    Snapshot::parse(text, AgyLive::Inactive)
}

#[test]
fn voice_notices_only_end_the_call_after_its_own_start() {
    let start = "> /voice\n  ⎿  🎤 Started voice chat · 10:23PM";
    let stop = "> /voice\n  ⎿  🎤 Stopped voice chat · 00:03: the microphone stopped";
    let live = "  ● Live 00:14 · listening · esc hang up";
    let old = format!("{start}\n{stop}");
    let mut progress = CallProgress::new(inactive(&old));
    for screen in [
        format!("{old}\n{live}"),
        start.to_owned(),
        old.clone(),
        stop.to_owned(),
    ] {
        assert_eq!(progress.observe(&inactive(&screen)), None);
        assert!(!progress.started);
    }
    // The old start scrolled away, and the new one has the same clock time.
    let current = format!("{stop}\n{start}\n{live}");
    assert_eq!(progress.observe(&inactive(&current)), None);
    assert!(progress.started);
    assert_eq!(progress.observe(&inactive(&old)), None);
    assert_eq!(progress.observe(&inactive(stop)), None);
    // Both starts have scrolled off by the time the new stop arrives.
    assert_eq!(
        progress.observe(&inactive("Stopped voice chat · 00:27")),
        Some("agy_ended")
    );

    // A short call can start and stop between two snapshots.
    let mut quick = CallProgress::new(inactive(&old));
    assert_eq!(
        quick.observe(&inactive(&format!("{old}\n{start}\n{stop}"))),
        Some("agy_ended")
    );
}

#[test]
fn voice_already_live_beats_the_previous_calls_stop_in_the_same_snapshot() {
    let start = "> /voice\nStarted voice chat · 10:23PM";
    let refused = "> /voice\nLive mode is already on. /voice stop ends it.";
    let stop = "> /voice\nStopped voice chat · 00:03: the microphone stopped";
    let mut progress = CallProgress::new(inactive(start));
    let ended = inactive(&format!("{start}\n{refused}\n{stop}"));
    assert_eq!(progress.observe(&ended), Some("agy_already_live"));
    let mut blank = CallProgress::new(Snapshot::default());
    assert_eq!(blank.observe(&ended), Some("agy_already_live"));

    // An old refusal must not poison the next redial.
    let mut redial = CallProgress::new(ended);
    let new = inactive(&format!("{start}\n{refused}\n{stop}\n{start}"));
    assert_eq!(redial.observe(&new), None);
    assert!(redial.started);
}
