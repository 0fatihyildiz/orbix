//! Claude Code's native protocol as the bridge drives it: headless streaming
//! mode, `claude -p --output-format stream-json --input-format stream-json
//! --verbose`, which reads one JSON user message per prompt from stdin and
//! writes JSON events, one per line, to stdout. The session is resumed through
//! the adapter's own `--resume <id>` flag, which the bridge puts on its command
//! line, so nothing here opens a session: `system/init` announces it.

use serde_json::{json, Value};

use super::protocol::{AgentEvent, Backend, ToolStatus};
use super::render::{one_line, truncate_chars};

/// Longest tool-call title rendered from a `tool_use` input.
const MAX_TOOL_TITLE_CHARS: usize = 160;
/// Input keys whose value is shown as the tool call's title.
const TITLE_KEYS: [&str; 6] = ["command", "file_path", "path", "pattern", "prompt", "query"];

#[derive(Debug, Default)]
pub(crate) struct NativeBackend {
    /// Whether prompts are taken: a prompt was written or the run announced itself.
    ready: bool,
    /// Whether `Ready` was reported for this run.
    announced: bool,
    session_id: Option<String>,
    in_turn: bool,
}

impl NativeBackend {
    fn event(&mut self, value: Value, events: &mut Vec<AgentEvent>) {
        let kind = value
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or_default();
        match kind {
            "system" => {
                if value.get("subtype").and_then(Value::as_str) == Some("init") {
                    self.announce(value.get("session_id"), events);
                }
            }
            "assistant" => {
                for item in content_items(&value) {
                    match item.get("type").and_then(Value::as_str) {
                        Some("text") => events.push(AgentEvent::Text(
                            item.get("text")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                        )),
                        Some("tool_use") => events.push(AgentEvent::ToolCall {
                            id: item
                                .get("id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            title: tool_title(item),
                            status: ToolStatus::Running,
                        }),
                        _ => {}
                    }
                }
            }
            "user" => {
                for item in content_items(&value) {
                    if item.get("type").and_then(Value::as_str) == Some("tool_result") {
                        events.push(AgentEvent::ToolCall {
                            id: item
                                .get("tool_use_id")
                                .and_then(Value::as_str)
                                .unwrap_or_default()
                                .to_owned(),
                            title: String::new(),
                            status: if item.get("is_error").and_then(Value::as_bool) == Some(true) {
                                ToolStatus::Failed
                            } else {
                                ToolStatus::Completed
                            },
                        });
                    }
                }
            }
            "result" => {
                self.in_turn = false;
                self.announce(value.get("session_id"), events);
                if let Some(cost) = result_cost(&value) {
                    events.push(AgentEvent::Cost(cost));
                }
                // The final message of the turn is the one a script waits for.
                if let Some(text) = value
                    .get("result")
                    .and_then(Value::as_str)
                    .filter(|text| !text.is_empty())
                {
                    events.push(AgentEvent::Text(text.to_owned()));
                }
                let stop_reason = if value.get("is_error").and_then(Value::as_bool) == Some(true) {
                    "error"
                } else {
                    value
                        .get("subtype")
                        .and_then(Value::as_str)
                        .unwrap_or("success")
                };
                events.push(AgentEvent::TurnEnded {
                    stop_reason: stop_reason.to_owned(),
                });
            }
            _ => {}
        }
    }

    /// `session_id` is announced once; `ready` with it, since `system/init` is
    /// the first event of a run.
    fn announce(&mut self, session_id: Option<&Value>, events: &mut Vec<AgentEvent>) {
        if let Some(session_id) = session_id
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            if self.session_id.as_deref() != Some(session_id) {
                self.session_id = Some(session_id.to_owned());
                events.push(AgentEvent::Session(session_id.to_owned()));
            }
        }
        self.ready = true;
        if !self.announced {
            self.announced = true;
            events.push(AgentEvent::Ready);
        }
    }
}

fn content_items(value: &Value) -> &[Value] {
    value
        .pointer("/message/content")
        .and_then(Value::as_array)
        .map_or(&[][..], Vec::as_slice)
}

/// `Bash(git status)`: the tool's name and the one input a human recognizes,
/// else a compact dump of the input.
fn tool_title(tool_use: &Value) -> String {
    let name = tool_use
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or("tool");
    let input = tool_use.get("input");
    let detail = input.and_then(|input| {
        for key in TITLE_KEYS {
            if let Some(value) = input.get(key).and_then(Value::as_str) {
                return Some(one_line(value));
            }
        }
        input
            .as_object()
            .filter(|object| !object.is_empty())
            .map(|_| input.to_string())
    });
    match detail {
        Some(detail) => format!("{name}({})", truncate_chars(&detail, MAX_TOOL_TITLE_CHARS)),
        None => name.to_owned(),
    }
}

fn result_cost(result: &Value) -> Option<crate::api::schema::DriverCost> {
    let usage = result.get("usage");
    let tokens_in = usage
        .and_then(|usage| usage.get("input_tokens"))
        .and_then(Value::as_u64);
    let tokens_out = usage
        .and_then(|usage| usage.get("output_tokens"))
        .and_then(Value::as_u64);
    let usd = result
        .get("total_cost_usd")
        .and_then(Value::as_f64)
        .filter(|usd| usd.is_finite());
    let model = result
        .pointer("/modelUsage")
        .and_then(Value::as_object)
        .and_then(|models| models.keys().next())
        .filter(|model| !model.is_empty())
        .map(|model| truncate_chars(model, MAX_TOOL_TITLE_CHARS));
    // A result without usage or cost reports nothing.
    (usd.is_some() || tokens_in.is_some() || tokens_out.is_some()).then_some(
        crate::api::schema::DriverCost {
            usd,
            tokens_in,
            tokens_out,
            model,
        },
    )
}

impl Backend for NativeBackend {
    fn start(&mut self, _out: &mut Vec<String>) {}

    fn prompt(&mut self, text: &str, out: &mut Vec<String>) {
        let mut line = json!({
            "type": "user",
            "message": { "role": "user", "content": text }
        })
        .to_string();
        line.push('\n');
        out.push(line);
        self.in_turn = true;
        self.ready = true;
    }

    /// Stream-json has no cancel: the bridge stops the run itself and reports
    /// the turn as cancelled.
    fn interrupt(&mut self, _out: &mut Vec<String>) {}

    /// Headless Claude Code asks for nothing; a tool that needs approval is denied.
    fn permission(
        &mut self,
        _request_id: &str,
        _option_id: Option<&str>,
        _out: &mut Vec<String>,
    ) -> bool {
        false
    }

    fn handle(&mut self, line: &str, _out: &mut Vec<String>, events: &mut Vec<AgentEvent>) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            return;
        };
        self.event(value, events);
    }

    fn is_ready(&self) -> bool {
        self.ready
    }

    /// `--resume <id>` is the CLI's own flag, so every run can be resumed.
    fn resume_supported(&self) -> bool {
        true
    }

    fn is_working(&self) -> bool {
        self.in_turn
    }

    fn open_permission(&self) -> Option<AgentEvent> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::DriverCost;

    fn drive(backend: &mut NativeBackend, line: &str) -> Vec<AgentEvent> {
        let mut out = Vec::new();
        let mut events = Vec::new();
        backend.handle(line, &mut out, &mut events);
        assert!(out.is_empty(), "stream-json writes no protocol replies");
        events
    }

    #[test]
    fn prompts_are_user_messages_and_init_announces_the_session() {
        let mut backend = NativeBackend::default();
        let mut out = Vec::new();
        backend.start(&mut out);
        assert!(out.is_empty() && !backend.is_ready());
        backend.prompt("summarize\nthe repo", &mut out);
        assert_eq!(
            out,
            vec![
                r#"{"message":{"content":"summarize\nthe repo","role":"user"},"type":"user"}"#
                    .to_string()
                    + "\n"
            ]
        );
        assert!(backend.is_working());
        assert_eq!(
            drive(
                &mut backend,
                r#"{"type":"system","subtype":"init","session_id":"sess-9","model":"claude-sonnet-4-5"}"#
            ),
            vec![AgentEvent::Session("sess-9".into()), AgentEvent::Ready]
        );
        assert!(backend.is_ready() && backend.resume_supported());
    }

    #[test]
    fn assistant_text_tool_use_and_results_are_events() {
        let mut backend = NativeBackend::default();
        assert_eq!(
            drive(
                &mut backend,
                r#"{"type":"assistant","message":{"role":"assistant","content":[{"type":"text","text":"Running it."},{"type":"tool_use","id":"toolu_1","name":"Bash","input":{"command":"git status","description":"x"}}]},"session_id":"s"}"#
            ),
            vec![
                AgentEvent::Text("Running it.".into()),
                AgentEvent::ToolCall {
                    id: "toolu_1".into(),
                    title: "Bash(git status)".into(),
                    status: ToolStatus::Running
                }
            ]
        );
        assert_eq!(
            drive(
                &mut backend,
                r#"{"type":"user","message":{"role":"user","content":[{"type":"tool_result","tool_use_id":"toolu_1","content":"ok"}]}}"#
            ),
            vec![AgentEvent::ToolCall {
                id: "toolu_1".into(),
                title: String::new(),
                status: ToolStatus::Completed
            }]
        );
        assert_eq!(
            drive(
                &mut backend,
                r#"{"type":"assistant","message":{"content":[{"type":"tool_use","id":"toolu_2","name":"Edit","input":{"file_path":"/a b.rs","old_string":"x"}},{"type":"tool_use","id":"toolu_3","name":"Custom","input":{"whatever":[1,2]}}]}}"#
            ),
            vec![
                AgentEvent::ToolCall {
                    id: "toolu_2".into(),
                    title: "Edit(/a b.rs)".into(),
                    status: ToolStatus::Running
                },
                AgentEvent::ToolCall {
                    id: "toolu_3".into(),
                    title: "Custom({\"whatever\":[1,2]})".into(),
                    status: ToolStatus::Running
                }
            ]
        );
        // A failed tool result and a non-JSON line.
        assert_eq!(
            drive(
                &mut backend,
                r#"{"type":"user","message":{"content":[{"type":"tool_result","tool_use_id":"toolu_3","is_error":true}]}}"#
            ),
            vec![AgentEvent::ToolCall {
                id: "toolu_3".into(),
                title: String::new(),
                status: ToolStatus::Failed
            }]
        );
        assert!(drive(&mut backend, "warning: something on stdout").is_empty());
    }

    #[test]
    fn the_result_event_reports_cost_and_ends_the_turn() {
        let mut backend = NativeBackend::default();
        let mut out = Vec::new();
        backend.prompt("go", &mut out);
        assert_eq!(
            drive(
                &mut backend,
                r#"{"type":"result","subtype":"success","is_error":false,"result":"done","session_id":"s1","usage":{"input_tokens":120,"output_tokens":30,"cache_read_input_tokens":80},"total_cost_usd":0.0123,"modelUsage":{"claude-sonnet-4-5":{}}}"#
            ),
            vec![
                AgentEvent::Session("s1".into()),
                AgentEvent::Ready,
                AgentEvent::Cost(DriverCost {
                    usd: Some(0.0123),
                    tokens_in: Some(120),
                    tokens_out: Some(30),
                    model: Some("claude-sonnet-4-5".into())
                }),
                AgentEvent::Text("done".into()),
                AgentEvent::TurnEnded {
                    stop_reason: "success".into()
                }
            ]
        );
        assert!(!backend.is_working());
        assert_eq!(
            drive(
                &mut backend,
                r#"{"type":"result","subtype":"success","is_error":true,"session_id":"s1"}"#
            ),
            vec![AgentEvent::TurnEnded {
                stop_reason: "error".into()
            }]
        );
    }
}
