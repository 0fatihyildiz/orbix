//! `orbix relay`: a phone pairs with a relay serving an isolated Orbix, reads
//! the blocked agent the fake `pi` shows, and answers it through an encrypted
//! envelope. The relay runs as a second `orbix` process against the test's
//! socket; the phone is `support::relay_client`, an independent
//! implementation of the construction.

use super::approvals::{write_fake_agents, CLAUDE_BASH_DIALOG};
use super::harness::*;
use crate::support::relay_client::{self, RelayUrl, Session};

/// A relay `orbix relay serve` process and where it listens.
struct RelayProcess {
    child: std::process::Child,
    url: RelayUrl,
    id: String,
}

impl Drop for RelayProcess {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// One isolated Orbix with a fake blocked agent, and a relay serving it.
struct Machine {
    orbix: SpawnedOrbix,
    base: PathBuf,
    socket_path: PathBuf,
    answers: PathBuf,
    dialogs: PathBuf,
    lead_pane: String,
}

impl Machine {
    fn start(name: &str) -> Self {
        let base = PathBuf::from(format!(
            "{}/relay-{name}-{}-{}",
            unique_test_dir().display(),
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let config_home = base.join("config");
        let runtime_dir = base.join("runtime");
        let socket_path = runtime_dir.join("orbix.sock");
        let answers = base.join("answers");
        let dialogs = base.join("dialogs");
        write_fake_agents(&base.join("bin"), &answers, &dialogs, &["pi", "claude"]);
        let orbix = spawn_orbix_with_bin_ahead(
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
        let machine = Self {
            orbix,
            socket_path: socket_path.clone(),
            lead_pane: created["result"]["root_pane"]["pane_id"]
                .as_str()
                .unwrap()
                .to_string(),
            answers,
            dialogs,
            base,
        };
        fs::create_dir_all(runtime_dir.join("state")).unwrap();
        machine
    }

    fn state_home(&self) -> PathBuf {
        self.base.join("runtime").join("state")
    }

    /// A named fake agent of `kind` that shows `dialog` when it starts.
    fn spawn_with_dialog(&self, name: &str, kind: &str, dialog: &str) -> String {
        let args = [
            "agent",
            "spawn",
            name,
            "--kind",
            kind,
            "--driver",
            "pty",
            "--timeout",
            "8000",
            "--",
            name,
        ];
        // These dialogs are read off a terminal; `auto` would take the fake
        // `claude`'s native tier instead.
        fs::write(self.dialogs.join(name), dialog).unwrap();
        let caller = [("ORBIX_PANE_ID", self.lead_pane.as_str())];
        run_cli_json_with_env(&self.socket_path, &args, &caller)["result"]["pane"]["pane_id"]
            .as_str()
            .unwrap()
            .to_string()
    }

    /// Starts `orbix relay serve` on a free loopback port against this machine.
    fn serve(&self) -> RelayProcess {
        let mut child = Command::new(env!("CARGO_BIN_EXE_orbix"))
            .args(["relay", "serve", "--listen", "127.0.0.1:0", "--json"])
            .env("XDG_CONFIG_HOME", self.base.join("config"))
            .env("XDG_RUNTIME_DIR", self.base.join("runtime"))
            .env("XDG_STATE_HOME", self.state_home())
            .env("ORBIX_SOCKET_PATH", &self.socket_path)
            .env_remove("ORBIX_PANE_ID")
            .env_remove("ORBIX_TOKEN")
            .env_remove("ORBIX_CLIENT_SOCKET_PATH")
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.take().unwrap())
            .read_line(&mut line)
            .unwrap();
        let ready: serde_json::Value = serde_json::from_str(&line).unwrap();
        RelayProcess {
            url: RelayUrl::parse(ready["url"].as_str().unwrap()),
            id: ready["id"].as_str().unwrap().to_owned(),
            child,
        }
    }

    fn pair(&self, host: &str) -> (String, String) {
        let out = Command::new(env!("CARGO_BIN_EXE_orbix"))
            .args(["relay", "pair", "--json", "--host", host])
            .env("XDG_STATE_HOME", self.state_home())
            .output()
            .unwrap();
        assert!(
            out.status.success(),
            "{}",
            String::from_utf8_lossy(&out.stderr)
        );
        let json: serde_json::Value = serde_json::from_slice(&out.stdout).unwrap();
        (
            json["key"].as_str().unwrap().to_owned(),
            json["id"].as_str().unwrap().to_owned(),
        )
    }

    fn relay_cli(&self, args: &[&str]) -> std::process::Output {
        Command::new(env!("CARGO_BIN_EXE_orbix"))
            .args(args)
            .env("XDG_STATE_HOME", self.state_home())
            .output()
            .unwrap()
    }

    /// The fake reports itself `blocked` from its own custom source, as the
    /// approvals rig does; the dialog on screen alone is not what the list
    /// waits for.
    fn report(&self, pane: &str, kind: &str, state: &str) {
        assert!(run_cli(
            &self.socket_path,
            &[
                "pane",
                "report-agent",
                pane,
                "--source",
                &format!("custom:fake-{kind}"),
                "--agent",
                kind,
                "--state",
                state,
            ],
        )
        .status
        .success());
    }

    fn blocked_approvals(&self) -> Vec<serde_json::Value> {
        run_cli_json(&self.socket_path, &["approvals", "list", "--json"])["result"]["approvals"]
            .as_array()
            .cloned()
            .unwrap_or_default()
    }

    fn journal_lines(&self, method: &str) -> Vec<serde_json::Value> {
        let path = self.state_home().join(app_dir_name()).join("audit.jsonl");
        let text = fs::read_to_string(&path).unwrap_or_default();
        text.lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|record| record["method"] == method)
            .collect()
    }
}

/// A `claude` agent showing a Bash approval, which has known yes and no keys.
fn spawn_blocked(machine: &Machine, name: &str) -> String {
    machine.spawn_with_dialog(name, "claude", CLAUDE_BASH_DIALOG)
}

/// Waits until `approvals list` shows `pane` blocked and returns its entry.
fn wait_blocked(machine: &Machine, pane: &str, kind: &str) -> serde_json::Value {
    // The fake reports idle as it starts; wait for that so the blocked
    // report is the last word.
    assert!(
        wait_until(Duration::from_secs(15), Duration::from_millis(100), || {
            let out = run_cli(&machine.socket_path, &["agent", "get", pane]);
            out.status.success()
                && serde_json::from_slice::<serde_json::Value>(&out.stdout)
                    .map(|agent| agent["result"]["agent"]["agent_status"] == "idle")
                    .unwrap_or(false)
        }),
        "the fake agent never settled idle"
    );
    machine.report(pane, kind, "blocked");
    let found = wait_until(Duration::from_secs(20), Duration::from_millis(200), || {
        machine
            .blocked_approvals()
            .iter()
            .any(|approval| approval["pane_id"] == pane)
    });
    assert!(found, "{pane} did not become blocked");
    machine
        .blocked_approvals()
        .into_iter()
        .find(|approval| approval["pane_id"] == pane)
        .unwrap()
}

fn approve_command(
    session: &mut Session,
    machine: &str,
    pane: &str,
    approval: &serde_json::Value,
    answer: &str,
) -> serde_json::Value {
    let mut action =
        serde_json::json!({ "type": "approvals.answer", "target": pane, "answer": answer });
    if let Some(class) = approval["class"].as_str() {
        action["class"] = serde_json::json!(class);
    }
    session.seal_request(
        &serde_json::json!({ "type": "command", "id": "c1", "machine": machine, "action": action }),
    )
}

fn agent_named<'a>(
    fleet: &'a serde_json::Value,
    machine: &str,
    pane: &str,
) -> &'a serde_json::Value {
    fleet["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] == machine)
        .unwrap_or_else(|| panic!("no machine {machine} in {fleet}"))["agents"]
        .as_array()
        .unwrap()
        .iter()
        .find(|agent| agent["pane_id"] == pane)
        .unwrap_or_else(|| panic!("no agent {pane} on {machine}"))
}

#[test]
fn a_phone_approves_a_blocked_agent_and_the_journal_names_the_relay() {
    let machine = Machine::start("approve");
    let pane = spawn_blocked(&machine, "blocked-one");
    let approval = wait_blocked(&machine, &pane, "claude");
    let relay = machine.serve();
    let (key, _) = machine.pair("127.0.0.1");
    let key: [u8; 32] = relay_client::unb64(&key).try_into().unwrap();
    let (mut session, rotated) = Session::pair(&relay.url, &key, "phone").unwrap();
    assert!(rotated.is_some(), "a first pairing hands back a fresh key");

    // The state is ciphertext on the wire and names the blocked agent inside.
    let mut last = serde_json::Value::Null;
    let found = wait_until(Duration::from_secs(15), Duration::from_millis(300), || {
        last = session
            .state(&relay.url)
            .map(|(fleet, _)| fleet["machines"].clone())
            .unwrap_or(serde_json::Value::Null);
        last[0]["online"] == true
    });
    assert!(found, "the relay never saw its machine online: {last}");
    let (fleet, ciphertext) = session.state(&relay.url).unwrap();
    assert!(
        ciphertext.len() > 100,
        "the wire carried only ciphertext: {ciphertext}"
    );
    assert!(!ciphertext.contains("blocked-one"));
    assert_eq!(fleet["machines"][0]["id"], relay.id);
    let agent = agent_named(&fleet, &relay.id, &pane);
    assert_eq!(agent["status"], "blocked");
    assert!(agent["blocked"]["excerpt"]
        .as_str()
        .unwrap()
        .contains("Do you want to proceed?"));
    assert_eq!(agent["blocked"]["class"], "bash:git");
    assert!(!agent["blocked"]["answer_keys"].is_null());

    let envelope = approve_command(&mut session, &relay.id, &pane, &approval, "yes");
    let reply = session.command(&relay.url, &envelope).unwrap();
    assert_eq!(reply.status, 200, "{reply:?}");
    assert_eq!(reply.body["type"], "result", "{reply:?}");
    assert_eq!(reply.body["ok"], true, "{reply:?}");
    assert_eq!(reply.body["machine"], relay.id);
    let gone = wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
        !machine
            .blocked_approvals()
            .iter()
            .any(|a| a["pane_id"] == pane)
    });
    assert!(gone, "the approval did not unblock the agent");
    let lines = machine.journal_lines("approvals.answer");
    let relay_lines: Vec<_> = lines
        .iter()
        .filter(|line| line["actor"]["kind"] == "relay" && line["actor"]["relay"] == relay.id)
        .collect();
    assert_eq!(relay_lines.len(), 1, "{lines:?}");
    assert_eq!(relay_lines[0]["outcome"], "ok");
    assert!(relay_lines[0]["actor"]["device"].as_str().unwrap().len() == 12);

    // The same envelope again is a replay.
    let replay = session.command(&relay.url, &envelope).unwrap();
    assert_eq!(replay.status, 403);
    assert_eq!(replay.body["error"], "replayed_envelope");

    // Status lists the phone; revoke ends it.
    let status = machine.relay_cli(&["relay", "status", "--json"]);
    let status: serde_json::Value = serde_json::from_slice(&status.stdout).unwrap();
    let devices = status["devices"].as_array().unwrap();
    assert_eq!(devices.len(), 1);
    assert_eq!(devices[0]["kind"], "phone");
    assert_eq!(devices[0]["online"], true);
    let id = devices[0]["id"].as_str().unwrap().to_owned();
    let revoked = machine.relay_cli(&["relay", "revoke", &id]);
    assert!(
        revoked.status.success(),
        "{}",
        String::from_utf8_lossy(&revoked.stderr)
    );
    let refused =
        relay_client::request(&relay.url, "GET", "/api/state", Some(&session.bearer), &[]).unwrap();
    assert_eq!(refused.status, 401);
    let fresh = rotated.unwrap();
    let again = Session::pair(&relay.url, &fresh, "phone");
    assert!(again.is_err(), "a revoked key pairs nothing");
    cleanup_spawned_orbix(machine.orbix, machine.base.clone());
}

#[test]
fn a_phone_declines_with_the_kinds_own_no_key() {
    let machine = Machine::start("decline");
    // `pi` has no known "no" key; Claude's bash dialog has both.
    let pane = machine.spawn_with_dialog("git-worker", "claude", CLAUDE_BASH_DIALOG);
    let approval = wait_blocked(&machine, &pane, "claude");
    assert_eq!(approval["class"], "bash:git");
    assert!(!approval["answer_keys"]["no"].as_array().unwrap().is_empty());
    let relay = machine.serve();
    let (key, _) = machine.pair("127.0.0.1");
    let key: [u8; 32] = relay_client::unb64(&key).try_into().unwrap();
    let (mut session, _) = Session::pair(&relay.url, &key, "phone").unwrap();
    let envelope = approve_command(&mut session, &relay.id, &pane, &approval, "no");
    let reply = session.command(&relay.url, &envelope).unwrap();
    assert_eq!(reply.body["ok"], true, "{reply:?}");
    assert_eq!(reply.body["detail"]["keys"], approval["answer_keys"]["no"]);
    let gone = wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
        !machine
            .blocked_approvals()
            .iter()
            .any(|a| a["pane_id"] == pane)
    });
    assert!(gone);
    let recorded = fs::read_to_string(machine.answers.join(&pane)).unwrap();
    for key in approval["answer_keys"]["no"]
        .as_array()
        .cloned()
        .unwrap_or_default()
    {
        // Enter is dropped by the fake; the others are recorded as pressed.
        if key != "enter" {
            assert!(
                recorded.contains(key.as_str().unwrap()),
                "the no key {key} was not pressed: {recorded:?}"
            );
        }
    }
    assert_eq!(
        machine.journal_lines("approvals.answer")[0]["actor"]["kind"],
        "relay"
    );
    cleanup_spawned_orbix(machine.orbix, machine.base.clone());
}

#[test]
fn a_wrong_key_is_refused_and_the_allow_list_holds() {
    let machine = Machine::start("refuse");
    let pane = spawn_blocked(&machine, "blocked-one");
    wait_blocked(&machine, &pane, "claude");
    let relay = machine.serve();
    let (key, _) = machine.pair("127.0.0.1");
    let key: [u8; 32] = relay_client::unb64(&key).try_into().unwrap();

    // A key nobody was given names no pairing.
    let stranger = relay_client::request(
        &relay.url,
        "GET",
        "/api/pair",
        Some(&relay_client::pairing_token(&[9_u8; 32])),
        &[],
    )
    .unwrap();
    assert_eq!(stranger.status, 401);
    assert_eq!(stranger.body["error"], "unknown_pairing");
    // A proof of another key is denied, and the invitation survives it.
    let token = relay_client::pairing_token(&key);
    let challenge =
        relay_client::request(&relay.url, "GET", "/api/pair", Some(&token), &[]).unwrap();
    assert_eq!(challenge.status, 200, "{challenge:?}");
    let wrong = serde_json::json!({ "proof": relay_client::proof(&[8_u8; 32], &relay_client::unb64(challenge.body["nonce"].as_str().unwrap())) });
    let denied = relay_client::request(
        &relay.url,
        "POST",
        "/api/pair",
        Some(&token),
        wrong.to_string().as_bytes(),
    )
    .unwrap();
    assert_eq!(denied.status, 401);
    assert_eq!(denied.body["error"], "pairing_denied");
    // The real proof still pairs.
    let (mut session, _) = Session::pair(&relay.url, &key, "phone").unwrap();
    assert!(session.state(&relay.url).is_ok());

    // Nothing outside the vocabulary is a command.
    for refused in [
        serde_json::json!({ "type": "command", "id": "x", "machine": relay.id, "action": { "type": "pane.send_keys", "target": pane, "keys": ["y"] } }),
        serde_json::json!({ "type": "command", "id": "x", "machine": relay.id, "action": { "type": "agent.prompt", "target": pane, "text": "go on" } }),
    ] {
        let envelope = session.seal_request(&refused);
        let reply = session.command(&relay.url, &envelope).unwrap();
        assert_eq!(reply.status, 400, "{refused} -> {reply:?}");
    }
    // Arbitrary keys are not an answer either: the envelope opens, the
    // allow-list refuses what it says.
    let keys = session.seal_request(&serde_json::json!({ "type": "command", "id": "x", "machine": relay.id, "action": { "type": "approvals.answer", "target": pane, "keys": ["y"] } }));
    let reply = session.command(&relay.url, &keys).unwrap();
    assert_eq!(reply.body["error"]["code"], "invalid_command");
    // A well-formed but impossible answer is answered in the clear only as a result.
    let envelope = session.seal_request(&serde_json::json!({ "type": "command", "id": "x", "machine": relay.id, "action": { "type": "approvals.answer", "target": pane, "answer": "yes", "option": "o1" } }));
    let reply = session.command(&relay.url, &envelope).unwrap();
    assert_eq!(reply.body["error"]["code"], "invalid_command");
    assert!(
        !machine.blocked_approvals().is_empty(),
        "nothing was answered"
    );
    cleanup_spawned_orbix(machine.orbix, machine.base.clone());
}

#[test]
fn the_stream_delivers_a_change_after_a_state_change() {
    let machine = Machine::start("stream");
    let pane = spawn_blocked(&machine, "blocked-one");
    let approval = wait_blocked(&machine, &pane, "claude");
    let relay = machine.serve();
    let (key, _) = machine.pair("127.0.0.1");
    let key: [u8; 32] = relay_client::unb64(&key).try_into().unwrap();
    let (mut session, _) = Session::pair(&relay.url, &key, "phone").unwrap();
    let mut events = session.open_events(&relay.url).unwrap();
    // The stream opens with the fleet; the agent may still be arriving in it.
    let mut saw_blocked = false;
    for _ in 0..20 {
        let next = events.next_message().unwrap();
        if next["type"] == "state"
            && agent_named(&next["fleet"], &relay.id, &pane)["status"] == "blocked"
        {
            saw_blocked = true;
            break;
        }
    }
    assert!(saw_blocked, "the stream never showed the agent blocked");
    let envelope = approve_command(&mut session, &relay.id, &pane, &approval, "yes");
    assert_eq!(
        session.command(&relay.url, &envelope).unwrap().body["ok"],
        true
    );
    let mut saw_unblocked = false;
    for _ in 0..20 {
        let next = events.next_message().unwrap();
        if next["type"] == "state"
            && agent_named(&next["fleet"], &relay.id, &pane)["status"] != "blocked"
        {
            saw_unblocked = true;
            break;
        }
    }
    assert!(saw_unblocked, "the stream never showed the agent unblocked");
    cleanup_spawned_orbix(machine.orbix, machine.base.clone());
}

#[test]
fn a_linked_machine_joins_the_fleet_and_answers_through_the_relay() {
    let host = Machine::start("host");
    let relay = host.serve();
    let (key, _) = host.pair("127.0.0.1");
    let key: [u8; 32] = relay_client::unb64(&key).try_into().unwrap();
    let (mut session, _) = Session::pair(&relay.url, &key, "phone").unwrap();

    // The invitation was used by the phone; make another for the link.
    let (link_key, _) = host.pair("127.0.0.1");
    let guest = Machine::start("guest");
    let pane = spawn_blocked(&guest, "guest-blocked");
    let approval = wait_blocked(&guest, &pane, "claude");
    let link_stderr = guest.base.join("link.stderr");
    let mut link = Command::new(env!("CARGO_BIN_EXE_orbix"))
        .args([
            "relay",
            "link",
            "--url",
            &format!("http://127.0.0.1:{}/#k={link_key}", relay.url.port),
        ])
        .env("XDG_CONFIG_HOME", guest.base.join("config"))
        .env("XDG_RUNTIME_DIR", guest.base.join("runtime"))
        .env("XDG_STATE_HOME", guest.state_home())
        .env("ORBIX_SOCKET_PATH", &guest.socket_path)
        .env_remove("ORBIX_PANE_ID")
        .env_remove("ORBIX_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::from(fs::File::create(&link_stderr).unwrap()))
        .spawn()
        .unwrap();
    let two = wait_until(Duration::from_secs(20), Duration::from_millis(300), || {
        session
            .state(&relay.url)
            .map(|(fleet, _)| {
                fleet["machines"]
                    .as_array()
                    .map(|m| m.len() == 2)
                    .unwrap_or(false)
            })
            .unwrap_or(false)
    });
    assert!(
        two,
        "the linked machine never appeared; link said: {}",
        fs::read_to_string(&link_stderr).unwrap_or_default()
    );
    let (fleet, _) = session.state(&relay.url).unwrap();
    let guest_machine = fleet["machines"]
        .as_array()
        .unwrap()
        .iter()
        .find(|m| m["id"] != relay.id)
        .unwrap();
    assert_eq!(guest_machine["online"], true);
    let guest_id = guest_machine["id"].as_str().unwrap().to_owned();
    assert_eq!(agent_named(&fleet, &guest_id, &pane)["status"], "blocked");

    let mut events = session.open_events(&relay.url).unwrap();
    let _ = events.next_message().unwrap();
    let envelope = approve_command(&mut session, &guest_id, &pane, &approval, "yes");
    let reply = session.command(&relay.url, &envelope).unwrap();
    assert_eq!(reply.body["type"], "accepted", "{reply:?}");
    let mut answered = false;
    for _ in 0..40 {
        if events.next_message().unwrap()["type"] == "result" {
            answered = true;
            break;
        }
    }
    assert!(answered, "the linked machine's result never came back");
    let gone = wait_until(Duration::from_secs(10), Duration::from_millis(200), || {
        !guest
            .blocked_approvals()
            .iter()
            .any(|a| a["pane_id"] == pane)
    });
    assert!(gone, "the linked agent was not unblocked");
    let lines = guest.journal_lines("approvals.answer");
    assert_eq!(lines[0]["actor"]["kind"], "relay");
    assert_eq!(lines[0]["actor"]["relay"], relay.id);
    let _ = link.kill();
    let _ = link.wait();
    cleanup_spawned_orbix(guest.orbix, guest.base.clone());
    cleanup_spawned_orbix(host.orbix, host.base.clone());
}

/// The relay labels belong to the relay's own connection: a script on the host
/// that writes them into a raw request is journaled as the user, and a pane
/// that writes them keeps its pane identity. The answer itself still runs.
#[test]
fn relay_labels_from_a_plain_client_name_no_relay() {
    // Short: the client socket path under it must stay under 108 bytes.
    let machine = Machine::start("labels");
    let pane = spawn_blocked(&machine, "blocked-one");
    let approval = wait_blocked(&machine, &pane, "claude");
    let class = approval["class"].as_str().unwrap();
    let answered = socket_json(
        &machine.socket_path,
        &format!(
            r#"{{"id":"script","method":"approvals.answer","params":{{"target":"{pane}","answer":"yes","class":"{class}"}},"caller_relay":"r-script","caller_relay_device":"d-script"}}"#
        ),
    );
    assert_eq!(
        answered["result"]["type"], "approval_answered",
        "{answered}"
    );
    let lines = machine.journal_lines("approvals.answer");
    let line = lines
        .iter()
        .find(|line| line["actor"]["kind"] != "pane")
        .unwrap_or_else(|| panic!("no plain answer in {lines:?}"));
    assert_eq!(line["actor"]["kind"], "user", "{lines:?}");
    assert!(line["actor"].get("relay").is_none(), "{lines:?}");
    assert!(line["actor"].get("device").is_none(), "{lines:?}");
    assert_eq!(line["outcome"], "ok");

    // From a pane that claims the relay too: the pane, as always.
    let second = spawn_blocked(&machine, "blocked-two");
    let approval = wait_blocked(&machine, &second, "claude");
    let class = approval["class"].as_str().unwrap();
    let lead = machine.lead_pane.as_str();
    let answered = socket_json(
        &machine.socket_path,
        &format!(
            r#"{{"id":"pane","method":"approvals.answer","params":{{"target":"{second}","answer":"yes","class":"{class}"}},"caller_pane_id":"{lead}","caller_relay":"r-script","caller_relay_device":"d-script"}}"#
        ),
    );
    assert_eq!(
        answered["result"]["type"], "approval_answered",
        "{answered}"
    );
    let lines = machine.journal_lines("approvals.answer");
    let pane_line = lines
        .iter()
        .find(|line| line["actor"]["kind"] == "pane")
        .unwrap_or_else(|| panic!("no pane answer in {lines:?}"));
    assert_eq!(pane_line["actor"]["pane_id"], lead, "{lines:?}");
    assert!(pane_line["actor"].get("relay").is_none(), "{lines:?}");
    assert!(
        !lines.iter().any(|line| line["actor"]["kind"] == "relay"),
        "{lines:?}"
    );
    cleanup_spawned_orbix(machine.orbix, machine.base.clone());
}

/// One raw newline-delimited request over the api socket, as a script sends it.
fn socket_json(socket_path: &Path, request: &str) -> serde_json::Value {
    let mut stream = UnixStream::connect(socket_path).unwrap();
    stream.write_all(request.as_bytes()).unwrap();
    stream.write_all(b"\n").unwrap();
    let mut line = String::new();
    BufReader::new(stream).read_line(&mut line).unwrap();
    serde_json::from_str(&line).unwrap()
}

#[test]
fn the_fleet_state_carries_orchestrate_runs() {
    let machine = Machine::start("runs");
    let relay = machine.serve();
    let plan = machine.base.join("plan.json");
    fs::write(
        &plan,
        r#"{"team":"backend","workers":[{"name":"worker-a","kind":"pi","task":"hold the line"}]}"#,
    )
    .unwrap();
    let caller = [("ORBIX_PANE_ID", machine.lead_pane.as_str())];
    let run = run_cli_json_with_env(
        &machine.socket_path,
        &["orchestrate", "run", plan.to_str().unwrap(), "--no-wait"],
        &caller,
    );
    let run_id = run["result"]["run"]["run_id"].as_str().unwrap().to_owned();

    // The method over the socket: newest first, summaries only, not journaled.
    let listed = socket_json(
        &machine.socket_path,
        r#"{"id":"t","method":"orchestrate.list","params":{}}"#,
    );
    assert_eq!(listed["result"]["type"], "orchestrate_list");
    let summary = &listed["result"]["runs"][0];
    assert_eq!(summary["run_id"], run_id);
    assert_eq!(summary["status"], "running");
    assert_eq!(summary["team"], "backend");
    assert_eq!(summary["worker_count"], 1);
    assert!(summary["started_at"].is_u64());
    assert!(summary.get("workers").is_none());
    assert!(machine.journal_lines("orchestrate.list").is_empty());

    // Through the relay: the same run in the machine's encrypted state.
    let (key, _) = machine.pair("127.0.0.1");
    let key: [u8; 32] = relay_client::unb64(&key).try_into().unwrap();
    let (mut session, _) = Session::pair(&relay.url, &key, "phone").unwrap();
    let carried = wait_until(Duration::from_secs(15), Duration::from_millis(300), || {
        session
            .state(&relay.url)
            .map(|(fleet, _)| {
                fleet["machines"][0]["runs"]
                    .as_array()
                    .is_some_and(|runs| runs.iter().any(|run| run["run_id"] == run_id))
            })
            .unwrap_or(false)
    });
    assert!(carried, "the relay never reported the run");
    let (fleet, _) = session.state(&relay.url).unwrap();
    let run = fleet["machines"][0]["runs"]
        .as_array()
        .unwrap()
        .iter()
        .find(|run| run["run_id"] == run_id)
        .unwrap();
    assert_eq!(run["status"], "running");
    assert_eq!(run["worker_count"], 1);
    assert_eq!(run["team"], "backend");

    let stopped = run_cli_json(&machine.socket_path, &["orchestrate", "stop", &run_id]);
    assert_eq!(stopped["result"]["status"], "stopped");
    let settled = wait_until(Duration::from_secs(15), Duration::from_millis(300), || {
        session
            .state(&relay.url)
            .map(|(fleet, _)| {
                fleet["machines"][0]["runs"].as_array().is_some_and(|runs| {
                    runs.iter()
                        .any(|run| run["run_id"] == run_id && run["status"] == "stopped")
                })
            })
            .unwrap_or(false)
    });
    assert!(settled, "the relay never reported the run stopped");
    cleanup_spawned_orbix(machine.orbix, machine.base.clone());
}

/// A link whose key the relay revoked is told so by name: `relay link` exits
/// 1 with `relay_link_revoked` on stderr, as the reference documents.
#[test]
fn a_revoked_link_exits_with_its_own_code() {
    let host = Machine::start("rhost");
    let relay = host.serve();
    let (link_key, _) = host.pair("127.0.0.1");
    let guest = Machine::start("rguest");
    let saved = guest
        .state_home()
        .join(app_dir_name())
        .join("relay")
        .join("link.json");
    let mut link = Command::new(env!("CARGO_BIN_EXE_orbix"))
        .args([
            "relay",
            "link",
            "--url",
            &format!("http://127.0.0.1:{}/#k={link_key}", relay.url.port),
        ])
        .env("XDG_CONFIG_HOME", guest.base.join("config"))
        .env("XDG_RUNTIME_DIR", guest.base.join("runtime"))
        .env("XDG_STATE_HOME", guest.state_home())
        .env("ORBIX_SOCKET_PATH", &guest.socket_path)
        .env_remove("ORBIX_PANE_ID")
        .env_remove("ORBIX_TOKEN")
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    assert!(
        wait_until(Duration::from_secs(20), Duration::from_millis(200), || {
            saved.is_file()
        }),
        "the link never enrolled"
    );
    let _ = link.kill();
    let _ = link.wait();
    let status = host.relay_cli(&["relay", "status", "--json"]);
    let devices: Vec<serde_json::Value> =
        serde_json::from_slice::<serde_json::Value>(&status.stdout).unwrap()["devices"]
            .as_array()
            .cloned()
            .unwrap_or_default();
    let linked = devices
        .iter()
        .find(|device| device["kind"] == "link")
        .expect("the link is a device");
    assert!(host
        .relay_cli(&["relay", "revoke", linked["id"].as_str().unwrap()])
        .status
        .success());
    let again = Command::new(env!("CARGO_BIN_EXE_orbix"))
        .args(["relay", "link"])
        .env("XDG_CONFIG_HOME", guest.base.join("config"))
        .env("XDG_RUNTIME_DIR", guest.base.join("runtime"))
        .env("XDG_STATE_HOME", guest.state_home())
        .env("ORBIX_SOCKET_PATH", &guest.socket_path)
        .env_remove("ORBIX_PANE_ID")
        .env_remove("ORBIX_TOKEN")
        .stdin(Stdio::null())
        .output()
        .unwrap();
    assert_eq!(again.status.code(), Some(1), "{again:?}");
    let stderr = String::from_utf8_lossy(&again.stderr);
    assert!(
        stderr.contains("orbix relay: ") && stderr.contains("(relay_link_revoked)"),
        "{stderr}"
    );
    cleanup_spawned_orbix(guest.orbix, guest.base.clone());
    cleanup_spawned_orbix(host.orbix, host.base.clone());
}

#[test]
fn serve_refuses_when_the_relay_is_disabled() {
    let machine = Machine::start("disabled");
    let config = machine
        .base
        .join("config")
        .join(app_dir_name())
        .join("config.toml");
    fs::write(&config, "onboarding = false\n[relay]\nenabled = false\n").unwrap();
    let out = Command::new(env!("CARGO_BIN_EXE_orbix"))
        .args(["relay", "serve", "--json"])
        .env("XDG_CONFIG_HOME", machine.base.join("config"))
        .env("XDG_STATE_HOME", machine.state_home())
        .output()
        .unwrap();
    assert_eq!(out.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&out.stderr).contains("relay_disabled"));
    cleanup_spawned_orbix(machine.orbix, machine.base.clone());
}
