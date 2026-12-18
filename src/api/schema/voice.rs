//! Owner-only live calls to a local agy pane.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct VoiceCallStartParams {
    /// A local public pane id or agent name.
    pub target: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct VoiceCallStopParams {
    pub call_id: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct VoiceCallStatusParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct VoiceCallStartResult {
    pub call_id: String,
    pub pane_id: String,
    pub agent: String,
    pub port: u16,
    pub state: String,
    /// Command and arguments for a separate binary audio channel.
    pub attach: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct VoiceCallStopResult {
    pub call_id: String,
    pub state: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct VoiceCallStatusResult {
    /// Active and recently ended calls, newest start first.
    pub calls: Vec<VoiceCallInfo>,
    pub port: u16,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct VoiceCallInfo {
    pub v: u32,
    pub call_id: String,
    pub pane_id: String,
    pub agent: String,
    pub port: u16,
    pub pid: u32,
    pub state: String,
    pub attached: bool,
    pub muted: bool,
    pub started_unix_ms: u64,
    pub ended_unix_ms: Option<u64>,
    pub reason: Option<String>,
}

/// Same-install call host requests. Public pane ids change across workspace
/// moves, and a restarted agy can have the same name (or even the same pid).
#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceTarget {
    pub terminal_id: String,
    pub pin: AgyPin,
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyPin {
    pub pid: u32,
    pub start: u64,
    pub executable: String,
}

#[cfg(unix)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VoiceAction {
    Snapshot,
    Start,
    Stop,
    Mute,
    Unmute,
}

#[cfg(unix)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoicePaneParams {
    pub call_id: String,
    pub deadline_unix_ms: u64,
    pub target: VoiceTarget,
    pub action: VoiceAction,
}
