//! `orbix approvals list|wait|answer`: every agent blocked on an approval or question
//! dialog, answered from one place by composing the agent API in-process.

use std::io::Write;
use std::time::{Duration, Instant};

use clap::{ArgGroup, ArgMatches, Command};
use serde::Serialize;
use serde_json::json;

use crate::api::schema::{
    AgentInfo, AgentReadParams, AgentSendKeysParams, AgentStatus, AgentTarget, EmptyParams, Method,
    ReadFormat, ReadSource, Request, ResponseResult, SuccessResponse,
};
use crate::cli::agent::bindings::timeout;
use crate::cli::projection::cli_projection;
use crate::cli::projection::{self, boolean, optional_text, Field, Input, ParseError};

/// Lines of the blocking dialog kept per agent.
const EXCERPT_LINES: usize = 12;
const WAIT_POLL_INTERVAL: Duration = Duration::from_secs(1);
const WAIT_POLL_INTERVAL_MAX: Duration = Duration::from_secs(5);
const LIST_ID: &str = "cli:approvals:list";
const WAIT_ID: &str = "cli:approvals:wait";
const ANSWER_ID: &str = "cli:approvals:answer";
const ANSWER_NEEDS_INPUT: &str = "orbix approvals answer: pass --keys (for example --keys y or --keys 1,enter) or --text; detection reports that an agent is blocked, not which key approves it";

pub(crate) struct Filters {
    pub(crate) workspace: Option<String>,
    pub(crate) team: Option<String>,
    pub(crate) json: bool,
}

fn workspace() -> Field<Option<String>> {
    Field::new(None).input(
        optional_text("workspace", "ID").configure(|arg| arg.help("Only agents in this workspace")),
    )
}

fn team() -> Field<Option<String>> {
    Field::new(None).input(
        optional_text("team", "TEAM")
            .configure(|arg| arg.help("Only agents tagged with this team")),
    )
}

fn json_flag() -> Field<bool> {
    Field::new(false).input(boolean("json", true))
}

cli_projection! {
    FiltersProjection for Filters {
        workspace => workspace(),
        team => team(),
        json => json_flag(),
    }
}

pub(crate) struct Wait {
    pub(crate) workspace: Option<String>,
    pub(crate) team: Option<String>,
    pub(crate) json: bool,
    pub(crate) timeout_ms: Option<u64>,
}

cli_projection! {
    WaitProjection for Wait {
        workspace => workspace(),
        team => team(),
        json => json_flag(),
        timeout_ms => Field::new(None).input(timeout().help("Give up after this many milliseconds")),
    }
}

pub(crate) struct Answer {
    pub(crate) target: Option<String>,
    pub(crate) all: bool,
    pub(crate) keys: Vec<String>,
    pub(crate) text: Option<String>,
    pub(crate) workspace: Option<String>,
    pub(crate) team: Option<String>,
}

cli_projection! {
    AnswerProjection for Answer {
        target => Field::new(None).input(Input::positional("target", 0, |slot, value| {
            *slot = Some(value.to_owned());
            Ok(())
        }).value_name("TARGET").configure(|arg| arg.required(false).allow_hyphen_values(false).conflicts_with("all"))),
        all => Field::new(false).input(Input::flag("all", |slot, _| {
            *slot = true;
            Ok(())
        }).help("Answer every blocked agent that matches the filters")),
        keys => Field::new(Vec::new()).input(Input::<Vec<String>>::value("keys", "K1,K2,...", |slot, value| {
            slot.extend(value.split(',').map(str::trim).filter(|key| !key.is_empty()).map(str::to_owned));
            Ok(())
        }).configure(|arg| arg.conflicts_with("text").help("Comma-separated logical keys, as for agent send-keys (for example y, 1,enter, or esc)"))),
        text => Field::new(None).input(optional_text("text", "TEXT").configure(|arg| {
            arg.help("Type this text one key at a time, then press enter")
        })),
        workspace => Field::new(None).input(optional_text("workspace", "ID").configure(|arg| {
            arg.help("Only agents in this workspace, with --all")
        })),
        team => Field::new(None).input(optional_text("team", "TEAM").configure(|arg| {
            arg.help("Only agents tagged with this team, with --all")
        })),
    }
}

enum Operation {
    List(Filters),
    Wait {
        filters: Filters,
        timeout_ms: Option<u64>,
    },
    Answer {
        /// `None` selects every blocked agent (`--all`).
        target: Option<String>,
        keys: Vec<String>,
        filters: Filters,
    },
}

fn leaf(name: &'static str, arguments: Vec<clap::Arg>, about: &'static str) -> Command {
    projection::command(name, arguments).about(about)
}

pub(crate) fn command() -> Command {
    Command::new("approvals")
        .about("See and answer every agent blocked on an approval or question dialog")
        .subcommand_required(true)
        .subcommand(leaf(
            "list",
            FiltersProjection::arguments(),
            "List every blocked agent with an excerpt of its dialog",
        ))
        .subcommand(
            leaf(
                "wait",
                WaitProjection::arguments(),
                "Wait until at least one agent is blocked, then list it",
            )
            .after_help("Polls the agent list at most once a second. Without --timeout, waits indefinitely.")
            .override_usage("orbix approvals wait [--workspace ID] [--team TEAM] [--json] [--timeout MS]"),
        )
        .subcommand(
            leaf(
                "answer",
                AnswerProjection::arguments(),
                "Answer a blocked agent's dialog",
            )
            .override_usage("orbix approvals answer (<TARGET>|--all) (--keys K1,K2,...|--text TEXT) [--workspace ID] [--team TEAM]")
            .group(ArgGroup::new("approvals_target").args(["target", "all"]).required(true))
            .after_help("The target is checked to still be blocked right before anything is sent. Detection reports the blocked state, not which key approves, so there is no default answer: pass --keys in the agent send-keys vocabulary (esc to cancel) or --text. --all sends the same input to every blocked agent that matches --workspace/--team and reports one result per target, like agent broadcast; a failing target does not stop the others."),
        )
}

pub(super) fn run_approvals_command(args: &[String]) -> std::io::Result<i32> {
    let operation =
        match projection::parse(command().bin_name("orbix approvals"), args, from_matches) {
            Ok(operation) => operation,
            Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
            Err(ParseError::Usage(message)) => {
                eprintln!("{message}");
                return Ok(2);
            }
            Err(ParseError::Io(error)) => return Err(error),
        };
    match operation {
        Operation::List(filters) => {
            let approvals = match blocked_agents(LIST_ID, &filters)? {
                Ok(approvals) => approvals,
                Err(error) => return super::print_response(&error),
            };
            print_approvals(LIST_ID, &filters, approvals)
        }
        Operation::Wait {
            filters,
            timeout_ms,
        } => wait_for_approvals(filters, timeout_ms),
        Operation::Answer {
            target,
            keys,
            filters,
        } => match target {
            Some(target) => answer_one(&target, &keys),
            None => answer_all(&keys, &filters),
        },
    }
}

fn from_matches(matches: &ArgMatches) -> Result<Operation, ParseError> {
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing approvals command".into()));
    };
    Ok(match name {
        "list" => Operation::List(FiltersProjection::from_matches(matches)?),
        "wait" => {
            let wait = WaitProjection::from_matches(matches)?;
            Operation::Wait {
                filters: Filters {
                    workspace: wait.workspace,
                    team: wait.team,
                    json: wait.json,
                },
                timeout_ms: wait.timeout_ms,
            }
        }
        "answer" => {
            let answer = AnswerProjection::from_matches(matches)?;
            // Clap waives a `requires` on an arg that conflicts with a present one, and --all
            // conflicts with the target, so the filters are checked here.
            if !answer.all && (answer.workspace.is_some() || answer.team.is_some()) {
                return Err(ParseError::Usage(
                    "orbix approvals answer: --workspace and --team narrow --all; a single target takes neither".into(),
                ));
            }
            let mut keys = answer.keys;
            if let Some(text) = &answer.text {
                // `agent.prompt` refuses blocked agents, so text is typed through send-keys,
                // where a lone space trims away and must be spelled `space`.
                keys.extend(
                    text.chars()
                        .map(|ch| {
                            match ch {
                            ' ' => Ok("space".to_owned()),
                            ch if ch.is_control() => Err(ParseError::Usage(
                                "orbix approvals answer: --text must not contain control characters"
                                    .into(),
                            )),
                            ch => Ok(ch.to_string()),
                        }
                        })
                        .collect::<Result<Vec<_>, _>>()?,
                );
                keys.push("enter".into());
            }
            if keys.is_empty() {
                return Err(ParseError::Usage(ANSWER_NEEDS_INPUT.into()));
            }
            Operation::Answer {
                target: if answer.all { None } else { answer.target },
                keys,
                filters: Filters {
                    workspace: answer.workspace,
                    team: answer.team,
                    json: false,
                },
            }
        }
        other => {
            return Err(ParseError::Usage(format!(
                "unknown approvals command: {other}"
            )))
        }
    })
}

/// One blocked agent and the tail of its detection snapshot.
#[derive(Serialize)]
struct Approval {
    pane_id: String,
    name: Option<String>,
    kind: Option<String>,
    model: Option<String>,
    team: Option<String>,
    workspace_id: String,
    cwd: Option<String>,
    excerpt: String,
}

/// The `agent list` entries that are blocked and match the filters, oldest block first.
/// `Err` carries the server's error envelope.
fn blocked_agents(
    id: &str,
    filters: &Filters,
) -> std::io::Result<Result<Vec<AgentInfo>, serde_json::Value>> {
    let response = super::send_request(&Request {
        id: id.into(),
        method: Method::AgentList(EmptyParams::default()),
    })?;
    if response.get("error").is_some() {
        return Ok(Err(response));
    }
    let Ok(parsed) = serde_json::from_value::<SuccessResponse>(response) else {
        return Err(std::io::Error::other(
            "agent list response was not a success response",
        ));
    };
    let ResponseResult::AgentList { agents } = parsed.result else {
        return Err(std::io::Error::other(
            "agent list response had an unexpected result",
        ));
    };
    let mut blocked: Vec<AgentInfo> = agents
        .into_iter()
        .filter(|agent| agent.agent_status == AgentStatus::Blocked)
        .filter(|agent| {
            filters
                .workspace
                .as_deref()
                .is_none_or(|workspace| agent.workspace_id == workspace)
        })
        .filter(|agent| {
            filters
                .team
                .as_deref()
                .is_none_or(|team| agent.team.as_deref() == Some(team))
        })
        .collect();
    // `state_change_seq` only moves on a state change, so a blocked agent's seq is when it
    // became blocked; without it on every entry the list order stands in.
    if blocked.iter().all(|agent| agent.state_change_seq > 0) {
        blocked.sort_by_key(|agent| agent.state_change_seq);
    }
    Ok(Ok(blocked))
}

/// `Ok(true)` when the target still hosts a blocked agent; `Err` is the server's error.
fn still_blocked(id: &str, target: &str) -> std::io::Result<Result<bool, serde_json::Value>> {
    let response = super::send_request(&Request {
        id: id.into(),
        method: Method::AgentGet(AgentTarget {
            target: target.to_owned(),
        }),
    })?;
    if response.get("error").is_some() {
        return Ok(Err(response));
    }
    Ok(Ok(response["result"]["agent"]["agent_status"] == "blocked"))
}

fn send_keys(
    id: &str,
    target: &str,
    keys: &[String],
) -> std::io::Result<Result<(), serde_json::Value>> {
    let response = super::send_request(&Request {
        id: id.into(),
        method: Method::AgentSendKeys(AgentSendKeysParams {
            target: target.to_owned(),
            keys: keys.to_vec(),
        }),
    })?;
    match response.get("error") {
        Some(_) => Ok(Err(response)),
        None => Ok(Ok(())),
    }
}

/// The last lines of the detection snapshot, trailing whitespace removed.
fn excerpt(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let start = lines.len().saturating_sub(EXCERPT_LINES);
    lines[start..]
        .iter()
        .skip_while(|line| line.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
}

fn approvals_with_excerpts(id: &str, agents: Vec<AgentInfo>) -> std::io::Result<Vec<Approval>> {
    let mut approvals = Vec::with_capacity(agents.len());
    for agent in agents {
        // An agent that left between the list and this read keeps an empty excerpt; the
        // answer's own re-check reports it.
        let excerpt = match dialog_excerpt(id, &agent.pane_id)? {
            Ok(text) => excerpt(&text),
            Err(_) => String::new(),
        };
        approvals.push(Approval {
            pane_id: agent.pane_id,
            name: agent.name,
            kind: agent.agent,
            model: agent.model,
            team: agent.team,
            workspace_id: agent.workspace_id,
            cwd: agent.cwd,
            excerpt,
        });
    }
    Ok(approvals)
}

fn dialog_excerpt(id: &str, target: &str) -> std::io::Result<Result<String, serde_json::Value>> {
    let response = super::send_request(&Request {
        id: id.into(),
        method: Method::AgentRead(AgentReadParams {
            target: target.to_owned(),
            source: ReadSource::Detection,
            lines: None,
            format: ReadFormat::Text,
            strip_ansi: true,
        }),
    })?;
    match response.get("error") {
        Some(_) => Ok(Err(response)),
        None => Ok(Ok(response["result"]["read"]["text"]
            .as_str()
            .unwrap_or_default()
            .to_owned())),
    }
}

fn print_approvals(id: &str, filters: &Filters, agents: Vec<AgentInfo>) -> std::io::Result<i32> {
    let approvals = approvals_with_excerpts(id, agents)?;
    if filters.json {
        let result = json!({
            "type": "approvals",
            "count": approvals.len(),
            "approvals": approvals,
        });
        return super::print_response(&json!({ "id": id, "result": result }));
    }
    let mut out = std::io::stdout().lock();
    if approvals.is_empty() {
        writeln!(out, "no blocked agents")?;
        return Ok(0);
    }
    for (index, approval) in approvals.iter().enumerate() {
        if index > 0 {
            writeln!(out)?;
        }
        // An unnamed agent is known by its pane id alone.
        write!(
            out,
            "{}",
            approval.name.as_deref().unwrap_or(&approval.pane_id)
        )?;
        if approval.name.is_some() {
            write!(out, "  {}", approval.pane_id)?;
        }
        write!(out, "  {}", approval.kind.as_deref().unwrap_or("unknown"))?;
        if let Some(model) = &approval.model {
            write!(out, "  model={model}")?;
        }
        if let Some(team) = &approval.team {
            write!(out, "  team={team}")?;
        }
        write!(out, "  workspace={}", approval.workspace_id)?;
        writeln!(out, "  cwd={}", approval.cwd.as_deref().unwrap_or("-"))?;
        for line in approval.excerpt.lines() {
            writeln!(out, "  {line}")?;
        }
    }
    Ok(0)
}

fn wait_for_approvals(filters: Filters, timeout_ms: Option<u64>) -> std::io::Result<i32> {
    let deadline = timeout_ms.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
    let mut interval = WAIT_POLL_INTERVAL;
    loop {
        match blocked_agents(WAIT_ID, &filters)? {
            Ok(agents) if !agents.is_empty() => return print_approvals(WAIT_ID, &filters, agents),
            Ok(_) => {}
            Err(error) => return super::print_response(&error),
        }
        let remaining = deadline.map(|deadline| deadline.saturating_duration_since(Instant::now()));
        if remaining.is_some_and(|remaining| remaining.is_zero()) {
            return super::print_response(&cli_error(
                WAIT_ID,
                "timeout",
                "timed out waiting for a blocked agent",
            ));
        }
        std::thread::sleep(remaining.unwrap_or(interval).min(interval));
        interval = (interval * 2).min(WAIT_POLL_INTERVAL_MAX);
    }
}

fn answer_one(target: &str, keys: &[String]) -> std::io::Result<i32> {
    match still_blocked(ANSWER_ID, target)? {
        Err(error) => return super::print_response(&error),
        Ok(false) => {
            return super::print_response(&cli_error(
                ANSWER_ID,
                "agent_not_blocked",
                format!("agent {target} is not blocked"),
            ))
        }
        Ok(true) => {}
    }
    match send_keys(ANSWER_ID, target, keys)? {
        Ok(()) => {
            let sent = json!({"to": target, "ok": true});
            super::print_response(&answered(ANSWER_ID, vec![sent]))
        }
        Err(error) => super::print_response(&error),
    }
}

fn answer_all(keys: &[String], filters: &Filters) -> std::io::Result<i32> {
    let agents = match blocked_agents(ANSWER_ID, filters)? {
        Ok(agents) => agents,
        Err(error) => return super::print_response(&error),
    };
    let mut results = Vec::with_capacity(agents.len());
    for agent in agents {
        let target = agent.name.unwrap_or(agent.pane_id);
        let error = match still_blocked(ANSWER_ID, &target)? {
            Err(error) => Some(error["error"].clone()),
            Ok(false) => Some(json!({
                "code": "agent_not_blocked",
                "message": format!("agent {target} is not blocked"),
            })),
            Ok(true) => send_keys(ANSWER_ID, &target, keys)?
                .err()
                .map(|error| error["error"].clone()),
        };
        let mut result = json!({"to": target, "ok": error.is_none()});
        if let Some(error) = error {
            result["error"] = error;
        }
        results.push(result);
    }
    super::print_response(&answered(ANSWER_ID, results))
}

fn answered(id: &str, results: Vec<serde_json::Value>) -> serde_json::Value {
    let count = results.iter().filter(|result| result["ok"] == true).count();
    json!({
        "id": id,
        "result": {
            "type": "approvals_answered",
            "count": count,
            "results": results,
        }
    })
}

fn cli_error(id: &str, code: &str, message: impl Into<String>) -> serde_json::Value {
    json!({
        "id": id,
        "error": { "code": code, "message": message.into() }
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn parse(values: &[&str]) -> Result<Operation, ParseError> {
        projection::parse(command(), &args(values), from_matches)
    }

    #[test]
    fn approvals_list_and_wait_take_filters_and_a_timeout() {
        let Operation::List(filters) =
            parse(&["list", "--workspace", "w2", "--team", "backend", "--json"]).unwrap()
        else {
            panic!("list")
        };
        assert_eq!(filters.workspace.as_deref(), Some("w2"));
        assert_eq!(filters.team.as_deref(), Some("backend"));
        assert!(filters.json);
        let Operation::Wait {
            filters,
            timeout_ms,
        } = parse(&["wait", "--timeout", "1500"]).unwrap()
        else {
            panic!("wait")
        };
        assert!(!filters.json);
        assert_eq!(timeout_ms, Some(1500));
        assert!(matches!(
            parse(&["wait", "--timeout", "later"]),
            Err(ParseError::Clap(error)) if error.exit_code() == 2
        ));
        for values in [vec!["list", "extra"], vec!["wait", "extra"], vec!["rerun"]] {
            assert!(
                matches!(parse(&values), Err(ParseError::Clap(error)) if error.exit_code() == 2),
                "{values:?}"
            );
        }
    }

    #[test]
    fn approvals_answer_requires_explicit_keys_or_text() {
        let Operation::Answer {
            target: Some(target),
            keys,
            filters,
        } = parse(&["answer", "reviewer", "--keys", "y, enter"]).unwrap()
        else {
            panic!("answer")
        };
        assert_eq!(target, "reviewer");
        assert_eq!(keys, ["y", "enter"]);
        assert!(filters.workspace.is_none());
        let Operation::Answer {
            target: None,
            keys,
            filters,
        } = parse(&["answer", "--all", "--text", "Yes +", "--team", "backend"]).unwrap()
        else {
            panic!("answer --all")
        };
        // Text is typed through send-keys: one key per character, then enter.
        assert_eq!(keys, ["Y", "e", "s", "space", "+", "enter"]);
        assert_eq!(filters.team.as_deref(), Some("backend"));
        // No default answer: a missing --keys/--text is a usage error, as is control
        // characters in --text and a batch filter next to a single target; a missing
        // target or --all is Clap's own error.
        for values in [
            vec!["answer", "reviewer"],
            vec!["answer", "--all"],
            vec!["answer", "--all", "--keys", ","],
            vec!["answer", "reviewer", "--text", "two\nlines"],
            vec!["answer", "reviewer", "--team", "backend", "--keys", "y"],
        ] {
            assert!(
                matches!(parse(&values), Err(ParseError::Usage(_))),
                "{values:?}"
            );
        }
        for values in [
            vec!["answer"],
            vec!["answer", "reviewer", "--all", "--keys", "y"],
            vec!["answer", "--keys", "y", "--text", "yes"],
            vec!["answer", "-x", "--keys", "y"],
        ] {
            assert!(
                matches!(parse(&values), Err(ParseError::Clap(error)) if error.exit_code() == 2),
                "{values:?}"
            );
        }
    }

    #[test]
    fn approvals_excerpt_keeps_the_last_trimmed_lines() {
        assert_eq!(excerpt("  a  \n\nb\n\n\n"), "  a\n\nb");
        let long: String = (0..20).map(|n| format!("line {n}\n")).collect();
        assert_eq!(
            excerpt(&long),
            (8..20)
                .map(|n| format!("line {n}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert_eq!(excerpt(""), "");
    }
}
