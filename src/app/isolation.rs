//! App-side isolation: resolving a launch's level against repository trust and host
//! capabilities, wrapping the launch line for a sandbox or a container, and removing
//! containers with their panes. Everything here is launch policy typed into a pane's
//! shell inside the OS-user boundary; none of it is a sandbox of Orbix's own.

use std::path::{Path, PathBuf};

use super::App;
use crate::agent_env::LaunchEnv;
use crate::api::schema::{
    IsolationInfo, IsolationLevel, IsolationNetwork, IsolationRefusal, IsolationRequest,
};
use crate::config::IsolationConfig;
use crate::detect::Agent;
use crate::isolation::container::{self, ContainerHandle};
use crate::isolation::{trust, HostCapabilities};
use crate::security::audit::{Actor, Outcome};
use crate::security::Security;

/// The journal method of every container removal.
pub(crate) const CONTAINER_REMOVED_EVENT: &str = "isolation.container_removed";

/// Why a launch was refused before anything was created.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IsolationFailure {
    /// The repository is untrusted and the caller asked for less than it requires.
    Required(IsolationRefusal),
    /// The host cannot provide the level.
    Unavailable(IsolationRefusal),
    /// An agent argument switches off the sandbox `agent-sandbox` switched on.
    SandboxConflict(String),
}

impl IsolationFailure {
    pub(crate) fn refusal(self) -> IsolationRefusal {
        match self {
            Self::Required(refusal) | Self::Unavailable(refusal) => refusal,
            Self::SandboxConflict(arg) => IsolationRefusal::new(
                IsolationLevel::AgentSandbox,
                format!(
                    "agent argument {arg} switches off the sandbox --isolation agent-sandbox requires"
                ),
                &[
                    "drop the argument, or choose --isolation none and pass the vendor's own flags",
                ],
            ),
        }
    }

    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Required(_) => "isolation_required",
            Self::Unavailable(_) => "isolation_unavailable",
            Self::SandboxConflict(_) => "invalid_agent_argument",
        }
    }
}

/// The level an agent runs at once `inherit` is resolved and the host has been checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ResolvedIsolation {
    pub info: IsolationInfo,
    /// The repository around the pane, when there is one; its worktree root is what a
    /// container mounts.
    pub repository: Option<trust::Repository>,
}

/// What a launch line becomes under its isolation level.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct IsolatedLaunch {
    /// The words typed after the environment, the wrapper included.
    pub argv: Vec<String>,
    pub env: LaunchEnv,
    /// The container to remove when the pane is gone, for `container` and `microvm`.
    pub container: Option<ContainerHandle>,
}

/// Whether a level wraps the launch in a runtime (`container` and `microvm`).
pub(crate) fn is_wrapped(level: IsolationLevel) -> bool {
    matches!(level, IsolationLevel::Container | IsolationLevel::Microvm)
}

impl App {
    /// The directory a pane's shell is in, which decides the repository around it.
    pub(super) fn pane_cwd(
        &self,
        ws_idx: usize,
        pane_id: crate::layout::PaneId,
    ) -> Option<PathBuf> {
        let ws = self.state.workspaces.get(ws_idx)?;
        let tab = ws.tabs.get(ws.find_tab_index_for_pane(pane_id)?)?;
        tab.cwd_for_pane(pane_id, &self.state.terminals, &self.terminal_runtimes)
    }

    /// Resolves `request` against the repository around `cwd` and checks that this host
    /// provides the level. Nothing is created here; a refusal is final and names the
    /// remedies, since Orbix never runs an agent at a lower level than asked.
    pub(super) fn resolve_isolation(
        &self,
        kind: Agent,
        request: IsolationRequest,
        cwd: Option<&Path>,
        args: &[String],
    ) -> Result<ResolvedIsolation, IsolationFailure> {
        let config = &self.state.isolation;
        let repository = cwd.and_then(trust::repository_at);
        let (level, source) = crate::isolation::resolve_level(
            request,
            repository.as_ref(),
            config,
            self.security.trust(),
        )
        .map_err(IsolationFailure::Required)?;
        if level == IsolationLevel::Worktree {
            crate::isolation::check_pane_checkout(repository.as_ref())
                .map_err(IsolationFailure::Unavailable)?;
        }
        if level == IsolationLevel::AgentSandbox {
            if let Some(arg) = args
                .iter()
                .find(|arg| crate::isolation::sandbox_conflicting_arg(kind, arg))
            {
                return Err(IsolationFailure::SandboxConflict(arg.clone()));
            }
        }
        if level > IsolationLevel::Worktree {
            let host = HostCapabilities::probed(config, is_wrapped(level));
            crate::isolation::check_level(level, kind, config, &host)
                .map_err(IsolationFailure::Unavailable)?;
        }
        let workdir = workdir_of(repository.as_ref(), cwd);
        Ok(ResolvedIsolation {
            info: IsolationInfo {
                level,
                source,
                runtime: is_wrapped(level).then(|| launcher_command(level, config)),
                image: is_wrapped(level)
                    .then(|| config.container.image.trim().to_string())
                    .filter(|image| !image.is_empty()),
                workdir: is_wrapped(level).then(|| workdir.display().to_string()),
                network: is_wrapped(level).then(|| config.container.network.into()),
                read_only: is_wrapped(level).then_some(config.container.mount_read_only),
            },
            repository,
        })
    }

    /// The level a restored agent resumes at: the stronger of what it was started
    /// with and what its repository requires now, checked against this host. A level
    /// this host can no longer provide is refused, never lowered: the caller must not
    /// start the agent unwrapped.
    pub(super) fn resolve_restored_isolation(
        &self,
        saved: &IsolationInfo,
        kind: Agent,
        cwd: Option<&Path>,
        args: &[String],
    ) -> Result<ResolvedIsolation, IsolationFailure> {
        let config = &self.state.isolation;
        let repository = cwd.and_then(trust::repository_at);
        let required =
            crate::isolation::required_level(repository.as_ref(), config, self.security.trust());
        let level = saved.level.max(required);
        if level == IsolationLevel::AgentSandbox {
            if let Some(arg) = args
                .iter()
                .find(|arg| crate::isolation::sandbox_conflicting_arg(kind, arg))
            {
                return Err(IsolationFailure::SandboxConflict(arg.clone()));
            }
        }
        if level > IsolationLevel::Worktree {
            // The saved wrapper inputs decide what the restore rebuilds; the config
            // fills in what was never saved.
            let effective = effective_config(config, saved);
            let host = HostCapabilities::probed(&effective, is_wrapped(level));
            crate::isolation::check_level(level, kind, &effective, &host)
                .map_err(IsolationFailure::Unavailable)?;
        }
        let mut info = saved.clone();
        info.level = level;
        if is_wrapped(level) {
            if info.runtime.is_none() {
                info.runtime = Some(launcher_command(level, config));
            }
            if info.image.is_none() {
                info.image = Some(config.container.image.trim().to_string())
                    .filter(|image| !image.is_empty());
            }
            if info.network.is_none() {
                info.network = Some(config.container.network.into());
            }
            info.read_only = Some(info.read_only.unwrap_or(config.container.mount_read_only));
            let workdir = workdir_of(repository.as_ref(), cwd);
            let still_there = info
                .workdir
                .as_deref()
                .map(Path::new)
                .is_some_and(|saved| saved.is_dir());
            if !still_there {
                info.workdir = Some(workdir.display().to_string());
            }
        }
        Ok(ResolvedIsolation { info, repository })
    }

    /// The vendor's sandbox flags for the level, placed before the agent's own arguments.
    pub(super) fn isolation_sandbox_args(level: IsolationLevel, kind: Agent) -> Vec<String> {
        if level != IsolationLevel::AgentSandbox {
            return Vec::new();
        }
        crate::isolation::agent_sandbox(kind)
            .map(|sandbox| sandbox.argv.into_iter().map(str::to_string).collect())
            .unwrap_or_default()
    }

    /// Turns the plain agent `argv` into the launch line its isolation level needs:
    /// unchanged for `none` and `worktree`, the vendor's flags in front for
    /// `agent-sandbox`, and for `container` and `microvm` wrapped in
    /// `<launcher> run … <image> <argv>`, with what the environment would have set on the
    /// host passed into the container with `-e` instead.
    pub(super) fn isolate_launch(
        &self,
        isolation: &ResolvedIsolation,
        kind: Agent,
        argv: Vec<String>,
        env: LaunchEnv,
        passthrough: &[String],
        pane_id: &str,
        slot_dir: Option<&Path>,
        cwd: &Path,
        sandbox_flags_at_tail: bool,
    ) -> IsolatedLaunch {
        let level = isolation.info.level;
        let config = &self.state.isolation;
        match level {
            IsolationLevel::None | IsolationLevel::Worktree => IsolatedLaunch {
                argv,
                env,
                container: None,
            },
            IsolationLevel::AgentSandbox => {
                // The vendor's flags follow the executable: `codex --sandbox … resume <id>`.
                // A structured driver's launch line ends in the agent's own argv after
                // `--`, so there they go last, behind the bridge.
                let mut argv = argv;
                let sandboxed = if sandbox_flags_at_tail {
                    argv.extend(Self::isolation_sandbox_args(level, kind));
                    argv
                } else {
                    let mut sandboxed = vec![argv.first().cloned().unwrap_or_default()];
                    sandboxed.extend(Self::isolation_sandbox_args(level, kind));
                    sandboxed.extend(argv.drain(1..));
                    sandboxed
                };
                IsolatedLaunch {
                    argv: sandboxed,
                    env,
                    container: None,
                }
            }
            IsolationLevel::Container | IsolationLevel::Microvm => {
                // The wrapper comes from the resolved info, so a restore rebuilds the
                // launch it was saved with rather than whatever the config says now.
                let effective = effective_config(config, &isolation.info);
                let launcher = crate::isolation::container_launcher(&effective, level);
                let handle = ContainerHandle {
                    launcher,
                    pane_id: pane_id.to_string(),
                    session: container::session_key(),
                    launch: container::next_launch(),
                };
                let passthrough = passthrough_for(config, passthrough);
                let env_pairs = env.assignments.clone();
                let fallback_repo = workdir_of(isolation.repository.as_ref(), Some(cwd));
                let repo = isolation
                    .info
                    .workdir
                    .as_deref()
                    .map(Path::new)
                    .unwrap_or(&fallback_repo);
                let argv = container::wrap_argv(&container::WrapSpec {
                    launcher: &handle.launcher,
                    pane_id: &handle.pane_id,
                    session: &handle.session,
                    launch: &handle.launch,
                    repo,
                    image: isolation.info.image.as_deref().unwrap_or_default().trim(),
                    network_none: isolation.info.network != Some(IsolationNetwork::Default),
                    read_only: isolation.info.read_only.unwrap_or(false),
                    env: &env_pairs,
                    passthrough: &passthrough,
                    slot_dir,
                    agent_argv: &argv,
                });
                // The runtime process on the host keeps the allow-list plus the names it
                // is asked to forward; the assignments went in with `-e` instead.
                let mut env = env;
                if let Some(allow) = env.allow.as_mut() {
                    allow.names.extend(passthrough.iter().cloned());
                    allow.names.sort();
                    allow.names.dedup();
                }
                env.assignments.clear();
                IsolatedLaunch {
                    argv,
                    env,
                    container: Some(handle),
                }
            }
        }
    }

    /// Removes the containers of panes that are gone: one `<launcher> rm -f` per launch,
    /// on a detached thread, each journaled as `isolation.container_removed`. A thread
    /// that cannot start leaves the containers to the next server start's garbage pass.
    pub(crate) fn remove_detached_containers(&mut self) {
        let handles = std::mem::take(&mut self.state.container_shutdowns);
        if handles.is_empty() {
            return;
        }
        let security = self.security.clone();
        if let Err(err) = crate::thread_spawn::spawn_named("orbix-isolation-remove", move || {
            for handle in handles {
                remove_container(&security, &handle, "pane_close");
            }
        }) {
            tracing::error!(%err, "could not start the container removal thread; the next server start collects them");
        }
    }

    /// The server-start garbage pass: every container labelled with this session that no
    /// live pane owns is removed, on every launcher a container of this session may have
    /// been started through. A restored pane owns none, so whatever a crash or a kill left
    /// behind goes here. A live handoff never runs it: its panes keep their containers.
    pub(crate) fn start_container_garbage_collection(&self) {
        let config = self.state.isolation.clone();
        let security = self.security.clone();
        if let Err(err) = crate::thread_spawn::spawn_named("orbix-isolation-gc", move || {
            collect_container_garbage(&security, &config);
        }) {
            tracing::error!(%err, "could not start the container garbage pass");
        }
    }
}

impl App {
    /// `isolation.status`: every level, every documented sandbox, the programs on PATH,
    /// and the trust state of the repository around `cwd`.
    pub(super) fn handle_isolation_status(
        &self,
        id: String,
        params: crate::api::schema::IsolationStatusParams,
    ) -> String {
        let cwd = params.cwd.unwrap_or_else(server_cwd);
        let status = crate::isolation::status(
            Path::new(&cwd),
            &self.state.isolation,
            self.security.trust(),
        );
        super::api::responses::encode_success(
            id,
            crate::api::schema::ResponseResult::IsolationStatus {
                status: Box::new(status),
            },
        )
    }

    /// `repo.status`: the repository around `path` and whether Orbix trusts it.
    pub(super) fn handle_repo_status(
        &self,
        id: String,
        params: crate::api::schema::RepoTargetParams,
    ) -> String {
        let path = params.path.clone().unwrap_or_else(server_cwd);
        let info = crate::isolation::repo_trust_info(
            Path::new(&path),
            &self.state.isolation,
            self.security.trust(),
        );
        super::api::responses::encode_success(
            id,
            crate::api::schema::ResponseResult::RepoStatus {
                info: Box::new(info),
            },
        )
    }

    /// `repo.trust` and `repo.untrust`: mark the repository around `path`. Trusting a
    /// repository removes its entry; untrusting one records its common git directory.
    pub(super) fn handle_repo_trust(
        &self,
        id: String,
        params: crate::api::schema::RepoTargetParams,
        untrusted: bool,
    ) -> String {
        let path = params.path.clone().unwrap_or_else(server_cwd);
        let Some(repository) = trust::repository_at(Path::new(&path)) else {
            return super::api::responses::encode_error(
                id,
                "repository_not_found",
                format!("{path} is not inside a Git repository"),
            );
        };
        if let Err(err) = self.security.trust().mark(&repository, untrusted) {
            return super::api::responses::encode_error(
                id,
                "trust_store_unavailable",
                format!(
                    "{}: could not {} {path}: {}",
                    crate::isolation::trust::TRUST_FILE_NAME,
                    if untrusted { "untrust" } else { "trust" },
                    err.message()
                ),
            );
        }
        let info = crate::isolation::repo_trust_info(
            Path::new(&path),
            &self.state.isolation,
            self.security.trust(),
        );
        let info = Box::new(info);
        super::api::responses::encode_success(
            id,
            if untrusted {
                crate::api::schema::ResponseResult::RepoUntrust { info }
            } else {
                crate::api::schema::ResponseResult::RepoTrust { info }
            },
        )
    }
}

/// The server process's working directory, for a request that named none.
fn server_cwd() -> String {
    std::env::current_dir()
        .map(|cwd| cwd.display().to_string())
        .unwrap_or_else(|_| ".".to_string())
}

/// The names the runtime forwards with `-e NAME`: the container profile's list plus
/// `--env NAME` overrides, validated names only, each once.
fn passthrough_for(config: &IsolationConfig, overrides: &[String]) -> Vec<String> {
    let mut names: Vec<String> = config
        .container
        .env_passthrough
        .iter()
        .filter(|entry| crate::agent_env::valid_env_name(entry))
        .cloned()
        .collect();
    names.extend_from_slice(overrides);
    names.sort();
    names.dedup();
    names
}

/// The host path a container mounts at `/work`: the repository's worktree root when the
/// pane is inside one, else the pane's directory.
fn workdir_of(repository: Option<&trust::Repository>, cwd: Option<&Path>) -> PathBuf {
    repository
        .map(|repository| repository.workdir.clone())
        .or_else(|| cwd.map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// The launcher command as `IsolationInfo.runtime` saves it: its words joined by spaces.
fn launcher_command(level: IsolationLevel, config: &IsolationConfig) -> String {
    crate::isolation::container_launcher(config, level).join(" ")
}

/// The config a restored launch rebuilds from: the saved image and, for a microVM, the
/// saved launcher replace what the config says now.
fn effective_config(config: &IsolationConfig, saved: &IsolationInfo) -> IsolationConfig {
    let mut effective = config.clone();
    if let Some(image) = saved.image.as_deref().filter(|image| !image.is_empty()) {
        effective.container.image = image.to_string();
    }
    if saved.level == IsolationLevel::Microvm {
        if let Some(runtime) = saved
            .runtime
            .as_deref()
            .filter(|runtime| !runtime.is_empty())
        {
            effective.microvm.command = runtime.to_string();
        }
    }
    effective
}

/// Removes one launch's containers (`<launcher> rm -f <ids>`) and journals the outcome.
fn remove_container(security: &Security, handle: &ContainerHandle, phase: &str) {
    let outcome = container::container_ids(handle).and_then(|ids| {
        if ids.is_empty() {
            Ok(Vec::new())
        } else {
            container::remove_containers(&handle.launcher, &ids).map(|_| ids)
        }
    });
    let (outcome, ids, error) = match outcome {
        Ok(ids) => (Outcome::Ok, ids, None),
        Err(err) => (Outcome::Error, Vec::new(), Some(err.to_string())),
    };
    journal_removal(security, handle, phase, outcome, &ids, error);
}

/// The launchers the server-start pass looks through: both container runtimes, since a
/// container outlives a switch of `[isolation.container] runtime`, and the microVM
/// command when one is configured, each only when its program is on `path`. Keyed on
/// the runtime rather than the image, so leftovers stay collectable once the image is
/// unset.
fn garbage_launchers(config: &IsolationConfig, path: impl Fn(&str) -> bool) -> Vec<Vec<String>> {
    let mut launchers = Vec::new();
    for runtime in [
        crate::config::ContainerRuntime::Docker,
        crate::config::ContainerRuntime::Podman,
    ] {
        let name = runtime.as_str();
        if path(name) {
            launchers.push(vec![name.to_string()]);
        }
    }
    let microvm = crate::isolation::container_launcher(config, IsolationLevel::Microvm);
    if microvm.first().is_some_and(|program| path(program)) {
        launchers.push(microvm);
    }
    launchers
}

/// Whether a listed container was launched by the server process running now: every
/// launch nonce starts with the launching server's pid. Such a container belongs to a
/// pane of this server, which removes it on close, so a start that races the pass is
/// never collected as garbage.
fn launched_by_this_server(launch: &str) -> bool {
    launch.starts_with(&format!("{:x}-", std::process::id()))
}

/// The server-start pass: lists this session's containers on every launcher and removes
/// those whose launch nonce this server never issued, which is every one a restored
/// pane would have owned, since a restored pane owns none.
fn collect_container_garbage(security: &Security, config: &IsolationConfig) {
    let session = container::session_key();
    for launcher in garbage_launchers(config, |program| {
        crate::night::agents::which(program).is_some()
    }) {
        let program = launcher.join(" ");
        let stale = match container::stale_containers(&launcher, &session, &Default::default()) {
            Ok(stale) => stale,
            Err(err) => {
                tracing::warn!(runtime = %program, %err, "container garbage pass could not list containers");
                continue;
            }
        };
        let stale: Vec<_> = stale
            .into_iter()
            .filter(|entry| !launched_by_this_server(&entry.launch))
            .collect();
        let ids: Vec<String> = stale.iter().map(|entry| entry.id.clone()).collect();
        if ids.is_empty() {
            continue;
        }
        let removal = container::remove_containers(&launcher, &ids);
        for entry in &stale {
            let handle = ContainerHandle {
                launcher: launcher.clone(),
                pane_id: String::new(),
                session: session.clone(),
                launch: entry.launch.clone(),
            };
            let (outcome, error) = match &removal {
                Ok(_) => (Outcome::Ok, None),
                Err(err) => (Outcome::Error, Some(err.to_string())),
            };
            journal_removal(
                security,
                &handle,
                "server_start",
                outcome,
                std::slice::from_ref(&entry.id),
                error,
            );
        }
    }
}

/// One journal line per removed container, naming the phase, the pane, and the launch.
fn journal_removal(
    security: &Security,
    handle: &ContainerHandle,
    phase: &str,
    outcome: Outcome,
    ids: &[String],
    error: Option<String>,
) {
    security.audit().append(
        Actor::User,
        CONTAINER_REMOVED_EVENT,
        serde_json::json!({
            "phase": phase,
            "pane_id": handle.pane_id,
            "launch": handle.launch,
            "session": handle.session,
            "launcher": handle.launcher.join(" "),
            "containers": ids,
        }),
        outcome,
        error.as_deref(),
    );
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ContainerIsolationConfig, MicrovmConfig};

    #[test]
    fn passthrough_names_are_validated_deduplicated_and_merged_with_overrides() {
        let config = IsolationConfig {
            container: ContainerIsolationConfig {
                env_passthrough: vec!["B_KEY".into(), "A_KEY".into(), "bad*".into()],
                ..Default::default()
            },
            ..Default::default()
        };
        assert_eq!(
            passthrough_for(&config, &["A_KEY".into(), "C_KEY".into()]),
            ["A_KEY", "B_KEY", "C_KEY"]
        );
    }

    #[test]
    fn failure_codes_and_refusals() {
        let refusal = IsolationRefusal::new(IsolationLevel::Container, "no image", &["set one"]);
        assert_eq!(
            IsolationFailure::Required(refusal.clone()).code(),
            "isolation_required"
        );
        assert_eq!(
            IsolationFailure::Unavailable(refusal.clone()).code(),
            "isolation_unavailable"
        );
        let conflict = IsolationFailure::SandboxConflict("--yolo".into());
        assert_eq!(conflict.code(), "invalid_agent_argument");
        let conflict = conflict.refusal();
        assert_eq!(conflict.level, IsolationLevel::AgentSandbox);
        assert!(conflict.reason.contains("--yolo"));
        assert!(is_wrapped(IsolationLevel::Container));
        assert!(is_wrapped(IsolationLevel::Microvm));
        assert!(!is_wrapped(IsolationLevel::AgentSandbox));
        assert_eq!(
            launcher_command(
                IsolationLevel::Microvm,
                &IsolationConfig {
                    microvm: MicrovmConfig {
                        command: "kata run".into()
                    },
                    ..Default::default()
                }
            ),
            "kata run"
        );
    }

    #[test]
    fn the_garbage_pass_looks_through_every_launcher_a_container_may_have_used() {
        // No image and no microVM command: both runtimes on PATH are still looked
        // through, so a leftover survives neither an unset image nor a runtime switch.
        let bare = IsolationConfig::default();
        assert_eq!(
            garbage_launchers(&bare, |program| program == "docker"),
            [vec!["docker".to_string()]]
        );
        assert_eq!(
            garbage_launchers(&bare, |_| true),
            [vec!["docker".to_string()], vec!["podman".to_string()]]
        );
        assert!(garbage_launchers(&bare, |_| false).is_empty());
        // The configured microVM launcher is a store of its own; it is collected
        // too, when its program can be found.
        let microvm = IsolationConfig {
            microvm: MicrovmConfig {
                command: "kata run".into(),
            },
            ..Default::default()
        };
        assert_eq!(
            garbage_launchers(&microvm, |program| program == "kata"),
            [vec!["kata".to_string(), "run".to_string()]]
        );
        assert_eq!(
            garbage_launchers(&microvm, |program| program != "kata"),
            [vec!["docker".to_string()], vec!["podman".to_string()]]
        );
    }

    #[test]
    fn a_launch_of_the_running_server_is_never_garbage() {
        let own = format!("{:x}-{:x}-0", std::process::id(), 1234);
        assert!(launched_by_this_server(&own));
        let other_pid = std::process::id() ^ 1;
        let foreign = format!("{other_pid:x}-{:x}-0", 1234);
        assert!(!launched_by_this_server(&foreign));
        assert!(!launched_by_this_server(""));
        // The prefix is the whole pid field: `1a` does not match `1ab-`.
        let lookalike = format!("{:x}b-{:x}-0", std::process::id(), 1234);
        assert!(!launched_by_this_server(&lookalike));
    }

    #[test]
    fn workdir_is_the_repository_root_else_the_pane_directory() {
        let repository = trust::Repository {
            workdir: PathBuf::from("/repo"),
            common_dir: PathBuf::from("/repo/.git"),
            linked: true,
        };
        assert_eq!(
            workdir_of(Some(&repository), Some(Path::new("/repo/sub"))),
            PathBuf::from("/repo")
        );
        assert_eq!(
            workdir_of(None, Some(Path::new("/plain"))),
            PathBuf::from("/plain")
        );
        assert_eq!(workdir_of(None, None), PathBuf::from("."));
    }
}
