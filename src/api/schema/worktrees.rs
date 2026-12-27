use serde::{Deserialize, Serialize};

use crate::cli::projection::{cli_params, Field, Input};
use crate::cli::workspace_bindings as bindings;

pub(crate) fn workspace() -> Input<Option<String>> {
    super::tabs::workspace_option("ID").configure(|arg| arg.conflicts_with("cwd"))
}

fn json_compatibility() -> Input<bool> {
    Input::flag("json", |_, _| Ok(())).hidden()
}

/// Who created a worktree checkout. Kinds other than `user` come from Orbix automation
/// (`orchestrate run` workers, night runs) and are the only ones `worktree prune` removes.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum ManagedBy {
    #[default]
    User,
    Orchestrate,
    Night,
}

impl ManagedBy {
    pub(crate) fn is_user(&self) -> bool {
        matches!(self, Self::User)
    }
}

/// Why a worktree was removed or skipped by `worktree prune`.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "snake_case")]
pub enum WorktreePruneReason {
    Merged,
    OlderThan,
    Stale,
    OpenPanes,
    InProgress,
    Unmerged,
    UserManaged,
    NotWorktree,
    Dirty,
    Failed,
}

impl WorktreePruneReason {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Merged => "merged",
            Self::OlderThan => "older_than",
            Self::Stale => "stale",
            Self::OpenPanes => "open_panes",
            Self::InProgress => "in_progress",
            Self::Unmerged => "unmerged",
            Self::UserManaged => "user_managed",
            Self::NotWorktree => "not_a_worktree",
            Self::Dirty => "dirty",
            Self::Failed => "failed",
        }
    }
}

/// One worktree the prune pass removed or skipped.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorktreePruneEntry {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub managed_by: ManagedBy,
    pub reason: WorktreePruneReason,
    /// The removal error, for `failed` entries.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<String>,
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct WorktreeListParams => WorktreeListProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_id: Option<String> => Field::new(None).input(workspace().order(0)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cwd: Option<String> => Field::new(None).input(crate::cli::worktree::bindings::path("cwd").order(1)),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub trust_repository: bool => Field::new(false)
            .input(bindings::boolean("trust-repository", true).order(2))
            .input(json_compatibility()),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct WorktreeCreateParams => WorktreeCreateProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_id: Option<String> => Field::new(None).input(workspace().order(0)),
        /// The pane the request comes from; a pane it creates inherits that
        /// pane's grants without `manage`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cwd: Option<String> => Field::new(None).input(crate::cli::worktree::bindings::path("cwd").order(1)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String> => Field::new(None).input(bindings::optional_text("branch", "NAME").order(2)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub base: Option<String> => Field::new(None).input(bindings::optional_text("base", "REF").order(3)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub path: Option<String> => Field::new(None).input(crate::cli::worktree::bindings::path("path").order(4)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub label: Option<String> => Field::new(None).input(bindings::optional_text("label", "TEXT").order(5)),
        #[serde(default)]
        pub focus: bool => Field::new(false)
            .input(bindings::boolean("focus", true).order(6))
            .input(bindings::boolean("no-focus", false).order(7)),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub trust_repository: bool => Field::new(false)
            .input(bindings::boolean("trust-repository", true).order(8))
            .input(json_compatibility()),
        /// Who the checkout is for; `orchestrate run` records its workers so `worktree prune`
        /// can collect them later. API-only.
        #[serde(default, skip_serializing_if = "ManagedBy::is_user")]
        pub managed_by: ManagedBy => Field::new(ManagedBy::User),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct WorktreePruneParams => WorktreePruneProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_id: Option<String> => Field::new(None)
            .input(super::tabs::workspace_option("ID").order(0)),
        /// Repository to prune: any path inside it. Defaults to the active workspace's repo.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub repo: Option<String> => Field::new(None).input(crate::cli::worktree::bindings::path("repo").order(1)),
        /// Also remove unmerged checkouts older than this many days. Without it only merged
        /// checkouts are removed.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub older_than_days: Option<u32> => Field::new(None).input(
            crate::cli::worktree::bindings::days("older-than").order(2),
        ),
        /// Only remove merged checkouts, even with `--older-than`.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub merged: bool => Field::new(false).input(bindings::boolean("merged", true).order(3)),
        /// Report what would be removed without removing anything.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub dry_run: bool => Field::new(false).input(bindings::boolean("dry-run", true).order(4)),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub trust_repository: bool => Field::new(false)
            .input(bindings::boolean("trust-repository", true).order(5)),
        /// CLI-only: print the JSON response instead of the plan text.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => Field::new(false).input(Input::flag("json", |slot, _| {
            *slot = true;
            Ok(())
        }).hidden()),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default)]
    pub struct WorktreeOpenParams => WorktreeOpenProjection {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub workspace_id: Option<String> => Field::new(None).input(workspace().order(0)),
        /// The pane the request comes from; a pane it creates inherits that
        /// pane's grants without `manage`.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub caller_pane_id: Option<String> => Field::new(None::<String>),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub cwd: Option<String> => Field::new(None).input(crate::cli::worktree::bindings::path("cwd").order(1)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub path: Option<String> => Field::new(None).input(crate::cli::worktree::bindings::path("path").order(2)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub branch: Option<String> => Field::new(None).input(bindings::optional_text("branch", "NAME").order(3)),
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub label: Option<String> => Field::new(None).input(bindings::optional_text("label", "TEXT").order(4)),
        #[serde(default)]
        pub focus: bool => Field::new(false)
            .input(bindings::boolean("focus", true).order(5))
            .input(bindings::boolean("no-focus", false).order(6)),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub trust_repository: bool => Field::new(false)
            .input(bindings::boolean("trust-repository", true).order(7))
            .input(json_compatibility()),
    }
}

cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct WorktreeRemoveParams => WorktreeRemoveProjection {
        pub workspace_id: String => Field::new(String::new()).input(Input::value("workspace", "ID", |slot, value| {
            *slot = crate::cli::normalize_workspace_id(value);
            Ok(())
        }).required().order(0)),
        #[serde(default)]
        pub force: bool => Field::new(false).input(bindings::boolean("force", true).order(1)),
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub trust_repository: bool => Field::new(false)
            .input(bindings::boolean("trust-repository", true).order(2))
            .input(json_compatibility()),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorktreeSourceInfo {
    pub repo_key: String,
    pub repo_name: String,
    pub repo_root: String,
    pub source_checkout_path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source_workspace_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct WorktreeInfo {
    pub path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    pub is_bare: bool,
    pub is_detached: bool,
    pub is_prunable: bool,
    pub is_linked_worktree: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub open_workspace_id: Option<String>,
    pub label: String,
    /// Who created the checkout. Checkouts without a registry record are `user`.
    #[serde(default)]
    pub managed_by: ManagedBy,
    /// Creation time in milliseconds since the Unix epoch, from the registry or the directory.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub created_at: Option<u64>,
    /// Whether the checkout's branch is fully contained in the parent checkout's head.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub merged: Option<bool>,
    /// Panes whose working directory is inside the checkout.
    #[serde(default)]
    pub open_panes: u32,
}
