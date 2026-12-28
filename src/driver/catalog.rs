//! The structured-driver catalog and the tier ladder.
//!
//! A structured driver is a way to run an agent that Orbix talks to with a
//! protocol instead of a keyboard: ACP (the Agent Client Protocol, JSON-RPC
//! over the adapter's stdio) first, then the agent's own native protocol, then
//! the plain PTY. Every entry is a command the agent's own documentation
//! publishes; nothing here guesses an adapter's flags. [`negotiate`] walks the
//! ladder for one launch and says which tier it got, or why a tier it was
//! asked for explicitly cannot run.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::detect::Agent;

/// The tier a launch ended up on. PTY is the fallback: the agent's terminal
/// UI, driven with keystrokes and read from the screen.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "lowercase")]
pub enum DriverTier {
    Pty,
    Acp,
    Native,
}

impl DriverTier {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Pty => "pty",
            Self::Acp => "acp",
            Self::Native => "native",
        }
    }

    /// The tier a snapshot or a `--tier` value spells, or `None` for any other word.
    pub(crate) fn from_wire(value: &str) -> Option<Self> {
        Some(match value {
            "pty" => Self::Pty,
            "acp" => Self::Acp,
            "native" => Self::Native,
            _ => return None,
        })
    }

    /// Whether a session of this tier can be resumed after a restart.
    pub(crate) fn supports_resume(self) -> bool {
        matches!(self, Self::Acp | Self::Native)
    }
}

/// What a caller asked for with `--driver`: `auto` takes ACP when the kind
/// has an adapter that is runnable, else the native protocol when the kind has
/// one, else PTY.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum DriverPreference {
    #[default]
    Auto,
    Acp,
    Native,
    Pty,
}

/// One catalog command: the adapter's argv, and for `npx`-backed entries the
/// package the program downloads on first use.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DriverCommand {
    pub argv: &'static [&'static str],
    /// The npm package an `npx` entry runs, which `auto` only picks once it is
    /// installed, so a default spawn never downloads anything.
    pub package: Option<&'static str>,
}

/// Where the executable of a command was found, and for `npx` entries whether
/// the package is already on disk.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Availability {
    Runnable {
        program: PathBuf,
    },
    /// The command's program is not on `PATH`.
    ProgramMissing,
    /// The program is on `PATH` but the `npx` package was never installed;
    /// an explicit `--driver` still runs it and lets `npx` fetch it.
    PackageNotInstalled,
}

impl Availability {
    pub(crate) fn is_runnable(&self) -> bool {
        matches!(self, Self::Runnable { .. })
    }
}

/// The documented ACP command of a kind, when it has one.
///
/// - Claude: `npx -y @agentclientprotocol/claude-agent-acp` (the ACP registry's
///   `claude-acp` entry; `@zed-industries/claude-code-acp` was renamed to it).
/// - Codex: `npx -y @agentclientprotocol/codex-acp` (the registry's `codex-acp`
///   entry and the adapter's README).
/// - Gemini: `gemini --acp` (Gemini CLI's "ACP mode" documentation;
///   `--experimental-acp` is the deprecated spelling of the same flag).
pub(crate) fn acp_command(kind: Agent) -> Option<DriverCommand> {
    let (argv, package) = match kind {
        Agent::Claude => (
            &["npx", "-y", "@agentclientprotocol/claude-agent-acp"][..],
            Some("@agentclientprotocol/claude-agent-acp"),
        ),
        Agent::Codex => (
            &["npx", "-y", "@agentclientprotocol/codex-acp"][..],
            Some("@agentclientprotocol/codex-acp"),
        ),
        Agent::Gemini => (&["gemini", "--acp"][..], None),
        _ => return None,
    };
    Some(DriverCommand { argv, package })
}

/// The documented native-protocol command of a kind: Claude Code's headless
/// streaming mode, `claude -p --output-format stream-json --input-format
/// stream-json --verbose`, which reads prompts as JSON lines from stdin and
/// answers with JSON lines on stdout; `--model` and `--resume <session-id>`
/// are its own flags.
pub(crate) fn native_command(kind: Agent) -> Option<DriverCommand> {
    match kind {
        Agent::Claude => Some(DriverCommand {
            argv: &[
                "claude",
                "-p",
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json",
                "--verbose",
            ],
            package: None,
        }),
        _ => None,
    }
}

/// The catalog entry of one tier for one kind.
pub(crate) fn command_for(kind: Agent, tier: DriverTier) -> Option<DriverCommand> {
    match tier {
        DriverTier::Pty => None,
        DriverTier::Acp => acp_command(kind),
        DriverTier::Native => native_command(kind),
    }
}

/// What a tier offers a caller, as `AgentInfo.driver.capabilities` reports it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct DriverCapabilities {
    /// The agent asks for permission over the protocol and Orbix answers it
    /// through the approvals queue.
    pub permissions: bool,
    /// A saved session id resumes the conversation after a restart.
    pub resume: bool,
    /// The tier reports usage and cost events.
    pub cost: bool,
}

impl DriverCapabilities {
    pub(crate) fn for_tier(tier: DriverTier) -> Self {
        match tier {
            // The screen is the only channel: approvals are read from it and
            // answered with keys, and nothing reports a session or a cost.
            DriverTier::Pty => Self {
                permissions: false,
                resume: false,
                cost: false,
            },
            // `session/request_permission` is part of ACP; `loadSession` is
            // advertised per agent, so `resume` is refined at the handshake;
            // token usage and cost arrive as `token_usage`/`usage_update`
            // updates when the agent sends them.
            DriverTier::Acp => Self {
                permissions: true,
                resume: true,
                cost: true,
            },
            // Headless Claude Code denies a tool that needs approval; it
            // resumes with `--resume` and reports `total_cost_usd`.
            DriverTier::Native => Self {
                permissions: false,
                resume: true,
                cost: true,
            },
        }
    }
}

/// The resume plan of a restored driver pane: the agent kind to resume, and
/// the bridge line that does it, spelled as `orbix driver run` takes it (the
/// deferred resume types that line into the pane with this server's
/// injections, see `agent_resume_command`).
pub(crate) fn resume_plan(
    kind: Agent,
    tier: DriverTier,
    session_id: &str,
) -> Option<crate::agent_resume::AgentResumePlan> {
    if !tier.supports_resume() {
        return None;
    }
    let label = crate::detect::agent_label(kind);
    Some(crate::agent_resume::AgentResumePlan {
        agent: label.to_owned(),
        argv: vec![
            "orbix".into(),
            "driver".into(),
            "run".into(),
            "--kind".into(),
            label.into(),
            "--tier".into(),
            tier.as_str().into(),
            "--resume".into(),
            session_id.to_owned(),
        ],
        dedupe_key: format!("orbix:driver\0{}\0{session_id}", tier.as_str()),
    })
}

/// The first executable of `command` on `PATH`, or `None`.
pub(crate) fn find_program(program: &str, path: &OsStr) -> Option<PathBuf> {
    std::env::split_paths(path)
        .filter(|dir| !dir.as_os_str().is_empty())
        .find_map(|dir| {
            crate::integration::command_path_candidates(&dir, program)
                .into_iter()
                .find(|candidate| crate::integration::executable_file_exists(candidate))
        })
}

/// The directories `npx` may already hold `package` in: the global tree next
/// to the `npx` on `PATH` (`<prefix>/lib/node_modules` on Unix,
/// `<prefix>/node_modules` on Windows) and its cache under
/// `<home>/.npm/_npx/<hash>/node_modules`.
fn package_installed(package: &str, npx: &Path, home: Option<&Path>) -> bool {
    let mut roots: Vec<PathBuf> = Vec::new();
    // `<prefix>/bin/npx` on Unix; `<prefix>/npx.cmd` on Windows.
    let bin_dir = npx.parent();
    if bin_dir
        .and_then(Path::file_name)
        .is_some_and(|name| name == "bin")
    {
        if let Some(prefix) = bin_dir.and_then(Path::parent) {
            roots.push(prefix.join("lib").join("node_modules"));
        }
    } else if let Some(prefix) = bin_dir {
        roots.push(prefix.join("node_modules"));
    }
    if let Some(home) = home {
        let cache = home.join(".npm").join("_npx");
        if let Ok(entries) = std::fs::read_dir(&cache) {
            roots.extend(
                entries
                    .filter_map(Result::ok)
                    .map(|entry| entry.path().join("node_modules")),
            );
        }
    }
    roots
        .iter()
        .any(|root| root.join(package).join("package.json").is_file())
}

/// Whether `command` can start here and now.
///
/// `path` is the `PATH` the adapter is looked up on and `home` the user's home
/// directory for the `npx` cache; both come from the server's environment,
/// which the pane shell inherits.
pub(crate) fn availability(
    command: &DriverCommand,
    path: &OsStr,
    home: Option<&Path>,
) -> Availability {
    let Some(program) = command.argv.first() else {
        return Availability::ProgramMissing;
    };
    let Some(found) = find_program(program, path) else {
        return Availability::ProgramMissing;
    };
    match command.package {
        Some(package) if *program == "npx" && !package_installed(package, &found, home) => {
            Availability::PackageNotInstalled
        }
        _ => Availability::Runnable { program: found },
    }
}

/// Why a launch cannot take a tier; the spawn fails with `driver_unavailable`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum DriverUnavailable {
    /// The kind has no command for that tier.
    NoDriver {
        kind: &'static str,
        tier: DriverTier,
    },
    /// The kind has the command, but its program is not on `PATH`.
    ProgramMissing {
        kind: &'static str,
        tier: DriverTier,
    },
}

impl DriverUnavailable {
    pub(crate) fn message(&self) -> String {
        match self {
            Self::NoDriver { kind, tier } => format!(
                "agent kind {kind} has no {} driver; pass --driver pty or another tier",
                tier.as_str()
            ),
            Self::ProgramMissing { kind, tier } => format!(
                "the {} driver of agent kind {kind} needs a program that is not on PATH",
                tier.as_str()
            ),
        }
    }
}

/// The result of the ladder for one launch.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Negotiated {
    pub tier: DriverTier,
    pub command: Option<DriverCommand>,
}

/// Walks the tier ladder for `kind`.
///
/// `auto` takes ACP when the kind has an adapter that is runnable, else its
/// native protocol when that is runnable, else PTY. ACP has no model flag, so
/// `auto` with a model skips it. `acp` and `native` refuse with
/// [`DriverUnavailable`] instead of falling back; `pty` never fails.
pub(crate) fn negotiate(
    kind: Agent,
    preference: DriverPreference,
    wants_model: bool,
    path: &OsStr,
    home: Option<&Path>,
) -> Result<Negotiated, DriverUnavailable> {
    let label = crate::detect::agent_label(kind);
    let explicit = |tier: DriverTier| -> Result<DriverCommand, DriverUnavailable> {
        let command =
            command_for(kind, tier).ok_or(DriverUnavailable::NoDriver { kind: label, tier })?;
        match availability(&command, path, home) {
            Availability::Runnable { .. } | Availability::PackageNotInstalled => Ok(command),
            Availability::ProgramMissing => {
                Err(DriverUnavailable::ProgramMissing { kind: label, tier })
            }
        }
    };
    let auto_tier = |tier: DriverTier| -> Option<DriverCommand> {
        let command = command_for(kind, tier)?;
        availability(&command, path, home)
            .is_runnable()
            .then_some(command)
    };
    match preference {
        DriverPreference::Pty => Ok(Negotiated {
            tier: DriverTier::Pty,
            command: None,
        }),
        DriverPreference::Acp => explicit(DriverTier::Acp).map(|command| Negotiated {
            tier: DriverTier::Acp,
            command: Some(command),
        }),
        DriverPreference::Native => explicit(DriverTier::Native).map(|command| Negotiated {
            tier: DriverTier::Native,
            command: Some(command),
        }),
        DriverPreference::Auto => {
            if !wants_model {
                if let Some(command) = auto_tier(DriverTier::Acp) {
                    return Ok(Negotiated {
                        tier: DriverTier::Acp,
                        command: Some(command),
                    });
                }
            }
            if let Some(command) = auto_tier(DriverTier::Native) {
                return Ok(Negotiated {
                    tier: DriverTier::Native,
                    command: Some(command),
                });
            }
            Ok(Negotiated {
                tier: DriverTier::Pty,
                command: None,
            })
        }
    }
}

#[cfg(test)]
mod tests {
    use std::ffi::OsString;

    use super::*;
    use crate::driver::BridgeOptions;

    /// `<base>/bin/<program>`, an executable script, and the directory it is in.
    fn bin_with(base: &Path, program: &str) -> PathBuf {
        let bin = base.join("bin");
        std::fs::create_dir_all(&bin).unwrap();
        let file = bin.join(program);
        std::fs::write(&file, "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        bin
    }

    fn executable(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        #[cfg(not(unix))]
        let _ = path;
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "orbix-driver-catalog-{}-{name}",
            std::process::id()
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn catalog_lists_documented_commands_only() {
        assert_eq!(
            acp_command(Agent::Claude).unwrap().argv,
            &["npx", "-y", "@agentclientprotocol/claude-agent-acp"]
        );
        assert_eq!(
            acp_command(Agent::Codex).unwrap().argv,
            &["npx", "-y", "@agentclientprotocol/codex-acp"]
        );
        assert_eq!(
            acp_command(Agent::Gemini).unwrap().argv,
            &["gemini", "--acp"]
        );
        assert!(acp_command(Agent::Pi).is_none());
        assert_eq!(
            native_command(Agent::Claude).unwrap().argv,
            &[
                "claude",
                "-p",
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json",
                "--verbose"
            ]
        );
        assert!(native_command(Agent::Codex).is_none());
        assert!(command_for(Agent::Claude, DriverTier::Pty).is_none());
    }

    #[test]
    fn capabilities_follow_the_tier() {
        assert_eq!(
            DriverCapabilities::for_tier(DriverTier::Pty),
            DriverCapabilities {
                permissions: false,
                resume: false,
                cost: false
            }
        );
        let acp = DriverCapabilities::for_tier(DriverTier::Acp);
        assert!(acp.permissions && acp.resume && acp.cost);
        let native = DriverCapabilities::for_tier(DriverTier::Native);
        assert!(!native.permissions && native.resume && native.cost);
        assert!(!DriverTier::Pty.supports_resume());
        assert!(DriverTier::Acp.supports_resume() && DriverTier::Native.supports_resume());
    }

    #[test]
    fn auto_prefers_acp_then_native_then_pty() {
        let base = temp_dir("ladder");
        let empty = OsString::new();

        // Nothing on PATH: every kind falls back to the PTY.
        for kind in [Agent::Claude, Agent::Codex, Agent::Gemini, Agent::Pi] {
            assert_eq!(
                negotiate(kind, DriverPreference::Auto, false, &empty, None)
                    .unwrap()
                    .tier,
                DriverTier::Pty
            );
        }

        // `gemini` alone is its ACP adapter; `claude` alone is its native tier;
        // `npx` without the package installed does not count for `auto`.
        bin_with(&base, "gemini");
        bin_with(&base, "claude");
        bin_with(&base, "npx");
        let path: OsString = std::env::join_paths([base.join("bin")]).unwrap();
        let home = base.join("home");
        std::fs::create_dir_all(&home).unwrap();
        assert_eq!(
            negotiate(
                Agent::Gemini,
                DriverPreference::Auto,
                false,
                &path,
                Some(&home)
            )
            .unwrap()
            .tier,
            DriverTier::Acp
        );
        assert_eq!(
            negotiate(
                Agent::Claude,
                DriverPreference::Auto,
                false,
                &path,
                Some(&home)
            )
            .unwrap()
            .tier,
            DriverTier::Native
        );
        assert_eq!(
            negotiate(
                Agent::Codex,
                DriverPreference::Auto,
                false,
                &path,
                Some(&home)
            )
            .unwrap()
            .tier,
            DriverTier::Pty
        );
        assert_eq!(
            negotiate(Agent::Pi, DriverPreference::Auto, false, &path, Some(&home))
                .unwrap()
                .tier,
            DriverTier::Pty
        );
        // A model skips the tier that cannot take one.
        assert_eq!(
            negotiate(
                Agent::Gemini,
                DriverPreference::Auto,
                true,
                &path,
                Some(&home)
            )
            .unwrap()
            .tier,
            DriverTier::Pty
        );

        // Once the npx package is cached, ACP is the first pick.
        let cached = home
            .join(".npm")
            .join("_npx")
            .join("abc123")
            .join("node_modules")
            .join("@agentclientprotocol")
            .join("claude-agent-acp");
        std::fs::create_dir_all(&cached).unwrap();
        std::fs::write(cached.join("package.json"), "{}").unwrap();
        assert_eq!(
            negotiate(
                Agent::Claude,
                DriverPreference::Auto,
                false,
                &path,
                Some(&home)
            )
            .unwrap()
            .tier,
            DriverTier::Acp
        );
        assert_eq!(
            negotiate(
                Agent::Claude,
                DriverPreference::Auto,
                true,
                &path,
                Some(&home)
            )
            .unwrap()
            .tier,
            DriverTier::Native
        );
        // A global install next to `<prefix>/bin/npx` counts too.
        let prefix = base.join("prefix");
        let global = prefix
            .join("lib")
            .join("node_modules")
            .join("@agentclientprotocol");
        std::fs::create_dir_all(global.join("codex-acp")).unwrap();
        std::fs::write(global.join("codex-acp").join("package.json"), "{}").unwrap();
        std::fs::create_dir_all(prefix.join("bin")).unwrap();
        let global_npx = prefix.join("bin").join("npx");
        std::fs::write(&global_npx, "#!/bin/sh\n").unwrap();
        executable(&global_npx);
        let global_path = std::env::join_paths([prefix.join("bin")]).unwrap();
        assert_eq!(
            negotiate(
                Agent::Codex,
                DriverPreference::Auto,
                false,
                &global_path,
                None
            )
            .unwrap()
            .tier,
            DriverTier::Acp
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn explicit_tiers_refuse_instead_of_falling_back() {
        let base = temp_dir("explicit");
        let empty = OsString::new();

        let unsupported =
            negotiate(Agent::Pi, DriverPreference::Acp, false, &empty, None).unwrap_err();
        assert!(unsupported
            .message()
            .contains("agent kind pi has no acp driver"));

        let missing =
            negotiate(Agent::Claude, DriverPreference::Acp, false, &empty, None).unwrap_err();
        assert!(missing.message().contains("not on PATH"));

        // An explicit tier accepts an npx package that is not installed: the
        // caller asked for it and npx fetches it.
        let path: OsString = std::env::join_paths([bin_with(&base, "npx")]).unwrap();
        let explicit = negotiate(
            Agent::Claude,
            DriverPreference::Acp,
            false,
            &path,
            Some(&base.join("home")),
        )
        .unwrap();
        assert_eq!(explicit.tier, DriverTier::Acp);
        assert_eq!(
            negotiate(Agent::Claude, DriverPreference::Pty, false, &empty, None)
                .unwrap()
                .tier,
            DriverTier::Pty
        );
        assert_eq!(
            negotiate(Agent::Claude, DriverPreference::Native, true, &empty, None).unwrap_err(),
            DriverUnavailable::ProgramMissing {
                kind: "claude",
                tier: DriverTier::Native
            }
        );
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn resume_plan_spells_a_line_the_bridge_accepts() {
        let plan = resume_plan(Agent::Claude, DriverTier::Acp, "s-1").unwrap();
        assert_eq!(
            plan.argv,
            vec!["orbix", "driver", "run", "--kind", "claude", "--tier", "acp", "--resume", "s-1"]
        );
        // The line is the bridge's own: its parser takes it and resumes the session.
        let options =
            BridgeOptions::parse(&plan.argv[3..]).expect("the bridge accepts its resume line");
        assert_eq!(options.kind, Agent::Claude);
        assert_eq!(options.tier, DriverTier::Acp);
        assert_eq!(options.session.as_deref(), Some("s-1"));
        assert_eq!(plan.dedupe_key, "orbix:driver\0acp\0s-1");
        assert!(resume_plan(Agent::Claude, DriverTier::Pty, "s-1").is_none());
    }

    #[test]
    fn find_program_skips_empty_path_entries() {
        let base = temp_dir("find");
        let bin = bin_with(&base, "gemini");
        let with_empty = std::env::join_paths([PathBuf::new(), bin.clone()]).unwrap();
        assert_eq!(
            find_program("gemini", &with_empty),
            Some(bin.join("gemini"))
        );
        assert_eq!(find_program("missing", &with_empty), None);
        let _ = std::fs::remove_dir_all(&base);
    }
}
