//! Owner-only calls. Keep process startup and socket waits off the app
//! thread. Dispatch the single guarded prompt only after the host is ready.
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{
    dispatch_to_app_with_timeout, error_response_json, ApiRequestSender, APP_RESPONSE_TIMEOUT,
};
use crate::api::schema::{AgyPin, VoiceTarget};
use crate::api::schema::{
    Method, Request, ResponseResult, SuccessResponse, VoiceCallInfo, VoiceCallStartParams,
    VoiceCallStartResult, VoiceCallStatusResult, VoiceCallStopResult,
};
use crate::voice::{self, CallStatus};

const START_TIMEOUT: Duration = Duration::from_secs(2);
const STOP_TIMEOUT: Duration = Duration::from_secs(5);
const POLL: Duration = Duration::from_millis(25);
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

enum Failure {
    App(String),
    Error(&'static str, String),
    Busy {
        call_id: Option<String>,
        pane_id: Option<String>,
    },
}

impl From<io::Error> for Failure {
    fn from(err: io::Error) -> Self {
        Self::Error("internal_error", format!("voice call: {err}"))
    }
}

impl Failure {
    fn response(self, id: String) -> String {
        match self {
            Self::App(response) => response,
            Self::Error(code, message) => error_response_json(id, code, message),
            Self::Busy { call_id, pane_id } => serde_json::json!({
                "id": id,
                "error": {
                    "code": "voice_busy",
                    "message": "another voice call is active on this host",
                    "data": {"active_call_id": call_id, "active_pane_id": pane_id}
                }
            })
            .to_string(),
        }
    }
}

struct Foreground {
    pin: AgyPin,
    microphone: Option<Option<String>>,
}

trait CallHost {
    fn dir(&self) -> io::Result<PathBuf>;
    fn foreground(&self, shell_pid: Option<u32>) -> Result<Foreground, Failure>;
    fn spawn(&self, command: Command) -> io::Result<u32>;
    fn hangup(&self, dir: &Path, call_id: &str) -> io::Result<()>;
    fn terminate(&self, pid: u32, call_id: &str) -> io::Result<()>;
}

struct LocalHost;

impl CallHost for LocalHost {
    fn dir(&self) -> io::Result<PathBuf> {
        voice::voice_dir()
    }

    fn foreground(&self, shell_pid: Option<u32>) -> Result<Foreground, Failure> {
        let unavailable = || {
            Failure::Error(
                "voice_not_agy",
                "cannot verify the foreground agy process".into(),
            )
        };
        let pin = shell_pid
            .and_then(AgyPin::resolve)
            .ok_or_else(unavailable)?;
        let microphone = crate::platform::process_env_var(pin.pid, crate::voice_env::MIC_ENV);
        Ok(Foreground { pin, microphone })
    }

    fn spawn(&self, mut command: Command) -> io::Result<u32> {
        crate::platform::detach_command(&mut command);
        let child = command.spawn()?;
        let pid = child.id();
        // Reap without tying the host lifetime to the connection or daemon.
        if let Err((mut child, err)) =
            crate::thread_spawn::spawn_named_with("herdr-voice-reap", child, |mut child| {
                if let Err(err) = child.wait() {
                    tracing::warn!(%err, "failed to reap voice call host");
                }
            })
        {
            let _ = child.kill();
            let _ = child.wait();
            return Err(err);
        }
        Ok(pid)
    }

    fn hangup(&self, dir: &Path, call_id: &str) -> io::Result<()> {
        voice::send_hangup(dir, call_id)
    }

    fn terminate(&self, pid: u32, call_id: &str) -> io::Result<()> {
        // A stale file can outlive its process and its pid can be reused.
        // Only signal the specific host launched by this API.
        if pid <= 1 || !crate::platform::process_alive(pid) {
            return Ok(());
        }
        if !crate::platform::process_argv(pid).is_some_and(|args| {
            args.get(1..4)
                .is_some_and(|args| args == ["voice-call-host", "--call-id", call_id])
        }) {
            return Err(io::Error::other("cannot verify the voice host pid"));
        }
        crate::platform::signal_processes(&[pid], crate::platform::Signal::Terminate);
        Ok(())
    }
}

pub(super) fn handle(request: Request, api_tx: &ApiRequestSender) -> String {
    handle_with(request, api_tx, &LocalHost)
}

fn handle_with(request: Request, api_tx: &ApiRequestSender, host: &impl CallHost) -> String {
    let id = request.id;
    let result = match request.method {
        Method::VoiceCallStart(params) => start(&id, params, api_tx, host),
        Method::VoiceCallStop(params) => stop(&params.call_id, host, STOP_TIMEOUT),
        Method::VoiceCallStatus(params) => status(params.call_id.as_deref(), host),
        _ => unreachable!("server only dispatches voice.call methods"),
    };
    match result {
        Ok(result) => serde_json::to_string(&SuccessResponse { id, result }).unwrap_or_default(),
        Err(err) => err.response(id),
    }
}

/// After a live update the installed binary can still be the previous
/// build (UpdatedDiskStale) and lack both voice commands. Only look for a
/// replacement if the serving image has disappeared.
fn voice_executable(
    serving: PathBuf,
    replacement: impl FnOnce() -> io::Result<PathBuf>,
) -> io::Result<PathBuf> {
    if !serving
        .as_os_str()
        .as_encoded_bytes()
        .ends_with(b" (deleted)")
        && serving.is_file()
    {
        Ok(serving)
    } else {
        replacement()
    }
}

fn start(
    id: &str,
    params: VoiceCallStartParams,
    api_tx: &ApiRequestSender,
    host: &impl CallHost,
) -> Result<ResponseResult, Failure> {
    let response = dispatch_to_app_with_timeout(
        Request {
            id: id.into(),
            method: Method::VoiceCallProbe(params.clone()),
        },
        api_tx,
        Some(APP_RESPONSE_TIMEOUT),
    );
    let Ok(SuccessResponse {
        result:
            ResponseResult::VoiceCallProbed {
                terminal_id,
                pane_id,
                agent,
                shell_pid,
            },
        ..
    }) = serde_json::from_str(&response)
    else {
        return Err(Failure::App(response));
    };

    let port = voice::voice_port();
    let expected = format!("127.0.0.1:{port}");
    let foreground = host.foreground(shell_pid)?;
    match foreground.microphone {
        Some(value) if value.as_deref() != Some(&expected) => {
            return Err(Failure::Error("voice_needs_restart", format!(
                "the foreground agy started without voice. Restart it once from a pane exporting ANTIGRAVITY_MIC={expected}, e.g. agy --conversation <id>"
            )));
        }
        None => tracing::warn!(%pane_id, "cannot read the agy environment, allowing voice call"),
        _ => {}
    }

    let dir = host.dir()?;
    if let Some(busy) = active_call(&dir)? {
        return Err(busy);
    }
    let mut bytes = [0; 16];
    getrandom::getrandom(&mut bytes).map_err(io::Error::other)?;
    let call_id = format!("{:032x}", u128::from_be_bytes(bytes));
    // The detached host pins its own executable before publishing readiness.
    let attach = std::path::absolute(voice::executable::path(&dir, &call_id))?
        .into_os_string()
        .into_string()
        .map_err(|_| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "voice attach path is not UTF-8",
            )
        })?;
    let executable =
        voice_executable(std::env::current_exe()?, crate::platform::launch_executable)?;
    let mut command = Command::new(&executable);
    command
        .arg("voice-call-host")
        .arg("--call-id")
        .arg(&call_id)
        .arg("--pane")
        .arg(&pane_id)
        .arg("--agent-label")
        .arg(&agent)
        .arg("--terminal-id")
        .arg(&terminal_id)
        .arg("--agent-pid")
        .arg(foreground.pin.pid.to_string())
        .arg("--agent-start")
        .arg(foreground.pin.start.to_string())
        .arg("--agent-executable")
        .arg(&foreground.pin.executable)
        .arg("--port")
        .arg(port.to_string())
        .arg("--dir")
        .arg(&dir)
        .arg("--api-socket")
        .arg(crate::api::socket_path())
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null());
    let pid = host.spawn(command)?;
    let deadline = Instant::now() + START_TIMEOUT;
    loop {
        match read_call(&dir, &call_id) {
            Ok(call) if call.state == "ended" => {
                return Err(match call.reason.as_deref() {
                    Some("port_in_use") => {
                        Failure::Error("voice_port_in_use", format!("{expected} is already in use"))
                    }
                    Some("agent_changed") => Failure::Error(
                        "agent_changed",
                        "the original agy exited or changed during startup".into(),
                    ),
                    Some(
                        "hangup"
                        | "connection_lost"
                        | "host_died"
                        | "agy_did_not_connect"
                        | "agy_start_timeout"
                        | "agy_already_live"
                        | "agy_ended",
                    ) => Failure::Error(
                        "voice_call_ended",
                        "the voice call ended during startup".into(),
                    ),
                    Some("busy") => active_call(&dir)?.unwrap_or(Failure::Busy {
                        call_id: None,
                        pane_id: None,
                    }),
                    reason => Failure::Error(
                        "voice_start_failed",
                        format!("voice host ended: {}", reason.unwrap_or("unknown")),
                    ),
                });
            }
            // A replacement binary from an older release might start a host
            // without pinning an executable. Refuse before the guarded write.
            Ok(_) if !Path::new(&attach).is_file() => {
                cancel_start(host, &dir, &call_id, pid);
                return Err(Failure::Error(
                    "voice_start_failed",
                    "voice attach executable unavailable".into(),
                ));
            }
            // A live status may already have advanced beyond starting by the first poll.
            Ok(_) => break,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err.into()),
        }
        if Instant::now() >= deadline {
            if let Err(err) = host.terminate(pid, &call_id) {
                tracing::warn!(%err, %call_id, "failed to stop unresponsive voice host");
            }
            return Err(Failure::Error(
                "timeout",
                "timed out starting the voice host".into(),
            ));
        }
        std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
    }
    let bound = voice::BoundCall {
        dir: dir.clone(),
        call_id: call_id.clone(),
        pid,
    };
    let response = dispatch_to_app_with_timeout(
        Request {
            id: id.into(),
            method: Method::VoiceCallStart(VoiceCallStartParams {
                ready: Some((
                    VoiceTarget {
                        terminal_id,
                        pin: foreground.pin,
                    },
                    bound.clone(),
                )),
                ..params
            }),
        },
        api_tx,
        None,
    );
    let Ok(SuccessResponse {
        result: ResponseResult::AgentPrompted {
            agent: prompted, ..
        },
        ..
    }) = serde_json::from_str(&response)
    else {
        // Preserve the original guard error. This is a control socket, so a
        // reconnecting phone cannot replace the hangup.
        cancel_start(host, &dir, &call_id, pid);
        return Err(Failure::App(response));
    };
    // A stop can race the successful syscall or its completion receipt.
    // Never report a dead call to a phone that is about to attach.
    if !bound.live() {
        return Err(Failure::Error(
            "voice_call_ended",
            "the voice call ended during startup".into(),
        ));
    }
    Ok(ResponseResult::VoiceCallStarted(VoiceCallStartResult {
        attach: vec![
            attach,
            "voice-attach".into(),
            "--call".into(),
            call_id.clone(),
        ],
        call_id,
        pane_id: prompted.pane_id,
        agent,
        port,
        state: "starting".into(),
    }))
}

fn cancel_start(host: &impl CallHost, dir: &Path, call_id: &str, pid: u32) {
    if let Err(err) = host.hangup(dir, call_id) {
        tracing::warn!(%err, %call_id, "failed to cancel refused voice start");
        if let Err(err) = host.terminate(pid, call_id) {
            tracing::warn!(%err, %call_id, "could not terminate voice host");
        }
    }
}

fn stop(call_id: &str, host: &impl CallHost, timeout: Duration) -> Result<ResponseResult, Failure> {
    validate_id(call_id)?;
    let dir = host.dir()?;
    let mut call = read_call(&dir, call_id).map_err(|err| {
        if err.kind() == io::ErrorKind::NotFound {
            Failure::Error("voice_call_not_found", "voice call not found".into())
        } else {
            err.into()
        }
    })?;
    if call.state != "ended" {
        let deadline = Instant::now() + timeout;
        if let Err(err) = host.hangup(&dir, call_id) {
            tracing::warn!(%err, %call_id, "voice socket hangup failed, trying SIGTERM");
            if let Err(err) = host.terminate(call.pid, call_id) {
                // The host can still end independently. Only a confirmed
                // terminal record counts as success before the deadline.
                tracing::warn!(%err, %call_id, "could not signal voice host");
            }
        }
        loop {
            call = read_call(&dir, call_id)?;
            if call.state == "ended" {
                break;
            }
            if Instant::now() >= deadline {
                return Err(Failure::Error(
                    "timeout",
                    "voice call termination was not confirmed".into(),
                ));
            }
            std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
        }
    }
    Ok(ResponseResult::VoiceCallStopped(VoiceCallStopResult {
        call_id: call.call_id,
        state: call.state,
        agy_stop_confirmed: call.agy_stop_confirmed,
    }))
}

fn validate_id(id: &str) -> Result<(), Failure> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return Err(Failure::Error(
            "invalid_params",
            "invalid voice call_id".into(),
        ));
    }
    Ok(())
}

fn read_call(dir: &Path, id: &str) -> io::Result<CallStatus> {
    check_host(dir, voice::read_status(dir, id)?)
}

fn check_host(dir: &Path, mut call: CallStatus) -> io::Result<CallStatus> {
    if call.state != "ended"
        && (voice::locked_call(dir)?.as_deref() != Some(&call.call_id)
            || call.pid <= 1
            || !crate::platform::process_alive(call.pid))
    {
        // Normal teardown holds the old record locked between releasing
        // active.lock and replacing the record. Leave it live until the
        // next poll rather than racing that rename with a host_died save.
        let previous = std::fs::File::open(dir.join(format!("{}.json", call.call_id)))?;
        match previous.try_lock_shared() {
            Ok(()) => {}
            Err(std::fs::TryLockError::WouldBlock) => return Ok(call),
            Err(std::fs::TryLockError::Error(err)) => return Err(err),
        }
        call = voice::read_status(dir, &call.call_id)?;
        if call.state == "ended" {
            return Ok(call);
        }
        // Anchor the retention window to the last write, not to each new poll.
        let last_write = std::fs::metadata(dir.join(format!("{}.json", call.call_id)))
            .and_then(|meta| meta.modified())
            .ok()
            .and_then(|time| time.duration_since(UNIX_EPOCH).ok())
            .map(|time| time.as_millis() as u64);
        call.state = "ended".into();
        call.attached = false;
        call.muted = false;
        call.reason = Some("host_died".into());
        call.stopping = false;
        call.agy_stop_confirmed = Some(false);
        call.ended_unix_ms = Some(last_write.unwrap_or(call.started_unix_ms));
        call.save(dir)?;
    }
    Ok(call)
}

fn calls(dir: &Path) -> io::Result<Vec<CallStatus>> {
    if let Err(err) = voice::executable::cleanup(dir) {
        tracing::warn!(%err, "could not clean up orphaned voice attach executables");
    }
    let calls = match voice::list_statuses(dir) {
        Ok(calls) => calls,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    calls
        .into_iter()
        .filter(|call| validate_id(&call.call_id).is_ok())
        .map(|call| check_host(dir, call))
        .collect()
}

/// The host holds an exclusive lock before publishing its first status.
/// An unlocked file is just a remnant of an earlier call.
fn active_call(dir: &Path) -> io::Result<Option<Failure>> {
    // Retire old records even if the only operation after a crash is a start.
    let calls = calls(dir)?;
    Ok(voice::locked_call(dir)?.map(|id| Failure::Busy {
        pane_id: calls
            .into_iter()
            .find(|call| call.call_id == id && call.state != "ended")
            .map(|call| call.pane_id),
        call_id: validate_id(&id).is_ok().then_some(id),
    }))
}

fn status(id: Option<&str>, host: &impl CallHost) -> Result<ResponseResult, Failure> {
    if let Some(id) = id {
        validate_id(id)?;
    }
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64;
    let mut calls = calls(&host.dir()?)?;
    calls.retain(|call| {
        id.is_none_or(|id| id == call.call_id)
            && (call.state != "ended"
                || now.saturating_sub(call.ended_unix_ms.unwrap_or(call.started_unix_ms)) <= DAY_MS)
    });
    calls.sort_by_key(|call| std::cmp::Reverse(call.started_unix_ms));
    Ok(ResponseResult::VoiceCallStatus(VoiceCallStatusResult {
        calls: calls.into_iter().map(VoiceCallInfo::from).collect(),
        port: voice::voice_port(),
    }))
}

impl From<CallStatus> for VoiceCallInfo {
    fn from(call: CallStatus) -> Self {
        Self {
            v: call.v,
            call_id: call.call_id,
            pane_id: call.pane_id,
            agent: call.agent,
            port: call.port,
            pid: call.pid,
            state: call.state,
            attached: call.attached,
            muted: call.muted,
            started_unix_ms: call.started_unix_ms,
            ended_unix_ms: call.ended_unix_ms,
            reason: call.reason,
            agy_stop_confirmed: call.agy_stop_confirmed,
        }
    }
}

#[cfg(test)]
mod tests;
