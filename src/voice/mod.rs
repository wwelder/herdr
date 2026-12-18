//! Per-host call registry shared with the server. Only the detached host owns
//! live sockets. The server can retire a record after the host loses its lock.
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

mod attach;
mod frames;
mod host;
mod legs;
mod micwire;
mod pane;
mod pin;
mod state;

pub(crate) use attach::run as run_attach;
pub(crate) use host::run as run_host;
pub(crate) use pane::Snapshot;

pub(crate) fn voice_dir() -> io::Result<PathBuf> {
    let dir = crate::config::state_dir().join("voice");
    ensure_dir(&dir)?;
    Ok(dir)
}

fn ensure_dir(dir: &Path) -> io::Result<()> {
    if let Some(parent) = dir.parent() {
        fs::create_dir_all(parent)?;
    }
    // Reuse the bridge's owner, permissions and symlink checks.
    crate::platform::ensure_remote_ssh_config_dir(dir)
}

pub(crate) fn voice_port() -> u16 {
    crate::voice_env::configured_port()
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct CallStatus {
    pub(crate) v: u32,
    pub(crate) call_id: String,
    pub(crate) pane_id: String,
    pub(crate) agent: String,
    pub(crate) port: u16,
    pub(crate) pid: u32,
    pub(crate) state: String,
    pub(crate) attached: bool,
    pub(crate) muted: bool,
    pub(crate) started_unix_ms: u64,
    pub(crate) ended_unix_ms: Option<u64>,
    pub(crate) reason: Option<String>,
}

fn validate_id(id: &str) -> io::Result<()> {
    if id.is_empty()
        || id.len() > 64
        || !id
            .bytes()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, b'-' | b'_'))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid call id",
        ));
    }
    Ok(())
}

impl CallStatus {
    pub(crate) fn save(&self, dir: &Path) -> io::Result<()> {
        let path = dir.join(format!("{}.json", self.call_id));
        // Concurrent status readers may both retire the same orphan. A crashed
        // writer can also leave its temporary file behind.
        let mut nonce = [0; 8];
        getrandom::getrandom(&mut nonce).map_err(io::Error::other)?;
        let temp = dir.join(format!(
            ".{}.{:016x}.tmp",
            self.call_id,
            u64::from_ne_bytes(nonce)
        ));
        let mut file = crate::platform::create_private_file(&temp)?;
        let result = (|| {
            file.write_all(&serde_json::to_vec(self)?)?;
            fs::rename(&temp, path)
        })();
        if result.is_err() {
            let _ = fs::remove_file(temp);
        }
        result
    }
}

pub(crate) fn read_status(dir: &Path, call_id: &str) -> io::Result<CallStatus> {
    validate_id(call_id)?;
    let status: CallStatus =
        serde_json::from_slice(&fs::read(dir.join(format!("{call_id}.json")))?)?;
    if status.call_id != call_id {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "mismatched call id",
        ));
    }
    Ok(status)
}

/// Only a held lock is authoritative. A host takes it before writing its id,
/// so an empty id can briefly mean startup, but never authenticates a record.
pub(crate) fn locked_call(dir: &Path) -> io::Result<Option<String>> {
    let file = match fs::File::open(dir.join("active.lock")) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    match file.try_lock_shared() {
        Ok(()) => Ok(None),
        Err(fs::TryLockError::WouldBlock) => {
            let mut id = String::new();
            file.take(65).read_to_string(&mut id)?;
            Ok(Some(id.trim().to_owned()))
        }
        Err(fs::TryLockError::Error(err)) => Err(err),
    }
}

pub(crate) fn list_statuses(dir: &Path) -> io::Result<Vec<CallStatus>> {
    let mut calls = Vec::new();
    for entry in fs::read_dir(dir)? {
        let name = entry?.file_name();
        if let Some(id) = name.to_str().and_then(|name| name.strip_suffix(".json")) {
            match read_status(dir, id) {
                Ok(call) => calls.push(call),
                Err(err) => tracing::warn!(%err, "skipping unreadable voice status"),
            }
        }
    }
    calls.sort_unstable_by_key(|call| std::cmp::Reverse(call.started_unix_ms));
    Ok(calls)
}

pub(crate) fn send_hangup(dir: &Path, call_id: &str) -> io::Result<()> {
    validate_id(call_id)?;
    if locked_call(dir)?.as_deref() != Some(call_id) {
        return Err(io::Error::other("voice host no longer owns this call"));
    }
    let path = crate::platform::voice_socket_path(call_id, true)?;
    let mut stream = std::os::unix::net::UnixStream::connect(path)?;
    stream.set_write_timeout(Some(std::time::Duration::from_millis(250)))?;
    stream.write_all(&frames::encode(b'C', br#"{"op":"hangup"}"#)?)
}

impl crate::api::schema::VoicePaneParams {
    /// The host and server are on the same machine. A relative timeout would
    /// start over at every queue. Never trust the host to supply the registry.
    pub(crate) fn remaining(&self, dir: &Path) -> Option<std::time::Duration> {
        if self.deadline_unix_ms <= state::unix_ms() {
            return None;
        }
        let status = read_status(dir, &self.call_id).ok()?;
        if status.ended_unix_ms.is_some()
            || status.state == "ended"
            || locked_call(dir).ok()?? != self.call_id
        {
            return None;
        }
        let ms = self.deadline_unix_ms.checked_sub(state::unix_ms())?;
        (ms > 0).then(|| std::time::Duration::from_millis(ms))
    }
}
