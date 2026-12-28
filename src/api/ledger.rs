//! `ledger.add|list|summary`: answered by the api server, which owns
//! `ledger.jsonl`. `add` records one manual entry and, when it pushes a budget
//! past its limit, stops that budget's panes the way `orchestrate stop` does.

use std::path::{Path, PathBuf};

use crate::api::agent_spawn::{dispatch, encode_error, encode_success};
use crate::api::schema::{
    AgentTarget, ErrorBody, LedgerAddParams, LedgerListParams, LedgerSummaryParams, Method,
    PaneTarget, ResponseResult,
};
use crate::api::ApiRequestSender;
use crate::ledger::{self, budget, Draft, Source};
use crate::security::Security;

fn ledger_path(security: &Security) -> PathBuf {
    security
        .ledger()
        .path()
        .map(Path::to_path_buf)
        .unwrap_or_else(|| crate::config::state_dir().join(ledger::LEDGER_FILE_NAME))
}

fn read(security: &Security) -> Result<Vec<ledger::Entry>, String> {
    ledger::read(&ledger_path(security)).map_err(|err| format!("could not read the ledger: {err}"))
}

pub(crate) fn add(
    request_id: String,
    params: LedgerAddParams,
    security: &Security,
    api_tx: &ApiRequestSender,
) -> String {
    if params.cost.is_negative() {
        return encode_error(&request_id, "invalid_cost", "cost must not be negative");
    }
    // A pane names the agent that spent it.
    let agent = params.pane_id.as_deref().and_then(|pane| {
        match dispatch(
            &request_id,
            "agent",
            Method::AgentGet(AgentTarget {
                target: pane.to_owned(),
            }),
            api_tx,
        ) {
            Ok(ResponseResult::AgentInfo { agent }) => Some((agent.agent, agent.model)),
            _ => None,
        }
    });
    let mut draft = Draft {
        source: Source::Manual,
        pane_id: params.pane_id.clone(),
        agent: agent.as_ref().and_then(|(agent, _)| agent.clone()),
        kind: agent.as_ref().and_then(|(agent, _)| agent.clone()),
        model: params
            .model
            .or_else(|| agent.as_ref().and_then(|(_, model)| model.clone())),
        task: params.task.clone(),
        cost: params.cost,
        tokens_in: params.tokens_in.unwrap_or_default(),
        tokens_out: params.tokens_out.unwrap_or_default(),
        session: None,
        session_cost: None,
        note: params.note,
    };
    if draft.kind.is_none() {
        draft.kind = params.kind;
    }
    let Some(recorded) = security.record_cost(draft) else {
        return encode_error(
            &request_id,
            "ledger_unavailable",
            "the cost ledger could not be written",
        );
    };
    budget::stop(&recorded.breaches, |pane_id, terminal_id| {
        close_if_still_owned(&request_id, pane_id, terminal_id, api_tx);
    });
    encode_success(
        request_id,
        ResponseResult::LedgerAdded {
            entry: recorded.entry,
        },
    )
}

/// Closes `pane_id` only while it still shows `terminal_id`: a missing or
/// reused pane is not the budget's anymore.
pub(crate) fn close_if_still_owned(
    request_id: &str,
    pane_id: &str,
    terminal_id: &str,
    api_tx: &ApiRequestSender,
) {
    let shown = dispatch(
        request_id,
        "pane",
        Method::PaneGet(PaneTarget {
            pane_id: pane_id.to_owned(),
        }),
        api_tx,
    );
    if let Ok(ResponseResult::PaneInfo { pane }) = shown {
        if pane.terminal_id == terminal_id {
            let _ = dispatch(
                request_id,
                "close",
                Method::PaneClose(PaneTarget {
                    pane_id: pane_id.to_owned(),
                }),
                api_tx,
            );
        }
    }
}

fn since_ms(since: Option<&str>) -> Result<Option<u64>, ErrorBody> {
    since
        .map(|since| {
            crate::api::schema::parse_since(since).map_err(|message| ErrorBody {
                code: "invalid_since".into(),
                message,
                candidates: Vec::new(),
                isolation: None,
            })
        })
        .transpose()
}

pub(crate) fn list(request_id: String, params: LedgerListParams, security: &Security) -> String {
    let since = match since_ms(params.since.as_deref()) {
        Ok(since) => since,
        Err(error) => return encode_error(&request_id, &error.code, error.message),
    };
    let entries = match read(security) {
        Ok(entries) => entries,
        Err(message) => return encode_error(&request_id, "ledger_unreadable", message),
    };
    let entries: Vec<ledger::Entry> = entries
        .into_iter()
        .filter(|entry| since.is_none_or(|since| entry.body.ts >= since))
        .filter(|entry| {
            params
                .task
                .as_deref()
                .is_none_or(|task| entry.body.task.as_deref() == Some(task))
        })
        .filter(|entry| {
            params
                .pane_id
                .as_deref()
                .is_none_or(|pane| entry.body.pane_id.as_deref() == Some(pane))
        })
        .filter(|entry| {
            params
                .kind
                .as_deref()
                .is_none_or(|kind| entry.body.kind.as_deref() == Some(kind))
        })
        .filter(|entry| {
            params
                .model
                .as_deref()
                .is_none_or(|model| entry.body.model.as_deref() == Some(model))
        })
        .collect();
    encode_success(request_id, ResponseResult::LedgerList { entries })
}

pub(crate) fn summary(
    request_id: String,
    params: LedgerSummaryParams,
    security: &Security,
) -> String {
    let since = match since_ms(params.since.as_deref()) {
        Ok(since) => since,
        Err(error) => return encode_error(&request_id, &error.code, error.message),
    };
    let entries = match read(security) {
        Ok(entries) => entries,
        Err(message) => return encode_error(&request_id, "ledger_unreadable", message),
    };
    let summary = crate::api::schema::summarize(&entries, params.by, since);
    encode_success(request_id, ResponseResult::LedgerSummary { summary })
}

#[cfg(test)]
mod tests {
    #[test]
    fn summarize_is_reachable_through_the_schema_module() {
        let entries = Vec::new();
        let summary =
            crate::api::schema::summarize(&entries, crate::api::schema::LedgerGroupBy::Pane, None);
        assert_eq!(summary.total.entries, 0);
        assert_eq!(summary.groups.len(), 0);
    }
}
