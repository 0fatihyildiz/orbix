//! JSON-RPC 2.0 handling for the MCP stdio transport: one input line in, one
//! response out. Pure, so the stdio loop and the tests share it.

use serde_json::{json, Map, Value};

use super::runner::{Invocation, Runner};
use super::tools;

pub(crate) const LATEST_PROTOCOL_VERSION: &str = "2025-11-25";
const SUPPORTED_PROTOCOL_VERSIONS: [&str; 2] = ["2025-06-18", LATEST_PROTOCOL_VERSION];

const PARSE_ERROR: i64 = -32700;
const INVALID_REQUEST: i64 = -32600;
const METHOD_NOT_FOUND: i64 = -32601;
const INVALID_PARAMS: i64 = -32602;
const SERVER_NOT_INITIALIZED: i64 = -32002;

/// What the stdio loop does with one input line.
pub(crate) enum Action {
    None,
    /// Ready now; write it before reading the next line.
    Respond(Value),
    /// Runs a CLI command; write its response when it finishes.
    Call(Job),
}

/// A queued `tools/call`.
pub(crate) struct Job {
    id: Value,
    invocation: Invocation,
}

impl Job {
    /// Runs the CLI command and shapes the response; a failing tool is a
    /// result, never a protocol error.
    pub(crate) fn run(self, runner: &dyn Runner) -> Value {
        response(
            self.id,
            super::runner::tool_result(runner.run(&self.invocation), &self.invocation),
        )
    }
}

/// Request-level state: the session opens with `initialize`.
pub(crate) struct Session {
    initialized: bool,
}

impl Session {
    pub(crate) fn new() -> Self {
        Self { initialized: false }
    }

    pub(crate) fn handle_line(&mut self, line: &str) -> Action {
        let request = match parse(line) {
            Ok(Parsed::Blank) => return Action::None,
            Ok(Parsed::Invalid) => {
                return Action::Respond(error(Value::Null, INVALID_REQUEST, "Invalid Request"));
            }
            Err(()) => return Action::Respond(error(Value::Null, PARSE_ERROR, "Parse error")),
            Ok(Parsed::Request(request)) => request,
        };
        let id = match request_id(&request) {
            Ok(id) => id,
            Err(()) => {
                return Action::Respond(error(Value::Null, INVALID_REQUEST, "Invalid Request"));
            }
        };
        let Some(method) = request.get("method").and_then(Value::as_str) else {
            return match id {
                Some(id) => Action::Respond(error(id, INVALID_REQUEST, "Invalid Request")),
                None => Action::None,
            };
        };
        let params = request.get("params").unwrap_or(&Value::Null);
        let Some(id) = id else {
            // Notifications, including `notifications/initialized`, get no response.
            return Action::None;
        };
        match method {
            "initialize" => {
                self.initialized = true;
                Action::Respond(response(id, initialize(params)))
            }
            _ if !self.initialized => {
                Action::Respond(error(id, SERVER_NOT_INITIALIZED, "Server not initialized"))
            }
            "ping" => Action::Respond(response(id, json!({}))),
            "tools/list" => Action::Respond(response(id, tools::list())),
            "tools/call" => self.call(id, params),
            _ => Action::Respond(error(
                id,
                METHOD_NOT_FOUND,
                format!("Method not found: {method}"),
            )),
        }
    }
}

impl Session {
    fn call(&mut self, id: Value, params: &Value) -> Action {
        let invalid = |message: String| Action::Respond(error(id.clone(), INVALID_PARAMS, message));
        let Some(arguments) = params.as_object() else {
            return invalid("tools/call params must be an object".to_owned());
        };
        let Some(name) = arguments.get("name").and_then(Value::as_str) else {
            return invalid("tools/call requires a string name".to_owned());
        };
        let Some(tool) = tools::find(name) else {
            return invalid(format!("Unknown tool: {name}"));
        };
        let tool_arguments = match arguments.get("arguments") {
            None | Some(Value::Null) => Map::new(),
            Some(Value::Object(map)) => map.clone(),
            Some(_) => return invalid("tools/call arguments must be an object".to_owned()),
        };
        match tools::invoke(tool, &tool_arguments) {
            Ok(invocation) => Action::Call(Job { id, invocation }),
            Err(message) => invalid(message),
        }
    }
}

enum Parsed {
    /// Blank line: ignore.
    Blank,
    /// A JSON-RPC request or notification object.
    Request(Map<String, Value>),
    /// Valid JSON that is not a JSON-RPC 2.0 object.
    Invalid,
}

/// `Err` is text that is not JSON.
fn parse(line: &str) -> Result<Parsed, ()> {
    if line.trim().is_empty() {
        return Ok(Parsed::Blank);
    }
    match serde_json::from_str::<Value>(line) {
        Ok(Value::Object(map)) if map.get("jsonrpc").and_then(Value::as_str) == Some("2.0") => {
            Ok(Parsed::Request(map))
        }
        Ok(_) => Ok(Parsed::Invalid),
        Err(_) => Err(()),
    }
}

/// `Ok(None)` for a notification, `Err` for an id that is not a string, number or null.
fn request_id(request: &Map<String, Value>) -> Result<Option<Value>, ()> {
    match request.get("id") {
        None => Ok(None),
        Some(value @ (Value::String(_) | Value::Number(_) | Value::Null)) => {
            Ok(Some(value.clone()))
        }
        Some(_) => Err(()),
    }
}

fn initialize(params: &Value) -> Value {
    let requested = params["protocolVersion"].as_str().unwrap_or_default();
    let protocol_version = if SUPPORTED_PROTOCOL_VERSIONS.contains(&requested) {
        requested
    } else {
        LATEST_PROTOCOL_VERSION
    };
    json!({
        "protocolVersion": protocol_version,
        "capabilities": { "tools": { "listChanged": false } },
        "serverInfo": { "name": "orbix", "version": crate::build_info::version() },
    })
}

fn response(id: Value, result: Value) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "result": result })
}

fn error(id: Value, code: i64, message: impl AsRef<str>) -> Value {
    json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message.as_ref() } })
}

#[cfg(test)]
mod tests {
    use super::super::runner::Outcome;
    use super::*;

    /// Records invocations and answers with scripted outcomes.
    struct FakeRunner {
        invocations: std::sync::Mutex<Vec<Invocation>>,
        outcomes: std::sync::Mutex<Vec<Outcome>>,
    }

    impl FakeRunner {
        fn new(outcomes: Vec<Outcome>) -> Self {
            let mut outcomes = outcomes;
            // `run` pops from the back; answer in the order the calls arrive.
            outcomes.reverse();
            Self {
                invocations: std::sync::Mutex::new(Vec::new()),
                outcomes: std::sync::Mutex::new(outcomes),
            }
        }

        fn calls(&self) -> Vec<Invocation> {
            self.invocations.lock().unwrap().clone()
        }
    }

    impl Runner for FakeRunner {
        fn run(&self, invocation: &Invocation) -> Outcome {
            self.invocations.lock().unwrap().push(invocation.clone());
            self.outcomes
                .lock()
                .unwrap()
                .pop()
                .unwrap_or_else(|| Outcome::ok("{\"id\":\"x\",\"result\":{}}"))
        }
    }

    /// Scripted lines through a session that never runs a tool.
    fn plain<S: AsRef<str>>(lines: &[S]) -> Vec<String> {
        let mut session = Session::new();
        lines
            .iter()
            .filter_map(|line| match session.handle_line(line.as_ref()) {
                Action::None => None,
                Action::Respond(response) => Some(response),
                Action::Call(_) => panic!("unexpected tool call"),
            })
            .map(|response| response.to_string())
            .collect()
    }

    fn script(runner: &FakeRunner, lines: &[String]) -> Vec<String> {
        let mut session = Session::new();
        lines
            .iter()
            .filter_map(|line| match session.handle_line(line) {
                Action::None => None,
                Action::Respond(response) => Some(response),
                Action::Call(job) => Some(job.run(runner)),
            })
            .map(|response| response.to_string())
            .collect()
    }

    fn request(id: i64, method: &str, params: Value) -> String {
        json!({ "jsonrpc": "2.0", "id": id, "method": method, "params": params }).to_string()
    }

    fn initialized(lines: &[String]) -> Vec<String> {
        let mut all = vec![request(0, "initialize", json!({}))];
        all.extend(lines.iter().cloned());
        all
    }

    fn init_result(protocol_version: &str) -> String {
        format!(
            r#"{{"id":0,"jsonrpc":"2.0","result":{{"capabilities":{{"tools":{{"listChanged":false}}}},"protocolVersion":"{protocol_version}","serverInfo":{{"name":"orbix","version":"{}"}}}}}}"#,
            crate::build_info::version()
        )
    }

    const PARSE: &str =
        r#"{"error":{"code":-32700,"message":"Parse error"},"id":null,"jsonrpc":"2.0"}"#;
    const INVALID: &str =
        r#"{"error":{"code":-32600,"message":"Invalid Request"},"id":null,"jsonrpc":"2.0"}"#;
    const NOT_INITIALIZED: &str =
        r#"{"error":{"code":-32002,"message":"Server not initialized"},"id":1,"jsonrpc":"2.0"}"#;

    #[test]
    fn invalid_json_is_a_parse_error_and_blank_lines_are_ignored() {
        assert_eq!(plain(&["not json"]), [PARSE]);
        assert_eq!(
            plain(&["[1,2,3]", "{", "\"text\""]),
            [INVALID, PARSE, INVALID]
        );
        assert!(plain(&["", "  ", "\t"]).is_empty());
    }

    #[test]
    fn requests_outside_the_protocol_are_invalid_requests() {
        assert_eq!(
            plain(&[r#"{"jsonrpc":"1.0","id":7,"method":"ping"}"#]),
            [INVALID]
        );
        assert_eq!(
            plain(&[r#"{"jsonrpc":"2.0","id":[1],"method":"ping"}"#]),
            [INVALID]
        );
        assert_eq!(
            plain(&[r#"{"jsonrpc":"2.0","id":7}"#]),
            [r#"{"error":{"code":-32600,"message":"Invalid Request"},"id":7,"jsonrpc":"2.0"}"#]
        );
        // A notification with no method has nothing to answer.
        assert!(plain(&[r#"{"jsonrpc":"2.0","method":5}"#, r#"{"jsonrpc":"2.0"}"#]).is_empty());
    }

    #[test]
    fn every_request_before_initialize_is_rejected() {
        assert_eq!(
            plain(&[
                &request(1, "tools/list", Value::Null),
                &request(1, "ping", Value::Null),
                &request(1, "tools/call", json!({"name": "orbix_status"})),
                &request(1, "no/such_method", Value::Null),
            ]),
            [
                NOT_INITIALIZED,
                NOT_INITIALIZED,
                NOT_INITIALIZED,
                NOT_INITIALIZED
            ]
        );
    }

    #[test]
    fn initialize_negotiates_the_protocol_version_and_opens_the_session() {
        for (requested, answered) in [
            ("2025-06-18", "2025-06-18"),
            ("2025-11-25", "2025-11-25"),
            ("2024-11-05", "2025-11-25"),
        ] {
            let mut lines = initialized(&[
                r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned(),
                request(1, "ping", Value::Null),
            ]);
            lines[0] = request(0, "initialize", json!({"protocolVersion": requested}));
            assert_eq!(
                plain(&lines),
                [
                    init_result(answered),
                    r#"{"id":1,"jsonrpc":"2.0","result":{}}"#.to_owned(),
                ]
            );
        }
        // No requested version answers with the latest; initializing twice is harmless.
        let lines = initialized(&[request(0, "initialize", Value::Null)]);
        assert_eq!(
            plain(&lines),
            [
                init_result(LATEST_PROTOCOL_VERSION),
                init_result(LATEST_PROTOCOL_VERSION)
            ]
        );
    }

    #[test]
    fn tools_list_is_the_tool_table() {
        let out = plain(&initialized(&[request(1, "tools/list", Value::Null)]));
        let response: Value = serde_json::from_str(&out[1]).unwrap();
        assert_eq!(response["id"], 1);
        assert_eq!(response["result"], tools::list());
        assert!(response["result"]["tools"].as_array().unwrap().len() >= 20);
    }

    #[test]
    fn unknown_methods_are_not_found_and_notifications_are_silent() {
        let lines = initialized(&[
            r#"{"jsonrpc":"2.0","id":1,"method":"resources/list"}"#.to_owned(),
            r#"{"jsonrpc":"2.0","id":"two","method":"no/such_method"}"#.to_owned(),
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#.to_owned(),
            r#"{"jsonrpc":"2.0","method":"notifications/progress","params":{"progressToken":1}}"#
                .to_owned(),
            r#"{"jsonrpc":"2.0","method":"no/such_notification"}"#.to_owned(),
        ]);
        assert_eq!(
            plain(&lines),
            [
                init_result(LATEST_PROTOCOL_VERSION),
                r#"{"error":{"code":-32601,"message":"Method not found: resources/list"},"id":1,"jsonrpc":"2.0"}"#.to_owned(),
                r#"{"error":{"code":-32601,"message":"Method not found: no/such_method"},"id":"two","jsonrpc":"2.0"}"#.to_owned(),
            ]
        );
    }

    #[test]
    fn tools_call_runs_the_cli_and_returns_its_output_verbatim() {
        let runner = FakeRunner::new(vec![Outcome::ok(
            "{\"id\":\"cli:agent:list\",\"result\":{\"agents\":[]}}\n",
        )]);
        let out = script(
            &runner,
            &initialized(&[request(
                1,
                "tools/call",
                json!({"name": "orbix_agent_list", "arguments": {}}),
            )]),
        );
        assert_eq!(
            out[1],
            r#"{"id":1,"jsonrpc":"2.0","result":{"content":[{"text":"{\"id\":\"cli:agent:list\",\"result\":{\"agents\":[]}}","type":"text"}]}}"#
        );
        assert_eq!(runner.calls()[0].args, ["agent", "list"]);
    }

    #[test]
    fn failing_tools_are_error_results_not_protocol_errors() {
        let runner = FakeRunner::new(vec![
            Outcome::exited(
                1,
                "{\"id\":\"cli:agent:get\",\"error\":{\"code\":\"agent_not_found\",\"message\":\"no agent nobody\"}}",
            ),
            Outcome::exited(2, "error: unexpected argument '--bogus'"),
        ]);
        let out = script(
            &runner,
            &initialized(&[
                request(
                    1,
                    "tools/call",
                    json!({"name": "orbix_agent_get", "arguments": {"target": "nobody"}}),
                ),
                request(
                    2,
                    "tools/call",
                    json!({"name": "orbix_pane_run", "arguments": {"pane": "w1:p1", "command": "x"}}),
                ),
            ]),
        );
        assert_eq!(
            out[1..],
            [
                r#"{"id":1,"jsonrpc":"2.0","result":{"content":[{"text":"agent_not_found: no agent nobody","type":"text"}],"isError":true}}"#,
                r#"{"id":2,"jsonrpc":"2.0","result":{"content":[{"text":"error: unexpected argument '--bogus'","type":"text"}],"isError":true}}"#,
            ]
        );
    }

    #[test]
    fn tools_call_rejects_unknown_tools_and_malformed_params() {
        let runner = FakeRunner::new(Vec::new());
        let out = script(
            &runner,
            &initialized(&[
                r#"{"jsonrpc":"2.0","id":1,"method":"tools/call","params":"orbix_status"}"#
                    .to_owned(),
                request(2, "tools/call", json!({"name": 4})),
                request(3, "tools/call", json!({"name": "orbix_nope"})),
                request(
                    4,
                    "tools/call",
                    json!({"name": "orbix_agent_get", "arguments": "reviewer"}),
                ),
                request(
                    5,
                    "tools/call",
                    json!({"name": "orbix_agent_get", "arguments": {"target": 1}}),
                ),
            ]),
        );
        let errors: Vec<(i64, String)> = out[1..]
            .iter()
            .map(|line| {
                let error = serde_json::from_str::<Value>(line).unwrap()["error"].clone();
                (
                    error["code"].as_i64().unwrap(),
                    error["message"].as_str().unwrap().to_owned(),
                )
            })
            .collect();
        assert_eq!(
            errors,
            [
                (-32602, "tools/call params must be an object".to_owned()),
                (-32602, "tools/call requires a string name".to_owned()),
                (-32602, "Unknown tool: orbix_nope".to_owned()),
                (-32602, "tools/call arguments must be an object".to_owned()),
                (-32602, "\"target\" must be a string".to_owned()),
            ]
        );
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn tool_calls_without_an_id_are_not_run() {
        let runner = FakeRunner::new(Vec::new());
        let lines = initialized(&[
            r#"{"jsonrpc":"2.0","method":"tools/call","params":{"name":"orbix_status"}}"#
                .to_owned(),
        ]);
        assert_eq!(
            script(&runner, &lines),
            [init_result(LATEST_PROTOCOL_VERSION)]
        );
        assert!(runner.calls().is_empty());
    }

    #[test]
    fn default_call_limit_is_ten_minutes() {
        assert_eq!(
            super::tools::DEFAULT_CALL_LIMIT,
            std::time::Duration::from_secs(600)
        );
    }
}
