use std::collections::HashMap;

use serde::{Deserialize, Serialize};

use super::common::{AgentStatus, ReadFormat, ReadSource, SplitDirection};
use super::panes::ResumeHintInfo;
use crate::cli::agent::bindings;
use crate::cli::projection::{
    boolean, choices, cli_params, optional_text, parse_choice, Field, Input,
};
use crate::security::grants::Grants;

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentReadParams => AgentReadProjection {
        pub target: String => Field::new(String::new()).input(bindings::target()),
        pub source: ReadSource => Field::new(ReadSource::Recent).input(bindings::source()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub lines: Option<u32> => Field::new(None).input(bindings::lines()),
        #[serde(default)]
        pub format: ReadFormat => Field::new(ReadFormat::Text)
            .input(bindings::format()).input(bindings::ansi()),
        #[serde(default = "super::common::default_true")]
        pub strip_ansi: bool => Field::new(true),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentSendKeysParams => AgentSendKeysProjection {
        pub target: String => Field::new(String::new()).input(bindings::target()),
        pub keys: Vec<String> => Field::new(Vec::new()).input(bindings::keys()),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentWaitParams => AgentWaitProjection {
        pub target: String => Field::new(String::new()).input(bindings::target()),
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub until: Vec<AgentStatus> => Field::new(Vec::new()).input(bindings::until()
            .help("State to match; repeat for more than one state")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timeout_ms: Option<u64> => Field::new(None).input(bindings::timeout()
            .help("Fail after this many milliseconds")),
        /// Longest a rate-limited agent is parked before the wait gives up on
        /// it, in milliseconds; the flag's `--park-max`, or four hours.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub park_max_ms: Option<u64> => Field::new(None).input(bindings::park_max()),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentPromptWaitOptions => AgentPromptWaitProjection {
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub until: Vec<AgentStatus> => Field::new(Vec::new()).input(bindings::until()
            .help("State to match after --wait; repeat for more than one state")),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timeout_ms: Option<u64> => Field::new(None).input(bindings::timeout()
            .help("Fail after this many milliseconds")),
        /// As for `agent wait`: longest a rate-limited agent is parked first.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub park_max_ms: Option<u64> => Field::new(None).input(bindings::park_max()),
        #[serde(skip)]
        #[schemars(skip)]
        pub(crate) submission_deadline: Option<std::time::Instant> => Field::new(None::<std::time::Instant>),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentRenameParams => AgentRenameProjection {
        pub target: String => Field::new(String::new()).input(bindings::target()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub name: Option<String> => Field::new(None)
            .input(bindings::rename_name()).input(bindings::clear_name()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentViewSetParams {
    pub source: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub filter: Option<AgentViewFilter>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub sort: Vec<AgentViewSort>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
pub struct AgentViewClearParams {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum AgentViewFilter {
    All {
        filters: Vec<AgentViewFilter>,
    },
    Any {
        filters: Vec<AgentViewFilter>,
    },
    Not {
        filter: Box<AgentViewFilter>,
    },
    Eq {
        field: AgentViewField,
        value: AgentViewValue,
    },
    In {
        field: AgentViewField,
        values: Vec<AgentViewValue>,
    },
    Exists {
        field: AgentViewField,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum AgentViewField {
    Builtin(AgentViewBuiltinField),
    Token { token: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentViewBuiltinField {
    Status,
    WorkspaceId,
    TabId,
    PaneId,
    Agent,
    Seen,
    StateChangeSeq,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum AgentViewValue {
    String(String),
    Bool(bool),
    Number(u64),
    Context { context: AgentViewContext },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentViewContext {
    CurrentWorkspaceId,
    CurrentTabId,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentViewSort {
    pub field: AgentViewSortField,
    #[serde(default)]
    pub order: AgentViewSortOrder,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(untagged)]
pub enum AgentViewSortField {
    Builtin(AgentViewBuiltinSortField),
    Token { token: String },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentViewBuiltinSortField {
    WorkspaceOrder,
    TabOrder,
    PaneOrder,
    Attention,
    Status,
    Agent,
    Seen,
    StateChangeSeq,
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum AgentViewSortOrder {
    #[default]
    Asc,
    Desc,
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentStartParams => AgentStartProjection {
        pub name: String => Field::new(String::new()).input(bindings::text_position("name", "NAME", 0)),
        pub kind: String => Field::new(String::new()).input(bindings::kind()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String> => bindings::model(),
        pub pane_id: String => Field::new(String::new()).input(bindings::pane()),
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub args: Vec<String> => Field::new(Vec::new()).input(bindings::agent_args()),
        /// Identity slot: the kind's configuration home is moved to `<config_dir>/slots/<kind>/<slot>/`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub slot: Option<String> => Field::new(None).input(bindings::slot()),
        /// Environment overrides. A value sets the variable for the agent; `null` passes the
        /// pane shell's value through the environment allow-list.
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        pub env: HashMap<String, Option<String>> => Field::new(HashMap::new()).input(bindings::env()),
        /// Startup timeout in milliseconds. Values must be greater than 3000 and at most 300000.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timeout_ms: Option<u64> => Field::new(None).input(bindings::timeout()
            .help("Wait for interactive readiness (default: 30000; max: 300000)")),
        /// Which driver to run the agent through. `agent.start` defaults to the
        /// agent's terminal UI (`pty`); `agent.spawn` defaults to `auto`.
        #[serde(default = "driver_preference_pty")]
        pub driver: crate::driver::DriverPreference => Field::new(crate::driver::DriverPreference::Pty)
            .input(bindings::driver()),
        /// Isolation the agent runs with: `inherit` (the repository's required level,
        /// `none` for a trusted one) or an explicit level. A level this host cannot
        /// provide fails with `isolation_unavailable`; nothing is downgraded.
        #[serde(default)]
        pub isolation: super::IsolationRequest => Field::new(super::IsolationRequest::Inherit)
            .input(super::isolation_input()),
    }
}

fn driver_preference_pty() -> crate::driver::DriverPreference {
    crate::driver::DriverPreference::Pty
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct AgentSlotsParams => AgentSlotsProjection {
        /// Only slots of this kind; every kind when absent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub kind: Option<String> => Field::new(None).input(bindings::optional_kind()),
        /// CLI-only: print the JSON response instead of text columns.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => Field::new(false).input(crate::cli::projection::boolean("json", true)),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentSpawnParams => AgentSpawnProjection {
        pub name: String => Field::new(String::new()).input(bindings::text_position("name", "NAME", 0)),
        pub kind: String => Field::new(String::new()).input(bindings::kind()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub model: Option<String> => bindings::model(),
        /// Pane to split; the server falls back to `caller_pane_id`, then the focused pane.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => Field::new(None).input(bindings::optional_pane()),
        /// Split the focused pane of this tab instead of `pane_id`/`caller_pane_id`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub tab_id: Option<String> => Field::new(None).input(optional_text("tab", "ID")
            .configure(|arg| arg.conflicts_with("pane"))),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cwd: Option<String> => Field::new(None).input(optional_text("cwd", "PATH").path()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub direction: Option<SplitDirection> => Field::new(None).input(Input::value("direction", "DIRECTION", |slot, value| {
            *slot = Some(parse_choice(crate::cli::pane::bindings::SPLITS, "split direction", value)?);
            Ok(())
        }).configure(|arg| choices(arg, crate::cli::pane::bindings::SPLITS))),
        #[serde(default)]
        pub focus: bool => Field::new(false).input(boolean("focus", true)).input(boolean("no-focus", false)),
        /// Startup readiness timeout in milliseconds, as for `agent.start`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timeout_ms: Option<u64> => Field::new(None).input(bindings::timeout()
            .help("Wait for interactive readiness (default: 30000; max: 300000)")),
        #[serde(default, skip_serializing_if = "Vec::is_empty")]
        pub args: Vec<String> => Field::new(Vec::new()).input(bindings::agent_args()),
        /// The pane the caller runs in; the server splits beside it by default and
        /// the new pane inherits its grants without `manage`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        /// Grants for the new pane, a subset of what the caller may give; the
        /// caller's grants without `manage` when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub grants: Option<Grants> => Field::new(None).input(crate::cli::projection::grants().order(9)),
        /// Team tag applied to the started agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub team: Option<String> => Field::new(None).input(optional_text("team", "TEAM")
            .configure(|arg| arg.help("Tag the started agent with a team"))),
        /// Identity slot, as for `agent.start`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub slot: Option<String> => Field::new(None).input(bindings::slot()),
        /// Environment overrides, as for `agent.start`.
        #[serde(default, skip_serializing_if = "HashMap::is_empty")]
        pub env: HashMap<String, Option<String>> => Field::new(HashMap::new()).input(bindings::env()),
        /// Which driver to run the agent through; `auto` by default, so a spawn
        /// takes ACP when the kind has a runnable adapter, else its native
        /// protocol, else the agent's terminal UI.
        #[serde(default)]
        pub driver: crate::driver::DriverPreference => Field::new(crate::driver::DriverPreference::Auto)
            .input(bindings::driver()),
        /// Most this agent may spend, from the cost ledger, before its pane is
        /// closed. Decimal dollars; omitted, `[budgets] default_max_cost` applies.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub max_cost: Option<crate::ledger::Usd> => Field::new(None::<crate::ledger::Usd>).input(
            crate::cli::projection::Input::value("max-cost", "USD", |slot, value| {
                *slot = Some(crate::ledger::Usd::parse(value).map_err(crate::cli::projection::ParseError::Usage)?);
                Ok(())
            }).configure(|arg| arg.help("Close the agent's pane once it has spent this many US dollars")),
        ),
        /// CLI-only: prompt submitted once the agent is ready.
        #[serde(skip)]
        #[schemars(skip)]
        pub prompt: Option<String> => Field::new(None).input(optional_text("prompt", "TEXT").verbatim()
            .configure(|arg| arg.help("Submit this prompt once the agent is ready"))),
        /// CLI-only: wait for the prompt's settled state, like `agent prompt --wait`.
        #[serde(skip)]
        #[schemars(skip)]
        pub wait: bool => Field::new(false).input(Input::flag("wait", |slot, _| {
            *slot = true;
            Ok(())
        }).configure(|arg| arg.requires("prompt").help("Wait for the prompted agent to settle"))),
        /// Isolation, as for `agent.start`. `worktree` creates the worktree first and
        /// starts the agent in its root pane instead of a split.
        #[serde(default)]
        pub isolation: super::IsolationRequest => Field::new(super::IsolationRequest::Inherit)
            .input(super::isolation_input()),
    }
}

/// One agent-to-agent message as stored in the recipient's inbox.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentMessage {
    /// `m<N>`, unique while the server runs.
    pub id: String,
    /// Sender identity: the sender's agent name, its pane id, or `user`.
    pub from: String,
    /// Who the sender is, as the server derived it from the authenticated caller.
    #[serde(default)]
    pub sender_kind: AgentSenderKind,
    /// Recipient identity: agent name, pane id, or `user`.
    pub to: String,
    pub body: String,
    /// Unix milliseconds.
    pub ts: u64,
    /// The body has been submitted into the recipient pane.
    pub injected: bool,
    /// The recipient listed it with `agent inbox`.
    pub read: bool,
}

/// How a message reaches its recipient.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum AgentMessageMode {
    /// Store the message and submit it when the recipient settles.
    #[default]
    Queue,
    /// Deliver through the recipient's own hook surface. A kind without one
    /// refuses with `agent_hook_unsupported` and nothing is stored.
    Hook,
    /// Hook a `working` recipient now; otherwise queue.
    Steer,
}

/// One message waiting in a pane's mail spool for its own hooks to deliver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentMailRecord {
    /// Unique while the spool entry exists.
    pub id: String,
    /// Unix milliseconds.
    pub ts: u64,
    /// Sender identity, as `AgentMessage.from`.
    pub sender: String,
    pub sender_kind: AgentSenderKind,
    /// The body as sent.
    pub text: String,
    /// The header and body the recipient's hook emits: fenced unless the sender is `user`.
    pub fenced_text: String,
    /// `hook` or `steer`.
    pub mode: String,
}

/// `agent.mail_take`: a pane's own hook takes the messages waiting for it, then
/// acknowledges them once it has emitted them.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentMailTakeParams {
    /// The pane the caller runs in.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_pane_id: Option<String>,
    /// Set by the api layer from the request envelope: the pid of the sending
    /// process, as for `agent.send`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caller_pid: Option<u32>,
    /// `true` once the hook emitted the messages it was handed: they are deleted.
    /// Without it the messages are handed out and kept until acknowledged.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub ack: bool,
}

/// Who a message came from, derived by the server from the authenticated caller
/// and never taken from the request.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum AgentSenderKind {
    /// A CLI run by the human, the TUI, or a plain shell pane.
    #[default]
    User,
    /// A pane that hosts an agent.
    Agent,
    /// A scoped api token.
    Token,
    /// Web content Orbix fetched on the user's behalf, such as a GitHub pull
    /// request through `gh` (`pr.diff`, `pr.route`); fenced as untrusted.
    Web,
}

/// What happened to a message right after `agent.send` stored it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum AgentDelivery {
    /// Submitted into the recipient pane now.
    Injected,
    /// Stored; submitted automatically when the recipient next settles.
    Queued,
    /// Stored only (`inject: false`).
    Inbox,
    /// Written to the recipient pane's mail spool for its own hooks to deliver.
    Hooked,
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentBroadcastParams => AgentBroadcastProjection {
        // Not verbatim: as the first operand it would otherwise swallow `--help`. Leading
        // dashes are still accepted through `allow_hyphen_values`, or after `--`.
        pub text: String => Field::new(String::new()).input(bindings::text_position("text", "TEXT", 0)),
        /// The pane the caller runs in; its agent is excluded from the recipients.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub from_pane_id: Option<String> => Field::new(None::<String>),
        /// Restrict recipients to this team.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub team: Option<String> => Field::new(None).input(optional_text("team", "TEAM")
            .configure(|arg| arg.help("Only agents tagged with this team"))),
        #[serde(default)]
        pub inject: bool => Field::new(true).input(boolean("no-inject", false)),
        /// How the message reaches every recipient; `queue` by default.
        #[serde(default)]
        pub mode: AgentMessageMode => Field::new(AgentMessageMode::Queue).input(bindings::mode()),
        /// Always refused with `message_origin_invalid`: the sender is derived from
        /// the caller, never stated by the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub from_user: Option<bool> => Field::new(None::<bool>),
        /// Set by the api layer for a token caller only, as `token:<id>`: a pane
        /// caller leaves it unset and the server names the sender from its pane.
        /// A request that states it is refused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub sender_kind: Option<String> => Field::new(None::<String>),
        /// Set by the api layer from the request envelope for a pane caller: the
        /// pid of the process that sent the request. A pane that hosts no agent
        /// speaks as the human only when that process is a command typed at the
        /// pane's prompt; anything else the pane runs is an unnamed agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pid: Option<u32> => Field::new(None::<u32>),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub interrupt: bool => Field::new(false).input(boolean("interrupt", true)),
    }
}

/// Per-recipient outcome of `agent.broadcast` (and of a team `agent.send`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentSendResult {
    pub to: String,
    pub ok: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delivery: Option<AgentDelivery>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_status: Option<AgentStatus>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<AgentMessage>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<super::ErrorBody>,
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentTagParams => AgentTagProjection {
        pub target: String => Field::new(String::new()).input(bindings::target()),
        /// Team tag used for `--team` sends and broadcasts; `None` (or `--clear`) removes it.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub team: Option<String> => Field::new(None)
            .input(optional_text("team", "TEAM").configure(|arg| {
                arg.help("Team tag for message routing; names use the agent-name grammar")
            }))
            .input(Input::flag("clear", |slot, _| {
                *slot = None;
                Ok(())
            })),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentSendParams => AgentSendProjection {
        /// Live agent name or pane id hosting an agent; `user` addresses the human.
        pub to: String => Field::new(String::new()).input(bindings::text_position("to", "TO", 0)),
        pub text: String => Field::new(String::new()).input(
            bindings::text_position("text", "TEXT", 1).verbatim(),
        ),
        /// The pane the caller runs in; identifies the sender.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub from_pane_id: Option<String> => Field::new(None::<String>),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub team: bool => Field::new(false).input(boolean("team", true)),
        #[serde(default)]
        pub inject: bool => Field::new(true).input(boolean("no-inject", false)),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub interrupt: bool => Field::new(false).input(boolean("interrupt", true)),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub wait: bool => Field::new(false).input(Input::flag("wait", |slot, _| {
            *slot = true;
            Ok(())
        }).configure(|arg| arg.conflicts_with("no-inject").conflicts_with("team").help("Wait for injection and the recipient's next settled state"))),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timeout_ms: Option<u64> => Field::new(None).input(
            bindings::timeout().configure(|arg| arg.requires("wait")),
        ),
        /// How the message reaches the recipient; `queue` by default.
        #[serde(default)]
        pub mode: AgentMessageMode => Field::new(AgentMessageMode::Queue).input(bindings::mode()),
        /// Always refused with `message_origin_invalid`: the sender is derived from
        /// the caller, never stated by the request.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub from_user: Option<bool> => Field::new(None::<bool>),
        /// Set by the api layer for a token caller only, as `token:<id>`: a pane
        /// caller leaves it unset and the server names the sender from its pane.
        /// A request that states it is refused.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub sender_kind: Option<String> => Field::new(None::<String>),
        /// Set by the api layer from the request envelope for a pane caller: the
        /// pid of the process that sent the request. A pane that hosts no agent
        /// speaks as the human only when that process is a command typed at the
        /// pane's prompt; anything else the pane runs is an unnamed agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pid: Option<u32> => Field::new(None::<u32>),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentInboxParams => AgentInboxProjection {
        /// The pane the caller runs in; selects the caller agent's inbox, else `user`'s.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        /// Set by the api layer from the request envelope: the pid of the process
        /// that sent the request, which decides whether a pane without an agent
        /// speaks as the human (a command typed at its prompt) or as an unnamed agent.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pid: Option<u32> => Field::new(None::<u32>),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub all: bool => Field::new(false).input(boolean("all", true)),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub wait: bool => Field::new(false).input(boolean("wait", true)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub timeout_ms: Option<u64> => Field::new(None).input(
            bindings::timeout().configure(|arg| arg.requires("wait")),
        ),
        /// CLI-only: accepted for symmetry; JSON is the only output format.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => Field::new(false).input(boolean("json", true)),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct AgentPromptParams => AgentPromptProjection {
        pub target: String => Field::new(String::new()).input(bindings::target()),
        pub text: String => Field::new(String::new()).input(bindings::text_position("text", "TEXT", 1).verbatim()),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub wait: Option<AgentPromptWaitOptions> => Field::new(None).input(bindings::wait_presence()),
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentInfo {
    pub terminal_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Team tag, present only while the agent is tagged with one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Model the agent was started with through `agent.start`/`agent.spawn`, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terminal_title_stripped: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub display_agent: Option<String>,
    pub agent_status: AgentStatus,
    /// Why the agent is blocked, when a detector or reporter said so.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<crate::detect::BlockedReason>,
    /// While rate limited: when the usage limit lifts, RFC 3339. Absent once
    /// that time has passed or the agent is not rate limited.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub screen_detection_skipped: bool,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    pub state_labels: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "HashMap::is_empty")]
    #[schemars(schema_with = "super::common::metadata_token_values_schema")]
    pub tokens: HashMap<String, String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_session: Option<AgentSessionInfo>,
    pub workspace_id: String,
    pub tab_id: String,
    pub pane_id: String,
    pub focused: bool,
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub launch_pending: bool,
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub interactive_ready: bool,
    #[serde(default)]
    pub state_change_seq: u64,
    /// Grants of the pane hosting the agent; see `PaneInfo.grants`.
    #[serde(default = "Grants::all")]
    pub grants: Grants,
    /// Messages waiting in the pane's mail spool for its own hooks.
    #[serde(default, skip_serializing_if = "super::is_zero")]
    pub pending_mail: usize,
    /// The current idle transition completed work, independently of who has viewed it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completion_seq: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub foreground_cwd: Option<String>,
    pub revision: u64,
    /// The last accepted OSC 7577 resume report of the agent's pane, when any.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resume_hint: Option<ResumeHintInfo>,
    /// The driver the agent was started through (`agent start|spawn --driver`):
    /// the tier the spawn negotiated, what it offers, and its session and cost
    /// when the tier reports them. Absent for an agent Orbix only detected.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub driver: Option<DriverInfo>,
    /// The isolation the agent was started with, when it carries one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isolation: Option<super::IsolationInfo>,
}

/// The structured driver an agent runs through.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DriverInfo {
    /// The tier the spawn got: `acp` and `native` run through the in-pane
    /// bridge, `pty` is the agent's own terminal UI.
    pub tier: crate::driver::DriverTier,
    /// The agent's session id, once the tier reported one; saved with the
    /// session and used to resume the conversation after a restart.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    /// What the tier offers: programmatic approvals, session resume, cost events.
    pub capabilities: crate::driver::DriverCapabilities,
    /// The last usage or cost report of the tier.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cost: Option<DriverCost>,
    /// Whether the bridge of a structured tier is connected to this server.
    /// `false` while a restored bridge has not come up yet, or after it exited.
    #[serde(default, skip_serializing_if = "super::is_false")]
    pub connected: bool,
}

/// Usage and cost as the tier reported them last; every figure is optional
/// because agents differ in what they know.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DriverCost {
    /// Cost in US dollars.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub usd: Option<f64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<u64>,
    /// The model of the last report, when the agent names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
}

/// One supported interactive agent kind and how it selects a model.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentKindInfo {
    pub kind: String,
    pub executable: String,
    /// Native model flag for `agent.start --model`; absent when the kind has none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model_flag: Option<String>,
    /// Environment variable the kind's own CLI reads for its default model, when it has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_model_env: Option<String>,
    /// Variables that move the kind's configuration home, which `--slot` sets. Empty for kinds
    /// that document none; those reject `--slot` with `agent_slot_unsupported`.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub config_dir_envs: Vec<String>,
    /// The kind's documented ACP command, when it has one; `agent spawn --driver auto`
    /// picks it when the program it names is runnable. Absent for kinds without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub acp: Option<Vec<String>>,
    /// The kind's documented native-protocol command, when it has one; the tier `auto`
    /// takes when the kind has no runnable ACP adapter. Absent for kinds without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub native: Option<Vec<String>>,
}

impl AgentKindInfo {
    pub(crate) fn for_agent(agent: crate::detect::Agent) -> Self {
        let model_flag = crate::detect::interactive_agent_model_flag(agent);
        let command = |command: Option<crate::driver::DriverCommand>| {
            command.map(|command| command.argv.iter().map(|arg| (*arg).to_string()).collect())
        };
        Self {
            kind: crate::detect::agent_label(agent).to_string(),
            executable: crate::detect::interactive_agent_executable(agent).to_string(),
            model_flag: model_flag.map(|flag| flag.flag.to_string()),
            default_model_env: model_flag
                .and_then(|flag| flag.default_model_env)
                .map(str::to_string),
            config_dir_envs: crate::detect::agent_config_dir_envs(agent)
                .map(|names| names.iter().map(|name| (*name).to_string()).collect())
                .unwrap_or_default(),
            acp: command(crate::driver::acp_command(agent)),
            native: command(crate::driver::native_command(agent)),
        }
    }

    /// Every supported kind, in `--kind` completion order.
    pub(crate) fn all() -> Vec<Self> {
        crate::detect::Agent::ALL
            .into_iter()
            .map(Self::for_agent)
            .collect()
    }
}

/// One identity slot directory created by `agent start --slot`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentSlotInfo {
    pub kind: String,
    pub name: String,
    pub path: String,
    /// Total size of the files inside the slot.
    pub size_bytes: u64,
    /// Modification time of the newest file inside the slot, in milliseconds since the Unix epoch.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_used_ms: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct AgentSessionInfo {
    pub source: String,
    pub agent: String,
    pub kind: crate::agent_resume::AgentSessionRefKind,
    pub value: String,
}
