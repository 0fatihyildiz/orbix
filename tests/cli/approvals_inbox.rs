//! The approvals inbox in the real TUI, driven through a PTY: `prefix+a` lists
//! a blocked agent with its dialog, `y` answers it with its kind's own key, and
//! the answer is one journal line.

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use portable_pty::{native_pty_system, Child, CommandBuilder, MasterPty, PtySize};

use super::harness::*;
use crate::support::{
    isolate_orbix_test_process, register_runtime_dir, register_spawned_orbix_pid,
    unregister_spawned_orbix_pid,
};

#[path = "../support/terminal_screen.rs"]
mod terminal_screen;

/// The TUI client under a PTY, with everything it wrote readable as screen text.
struct SpawnedClient {
    _master: Box<dyn MasterPty + Send>,
    writer: Mutex<Box<dyn Write + Send>>,
    child: Box<dyn Child + Send + Sync>,
    output: Arc<Mutex<Vec<u8>>>,
}

impl SpawnedClient {
    fn spawn(config_home: &Path, runtime_dir: &Path, socket_path: &Path) -> Self {
        register_runtime_dir(runtime_dir);
        let pair = native_pty_system()
            .openpty(PtySize {
                rows: 24,
                cols: 100,
                pixel_width: 0,
                pixel_height: 0,
            })
            .unwrap();
        let mut cmd = CommandBuilder::new(env!("CARGO_BIN_EXE_orbix"));
        isolate_orbix_test_process(&mut cmd);
        cmd.env("TERM", "xterm-256color");
        cmd.env("XDG_CONFIG_HOME", config_home);
        cmd.env("XDG_RUNTIME_DIR", runtime_dir);
        cmd.env("XDG_STATE_HOME", runtime_dir.join("state"));
        cmd.env("ORBIX_SOCKET_PATH", socket_path);
        cmd.env("ORBIX_DISABLE_SOUND", "1");
        cmd.env_remove("ORBIX_CLIENT_SOCKET_PATH");
        // The client is the human at the terminal, not a pane or a token holder.
        cmd.env_remove("ORBIX_ENV");
        cmd.env_remove("ORBIX_PANE_ID");
        cmd.env_remove("ORBIX_TOKEN");
        let child = pair.slave.spawn_command(cmd).unwrap();
        register_spawned_orbix_pid(child.process_id());
        drop(pair.slave);
        let output = Arc::new(Mutex::new(Vec::new()));
        let drained = output.clone();
        let mut reader = pair.master.try_clone_reader().unwrap();
        std::thread::spawn(move || {
            let mut buf = [0u8; 4096];
            loop {
                match reader.read(&mut buf) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => drained.lock().unwrap().extend_from_slice(&buf[..n]),
                }
            }
        });
        let writer = pair.master.take_writer().unwrap();
        Self {
            _master: pair.master,
            writer: Mutex::new(writer),
            child,
            output,
        }
    }

    fn screen(&self) -> String {
        terminal_screen::text(&self.output.lock().unwrap(), 100, 24)
    }

    fn send(&self, bytes: &[u8]) {
        self.writer.lock().unwrap().write_all(bytes).unwrap();
    }
}

impl Drop for SpawnedClient {
    fn drop(&mut self) {
        let pid = self.child.process_id();
        crate::support::stop_spawned_orbix(&mut *self.child);
        if let Some(pid) = pid {
            let deadline = Instant::now() + Duration::from_secs(2);
            while Instant::now() < deadline {
                let mut status = 0;
                let result =
                    unsafe { libc::waitpid(pid as libc::pid_t, &mut status, libc::WNOHANG) };
                if result == pid as libc::pid_t || result == -1 {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
            unregister_spawned_orbix_pid(Some(pid));
        }
    }
}

/// A fake `claude` that clears the launch line off its screen, prints the Bash
/// approval, reports idle, then records
/// every key press under `<answers>/<pane id>`, clears its screen, and reports
/// idle again, so one key is enough to leave `blocked`.
fn write_fake_claude(bin: &Path, answers: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    fs::create_dir_all(answers).unwrap();
    let fake = bin.join("claude");
    fs::write(
        &fake,
        format!(
            "#!/bin/bash\nexport ORBIX_AGENT=claude\nreport() {{ '{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-claude --agent claude --state \"$1\" >/dev/null 2>&1; }}\nprintf '\\033[2J\\033[H'\nprintf '%s\\n' 'Bash(git status)' '  ⎿  Will run 1 command' '' 'Do you want to proceed?' '❯ 1. Yes' '  2. Yes, and don''t ask again for: git status' '  3. No, and tell Claude what to do differently (esc)'\nreport idle\nwhile IFS= read -r -n 1 key; do\n  case \"$key\" in ''|$'\\r'|$'\\n') continue ;; esac\n  printf '%s' \"$key\" >> '{1}'/\"$ORBIX_PANE_ID\"\n  printf '\\033[2J\\033[H'\n  report idle\ndone\n",
            env!("CARGO_BIN_EXE_orbix"),
            answers.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake, fs::Permissions::from_mode(0o755)).unwrap();
}

fn journal_records(base: &Path, method: &str) -> Vec<serde_json::Value> {
    let path = base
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

#[test]
fn approvals_inbox_lists_a_blocked_agent_and_answers_it_with_one_key() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let answers = base.join("answers");
    write_fake_claude(&base.join("bin"), &answers);
    let server = spawn_orbix_with_bin_ahead(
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
    // A short workspace label leaves room on the inbox row for the class.
    run_cli_json(
        &socket_path,
        &[
            "workspace",
            "rename",
            created["result"]["workspace"]["workspace_id"]
                .as_str()
                .unwrap(),
            "repo",
        ],
    );
    let caller = [("ORBIX_PANE_ID", lead_pane.as_str())];
    let pane = run_cli_json_with_env(
        &socket_path,
        &[
            "agent",
            "spawn",
            "reviewer",
            "--kind",
            "claude",
            "--driver",
            "pty",
            "--timeout",
            "8000",
        ],
        &caller,
    )["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || {
            let read = run_cli(
                &socket_path,
                &["agent", "read", &pane, "--source", "detection"],
            );
            read.status.success()
                && String::from_utf8_lossy(&read.stdout).contains("Do you want to proceed?")
        }
    ));
    assert!(run_cli(
        &socket_path,
        &[
            "pane",
            "report-agent",
            &pane,
            "--source",
            "custom:fake-claude",
            "--agent",
            "claude",
            "--state",
            "blocked",
        ],
    )
    .status
    .success());

    let client = SpawnedClient::spawn(&config_home, &runtime_dir, &socket_path);
    let screen_shows = |needle: &str| client.screen().contains(needle);
    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(50), || {
            screen_shows("reviewer")
        }),
        "the agent panel lists the agent:\n{}",
        client.screen()
    );
    // prefix+a opens the inbox; it asks the server for the dialog excerpt first.
    client.send(b"\x02");
    std::thread::sleep(Duration::from_millis(200));
    client.send(b"a");
    assert!(
        wait_until(
            Duration::from_secs(10),
            Duration::from_millis(50),
            || screen_shows("approvals · 1 blocked") && screen_shows("Do you want to proceed?")
        ),
        "the inbox lists the agent with its dialog:\n{}",
        client.screen()
    );
    let screen = client.screen();
    assert!(
        screen.contains("reviewer") && screen.contains("bash:git"),
        "kind, name, and class are on the row:\n{screen}"
    );
    assert!(
        screen.contains("y yes · n no · 1-9 option · A same class"),
        "the keys are listed:\n{screen}"
    );
    assert!(journal_records(&base, "approvals.list").is_empty());

    // `y` answers with the kind's own yes key: one request, one journal line, and the
    // agent leaves `blocked`.
    client.send(b"y");
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || fs::read_to_string(answers.join(&pane)).ok().as_deref() == Some("1")
    ));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || run_cli_json(&socket_path, &["agent", "get", "reviewer"])["result"]["agent"]
            ["agent_status"]
            == "idle"
    ));
    assert!(
        wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
            screen_shows("approvals · 0 blocked")
        }),
        "the inbox refreshes after the answer:\n{}",
        client.screen()
    );
    let records = journal_records(&base, "approvals.answer");
    assert_eq!(records.len(), 1, "{records:?}");
    assert_eq!(records[0]["method"], "approvals.answer");
    assert_eq!(records[0]["params"]["target"], pane.as_str());
    assert_eq!(records[0]["params"]["answer"], "yes");
    assert_eq!(records[0]["params"]["class"], "bash:git");
    assert_eq!(records[0]["actor"]["kind"], "user");
    assert_eq!(records[0]["outcome"], "ok");

    // Esc closes the inbox and leaves the pane alone.
    client.send(b"\x1b");
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || !screen_shows("approvals · 0 blocked")
    ));
    assert_eq!(fs::read_to_string(answers.join(&pane)).unwrap(), "1");

    drop(client);
    cleanup_spawned_orbix(server, base);
}
