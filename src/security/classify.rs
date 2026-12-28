//! The method table: which grant every api method requires and whether the
//! audit journal records it. This is the one place a method is classified.
//! The match is exhaustive, so a new method fails to compile until it is
//! classified, and the test below pins the whole table for review.
//!
//! A method is audited when it changes what runs or where: panes, agents,
//! layout, workspaces, tabs, worktrees, plugins, integrations, keystrokes, the
//! server's lifetime, and tokens. Reads, waits, observations (`pane.report_*`),
//! and client-only presentation state are not recorded.

use crate::api::schema::{Method, PrChecksParams};
use crate::security::grants::Grant;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Class {
    pub grant: Grant,
    pub audited: bool,
}

const READ: Class = Class {
    grant: Grant::Read,
    audited: false,
};
const WRITE: Class = Class {
    grant: Grant::Write,
    audited: false,
};
const SPAWN: Class = Class {
    grant: Grant::Spawn,
    audited: false,
};
const ORCHESTRATE: Class = Class {
    grant: Grant::Orchestrate,
    audited: false,
};
const MANAGE: Class = Class {
    grant: Grant::Manage,
    audited: false,
};

const fn audited(class: Class) -> Class {
    Class {
        audited: true,
        ..class
    }
}

impl Method {
    pub(crate) fn class(&self) -> Class {
        match self {
            Method::Ping(_) => READ,
            Method::ServerStop(_) => audited(MANAGE),
            Method::ServerLiveHandoff(_) => audited(MANAGE),
            Method::ServerReloadConfig(_) => audited(MANAGE),
            Method::ServerSshAgentRegister(_) => audited(MANAGE),
            Method::ServerAgentManifests(_) => READ,
            Method::ServerReloadAgentManifests(_) => audited(MANAGE),
            Method::NotificationShow(_) => WRITE,
            Method::ProductAnnouncementDismiss(_) => MANAGE,
            Method::ReleaseNotesDismiss(_) => MANAGE,
            Method::CommandInvoke(_) => audited(MANAGE),
            Method::ClientWindowTitleSet(_) => WRITE,
            Method::ClientWindowTitleClear(_) => WRITE,
            Method::ClientShellSurfaceSet(_) => WRITE,
            Method::SessionSnapshot(_) => READ,
            Method::WorkspaceCreate(_) => audited(SPAWN),
            Method::WorkspaceList(_) => READ,
            Method::WorkspaceGet(_) => READ,
            Method::WorkspaceFocus(_) => audited(WRITE),
            Method::WorkspaceRename(_) => audited(MANAGE),
            Method::WorkspaceMove(_) => audited(MANAGE),
            Method::WorkspaceMoveBlock(_) => audited(MANAGE),
            Method::WorkspaceReportMetadata(_) => audited(WRITE),
            Method::WorkspaceClose(_) => audited(MANAGE),
            Method::WorktreeList(_) => READ,
            Method::WorktreeCreate(_) => audited(SPAWN),
            Method::WorktreeOpen(_) => audited(SPAWN),
            Method::WorktreeRemove(_) => audited(MANAGE),
            Method::WorktreePrune(_) => audited(MANAGE),
            Method::TabCreate(_) => audited(SPAWN),
            Method::TabList(_) => READ,
            Method::TabGet(_) => READ,
            Method::TabFocus(_) => audited(WRITE),
            Method::TabRename(_) => audited(MANAGE),
            Method::TabMove(_) => audited(MANAGE),
            Method::TabClose(_) => audited(MANAGE),
            Method::AgentList(_) => READ,
            Method::AgentSlots(_) => READ,
            Method::IsolationStatus(_) => READ,
            Method::RepoStatus(_) => READ,
            Method::RepoTrust(_) => audited(MANAGE),
            Method::RepoUntrust(_) => audited(MANAGE),
            Method::AgentKinds(_) => READ,
            Method::AgentGet(_) => READ,
            Method::AgentRead(_) => READ,
            Method::AgentExplain(_) => READ,
            Method::AgentSendKeys(_) => audited(WRITE),
            Method::AgentRename(_) => audited(MANAGE),
            Method::AgentViewSet(_) => WRITE,
            Method::AgentViewClear(_) => WRITE,
            Method::AgentFocus(_) => WRITE,
            Method::AgentStart(_) => audited(SPAWN),
            Method::AgentSpawn(_) => audited(SPAWN),
            Method::AgentPrompt(_) => audited(WRITE),
            Method::AgentInterrupt(_) => audited(WRITE),
            Method::AgentWait(_) => READ,
            Method::AgentSend(_) => audited(WRITE),
            Method::AgentTag(_) => audited(ORCHESTRATE),
            Method::AgentBroadcast(_) => audited(ORCHESTRATE),
            Method::AgentInbox(_) => READ,
            Method::AgentMailTake(_) => audited(READ),
            Method::PaneSplit(_) => audited(SPAWN),
            Method::PaneSwap(_) => audited(MANAGE),
            Method::PaneMove(_) => audited(MANAGE),
            Method::PaneZoom(_) => audited(MANAGE),
            Method::PaneLayout(_) => READ,
            Method::PaneProcessInfo(_) => READ,
            Method::LayoutExport(_) => READ,
            Method::LayoutApply(_) => audited(MANAGE),
            Method::LayoutSetSplitRatio(_) => audited(MANAGE),
            Method::PaneNeighbor(_) => READ,
            Method::PaneEdges(_) => READ,
            Method::PaneFocusDirection(_) => WRITE,
            Method::PaneResize(_) => audited(MANAGE),
            Method::PaneScroll(_) => WRITE,
            Method::PaneClear(_) => audited(WRITE),
            Method::PaneEditScrollback(_) => audited(WRITE),
            Method::PaneSelectionRead(_) => READ,
            Method::PaneCopyMotion(_) => READ,
            Method::PaneCopySearch(_) => READ,
            Method::PaneList(_) => READ,
            Method::PaneCurrent(_) => READ,
            Method::PaneGet(_) => READ,
            Method::PaneFocus(_) => WRITE,
            Method::PaneInputSet(_) => WRITE,
            Method::PaneMouseSet(_) => WRITE,
            Method::PaneLinkActivate(_) => WRITE,
            Method::PaneLinkResolve(_) => READ,
            Method::PaneRename(_) => audited(MANAGE),
            Method::PaneSendText(_) => audited(WRITE),
            Method::PaneSendKeys(_) => audited(WRITE),
            Method::PaneSendInput(_) => audited(WRITE),
            Method::PaneRead(_) => READ,
            Method::PaneScrollback(_) => READ,
            Method::PaneReportAgent(_) => READ,
            Method::PaneReportAgentSession(_) => READ,
            Method::PaneReportMetadata(_) => READ,
            Method::PaneClearAgentAuthority(_) => audited(MANAGE),
            Method::PaneReleaseAgent(_) => audited(MANAGE),
            Method::PaneClose(_) => audited(MANAGE),
            Method::PaneResume(_) => audited(WRITE),
            Method::ApprovalsList(_) => READ,
            Method::ApprovalsAnswer(_) => audited(WRITE),
            Method::RecordStart(_) => audited(MANAGE),
            Method::RecordStop(_) => audited(MANAGE),
            Method::RecordStatus(_) => READ,
            Method::OrchestrateRun(_) => audited(ORCHESTRATE),
            Method::OrchestrateStatus(_) => READ,
            Method::OrchestrateList(_) => READ,
            Method::OrchestrateStop(_) => audited(ORCHESTRATE),
            Method::PopupClose(_) => WRITE,
            Method::EventsSubscribe(_) => READ,
            Method::EventsWait(_) => READ,
            Method::PaneWaitForOutput(_) => READ,
            Method::IntegrationList(_) => READ,
            Method::IntegrationInstall(_) => audited(MANAGE),
            Method::IntegrationUninstall(_) => audited(MANAGE),
            Method::PluginLink(_) => audited(MANAGE),
            Method::PluginList(_) => READ,
            Method::PluginUnlink(_) => audited(MANAGE),
            Method::PluginEnable(_) => audited(MANAGE),
            Method::PluginDisable(_) => audited(MANAGE),
            Method::PluginActionList(_) => READ,
            Method::PluginActionInvoke(_) => audited(MANAGE),
            Method::PluginLogList(_) => READ,
            Method::PluginPaneOpen(_) => audited(SPAWN),
            Method::PluginPaneFocus(_) => WRITE,
            Method::PluginPaneClose(_) => audited(MANAGE),
            Method::TokenCreate(_) => audited(MANAGE),
            Method::TokenList(_) => READ,
            Method::TokenRevoke(_) => audited(MANAGE),
            Method::LedgerAdd(_) => audited(WRITE),
            Method::LedgerList(_) => READ,
            Method::LedgerSummary(_) => READ,
            Method::OtelStatus(_) => READ,
            Method::TaskAdd(_) => audited(SPAWN),
            Method::TaskList(_) => READ,
            Method::TaskClaim(_) => audited(SPAWN),
            Method::TaskDone(_) => audited(SPAWN),
            Method::TaskRelease(_) => audited(SPAWN),
            Method::ReserveCreate(_) => audited(SPAWN),
            Method::ReserveList(_) => READ,
            Method::ReserveRelease(_) => audited(SPAWN),
            Method::OrchestrateFanout(_) => audited(ORCHESTRATE),
            // Reading pull requests and their owner changes nothing. A watch
            // routes the failed checks to the owner, so it is orchestration.
            Method::PrChecks(PrChecksParams { watch: true, .. }) => audited(ORCHESTRATE),
            Method::PrList(_) | Method::PrView(_) | Method::PrOwner(_) | Method::PrChecks(_) => {
                READ
            }
            Method::PrCreate(_) => audited(ORCHESTRATE),
            Method::PrAssign(_) => audited(ORCHESTRATE),
            Method::PrDiff(_) => audited(ORCHESTRATE),
            Method::PrRoute(_) => audited(ORCHESTRATE),
            // A merge changes what the repository becomes for everyone.
            Method::PrMerge(_) => audited(MANAGE),
        }
    }

    pub(crate) fn is_audited(&self) -> bool {
        self.class().audited
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::operations::samples::sample_request;

    /// The grant table, pinned for review. A new method must be added to the
    /// match in `class()` (the compiler insists) and here (this test insists).
    const PINNED: &[(&str, Grant, bool)] = &[
        ("ping", Grant::Read, false),
        ("server.stop", Grant::Manage, true),
        ("server.live_handoff", Grant::Manage, true),
        ("server.reload_config", Grant::Manage, true),
        ("server.ssh_agent.register", Grant::Manage, true),
        ("server.agent_manifests", Grant::Read, false),
        ("server.reload_agent_manifests", Grant::Manage, true),
        ("notification.show", Grant::Write, false),
        ("product_announcement.dismiss", Grant::Manage, false),
        ("release_notes.dismiss", Grant::Manage, false),
        ("command.invoke", Grant::Manage, true),
        ("client.window_title.set", Grant::Write, false),
        ("client.window_title.clear", Grant::Write, false),
        ("client_shell.surface.set", Grant::Write, false),
        ("session.snapshot", Grant::Read, false),
        ("workspace.create", Grant::Spawn, true),
        ("workspace.list", Grant::Read, false),
        ("workspace.get", Grant::Read, false),
        ("workspace.focus", Grant::Write, true),
        ("workspace.rename", Grant::Manage, true),
        ("workspace.move", Grant::Manage, true),
        ("workspace.move_block", Grant::Manage, true),
        ("workspace.report_metadata", Grant::Write, true),
        ("workspace.close", Grant::Manage, true),
        ("worktree.list", Grant::Read, false),
        ("worktree.create", Grant::Spawn, true),
        ("worktree.open", Grant::Spawn, true),
        ("worktree.remove", Grant::Manage, true),
        ("worktree.prune", Grant::Manage, true),
        ("tab.create", Grant::Spawn, true),
        ("tab.list", Grant::Read, false),
        ("tab.get", Grant::Read, false),
        ("tab.focus", Grant::Write, true),
        ("tab.rename", Grant::Manage, true),
        ("tab.move", Grant::Manage, true),
        ("tab.close", Grant::Manage, true),
        ("agent.list", Grant::Read, false),
        ("agent.slots", Grant::Read, false),
        ("isolation.status", Grant::Read, false),
        ("repo.status", Grant::Read, false),
        ("repo.trust", Grant::Manage, true),
        ("repo.untrust", Grant::Manage, true),
        ("agent.kinds", Grant::Read, false),
        ("agent.get", Grant::Read, false),
        ("agent.read", Grant::Read, false),
        ("agent.explain", Grant::Read, false),
        ("agent.send_keys", Grant::Write, true),
        ("agent.rename", Grant::Manage, true),
        ("agent.view.set", Grant::Write, false),
        ("agent.view.clear", Grant::Write, false),
        ("agent.focus", Grant::Write, false),
        ("agent.start", Grant::Spawn, true),
        ("agent.spawn", Grant::Spawn, true),
        ("agent.prompt", Grant::Write, true),
        ("agent.interrupt", Grant::Write, true),
        ("agent.wait", Grant::Read, false),
        ("agent.send", Grant::Write, true),
        ("agent.tag", Grant::Orchestrate, true),
        ("agent.broadcast", Grant::Orchestrate, true),
        ("agent.inbox", Grant::Read, false),
        ("agent.mail_take", Grant::Read, true),
        ("pane.split", Grant::Spawn, true),
        ("pane.swap", Grant::Manage, true),
        ("pane.move", Grant::Manage, true),
        ("pane.zoom", Grant::Manage, true),
        ("pane.layout", Grant::Read, false),
        ("pane.process_info", Grant::Read, false),
        ("layout.export", Grant::Read, false),
        ("layout.apply", Grant::Manage, true),
        ("layout.set_split_ratio", Grant::Manage, true),
        ("pane.neighbor", Grant::Read, false),
        ("pane.edges", Grant::Read, false),
        ("pane.focus_direction", Grant::Write, false),
        ("pane.resize", Grant::Manage, true),
        ("pane.scroll", Grant::Write, false),
        ("pane.clear", Grant::Write, true),
        ("pane.edit_scrollback", Grant::Write, true),
        ("pane.selection.read", Grant::Read, false),
        ("pane.copy_motion", Grant::Read, false),
        ("pane.copy_search", Grant::Read, false),
        ("pane.list", Grant::Read, false),
        ("pane.current", Grant::Read, false),
        ("pane.get", Grant::Read, false),
        ("pane.focus", Grant::Write, false),
        ("pane.input.set", Grant::Write, false),
        ("pane.mouse.set", Grant::Write, false),
        ("pane.link.activate", Grant::Write, false),
        ("pane.link.resolve", Grant::Read, false),
        ("pane.rename", Grant::Manage, true),
        ("pane.send_text", Grant::Write, true),
        ("pane.send_keys", Grant::Write, true),
        ("pane.send_input", Grant::Write, true),
        ("pane.read", Grant::Read, false),
        ("pane.scrollback", Grant::Read, false),
        ("pane.report_agent", Grant::Read, false),
        ("pane.report_agent_session", Grant::Read, false),
        ("pane.report_metadata", Grant::Read, false),
        ("pane.clear_agent_authority", Grant::Manage, true),
        ("pane.release_agent", Grant::Manage, true),
        ("pane.close", Grant::Manage, true),
        ("pane.resume", Grant::Write, true),
        ("approvals.list", Grant::Read, false),
        ("approvals.answer", Grant::Write, true),
        ("record.start", Grant::Manage, true),
        ("record.stop", Grant::Manage, true),
        ("record.status", Grant::Read, false),
        ("orchestrate.run", Grant::Orchestrate, true),
        ("orchestrate.status", Grant::Read, false),
        ("orchestrate.list", Grant::Read, false),
        ("orchestrate.stop", Grant::Orchestrate, true),
        ("popup.close", Grant::Write, false),
        ("events.subscribe", Grant::Read, false),
        ("events.wait", Grant::Read, false),
        ("pane.wait_for_output", Grant::Read, false),
        ("integration.list", Grant::Read, false),
        ("integration.install", Grant::Manage, true),
        ("integration.uninstall", Grant::Manage, true),
        ("plugin.link", Grant::Manage, true),
        ("plugin.list", Grant::Read, false),
        ("plugin.unlink", Grant::Manage, true),
        ("plugin.enable", Grant::Manage, true),
        ("plugin.disable", Grant::Manage, true),
        ("plugin.action.list", Grant::Read, false),
        ("plugin.action.invoke", Grant::Manage, true),
        ("plugin.log.list", Grant::Read, false),
        ("plugin.pane.open", Grant::Spawn, true),
        ("plugin.pane.focus", Grant::Write, false),
        ("plugin.pane.close", Grant::Manage, true),
        ("token.create", Grant::Manage, true),
        ("token.list", Grant::Read, false),
        ("token.revoke", Grant::Manage, true),
        ("ledger.add", Grant::Write, true),
        ("ledger.list", Grant::Read, false),
        ("ledger.summary", Grant::Read, false),
        ("otel.status", Grant::Read, false),
        ("task.add", Grant::Spawn, true),
        ("task.list", Grant::Read, false),
        ("task.claim", Grant::Spawn, true),
        ("task.done", Grant::Spawn, true),
        ("task.release", Grant::Spawn, true),
        ("reserve.create", Grant::Spawn, true),
        ("reserve.list", Grant::Read, false),
        ("reserve.release", Grant::Spawn, true),
        ("orchestrate.fanout", Grant::Orchestrate, true),
        ("pr.list", Grant::Read, false),
        ("pr.view", Grant::Read, false),
        ("pr.owner", Grant::Read, false),
        ("pr.checks", Grant::Read, false),
        ("pr.create", Grant::Orchestrate, true),
        ("pr.assign", Grant::Orchestrate, true),
        ("pr.diff", Grant::Orchestrate, true),
        ("pr.route", Grant::Orchestrate, true),
        ("pr.merge", Grant::Manage, true),
    ];

    #[test]
    fn every_method_is_classified_exactly_as_pinned() {
        let pinned: std::collections::BTreeMap<&str, (Grant, bool)> = PINNED
            .iter()
            .map(|(name, grant, audited)| (*name, (*grant, *audited)))
            .collect();
        assert_eq!(
            pinned.len(),
            PINNED.len(),
            "duplicate method in the pinned table"
        );
        assert_eq!(
            pinned.len(),
            Method::OPERATIONS.len(),
            "every api method must be in the pinned table"
        );
        for operation in Method::OPERATIONS {
            let request = sample_request(operation.name);
            let class = request.method.class();
            assert_eq!(
                pinned.get(operation.name),
                Some(&(class.grant, class.audited)),
                "{}: class() and the pinned table disagree",
                operation.name
            );
            assert_eq!(request.method.is_audited(), class.audited);
        }
    }

    #[test]
    fn watching_checks_is_orchestration_like_routing_them() {
        let mut watch = sample_request("pr.checks");
        if let Method::PrChecks(params) = &mut watch.method {
            params.watch = true;
        }
        assert_eq!(
            watch.method.class(),
            Class {
                grant: Grant::Orchestrate,
                audited: true
            }
        );
    }

    #[test]
    fn pane_state_reports_are_reads_so_restricted_panes_can_still_report() {
        for name in [
            "pane.report_agent",
            "pane.report_agent_session",
            "pane.report_metadata",
        ] {
            assert_eq!(sample_request(name).method.class().grant, Grant::Read);
        }
    }
}
