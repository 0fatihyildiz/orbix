use super::harness::*;
use serde_json::Value;

/// `api describe` answers from the schema embedded in the binary: the socket
/// below does not exist, so any request would fail the command.
#[test]
fn api_describe_works_offline_from_the_embedded_schema() {
    let base = unique_test_dir();
    fs::create_dir_all(&base).unwrap();
    let socket = base.join("missing.sock");

    let list = run_cli(&socket, &["api", "describe"]);
    assert!(
        list.status.success(),
        "{}",
        String::from_utf8_lossy(&list.stderr)
    );
    let text = String::from_utf8(list.stdout).unwrap();
    assert!(text.contains("method") && text.contains("grant") && text.contains("audited"));
    assert!(text.contains("agent.send") && text.contains("pane.split"));
    let listing = run_cli_json(&socket, &["api", "describe", "--json"]);
    let listing = listing.as_array().unwrap();
    let entry = |name: &str| {
        listing
            .iter()
            .find(|entry| entry["method"] == name)
            .unwrap_or_else(|| panic!("{name} is not described"))
    };
    assert_eq!(entry("agent.send")["grant"], "write");
    assert_eq!(entry("agent.send")["audited"], true);
    assert_eq!(entry("pane.list")["grant"], "read");
    assert_eq!(entry("pane.list")["audited"], false);
    assert!(listing
        .iter()
        .all(|entry| entry["summary"].as_str().is_some_and(|s| !s.is_empty())));

    let send = run_cli_json(&socket, &["api", "describe", "agent.send", "--json"]);
    assert_eq!(send["method"], "agent.send");
    assert_eq!(send["grant"], "write");
    assert_eq!(send["audited"], true);
    assert_eq!(send["required"], serde_json::json!(["to", "text"]));
    assert_eq!(send["params"]["$ref"], "#/$defs/AgentSendParams");
    assert_eq!(
        send["params"]["$defs"]["AgentSendParams"]["properties"]["to"]["type"],
        "string"
    );
    assert_eq!(
        send["result"]["properties"]["type"]["const"],
        "agent_message_sent"
    );
    assert!(send["result"]["$defs"]["AgentMessage"].is_object());
    assert_eq!(send["error"]["$ref"], "#/$defs/ErrorBody");
    assert_eq!(
        send["error"]["$defs"]["ErrorBody"]["properties"]["code"]["type"],
        "string"
    );
    let errors = send["errors"].as_array().unwrap();
    assert!(
        errors.contains(&serde_json::json!("agent_not_found")),
        "{errors:?}"
    );

    let text = run_cli(&socket, &["api", "describe", "pane.split"]);
    assert!(text.status.success());
    let text = String::from_utf8(text.stdout).unwrap();
    assert!(text.contains("pane.split"));
    assert!(text.contains("grant: spawn"));
    assert!(text.contains("audited: yes"));
    assert!(text.contains("required params: direction"));
    assert!(text.contains("request params:"));

    let unknown = run_cli(&socket, &["api", "describe", "nope.method"]);
    assert_eq!(unknown.status.code(), Some(2));
    let error: Value = serde_json::from_slice(&unknown.stderr).unwrap();
    assert_eq!(error["error"]["code"], "unknown_method");
    assert_eq!(
        run_cli(&socket, &["api", "describe", "ping", "extra"])
            .status
            .code(),
        Some(2)
    );
    assert_eq!(
        run_cli(&socket, &["api", "describe", "--bogus"])
            .status
            .code(),
        Some(2)
    );

    cleanup_test_base(&base);
}
