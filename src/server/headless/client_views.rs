use super::*;
use crate::server::client_shell::resize_popup_runtime;
use crate::server::clients::ClientShellTopology;

use super::split_ratio_journal::{SplitRatioJournal, SplitRatioKey, QUIET};
use crate::security::audit::Outcome;

/// Where the reply helper of a late split-ratio request records its outcome, and
/// what wakes a flush waiting for it.
type SplitRatioOutcome = std::sync::Arc<(
    std::sync::Mutex<Option<(Outcome, Option<String>)>>,
    std::sync::Condvar,
)>;

impl PendingSplitRatio {
    fn recorded(outcome: &SplitRatioOutcome) -> Option<(Outcome, Option<String>)> {
        outcome
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }
}

/// A split-ratio request of the drag in progress: its pending journal line, the
/// request's reply channel, and where the reply goes once it arrived. The reply
/// usually arrives during the request's own dispatch; a late one is forwarded
/// by a helper that records its outcome where the flush reads it.
pub(super) struct PendingSplitRatio {
    pub(super) journal: SplitRatioJournal,
    outcome: SplitRatioOutcome,
    reply: Option<std::sync::mpsc::Receiver<String>>,
    client: std::sync::mpsc::Sender<String>,
}

impl PendingSplitRatio {
    fn outcome_of(response: &str) -> (Outcome, Option<String>) {
        let result = api::api_response_result(response);
        if result.outcome == "ok" {
            (Outcome::Ok, None)
        } else {
            (Outcome::Error, result.code)
        }
    }

    /// Waits up to `wait` for a reply a helper is still waiting for, then
    /// returns the outcome.
    fn take_outcome_after(&mut self, wait: Duration) -> Option<(Outcome, Option<String>)> {
        if self.reply.is_none() {
            let (lock, wake) = &*self.outcome;
            let recorded = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            if recorded.is_none() && !wait.is_zero() {
                let (recorded, _) = wake
                    .wait_timeout_while(recorded, wait, |outcome| outcome.is_none())
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                return recorded.clone();
            }
        }
        Self::recorded(&self.outcome)
    }

    /// Hands the reply to the client and remembers its outcome.
    fn deliver(
        response: String,
        outcome: &SplitRatioOutcome,
        client: &std::sync::mpsc::Sender<String>,
    ) {
        let (lock, wake) = &**outcome;
        *lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(Self::outcome_of(&response));
        wake.notify_all();
        let _ = client.send(response);
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct ShellFocusTarget {
    pub(super) tab_id: String,
    pub(super) workspace_index: usize,
    pub(super) pane_id: crate::layout::PaneId,
}

fn classify_shell_focus_transition<'a>(
    before: Option<&'a ShellFocusTarget>,
    after: Option<&'a ShellFocusTarget>,
    focused_tabs_before: &HashSet<String>,
    focused_tabs_after: &HashSet<String>,
) -> (Option<&'a ShellFocusTarget>, Option<&'a ShellFocusTarget>) {
    if before == after {
        return (None, None);
    }
    if before.map(|target| target.tab_id.as_str()) == after.map(|target| target.tab_id.as_str()) {
        return match (before, after) {
            (Some(before), Some(after)) if focused_tabs_after.contains(&after.tab_id) => {
                (Some(before), Some(after))
            }
            _ => (None, None),
        };
    }
    let lost = before.filter(|target| {
        focused_tabs_before.contains(&target.tab_id) && !focused_tabs_after.contains(&target.tab_id)
    });
    let gained = after.filter(|target| {
        !focused_tabs_before.contains(&target.tab_id) && focused_tabs_after.contains(&target.tab_id)
    });
    (lost, gained)
}

pub(super) fn forward_proxied_api_response(
    proxy: Option<(
        std::sync::mpsc::Sender<String>,
        std::sync::mpsc::Receiver<String>,
    )>,
) -> Option<api::schema::ResponseResult> {
    let (respond_to, response_rx) = proxy?;
    let response = response_rx.recv().ok()?;
    let result = serde_json::from_str::<api::schema::SuccessResponse>(&response)
        .ok()
        .map(|response| response.result);
    let _ = respond_to.send(response);
    result
}

impl HeadlessServer {
    pub(super) fn default_shell_target(&self) -> Option<crate::ui::TabSurfaceTarget> {
        let workspace_index = self.app.state.active?;
        let workspace = self.app.state.workspaces.get(workspace_index)?;
        Some(crate::ui::TabSurfaceTarget {
            workspace_index,
            tab_index: workspace.active_tab_index(),
        })
    }

    pub(super) fn shell_target_for_client(
        &self,
        client_id: u64,
    ) -> Option<crate::ui::TabSurfaceTarget> {
        let tab_id = self
            .clients
            .get(&client_id)?
            .shell_location
            .as_ref()
            .and_then(crate::server::clients::ClientShellLocation::focused_tab_id);
        tab_id
            .and_then(|tab_id| self.app.parse_tab_id(tab_id))
            .map(|(workspace_index, tab_index)| crate::ui::TabSurfaceTarget {
                workspace_index,
                tab_index,
            })
            .or_else(|| self.default_shell_target())
    }

    fn tab_id_for_target(&self, target: crate::ui::TabSurfaceTarget) -> Option<String> {
        self.app
            .public_tab_id(target.workspace_index, target.tab_index)
    }

    pub(super) fn shell_tab_id_for_client(&self, client_id: u64) -> Option<String> {
        self.shell_target_for_client(client_id)
            .and_then(|target| self.tab_id_for_target(target))
    }

    fn client_shell_topology(&self) -> ClientShellTopology {
        let focused_workspace_id = self
            .app
            .state
            .active
            .map(|workspace_index| self.app.public_workspace_id(workspace_index));
        let fallback_workspace_id = self
            .app
            .state
            .workspaces
            .first()
            .map(|_| self.app.public_workspace_id(0));
        let mut active_tab_ids = HashMap::new();
        let mut tab_workspace_ids = HashMap::new();
        for (workspace_index, workspace) in self.app.state.workspaces.iter().enumerate() {
            let workspace_id = self.app.public_workspace_id(workspace_index);
            if let Some(tab_id) = self
                .app
                .public_tab_id(workspace_index, workspace.active_tab_index())
            {
                active_tab_ids.insert(workspace_id.clone(), tab_id);
            }
            for tab_index in 0..workspace.tabs.len() {
                if let Some(tab_id) = self.app.public_tab_id(workspace_index, tab_index) {
                    tab_workspace_ids.insert(tab_id, workspace_id.clone());
                }
            }
        }
        ClientShellTopology {
            focused_workspace_id,
            fallback_workspace_id,
            active_tab_ids,
            tab_workspace_ids,
        }
    }

    pub(super) fn reconcile_client_shell_locations(&mut self) {
        if self.app.state.popup_pane.is_none() {
            self.popup_owner_tab_id = None;
        } else if self
            .popup_owner_tab_id
            .as_deref()
            .is_some_and(|tab_id| self.app.parse_tab_id(tab_id).is_none())
        {
            self.popup_owner_tab_id = None;
            self.app.close_popup_pane();
        } else if self.popup_owner_tab_id.is_none() {
            self.popup_owner_tab_id = self
                .default_shell_target()
                .and_then(|target| self.tab_id_for_target(target));
        }
        let topology = self.client_shell_topology();
        let live_clients = self.clients.keys().copied().collect::<HashSet<_>>();
        self.tab_geometry_controllers.retain(|tab_id, client_id| {
            topology.tab_workspace_ids.contains_key(tab_id) && live_clients.contains(client_id)
        });
        for client in self
            .clients
            .values_mut()
            .filter(|client| client.is_shell_client())
        {
            let location = client.shell_location.get_or_insert_with(|| {
                crate::server::clients::ClientShellLocation {
                    focused_workspace_id: topology.focused_workspace_id.clone(),
                    active_tab_ids: topology.active_tab_ids.clone(),
                }
            });
            location.reconcile(&topology);
        }
    }

    pub(super) fn focus_all_shell_clients_on_default_target(&mut self) {
        let Some(target) = self.default_shell_target() else {
            return;
        };
        let workspace_id = self.app.public_workspace_id(target.workspace_index);
        let Some(tab_id) = self.tab_id_for_target(target) else {
            return;
        };
        let focus_before = self.shell_focus_targets();
        let focused_tabs_before = self.focused_shell_tabs();
        for client in self
            .clients
            .values_mut()
            .filter(|client| client.is_shell_client())
        {
            if let Some(location) = client.shell_location.as_mut() {
                location.focus_tab(workspace_id.clone(), tab_id.clone());
            }
        }
        let (lost, gained) =
            self.shell_location_focus_transitions(focus_before, &focused_tabs_before);
        self.app.accept_current_focus_with_api_events();
        self.send_shell_focus_transitions(&lost, &gained);
    }

    pub(super) fn focus_shell_client_on_tab(&mut self, client_id: u64, tab_id: &str) -> bool {
        let Some((workspace_index, _)) = self.app.parse_tab_id(tab_id) else {
            return false;
        };
        let workspace_id = self.app.public_workspace_id(workspace_index);
        let Some(client) = self.clients.get_mut(&client_id) else {
            return false;
        };
        let Some(location) = client.shell_location.as_mut() else {
            return false;
        };
        location.focus_tab(workspace_id, tab_id.to_owned());
        true
    }

    fn set_default_shell_target_from_client(&mut self, client_id: u64) -> bool {
        let Some(target) = self.shell_target_for_client(client_id) else {
            return false;
        };
        if self.default_shell_target() == Some(target) {
            return false;
        }
        self.app
            .state
            .switch_workspace_tab(target.workspace_index, target.tab_index)
    }

    fn focus_shell_client_on_default_target(&mut self, client_id: u64) -> bool {
        let Some(tab_id) = self
            .default_shell_target()
            .and_then(|target| self.tab_id_for_target(target))
        else {
            return false;
        };
        self.focus_shell_client_on_tab(client_id, &tab_id)
    }

    fn shell_locations_may_need_reconcile(method: &api::schema::Method) -> bool {
        use api::schema::Method;

        matches!(
            method,
            Method::CommandInvoke(_)
                | Method::PaneClose(_)
                | Method::PaneEditScrollback(_)
                | Method::PaneMove(_)
                | Method::PaneSplit(_)
                | Method::TabClose(_)
                | Method::TabCreate(_)
                | Method::WorkspaceClose(_)
                | Method::WorkspaceCreate(_)
                | Method::WorktreeCreate(_)
                | Method::WorktreeOpen(_)
                | Method::WorktreeRemove(_)
        )
    }

    fn shell_endpoint_claims_geometry(method: &api::schema::Method) -> bool {
        use api::schema::Method;

        matches!(
            method,
            Method::AgentFocus(_)
                | Method::CommandInvoke(_)
                | Method::LayoutSetSplitRatio(_)
                | Method::PaneClose(_)
                | Method::PaneCopyMotion(_)
                | Method::PaneCopySearch(_)
                | Method::PaneEditScrollback(_)
                | Method::PaneFocus(_)
                | Method::PaneFocusDirection(_)
                | Method::PaneInputSet(_)
                | Method::PaneLinkActivate(_)
                | Method::PaneLinkResolve(_)
                | Method::PaneRename(_)
                | Method::PaneResize(_)
                | Method::PaneScroll(_)
                | Method::PaneClear(_)
                | Method::PaneSplit(_)
                | Method::PaneSwap(_)
                | Method::PaneZoom(_)
                | Method::TabClose(_)
                | Method::TabCreate(_)
                | Method::TabFocus(_)
                | Method::TabMove(_)
                | Method::TabRename(_)
                | Method::WorkspaceClose(_)
                | Method::WorkspaceCreate(_)
                | Method::WorkspaceFocus(_)
                | Method::WorkspaceMove(_)
                | Method::WorkspaceMoveBlock(_)
                | Method::WorkspaceRename(_)
                | Method::WorktreeCreate(_)
                | Method::WorktreeOpen(_)
                | Method::WorktreeRemove(_)
        )
    }

    fn public_request_may_change_geometry(method: &api::schema::Method) -> bool {
        use api::schema::Method;

        matches!(
            method,
            Method::AgentFocus(_)
                | Method::CommandInvoke(_)
                | Method::LayoutSetSplitRatio(_)
                | Method::PaneClose(_)
                | Method::PaneEditScrollback(_)
                | Method::PaneFocus(_)
                | Method::PaneFocusDirection(_)
                | Method::PaneResize(_)
                | Method::PaneSplit(_)
                | Method::PaneSwap(_)
                | Method::PaneZoom(_)
                | Method::TabClose(_)
                | Method::TabCreate(_)
                | Method::TabFocus(_)
                | Method::WorkspaceClose(_)
                | Method::WorkspaceCreate(_)
                | Method::WorkspaceFocus(_)
                | Method::WorktreeCreate(_)
                | Method::WorktreeOpen(_)
                | Method::WorktreeRemove(_)
        )
    }

    pub(super) fn deferred_endpoint_navigation_tab_id(response: &[u8]) -> Option<String> {
        let response = serde_json::from_slice::<serde_json::Value>(response).ok()?;
        if !matches!(
            response.pointer("/result/type")?.as_str()?,
            "worktree_created" | "worktree_opened"
        ) {
            return None;
        }
        response
            .pointer("/result/tab/tab_id")?
            .as_str()
            .map(str::to_owned)
    }

    fn apply_shell_navigation_request(
        &mut self,
        client_id: u64,
        method: &api::schema::Method,
    ) -> bool {
        match method {
            api::schema::Method::WorkspaceFocus(target) => {
                let Some(workspace_index) = self.app.parse_workspace_id(&target.workspace_id)
                else {
                    return false;
                };
                let workspace_id = self.app.public_workspace_id(workspace_index);
                let Some(client) = self.clients.get_mut(&client_id) else {
                    return false;
                };
                let Some(location) = client.shell_location.as_mut() else {
                    return false;
                };
                location.focus_workspace(workspace_id);
                true
            }
            api::schema::Method::TabFocus(target) => {
                self.focus_shell_client_on_tab(client_id, &target.tab_id)
            }
            api::schema::Method::PaneFocus(target) => self
                .app
                .parse_pane_id(&target.pane_id)
                .and_then(|(workspace_index, pane_id)| {
                    let tab_index = self.app.state.workspaces[workspace_index]
                        .find_tab_index_for_pane(pane_id)?;
                    self.app.public_tab_id(workspace_index, tab_index)
                })
                .is_some_and(|tab_id| self.focus_shell_client_on_tab(client_id, &tab_id)),
            api::schema::Method::CommandInvoke(params) => params
                .tab_id
                .as_deref()
                .is_some_and(|tab_id| self.focus_shell_client_on_tab(client_id, tab_id)),
            _ => false,
        }
    }

    fn focus_target_for_surface(
        &self,
        target: crate::ui::TabSurfaceTarget,
    ) -> Option<ShellFocusTarget> {
        let pane_id = self
            .app
            .state
            .workspaces
            .get(target.workspace_index)?
            .tabs
            .get(target.tab_index)?
            .layout
            .focused();
        Some(ShellFocusTarget {
            tab_id: self.tab_id_for_target(target)?,
            workspace_index: target.workspace_index,
            pane_id,
        })
    }

    pub(super) fn shell_focus_target(&self, client_id: u64) -> Option<ShellFocusTarget> {
        self.focus_target_for_surface(self.shell_target_for_client(client_id)?)
    }

    pub(super) fn focused_shell_tabs(&self) -> HashSet<String> {
        self.clients
            .iter()
            .filter(|(_, client)| {
                client.is_active_shell_client() && client.outer_terminal_focus == Some(true)
            })
            .filter_map(|(&client_id, _)| self.shell_tab_id_for_client(client_id))
            .collect()
    }

    pub(super) fn shell_focus_targets(&self) -> Vec<(u64, Option<ShellFocusTarget>)> {
        self.clients
            .iter()
            .filter(|(_, client)| client.is_active_shell_client())
            .map(|(&client_id, _)| (client_id, self.shell_focus_target(client_id)))
            .collect()
    }

    pub(super) fn send_shell_focus_target(
        &self,
        target: &ShellFocusTarget,
        event: crate::ghostty::FocusEvent,
    ) {
        self.app
            .send_pane_focus_event(target.workspace_index, target.pane_id, event);
    }

    fn shell_location_focus_transitions(
        &self,
        focus_before: Vec<(u64, Option<ShellFocusTarget>)>,
        focused_tabs_before: &HashSet<String>,
    ) -> (
        HashMap<String, ShellFocusTarget>,
        HashMap<String, ShellFocusTarget>,
    ) {
        let focused_tabs_after = self.focused_shell_tabs();
        let mut lost = HashMap::<String, ShellFocusTarget>::new();
        let mut gained = HashMap::<String, ShellFocusTarget>::new();
        for (client_id, before) in focus_before {
            let after = self.shell_focus_target(client_id);
            let (lost_target, gained_target) = classify_shell_focus_transition(
                before.as_ref(),
                after.as_ref(),
                focused_tabs_before,
                &focused_tabs_after,
            );
            if let Some(target) = lost_target {
                lost.entry(target.tab_id.clone())
                    .or_insert_with(|| target.clone());
            }
            if let Some(target) = gained_target {
                gained
                    .entry(target.tab_id.clone())
                    .or_insert_with(|| target.clone());
            }
        }
        (lost, gained)
    }

    fn send_shell_focus_transitions(
        &self,
        lost: &HashMap<String, ShellFocusTarget>,
        gained: &HashMap<String, ShellFocusTarget>,
    ) {
        for target in lost.values() {
            self.send_shell_focus_target(target, crate::ghostty::FocusEvent::Lost);
        }
        for target in gained.values() {
            self.send_shell_focus_target(target, crate::ghostty::FocusEvent::Gained);
        }
    }

    pub(super) fn finish_shell_location_reconciliation(
        &mut self,
        focus_before: Vec<(u64, Option<ShellFocusTarget>)>,
        focused_tabs_before: &HashSet<String>,
    ) {
        let (lost, gained) =
            self.shell_location_focus_transitions(focus_before, focused_tabs_before);
        self.app.accept_current_focus_without_events();
        self.send_shell_focus_transitions(&lost, &gained);
    }

    pub(super) fn send_shell_navigation_focus_events(
        &self,
        before: Option<&ShellFocusTarget>,
        after: Option<&ShellFocusTarget>,
        focused_tabs_before: &HashSet<String>,
        focused_tabs_after: &HashSet<String>,
    ) {
        let (lost, gained) =
            classify_shell_focus_transition(before, after, focused_tabs_before, focused_tabs_after);
        if let Some(target) = lost {
            self.send_shell_focus_target(target, crate::ghostty::FocusEvent::Lost);
        }
        if let Some(target) = gained {
            self.send_shell_focus_target(target, crate::ghostty::FocusEvent::Gained);
        }
    }

    pub(super) fn shell_client_views_pane(
        &self,
        client_id: u64,
        workspace_index: usize,
        pane_id: crate::layout::PaneId,
    ) -> bool {
        let Some(target) = self.shell_target_for_client(client_id) else {
            return false;
        };
        if target.workspace_index != workspace_index {
            return false;
        }
        let Some(tab) = self
            .app
            .state
            .workspaces
            .get(workspace_index)
            .and_then(|workspace| workspace.tabs.get(target.tab_index))
        else {
            return false;
        };
        if tab.zoomed {
            tab.layout.focused() == pane_id
        } else {
            tab.layout.pane_ids().contains(&pane_id)
        }
    }

    fn finish_shell_tab_geometry_change(&mut self, start_pending_agent_resumes: bool) {
        for client in self.clients.values_mut() {
            client.request_recompute();
        }
        if !start_pending_agent_resumes {
            self.app.pending_agent_resume_deadline = None;
            return;
        }
        let now = Instant::now();
        self.app.sync_pending_agent_resume_deadline(now);
        if self
            .app
            .start_pending_agent_resumes(now, self.app.pending_agent_resume_due(now))
        {
            for client in self.clients.values_mut() {
                client.request_recompute();
            }
        }
    }

    pub(super) fn apply_shell_tab_geometry(
        &mut self,
        client_id: u64,
        start_pending_agent_resumes: bool,
    ) -> bool {
        let Some(target) = self.shell_target_for_client(client_id) else {
            return false;
        };
        self.apply_shell_tab_geometry_to_target(client_id, target, start_pending_agent_resumes)
    }

    fn apply_shell_tab_geometry_to_target(
        &mut self,
        client_id: u64,
        target: crate::ui::TabSurfaceTarget,
        start_pending_agent_resumes: bool,
    ) -> bool {
        if !self.resize_shell_tab_geometry_to_target(client_id, target) {
            return false;
        }
        self.finish_shell_tab_geometry_change(start_pending_agent_resumes);
        true
    }

    fn resize_shell_tab_geometry_to_target(
        &mut self,
        client_id: u64,
        target: crate::ui::TabSurfaceTarget,
    ) -> bool {
        let Some(client) = self.clients.get(&client_id) else {
            return false;
        };
        let (cols, rows) = client.terminal_size;
        let cell_size = if client.cell_size.is_known() {
            client.cell_size
        } else {
            crate::kitty_graphics::HostCellSize::default()
        };
        let area = Rect::new(0, 0, cols, rows);
        if self.app_client_count() == 1 {
            for (workspace_index, workspace) in self.app.state.workspaces.iter().enumerate() {
                for tab_index in 0..workspace.tabs.len() {
                    crate::ui::resize_tab_surface(
                        &self.app.state,
                        &self.app.terminal_runtimes,
                        workspace_index,
                        tab_index,
                        area,
                        cell_size,
                    );
                }
            }
        } else {
            crate::ui::compute_tab_surface_for(
                &self.app.state,
                &self.app.terminal_runtimes,
                Some(target),
                area,
                true,
                cell_size,
            );
        }
        if self
            .popup_owner_tab_id
            .as_deref()
            .is_some_and(|owner| self.tab_id_for_target(target).as_deref() == Some(owner))
        {
            let _ = resize_popup_runtime(&self.app, Rect::new(0, 0, cols, rows), cell_size);
        }
        true
    }

    pub(super) fn resize_tabs_for_only_shell_client(
        &mut self,
        start_pending_agent_resumes: bool,
    ) -> bool {
        let active_shell_count = self
            .clients
            .values()
            .filter(|client| client.is_active_shell_client() && client.writer.is_some())
            .count();
        if active_shell_count != 1 {
            return false;
        }
        let Some(client_id) = self.clients.iter().find_map(|(&client_id, client)| {
            (client.is_active_shell_client() && client.writer.is_some()).then_some(client_id)
        }) else {
            return false;
        };
        self.apply_shell_tab_geometry(client_id, start_pending_agent_resumes)
    }

    pub(super) fn reapply_controlled_shell_tab_geometry(
        &mut self,
        start_pending_agent_resumes: bool,
    ) -> bool {
        let mut viewed_tabs = HashMap::<String, Vec<u64>>::new();
        for (&client_id, client) in &self.clients {
            if !client.is_active_shell_client() || client.writer.is_none() {
                continue;
            }
            let Some(tab_id) = self.shell_tab_id_for_client(client_id) else {
                continue;
            };
            viewed_tabs.entry(tab_id).or_default().push(client_id);
        }
        for viewers in viewed_tabs.values_mut() {
            viewers.sort_unstable();
        }
        for (tab_id, viewers) in viewed_tabs {
            let controller_is_viewing = self
                .tab_geometry_controllers
                .get(&tab_id)
                .is_some_and(|controller| viewers.contains(controller));
            if !controller_is_viewing {
                self.tab_geometry_controllers.insert(tab_id, viewers[0]);
            }
        }

        if self.resize_tabs_for_only_shell_client(start_pending_agent_resumes) {
            return true;
        }

        let mut controlled_tabs = self
            .tab_geometry_controllers
            .iter()
            .filter_map(|(tab_id, &client_id)| {
                self.app
                    .parse_tab_id(tab_id)
                    .map(|(workspace_index, tab_index)| {
                        (
                            tab_id.clone(),
                            client_id,
                            crate::ui::TabSurfaceTarget {
                                workspace_index,
                                tab_index,
                            },
                        )
                    })
            })
            .collect::<Vec<_>>();
        controlled_tabs.sort_unstable_by(|left, right| left.0.cmp(&right.0));
        let mut reapplied = false;
        for (_, client_id, target) in controlled_tabs {
            reapplied |= self.resize_shell_tab_geometry_to_target(client_id, target);
        }
        if reapplied {
            self.finish_shell_tab_geometry_change(start_pending_agent_resumes);
        }
        reapplied
    }

    pub(super) fn claim_shell_tab_geometry(
        &mut self,
        client_id: u64,
        start_pending_agent_resumes: bool,
    ) -> bool {
        if !self
            .clients
            .get(&client_id)
            .is_some_and(|client| client.shell_surface_active)
        {
            return false;
        }
        let Some(tab_id) = self.shell_tab_id_for_client(client_id) else {
            return false;
        };
        if self.tab_geometry_controllers.insert(tab_id, client_id) == Some(client_id) {
            return false;
        }
        self.apply_shell_tab_geometry(client_id, start_pending_agent_resumes)
    }

    pub(super) fn claim_unowned_shell_tab_geometry(
        &mut self,
        client_id: u64,
        start_pending_agent_resumes: bool,
    ) -> bool {
        if !self
            .clients
            .get(&client_id)
            .is_some_and(|client| client.shell_surface_active)
        {
            return false;
        }
        let Some(tab_id) = self.shell_tab_id_for_client(client_id) else {
            return false;
        };
        if self.tab_geometry_controllers.contains_key(&tab_id) {
            return false;
        }
        self.tab_geometry_controllers.insert(tab_id, client_id);
        self.apply_shell_tab_geometry(client_id, start_pending_agent_resumes)
    }

    pub(super) fn resize_shell_tab_if_controller(
        &mut self,
        client_id: u64,
        start_pending_agent_resumes: bool,
    ) -> bool {
        if !self
            .clients
            .get(&client_id)
            .is_some_and(|client| client.shell_surface_active)
        {
            return false;
        }
        let Some(tab_id) = self.shell_tab_id_for_client(client_id) else {
            return false;
        };
        if self.tab_geometry_controllers.get(&tab_id) != Some(&client_id) {
            return false;
        }
        self.apply_shell_tab_geometry(client_id, start_pending_agent_resumes)
    }

    pub(super) fn shell_geometry_controller_for_terminal(
        &self,
        terminal_id: &str,
    ) -> Option<(u64, crate::ui::TabSurfaceTarget)> {
        let target = if self
            .app
            .state
            .popup_pane
            .as_ref()
            .is_some_and(|popup| popup.terminal_id.as_str() == terminal_id)
        {
            self.popup_owner_tab_id
                .as_deref()
                .and_then(|tab_id| self.app.parse_tab_id(tab_id))
                .map(|(workspace_index, tab_index)| crate::ui::TabSurfaceTarget {
                    workspace_index,
                    tab_index,
                })?
        } else {
            self.app.state.workspaces.iter().enumerate().find_map(
                |(workspace_index, workspace)| {
                    workspace
                        .tabs
                        .iter()
                        .enumerate()
                        .find_map(|(tab_index, tab)| {
                            tab.panes
                                .values()
                                .any(|pane| pane.attached_terminal_id.as_str() == terminal_id)
                                .then_some(crate::ui::TabSurfaceTarget {
                                    workspace_index,
                                    tab_index,
                                })
                        })
                },
            )?
        };
        let tab_id = self.tab_id_for_target(target)?;
        self.tab_geometry_controllers
            .get(&tab_id)
            .copied()
            .map(|client_id| (client_id, target))
    }

    pub(super) fn restore_shell_tab_geometry(
        &mut self,
        client_id: u64,
        target: crate::ui::TabSurfaceTarget,
    ) -> bool {
        self.apply_shell_tab_geometry_to_target(client_id, target, true)
    }

    /// Applies a public socket request, including its session-wide focus projection.
    pub(super) fn handle_api_request_with_shutdown_check(
        &mut self,
        mut msg: api::ApiRequestMessage,
    ) -> bool {
        let target_before = self.default_shell_target();
        let popup_before = self.app.state.popup_pane.is_some();
        let method_claims_geometry = Self::public_request_may_change_geometry(&msg.request.method);
        let explicit_public_focus_target = match &msg.request.method {
            api::schema::Method::WorkspaceFocus(params) => self
                .app
                .parse_workspace_id(&params.workspace_id)
                .and_then(|workspace_index| {
                    let workspace = self.app.state.workspaces.get(workspace_index)?;
                    Some(crate::ui::TabSurfaceTarget {
                        workspace_index,
                        tab_index: workspace.active_tab_index(),
                    })
                }),
            api::schema::Method::TabFocus(params) => {
                self.app
                    .parse_tab_id(&params.tab_id)
                    .map(|(workspace_index, tab_index)| crate::ui::TabSurfaceTarget {
                        workspace_index,
                        tab_index,
                    })
            }
            api::schema::Method::PaneFocus(params) => self
                .app
                .parse_pane_id(&params.pane_id)
                .and_then(|(workspace_index, pane_id)| {
                    let workspace = self.app.state.workspaces.get(workspace_index)?;
                    Some(crate::ui::TabSurfaceTarget {
                        workspace_index,
                        tab_index: workspace.find_tab_index_for_pane(pane_id)?,
                    })
                }),
            _ => None,
        };
        let agent_focus_target = match &msg.request.method {
            api::schema::Method::AgentFocus(params) => Some(params.target.clone()),
            _ => None,
        };
        let create_focus_requested = match &msg.request.method {
            api::schema::Method::WorkspaceCreate(params) => params.focus,
            api::schema::Method::TabCreate(params) => params.focus,
            _ => false,
        };
        let inspect_pane_move = matches!(
            &msg.request.method,
            api::schema::Method::PaneMove(params) if params.focus
        );
        let response_proxy = (agent_focus_target.is_some() || inspect_pane_move).then(|| {
            let (proxy_tx, proxy_rx) = std::sync::mpsc::channel();
            let original = std::mem::replace(&mut msg.respond_to, proxy_tx);
            (original, proxy_rx)
        });
        let reconcile = Self::shell_locations_may_need_reconcile(&msg.request.method);
        let changed = self.handle_api_request_with_shutdown_check_inner(msg, false, false);
        let proxied_result = forward_proxied_api_response(response_proxy);
        let proxied_request_succeeded = proxied_result.is_some();
        // Same-tab and zoomed moves succeed without moving or requesting focus.
        let pane_move_focus_succeeded = inspect_pane_move
            && matches!(
                &proxied_result,
                Some(api::schema::ResponseResult::PaneMove { move_result }) if move_result.changed
            );
        let successful_agent_focus_target = proxied_request_succeeded
            .then(|| {
                agent_focus_target.as_deref().and_then(|target| {
                    self.app.resolve_agent_target(target).ok().map(|resolved| {
                        crate::ui::TabSurfaceTarget {
                            workspace_index: resolved.ws_idx,
                            tab_index: resolved.tab_idx,
                        }
                    })
                })
            })
            .flatten();
        let target_changed = self.default_shell_target() != target_before;
        let explicit_focus_succeeded = successful_agent_focus_target
            .or(explicit_public_focus_target)
            .is_some_and(|target| self.default_shell_target() == Some(target));
        let public_focus_succeeded = explicit_focus_succeeded
            || (create_focus_requested && target_changed)
            || pane_move_focus_succeeded;
        if public_focus_succeeded {
            self.focus_all_shell_clients_on_default_target();
        }
        if reconcile
            || target_changed
            || pane_move_focus_succeeded
            || self.app.state.popup_pane.is_some() != popup_before
        {
            self.reconcile_client_shell_locations();
        }
        let geometry_changed =
            method_claims_geometry && self.reapply_controlled_shell_tab_geometry(false);
        changed | geometry_changed
    }

    /// Routes a client-shell-lane request through the audit journal the way the
    /// socket layer does for every API connection: the TUI is the user, so the
    /// actor is `Actor::User`. Only methods the journal records are bridged; the
    /// reply is journaled before it reaches the client. A request that is never
    /// answered drops its sender and leaves no record, like a disconnected caller.
    fn journal_client_shell_request(&self, msg: api::ApiRequestMessage) -> api::ApiRequestMessage {
        let api::ApiRequestMessage {
            request,
            respond_to,
            response_write_complete,
        } = msg;
        let Some(pending) = self.app.security.audit().begin(&request.method) else {
            return api::ApiRequestMessage {
                request,
                respond_to,
                response_write_complete,
            };
        };
        let (journaled, received) = std::sync::mpsc::channel::<String>();
        // Shared so the bridge can hand the client's sender back if it never starts.
        let forwarded = std::sync::Arc::new(std::sync::Mutex::new(Some(respond_to)));
        let bridge_forwarded = forwarded.clone();
        let spawn = std::thread::Builder::new()
            .name("orbix-client-shell-audit".into())
            .spawn(move || {
                if let Ok(response) = received.recv() {
                    let result = api::api_response_result(&response);
                    let outcome = if result.outcome == "ok" {
                        crate::security::audit::Outcome::Ok
                    } else {
                        crate::security::audit::Outcome::Error
                    };
                    let error = (result.outcome != "ok").then_some(result.code).flatten();
                    pending.finish(
                        crate::security::audit::Actor::User,
                        outcome,
                        error.as_deref(),
                    );
                    let mut slot = bridge_forwarded
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some(respond_to) = slot.take() {
                        let _ = respond_to.send(response);
                    }
                }
            });
        let respond_to = if spawn.is_ok() {
            journaled
        } else {
            // The bridge never started, so the sender is still here: without the
            // bridge the reply must still reach the client, and the record is
            // lost, which the server log notes.
            tracing::warn!("client shell audit bridge could not start; request not journaled");
            let mut slot = forwarded
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            slot.take().unwrap_or(journaled)
        };
        api::ApiRequestMessage {
            request,
            respond_to,
            response_write_complete,
        }
    }

    /// A ratio request of a split drag joins the drag's one journal line instead
    /// of the per-request bridge: its record stays open until the drag is quiet.
    fn journal_split_ratio_request(
        &mut self,
        key: SplitRatioKey,
        msg: api::ApiRequestMessage,
    ) -> api::ApiRequestMessage {
        let mut open = self.pending_split_ratio.take();
        // A drag on another border: the previous record is written now; a reply
        // its helper is still waiting for is given a moment to land first.
        let previous_outcome = open.as_mut().and_then(|pending| {
            pending.take_outcome_after(if pending.reply.is_none() {
                QUIET
            } else {
                Duration::ZERO
            })
        });
        let (journal, finished) = SplitRatioJournal::open(
            open.map(|pending| pending.journal),
            key,
            &msg.request.method,
            Instant::now(),
            |method| self.app.security.audit().begin(method),
        );
        if let Some(mut finished) = finished {
            // A drag on another border: the open line is the previous drag's last word.
            if let Some((outcome, error)) = previous_outcome {
                finished.set_outcome(outcome, error);
            }
            finished.write();
        }
        let Some(journal) = journal else {
            return self.journal_client_shell_request(msg);
        };
        let (respond_to, reply) = std::sync::mpsc::channel();
        self.pending_split_ratio = Some(PendingSplitRatio {
            journal,
            outcome: Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new())),
            reply: Some(reply),
            client: msg.respond_to.clone(),
        });
        api::ApiRequestMessage {
            request: msg.request,
            respond_to,
            response_write_complete: msg.response_write_complete,
        }
    }

    /// After the request was dispatched: a reply that arrived goes to the client
    /// at once; one still pending is forwarded by a helper.
    fn settle_split_ratio_reply(&mut self) {
        let Some(mut pending) = self.pending_split_ratio.take() else {
            return;
        };
        match pending.reply.take() {
            Some(reply) => match reply.try_recv() {
                Ok(response) => {
                    PendingSplitRatio::deliver(response, &pending.outcome, &pending.client);
                    // The reply arrived during the dispatch, as it usually does: the
                    // record stays open for the rest of the drag.
                    self.pending_split_ratio = Some(pending);
                }
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    // A helper forwards the late reply. The receiver sits behind a
                    // lock so that a helper that cannot start leaves it here.
                    let reply = Arc::new(std::sync::Mutex::new(Some(reply)));
                    let helper = {
                        let reply = Arc::clone(&reply);
                        let outcome = Arc::clone(&pending.outcome);
                        let client = pending.client.clone();
                        std::thread::Builder::new()
                            .name("orbix-split-ratio-reply".into())
                            .spawn(move || {
                                let reply = reply.lock().unwrap_or_else(|p| p.into_inner()).take();
                                if let Some(Ok(response)) = reply.map(|reply| reply.recv()) {
                                    PendingSplitRatio::deliver(response, &outcome, &client);
                                }
                            })
                    };
                    if let Err(err) = helper {
                        // No helper thread: the reply is awaited here, and the
                        // record is written at once rather than dropped with it.
                        warn!(error = %err, "could not start the split-ratio reply helper");
                        let taken = reply.lock().unwrap_or_else(|p| p.into_inner()).take();
                        if let Some(Ok(response)) = taken.map(|reply| reply.recv()) {
                            PendingSplitRatio::deliver(response, &pending.outcome, &pending.client);
                        }
                        self.pending_split_ratio = Some(pending);
                        self.flush_split_ratio_journal(Duration::ZERO);
                        return;
                    }
                    self.pending_split_ratio = Some(pending);
                }
                // Never answered: no record, like the bridge of any other request.
                Err(std::sync::mpsc::TryRecvError::Disconnected) => {}
            },
            // A helper already waits for the reply.
            None => self.pending_split_ratio = Some(pending),
        }
    }

    /// Writes the drag's journal line once no ratio followed for a while. A
    /// reply still on its way is waited for, so a late success is not recorded
    /// as `no_response`.
    pub(super) fn flush_due_split_ratio_journal(&mut self, now: Instant) {
        if self
            .pending_split_ratio
            .as_ref()
            .is_some_and(|pending| pending.journal.is_due(now))
        {
            self.flush_split_ratio_journal(QUIET);
        }
    }

    /// Writes the open journal line, waiting up to `wait` for a reply a helper
    /// is still waiting for.
    pub(super) fn flush_split_ratio_journal(&mut self, wait: Duration) {
        let Some(mut pending) = self.pending_split_ratio.take() else {
            return;
        };
        let outcome = pending.take_outcome_after(wait);
        let mut journal = pending.journal;
        if let Some((outcome, error)) = outcome {
            journal.set_outcome(outcome, error);
        }
        journal.write();
    }

    pub(super) fn handle_client_shell_api_request(
        &mut self,
        client_id: u64,
        msg: api::ApiRequestMessage,
    ) -> bool {
        let msg = match SplitRatioJournal::key(client_id, &msg.request.method) {
            Some(key) => self.journal_split_ratio_request(key, msg),
            None => self.journal_client_shell_request(msg),
        };
        let focus_before = self.shell_focus_target(client_id);
        let focused_tabs_before = self.focused_shell_tabs();
        let method_claims_geometry = Self::shell_endpoint_claims_geometry(&msg.request.method);
        let reconcile = Self::shell_locations_may_need_reconcile(&msg.request.method);
        let all_focus_before = reconcile.then(|| self.shell_focus_targets());
        let navigation_changed =
            self.apply_shell_navigation_request(client_id, &msg.request.method);
        self.set_default_shell_target_from_client(client_id);
        let popup_before = self.app.state.popup_pane.is_some();
        let popup_owner = self.shell_tab_id_for_client(client_id);
        let changed = self.handle_api_request_with_shutdown_check_inner(msg, false, true);
        self.settle_split_ratio_reply();
        self.focus_shell_client_on_default_target(client_id);
        if !popup_before && self.app.state.popup_pane.is_some() {
            self.popup_owner_tab_id = popup_owner;
        }
        if reconcile || self.app.state.popup_pane.is_some() != popup_before {
            self.reconcile_client_shell_locations();
        }
        let focus_after = self.shell_focus_target(client_id);
        if let Some(all_focus_before) = all_focus_before {
            self.finish_shell_location_reconciliation(all_focus_before, &focused_tabs_before);
        } else {
            let focused_tabs_after = self.focused_shell_tabs();
            self.app.accept_current_focus_without_events();
            self.send_shell_navigation_focus_events(
                focus_before.as_ref(),
                focus_after.as_ref(),
                &focused_tabs_before,
                &focused_tabs_after,
            );
        }
        if focus_before != focus_after {
            if let Some(target) = focus_after {
                self.app
                    .emit_focus_api_events(target.workspace_index, target.pane_id);
            }
        }
        let geometry_changed = method_claims_geometry
            && if reconcile {
                self.reapply_controlled_shell_tab_geometry(false)
            } else {
                self.claim_shell_tab_geometry(client_id, false)
                    || self.resize_shell_tab_if_controller(client_id, false)
            };
        changed | navigation_changed | geometry_changed
    }
}

#[cfg(test)]
mod split_ratio_outcome_tests {
    use super::*;
    use crate::api::schema::{LayoutSetSplitRatioParams, Method};
    use crate::security::audit::AuditJournal;
    use std::time::Instant;

    /// An open record whose dispatch ended without a reply.
    fn pending() -> PendingSplitRatio {
        let method = Method::LayoutSetSplitRatio(LayoutSetSplitRatioParams {
            tab_id: None,
            pane_id: None,
            path: vec![],
            ratio: 0.5,
        });
        let dir = std::env::temp_dir().join(format!(
            "orbix-split-ratio-outcome-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let (journal, _) = SplitRatioJournal::open(
            None,
            (7, None, None, vec![]),
            &method,
            Instant::now(),
            |_| AuditJournal::open(dir).begin(&method),
        );
        let (_never_sent, reply) = std::sync::mpsc::channel::<String>();
        let (client, _client_rx) = std::sync::mpsc::channel();
        PendingSplitRatio {
            journal: journal.expect("an audited request opens a record"),
            outcome: Arc::new((std::sync::Mutex::new(None), std::sync::Condvar::new())),
            reply: Some(reply),
            client,
        }
    }

    #[test]
    fn a_flush_waits_for_a_late_reply_and_records_its_outcome() {
        let mut pending = pending();
        // The dispatch is over without a reply: a helper waits for it.
        let outcome = pending.outcome.clone();
        let client = pending.client.clone();
        pending.reply = None;
        let (_reply, receiver) = std::sync::mpsc::channel::<String>();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(80));
            let _ = receiver;
            PendingSplitRatio::deliver(
                r#"{"id":"x","result":{"type":"layout_split_ratio_set"}}"#.into(),
                &outcome,
                &client,
            );
        });
        assert_eq!(
            pending.take_outcome_after(Duration::ZERO),
            None,
            "without a wait the reply is not awaited"
        );
        let started = Instant::now();
        let recorded = pending.take_outcome_after(Duration::from_secs(2)).unwrap();
        assert_eq!(recorded, (Outcome::Ok, None));
        assert!(started.elapsed() >= Duration::from_millis(40));
    }

    #[test]
    fn a_reply_that_never_comes_ends_the_wait_at_its_bound() {
        let mut pending = pending();
        // A helper holds the reply channel; nothing will answer it.
        pending.reply = None;
        let started = Instant::now();
        assert_eq!(pending.take_outcome_after(Duration::from_millis(30)), None);
        assert!(started.elapsed() < Duration::from_millis(500));
    }
}
