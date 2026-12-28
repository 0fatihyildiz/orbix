//! `orbix fanout`: start N workers on one prompt as one orchestrate run.

use std::io;

use crate::api::schema::{FanoutParams, FanoutProjection, Method, Request, TaskAddParams};
use crate::cli::projection;

/// One entry of a `--task-file`: a task to add before the workers start.
#[derive(serde::Deserialize)]
struct PlannedTask {
    title: String,
    #[serde(default)]
    notes: Option<String>,
    #[serde(default)]
    priority: i64,
}

/// Either a JSON array of tasks or an object with a `tasks` array.
#[derive(serde::Deserialize)]
#[serde(untagged)]
enum TaskFile {
    List(Vec<PlannedTask>),
    Object { tasks: Vec<PlannedTask> },
}

impl TaskFile {
    fn tasks(self) -> Vec<PlannedTask> {
        match self {
            TaskFile::List(tasks) | TaskFile::Object { tasks } => tasks,
        }
    }
}

pub(crate) fn command() -> clap::Command {
    projection::command("fanout", FanoutProjection::arguments())
        .about("Start N workers on one prompt as one run that task claims and file reservations coordinate")
        .override_usage(
            "orbix fanout --count N --prompt TEXT [--kind K] [--model M] [--team T] [--worktree] [--cwd DIR] [--task-file PLAN.json] [--driver TIER] [--isolation LEVEL] [--max-cost USD] [--park-max DURATION] [--no-wait] [--timeout MS] [--json]",
        )
        .after_help("Every worker gets the same prompt after a short preamble that names its index and tells it to divide the work with `orbix task claim` and `orbix reserve`. The run is an ordinary orchestrate run (`orchestrate status|stop`), so worktree caps apply with --worktree and `orchestrate stop` closes exactly its workers. --task-file is a JSON array of {title, notes?, priority?} added with `task add` before the workers start. JSON is the only output format; --json is accepted and redundant.")
}

pub(super) fn run_fanout_command(args: &[String]) -> io::Result<i32> {
    let params = match projection::parse(command(), args, FanoutProjection::from_matches) {
        Ok(params) => params,
        Err(projection::ParseError::Clap(error)) => return super::print_clap_error(&error),
        Err(projection::ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(projection::ParseError::Io(error)) => return Err(error),
    };
    let FanoutParams {
        count,
        prompt,
        kind,
        model,
        team,
        worktree,
        cwd,
        wait,
        timeout,
        no_wait,
        timeout_override_ms,
        task_file,
        json: _,
        caller_pane_id,
        caller_pid,
        layout,
        driver,
        isolation,
        max_cost,
        park_max_ms,
    } = params;
    let cwd = match cwd {
        Some(cwd) => cwd,
        None => current_dir()?,
    };
    if let Some(path) = &task_file {
        if let Some(code) = add_tasks(path, &cwd)? {
            return Ok(code);
        }
    }
    super::print_response(&super::send_request(&Request {
        id: "cli:fanout".into(),
        method: Method::OrchestrateFanout(FanoutParams {
            count,
            prompt,
            kind,
            model,
            team,
            worktree,
            cwd: Some(cwd),
            layout,
            wait: wait && !no_wait,
            timeout: timeout_override_ms.or(timeout),
            no_wait,
            timeout_override_ms,
            task_file,
            json: false,
            caller_pane_id,
            caller_pid,
            driver,
            isolation,
            max_cost,
            park_max_ms,
        }),
    })?)
}

/// Adds every task of a `--task-file` to the caller's repository list before the
/// run starts. A file that cannot be read or decoded is reported like a plan
/// error, without contacting the server. `Ok(Some(code))` is a failure's exit code.
fn add_tasks(path: &str, cwd: &str) -> io::Result<Option<i32>> {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) => {
            return Ok(Some(local_error(
                "fanout_task_file_invalid",
                format!("failed to read task file {path}: {err}"),
            )))
        }
    };
    let file: TaskFile = match serde_json::from_str(&text) {
        Ok(file) => file,
        Err(err) => {
            return Ok(Some(local_error(
                "fanout_task_file_invalid",
                format!("task file {path} is not valid: {err}"),
            )))
        }
    };
    for task in file.tasks() {
        let response = super::send_request(&Request {
            id: "cli:fanout:task".into(),
            method: Method::TaskAdd(TaskAddParams {
                cwd: cwd.to_owned(),
                title: task.title,
                notes: task.notes,
                priority: task.priority,
            }),
        })?;
        if response.get("error").is_some() {
            return super::print_response(&response).map(Some);
        }
    }
    Ok(None)
}

fn current_dir() -> io::Result<String> {
    std::env::current_dir()
        .map(|cwd| cwd.display().to_string())
        .map_err(|err| io::Error::other(format!("cannot read the working directory: {err}")))
}

fn local_error(code: &str, message: impl std::fmt::Display) -> i32 {
    eprintln!(
        "{}",
        serde_json::json!({ "id": "cli:fanout", "error": { "code": code, "message": message.to_string() } })
    );
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(values: &[&str]) -> Result<FanoutParams, projection::ParseError> {
        let args: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
        projection::parse(command(), &args, FanoutProjection::from_matches)
    }

    #[test]
    fn fanout_flags_parse_and_count_needs_at_least_one() {
        let params = parse(&[
            "--count",
            "3",
            "--prompt",
            "Fix the tests",
            "--kind",
            "codex",
            "--model",
            "m",
            "--team",
            "backend",
            "--worktree",
            "--cwd",
            "/repo",
            "--task-file",
            "plan.json",
            "--no-wait",
            "--timeout",
            "5000",
            "--json",
            "--driver",
            "pty",
            "--isolation",
            "worktree",
            "--max-cost",
            "2.5",
            "--park-max",
            "30m",
        ])
        .unwrap();
        assert_eq!(params.count, 3);
        assert_eq!(params.driver, crate::driver::DriverPreference::Pty);
        assert_eq!(
            params.isolation,
            crate::api::schema::IsolationRequest::Worktree
        );
        assert_eq!(
            (params.max_cost.map(|c| c.to_decimal()), params.park_max_ms),
            (Some("2.5".into()), Some(1_800_000))
        );
        assert_eq!(params.prompt, "Fix the tests");
        assert_eq!(
            (
                params.kind.as_deref(),
                params.model.as_deref(),
                params.team.as_deref()
            ),
            (Some("codex"), Some("m"), Some("backend"))
        );
        assert!(params.worktree && params.no_wait && params.json);
        assert_eq!(
            (
                params.cwd.as_deref(),
                params.task_file.as_deref(),
                params.timeout_override_ms
            ),
            (Some("/repo"), Some("plan.json"), Some(5000))
        );
        assert_eq!(params.layout, crate::api::schema::OrchestrateLayout::Auto);
        for values in [
            vec!["--prompt", "x"],
            vec!["--count", "0", "--prompt", "x"],
            vec!["--count", "two", "--prompt", "x"],
            vec!["--count", "2"],
            vec!["--count", "2", "--prompt", "x", "--layout", "right"],
        ] {
            assert!(parse(&values).is_err(), "{values:?}");
        }
        let file: TaskFile =
            serde_json::from_str(r#"{"tasks":[{"title":"Fix login","priority":2}]}"#).unwrap();
        let tasks = file.tasks();
        assert_eq!(
            (tasks.len(), tasks[0].priority, tasks[0].notes.clone()),
            (1, 2, None)
        );
        let file: TaskFile =
            serde_json::from_str(r#"[{"title":"Fix login","notes":"n"}]"#).unwrap();
        assert_eq!(file.tasks()[0].notes.as_deref(), Some("n"));
    }
}
