//! The night itself: mine ideas, take the pinned queue, let an agent pick the
//! work, grill each idea into a spec, then run every agent in parallel on the
//! tasks until each hits its limit or the wake time comes. A limit sends the
//! task back to the queue with `NOTES.md`, and the agent returns when its
//! window resets; every step is appended to `events.jsonl`, and the morning
//! report is rewritten after every change, so it is there even if the night
//! ends early.

use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::Serialize;
use time::OffsetDateTime;

use super::agents::Agent;
use super::awake::Awake;
use super::clock::Clock;
use super::events::{self, Log};
use super::ideas::Candidate;
use super::limits::Matcher;
use super::prompts;
use super::report;
use super::runner::{self, Outcome, Stop, TickAction};
use super::schedule::{self, Schedule};
use super::sources::{self, Context, SourceReport};
use super::tasks::{self, Status, Task};
use super::usage::{self, Usage};
use super::util;
use crate::config::NightConfig;

/// What `orbix night run` was asked to do.
#[derive(Debug, Clone, Default)]
pub(crate) struct Options {
    /// Something to do before anything else.
    pub prompt: Option<String>,
    /// `--until HH:MM`.
    pub until: Option<String>,
    /// `--run-duration 6h`: run for a span instead.
    pub duration: Option<String>,
    pub max_tasks: Option<usize>,
    /// `--out DIR`, replacing the config's out folder.
    pub out: Option<PathBuf>,
    /// `--agent NAME`, several times: only these agents.
    pub agents: Option<Vec<String>>,
    /// Most the night may spend, from the cost ledger entries that name it;
    /// `None` for no budget.
    pub max_cost: Option<crate::ledger::Usd>,
}

/// Where a night reads its own state and the user's files: the night state
/// folder (the pinned queue and the history), the home folder, and the config
/// folder (Obsidian's vault registry).
#[derive(Debug, Clone)]
pub(crate) struct Env {
    pub config_dir: PathBuf,
    pub state: PathBuf,
}

impl Env {
    /// The real machine.
    pub(crate) fn system() -> Env {
        Env {
            config_dir: crate::config::config_dir(),
            state: super::state_dir(),
        }
    }
}

/// One agent's night, for the report and the summary.
#[derive(Debug, Clone)]
pub(crate) struct AgentState {
    pub agent: Agent,
    pub usage: Usage,
    /// When its limit lifts, while it is waiting for that.
    pub blocked_until: Option<OffsetDateTime>,
    pub runs: u32,
    pub limits: u32,
    pub failures_in_row: u32,
    /// Done for the night: its reserve, three failures in a row, or nothing left.
    pub retired: bool,
    pub morning_reserved: bool,
    pub weekly_reserved: bool,
    pub worked_seconds: i64,
}

impl AgentState {
    #[cfg(test)]
    pub(crate) fn for_test(
        name: &str,
        runs: u32,
        limits: u32,
        worked_seconds: i64,
        retired: bool,
        morning_reserved: bool,
        weekly_reserved: bool,
        failures_in_row: u32,
    ) -> AgentState {
        AgentState {
            agent: Agent::for_test(name, &[name]),
            usage: Usage::default(),
            blocked_until: None,
            runs,
            limits,
            failures_in_row,
            retired,
            morning_reserved,
            weekly_reserved,
            worked_seconds,
        }
    }
}

/// What `run` reports back: the night folder, its report, and what happened.
#[derive(Debug, Clone, Serialize)]
pub(crate) struct Summary {
    pub night: PathBuf,
    pub report: PathBuf,
    pub summary: String,
    pub started: String,
    pub ended: String,
    pub events: usize,
    pub tasks: Vec<Task>,
    pub agents: Vec<AgentRow>,
    pub stopped: bool,
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct AgentRow {
    pub name: String,
    pub runs: u32,
    pub limits: u32,
    pub worked_seconds: i64,
    pub end_state: String,
}

/// The source context of a night: the config, the machine's folders, and the
/// night folder, whose own sessions are not ideas.
pub(crate) fn context<'a>(
    cfg: &'a NightConfig,
    env: &Env,
    now: OffsetDateTime,
    skip_under: &Path,
) -> Context<'a> {
    Context {
        sources: &cfg.sources,
        config_dir: env.config_dir.clone(),
        now,
        days: cfg.days,
        skip_under: skip_under.to_path_buf(),
    }
}

/// Mines and ranks the ideas, leaving out what earlier nights finished.
pub(crate) fn mine(
    cfg: &NightConfig,
    env: &Env,
    now: OffsetDateTime,
    skip_under: &Path,
    agents: &[Agent],
    limit: usize,
) -> (Vec<Candidate>, Vec<SourceReport>) {
    let ctx = context(cfg, env, now, skip_under);
    let (items, reports) = sources::collect(&ctx, agents);
    let done: Vec<String> = tasks::load_history(&env.state)
        .iter()
        .flat_map(|h| {
            let mut v = vec![h.title.clone()];
            if !h.brief.is_empty() {
                v.push(h.brief.clone());
            }
            v
        })
        .collect();
    (super::ideas::rank(items, limit, &done, now), reports)
}

/// The folder of a new night under `out`: the date, and `-2`, `-3` when a
/// night already ran today.
pub(crate) fn night_dir(out: &Path, date: &str) -> io::Result<PathBuf> {
    std::fs::create_dir_all(out)?;
    let mut dir = out.join(date);
    let mut n = 2;
    loop {
        match std::fs::create_dir(&dir) {
            Ok(()) => return Ok(dir),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                dir = out.join(format!("{date}-{n}"));
                n += 1;
            }
            Err(err) => return Err(err),
        }
    }
}

/// The reserve that holds an agent back: the percent left, the reserve, and
/// whether it is the weekly one. When both hit, `reserve_percent` is named.
fn reserve_hit(agent: &Agent, usage: &Usage) -> Option<(f64, f64, bool)> {
    let hit = |reserve: Option<f64>, left: Option<f64>, weekly: bool| {
        let left = left?;
        let reserve = reserve.filter(|r| *r > 0.0)?;
        (left <= reserve).then_some((left, reserve, weekly))
    };
    hit(
        agent.reserve_percent,
        usage.left_percent.or(usage.weekly_left_percent),
        false,
    )
    .or_else(|| {
        hit(
            agent.weekly_reserve_percent,
            usage.weekly_left_percent,
            true,
        )
    })
}

fn reserve_idle((left, reserve, weekly): (f64, f64, bool)) -> String {
    let reserve = util::set_percent(reserve);
    if weekly {
        format!("at {left:.0}% of the week left (weekly reserve {reserve}%), keeping the rest")
    } else {
        format!("at {left:.0}% left (reserve {reserve}%), keeping the rest for morning")
    }
}

fn clock_of(at: OffsetDateTime, now: OffsetDateTime) -> String {
    util::clock(at, now)
}

fn format_hm(at: OffsetDateTime) -> String {
    format!("{:02}:{:02}", at.hour(), at.minute())
}

fn mining_line(source_names: &[String], snippets: usize, ideas: usize) -> String {
    let names = if source_names.is_empty() {
        String::new()
    } else {
        format!(" ({})", source_names.join(", "))
    };
    format!(
        "read {}{} · {} → {}",
        util::count(source_names.len(), "source", "sources"),
        names,
        util::count(snippets, "snippet", "snippets"),
        util::count(ideas, "idea", "ideas")
    )
}

fn pick_failure(outcome: &Outcome) -> String {
    match outcome {
        Outcome::Failed(msg) => msg.clone(),
        Outcome::Timeout(at) => format!("still running at {}, stopped it", format_hm(*at)),
        Outcome::Interrupted => "the night was stopped".into(),
        Outcome::Stopped => "it was stopped".into(),
        Outcome::Limit(_) => "it hit its usage limit".into(),
        Outcome::Ok => "it gave no list".into(),
    }
}

pub(super) struct Shared {
    pub tasks: Vec<Task>,
    pub agents: Vec<AgentState>,
    pub start: OffsetDateTime,
}

pub(super) struct Night<'a> {
    dir: &'a Path,
    log: &'a Log,
    clock: &'a dyn Clock,
    stop: &'a Stop,
    schedule: &'a Schedule,
    state: &'a Path,
    save_at: f64,
    /// `night:<folder>`, the task id its ledger entries name.
    night_id: String,
    /// The night's budget: the limit, when it has one.
    budget: Option<crate::ledger::Usd>,
    /// The shared cost ledger and audit journal; a night writes both directly,
    /// under the chain's file lock, as the server would.
    ledger: crate::ledger::Ledger,
    audit: crate::security::audit::AuditJournal,
}

/// One cost report from a headless run's hooks.
#[derive(serde::Deserialize)]
struct HookCost {
    usd: crate::ledger::Usd,
    #[serde(default)]
    tokens_in: Option<u64>,
    #[serde(default)]
    tokens_out: Option<u64>,
    #[serde(default)]
    model: Option<String>,
}

impl Night<'_> {
    fn now(&self) -> OffsetDateTime {
        self.clock.now()
    }

    /// Whether the night's budget was breached: the ledger journals the breach
    /// the moment an entry crosses the limit; the workers read this to stop.
    fn budget_hit(&self) -> bool {
        self.budget.is_some() && super::budget_hit(&self.night_id)
    }

    fn budget_spent(&self) -> Option<(crate::ledger::Usd, crate::ledger::Usd)> {
        let spent = crate::ledger::budget::spent(&self.night_id)?;
        let max = self.budget?;
        Some((spent, max))
    }

    /// Records what a run's hooks reported spending since the last look: the
    /// complete lines of the run's cost file past `offset`. Each becomes a
    /// hook entry under the night's task, so the night's budget is charged
    /// and a breach is journaled and marks the night.
    fn record_costs(&self, agent: &str, log: &Path, offset: &mut u64) {
        let Ok(bytes) = std::fs::read(runner::cost_file(log)) else {
            return;
        };
        let start = (*offset).min(bytes.len() as u64) as usize;
        let rest = &bytes[start..];
        let Some(end) = rest.iter().rposition(|byte| *byte == b'\n').map(|i| i + 1) else {
            return;
        };
        *offset += end as u64;
        for line in String::from_utf8_lossy(&rest[..end]).lines() {
            let Ok(cost) = serde_json::from_str::<HookCost>(line.trim()) else {
                continue;
            };
            let draft = crate::ledger::Draft {
                source: crate::ledger::Source::Hook,
                pane_id: None,
                agent: Some(agent.to_owned()),
                kind: Some(agent.to_owned()),
                model: cost.model,
                task: Some(self.night_id.clone()),
                cost: cost.usd,
                tokens_in: cost.tokens_in.unwrap_or_default(),
                tokens_out: cost.tokens_out.unwrap_or_default(),
                session: None,
                session_cost: None,
                note: None,
            };
            if let Some(recorded) = crate::ledger::budget::record(&self.ledger, &self.audit, draft)
            {
                // No panes to close: the stop only marks the night for its workers.
                crate::ledger::budget::stop(&recorded.breaches, |_, _| {});
            }
        }
    }

    fn emit(&self, kind: &str, agent: &str, task: &str, msg: &str) {
        self.log.emit(kind, agent, task, msg, self.now());
    }

    /// Writes `tasks.json` and the report; the report is rewritten after every
    /// change so it is ready even when the night ends early.
    fn refresh(&self, shared: &Mutex<Shared>) {
        let s = shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Ok(text) = serde_json::to_string_pretty(&s.tasks) {
            let _ = std::fs::write(self.dir.join("tasks.json"), text);
        }
        tasks::remember_tasks(self.state, &s.tasks);
        if let Err(err) = report::write(self.dir, &s.tasks, &s.agents, s.start, self.now()) {
            self.emit(
                events::kind::NOTE,
                "",
                "",
                &format!("could not write the report: {err}"),
            );
        }
    }

    /// Picks up to `count` tasks with `agent`, as it runs when it only reads.
    fn pick(
        &self,
        agent: &Agent,
        candidates: &[Candidate],
        count: usize,
        taken: &[Task],
        done: &[String],
    ) -> Result<Vec<tasks::Pick>, Outcome> {
        let dir = self.dir.join(".picker");
        std::fs::create_dir_all(&dir).map_err(|e| Outcome::Failed(e.to_string()))?;
        let titles: Vec<String> = taken.iter().map(|t| t.title.clone()).collect();
        let prompt = prompts::pick(candidates, count, &titles, done);
        let n = std::fs::read_dir(&dir).map(|d| d.count()).unwrap_or(0);
        let log = dir.join(format!("{:02}-{}.log", n + 1, agent.name));
        let deadline = (self.now() + time::Duration::minutes(20)).min(self.schedule.wake);
        let matcher = Matcher::new(&agent.limit_patterns);
        let outcome = runner::invoke(
            &agent.picking(),
            &matcher,
            &prompt,
            &dir,
            &log,
            deadline,
            self.clock,
            self.stop,
            &mut || TickAction::Continue,
        );
        match outcome {
            Outcome::Ok => {
                let text = std::fs::read_to_string(&log).unwrap_or_default();
                let picks = tasks::parse_picks(&text);
                if picks.is_empty() {
                    Err(Outcome::Failed("the reply had no JSON list".into()))
                } else {
                    Ok(dedup_picks(picks, taken, count))
                }
            }
            other => Err(other),
        }
    }
}

fn dedup_picks(picks: Vec<tasks::Pick>, taken: &[Task], count: usize) -> Vec<tasks::Pick> {
    let mut fresh: Vec<tasks::Pick> = Vec::new();
    let mut fresh_titles: Vec<String> = Vec::new();
    for p in picks {
        let normalized = util::cut(&p.title, 80);
        let dup = taken
            .iter()
            .any(|t| t.title.eq_ignore_ascii_case(&normalized))
            || fresh_titles
                .iter()
                .any(|f| f.eq_ignore_ascii_case(&normalized));
        if !dup {
            fresh_titles.push(normalized);
            fresh.push(p);
        }
    }
    fresh.into_iter().take(count).collect()
}

/// Whether any task can still be claimed by someone.
fn any_takeable(tasks: &[Task]) -> bool {
    tasks.iter().any(|t| t.status == Status::Pending)
}

/// The task an agent takes next: the pending task it worked on last, else the
/// pending task with the fewest runs. A task this agent hit its limit on is
/// left to a peer that is not blocked, when there is one.
fn choose(tasks: &[Task], me: &str, ready_peers: &[&str]) -> Option<usize> {
    let open = |t: &&Task| {
        let should_yield = t.limited_by.iter().any(|a| a == me)
            && ready_peers
                .iter()
                .any(|peer| !t.limited_by.iter().any(|a| a == peer));
        t.status == Status::Pending && !should_yield
    };
    let mine = tasks
        .iter()
        .enumerate()
        .filter(|(_, t)| open(t) && t.last_agent.as_deref() == Some(me))
        .map(|(i, _)| i)
        .next();
    mine.or_else(|| {
        tasks
            .iter()
            .enumerate()
            .filter(|(_, t)| open(t))
            .min_by_key(|(_, t)| (t.runs, t.title.clone()))
            .map(|(i, _)| i)
    })
}

/// Runs the night. `agents` are the agents that may run (installed, enabled,
/// filtered by `--agent`); `clock`, `stop`, and `env` are injected so a test
/// moves the night along on its own. Every event is passed to `progress` as
/// one line.
pub(crate) fn run(
    cfg: &NightConfig,
    opts: &Options,
    env: &Env,
    agents: Vec<Agent>,
    clock: Arc<dyn Clock>,
    stop: Stop,
    progress: Arc<dyn Fn(&str) + Send + Sync>,
) -> Result<Summary, String> {
    let problems = cfg.diagnostics();
    if let Some(problem) = problems.first() {
        return Err(format!("config: {problem}"));
    }
    let max_tasks = opts.max_tasks.unwrap_or(cfg.max_tasks);
    if max_tasks == 0 {
        return Err("max tasks must be at least 1".to_string());
    }
    let now = clock.now();
    let schedule = schedule::resolve(
        opts.until.as_deref(),
        opts.duration.as_deref(),
        &cfg.wake,
        cfg.run_minutes,
        cfg.retry_minutes,
        now,
    )?;
    if let Some(only) = &opts.agents {
        let unknown: Vec<String> = only
            .iter()
            .filter(|name| !agents.iter().any(|a| a.name == **name))
            .map(|name| format!("{name:?}"))
            .collect();
        if !unknown.is_empty() {
            return Err(format!(
                "unknown agent {} in --agent (known: {})",
                unknown.join(", "),
                agents
                    .iter()
                    .map(|a| a.name.as_str())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
    }
    let mut runnable: Vec<Agent> = agents.into_iter().filter(|a| a.installed()).collect();
    if let Some(only) = &opts.agents {
        runnable.retain(|a| only.contains(&a.name));
    }
    if runnable.is_empty() {
        return Err("no coding agent found on PATH".to_string());
    }
    let _awake = Awake::new();

    let date = util::ymd(now);
    let out = super::out_dir(
        &cfg.out,
        opts.out
            .as_deref()
            .map(|p| p.display().to_string())
            .as_deref(),
    );
    let dir =
        night_dir(&out, &date).map_err(|e| format!("could not create the night folder: {e}"))?;
    let log = Log::open(&dir.join("events.jsonl"), move |event: &events::Event| {
        progress(&events::line(event));
    });
    // The night's costs are ledger entries naming its task id; a budget stops
    // every agent of the night the moment one crosses the limit.
    let night_id = crate::ledger::budget::night_task_id(
        &dir.file_name()
            .map(|n| n.to_string_lossy())
            .unwrap_or_default(),
    );
    crate::night::budget_hit_clear(&night_id);
    if let Some(max_cost) = opts.max_cost {
        crate::ledger::budget::register(
            &night_id,
            crate::ledger::budget::BudgetKind::Night,
            Some(night_id.clone()),
            [],
            max_cost,
        );
    }
    crate::otel::task_started(
        &night_id,
        "orbix.night.run",
        [(
            "night.id".to_owned(),
            crate::otel::otlp::Attr::Str(night_id.clone()),
        )]
        .into_iter()
        .collect(),
    );
    let night = Night {
        dir: &dir,
        log: &log,
        clock: clock.as_ref(),
        stop: &stop,
        schedule: &schedule,
        state: &env.state,
        save_at: cfg.save_at_percent,
        night_id: night_id.clone(),
        budget: opts.max_cost,
        ledger: crate::ledger::Ledger::open(
            env.state.with_file_name(crate::ledger::LEDGER_FILE_NAME),
        ),
        audit: crate::security::audit::AuditJournal::open(
            env.state
                .with_file_name(crate::security::audit::JOURNAL_FILE_NAME),
        ),
    };
    log.emit(
        events::kind::START,
        "",
        "",
        &format!(
            "{} · results in {} · Ctrl-C stops and still writes the report",
            schedule.summary_line(now, max_tasks),
            util::tilde(&dir)
        ),
        now,
    );
    if let Some(max_cost) = &night.budget {
        night.emit(
            events::kind::NOTE,
            "",
            "",
            &format!("budget {max_cost} for the night, from the cost ledger"),
        );
    }
    let night_done = |status: &'static str| {
        crate::otel::task_ended(&night_id, status, Default::default());
        crate::ledger::budget::forget(&night_id);
        crate::night::budget_hit_clear(&night_id);
    };

    let mut states: Vec<AgentState> = Vec::with_capacity(runnable.len());
    for agent in runnable {
        let usage = usage::read(&agent, clock.as_ref());
        let hit = reserve_hit(&agent, &usage);
        let state = AgentState {
            blocked_until: usage.blocked_until.filter(|u| *u > now),
            usage,
            agent,
            runs: 0,
            limits: 0,
            failures_in_row: 0,
            retired: hit.is_some(),
            morning_reserved: hit.is_some_and(|(_, _, weekly)| !weekly),
            weekly_reserved: hit.is_some_and(|(_, _, weekly)| weekly),
            worked_seconds: 0,
        };
        night.emit(
            events::kind::AGENT,
            &state.agent.name,
            "",
            &usage::usage_line(&state.agent, &state.usage, now),
        );
        if let Some(hit) = reserve_hit(&state.agent, &state.usage) {
            night.emit(
                events::kind::IDLE,
                &state.agent.name,
                "",
                &reserve_idle(hit),
            );
        }
        states.push(state);
    }

    let miners: Vec<Agent> = states.iter().map(|s| s.agent.clone()).collect();
    let (candidates, reports) = mine(cfg, env, now, &dir, &miners, 60);
    let snippets: usize = reports.iter().map(|r| r.items).sum();
    let source_names: Vec<String> = reports
        .iter()
        .filter(|r| r.items > 0)
        .map(|r| r.name.clone())
        .collect();
    night.emit(
        events::kind::MINED,
        "",
        "",
        &mining_line(&source_names, snippets, candidates.len()),
    );
    let done_titles: Vec<String> = tasks::load_history(&env.state)
        .iter()
        .rev()
        .take(25)
        .map(|h| h.title.clone())
        .collect();

    let prompt_trim = opts.prompt.as_deref().map(str::trim);
    let mut task_list: Vec<Task> = Vec::new();
    if let Some(prompt) = prompt_trim.filter(|p| !p.is_empty()) {
        task_list.push(tasks::pinned(
            prompt,
            "You asked for this before going to sleep.",
            &dir,
            &task_list,
        ));
    }
    // Take the pins that fit under max_tasks; the rest stay queued for the next night.
    let (queued, waiting) = tasks::take_queue(&env.state, |pins| {
        runs_first(opts.prompt.as_deref().map(str::trim), pins, max_tasks).1
    })
    .map_err(|e| format!("could not read the pinned queue: {e}"))?;
    let pins: Vec<String> = queued
        .iter()
        .filter(|pin| Some(pin.as_str()) != prompt_trim && !waiting.contains(pin))
        .cloned()
        .collect();
    for pin in &pins {
        task_list.push(tasks::pinned(
            pin,
            "You pinned this with `orbix night pin`.",
            &dir,
            &task_list,
        ));
    }
    if !waiting.is_empty() {
        night.emit(
            events::kind::NOTE,
            "",
            "",
            &format!(
                "{} for the next night (max {})",
                util::count(waiting.len(), "pinned task waits", "pinned tasks wait"),
                util::count(max_tasks, "task", "tasks")
            ),
        );
    }

    let want = cfg
        .first_pick
        .min(max_tasks)
        .saturating_sub(task_list.len());
    if want > 0 && !candidates.is_empty() {
        let order = picker_order(&states, cfg.picker.as_deref());
        let mut picked = false;
        for i in order {
            if stop.stopped() || night.now() >= schedule.wake {
                break;
            }
            if states[i].blocked_until.is_some() || states[i].retired {
                continue;
            }
            night.emit(
                events::kind::NOTE,
                "",
                "",
                &format!(
                    "{} is reading the ideas and choosing tonight's work",
                    states[i].agent.name
                ),
            );
            let picks = night.pick(
                &states[i].agent,
                &candidates,
                want,
                &task_list,
                &done_titles,
            );
            match picks {
                Ok(picks) => {
                    states[i].runs += 1;
                    for p in &picks {
                        task_list.push(tasks::from_pick(p, &candidates, &dir, &task_list));
                    }
                    picked = !picks.is_empty();
                    break;
                }
                Err(Outcome::Limit(reset)) => {
                    let until = reset.filter(|r| *r > night.now()).unwrap_or_else(|| {
                        night.now() + time::Duration::minutes(cfg.retry_minutes as i64)
                    });
                    states[i].limits += 1;
                    states[i].blocked_until = Some(until);
                    night.emit(
                        events::kind::LIMIT,
                        &states[i].agent.name,
                        "",
                        &format!("back at {}", clock_of(until, night.now())),
                    );
                }
                Err(other) => {
                    night.emit(
                        events::kind::FAIL,
                        &states[i].agent.name,
                        "",
                        &format!("could not pick: {}", pick_failure(&other)),
                    );
                }
            }
        }
        if !picked && !stop.stopped() {
            night.emit(
                events::kind::NOTE,
                "",
                "",
                "no agent could pick, so tonight runs the top ideas as ranked",
            );
            for c in candidates.iter().take(want) {
                let pick = tasks::Pick {
                    title: util::cut(&c.text, 60),
                    kind: Some(if c.repo.is_some() { "fix" } else { "build" }.into()),
                    repo: c.repo.as_ref().map(|r| r.display().to_string()),
                    why: Some(format!(
                        "Came up {}, last on {}.",
                        util::count(c.mentions, "time", "times"),
                        c.last_seen
                    )),
                    brief: Some(c.text.clone()),
                    candidates: vec![serde_json::Value::from(c.id)],
                };
                task_list.push(tasks::from_pick(&pick, &candidates, &dir, &task_list));
            }
        }
    }

    if stop.stopped() {
        // Stopped while choosing the work: nothing was started, so the pins go back.
        let restored = tasks::restore_queue(&env.state, &pins);
        let summary =
            report::write(&dir, &[], &states, now, night.now()).map_err(|e| e.to_string())?;
        let mut message = "you stopped the night before any work started".to_string();
        restored.map_err(|e| format!("could not put the pinned tasks back: {e}"))?;
        if !pins.is_empty() {
            message.push_str(&format!(
                ", {} back in the queue",
                util::count(pins.len(), "pinned task is", "pinned tasks are")
            ));
        }
        night.emit(events::kind::END, "", "", &message);
        night_done("error");
        return Ok(make_summary(
            dir.clone(),
            summary,
            &states,
            &[],
            events::read(&dir.join("events.jsonl")).len(),
            now,
            night.now(),
            true,
        ));
    }

    for task in &mut task_list {
        tasks::prepare(
            task,
            &date,
            Some(&crate::persist::worktree_registry::default_path()),
        )
        .map_err(|e| format!("could not prepare {}: {e}", task.slug))?;
        let detail = if task.kind == "fix" {
            format!("· fix on branch {}", task.branch.as_deref().unwrap_or("?"))
        } else {
            format!("· {} · {}", task.kind, util::cut(&task.why, 90))
        };
        night.emit(events::kind::PICKED, "", &task.slug, &detail);
    }
    if task_list.is_empty() {
        let summary = report::write(&dir, &task_list, &states, now, night.now())
            .map_err(|e| e.to_string())?;
        night.emit(
            events::kind::EMPTY,
            "",
            "",
            "nothing to work on tonight. Pin something with `orbix night pin \"...\"`.",
        );
        night_done("ok");
        return Ok(make_summary(
            dir.clone(),
            summary,
            &states,
            &task_list,
            events::read(&dir.join("events.jsonl")).len(),
            now,
            night.now(),
            false,
        ));
    }

    let shared = Mutex::new(Shared {
        tasks: task_list,
        agents: states,
        start: now,
    });
    night.refresh(&shared);
    let count = shared.lock().map(|s| s.agents.len()).unwrap_or(0);
    std::thread::scope(|scope| {
        let shared = &shared;
        let night = &night;
        for i in 0..count {
            scope.spawn(move || worker::worker(i, shared, night));
        }
    });
    let shared = shared
        .into_inner()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let end = night.now();
    let summary = report::write(&dir, &shared.tasks, &shared.agents, now, end)
        .map_err(|e| format!("could not write the report: {e}"))?;
    let budget_hit = night.budget_hit();
    let summary = if stop.stopped() {
        format!("you stopped the night · {summary}")
    } else if let Some((spent, max_cost)) = night.budget_spent().filter(|_| budget_hit) {
        format!("the night spent its budget: {spent} of {max_cost} · {summary}")
    } else {
        summary
    };
    night_done(if stop.stopped() || budget_hit {
        "error"
    } else {
        "ok"
    });
    if let Ok(text) = serde_json::to_string_pretty(&shared.tasks) {
        let _ = std::fs::write(dir.join("tasks.json"), text);
    }
    tasks::remember_tasks(&env.state, &shared.tasks);
    log.emit(events::kind::END, "", "", &summary, end);
    let states = shared.agents;
    Ok(make_summary(
        dir.clone(),
        summary,
        &states,
        &shared.tasks,
        events::read(&dir.join("events.jsonl")).len(),
        now,
        end,
        stop.stopped(),
    ))
}

fn make_summary(
    dir: PathBuf,
    summary: String,
    states: &[AgentState],
    tasks: &[Task],
    events: usize,
    start: OffsetDateTime,
    end: OffsetDateTime,
    stopped: bool,
) -> Summary {
    let rfc3339 = |at: OffsetDateTime| {
        at.format(&time::format_description::well_known::Rfc3339)
            .unwrap_or_default()
    };
    Summary {
        report: report::path(&dir),
        night: dir,
        summary,
        started: rfc3339(start),
        ended: rfc3339(end),
        events,
        tasks: tasks.to_vec(),
        agents: states
            .iter()
            .map(|s| AgentRow {
                name: s.agent.name.clone(),
                runs: s.runs,
                limits: s.limits,
                worked_seconds: s.worked_seconds,
                end_state: report_end_state(s, end),
            })
            .collect(),
        stopped,
    }
}

/// Why an agent stopped working tonight.
pub(crate) fn report_end_state(agent: &AgentState, end: OffsetDateTime) -> String {
    if agent.retired && agent.failures_in_row >= 3 {
        "stopped after failures".into()
    } else if agent.retired && agent.weekly_reserved {
        "kept its weekly reserve".into()
    } else if agent.retired && agent.morning_reserved {
        "kept its morning reserve".into()
    } else if let Some(until) = agent.blocked_until.filter(|u| *u > end) {
        if until.date() == end.date() {
            format!(
                "at its limit until {:02}:{:02}",
                until.hour(),
                until.minute()
            )
        } else {
            format!("at its limit until {}", util::clock(until, end))
        }
    } else if agent.retired {
        "nothing left to work on".into()
    } else {
        "had budget left".into()
    }
}

/// What runs before any idea: the prompt, then each pinned task, up to
/// `max_tasks` in all; the pins that do not fit wait for the next night.
fn runs_first(
    prompt: Option<&str>,
    pins: &[String],
    max_tasks: usize,
) -> (Vec<String>, Vec<String>) {
    let mut first: Vec<String> = prompt.map(str::to_string).into_iter().collect();
    let mut wait = Vec::new();
    for pin in pins.iter().filter(|p| Some(p.as_str()) != prompt) {
        if first.len() < max_tasks {
            first.push(pin.clone());
        } else {
            wait.push(pin.clone());
        }
    }
    (first, wait)
}

fn picker_order(states: &[AgentState], picker: Option<&str>) -> Vec<usize> {
    const PREFERENCE: &[&str] = &[
        "claude", "codex", "agy", "gemini", "cursor", "copilot", "grok",
    ];
    let mut order: Vec<usize> = (0..states.len()).collect();
    order.sort_by_key(|&i| {
        let name = states[i].agent.name.as_str();
        let chosen = picker == Some(name);
        let left = states[i].usage.left_percent.unwrap_or(50.0);
        let pref = PREFERENCE
            .iter()
            .position(|p| *p == name)
            .unwrap_or(PREFERENCE.len());
        (!chosen, -(left as i64), pref, name.to_string())
    });
    order
}

mod worker;

#[cfg(test)]
mod tests;
