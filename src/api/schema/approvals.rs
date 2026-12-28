use serde::{Deserialize, Serialize};

/// `approvals.list`: every agent blocked on an approval or question dialog,
/// each with an excerpt of the dialog and the class the catalog read from it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct ApprovalsListParams {
    /// Only agents in this workspace.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace: Option<String>,
    /// Only agents tagged with this team.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
}

/// The keys that pick the "yes" and the "no" option of one kind's permission
/// dialog, in the agent send-keys vocabulary. `no` is empty when the kind's
/// dialog has no backed "no" option.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct ApprovalAnswerKeys {
    pub yes: Vec<String>,
    pub no: Vec<String>,
}

/// One blocked agent and what its dialog is asking for.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct ApprovalInfo {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// The agent's kind, like `claude`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    pub workspace_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    /// The last lines of the dialog, as `agent read --source detection` shows them.
    pub excerpt: String,
    /// The dialog's class when the catalog recognised it with confidence, like
    /// `bash:git`; absent for any other dialog, which only a human can answer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// How long the agent has been blocked, in milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_for_ms: Option<u64>,
    /// Why the agent is blocked, when known: `rate_limited` for a usage limit.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked_reason: Option<crate::detect::BlockedReason>,
    /// While rate limited: when the usage limit lifts, RFC 3339.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    /// The keys that answer this kind's dialog, when the catalog knows them.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_keys: Option<ApprovalAnswerKeys>,
    /// The ways a structured driver's permission request can be answered, as
    /// the agent offered them; `approvals answer --option ID` names one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<DriverPermissionOption>>,
}

/// One way an agent's structured permission request can be answered, as the
/// agent itself offered it over its protocol.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct DriverPermissionOption {
    /// What `approvals answer --option` names.
    pub id: String,
    /// The agent's label for the option.
    pub label: String,
    /// The option's kind when the protocol states one: `allow_once`,
    /// `allow_always`, `reject_once`, or `reject_always` for ACP.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
}

/// Which option of its dialog the agent is answered with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum ApprovalsAnswer {
    /// The kind's "yes" keys.
    Yes,
    /// The kind's "no" keys.
    No,
}

/// `approvals.answer`: send one answer to a blocked agent's dialog.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize, schemars::JsonSchema)]
pub struct ApprovalsAnswerParams {
    pub target: String,
    /// The kind's own "yes" or "no" keys. Exactly one of `answer` and `keys`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer: Option<ApprovalsAnswer>,
    /// Explicit keys in the agent send-keys vocabulary, when `answer` is absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub keys: Option<Vec<String>>,
    /// Refuse with `approval_dialog_changed` unless the dialog still has this
    /// class, so an answer composed from a list cannot land on a new dialog.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    /// Pick the option with this id from a structured driver's permission
    /// request, as `approvals list` lists them. Exactly one of `answer`,
    /// `keys`, and `option`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub option: Option<String>,
}
