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
    /// The card's thread: the rounds asked under its id, the step its timeline recorded
    /// last and the bucket it sorts into. Always sent by a server that keeps timelines, so
    /// a client can tell it from an older one, which leaves the field out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<FeedThreadSummary>,
}

/// Where a card's thread sorts in the owner's Feed, first match wins: an open question (or
/// work blocked on the owner), then an answer whose asker owes or failed its receipt, work
/// blocked on anyone else, or a card in error, then an answer being acted on or work
/// moving, then everything settled.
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

/// A card's `work` block as herdr read it: the fields of the right type, the others left
/// out. Times are RFC 3339; `eta` is display text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedWork {
    pub state: FeedWorkState,
    /// The order inside a bucket, 1 first.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<serde_json::Number>,
    /// Who or what the work waits on; `you:` (or `你:`, `owner:`) first means the owner.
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
}

/// One step of a card's history, as its timeline recorded it: by a publisher (`feed.trace`)
/// or by herdr as it took the owner's answer (`answered`; `withdrawn` when herdr then did
/// not keep it), stored an asker's receipt (`receipt`, `meta.status` `done` or `failed`) or
/// pushed its question to the owner's devices (`asked`, which may come after steps taken
/// on the card before it was pushed). A step a crash or a held lock kept from being recorded is
/// missing; what the cards and answers on disk say is in the thread's rounds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedTraceEvent {
    /// Its place among the steps the timeline recorded for the card, 1 first: the order
    /// the steps were recorded in. Absent for the step `feed.list` and `feed.trace` give.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub seq: Option<u64>,
    /// When it happened, as its writer says (RFC 3339): a publisher may give an earlier
    /// time.
    pub at: String,
    /// When the timeline recorded it: never before the step recorded before it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub recorded_at: Option<String>,
    pub kind: String,
    pub by: String,
    pub text: String,
    /// The round it names, 1 first: the one with its `answer`, else the only one with its
    /// `generation`. Absent when it names none of the thread's rounds.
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
}

/// What `feed.list` says of a card's thread, from the cards it lists: rounds, head and
/// bucket are those of its listed cards, and may differ from `feed.thread`'s, which counts
/// every card of the thread, listed or past `feed.list`'s cap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedThreadSummary {
    /// The question id the thread is kept under (a kept answer's `id` without `/<answer>`).
    pub id: String,
    /// Whether this card stands for the thread now: the live card `feed.act` answers under
    /// the id (a waiting question before the publisher's own card), or with none live, its
    /// newest answer. One card of a thread is its head; a client shows heads and folds the
    /// thread's other cards into them.
    pub head: bool,
    /// This card's round among the thread's listed cards, 1 first.
    pub round: u32,
    pub rounds: u32,
    /// The bucket of the whole thread, the same on each of its cards.
    pub bucket: FeedBucket,
    /// Since when the thread is in its bucket: its open question was written, its work was
    /// blocked, its answer went overdue or its receipt failed, its last progress or answer;
    /// else its last activity.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since: Option<String>,
    /// The newest activity of the thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub updated_at: Option<String>,
    /// The order inside a bucket, 1 first: this card's `work.priority`, or for an answer,
    /// the head's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub priority: Option<serde_json::Number>,
    /// This live card's own `work` block.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work: Option<FeedWork>,
    /// Why (part of) this card's `work` block was not taken.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_error: Option<String>,
    /// The step the thread's timeline recorded last; on the head only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<FeedTraceEvent>,
}

/// One round of a thread: a card of the thread, and what the cards and answers on disk say
/// became of its question.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedRound {
    pub round: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// The card's id as `feed.list` lists it (`<id>` or `<id>/<answer>`).
    pub card_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    pub state: FeedState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<FeedReceipt>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answered_at: Option<String>,
    /// The owner's answer: the label of the action picked, then the words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
}

/// A card's whole thread, for `feed.thread`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedThread {
    pub source: String,
    pub id: String,
    /// The card that stands for the thread now (see [`FeedThreadSummary::head`]), as
    /// `feed.list` lists it; none when only its timeline is left.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<FeedCardInfo>,
    pub bucket: FeedBucket,
    /// Every card of the thread, oldest answer first (answers given in one second in the
    /// order given) and an open question last: those `feed.list` lists under the thread's
    /// id, and those past its cap. Their numbers are the thread's own, not those of a
    /// capped listing's summaries.
    pub rounds: Vec<FeedRound>,
    /// Every step the timeline recorded, in the order it recorded them.
    pub events: Vec<FeedTraceEvent>,
    /// Lines of the timeline this herdr could not read (another format, or damaged).
    #[serde(default)]
    pub unreadable: u32,
    /// The timeline was larger than herdr reads; its later steps were left out.
    #[serde(default)]
    pub truncated: bool,
    /// Why the timeline could not be read at all; the rounds are still listed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub timeline_error: Option<String>,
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

/// Parameters for `feed.trace`: record a step on card `card` (`SOURCE/ID`), asked,
/// answered, done or with its card file gone, as long as anything of it is kept. `kind` is
/// a short lowercase word (`progress`, `merged`, `deployed`, `validated`, `failed`,
/// `blocked`, `note`, `closed`, ...); `asked`, `answered`, `withdrawn` and `receipt` are
/// herdr's own and refused. `answer` or `generation` names the round the step is about;
/// without either it is about the question `feed.act` answers under the id (a waiting one
/// first), when it has a generation. The step is history
/// only: it changes no card's state. A timeline takes at most 1 MiB of steps from
/// publishers. A `key` makes the call idempotent; keys starting with `herdr:` are herdr's
/// own and refused.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedTraceParams {
    pub card: String,
    pub kind: String,
    pub text: String,
    pub by: String,
    /// When it happened (RFC 3339), at most 5 minutes from now; now by default.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub at: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<String>,
    /// At most 16 entries: lowercase keys (`a-z`, `_`) of at most 32 bytes, values of at
    /// most 512 bytes. `pr`, `issue`, `commit`, `run_id`, `url` and `card` show as links.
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
