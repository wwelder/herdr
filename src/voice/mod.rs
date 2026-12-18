//! Per-host call registry shared with the server. Only the detached host owns
//! live sockets or writes a call's status.
use serde::{Deserialize, Serialize};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

mod attach;
mod frames;
mod host;
mod legs;
mod micwire;
mod pane;
mod state;

pub(crate) use attach::run as run_attach;
pub(crate) use host::run as run_host;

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
    std::env::var("HERDR_VOICE_PORT")
        .ok()
        .and_then(|value| value.parse().ok())
        .filter(|port| *port != 0)
        .unwrap_or(47130)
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
    fn save(&self, dir: &Path) -> io::Result<()> {
        let path = dir.join(format!("{}.json", self.call_id));
        let temp = dir.join(format!(".{}.{}.tmp", self.call_id, self.pid));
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

// Registry entry point used by the voice.call.status server handler.
#[allow(dead_code)]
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

// Registry entry point used by the voice.call.stop server handler.
#[allow(dead_code)]
pub(crate) fn send_hangup(dir: &Path, call_id: &str) -> io::Result<()> {
    validate_id(call_id)?;
    let mut stream = std::os::unix::net::UnixStream::connect(dir.join(format!("{call_id}.sock")))?;
    stream.set_write_timeout(Some(std::time::Duration::from_millis(250)))?;
    stream.write_all(&frames::encode(b'C', br#"{"op":"hangup"}"#)?)
}
