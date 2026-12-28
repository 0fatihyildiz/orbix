//! `orbix night ...`: overnight autonomous mode. Mines the user's own notes,
//! agent sessions, and repositories for ideas and runs the installed coding
//! agents on them while the user sleeps, each within its usage limits.

#[path = "night_bindings.rs"]
pub(crate) mod bindings;

use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::Serialize;

use crate::config::NightConfig;
use crate::night::agents;
use crate::night::clock;
use crate::night::events;
use crate::night::report;
use crate::night::run::{self, Env, Options};
use crate::night::runner::Stop;
use crate::night::schedule::{self, ScheduleSpec};
use crate::night::serve;
use crate::night::status;
use crate::night::tasks::{self, Task};
pub(crate) use bindings::command;

const HELP: &str = "Usage:
  orbix night status [--json]
  orbix night ideas [--json] [--limit N]
  orbix night pin <text> [--repo DIR]
  orbix night queue [--json]
  orbix night run [\"prompt\"] [--until HH:MM|DURATION] [--max-tasks N] [--max-cost USD] [--out DIR] [--agent NAME]... [--json]
  orbix night report [<night>] [--json]
  orbix night replay [<night>] [--json]
  orbix night serve [--port N]
  orbix night schedule --at HH:MM [--until HH:MM]
  orbix night unschedule

Spend the subscription budget that would reset unused: mine your notes and agent
sessions for ideas, then run every installed coding agent on them while you
sleep, each within its own usage limits. Nothing is pushed or published; results
and REPORT.md land in ~/orbix/night/<date> by default. Ctrl-C stops a night and
still writes the report.";

pub(super) fn run_night_command(args: &[String]) -> io::Result<i32> {
    let Some((command, rest)) = args.split_first().map(|(c, r)| (c.as_str(), r)) else {
        eprintln!("{HELP}");
        return Ok(2);
    };
    let code = match command {
        "status" => status(rest)?,
        "ideas" => ideas_command(rest)?,
        "pin" => pin(rest)?,
        "queue" => queue(rest)?,
        "run" => run_command(rest)?,
        "report" => report_command(rest)?,
        "replay" => replay_command(rest)?,
        "serve" => serve_command(rest)?,
        "schedule" => schedule_command(rest)?,
        "unschedule" => unschedule_command(rest)?,
        "help" | "--help" | "-h" => {
            println!("{HELP}");
            0
        }
        _ => {
            eprintln!("{HELP}");
            2
        }
    };
    Ok(code)
}

/// The arguments of one subcommand, split into flags (with values, `--x=v` and
/// `--x v` both), and positionals.
struct Parsed {
    flags: Vec<(String, Option<String>)>,
    positional: Vec<String>,
}

fn parse(args: &[String]) -> Result<Parsed, String> {
    let mut flags = Vec::new();
    let mut positional = Vec::new();
    let mut iter = args.iter().peekable();
    while let Some(arg) = iter.next() {
        if arg == "--" {
            positional.extend(iter.map(String::from));
            break;
        }
        if let Some(name) = arg.strip_prefix("--") {
            match name.split_once('=') {
                Some((name, value)) => flags.push((name.to_string(), Some(value.to_string()))),
                None => {
                    let takes_value = matches!(
                        name,
                        "limit"
                            | "repo"
                            | "until"
                            | "max-tasks"
                            | "max-cost"
                            | "run-duration"
                            | "out"
                            | "agent"
                            | "port"
                            | "at"
                    );
                    let value = if takes_value {
                        iter.next().cloned()
                    } else {
                        None
                    };
                    flags.push((name.to_string(), value));
                }
            }
            continue;
        }
        positional.push(arg.clone());
    }
    Ok(Parsed { flags, positional })
}

impl Parsed {
    fn flag(&self, name: &str) -> bool {
        self.flags.iter().any(|(n, _)| n == name)
    }

    fn value(&self, name: &str) -> Option<&str> {
        self.flags
            .iter()
            .find(|(n, _)| n == name)
            .and_then(|(_, v)| v.as_deref())
    }

    fn values(&self, name: &str) -> Vec<String> {
        self.flags
            .iter()
            .filter(|(n, _)| n == name)
            .filter_map(|(_, v)| v.clone())
            .collect()
    }

    fn unknown(&self, known: &[&str]) -> Option<String> {
        self.flags
            .iter()
            .find(|(n, _)| !known.contains(&n.as_str()))
            .map(|(n, _)| n.clone())
    }
}

fn json_out(value: &impl Serialize) -> io::Result<()> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| io::Error::other(format!("could not write JSON: {e}")))?;
    println!("{text}");
    Ok(())
}

fn night_config() -> Result<NightConfig, String> {
    let loaded = crate::config::Config::load();
    let cfg = loaded.config.night;
    let problems = cfg.diagnostics();
    if let Some(problem) = problems.first() {
        return Err(format!("config: {problem}"));
    }
    Ok(cfg)
}

fn status(args: &[String]) -> io::Result<i32> {
    let parsed = parse(args).map_err(io::Error::other)?;
    if let Some(bad) = parsed.unknown(&["json"]) {
        eprintln!("orbix night status: unknown flag --{bad}\nusage: orbix night status [--json]");
        return Ok(2);
    }
    if !parsed.positional.is_empty() {
        eprintln!("usage: orbix night status [--json]");
        return Ok(2);
    }
    let cfg = night_config().map_err(io::Error::other)?;
    let rows = status::now(&cfg);
    if parsed.flag("json") {
        json_out(&serde_json::json!({
            "agents": rows,
            "catalog_only": status::catalog_only(&cfg),
            "out": cfg.out_folder(),
            "default_wake": cfg.wake,
        }))?;
        return Ok(0);
    }
    println!(
        "orbix night · results in {} · wake at {}",
        crate::night::util::tilde(&cfg.out_folder()),
        cfg.wake
    );
    for row in &rows {
        let deny = if row.denies_push() {
            format!(" · denies {}", row.denied.join(", "))
        } else {
            String::new()
        };
        println!("{:<10} {}{deny}", row.name, row.line);
    }
    let catalog_only = status::catalog_only(&cfg);
    if !catalog_only.is_empty() {
        println!(
            "known agents without a headless command: {} (set [night.agents.<name>] command to run one)",
            catalog_only.join(", ")
        );
    }
    Ok(0)
}

fn ideas_command(args: &[String]) -> io::Result<i32> {
    let parsed = parse(args).map_err(io::Error::other)?;
    if let Some(bad) = parsed.unknown(&["json", "limit"]) {
        eprintln!("orbix night ideas: unknown flag --{bad}\nusage: orbix night ideas [--json] [--limit N]");
        return Ok(2);
    }
    let limit = match parsed.value("limit") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if n > 0 => n,
            _ => {
                eprintln!("orbix night ideas: --limit takes a positive number");
                return Ok(2);
            }
        },
        None => 25,
    };
    if !parsed.positional.is_empty() {
        eprintln!("usage: orbix night ideas [--json] [--limit N]");
        return Ok(2);
    }
    let cfg = night_config().map_err(io::Error::other)?;
    let env = Env::system();
    let now = clock::local_now();
    let agents = agents::all(&cfg);
    let (candidates, reports) = run::mine(&cfg, &env, now, &cfg.out_folder(), &agents, limit);
    if parsed.flag("json") {
        json_out(&serde_json::json!({ "ideas": candidates, "sources": reports }))?;
        return Ok(0);
    }
    for report in &reports {
        println!("{}: {} ({})", report.name, report.items, report.note);
    }
    if candidates.is_empty() {
        println!("no ideas found");
        return Ok(0);
    }
    for c in &candidates {
        println!(
            "{:>3}. {} · {} ×{} · last {}",
            c.id,
            c.text,
            c.sources.join(", "),
            c.mentions,
            c.last_seen
        );
    }
    Ok(0)
}

fn pin(args: &[String]) -> io::Result<i32> {
    let parsed = parse(args).map_err(io::Error::other)?;
    if let Some(bad) = parsed.unknown(&["repo"]) {
        eprintln!(
            "orbix night pin: unknown flag --{bad}\nusage: orbix night pin <text> [--repo DIR]"
        );
        return Ok(2);
    }
    if parsed.positional.is_empty() {
        eprintln!("orbix night pin: nothing to pin\nusage: orbix night pin <text> [--repo DIR]");
        return Ok(2);
    }
    let text = parsed.positional.join(" ");
    let text = match parsed.value("repo") {
        Some(repo) => {
            let dir = crate::worktree::expand_tilde_path(repo);
            let dir = if dir.is_absolute() {
                dir
            } else {
                std::env::current_dir()?.join(dir)
            };
            if !dir.join(".git").exists() {
                eprintln!("orbix night pin: {} is not a git repository", dir.display());
                return Ok(1);
            }
            tasks::with_repo(&dir, &text)
        }
        None => text,
    };
    let env = Env::system();
    tasks::pin(&env.state, &text).map_err(|e| io::Error::other(format!("could not pin: {e}")))?;
    println!("pinned for the next night: {}", text.trim());
    Ok(0)
}

fn queue(args: &[String]) -> io::Result<i32> {
    let parsed = parse(args).map_err(io::Error::other)?;
    if let Some(bad) = parsed.unknown(&["json"]) {
        eprintln!("orbix night queue: unknown flag --{bad}\nusage: orbix night queue [--json]");
        return Ok(2);
    }
    let env = Env::system();
    let pins = tasks::queue_items(
        &std::fs::read_to_string(tasks::queue_path(&env.state)).unwrap_or_default(),
    );
    if parsed.flag("json") {
        json_out(&serde_json::json!({ "queue": pins }))?;
        return Ok(0);
    }
    if pins.is_empty() {
        println!("no pinned tasks");
    }
    for pin in &pins {
        println!("- {pin}");
    }
    Ok(0)
}

fn run_command(args: &[String]) -> io::Result<i32> {
    let parsed = parse(args).map_err(io::Error::other)?;
    if let Some(bad) = parsed.unknown(&[
        "until",
        "max-tasks",
        "max-cost",
        "run-duration",
        "out",
        "agent",
        "json",
    ]) {
        eprintln!("orbix night run: unknown flag --{bad}\nusage: orbix night run [\"prompt\"] [--until HH:MM|DURATION] [--max-tasks N] [--max-cost USD] [--out DIR] [--agent NAME]... [--json]");
        return Ok(2);
    }
    let max_tasks = match parsed.value("max-tasks") {
        Some(raw) => match raw.parse::<usize>() {
            Ok(n) if n > 0 => Some(n),
            _ => {
                eprintln!("orbix night run: --max-tasks takes a positive number");
                return Ok(2);
            }
        },
        None => None,
    };
    let max_cost = match parsed.value("max-cost") {
        Some(raw) => match crate::ledger::Usd::parse(raw) {
            Ok(cost) if !cost.is_negative() => Some(cost),
            Ok(_) => {
                eprintln!("orbix night run: --max-cost takes a positive dollar amount");
                return Ok(2);
            }
            Err(_) => {
                eprintln!("orbix night run: --max-cost takes a dollar amount like 0.42");
                return Ok(2);
            }
        },
        None => None,
    };
    // The config default applies when the flag names none; 0 means no budget.
    let max_cost = crate::ledger::budget::effective_limit(
        max_cost,
        crate::ledger::Usd::from_micros(
            crate::config::Config::load()
                .config
                .budgets
                .default_max_cost_micros(),
        ),
    );
    let prompt = (!parsed.positional.is_empty()).then(|| parsed.positional.join(" "));
    let (until, duration) = match (parsed.value("until"), parsed.value("run-duration")) {
        (Some(_), Some(_)) => {
            eprintln!("orbix night run: --until and --run-duration do not go together");
            return Ok(2);
        }
        (Some(until), None) if until.contains(':') => (Some(until.to_string()), None),
        (Some(span), None) => (None, Some(span.to_string())),
        (None, duration) => (None, duration.map(String::from)),
    };
    let cfg = night_config().map_err(io::Error::other)?;
    let agents = agents::all(&cfg)
        .into_iter()
        .filter(|a| a.enabled(&cfg))
        .collect();
    let stop = Stop::default();
    let json = parsed.flag("json");
    let progress: Arc<dyn Fn(&str) + Send + Sync> = Arc::new(move |line: &str| {
        if json {
            eprintln!("{line}");
        } else {
            crate::platform::begin_cli_output();
            std::println!("{line}");
        }
    });
    let trigger = stop.clone();
    let _ = ctrlc::set_handler(move || trigger.stop());
    let result = run::run(
        &cfg,
        &Options {
            prompt,
            until,
            duration,
            max_tasks,
            out: parsed.value("out").map(PathBuf::from),
            agents: (!parsed.values("agent").is_empty()).then(|| parsed.values("agent")),
            max_cost,
        },
        &Env::system(),
        agents,
        Arc::new(clock::SystemClock::new()),
        stop,
        progress,
    );
    match result {
        Ok(summary) => {
            if json {
                json_out(&summary)?;
            } else {
                println!("\ngood morning · {}", summary.summary);
            }
            Ok(0)
        }
        Err(error) => {
            eprintln!("orbix night run: {error}");
            Ok(1)
        }
    }
}

/// The folder of the night asked for: a folder, a date under the out folder,
/// or the latest one.
fn night_folder(cfg: &NightConfig, given: Option<&str>) -> Result<PathBuf, String> {
    if let Some(given) = given {
        let path = Path::new(given);
        if path.is_dir() {
            return Ok(path.to_path_buf());
        }
        let bare = Path::new(given).components().count() == 1 && !given.contains(['/', '\\']);
        if bare {
            let candidate = cfg.out_folder().join(given);
            if candidate.is_dir() {
                return Ok(candidate);
            }
        }
        return Err(format!("no night folder at {given}"));
    }
    events::nights(&cfg.out_folder())
        .pop()
        .ok_or_else(|| "no night has run yet".to_string())
}

fn read_tasks(dir: &Path) -> Vec<Task> {
    std::fs::read_to_string(dir.join("tasks.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

#[derive(Serialize)]
struct ReportJson {
    night: PathBuf,
    report: String,
    running: bool,
    tasks: Vec<Task>,
    agents: Vec<run::AgentRow>,
    started: Option<String>,
    ended: Option<String>,
}

fn report_json(dir: &Path) -> ReportJson {
    let log = events::read(&dir.join("events.jsonl"));
    ReportJson {
        running: !events::ended(dir),
        started: log.first().map(|e| e.t.clone()),
        ended: log
            .iter()
            .rev()
            .find(|e| matches!(e.kind.as_str(), "end" | "empty"))
            .map(|e| e.t.clone()),
        report: report::read(dir).unwrap_or_default(),
        tasks: read_tasks(dir),
        agents: Vec::new(),
        night: dir.to_path_buf(),
    }
}

fn report_command(args: &[String]) -> io::Result<i32> {
    let parsed = parse(args).map_err(io::Error::other)?;
    if let Some(bad) = parsed.unknown(&["json"]) {
        eprintln!("orbix night report: unknown flag --{bad}\nusage: orbix night report [<night>] [--json]");
        return Ok(2);
    }
    let cfg = night_config().map_err(io::Error::other)?;
    let dir = night_folder(&cfg, parsed.positional.first().map(String::as_str))
        .map_err(io::Error::other)?;
    if parsed.flag("json") {
        json_out(&report_json(&dir))?;
        return Ok(0);
    }
    match report::read(&dir) {
        Some(text) => {
            print!("{text}");
            Ok(0)
        }
        None => {
            eprintln!("orbix night report: {} has no REPORT.md", dir.display());
            Ok(1)
        }
    }
}

fn replay_command(args: &[String]) -> io::Result<i32> {
    let parsed = parse(args).map_err(io::Error::other)?;
    if let Some(bad) = parsed.unknown(&["json"]) {
        eprintln!("orbix night replay: unknown flag --{bad}\nusage: orbix night replay [<night>] [--json]");
        return Ok(2);
    }
    let cfg = night_config().map_err(io::Error::other)?;
    let dir = night_folder(&cfg, parsed.positional.first().map(String::as_str))
        .map_err(io::Error::other)?;
    let log = events::read(&dir.join("events.jsonl"));
    if parsed.flag("json") {
        json_out(&serde_json::json!({ "night": dir, "events": log }))?;
        return Ok(0);
    }
    print!("{}", events::condensed(&log));
    Ok(0)
}

fn serve_command(args: &[String]) -> io::Result<i32> {
    let parsed = parse(args).map_err(io::Error::other)?;
    if let Some(bad) = parsed.unknown(&["port"]) {
        eprintln!("orbix night serve: unknown flag --{bad}\nusage: orbix night serve [--port N]");
        return Ok(2);
    }
    let port = match parsed.value("port") {
        Some(raw) => match raw.parse::<u16>() {
            Ok(port) => port,
            Err(_) => {
                eprintln!("orbix night serve: --port takes a number");
                return Ok(2);
            }
        },
        None => serve::DEFAULT_PORT,
    };
    if !parsed.positional.is_empty() {
        eprintln!("usage: orbix night serve [--port N]");
        return Ok(2);
    }
    let cfg = night_config().map_err(io::Error::other)?;
    let stop = Stop::default();
    let trigger = stop.clone();
    let _ = ctrlc::set_handler(move || trigger.stop());
    match serve::run(&cfg, port, stop, &Env::system(), &|bound| {
        println!("serving http://127.0.0.1:{bound} · Ctrl-C stops");
    }) {
        Ok(()) => Ok(0),
        Err(error) => {
            eprintln!("orbix night serve: {error}");
            Ok(1)
        }
    }
}

fn schedule_command(args: &[String]) -> io::Result<i32> {
    let parsed = parse(args).map_err(io::Error::other)?;
    if let Some(bad) = parsed.unknown(&["at", "until"]) {
        eprintln!("orbix night schedule: unknown flag --{bad}\nusage: orbix night schedule --at HH:MM [--until HH:MM]");
        return Ok(2);
    }
    let Some(at) = parsed.value("at").map(String::from) else {
        eprintln!("usage: orbix night schedule --at HH:MM [--until HH:MM]");
        return Ok(2);
    };
    let spec = ScheduleSpec::parse(&at, parsed.value("until")).map_err(io::Error::other)?;
    let orbix = std::env::current_exe().map_err(io::Error::other)?;
    let said = schedule::install(&schedule::SystemHost, &orbix, &spec).map_err(io::Error::other)?;
    println!("{said}");
    Ok(0)
}

fn unschedule_command(args: &[String]) -> io::Result<i32> {
    let parsed = parse(args).map_err(io::Error::other)?;
    if let Some(bad) = parsed.unknown(&[]) {
        eprintln!("orbix night unschedule: unknown flag --{bad}\nusage: orbix night unschedule");
        return Ok(2);
    }
    let said = schedule::remove(&schedule::SystemHost).map_err(io::Error::other)?;
    println!("{said}");
    Ok(0)
}
