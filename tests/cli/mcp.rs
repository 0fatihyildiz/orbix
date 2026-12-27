use super::harness::*;
use serde_json::json;
use std::os::unix::fs::PermissionsExt as _;
use std::sync::mpsc;

/// A running `orbix mcp` with a thread forwarding its stdout lines.
struct McpSession {
    child: std::process::Child,
    responses: mpsc::Receiver<String>,
}

impl McpSession {
    fn start(envs: &[(&str, &str)]) -> Self {
        let mut command = Command::new(env!("CARGO_BIN_EXE_orbix"));
        command
            .arg("mcp")
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .env_remove("ORBIX_CLIENT_SOCKET_PATH")
            .env_remove("ORBIX_ENV")
            .env_remove("ORBIX_SESSION")
            .env_remove("ORBIX_PANE_ID")
            .env_remove("ORBIX_MCP_CHILD");
        for (key, value) in envs {
            command.env(key, value);
        }
        let mut child = command.spawn().unwrap();
        let stdout = child.stdout.take().unwrap();
        let (sender, receiver) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stdout).lines() {
                let Ok(line) = line else { break };
                if sender.send(line).is_err() {
                    break;
                }
            }
        });
        Self {
            child,
            responses: receiver,
        }
    }

    fn send(&mut self, message: &serde_json::Value) {
        writeln!(self.child.stdin.as_mut().unwrap(), "{message}").unwrap();
    }

    fn response(&self, timeout: Duration) -> serde_json::Value {
        let line = self
            .responses
            .recv_timeout(timeout)
            .unwrap_or_else(|err| panic!("orbix mcp sent no response: {err}"));
        serde_json::from_str(&line).unwrap_or_else(|err| panic!("non-JSON line {line:?}: {err}"))
    }

    fn request(&mut self, id: i64, method: &str, params: serde_json::Value) -> serde_json::Value {
        self.send(&json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params}));
        self.response(Duration::from_secs(30))
    }

    fn initialize(&mut self, protocol_version: &str) -> serde_json::Value {
        let result = self.request(0, "initialize", json!({"protocolVersion": protocol_version, "capabilities": {}, "clientInfo": {"name": "test", "version": "0"}}));
        self.send(&json!({"jsonrpc": "2.0", "method": "notifications/initialized"}));
        result
    }

    fn call(&mut self, id: i64, name: &str, arguments: serde_json::Value) -> serde_json::Value {
        self.request(
            id,
            "tools/call",
            json!({"name": name, "arguments": arguments}),
        )
    }

    fn text(response: &serde_json::Value) -> &str {
        response["result"]["content"][0]["text"].as_str().unwrap()
    }

    /// Closes stdin and returns the exit code.
    fn finish(mut self) -> i32 {
        let stdin = self.child.stdin.take();
        drop(stdin);
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            match self.child.try_wait().unwrap() {
                Some(status) => {
                    assert_eq!(status.code(), Some(0), "stderr above");
                    return status.code().unwrap();
                }
                None if Instant::now() > deadline => {
                    let _ = self.child.kill();
                    panic!("orbix mcp did not exit after stdin closed");
                }
                None => thread::sleep(Duration::from_millis(20)),
            }
        }
    }
}

impl Drop for McpSession {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Answers `expected` CLI operations (skipping protocol pings) with `ok` and records them.
fn fake_cli_server(
    listener: UnixListener,
    expected: usize,
) -> thread::JoinHandle<Vec<serde_json::Value>> {
    thread::spawn(move || {
        let mut requests = Vec::new();
        while requests.len() < expected {
            let (mut stream, line) = accept_fake_cli_operation(&listener);
            requests.push(serde_json::from_str(&line).unwrap());
            let request: serde_json::Value = serde_json::from_str(&line).unwrap();
            writeln!(
                stream,
                "{}",
                json!({"id": request["id"], "result": {"type": "ok"}})
            )
            .unwrap();
            stream.flush().unwrap();
        }
        requests
    })
}

fn session_envs(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
) -> Vec<(String, String)> {
    vec![
        (
            "XDG_CONFIG_HOME".to_owned(),
            config_home.to_str().unwrap().to_owned(),
        ),
        (
            "XDG_RUNTIME_DIR".to_owned(),
            runtime_dir.to_str().unwrap().to_owned(),
        ),
        (
            "ORBIX_SOCKET_PATH".to_owned(),
            socket_path.to_str().unwrap().to_owned(),
        ),
    ]
}

fn envs(pairs: &[(String, String)]) -> Vec<(&str, &str)> {
    pairs
        .iter()
        .map(|(key, value)| (key.as_str(), value.as_str()))
        .collect()
}

#[test]
fn mcp_serves_orbix_tools_over_stdio_against_a_test_server() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let _server = spawn_named_server(&config_home, &runtime_dir, "mcp-tools");
    let socket_path = named_session_socket(&config_home, "mcp-tools");
    wait_for_socket(&socket_path, Duration::from_secs(20));
    let pairs = session_envs(&config_home, &runtime_dir, &socket_path);
    let mut mcp = McpSession::start(&envs(&pairs));

    let initialized = mcp.initialize("2025-06-18");
    assert_eq!(initialized["id"], 0);
    assert_eq!(initialized["result"]["protocolVersion"], "2025-06-18");
    assert_eq!(
        initialized["result"]["capabilities"],
        json!({"tools": {"listChanged": false}})
    );
    assert_eq!(initialized["result"]["serverInfo"]["name"], "orbix");
    assert!(initialized["result"]["serverInfo"]["version"]
        .as_str()
        .is_some_and(|version| !version.is_empty()));

    let listed = mcp.request(1, "tools/list", json!({}));
    let tools = listed["result"]["tools"].as_array().unwrap();
    assert!(tools.len() >= 20, "{tools:?}");
    for tool in tools {
        let name = tool["name"].as_str().unwrap();
        assert!(name.starts_with("orbix_"), "{name}");
        assert!(!tool["description"].as_str().unwrap().is_empty(), "{name}");
        assert_eq!(tool["inputSchema"]["type"], "object", "{name}");
        for required in tool["inputSchema"]["required"]
            .as_array()
            .into_iter()
            .flatten()
        {
            assert!(
                tool["inputSchema"]["properties"]
                    .get(required.as_str().unwrap())
                    .is_some(),
                "{name}"
            );
        }
    }
    assert!(tools.iter().any(|tool| tool["name"] == "orbix_agent_spawn"));

    let status = mcp.call(2, "orbix_status", json!({}));
    assert_ne!(status["result"]["isError"], true, "{status}");
    let status_text = McpSession::text(&status);
    let envelope: serde_json::Value = serde_json::from_str(status_text).unwrap();
    assert_eq!(envelope["server"]["status"], "running", "{status_text}");

    let kinds = mcp.call(3, "orbix_agent_kinds", json!({}));
    assert_ne!(kinds["result"]["isError"], true, "{kinds}");
    assert!(McpSession::text(&kinds).contains("\"kind\""), "{kinds}");

    let missing = mcp.call(4, "orbix_agent_get", json!({"target": "nobody"}));
    assert_eq!(missing["id"], 4);
    assert!(missing.get("error").is_none(), "{missing}");
    assert_eq!(missing["result"]["isError"], true, "{missing}");
    assert!(
        McpSession::text(&missing).contains("agent_not_found"),
        "{missing}"
    );

    let ping = mcp.request(5, "ping", json!({}));
    assert_eq!(ping, json!({"jsonrpc": "2.0", "id": 5, "result": {}}));

    assert_eq!(mcp.finish(), 0);
    cleanup_test_base(&base);
}

#[test]
fn mcp_answers_protocol_errors_and_exits_cleanly_without_a_server() {
    let base = unique_test_dir();
    let pairs = session_envs(
        &base.join("config"),
        &base.join("runtime"),
        &base.join("missing.sock"),
    );
    let mut mcp = McpSession::start(&envs(&pairs));

    mcp.send(&json!({}));
    mcp.child
        .stdin
        .as_mut()
        .unwrap()
        .write_all(b"not json\n")
        .unwrap();
    let invalid = mcp.response(Duration::from_secs(5));
    assert_eq!(invalid["error"]["code"], -32600);
    assert_eq!(invalid["id"], serde_json::Value::Null);
    let parse = mcp.response(Duration::from_secs(5));
    assert_eq!(parse["error"]["code"], -32700);
    assert_eq!(parse["id"], serde_json::Value::Null);

    let before = mcp.request(1, "tools/list", json!({}));
    assert_eq!(before["error"]["code"], -32002);
    assert_eq!(before["error"]["message"], "Server not initialized");
    let unknown_before = mcp.request(2, "no/such_method", json!({}));
    assert_eq!(unknown_before["error"]["code"], -32002);

    let negotiated = mcp.initialize("1999-01-01");
    assert_eq!(negotiated["result"]["protocolVersion"], "2025-11-25");
    let unknown = mcp.request(3, "no/such_method", json!({}));
    assert_eq!(unknown["error"]["code"], -32601);
    assert_eq!(
        unknown["error"]["message"],
        "Method not found: no/such_method"
    );
    let bad_params = mcp.request(4, "tools/call", json!({"name": "orbix_nope"}));
    assert_eq!(bad_params["error"]["code"], -32602);
    let bad_input = mcp.request(
        5,
        "tools/call",
        json!({"name": "orbix_agent_wait", "arguments": {"target": "a", "until": ["finished"]}}),
    );
    assert_eq!(bad_input["error"]["code"], -32602);

    // A CLI failure is a tool error result, never a protocol error.
    let offline = mcp.call(
        6,
        "orbix_agent_wait",
        json!({"target": "a", "timeout_ms": 1000}),
    );
    assert!(offline.get("error").is_none(), "{offline}");
    assert_eq!(offline["result"]["isError"], true, "{offline}");
    assert!(
        McpSession::text(&offline).starts_with("server_not_running"),
        "{offline}"
    );
    let usage = mcp.call(
        7,
        "orbix_agent_wait",
        json!({"target": "a", "timeout_ms": 1}),
    );
    assert_eq!(usage["result"]["isError"], true, "{usage}");
    assert!(usage.get("error").is_none(), "{usage}");

    assert_eq!(mcp.finish(), 0);
    cleanup_test_base(&base);
}

#[test]
fn mcp_tool_calls_run_the_cli_with_the_expected_requests() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let socket_path = base.join("orbix.sock");
    let listener = UnixListener::bind(&socket_path).unwrap();
    let server = fake_cli_server(listener, 5);
    let pairs = session_envs(&base.join("config"), &base.join("runtime"), &socket_path);
    let mut mcp = McpSession::start(&envs(&pairs));
    mcp.initialize("2025-11-25");

    mcp.call(
        1,
        "orbix_pane_run",
        json!({"pane": "1-1", "command": "echo hello"}),
    );
    mcp.call(
        2,
        "orbix_orchestrate_run",
        json!({
            "plan": {"workers": [{"name": "w", "kind": "pi", "task": "go"}]},
            "no_wait": true,
            "timeout_ms": 5000,
        }),
    );
    mcp.call(
        3,
        "orbix_pane_split",
        json!({"direction": "down", "cwd": "/repo", "no_focus": true}),
    );
    mcp.call(
        4,
        "orbix_agent_spawn",
        json!({"name": "w", "kind": "pi", "args": ["--full-auto"], "team": "backend"}),
    );
    let inbox = mcp.call(5, "orbix_agent_inbox", json!({"all": true}));
    assert_ne!(inbox["result"]["isError"], true, "{inbox}");

    let requests = server.join().unwrap();
    let methods: Vec<&str> = requests
        .iter()
        .map(|request| request["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        [
            "pane.send_input",
            "orchestrate.run",
            "pane.split",
            "agent.spawn",
            "agent.inbox"
        ]
    );
    assert_eq!(requests[0]["params"]["pane_id"], "1-1");
    assert_eq!(requests[0]["params"]["text"], "echo hello");
    assert_eq!(requests[0]["params"]["keys"], json!(["Enter"]));
    // The plan travels over stdin as `-`, with the flags overriding it.
    assert_eq!(requests[1]["params"]["workers"][0]["name"], "w");
    assert_eq!(requests[1]["params"]["workers"][0]["task"], "go");
    assert_eq!(requests[1]["params"]["wait"], false);
    assert_eq!(requests[1]["params"]["timeout"], 5000);
    assert_eq!(requests[2]["params"]["direction"], "down");
    assert_eq!(requests[2]["params"]["cwd"], "/repo");
    assert_eq!(requests[2]["params"]["focus"], false);
    // The caller context of the MCP process flows into the CLI.
    assert_eq!(requests[3]["params"]["name"], "w");
    assert_eq!(requests[3]["params"]["kind"], "pi");
    assert_eq!(requests[3]["params"]["args"], json!(["--full-auto"]));
    assert_eq!(requests[3]["params"]["team"], "backend");
    assert_eq!(requests[4]["params"]["all"], true);

    assert_eq!(mcp.finish(), 0);
    cleanup_test_base(&base);
}

/// A stand-in for the Orbix CLI: answers `status --json`, records its pid, then sleeps.
fn write_fake_child(path: &Path) {
    fs::write(
        path,
        "#!/bin/sh\ncase \"$*\" in\n  status*) printf '%s\\n' '{\"id\":\"cli:status\",\"result\":{\"type\":\"fake\"}}'; exit 0 ;;\nesac\necho $$ > \"$ORBIX_FAKE_PID_FILE\"\nexec sleep 30\n",
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

fn write_erroring_child(path: &Path) {
    fs::write(
        path,
        "#!/bin/sh\ncase \"$*\" in\n  'agent tag'*) echo '{\"id\":\"cli:agent:tag\",\"error\":{\"code\":\"agent_not_found\",\"message\":\"no agent nobody\"}}' >&2; exit 1 ;;\n  'agent get'*) echo 'usage: orbix agent get <target>' >&2; exit 2 ;;\n  'agent send'*) echo '{\"id\":\"cli:agent:send\",\"error\":{\"code\":\"ambiguous_target\",\"message\":\"agent target worker is ambiguous; candidates: w1:p1, w2:p1\",\"candidates\":[{\"terminal_id\":\"w1-1\",\"pane_id\":\"w1:p1\",\"workspace_id\":\"w1\",\"tab_id\":\"w1:t1\",\"agent_status\":\"idle\"},{\"terminal_id\":\"w2-1\",\"pane_id\":\"w2:p1\",\"workspace_id\":\"w2\",\"tab_id\":\"w2:t1\",\"agent_status\":\"working\"}]}}' >&2; exit 3 ;;\nesac\nexit 0\n",
    )
    .unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
}

#[test]
fn mcp_cancels_and_times_out_in_flight_calls_while_staying_responsive() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let fake_child = base.join("fake-orbix");
    write_fake_child(&fake_child);
    let pid_file = base.join("fake.pid");
    let mut pairs = session_envs(
        &base.join("config"),
        &base.join("runtime"),
        &base.join("missing.sock"),
    );
    pairs.push((
        "ORBIX_MCP_CHILD".to_owned(),
        fake_child.to_str().unwrap().to_owned(),
    ));
    pairs.push((
        "ORBIX_FAKE_PID_FILE".to_owned(),
        pid_file.to_str().unwrap().to_owned(),
    ));
    let mut mcp = McpSession::start(&envs(&pairs));
    mcp.initialize("2025-11-25");

    let status = mcp.call(1, "orbix_status", json!({}));
    assert_eq!(
        McpSession::text(&status),
        "{\"id\":\"cli:status\",\"result\":{\"type\":\"fake\"}}"
    );

    // A running call: cancellation kills the child and answers `cancelled`.
    mcp.send(&json!({"jsonrpc": "2.0", "id": 2, "method": "tools/call", "params": {"name": "orbix_agent_wait", "arguments": {"target": "a"}}}));
    let running_pid = wait_for_pid_file(&pid_file, Duration::from_secs(5)).unwrap();
    let ping = mcp.request(99, "ping", json!({}));
    assert_eq!(ping["result"], json!({}));
    let started = Instant::now();
    mcp.send(&json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 2, "reason": "user"}}));
    let cancelled = mcp.response(Duration::from_secs(5));
    assert_eq!(cancelled["id"], 2);
    assert_eq!(cancelled["result"]["isError"], true, "{cancelled}");
    assert_eq!(McpSession::text(&cancelled), "cancelled");
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(
        wait_for_pid_exit(running_pid, Duration::from_secs(5)),
        "the CLI child survived cancellation"
    );

    // Queued calls can be cancelled before they start.
    mcp.send(&json!({"jsonrpc": "2.0", "id": 3, "method": "tools/call", "params": {"name": "orbix_agent_wait", "arguments": {"target": "a"}}}));
    mcp.send(&json!({"jsonrpc": "2.0", "id": 4, "method": "tools/call", "params": {"name": "orbix_agent_wait", "arguments": {"target": "b"}}}));
    mcp.send(
        &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 4}}),
    );
    mcp.send(
        &json!({"jsonrpc": "2.0", "method": "notifications/cancelled", "params": {"requestId": 3}}),
    );
    for id in [3, 4] {
        let response = mcp.response(Duration::from_secs(5));
        assert_eq!(response["id"], id, "{response}");
        assert_eq!(McpSession::text(&response), "cancelled", "{response}");
    }

    // `timeout_ms` bounds the whole call.
    let started = Instant::now();
    let timed_out = mcp.call(
        5,
        "orbix_agent_wait",
        json!({"target": "a", "timeout_ms": 300}),
    );
    assert_eq!(timed_out["result"]["isError"], true, "{timed_out}");
    assert_eq!(
        McpSession::text(&timed_out),
        "timeout: orbix agent wait a --timeout 300 exceeded 2300 ms"
    );
    assert!(started.elapsed() < Duration::from_secs(5));

    assert_eq!(mcp.finish(), 0);
    cleanup_test_base(&base);
}

#[test]
fn mcp_maps_cli_exit_codes_to_tool_results() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let fake_child = base.join("fake-orbix");
    write_erroring_child(&fake_child);
    let mut pairs = session_envs(
        &base.join("config"),
        &base.join("runtime"),
        &base.join("missing.sock"),
    );
    pairs.push((
        "ORBIX_MCP_CHILD".to_owned(),
        fake_child.to_str().unwrap().to_owned(),
    ));
    let mut mcp = McpSession::start(&envs(&pairs));
    mcp.initialize("2025-11-25");

    // Exit 1: the stderr envelope becomes `code: message`.
    let failed = mcp.call(
        1,
        "orbix_agent_tag",
        json!({"target": "nobody", "team": "x"}),
    );
    assert_eq!(failed["result"]["isError"], true, "{failed}");
    assert_eq!(
        McpSession::text(&failed),
        "agent_not_found: no agent nobody"
    );
    // Exit 2: the usage text.
    let usage = mcp.call(2, "orbix_agent_get", json!({"target": "nobody"}));
    assert_eq!(usage["result"]["isError"], true, "{usage}");
    assert_eq!(McpSession::text(&usage), "usage: orbix agent get <target>");
    // Exit 0 without output.
    let quiet = mcp.call(
        3,
        "orbix_pane_run",
        json!({"pane": "w1:p1", "command": "ls"}),
    );
    assert_ne!(quiet["result"]["isError"], true, "{quiet}");
    assert_eq!(McpSession::text(&quiet), "ok");
    // Exit 3: an ambiguous target hands the agent the whole envelope, not `code: message`,
    // so it can pick a pane from `candidates` and call again.
    let ambiguous = mcp.call(
        4,
        "orbix_agent_send",
        json!({"to": "worker", "text": "ship it"}),
    );
    assert_eq!(ambiguous["result"]["isError"], true, "{ambiguous}");
    let envelope: serde_json::Value = serde_json::from_str(McpSession::text(&ambiguous))
        .unwrap_or_else(|error| panic!("{}: {error}", McpSession::text(&ambiguous)));
    assert_eq!(envelope["id"], "cli:agent:send");
    assert_eq!(envelope["error"]["code"], "ambiguous_target");
    let candidates = envelope["error"]["candidates"]
        .as_array()
        .expect("candidates");
    assert_eq!(
        candidates
            .iter()
            .map(|candidate| candidate["pane_id"].as_str().unwrap())
            .collect::<Vec<_>>(),
        ["w1:p1", "w2:p1"]
    );
    assert_eq!(candidates[1]["agent_status"], "working");

    assert_eq!(mcp.finish(), 0);
    cleanup_test_base(&base);
}

#[test]
fn mcp_exits_zero_on_sigterm_after_killing_the_running_tool() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let fake_child = base.join("fake-orbix");
    write_fake_child(&fake_child);
    let pid_file = base.join("fake.pid");
    let mut pairs = session_envs(
        &base.join("config"),
        &base.join("runtime"),
        &base.join("missing.sock"),
    );
    pairs.push((
        "ORBIX_MCP_CHILD".to_owned(),
        fake_child.to_str().unwrap().to_owned(),
    ));
    pairs.push((
        "ORBIX_FAKE_PID_FILE".to_owned(),
        pid_file.to_str().unwrap().to_owned(),
    ));
    let mut mcp = McpSession::start(&envs(&pairs));
    mcp.initialize("2025-11-25");
    mcp.send(&json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {"name": "orbix_agent_wait", "arguments": {"target": "a"}}}));
    let child_pid = wait_for_pid_file(&pid_file, Duration::from_secs(5)).unwrap();
    assert_eq!(
        unsafe { libc::kill(mcp.child.id() as libc::pid_t, libc::SIGTERM) },
        0
    );
    let status = mcp.child.wait().unwrap();
    assert_eq!(status.code(), Some(0), "{status}");
    assert!(
        wait_for_pid_exit(child_pid, Duration::from_secs(5)),
        "the CLI child survived SIGTERM"
    );
    cleanup_test_base(&base);
}
