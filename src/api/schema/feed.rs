use serde::{Deserialize, Serialize};

/// One card returned by `feed.list`: `<config>/feeds/<source>/<id>.json`, a JSON
/// object a script wrote for HerdrUp's feed. `card` is the file's text, unparsed,
/// or absent with an `error` when it can't be served. `reply` is the text of the
/// owner's answer (`<id>.reply.json`, written by `feed.act`), when there is one. Every reply
/// herdr writes carries `revision`, the `revision` of the card it answers.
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
    /// answered it, except an answer in receipt mode whose card its publisher still keeps
    /// under the generation answered, which carries that card's newest history. Always sent, empty when there is none, so a client can tell a server
    /// that lists it from an older one, which leaves the field out.
    #[serde(default)]
    pub history: Vec<FeedHistoryStep>,
    /// Why steps of the card's `history` field are not in `history`, when any are not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub history_error: Option<String>,
    /// The SHA-256 of `card`, as 64 lowercase hex digits, whenever `card` is sent: which
    /// version of the card this is. `feed.act_shown` takes it, so the owner answers only the
    /// card they were shown. Absent from an older server.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// Parameters for `feed.list_since`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedListSinceParams {
    /// The `revision` of the last `feed_list_since` answer the client has put together. Left
    /// out, or one this server does not know, every card is sent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revision: Option<String>,
}

/// Parameters for `feed.older`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedOlderParams {
    /// The `before` of the page before this one. Left out for the first page.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub before: Option<String>,
}

/// A card that is no longer listed, by the `source` and `id` it was listed with.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedCardKey {
    pub source: String,
    pub id: String,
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
/// follow-up). The card, its answer and its state stay as they are: herdr records no answer
/// and never runs `on-reply` for it. Once it is kept, herdr wakes the source's `on-message`
/// program, if it keeps one, on a thread of its own (the reply does not wait for it), with
/// one line of JSON on stdin: `source`, `card`, `message`, `at`, `text`, `generation` (or
/// `null`), and when herdr wrote the card for a pane `target_pane` and `target_session`, and
/// `images` when there are some. Exit 75 wakes it again after 20 s, 1, 2, 5 and 10 minutes;
/// any other failure, or a run longer than 120 s (stopped with the processes it started), is
/// logged and not tried again.
/// `id` is the card's id as `feed.list` lists it, up to any `/`: herdr must know the card (its
/// file, its waiting question, an answer herdr kept for it, or the card as herdr kept it with
/// an answer), or it is `feed_card_not_found`. It may also be the token of a request herdr keeps
/// (`feed.create`), with the source it was sent to: the message keeps that `id`, and is served
/// with the request while it waits and with the card published for it after. `text` is at most 4000 characters; `generation` is the question the
/// owner saw, when the card has one. A card keeps its newest 200 messages: the 201st takes
/// the oldest's place, and one sent with the clock behind 200 newer ones is refused
/// (`feed_write_failed`), as is one whose store is busy for more than a few seconds. herdr
/// keeps messages in its own state folder, never a source's.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedDiscussParams {
    pub source: String,
    pub id: String,
    pub text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// Images the owner sends with it: at most 4 uploads made with `feed.upload_chunk`, each a
    /// whole PNG or JPEG of at most 5 MiB. herdr keeps them in its own state folder before the
    /// record that names them is written, and as long as a record names them; the uploads go
    /// once it is done, and stay staged when it is refused, to be sent again. A client has an
    /// upload only from a server that answered `feed.upload_chunk`, which an older server
    /// refuses, so an older server never gets images it would ignore. What was kept is in the
    /// result, should the server change between the upload and the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<FeedImageUpload>>,
}

/// Parameters for `feed.messages`: the owner's messages about card `id` of `source`,
/// oldest first, with those about the request its file says it was published for; or about
/// request `id` alone. A source whose messages can't be read, or are busy for more than a few
/// seconds, is `feed_read_failed`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedMessagesParams {
    pub source: String,
    pub id: String,
}

/// One thing the owner said about a card with `feed.discuss`, as herdr keeps it: written
/// once, never changed, and never an answer. herdr wakes the source's `on-message` with it
/// (see `feed.discuss`); a publisher reads it with `feed.messages` (or `feed.list`) and
/// replies with a step in its card's `history` whose `re` is `message`. A card's messages are those sent in the last 90 days, and of those
/// its newest 200; herdr serves no others and removes them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedMessage {
    pub source: String,
    /// The card's own id (`id` in `feed.list`, up to any `/`), or the token of the request the
    /// owner said it about.
    pub id: String,
    /// The message's token, unique to it.
    pub message: String,
    /// When the owner sent it (RFC 3339, UTC).
    pub at: String,
    pub text: String,
    /// The question the owner saw, when the card had one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    /// The images the owner sent with it, for `feed.image` with `token` the message's token;
    /// absent when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<FeedCardImage>,
}

/// Parameters for `feed.create` ("+ New Card"): the owner asks source `source` to take
/// something on, the way one opens a ticket. herdr keeps the request once, in its own state
/// folder, never a source's, and runs and wakes nothing: the source learns of it from
/// `feed.requests` (or `feed.list`, or a `feed.changed` event) and takes it on by publishing a
/// card of its own whose `from` is `owner/<request>`. `source` must be a source this machine's
/// Feed has, or it is `feed_source_not_found`; `title` is required, at most 200 characters, and
/// `body` at most 4000. herdr keeps the newest 200 requests sent in the last 90 days: one sent
/// with the clock behind 200 newer ones is refused (`feed_write_failed`), as is one whose store
/// is busy for more than a few seconds.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedCreateParams {
    pub source: String,
    pub title: String,
    #[serde(default)]
    pub body: String,
    /// Images the owner sends with it: at most 4 uploads made with `feed.upload_chunk`, each a
    /// whole PNG or JPEG of at most 5 MiB. herdr keeps them in its own state folder before the
    /// record that names them is written, and as long as a record names them; the uploads go
    /// once it is done, and stay staged when it is refused, to be sent again. A client has an
    /// upload only from a server that answered `feed.upload_chunk`, which an older server
    /// refuses, so an older server never gets images it would ignore. What was kept is in the
    /// result, should the server change between the upload and the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<FeedImageUpload>>,
}

/// One request the owner opened with `feed.create`, as herdr keeps it: written once and never
/// changed. Its reference is `owner/<request>`, which the card a source publishes for it
/// carries as its `from`; herdr serves that card as it serves any other, and `feed.list` leaves
/// the request out while such a card is on disk.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedRequest {
    /// The request's token, unique to it.
    pub request: String,
    /// The source asked to take it on.
    pub source: String,
    pub title: String,
    /// Empty when the owner wrote only a title.
    #[serde(default)]
    pub body: String,
    /// When the owner sent it (RFC 3339, UTC).
    pub at: String,
    /// The images the owner sent with it, for `feed.image` with `source` the request's source
    /// and both `id` and `token` the request's token; absent when there are none.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub images: Vec<FeedCardImage>,
}

/// Parameters for `feed.order`: the owner's order of the cards of source `source`, top first,
/// as they dragged them, which replaces the order the source had. A source reads it
/// (`feed.orders`, `feed.list`) and applies it to what it publishes; herdr decides nothing
/// from it. `order` lists at most 1000 card ids, each once, as `feed.list` lists the
/// source's own cards (an answer's `<id>/<answer>` is no card id); ids of cards not on disk are
/// kept as listed. An order whose record would be larger than 256 KiB is refused
/// (`invalid_params`). `source` must be a source this machine's Feed has, or it is
/// `feed_source_not_found`. The same order as the one there keeps it as it is, `order_at` and
/// all, whatever `base_order_at` or `shown_none` says, so a request resent after its answer was
/// lost succeeds.
/// Otherwise, with `base_order_at`, the `order_at` of the order the owner was shown exactly as
/// it was served, the order is set only over that one: an order set since (on another device,
/// say) is `feed_order_changed`, and so is any order at all when the source had none and this
/// is given. With `shown_none`, sent when the owner was shown no order for the source, it is
/// set only while there still is none: an order another device set first is
/// `feed_order_changed`. Without either, the newest order sent wins; with both, it is
/// `invalid_params`. herdr keeps orders in its own state folder, never a source's, until the
/// owner sets another.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedOrderParams {
    pub source: String,
    pub order: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base_order_at: Option<String>,
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub shown_none: bool,
}

/// A source's order as herdr keeps it (`feed.order`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedOrder {
    pub source: String,
    /// Card ids, top first.
    pub order: Vec<String>,
    /// When herdr set it (RFC 3339, UTC, to the second), by herdr's clock, never a client's:
    /// later than the order it replaced, when herdr could read that one (a record it can't
    /// read, a newer herdr's say, is replaced as if there were none). A source compares it with
    /// the `order_at` it last
    /// applied to tell a newer order; a client sends it back, as served, as `base_order_at`.
    pub order_at: String,
}

/// What a `feed.changed` event says changed. A client refreshes what it shows on any of them,
/// and on a kind it does not know. What herdr writes itself is said as it writes it, with the
/// card's `id`; what its watcher sees on disk is said by the folder it changed, mostly
/// without one. What time alone changes (a question expiring, an answer overdue, a card aging
/// out) is not said, nor a file of herdr's own rewritten in place by someone else: a client
/// still refreshes now and then while it shows the Feed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FeedChangeKind {
    /// A card's file was written, rewritten or removed, by its publisher or by herdr.
    Card,
    /// The owner answered a card (`feed.act`).
    Answer,
    /// The owner said something about a card (`feed.discuss`); without `id`, the source's
    /// messages changed on disk.
    Message,
    /// An answer's receipt was recorded, or its source woken again (`feed.receipt`,
    /// `feed.recover`).
    Receipt,
    /// The owner marked cards read (`feed.mark`).
    Read,
    /// The owner opened a request (`feed.create`), with `id` the request's token as a card's
    /// `from` names it (`owner/<request>`); without `id`, the requests changed on disk. Its
    /// `source` is always `owner`, which here names the owner's requests, never a source.
    Request,
    /// What herdr keeps in the source's folder changed on disk: its answers, receipts, read
    /// marks or question images, or the source's receipt-mode marker, whether this server,
    /// another sharing the Feed, or herdr's upkeep wrote them.
    State,
    /// Anything in the Feed may have changed: refresh all of it. `source` is `*` and there is
    /// no `id`. Said once a server starts watching the Feed, and in place of more changes
    /// than one look names.
    All,
    /// The owner's order of the source's cards changed (`feed.order`), on this server or, on
    /// disk, another sharing the Feed.
    Order,
    /// A kind this build does not know, from a newer server: refresh everything.
    #[serde(other)]
    Unknown,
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
/// card's `actions` by id, `text` in their own words, `images`, or an action with either. Any
/// card that asks something (`actions` or `input`) takes all of them, `input` or not; one that
/// asks nothing takes no answer. The reply herdr writes carries `revision`, the SHA-256 of the card as it was answered: every delivery of it
/// (`reply` in `feed.list`, `feed.reply`, `<id>.reply.json`, `on-reply`'s stdin) says which
/// card it answers, and a source that rewrote the card since compares it with the one it has.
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
    /// Images the owner answers with. The reply (`reply` in `feed.list`, what `on-reply` and
    /// `feed.reply` get) lists them as `images: [{sha256, mime, size, name, path}]`, `path`
    /// where herdr keeps each on this machine; `feed.image` serves them with `token` the
    /// answer's and `id` the card's (or the answer's `<id>/<answer>`). They need no action or
    /// text beside them. At most 4 uploads made with `feed.upload_chunk`, each a
    /// whole PNG or JPEG of at most 5 MiB. herdr keeps them in its own state folder before the
    /// record that names them is written, and as long as a record names them; the uploads go
    /// once it is done, and stay staged when it is refused, to be sent again. A client has an
    /// upload only from a server that answered `feed.upload_chunk`, which an older server
    /// refuses, so an older server never gets images it would ignore. What was kept is in the
    /// result, should the server change between the upload and the action.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<FeedImageUpload>>,
}

/// Parameters for `feed.act_shown`: `feed.act`, answering only the card the owner was shown,
/// `revision` as `feed.list` served it. herdr reads the card and refuses with
/// `feed_card_changed`, before anything is written, when it is another revision; it compares
/// the card's bytes again under its lock as it records the answer, so the answer it keeps is
/// to that revision. Each delivery says so: the reply's `revision` is the revision answered
/// (`feed.reply`, `reply` in `feed.list`, `on-reply`'s stdin), `feed.list` serves the card
/// as answered beside it (`<id>/<answer>`), and `on-reply` gets a copy of it. A source that
/// rewrote the card since compares the reply's `revision` with the card it has. Any rewrite
/// counts, one that leaves the question as it was too (a priority renumbered, a history step
/// added): a client that is refused lists the Feed again, shows the card as it is now, and may
/// answer again with the new revision when what it showed did not change.
///
/// Only an answer herdr records under its lock can be held to a revision: a card of a
/// receipt-mode source that was posted with receipts, or a question an agent is waiting on
/// (`feed ask --wait`). Every other card is `feed_card_unguarded`, before anything is written:
/// one answered with a reply file beside its publisher's own file, which the publisher can
/// rewrite while the reply is handed on, and a question `feed.ask` posted without waiting
/// (`receipt_mode: false`). herdr checks in that order: the revision first
/// (`feed_card_changed`), then whether the card can be held (`feed_card_unguarded`), then the
/// generation. So `feed_card_unguarded` comes only while the card is the revision sent, and a
/// client answers the card it showed with `feed.act`. A method of its own, so an older server
/// refuses it rather than answer without the check.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedActShownParams {
    pub source: String,
    pub id: String,
    pub revision: String,
    /// The question's generation the app showed, as `feed.act`'s: every card this answers has
    /// one, and a card that now has another is `feed_card_changed`.
    pub generation: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub action: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// As `feed.act`'s.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub images: Option<Vec<FeedImageUpload>>,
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
    /// For an image the owner sent: the answer's, message's or request's token it came with.
    /// Without it, an image of the question `id` as before.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// Parameters for `feed.upload_chunk`: one chunk of an image the owner is uploading, to send
/// with `feed.act`, `feed.discuss` or `feed.create`. As `gram.upload_chunk`: `upload_id` (a
/// plain name of `[A-Za-z0-9._-]`, at most 128 bytes) groups the chunks of one image; `offset`
/// is the size staged so far, so a chunk dropped or sent out of order is refused, and
/// `offset: 0` starts the upload again; a chunk resent exactly as it was committed is taken
/// once, so a new image takes a new `upload_id`. A chunk is at most 512 KiB, an image at most
/// 5 MiB, and all staged at most 64 MiB. An upload left for an hour is removed. herdr stages
/// it in its own state folder.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedUploadChunkParams {
    pub upload_id: String,
    pub offset: u64,
    pub data_base64: String,
}

/// Parameters for `feed.upload_discard`: drop an upload that will not be sent.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct FeedUploadDiscardParams {
    pub upload_id: String,
}

/// One image an upload names, and the file's name: for `feed.ask_images` a
/// `gram.upload_chunk` upload; for the owner's images (`feed.act`, `feed.act_shown`,
/// `feed.discuss`, `feed.create`) a `feed.upload_chunk` upload. The two are staged apart: an
/// upload of one is no upload of the other.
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
