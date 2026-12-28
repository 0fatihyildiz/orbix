use super::bindings::{self, Operation};
use crate::api::schema::{Method, Request};
use crate::cli::projection::{self, ParseError};

fn parse(args: &[&str]) -> Result<Operation, ParseError> {
    projection::parse(
        super::command(),
        &args.iter().map(|arg| (*arg).to_owned()).collect::<Vec<_>>(),
        bindings::from_matches,
    )
}

fn params(args: &[&str]) -> serde_json::Value {
    let method = match parse(args).unwrap() {
        Operation::Get(params) => Method::AgentGet(params),
        Operation::Focus(params) => Method::AgentFocus(params),
        Operation::Read(params) => Method::AgentRead(params),
        Operation::SendKeys(params) => Method::AgentSendKeys(params),
        Operation::Rename(params) => Method::AgentRename(params),
        Operation::Wait(params) => Method::AgentWait(params),
        Operation::Prompt(params) => Method::AgentPrompt(params),
        Operation::Start(params) => Method::AgentStart(params),
        Operation::Spawn(params) => Method::AgentSpawn(params),
        Operation::Send(params) => Method::AgentSend(params),
        Operation::Inbox(params) => Method::AgentInbox(params),
        Operation::Tag(params) => Method::AgentTag(params),
        Operation::Broadcast(params) => Method::AgentBroadcast(params),
        _ => panic!("expected API params"),
    };
    serde_json::to_value(Request {
        id: "test".into(),
        method,
    })
    .unwrap()["params"]
        .clone()
}

#[test]
fn agent_projection_defaults_and_ordered_read_policy() {
    for (args, expected) in [
        (
            vec!["read", "opaque"],
            serde_json::json!({"target":"opaque", "source":"recent", "format":"text", "strip_ansi":true}),
        ),
        (
            vec!["read", "opaque", "--format", "ansi"],
            serde_json::json!({"target":"opaque", "source":"recent", "format":"ansi", "strip_ansi":false}),
        ),
        (
            vec!["read", "opaque", "--ansi", "--format", "text"],
            serde_json::json!({"target":"opaque", "source":"recent", "format":"text", "strip_ansi":true}),
        ),
        (
            vec!["read", "opaque", "--format", "text", "--ansi"],
            serde_json::json!({"target":"opaque", "source":"recent", "format":"ansi", "strip_ansi":false}),
        ),
        (
            vec!["read", "opaque", "--source=recent_unwrapped", "--lines=0"],
            serde_json::json!({"target":"opaque", "source":"recent_unwrapped", "lines":0, "format":"text", "strip_ansi":true}),
        ),
    ] {
        assert_eq!(params(&args), expected, "{args:?}");
    }
    assert_eq!(
        params(&["read", "--format=ansi", "opaque"]),
        serde_json::json!({"target":"opaque", "source":"recent", "format":"ansi", "strip_ansi":false})
    );
    assert_eq!(
        params(&["wait", "opaque"]),
        serde_json::json!({"target":"opaque"})
    );
}

#[test]
fn agent_projection_nested_wait_omission_and_repeated_statuses() {
    for text in ["--wait", "--until", "--timeout", "--help", ""] {
        assert_eq!(
            params(&["prompt", "opaque", text]),
            serde_json::json!({"target":"opaque", "text":text})
        );
        assert_eq!(
            params(&["prompt", "opaque", text, "--wait"]),
            serde_json::json!({"target":"opaque", "text":text, "wait":{}})
        );
    }
    assert_eq!(
        params(&["prompt", "opaque", "exact text"]),
        serde_json::json!({"target":"opaque", "text":"exact text"})
    );
    assert_eq!(
        params(&["prompt", "opaque", "exact text", "--wait"]),
        serde_json::json!({"target":"opaque", "text":"exact text", "wait":{}})
    );
    assert_eq!(
        params(&[
            "prompt",
            "opaque",
            "exact text",
            "--until",
            "idle",
            "--until",
            "idle",
            "--until",
            "blocked",
            "--timeout=0",
            "--wait"
        ]),
        serde_json::json!({"target":"opaque", "text":"exact text", "wait":{"until":["idle","idle","blocked"], "timeout_ms":0}})
    );
    assert_eq!(
        params(&[
            "wait",
            "opaque",
            "--until",
            "done",
            "--until",
            "done",
            "--timeout",
            "10",
            "--timeout",
            "0"
        ]),
        serde_json::json!({"target":"opaque", "until":["done","done"], "timeout_ms":0})
    );
}

#[test]
fn agent_projection_raw_vectors_and_start_defaults() {
    assert_eq!(
        params(&["send-keys", "opaque", "esc", "--literal", "two words", ""]),
        serde_json::json!({"target":"opaque", "keys":["esc","--literal","two words",""]})
    );
    assert_eq!(
        params(&["start", "name", "--kind", "codex", "--pane", "1"]),
        serde_json::json!({"name":"name", "kind":"codex", "pane_id":"1", "driver":"pty", "isolation":"inherit"})
    );
    assert_eq!(
        params(&["start", "name", "--kind=claude-code", "--pane=1"]),
        serde_json::json!({"name":"name", "kind":"claude-code", "pane_id":"1", "driver":"pty", "isolation":"inherit"})
    );
    assert_eq!(
        params(&["start", "name", "--kind", "codex", "--model", "gpt-5.1", "--pane", "1"]),
        serde_json::json!({"name":"name", "kind":"codex", "model":"gpt-5.1", "pane_id":"1", "driver":"pty", "isolation":"inherit"})
    );
    // An empty --model is rejected before transport.
    assert!(matches!(
        parse(&["start", "name", "--kind", "codex", "--model", "", "--pane", "1"]),
        Err(ParseError::Usage(_))
    ));
    assert_eq!(
        params(&[
            "start",
            "name",
            "--kind=codex",
            "--pane=1",
            "--timeout=0",
            "--",
            "--help",
            "two words",
            "",
            "--"
        ]),
        serde_json::json!({"name":"name", "kind":"codex", "pane_id":"1", "timeout_ms":0, "args":["--help","two words","","--"], "driver":"pty", "isolation":"inherit"})
    );
}

#[test]
fn agent_projection_spawn_defaults_and_overrides() {
    assert_eq!(
        params(&["spawn", "name", "--kind", "pi"]),
        serde_json::json!({"name":"name", "kind":"pi", "focus":false, "driver":"auto", "isolation":"inherit"})
    );
    assert_eq!(
        params(&[
            "spawn",
            "name",
            "--kind",
            "codex",
            "--model",
            "gpt-5.1",
            "--pane",
            "w1:p3",
            "--cwd",
            "/repo",
            "--direction",
            "down",
            "--focus",
            "--timeout",
            "8000",
            "--prompt",
            "review --wait",
            "--wait",
            "--",
            "--full-auto",
            "--model",
            "x"
        ]),
        serde_json::json!({
            "name":"name", "kind":"codex", "model":"gpt-5.1", "pane_id":"w1:p3", "cwd":"/repo",
            "direction":"down", "focus":true, "driver":"auto", "isolation":"inherit", "timeout_ms":8000,
            "args":["--full-auto","--model","x"]
        })
    );
    let Operation::Spawn(spawned) = parse(&[
        "spawn", "name", "--kind", "codex", "--prompt", "review", "--wait",
    ])
    .unwrap() else {
        panic!("spawn")
    };
    assert_eq!(spawned.prompt.as_deref(), Some("review"));
    assert!(spawned.wait);
    assert!(matches!(
        parse(&["spawn", "name", "--kind", "pi", "--pane", "a", "--tab", "b"]),
        Err(ParseError::Clap(error)) if error.exit_code() == 2
    ));
    // --wait only qualifies a prompt.
    assert!(matches!(
        parse(&["spawn", "name", "--kind", "pi", "--wait"]),
        Err(ParseError::Clap(error)) if error.exit_code() == 2
    ));
}

#[test]
fn agent_projection_send_and_inbox_flags() {
    assert_eq!(
        params(&["send", "worker", "hello there"]),
        serde_json::json!({"to":"worker", "text":"hello there", "inject":true, "mode":"queue"})
    );
    assert_eq!(
        params(&["send", "worker", "--wait"]),
        serde_json::json!({"to":"worker", "text":"--wait", "inject":true, "mode":"queue"}),
        "a flag-shaped message stays text"
    );
    assert_eq!(
        params(&["send", "worker", "hello", "--mode", "hook"]),
        serde_json::json!({"to":"worker", "text":"hello", "inject":true, "mode":"hook"})
    );
    assert_eq!(
        params(&[
            "send",
            "worker",
            "hello",
            "--wait",
            "--interrupt",
            "--timeout",
            "5000"
        ]),
        serde_json::json!({"to":"worker", "text":"hello", "inject":true, "interrupt":true,
            "wait":true, "timeout_ms":5000, "mode":"queue"})
    );
    assert_eq!(
        params(&[
            "send",
            "team-x",
            "hello",
            "--team",
            "--no-inject",
            "--interrupt"
        ]),
        serde_json::json!({"to":"team-x", "text":"hello", "team":true, "inject":false, "interrupt":true, "mode":"queue"})
    );
    assert_eq!(
        params(&[
            "broadcast",
            "standup in five",
            "--team",
            "backend",
            "--no-inject"
        ]),
        serde_json::json!({"text":"standup in five", "team":"backend", "inject":false, "mode":"queue"})
    );
    assert_eq!(
        params(&["broadcast", "--", "--interrupt"]),
        serde_json::json!({"text":"--interrupt", "inject":true, "mode":"queue"})
    );
    // --wait qualifies a single recipient only.
    assert!(matches!(
        parse(&["send", "backend", "hello", "--team", "--wait"]),
        Err(ParseError::Clap(error)) if error.exit_code() == 2
    ));
    assert_eq!(params(&["inbox"]), serde_json::json!({}));
    assert_eq!(
        params(&["inbox", "--all", "--json"]),
        serde_json::json!({"all":true})
    );
    assert_eq!(
        params(&["inbox", "--wait", "--timeout=250"]),
        serde_json::json!({"wait":true, "timeout_ms":250})
    );
    for args in [
        vec!["send", "worker", "hello", "--no-inject", "--wait"],
        vec!["send", "worker", "hello", "--timeout", "5"],
        vec!["inbox", "--timeout", "5"],
    ] {
        assert!(
            matches!(parse(&args), Err(ParseError::Clap(error)) if error.exit_code() == 2),
            "{args:?}"
        );
    }
}

#[test]
fn agent_projection_refuses_interrupt_and_no_inject_with_the_hook_modes() {
    for args in [
        vec!["send", "worker", "hello", "--mode", "hook", "--interrupt"],
        vec!["send", "worker", "hello", "--mode", "steer", "--no-inject"],
        vec!["broadcast", "hello", "--mode", "hook", "--interrupt"],
        vec!["broadcast", "hello", "--mode", "steer", "--no-inject"],
    ] {
        assert!(
            matches!(
                parse(&args),
                Err(ParseError::Usage(message)) if message.contains("cannot be combined with --mode")
            ),
            "{args:?}"
        );
    }
    // The queued path keeps both flags, and `hook`/`steer` alone stay valid.
    assert_eq!(
        params(&["send", "w", "hi", "--mode", "queue", "--interrupt"])["interrupt"],
        true
    );
    assert_eq!(params(&["send", "w", "hi", "--interrupt"])["mode"], "queue");
    assert_eq!(
        params(&["send", "w", "hi", "--mode", "hook"])["mode"],
        "hook"
    );
    assert_eq!(
        params(&["send", "w", "hi", "--mode", "steer", "--wait"])["wait"],
        true
    );
}

#[test]
fn agent_projection_tag_requires_a_team_or_clear() {
    assert_eq!(
        params(&["tag", "worker", "--team", "backend"]),
        serde_json::json!({"target":"worker", "team":"backend"})
    );
    assert_eq!(
        params(&["tag", "worker", "--clear"]),
        serde_json::json!({"target":"worker"})
    );
    for args in [
        vec!["tag", "worker"],
        vec!["tag", "worker", "--team", "backend", "--clear"],
    ] {
        assert!(
            matches!(parse(&args), Err(ParseError::Clap(error)) if error.exit_code() == 2),
            "{args:?}"
        );
    }
    // spawn --team rides along as a plain field.
    assert_eq!(
        params(&["spawn", "name", "--kind", "pi", "--team", "backend"]),
        serde_json::json!({"name":"name", "kind":"pi", "focus":false, "driver":"auto", "isolation":"inherit", "team":"backend"})
    );
}

#[test]
fn agent_projection_kinds_only_takes_json() {
    let Operation::Kinds(kinds) = parse(&["kinds"]).unwrap() else {
        panic!("kinds")
    };
    assert!(!kinds.json);
    let Operation::Kinds(kinds) = parse(&["kinds", "--json"]).unwrap() else {
        panic!("kinds")
    };
    assert!(kinds.json);
    assert!(matches!(
        parse(&["kinds", "extra"]),
        Err(ParseError::Clap(error)) if error.exit_code() == 2
    ));
}

#[test]
fn agent_projection_rename_and_local_adapters() {
    assert_eq!(
        params(&["rename", "opaque", "name"]),
        serde_json::json!({"target":"opaque", "name":"name"})
    );
    assert_eq!(
        params(&["rename", "opaque", "--clear"]),
        serde_json::json!({"target":"opaque"})
    );
    let Operation::Attach(params) = parse(&["attach", "opaque", "--takeover"]).unwrap() else {
        panic!("attach")
    };
    assert_eq!(params.target, "opaque");
    assert!(params.takeover);
    let Operation::Explain(params) = parse(&[
        "explain",
        "--file",
        "file",
        "--agent",
        "codex",
        "--json",
        "--format=text",
        "-v",
    ])
    .unwrap() else {
        panic!("explain")
    };
    assert_eq!(params.file.as_deref(), Some("file"));
    assert_eq!(params.agent.as_deref(), Some("codex"));
    assert!(!params.json);
    assert!(params.verbose);
}

#[test]
fn agent_projection_clap_relations_and_help_before_transport() {
    super::command().debug_assert();
    for args in [
        vec!["get"],
        vec!["rename", "opaque"],
        vec!["rename", "opaque", "name", "--clear"],
        vec!["prompt", "opaque", "text", "--until=idle"],
        vec!["prompt", "opaque", "text", "--timeout=0"],
        vec!["wait", "opaque", "--timeout=bad"],
        vec!["wait", "opaque", "--until=invalid"],
        vec!["start", "name", "--kind=codex"],
        vec!["explain", "--file=file"],
        vec!["explain", "opaque", "--agent=codex"],
    ] {
        assert!(
            matches!(parse(&args), Err(ParseError::Clap(error)) if error.exit_code() == 2),
            "{args:?}"
        );
    }
    for leaf in super::command().get_subcommands() {
        assert!(
            matches!(parse(&[leaf.get_name(), "--help"]), Err(ParseError::Clap(error)) if error.exit_code() == 0),
            "{}",
            leaf.get_name()
        );
    }
}
