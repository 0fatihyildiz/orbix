use super::fake_pi::*;
use super::harness::*;
use serde_json::Value;

fn start_two_workers(socket_path: &Path, base: &Path) -> (String, String) {
    let created = run_cli_json(
        socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let lead_pane = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let caller = [("ORBIX_PANE_ID", lead_pane.as_str())];
    let mut panes = Vec::new();
    for name in ["worker-a", "worker-b"] {
        let spawned = run_cli_json_with_env(
            socket_path,
            &[
                "agent",
                "spawn",
                name,
                "--kind",
                "pi",
                "--team",
                "backend",
                "--timeout",
                "8000",
            ],
            &caller,
        );
        assert_eq!(spawned["result"]["type"], "agent_spawned", "{spawned}");
        panes.push(
            spawned["result"]["pane"]["pane_id"]
                .as_str()
                .unwrap()
                .to_string(),
        );
    }
    (panes[0].clone(), panes[1].clone())
}

/// Two agents with one name: every command that takes the target exits 3 with
/// `ambiguous_target` and the candidates, and changes nothing; the exact pane ids still work.
#[test]
fn an_agent_name_shared_by_two_panes_is_ambiguous_and_nothing_changes() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let prompts = base.join("pi-prompts");
    write_resumable_pi(&base.join("bin"), &base.join("sessions"), &prompts);

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &base.join("bin"),
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let (pane_a, pane_b) = start_two_workers(&socket_path, &base);
    wait_for_agents(&socket_path, &["worker-a", "worker-b"]);

    // A restored snapshot can carry one name twice; the resumed agents keep it.
    stop_server(orbix, &socket_path);
    rewrite_agent_names(&config_home, "worker");
    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &base.join("bin"),
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let agents = wait_for_agents(&socket_path, &["worker", "worker"]);
    let worker_pane_ids: Vec<&str> = agents
        .iter()
        .filter(|agent| agent["name"] == "worker")
        .filter_map(|agent| agent["pane_id"].as_str())
        .collect();
    assert_eq!(worker_pane_ids.len(), 2, "{agents:?}");
    assert!(worker_pane_ids.contains(&pane_a.as_str()));
    assert!(worker_pane_ids.contains(&pane_b.as_str()));

    let lead_pane = run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"][0]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let caller = [("ORBIX_PANE_ID", lead_pane.as_str())];
    for args in [
        &["agent", "get", "worker"][..],
        &["agent", "read", "worker"],
        &["agent", "rename", "worker", "reviewer"],
        &["agent", "tag", "worker", "--team", "frontend"],
        &["agent", "send-keys", "worker", "enter"],
        &[
            "agent",
            "send",
            "worker",
            "hello from the lead",
            "--no-inject",
        ],
        &["agent", "wait", "worker", "--timeout", "100"],
        &["approvals", "answer", "worker", "--keys", "y"],
    ] {
        let output = run_cli_with_env(&socket_path, args, &caller);
        assert_eq!(
            output.status.code(),
            Some(3),
            "orbix {}: stdout: {} stderr: {}",
            args.join(" "),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(error["error"]["code"], "ambiguous_target", "{args:?}");
        let candidates = error["error"]["candidates"].as_array().unwrap();
        assert_eq!(candidates.len(), 2, "{args:?}: {error}");
        for pane_id in &worker_pane_ids {
            assert!(
                candidates
                    .iter()
                    .any(|candidate| candidate["pane_id"] == *pane_id),
                "{args:?}: {error}"
            );
        }
        for candidate in candidates {
            for field in [
                "pane_id",
                "terminal_id",
                "workspace_id",
                "tab_id",
                "agent_status",
            ] {
                assert!(candidate[field].is_string(), "{args:?}: {candidate}");
            }
        }
    }

    // Nothing changed: both agents still answer to the shared name and nothing was typed.
    let after = run_cli_json(&socket_path, &["agent", "list"]);
    let workers: Vec<_> = after["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter(|agent| agent["name"] == "worker")
        .collect();
    assert_eq!(workers.len(), 2, "{after}");
    assert!(!fs::read_to_string(&prompts)
        .unwrap_or_default()
        .contains("hello from the lead"));

    // The exact pane id names one pane, whatever else it is called.
    let by_id = run_cli_json(&socket_path, &["agent", "get", &pane_a]);
    assert_eq!(by_id["result"]["agent"]["name"], "worker");
    let renamed = run_cli(&socket_path, &["agent", "rename", &pane_a, "solo"]);
    assert_eq!(
        renamed.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&renamed.stderr)
    );
    // With one holder left, the name resolves again.
    let unique = run_cli_json(&socket_path, &["agent", "get", "worker"]);
    assert_eq!(unique["result"]["agent"]["pane_id"], pane_b);

    cleanup_spawned_orbix(orbix, base);
}

/// A substring of a pane title or an agent name is not a target: it names nothing, while the
/// exact pane id and the exact name keep working.
#[test]
fn a_title_substring_is_not_a_target() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    write_resumable_pi(
        &base.join("bin"),
        &base.join("sessions"),
        &base.join("pi-prompts"),
    );

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &base.join("bin"),
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let (pane_a, pane_b) = start_two_workers(&socket_path, &base);
    wait_for_agents(&socket_path, &["worker-a", "worker-b"]);
    for (pane, label) in [(&pane_a, "build worker"), (&pane_b, "test worker")] {
        let renamed = run_cli(&socket_path, &["pane", "rename", pane, label]);
        assert_eq!(
            renamed.status.code(),
            Some(0),
            "{}",
            String::from_utf8_lossy(&renamed.stderr)
        );
    }
    let panes = run_cli_json(&socket_path, &["pane", "list"]);
    let titles: Vec<&str> = panes["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|pane| pane["label"].as_str())
        .collect();
    assert!(
        titles.contains(&"build worker") && titles.contains(&"test worker"),
        "{titles:?}"
    );

    // "worker" is inside both titles and both names, and is neither.
    for args in [
        &["agent", "get", "worker"][..],
        &["agent", "read", "worker"],
        &["agent", "send", "worker", "hello", "--no-inject"],
        &["pane", "get", "worker"],
        &["pane", "read", "worker"],
        &["pane", "close", "worker"],
        &["agent", "tag", "worker", "--team", "frontend"],
    ] {
        let output = run_cli(&socket_path, args);
        assert_eq!(output.status.code(), Some(1), "{args:?}");
        let error: Value = serde_json::from_slice(&output.stderr).unwrap();
        assert_eq!(
            error["error"]["code"],
            if args[0] == "pane" {
                "pane_not_found"
            } else {
                "agent_not_found"
            },
            "{args:?}"
        );
    }
    let listed = run_cli_json(&socket_path, &["pane", "list"]);
    assert_eq!(
        listed["result"]["panes"].as_array().unwrap().len(),
        3,
        "no pane closed"
    );

    let by_id = run_cli_json(&socket_path, &["pane", "get", &pane_a]);
    assert_eq!(by_id["result"]["pane"]["label"], "build worker");
    let by_name = run_cli_json(&socket_path, &["agent", "get", "worker-a"]);
    assert_eq!(by_name["result"]["agent"]["pane_id"], pane_a);

    cleanup_spawned_orbix(orbix, base);
}
