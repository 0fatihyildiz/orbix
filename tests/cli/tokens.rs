use super::harness::*;

struct Server {
    orbix: SpawnedOrbix,
    socket_path: PathBuf,
    base: PathBuf,
    root_pane: String,
    workspace_id: String,
}

fn state_dir(base: &Path) -> PathBuf {
    base.join("state")
}

fn state_envs(base: &Path) -> [(&'static str, String); 1] {
    [("XDG_STATE_HOME", state_dir(base).display().to_string())]
}

fn spawn() -> Server {
    let base = unique_test_dir();
    let socket_path = base.join("runtime").join("orbix.sock");
    let envs = state_envs(&base);
    let envs: [(&str, &str); 1] = [(envs[0].0, envs[0].1.as_str())];
    let orbix = spawn_orbix_with_env(
        &base.join("config"),
        &base.join("runtime"),
        &socket_path,
        None,
        "onboarding = false\n",
        &envs,
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));
    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let root_pane = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let workspace_id = run_cli_json(&socket_path, &["workspace", "list"])["result"]["workspaces"]
        [0]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    Server {
        orbix,
        socket_path,
        base,
        root_pane,
        workspace_id,
    }
}

fn create_token(server: &Server, args: &[&str]) -> String {
    let envs = state_envs(&server.base);
    let envs: [(&str, &str); 1] = [(envs[0].0, envs[0].1.as_str())];
    let mut full = vec!["token", "create"];
    full.extend_from_slice(args);
    let output = run_cli_with_env(&server.socket_path, &full, &envs);
    assert!(
        output.status.success(),
        "token create failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let token = String::from_utf8_lossy(&output.stdout).trim().to_string();
    assert!(token.starts_with("orbix_t"), "{token}");
    assert!(String::from_utf8_lossy(&output.stderr).contains("shown only once"));
    token
}

/// Runs the CLI with a token, as no pane.
fn with_token(server: &Server, token: &str, args: &[&str]) -> std::process::Output {
    let envs = state_envs(&server.base);
    run_cli_with_env(
        &server.socket_path,
        args,
        &[("ORBIX_TOKEN", token), (envs[0].0, envs[0].1.as_str())],
    )
}

fn with_token_json(server: &Server, token: &str, args: &[&str]) -> serde_json::Value {
    parse_cli_json_output(args, with_token(server, token, args))
}

fn assert_error(output: &std::process::Output, code: &str, message: &str) {
    assert_eq!(
        output.status.code(),
        Some(1),
        "{message}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
    assert_eq!(error["error"]["code"], code, "{error}");
    assert_eq!(error["error"]["message"], message, "{error}");
}

#[test]
fn a_read_only_token_reads_but_cannot_write_manage_or_mint_tokens() {
    let server = spawn();
    let token = create_token(
        &server,
        &["--grants", "read", "--name", "ci", "--ttl", "1h"],
    );

    let listed = with_token_json(&server, &token, &["pane", "list"]);
    assert_eq!(listed["result"]["panes"].as_array().unwrap().len(), 1);
    assert!(with_token(&server, &token, &["agent", "list"])
        .status
        .success());
    let send = with_token(&server, &token, &["agent", "send", "worker", "hi"]);
    assert_eq!(send.status.code(), Some(1));
    let error: serde_json::Value = serde_json::from_slice(&send.stderr).unwrap();
    assert_eq!(error["error"]["code"], "permission_denied");
    assert!(error["error"]["message"]
        .as_str()
        .unwrap()
        .ends_with(" lacks grant write for agent.send"));
    // `server stop` reports refusals in the session-stop shape.
    let denied = with_token(&server, &token, &["server", "stop"]);
    assert_eq!(denied.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&denied.stderr);
    assert!(
        stderr.contains("\"code\":\"permission_denied\"")
            && stderr.contains(" lacks grant manage for server.stop"),
        "{stderr}"
    );
    assert!(run_cli_json(&server.socket_path, &["pane", "list"])
        .get("error")
        .is_none());
    let mint = with_token(&server, &token, &["token", "create", "--grants", "read"]);
    assert_eq!(mint.status.code(), Some(1));
    let mint: serde_json::Value = serde_json::from_slice(&mint.stderr).unwrap();
    assert_eq!(mint["error"]["code"], "permission_denied");
    assert!(mint["error"]["message"]
        .as_str()
        .unwrap()
        .ends_with(" lacks grant manage for token.create"));

    // The store holds a digest, never the secret; the listing shows no secret.
    let envs = state_envs(&server.base);
    let envs: [(&str, &str); 1] = [(envs[0].0, envs[0].1.as_str())];
    let tokens_json = state_dir(&server.base)
        .join(app_dir_name())
        .join("tokens.json");
    let on_disk = fs::read_to_string(&tokens_json).unwrap();
    let secret = token
        .strip_prefix("orbix_")
        .unwrap()
        .split_once('_')
        .unwrap()
        .1;
    assert!(!on_disk.contains(secret), "the secret is persisted");
    assert!(!on_disk.contains(&token));
    assert!(on_disk.contains("\"name\":\"ci\""));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = fs::metadata(&tokens_json).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
    }
    let list = run_cli_json_with_env(&server.socket_path, &["token", "list", "--json"], &envs);
    assert_eq!(list["result"]["type"], "token_list");
    assert_eq!(list["result"]["tokens"].as_array().unwrap().len(), 1);
    let info = &list["result"]["tokens"][0];
    assert_eq!(info["name"], "ci");
    assert_eq!(info["grants"], serde_json::json!(["read"]));
    assert!(info["expires_at"].as_u64().unwrap() > info["created_at"].as_u64().unwrap());
    assert!(info.get("secret_hash").is_none());
    let text = run_cli_with_env(&server.socket_path, &["token", "list"], &envs);
    assert!(
        String::from_utf8_lossy(&text.stdout).contains("\tci\tread\tall\texpires "),
        "{}",
        String::from_utf8_lossy(&text.stdout)
    );
    let token_id = info["id"].as_str().unwrap().to_string();

    // Revoke, and the token is refused from then on.
    let revoked = run_cli_json_with_env(
        &server.socket_path,
        &["token", "revoke", "--json", &token_id],
        &envs,
    );
    assert_eq!(revoked["result"]["type"], "token_revoked");
    assert!(revoked["result"]["token"]["revoked_at"].is_u64());
    assert_error(
        &with_token(&server, &token, &["pane", "list"]),
        "invalid_token",
        "token revoked",
    );
    let missing = run_cli_with_env(&server.socket_path, &["token", "revoke", "tmissing"], &envs);
    assert_eq!(missing.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&missing.stderr).contains("token_not_found"));

    // Unknown and malformed tokens are refused before any method runs.
    assert_error(
        &with_token(&server, "orbix_tdeadbeef_nope", &["pane", "list"]),
        "invalid_token",
        "unknown token",
    );
    assert_error(
        &with_token(&server, "garbage", &["pane", "list"]),
        "invalid_token",
        "unknown token",
    );

    // The journal names the token behind its requests, allowed or denied.
    let manage = create_token(&server, &["--grants", "read,manage", "--name", "ops"]);
    let renamed = with_token_json(
        &server,
        &manage,
        &["pane", "rename", &server.root_pane, "ops-pane"],
    );
    assert!(renamed.get("error").is_none(), "{renamed}");
    let minted = with_token(
        &server,
        &manage,
        &["token", "create", "--grants", "read", "--json"],
    );
    assert!(
        minted.status.success(),
        "{}",
        String::from_utf8_lossy(&minted.stderr)
    );
    let minted: serde_json::Value = serde_json::from_slice(&minted.stdout).unwrap();
    assert_eq!(minted["result"]["type"], "token_created");
    assert!(minted["result"]["token"]
        .as_str()
        .unwrap()
        .starts_with("orbix_t"));
    let journal = run_cli_json_with_env(
        &server.socket_path,
        &["audit", "tail", "--json", "-n", "500"],
        &envs,
    );
    let listed = run_cli_json_with_env(&server.socket_path, &["token", "list", "--json"], &envs);
    let manage_id = listed["result"]["tokens"]
        .as_array()
        .unwrap()
        .iter()
        .find(|token| token["name"] == "ops")
        .unwrap()["id"]
        .as_str()
        .unwrap();
    let records: Vec<&serde_json::Value> = journal
        .as_array()
        .unwrap()
        .iter()
        .filter(|record| record["actor"]["kind"] == "token")
        .collect();
    assert!(records
        .iter()
        .any(|record| record["method"] == "token.create"
            && record["actor"]["token_id"] == manage_id
            && record["outcome"] == "ok"));
    assert!(records.iter().any(|record| record["method"] == "agent.send"
        && record["actor"]["token_id"] == token_id
        && record["error"] == "permission_denied"));
    assert!(records
        .iter()
        .any(|record| record["method"] == "token.create"
            && record["actor"]["token_id"] == token_id
            && record["error"] == "permission_denied"));
    for record in records {
        assert!(record.get("auth").is_none());
        assert!(!record.to_string().contains(secret));
    }

    cleanup_spawned_orbix(server.orbix, server.base);
}

#[test]
fn tokens_expire_are_scoped_and_a_pane_context_caller_needs_manage_to_mint() {
    let server = spawn();
    let root = server.root_pane.clone();
    let workspace_id = server.workspace_id.clone();

    // A lifetime of one millisecond is over before the next request.
    let expired = create_token(&server, &["--grants", "read", "--ttl", "1"]);
    assert_error(
        &with_token(&server, &expired, &["pane", "list"]),
        "invalid_token",
        "token expired",
    );

    // A workspace-scoped token stays in its workspace and cannot create outside it.
    let scoped = create_token(
        &server,
        &[
            "--grants",
            "read,write,spawn",
            "--workspace",
            &workspace_id,
            "--name",
            "w1",
        ],
    );
    assert!(with_token(&server, &scoped, &["pane", "list"])
        .status
        .success());
    assert!(with_token(
        &server,
        &scoped,
        &["pane", "split", "--direction", "right", "--no-focus"]
    )
    .status
    .success());
    let denied = with_token(&server, &scoped, &["workspace", "create"]);
    let denied: serde_json::Value = serde_json::from_slice(&denied.stderr).unwrap();
    assert_eq!(denied["error"]["code"], "permission_denied");
    assert!(denied["error"]["message"]
        .as_str()
        .unwrap()
        .contains(&format!("scoped to workspace {workspace_id}")));
    let other = with_token(&server, &scoped, &["pane", "list", "--workspace", "w999"]);
    let other: serde_json::Value = serde_json::from_slice(&other.stderr).unwrap();
    assert_eq!(other["error"]["code"], "permission_denied");
    assert!(other["error"]["message"]
        .as_str()
        .unwrap()
        .contains(&format!("scoped to workspace {workspace_id}")));

    // A team-scoped token only reaches its team; requests that name no team are narrowed.
    let team = create_token(
        &server,
        &["--grants", "read,orchestrate", "--team", "backend"],
    );
    // The team was written into a request that named none: no agent carries it.
    let narrowed = with_token(&server, &team, &["agent", "broadcast", "note"]);
    assert_eq!(narrowed.status.code(), Some(1));
    let narrowed: serde_json::Value = serde_json::from_slice(&narrowed.stderr).unwrap();
    assert_eq!(narrowed["error"]["code"], "team_not_found", "{narrowed}");
    assert!(narrowed["error"]["message"]
        .as_str()
        .unwrap()
        .contains("team backend"));
    let widened = with_token(
        &server,
        &team,
        &["agent", "broadcast", "note", "--team", "frontend"],
    );
    assert_eq!(widened.status.code(), Some(1));
    let widened: serde_json::Value = serde_json::from_slice(&widened.stderr).unwrap();
    assert_eq!(widened["error"]["code"], "permission_denied");

    // A pane an agent created cannot mint a token; the user can.
    let split = run_cli_with_env(
        &server.socket_path,
        &["pane", "split", "--direction", "right", "--no-focus"],
        &[("ORBIX_PANE_ID", root.as_str())],
    );
    let split: serde_json::Value = serde_json::from_slice(&split.stdout).unwrap();
    let worker = split["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let envs = state_envs(&server.base);
    let mint = run_cli_with_env(
        &server.socket_path,
        &["token", "create", "--grants", "read"],
        &[
            ("ORBIX_PANE_ID", worker.as_str()),
            (envs[0].0, envs[0].1.as_str()),
        ],
    );
    assert_error(
        &mint,
        "permission_denied",
        &format!("pane {worker} lacks grant manage for token.create"),
    );
    let list = run_cli_json_with_env(
        &server.socket_path,
        &["token", "list", "--json"],
        &[(envs[0].0, envs[0].1.as_str())],
    );
    assert_eq!(
        list["result"]["tokens"].as_array().unwrap().len(),
        3,
        "the denied mint created nothing"
    );

    // Unknown grants and lifetimes are usage errors before anything is sent.
    let bogus = run_cli_with_env(
        &server.socket_path,
        &["token", "create", "--grants", "admin"],
        &[(envs[0].0, envs[0].1.as_str())],
    );
    assert_eq!(bogus.status.code(), Some(2));
    let bogus = run_cli_with_env(
        &server.socket_path,
        &["token", "create", "--grants", "read", "--ttl", "forever"],
        &[(envs[0].0, envs[0].1.as_str())],
    );
    assert_eq!(bogus.status.code(), Some(2));

    cleanup_spawned_orbix(server.orbix, server.base);
}
