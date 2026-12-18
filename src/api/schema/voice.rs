//! Owner-only live calls to a local agy pane.
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct VoiceCallStartParams {
    /// A local pane id or agent name. The foreground agy must have an empty, readable input box.
    pub target: String,
    // Set only by the server after the host has bound its sockets.
    #[cfg(herdr_voice)]
    #[serde(skip)]
    #[schemars(skip)]
    pub(crate) ready: Option<(VoiceTarget, crate::voice::BoundCall)>,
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
    /// False if the host ended without confirming that agy left live mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_stop_confirmed: Option<bool>,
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
    /// The call host sends silence to the microphone while locally muted.
    pub muted: bool,
    pub started_unix_ms: u64,
    pub ended_unix_ms: Option<u64>,
    pub reason: Option<String>,
    /// False if the host ended without confirming that agy left live mode.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agy_stop_confirmed: Option<bool>,
}

/// Same-install call host requests. Public pane ids change across workspace
/// moves, and a restarted agy can have the same name (or even the same pid).
#[cfg(herdr_voice)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceTarget {
    pub terminal_id: String,
    pub pin: AgyPin,
}

#[cfg(herdr_voice)]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgyPin {
    pub pid: u32,
    pub start: u64,
    pub executable: String,
}
