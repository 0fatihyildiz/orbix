//! `orbix token create|list|revoke`: scoped api tokens. A token is printed
//! once, by the `create` that made it; the server keeps only its digest.

use clap::{ArgMatches, Command};

use crate::api::schema::{EmptyParams, Method, Request, TokenCreateParams, TokenCreateProjection};
use crate::cli::projection::{self, ParseError};

enum Operation {
    Create(TokenCreateParams),
    List(bool),
    Revoke { id: String, json: bool },
}

struct List {
    json: bool,
}

struct Revoke {
    id: String,
    json: bool,
}

projection::cli_projection! {
    ListProjection for List {
        json => projection::Field::new(false).input(projection::Input::flag("json", |slot, _| { *slot = true; Ok(()) })),
    }
}

projection::cli_projection! {
    RevokeProjection for Revoke {
        id => projection::Field::new(String::new()).input(projection::Input::positional("id", 0, |slot, value| {
            *slot = value.to_owned();
            Ok(())
        })),
        json => projection::Field::new(false).input(projection::Input::flag("json", |slot, _| { *slot = true; Ok(()) })),
    }
}

fn leaf(name: &'static str, arguments: Vec<clap::Arg>, about: &'static str) -> Command {
    projection::command(name, arguments).about(about)
}

pub(crate) fn command() -> Command {
    Command::new("token")
        .about("Create, list, and revoke scoped api tokens")
        .subcommand_required(true)
        .subcommand(
            leaf(
                "create",
                TokenCreateProjection::arguments(),
                "Create a token and print it once",
            )
            .override_usage("orbix token create --grants read[,write,...] [--workspace ID] [--team TEAM] [--ttl DURATION] [--name LABEL] [--json]")
            .after_help("Send the token as ORBIX_TOKEN; every request then carries it in the auth field and may do exactly what its grants allow, within its scope. Tokens are stored as digests in the state directory; a lost token is revoked and replaced."),
        )
        .subcommand(leaf("list", ListProjection::arguments(), "List tokens"))
        .subcommand(
            leaf(
                "revoke",
                RevokeProjection::arguments(),
                "Revoke a token by id",
            )
            .override_usage("orbix token revoke <ID> [--json]"),
        )
}

pub(super) fn run_token_command(args: &[String]) -> std::io::Result<i32> {
    let operation = match projection::parse(command().bin_name("orbix token"), args, from_matches) {
        Ok(operation) => operation,
        Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
        Err(ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(ParseError::Io(error)) => return Err(error),
    };
    match operation {
        Operation::Create(params) => create(params),
        Operation::List(json) => {
            let response = super::send_request(&Request {
                id: "cli:token:list".into(),
                method: Method::TokenList(EmptyParams::default()),
            })?;
            if json || response.get("error").is_some() {
                return super::print_response(&response);
            }
            print_list(&response["result"]["tokens"])
        }
        Operation::Revoke { id, json } => {
            let response = super::send_request(&Request {
                id: "cli:token:revoke".into(),
                method: Method::TokenRevoke(crate::api::schema::TokenTarget { id }),
            })?;
            if json || response.get("error").is_some() {
                return super::print_response(&response);
            }
            println!(
                "revoked token {} ({})",
                response["result"]["token"]["id"]
                    .as_str()
                    .unwrap_or_default(),
                response["result"]["token"]["name"]
                    .as_str()
                    .unwrap_or("unnamed")
            );
            Ok(0)
        }
    }
}

fn from_matches(matches: &ArgMatches) -> Result<Operation, ParseError> {
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing token command".into()));
    };
    Ok(match name {
        "create" => Operation::Create(TokenCreateProjection::from_matches(matches)?),
        "list" => Operation::List(ListProjection::from_matches(matches)?.json),
        "revoke" => {
            let revoke = RevokeProjection::from_matches(matches)?;
            Operation::Revoke {
                id: revoke.id,
                json: revoke.json,
            }
        }
        other => return Err(ParseError::Usage(format!("unknown token command: {other}"))),
    })
}

fn create(params: TokenCreateParams) -> std::io::Result<i32> {
    let json = params.json;
    let response = super::send_request(&Request {
        id: "cli:token:create".into(),
        method: Method::TokenCreate(params),
    })?;
    if response.get("error").is_some() {
        return super::print_response(&response);
    }
    if json {
        return super::print_response(&response);
    }
    let Some(token) = response["result"]["token"].as_str() else {
        return Err(std::io::Error::other(
            "token create response did not include the token",
        ));
    };
    // The token goes to stdout alone so a script can capture it; everything
    // else is guidance on stderr.
    println!("{token}");
    eprintln!(
        "token {} created with grants {}. It is shown only once: store it now, or revoke it with `orbix token revoke {}`.",
        response["result"]["info"]["id"].as_str().unwrap_or_default(),
        response["result"]["info"]["grants"]
            .as_array()
            .map(|grants| grants
                .iter()
                .filter_map(|grant| grant.as_str())
                .collect::<Vec<_>>()
                .join(", "))
            .unwrap_or_default(),
        response["result"]["info"]["id"].as_str().unwrap_or_default(),
    );
    Ok(0)
}

fn print_list(tokens: &serde_json::Value) -> std::io::Result<i32> {
    let Some(tokens) = tokens.as_array() else {
        return Err(std::io::Error::other("token list response had no tokens"));
    };
    if tokens.is_empty() {
        println!("no tokens");
        return Ok(0);
    }
    for token in tokens {
        let grants = token["grants"]
            .as_array()
            .map(|grants| {
                grants
                    .iter()
                    .filter_map(|grant| grant.as_str())
                    .collect::<Vec<_>>()
                    .join(",")
            })
            .unwrap_or_default();
        let scope = match (token["workspace_id"].as_str(), token["team"].as_str()) {
            (Some(workspace), Some(team)) => format!("workspace {workspace}, team {team}"),
            (Some(workspace), None) => format!("workspace {workspace}"),
            (None, Some(team)) => format!("team {team}"),
            (None, None) => String::from("all"),
        };
        let lifetime = if token["revoked_at"].is_u64() {
            "revoked".to_string()
        } else {
            match token["expires_at"].as_u64() {
                Some(expires) => format!("expires {expires}"),
                None => "never expires".to_string(),
            }
        };
        println!(
            "{}\t{}\t{}\t{}\t{}",
            token["id"].as_str().unwrap_or_default(),
            token["name"].as_str().unwrap_or("-"),
            grants,
            scope,
            lifetime,
        );
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_commands_parse() {
        assert!(matches!(
            parse_args(&[
                "create",
                "--grants",
                "read,write",
                "--ttl",
                "7d",
                "--name",
                "ci"
            ])
            .unwrap(),
            Operation::Create(_)
        ));
        assert!(matches!(
            parse_args(&["list", "--json"]).unwrap(),
            Operation::List(true)
        ));
        assert!(matches!(
            parse_args(&["revoke", "tabc"]).unwrap(),
            Operation::Revoke { id, json: false } if id == "tabc"
        ));
        assert!(parse_args(&["create"]).is_err(), "--grants is required");
        assert!(parse_args(&["create", "--grants", "read", "--ttl", "forever"]).is_err());
        assert!(parse_args(&["bogus"]).is_err());
    }

    fn parse_args(args: &[&str]) -> Result<Operation, ParseError> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        projection::parse(
            command().bin_name("orbix token"),
            &args,
            super::from_matches,
        )
    }
}
