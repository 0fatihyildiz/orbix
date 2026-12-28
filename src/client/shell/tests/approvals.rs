use super::*;
use crate::api::schema::{
    AgentStatus, ApprovalAnswerKeys, ApprovalInfo, ApprovalsAnswer, ResponseResult,
};
use crate::client::endpoint::{ClientEndpointId, ClientEndpointStatus};
use crate::input::{KeybindAction, KeybindMatch};

fn agent(pane_id: &str, name: &str, kind: &str, status: AgentStatus) -> ClientShellAgent {
    ClientShellAgent {
        pane_id: pane_id.into(),
        workspace_id: "ws_1".into(),
        tab_id: "tab_1".into(),
        name: Some(name.into()),
        display_agent: None,
        agent: Some(kind.into()),
        title: None,
        terminal_title: None,
        terminal_title_stripped: None,
        agent_status: status,
        state_change_seq: 1,
        state_labels: Vec::new(),
        tokens: Vec::new(),
        focused: false,
    }
}

fn state_with(agents: Vec<ClientShellAgent>) -> ClientShellState {
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&Config::default()));
    let mut projection = snapshot();
    projection.agents = agents;
    state.set_snapshot(Box::new(projection));
    state.set_pane_surface(surface());
    state
}

fn detail(
    pane_id: &str,
    name: &str,
    kind: &str,
    class: Option<&str>,
    yes: &[&str],
    no: &[&str],
) -> ApprovalInfo {
    ApprovalInfo {
        blocked_reason: None,
        reset_at: None,
        pane_id: pane_id.into(),
        name: Some(name.into()),
        kind: Some(kind.into()),
        model: None,
        team: None,
        workspace_id: "ws_1".into(),
        cwd: Some("/repo".into()),
        excerpt: format!("{class:?} dialog\nDo you want to proceed?\n❯ 1. Yes\n  2. No"),
        class: class.map(str::to_owned),
        blocked_for_ms: Some(124_000),
        answer_keys: Some(ApprovalAnswerKeys {
            yes: yes.iter().map(|key| (*key).to_owned()).collect(),
            no: no.iter().map(|key| (*key).to_owned()).collect(),
        }),
        options: None,
    }
}

fn listed(approvals: Vec<ApprovalInfo>) -> Result<ResponseResult, ClientShellEndpointError> {
    Ok(ResponseResult::ApprovalsList { approvals })
}

fn method_names(actions: &[ClientShellAction]) -> Vec<&'static str> {
    actions
        .iter()
        .filter_map(|action| match action {
            ClientShellAction::Endpoint { request, .. } => {
                Some(crate::api::api_method_name(&request.method))
            }
            _ => None,
        })
        .collect()
}

fn answer_params(actions: &[ClientShellAction]) -> Vec<&crate::api::schema::ApprovalsAnswerParams> {
    actions
        .iter()
        .filter_map(|action| match action {
            ClientShellAction::Endpoint { request, .. } => match &request.method {
                crate::api::schema::Method::ApprovalsAnswer(params) => Some(params),
                _ => None,
            },
            _ => None,
        })
        .collect()
}

/// Presses one key and returns the actions it produced.
fn press(state: &mut ClientShellState, byte: u8) -> Vec<ClientShellAction> {
    state.handle_input_bytes(&[byte]).actions
}

/// Answers the one pending request with `result` and returns the actions that follow.
fn settle(
    state: &mut ClientShellState,
    result: Result<ResponseResult, ClientShellEndpointError>,
) -> Vec<ClientShellAction> {
    let request_id = state
        .pending_requests
        .keys()
        .next()
        .expect("one pending request")
        .clone();
    let (_, actions) = state.handle_endpoint_result("boot-1", &request_id, result);
    actions
}

/// Opens the inbox and resolves its list request with `approvals`.
fn inbox_with(
    state: &mut ClientShellState,
    approvals: Vec<ApprovalInfo>,
) -> Vec<ClientShellAction> {
    let mut outcome = ClientShellInput::default();
    state.record_binding(KeybindMatch::Action(KeybindAction::Approvals), &mut outcome);
    assert_eq!(method_names(&outcome.actions), ["approvals.list"]);
    settle(state, listed(approvals))
}

fn rows(state: &ClientShellState) -> Vec<(String, Option<String>)> {
    let Some(ClientShellOverlay::Approvals(approvals)) = &state.overlay else {
        panic!("inbox open")
    };
    approvals
        .rows
        .iter()
        .map(|row| (row.pane_id.clone(), row.class.clone()))
        .collect()
}

fn message(state: &ClientShellState) -> String {
    match state.overlay.as_ref() {
        Some(ClientShellOverlay::Approvals(approvals)) => {
            approvals.message.clone().unwrap_or_default()
        }
        _ => String::new(),
    }
}

#[test]
fn approvals_bind_to_prefix_a_by_default() {
    let mut state = state_with(vec![agent(
        "pane_1",
        "reviewer",
        "claude",
        AgentStatus::Blocked,
    )]);
    assert!(
        state.handle_input_bytes(b"\x02").actions.is_empty(),
        "prefix mode"
    );
    let actions = state.handle_input_bytes(b"a").actions;
    assert_eq!(method_names(&actions), ["approvals.list"]);
    assert!(matches!(
        state.overlay,
        Some(ClientShellOverlay::Approvals(_))
    ));
    // A bare `a` without the prefix is a plain key for the pane.
    let mut plain = state_with(vec![]);
    assert!(plain.handle_input_bytes(b"a").actions.is_empty());
    assert!(plain.overlay.is_none());
}

#[test]
fn the_inbox_asks_the_active_endpoint_for_dialogs_and_shows_them() {
    let mut state = state_with(vec![
        agent("pane_1", "reviewer", "claude", AgentStatus::Blocked),
        agent("pane_2", "worker", "pi", AgentStatus::Working),
    ]);
    let mut outcome = ClientShellInput::default();
    state.record_binding(KeybindMatch::Action(KeybindAction::Approvals), &mut outcome);
    let [ClientShellAction::Endpoint { endpoint_id, .. }] = &outcome.actions[..] else {
        panic!("{:?}", outcome.actions)
    };
    assert_eq!(endpoint_id, &ClientEndpointId::Local);
    assert_eq!(
        rows(&state),
        [("pane_1".to_owned(), None)],
        "only blocked agents are listed; details wait for the list"
    );
    assert!(settle(
        &mut state,
        listed(vec![detail(
            "pane_1",
            "reviewer",
            "claude",
            Some("bash:git"),
            &["1"],
            &["3"]
        )])
    )
    .is_empty());
    assert_eq!(
        rows(&state),
        [("pane_1".to_owned(), Some("bash:git".to_owned()))]
    );
    let frame = state.compose(120, 30).expect("frame");
    let text = frame_rows(&frame).join("\n");
    assert!(text.contains("approvals · 1 blocked"), "{text}");
    assert!(
        text.contains("claude  reviewer  pane_1  client-shell  bash:git"),
        "{text}"
    );
    assert!(text.contains("Do you want to proceed?"), "{text}");
    assert!(
        text.contains("2m04s"),
        "the age comes from the server: {text}"
    );
    assert!(
        text.contains("y yes · n no · 1-9 option · A same class · r refresh"),
        "{text}"
    );
}

#[test]
fn y_n_and_digits_send_one_answer_with_the_class_as_precondition() {
    let mut state = state_with(vec![agent(
        "pane_1",
        "reviewer",
        "claude",
        AgentStatus::Blocked,
    )]);
    inbox_with(
        &mut state,
        vec![detail(
            "pane_1",
            "reviewer",
            "claude",
            Some("bash:git"),
            &["1"],
            &["3"],
        )],
    );
    let actions = press(&mut state, b'y');
    let [params] = answer_params(&actions)[..] else {
        panic!("{actions:?}")
    };
    assert_eq!(params.answer, Some(ApprovalsAnswer::Yes));
    assert_eq!(params.keys, None);
    assert_eq!(params.class.as_deref(), Some("bash:git"));
    assert_eq!(params.target, "pane_1");
    // Every answer refreshes the list once it is in.
    assert_eq!(
        method_names(&settle(&mut state, Ok(ResponseResult::Ok {}))),
        ["approvals.list"]
    );
    settle(
        &mut state,
        listed(vec![detail(
            "pane_1",
            "reviewer",
            "claude",
            Some("bash:git"),
            &["1"],
            &["3"],
        )]),
    );

    let actions = press(&mut state, b'n');
    assert_eq!(answer_params(&actions)[0].answer, Some(ApprovalsAnswer::No));
    settle(&mut state, Ok(ResponseResult::Ok {}));
    settle(
        &mut state,
        listed(vec![detail(
            "pane_1",
            "reviewer",
            "claude",
            Some("bash:git"),
            &["1"],
            &["3"],
        )]),
    );
    let actions = press(&mut state, b'2');
    let [params] = answer_params(&actions)[..] else {
        panic!("{actions:?}")
    };
    assert_eq!(params.answer, None);
    assert_eq!(params.keys, Some(vec!["2".to_owned()]));
    assert_eq!(params.class.as_deref(), Some("bash:git"));
    settle(&mut state, Ok(ResponseResult::Ok {}));
    settle(
        &mut state,
        listed(vec![detail(
            "pane_1",
            "reviewer",
            "claude",
            Some("bash:git"),
            &["1"],
            &["3"],
        )]),
    );
    // Every other key is consumed by the inbox and never reaches the pane.
    let outcome = state.handle_input_bytes(b"x\x7f");
    assert!(outcome.actions.is_empty() && outcome.requests.is_empty());
    // r asks for the list again.
    assert_eq!(method_names(&press(&mut state, b'r')), ["approvals.list"]);
}

#[test]
fn a_repeats_the_last_answer_over_every_row_of_the_selected_class() {
    let details = || {
        vec![
            detail("pane_1", "one", "claude", Some("bash:git"), &["1"], &["3"]),
            detail("pane_2", "two", "claude", Some("bash:git"), &["1"], &["3"]),
            detail("pane_3", "three", "claude", Some("web"), &["1"], &["3"]),
        ]
    };
    let mut state = state_with(vec![
        agent("pane_1", "one", "claude", AgentStatus::Blocked),
        agent("pane_2", "two", "claude", AgentStatus::Blocked),
        agent("pane_3", "three", "claude", AgentStatus::Blocked),
    ]);
    inbox_with(&mut state, details());
    // Before any answer, A explains itself and sends nothing.
    assert!(press(&mut state, b'A').is_empty());
    assert!(
        message(&state).contains("Answer one agent first"),
        "{}",
        message(&state)
    );
    // y answers the selected row.
    press(&mut state, b'y');
    settle(&mut state, Ok(ResponseResult::Ok {}));
    settle(&mut state, listed(details()));
    // A answers every bash:git row with yes, one request per agent, each carrying
    // the class; the web dialog is left alone.
    let actions = press(&mut state, b'A');
    let params = answer_params(&actions);
    assert_eq!(params.len(), 2, "{actions:?}");
    assert!(params
        .iter()
        .all(|params| params.answer == Some(ApprovalsAnswer::Yes)
            && params.class.as_deref() == Some("bash:git")));
    let targets: Vec<&str> = params.iter().map(|params| params.target.as_str()).collect();
    assert_eq!(targets, ["pane_1", "pane_2"]);
    assert!(
        message(&state).contains("Answered 2 with yes"),
        "{}",
        message(&state)
    );
    // The refresh waits for the last answer; a refusal is shown in the footer.
    assert!(settle(
        &mut state,
        Err(ClientShellEndpointError {
            code: Some("agent_not_blocked".into()),
            message: "agent one is not blocked".into(),
        })
    )
    .is_empty());
    assert!(
        message(&state).contains("one is not blocked"),
        "{}",
        message(&state)
    );
    assert!(
        state.endpoint_error.is_none(),
        "an expected refusal is no toast"
    );
    let actions = settle(
        &mut state,
        Err(ClientShellEndpointError {
            code: Some("approval_dialog_changed".into()),
            message: "the dialog of two changed".into(),
        }),
    );
    assert_eq!(method_names(&actions), ["approvals.list"]);
}

#[test]
fn answers_without_known_keys_are_refused_with_a_hint() {
    let details = || {
        vec![
            detail(
                "pane_1",
                "codex",
                "codex",
                Some("trust-folder"),
                &["enter"],
                &[],
            ),
            detail("pane_2", "pi", "pi", None, &[], &[]),
        ]
    };
    let mut state = state_with(vec![
        agent("pane_1", "codex", "codex", AgentStatus::Blocked),
        agent("pane_2", "pi", "pi", AgentStatus::Blocked),
    ]);
    inbox_with(&mut state, details());
    assert!(press(&mut state, b'n').is_empty(), "codex has no backed no");
    assert!(message(&state).contains("codex"), "{}", message(&state));
    // A digit is the dialog's own option key and always works.
    let actions = press(&mut state, b'1');
    assert_eq!(answer_params(&actions)[0].keys, Some(vec!["1".to_owned()]));
    settle(&mut state, Ok(ResponseResult::Ok {}));
    settle(&mut state, listed(details()));
    // The pi dialog has no class: A has nothing to match.
    press(&mut state, b'j');
    assert!(press(&mut state, b'A').is_empty());
    assert!(message(&state).contains("no class"), "{}", message(&state));
    // Moving past the ends stays inside the list.
    press(&mut state, b'j');
    press(&mut state, b'j');
    let Some(ClientShellOverlay::Approvals(approvals)) = &state.overlay else {
        panic!()
    };
    assert_eq!(approvals.selected, 1);
}

#[test]
fn enter_jumps_to_the_pane_and_esc_closes() {
    let mut state = state_with(vec![agent(
        "pane_1",
        "reviewer",
        "claude",
        AgentStatus::Blocked,
    )]);
    inbox_with(
        &mut state,
        vec![detail(
            "pane_1",
            "reviewer",
            "claude",
            Some("edit"),
            &["1"],
            &["3"],
        )],
    );
    assert_eq!(method_names(&press(&mut state, b'\r')), ["pane.focus"]);
    assert!(state.overlay.is_none(), "jumping closes the inbox");
    let mut outcome = ClientShellInput::default();
    state.open_approvals_overlay(&mut outcome);
    assert!(matches!(
        state.overlay,
        Some(ClientShellOverlay::Approvals(_))
    ));
    let actions = press(&mut state, b'\x1b');
    assert!(actions.is_empty() && state.overlay.is_none());
}

fn remote_endpoint() -> ClientEndpointId {
    ClientEndpointId::Ssh(
        crate::client::endpoint::ProfileId::parse("0123456789abcdef0123456789abcdef").unwrap(),
    )
}

#[test]
fn the_list_spans_machines_and_other_machines_are_jumped_to_not_answered() {
    let mut state = state_with(vec![agent(
        "pane_1",
        "local",
        "claude",
        AgentStatus::Blocked,
    )]);
    let remote = remote_endpoint();
    let profile = crate::client::endpoint::SavedSshEndpoint {
        id: crate::client::endpoint::ProfileId::parse("0123456789abcdef0123456789abcdef").unwrap(),
        label: "Build".into(),
        target: "dev@build.example".into(),
        session: "agents".into(),
        enabled: true,
    };
    state.set_endpoint_catalog(&[profile]);
    state.set_endpoint_status(&remote, ClientEndpointStatus::Online);
    let mut remote_snapshot = snapshot();
    remote_snapshot.boot_id = "remote-boot".into();
    remote_snapshot.agents = vec![agent(
        "pane_9",
        "remote-worker",
        "claude",
        AgentStatus::Blocked,
    )];
    state.set_endpoint_snapshot(&remote, Box::new(remote_snapshot));
    let actions = inbox_with(
        &mut state,
        vec![detail(
            "pane_1",
            "local",
            "claude",
            Some("bash:git"),
            &["1"],
            &["3"],
        )],
    );
    assert!(actions.is_empty());
    // The row with a known age comes first; the remote row is listed without details.
    assert_eq!(
        rows(&state),
        [
            ("pane_1".to_owned(), Some("bash:git".to_owned())),
            ("pane_9".to_owned(), None)
        ]
    );
    let text = frame_rows(&state.compose(120, 30).expect("frame")).join("\n");
    assert!(text.contains("Build · enter to jump"), "{text}");
    press(&mut state, b'j');
    assert!(
        press(&mut state, b'y').is_empty(),
        "not answerable from here"
    );
    assert!(
        message(&state).contains("not the active machine"),
        "{}",
        message(&state)
    );
    // Enter jumps: it activates that machine focused on the pane and closes the inbox.
    let actions = press(&mut state, b'\r');
    let [ClientShellAction::ActivateEndpoint {
        endpoint_id,
        target,
    }] = &actions[..]
    else {
        panic!("activation")
    };
    assert_eq!(endpoint_id, &remote);
    assert!(matches!(target, Some(ClientEndpointFocusTarget::Pane(pane)) if pane == "pane_9"));
    assert!(state.overlay.is_none());
}

#[test]
fn a_server_without_the_list_method_keeps_snapshot_rows() {
    let mut state = state_with(vec![agent(
        "pane_1",
        "reviewer",
        "claude",
        AgentStatus::Blocked,
    )]);
    state.set_endpoint_methods(Some(vec!["pane.focus".into()]));
    let mut outcome = ClientShellInput::default();
    state.open_approvals_overlay(&mut outcome);
    assert!(endpoint_requests(&outcome.actions).is_empty());
    assert_eq!(rows(&state).len(), 1);
    assert!(
        message(&state).contains("does not support approvals.list"),
        "{}",
        message(&state)
    );
}

fn endpoint_requests(actions: &[ClientShellAction]) -> Vec<ClientEndpointId> {
    actions
        .iter()
        .filter_map(|action| match action {
            ClientShellAction::Endpoint { endpoint_id, .. } => Some(endpoint_id.clone()),
            _ => None,
        })
        .collect()
}

#[test]
fn orbix_approvals_opens_the_inbox_once_the_first_snapshot_arrives() {
    let mut state = ClientShellState::new(
        ClientShellConfig::from_config(&Config::default()).with_startup_approvals(true),
    );
    assert!(state.overlay.is_none());
    state.set_snapshot(Box::new(snapshot()));
    assert_eq!(
        method_names(&state.take_deferred_actions()),
        ["approvals.list"]
    );
    assert!(matches!(
        state.overlay,
        Some(ClientShellOverlay::Approvals(_))
    ));
    // Once only: later snapshots never reopen it.
    state.overlay = None;
    let mut next = snapshot();
    next.revision = 2;
    state.set_snapshot(Box::new(next));
    assert!(state.overlay.is_none());
    assert!(state.take_deferred_actions().is_empty());
}

#[test]
fn a_refused_answer_is_a_notice_only_once_the_inbox_is_closed() {
    let details = || {
        vec![detail(
            "pane_1",
            "reviewer",
            "claude",
            Some("bash:git"),
            &["1"],
            &["3"],
        )]
    };
    let refused = || {
        Err(ClientShellEndpointError {
            code: Some("agent_not_blocked".to_owned()),
            message: "agent reviewer is not blocked".to_owned(),
        })
    };
    // While the inbox is open its footer carries the refusal: no notice is raised.
    let mut state = state_with(vec![agent(
        "pane_1",
        "reviewer",
        "claude",
        AgentStatus::Blocked,
    )]);
    inbox_with(&mut state, details());
    press(&mut state, b'y');
    settle(&mut state, refused());
    assert!(state.visible_endpoint_notice.is_none());

    // An answer that fails after the inbox closed is a notice like any other.
    let mut state = state_with(vec![agent(
        "pane_1",
        "reviewer",
        "claude",
        AgentStatus::Blocked,
    )]);
    inbox_with(&mut state, details());
    press(&mut state, b'y');
    press(&mut state, b'\x1b');
    assert!(state.overlay.is_none());
    settle(&mut state, refused());
    let notice = state.visible_endpoint_notice.as_ref().expect("a notice");
    assert!(
        notice.key.code.ends_with("agent_not_blocked"),
        "{}",
        notice.key.code
    );
    assert!(notice.body.contains("not blocked"), "{}", notice.body);
}
