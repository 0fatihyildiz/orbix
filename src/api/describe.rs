//! The self-describing API contract behind `orbix api describe`: one line per
//! method, its grant, whether the audit journal records it, and the request and
//! response schemas from the published document embedded in the binary. The
//! match over `Method` is exhaustive, so a new method fails to compile until it
//! is described; the test pins every response type against the schema.

use serde::Serialize;
use serde_json::{json, Map, Value};

use super::schema::{ErrorResponse, Method};

/// Error codes any method can answer with, whatever its parameters: a request
/// that does not decode, a caller without the grant, a bad token, a server that
/// is shutting down, and a server older than the method.
pub(crate) const COMMON_ERRORS: &[&str] = &[
    "invalid_request",
    "permission_denied",
    "invalid_token",
    "server_unavailable",
    "unknown_method",
];

pub(crate) struct MethodDoc {
    /// One line, in the imperative.
    pub summary: &'static str,
    /// The `type` of the `result` object a success answers with.
    pub result: &'static str,
    /// Error codes this method answers with beyond [`COMMON_ERRORS`].
    pub errors: &'static [&'static str],
}

const AGENT_TARGET_ERRORS: &[&str] = &["agent_not_found", "ambiguous_target"];
/// What every method that reaches GitHub can answer with.
const PR_ERRORS: &[&str] = &[
    "invalid_cwd",
    "pr_provider_unavailable",
    "pr_not_found",
    "pr_timeout",
    "pr_failed",
];
/// A read that resolves the owner of a branch instead of reaching GitHub.
const PR_OWNER_ERRORS: &[&str] = &[
    "invalid_cwd",
    "not_git_worktree",
    "pr_owner_unknown",
    "ambiguous_target",
];
/// A delivery to the owner: GitHub, then the owner, then the agent it goes to.
const PR_DELIVERY_ERRORS: &[&str] = &[
    "invalid_cwd",
    "not_git_worktree",
    "pr_provider_unavailable",
    "pr_not_found",
    "pr_timeout",
    "pr_failed",
    "pr_owner_unknown",
    "ambiguous_target",
];

impl Method {
    pub(crate) fn doc(&self) -> MethodDoc {
        let (summary, result, errors): (&str, &str, &[&str]) = match self {
            Self::Ping(_) => ("Answer the server's version, protocol number, and capabilities.", "pong", &[]),
            Self::ServerStop(_) => ("Shut the server down once this answer is written; every pane process exits.", "ok", &[]),
            Self::ServerLiveHandoff(_) => ("Hand every pane to a replacement server process without stopping it (headless server only).", "ok", &["unsupported_in_app_mode", "handoff_failed"]),
            Self::ServerReloadConfig(_) => ("Reload config.toml and report the status and diagnostics.", "config_reload", &[]),
            Self::ServerSshAgentRegister(_) => ("Register an SSH agent socket for this connection (Unix, persistent connection only).", "ok", &["connection_local_only", "invalid_ssh_agent", "ssh_agent_unavailable"]),
            Self::ServerAgentManifests(_) => ("List the bundled agent detection manifests and the last update check.", "agent_manifest_status", &[]),
            Self::ServerReloadAgentManifests(_) => ("Reload agent detection manifests from disk and reset detection on every pane.", "agent_manifest_reload", &[]),
            Self::NotificationShow(_) => ("Show a notification in the attached client.", "notification_show", &["invalid_params"]),
            Self::ProductAnnouncementDismiss(_) => ("Dismiss the current product announcement.", "ok", &["stale_announcement"]),
            Self::ReleaseNotesDismiss(_) => ("Mark the current release notes as seen.", "ok", &["stale_release_notes"]),
            Self::CommandInvoke(_) => ("Run a configured custom command by id.", "ok", &["command_not_found", "command_target_mismatch", "command_failed"]),
            Self::ClientWindowTitleSet(_) => ("Set the attached client's window title.", "client_window_title", &["invalid_params"]),
            Self::ClientWindowTitleClear(_) => ("Clear the attached client's window title.", "client_window_title", &[]),
            Self::ClientShellSurfaceSet(_) => ("Set the client shell surface (client shell endpoint only).", "client_shell_surface_set", &["connection_local_only"]),
            Self::SessionSnapshot(_) => ("Return the whole session: workspaces, tabs, panes, and agents.", "session_snapshot", &[]),
            Self::WorkspaceCreate(_) => ("Create a workspace with one tab and one pane.", "workspace_created", &["workspace_create_failed"]),
            Self::WorkspaceList(_) => ("List workspaces.", "workspace_list", &[]),
            Self::WorkspaceGet(_) => ("Describe one workspace.", "workspace_info", &["workspace_not_found"]),
            Self::WorkspaceFocus(_) => ("Focus a workspace.", "workspace_info", &["workspace_not_found"]),
            Self::WorkspaceRename(_) => ("Rename a workspace.", "workspace_info", &["workspace_not_found"]),
            Self::WorkspaceMove(_) => ("Move a workspace to another position.", "workspace_list", &["workspace_not_found", "workspace_move_failed"]),
            Self::WorkspaceMoveBlock(_) => ("Move a contiguous block of workspaces.", "workspace_list", &["workspace_not_found", "workspace_move_block_failed"]),
            Self::WorkspaceReportMetadata(_) => ("Report display-only workspace tokens.", "ok", &["invalid_metadata_source", "invalid_metadata_token", "invalid_metadata_ttl", "metadata_sequence_source_limit", "metadata_token_limit"]),
            Self::WorkspaceClose(_) => ("Close a workspace and everything in it.", "ok", &["workspace_not_found", "workspace_group_close_required", "confirmation_required"]),
            Self::WorktreeList(_) => ("List the Git worktrees of a workspace's repository.", "worktree_list", &["invalid_request", "worktree_operation_in_progress"]),
            Self::WorktreeCreate(_) => ("Create a Git worktree and open it as a workspace.", "worktree_created", &["worktree_create_failed", "worktree_limit_reached", "worktree_operation_in_progress"]),
            Self::WorktreeOpen(_) => ("Open an existing Git worktree as a workspace.", "worktree_opened", &["worktree_not_found", "worktree_open_failed", "worktree_limit_reached", "worktree_operation_in_progress"]),
            Self::WorktreeRemove(_) => ("Remove a worktree and close the workspace that shows it.", "worktree_removed", &["worktree_not_found", "worktree_busy", "worktree_remove_failed", "worktree_operation_in_progress"]),
            Self::WorktreePrune(_) => ("Remove merged `orchestrate` and `night` worktrees that Orbix created.", "worktree_pruned", &["worktree_operation_in_progress"]),
            Self::TabCreate(_) => ("Create a tab with one pane.", "tab_created", &["workspace_not_found", "tab_create_failed"]),
            Self::TabList(_) => ("List the tabs of a workspace.", "tab_list", &["workspace_not_found"]),
            Self::TabGet(_) => ("Describe one tab.", "tab_info", &["workspace_not_found", "tab_not_found"]),
            Self::TabFocus(_) => ("Focus a tab.", "tab_info", &["workspace_not_found", "tab_not_found"]),
            Self::TabRename(_) => ("Rename a tab.", "tab_info", &["workspace_not_found", "tab_not_found"]),
            Self::TabMove(_) => ("Move a tab to another position.", "tab_list", &["workspace_not_found", "tab_not_found", "tab_move_failed"]),
            Self::TabClose(_) => ("Close a tab and its panes.", "ok", &["workspace_not_found", "tab_not_found", "tab_close_failed", "confirmation_required"]),
            Self::AgentList(_) => ("List every agent pane with its name, team, model, state, and grants.", "agent_list", &[]),
            Self::AgentSlots(_) => ("List the identity slot directories on this machine.", "agent_slots", &["agent_slots_failed"]),
            Self::AgentKinds(_) => ("List the agent kinds Orbix can start, with their model flags.", "agent_kinds", &[]),
            Self::AgentGet(_) => ("Describe one agent by name or pane id.", "agent_info", AGENT_TARGET_ERRORS),
            Self::AgentRead(_) => ("Read an agent pane's screen text.", "pane_read", AGENT_TARGET_ERRORS),
            Self::AgentExplain(_) => ("Explain how detection classified an agent pane.", "agent_explain", &["agent_not_found", "ambiguous_target", "agent_explain_unavailable"]),
            Self::AgentSendKeys(_) => ("Send logical keys to an agent pane.", "ok", &["agent_not_found", "ambiguous_target", "invalid_key", "agent_send_keys_failed"]),
            Self::AgentRename(_) => ("Name or rename an agent.", "agent_info", &["agent_not_found", "ambiguous_target", "invalid_agent_name", "agent_name_taken", "agent_launch_pending"]),
            Self::AgentViewSet(_) => ("Open an agent view in the attached client.", "agent_view", &["invalid_agent_view", "plugin_not_found", "plugin_disabled"]),
            Self::AgentViewClear(_) => ("Close the agent view in the attached client.", "agent_view", &["invalid_agent_view"]),
            Self::AgentFocus(_) => ("Focus an agent's pane.", "agent_info", AGENT_TARGET_ERRORS),
            Self::AgentStart(_) => ("Type an agent's launch line into an existing pane and name it, through the driver `--driver` picks, at the isolation level asked for.", "agent_started", &["invalid_agent_name", "unsupported_agent_kind", "invalid_agent_model", "agent_model_unsupported", "agent_name_taken", "agent_pane_not_found", "agent_pane_busy", "agent_pane_unavailable", "invalid_agent_argument", "invalid_agent_timeout", "invalid_agent_slot", "agent_slot_unsupported", "agent_slot_unavailable", "invalid_env", "agent_start_input_failed", "driver_unavailable", "driver_handshake_failed", "isolation_required", "isolation_unavailable"]),
            Self::AgentSpawn(_) => ("Split a pane, start an agent in it through the driver `--driver` picks, and optionally prompt it; `worktree` isolation starts it in a new worktree instead.", "agent_spawned", &["invalid_agent_name", "invalid_agent_team", "invalid_agent_argument", "invalid_agent_timeout", "unsupported_agent_kind", "invalid_agent_model", "agent_model_unsupported", "agent_name_taken", "tab_not_found", "pane_not_found", "pane_split_failed", "agent_pane_busy", "agent_pane_unavailable", "server_unavailable", "driver_unavailable", "driver_handshake_failed", "worktree_create_failed", "worktree_limit_reached", "worktree_operation_in_progress", "isolation_required", "isolation_unavailable"]),
            Self::IsolationStatus(_) => ("Report which isolation levels this host can provide and the trust state of the repository around `cwd`.", "isolation_status", &[]),
            Self::RepoStatus(_) => ("Report whether the repository around `path` is trusted and which isolation level it requires.", "repo_status", &[]),
            Self::RepoTrust(_) => ("Trust the repository around `path` again: agents may start in it at any isolation level.", "repo_trust", &["repository_not_found", "trust_store_unavailable"]),
            Self::RepoUntrust(_) => ("Mark the repository around `path` untrusted: agents in it require `[isolation] untrusted_profile`.", "repo_untrust", &["repository_not_found", "trust_store_unavailable"]),
            Self::AgentPrompt(_) => ("Submit a prompt to an agent and, with `wait`, wait for it to settle.", "agent_prompted", &["empty_agent_prompt", "agent_not_found", "ambiguous_target", "agent_blocked", "agent_not_ready", "agent_prompt_failed", "agent_prompt_stalled", "timeout"]),
            Self::AgentInterrupt(_) => ("Interrupt an agent: cancel the turn of a structured driver over its protocol, or send Ctrl-C to a terminal agent.", "agent_info", &["agent_not_found", "ambiguous_target", "agent_not_ready", "agent_interrupt_failed"]),
            Self::AgentWait(_) => ("Wait until an agent reaches one of the given states.", "agent_info", &["agent_not_found", "ambiguous_target", "agent_not_running", "agent_prompt_stalled", "timeout"]),
            Self::AgentSend(_) => ("Queue a message for one agent, deliver it through the recipient's mail hook, or steer a working recipient; the sender is derived from the caller: the pane's agent, the human for a command typed at the pane's prompt, else an unnamed agent named by the pane.", "agent_message_sent", &["empty_agent_message", "agent_message_self_addressed", "agent_not_found", "ambiguous_target", "team_not_found", "agent_blocked", "agent_prompt_stalled", "message_origin_invalid", "agent_hook_unsupported", "agent_mail_spool_failed", "timeout"]),
            Self::AgentTag(_) => ("Tag an agent with a team, or clear its team.", "agent_info", &["invalid_agent_team", "agent_not_found", "ambiguous_target"]),
            Self::AgentBroadcast(_) => ("Send a message to every agent, or to every member of a team, with the same modes as `agent.send`.", "agent_broadcast", &["empty_agent_message", "team_not_found", "message_origin_invalid"]),
            Self::AgentInbox(_) => ("List an agent's inbox; with `wait`, block until a message arrives.", "agent_inbox", &["agent_not_found", "ambiguous_target", "timeout"]),
            Self::AgentMailTake(_) => ("Take the messages spooled for the calling pane by `agent.send --mode hook`, oldest first; they stay spooled until the same hook acknowledges with `ack`.", "agent_mail_taken", &["agent_not_found", "agent_mail_spool_failed"]),
            Self::ApprovalsList(_) => ("List every agent blocked on an approval or question dialog, with an excerpt of each dialog or the options a structured driver's permission request offers.", "approvals_list", &[]),
            Self::ApprovalsAnswer(_) => ("Answer a blocked agent's dialog with its kind's own yes or no keys, or a structured driver's permission request with one of its options.", "approval_answered", &["agent_not_found", "ambiguous_target", "agent_not_blocked", "approval_answer_unsupported", "approval_dialog_changed", "agent_not_ready", "invalid_key", "agent_send_keys_failed", "approval_answer_failed"]),
            Self::PaneSplit(_) => ("Split a pane and create a new pane beside it.", "pane_info", &["workspace_not_found", "pane_not_found", "pane_split_failed", "grant_escalation"]),
            Self::PaneSwap(_) => ("Swap two panes.", "pane_swap", &["pane_not_found", "target_pane_not_found", "invalid_pane_swap", "pane_layout_unavailable"]),
            Self::PaneMove(_) => ("Move a pane into another split, tab, or workspace.", "pane_move", &["pane_not_found", "workspace_not_found", "tab_not_found", "target_pane_not_found", "pane_layout_unavailable", "pane_move_failed"]),
            Self::PaneZoom(_) => ("Zoom, unzoom, or toggle a pane.", "pane_zoom", &["pane_not_found", "pane_layout_unavailable"]),
            Self::PaneLayout(_) => ("Describe a tab's panes, their rectangles, and splits.", "pane_layout", &["pane_not_found", "pane_layout_unavailable"]),
            Self::PaneProcessInfo(_) => ("Report a pane's shell and foreground processes.", "pane_process_info", &["pane_not_found"]),
            Self::LayoutExport(_) => ("Export a workspace's layout as a portable tree.", "layout_export", &["layout_not_found"]),
            Self::LayoutApply(_) => ("Apply a portable layout tree to a workspace.", "layout_apply", &["workspace_not_found", "tab_not_found", "invalid_layout", "invalid_target", "layout_not_found", "layout_apply_failed"]),
            Self::LayoutSetSplitRatio(_) => ("Set the ratio of one split.", "layout_split_ratio_set", &["layout_not_found", "split_not_found", "invalid_ratio"]),
            Self::PaneNeighbor(_) => ("Find the pane next to one pane in a direction.", "pane_neighbor", &["pane_not_found", "pane_layout_unavailable"]),
            Self::PaneEdges(_) => ("Report which of a pane's edges sit on the tab border.", "pane_edges", &["pane_not_found", "pane_layout_unavailable"]),
            Self::PaneFocusDirection(_) => ("Focus the pane next to one pane in a direction.", "pane_focus_direction", &["pane_not_found", "pane_layout_unavailable"]),
            Self::PaneResize(_) => ("Resize a pane by moving its border.", "pane_resize", &["pane_not_found", "invalid_ratio", "pane_layout_unavailable"]),
            Self::PaneScroll(_) => ("Scroll a pane's viewport.", "pane_info", &["pane_not_found"]),
            Self::PaneClear(_) => ("Clear a pane's screen.", "ok", &["pane_not_found", "pane_clear_failed"]),
            Self::PaneEditScrollback(_) => ("Open a pane's scrollback in the editor.", "ok", &["pane_not_found", "stale_pane_target", "scrollback_editor_failed"]),
            Self::PaneSelectionRead(_) => ("Read the text selected in a pane.", "pane_selection", &["pane_not_found", "stale_content"]),
            Self::PaneCopyMotion(_) => ("Move the copy-mode cursor.", "pane_copy_motion", &["pane_not_found", "copy_motion_unavailable", "stale_content"]),
            Self::PaneCopySearch(_) => ("Search a pane in copy mode.", "pane_copy_search", &["pane_not_found", "stale_content", "query_too_large", "invalid_regex"]),
            Self::PaneList(_) => ("List the panes of a workspace.", "pane_list", &["workspace_not_found"]),
            Self::PaneCurrent(_) => ("Describe the calling pane, or the focused pane.", "pane_current", &["pane_not_found"]),
            Self::PaneGet(_) => ("Describe one pane.", "pane_info", &["pane_not_found"]),
            Self::PaneFocus(_) => ("Focus a pane.", "pane_info", &["pane_not_found"]),
            Self::PaneInputSet(_) => ("Set whether a pane's right clicks reach the pane.", "ok", &["pane_not_found"]),
            Self::PaneMouseSet(_) => ("Set whether a pane's program receives mouse events at all: on, off, or auto.", "pane_info", &["pane_not_found"]),
            Self::PaneLinkActivate(_) => ("Activate a link in a pane through the plugin that owns it.", "pane_link_activated", &["pane_not_found", "plugin_link_failed"]),
            Self::PaneLinkResolve(_) => ("Find the link regions a pane is showing.", "pane_link_resolved", &["pane_not_found"]),
            Self::PaneRename(_) => ("Set or clear a pane's label.", "pane_info", &["pane_not_found"]),
            Self::PaneSendText(_) => ("Type text into a pane without submitting it.", "ok", &["pane_not_found", "pane_send_failed"]),
            Self::PaneSendKeys(_) => ("Send logical keys to a pane.", "ok", &["pane_not_found", "invalid_key", "pane_send_failed"]),
            Self::PaneSendInput(_) => ("Type text and then logical keys into a pane.", "ok", &["pane_not_found", "invalid_key", "pane_send_failed"]),
            Self::PaneRead(_) => ("Read a pane's screen text.", "pane_read", &["pane_not_found"]),
            Self::PaneScrollback(_) => ("Read a pane's raw output from a byte offset; `end_offset` is the cursor for the next read.", "pane_scrollback", &["pane_not_found"]),
            Self::PaneReportAgent(_) => ("Report an agent's state from one of its hooks.", "ok", &["pane_not_found", "invalid_agent", "invalid_resume_argv"]),
            Self::PaneReportAgentSession(_) => ("Report an agent's native session identity.", "ok", &["pane_not_found", "invalid_agent", "invalid_resume_argv"]),
            Self::PaneReportMetadata(_) => ("Report display-only pane metadata.", "ok", &["pane_not_found", "invalid_metadata_request", "invalid_metadata_source", "invalid_metadata_token", "invalid_metadata_ttl", "invalid_state_label", "metadata_sequence_source_limit", "metadata_token_limit"]),
            Self::PaneClearAgentAuthority(_) => ("Forget every report from one source on a pane.", "ok", &["pane_not_found"]),
            Self::PaneReleaseAgent(_) => ("End a source's lifecycle authority once its agent process exited.", "ok", &["pane_not_found", "resume_not_accepted"]),
            Self::PaneClose(_) => ("Close a pane and stop the processes in it.", "ok", &["pane_not_found", "confirmation_required"]),
            Self::PaneResume(_) => ("Queue a program's reported resume command into its pane.", "pane_resumed", &["pane_not_found", "resume_hint_missing", "resume_hint_expired", "resume_hint_untrusted", "pane_not_idle", "resume_failed", "isolation_required"]),
            Self::RecordStart(_) => ("Record a pane's output as an asciinema v2 cast.", "record_started", &["pane_not_found", "recording_path_exists", "recording_start_failed"]),
            Self::RecordStop(_) => ("Stop recording one pane, or every pane with `all`.", "record_stopped", &["invalid_request", "pane_not_found", "recording_not_active"]),
            Self::RecordStatus(_) => ("List the panes being recorded.", "record_status", &[]),
            Self::LedgerAdd(_) => ("Record a cost for an agent that reports nothing; charges any budget the pane or task belongs to.", "ledger_added", &["invalid_cost", "ledger_unavailable"]),
            Self::LedgerList(_) => ("List cost ledger entries, filtered by task, pane, kind, model, and date.", "ledger_list", &["invalid_since", "ledger_unreadable"]),
            Self::LedgerSummary(_) => ("Total cost, tokens, and entry counts by task, kind, model, day, or pane.", "ledger_summary", &["invalid_since", "ledger_unreadable"]),
            Self::OtelStatus(_) => ("Report the OpenTelemetry export configuration, headers redacted, and the exporter's counters.", "otel_status", &[]),
            Self::OrchestrateRun(_) => ("Start every worker of a JSON plan at its isolation level, in its own worktree when it has one, and collect a report.", "orchestrate_run", &["orchestrate_invalid_plan", "orchestrate_plan_invalid", "orchestrate_spawn_failed", "isolation_required", "isolation_unavailable"]),
            Self::OrchestrateStatus(_) => ("Report an orchestration run and its workers.", "orchestrate_run", &["orchestrate_run_not_found"]),
            Self::OrchestrateList(_) => ("List every orchestration run of this server, newest first: id, status, team, worker count, and start time.", "orchestrate_list", &[]),
            Self::OrchestrateStop(_) => ("Stop a run and close the panes it created.", "orchestrate_stopped", &["orchestrate_run_not_found"]),
            Self::OrchestrateFanout(_) => ("Start `count` workers on one prompt as one run, named fan-<run>-N, each told its index and how task claims and reservations divide the work.", "orchestrate_report", &["orchestrate_invalid_plan", "orchestrate_spawn_failed"]),
            Self::PopupClose(_) => ("Close the attached client's popup.", "ok", &["popup_not_open"]),
            Self::EventsSubscribe(_) => ("Stream matching events over this connection.", "subscription_started", &["pane_not_found", "invalid_regex"]),
            Self::EventsWait(_) => ("Wait for one event that matches.", "wait_matched", &["pane_not_found", "invalid_regex", "unsupported_event_wait_match", "timeout"]),
            Self::PaneWaitForOutput(_) => ("Wait until a pane's output matches a pattern.", "output_matched", &["pane_not_found", "invalid_regex", "timeout"]),
            Self::IntegrationList(_) => ("List the built-in agent integrations.", "integration_list", &[]),
            Self::IntegrationInstall(_) => ("Install an integration's hooks for one agent.", "integration_install", &["integration_install_failed"]),
            Self::IntegrationUninstall(_) => ("Remove an integration's hooks from one agent.", "integration_uninstall", &["integration_uninstall_failed"]),
            Self::PluginLink(_) => ("Register a plugin from a local path.", "plugin_linked", &["invalid_plugin_id", "plugin_registry_save_failed", "plugin_user_dir_create_failed"]),
            Self::PluginList(_) => ("List registered plugins.", "plugin_list", &["plugin_registry_load_failed"]),
            Self::PluginUnlink(_) => ("Remove a plugin.", "plugin_unlinked", &["plugin_not_found", "plugin_registry_save_failed"]),
            Self::PluginEnable(_) => ("Enable a plugin.", "plugin_enabled", &["plugin_not_found", "plugin_registry_save_failed"]),
            Self::PluginDisable(_) => ("Disable a plugin.", "plugin_disabled", &["plugin_not_found", "plugin_registry_save_failed"]),
            Self::PluginActionList(_) => ("List the actions a plugin declares.", "plugin_action_list", &["plugin_not_found", "plugin_registry_load_failed"]),
            Self::PluginActionInvoke(_) => ("Run one plugin action and capture its log.", "plugin_action_invoked", &["plugin_not_found", "plugin_disabled", "plugin_registry_load_failed"]),
            Self::PluginLogList(_) => ("List the logs of a plugin's action runs.", "plugin_log_list", &["plugin_not_found", "plugin_registry_load_failed"]),
            Self::PluginPaneOpen(_) => ("Open a plugin's pane.", "plugin_pane_opened", &["plugin_not_found", "plugin_disabled", "plugin_manifest_unavailable", "invalid_plugin_entrypoint", "plugin_pane_not_found", "plugin_registry_load_failed", "plugin_pane_open_failed", "invalid_params", "no_active_workspace", "no_active_pane", "workspace_not_found", "pane_not_found", "ui_busy"]),
            Self::PluginPaneFocus(_) => ("Focus a plugin's pane.", "plugin_pane_focused", &["plugin_pane_not_found"]),
            Self::PluginPaneClose(_) => ("Close a plugin's pane.", "plugin_pane_closed", &["plugin_pane_not_found"]),
            Self::TokenCreate(_) => ("Mint a scoped API token and print it once.", "token_created", &["invalid_grants", "invalid_agent_name", "workspace_not_found", "team_not_found", "tokens_unavailable"]),
            Self::TokenList(_) => ("List the API tokens and their scopes.", "token_list", &["tokens_unavailable"]),
            Self::TokenRevoke(_) => ("Revoke an API token.", "token_revoked", &["token_not_found", "tokens_unavailable"]),
            Self::TaskAdd(_) => ("Add one open task to the caller's repository list.", "task_record", &["invalid_cwd", "invalid_task_title", "tasks_unavailable"]),
            Self::TaskList(_) => ("List the tasks of the caller's repository list by status, highest priority first.", "task_list", &["invalid_cwd", "tasks_unavailable"]),
            Self::TaskClaim(_) => ("Claim a task for the caller; the first claimant wins and nothing changes for anyone else.", "task_record", &["invalid_cwd", "invalid_agent_name", "task_not_found", "task_already_claimed", "task_already_done", "tasks_unavailable"]),
            Self::TaskDone(_) => ("Mark a claimed task done with a summary; only its holder or the human outside a pane may.", "task_record", &["invalid_cwd", "task_not_found", "task_not_claimed", "task_claimed_by_other", "tasks_unavailable"]),
            Self::TaskRelease(_) => ("Give a claimed task back to the list; only its holder or the human outside a pane may.", "task_record", &["invalid_cwd", "task_not_found", "task_already_done", "task_claimed_by_other", "tasks_unavailable"]),
            Self::ReserveCreate(_) => ("Reserve repo-relative paths for the caller until they expire; one conflict with another holder reserves nothing.", "reservations_placed", &["invalid_cwd", "invalid_agent_name", "path_outside_repo", "reservation_invalid_path", "reservation_conflict", "task_not_found", "tasks_unavailable"]),
            Self::ReserveList(_) => ("List every active reservation of the caller's repository list.", "reservation_list", &["invalid_cwd", "tasks_unavailable"]),
            Self::ReserveRelease(_) => ("Release the caller's reservations by repo-relative path, or every one of them with `all`.", "reservations_released", &["invalid_cwd", "path_outside_repo", "reservation_invalid_path", "tasks_unavailable"]),
            Self::PrList(_) => ("List the open pull requests of the repository through the user's own `gh`, newest first.", "pr_list", PR_ERRORS),
            Self::PrView(_) => ("Describe the pull request of a branch through the user's own `gh`.", "pr_view", PR_ERRORS),
            Self::PrOwner(_) => ("Name the agent that owns a branch: the one `pr.assign` named, else the agent working in a checkout of the branch, else the one team working in the repository.", "pr_owner", PR_OWNER_ERRORS),
            Self::PrChecks(_) => ("List the checks of a pull request from `gh pr checks --json`; with `watch`, poll until none is pending and deliver the failed ones to the owner like `pr.route`.", "pr_checks", &["pr_checks_timeout", "invalid_cwd", "not_git_worktree", "pr_provider_unavailable", "pr_not_found", "pr_timeout", "pr_failed", "pr_owner_unknown", "ambiguous_target"]),
            Self::PrCreate(_) => ("Open a pull request for the branch through `gh pr create`; refuses with `pr_no_commits` when nothing is ahead of the base.", "pr_created", &["invalid_cwd", "pr_no_commits", "pr_provider_unavailable", "pr_not_found", "pr_timeout", "pr_failed"]),
            Self::PrAssign(_) => ("Record that an agent owns a branch of the repository.", "pr_assigned", &["invalid_cwd", "not_git_worktree", "invalid_agent_name", "pr_assign_failed"]),
            Self::PrDiff(_) => ("Submit the pull request's diff to the agent that owns the branch, to `to`, or to every live member of `team`, as fenced untrusted web content through `agent.send --mode queue`.", "pr_diff_sent", &["invalid_params", "invalid_agent_name", "invalid_agent_team", "pr_diff_save_failed", "agent_not_found", "team_not_found", "invalid_cwd", "not_git_worktree", "pr_provider_unavailable", "pr_not_found", "pr_timeout", "pr_failed", "pr_owner_unknown", "ambiguous_target"]),
            Self::PrRoute(_) => ("Deliver the failed checks of a pull request to the agent that owns the branch, as fenced untrusted web content; green checks deliver nothing.", "pr_routed", PR_DELIVERY_ERRORS),
            Self::PrMerge(_) => ("Merge the pull request through `gh pr merge`; refuses while a check fails or is pending (`pr_checks_not_green`, unless `auto`) or the owner is working or blocked (`pr_owner_busy`).", "pr_merged", &["pr_checks_not_green", "pr_owner_busy", "invalid_cwd", "not_git_worktree", "pr_provider_unavailable", "pr_not_found", "pr_timeout", "pr_failed"]),
        };
        MethodDoc {
            summary,
            result,
            errors,
        }
    }
}

/// Everything `api describe <method>` reports, before the schemas are attached.
#[derive(Serialize)]
pub(crate) struct MethodDescription {
    pub method: &'static str,
    pub summary: &'static str,
    pub grant: &'static str,
    pub audited: bool,
    /// Parameters the request cannot be decoded without, in schema order.
    pub required: Vec<String>,
    pub params: Value,
    pub result: Value,
    pub error: Value,
    pub errors: &'static [&'static str],
}

#[derive(Serialize)]
pub(crate) struct MethodListing {
    pub method: &'static str,
    pub summary: &'static str,
    pub grant: &'static str,
    pub audited: bool,
}

/// The published schema document embedded in the binary.
pub(crate) fn schema_document() -> Result<Value, String> {
    serde_json::from_str(super::schema_document_json())
        .map_err(|error| format!("bundled API schema is not valid JSON: {error}"))
}

/// The method called `name`, or `None` when the binary has no such method.
pub(crate) fn method_named(name: &str) -> Option<Method> {
    super::schema::operations::samples::request_named(name).map(|request| request.method)
}

pub(crate) fn describe(schema: &Value, method: &Method) -> Result<MethodDescription, String> {
    let doc = method.doc();
    let name = method.operation().name;
    let class = method.class();
    let branch = request_branch(schema, name)?;
    let params = &branch["properties"]["params"];
    let defs = schema
        .pointer("/schemas/request/$defs")
        .and_then(Value::as_object)
        .ok_or("bundled API schema has no request definitions")?;
    // A parameter schema is usually a reference; the required list lives in the definition.
    let params_object = match reference_name(params.get("$ref")) {
        Some(name) => defs
            .get(name)
            .ok_or_else(|| format!("request params reference an unknown definition {name}"))?,
        None => params,
    };
    let required: Vec<String> = params_object
        .get("required")
        .and_then(Value::as_array)
        .map(|required| {
            required
                .iter()
                .filter_map(Value::as_str)
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let result_defs = schema
        .pointer("/schemas/success_response/$defs")
        .and_then(Value::as_object)
        .ok_or("bundled API schema has no success definitions")?;
    let result = result_branch(schema, doc.result)?;
    Ok(MethodDescription {
        method: name,
        summary: doc.summary,
        grant: class.grant.as_str(),
        audited: class.audited,
        required,
        params: inline_definitions(params, defs),
        result: inline_definitions(result, result_defs),
        error: inline_definitions(
            &schema["schemas"]["error_response"]["properties"]["error"],
            schema
                .pointer("/schemas/error_response/$defs")
                .and_then(Value::as_object)
                .ok_or("bundled API schema has no error definitions")?,
        ),
        errors: doc.errors,
    })
}

pub(crate) fn list() -> Vec<MethodListing> {
    let mut listing: Vec<_> = super::schema::Method::OPERATIONS
        .iter()
        .filter_map(|operation| {
            let method = method_named(operation.name)?;
            let doc = method.doc();
            let class = method.class();
            Some(MethodListing {
                method: operation.name,
                summary: doc.summary,
                grant: class.grant.as_str(),
                audited: class.audited,
            })
        })
        .collect();
    listing.sort_unstable_by(|a, b| a.method.cmp(b.method));
    listing
}

fn request_branch<'a>(schema: &'a Value, method: &str) -> Result<&'a Value, String> {
    schema
        .pointer("/schemas/request/oneOf")
        .and_then(Value::as_array)
        .ok_or("bundled API schema has no request branches")?
        .iter()
        .find(|branch| branch["properties"]["method"]["const"] == method)
        .ok_or_else(|| format!("bundled API schema has no request branch for {method}"))
}

fn result_branch<'a>(schema: &'a Value, result: &str) -> Result<&'a Value, String> {
    schema
        .pointer("/schemas/success_response/$defs/ResponseResult/oneOf")
        .and_then(Value::as_array)
        .ok_or("bundled API schema has no result branches")?
        .iter()
        .find(|branch| branch["properties"]["type"]["const"] == result)
        .ok_or_else(|| format!("bundled API schema has no result branch for {result}"))
}

/// `schema` with every definition it references, directly or through another
/// definition, copied under `$defs`; the references become `#/$defs/<name>`.
fn inline_definitions(schema: &Value, defs: &Map<String, Value>) -> Value {
    let mut inlined = Map::new();
    let mut out = schema.clone();
    rewrite_references(&mut out, defs, &mut inlined);
    if !inlined.is_empty() {
        if let Some(object) = out.as_object_mut() {
            object.insert("$defs".into(), Value::Object(inlined));
        }
    }
    out
}

fn rewrite_references(
    value: &mut Value,
    defs: &Map<String, Value>,
    inlined: &mut Map<String, Value>,
) {
    match value {
        Value::Object(object) => {
            if let Some(name) = reference_name(object.get("$ref")) {
                if let Some(definition) = defs.get(name) {
                    // A placeholder stops a self-referencing definition from recursing.
                    if !inlined.contains_key(name) {
                        inlined.insert((*name).to_owned(), Value::Null);
                        let mut copy = definition.clone();
                        rewrite_references(&mut copy, defs, inlined);
                        inlined.insert((*name).to_owned(), copy);
                    }
                    object.insert("$ref".into(), json!(format!("#/$defs/{name}")));
                }
            }
            for (_key, child) in object.iter_mut() {
                rewrite_references(child, defs, inlined);
            }
        }
        Value::Array(items) => {
            for item in items {
                rewrite_references(item, defs, inlined);
            }
        }
        _ => {}
    }
}

/// The definition name in a document reference such as
/// `#/schemas/request/$defs/AgentTarget`; other references are left alone.
fn reference_name(reference: Option<&Value>) -> Option<&str> {
    let reference = reference?.as_str()?;
    reference
        .rsplit_once("/$defs/")
        .and_then(|(prefix, name)| (prefix.starts_with("#/")).then_some(name))
        .filter(|name| !name.is_empty())
}

/// The error `api describe` prints for a name that is not a method.
pub(crate) fn unknown_method(id: &str, name: &str) -> ErrorResponse {
    ErrorResponse {
        id: id.into(),
        error: super::schema::ErrorBody {
            code: "unknown_method".into(),
            message: format!(
                "unknown api method `{name}`; run `orbix api describe` to list every method"
            ),
            candidates: Vec::new(),
            isolation: None,
        },
    }
}
