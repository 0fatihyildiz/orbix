use std::time::Instant;

use bytes::Bytes;
use ratatui::layout::Rect;

use super::App;

struct PendingAgentResumeCandidate {
    pane_id: crate::layout::PaneId,
    terminal_id: crate::terminal::TerminalId,
    cwd: std::path::PathBuf,
    plan: crate::agent_resume::AgentResumePlan,
    rows: u16,
    cols: u16,
}

impl App {
    pub(crate) fn has_pending_agent_resumes(&self) -> bool {
        self.state
            .terminals
            .values()
            .any(|terminal| terminal.pending_agent_resume_plan.is_some())
    }

    pub(crate) fn sync_pending_agent_resume_deadline(&mut self, now: Instant) {
        if !self.has_pending_agent_resumes() {
            self.pending_agent_resume_deadline = None;
            self.next_agent_resume_at = None;
            return;
        }
        if self.pending_agent_resume_candidates().is_empty() {
            self.pending_agent_resume_deadline = None;
            return;
        }
        if let Some(next) = self.next_agent_resume_at {
            self.pending_agent_resume_deadline = Some(next);
        } else {
            self.pending_agent_resume_deadline
                .get_or_insert(now + super::PENDING_AGENT_RESUME_THEME_WAIT);
        }
    }

    pub(crate) fn pending_agent_resume_due(&self, now: Instant) -> bool {
        self.pending_agent_resume_deadline
            .is_some_and(|deadline| now >= deadline)
    }

    pub(crate) fn start_pending_agent_resumes(
        &mut self,
        now: Instant,
        allow_empty_theme: bool,
    ) -> bool {
        // Geometry/theme events can also enter here; they must not bypass spacing.
        if self.next_agent_resume_at.is_some_and(|next| now < next) {
            return false;
        }
        let pending = self.pending_agent_resume_candidates();
        let mut changed = false;
        for PendingAgentResumeCandidate {
            pane_id,
            terminal_id,
            cwd,
            plan,
            rows,
            cols,
        } in pending
        {
            if self.terminal_runtimes.get(&terminal_id).is_some() {
                continue;
            }
            changed |= self.start_pending_agent_resume(
                pane_id,
                terminal_id,
                cwd,
                plan,
                rows,
                cols,
                allow_empty_theme,
            );
            if changed && !self.startup_per_agent_delay.is_zero() {
                self.next_agent_resume_at = Some(now + self.startup_per_agent_delay);
                self.pending_agent_resume_deadline = self.next_agent_resume_at;
                break;
            }
        }

        if changed {
            self.schedule_session_save();
        }
        if !self.has_pending_agent_resumes() || self.pending_agent_resume_candidates().is_empty() {
            self.pending_agent_resume_deadline = None;
        }
        if !self.has_pending_agent_resumes() {
            self.next_agent_resume_at = None;
        }
        changed
    }

    fn pending_agent_resume_candidates(&self) -> Vec<PendingAgentResumeCandidate> {
        let terminal_area = self.state.view.terminal_area;
        if terminal_area.width == 0 || terminal_area.height == 0 {
            return Vec::new();
        };

        let mut pending = Vec::new();
        for (ws_idx, ws) in self.state.workspaces.iter().enumerate() {
            for (tab_idx, tab) in ws.tabs.iter().enumerate() {
                for info in
                    self.pending_agent_resume_pane_infos(ws_idx, tab_idx, tab, terminal_area)
                {
                    let Some(pane) = tab.panes.get(&info.id) else {
                        continue;
                    };
                    if self
                        .terminal_runtimes
                        .get(&pane.attached_terminal_id)
                        .is_some()
                    {
                        continue;
                    }
                    let Some(terminal) = self.state.terminals.get(&pane.attached_terminal_id)
                    else {
                        continue;
                    };
                    let Some(plan) = terminal.pending_agent_resume_plan.clone() else {
                        continue;
                    };
                    pending.push(PendingAgentResumeCandidate {
                        pane_id: info.id,
                        terminal_id: pane.attached_terminal_id.clone(),
                        cwd: terminal.cwd.clone(),
                        plan,
                        rows: info.inner_rect.height,
                        cols: info.inner_rect.width,
                    });
                }
            }
        }
        pending
    }

    fn pending_agent_resume_pane_infos(
        &self,
        ws_idx: usize,
        tab_idx: usize,
        tab: &crate::workspace::Tab,
        terminal_area: Rect,
    ) -> Vec<crate::layout::PaneInfo> {
        let mut pane_infos = derived_pending_agent_resume_pane_infos(
            tab,
            terminal_area,
            self.state.pane_borders,
            self.state.pane_gaps,
            self.state.pane_outer_borders,
        );

        if self.state.active == Some(ws_idx)
            && self
                .state
                .workspaces
                .get(ws_idx)
                .is_some_and(|ws| tab_idx == ws.active_tab_index())
        {
            for visible_info in &self.state.view.pane_infos {
                if let Some(info) = pane_infos
                    .iter_mut()
                    .find(|info| info.id == visible_info.id)
                {
                    *info = visible_info.clone();
                } else {
                    pane_infos.push(visible_info.clone());
                }
            }
        }

        pane_infos
    }

    pub(crate) fn start_pending_agent_resume_for_terminal(
        &mut self,
        terminal_id: &crate::terminal::TerminalId,
        rows: u16,
        cols: u16,
        allow_empty_theme: bool,
    ) -> bool {
        if self.terminal_runtimes.get(terminal_id).is_some() {
            return false;
        }
        let Some((pane_id, cwd, plan)) = self.state.workspaces.iter().find_map(|ws| {
            ws.tabs.iter().find_map(|tab| {
                tab.layout.pane_ids().into_iter().find_map(|pane_id| {
                    let pane = tab.panes.get(&pane_id)?;
                    if &pane.attached_terminal_id != terminal_id {
                        return None;
                    }
                    let terminal = self.state.terminals.get(terminal_id)?;
                    Some((
                        pane_id,
                        terminal.cwd.clone(),
                        terminal.pending_agent_resume_plan.clone()?,
                    ))
                })
            })
        }) else {
            return false;
        };

        let changed = self.start_pending_agent_resume(
            pane_id,
            terminal_id.clone(),
            cwd,
            plan,
            rows,
            cols,
            allow_empty_theme,
        );
        if changed {
            self.schedule_session_save();
        }
        if !self.has_pending_agent_resumes() {
            self.pending_agent_resume_deadline = None;
        }
        changed
    }

    fn start_pending_agent_resume(
        &mut self,
        pane_id: crate::layout::PaneId,
        terminal_id: crate::terminal::TerminalId,
        cwd: std::path::PathBuf,
        plan: crate::agent_resume::AgentResumePlan,
        rows: u16,
        cols: u16,
        allow_empty_theme: bool,
    ) -> bool {
        let host_terminal_theme = self.state.host_terminal_theme;
        if host_terminal_theme.is_empty() && !allow_empty_theme {
            return false;
        }

        // A pane that ran through a structured driver resumes over the bridge,
        // with a control socket of this server; the link thread starts once the
        // line is typed.
        let driver = self
            .state
            .terminals
            .get(&terminal_id)
            .and_then(|terminal| terminal.driver.clone())
            .filter(|driver| driver.session_id.is_some());
        let ws_idx = self
            .state
            .workspaces
            .iter()
            .position(|ws| ws.pane_state(pane_id).is_some());
        let driver_socket = match &driver {
            Some(_) => {
                let socket =
                    ws_idx.and_then(|ws_idx| self.driver_socket_path(ws_idx, pane_id).ok());
                let Some(socket) = socket else {
                    if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
                        terminal.pending_agent_resume_plan = None;
                        terminal.restore_error = Some(
                            "This machine cannot run the agent's structured driver again; start the agent afresh.".into(),
                        );
                        terminal.revision = terminal.revision.saturating_add(1);
                    }
                    return true;
                };
                Some(socket)
            }
            None => None,
        };
        // Isolation is resolved before anything is spawned: an agent saved at a level
        // this host can no longer provide stays unstarted rather than unwrapped.
        let Some(resume) = self.state.terminals.get(&terminal_id).and_then(|terminal| {
            self.resume_launch(
                &plan,
                terminal,
                pane_id,
                driver.as_ref(),
                driver_socket.as_deref(),
            )
        }) else {
            tracing::warn!(
                pane = pane_id.raw(),
                terminal = %terminal_id,
                agent = %plan.agent,
                "failed to start deferred agent resume with empty argv"
            );
            return false;
        };
        let Some(launch_env) = self
            .find_pane(pane_id)
            .and_then(|(ws_idx, _)| self.pane_launch_env(ws_idx, pane_id, Vec::new()))
        else {
            return false;
        };

        if !cwd.is_dir() {
            if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
                terminal.pending_agent_resume_plan = None;
                terminal.restore_error = Some("Saved directory is unavailable. Restore the directory and restart this session.".into());
                terminal.revision = terminal.revision.saturating_add(1);
            }
            return true;
        }

        let runtime = match crate::terminal::TerminalRuntime::spawn(
            pane_id,
            rows,
            cols,
            cwd,
            self.state.pane_scrollback_limit_bytes,
            host_terminal_theme,
            self.pane_host_terminal_appearance(),
            crate::pane::PaneShellConfig::new(&self.state.default_shell, self.state.shell_mode),
            &launch_env,
            self.event_tx.clone(),
            self.render_notify.clone(),
            self.render_dirty.clone(),
        ) {
            Ok(runtime) => runtime,
            Err(err) => {
                tracing::warn!(
                    pane = pane_id.raw(),
                    terminal = %terminal_id,
                    agent = %plan.agent,
                    err = %err,
                    "failed to start shell for deferred agent resume"
                );
                if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
                    terminal.pending_agent_resume_plan = None;
                    terminal.restore_error = Some(format!("Could not start the saved shell: {err}. Fix the shell configuration and restart this session."));
                    terminal.revision = terminal.revision.saturating_add(1);
                }
                return true;
            }
        };

        let (input, isolation, container) = match resume {
            ResumeLaunch::Plain(command) => (command, None, None),
            ResumeLaunch::Isolated {
                command,
                isolation,
                container,
            } => (command, Some(isolation), container),
            ResumeLaunch::Refused { notice, refusal } => {
                // The shell comes up plain, with the one-line notice in its scrollback;
                // the agent's name answers to nothing and the refusal is journaled.
                self.refuse_isolated_resume(pane_id, &terminal_id, &plan, &refusal);
                (notice, None, None)
            }
        };
        let mut input = input;
        input.push('\r');
        if let Err(err) = runtime.try_send_bytes(Bytes::from(input)) {
            tracing::warn!(
                pane = pane_id.raw(),
                terminal = %terminal_id,
                agent = %plan.agent,
                err = %err,
                "failed to send deferred agent resume command to shell"
            );
            runtime.shutdown();
            return false;
        }

        self.terminal_runtimes.insert(terminal_id.clone(), runtime);
        if let Some(terminal) = self.state.terminals.get_mut(&terminal_id) {
            terminal.pending_agent_resume_plan = None;
            terminal.respawn_shell_on_exit = false;
            if let Some(isolation) = isolation {
                terminal.set_agent_isolation(Some(isolation));
                terminal.set_isolation_container(container);
            }
        }
        if let (Some(driver), Some(socket), Some(ws_idx)) = (driver, driver_socket, ws_idx) {
            let _ = self.launch_driver_link(
                ws_idx,
                pane_id,
                terminal_id,
                driver.kind,
                driver.tier,
                socket,
            );
        }
        true
    }

    /// The agent's own resume argv and the environment Orbix types ahead of it: the
    /// same allow-list as `agent start`, in the identity slot the agent was saved with,
    /// so a resumed agent never sees more of the environment than it was started with.
    fn resume_parts(
        &self,
        plan: &crate::agent_resume::AgentResumePlan,
        terminal: &crate::terminal::TerminalState,
    ) -> Option<(Vec<String>, crate::agent_env::LaunchEnv)> {
        let kind = crate::detect::parse_agent_label(&plan.agent)?;
        let envs = crate::detect::agent_config_dir_envs(kind).unwrap_or(&[]);
        let assignments = match terminal.agent_slot.as_deref() {
            Some(slot) => {
                let prepared = crate::agent_env::prepare_slot(
                    crate::detect::agent_label(kind),
                    slot,
                    &self.state.slots_directory,
                )
                .ok()?;
                envs.iter()
                    .map(|name| ((*name).to_string(), prepared.dir.display().to_string()))
                    .collect()
            }
            None => Vec::new(),
        };
        let env = self
            .state
            .agent_env_policy
            .launch_env(envs, assignments, &[]);
        Some((plan.argv.clone(), env))
    }

    /// The line typed into the restored pane's fresh shell when the agent carries no
    /// isolation beyond a checkout: over the bridge of its structured driver when it
    /// ran through one, else the saved argv in the identity slot it was saved with.
    fn agent_resume_command(
        &self,
        plan: &crate::agent_resume::AgentResumePlan,
        terminal: &crate::terminal::TerminalState,
        driver: Option<&crate::terminal::DriverState>,
        driver_socket: Option<&std::path::Path>,
    ) -> Option<String> {
        let (argv, mut env) = self.resume_parts(plan, terminal)?;
        let shell_name = crate::pane::pane_shell(&self.state.default_shell);
        let Some((driver, socket)) = driver.zip(driver_socket) else {
            return crate::platform::interactive_shell_command(&argv, &shell_name, Some(&env));
        };
        // A pane that ran through a structured driver resumes over the bridge,
        // with a control socket of this server; the link thread starts once the
        // line is typed.
        let label = crate::detect::agent_label(driver.kind);
        env.assignments.extend([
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
        crate::platform::interactive_shell_command(
            &[
                std::env::current_exe().ok()?.display().to_string(),
                "driver".to_owned(),
                "run".to_owned(),
                "--kind".to_owned(),
                label.to_owned(),
                "--tier".to_owned(),
                driver.tier.as_str().to_owned(),
                "--resume".to_owned(),
                driver.session_id.clone()?,
            ],
            &shell_name,
            Some(&env),
        )
    }

    /// The resume line under the isolation saved with the agent. An agent saved at
    /// `agent-sandbox`, `container`, or `microvm` is resumed through the same wrapper,
    /// rebuilt from the saved inputs and checked against this host first; a level this
    /// host can no longer provide is refused, and the refusal comes back as the notice
    /// the plain shell prints instead of the agent. The repository's requirement
    /// applies to every restored agent: one saved at `none` or `worktree` in a
    /// repository marked untrusted since resumes at the level it requires now, or is
    /// refused as a fresh launch would be, never unwrapped.
    fn resume_launch(
        &self,
        plan: &crate::agent_resume::AgentResumePlan,
        terminal: &crate::terminal::TerminalState,
        pane_id: crate::layout::PaneId,
        driver: Option<&crate::terminal::DriverState>,
        driver_socket: Option<&std::path::Path>,
    ) -> Option<ResumeLaunch> {
        let saved = terminal
            .agent_isolation
            .clone()
            .unwrap_or(crate::api::schema::IsolationInfo {
                level: crate::api::schema::IsolationLevel::None,
                source: crate::api::schema::IsolationSource::Inherit,
                runtime: None,
                image: None,
                workdir: None,
                network: None,
                read_only: None,
            });
        let shell_name = crate::pane::pane_shell(&self.state.default_shell);
        let kind = crate::detect::parse_agent_label(&plan.agent)?;
        let cwd = terminal.cwd.clone();
        let args = plan.argv.iter().skip(1).cloned().collect::<Vec<_>>();
        let public_pane_id = self
            .find_pane(pane_id)
            .and_then(|(ws_idx, _)| self.public_pane_id(ws_idx, pane_id))?;
        let (argv, env) = self.resume_parts(plan, terminal)?;
        let refused = |refusal: crate::api::schema::IsolationRefusal| {
            let notice = format!(
                "orbix: isolation_restore_failed: {} {}. Start it again with: orbix agent start <name> --kind {} --isolation {}",
                refusal.reason,
                refusal.remedies.join("; "),
                crate::detect::agent_label(kind),
                refusal.level.as_str()
            );
            let notice: String = notice
                .chars()
                .map(|ch| if ch.is_control() { ' ' } else { ch })
                .take(600)
                .collect();
            let command = crate::platform::interactive_shell_command(
                &["echo".to_string(), notice],
                &shell_name,
                None,
            )?;
            Some(ResumeLaunch::Refused {
                notice: command,
                refusal,
            })
        };
        let isolation = match self.resolve_restored_isolation(&saved, kind, Some(&cwd), &args) {
            Ok(isolation) => isolation,
            Err(failure) => return refused(failure.refusal()),
        };
        let level = isolation.info.level;
        // A structured driver's bridge is the pane's program and speaks to this
        // server over its socket: it cannot run inside a container profile, so a
        // pane that must resume wrapped is refused like an unavailable level rather
        // than started unwrapped. Launches refuse the combination before it exists.
        if super::isolation::is_wrapped(level) && driver.is_some() {
            return refused(crate::api::schema::IsolationRefusal::new(
                level,
                "the agent ran through a structured driver, whose bridge cannot be wrapped in a container profile",
                &["start it again with --driver pty at this isolation level"],
            ));
        }
        // A worktree level the repository requires of a pane saved without one is
        // only honest in a linked checkout, as it is for a fresh launch.
        if level == crate::api::schema::IsolationLevel::Worktree
            && saved.level < crate::api::schema::IsolationLevel::Worktree
        {
            if let Err(refusal) =
                crate::isolation::check_pane_checkout(isolation.repository.as_ref())
            {
                return refused(refusal);
            }
        }
        if level <= crate::api::schema::IsolationLevel::Worktree && level == saved.level {
            // Nothing changed for the agent: the saved line, as it was.
            return Some(ResumeLaunch::Plain(self.agent_resume_command(
                plan,
                terminal,
                driver,
                driver_socket,
            )?));
        }
        let slot_dir = terminal.agent_slot.as_deref().and_then(|slot| {
            crate::agent_env::prepare_slot(
                crate::detect::agent_label(kind),
                slot,
                &self.state.slots_directory,
            )
            .ok()
            .map(|prepared| prepared.dir)
        });
        let launch = self.isolate_launch(
            &isolation,
            kind,
            argv,
            env,
            &[],
            &public_pane_id,
            slot_dir.as_deref(),
            &cwd,
            false,
        );
        let command = crate::platform::interactive_shell_command(
            &launch.argv,
            &shell_name,
            Some(&launch.env),
        )?;
        Some(ResumeLaunch::Isolated {
            command,
            isolation: isolation.info,
            container: launch.container,
        })
    }

    /// A saved isolation this host cannot provide: the agent is not started, its name
    /// answers to nothing, the pane keeps a one-line notice, and the refusal is journaled.
    fn refuse_isolated_resume(
        &mut self,
        pane_id: crate::layout::PaneId,
        terminal_id: &crate::terminal::TerminalId,
        plan: &crate::agent_resume::AgentResumePlan,
        refusal: &crate::api::schema::IsolationRefusal,
    ) {
        let public_pane_id = self
            .find_pane(pane_id)
            .and_then(|(ws_idx, _)| self.public_pane_id(ws_idx, pane_id));
        let mut name = None;
        if let Some(terminal) = self.state.terminals.get_mut(terminal_id) {
            name = terminal.agent_name.clone();
            terminal.clear_launch_isolation();
            terminal.clear_agent_name();
            terminal.pending_agent_resume_plan = None;
            terminal.restore_error = Some(format!(
                "isolation_restore_failed: the agent was saved at isolation {} and this host can no longer provide it: {}. Start it again with orbix agent start --isolation {}.",
                refusal.level.as_str(),
                refusal.reason,
                refusal.level.as_str()
            ));
            terminal.revision = terminal.revision.saturating_add(1);
        }
        tracing::warn!(
            pane = pane_id.raw(),
            terminal = %terminal_id,
            agent = %plan.agent,
            level = refusal.level.as_str(),
            reason = %refusal.reason,
            "restored agent not resumed: its saved isolation is unavailable"
        );
        self.security.audit().append(
            crate::security::audit::Actor::User,
            RESTORE_FAILED_EVENT,
            serde_json::json!({
                "pane_id": public_pane_id,
                "agent": plan.agent,
                "name": name,
                "level": refusal.level,
                "reason": refusal.reason,
                "remedies": refusal.remedies,
            }),
            crate::security::audit::Outcome::Error,
            Some(RESTORE_FAILED_EVENT),
        );
    }
}

/// The journal method and error code of a refused restore.
pub(crate) const RESTORE_FAILED_EVENT: &str = "isolation_restore_failed";

/// What a restored agent's resume becomes under the isolation it was saved with.
enum ResumeLaunch {
    Plain(String),
    Isolated {
        command: String,
        isolation: crate::api::schema::IsolationInfo,
        container: Option<crate::isolation::container::ContainerHandle>,
    },
    Refused {
        /// The one-line notice typed into the plain shell in place of the agent.
        notice: String,
        refusal: crate::api::schema::IsolationRefusal,
    },
}

fn derived_pending_agent_resume_pane_infos(
    tab: &crate::workspace::Tab,
    terminal_area: Rect,
    pane_borders: crate::config::PaneBordersConfig,
    pane_gaps: bool,
    pane_outer_borders: bool,
) -> Vec<crate::layout::PaneInfo> {
    crate::ui::apply_pane_chrome(
        tab.layout.panes(terminal_area),
        pane_borders,
        pane_gaps,
        pane_outer_borders,
    )
    .into_iter()
    .map(|mut info| {
        let pane_inner = crate::ui::pane_inner_rect(info.rect, info.borders);
        info.inner_rect = stable_terminal_inner_rect(pane_inner);
        info
    })
    .collect()
}

fn stable_terminal_inner_rect(pane_inner: Rect) -> Rect {
    if pane_inner.width <= 4 {
        return pane_inner;
    }

    Rect::new(
        pane_inner.x,
        pane_inner.y,
        pane_inner.width.saturating_sub(1),
        pane_inner.height,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn test_app() -> App {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        )
    }

    #[tokio::test]
    async fn pending_agent_resume_spacing_survives_events_and_failed_restores() {
        for delay_ms in [100, 250, 0] {
            let config: crate::config::Config = toml::from_str(&format!(
                "[session]\nstartup_per_agent_delay_ms = {delay_ms}"
            ))
            .unwrap();
            let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
            let mut app = App::new(
                &config,
                crate::app::AppPolicy::TEST,
                None,
                api_rx,
                crate::api::EventHub::default(),
            );
            app.state.workspaces = (0..4)
                .map(|_| crate::workspace::Workspace::test_new("restore"))
                .collect();
            app.state.active = Some(0);
            app.state.view.terminal_area = Rect::new(0, 0, 100, 30);
            app.state.ensure_test_terminals();
            let missing = std::env::current_dir()
                .unwrap()
                .join("__missing_resume_cwd__");
            assert!(!missing.exists());
            for terminal in app.state.terminals.values_mut() {
                terminal.cwd = missing.clone();
                terminal.pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
                    agent: "codex".into(),
                    argv: vec!["codex".into()],
                    dedupe_key: terminal.id.to_string(),
                });
            }
            let now = Instant::now();
            app.sync_pending_agent_resume_deadline(now);
            assert!(!app.start_pending_agent_resumes(now, false));
            assert!(app.start_pending_agent_resumes(now, true));
            if delay_ms != 0 {
                let next = now + std::time::Duration::from_millis(delay_ms);
                assert_eq!(
                    app.state
                        .terminals
                        .values()
                        .filter(|t| t.restore_error.is_some())
                        .count(),
                    1
                );
                // Geometry changes clear the wakeup, but must preserve the launch gap.
                app.pending_agent_resume_deadline = None;
                app.sync_pending_agent_resume_deadline(now);
                assert_eq!(app.pending_agent_resume_deadline, Some(next));
                assert!(!app
                    .start_pending_agent_resumes(next - std::time::Duration::from_millis(1), true));
                // A late wakeup must not release every overdue agent in a burst.
                for processed in 2..=4 {
                    let late = now + std::time::Duration::from_secs(processed * 10);
                    assert!(app.start_pending_agent_resumes(late, true));
                    assert_eq!(
                        app.state
                            .terminals
                            .values()
                            .filter(|t| t.restore_error.is_some())
                            .count(),
                        processed as usize
                    );
                }
            }
            assert!(!app.has_pending_agent_resumes());
            assert!(app.pending_agent_resume_deadline.is_none());
            assert!(app.next_agent_resume_at.is_none());
            assert_eq!(
                app.state
                    .terminals
                    .values()
                    .filter(|t| t.restore_error.is_some())
                    .count(),
                4
            );
        }
    }

    #[cfg(unix)]
    fn long_running_test_argv() -> Vec<String> {
        vec!["/bin/sh".into(), "-c".into(), "sleep 5".into()]
    }

    #[cfg(unix)]
    fn marker_resume_test_argv() -> Vec<String> {
        vec![
            "/bin/sh".into(),
            "-c".into(),
            "printf '%s' 'restored agent: shell quoted | marker'; sleep 5".into(),
        ]
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn failed_deferred_restore_keeps_session_reference_without_retrying_elsewhere() {
        for missing_shell in [false, true] {
            let mut app = test_app();
            let workspace = crate::workspace::Workspace::test_new("unavailable");
            let pane_id = workspace.tabs[0].root_pane;
            let terminal_id = workspace.terminal_id(pane_id).unwrap().clone();
            app.state.workspaces = vec![workspace];
            app.state.active = Some(0);
            app.state.ensure_test_terminals();
            if missing_shell {
                app.state.default_shell = "__orbix_missing_resume_shell__".into();
            }
            let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
            if !missing_shell {
                terminal.cwd = std::env::current_dir()
                    .unwrap()
                    .join("__orbix_missing_resume_cwd__");
                assert!(!terminal.cwd.exists());
            }
            let session = crate::agent_resume::PersistedAgentSession {
                source: "orbix:codex".into(),
                agent: "codex".into(),
                session_ref: crate::agent_resume::AgentSessionRef::id("resume-test").unwrap(),
            };
            terminal.persisted_agent_session = Some(session.clone());
            terminal.pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
                agent: "codex".into(),
                argv: long_running_test_argv(),
                dedupe_key: "resume-test".into(),
            });
            app.start_pending_agent_resume_for_terminal(&terminal_id, 24, 80, true);
            assert!(app.terminal_runtimes.get(&terminal_id).is_none());
            let terminal = &app.state.terminals[&terminal_id];
            assert!(terminal.pending_agent_resume_plan.is_none());
            assert_eq!(terminal.persisted_agent_session.as_ref(), Some(&session));
            assert!(terminal.restore_error.is_some());
            assert!(!app.has_pending_agent_resumes());
            assert!(!app.start_pending_agent_resume_for_terminal(&terminal_id, 24, 80, true));
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_agent_resume_waits_for_host_theme_before_launch() {
        let mut app = test_app();
        let workspace = crate::workspace::Workspace::test_new("restored");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        let pane_infos = workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.view.pane_infos = pane_infos;
        let terminal = app
            .state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal should exist");
        terminal.pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: marker_resume_test_argv(),
            dedupe_key: "orbix:codex\0codex\0Id\0codex-session".into(),
        });

        assert!(!app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.terminal_runtimes.get(&terminal_id).is_none());

        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };

        assert!(app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.terminal_runtimes.get(&terminal_id).is_some());
        let terminal = app
            .state
            .terminals
            .get(&terminal_id)
            .expect("terminal should survive launch");
        assert!(terminal.pending_agent_resume_plan.is_none());
        assert!(!terminal.respawn_shell_on_exit);

        let runtime = app
            .terminal_runtimes
            .get(&terminal_id)
            .expect("pending resume should leave a shell runtime");
        let marker = "restored agent: shell quoted | marker";
        for _ in 0..20 {
            if runtime
                .snapshot_history()
                .is_some_and(|text| text.contains(marker))
            {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        assert!(
            runtime
                .snapshot_history()
                .expect("runtime should expose terminal history")
                .contains(marker),
            "deferred restore should inject the resume argv into the restored shell"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_agent_resume_can_launch_after_theme_wait_expires() {
        let mut app = test_app();
        let workspace = crate::workspace::Workspace::test_new("restored");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        app.state.view.pane_infos = workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: long_running_test_argv(),
            dedupe_key: "orbix:codex\0codex\0Id\0codex-session".into(),
        });

        app.sync_pending_agent_resume_deadline(std::time::Instant::now());
        assert!(!app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.start_pending_agent_resumes(Instant::now(), true));
        assert!(app.terminal_runtimes.get(&terminal_id).is_some());

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn pending_agent_resume_launches_hidden_panes_with_current_terminal_area() {
        let mut app = test_app();
        let active_workspace = crate::workspace::Workspace::test_new("active");
        let active_pane = active_workspace.tabs[0].root_pane;
        let active_terminal = active_workspace.terminal_id(active_pane).cloned().unwrap();
        let hidden_workspace = crate::workspace::Workspace::test_new("hidden");
        let hidden_pane = hidden_workspace.tabs[0].root_pane;
        let hidden_terminal = hidden_workspace.terminal_id(hidden_pane).cloned().unwrap();
        app.state.view.pane_infos = active_workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.workspaces = vec![active_workspace, hidden_workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        for terminal_id in [&active_terminal, &hidden_terminal] {
            app.state
                .terminals
                .get_mut(terminal_id)
                .expect("test terminal should exist")
                .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
                agent: "codex".into(),
                argv: long_running_test_argv(),
                dedupe_key: format!("orbix:codex\0codex\0Id\0{terminal_id}"),
            });
        }
        app.pending_agent_resume_deadline =
            Some(std::time::Instant::now() - std::time::Duration::from_millis(1));

        let now = Instant::now();
        assert!(app.start_pending_agent_resumes(now, false));
        assert!(app.terminal_runtimes.get(&active_terminal).is_some());
        assert!(app.terminal_runtimes.get(&hidden_terminal).is_none());
        assert!(!app.start_pending_agent_resumes(now, true));
        assert!(
            app.start_pending_agent_resumes(now + std::time::Duration::from_millis(100), false,)
        );
        assert!(app.terminal_runtimes.get(&hidden_terminal).is_some());
        assert!(
            app.pending_agent_resume_deadline.is_none(),
            "launched pending resumes should clear the wakeup deadline"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn pending_agent_resume_launches_inactive_tab_panes_with_current_terminal_area() {
        let mut app = test_app();
        let mut workspace = crate::workspace::Workspace::test_new("tabs");
        let active_pane = workspace.tabs[0].root_pane;
        let inactive_tab = workspace.test_add_tab(Some("agents"));
        let inactive_pane = workspace.tabs[inactive_tab].root_pane;
        let inactive_terminal = workspace.tabs[inactive_tab]
            .terminal_id(inactive_pane)
            .cloned()
            .unwrap();
        app.state.view.pane_infos = workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        assert!(app
            .state
            .workspaces
            .first()
            .and_then(|ws| ws.tabs[0].terminal_id(active_pane))
            .is_some());
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        app.state
            .terminals
            .get_mut(&inactive_terminal)
            .expect("inactive tab terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: long_running_test_argv(),
            dedupe_key: "orbix:codex\0codex\0Id\0inactive-tab-session".into(),
        });

        assert!(app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.terminal_runtimes.get(&inactive_terminal).is_some());
        assert!(
            app.state
                .terminals
                .get(&inactive_terminal)
                .expect("inactive tab terminal should still exist")
                .pending_agent_resume_plan
                .is_none(),
            "inactive tab restored panes should not wait for tab focus"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn pending_agent_resume_launches_zoom_hidden_active_tab_panes() {
        let mut app = test_app();
        let mut workspace = crate::workspace::Workspace::test_new("zoomed");
        let hidden_pane = workspace.tabs[0].root_pane;
        let visible_pane = workspace.test_split(ratatui::layout::Direction::Horizontal);
        workspace.tabs[0].zoomed = true;
        let hidden_terminal = workspace.terminal_id(hidden_pane).cloned().unwrap();
        app.state.view.pane_infos = vec![crate::layout::PaneInfo {
            id: visible_pane,
            rect: ratatui::layout::Rect::new(0, 0, 100, 30),
            inner_rect: ratatui::layout::Rect::new(1, 1, 98, 28),
            scrollbar_rect: None,
            borders: ratatui::widgets::Borders::ALL,
            is_focused: true,
        }];
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        app.state
            .terminals
            .get_mut(&hidden_terminal)
            .expect("hidden zoom pane terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: long_running_test_argv(),
            dedupe_key: "orbix:codex\0codex\0Id\0zoom-hidden-session".into(),
        });

        assert!(app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.terminal_runtimes.get(&hidden_terminal).is_some());
        assert!(
            app.state
                .terminals
                .get(&hidden_terminal)
                .expect("hidden zoom pane terminal should still exist")
                .pending_agent_resume_plan
                .is_none(),
            "zoom-hidden restored panes should not wait for pane focus"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(not(windows))]
    #[tokio::test]
    async fn pending_agent_resume_uses_current_terminal_area_for_background_panes() {
        let mut app = test_app();
        let previous_workspace = crate::workspace::Workspace::test_new("previous");
        let previous_pane = previous_workspace.tabs[0].root_pane;
        let previous_terminal = previous_workspace
            .terminal_id(previous_pane)
            .cloned()
            .unwrap();
        let current_workspace = crate::workspace::Workspace::test_new("current");
        app.state.view.pane_infos = previous_workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 80, 24);
        app.state.workspaces = vec![previous_workspace, current_workspace];
        app.state.active = Some(1);
        app.state.ensure_test_terminals();
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        app.state
            .terminals
            .get_mut(&previous_terminal)
            .expect("test terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: long_running_test_argv(),
            dedupe_key: "orbix:codex\0codex\0Id\0codex-session".into(),
        });

        app.sync_pending_agent_resume_deadline(std::time::Instant::now());
        assert!(app.pending_agent_resume_deadline.is_some());
        assert!(app.start_pending_agent_resumes(Instant::now(), false));
        assert!(app.terminal_runtimes.get(&previous_terminal).is_some());
        assert!(
            app.state
                .terminals
                .get(&previous_terminal)
                .expect("previous terminal should still exist")
                .pending_agent_resume_plan
                .is_none(),
            "background restored panes should not wait for focus once terminal area is known"
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn pending_agent_resume_launches_with_inner_rect_size() {
        let mut app = test_app();
        let mut workspace = crate::workspace::Workspace::test_new("split");
        let pane_id = workspace.test_split(ratatui::layout::Direction::Horizontal);
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        app.state.view.pane_infos = vec![crate::layout::PaneInfo {
            id: pane_id,
            rect: ratatui::layout::Rect::new(0, 0, 100, 30),
            inner_rect: ratatui::layout::Rect::new(1, 1, 98, 28),
            scrollbar_rect: None,
            borders: ratatui::widgets::Borders::ALL,
            is_focused: true,
        }];
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        app.state
            .terminals
            .get_mut(&terminal_id)
            .expect("test terminal should exist")
            .pending_agent_resume_plan = Some(crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: long_running_test_argv(),
            dedupe_key: "orbix:codex\0codex\0Id\0codex-session".into(),
        });

        assert!(app.start_pending_agent_resumes(Instant::now(), false));
        assert_eq!(
            app.terminal_runtimes
                .get(&terminal_id)
                .expect("pending resume should launch")
                .current_size(),
            (28, 98)
        );

        for (_, runtime) in app.terminal_runtimes.drain() {
            runtime.shutdown();
        }
    }

    #[cfg(unix)]
    /// A private state directory for one test's journal; removed when the test ends.
    struct StateDir(std::path::PathBuf);

    #[cfg(unix)]
    impl Drop for StateDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn private_state_dir(tag: &str) -> StateDir {
        let dir = std::env::temp_dir().join(format!(
            "orbix-resume-isolation-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        StateDir(dir)
    }

    #[cfg(unix)]
    fn saved_isolation(
        level: crate::api::schema::IsolationLevel,
        runtime: Option<&str>,
    ) -> crate::api::schema::IsolationInfo {
        crate::api::schema::IsolationInfo {
            level,
            source: crate::api::schema::IsolationSource::Explicit,
            runtime: runtime.map(str::to_string),
            image: runtime.map(|_| "orbix-agent:test".to_string()),
            workdir: None,
            network: Some(crate::api::schema::IsolationNetwork::None),
            read_only: Some(false),
        }
    }

    #[cfg(unix)]
    fn codex_resume_plan() -> crate::agent_resume::AgentResumePlan {
        crate::agent_resume::AgentResumePlan {
            agent: "codex".into(),
            argv: vec!["codex".into(), "resume".into(), "sess-1".into()],
            dedupe_key: "codex\0sess-1".into(),
        }
    }

    /// A restored, named `codex` worker saved at `saved`, with a resume plan pending.
    #[cfg(unix)]
    fn app_with_isolated_restore(
        saved: crate::api::schema::IsolationInfo,
        state_dir: &std::path::Path,
    ) -> (App, crate::layout::PaneId, crate::terminal::TerminalId) {
        let (_api_tx, api_rx) = tokio::sync::mpsc::unbounded_channel();
        let mut app = App::new(
            &crate::config::Config::default(),
            crate::app::AppPolicy::TEST,
            None,
            api_rx,
            crate::api::EventHub::default(),
        );
        app.security = crate::security::Security::open(state_dir.to_path_buf());
        let workspace = crate::workspace::Workspace::test_new("restored");
        let pane_id = workspace.tabs[0].root_pane;
        let terminal_id = workspace.terminal_id(pane_id).cloned().unwrap();
        let pane_infos = workspace.tabs[0]
            .layout
            .panes(ratatui::layout::Rect::new(0, 0, 100, 30));
        app.state.workspaces = vec![workspace];
        app.state.active = Some(0);
        app.state.ensure_test_terminals();
        app.state.view.terminal_area = ratatui::layout::Rect::new(0, 0, 100, 30);
        app.state.view.pane_infos = pane_infos;
        app.state.host_terminal_theme = crate::terminal_theme::TerminalTheme {
            foreground: Some(crate::terminal_theme::RgbColor {
                r: 220,
                g: 220,
                b: 220,
            }),
            background: Some(crate::terminal_theme::RgbColor {
                r: 20,
                g: 20,
                b: 20,
            }),
            ..Default::default()
        };
        let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.cwd = std::env::temp_dir();
        terminal.restore_managed_agent("worker".into(), crate::detect::Agent::Codex);
        terminal.restore_agent_isolation(Some(saved));
        terminal.pending_agent_resume_plan = Some(codex_resume_plan());
        (app, pane_id, terminal_id)
    }

    #[cfg(unix)]
    #[test]
    fn resume_rewraps_a_container_isolated_agent_from_its_saved_inputs() {
        let state = private_state_dir("rewrap");
        let saved = saved_isolation(crate::api::schema::IsolationLevel::Microvm, Some("sh"));
        let (app, pane_id, terminal_id) = app_with_isolated_restore(saved, &state.0);
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        let ResumeLaunch::Isolated {
            command,
            isolation,
            container,
        } = app
            .resume_launch(&codex_resume_plan(), terminal, pane_id, None, None)
            .expect("a resume line")
        else {
            panic!("a microvm-isolated agent resumes through its wrapper");
        };
        let public_pane_id = app.public_pane_id(0, pane_id).unwrap();
        assert_eq!(isolation.level, crate::api::schema::IsolationLevel::Microvm);
        assert_eq!(isolation.runtime.as_deref(), Some("sh"));
        assert!(
            command.contains(&format!(
                "\"sh\" \"run\" \"--rm\" \"-it\" \"--label\" \"dev.orbix.isolation={public_pane_id}\" \"--label\" \"dev.orbix.session="
            )),
            "pane {public_pane_id}: {command}"
        );
        assert!(
            command.contains("\"--label\" \"dev.orbix.launch=")
                && command.ends_with(
                    "\"-w\" \"/work\" \"--network\" \"none\" \"orbix-agent:test\" \"codex\" \"resume\" \"sess-1\"'"
                ),
            "{command}"
        );
        let container = container.expect("the pane owns the restored container");
        assert_eq!(container.launcher, ["sh"]);
        assert_eq!(container.pane_id, public_pane_id);
        assert!(!container.launch.is_empty());
        // The saved network and read-only flags survive the rebuild.
        let mut read_only =
            saved_isolation(crate::api::schema::IsolationLevel::Microvm, Some("sh"));
        read_only.read_only = Some(true);
        read_only.network = Some(crate::api::schema::IsolationNetwork::Default);
        read_only.workdir = Some(std::env::temp_dir().display().to_string());
        let (app, pane_id, terminal_id) = app_with_isolated_restore(read_only, &state.0);
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        let ResumeLaunch::Isolated { command, .. } = app
            .resume_launch(&codex_resume_plan(), terminal, pane_id, None, None)
            .expect("a resume line")
        else {
            panic!("still wrapped");
        };
        assert!(
            command.contains(&format!(
                "\"-v\" \"{}:/work:ro\"",
                std::env::temp_dir().display()
            )),
            "{command}"
        );
        assert!(!command.contains("\"--network\""), "{command}");
    }

    #[cfg(unix)]
    #[test]
    fn resume_reapplies_the_vendor_sandbox_flags() {
        let state = private_state_dir("sandbox");
        let saved = saved_isolation(crate::api::schema::IsolationLevel::AgentSandbox, None);
        let (app, pane_id, terminal_id) = app_with_isolated_restore(saved, &state.0);
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        let ResumeLaunch::Isolated {
            command,
            isolation,
            container,
        } = app
            .resume_launch(&codex_resume_plan(), terminal, pane_id, None, None)
            .expect("a resume line")
        else {
            panic!("a sandboxed agent resumes with its sandbox flags");
        };
        assert_eq!(
            isolation.level,
            crate::api::schema::IsolationLevel::AgentSandbox
        );
        assert!(container.is_none());
        assert!(
            command.ends_with(
                "\"codex\" \"--sandbox\" \"workspace-write\" \"--ask-for-approval\" \"never\" \"resume\" \"sess-1\"'"
            ),
            "{command}"
        );
    }

    /// The repository's requirement applies to a restore as it does to a launch: an
    /// agent saved at `none` in a repository marked untrusted since resumes at the
    /// level it requires now, is refused when this host cannot provide it, and is
    /// resumed as saved once the repository is trusted again.
    #[cfg(unix)]
    #[test]
    fn resume_applies_the_repository_requirement_to_an_agent_saved_without_isolation() {
        use crate::api::schema::IsolationLevel;
        use crate::config::UntrustedProfile;
        let state = private_state_dir("requirement");
        let repo = state.0.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        let init = std::process::Command::new("git")
            .args(["init", "--quiet"])
            .current_dir(&repo)
            .status()
            .unwrap();
        assert!(init.success(), "git init in {}", repo.display());
        let saved = saved_isolation(IsolationLevel::None, None);
        let (mut app, pane_id, terminal_id) = app_with_isolated_restore(saved, &state.0);
        app.state.terminals.get_mut(&terminal_id).unwrap().cwd = repo.clone();
        let repository = crate::isolation::trust::repository_at(&repo).expect("a repository");
        app.security.trust().mark(&repository, true).unwrap();

        // The requirement is the vendor's sandbox, which codex needs nothing to run.
        app.state.isolation.untrusted_profile = UntrustedProfile::AgentSandbox;
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        let ResumeLaunch::Isolated {
            command,
            isolation,
            container,
        } = app
            .resume_launch(&codex_resume_plan(), terminal, pane_id, None, None)
            .expect("a resume line")
        else {
            panic!("an agent saved at none resumes at the requirement");
        };
        assert_eq!(isolation.level, IsolationLevel::AgentSandbox);
        assert!(container.is_none());
        assert!(
            command.ends_with(
                "\"codex\" \"--sandbox\" \"workspace-write\" \"--ask-for-approval\" \"never\" \"resume\" \"sess-1\"'"
            ),
            "{command}"
        );

        // A requirement this host cannot provide is a refusal, never a plain line.
        app.state.isolation.untrusted_profile = UntrustedProfile::Container;
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        let ResumeLaunch::Refused { notice, refusal } = app
            .resume_launch(&codex_resume_plan(), terminal, pane_id, None, None)
            .expect("a resume line")
        else {
            panic!("an unavailable requirement refuses the restore");
        };
        assert_eq!(refusal.level, IsolationLevel::Container);
        assert!(
            refusal.reason.contains("no [isolation.container] image"),
            "{}",
            refusal.reason
        );
        assert!(notice.contains("isolation_restore_failed"), "{notice}");

        // Trusted again, the agent resumes exactly as it was saved.
        app.security.trust().mark(&repository, false).unwrap();
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        assert!(matches!(
            app.resume_launch(&codex_resume_plan(), terminal, pane_id, None, None),
            Some(ResumeLaunch::Plain(command)) if command.ends_with("\"codex\" \"resume\" \"sess-1\"'")
        ));
    }

    #[cfg(unix)]
    #[test]
    fn resume_without_isolation_is_the_plain_line() {
        let state = private_state_dir("plain");
        let saved = saved_isolation(crate::api::schema::IsolationLevel::Worktree, None);
        let (app, pane_id, terminal_id) = app_with_isolated_restore(saved, &state.0);
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        assert!(matches!(
            app.resume_launch(&codex_resume_plan(), terminal, pane_id, None, None),
            Some(ResumeLaunch::Plain(command)) if command.ends_with("\"codex\" \"resume\" \"sess-1\"'")
        ));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_refuses_to_resume_unwrapped_when_the_saved_level_is_unavailable() {
        let state = private_state_dir("refused");
        let saved = saved_isolation(
            crate::api::schema::IsolationLevel::Microvm,
            Some("orbix-missing-microvm-launcher"),
        );
        let (mut app, _pane_id, terminal_id) = app_with_isolated_restore(saved, &state.0);
        assert!(app.start_pending_agent_resumes(Instant::now(), true));
        assert!(
            app.terminal_runtimes.get(&terminal_id).is_some(),
            "the pane still comes up, as a plain shell"
        );
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        // The agent's name answers to nothing and nothing claims an isolation it lacks.
        assert!(terminal.agent_name.is_none());
        assert!(terminal.managed_agent_kind().is_none());
        assert!(terminal.agent_isolation.is_none());
        assert!(terminal.isolation_container.is_none());
        assert!(terminal.pending_agent_resume_plan.is_none());
        assert!(!terminal.respawn_shell_on_exit);
        let notice = terminal.restore_error.clone().expect("a one-line notice");
        assert!(notice.starts_with("isolation_restore_failed: "), "{notice}");
        assert!(notice.contains("microvm"), "{notice}");
        assert!(
            notice.contains("orbix-missing-microvm-launcher is not on PATH"),
            "{notice}"
        );
        assert!(app.terminal_runtimes.get(&terminal_id).is_some());
        // The refusal is journaled before the shell prints the notice.
        let journal = std::fs::read_to_string(state.0.join("audit.jsonl")).unwrap();
        let line = journal
            .lines()
            .find(|line| line.contains(RESTORE_FAILED_EVENT))
            .expect("journaled refusal");
        assert!(line.contains("\"outcome\":\"error\""), "{line}");
        assert!(
            line.contains("\"error\":\"isolation_restore_failed\""),
            "{line}"
        );
        assert!(line.contains("\"name\":\"worker\""), "{line}");
        assert!(
            line.contains("orbix-missing-microvm-launcher is not on PATH"),
            "{line}"
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn restore_types_the_rewrapped_resume_and_records_the_container() {
        let state = private_state_dir("typed");
        let saved = saved_isolation(crate::api::schema::IsolationLevel::Microvm, Some("sh"));
        let (mut app, pane_id, terminal_id) = app_with_isolated_restore(saved, &state.0);
        let public_pane_id = app.public_pane_id(0, pane_id).unwrap();
        assert!(app.start_pending_agent_resumes(Instant::now(), true));
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        assert_eq!(
            terminal.agent_isolation.as_ref().map(|info| info.level),
            Some(crate::api::schema::IsolationLevel::Microvm),
            "the resumed agent keeps its saved isolation"
        );
        assert_eq!(terminal.agent_name.as_deref(), Some("worker"));
        assert!(terminal.restore_error.is_none());
        let container = terminal
            .isolation_container
            .as_ref()
            .expect("the restored pane owns the rebuilt container");
        assert_eq!(container.launcher, ["sh"]);
        assert_eq!(container.pane_id, public_pane_id);
        assert!(terminal.pending_agent_resume_plan.is_none());
    }

    #[cfg(unix)]
    fn app_with_restored_slot(
        shell: &str,
        slot: Option<&str>,
    ) -> (App, crate::terminal::TerminalId) {
        let mut app = test_app();
        app.state.default_shell = shell.to_string();
        app.state.slots_directory = std::env::temp_dir().join(format!(
            "orbix-wt-test-resume-slots-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        app.state.workspaces = vec![crate::workspace::Workspace::test_new("resume")];
        app.state.ensure_test_terminals();
        let root = app.state.workspaces[0].tabs[0].root_pane;
        let terminal_id = app.state.workspaces[0].tabs[0].panes[&root]
            .attached_terminal_id
            .clone();
        let terminal = app.state.terminals.get_mut(&terminal_id).unwrap();
        terminal.restore_managed_agent("worker".into(), crate::detect::Agent::Claude);
        terminal.restore_agent_slot(slot.map(str::to_string));
        (app, terminal_id)
    }

    /// Removes the test's private slot directory when the test ends.
    #[cfg(unix)]
    struct Slots(std::path::PathBuf);

    #[cfg(unix)]
    impl Drop for Slots {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    #[cfg(unix)]
    fn resume_plan() -> crate::agent_resume::AgentResumePlan {
        crate::agent_resume::AgentResumePlan {
            agent: "claude".into(),
            argv: vec!["claude".into(), "--resume".into(), "session 1".into()],
            dedupe_key: "claude".into(),
        }
    }

    #[cfg(unix)]
    #[test]
    fn resumed_agents_launch_through_the_allow_list_in_their_saved_slot() {
        let (app, terminal_id) = app_with_restored_slot("/bin/bash", Some("work"));
        let _slots = Slots(app.state.slots_directory.clone());
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        let command = app
            .agent_resume_command(&resume_plan(), terminal, None, None)
            .unwrap();
        let slot_dir = crate::worktree::canonical_or_original(
            &app.state.slots_directory.join("claude").join("work"),
        );
        assert!(
            command.starts_with("sh -c 'IFS=$(printf \"\\nX\"); "),
            "{command}"
        );
        assert!(
            command.ends_with(&format!(
                "\"CLAUDE_CONFIG_DIR={}\" \"claude\" \"--resume\" \"session 1\"'",
                slot_dir.display()
            )),
            "{command}"
        );
        assert!(command.contains("${HOME+\"HOME=$HOME\"}"), "{command}");

        let (app, terminal_id) = app_with_restored_slot("/bin/bash", None);
        let _slots = Slots(app.state.slots_directory.clone());
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        let command = app
            .agent_resume_command(&resume_plan(), terminal, None, None)
            .unwrap();
        assert!(
            command.contains("${CLAUDE_CONFIG_DIR+\"CLAUDE_CONFIG_DIR=$CLAUDE_CONFIG_DIR\"}")
                && !command.contains("/claude/work"),
            "without a saved slot only the shell's own home variable applies: {command}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resumed_agents_in_powershell_panes_get_the_powershell_launch_line() {
        let (app, terminal_id) = app_with_restored_slot("pwsh", Some("work"));
        let _slots = Slots(app.state.slots_directory.clone());
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        let command = app
            .agent_resume_command(&resume_plan(), terminal, None, None)
            .unwrap();
        assert!(command.starts_with("$orbix_keep = @("), "{command}");
        assert!(command.contains("$env:CLAUDE_CONFIG_DIR = "), "{command}");
        assert!(
            command.ends_with(
                "try { claude '--resume' 'session 1' } finally { $orbix_removed.GetEnumerator() | ForEach-Object { [Environment]::SetEnvironmentVariable($_.Name, $_.Value) }; }"
            ),
            "{command}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn resumed_agents_inherit_the_full_environment_when_stripping_is_off() {
        let (mut app, terminal_id) = app_with_restored_slot("/bin/zsh", Some("work"));
        let _slots = Slots(app.state.slots_directory.clone());
        app.state.agent_env_policy =
            crate::agent_env::EnvPolicy::new(false, &[], &std::collections::BTreeMap::new());
        let terminal = app.state.terminals.get(&terminal_id).unwrap();
        let command = app
            .agent_resume_command(&resume_plan(), terminal, None, None)
            .unwrap();
        let slot_dir = crate::worktree::canonical_or_original(
            &app.state.slots_directory.join("claude").join("work"),
        );
        assert_eq!(
            command,
            format!(
                "env CLAUDE_CONFIG_DIR={} claude --resume 'session 1'",
                slot_dir.display()
            )
        );
    }
}
