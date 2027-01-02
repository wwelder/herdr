use serde::{Deserialize, Serialize};

use super::agents::{AgentAnswerStatus, AgentInfo, AgentPromptDelivery};
use super::common::{ClientWindowTitleReason, NotificationShowReason, NotificationsStatusState};
use super::events::EventEnvelope;
use super::feed::{
    FeedCardImage, FeedCardInfo, FeedCardKey, FeedMessage, FeedOrder, FeedReceipt, FeedRequest,
    FeedWake,
};
use super::gram::GramMessageInfo;
use super::integrations::{
    IntegrationInstallResult, IntegrationTarget, IntegrationUninstallResult,
};
use super::panes::{
    LayoutDescription, PaneEdgesResult, PaneFocusDirectionResult, PaneInfo, PaneLayoutSnapshot,
    PaneMoveResult, PaneNeighborResult, PaneProcessInfo, PaneReadResult, PaneResizeResult,
    PaneSwapResult, PaneTextPoint, PaneTextRange, PaneTurnsResult, PaneZoomResult,
};
use super::plugins::{
    InstalledPluginInfo, PluginActionInfo, PluginCommandLogInfo, PluginInvocationContext,
    PluginPaneInfo,
};
use super::server::ServerCapabilities;
use super::session::SessionSnapshot;
use super::tabs::TabInfo;
use super::topics::{AgentTopicInfo, AgentTopicSendMode, AgentTopicSuggestionInfo};
use super::transcript::{
    AskFormAnswer, PendingAsk, TranscriptEntry, TranscriptModel, TranscriptPlanItem,
    TranscriptRecap, TranscriptSubagent, TranscriptView, TranscriptWorking,
};
use super::update::{
    UpdateAttempt, UpdateLatestBuild, UpdateMode, UpdateModeReason, UpdateRunningBuild,
};
use super::workspaces::WorkspaceInfo;
use super::worktrees::{WorktreeInfo, WorktreeSourceInfo};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct SuccessResponse {
    pub id: String,
    pub result: ResponseResult,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct ErrorResponse {
    pub id: String,
    pub error: ErrorBody,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[schemars(transform = describe_error_data)]
pub struct ErrorBody {
    pub code: String,
    pub message: String,
}

// Method-specific error data is additive. Existing clients can still parse
// every error with just the common code and message.
fn describe_error_data(schema: &mut schemars::Schema) {
    if let Some(properties) = schema.get_mut("properties") {
        properties["data"] = serde_json::json!({
            "type": "object",
            "description": "For voice_busy, the active call and pane if already published by the host.",
            "properties": {
                "active_call_id": {"type": ["string", "null"]},
                "active_pane_id": {"type": ["string", "null"]}
            }
        });
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ResponseResult {
    Pong {
        version: String,
        protocol: u32,
        #[serde(default)]
        capabilities: Option<ServerCapabilities>,
    },
    SessionSnapshot {
        snapshot: Box<SessionSnapshot>,
    },
    WorkspaceInfo {
        workspace: WorkspaceInfo,
    },
    WorkspaceCreated {
        workspace: WorkspaceInfo,
        tab: TabInfo,
        root_pane: PaneInfo,
    },
    WorkspaceList {
        workspaces: Vec<WorkspaceInfo>,
    },
    WorktreeList {
        source: WorktreeSourceInfo,
        worktrees: Vec<WorktreeInfo>,
    },
    WorktreeCreated {
        workspace: WorkspaceInfo,
        tab: TabInfo,
        root_pane: PaneInfo,
        worktree: WorktreeInfo,
    },
    WorktreeOpened {
        workspace: WorkspaceInfo,
        tab: TabInfo,
        root_pane: PaneInfo,
        worktree: WorktreeInfo,
        already_open: bool,
    },
    WorktreeRemoved {
        workspace_id: String,
        path: String,
        forced: bool,
    },
    TabInfo {
        tab: TabInfo,
    },
    TabCreated {
        tab: TabInfo,
        root_pane: PaneInfo,
    },
    TabList {
        tabs: Vec<TabInfo>,
    },
    AgentInfo {
        agent: AgentInfo,
    },
    AgentStarted {
        agent: AgentInfo,
        argv: Vec<String>,
    },
    AgentPrompted {
        agent: AgentInfo,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        delivery: Option<AgentPromptDelivery>,
    },
    AgentAnswer {
        status: AgentAnswerStatus,
    },
    /// `agent.answer_form`: `answered` once the tool result matched the
    /// typed answers; `answers` is the result's `details.answers` (empty when
    /// no result arrived in time).
    AskFormAnswered {
        status: AgentAnswerStatus,
        answers: Vec<AskFormAnswer>,
    },
    /// `agent.dismiss_ask`: the ask's tool result reads cancelled.
    AskDismissed {
        dismissed: bool,
    },
    /// `agent.avatar.set`: the agent's picture now, `null` once cleared.
    AgentAvatarSet {
        avatar: Option<super::agents::AgentAvatar>,
    },
    /// `agent.avatar.get`: the image bytes, base64, and their type.
    AgentAvatarImage {
        mime: String,
        data_base64: String,
    },
    /// `agent.groups.get`/`agent.groups.set`: the owner's folders and stars.
    AgentGroups {
        revision: u64,
        folders: Vec<super::agents::AgentGroupFolder>,
        stars: Vec<String>,
    },
    AgentList {
        agents: Vec<AgentInfo>,
        /// Install-stable identity of the daemon that produced this response.
        /// Older peers omit it. It is a pinning value, not an authenticator.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_machine_id: Option<String>,
        /// Opaque identity of the daemon process that produced this response.
        /// Changes on restart and fences replies from an earlier remote boot.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_boot_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_version: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_protocol: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        origin_capabilities: Option<ServerCapabilities>,
    },
    MachineStatus {
        machines: std::collections::BTreeMap<String, super::CoordinatorMachineStatus>,
    },
    AccountsList {
        accounts: Vec<super::accounts::AccountInfo>,
        /// The machine's APM as its Live Activity shows it: this host plus what other
        /// machines reported. None when no server measured it in the last minute.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        apm: Option<f64>,
    },
    AgentKinds {
        kinds: Vec<AgentKindInfo>,
    },
    DirList {
        path: String,
        entries: Vec<DirEntryInfo>,
    },
    FeedList {
        cards: Vec<FeedCardInfo>,
        /// The owner's messages about the listed cards (`feed.discuss`), the requests they were
        /// published for and the listed `requests`, each one's newest 20, oldest first; `feed.messages` serves all a card keeps. Sent, empty or not, by a
        /// server that keeps them: a client offers `feed.discuss` only then. Absent from an
        /// older server, which keeps none.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages: Option<Vec<FeedMessage>>,
        /// Why the messages of some listed cards are not in `messages`, when a source's
        /// messages can't be read or are busy past the listing's few seconds of waiting;
        /// absent when all are listed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages_error: Option<String>,
        /// The requests the owner opened (`feed.create`) that no card on disk was published for
        /// (its `from` is `owner/<request>`), whether or not that card is in `cards`: the newest
        /// 50, newest first. `feed.requests` serves all kept. Sent, empty or not, by a server that keeps them,
        /// which also serves `feed.create`, `feed.requests` and the `feed.changed`
        /// subscription: a client offers them only then. Absent from an older server.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requests: Option<Vec<FeedRequest>>,
        /// Why `requests` is empty, when they can't be read or are busy past the listing's
        /// few seconds of waiting; absent when they are listed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requests_error: Option<String>,
        /// The owner's orders of the sources' cards (`feed.order`), one per source that has
        /// one, by source. Sent, empty or not, by a server that keeps them, which also serves
        /// `feed.order` and `feed.orders`: a client offers reordering only then. Absent from an
        /// older server.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orders: Option<Vec<FeedOrder>>,
        /// Why `orders` is empty, when they can't be read or are busy past the listing's few
        /// seconds of waiting; absent when they are listed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orders_error: Option<String>,
    },
    /// `feed.older`: cards `feed.list` leaves out, past its newest or answered long ago, newest
    /// first. An older server does not know the method (`invalid_request`).
    FeedOlder {
        /// As in `feed.list_since`.
        cards: Vec<FeedCardInfo>,
        /// For the next page; absent when this is the last.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        before: Option<String>,
        /// Those about these cards.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages: Option<Vec<FeedMessage>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages_error: Option<String>,
    },
    /// `feed.list_since`: `feed.list` for a client that keeps the cards. It drops
    /// every card it has under a `source` and `id` in `gone` or `cards`, adds `cards`, and then
    /// has the listing named `revision`.
    /// An older server does not know the method (`invalid_request`): read `feed.list` there.
    FeedListSince {
        /// The cards listed now. Equal for equal cards, also after the server restarts.
        revision: String,
        /// The revision the client named, when `cards` are those that changed since it.
        /// Absent when `cards` are all there are: the client keeps no other.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        since: Option<String>,
        /// As in `feed.list`, except that `card` leaves out its own `history` field, listed
        /// as `history` beside it. A card's `revision` is still that of the card as written.
        cards: Vec<FeedCardInfo>,
        gone: Vec<FeedCardKey>,
        /// This and the following are whole in every answer, as in `feed.list`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages: Option<Vec<FeedMessage>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        messages_error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requests: Option<Vec<FeedRequest>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        requests_error: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orders: Option<Vec<FeedOrder>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        orders_error: Option<String>,
    },
    /// `feed.create`: the request as kept.
    FeedCreated {
        request: FeedRequest,
    },
    /// `feed.requests`: every request kept, newest first, taken on by a card or not.
    FeedRequests {
        requests: Vec<FeedRequest>,
    },
    /// `feed.order`: the source's order as kept, with the `order_at` herdr set it at.
    FeedOrdered {
        source: String,
        order: Vec<String>,
        order_at: String,
    },
    /// `feed.orders`: every order kept, by source.
    FeedOrders {
        orders: Vec<FeedOrder>,
    },
    /// `feed.upload_chunk`: the bytes staged for the upload now.
    FeedUploaded {
        upload_id: String,
        size: u64,
    },
    /// `feed.upload_discard`: whether there was such an upload.
    FeedUploadDiscarded {
        upload_id: String,
        discarded: bool,
    },
    /// `feed.discuss`: the message as kept.
    FeedDiscussed {
        message: FeedMessage,
    },
    FeedMessages {
        messages: Vec<FeedMessage>,
    },
    FeedAct {
        /// What the source's `on-reply` handler printed, trimmed, if it ran.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
        /// The owner's images kept with the answer, as its reply lists them; absent when none
        /// were. A client that sent `images` and gets none back was answered by a server that
        /// keeps no images (an older one): the answer stands, without them.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        images: Vec<FeedCardImage>,
    },
    FeedAsked {
        source: String,
        id: String,
    },
    FeedMarked {},
    FeedPending {
        pending: usize,
    },
    FeedReply {
        reply: Option<serde_json::Value>,
    },
    /// One chunk of a Feed card's image; `size` is the whole image's.
    FeedImage {
        sha256: String,
        mime: String,
        size: u64,
        offset: u64,
        data_base64: String,
    },
    FeedReceipt {
        card: String,
        answer: String,
        receipt: FeedReceipt,
    },
    FeedRecovered {
        card: String,
        answer: String,
        wake: FeedWake,
        /// What `on-reply` printed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        output: Option<String>,
    },
    AgentView {
        active: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        source: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
    PaneInfo {
        pane: PaneInfo,
    },
    PaneList {
        panes: Vec<PaneInfo>,
    },
    PaneCurrent {
        pane: PaneInfo,
    },
    PaneTurns {
        turns: PaneTurnsResult,
    },
    PaneSwap {
        swap: PaneSwapResult,
    },
    PaneMove {
        move_result: PaneMoveResult,
    },
    PaneZoom {
        zoom: PaneZoomResult,
    },
    PaneLayout {
        layout: PaneLayoutSnapshot,
    },
    PaneProcessInfo {
        process_info: PaneProcessInfo,
    },
    LayoutExport {
        layout: LayoutDescription,
    },
    LayoutApply {
        layout: LayoutDescription,
    },
    LayoutSplitRatioSet {
        layout: LayoutDescription,
    },
    PaneNeighbor {
        neighbor: PaneNeighborResult,
    },
    PaneEdges {
        edges: PaneEdgesResult,
    },
    PaneFocusDirection {
        focus: PaneFocusDirectionResult,
    },
    PaneResize {
        resize: PaneResizeResult,
    },
    PanePtySize {
        pane_id: String,
        cols: u16,
        rows: u16,
        locked: bool,
    },
    /// Rows directly above a `pane.history` cursor's row, oldest first, as
    /// base64 ANSI rendered like a keyframe's `history_b64`. `cursor` pages
    /// further back and is `null` once the start of retained history is reached.
    PaneHistory {
        pane_id: String,
        history_b64: String,
        rows: u32,
        cursor: Option<String>,
    },
    /// One page of an agent's conversation (`agent.transcript`), entries
    /// oldest first. `before` pages older turns and is `null` at the start;
    /// `after` returns what was appended or changed since this page.
    AgentTranscript {
        /// The view applied by the reader. Legacy readers omit this field.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        #[schemars(with = "TranscriptView")]
        view: Option<TranscriptView>,
        agent: String,
        pane_id: String,
        session_id: String,
        entries: Vec<TranscriptEntry>,
        before: Option<String>,
        after: String,
        pending_ask: Option<PendingAsk>,
        working: Option<TranscriptWorking>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        model: Option<TranscriptModel>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        plan: Option<Vec<TranscriptPlanItem>>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        recap: Option<TranscriptRecap>,
        /// Running subagents, then those that finished in the newest turn;
        /// newest first, at most 20.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        subagents: Option<Vec<TranscriptSubagent>>,
        /// On an `after` page: the ids of the entries re-sent from before the
        /// cursor (origin-mark replays and changed steps), in page order. Every
        /// other entry was appended since. Absent on newest and `before` pages.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        resent: Option<Vec<String>>,
        /// The page shows the handovers between the agent's Inbox and its
        /// topics as `relay` entries: asked with `relay_entries`, and the
        /// session's topics could be read. Absent when the page shows them
        /// as `user`/`note` entries (not asked, a subagent's page, an
        /// unreadable topic list, a server or peer without relays).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        relay_entries: bool,
        /// The machine's wall clock when the page was read (unix ms), the
        /// clock its entries' `ts_ms` are on: a client tells which turns ended
        /// after a moment of its own without trusting its own clock. 0 from an
        /// older herdr.
        #[serde(default)]
        now_unix_ms: u64,
    },
    /// `agent.topics.list`: the agent's topics, as Herdr last heard them from
    /// the agent (or, before the agent first answers, as the session file
    /// records them: `stale`, every `state` `unknown`). Herdr answers at once
    /// and asks the agent behind the answer; `agent.topics.changed` with
    /// reason `listed` follows when that changes the list. Empty when the
    /// agent has none; an agent that never answered is an error instead.
    AgentTopics {
        agent: String,
        pane_id: String,
        topics: Vec<AgentTopicInfo>,
        /// The agent's open topic suggestions, oldest first. Present only when
        /// the agent's omp serves suggestions
        /// (`agent.topics.accept_suggestion`); absent for an omp without them.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        suggestions: Option<Vec<AgentTopicSuggestionInfo>>,
        /// When the agent gave this list (unix ms), or when it was read from
        /// the session file.
        #[serde(default)]
        as_of_unix_ms: u64,
        /// Not the agent's own latest answer: read from the session file,
        /// changed since (a refresh is under way), or the agent did not
        /// answer the last refresh. Keep showing it.
        #[serde(default)]
        stale: bool,
    },
    /// `agent.topics.new`: the topic the agent started.
    AgentTopicCreated {
        agent: String,
        pane_id: String,
        topic_id: String,
    },
    /// `agent.topics.send`: how the agent took the message.
    AgentTopicSent {
        agent: String,
        pane_id: String,
        topic_id: String,
        mode: AgentTopicSendMode,
    },
    /// `agent.topics.set_enabled`: the agent's state after the switch.
    /// `changed` is false when the agent was already in the requested state,
    /// and then nothing was restarted. `scheduled` is true when a `when_idle`
    /// switch waits for the busy agent's next idle transition; `topics_enabled`
    /// is then still the build the agent runs now.
    AgentTopicsSwitched {
        agent: AgentInfo,
        changed: bool,
        topics_enabled: bool,
        #[serde(default)]
        scheduled: bool,
    },
    /// `agent.topics.close`, `agent.topics.reopen`, `agent.topics.rename`.
    AgentTopicUpdated {
        agent: String,
        pane_id: String,
        topic_id: String,
    },
    /// `agent.topics.accept_suggestion`: the topic started from the
    /// suggestion. A suggestion accepted before answers the same `topic_id`
    /// with `already_accepted: true`. Refused with `seed_too_large` when the
    /// messages the agent picked cannot fit the topic's model even trimmed:
    /// no topic started and the suggestion stays open, so it can be accepted
    /// again.
    AgentTopicSuggestionAccepted {
        agent: String,
        pane_id: String,
        suggestion_id: String,
        topic_id: String,
        already_accepted: bool,
    },
    /// `agent.topics.dismiss_suggestion`; `already_dismissed` when it was
    /// dismissed before.
    AgentTopicSuggestionDismissed {
        agent: String,
        pane_id: String,
        suggestion_id: String,
        already_dismissed: bool,
    },
    /// `agent.topics.organise`: the review turn was started, or `queued`
    /// behind the agent's running turn. Its suggestions arrive as
    /// `topic_suggestion` entries of `agent.transcript`.
    AgentTopicsOrganiseStarted {
        agent: String,
        pane_id: String,
        queued: bool,
    },
    StreamStarted {
        pane_id: String,
        epoch: u64,
        cols: u16,
        rows: u16,
        base_seq: u64,
        resync: bool,
    },
    PaneRead {
        read: PaneReadResult,
    },
    PaneSelection {
        pane_id: String,
        text: String,
    },
    PaneCopyMotion {
        pane_id: String,
        cursor: PaneTextPoint,
        content_revision: u64,
    },
    PaneCopySearch {
        pane_id: String,
        content_revision: u64,
        matches: Vec<PaneTextRange>,
        total: u64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current: Option<u32>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        current_global: Option<u64>,
    },
    AgentExplain {
        explain: serde_json::Value,
    },
    FenceExplain {
        explain: super::FenceExplanation,
    },
    SubscriptionStarted {
        /// Entries an `events_v2` request skipped because their pane does not
        /// exist. Omitted when every entry was subscribed.
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        rejected: Vec<super::events::SubscriptionRejection>,
    },
    WaitMatched {
        event: EventEnvelope,
    },
    OutputMatched {
        pane_id: String,
        revision: u64,
        matched_line: Option<String>,
        read: PaneReadResult,
    },
    NotificationShow {
        shown: bool,
        reason: NotificationShowReason,
    },
    /// A new guest invite. The secret exists only inside the two links.
    GuestInviteCreated {
        invite: super::guest::GuestInviteInfo,
        url: String,
        web_url: String,
    },
    /// Guests, invites and relay link state. Never includes secrets or keys.
    GuestList {
        guests: Vec<super::guest::GuestInfo>,
        invites: Vec<super::guest::GuestInviteInfo>,
        link: super::guest::GuestLinkInfo,
    },
    GuestRevoked {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        guest_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        invite_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        person: Option<String>,
        /// Live guest streams closed by this revoke.
        closed_streams: usize,
    },
    /// The guest after `guest.update`.
    GuestUpdated {
        guest: super::guest::GuestInfo,
    },
    /// `guest.update` with `machine_label` and no `guest_id`: the guests and
    /// pending invites relabeled.
    GuestRelabeled {
        guests: Vec<super::guest::GuestInfo>,
        invites: Vec<super::guest::GuestInviteInfo>,
    },
    /// The share after `guest.remove_device`.
    GuestDeviceRemoved {
        guest: super::guest::GuestInfo,
        /// Live guest streams of that device closed by the removal.
        closed_streams: usize,
    },
    GuestAudit {
        entries: Vec<super::guest::GuestAuditEntry>,
    },
    PromptLogList {
        entries: Vec<super::prompt_log::PromptLogListEntry>,
        open: u32,
        unread: u32,
        revision: u64,
        /// `before_id` for the next (older) page; absent on the last page.
        /// Pages are bounded by entry count and by encoded size.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        next_before_id: Option<String>,
    },
    PromptLogMarkedRead {
        marked: u32,
        revision: u64,
    },
    /// This machine's relay identity for owner access. Never includes
    /// secrets.
    OwnerAccessInfo {
        /// Owner access protocol: 1 stores grants (`owner_access.*`); 2 also
        /// admits owner browsers (owner hello and gate). Approve a browser
        /// only on machines reporting 2 or more.
        protocol: u32,
        /// The relay's id for this machine, unpadded base64url of 16 bytes.
        host_id: String,
        /// This machine's X25519 Noise key, unpadded base64url of 32 bytes.
        node_pub: String,
        relay_url: String,
        link: super::guest::GuestLinkInfo,
        /// The longest grant `owner_access.add` and `owner_access.renew` accept.
        max_ttl_secs: u64,
        scopes: Vec<super::owner_access::OwnerScope>,
        version: String,
    },
    OwnerAccessList {
        grants: Vec<super::owner_access::OwnerGrantInfo>,
    },
    OwnerAccessAdded {
        grant: super::owner_access::OwnerGrantInfo,
        /// Grants for the same key that this one replaced (now revoked).
        replaced: Vec<String>,
    },
    OwnerAccessRenewed {
        grant: super::owner_access::OwnerGrantInfo,
    },
    OwnerAccessRemoved {
        /// Grants this call revoked; `[]` when none matched.
        removed: Vec<String>,
    },
    PairKeyAdded {
        /// False when the key's material was already in `authorized_keys`.
        added: bool,
        /// True when nothing was written because the key was already there.
        already: bool,
        fingerprint: String,
        /// The label as stored, after sanitising.
        label: String,
    },
    PairKeysList {
        keys: Vec<super::pair::PairKeyInfo>,
    },
    PairKeysRemoved {
        /// The lines this call removed; `[]` when none matched.
        removed: Vec<super::pair::PairKeyInfo>,
    },
    /// Internal: the guest gate's agent lookup plus its live-agent check.
    #[cfg(unix)]
    #[schemars(skip)]
    GuestAgentProbed {
        /// Public pane id currently showing the terminal.
        pane_id: String,
        /// `None` when the pane no longer hosts an agent.
        agent: Option<AgentInfo>,
        running: bool,
        /// The terminal's picture, also while it hosts no agent, so a paused
        /// grant still shows it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        avatar: Option<super::agents::AgentAvatar>,
    },
    /// Effective Gram relay policy for both roles. Never includes secrets.
    GramRelayStatus {
        coordinator: super::gram::GramRelayCoordinatorStatus,
        remote: super::gram::GramRelayRemoteStatus,
    },
    /// Remote push readiness. Counts only; never tokens, capabilities, or key material.
    NotificationsStatus {
        state: NotificationsStatusState,
        mode: crate::config::PushMode,
        relay_url: String,
        /// Registered push devices.
        devices: u64,
        /// Registered devices that carry a relay capability.
        relay_devices: u64,
    },
    ClientWindowTitle {
        changed: bool,
        reason: ClientWindowTitleReason,
    },
    IntegrationList {
        integrations: Vec<super::integrations::IntegrationInfo>,
    },
    IntegrationInstall {
        target: IntegrationTarget,
        details: IntegrationInstallResult,
    },
    IntegrationUninstall {
        target: IntegrationTarget,
        details: IntegrationUninstallResult,
    },
    AgentManifestReload {
        manifests: Vec<AgentManifestInfo>,
    },
    AgentManifestStatus {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_check_unix: Option<u64>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        last_result: Option<String>,
        manifests: Vec<AgentManifestInfo>,
    },
    PluginLinked {
        plugin: InstalledPluginInfo,
    },
    PluginList {
        plugins: Vec<InstalledPluginInfo>,
    },
    PluginUnlinked {
        plugin_id: String,
        removed: bool,
    },
    PluginEnabled {
        plugin: InstalledPluginInfo,
    },
    PluginDisabled {
        plugin: InstalledPluginInfo,
    },
    PluginActionList {
        actions: Vec<PluginActionInfo>,
    },
    PluginActionInvoked {
        action: PluginActionInfo,
        context: PluginInvocationContext,
        log: PluginCommandLogInfo,
    },
    PaneLinkResolved {
        regions: Vec<super::panes::PaneLinkRegion>,
    },
    PaneLinkActivated {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        url: Option<String>,
        handled: bool,
    },
    PluginLogList {
        logs: Vec<PluginCommandLogInfo>,
    },
    PluginPaneOpened {
        plugin_pane: PluginPaneInfo,
    },
    PluginPaneFocused {
        plugin_pane: PluginPaneInfo,
    },
    PluginPaneClosed {
        pane_id: String,
    },
    ConfigReload {
        status: crate::config::ConfigReloadStatus,
        diagnostics: Vec<String>,
    },
    /// Acknowledgement for the client-shell surface interest lease. This method is new on the
    /// endpoint protocol, so its revision-bearing result can establish an activation floor.
    ClientShellSurfaceSet {
        active: bool,
        projection_revision: u64,
    },
    GramSent {
        message: GramMessageInfo,
        /// Install-stable identity of the store this send landed in (the responding
        /// daemon's `machine` id). Lets a sender see WHICH store its gram was
        /// written to, so a send that lands where the owner never reads becomes
        /// visible instead of silent. See issue #98.
        store_id: String,
    },
    GramList {
        messages: Vec<GramMessageInfo>,
        /// Install-stable identity of the store these messages were read from (the
        /// responding daemon's `machine` id). Present even when `messages` is empty,
        /// so a reader can tell which store it is looking at when it appears empty.
        store_id: String,
        /// Fingerprint of the whole filtered list this answer was cut from — NOT of
        /// the page. Send it back as `if_unchanged_digest` to make the next head poll
        /// conditional. Computed over the serialized messages themselves, so it
        /// changes exactly when the answer would differ and there is no field list to
        /// keep in step as `GramMessageInfo` grows.
        digest: String,
        /// Whether messages older than this page remain. Always `false` for an
        /// unpaged answer, which by definition already reaches the oldest message.
        has_more: bool,
        /// Unread count over the WHOLE filtered list, never just the page: the app's
        /// badge and its Read-all affordance must stay correct while the reader holds
        /// only the newest window.
        unread_count: usize,
    },
    /// `gram.list` with an `if_unchanged_digest` that still matches: nothing has
    /// changed, so the messages are omitted entirely. A client holding that digest
    /// already has the list; one that never sent the parameter never receives this.
    GramListUnchanged {
        store_id: String,
        digest: String,
    },
    GramGrabbed {
        message: GramMessageInfo,
    },
    GramFileContent {
        name: String,
        mime: String,
        size: u64,
        data_base64: String,
    },
    /// `gram.get_file` with `thumbnail`: a JPEG preview of the attachment,
    /// upright, its longer edge at most `max_px`. `name`, `size`, `mime` and
    /// `sha256` describe the attachment itself; the preview is
    /// `width`x`height`, `thumbnail_size` bytes of `image/jpeg`.
    GramFileThumbnail {
        name: String,
        mime: String,
        size: u64,
        sha256: String,
        width: u32,
        height: u32,
        thumbnail_size: u64,
        data_base64: String,
    },
    /// One bounded range of an attachment. `sha256` and `size` describe the
    /// complete committed file, so a downloader can reject truncation/corruption.
    GramFileChunk {
        name: String,
        mime: String,
        size: u64,
        sha256: String,
        offset: u64,
        data_base64: String,
    },
    /// `gram.upload.discard` — whether a staged upload with that id existed and
    /// was deleted. `false` (unknown, already discarded, or already attached to a
    /// message) is a normal answer, not an error.
    GramUploadDiscarded {
        discarded: bool,
    },
    /// `server.staged_update` — the running daemon version/protocol/commit, plus the staged (built
    /// but not-yet-running) build if one is available. `staged` present with a `sha` different from
    /// `running_sha` means an update is ready to apply. `running_sha` is the running binary's short
    /// git commit, absent on a build with no git context.
    StagedUpdate {
        running_version: String,
        running_protocol: u32,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        running_sha: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        staged: Option<StagedBuildInfo>,
    },
    /// `server.update_check` — the running build, the newest signed preview
    /// build for this platform (`null` when none is published for it), whether
    /// it is newer than the running one, and how this server would switch to it.
    UpdateCheck {
        running: UpdateRunningBuild,
        latest: Option<UpdateLatestBuild>,
        update_available: bool,
        mode: UpdateMode,
        /// Present when `mode` is not `live`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<UpdateModeReason>,
    },
    /// `server.update_apply` — preflight passed and the update guard is
    /// running. Download, verification, the switch and the on-disk install
    /// follow in the background; poll `server.update_status`.
    UpdateApply {
        attempt_id: String,
    },
    /// `server.update_status` — the newest update attempt on this machine, or
    /// `null` when there has been none. Any server answers it from the state
    /// file, so it survives the switch and a rollback.
    UpdateStatus {
        attempt: Option<UpdateAttempt>,
    },
    Ok {},
    VoiceCallStarted(super::voice::VoiceCallStartResult),
    VoiceCallStopped(super::voice::VoiceCallStopResult),
    VoiceCallStatus(super::voice::VoiceCallStatusResult),
    #[cfg(herdr_voice)]
    #[schemars(skip)]
    VoiceCallProbed {
        terminal_id: String,
        pane_id: String,
        agent: String,
        shell_pid: Option<u32>,
    },
    #[cfg(herdr_voice)]
    #[schemars(skip)]
    VoiceCallSnapshot {
        pane_id: String,
        #[serde(default)]
        agy_live: crate::terminal::AgyLive,
        text: String,
        working: bool,
    },
}

/// A staged (built, not-yet-running) daemon build, as returned to a client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct StagedBuildInfo {
    pub version: String,
    pub sha: String,
    pub built_at: String,
}

/// One known agent kind and whether its interactive harness binary is installed
/// on the daemon's `$PATH`, as returned by `agent.kinds`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentKindInfo {
    pub kind: String,
    pub installed: bool,
}

/// One entry in a directory listing returned by `fs.list_dir`. `name` is the
/// entry's file name only (not a full path); `is_dir` is resolved through
/// symlinks, so a symlink to a directory reports `true`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DirEntryInfo {
    pub name: String,
    pub is_dir: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentManifestInfo {
    pub agent: String,
    pub source: String,
    pub source_kind: String,
    /// The active manifest declares a composer observation region; runtime
    /// visibility can still prevent confirmation of a particular submission.
    #[serde(default)]
    pub submission_verification_supported: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_version: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cached_remote_version: Option<String>,
    pub local_override_shadowing_remote: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_update_result: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_update_error: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub remote_last_checked_unix: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub warning: Option<String>,
}
