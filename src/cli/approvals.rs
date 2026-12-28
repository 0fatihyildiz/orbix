//! `orbix approvals list|wait|answer|classes`: every agent blocked on an
//! approval or question dialog, answered from one place. Run without a
//! subcommand on a terminal, `orbix approvals` opens the inbox in the TUI.

use std::io::Write;
use std::time::{Duration, Instant};

use clap::{ArgGroup, ArgMatches, Command};
use serde::Serialize;
use serde_json::json;

use crate::api::schema::{
    ApprovalInfo, ApprovalsAnswer, ApprovalsAnswerParams, ApprovalsListParams, Method, Request,
    ResponseResult, SuccessResponse,
};
use crate::approvals::{answer_keys, catalog_kind, classes};
use crate::cli::agent::bindings::timeout;
use crate::cli::projection::cli_projection;
use crate::cli::projection::{self, boolean, optional_text, Field, Input, ParseError};

const WAIT_POLL_INTERVAL: Duration = Duration::from_secs(1);
const WAIT_POLL_INTERVAL_MAX: Duration = Duration::from_secs(5);
const LIST_ID: &str = "cli:approvals:list";
const WAIT_ID: &str = "cli:approvals:wait";
const ANSWER_ID: &str = "cli:approvals:answer";
const CLASSES_ID: &str = "cli:approvals:classes";
const ANSWER_NEEDS_INPUT: &str = "orbix approvals answer: pass --yes, --no, --keys (for example --keys y or --keys 1,enter) or --text; detection reports that an agent is blocked, not which key approves it";
/// Environment variable that asks the TUI to open the approvals inbox as soon
/// as its first snapshot arrives; set by `orbix approvals` on a terminal.
pub(crate) const STARTUP_OVERLAY_ENV_VAR: &str = "ORBIX_STARTUP_OVERLAY";
pub(crate) const STARTUP_OVERLAY_APPROVALS: &str = "approvals";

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
    pub(crate) yes: bool,
    pub(crate) no: bool,
    pub(crate) option: Option<String>,
    pub(crate) class: Option<String>,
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
        }).configure(|arg| arg.conflicts_with("text").conflicts_with("yes").conflicts_with("no").help("Comma-separated logical keys, as for agent send-keys (for example y, 1,enter, or esc)"))),
        text => Field::new(None).input(optional_text("text", "TEXT").configure(|arg| {
            arg.conflicts_with("yes").conflicts_with("no").help("Type this text one key at a time, then press enter")
        })),
        yes => Field::new(false).input(Input::flag("yes", |slot, _| {
            *slot = true;
            Ok(())
        }).configure(|arg| arg.conflicts_with("no").help("Answer with the agent kind's own \"yes\" key (classes lists them)"))),
        no => Field::new(false).input(Input::flag("no", |slot, _| {
            *slot = true;
            Ok(())
        }).help("Answer with the agent kind's own \"no\" key (classes lists them)")),
        option => Field::new(None).input(optional_text("option", "ID").configure(|arg| {
            arg.conflicts_with("keys").conflicts_with("text").conflicts_with("yes").conflicts_with("no")
                .help("Pick this option of a structured driver's permission request (approvals list names the options)")
        })),
        class => Field::new(None).input(optional_text("class", "CLASS").configure(|arg| {
            arg.help("Only dialogs of this class (approvals classes), and refuse if the dialog changed; with --all, answer every blocked agent of this class")
        })),
        workspace => Field::new(None).input(optional_text("workspace", "ID").configure(|arg| {
            arg.help("Only agents in this workspace, with --all")
        })),
        team => Field::new(None).input(optional_text("team", "TEAM").configure(|arg| {
            arg.help("Only agents tagged with this team, with --all")
        })),
    }
}

pub(crate) struct Classes {
    pub(crate) kind: Option<String>,
    pub(crate) json: bool,
}

cli_projection! {
    ClassesProjection for Classes {
        kind => Field::new(None).input(optional_text("kind", "K").configure(|arg| {
            arg.help("Only the classes of this agent kind, like claude")
        })),
        json => json_flag(),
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
        answer: AnswerInput,
        /// Refuse unless the dialog still has this class.
        class: Option<String>,
        filters: Filters,
    },
    Classes {
        kind: Option<String>,
        json: bool,
    },
}

enum AnswerInput {
    Kind(ApprovalsAnswer),
    Keys(Vec<String>),
    Option(String),
}

fn leaf(name: &'static str, arguments: Vec<clap::Arg>, about: &'static str) -> Command {
    projection::command(name, arguments).about(about)
}

pub(crate) fn command() -> Command {
    Command::new("approvals")
        .about("See and answer every agent blocked on an approval or question dialog")
        .subcommand_required(true)
        .arg_required_else_help(true)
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
            .override_usage("orbix approvals answer (<TARGET>|--all) (--yes|--no|--option ID|--keys K1,K2,...|--text TEXT) [--class CLASS] [--workspace ID] [--team TEAM]")
            .group(ArgGroup::new("approvals_target").args(["target", "all"]).required(true))
            .after_help("The target is checked to still be blocked right before anything is sent. Detection reports the blocked state, not which key approves, so there is no default answer: --yes and --no use the agent kind's own keys (approvals classes lists them) and are refused for a kind without them; otherwise pass --keys in the agent send-keys vocabulary (esc to cancel) or --text. --class answers only a dialog of that class and fails with approval_dialog_changed when the dialog is no longer one. --all sends the same input to every blocked agent that matches --class/--workspace/--team and reports one result per target, like agent broadcast; a failing target does not stop the others."),
        )
        .subcommand(
            leaf(
                "classes",
                ClassesProjection::arguments(),
                "List the dialog classes the approvals policy can match, per agent kind",
            )
            .after_help("A class names what a permission dialog asks for, read from the dialog text with patterns backed by the agent's detection manifest. [approvals.policy.<kind>] allow and deny rules match a class (bash:git) or a family (bash).")
            .override_usage("orbix approvals classes [--kind K] [--json]"),
        )
}

/// `orbix approvals` with no subcommand: the inbox in the TUI when stdin and
/// stdout are a terminal, otherwise the command list.
pub(crate) fn run_inbox_or_group_help() -> std::io::Result<super::CommandOutcome> {
    use std::io::IsTerminal;

    if std::io::stdin().is_terminal() && std::io::stdout().is_terminal() {
        // The client reads and clears this once its first snapshot arrives.
        std::env::set_var(STARTUP_OVERLAY_ENV_VAR, STARTUP_OVERLAY_APPROVALS);
        return Ok(super::CommandOutcome::NotCli);
    }
    eprintln!("{}", projection::group_commands(&command()));
    Ok(super::CommandOutcome::Handled(2))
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
            let approvals = match list_approvals(LIST_ID, &filters, None)? {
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
            answer,
            class,
            filters,
        } => match target {
            Some(target) => answer_one(&target, answer, class.as_deref()),
            None => answer_all(answer, class.as_deref(), &filters),
        },
        Operation::Classes { kind, json } => print_classes(kind.as_deref(), json),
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
        "classes" => {
            let classes = ClassesProjection::from_matches(matches)?;
            if let Some(kind) = classes
                .kind
                .as_deref()
                .filter(|kind| catalog_kind(Some(kind)).is_none())
            {
                return Err(ParseError::Usage(format!(
                    "orbix approvals classes: no dialog classes are known for kind {kind:?}; try {}",
                    known_kinds()
                )));
            }
            Operation::Classes {
                kind: classes.kind,
                json: classes.json,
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
            if !answer.all && answer.target.is_none() {
                return Err(ParseError::Usage(
                    "orbix approvals answer: pass a target or --all".into(),
                ));
            }
            let input = if answer.yes {
                AnswerInput::Kind(ApprovalsAnswer::Yes)
            } else if answer.no {
                AnswerInput::Kind(ApprovalsAnswer::No)
            } else if let Some(option) = answer.option {
                AnswerInput::Option(option)
            } else {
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
                AnswerInput::Keys(keys)
            };
            Operation::Answer {
                target: if answer.all { None } else { answer.target },
                answer: input,
                class: answer.class,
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

fn known_kinds() -> String {
    crate::approvals::classes::CATALOG_KINDS.join(", ")
}

/// `Err` carries the server's error envelope.
fn list_approvals(
    id: &str,
    filters: &Filters,
    class: Option<&str>,
) -> std::io::Result<Result<Vec<ApprovalInfo>, serde_json::Value>> {
    let response = super::send_request(&Request {
        id: id.into(),
        method: Method::ApprovalsList(ApprovalsListParams {
            workspace: filters.workspace.clone(),
            team: filters.team.clone(),
        }),
    })?;
    if response.get("error").is_some() {
        return Ok(Err(response));
    }
    let Ok(parsed) = serde_json::from_value::<SuccessResponse>(response) else {
        return Err(std::io::Error::other(
            "approvals list response was not a success response",
        ));
    };
    let ResponseResult::ApprovalsList { approvals } = parsed.result else {
        return Err(std::io::Error::other(
            "approvals list response had an unexpected result",
        ));
    };
    Ok(Ok(approvals
        .into_iter()
        .filter(|approval| class.is_none_or(|class| approval.class.as_deref() == Some(class)))
        .collect()))
}

fn answer_params(target: &str, answer: &AnswerInput, class: Option<&str>) -> ApprovalsAnswerParams {
    ApprovalsAnswerParams {
        target: target.to_owned(),
        answer: match answer {
            AnswerInput::Kind(answer) => Some(*answer),
            AnswerInput::Keys(_) | AnswerInput::Option(_) => None,
        },
        keys: match answer {
            AnswerInput::Kind(_) | AnswerInput::Option(_) => None,
            AnswerInput::Keys(keys) => Some(keys.clone()),
        },
        class: class.map(str::to_owned),
        option: match answer {
            AnswerInput::Option(option) => Some(option.clone()),
            AnswerInput::Kind(_) | AnswerInput::Keys(_) => None,
        },
    }
}

/// `Err` carries the server's error envelope; `Ok` carries the `approval_answered` result.
fn answer_approval(
    id: &str,
    target: &str,
    answer: &AnswerInput,
    class: Option<&str>,
) -> std::io::Result<Result<serde_json::Value, serde_json::Value>> {
    let response = super::send_request(&Request {
        id: id.into(),
        method: Method::ApprovalsAnswer(answer_params(target, answer, class)),
    })?;
    match response.get("error") {
        Some(_) => Ok(Err(response)),
        None => Ok(Ok(response["result"].clone())),
    }
}

fn print_approvals(
    id: &str,
    filters: &Filters,
    approvals: Vec<ApprovalInfo>,
) -> std::io::Result<i32> {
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
        if let Some(class) = &approval.class {
            write!(out, "  class={class}")?;
        }
        if let Some(model) = &approval.model {
            write!(out, "  model={model}")?;
        }
        if let Some(team) = &approval.team {
            write!(out, "  team={team}")?;
        }
        write!(out, "  workspace={}", approval.workspace_id)?;
        write!(out, "  cwd={}", approval.cwd.as_deref().unwrap_or("-"))?;
        if let Some(blocked_for_ms) = approval.blocked_for_ms {
            write!(
                out,
                "  blocked={}",
                crate::approvals::format_age(blocked_for_ms)
            )?;
        }
        match (
            approval.blocked_reason.as_ref(),
            approval.reset_at.as_deref(),
        ) {
            (Some(reason), Some(reset_at)) => {
                write!(
                    out,
                    "  {} until {reset_at}",
                    serde_json::to_value(reason)
                        .ok()
                        .and_then(|value| value.as_str().map(str::to_owned))
                        .unwrap_or_default()
                )?;
            }
            (Some(reason), None) => write!(out, "  {reason:?}")?,
            (None, _) => {}
        }
        writeln!(out)?;
        for line in approval.excerpt.lines() {
            writeln!(out, "  {line}")?;
        }
        // A structured driver's request is answered by option id.
        if let Some(options) = &approval.options {
            for option in options {
                write!(out, "  {}", option.id)?;
                if option.label != option.id {
                    write!(out, "  {}", option.label)?;
                }
                if let Some(kind) = &option.kind {
                    write!(out, "  [{kind}]")?;
                }
                writeln!(out)?;
            }
        }
    }
    Ok(0)
}

#[derive(Serialize)]
pub(crate) struct KindClasses<'a> {
    kind: &'a str,
    yes: &'a [&'a str],
    no: &'a [&'a str],
    classes: &'a [crate::approvals::classes::ClassInfo],
}

pub(crate) fn kind_classes(kind: Option<&str>) -> Vec<KindClasses<'static>> {
    let kinds: Vec<&'static str> = match catalog_kind(kind) {
        Some(kind) => vec![kind],
        None => crate::approvals::classes::CATALOG_KINDS.to_vec(),
    };
    kinds
        .into_iter()
        .map(|kind| {
            let keys = answer_keys(Some(kind))
                .unwrap_or(crate::approvals::classes::AnswerKeys { yes: &[], no: &[] });
            KindClasses {
                kind,
                yes: keys.yes,
                no: keys.no,
                classes: classes(Some(kind)),
            }
        })
        .collect()
}

fn print_classes(kind: Option<&str>, json: bool) -> std::io::Result<i32> {
    let kinds = kind_classes(kind);
    if json {
        return super::print_response(&json!({
            "id": CLASSES_ID,
            "result": { "type": "approval_classes", "kinds": kinds },
        }));
    }
    let mut out = std::io::stdout().lock();
    for entry in &kinds {
        let no = if entry.no.is_empty() {
            "none".to_owned()
        } else {
            entry.no.join(",")
        };
        writeln!(
            out,
            "{}  yes={}  no={}",
            entry.kind,
            entry.yes.join(","),
            no
        )?;
        for class in entry.classes {
            writeln!(out, "  {}  {}", class.id, class.label)?;
        }
    }
    Ok(0)
}

fn wait_for_approvals(filters: Filters, timeout_ms: Option<u64>) -> std::io::Result<i32> {
    let deadline = timeout_ms.and_then(|ms| Instant::now().checked_add(Duration::from_millis(ms)));
    let mut interval = WAIT_POLL_INTERVAL;
    loop {
        match list_approvals(WAIT_ID, &filters, None)? {
            Ok(approvals) if !approvals.is_empty() => {
                return print_approvals(WAIT_ID, &filters, approvals)
            }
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

fn answer_one(target: &str, answer: AnswerInput, class: Option<&str>) -> std::io::Result<i32> {
    match answer_approval(ANSWER_ID, target, &answer, class)? {
        Ok(result) => {
            let mut sent = json!({"to": target, "ok": true});
            if let Some(option) = result["option"].as_str() {
                sent["option"] = json!(option);
            }
            super::print_response(&answered(ANSWER_ID, vec![sent]))
        }
        Err(error) => super::print_response(&error),
    }
}

fn answer_all(answer: AnswerInput, class: Option<&str>, filters: &Filters) -> std::io::Result<i32> {
    let approvals = match list_approvals(ANSWER_ID, filters, class)? {
        Ok(approvals) => approvals,
        Err(error) => return super::print_response(&error),
    };
    let mut results = Vec::with_capacity(approvals.len());
    for approval in approvals {
        let to = approval.name.unwrap_or_else(|| approval.pane_id.clone());
        let result = match answer_approval(ANSWER_ID, &approval.pane_id, &answer, class)? {
            Ok(answered) => {
                let mut sent = json!({"to": to, "ok": true});
                if let Some(option) = answered["option"].as_str() {
                    sent["option"] = json!(option);
                }
                sent
            }
            Err(error) => json!({"to": to, "ok": false, "error": error["error"].clone()}),
        };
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
            answer: AnswerInput::Keys(keys),
            class,
            filters,
        } = parse(&["answer", "reviewer", "--keys", "y, enter"]).unwrap()
        else {
            panic!("answer")
        };
        assert_eq!(target, "reviewer");
        assert_eq!(keys, ["y", "enter"]);
        assert!(class.is_none());
        assert!(filters.workspace.is_none());
        let Operation::Answer {
            target: None,
            answer: AnswerInput::Keys(keys),
            class,
            filters,
        } = parse(&[
            "answer", "--all", "--text", "Yes +", "--team", "backend", "--class", "edit",
        ])
        .unwrap()
        else {
            panic!("answer --all")
        };
        // Text is typed through send-keys: one key per character, then enter.
        assert_eq!(keys, ["Y", "e", "s", "space", "+", "enter"]);
        assert_eq!(class.as_deref(), Some("edit"));
        assert_eq!(filters.team.as_deref(), Some("backend"));
        // --yes and --no use the kind's own keys; the request carries exactly one input.
        let Operation::Answer { answer, .. } = parse(&["answer", "w1:p2", "--yes"]).unwrap() else {
            panic!("answer --yes")
        };
        let params = answer_params("w1:p2", &answer, Some("bash:git"));
        assert_eq!(params.answer, Some(ApprovalsAnswer::Yes));
        assert_eq!(
            (params.keys, params.class.as_deref()),
            (None, Some("bash:git"))
        );
        let Operation::Answer { answer, .. } = parse(&["answer", "--all", "--no"]).unwrap() else {
            panic!("answer --no")
        };
        let params = answer_params("w1:p2", &answer, None);
        assert_eq!(params.answer, Some(ApprovalsAnswer::No));
        let Operation::Answer { answer, .. } =
            parse(&["answer", "w1:p2", "--keys", "esc"]).unwrap()
        else {
            panic!("answer --keys")
        };
        let params = answer_params("w1:p2", &answer, None);
        assert_eq!(
            (params.answer, params.keys),
            (None, Some(vec!["esc".to_owned()]))
        );
        // No default answer: a missing input is a usage error, as are control
        // characters in --text, a batch filter next to a single target, and no
        // target at all; conflicting inputs are Clap's own error.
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
            vec!["answer", "reviewer", "--yes", "--keys", "y"],
            vec!["answer", "reviewer", "--yes", "--no"],
            vec!["answer", "reviewer", "--no", "--text", "no"],
            vec!["answer", "-x", "--keys", "y"],
        ] {
            assert!(
                matches!(parse(&values), Err(ParseError::Clap(error)) if error.exit_code() == 2),
                "{values:?}"
            );
        }
    }

    #[test]
    fn approvals_classes_list_the_catalog_per_kind() {
        let Operation::Classes { kind, json } =
            parse(&["classes", "--kind", "claude", "--json"]).unwrap()
        else {
            panic!("classes")
        };
        assert_eq!((kind.as_deref(), json), (Some("claude"), true));
        assert!(matches!(
            parse(&["classes", "--kind", "pi"]),
            Err(ParseError::Usage(message)) if message.contains("no dialog classes are known for kind \"pi\"")
        ));
        let kinds = kind_classes(None);
        assert_eq!(kinds.len(), 2);
        assert_eq!(
            (kinds[0].kind, kinds[0].yes, kinds[0].no),
            ("claude", &["1"][..], &["3"][..])
        );
        assert_eq!(kinds[0].classes.len(), 6);
        assert_eq!(
            (kinds[1].kind, kinds[1].yes, kinds[1].no),
            ("codex", &["enter"][..], &[][..])
        );
        assert_eq!(kind_classes(Some("codex")).len(), 1);
    }

    #[test]
    fn approvals_excerpt_keeps_the_last_trimmed_lines() {
        assert_eq!(crate::approvals::excerpt("  a  \n\nb\n\n\n"), "  a\n\nb");
    }
}
