//! Shared work for several agents in one repository: the task list with atomic
//! claims (`task.*`) and file reservations (`reserve.*`). Every method is scoped
//! to the repository of the caller's `cwd` (its git common directory, so every
//! worktree of a repository shares one list), else to `cwd` itself.

use serde::{Deserialize, Serialize};

use crate::cli::projection::{
    boolean, choices, cli_params, optional_text, parse_choice, Choice, Field, Input, ParseError,
};

/// Where a task is.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatus {
    /// Nobody holds it.
    #[default]
    Open,
    /// One holder claimed it and has not finished it.
    Claimed,
    /// The holder finished it.
    Done,
}

/// Which tasks `task.list` returns.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum TaskStatusFilter {
    #[default]
    Open,
    Claimed,
    Done,
    /// Every task, whatever its status.
    All,
}

/// The CLI spellings of [`TaskStatusFilter`], for `--status`.
pub const TASK_STATUS_FILTERS: &[Choice<TaskStatusFilter>] = &[
    Choice::new("open", TaskStatusFilter::Open),
    Choice::new("claimed", TaskStatusFilter::Claimed),
    Choice::new("done", TaskStatusFilter::Done),
    Choice::new("all", TaskStatusFilter::All),
];

/// Who holds a task or a reservation: the agent's name when the caller's pane
/// has one, and that pane. The server derives both from the authenticated
/// caller; a request from inside a pane cannot name another holder. The human
/// outside any pane has neither, or an agent name stated with `--agent`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Deserialize, Serialize, schemars::JsonSchema)]
pub struct TaskHolder {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
}

impl TaskHolder {
    /// The name reports use: the agent, else the pane, else `user`.
    pub fn name(&self) -> String {
        self.agent
            .clone()
            .or_else(|| self.pane_id.clone())
            .unwrap_or_else(|| USER_HOLDER.to_owned())
    }

    /// The same pane is the same holder whatever its agent is called; callers
    /// outside a pane are the same holder when they name the same agent.
    pub(crate) fn matches(&self, other: &TaskHolder) -> bool {
        match (&self.pane_id, &other.pane_id) {
            (Some(pane), Some(other_pane)) => pane == other_pane,
            _ => self.pane_id.is_none() && other.pane_id.is_none() && self.agent == other.agent,
        }
    }

    /// The holder behind a reservation's `agent` and `pane_id`.
    pub(crate) fn of(agent: Option<&str>, pane_id: Option<&str>) -> Self {
        Self {
            agent: agent.map(str::to_owned),
            pane_id: pane_id.map(str::to_owned),
        }
    }
}

/// What [`TaskHolder::name`] returns for the human outside any pane.
pub const USER_HOLDER: &str = "user";

/// One task of a list. Notes and summaries are redacted before they are stored.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct TaskRecord {
    /// Short and stable within the scope, like `t3`.
    pub id: String,
    pub status: TaskStatus,
    pub title: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notes: Option<String>,
    /// Higher comes first in `task.list`.
    pub priority: i64,
    /// Unix milliseconds.
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_by: Option<TaskHolder>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claimed_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub done_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub summary: Option<String>,
}

/// One active file reservation: a repo-relative path held by one holder until
/// `expires_at`. Any path equal to it, under it, or above it conflicts with it
/// while it is active, unless the same holder asks.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct Reservation {
    /// Repo-relative, `/`-separated.
    pub path: String,
    /// The agent's name, else the pane id, else `user`.
    pub holder: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    /// The task the reservation serves, when given.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    /// Unix milliseconds.
    pub since: u64,
    /// Unix milliseconds; absent when the reservation does not expire.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
}

fn cwd() -> Field<String> {
    Field::new(String::new())
}

fn task_id() -> Field<String> {
    Field::new(String::new()).input(Input::positional("task", 0, |slot: &mut String, value| {
        *slot = value.to_owned();
        Ok(())
    }))
}

/// The title: one operand, so `--notes` and `--priority` may follow it.
fn title() -> Input<String> {
    Input::positional("title", 0, |slot: &mut String, value| {
        *slot = value.to_owned();
        Ok(())
    })
    .value_name("TITLE")
}

fn status() -> Field<TaskStatusFilter> {
    Field::new(TaskStatusFilter::Open).input(
        Input::value("status", "STATUS", |slot: &mut TaskStatusFilter, value| {
            *slot = parse_choice(TASK_STATUS_FILTERS, "task status", value)?;
            Ok(())
        })
        .configure(|argument| {
            choices(argument, TASK_STATUS_FILTERS)
                .help("Tasks to list: open (default), claimed, done, or all")
        }),
    )
}

fn agent() -> Field<Option<String>> {
    Field::new(None).input(optional_text("agent", "NAME").configure(|argument| {
        argument.help("Hold as this agent; only for a caller outside any pane")
    }))
}

fn json() -> Field<bool> {
    Field::new(false).input(boolean("json", true))
}

cli_params! {
    /// `task.add`: one open task in the caller's repository list.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct TaskAddParams => TaskAddProjection {
        /// Absolute working directory of the caller; the list is the repository's
        /// (git common directory), else this directory.
        pub cwd: String => cwd(),
        pub title: String => Field::new(String::new()).input(title()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub notes: Option<String> => Field::new(None).input(optional_text("notes", "TEXT").verbatim()
            .configure(|argument| argument.help("Redacted notes for whoever claims the task"))),
        #[serde(default)]
        pub priority: i64 => Field::new(0).input(Input::value("priority", "N", |slot: &mut i64, value| {
            *slot = value.parse().map_err(|_| ParseError::Usage(format!("--priority must be an integer, got {value}")))?;
            Ok(())
        }).configure(|argument| argument.help("Higher comes first in task list (default 0)"))),
    }
}

cli_params! {
    /// `task.list`: the tasks of the caller's repository list.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct TaskListParams => TaskListProjection {
        pub cwd: String => cwd(),
        #[serde(default)]
        pub status: TaskStatusFilter => status(),
        /// CLI-only: print the JSON envelope instead of columns.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

cli_params! {
    /// `task.claim`: the first claimant wins; anyone else gets `task_already_claimed`.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct TaskClaimParams => TaskClaimProjection {
        pub cwd: String => cwd(),
        pub task_id: String => task_id(),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String> => agent(),
        /// The pane the caller runs in; the holder is that pane and its agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pid: Option<u32> => caller_pid(),
    }
}

cli_params! {
    /// `task.done`: the holder marks the task finished, with an optional summary.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct TaskDoneParams => TaskDoneProjection {
        pub cwd: String => cwd(),
        pub task_id: String => task_id(),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub summary: Option<String> => Field::new(None).input(optional_text("summary", "TEXT").verbatim()
            .configure(|argument| argument.help("What was done; redacted before it is stored"))),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pid: Option<u32> => caller_pid(),
    }
}

cli_params! {
    /// `task.release`: the holder gives a claimed task back to the list.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct TaskReleaseParams => TaskReleaseProjection {
        pub cwd: String => cwd(),
        pub task_id: String => task_id(),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pid: Option<u32> => caller_pid(),
    }
}

/// One or more operands, each one path, so `--ttl` and the other options may
/// follow them. `required` is false for a command that takes `--all` instead.
fn paths(required: bool) -> Field<Vec<String>> {
    Field::new(Vec::new()).input(
        Input::<Vec<String>>::positional("path", 0, |slot: &mut Vec<String>, value| {
            slot.push(value.to_owned());
            Ok(())
        })
        .value_name("FILE")
        .configure(move |argument| {
            let argument = argument.allow_hyphen_values(false).num_args(1..).help(
                "Repository path to reserve or release; a directory covers everything under it",
            );
            if required {
                argument.required(true)
            } else {
                argument.required(false).required_unless_present("all")
            }
        }),
    )
}

fn all() -> Field<bool> {
    Field::new(false).input(
        boolean("all", true)
            .configure(|argument| argument.help("Release every reservation the caller holds")),
    )
}

fn ttl() -> Field<Option<u64>> {
    Field::new(None).input(Input::value("ttl", "DURATION", |slot: &mut Option<u64>, value| {
        *slot = Some(crate::security::tokens::parse_ttl(value)?);
        Ok(())
    }).configure(|argument| argument.help(
        "How long the reservation lasts, for example 30m, 24h, or 7d; 0 never expires. Default [tasks] reservation_ttl",
    )))
}

cli_params! {
    /// `reserve.create`: reserve every path for the caller, or nothing when any
    /// of them conflicts with another holder's reservation.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct ReserveCreateParams => ReserveCreateProjection {
        pub cwd: String => cwd(),
        /// Repo-relative paths; an absolute path must lie inside the repository.
        #[schemars(length(min = 1))]
        pub paths: Vec<String> => paths(true),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub agent: Option<String> => agent(),
        /// The task the paths are reserved for; it must exist in the scope.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub task: Option<String> => Field::new(None).input(optional_text("task", "ID")
            .configure(|argument| argument.help("Link the reservation to this task of the same list"))),
        /// Lifetime in milliseconds; `0` never expires. Default `[tasks] reservation_ttl`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub ttl_ms: Option<u64> => ttl(),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pid: Option<u32> => caller_pid(),
        /// CLI-only: print the JSON envelope instead of lines.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

cli_params! {
    /// `reserve.list`: every active reservation of the caller's repository list.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct ReserveListParams => ReserveListProjection {
        pub cwd: String => cwd(),
        /// CLI-only: print the JSON envelope instead of columns.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

cli_params! {
    /// `reserve.release`: give paths back. The holder releases its own paths, or
    /// every one of them with `all`; the human outside a pane releases anyone's.
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct ReserveReleaseParams => ReserveReleaseProjection {
        pub cwd: String => cwd(),
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub paths: Vec<String> => paths(false),
        #[serde(default, skip_serializing_if = "is_false")]
        pub all: bool => all(),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pid: Option<u32> => caller_pid(),
        /// CLI-only: print the JSON envelope instead of lines.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => json(),
    }
}

/// Set by the api layer from the request envelope, as for `orchestrate.run`:
/// the pid of the sending process, kept only for a command typed at the pane's
/// prompt, which makes the caller the human.
fn caller_pid() -> Field<Option<u32>> {
    Field::new(None::<u32>)
}

fn is_false(value: &bool) -> bool {
    !*value
}
