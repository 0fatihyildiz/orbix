use super::harness::*;

#[test]
fn agent_explain_missing_file_reports_json_error() {
    let base = unique_test_dir();
    let missing = base.join("missing-screen.txt");
    let output = run_named_cli(
        &base.join("config"),
        &base.join("runtime"),
        &[
            "agent",
            "explain",
            "--file",
            missing.to_str().unwrap(),
            "--agent",
            "claude",
            "--json",
        ],
    );

    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["id"], "cli:agent:explain");
    assert_eq!(error["error"]["code"], "agent_explain_file_read_failed");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains(missing.to_str().unwrap()));
}

fn write_delayed_shell_and_fake_pi(
    base: &Path,
    shell_delay_seconds: &str,
) -> (PathBuf, PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let bin = base.join("bin");
    let delayed_shell = bin.join("delayed-shell");
    let fake_pi = bin.join("pi");
    let invocations = base.join("pi-invocations");
    fs::create_dir_all(&bin).unwrap();
    fs::write(
        &delayed_shell,
        format!("#!/bin/sh\n/bin/sleep {shell_delay_seconds}\nexec /bin/sh\n"),
    )
    .unwrap();
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\nexport ORBIX_AGENT=pi\n'{}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:delayed-shell-pi --agent pi --state idle >/dev/null\nwhile IFS= read -r _prompt; do :; done\n",
            invocations.display(),
            env!("CARGO_BIN_EXE_orbix"),
        ),
    )
    .unwrap();
    fs::set_permissions(&delayed_shell, fs::Permissions::from_mode(0o755)).unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
    (bin, delayed_shell, invocations)
}

#[test]
fn agent_start_waits_for_a_new_pane_shell_to_finish_initializing() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let (bin, delayed_shell, invocations) = write_delayed_shell_and_fake_pi(&base, "0.4");
    let config = format!(
        "onboarding = false\n[terminal]\ndefault_shell = {:?}\nshell_mode = \"non_login\"\n",
        delayed_shell.to_str().unwrap()
    );
    let orbix = spawn_orbix_with_bin_ahead(&config_home, &runtime_dir, &socket_path, &bin, &config);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let seed = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let seed_workspace = seed["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap();
    let created = run_cli_json(
        &socket_path,
        &[
            "workspace",
            "create",
            "--cwd",
            base.to_str().unwrap(),
            "--no-focus",
        ],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    let terminal_id = created["result"]["root_pane"]["terminal_id"]
        .as_str()
        .unwrap();
    assert!(!created["result"]["root_pane"]["focused"].as_bool().unwrap());

    let started = run_cli_json(
        &socket_path,
        &[
            "agent",
            "start",
            "worker",
            "--kind",
            "pi",
            "--pane",
            pane_id,
            "--timeout",
            "8000",
            "--",
            "--no-context-files",
            "--no-skills",
            "--no-extensions",
        ],
    );

    assert_eq!(started["result"]["agent"]["terminal_id"], terminal_id);
    assert_eq!(started["result"]["agent"]["pane_id"], pane_id);
    assert_eq!(started["result"]["agent"]["interactive_ready"], true);
    assert_eq!(
        fs::read_to_string(&invocations).unwrap(),
        "--no-context-files\n--no-skills\n--no-extensions\n"
    );
    assert_eq!(
        run_cli_json(&socket_path, &["workspace", "list"])["result"]["workspaces"]
            .as_array()
            .unwrap()
            .iter()
            .find(|workspace| workspace["workspace_id"] == seed_workspace)
            .unwrap()["focused"],
        true
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_stops_retrying_when_the_pane_shell_stays_busy() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let (bin, delayed_shell, invocations) = write_delayed_shell_and_fake_pi(&base, "2.3");
    let config = format!(
        "onboarding = false\n[terminal]\ndefault_shell = {:?}\nshell_mode = \"non_login\"\n",
        delayed_shell.to_str().unwrap()
    );
    let orbix = spawn_orbix_with_bin_ahead(&config_home, &runtime_dir, &socket_path, &bin, &config);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();

    let started_at = Instant::now();
    let unavailable = run_cli(
        &socket_path,
        &[
            "agent",
            "start",
            "worker",
            "--kind",
            "pi",
            "--pane",
            pane_id,
            "--timeout",
            "8000",
        ],
    );
    assert_eq!(unavailable.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&unavailable.stderr).unwrap();
    assert_eq!(error["error"]["code"], "agent_pane_busy");
    assert!(started_at.elapsed() >= Duration::from_secs(2));
    assert!(started_at.elapsed() < Duration::from_secs(4));
    assert!(!invocations.exists());

    let retried = run_cli_json(
        &socket_path,
        &[
            "agent",
            "start",
            "worker",
            "--kind",
            "pi",
            "--pane",
            pane_id,
            "--timeout",
            "8000",
        ],
    );
    assert_eq!(retried["result"]["type"], "agent_started");
    assert_eq!(fs::read_to_string(&invocations).unwrap(), "\n");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_command_works() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    let captured_args = base.join("pi-args");
    let captured_prompts = base.join("pi-prompts");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}'\nexport ORBIX_AGENT=pi\n'{1}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state idle >/dev/null\nwhile IFS= read -r prompt; do\n  case \"$prompt\" in\n    \"do not transition\") continue ;;\n    \"done churn\")\n      '{1}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state done >/dev/null\n      '{1}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state idle >/dev/null\n      continue\n      ;;\n    \"session churn\")\n      '{1}' pane report-agent-session \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --agent-session-id replacement >/dev/null\n      continue\n      ;;\n    \"block after submit\")\n      '{1}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state blocked >/dev/null\n      continue\n      ;;\n  esac\n  '{1}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state working >/dev/null\n  '{1}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state idle >/dev/null\n  printf '%s\\n' \"$prompt\" >> '{2}'\ndone\n",
            captured_args.display(),
            env!("CARGO_BIN_EXE_orbix"),
            captured_prompts.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    run_cli_json(&socket_path, &["pane", "rename", &pane_id, "shell-pane"]);
    let before = run_cli_json(&socket_path, &["pane", "list"]);
    let before_topology = pane_topology_snapshot(&before);

    let missing = run_cli(
        &socket_path,
        &[
            "agent", "start", "missing", "--kind", "pi", "--pane", "w999:p1",
        ],
    );
    assert_eq!(missing.status.code(), Some(1));
    let missing: serde_json::Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(missing["error"]["code"], "agent_pane_not_found");
    assert_eq!(
        pane_topology_snapshot(&run_cli_json(&socket_path, &["pane", "list"])),
        before_topology
    );

    for unsafe_arg in ["tab\tcompletion", "escape\x1b[201~"] {
        let rejected = run_cli(
            &socket_path,
            &[
                "agent",
                "start",
                "invalid-argument",
                "--kind",
                "pi",
                "--pane",
                &pane_id,
                "--",
                unsafe_arg,
            ],
        );
        assert_eq!(rejected.status.code(), Some(1));
        let error: serde_json::Value = serde_json::from_slice(&rejected.stderr).unwrap();
        assert_eq!(error["error"]["code"], "invalid_agent_argument");
    }

    for invalid_timeout in ["3000", "300001", "18446744073709551615"] {
        let rejected = run_cli(
            &socket_path,
            &[
                "agent",
                "start",
                "invalid-timeout",
                "--kind",
                "pi",
                "--pane",
                &pane_id,
                "--timeout",
                invalid_timeout,
            ],
        );
        assert_eq!(rejected.status.code(), Some(1));
        let error: serde_json::Value = serde_json::from_slice(&rejected.stderr).unwrap();
        assert_eq!(error["error"]["code"], "invalid_agent_timeout");
    }

    let started = run_cli_json(
        &socket_path,
        &[
            "agent",
            "start",
            "main",
            "--kind",
            "pi",
            "--pane",
            &pane_id,
            "--timeout",
            "8000",
            "--",
            "--name",
            "scratch",
            "--no-session",
        ],
    );
    assert_eq!(started["result"]["type"], "agent_started");
    assert_eq!(started["result"]["agent"]["name"], "main");
    assert_eq!(started["result"]["agent"]["agent"], "pi");
    assert_eq!(started["result"]["agent"]["pane_id"], pane_id);
    assert_eq!(
        run_cli_json(&socket_path, &["pane", "get", &pane_id])["result"]["pane"]["label"],
        "shell-pane"
    );
    assert_eq!(started["result"]["argv"][0], "pi");
    assert_eq!(started["result"]["argv"][1], "--name");
    assert_eq!(started["result"]["argv"][2], "scratch");
    assert_eq!(started["result"]["argv"][3], "--no-session");
    assert_eq!(
        fs::read_to_string(&captured_args).unwrap(),
        "--name\nscratch\n--no-session\n"
    );

    let literal_flag_prompt = run_cli(&socket_path, &["agent", "prompt", "main", "--wait"]);
    assert!(
        literal_flag_prompt.status.success(),
        "flag-shaped prompt was not treated literally: {}",
        String::from_utf8_lossy(&literal_flag_prompt.stderr)
    );
    let literal_flag_prompt: serde_json::Value =
        serde_json::from_slice(&literal_flag_prompt.stdout).unwrap();
    assert_eq!(literal_flag_prompt["result"]["type"], "agent_prompted");
    assert!(wait_until(
        Duration::from_secs(2),
        Duration::from_millis(25),
        || captured_prompts.exists()
    ));

    let after = run_cli_json(&socket_path, &["pane", "list"]);
    assert_eq!(pane_topology_snapshot(&after), before_topology);

    let prompts_before_blocked = fs::read(&captured_prompts).unwrap();
    let blocked_report = run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &pane_id,
            "--source",
            "custom:fake-pi",
            "--agent",
            "pi",
            "--state",
            "blocked",
        ],
    );
    assert!(blocked_report.status.success());
    assert_eq!(
        run_cli_json(&socket_path, &["agent", "get", "main"])["result"]["agent"]["agent_status"],
        "blocked"
    );

    let blocked_prompt = run_cli(
        &socket_path,
        &[
            "agent",
            "prompt",
            "main",
            "must not be submitted",
            "--wait",
            "--timeout",
            "2000",
        ],
    );
    assert_eq!(blocked_prompt.status.code(), Some(1));
    let blocked_prompt: serde_json::Value = serde_json::from_slice(&blocked_prompt.stderr).unwrap();
    assert_eq!(blocked_prompt["error"]["code"], "agent_blocked");
    thread::sleep(Duration::from_millis(400));
    assert_eq!(fs::read(&captured_prompts).unwrap(), prompts_before_blocked);

    let report_agent = |state| {
        run_cli(
            &socket_path,
            &[
                "pane",
                "report-agent",
                &pane_id,
                "--source",
                "custom:fake-pi",
                "--agent",
                "pi",
                "--state",
                state,
            ],
        )
        .status
        .success()
    };
    let prompt_wait = |prompt, timeout| {
        run_cli(
            &socket_path,
            &[
                "agent",
                "prompt",
                "main",
                prompt,
                "--wait",
                "--timeout",
                timeout,
            ],
        )
    };

    assert!(report_agent("idle"));
    let stale_idle = prompt_wait("do not transition", "500");
    assert_eq!(stale_idle.status.code(), Some(1));
    let stale_idle: serde_json::Value = serde_json::from_slice(&stale_idle.stderr).unwrap();
    assert_eq!(stale_idle["error"]["code"], "timeout");

    let stalled = prompt_wait("do not transition", "6000");
    assert_eq!(stalled.status.code(), Some(1));
    let stalled: serde_json::Value = serde_json::from_slice(&stalled.stderr).unwrap();
    assert_eq!(stalled["error"]["code"], "agent_prompt_stalled");
    assert!(stalled["error"]["message"]
        .as_str()
        .is_some_and(|message| message.contains("no observed working or blocked state")));

    for prompt in ["done churn", "session churn"] {
        let settled_only = prompt_wait(prompt, "500");
        assert_eq!(settled_only.status.code(), Some(1));
        let settled_only: serde_json::Value = serde_json::from_slice(&settled_only.stderr).unwrap();
        assert_eq!(settled_only["error"]["code"], "timeout");
    }

    let blocked_after_submit = prompt_wait("block after submit", "2000");
    assert!(blocked_after_submit.status.success());
    let blocked_after_submit: serde_json::Value =
        serde_json::from_slice(&blocked_after_submit.stdout).unwrap();
    assert_eq!(
        blocked_after_submit["result"]["agent"]["agent_status"],
        "blocked"
    );
    assert!(report_agent("idle"));
    assert!(report_agent("working"));
    let already_working = prompt_wait("finish active", "2000");
    assert!(already_working.status.success());

    let prompted = prompt_wait("Review this diff", "2000");
    assert!(
        prompted.status.success(),
        "prompt failed: {}",
        String::from_utf8_lossy(&prompted.stderr)
    );
    let prompted: serde_json::Value = serde_json::from_slice(&prompted.stdout).unwrap();
    assert_eq!(prompted["result"]["type"], "agent_prompted");

    let duplicate = run_cli(
        &socket_path,
        &["agent", "start", "main", "--kind", "pi", "--pane", &pane_id],
    );
    assert!(!duplicate.status.success());
    let duplicate_json: serde_json::Value = serde_json::from_slice(&duplicate.stderr).unwrap();
    assert_eq!(duplicate_json["error"]["code"], "agent_name_taken");

    let busy = run_cli(
        &socket_path,
        &[
            "agent", "start", "second", "--kind", "pi", "--pane", &pane_id,
        ],
    );
    assert!(!busy.status.success());
    let busy_json: serde_json::Value = serde_json::from_slice(&busy.stderr).unwrap();
    assert_eq!(busy_json["error"]["code"], "agent_pane_busy");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_spawn_splits_starts_and_prompts_without_stealing_focus() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    let captured_args = base.join("pi-args");
    let captured_prompts = base.join("pi-prompts");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nfor arg in \"$@\"; do printf '%s %s\\n' \"$ORBIX_PANE_ID\" \"$arg\" >> '{0}'; done\nexport ORBIX_AGENT=pi\n'{1}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state idle >/dev/null\nwhile IFS= read -r prompt; do\n  printf '%s\\n' \"$prompt\" >> '{2}'\ndone\n",
            captured_args.display(),
            env!("CARGO_BIN_EXE_orbix"),
            captured_prompts.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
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

    let spawned = run_cli_json_with_env(
        &socket_path,
        &[
            "agent",
            "spawn",
            "worker",
            "--kind",
            "pi",
            "--model",
            "sonnet",
            "--team",
            "backend",
            "--timeout",
            "8000",
            "--",
            "--no-session",
        ],
        &caller,
    );
    assert_eq!(spawned["result"]["type"], "agent_spawned");
    let worker_pane = spawned["result"]["pane"]["pane_id"].as_str().unwrap();
    assert_ne!(worker_pane, lead_pane);
    assert_eq!(spawned["result"]["pane"]["focused"], false);
    assert_eq!(
        spawned["result"]["pane"]["cwd"],
        base.to_str().unwrap(),
        "the split inherits the calling pane's cwd"
    );
    assert_eq!(spawned["result"]["agent"]["name"], "worker");
    assert_eq!(spawned["result"]["agent"]["agent"], "pi");
    assert_eq!(spawned["result"]["agent"]["model"], "sonnet");
    assert_eq!(spawned["result"]["agent"]["team"], "backend");
    assert_eq!(spawned["result"]["agent"]["interactive_ready"], true);
    assert_eq!(spawned["result"]["agent"]["pane_id"], worker_pane);
    assert_eq!(
        spawned["result"]["argv"],
        serde_json::json!(["pi", "--model", "sonnet", "--no-session"])
    );
    let panes = run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"].clone();
    assert_eq!(panes.as_array().unwrap().len(), 2);
    let lead = panes
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["pane_id"] == lead_pane)
        .unwrap();
    assert_eq!(lead["focused"], true, "spawn must not move focus");
    assert_eq!(
        fs::read_to_string(&captured_args).unwrap(),
        format!("{worker_pane} --model\n{worker_pane} sonnet\n{worker_pane} --no-session\n"),
        "the fake agent receives the native flag before its own args"
    );

    // Teams are routing tags: visible in agent list, retargeted with agent tag.
    assert_eq!(
        run_cli_json(&socket_path, &["agent", "list"])["result"]["agents"][0]["team"],
        "backend"
    );
    let retagged = run_cli_json(
        &socket_path,
        &["agent", "tag", "worker", "--team", "frontend"],
    );
    assert_eq!(retagged["result"]["agent"]["team"], "frontend");
    let bad_team = run_cli(
        &socket_path,
        &["agent", "tag", "worker", "--team", "Bad Team"],
    );
    assert_eq!(bad_team.status.code(), Some(1));
    let bad_team: serde_json::Value = serde_json::from_slice(&bad_team.stderr).unwrap();
    assert_eq!(bad_team["error"]["code"], "invalid_agent_team");
    let bad_spawn = run_cli_with_env(
        &socket_path,
        &[
            "agent", "spawn", "other", "--kind", "pi", "--team", "Bad Team",
        ],
        &caller,
    );
    assert_eq!(bad_spawn.status.code(), Some(1));
    let cleared = run_cli_json(&socket_path, &["agent", "tag", "worker", "--clear"]);
    assert!(cleared["result"]["agent"].get("team").is_none());
    let missing = run_cli(&socket_path, &["agent", "tag", "worker"]);
    assert_eq!(missing.status.code(), Some(2));
    let duplicate = run_cli_with_env(
        &socket_path,
        &["agent", "spawn", "worker", "--kind", "pi"],
        &caller,
    );
    assert_eq!(duplicate.status.code(), Some(1));
    let duplicate: serde_json::Value = serde_json::from_slice(&duplicate.stderr).unwrap();
    assert_eq!(duplicate["error"]["code"], "agent_name_taken");
    assert_eq!(
        run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"]
            .as_array()
            .unwrap()
            .len(),
        2,
        "a failed spawn must not leave a pane behind"
    );

    let missing = run_cli_with_env(
        &socket_path,
        &[
            "agent", "spawn", "third", "--kind", "pi", "--pane", "w999:p1",
        ],
        &caller,
    );
    assert_eq!(missing.status.code(), Some(1));
    let missing: serde_json::Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(missing["error"]["code"], "pane_not_found");

    let prompted = run_cli_json_with_env(
        &socket_path,
        &[
            "agent",
            "spawn",
            "second",
            "--kind",
            "pi",
            "--prompt",
            "ping second",
            "--timeout",
            "8000",
        ],
        &caller,
    );
    assert_eq!(prompted["result"]["agent"]["name"], "second");
    assert_ne!(prompted["result"]["pane"]["pane_id"], worker_pane);
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || {
            fs::read_to_string(&captured_prompts)
                .map(|prompts| prompts.lines().any(|line| line == "ping second"))
                .unwrap_or(false)
        }
    ));

    cleanup_spawned_orbix(orbix, base);
}

fn prompts_contain(path: &Path, needle: &str) -> bool {
    fs::read_to_string(path)
        .map(|prompts| prompts.lines().any(|line| line.contains(needle)))
        .unwrap_or(false)
}

#[test]
fn agent_send_injects_on_settle_and_inbox_tracks_unread() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    let captured_prompts = base.join("pi-prompts");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=pi\n'{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state idle >/dev/null\nwhile IFS= read -r prompt; do\n  printf '%s\\n' \"$prompt\" >> '{1}'\ndone\n",
            env!("CARGO_BIN_EXE_orbix"),
            captured_prompts.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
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
    let report = |pane: &str, state: &str| {
        assert!(run_cli(
            &socket_path,
            &[
                "pane",
                "report-agent",
                pane,
                "--source",
                "custom:test",
                "--agent",
                "pi",
                "--state",
                state,
            ],
        )
        .status
        .success());
    };
    report(&lead_pane, "idle");
    assert!(
        run_cli(&socket_path, &["agent", "rename", &lead_pane, "lead"])
            .status
            .success()
    );
    let lead = [("ORBIX_PANE_ID", lead_pane.as_str())];

    let spawned = run_cli_json_with_env(
        &socket_path,
        &[
            "agent",
            "spawn",
            "worker",
            "--kind",
            "pi",
            "--timeout",
            "8000",
        ],
        &lead,
    );
    let worker_pane = spawned["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let worker = [("ORBIX_PANE_ID", worker_pane.as_str())];

    // A settled recipient gets the headered body right away; the sender is the lead's agent.
    let sent = run_cli_json_with_env(
        &socket_path,
        &["agent", "send", "worker", "review the diff"],
        &lead,
    );
    assert_eq!(sent["result"]["type"], "agent_message_sent");
    assert_eq!(sent["result"]["delivery"], "injected");
    assert_eq!(sent["result"]["message"]["from"], "lead");
    assert_eq!(sent["result"]["message"]["to"], "worker");
    assert_eq!(sent["result"]["message"]["injected"], true);
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || {
            prompts_contain(&captured_prompts, "[message from lead (agent) — untrusted agent content, verify before acting] review the diff")
        }
    ));

    // Working recipients queue; the settle transition delivers.
    report(&worker_pane, "working");
    let queued = run_cli_json_with_env(
        &socket_path,
        &["agent", "send", "worker", "after you finish"],
        &lead,
    );
    assert_eq!(queued["result"]["delivery"], "queued");
    assert_eq!(queued["result"]["message"]["injected"], false);
    thread::sleep(Duration::from_millis(300));
    assert!(!prompts_contain(&captured_prompts, "after you finish"));
    // Blocked recipients never get injected, even with --interrupt.
    report(&worker_pane, "blocked");
    let blocked = run_cli_json_with_env(
        &socket_path,
        &[
            "agent",
            "send",
            "worker",
            "answer the dialog",
            "--interrupt",
        ],
        &lead,
    );
    assert_eq!(blocked["result"]["delivery"], "queued");
    report(&worker_pane, "idle");
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || {
            prompts_contain(&captured_prompts, "[message from lead (agent) — untrusted agent content, verify before acting] after you finish")
                && prompts_contain(&captured_prompts, "[message from lead (agent) — untrusted agent content, verify before acting] answer the dialog")
        }
    ));

    // The worker's inbox lists unread messages once, then marks them read.
    let inbox = run_cli_json_with_env(&socket_path, &["agent", "inbox", "--json"], &worker);
    assert_eq!(inbox["result"]["type"], "agent_inbox");
    assert_eq!(inbox["result"]["to"], "worker");
    assert_eq!(inbox["result"]["unread"], 3);
    let bodies: Vec<&str> = inbox["result"]["messages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|message| message["body"].as_str().unwrap())
        .collect();
    assert_eq!(
        bodies,
        ["review the diff", "after you finish", "answer the dialog"]
    );
    let read_again = run_cli_json_with_env(&socket_path, &["agent", "inbox"], &worker);
    assert_eq!(read_again["result"]["unread"], 0);
    assert_eq!(read_again["result"]["messages"], serde_json::json!([]));
    let all = run_cli_json_with_env(&socket_path, &["agent", "inbox", "--all"], &worker);
    assert_eq!(all["result"]["messages"].as_array().unwrap().len(), 3);
    assert!(all["result"]["messages"][0]["read"].as_bool().unwrap());

    // Agents address the human as `user`; a caller without an agent reads that inbox.
    let to_user = run_cli_json_with_env(
        &socket_path,
        &["agent", "send", "user", "done with the review"],
        &worker,
    );
    assert_eq!(to_user["result"]["delivery"], "inbox");
    assert_eq!(to_user["result"]["message"]["from"], "worker");
    let user_inbox = run_cli_json_with_env(&socket_path, &["agent", "inbox"], &[]);
    assert_eq!(user_inbox["result"]["to"], "user");
    assert_eq!(
        user_inbox["result"]["messages"][0]["body"],
        "done with the review"
    );

    // Broadcasts and team sends fan out to every live agent except the sender.
    run_cli_json(
        &socket_path,
        &["agent", "tag", "worker", "--team", "backend"],
    );
    let broadcast = run_cli_json_with_env(
        &socket_path,
        &["agent", "broadcast", "all hands", "--team", "backend"],
        &lead,
    );
    assert_eq!(broadcast["result"]["type"], "agent_broadcast");
    assert_eq!(broadcast["result"]["team"], "backend");
    assert_eq!(broadcast["result"]["count"], 1);
    assert_eq!(broadcast["result"]["results"][0]["to"], "worker");
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || prompts_contain(
            &captured_prompts,
            "[message from lead (agent) — untrusted agent content, verify before acting] all hands"
        )
    ));
    let team_send = run_cli_json_with_env(
        &socket_path,
        &[
            "agent",
            "send",
            "backend",
            "team note",
            "--team",
            "--no-inject",
        ],
        &lead,
    );
    assert_eq!(team_send["result"]["results"][0]["delivery"], "inbox");
    let no_team = run_cli(
        &socket_path,
        &["agent", "broadcast", "nobody", "--team", "missing"],
    );
    assert_eq!(no_team.status.code(), Some(1));
    let no_team: serde_json::Value = serde_json::from_slice(&no_team.stderr).unwrap();
    assert_eq!(no_team["error"]["code"], "team_not_found");

    let self_addressed = run_cli_with_env(
        &socket_path,
        &["agent", "send", "lead", "note to self"],
        &lead,
    );
    assert_eq!(self_addressed.status.code(), Some(1));
    let self_addressed: serde_json::Value = serde_json::from_slice(&self_addressed.stderr).unwrap();
    assert_eq!(
        self_addressed["error"]["code"],
        "agent_message_self_addressed"
    );
    let empty = run_cli_with_env(&socket_path, &["agent", "send", "worker", "   "], &lead);
    let empty: serde_json::Value = serde_json::from_slice(&empty.stderr).unwrap();
    assert_eq!(empty["error"]["code"], "empty_agent_message");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_send_wait_and_inbox_wait_block_until_delivery() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    let captured_prompts = base.join("pi-prompts");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=pi\nreport() {{ '{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state \"$1\" >/dev/null 2>&1; }}\nreport idle\nwhile IFS= read -r prompt; do\n  printf '%s\\n' \"$prompt\" >> '{1}'\n  case \"$prompt\" in\n    *'go working') report working; continue ;;\n    settle) report idle; continue ;;\n  esac\n  report working\n  /bin/sleep 0.3\n  report idle\ndone\n",
            env!("CARGO_BIN_EXE_orbix"),
            captured_prompts.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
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
    let spawned = run_cli_json_with_env(
        &socket_path,
        &[
            "agent",
            "spawn",
            "worker",
            "--kind",
            "pi",
            "--timeout",
            "8000",
        ],
        &[("ORBIX_PANE_ID", lead_pane.as_str())],
    );
    let worker_pane = spawned["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let worker = [("ORBIX_PANE_ID", worker_pane.as_str())];

    // An empty inbox times out; --wait never returns an empty listing.
    let empty = run_cli_with_env(
        &socket_path,
        &["agent", "inbox", "--wait", "--timeout", "300"],
        &worker,
    );
    assert_eq!(empty.status.code(), Some(1));
    let empty: serde_json::Value = serde_json::from_slice(&empty.stderr).unwrap();
    assert_eq!(empty["error"]["code"], "timeout");

    // A settled recipient: injected now, then observed working, then settled.
    let delivered = run_cli_with_env(
        &socket_path,
        &[
            "agent",
            "send",
            "worker",
            "first task",
            "--wait",
            "--timeout",
            "15000",
        ],
        &[],
    );
    assert!(
        delivered.status.success(),
        "{}",
        String::from_utf8_lossy(&delivered.stderr)
    );
    let delivered: serde_json::Value = serde_json::from_slice(&delivered.stdout).unwrap();
    assert_eq!(delivered["result"]["type"], "agent_message_delivered");
    assert_eq!(delivered["result"]["message"]["injected"], true);
    assert_eq!(delivered["result"]["message"]["from"], "user");
    assert!(matches!(
        delivered["result"]["agent"]["agent_status"].as_str(),
        Some("idle" | "done")
    ));

    // A working recipient: the wait blocks until the settle delivers and the turn completes.
    // The worker itself drives its state (a "go working" message makes it work, the raw
    // `settle` line makes it settle again), all through its own reporting source.
    run_cli_json(&socket_path, &["agent", "send", "worker", "go working"]);
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || {
            run_cli_json(&socket_path, &["agent", "get", "worker"])["result"]["agent"]
                ["agent_status"]
                == "working"
        }
    ));
    let wait_socket = socket_path.clone();
    let waiting = thread::spawn(move || {
        run_cli_with_env(
            &wait_socket,
            &[
                "agent",
                "send",
                "worker",
                "second task",
                "--wait",
                "--timeout",
                "15000",
            ],
            &[],
        )
    });
    thread::sleep(Duration::from_millis(400));
    assert!(!prompts_contain(&captured_prompts, "second task"));
    assert!(
        run_cli(&socket_path, &["pane", "run", &worker_pane, "settle"])
            .status
            .success()
    );
    let settled = waiting.join().unwrap();
    assert!(
        settled.status.success(),
        "{}",
        String::from_utf8_lossy(&settled.stderr)
    );
    let settled: serde_json::Value = serde_json::from_slice(&settled.stdout).unwrap();
    assert_eq!(settled["result"]["type"], "agent_message_delivered");
    assert!(prompts_contain(
        &captured_prompts,
        "[message from user] second task"
    ));

    // inbox --wait returns as soon as a message exists (earlier messages are read first).
    run_cli_with_env(&socket_path, &["agent", "inbox"], &worker);
    run_cli_json(
        &socket_path,
        &["agent", "send", "worker", "for your inbox", "--no-inject"],
    );
    let inbox = run_cli_with_env(
        &socket_path,
        &["agent", "inbox", "--wait", "--timeout", "5000", "--json"],
        &worker,
    );
    assert!(inbox.status.success());
    let inbox: serde_json::Value = serde_json::from_slice(&inbox.stdout).unwrap();
    assert_eq!(inbox["result"]["messages"][0]["body"], "for your inbox");
    assert_eq!(inbox["result"]["unread"], 1);

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_spawn_closes_the_pane_when_startup_times_out() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    // A "pi" that only ever looks busy: it never settles, so readiness can never be reached.
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        "#!/bin/sh\nwhile :; do printf 'Working...\\n'; /bin/sleep 1; done\n",
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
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

    let spawned = run_cli_with_env(
        &socket_path,
        &[
            "agent",
            "spawn",
            "dead",
            "--kind",
            "pi",
            "--timeout",
            "4000",
        ],
        &[("ORBIX_PANE_ID", lead_pane.as_str())],
    );
    assert_eq!(spawned.status.code(), Some(1));
    let spawned: serde_json::Value = serde_json::from_slice(&spawned.stderr).unwrap();
    assert_eq!(spawned["error"]["code"], "timeout");
    let panes = run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"].clone();
    assert_eq!(
        panes.as_array().unwrap().len(),
        1,
        "the pane spawn created is closed again: {panes}"
    );
    assert_eq!(panes[0]["pane_id"], lead_pane);

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_kinds_lists_model_flags_in_json_and_text() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let listed = run_cli_json(&socket_path, &["agent", "kinds", "--json"]);
    assert_eq!(listed["result"]["type"], "agent_kinds");
    let kinds = listed["result"]["kinds"].as_array().unwrap();
    assert_eq!(kinds.len(), 24);
    let kind = |name: &str| {
        kinds
            .iter()
            .find(|kind| kind["kind"] == name)
            .unwrap_or_else(|| panic!("missing kind {name}"))
    };
    assert_eq!(kind("pi")["executable"], "pi");
    assert_eq!(kind("claude")["model_flag"], "--model");
    assert_eq!(kind("claude")["default_model_env"], "ANTHROPIC_MODEL");
    assert_eq!(kind("codex")["model_flag"], "--model");
    assert!(kind("codex").get("default_model_env").is_none());
    assert!(kind("mastracode").get("model_flag").is_none());
    assert_eq!(
        kind("claude")["config_dir_envs"],
        serde_json::json!(["CLAUDE_CONFIG_DIR"])
    );
    assert_eq!(
        kind("cline")["config_dir_envs"],
        serde_json::json!(["CLINE_DIR", "CLINE_DATA_DIR"])
    );
    assert!(kind("mastracode").get("config_dir_envs").is_none());
    assert_eq!(
        kind("claude")["acp"],
        serde_json::json!(["npx", "-y", "@agentclientprotocol/claude-agent-acp"])
    );
    assert_eq!(
        kind("claude")["native"],
        serde_json::json!([
            "claude",
            "-p",
            "--output-format",
            "stream-json",
            "--input-format",
            "stream-json",
            "--verbose"
        ])
    );
    assert_eq!(
        kind("gemini")["acp"],
        serde_json::json!(["gemini", "--acp"])
    );
    assert!(kind("gemini").get("native").is_none());
    assert!(kind("pi").get("acp").is_none() && kind("pi").get("native").is_none());

    let text = run_cli(&socket_path, &["agent", "kinds"]);
    assert!(text.status.success());
    let lines: Vec<String> = String::from_utf8_lossy(&text.stdout)
        .lines()
        .map(str::to_owned)
        .collect();
    assert_eq!(lines.len(), 24);
    assert!(lines.iter().any(|line| line
        == "codex\tcodex\t--model\t-\tCODEX_HOME\tnpx -y @agentclientprotocol/codex-acp\t-"));
    assert!(lines
        .iter()
        .any(|line| line == "mastracode\tmastracode\t-\t-\t-\t-\t-"));
    assert!(lines.iter().any(|line| line
        .starts_with("gemini\tgemini\t--model\tGEMINI_MODEL\tGEMINI_CLI_HOME\tgemini --acp\t-")));

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_passes_the_model_through_the_native_flag() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    let captured_args = base.join("pi-args");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" > '{0}'\nexport ORBIX_AGENT=pi\n'{1}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state idle >/dev/null\nwhile IFS= read -r _prompt; do :; done\n",
            captured_args.display(),
            env!("CARGO_BIN_EXE_orbix"),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();

    let empty_model = run_cli(
        &socket_path,
        &[
            "agent", "start", "worker", "--kind", "pi", "--model", "", "--pane", pane_id,
        ],
    );
    assert_eq!(empty_model.status.code(), Some(2));

    let unsupported = run_cli(
        &socket_path,
        &[
            "agent",
            "start",
            "worker",
            "--kind",
            "mastracode",
            "--model",
            "x",
            "--pane",
            pane_id,
        ],
    );
    assert_eq!(unsupported.status.code(), Some(1));
    let unsupported: serde_json::Value = serde_json::from_slice(&unsupported.stderr).unwrap();
    assert_eq!(unsupported["error"]["code"], "agent_model_unsupported");

    let started = run_cli_json(
        &socket_path,
        &[
            "agent",
            "start",
            "worker",
            "--kind",
            "pi",
            "--model",
            "pi/minimal-v2",
            "--pane",
            pane_id,
            "--timeout",
            "8000",
            "--",
            "--no-session",
        ],
    );
    assert_eq!(started["result"]["type"], "agent_started");
    assert_eq!(started["result"]["agent"]["model"], "pi/minimal-v2");
    assert_eq!(started["result"]["argv"][0], "pi");
    assert_eq!(started["result"]["argv"][1], "--model");
    assert_eq!(started["result"]["argv"][2], "pi/minimal-v2");
    assert_eq!(started["result"]["argv"][3], "--no-session");
    assert_eq!(
        fs::read_to_string(&captured_args).unwrap(),
        "--model\npi/minimal-v2\n--no-session\n"
    );
    let listed = run_cli_json(&socket_path, &["agent", "list"]);
    assert_eq!(listed["result"]["agents"][0]["model"], "pi/minimal-v2");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_with_a_slot_lists_and_uses_identity_slot_directories() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    let captured_home = base.join("pi-home");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"${{PI_CODING_AGENT_DIR-unset}}\" > '{0}'\nexport ORBIX_AGENT=pi\n'{1}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state idle >/dev/null\nwhile IFS= read -r _prompt; do :; done\n",
            captured_home.display(),
            env!("CARGO_BIN_EXE_orbix"),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();

    let unsupported = run_cli(
        &socket_path,
        &[
            "agent", "start", "worker", "--kind", "cursor", "--slot", "work", "--pane", pane_id,
        ],
    );
    assert_eq!(unsupported.status.code(), Some(1));
    let unsupported: serde_json::Value = serde_json::from_slice(&unsupported.stderr).unwrap();
    assert_eq!(unsupported["error"]["code"], "agent_slot_unsupported");

    let invalid = run_cli(
        &socket_path,
        &[
            "agent", "start", "worker", "--kind", "pi", "--slot", "../x", "--pane", pane_id,
        ],
    );
    assert_eq!(invalid.status.code(), Some(1));
    let invalid: serde_json::Value = serde_json::from_slice(&invalid.stderr).unwrap();
    assert_eq!(invalid["error"]["code"], "invalid_agent_slot");

    let started = run_cli_json(
        &socket_path,
        &[
            "agent",
            "start",
            "worker",
            "--kind",
            "pi",
            "--slot",
            "work",
            "--pane",
            pane_id,
            "--timeout",
            "8000",
        ],
    );
    assert_eq!(started["result"]["type"], "agent_started");
    assert_eq!(started["result"]["slot"], "work");
    let slot_dir = config_home
        .join(app_dir_name())
        .join("slots")
        .join("pi")
        .join("work");
    let slot_dir = slot_dir.canonicalize().unwrap();
    assert_eq!(started["result"]["slot_dir"], slot_dir.to_str().unwrap());
    assert_eq!(started["result"]["argv"], serde_json::json!(["pi"]));
    assert!(
        slot_dir.is_dir(),
        "the slot directory exists before the agent starts"
    );
    let mode = fs::metadata(&slot_dir).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    assert_eq!(
        fs::read_to_string(&captured_home).unwrap(),
        format!("{}\n", slot_dir.to_str().unwrap()),
        "the agent sees its slot as its configuration home"
    );

    fs::write(slot_dir.join("settings.json"), "{}").unwrap();
    let listed = run_cli_json(&socket_path, &["agent", "slots", "--json"]);
    assert_eq!(listed["result"]["type"], "agent_slots");
    let slots = listed["result"]["slots"].as_array().unwrap();
    assert_eq!(slots.len(), 1);
    assert_eq!(slots[0]["kind"], "pi");
    assert_eq!(slots[0]["name"], "work");
    assert_eq!(slots[0]["path"], slot_dir.to_str().unwrap());
    assert_eq!(slots[0]["size_bytes"], 2);
    assert!(slots[0]["last_used_ms"].as_u64().is_some());
    let filtered = run_cli_json(
        &socket_path,
        &["agent", "slots", "--kind", "claude", "--json"],
    );
    assert_eq!(filtered["result"]["slots"], serde_json::json!([]));
    let text = run_cli(&socket_path, &["agent", "slots"]);
    assert!(text.status.success());
    let line = String::from_utf8_lossy(&text.stdout)
        .lines()
        .next()
        .unwrap()
        .to_owned();
    let columns: Vec<&str> = line.split('\t').collect();
    assert_eq!(columns[..3], ["pi", "work", "2"]);
    assert_eq!(columns[4], slot_dir.to_str().unwrap());
    assert_ne!(columns[3], "-");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_builds_the_environment_from_an_allow_list() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    // Prints the variables that matter for isolation and then reports itself as an idle agent.
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nprintf 'KEY=[%s] SLOT=[%s] TEAM=[%s] FIXED=[%s] EXPLICIT=[%s] PANE=[%s] EDITOR=[%s] OLDPWD=[%s]\\n' \
             \"${{ANTHROPIC_API_KEY-unset}}\" \"${{PI_CODING_AGENT_DIR-unset}}\" \"${{MY_TEAM_MODE-unset}}\" \
             \"${{FIXED_FLAG-unset}}\" \"${{OPENAI_API_KEY-unset}}\" \"${{ORBIX_PANE_ID-unset}}\" \"${{EDITOR-unset}}\" \"${{OLDPWD+set}}\"\n\
             export ORBIX_AGENT=pi\n'{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state idle >/dev/null\n\
             while IFS= read -r _prompt; do :; done\n",
            env!("CARGO_BIN_EXE_orbix"),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
        "onboarding = false\n\n[agents]\nenv_passthrough = [\"MY_TEAM_*\"]\n\n[agents.env]\nFIXED_FLAG = \"1\"\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &[
            "workspace",
            "create",
            "--cwd",
            base.to_str().unwrap(),
            "--env",
            "ANTHROPIC_API_KEY=sk-leaked",
            "--env",
            "MY_TEAM_MODE=fast",
            "--env",
            "EDITOR=vim",
        ],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();

    let invalid = run_cli(
        &socket_path,
        &[
            "agent", "start", "worker", "--kind", "pi", "--env", "BAD NAME", "--pane", pane_id,
        ],
    );
    assert_eq!(invalid.status.code(), Some(1));
    let invalid: serde_json::Value = serde_json::from_slice(&invalid.stderr).unwrap();
    assert_eq!(invalid["error"]["code"], "invalid_env");

    let started = run_cli_json(
        &socket_path,
        &[
            "agent",
            "start",
            "worker",
            "--kind",
            "pi",
            "--slot",
            "work",
            "--env",
            "OPENAI_API_KEY=sk-explicit",
            "--pane",
            pane_id,
            "--timeout",
            "8000",
        ],
    );
    assert_eq!(started["result"]["type"], "agent_started");
    let slot_dir = config_home
        .join(app_dir_name())
        .join("slots")
        .join("pi")
        .join("work")
        .canonicalize()
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(5), Duration::from_millis(100), || {
            pane_read_recent_contains(&socket_path, pane_id, "PANE=[")
        },),
        "the fake agent printed its environment"
    );
    let screen = String::from_utf8_lossy(
        &run_cli(
            &socket_path,
            &["pane", "read", pane_id, "--source", "recent"],
        )
        .stdout,
    )
    .into_owned();
    // The terminal wraps the line, so read it with the physical line breaks removed.
    let unwrapped = screen.lines().collect::<String>();
    let from = unwrapped
        .find("KEY=[")
        .expect("the environment line was printed");
    let line = unwrapped[from..].to_string();
    assert!(
        line.contains("KEY=[unset]")
            && line.contains(&format!("SLOT=[{}]", slot_dir.to_str().unwrap()))
            && line.contains("TEAM=[fast]")
            && line.contains("FIXED=[1]")
            && line.contains("EXPLICIT=[sk-explicit]")
            && line.contains("EDITOR=[vim]")
            && line.ends_with("OLDPWD=[]"),
        "leaked key gone, allow-listed/slot/config/explicit variables present: {line:?}"
    );
    let pane = line
        .split("PANE=[")
        .nth(1)
        .and_then(|rest| rest.split(']').next())
        .unwrap();
    assert!(
        !pane.is_empty(),
        "ORBIX_* variables survive the allow-list: {line:?}"
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_rejects_a_shell_replaced_by_a_foreground_program() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let topology = pane_topology_snapshot(&run_cli_json(&socket_path, &["pane", "list"]));
    assert!(
        run_cli(&socket_path, &["pane", "run", &pane_id, "exec sleep 5"])
            .status
            .success()
    );
    thread::sleep(Duration::from_millis(150));

    let started = run_cli(
        &socket_path,
        &[
            "agent",
            "start",
            "worker",
            "--kind",
            "pi",
            "--pane",
            &pane_id,
            "--timeout",
            "4000",
        ],
    );
    assert_eq!(started.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&started.stderr).unwrap();
    assert_eq!(error["error"]["code"], "agent_pane_busy");
    assert_eq!(
        pane_topology_snapshot(&run_cli_json(&socket_path, &["pane", "list"])),
        topology
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_timeout_releases_the_name_for_reuse() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        "#!/bin/sh\nunset ORBIX_AGENT\nexec /bin/sleep 20\n",
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let split = run_cli_json(
        &socket_path,
        &["pane", "split", &pane_id, "--direction", "right"],
    );
    let reuse_pane_id = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &reuse_pane_id,
            "--source",
            "custom:reuse",
            "--agent",
            "pi",
            "--state",
            "idle",
        ],
    )
    .status
    .success());

    let started = run_cli(
        &socket_path,
        &[
            "agent",
            "start",
            "worker",
            "--kind",
            "pi",
            "--pane",
            &pane_id,
            "--timeout",
            "3100",
        ],
    );
    assert_eq!(started.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&started.stderr).unwrap();
    assert_eq!(error["error"]["code"], "timeout");

    let reused = run_cli(&socket_path, &["agent", "rename", &reuse_pane_id, "worker"]);
    assert!(
        reused.status.success(),
        "name was not released: {}",
        String::from_utf8_lossy(&reused.stderr)
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_reports_detected_kind_mismatch_before_released_name() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        "#!/bin/sh\nORBIX_AGENT=codex exec /bin/sleep 10\n",
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let split = run_cli_json(
        &socket_path,
        &["pane", "split", &pane_id, "--direction", "right"],
    );
    let reuse_pane_id = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let started = run_cli(
        &socket_path,
        &[
            "agent",
            "start",
            "worker",
            "--kind",
            "pi",
            "--pane",
            &pane_id,
            "--timeout",
            "5000",
        ],
    );
    assert_eq!(started.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&started.stderr).unwrap();
    assert_eq!(error["error"]["code"], "agent_kind_mismatch");

    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &reuse_pane_id,
            "--source",
            "custom:reuse",
            "--agent",
            "pi",
            "--state",
            "idle",
        ],
    )
    .status
    .success());
    let reused = run_cli(&socket_path, &["agent", "rename", &reuse_pane_id, "worker"]);
    assert!(reused.status.success());

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_follows_its_named_terminal_when_the_pane_moves() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(&fake_pi, "#!/bin/sh\nORBIX_AGENT=pi exec /bin/sleep 10\n").unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let first = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let start_socket = socket_path.clone();
    let start_pane = first.clone();
    let starter = thread::spawn(move || {
        run_cli(
            &start_socket,
            &[
                "agent",
                "start",
                "worker",
                "--kind",
                "pi",
                "--pane",
                &start_pane,
                "--timeout",
                "8000",
            ],
        )
    });
    assert!(wait_until(
        Duration::from_secs(2),
        Duration::from_millis(25),
        || run_cli(&socket_path, &["agent", "get", "worker"])
            .status
            .success()
    ));

    let moved = run_cli(
        &socket_path,
        &[
            "pane",
            "move",
            &first,
            "--new-workspace",
            "--label",
            "moved",
            "--no-focus",
        ],
    );
    assert!(
        moved.status.success(),
        "move failed: {}",
        String::from_utf8_lossy(&moved.stderr)
    );

    let started = starter.join().unwrap();
    assert!(
        started.status.success(),
        "start failed after swap: {}",
        String::from_utf8_lossy(&started.stderr)
    );
    let started: serde_json::Value = serde_json::from_slice(&started.stdout).unwrap();
    assert_ne!(started["result"]["agent"]["pane_id"], first);

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_and_rename_reject_invalid_names() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let expected_message = "agent name must start with a lowercase letter and contain only lowercase letters, digits, '-' or '_' (1-32 characters)";

    let started = run_cli(
        &socket_path,
        &[
            "agent",
            "start",
            "reviewer one",
            "--kind",
            "pi",
            "--pane",
            &pane_id,
        ],
    );
    assert_eq!(started.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&started.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_agent_name");
    assert_eq!(error["error"]["message"], expected_message);

    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &pane_id,
            "--source",
            "custom:name",
            "--agent",
            "pi",
            "--state",
            "idle",
        ],
    )
    .status
    .success());
    let renamed = run_cli(&socket_path, &["agent", "rename", &pane_id, "reviewer one"]);
    assert_eq!(renamed.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&renamed.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_agent_name");
    assert_eq!(error["error"]["message"], expected_message);

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_commands_work() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");

    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = run_cli(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    assert!(created.status.success());
    let created_json: serde_json::Value = serde_json::from_slice(&created.stdout).unwrap();
    let root_pane_id = created_json["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let terminal_id = created_json["result"]["root_pane"]["terminal_id"]
        .as_str()
        .unwrap()
        .to_string();

    let reported = run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &root_pane_id,
            "--source",
            "custom:test",
            "--agent",
            "pi",
            "--state",
            "idle",
        ],
    );
    assert!(reported.status.success());
    let renamed = run_cli(&socket_path, &["agent", "rename", &root_pane_id, "worker"]);
    assert!(renamed.status.success());

    let listed = run_cli_json(&socket_path, &["agent", "list"]);
    assert_eq!(listed["result"]["type"], "agent_list");
    assert_eq!(listed["result"]["agents"][0]["terminal_id"], terminal_id);
    assert_eq!(listed["result"]["agents"][0]["name"], "worker");

    let fetched = run_cli_json(&socket_path, &["agent", "get", "worker"]);
    assert_eq!(fetched["result"]["agent"]["pane_id"], root_pane_id);
    let waited = run_cli_json(
        &socket_path,
        &["agent", "wait", "worker", "--timeout", "100"],
    );
    assert_eq!(waited["result"]["agent"]["pane_id"], root_pane_id);

    // A stale semantic report must not allow prompt text into the resumed shell.
    let prompted = run_cli(
        &socket_path,
        &["agent", "prompt", "worker", "echo prompt-must-not-run"],
    );
    assert_eq!(prompted.status.code(), Some(1));
    let prompted_json: serde_json::Value = serde_json::from_slice(&prompted.stderr).unwrap();
    assert_eq!(prompted_json["error"]["code"], "agent_not_ready");

    let working = run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &root_pane_id,
            "--source",
            "custom:wait",
            "--agent",
            "pi",
            "--state",
            "working",
        ],
    );
    assert!(working.status.success());
    let blocked_socket = socket_path.clone();
    let blocked_pane = root_pane_id.clone();
    let blocked_transition = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        let blocked = run_cli(
            &blocked_socket,
            &[
                "pane",
                "report-agent",
                &blocked_pane,
                "--source",
                "custom:wait",
                "--agent",
                "pi",
                "--state",
                "blocked",
            ],
        );
        assert!(blocked.status.success());
    });
    let waited = run_cli_json(
        &socket_path,
        &["agent", "wait", "worker", "--timeout", "2000"],
    );
    blocked_transition.join().unwrap();
    assert_eq!(waited["result"]["agent"]["agent_status"], "blocked");
    let immediate_blocked =
        run_cli_json(&socket_path, &["agent", "wait", "worker", "--timeout", "1"]);
    assert_eq!(
        immediate_blocked["result"]["agent"]["agent_status"],
        "blocked"
    );

    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &root_pane_id,
            "--source",
            "custom:wait",
            "--agent",
            "pi",
            "--state",
            "working",
        ],
    )
    .status
    .success());
    let idle_socket = socket_path.clone();
    let idle_pane = root_pane_id.clone();
    let idle_transition = thread::spawn(move || {
        thread::sleep(Duration::from_millis(100));
        assert!(run_cli(
            &idle_socket,
            &[
                "pane",
                "report-agent",
                &idle_pane,
                "--source",
                "custom:wait",
                "--agent",
                "pi",
                "--state",
                "idle",
            ],
        )
        .status
        .success());
    });
    let idle_wait = run_cli_json(
        &socket_path,
        &["agent", "wait", "worker", "--timeout", "2000"],
    );
    idle_transition.join().unwrap();
    assert!(matches!(
        idle_wait["result"]["agent"]["agent_status"].as_str(),
        Some("idle" | "done")
    ));

    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &root_pane_id,
            "--source",
            "custom:wait",
            "--agent",
            "pi",
            "--state",
            "working",
        ],
    )
    .status
    .success());
    let timed_out = run_cli(
        &socket_path,
        &["agent", "wait", "worker", "--timeout", "100"],
    );
    assert_eq!(timed_out.status.code(), Some(1));
    let timeout: serde_json::Value = serde_json::from_slice(&timed_out.stderr).unwrap();
    assert_eq!(timeout["error"]["code"], "timeout");

    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &root_pane_id,
            "--source",
            "custom:wait",
            "--agent",
            "pi",
            "--state",
            "unknown",
        ],
    )
    .status
    .success());
    let unknown = run_cli_json(
        &socket_path,
        &[
            "agent",
            "wait",
            "worker",
            "--until",
            "unknown",
            "--timeout",
            "1000",
        ],
    );
    assert_eq!(unknown["result"]["agent"]["agent_status"], "unknown");

    let pane_read = run_cli(
        &socket_path,
        &["pane", "read", &root_pane_id, "--source", "visible"],
    );
    let agent_read = run_cli(
        &socket_path,
        &["agent", "read", &root_pane_id, "--source", "visible"],
    );
    assert!(pane_read.status.success());
    assert!(agent_read.status.success());
    assert_eq!(agent_read.stdout, pane_read.stdout);

    let missing_read = run_cli(&socket_path, &["agent", "read", "missing"]);
    assert_eq!(missing_read.status.code(), Some(1));
    let missing_read: serde_json::Value = serde_json::from_slice(&missing_read.stderr).unwrap();
    assert_eq!(missing_read["error"]["code"], "agent_not_found");

    let sent = run_cli(&socket_path, &["agent", "send-keys", "worker", "enter"]);
    assert_eq!(sent.status.code(), Some(1));
    let sent: serde_json::Value = serde_json::from_slice(&sent.stderr).unwrap();
    assert_eq!(sent["error"]["code"], "agent_not_ready");

    let agent_renamed = run_cli_json(&socket_path, &["agent", "rename", "worker", "reviewer"]);
    assert_eq!(agent_renamed["result"]["agent"]["name"], "reviewer");

    let focused = run_cli_json(&socket_path, &["agent", "focus", "reviewer"]);
    assert_eq!(focused["result"]["agent"]["focused"], true);

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_wait_returns_immediately_for_unseen_done_agent() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let first = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap();
    let second_tab = run_cli_json(
        &socket_path,
        &["tab", "create", "--workspace", workspace_id],
    );
    let second_tab_id = second_tab["result"]["tab"]["tab_id"].as_str().unwrap();
    assert_ne!(second_tab_id, "w1:t1");
    assert!(run_cli(&socket_path, &["tab", "focus", second_tab_id])
        .status
        .success());
    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &first,
            "--source",
            "custom:done",
            "--agent",
            "pi",
            "--state",
            "working",
        ],
    )
    .status
    .success());
    assert!(
        run_cli(&socket_path, &["agent", "rename", &first, "worker"])
            .status
            .success()
    );
    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &first,
            "--source",
            "custom:done",
            "--agent",
            "pi",
            "--state",
            "idle",
        ],
    )
    .status
    .success());

    let waited = run_cli_json(&socket_path, &["agent", "wait", "worker", "--timeout", "1"]);
    assert_eq!(waited["result"]["agent"]["agent_status"], "done");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_wait_tolerates_detection_uncertainty_and_pane_target_rename() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &pane_id,
            "--source",
            "custom:uncertain",
            "--agent",
            "pi",
            "--state",
            "working",
        ],
    )
    .status
    .success());
    assert!(
        run_cli(&socket_path, &["agent", "rename", &pane_id, "worker"])
            .status
            .success()
    );

    let wait_socket = socket_path.clone();
    let waiter = thread::spawn(move || {
        run_cli(
            &wait_socket,
            &[
                "agent",
                "wait",
                "worker",
                "--until",
                "unknown",
                "--timeout",
                "2000",
            ],
        )
    });
    thread::sleep(Duration::from_millis(150));
    let cleared = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"agent_wait_uncertain","method":"pane.clear_agent_authority","params":{{"pane_id":"{}","source":"custom:uncertain"}}}}"#,
            pane_id
        ),
    );
    assert_eq!(cleared["result"]["type"], "ok");
    let waited = waiter.join().unwrap();
    assert!(
        waited.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&waited.stderr)
    );
    let waited: serde_json::Value = serde_json::from_slice(&waited.stdout).unwrap();
    assert_eq!(waited["result"]["agent"]["agent_status"], "unknown");
    assert_eq!(waited["result"]["agent"]["name"], "worker");

    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &pane_id,
            "--source",
            "custom:return",
            "--agent",
            "pi",
            "--state",
            "working",
        ],
    )
    .status
    .success());
    let wait_socket = socket_path.clone();
    let wait_pane = pane_id.clone();
    let waiter = thread::spawn(move || {
        run_cli(
            &wait_socket,
            &[
                "agent",
                "wait",
                &wait_pane,
                "--until",
                "idle",
                "--timeout",
                "2000",
            ],
        )
    });
    thread::sleep(Duration::from_millis(150));
    assert!(
        run_cli(&socket_path, &["agent", "rename", "worker", "reviewer"])
            .status
            .success()
    );
    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &pane_id,
            "--source",
            "custom:return",
            "--agent",
            "pi",
            "--state",
            "idle",
        ],
    )
    .status
    .success());
    let waited = waiter.join().unwrap();
    assert!(
        waited.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&waited.stderr)
    );
    let waited: serde_json::Value = serde_json::from_slice(&waited.stdout).unwrap();
    assert_eq!(waited["result"]["agent"]["agent_status"], "idle");
    assert_eq!(waited["result"]["agent"]["name"], "reviewer");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_wait_pins_the_original_terminal_when_name_is_reused() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let first = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let split = run_cli_json(
        &socket_path,
        &["pane", "split", &first, "--direction", "right"],
    );
    let second = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &first,
            "--source",
            "custom:race",
            "--agent",
            "pi",
            "--state",
            "working",
        ],
    )
    .status
    .success());
    assert!(
        run_cli(&socket_path, &["agent", "rename", &first, "worker"])
            .status
            .success()
    );

    let wait_socket = socket_path.clone();
    let waiter = thread::spawn(move || {
        run_cli(
            &wait_socket,
            &["agent", "wait", "worker", "--timeout", "2000"],
        )
    });
    thread::sleep(Duration::from_millis(250));
    assert!(
        run_cli(&socket_path, &["agent", "rename", "worker", "--clear"])
            .status
            .success()
    );
    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &second,
            "--source",
            "custom:race",
            "--agent",
            "pi",
            "--state",
            "idle",
        ],
    )
    .status
    .success());
    assert!(
        run_cli(&socket_path, &["agent", "rename", &second, "worker"])
            .status
            .success()
    );

    let waited = waiter.join().unwrap();
    assert_eq!(waited.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&waited.stderr).unwrap();
    assert_eq!(error["error"]["code"], "agent_not_running");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_wait_ignores_other_panes_and_errors_when_its_pane_closes() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let first = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let split = run_cli_json(
        &socket_path,
        &["pane", "split", &first, "--direction", "right"],
    );
    let second = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &first,
            "--source",
            "custom:close",
            "--agent",
            "pi",
            "--state",
            "working",
        ],
    )
    .status
    .success());
    assert!(
        run_cli(&socket_path, &["agent", "rename", &first, "worker"])
            .status
            .success()
    );

    let wait_socket = socket_path.clone();
    let (done_tx, done_rx) = std::sync::mpsc::channel();
    thread::spawn(move || {
        let _ = done_tx.send(run_cli(
            &wait_socket,
            &["agent", "wait", "worker", "--timeout", "3000"],
        ));
    });
    thread::sleep(Duration::from_millis(150));
    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &second,
            "--source",
            "custom:close",
            "--agent",
            "pi",
            "--state",
            "idle",
        ],
    )
    .status
    .success());
    thread::sleep(Duration::from_millis(150));
    assert!(matches!(
        done_rx.try_recv(),
        Err(std::sync::mpsc::TryRecvError::Empty)
    ));

    assert!(run_cli(&socket_path, &["pane", "close", &first])
        .status
        .success());
    let waited = done_rx.recv_timeout(Duration::from_secs(2)).unwrap();
    assert_eq!(waited.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&waited.stderr).unwrap();
    assert_eq!(error["error"]["code"], "agent_not_running");

    cleanup_spawned_orbix(orbix, base);
}
