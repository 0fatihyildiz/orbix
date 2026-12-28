use serde::{Deserialize, Serialize};

use super::agents::AgentMailRecord;
use super::agents::{
    AgentDelivery, AgentInfo, AgentKindInfo, AgentMessage, AgentSendResult, AgentSlotInfo,
};
use super::approvals::ApprovalInfo;
use super::common::{ClientWindowTitleReason, NotificationShowReason};
use super::events::EventEnvelope;
use super::integrations::{
    IntegrationInstallResult, IntegrationTarget, IntegrationUninstallResult,
};
use super::ledger::LedgerSummary;
use super::orchestrate::{
    OrchestrateReportWorkers, OrchestrateRun, OrchestrateRunSummary, OrchestrateStatus,
};
use super::otel::OtelStatus;
use super::panes::{
    LayoutDescription, PaneEdgesResult, PaneFocusDirectionResult, PaneInfo, PaneLayoutSnapshot,
    PaneMoveResult, PaneNeighborResult, PaneProcessInfo, PaneReadResult, PaneResizeResult,
    PaneScrollbackResult, PaneSwapResult, PaneTextPoint, PaneTextRange, PaneZoomResult,
};
use super::plugins::{
    InstalledPluginInfo, PluginActionInfo, PluginCommandLogInfo, PluginInvocationContext,
    PluginPaneInfo,
};
use super::pr::{PrCheck, PrCheckBucket, PrDelivery, PrInfo, PrOwner};
use super::recording::RecordingInfo;
use super::server::ServerCapabilities;
use super::session::SessionSnapshot;
use super::tabs::TabInfo;
use super::tasks::{Reservation, TaskRecord};
use super::tokens::TokenInfo;
use super::workspaces::WorkspaceInfo;
use super::worktrees::{WorktreeInfo, WorktreePruneEntry, WorktreeSourceInfo};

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
pub struct ErrorBody {
    pub code: String,
    pub message: String,
    /// For `ambiguous_target`: every pane the target matched.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub candidates: Vec<super::TargetCandidate>,
    /// For `isolation_required` and `isolation_unavailable`: the level, the reason,
    /// and the remedies, flattened beside `code` and `message`.
    #[serde(default, skip_serializing_if = "Option::is_none", flatten)]
    pub isolation: Option<Box<super::IsolationError>>,
}

impl ErrorBody {
    /// An error that names every pane an ambiguous target matched.
    pub fn with_candidates(
        code: &str,
        message: impl Into<String>,
        candidates: Vec<super::TargetCandidate>,
    ) -> Self {
        Self {
            code: code.into(),
            message: message.into(),
            candidates,
            isolation: None,
        }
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
    WorktreePruned {
        repo_key: String,
        repo_root: String,
        dry_run: bool,
        removed: Vec<WorktreePruneEntry>,
        skipped: Vec<WorktreePruneEntry>,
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
        /// Identity slot name, when the agent was started with `--slot`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<String>,
        /// The slot's configuration home directory.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot_dir: Option<String>,
        /// The isolation level the agent runs at.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        isolation: Option<super::IsolationInfo>,
    },
    AgentSpawned {
        pane: PaneInfo,
        agent: Box<AgentInfo>,
        argv: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        slot_dir: Option<String>,
        /// The isolation level the agent runs at.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        isolation: Option<super::IsolationInfo>,
    },
    IsolationStatus {
        status: Box<super::IsolationStatus>,
    },
    RepoTrust {
        info: Box<super::RepoTrustInfo>,
    },
    RepoUntrust {
        info: Box<super::RepoTrustInfo>,
    },
    RepoStatus {
        info: Box<super::RepoTrustInfo>,
    },
    AgentPrompted {
        agent: AgentInfo,
    },
    AgentMessageSent {
        message: AgentMessage,
        delivery: AgentDelivery,
        /// The recipient agent; `null` when the recipient is `user`.
        agent: Option<AgentInfo>,
    },
    AgentMessageDelivered {
        message: AgentMessage,
        agent: AgentInfo,
    },
    AgentInbox {
        to: String,
        unread: usize,
        messages: Vec<AgentMessage>,
    },
    AgentMailTaken {
        pane_id: String,
        /// The messages taken, oldest first; the spool is empty after this.
        messages: Vec<AgentMailRecord>,
    },
    AgentBroadcast {
        team: Option<String>,
        count: usize,
        results: Vec<AgentSendResult>,
    },
    OrchestrateRun {
        run: OrchestrateRun,
    },
    OrchestrateReport {
        run_id: String,
        status: OrchestrateStatus,
        workers: OrchestrateReportWorkers,
    },
    OrchestrateStopped {
        run_id: String,
        status: OrchestrateStatus,
        closed: Vec<String>,
        errors: std::collections::BTreeMap<String, String>,
    },
    AgentList {
        agents: Vec<AgentInfo>,
    },
    AgentKinds {
        kinds: Vec<AgentKindInfo>,
    },
    /// The token is shown here once; the server keeps only its digest.
    TokenCreated {
        token: String,
        info: TokenInfo,
    },
    TokenList {
        tokens: Vec<TokenInfo>,
    },
    TokenRevoked {
        token: TokenInfo,
    },
    RecordStarted {
        recording: RecordingInfo,
    },
    RecordStopped {
        recordings: Vec<RecordingInfo>,
    },
    RecordStatus {
        recordings: Vec<RecordingInfo>,
    },
    LedgerAdded {
        entry: crate::ledger::Entry,
    },
    LedgerList {
        entries: Vec<crate::ledger::Entry>,
    },
    LedgerSummary {
        summary: LedgerSummary,
    },
    OtelStatus {
        status: OtelStatus,
    },
    AgentSlots {
        slots: Vec<AgentSlotInfo>,
    },
    /// `orchestrate.list`: every run of this server, newest first.
    OrchestrateList {
        runs: Vec<OrchestrateRunSummary>,
    },
    ApprovalsList {
        approvals: Vec<ApprovalInfo>,
    },
    ApprovalAnswered {
        target: String,
        /// The keys sent, in the agent send-keys vocabulary; empty when a
        /// structured driver was answered by option.
        keys: Vec<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        class: Option<String>,
        /// The option a structured driver's permission request was answered with.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option: Option<String>,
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
    PaneResumed {
        pane_id: String,
        /// The queued resume command.
        argv: Vec<String>,
        dry_run: bool,
    },
    PaneList {
        panes: Vec<PaneInfo>,
    },
    PaneCurrent {
        pane: PaneInfo,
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
    PaneRead {
        read: PaneReadResult,
    },
    PaneScrollback {
        scrollback: PaneScrollbackResult,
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
    SubscriptionStarted {},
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
    /// The task after `task.add`, `task.claim`, `task.done`, or `task.release`.
    TaskRecord {
        task: TaskRecord,
    },
    TaskList {
        /// The scope the list belongs to: the repository's git common directory, else the directory itself.
        scope: String,
        tasks: Vec<TaskRecord>,
    },
    /// Every requested path after `reserve.create`; a conflict is an error and reserves nothing.
    ReservationsPlaced {
        scope: String,
        reservations: Vec<Reservation>,
    },
    ReservationList {
        scope: String,
        reservations: Vec<Reservation>,
    },
    ReservationsReleased {
        scope: String,
        released: Vec<Reservation>,
    },
    /// The open pull requests `pr.list` matched.
    PrList {
        prs: Vec<PrInfo>,
    },
    /// The pull request of a branch.
    PrView {
        pr: Box<PrInfo>,
    },
    /// The pull request `pr.create` opened.
    PrCreated {
        url: String,
        head: String,
        base: String,
    },
    /// The diff `pr.diff` submitted, and to whom.
    PrDiffSent {
        pr: Box<PrInfo>,
        /// The owner the diff went to; absent when `to` or `team` named the recipients.
        owner: Option<PrOwner>,
        delivered: Vec<PrDelivery>,
        /// Bytes of the diff submitted.
        bytes: usize,
        /// Bytes of the whole diff.
        total_bytes: usize,
        /// The diff was cut at the limit; `diff_path` then names the saved full diff.
        truncated: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        diff_path: Option<String>,
    },
    /// The checks of a pull request from `pr.checks`, and the deliveries `watch` made.
    PrChecks {
        pr: Box<PrInfo>,
        checks: Vec<PrCheck>,
        /// The worst bucket among the checks; absent when there are none.
        bucket: Option<PrCheckBucket>,
        /// Names of the failed checks.
        failing: Vec<String>,
        delivered: Vec<PrDelivery>,
    },
    /// What `pr.route` delivered: nothing when no check failed.
    PrRouted {
        pr: Box<PrInfo>,
        failing: Vec<String>,
        delivered: Vec<PrDelivery>,
    },
    /// The pull request `pr.merge` merged, or enabled auto-merge for.
    PrMerged {
        pr: Box<PrInfo>,
        auto: bool,
        delete_branch: bool,
    },
    /// The owner of a branch.
    PrOwner {
        owner: Box<PrOwner>,
    },
    /// The assignment `pr.assign` recorded.
    PrAssigned {
        branch: String,
        agent: String,
    },
    Ok {},
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentManifestInfo {
    pub agent: String,
    pub source: String,
    pub source_kind: String,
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
