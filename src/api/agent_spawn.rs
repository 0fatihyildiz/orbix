//! `agent.spawn`: split a pane and start a named agent in it.
//!
//! Runs on the api connection thread so the fresh pane's shell gets a moment to
//! initialize without blocking the app loop; it composes the same `pane.split`
//! and `agent.start` methods a CLI caller would use.

use std::time::{Duration, Instant};

use crate::api::schema::{
    AgentSpawnParams, AgentStartParams, ErrorResponse, Method, PaneInfo, PaneListParams,
    PaneSplitParams, Request, ResponseResult, SplitDirection, SuccessResponse,
};
use crate::api::server::{dispatch_to_app_with_timeout, APP_RESPONSE_TIMEOUT};
use crate::api::ApiRequestSender;
use crate::app::agents::StartedAgent;

/// Matches the CLI's `agent start` window for a pane shell that is still initializing.
const PANE_SHELL_READINESS_RETRY_TIMEOUT: Duration = Duration::from_secs(2);
const PANE_SHELL_READINESS_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// Either the decoded success result or the encoded error response (id rewritten to the caller's).
pub(super) type Dispatched = Result<ResponseResult, String>;

pub(crate) fn spawn_agent(
    request_id: String,
    params: AgentSpawnParams,
    api_tx: &ApiRequestSender,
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
    };
    let started = match start_agent_in_pane(&request_id, &pane, start_params, team, api_tx) {
        Ok(started) => started,
        Err(response) => {
            // The split was ours alone; a failed start must not leave a stray pane behind.
            let _ = dispatch(
                &request_id,
                "close",
                Method::PaneClose(crate::api::schema::PaneTarget {
                    pane_id: pane.pane_id.clone(),
                }),
                api_tx,
            );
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
        },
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
    let ResponseResult::AgentStarted {
        agent,
        argv,
        slot,
        slot_dir,
    } = start_when_shell_ready(request_id, pane, params, api_tx)?
    else {
        return Err(unexpected_response(request_id, "agent.start"));
    };
    let started = StartedAgent {
        agent,
        argv,
        slot,
        slot_dir,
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
            && pane_terminal_id(request_id, &pane.pane_id, api_tx).as_deref()
                == Some(pane.terminal_id.as_str());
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
