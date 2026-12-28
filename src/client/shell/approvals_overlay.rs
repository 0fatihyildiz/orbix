//! The approvals inbox: every blocked agent of every connected endpoint in one
//! keyboard list, answered with one key per agent.
//!
//! Rows come from the endpoint snapshots, which every connection carries, so
//! the list spans all workspaces and machines. Dialog excerpts and classes
//! come from `approvals.list`, which the client sends to its active endpoint
//! on open, on refresh, and after every answer; other machines' rows show the
//! excerpt they had when they were last active. Keys go through
//! `approvals.answer`, which re-checks on the server that the agent is still
//! blocked and that the dialog still has the class the row shows.

use super::*;
use crate::api::schema::{
    AgentStatus, ApprovalAnswerKeys, ApprovalsAnswer, ApprovalsAnswerParams, ApprovalsListParams,
    Method, ResponseResult,
};

/// Excerpt lines shown under the selected row.
pub(super) const SELECTED_EXCERPT_LINES: usize = 6;

/// What a keypress answers: the kind's own "yes" or "no" keys, or one literal
/// key such as a numbered option.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ClientApprovalAnswer {
    Yes,
    No,
    Key(char),
}

impl ClientApprovalAnswer {
    fn label(self) -> &'static str {
        match self {
            Self::Yes => "yes",
            Self::No => "no",
            Self::Key(_) => "key",
        }
    }

    fn params(self, target: &str, class: Option<&str>) -> ApprovalsAnswerParams {
        ApprovalsAnswerParams {
            target: target.to_owned(),
            answer: match self {
                Self::Yes => Some(ApprovalsAnswer::Yes),
                Self::No => Some(ApprovalsAnswer::No),
                Self::Key(_) => None,
            },
            keys: match self {
                Self::Key(key) => Some(vec![key.to_string()]),
                _ => None,
            },
            option: None,
            class: class.map(str::to_owned),
        }
    }
}

/// One blocked agent.
#[derive(Debug, Clone)]
pub(super) struct ClientApprovalRow {
    pub(super) endpoint_id: ClientEndpointId,
    pub(super) machine: String,
    pub(super) pane_id: String,
    pub(super) name: Option<String>,
    pub(super) kind: Option<String>,
    pub(super) workspace: String,
    pub(super) class: Option<String>,
    pub(super) excerpt: String,
    pub(super) answer_keys: Option<ApprovalAnswerKeys>,
    pub(super) blocked_for_ms: Option<u64>,
}

impl ClientApprovalRow {
    /// The name to show: the agent's name, else its pane id.
    pub(super) fn label(&self) -> &str {
        self.name.as_deref().unwrap_or(&self.pane_id)
    }

    /// Whether this row's endpoint can be answered from here: only the active
    /// endpoint takes requests.
    pub(super) fn answerable_here(&self, active_endpoint_id: &ClientEndpointId) -> bool {
        &self.endpoint_id == active_endpoint_id
    }

    /// Whether the kind's own `answer` keys exist for this dialog.
    fn takes_answer(&self, answer: ClientApprovalAnswer) -> bool {
        match answer {
            ClientApprovalAnswer::Key(_) => true,
            ClientApprovalAnswer::Yes => self
                .answer_keys
                .as_ref()
                .is_some_and(|keys| !keys.yes.is_empty()),
            ClientApprovalAnswer::No => self
                .answer_keys
                .as_ref()
                .is_some_and(|keys| !keys.no.is_empty()),
        }
    }
}

#[derive(Debug, Default)]
pub(super) struct ClientApprovalsOverlay {
    /// Rows as last composed, longest-blocked first.
    pub(super) rows: Vec<ClientApprovalRow>,
    pub(super) selected: usize,
    /// An `approvals.list` request is in flight for the active endpoint.
    pub(super) loading: bool,
    /// The last outcome, shown under the list.
    pub(super) message: Option<String>,
    /// The answer `A` repeats over every row of the selected class.
    pub(super) last_answer: Option<ClientApprovalAnswer>,
}

impl ClientShellState {
    pub(super) fn open_approvals_overlay(&mut self, outcome: &mut ClientShellInput) {
        let previous = match self.overlay.take() {
            Some(ClientShellOverlay::Approvals(previous)) => Some(previous),
            _ => None,
        };
        let (selected, last_answer) = previous
            .map(|previous| (previous.selected, previous.last_answer))
            .unwrap_or((0, None));
        self.overlay = Some(ClientShellOverlay::Approvals(ClientApprovalsOverlay {
            rows: self.approval_rows(),
            selected,
            loading: false,
            message: None,
            last_answer,
        }));
        self.chrome_drag = None;
        self.queue_approvals_list(outcome);
        outcome.repaint = true;
    }

    /// Closes the inbox when it is open.
    pub(super) fn close_approvals_overlay(&mut self, outcome: &mut ClientShellInput) {
        if matches!(self.overlay, Some(ClientShellOverlay::Approvals(_))) {
            self.overlay = None;
            outcome.repaint = true;
        }
    }

    /// Asks the active endpoint for every blocked agent's dialog excerpt and
    /// class. A server without `approvals.list` keeps the snapshot rows.
    pub(super) fn queue_approvals_list(&mut self, outcome: &mut ClientShellInput) {
        let method = Method::ApprovalsList(ApprovalsListParams::default());
        if !self.endpoint_is_online(&self.active_endpoint_id) {
            self.set_approvals_message(format!(
                "{} is unavailable; showing the last known list",
                self.endpoint_label(&self.active_endpoint_id)
            ));
            return;
        }
        if !self.supports_endpoint_method(&method) {
            self.set_approvals_message(
                "This server does not support approvals.list yet; excerpts and answers need an updated server.",
            );
            return;
        }
        if let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_mut() {
            approvals.loading = true;
            approvals.message = None;
        }
        outcome.repaint = true;
        if !self.push_endpoint_method_with_kind(method, PendingEndpointKind::ApprovalsList, outcome)
        {
            if let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_mut() {
                approvals.loading = false;
            }
        }
    }

    fn set_approvals_message(&mut self, message: impl Into<String>) {
        if let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_mut() {
            approvals.message = Some(message.into());
            approvals.loading = false;
        }
    }

    /// Every blocked agent of every online endpoint with a snapshot,
    /// longest-blocked first, then by machine and pane.
    pub(super) fn approval_rows(&self) -> Vec<ClientApprovalRow> {
        let mut rows = Vec::new();
        for endpoint in &self.endpoints {
            let Some(snapshot) = endpoint.snapshot.as_deref() else {
                continue;
            };
            if endpoint.status != ClientEndpointStatus::Online {
                continue;
            }
            let details = self.approval_details.get(&endpoint.endpoint_id);
            for agent in &snapshot.agents {
                if agent.agent_status != AgentStatus::Blocked {
                    continue;
                }
                let detail = details.and_then(|details| details.get(&agent.pane_id));
                rows.push(ClientApprovalRow {
                    endpoint_id: endpoint.endpoint_id.clone(),
                    machine: endpoint.label.clone(),
                    pane_id: agent.pane_id.clone(),
                    name: agent.name.clone(),
                    kind: agent.agent.clone(),
                    workspace: snapshot
                        .workspaces
                        .iter()
                        .find(|workspace| workspace.workspace_id == agent.workspace_id)
                        .map_or(agent.workspace_id.as_str(), |workspace| {
                            workspace.label.as_str()
                        })
                        .to_owned(),
                    class: detail.and_then(|detail| detail.class.clone()),
                    excerpt: detail.map_or(String::new(), |detail| detail.excerpt.clone()),
                    answer_keys: detail.and_then(|detail| detail.answer_keys.clone()),
                    blocked_for_ms: detail.and_then(|detail| detail.blocked_for_ms),
                });
            }
        }
        rows.sort_by(|left, right| {
            let age = |row: &ClientApprovalRow| row.blocked_for_ms.unwrap_or(0);
            // Longest-blocked first; rows without a known age sort last.
            let known = |row: &ClientApprovalRow| row.blocked_for_ms.is_some();
            known(right)
                .cmp(&known(left))
                .then_with(|| age(right).cmp(&age(left)))
                .then_with(|| left.machine.cmp(&right.machine))
                .then_with(|| left.pane_id.cmp(&right.pane_id))
        });
        rows
    }

    /// Refreshes the rows of an open inbox from the current endpoint snapshots.
    pub(super) fn refresh_approvals_rows(&mut self) {
        let rows = self.approval_rows();
        let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_mut() else {
            return;
        };
        approvals.selected = approvals.selected.min(rows.len().saturating_sub(1));
        approvals.rows = rows;
    }

    pub(super) fn move_approvals_selection(&mut self, delta: isize) {
        let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_mut() else {
            return;
        };
        if approvals.rows.is_empty() {
            approvals.selected = 0;
            return;
        }
        approvals.selected = (approvals.selected as isize + delta)
            .clamp(0, approvals.rows.len().saturating_sub(1) as isize)
            as usize;
    }

    /// Selects the row at a rendered position, if any.
    pub(super) fn select_approval_at(&mut self, point: (u16, u16)) -> bool {
        let Some((_, index)) = self
            .hits
            .approvals_rows
            .iter()
            .find(|(rect, _)| contains(*rect, point))
            .copied()
        else {
            return false;
        };
        if let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_mut() {
            approvals.selected = index;
        }
        true
    }

    /// Answers the selected agent.
    pub(super) fn answer_selected_approval(
        &mut self,
        answer: ClientApprovalAnswer,
        outcome: &mut ClientShellInput,
    ) {
        let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_ref() else {
            return;
        };
        let Some(row) = approvals.rows.get(approvals.selected).cloned() else {
            return;
        };
        self.answer_approval_rows(&[row], answer, false, outcome);
    }

    /// `A`: answers every row with the selected row's class, the selected one
    /// included, with the answer that was last given in this inbox.
    pub(super) fn answer_same_class_approvals(&mut self, outcome: &mut ClientShellInput) {
        let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_ref() else {
            return;
        };
        let Some(row) = approvals.rows.get(approvals.selected) else {
            return;
        };
        let Some(answer) = approvals.last_answer else {
            self.set_approvals_message(
                "Answer one agent first; A repeats that key over every dialog of the same class.",
            );
            outcome.repaint = true;
            return;
        };
        let Some(class) = row.class.clone() else {
            self.set_approvals_message(
                "This dialog has no class, so there is nothing to match; answer it alone.",
            );
            outcome.repaint = true;
            return;
        };
        let rows: Vec<ClientApprovalRow> = approvals
            .rows
            .iter()
            .filter(|row| row.class.as_deref() == Some(class.as_str()))
            .cloned()
            .collect();
        self.answer_approval_rows(&rows, answer, true, outcome);
    }

    /// Sends one `approvals.answer` per row. Each request carries the row's
    /// class, so the server refuses a dialog that changed since the list; the
    /// rows are refreshed when the last answer comes back.
    fn answer_approval_rows(
        &mut self,
        rows: &[ClientApprovalRow],
        answer: ClientApprovalAnswer,
        same_class: bool,
        outcome: &mut ClientShellInput,
    ) {
        if rows
            .iter()
            .any(|row| !row.answerable_here(&self.active_endpoint_id))
        {
            let machine = rows
                .iter()
                .find(|row| !row.answerable_here(&self.active_endpoint_id))
                .map(|row| row.machine.as_str())
                .unwrap_or_default();
            self.set_approvals_message(format!(
                "{machine} is not the active machine; press enter to jump there, then open the inbox again to answer."
            ));
            outcome.repaint = true;
            return;
        }
        let unsupported = rows
            .iter()
            .filter(|row| !row.takes_answer(answer))
            .map(|row| row.label().to_owned())
            .collect::<Vec<_>>();
        if !unsupported.is_empty() {
            self.set_approvals_message(format!(
                "No known {} key for {}; press the dialog's option number instead.",
                answer.label(),
                unsupported.join(", ")
            ));
            outcome.repaint = true;
            return;
        }
        if let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_mut() {
            approvals.last_answer = Some(answer);
            approvals.loading = true;
            let labels = rows
                .iter()
                .map(|row| row.label())
                .take(3)
                .collect::<Vec<_>>()
                .join(", ");
            approvals.message = Some(if same_class {
                format!(
                    "Answered {} with {}: {}",
                    rows.len(),
                    answer.label(),
                    labels
                )
            } else {
                format!("Answered {labels} with {}", answer.label())
            });
            if rows.len() > 3 {
                approvals.message = Some(format!(
                    "{} …",
                    approvals.message.as_deref().unwrap_or_default()
                ));
            }
        }
        outcome.repaint = true;
        let mut sent = 0;
        for row in rows {
            if self.push_endpoint_method_with_kind(
                Method::ApprovalsAnswer(answer.params(&row.pane_id, row.class.as_deref())),
                PendingEndpointKind::ApprovalsAnswer {
                    endpoint_id: row.endpoint_id.clone(),
                    pane_id: row.pane_id.clone(),
                },
                outcome,
            ) {
                sent += 1;
            }
        }
        if sent == 0 {
            self.set_approvals_message("The answer could not be sent; refresh and try again.");
        }
    }

    /// Enter: focuses the agent's pane, switching to its machine first when
    /// the row is on another one, and closes the inbox.
    pub(super) fn jump_to_selected_approval(&mut self, outcome: &mut ClientShellInput) {
        let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_ref() else {
            return;
        };
        let Some(row) = approvals.rows.get(approvals.selected) else {
            return;
        };
        let row = row.clone();
        self.overlay = None;
        self.chrome_drag = None;
        outcome.repaint = true;
        if row.answerable_here(&self.active_endpoint_id) {
            self.push_endpoint_method(
                Method::PaneFocus(crate::api::schema::PaneTarget {
                    pane_id: row.pane_id,
                }),
                outcome,
            );
        } else if self.endpoint_is_online(&row.endpoint_id) {
            outcome.actions.push(ClientShellAction::ActivateEndpoint {
                endpoint_id: row.endpoint_id,
                target: Some(ClientEndpointFocusTarget::Pane(row.pane_id)),
            });
        } else {
            self.receive_endpoint_unavailable(format!(
                "{} is unavailable; cannot jump to {}",
                row.machine, row.pane_id
            ));
        }
    }

    /// Results of the inbox's own requests: a list replaces the active
    /// endpoint's details, an answer refreshes the list once all are in.
    pub(super) fn handle_approvals_endpoint_result(
        &mut self,
        kind: PendingEndpointKind,
        result: Result<ResponseResult, ClientShellEndpointError>,
    ) -> (bool, Vec<ClientShellAction>) {
        match kind {
            PendingEndpointKind::ApprovalsList => {
                if let Some(ClientShellOverlay::Approvals(approvals)) = self.overlay.as_mut() {
                    approvals.loading = false;
                }
                match result {
                    Ok(ResponseResult::ApprovalsList { approvals }) => {
                        let endpoint_id = self.active_endpoint_id.clone();
                        self.approval_details.insert(
                            endpoint_id,
                            approvals
                                .into_iter()
                                .map(|approval| (approval.pane_id.clone(), approval))
                                .collect(),
                        );
                        self.refresh_approvals_rows();
                    }
                    Ok(_) => {
                        self.set_approvals_message(
                            "The server returned an unexpected approvals list; update it and retry.",
                        );
                    }
                    Err(_) => {
                        self.set_approvals_message(
                            "The server did not answer approvals.list; the list may be stale.",
                        );
                    }
                }
                (true, Vec::new())
            }
            PendingEndpointKind::ApprovalsAnswer {
                endpoint_id,
                pane_id,
            } => {
                let refresh = !self.pending_approvals_answers();
                match result {
                    Ok(_) => {}
                    Err(error) => {
                        let name = self
                            .approval_rows()
                            .into_iter()
                            .find(|row| row.endpoint_id == endpoint_id && row.pane_id == pane_id)
                            .map(|row| row.label().to_owned())
                            .unwrap_or(pane_id);
                        self.set_approvals_message(format!("{name}: {}", error.message));
                    }
                }
                let mut actions = Vec::new();
                if refresh && matches!(self.overlay, Some(ClientShellOverlay::Approvals(_))) {
                    let mut deferred = ClientShellInput::default();
                    self.queue_approvals_list(&mut deferred);
                    actions = deferred.actions;
                }
                (true, actions)
            }
            _ => (false, Vec::new()),
        }
    }

    /// Whether an `approvals.answer` request is still outstanding.
    fn pending_approvals_answers(&self) -> bool {
        self.pending_requests
            .values()
            .any(|pending| matches!(pending.kind, PendingEndpointKind::ApprovalsAnswer { .. }))
    }

    /// Keys of the open inbox. Every key is consumed while it is open.
    pub(super) fn route_approvals_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) -> bool {
        if !matches!(self.overlay, Some(ClientShellOverlay::Approvals(_))) {
            return false;
        }
        let (code, modifiers) = crate::config::normalize_key_combo((key.code, key.modifiers));
        // `A` arrives as shift+a; any other modified key is swallowed by the inbox.
        let modifiers = modifiers.difference(crossterm::event::KeyModifiers::SHIFT);
        if !modifiers.is_empty() && code != KeyCode::Esc {
            return true;
        }
        match code {
            KeyCode::Esc => self.close_approvals_overlay(outcome),
            KeyCode::Up | KeyCode::Char('k') => {
                self.move_approvals_selection(-1);
                outcome.repaint = true;
            }
            KeyCode::Down | KeyCode::Char('j') => {
                self.move_approvals_selection(1);
                outcome.repaint = true;
            }
            KeyCode::PageUp => {
                self.move_approvals_selection(-8);
                outcome.repaint = true;
            }
            KeyCode::PageDown => {
                self.move_approvals_selection(8);
                outcome.repaint = true;
            }
            KeyCode::Home => {
                self.move_approvals_selection(isize::MIN / 2);
                outcome.repaint = true;
            }
            KeyCode::End => {
                self.move_approvals_selection(isize::MAX / 2);
                outcome.repaint = true;
            }
            KeyCode::Enter => self.jump_to_selected_approval(outcome),
            KeyCode::Char('y') => self.answer_selected_approval(ClientApprovalAnswer::Yes, outcome),
            KeyCode::Char('n') => self.answer_selected_approval(ClientApprovalAnswer::No, outcome),
            KeyCode::Char('A') => self.answer_same_class_approvals(outcome),
            KeyCode::Char('r') => self.queue_approvals_list(outcome),
            KeyCode::Char(digit @ '1'..='9') => {
                self.answer_selected_approval(ClientApprovalAnswer::Key(digit), outcome)
            }
            _ => {}
        }
        true
    }
}
