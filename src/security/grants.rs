//! The five grants an api request can require. Every method needs exactly one
//! (see `classify`); a caller is allowed when its grant set contains it. The
//! order of the variants is the order every serialized set uses.

use serde::{Deserialize, Serialize};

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
)]
#[serde(rename_all = "snake_case")]
pub enum Grant {
    /// List, read, and observe: `*.list`, `*.get`, `pane.read`, `agent.read`,
    /// `events.*`, `agent.inbox`, and the agent state reports panes send.
    Read,
    /// Type into panes the caller did not create: `agent.prompt`, `agent.send_keys`,
    /// `pane.send_text`, `pane.send_keys`, `pane.send_input`.
    Write,
    /// Create panes: `agent.start`, `agent.spawn`, `pane.split`, `tab.create`,
    /// `workspace.create`, `worktree.create`, `worktree.open`, `plugin.pane.open`.
    Spawn,
    /// Drive several agents at once: `orchestrate.*`, `agent.broadcast`, `agent.tag`.
    Orchestrate,
    /// Change or end what others made: close, move, and resize panes, rename and
    /// release agents, remove worktrees, manage plugins and integrations,
    /// `server.stop`, and `token.*`.
    Manage,
}
