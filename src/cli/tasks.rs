//! `orbix task add|list|claim|done|release|show` and `orbix reserve ...`: the
//! shared task list and the file reservations of the caller's repository. The
//! list is the repository's (every worktree shares it), the caller's directory
//! otherwise; the CLI sends its working directory and the server resolves it.

use std::io;

use clap::{ArgMatches, Command};

use crate::api::schema::{
    Method, Request, ReserveCreateParams, ReserveCreateProjection, ReserveListParams,
    ReserveListProjection, ReserveReleaseParams, ReserveReleaseProjection, TaskAddParams,
    TaskAddProjection, TaskClaimParams, TaskClaimProjection, TaskDoneParams, TaskDoneProjection,
    TaskListParams, TaskListProjection, TaskReleaseParams, TaskReleaseProjection, TaskStatusFilter,
    USER_HOLDER,
};
use crate::cli::projection::{self, ParseError};

const SCOPE_HELP: &str = "The list belongs to the repository of the working directory (its git \
                          common directory, so every worktree shares it), else to the directory \
                          itself. It is kept under the state directory, one file per \
                          repository, and survives restarts.";

enum TaskOperation {
    Add(TaskAddParams),
    List(TaskListParams),
    Claim(TaskClaimParams),
    Done(TaskDoneParams),
    Release(TaskReleaseParams),
    Show { task_id: String },
}

enum ReserveOperation {
    Reserve(ReserveCreateParams),
    ReserveList(ReserveListParams),
    ReserveRelease(ReserveReleaseParams),
}

struct Show {
    task_id: String,
}

projection::cli_projection! {
    ShowProjection for Show {
        task_id => projection::Field::new(String::new()).input(projection::Input::positional("task", 0, |slot: &mut String, value| {
            *slot = value.to_owned();
            Ok(())
        }).value_name("ID")),
    }
}

fn leaf(name: &'static str, arguments: Vec<clap::Arg>, about: &'static str) -> Command {
    projection::command(name, arguments).about(about)
}

pub(crate) fn task_command() -> Command {
    Command::new("task")
        .about("Share work between agents: one task list per repository with atomic claims")
        .subcommand_required(true)
        .subcommand(
            leaf(
                "add",
                TaskAddProjection::arguments(),
                "Add an open task and print its record",
            )
            .override_usage("orbix task add <TITLE> [--notes TEXT] [--priority N]")
            .after_help("Notes are redacted before they are stored. Agents in different worktrees of one repository see the same list."),
        )
        .subcommand(
            leaf(
                "list",
                TaskListProjection::arguments(),
                "List tasks by status, highest priority first",
            )
            .override_usage("orbix task list [--status open|claimed|done|all] [--json]")
            .after_help("Prints id, status, priority, holder, and title as columns; --json prints the whole envelope."),
        )
        .subcommand(
            leaf(
                "claim",
                TaskClaimProjection::arguments(),
                "Claim a task; the first claimant wins",
            )
            .override_usage("orbix task claim <ID> [--agent NAME]")
            .after_help("A second claimant gets task_already_claimed naming the holder, and nothing changes. Inside a pane the holder is that pane and its agent; --agent names the holder only for a caller outside any pane."),
        )
        .subcommand(
            leaf(
                "done",
                TaskDoneProjection::arguments(),
                "Mark a claimed task done",
            )
            .override_usage("orbix task done <ID> [--summary TEXT]")
            .after_help("Only the holder, or the human outside a pane. The summary is redacted before it is stored."),
        )
        .subcommand(
            leaf(
                "release",
                TaskReleaseProjection::arguments(),
                "Give a claimed task back to the list",
            )
            .override_usage("orbix task release <ID>")
            .after_help("Only the holder, or the human outside a pane."),
        )
        .subcommand(
            leaf("show", ShowProjection::arguments(), "Print one task")
                .override_usage("orbix task show <ID>"),
        )
        .after_help(SCOPE_HELP)
}

/// `orbix reserve <FILE>...` is the root form; `list` and `release` are its two
/// named forms. The first word decides, so a path named `list` is written `./list`.
pub(crate) fn reserve_command() -> Command {
    let arguments = ReserveCreateProjection::arguments();
    Command::new("reserve")
        .args_override_self(true)
        .about("Reserve repository paths before editing them; a conflict is reported, never waited for")
        .subcommand_required(false)
        .subcommand_negates_reqs(true)
        .args(arguments)
        .override_usage(
            "orbix reserve <FILE>... [--agent NAME] [--task ID] [--ttl DURATION] [--json]\n       \
             orbix reserve list [--json]\n       \
             orbix reserve release <FILE>... [--json] | --all",
        )
        .subcommand(
            leaf(
                "list",
                ReserveListProjection::arguments(),
                "List active reservations",
            )
            .override_usage("orbix reserve list [--json]")
            .after_help("Prints path, holder, task, and expiry as columns; --json prints the whole envelope."),
        )
        .subcommand(
            leaf(
                "release",
                ReserveReleaseProjection::arguments(),
                "Release reservations by path, or every one with --all",
            )
            .override_usage("orbix reserve release <FILE>... [--json] | --all")
            .after_help("A caller inside a pane releases its own reservations; the human outside any pane releases anyone's."),
        )
        .after_help(format!(
            "{SCOPE_HELP}\n\n{}",
            "orbix reserve <FILE>... reserves every path for the caller, or nothing when one of them \
             conflicts with another holder's active reservation: exit 1 with reservation_conflict and \
             the conflicts[] in the envelope. Paths are repo-relative; an absolute path must lie inside \
             the repository and `..` is refused. A path conflicts when it equals another holder's \
             reservation, lies under it, or lies above it (directory and file, both ways). Reserving a \
             path you already hold renews it until the new expiry. A reservation ends at its TTL \
             ([tasks] reservation_ttl by default), when you release it, or when your pane closes or \
             your agent is released."
        ))
}

pub(super) fn run_task_command(args: &[String]) -> io::Result<i32> {
    let operation: TaskOperation = match projection::parse(
        task_command().bin_name("orbix task"),
        args,
        task_from_matches,
    ) {
        Ok(operation) => operation,
        Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
        Err(ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(ParseError::Io(error)) => return Err(error),
    };
    let cwd = match current_dir() {
        Ok(cwd) => cwd,
        Err(code) => return Ok(code),
    };
    match operation {
        TaskOperation::Add(mut params) => {
            params.cwd = cwd;
            respond("cli:task:add", Method::TaskAdd(params))
        }
        TaskOperation::List(mut params) => {
            params.cwd = cwd;
            let json = params.json;
            let response = super::send_request(&Request {
                id: "cli:task:list".into(),
                method: Method::TaskList(params),
            })?;
            if json || response.get("error").is_some() {
                return super::print_response(&response);
            }
            print_task_list(&response["result"]["tasks"])
        }
        TaskOperation::Claim(mut params) => {
            params.cwd = cwd;
            respond("cli:task:claim", Method::TaskClaim(params))
        }
        TaskOperation::Done(mut params) => {
            params.cwd = cwd;
            respond("cli:task:done", Method::TaskDone(params))
        }
        TaskOperation::Release(mut params) => {
            params.cwd = cwd;
            respond("cli:task:release", Method::TaskRelease(params))
        }
        TaskOperation::Show { task_id } => {
            let response = super::send_request(&Request {
                id: "cli:task:show".into(),
                method: Method::TaskList(TaskListParams {
                    cwd,
                    status: TaskStatusFilter::All,
                    json: false,
                }),
            })?;
            if response.get("error").is_some() {
                return super::print_response(&response);
            }
            let Some(task) = response["result"]["tasks"]
                .as_array()
                .and_then(|tasks| tasks.iter().find(|task| task["id"] == task_id))
            else {
                return Ok(local_error(
                    "task_not_found",
                    format!("no task {task_id} in this repository's list"),
                ));
            };
            print_task(task)
        }
    }
}

pub(super) fn run_reserve_command(args: &[String]) -> io::Result<i32> {
    let operation: ReserveOperation = match projection::parse(
        reserve_command().bin_name("orbix reserve"),
        args,
        reserve_from_matches,
    ) {
        Ok(operation) => operation,
        Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
        Err(ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(ParseError::Io(error)) => return Err(error),
    };
    let cwd = match current_dir() {
        Ok(cwd) => cwd,
        Err(code) => return Ok(code),
    };
    let (list, verb, json, response) = match operation {
        ReserveOperation::Reserve(mut params) => {
            params.cwd = cwd;
            let json = params.json;
            let response = super::send_request(&Request {
                id: "cli:reserve:add".into(),
                method: Method::ReserveCreate(params),
            })?;
            ("reservations", "reserved", json, response)
        }
        ReserveOperation::ReserveList(mut params) => {
            params.cwd = cwd;
            let json = params.json;
            let response = super::send_request(&Request {
                id: "cli:reserve:list".into(),
                method: Method::ReserveList(params),
            })?;
            ("reservations", "", json, response)
        }
        ReserveOperation::ReserveRelease(mut params) => {
            params.cwd = cwd;
            let json = params.json;
            let response = super::send_request(&Request {
                id: "cli:reserve:release".into(),
                method: Method::ReserveRelease(params),
            })?;
            ("released", "released", json, response)
        }
    };
    if json || response.get("error").is_some() {
        return super::print_response(&response);
    }
    let items = response["result"][list].as_array();
    let Some(items) = items.filter(|items| !items.is_empty()) else {
        println!("no reservations");
        return Ok(0);
    };
    if verb.is_empty() {
        for item in items {
            println!(
                "{}\t{}\t{}\t{}",
                item["path"].as_str().unwrap_or_default(),
                item["holder"].as_str().unwrap_or_default(),
                item["task"].as_str().unwrap_or("-"),
                expiry(item["expires_at"].as_u64()),
            );
        }
    } else {
        for item in items {
            println!("{verb} {}", item["path"].as_str().unwrap_or_default());
        }
    }
    Ok(0)
}

fn respond(id: &str, method: Method) -> io::Result<i32> {
    super::print_response(&super::send_request(&Request {
        id: id.into(),
        method,
    })?)
}

fn task_from_matches(matches: &ArgMatches) -> Result<TaskOperation, ParseError> {
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing task command".into()));
    };
    Ok(match name {
        "add" => TaskOperation::Add(TaskAddProjection::from_matches(matches)?),
        "list" => TaskOperation::List(TaskListProjection::from_matches(matches)?),
        "claim" => TaskOperation::Claim(TaskClaimProjection::from_matches(matches)?),
        "done" => TaskOperation::Done(TaskDoneProjection::from_matches(matches)?),
        "release" => TaskOperation::Release(TaskReleaseProjection::from_matches(matches)?),
        "show" => TaskOperation::Show {
            task_id: ShowProjection::from_matches(matches)?.task_id,
        },
        other => return Err(ParseError::Usage(format!("unknown task command: {other}"))),
    })
}

fn reserve_from_matches(matches: &ArgMatches) -> Result<ReserveOperation, ParseError> {
    Ok(match matches.subcommand() {
        Some(("list", matches)) => {
            ReserveOperation::ReserveList(ReserveListProjection::from_matches(matches)?)
        }
        Some(("release", matches)) => {
            ReserveOperation::ReserveRelease(ReserveReleaseProjection::from_matches(matches)?)
        }
        Some((other, _)) => {
            return Err(ParseError::Usage(format!(
                "unknown reserve command: {other}"
            )))
        }
        None => ReserveOperation::Reserve(ReserveCreateProjection::from_matches(matches)?),
    })
}

/// The working directory every request is scoped to. One that cannot be read is
/// reported like a server error, without contacting the server; `Err` is then
/// the exit code after the envelope was printed.
fn current_dir() -> Result<String, i32> {
    match std::env::current_dir() {
        Ok(cwd) => Ok(cwd.display().to_string()),
        Err(err) => Err(local_error(
            "invalid_cwd",
            format!("cannot read the working directory: {err}"),
        )),
    }
}

/// Prints a server-style error envelope on stderr and answers exit code 1.
fn local_error(code: &str, message: impl std::fmt::Display) -> i32 {
    eprintln!(
        "{}",
        serde_json::json!({
            "id": "cli:task",
            "error": { "code": code, "message": message.to_string() }
        })
    );
    1
}

fn print_task_list(tasks: &serde_json::Value) -> io::Result<i32> {
    let tasks = tasks.as_array();
    let Some(tasks) = tasks.filter(|tasks| !tasks.is_empty()) else {
        println!("no tasks");
        return Ok(0);
    };
    for task in tasks {
        println!(
            "{}\t{}\t{}\t{}\t{}",
            task["id"].as_str().unwrap_or_default(),
            task["status"].as_str().unwrap_or_default(),
            task["priority"].as_i64().unwrap_or_default(),
            holder(&task["claimed_by"]),
            task["title"].as_str().unwrap_or_default(),
        );
    }
    Ok(0)
}

fn holder(claimed_by: &serde_json::Value) -> String {
    match claimed_by {
        serde_json::Value::Null => "-".to_owned(),
        claimed_by => claimed_by["agent"]
            .as_str()
            .or_else(|| claimed_by["pane_id"].as_str())
            .unwrap_or(USER_HOLDER)
            .to_owned(),
    }
}

fn print_task(task: &serde_json::Value) -> io::Result<i32> {
    println!("id: {}", task["id"].as_str().unwrap_or_default());
    println!("status: {}", task["status"].as_str().unwrap_or_default());
    println!(
        "priority: {}",
        task["priority"].as_i64().unwrap_or_default()
    );
    println!("title: {}", task["title"].as_str().unwrap_or_default());
    for field in ["notes", "summary"] {
        if let Some(text) = task[field].as_str() {
            println!("{field}: {text}");
        }
    }
    if task["claimed_by"].is_object() {
        println!("claimed_by: {}", holder(&task["claimed_by"]));
    }
    for field in ["created_at", "claimed_at", "done_at"] {
        if let Some(at) = task[field].as_u64() {
            println!("{field}: {at}");
        }
    }
    Ok(0)
}

fn expiry(expires_at: Option<u64>) -> String {
    expires_at.map_or_else(|| "never".to_owned(), |at| format!("{at}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn task(values: &[&str]) -> Result<TaskOperation, ParseError> {
        projection::parse(task_command(), &args(values), task_from_matches)
    }

    fn parse_reserve(values: &[&str]) -> Result<ReserveOperation, ParseError> {
        projection::parse(reserve_command(), &args(values), reserve_from_matches)
    }

    #[test]
    fn task_commands_parse() {
        let TaskOperation::Add(add) =
            task(&["add", "Fix login", "--notes", "n", "--priority", "2"]).unwrap()
        else {
            panic!("add")
        };
        assert_eq!(
            (add.title.as_str(), add.notes.as_deref(), add.priority),
            ("Fix login", Some("n"), 2)
        );
        let TaskOperation::List(list) = task(&["list", "--status", "done", "--json"]).unwrap()
        else {
            panic!("list")
        };
        assert_eq!(list.status, TaskStatusFilter::Done);
        assert!(list.json);
        let TaskOperation::Claim(claim) = task(&["claim", "t3", "--agent", "lead"]).unwrap() else {
            panic!("claim")
        };
        assert_eq!(
            (claim.task_id.as_str(), claim.agent.as_deref()),
            ("t3", Some("lead"))
        );
        let TaskOperation::Show { task_id } = task(&["show", "t3"]).unwrap() else {
            panic!("show")
        };
        assert_eq!(task_id, "t3");
        for values in [
            vec!["add"],
            vec!["add", "x", "--priority", "high"],
            vec!["list", "--status", "gone"],
            vec!["show"],
            vec!["bogus"],
        ] {
            assert!(task(&values).is_err(), "{values:?}");
        }
    }

    #[test]
    fn reserve_root_form_and_named_forms_are_told_apart() {
        let ReserveOperation::Reserve(reserve) = parse_reserve(&[
            "src/a.rs", "docs", "--ttl", "90m", "--task", "t1", "--agent", "w", "--json",
        ])
        .unwrap() else {
            panic!("reserve")
        };
        assert_eq!(reserve.paths, ["src/a.rs", "docs"]);
        assert_eq!(reserve.ttl_ms, Some(5_400_000));
        assert_eq!(
            (
                reserve.task.as_deref(),
                reserve.agent.as_deref(),
                reserve.json
            ),
            (Some("t1"), Some("w"), true)
        );
        let ReserveOperation::ReserveList(list) = parse_reserve(&["list"]).unwrap() else {
            panic!("list")
        };
        assert!(!list.json);
        let ReserveOperation::ReserveRelease(release) =
            parse_reserve(&["release", "--all"]).unwrap()
        else {
            panic!("release")
        };
        assert!(release.all && release.paths.is_empty());
        let ReserveOperation::ReserveRelease(release) =
            parse_reserve(&["release", "src", "--json"]).unwrap()
        else {
            panic!("release")
        };
        assert_eq!(release.paths, ["src"]);
        assert!(!release.all && release.json);
        for values in [
            vec!["--ttl", "soon"],
            vec!["a", "--ttl", "soon"],
            vec!["release"],
            vec!["--all", "src"],
        ] {
            assert!(parse_reserve(&values).is_err(), "{values:?}");
        }
    }

    #[test]
    fn text_output_names_the_holder_and_the_never_expiring() {
        assert_eq!(holder(&serde_json::Value::Null), "-");
        assert_eq!(
            holder(&serde_json::json!({"agent": "w", "pane_id": "w1:p2"})),
            "w"
        );
        assert_eq!(holder(&serde_json::json!({"pane_id": "w1:p2"})), "w1:p2");
        assert_eq!(holder(&serde_json::json!({})), USER_HOLDER);
        assert_eq!(expiry(None), "never");
        assert_eq!(expiry(Some(5)), "5");
    }
}
