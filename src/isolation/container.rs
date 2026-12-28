//! The container profile: how `docker run`, `podman run`, or the configured microVM
//! launcher wraps an agent launch, how the containers Orbix starts are labelled, and
//! how they are listed and removed. Every container carries the pane it was started
//! for, the Orbix session that started it, and a per-launch nonce, so a removal by
//! label can never reach a container another launch owns.

use std::path::Path;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::noninteractive_process::command;

pub(crate) const ISOLATION_LABEL: &str = "dev.orbix.isolation";
pub(crate) const SESSION_LABEL: &str = "dev.orbix.session";
pub(crate) const LAUNCH_LABEL: &str = "dev.orbix.launch";
/// Where the repository is mounted inside the container.
pub(crate) const CONTAINER_WORKDIR: &str = "/work";
/// One line per container: its id, a tab, and the launch nonce it was started for.
const LIST_FORMAT: &str = "{{.ID}}\t{{.Label \"dev.orbix.launch\"}}";
const RUNTIME_TIMEOUT: Duration = Duration::from_secs(10);

/// The container Orbix wrapped one pane's launch in. It lives on the pane's terminal
/// until the pane is gone, whatever the agent inside does, and crosses a live
/// handoff with the pane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ContainerHandle {
    /// The launcher command: the runtime's name, or the microVM command split into words.
    pub launcher: Vec<String>,
    /// The public pane id the container was started for.
    pub pane_id: String,
    /// The Orbix session key, shared by every container of this server.
    pub session: String,
    /// A nonce unique to this launch.
    pub launch: String,
}

/// Everything the wrapper line is built from.
pub(crate) struct WrapSpec<'a> {
    pub launcher: &'a [String],
    pub pane_id: &'a str,
    pub session: &'a str,
    pub launch: &'a str,
    /// Host path mounted at `/work`.
    pub repo: &'a Path,
    pub image: &'a str,
    pub network_none: bool,
    pub read_only: bool,
    /// `-e NAME=VALUE`: what Orbix would otherwise set on the host for the agent.
    pub env: &'a [(String, String)],
    /// `-e NAME`: host variables the runtime forwards by name.
    pub passthrough: &'a [String],
    /// An identity slot directory, mounted at its own path so the agent finds it inside.
    pub slot_dir: Option<&'a Path>,
    pub agent_argv: &'a [String],
}

/// `<launcher> run --rm -it --label … -v <repo>:/work -w /work [--network none] [-e …] <image> <agent argv>`.
pub(crate) fn wrap_argv(spec: &WrapSpec<'_>) -> Vec<String> {
    let mut argv: Vec<String> = Vec::with_capacity(32 + spec.agent_argv.len());
    argv.extend_from_slice(spec.launcher);
    for word in ["run", "--rm", "-it"] {
        argv.push(word.to_string());
    }
    for (label, value) in [
        (ISOLATION_LABEL, spec.pane_id),
        (SESSION_LABEL, spec.session),
        (LAUNCH_LABEL, spec.launch),
    ] {
        argv.push("--label".to_string());
        argv.push(format!("{label}={value}"));
    }
    argv.push("-v".to_string());
    argv.push(format!(
        "{}:{CONTAINER_WORKDIR}{}",
        spec.repo.display(),
        if spec.read_only { ":ro" } else { "" }
    ));
    if let Some(slot_dir) = spec.slot_dir {
        argv.push("-v".to_string());
        argv.push(format!("{}:{}", slot_dir.display(), slot_dir.display()));
    }
    argv.push("-w".to_string());
    argv.push(CONTAINER_WORKDIR.to_string());
    if spec.network_none {
        argv.push("--network".to_string());
        argv.push("none".to_string());
    }
    for name in spec.passthrough {
        argv.push("-e".to_string());
        argv.push(name.clone());
    }
    for (name, value) in spec.env {
        argv.push("-e".to_string());
        argv.push(format!("{name}={value}"));
    }
    argv.push(spec.image.to_string());
    argv.extend_from_slice(spec.agent_argv);
    argv
}

/// One container the launcher listed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LabelledContainer {
    pub id: String,
    /// Empty when the launcher did not report the launch label.
    pub launch: String,
}

fn launcher_args(launcher: &[String], tail: &[&str]) -> Vec<String> {
    let mut argv: Vec<String> = Vec::with_capacity(launcher.len() + tail.len());
    argv.extend_from_slice(launcher);
    argv.extend(tail.iter().map(|word| (*word).to_string()));
    argv
}

/// Runs the launcher with `tail` and returns its output; a launcher that does not
/// answer within the runtime timeout is killed and reported as an error.
pub(crate) fn run_launcher(
    launcher: &[String],
    tail: &[&str],
    timeout: Duration,
) -> std::io::Result<std::process::Output> {
    let argv = launcher_args(launcher, tail);
    let Some(program) = argv.first() else {
        return Err(std::io::Error::other("isolation launcher is empty"));
    };
    let mut process = command(program);
    process
        .args(&argv[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped());
    super::run_with_timeout(&mut process, timeout)
}

/// Whether the runtime answers `info`, which the container profile checks before every
/// launch. `Ok((false, stderr))` when it answers with a failure.
pub(crate) fn runtime_info(launcher: &[String]) -> std::io::Result<(bool, String)> {
    let output = run_launcher(launcher, &["info"], RUNTIME_TIMEOUT)?;
    let detail = first_line(&output.stderr);
    Ok((output.status.success(), detail))
}

/// Every container this Orbix session labelled, whether running or exited.
pub(crate) fn list_session_containers(
    launcher: &[String],
    session: &str,
) -> std::io::Result<Vec<LabelledContainer>> {
    let output = run_launcher(
        launcher,
        &[
            "ps",
            "--all",
            "--filter",
            &format!("label={SESSION_LABEL}={session}"),
            "--format",
            LIST_FORMAT,
        ],
        RUNTIME_TIMEOUT,
    )?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "listing containers failed: {}",
            first_line(&output.stderr)
        )));
    }
    Ok(parse_list(&String::from_utf8_lossy(&output.stdout)))
}

/// The ids of the containers one launch owns.
pub(crate) fn container_ids(handle: &ContainerHandle) -> std::io::Result<Vec<String>> {
    let output = run_launcher(
        &handle.launcher,
        &[
            "ps",
            "--all",
            "--filter",
            &format!("label={SESSION_LABEL}={}", handle.session),
            "--filter",
            &format!("label={ISOLATION_LABEL}={}", handle.pane_id),
            "--filter",
            &format!("label={LAUNCH_LABEL}={}", handle.launch),
            "--format",
            "{{.ID}}",
        ],
        RUNTIME_TIMEOUT,
    )?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "listing containers failed: {}",
            first_line(&output.stderr)
        )));
    }
    let ids = String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .map(str::to_string)
        .collect::<Vec<_>>();
    Ok(ids)
}

/// Containers of this session whose launch is not in `live`: the garbage a server
/// start collects, since a restored pane owns no container.
pub(crate) fn stale_containers(
    launcher: &[String],
    session: &str,
    live: &std::collections::BTreeSet<String>,
) -> std::io::Result<Vec<LabelledContainer>> {
    Ok(list_session_containers(launcher, session)?
        .into_iter()
        .filter(|container| !live.contains(&container.launch))
        .collect())
}

/// Removes every container in `containers` with one `<launcher> rm -f`.
pub(crate) fn remove_containers(
    launcher: &[String],
    ids: &[String],
) -> std::io::Result<std::process::Output> {
    let tail: Vec<&str> = std::iter::once("rm")
        .chain(std::iter::once("-f"))
        .chain(ids.iter().map(String::as_str))
        .collect();
    let output = run_launcher(launcher, &tail, RUNTIME_TIMEOUT)?;
    if !output.status.success() {
        return Err(std::io::Error::other(format!(
            "removing containers failed: {}",
            first_line(&output.stderr)
        )));
    }
    Ok(output)
}

fn parse_list(text: &str) -> Vec<LabelledContainer> {
    text.lines()
        .filter_map(|line| {
            let (id, launch) = line.split_once('\t')?;
            let id = id.trim();
            (!id.is_empty()).then(|| LabelledContainer {
                id: id.to_string(),
                launch: launch.trim().to_string(),
            })
        })
        .collect()
}

fn first_line(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes)
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string()
}

/// The Orbix session every container of this server is labelled with: the name of an
/// explicitly selected session, else a digest of the socket path override, else the
/// default session, the same key the mail spool lives under.
pub(crate) fn session_key() -> String {
    let session = crate::session::explicit_session_requested()
        .then(crate::session::active_name)
        .flatten();
    let socket_override = std::env::var(crate::api::SOCKET_PATH_ENV_VAR).ok();
    crate::app::mail_spool::session_dir_name(session.as_deref(), socket_override.as_deref())
}

/// A nonce unique to one launch: the server pid, the time, and a counter.
pub(crate) fn next_launch() -> String {
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};

    static NEXT: AtomicU64 = AtomicU64::new(1);
    let stamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let counter = NEXT.fetch_add(1, Ordering::Relaxed);
    format!("{:x}-{:x}-{counter:x}", std::process::id(), stamp)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn launcher() -> Vec<String> {
        vec!["docker".to_string()]
    }

    #[test]
    fn wrap_argv_builds_the_docker_run_line_in_order() {
        let env = vec![("ANTHROPIC_API_KEY".to_string(), "k".to_string())];
        let passthrough = vec!["DOCKER_CERT_PATH".to_string()];
        let slot = Path::new("/home/u/.config/orbix/slots/claude/work");
        let agent = vec![
            "claude".to_string(),
            "--model".to_string(),
            "opus".to_string(),
        ];
        let argv = wrap_argv(&WrapSpec {
            launcher: &launcher(),
            pane_id: "w1:p2",
            session: "default",
            launch: "abc",
            repo: Path::new("/home/u/repo with space"),
            image: "orbix-agent:1",
            network_none: true,
            read_only: true,
            env: &env,
            passthrough: &passthrough,
            slot_dir: Some(slot),
            agent_argv: &agent,
        });
        let expected: Vec<String> = [
            "docker",
            "run",
            "--rm",
            "-it",
            "--label",
            "dev.orbix.isolation=w1:p2",
            "--label",
            "dev.orbix.session=default",
            "--label",
            "dev.orbix.launch=abc",
            "-v",
            "/home/u/repo with space:/work:ro",
            "-v",
            "/home/u/.config/orbix/slots/claude/work:/home/u/.config/orbix/slots/claude/work",
            "-w",
            "/work",
            "--network",
            "none",
            "-e",
            "DOCKER_CERT_PATH",
            "-e",
            "ANTHROPIC_API_KEY=k",
            "orbix-agent:1",
            "claude",
            "--model",
            "opus",
        ]
        .iter()
        .map(|word| (*word).to_string())
        .collect();
        assert_eq!(argv, expected);
    }

    #[test]
    fn wrap_argv_leaves_the_network_and_the_mount_at_the_runtime_defaults() {
        let agent = vec!["codex".to_string()];
        let argv = wrap_argv(&WrapSpec {
            launcher: &launcher(),
            pane_id: "w1:p1",
            session: "default",
            launch: "d",
            repo: Path::new("/repo"),
            image: "img",
            network_none: false,
            read_only: false,
            env: &[],
            passthrough: &[],
            slot_dir: None,
            agent_argv: &agent,
        });
        assert!(!argv.iter().any(|word| word == "--network"));
        assert!(argv.iter().any(|word| word == "/repo:/work"));
        assert_eq!(argv.last().map(String::as_str), Some("codex"));
    }

    #[test]
    fn the_wrapper_line_is_quoted_for_posix_and_powershell_shells() {
        let agent = vec![
            "claude".to_string(),
            "--model".to_string(),
            "opus x".to_string(),
        ];
        let argv = wrap_argv(&WrapSpec {
            launcher: &launcher(),
            pane_id: "w1:p2",
            session: "default",
            launch: "abc",
            repo: Path::new("/home/u/repo's"),
            image: "orbix-agent:1",
            network_none: true,
            read_only: false,
            env: &[],
            passthrough: &[],
            slot_dir: None,
            agent_argv: &agent,
        });
        let posix = crate::platform::interactive_shell_command(&argv, "bash", None).unwrap();
        assert_eq!(
            posix,
            "docker run --rm -it --label dev.orbix.isolation=w1:p2 --label dev.orbix.session=default --label dev.orbix.launch=abc -v '/home/u/repo'\\''s:/work' -w /work --network none orbix-agent:1 claude --model 'opus x'"
        );
        // PowerShell quotes words that start with `-` and doubles apostrophes.
        let powershell = crate::platform::interactive_shell_command(&argv, "pwsh", None).unwrap();
        let powershell_prefix = "docker run '--rm' '-it' '--label' dev.orbix.isolation=w1:p2 '--label' dev.orbix.session=default '--label' dev.orbix.launch=abc '-v' '/home/u/repo''s:/work' '-w' /work '--network' none orbix-agent:1 claude '--model' 'opus x'";
        assert!(
            powershell.contains(powershell_prefix),
            "powershell: {powershell}"
        );
    }

    #[test]
    fn parse_list_keeps_the_launch_label_with_its_container() {
        let parsed = parse_list("id1\tlaunch-1\nid2\t\n  \nid3\tlaunch-3\n");
        assert_eq!(
            parsed,
            vec![
                LabelledContainer {
                    id: "id1".into(),
                    launch: "launch-1".into()
                },
                LabelledContainer {
                    id: "id2".into(),
                    launch: String::new()
                },
                LabelledContainer {
                    id: "id3".into(),
                    launch: "launch-3".into()
                },
            ]
        );
    }

    #[test]
    fn launch_nonces_never_repeat() {
        let first = next_launch();
        let second = next_launch();
        assert_ne!(first, second);
        assert!(first.starts_with(&format!("{:x}-", std::process::id())));
    }
}
