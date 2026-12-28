use super::harness::*;

/// A fake `pi` that reports its state and, with every `working` report, a cost
/// of `USD`. A task containing "hold" keeps it working, reporting cost, until
/// the pane is closed.
pub(super) fn write_costed_pi(bin: &Path, usd: &str) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=pi\nreport() {{ '{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state \"$1\" ${{2:+--cost-usd \"$2\"}} >/dev/null 2>&1; }}\nreport idle\nwhile IFS= read -r prompt; do\n  report working {1}\n  case \"$prompt\" in\n    *hold*) while :; do /bin/sleep 0.2; report working {1}; done ;;\n  esac\n  /bin/sleep 0.2\n  report idle\ndone\n",
            env!("CARGO_BIN_EXE_orbix"),
            usd
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
}

pub(super) fn state_file(runtime_dir: &Path, name: &str) -> PathBuf {
    runtime_dir.join("state").join(app_dir_name()).join(name)
}

#[test]
fn ledger_add_list_summary_and_verify_round_trip() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let added = run_cli_json(
        &socket_path,
        &[
            "ledger",
            "add",
            "--cost",
            "0.42",
            "--tokens-in",
            "10",
            "--tokens-out",
            "5",
            "--kind",
            "codex",
            "--model",
            "gpt-5.1",
            "--task",
            "r1",
            "--note",
            "password=hunter2",
            "--json",
        ],
    );
    assert_eq!(added["result"]["type"], "ledger_added");
    let entry = &added["result"]["entry"];
    assert_eq!(entry["cost_usd"], "0.42", "a decimal string on the wire");
    assert_eq!(entry["source"], "manual");
    assert_eq!(entry["note"], "[redacted]", "a secret note is hidden");
    assert_eq!(entry["id"], "c1");
    assert_eq!(entry["tokens_in"], 10);
    run_cli_json(
        &socket_path,
        &[
            "ledger", "add", "--cost", "0.5", "--kind", "claude", "--json",
        ],
    );
    let all = run_cli_json(&socket_path, &["ledger", "list", "--json"]);
    assert_eq!(all["result"]["type"], "ledger_list");
    assert_eq!(all["result"]["entries"].as_array().unwrap().len(), 2);
    let filtered = run_cli_json(&socket_path, &["ledger", "list", "--task", "r1", "--json"]);
    assert_eq!(filtered["result"]["entries"].as_array().unwrap().len(), 1);
    assert_eq!(
        filtered["result"]["entries"][0]["pane_id"],
        serde_json::Value::Null
    );
    let summary = run_cli_json(&socket_path, &["ledger", "summary", "--json"]);
    assert_eq!(summary["result"]["type"], "ledger_summary");
    assert_eq!(summary["result"]["summary"]["total"]["cost_usd"], "0.92");
    assert_eq!(summary["result"]["summary"]["total"]["entries"], 2);
    assert_eq!(summary["result"]["summary"]["total"]["tokens_in"], 10);
    let task_keys: Vec<&str> = summary["result"]["summary"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| group["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        task_keys,
        ["none", "r1"],
        "an entry without a task groups under none"
    );
    let by_kind = run_cli_json(
        &socket_path,
        &["ledger", "summary", "--by", "kind", "--json"],
    );
    let keys: Vec<&str> = by_kind["result"]["summary"]["groups"]
        .as_array()
        .unwrap()
        .iter()
        .map(|group| group["key"].as_str().unwrap())
        .collect();
    assert_eq!(keys, ["claude", "codex"], "groups are sorted by key");
    let text = run_cli(&socket_path, &["ledger", "list"]);
    assert!(text.status.success());
    assert!(String::from_utf8_lossy(&text.stdout).contains("codex/gpt-5.1"));
    // `verify` reads the state directory of the machine it runs on, like `audit verify`.
    let state_home = runtime_dir.join("state");
    let state_env = [("XDG_STATE_HOME", state_home.to_str().unwrap())];
    let verified = run_cli_json_with_env(&socket_path, &["ledger", "verify", "--json"], &state_env);
    assert_eq!(verified["ok"], true);
    assert_eq!(verified["count"], 2);

    // An edited cost breaks the chain at its entry.
    let path = state_file(&runtime_dir, "ledger.jsonl");
    let text = fs::read_to_string(&path).unwrap();
    let edited = text.replace("\"cost_usd\":\"0.42\"", "\"cost_usd\":\"0.00\"");
    assert_ne!(edited, text, "{text}");
    fs::write(&path, edited).unwrap();
    let verify = run_cli_with_env(&socket_path, &["ledger", "verify", "--json"], &state_env);
    assert_eq!(verify.status.code(), Some(1));
    let verify: serde_json::Value = serde_json::from_slice(&verify.stderr).unwrap();
    assert_eq!(verify["ok"], false);
    assert_eq!(verify["error"]["code"], "ledger_chain_broken");
    let bad = run_cli(&socket_path, &["ledger", "summary", "--since", "yesterday"]);
    assert_eq!(bad.status.code(), Some(1));
    let bad: serde_json::Value = serde_json::from_slice(&bad.stderr).unwrap();
    assert_eq!(bad["error"]["code"], "invalid_since");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn a_run_stops_at_its_budget_and_journals_the_breach_every_time() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    write_costed_pi(&base.join("bin"), "0.6");
    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &base.join("bin"),
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    create_workspace_when_ready(&socket_path, &base);
    let plan = base.join("plan.json");
    fs::write(
        &plan,
        r#"{"workers":[{"name":"worker-a","kind":"pi","task":"hold the fort"},
                       {"name":"worker-b","kind":"pi","task":"hold as well"}]}"#,
    )
    .unwrap();

    // Over the limit: the run ends budget_exceeded, only its panes close, and the journal has the line.
    let run = run_cli(
        &socket_path,
        &[
            "orchestrate",
            "run",
            plan.to_str().unwrap(),
            "--max-cost",
            "1",
            "--timeout",
            "60000",
        ],
    );
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(report["result"]["status"], "budget_exceeded", "{report}");
    let workers = report["result"]["workers"].as_object().unwrap();
    assert_eq!(workers.len(), 2);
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
    let journal = fs::read_to_string(state_file(&runtime_dir, "audit.jsonl")).unwrap();
    let lines: Vec<&str> = journal
        .lines()
        .filter(|line| line.contains("\"method\":\"budget.exceeded\""))
        .collect();
    assert_eq!(lines.len(), 1, "one line per breach: {journal}");
    let line: serde_json::Value = serde_json::from_str(lines[0]).unwrap();
    assert_eq!(
        line["actor"]["kind"], "system",
        "the server wrote it, not a caller"
    );
    assert_eq!(line["params"]["budget"], "r1");
    assert_eq!(line["params"]["limit_usd"], "1");
    assert_eq!(
        line["params"]["spent_usd"], "1.2",
        "the second 0.6 entry crosses"
    );
    let entries = run_cli_json(&socket_path, &["ledger", "list", "--json"])["result"]["entries"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(entries[1]["id"], line["params"]["entry"], "{entries:?}");
    assert_eq!(entries[1]["cost_usd"], "0.6");
    assert_eq!(entries[1]["source"], "hook");
    assert_eq!(
        entries[1]["task"], "r1",
        "hook entries name the run that budgets the pane"
    );
    let summary = run_cli_json(
        &socket_path,
        &["ledger", "summary", "--by", "task", "--json"],
    );
    let groups = summary["result"]["summary"]["groups"].as_array().unwrap();
    assert!(
        groups.iter().any(|group| group["key"] == "r1"),
        "hook entries are attributed to the run: {groups:?}"
    );
    let entries = run_cli_json(
        &socket_path,
        &["ledger", "list", "--pane", "w1:p2", "--json"],
    );
    assert_eq!(entries["result"]["type"], "ledger_list");

    // Spend at or under the limit does not stop (1 of 1 exactly), and 0 never stops.
    for (index, (max_cost, usd, expected)) in
        [("1", "0.5", "done"), ("1", "1", "done"), ("0", "5", "done")]
            .into_iter()
            .enumerate()
    {
        write_costed_pi(&base.join("bin"), usd);
        let plan = base.join("plan.json");
        fs::write(
            &plan,
            format!(r#"{{"workers":[{{"name":"solo-{index}","kind":"pi","task":"say hi"}}]}}"#),
        )
        .unwrap();
        let run = run_cli(
            &socket_path,
            &[
                "orchestrate",
                "run",
                plan.to_str().unwrap(),
                "--max-cost",
                max_cost,
                "--timeout",
                "60000",
            ],
        );
        assert!(
            run.status.success(),
            "{}",
            String::from_utf8_lossy(&run.stderr)
        );
        let report: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
        assert_eq!(report["result"]["status"], expected, "{report}");
    }
    let journal = fs::read_to_string(state_file(&runtime_dir, "audit.jsonl")).unwrap();
    assert_eq!(
        journal
            .lines()
            .filter(|line| line.contains("\"method\":\"budget.exceeded\""))
            .count(),
        1,
        "no new breach"
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn a_single_spawned_agent_stops_at_its_budget() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    write_costed_pi(&base.join("bin"), "0.6");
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
    let spawned = run_cli(
        &socket_path,
        &[
            "agent",
            "spawn",
            "solo",
            "--kind",
            "pi",
            "--max-cost",
            "1",
            "--prompt",
            "hold the fort",
        ],
    );
    assert!(
        spawned.status.success(),
        "{}",
        String::from_utf8_lossy(&spawned.stderr)
    );
    let spawned: serde_json::Value = serde_json::from_slice(&spawned.stdout).unwrap();
    let pane_id = spawned["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(
        wait_until(Duration::from_secs(30), Duration::from_millis(200), || {
            run_cli(&socket_path, &["pane", "get", &pane_id])
                .status
                .code()
                == Some(1)
        }),
        "the agent's pane closes once it has spent past its budget"
    );
    let journal = fs::read_to_string(state_file(&runtime_dir, "audit.jsonl")).unwrap();
    let line = journal
        .lines()
        .find(|line| line.contains("\"method\":\"budget.exceeded\""))
        .unwrap_or_default();
    let line: serde_json::Value = serde_json::from_str(line).unwrap();
    assert_eq!(line["params"]["budget"], format!("agent:{pane_id}"));
    assert_eq!(line["params"]["kind"], "agent");

    cleanup_spawned_orbix(orbix, base);
}

/// `workspace create` once the fresh server answers; its first moments can
/// close a connection before the app is up.
fn create_workspace_when_ready(socket_path: &Path, base: &Path) {
    let cwd = base.to_str().unwrap().to_owned();
    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(200), || {
            run_cli(socket_path, &["workspace", "create", "--cwd", &cwd])
                .status
                .success()
        }),
        "the server never answered workspace create"
    );
}

/// A fake `pi` that hits a usage limit for a few seconds on every prompt: it
/// reports `blocked` with the reason and the reset time, the way a hook or a
/// detector-backed report does, then goes idle.
#[cfg(unix)]
fn write_rate_limited_pi(bin: &Path, limit_for_secs: u64) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=pi\nreport() {{ '{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state \"$1\" ${{2:+--blocked-reason rate_limited --reset-at \"$2\"}} >/dev/null 2>&1; }}\nreport idle\nwhile IFS= read -r prompt; do\n  report working\n  report blocked \"$(date -u -d '+{1} seconds' +%Y-%m-%dT%H:%M:%SZ)\"\n  sleep {1}\n  report idle\ndone\n",
            env!("CARGO_BIN_EXE_orbix"),
            limit_for_secs
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
}

#[cfg(unix)]
#[test]
fn a_rate_limited_agent_shows_its_eta_refuses_prompts_and_is_parked_for() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    // Long enough that the checks below still run while the limit holds.
    write_rate_limited_pi(&base.join("bin"), 6);
    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &base.join("bin"),
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    create_workspace_when_ready(&socket_path, &base);
    let spawned = run_cli(
        &socket_path,
        &["agent", "spawn", "solo", "--kind", "pi", "--prompt", "go"],
    );
    assert!(
        spawned.status.success(),
        "{}",
        String::from_utf8_lossy(&spawned.stderr)
    );
    // The agent reports the limit right after its prompt.
    assert!(
        wait_until(Duration::from_secs(20), Duration::from_millis(100), || {
            run_cli_json(&socket_path, &["agent", "get", "solo"])["result"]["agent"]
                ["blocked_reason"]
                == "rate_limited"
        }),
        "agent get shows the reason"
    );
    let agent = run_cli_json(&socket_path, &["agent", "get", "solo"])["result"]["agent"].clone();
    let reset_at = agent["reset_at"].as_str().unwrap().to_owned();
    assert!(reset_at.contains('T'), "RFC 3339: {reset_at}");
    let listed = run_cli_json(&socket_path, &["agent", "list"])["result"]["agents"][0].clone();
    assert_eq!(listed["blocked_reason"], "rate_limited");
    assert_eq!(listed["reset_at"], reset_at);
    let approvals = run_cli_json(&socket_path, &["approvals", "list", "--json"])["result"]
        ["approvals"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(approvals.len(), 1, "{approvals:?}");
    assert_eq!(approvals[0]["blocked_reason"], "rate_limited");
    assert_eq!(approvals[0]["reset_at"], reset_at);
    let text = run_cli(&socket_path, &["approvals", "list"]);
    assert!(
        String::from_utf8_lossy(&text.stdout).contains(&format!("rate_limited until {reset_at}")),
        "{}",
        String::from_utf8_lossy(&text.stdout)
    );
    // A prompt while parked is refused with the ETA.
    let prompt = run_cli(&socket_path, &["agent", "prompt", "solo", "again"]);
    assert_eq!(prompt.status.code(), Some(1));
    let prompt: serde_json::Value = serde_json::from_slice(&prompt.stderr).unwrap();
    assert_eq!(prompt["error"]["code"], "agent_rate_limited");
    assert!(prompt["error"]["message"]
        .as_str()
        .unwrap()
        .contains(&reset_at));
    // A wait parks until the limit lifts, then matches; the timeout is shorter
    // than the park and does not tick while parked.
    let started = Instant::now();
    let waited = run_cli(
        &socket_path,
        &[
            "agent",
            "wait",
            "solo",
            "--until",
            "idle",
            "--park-max",
            "30s",
            "--timeout",
            "5000",
        ],
    );
    assert!(
        waited.status.success(),
        "{}",
        String::from_utf8_lossy(&waited.stderr)
    );
    let waited: serde_json::Value = serde_json::from_slice(&waited.stdout).unwrap();
    assert_eq!(waited["result"]["agent"]["agent_status"], "idle");
    assert!(
        started.elapsed() >= Duration::from_secs(1),
        "parked for the limit"
    );

    cleanup_spawned_orbix(orbix, base);
}

#[cfg(unix)]
#[test]
fn a_run_parks_a_rate_limited_worker_and_continues() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    write_rate_limited_pi(&base.join("bin"), 3);
    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &base.join("bin"),
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    create_workspace_when_ready(&socket_path, &base);
    let plan = base.join("plan.json");
    fs::write(
        &plan,
        r#"{"workers":[{"name":"worker-a","kind":"pi","task":"say hi"}]}"#,
    )
    .unwrap();
    // Parked: the worker's rate limit is waited out, its task is continued,
    // and the run reports the settled worker.
    let run = run_cli(
        &socket_path,
        &[
            "orchestrate",
            "run",
            plan.to_str().unwrap(),
            "--park-max",
            "30s",
            "--timeout",
            "60000",
        ],
    );
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(report["result"]["status"], "done", "{report}");
    assert_eq!(
        report["result"]["workers"]["worker-a"]["state"], "idle",
        "{report}"
    );
    // With no park bound, the same worker is reported blocked as before.
    let plan = base.join("plan2.json");
    fs::write(
        &plan,
        r#"{"workers":[{"name":"worker-b","kind":"pi","task":"say hi"}]}"#,
    )
    .unwrap();
    let run = run_cli(
        &socket_path,
        &[
            "orchestrate",
            "run",
            plan.to_str().unwrap(),
            "--park-max",
            "0",
            "--timeout",
            "60000",
        ],
    );
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let report: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    assert_eq!(
        report["result"]["workers"]["worker-b"]["state"], "blocked",
        "{report}"
    );

    cleanup_spawned_orbix(orbix, base);
}
