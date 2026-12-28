use super::harness::*;

/// A fake `pi` that reports idle, answers every message back, and keeps working while a
/// task containing "hold" is pending, so a run stays alive until it is stopped.
fn write_fake_pi(bin: &Path, prompts: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    let fake_pi = bin.join("pi");
    fs::write(
        &fake_pi,
        format!(
            "#!/bin/sh\nexport ORBIX_AGENT=pi\nreport() {{ '{0}' pane report-agent \"$ORBIX_PANE_ID\" --source custom:fake-pi --agent pi --state \"$1\" >/dev/null 2>&1; }}\nreport idle\nwhile IFS= read -r line; do\n  printf '%s\\n' \"$line\" >> '{1}'\n  case \"$line\" in\n    *hold*) report working; while IFS= read -r ignored; do :; done ;;\n  esac\n  report working\n  '{0}' agent send user \"reply to: $line\" --no-inject >/dev/null 2>&1\n  /bin/sleep 0.3\n  report idle\ndone\n",
            env!("CARGO_BIN_EXE_orbix"),
            prompts.display(),
        ),
    )
    .unwrap();
    fs::set_permissions(&fake_pi, fs::Permissions::from_mode(0o755)).unwrap();
}

/// A fake container runtime that stands in for `docker`: every invocation is appended to
/// `$ORBIX_FAKE_RUNTIME_LOG`, a `run` records one container per launch label under
/// `$ORBIX_FAKE_RUNTIME_STATE` and then runs the agent locally, `ps` lists the recorded
/// containers that match the label filters, and `rm` forgets them.
fn write_fake_runtime(bin: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    let runtime = bin.join("docker");
    fs::write(
        &runtime,
        r#"#!/bin/sh
echo "$*" >> "$ORBIX_FAKE_RUNTIME_LOG"
state="$ORBIX_FAKE_RUNTIME_STATE"
case "${1:-}" in
  info)
    if [ -n "${ORBIX_FAKE_RUNTIME_INFO_FAIL:-}" ]; then
      echo "Cannot connect to the Docker daemon at unix:///var/run/docker.sock" >&2
      exit 1
    fi
    echo "{}"
    exit 0
    ;;
  --version)
    echo "Docker version 27.0.0-fake"
    exit 0
    ;;
esac
case "${1:-}" in
  run)
    shift
    labels=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --label) labels="$labels $2"; shift 2 ;;
        -v|-w|--network|-e) shift 2 ;;
        --rm|-it) shift ;;
        *) shift; break ;;
      esac
    done
    launch=""
    for label in $labels; do
      case "$label" in dev.orbix.launch=*) launch="${label#dev.orbix.launch=}" ;; esac
    done
    mkdir -p "$state"
    printf '%s\n' "$labels" > "$state/$launch"
    exec "$@"
    ;;
  ps)
    shift
    format=""
    filters=""
    while [ $# -gt 0 ]; do
      case "$1" in
        --filter) filters="$filters $2"; shift 2 ;;
        --format) format="$2"; shift 2 ;;
        *) shift ;;
      esac
    done
    [ -d "$state" ] || exit 0
    for container in "$state"/*; do
      [ -f "$container" ] || continue
      content="$(cat "$container")"
      matches=1
      for filter in $filters; do
        case "$filter" in label=*) want="${filter#label=}" ;; *) continue ;; esac
        found=0
        for label in $content; do
          [ "$label" = "$want" ] && found=1
        done
        [ "$found" = 1 ] || matches=0
      done
      [ "$matches" = 1 ] || continue
      id="$(basename "$container")"
      case "$format" in
        *Label*) printf '%s\t%s\n' "$id" "$id" ;;
        *) printf '%s\n' "$id" ;;
      esac
    done
    exit 0
    ;;
  rm)
    shift
    [ "${1:-}" = "-f" ] && shift
    for id in "$@"; do
      rm -f "$state/$id"
    done
    exit 0
    ;;
esac
echo "fake docker: unsupported invocation: $*" >&2
exit 1
"#,
    )
    .unwrap();
    fs::set_permissions(&runtime, fs::Permissions::from_mode(0o755)).unwrap();
}

struct Fixture {
    base: PathBuf,
    config_home: PathBuf,
    runtime_dir: PathBuf,
    socket_path: PathBuf,
    log: PathBuf,
    state: PathBuf,
}

impl Fixture {
    /// A committed repository with the fake agent and runtime on PATH, no server yet.
    fn new(tag: &str) -> (Self, PathBuf) {
        let base = unique_test_dir().join(tag);
        fs::create_dir_all(&base).unwrap();
        let repo = base.join("repo");
        create_committed_repo(&repo);
        let fixture = Self {
            config_home: base.join("config"),
            runtime_dir: base.join("runtime"),
            socket_path: base.join("runtime").join("orbix.sock"),
            log: base.join("runtime-log"),
            state: base.join("containers"),
            base,
        };
        write_fake_pi(&fixture.base.join("bin"), &fixture.base.join("pi-prompts"));
        write_fake_runtime(&fixture.base.join("bin"));
        (fixture, repo)
    }

    fn env(&self) -> Vec<(&'static str, String)> {
        vec![
            ("ORBIX_FAKE_RUNTIME_LOG", self.log.display().to_string()),
            ("ORBIX_FAKE_RUNTIME_STATE", self.state.display().to_string()),
        ]
    }

    fn spawn(&self, config_toml: &str, extra: &[(&'static str, String)]) -> SpawnedOrbix {
        let mut envs = self.env();
        envs.extend(extra.iter().cloned());
        let envs: Vec<(&str, &str)> = envs
            .iter()
            .map(|(key, value)| (*key, value.as_str()))
            .collect();
        let orbix = spawn_orbix_with_bin_ahead_and_env(
            &self.config_home,
            &self.runtime_dir,
            &self.socket_path,
            &self.base.join("bin"),
            &envs,
            config_toml,
        );
        wait_for_socket(&self.socket_path, Duration::from_secs(5));
        orbix
    }

    fn runtime_log(&self) -> Vec<String> {
        fs::read_to_string(&self.log)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    fn containers(&self) -> Vec<String> {
        let mut containers = fs::read_dir(&self.state)
            .map(|entries| {
                entries
                    .filter_map(|entry| entry.ok())
                    .map(|entry| entry.file_name().to_string_lossy().to_string())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();
        containers.sort();
        containers
    }

    fn journal(&self) -> Vec<String> {
        fs::read_to_string(
            self.runtime_dir
                .join("state")
                .join(app_dir_name())
                .join("audit.jsonl"),
        )
        .unwrap_or_default()
        .lines()
        .map(str::to_string)
        .collect()
    }

    fn cleanup(self, orbix: Option<SpawnedOrbix>) {
        let base = self.base;
        match orbix {
            Some(orbix) => cleanup_spawned_orbix(orbix, base),
            None => cleanup_test_base(&base),
        }
    }

    fn repo(&self) -> PathBuf {
        self.base.join("repo")
    }
}

/// `onboarding = false` with worktree checkouts under the test's own directory.
fn worktree_config(base: &Path) -> String {
    format!(
        "onboarding = false\n[worktrees]\ndirectory = \"{}\"\n",
        base.join("worktrees").display()
    )
}

const CONTAINER_CONFIG: &str = "onboarding = false
[isolation.container]
runtime = \"docker\"
image = \"fake-agent:1\"
env_passthrough = [\"ORBIX_FAKE_RUNTIME_STATE\"]
";

fn start_server(fixture: &Fixture, config_toml: &str) -> SpawnedOrbix {
    let orbix = fixture.spawn(config_toml, &[]);
    let created = run_cli_json(
        &fixture.socket_path,
        &[
            "workspace",
            "create",
            "--cwd",
            fixture.repo().to_str().unwrap(),
            "--focus",
        ],
    );
    assert_eq!(created["result"]["type"], "workspace_created");
    orbix
}

fn pane_count(socket_path: &Path) -> usize {
    run_cli_json(socket_path, &["pane", "list"])["result"]["panes"]
        .as_array()
        .map(|panes| panes.len())
        .unwrap_or(0)
}

fn spawn(socket_path: &Path, args: &[&str]) -> (std::process::Output, serde_json::Value) {
    let output = run_cli(socket_path, args);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    let json = serde_json::from_str::<serde_json::Value>(stdout.trim())
        .or_else(|_| serde_json::from_str::<serde_json::Value>(stderr.trim()))
        .unwrap_or(serde_json::Value::Null);
    (output, json)
}

#[test]
fn isolation_status_reports_levels_sandboxes_tools_and_repository_trust() {
    let (fixture, repo) = Fixture::new("status");
    let orbix = fixture.spawn("onboarding = false\n", &[]);
    let status = run_cli_json_in_dir(
        &fixture.socket_path,
        &["isolation", "status", "--json"],
        &repo,
    );
    let result = &status["result"];
    assert_eq!(result["type"], "isolation_status");
    let status = &result["status"];
    let levels: Vec<&str> = status["levels"]
        .as_array()
        .unwrap()
        .iter()
        .map(|level| level["level"].as_str().unwrap())
        .collect();
    assert_eq!(
        levels,
        ["none", "worktree", "agent-sandbox", "container", "microvm"]
    );
    assert_eq!(status["levels"][0]["available"], true);
    assert_eq!(status["levels"][1]["available"], true);
    assert_eq!(
        status["levels"][3]["refusal"]["reason"],
        "no [isolation.container] image is configured"
    );
    assert_eq!(
        status["levels"][3]["refusal"]["remedies"][0],
        "set [isolation.container] image in config.toml"
    );
    assert!(status["levels"][4]["refusal"]["reason"]
        .as_str()
        .unwrap()
        .contains("microvm"));
    let kinds: Vec<&str> = status["agent_sandboxes"]
        .as_array()
        .unwrap()
        .iter()
        .map(|kind| kind["kind"].as_str().unwrap())
        .collect();
    assert_eq!(kinds, ["claude", "codex"]);
    let tools: Vec<&str> = status["tools"]
        .as_array()
        .unwrap()
        .iter()
        .map(|tool| tool["state"].as_str().unwrap())
        .collect();
    assert_eq!(tools.len(), 4);
    assert_eq!(
        status["tools"][2]["state"], "missing",
        "bwrap is not installed here"
    );
    assert_eq!(status["untrusted_profile"], "container");
    assert_eq!(status["repository"]["trust"], "trusted");
    assert_eq!(status["repository"]["required_level"], "none");
    assert!(status["repository"]["common_dir"]
        .as_str()
        .unwrap()
        .ends_with(".git"));
    assert!(status["container_image"].is_null());

    // Repository trust round-trips, keyed by the repository, and drives the requirement.
    let untrusted =
        run_cli_json_in_dir(&fixture.socket_path, &["repo", "untrust", "--json"], &repo);
    assert_eq!(untrusted["result"]["type"], "repo_untrust");
    assert_eq!(untrusted["result"]["info"]["trust"], "untrusted");
    assert_eq!(untrusted["result"]["info"]["required_level"], "container");
    let status = run_cli_json_in_dir(&fixture.socket_path, &["repo", "status", "--json"], &repo);
    assert_eq!(status["result"]["info"]["trust"], "untrusted");
    let isolation = run_cli_json_in_dir(
        &fixture.socket_path,
        &["isolation", "status", "--json"],
        &repo,
    );
    assert_eq!(
        isolation["result"]["status"]["repository"]["required_level"],
        "container"
    );
    let trust_file = fixture
        .runtime_dir
        .join("state")
        .join(app_dir_name())
        .join("repo-trust.json");
    assert!(trust_file.is_file());
    let trusted = run_cli_json_in_dir(&fixture.socket_path, &["repo", "trust", "--json"], &repo);
    assert_eq!(trusted["result"]["type"], "repo_trust");
    assert_eq!(trusted["result"]["info"]["trust"], "trusted");
    let status = run_cli_json_in_dir(&fixture.socket_path, &["repo", "status", "--json"], &repo);
    assert_eq!(status["result"]["info"]["required_level"], "none");
    let outside = run_cli_json_in_dir(
        &fixture.socket_path,
        &["repo", "status", "--json"],
        &fixture.base,
    );
    assert_eq!(
        outside["result"]["info"]["trust"], "none",
        "the server's cwd is not a repository"
    );
    let missing = run_cli(
        &fixture.socket_path,
        &[
            "repo",
            "untrust",
            &fixture.base.join("nope").display().to_string(),
        ],
    );
    assert_eq!(missing.status.code(), Some(1));
    let missing: serde_json::Value = serde_json::from_slice(&missing.stderr).unwrap();
    assert_eq!(missing["error"]["code"], "repository_not_found");
    // Text output prints the same facts without JSON.
    let text = run_cli_in_dir(&fixture.socket_path, &["isolation", "status"], &repo);
    assert!(text.status.success());
    let text = String::from_utf8_lossy(&text.stdout);
    assert!(
        text.contains("isolation levels (profile: container)"),
        "{text}"
    );
    assert!(text.contains("none\tavailable"), "{text}");
    fixture.cleanup(Some(orbix));
}

#[test]
fn agent_spawn_refuses_levels_this_host_cannot_provide_and_creates_nothing() {
    let (fixture, _repo) = Fixture::new("refusals");
    let orbix = start_server(&fixture, "onboarding = false\n");
    let before = pane_count(&fixture.socket_path);
    let cases: [(&[&str], &str, &str); 5] = [
        (
            &[
                "agent",
                "spawn",
                "w",
                "--kind",
                "pi",
                "--isolation",
                "container",
            ],
            "isolation_unavailable",
            "no [isolation.container] image is configured",
        ),
        (
            &[
                "agent",
                "spawn",
                "w",
                "--kind",
                "pi",
                "--isolation",
                "microvm",
            ],
            "isolation_unavailable",
            "[isolation.microvm] command is not configured",
        ),
        (
            &[
                "agent",
                "spawn",
                "w",
                "--kind",
                "gemini",
                "--isolation",
                "agent-sandbox",
            ],
            "isolation_unavailable",
            "gemini documents no sandbox Orbix can switch on",
        ),
        (
            &[
                "agent",
                "spawn",
                "w",
                "--kind",
                "claude",
                "--isolation",
                "agent-sandbox",
            ],
            "isolation_unavailable",
            "bwrap is not on PATH",
        ),
        (
            &[
                "agent",
                "start",
                "w",
                "--kind",
                "pi",
                "--isolation",
                "worktree",
                "--pane",
                &lead_pane(&fixture),
            ],
            "isolation_unavailable",
            "the pane is not in its own worktree checkout",
        ),
    ];
    for (args, code, reason) in cases {
        let (output, json) = spawn(&fixture.socket_path, args);
        assert_eq!(output.status.code(), Some(1), "{args:?}: {json}");
        let error = &json["error"];
        assert_eq!(error["code"], code, "{args:?}");
        assert!(
            error["message"].as_str().unwrap().contains(reason),
            "{args:?}: {error}"
        );
        assert!(
            error["reason"].as_str().unwrap().contains(reason),
            "{args:?}: {error}"
        );
        assert!(
            !error["remedies"].as_array().unwrap().is_empty(),
            "{args:?}: {error}"
        );
        assert!(
            error["isolation"].is_null(),
            "the details are flattened beside the code"
        );
    }
    assert_eq!(
        pane_count(&fixture.socket_path),
        before,
        "nothing was created"
    );
    let listed = run_cli_json(&fixture.socket_path, &["agent", "list"]);
    assert!(listed["result"]["agents"].as_array().unwrap().is_empty());
    let worktrees = run_cli_json(&fixture.socket_path, &["worktree", "list"]);
    assert!(
        worktrees["result"]["worktrees"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["is_linked_worktree"] == false),
        "no checkout was created: {worktrees}"
    );
    fixture.cleanup(Some(orbix));
}

fn lead_pane(fixture: &Fixture) -> String {
    let panes = run_cli_json(&fixture.socket_path, &["pane", "list"]);
    panes["result"]["panes"][0]["pane_id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn an_untrusted_repository_refuses_lower_levels_and_inherits_its_requirement() {
    let (fixture, repo) = Fixture::new("untrusted");
    let orbix = start_server(&fixture, "onboarding = false\n");
    let untrusted =
        run_cli_json_in_dir(&fixture.socket_path, &["repo", "untrust", "--json"], &repo);
    assert_eq!(untrusted["result"]["info"]["trust"], "untrusted");
    let before = pane_count(&fixture.socket_path);
    let (output, json) = spawn(
        &fixture.socket_path,
        &["agent", "spawn", "w", "--kind", "pi", "--isolation", "none"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(json["error"]["code"], "isolation_required");
    assert_eq!(json["error"]["level"], "container");
    assert_eq!(
        json["error"]["reason"],
        "this repository is marked untrusted; isolation container or higher is required, not none"
    );
    assert_eq!(json["error"]["remedies"][0], "pass --isolation container");
    // `inherit` runs at the requirement; with no image on this host that is unavailable,
    // never a plain pane.
    let (output, json) = spawn(
        &fixture.socket_path,
        &["agent", "spawn", "w", "--kind", "pi"],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(json["error"]["code"], "isolation_unavailable");
    assert_eq!(json["error"]["level"], "container");
    assert_eq!(
        pane_count(&fixture.socket_path),
        before,
        "nothing was created"
    );
    // A worktree is below the requirement too.
    let (output, json) = spawn(
        &fixture.socket_path,
        &[
            "agent",
            "spawn",
            "w",
            "--kind",
            "pi",
            "--isolation",
            "worktree",
        ],
    );
    assert_eq!(output.status.code(), Some(1));
    assert_eq!(json["error"]["code"], "isolation_required");
    assert!(fixture.containers().is_empty());
    // Trusting again lets the plain spawn through.
    run_cli_json_in_dir(&fixture.socket_path, &["repo", "trust", "--json"], &repo);
    let started = run_cli_json_with_env(
        &fixture.socket_path,
        &["agent", "spawn", "w", "--kind", "pi"],
        &[],
    );
    assert_eq!(started["result"]["agent"]["isolation"]["level"], "none");
    fixture.cleanup(Some(orbix));
}

#[test]
fn a_worktree_isolated_spawn_creates_the_checkout_and_reports_the_level() {
    let (fixture, repo) = Fixture::new("worktree");
    // Checkouts land under the test's own directory, never in the real home.
    let orbix = start_server(&fixture, &worktree_config(&fixture.base));
    let started = run_cli_json(
        &fixture.socket_path,
        &[
            "agent",
            "spawn",
            "reviewer",
            "--kind",
            "pi",
            "--isolation",
            "worktree",
            "--cwd",
            repo.to_str().unwrap(),
        ],
    );
    assert_eq!(started["result"]["type"], "agent_spawned");
    assert_eq!(started["result"]["isolation"]["level"], "worktree");
    let pane = &started["result"]["pane"];
    let worktree_path = PathBuf::from(pane["cwd"].as_str().unwrap());
    assert!(
        worktree_path.join(".git").is_file(),
        "a linked worktree checkout"
    );
    assert_ne!(worktree_path, fs::canonicalize(&repo).unwrap());
    let agent = run_cli_json(&fixture.socket_path, &["agent", "get", "reviewer"]);
    assert_eq!(agent["result"]["agent"]["isolation"]["level"], "worktree");
    let listed = run_cli_json(&fixture.socket_path, &["pane", "list"]);
    let reported = listed["result"]["panes"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["pane_id"] == pane["pane_id"])
        .unwrap();
    assert_eq!(reported["isolation"]["level"], "worktree");
    let worktrees = run_cli_json_in_dir(&fixture.socket_path, &["worktree", "list"], &repo);
    assert!(
        worktrees["result"]["worktrees"]
            .as_array()
            .unwrap()
            .iter()
            .any(|entry| entry["is_linked_worktree"] == true
                && fs::canonicalize(entry["path"].as_str().unwrap()).ok()
                    == fs::canonicalize(&worktree_path).ok()),
        "{worktrees}"
    );
    fixture.cleanup(Some(orbix));
}

#[test]
fn a_container_isolated_agent_is_labelled_and_removed_with_its_pane() {
    let (fixture, _repo) = Fixture::new("container");
    let orbix = start_server(&fixture, CONTAINER_CONFIG);
    let status = run_cli_json(&fixture.socket_path, &["isolation", "status", "--json"]);
    assert_eq!(
        status["result"]["status"]["levels"][3]["available"], true,
        "the fake runtime answers info"
    );
    assert_eq!(
        status["result"]["status"]["container_image"],
        "fake-agent:1"
    );
    assert_eq!(status["result"]["status"]["container_runtime"], "docker");

    let started = run_cli_json(
        &fixture.socket_path,
        &[
            "agent",
            "spawn",
            "w",
            "--kind",
            "pi",
            "--isolation",
            "container",
        ],
    );
    assert_eq!(started["result"]["type"], "agent_spawned", "{started}");
    let isolation = &started["result"]["isolation"];
    assert_eq!(isolation["level"], "container");
    assert_eq!(isolation["runtime"], "docker");
    assert_eq!(isolation["image"], "fake-agent:1");
    assert_eq!(isolation["network"], "none");
    assert_eq!(isolation["read_only"], false);
    assert!(isolation["workdir"].as_str().unwrap().ends_with("repo"));
    let pane_id = started["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    let argv = started["result"]["argv"].as_array().unwrap();
    assert_eq!(argv[0], "docker");
    assert_eq!(argv[1], "run");
    let labels: Vec<&str> = argv
        .iter()
        .filter(|word| word.as_str().unwrap().starts_with("dev.orbix."))
        .map(|word| word.as_str().unwrap())
        .collect();
    assert!(
        labels[0].starts_with(&format!("dev.orbix.isolation={pane_id}")),
        "{labels:?}"
    );
    assert!(labels[1].starts_with("dev.orbix.session="));
    let agent = run_cli_json(&fixture.socket_path, &["agent", "get", "w"]);
    assert_eq!(agent["result"]["agent"]["isolation"]["level"], "container");
    let containers = fixture.containers();
    assert_eq!(containers.len(), 1, "one labelled container");
    let recorded = fs::read_to_string(fixture.state.join(&containers[0])).unwrap();
    assert!(
        recorded.contains(&format!("dev.orbix.isolation={pane_id}")),
        "{recorded}"
    );
    assert!(recorded.contains("dev.orbix.session="), "{recorded}");
    assert!(
        fixture
            .runtime_log()
            .iter()
            .any(|line| line.starts_with("run --rm -it")
                && line.contains(&format!("dev.orbix.isolation={pane_id}"))),
        "{:?}",
        fixture.runtime_log()
    );

    // Closing the pane removes the container by its labels and journals the removal.
    let closed = run_cli_json(&fixture.socket_path, &["pane", "close", &pane_id]);
    assert_eq!(closed["result"]["type"], "ok");
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.containers().is_empty()
        }),
        "the container goes with its pane: {:?}",
        fixture.runtime_log()
    );
    let log = fixture.runtime_log();
    let removals = log.iter().filter(|line| line.starts_with("rm -f ")).count();
    assert_eq!(removals, 1, "exactly one rm: {log:?}");
    assert!(
        fixture.runtime_log().iter().any(|line| line
            .starts_with("ps --all --filter label=dev.orbix.session=")
            && line.contains(&format!("label=dev.orbix.isolation={pane_id}"))),
        "{:?}",
        fixture.runtime_log()
    );
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.journal().iter().any(|line| {
                line.contains("isolation.container_removed")
                    && line.contains(&format!("\"pane_id\":\"{pane_id}\""))
                    && line.contains("\"phase\":\"pane_close\"")
            })
        }),
        "{:?}",
        fixture.journal()
    );
    fixture.cleanup(Some(orbix));
}

#[test]
fn orchestrate_stop_removes_one_container_per_isolated_worker() {
    let (fixture, _repo) = Fixture::new("orchestrate");
    let orbix = start_server(&fixture, CONTAINER_CONFIG);
    let lead_pane = lead_pane(&fixture);
    let plan = fixture.base.join("plan.json");
    fs::write(
        &plan,
        r#"{"wait":false,"workers":[
            {"name":"worker-a","kind":"pi","isolation":"container","task":"hold the line"},
            {"name":"worker-b","kind":"pi","isolation":"container","task":"hold the line"},
            {"name":"worker-c","kind":"pi","isolation":"container","task":"hold the line"}]}"#,
    )
    .unwrap();
    let run = run_cli_with_env(
        &fixture.socket_path,
        &["orchestrate", "run", plan.to_str().unwrap(), "--no-wait"],
        &[("ORBIX_PANE_ID", lead_pane.as_str())],
    );
    assert!(
        run.status.success(),
        "{}",
        String::from_utf8_lossy(&run.stderr)
    );
    let run: serde_json::Value = serde_json::from_slice(&run.stdout).unwrap();
    let run_id = run["result"]["run"]["run_id"].as_str().unwrap().to_string();
    assert!(
        wait_until(Duration::from_secs(60), Duration::from_millis(100), || {
            fixture.containers().len() == 3
                && fixture
                    .runtime_log()
                    .iter()
                    .filter(|line| line.starts_with("run --rm -it"))
                    .count()
                    == 3
        }),
        "three labelled containers: {:?}",
        fixture.runtime_log()
    );
    let status = run_cli_json(&fixture.socket_path, &["orchestrate", "status", &run_id]);
    for worker in status["result"]["run"]["workers"].as_array().unwrap() {
        assert_eq!(worker["isolation"]["level"], "container", "{worker}");
    }
    let stopped = run_cli_json(&fixture.socket_path, &["orchestrate", "stop", &run_id]);
    assert_eq!(
        stopped["result"]["closed"].as_array().unwrap().len(),
        3,
        "{stopped}"
    );
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.containers().is_empty()
        }),
        "every container goes with its pane: {:?}",
        fixture.runtime_log()
    );
    let removals = fixture
        .runtime_log()
        .iter()
        .filter(|line| line.starts_with("rm -f "))
        .count();
    assert_eq!(
        removals,
        3,
        "exactly one rm per container: {:?}",
        fixture.runtime_log()
    );
    // Each removal journals on its own thread once its `rm` has answered, so
    // the last line can trail the last container by a moment.
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture
                .journal()
                .iter()
                .filter(|line| {
                    line.contains("isolation.container_removed")
                        && line.contains("\"phase\":\"pane_close\"")
                })
                .count()
                == 3
        }),
        "{:?}",
        fixture.journal()
    );
    let listed = run_cli_json(&fixture.socket_path, &["pane", "list"]);
    assert_eq!(
        pane_count(&fixture.socket_path),
        1,
        "only the lead pane remains: {listed}"
    );
    fixture.cleanup(Some(orbix));
}

#[test]
fn closing_a_workspace_or_tab_removes_containers_like_a_budget_stop() {
    let (fixture, _repo) = Fixture::new("budget-stop");
    let orbix = start_server(&fixture, CONTAINER_CONFIG);
    let created = run_cli_json(
        &fixture.socket_path,
        &[
            "workspace",
            "create",
            "--cwd",
            fixture.repo().to_str().unwrap(),
            "--focus",
        ],
    );
    let workspace_id = created["result"]["workspace"]["workspace_id"]
        .as_str()
        .unwrap()
        .to_string();
    let spawned = run_cli_json(
        &fixture.socket_path,
        &[
            "agent",
            "spawn",
            "w",
            "--kind",
            "pi",
            "--isolation",
            "container",
        ],
    );
    assert_eq!(spawned["result"]["type"], "agent_spawned", "{spawned}");
    let tab = run_cli_json(&fixture.socket_path, &["tab", "create", "--focus"]);
    let tab_id = tab["result"]["tab"]["tab_id"].as_str().unwrap().to_string();
    let spawned = run_cli_json(
        &fixture.socket_path,
        &[
            "agent",
            "spawn",
            "w2",
            "--kind",
            "pi",
            "--isolation",
            "container",
        ],
    );
    assert_eq!(spawned["result"]["type"], "agent_spawned", "{spawned}");
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.containers().len() == 2
        }),
        "{:?}",
        fixture.runtime_log()
    );
    // Closing the tab takes its pane's container with it.
    run_cli_json(&fixture.socket_path, &["tab", "close", &tab_id]);
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.containers().len() == 1
        }),
        "{:?}",
        fixture.runtime_log()
    );
    // Closing the workspace takes every container still in it.
    run_cli_json(&fixture.socket_path, &["workspace", "close", &workspace_id]);
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.containers().is_empty()
        }),
        "{:?}",
        fixture.runtime_log()
    );
    let removals = fixture
        .runtime_log()
        .iter()
        .filter(|line| line.starts_with("rm -f "))
        .count();
    assert_eq!(removals, 2, "{:?}", fixture.runtime_log());
    fixture.cleanup(Some(orbix));
}

#[test]
fn a_server_restart_collects_stale_containers_and_journals_the_removal() {
    let (fixture, _repo) = Fixture::new("restart");
    let orbix = start_server(&fixture, CONTAINER_CONFIG);
    let spawned = run_cli_json(
        &fixture.socket_path,
        &[
            "agent",
            "spawn",
            "w",
            "--kind",
            "pi",
            "--isolation",
            "container",
        ],
    );
    assert_eq!(spawned["result"]["type"], "agent_spawned", "{spawned}");
    assert_eq!(fixture.containers().len(), 1);
    // The server goes away without closing panes, as a crash or a kill would leave it:
    // the container outlives the pane that owned it.
    let pid = orbix.child.process_id().unwrap();
    let kill = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    unregister_spawned_orbix_pid(Some(pid));
    drop(orbix);
    assert_eq!(
        fixture.containers().len(),
        1,
        "the stale container is still there"
    );
    let _ = fs::remove_file(&fixture.socket_path);

    let orbix = fixture.spawn(CONTAINER_CONFIG, &[]);
    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(100), || {
            fixture.containers().is_empty()
        }),
        "the garbage pass removes the stale container: {:?}",
        fixture.runtime_log()
    );
    assert!(
        fixture.runtime_log().iter().any(|line| line
            .starts_with("ps --all --filter label=dev.orbix.session=")
            && line.contains("--format")),
        "{:?}",
        fixture.runtime_log()
    );
    let removals = fixture
        .runtime_log()
        .iter()
        .filter(|line| line.starts_with("rm -f "))
        .count();
    assert_eq!(removals, 1, "{:?}", fixture.runtime_log());
    // The pass journals once its `rm` has answered, a moment after the
    // container is gone.
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.journal().iter().any(|line| {
                line.contains("isolation.container_removed")
                    && line.contains("\"phase\":\"server_start\"")
            })
        }),
        "{:?}",
        fixture.journal()
    );
    // Nothing else is ever removed: a second pass finds nothing.
    let status = run_cli_json(&fixture.socket_path, &["isolation", "status", "--json"]);
    assert_eq!(status["result"]["status"]["levels"][3]["available"], true);
    fixture.cleanup(Some(orbix));
}

/// `server.live_handoff` replaces the server under its live panes. The replacement's
/// start-of-server pass must not touch the container a handed-off pane still runs in,
/// and the pane's handle must cross over, so closing the pane removes it afterwards.
#[test]
fn a_live_handoff_keeps_a_live_panes_container_and_still_removes_it_on_close() {
    let (fixture, _repo) = Fixture::new("handoff");
    let orbix = start_server(&fixture, CONTAINER_CONFIG);
    let spawned = run_cli_json(
        &fixture.socket_path,
        &[
            "agent",
            "spawn",
            "w",
            "--kind",
            "pi",
            "--isolation",
            "container",
        ],
    );
    assert_eq!(spawned["result"]["type"], "agent_spawned", "{spawned}");
    let pane_id = spawned["result"]["pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();
    assert_eq!(fixture.containers().len(), 1, "one labelled container");
    let old_pid = orbix.child.process_id().unwrap();
    let listings_before = fixture
        .runtime_log()
        .iter()
        .filter(|line| line.starts_with("ps --all"))
        .count();

    let handoff = run_cli(&fixture.socket_path, &["server", "live-handoff"]);
    assert!(
        handoff.status.success(),
        "{}",
        String::from_utf8_lossy(&handoff.stderr)
    );
    assert!(
        wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
            crate::support::orbix_server_pids_for_runtime_dir(&fixture.runtime_dir)
                .ok()
                .is_some_and(|pids| pids.iter().any(|pid| *pid != old_pid))
        }),
        "the replacement server never appeared"
    );
    assert!(
        wait_until(Duration::from_secs(30), Duration::from_millis(50), || {
            run_cli(&fixture.socket_path, &["pane", "list"])
                .status
                .success()
        }),
        "the replacement server never answered"
    );
    let listed = run_cli(&fixture.socket_path, &["pane", "list"]);
    let panes: serde_json::Value = serde_json::from_slice(&listed.stdout).unwrap();
    assert!(
        panes["result"]["panes"]
            .as_array()
            .unwrap()
            .iter()
            .any(|pane| pane["pane_id"] == pane_id),
        "the pane crossed the handoff: {panes}"
    );
    // The replacement's start-of-server pass would have run by now: it must have
    // left the live pane's container alone, since the pane still runs inside it.
    thread::sleep(Duration::from_millis(1500));
    assert_eq!(
        fixture.containers().len(),
        1,
        "the live pane's container was collected as garbage: {:?}",
        fixture.runtime_log()
    );
    assert_eq!(
        fixture
            .runtime_log()
            .iter()
            .filter(|line| line.starts_with("rm -f "))
            .count(),
        0,
        "nothing was removed: {:?}",
        fixture.runtime_log()
    );

    // The handle crossed with the pane: closing it removes the container.
    let closed = run_cli_json(&fixture.socket_path, &["pane", "close", &pane_id]);
    assert_eq!(closed["result"]["type"], "ok", "{closed}");
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.containers().is_empty()
        }),
        "the container goes with its pane: {:?}",
        fixture.runtime_log()
    );
    let log = fixture.runtime_log();
    assert_eq!(
        log.iter().filter(|line| line.starts_with("rm -f ")).count(),
        1,
        "exactly one rm, for the closed pane: {log:?}"
    );
    assert!(
        log[listings_before..].iter().any(|line| line
            .starts_with("ps --all --filter label=dev.orbix.session=")
            && line.contains(&format!("label=dev.orbix.isolation={pane_id}"))),
        "the replacement listed the pane's container by its handle: {log:?}"
    );
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.journal().iter().any(|line| {
                line.contains("isolation.container_removed")
                    && line.contains(&format!("\"pane_id\":\"{pane_id}\""))
                    && line.contains("\"phase\":\"pane_close\"")
            })
        }),
        "{:?}",
        fixture.journal()
    );
    fixture.cleanup(Some(orbix));
}

/// A leftover is collected at the next start whatever the config says by then: the
/// pass is keyed on the runtime, not on the image, and looks through the microVM
/// launcher's store too.
#[test]
fn a_restart_collects_leftovers_after_the_image_or_the_launcher_was_unset() {
    let (fixture, _repo) = Fixture::new("leftovers");
    let microvm = "onboarding = false
[isolation.container]
runtime = \"docker\"
image = \"fake-agent:1\"
env_passthrough = [\"ORBIX_FAKE_RUNTIME_STATE\"]
[isolation.microvm]
command = \"docker\"
";
    let orbix = start_server(&fixture, microvm);
    let spawned = run_cli_json(
        &fixture.socket_path,
        &[
            "agent",
            "spawn",
            "w",
            "--kind",
            "pi",
            "--isolation",
            "microvm",
        ],
    );
    assert_eq!(spawned["result"]["type"], "agent_spawned", "{spawned}");
    assert_eq!(spawned["result"]["isolation"]["runtime"], "docker");
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.containers().len() == 1
        }),
        "one labelled container: {:?}",
        fixture.runtime_log()
    );
    let pid = orbix.child.process_id().unwrap();
    let kill = std::process::Command::new("kill")
        .args(["-9", &pid.to_string()])
        .status()
        .unwrap();
    assert!(kill.success());
    unregister_spawned_orbix_pid(Some(pid));
    drop(orbix);
    let _ = fs::remove_file(&fixture.socket_path);

    // No image, no microVM command, and the runtime back at its default: the
    // container is still this session's, so it still goes.
    let orbix = fixture.spawn("onboarding = false\n", &[]);
    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(100), || {
            fixture.containers().is_empty()
        }),
        "the garbage pass removes the leftover: {:?}",
        fixture.runtime_log()
    );
    assert_eq!(
        fixture
            .runtime_log()
            .iter()
            .filter(|line| line.starts_with("rm -f "))
            .count(),
        1,
        "{:?}",
        fixture.runtime_log()
    );
    // The journal line follows the removal by a moment.
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.journal().iter().any(|line| {
                line.contains("isolation.container_removed")
                    && line.contains("\"phase\":\"server_start\"")
            })
        }),
        "{:?}",
        fixture.journal()
    );
    fixture.cleanup(Some(orbix));
}

#[test]
fn a_worktree_isolated_spawn_whose_start_fails_removes_the_worktree() {
    let (fixture, repo) = Fixture::new("worktree-cleanup");
    let orbix = start_server(&fixture, &worktree_config(&fixture.base));
    let before = run_cli_json(&fixture.socket_path, &["workspace", "list"])["result"]["workspaces"]
        .as_array()
        .unwrap()
        .len();
    // `mastracode` has no model flag, so `agent.start` refuses after the worktree exists.
    let (output, json) = spawn(
        &fixture.socket_path,
        &[
            "agent",
            "spawn",
            "reviewer",
            "--kind",
            "mastracode",
            "--model",
            "x",
            "--isolation",
            "worktree",
            "--cwd",
            repo.to_str().unwrap(),
        ],
    );
    assert_eq!(output.status.code(), Some(1), "{json}");
    assert_eq!(json["error"]["code"], "agent_model_unsupported");
    let after = run_cli_json(&fixture.socket_path, &["workspace", "list"])["result"]["workspaces"]
        .as_array()
        .unwrap()
        .len();
    assert_eq!(after, before, "the worktree workspace did not stay behind");
    let worktrees = run_cli_json_in_dir(&fixture.socket_path, &["worktree", "list"], &repo);
    assert!(
        worktrees["result"]["worktrees"]
            .as_array()
            .unwrap()
            .iter()
            .all(|entry| entry["is_linked_worktree"] == false),
        "the checkout did not stay behind: {worktrees}"
    );
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture
                .journal()
                .iter()
                .any(|line| line.contains("\"method\":\"agent.spawn.worktree_removed\""))
        }),
        "the removal is journaled: {:?}",
        fixture.journal()
    );
    let listed = run_cli_json(&fixture.socket_path, &["agent", "list"]);
    assert!(listed["result"]["agents"].as_array().unwrap().is_empty());
    fixture.cleanup(Some(orbix));
}

#[test]
fn fanout_runs_every_worker_at_the_requested_isolation() {
    let (fixture, repo) = Fixture::new("fanout-isolation");
    let orbix = start_server(&fixture, &worktree_config(&fixture.base));
    // Fan-out takes the caller's working directory for the list of workers.
    let run = run_cli_json_in_dir(
        &fixture.socket_path,
        &[
            "fanout",
            "--count",
            "2",
            "--prompt",
            "sum it up",
            "--kind",
            "pi",
            "--isolation",
            "worktree",
            "--no-wait",
        ],
        &repo,
    );
    assert_eq!(run["result"]["type"], "orchestrate_run", "{run}");
    assert!(
        wait_until(Duration::from_secs(60), Duration::from_millis(100), || {
            let status = run_cli_json(&fixture.socket_path, &["orchestrate", "status", "r1"]);
            let workers = status["result"]["run"]["workers"]
                .as_array()
                .cloned()
                .unwrap_or_default();
            workers.len() == 2
                && workers.iter().all(|worker| {
                    worker["isolation"]["level"] == "worktree"
                        && worker["worktree_path"]
                            .as_str()
                            .is_some_and(|p| !p.is_empty())
                })
        }),
        "both workers run in their own checkout at isolation worktree"
    );
    run_cli_json(&fixture.socket_path, &["orchestrate", "stop", "r1"]);

    // An untrusted repository still forces its level on every fan-out worker.
    let untrusted =
        run_cli_json_in_dir(&fixture.socket_path, &["repo", "untrust", "--json"], &repo);
    assert_eq!(untrusted["result"]["type"], "repo_untrust", "{untrusted}");
    let refused = run_cli_in_dir(
        &fixture.socket_path,
        &[
            "fanout",
            "--count",
            "1",
            "--prompt",
            "sum it up",
            "--kind",
            "pi",
            "--isolation",
            "none",
            "--timeout",
            "30000",
        ],
        &repo,
    );
    assert_eq!(refused.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&refused.stderr)
        .unwrap_or_else(|_| serde_json::from_slice(&refused.stdout).unwrap());
    // The spawn layer refuses the worker before anything is created, and the run
    // aborts with that spawn error, as for any other worker that cannot start.
    assert_eq!(
        report["error"]["code"], "orchestrate_spawn_failed",
        "nothing runs below the required level: {report}"
    );
    assert!(
        report["error"]["message"]
            .as_str()
            .is_some_and(|message| message.contains("isolation container or higher is required")),
        "{report}"
    );
    assert_eq!(pane_count(&fixture.socket_path), 1, "no worker pane stayed");
    fixture.cleanup(Some(orbix));
}
#[test]
fn a_budget_breach_removes_one_container_per_isolated_worker() {
    let (fixture, _repo) = Fixture::new("budget-containers");
    // Every `working` report costs 0.6: the second report crosses a budget of 1.
    super::ledger::write_costed_pi(&fixture.base.join("bin"), "0.6");
    let orbix = start_server(&fixture, CONTAINER_CONFIG);
    let plan = fixture.base.join("plan.json");
    fs::write(
        &plan,
        r#"{"workers":[
            {"name":"worker-a","kind":"pi","isolation":"container","task":"hold the line"},
            {"name":"worker-b","kind":"pi","isolation":"container","task":"hold the line"}]}"#,
    )
    .unwrap();
    let run = run_cli(
        &fixture.socket_path,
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
    let status = run_cli_json(&fixture.socket_path, &["orchestrate", "status", "r1"]);
    assert_eq!(status["result"]["run"]["status"], "budget_exceeded");
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(50), || {
            fixture.containers().is_empty()
        }),
        "every container goes with its pane: {:?}",
        fixture.runtime_log()
    );
    let removals = fixture
        .runtime_log()
        .iter()
        .filter(|line| line.starts_with("rm -f "))
        .count();
    assert_eq!(
        removals,
        2,
        "exactly one rm per container: {:?}",
        fixture.runtime_log()
    );
    let journal = fixture.journal();
    let breached = journal
        .iter()
        .filter(|line| line.contains("\"method\":\"budget.exceeded\""))
        .count();
    assert_eq!(breached, 1, "one breach line: {journal:?}");
    let removed = journal
        .iter()
        .filter(|line| line.contains("isolation.container_removed"))
        .count();
    assert_eq!(removed, 2, "one removal line per container: {journal:?}");
    let entries = run_cli_json(&fixture.socket_path, &["ledger", "list", "--json"])["result"]
        ["entries"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    assert!(
        entries.len() >= 2 && entries.iter().all(|entry| entry["task"] == "r1"),
        "the workers' costs name the run: {entries:?}"
    );
    assert_eq!(
        pane_count(&fixture.socket_path),
        1,
        "only the lead pane remains"
    );
    fixture.cleanup(Some(orbix));
}
