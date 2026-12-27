use super::harness::*;

/// Validates a cast the way any asciinema v2 consumer would: newline-delimited
/// JSON, header first, then `[time, code, data]` events. Prints the header and
/// the concatenated output and input text for the Rust side to assert on.
const CHECK_CAST: &str = r#"
import json, os, stat, sys
path, input_mode, expected = sys.argv[1], sys.argv[2], sys.argv[3]
mode = stat.S_IMODE(os.stat(path).st_mode)
assert mode == 0o600, oct(mode)
lines = open(path, encoding="utf-8").read().splitlines()
assert lines and lines[-1], "empty cast"
header = json.loads(lines[0])
assert header["version"] == 2, header
assert isinstance(header["width"], int) and header["width"] > 0, header
assert isinstance(header["height"], int) and header["height"] > 0, header
assert isinstance(header["timestamp"], int), header
assert set(header["env"]) == {"SHELL", "TERM"}, header
assert all(isinstance(v, str) and v for v in header["env"].values()), header
assert isinstance(header["command"], str) and header["command"], header
events = [json.loads(line) for line in lines[1:]]
assert input_mode == "empty" or events, "no events"
assert all(len(e) == 3 for e in events), events
times = [e[0] for e in events]
assert all(isinstance(t, (int, float)) and t >= 0 for t in times), times
assert times == sorted(times), times
assert all(isinstance(e[1], str) and isinstance(e[2], str) for e in events), events
codes = {e[1] for e in events}
assert codes <= {"o", "i", "r"}, codes
output = "".join(e[2] for e in events if e[1] == "o")
inputs = "".join(e[2] for e in events if e[1] == "i")
if input_mode == "input":
    assert inputs == expected, (inputs, expected)
else:
    assert inputs == "", inputs
print(json.dumps({"header": header, "output": output, "inputs": inputs}))
"#;

struct Cast {
    header: serde_json::Value,
    output: String,
    inputs: String,
}

fn check_cast(path: &Path, input_mode: &str, expected: &str) -> Cast {
    let output = Command::new("python3")
        .arg("-c")
        .arg(CHECK_CAST)
        .arg(path)
        .arg(input_mode)
        .arg(expected)
        .output()
        .expect("python3 runs the asciinema v2 structural check");
    assert!(
        output.status.success(),
        "cast check failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let checked: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cast check prints JSON");
    Cast {
        header: checked["header"].clone(),
        output: checked["output"].as_str().unwrap().to_owned(),
        inputs: checked["inputs"].as_str().unwrap().to_owned(),
    }
}

fn write_cast_printer(bin: &Path) {
    use std::os::unix::fs::PermissionsExt;

    fs::create_dir_all(bin).unwrap();
    let printer = bin.join("cast-printer");
    fs::write(
        &printer,
        "#!/bin/sh\n\
         printf 'CAST-BEGIN\\n'\n\
         sleep 0.2\n\
         printf 'CAST-TWO \\344\\270\\255\\346\\226\\207 and \\303\\251\\n'\n\
         sleep 0.2\n\
         printf 'CAST-THREE\\n'\n\
         printf 'CAST-END'\n",
    )
    .unwrap();
    fs::set_permissions(&printer, fs::Permissions::from_mode(0o755)).unwrap();
}

/// What the fake program wrote, as the PTY delivered it (ONLCR turns `\n`
/// into `\r\n`); the cast's output must contain it as one piece.
const PROGRAM_OUTPUT: &str = "CAST-BEGIN\r\nCAST-TWO 中文 and é\r\nCAST-THREE\r\nCAST-END";

fn pane_read_recent_contains(socket_path: &Path, pane_id: &str, expected: &str) -> bool {
    let output = run_cli(
        socket_path,
        &["pane", "read", pane_id, "--source", "recent"],
    );
    output.status.success() && String::from_utf8_lossy(&output.stdout).contains(expected)
}

fn recording(response: &serde_json::Value) -> &serde_json::Value {
    &response["result"]["recording"]
}

#[test]
fn record_writes_asciinema_v2_casts_of_a_pane() {
    use std::os::unix::fs::PermissionsExt;

    let base = unique_test_dir();
    let config_home = base.join("config");
    let runtime_dir = base.join("runtime");
    let socket_path = runtime_dir.join("orbix.sock");
    let bin = base.join("bin");
    write_cast_printer(&bin);

    let orbix = spawn_orbix_with_bin_ahead(
        &config_home,
        &runtime_dir,
        &socket_path,
        &bin,
        "onboarding = false\n",
    );
    wait_for_socket(&socket_path, Duration::from_secs(5));

    let created = run_cli_json(
        &socket_path,
        &["workspace", "create", "--cwd", base.to_str().unwrap()],
    );
    let pane_id = created["result"]["root_pane"]["pane_id"]
        .as_str()
        .unwrap()
        .to_string();

    let idle = run_cli(&socket_path, &["record", "status"]);
    assert!(idle.status.success());
    assert_eq!(
        String::from_utf8_lossy(&idle.stdout).trim(),
        "no recordings"
    );
    let idle_json = run_cli_json(&socket_path, &["record", "status", "--json"]);
    assert_eq!(idle_json["result"]["recordings"], serde_json::json!([]));

    // Default path: [recording] dir, or <state_dir>/recordings.
    let started = run_cli_json(
        &socket_path,
        &["record", "start", "--pane", &pane_id, "--json"],
    );
    assert_eq!(started["result"]["type"], "record_started");
    assert_eq!(recording(&started)["pane_id"], pane_id);
    assert_eq!(recording(&started)["state"], "recording");
    assert_eq!(recording(&started)["input"], false);
    let path = recording(&started)["path"].as_str().unwrap().to_string();
    assert!(
        path.contains("/recordings/") && path.ends_with(".cast"),
        "{path}"
    );
    assert!(recording(&started)["started_at_ms"].as_u64().unwrap() > 0);

    let ran = run_cli(&socket_path, &["pane", "run", &pane_id, "cast-printer"]);
    assert!(ran.status.success());
    assert!(
        wait_until(Duration::from_secs(10), Duration::from_millis(100), || {
            pane_read_recent_contains(&socket_path, &pane_id, "CAST-END")
        }),
        "the program finished"
    );
    let active = run_cli_json(&socket_path, &["record", "status", "--json"]);
    let active = active["result"]["recordings"]
        .as_array()
        .unwrap()
        .iter()
        .find(|recording| recording["pane_id"] == pane_id)
        .unwrap()
        .clone();
    assert_eq!(active["state"], "recording");
    assert!(active["size_bytes"].as_u64().unwrap() > 0);
    assert_eq!(active["path"], path);

    let stopped = run_cli_json(
        &socket_path,
        &["record", "stop", "--pane", &pane_id, "--json"],
    );
    assert_eq!(stopped["result"]["type"], "record_stopped");
    let stopped = stopped["result"]["recordings"][0].clone();
    assert_eq!(stopped["state"], "stopped");
    assert_eq!(
        stopped["size_bytes"].as_u64().unwrap(),
        fs::metadata(&path).unwrap().len()
    );
    assert_eq!(
        fs::metadata(&path).unwrap().permissions().mode() & 0o777,
        0o600
    );
    let cast = check_cast(Path::new(&path), "none", "");
    assert!(cast.header["command"].as_str().unwrap().contains("sh"));
    let width = cast.header["width"].as_u64().unwrap();
    let height = cast.header["height"].as_u64().unwrap();
    assert!(width > height, "columns come first: {width}x{height}");
    assert!(
        cast.output.contains(PROGRAM_OUTPUT),
        "concatenated output equals what the program printed: {:?}",
        cast.output
    );
    assert_eq!(cast.inputs, "", "input is off unless asked for");
    let none_left = run_cli_json(&socket_path, &["record", "status", "--json"]);
    assert_eq!(none_left["result"]["recordings"], serde_json::json!([]));

    // --path and --input: typed keys become "i" events, exactly as sent.
    let with_input = base.join("typed.cast");
    let started = run_cli_json(
        &socket_path,
        &[
            "record",
            "start",
            "--pane",
            &pane_id,
            "--input",
            "--path",
            with_input.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(recording(&started)["input"], true);
    let typed = run_cli(
        &socket_path,
        &["pane", "send-text", &pane_id, "echo typed-marker"],
    );
    assert!(typed.status.success());
    let enter = run_cli(&socket_path, &["pane", "send-keys", &pane_id, "Enter"]);
    assert!(enter.status.success());
    assert!(
        wait_until(
            Duration::from_secs(10),
            Duration::from_millis(100),
            || String::from_utf8_lossy(
                &run_cli(
                    &socket_path,
                    &["pane", "read", &pane_id, "--source", "recent"]
                )
                .stdout,
            )
            .matches("typed-marker")
            .count()
                >= 2
        ),
        "the command echoed and ran"
    );
    let stopped = run_cli(&socket_path, &["record", "stop", "--all"]);
    assert!(stopped.status.success());
    assert!(String::from_utf8_lossy(&stopped.stdout).contains("stopped"));
    let cast = check_cast(&with_input, "input", "echo typed-marker\r");
    assert!(cast.output.contains("typed-marker"));
    assert_eq!(
        fs::metadata(&with_input).unwrap().permissions().mode() & 0o777,
        0o600
    );

    // Errors: an existing file is never overwritten, and stopping needs a recorder.
    let exists = run_cli(
        &socket_path,
        &[
            "record",
            "start",
            "--pane",
            &pane_id,
            "--path",
            with_input.to_str().unwrap(),
        ],
    );
    assert_eq!(exists.status.code(), Some(1));
    let exists: serde_json::Value = serde_json::from_slice(&exists.stderr).unwrap();
    assert_eq!(exists["error"]["code"], "recording_path_exists");
    let idle = run_cli(&socket_path, &["record", "stop", "--pane", &pane_id]);
    assert_eq!(idle.status.code(), Some(1));
    let idle: serde_json::Value = serde_json::from_slice(&idle.stderr).unwrap();
    assert_eq!(idle["error"]["code"], "recording_not_active");
    let missing = run_cli(&socket_path, &["record", "stop"]);
    assert_eq!(missing.status.code(), Some(1));
    let usage = run_cli(
        &socket_path,
        &["record", "stop", "--pane", &pane_id, "--all"],
    );
    assert_eq!(usage.status.code(), Some(2));

    // Closing the pane ends its recording with a complete file.
    let orphan = base.join("orphan.cast");
    let started = run_cli_json(
        &socket_path,
        &[
            "record",
            "start",
            "--pane",
            &pane_id,
            "--path",
            orphan.to_str().unwrap(),
            "--json",
        ],
    );
    assert_eq!(recording(&started)["state"], "recording");
    let closed = run_cli(&socket_path, &["pane", "close", &pane_id]);
    assert!(closed.status.success());
    assert!(
        wait_until(Duration::from_secs(5), Duration::from_millis(50), || {
            run_cli_json(&socket_path, &["record", "status", "--json"])["result"]["recordings"]
                .as_array()
                .is_some_and(Vec::is_empty)
        }),
        "closing the pane stops its recorder"
    );
    // A recording that saw no output is still a well-formed, header-only cast.
    check_cast(&orphan, "empty", "");

    // Starting and stopping recordings is journaled; status is not.
    let audit = fs::read_to_string(
        runtime_dir
            .join("state")
            .join(app_dir_name())
            .join("audit.jsonl"),
    )
    .unwrap();
    assert!(audit.contains("\"method\":\"record.start\""), "{audit}");
    assert!(audit.contains("\"method\":\"record.stop\""), "{audit}");
    assert!(!audit.contains("record.status"), "{audit}");

    cleanup_spawned_orbix(orbix, base);
}
