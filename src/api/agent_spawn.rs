//! `agent.spawn`: split a pane and start a named agent in it.
//!
//! Runs on the api connection thread so the fresh pane's shell gets a moment to
//! initialize without blocking the app loop; it composes the same `pane.split`
//! and `agent.start` methods a CLI caller would use.

use std::time::{Duration, Instant};

use crate::api::schema::{
    AgentSpawnParams, AgentStartParams, ErrorResponse, IsolationRequest, Method, PaneInfo,
    PaneListParams, PaneSplitParams, PaneTarget, Request, ResponseResult, SplitDirection,
    SuccessResponse, WorktreeCreateParams,
};
use crate::api::server::{dispatch_to_app_with_timeout, APP_RESPONSE_TIMEOUT};
use crate::api::ApiRequestSender;
use crate::app::agents::StartedAgent;
use crate::driver::{DriverPreference, DriverTier, HANDSHAKE_TIMEOUT};

/// The error a structured launch answers when its bridge failed or never came up.
const BRIDGE_HANDSHAKE_FAILED: &str = "driver_handshake_failed";
use crate::security::Security;

/// Matches the CLI's `agent start` window for a pane shell that is still initializing.
const PANE_SHELL_READINESS_RETRY_TIMEOUT: Duration = Duration::from_secs(2);
const PANE_SHELL_READINESS_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Either the decoded success result or the encoded error response (id rewritten to the caller's).
pub(super) type Dispatched = Result<ResponseResult, String>;

pub(crate) fn spawn_agent(
    request_id: String,
    params: AgentSpawnParams,
    api_tx: &ApiRequestSender,
    drivers: &crate::driver::DriverHub,
    security: &Security,
) -> String {
    let AgentSpawnParams {
        name,
        kind,
        model,
        pane_id,
        tab_id,
        cwd,
        direction,
        focus,
        timeout_ms,
        args,
        caller_pane_id,
        grants,
        team,
        slot,
        env,
        driver,
        max_cost,
        isolation,
        ..
    } = params;
    let direction = direction.unwrap_or(SplitDirection::Right);
    if team
        .as_deref()
        .is_some_and(|team| !crate::app::agents::valid_agent_team(team))
    {
        return encode_error(
            &request_id,
            "invalid_agent_team",
            crate::app::agents::INVALID_AGENT_TEAM_MESSAGE,
        );
    }
    let target_pane_id = match tab_id {
        Some(tab_id) => match focused_pane_in_tab(&request_id, &tab_id, api_tx) {
            Ok(pane_id) => Some(pane_id),
            Err(response) => return response,
        },
        None => pane_id.or_else(|| caller_pane_id.clone()),
    };

    // `worktree` isolation starts the agent in a new worktree's root pane instead of a
    // split; `inherit` does too when the repository around the new pane requires it.
    let spawn_cwd = cwd.clone().or_else(|| {
        caller_pane_id
            .as_deref()
            .and_then(|pane_id| pane_cwd(&request_id, pane_id, api_tx))
    });
    if isolation == IsolationRequest::Worktree
        || (isolation == IsolationRequest::Inherit
            && inherits_worktree(&request_id, spawn_cwd.as_deref(), api_tx))
    {
        return spawn_in_worktree(
            &request_id,
            WorktreeSpawn {
                name,
                kind,
                model,
                cwd,
                focus,
                timeout_ms,
                args,
                caller_pane_id,
                team,
                slot,
                env,
                isolation,
                driver,
                max_cost,
            },
            api_tx,
            drivers,
            security,
        );
    }

    let split = dispatch(
        &request_id,
        "split",
        Method::PaneSplit(PaneSplitParams {
            workspace_id: None,
            target_pane_id,
            direction,
            ratio: None,
            cwd,
            focus,
            right_click: Default::default(),
            env: Default::default(),
            caller_pane_id,
            grants,
        }),
        api_tx,
    );
    let pane = match split {
        Ok(ResponseResult::PaneInfo { pane }) => pane,
        Ok(_) => return unexpected_response(&request_id, "pane.split"),
        Err(response) => return response,
    };

    let start_params = AgentStartParams {
        name,
        kind,
        model,
        pane_id: pane.pane_id.clone(),
        args,
        slot,
        env,
        timeout_ms,
        driver,
        isolation,
    };
    let close_pane = |request_id: &str| {
        // The split was ours alone; a failed start must not leave a stray pane behind.
        let _ = dispatch(
            request_id,
            "close",
            Method::PaneClose(crate::api::schema::PaneTarget {
                pane_id: pane.pane_id.clone(),
            }),
            api_tx,
        );
    };
    let started = match start_agent_in_pane(
        &request_id,
        &pane,
        start_params.clone(),
        team.clone(),
        api_tx,
    ) {
        Ok(started) => started,
        Err(response) => {
            close_pane(&request_id);
            return response;
        }
    };
    let started = match finish_spawn(
        &request_id,
        &pane,
        start_params,
        started,
        team,
        max_cost,
        api_tx,
        drivers,
    ) {
        Ok(started) => started,
        Err(response) => {
            close_pane(&request_id);
            return response;
        }
    };
    encode_success(
        request_id,
        ResponseResult::AgentSpawned {
            pane,
            agent: Box::new(started.agent),
            argv: started.argv,
            slot: started.slot,
            slot_dir: started.slot_dir,
            isolation: Some(started.isolation),
        },
    )
}

/// What `agent spawn` carries into a new worktree's root pane.
struct WorktreeSpawn {
    name: String,
    kind: String,
    model: Option<String>,
    cwd: Option<String>,
    focus: bool,
    timeout_ms: Option<u64>,
    args: Vec<String>,
    caller_pane_id: Option<String>,
    team: Option<String>,
    slot: Option<String>,
    env: std::collections::HashMap<String, Option<String>>,
    isolation: IsolationRequest,
    driver: DriverPreference,
    max_cost: Option<crate::ledger::Usd>,
}

/// Finishes a spawn in `pane` once the app started its agent, as `agent
/// spawn` does for a split and for a worktree's root pane alike: waits for a
/// structured launch's bridge, falls back to the terminal in the same pane
/// when `auto` asked for the tier, and registers the pane's own budget
/// (`--max-cost`, else `[budgets] default_max_cost`). `Err` is the response to
/// answer once the caller removed what it created.
pub(super) fn finish_spawn(
    request_id: &str,
    pane: &PaneInfo,
    params: AgentStartParams,
    started: StartedAgent,
    team: Option<String>,
    max_cost: Option<crate::ledger::Usd>,
    api_tx: &ApiRequestSender,
    drivers: &crate::driver::DriverHub,
) -> Result<StartedAgent, String> {
    let started = match await_bridge(drivers, &started.agent) {
        Ok(()) => started,
        Err(message) => {
            // Only `auto` falls back, and only to the terminal; an explicit
            // tier fails the spawn with nothing left running.
            if params.driver != DriverPreference::Auto {
                return Err(launch_failed(request_id, &message, None));
            }
            start_agent_in_pane(
                request_id,
                pane,
                AgentStartParams {
                    driver: DriverPreference::Pty,
                    ..params
                },
                team,
                api_tx,
            )
            .map_err(|fallback| launch_failed(request_id, &message, Some(&fallback)))?
        }
    };
    // The budget is this pane's alone; a cost entry in it beyond the limit closes it.
    let default = crate::config::Config::load()
        .config
        .budgets
        .default_max_cost_micros();
    if let Some(max_cost) =
        crate::ledger::budget::effective_limit(max_cost, crate::ledger::Usd::from_micros(default))
    {
        crate::ledger::budget::register(
            &format!("agent:{}", pane.pane_id),
            crate::ledger::budget::BudgetKind::Agent,
            None,
            [(pane.pane_id.clone(), pane.terminal_id.clone())],
            max_cost,
        );
    }
    Ok(started)
}

/// The response for a structured launch that failed and left nothing running:
/// the handshake's own reason first, then the terminal fallback's error when
/// `auto` tried one and it failed too.
fn launch_failed(request_id: &str, handshake: &str, fallback: Option<&str>) -> String {
    let message = match fallback.and_then(error_code) {
        Some(code) => {
            format!("{handshake}; the terminal fallback in the same pane then failed with {code}")
        }
        None => handshake.to_owned(),
    };
    encode_error(request_id, BRIDGE_HANDSHAKE_FAILED, message)
}

/// The journal method of a worktree removed after the agent meant to run in it failed
/// to start.
pub(crate) const WORKTREE_REMOVED_EVENT: &str = "agent.spawn.worktree_removed";

/// `agent spawn --isolation worktree`: `worktree.create` (a detached checkout at HEAD,
/// owned by the user) and then the agent in its root pane. A failed start removes the
/// worktree again and journals that, so nothing is left behind.
fn spawn_in_worktree(
    request_id: &str,
    spawn: WorktreeSpawn,
    api_tx: &ApiRequestSender,
    drivers: &crate::driver::DriverHub,
    security: &Security,
) -> String {
    let WorktreeSpawn {
        name,
        kind,
        model,
        cwd,
        focus,
        timeout_ms,
        args,
        caller_pane_id,
        team,
        slot,
        env,
        isolation,
        driver,
        max_cost,
    } = spawn;
    let created = dispatch(
        request_id,
        "worktree",
        Method::WorktreeCreate(WorktreeCreateParams {
            caller_pane_id,
            workspace_id: None,
            cwd,
            branch: None,
            path: None,
            base: None,
            label: None,
            focus,
            trust_repository: false,
            managed_by: crate::api::schema::ManagedBy::User,
        }),
        api_tx,
    );
    let (root_pane, workspace) = match created {
        Ok(ResponseResult::WorktreeCreated {
            root_pane,
            workspace,
            ..
        }) => (root_pane, workspace),
        Ok(_) => return unexpected_response(request_id, "worktree.create"),
        Err(response) => return response,
    };
    let start_params = AgentStartParams {
        name,
        kind,
        model,
        pane_id: root_pane.pane_id.clone(),
        args,
        slot,
        env,
        timeout_ms,
        driver,
        isolation,
    };
    // The root pane gets what a split gets: the bridge awaited, the fallback
    // of `auto`, and its own budget.
    match start_agent_in_pane(
        request_id,
        &root_pane,
        start_params.clone(),
        team.clone(),
        api_tx,
    )
    .and_then(|started| {
        finish_spawn(
            request_id,
            &root_pane,
            start_params,
            started,
            team,
            max_cost,
            api_tx,
            drivers,
        )
    }) {
        Ok(started) => encode_success(
            request_id.to_owned(),
            ResponseResult::AgentSpawned {
                pane: root_pane,
                agent: Box::new(started.agent),
                argv: started.argv,
                slot: started.slot,
                slot_dir: started.slot_dir,
                isolation: Some(started.isolation),
            },
        ),
        Err(response) => {
            // The worktree was ours alone; a failed start must not leave it behind. The
            // removal runs inside this request, so it is journaled here rather than as
            // a request of its own.
            let removed = dispatch(
                request_id,
                "worktree",
                Method::WorktreeRemove(crate::api::schema::WorktreeRemoveParams {
                    workspace_id: workspace.workspace_id.clone(),
                    force: true,
                    trust_repository: false,
                }),
                api_tx,
            );
            security.audit().append(
                crate::security::audit::Actor::User,
                WORKTREE_REMOVED_EVENT,
                serde_json::json!({
                    "workspace_id": workspace.workspace_id,
                    "worktree_path": root_pane.cwd,
                    "pane_id": root_pane.pane_id,
                    "start_error": error_code(&response).unwrap_or_else(|| "unknown".to_string()),
                }),
                if removed.is_ok() {
                    crate::security::audit::Outcome::Ok
                } else {
                    crate::security::audit::Outcome::Error
                },
                None,
            );
            response
        }
    }
}

/// The directory a pane's shell is in, for the repository lookup before a split.
fn pane_cwd(request_id: &str, pane_id: &str, api_tx: &ApiRequestSender) -> Option<String> {
    match dispatch(
        request_id,
        "cwd",
        Method::PaneGet(PaneTarget {
            pane_id: pane_id.to_owned(),
        }),
        api_tx,
    ) {
        Ok(ResponseResult::PaneInfo { pane }) => pane.cwd,
        _ => None,
    }
}

/// Whether `inherit` resolves to `worktree` for the repository around `cwd`: an
/// untrusted repository whose profile is `worktree`.
fn inherits_worktree(request_id: &str, cwd: Option<&str>, api_tx: &ApiRequestSender) -> bool {
    let Some(cwd) = cwd else {
        return false;
    };
    matches!(
        dispatch(
            request_id,
            "repo",
            Method::RepoStatus(crate::api::schema::RepoTargetParams {
                path: Some(cwd.to_owned()),
                json: false,
            }),
            api_tx,
        ),
        Ok(ResponseResult::RepoStatus { info })
            if info.required_level == crate::api::schema::IsolationLevel::Worktree
    )
}

/// Starts (and tags) an agent in an existing pane, retrying while the pane's shell is
/// still initializing. The caller owns the pane's lifetime when this fails.
pub(super) fn start_agent_in_pane(
    request_id: &str,
    pane: &PaneInfo,
    params: AgentStartParams,
    team: Option<String>,
    api_tx: &ApiRequestSender,
) -> Result<StartedAgent, String> {
    // A worktree worker's start names no pane: it starts in the checkout's root
    // pane this caller was handed.
    let params = if params.pane_id.is_empty() {
        AgentStartParams {
            pane_id: pane.pane_id.clone(),
            ..params
        }
    } else {
        params
    };
    let ResponseResult::AgentStarted {
        agent,
        argv,
        slot,
        slot_dir,
        isolation,
    } = start_when_shell_ready(request_id, pane, params, api_tx)?
    else {
        return Err(unexpected_response(request_id, "agent.start"));
    };
    let started = StartedAgent {
        agent,
        argv,
        slot,
        slot_dir,
        isolation: isolation.unwrap_or_default(),
    };
    match team {
        Some(team) => {
            match dispatch(
                request_id,
                "tag",
                Method::AgentTag(crate::api::schema::AgentTagParams {
                    target: started
                        .agent
                        .name
                        .clone()
                        .unwrap_or_else(|| pane.pane_id.clone()),
                    team: Some(team),
                }),
                api_tx,
            )? {
                ResponseResult::AgentInfo { agent } => Ok(StartedAgent { agent, ..started }),
                _ => Err(unexpected_response(request_id, "agent.tag")),
            }
        }
        None => Ok(started),
    }
}

/// A brand-new pane's shell may still be exec'ing or sourcing its rc files when the
/// start lands, so `agent_pane_busy` is retried while the pane still shows the
/// terminal the split created. Any other pane would be someone else's by then.
fn start_when_shell_ready(
    request_id: &str,
    pane: &PaneInfo,
    params: AgentStartParams,
    api_tx: &ApiRequestSender,
) -> Dispatched {
    start_when_pane_ready(request_id, &pane.pane_id, &pane.terminal_id, params, api_tx)
}

/// [`start_when_shell_ready`] for a caller that knows the pane by its ids, as
/// the fallback of a failed structured launch does.
fn start_when_pane_ready(
    request_id: &str,
    pane_id: &str,
    terminal_id: &str,
    params: AgentStartParams,
    api_tx: &ApiRequestSender,
) -> Dispatched {
    let deadline = Instant::now() + PANE_SHELL_READINESS_RETRY_TIMEOUT;
    loop {
        let error = match dispatch(
            request_id,
            "start",
            Method::AgentStart(params.clone()),
            api_tx,
        ) {
            Ok(result) => return Ok(result),
            Err(response) => response,
        };
        let retryable = error_code(&error).as_deref() == Some("agent_pane_busy")
            && Instant::now() < deadline
            && pane_terminal_id(request_id, pane_id, api_tx).as_deref() == Some(terminal_id);
        if !retryable {
            return Err(error);
        }
        std::thread::sleep(
            PANE_SHELL_READINESS_POLL_INTERVAL
                .min(deadline.saturating_duration_since(Instant::now())),
        );
    }
}

fn focused_pane_in_tab(
    request_id: &str,
    tab_id: &str,
    api_tx: &ApiRequestSender,
) -> Result<String, String> {
    let panes = match dispatch(
        request_id,
        "panes",
        Method::PaneList(PaneListParams { workspace_id: None }),
        api_tx,
    ) {
        Ok(ResponseResult::PaneList { panes }) => panes,
        Ok(_) => return Err(unexpected_response(request_id, "pane.list")),
        Err(response) => return Err(response),
    };
    panes
        .into_iter()
        .find(|pane| pane.tab_id == tab_id && pane.focused)
        .map(|pane| pane.pane_id)
        .ok_or_else(|| {
            encode_error(
                request_id,
                "tab_not_found",
                format!("tab {tab_id} has no focused pane to split"),
            )
        })
}

fn pane_terminal_id(request_id: &str, pane_id: &str, api_tx: &ApiRequestSender) -> Option<String> {
    let ResponseResult::PaneInfo { pane } = dispatch(
        request_id,
        "pane",
        Method::PaneGet(crate::api::schema::PaneTarget {
            pane_id: pane_id.to_owned(),
        }),
        api_tx,
    )
    .ok()?
    else {
        return None;
    };
    Some(pane.terminal_id)
}

/// Sends one request to the app and decodes it: `Ok(result)` or `Err(encoded error
/// response, id rewritten to the caller's)`. Sub-requests use `"<id>:<suffix>"` ids.
pub(super) fn dispatch(
    request_id: &str,
    suffix: &str,
    method: Method,
    api_tx: &ApiRequestSender,
) -> Dispatched {
    let response = dispatch_to_app_with_timeout(
        Request {
            id: format!("{request_id}:{suffix}"),
            method,
        },
        api_tx,
        Some(APP_RESPONSE_TIMEOUT),
    );
    let mut value: serde_json::Value = serde_json::from_str(&response).unwrap_or_else(|_| {
        serde_json::json!({
            "id": request_id,
            "error": {"code": "server_unavailable", "message": "unreadable app response"}
        })
    });
    if value.get("error").is_some() {
        value["id"] = serde_json::Value::String(request_id.to_owned());
        return Err(value.to_string());
    }
    match serde_json::from_value::<SuccessResponse>(value) {
        Ok(success) => Ok(success.result),
        Err(_) => Err(unexpected_response(request_id, "app")),
    }
}

/// Inverse of [`dispatch`] for a response string produced on this layer: an error envelope
/// becomes `Err` (id untouched), anything else decodes as a success result.
pub(super) fn decode(response: String) -> Dispatched {
    let value: serde_json::Value = match serde_json::from_str(&response) {
        Ok(value) => value,
        Err(_) => {
            return Err(unexpected_response("", "app"));
        }
    };
    if value.get("error").is_some() {
        return Err(response);
    }
    match serde_json::from_value::<SuccessResponse>(value) {
        Ok(success) => Ok(success.result),
        Err(_) => Err(unexpected_response("", "app")),
    }
}

/// Waits for the bridge of a structured launch: `Ok` once it reported its first
/// state, `Err` with the reason when it failed or did not come up in time.
/// A terminal launch is ready as soon as the app answered.
pub(super) fn await_bridge(
    drivers: &crate::driver::DriverHub,
    agent: &crate::api::schema::AgentInfo,
) -> Result<(), String> {
    let structured = agent
        .driver
        .as_ref()
        .is_some_and(|driver| matches!(driver.tier, DriverTier::Acp | DriverTier::Native));
    if !structured {
        return Ok(());
    }
    let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
    match drivers.wait_handshake(&agent.terminal_id, deadline) {
        Some(crate::driver::hub::HandshakeOutcome::Ready) => Ok(()),
        Some(crate::driver::hub::HandshakeOutcome::Failed { message, .. }) => Err(message),
        None => {
            let message = "the driver bridge did not finish its handshake in time".to_owned();
            drivers.abandon(&agent.terminal_id, BRIDGE_HANDSHAKE_FAILED, &message);
            Err(message)
        }
    }
}

/// Finishes `agent.start` for a structured launch: waits for its bridge, and
/// falls back to the terminal in the same pane when `auto` asked for the tier.
pub(super) fn finish_agent_start(
    request_id: String,
    preference: DriverPreference,
    fallback: AgentStartParams,
    response: String,
    api_tx: &ApiRequestSender,
    drivers: &crate::driver::DriverHub,
) -> String {
    let decoded = match decode(response.clone()) {
        Ok(decoded) => decoded,
        Err(_) => return response,
    };
    let ResponseResult::AgentStarted { agent, .. } = decoded else {
        return response;
    };
    match await_bridge(drivers, &agent) {
        Ok(()) => response,
        Err(message) => match preference {
            DriverPreference::Auto => {
                let pane_id = agent.pane_id.clone();
                match start_when_pane_ready(
                    &request_id,
                    &pane_id,
                    &agent.terminal_id,
                    fallback,
                    api_tx,
                ) {
                    Ok(result) => encode_success(request_id, result),
                    Err(error) => launch_failed(&request_id, &message, Some(&error)),
                }
            }
            _ => launch_failed(&request_id, &message, None),
        },
    }
}

fn error_code(error_response: &str) -> Option<String> {
    serde_json::from_str::<ErrorResponse>(error_response)
        .ok()
        .map(|error| error.error.code)
}

pub(super) fn encode_success(request_id: String, result: ResponseResult) -> String {
    serde_json::to_string(&SuccessResponse {
        id: request_id,
        result,
    })
    .unwrap_or_else(|_| {
        r#"{"id":"","error":{"code":"internal_error","message":"failed to encode response"}}"#
            .to_string()
    })
}

pub(super) fn encode_error(
    request_id: &str,
    code: &str,
    message: impl std::fmt::Display,
) -> String {
    serde_json::to_string(&ErrorResponse {
        id: request_id.to_owned(),
        error: crate::api::schema::ErrorBody {
            code: code.to_owned(),
            message: message.to_string(), candidates: Vec::new(),
            isolation: None,
},
    })
    .unwrap_or_else(|_| {
        r#"{"id":"","error":{"code":"serialization_error","message":"failed to serialize endpoint response"}}"#
            .to_string()
    })
}

fn unexpected_response(request_id: &str, method: &str) -> String {
    encode_error(
        request_id,
        "internal_error",
        format!("{method} returned an unexpected result"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dispatch_surfaces_app_errors_with_the_caller_request_id() {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<crate::api::ApiRequestMessage>();
        runtime.spawn(async move {
            while let Some(message) = rx.recv().await {
                let _ = message.respond_to.send(
                    r#"{"id":"other","error":{"code":"agent_pane_busy","message":"busy"}}"#
                        .to_owned(),
                );
            }
        });
        let error = runtime
            .block_on(async {
                dispatch(
                    "req",
                    "start",
                    Method::PaneClose(crate::api::schema::PaneTarget {
                        pane_id: "w1:p1".into(),
                    }),
                    &tx,
                )
            })
            .expect_err("app errors are returned as encoded responses");
        let error: ErrorResponse = serde_json::from_str(&error).unwrap();
        assert_eq!(error.id, "req");
        assert_eq!(error.error.code, "agent_pane_busy");
        assert_eq!(error_code("not json"), None);
    }
}
