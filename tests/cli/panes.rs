use super::harness::*;

#[test]
fn pane_close_only_removes_the_target_tab_when_other_tabs_exist() {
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
    let workspace_id = created_json["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();

    let created_tab = run_cli(
        &socket_path,
        &["tab", "create", "--workspace", &workspace_id],
    );
    assert!(created_tab.status.success());
    let created_tab_json: serde_json::Value = serde_json::from_slice(&created_tab.stdout).unwrap();
    let second_root_pane_id = created_tab_json["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let closed = run_cli(&socket_path, &["pane", "close", &second_root_pane_id]);
    assert!(closed.status.success());
    let closed_json: serde_json::Value = serde_json::from_slice(&closed.stdout).unwrap();
    assert_eq!(closed_json["result"]["type"], "ok");

    let workspaces = run_cli(&socket_path, &["workspace", "list"]);
    assert!(workspaces.status.success());
    let workspaces_json: serde_json::Value = serde_json::from_slice(&workspaces.stdout).unwrap();
    assert_eq!(
        workspaces_json["result"]["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    assert_eq!(
        workspaces_json["result"]["workspaces"][0]["workspace_id"],
        workspace_id
    );

    let tabs = run_cli(&socket_path, &["tab", "list", "--workspace", &workspace_id]);
    assert!(tabs.status.success());
    let tabs_json: serde_json::Value = serde_json::from_slice(&tabs.stdout).unwrap();
    assert_eq!(tabs_json["result"]["tabs"].as_array().unwrap().len(), 1);

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn pane_close_removes_the_workspace_when_it_closes_the_last_pane() {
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

    let closed = run_cli(&socket_path, &["pane", "close", &root_pane_id]);
    assert!(closed.status.success());
    let closed_json: serde_json::Value = serde_json::from_slice(&closed.stdout).unwrap();
    assert_eq!(closed_json["result"]["type"], "ok");

    let workspaces = run_cli(&socket_path, &["workspace", "list"]);
    assert!(workspaces.status.success());
    let workspaces_json: serde_json::Value = serde_json::from_slice(&workspaces.stdout).unwrap();
    assert!(workspaces_json["result"]["workspaces"]
        .as_array()
        .unwrap()
        .is_empty());

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn pane_run_read_and_wait_commands_work() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");

    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_cli_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let create = run_cli(
        &socket_path,
        &[
            "pane",
            "run",
            "1-1",
            "echo alpha && echo beta && printf 'ready\\n'",
        ],
    );
    assert!(create.status.success());

    let started = Instant::now();
    let waited = run_cli(
        &socket_path,
        &[
            "pane",
            "wait-output",
            "1-1",
            "--match",
            "ready",
            "--source",
            "recent",
            "--lines",
            "40",
            "--timeout",
            "5000",
        ],
    );
    let elapsed = started.elapsed();
    assert!(
        waited.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&waited.stderr)
    );
    assert!(
        elapsed < Duration::from_millis(500),
        "already-matching wait took {elapsed:?}"
    );
    let waited_json: serde_json::Value = serde_json::from_slice(&waited.stdout).unwrap();
    assert_eq!(waited_json["result"]["type"], "output_matched");

    let read = run_cli(
        &socket_path,
        &["pane", "read", "1-1", "--source", "recent", "--lines", "40"],
    );
    assert!(read.status.success());
    let text = String::from_utf8(read.stdout).unwrap();
    assert!(text.contains("alpha"));
    assert!(text.contains("ready"));

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn wait_output_matches_recent_unwrapped_text() {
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

    let token = "WRAP_WAIT_TEST_ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789_ABCDEFGHIJKLMNOPQRSTUVWXYZ_0123456789";
    let script = base.join("emit-long-token.sh");
    std::fs::write(&script, format!("#!/bin/sh\nprintf '%s\\n' '{token}'\n")).unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&script).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&script, perms).unwrap();
    }

    let run = run_cli(
        &socket_path,
        &["pane", "run", "1-1", &format!("sh {}", script.display())],
    );
    assert!(run.status.success());

    let waited = run_cli(
        &socket_path,
        &[
            "pane",
            "wait-output",
            "1-1",
            "--match",
            token,
            "--source",
            "recent",
            "--lines",
            "80",
            "--timeout",
            "5000",
        ],
    );
    assert!(
        waited.status.success(),
        "stderr: {} stdout: {}",
        String::from_utf8_lossy(&waited.stderr),
        String::from_utf8_lossy(&waited.stdout)
    );

    let read = run_cli(
        &socket_path,
        &[
            "pane",
            "read",
            "1-1",
            "--source",
            "recent-unwrapped",
            "--lines",
            "80",
        ],
    );
    assert!(read.status.success());
    let text = String::from_utf8(read.stdout).unwrap();
    assert!(text.contains(token));

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn closing_pane_terminates_processes_inside_it() {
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

    let split = run_cli(
        &socket_path,
        &["pane", "split", "1-1", "--direction", "right"],
    );
    assert!(split.status.success());
    let split_json: serde_json::Value = serde_json::from_slice(&split.stdout).unwrap();
    let pane_id = split_json["result"]["pane"]["pane_id"].as_str().unwrap();

    let pid_file = base.join("pane-close.pid");
    let command = format!(
        "python3 -c 'import os,time,pathlib; pathlib.Path(r\"{}\").write_text(str(os.getpid())); time.sleep(1000)'",
        pid_file.display()
    );
    let ran = run_cli(&socket_path, &["pane", "run", pane_id, &command]);
    assert!(
        ran.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ran.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !pid_file.exists() {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(pid_file.exists(), "pid file was not created");

    let pid = wait_for_pid_file(&pid_file, Duration::from_secs(3)).unwrap_or_else(|err| {
        panic!("failed to read pane child pid: {err}");
    });
    assert!(process_exists(pid), "child process was not running");

    let closed = run_cli(&socket_path, &["pane", "close", pane_id]);
    assert!(
        closed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&closed.stderr)
    );
    assert!(
        wait_for_pid_exit(pid, Duration::from_secs(3)),
        "process {pid} survived pane close"
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn closing_workspace_terminates_processes_inside_it() {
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

    let pid_file = base.join("workspace-close.pid");
    let command = format!(
        "python3 -c 'import os,time,pathlib; pathlib.Path(r\"{}\").write_text(str(os.getpid())); time.sleep(1000)'",
        pid_file.display()
    );
    let ran = run_cli(&socket_path, &["pane", "run", "1-1", &command]);
    assert!(
        ran.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ran.stderr)
    );

    let deadline = Instant::now() + Duration::from_secs(5);
    while Instant::now() < deadline && !pid_file.exists() {
        thread::sleep(Duration::from_millis(25));
    }
    assert!(pid_file.exists(), "pid file was not created");

    let pid = wait_for_pid_file(&pid_file, Duration::from_secs(3)).unwrap_or_else(|err| {
        panic!("failed to read pane child pid: {err}");
    });
    assert!(process_exists(pid), "child process was not running");

    let closed = run_cli(&socket_path, &["workspace", "close", "1"]);
    assert!(
        closed.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&closed.stderr)
    );
    assert!(
        wait_for_pid_exit(pid, Duration::from_secs(3)),
        "process {pid} survived workspace close"
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn workspace_ids_and_public_pane_ids_are_stable() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");

    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let ws1_json = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let ws1_id = ws1_json["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();

    let split_12_json = run_cli_json(
        &socket_path,
        &["pane", "split", "1-1", "--direction", "right", "--no-focus"],
    );
    assert_eq!(
        split_12_json["result"]["pane"]["pane_id"],
        format!("{ws1_id}:p2")
    );

    let split_13_json = run_cli_json(
        &socket_path,
        &["pane", "split", "1-1", "--direction", "down", "--no-focus"],
    );
    assert_eq!(
        split_13_json["result"]["pane"]["pane_id"],
        format!("{ws1_id}:p3")
    );

    let ws2_json = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", "/tmp", "--no-focus"],
    );
    let ws2_id = ws2_json["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(ws2_id, ws1_id);

    let ws2_focus = run_cli(&socket_path, &["workspace", "focus", &ws2_id]);
    assert!(
        ws2_focus.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&ws2_focus.stderr)
    );

    let ws2_split_json = run_cli_json(
        &socket_path,
        &["pane", "split", "2-1", "--direction", "right", "--no-focus"],
    );
    assert_eq!(
        ws2_split_json["result"]["pane"]["pane_id"],
        format!("{ws2_id}:p2")
    );

    let ws3_json = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", "/", "--no-focus"],
    );
    let ws3_id = ws3_json["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(ws3_id, ws1_id);
    assert_ne!(ws3_id, ws2_id);

    let close_ws2 = run_cli(&socket_path, &["workspace", "close", &ws2_id]);
    assert!(
        close_ws2.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&close_ws2.stderr)
    );

    let workspaces_json = run_cli_json(&socket_path, &["workspace", "list"]);
    let ids: Vec<String> = workspaces_json["result"]["workspaces"]
        .as_array()
        .unwrap()
        .iter()
        .map(|ws| ws["workspace_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids, vec![ws1_id.clone(), ws3_id.clone()]);

    let new_ws_json = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", "/var/tmp", "--no-focus"],
    );
    let new_ws_id = new_ws_json["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_ne!(new_ws_id, ws1_id);
    assert_ne!(new_ws_id, ws2_id);
    assert_ne!(new_ws_id, ws3_id);

    let ws3_panes_json = run_cli_json(&socket_path, &["pane", "list", "--workspace", &ws3_id]);
    assert_eq!(
        ws3_panes_json["result"]["panes"][0]["pane_id"],
        format!("{ws3_id}:p1")
    );

    let close_middle = run_cli(&socket_path, &["pane", "close", &format!("{ws1_id}-2")]);
    assert!(
        close_middle.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&close_middle.stderr)
    );

    let ws1_panes_json = run_cli_json(&socket_path, &["pane", "list", "--workspace", &ws1_id]);
    let pane_ids: Vec<String> = ws1_panes_json["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pane| pane["pane_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        pane_ids,
        vec![format!("{ws1_id}:p1"), format!("{ws1_id}:p3")]
    );

    let closed_lookup = run_cli(&socket_path, &["pane", "get", &format!("{ws1_id}:p2")]);
    assert!(
        !closed_lookup.status.success(),
        "closed pane id should not retarget: {}",
        String::from_utf8_lossy(&closed_lookup.stdout)
    );

    let split_14_json = run_cli_json(
        &socket_path,
        &[
            "pane",
            "split",
            &format!("{ws1_id}:p1"),
            "--direction",
            "right",
            "--no-focus",
        ],
    );
    assert_eq!(
        split_14_json["result"]["pane"]["pane_id"],
        format!("{ws1_id}:p4")
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn pane_shell_gets_orbix_socket_and_pane_env() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");

    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_env_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let env_capture = base.join("pane-env.txt");
    let ran = run_cli(
        &socket_path,
        &[
            "pane",
            "run",
            "1-1",
            &format!(
                "printf '%s\\n%s\\n' \"$ORBIX_SOCKET_PATH\" \"$ORBIX_PANE_ID\" > {}",
                env_capture.display()
            ),
        ],
    );
    assert!(ran.status.success());

    let deadline = Instant::now() + Duration::from_secs(3);
    let mut text = String::new();
    while Instant::now() < deadline {
        if env_capture.exists() {
            text = fs::read_to_string(&env_capture).unwrap();
            if text.contains(&socket_path.display().to_string()) && text.contains(&pane_id) {
                break;
            }
        }
        thread::sleep(Duration::from_millis(25));
    }
    assert!(env_capture.exists(), "env capture file was not created");
    assert!(
        text.contains(&socket_path.display().to_string()),
        "env file was: {text:?}"
    );
    assert!(text.contains(&pane_id), "env file was: {text:?}");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn pane_agent_reports_accept_options_before_pane() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");

    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"req_agent_report_1","method":"workspace.create","params":{{"cwd":"{}","focus":true}}}}"#,
            base.display()
        ),
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let state_report = run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            "--source=custom:cli-test",
            "--agent=cli-test",
            "--state=working",
            "--message=parsing=works",
            &pane_id,
        ],
    );
    assert!(
        state_report.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&state_report.stderr)
    );
    assert!(state_report.stdout.is_empty());
    assert!(state_report.stderr.is_empty());

    let agent = run_cli_json(&socket_path, &["agent", "get", &pane_id]);
    assert_eq!(agent["result"]["agent"]["agent"], "cli-test");
    assert_eq!(agent["result"]["agent"]["agent_status"], "working");

    let session_report = run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent-session",
            "--source=custom:cli-test",
            "--agent=cli-test",
            "--seq=1",
            "--agent-session-id=session=1",
            "--session-start-source=startup",
            &pane_id,
        ],
    );
    assert!(
        session_report.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&session_report.stderr)
    );
    assert!(session_report.stdout.is_empty());
    assert!(session_report.stderr.is_empty());

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn pane_read_rejects_invalid_value_with_usage_error() {
    // Invalid option values fail as CLI usage errors before any server
    // contact: exit 2 with the plain parser message, not the old
    // `Error: Custom { ... }` io::Error wrapper from main.
    let socket_path = Path::new("/tmp/orbix-cli-invalid-values-no-server.sock");

    let read = run_cli(socket_path, &["pane", "read", "w1:p1", "--source", "bogus"]);
    assert_eq!(read.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&read.stderr);
    assert!(stderr.contains("invalid value 'bogus' for '--source <SOURCE>'"));
    assert!(!stderr.contains("Error: Custom"));
}

#[test]
fn pane_resume_requeues_a_reported_program_once_it_exited() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    // Reports itself over OSC 7577 (argv = this script and its arguments, mac over the pane
    // token), then prints a marker and exits unless told to wait.
    let mytool = bin.join("mytool");
    fs::write(
        &mytool,
        "#!/bin/sh\n\
         if [ -n \"$OSC7577_TOKEN\" ]; then\n\
         args=$(for a in \"$0\" \"$@\"; do printf '%s' \"$a\" | base64 | tr -d '\\n'; echo; done | paste -sd, -)\n\
         body=$(printf 'pid=%s:time=%s:argv=%s' \"$$\" \"$(date +%s)\" \"$args\")\n\
         mac=$(printf '%s:%s' \"$body\" \"$OSC7577_TOKEN\" | sha256sum | cut -c1-64)\n\
         printf '\\033]7577;%s:mac=%s\\033\\\\' \"$body\" \"$mac\" > /dev/tty\n\
         fi\n\
         echo \"mytool ran: $*\"\n\
         [ \"$1\" = \"--wait\" ] && sleep 30\n\
         exit 0\n",
    )
    .unwrap();
    fs::set_permissions(&mytool, fs::Permissions::from_mode(0o755)).unwrap();

    // The test user is root, where Orbix refuses to mint tokens unless told to.
    let orbix = spawn_orbix_with_bin_ahead_and_env(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
        &[("ORBIX_OSC7577_ALLOW_ELEVATED", "1")],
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
    let mytool_path = mytool.canonicalize().unwrap();
    let read_recent = || {
        String::from_utf8_lossy(
            &run_cli(
                &socket_path,
                &["pane", "read", &pane_id, "--source", "recent"],
            )
            .stdout,
        )
        .into_owned()
    };
    let marker_count = |text: &str| text.matches("mytool ran:").count();

    let ran = run_cli(
        &socket_path,
        &["pane", "run", &pane_id, "mytool --resume s1"],
    );
    assert!(ran.status.success());
    assert!(
        wait_until(
            Duration::from_secs(10),
            Duration::from_millis(100),
            || marker_count(&read_recent()) == 1
        ),
        "the program ran and exited"
    );
    let listed = run_cli_json(&socket_path, &["pane", "list"]);
    let pane = listed["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["pane_id"] == pane_id)
        .unwrap();
    assert_eq!(
        pane["resume_hint"]["argv"],
        serde_json::json!([mytool_path.to_str().unwrap(), "--resume", "s1"]),
        "the pane exposes the stored argv"
    );
    assert!(pane["resume_hint"]["time"].as_u64().unwrap() > 0);
    assert!(pane["resume_hint"]["received_at"].as_u64().unwrap() > 0);
    assert!(pane["resume_hint"].get("mac").is_none());

    let denied = run_cli(&socket_path, &["pane", "resume", &pane_id, "--json"]);
    assert_eq!(denied.status.code(), Some(1));
    let denied: serde_json::Value = serde_json::from_slice(&denied.stderr).unwrap();
    assert_eq!(denied["error"]["code"], "resume_hint_untrusted");

    let dry = run_cli_json(
        &socket_path,
        &[
            "pane",
            "resume",
            &pane_id,
            "--trust-program",
            "--dry-run",
            "--json",
        ],
    );
    assert_eq!(dry["result"]["type"], "pane_resumed");
    assert_eq!(dry["result"]["dry_run"], true);
    assert_eq!(dry["result"]["argv"][1], "--resume");
    std::thread::sleep(Duration::from_millis(300));
    assert_eq!(marker_count(&read_recent()), 1, "a dry run types nothing");
    let trust = runtime_dir
        .join("state")
        .join(app_dir_name())
        .join("resume-trust.json");
    assert!(fs::read_to_string(&trust)
        .unwrap()
        .contains(mytool_path.to_str().unwrap()));
    let mode = fs::metadata(&trust).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);

    let resumed = run_cli_json(&socket_path, &["pane", "resume", &pane_id, "--json"]);
    assert_eq!(resumed["result"]["type"], "pane_resumed");
    assert_eq!(
        resumed["result"]["dry_run"], false,
        "trusted since --trust-program"
    );
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || marker_count(&read_recent()) >= 2
    ));

    let ran = run_cli(&socket_path, &["pane", "run", &pane_id, "mytool --wait"]);
    assert!(ran.status.success());
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(100),
        || read_recent().contains("mytool ran: --wait")
    ));
    let busy = run_cli(&socket_path, &["pane", "resume", &pane_id, "--json"]);
    assert_eq!(busy.status.code(), Some(1));
    let busy: serde_json::Value = serde_json::from_slice(&busy.stderr).unwrap();
    assert_eq!(busy["error"]["code"], "pane_not_idle");

    let missing = run_cli(&socket_path, &["pane", "resume", "p:99", "--json"]);
    assert_eq!(
        missing.status.code(),
        Some(1),
        "an unknown pane is an error"
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn pane_read_since_returns_new_output_by_byte_offset() {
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
    let read_since = |since: &str| {
        run_cli_json(
            &socket_path,
            &["pane", "read", &pane_id, "--since", since, "--json"],
        )
    };
    fn scrollback(response: &serde_json::Value) -> &serde_json::Value {
        &response["result"]["scrollback"]
    }

    let ran = run_cli(
        &socket_path,
        &["pane", "run", &pane_id, "printf 'ORBIT-ONE\\nORBIT-TWO\\n'"],
    );
    assert!(ran.status.success());
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
            scrollback(&read_since("0"))["text"]
                .as_str()
                .is_some_and(|text| text.contains("ORBIT-TWO"))
        }),
        "the first burst reaches the ring with no client attached"
    );
    let first = read_since("0");
    assert_eq!(first["result"]["type"], "pane_scrollback");
    assert_eq!(scrollback(&first)["pane_id"], pane_id);
    assert_eq!(scrollback(&first)["start_offset"], 0);
    assert_eq!(scrollback(&first)["truncated_before"], false);
    let cursor = scrollback(&first)["end_offset"].as_u64().unwrap();
    assert!(cursor > 0, "a pane that printed output has a cursor");
    let text = String::from_utf8(
        run_cli(&socket_path, &["pane", "read", &pane_id, "--since", "0"]).stdout,
    )
    .unwrap();
    assert_eq!(text, scrollback(&first)["text"].as_str().unwrap());

    let idle = read_since(&cursor.to_string());
    assert_eq!(scrollback(&idle)["text"], "");
    assert_eq!(scrollback(&idle)["end_offset"].as_u64().unwrap(), cursor);

    let ran = run_cli(
        &socket_path,
        &["pane", "run", &pane_id, "printf 'ORBIT-THREE\\n'"],
    );
    assert!(ran.status.success());
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
            scrollback(&read_since(&cursor.to_string()))["text"]
                .as_str()
                .is_some_and(|text| text.contains("ORBIT-THREE"))
        }),
        "only output after the cursor is returned"
    );
    let second = read_since(&cursor.to_string());
    let second_text = scrollback(&second)["text"].as_str().unwrap();
    assert_eq!(
        scrollback(&second)["start_offset"].as_u64().unwrap(),
        cursor
    );
    let next_cursor = scrollback(&second)["end_offset"].as_u64().unwrap();
    assert!(next_cursor > cursor, "offsets grow monotonically");
    assert!(second_text.contains("ORBIT-THREE"));
    assert!(!second_text.contains("ORBIT-ONE"));

    let listed = run_cli_json(&socket_path, &["pane", "list"]);
    let pane = listed["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["pane_id"] == pane_id)
        .unwrap();
    let end = pane["scrollback_end"].as_u64().unwrap();
    assert!(
        end >= next_cursor,
        "pane list exposes the cursor for the next read"
    );

    let tail = run_cli_json(
        &socket_path,
        &[
            "pane", "read", &pane_id, "--since", "0", "--lines", "2", "--json",
        ],
    );
    let tail_text = scrollback(&tail)["text"].as_str().unwrap();
    assert!(tail_text.contains("ORBIT-THREE"));
    assert!(!tail_text.contains("ORBIT-TWO"));

    let raw = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"sb","method":"pane.scrollback","params":{{"pane_id":"{pane_id}","since":{next_cursor}}}}}"#
        ),
    );
    assert_eq!(raw["result"]["type"], "pane_scrollback");
    assert_eq!(raw["result"]["scrollback"]["start_offset"], next_cursor);

    // Like `--lines`, a non-numeric offset is rejected before any server contact.
    let rejected = run_cli(
        &socket_path,
        &["pane", "read", &pane_id, "--since", "not-a-number"],
    );
    assert_eq!(rejected.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&rejected.stderr).contains("--since"));

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn pane_mouse_sets_a_per_pane_mouse_mode() {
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
    assert_eq!(created["result"]["root_pane"]["mouse"], "auto");

    let off = run_cli_json(&socket_path, &["pane", "mouse", &pane_id, "off"]);
    assert_eq!(off["result"]["type"], "pane_info");
    assert_eq!(off["result"]["pane"]["pane_id"], pane_id);
    assert_eq!(off["result"]["pane"]["mouse"], "off");
    let listed = run_cli_json(&socket_path, &["pane", "list"]);
    assert_eq!(listed["result"]["panes"][0]["mouse"], "off");

    let on = run_cli(&socket_path, &["pane", "mouse", &pane_id, "on"]);
    assert!(on.status.success());
    let get = run_cli_json(&socket_path, &["pane", "get", &pane_id]);
    assert_eq!(get["result"]["pane"]["mouse"], "on");

    let raw = send_request(
        &socket_path,
        &format!(
            r#"{{"id":"m","method":"pane.mouse.set","params":{{"pane_id":"{pane_id}","mouse":"auto"}}}}"#
        ),
    );
    assert_eq!(raw["result"]["pane"]["mouse"], "auto");

    let invalid = run_cli(&socket_path, &["pane", "mouse", &pane_id, "maybe"]);
    assert_eq!(invalid.status.code(), Some(2));
    let missing = run_cli(&socket_path, &["pane", "mouse", "w9:p9", "off"]);
    assert_eq!(missing.status.code(), Some(1));
    let missing: serde_json::Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(missing["error"]["code"], "pane_not_found");
    // The setting is a write, not a mutation of what runs, so it is not journaled.
    let audit = fs::read_to_string(
        runtime_dir
            .join("state")
            .join(app_dir_name())
            .join("audit.jsonl"),
    )
    .unwrap();
    assert!(!audit.contains("pane.mouse.set"), "{audit}");

    cleanup_spawned_orbix(orbix, base);
}
