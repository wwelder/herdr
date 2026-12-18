//! Detached call process. Socket readers, the microphone clock and blocking
//! JSON API calls all run independently of the call's state transitions.
use std::fs::{self, TryLockError};
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, UnixListener};
use tokio::task::{spawn_blocking, JoinSet};
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};

use super::attach::Phone;
use super::frames::{self, Control, Input};
use super::legs::Legs;
use super::pane::{LocalPane, Pane};
use super::state::State;
use super::{ensure_dir, validate_id, voice_port};
use crate::api::schema::{VoiceAction, VoiceTarget};

struct Timing {
    connect: Duration,
    grace: Duration,
    stop: Duration,
    poll: Duration,
}

const TIMING: Timing = Timing {
    connect: Duration::from_secs(10),
    grace: Duration::from_secs(20),
    stop: Duration::from_secs(3),
    poll: Duration::from_millis(500),
};

pub(crate) fn run(args: &[String]) -> io::Result<i32> {
    let mut args = clap::Command::new("voice-call-host")
        .no_binary_name(true)
        .args(
            [
                "call-id",
                "pane",
                "agent-label",
                "dir",
                "terminal-id",
                "agent-pid",
                "agent-start",
                "agent-executable",
            ]
            .map(|key| clap::Arg::new(key).long(key).required(true)),
        )
        .arg(clap::Arg::new("api-socket").long("api-socket"))
        .arg(
            clap::Arg::new("port")
                .long("port")
                .value_parser(clap::value_parser!(u16)),
        )
        .try_get_matches_from(args)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))?;
    let mut required = |key: &str| {
        args.remove_one::<String>(key)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, format!("missing --{key}")))
    };
    let id = required("call-id")?;
    validate_id(&id)?;
    let pane = required("pane")?;
    let agent = required("agent-label")?;
    let dir = PathBuf::from(required("dir")?);
    let bad_number = |err| io::Error::new(io::ErrorKind::InvalidInput, err);
    let target = VoiceTarget {
        terminal_id: required("terminal-id")?,
        pin: crate::api::schema::AgyPin {
            pid: required("agent-pid")?.parse().map_err(bad_number)?,
            start: required("agent-start")?.parse().map_err(bad_number)?,
            executable: required("agent-executable")?,
        },
    };
    let port = args.remove_one::<u16>("port").unwrap_or_else(voice_port);
    let socket = args.remove_one::<String>("api-socket").map(PathBuf::from);
    ensure_dir(&dir)?;
    let log = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(format!("{id}.log")))?;
    tracing_subscriber::fmt()
        .with_ansi(false)
        .with_writer(log)
        .try_init()
        .map_err(|e| io::Error::other(e.to_string()))?;
    let api = Arc::new(LocalPane::new(id.clone(), target, socket));
    let state = State::new(id, pane, agent, port);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()?;
    let result = runtime.block_on(serve(&dir, state, api, TIMING));
    // A slow best-effort OS lookup should not hold the process open.
    runtime.shutdown_timeout(Duration::from_millis(100));
    result
}

struct Endpoint {
    listener: UnixListener,
    path: PathBuf,
}

impl Endpoint {
    fn bind(id: &str, control: bool) -> io::Result<Self> {
        validate_id(id)?;
        let path = crate::platform::voice_socket_path(id, control)?;
        let endpoint = Self {
            listener: UnixListener::bind(&path)?,
            path,
        };
        crate::platform::protect_voice_socket(&endpoint.path)?;
        Ok(endpoint)
    }

    async fn accept_owner(&self) -> io::Result<tokio::net::UnixStream> {
        loop {
            let (stream, _) = self.listener.accept().await?;
            if crate::platform::voice_owner(&stream) {
                return Ok(stream);
            }
            tracing::warn!("refusing voice connection from a fenced or unidentified peer");
        }
    }
}

impl Drop for Endpoint {
    fn drop(&mut self) {
        let _ = fs::remove_file(&self.path);
    }
}

async fn serve(
    dir: &Path,
    mut state: State,
    api: Arc<dyn Pane>,
    timing: Timing,
) -> io::Result<i32> {
    let mut lock = fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(dir.join("active.lock"))?;
    // std::fs::File uses flock on Unix. Keep this descriptor until after
    // the final status and socket unlink, and never unlink the lock itself.
    match lock.try_lock() {
        Ok(()) => {}
        Err(TryLockError::WouldBlock) => {
            state.end(dir, "busy")?;
            return Ok(3);
        }
        Err(TryLockError::Error(err)) => return Err(err),
    }
    lock.set_len(0)?;
    lock.write_all(state.status.call_id.as_bytes())?;
    let tcp = match TcpListener::bind((Ipv4Addr::LOCALHOST, state.status.port)).await {
        Ok(listener) => listener,
        Err(err) => {
            tracing::warn!(%err, "voice bind failed");
            state.end(dir, "port_in_use")?;
            return Ok(4);
        }
    };
    state.status.port = tcp.local_addr()?.port();
    let mut call = Call {
        dir,
        state,
        api,
        timing,
        phone: None,
        legs: Legs::new(),
    };
    let result = async {
        let phones = Endpoint::bind(&call.state.status.call_id, false)?;
        let control = Endpoint::bind(&call.state.status.call_id, true)?;
        call.state.status.save(dir)?;
        tracing::info!(port = call.state.status.port, "starting voice call");
        call.drive(tcp, phones, control).await
    }
    .await;
    let (reason, exit) = match result {
        Ok(reason) => (reason.to_owned(), 0),
        Err(err) if agent_changed(&err) => ("agent_changed".into(), 0),
        Err(err) => (format!("error:{err}"), 1),
    };
    tracing::info!(%reason, "voice call ended");
    call.legs.pending.shutdown().await;
    call.legs.running.shutdown().await;
    let saved = call.state.end(dir, &reason);
    if let Some(phone) = call.phone.take() {
        if let Ok(frame) = call.state.frame() {
            // Joining a leg can win select! while its last audio is queued.
            // Both producers are stopped and the call is retired before the
            // bounded drain, so stale commands cannot run during playback.
            let tail = (reason == "agy_ended").then_some(&mut call.legs.audio);
            phone.finish(frame, tail).await;
        }
    }
    saved?;
    Ok(exit)
}

struct Call<'a> {
    dir: &'a Path,
    state: State,
    api: Arc<dyn Pane>,
    timing: Timing,
    phone: Option<Phone>,
    legs: Legs,
}

impl Call<'_> {
    fn send(&mut self, frame: Vec<u8>) {
        if self.phone.as_ref().is_some_and(|phone| !phone.send(frame)) {
            self.detach();
        }
    }

    fn detach(&mut self) {
        if self.phone.take().is_some() {
            tracing::info!("phone detached, holding the call");
        }
        self.legs.mic.clear();
    }

    async fn drive(
        &mut self,
        tcp: TcpListener,
        phones: Endpoint,
        control: Endpoint,
    ) -> io::Result<&'static str> {
        let mut terminate = crate::platform::voice_termination_signal()?;
        let api = self.api.clone();
        let mut start = spawn_blocking(move || api.command(VoiceAction::Start));
        let mut started = false;
        let mut connect_by = Instant::now() + self.timing.connect;
        let mut mute = Mute::default();
        let mut missed_polls = 0;
        let mut hangups = JoinSet::new();
        let mut mute_keys = JoinSet::new();
        let mut polls = JoinSet::new();
        let mut poll = interval(self.timing.poll);
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut clock = interval(Duration::from_millis(20));
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut heartbeat = interval(Duration::from_secs(1));
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut saw_live = false;
        let reason = loop {
            let mut announce = false;
            tokio::select! {
                result = &mut start, if !started => {
                    result??;
                    started = true;
                    connect_by = Instant::now() + self.timing.connect;
                }
                _ = terminate.recv() => break "hangup",
                result = tcp.accept(), if self.legs.pending.len() < 8 => {
                    self.legs.accept(result?.0, self.api.clone(), &self.state);
                }
                Some(result) = self.legs.pending.join_next() => {
                    match result? {
                        Ok(leg) => {
                            if let Err(err) = self.legs.start(&mut self.state, leg).await {
                                tracing::warn!(%err, "voice handshake failed");
                            }
                            announce = true;
                        }
                        Err(err) => tracing::warn!(%err, "voice peer refused"),
                    }
                }
                Some(_) = self.legs.running.join_next() => return Ok("agy_ended"),
                Some(bytes) = self.legs.audio.recv() => {
                    self.state.last_audio = Some(Instant::now());
                    if self.phone.is_some() {
                        self.send(frames::encode(b'A', &bytes)?);
                    }
                }
                result = control.accept_owner(), if hangups.len() < 4 => {
                    let mut stream = result?;
                    hangups.spawn(async move {
                        matches!(timeout(Duration::from_millis(250), frames::input(&mut stream)).await,
                            Ok(Ok(Input::Control(Control::Hangup))))
                    });
                }
                Some(result) = hangups.join_next() => {
                    if result? {
                        break "hangup";
                    }
                }
                result = phones.accept_owner() => {
                    let phone = Phone::new(result?);
                    self.detach();
                    tracing::info!("phone attached");
                    self.phone = Some(phone);
                    mute.rearm(mute.desired);
                    poll.reset_immediately();
                    announce = true;
                }
                input = Phone::receive(&mut self.phone) => {
                    match input {
                        None => self.detach(),
                        Some(Input::Rejected(message)) => {
                            tracing::warn!(%message, "invalid phone frame");
                            self.legs.mic.clear();
                            if let Some(phone) = self.phone.take() {
                                self.state.update(self.dir, false, mute.desired)?;
                                let frame = self.state.frame_with_reason(Some(&format!("error:{message}")))?;
                                tokio::spawn(phone.finish(frame, None));
                            }
                        }
                        Some(Input::Mic(bytes)) => {
                            if !mute.desired {
                                self.legs.mic.push(&bytes);
                            }
                        }
                        Some(Input::Control(Control::Hello { .. })) => announce = true,
                        Some(Input::Control(Control::Ping { t })) => {
                            self.send(frames::json(b'P', &serde_json::json!({ "t": t }))?);
                        }
                        Some(Input::Control(Control::Hangup)) => break "hangup",
                        Some(Input::Control(op @ (Control::Mute | Control::Unmute))) => {
                            let value = op == Control::Mute;
                            if value != mute.desired {
                                self.legs.mic.clear();
                            }
                            mute.rearm(value);
                            poll.reset_immediately();
                            announce = true;
                        }
                    }
                }
                Some(result) = mute_keys.join_next() => {
                    if let Err(err) = result? {
                        if agent_changed(&err) { return Ok("agent_changed"); }
                        tracing::warn!(%err, "could not toggle agy mute");
                    }
                }
                _ = poll.tick(), if started && polls.is_empty() && mute_keys.is_empty() => {
                    let api = self.api.clone();
                    polls.spawn_blocking(move || api.snapshot());
                }
                Some(result) = polls.join_next() => {
                    match result? {
                        Ok(screen) => {
                            // Ignore a previous call's stop notice at startup.
                            if screen.stopped && (saw_live || self.state.connected()) {
                                return Ok("agy_ended");
                            }
                            missed_polls = 0;
                            saw_live |= screen.live;
                            if let Some(action) = mute.observe(&screen, Instant::now()) {
                                let api = self.api.clone();
                                mute_keys.spawn_blocking(move || api.command(action));
                            }
                            announce = self.state.screen != screen;
                            self.state.screen = screen;
                        }
                        Err(err) if agent_changed(&err) => return Ok("agent_changed"),
                        Err(err) => {
                            missed_polls += 1;
                            if missed_polls >= 3 { return Err(err); }
                            tracing::debug!(%err, "voice pane temporarily unavailable");
                        }
                    }
                }
                _ = clock.tick() => {
                    if started && !self.state.connected() && Instant::now() >= connect_by {
                        return Ok("agy_did_not_connect");
                    }
                    if self.state.detached.is_some_and(|at| at.elapsed() >= self.timing.grace) {
                        break "connection_lost";
                    }
                }
                _ = heartbeat.tick() => announce = true,
            }
            let changed = self
                .state
                .update(self.dir, self.phone.is_some(), mute.desired)?;
            if self.phone.is_some() && (changed || announce) {
                self.send(self.state.frame()?);
            }
        };
        if !started {
            start.await??;
        }
        self.hangup().await?;
        Ok(reason)
    }

    async fn hangup(&mut self) -> io::Result<()> {
        self.legs.mic.clear();
        let api = self.api.clone();
        if let Ok(Err(err)) = spawn_blocking(move || api.command(VoiceAction::Stop)).await {
            if agent_changed(&err) {
                return Err(err);
            }
            tracing::warn!(%err, "agy stop refused, closing audio after grace");
        }
        let _ = timeout(self.timing.stop, async {
            let mut heartbeat = interval(Duration::from_secs(1));
            while !self.legs.running.is_empty() {
                tokio::select! {
                    _ = self.legs.running.join_next() => {}
                    _ = self.legs.audio.recv() => {}
                    _ = heartbeat.tick() => {
                        if let Ok(frame) = self.state.frame() {
                            self.send(frame);
                        }
                    }
                }
            }
        })
        .await;
        Ok(())
    }
}

fn agent_changed(err: &io::Error) -> bool {
    err.kind() == io::ErrorKind::NotFound && err.to_string() == "agent_changed"
}

/// The local microphone gate is immediate. Only the latest parsed row
/// (State::screen.muted) confirms agy's gate, never a successful key send.
#[derive(Default)]
struct Mute {
    desired: bool,
    retry_at: Option<Instant>,
    attempted_clock: Option<String>,
}

impl Mute {
    const RETRY: Duration = Duration::from_millis(1500);

    fn rearm(&mut self, desired: bool) {
        self.desired = desired;
        // A repeat or reattach requests a fresh poll even on a frozen row.
        // Preserve the rate limit across retries and attachment churn.
        self.attempted_clock = None;
    }

    fn observe(&mut self, screen: &super::Snapshot, now: Instant) -> Option<VoiceAction> {
        if screen.muted? == self.desired {
            self.attempted_clock = None;
            return None;
        }
        // Polls never overlap a key request. For automatic retries also
        // require the live timer to advance, so cached pixels cannot keep
        // toggling a stalled UI. There is no lifetime attempt budget.
        if self.retry_at.is_some_and(|at| now < at)
            || self
                .attempted_clock
                .as_ref()
                .is_some_and(|clock| Some(clock) == screen.live_clock.as_ref())
        {
            return None;
        }
        self.attempted_clock.clone_from(&screen.live_clock);
        self.retry_at = Some(now + Self::RETRY);
        Some(if self.desired {
            VoiceAction::Mute
        } else {
            VoiceAction::Unmute
        })
    }
}

#[cfg(test)]
mod tests;
