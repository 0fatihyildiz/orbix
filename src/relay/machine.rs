//! One machine's Orbix as the relay sees it: its agents read through the
//! socket API, and a phone's command run against it. The relay host does
//! this for itself; `orbix relay link` runs the same code on a linked
//! machine. Reads go out as the plain user (nothing is journaled for them);
//! a command carries the `relay` envelope fields, so the journal on the
//! machine that ran it names the relay and the device that asked.

use std::time::Duration;

use crate::api::client::ApiClient;
use crate::api::schema::{
    AgentInfo, AgentStatus, AgentTarget, ApprovalInfo, ApprovalsAnswerParams, ApprovalsListParams,
    EmptyParams, Method, Request, WorkspaceInfo,
};
use crate::relay::protocol::{
    Action, AgentView, BlockedView, MachineState, Origin, RelayError, RunView, WorkspaceView,
    MAX_EXCERPT_BYTES,
};
use crate::security::caller::RequestContext;

const REQUEST_TIMEOUT: Duration = Duration::from_secs(5);
/// How coarsely a blocked agent's age is stated.
const AGE_BUCKET_MS: u64 = 10_000;
/// Finished runs kept in a snapshot, beside every active one.
const MAX_FINISHED_RUNS: usize = 20;
/// The excerpt bytes the blocked agents of one snapshot share: a fleet of blocked
/// agents must still fit the state push, whose body the relay bounds.
const MAX_EXCERPT_TOTAL_BYTES: usize = 256 * 1024;
/// What each blocked agent keeps of its excerpt once they are too many for the
/// full one: enough to see what the dialog is about.
const MIN_EXCERPT_BYTES: usize = 1024;

pub(crate) struct Machine {
    id: String,
    name: String,
    reads: ApiClient,
    relay: String,
}

impl Machine {
    /// The local Orbix, as `relay_id` names it in the fleet.
    pub(crate) fn open(id: String, name: String, relay: String) -> Self {
        Self {
            id,
            name,
            reads: ApiClient::local(),
            relay,
        }
    }

    pub(crate) fn name(&self) -> &str {
        &self.name
    }

    fn list<T: serde::de::DeserializeOwned>(
        &self,
        request: Request,
        field: &str,
    ) -> Result<Vec<T>, RelayError> {
        let value = self
            .reads
            .request_value_with_timeout(&request, REQUEST_TIMEOUT)
            .map_err(|err| RelayError::new("server_unreachable", err.to_string()))?;
        if let Some(error) = value.get("error") {
            return Err(RelayError::new(
                error["code"].as_str().unwrap_or("error"),
                error["message"]
                    .as_str()
                    .unwrap_or("the Orbix server refused the request"),
            ));
        }
        let items = value["result"][field].as_array().cloned().ok_or_else(|| {
            RelayError::new(
                "server_unreachable",
                format!("the Orbix server answered no {field}"),
            )
        })?;
        items
            .into_iter()
            .map(|item| {
                serde_json::from_value(item).map_err(|err| {
                    RelayError::new(
                        "server_unreachable",
                        format!("unexpected {field} entry: {err}"),
                    )
                })
            })
            .collect()
    }

    /// The machine as it is now: every workspace and agent, with what each
    /// blocked agent is asking. `online` is false when Orbix did not answer.
    pub(crate) fn snapshot(&self, now_ms: u64) -> MachineState {
        let mut machine = MachineState {
            id: self.id.clone(),
            name: self.name.clone(),
            online: true,
            error: None,
            workspaces: Vec::new(),
            agents: Vec::new(),
            runs: Vec::new(),
        };
        let agents: Vec<AgentInfo> = match self.list(
            Request {
                id: "relay:agent.list".into(),
                method: Method::AgentList(EmptyParams::default()),
            },
            "agents",
        ) {
            Ok(agents) => agents,
            Err(error) => {
                machine.online = false;
                machine.error = Some(error.message);
                return machine;
            }
        };
        let workspaces: Vec<WorkspaceInfo> = match self.list(
            Request {
                id: "relay:workspace.list".into(),
                method: Method::WorkspaceList(EmptyParams::default()),
            },
            "workspaces",
        ) {
            Ok(workspaces) => workspaces,
            Err(error) => {
                machine.online = false;
                machine.error = Some(error.message);
                return machine;
            }
        };
        let approvals: Vec<ApprovalInfo> = self
            .list(
                Request {
                    id: "relay:approvals.list".into(),
                    method: Method::ApprovalsList(ApprovalsListParams::default()),
                },
                "approvals",
            )
            .unwrap_or_default();
        machine.workspaces = workspaces
            .into_iter()
            .map(|workspace| WorkspaceView {
                id: workspace.workspace_id,
                label: workspace.label,
                agent_status: workspace.agent_status,
                tab_count: workspace.tab_count,
                pane_count: workspace.pane_count,
            })
            .collect();
        let blocked: std::collections::HashMap<String, ApprovalInfo> = approvals
            .into_iter()
            .map(|approval| (approval.pane_id.clone(), approval))
            .collect();
        let blocked_count = agents
            .iter()
            .filter(|agent| {
                agent.agent_status == AgentStatus::Blocked && blocked.contains_key(&agent.pane_id)
            })
            .count();
        let excerpt_bytes = excerpt_cap(blocked_count);
        machine.agents = agents
            .into_iter()
            .map(|agent| {
                let blocked = (agent.agent_status == AgentStatus::Blocked)
                    .then(|| blocked.get(&agent.pane_id))
                    .flatten()
                    .map(|approval| BlockedView {
                        class: approval.class.clone(),
                        excerpt: cap(&approval.excerpt, excerpt_bytes),
                        // The start time is bucketed so the snapshot changes
                        // when an agent's state does, not every second it
                        // stays blocked (the socket API reports a growing age).
                        since_ms: approval
                            .blocked_for_ms
                            .map(|for_ms| bucket(now_ms.saturating_sub(for_ms))),
                        reason: approval.blocked_reason,
                        reset_at: approval.reset_at.clone(),
                        answer_keys: approval.answer_keys.clone(),
                        options: approval.options.clone().unwrap_or_default(),
                    });
                AgentView {
                    pane_id: agent.pane_id,
                    name: agent.name,
                    kind: agent.agent,
                    model: agent.model,
                    team: agent.team,
                    workspace_id: agent.workspace_id,
                    tab_id: agent.tab_id,
                    cwd: agent.cwd,
                    status: agent.agent_status,
                    blocked,
                }
            })
            .collect();
        machine.agents.sort_by(|left, right| {
            status_rank(left.status)
                .cmp(&status_rank(right.status))
                .then_with(|| left.pane_id.cmp(&right.pane_id))
        });
        machine.runs = self
            .list::<RunView>(
                Request {
                    id: "relay:orchestrate.list".into(),
                    method: Method::OrchestrateList(EmptyParams::default()),
                },
                "runs",
            )
            .unwrap_or_default()
            .into_iter()
            .enumerate()
            .filter(|(index, run)| run.status == "running" || *index < MAX_FINISHED_RUNS)
            .map(|(_, run)| run)
            .collect();
        machine
    }

    /// Runs one allow-listed action as the `relay` actor. `Ok` is the socket
    /// API's `result`; `Err` is its error envelope, or `server_unreachable`.
    pub(crate) fn execute(
        &self,
        command_id: &str,
        origin: &Origin,
        action: &Action,
    ) -> Result<serde_json::Value, RelayError> {
        let method = match action {
            Action::ApprovalsAnswer {
                target,
                answer,
                option,
                class,
            } => Method::ApprovalsAnswer(ApprovalsAnswerParams {
                target: target.clone(),
                answer: *answer,
                keys: None,
                class: class.clone(),
                option: option.clone(),
            }),
            Action::AgentInterrupt { target } => Method::AgentInterrupt(AgentTarget {
                target: target.clone(),
            }),
        };
        let client = ApiClient::local().with_context(RequestContext {
            caller_relay: Some(self.relay.clone()),
            caller_relay_device: Some(origin.device.clone()),
            ..Default::default()
        });
        let value = client
            .request_value_with_timeout(
                &Request {
                    id: format!("relay:{command_id}"),
                    method,
                },
                REQUEST_TIMEOUT,
            )
            .map_err(|err| RelayError::new("server_unreachable", err.to_string()))?;
        if let Some(error) = value.get("error") {
            return Err(RelayError::new(
                error["code"].as_str().unwrap_or("error"),
                error["message"]
                    .as_str()
                    .unwrap_or("the Orbix server refused the request"),
            ));
        }
        Ok(value["result"].clone())
    }
}

/// `ms` rounded down to [`AGE_BUCKET_MS`].
fn bucket(ms: u64) -> u64 {
    ms / AGE_BUCKET_MS * AGE_BUCKET_MS
}

/// The most excerpt bytes each of `blocked` blocked agents of one snapshot
/// carries: the whole excerpt while they are few enough to afford it within
/// [`MAX_EXCERPT_TOTAL_BYTES`], else an equal share of that budget, never less
/// than [`MIN_EXCERPT_BYTES`].
pub(crate) fn excerpt_cap(blocked: usize) -> usize {
    if blocked == 0 {
        return MAX_EXCERPT_BYTES;
    }
    (MAX_EXCERPT_TOTAL_BYTES / blocked).clamp(MIN_EXCERPT_BYTES, MAX_EXCERPT_BYTES)
}

/// Cut to `max` bytes on a character boundary; an excerpt stays readable.
fn cap(text: &str, max: usize) -> String {
    if text.len() <= max {
        return text.to_owned();
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

fn status_rank(status: AgentStatus) -> u8 {
    match status {
        AgentStatus::Blocked => 0,
        AgentStatus::Working => 1,
        AgentStatus::Idle => 2,
        AgentStatus::Done => 3,
        AgentStatus::Unknown => 4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn blocked_agents_share_one_excerpt_budget() {
        assert_eq!(excerpt_cap(0), MAX_EXCERPT_BYTES);
        assert_eq!(excerpt_cap(1), MAX_EXCERPT_BYTES);
        // 256 KiB shared: the full excerpt up to 32 blocked agents.
        assert_eq!(excerpt_cap(32), MAX_EXCERPT_BYTES);
        assert_eq!(excerpt_cap(64), MAX_EXCERPT_BYTES / 2);
        assert_eq!(excerpt_cap(256), 1024);
        // Never under the floor, however many are blocked.
        assert_eq!(excerpt_cap(5_000), MIN_EXCERPT_BYTES);
        // A snapshot of 300 blocked agents keeps its excerpts well under the
        // relay's body bound for a state push, base64 included.
        assert!(300 * excerpt_cap(300) * 4 / 3 < crate::relay::http::MAX_STATE_BODY_BYTES);
    }

    #[test]
    fn excerpts_are_capped_on_a_character_boundary() {
        assert_eq!(cap("abc", 8), "abc");
        assert_eq!(cap("abcdef", 3), "abc");
        let wide = "é".repeat(10);
        assert_eq!(cap(&wide, 5), "éé");
        assert_eq!(bucket(0), 0);
        assert_eq!(bucket(9_999), 0);
        assert_eq!(bucket(10_000), 10_000);
        assert_eq!(bucket(123_456), 120_000);
        assert!(status_rank(AgentStatus::Blocked) < status_rank(AgentStatus::Working));
    }
}
