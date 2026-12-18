use serde::{Deserialize, Serialize};

/// One card returned by `feed.list`: `<config>/feeds/<source>/<id>.json`, a JSON
/// object a script wrote for HerdrUp's feed. `card` is the file's text, unparsed,
/// or absent with an `error` when it can't be served. `reply` is the text of the
/// owner's answer (`<id>.reply.json`, written by `feed.act`), when there is one.
///
/// A managed answer (or a legacy answer whose script removed its card) has the stable
/// id `<id>/<answer>`, where `<answer>` is the token in the reply. It cannot be
/// answered again.
///
/// One card's thread is every entry of its `source` whose `id`, up to any `/`, is the
/// card's id: the card it asks now and the answers kept for it, each with the card as the
/// owner answered it. Its history is the publisher's, in `history`; the answers, their
/// receipts and wakes are herdr's.
#[derive(Debug, Default, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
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
    /// The question this card asks or answered, for a live card with a valid
    /// `receipt_generation` and for every managed answer (whose `id` above is
    /// `<id>/<answer>`; here it is the question's own id). `feed.act` takes its
    /// `generation`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub question: Option<FeedQuestionRef>,
    /// A managed answer's token, for `feed.receipt` and `feed.recover`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// How waking the source's `on-reply` program with a managed answer went. Absent
    /// when nothing is woken: the asker reads the answer with `feed.reply`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<FeedWake>,
    /// The images herdr holds for this card's question (`feed.ask_images`), for
    /// `feed.image`, read from herdr's own folder for the question; a card's own `images`
    /// field is publisher data and is never listed. Always sent, empty when there are
    /// none, so a client can tell a server that lists them from an older one, which
    /// leaves the field out.
    #[serde(default)]
    pub images: Vec<FeedCardImage>,
    /// The steps of the card's own `history` field that can be shown, in the order its
    /// publisher listed them (at most its last 100); see [`FeedHistoryStep`]. It is the
    /// publisher's account, served as written: herdr keeps no history of its own and
    /// decides nothing from it. The card a thread asks now carries the newest history its
    /// publisher wrote; a kept answer carries the history its card had when the owner
    /// answered it. Always sent, empty when there is none, so a client can tell a server
    /// that lists it from an older one, which leaves the field out.
    #[serde(default)]
    pub history: Vec<FeedHistoryStep>,
    /// Why steps of the card's `history` field are not in `history`, when any are not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_error: Option<String>,
}

/// One step of a card's history, as its publisher wrote it in the card's optional
/// `history` list: `{"at", "kind", "text"?, "by"?, "generation"?, "re"?}`; other fields are
/// ignored. A step that doesn't fit this is left out, and `history_error` says so. The
/// publisher keeps its list short: a card larger than 256 KiB is not served at all.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedHistoryStep {
    /// When it happened, by the publisher's account: its RFC 3339 time, to the second, in
    /// UTC.
    pub at: String,
    /// What kind of step: a lowercase word of at most 32 letters, digits, `_` or `-`
    /// (`progress`, `merged`, `deployed`, `validated`, `failed`, `blocked`, `note`, ...).
    pub kind: String,
    /// What happened, for the owner; at most 2000 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Who did it, as the publisher names it; at most 64 characters, not only spaces.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// The `receipt_generation` of the question the step is about, when it says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// The owner's message (its `FeedMessage::message` token) this step answers, when it
    /// says.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub re: Option<String>,
}

/// Parameters for `feed.discuss`: the owner says something about card `id` of `source`
/// without answering it, on a card still open (a discussion) or one answered or done (a
/// follow-up). The card, its answer and its state stay as they are. `generation` is the
/// question the owner saw, when the card has one; `images` are uploads staged with
/// `feed.upload_chunk` (on this machine, never relayed), at most four PNG or JPEG images of
/// at most 5 MiB each. A refused `feed.discuss` discards its uploads.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedDiscussParams {
    pub source: String,
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<FeedImageUpload>,
}

/// Parameters for `feed.messages`: the owner's messages about card `id` of `source`,
/// oldest first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedMessagesParams {
    pub source: String,
    pub id: String,
}

/// One thing the owner said about a card with `feed.discuss`, as herdr keeps it: written
/// once, never changed, and never an answer. A publisher's reply to it is a step in its
/// card's `history` whose `re` is `message`. herdr keeps a card's messages while anything
/// of the card is kept, and at least 30 days.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedMessage {
    pub source: String,
    /// The card's own id (`id` in `feed.list`, up to any `/`).
    pub id: String,
    /// The message's token, unique to it.
    pub message: String,
    /// When the owner sent it (RFC 3339, UTC).
    pub at: String,
    pub text: String,
    /// The question the owner saw, when the card had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// Its images, for `feed.image` with `message`.
    #[serde(default)]
    pub images: Vec<FeedCardImage>,
    /// How waking the source's `on-message` program with it went; absent when the source
    /// has none (its publisher reads messages with `feed.messages`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wake: Option<FeedWake>,
}

/// One image of a card's question, as `feed.list` lists it ([`FeedCardInfo::images`]).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedCardImage {
    pub sha256: String,
    pub mime: String,
    pub size: u64,
    pub name: String,
}

/// One question, end to end: `feed.list`, `feed.act`, `feed.reply` and a card's push
/// carry it. `generation` is the card's `receipt_generation`: herdr mints it for the
/// cards it writes, and a receipt-mode publisher changes it to ask again under one id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedQuestionRef {
    pub source: String,
    pub id: String,
    pub generation: String,
}

/// Where waking a source's program stands: `on-reply` with an answer (`FeedReceipt::wake`)
/// or `on-message` with one of the owner's messages (`FeedMessage::wake`). herdr wakes it at
/// least once, then again with backoff until it exits 0 (or, for an answer, the answer has
/// a receipt), for a day. A failed answer can be woken again with `feed.recover`; a failed
/// message can't (the owner sends it again).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeedWakeStatus {
    /// Not yet woken, or the last attempt failed and herdr tries again at `next`.
    Pending,
    /// The program took it (exited 0). Not a receipt.
    Woken,
    /// herdr stopped trying (for an answer, `feed.recover` wakes it again).
    Failed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedWake {
    pub status: FeedWakeStatus,
    /// Attempts so far.
    #[serde(default)]
    pub attempts: u32,
    /// When the last attempt started.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    /// When herdr tries again, while pending.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    /// What the program printed, or why the last attempt failed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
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
/// Marks are shared by all devices. Send at most 1000 references per request (each name
/// at most 256 bytes), in several requests for more. A missing card is not an error. Kept
/// answers (`<id>/<answer>`) are always read and need no mark.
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
    /// Set by the server from a `feed.ask_images`, never read from the wire.
    #[serde(skip)]
    #[schemars(skip)]
    pub pending_images: Option<crate::api::feed::PendingImages>,
}

/// Create a question whose asker waits for the answer with `feed.reply` on the selected
/// server; nothing else hands it over.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedAskWaitParams {
    pub card: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// Set by the server from a `feed.ask_images`, never read from the wire.
    #[serde(skip)]
    #[schemars(skip)]
    pub pending_images: Option<crate::api::feed::PendingImages>,
}

/// Parameters for `feed.act` — the owner answers card `id` of `source`: one of the
/// card's `actions` by id, and/or `text` when the card takes `input`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedActParams {
    pub source: String,
    pub id: String,
    /// The `question.generation` the app showed. Refused with `feed_card_changed` when
    /// the card now has another (or none); required in a receipt-mode source.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// Wake the source's `on-reply` program with one managed answer again now, on the Feed
/// server. The asker acts once per answer token, so another wake is safe.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedRecoverParams {
    /// The original SOURCE/ID, not the display ID containing the answer token.
    pub card: String,
    pub answer: String,
}

/// Parameters for `feed.reply` — the managed answer to question `id` of `source`: to
/// `generation` when given, else to the generation live under that id, else the newest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedReplyParams {
    pub source: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
}

/// Parameters for `feed.image`: an image of the question `id` of `source`, by the sha256
/// its card lists, and where to start.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedImageParams {
    pub source: String,
    pub id: String,
    pub sha256: String,
    #[serde(default)]
    pub offset: u64,
    /// An image of this message of the card (`FeedMessage::message`), rather than of the
    /// card's question.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

/// One image for `feed.ask_images`: a `gram.upload_chunk` upload and the file's name.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedImageUpload {
    pub upload_id: String,
    #[serde(default)]
    pub name: String,
}

/// Parameters for `feed.ask_images`: `feed.ask` (or `feed.ask_wait` with `wait`) with images
/// uploaded through `gram.upload_chunk`. A method of its own, so an older server refuses it
/// rather than post a card whose images it cannot show.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedAskImagesParams {
    pub card: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default)]
    pub wait: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_pane_id: Option<String>,
    pub images: Vec<FeedImageUpload>,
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
