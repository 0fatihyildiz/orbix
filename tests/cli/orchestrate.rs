use super::harness::*;

fn write_fake_pi(bin: &Path, prompts: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    let fake_pi = bin.join("pi");
    // Reports idle at start; every message it reads is recorded, answered back to the
    // sender, and followed by a short working turn. A task containing "hold" keeps it
    // working until the pane is closed.
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=pi\nreport() {{ '{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state \"$1\" >/dev/null 2>&1; }}\nreport idle\nwhile IFS= read -r prompt; do\n  printf '%s\\n' \"$prompt\" >> '{1}'\n  case \"$prompt\" in\n    *hold*) report working; continue ;;\n  esac\n  report working\n  '{0}' agent send user \"reply to: $prompt\" --no-inject >/dev/null 2>&1\n  /bin/sleep 0.3\n  report idle\ndone\n",
            env!("CARGO_BIN_EXE_orbix"),
            prompts.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
}

fn prompts_contain(path: &Path, needle: &str) -> bool {
    fs::read_to_string(path)
        .map(|prompts| prompts.lines().any(|line| line.contains(needle)))
        .unwrap_or(false)
}

#[test]
fn orchestrate_run_spawns_workers_collects_replies_and_stop_closes_only_its_panes() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let prompts = base.join("pi-prompts");
    write_fake_pi(&base.join("bin"), &prompts);

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &base.join("bin"),
        "onboarding = false
",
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

    // Plans are validated before anything is created.
    let empty_plan = base.join("empty.json");
    fs::write(&empty_plan, r#"{"workers":[]}"#).unwrap();
    let rejected = run_cli_with_env(
        &socket_path,
        &["orchestrate", "run", empty_plan.to_str().unwrap()],
        &caller,
    );
    assert_eq!(rejected.status.code(), Some(1));
    let rejected: serde_json::Value = serde_json::from_slice(&rejected.stderr).unwrap();
    assert_eq!(rejected["error"]["code"], "orchestrate_invalid_plan");
    let missing = run_cli_with_env(
        &socket_path,
        &[
            "orchestrate",
            "run",
            base.join("missing.json").to_str().unwrap(),
        ],
        &caller,
    );
    assert_eq!(missing.status.code(), Some(1));
    let missing: serde_json::Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(missing["error"]["code"], "orchestrate_plan_invalid");
    // A worker the schema cannot decode is an invalid plan, reported before anything is created.
    let bad_task = base.join("bad-task.json");
    fs::write(
        &bad_task,
        r#"{"workers":[{"name":"worker-a","kind":"pi"}]}"#,
    )
    .unwrap();
    let bad_task = run_cli_with_env(
        &socket_path,
        &["orchestrate", "run", bad_task.to_str().unwrap()],
        &caller,
    );
    assert_eq!(bad_task.status.code(), Some(1));
    let bad_task: serde_json::Value = serde_json::from_slice(&bad_task.stderr).unwrap();
    assert_eq!(bad_task["error"]["code"], "orchestrate_invalid_plan");
    assert!(
        bad_task["error"]["message"]
            .as_str()
            .unwrap()
            .contains("missing field `task`"),
        "{}",
        bad_task["error"]["message"]
    );
    assert_eq!(
        run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"]
            .as_array()
            .unwrap()
            .len(),
        1,
        "an invalid plan creates nothing"
    );
    let unknown = run_cli(&socket_path, &["orchestrate", "status", "r99"]);
    assert_eq!(unknown.status.code(), Some(1));
    let unknown: serde_json::Value = serde_json::from_slice(&unknown.stderr).unwrap();
    assert_eq!(unknown["error"]["code"], "orchestrate_run_not_found");

    let plan = base.join("plan.json");
    fs::write(
        &plan,
        r#"{"team":"backend","workers":[
            {"name":"worker-a","kind":"pi","task":"summarize the diff"},
            {"name":"worker-b","kind":"pi","task":"list the risks"}]}"#,
    )
    .unwrap();
    // The human runs it from the lead pane's prompt: the run speaks and reads as
    // the human, so the workers' replies to `user` are collected from the inbox.
    let report_path = base.join("report.json");
    let run = run_cli(
        &socket_path,
        &[
            "pane",
            "run",
            &lead_pane,
            &format!(
                "{} orchestrate run {} --timeout 60000 > {}",
                env!("CARGO_BIN_EXE_orbix"),
                plan.display(),
                report_path.display()
            ),
        ],
    );
    assert!(run.status.success());
    let report = wait_until(Duration::from_secs(60), Duration::from_millis(100), || {
        fs::read_to_string(&report_path)
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
            .is_some_and(|value| value["result"]["type"] == "orchestrate_report")
    });
    assert!(
        report,
        "{}",
        fs::read_to_string(&report_path).unwrap_or_default()
    );
    let report: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&report_path).unwrap()).unwrap();
    assert_eq!(report["result"]["type"], "orchestrate_report");
    assert_eq!(report["result"]["status"], "done");
    let workers = report["result"]["workers"].as_object().unwrap();
    assert_eq!(workers.len(), 2);
    for (name, task) in [
        ("worker-a", "summarize the diff"),
        ("worker-b", "list the risks"),
    ] {
        let worker = &workers[name];
        assert!(
            matches!(worker["state"].as_str(), Some("idle" | "done")),
            "{worker}"
        );
        assert_eq!(worker["reply_source"], "inbox");
        assert!(
            worker["reply"].as_str().unwrap().contains(task),
            "the worker's message back wins: {worker}"
        );
        assert!(worker["error"].is_null());
        assert_ne!(worker["pane_id"], lead_pane);
    }
    assert_ne!(
        workers["worker-a"]["pane_id"],
        workers["worker-b"]["pane_id"]
    );
    let panes = run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"].clone();
    assert_eq!(panes.as_array().unwrap().len(), 3);
    let listed = run_cli_json(&socket_path, &["agent", "list"]);
    for agent in listed["result"]["agents"].as_array().unwrap() {
        assert_eq!(agent["team"], "backend");
    }
    assert!(prompts_contain(
        &prompts,
        "[message from user] summarize the diff"
    ));
    assert!(prompts_contain(
        &prompts,
        "[message from user] list the risks"
    ));

    let status = run_cli_json(&socket_path, &["orchestrate", "status", "r1"]);
    assert_eq!(status["result"]["type"], "orchestrate_run");
    let run = &status["result"]["run"];
    assert_eq!(run["status"], "done");
    assert_eq!(run["workers"].as_array().unwrap().len(), 2);
    assert!(run["report"].is_object());
    assert_eq!(run["workers"][0]["name"], "worker-a");

    // --no-wait answers immediately; stop then closes only the run's own panes.
    let hold_plan = base.join("hold.json");
    fs::write(
        &hold_plan,
        r#"{"wait":false,"workers":[{"name":"holder-a","kind":"pi","task":"hold the fort"},
                                           {"name":"holder-b","kind":"pi","task":"hold as well"}]}"#,
    )
    .unwrap();
    let started_path = base.join("started.json");
    let run = run_cli(
        &socket_path,
        &[
            "pane",
            "run",
            &lead_pane,
            &format!(
                "{} orchestrate run {} --no-wait > {}",
                env!("CARGO_BIN_EXE_orbix"),
                hold_plan.display(),
                started_path.display()
            ),
        ],
    );
    assert!(run.status.success());
    assert!(wait_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || {
            fs::read_to_string(&started_path)
                .map(|text| text.contains("orchestrate_run"))
                .unwrap_or(false)
        }
    ));
    let started: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&started_path).unwrap()).unwrap();
    assert_eq!(started["result"]["type"], "orchestrate_run");
    let run_id = started["result"]["run"]["run_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(started["result"]["run"]["status"], "running");
    assert!(
        wait_until(Duration::from_secs(20), Duration::from_millis(100), || {
            prompts_contain(&prompts, "[message from user] hold the fort")
                && prompts_contain(&prompts, "[message from user] hold as well")
        }),
        "prompts: {:?}; lead screen: {}",
        fs::read_to_string(&prompts).unwrap_or_default(),
        String::from_utf8_lossy(&run_cli(&socket_path, &["pane", "read", &lead_pane]).stdout)
    );
    let stopped = run_cli_json(&socket_path, &["orchestrate", "stop", &run_id]);
    assert_eq!(stopped["result"]["type"], "orchestrate_stopped");
    assert_eq!(stopped["result"]["status"], "stopped");
    assert_eq!(stopped["result"]["closed"].as_array().unwrap().len(), 2);
    assert_eq!(stopped["result"]["errors"], serde_json::json!({}));
    let remaining = run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"].clone();
    let remaining_ids: Vec<&str> = remaining
        .as_array()
        .unwrap()
        .iter()
        .map(|pane| pane["pane_id"].as_str().unwrap())
        .collect();
    assert_eq!(remaining_ids.len(), 3, "the finished run's panes survive");
    assert!(remaining_ids.contains(&workers["worker-a"]["pane_id"].as_str().unwrap()));
    assert!(remaining_ids.contains(&lead_pane.as_str()));
    let after = run_cli_json(&socket_path, &["orchestrate", "status", &run_id]);
    assert_eq!(after["result"]["run"]["status"], "stopped");
    for worker in after["result"]["run"]["workers"].as_array().unwrap() {
        assert!(worker["agent_status"].is_null(), "{worker}");
    }

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn orchestrate_run_reads_a_plan_from_stdin() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let prompts = base.join("pi-prompts");
    write_fake_pi(&base.join("bin"), &prompts);
    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &base.join("bin"),
        "onboarding = false
",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );

    let mut child = Command::new(env!("CARGO_BIN_EXE_orbix"))
        .args(["orchestrate", "run", "-", "--timeout", "60000"])
        .env("ORBIX_SOCKET_PATH", &socket_path)
        .env_remove("ORBIX_PANE_ID")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(br#"{"workers":[{"name":"solo","kind":"pi","task":"from stdin"}]}"#)
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap_or_else(|err| {
        panic!(
            "stdin run failed: {err}; stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        )
    });
    assert_eq!(report["result"]["type"], "orchestrate_report");
    assert_eq!(report["result"]["workers"]["solo"]["reply_source"], "inbox");

    cleanup_spawned_orbix(orbix, base);
}
