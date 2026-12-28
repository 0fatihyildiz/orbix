//! `orbix orchestrate run|status|stop`: declarative multi-agent runs.

use std::io::Read;

use clap::{ArgMatches, Command};

use crate::api::schema::{
    Method, OrchestrateRunParams, OrchestrateRunProjection, OrchestrateTarget,
    OrchestrateTargetProjection, Request,
};
use crate::cli::projection::{self, ParseError};

enum Operation {
    Run(OrchestrateRunParams),
    Status(OrchestrateTarget),
    Stop(OrchestrateTarget),
}

fn leaf(name: &'static str, arguments: Vec<clap::Arg>, about: &'static str) -> Command {
    projection::command(name, arguments).about(about)
}

pub(crate) fn command() -> Command {
    Command::new("orchestrate")
        .about("Run declarative multi-agent plans")
        .subcommand_required(true)
        .subcommand(
            leaf(
                "run",
                OrchestrateRunProjection::arguments(),
                "Spawn a plan's workers, send their tasks, and collect replies",
            )
            .override_usage("orbix orchestrate run <PLAN.json|-> [--no-wait] [--timeout MS] [--max-cost USD] [--park-max DURATION]")
            .after_help("The plan is JSON: {\"team\"?, \"layout\"?: auto|right|down, \"wait\"?, \"timeout\"?, \"max_cost\"?, \"park_max_ms\"?, \"workers\": [{\"name\", \"kind\", \"model\"?, \"cwd\"?, \"worktree\"?, \"isolation\"?, \"task\", \"args\"?}]}. Workers spawn beside the calling pane (ORBIX_PANE_ID) without taking focus. --no-wait prints the run immediately while the server keeps driving it. --max-cost and --park-max override the plan's max_cost and park_max_ms."),
        )
        .subcommand(leaf(
            "status",
            OrchestrateTargetProjection::arguments(),
            "Show a run and its workers",
        ))
        .subcommand(leaf(
            "stop",
            OrchestrateTargetProjection::arguments(),
            "Stop a run, closing only the panes it created",
        ))
}

pub(super) fn run_orchestrate_command(args: &[String]) -> std::io::Result<i32> {
    let operation =
        match projection::parse(command().bin_name("orbix orchestrate"), args, from_matches) {
            Ok(operation) => operation,
            Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
            Err(ParseError::Usage(message)) => {
                eprintln!("{message}");
                return Ok(2);
            }
            Err(ParseError::Io(error)) => return Err(error),
        };
    match operation {
        Operation::Run(flags) => run_plan(flags),
        Operation::Status(target) => {
            send("cli:orchestrate:status", Method::OrchestrateStatus(target))
        }
        Operation::Stop(target) => send("cli:orchestrate:stop", Method::OrchestrateStop(target)),
    }
}

fn from_matches(matches: &ArgMatches) -> Result<Operation, ParseError> {
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing orchestrate command".into()));
    };
    Ok(match name {
        "run" => Operation::Run(OrchestrateRunProjection::from_matches(matches)?),
        "status" => Operation::Status(OrchestrateTargetProjection::from_matches(matches)?),
        "stop" => Operation::Stop(OrchestrateTargetProjection::from_matches(matches)?),
        other => {
            return Err(ParseError::Usage(format!(
                "unknown orchestrate command: {other}"
            )))
        }
    })
}

/// A local plan failure (unreadable file, or JSON that is not a valid plan) reports the
/// usual error envelope without contacting the server.
fn plan_error(code: &str, message: impl std::fmt::Display) -> std::io::Result<i32> {
    eprintln!(
        "{}",
        serde_json::json!({
            "id": "cli:orchestrate:run",
            "error": {"code": code, "message": message.to_string()}
        })
    );
    Ok(1)
}

fn run_plan(flags: OrchestrateRunParams) -> std::io::Result<i32> {
    let text = if flags.plan_path == "-" {
        let mut text = String::new();
        if let Err(err) = std::io::stdin().read_to_string(&mut text) {
            return plan_error(
                "orchestrate_plan_invalid",
                format!("failed to read the plan from stdin: {err}"),
            );
        }
        text
    } else {
        match std::fs::read_to_string(&flags.plan_path) {
            Ok(text) => text,
            Err(err) => {
                return plan_error(
                    "orchestrate_plan_invalid",
                    format!("failed to read plan {}: {err}", flags.plan_path),
                )
            }
        }
    };
    // A decode failure is an invalid plan like any other, with the field named in the message.
    let mut plan: OrchestrateRunParams = match serde_json::from_str(&text) {
        Ok(plan) => plan,
        Err(err) => {
            return plan_error(
                "orchestrate_invalid_plan",
                format!("plan is not valid: {err}"),
            )
        }
    };
    if flags.no_wait {
        plan.wait = false;
    }
    if flags.timeout_override_ms.is_some() {
        plan.timeout = flags.timeout_override_ms;
    }
    // A flag on the command line wins over the plan's own budget and park bound.
    if flags.max_cost.is_some() {
        plan.max_cost = flags.max_cost;
    }
    if flags.park_max_ms.is_some() {
        plan.park_max_ms = flags.park_max_ms;
    }
    plan.caller_pane_id = crate::cli::target::caller_pane_id();
    send("cli:orchestrate:run", Method::OrchestrateRun(plan))
}

fn send(id: &str, method: Method) -> std::io::Result<i32> {
    super::print_response(&super::send_request(&Request {
        id: id.into(),
        method,
    })?)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::{OrchestrateLayout, OrchestrateWorkerSpec};

    fn args(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn parse(values: &[&str]) -> Result<Operation, ParseError> {
        projection::parse(command(), &args(values), from_matches)
    }

    #[test]
    fn orchestrate_run_flags_override_the_plan_and_status_stop_take_a_run_id() {
        let Operation::Run(run) =
            parse(&["run", "plan.json", "--no-wait", "--timeout", "5000"]).unwrap()
        else {
            panic!("run")
        };
        assert!(run.no_wait);
        assert_eq!(run.timeout_override_ms, Some(5000));
        assert_eq!(run.plan_path, "plan.json");
        assert!(run.workers.is_empty(), "the plan is read at run time");
        let Operation::Run(run) =
            parse(&["run", "plan.json", "--max-cost", "0.5", "--park-max", "90s"]).unwrap()
        else {
            panic!("run")
        };
        assert_eq!(
            run.max_cost.map(|cost| cost.to_decimal()),
            Some("0.5".into())
        );
        assert_eq!(run.park_max_ms, Some(90_000));
        let Operation::Status(status) = parse(&["status", "r7"]).unwrap() else {
            panic!("status")
        };
        assert_eq!(status.run_id, "r7");
        let Operation::Stop(stop) = parse(&["stop", "r7"]).unwrap() else {
            panic!("stop")
        };
        assert_eq!(stop.run_id, "r7");
        for values in [
            vec!["run"],
            vec!["status"],
            vec!["stop"],
            vec!["status", "r7", "extra"],
            vec!["rerun", "x"],
        ] {
            assert!(
                matches!(parse(&values), Err(ParseError::Clap(error)) if error.exit_code() == 2),
                "{values:?}"
            );
        }
    }

    #[test]
    fn orchestrate_plan_json_is_the_wire_shape() {
        let plan: OrchestrateRunParams = serde_json::from_str(
            r#"{"layout":"right","workers":[{"name":"w","kind":"pi","task":"go"}]}"#,
        )
        .unwrap();
        assert_eq!(plan.layout, OrchestrateLayout::Right);
        assert!(plan.wait);
        assert_eq!(
            plan.workers,
            [OrchestrateWorkerSpec {
                name: "w".into(),
                kind: "pi".into(),
                model: None,
                cwd: None,
                args: Vec::new(),
                worktree: None,
                isolation: Default::default(),
                task: "go".into(),
            }]
        );
    }
}
