//! `agent.send --wait` and `agent.inbox --wait`: connection-thread waits layered on the
//! synchronous app handlers. Without `wait` those handlers answer directly.

use std::io;
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::api::agent_spawn::{dispatch, encode_error, encode_success};
use crate::api::schema::{
    AgentDelivery, AgentInboxParams, AgentInfo, AgentMessage, AgentSendParams, AgentStatus, Method,
    ResponseResult,
};
use crate::api::server::{should_stop_connection, CONNECTION_POLL_INTERVAL};
use crate::api::wait::{
    agent_wait_statuses, prompt_activity_statuses, remaining_timeout_ms, wait_for_resolved_agent,
    AgentWaitOutcome, AgentWaitTimeoutKind, ResolvedAgentWait, AGENT_PROMPT_EFFECT_TIMEOUT_MS,
};
use crate::api::{ApiRequestSender, EventHub};
use crate::ipc::LocalStream;

/// Stores the message, then (with `wait`) watches its injection and the recipient's next
/// settled state. Without `wait` this is the plain `agent.send` round trip.
pub(super) fn deliver_agent_message(
    request_id: String,
    params: AgentSendParams,
    stream: &mut LocalStream,
    api_tx: &ApiRequestSender,
    event_hub: &EventHub,
    running: &Arc<AtomicBool>,
) -> io::Result<Option<String>> {
    let started = Instant::now();
    let mut store = params.clone();
    store.wait = false;
    let sent = dispatch(&request_id, "send", Method::AgentSend(store), api_tx);
    let sent = match sent {
        Ok(ResponseResult::AgentMessageSent {
            message,
            delivery,
            agent: Some(agent),
        }) => (message, delivery, agent),
        Ok(result) => return Ok(Some(encode_success(request_id, result))),
        Err(response) => return Ok(Some(response)),
    };
    if !params.wait {
        return Ok(Some(encode_success(
            request_id,
            ResponseResult::AgentMessageSent {
                message: sent.0,
                delivery: sent.1,
                agent: Some(sent.2),
            },
        )));
    }
    let mut stop = || should_stop_connection(stream, running);
    let (mut message, mut agent) = (sent.0, sent.2);
    let mut last_event_sequence = event_hub.current_sequence();

    // 1. Injection: a queued message rides the recipient's next settle.
    if sent.1 == AgentDelivery::Queued {
        let Some(outcome) = wait_for_resolved_agent(
            request_id.clone(),
            ResolvedAgentWait {
                target: params.to.clone(),
                until: vec![AgentStatus::Idle, AgentStatus::Done],
                timeout_ms: remaining_timeout_ms(params.timeout_ms, started),
                initial: agent.clone(),
                last_event_sequence,
                after_state_change_seq: None,
                accept_transient_status: true,
                timeout_kind: AgentWaitTimeoutKind::Status,
                park_max_ms: 0,
            },
            &mut stop,
            api_tx,
            event_hub,
        )?
        else {
            return Ok(None);
        };
        match outcome {
            AgentWaitOutcome::Matched(settled) => agent = *settled,
            AgentWaitOutcome::Response(response) => return Ok(Some(response)),
        }
        last_event_sequence = event_hub.current_sequence();
        let Some(stored) = stored_message(&request_id, &agent, &message.id, api_tx) else {
            return Ok(Some(encode_error(
                &request_id,
                "agent_not_found",
                format!("agent {} is no longer addressable", params.to),
            )));
        };
        if !stored.injected {
            // Settled without accepting input (for example still starting): report honestly.
            return Ok(Some(encode_success(
                request_id,
                ResponseResult::AgentMessageSent {
                    message: stored,
                    delivery: AgentDelivery::Queued,
                    agent: Some(agent),
                },
            )));
        }
        message = stored;
    } else if matches!(sent.1, AgentDelivery::Inbox | AgentDelivery::Hooked) {
        // Nothing is injected into the pane: `user` holds the message, and a hook
        // delivers it when the recipient's own integration next runs. There is no
        // activity to wait for.
        return Ok(Some(encode_success(
            request_id,
            ResponseResult::AgentMessageSent {
                message,
                delivery: sent.1,
                agent: Some(agent),
            },
        )));
    }

    // 2. Activity gate, then the settled state after it (as for `agent prompt --wait`).
    if agent.agent_status != AgentStatus::Working {
        let remaining = remaining_timeout_ms(params.timeout_ms, started);
        let (effect_timeout_ms, timeout_kind) = match remaining {
            Some(timeout_ms) if timeout_ms <= AGENT_PROMPT_EFFECT_TIMEOUT_MS => {
                (timeout_ms, AgentWaitTimeoutKind::Status)
            }
            _ => (
                AGENT_PROMPT_EFFECT_TIMEOUT_MS,
                AgentWaitTimeoutKind::PromptStalled {
                    timeout_ms: AGENT_PROMPT_EFFECT_TIMEOUT_MS,
                },
            ),
        };
        let Some(outcome) = wait_for_resolved_agent(
            request_id.clone(),
            ResolvedAgentWait {
                target: params.to.clone(),
                until: prompt_activity_statuses(),
                timeout_ms: Some(effect_timeout_ms),
                initial: agent.clone(),
                last_event_sequence,
                after_state_change_seq: Some(agent.state_change_seq),
                accept_transient_status: true,
                timeout_kind,
                park_max_ms: 0,
            },
            &mut stop,
            api_tx,
            event_hub,
        )?
        else {
            return Ok(None);
        };
        match outcome {
            AgentWaitOutcome::Matched(active) => agent = *active,
            AgentWaitOutcome::Response(response) => return Ok(Some(response)),
        }
    }
    if matches!(
        agent.agent_status,
        AgentStatus::Idle | AgentStatus::Done | AgentStatus::Blocked
    ) {
        return Ok(Some(delivered(request_id, message, agent, api_tx)));
    }

    // 3. Settled state.
    let Some(outcome) = wait_for_resolved_agent(
        request_id.clone(),
        ResolvedAgentWait {
            target: params.to,
            until: agent_wait_statuses(Vec::new()),
            timeout_ms: remaining_timeout_ms(params.timeout_ms, started),
            initial: agent.clone(),
            // Replay from before the gate so lifecycle events terminate this wait too.
            last_event_sequence,
            after_state_change_seq: None,
            accept_transient_status: false,
            timeout_kind: AgentWaitTimeoutKind::Status,
            park_max_ms: 0,
        },
        &mut stop,
        api_tx,
        event_hub,
    )?
    else {
        return Ok(None);
    };
    match outcome {
        AgentWaitOutcome::Matched(settled) => agent = *settled,
        AgentWaitOutcome::Response(response) => return Ok(Some(response)),
    }
    Ok(Some(delivered(request_id, message, agent, api_tx)))
}

fn delivered(
    request_id: String,
    message: AgentMessage,
    agent: AgentInfo,
    api_tx: &ApiRequestSender,
) -> String {
    let message = stored_message(&request_id, &agent, &message.id, api_tx).unwrap_or(message);
    encode_success(
        request_id,
        ResponseResult::AgentMessageDelivered { message, agent },
    )
}

/// Reads one message back from its recipient's inbox without changing read state.
fn stored_message(
    request_id: &str,
    recipient: &AgentInfo,
    message_id: &str,
    api_tx: &ApiRequestSender,
) -> Option<AgentMessage> {
    let response = match dispatch(
        request_id,
        "inbox",
        Method::AgentInbox(AgentInboxParams {
            caller_pid: None,
            caller_pane_id: Some(recipient.pane_id.clone()),
            all: true,
            wait: false,
            timeout_ms: None,
            json: false,
        }),
        api_tx,
    ) {
        Ok(ResponseResult::AgentInbox { messages, .. }) => messages,
        _ => return None,
    };
    response
        .into_iter()
        .find(|message| message.id == message_id)
}

/// Polls the caller's inbox until it has a message, bounded by `timeout_ms`.
pub(super) fn wait_for_inbox(
    request_id: String,
    params: AgentInboxParams,
    stream: &mut LocalStream,
    api_tx: &ApiRequestSender,
    running: &Arc<AtomicBool>,
) -> io::Result<Option<String>> {
    let deadline = params
        .timeout_ms
        .map(|ms| Instant::now() + Duration::from_millis(ms));
    loop {
        if should_stop_connection(stream, running)? {
            return Ok(None);
        }
        let mut poll = params.clone();
        poll.wait = false;
        let response = match dispatch(&request_id, "inbox", Method::AgentInbox(poll), api_tx) {
            // Re-encoded under the caller's id (the poll used a `:inbox` suffix).
            Ok(ResponseResult::AgentInbox {
                to,
                unread,
                messages,
            }) if !messages.is_empty() => encode_success(
                request_id,
                ResponseResult::AgentInbox {
                    to,
                    unread,
                    messages,
                },
            ),
            Ok(_) => {
                if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
                    return Ok(Some(encode_error(
                        &request_id,
                        "timeout",
                        "timed out waiting for agent inbox messages",
                    )));
                }
                std::thread::sleep(CONNECTION_POLL_INTERVAL);
                continue;
            }
            Err(response) => return Ok(Some(response)),
        };
        return Ok(Some(response));
    }
}
