use std::time::{Duration, Instant};

use bytes::Bytes;

use super::{terminal_targets::TerminalTargetError, App};
use crate::api::schema::AgentStartParams;

const DEFAULT_AGENT_START_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const MAX_AGENT_START_TIMEOUT: Duration = Duration::from_secs(300);
pub(crate) const AGENT_START_SETTLE_DELAY: Duration = Duration::from_secs(3);
const INVALID_AGENT_TIMEOUT_MESSAGE: &str =
    "agent start timeout must be greater than 3000ms and at most 300000ms";
pub(crate) const INVALID_AGENT_NAME_MESSAGE: &str = "agent name must start with a lowercase letter and contain only lowercase letters, digits, '-' or '_' (1-32 characters)";

pub(crate) const INVALID_AGENT_TEAM_MESSAGE: &str = "agent team must start with a lowercase letter and contain only lowercase letters, digits, '-' or '_' (1-32 characters)";
const INVALID_AGENT_SLOT_MESSAGE: &str = "agent slot must be 1-64 characters of letters, digits, '-', '_' or '.' and must not start with '.'";
const MAX_AGENT_ENV_OVERRIDES: usize = 64;

/// An agent whose launch line was queued into its pane's shell.
#[derive(Debug)]
pub(crate) struct StartedAgent {
    pub agent: crate::api::schema::AgentInfo,
    /// The words typed after the environment: the agent's argv, with the vendor's
    /// sandbox flags or the container wrapper in front when the isolation level adds them.
    pub argv: Vec<String>,
    pub slot: Option<String>,
    pub slot_dir: Option<String>,
    /// The isolation level the agent runs at, after `inherit` was resolved.
    pub isolation: crate::api::schema::IsolationInfo,
}

/// Teams share the agent-name grammar so they are safe to type as `--team` values.
pub(crate) fn valid_agent_team(name: &str) -> bool {
    valid_agent_name(name)
}

pub(crate) fn valid_agent_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('a'..='z'))
        && name.len() <= 32
        && chars.all(|ch| ch.is_ascii_lowercase() || ch.is_ascii_digit() || matches!(ch, '-' | '_'))
}

impl App {
    pub(super) fn collect_agent_infos(&self) -> Vec<crate::api::schema::AgentInfo> {
        self.state
            .workspaces
            .iter()
            .enumerate()
            .flat_map(|(ws_idx, ws)| {
                ws.tabs.iter().flat_map(move |tab| {
                    tab.layout
                        .pane_ids()
                        .into_iter()
                        .filter_map(move |pane_id| self.agent_info(ws_idx, pane_id))
                })
            })
            .collect()
    }

    pub(super) fn reconcile_managed_agent_target(&mut self, target: &str) {
        let Ok(resolved) = self.resolve_agent_target(target) else {
            return;
        };
        let Some(terminal_id) = self
            .state
            .workspaces
            .get(resolved.ws_idx)
            .and_then(|workspace| workspace.terminal_id(resolved.pane_id))
            .cloned()
        else {
            return;
        };
        let changed = self
            .state
            .terminals
            .get_mut(&terminal_id)
            .is_some_and(|terminal| terminal.reconcile_managed_agent_at(Instant::now(), false));
        if changed {
            self.state.mark_session_dirty();
            self.schedule_session_save();
            self.emit_pane_updated(resolved.ws_idx, resolved.pane_id);
        }
    }

    /// Forgets every managed launch whose readiness deadline has passed before a
    /// name is claimed: a start that timed out frees its name here, not when
    /// the event loop next reconciles that pane, which under load can trail the
    /// timeout answer the caller already has.
    pub(super) fn reconcile_expired_agent_launches(&mut self) {
        let now = Instant::now();
        let expired: Vec<(usize, crate::layout::PaneId, crate::terminal::TerminalId)> = self
            .state
            .workspaces
            .iter()
            .enumerate()
            .flat_map(|(ws_idx, workspace)| {
                let panes: Vec<_> = workspace
                    .tabs
                    .iter()
                    .flat_map(|tab| tab.layout.pane_ids())
                    .filter_map(|pane_id| {
                        let terminal_id = workspace.terminal_id(pane_id)?.clone();
                        let due = self
                            .state
                            .terminals
                            .get(&terminal_id)?
                            .next_managed_agent_deadline()
                            .is_some_and(|deadline| deadline <= now);
                        due.then_some((ws_idx, pane_id, terminal_id))
                    })
                    .collect();
                panes
            })
            .collect();
        for (ws_idx, pane_id, terminal_id) in expired {
            let changed = self
                .state
                .terminals
                .get_mut(&terminal_id)
                .is_some_and(|terminal| terminal.reconcile_managed_agent_at(now, false));
            if changed {
                self.state.mark_session_dirty();
                self.schedule_session_save();
                self.emit_pane_updated(ws_idx, pane_id);
            }
        }
    }

    pub(super) fn agent_info_for_target(
        &self,
        target: &str,
    ) -> Result<crate::api::schema::AgentInfo, TerminalTargetError> {
        let resolved = self.resolve_agent_target(target)?;
        self.agent_info(resolved.ws_idx, resolved.pane_id)
            .ok_or_else(|| TerminalTargetError::NotFound {
                target: target.to_string(),
            })
    }

    pub(super) fn focus_agent_target(
        &mut self,
        target: &str,
    ) -> Result<crate::api::schema::AgentInfo, TerminalTargetError> {
        let resolved = self.resolve_agent_target(target)?;
        self.state
            .focus_pane_in_workspace(resolved.ws_idx, resolved.pane_id);
        self.state.mark_active_tab_seen();
        self.state.mode = crate::app::Mode::Terminal;
        self.agent_info(resolved.ws_idx, resolved.pane_id)
            .ok_or_else(|| TerminalTargetError::NotFound {
                target: target.to_string(),
            })
    }

    pub(super) fn rename_agent_target(
        &mut self,
        target: &str,
        name: Option<String>,
    ) -> Result<crate::api::schema::AgentInfo, AgentRenameError> {
        let resolved = self
            .resolve_agent_target(target)
            .map_err(AgentRenameError::Target)?;
        let normalized_name = match name {
            Some(name) if valid_agent_name(&name) => Some(name),
            Some(_) => return Err(AgentRenameError::InvalidName),
            None => None,
        };

        if let Some(name) = normalized_name.as_deref() {
            self.reconcile_expired_agent_launches();
            let conflicts = self.agent_name_conflicts(name, &resolved.terminal_id);
            if !conflicts.is_empty() {
                return Err(AgentRenameError::DuplicateName {
                    name: name.to_string(),
                    candidates: conflicts,
                });
            }
        }

        let Some(terminal) = self
            .state
            .terminals
            .values_mut()
            .find(|terminal| terminal.id.to_string() == resolved.terminal_id)
        else {
            return Err(AgentRenameError::Target(TerminalTargetError::NotFound {
                target: target.to_string(),
            }));
        };
        if terminal.managed_agent_launch_pending() {
            return Err(AgentRenameError::PendingLaunch);
        }
        if terminal.effective_agent_label().is_none() {
            return Err(AgentRenameError::NotAgent);
        }
        match normalized_name {
            Some(name) => terminal.set_agent_name(name),
            None => terminal.clear_agent_name(),
        }
        self.state.mark_session_dirty();
        self.schedule_session_save();
        self.emit_pane_updated(resolved.ws_idx, resolved.pane_id);
        self.agent_info(resolved.ws_idx, resolved.pane_id)
            .ok_or_else(|| {
                AgentRenameError::Target(TerminalTargetError::NotFound {
                    target: target.to_string(),
                })
            })
    }

    pub(super) fn tag_agent_target(
        &mut self,
        target: &str,
        team: Option<String>,
    ) -> Result<crate::api::schema::AgentInfo, TerminalTargetError> {
        let resolved = self.resolve_agent_target(target)?;
        let Some(terminal) = self.state.terminals.get_mut(resolved.terminal_id.as_str()) else {
            return Err(TerminalTargetError::NotFound {
                target: target.to_string(),
            });
        };
        terminal.agent_team = team;
        // The team is saved with the agent so a restart can restore it.
        self.state.mark_session_dirty();
        self.schedule_session_save();
        self.emit_pane_updated(resolved.ws_idx, resolved.pane_id);
        self.agent_info(resolved.ws_idx, resolved.pane_id)
            .ok_or_else(|| TerminalTargetError::NotFound {
                target: target.to_string(),
            })
    }

    pub(super) fn start_agent(
        &mut self,
        params: AgentStartParams,
    ) -> Result<StartedAgent, AgentStartError> {
        let name = params.name.clone();
        if !valid_agent_name(&name) {
            return Err(AgentStartError::InvalidName);
        }
        let Some(kind) = crate::detect::parse_agent_label(&params.kind) else {
            return Err(AgentStartError::UnsupportedKind(params.kind));
        };
        // Overrides are validated before anything is created on disk.
        if params.env.len() > MAX_AGENT_ENV_OVERRIDES {
            return Err(AgentStartError::InvalidEnv(
                "at most 64 --env overrides are accepted per launch".into(),
            ));
        }
        let mut overrides: Vec<(&String, &Option<String>)> = params.env.iter().collect();
        overrides.sort_by(|left, right| left.0.cmp(right.0));
        for (name, value) in &overrides {
            crate::agent_env::check_env_override(name, value.as_deref())
                .map_err(AgentStartError::InvalidEnv)?;
        }
        let slot = match params.slot.as_deref() {
            Some(slot) => Some(self.prepare_agent_slot(kind, slot)?),
            None => None,
        };
        let model_flag = match params.model.as_deref() {
            Some("") => return Err(AgentStartError::InvalidModel),
            Some(_) => Some(
                crate::detect::interactive_agent_model_flag(kind)
                    .ok_or(AgentStartError::ModelUnsupported(params.kind.clone()))?,
            ),
            None => None,
        };
        if params
            .args
            .iter()
            .chain(params.model.iter())
            .any(|arg| arg.chars().any(char::is_control))
        {
            return Err(AgentStartError::InvalidArgument);
        }
        let persisted_agent_session =
            crate::agent_resume::persisted_session_from_launch_args(kind, &params.args);
        self.reconcile_expired_agent_launches();
        let conflicts = self.agent_name_conflicts(&name, "");
        if !conflicts.is_empty() {
            return Err(AgentStartError::DuplicateName {
                name: name.clone(),
                candidates: conflicts,
            });
        }
        let Some((ws_idx, pane_id)) = self.parse_current_public_pane_id(&params.pane_id) else {
            return Err(AgentStartError::TargetNotFound(params.pane_id));
        };
        let terminal_id = self
            .state
            .workspaces
            .get(ws_idx)
            .and_then(|workspace| workspace.terminal_id(pane_id))
            .cloned()
            .ok_or_else(|| AgentStartError::TargetNotFound(params.pane_id.clone()))?;
        let terminal = self
            .state
            .terminals
            .get(&terminal_id)
            .ok_or_else(|| AgentStartError::TargetNotFound(params.pane_id.clone()))?;
        if terminal.is_agent_terminal() || terminal.managed_agent_kind().is_some() {
            return Err(AgentStartError::TargetBusy(params.pane_id));
        }
        let runtime = self
            .terminal_runtimes
            .get(&terminal_id)
            .ok_or_else(|| AgentStartError::TargetUnavailable(params.pane_id.clone()))?;
        let shell_name = available_shell_name(runtime)
            .ok_or_else(|| AgentStartError::TargetBusy(params.pane_id.clone()))?;

        // Isolation is resolved and checked before anything is typed or created: the
        // repository's trust, the pane's checkout, and the host's capabilities all decide
        // here, and a refusal never becomes a lower level.
        let cwd = self.pane_cwd(ws_idx, pane_id);
        let isolation = self
            .resolve_isolation(kind, params.isolation, cwd.as_deref(), &params.args)
            .map_err(AgentStartError::Isolation)?;
        let public_pane_id = self
            .public_pane_id(ws_idx, pane_id)
            .ok_or_else(|| AgentStartError::TargetUnavailable(params.pane_id.clone()))?;
        // A runtime profile wraps the pane's program, and a structured driver's
        // bridge is that program while it must reach this server's socket: such a
        // level runs the terminal UI, and an explicit structured tier is refused
        // rather than wrapped or quietly downgraded.
        let wrapped = crate::app::isolation::is_wrapped(isolation.info.level);
        let preference = match params.driver {
            crate::driver::DriverPreference::Auto if wrapped => {
                crate::driver::DriverPreference::Pty
            }
            crate::driver::DriverPreference::Acp | crate::driver::DriverPreference::Native
                if wrapped =>
            {
                return Err(AgentStartError::Driver {
                    code: "driver_unavailable".into(),
                    message: format!(
                        "container isolation wraps the pane's program and a structured driver's bridge must reach this server; pass --driver pty for isolation {}",
                        isolation.info.level.as_str()
                    ),
                });
            }
            preference => preference,
        };
        // The tier the launch runs through: the agent's own terminal, or the
        // bridge of a structured driver that speaks to it over a protocol.
        let negotiated = self.negotiate_driver(kind, preference, params.model.is_some())?;
        let tier = negotiated.tier;
        // ACP has no model flag: the adapter picks its own model. Refuse rather
        // than record a model the adapter never got; `auto` never lands here
        // with a model, since it skips the tier for one.
        if tier == crate::driver::DriverTier::Acp && params.model.is_some() {
            return Err(AgentStartError::Driver {
                code: "invalid_agent_argument".into(),
                message: "the acp driver takes no --model: the adapter chooses its model \
                          itself. Pass --driver native (claude) or --driver pty to name one"
                    .into(),
            });
        }
        let mut assignments = Vec::new();
        let mut passthrough = Vec::new();
        if let Some(slot) = &slot {
            assignments.extend(
                slot.envs
                    .iter()
                    .map(|name| ((*name).to_string(), slot.dir.display().to_string())),
            );
        }
        for (name, value) in overrides {
            match value {
                Some(value) => assignments.push((name.clone(), value.clone())),
                None => passthrough.push(name.clone()),
            }
        }
        let socket = match tier {
            crate::driver::DriverTier::Pty => None,
            _ => Some(self.driver_socket_path(ws_idx, pane_id)?),
        };
        let mut argv = Vec::new();
        match &socket {
            None => {
                argv.push(crate::detect::interactive_agent_executable(kind).to_string());
                if let (Some(model_flag), Some(model)) = (model_flag, params.model.as_deref()) {
                    argv.extend([model_flag.flag.to_string(), model.to_string()]);
                }
            }
            Some(socket) => {
                // The pane's program is this binary in bridge mode; the agent
                // runs behind it with pipes. The control socket and the server's
                // pid let the bridge accept this server and nothing else, and
                // ORBIX_AGENT keeps process detection knowing the pane's kind.
                let label = crate::detect::agent_label(kind);
                argv.extend([
                    std::env::current_exe()
                        .map_err(|err| AgentStartError::Driver {
                            code: "driver_unavailable".into(),
                            message: format!(
                                "cannot locate the orbix binary for the bridge: {err}"
                            ),
                        })?
                        .display()
                        .to_string(),
                    "driver".into(),
                    "run".into(),
                    "--kind".into(),
                    label.to_owned(),
                    "--tier".into(),
                    tier.as_str().to_owned(),
                ]);
                if tier == crate::driver::DriverTier::Native {
                    if let Some(model) = params.model.as_deref() {
                        argv.extend(["--model".into(), model.to_owned()]);
                    }
                }
                argv.extend([
                    "--cwd".into(),
                    terminal.cwd.display().to_string(),
                    "--".into(),
                ]);
                assignments.extend([
                    (
                        crate::driver::SOCKET_ENV_VAR.to_owned(),
                        socket.display().to_string(),
                    ),
                    (
                        crate::driver::SERVER_PID_ENV_VAR.to_owned(),
                        std::process::id().to_string(),
                    ),
                    ("ORBIX_AGENT".to_owned(), label.to_owned()),
                ]);
            }
        }
        argv.extend(params.args);
        let env = self.state.agent_env_policy.launch_env(
            slot.as_ref().map_or(&[][..], |slot| slot.envs),
            assignments,
            &passthrough,
        );
        let launch = self.isolate_launch(
            &isolation,
            kind,
            argv,
            env,
            &passthrough,
            &public_pane_id,
            slot.as_ref().map(|slot| slot.dir.as_path()),
            cwd.as_deref().unwrap_or_else(|| std::path::Path::new(".")),
            socket.is_some(),
        );
        let command = crate::platform::interactive_shell_command(
            &launch.argv,
            &shell_name,
            Some(&launch.env),
        )
        .ok_or(AgentStartError::InvalidArgument)?;
        let bytes = crate::app::api_helpers::encode_api_submission(runtime, &command);
        let timeout = Duration::from_millis(
            params
                .timeout_ms
                .unwrap_or(DEFAULT_AGENT_START_TIMEOUT.as_millis() as u64),
        );
        if timeout <= AGENT_START_SETTLE_DELAY || timeout > MAX_AGENT_START_TIMEOUT {
            return Err(AgentStartError::InvalidTimeout);
        }

        runtime
            .validate_input_submission(&bytes)
            .map_err(|err| AgentStartError::InputFailed(err.to_string()))?;

        let now = Instant::now();
        let terminal = self
            .state
            .terminals
            .get_mut(&terminal_id)
            .ok_or_else(|| AgentStartError::TargetUnavailable(params.pane_id.clone()))?;
        // A bridge reports the moment it is ready, so it gets no settle delay.
        let settle = if socket.is_some() {
            Duration::ZERO
        } else {
            AGENT_START_SETTLE_DELAY
        };
        terminal.begin_managed_agent(name.clone(), kind, now, settle, timeout);
        terminal.begin_driver(kind, tier);
        terminal.set_agent_model(params.model.clone());
        terminal.begin_launch_isolation();
        terminal.set_agent_slot(slot.as_ref().map(|slot| slot.name.clone()));
        terminal.set_agent_isolation(Some(isolation.info.clone()));
        terminal.set_isolation_container(launch.container);
        if let Some(session) = persisted_agent_session {
            terminal.set_managed_agent_launch_session(session);
        }
        if let Err(err) = runtime.try_send_bytes(Bytes::from(bytes)) {
            // The line was never typed: no program runs isolated and no
            // container exists, so the pane's records go back to what they were.
            terminal.abort_launch_isolation();
            terminal.clear_agent_name();
            terminal.clear_driver();
            return Err(AgentStartError::InputFailed(err.to_string()));
        }
        if let Some(socket) = socket {
            // The link thread starts after the line is typed; a failure here
            // already forgot the launch, and the bridge exits on its own.
            self.launch_driver_link(ws_idx, pane_id, terminal_id.clone(), kind, tier, socket)?;
        }
        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            terminal.commit_launch_isolation();
        }
        self.state.mark_session_dirty();
        self.schedule_session_save();

        let agent = self
            .agent_info(ws_idx, pane_id)
            .ok_or(AgentStartError::TargetUnavailable(params.pane_id))?;
        Ok(StartedAgent {
            agent,
            argv: launch.argv,
            slot: slot.as_ref().map(|slot| slot.name.clone()),
            slot_dir: slot.map(|slot| slot.dir.display().to_string()),
            isolation: isolation.info,
        })
    }

    /// Walks the tier ladder for a launch. Only a platform with a control
    /// channel gets a structured tier: elsewhere `auto` is the terminal and an
    /// explicit `acp`/`native` is refused.
    fn negotiate_driver(
        &self,
        kind: crate::detect::Agent,
        preference: crate::driver::DriverPreference,
        wants_model: bool,
    ) -> Result<crate::driver::Negotiated, AgentStartError> {
        if !crate::driver::STRUCTURED_DRIVERS {
            return match preference {
                crate::driver::DriverPreference::Acp | crate::driver::DriverPreference::Native => {
                    Err(AgentStartError::Driver {
                        code: "driver_unavailable".into(),
                        message: "structured drivers need a Unix socket control channel, \
                                  which this platform does not have; pass --driver pty"
                            .into(),
                    })
                }
                _ => Ok(crate::driver::Negotiated {
                    tier: crate::driver::DriverTier::Pty,
                    command: None,
                }),
            };
        }
        let path = std::env::var_os("PATH").unwrap_or_default();
        let home = std::env::var_os("HOME").map(std::path::PathBuf::from);
        crate::driver::negotiate(kind, preference, wants_model, &path, home.as_deref()).map_err(
            |err| AgentStartError::Driver {
                code: "driver_unavailable".to_owned(),
                message: err.message(),
            },
        )
    }

    /// The control socket of a pane's bridge: under the state directory, one
    /// per pane, in a directory private to this user.
    pub(super) fn driver_socket_path(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Result<std::path::PathBuf, AgentStartError> {
        let unavailable = |message: String| AgentStartError::Driver {
            code: "driver_unavailable".into(),
            message,
        };
        // A platform without a control channel has no bridge to reach, here or
        // on a restore: the pane reports the failure instead of typing a line
        // that exits at once.
        if !crate::driver::STRUCTURED_DRIVERS {
            return Err(unavailable(
                "this platform has no control channel for a structured driver".to_owned(),
            ));
        }
        let public = self
            .public_pane_id(ws_idx, pane_id)
            .ok_or_else(|| unavailable("the pane has no public id".to_owned()))?;
        let dir = crate::driver::hub::drivers_dir();
        crate::platform::create_private_dir(&dir).map_err(|err| {
            unavailable(format!(
                "cannot create the driver socket directory {}: {err}",
                dir.display()
            ))
        })?;
        let socket = crate::driver::hub::socket_path_for(&dir, &public);
        if socket.as_os_str().len() > crate::driver::MAX_SOCKET_PATH_BYTES {
            return Err(unavailable(format!(
                "{} is too long for a Unix socket; move the state directory",
                socket.display()
            )));
        }
        Ok(socket)
    }

    /// Starts the thread that connects to the pane's bridge and carries its
    /// events; the api layer waits for the handshake it reports.
    pub(super) fn launch_driver_link(
        &mut self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
        terminal_id: crate::terminal::TerminalId,
        kind: crate::detect::Agent,
        tier: crate::driver::DriverTier,
        socket: std::path::PathBuf,
    ) -> Result<(), AgentStartError> {
        let public =
            self.public_pane_id(ws_idx, pane_id)
                .ok_or_else(|| AgentStartError::Driver {
                    code: "driver_unavailable".into(),
                    message: "the pane has no public id".to_owned(),
                })?;
        let shell_pid = self
            .terminal_runtimes
            .get(&terminal_id)
            .and_then(|runtime| runtime.child_pid());
        let launched = self.driver_hub.launch(crate::driver::hub::DriverLaunch {
            terminal_id: terminal_id.clone(),
            pane_id,
            public_pane_id: public,
            kind,
            tier,
            socket,
            shell_pid,
            event_tx: self.event_tx.clone(),
        });
        if let Err(err) = launched {
            if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
                // No bridge will come up for the line that was typed: the launch
                // left nothing isolated behind, so the records go back.
                terminal.abort_launch_isolation();
                terminal.clear_agent_name();
                terminal.clear_driver();
            }
            return Err(AgentStartError::Driver {
                code: "driver_handshake_failed".into(),
                message: format!("could not start the driver link thread: {err}"),
            });
        }
        Ok(())
    }

    /// Resolves `--slot`: the kind's configuration-home variable and a private directory
    /// for it under `<config_dir>/slots/<kind>/<slot>/`.
    fn prepare_agent_slot(
        &self,
        kind: crate::detect::Agent,
        slot: &str,
    ) -> Result<PreparedAgentSlot, AgentStartError> {
        let Some(envs) = crate::detect::agent_config_dir_envs(kind) else {
            return Err(AgentStartError::SlotUnsupported(
                crate::detect::agent_label(kind).to_string(),
            ));
        };
        let prepared = crate::agent_env::prepare_slot(
            crate::detect::agent_label(kind),
            slot,
            &self.state.slots_directory,
        )
        .map_err(|err| match err {
            crate::agent_env::SlotError::InvalidName => AgentStartError::InvalidSlot,
            crate::agent_env::SlotError::Unavailable => {
                AgentStartError::SlotUnavailable(slot.to_string())
            }
        })?;
        Ok(PreparedAgentSlot {
            name: prepared.name,
            dir: prepared.dir,
            envs,
        })
    }

    pub(super) fn agent_start_error_body(
        &self,
        err: AgentStartError,
    ) -> crate::api::schema::ErrorBody {
        match err {
            AgentStartError::InvalidName => crate::api::schema::ErrorBody {
                code: "invalid_agent_name".into(),
                message: INVALID_AGENT_NAME_MESSAGE.into(), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::UnsupportedKind(kind) => crate::api::schema::ErrorBody {
                code: "unsupported_agent_kind".into(),
                message: format!("unsupported interactive agent kind {kind}"), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::ModelUnsupported(kind) => crate::api::schema::ErrorBody {
                code: "agent_model_unsupported".into(),
                message: format!("agent kind {kind} does not support a model flag"), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::InvalidModel => crate::api::schema::ErrorBody {
                code: "invalid_agent_model".into(),
                message: "agent model must not be empty".into(), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::InvalidEnv(message) => crate::api::schema::ErrorBody {
                code: "invalid_env".into(),
                message, candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::InvalidSlot => crate::api::schema::ErrorBody {
                code: "invalid_agent_slot".into(),
                message: INVALID_AGENT_SLOT_MESSAGE.into(), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::SlotUnsupported(kind) => crate::api::schema::ErrorBody {
                code: "agent_slot_unsupported".into(),
                message: format!(
                    "agent kind {kind} does not document a configuration directory variable; identity slots are unavailable"
                ), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::SlotUnavailable(slot) => crate::api::schema::ErrorBody {
                code: "agent_slot_unavailable".into(),
                message: format!("agent slot directory for {slot} could not be created"), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::InvalidArgument => crate::api::schema::ErrorBody {
                code: "invalid_agent_argument".into(),
                message: "agent arguments cannot be encoded safely for the target shell".into(), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::InvalidTimeout => crate::api::schema::ErrorBody {
                code: "invalid_agent_timeout".into(),
                message: INVALID_AGENT_TIMEOUT_MESSAGE.into(), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::TargetNotFound(target) => crate::api::schema::ErrorBody {
                code: "agent_pane_not_found".into(),
                message: format!("agent target pane {target} not found"), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::TargetBusy(target) => crate::api::schema::ErrorBody {
                code: "agent_pane_busy".into(),
                message: format!("agent target pane {target} is not an available shell"), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::TargetUnavailable(target) => crate::api::schema::ErrorBody {
                code: "agent_pane_unavailable".into(),
                message: format!("agent target pane {target} has no live terminal"), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::InputFailed(message) => crate::api::schema::ErrorBody {
                code: "agent_start_input_failed".into(),
                message, candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::Driver { code, message } => crate::api::schema::ErrorBody {
                code, message, candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::DuplicateName { name, candidates } => crate::api::schema::ErrorBody {
                code: "agent_name_taken".into(),
                message: format!(
                    "agent name {name} is already used; candidates: {}",
                    candidates
                        .into_iter()
                        .map(|candidate| format!(
                            "terminal_id={} pane_id={} workspace_id={} tab_id={} cwd={} status={:?}",
                            candidate.terminal_id,
                            candidate.pane_id,
                            candidate.workspace_id,
                            candidate.tab_id,
                            candidate.cwd.unwrap_or_else(|| "unknown".into()),
                            candidate.agent_status,
                        ))
                        .collect::<Vec<_>>()
                        .join("; ")
                ), candidates: Vec::new(),
                isolation: None,
},
            AgentStartError::Isolation(failure) => {
                let code = failure.code();
                let refusal = failure.refusal();
                crate::api::schema::ErrorBody {
                    code: code.into(),
                    message: refusal.reason.clone(),
                    candidates: Vec::new(),
                    isolation: Some(Box::new(refusal.into())),
                }
            }
        }
    }

    pub(super) fn agent_target_error_body(
        &self,
        err: TerminalTargetError,
    ) -> crate::api::schema::ErrorBody {
        match err {
            TerminalTargetError::NotFound { target } => crate::api::schema::ErrorBody {
                code: "agent_not_found".into(),
                message: format!("agent target {target} not found"),
                candidates: Vec::new(),
                isolation: None,
            },
            // The candidates travel as data: a client picks a pane id from them.
            TerminalTargetError::Ambiguous { target, candidates } => {
                let pane_ids: Vec<&str> = candidates
                    .iter()
                    .map(|candidate| candidate.pane_id.as_str())
                    .collect();
                crate::api::schema::ErrorBody::with_candidates(
                    "ambiguous_target",
                    format!(
                        "agent target {target} is ambiguous; candidates: {}. Name one by its pane id.",
                        pane_ids.join(", ")
                    ),
                    candidates,
                )
            }
        }
    }

    pub(super) fn agent_rename_error_body(
        &self,
        err: AgentRenameError,
    ) -> crate::api::schema::ErrorBody {
        match err {
            AgentRenameError::Target(err) => self.agent_target_error_body(err),
            AgentRenameError::InvalidName => crate::api::schema::ErrorBody {
                code: "invalid_agent_name".into(),
                message: INVALID_AGENT_NAME_MESSAGE.into(), candidates: Vec::new(),
                isolation: None,
},
            AgentRenameError::NotAgent => crate::api::schema::ErrorBody {
                code: "agent_not_found".into(),
                message: "agent target does not currently host an agent".into(), candidates: Vec::new(),
                isolation: None,
},
            AgentRenameError::PendingLaunch => crate::api::schema::ErrorBody {
                code: "agent_launch_pending".into(),
                message: "agent name cannot change while startup is pending".into(), candidates: Vec::new(),
                isolation: None,
},
            AgentRenameError::DuplicateName { name, candidates } => crate::api::schema::ErrorBody {
                code: "agent_name_taken".into(),
                message: format!(
                    "agent name {name} is already used; candidates: {}",
                    candidates
                        .into_iter()
                        .map(|candidate| format!(
                            "terminal_id={} pane_id={} workspace_id={} tab_id={} cwd={} status={:?}",
                            candidate.terminal_id,
                            candidate.pane_id,
                            candidate.workspace_id,
                            candidate.tab_id,
                            candidate.cwd.unwrap_or_else(|| "unknown".into()),
                            candidate.agent_status,
                        ))
                        .collect::<Vec<_>>()
                        .join("; ")
                ), candidates: Vec::new(),
                isolation: None,
},
        }
    }

    pub(super) fn agent_info(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<crate::api::schema::AgentInfo> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let pane_state = ws.pane_state(pane_id)?;
        let terminal = self.state.terminals.get(&pane_state.attached_terminal_id)?;
        if !terminal.is_agent_terminal() {
            return None;
        }
        let pane = self.pane_metadata(ws_idx, pane_id)?;
        Some(crate::api::schema::AgentInfo {
            terminal_id: pane.terminal_id,
            name: terminal.agent_name.clone(),
            team: terminal.agent_team.clone(),
            model: terminal.agent_model.clone(),
            agent: pane.agent,
            title: pane.title,
            terminal_title: pane.terminal_title,
            terminal_title_stripped: pane.terminal_title_stripped,
            display_agent: pane.display_agent,
            agent_status: pane.agent_status,
            blocked_reason: terminal
                .agent_blocked_reason
                .filter(|_| pane.agent_status == crate::api::schema::AgentStatus::Blocked),
            reset_at: rate_limit_reset_at(terminal, pane.agent_status),
            screen_detection_skipped: terminal.full_lifecycle_hook_authority_active(),
            state_labels: pane.state_labels,
            tokens: pane.tokens,
            agent_session: pane.agent_session,
            workspace_id: pane.workspace_id,
            tab_id: pane.tab_id,
            pane_id: pane.pane_id,
            focused: pane.focused,
            grants: pane.grants,
            launch_pending: terminal.managed_agent_launch_pending(),
            interactive_ready: terminal.managed_agent_interactive_ready(),
            state_change_seq: terminal.last_agent_state_change_seq.unwrap_or(0),
            pending_mail: self
                .state
                .pending_mail
                .get(terminal.id.as_str())
                .map_or(0, |mail| mail.count),
            completion_seq: terminal.last_agent_completion_seq,
            cwd: pane.cwd,
            foreground_cwd: pane.foreground_cwd,
            revision: pane.revision,
            resume_hint: pane.resume_hint,
            driver: terminal.driver_info(),
            isolation: terminal.agent_isolation.clone(),
        })
    }

    fn agent_name_conflicts(
        &self,
        name: &str,
        except_terminal_id: &str,
    ) -> Vec<crate::api::schema::AgentInfo> {
        self.collect_agent_infos()
            .into_iter()
            .filter(|agent| {
                agent.name.as_deref() == Some(name) && agent.terminal_id != except_terminal_id
            })
            .collect()
    }
}

/// Whether the process `caller_pid` is a command the human typed at the prompt of
/// the pane's shell, which makes a pane that hosts no agent speak as the human.
/// Read from the live processes only: a pane without a live shell, a caller that
/// is not a direct child of that shell, or one that is not in the terminal's
/// foreground process group (a background job, a script's or an agent's child)
/// does not qualify, in unit tests as anywhere else.
pub(super) fn typed_at_prompt(runtime: &crate::terminal::TerminalRuntime, caller_pid: u32) -> bool {
    runtime
        .child_pid()
        .is_some_and(|shell_pid| crate::platform::is_typed_command(shell_pid, caller_pid))
}

pub(super) fn available_shell_name(runtime: &crate::terminal::TerminalRuntime) -> Option<String> {
    #[cfg(test)]
    if runtime.child_pid().is_none() {
        return Some("sh".into());
    }
    crate::platform::available_pane_shell(runtime.child_pid()?)
}

pub(super) fn runtime_hosts_agent(
    runtime: &crate::terminal::TerminalRuntime,
    expected: crate::detect::Agent,
) -> bool {
    #[cfg(test)]
    if runtime.child_pid().is_none() {
        return true;
    }
    live_runtime_agent(runtime) == Some(expected)
}

fn live_runtime_agent(runtime: &crate::terminal::TerminalRuntime) -> Option<crate::detect::Agent> {
    let job = crate::detect::foreground_job(runtime.child_pid()?)?;
    crate::detect::identify_agent_in_job(&job)
        .map(|(agent, _)| agent)
        .or_else(|| {
            job.processes
                .iter()
                .find_map(|process| crate::platform::process_agent_hint(process.pid))
        })
}

struct PreparedAgentSlot {
    name: String,
    dir: std::path::PathBuf,
    envs: &'static [&'static str],
}

pub(super) enum AgentStartError {
    InvalidName,
    UnsupportedKind(String),
    ModelUnsupported(String),
    InvalidModel,
    InvalidEnv(String),
    InvalidSlot,
    SlotUnsupported(String),
    SlotUnavailable(String),
    InvalidArgument,
    InvalidTimeout,
    TargetNotFound(String),
    TargetBusy(String),
    TargetUnavailable(String),
    InputFailed(String),
    /// The tier could not be used: `driver_unavailable` or `driver_handshake_failed`.
    Driver {
        code: String,
        message: String,
    },
    DuplicateName {
        name: String,
        candidates: Vec<crate::api::schema::AgentInfo>,
    },
    Isolation(super::isolation::IsolationFailure),
}

pub(super) enum AgentRenameError {
    Target(TerminalTargetError),
    InvalidName,
    NotAgent,
    PendingLaunch,
    DuplicateName {
        name: String,
        candidates: Vec<crate::api::schema::AgentInfo>,
    },
}

/// When a blocked agent's usage limit lifts, RFC 3339, while that is still in
/// the future; a passed reset is no ETA.
fn rate_limit_reset_at(
    terminal: &crate::terminal::TerminalState,
    status: crate::api::schema::AgentStatus,
) -> Option<String> {
    if status != crate::api::schema::AgentStatus::Blocked {
        return None;
    }
    let reset_ms = terminal.agent_rate_limit_reset_ms?;
    (reset_ms > crate::security::system_unix_ms())
        .then(|| crate::api::schema::rfc3339(reset_ms))
        .flatten()
}

#[cfg(test)]
mod tests {
    use super::{valid_agent_name, valid_agent_team, AgentStartError, App};
    use crate::api::schema::{AgentStartParams, Method, PaneResumeParams};
    use crate::app::terminal_targets::TerminalTargetError;
    use crate::app::AppPolicy;
    use crate::config::Config;
    use crate::workspace::Workspace;
    use std::time::Instant;

    fn app_with_shell_pane() -> (App, String, tokio::sync::mpsc::Receiver<bytes::Bytes>) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &Config::default(),
            AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.state.workspaces = vec![Workspace::test_new("start")];
        app.state.ensure_test_terminals();
        app.state.active = Some(0);
        app.state.selected = 0;
        app.state.mode = crate::app::Mode::Terminal;
        let pane_id = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0]
            .terminal_id(pane_id)
            .unwrap()
            .clone();
        let (runtime, bytes) = crate::terminal::TerminalRuntime::test_with_channel(80, 24);
        app.terminal_runtimes.insert(terminal_id, runtime);
        let public_pane_id = app.pane_info(0, pane_id).unwrap().pane_id;
        // The receiver must outlive the runtime or every send reports a closed channel.
        (app, public_pane_id, bytes)
    }

    fn start_params(
        pane_id: &str,
        kind: &str,
        model: Option<&str>,
        args: &[&str],
    ) -> AgentStartParams {
        AgentStartParams {
            name: "worker".into(),
            kind: kind.into(),
            model: model.map(str::to_owned),
            pane_id: pane_id.into(),
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            slot: None,
            env: Default::default(),
            isolation: Default::default(),
            timeout_ms: Some(10_000),
            driver: crate::driver::DriverPreference::Pty,
        }
    }

    #[tokio::test]
    async fn start_agent_places_the_vendor_sandbox_flags_after_the_executable() {
        let (mut app, pane_id, _bytes) = app_with_shell_pane();
        let mut params = start_params(&pane_id, "codex", None, &["resume", "sess-1"]);
        params.isolation = crate::api::schema::IsolationRequest::AgentSandbox;
        let started = app.start_agent(params).unwrap_or_else(|err| {
            panic!(
                "codex documents a sandbox: {}",
                app.agent_start_error_body(err).message
            )
        });
        assert_eq!(
            started.argv,
            [
                "codex",
                "--sandbox",
                "workspace-write",
                "--ask-for-approval",
                "never",
                "resume",
                "sess-1",
            ]
        );
        assert_eq!(
            started.isolation.level,
            crate::api::schema::IsolationLevel::AgentSandbox
        );
        assert_eq!(
            started.agent.isolation.as_ref().map(|info| info.level),
            Some(crate::api::schema::IsolationLevel::AgentSandbox)
        );
        // An argument that switches the sandbox off again is refused before anything is typed.
        let (mut app, pane_id, _bytes) = app_with_shell_pane();
        let mut params = start_params(&pane_id, "codex", None, &["--yolo"]);
        params.isolation = crate::api::schema::IsolationRequest::AgentSandbox;
        let body = app
            .start_agent(params)
            .err()
            .map(|err| app.agent_start_error_body(err))
            .expect("--yolo cannot follow --isolation agent-sandbox");
        assert_eq!(body.code, "invalid_agent_argument");
        assert!(body.message.contains("--yolo"), "{}", body.message);
    }

    #[tokio::test]
    async fn start_agent_places_the_native_model_flag_before_agent_args() {
        let (mut app, pane_id, _bytes) = app_with_shell_pane();
        let started = app
            .start_agent(start_params(
                &pane_id,
                "codex",
                Some("gpt-5.1"),
                &["--full-auto"],
            ))
            .map_err(|err| app.agent_start_error_body(err))
            .unwrap_or_else(|err| panic!("codex accepts a model: {}", err.code));
        assert_eq!(started.argv, ["codex", "--model", "gpt-5.1", "--full-auto"]);
        assert_eq!(started.agent.model.as_deref(), Some("gpt-5.1"));
        assert_eq!(started.agent.team, None);
        assert_eq!((started.slot, started.slot_dir), (None, None));
    }

    #[tokio::test]
    async fn start_agent_without_model_keeps_the_plain_command() {
        let (mut app, pane_id, _bytes) = app_with_shell_pane();
        let started = app
            .start_agent(start_params(&pane_id, "pi", None, &["--no-session"]))
            .ok()
            .expect("pi starts without a model");
        assert_eq!(started.argv, ["pi", "--no-session"]);
        assert_eq!((started.agent.model, started.agent.team), (None, None));
    }

    #[tokio::test]
    async fn start_agent_rejects_models_for_kinds_without_a_flag() {
        let (mut app, pane_id, _bytes) = app_with_shell_pane();
        let err = app
            .start_agent(start_params(&pane_id, "mastracode", Some("x"), &[]))
            .expect_err("mastracode has no model flag");
        let body = app.agent_start_error_body(err);
        assert_eq!(body.code, "agent_model_unsupported");
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn start_agent_with_a_slot_moves_the_configuration_home() {
        use std::os::unix::fs::PermissionsExt;

        let (mut app, pane_id, mut bytes) = app_with_shell_pane();
        let base = std::env::temp_dir().join(format!("orbix-start-slot-{}", std::process::id()));
        app.state.slots_directory = base.join("slots");
        let mut params = start_params(&pane_id, "codex", Some("gpt-5.1"), &["resume"]);
        params.slot = Some("work".into());
        let started = app.start_agent(params).unwrap_or_else(|err| {
            panic!(
                "codex starts in a slot: {}",
                app.agent_start_error_body(err).code
            )
        });
        assert_eq!(started.argv, ["codex", "--model", "gpt-5.1", "resume"]);
        assert_eq!(started.slot.as_deref(), Some("work"));
        let expected_dir = crate::worktree::canonical_or_original(
            &app.state.slots_directory.join("codex").join("work"),
        );
        assert_eq!(started.slot_dir, Some(expected_dir.display().to_string()));
        let mode = std::fs::metadata(&expected_dir)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!(mode, 0o700);
        let typed = String::from_utf8_lossy(&bytes.try_recv().unwrap()).into_owned();
        assert!(
            typed.starts_with("sh -c 'IFS=$(printf \"\\nX\"); "),
            "the default policy strips the environment: {typed:?}"
        );
        assert!(
            typed.contains(&format!(
                "\"$@\" \"CODEX_HOME={}\" \"codex\" \"--model\" \"gpt-5.1\" \"resume\"'\r",
                expected_dir.display()
            )),
            "typed {typed:?}"
        );
        assert!(
            typed.contains("${CODEX_HOME+\"CODEX_HOME=$CODEX_HOME\"}")
                && !typed.contains("CLAUDE_CONFIG_DIR"),
            "only this kind's configuration-home variable is kept from the shell: {typed:?}"
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[tokio::test]
    async fn start_agent_applies_env_overrides_and_the_inherit_escape_hatch() {
        let (mut app, pane_id, mut bytes) = app_with_shell_pane();
        let mut params = start_params(&pane_id, "codex", None, &[]);
        params.env = std::collections::HashMap::from([
            (
                "ANTHROPIC_API_KEY".to_string(),
                Some("sk-explicit".to_string()),
            ),
            ("MY_TOOL_TOKEN".to_string(), None),
        ]);
        app.start_agent(params)
            .unwrap_or_else(|err| panic!("codex starts: {}", app.agent_start_error_body(err).code));
        let typed = String::from_utf8_lossy(&bytes.try_recv().unwrap()).into_owned();
        assert!(
            typed.contains("\"ANTHROPIC_API_KEY=sk-explicit\" \"codex\""),
            "{typed:?}"
        );
        assert!(
            typed.contains("${MY_TOOL_TOKEN+\"MY_TOOL_TOKEN=$MY_TOOL_TOKEN\"}"),
            "a bare --env NAME passes the shell's value through: {typed:?}"
        );
        assert!(!typed.contains("${ANTHROPIC_API_KEY+"), "{typed:?}");

        let mut params = start_params(&pane_id, "pi", None, &[]);
        params.name = "invalid-env".into();
        params.env = std::collections::HashMap::from([("BAD NAME".to_string(), None)]);
        let err = app.start_agent(params).expect_err("unsafe env name");
        assert_eq!(app.agent_start_error_body(err).code, "invalid_env");

        let (mut app, pane_id, mut bytes) = app_with_shell_pane();
        app.state.agent_env_policy =
            crate::agent_env::EnvPolicy::new(false, &[], &std::collections::BTreeMap::new());
        let mut params = start_params(&pane_id, "pi", None, &["--no-session"]);
        params.name = "inherited".into();
        params.env =
            std::collections::HashMap::from([("EDITOR".to_string(), Some("vim".to_string()))]);
        app.start_agent(params)
            .unwrap_or_else(|err| panic!("pi starts: {}", app.agent_start_error_body(err).code));
        let typed = String::from_utf8_lossy(&bytes.try_recv().unwrap()).into_owned();
        assert_eq!(
            typed, "env EDITOR=vim pi --no-session\r",
            "strip_env = false restores plain inheritance"
        );
    }

    #[tokio::test]
    async fn start_agent_rejects_slots_the_kind_or_name_cannot_serve() {
        let (mut app, pane_id, _bytes) = app_with_shell_pane();
        let mut params = start_params(&pane_id, "cursor", None, &[]);
        params.slot = Some("work".into());
        let err = app
            .start_agent(params)
            .expect_err("cursor documents no home variable");
        let body = app.agent_start_error_body(err);
        assert_eq!(body.code, "agent_slot_unsupported");
        assert!(body.message.contains("cursor"));

        let mut params = start_params(&pane_id, "codex", None, &[]);
        params.slot = Some("../escape".into());
        let err = app.start_agent(params).expect_err("path in slot");
        assert_eq!(app.agent_start_error_body(err).code, "invalid_agent_slot");
        assert_eq!(
            app.state
                .terminals
                .values()
                .filter(|t| t.agent_name.is_some())
                .count(),
            0
        );
    }

    fn osc_7577(argv: &[&str], token: &str, pid: u32) -> Vec<u8> {
        use base64::Engine as _;
        use sha2::{Digest, Sha256};

        let args = argv
            .iter()
            .map(|arg| base64::engine::general_purpose::STANDARD.encode(arg))
            .collect::<Vec<_>>()
            .join(",");
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or(0);
        let body = format!("pid={pid}:time={now}:argv={args}");
        let mut hasher = Sha256::new();
        hasher.update(body.as_bytes());
        hasher.update(b":");
        hasher.update(token.as_bytes());
        let mac: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("\x1b]7577;{body}:mac={mac}\x1b\\").into_bytes()
    }

    fn osc_7577_clear(token: &str, pid: u32) -> Vec<u8> {
        use sha2::{Digest, Sha256};

        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|since| since.as_secs())
            .unwrap_or(0);
        let body = format!("pid={pid}:time={now}:clear=1");
        let mut hasher = Sha256::new();
        hasher.update(body.as_bytes());
        hasher.update(b":");
        hasher.update(token.as_bytes());
        let mac: String = hasher
            .finalize()
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        format!("\x1b]7577;{body}:mac={mac}\x1b\\").into_bytes()
    }

    #[tokio::test]
    async fn pane_output_captures_only_verified_osc_7577_hints() {
        let (app, _pane_id, _bytes) = app_with_shell_pane();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let token = "unit-test-osc7577-token-0123456789";
        let report = osc_7577(&["/opt/bin/mytool", "--resume", "s1"], token, 4242);

        // Without a token (an imported handoff runtime, or Orbix running elevated) every
        // report is refused.
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_process_pty_bytes(&report);
        assert!(app.pane_info(0, root).unwrap().resume_hint.is_none());

        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_set_resume_token(Some(token.into()));
        let wrong_mac = osc_7577(&["/opt/bin/mytool"], "another-token-value-0123456789", 4242);
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_process_pty_bytes(&wrong_mac);
        assert!(
            app.pane_info(0, root).unwrap().resume_hint.is_none(),
            "a report with the wrong token's mac is ignored"
        );

        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_process_pty_bytes(&report);
        let info = app.pane_info(0, root).unwrap();
        let hint = info
            .resume_hint
            .as_ref()
            .expect("a verified report is stored");
        assert_eq!(hint.argv, ["/opt/bin/mytool", "--resume", "s1"]);
        assert_eq!(hint.pid, 4242);
        assert!(hint.received_at > 0);

        // Last write wins: a verified report from another owner replaces the hint; a clear
        // only ever removes the record of the owner that sent it.
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_process_pty_bytes(&osc_7577(&["other"], token, 5));
        assert_eq!(
            app.pane_info(0, root)
                .unwrap()
                .resume_hint
                .map(|hint| hint.argv),
            Some(vec!["other".to_string()])
        );
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_process_pty_bytes(&osc_7577_clear(token, 4242));
        assert_eq!(
            app.pane_info(0, root)
                .unwrap()
                .resume_hint
                .map(|hint| hint.argv),
            Some(vec!["other".to_string()]),
            "a clear only removes the record of the owner that sent it"
        );
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_process_pty_bytes(&osc_7577_clear(token, 5));
        assert!(app.pane_info(0, root).unwrap().resume_hint.is_none());
    }

    /// Removes the test's private directory when the test ends.
    struct TempDir(std::path::PathBuf);

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn private_dir(name: &str) -> TempDir {
        let path = std::env::temp_dir().join(format!(
            "orbix-wt-test-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&path).unwrap();
        TempDir(path)
    }

    #[tokio::test]
    async fn pane_resume_queues_only_a_recent_trusted_hint_into_an_idle_pane() {
        let (mut app, pane_id, mut bytes) = app_with_shell_pane();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let trust_dir = private_dir("resume-trust");
        app.state.resume_trust_path = trust_dir.0.join("resume-trust.json");
        let token = "unit-test-osc7577-token-0123456789";
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_set_resume_token(Some(token.into()));
        let resume = |app: &mut App, dry_run: bool, trust_program: bool| -> serde_json::Value {
            let response = app.handle_api_request(crate::api::schema::Request {
                id: "req".into(),
                method: Method::PaneResume(PaneResumeParams {
                    pane_id: pane_id.clone(),
                    dry_run,
                    trust_program,
                    json: false,
                }),
            });
            serde_json::from_str(&response).unwrap()
        };

        assert_eq!(
            resume(&mut app, false, false)["error"]["code"],
            "resume_hint_missing"
        );
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_process_pty_bytes(&osc_7577(
                &["/opt/bin/mytool", "--resume", "s1"],
                token,
                4242,
            ));
        assert_eq!(
            resume(&mut app, false, false)["error"]["code"],
            "resume_hint_untrusted",
            "an unknown program is not resumed by default"
        );
        assert_eq!(
            resume(&mut app, true, false)["error"]["code"],
            "resume_hint_untrusted"
        );
        let dry = resume(&mut app, true, true);
        assert_eq!(dry["result"]["type"], "pane_resumed");
        assert_eq!(dry["result"]["dry_run"], true);
        assert_eq!(
            dry["result"]["argv"],
            serde_json::json!(["/opt/bin/mytool", "--resume", "s1"])
        );
        assert!(
            bytes.try_recv().is_err(),
            "a dry run prints the command and types nothing"
        );
        let cwd = app.state.terminals[&terminal_id].cwd.clone();
        assert!(crate::resume_hint::is_trusted(
            &app.state.resume_trust_path,
            &crate::resume_hint::worktree_key(&cwd),
            "/opt/bin/mytool"
        ));
        let queued = resume(&mut app, false, false);
        assert_eq!(
            queued["result"]["dry_run"], false,
            "trusted since --trust-program"
        );
        let typed = String::from_utf8_lossy(&bytes.try_recv().unwrap()).into_owned();
        assert!(
            typed.ends_with(&(r#""/opt/bin/mytool" "--resume" "s1"'"#.to_string() + "\r"))
                && typed.starts_with("sh -c '"),
            "the allow-listed launch line ends with exactly the stored argv: {typed:?}"
        );

        // A known agent kind is trusted without opt-in.
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_process_pty_bytes(&osc_7577(&["claude", "--resume", "abc"], token, 4242));
        let queued = resume(&mut app, false, false);
        assert_eq!(
            queued["result"]["argv"],
            serde_json::json!(["claude", "--resume", "abc"])
        );
        let typed = String::from_utf8_lossy(&bytes.try_recv().unwrap()).into_owned();
        assert!(
            typed.ends_with(&(r#""claude" "--resume" "abc"'"#.to_string() + "\r")),
            "{typed:?}"
        );
    }

    #[tokio::test]
    async fn tagging_sets_and_clears_the_team_reported_by_agent_info() {
        let (mut app, pane_id, _bytes) = app_with_shell_pane();
        app.start_agent(start_params(&pane_id, "pi", None, &[]))
            .ok()
            .expect("pi starts");
        let tagged = app
            .tag_agent_target("worker", Some("backend".into()))
            .unwrap();
        assert_eq!(tagged.team.as_deref(), Some("backend"));
        assert_eq!(
            app.tag_agent_target("worker", None).unwrap().team,
            None,
            "clearing drops the tag"
        );
        assert!(matches!(
            app.tag_agent_target("missing", Some("backend".into())),
            Err(TerminalTargetError::NotFound { .. })
        ));
        assert!(valid_agent_team("backend-2_x"));
        assert!(!valid_agent_team("Backend"));
    }

    #[test]
    fn agent_names_use_a_small_cli_safe_grammar() {
        for name in ["a", "reviewer-one", "reviewer_2", &"a".repeat(32)] {
            assert!(valid_agent_name(name), "expected {name:?} to be valid");
        }
        for name in [
            "",
            " reviewer",
            "reviewer ",
            "reviewer one",
            "Reviewer",
            "1reviewer",
            "reviewer.one",
            &"a".repeat(33),
        ] {
            assert!(!valid_agent_name(name), "expected {name:?} to be invalid");
        }
    }

    #[tokio::test]
    async fn pane_resume_never_types_the_bare_line_of_an_isolated_program() {
        let (mut app, _pane_id, _bytes) = app_with_shell_pane();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let token = "unit-test-osc7577-token-isolated";
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_set_resume_token(Some(token.into()));
        app.terminal_runtimes
            .get(&terminal_id)
            .unwrap()
            .test_process_pty_bytes(&osc_7577(
                &["/opt/bin/mytool", "--resume", "s1"],
                token,
                4242,
            ));
        let target = app.public_pane_id(0, root).unwrap();
        let resume = |app: &mut App| {
            app.handle_api_request(crate::api::schema::Request {
                id: "resume".into(),
                method: crate::api::schema::Method::PaneResume(
                    crate::api::schema::PaneResumeParams {
                        pane_id: target.clone(),
                        dry_run: true,
                        trust_program: true,
                        json: false,
                    },
                ),
            })
        };
        let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.set_agent_isolation(Some(crate::api::schema::IsolationInfo {
            level: crate::api::schema::IsolationLevel::Container,
            source: crate::api::schema::IsolationSource::Explicit,
            runtime: Some("docker".into()),
            image: Some("orbix-agent:test".into()),
            workdir: None,
            network: None,
            read_only: None,
        }));
        let response: serde_json::Value = serde_json::from_str(&resume(&mut app)).unwrap();
        assert_eq!(
            response["error"]["code"], "isolation_required",
            "{response}"
        );
        // The isolation fields ride flattened beside code and message.
        assert_eq!(response["error"]["level"], "container");
        assert!(
            response["error"]["remedies"][0]
                .as_str()
                .is_some_and(|remedy| remedy.contains("--isolation")),
            "{response}"
        );
        // The pane's shell saw no resume line.
        assert!(app.pane_info(0, root).unwrap().resume_hint.is_some());

        // The shell coming back is what unlocks the pane: a plain launch on the
        // same shell is not, since the isolated program's hint outlives it.
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_agent_isolation(None);
        let response: serde_json::Value = serde_json::from_str(&resume(&mut app)).unwrap();
        assert_eq!(
            response["error"]["code"], "isolation_required",
            "{response}"
        );
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .clear_agent_runtime_identity_after_respawn();
        let response: serde_json::Value = serde_json::from_str(&resume(&mut app)).unwrap();
        assert_ne!(
            response["error"]["code"], "isolation_required",
            "{response}"
        );
    }

    /// `pane resume` is only asked for once the program has exited, and exiting
    /// is what clears the agent's name and its isolation record. The refusal must
    /// not depend on that record: the pane remembers the level its shell ran at.
    #[tokio::test]
    async fn pane_resume_still_refuses_once_the_isolated_program_has_exited() {
        use crate::api::schema::IsolationLevel;
        let (mut app, pane_id, _bytes) = app_with_shell_pane();
        let mut params = start_params(&pane_id, "codex", None, &["resume", "sess-1"]);
        params.isolation = crate::api::schema::IsolationRequest::AgentSandbox;
        let _ = app.start_agent(params).unwrap_or_else(|err| {
            panic!(
                "codex documents a sandbox: {}",
                app.agent_start_error_body(err).message
            )
        });
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        {
            let terminal = app.state.terminals.get(&terminal_id).unwrap();
            assert_eq!(
                terminal.agent_isolation.as_ref().map(|info| info.level),
                Some(IsolationLevel::AgentSandbox)
            );
        }
        // The program reports its resume hint and exits; the reconcile that sees
        // the exit clears the agent's name, and with it its isolation record.
        let token = "unit-test-osc7577-token-exited";
        let runtime = app.terminal_runtimes.get(&terminal_id).unwrap();
        runtime.test_set_resume_token(Some(token.into()));
        runtime.test_process_pty_bytes(&osc_7577(&["codex", "--resume", "sess-1"], token, 4242));
        assert!(app
            .state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .reconcile_managed_agent_at(Instant::now(), true));
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        assert!(terminal.agent_name.is_none());
        assert!(
            terminal.agent_isolation.is_none(),
            "the record went with the name"
        );
        assert_eq!(
            terminal.isolated_launch_level,
            Some(IsolationLevel::AgentSandbox)
        );

        let target = app.public_pane_id(0, root).unwrap();
        let resume = |app: &mut App| {
            app.handle_api_request(crate::api::schema::Request {
                id: "resume".into(),
                method: crate::api::schema::Method::PaneResume(
                    crate::api::schema::PaneResumeParams {
                        pane_id: target.clone(),
                        dry_run: true,
                        trust_program: true,
                        json: false,
                    },
                ),
            })
        };
        let response: serde_json::Value = serde_json::from_str(&resume(&mut app)).unwrap();
        assert_eq!(
            response["error"]["code"], "isolation_required",
            "the bare line must never be typed: {response}"
        );
        assert_eq!(response["error"]["level"], "agent-sandbox");
        assert!(
            response["error"]["message"]
                .as_str()
                .unwrap()
                .contains("ran isolated"),
            "{response}"
        );
        // A plain launch on the same shell leaves the earlier program's hint in
        // place, so the pane stays refused.
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_agent_isolation(Some(crate::api::schema::IsolationInfo {
                level: IsolationLevel::None,
                source: crate::api::schema::IsolationSource::Explicit,
                runtime: None,
                image: None,
                workdir: None,
                network: None,
                read_only: None,
            }));
        let response: serde_json::Value = serde_json::from_str(&resume(&mut app)).unwrap();
        assert_eq!(
            response["error"]["code"], "isolation_required",
            "{response}"
        );
        // The shell coming back is what unlocks the pane.
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .clear_agent_runtime_identity_after_respawn();
        let response: serde_json::Value = serde_json::from_str(&resume(&mut app)).unwrap();
        assert_ne!(
            response["error"]["code"], "isolation_required",
            "{response}"
        );
    }

    /// A worktree launch's bare argv runs in the same checkout, so `pane resume`
    /// is not refused for it: only a wrapped launch keeps the line from being typed.
    #[tokio::test]
    async fn pane_resume_is_not_refused_for_a_worktree_launch() {
        use crate::api::schema::IsolationLevel;
        let (mut app, _pane_id, _bytes) = app_with_shell_pane();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let token = "unit-test-osc7577-token-worktree";
        let runtime = app.terminal_runtimes.get(&terminal_id).unwrap();
        runtime.test_set_resume_token(Some(token.into()));
        runtime.test_process_pty_bytes(&osc_7577(&["codex", "--resume", "sess-1"], token, 4242));
        app.state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .set_agent_isolation(Some(crate::api::schema::IsolationInfo {
                level: IsolationLevel::Worktree,
                source: crate::api::schema::IsolationSource::Explicit,
                runtime: None,
                image: None,
                workdir: None,
                network: None,
                read_only: None,
            }));
        assert_eq!(
            app.state.terminals[&terminal_id].isolated_launch_level,
            Some(IsolationLevel::Worktree)
        );
        let target = app.public_pane_id(0, root).unwrap();
        let response = app.handle_api_request(crate::api::schema::Request {
            id: "resume".into(),
            method: crate::api::schema::Method::PaneResume(crate::api::schema::PaneResumeParams {
                pane_id: target,
                dry_run: true,
                trust_program: true,
                json: true,
            }),
        });
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_ne!(
            response["error"]["code"], "isolation_required",
            "{response}"
        );
        assert_ne!(
            response["error"]["code"], "resume_hint_missing",
            "{response}"
        );
    }

    /// A later launch on the same shell that fails (its bridge exits before its
    /// first report) puts the pane's isolation records back rather than clearing
    /// them: the earlier isolated program's hint is still on this shell, so
    /// `pane resume` keeps refusing.
    #[tokio::test]
    async fn pane_resume_still_refuses_after_a_failed_launch_on_the_same_shell() {
        use crate::api::schema::IsolationLevel;
        let (mut app, pane_id, _bytes) = app_with_shell_pane();
        let mut params = start_params(&pane_id, "codex", None, &["resume", "sess-1"]);
        params.isolation = crate::api::schema::IsolationRequest::AgentSandbox;
        let _ = app.start_agent(params).unwrap_or_else(|err| {
            panic!(
                "codex documents a sandbox: {}",
                app.agent_start_error_body(err).message
            )
        });
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        // The isolated program exits; its record goes, the shell's level stays.
        let token = "unit-test-osc7577-token-failed-launch";
        let runtime = app.terminal_runtimes.get(&terminal_id).unwrap();
        runtime.test_set_resume_token(Some(token.into()));
        runtime.test_process_pty_bytes(&osc_7577(&["codex", "--resume", "sess-1"], token, 4242));
        assert!(app
            .state
            .terminals
            .get_mut(&terminal_id)
            .unwrap()
            .reconcile_managed_agent_at(Instant::now(), true));
        // A plain structured launch on the same shell, as `start_agent` begins
        // one, whose bridge exits before its first report.
        {
            let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
            terminal.begin_launch_isolation();
            terminal.set_agent_isolation(Some(crate::api::schema::IsolationInfo {
                level: IsolationLevel::None,
                source: crate::api::schema::IsolationSource::Explicit,
                runtime: None,
                image: None,
                workdir: None,
                network: None,
                read_only: None,
            }));
            terminal.begin_driver(crate::detect::Agent::Codex, crate::driver::DriverTier::Acp);
            assert!(terminal
                .driver_launch_failed(Some("adapter_exited: the adapter exited with 3"))
                .is_some());
            assert_eq!(
                terminal.isolated_launch_level,
                Some(IsolationLevel::AgentSandbox),
                "the failed launch put the shell's level back"
            );
        }
        let target = app.public_pane_id(0, root).unwrap();
        let response = app.handle_api_request(crate::api::schema::Request {
            id: "resume".into(),
            method: crate::api::schema::Method::PaneResume(crate::api::schema::PaneResumeParams {
                pane_id: target,
                dry_run: true,
                trust_program: true,
                json: false,
            }),
        });
        let response: serde_json::Value = serde_json::from_str(&response).unwrap();
        assert_eq!(
            response["error"]["code"], "isolation_required",
            "the bare line must never be typed: {response}"
        );
    }

    /// A launch whose line was never typed leaves no isolation behind on a pane
    /// that stays a shell: nothing runs wrapped, so nothing is refused or removed.
    #[tokio::test]
    async fn a_launch_whose_line_was_never_typed_leaves_no_isolation_on_the_pane() {
        let (mut app, pane_id, pane_writer) = app_with_shell_pane();
        // The pane's writer is gone, as for a runtime that just shut down: the
        // launch is refused after its record was written, and takes it back.
        drop(pane_writer);
        let mut params = start_params(&pane_id, "codex", None, &[]);
        params.isolation = crate::api::schema::IsolationRequest::AgentSandbox;
        assert!(
            matches!(
                app.start_agent(params),
                Err(AgentStartError::InputFailed(_))
            ),
            "the line could not be typed"
        );
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        assert!(terminal.agent_isolation.is_none());
        assert_eq!(terminal.isolated_launch_level, None, "nothing ran isolated");
        assert!(terminal.isolation_container.is_none());
    }

    /// `agent start --isolation agent-sandbox` refuses an argument that would switch
    /// the vendor's sandbox off, in every form the vendor's parser accepts, before a
    /// line is typed; the answer is `invalid_agent_argument`.
    #[tokio::test]
    async fn agent_start_refuses_a_sandbox_switch_in_every_form_it_is_written() {
        use crate::api::schema::{IsolationLevel, IsolationRequest};
        let (mut app, pane_id, _bytes) = app_with_shell_pane();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let cases: [(&str, &[&str]); 6] = [
            ("codex", &["-c", "sandbox_mode=danger-full-access"]),
            ("codex", &["--sandbox=danger-full-access"]),
            ("codex", &["--config", "approval_policy=never"]),
            ("codex", &["--profile=yolo"]),
            ("claude", &["--settings={\"sandbox\":{\"enabled\":false}}"]),
            ("claude", &["resume", "sess-1", "--settings", "{}"]),
        ];
        for (kind, args) in cases {
            let mut params = start_params(&pane_id, kind, None, args);
            params.isolation = IsolationRequest::AgentSandbox;
            match app.start_agent(params) {
                Err(AgentStartError::Isolation(failure)) => {
                    assert_eq!(failure.code(), "invalid_agent_argument", "{kind} {args:?}");
                    let refusal = failure.refusal();
                    assert_eq!(refusal.level, IsolationLevel::AgentSandbox);
                    // The reason names the argument that switches the sandbox off,
                    // wherever in the line the vendor's parser reads it.
                    let agent = crate::detect::identify_agent(kind).unwrap();
                    let conflict = args
                        .iter()
                        .find(|arg| crate::isolation::sandbox_conflicting_arg(agent, arg))
                        .unwrap();
                    assert!(
                        refusal.reason.contains(conflict),
                        "{kind} {args:?}: {}",
                        refusal.reason
                    );
                }
                Err(other) => panic!(
                    "{kind} {args:?} was refused as: {}",
                    app.agent_start_error_body(other).message
                ),
                Ok(started) => panic!("{kind} {args:?} was started: {:?}", started.argv),
            }
        }
        // Nothing reached the pane: it keeps no agent and no isolation.
        let terminal = app
            .state
            .terminals
            .get(
                &app.state.workspaces[0].tabs[0].panes[&root]
                    .attached_terminal_id
                    .clone(),
            )
            .unwrap();
        assert!(terminal.agent_name.is_none());
        assert_eq!(terminal.isolated_launch_level, None);
        // The same arguments go through when the caller drops the sandbox instead.
        let mut params = start_params(&pane_id, "codex", None, &["-c", "model=x"]);
        params.isolation = IsolationRequest::None;
        let started = app.start_agent(params).unwrap_or_else(|err| {
            panic!(
                "the vendor's own flags are the caller's: {}",
                app.agent_start_error_body(err).message
            )
        });
        assert_eq!(started.argv, ["codex", "-c", "model=x"]);
    }
}
