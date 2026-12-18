//! The host is a local JSON API client. It never interacts with a PTY directly.
use std::io;
use std::path::PathBuf;
use std::time::Duration;

use crate::api::client::{ApiClient, ConnectionTarget};
use crate::api::schema::{
    AgentPromptParams, AgentReadParams, AgentTarget, Method, PaneProcessInfoParams,
    PaneSendKeysParams, ReadFormat, ReadSource, Request,
};
use serde_json::Value;

pub(super) trait Pane: Send + Sync + 'static {
    fn shell_pid(&self) -> Option<u32>;
    fn prompt(&self, text: &str) -> io::Result<()>;
    fn toggle_mute(&self) -> io::Result<()>;
    fn snapshot(&self) -> io::Result<Snapshot>;
}

pub(super) struct LocalPane {
    client: ApiClient,
    id: String,
}

impl LocalPane {
    pub fn new(id: String, socket: Option<PathBuf>) -> Self {
        let client = socket.map_or_else(ApiClient::local, |path| {
            ApiClient::for_target(ConnectionTarget::SocketPath(path))
        });
        Self { client, id }
    }

    fn request(&self, method: Method, timeout: Duration) -> io::Result<Value> {
        let request = Request {
            id: "voice-call-host".into(),
            method,
        };
        let mut response = self
            .client
            .request_value_bounded(&request, 1024 * 1024, timeout, None)
            .map_err(io::Error::other)?;
        if let Some(error) = response.get("error") {
            return Err(io::Error::other(
                error["code"].as_str().unwrap_or("api_error").to_owned(),
            ));
        }
        response
            .get_mut("result")
            .map(Value::take)
            .ok_or_else(|| io::Error::other("missing API result"))
    }
}

impl Pane for LocalPane {
    fn shell_pid(&self) -> Option<u32> {
        let result = self
            .request(
                Method::PaneProcessInfo(PaneProcessInfoParams {
                    pane_id: Some(self.id.clone()),
                }),
                Duration::from_millis(500),
            )
            .ok()?;
        u32::try_from(result["process_info"]["shell_pid"].as_u64()?)
            .ok()
            .filter(|id| *id > 1)
    }

    fn prompt(&self, text: &str) -> io::Result<()> {
        // This method submits Enter itself and fails closed for an unread box
        // or a draft. Never retry a refusal through the unconditional method.
        self.request(
            Method::AgentPromptIntoEmptyBox(AgentPromptParams {
                target: self.id.clone(),
                text: text.to_owned(),
                wait: None,
                input_source: None,
                guest_prompt: None,
                resize_settling: None,
            }),
            // Startup can span a resize retry and delayed Enter. Leave the
            // server's four-second stop budget room for the leg drain.
            if text == "/voice live" {
                Duration::from_secs(2)
            } else {
                Duration::from_millis(750)
            },
        )?;
        Ok(())
    }

    fn toggle_mute(&self) -> io::Result<()> {
        self.request(
            Method::PaneSendKeys(PaneSendKeysParams {
                pane_id: self.id.clone(),
                keys: vec!["F6".into()],
                input_source: None,
            }),
            Duration::from_millis(400),
        )?;
        Ok(())
    }

    fn snapshot(&self) -> io::Result<Snapshot> {
        let screen = self.request(
            Method::AgentRead(AgentReadParams {
                target: self.id.clone(),
                source: ReadSource::Detection,
                lines: Some(32),
                format: ReadFormat::Text,
                strip_ansi: true,
            }),
            Duration::from_millis(220),
        )?;
        let mut snapshot = Snapshot::parse(
            screen["read"]["text"]
                .as_str()
                .ok_or_else(|| io::Error::other("missing pane read"))?,
        );
        snapshot.working = self
            .request(
                Method::AgentGet(AgentTarget {
                    target: self.id.clone(),
                }),
                Duration::from_millis(220),
            )
            .is_ok_and(|result| result["agent"]["agent_status"] == "working");
        Ok(snapshot)
    }
}

#[derive(Clone, Debug, Default, PartialEq)]
pub(super) struct Snapshot {
    pub live: bool,
    pub stopped: bool,
    pub working: bool,
    pub speaking: bool,
    pub user_caption: Option<String>,
    pub agent_caption: Option<String>,
}

impl Snapshot {
    fn parse(text: &str) -> Self {
        let mut snapshot = Self::default();
        let lines: Vec<_> = text.lines().map(str::trim).collect();
        // A previous stop notice can remain above the current call.
        for line in lines.iter().rev().filter(|line| !line.is_empty()).take(12) {
            if line.starts_with("● Live ") {
                snapshot.live = true;
                for part in line.split('·').map(str::trim) {
                    if part == "speaking" {
                        snapshot.speaking = true;
                    } else if let Some(caption) = part
                        .strip_prefix("You:")
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                    {
                        snapshot.user_caption = Some(caption.to_owned());
                    }
                }
                break;
            }
            if line
                .trim_start_matches(['🎤', '●', ' '])
                .starts_with("Stopped voice chat")
            {
                snapshot.stopped = true;
                return snapshot;
            }
        }
        // agy's input starts with a horizontal rule followed by a '>' row.
        // Avoid surfacing a typed draft, the status row or the user's turn.
        if let Some(top) = lines
            .windows(2)
            .rposition(|pair| pair[0].starts_with("───") && pair[1].starts_with('>'))
        {
            snapshot.agent_caption = lines[..top]
                .iter()
                .rev()
                .copied()
                .find(|line| !line.is_empty() && !line.starts_with("● Live "))
                .filter(|line| {
                    !line.starts_with(['>', '─', '🎤']) && !line.starts_with("Stopped voice chat")
                })
                .map(str::to_owned);
        }
        snapshot
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bottom_live_row_supersedes_old_stop_and_skips_draft() {
        let row = Snapshot::parse("🎤 Stopped voice chat · 00:01\nAnswer\n\n────────\n> draft\n────────\n ● Live 00:14 · speaking · You: hello there · f6 mute · esc hang up");
        assert!(row.live && row.speaking && !row.stopped);
        assert_eq!(row.user_caption.as_deref(), Some("hello there"));
        assert_eq!(row.agent_caption.as_deref(), Some("Answer"));
        let row = Snapshot::parse(
            "● Live 00:14 · listening · f6 mute · esc hang up\nStopped voice chat · 00:15",
        );
        assert!(row.stopped);
        assert_eq!(row.user_caption, None);
        assert_eq!(
            Snapshot::parse("> this is a draft\n──────\n? for shortcuts"),
            Snapshot::default()
        );
    }
}
