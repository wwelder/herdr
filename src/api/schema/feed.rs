use serde::{Deserialize, Serialize};

/// One card returned by `feed.list`: `<config>/feeds/<source>/<id>.json`, a JSON
/// object a script wrote for HerdrUp's feed. `card` is the file's text, unparsed,
/// or absent with an `error` when it can't be served. `reply` is the text of the
/// owner's answer (`<id>.reply.json`, written by `feed.act`), when there is one.
///
/// A managed answer (or a legacy answer whose script removed its card) has the stable
/// id `<id>/<answer>`, where `<answer>` is the token in the reply. It cannot be
/// answered again.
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
    /// The card's thread: the rounds asked under its id, the steps recorded on it and the
    /// bucket it sorts into. Always sent by a server that keeps threads, so a client can
    /// tell it from an older one, which leaves the field out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<FeedThreadSummary>,
}

/// Where a card's thread sorts in the owner's Feed, first match wins: an open question
/// (or work blocked on the owner), then work blocked on someone or something else (or an
/// answer whose asker owes a receipt), then work moving, then everything settled.
#[derive(
    Debug, Default, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum FeedBucket {
    NeedsYou,
    Blocked,
    Moving,
    #[default]
    Settled,
}

/// The publisher's claim about the work a card stands for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeedWorkState {
    Moving,
    Blocked,
    Done,
}

/// A card's `work` block as herdr read it: the fields of the right type, the others
/// dropped. Times are RFC 3339; `eta` is display text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedWork {
    pub state: FeedWorkState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_on: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_since: Option<String>,
    /// A scheduled wait: blocked until then.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub until: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verified_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub eta: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivered_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_at: Option<String>,
    /// The owner order (`feed.order`) this `priority` already reflects.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub order_at: Option<String>,
}

/// One step on a card's timeline: recorded with `feed.trace` (or by herdr when a round was
/// asked), or derived from what herdr keeps (`derived`: the owner's answers and receipts).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedTraceEvent {
    /// The line in the card's trace; absent on a derived step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    pub at: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    pub kind: String,
    pub by: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub round: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub meta: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
    #[serde(default)]
    pub derived: bool,
}

/// What `feed.list` says of a card's thread.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedThreadSummary {
    /// The question id the thread is kept under (a kept answer's `id` without `/<answer>`).
    pub id: String,
    /// Whether this card stands for the thread now: its live card, or with none, its
    /// newest round. A client shows heads and folds the other rounds into them.
    pub head: bool,
    /// This card's round, 1 first; 0 when it asks nothing and answered nothing.
    pub round: u32,
    pub rounds: u32,
    /// Steps recorded on the thread (derived ones not counted).
    pub events: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// The newest recorded step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<FeedTraceEvent>,
    /// A `closed` step came after the newest round.
    #[serde(default)]
    pub closed: bool,
    pub bucket: FeedBucket,
    /// Since when the thread is in its bucket: asked, blocked, last progress or last
    /// activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// The order inside buckets 1-3, 1 first: the work's priority, or the owner's newer
    /// order.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<serde_json::Number>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<FeedWork>,
    /// Why (part of) the card's `work` block was not taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_error: Option<String>,
}

/// One round of a thread: a question asked under the card's id and what became of it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedRound {
    pub round: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// The card's id as `feed.list` lists it (`<id>` or `<id>/<answer>`).
    pub card_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub card: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    pub state: FeedState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<FeedReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub asked_at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<String>,
}

/// A card's whole thread, for `feed.thread`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedThread {
    pub source: String,
    pub id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<FeedCardInfo>,
    pub bucket: FeedBucket,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<FeedWork>,
    pub rounds: Vec<FeedRound>,
    /// The owner's follow-ups (`feed.followup`), oldest first, each with its receipt;
    /// `round` numbers them from 1.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub followups: Vec<FeedRound>,
    /// Every step, recorded and derived (`followup` among them), oldest first.
    pub events: Vec<FeedTraceEvent>,
    /// Trace lines this herdr could not read (another format, or damaged); kept as they are.
    #[serde(default)]
    pub unreadable: u32,
    /// Older rounds or steps were left out.
    #[serde(default)]
    pub truncated: bool,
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

/// Where waking `on-reply` with an answer stands. herdr wakes it at least once: again,
/// with backoff, until it exits 0 or the answer has a receipt, for a day after the
/// answer; `feed.recover` wakes it again after that.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeedWakeStatus {
    /// Not yet woken, or the last attempt failed and herdr tries again at `next`.
    Pending,
    /// `on-reply` took the answer (exited 0). Not a receipt.
    Woken,
    /// herdr stopped trying; `feed.recover` wakes it again.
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
    /// What `on-reply` printed, or why the last attempt failed.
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

/// Parameters for `feed.trace`: record a step on card `card` (`SOURCE/ID`), asked, answered,
/// done or with its card file gone. `kind` is a short lowercase word (`progress`, `merged`,
/// `deployed`, `validated`, `failed`, `blocked`, `note`, `reopened`, `closed`, ...); `asked`,
/// `answered` and `receipt` are herdr's own. The step belongs to the round of `answer`, else
/// of `generation`, else the newest. A `key` makes the call idempotent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedTraceParams {
    pub card: String,
    pub kind: String,
    pub text: String,
    pub by: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    #[serde(default, skip_serializing_if = "std::collections::BTreeMap::is_empty")]
    pub meta: std::collections::BTreeMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub key: Option<String>,
}

/// Parameters for `feed.thread`: card `id` of `source` (a kept answer's `<id>/<answer>` is
/// taken as its question's id).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedThreadParams {
    pub source: String,
    pub id: String,
}

/// Parameters for `feed.reopen`: ask the owner again under the id of a question herdr asked
/// in its own folder (`feed.ask_wait`, an earlier `feed.reopen`), keeping its earlier
/// rounds and steps. The new round is answered as `feed.ask_wait`'s is: read it with
/// `feed.reply` under the returned generation. Refused while a card stands under the id in
/// the source folder (its publisher's, or a `feed.ask` card, answered once).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedReopenParams {
    pub source: String,
    pub id: String,
    pub card: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
    /// Why it is asked again, recorded as the `reopened` step.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub why: Option<String>,
}

/// Parameters for `feed.followup`: the owner's message on a card's thread, at any time
/// (open, answered, moving, blocked or settled), as often as they like. Saved as an answer
/// of its own under a new generation, with a receipt as any answer has.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedFollowupParams {
    pub source: String,
    /// The thread: a card's id (`<id>/<answer>` names the same thread).
    pub id: String,
    /// The owner's words, at most 8 KiB.
    pub text: String,
    /// The generation of the question the owner was looking at, if any: recorded as what
    /// the follow-up follows.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
}

/// Parameters for `feed.post`: write a card that asks nothing (no push), such as the card
/// of a piece of work with its `work` block, or update one herdr wrote under `id`. An
/// update keeps the question the card asks.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedPostParams {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,
    pub card: serde_json::Value,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub by: Option<String>,
}

/// Parameters for `feed.order`: the order the owner wants `source`'s cards in, top first.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedOrderParams {
    pub source: String,
    pub order: Vec<String>,
}
