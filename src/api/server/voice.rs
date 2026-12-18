//! Owner-only calls. Only the target lookup touches the app loop. In particular,
//! the host needs that loop free to send its own prompt during start and stop.
use std::fs::{File, TryLockError};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{
    dispatch_to_app_with_timeout, error_response_json, ApiRequestSender, APP_RESPONSE_TIMEOUT,
};
use crate::api::schema::{
    Method, Request, ResponseResult, SuccessResponse, VoiceCallInfo, VoiceCallStartParams,
    VoiceCallStartResult, VoiceCallStatusResult, VoiceCallStopResult,
};
use crate::detect::Agent;
use crate::voice::{self, CallStatus};

const START_TIMEOUT: Duration = Duration::from_secs(2);
const STOP_TIMEOUT: Duration = Duration::from_secs(4);
const POLL: Duration = Duration::from_millis(25);
const DAY_MS: u64 = 24 * 60 * 60 * 1000;

enum Failure {
    Probe(String),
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
            Self::Probe(response) => response,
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

trait CallHost {
    fn dir(&self) -> io::Result<PathBuf>;
    fn microphone(&self, shell_pid: Option<u32>) -> Result<Option<Option<String>>, Failure>;
    fn spawn(&self, command: Command) -> io::Result<u32>;
    fn hangup(&self, dir: &Path, call_id: &str) -> io::Result<()>;
    fn terminate(&self, pid: u32, call_id: &str) -> io::Result<()>;
}

struct LocalHost;

impl CallHost for LocalHost {
    fn dir(&self) -> io::Result<PathBuf> {
        voice::voice_dir()
    }

    fn microphone(&self, shell_pid: Option<u32>) -> Result<Option<Option<String>>, Failure> {
        match shell_pid.and_then(crate::pane::identified_foreground_agent) {
            Some((Agent::Antigravity, pid)) => {
                Ok(crate::platform::process_env_var(pid, "ANTIGRAVITY_MIC"))
            }
            Some(_) => Err(Failure::Error(
                "voice_not_agy",
                "the foreground agent is not agy".into(),
            )),
            None => Ok(None),
        }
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
        Method::VoiceCallStop(params) => stop(&params.call_id, host),
        Method::VoiceCallStatus(params) => status(params.call_id.as_deref(), host),
        _ => unreachable!("server only dispatches voice.call methods"),
    };
    match result {
        Ok(result) => serde_json::to_string(&SuccessResponse { id, result }).unwrap_or_default(),
        Err(err) => err.response(id),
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
            method: Method::VoiceCallProbe(params),
        },
        api_tx,
        Some(APP_RESPONSE_TIMEOUT),
    );
    let Ok(SuccessResponse {
        result:
            ResponseResult::VoiceCallProbed {
                pane_id,
                agent,
                shell_pid,
            },
        ..
    }) = serde_json::from_str(&response)
    else {
        return Err(Failure::Probe(response));
    };

    let port = voice::voice_port();
    let expected = format!("127.0.0.1:{port}");
    match host.microphone(shell_pid)? {
        Some(value) if value.as_deref() != Some(&expected) => {
            return Err(Failure::Error("voice_needs_restart", format!(
                "{agent}'s agy must be restarted from a pane exporting ANTIGRAVITY_MIC={expected}, e.g. agy --conversation <id>"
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
    let mut command = Command::new(std::env::current_exe()?);
    command
        .arg("voice-call-host")
        .arg("--call-id")
        .arg(&call_id)
        .arg("--pane")
        .arg(&pane_id)
        .arg("--agent-label")
        .arg(&agent)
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
    Ok(ResponseResult::VoiceCallStarted(VoiceCallStartResult {
        attach: vec![
            "herdr".into(),
            "voice-attach".into(),
            "--call".into(),
            call_id.clone(),
        ],
        call_id,
        pane_id,
        agent,
        port,
        state: "starting".into(),
    }))
}

fn stop(call_id: &str, host: &impl CallHost) -> Result<ResponseResult, Failure> {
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
        let deadline = Instant::now() + STOP_TIMEOUT;
        if let Err(err) = host.hangup(&dir, call_id) {
            tracing::warn!(%err, %call_id, "voice socket hangup failed, trying SIGTERM");
            host.terminate(call.pid, call_id)?;
        }
        loop {
            call = read_call(&dir, call_id)?;
            if call.state == "ended" || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(POLL.min(deadline.saturating_duration_since(Instant::now())));
        }
    }
    Ok(ResponseResult::VoiceCallStopped(VoiceCallStopResult {
        call_id: call.call_id,
        state: call.state,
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
    let call = voice::read_status(dir, id)?;
    if call.call_id != id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "mismatched voice call_id",
        ));
    }
    Ok(check_host(dir, call))
}

fn check_host(dir: &Path, mut call: CallStatus) -> CallStatus {
    if call.state != "ended" && (call.pid <= 1 || !crate::platform::process_alive(call.pid)) {
        // A normal exit can race our first read. Prefer the host's final record.
        if let Ok(last) = voice::read_status(dir, &call.call_id) {
            if last.call_id == call.call_id && last.state == "ended" {
                return last;
            }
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
        call.ended_unix_ms = Some(last_write.unwrap_or(call.started_unix_ms));
    }
    call
}

fn calls(dir: &Path) -> io::Result<Vec<CallStatus>> {
    let calls = match voice::list_statuses(dir) {
        Ok(calls) => calls,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    Ok(calls
        .into_iter()
        .filter(|call| validate_id(&call.call_id).is_ok())
        .map(|call| check_host(dir, call))
        .collect())
}

/// The host holds an exclusive lock before publishing its first status.
/// An unlocked file is just a remnant of an earlier call.
fn active_call(dir: &Path) -> io::Result<Option<Failure>> {
    let locked = match File::open(dir.join("active.lock")) {
        Ok(file) => match file.try_lock_shared() {
            Ok(()) => None,
            Err(TryLockError::WouldBlock) => {
                let mut id = String::new();
                file.take(65).read_to_string(&mut id)?;
                Some(id.trim().to_owned())
            }
            Err(TryLockError::Error(err)) => return Err(err),
        },
        Err(err) if err.kind() == io::ErrorKind::NotFound => None,
        Err(err) => return Err(err),
    };
    let active = calls(dir)?
        .into_iter()
        .filter(|call| call.state != "ended")
        .max_by_key(|call| call.started_unix_ms);
    if let Some(call) = active {
        return Ok(Some(Failure::Busy {
            call_id: Some(call.call_id),
            pane_id: Some(call.pane_id),
        }));
    }
    Ok(locked.map(|id| Failure::Busy {
        call_id: validate_id(&id).is_ok().then_some(id),
        pane_id: None,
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
        }
    }
}

#[cfg(test)]
mod tests;
