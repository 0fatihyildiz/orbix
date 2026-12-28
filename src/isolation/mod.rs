//! Isolation levels for agents started through `agent start`, `agent spawn`, and
//! `orchestrate run`: a launch policy Orbix records, checks, and enforces inside the
//! OS-user boundary. Orbix sandboxes nothing itself. `agent-sandbox` switches on the
//! agent's own sandbox through the flags its vendor documents, `container` and `microvm`
//! wrap the launch in a runtime the host provides, and `worktree` is a checkout, not a
//! boundary. A level the host cannot provide fails with `isolation_unavailable` before
//! anything is created; nothing is ever downgraded to a lower level.

pub(crate) mod container;
pub(crate) mod trust;

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use crate::api::schema::{
    IsolationLevel, IsolationLevelStatus, IsolationRefusal, IsolationRequest, IsolationSandboxKind,
    IsolationSource, IsolationStatus, IsolationTool, RepoTrustInfo,
};
use crate::config::{ContainerRuntime, IsolationConfig};
use crate::detect::Agent;
use trust::{NO_REPOSITORY, TRUSTED, UNTRUSTED};

/// How long a probe may take before the program counts as missing.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// How long the pipes of an ended program may stay open before what they gave is
/// taken as its whole output: a program that left a grandchild holding them must
/// not hold the caller for as long as that grandchild runs.
const DRAIN_TIMEOUT: Duration = Duration::from_secs(2);
/// How long one probe answers the launches that follow it, so a burst of starts,
/// as a restore or an orchestrate run makes, asks the host once.
const PROBE_CACHE_TTL: Duration = Duration::from_secs(5);

/// Runs `process` to completion, or kills it at `timeout`, together with everything
/// it spawned. Stdin is closed; stdout and stderr are drained concurrently so a
/// chatty program never blocks on a full pipe, and never for longer than
/// [`DRAIN_TIMEOUT`] after the program is gone.
pub(crate) fn run_with_timeout(
    process: &mut Command,
    timeout: Duration,
) -> std::io::Result<Output> {
    process
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // A process group of its own, so a timeout ends what the program forked too,
    // not only the program: a microVM launcher that hangs is gone with its VM.
    crate::platform::prepare_process_tree(process);
    let mut child = process.spawn()?;
    let mut tree = Some(
        crate::platform::process_tree_guard(&child).inspect_err(|_| {
            let _ = child.kill();
            let _ = child.wait();
        })?,
    );
    let readers = (
        child.stdout.take().map(drain),
        child.stderr.take().map(drain),
    );
    let deadline = Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break status,
            Ok(None) if Instant::now() < deadline => {
                std::thread::sleep(Duration::from_millis(10));
            }
            Ok(None) => {
                tree.take();
                crate::platform::kill_process_tree(&mut child);
                let _ = child.wait();
                finish(readers);
                return Err(std::io::Error::new(
                    std::io::ErrorKind::TimedOut,
                    "isolation runtime probe timed out",
                ));
            }
            Err(err) => {
                tree.take();
                crate::platform::kill_process_tree(&mut child);
                let _ = child.wait();
                finish(readers);
                return Err(err);
            }
        }
    };
    let (stdout, stderr) = finish(readers);
    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// What a pipe gave so far, and when it gave all it will: the reader thread
/// fills `bytes` as it reads and signals `done` when the pipe closes.
struct Collected {
    bytes: std::sync::Arc<std::sync::Mutex<Vec<u8>>>,
    done: std::sync::mpsc::Receiver<()>,
}

/// Reads `pipe` to its end on its own thread, keeping what arrived; the thread
/// ends when the pipe closes, whoever holds it open.
fn drain(pipe: impl std::io::Read + Send + 'static) -> Collected {
    let bytes = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let (done, receiver) = std::sync::mpsc::channel();
    let sink = std::sync::Arc::clone(&bytes);
    let _ = std::thread::Builder::new()
        .name("orbix-probe-drain".to_string())
        .spawn(move || {
            read_into(pipe, &sink);
            let _ = done.send(());
        });
    Collected {
        bytes,
        done: receiver,
    }
}

/// Everything `reader` gives, kept in `sink` as it comes, so a caller that stops
/// waiting still has what arrived.
fn read_into(mut reader: impl std::io::Read, sink: &std::sync::Mutex<Vec<u8>>) {
    let mut buffer = [0_u8; 8192];
    loop {
        match reader.read(&mut buffer) {
            Ok(0) | Err(_) => return,
            Ok(read) => sink
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .extend_from_slice(&buffer[..read]),
        }
    }
}

type Readers = (Option<Collected>, Option<Collected>);

/// What the pipes gave within [`DRAIN_TIMEOUT`] of the program ending: a reader
/// still waiting on a pipe a grandchild keeps open is left behind with its
/// thread, which nobody joins, and what it read so far is still returned.
fn finish(readers: Readers) -> (Vec<u8>, Vec<u8>) {
    let deadline = Instant::now() + DRAIN_TIMEOUT;
    let collected = |reader: Option<Collected>| {
        reader
            .map(|Collected { bytes, done }| {
                let _ = done.recv_timeout(deadline.saturating_duration_since(Instant::now()));
                bytes
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            })
            .unwrap_or_default()
    };
    (collected(readers.0), collected(readers.1))
}

/// One program the levels depend on: where it is on PATH and its `--version`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ToolProbe {
    pub path: Option<PathBuf>,
    pub version: Option<String>,
}

impl ToolProbe {
    pub(crate) fn missing() -> Self {
        Self {
            path: None,
            version: None,
        }
    }

    /// Where `program` is on PATH and the first line of its `--version`.
    pub(crate) fn find(program: &str) -> Self {
        let Some(path) = crate::night::agents::which(program) else {
            return Self::missing();
        };
        let version = crate::noninteractive_process::command(&path)
            .arg("--version")
            .pipe_output(PROBE_TIMEOUT)
            .ok()
            .filter(|output| output.status.success())
            .map(|output| first_line(&output.stdout));
        Self {
            path: Some(path),
            version: version.filter(|version| !version.is_empty()),
        }
    }

    pub(crate) fn is_present(&self) -> bool {
        self.path.is_some()
    }

    fn info(&self) -> IsolationTool {
        IsolationTool {
            state: if self.is_present() {
                "found"
            } else {
                "missing"
            }
            .to_string(),
            path: self.path.as_ref().map(|path| path.display().to_string()),
            version: self.version.clone(),
        }
    }
}

trait PipeOutput {
    fn pipe_output(&mut self, timeout: Duration) -> std::io::Result<Output>;
}

impl PipeOutput for Command {
    fn pipe_output(&mut self, timeout: Duration) -> std::io::Result<Output> {
        run_with_timeout(self, timeout)
    }
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// The last probe and what it was for, shared by the launches of one server.
static PROBE_CACHE: std::sync::Mutex<Option<(IsolationConfig, bool, Instant, HostCapabilities)>> =
    std::sync::Mutex::new(None);

/// What the host provides, probed once per request burst.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct HostCapabilities {
    pub docker: ToolProbe,
    pub podman: ToolProbe,
    pub bubblewrap: ToolProbe,
    pub socat: ToolProbe,
    /// Whether the configured runtime answered `info`; probed only when a container
    /// level is requested, since it can take a second.
    pub runtime_ready: Option<bool>,
    pub runtime_detail: Option<String>,
}

impl HostCapabilities {
    /// The host as the last probe within [`PROBE_CACHE_TTL`] saw it for the same
    /// config and depth, else a fresh probe. A host that did not answer is reused
    /// for that long too: a daemon that hangs would otherwise be asked again by
    /// every launch, each time for the whole probe, and every refusal is logged
    /// once, at the probe that found it.
    pub(crate) fn probed(config: &IsolationConfig, deep: bool) -> Self {
        if let Some((cached, cached_deep, at, host)) = PROBE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            if cached == config && *cached_deep == deep && at.elapsed() < PROBE_CACHE_TTL {
                return host.clone();
            }
        }
        let host = Self::probe(config, deep);
        if !host.answered() {
            tracing::warn!(
                detail = host
                    .runtime_detail
                    .as_deref()
                    .unwrap_or("the runtime did not answer"),
                "isolation runtime probe found nothing; not asked again for the cache's lifetime"
            );
        }
        *PROBE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some((config.clone(), deep, Instant::now(), host.clone()));
        host
    }

    /// Whether the probe found nothing missing that a retry could fix: every tool it
    /// asked the runtime about answered.
    fn answered(&self) -> bool {
        self.runtime_ready != Some(false)
    }

    /// Probes the programs on PATH. `deep` also asks the configured runtime `info`.
    pub(crate) fn probe(config: &IsolationConfig, deep: bool) -> Self {
        let mut host = Self {
            docker: ToolProbe::find("docker"),
            podman: ToolProbe::find("podman"),
            bubblewrap: ToolProbe::find("bwrap"),
            socat: ToolProbe::find("socat"),
            runtime_ready: None,
            runtime_detail: None,
        };
        if deep {
            let launcher = container_launcher(config, IsolationLevel::Container);
            if host.runtime(config).is_present() {
                let (ready, detail) = match container::runtime_info(&launcher) {
                    Ok((ready, detail)) => (ready, detail),
                    Err(err) => (false, err.to_string()),
                };
                host.runtime_ready = Some(ready);
                host.runtime_detail = (!detail.is_empty()).then_some(detail);
            } else {
                host.runtime_ready = Some(false);
            }
        }
        host
    }

    /// The probe of the configured container runtime.
    pub(crate) fn runtime(&self, config: &IsolationConfig) -> &ToolProbe {
        match config.container.runtime {
            ContainerRuntime::Docker => &self.docker,
            ContainerRuntime::Podman => &self.podman,
        }
    }

    fn tools(&self) -> Vec<IsolationTool> {
        [
            self.docker.info(),
            self.podman.info(),
            self.bubblewrap.info(),
            self.socat.info(),
        ]
        .into_iter()
        .collect()
    }
}

/// The launcher command of a wrapped level: the runtime's name, or the microVM command.
pub(crate) fn container_launcher(config: &IsolationConfig, level: IsolationLevel) -> Vec<String> {
    if level == IsolationLevel::Microvm {
        return split_command(&config.microvm.command);
    }
    vec![config.container.runtime.as_str().to_string()]
}

/// Splits a launcher command on whitespace, honoring double quotes.
pub(crate) fn split_command(command: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut current = String::new();
    let mut quoted = false;
    for ch in command.chars() {
        match ch {
            '"' => quoted = !quoted,
            ch if ch.is_whitespace() && !quoted => {
                if !current.is_empty() {
                    words.push(std::mem::take(&mut current));
                }
            }
            ch => current.push(ch),
        }
    }
    if !current.is_empty() {
        words.push(current);
    }
    words
}

/// The vendor-documented switches that switch on an agent's own sandbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentSandbox {
    /// Arguments placed before the model flag and the caller's agent arguments.
    pub argv: Vec<&'static str>,
    /// What the host needs for the sandbox to start.
    pub needs: SandboxHost,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SandboxHost {
    /// The vendor's sandbox needs nothing extra on this platform.
    Nothing,
    /// Claude Code on Linux and WSL2 needs `bubblewrap` and `socat`; macOS ships its own.
    Bubblewrap,
    /// The vendor's sandbox does not run on this platform at all.
    Unsupported,
}

/// Claude Code: `sandbox.enabled` turns Bash sandboxing on and `sandbox.failIfUnavailable`
/// makes Claude Code exit at startup when the sandbox cannot start, so a host that cannot
/// provide it never runs the agent unsandboxed
/// (code.claude.com/docs/en/settings-reference#sandbox-enabled, #sandbox-failifunavailable).
const CLAUDE_SANDBOX_SETTINGS: &str = r#"{"sandbox":{"enabled":true,"failIfUnavailable":true}}"#;

/// The sandbox a kind documents, or `None` when its vendor documents none Orbix can
/// switch on. Sources:
/// - Claude Code: Bash sandboxing (code.claude.com/docs/en/sandboxing) runs on macOS,
///   Linux, and WSL2, and needs `bubblewrap` and `socat` on Linux and WSL2
///   (code.claude.com/docs/en/sandbox-setup#set-up-linux-and-wsl2).
/// - Codex: `--sandbox workspace-write` selects the sandbox policy and `--ask-for-approval
///   never` stops it from pausing for a human (developers.openai.com/codex/cli/reference,
///   developers.openai.com/codex/agent-approvals-security).
pub(crate) fn agent_sandbox(kind: Agent) -> Option<AgentSandbox> {
    let needs = if cfg!(target_os = "macos") {
        SandboxHost::Nothing
    } else if cfg!(target_os = "linux") {
        SandboxHost::Bubblewrap
    } else {
        SandboxHost::Unsupported
    };
    match kind {
        Agent::Claude => Some(AgentSandbox {
            argv: vec!["--settings", CLAUDE_SANDBOX_SETTINGS],
            needs,
        }),
        Agent::Codex => Some(AgentSandbox {
            argv: vec![
                "--sandbox",
                "workspace-write",
                "--ask-for-approval",
                "never",
            ],
            needs: SandboxHost::Nothing,
        }),
        _ => None,
    }
}

/// Arguments a caller may not combine with `--isolation agent-sandbox`: each one would
/// switch the vendor's sandbox off or weaken it after Orbix switched it on. A flag
/// counts in every form it takes a value: as `--flag value`, `--flag=value`, and for a
/// short flag with the value attached (`-sdanger-full-access`). Codex's `-c`,
/// `--config`, `--profile`, and its short form `-p` carry sandbox and approval
/// settings inside them, so they are refused whole rather than parsed.
pub(crate) fn sandbox_conflicting_arg(kind: Agent, arg: &str) -> bool {
    let flag = flag_name(arg);
    match kind {
        Agent::Codex => matches!(
            flag,
            "--dangerously-bypass-approvals-and-sandbox"
                | "--yolo"
                | "--full-auto"
                | "--sandbox"
                | "-s"
                | "--ask-for-approval"
                | "-a"
                | "-c"
                | "--config"
                | "--profile"
                | "-p"
        ),
        Agent::Claude => matches!(flag, "--settings" | "--dangerously-skip-permissions"),
        _ => false,
    }
}

/// The flag an argument names: the part before `=`, or the short flag when the value
/// is written right after it.
fn flag_name(arg: &str) -> &str {
    for short in ["-s", "-a", "-c", "-p"] {
        if arg.starts_with(short) && arg.len() > short.len() {
            return &arg[..short.len()];
        }
    }
    arg.split_once('=').map_or(arg, |(flag, _)| flag)
}

/// Whether `level` can be provided for `kind` on this host, and if not, why.
pub(crate) fn check_level(
    level: IsolationLevel,
    kind: Agent,
    config: &IsolationConfig,
    host: &HostCapabilities,
) -> Result<(), IsolationRefusal> {
    match level {
        IsolationLevel::None | IsolationLevel::Worktree => Ok(()),
        IsolationLevel::AgentSandbox => {
            let sandbox = agent_sandbox(kind).ok_or_else(|| {
                IsolationRefusal::new(
                    level,
                    format!(
                        "{} documents no sandbox Orbix can switch on",
                        crate::detect::agent_label(kind)
                    ),
                    &[
                        "choose a kind with a documented sandbox: claude, codex",
                        "or wrap the agent in a container: --isolation container",
                    ],
                )
            })?;
            match sandbox.needs {
                SandboxHost::Unsupported => Err(IsolationRefusal::new(
                    level,
                    format!(
                        "{} does not run its sandbox on {}",
                        crate::detect::agent_label(kind),
                        std::env::consts::OS
                    ),
                    &[
                        "run the agent on macOS, Linux, or WSL2",
                        "or use --isolation container",
                    ],
                )),
                SandboxHost::Bubblewrap if !host.bubblewrap.is_present() => Err(IsolationRefusal::new(
                    level,
                    "bwrap is not on PATH; bubblewrap and socat run Claude Code's sandbox on Linux".to_string(),
                    &["install bubblewrap (Debian/Ubuntu: apt-get install bubblewrap socat)"],
                )),
                SandboxHost::Bubblewrap if !host.socat.is_present() => Err(IsolationRefusal::new(
                    level,
                    "socat is not on PATH; bubblewrap and socat run Claude Code's sandbox on Linux".to_string(),
                    &["install socat (Debian/Ubuntu: apt-get install bubblewrap socat)"],
                )),
                _ => Ok(()),
            }
        }
        IsolationLevel::Container | IsolationLevel::Microvm => check_launcher(level, config, host),
    }
}

fn empty_image(level: IsolationLevel) -> IsolationRefusal {
    IsolationRefusal::new(
        level,
        "no [isolation.container] image is configured",
        &["set [isolation.container] image in config.toml"],
    )
}

fn empty_microvm(level: IsolationLevel) -> IsolationRefusal {
    IsolationRefusal::new(
        level,
        "[isolation.microvm] command is not configured",
        &["set [isolation.microvm] command to a launcher that accepts docker run arguments"],
    )
}

fn check_launcher(
    level: IsolationLevel,
    config: &IsolationConfig,
    host: &HostCapabilities,
) -> Result<(), IsolationRefusal> {
    if level == IsolationLevel::Microvm && config.microvm.command.trim().is_empty() {
        return Err(empty_microvm(level));
    }
    if config.container.image.trim().is_empty() {
        return Err(empty_image(level));
    }
    let launcher = container_launcher(config, level);
    let Some(program) = launcher.first() else {
        return Err(empty_microvm(level));
    };
    let on_path = if level == IsolationLevel::Microvm {
        crate::night::agents::which(program).is_some()
    } else {
        host.runtime(config).is_present()
    };
    if !on_path {
        let remedy = if level == IsolationLevel::Microvm {
            "put the configured [isolation.microvm] command on PATH".to_string()
        } else {
            format!(
                "install {program}, or switch [isolation.container] runtime to {}",
                match config.container.runtime {
                    ContainerRuntime::Docker => "podman",
                    ContainerRuntime::Podman => "docker",
                }
            )
        };
        return Err(IsolationRefusal::new(
            level,
            format!("{program} is not on PATH"),
            &[remedy.as_str()],
        ));
    }
    if level == IsolationLevel::Container && host.runtime_ready == Some(false) {
        let detail = host
            .runtime_detail
            .as_deref()
            .filter(|detail| !detail.is_empty())
            .map(|detail| format!(": {detail}"))
            .unwrap_or_default();
        return Err(IsolationRefusal::new(
            level,
            format!("{program} info failed{detail}"),
            &[
                "start the runtime (the Docker daemon or the Podman socket)",
                "or switch [isolation.container] runtime",
            ],
        ));
    }
    Ok(())
}

/// Whether an existing pane may run at `worktree`: only inside a linked worktree
/// checkout, since a pane cannot be moved into one after the fact.
pub(crate) fn check_pane_checkout(
    repository: Option<&trust::Repository>,
) -> Result<(), IsolationRefusal> {
    match repository {
        Some(repository) if repository.linked => Ok(()),
        _ => Err(IsolationRefusal::new(
            IsolationLevel::Worktree,
            "the pane is not in its own worktree checkout; one is created with a new pane",
            &[
                "start a new pane with: orbix agent spawn <name> --kind <kind> --isolation worktree",
                "or open a worktree first: orbix worktree create",
            ],
        )),
    }
}

/// Resolves `request` against the repository's trust: `inherit` is the required level
/// of an untrusted repository and `none` otherwise, and an explicit level below the
/// requirement is refused with `isolation_required`.
pub(crate) fn resolve_level(
    request: IsolationRequest,
    repository: Option<&trust::Repository>,
    config: &IsolationConfig,
    trust: &trust::TrustStore,
) -> Result<(IsolationLevel, IsolationSource), IsolationRefusal> {
    let required = required_level(repository, config, trust);
    match request.level() {
        Some(level) if level >= required => Ok((level, IsolationSource::Explicit)),
        Some(level) => Err(IsolationRefusal::new(
            required,
            format!(
                "this repository is marked untrusted; isolation {} or higher is required, not {}",
                required.as_str(),
                level.as_str()
            ),
            &[
                &format!("pass --isolation {}", required.as_str()),
                "or trust the repository again: orbix repo trust <path>",
            ],
        )),
        None => Ok((required, IsolationSource::Inherit)),
    }
}

/// The level a repository requires: `[isolation] untrusted_profile` when it is marked
/// untrusted, else `none`. A trust store that cannot be read fails closed.
pub(crate) fn required_level(
    repository: Option<&trust::Repository>,
    config: &IsolationConfig,
    trust: &trust::TrustStore,
) -> IsolationLevel {
    let Some(repository) = repository else {
        return IsolationLevel::None;
    };
    match trust.is_untrusted(&repository.key()) {
        Ok(true) => config.untrusted_profile.level(),
        Ok(false) => IsolationLevel::None,
        Err(err) => {
            tracing::error!(
                err = %err.message(),
                common_dir = %repository.key(),
                "repository trust could not be read; the untrusted profile applies"
            );
            config.untrusted_profile.level()
        }
    }
}

/// The trust state of the repository around `path`, for `repo.status` and `isolation.status`.
pub(crate) fn repo_trust_info(
    path: &Path,
    config: &IsolationConfig,
    trust: &trust::TrustStore,
) -> RepoTrustInfo {
    let repository = trust::repository_at(path);
    repo_trust_info_for(path, repository.as_ref(), config, trust)
}

fn repo_trust_info_for(
    path: &Path,
    repository: Option<&trust::Repository>,
    config: &IsolationConfig,
    trust: &trust::TrustStore,
) -> RepoTrustInfo {
    let required = required_level(repository, config, trust);
    let (workdir, common_dir, state) = match repository {
        Some(repository) => {
            let state = if required > IsolationLevel::None {
                UNTRUSTED
            } else {
                TRUSTED
            };
            (
                Some(repository.workdir.display().to_string()),
                Some(repository.key()),
                state,
            )
        }
        None => (None, None, NO_REPOSITORY),
    };
    RepoTrustInfo {
        path: path.display().to_string(),
        workdir,
        common_dir,
        trust: state.to_string(),
        required_level: required,
    }
}

/// `isolation.status`: every level, every documented sandbox, the programs on PATH, and
/// the repository around `cwd`.
pub(crate) fn status(
    cwd: &Path,
    config: &IsolationConfig,
    trust: &trust::TrustStore,
) -> IsolationStatus {
    let host = HostCapabilities::probe(config, false);
    let repository = trust::repository_at(cwd);
    status_with(cwd, config, trust, &host, repository.as_ref())
}

pub(crate) fn status_with(
    cwd: &Path,
    config: &IsolationConfig,
    trust: &trust::TrustStore,
    host: &HostCapabilities,
    repository: Option<&trust::Repository>,
) -> IsolationStatus {
    let levels = IsolationLevel::ALL
        .into_iter()
        .map(|level| {
            let refusal = check_level(level, Agent::Claude, config, host).err();
            IsolationLevelStatus {
                level,
                available: refusal.is_none(),
                refusal,
            }
        })
        .collect();
    let agent_sandboxes = Agent::ALL
        .into_iter()
        .filter(|kind| agent_sandbox(*kind).is_some())
        .map(|kind| {
            let refusal = check_level(IsolationLevel::AgentSandbox, kind, config, host).err();
            IsolationSandboxKind {
                kind: crate::detect::agent_label(kind).to_string(),
                available: refusal.is_none(),
                refusal,
            }
        })
        .collect();
    let image = config.container.image.trim();
    let microvm = config.microvm.command.trim();
    IsolationStatus {
        levels,
        agent_sandboxes,
        tools: host.tools(),
        untrusted_profile: config.untrusted_profile.level(),
        repository: repo_trust_info_for(cwd, repository, config, trust),
        container_runtime: (!image.is_empty())
            .then(|| config.container.runtime.as_str().to_string()),
        container_image: (!image.is_empty()).then(|| image.to_string()),
        microvm_command: (!microvm.is_empty()).then(|| microvm.to_string()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::{ContainerIsolationConfig, MicrovmConfig, UntrustedProfile};

    #[test]
    #[cfg(unix)]
    fn a_timed_out_probe_takes_what_it_spawned_with_it() {
        let dir = std::env::temp_dir().join(format!(
            "orbix-probe-tree-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let mut process = crate::noninteractive_process::command("/bin/sh");
        // A launcher that forks a helper and then hangs, as a microVM launcher does.
        process.args([
            "-c",
            &format!("sleep 30 & echo $! > '{}'; wait", pid_file.display()),
        ]);
        let started = Instant::now();
        let error = run_with_timeout(&mut process, Duration::from_millis(300)).unwrap_err();
        assert_eq!(error.kind(), std::io::ErrorKind::TimedOut);
        assert!(
            started.elapsed() < Duration::from_secs(3),
            "the timeout does not wait for the drain"
        );
        let helper: i32 = std::fs::read_to_string(&pid_file)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let gone = Instant::now() + Duration::from_secs(3);
        loop {
            // SAFETY: `kill` with signal 0 only checks for the process.
            let alive = unsafe { libc::kill(helper, 0) } == 0;
            if !alive || Instant::now() > gone {
                assert!(!alive, "the helper the launcher forked outlived it");
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    #[cfg(unix)]
    fn a_program_that_leaves_its_pipes_open_does_not_hold_the_caller() {
        let mut process = crate::noninteractive_process::command("/bin/sh");
        // The program prints and exits at once, but a grandchild it left behind
        // keeps its stdout open for six seconds.
        process.args(["-c", "(sleep 6) & echo hi"]);
        let started = Instant::now();
        let output = run_with_timeout(&mut process, Duration::from_secs(20)).unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(4),
            "{:?}",
            started.elapsed()
        );
        assert!(output.status.success());
        assert_eq!(String::from_utf8_lossy(&output.stdout).trim(), "hi");
    }

    /// A daemon that hangs is asked once per cache lifetime, not once per
    /// launch: the entry it left is reused like an answered one.
    #[test]
    fn a_probe_that_found_nothing_is_reused_for_the_burst_too() {
        let config = IsolationConfig {
            container: ContainerIsolationConfig {
                image: format!(
                    "hung-probe-{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        let hung = HostCapabilities {
            docker: ToolProbe::find("docker-no-such-runtime-for-this-test"),
            podman: ToolProbe::find("podman-no-such-runtime-for-this-test"),
            bubblewrap: ToolProbe::find("bwrap"),
            socat: ToolProbe::find("socat"),
            runtime_ready: Some(false),
            runtime_detail: Some("the daemon did not answer".into()),
        };
        *PROBE_CACHE
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some((config.clone(), true, Instant::now(), hung));
        let started = Instant::now();
        let host = HostCapabilities::probed(&config, true);
        assert_eq!(host.runtime_ready, Some(false), "the kept probe came back");
        assert_eq!(
            host.runtime_detail.as_deref(),
            Some("the daemon did not answer")
        );
        assert!(
            started.elapsed() < PROBE_CACHE_TTL,
            "nothing was asked again"
        );
        // A shallow probe of the same config is a different question.
        let shallow = HostCapabilities::probed(&config, false);
        assert_eq!(shallow.runtime_ready, None);
    }

    #[test]
    fn one_probe_answers_a_burst_of_launches() {
        // A config of this test's own, so no other launch shares the entry.
        let config = IsolationConfig {
            container: ContainerIsolationConfig {
                image: format!(
                    "cache-probe-{}",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_nanos())
                        .unwrap_or(0)
                ),
                ..Default::default()
            },
            ..Default::default()
        };
        // When the probe kept for this config was taken.
        let kept_at = || {
            PROBE_CACHE
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .as_ref()
                .filter(|(cached, _, _, _)| *cached == config)
                .map(|(_, _, at, _)| *at)
        };
        let first = HostCapabilities::probed(&config, false);
        let at = kept_at().expect("a probe that answered is kept");
        let second = HostCapabilities::probed(&config, false);
        assert_eq!(
            kept_at(),
            Some(at),
            "the launch inside the burst reused the kept probe instead of asking again"
        );
        assert_eq!(first, second);
        // A host that did not answer is never kept: a retry at once asks again.
        let mut silent = host(true, true, true, Some(false));
        assert!(!silent.answered());
        silent.runtime_ready = None;
        assert!(silent.answered());
        silent.runtime_ready = Some(true);
        assert!(silent.answered());
    }

    fn config(image: &str) -> IsolationConfig {
        IsolationConfig {
            untrusted_profile: UntrustedProfile::Container,
            container: ContainerIsolationConfig {
                runtime: ContainerRuntime::Docker,
                image: image.to_string(),
                ..Default::default()
            },
            microvm: Default::default(),
        }
    }

    fn found(path: &str) -> ToolProbe {
        ToolProbe {
            path: Some(PathBuf::from(path)),
            version: Some("version 1".to_string()),
        }
    }

    fn host(docker: bool, bwrap: bool, socat: bool, ready: Option<bool>) -> HostCapabilities {
        HostCapabilities {
            docker: if docker {
                found("/usr/bin/docker")
            } else {
                ToolProbe::missing()
            },
            podman: ToolProbe::missing(),
            bubblewrap: if bwrap {
                found("/usr/bin/bwrap")
            } else {
                ToolProbe::missing()
            },
            socat: if socat {
                found("/usr/bin/socat")
            } else {
                ToolProbe::missing()
            },
            runtime_ready: ready,
            runtime_detail: (ready == Some(false))
                .then(|| "Cannot connect to the Docker daemon".to_string()),
        }
    }

    fn repo(linked: bool) -> trust::Repository {
        trust::Repository {
            workdir: PathBuf::from("/repo"),
            common_dir: PathBuf::from("/repo/.git"),
            linked,
        }
    }

    fn temp_store() -> (std::path::PathBuf, trust::TrustStore) {
        let dir = std::env::temp_dir().join(format!(
            "orbix-isolation-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let store = trust::TrustStore::open(dir.join("repo-trust.json"));
        (dir, store)
    }

    #[test]
    fn every_level_round_trips_through_its_wire_name() {
        for level in IsolationLevel::ALL {
            assert_eq!(IsolationLevel::parse(level.as_str()), Some(level));
        }
        assert_eq!(
            serde_json::to_value(IsolationLevel::AgentSandbox).unwrap(),
            "agent-sandbox"
        );
        assert!(IsolationLevel::parse("inherit").is_none());
        assert_eq!(
            serde_json::to_value(IsolationRequest::Inherit).unwrap(),
            "inherit"
        );
        assert_eq!(IsolationRequest::Inherit.level(), None);
        assert_eq!(
            IsolationRequest::AgentSandbox.level(),
            Some(IsolationLevel::AgentSandbox)
        );
    }

    #[test]
    fn levels_are_ordered_by_strength() {
        assert!(IsolationLevel::None < IsolationLevel::Worktree);
        assert!(IsolationLevel::Worktree < IsolationLevel::AgentSandbox);
        assert!(IsolationLevel::AgentSandbox < IsolationLevel::Container);
        assert!(IsolationLevel::Container < IsolationLevel::Microvm);
    }

    #[test]
    fn worktree_level_needs_a_linked_checkout() {
        let _host = host(false, false, false, None);
        let err = check_pane_checkout(Some(&repo(false)))
            .expect_err("a plain checkout is not an isolated one");
        assert_eq!(err.level, IsolationLevel::Worktree);
        assert!(!err.remedies.is_empty());
        assert!(check_pane_checkout(Some(&repo(true))).is_ok());
        assert!(
            check_pane_checkout(None).is_err(),
            "outside a repository there is no worktree to isolate"
        );
    }

    #[test]
    fn agent_sandbox_is_per_kind_and_per_platform() {
        let full = host(false, true, true, None);
        let config = config("img");
        assert_eq!(
            agent_sandbox(Agent::Codex).map(|sandbox| sandbox.argv),
            Some(vec![
                "--sandbox",
                "workspace-write",
                "--ask-for-approval",
                "never"
            ])
        );
        assert_eq!(
            agent_sandbox(Agent::Claude).map(|sandbox| sandbox.argv[..1].to_vec()),
            Some(vec!["--settings"])
        );
        assert!(agent_sandbox(Agent::Gemini).is_none());
        assert!(agent_sandbox(Agent::Pi).is_none());
        assert!(
            check_level(IsolationLevel::AgentSandbox, Agent::Gemini, &config, &full).is_err(),
            "a kind without a documented sandbox is unavailable"
        );
        let claude_err = check_level(
            IsolationLevel::AgentSandbox,
            Agent::Claude,
            &config,
            &host(false, false, true, None),
        )
        .expect_err("bwrap is missing");
        assert_eq!(claude_err.level, IsolationLevel::AgentSandbox);
        assert!(claude_err.reason.contains("bwrap"));
        assert!(claude_err.remedies[0].contains("bubblewrap"));
        let claude_socat = check_level(
            IsolationLevel::AgentSandbox,
            Agent::Claude,
            &config,
            &host(false, true, false, None),
        )
        .expect_err("socat is missing");
        assert!(claude_socat.reason.contains("socat"));
        if cfg!(any(target_os = "linux", target_os = "macos")) {
            assert!(
                check_level(IsolationLevel::AgentSandbox, Agent::Claude, &config, &full).is_ok()
            );
            assert!(
                check_level(
                    IsolationLevel::AgentSandbox,
                    Agent::Codex,
                    &config,
                    &host(false, false, false, None)
                )
                .is_ok(),
                "Codex needs nothing extra on this platform"
            );
        } else {
            assert!(
                check_level(IsolationLevel::AgentSandbox, Agent::Claude, &config, &full).is_err()
            );
        }
        assert!(sandbox_conflicting_arg(Agent::Codex, "--yolo"));
        assert!(sandbox_conflicting_arg(
            Agent::Codex,
            "--dangerously-bypass-approvals-and-sandbox"
        ));
        assert!(sandbox_conflicting_arg(Agent::Claude, "--settings"));
        assert!(!sandbox_conflicting_arg(Agent::Codex, "--model"));
        assert!(!sandbox_conflicting_arg(Agent::Claude, "--model"));
    }

    #[test]
    fn container_level_needs_an_image_a_runtime_and_a_live_daemon() {
        let capabilities = host(true, false, false, Some(true));
        let no_image = config("  ");
        let err = check_level(
            IsolationLevel::Container,
            Agent::Codex,
            &no_image,
            &capabilities,
        )
        .expect_err("image is required");
        assert!(err.reason.contains("image"));
        assert_eq!(
            err.remedies,
            ["set [isolation.container] image in config.toml"]
        );

        let configured = config("orbix-agent:1");
        assert!(check_level(
            IsolationLevel::Container,
            Agent::Codex,
            &configured,
            &capabilities
        )
        .is_ok());
        let missing_runtime = check_level(
            IsolationLevel::Container,
            Agent::Codex,
            &configured,
            &host(false, false, false, None),
        )
        .expect_err("docker is missing");
        assert_eq!(missing_runtime.reason, "docker is not on PATH");
        assert_eq!(
            missing_runtime.remedies,
            ["install docker, or switch [isolation.container] runtime to podman"]
        );
        let daemon_down = check_level(
            IsolationLevel::Container,
            Agent::Codex,
            &configured,
            &host(true, false, false, Some(false)),
        )
        .expect_err("the daemon is down");
        assert_eq!(
            daemon_down.reason,
            "docker info failed: Cannot connect to the Docker daemon"
        );
        assert!(daemon_down.remedies[0].contains("start the runtime"));
    }

    #[test]
    fn microvm_level_needs_a_configured_launcher() {
        let host = host(false, false, false, None);
        let mut config = config("orbix-agent:1");
        let err = check_level(IsolationLevel::Microvm, Agent::Codex, &config, &host)
            .expect_err("no launcher");
        assert!(err.reason.contains("microvm"));
        // A launcher that is not on PATH is refused by name.
        config.microvm.command = "orbix-microvm-launcher".to_string();
        let err = check_level(IsolationLevel::Microvm, Agent::Codex, &config, &host)
            .expect_err("launcher missing");
        assert_eq!(err.reason, "orbix-microvm-launcher is not on PATH");
        assert!(err.remedies[0].contains("[isolation.microvm] command"));
        // The container image is shared with the microVM launcher.
        config.microvm.command = "sh".to_string();
        config.container.image = String::new();
        let err = check_level(IsolationLevel::Microvm, Agent::Codex, &config, &host)
            .expect_err("image still required");
        assert!(err.reason.contains("image"));
    }

    #[test]
    fn inherit_takes_the_repository_requirement_and_lower_levels_are_refused() {
        let (_dir, store) = temp_store();
        let repository = repo(false);
        let config = config("img");
        // Unknown repositories are trusted: inherit is none.
        assert_eq!(
            resolve_level(
                IsolationRequest::Inherit,
                Some(&repository),
                &config,
                &store
            )
            .unwrap(),
            (IsolationLevel::None, IsolationSource::Inherit)
        );
        store.mark(&repository, true).unwrap();
        assert_eq!(
            resolve_level(
                IsolationRequest::Inherit,
                Some(&repository),
                &config,
                &store
            )
            .unwrap(),
            (IsolationLevel::Container, IsolationSource::Inherit)
        );
        assert_eq!(
            resolve_level(
                IsolationRequest::Container,
                Some(&repository),
                &config,
                &store
            )
            .unwrap(),
            (IsolationLevel::Container, IsolationSource::Explicit)
        );
        assert!(
            resolve_level(
                IsolationRequest::Microvm,
                Some(&repository),
                &config,
                &store
            )
            .is_ok(),
            "a stronger level than required is fine"
        );
        let lower = resolve_level(
            IsolationRequest::Worktree,
            Some(&repository),
            &config,
            &store,
        )
        .expect_err("worktree is below the requirement");
        assert_eq!(lower.level, IsolationLevel::Container);
        assert!(lower.reason.contains("untrusted"));
        assert_eq!(lower.remedies[0], "pass --isolation container");
        assert!(lower.remedies[1].contains("orbix repo trust"));
        // Outside a repository nothing is required.
        assert_eq!(
            resolve_level(IsolationRequest::None, None, &config, &store).unwrap(),
            (IsolationLevel::None, IsolationSource::Explicit)
        );
        // Trusting again lowers the requirement.
        store.mark(&repository, false).unwrap();
        assert_eq!(
            resolve_level(IsolationRequest::None, Some(&repository), &config, &store).unwrap(),
            (IsolationLevel::None, IsolationSource::Explicit)
        );
    }

    #[test]
    fn status_reports_every_level_tool_and_the_repository() {
        let (dir, store) = temp_store();
        let repository = trust::Repository {
            workdir: dir.clone(),
            common_dir: dir.clone(),
            linked: false,
        };
        store.mark(&repository, true).unwrap();
        let config = config("orbix-agent:1");
        let host = host(false, true, true, None);
        let status = status_with(&dir, &config, &store, &host, Some(&repository));
        assert_eq!(status.levels.len(), 5);
        assert!(status.levels[0].available && status.levels[1].available);
        assert_eq!(
            status.levels[2].available,
            cfg!(any(target_os = "linux", target_os = "macos")),
            "Claude Code's sandbox needs bwrap and socat on Linux only"
        );
        assert_eq!(
            status.levels[3].refusal.as_ref().map(|r| r.reason.as_str()),
            Some("docker is not on PATH")
        );
        assert!(
            status.levels[4].refusal.is_some(),
            "microvm has no launcher"
        );
        let names: Vec<&str> = status
            .agent_sandboxes
            .iter()
            .map(|k| k.kind.as_str())
            .collect();
        assert_eq!(names, ["claude", "codex"]);
        assert_eq!(status.tools.len(), 4);
        assert_eq!(status.tools[0].state, "missing");
        assert_eq!(status.tools[2].state, "found");
        assert_eq!(status.untrusted_profile, IsolationLevel::Container);
        assert_eq!(status.repository.trust, "untrusted");
        assert_eq!(status.repository.required_level, IsolationLevel::Container);
        assert_eq!(status.container_image.as_deref(), Some("orbix-agent:1"));
        assert_eq!(status.container_runtime.as_deref(), Some("docker"));
        assert_eq!(status.microvm_command, None);
    }

    #[test]
    fn a_conflicting_flag_counts_in_every_form_it_takes_a_value() {
        use crate::detect::Agent;
        // `--flag=value` is the same flag as `--flag value`.
        for arg in [
            "--settings",
            "--settings={\"sandbox\":{\"enabled\":false}}",
            "--dangerously-skip-permissions",
        ] {
            assert!(
                sandbox_conflicting_arg(Agent::Claude, arg),
                "{arg:?} switches Claude Code's sandbox off"
            );
        }
        for arg in [
            "--sandbox=danger-full-access",
            "-s",
            "-sdanger-full-access",
            "--ask-for-approval=never",
            "-a",
            "-anever",
            "--dangerously-bypass-approvals-and-sandbox",
            "--yolo",
            "--full-auto",
            // Codex's config overrides and profiles carry sandbox and approval
            // settings, so they are refused whole.
            "-c",
            "-c=sandbox_mode=danger-full-access",
            "-csandbox_mode=danger-full-access",
            "--config",
            "--config=approval_policy=never",
            "--profile",
            "--profile=yolo",
            "-p",
            "-pyolo",
        ] {
            assert!(
                sandbox_conflicting_arg(Agent::Codex, arg),
                "{arg:?} weakens Codex's sandbox"
            );
        }
        // Everything else is the caller's to pass.
        for arg in [
            "--model",
            "--model=opus",
            "resume",
            "sess-1",
            "--verbose",
            "--sandbox-policy", // not `--sandbox`
            "--po",             // a longer short flag is not `-p`
        ] {
            assert!(
                !sandbox_conflicting_arg(Agent::Codex, arg),
                "{arg:?} is an ordinary Codex argument"
            );
            assert!(
                !sandbox_conflicting_arg(Agent::Claude, arg),
                "{arg:?} is an ordinary Claude Code argument"
            );
        }
        assert_eq!(flag_name("--settings={}"), "--settings");
        assert_eq!(flag_name("-anever"), "-a");
        assert_eq!(flag_name("resume"), "resume");
    }

    #[test]
    fn split_command_honors_double_quotes() {
        assert_eq!(
            split_command("  /opt/vm run \"--user me\"  "),
            vec!["/opt/vm", "run", "--user me"]
        );
        assert!(split_command("").is_empty());
        assert_eq!(
            container_launcher(
                &IsolationConfig {
                    microvm: MicrovmConfig {
                        command: "kata run".to_string()
                    },
                    ..Default::default()
                },
                IsolationLevel::Microvm
            ),
            vec!["kata", "run"]
        );
    }
}
