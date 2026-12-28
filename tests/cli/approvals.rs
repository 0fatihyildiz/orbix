use super::harness::*;

const TEAM: &str = "backend";

/// A Claude Code Bash approval, in the shape `claude.toml` matches: the tool
/// header, the question, and the numbered options with the cursor on the first.
pub(super) const CLAUDE_BASH_DIALOG: &str = "Bash(git status)\n  ⎿  Will run 1 command\n\nDo you want to proceed?\n❯ 1. Yes\n  2. Yes, and don't ask again for: git status\n  3. No, and tell Claude what to do differently (esc)\n";
/// The same dialog for a web fetch, which no `bash` rule covers.
const CLAUDE_WEB_DIALOG: &str =
    "WebFetch(https://example.invalid)\n\nDo you want to proceed?\n❯ 1. Yes\n  2. No\n";
/// A permission dialog without a tool header: the catalog refuses to name it.
const CLAUDE_HEADERLESS_DIALOG: &str =
    "Do you want to proceed?\n❯ 1. Yes\n  2. No, and tell Claude what to do differently (esc)\n";

pub(super) const PLAIN_PI_DIALOG: &str = "fake dialog: allow the step?\n";

/// Fake agents that answer like a dialog: each reports idle, clears the launch
/// line off its screen, prints the dialog file named by its first argument
/// (`<dialogs>/<id>`), then records every key press under `<answers>/<pane id>`
/// (Enter is dropped), clears its screen, and reports idle again, so one key is
/// enough to leave `blocked`. The idle report comes first so screen detection,
/// not the report, is what marks the dialog `blocked`.
pub(super) fn write_fake_agents(bin: &Path, answers: &Path, dialogs: &Path, kinds: &[&str]) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    fs::create_dir_all(answers).unwrap();
    fs::create_dir_all(dialogs).unwrap();
    for kind in kinds {
        let fake = bin.join(kind);
        fs::write(
            &fake,
            format!(
                "#!/bin/bash\nexport ORBIX_AGENT={kind}\nreport() {{ '{orbix}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-{kind} --agent {kind} --state \"$1\" >/dev/null 2>&1; }}\nreport idle\nprintf '\\033[2J\\033[H'\ncat '{dialogs}'/\"$1\"\nwhile IFS= read -r -n 1 key; do\n  case \"$key\" in ''|$'\\r'|$'\\n') continue ;; esac\n  printf '%s' \"$key\" >> '{answers}'/\"$ORBIX_PANE_ID\"\n  printf '\\033[2J\\033[H'\n  report idle\ndone\n",
                kind = kind,
                orbix = env!("CARGO_BIN_EXE_orbix"),
                dialogs = dialogs.display(),
                answers = answers.display(),
            ),
        )
        .unwrap();
        fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

/// A server whose fake agents come from `kinds`; `Rig::start` gives `pi`
/// agents `blocked-one` (tagged with a team) and `idle-one`.
struct Rig {
    orbix: SpawnedOrbix,
    base: PathBuf,
    socket_path: PathBuf,
    answers: PathBuf,
    dialogs: PathBuf,
    workspace_id: String,
    /// The pane the workspace was created with; spawns are called from it.
    lead_pane: String,
    panes: Vec<String>,
}

impl Rig {
    fn start() -> Self {
        let mut rig = Self::start_with("onboarding = false\n", &["pi"]);
        rig.panes = vec![
            rig.spawn_with_dialog("blocked-one", "pi", PLAIN_PI_DIALOG, Some(TEAM)),
            rig.spawn_with_dialog("idle-one", "pi", PLAIN_PI_DIALOG, None),
        ];
        rig
    }

    fn start_with(config_toml: &str, kinds: &[&str]) -> Self {
        let base = unique_test_dir();
        let config_home = base.join("config");
        let runtime_dir = base.join("runtime");
        let socket_path = runtime_dir.join("orbix.sock");
        let answers = base.join("answers");
        let dialogs = base.join("dialogs");
        write_fake_agents(&base.join("bin"), &answers, &dialogs, kinds);
        let orbix = spawn_orbix_with_bin_ahead(
            &config_home,
            &runtime_dir,
            &socket_path,
            &base.join("bin"),
            config_toml,
        );
        wait_for_socket(&socket_path, Duration::from_secs(5));
        let created = run_cli_json(
            &socket_path,
            &["workspace", "create", "--cwd", base.to_str().unwrap()],
        );
        Self {
            orbix,
            socket_path: socket_path.clone(),
            workspace_id: created["result"]["workspace"]["workspace_id"]
                .as_str()
                .unwrap()
                .to_string(),
            lead_pane: created["result"]["root_pane"]["pane_id"]
                .as_str()
                .unwrap()
                .to_string(),
            panes: Vec::new(),
            base,
            answers,
            dialogs,
        }
    }

    /// Starts a named agent of `kind` that prints `dialog` when it starts, in a
    /// new pane, and returns the pane id. The dialog travels as the agent's
    /// argument, so a fake never reads another agent's dialog.
    fn spawn_with_dialog(
        &self,
        name: &str,
        kind: &str,
        dialog: &str,
        team: Option<&str>,
    ) -> String {
        // These dialogs are read off a terminal; `auto` would take the fake
        // `claude`'s native tier instead.
        let mut args = vec!["agent", "spawn", name, "--kind", kind, "--driver", "pty"];
        if let Some(team) = team {
            args.extend(["--team", team]);
        }
        args.extend(["--timeout", "8000", "--", name]);
        fs::write(self.dialogs.join(name), dialog).unwrap();
        // Called from the lead pane, as a lead agent would, so the worker
        // inherits a subset of its grants.
        let caller = [("ORBIX_PANE_ID", self.lead_pane.as_str())];
        run_cli_json_with_env(&self.socket_path, &args, &caller)["result"]["pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    fn run(&self, args: &[&str]) -> std::process::Output {
        run_cli_with_env(&self.socket_path, args, &[])
    }

    fn run_json(&self, args: &[&str]) -> serde_json::Value {
        parse_cli_json_output(args, self.run(args))
    }

    /// Reports `pane`'s fake `kind` agent in `state`, from the source it reports with.
    fn report(&self, pane: &str, kind: &str, state: &str) {
        assert!(run_cli(
            &self.socket_path,
            &[
                "pane",
                "report-agent",
                pane,
                "--source",
                &format!("custom:fake-{kind}"),
                "--agent",
                kind,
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

    /// Journal records of the given method, from the server's state directory.
    fn journal(&self, method: &str) -> Vec<serde_json::Value> {
        let path = self
            .base
            .join("runtime")
            .join("state")
            .join(app_dir_name())
            .join("audit.jsonl");
        fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .filter(|record: &serde_json::Value| record["method"] == method)
            .collect()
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
    rig.report(blocked_pane, "pi", "blocked");
    // The fake prints its dialog after its idle report, and the server renders it
    // asynchronously: wait for the screen the list reads instead of assuming it is there.
    assert!(
        wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
            rig.run_json(&["approvals", "list", "--json"])["result"]["approvals"][0]["excerpt"]
                .as_str()
                .is_some_and(|excerpt| excerpt.contains("allow the step?"))
        }),
        "the blocked agent's dialog never reached its screen"
    );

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
    // The catalog does not name a pi dialog, and pi has no answer keys of its own.
    assert_eq!(approval["class"], serde_json::Value::Null, "{approval}");
    assert_eq!(
        approval["answer_keys"],
        serde_json::Value::Null,
        "{approval}"
    );
    let blocked_for_ms = approval["blocked_for_ms"].as_u64().unwrap();
    assert!(
        blocked_for_ms < 60_000,
        "blocked just now: {blocked_for_ms}"
    );

    // Text output leads with the agent's name, quotes the dialog, and shows the age; the
    // idle agent is absent.
    let text = rig.run(&["approvals", "list"]);
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(
        stdout.contains(&format!("blocked-one  {blocked_pane}  pi  team={TEAM}")),
        "{stdout}"
    );
    assert!(stdout.contains("  blocked="), "{stdout}");
    assert!(!stdout.contains("class="), "{stdout}");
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
    // One answer is one journal line, with the keys it sent.
    let records = rig.journal("approvals.answer");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["params"]["target"], "blocked-one");
    assert_eq!(records[0]["params"]["keys"], serde_json::json!(["y"]));
    assert_eq!(records[0]["actor"]["kind"], "user");
    assert!(
        rig.journal("approvals.list").is_empty(),
        "reads are not journaled"
    );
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
    rig.report(&pane, "pi", "blocked");
    let listed = rig.run_json(&["approvals", "wait", "--json"]);
    assert_eq!(listed["id"], "cli:approvals:wait");
    assert_eq!(listed["result"]["count"], 1);
    assert_eq!(listed["result"]["approvals"][0]["name"], "blocked-one");

    // One that becomes blocked later is found by a later poll, not a busy loop.
    rig.report(&pane, "pi", "idle");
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
    rig.report(blocked_pane, "pi", "blocked");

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
    rig.report(blocked_pane, "pi", "blocked");
    rig.report(idle_pane, "pi", "blocked");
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

/// Three fakes under `config_toml`: `git-worker` and `web-worker` are claude
/// agents printing `git_dialog` and `web_dialog`, `pi-one` a pi agent printing
/// `pi_dialog`. The panes are returned in that order once every screen holds
/// its dialog. A Claude Code dialog is also what screen detection blocks on, so
/// a claude agent turns `blocked` by itself as soon as it prints one.
fn classified_rig(
    config_toml: &str,
    git_dialog: &str,
    web_dialog: &str,
    pi_dialog: &str,
) -> (Rig, String, String, String) {
    // Three side-by-side panes would wrap the dialogs; a wide headless terminal keeps
    // every line of every dialog intact on its pane, where the catalog reads it.
    let rig = Rig::start_with(
        &format!("{config_toml}[server]\nheadless_cols = 300\nheadless_rows = 80\n"),
        &["claude", "pi"],
    );
    let git = rig.spawn_with_dialog("git-worker", "claude", git_dialog, None);
    let web = rig.spawn_with_dialog("web-worker", "claude", web_dialog, None);
    let pi = rig.spawn_with_dialog("pi-one", "pi", pi_dialog, None);
    let screen_shows = |pane: &str, first_line: &str| {
        let read = run_cli(
            &rig.socket_path,
            &["agent", "read", pane, "--source", "detection"],
        );
        read.status.success() && String::from_utf8_lossy(&read.stdout).contains(first_line)
    };
    // Under `auto_answer` the policy may answer a dialog and clear the screen before
    // this test looks; an answered agent counts as settled too.
    let settled = |pane: &str, first_line: &str| {
        screen_shows(pane, first_line) || rig.answers.join(pane).exists()
    };
    let shown = wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
        settled(&git, git_dialog.lines().next().unwrap_or_default())
            && settled(&web, web_dialog.lines().next().unwrap_or_default())
            && settled(&pi, pi_dialog.lines().next().unwrap_or_default())
    });
    assert!(
        shown,
        "every fake prints its dialog: {}",
        [(&git, &rig), (&web, &rig), (&pi, &rig)]
            .map(|(pane, rig)| {
                let read = run_cli(
                    &rig.socket_path,
                    &["agent", "read", pane, "--source", "detection"],
                );
                format!(
                    "{pane} (exit {:?}): {}{}",
                    read.status.code(),
                    String::from_utf8_lossy(&read.stdout),
                    String::from_utf8_lossy(&read.stderr)
                )
            })
            .join("\n")
    );
    (rig, git, web, pi)
}

#[test]
fn approvals_policy_auto_answers_a_classified_dialog_and_journals_the_rule() {
    let (rig, git, web, _pi) = classified_rig(
        "[approvals]\nauto_answer = true\n[approvals.policy.claude]\nallow = [\"bash:git\"]\n",
        CLAUDE_BASH_DIALOG,
        CLAUDE_WEB_DIALOG,
        PLAIN_PI_DIALOG,
    );
    // Detection blocks the agent as soon as the dialog is on screen; the policy then
    // answers the allowed class with the kind's yes key, once, and the agent settles.
    // The web dialog is reported blocked like any agent waiting on a human would be.
    rig.report(&web, "claude", "blocked");
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.answered(&git).as_deref() == Some("1")
    ));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.status("git-worker") == "idle"
    ));
    assert_eq!(
        rig.answered(&git).as_deref(),
        Some("1"),
        "answered exactly once"
    );
    // The web dialog matches no rule and waits for the human.
    assert!(rig.answered(&web).is_none());
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.status("web-worker") == "blocked"
    ));

    let listed = rig.run_json(&["approvals", "list", "--json"]);
    assert_eq!(listed["result"]["count"], 1, "{}", listed["result"]);
    assert_eq!(listed["result"]["approvals"][0]["name"], "web-worker");
    assert_eq!(listed["result"]["approvals"][0]["class"], "web");

    // One journal line, naming the rule that answered.
    let records = rig.journal("approvals.auto_answer");
    assert_eq!(records.len(), 1, "{records:?}");
    let record = &records[0];
    assert_eq!(record["actor"]["kind"], "user");
    assert_eq!(record["outcome"], "ok");
    let params = &record["params"];
    assert_eq!(params["target"], git.as_str());
    assert_eq!(params["kind"], "claude");
    assert_eq!(params["class"], "bash:git");
    assert_eq!(params["rule"], "approvals.policy.claude.allow[bash:git]");
    assert_eq!(params["answer"], "yes");
    assert_eq!(params["keys"], serde_json::json!(["1"]));
    // The dialog itself is summarized like every free text in the journal.
    assert!(params["text"]["sha256"].is_string(), "{params}");
    assert!(params["text"]["redacted_preview"]
        .as_str()
        .unwrap()
        .contains("Do you want to proceed?"));

    rig.cleanup();
}

#[test]
fn approvals_policy_leaves_unrecognized_dialogs_blocked() {
    // Even with `default = "allow"`: a dialog the catalog cannot name is never
    // answered, whichever kind prints it.
    let (rig, git, _web, pi) = classified_rig(
        "[approvals]\nauto_answer = true\n[approvals.policy.claude]\nallow = [\"bash:git\"]\ndefault = \"allow\"\n",
        CLAUDE_HEADERLESS_DIALOG,
        CLAUDE_WEB_DIALOG,
        CLAUDE_BASH_DIALOG,
    );
    rig.report(&git, "claude", "blocked");
    rig.report(&pi, "pi", "blocked");
    thread::sleep(Duration::from_millis(600));
    assert_eq!(rig.status("git-worker"), "blocked");
    assert_eq!(rig.status("pi-one"), "blocked");
    assert!(rig.answered(&git).is_none() && rig.answered(&pi).is_none());
    assert!(rig.journal("approvals.auto_answer").is_empty());
    let listed = rig.run_json(&["approvals", "list", "--json"]);
    assert_eq!(listed["result"]["count"], 2, "{}", listed["result"]);
    for approval in listed["result"]["approvals"].as_array().unwrap() {
        assert_eq!(approval["class"], serde_json::Value::Null, "{approval}");
    }

    rig.cleanup();
}

#[test]
fn approvals_policy_stays_off_until_auto_answer_is_set() {
    let (rig, git, _web, _pi) = classified_rig(
        "[approvals.policy.claude]\nallow = [\"bash:git\"]\n",
        CLAUDE_BASH_DIALOG,
        CLAUDE_WEB_DIALOG,
        PLAIN_PI_DIALOG,
    );
    rig.report(&git, "claude", "blocked");
    thread::sleep(Duration::from_millis(600));
    assert_eq!(rig.status("git-worker"), "blocked");
    assert!(rig.answered(&git).is_none());
    assert!(rig.journal("approvals.auto_answer").is_empty());
    // The matching rule still shows in the list, so the human can see the class.
    let listed = rig.run_json(&["approvals", "list", "--json"]);
    assert_eq!(listed["result"]["approvals"][0]["class"], "bash:git");

    rig.cleanup();
}

#[test]
fn approvals_answer_yes_no_and_class_use_the_kind_keys_and_the_dialog_class() {
    let (rig, git, web, pi) = classified_rig(
        "onboarding = false\n",
        CLAUDE_BASH_DIALOG,
        CLAUDE_WEB_DIALOG,
        PLAIN_PI_DIALOG,
    );
    rig.report(&git, "claude", "blocked");
    rig.report(&web, "claude", "blocked");
    rig.report(&pi, "pi", "blocked");

    // The list names each dialog's class and the keys the kind answers with.
    let listed = rig.run_json(&["approvals", "list", "--json"]);
    let approvals = listed["result"]["approvals"].as_array().unwrap().clone();
    let by_name = |name: &str| {
        approvals
            .iter()
            .find(|approval| approval["name"] == name)
            .unwrap_or_else(|| panic!("{name} in {approvals:?}"))
    };
    assert_eq!(by_name("git-worker")["class"], "bash:git");
    assert_eq!(
        by_name("git-worker")["answer_keys"],
        serde_json::json!({"yes": ["1"], "no": ["3"]})
    );
    assert_eq!(by_name("web-worker")["class"], "web");
    assert_eq!(by_name("pi-one")["class"], serde_json::Value::Null);
    assert_eq!(by_name("pi-one")["answer_keys"], serde_json::Value::Null);
    let list = rig.run(&["approvals", "list"]);
    let text = String::from_utf8_lossy(&list.stdout);
    assert!(
        text.contains(&format!("git-worker  {git}  claude  class=bash:git")),
        "{text}"
    );

    // --yes sends the kind's own yes key; --no its no key.
    let yes = rig.run_json(&["approvals", "answer", "git-worker", "--yes"]);
    assert_eq!(yes["result"]["count"], 1);
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.answered(&git).as_deref() == Some("1")
    ));
    let no = rig.run_json(&[
        "approvals",
        "answer",
        "web-worker",
        "--no",
        "--class",
        "web",
    ]);
    assert_eq!(no["result"]["count"], 1, "{no}");
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.answered(&web).as_deref() == Some("3")
    ));

    // A class precondition refuses a dialog of another class with nothing sent.
    let changed = rig.run(&[
        "approvals",
        "answer",
        "pi-one",
        "--keys",
        "y",
        "--class",
        "edit",
    ]);
    assert_eq!(changed.status.code(), Some(1));
    let changed: serde_json::Value = serde_json::from_slice(&changed.stderr).unwrap();
    assert_eq!(changed["error"]["code"], "approval_dialog_changed");
    assert!(changed["error"]["message"]
        .as_str()
        .unwrap()
        .contains("no longer a edit approval"));
    assert!(rig.answered(&pi).is_none());

    // A kind without answer keys is refused for --yes, and still takes explicit keys.
    let unsupported = rig.run(&["approvals", "answer", "pi-one", "--yes"]);
    assert_eq!(unsupported.status.code(), Some(1));
    let unsupported: serde_json::Value = serde_json::from_slice(&unsupported.stderr).unwrap();
    assert_eq!(unsupported["error"]["code"], "approval_answer_unsupported");
    assert!(rig.answered(&pi).is_none());
    let keys = rig.run_json(&["approvals", "answer", "pi-one", "--keys", "y"]);
    assert_eq!(keys["result"]["count"], 1);
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.answered(&pi).as_deref() == Some("y")
    ));
    // Every answer is one journal line, whichever way it was spelled, and so is
    // every refusal: the journal records attempts.
    let journal = rig.journal("approvals.answer");
    assert_eq!(journal.len(), 5, "{journal:?}");
    let outcomes: Vec<&str> = journal
        .iter()
        .map(|record| record["outcome"].as_str().unwrap())
        .collect();
    assert_eq!(outcomes, ["ok", "ok", "error", "error", "ok"]);
    assert_eq!(journal[2]["error"], "approval_dialog_changed");
    assert_eq!(journal[3]["error"], "approval_answer_unsupported");

    rig.cleanup();
}

#[test]
fn approvals_answer_all_yes_answers_only_the_class_named() {
    let (rig, git, web, _pi) = classified_rig(
        "onboarding = false\n",
        CLAUDE_BASH_DIALOG,
        CLAUDE_WEB_DIALOG,
        PLAIN_PI_DIALOG,
    );
    rig.report(&git, "claude", "blocked");
    rig.report(&web, "claude", "blocked");
    let answered = rig.run_json(&[
        "approvals",
        "answer",
        "--all",
        "--yes",
        "--class",
        "bash:git",
    ]);
    assert_eq!(
        answered["result"],
        serde_json::json!({
            "type": "approvals_answered",
            "count": 1,
            "results": [{"to": "git-worker", "ok": true}],
        })
    );
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || rig.answered(&git).as_deref() == Some("1")
    ));
    assert!(rig.answered(&web).is_none());
    assert_eq!(rig.status("web-worker"), "blocked");

    rig.cleanup();
}

#[test]
fn approvals_classes_list_the_catalog() {
    // Classes are compiled into the binary: no server is needed.
    let socket = PathBuf::from("/nonexistent/orbix.sock");
    let text = run_cli(&socket, &["approvals", "classes"]);
    assert!(text.status.success());
    let stdout = String::from_utf8_lossy(&text.stdout);
    assert!(stdout.starts_with("claude  yes=1  no=3\n"), "{stdout}");
    assert!(
        stdout.contains("  bash:<program>  Bash command whose plain segments all start with <program>, like bash:git\n"),
        "{stdout}"
    );
    assert!(stdout.contains("  edit  File edit"), "{stdout}");
    assert!(stdout.contains("codex  yes=enter  no=none\n"), "{stdout}");
    assert!(
        stdout.contains("  trust-folder  Folder trust dialog"),
        "{stdout}"
    );

    let json = run_cli_json(&socket, &["approvals", "classes", "--json"]);
    assert_eq!(json["id"], "cli:approvals:classes");
    assert_eq!(json["result"]["type"], "approval_classes");
    let kinds = json["result"]["kinds"].as_array().unwrap();
    assert_eq!(kinds.len(), 2);
    assert_eq!(kinds[0]["kind"], "claude");
    assert_eq!(kinds[0]["yes"], serde_json::json!(["1"]));
    assert_eq!(kinds[0]["no"], serde_json::json!(["3"]));
    assert_eq!(kinds[0]["classes"][0]["id"], "bash:<program>");
    assert_eq!(kinds[0]["classes"].as_array().unwrap().len(), 6);
    assert_eq!(kinds[1]["kind"], "codex");
    assert_eq!(kinds[1]["no"], serde_json::json!([]));

    let codex = run_cli(&socket, &["approvals", "classes", "--kind", "codex"]);
    let stdout = String::from_utf8_lossy(&codex.stdout);
    assert!(
        stdout.contains("codex") && !stdout.contains("claude"),
        "{stdout}"
    );
    let unknown = run_cli(&socket, &["approvals", "classes", "--kind", "pi"]);
    assert_eq!(unknown.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&unknown.stderr)
        .contains("no dialog classes are known for kind \"pi\""));
}

/// A fake Claude Code with three timings the policy has to keep up with. `late`
/// prints the dialog's header, reports blocked, and renders the question and
/// numbered options a second later; `again` clears the dialog on the first key,
/// stays idle longer than the answer memory, and shows the same dialog again;
/// `spinner` redraws the dialog with a changing line ten times a second for
/// six seconds, then leaves it on screen unchanged.
fn write_timing_claude(bin: &Path, answers: &Path, dialogs: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    fs::create_dir_all(answers).unwrap();
    fs::create_dir_all(dialogs).unwrap();
    let fake = bin.join("claude");
    fs::write(
        &fake,
        format!(
            "#!/bin/bash\nexport ORBIX_AGENT=claude\nreport() {{ '{orbix}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-claude --agent claude --state \"$1\" >/dev/null 2>&1; }}\nshow() {{ printf '\\033[2J\\033[H'; cat '{dialogs}'/\"$1\"; }}\nreport idle\nif [ \"$2\" = late ]; then printf '\\033[2J\\033[H'; head -n 3 '{dialogs}'/\"$1\"; report blocked; sleep 1; tail -n +4 '{dialogs}'/\"$1\"; else show \"$1\"; fi\nif [ \"$2\" = spinner ]; then i=0; while [ $i -lt 60 ]; do printf '\\033[2J\\033[H'; cat '{dialogs}'/\"$1\"; printf 'elapsed %s\\n' \"$i\"; i=$((i+1)); sleep 0.1; done; show \"$1\"; fi\nwhile IFS= read -r -n 1 key; do\n  case \"$key\" in ''|$'\\r'|$'\\n') continue ;; esac\n  printf '%s' \"$key\" >> '{answers}'/\"$ORBIX_PANE_ID\"\n  printf '\\033[2J\\033[H'\n  if [ \"$2\" = again ]; then report idle; sleep 2.5; show \"$1\"; report blocked; else report idle; fi\ndone\n",
            orbix = env!("CARGO_BIN_EXE_orbix"),
            dialogs = dialogs.display(),
            answers = answers.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A server with the timing fake claude and its one pane.
fn timing_rig(config_toml: &str) -> Rig {
    let rig = Rig::start_with(
        &format!("{config_toml}[server]\nheadless_cols = 300\nheadless_rows = 80\n"),
        &["claude"],
    );
    fs::remove_file(rig.base.join("bin").join("claude")).unwrap();
    write_timing_claude(
        &rig.base.join("bin"),
        &rig.answers,
        &rig.base.join("dialogs"),
    );
    rig
}

/// Starts a named claude agent printing the Bash dialog with the fake's
/// `timing`, and returns its pane. A start whose agent is blocked before it is
/// ready keeps the pane and the name, so the pane is looked up by name.
fn timing_spawn(rig: &Rig, name: &str, timing: &str) -> String {
    fs::write(rig.base.join("dialogs").join(name), CLAUDE_BASH_DIALOG).unwrap();
    let _ = run_cli_with_env(
        &rig.socket_path,
        &[
            "agent",
            "spawn",
            name,
            "--kind",
            "claude",
            "--driver",
            "pty",
            "--timeout",
            "8000",
            "--",
            name,
            timing,
        ],
        &[("ORBIX_PANE_ID", rig.lead_pane.as_str())],
    );
    super::fake_pi::wait_for_agents(&rig.socket_path, &[name])
        .into_iter()
        .next()
        .and_then(|agent| agent["pane_id"].as_str().map(str::to_owned))
        .unwrap()
}

#[test]
fn approvals_policy_answers_a_dialog_whose_options_render_late() {
    let rig = timing_rig(
        "[approvals]\nauto_answer = true\n[approvals.policy.claude]\nallow = [\"bash:git\"]\n",
    );
    let pane = timing_spawn(&rig, "late-worker", "late");
    // Detection fired on the header; the catalog could not name the dialog until
    // the options rendered, and the policy ran again when they did.
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fs::read_to_string(rig.answers.join(&pane))
                .map(|a| a == "1")
                .unwrap_or(false)
        }),
        "the dialog was never answered; answers: {:?}",
        fs::read_to_string(rig.answers.join(&pane)).unwrap_or_default()
    );
    assert_eq!(rig.journal("approvals.auto_answer").len(), 1);
    rig.cleanup();
}

/// A dialog that keeps changing is never answered: the policy acts only on a
/// screen two reads in a row saw unchanged, and answers one blocked episode once.
#[test]
fn approvals_policy_waits_for_a_stable_dialog_and_answers_it_once() {
    let rig = timing_rig(
        "[approvals]\nauto_answer = true\n[approvals.policy.claude]\nallow = [\"bash:git\"]\n",
    );
    let pane = timing_spawn(&rig, "spinner-worker", "spinner");
    // The dialog redraws a changing line for six seconds after the agent spawned.
    std::thread::sleep(Duration::from_secs(2));
    assert!(
        !rig.answers.join(&pane).exists(),
        "a dialog that changes with every read was answered: {:?}",
        fs::read_to_string(rig.answers.join(&pane)).unwrap_or_default()
    );
    // Then it settles and is answered, once.
    assert!(wait_until(
        Duration::from_secs(15),
        Duration::from_millis(50),
        || fs::read_to_string(rig.answers.join(&pane))
            .map(|a| a == "1")
            .unwrap_or(false)
    ));
    std::thread::sleep(Duration::from_secs(2));
    assert_eq!(
        fs::read_to_string(rig.answers.join(&pane)).unwrap_or_default(),
        "1",
        "a settled dialog is answered once per episode"
    );
    assert_eq!(rig.journal("approvals.auto_answer").len(), 1);
    rig.cleanup();
}

#[test]
fn approvals_policy_answers_the_same_dialog_again_after_a_deny() {
    let rig = timing_rig(
        "[approvals]\nauto_answer = true\n[approvals.policy.claude]\ndeny = [\"bash:git\"]\n",
    );
    let pane = timing_spawn(&rig, "again-worker", "again");
    assert!(wait_until(
        Duration::from_secs(10),
        Duration::from_millis(50),
        || fs::read_to_string(rig.answers.join(&pane))
            .map(|a| a == "3")
            .unwrap_or(false)
    ));
    // The fake stays idle past the answer memory, then shows the very same dialog.
    assert!(
        wait_until(Duration::from_secs(12), Duration::from_millis(50), || {
            fs::read_to_string(rig.answers.join(&pane))
                .map(|a| a == "33")
                .unwrap_or(false)
        }),
        "the dialog shown again was not answered again; answers: {:?}",
        fs::read_to_string(rig.answers.join(&pane)).unwrap_or_default()
    );
    assert_eq!(rig.journal("approvals.auto_answer").len(), 2);
    rig.cleanup();
}
