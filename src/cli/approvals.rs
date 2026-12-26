//! `orbix approvals list`: every agent blocked on an approval or question dialog, in one place.

use std::io::Write;

use clap::{ArgMatches, Command};
use serde::Serialize;
use serde_json::json;

use crate::api::schema::{
    AgentInfo, AgentReadParams, AgentStatus, EmptyParams, Method, ReadFormat, ReadSource, Request,
    ResponseResult, SuccessResponse,
};
use crate::cli::projection::cli_projection;
use crate::cli::projection::{self, boolean, optional_text, Field, ParseError};

/// Lines of the blocking dialog kept per agent.
const EXCERPT_LINES: usize = 12;
const LIST_ID: &str = "cli:approvals:list";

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

enum Operation {
    List(Filters),
}

fn leaf(name: &'static str, arguments: Vec<clap::Arg>, about: &'static str) -> Command {
    projection::command(name, arguments).about(about)
}

pub(crate) fn command() -> Command {
    Command::new("approvals")
        .about("List every agent blocked on an approval or question dialog")
        .subcommand_required(true)
        .subcommand(leaf(
            "list",
            FiltersProjection::arguments(),
            "List every blocked agent with an excerpt of its dialog",
        ))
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
    let Operation::List(filters) = operation;
    let approvals = match blocked_agents(LIST_ID, &filters)? {
        Ok(approvals) => approvals,
        Err(error) => return super::print_response(&error),
    };
    print_approvals(LIST_ID, &filters, approvals)
}

fn from_matches(matches: &ArgMatches) -> Result<Operation, ParseError> {
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing approvals command".into()));
    };
    Ok(match name {
        "list" => Operation::List(FiltersProjection::from_matches(matches)?),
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
    fn approvals_list_takes_filters() {
        let Operation::List(filters) =
            parse(&["list", "--workspace", "w2", "--team", "backend", "--json"]).unwrap();
        assert_eq!(filters.workspace.as_deref(), Some("w2"));
        assert_eq!(filters.team.as_deref(), Some("backend"));
        assert!(filters.json);
        for values in [vec!["list", "extra"], vec!["rerun"]] {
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
