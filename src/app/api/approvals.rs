//! `approvals.list` and `approvals.answer`: the server side of the inbox. The
//! list carries each blocked agent's dialog excerpt and the class the catalog
//! read from it; the answer re-checks the agent and the dialog, then sends the
//! keys. [`App::auto_answer_approval`] applies `[approvals]` when an agent
//! becomes blocked and journals the rule that answered it.

use crate::api::schema::{
    AgentInfo, AgentStatus, ApprovalAnswerKeys, ApprovalInfo, ApprovalsAnswer,
    ApprovalsAnswerParams, ApprovalsListParams, ReadFormat, ReadSource, ResponseResult,
};
use crate::approvals::{answer_keys, auto_answers, classify, evaluate, excerpt, Verdict};
use crate::layout::PaneId;
use crate::redact::sha256_hex;
use crate::security::audit::{Actor, Outcome};
use std::time::Instant;

use super::super::App;
use super::responses::{encode_error, encode_error_body, encode_success};

/// The journal method of an answer the policy gave without a request.
pub(crate) const AUTO_ANSWER_JOURNAL_METHOD: &str = "approvals.auto_answer";

/// The detection snapshot text a dialog is classified from.
fn dialog_text(runtime: &crate::terminal::TerminalRuntime) -> String {
    crate::app::api_helpers::read_terminal_snapshot(
        runtime,
        ReadSource::Detection,
        ReadFormat::Text,
        None,
    )
    .text
}

impl App {
    pub(super) fn handle_approvals_list(
        &mut self,
        id: String,
        params: ApprovalsListParams,
    ) -> String {
        encode_success(
            id,
            ResponseResult::ApprovalsList {
                approvals: self.approval_infos(params.workspace.as_deref(), params.team.as_deref()),
            },
        )
    }

    /// Every blocked agent that matches the filters with its dialog, the
    /// longest-blocked first.
    pub(crate) fn approval_infos(
        &self,
        workspace: Option<&str>,
        team: Option<&str>,
    ) -> Vec<ApprovalInfo> {
        let now_ms = crate::security::system_unix_ms();
        let mut blocked: Vec<AgentInfo> = self
            .collect_agent_infos()
            .into_iter()
            .filter(|agent| agent.agent_status == AgentStatus::Blocked)
            .filter(|agent| workspace.is_none_or(|workspace| agent.workspace_id == workspace))
            .filter(|agent| team.is_none_or(|team| agent.team.as_deref() == Some(team)))
            .collect();
        blocked.sort_by(|left, right| {
            let since = |agent: &AgentInfo| {
                self.state
                    .approvals
                    .get(&agent.terminal_id)
                    .map_or(u64::MAX, |episode| episode.since_ms)
            };
            since(left)
                .cmp(&since(right))
                .then_with(|| left.pane_id.cmp(&right.pane_id))
        });
        blocked
            .into_iter()
            .map(|agent| {
                // A structured driver asked over its protocol: the request is
                // the dialog, with the options the agent offered.
                let permission = self
                    .state
                    .terminals
                    .get(agent.terminal_id.as_str())
                    .and_then(|terminal| {
                        terminal
                            .driver
                            .as_ref()
                            .and_then(|driver| driver.permission.clone())
                    });
                let (dialog, class, options) = match &permission {
                    Some(permission) => (
                        permission.summary.clone(),
                        None,
                        Some(permission.options.clone()),
                    ),
                    None => {
                        let text = self
                            .parse_current_public_pane_id(&agent.pane_id)
                            .and_then(|(ws_idx, pane_id)| self.lookup_runtime(ws_idx, pane_id))
                            .map(|(runtime, _)| dialog_text(runtime))
                            .unwrap_or_default();
                        let dialog = excerpt(&text);
                        (
                            dialog.clone(),
                            classify(agent.agent.as_deref(), &dialog).map(|class| class.id),
                            None,
                        )
                    }
                };
                ApprovalInfo {
                    blocked_reason: agent.blocked_reason,
                    reset_at: agent.reset_at,
                    blocked_for_ms: self
                        .state
                        .approvals
                        .get(&agent.terminal_id)
                        .map(|episode| now_ms.saturating_sub(episode.since_ms)),
                    answer_keys: if permission.is_some() {
                        None
                    } else {
                        answer_keys(agent.agent.as_deref()).map(|keys| ApprovalAnswerKeys {
                            yes: keys.yes.iter().map(|key| (*key).to_owned()).collect(),
                            no: keys.no.iter().map(|key| (*key).to_owned()).collect(),
                        })
                    },
                    class,
                    excerpt: dialog,
                    pane_id: agent.pane_id,
                    name: agent.name,
                    kind: agent.agent,
                    model: agent.model,
                    team: agent.team,
                    workspace_id: agent.workspace_id,
                    cwd: agent.cwd,
                    options,
                }
            })
            .collect()
    }

    pub(super) fn handle_approvals_answer(
        &mut self,
        id: String,
        params: ApprovalsAnswerParams,
    ) -> String {
        let stated = [
            ("answer", params.answer.is_some()),
            ("keys", params.keys.is_some()),
            ("option", params.option.is_some()),
        ];
        if stated.iter().filter(|(_, given)| *given).count() != 1 {
            return encode_error(
                id,
                "invalid_request",
                "approvals.answer takes exactly one of answer, keys, or option",
            );
        }
        let explicit_keys = match (&params.answer, &params.keys) {
            (_, Some(keys)) if keys.is_empty() => {
                return encode_error(id, "invalid_request", "keys must name at least one key")
            }
            (_, Some(keys)) => Some(keys.clone()),
            (Some(_), None) => None,
            (None, None) => None,
        };
        let resolved = match self.resolve_agent_target(&params.target) {
            Ok(resolved) => resolved,
            Err(err) => return encode_error_body(id, self.agent_target_error_body(err)),
        };
        let agent = match self.agent_info(resolved.ws_idx, resolved.pane_id) {
            Some(agent) => agent,
            None => {
                return encode_error(
                    id,
                    "agent_not_found",
                    format!("agent pane {} not found", params.target),
                )
            }
        };
        if agent.agent_status != AgentStatus::Blocked {
            return encode_error(
                id,
                "agent_not_blocked",
                format!("agent {} is not blocked", params.target),
            );
        }
        let kind = agent.agent.as_deref();
        if let Some(permission) = self
            .state
            .terminals
            .get(agent.terminal_id.as_str())
            .and_then(|terminal| {
                terminal
                    .driver
                    .as_ref()
                    .and_then(|driver| driver.permission.clone())
            })
        {
            let target = self
                .public_pane_id(resolved.ws_idx, resolved.pane_id)
                .unwrap_or(params.target.clone());
            return self.answer_driver_permission(
                id,
                params,
                permission,
                agent.terminal_id.to_string(),
                target,
            );
        }
        if params.option.is_some() {
            return encode_error(
                id,
                "invalid_request",
                "option answers a structured driver's permission request; this agent has none",
            );
        }
        let keys = match (params.answer, explicit_keys) {
            (Some(answer), _) => {
                let Some(known) = answer_keys(kind) else {
                    return encode_error(
                        id,
                        "approval_answer_unsupported",
                        format!(
                            "{} dialogs have no known {} key; pass keys from the dialog instead",
                            kind.unwrap_or("unknown"),
                            answer_label(answer)
                        ),
                    );
                };
                let keys = match answer {
                    ApprovalsAnswer::Yes => known.yes,
                    ApprovalsAnswer::No => known.no,
                };
                if keys.is_empty() {
                    return encode_error(
                        id,
                        "approval_answer_unsupported",
                        format!(
                            "{} dialogs have no known {} key; pass keys from the dialog instead",
                            kind.unwrap_or("unknown"),
                            answer_label(answer)
                        ),
                    );
                }
                keys.iter().map(|key| (*key).to_owned()).collect()
            }
            (None, Some(keys)) => keys,
            (None, None) => {
                return encode_error(id, "invalid_request", "approvals.answer needs keys")
            }
        };
        if let Some(expected) = params.class.as_deref() {
            let actual = self
                .lookup_runtime(resolved.ws_idx, resolved.pane_id)
                .map(|(runtime, _)| dialog_text(runtime))
                .and_then(|text| classify(kind, &excerpt(&text)));
            if actual.as_ref().map(|class| class.id.as_str()) != Some(expected) {
                return encode_error(
                    id,
                    "approval_dialog_changed",
                    format!(
                        "the dialog of {} is no longer a {expected} approval; refresh the list",
                        params.target
                    ),
                );
            }
        }
        if let Err(error) =
            self.send_keys_to_pane(resolved.ws_idx, resolved.pane_id, &params.target, &keys)
        {
            return encode_error(id, &error.code, error.message);
        }
        encode_success(
            id,
            ResponseResult::ApprovalAnswered {
                target: self
                    .public_pane_id(resolved.ws_idx, resolved.pane_id)
                    .unwrap_or(params.target),
                keys,
                class: params.class,
                option: None,
            },
        )
    }

    /// Answers a structured driver's permission request: `--option` names one
    /// of the agent's options, `--yes` and `--no` pick its allow or reject
    /// option, and keys are refused since there is no dialog to type into.
    fn answer_driver_permission(
        &self,
        id: String,
        params: ApprovalsAnswerParams,
        permission: crate::terminal::DriverPermission,
        terminal_id: String,
        target: String,
    ) -> String {
        if params.class.is_some() {
            return encode_error(
                id,
                "approval_answer_unsupported",
                "a structured permission request has no dialog class; answer it with --option, --yes, or --no",
            );
        }
        if params.keys.is_some() {
            return encode_error(
                id,
                "approval_answer_unsupported",
                "a structured permission request is answered with --option, --yes, or --no, not with keys",
            );
        }
        let option_id = params.option.clone().or_else(|| {
            let wanted: &[&str] = match params.answer {
                Some(ApprovalsAnswer::Yes) => &["allow_once", "allow_always"],
                Some(ApprovalsAnswer::No) => &["reject_once", "reject_always"],
                None => return None,
            };
            permission
                .options
                .iter()
                .find(|option| {
                    option
                        .kind
                        .as_deref()
                        .is_some_and(|kind| wanted.contains(&kind))
                })
                .map(|option| option.id.clone())
        });
        let Some(option_id) = option_id else {
            return encode_error(
                id,
                "approval_answer_unsupported",
                "the request offers no option of that kind; pick one with --option",
            );
        };
        let Some(option) = permission
            .options
            .iter()
            .find(|option| option.id == option_id)
        else {
            return encode_error(
                id,
                "invalid_request",
                format!("unknown option {option_id:?}; approvals list names the options"),
            );
        };
        if let Err(message) = self.driver_hub.send(
            &terminal_id,
            &crate::driver::control::ServerMessage::Permission {
                request_id: permission.request_id,
                option_id: option.id.clone(),
            },
        ) {
            return encode_error(id, "approval_answer_failed", message);
        }
        encode_success(
            id,
            ResponseResult::ApprovalAnswered {
                target,
                keys: Vec::new(),
                class: None,
                option: Some(option.label.clone()),
            },
        )
    }

    /// Applies `[approvals]` to an agent that just became blocked. Nothing
    /// happens unless `auto_answer` is on, the catalog classifies the dialog
    /// with confidence, the policy gives a verdict with keys, and the dialog
    /// was not already answered in this blocked stretch. A dialog answered
    /// once is not answered again while the agent stays blocked.
    pub(crate) fn auto_answer_approval(&mut self, ws_idx: usize, pane_id: PaneId) {
        if !self.state.approvals_policy.auto_answer {
            return;
        }
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|ws| ws.terminal_id(pane_id))
            .map(|id| id.to_string())
        else {
            return;
        };
        let Some(agent) = self.agent_info(ws_idx, pane_id) else {
            return;
        };
        let Some((runtime, _)) = self.lookup_runtime(ws_idx, pane_id) else {
            return;
        };
        let text = dialog_text(runtime);
        let digest = sha256_hex(text.as_bytes());
        // A dialog is read twice, a recheck apart, before anything is decided: one
        // that is still rendering, or that redraws a spinner or a timer, never
        // reads the same twice in a row and is left to the human.
        if !self
            .state
            .approvals
            .read_stable_digest(&terminal_id, digest.clone(), Instant::now())
        {
            return;
        }
        // The screen was evaluated in this episode already: nothing changed.
        if self.state.approvals.evaluated(&terminal_id, &digest) {
            return;
        }
        self.state
            .approvals
            .mark_evaluated(&terminal_id, digest.clone());
        let already_answered = self.state.approvals.auto_answered(&terminal_id, &digest);
        let kind = agent.agent.as_deref();
        let Some(class) = classify(kind, &excerpt(&text)) else {
            return;
        };
        let verdict = evaluate(&self.state.approvals_policy, kind, Some(&class));
        let capped = self.state.approvals.answer_cap_reached(&terminal_id);
        if already_answered || capped || !auto_answers(&self.state.approvals_policy, &verdict) {
            return;
        }
        let answer = match verdict {
            Verdict::Allow { .. } => ApprovalsAnswer::Yes,
            Verdict::Deny { .. } => ApprovalsAnswer::No,
            Verdict::Ask => return,
        };
        let Some(known) = answer_keys(kind) else {
            return;
        };
        let keys: Vec<String> = match answer {
            ApprovalsAnswer::Yes => known.yes,
            ApprovalsAnswer::No => known.no,
        }
        .iter()
        .map(|key| (*key).to_owned())
        .collect();
        if keys.is_empty() {
            return;
        }
        let target = self.public_pane_id(ws_idx, pane_id).unwrap_or_default();
        let record = serde_json::json!({
            "target": target,
            "kind": kind.unwrap_or("unknown"),
            "class": class.id,
            "rule": verdict.rule().unwrap_or_default(),
            "answer": answer_label(answer),
            "keys": keys,
            "text": excerpt(&text),
        });
        if self
            .send_keys_to_pane(ws_idx, pane_id, &target, &keys)
            .is_err()
        {
            return;
        }
        self.state
            .approvals
            .mark_auto_answered(&terminal_id, digest);
        self.state.approvals.mark_answered(&terminal_id);
        self.security.audit().append(
            Actor::User,
            AUTO_ANSWER_JOURNAL_METHOD,
            crate::redact::redact_value("", &record),
            Outcome::Ok,
            None,
        );
    }
}

fn answer_label(answer: ApprovalsAnswer) -> &'static str {
    match answer {
        ApprovalsAnswer::Yes => "yes",
        ApprovalsAnswer::No => "no",
    }
}
