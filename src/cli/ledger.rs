//! `orbix ledger list|summary|add|verify`: what agents spent, by pane, task,
//! kind, model, and day. `add` records a cost for an agent that reports
//! nothing; `verify` walks the ledger's hash chain like `orbix audit verify`
//! and reads the file directly, so it describes the machine it runs on.

use clap::{ArgMatches, Command};

use crate::api::schema::{
    LedgerAddParams, LedgerAddProjection, LedgerListParams, LedgerListProjection,
    LedgerSummaryParams, LedgerSummaryProjection, Method, Request,
};
use crate::cli::projection::{self, ParseError};

const VERIFY_ID: &str = "cli:ledger:verify";
const DEFAULT_LIST: usize = 50;

struct Json {
    json: bool,
}

projection::cli_projection! {
    JsonProjection for Json {
        json => projection::Field::new(false).input(projection::Input::flag("json", |slot, _| { *slot = true; Ok(()) })),
    }
}

enum Operation {
    List(LedgerListParams, bool),
    Summary(LedgerSummaryParams, bool),
    Add(LedgerAddParams, bool),
    Verify(bool),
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
    Command::new("ledger")
        .about("Record and read what agents spend")
        .subcommand_required(true)
        .subcommand(
            leaf(
                "list",
                "List ledger entries, newest last",
                LedgerListProjection::arguments,
            )
            .after_help(
                "Filters combine: --task, --pane, --kind, --model, and --since DATE (YYYY-MM-DD or RFC 3339). Costs are decimal strings.",
            ),
        )
        .subcommand(leaf(
            "summary",
            "Total cost, tokens, and entry counts by task, kind, model, day, or pane",
            LedgerSummaryProjection::arguments,
        ))
        .subcommand(
            leaf(
                "add",
                "Record a cost for an agent that reports nothing",
                LedgerAddProjection::arguments,
            )
            .after_help("The entry is manual, redacts its note, and charges any budget the pane or task belongs to."),
        )
        .subcommand(leaf(
            "verify",
            "Walk the ledger's hash chain; exit 1 on the first edited or missing entry",
            Vec::new,
        ))
}

pub(super) fn run_ledger_command(args: &[String]) -> std::io::Result<i32> {
    let operation = match projection::parse(command().bin_name("orbix ledger"), args, from_matches)
    {
        Ok(operation) => operation,
        Err(ParseError::Clap(error)) => return super::print_clap_error(&error),
        Err(ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(ParseError::Io(error)) => return Err(error),
    };
    if let Operation::Verify(json) = operation {
        return verify(json);
    }
    let (id, method, json) = match operation {
        Operation::List(params, json) => ("cli:ledger:list", Method::LedgerList(params), json),
        Operation::Summary(params, json) => {
            ("cli:ledger:summary", Method::LedgerSummary(params), json)
        }
        Operation::Add(params, json) => ("cli:ledger:add", Method::LedgerAdd(params), json),
        Operation::Verify(_) => unreachable!("handled above"),
    };
    let response = super::send_request(&Request {
        id: id.into(),
        method,
    })?;
    print_response(&response, json)
}

fn from_matches(matches: &ArgMatches) -> Result<Operation, ParseError> {
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing ledger command".into()));
    };
    let json = JsonProjection::from_matches(matches)?.json;
    Ok(match name {
        "list" => Operation::List(LedgerListProjection::from_matches(matches)?, json),
        "summary" => Operation::Summary(LedgerSummaryProjection::from_matches(matches)?, json),
        "add" => Operation::Add(LedgerAddProjection::from_matches(matches)?, json),
        "verify" => Operation::Verify(json),
        other => {
            return Err(ParseError::Usage(format!(
                "unknown ledger command: {other}"
            )))
        }
    })
}

fn verify(json: bool) -> std::io::Result<i32> {
    let path = crate::config::state_dir().join(crate::ledger::LEDGER_FILE_NAME);
    let verification = crate::ledger::verify(&path)?;
    if let Some(broken) = &verification.broken {
        let message = crate::ledger::broken_message(&path, broken);
        if json {
            eprintln!(
                "{}",
                serde_json::json!({
                    "id": VERIFY_ID,
                    "ok": false,
                    "path": path.display().to_string(),
                    "count": verification.count,
                    "error": {"code": "ledger_chain_broken", "message": message},
                })
            );
        } else {
            eprintln!("{message}");
        }
        return Ok(1);
    }
    if json {
        println!(
            "{}",
            serde_json::json!({
                "id": VERIFY_ID,
                "ok": true,
                "path": path.display().to_string(),
                "count": verification.count,
                "first_ts": verification.first_ts,
                "last_ts": verification.last_ts,
            })
        );
    } else {
        println!(
            "ok  {} entries  {}  {}",
            verification.count,
            crate::cli::audit::span_text(&verification),
            path.display()
        );
    }
    Ok(0)
}

fn print_response(response: &serde_json::Value, json: bool) -> std::io::Result<i32> {
    if json || response.get("error").is_some() {
        return super::print_response(response);
    }
    let result = &response["result"];
    match result["type"].as_str() {
        Some("ledger_list") => {
            let entries = result["entries"].as_array().cloned().unwrap_or_default();
            if entries.is_empty() {
                println!("no ledger entries");
                return Ok(0);
            }
            println!(
                "{:<8} {:<24} {:<8} {:<10} {:<22} {:<16} {:>10} {:>11}  note",
                "id", "time", "source", "pane", "agent/model", "task", "usd", "tokens in/out"
            );
            let skip = entries.len().saturating_sub(DEFAULT_LIST);
            for entry in entries.iter().skip(skip) {
                println!("{}", format_entry(entry));
            }
            if skip > 0 {
                eprintln!("{skip} older entries not shown; use --json or a filter");
            }
        }
        Some("ledger_summary") => {
            let summary = &result["summary"];
            println!(
                "{:<28} {:>8} {:>12} {:>12} {:>13}",
                format!("by {}", summary["by"].as_str().unwrap_or_default()),
                "entries",
                "usd",
                "tokens in",
                "tokens out"
            );
            for group in summary["groups"].as_array().cloned().unwrap_or_default() {
                println!("{}", format_group(&group));
            }
            let total = &summary["total"];
            let total = serde_json::json!({
                "key": "total",
                "entries": total["entries"],
                "cost_usd": total["cost_usd"],
                "tokens_in": total["tokens_in"],
                "tokens_out": total["tokens_out"],
            });
            println!("{}", format_group(&total));
        }
        Some("ledger_added") => {
            let entry = &result["entry"];
            println!(
                "{}  {} usd  {}",
                entry["id"].as_str().unwrap_or_default(),
                entry["cost_usd"].as_str().unwrap_or_default(),
                entry["task"].as_str().unwrap_or("-")
            );
        }
        _ => return super::print_response(response),
    }
    Ok(0)
}

fn format_group(group: &serde_json::Value) -> String {
    format!(
        "{:<28} {:>8} {:>12} {:>12} {:>13}",
        group["key"].as_str().unwrap_or("total"),
        group["entries"].as_u64().unwrap_or_default(),
        group["cost_usd"].as_str().unwrap_or_default(),
        group["tokens_in"].as_u64().unwrap_or_default(),
        group["tokens_out"].as_u64().unwrap_or_default()
    )
}

fn format_entry(entry: &serde_json::Value) -> String {
    let agent = match (
        entry["agent"].as_str().or(entry["kind"].as_str()),
        entry["model"].as_str(),
    ) {
        (Some(agent), Some(model)) if !model.is_empty() => format!("{agent}/{model}"),
        (Some(agent), _) => agent.to_owned(),
        (None, Some(model)) => model.to_owned(),
        _ => String::from("-"),
    };
    let tokens = match (entry["tokens_in"].as_u64(), entry["tokens_out"].as_u64()) {
        (Some(input), Some(output)) => format!("{input}/{output}"),
        (Some(input), None) => input.to_string(),
        _ => String::from("-"),
    };
    format!(
        "{:<8} {:<24} {:<8} {:<10} {:<22} {:<16} {:>10} {:>11}  {}",
        entry["id"].as_str().unwrap_or_default(),
        timestamp(entry["ts"].as_u64().unwrap_or_default()),
        entry["source"].as_str().unwrap_or_default(),
        entry["pane_id"].as_str().unwrap_or("-"),
        agent,
        entry["task"].as_str().unwrap_or("-"),
        entry["cost_usd"].as_str().unwrap_or_default(),
        tokens,
        entry["note"].as_str().unwrap_or("")
    )
}

fn timestamp(unix_ms: u64) -> String {
    time::OffsetDateTime::from_unix_timestamp(i64::try_from(unix_ms / 1000).unwrap_or(i64::MAX))
        .ok()
        .and_then(|at| {
            at.format(&time::format_description::well_known::Rfc3339)
                .ok()
        })
        .unwrap_or_else(|| unix_ms.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse_args(args: &[&str]) -> Result<Operation, ParseError> {
        let args: Vec<String> = args.iter().map(|arg| (*arg).to_owned()).collect();
        projection::parse(
            command().bin_name("orbix ledger"),
            &args,
            super::from_matches,
        )
    }

    #[test]
    fn ledger_commands_parse() {
        assert!(matches!(
            parse_args(&["add", "--cost", "0.42", "--tokens-in", "10", "--task", "r1"]).unwrap(),
            Operation::Add(LedgerAddParams { cost, tokens_in: Some(10), task, .. }, false)
                if cost.to_decimal() == "0.42" && task.as_deref() == Some("r1")
        ));
        assert!(matches!(
            parse_args(&["list", "--task", "r1", "--since", "2026-12-28", "--json"]).unwrap(),
            Operation::List(LedgerListParams { task, since, pane_id: None, .. }, true)
                if task.as_deref() == Some("r1") && since.as_deref() == Some("2026-12-28")
        ));
        assert!(matches!(
            parse_args(&["summary", "--by", "day"]).unwrap(),
            Operation::Summary(
                LedgerSummaryParams {
                    by: crate::api::schema::LedgerGroupBy::Day,
                    ..
                },
                false
            )
        ));
        assert!(matches!(
            parse_args(&["verify", "--json"]).unwrap(),
            Operation::Verify(true)
        ));
        assert!(parse_args(&["add"]).is_err());
        assert!(parse_args(&["add", "--cost", "x"]).is_err());
        assert!(parse_args(&["summary", "--by", "hour"]).is_err());
        assert!(parse_args(&["bogus"]).is_err());
    }

    #[test]
    fn text_output_shows_costs_as_decimals() {
        let entry = serde_json::json!({
            "id": "c7", "ts": 0, "source": "hook", "pane_id": "w1:p2", "agent": "codex",
            "model": "gpt-5.1", "task": "r3", "cost_usd": "0.42", "tokens_in": 100,
            "tokens_out": 50, "note": "token=[redacted]",
        });
        let line = format_entry(&entry);
        assert!(line.contains("codex/gpt-5.1"), "{line}");
        assert!(line.contains("0.42"));
        assert!(line.contains("100/50"));
        assert!(line.contains("token=[redacted]"));
        let group = serde_json::json!({"key": "r3", "entries": 2, "cost_usd": "1.01", "tokens_in": 10, "tokens_out": 5});
        let line = format_group(&group);
        assert_eq!(
            line,
            format!("{:<28} {:>8} {:>12} {:>12} {:>13}", "r3", 2, "1.01", 10, 5)
        );
    }
}
