//! `orbix record start|stop|status`: opt-in asciinema v2 casts of a pane. The
//! server owns the recorder, so a cast keeps going with no client attached and
//! ends when the pane closes or the server stops.

use clap::{ArgMatches, Command};

use crate::api::schema::{
    EmptyParams, Method, RecordStartParams, RecordStartProjection, RecordStopParams,
    RecordStopProjection, Request,
};
use crate::cli::projection::{self, ParseError};

struct Json {
    json: bool,
}

projection::cli_projection! {
    JsonProjection for Json {
        json => projection::Field::new(false).input(projection::Input::flag("json", |slot, _| { *slot = true; Ok(()) })),
    }
}

enum Operation {
    Start(RecordStartParams, bool),
    Stop(RecordStopParams, bool),
    Status(bool),
}

fn leaf(
    name: &'static str,
    about: &'static str,
    arguments: impl FnOnce() -> Vec<clap::Arg>,
) -> Command {
    let mut all = JsonProjection::arguments();
    all.extend(arguments());
    projection::command(name, all).about(about)
}

pub(crate) fn command() -> Command {
    Command::new("record")
        .about("Record panes as asciinema v2 casts")
        .subcommand_required(true)
        .subcommand(
            leaf(
                "start",
                "Start recording a pane to a .cast file",
                RecordStartProjection::arguments,
            )
            .after_help(
                "The file is created private (0600 on Linux and macOS; the folder's permissions on Windows) and never overwritten. Typed input is recorded only with --input.",
            ),
        )
        .subcommand(
            leaf(
                "stop",
                "Stop recording a pane, or every pane with --all",
                RecordStopProjection::arguments,
            ),
        )
        .subcommand(leaf(
            "status",
            "List panes being recorded and the size of each cast",
            Vec::new,
        ))
}

pub(super) fn run_record_command(args: &[String]) -> std::io::Result<i32> {
    let operation = match projection::parse(command().bin_name("orbix record"), args, from_matches)
    {
        Ok(operation) => operation,
        Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
        Err(ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(ParseError::Io(error)) => return Err(error),
    };
    match operation {
        Operation::Start(params, json) => {
            let response = super::send_request(&Request {
                id: "cli:record:start".into(),
                method: Method::RecordStart(params),
            })?;
            print_recording_response(&response, json, |recording| {
                recording["path"].as_str().unwrap_or_default().to_owned()
            })
        }
        Operation::Stop(params, json) => {
            let response = super::send_request(&Request {
                id: "cli:record:stop".into(),
                method: Method::RecordStop(params),
            })?;
            print_recordings_response(&response, json)
        }
        Operation::Status(json) => {
            let response = super::send_request(&Request {
                id: "cli:record:status".into(),
                method: Method::RecordStatus(EmptyParams::default()),
            })?;
            print_recordings_response(&response, json)
        }
    }
}

fn from_matches(matches: &ArgMatches) -> Result<Operation, ParseError> {
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing record command".into()));
    };
    let json = JsonProjection::from_matches(matches)?.json;
    Ok(match name {
        "start" => {
            let mut params = RecordStartProjection::from_matches(matches)?;
            // A relative path means "next to me", not next to the server.
            params.path = params.path.take().map(absolute_from_cli).transpose()?;
            Operation::Start(params, json)
        }
        "stop" => Operation::Stop(RecordStopProjection::from_matches(matches)?, json),
        "status" => Operation::Status(json),
        other => {
            return Err(ParseError::Usage(format!(
                "unknown record command: {other}"
            )))
        }
    })
}

fn absolute_from_cli(path: String) -> std::io::Result<String> {
    let candidate = std::path::PathBuf::from(&path);
    if candidate.is_absolute() || path.starts_with('~') {
        return Ok(path);
    }
    Ok(std::env::current_dir()?
        .join(candidate)
        .display()
        .to_string())
}

fn print_recording_response(
    response: &serde_json::Value,
    json: bool,
    text: impl FnOnce(&serde_json::Value) -> String,
) -> std::io::Result<i32> {
    if json || response.get("error").is_some() {
        return super::print_response(response);
    }
    println!("{}", text(&response["result"]["recording"]));
    Ok(0)
}

fn print_recordings_response(response: &serde_json::Value, json: bool) -> std::io::Result<i32> {
    if json || response.get("error").is_some() {
        return super::print_response(response);
    }
    let Some(recordings) = response["result"]["recordings"].as_array() else {
        return Err(std::io::Error::other("record response had no recordings"));
    };
    if recordings.is_empty() {
        println!("no recordings");
        return Ok(0);
    }
    for recording in recordings {
        let mut line = format!(
            "{}\t{}\t{}\t{}",
            recording["state"].as_str().unwrap_or_default(),
            recording["pane_id"].as_str().unwrap_or_default(),
            recording["size_bytes"].as_u64().unwrap_or_default(),
            recording["path"].as_str().unwrap_or_default(),
        );
        if let Some(error) = recording["error"].as_str() {
            line.push('\t');
            line.push_str(error);
        }
        println!("{line}");
    }
    Ok(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Operation, ParseError> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        projection::parse(
            command().bin_name("orbix record"),
            &args,
            super::from_matches,
        )
    }

    #[test]
    fn record_commands_parse() {
        assert!(matches!(
            parse_args(&["start", "--pane", "w1:p2", "--input"]).unwrap(),
            Operation::Start(RecordStartParams { pane_id, path: None, input: true }, false)
                if pane_id.as_deref() == Some("w1:p2")
        ));
        assert!(matches!(
            parse_args(&["start", "--path", "/tmp/a.cast", "--json"]).unwrap(),
            Operation::Start(RecordStartParams { path: Some(path), .. }, true) if path == "/tmp/a.cast"
        ));
        assert!(matches!(
            parse_args(&["stop", "--all"]).unwrap(),
            Operation::Stop(
                RecordStopParams {
                    pane_id: None,
                    all: true
                },
                false
            )
        ));
        assert!(matches!(
            parse_args(&["stop", "--pane", "w1:p2"]).unwrap(),
            Operation::Stop(RecordStopParams { pane_id, all: false }, false)
                if pane_id.as_deref() == Some("w1:p2")
        ));
        assert!(matches!(
            parse_args(&["status", "--json"]).unwrap(),
            Operation::Status(true)
        ));
        assert!(parse_args(&["stop", "--pane", "w1:p2", "--all"]).is_err());
        assert!(parse_args(&["bogus"]).is_err());
    }

    #[test]
    fn relative_paths_resolve_against_the_cli_cwd() {
        let absolute = absolute_from_cli("/abs/a.cast".into()).unwrap();
        assert_eq!(absolute, "/abs/a.cast");
        assert_eq!(absolute_from_cli("~/a.cast".into()).unwrap(), "~/a.cast");
        let relative = absolute_from_cli("rel/a.cast".into()).unwrap();
        assert!(
            std::path::Path::new(&relative).is_absolute() && relative.ends_with("rel/a.cast"),
            "{relative}"
        );
    }
}
