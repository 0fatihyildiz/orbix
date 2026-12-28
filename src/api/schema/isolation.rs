//! Isolation levels a started agent carries: the level itself, what a caller asks
//! for, what a pane reports, and the `isolation.status` / `repo.*` shapes.

use serde::{Deserialize, Serialize};

use crate::cli::projection::{boolean, cli_params, Choice, Field, Input};

/// Every spelling `--isolation` accepts, in help order. `inherit` asks for the
/// repository's required level; the rest name a level.
pub(crate) const ISOLATION_CHOICES: &[Choice<IsolationRequest>] = &[
    Choice::new("inherit", IsolationRequest::Inherit),
    Choice::new("none", IsolationRequest::None),
    Choice::new("worktree", IsolationRequest::Worktree),
    Choice::new("agent-sandbox", IsolationRequest::AgentSandbox),
    Choice::new("container", IsolationRequest::Container),
    Choice::new("microvm", IsolationRequest::Microvm),
];

/// How far an agent is kept from the host it runs on. Orbix records and enforces
/// the level as launch policy; it sandboxes nothing itself.
#[derive(
    Debug,
    Clone,
    Copy,
    PartialEq,
    Eq,
    PartialOrd,
    Ord,
    Hash,
    Serialize,
    Deserialize,
    schemars::JsonSchema,
    Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum IsolationLevel {
    /// A plain pane in the checkout.
    #[default]
    None,
    /// The agent works in its own Git worktree checkout. A checkout, not a sandbox.
    Worktree,
    /// The agent's own sandbox, switched on through its vendor's documented flags.
    AgentSandbox,
    /// The launch is wrapped in `docker run` or `podman run` from the container profile.
    Container,
    /// The launch is wrapped in the configured microVM launcher, which takes the same
    /// arguments as the container runtime.
    Microvm,
}

impl IsolationLevel {
    pub const ALL: [Self; 5] = [
        Self::None,
        Self::Worktree,
        Self::AgentSandbox,
        Self::Container,
        Self::Microvm,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::None => "none",
            Self::Worktree => "worktree",
            Self::AgentSandbox => "agent-sandbox",
            Self::Container => "container",
            Self::Microvm => "microvm",
        }
    }

    #[cfg(test)]
    pub(crate) fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|level| level.as_str() == value)
    }
}

/// What a caller asks for: the repository's required level, or an explicit level.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default,
)]
#[serde(rename_all = "kebab-case")]
pub enum IsolationRequest {
    /// The level `[isolation] untrusted_profile` requires of an untrusted repository,
    /// else `none`.
    #[default]
    Inherit,
    None,
    Worktree,
    AgentSandbox,
    Container,
    Microvm,
}

impl IsolationRequest {
    pub(crate) fn level(self) -> Option<IsolationLevel> {
        match self {
            Self::Inherit => None,
            Self::None => Some(IsolationLevel::None),
            Self::Worktree => Some(IsolationLevel::Worktree),
            Self::AgentSandbox => Some(IsolationLevel::AgentSandbox),
            Self::Container => Some(IsolationLevel::Container),
            Self::Microvm => Some(IsolationLevel::Microvm),
        }
    }
}

/// Where the level a pane runs at came from.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum IsolationSource {
    /// The caller named the level.
    #[default]
    Explicit,
    /// The caller passed `inherit` (or nothing) and the repository's trust decided.
    Inherit,
}

/// The isolation a pane's agent was started with, as `agent get` and `pane list`
/// report it and as it is saved with the session: everything a restore needs to
/// rebuild the same launch wrapper.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct IsolationInfo {
    pub level: IsolationLevel,
    pub source: IsolationSource,
    /// The launcher command that wraps the launch, space-separated: `docker`,
    /// `podman`, or the configured microVM command, for `container` and `microvm`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub runtime: Option<String>,
    /// The image the agent runs in, for `container` and `microvm`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
    /// The host path mounted at `/work`, for `container` and `microvm`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// Whether the wrapper cuts the network, for `container` and `microvm`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub network: Option<IsolationNetwork>,
    /// Whether the mounted repository is read-only, for `container` and `microvm`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub read_only: Option<bool>,
}

/// Whether a wrapped launch may reach the network.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum IsolationNetwork {
    /// `--network none`.
    #[default]
    None,
    /// The runtime's own network.
    Default,
}

impl From<crate::config::ContainerNetwork> for IsolationNetwork {
    fn from(network: crate::config::ContainerNetwork) -> Self {
        match network {
            crate::config::ContainerNetwork::None => Self::None,
            crate::config::ContainerNetwork::Default => Self::Default,
        }
    }
}

/// Why a level cannot be provided, and what would change that.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct IsolationRefusal {
    pub level: IsolationLevel,
    pub reason: String,
    pub remedies: Vec<String>,
}

impl IsolationRefusal {
    pub(crate) fn new(level: IsolationLevel, reason: impl Into<String>, remedies: &[&str]) -> Self {
        Self {
            level,
            reason: reason.into(),
            remedies: remedies
                .iter()
                .map(|remedy| (*remedy).to_string())
                .collect(),
        }
    }
}

/// What an `isolation_required` or `isolation_unavailable` error carries besides its
/// message: the level, why it was refused, and what would make it available.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct IsolationError {
    pub level: IsolationLevel,
    pub reason: String,
    pub remedies: Vec<String>,
}

impl From<IsolationRefusal> for IsolationError {
    fn from(refusal: IsolationRefusal) -> Self {
        Self {
            level: refusal.level,
            reason: refusal.reason,
            remedies: refusal.remedies,
        }
    }
}

/// One program the levels depend on, as `isolation.status` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct IsolationTool {
    /// `found` on PATH or `missing`.
    pub state: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub version: Option<String>,
}

/// Whether one level is available on this host, and if not, why.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct IsolationLevelStatus {
    pub level: IsolationLevel,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<IsolationRefusal>,
}

/// Which agent kinds can run at `agent-sandbox` on this host.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct IsolationSandboxKind {
    pub kind: String,
    pub available: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refusal: Option<IsolationRefusal>,
}

/// The repository around a path and whether Orbix trusts it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RepoTrustInfo {
    /// The path that was resolved.
    pub path: String,
    /// The directory that holds the repository's `.git`, or `null` outside a repository.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workdir: Option<String>,
    /// The repository's common git directory, the key trust is stored under.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub common_dir: Option<String>,
    /// `trusted`, `untrusted`, or `none` outside a repository.
    pub trust: String,
    /// The level Orbix requires of this repository: `[isolation] untrusted_profile`
    /// when it is untrusted, else `none`.
    pub required_level: IsolationLevel,
}

/// `isolation.status`: the host's capabilities for every isolation level.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct IsolationStatus {
    /// Every level with its availability on this host, for the configured profile.
    pub levels: Vec<IsolationLevelStatus>,
    /// Which agent kinds document a sandbox and whether this host can run it.
    pub agent_sandboxes: Vec<IsolationSandboxKind>,
    /// `docker`, `podman`, `bwrap`, and `socat`, the programs the levels depend on.
    pub tools: Vec<IsolationTool>,
    /// `[isolation] untrusted_profile`.
    pub untrusted_profile: IsolationLevel,
    /// The repository around the server's working directory and its trust state.
    pub repository: RepoTrustInfo,
    /// The configured container runtime, when `[isolation.container] image` is set.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_runtime: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container_image: Option<String>,
    /// The configured microVM launcher.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub microvm_command: Option<String>,
}

cli_params! {
    /// `isolation.status`: the host's capabilities, for the repository around `cwd`.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct IsolationStatusParams => IsolationStatusProjection {
        /// Directory the repository lookup starts from; the CLI sends its working
    /// directory, the server its own when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String> => Field::new(None::<String>),
        /// CLI-only: print the JSON response instead of text columns.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => Field::new(false).input(boolean("json", true)),
    }
}

cli_params! {
    /// `repo.trust`, `repo.untrust`, and `repo.status`: the repository around
    /// `path`, else around the server process's working directory.
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct RepoTargetParams => RepoTargetProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub path: Option<String> => Field::new(None).input(Input::positional("path", 0, |slot, value| {
            *slot = Some(value.to_owned());
            Ok(())
        }).value_name("PATH").path().configure(|arg| arg.required(false))),
        /// CLI-only: print the JSON response instead of text.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => Field::new(false).input(boolean("json", true)),
    }
}

/// Parses the `--isolation` value. Shared by `agent start`, `agent spawn`, and the
/// orchestrate plan.
pub(crate) fn isolation_input() -> Input<IsolationRequest> {
    Input::value("isolation", "LEVEL", |slot, value| {
        *slot = crate::cli::projection::parse_choice(ISOLATION_CHOICES, "isolation level", value)?;
        Ok(())
    })
    .configure(|arg| {
        crate::cli::projection::choices(arg, ISOLATION_CHOICES).help(
            "Isolation the agent runs with: inherit (the repository's required level, none for a trusted one), none, worktree, agent-sandbox, container, or microvm. A level this host cannot provide fails with isolation_unavailable; nothing is downgraded",
        )
    })
}
