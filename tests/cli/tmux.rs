use super::harness::*;
use std::os::unix::fs::PermissionsExt;

fn tmux(socket_path: &Path, args: &[&str]) -> std::process::Output {
    let mut full = vec!["tmux"];
    full.extend_from_slice(args);
    run_cli(socket_path, &full)
}

fn tmux_ok(socket_path: &Path, args: &[&str]) -> String {
    let output = tmux(socket_path, args);
    assert!(
        output.status.success(),
        "tmux {} exited {:?}: {}",
        args.join(" "),
        output.status.code(),
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn tmux_err(socket_path: &Path, args: &[&str], expected: &str) {
    let output = tmux(socket_path, args);
    assert_eq!(output.status.code(), Some(1), "tmux {}", args.join(" "));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains(expected),
        "tmux {}: stderr {stderr:?}",
        args.join(" ")
    );
    assert!(
        output.stdout.is_empty(),
        "tmux {} printed {:?}",
        args.join(" "),
        String::from_utf8_lossy(&output.stdout)
    );
}

/// Waits until the shell of a pane the shim typed a command into has run it.
fn ran(path: &Path) -> bool {
    wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
        path.exists()
    })
}

/// The tmux subset drives native Orbix panes: sessions are workspaces, windows are tabs,
/// and `%N` pane ids, formats, capture, and kill all compose with `orbix pane`.
#[test]
fn tmux_shim_drives_native_panes() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));

    assert!(tmux(&socket_path, &["-V"]).status.success());
    assert!(tmux_ok(&socket_path, &["-V"]).starts_with("tmux (orbix shim "));

    // new-session -d -s NAME [cmd]: the command runs in the session's first pane.
    let session_ran = base.join("session.ran");
    let command = format!("touch {} && echo TMUX_SHIM_MARKER", session_ran.display());
    assert_eq!(
        tmux_ok(
            &socket_path,
            &[
                "new-session",
                "-d",
                "-s",
                "proj",
                "-c",
                base.to_str().unwrap(),
                &command
            ]
        ),
        "proj\n"
    );
    assert!(ran(&session_ran), "the new-session command never ran");
    assert_eq!(
        tmux(&socket_path, &["has-session", "-t", "proj"])
            .status
            .code(),
        Some(0)
    );
    assert_eq!(
        tmux(&socket_path, &["has-session", "-t", "missing"])
            .status
            .code(),
        Some(1)
    );
    assert!(tmux_ok(&socket_path, &["list-sessions"]).contains("proj: 1 windows"));

    // The session's pane is a native Orbix pane.
    let pane_id = tmux_ok(
        &socket_path,
        &["list-panes", "-t", "proj", "-F", "#{pane_id}"],
    );
    let pane_id = pane_id.trim();
    assert!(
        pane_id.starts_with('%') && pane_id[1..].chars().all(|ch| ch.is_ascii_digit()),
        "{pane_id}"
    );
    let panes = run_cli_json(&socket_path, &["pane", "list"]);
    let orbix_pane = panes["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|pane| pane["workspace_id"] == "w1")
        .map(|pane| pane["pane_id"].as_str().unwrap().to_string())
        .unwrap();
    let native = run_cli_json(&socket_path, &["pane", "get", &orbix_pane]);
    assert_eq!(native["result"]["pane"]["workspace_id"], "w1");

    // The command ran in the pane's shell.
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || {
            tmux_ok(&socket_path, &["capture-pane", "-p", "-t", "%100001"])
                .contains("TMUX_SHIM_MARKER")
        }
    ));
    assert!(
        tmux_ok(&socket_path, &["capture-pane", "-p", "-t", "proj"]).contains("TMUX_SHIM_MARKER")
    );
    assert!(tmux_ok(
        &socket_path,
        &["capture-pane", "-p", "-t", "proj", "-S", "-50"]
    )
    .contains("TMUX_SHIM_MARKER"));

    // send-keys with tmux key names and literals.
    tmux_ok(
        &socket_path,
        &["send-keys", "-t", pane_id, "echo", "C-a", "Space", "BSpace"],
    );
    tmux_ok(
        &socket_path,
        &["send-keys", "-t", pane_id, "-l", "echo LITERAL_TEXT"],
    );
    tmux_ok(&socket_path, &["send-keys", "-t", pane_id, "Enter"]);
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || {
            tmux_ok(&socket_path, &["capture-pane", "-p", "-t", pane_id]).contains("LITERAL_TEXT")
        }
    ));

    // new-window [-n NAME] [-d] [-t TARGET] [cmd]
    let window_ran = base.join("window.ran");
    let command = format!("touch {} && echo WINDOW_MARKER", window_ran.display());
    assert_eq!(
        tmux_ok(
            &socket_path,
            &["new-window", "-t", "proj", "-n", "build", "-d", &command]
        ),
        "proj:2\n"
    );
    assert!(ran(&window_ran), "the new-window command never ran");
    assert!(tmux_ok(
        &socket_path,
        &[
            "list-windows",
            "-t",
            "proj",
            "-F",
            "#{window_index} #{window_name} #{window_panes}"
        ]
    )
    .contains("2 build 1"));
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || {
            tmux_ok(&socket_path, &["capture-pane", "-p", "-t", "proj:build"])
                .contains("WINDOW_MARKER")
        }
    ));

    // split-window [-h|-v] [-d] [-p PCT] [-t TARGET] [cmd]
    let split_ran = base.join("split.ran");
    let split = tmux_ok(
        &socket_path,
        &[
            "split-window",
            "-t",
            "proj:build",
            "-h",
            "-d",
            "-p",
            "40",
            "touch",
            split_ran.to_str().unwrap(),
        ],
    );
    let split = split.trim().to_string();
    assert_ne!(split, "");
    assert!(ran(&split_ran), "the split-window command never ran");
    let rows = tmux_ok(&socket_path, &["list-panes", "-t", "proj:build", "-F", "#{pane_id} #{pane_index} #{pane_active} #{pane_width}x#{pane_height} #{pane_current_command}"]);
    let lines: Vec<&str> = rows.lines().collect();
    assert_eq!(lines.len(), 2, "{rows}");
    assert!(
        lines
            .iter()
            .any(|line| line.starts_with(&format!("{split} "))),
        "{rows}"
    );
    assert!(
        lines
            .iter()
            .all(|line| line.contains("x") && !line.ends_with(" 0x0 ")),
        "{rows}"
    );
    assert!(
        lines.iter().any(|line| line.contains(" 1 ")),
        "one pane is active: {rows}"
    );
    assert_eq!(
        tmux_ok(&socket_path, &["list-panes", "-a", "-F", "#{pane_id}"])
            .lines()
            .count(),
        3
    );

    // display-message and the remaining formats.
    let displayed = tmux_ok(
        &socket_path,
        &[
            "display-message",
            "-p",
            "-t",
            "proj:build",
            "-F",
            "#{session_name}:#{window_index}.#{pane_index} #{pane_title}",
        ],
    );
    assert!(
        displayed.starts_with("proj:2.2 ") && displayed.ends_with('\n'),
        "{displayed}"
    );
    let title = tmux_ok(
        &socket_path,
        &[
            "display-message",
            "-p",
            "-t",
            pane_id,
            "-F",
            "#{pane_title}",
        ],
    );
    assert!(!title.trim().is_empty());

    // rename-window, kill-pane, kill-window.
    tmux_ok(
        &socket_path,
        &["rename-window", "-t", "proj:2", "-n", "ship"],
    );
    assert!(tmux_ok(
        &socket_path,
        &["list-windows", "-t", "proj", "-F", "#{window_name}"]
    )
    .contains("ship"));
    tmux_ok(&socket_path, &["kill-pane", "-t", &split]);
    assert_eq!(
        tmux_ok(
            &socket_path,
            &["list-panes", "-t", "proj:ship", "-F", "#{pane_id}"]
        )
        .lines()
        .count(),
        1
    );
    tmux_ok(&socket_path, &["kill-window", "-t", "proj:ship"]);
    assert_eq!(
        tmux_ok(&socket_path, &["list-windows", "-t", "proj"])
            .lines()
            .count(),
        1
    );

    // Missing targets answer like tmux; anything outside the subset is refused, never ignored.
    tmux_err(
        &socket_path,
        &["capture-pane", "-p", "-t", "nope"],
        "can't find session: nope",
    );
    tmux_err(
        &socket_path,
        &["send-keys", "-t", "%999999", "x"],
        "can't find pane: %999999",
    );
    tmux_err(
        &socket_path,
        &["list-windows", "-t", "proj:9"],
        "can't find window: 9",
    );
    tmux_err(
        &socket_path,
        &["attach", "-t", "proj"],
        "orbix tmux shim: unsupported attach",
    );
    tmux_err(
        &socket_path,
        &["list-panes", "-z"],
        "orbix tmux shim: unsupported list-panes -z",
    );
    tmux_err(
        &socket_path,
        &["new-session", "-d", "-s", "x2", "-x", "200"],
        "orbix tmux shim: unsupported new-session -x 200",
    );
    tmux_err(
        &socket_path,
        &["new-session", "-s", "x3"],
        "orbix tmux shim: unsupported new-session without -d",
    );
    tmux_err(
        &socket_path,
        &["list-panes", "-F", "#{bogus}"],
        "orbix tmux shim: unsupported #{bogus}",
    );
    tmux_err(
        &socket_path,
        &["-L", "other", "list-sessions"],
        "orbix tmux shim: unsupported -L other",
    );
    assert_eq!(
        run_cli_json(&socket_path, &["workspace", "list"])["result"]["workspaces"]
            .as_array()
            .unwrap()
            .len(),
        1
    );

    cleanup_spawned_orbix(orbix, base);
}

/// Orbix numbers panes in its bijective alphabet, so the 10th pane of a workspace is `A`
/// (`w1:pA`); the shim lists and targets it like any other, and `%N` carries the public
/// numbers of the pane's id, so it survives workspaces being reordered.
#[test]
fn tmux_shim_addresses_panes_past_nine_and_keeps_pane_ids_across_reorders() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    // A wide server keeps twelve side-by-side panes readable.
    let orbix = spawn_orbix_with_config(
        &config_home,
        &runtime_dir,
        &socket_path,
        None,
        "onboarding = false\n[server]\nheadless_cols = 400\nheadless_rows = 80\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));

    assert_eq!(
        tmux_ok(
            &socket_path,
            &[
                "new-session",
                "-d",
                "-s",
                "wide",
                "-c",
                base.to_str().unwrap()
            ]
        ),
        "wide\n"
    );
    let mut ids = vec![tmux_ok(
        &socket_path,
        &["list-panes", "-t", "wide", "-F", "#{pane_id}"],
    )];
    // Each split halves the widest pane, by its `%N`, so all twelve stay readable.
    for _ in 1..12 {
        let widest = tmux_ok(
            &socket_path,
            &["list-panes", "-t", "wide", "-F", "#{pane_width} #{pane_id}"],
        )
        .lines()
        .filter_map(|line| line.split_once(' '))
        .max_by_key(|(width, _)| width.parse::<u32>().unwrap())
        .map(|(_, id)| id.to_owned())
        .unwrap();
        ids.push(tmux_ok(
            &socket_path,
            &["split-window", "-t", &widest, "-h", "-d"],
        ));
    }
    let ids: Vec<String> = ids.iter().map(|id| id.trim().to_string()).collect();
    let mut distinct = ids.clone();
    distinct.sort();
    distinct.dedup();
    assert_eq!(distinct.len(), 12, "every pane has its own %N: {ids:?}");
    assert!(ids.iter().any(|id| id == "%100010"), "{ids:?}");

    let indices = tmux_ok(
        &socket_path,
        &["list-panes", "-t", "wide", "-F", "#{pane_index}"],
    );
    let mut indices: Vec<u32> = indices
        .lines()
        .map(|line| line.parse().expect("pane_index is a number"))
        .collect();
    indices.sort();
    assert_eq!(
        indices,
        (1..=12).collect::<Vec<_>>(),
        "1-9, then 10, 11, 12"
    );
    let orbix_panes = run_cli_json(&socket_path, &["pane", "list"])["result"]["panes"]
        .as_array()
        .unwrap()
        .clone();
    assert!(
        orbix_panes.iter().any(|pane| pane["pane_id"] == "w1:pA"),
        "{orbix_panes:?}"
    );

    // Every spelling of the 10th pane reaches it.
    for target in ["%100010", "w1:pA", "wide:.A", "wide:.10"] {
        assert_eq!(
            tmux_ok(
                &socket_path,
                &[
                    "display-message",
                    "-p",
                    "-t",
                    target,
                    "-F",
                    "#{session_name}:#{pane_index}"
                ]
            ),
            "wide:10\n",
            "{target}"
        );
    }
    tmux_ok(
        &socket_path,
        &["send-keys", "-t", "w1:pA", "echo TENTH_MARKER", "Enter"],
    );
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || {
            tmux_ok(&socket_path, &["capture-pane", "-p", "-t", "%100010"]).contains("TENTH_MARKER")
        }
    ));
    assert!(
        !tmux_ok(&socket_path, &["capture-pane", "-p", "-t", "%100001"]).contains("TENTH_MARKER")
    );

    // A second session moves in front: the ids of `wide` name the same panes as before.
    assert_eq!(
        tmux_ok(
            &socket_path,
            &[
                "new-session",
                "-d",
                "-s",
                "other",
                "-c",
                base.to_str().unwrap()
            ]
        ),
        "other\n"
    );
    let other = tmux_ok(
        &socket_path,
        &["list-panes", "-t", "other", "-F", "#{pane_id}"],
    )
    .trim()
    .to_string();
    assert_eq!(other, "%200001");
    send_request(
        &socket_path,
        r#"{"id":"test","method":"workspace.move","params":{"workspace_id":"w2","insert_index":0}}"#,
    );
    let workspaces = run_cli_json(&socket_path, &["workspace", "list"])["result"]["workspaces"]
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(workspaces[0]["label"], "other", "{workspaces:?}");
    assert_eq!(workspaces[1]["label"], "wide", "{workspaces:?}");
    let after: Vec<String> = tmux_ok(
        &socket_path,
        &["list-panes", "-t", "wide", "-F", "#{pane_id}"],
    )
    .lines()
    .map(str::to_owned)
    .collect();
    let mut after = after;
    after.sort();
    assert_eq!(after, distinct, "%N ids moved with the workspace order");
    assert_eq!(
        tmux_ok(
            &socket_path,
            &[
                "display-message",
                "-p",
                "-t",
                "%100010",
                "-F",
                "#{session_name}"
            ]
        ),
        "wide\n"
    );
    assert_eq!(
        tmux_ok(
            &socket_path,
            &[
                "display-message",
                "-p",
                "-t",
                &other,
                "-F",
                "#{session_name}"
            ]
        ),
        "other\n"
    );
    assert_eq!(
        tmux_ok(&socket_path, &["list-panes", "-a", "-F", "#{pane_id}"])
            .lines()
            .count(),
        13
    );
    // An Orbix tab id is a window target too: `wide` gets a second tab, `w1:t2`.
    assert_eq!(
        tmux_ok(
            &socket_path,
            &["new-window", "-t", "wide", "-n", "build", "-d"]
        ),
        "wide:2\n"
    );
    assert_eq!(
        tmux_ok(
            &socket_path,
            &[
                "display-message",
                "-p",
                "-t",
                "w1:t2",
                "-F",
                "#{window_name}"
            ]
        ),
        "build\n"
    );

    cleanup_spawned_orbix(orbix, base);
}

/// The shim refuses what tmux would not silently do either: a key name it has no Orbix
/// key for, a session name that is taken, and a name no target could spell back.
#[test]
fn tmux_shim_refuses_unmapped_keys_taken_sessions_and_untargetable_names() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    tmux_ok(
        &socket_path,
        &[
            "new-session",
            "-d",
            "-s",
            "proj",
            "-c",
            base.to_str().unwrap(),
        ],
    );
    let pane = tmux_ok(
        &socket_path,
        &["list-panes", "-t", "proj", "-F", "#{pane_id}"],
    )
    .trim()
    .to_string();

    for key in ["C-Up", "M-Enter", "S-Left", "F13", "C-S-a"] {
        tmux_err(
            &socket_path,
            &["send-keys", "-t", &pane, key],
            &format!("orbix tmux shim: unsupported send-keys {key}"),
        );
    }
    let screen = tmux_ok(&socket_path, &["capture-pane", "-p", "-t", &pane]);
    assert!(
        !screen.contains("C-Up") && !screen.contains("F13"),
        "a refused key name was typed: {screen:?}"
    );
    // A refused name later in the command refuses the whole command: the words
    // before it are not typed either.
    tmux_err(
        &socket_path,
        &[
            "send-keys",
            "-t",
            &pane,
            "echo SENTINEL_BEFORE_BAD_KEY",
            "C-Up",
        ],
        "orbix tmux shim: unsupported send-keys C-Up",
    );
    let screen = tmux_ok(&socket_path, &["capture-pane", "-p", "-t", &pane]);
    assert!(
        !screen.contains("SENTINEL_BEFORE_BAD_KEY"),
        "words before a refused key name were typed: {screen:?}"
    );
    // `-l` asks for the words as text, which still works.
    tmux_ok(&socket_path, &["send-keys", "-t", &pane, "-l", "echo C-Up"]);
    tmux_ok(&socket_path, &["send-keys", "-t", &pane, "Enter"]);
    assert!(wait_until(
        Duration::from_secs(5),
        Duration::from_millis(50),
        || tmux_ok(&socket_path, &["capture-pane", "-p", "-t", &pane]).contains("C-Up")
    ));

    tmux_err(
        &socket_path,
        &["new-session", "-d", "-s", "proj"],
        "duplicate session: proj",
    );
    for name in ["a:b", "a.b", "%p"] {
        tmux_err(
            &socket_path,
            &["new-session", "-d", "-s", name],
            &format!("orbix tmux shim: unsupported new-session -s {name:?}"),
        );
    }
    tmux_err(
        &socket_path,
        &["new-window", "-t", "proj", "-n", "a.b"],
        "orbix tmux shim: unsupported new-window -n \"a.b\"",
    );
    tmux_err(
        &socket_path,
        &["rename-window", "-t", "proj:1", "-n", "x:y"],
        "orbix tmux shim: unsupported rename-window -n \"x:y\"",
    );
    assert_eq!(
        tmux_ok(&socket_path, &["list-sessions", "-F", "#{session_name}"])
            .lines()
            .count(),
        1
    );
    assert_eq!(
        tmux_ok(
            &socket_path,
            &["list-windows", "-t", "proj", "-F", "#{window_name}"]
        )
        .lines()
        .count(),
        1
    );

    cleanup_spawned_orbix(orbix, base);
}

/// `orbix shim` manages the one symlink it owns, and a `tmux` on PATH that is this binary
/// runs the shim from argv[0].
#[test]
fn shim_install_creates_a_tmux_symlink_that_runs_the_shim() {
    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let orbix = spawn_orbix(&config_home, &runtime_dir, &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let dir = base.join("shim-bin");
    let exe = std::fs::canonicalize(env!("CARGO_BIN_EXE_orbix")).unwrap();

    let status = run_cli(
        &socket_path,
        &["shim", "status", "--dir", dir.to_str().unwrap(), "--json"],
    );
    assert_eq!(status.status.code(), Some(1), "not installed yet");
    let report: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(report["installed"], false);
    assert_eq!(report["link"], dir.join("tmux").to_str().unwrap());

    let installed = run_cli(
        &socket_path,
        &["shim", "install", "--dir", dir.to_str().unwrap()],
    );
    assert_eq!(
        installed.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&installed.stderr)
    );
    let stdout = String::from_utf8_lossy(&installed.stdout);
    assert!(
        stdout.contains(&format!(
            "add it to PATH: export PATH=\"{}:$PATH\"",
            dir.display()
        )),
        "{stdout}"
    );
    assert_eq!(std::fs::read_link(dir.join("tmux")).unwrap(), exe);
    // Installing again is a no-op; a file that is not ours is never replaced.
    assert_eq!(
        run_cli(
            &socket_path,
            &["shim", "install", "--dir", dir.to_str().unwrap()]
        )
        .status
        .code(),
        Some(0)
    );
    let foreign = base.join("foreign");
    fs::create_dir_all(&foreign).unwrap();
    fs::write(foreign.join("tmux"), b"#!/bin/sh\nexit 7\n").unwrap();
    fs::set_permissions(foreign.join("tmux"), fs::Permissions::from_mode(0o755)).unwrap();
    let refused = run_cli(
        &socket_path,
        &["shim", "install", "--dir", foreign.to_str().unwrap()],
    );
    assert_eq!(refused.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&refused.stderr).contains("remove it yourself"));
    assert_eq!(
        fs::read_to_string(foreign.join("tmux")).unwrap(),
        "#!/bin/sh\nexit 7\n"
    );
    assert_eq!(
        run_cli(
            &socket_path,
            &["shim", "uninstall", "--dir", foreign.to_str().unwrap()]
        )
        .status
        .code(),
        Some(1)
    );
    assert!(foreign.join("tmux").exists());

    let status = run_cli(
        &socket_path,
        &["shim", "status", "--dir", dir.to_str().unwrap(), "--json"],
    );
    assert_eq!(status.status.code(), Some(0));
    let report: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    assert_eq!(report["installed"], true);
    assert_eq!(report["target"], exe.to_str().unwrap());

    // The symlink runs the shim from argv[0], through the same socket as `orbix tmux`.
    let linked = Command::new(dir.join("tmux"))
        .args([
            "new-session",
            "-d",
            "-s",
            "linked",
            "-c",
            base.to_str().unwrap(),
        ])
        .env("ORBIX_SOCKET_PATH", &socket_path)
        .env_remove("ORBIX_TOKEN")
        .output()
        .unwrap();
    assert_eq!(
        linked.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&linked.stderr)
    );
    assert_eq!(String::from_utf8_lossy(&linked.stdout), "linked\n");
    let linked_session = Command::new(dir.join("tmux"))
        .args(["has-session", "-t", "linked"])
        .env("ORBIX_SOCKET_PATH", &socket_path)
        .env_remove("ORBIX_TOKEN")
        .output()
        .unwrap();
    assert_eq!(linked_session.status.code(), Some(0));
    assert!(tmux_ok(&socket_path, &["list-sessions", "-F", "#{session_name}"]).contains("linked"));

    let removed = run_cli(
        &socket_path,
        &["shim", "uninstall", "--dir", dir.to_str().unwrap()],
    );
    assert_eq!(removed.status.code(), Some(0));
    assert!(!dir.join("tmux").exists());
    assert_eq!(
        run_cli(
            &socket_path,
            &["shim", "status", "--dir", dir.to_str().unwrap()]
        )
        .status
        .code(),
        Some(1)
    );
    assert_eq!(
        run_cli(&socket_path, &["shim", "install", "--bogus"])
            .status
            .code(),
        Some(2)
    );

    cleanup_spawned_orbix(orbix, base);
}
