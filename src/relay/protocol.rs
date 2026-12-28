//! The plaintext inside the envelopes: what a phone asks for, what a linked
//! machine pushes, and what the relay answers. The command vocabulary is the
//! [`Action`] enum and nothing else, so a paired device can answer an approval
//! or interrupt an agent and cannot type arbitrary keys, spawn panes, or read
//! terminals. Everything here is what the network never sees in clear text.

use serde::{Deserialize, Serialize};

use crate::api::schema::{
    AgentStatus, ApprovalAnswerKeys, ApprovalsAnswer, DriverPermissionOption,
};
use crate::detect::BlockedReason;

/// Longest identifier or label a device may state, in bytes.
pub(crate) const MAX_ID_BYTES: usize = 128;
/// Longest excerpt sent per blocked agent.
pub(crate) const MAX_EXCERPT_BYTES: usize = 8 * 1024;

/// The one thing a phone may ask for: exactly one action on one agent, named
/// for the socket method it becomes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum Action {
    /// `approvals answer <target> --yes|--no|--option <id> [--class <class>]`.
    #[serde(rename = "approvals.answer")]
    ApprovalsAnswer {
        target: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        answer: Option<ApprovalsAnswer>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        option: Option<String>,
        /// Refuses with `approval_dialog_changed` unless the dialog still has
        /// this class, so an answer composed from the list cannot land on a
        /// dialog that replaced the one the person read.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        class: Option<String>,
    },
    /// `agent interrupt <target>`.
    #[serde(rename = "agent.interrupt")]
    AgentInterrupt { target: String },
}

impl Action {
    /// The action as the allow-list sees it: `Err` names what a phone cannot
    /// ask, whatever a crafted envelope says.
    pub(crate) fn validate(&self) -> Result<(), &'static str> {
        match self {
            Self::ApprovalsAnswer {
                target,
                answer,
                option,
                class,
            } => {
                if !bounded(target, 1) {
                    return Err("approvals.answer needs a target of at most 128 bytes");
                }
                match (answer, option) {
                    (Some(_), None) if class.as_deref().is_none_or(|class| bounded(class, 1)) => Ok(()),
                    (None, Some(option)) if class.is_none() && bounded(option, 1) => Ok(()),
                    _ => Err("approvals.answer takes exactly one of answer or option; class goes with answer only"),
                }
            }
            Self::AgentInterrupt { target } if bounded(target, 1) => Ok(()),
            Self::AgentInterrupt { .. } => {
                Err("agent.interrupt needs a target of at most 128 bytes")
            }
        }
    }
}

fn bounded(text: &str, min: usize) -> bool {
    let len = text.len();
    (min..=MAX_ID_BYTES).contains(&len) && !text.chars().any(char::is_control)
}

/// A phone's request, addressed to one machine of the fleet.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Command {
    /// Chosen by the phone; the result carries it back.
    pub id: String,
    /// The machine that runs it: the relay's own id, or a linked device's.
    pub machine: String,
    pub action: Action,
}

/// Who issued a command, as the relay authenticated it. A client never
/// states it: the relay writes its own id and the session's device id.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Origin {
    pub relay: String,
    pub device: String,
}

/// An error as the phone sees it: the socket API's `error.code` and message
/// for a command that ran, or one of the relay's own codes.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RelayError {
    pub code: String,
    pub message: String,
}

impl RelayError {
    pub(crate) fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

/// Client to relay.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ClientMessage {
    Command {
        #[serde(flatten)]
        command: Command,
    },
    /// A linked machine's snapshot of itself.
    State { machine: MachineState },
    /// A linked machine's answer to a command it ran.
    Result {
        id: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<RelayError>,
    },
}

/// Relay to client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum ServerMessage {
    State {
        fleet: FleetState,
    },
    /// A command's outcome on the machine that ran it.
    Result {
        id: String,
        machine: String,
        ok: bool,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        error: Option<RelayError>,
        /// What the socket API answered: `target`, the `keys` sent or the
        /// `option` chosen.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        detail: Option<serde_json::Value>,
    },
    /// A command for a linked machine was queued; its result follows.
    Accepted {
        id: String,
        machine: String,
    },
    /// A command for the linked machine reading the stream.
    Dispatch {
        id: String,
        origin: Origin,
        action: Action,
    },
}

/// Every machine the relay knows: itself and the linked ones.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct FleetState {
    pub machines: Vec<MachineState>,
}

/// One machine's agents as its own Orbix reports them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MachineState {
    /// The relay's id for itself, the device id for a linked machine.
    pub id: String,
    pub name: String,
    /// Whether the machine's Orbix server answered at the last read.
    pub online: bool,
    /// Why `online` is false, in a few words.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub workspaces: Vec<WorkspaceView>,
    pub agents: Vec<AgentView>,
    /// Orchestrate runs, newest first: every active one and the most
    /// recent finished ones.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub runs: Vec<RunView>,
}

/// One orchestrate run as `orchestrate.list` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RunView {
    pub run_id: String,
    pub status: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    pub worker_count: usize,
    /// Unix milliseconds.
    pub started_at: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkspaceView {
    pub id: String,
    pub label: String,
    pub agent_status: AgentStatus,
    pub tab_count: usize,
    pub pane_count: usize,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AgentView {
    pub pane_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    pub workspace_id: String,
    pub tab_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cwd: Option<String>,
    pub status: AgentStatus,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub blocked: Option<BlockedView>,
}

/// What a blocked agent is asking, as `approvals list` reports it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockedView {
    /// The dialog's class when the catalog recognised it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub class: Option<String>,
    pub excerpt: String,
    /// When the agent became blocked, in Unix milliseconds.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub since_ms: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<BlockedReason>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reset_at: Option<String>,
    /// Whether the kind's own `--yes`/`--no` keys are known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub answer_keys: Option<ApprovalAnswerKeys>,
    /// The options a structured driver offered.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub options: Vec<DriverPermissionOption>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_action_vocabulary_is_closed() {
        let command: Command = serde_json::from_str(
            r#"{"type":"command","id":"c1","machine":"m1","action":{"type":"approvals.answer","target":"w1:p1","answer":"yes","class":"bash:git"}}"#,
        )
        .unwrap();
        assert_eq!(command.action.validate(), Ok(()));
        assert_eq!(command.id, "c1");
        assert_eq!(command.machine, "m1");
        // Nothing else is a command: other methods do not parse, and a key
        // list is silently dropped, leaving an answer the allow-list refuses.
        for refused in [
            r#"{"type":"command","id":"c1","machine":"m1","action":{"type":"pane.send_keys","target":"w1:p1","keys":["y"]}}"#,
            r#"{"type":"command","id":"c1","machine":"m1","action":{"type":"agent.prompt","target":"w1:p1","text":"x"}}"#,
            r#"{"type":"shell","argv":["ls"]}"#,
        ] {
            assert!(
                serde_json::from_str::<ClientMessage>(refused).is_err(),
                "{refused} must not parse"
            );
        }
        let keys: ClientMessage = serde_json::from_str(
            r#"{"type":"command","id":"c1","machine":"m1","action":{"type":"approvals.answer","target":"w1:p1","keys":["y"]}}"#,
        )
        .unwrap();
        let ClientMessage::Command { command } = keys else {
            panic!("command")
        };
        assert!(command.action.validate().is_err(), "keys are not an answer");
        // A statement with no origin is the only shape; `#[serde(flatten)]`
        // keeps unknown fields ignored, so a forged one is dropped, not
        // trusted: the relay writes `Origin` itself.
        let forged: ClientMessage = serde_json::from_str(
            r#"{"type":"command","id":"c1","machine":"m1","origin":{"relay":"evil","device":"evil"},"action":{"type":"agent.interrupt","target":"w1:p1"}}"#,
        )
        .unwrap();
        let ClientMessage::Command { command } = forged else {
            panic!("command")
        };
        assert_eq!(command.action.validate(), Ok(()));
    }

    #[test]
    fn invalid_actions_are_named() {
        let validate = |action: &str| serde_json::from_str::<Action>(action).unwrap().validate();
        assert!(
            validate(r#"{"type":"approvals.answer","target":"w1:p1"}"#).is_err(),
            "no answer"
        );
        assert!(
            validate(
                r#"{"type":"approvals.answer","target":"w1:p1","answer":"yes","option":"o1"}"#
            )
            .is_err(),
            "both"
        );
        assert!(
            validate(r#"{"type":"approvals.answer","target":"w1:p1","option":"o1","class":"x"}"#)
                .is_err(),
            "class with option"
        );
        assert!(
            validate(r#"{"type":"approvals.answer","target":"","answer":"yes"}"#).is_err(),
            "empty target"
        );
        assert!(
            validate(r#"{"type":"approvals.answer","target":"w1:p1\n","answer":"yes"}"#).is_err(),
            "control char"
        );
        assert!(
            validate(r#"{"type":"agent.interrupt","target":""}"#).is_err(),
            "empty target"
        );
        assert!(
            validate(r#"{"type":"approvals.answer","target":"w1:p1","answer":"yes","class":""}"#)
                .is_err(),
            "empty class"
        );
        assert!(validate(r#"{"type":"approvals.answer","target":"w1:p1","answer":"yes"}"#).is_ok());
        assert!(validate(
            r#"{"type":"approvals.answer","target":"w1:p1","answer":"no","class":"bash:git"}"#
        )
        .is_ok());
        assert!(
            validate(r#"{"type":"approvals.answer","target":"w1:p1","option":"allow_once"}"#)
                .is_ok()
        );
        assert!(validate(r#"{"type":"agent.interrupt","target":"w1:p1"}"#).is_ok());
    }
}
