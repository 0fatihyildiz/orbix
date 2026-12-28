//! `orbix repo trust|untrust|status`: which repositories Orbix starts agents in without
//! the `[isolation] untrusted_profile` level. An untrusted repository is recorded by its
//! common git directory in `<state_dir>/repo-trust.json`; every other repository is trusted.

use clap::{ArgMatches, Command};

use crate::api::schema::{Method, RepoTargetParams, RepoTargetProjection, Request};
use crate::cli::projection::{self, ParseError};

enum Operation {
    Status(RepoTargetParams),
    Trust(RepoTargetParams),
    Untrust(RepoTargetParams),
}

fn leaf(name: &'static str, about: &'static str) -> Command {
    projection::command(name, RepoTargetProjection::arguments()).about(about)
}

pub(crate) fn command() -> Command {
    Command::new("repo")
        .about("Mark repositories untrusted so their agents run isolated")
        .subcommand_required(true)
        .subcommand(
            leaf(
                "status",
                "Show whether a repository is trusted and which isolation it requires",
            )
            .override_usage("orbix repo status [<PATH>] [--json]")
            .after_help("Trust is keyed by the repository's common git directory, so every worktree of a repository shares it. An unknown repository is trusted: nothing changes for existing checkouts until `orbix repo untrust`."),
        )
        .subcommand(
            leaf("untrust", "Require the untrusted profile's isolation for a repository")
            .override_usage("orbix repo untrust [<PATH>] [--json]")
            .after_help("Agents in an untrusted repository start at `[isolation] untrusted_profile` (container by default) when the caller passes `--isolation inherit`, and an explicit lower level fails with isolation_required. The runtime, image, or launcher must be configured and on PATH, or the start fails with isolation_unavailable instead of running unisolated."),
        )
        .subcommand(
            leaf("trust", "Trust a repository again: any isolation level may start in it")
            .override_usage("orbix repo trust [<PATH>] [--json]"),
        )
}

pub(super) fn run_repo_command(args: &[String]) -> std::io::Result<i32> {
    let operation = match projection::parse(command().bin_name("orbix repo"), args, from_matches) {
        Ok(operation) => operation,
        Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
        Err(ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(ParseError::Io(error)) => return Err(error),
    };
    let (id, verb) = match &operation {
        Operation::Status(_) => ("cli:repo:status", "status"),
        Operation::Trust(_) => ("cli:repo:trust", "trusted"),
        Operation::Untrust(_) => ("cli:repo:untrust", "untrusted"),
    };
    // The repository is the one around the caller's directory, not the server's.
    let params = |mut params: RepoTargetParams| {
        params.path = Some(caller_path(params.path));
        params
    };
    let (json, method) = match operation {
        Operation::Status(p) => (p.json, Method::RepoStatus(params(p))),
        Operation::Trust(p) => (p.json, Method::RepoTrust(params(p))),
        Operation::Untrust(p) => (p.json, Method::RepoUntrust(params(p))),
    };
    let response = super::send_request(&Request {
        id: id.to_owned(),
        method,
    })?;
    if json || response.get("error").is_some() {
        return super::print_response(&response);
    }
    let info = &response["result"]["info"];
    let workdir = {
        let workdir = text(&info["workdir"]);
        if workdir.is_empty() {
            text(&info["path"])
        } else {
            workdir
        }
    };
    if verb == "status" {
        println!(
            "{}\t{}\t{}",
            text(&info["path"]),
            text(&info["trust"]),
            text(&info["required_level"])
        );
    } else {
        println!(
            "{} {} (required isolation {})",
            verb,
            workdir,
            text(&info["required_level"])
        );
    }
    Ok(0)
}

fn caller_path(path: Option<String>) -> String {
    path.unwrap_or_else(|| {
        std::env::current_dir()
            .map(|cwd| cwd.display().to_string())
            .unwrap_or_else(|_| ".".to_string())
    })
}

fn text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        other => other.to_string().trim_matches('"').to_string(),
    }
}

fn from_matches(matches: &ArgMatches) -> Result<Operation, ParseError> {
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing repo command".into()));
    };
    let params = RepoTargetProjection::from_matches(matches)?;
    Ok(match name {
        "status" => Operation::Status(params),
        "trust" => Operation::Trust(params),
        "untrust" => Operation::Untrust(params),
        other => return Err(ParseError::Usage(format!("unknown repo command: {other}"))),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_commands_parse() {
        assert!(matches!(
            parse(&["status"]).unwrap(),
            Operation::Status(RepoTargetParams {
                path: None,
                json: false
            })
        ));
        assert!(matches!(
            parse(&["status", "--json", "~/repo"]).unwrap(),
            Operation::Status(RepoTargetParams {
                path: Some(_),
                json: true
            })
        ));
        assert!(matches!(
            parse(&["trust", "/x"]).unwrap(),
            Operation::Trust(_)
        ));
        assert!(matches!(
            parse(&["untrust"]).unwrap(),
            Operation::Untrust(_)
        ));
        assert!(parse(&[]).is_err());
        assert!(parse(&["bogus"]).is_err());
    }

    fn parse(args: &[&str]) -> Result<Operation, ParseError> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        projection::parse(command().bin_name("orbix repo"), &args, from_matches)
    }
}
