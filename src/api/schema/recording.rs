//! `orbix record start|stop|status`: opt-in asciinema v2 casts of a pane.

use serde::{Deserialize, Serialize};

use crate::cli::pane::bindings as binding;
use crate::cli::projection::{Field, Input};

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct RecordStartParams => RecordStartProjection {
        /// The pane to record; the focused pane when omitted.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => Field::new(None).input(Input::value("pane", "ID", |slot, value| {
            *slot = Some(crate::cli::normalize_pane_id(value));
            Ok(())
        })),
        /// Cast file to write. `[recording] dir/<timestamp>-<pane>.cast` when omitted.
        /// Must not already exist.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub path: Option<String> => Field::new(None).input(binding::optional_text("path", "FILE").path()),
        /// Record typed input as `i` events as well. Off by default.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub input: bool => Field::new(false).input(binding::boolean("input", true)),
    }
}

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct RecordStopParams => RecordStopProjection {
        /// The pane whose recording to stop.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        pub pane_id: Option<String> => Field::new(None).input(Input::value("pane", "ID", |slot, value| {
            *slot = Some(crate::cli::normalize_pane_id(value));
            Ok(())
        }).configure(|arg| arg.conflicts_with("all"))),
        /// Stop every active recording.
        #[serde(default, skip_serializing_if = "super::is_false")]
        pub all: bool => Field::new(false).input(binding::boolean("all", true)),
    }
}

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema, Default,
)]
#[serde(rename_all = "snake_case")]
pub enum RecordingState {
    /// Bytes are being written.
    #[default]
    Recording,
    /// The file is complete.
    Stopped,
    /// The writer could not keep up or could not write; `error` says why.
    Failed,
}

/// One pane's recording.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct RecordingInfo {
    pub pane_id: String,
    pub path: String,
    /// Whether typed input is in the cast.
    pub input: bool,
    /// Unix milliseconds when the recording started.
    pub started_at_ms: u64,
    pub size_bytes: u64,
    pub state: RecordingState,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
}
