//! A call outlives any one attachment. Only the status subset goes to disk.
use std::io;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};
use tokio::time::Instant;

use super::{frames, pane::Snapshot, CallStatus};

pub(super) fn unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

pub(super) struct State {
    pub status: CallStatus,
    pub screen: Snapshot,
    pub mic_connected: bool,
    pub speaker_rate: Option<u32>,
    pub last_audio: Option<Instant>,
    pub detached: Option<Instant>,
    started: Instant,
}

impl State {
    pub fn new(call_id: String, pane_id: String, agent: String, port: u16) -> Self {
        Self {
            status: CallStatus {
                v: 1,
                call_id,
                pane_id,
                agent,
                port,
                pid: std::process::id(),
                state: "starting".into(),
                attached: false,
                muted: false,
                started_unix_ms: unix_ms(),
                ended_unix_ms: None,
                reason: None,
                stopping: false,
                agy_stop_confirmed: None,
            },
            screen: Snapshot::default(),
            mic_connected: false,
            speaker_rate: None,
            last_audio: None,
            detached: None,
            started: Instant::now(),
        }
    }

    pub fn connected(&self) -> bool {
        self.speaker_rate.is_some() && self.mic_connected
    }

    fn name(&self) -> &'static str {
        if self.detached.is_some() {
            "reconnecting"
        } else if self.status.muted {
            "muted"
        } else if self
            .last_audio
            .is_some_and(|last| last.elapsed() < Duration::from_millis(400))
            || self.screen.speaking
        {
            "speaking"
        } else if !self.connected() {
            "starting"
        } else if self.screen.working {
            "thinking"
        } else {
            "listening"
        }
    }

    pub fn update(&mut self, dir: &Path, attached: bool, muted: bool) -> io::Result<bool> {
        // Also bound a call that successfully started but never got its first attach.
        if attached {
            self.detached = None;
        } else if self.status.attached || self.connected() {
            self.detached.get_or_insert_with(Instant::now);
        }
        let moved = self
            .screen
            .pane_id
            .as_ref()
            .is_some_and(|id| *id != self.status.pane_id);
        if let Some(id) = self.screen.pane_id.as_ref().filter(|_| moved) {
            self.status.pane_id.clone_from(id);
        }
        let mute_changed = self.status.muted != muted;
        self.status.muted = muted;
        let name = self.name();
        if !moved && !mute_changed && name == self.status.state && self.status.attached == attached
        {
            return Ok(false);
        }
        self.status.attached = attached;
        self.status.state = name.to_owned();
        self.status.save(dir)?;
        Ok(true)
    }

    pub fn end(&mut self, dir: &Path, reason: &str) -> io::Result<()> {
        self.status.stopping = false;
        self.status.state = "ended".into();
        self.status.reason = Some(reason.to_owned());
        self.status.attached = false;
        self.status.ended_unix_ms = Some(unix_ms());
        self.status.save(dir)
    }

    pub fn frame(&self) -> io::Result<Vec<u8>> {
        self.frame_with_reason(self.status.reason.as_deref())
    }

    pub fn frame_with_reason(&self, reason: Option<&str>) -> io::Result<Vec<u8>> {
        let s = &self.status;
        let mut frame = serde_json::json!({
            "v": s.v, "call_id": s.call_id, "pane_id": s.pane_id, "agent": s.agent,
            "state": s.state, "muted": s.muted, "reason": reason,
            "user_caption": self.screen.user_caption, "agent_caption": self.screen.agent_caption,
            "elapsed_ms": self.started.elapsed().as_millis() as u64,
            "mic_rate": 16000, "speaker_rate": self.speaker_rate.unwrap_or(24000),
        });
        if let Some(confirmed) = s.agy_stop_confirmed {
            frame["agy_stop_confirmed"] = confirmed.into();
        }
        frames::json(b'S', &frame)
    }
}
