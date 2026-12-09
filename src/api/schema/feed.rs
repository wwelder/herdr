use serde::{Deserialize, Serialize};

/// One card returned by `feed.list`: `<config>/feeds/<source>/<id>.json`, a JSON
/// object a script wrote for HerdrUp's feed. `card` is the file's text, unparsed,
/// or absent with an `error` when it can't be served. `reply` is the text of the
/// owner's answer (`<id>.reply.json`, written by `feed.act`), when there is one.
///
/// A managed answer (or a legacy answer whose script removed its card) has the stable
/// id `<id>/<answer>`, where `<answer>` is the token in the reply. It cannot be
/// answered again.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedCardInfo {
    pub source: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// Whether the owner has dealt with the card on any device: marked read with
    /// `feed.mark`, or answered. Always sent, so a client can tell a server that keeps
    /// read marks from an older one, which leaves the field out.
    #[serde(default)]
    pub read: bool,
    #[serde(default)]
    pub state: FeedState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<FeedReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery_error: Option<String>,
}

/// Lifecycle independent of the owner's read mark. Only Unanswered counts as pending.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FeedState {
    Unanswered,
    AnsweredWaiting,
    Overdue,
    Failed,
    Done,
    Expired,
    LegacyAnswered,
    #[default]
    Informational,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeedReceiptStatus {
    Done,
    Failed,
}

/// What the asker did with the owner's answer, not an acknowledgement of receipt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedReceipt {
    pub status: FeedReceiptStatus,
    pub text: String,
    pub at: String,
    pub by: String,
}

/// One card, by its `source` folder and `id`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedCardRef {
    pub source: String,
    pub id: String,
}

/// Parameters for `feed.mark` — the owner has read `cards`, or with `read: false` has not.
/// Marks are shared by all devices. Send at most 1000 live references per request and
/// respect the transport frame limit. A missing card is not an error. Kept answers
/// (`<id>/<answer>`) are always read and need no mark.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedMarkParams {
    pub cards: Vec<FeedCardRef>,
    pub read: bool,
}

/// Parameters for `feed.ask` — an agent asks the owner something: `card` is a feed card
/// (`title`, `body`, `actions` and/or `input`, ...) that herdr writes as
/// `<source>/<id>.json` (`source` defaults to `agents`); like every new card, it is pushed
/// to the owner's phone (Time Sensitive with `"urgent": true`). The owner's answer is typed back into the asking pane
/// (`caller_pane_id`) as a prompt.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedAskParams {
    pub card: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_pane_id: Option<String>,
    /// Set by the server, never the client: the calling process and its ancestors. The
    /// answer goes back to `caller_pane_id` only if that pane's process is among them,
    /// since an agent harness can run commands with another pane's environment.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub caller_pids: Vec<u32>,
}

/// Create a question with the selected server as the only answer delivery route.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedAskWaitParams {
    pub card: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

/// Parameters for `feed.act` — the owner answers card `id` of `source`: one of the
/// card's `actions` by id, and/or `text` when the card takes `input`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedActParams {
    pub source: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Apply a receipt to the exact managed answer, on the Feed server.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedReceiptParams {
    /// The original SOURCE/ID, not the display ID containing the answer token.
    pub card: String,
    pub answer: String,
    pub status: FeedReceiptStatus,
    pub text: String,
    pub by: String,
}
