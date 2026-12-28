//! Declarative multi-agent runs: the plan (`orchestrate.run`), its live record, and reports.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::agents::AgentDelivery;
use super::common::AgentStatus;
use super::ErrorBody;
use crate::cli::agent::bindings::{model, optional_kind};
use crate::cli::projection::{boolean, cli_params, optional_text, Field, Input, ParseError};

/// How worker panes are arranged around the caller pane.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrateLayout {
    /// First worker splits right from the caller; each next worker splits down from its
    /// predecessor (lead on the left, workers stacked on the right).
    #[default]
    Auto,
    /// Every worker splits right from the caller pane.
    Right,
    /// Every worker splits down from the caller pane.
    Down,
}

/// A worker's isolated checkout, created with `worktree.create` before the agent starts.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum OrchestrateWorktree {
    /// Branch name; the path follows `worktree.create` defaults.
    Branch(String),
    /// Explicit `worktree.create` fields.
    Spec {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        branch: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        path: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        base: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        label: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OrchestrateWorkerSpec {
    /// Agent name; unique within the plan and among live agents.
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// Native agent arguments, placed after `--` for the agent executable.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub args: Vec<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<OrchestrateWorktree>,
    /// Isolation the worker runs with, as for `agent.start`: `inherit` by default.
    /// `worktree` creates the worker's worktree (a default detached one when the plan
    /// names none) and starts the agent in its root pane.
    #[serde(default)]
    pub isolation: super::IsolationRequest,
    /// The message sent to the worker once it is ready.
    pub task: String,
}

cli_params! {
    /// The plan itself: `orchestrate.run` takes it verbatim. The CLI-only fields are not
    /// part of the wire shape.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct OrchestrateRunParams => OrchestrateRunProjection {
        /// CLI-only: plan path, or `-` for stdin.
        #[serde(skip)]
        #[schemars(skip)]
        pub plan_path: String => Field::new(String::new()).input(Input::positional("plan", 0, |slot, value| {
            *slot = value.to_owned();
            Ok(())
        }).value_name("PLAN")),
        /// CLI-only: answer with the run record immediately (plan `wait: false`).
        #[serde(skip)]
        #[schemars(skip)]
        pub no_wait: bool => Field::new(false).input(boolean("no-wait", true)),
        /// CLI-only: overrides the plan's `timeout`.
        #[serde(skip)]
        #[schemars(skip)]
        pub timeout_override_ms: Option<u64> => Field::new(None::<u64>).input(
            crate::cli::agent::bindings::timeout().configure(|arg| {
                arg.help("Bound readiness and settling (overrides the plan's timeout)")
            }),
        ),
        /// Tagged on every worker.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub team: Option<String> => Field::new(None::<String>),
        #[serde(default)]
        pub layout: OrchestrateLayout => Field::new(OrchestrateLayout::Auto),
        /// Wait for every worker to settle and answer with the report.
        #[serde(default = "super::common::default_true")]
        pub wait: bool => Field::new(true),
        /// Milliseconds allowed for readiness plus settling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timeout: Option<u64> => Field::new(None::<u64>),
        /// Most the run's workers may spend in total, from the cost ledger,
        /// before the run is stopped as `budget_exceeded`. Decimal dollars;
        /// omitted, `[budgets] default_max_cost` applies.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_cost: Option<crate::ledger::Usd> => max_cost(),
        /// Longest a worker waits for a usage limit to reset before the run
        /// gives up on it; the plan's `park_max_ms`, or four hours.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub park_max_ms: Option<u64> => park_max(),
        #[serde(default)]
        pub workers: Vec<OrchestrateWorkerSpec> => Field::new(Vec::<OrchestrateWorkerSpec>::new()),
        /// The pane the caller runs in; workers spawn beside it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        /// Set by the api layer from the request envelope: the pid of the sending
        /// process, which decides whether a pane without an agent speaks as the
        /// human; the run's tasks and reply reads speak and read as that caller.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pid: Option<u32> => Field::new(None::<u32>),
        /// Set by the api layer when the run starts: `[budgets] default_max_cost`
        /// in micro-dollars, which `max_cost` overrides. Never on the wire.
        #[serde(skip)]
        #[schemars(skip)]
        pub(crate) default_max_cost_micros: i64 => Field::new(0_i64),
        /// Set by the api layer when the run starts: the tier its workers launch
        /// through, as `agent spawn --driver`. A plan keeps the terminal.
        #[serde(skip)]
        #[schemars(skip)]
        pub(crate) driver: crate::driver::DriverPreference => Field::new(
            crate::driver::DriverPreference::Pty,
        ),
    }
}

/// `--max-cost USD`: most a run's workers may spend in total before the run is
/// stopped as `budget_exceeded`; `[budgets] default_max_cost` when omitted.
fn max_cost() -> Field<Option<crate::ledger::Usd>> {
    Field::new(None::<crate::ledger::Usd>).input(
        crate::cli::projection::Input::value("max-cost", "USD", |slot, value| {
            *slot = Some(
                crate::ledger::Usd::parse(value)
                    .map_err(crate::cli::projection::ParseError::Usage)?,
            );
            Ok(())
        })
        .configure(|arg| arg.help("Stop the run once its workers have spent this many US dollars")),
    )
}

/// `--park-max DURATION`: longest a worker waits for a usage limit to reset
/// before the run gives up on it; four hours when omitted.
fn park_max() -> Field<Option<u64>> {
    Field::new(None::<u64>).input(
        crate::cli::projection::Input::value("park-max", "DURATION", |slot, value| {
            *slot = Some(crate::night::util::parse_park_max_ms(value).ok_or_else(|| {
                crate::cli::projection::ParseError::Usage(format!("invalid park-max duration: {value}"))
            })?);
            Ok(())
        }).configure(|arg| arg.help("Longest a rate-limited worker is parked before the run moves on (default 4h, 0 parks never)")),
    )
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct OrchestrateTarget => OrchestrateTargetProjection {
        pub run_id: String => Field::new(String::new()).input(Input::positional("run_id", 0, |slot, value| {
            *slot = value.to_owned();
            Ok(())
        }).value_name("RUN_ID")),
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum OrchestrateStatus {
    #[default]
    Running,
    Done,
    TimedOut,
    Stopped,
    /// The run's `--max-cost` was spent: its worker panes were closed and a
    /// `budget.exceeded` line was journaled.
    BudgetExceeded,
    Failed,
}

impl OrchestrateStatus {
    pub fn is_terminal(self) -> bool {
        !matches!(self, Self::Running)
    }
}

/// One worker as the live run record sees it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OrchestrateWorker {
    pub name: String,
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Empty until the pane exists.
    pub pane_id: String,
    /// Terminal the run created; `stop` only closes panes still showing it.
    pub terminal_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree_path: Option<String>,
    /// The isolation the worker was started with, once it was.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<super::IsolationInfo>,
    pub task: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task_delivery: Option<AgentDelivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    /// `inbox` when the worker messaged the caller back, `read` for the pane tail.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OrchestrateRun {
    pub run_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    pub layout: OrchestrateLayout,
    pub status: OrchestrateStatus,
    /// Unix milliseconds.
    pub created_at: u64,
    pub workers: Vec<OrchestrateWorker>,
    /// The report's `workers` object once the run finished.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub report: Option<serde_json::Value>,
}

/// One run as `orchestrate.list` reports it: what a fleet view needs, without
/// the workers or the report.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OrchestrateRunSummary {
    pub run_id: String,
    pub status: OrchestrateStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Workers the run started, whatever became of them.
    pub worker_count: usize,
    /// Unix milliseconds, when the run was created.
    pub started_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OrchestrateWorkerReport {
    pub name: String,
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub state: Option<AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<ErrorBody>,
}

pub type OrchestrateReportWorkers = BTreeMap<String, OrchestrateWorkerReport>;

/// The agent kind fan-out workers get when `--kind` is not given.
pub const DEFAULT_FANOUT_KIND: &str = "pi";

cli_params! {
    /// `orchestrate.fanout`: one run of `count` workers that all receive the same
    /// prompt, named `fan-<run>-1..N`, driven by the same machinery as `orchestrate.run`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct FanoutParams => FanoutProjection {
        /// Workers to start; from 1 to 32 (`orchestrate_invalid_plan` outside that).
        pub count: u32 => Field::new(0).input(count()),
        /// The prompt every worker receives, after a short preamble that tells each
        /// worker its index and how `orbix task claim` and `orbix reserve` divide the work.
        pub prompt: String => Field::new(String::new()).input(prompt()),
        /// Agent kind of every worker; `pi` when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub kind: Option<String> => Field::new(None).input(optional_kind()),
        /// Which driver to run every worker through, as `agent spawn --driver`;
        /// `auto` by default.
        #[serde(default)]
        pub driver: crate::driver::DriverPreference => Field::new(crate::driver::DriverPreference::Auto)
            .input(crate::cli::agent::bindings::driver()),
        /// Isolation every worker runs with, as `agent spawn --isolation`; `inherit`
        /// takes the repository's required level, `none` for a trusted one.
        #[serde(default)]
        pub isolation: super::IsolationRequest => Field::new(super::IsolationRequest::Inherit)
            .input(super::isolation_input()),
        /// Most the workers may spend in total, from the cost ledger, before the
        /// run is stopped as `budget_exceeded`; as `orchestrate run --max-cost`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_cost: Option<crate::ledger::Usd> => max_cost(),
        /// Longest a worker waits for a usage limit to reset, as `orchestrate run --park-max`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub park_max_ms: Option<u64> => park_max(),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String> => model(),
        /// Tagged on every worker.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub team: Option<String> => Field::new(None).input(optional_text("team", "TEAM")
            .configure(|arg| arg.help("Tag every worker with a team"))),
        /// Give every worker its own worktree instead of a split.
        #[serde(default)]
        pub worktree: bool => Field::new(false).input(boolean("worktree", true)),
        /// Working directory for every worker; the caller pane's when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cwd: Option<String> => Field::new(None).input(optional_text("cwd", "PATH").path()),
        #[serde(default)]
        pub layout: OrchestrateLayout => Field::new(OrchestrateLayout::Auto),
        /// Wait for every worker to settle and answer with the report.
        #[serde(default = "super::common::default_true")]
        pub wait: bool => Field::new(true),
        /// Milliseconds allowed for readiness plus settling.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timeout: Option<u64> => Field::new(None::<u64>),
        /// CLI-only: answer with the run record immediately.
        #[serde(skip)]
        #[schemars(skip)]
        pub no_wait: bool => Field::new(false).input(boolean("no-wait", true)),
        /// CLI-only: overrides `timeout`.
        #[serde(skip)]
        #[schemars(skip)]
        pub timeout_override_ms: Option<u64> => Field::new(None::<u64>).input(
            crate::cli::agent::bindings::timeout().configure(|arg| arg.help("Bound readiness and settling")),
        ),
        /// CLI-only: a JSON file of tasks to add before the workers start.
        #[serde(skip)]
        #[schemars(skip)]
        pub task_file: Option<String> => Field::new(None).input(optional_text("task-file", "PLAN.json").path()
            .configure(|arg| arg.help("JSON file of tasks to add with task add before the workers start: [{title, notes?, priority?}]"))),
        /// CLI-only: accepted and redundant; JSON is the only output format.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => Field::new(false).input(boolean("json", true)),
        /// The pane the caller runs in; workers spawn beside it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        /// Set by the api layer from the request envelope, as for `orchestrate.run`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pid: Option<u32> => Field::new(None::<u32>),
    }
}

/// `--prompt TEXT`: the one prompt every worker receives.
fn prompt() -> Input<String> {
    Input::value("prompt", "TEXT", |slot: &mut String, value| {
        *slot = value.to_owned();
        Ok(())
    })
    .verbatim()
    .required()
    .configure(|argument| {
        argument.help("The prompt every worker receives, after its coordination preamble")
    })
}

/// `--count N`: a whole number of workers, at least one.
fn count() -> Input<u32> {
    Input::value("count", "N", |slot: &mut u32, value| {
        let parsed: u32 = value.parse().map_err(|_| {
            ParseError::Usage(format!("--count must be a whole number, got {value}"))
        })?;
        if parsed == 0 {
            return Err(ParseError::Usage("--count must be at least 1".into()));
        }
        *slot = parsed;
        Ok(())
    })
    .required()
    .configure(|argument| argument.help("Workers to start, each in its own pane"))
}
