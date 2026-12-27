use super::fake_pi::*;
use super::harness::*;
use serde_json::Value;

/// Team membership is saved with the agent and restored with it: after a server restart the
/// resumed agents are still in their team, and team routing reaches every live member.
#[test]
fn team_membership_survives_a_server_restart() {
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
    let created = run_cli_json(
        &socket_path,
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
            socket_path.as_path(),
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
    // A third agent outside the team, tagged by hand and then untagged, proves the tag persists.
    let outsider = run_cli_json_with_env(
        &socket_path,
        &[
            "agent",
            "spawn",
            "solo",
            "--kind",
            "pi",
            "--timeout",
            "8000",
        ],
        &caller,
    );
    assert_eq!(
        outsider["result"]["agent"]["team"],
        serde_json::Value::Null,
        "{outsider}"
    );
    wait_for_agents(&socket_path, &["worker-a", "worker-b", "solo"]);
    let tagged = run_cli(
        &socket_path,
        &["agent", "tag", "solo", "--team", "frontend"],
    );
    assert_eq!(
        tagged.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&tagged.stderr)
    );
    // Tagging marks the session dirty, so the autosave writes the team without a stop.
    assert!(wait_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || fs::read_to_string(session_file(&config_home))
            .map(|saved| saved.contains("\"frontend\""))
            .unwrap_or(false),
    ));
    let saved: Value =
        serde_json::from_slice(&fs::read(session_file(&config_home)).unwrap()).unwrap();
    let saved_teams: Vec<(String, String)> = saved["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .flat_map(|workspace| workspace["tabs"].as_array().unwrap())
        .flat_map(|tab| tab["panes"].as_object().unwrap().values())
        .filter_map(|pane| {
            Some((
                pane["agent_name"].as_str()?.to_string(),
                pane["agent_team"].as_str()?.to_string(),
            ))
        })
        .collect();
    assert!(
        saved_teams.contains(&("worker-a".into(), "backend".into())),
        "{saved_teams:?}"
    );
    assert!(
        saved_teams.contains(&("solo".into(), "frontend".into())),
        "{saved_teams:?}"
    );

    stop_server(orbix, &socket_path);
    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &base.join("bin"),
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let agents = wait_for_agents(&socket_path, &["worker-a", "worker-b", "solo"]);
    let team_of = |name: &str| {
        agents
            .iter()
            .find(|agent| agent["name"] == name)
            .map(|agent| agent["team"].as_str().unwrap_or_default().to_string())
            .unwrap_or_default()
    };
    assert_eq!(team_of("worker-a"), "backend");
    assert_eq!(team_of("worker-b"), "backend");
    assert_eq!(team_of("solo"), "frontend");

    // `agent send --team` and `agent broadcast --team` reach every live member after the restart.
    for args in [
        &[
            "agent",
            "send",
            "backend",
            "after the restart",
            "--team",
            "--no-inject",
        ][..],
        &[
            "agent",
            "broadcast",
            "after the restart",
            "--team",
            "backend",
            "--no-inject",
        ],
    ] {
        let sent = run_cli_json_with_env(&socket_path, args, &caller);
        assert_eq!(sent["result"]["type"], "agent_broadcast", "{sent}");
        assert_eq!(sent["result"]["count"], 2, "{sent}");
        let delivered: Vec<&str> = sent["result"]["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|result| result["ok"] == true)
            .filter_map(|result| result["to"].as_str())
            .collect();
        assert!(
            delivered.contains(&"worker-a") && delivered.contains(&"worker-b"),
            "{sent}"
        );
    }
    let listed = run_cli_json(&socket_path, &["agent", "list"]);
    let teams: Vec<_> = listed["result"]["agents"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|agent| agent["team"].as_str())
        .collect();
    assert!(
        teams.contains(&"backend") && teams.contains(&"frontend"),
        "{listed}"
    );

    cleanup_spawned_orbix(orbix, base);
}
