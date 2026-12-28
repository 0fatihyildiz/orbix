//! `orbix isolation status`: what this host can provide for every isolation level,
//! and whether the repository around the caller trusts its agents.

use clap::{ArgMatches, Command};

use crate::api::schema::{IsolationStatusParams, IsolationStatusProjection, Method, Request};
use crate::cli::projection::{self, ParseError};

fn command() -> Command {
    projection::command(
        "status",
        IsolationStatusProjection::arguments(),
    )
    .about("Report which isolation levels this host can provide")
    .override_usage("orbix isolation status [--json]")
    .after_help("Orbix records and enforces an isolation level as launch policy; it sandboxes nothing itself. `agent-sandbox` switches on the agent's own sandbox, `container` and `microvm` wrap the launch in a runtime the host provides, and `worktree` is a checkout, not a boundary. A level listed as unavailable fails `agent start` and `agent spawn` with isolation_unavailable; nothing is downgraded.")
}

pub(crate) fn group() -> Command {
    Command::new("isolation")
        .about("Inspect the isolation levels this host can provide")
        .subcommand_required(true)
        .subcommand(command())
}

pub(super) fn run_isolation_command(args: &[String]) -> std::io::Result<i32> {
    let params = match projection::parse(group().bin_name("orbix isolation"), args, from_matches) {
        Ok(params) => params,
        Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
        Err(ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(ParseError::Io(error)) => return Err(error),
    };
    status(params)
}

fn from_matches(matches: &ArgMatches) -> Result<IsolationStatusParams, ParseError> {
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing isolation command".to_owned()));
    };
    match name {
        "status" => IsolationStatusProjection::from_matches(matches),
        other => Err(ParseError::Usage(format!(
            "unknown isolation command: {other}"
        ))),
    }
}

fn status(params: IsolationStatusParams) -> std::io::Result<i32> {
    let json = params.json;
    // The repository is the caller's, not the server's.
    let mut params = params;
    params.cwd = Some(
        std::env::current_dir()
            .map(|cwd| cwd.display().to_string())
            .unwrap_or_else(|_| ".".to_string()),
    );
    let response = super::send_request(&Request {
        id: "cli:isolation:status".to_owned(),
        method: Method::IsolationStatus(params),
    })?;
    if json || response.get("error").is_some() {
        return super::print_response(&response);
    }
    print_status(&response["result"]["status"])
}

fn print_status(status: &serde_json::Value) -> std::io::Result<i32> {
    let Some(levels) = status["levels"].as_array() else {
        return Err(std::io::Error::other(
            "isolation status response had no levels",
        ));
    };
    println!(
        "isolation levels (profile: {})",
        text(&status["untrusted_profile"])
    );
    for level in levels {
        let state = if level["available"] == true {
            "available"
        } else {
            "unavailable"
        };
        let detail = level["refusal"]["reason"].as_str().unwrap_or_default();
        let suffix = if detail.is_empty() {
            String::new()
        } else {
            format!(": {detail}")
        };
        println!(
            "  {}\t{}\t{}{}",
            text(&level["level"]),
            state,
            remedies(&level["refusal"]["remedies"]),
            suffix
        );
    }
    println!("agent sandboxes (vendor-documented)");
    for kind in status["agent_sandboxes"].as_array().unwrap_or(&Vec::new()) {
        let state = if kind["available"] == true {
            "available"
        } else {
            "unavailable"
        };
        println!(
            "  {}\t{}\t{}",
            text(&kind["kind"]),
            state,
            text(&kind["refusal"]["reason"])
        );
    }
    println!("programs on PATH");
    for tool in status["tools"].as_array().unwrap_or(&Vec::new()) {
        println!(
            "  {}\t{}\t{}\t{}",
            tool["state"].as_str().unwrap_or_default(),
            tool_name(&text(&tool["path"])),
            text(&tool["version"]),
            text(&tool["path"])
        );
    }
    let repository = &status["repository"];
    println!(
        "repository {}\t{}\trequired isolation {}",
        text(&repository["path"]),
        text(&repository["trust"]),
        text(&repository["required_level"])
    );
    if let Some(common_dir) = repository["common_dir"].as_str() {
        println!("  git common dir\t{common_dir}");
    }
    Ok(0)
}

fn text(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => String::new(),
        other => other.to_string().trim_matches('"').to_string(),
    }
}

fn remedies(value: &serde_json::Value) -> String {
    value
        .as_array()
        .map(|remedies| {
            remedies
                .iter()
                .filter_map(|remedy| remedy.as_str())
                .collect::<Vec<_>>()
                .join("; ")
        })
        .unwrap_or_default()
}

fn tool_name(path: &str) -> String {
    std::path::Path::new(path)
        .file_name()
        .map(|name| name.to_string_lossy().to_string())
        .unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_parses_with_and_without_json() {
        let params: IsolationStatusParams =
            parse(&["status", "--json"]).expect("status --json parses");
        assert!(params.json);
        assert_eq!(params.cwd, None);
        let params: IsolationStatusParams = parse(&["status"]).expect("status parses");
        assert!(!params.json);
        assert!(parse(&[]).is_err(), "a subcommand is required");
        assert!(parse(&["bogus"]).is_err());
    }

    fn parse(args: &[&str]) -> Result<IsolationStatusParams, ParseError> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        projection::parse(group().bin_name("orbix isolation"), &args, from_matches)
    }
}
