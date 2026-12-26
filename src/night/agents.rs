//! The agents a night can run: Orbix's agent catalog, each with its headless
//! command, the shell commands it denies through its own permission flags,
//! how it says it hit a limit, where it keeps its sessions, and how its budget
//! can be read. A `[night.agents.<name>]` table overrides a built-in agent or
//! adds one.

use std::path::{Path, PathBuf};

use crate::config::{NightAgentConfig, NightConfig};

/// Where an agent's budget can be read from, if anywhere.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UsageKind {
    Claude,
    Codex,
    Agy,
    Gemini,
    None,
}

/// How an agent takes a deny list in its own permission flags.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DenyStyle {
    /// `--disallowedTools Bash(git push:*)`, as Claude Code reads it.
    ClaudeTools,
    /// A `--settings` JSON document whose `permissions.deny` names commands.
    AgySettings,
    /// `--deny-tool shell(git push)`, as Copilot CLI reads it.
    CopilotTools,
    /// The agent has no deny flags: its sandbox, or nothing, is what holds it.
    None,
}

/// Shell commands every agent that can deny something denies: nothing leaves
/// the machine or the task folder.
pub(crate) const DENIED: &[&str] = &["git push", "gh", "npm publish", "cargo publish"];

/// A folder of session files: where, which extensions, and a folder-name filter
/// like `/chats/` that the path must contain.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SessionDir {
    pub dir: String,
    pub exts: Vec<String>,
    pub contains: Option<String>,
}

struct Builtin {
    id: &'static str,
    program: &'static str,
    /// The command template; `{prompt}` is where the prompt goes and `{deny}`
    /// where the rendered deny flags go.
    command: &'static [&'static str],
    deny_style: DenyStyle,
    limits: &'static [&'static str],
    sessions: &'static [(&'static str, &'static [&'static str], Option<&'static str>)],
    usage: UsageKind,
    /// How the agent runs when it only reads the ideas and picks: no tool that
    /// writes, runs a command, or opens a web page.
    picker: Option<&'static [&'static str]>,
}

const GEMINI_LIMITS: &[&str] = &[
    r"(?i)(?:quota (?:limit (?:reached|exceeded)|reached)|out of quota|insufficient quota)",
    r#"(?i)(?:"RESOURCE_EXHAUSTED"|RESOURCE_EXHAUSTED:)"#,
];

const CLAUDE_PICKER: &[&str] = &[
    "claude",
    "-p",
    "{prompt}",
    "--permission-mode",
    "default",
    "--strict-mcp-config",
    "--disallowedTools",
    "Bash",
    "Edit",
    "Write",
    "NotebookEdit",
    "WebFetch",
    "WebSearch",
];

const BUILTINS: &[Builtin] = &[
    Builtin {
        id: "claude",
        program: "claude",
        command: &[
            "claude",
            "-p",
            "{prompt}",
            "--permission-mode",
            "acceptEdits",
            "--allowedTools",
            "Bash",
            "Read",
            "Edit",
            "Write",
            "Glob",
            "Grep",
            "WebSearch",
            "WebFetch",
            "TodoWrite",
            "--disallowedTools",
            "{deny}",
        ],
        deny_style: DenyStyle::ClaudeTools,
        limits: &[r"(?i)claude ai usage limit reached"],
        sessions: &[("~/.claude/projects", &["jsonl"], None)],
        usage: UsageKind::Claude,
        picker: Some(CLAUDE_PICKER),
    },
    Builtin {
        id: "codex",
        program: "codex",
        command: &[
            "codex",
            "exec",
            "--sandbox",
            "workspace-write",
            "-c",
            "sandbox_workspace_write.network_access=true",
            "--skip-git-repo-check",
            "{prompt}",
        ],
        // Codex prints a typographic apostrophe: `You’ve hit your usage limit.`
        deny_style: DenyStyle::None,
        limits: &[r"(?i)you['’]ve hit your usage limit"],
        sessions: &[("~/.codex/sessions", &["jsonl"], None)],
        usage: UsageKind::Codex,
        picker: Some(&[
            "codex",
            "exec",
            "--sandbox",
            "read-only",
            "--skip-git-repo-check",
            "{prompt}",
        ]),
    },
    Builtin {
        id: "gemini",
        program: "gemini",
        command: &["gemini", "--approval-mode", "yolo", "{prompt}"],
        deny_style: DenyStyle::None,
        limits: GEMINI_LIMITS,
        // `.jsonl` since Gemini CLI writes one record per line; `.json` before that.
        sessions: &[("~/.gemini/tmp", &["json", "jsonl"], Some("/chats/"))],
        usage: UsageKind::Gemini,
        picker: Some(&["gemini", "--approval-mode", "default", "{prompt}"]),
    },
    Builtin {
        id: "agy",
        program: "agy",
        command: &[
            "agy",
            "-p",
            "{prompt}",
            "--mode",
            "accept-edits",
            "--sandbox",
            "--disable-slash-commands",
            "--settings",
            "{deny}",
        ],
        deny_style: DenyStyle::AgySettings,
        limits: GEMINI_LIMITS,
        sessions: &[
            (
                "~/.gemini/antigravity-cli/brain",
                &["jsonl"],
                Some("transcript.jsonl"),
            ),
            (
                "~/.gemini/antigravity/brain",
                &["jsonl"],
                Some("transcript.jsonl"),
            ),
        ],
        usage: UsageKind::Agy,
        picker: None,
    },
    Builtin {
        id: "grok",
        program: "grok",
        command: &["grok", "-p", "{prompt}"],
        deny_style: DenyStyle::None,
        limits: &[],
        sessions: &[("~/.grok", &["json", "jsonl"], None)],
        usage: UsageKind::None,
        picker: None,
    },
    Builtin {
        id: "cursor",
        program: "cursor-agent",
        command: &[
            "cursor-agent",
            "-p",
            "--force",
            "--output-format",
            "text",
            "{prompt}",
        ],
        deny_style: DenyStyle::None,
        limits: &[],
        sessions: &[("~/.cursor/chats", &["json", "jsonl"], None)],
        usage: UsageKind::None,
        picker: None,
    },
    Builtin {
        id: "copilot",
        program: "copilot",
        command: &["copilot", "-p", "{prompt}", "--allow-all-tools", "{deny}"],
        deny_style: DenyStyle::CopilotTools,
        limits: &[
            r"(?i)hit the rate limit for this model",
            r"(?i)reached your weekly rate limit",
            r"(?i)rate limited\. pausing",
        ],
        sessions: &[
            ("~/.copilot/session-state", &["jsonl", "json"], None),
            ("~/.copilot/history-session-state", &["json"], None),
        ],
        usage: UsageKind::None,
        picker: None,
    },
    Builtin {
        id: "opencode",
        program: "opencode",
        command: &["opencode", "run", "{prompt}"],
        deny_style: DenyStyle::None,
        limits: &[r"(?i)free usage exceeded"],
        // The `storage` files of OpenCode before 1.2. Later versions keep sessions in
        // `opencode.db`, which Orbix does not read.
        sessions: &[(
            "~/.local/share/opencode/storage",
            &["json"],
            Some("/message/"),
        )],
        usage: UsageKind::None,
        picker: None,
    },
    Builtin {
        id: "qwen",
        program: "qwen",
        command: &["qwen", "--yolo", "{prompt}"],
        deny_style: DenyStyle::None,
        limits: GEMINI_LIMITS,
        sessions: &[
            ("~/.qwen/projects", &["jsonl"], Some("/chats/")),
            ("~/.qwen/tmp", &["json"], Some("/chats/")),
        ],
        usage: UsageKind::None,
        picker: Some(&["qwen", "{prompt}"]),
    },
    Builtin {
        id: "droid",
        program: "droid",
        command: &["droid", "exec", "--auto", "medium", "{prompt}"],
        deny_style: DenyStyle::None,
        limits: &[],
        sessions: &[("~/.factory/sessions", &["jsonl"], None)],
        usage: UsageKind::None,
        picker: None,
    },
    Builtin {
        id: "amp",
        program: "amp",
        command: &["amp", "--dangerously-allow-all", "-x", "{prompt}"],
        deny_style: DenyStyle::None,
        limits: &[r"(?i)used up your usage balance"],
        sessions: &[],
        usage: UsageKind::None,
        picker: None,
    },
];

/// Session folders read for ideas of agents Orbix has no headless command for.
pub(crate) const EXTRA_SESSIONS: &[(&str, &str, &[&str])] = &[
    // `sessions.db` since goose 1.10 is SQLite; the `.jsonl` files of older versions stay.
    ("goose", "~/.local/share/goose/sessions", &["jsonl"]),
];

/// Readers for `EXTRA_SESSIONS`: agents that are mined for ideas but not run.
pub(crate) fn extra_session_readers() -> Vec<Agent> {
    EXTRA_SESSIONS
        .iter()
        .map(|(name, dir, exts)| Agent {
            name: (*name).to_string(),
            program: String::new(),
            path: None,
            command: Vec::new(),
            deny_style: DenyStyle::None,
            deny: Vec::new(),
            limit_patterns: Vec::new(),
            sessions: vec![SessionDir {
                dir: moved_home(dir),
                exts: exts.iter().map(|e| e.to_string()).collect(),
                contains: None,
            }],
            usage: UsageKind::None,
            reserve_percent: None,
            weekly_reserve_percent: None,
            daily_requests: None,
            picker: None,
            custom: false,
        })
        .collect()
}

/// The agent ids Orbix's catalog publishes, in its order.
pub(crate) fn catalog_ids() -> Vec<&'static str> {
    crate::detect::Agent::SCREEN_MANIFEST_AGENTS
        .iter()
        .map(|agent| crate::detect::agent_label(*agent))
        .collect()
}

/// The deny flags an agent's own permission system takes for `deny`.
fn deny_flags(style: DenyStyle, deny: &[String]) -> Vec<String> {
    match style {
        DenyStyle::ClaudeTools => deny.iter().map(|d| format!("Bash({d}:*)")).collect(),
        DenyStyle::AgySettings => {
            let list = deny
                .iter()
                .map(|d| format!("\"command({d})\""))
                .collect::<Vec<_>>()
                .join(",");
            vec![format!(
                r#"{{"enableTerminalSandbox":true,"toolPermission":"proceed-in-sandbox","permissions":{{"deny":[{list}]}}}}"#
            )]
        }
        DenyStyle::CopilotTools => deny
            .iter()
            .flat_map(|d| ["--deny-tool".to_string(), format!("shell({d})")])
            .collect(),
        DenyStyle::None => Vec::new(),
    }
}

/// An agent as the night runs it: the built-in one with its config applied, or
/// one the config defines.
#[derive(Debug, Clone)]
pub(crate) struct Agent {
    pub name: String,
    /// The binary looked up on PATH.
    pub program: String,
    /// Where `program` is, when it is installed.
    pub path: Option<PathBuf>,
    pub command: Vec<String>,
    deny_style: DenyStyle,
    /// Shell commands the agent is told not to run, through its own flags.
    pub deny: Vec<String>,
    pub limit_patterns: Vec<String>,
    pub sessions: Vec<SessionDir>,
    pub usage: UsageKind,
    pub reserve_percent: Option<f64>,
    pub weekly_reserve_percent: Option<f64>,
    pub daily_requests: Option<u64>,
    picker: Option<Vec<String>>,
    /// The command came from the config, so the deny list is the user's to add.
    pub custom: bool,
}

/// Every agent a night knows: the built-in ones (enabled or not) and the ones
/// the config defines, with their overrides applied. `path` is set only when
/// the program is installed.
pub(crate) fn all(cfg: &NightConfig) -> Vec<Agent> {
    let mut out: Vec<Agent> = BUILTINS
        .iter()
        .map(|b| Agent::from_builtin(b.id, None))
        .collect();
    for (name, over) in &cfg.agents {
        if BUILTINS.iter().any(|b| b.id == name.as_str()) {
            if let Some(slot) = out.iter_mut().find(|a| a.name == *name) {
                *slot = Agent::from_builtin(name, Some(over));
            }
            continue;
        }
        // A custom agent needs a command; an entry that only turns an agent off is not one.
        if over.command.as_ref().is_none_or(|c| c.is_empty()) {
            continue;
        }
        let mut agent = Agent {
            name: name.clone(),
            program: String::new(),
            path: None,
            command: Vec::new(),
            deny_style: DenyStyle::None,
            deny: Vec::new(),
            limit_patterns: Vec::new(),
            sessions: Vec::new(),
            usage: UsageKind::None,
            reserve_percent: None,
            weekly_reserve_percent: None,
            daily_requests: None,
            picker: None,
            custom: true,
        };
        agent.apply(over);
        out.push(agent);
    }
    for agent in &mut out {
        agent.path = which(&agent.program);
    }
    out
}

/// The deny flag syntax named in `[night.agents.<name>] deny_style`.
fn parse_deny_style(name: &str) -> Option<DenyStyle> {
    match name.trim().to_ascii_lowercase().as_str() {
        "claude" => Some(DenyStyle::ClaudeTools),
        "agy" | "antigravity" => Some(DenyStyle::AgySettings),
        "copilot" => Some(DenyStyle::CopilotTools),
        _ => None,
    }
}

/// A custom agent for a test: a command, and nothing else known about it.
#[cfg(test)]
impl Agent {
    pub(crate) fn for_test(name: &str, command: &[&str]) -> Agent {
        Agent {
            name: name.to_string(),
            program: command.first().copied().unwrap_or_default().to_string(),
            path: None,
            command: command.iter().map(|c| c.to_string()).collect(),
            deny_style: DenyStyle::None,
            deny: Vec::new(),
            limit_patterns: Vec::new(),
            sessions: Vec::new(),
            usage: UsageKind::None,
            reserve_percent: None,
            weekly_reserve_percent: None,
            daily_requests: None,
            picker: None,
            custom: true,
        }
    }
}

impl Agent {
    fn from_builtin(name: &str, over: Option<&NightAgentConfig>) -> Agent {
        let Some(b) = BUILTINS.iter().find(|b| b.id == name) else {
            unreachable!("from_builtin is called with a built-in id")
        };
        let mut agent = Agent {
            name: b.id.to_string(),
            program: b.program.to_string(),
            path: None,
            command: b.command.iter().map(|c| c.to_string()).collect(),
            deny_style: b.deny_style,
            deny: DENIED.iter().map(|d| d.to_string()).collect(),
            limit_patterns: b.limits.iter().map(|l| l.to_string()).collect(),
            sessions: b
                .sessions
                .iter()
                .map(|(dir, exts, contains)| SessionDir {
                    dir: moved_home(dir),
                    exts: exts.iter().map(|e| e.to_string()).collect(),
                    contains: contains.map(String::from),
                })
                .collect(),
            usage: b.usage,
            reserve_percent: None,
            weekly_reserve_percent: None,
            daily_requests: None,
            picker: b
                .picker
                .map(|p| p.iter().map(|part| part.to_string()).collect()),
            custom: false,
        };
        if let Some(over) = over {
            agent.apply(over);
        }
        agent
    }

    fn apply(&mut self, over: &NightAgentConfig) {
        // A custom command replaces the whole template, deny flags included, so
        // the user writes their own; `{deny}` still expands when they use it.
        if let Some(command) = over.command.as_ref().filter(|c| !c.is_empty()) {
            self.command = command.clone();
            self.custom = true;
            if let Some(program) = command.first() {
                self.program = program.clone();
            }
        }
        if let Some(style) = over.deny_style.as_deref().and_then(parse_deny_style) {
            self.deny_style = style;
        }
        for denied in &over.deny {
            let denied = denied.trim();
            if !denied.is_empty() && !self.deny.iter().any(|d| d == denied) {
                self.deny.push(denied.to_string());
            }
        }
        for pattern in &over.limit_patterns {
            if !pattern.trim().is_empty() {
                self.limit_patterns.push(pattern.clone());
            }
        }
        if let Some(dirs) = over.sessions.as_ref().filter(|d| !d.is_empty()) {
            self.sessions = dirs
                .iter()
                .map(|dir| SessionDir {
                    dir: moved_home(dir),
                    exts: vec!["jsonl".into(), "json".into()],
                    contains: None,
                })
                .collect();
        }
        self.reserve_percent = over.reserve_percent.filter(|r| *r > 0.0);
        self.weekly_reserve_percent = over.weekly_reserve_percent.filter(|r| *r > 0.0);
        self.daily_requests = over.daily_requests.filter(|l| *l > 0);
    }

    pub(crate) fn enabled(&self, cfg: &NightConfig) -> bool {
        cfg.agents.get(&self.name).and_then(|o| o.enabled) != Some(false)
    }

    pub(crate) fn installed(&self) -> bool {
        self.path.is_some()
    }

    /// Whether a reserve can hold this agent back: only agents whose budget
    /// Orbix can read.
    pub(crate) fn supports_reserve(&self) -> bool {
        matches!(
            self.usage,
            UsageKind::Claude | UsageKind::Codex | UsageKind::Agy
        ) || (self.usage == UsageKind::Gemini && self.daily_requests.is_some())
    }

    /// The argv that runs `prompt`: the template with `{prompt}` and `{deny}`
    /// expanded, or with the prompt appended when the template has no slot.
    pub(crate) fn argv(&self, prompt: &str) -> Vec<String> {
        if self.command.is_empty() {
            return Vec::new();
        }
        let mut out = Vec::with_capacity(self.command.len() + 1);
        let deny = deny_flags(self.deny_style, &self.deny);
        let mut slotted = false;
        for part in &self.command {
            match part.as_str() {
                "{prompt}" => {
                    slotted = true;
                    out.push(prompt.to_string());
                }
                "{deny}" => out.extend(deny.iter().cloned()),
                _ => out.push(part.clone()),
            }
        }
        if !slotted {
            out.push(prompt.to_string());
        }
        if let Some(path) = &self.path {
            // Run the file found on PATH, not whatever a shell would resolve.
            out[0] = path.display().to_string();
        }
        out
    }

    /// The agent as it runs to pick work: a built-in agent that runs its own
    /// command picks with the restricted one. A command from the config is
    /// used as it is, since only its owner knows what it allows.
    pub(crate) fn picking(&self) -> Agent {
        let mut agent = self.clone();
        if let Some(picker) = self.picker.as_ref().filter(|_| !self.custom) {
            agent.command = picker.clone();
        }
        agent
    }

    /// Whether the agent's own flags deny the listed shell commands.
    pub(crate) fn denies_push(&self) -> bool {
        self.deny_style != DenyStyle::None && self.command.iter().any(|p| p == "{deny}")
    }
}

/// Claude Code keeps its files in `$CLAUDE_CONFIG_DIR` and Codex in `$CODEX_HOME`
/// when those are set, instead of `~/.claude` and `~/.codex`, and OpenCode and
/// goose keep theirs in `$XDG_DATA_HOME` instead of `~/.local/share`: a session
/// folder follows them.
pub(crate) fn moved_home(dir: &str) -> String {
    moved_home_from_env(dir, |key| std::env::var(key).ok())
}

fn moved_home_from_env(dir: &str, env: impl Fn(&str) -> Option<String>) -> String {
    for (home, key) in [
        ("~/.claude", "CLAUDE_CONFIG_DIR"),
        ("~/.codex", "CODEX_HOME"),
        ("~/.local/share", "XDG_DATA_HOME"),
    ] {
        let moved = dir
            .strip_prefix(home)
            .filter(|rest| rest.is_empty() || rest.starts_with('/'))
            .and_then(|_| env(key))
            .filter(|v| !v.trim().is_empty());
        if let Some(moved) = moved {
            let rest = dir.strip_prefix(home).unwrap_or("");
            return format!("{}{rest}", moved.trim_end_matches('/'));
        }
    }
    dir.to_string()
}

/// Where `program` is on PATH, as a shell would find it: a bare name is looked
/// up in every PATH folder (an executable on Unix, a file with a PATHEXT suffix
/// on Windows); a name with a folder in it is used as is.
pub(crate) fn which(program: &str) -> Option<PathBuf> {
    if program.trim().is_empty() {
        return None;
    }
    let path = std::env::var_os("PATH")?;
    which_in(program, &path, cfg!(windows))
}

fn which_in(program: &str, path: &std::ffi::OsStr, windows: bool) -> Option<PathBuf> {
    if program.starts_with("~/") {
        let full = crate::worktree::expand_tilde_path(program);
        return (full.is_file() && is_executable(&full, windows)).then_some(full);
    }
    if !program.is_empty() && program.contains(['/', '\\']) {
        let full = PathBuf::from(program);
        return (full.is_file() && is_executable(&full, windows)).then_some(full);
    }
    std::env::split_paths(path).find_map(|dir| find_in(&dir, program, windows))
}

const WINDOWS_EXTS: [&str; 4] = ["exe", "com", "cmd", "bat"];

fn find_in(dir: &Path, program: &str, windows: bool) -> Option<PathBuf> {
    if dir.as_os_str().is_empty() {
        return None;
    }
    if !windows {
        let full = dir.join(program);
        return (full.is_file() && is_executable(&full, false)).then_some(full);
    }
    let runnable = Path::new(program)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| WINDOWS_EXTS.iter().any(|x| x.eq_ignore_ascii_case(e)));
    if runnable {
        let full = dir.join(program);
        return full.is_file().then_some(full);
    }
    WINDOWS_EXTS
        .iter()
        .map(|ext| dir.join(format!("{program}.{ext}")))
        .find(|p| p.is_file())
}

fn is_executable(path: &Path, windows: bool) -> bool {
    if windows {
        return path.is_file();
    }
    executable_bit(path)
}

#[cfg(unix)]
fn executable_bit(path: &Path) -> bool {
    use std::os::unix::fs::PermissionsExt;
    std::fs::metadata(path)
        .map(|m| m.permissions().mode() & 0o111 != 0)
        .unwrap_or(false)
}

#[cfg(not(unix))]
fn executable_bit(path: &Path) -> bool {
    path.is_file()
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn builtin(name: &str) -> Agent {
        all(&NightConfig::default())
            .into_iter()
            .find(|a| a.name == name)
            .unwrap()
    }

    #[test]
    fn every_builtin_is_in_orbixs_agent_catalog() {
        let catalog = catalog_ids();
        for b in BUILTINS {
            assert!(catalog.contains(&b.id), "{} is not a catalog agent", b.id);
        }
        for (id, _, _) in EXTRA_SESSIONS {
            assert!(catalog.contains(id) || *id == "goose", "{id}");
        }
        // Catalog agents Orbix has no headless command for are still listed by name.
        let known: Vec<&str> = BUILTINS.iter().map(|b| b.id).collect();
        for id in ["cline", "devin", "pi", "hermes"] {
            assert!(catalog.contains(&id) && !known.contains(&id), "{id}");
        }
    }

    #[test]
    fn the_deny_list_reaches_each_agent_in_its_own_flag_syntax() {
        let mut claude = builtin("claude");
        claude.path = None;
        let argv = claude.argv("do it");
        let at = argv.iter().position(|a| a == "--disallowedTools").unwrap();
        assert_eq!(
            &argv[at + 1..],
            [
                "Bash(git push:*)",
                "Bash(gh:*)",
                "Bash(npm publish:*)",
                "Bash(cargo publish:*)"
            ]
        );
        assert!(argv.contains(&"acceptEdits".to_string()));
        let mut agy = builtin("agy");
        agy.path = None;
        let argv = agy.argv("do it");
        let settings: serde_json::Value = serde_json::from_str(argv.last().unwrap()).unwrap();
        assert_eq!(
            settings["permissions"]["deny"],
            serde_json::json!([
                "command(git push)",
                "command(gh)",
                "command(npm publish)",
                "command(cargo publish)"
            ])
        );
        assert_eq!(settings["enableTerminalSandbox"], true);
        assert!(argv.contains(&"--sandbox".to_string()));
        let mut copilot = builtin("copilot");
        copilot.path = None;
        let argv = copilot.argv("do it");
        for denied in ["shell(gh)", "shell(npm publish)", "shell(cargo publish)"] {
            assert!(
                argv.windows(2).any(|pair| pair == ["--deny-tool", denied]),
                "copilot argv must deny {denied}: {argv:?}"
            );
        }
        for name in [
            "codex", "gemini", "grok", "cursor", "opencode", "qwen", "droid", "amp",
        ] {
            assert!(!builtin(name).denies_push(), "{name}");
        }
        for name in ["claude", "agy", "copilot"] {
            assert!(builtin(name).denies_push(), "{name}");
        }
    }

    #[test]
    fn argv_slots_and_the_program_on_path() {
        let mut grok = builtin("grok");
        grok.path = None;
        assert_eq!(
            grok.argv("two words\nnext line"),
            ["grok", "-p", "two words\nnext line"]
        );
        grok.command = vec!["grok".into(), "-p".into()];
        assert_eq!(grok.argv("hi"), ["grok", "-p", "hi"]);
        grok.path = Some(PathBuf::from("/opt/grok/bin/grok"));
        assert_eq!(grok.argv("hi"), ["/opt/grok/bin/grok", "-p", "hi"]);
        grok.command = Vec::new();
        assert!(grok.argv("hi").is_empty());
    }

    #[test]
    fn the_picker_runs_without_tools_that_write_or_run_commands() {
        let argv = |name: &str| {
            let mut agent = builtin(name).picking();
            agent.path = None;
            agent.argv("pick")
        };
        let claude = argv("claude");
        assert_eq!(&claude[..3], ["claude", "-p", "pick"]);
        assert!(!claude.contains(&"--allowedTools".to_string()));
        assert!(!claude.contains(&"acceptEdits".to_string()));
        // No MCP server from the user's own config, whose tools the deny list does not name.
        assert!(claude.contains(&"--strict-mcp-config".to_string()));
        let denied = claude
            .iter()
            .position(|a| a == "--disallowedTools")
            .unwrap();
        for tool in ["Bash", "Edit", "Write", "WebFetch", "WebSearch"] {
            assert!(claude[denied..].contains(&tool.to_string()), "{tool}");
        }
        let codex = argv("codex");
        assert!(codex.windows(2).any(|w| w == ["--sandbox", "read-only"]));
        assert!(!codex.iter().any(|a| a.contains("network_access")));
        assert!(!argv("gemini").contains(&"yolo".to_string()));
        assert!(!argv("qwen").contains(&"--yolo".to_string()));
        // An agent with no restricted mode picks with its own command.
        assert_eq!(argv("grok"), builtin("grok").argv("pick"));
    }

    #[test]
    fn config_overrides_apply_and_custom_agents_are_added() {
        let cfg: NightConfig = toml::from_str(
            r#"
[agents.gemini]
enabled = false
[agents.claude]
deny = ["git push --force", "gh"]
reserve_percent = 20
weekly_reserve_percent = 30
[agents.mine]
command = ["my-agent", "--yes", "{prompt}", "{deny}"]
deny = ["git push"]
deny_style = "claude"
sessions = ["~/sessions"]
"#,
        )
        .unwrap();
        let agents = all(&cfg);
        let claude = agents.iter().find(|a| a.name == "claude").unwrap();
        assert_eq!(
            claude.deny,
            [
                "git push",
                "gh",
                "npm publish",
                "cargo publish",
                "git push --force"
            ]
        );
        assert_eq!(claude.reserve_percent, Some(20.0));
        assert_eq!(claude.weekly_reserve_percent, Some(30.0));
        assert!(claude.enabled(&cfg));
        assert!(!agents
            .iter()
            .find(|a| a.name == "gemini")
            .unwrap()
            .enabled(&cfg));
        let mine = agents.iter().find(|a| a.name == "mine").unwrap();
        assert!(mine.custom);
        assert_eq!(mine.program, "my-agent");
        assert_eq!(mine.sessions[0].dir, "~/sessions");
        let mut mine = mine.clone();
        mine.path = None;
        assert_eq!(
            mine.argv("go"),
            ["my-agent", "--yes", "go", "Bash(git push:*)"]
        );
    }

    #[test]
    fn a_custom_command_drops_the_builtin_deny_flags_but_keeps_the_slot() {
        let cfg: NightConfig = toml::from_str(
            r#"
[agents.claude]
command = ["claude", "-p", "{prompt}"]
"#,
        )
        .unwrap();
        let claude = all(&cfg).into_iter().find(|a| a.name == "claude").unwrap();
        assert!(claude.custom);
        assert!(!claude.denies_push());
    }

    #[test]
    fn session_folders_follow_claude_config_dir_and_codex_home() {
        let env = |key: &str| match key {
            "CLAUDE_CONFIG_DIR" => Some("/home/me/.claude-work".to_string()),
            "XDG_DATA_HOME" => Some("/data".to_string()),
            _ => None,
        };
        assert_eq!(
            moved_home_from_env("~/.claude/projects", env),
            "/home/me/.claude-work/projects"
        );
        assert_eq!(
            moved_home_from_env("~/.claude", env),
            "/home/me/.claude-work"
        );
        assert_eq!(
            moved_home_from_env("~/.claude-other", env),
            "~/.claude-other"
        );
        assert_eq!(
            moved_home_from_env("~/.local/share/opencode/storage", env),
            "/data/opencode/storage"
        );
        assert_eq!(
            moved_home_from_env("~/.codex/sessions", env),
            "~/.codex/sessions"
        );
        assert_eq!(moved_home_from_env("~/notes", env), "~/notes");
    }

    #[test]
    fn which_finds_a_program_on_path_only_when_it_is_executable() {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let dir =
                std::env::temp_dir().join(format!("orbix-night-which-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(dir.join("bin")).unwrap();
            std::fs::write(dir.join("bin/agent"), "#!/bin/sh\n").unwrap();
            assert!(which_in("agent", dir.join("bin").as_os_str(), false).is_none());
            std::fs::set_permissions(
                dir.join("bin/agent"),
                std::fs::Permissions::from_mode(0o755),
            )
            .unwrap();
            assert_eq!(
                which_in("agent", dir.join("bin").as_os_str(), false),
                Some(dir.join("bin/agent"))
            );
            assert!(which_in("missing", dir.join("bin").as_os_str(), false).is_none());
            assert!(which_in("", dir.join("bin").as_os_str(), false).is_none());
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
