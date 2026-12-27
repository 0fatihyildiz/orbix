use super::harness::*;

fn write_fake_pi(base: &Path) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;

    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=pi\n'{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state idle >/dev/null\nwhile IFS= read -r prompt; do :; done\n",
            env!("CARGO_BIN_EXE_orbix"),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
    bin
}

struct Server {
    orbix: SpawnedOrbix,
    socket_path: PathBuf,
    base: PathBuf,
    root_pane: String,
    workspace_id: String,
    state_envs: [(&'static str, String); 1],
}

fn spawn_with_agents() -> Server {
    let base = unique_test_dir();
    let bin = write_fake_pi(&base);
    let socket_path = base.join("runtime").join("orbix.sock");
    let state_envs = [("XDG_STATE_HOME", base.join("state").display().to_string())];
    let state: [(&str, &str); 1] = [(state_envs[0].0, state_envs[0].1.as_str())];
    // The fake agent runs behind the real `sh` and `env` the allow-listed launch
    // line needs.
    let orbix = spawn_orbix_with_bin_ahead_and_env(
        &base.join("config"),
        &base.join("runtime"),
        &socket_path,
        &bin,
        &state,
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let root_pane = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let workspace_id = run_cli_json(&socket_path, &["workspace", "list"])["result"]["workspaces"]
        [0]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    Server {
        orbix,
        socket_path,
        base,
        root_pane,
        workspace_id,
        state_envs,
    }
}

fn audit_records(server: &Server) -> Vec<serde_json::Value> {
    let envs: [(&str, &str); 1] = [(server.state_envs[0].0, server.state_envs[0].1.as_str())];
    run_cli_json_with_env(
        &server.socket_path,
        &["audit", "tail", "--json", "-n", "500"],
        &envs,
    )
    .as_array()
    .cloned()
    .unwrap_or_default()
}

/// Runs the CLI as if from inside `pane`: every request carries that caller.
fn as_pane(server: &Server, pane: &str, args: &[&str]) -> std::process::Output {
    run_cli_with_env(&server.socket_path, args, &[("ORBIX_PANE_ID", pane)])
}

fn as_pane_json(server: &Server, pane: &str, args: &[&str]) -> serde_json::Value {
    parse_cli_json_output(args, as_pane(server, pane, args))
}

fn spawn_agent(server: &Server, from: &str, args: &[&str]) -> serde_json::Value {
    let mut full = vec!["agent", "spawn"];
    full.extend_from_slice(args);
    full.push("--kind");
    full.push("pi");
    as_pane_json(server, from, &full)
}

fn pane_grants(server: &Server, pane: &str) -> serde_json::Value {
    run_cli_json(&server.socket_path, &["pane", "get", pane])["result"]["pane"]["grants"].clone()
}

fn assert_denied(output: &std::process::Output, pane: &str, grant: &str, method: &str) {
    assert_eq!(
        output.status.code(),
        Some(1),
        "{} {method}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr)
        .unwrap_or_else(|err| panic!("{err}: {}", String::from_utf8_lossy(&output.stderr)));
    assert_eq!(error["error"]["code"], "permission_denied");
    assert_eq!(
        error["error"]["message"],
        format!("pane {pane} lacks grant {grant} for {method}")
    );
}

fn worker_grants() -> serde_json::Value {
    serde_json::json!(["read", "write", "spawn", "orchestrate"])
}

#[test]
fn a_spawned_worker_inherits_grants_without_manage_and_cannot_manage() {
    let server = spawn_with_agents();
    let root = server.root_pane.clone();
    // A pane created without pane context has every grant.
    assert_eq!(
        pane_grants(&server, &root),
        serde_json::json!(["read", "write", "spawn", "orchestrate", "manage"])
    );

    let spawned = spawn_agent(&server, &root, &["worker"]);
    assert_eq!(spawned["result"]["type"], "agent_spawned");
    let worker = spawned["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(spawned["result"]["pane"]["grants"], worker_grants());
    assert_eq!(spawned["result"]["agent"]["grants"], worker_grants());
    assert_eq!(pane_grants(&server, &worker), worker_grants());
    assert_eq!(
        run_cli_json(&server.socket_path, &["agent", "get", "worker"])["result"]["agent"]["grants"],
        worker_grants()
    );
    let listed = run_cli_json(&server.socket_path, &["pane", "list"]);
    assert_eq!(
        listed["result"]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|pane| pane["pane_id"] == worker.as_str())
            .unwrap()["grants"],
        worker_grants()
    );
    let grants = run_cli_json(
        &server.socket_path,
        &["agent", "grants", "worker", "--json"],
    );
    assert_eq!(
        grants,
        serde_json::json!({
            "id": "cli:agent:grants",
            "result": {"type": "grants", "target": "worker", "agent": "worker", "pane_id": worker, "grants": worker_grants()}
        })
    );
    let text = run_cli(&server.socket_path, &["agent", "grants", "worker"]);
    assert!(text.status.success());
    assert_eq!(
        String::from_utf8_lossy(&text.stdout),
        format!("worker\tpane {worker}\tgrants: read, write, spawn, orchestrate\n")
    );

    // The worker may read, write, spawn, and orchestrate, and nothing else.
    // `server stop` reports its refusal in the session-stop shape.
    let stop = as_pane(&server, &worker, &["server", "stop"]);
    assert_eq!(
        stop.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&stop.stderr)
    );
    assert!(String::from_utf8_lossy(&stop.stderr)
        .contains(&format!("\"code\":\"permission_denied\",\"message\":\"pane {worker} lacks grant manage for server.stop\"")));
    assert!(run_cli_json(&server.socket_path, &["pane", "list"])
        .get("error")
        .is_none());
    assert_denied(
        &as_pane(
            &server,
            &worker,
            &["workspace", "close", &server.workspace_id],
        ),
        &worker,
        "manage",
        "workspace.close",
    );
    assert_denied(
        &as_pane(&server, &worker, &["tab", "close", "w1:t1"]),
        &worker,
        "manage",
        "tab.close",
    );
    assert_denied(
        &as_pane(&server, &worker, &["agent", "rename", "worker", "boss"]),
        &worker,
        "manage",
        "agent.rename",
    );
    assert!(as_pane(&server, &worker, &["pane", "list"])
        .status
        .success());
    assert!(as_pane(&server, &worker, &["agent", "inbox"])
        .status
        .success());
    assert!(as_pane(
        &server,
        &worker,
        &["pane", "split", "--direction", "right", "--no-focus"]
    )
    .status
    .success());
    assert!(as_pane(&server, &worker, &["tab", "create", "--no-focus"])
        .status
        .success());

    // Another agent from the human's pane: the worker can message it.
    let peer = spawn_agent(&server, &root, &["peer"]);
    let peer_pane = peer["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(peer["result"]["pane"]["grants"], worker_grants());
    assert_ne!(peer_pane, worker);
    let sent = as_pane_json(
        &server,
        &worker,
        &["agent", "send", "peer", "hello from worker"],
    );
    assert_eq!(sent["result"]["type"], "agent_message_sent");
    assert!(sent.get("error").is_none(), "{sent}");
    assert!(
        as_pane(&server, &worker, &["agent", "broadcast", "team note"])
            .status
            .success()
    );

    // A grandchild inherits the worker's grants: no escalation, `manage` never appears.
    let grandchild = spawn_agent(&server, &worker, &["grandchild"]);
    assert_eq!(grandchild["result"]["pane"]["grants"], worker_grants());
    let grandchild_pane = grandchild["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let stop = as_pane(&server, &grandchild_pane, &["server", "stop"]);
    assert_eq!(stop.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&stop.stderr).contains("permission_denied"));

    // A pane the worker splits is restricted the same way, whichever way the
    // caller is spelled: envelope only, parameter only, both.
    let split = as_pane_json(
        &server,
        &worker,
        &["pane", "split", "--direction", "right", "--no-focus"],
    );
    assert_eq!(split["result"]["pane"]["grants"], worker_grants());
    let parameter_only = send_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"raw","method":"pane.split","params":{{"target_pane_id":"{root}","direction":"right","caller_pane_id":"{worker}"}}}}"#
        ),
    );
    assert_eq!(parameter_only["result"]["pane"]["grants"], worker_grants());
    let envelope_wins = send_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"raw","method":"pane.split","params":{{"target_pane_id":"{root}","direction":"right","caller_pane_id":"{root}"}},"caller_pane_id":"{worker}"}}"#
        ),
    );
    assert_eq!(
        envelope_wins["result"]["pane"]["grants"],
        worker_grants(),
        "{envelope_wins}"
    );

    // Requests with no caller keep full access and create unrestricted panes.
    let human_split = run_cli_json(
        &server.socket_path,
        &["pane", "split", "--direction", "right", "--no-focus"],
    );
    assert_eq!(
        human_split["result"]["pane"]["grants"],
        serde_json::json!(["read", "write", "spawn", "orchestrate", "manage"])
    );
    assert!(
        run_cli(&server.socket_path, &["tab", "create", "--no-focus"])
            .status
            .success()
    );

    // The journal names the agent behind each request from the worker's pane.
    let journal = audit_records(&server);
    let records: Vec<&serde_json::Value> = journal
        .iter()
        .filter(|record| record["actor"]["pane_id"] == worker.as_str())
        .collect();
    assert!(records
        .iter()
        .any(|record| record["method"] == "agent.send" && record["outcome"] == "ok"));
    assert!(records
        .iter()
        .any(|record| record["method"] == "server.stop"
            && record["outcome"] == "error"
            && record["error"] == "permission_denied"));
    for record in records {
        assert_eq!(
            record["actor"],
            serde_json::json!({"kind": "pane", "pane_id": worker.as_str(), "agent": "worker"})
        );
    }

    cleanup_spawned_orbix(server.orbix, server.base);
}

#[test]
fn restricted_and_escalating_grants_are_refused_or_narrowed() {
    let server = spawn_with_agents();
    let root = server.root_pane.clone();

    // `--grants read`: the worker can only read.
    let reader = spawn_agent(&server, &root, &["reader", "--grants", "read"]);
    assert_eq!(
        reader["result"]["pane"]["grants"],
        serde_json::json!(["read"])
    );
    let reader_pane = reader["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(as_pane(&server, &reader_pane, &["pane", "list"])
        .status
        .success());
    assert_denied(
        &as_pane(&server, &reader_pane, &["agent", "send", "reader2", "hi"]),
        &reader_pane,
        "write",
        "agent.send",
    );
    assert_denied(
        &as_pane(&server, &reader_pane, &["agent", "prompt", "reader", "hi"]),
        &reader_pane,
        "write",
        "agent.prompt",
    );
    let denied_spawn = as_pane(
        &server,
        &reader_pane,
        &["agent", "spawn", "child", "--kind", "pi"],
    );
    assert_denied(&denied_spawn, &reader_pane, "spawn", "agent.spawn");
    let denied_raw = send_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"raw","method":"pane.split","params":{{"target_pane_id":"{root}","direction":"right"}},"caller_pane_id":"{reader_pane}"}}"#
        ),
    );
    assert_eq!(denied_raw["error"]["code"], "permission_denied");
    assert_eq!(
        denied_raw["error"]["message"],
        format!("pane {reader_pane} lacks grant spawn for pane.split")
    );

    // A human pane may narrow but not widen: `manage` is never inherited.
    let escalation = as_pane(
        &server,
        &root,
        &[
            "agent", "spawn", "boss", "--kind", "pi", "--grants", "manage",
        ],
    );
    assert_eq!(escalation.status.code(), Some(2));
    let escalation: serde_json::Value = serde_json::from_slice(&escalation.stderr).unwrap();
    assert_eq!(escalation["error"]["code"], "grant_escalation");
    assert_eq!(
        run_cli_with_env(
            &server.socket_path,
            &[
                "agent",
                "spawn",
                "boss",
                "--kind",
                "pi",
                "--grants",
                "read,manage"
            ],
            &[("ORBIX_PANE_ID", root.as_str())]
        )
        .status
        .code(),
        Some(2)
    );
    assert!(run_cli_json(&server.socket_path, &["agent", "list"])
        .get("error")
        .is_none());

    // Narrowing is fine. A worker that may spawn still cannot widen: anything
    // beyond its own grants, and `manage` in particular, is a usage error.
    let narrow = spawn_agent(&server, &root, &["narrow", "--grants", "read,write,spawn"]);
    assert_eq!(
        narrow["result"]["pane"]["grants"],
        serde_json::json!(["read", "write", "spawn"])
    );
    let narrow_pane = narrow["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let widen = as_pane(
        &server,
        &narrow_pane,
        &[
            "agent",
            "spawn",
            "wider",
            "--kind",
            "pi",
            "--grants",
            "read,write,spawn,orchestrate",
        ],
    );
    assert_eq!(widen.status.code(), Some(2));
    let widen: serde_json::Value = serde_json::from_slice(&widen.stderr).unwrap();
    assert_eq!(widen["error"]["code"], "grant_escalation");
    assert!(widen["error"]["message"]
        .as_str()
        .unwrap()
        .contains(&format!(
            "grants read, write, spawn, orchestrate exceed what pane {narrow_pane} may give"
        )));
    let manage = as_pane(
        &server,
        &narrow_pane,
        &[
            "agent",
            "spawn",
            "wider",
            "--kind",
            "pi",
            "--grants",
            "read,manage",
        ],
    );
    assert_eq!(manage.status.code(), Some(2));
    let same = spawn_agent(&server, &narrow_pane, &["same"]);
    assert_eq!(
        same["result"]["pane"]["grants"],
        serde_json::json!(["read", "write", "spawn"])
    );
    let narrowed_child = as_pane_json(
        &server,
        &narrow_pane,
        &[
            "pane",
            "split",
            "--direction",
            "right",
            "--no-focus",
            "--grants",
            "write",
        ],
    );
    assert_eq!(
        narrowed_child["result"]["pane"]["grants"],
        serde_json::json!(["write"])
    );
    let child = narrowed_child["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    // A pane without `read` cannot even pass the CLI's protocol probe.
    let denied = as_pane(&server, &child, &["pane", "list"]);
    assert_eq!(denied.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&denied.stderr)
        .contains(&format!("pane {child} lacks grant read for ping")));
    // Through the raw socket the write-only pane can still send: only the CLI's
    // `ping` probe needs `read`.
    let sent = send_request(
        &server.socket_path,
        &format!(
            r#"{{"id":"raw","method":"agent.send","params":{{"to":"narrow","text":"still writing"}},"caller_pane_id":"{child}"}}"#
        ),
    );
    assert_eq!(sent["result"]["type"], "agent_message_sent", "{sent}");

    // A worker without `spawn` is refused before the app sees the request.
    let writer = spawn_agent(&server, &root, &["writer", "--grants", "read,write"]);
    let writer_pane = writer["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_denied(
        &as_pane(
            &server,
            &writer_pane,
            &[
                "agent", "spawn", "child", "--kind", "pi", "--grants", "read",
            ],
        ),
        &writer_pane,
        "spawn",
        "agent.spawn",
    );

    // Unknown grant names are usage errors before anything is sent.
    let bogus = run_cli_with_env(
        &server.socket_path,
        &[
            "agent",
            "spawn",
            "x",
            "--kind",
            "pi",
            "--grants",
            "read,admin",
        ],
        &[("ORBIX_PANE_ID", root.as_str())],
    );
    assert_eq!(bogus.status.code(), Some(2));

    cleanup_spawned_orbix(server.orbix, server.base);
}
