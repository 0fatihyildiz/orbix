use super::harness::*;

/// A fake `pi` that reports idle, records every prompt, answers the sender, and
/// settles; "hold" keeps it working until its pane is closed.
fn write_fake_pi(bin: &Path, prompts: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    let fake_pi = bin.join("pi");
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

fn prompts(path: &Path) -> Vec<String> {
    fs::read_to_string(path)
        .map(|text| text.lines().map(str::to_owned).collect())
        .unwrap_or_default()
}

#[test]
fn fanout_starts_one_run_with_the_same_prompt_for_every_worker_and_stop_closes_them() {
    let base = unique_test_dir();
    let prompts_path = base.join("pi-prompts");
    write_fake_pi(&base.join("bin"), &prompts_path);
    let socket_path = base.join("runtime").join("orbix.sock");
    let orbix = spawn_orbix_with_bin_ahead(
        &base.join("config"),
        &base.join("runtime"),
        &socket_path,
        &base.join("bin"),
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );

    // Usage errors never reach the server.
    let zero = run_cli(&socket_path, &["fanout", "--count", "0", "--prompt", "x"]);
    assert_eq!(zero.status.code(), Some(2));
    let no_prompt = run_cli(&socket_path, &["fanout", "--count", "2"]);
    assert_eq!(no_prompt.status.code(), Some(2));
    assert_eq!(
        run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    let report = run_cli_json(
        &socket_path,
        &[
            "fanout",
            "--count",
            "3",
            "--prompt",
            "Fix the tests",
            "--team",
            "swarm",
            "--timeout",
            "120000",
            "--json",
        ],
    );
    assert_eq!(report["id"], "cli:fanout");
    assert_eq!(report["result"]["type"], "orchestrate_report");
    // Whether every worker settled in time is the run machinery's concern (a
    // worker that shows no turn counts as settled, a slow one times out); the
    // run itself is what fan-out adds.
    assert!(
        matches!(
            report["result"]["status"].as_str(),
            Some("done" | "timed_out")
        ),
        "{report}"
    );
    let workers = report["result"]["workers"].as_object().unwrap();
    assert_eq!(workers.len(), 3, "N workers in one run");
    let mut panes = Vec::new();
    for (name, worker) in workers {
        let index = name.rsplit('-').next().unwrap();
        assert_eq!(
            name.as_str(),
            format!("fan-r1-{index}"),
            "workers are named fan-<run>-N"
        );
        assert!(
            worker["error"].is_null() || worker["error"]["code"] == "timeout",
            "{worker}"
        );
        panes.push(worker["pane_id"].as_str().unwrap().to_string());
    }
    assert_eq!(panes.len(), 3);
    let status = run_cli_json(&socket_path, &["orchestrate", "status", "r1"]);
    assert_eq!(status["result"]["run"]["team"], "swarm");
    assert_eq!(
        status["result"]["run"]["workers"].as_array().unwrap().len(),
        3
    );
    // Under a loaded machine a worker may still be starting when the run's
    // timeout expires; its message is injected once it is ready.
    assert!(wait_until(
        Duration::from_secs(60),
        Duration::from_millis(200),
        || {
            prompts(&prompts_path)
                .iter()
                .filter(|line| line.contains("fan-out run r1"))
                .count()
                == 3
        }
    ));
    let recorded = prompts(&prompts_path);
    let fan_prompts: Vec<&String> = recorded
        .iter()
        .filter(|line| line.contains("fan-out run r1"))
        .collect();
    assert_eq!(
        fan_prompts.len(),
        3,
        "every worker got the prompt: {recorded:?}"
    );
    for (index, line) in fan_prompts.iter().enumerate() {
        assert!(
            line.contains(&format!(
                "You are worker {} of 3 in fan-out run r1",
                index + 1
            )),
            "{line}"
        );
        assert!(
            line.contains("`orbix task claim <id>`") && line.contains("`orbix reserve <paths>`"),
            "{line}"
        );
    }
    assert_eq!(
        recorded
            .iter()
            .filter(|line| line.ends_with("Fix the tests"))
            .count(),
        3,
        "each worker's message ends with the prompt: {recorded:?}"
    );
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            run_cli_json(&socket_path, &["agent", "list"])["result"]["agents"]
                .as_array()
                .unwrap()
                .iter()
                .all(|agent| agent["team"] == "swarm")
        }),
        "every worker carries the team"
    );

    // --no-wait answers with the run; orchestrate stop closes exactly its panes.
    // Like `orchestrate run --no-wait`, it is started from a pane's prompt so the
    // run speaks as the human while the caller's process is gone.
    let root_pane = run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"][0]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let started_path = base.join("started.json");
    let run = run_cli(
        &socket_path,
        &[
            "pane",
            "run",
            &root_pane,
            &format!(
                "{} fanout --count 2 --prompt 'hold the fort' --no-wait > {}",
                env!("CARGO_BIN_EXE_orbix"),
                started_path.display()
            ),
        ],
    );
    assert!(run.status.success());
    let found = wait_until(Duration::from_secs(20), Duration::from_millis(100), || {
        fs::read_to_string(&started_path)
            .map(|text| text.contains("orchestrate_run"))
            .unwrap_or(false)
    });
    assert!(
        found,
        "{}",
        fs::read_to_string(&started_path).unwrap_or_default()
    );
    let started: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&started_path).unwrap()).unwrap();
    assert_eq!(started["result"]["type"], "orchestrate_run");
    assert_eq!(started["result"]["run"]["status"], "running");
    let names: Vec<&str> = started["result"]["run"]["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|worker| worker["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["fan-r2-1", "fan-r2-2"]);
    assert!(wait_until(
        Duration::from_secs(20),
        Duration::from_millis(100),
        || {
            prompts(&prompts_path)
                .iter()
                .filter(|line| line.contains("fan-out run r2") && line.ends_with("hold the fort"))
                .count()
                == 2
        }
    ));
    let status = run_cli_json(&socket_path, &["orchestrate", "status", "r2"]);
    let held: Vec<String> = status["result"]["run"]["workers"]
        .as_array()
        .unwrap()
        .iter()
        .map(|worker| worker["pane_id"].as_str().unwrap().to_string())
        .collect();
    let stopped = run_cli_json(&socket_path, &["orchestrate", "stop", "r2"]);
    let mut closed: Vec<String> = stopped["result"]["closed"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pane| pane.as_str().unwrap().to_string())
        .collect();
    closed.sort();
    assert_eq!(closed, {
        let mut held = held.clone();
        held.sort();
        held
    });
    let remaining: Vec<String> = run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|pane| pane["pane_id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(
        remaining.len(),
        4,
        "the finished run's three workers and the root pane survive"
    );
    for pane in &panes {
        assert!(remaining.contains(pane), "{pane} was not ours to close");
    }
    for pane in &held {
        assert!(!remaining.contains(pane));
    }

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn fanout_task_file_precreates_tasks_and_worktree_workers_honor_the_cap() {
    let base = unique_test_dir();
    let repo = base.join("repo");
    create_committed_repo(&repo);
    let prompts_path = base.join("pi-prompts");
    write_fake_pi(&base.join("bin"), &prompts_path);
    let socket_path = base.join("runtime").join("orbix.sock");
    let worktrees = base.join("worktrees");
    let orbix = spawn_orbix_with_bin_ahead(
        &base.join("config"),
        &base.join("runtime"),
        &socket_path,
        &base.join("bin"),
        &format!(
            "onboarding = false\n[worktrees]\ndirectory = {:?}\nmax_per_repo = 1\n",
            worktrees.to_str().unwrap()
        ),
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let plan = base.join("plan.json");
    fs::write(
        &plan,
        r#"{"tasks":[{"title":"Fix login","notes":"keep the old keys","priority":2},{"title":"Add tests"}]}"#,
    )
    .unwrap();
    // The task file is read before anything is started; a bad one is a local error.
    let missing = run_cli(
        &socket_path,
        &[
            "fanout",
            "--count",
            "1",
            "--prompt",
            "go",
            "--task-file",
            base.join("nope.json").to_str().unwrap(),
        ],
    );
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("fanout_task_file_invalid"));

    // Two worktree workers against a cap of one: the run aborts with the spawn error.
    let refused = run_cli(
        &socket_path,
        &[
            "fanout",
            "--count",
            "2",
            "--prompt",
            "go",
            "--worktree",
            "--cwd",
            repo.to_str().unwrap(),
            "--task-file",
            plan.to_str().unwrap(),
            "--timeout",
            "60000",
        ],
    );
    assert_eq!(
        refused.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&refused.stdout)
    );
    let error: serde_json::Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(error["error"]["code"], "orchestrate_spawn_failed");
    // The second checkout is refused by the cap; the run aborts with the spawn error.
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("fan-r1-"),
        "{error}"
    );
    let tasks = run_cli_json_in_dir(&socket_path, &["task", "list", "--json"], &repo);
    assert_eq!(
        tasks["result"]["tasks"]
            .as_array()
            .unwrap()
            .iter()
            .map(|task| (
                task["id"].as_str().unwrap(),
                task["title"].as_str().unwrap()
            ))
            .collect::<Vec<_>>(),
        [("t1", "Fix login"), ("t2", "Add tests")],
        "the task file is added before the workers start, highest priority first"
    );
    assert_eq!(tasks["result"]["tasks"][0]["notes"], "keep the old keys");

    // The cap was honored on the way: exactly one Orbix-created checkout exists.
    let registry: serde_json::Value = serde_json::from_str(
        &fs::read_to_string(
            base.join("runtime")
                .join("state")
                .join(app_dir_name())
                .join("worktrees.json"),
        )
        .unwrap(),
    )
    .unwrap();
    assert_eq!(
        registry["worktrees"].as_array().unwrap().len(),
        1,
        "{registry}"
    );
    assert!(
        PathBuf::from(registry["worktrees"][0]["path"].as_str().unwrap()).starts_with(&worktrees)
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn fanout_stops_at_its_budget_and_journals_the_breach() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    super::ledger::write_costed_pi(&base.join("bin"), "0.6");
    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &base.join("bin"),
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );

    // Two workers holding their panes report 0.6 each: the second crosses 1.
    let report = run_cli_json(
        &socket_path,
        &[
            "fanout",
            "--count",
            "2",
            "--prompt",
            "hold the fort",
            "--kind",
            "pi",
            "--max-cost",
            "1",
            "--timeout",
            "60000",
        ],
    );
    assert_eq!(report["result"]["status"], "budget_exceeded", "{report}");
    let status = run_cli_json(&socket_path, &["orchestrate", "status", "r1"]);
    assert_eq!(status["result"]["run"]["status"], "budget_exceeded");
    let panes = run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(
        panes, 1,
        "the run's two worker panes close; the lead pane stays"
    );
    let journal =
        fs::read_to_string(super::ledger::state_file(&runtime_dir, "audit.jsonl")).unwrap();
    let lines: Vec<&str> = journal
        .lines()
        .filter(|line| line.contains("\"method\":\"budget.exceeded\""))
        .collect();
    assert_eq!(lines.len(), 1, "one line per breach: {journal}");
    let line: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(line["params"]["budget"], "r1");
    assert_eq!(line["params"]["limit_usd"], "1");
    assert_eq!(line["params"]["spent_usd"], "1.2");
    let entries = run_cli_json(&socket_path, &["ledger", "list", "--json"])["result"]["entries"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(entries.len(), 2, "{entries:?}");
    assert!(
        entries.iter().all(|entry| entry["task"] == "r1"),
        "worker entries name the run that budgets them: {entries:?}"
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn fanout_passes_its_driver_to_every_worker() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let (bin, home) = super::drivers::adapters(&base);
    // Over the terminal the kind's own program runs in the pane: a fake `claude`
    // that reports idle like a terminal agent does.
    fs::write(
        bin.join("claude"),
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=claude\n'{}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-claude --agent claude --state idle >/dev/null\nwhile IFS= read -r line; do :; done\n",
            env!("CARGO_BIN_EXE_orbix")
        ),
    )
    .unwrap();
    fs::set_permissions(bin.join("claude"), fs::Permissions::from_mode(0o755)).unwrap();
    let socket_path = base.join("runtime").join("orbix.sock");
    let orbix = super::drivers::spawn_driver_server(
        &base.join("config"),
        &base.join("runtime"),
        &socket_path,
        &bin,
        &home,
        &[],
    );
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let tier_of = |run: &str| {
        run_cli_json(&socket_path, &["agent", "list"])["result"]["agents"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|agent| agent["name"].as_str().unwrap_or("").starts_with(run))
            .map(|agent| {
                (
                    agent["name"].as_str().unwrap().to_owned(),
                    agent["driver"]["tier"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };

    // The default walks the ladder like `agent spawn`: ACP with the adapter installed.
    let run = run_cli_json(
        &socket_path,
        &[
            "fanout",
            "--count",
            "2",
            "--prompt",
            "sum it up",
            "--kind",
            "claude",
            "--no-wait",
        ],
    );
    assert_eq!(run["result"]["type"], "orchestrate_run", "{run}");
    let mut tiers = Vec::new();
    assert!(
        wait_until(Duration::from_secs(20), Duration::from_millis(100), || {
            tiers = tier_of("fan-r1-");
            tiers.len() == 2
        }),
        "both workers did not appear: {tiers:?}"
    );
    tiers.sort();
    assert_eq!(
        tiers,
        vec![
            ("fan-r1-1".to_owned(), "acp".to_owned()),
            ("fan-r1-2".to_owned(), "acp".to_owned())
        ]
    );
    run_cli_json(&socket_path, &["orchestrate", "stop", "r1"]);

    // `--driver pty` reaches every worker instead.
    let run = run_cli_json(
        &socket_path,
        &[
            "fanout",
            "--count",
            "2",
            "--prompt",
            "sum it up",
            "--kind",
            "claude",
            "--driver",
            "pty",
            "--no-wait",
        ],
    );
    assert_eq!(run["result"]["type"], "orchestrate_run", "{run}");
    let mut tiers = Vec::new();
    assert!(
        wait_until(Duration::from_secs(20), Duration::from_millis(100), || {
            tiers = tier_of("fan-r2-");
            tiers.len() == 2
        }),
        "both workers did not appear: {tiers:?}"
    );
    tiers.sort();
    assert_eq!(
        tiers,
        vec![
            ("fan-r2-1".to_owned(), "pty".to_owned()),
            ("fan-r2-2".to_owned(), "pty".to_owned())
        ]
    );
    run_cli_json(&socket_path, &["orchestrate", "stop", "r2"]);

    cleanup_spawned_orbix(orbix, base);
}
