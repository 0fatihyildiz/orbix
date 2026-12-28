use super::harness::*;

/// A fake `pi` that runs Orbix commands for its pane when told to, and records
/// each command's envelope and exit code under `<out>/<pane id>.<verb>`.
fn write_command_pi(bin: &Path, out: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    fs::create_dir_all(out).unwrap();
    let orbix = env!("CARGO_BIN_EXE_orbix");
    let out = out.display().to_string();
    let run = |verb: &str, command: &str| {
        format!(
            "'{orbix}' {command} > \"$out.{verb}\" 2>&1; echo \"exit=$?\" >> \"$out.{verb}\" ;;"
        )
    };
    let script = format!(
        "#!/bin/sh\nexport ORBIX_AGENT=pi\nreport() {{ '{orbix}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state \"$1\" >/dev/null 2>&1; }}\nreport idle\nwhile IFS= read -r prompt; do\n  out='{out}'/\"$ORBIX_PANE_ID\"\n  case \"$prompt\" in\n    *\"claim t1\"*) {}\n    *\"claim t2\"*) {}\n    *\"done t1\"*) {}\n    *\"reserve src\"*) {}\n    *\"reserve docs\"*) {}\n  esac\n  report working\n  /bin/sleep 0.2\n  report idle\ndone\n",
        run("claim", "task claim t1 --agent spoofed"),
        run("claim2", "task claim t2"),
        run("done", "task done t1 --summary \"fixed the login\""),
        run("reserve-src", "reserve src/ --agent spoofed --json"),
        run("reserve-docs", "reserve docs --json"),
    );
    let fake_pi = bin.join("pi");
    fs::write(&fake_pi, script).unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
}

/// The envelope a fake pi recorded, with its `exit=N` trailer.
fn recorded(out: &Path, pane_id: &str, verb: &str) -> Option<(serde_json::Value, i32)> {
    let text = fs::read_to_string(out.join(format!("{pane_id}.{verb}"))).ok()?;
    let (envelope, exit) = text.trim().rsplit_once("exit=")?;
    Some((
        serde_json::from_str(envelope.trim()).expect("a JSON envelope"),
        exit.trim().parse().expect("an exit code"),
    ))
}

fn wait_for_recorded(out: &Path, panes: &[&str], verb: &str) -> Vec<(serde_json::Value, i32)> {
    // A record is complete once its `exit=` trailer is written, not when the
    // shell has merely created the file.
    let found = wait_until(Duration::from_secs(20), Duration::from_millis(50), || {
        panes
            .iter()
            .all(|pane_id| recorded(out, pane_id, verb).is_some())
    });
    assert!(found, "no {verb} record under {}", out.display());
    panes
        .iter()
        .map(|pane_id| recorded(out, pane_id, verb).expect("a complete record"))
        .collect()
}

fn committed_repo(base: &Path) -> PathBuf {
    let repo = base.join("repo");
    create_committed_repo(&repo);
    repo
}

fn error_envelope(output: &std::process::Output) -> serde_json::Value {
    assert_eq!(
        output.status.code(),
        Some(1),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stdout.is_empty(), "errors print nothing on stdout");
    serde_json::from_slice(&output.stderr).expect("an error envelope on stderr")
}

#[test]
fn two_agents_racing_a_claim_get_one_winner_and_the_other_the_holder() {
    let base = unique_test_dir();
    let repo = committed_repo(&base);
    let repo_str = repo.to_str().unwrap();
    let out = base.join("out");
    write_command_pi(&base.join("bin"), &out);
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

    // The human adds tasks from inside the repository; notes are redacted.
    let added = run_cli_json_in_dir(
        &socket_path,
        &[
            "task",
            "add",
            "Fix login",
            "--notes",
            "password: hunter2",
            "--priority",
            "1",
        ],
        &repo,
    );
    assert_eq!(added["id"], "cli:task:add");
    assert_eq!(added["result"]["type"], "task_record");
    assert_eq!(added["result"]["task"]["id"], "t1");
    assert_eq!(added["result"]["task"]["status"], "open");
    assert_eq!(
        added["result"]["task"]["notes"], "[redacted]",
        "a secret in the notes is redacted before it is stored"
    );
    assert_eq!(added["result"]["task"]["priority"], 1);
    assert!(added["result"]["task"]["created_at"].is_u64());
    let second = run_cli_json_in_dir(&socket_path, &["task", "add", "Add tests"], &repo);
    assert_eq!(second["result"]["task"]["id"], "t2");

    // Columns by default: highest priority first; the envelope with --json.
    let listed = run_cli_in_dir(&socket_path, &["task", "list"], &repo);
    assert!(listed.status.success());
    assert_eq!(
        String::from_utf8_lossy(&listed.stdout),
        "t1\topen\t1\t-\tFix login\nt2\topen\t0\t-\tAdd tests\n"
    );
    let json = run_cli_json_in_dir(
        &socket_path,
        &["task", "list", "--status", "all", "--json"],
        &repo,
    );
    assert_eq!(json["result"]["type"], "task_list");
    assert_eq!(
        json["result"]["scope"],
        fs::canonicalize(repo.join(".git"))
            .unwrap()
            .display()
            .to_string(),
        "the list is scoped to the repository's git common directory"
    );
    assert_eq!(json["result"]["tasks"].as_array().unwrap().len(), 2);
    let shown = run_cli_in_dir(&socket_path, &["task", "show", "t1"], &repo);
    let shown = String::from_utf8_lossy(&shown.stdout);
    assert!(
        shown.contains("id: t1\n") && shown.contains("status: open\n"),
        "{shown}"
    );
    assert!(shown.contains("notes: [redacted]\n"), "{shown}");
    let missing = run_cli_in_dir(&socket_path, &["task", "show", "t9"], &repo);
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("task_not_found"));
    let invalid = run_cli_in_dir(&socket_path, &["task", "add", "  "], &repo);
    assert_eq!(
        error_envelope(&invalid)["error"]["code"],
        "invalid_task_title"
    );

    // Two workers in the same checkout race for t1.
    let worker = |name: &str| {
        let spawned = run_cli_json(
            &socket_path,
            &["agent", "spawn", name, "--kind", "pi", "--cwd", repo_str],
        );
        spawned["result"]["agent"]["pane_id"]
            .as_str()
            .unwrap()
            .to_string()
    };
    let (a, b) = (worker("worker-a"), worker("worker-b"));
    for pane in [a.as_str(), b.as_str()] {
        run_cli_json(&socket_path, &["agent", "prompt", pane, "claim t1"]);
    }
    let claims = wait_for_recorded(&out, &[a.as_str(), b.as_str()], "claim");
    let winners: Vec<usize> = claims
        .iter()
        .enumerate()
        .filter(|(_, (_, exit))| *exit == 0)
        .map(|(index, _)| index)
        .collect();
    assert_eq!(winners.len(), 1, "exactly one claimant wins: {claims:?}");
    let winner = winners[0];
    let loser = 1 - winner;
    let (winner_name, winner_pane, loser_pane) = match winner {
        0 => ("worker-a", a.as_str(), b.as_str()),
        _ => ("worker-b", b.as_str(), a.as_str()),
    };
    let (won, _) = &claims[winner];
    assert_eq!(won["result"]["task"]["status"], "claimed");
    assert_eq!(won["result"]["task"]["claimed_by"]["agent"], winner_name);
    assert_eq!(won["result"]["task"]["claimed_by"]["pane_id"], winner_pane);
    assert_ne!(
        won["result"]["task"]["claimed_by"]["agent"], "spoofed",
        "a pane's --agent is not trusted"
    );
    let (lost, _) = &claims[loser];
    assert_eq!(lost["error"]["code"], "task_already_claimed");
    assert!(lost["error"]["message"]
        .as_str()
        .unwrap()
        .contains(winner_name));
    assert_eq!(lost["error"]["claimed_by"]["agent"], winner_name);
    assert_eq!(lost["error"]["claimed_by"]["pane_id"], winner_pane);
    let claimed = run_cli_json_in_dir(
        &socket_path,
        &["task", "list", "--status", "claimed", "--json"],
        &repo,
    );
    assert_eq!(claimed["result"]["tasks"][0]["id"], "t1");
    assert_eq!(
        claimed["result"]["tasks"][0]["claimed_by"]["pane_id"],
        winner_pane
    );

    // Only the holder finishes the task; the other pane is refused by name.
    for pane in [a.as_str(), b.as_str()] {
        run_cli_json(&socket_path, &["agent", "prompt", pane, "done t1"]);
    }
    let dones = wait_for_recorded(&out, &[a.as_str(), b.as_str()], "done");
    assert_eq!(dones[winner].1, 0, "{}", dones[winner].0);
    assert_eq!(dones[winner].0["result"]["task"]["status"], "done");
    assert_eq!(
        dones[winner].0["result"]["task"]["summary"],
        "fixed the login"
    );
    assert!(dones[winner].0["result"]["task"]["done_at"].is_u64());
    assert_eq!(dones[loser].1, 1);
    assert_eq!(dones[loser].0["error"]["code"], "task_claimed_by_other");
    assert_eq!(dones[loser].0["error"]["claimed_by"]["agent"], winner_name);
    let again = run_cli_in_dir(&socket_path, &["task", "claim", "t1"], &repo);
    assert_eq!(error_envelope(&again)["error"]["code"], "task_already_done");

    // The human gives a claimed task back; a done task stays done.
    run_cli_json(&socket_path, &["agent", "prompt", loser_pane, "claim t2"]);
    let _ = wait_for_recorded(&out, &[loser_pane], "claim2");
    let released = run_cli_json_in_dir(&socket_path, &["task", "release", "t2"], &repo);
    assert_eq!(released["result"]["task"]["status"], "open");
    assert_eq!(
        released["result"]["task"]["claimed_by"],
        serde_json::Value::Null
    );
    let done = run_cli_in_dir(&socket_path, &["task", "release", "t1"], &repo);
    assert_eq!(error_envelope(&done)["error"]["code"], "task_already_done");
    let unclaimed = run_cli_in_dir(&socket_path, &["task", "done", "t2"], &repo);
    assert_eq!(
        error_envelope(&unclaimed)["error"]["code"],
        "task_not_claimed"
    );

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn reservations_report_conflicts_without_blocking_and_end_with_their_pane() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let repo = committed_repo(&base);
    let repo_str = repo.to_str().unwrap();
    let out = base.join("out");
    write_command_pi(&base.join("bin"), &out);
    let socket_path = base.join("runtime").join("orbix.sock");
    let orbix = spawn_orbix_with_bin_ahead(
        &base.join("config"),
        &base.join("runtime"),
        &socket_path,
        &base.join("bin"),
        "onboarding = false\n[tasks]\nreservation_ttl = \"1h\"\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );

    // The human outside a pane names the holder with --agent.
    let reserve = |args: &[&str]| run_cli_in_dir(&socket_path, args, &repo);
    let placed = reserve(&["reserve", "src/app.rs", "--agent", "alpha"]);
    assert!(
        placed.status.success(),
        "{}",
        String::from_utf8_lossy(&placed.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&placed.stdout),
        "reserved src/app.rs\n"
    );
    let conflict = error_envelope(&reserve(&["reserve", "src/", "--agent", "beta"]));
    assert_eq!(conflict["id"], "cli:reserve:add");
    assert_eq!(conflict["error"]["code"], "reservation_conflict");
    let held = &conflict["error"]["conflicts"][0];
    assert_eq!(held["path"], "src/app.rs");
    assert_eq!(held["holder"], "alpha");
    assert_eq!(held["agent"], "alpha");
    assert!(held["task"].is_null());
    assert!(held["since"].is_u64() && held["expires_at"].is_u64());
    assert_eq!(
        held["expires_at"].as_u64().unwrap() - held["since"].as_u64().unwrap(),
        3_600_000,
        "the default ttl comes from [tasks] reservation_ttl"
    );
    let list = || {
        run_cli_json_in_dir(&socket_path, &["reserve", "list", "--json"], &repo)["result"]
            ["reservations"]
            .as_array()
            .unwrap()
            .iter()
            .map(|reservation| {
                (
                    reservation["path"].as_str().unwrap().to_owned(),
                    reservation["holder"].as_str().unwrap().to_owned(),
                )
            })
            .collect::<Vec<_>>()
    };
    assert_eq!(
        list(),
        [("src/app.rs".to_owned(), "alpha".to_owned())],
        "nothing else was reserved"
    );

    // Directory versus file, both ways; the holder's own overlap is fine.
    assert!(reserve(&["reserve", "docs/", "--agent", "alpha"])
        .status
        .success());
    assert_eq!(
        error_envelope(&reserve(&["reserve", "docs/guide.md", "--agent", "beta"]))["error"]
            ["conflicts"][0]["path"],
        "docs"
    );
    assert!(reserve(&["reserve", "lib/x.rs", "--agent", "alpha"])
        .status
        .success());
    assert_eq!(
        error_envelope(&reserve(&["reserve", "lib", "--agent", "beta"]))["error"]["conflicts"][0]
            ["path"],
        "lib/x.rs"
    );
    // A sibling that only shares a prefix is free.
    assert!(reserve(&["reserve", "lib/x.rs.bak", "--agent", "beta"])
        .status
        .success());
    assert!(reserve(&["reserve", "src", "--agent", "alpha"])
        .status
        .success());
    // All or nothing: a free path next to a conflicting one is not reserved.
    error_envelope(&reserve(&[
        "reserve",
        "LICENSE",
        "src/app.rs",
        "--agent",
        "beta",
    ]));
    let paths = list();
    assert_eq!(paths.len(), 5, "{paths:?}");
    assert!(!paths.iter().any(|(path, _)| path == "LICENSE"));

    // Outside the repository: `..`, an absolute path elsewhere, and the root itself.
    assert_eq!(
        error_envelope(&reserve(&["reserve", "../x", "--agent", "beta"]))["error"]["code"],
        "path_outside_repo"
    );
    assert_eq!(
        error_envelope(&reserve(&["reserve", "/etc/passwd", "--agent", "beta"]))["error"]["code"],
        "path_outside_repo"
    );
    assert_eq!(
        error_envelope(&reserve(&["reserve", ".", "--agent", "beta"]))["error"]["code"],
        "reservation_invalid_path"
    );
    let inside = format!("{repo_str}/README.md");
    let made_relative = reserve(&["reserve", inside.as_str(), "--agent", "beta"]);
    assert!(
        made_relative.status.success(),
        "an absolute path inside the repository is made relative: {}",
        String::from_utf8_lossy(&made_relative.stderr)
    );
    assert_eq!(
        String::from_utf8_lossy(&made_relative.stdout),
        "reserved README.md\n"
    );
    assert_eq!(
        error_envelope(&reserve(&[
            "reserve", "x", "--task", "t9", "--agent", "beta"
        ]))["error"]["code"],
        "task_not_found"
    );
    let columns = reserve(&["reserve", "list"]);
    assert!(
        String::from_utf8_lossy(&columns.stdout).contains("src/app.rs\talpha\t-\t"),
        "{}",
        String::from_utf8_lossy(&columns.stdout)
    );

    // Release by path and all at once; another holder's paths are left alone.
    let released = run_cli_json_in_dir(
        &socket_path,
        &["reserve", "release", "src/app.rs", "--json"],
        &repo,
    );
    assert_eq!(released["result"]["type"], "reservations_released");
    assert_eq!(released["result"]["released"][0]["path"], "src/app.rs");
    // Without paths or --all it is a usage error; the server's invalid_params is for socket callers.
    assert_eq!(reserve(&["reserve", "release"]).status.code(), Some(2));
    let every = run_cli_json_in_dir(
        &socket_path,
        &["reserve", "release", "--all", "--json"],
        &repo,
    );
    assert!(every["result"]["released"].as_array().unwrap().len() >= 4);
    assert!(list().is_empty());

    // A pane holds its own reservations, whatever --agent says, and loses them when it closes.
    let spawned = run_cli_json(
        &socket_path,
        &[
            "agent", "spawn", "worker-a", "--kind", "pi", "--cwd", repo_str,
        ],
    );
    let pane = spawned["result"]["agent"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(reserve(&["reserve", "docs", "--agent", "human"])
        .status
        .success());
    run_cli_json(&socket_path, &["agent", "prompt", &pane, "reserve src"]);
    let records = wait_for_recorded(&out, &[pane.as_str()], "reserve-src");
    let (reserved, exit) = (&records[0].0, records[0].1);
    assert_eq!(exit, 0, "{reserved}");
    assert_eq!(reserved["result"]["reservations"][0]["holder"], "worker-a");
    let after = run_cli_json_in_dir(&socket_path, &["reserve", "list", "--json"], &repo);
    let src = after["result"]["reservations"]
        .as_array()
        .unwrap()
        .iter()
        .find(|reservation| reservation["path"] == "src")
        .unwrap();
    assert_eq!(src["agent"], "worker-a");
    assert_eq!(src["pane_id"], pane);
    // A directory the pane reserves conflicts with the human's file.
    run_cli_json(&socket_path, &["agent", "prompt", &pane, "reserve docs"]);
    let records = wait_for_recorded(&out, &[pane.as_str()], "reserve-docs");
    let (refused, exit) = (&records[0].0, records[0].1);
    assert_eq!(exit, 1, "{refused}");
    assert_eq!(refused["error"]["code"], "reservation_conflict");
    assert_eq!(refused["error"]["conflicts"][0]["holder"], "human");
    run_cli_json(&socket_path, &["pane", "close", &pane]);
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            !list().iter().any(|(path, _)| path == "src")
        }),
        "a closed pane's reservations end: {:?}",
        list()
    );
    assert!(list().contains(&("docs".to_owned(), "human".to_owned())));

    // One private file per repository under the state directory.
    let tasks_dir = base
        .join("runtime")
        .join("state")
        .join(app_dir_name())
        .join("tasks");
    let files: Vec<PathBuf> = fs::read_dir(&tasks_dir)
        .unwrap()
        .flatten()
        .map(|entry| entry.path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "json")
        })
        .collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert_eq!(
        fs::metadata(&files[0]).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let file: serde_json::Value =
        serde_json::from_str(&fs::read_to_string(&files[0]).unwrap()).unwrap();
    assert_eq!(file["version"], 1);

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn task_mutations_are_journaled_and_reads_are_not() {
    let base = unique_test_dir();
    let repo = committed_repo(&base);
    let socket_path = base.join("runtime").join("orbix.sock");
    let orbix = spawn_orbix(&base.join("config"), &base.join("runtime"), &socket_path);
    wait_for_socket(&socket_path, Duration::from_secs(5));
    run_cli_json_in_dir(&socket_path, &["task", "add", "Fix login"], &repo);
    run_cli_json_in_dir(&socket_path, &["task", "list", "--json"], &repo);
    run_cli_in_dir(&socket_path, &["task", "claim", "t9"], &repo);
    run_cli_in_dir(&socket_path, &["reserve", "src"], &repo);
    run_cli_json_in_dir(&socket_path, &["reserve", "list", "--json"], &repo);
    let envs = [(
        "XDG_STATE_HOME",
        base.join("runtime").join("state").display().to_string(),
    )];
    let tail = run_cli_json_with_env(
        &socket_path,
        &["audit", "tail", "--json", "-n", "10"],
        &[("XDG_STATE_HOME", envs[0].1.as_str())],
    );
    let methods: Vec<&str> = tail
        .as_array()
        .unwrap()
        .iter()
        .map(|record| record["method"].as_str().unwrap())
        .collect();
    assert_eq!(
        methods,
        ["task.add", "task.claim", "reserve.create"],
        "{tail}"
    );
    let refused = &tail.as_array().unwrap()[1];
    assert_eq!(refused["outcome"], "error");
    assert_eq!(refused["error"], "task_not_found");
    assert_eq!(refused["actor"]["kind"], "user");

    cleanup_spawned_orbix(orbix, base);
}
