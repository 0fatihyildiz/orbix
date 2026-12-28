//! Structured drivers end to end: a spawn negotiates ACP through the fake
//! `npx` adapter, prompts and permission answers travel over the control
//! channel, and the session survives a restart. The fakes live in
//! `tests/cli/fixtures/drivers`.

use super::fake_pi::{session_file, stop_server};
use super::harness::*;

pub(super) fn adapters(base: &Path) -> (PathBuf, PathBuf) {
    use std::os::unix::fs::PermissionsExt;

    let bin = base.join("bin");
    fs::create_dir_all(&bin).unwrap();
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/cli/fixtures/drivers");
    for (source, name) in [("fake_acp.py", "npx"), ("fake_native.py", "claude")] {
        let target = bin.join(name);
        fs::copy(fixtures.join(source), &target).unwrap();
        fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    }
    // `auto` only counts an npx-backed adapter once its package is installed:
    // the global tree next to `<prefix>/bin/npx`.
    let package = base.join("lib/node_modules/@agentclientprotocol/claude-agent-acp");
    fs::create_dir_all(&package).unwrap();
    fs::write(package.join("package.json"), "{}").unwrap();
    let home = base.join("home");
    fs::create_dir_all(&home).unwrap();
    (bin, home)
}

pub(super) fn spawn_driver_server(
    config_home: &Path,
    runtime_dir: &Path,
    socket_path: &Path,
    bin: &Path,
    home: &Path,
    env: &[(&str, &str)],
) -> SpawnedOrbix {
    let orbix = spawn_orbix_with_bin_ahead_and_env(
        config_home,
        runtime_dir,
        socket_path,
        bin,
        &[
            ("HOME", home.to_str().unwrap()),
            ("FAKE_ACP_SESSIONS", home.join("sessions").to_str().unwrap()),
        ],
        "onboarding = false\n",
    );
    let _ = env;
    wait_for_socket(socket_path, Duration::from_secs(5));
    orbix
}

fn spawn_worker(socket_path: &Path, args: &[&str]) -> serde_json::Value {
    let mut full = vec!["agent", "spawn", "worker", "--kind", "claude"];
    full.extend_from_slice(args);
    full.extend(["--timeout", "15000"]);
    run_cli_json(socket_path, &full)
}

/// Waits until the worker reports `status` with its bridge connected.
fn wait_for_worker(socket_path: &Path, status: &str) -> serde_json::Value {
    let found = wait_until(Duration::from_secs(20), Duration::from_millis(100), || {
        let Ok(agent) = serde_json::from_slice::<serde_json::Value>(
            &run_cli(socket_path, &["agent", "get", "worker"]).stdout,
        ) else {
            return false;
        };
        let agent = &agent["result"]["agent"];
        agent["agent_status"] == status
            && agent["launch_pending"] != true
            && agent["driver"]["connected"] == true
    });
    assert!(found, "worker did not reach {status}");
    run_cli_json(socket_path, &["agent", "get", "worker"])["result"]["agent"].clone()
}

fn agent_read(socket_path: &Path) -> String {
    String::from_utf8_lossy(&run_cli(socket_path, &["agent", "read", "worker"]).stdout).into_owned()
}

fn read_contains(socket_path: &Path, text: &str) -> bool {
    wait_until(Duration::from_secs(15), Duration::from_millis(100), || {
        agent_read(socket_path).contains(text)
    })
}

#[test]
fn agent_spawn_auto_negotiates_acp_and_records_the_tier() {
    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );

    let spawned = spawn_worker(&socket_path, &[]);
    let agent = &spawned["result"]["agent"];
    assert_eq!(agent["agent"], "claude");
    assert_eq!(agent["driver"]["tier"], "acp");
    assert_eq!(agent["driver"]["capabilities"]["permissions"], true);
    assert_eq!(agent["driver"]["capabilities"]["resume"], true);
    assert_eq!(agent["driver"]["capabilities"]["cost"], true);
    assert_eq!(
        spawned["result"]["argv"][1], "driver",
        "the pane runs the bridge: {:?}",
        spawned["result"]["argv"]
    );

    let agent = wait_for_worker(&socket_path, "idle");
    assert_eq!(agent["driver"]["connected"], true);

    run_cli_json(&socket_path, &["agent", "prompt", "worker", "hello there"]);
    assert!(
        read_contains(&socket_path, "done: hello there"),
        "{}",
        agent_read(&socket_path)
    );
    let agent = wait_for_worker(&socket_path, "idle");
    let session = agent["driver"]["session_id"].as_str().unwrap().to_owned();
    assert!(session.starts_with("fake-"), "{session}");
    assert_eq!(agent["driver"]["cost"]["usd"], 0.02);
    assert_eq!(agent["driver"]["cost"]["tokens_in"], 100);
    assert_eq!(agent["driver"]["cost"]["tokens_out"], 20);
    let listed = run_cli_json(&socket_path, &["agent", "list"]);
    assert_eq!(listed["result"]["agents"][0]["driver"]["tier"], "acp");
    let transcript = agent_read(&socket_path);
    assert!(transcript.contains("▸ hello there"), "{transcript}");
    assert!(
        !transcript.contains("\x1b["),
        "agent text carries no escapes"
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_spawn_falls_back_to_pty_without_a_runnable_adapter() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    // A PATH without npx: only the shell tools a launch line needs and a fake
    // `codex` that reports idle like a terminal agent.
    let only = base.join("only");
    fs::create_dir_all(&only).unwrap();
    for (link, target) in [
        ("sh", "/bin/sh"),
        ("env", "/usr/bin/env"),
        ("grep", "/bin/grep"),
    ] {
        std::os::unix::fs::symlink(target, only.join(link)).unwrap();
    }
    let fake_codex = only.join("codex");
    fs::write(
        &fake_codex,
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=codex\n'{}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-codex --agent codex --state idle >/dev/null\nwhile IFS= read -r line; do :; done\n",
            env!("CARGO_BIN_EXE_orbix")
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_codex, fs::Permissions::from_mode(0o755)).unwrap();
    let orbix = spawn_orbix_with_path(&config_home, &runtime_dir, &socket_path, Some(&only));
    wait_for_socket(&socket_path, Duration::from_secs(5));
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );

    let mut full = vec![
        "agent",
        "spawn",
        "worker",
        "--kind",
        "codex",
        "--timeout",
        "15000",
    ];
    let spawned = run_cli_json(&socket_path, &full);
    assert_eq!(spawned["result"]["agent"]["driver"]["tier"], "pty");
    assert_eq!(
        spawned["result"]["agent"]["driver"]["capabilities"]["permissions"],
        false
    );
    full.extend(["--driver", "acp"]);
    full[2] = "other";
    let refused = run_cli(&socket_path, &full);
    let error: serde_json::Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(error["error"]["code"], "driver_unavailable", "{error}");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("not on PATH"));

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_spawn_refuses_an_explicit_tier_the_kind_does_not_have() {
    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );

    let refused = run_cli(
        &socket_path,
        &[
            "agent", "spawn", "worker", "--kind", "pi", "--driver", "acp",
        ],
    );
    let error: serde_json::Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(error["error"]["code"], "driver_unavailable", "{error}");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .contains("pi has no acp driver"));
    // Nothing was left behind: no pane hosts the name.
    let listed = run_cli_json(&socket_path, &["agent", "list"]);
    assert_eq!(listed["result"]["agents"].as_array().unwrap().len(), 0);

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn permission_requests_flow_through_approvals() {
    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    spawn_worker(&socket_path, &["--env", "FAKE_ACP_REQUEST_PERMISSION=1"]);
    wait_for_worker(&socket_path, "idle");

    run_cli_json(&socket_path, &["agent", "prompt", "worker", "rm the build"]);
    let blocked = wait_for_worker(&socket_path, "blocked");
    assert_eq!(blocked["agent_status"], "blocked");

    let listed = run_cli_json(&socket_path, &["approvals", "list", "--json"]);
    let approvals = listed["result"]["approvals"].as_array().unwrap();
    assert_eq!(approvals.len(), 1, "{listed}");
    assert_eq!(approvals[0]["name"], "worker");
    assert_eq!(approvals[0]["excerpt"], "Bash(rm the build)");
    let options = approvals[0]["options"].as_array().unwrap();
    assert_eq!(options.len(), 2);
    assert_eq!(options[0]["id"], "allow");
    assert_eq!(options[0]["kind"], "allow_once");
    assert!(approvals[0].get("answer_keys").is_none());
    let text = run_cli(&socket_path, &["approvals", "list"]);
    assert!(String::from_utf8_lossy(&text.stdout).contains("allow  Allow once  [allow_once]"));

    // Keys are refused: there is no dialog to type into.
    let refused = run_cli(
        &socket_path,
        &["approvals", "answer", "worker", "--keys", "y"],
    );
    let error: serde_json::Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(
        error["error"]["code"], "approval_answer_unsupported",
        "{error}"
    );

    let answered = run_cli_json(
        &socket_path,
        &["approvals", "answer", "worker", "--option", "allow"],
    );
    assert_eq!(answered["result"]["results"][0]["option"], "Allow once");
    assert!(
        read_contains(&socket_path, "done: rm the build"),
        "{}",
        agent_read(&socket_path)
    );
    let transcript = agent_read(&socket_path);
    assert!(transcript.contains("answered: allow"), "{transcript}");
    let agent = wait_for_worker(&socket_path, "idle");
    assert_eq!(agent["agent_status"], "idle");

    // `--yes` picks the agent's allow option.
    run_cli_json(&socket_path, &["agent", "prompt", "worker", "rm it again"]);
    wait_for_worker(&socket_path, "blocked");
    let answered = run_cli_json(&socket_path, &["approvals", "answer", "worker", "--yes"]);
    assert_eq!(answered["result"]["results"][0]["option"], "Allow once");
    assert!(read_contains(&socket_path, "done: rm it again"));

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn interrupt_cancels_the_turn_over_the_protocol() {
    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    spawn_worker(&socket_path, &["--env", "FAKE_ACP_SLOW=1"]);
    wait_for_worker(&socket_path, "idle");

    run_cli_json(&socket_path, &["agent", "prompt", "worker", "keep going"]);
    assert!(read_contains(&socket_path, "working on: keep going"));
    let working = wait_for_worker(&socket_path, "working");
    assert_eq!(working["agent_status"], "working");
    run_cli_json(&socket_path, &["agent", "interrupt", "worker"]);
    assert!(
        read_contains(&socket_path, "stopped: cancelled"),
        "{}",
        agent_read(&socket_path)
    );
    let idle = wait_for_worker(&socket_path, "idle");
    assert_eq!(idle["agent_status"], "idle");

    cleanup_spawned_orbix(orbix, base);
}

/// Interrupting a turn that waits on a permission request must not wedge the
/// agent: the request is resolved (answered `cancelled`, or dropped when the
/// adapter ends the turn itself), the approvals queue empties, and a prompt
/// queued behind the block is delivered once the agent is idle again.
#[test]
fn interrupting_a_blocked_turn_resolves_the_request_and_the_agent_goes_on() {
    for cancel_ends_turn in [false, true] {
        let base = unique_test_dir();
        let (bin, home) = adapters(&base);
        let config_home = base.join("config");
        let runtime_dir = base.join("runtime");
        let socket_path = runtime_dir.join("orbix.sock");
        let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
        run_cli_json(
            &socket_path,
            &["workspace", "create", "--cwd", base.to_str().unwrap()],
        );
        spawn_worker(
            &socket_path,
            &[
                "--env",
                "FAKE_ACP_REQUEST_PERMISSION=1",
                "--env",
                if cancel_ends_turn {
                    "FAKE_ACP_CANCEL_ENDS_TURN=1"
                } else {
                    "FAKE_ACP_CANCEL_ENDS_TURN=0"
                },
            ],
        );
        wait_for_worker(&socket_path, "idle");

        run_cli_json(&socket_path, &["agent", "prompt", "worker", "rm the build"]);
        wait_for_worker(&socket_path, "blocked");
        // A blocked driver takes no turn now: the text could answer the dialog.
        let sent = run_cli_json(
            &socket_path,
            &[
                "agent",
                "send",
                "worker",
                "after the cancel",
                "--mode",
                "queue",
            ],
        );
        assert_eq!(sent["result"]["delivery"], "queued", "{sent}");

        run_cli_json(&socket_path, &["agent", "interrupt", "worker"]);
        // The turn ended, the prompt queued behind the block was delivered at
        // once, and the agent asks again for that one: the approvals queue
        // holds the new request alone, so the interrupted one is gone. (The
        // agent never sits idle in between, which is why this is not a wait
        // for `idle`.)
        let asked_again = wait_until(Duration::from_secs(20), Duration::from_millis(100), || {
            let listed = run_cli_json(&socket_path, &["approvals", "list", "--json"]);
            let approvals = listed["result"]["approvals"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            approvals.len() == 1
                && approvals[0]["excerpt"] == "Bash([message from user] after the cancel)"
        });
        assert!(
            asked_again,
            "cancel_ends_turn={cancel_ends_turn}: the old request lingered or the queued prompt never arrived: {}",
            agent_read(&socket_path)
        );
        assert!(
            read_contains(
                &socket_path,
                "working on: [message from user] after the cancel"
            ),
            "the prompt queued behind the block is delivered: {}",
            agent_read(&socket_path)
        );
        // The agent still asks, and an answer still reaches it.
        wait_for_worker(&socket_path, "blocked");
        run_cli_json(
            &socket_path,
            &["approvals", "answer", "worker", "--option", "allow"],
        );
        assert!(
            read_contains(&socket_path, "done: [message from user] after the cancel"),
            "{}",
            agent_read(&socket_path)
        );
        wait_for_worker(&socket_path, "idle");

        cleanup_spawned_orbix(orbix, base);
    }
}

#[test]
fn agent_send_reaches_a_structured_driver_as_a_turn_in_every_mode() {
    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    spawn_worker(&socket_path, &["--env", "FAKE_ACP_SLOW=1"]);
    wait_for_worker(&socket_path, "idle");
    run_cli_json(&socket_path, &["agent", "prompt", "worker", "keep going"]);
    assert!(read_contains(&socket_path, "working on: keep going"));

    // A working bridge takes every mode now: the bridge holds the turns.
    for (mode, text) in [
        ("steer", "steer note"),
        ("hook", "hook note"),
        ("queue", "queue note"),
    ] {
        let sent = run_cli_json(
            &socket_path,
            &["agent", "send", "worker", text, "--mode", mode],
        );
        assert_eq!(sent["result"]["delivery"], "injected", "{sent}");
    }
    for text in ["steer note", "hook note", "queue note"] {
        run_cli_json(&socket_path, &["agent", "interrupt", "worker"]);
        // The mailbox fences mail from the user with a header.
        assert!(
            read_contains(
                &socket_path,
                &format!("working on: [message from user] {text}")
            ),
            "{}",
            agent_read(&socket_path)
        );
    }

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn the_native_tier_runs_claude_stream_json() {
    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );

    let spawned = spawn_worker(&socket_path, &["--driver", "native", "--model", "sonnet"]);
    assert_eq!(spawned["result"]["agent"]["driver"]["tier"], "native");
    assert_eq!(
        spawned["result"]["agent"]["driver"]["capabilities"]["permissions"],
        false
    );
    assert_eq!(spawned["result"]["agent"]["model"], "sonnet");
    let agent = wait_for_worker(&socket_path, "idle");
    let session_id = agent["driver"]["session_id"]
        .as_str()
        .unwrap_or_else(|| panic!("no native session id: {agent}"));
    assert!(session_id.starts_with("fake-native-"), "{agent}");

    run_cli_json(&socket_path, &["agent", "prompt", "worker", "sum it up"]);
    assert!(
        read_contains(&socket_path, "native done: sum it up"),
        "{}",
        agent_read(&socket_path)
    );
    let agent = wait_for_worker(&socket_path, "idle");
    assert_eq!(agent["driver"]["cost"]["usd"], 0.0123);
    assert_eq!(agent["driver"]["cost"]["model"], "sonnet");
    let transcript = agent_read(&socket_path);
    assert!(transcript.contains("Bash(echo sum it up)"), "{transcript}");
    assert!(
        transcript.contains("✓ Bash(echo sum it up)"),
        "{transcript}"
    );
    assert!(
        transcript.contains("native done: sum it up"),
        "{transcript}"
    );
    let args = fs::read_to_string(home.join("orbix-fake-native-args")).unwrap();
    assert!(args.contains("\"--model\", \"sonnet\""), "{args}");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn the_session_is_loaded_after_a_restart() {
    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    spawn_worker(&socket_path, &[]);
    wait_for_worker(&socket_path, "idle");
    run_cli_json(
        &socket_path,
        &["agent", "prompt", "worker", "remember this"],
    );
    let agent = wait_for_worker(&socket_path, "idle");
    let session = agent["driver"]["session_id"].as_str().unwrap().to_owned();
    assert!(read_contains(&socket_path, "done: remember this"));
    // Let the session save carry the session id.
    wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
        fs::read_to_string(session_file(&config_home))
            .map(|snapshot| snapshot.contains(&session))
            .unwrap_or(false)
    });

    stop_server(orbix, &socket_path);
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    let agent = wait_for_worker(&socket_path, "idle");
    assert_eq!(agent["driver"]["tier"], "acp");
    assert_eq!(agent["driver"]["session_id"], session);
    assert!(
        read_contains(&socket_path, "replayed: remember this"),
        "{}",
        agent_read(&socket_path)
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn agent_start_defaults_to_the_terminal_and_takes_the_flag() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=pi\n'{}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state idle >/dev/null\nwhile IFS= read -r line; do :; done\n",
            env!("CARGO_BIN_EXE_orbix")
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();

    let started = run_cli_json(
        &socket_path,
        &[
            "agent",
            "start",
            "terminal",
            "--kind",
            "pi",
            "--pane",
            pane_id,
            "--timeout",
            "8000",
        ],
    );
    assert_eq!(started["result"]["agent"]["driver"]["tier"], "pty");
    assert_eq!(
        started["result"]["agent"]["driver"]["capabilities"]["permissions"],
        false
    );

    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"].as_str().unwrap();
    let started = run_cli_json(
        &socket_path,
        &[
            "agent",
            "start",
            "bridged",
            "--kind",
            "claude",
            "--pane",
            pane_id,
            "--driver",
            "auto",
            "--timeout",
            "15000",
        ],
    );
    assert_eq!(
        started["result"]["agent"]["driver"]["tier"], "acp",
        "{started}"
    );

    cleanup_spawned_orbix(orbix, base);
}

/// A committed repository under `base`, for spawns that create a worktree.
fn committed_repo(base: &Path) -> PathBuf {
    let repo = base.join("repo");
    create_committed_repo(&repo);
    repo
}

/// Replaces the fake adapter with an `npx` whose adapter exits at once, so
/// every bridge reports `adapter_exited` before any state.
fn failing_adapter(bin: &Path) {
    use std::os::unix::fs::PermissionsExt;

    let npx = bin.join("npx");
    fs::write(&npx, "#!/bin/sh\nexit 3\n").unwrap();
    fs::set_permissions(&npx, fs::Permissions::from_mode(0o755)).unwrap();
}

fn journal(socket_path: &Path) -> Vec<String> {
    fs::read_to_string(
        socket_path
            .parent()
            .unwrap()
            .join("state")
            .join(app_dir_name())
            .join("audit.jsonl"),
    )
    .unwrap_or_default()
    .lines()
    .map(str::to_string)
    .collect()
}

fn worktree_count(socket_path: &Path, repo: &Path) -> usize {
    run_cli_json_in_dir(socket_path, &["worktree", "list"], repo)["result"]["worktrees"]
        .as_array()
        .map(|worktrees| {
            worktrees
                .iter()
                .filter(|entry| entry["is_linked_worktree"] == true)
                .count()
        })
        .unwrap_or(0)
}

/// A worktree spawn gets what a split gets: the bridge awaited (an explicit
/// tier that fails answers `driver_handshake_failed` and leaves nothing
/// behind), the terminal fallback of `auto`, and its own budget.
#[test]
fn a_worktree_spawn_awaits_its_bridge_and_falls_back_like_a_split() {
    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    failing_adapter(&bin);
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    let repo = committed_repo(&base);
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", repo.to_str().unwrap()],
    );

    // An explicit tier does not fall back: the spawn fails once its bridge did.
    let refused = run_cli(
        &socket_path,
        &[
            "agent",
            "spawn",
            "worker",
            "--kind",
            "claude",
            "--driver",
            "acp",
            "--isolation",
            "worktree",
            "--cwd",
            repo.to_str().unwrap(),
            "--timeout",
            "15000",
        ],
    );
    let error: serde_json::Value = serde_json::from_slice(&refused.stderr).unwrap_or_else(|err| {
        panic!(
            "not an error response ({err}): {}",
            String::from_utf8_lossy(&refused.stderr)
        )
    });
    assert_eq!(error["error"]["code"], "driver_handshake_failed", "{error}");
    // The fake adapter exits at once: the bridge reports `adapter_exited`, or
    // under load its channel is already closed when the server reads it.
    let message = error["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("adapter_exited") || message.contains("closed its channel"),
        "{error}"
    );
    // The pane's release travels to the app loop beside the api's answer.
    let released = wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
        let listed = run_cli_json(&socket_path, &["agent", "list"]);
        listed["result"]["agents"].as_array().unwrap().is_empty()
    });
    assert!(released, "the failed launch left a named agent behind");
    assert_eq!(
        worktree_count(&socket_path, &repo),
        0,
        "the worktree went with the failed spawn"
    );

    // `auto` falls back to the terminal in the worktree's root pane.
    let spawned = run_cli_json(
        &socket_path,
        &[
            "agent",
            "spawn",
            "worker",
            "--kind",
            "claude",
            "--driver",
            "auto",
            "--isolation",
            "worktree",
            "--cwd",
            repo.to_str().unwrap(),
            "--timeout",
            "15000",
        ],
    );
    assert_eq!(
        spawned["result"]["agent"]["driver"]["tier"], "pty",
        "{spawned}"
    );
    assert_eq!(spawned["result"]["isolation"]["level"], "worktree");
    let agent = run_cli_json(&socket_path, &["agent", "get", "worker"]);
    assert_eq!(agent["result"]["agent"]["driver"]["tier"], "pty");
    assert_eq!(worktree_count(&socket_path, &repo), 1);

    cleanup_spawned_orbix(orbix, base);
}

/// `--max-cost` caps a spawned agent's spend on either path: once the fake
/// adapter reports its 0.02, a budget of 0.01 closes the pane.
#[test]
fn a_spawned_agents_budget_closes_its_pane_on_the_split_and_the_worktree_path() {
    for path in ["split", "worktree"] {
        let worktree = path == "worktree";
        let base = unique_test_dir();
        let (bin, home) = adapters(&base);
        let config_home = base.join("config");
        let runtime_dir = base.join("runtime");
        let socket_path = runtime_dir.join("orbix.sock");
        let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
        let repo = committed_repo(&base);
        run_cli_json(
            &socket_path,
            &["workspace", "create", "--cwd", repo.to_str().unwrap()],
        );
        let mut spawn = vec![
            "agent",
            "spawn",
            "worker",
            "--kind",
            "claude",
            "--driver",
            "acp",
            "--max-cost",
            "0.01",
            "--timeout",
            "15000",
        ];
        if worktree {
            spawn.extend(["--isolation", "worktree", "--cwd", repo.to_str().unwrap()]);
        }
        let spawned = run_cli_json(&socket_path, &spawn);
        assert_eq!(
            spawned["result"]["agent"]["driver"]["tier"], "acp",
            "{path}: {spawned}"
        );
        let pane_id = spawned["result"]["pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_owned();
        wait_for_worker(&socket_path, "idle");
        run_cli_json(
            &socket_path,
            &["agent", "prompt", "worker", "run the numbers"],
        );
        let closed = wait_until(Duration::from_secs(20), Duration::from_millis(100), || {
            let listed = run_cli_json(&socket_path, &["agent", "list"]);
            listed["result"]["agents"].as_array().unwrap().is_empty()
        });
        assert!(closed, "{path}: the pane stayed past its budget");
        let line = journal(&socket_path)
            .iter()
            .find(|line| line.contains("\"method\":\"budget.exceeded\""))
            .unwrap_or_else(|| panic!("{path}: no breach was journaled"))
            .clone();
        let record: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(
            record["params"]["budget"],
            format!("agent:{pane_id}"),
            "{path}: {record}"
        );
        assert_eq!(record["params"]["spent_usd"], "0.02", "{record}");
        // The checkout is the user's, as after any pane close; only its pane went.
        assert_eq!(worktree_count(&socket_path, &repo), usize::from(worktree));

        cleanup_spawned_orbix(orbix, base);
    }
}

/// ACP has no model flag: `--driver acp --model` is refused and nothing is
/// started, so no agent ever reports a model its adapter did not get.
#[test]
fn the_acp_tier_refuses_a_model() {
    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );

    let refused = run_cli(
        &socket_path,
        &[
            "agent", "spawn", "worker", "--kind", "claude", "--driver", "acp", "--model", "sonnet",
        ],
    );
    let error: serde_json::Value = serde_json::from_slice(&refused.stderr).unwrap();
    assert_eq!(error["error"]["code"], "invalid_agent_argument", "{error}");
    assert!(
        error["error"]["message"]
            .as_str()
            .unwrap()
            .contains("takes no --model"),
        "{error}"
    );
    let listed = run_cli_json(&socket_path, &["agent", "list"]);
    assert_eq!(
        listed["result"]["agents"].as_array().unwrap().len(),
        0,
        "nothing was left behind"
    );
    // `auto` with a model lands on the native tier, which takes it.
    let spawned = spawn_worker(&socket_path, &["--model", "sonnet"]);
    assert_eq!(spawned["result"]["agent"]["driver"]["tier"], "native");
    assert_eq!(spawned["result"]["agent"]["model"], "sonnet");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn a_drivers_usage_report_lands_in_the_ledger() {
    let base = unique_test_dir();
    let (bin, home) = adapters(&base);
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_driver_server(&config_home, &runtime_dir, &socket_path, &bin, &home, &[]);
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let spawned = spawn_worker(&socket_path, &[]);
    assert_eq!(spawned["result"]["agent"]["driver"]["tier"], "acp");
    let agent = wait_for_worker(&socket_path, "idle");
    let session_id = agent["driver"]["session_id"].as_str().unwrap().to_owned();

    // The adapter reports the session's usage and cost over the protocol; the
    // server writes it to the ledger under the `driver` source.
    run_cli_json(
        &socket_path,
        &["agent", "prompt", "worker", "run the numbers"],
    );
    let mut listed = Vec::new();
    let arrived = wait_until(Duration::from_secs(20), Duration::from_millis(100), || {
        listed = run_cli_json(&socket_path, &["ledger", "list", "--json"])["result"]["entries"]
            .as_array()
            .cloned()
            .unwrap_or_default();
        listed.iter().any(|entry| entry["cost_usd"] == "0.02")
    });
    assert!(arrived, "the driver's cost report never reached the ledger");
    // The adapter reports tokens first and the cost after, each as the session's
    // running total: two entries whose deltas add up.
    assert_eq!(listed.len(), 2, "{listed:?}");
    for entry in &listed {
        assert_eq!(entry["source"], "driver", "{listed:?}");
        assert_eq!(entry["pane_id"], "w1:p2");
        assert_eq!(entry["kind"], "claude");
        assert_eq!(entry["session"], session_id);
    }
    assert_eq!(listed[0]["cost_usd"], "0");
    assert_eq!(
        (
            listed[0]["tokens_in"].as_u64(),
            listed[0]["tokens_out"].as_u64()
        ),
        (Some(100), Some(20))
    );
    assert_eq!(listed[0]["model"], "fake-model");
    assert_eq!(listed[1]["cost_usd"], "0.02");
    let summary = run_cli_json(
        &socket_path,
        &["ledger", "summary", "--by", "kind", "--json"],
    );
    assert_eq!(
        summary["result"]["summary"]["total"]["cost_usd"], "0.02",
        "{summary}"
    );

    cleanup_spawned_orbix(orbix, base);
}
