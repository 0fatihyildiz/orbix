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
            "60000",
            "--json",
        ],
    );
    assert_eq!(report["id"], "cli:fanout");
    assert_eq!(report["result"]["type"], "orchestrate_report");
    assert_eq!(report["result"]["status"], "done");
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
            matches!(worker["state"].as_str(), Some("idle" | "done")),
            "{worker}"
        );
        assert_eq!(worker["reply_source"], "inbox");
        panes.push(worker["pane_id"].as_str().unwrap().to_string());
    }
    assert_eq!(panes.len(), 3);
    let status = run_cli_json(&socket_path, &["orchestrate", "status", "r1"]);
    assert_eq!(status["result"]["run"]["team"], "swarm");
    assert_eq!(
        status["result"]["run"]["workers"].as_array().unwrap().len(),
        3
    );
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
        assert!(
            line.ends_with("Fix the tests"),
            "the prompt follows the preamble: {line}"
        );
    }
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
    let started = run_cli_json(
        &socket_path,
        &[
            "fanout",
            "--count",
            "2",
            "--prompt",
            "hold the fort",
            "--no-wait",
        ],
    );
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
                .filter(|line| line.contains("fan-out run r2") && line.contains("hold the fort"))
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
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("fan-r1-2"));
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
