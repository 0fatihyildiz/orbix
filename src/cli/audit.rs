//! `orbix audit tail|verify|status`: read the hash-chained journal the server
//! keeps under the state directory. The commands read the file directly, so
//! they describe the machine they run on, not a `--machine` target.

use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::security::audit::{self, Record, Verification};

const VERIFY_ID: &str = "cli:audit:verify";
const DEFAULT_TAIL_LINES: usize = 20;
const USAGE: &str = "usage: orbix audit tail [-n N] [--json] | verify [--json] | status [--json]";

pub(super) fn run_audit_command(args: &[String]) -> std::io::Result<i32> {
    if crate::cli::target::is_remote() {
        eprintln!(
            "error: `orbix audit` reads the local state directory; run it on the machine that keeps the journal"
        );
        return Ok(2);
    }
    let Some(subcommand) = args.first().map(String::as_str) else {
        eprintln!("{USAGE}");
        return Ok(2);
    };
    match subcommand {
        "tail" => tail(&args[1..]),
        "verify" => verify(&args[1..]),
        "status" => status(&args[1..]),
        "help" | "--help" | "-h" => {
            eprintln!("{USAGE}");
            eprintln!();
            eprintln!("  tail    print the last N journal records (default {DEFAULT_TAIL_LINES})");
            eprintln!("  verify  walk the hash chain; exit 1 with audit_chain_broken at the first bad record");
            eprintln!("  status  show the journal path, size, and last record");
            eprintln!();
            eprintln!("  --json  print JSON");
            Ok(0)
        }
        _ => {
            eprintln!("{USAGE}");
            Ok(2)
        }
    }
}

fn journal_path() -> PathBuf {
    crate::config::state_dir().join(audit::JOURNAL_FILE_NAME)
}

struct Flags {
    limit: Option<usize>,
    json: bool,
}

fn parse_flags(args: &[String], allow_limit: bool) -> Result<Flags, String> {
    let mut flags = Flags {
        limit: None,
        json: false,
    };
    let mut index = 0;
    while let Some(arg) = args.get(index) {
        match arg.as_str() {
            "--json" if !flags.json => flags.json = true,
            "-n" | "--lines" if allow_limit && index + 1 < args.len() => {
                index += 1;
                let value = args[index]
                    .parse::<usize>()
                    .map_err(|_| format!("invalid value for {}: {}", arg, args[index]))?;
                if value == 0 || value > MAX_TAIL_LINES {
                    return Err(format!("{} must be between 1 and {MAX_TAIL_LINES}", arg));
                }
                flags.limit = Some(value);
            }
            "--json" => return Err("--json can only be specified once".into()),
            "-n" | "--lines" if !allow_limit => return Err(format!("unknown option: {arg}")),
            "-n" | "--lines" => return Err(format!("missing value for {arg}")),
            other => return Err(format!("unknown option: {other}")),
        }
        index += 1;
    }
    Ok(flags)
}

const MAX_TAIL_LINES: usize = 10_000;

fn usage_error(error: String) -> std::io::Result<i32> {
    eprintln!("error: {error}");
    eprintln!("{USAGE}");
    Ok(2)
}

fn tail(args: &[String]) -> std::io::Result<i32> {
    let flags = match parse_flags(args, true) {
        Ok(flags) => flags,
        Err(error) => return usage_error(error),
    };
    let path = journal_path();
    let records = audit::tail(&path, flags.limit.unwrap_or(DEFAULT_TAIL_LINES))?;
    if flags.json {
        println!("{}", serde_json::to_string(&records)?);
    } else if records.is_empty() {
        println!("no audit records at {}", path.display());
    } else {
        for record in &records {
            println!("{}", format_record(record));
        }
    }
    Ok(0)
}

fn verify(args: &[String]) -> std::io::Result<i32> {
    let flags = match parse_flags(args, false) {
        Ok(flags) => flags,
        Err(error) => return usage_error(error),
    };
    let path = journal_path();
    let verification = audit::verify(&path)?;
    if let Some(broken) = &verification.broken {
        let message = format!(
            "audit chain broken at record {}: {}",
            broken.seq, broken.reason
        );
        if flags.json {
            eprintln!(
                "{}",
                serde_json::to_string(&VerifyReport::broken(
                    VERIFY_ID,
                    &path,
                    &verification,
                    &message
                ))?
            );
        } else {
            eprintln!("audit chain broken: {message}");
            eprintln!("journal: {}", path.display());
        }
        return Ok(1);
    }
    if flags.json {
        println!(
            "{}",
            serde_json::to_string(&VerifyReport::ok(VERIFY_ID, &path, &verification))?
        );
    } else {
        println!(
            "ok  {} records  {}  {}",
            verification.count,
            span(&verification),
            path.display()
        );
    }
    Ok(0)
}

fn status(args: &[String]) -> std::io::Result<i32> {
    let flags = match parse_flags(args, false) {
        Ok(flags) => flags,
        Err(error) => return usage_error(error),
    };
    let path = journal_path();
    let status = audit::status(&path)?;
    let report = StatusReport {
        id: "cli:audit:status".to_owned(),
        path: path.display().to_string(),
        exists: status.is_some(),
        size_bytes: status.as_ref().map(|status| status.size_bytes),
        records: status.as_ref().map(|status| status.records),
        last_seq: status
            .as_ref()
            .and_then(|status| status.last.as_ref())
            .map(|record| record.body.seq),
        last_ts: status
            .as_ref()
            .and_then(|status| status.last.as_ref())
            .map(|record| record.body.ts),
        last_method: status
            .as_ref()
            .and_then(|status| status.last.as_ref())
            .map(|record| record.body.method.clone()),
    };
    if flags.json {
        println!("{}", serde_json::to_string(&report)?);
    } else if report.exists {
        println!(
            "{} records  {} bytes  last {} {}  {}",
            report.records.unwrap_or_default(),
            report.size_bytes.unwrap_or_default(),
            report.last_seq.unwrap_or_default(),
            timestamp(report.last_ts.unwrap_or_default()),
            path.display()
        );
    } else {
        println!("no audit journal at {}", path.display());
    }
    Ok(0)
}

#[derive(Serialize)]
struct VerifyReport {
    id: &'static str,
    ok: bool,
    path: String,
    count: u64,
    first_ts: Option<u64>,
    last_ts: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    broken_seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<serde_json::Value>,
}

impl VerifyReport {
    fn base(id: &'static str, path: &Path, verification: &Verification) -> Self {
        Self {
            id,
            ok: true,
            path: path.display().to_string(),
            count: verification.count,
            first_ts: verification.first_ts,
            last_ts: verification.last_ts,
            broken_seq: None,
            error: None,
        }
    }

    fn ok(id: &'static str, path: &Path, verification: &Verification) -> Self {
        Self::base(id, path, verification)
    }

    fn broken(id: &'static str, path: &Path, verification: &Verification, message: &str) -> Self {
        let mut report = Self::base(id, path, verification);
        report.ok = false;
        report.broken_seq = verification.broken.as_ref().map(|broken| broken.seq);
        report.error = Some(serde_json::json!({
            "code": "audit_chain_broken",
            "message": message,
        }));
        report
    }
}

#[derive(Serialize)]
struct StatusReport {
    id: String,
    path: String,
    exists: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    size_bytes: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    records: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_seq: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_ts: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    last_method: Option<String>,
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

/// The first and last record times of a verification, for a status line.
pub(super) fn span_text(verification: &Verification) -> String {
    span(verification)
}

fn span(verification: &Verification) -> String {
    match (verification.first_ts, verification.last_ts) {
        (Some(first), Some(last)) if first == last => timestamp(first),
        (Some(first), Some(last)) => format!("{} to {}", timestamp(first), timestamp(last)),
        _ => String::from("no records"),
    }
}

fn format_record(record: &Record) -> String {
    let body = &record.body;
    let actor = match &body.actor {
        audit::Actor::User => "user".to_string(),
        audit::Actor::Pane { pane_id, agent } => match agent {
            Some(agent) => format!("pane {pane_id} ({agent})"),
            None => format!("pane {pane_id}"),
        },
        audit::Actor::Token { token_id } => format!("token {token_id}"),
        audit::Actor::Relay { relay, device } => format!("relay {relay}/{device}"),
        audit::Actor::System => "system".to_string(),
    };
    let outcome = match (&body.outcome, body.error.as_deref()) {
        (audit::Outcome::Error, Some(code)) => format!("error {code}"),
        (audit::Outcome::Error, None) => "error".to_string(),
        (audit::Outcome::Ok, _) => "ok".to_string(),
    };
    format!(
        "#{:<6} {}  {:<24} {:<28} {:<24} {}",
        body.seq,
        timestamp(body.ts),
        actor,
        body.method,
        outcome,
        body.params
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(actor: audit::Actor, outcome: audit::Outcome, error: Option<&str>) -> Record {
        Record {
            body: audit::RecordBody {
                seq: 12,
                ts: 1_700_000_000_000,
                actor,
                method: "agent.send".into(),
                params: serde_json::json!({"to": "reviewer"}),
                outcome,
                error: error.map(str::to_owned),
                prev_hash: audit::GENESIS_HASH.into(),
            },
            hash: "ab".into(),
        }
    }

    #[test]
    fn tail_lines_name_the_actor_and_outcome() {
        let line = format_record(&record(
            audit::Actor::Pane {
                pane_id: "w1-2".into(),
                agent: Some("reviewer".into()),
            },
            audit::Outcome::Ok,
            None,
        ));
        assert!(
            line.starts_with("#12     2023-11-14T22:13:20Z  pane w1-2 (reviewer)"),
            "{line}"
        );
        assert!(line.contains(" agent.send "), "{line}");
        assert!(line.contains(" ok "), "{line}");
        assert!(line.ends_with("{\"to\":\"reviewer\"}"), "{line}");
        let line = format_record(&record(
            audit::Actor::User,
            audit::Outcome::Error,
            Some("agent_blocked"),
        ));
        assert!(
            line.contains(" user ") && line.contains(" error agent_blocked "),
            "{line}"
        );
    }

    #[test]
    fn flags_parse_strictly() {
        assert_eq!(parse_flags(&["--json".into()], true).unwrap().limit, None);
        assert_eq!(
            parse_flags(&["-n".into(), "5".into()], true).unwrap().limit,
            Some(5)
        );
        assert!(
            parse_flags(&["--lines".into(), "1".into(), "--json".into()], true)
                .unwrap()
                .json
        );
        assert!(parse_flags(&["-n".into(), "5".into()], false).is_err());
        assert!(parse_flags(&["-n".into(), "0".into()], true).is_err());
        assert!(parse_flags(&["-n".into()], true).is_err());
        assert!(parse_flags(&["--json".into(), "--json".into()], false).is_err());
        assert!(parse_flags(&["--bogus".into()], false).is_err());
        assert_eq!(timestamp(1_700_000_000_000), "2023-11-14T22:13:20Z");
        assert_eq!(timestamp(u64::MAX), u64::MAX.to_string());
    }
}
