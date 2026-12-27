//! Declarative multi-agent runs: the plan (`orchestrate.run`), its live record, and reports.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use super::agents::AgentDelivery;
use super::common::AgentStatus;
use super::ErrorBody;
use crate::cli::projection::{boolean, cli_params, Field, Input};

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
    }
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
