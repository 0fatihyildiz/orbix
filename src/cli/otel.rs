//! `orbix otel status`: the export configuration with headers redacted, and
//! what became of every record the server handed to its exporter.

use clap::{ArgMatches, Command};

use crate::api::schema::{Method, OtelStatusParams, OtelStatusProjection, Request};
use crate::cli::projection::{self, ParseError};

pub(crate) fn command() -> Command {
    Command::new("otel")
        .about("OpenTelemetry export, off until [otel] endpoint is set")
        .subcommand_required(true)
        .subcommand(
            projection::command("status", OtelStatusProjection::arguments())
                .about("Show the export configuration (headers redacted) and counters"),
        )
}

pub(super) fn run_otel_command(args: &[String]) -> std::io::Result<i32> {
    let params = match projection::parse(
        command().bin_name("orbix otel"),
        args,
        |matches: &ArgMatches| {
            let Some((name, matches)) = matches.subcommand() else {
                return Err(ParseError::Usage("missing otel command".into()));
            };
            match name {
                "status" => OtelStatusProjection::from_matches(matches),
                other => Err(ParseError::Usage(format!("unknown otel command: {other}"))),
            }
        },
    ) {
        Ok(params) => params,
        Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
        Err(ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(ParseError::Io(error)) => return Err(error),
    };
    let json = params.json;
    let response = super::send_request(&Request {
        id: "cli:otel:status".into(),
        method: Method::OtelStatus(OtelStatusParams { json }),
    })?;
    print_status(&response, json)
}

fn print_status(response: &serde_json::Value, json: bool) -> std::io::Result<i32> {
    if json || response.get("error").is_some() {
        return super::print_response(response);
    }
    println!("{}", status_text(&response["result"]["status"]));
    Ok(0)
}

/// The text `orbix otel status` prints: configuration, then counters.
fn status_text(status: &serde_json::Value) -> String {
    let mut lines = Vec::new();
    if status["enabled"].as_bool() != Some(true) {
        lines.push(format!(
            "export off  endpoint {}",
            status["endpoint"].as_str().unwrap_or("unset")
        ));
    } else {
        lines.push(format!(
            "export on   {}  protocol {}  service.name {}",
            status["endpoint"].as_str().unwrap_or_default(),
            status["protocol"].as_str().unwrap_or_default(),
            status["service_name"].as_str().unwrap_or_default()
        ));
        lines.push(format!(
            "  signals   {}",
            status["export"]
                .as_array()
                .map(|items| {
                    items
                        .iter()
                        .filter_map(|v| v.as_str())
                        .collect::<Vec<_>>()
                        .join(", ")
                })
                .unwrap_or_default()
        ));
        let headers: Vec<String> = status["headers"]
            .as_object()
            .map(|headers| {
                headers
                    .iter()
                    .map(|(name, value)| format!("{name}: {}", value.as_str().unwrap_or_default()))
                    .collect()
            })
            .unwrap_or_default();
        if !headers.is_empty() {
            lines.push(format!("  headers   {}", headers.join("; ")));
        }
    }
    let counters = &status["counters"];
    lines.push(format!(
        "  batches   {} sent  {} failed  {} posts  events {} dropped  {} queued",
        counters["sent"].as_u64().unwrap_or_default(),
        counters["failed"].as_u64().unwrap_or_default(),
        counters["posts"].as_u64().unwrap_or_default(),
        counters["dropped"].as_u64().unwrap_or_default(),
        counters["queued"].as_u64().unwrap_or_default()
    ));
    lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<OtelStatusParams, ParseError> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        projection::parse(command().bin_name("orbix otel"), &args, |matches| {
            let Some((name, matches)) = matches.subcommand() else {
                return Err(ParseError::Usage("missing otel command".into()));
            };
            match name {
                "status" => OtelStatusProjection::from_matches(matches),
                other => Err(ParseError::Usage(format!("unknown otel command: {other}"))),
            }
        })
    }

    #[test]
    fn otel_status_parses_json_flag_only() {
        assert!(parse(&["status", "--json"]).unwrap().json);
        assert!(!parse(&["status"]).unwrap().json);
        assert!(parse(&["status", "--endpoint", "x"]).is_err());
        assert!(parse(&["flush"]).is_err());
        assert!(parse(&[]).is_err());
    }

    #[test]
    fn status_text_shows_the_config_and_counters_with_headers_redacted() {
        let status = serde_json::json!({
            "enabled": true, "endpoint": "https://otel.example:4318", "protocol": "otlp-http/json",
            "service_name": "orbix", "headers": {"authorization": "[redacted]"},
            "export": ["ledger", "audit", "tasks"],
            "counters": {"sent": 3, "failed": 1, "dropped": 2, "posts": 4, "queued": 0}
        });
        let text = status_text(&status);
        assert!(
            text.contains("export on   https://otel.example:4318"),
            "{text}"
        );
        assert!(
            text.contains("headers   authorization: [redacted]"),
            "{text}"
        );
        assert!(
            text.contains("3 sent  1 failed  4 posts  events 2 dropped  0 queued"),
            "{text}"
        );
        let off = status_text(&serde_json::json!({"enabled": false, "counters": {}}));
        assert!(off.contains("export off  endpoint unset"), "{off}");
    }
}
