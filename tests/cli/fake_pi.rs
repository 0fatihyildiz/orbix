use super::harness::*;

/// A fake `pi` that Orbix can resume after a server restart: it reports idle, records every
/// line it reads, and reports the command that resumes its own pane (`pi --session <path>`),
/// with a path per pane so two panes never share a session.
pub(super) fn write_resumable_pi(bin: &Path, sessions: &Path, prompts: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    fs::create_dir_all(sessions).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=pi\nseq=1\nreport() {{ seq=$((seq+1)); '{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state \"$1\" --seq $seq -- pi --session '{1}'/\"$ORBIX_PANE_ID\" >/dev/null 2>&1; }}\nreport idle\nwhile IFS= read -r line; do\n  printf '%s\\n' \"$line\" >> '{2}'\n  report working\n  /bin/sleep 0.2\n  report idle\ndone\n",
            env!("CARGO_BIN_EXE_orbix"),
            sessions.display(),
            prompts.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The saved session the harness's server writes under `config_home`.
pub(super) fn session_file(config_home: &Path) -> PathBuf {
    config_home.join(app_dir_name()).join("session.json")
}

/// Rewrites every saved agent name in the snapshot, as a hand-merged or hand-edited
/// session can carry duplicates.
pub(super) fn rewrite_agent_names(config_home: &Path, name: &str) {
    let path = session_file(config_home);
    let mut snapshot: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    let mut renamed = 0;
    for workspace in snapshot["workspaces"].as_array_mut().unwrap() {
        for tab in workspace["tabs"].as_array_mut().unwrap() {
            for pane in tab["panes"].as_object_mut().unwrap().values_mut() {
                if pane["agent_name"].is_string() {
                    pane["agent_name"] = serde_json::json!(name);
                    renamed += 1;
                }
            }
        }
    }
    assert!(renamed >= 2, "the snapshot names {renamed} agents");
    fs::write(&path, serde_json::to_vec(&snapshot).unwrap()).unwrap();
}

/// Stops the server through the CLI and waits for the process to exit.
pub(super) fn stop_server(orbix: SpawnedOrbix, socket_path: &Path) {
    let stopped = run_cli(socket_path, &["server", "stop"]);
    assert!(
        stopped.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&stopped.stderr)
    );
    let mut orbix = orbix;
    let pid = orbix.child.process_id();
    let exit_status = orbix.child.wait().unwrap();
    unregister_spawned_orbix_pid(pid);
    assert!(exit_status.success(), "server stop should exit cleanly");
}

/// The `agent list` entries once every named agent is back and idle after a restore.
pub(super) fn wait_for_agents(socket_path: &Path, names: &[&str]) -> Vec<serde_json::Value> {
    let found = wait_until(Duration::from_secs(30), Duration::from_millis(100), || {
        let Ok(listed) = serde_json::from_slice::<serde_json::Value>(
            &run_cli(socket_path, &["agent", "list"]).stdout,
        ) else {
            return false;
        };
        let agents = listed["result"]["agents"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        names.iter().all(|name| {
            agents.iter().any(|agent| {
                agent["name"] == *name
                    && matches!(agent["agent_status"].as_str(), Some("idle" | "done"))
                    && agent["launch_pending"] != true
            })
        })
    });
    assert!(found, "agents {names:?} did not come back idle");
    serde_json::from_slice::<serde_json::Value>(&run_cli(socket_path, &["agent", "list"]).stdout)
        .unwrap()["result"]["agents"]
        .as_array()
        .cloned()
        .unwrap()
}
