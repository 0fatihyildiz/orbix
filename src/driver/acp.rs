//! The ACP side of the bridge: Orbix is the ACP client and the adapter the
//! agent. One [`AcpBackend`] owns the conversation with one adapter process:
//! it writes `initialize`, `session/new` or `session/load`, and `session/prompt`
//! as JSON-RPC lines, reads `session/update` notifications into
//! [`AgentEvent`]s, and holds the adapter's `session/request_permission`
//! requests open until the server answers them.
//!
//! Shapes follow ACP v1 (agentclientprotocol.com/protocol/v1); token usage and
//! cost follow the token-usage RFD (`token_usage` and `usage_update` updates).

use serde_json::{json, Value};

use super::protocol::{
    cost_from_update, decode_line, error_response, notification, request, response, AgentEvent,
    Backend, Incoming, PermissionOption, RpcId, ToolStatus, ACP_PROTOCOL_VERSION,
};

/// What the adapter answers `initialize` with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct AgentCapabilities {
    load_session: bool,
}

/// Every request the bridge itself has open, by its id.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Pending {
    Initialize,
    Session,
    Prompt,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    Initializing,
    OpeningSession,
    Ready,
}

/// A permission request the adapter is waiting to have answered.
#[derive(Debug, Clone, PartialEq)]
struct OpenPermission {
    id: RpcId,
    /// The id as the server names it.
    key: String,
    title: String,
    options: Vec<PermissionOption>,
}

#[derive(Debug)]
pub(crate) struct AcpBackend {
    cwd: String,
    resume: Option<String>,
    next_id: u64,
    pending: Vec<(u64, Pending)>,
    phase: Phase,
    capabilities: Option<AgentCapabilities>,
    session_id: Option<String>,
    /// Prompts that arrived before the session existed or during a turn.
    queued: Vec<String>,
    /// The open permission request and the ones the adapter sent behind it.
    permissions: Vec<OpenPermission>,
}

impl AcpBackend {
    pub(crate) fn new(cwd: String, resume: Option<String>) -> Self {
        Self {
            cwd,
            resume,
            next_id: 0,
            pending: Vec::new(),
            phase: Phase::Initializing,
            capabilities: None,
            session_id: None,
            queued: Vec::new(),
            permissions: Vec::new(),
        }
    }

    fn allocate(&mut self, pending: Pending) -> u64 {
        self.next_id += 1;
        let id = self.next_id;
        self.pending.push((id, pending));
        id
    }

    fn take_pending(&mut self, id: &RpcId) -> Option<Pending> {
        let RpcId::Number(number) = id else {
            return None;
        };
        let index = self
            .pending
            .iter()
            .position(|(pending_id, _)| i64::try_from(*pending_id) == Ok(*number))?;
        Some(self.pending.remove(index).1)
    }

    /// Opens the session: the saved one when the adapter can load it, else a
    /// new one. An adapter that cannot load the session the bridge was asked
    /// to resume fails the launch instead of opening a fresh one under the
    /// same pane, which would silently replace the saved session id.
    fn open_session(&mut self, out: &mut Vec<String>, events: &mut Vec<AgentEvent>) {
        let load = match &self.resume {
            Some(session_id) if self.resume_supported() => {
                Some(json!({ "sessionId": session_id, "cwd": self.cwd, "mcpServers": [] }))
            }
            Some(session_id) => {
                events.push(AgentEvent::Failed {
                    code: "resume_unsupported",
                    message: format!(
                        "the adapter cannot load session {session_id}: it does not advertise loadSession, so the agent must be started afresh"
                    ),
                });
                return;
            }
            None => None,
        };
        let id = self.allocate(Pending::Session);
        let (method, params) = match load {
            Some(params) => ("session/load", params),
            None => ("session/new", json!({ "cwd": self.cwd, "mcpServers": [] })),
        };
        out.push(request(id, method, params));
    }

    fn send_prompt(&mut self, text: String, out: &mut Vec<String>) {
        if self.phase != Phase::Ready || self.in_turn() || !self.permissions.is_empty() {
            self.queued.push(text);
            return;
        }
        let Some(session_id) = self.session_id.clone() else {
            self.queued.push(text);
            return;
        };
        let id = self.allocate(Pending::Prompt);
        out.push(request(
            id,
            "session/prompt",
            json!({ "sessionId": session_id, "prompt": [{ "type": "text", "text": text }] }),
        ));
    }

    fn in_turn(&self) -> bool {
        self.pending
            .iter()
            .any(|(_, pending)| *pending == Pending::Prompt)
    }

    fn flush(&mut self, out: &mut Vec<String>) {
        if self.phase != Phase::Ready || self.in_turn() || !self.permissions.is_empty() {
            return;
        }
        let queued: Vec<String> = std::mem::take(&mut self.queued);
        for text in queued {
            self.send_prompt(text, out);
        }
    }

    /// Cancels the turn in progress. Every open permission request is answered
    /// `cancelled` first: an adapter that waits for an answer before it looks
    /// at `session/cancel` would otherwise stay blocked forever. Then the
    /// adapter is told to cancel, and answers the open prompt.
    fn cancel(&mut self, out: &mut Vec<String>) {
        for open in std::mem::take(&mut self.permissions) {
            out.push(response(
                &open.id,
                json!({ "outcome": { "outcome": "cancelled" } }),
            ));
        }
        let Some(session_id) = self.session_id.clone() else {
            return;
        };
        if self.in_turn() {
            out.push(notification(
                "session/cancel",
                json!({ "sessionId": session_id }),
            ));
        }
    }

    fn session_update(&self, update: &Value, events: &mut Vec<AgentEvent>) {
        let Some(kind) = update.get("sessionUpdate").and_then(Value::as_str) else {
            return;
        };
        let text = |content: &Value| {
            content
                .get("text")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        };
        match kind {
            "agent_message_chunk" => {
                if update
                    .pointer("/content/type")
                    .and_then(Value::as_str)
                    .is_none_or(|kind| kind == "text")
                {
                    events.push(AgentEvent::Text(text(&update["content"])));
                }
            }
            "agent_thought_chunk" => events.push(AgentEvent::Thought(text(&update["content"]))),
            "tool_call" => {
                if let (Some(id), Some(title)) =
                    (string(update, "toolCallId"), string(update, "title"))
                {
                    let status = update
                        .get("status")
                        .and_then(Value::as_str)
                        .and_then(ToolStatus::from_wire)
                        .unwrap_or(ToolStatus::Pending);
                    events.push(AgentEvent::ToolCall { id, title, status });
                }
            }
            "tool_call_update" => {
                let Some(id) = string(update, "toolCallId") else {
                    return;
                };
                let status = update
                    .get("status")
                    .and_then(Value::as_str)
                    .and_then(ToolStatus::from_wire);
                let title = string(update, "title");
                match (status, title) {
                    (Some(status), title) => events.push(AgentEvent::ToolCall {
                        id,
                        title: title.unwrap_or_default(),
                        status,
                    }),
                    (None, Some(title)) => events.push(AgentEvent::ToolCall {
                        id,
                        title,
                        status: ToolStatus::Running,
                    }),
                    (None, None) => {}
                }
            }
            "token_usage" | "usage_update" => {
                if let Some(cost) = cost_from_update(update) {
                    events.push(AgentEvent::Cost(cost));
                }
            }
            _ => {}
        }
    }

    fn permission_request(&mut self, id: RpcId, params: &Value) -> Option<AgentEvent> {
        let options: Vec<PermissionOption> = params
            .get("options")
            .and_then(Value::as_array)?
            .iter()
            .filter_map(|option| {
                Some(PermissionOption {
                    id: string(option, "optionId")?,
                    label: string(option, "name").unwrap_or_default(),
                    kind: string(option, "kind"),
                })
            })
            .collect();
        if options.is_empty() {
            return None;
        }
        let title = params
            .pointer("/toolCall/title")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        let key = id.to_string();
        let open = OpenPermission {
            id,
            key: key.clone(),
            title: title.clone(),
            options: options.clone(),
        };
        let event = AgentEvent::PermissionRequest {
            request_id: key,
            title,
            options,
        };
        self.permissions.push(open);
        // The adapter is blocked on the first open request; later ones wait.
        (self.permissions.len() == 1).then_some(event)
    }
}

fn string(value: &Value, field: &str) -> Option<String> {
    value
        .get(field)
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .map(str::to_owned)
}

impl Backend for AcpBackend {
    fn start(&mut self, out: &mut Vec<String>) {
        let id = self.allocate(Pending::Initialize);
        out.push(request(
            id,
            "initialize",
            json!({
                "protocolVersion": ACP_PROTOCOL_VERSION,
                "clientCapabilities": {
                    "fs": { "readTextFile": false, "writeTextFile": false },
                    "terminal": false,
                    "auth": { "terminal": false }
                },
                "clientInfo": { "name": "orbix", "version": crate::build_info::version() }
            }),
        ));
    }

    fn prompt(&mut self, text: &str, out: &mut Vec<String>) {
        self.send_prompt(text.to_owned(), out);
    }

    fn interrupt(&mut self, out: &mut Vec<String>) {
        self.cancel(out);
    }

    fn permission(
        &mut self,
        request_id: &str,
        option_id: Option<&str>,
        out: &mut Vec<String>,
    ) -> bool {
        let index = self
            .permissions
            .iter()
            .position(|open| open.key == request_id);
        let Some(index) = index else {
            return false;
        };
        let open = self.permissions.remove(index);
        let outcome = match option_id {
            Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
            None => json!({ "outcome": "cancelled" }),
        };
        out.push(response(&open.id, json!({ "outcome": outcome })));
        true
    }

    fn handle(&mut self, line: &str, out: &mut Vec<String>, events: &mut Vec<AgentEvent>) {
        let Some(incoming) = decode_line(line).unwrap_or_else(|error| {
            events.push(AgentEvent::Failed {
                code: "adapter_protocol_error",
                message: error.to_string(),
            });
            None
        }) else {
            return;
        };
        match incoming {
            Incoming::Request { id, method, params } => match method.as_str() {
                "session/request_permission" => {
                    if let Some(event) = self.permission_request(id.clone(), &params) {
                        events.push(event);
                    } else if params.get("options").is_some_and(Value::is_array) {
                        // An option-less request cannot be answered; cancel it.
                        out.push(response(
                            &id,
                            json!({ "outcome": { "outcome": "cancelled" } }),
                        ));
                    } else {
                        out.push(error_response(&id, -32602, "invalid permission request"));
                    }
                }
                // Orbix offers no file system, terminal, or authentication
                // services over ACP; the adapter is told so for each one.
                other => out.push(error_response(
                    &id,
                    -32601,
                    &format!("{other} is not supported"),
                )),
            },
            Incoming::Notification { method, params } => {
                if method == "session/update" {
                    if let Some(update) = params.get("update") {
                        self.session_update(update, events);
                    }
                }
            }
            Incoming::Response { id, result, error } => match self.take_pending(&id) {
                Some(Pending::Initialize) => match (result, error) {
                    (Some(result), None) => self.initialized(result, out, events),
                    (_, Some(error)) => events.push(AgentEvent::Failed {
                        code: "initialize_failed",
                        message: error.to_string(),
                    }),
                    (None, None) => events.push(AgentEvent::Failed {
                        code: "initialize_failed",
                        message: "empty initialize response".into(),
                    }),
                },
                Some(Pending::Session) => match (result, error) {
                    (Some(result), None) => {
                        if let Some(session_id) = string(&result, "sessionId")
                            .or_else(|| self.resume.clone().filter(|_| self.resume_supported()))
                        {
                            self.session_id = Some(session_id.clone());
                            self.phase = Phase::Ready;
                            events.push(AgentEvent::Session(session_id));
                            events.push(AgentEvent::Ready);
                            self.flush(out);
                        } else {
                            events.push(AgentEvent::Failed {
                                code: "session_failed",
                                message: "the adapter opened no session".into(),
                            });
                        }
                    }
                    (_, Some(error)) => events.push(AgentEvent::Failed {
                        code: "session_failed",
                        message: error.to_string(),
                    }),
                    (None, None) => events.push(AgentEvent::Failed {
                        code: "session_failed",
                        message: "empty session response".into(),
                    }),
                },
                Some(Pending::Prompt) => {
                    // The turn is over: whatever permission request the adapter
                    // did not get answered in it will never be answered now,
                    // and holding it would queue every later prompt forever.
                    self.permissions.clear();
                    let stop_reason = match (result, error) {
                        (Some(result), None) => result
                            .get("stopReason")
                            .and_then(Value::as_str)
                            .unwrap_or("end_turn")
                            .to_owned(),
                        (_, Some(error)) => {
                            events.push(AgentEvent::Failed {
                                code: "prompt_failed",
                                message: error.to_string(),
                            });
                            "error".to_owned()
                        }
                        (None, None) => "error".to_owned(),
                    };
                    events.push(AgentEvent::TurnEnded { stop_reason });
                    self.flush(out);
                }
                None => {}
            },
        }
    }

    fn is_ready(&self) -> bool {
        self.phase == Phase::Ready
    }

    fn resume_supported(&self) -> bool {
        self.capabilities.is_some_and(|caps| caps.load_session)
    }

    fn is_working(&self) -> bool {
        self.in_turn() || !self.permissions.is_empty()
    }

    fn open_permission(&self) -> Option<AgentEvent> {
        let open = self.permissions.first()?;
        Some(AgentEvent::PermissionRequest {
            request_id: open.key.clone(),
            title: open.title.clone(),
            options: open.options.clone(),
        })
    }
}
impl AcpBackend {
    fn initialized(&mut self, result: Value, out: &mut Vec<String>, events: &mut Vec<AgentEvent>) {
        let version = result.get("protocolVersion").and_then(Value::as_u64);
        if version != Some(ACP_PROTOCOL_VERSION) {
            events.push(AgentEvent::Failed {
                code: "protocol_version_unsupported",
                message: format!(
                    "the adapter speaks ACP {} and this Orbix speaks {ACP_PROTOCOL_VERSION}",
                    version.map_or_else(|| "?!".to_owned(), |version| version.to_string())
                ),
            });
            return;
        }
        self.capabilities = Some(AgentCapabilities {
            load_session: result
                .pointer("/agentCapabilities/loadSession")
                .and_then(Value::as_bool)
                .unwrap_or(false),
        });
        self.phase = Phase::OpeningSession;
        self.open_session(out, events);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::DriverCost;
    use crate::driver::protocol::Backend;

    fn drive(backend: &mut AcpBackend, line: &str) -> (Vec<String>, Vec<AgentEvent>) {
        let mut out = Vec::new();
        let mut events = Vec::new();
        backend.handle(line, &mut out, &mut events);
        (out, events)
    }

    fn session_fixture() -> AcpBackend {
        let mut backend = AcpBackend::new("/work".into(), None);
        let mut out = Vec::new();
        backend.start(&mut out);
        assert_eq!(out.len(), 1);
        let initialize: Value = serde_json::from_str(&out[0]).unwrap();
        assert_eq!(initialize["method"], "initialize");
        assert_eq!(initialize["params"]["protocolVersion"], 1);
        assert_eq!(
            initialize["params"]["clientCapabilities"],
            json!({
                "fs": { "readTextFile": false, "writeTextFile": false },
                "terminal": false,
                "auth": { "terminal": false }
            })
        );
        assert_eq!(initialize["params"]["clientInfo"]["name"], "orbix");
        backend
    }

    #[test]
    fn initialize_then_new_session_then_prompt() {
        let mut backend = session_fixture();
        let (out, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}"#,
        );
        assert_eq!(
            out,
            vec![r#"{"id":2,"jsonrpc":"2.0","method":"session/new","params":{"cwd":"/work","mcpServers":[]}}"#.to_string() + "\n"]
        );
        assert!(events.is_empty());
        let (out, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"sess-1"}}"#,
        );
        assert!(out.is_empty());
        assert_eq!(
            events,
            vec![AgentEvent::Session("sess-1".into()), AgentEvent::Ready]
        );
        assert!(backend.is_ready() && backend.resume_supported());

        let mut out = Vec::new();
        backend.prompt("hello", &mut out);
        backend.prompt("second", &mut out);
        assert_eq!(
            out,
            vec![r#"{"id":3,"jsonrpc":"2.0","method":"session/prompt","params":{"prompt":[{"text":"hello","type":"text"}],"sessionId":"sess-1"}}"#.to_string() + "\n"]
        );
        // The second prompt waits for the turn to end.
        assert!(backend.is_working());
        let (out, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"sess-1","update":{"sessionUpdate":"agent_message_chunk","content":{"type":"text","text":"hi there"}}}}"#,
        );
        assert!(out.is_empty());
        assert_eq!(events, vec![AgentEvent::Text("hi there".into())]);
        let (out, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#,
        );
        assert_eq!(
            out,
            vec![r#"{"id":4,"jsonrpc":"2.0","method":"session/prompt","params":{"prompt":[{"text":"second","type":"text"}],"sessionId":"sess-1"}}"#.to_string() + "\n"]
        );
        assert_eq!(
            events,
            vec![AgentEvent::TurnEnded {
                stop_reason: "end_turn".into()
            }]
        );
    }

    #[test]
    fn load_session_is_used_when_the_adapter_supports_it() {
        let mut backend = AcpBackend::new("/work".into(), Some("old-session".into()));
        let mut out = Vec::new();
        backend.start(&mut out);
        let (out, _) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{"loadSession":true}}}"#,
        );
        assert!(out[0].contains(r#""method":"session/load""#));
        assert!(out[0].contains(r#""sessionId":"old-session""#));

        // Without the capability the launch fails instead of opening a new
        // session that would replace the saved id.
        let mut backend = AcpBackend::new("/work".into(), Some("old-session".into()));
        let mut out = Vec::new();
        backend.start(&mut out);
        let (out, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}"#,
        );
        assert!(out.is_empty(), "no session request: {out:?}");
        assert_eq!(
            events,
            vec![AgentEvent::Failed {
                code: "resume_unsupported",
                message: "the adapter cannot load session old-session: it does not advertise loadSession, so the agent must be started afresh".into()
            }]
        );
        assert!(!backend.resume_supported());
    }

    #[test]
    fn cancelling_a_blocked_turn_answers_the_permission_and_the_next_prompt_flows() {
        let mut backend = session_fixture();
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}"#,
        );
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}"#,
        );
        let mut out = Vec::new();
        backend.prompt("do it", &mut out);
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"t1","title":"Bash(rm -rf /)"},"options":[{"optionId":"yes","name":"Allow once","kind":"allow_once"},{"optionId":"no","name":"Reject","kind":"reject_once"}]}}"#,
        );
        assert!(backend.is_working());
        // A prompt during the request waits in the bridge.
        let mut out = Vec::new();
        backend.prompt("after the cancel", &mut out);
        assert!(out.is_empty());
        // The interrupt answers the open request before it cancels the turn.
        let mut out = Vec::new();
        backend.interrupt(&mut out);
        assert_eq!(
            out,
            vec![
                r#"{"id":"perm-1","jsonrpc":"2.0","result":{"outcome":{"outcome":"cancelled"}}}"#
                    .to_string()
                    + "\n",
                r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#
                    .to_string()
                    + "\n"
            ]
        );
        // The adapter ends the turn, as the spec has it on cancel.
        let (out, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}"#,
        );
        assert_eq!(
            events,
            vec![AgentEvent::TurnEnded {
                stop_reason: "cancelled".into()
            }]
        );
        assert!(
            out[0].contains(r#""text":"after the cancel""#),
            "the queued prompt is not stuck behind a request nobody will answer: {out:?}"
        );
        // The queued prompt is the turn in progress now.
        assert!(backend.is_working());
    }

    #[test]
    fn a_turn_that_ends_with_a_request_still_open_does_not_wedge_the_bridge() {
        let mut backend = session_fixture();
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}"#,
        );
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}"#,
        );
        let mut out = Vec::new();
        backend.prompt("do it", &mut out);
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":"perm-1","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"t1","title":"Bash(x)"},"options":[{"optionId":"yes","name":"Allow","kind":"allow_once"}]}}"#,
        );
        assert!(backend.open_permission().is_some());
        // The adapter gives up on the request and ends the turn itself, without
        // waiting for an answer.
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}"#,
        );
        assert!(backend.open_permission().is_none());
        assert!(!backend.is_working());
        // An idle agent has nothing to interrupt: nothing is written to the adapter.
        let mut out = Vec::new();
        backend.interrupt(&mut out);
        assert!(out.is_empty(), "nothing to cancel on an idle agent");
        let mut out = Vec::new();
        backend.prompt("next", &mut out);
        assert!(
            out[0].contains(r#""text":"next""#),
            "a prompt after the turn is taken, not queued: {out:?}"
        );
        // A late answer to the forgotten request changes nothing and says so.
        let mut out = Vec::new();
        assert!(!backend.permission("perm-1", Some("yes"), &mut out));
        assert!(out.is_empty());
    }

    #[test]
    fn permission_requests_hold_the_turn_until_answered() {
        let mut backend = session_fixture();
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}"#,
        );
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}"#,
        );
        let mut out = Vec::new();
        backend.prompt("do it", &mut out);
        let (out, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":"req-7","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"t1","title":"Bash(rm -rf /)"},"options":[{"optionId":"yes","name":"Allow once","kind":"allow_once"},{"optionId":"no","name":"Reject","kind":"reject_once"}]}}"#,
        );
        assert!(out.is_empty());
        assert_eq!(
            events,
            vec![AgentEvent::PermissionRequest {
                request_id: "req-7".into(),
                title: "Bash(rm -rf /)".into(),
                options: vec![
                    PermissionOption {
                        id: "yes".into(),
                        label: "Allow once".into(),
                        kind: Some("allow_once".into())
                    },
                    PermissionOption {
                        id: "no".into(),
                        label: "Reject".into(),
                        kind: Some("reject_once".into())
                    }
                ]
            }]
        );
        // A prompt during a permission request is queued, and an answer names
        // the request by the id the server was told.
        let mut out = Vec::new();
        backend.prompt("next", &mut out);
        backend.permission("req-7", Some("yes"), &mut out);
        assert_eq!(
            out,
            vec![r#"{"id":"req-7","jsonrpc":"2.0","result":{"outcome":{"optionId":"yes","outcome":"selected"}}}"#.to_string() + "\n"]
        );
        let (out, _) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"end_turn"}}"#,
        );
        assert!(out[0].contains(r#""text":"next""#));

        // An unknown request id is ignored; a cancel answer is spelled out.
        let mut out = Vec::new();
        backend.permission("missing", Some("yes"), &mut out);
        assert!(out.is_empty());
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":"req-8","method":"session/request_permission","params":{"sessionId":"s","toolCall":{"toolCallId":"t2","title":"Write(a)"},"options":[{"optionId":"ok","name":"OK","kind":"allow_once"}]}}"#,
        );
        let mut out = Vec::new();
        backend.permission("req-8", None, &mut out);
        assert_eq!(
            out,
            vec![
                r#"{"id":"req-8","jsonrpc":"2.0","result":{"outcome":{"outcome":"cancelled"}}}"#
                    .to_string()
                    + "\n"
            ]
        );
    }

    #[test]
    fn cancel_tool_updates_usage_and_failures() {
        let mut backend = session_fixture();
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":1,"agentCapabilities":{}}}"#,
        );
        drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":2,"result":{"sessionId":"s"}}"#,
        );
        let mut out = Vec::new();
        backend.prompt("go", &mut out);
        out.clear();
        backend.interrupt(&mut out);
        assert_eq!(
            out,
            vec![
                r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#
                    .to_string()
                    + "\n"
            ]
        );

        let (out, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call","toolCallId":"t","title":"Read(a.rs)","status":"pending"}}}"#,
        );
        assert!(out.is_empty());
        assert_eq!(
            events,
            vec![AgentEvent::ToolCall {
                id: "t".into(),
                title: "Read(a.rs)".into(),
                status: ToolStatus::Pending
            }]
        );
        let (_, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"tool_call_update","toolCallId":"t","status":"completed"}}}"#,
        );
        assert_eq!(
            events,
            vec![AgentEvent::ToolCall {
                id: "t".into(),
                title: String::new(),
                status: ToolStatus::Completed
            }]
        );
        let (_, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"usage_update","used":10,"size":100,"cost":{"amount":0.25,"currency":"USD"},"cumulativeUsage":{"inputTokens":7,"outputTokens":3}}}}"#,
        );
        assert_eq!(
            events,
            vec![AgentEvent::Cost(DriverCost {
                usd: Some(0.25),
                tokens_in: Some(7),
                tokens_out: Some(3),
                model: None
            })]
        );
        // The cancelled turn ends, and a failed prompt reports the error.
        let (_, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":3,"result":{"stopReason":"cancelled"}}"#,
        );
        assert_eq!(
            events,
            vec![AgentEvent::TurnEnded {
                stop_reason: "cancelled".into()
            }]
        );
        let mut out = Vec::new();
        backend.prompt("again", &mut out);
        let (_, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":4,"error":{"code":-32000,"message":"boom"}}"#,
        );
        assert_eq!(
            events,
            vec![
                AgentEvent::Failed {
                    code: "prompt_failed",
                    message: "-32000: boom".into()
                },
                AgentEvent::TurnEnded {
                    stop_reason: "error".into()
                }
            ]
        );
    }

    #[test]
    fn a_foreign_protocol_version_or_a_bad_line_fails_the_handshake() {
        let mut backend = session_fixture();
        let (out, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":2,"agentCapabilities":{}}}"#,
        );
        assert!(out.is_empty());
        assert!(matches!(
            &events[..],
            [AgentEvent::Failed {
                code: "protocol_version_unsupported",
                ..
            }]
        ));
        let mut backend = session_fixture();
        let (_, events) = drive(&mut backend, "garbage");
        assert!(matches!(
            &events[..],
            [AgentEvent::Failed {
                code: "adapter_protocol_error",
                ..
            }]
        ));
        let mut backend = session_fixture();
        let (out, events) = drive(
            &mut backend,
            r#"{"jsonrpc":"2.0","id":9,"method":"fs/read_text_file","params":{"sessionId":"s","path":"/etc/passwd"}}"#,
        );
        assert_eq!(
            out,
            vec![r#"{"error":{"code":-32601,"message":"fs/read_text_file is not supported"},"id":9,"jsonrpc":"2.0"}"#.to_string() + "\n"]
        );
        assert!(events.is_empty());
    }
}
