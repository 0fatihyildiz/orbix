use super::harness::*;

const TEAM: &str = "backend";

/// A fake `pi` that reports idle, prints one dialog-like line, and then answers like a
/// dialog: every key press is recorded under `<answers>/<pane id>` (Enter is dropped) and
/// followed by an idle report, so one key is enough to leave `blocked`.
fn write_fake_pi(bin: &Path, answers: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    fs::create_dir_all(answers).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/bash\nexport ORBIX_AGENT=pi\nreport() {{ '{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state \"$1\" >/dev/null 2>&1; }}\nprintf 'fake dialog: allow the step?\\n'\nreport idle\nwhile IFS= read -r -n 1 key; do\n  case \"$key\" in ''|$'\\r'|$'\\n') continue ;; esac\n  printf '%s' \"$key\" >> '{1}'/\"$ORBIX_PANE_ID\"\n  report idle\ndone\n",
            env!("CARGO_BIN_EXE_orbix"),
            answers.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A server with two spawned agents: `agents[0]` is `blocked-one` (tagged with a team) and
/// `agents[1]` is `idle-one`.
struct Rig {
    orbix: SpawnedOrbix,
    base: PathBuf,
    socket_path: PathBuf,
    answers: PathBuf,
    workspace_id: String,
    panes: [String; 2],
}

impl Rig {
    fn start() -> Self {
        let base = unique_test_dir();
        let config_home = base.join("config");
        let runtime_dir = base.join("runtime");
        let socket_path = runtime_dir.join("orbix.sock");
        let answers = base.join("answers");
        write_fake_pi(&base.join("bin"), &answers);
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
        let spawn = |name: &str, team: Option<&str>| {
            let mut args = vec!["agent", "spawn", name, "--kind", "pi"];
            if let Some(team) = team {
                args.extend(["--team", team]);
            }
            args.extend(["--timeout", "8000"]);
            run_cli_json_with_env(&socket_path, &args, &caller)["result"]["pane"]["pane_id"]
                .as_str()
                .unwrap()
                .to_string()
        };
        Self {
            orbix,
            socket_path: socket_path.clone(),
            workspace_id: created["result"]["workspace"]["workspace_id"]
                .as_str()
                .unwrap()
                .to_string(),
            panes: [spawn("blocked-one", Some(TEAM)), spawn("idle-one", None)],
            base,
            answers,
        }
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        run_cli_with_env(&self.socket_path, args, &[])
    }

    fn run_json(&self, args: &[&str]) -> serde_json::Value {
        parse_cli_json_output(args, self.run(args))
    }

    fn report(&self, pane: &str, state: &str) {
        assert!(run_cli(
            &self.socket_path,
            &[
                "pane",
                "report-agent",
                pane,
                "--source",
                "custom:fake-pi",
                "--agent",
                "pi",
                "--state",
                state,
            ],
        )
        .status
        .success());
    }

    fn status(&self, target: &str) -> String {
        self.run_json(&["agent", "get", target])["result"]["agent"]["agent_status"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// The keys typed into the agent in `pane` so far.
    fn answered(&self, pane: &str) -> Option<String> {
        fs::read_to_string(self.answers.join(pane)).ok()
    }

    fn cleanup(self) {
        cleanup_spawned_orbix(self.orbix, self.base);
    }
}

#[test]
fn approvals_list_shows_only_blocked_agents_and_answer_unblocks_them() {
    let rig = Rig::start();
    let blocked_pane = &rig.panes[0];
    let idle_pane = &rig.panes[1];
    rig.report(blocked_pane, "blocked");

    let listed = rig.run_json(&["approvals", "list", "--json"]);
    assert_eq!(listed["id"], "cli:approvals:list");
    assert_eq!(listed["result"]["type"], "approvals");
    assert_eq!(listed["result"]["count"], 1);
    let approval = &listed["result"]["approvals"][0];
    assert_eq!(approval["name"], "blocked-one");
    assert_eq!(approval["pane_id"], blocked_pane.as_str());
    assert_eq!(approval["kind"], "pi");
    assert_eq!(approval["model"], serde_json::Value::Null);
    assert_eq!(approval["team"], TEAM);
    assert_eq!(approval["workspace_id"], rig.workspace_id.as_str());
    assert_eq!(approval["cwd"], rig.base.to_str().unwrap());
    let excerpt = approval["excerpt"].as_str().unwrap();
    assert!(excerpt.contains("allow the step?"), "{approval}");
    assert!(excerpt.lines().count() <= 12, "{excerpt}");

    // Text output leads with the agent's name and quotes the dialog; the idle agent is absent.
    let text = rig.run(&["approvals", "list"]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        stdout.contains(&format!("blocked-one  {blocked_pane}  pi  team={TEAM}")),
        "{stdout}"
    );
    assert!(
        stdout.contains("  fake dialog: allow the step?"),
        "{stdout}"
    );
    assert!(!stdout.contains("idle-one"), "{stdout}");

    // Filters narrow the queue, and an empty queue is still a success.
    let team = rig.run_json(&["approvals", "list", "--team", TEAM, "--json"]);
    assert_eq!(team["result"]["count"], 1);
    let workspace = rig.run_json(&[
        "approvals",
        "list",
        "--workspace",
        &rig.workspace_id,
        "--json",
    ]);
    assert_eq!(workspace["result"]["count"], 1);
    let elsewhere = rig.run_json(&["approvals", "list", "--workspace", "w99", "--json"]);
    assert_eq!(
        elsewhere["result"],
        serde_json::json!({"type": "approvals", "count": 0, "approvals": []})
    );
    let empty = rig.run(&["approvals", "list", "--team", "nobody"]);
    assert!(empty.status.success());
    assert_eq!(
        String::from_utf8_lossy(&empty.stdout).trim(),
        "no blocked agents"
    );

    // Answering re-checks the state, sends the keys, and the agent leaves `blocked`.
    let answered = rig.run_json(&["approvals", "answer", "blocked-one", "--keys", "y"]);
    assert_eq!(answered["id"], "cli:approvals:answer");
    assert_eq!(
        answered["result"],
        serde_json::json!({
            "type": "approvals_answered",
            "count": 1,
            "results": [{"to": "blocked-one", "ok": true}],
        })
    );
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.status("blocked-one") == "idle"
    ));
    assert_eq!(rig.answered(blocked_pane).as_deref(), Some("y"));
    assert_eq!(
        rig.run_json(&["approvals", "list", "--json"])["result"]["count"],
        0
    );

    // An idle agent is refused with nothing sent, as is an unknown target.
    let idle = rig.run(&["approvals", "answer", "idle-one", "--keys", "y"]);
    assert_eq!(idle.status.code(), Some(1));
    let idle: serde_json::Value = serde_json::from_slice(&idle.stderr).unwrap();
    assert_eq!(idle["id"], "cli:approvals:answer");
    assert_eq!(idle["error"]["code"], "agent_not_blocked");
    assert!(idle["error"]["message"]
        .as_str()
        .unwrap()
        .contains("idle-one"));
    assert!(rig.answered(idle_pane).is_none());
    let missing = rig.run(&["approvals", "answer", "nobody", "--keys", "y"]);
    assert_eq!(missing.status.code(), Some(1));
    let missing: serde_json::Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(missing["error"]["code"], "agent_not_found");

    rig.cleanup();
}

#[test]
fn approvals_wait_times_out_without_a_blocked_agent_and_returns_once_one_appears() {
    let rig = Rig::start();
    let pane = rig.panes[0].clone();

    let started = Instant::now();
    let timed_out = rig.run(&["approvals", "wait", "--timeout", "600"]);
    assert_eq!(timed_out.status.code(), Some(1));
    assert!(started.elapsed() >= Duration::from_millis(600));
    assert!(timed_out.stdout.is_empty());
    let timed_out: serde_json::Value = serde_json::from_slice(&timed_out.stderr).unwrap();
    assert_eq!(timed_out["id"], "cli:approvals:wait");
    assert_eq!(timed_out["error"]["code"], "timeout");

    // An agent that is already blocked is returned at once.
    rig.report(&pane, "blocked");
    let listed = rig.run_json(&["approvals", "wait", "--json"]);
    assert_eq!(listed["id"], "cli:approvals:wait");
    assert_eq!(listed["result"]["count"], 1);
    assert_eq!(listed["result"]["approvals"][0]["name"], "blocked-one");

    // One that becomes blocked later is found by a later poll, not a busy loop.
    rig.report(&pane, "idle");
    let socket_path = rig.socket_path.clone();
    let blocker = thread::spawn(move || {
        thread::sleep(Duration::from_millis(1200));
        assert!(run_cli(
            &socket_path,
            &[
                "pane",
                "report-agent",
                &pane,
                "--source",
                "custom:fake-pi",
                "--agent",
                "pi",
                "--state",
                "blocked",
            ],
        )
        .status
        .success());
    });
    let started = Instant::now();
    let waited = rig.run(&["approvals", "wait", "--timeout", "15000", "--team", TEAM]);
    blocker.join().unwrap();
    assert!(
        waited.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&waited.stderr)
    );
    assert!(started.elapsed() >= Duration::from_millis(1200));
    let stdout = String::from_utf8_lossy(&waited.stdout);
    assert!(
        stdout.contains("blocked-one") && stdout.contains("allow the step?"),
        "{stdout}"
    );

    rig.cleanup();
}

#[test]
fn approvals_answer_all_requires_explicit_input_and_answers_exactly_the_blocked_agents() {
    let rig = Rig::start();
    let blocked_pane = &rig.panes[0];
    let idle_pane = &rig.panes[1];
    rig.report(blocked_pane, "blocked");

    // Batch has no default answer: a usage error, and nothing is sent.
    let usage = rig.run(&["approvals", "answer", "--all"]);
    assert_eq!(usage.status.code(), Some(2));
    assert!(usage.stdout.is_empty());
    let stderr = String::from_utf8_lossy(&usage.stderr);
    assert!(
        stderr.contains("--keys") && stderr.contains("--text"),
        "{stderr}"
    );
    assert!(rig.answered(blocked_pane).is_none() && rig.answered(idle_pane).is_none());

    // Exactly the blocked agents get the same answer; the idle one is not touched.
    let answered = rig.run_json(&["approvals", "answer", "--all", "--keys", "y"]);
    assert_eq!(
        answered["result"],
        serde_json::json!({
            "type": "approvals_answered",
            "count": 1,
            "results": [{"to": "blocked-one", "ok": true}],
        })
    );
    // The fake records each key and then reports idle; wait for both before re-blocking it.
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.answered(blocked_pane).as_deref() == Some("y")
    ));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.status("blocked-one") == "idle"
    ));
    assert!(rig.answered(idle_pane).is_none());

    // A target that fails is reported without stopping the others or failing the command:
    // the server rejects every key before writing any of them.
    rig.report(blocked_pane, "blocked");
    rig.report(idle_pane, "blocked");
    let invalid = rig.run_json(&["approvals", "answer", "--all", "--keys", "y,bogus"]);
    assert_eq!(invalid["result"]["type"], "approvals_answered");
    assert_eq!(invalid["result"]["count"], 0);
    let results = invalid["result"]["results"].as_array().unwrap();
    assert_eq!(results.len(), 2, "{results:?}");
    for result in results {
        assert_eq!(result["ok"], false);
        assert_eq!(result["error"]["code"], "invalid_key", "{result}");
    }
    assert_eq!(rig.answered(blocked_pane).as_deref(), Some("y"));
    assert!(rig.answered(idle_pane).is_none());

    // Filters narrow the batch, and text is typed through the key path key by key.
    let nobody = rig.run_json(&[
        "approvals",
        "answer",
        "--all",
        "--team",
        "nobody",
        "--keys",
        "n",
    ]);
    assert_eq!(
        nobody["result"],
        serde_json::json!({"type": "approvals_answered", "count": 0, "results": []})
    );
    assert!(rig.answered(idle_pane).is_none());
    let text = rig.run_json(&["approvals", "answer", "--all", "--text", "yes, please"]);
    assert_eq!(text["result"]["count"], 2, "{}", text["result"]);
    assert_eq!(
        text["result"]["results"],
        serde_json::json!([
            {"to": "blocked-one", "ok": true},
            {"to": "idle-one", "ok": true},
        ])
    );
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || {
            rig.answered(blocked_pane).as_deref() == Some("yyes, please")
                && rig.answered(idle_pane).as_deref() == Some("yes, please")
        }
    ));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.status("blocked-one") == "idle" && rig.status("idle-one") == "idle"
    ));

    rig.cleanup();
}
