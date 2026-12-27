//! `record.start|stop|status`: asciinema casts of a pane, owned by the server.

use crate::api::schema::{
    RecordStartParams, RecordStopParams, RecordingInfo, RecordingState, ResponseResult,
};
use crate::app::App;
use crate::layout::PaneId;
use crate::recording::{RecorderOptions, RecordingStatus};

use super::responses::{encode_error, encode_success};

impl App {
    /// `record.start`: attaches a recorder to the pane, replacing one already
    /// recording it. The file is created before the recorder starts, so a bad
    /// path fails here and touches nothing.
    pub(super) fn handle_record_start(&mut self, id: String, params: RecordStartParams) -> String {
        let Some((ws_idx, pane_id)) = self.resolve_optional_pane(params.pane_id.as_deref()) else {
            return encode_error(id, "pane_not_found", "no pane to record");
        };
        let Some(public_pane_id) = self.public_pane_id(ws_idx, pane_id) else {
            return encode_error(id, "pane_not_found", "no pane to record");
        };
        let Some(runtime) =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
        else {
            return encode_error(
                id,
                "pane_not_found",
                format!("pane {public_pane_id} not found"),
            );
        };
        let path = match params.path.as_deref() {
            Some(path) if !path.trim().is_empty() => {
                crate::worktree::expand_tilde_absolute_path(path)
            }
            _ => crate::recording::default_path(
                &self.state.recording_dir,
                &public_pane_id,
                crate::security::system_unix_ms(),
            ),
        };
        let (rows, cols) = runtime.current_size();
        let launch = runtime.launch();
        let options = RecorderOptions {
            path: path.clone(),
            width: cols,
            height: rows,
            command: launch.cast_command().map(str::to_owned),
            shell: launch.shell.clone().unwrap_or_default(),
            term: launch.term.clone().unwrap_or_default(),
            input: params.input,
        };
        match runtime.start_recording(options) {
            Ok(status) => encode_success(
                id,
                ResponseResult::RecordStarted {
                    recording: recording_info(&public_pane_id, &status),
                },
            ),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists => encode_error(
                id,
                "recording_path_exists",
                format!(
                    "{} already exists; a recording never overwrites a file",
                    path.display()
                ),
            ),
            Err(err) => encode_error(
                id,
                "recording_start_failed",
                format!(
                    "failed to record {} to {}: {err}",
                    public_pane_id,
                    path.display()
                ),
            ),
        }
    }

    /// `record.stop`: ends one pane's recording, or every recording with `all`.
    pub(super) fn handle_record_stop(&mut self, id: String, params: RecordStopParams) -> String {
        if params.all {
            let recordings = self
                .recorded_panes()
                .filter_map(|(ws_idx, pane_id)| {
                    let runtime = self.state.runtime_for_pane_in_workspace(
                        &self.terminal_runtimes,
                        ws_idx,
                        pane_id,
                    )?;
                    let status = runtime.stop_recording()?;
                    Some(recording_info(
                        &self.public_pane_id(ws_idx, pane_id)?,
                        &status,
                    ))
                })
                .collect();
            return encode_success(id, ResponseResult::RecordStopped { recordings });
        }
        let Some(target) = params.pane_id.as_deref() else {
            return encode_error(
                id,
                "invalid_request",
                "record stop needs a pane or all: true",
            );
        };
        let Some((ws_idx, pane_id)) = self.parse_pane_id(target) else {
            return encode_error(id, "pane_not_found", format!("pane {target} not found"));
        };
        let Some(public_pane_id) = self.public_pane_id(ws_idx, pane_id) else {
            return encode_error(id, "pane_not_found", format!("pane {target} not found"));
        };
        let Some(runtime) =
            self.state
                .runtime_for_pane_in_workspace(&self.terminal_runtimes, ws_idx, pane_id)
        else {
            return encode_error(id, "pane_not_found", format!("pane {target} not found"));
        };
        match runtime.stop_recording() {
            Some(status) => encode_success(
                id,
                ResponseResult::RecordStopped {
                    recordings: vec![recording_info(&public_pane_id, &status)],
                },
            ),
            None => encode_error(
                id,
                "recording_not_active",
                format!("pane {public_pane_id} is not being recorded"),
            ),
        }
    }

    /// `record.status`: every pane that still holds a recorder, with its size.
    pub(super) fn handle_record_status(&mut self, id: String) -> String {
        let recordings = self
            .recorded_panes()
            .filter_map(|(ws_idx, pane_id)| {
                let runtime = self.state.runtime_for_pane_in_workspace(
                    &self.terminal_runtimes,
                    ws_idx,
                    pane_id,
                )?;
                Some(recording_info(
                    &self.public_pane_id(ws_idx, pane_id)?,
                    &runtime.recording()?,
                ))
            })
            .collect();
        encode_success(id, ResponseResult::RecordStatus { recordings })
    }

    /// Every pane in every workspace and tab, as `(workspace index, pane id)`.
    fn recorded_panes(&self) -> impl Iterator<Item = (usize, PaneId)> + '_ {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .flat_map(|(ws_idx, workspace)| {
                workspace.tabs.iter().flat_map(move |tab| {
                    tab.layout
                        .pane_ids()
                        .into_iter()
                        .map(move |pane_id| (ws_idx, pane_id))
                })
            })
    }
}

fn recording_info(pane_id: &str, status: &RecordingStatus) -> RecordingInfo {
    RecordingInfo {
        pane_id: pane_id.to_owned(),
        path: status.path.display().to_string(),
        input: status.input,
        started_at_ms: status.started_unix_ms,
        size_bytes: status.size_bytes,
        state: match status.state {
            crate::recording::RecordingState::Recording => RecordingState::Recording,
            crate::recording::RecordingState::Stopped => RecordingState::Stopped,
            crate::recording::RecordingState::Failed => RecordingState::Failed,
        },
        error: status.error.clone(),
    }
}
