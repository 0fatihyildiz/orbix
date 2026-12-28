//! `orbix pr create|list|view|diff|checks|route|merge|owner|assign`: pull
//! requests through the user's own `gh`. The CLI sends its working directory
//! and the server talks to GitHub; everything an agent receives arrives as
//! fenced untrusted web content.

use std::io;

use clap::{ArgMatches, Command};

use crate::api::schema::{
    Method, PrAssignParams, PrAssignProjection, PrChecksParams, PrChecksProjection, PrCreateParams,
    PrCreateProjection, PrDiffParams, PrDiffProjection, PrListParams, PrListProjection,
    PrMergeParams, PrMergeProjection, PrOwnerParams, PrOwnerProjection, PrRouteParams,
    PrRouteProjection, PrViewParams, PrViewProjection, Request,
};
use crate::cli::projection::{self, ParseError};

const ABOUT: &str = "Pull requests through your own gh: create, check, send the diff or failed checks to the agent that owns the branch, merge";

enum Operation {
    Create(PrCreateParams),
    List(PrListParams),
    View(PrViewParams),
    Diff(PrDiffParams),
    Checks(PrChecksParams),
    Route(PrRouteParams),
    Merge(PrMergeParams),
    Owner(PrOwnerParams),
    Assign(PrAssignParams),
}

/// How a command prints a successful result: the JSON envelope, or text.
enum Output {
    Json,
    Text(fn(&serde_json::Value) -> String),
}

fn leaf(name: &'static str, arguments: Vec<clap::Arg>, about: &'static str) -> Command {
    projection::command(name, arguments).about(about)
}

pub(crate) fn command() -> Command {
    Command::new("pr")
        .about(ABOUT)
        .subcommand_required(true)
        .subcommand(
            leaf(
                "create",
                PrCreateProjection::arguments(),
                "Open a pull request for the branch",
            )
            .override_usage("orbix pr create [--title TEXT] [--body-file FILE] [--draft] [--base BRANCH] [--branch NAME] [--json]")
            .after_help("Refuses with pr_no_commits when the branch has no commit ahead of its base. Prompts are disabled, so push the branch first; --branch skips the push step of gh entirely. Prints the JSON response."),
        )
        .subcommand(
            leaf("list", PrListProjection::arguments(), "List the open pull requests")
                .override_usage("orbix pr list [--branch NAME] [--author LOGIN] [--limit N] [--json]")
                .after_help("Prints number, state, head, base, author, and title as columns; --json prints the whole envelope."),
        )
        .subcommand(
            leaf("view", PrViewProjection::arguments(), "Describe the pull request of a branch")
                .override_usage("orbix pr view [--branch NAME] [--json]")
                .after_help("Prints the fields as `key: value` lines; --json prints the whole envelope."),
        )
        .subcommand(
            leaf(
                "diff",
                PrDiffProjection::arguments(),
                "Send the diff to the agent that owns the branch",
            )
            .override_usage("orbix pr diff [--branch NAME] [--to AGENT | --team TEAM] [--max-bytes N] [--json]")
            .after_help("The diff is submitted as fenced untrusted web content, cut at the limit with a pointer to the full diff saved under <state_dir>/pr/. Nothing is injected into a blocked agent; it waits in the agent's inbox. Prints the JSON response."),
        )
        .subcommand(
            leaf(
                "checks",
                PrChecksProjection::arguments(),
                "List the checks of a pull request",
            )
            .override_usage("orbix pr checks [--branch NAME] [--watch] [--timeout DURATION] [--json]")
            .after_help("Prints bucket, state, name, and link as columns, failing first; --json prints the whole envelope. --watch polls until no check is pending and routes the failed ones to the owner like `pr route`."),
        )
        .subcommand(
            leaf(
                "route",
                PrRouteProjection::arguments(),
                "Send the failed checks to the agent that owns the branch",
            )
            .override_usage("orbix pr route [--branch NAME] [--json]")
            .after_help("Green checks deliver nothing. Prints the JSON response."),
        )
        .subcommand(
            leaf(
                "merge",
                PrMergeProjection::arguments(),
                "Merge the pull request",
            )
            .override_usage("orbix pr merge [--branch NAME] [--squash | --merge | --rebase] [--auto] [--delete-branch] [--json]")
            .after_help("Refuses with pr_checks_not_green while a check fails or is pending (unless --auto) and with pr_owner_busy while the owner of the branch is working or blocked. Prints the JSON response."),
        )
        .subcommand(
            leaf(
                "owner",
                PrOwnerProjection::arguments(),
                "Name the agent that owns a branch",
            )
            .override_usage("orbix pr owner [--branch NAME] [--json]")
            .after_help("Prints branch, source, owner, and pane as columns; --json prints the whole envelope. Exits 1 with pr_owner_unknown when nobody owns the branch."),
        )
        .subcommand(
            leaf(
                "assign",
                PrAssignProjection::arguments(),
                "Record that an agent owns a branch",
            )
            .override_usage("orbix pr assign <branch> <agent> [--json]")
            .after_help("The record is kept per repository under <state_dir>/pr/owners.json. Prints the JSON response."),
        )
        .after_help(
            "Every command acts on the repository of the working directory and talks to GitHub through your own `gh` login; Orbix stores no token. Without --branch, the branch is the checkout's current branch.",
        )
}

pub(super) fn run_pr_command(args: &[String]) -> io::Result<i32> {
    let (id, method, output): (&str, Method, Output) = {
        let operation: Operation = match projection::parse(command(), args, from_matches) {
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
            Operation::Create(mut params) => {
                params.cwd = cwd;
                ("cli:pr:create", Method::PrCreate(params), Output::Json)
            }
            Operation::List(mut params) => {
                params.cwd = cwd;
                let output = if params.json {
                    Output::Json
                } else {
                    Output::Text(list_text)
                };
                ("cli:pr:list", Method::PrList(params), output)
            }
            Operation::View(mut params) => {
                params.cwd = cwd;
                let output = if params.json {
                    Output::Json
                } else {
                    Output::Text(view_text)
                };
                ("cli:pr:view", Method::PrView(params), output)
            }
            Operation::Diff(mut params) => {
                params.cwd = cwd;
                ("cli:pr:diff", Method::PrDiff(params), Output::Json)
            }
            Operation::Checks(mut params) => {
                params.cwd = cwd;
                let output = if params.json {
                    Output::Json
                } else {
                    Output::Text(checks_text)
                };
                ("cli:pr:checks", Method::PrChecks(params), output)
            }
            Operation::Route(mut params) => {
                params.cwd = cwd;
                ("cli:pr:route", Method::PrRoute(params), Output::Json)
            }
            Operation::Merge(mut params) => {
                params.cwd = cwd;
                ("cli:pr:merge", Method::PrMerge(params), Output::Json)
            }
            Operation::Owner(mut params) => {
                params.cwd = cwd;
                let output = if params.json {
                    Output::Json
                } else {
                    Output::Text(owner_text)
                };
                ("cli:pr:owner", Method::PrOwner(params), output)
            }
            Operation::Assign(mut params) => {
                params.cwd = cwd;
                ("cli:pr:assign", Method::PrAssign(params), Output::Json)
            }
        }
    };
    let response = super::send_request(&Request {
        id: id.into(),
        method,
    })?;
    match (output, response.get("error").is_some()) {
        (Output::Text(print), false) => {
            println!("{}", print(&response["result"]));
            Ok(0)
        }
        _ => super::print_response(&response),
    }
}

fn from_matches(matches: &ArgMatches) -> Result<Operation, ParseError> {
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing pr command".into()));
    };
    Ok(match name {
        "create" => Operation::Create(PrCreateProjection::from_matches(matches)?),
        "list" => Operation::List(PrListProjection::from_matches(matches)?),
        "view" => Operation::View(PrViewProjection::from_matches(matches)?),
        "diff" => Operation::Diff(PrDiffProjection::from_matches(matches)?),
        "checks" => Operation::Checks(PrChecksProjection::from_matches(matches)?),
        "route" => Operation::Route(PrRouteProjection::from_matches(matches)?),
        "merge" => Operation::Merge(PrMergeProjection::from_matches(matches)?),
        "owner" => Operation::Owner(PrOwnerProjection::from_matches(matches)?),
        "assign" => Operation::Assign(PrAssignProjection::from_matches(matches)?),
        other => return Err(ParseError::Usage(format!("unknown pr command: {other}"))),
    })
}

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
        serde_json::json!({ "id": "cli:pr", "error": { "code": code, "message": message.to_string() } })
    );
    1
}

fn field(value: &serde_json::Value, key: &str) -> String {
    match &value[key] {
        serde_json::Value::String(text) if text.is_empty() => "-".to_owned(),
        serde_json::Value::String(text) => text.clone(),
        serde_json::Value::Null => "-".to_owned(),
        other => other.to_string(),
    }
}

fn list_text(result: &serde_json::Value) -> String {
    let prs = result["prs"].as_array();
    let Some(prs) = prs.filter(|prs| !prs.is_empty()) else {
        return "no open pull requests".to_owned();
    };
    prs.iter()
        .map(|pr| {
            format!(
                "{}\t{}\t{}\t{}\t{}\t{}",
                field(pr, "number"),
                field(pr, "state"),
                field(pr, "head"),
                field(pr, "base"),
                field(pr, "author"),
                field(pr, "title"),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn view_text(result: &serde_json::Value) -> String {
    let pr = &result["pr"];
    let mut lines = vec![
        format!("number: {}", field(pr, "number")),
        format!("title: {}", field(pr, "title")),
        format!("author: {}", field(pr, "author")),
        format!("url: {}", field(pr, "url")),
        format!("head: {}", field(pr, "head")),
        format!("base: {}", field(pr, "base")),
        format!("state: {}", field(pr, "state")),
        format!("draft: {}", pr["is_draft"].as_bool().unwrap_or_default()),
    ];
    for key in ["head_sha", "additions", "deletions", "changed_files"] {
        if !pr[key].is_null() {
            lines.push(format!("{key}: {}", field(pr, key)));
        }
    }
    lines.join("\n")
}

fn checks_text(result: &serde_json::Value) -> String {
    let checks = result["checks"].as_array();
    let Some(checks) = checks.filter(|checks| !checks.is_empty()) else {
        return "no checks".to_owned();
    };
    let mut lines: Vec<String> = checks
        .iter()
        .map(|check| {
            format!(
                "{}\t{}\t{}\t{}",
                field(check, "bucket"),
                field(check, "state"),
                field(check, "name"),
                field(check, "link"),
            )
        })
        .collect();
    for delivery in result["delivered"].as_array().unwrap_or(&Vec::new()) {
        lines.push(format!(
            "routed\t{}\t{}",
            field(delivery, "agent"),
            field(delivery, "delivery"),
        ));
    }
    lines.join("\n")
}

fn owner_text(result: &serde_json::Value) -> String {
    let owner = &result["owner"];
    let who = match owner["source"].as_str() {
        Some("team") => format!("team:{}", field(owner, "team")),
        _ => field(owner, "agent"),
    };
    format!(
        "{}\t{}\t{}\t{}",
        field(owner, "branch"),
        field(owner, "source"),
        who,
        field(owner, "pane_id"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pr(values: &[&str]) -> Result<Operation, ParseError> {
        let args: Vec<String> = values.iter().map(|value| (*value).to_owned()).collect();
        projection::parse(command(), &args, from_matches)
    }

    #[test]
    fn pr_commands_parse() {
        let Operation::Create(create) = pr(&[
            "create", "--title", "Fix", "--draft", "--base", "dev", "--branch", "feat", "--json",
        ])
        .unwrap() else {
            panic!("create")
        };
        assert_eq!(
            (
                create.title.as_deref(),
                create.draft,
                create.base.as_deref(),
                create.branch.as_deref()
            ),
            (Some("Fix"), true, Some("dev"), Some("feat"))
        );
        assert!(create.json);
        let Operation::List(list) =
            pr(&["list", "--author", "octocat", "--limit", "5", "--json"]).unwrap()
        else {
            panic!("list")
        };
        assert_eq!(
            (list.author.as_deref(), list.limit, list.json),
            (Some("octocat"), Some(5), true)
        );
        let Operation::Checks(checks) =
            pr(&["checks", "--watch", "--timeout", "90s", "--json"]).unwrap()
        else {
            panic!("checks")
        };
        assert!(checks.watch && checks.json && checks.timeout_ms == Some(90_000));
        let Operation::Diff(diff) =
            pr(&["diff", "--team", "backend", "--max-bytes", "1024"]).unwrap()
        else {
            panic!("diff")
        };
        assert_eq!(
            (diff.team.as_deref(), diff.max_bytes, diff.json),
            (Some("backend"), Some(1024), false)
        );
        let Operation::Merge(merge) =
            pr(&["merge", "--squash", "--auto", "--delete-branch"]).unwrap()
        else {
            panic!("merge")
        };
        assert!(merge.squash && merge.auto && merge.delete_branch && !merge.merge);
        let Operation::Assign(assign) = pr(&["assign", "feat/x", "worker"]).unwrap() else {
            panic!("assign")
        };
        assert_eq!(
            (assign.branch.as_str(), assign.agent.as_str()),
            ("feat/x", "worker")
        );
        for values in [
            vec![],
            vec!["bogus"],
            vec!["assign", "only-one"],
            vec!["merge", "--squash", "--merge"],
            vec!["diff", "--to", "a", "--team", "b"],
        ] {
            assert!(pr(&values).is_err(), "{values:?}");
        }
    }

    #[test]
    fn text_output_shapes() {
        let pr = serde_json::json!({"number": 42, "state": "open", "head": "feat", "base": "main", "author": "octocat", "title": "Fix", "url": "https://x/1", "is_draft": false, "head_sha": "abc", "additions": null});
        assert_eq!(
            list_text(&serde_json::json!({"prs": [pr]})),
            "42\topen\tfeat\tmain\toctocat\tFix"
        );
        assert_eq!(
            list_text(&serde_json::json!({"prs": []})),
            "no open pull requests"
        );
        assert_eq!(view_text(&serde_json::json!({"pr": pr})), "number: 42\ntitle: Fix\nauthor: octocat\nurl: https://x/1\nhead: feat\nbase: main\nstate: open\ndraft: false\nhead_sha: abc");
        assert_eq!(
            checks_text(&serde_json::json!({"checks": [
                {"bucket": "fail", "state": "failure", "name": "build", "link": "https://ci/1"},
                {"bucket": "pass", "state": "success", "name": "lint", "link": null}
            ], "delivered": [{"agent": "worker", "delivery": "queued"}]})),
            "fail\tfailure\tbuild\thttps://ci/1\npass\tsuccess\tlint\t-\nrouted\tworker\tqueued"
        );
        assert_eq!(checks_text(&serde_json::json!({"checks": []})), "no checks");
        assert_eq!(
            owner_text(
                &serde_json::json!({"owner": {"branch": "feat", "source": "team", "team": "backend", "agent": null, "pane_id": null}})
            ),
            "feat\tteam\tteam:backend\t-"
        );
        assert_eq!(
            owner_text(
                &serde_json::json!({"owner": {"branch": "feat", "source": "worktree", "team": null, "agent": "worker", "pane_id": "w1:p2"}})
            ),
            "feat\tworktree\tworker\tw1:p2"
        );
    }
}
