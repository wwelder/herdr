//! Detached call process. Socket readers, the microphone clock and blocking
//! JSON API calls all run independently of the call's state transitions.
use std::fs::{self, TryLockError};
use std::io::{self, Write};
use std::net::Ipv4Addr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use tokio::net::{TcpListener, UnixListener};
use tokio::task::JoinSet;
use tokio::time::{interval, timeout, Instant, MissedTickBehavior};

use super::attach::Phone;
use super::frames::{self, Control, Input};
use super::legs::{Admission, Legs};
use super::pane::{LocalPane, Notice, Pane, PaneError, Snapshot};
use super::state::State;
use super::{ensure_dir, validate_id, voice_port};
use crate::api::schema::VoiceTarget;
use crate::terminal::AgyLive;

struct Timing {
    connect: Duration,
    grace: Duration,
    poll: Duration,
    stop: Duration,
}

const TIMING: Timing = Timing {
    connect: Duration::from_secs(10),
    grace: Duration::from_secs(30),
    poll: Duration::from_millis(500),
    stop: Duration::from_secs(3),
};
const STOP_POLL: Duration = Duration::from_millis(150);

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
    let api = Arc::new(LocalPane::new(target, socket));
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

    async fn hangup(&self) -> io::Result<()> {
        let mut requests = JoinSet::new();
        loop {
            tokio::select! {
                result = self.accept_owner(), if requests.len() < 4 => {
                    let mut stream = result?;
                    requests.spawn(async move {
                        matches!(timeout(Duration::from_millis(250), frames::input(&mut stream)).await,
                            Ok(Ok(Input::Control(Control::Hangup))))
                    });
                }
                Some(result) = requests.join_next() => {
                    if result? { return Ok(()); }
                }
            }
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
    // Keep the descriptor through socket shutdown. Never unlink the lock:
    // every competing start must contend on the same inode.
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
            drop(lock);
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
        // Publishing "starting" lets the server write immediately. Take the
        // baseline first, so even the first poll can see a new start and stop.
        let api = call.api.clone();
        let before = match tokio::task::spawn_blocking(move || api.checked_snapshot()).await? {
            Ok(Some(screen)) => screen,
            Ok(None) => return Err(io::Error::other("voice snapshot unavailable before start")),
            Err(err) => return err.end_reason(),
        };
        call.state.status.save(dir)?;
        tracing::info!(port = call.state.status.port, "starting voice call");
        let result = call
            .drive(tcp, &phones, &control, CallProgress::new(before))
            .await;
        call.mark_stopping();
        call.legs.pending.shutdown().await;
        call.legs.running.shutdown().await;
        if !matches!(result, Ok("agy_ended" | "agent_changed")) {
            let confirmed = call.wait_for_stop(&phones).await;
            call.state.status.agy_stop_confirmed = Some(confirmed);
            if !confirmed {
                tracing::warn!("agy did not confirm leaving live mode before timeout");
            }
        }
        result
    }
    .await;
    let (reason, exit) = match result {
        Ok(reason) => (reason.to_owned(), 0),
        Err(err) => (format!("error:{err}"), 1),
    };
    tracing::info!(%reason, "voice call ended");
    // Guard the last live record across unlock + atomic rename. An orphan
    // check racing this gap must not overwrite the real reason with host_died.
    // Endpoint setup may have failed before the first record was published.
    let previous = match fs::File::open(dir.join(format!("{}.json", call.state.status.call_id))) {
        Ok(file) => {
            file.lock()?;
            Some(file)
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    drop(lock);
    let saved = call.state.end(dir, &reason);
    drop(previous);
    // An ended record is the stop acknowledgement. The port and lock are
    // already available even if the old phone never reads its final frame.
    if let Some(phone) = call.phone.take() {
        if let Ok(frame) = call.state.frame() {
            phone.finish(frame).await;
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

impl PaneError {
    fn end_reason(self) -> io::Result<&'static str> {
        match self {
            Self::AgentChanged => Ok("agent_changed"),
            Self::Invalid(err) => Err(err),
        }
    }
}

/// The live row alone can belong to a call that is still winding down.
/// Only a new start notice arms screen-based end detection for this host.
struct CallProgress {
    before: Vec<Notice>,
    started: bool,
}

impl CallProgress {
    fn new(before: Snapshot) -> Self {
        Self {
            before: before.notices,
            started: false,
        }
    }

    fn observe(&mut self, screen: &Snapshot) -> Option<&'static str> {
        // A redraw can briefly expose just the older rows. A partial replay
        // is neither a new start nor this call's stop.
        if self.before.starts_with(&screen.notices) {
            return None;
        }
        // The Recent window can lose rows from the top. Match the longest
        // suffix still present, including repeated starts in the same minute.
        let old = (0..=self.before.len().min(screen.notices.len()))
            .rev()
            .find(|&n| self.before.ends_with(&screen.notices[..n]))
            .unwrap_or(0);
        let fresh = &screen.notices[old..];
        if fresh.is_empty() {
            return None;
        }
        if !self.started {
            // A refusal can be followed by the old call's stop in one poll.
            for notice in fresh.iter().rev() {
                match notice {
                    Notice::Started(_) => {
                        self.started = true;
                        break;
                    }
                    Notice::AlreadyLive => return Some("agy_already_live"),
                    Notice::Stopped(_) => {}
                }
            }
        }
        // A stop notice can be quoted or replayed during redraw. The
        // current tray must also positively show an inactive call.
        (self.started && screen.stopped && screen.live == AgyLive::Inactive).then_some("agy_ended")
    }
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

    fn mark_stopping(&mut self) {
        if !self.state.status.stopping {
            self.state.status.stopping = true;
            if let Err(err) = self.state.status.save(self.dir) {
                tracing::warn!(%err, "could not mark voice call as stopping");
            }
        }
    }

    /// Closing the mic tells agy to end the call. Keep ownership until a
    /// fresh snapshot confirms the live row is gone. A failed read proves
    /// nothing, and even a stuck read must fit inside the total budget.
    async fn wait_for_stop(&mut self, phones: &Endpoint) -> bool {
        let wait = timeout(self.timing.stop, async {
            loop {
                let api = self.api.clone();
                match tokio::task::spawn_blocking(move || api.checked_snapshot()).await {
                    Ok(Ok(Some(screen))) if screen.live == AgyLive::Inactive => return,
                    Ok(Err(PaneError::AgentChanged)) => return,
                    _ => tokio::time::sleep(STOP_POLL).await,
                }
            }
        });
        tokio::pin!(wait);
        loop {
            tokio::select! {
                done = &mut wait => return done.is_ok(),
                // A reconnect during this wait must receive the final state,
                // not a premature no_such_call from a missing phone socket.
                result = phones.accept_owner() => match result {
                    Ok(stream) => self.phone = Some(Phone::new(stream)),
                    Err(_) => return wait.await.is_ok(),
                },
            }
        }
    }

    async fn drive(
        &mut self,
        tcp: TcpListener,
        phones: &Endpoint,
        control: &Endpoint,
        mut progress: CallProgress,
    ) -> io::Result<&'static str> {
        let mut terminate = crate::platform::voice_termination_signal()?;
        let connect_by = Instant::now() + self.timing.connect;
        let mut muted = false;
        let hangup = control.hangup();
        tokio::pin!(hangup);
        let mut polls = JoinSet::new();
        let mut poll = interval(self.timing.poll);
        poll.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut clock = interval(Duration::from_millis(20));
        clock.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let mut heartbeat = interval(Duration::from_secs(1));
        heartbeat.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let reason = loop {
            let mut announce = false;
            tokio::select! {
                _ = terminate.recv() => break "hangup",
                result = tcp.accept(), if self.legs.pending.len() < 8 => {
                    self.legs.accept(result?.0, self.api.clone());
                }
                Some(result) = self.legs.pending.join_next() => {
                    match result? {
                        Ok(Admission::End(err)) => return err.end_reason(),
                        Ok(Admission::Unavailable) => tracing::warn!("cannot verify voice terminal for audio admission"),
                        Ok(Admission::Verified(leg)) => {
                            if let Err(err) = self.legs.start(&mut self.state, leg).await {
                                tracing::warn!(%err, "voice handshake failed");
                            }
                            announce = true;
                        }
                        Err(err) => tracing::warn!(%err, "voice peer refused"),
                    }
                }
                Some(result) = self.legs.running.join_next() => {
                    if let Err(err) = result? {
                        if !matches!(err.kind(), io::ErrorKind::UnexpectedEof | io::ErrorKind::BrokenPipe | io::ErrorKind::ConnectionReset) {
                            return Err(err);
                        }
                    }
                    break "agy_ended";
                }
                Some(bytes) = self.legs.audio.recv() => {
                    self.state.last_audio = Some(Instant::now());
                    if self.phone.is_some() {
                        self.send(frames::encode(b'A', &bytes)?);
                    }
                }
                result = &mut hangup => {
                    result?;
                    return Ok("hangup");
                }
                result = phones.accept_owner() => {
                    let phone = Phone::new(result?);
                    self.detach();
                    tracing::info!("phone attached");
                    self.phone = Some(phone);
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
                                self.state.update(self.dir, false, muted)?;
                                let frame = self.state.frame_with_reason(Some(&format!("error:{message}")))?;
                                tokio::spawn(phone.finish(frame));
                            }
                        }
                        Some(Input::Mic(bytes)) => {
                            if !muted {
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
                            if value != muted {
                                self.legs.mic.clear();
                            }
                            muted = value;
                            announce = true;
                        }
                    }
                }
                _ = poll.tick(), if polls.is_empty() => {
                    let api = self.api.clone();
                    polls.spawn_blocking(move || api.checked_snapshot());
                }
                Some(result) = polls.join_next() => {
                    match result? {
                        Ok(Some(screen)) => {
                            if let Some(reason) = progress.observe(&screen) {
                                break reason;
                            }
                            announce = self.state.screen != screen;
                            self.state.screen = screen;
                        }
                        Err(err) => return err.end_reason(),
                        Ok(None) => {
                            announce = self.state.screen != Default::default();
                            self.state.screen = Default::default();
                        }
                    }
                }
                _ = clock.tick() => {
                    if Instant::now() >= connect_by {
                        if !progress.started {
                            return Ok("agy_start_timeout");
                        }
                        if !self.state.connected() {
                            return Ok("agy_did_not_connect");
                        }
                    }
                    if self.state.detached.is_some_and(|at| at.elapsed() >= self.timing.grace) {
                        break "connection_lost";
                    }
                }
                _ = heartbeat.tick() => {
                    // A caption read already in flight is the same authoritative
                    // terminal check. Keep checking even with no phone attached.
                    if polls.is_empty() {
                        let api = self.api.clone();
                        polls.spawn_blocking(move || api.checked_snapshot());
                    }
                    announce = true;
                }
            }
            let changed = self.state.update(self.dir, self.phone.is_some(), muted)?;
            if self.phone.is_some() && (changed || announce) {
                self.send(self.state.frame()?);
            }
        };
        if reason != "agy_ended" {
            return Ok(reason);
        }
        self.mark_stopping();
        // A mic FIN or stopped screen can beat the speaker FIN. Keep the
        // reader alive and drain concurrently, including frames still in TCP.
        // Continue checking identity during the tail as well as at EOF.
        if let Some(phone) = &mut self.phone {
            if self.state.speaker_rate.is_some() {
                let drain = timeout(Duration::from_secs(2), phone.drain(&mut self.legs.audio));
                tokio::pin!(drain);
                loop {
                    tokio::select! {
                        done = &mut drain => {
                            if matches!(done, Ok(true)) { return Ok("hangup"); }
                            break;
                        }
                        _ = terminate.recv() => return Ok("hangup"),
                        result = &mut hangup => {
                            result?;
                            return Ok("hangup");
                        }
                        _ = heartbeat.tick(), if polls.is_empty() => {
                            let api = self.api.clone();
                            polls.spawn_blocking(move || api.checked_snapshot());
                        }
                        Some(result) = polls.join_next() => {
                            if let Err(err) = result? { return err.end_reason(); }
                        }
                    }
                }
            }
        }
        let api = self.api.clone();
        polls.spawn_blocking(move || api.checked_snapshot());
        while let Some(result) = polls.join_next().await {
            if let Err(err) = result? {
                return err.end_reason();
            }
        }
        Ok("agy_ended")
    }
}

#[cfg(test)]
mod tests;
