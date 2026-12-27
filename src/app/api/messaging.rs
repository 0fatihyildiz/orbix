//! `agent.send` and `agent.inbox`: in-memory agent-to-agent messaging.
//!
//! Messages are stored first, then submitted into the recipient pane through the
//! prompt-submission path when the recipient is settled. Queued messages are
//! delivered by [`App::deliver_pending_agent_messages`] on the next settle.

use std::time::{SystemTime, UNIX_EPOCH};

use crate::api::schema::{
    AgentBroadcastParams, AgentDelivery, AgentInboxParams, AgentMessage, AgentPromptParams,
    AgentSendParams, AgentSendResult, ErrorBody, ResponseResult,
};
use crate::app::agent_inbox::{AgentInbox, USER_IDENTITY, USER_INBOX_KEY};
use crate::app::App;
use crate::detect::AgentState;
use crate::terminal::TerminalState;

use super::responses::{encode_error, encode_error_body, encode_success};

/// Opening of the one-line header submitted ahead of every message body.
pub(crate) const MESSAGE_HEADER_PREFIX: &str = "[message from ";

/// The text a recipient agent sees: a one-line sender header, then the body.
pub(crate) fn message_submission(sender: &str, body: &str) -> String {
    format!("{MESSAGE_HEADER_PREFIX}{sender}] {body}")
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Where a stored message goes right now.
///
/// `blocked` is never injected (the text could answer an approval dialog), a
/// pending launch is not ready, and `working`/`unknown` only yield to an
/// explicit interrupt.
pub(crate) fn delivery_decision(
    terminal: &TerminalState,
    inject: bool,
    interrupt: bool,
) -> AgentDelivery {
    if !inject {
        return AgentDelivery::Inbox;
    }
    match terminal.state {
        AgentState::Blocked => AgentDelivery::Queued,
        AgentState::Idle if !terminal.managed_agent_launch_pending() => AgentDelivery::Injected,
        AgentState::Working | AgentState::Unknown
            if interrupt && !terminal.managed_agent_launch_pending() =>
        {
            AgentDelivery::Injected
        }
        _ => AgentDelivery::Queued,
    }
}

impl App {
    /// The identity a caller speaks with and the inbox key it reads: its pane's
    /// agent name (or pane id for an unnamed agent), else the human's `user`.
    pub(crate) fn caller_inbox(&self, caller_pane_id: Option<&str>) -> (String, String) {
        let user = || (USER_IDENTITY.to_owned(), USER_INBOX_KEY.to_owned());
        let Some((ws_idx, pane_id)) = caller_pane_id
            .filter(|id| !id.is_empty())
            .and_then(|id| self.parse_current_public_pane_id(id))
        else {
            return user();
        };
        let terminal_id = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id));
        let hosts_agent = terminal_id
            .and_then(|id| self.state.terminals.get(id))
            .is_some_and(TerminalState::is_agent_terminal);
        if !hosts_agent {
            return user();
        }
        let key = terminal_id.map(|id| id.to_string()).unwrap_or_default();
        let name = terminal_id
            .and_then(|id| self.state.terminals.get(id))
            .and_then(|terminal| terminal.agent_name.clone())
            .or_else(|| self.public_pane_id(ws_idx, pane_id));
        match name {
            Some(name) => (name, key),
            None => user(),
        }
    }

    pub(super) fn handle_agent_send(&mut self, id: String, params: AgentSendParams) -> String {
        let (from, from_key) = self.caller_inbox(params.from_pane_id.as_deref());
        let body = params.text.trim();
        if body.is_empty() {
            return encode_error(id, "empty_agent_message", "agent message must not be empty");
        }
        if params.team {
            let members = self.team_member_panes(&params.to, &from_key);
            if members.is_empty() {
                return encode_error(
                    id,
                    "team_not_found",
                    format!("no live agent is tagged with team {}", params.to),
                );
            }
            let results =
                self.deliver_to_panes(members, &from, body, params.inject, params.interrupt);
            return encode_success(
                id,
                ResponseResult::AgentBroadcast {
                    team: Some(params.to),
                    count: results.iter().filter(|result| result.ok).count(),
                    results,
                },
            );
        }
        if params.to == USER_IDENTITY {
            if from == USER_IDENTITY {
                return encode_error(
                    id,
                    "agent_message_self_addressed",
                    "user cannot message itself",
                );
            }
            // The human reads `agent inbox` from any pane; nothing is ever injected.
            let message = self.state.agent_inboxes.push(
                USER_INBOX_KEY,
                from,
                USER_IDENTITY.to_owned(),
                body.to_owned(),
                now_ms(),
                false,
                true,
            );
            return encode_success(
                id,
                ResponseResult::AgentMessageSent {
                    message,
                    delivery: AgentDelivery::Inbox,
                    agent: None,
                },
            );
        }
        let resolved = match self.resolve_agent_target(&params.to) {
            Ok(resolved) => resolved,
            Err(err) => return encode_error_body(id, self.agent_target_error_body(err)),
        };
        if resolved.terminal_id == from_key {
            return encode_error(
                id,
                "agent_message_self_addressed",
                format!("agent {} cannot send a message to itself", params.to),
            );
        }
        match self.deliver_message_to_pane(
            resolved.ws_idx,
            resolved.pane_id,
            &from,
            body,
            params.inject,
            params.interrupt,
        ) {
            Ok((message, delivery, agent)) => encode_success(
                id,
                ResponseResult::AgentMessageSent {
                    message,
                    delivery,
                    agent: Some(agent),
                },
            ),
            Err(error) => encode_error_body(id, error),
        }
    }

    pub(super) fn handle_agent_broadcast(
        &mut self,
        id: String,
        params: AgentBroadcastParams,
    ) -> String {
        let (from, from_key) = self.caller_inbox(params.from_pane_id.as_deref());
        let body = params.text.trim();
        if body.is_empty() {
            return encode_error(id, "empty_agent_message", "agent message must not be empty");
        }
        let targets = self.agent_panes_filtered(params.team.as_deref(), &from_key);
        if params.team.is_some() && targets.is_empty() {
            return encode_error(
                id,
                "team_not_found",
                format!(
                    "no live agent is tagged with team {}",
                    params.team.unwrap_or_default()
                ),
            );
        }
        let results = self.deliver_to_panes(targets, &from, body, params.inject, params.interrupt);
        encode_success(
            id,
            ResponseResult::AgentBroadcast {
                team: params.team,
                count: results.iter().filter(|result| result.ok).count(),
                results,
            },
        )
    }

    /// Live agent panes tagged with `team` (any team when `None`), in `agent list` order,
    /// excluding the pane whose terminal id is `exclude_key`.
    fn agent_panes_filtered(
        &self,
        team: Option<&str>,
        exclude_key: &str,
    ) -> Vec<(usize, crate::layout::PaneId)> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .flat_map(|(ws_idx, ws)| {
                ws.tabs.iter().flat_map(move |tab| {
                    tab.layout
                        .pane_ids()
                        .into_iter()
                        .map(move |pane_id| (ws_idx, pane_id))
                })
            })
            .filter(|(ws_idx, pane_id)| {
                self.state.workspaces[*ws_idx]
                    .terminal_id(*pane_id)
                    .and_then(|terminal_id| self.state.terminals.get(terminal_id))
                    .is_some_and(|terminal| {
                        terminal.id.as_str() != exclude_key
                            && terminal.is_agent_terminal()
                            && team.is_none_or(|team| terminal.agent_team.as_deref() == Some(team))
                    })
            })
            .collect()
    }

    fn team_member_panes(
        &self,
        team: &str,
        exclude_key: &str,
    ) -> Vec<(usize, crate::layout::PaneId)> {
        self.agent_panes_filtered(Some(team), exclude_key)
    }

    /// Stores one message per pane and injects each when its recipient is settled.
    fn deliver_to_panes(
        &mut self,
        panes: Vec<(usize, crate::layout::PaneId)>,
        from: &str,
        body: &str,
        inject: bool,
        interrupt: bool,
    ) -> Vec<AgentSendResult> {
        panes
            .into_iter()
            .map(|(ws_idx, pane_id)| {
                self.deliver_message_to_pane(ws_idx, pane_id, from, body, inject, interrupt)
                    .map_or_else(
                        |error| AgentSendResult {
                            to: self.public_pane_id(ws_idx, pane_id).unwrap_or_default(),
                            ok: false,
                            delivery: None,
                            agent_status: None,
                            message: None,
                            error: Some(error),
                        },
                        |(message, delivery, agent)| AgentSendResult {
                            to: message.to.clone(),
                            ok: true,
                            delivery: Some(delivery),
                            agent_status: Some(agent.agent_status),
                            message: Some(message),
                            error: None,
                        },
                    )
            })
            .collect()
    }

    /// The core of every send: resolve nothing, store for the pane's terminal, inject when
    /// the delivery rules say so. A refused injection leaves the message queued.
    fn deliver_message_to_pane(
        &mut self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        from: &str,
        body: &str,
        inject: bool,
        interrupt: bool,
    ) -> Result<(AgentMessage, AgentDelivery, crate::api::schema::AgentInfo), ErrorBody> {
        let Some(key) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .map(|id| id.to_string())
        else {
            return Err(ErrorBody {
                code: "agent_not_found".into(),
                message: format!(
                    "agent pane {} not found",
                    self.public_pane_id(ws_idx, pane_id).unwrap_or_default()
                ),
                candidates: Vec::new(),
            });
        };
        let terminal = self
            .state
            .terminals
            .get(key.as_str())
            .ok_or_else(|| ErrorBody {
                code: "agent_not_found".into(),
                message: "agent pane is gone".into(),
                candidates: Vec::new(),
            })?;
        let to = terminal
            .agent_name
            .clone()
            .or_else(|| self.public_pane_id(ws_idx, pane_id))
            .unwrap_or_else(|| key.clone());
        let delivery = delivery_decision(terminal, inject, interrupt);
        let mut message = self.state.agent_inboxes.push(
            &key,
            from.to_owned(),
            to,
            body.to_owned(),
            now_ms(),
            false,
            !inject,
        );
        let delivery = match delivery {
            AgentDelivery::Injected => {
                if self.inject_agent_message(ws_idx, pane_id, &message) {
                    self.state.agent_inboxes.mark_injected(&key, &message.id);
                    message.injected = true;
                    AgentDelivery::Injected
                } else {
                    // A refused injection keeps the message queued for the next settle.
                    AgentDelivery::Queued
                }
            }
            stored_only => stored_only,
        };
        let agent = self.agent_info(ws_idx, pane_id).ok_or_else(|| ErrorBody {
            code: "agent_not_found".into(),
            message: "agent pane is gone".into(),
            candidates: Vec::new(),
        })?;
        Ok((message, delivery, agent))
    }

    pub(super) fn handle_agent_inbox(&mut self, id: String, params: AgentInboxParams) -> String {
        let (to, key) = self.caller_inbox(params.caller_pane_id.as_deref());
        let (unread, messages) = match self.state.agent_inboxes.inbox_mut(&key) {
            Some(inbox) if params.all => (inbox.unread(), inbox.messages()),
            Some(inbox) => {
                let unread = inbox.take_unread();
                (unread.len(), unread)
            }
            None => (0, Vec::new()),
        };
        encode_success(
            id,
            ResponseResult::AgentInbox {
                to,
                unread,
                messages,
            },
        )
    }

    /// Submits one stored message into its recipient pane through the prompt path.
    /// Returns `false` (message stays queued) when the pane refuses input.
    pub(super) fn inject_agent_message(
        &mut self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        message: &AgentMessage,
    ) -> bool {
        let Some(target) = self.public_pane_id(ws_idx, pane_id) else {
            return false;
        };
        let params = AgentPromptParams {
            target,
            text: message_submission(&message.from, &message.body),
            wait: None,
        };
        let validated =
            match self.validate_agent_prompt(format!("agent:message:{}", message.id), &params) {
                Ok(validated) => validated,
                Err(_) => return false,
            };
        // The write completes asynchronously in the pane actor; dropping the completion
        // receiver only stops this caller from observing it.
        self.submit_agent_prompt(validated, &params).is_ok()
    }

    /// Submits every queued message of the agent in `pane_id`, oldest first.
    /// Called when the agent settles; a refused message simply stays queued.
    pub(crate) fn deliver_pending_agent_messages(
        &mut self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) {
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .map(|id| id.to_string())
        else {
            return;
        };
        let pending: Vec<AgentMessage> = self
            .state
            .agent_inboxes
            .get(&terminal_id)
            .map(AgentInbox::pending_messages)
            .unwrap_or_default();
        for message in pending {
            // Oldest first; a refusal keeps this and the rest queued for the next settle.
            if !self.inject_agent_message(ws_idx, pane_id, &message) {
                break;
            }
            self.state
                .agent_inboxes
                .mark_injected(&terminal_id, &message.id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::{AgentStatus, SuccessResponse};
    use crate::app::{AppPolicy, Mode};
    use crate::config::Config;
    use crate::detect::Agent;
    use crate::workspace::Workspace;

    fn app_with_agents() -> (
        App,
        String,
        String,
        tokio::sync::mpsc::Receiver<bytes::Bytes>,
    ) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        let mut workspace = Workspace::test_new("messaging");
        let lead = workspace.tabs[0].root_pane;
        workspace.test_split(ratatui::layout::Direction::Horizontal);
        app.state.workspaces = vec![workspace];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.mode = Mode::Terminal;
        let worker = app.state.workspaces[0].tabs[0]
            .panes
            .keys()
            .copied()
            .find(|pane| *pane != lead)
            .unwrap();
        for (pane, name, state) in [
            (lead, "lead", AgentState::Idle),
            (worker, "worker", AgentState::Idle),
        ] {
            let terminal_id = app.state.workspaces[0].terminal_id(pane).unwrap().clone();
            let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
            terminal.set_agent_name(name.into());
            terminal.set_detected_state(Some(Agent::Pi), state);
        }
        let (runtime, bytes) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.state.insert_test_runtime(worker, runtime);
        let public = |pane| app.pane_info(0, pane).unwrap().pane_id;
        let (lead, worker) = (public(lead), public(worker));
        (app, lead, worker, bytes)
    }

    fn send(app: &mut App, to: &str, text: &str, from: Option<&str>) -> String {
        app.handle_agent_send(
            "req".into(),
            AgentSendParams {
                to: to.into(),
                text: text.into(),
                from_pane_id: from.map(str::to_owned),
                team: false,
                inject: true,
                interrupt: false,
                wait: false,
                timeout_ms: None,
            },
        )
    }

    fn inbox(app: &mut App, caller: Option<&str>, all: bool) -> String {
        app.handle_agent_inbox(
            "inbox".into(),
            AgentInboxParams {
                caller_pane_id: caller.map(str::to_owned),
                all,
                wait: false,
                timeout_ms: None,
                json: false,
            },
        )
    }

    fn error_code(response: &str) -> String {
        serde_json::from_str::<crate::api::schema::ErrorResponse>(response)
            .unwrap()
            .error
            .code
    }

    #[tokio::test]
    async fn sender_identity_comes_from_the_caller_pane() {
        let (app, lead, worker, _bytes) = app_with_agents();
        assert_eq!(
            app.caller_inbox(None),
            ("user".to_owned(), "user".to_owned())
        );
        assert_eq!(
            app.caller_inbox(Some("w999:p9")),
            ("user".to_owned(), "user".to_owned())
        );
        let lead_key = app.state.workspaces[0].terminal_id(app.parse_pane_id(&lead).unwrap().1);
        assert_eq!(
            app.caller_inbox(Some(&lead)),
            ("lead".to_owned(), lead_key.unwrap().to_string())
        );
        let (worker_key, _) = app.caller_inbox(Some(&worker));
        assert_eq!(worker_key, "worker");
    }

    #[tokio::test]
    async fn send_to_a_settled_agent_injects_the_headered_body_and_inbox_marks_read() {
        let (mut app, lead, worker, mut bytes) = app_with_agents();
        let response = send(&mut app, "worker", "Review src/api.rs.", Some(&lead));
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::AgentMessageSent {
            message,
            delivery,
            agent,
        } = success.result
        else {
            panic!("{response}")
        };
        assert_eq!(delivery, AgentDelivery::Injected);
        assert_eq!(
            (message.from.as_str(), message.to.as_str()),
            ("lead", "worker")
        );
        assert_eq!(message.body, "Review src/api.rs.");
        assert!(message.injected && !message.read);
        assert_eq!(agent.unwrap().agent_status, AgentStatus::Idle);
        // The prompt path submits text and Enter as one ordered, bracketed-paste-aware write.
        assert_eq!(
            bytes.recv().await.unwrap(),
            bytes::Bytes::from("[message from lead] Review src/api.rs.".to_string())
        );
        assert_eq!(
            bytes.recv().await.unwrap(),
            bytes::Bytes::from_static(b"\r")
        );

        let listed = inbox(&mut app, Some(&worker), false);
        let success: SuccessResponse = serde_json::from_str(&listed).unwrap();
        let ResponseResult::AgentInbox {
            to,
            unread,
            messages,
        } = success.result
        else {
            panic!("{listed}")
        };
        assert_eq!((to.as_str(), unread), ("worker", 1));
        let mut listed_message = message.clone();
        listed_message.read = true;
        assert_eq!(
            messages,
            [listed_message],
            "listing marks unread messages read"
        );
        let again = inbox(&mut app, Some(&worker), false);
        assert!(again.contains("\"unread\":0"), "{again}");
        assert!(again.contains("\"messages\":[]"), "{again}");
        let all = inbox(&mut app, Some(&worker), true);
        assert!(
            all.contains("Review src/api.rs."),
            "--all keeps read messages"
        );
    }

    #[tokio::test]
    async fn send_rejects_self_addressing_and_empty_bodies() {
        let (mut app, lead, worker, _bytes) = app_with_agents();
        assert_eq!(
            error_code(&send(&mut app, "lead", "myself", Some(&lead))),
            "agent_message_self_addressed"
        );
        assert_eq!(
            error_code(&send(&mut app, &lead, "my own pane", Some(&lead))),
            "agent_message_self_addressed"
        );
        assert_eq!(
            error_code(&send(&mut app, "worker", "  ", None)),
            "empty_agent_message"
        );
        assert_eq!(
            error_code(&send(&mut app, "missing", "hi", None)),
            "agent_not_found"
        );
        let _ = worker;
    }

    fn set_state(app: &mut App, pane: &str, state: AgentState) {
        let (_, pane_id) = app.parse_pane_id(pane).unwrap();
        let terminal_id = app.state.workspaces[0]
            .terminal_id(pane_id)
            .unwrap()
            .clone();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_detected_state(Some(Agent::Pi), state);
    }

    #[tokio::test]
    async fn working_and_blocked_recipients_queue_until_they_settle() {
        let (mut app, lead, worker, mut bytes) = app_with_agents();
        set_state(&mut app, &worker, AgentState::Working);
        let queued = send(&mut app, "worker", "first", Some(&lead));
        assert!(queued.contains("\"delivery\":\"queued\""), "{queued}");
        assert!(
            bytes.try_recv().is_err(),
            "nothing is submitted while working"
        );

        set_state(&mut app, &worker, AgentState::Blocked);
        let blocked = app.handle_agent_send(
            "req".into(),
            AgentSendParams {
                to: "worker".into(),
                text: "second".into(),
                from_pane_id: Some(lead.clone()),
                team: false,
                inject: true,
                interrupt: true,
                wait: false,
                timeout_ms: None,
            },
        );
        assert!(
            blocked.contains("\"delivery\":\"queued\""),
            "blocked is never injected, even with --interrupt: {blocked}"
        );
        assert!(bytes.try_recv().is_err());

        set_state(&mut app, &worker, AgentState::Idle);
        let (_, worker_pane) = app.parse_pane_id(&worker).unwrap();
        app.deliver_pending_agent_messages(0, worker_pane);
        // Both queued messages are submitted; the test channel writes each Enter after its
        // submit delay on the submitting thread, so only the text order is asserted.
        let mut written = Vec::new();
        for _ in 0..4 {
            written.push(bytes.recv().await.unwrap());
        }
        let mut texts: Vec<String> = written
            .iter()
            .filter(|bytes| bytes.as_ref() != b"\r")
            .map(|bytes| String::from_utf8_lossy(bytes).into_owned())
            .collect();
        texts.sort();
        assert_eq!(
            texts,
            ["[message from lead] first", "[message from lead] second"]
        );
        assert_eq!(
            written
                .iter()
                .filter(|bytes| bytes.as_ref() == b"\r")
                .count(),
            2
        );
        let all = inbox(&mut app, Some(&worker), true);
        assert_eq!(all.matches("\"injected\":true").count(), 2, "{all}");
    }

    #[tokio::test]
    async fn interrupt_submits_into_a_working_recipient() {
        let (mut app, lead, worker, mut bytes) = app_with_agents();
        set_state(&mut app, &worker, AgentState::Working);
        let response = app.handle_agent_send(
            "req".into(),
            AgentSendParams {
                to: "worker".into(),
                text: "urgent".into(),
                from_pane_id: Some(lead),
                team: false,
                inject: true,
                interrupt: true,
                wait: false,
                timeout_ms: None,
            },
        );
        assert!(response.contains("\"delivery\":\"injected\""), "{response}");
        assert_eq!(
            bytes.recv().await.unwrap(),
            bytes::Bytes::from("[message from lead] urgent")
        );
        assert_eq!(
            bytes.recv().await.unwrap(),
            bytes::Bytes::from_static(b"\r")
        );
    }

    fn tag(app: &mut App, target: &str, team: Option<&str>) {
        app.handle_agent_tag(
            "tag".into(),
            crate::api::schema::AgentTagParams {
                target: target.into(),
                team: team.map(str::to_owned),
            },
        );
    }

    fn broadcast(app: &mut App, text: &str, from: Option<&str>, team: Option<&str>) -> String {
        app.handle_agent_broadcast(
            "broadcast".into(),
            AgentBroadcastParams {
                text: text.into(),
                from_pane_id: from.map(str::to_owned),
                team: team.map(str::to_owned),
                inject: true,
                interrupt: false,
            },
        )
    }

    #[tokio::test]
    async fn broadcast_reaches_every_agent_except_the_sender_and_honors_teams() {
        let (mut app, lead, worker, _bytes) = app_with_agents();
        tag(&mut app, &worker, Some("backend"));
        tag(&mut app, &lead, Some("backend"));
        let response = broadcast(&mut app, "standup", Some(&lead), None);
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::AgentBroadcast {
            team,
            count,
            results,
        } = success.result
        else {
            panic!("{response}")
        };
        assert_eq!((team, count), (None, 1));
        assert_eq!(results[0].to, "worker");
        assert_eq!(results[0].delivery, Some(AgentDelivery::Injected));
        assert_eq!(results[0].message.as_ref().unwrap().from, "lead");

        let response = broadcast(&mut app, "team only", Some(&lead), Some("backend"));
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::AgentBroadcast {
            team,
            count,
            results,
        } = success.result
        else {
            panic!("{response}")
        };
        assert_eq!(team.as_deref(), Some("backend"));
        assert_eq!(count, 1, "the sender is never a recipient: {results:?}");
        assert_eq!(
            error_code(&broadcast(&mut app, "nobody", None, Some("missing"))),
            "team_not_found"
        );
        assert_eq!(
            error_code(&broadcast(&mut app, "  ", None, None)),
            "empty_agent_message"
        );
        // Without a caller pane the human broadcasts to every live agent.
        let everyone = broadcast(&mut app, "from the human", None, None);
        assert!(everyone.contains("\"count\":2"), "{everyone}");
    }

    #[tokio::test]
    async fn team_sends_fan_out_with_per_recipient_results() {
        let (mut app, lead, worker, _bytes) = app_with_agents();
        tag(&mut app, &worker, Some("backend"));
        tag(&mut app, &lead, Some("backend"));
        set_state(&mut app, &worker, AgentState::Working);
        let mut params = AgentSendParams {
            to: "backend".into(),
            text: "review".into(),
            from_pane_id: Some(lead.clone()),
            team: true,
            inject: true,
            interrupt: false,
            wait: false,
            timeout_ms: None,
        };
        let response = app.handle_agent_send("req".into(), params.clone());
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::AgentBroadcast {
            team,
            count,
            results,
        } = success.result
        else {
            panic!("{response}")
        };
        assert_eq!(team.as_deref(), Some("backend"));
        assert_eq!(count, 1);
        assert_eq!(results[0].to, "worker");
        assert_eq!(results[0].delivery, Some(AgentDelivery::Queued));
        params.to = "frontend".into();
        assert_eq!(
            error_code(&app.handle_agent_send("req".into(), params)),
            "team_not_found"
        );
    }

    #[tokio::test]
    async fn no_inject_stores_the_message_without_touching_the_pane() {
        let (mut app, lead, worker, mut bytes) = app_with_agents();
        set_state(&mut app, &worker, AgentState::Working);
        let response = app.handle_agent_send(
            "req".into(),
            AgentSendParams {
                to: worker.clone(),
                text: "for later".into(),
                from_pane_id: Some(lead.clone()),
                team: false,
                inject: false,
                interrupt: false,
                wait: false,
                timeout_ms: None,
            },
        );
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::AgentMessageSent {
            message, delivery, ..
        } = success.result
        else {
            panic!("{response}")
        };
        assert_eq!(delivery, AgentDelivery::Inbox);
        assert!(!message.injected);
        assert!(
            bytes.try_recv().is_err(),
            "nothing is submitted with --no-inject"
        );

        // Inbox-only messages stay in the inbox when the recipient settles, too.
        set_state(&mut app, &worker, AgentState::Idle);
        let (_, worker_pane) = app.parse_pane_id(&worker).unwrap();
        app.deliver_pending_agent_messages(0, worker_pane);
        assert!(
            bytes.try_recv().is_err(),
            "inbox-only messages are never auto-delivered"
        );
        let all = inbox(&mut app, Some(&worker), true);
        assert!(
            all.contains("\"injected\":false") && all.contains("for later"),
            "{all}"
        );

        // The human is a valid recipient; nothing is ever injected into a pane for them.
        let response = send(&mut app, "user", "status report", Some(&worker));
        let success: SuccessResponse = serde_json::from_str(&response).unwrap();
        let ResponseResult::AgentMessageSent {
            message,
            delivery,
            agent,
        } = success.result
        else {
            panic!("{response}")
        };
        assert_eq!((delivery, agent), (AgentDelivery::Inbox, None));
        assert_eq!(
            (message.from.as_str(), message.to.as_str()),
            ("worker", "user")
        );
        assert_eq!(
            error_code(&send(&mut app, "user", "to myself", None)),
            "agent_message_self_addressed"
        );
        let user_inbox = inbox(&mut app, None, false);
        assert!(
            user_inbox.contains("\"to\":\"user\"") && user_inbox.contains("status report"),
            "{user_inbox}"
        );
    }
}
