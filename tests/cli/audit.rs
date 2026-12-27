use super::harness::*;

fn journal_path(base: &Path) -> PathBuf {
    base.join("state").join(app_dir_name()).join("audit.jsonl")
}

/// The journal lives under `XDG_STATE_HOME`, so every server and CLI process in
/// a test gets the same directory under the test base.
fn envs(base: &Path) -> [(&'static str, String); 1] {
    [("XDG_STATE_HOME", base.join("state").display().to_string())]
}

fn as_envs<'a>(envs: &'a [(&'static str, String)]) -> [(&'a str, &'a str); 1] {
    [(envs[0].0, envs[0].1.as_str())]
}

fn records(base: &Path, socket_path: &Path, limit: &str) -> Vec<serde_json::Value> {
    let envs = envs(base);
    let value = run_cli_json_with_env(
        socket_path,
        &["audit", "tail", "--json", "-n", limit],
        &as_envs(&envs),
    );
    value.as_array().unwrap().clone()
}

fn spawn(base: &Path, socket_path: &Path) -> SpawnedOrbix {
    let envs = envs(base);
    let orbix = spawn_orbix_with_env(
        &base.join("config"),
        &base.join("runtime"),
        socket_path,
        None,
        "onboarding = false\n",
        &as_envs(&envs),
    );
    wait_for_socket(socket_path, Duration::from_secs(5));
    orbix
}

#[test]
fn mutating_requests_are_journaled_redacted_and_chained() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let socket_path = base.join("runtime").join("orbix.sock");
    let orbix = spawn(&base, &socket_path);
    let envs = envs(&base);
    let envs = as_envs(&envs);

    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let split = run_cli_json(
        &socket_path,
        &["pane", "split", "--direction", "right", "--no-focus"],
    );
    let new_pane = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert!(run_cli(
        &socket_path,
        &["pane", "run", &new_pane, "echo token=abc123def deploy"],
    )
    .status
    .success());
    let missing = run_cli(&socket_path, &["pane", "close", "w999-1"]);
    assert_eq!(missing.status.code(), Some(1));
    // Reads are not journaled.
    run_cli_json(&socket_path, &["pane", "list"]);

    let journal = journal_path(&base);
    let status = run_cli_json_with_env(&socket_path, &["audit", "status", "--json"], &envs);
    assert_eq!(status["id"], "cli:audit:status");
    assert_eq!(status["exists"], true);
    assert_eq!(status["records"], 4);
    assert_eq!(status["last_method"], "pane.close");
    let dir_mode = fs::metadata(base.join("state").join(app_dir_name()))
        .unwrap()
        .permissions()
        .mode()
        & 0o777;
    let file_mode = fs::metadata(&journal).unwrap().permissions().mode() & 0o777;
    assert_eq!(dir_mode, 0o700);
    assert_eq!(file_mode, 0o600);

    let records = records(&base, &socket_path, "50");
    assert_eq!(records.len(), 4);
    let by_method: std::collections::BTreeMap<&str, &serde_json::Value> = records
        .iter()
        .map(|record| (record["method"].as_str().unwrap(), record))
        .collect();
    assert_eq!(
        records
            .iter()
            .map(|r| r["seq"].as_u64().unwrap())
            .collect::<Vec<_>>(),
        vec![1, 2, 3, 4]
    );
    for pair in records.windows(2) {
        assert_eq!(pair[1]["prev_hash"], pair[0]["hash"]);
    }
    assert_eq!(records[0]["prev_hash"], "0".repeat(64));
    for record in &records {
        assert_eq!(record["actor"]["kind"], "user");
        assert_eq!(record["hash"].as_str().unwrap().len(), 64);
        assert!(record["ts"].as_u64().unwrap() > 1_700_000_000_000);
    }
    let create = by_method["workspace.create"];
    assert_eq!(create["outcome"], "ok");
    assert_eq!(create["params"]["cwd"], base.display().to_string());
    let split = by_method["pane.split"];
    assert_eq!(split["outcome"], "ok");
    let run = by_method["pane.send_input"];
    assert_eq!(run["outcome"], "ok");
    assert_eq!(run["params"]["pane_id"], new_pane);
    let text = &run["params"]["text"];
    assert_eq!(text["redacted_preview"], "echo [redacted] deploy");
    assert_eq!(run["params"]["keys"], serde_json::json!(["Enter"]));
    assert_eq!(text["length"], "echo token=abc123def deploy".len());
    assert_eq!(text["sha256"].as_str().unwrap().len(), 64);
    assert!(run["params"].get("command").is_none());
    assert!(run["params"]["text"].get("redacted_preview").is_some());
    assert!(run["params"]["text"].as_object().unwrap().len() == 3);
    let close = by_method["pane.close"];
    assert_eq!(close["outcome"], "error");
    assert_eq!(close["error"], "pane_not_found");
    assert!(records[0].get("error").is_none());
    assert!(!fs::read_to_string(&journal).unwrap().contains("abc123def"));

    let verify = run_cli_json_with_env(&socket_path, &["audit", "verify", "--json"], &envs);
    assert_eq!(verify["id"], "cli:audit:verify");
    assert_eq!(verify["ok"], true);
    assert_eq!(verify["count"], 4);
    assert_eq!(verify["path"], journal.display().to_string());
    assert!(verify.get("error").is_none());
    assert!(verify["first_ts"].as_u64() <= verify["last_ts"].as_u64());

    let tail_text = run_cli_with_env(&socket_path, &["audit", "tail", "-n", "1"], &envs);
    assert!(tail_text.status.success());
    let text = String::from_utf8_lossy(&tail_text.stdout);
    assert!(
        text.contains("user ")
            && text.contains(" pane.close ")
            && text.contains(" error pane_not_found "),
        "{text}"
    );
    assert!(text.contains("{\"pane_id\":\"w999-1\"}"), "{text}");

    cleanup_spawned_orbix(orbix, base);
}

#[test]
fn verify_reports_the_first_broken_record() {
    let base = unique_test_dir();
    let socket_path = base.join("runtime").join("orbix.sock");
    let orbix = spawn(&base, &socket_path);
    let envs = envs(&base);
    let envs = as_envs(&envs);
    // No journal yet: an absent file is a valid empty chain.
    let empty = run_cli_with_env(&socket_path, &["audit", "verify"], &envs);
    assert!(empty.status.success());
    let missing = run_cli_with_env(&socket_path, &["audit", "status"], &envs);
    assert!(missing.status.success());
    assert!(String::from_utf8_lossy(&missing.stdout).contains("no audit journal"));

    run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let split = run_cli_json(
        &socket_path,
        &["pane", "split", "--direction", "right", "--no-focus"],
    );
    let new_pane = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    run_cli_json(&socket_path, &["pane", "rename", &new_pane, "work"]);
    let journal = journal_path(&base);
    let original = fs::read_to_string(&journal).unwrap();
    assert_eq!(original.lines().count(), 3);

    // One byte changed in the third record.
    let tampered = original.replacen("\"pane.rename\"", "\"pane.renamf\"", 1);
    assert_eq!(tampered.len(), original.len());
    fs::write(&journal, &tampered).unwrap();
    let verify = run_cli_with_env(&socket_path, &["audit", "verify", "--json"], &envs);
    assert_eq!(verify.status.code(), Some(1));
    assert!(verify.stdout.is_empty());
    let report: serde_json::Value = serde_json::from_slice(&verify.stderr).unwrap();
    assert_eq!(report["id"], "cli:audit:verify");
    assert_eq!(report["ok"], false);
    assert_eq!(report["broken_seq"], 3);
    assert_eq!(report["count"], 2);
    assert_eq!(report["error"]["code"], "audit_chain_broken");
    assert!(report["error"]["message"]
        .as_str()
        .unwrap()
        .contains("record 3: hash"));

    // A record removed in the middle.
    let lines: Vec<&str> = original.lines().collect();
    fs::write(&journal, format!("{}\n{}\n", lines[0], lines[2])).unwrap();
    let verify = run_cli_with_env(&socket_path, &["audit", "verify"], &envs);
    assert_eq!(verify.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&verify.stderr).contains("expected seq 2, found 3"));

    // Restored.
    fs::write(&journal, &original).unwrap();
    let verify = run_cli_with_env(&socket_path, &["audit", "verify", "--json"], &envs);
    assert_eq!(verify.status.code(), Some(0));
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&verify.stdout).unwrap()["count"],
        3
    );

    let usage = run_cli_with_env(&socket_path, &["audit", "tail", "-n", "0"], &envs);
    assert_eq!(usage.status.code(), Some(2));
    let usage = run_cli_with_env(&socket_path, &["audit", "bogus"], &envs);
    assert_eq!(usage.status.code(), Some(2));
    cleanup_spawned_orbix(orbix, base);
}
