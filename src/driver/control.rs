//! The control channel between the server and the in-pane bridge: one JSON
//! object per line over the pane's Unix socket, from the moment the bridge
//! accepts the server's connection until either side closes it.
//!
//! The server sends [`ServerMessage`]s (a prompt, an answer to a permission
//! request, an interrupt, a liveness check) and the bridge answers with
//! [`BridgeMessage`]s (its identity, state changes, permission requests, the
//! session id, cost, errors). Everything here is plain data with a bounded
//! size; [`validate_incoming`] is what the server believes of a bridge.

use std::io::BufRead as _;

use serde::{Deserialize, Serialize};

use crate::api::schema::{DriverCost, DriverPermissionOption};
use crate::detect::AgentState;
use crate::driver::render;

/// Environment the server injects into the bridge's launch line: the control
/// socket the bridge listens on and the server it must see connect.
pub(crate) const SOCKET_ENV_VAR: &str = "ORBIX_DRIVER_SOCKET";
pub(crate) const SERVER_PID_ENV_VAR: &str = "ORBIX_DRIVER_SERVER_PID";

/// How long the bridge waits for the server to connect, matching the deadline
/// the server gives the handshake; after that nothing is left to talk to.
pub(crate) const HANDSHAKE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Longest a socket path may be: `sun_path` holds 104 bytes on macOS and 108
/// on Linux, one of them the terminating NUL.
pub(crate) const MAX_SOCKET_PATH_BYTES: usize = 103;

/// What `orbix driver run` was asked to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BridgeOptions {
    pub kind: crate::detect::Agent,
    pub tier: crate::driver::DriverTier,
    pub model: Option<String>,
    pub session: Option<String>,
    pub cwd: Option<std::path::PathBuf>,
    /// Everything after `--`: the adapter's own flags.
    pub args: Vec<String>,
}

/// Longest line either side reads; a longer one is dropped whole, up to its
/// newline, and reported as [`InvalidMessage::TooLong`].
pub(crate) const MAX_CONTROL_LINE_BYTES: usize = 1024 * 1024;
/// How much of a dropped over-long line is discarded per read.
const DISCARD_CHUNK_BYTES: u64 = 64 * 1024;
/// Longest prompt the bridge accepts in one message.
#[cfg(unix)]
pub(crate) const MAX_PROMPT_BYTES: usize = 256 * 1024;
// Bounds of what the server believes of a bridge; `validate_incoming` reads them.
const MAX_PERMISSION_OPTIONS: usize = 32;
const MAX_ID_CHARS: usize = 256;
const MAX_SUMMARY_CHARS: usize = 2048;
const MAX_LABEL_CHARS: usize = 256;

/// Server to bridge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum ServerMessage {
    /// Liveness check that also names the pane: the bridge answers `pong` only
    /// when `pane_id` is the pane it was started for.
    Ping { pane_id: String },
    /// Submit `text` as one user turn; a turn in progress keeps it queued.
    Prompt { text: String },
    /// Answer the pending permission request `request_id` with `option_id`.
    Permission {
        request_id: String,
        option_id: String,
    },
    /// Cancel the turn in progress.
    Interrupt,
}

/// Bridge to server.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub(crate) enum BridgeMessage {
    /// First message of a connection: who the bridge is and what it runs.
    Hello {
        pane_id: String,
        pid: u32,
        kind: String,
        tier: String,
        protocol: u32,
    },
    Pong {
        pane_id: String,
    },
    State {
        state: BridgeState,
    },
    /// The agent asks the human to approve a tool call and waits for
    /// `ServerMessage::Permission`.
    Permission {
        request_id: String,
        summary: String,
        options: Vec<DriverPermissionOption>,
    },
    Session {
        id: String,
    },
    Cost {
        #[serde(flatten)]
        cost: DriverCost,
    },
    Error {
        code: String,
        message: String,
    },
}

/// The state the bridge reports; `done` is a turn that ended well, which the
/// server shows as an idle agent with unseen completion.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BridgeState {
    Idle,
    Working,
    Blocked,
    Done,
}

impl BridgeState {
    pub(crate) fn agent_state(self) -> AgentState {
        match self {
            Self::Idle | Self::Done => AgentState::Idle,
            Self::Working => AgentState::Working,
            Self::Blocked => AgentState::Blocked,
        }
    }
}

/// What the bridge reported, as the app loop consumes it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum DriverEvent {
    /// The bridge passed its handshake; its pid is the one the kernel reported.
    Connected {
        bridge_pid: u32,
    },
    State(AgentState),
    /// The agent asks the human to approve a tool call.
    Permission {
        request_id: String,
        summary: String,
        options: Vec<DriverPermissionOption>,
    },
    Session {
        id: String,
    },
    Cost(DriverCost),
    /// An error the bridge reported after it was ready.
    Failed {
        code: String,
        message: String,
    },
    /// The control channel closed. `after_ready` is `false` when that ended
    /// a launch that never reached its first state, and `reason` then says
    /// why, as the pane's `restore_error` reports it.
    Closed {
        after_ready: bool,
        reason: Option<String>,
    },
}

/// Why the server refuses a bridge message.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum InvalidMessage {
    TooLong,
    /// A field is empty, too long, or carries a value the server will not store.
    Malformed(&'static str),
}

/// An identifier the server will store: not empty, short, and free of controls.
fn check_id(id: &str, what: &'static str) -> Result<(), InvalidMessage> {
    if id.is_empty() || id.chars().count() > MAX_ID_CHARS || id.chars().any(char::is_control) {
        return Err(InvalidMessage::Malformed(what));
    }
    Ok(())
}

/// An option's kind as ACP spells it, or absent.
fn option_kind(kind: Option<String>) -> Option<String> {
    kind.filter(|kind| {
        !kind.is_empty()
            && kind.len() <= 32
            && kind.chars().all(|ch| ch.is_ascii_lowercase() || ch == '_')
    })
}

/// Checks a decoded bridge message against the bounds the server keeps, and
/// returns it with every free-text field sanitized for display: agent text
/// reaches the approvals list and the journal through here, so it carries no
/// terminal controls even if a bridge skipped its own sanitizing.
pub(crate) fn validate_incoming(message: BridgeMessage) -> Result<BridgeMessage, InvalidMessage> {
    let label = |text: &str, max: usize| render::truncate_chars(&render::one_line(text), max);
    Ok(match message {
        BridgeMessage::Hello {
            pane_id,
            pid,
            kind,
            tier,
            protocol,
        } => {
            check_id(&pane_id, "hello.pane_id")?;
            check_id(&kind, "hello.kind")?;
            check_id(&tier, "hello.tier")?;
            if pid == 0 || protocol == 0 {
                return Err(InvalidMessage::Malformed("hello"));
            }
            BridgeMessage::Hello {
                pane_id,
                pid,
                kind,
                tier,
                protocol,
            }
        }
        BridgeMessage::Pong { pane_id } => {
            check_id(&pane_id, "pong.pane_id")?;
            BridgeMessage::Pong { pane_id }
        }
        BridgeMessage::Permission {
            request_id,
            summary,
            options,
        } => {
            check_id(&request_id, "permission.request_id")?;
            if options.is_empty()
                || options.len() > MAX_PERMISSION_OPTIONS
                || options
                    .iter()
                    .any(|option| check_id(&option.id, "permission.options.id").is_err())
            {
                return Err(InvalidMessage::Malformed("permission.options"));
            }
            let options = options
                .into_iter()
                .map(|option| DriverPermissionOption {
                    id: option.id,
                    label: label(&option.label, MAX_LABEL_CHARS),
                    kind: option_kind(option.kind),
                })
                .collect();
            BridgeMessage::Permission {
                request_id,
                summary: label(&summary, MAX_SUMMARY_CHARS),
                options,
            }
        }
        BridgeMessage::Session { id } => {
            if crate::agent_resume::AgentSessionRef::id(id.clone()).is_none() {
                return Err(InvalidMessage::Malformed("session.id"));
            }
            BridgeMessage::Session { id }
        }
        BridgeMessage::Cost { cost } => {
            if cost
                .usd
                .is_some_and(|usd| !(0.0..=1_000_000.0).contains(&usd))
            {
                return Err(InvalidMessage::Malformed("cost.usd"));
            }
            let model = cost
                .model
                .filter(|model| !model.is_empty())
                .map(|model| label(&model, MAX_LABEL_CHARS));
            BridgeMessage::Cost {
                cost: DriverCost { model, ..cost },
            }
        }
        BridgeMessage::Error { code, message } => BridgeMessage::Error {
            code: label(&code, 64),
            message: label(&message, MAX_SUMMARY_CHARS),
        },
        BridgeMessage::State { state } => BridgeMessage::State { state },
    })
}

/// Reads one line of at most [`MAX_CONTROL_LINE_BYTES`] from `reader`,
/// skipping blank lines; `None` is the closed channel. A longer line is
/// dropped whole: the rest of it is read up to and including its newline, so
/// nothing of it is parsed as a fresh line, and [`InvalidMessage::TooLong`]
/// is returned once for it.
pub(crate) fn read_line(
    reader: &mut impl std::io::BufRead,
) -> std::io::Result<Result<Option<String>, InvalidMessage>> {
    loop {
        let mut line = Vec::new();
        let read = std::io::Read::take(&mut *reader, MAX_CONTROL_LINE_BYTES as u64 + 1)
            .read_until(b'\n', &mut line)?;
        if read == 0 {
            return Ok(Ok(None));
        }
        if line.len() > MAX_CONTROL_LINE_BYTES {
            if !line.ends_with(b"\n") {
                discard_rest_of_line(reader)?;
            }
            return Ok(Err(InvalidMessage::TooLong));
        }
        while matches!(line.last(), Some(b'\n' | b'\r')) {
            line.pop();
        }
        let text = String::from_utf8_lossy(&line).into_owned();
        if !text.is_empty() {
            return Ok(Ok(Some(text)));
        }
    }
}

/// Reads and discards the rest of a line that [`read_line`] cut off, through
/// its newline or the end of the channel, a bounded chunk at a time.
fn discard_rest_of_line(reader: &mut impl std::io::BufRead) -> std::io::Result<()> {
    loop {
        let mut chunk = Vec::new();
        let read =
            std::io::Read::take(&mut *reader, DISCARD_CHUNK_BYTES).read_until(b'\n', &mut chunk)?;
        if read == 0 || chunk.ends_with(b"\n") {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::DriverPermissionOption;

    fn option(id: &str, kind: &str) -> DriverPermissionOption {
        DriverPermissionOption {
            id: id.into(),
            label: format!("{kind} label"),
            kind: Some(kind.into()),
        }
    }

    #[test]
    fn messages_round_trip_as_tagged_json_lines() {
        let ping = serde_json::to_string(&ServerMessage::Ping {
            pane_id: "w1:p2".into(),
        })
        .unwrap();
        assert_eq!(ping, r#"{"type":"ping","pane_id":"w1:p2"}"#);
        assert_eq!(
            serde_json::to_string(&ServerMessage::Interrupt).unwrap(),
            r#"{"type":"interrupt"}"#
        );
        let hello: BridgeMessage = serde_json::from_str(
            r#"{"type":"hello","pane_id":"w1:p2","pid":42,"kind":"claude","tier":"acp","protocol":1}"#,
        )
        .unwrap();
        assert!(matches!(hello, BridgeMessage::Hello { pid: 42, .. }));
        let cost: BridgeMessage =
            serde_json::from_str(r#"{"type":"cost","usd":0.5,"tokens_in":10}"#).unwrap();
        assert_eq!(
            cost,
            BridgeMessage::Cost {
                cost: DriverCost {
                    usd: Some(0.5),
                    tokens_in: Some(10),
                    tokens_out: None,
                    model: None
                }
            }
        );
        assert_eq!(BridgeState::Done.agent_state(), AgentState::Idle);
        assert_eq!(BridgeState::Blocked.agent_state(), AgentState::Blocked);
    }

    #[test]
    fn validation_bounds_and_sanitizes_bridge_text() {
        let permission = BridgeMessage::Permission {
            request_id: "r1".into(),
            summary: "run \x1b[31mrm -rf\x1b[0m\n everywhere".into(),
            options: vec![option("a", "allow_once"), option("r", "reject_once")],
        };
        let clean = validate_incoming(permission).unwrap();
        assert_eq!(
            clean,
            BridgeMessage::Permission {
                request_id: "r1".into(),
                summary: "run rm -rf everywhere".into(),
                options: vec![option("a", "allow_once"), option("r", "reject_once")],
            }
        );
        for bad in [
            BridgeMessage::Permission {
                request_id: String::new(),
                summary: "s".into(),
                options: vec![option("a", "allow_once")],
            },
            BridgeMessage::Permission {
                request_id: "r".into(),
                summary: "s".into(),
                options: Vec::new(),
            },
            BridgeMessage::Permission {
                request_id: "r".into(),
                summary: "s".into(),
                options: (0..33)
                    .map(|n| option(&n.to_string(), "allow_once"))
                    .collect(),
            },
            BridgeMessage::Hello {
                pane_id: "w1:p2".into(),
                pid: 0,
                kind: "claude".into(),
                tier: "acp".into(),
                protocol: 1,
            },
            BridgeMessage::Session {
                id: "bad\nid".into(),
            },
            BridgeMessage::Cost {
                cost: DriverCost {
                    usd: Some(-1.0),
                    tokens_in: None,
                    tokens_out: None,
                    model: None,
                },
            },
        ] {
            assert!(
                matches!(validate_incoming(bad), Err(InvalidMessage::Malformed(_))),
                "refused"
            );
        }
        let error = validate_incoming(BridgeMessage::Error {
            code: "adapter_exited".into(),
            message: "boom\n\x1b[2J".into(),
        })
        .unwrap();
        assert_eq!(
            error,
            BridgeMessage::Error {
                code: "adapter_exited".into(),
                message: "boom".into()
            }
        );
        // Option labels are sanitized and an odd kind is dropped, not stored.
        let permission = validate_incoming(BridgeMessage::Permission {
            request_id: "r".into(),
            summary: "s".into(),
            options: vec![DriverPermissionOption {
                id: "a".into(),
                label: "Allow\n\x1b[31m".into(),
                kind: Some("Allow Once".into()),
            }],
        })
        .unwrap();
        assert_eq!(
            permission,
            BridgeMessage::Permission {
                request_id: "r".into(),
                summary: "s".into(),
                options: vec![DriverPermissionOption {
                    id: "a".into(),
                    label: "Allow".into(),
                    kind: None,
                }],
            }
        );
    }

    #[test]
    fn read_line_bounds_the_line_and_strips_the_terminator() {
        let mut reader = std::io::Cursor::new(b"a\r\n\nb\n");
        assert_eq!(read_line(&mut reader).unwrap(), Ok(Some("a".into())));
        assert_eq!(read_line(&mut reader).unwrap(), Ok(Some("b".into())));
        assert_eq!(read_line(&mut reader).unwrap(), Ok(None));
        let mut over_long = vec![b'x'; MAX_CONTROL_LINE_BYTES + 1];
        over_long.extend_from_slice(b"tail of the same line\nnext\n");
        let mut reader = std::io::Cursor::new(over_long);
        assert_eq!(
            read_line(&mut reader).unwrap(),
            Err(InvalidMessage::TooLong)
        );
        // The rest of the over-long line went with it; what follows is a fresh line.
        assert_eq!(read_line(&mut reader).unwrap(), Ok(Some("next".into())));
        assert_eq!(read_line(&mut reader).unwrap(), Ok(None));
        // An over-long line that is cut by the end of the channel is dropped once.
        let mut reader = std::io::Cursor::new(vec![b'x'; MAX_CONTROL_LINE_BYTES + 1]);
        assert_eq!(
            read_line(&mut reader).unwrap(),
            Err(InvalidMessage::TooLong)
        );
        assert_eq!(read_line(&mut reader).unwrap(), Ok(None));
    }
}
