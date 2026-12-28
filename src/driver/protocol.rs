//! The agent-side wire formats of the bridge: JSON-RPC 2.0 one message per
//! line, as ACP runs it over the adapter's stdio, and Claude Code's headless
//! stream-json. Parsing is tolerant (an unknown line is reported, never fatal);
//! every line the bridge writes is built here, so no other module formats a
//! protocol message by hand.

use serde_json::{json, Value};

use crate::api::schema::DriverCost;

/// The ACP protocol version the bridge speaks. An adapter that answers
/// `initialize` with another version is refused rather than guessed at.
pub(crate) const ACP_PROTOCOL_VERSION: u64 = 1;

/// A JSON-RPC request or response id as the wire spells it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RpcId {
    Number(i64),
    String(String),
}

impl RpcId {
    pub(crate) fn to_value(&self) -> Value {
        match self {
            Self::Number(id) => json!(id),
            Self::String(id) => json!(id),
        }
    }
}

impl std::fmt::Display for RpcId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Number(id) => write!(f, "{id}"),
            Self::String(id) => write!(f, "{id}"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RpcError {
    pub code: i64,
    pub message: String,
}

impl std::fmt::Display for RpcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.code, self.message)
    }
}

/// One decoded line from the adapter's stdout.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Incoming {
    Request {
        id: RpcId,
        method: String,
        params: Value,
    },
    Notification {
        method: String,
        params: Value,
    },
    Response {
        id: RpcId,
        result: Option<Value>,
        error: Option<RpcError>,
    },
}

#[derive(Debug, PartialEq, Eq)]
pub(crate) enum DecodeError {
    NotJson(String),
    NeitherMessage(String),
}

impl std::fmt::Display for DecodeError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotJson(message) => write!(f, "not a JSON-RPC message: {message}"),
            Self::NeitherMessage(message) => {
                write!(f, "neither a request nor a response: {message}")
            }
        }
    }
}

/// Decodes one adapter line. A blank line is `Ok(None)`.
pub(crate) fn decode_line(line: &str) -> Result<Option<Incoming>, DecodeError> {
    if line.trim().is_empty() {
        return Ok(None);
    }
    let value: Value = serde_json::from_str(line)
        .map_err(|err| DecodeError::NotJson(format!("{err}: {}", truncate(line))))?;
    let id = value
        .get("id")
        .filter(|id| !id.is_null())
        .map(|id| match id.as_i64() {
            Some(number) => RpcId::Number(number),
            None => RpcId::String(
                id.as_str()
                    .map(str::to_owned)
                    .unwrap_or_else(|| id.to_string()),
            ),
        });
    match (
        value.get("method").and_then(Value::as_str),
        value.get("error").filter(|error| !error.is_null()),
    ) {
        (Some(method), _) => {
            let params = value.get("params").cloned().unwrap_or(Value::Null);
            Ok(Some(match id {
                Some(id) => Incoming::Request {
                    id,
                    method: method.to_owned(),
                    params,
                },
                None => Incoming::Notification {
                    method: method.to_owned(),
                    params,
                },
            }))
        }
        (None, Some(error)) => {
            let id = id.ok_or_else(|| DecodeError::NeitherMessage(truncate(line)))?;
            Ok(Some(Incoming::Response {
                id,
                result: value
                    .get("result")
                    .cloned()
                    .filter(|result| !result.is_null()),
                error: Some(RpcError {
                    code: error.get("code").and_then(Value::as_i64).unwrap_or(0),
                    message: error
                        .get("message")
                        .and_then(Value::as_str)
                        .unwrap_or("agent reported an error")
                        .to_owned(),
                }),
            }))
        }
        (None, None) => {
            let id = id.ok_or_else(|| DecodeError::NeitherMessage(truncate(line)))?;
            Ok(Some(Incoming::Response {
                id,
                result: value.get("result").cloned(),
                error: None,
            }))
        }
    }
}

fn truncate(line: &str) -> String {
    let mut chars = line.chars();
    let head: String = chars.by_ref().take(200).collect();
    if chars.next().is_some() {
        format!("{head}…")
    } else {
        head
    }
}

/// A `session/update` the bridge renders or reports, decoded from the wire.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum AgentEvent {
    /// The adapter's session id, from `session/new`, `session/load`, or the
    /// stream's `system/init` event.
    Session(String),
    /// The adapter is up and its session exists: the bridge is ready for prompts.
    Ready,
    /// The adapter failed before it was ready.
    Failed { code: &'static str, message: String },
    /// A chunk of the agent's answer.
    Text(String),
    /// A chunk of the agent's reasoning.
    Thought(String),
    ToolCall {
        id: String,
        title: String,
        status: ToolStatus,
    },
    /// The agent asks the human to approve a tool call and waits.
    PermissionRequest {
        /// The JSON-RPC request id as text; what the answer names.
        request_id: String,
        title: String,
        options: Vec<PermissionOption>,
    },
    /// Usage and cost the agent reported.
    Cost(DriverCost),
    /// The prompt turn ended.
    TurnEnded { stop_reason: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ToolStatus {
    Pending,
    Running,
    Completed,
    Failed,
}

impl ToolStatus {
    pub(crate) fn from_wire(status: &str) -> Option<Self> {
        Some(match status {
            "pending" => Self::Pending,
            "in_progress" => Self::Running,
            "completed" => Self::Completed,
            "failed" => Self::Failed,
            _ => return None,
        })
    }
}

/// One way to answer a permission request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PermissionOption {
    pub id: String,
    pub label: String,
    /// ACP's `kind`: `allow_once`, `allow_always`, `reject_once`, `reject_always`.
    pub kind: Option<String>,
}

/// One agent protocol, as the bridge drives it: every method appends the lines
/// it wants written to the adapter to `out`, and [`Backend::handle`] turns one
/// adapter line into lines to write and [`AgentEvent`]s to report.
pub(crate) trait Backend {
    /// The lines that open the conversation.
    fn start(&mut self, out: &mut Vec<String>);
    /// Submits `text` as one user turn, now or once the adapter can take it.
    fn prompt(&mut self, text: &str, out: &mut Vec<String>);
    /// Cancels the turn in progress.
    fn interrupt(&mut self, out: &mut Vec<String>);
    /// Answers the adapter's permission request `request_id`; `false` when no
    /// open request has that id, so the answer was for a request the adapter
    /// no longer waits on and changes nothing.
    fn permission(
        &mut self,
        request_id: &str,
        option_id: Option<&str>,
        out: &mut Vec<String>,
    ) -> bool;
    fn handle(&mut self, line: &str, out: &mut Vec<String>, events: &mut Vec<AgentEvent>);
    /// Whether the session exists and prompts are taken.
    fn is_ready(&self) -> bool;
    /// Whether the agent can resume a saved session.
    fn resume_supported(&self) -> bool;
    /// Whether a turn is open, so an interrupt has something to stop.
    fn is_working(&self) -> bool;
    /// The permission request the adapter is waiting on, if any.
    fn open_permission(&self) -> Option<AgentEvent>;
}

/// A JSON-RPC request line.
pub(crate) fn request(id: u64, method: &str, params: Value) -> String {
    line(json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }))
}

/// A JSON-RPC notification line.
pub(crate) fn notification(method: &str, params: Value) -> String {
    line(json!({ "jsonrpc": "2.0", "method": method, "params": params }))
}

/// A JSON-RPC success response line.
pub(crate) fn response(id: &RpcId, result: Value) -> String {
    line(json!({ "jsonrpc": "2.0", "id": id.to_value(), "result": result }))
}

/// A JSON-RPC error response line.
pub(crate) fn error_response(id: &RpcId, code: i64, message: &str) -> String {
    line(json!({
        "jsonrpc": "2.0",
        "id": id.to_value(),
        "error": { "code": code, "message": message }
    }))
}

fn line(value: Value) -> String {
    let mut line = value.to_string();
    line.push('\n');
    line
}

/// The `cumulativeUsage` of an `usage_update`, the `usage` of a `token_usage`
/// update (see the ACP token-usage RFD), and the `cost` of an `usage_update`
/// (`{amount, currency}`), read into one cost report.
pub(crate) fn cost_from_update(update: &Value) -> Option<DriverCost> {
    let usage = update
        .get("cumulativeUsage")
        .or_else(|| update.get("usage"));
    let tokens_in = usage
        .and_then(|usage| usage.get("inputTokens"))
        .and_then(Value::as_u64);
    let tokens_out = usage
        .and_then(|usage| usage.get("outputTokens"))
        .and_then(Value::as_u64);
    let cost = update.get("cost").filter(|cost| cost.is_object());
    let usd = cost
        .filter(|cost| {
            cost.get("currency")
                .and_then(Value::as_str)
                .is_none_or(|currency| currency.eq_ignore_ascii_case("usd"))
        })
        .and_then(|cost| cost.get("amount"))
        .and_then(Value::as_f64)
        .filter(|amount| amount.is_finite());
    let model = update
        .get("model")
        .and_then(Value::as_str)
        .filter(|model| !model.is_empty())
        .map(str::to_owned);
    if tokens_in.is_none() && tokens_out.is_none() && usd.is_none() {
        return None;
    }
    Some(DriverCost {
        usd,
        tokens_in,
        tokens_out,
        model,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decodes_every_message_shape() {
        assert_eq!(decode_line("  "), Ok(None));
        assert_eq!(
            decode_line(
                r#"{"jsonrpc":"2.0","id":7,"method":"session/request_permission","params":{"sessionId":"s"}}"#
            ),
            Ok(Some(Incoming::Request {
                id: RpcId::Number(7),
                method: "session/request_permission".into(),
                params: json!({"sessionId": "s"}),
            }))
        );
        assert_eq!(
            decode_line(
                r#"{"jsonrpc":"2.0","method":"session/update","params":{"sessionId":"s","update":{"sessionUpdate":"plan"}}}"#
            ),
            Ok(Some(Incoming::Notification {
                method: "session/update".into(),
                params: json!({"sessionId": "s", "update": {"sessionUpdate": "plan"}}),
            }))
        );
        assert_eq!(
            decode_line(r#"{"jsonrpc":"2.0","id":"abc","result":{"stopReason":"end_turn"}}"#),
            Ok(Some(Incoming::Response {
                id: RpcId::String("abc".into()),
                result: Some(json!({"stopReason": "end_turn"})),
                error: None,
            }))
        );
        assert_eq!(
            decode_line(r#"{"jsonrpc":"2.0","id":2,"error":{"code":-32602,"message":"bad"}}"#),
            Ok(Some(Incoming::Response {
                id: RpcId::Number(2),
                result: None,
                error: Some(RpcError {
                    code: -32602,
                    message: "bad".into()
                }),
            }))
        );
        assert!(matches!(
            decode_line("not json"),
            Err(DecodeError::NotJson(_))
        ));
        assert!(matches!(
            decode_line(r#"{"jsonrpc":"2.0"}"#),
            Err(DecodeError::NeitherMessage(_))
        ));
    }

    #[test]
    fn encodes_lines_terminated_by_newlines() {
        assert_eq!(
            request(1, "initialize", json!({"protocolVersion": 1})),
            r#"{"id":1,"jsonrpc":"2.0","method":"initialize","params":{"protocolVersion":1}}"#
                .to_string()
                + "\n"
        );
        assert_eq!(
            notification("session/cancel", json!({"sessionId": "s"})),
            r#"{"jsonrpc":"2.0","method":"session/cancel","params":{"sessionId":"s"}}"#.to_string()
                + "\n"
        );
        assert_eq!(
            response(
                &RpcId::String("r".into()),
                json!({"outcome": {"outcome": "selected", "optionId": "a"}})
            ),
            r#"{"id":"r","jsonrpc":"2.0","result":{"outcome":{"optionId":"a","outcome":"selected"}}}"#
                .to_string()
                + "\n"
        );
        assert_eq!(
            error_response(&RpcId::Number(3), -32601, "Method not found"),
            r#"{"error":{"code":-32601,"message":"Method not found"},"id":3,"jsonrpc":"2.0"}"#
                .to_string()
                + "\n"
        );
        assert_eq!(RpcId::Number(1).to_string(), "1");
    }

    #[test]
    fn cost_reads_the_documented_usage_shapes() {
        // `usage_update` with a session total and a cost.
        assert_eq!(
            cost_from_update(&json!({
                "sessionUpdate": "usage_update", "used": 53000, "size": 200000,
                "cost": {"amount": 1.2, "currency": "USD"},
                "cumulativeUsage": {"inputTokens": 430000, "outputTokens": 50000}
            })),
            Some(DriverCost {
                usd: Some(1.2),
                tokens_in: Some(430000),
                tokens_out: Some(50000),
                model: None,
            })
        );
        // `token_usage` of one model call.
        assert_eq!(
            cost_from_update(&json!({
                "sessionUpdate": "token_usage", "model": "m1",
                "usage": {"inputTokens": 18000, "outputTokens": 3000, "totalTokens": 21000}
            })),
            Some(DriverCost {
                usd: None,
                tokens_in: Some(18000),
                tokens_out: Some(3000),
                model: Some("m1".into()),
            })
        );
        // A cost in another currency is not reported as dollars.
        assert_eq!(
            cost_from_update(&json!({"cost": {"amount": 1.0, "currency": "EUR"}})),
            None
        );
        assert_eq!(cost_from_update(&json!({"sessionUpdate": "plan"})), None);
    }
}
