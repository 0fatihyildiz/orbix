//! Environment placed in front of an agent command that is typed into a pane's shell.
//!
//! The pane's shell owns the environment; Orbix only chooses the words that are typed.
//! Variables are therefore re-exported by the shell itself (`env -i` plus an allow-list),
//! never copied from the server's process environment, so values a user exports later in
//! the shell still reach the agent while everything else is dropped.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

/// Variables every started agent keeps from its pane's shell when `[agents] strip_env` is on.
pub(crate) const PASSTHROUGH_NAMES: &[&str] = &[
    "PATH",
    "HOME",
    "SHELL",
    "TERM",
    "TERM_PROGRAM",
    "COLORTERM",
    "LANG",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "USER",
    "LOGNAME",
    "PWD",
    "OLDPWD",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "DISPLAY",
    "WAYLAND_DISPLAY",
    "EDITOR",
    "VISUAL",
    "PAGER",
    "LESS",
    "MANPAGER",
    "NO_COLOR",
    "FORCE_COLOR",
    "DO_NOT_TRACK",
    // Per-pane OSC 7577 token, so a resumed program can report its resume command again.
    "OSC7577_TOKEN",
    // Windows process basics that PowerShell children and Node-based agents need.
    "SystemRoot",
    "WINDIR",
    "ComSpec",
    "PATHEXT",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "PROGRAMFILES",
    "PROGRAMW6432",
    "USERPROFILE",
    "HOMEDRIVE",
    "HOMEPATH",
    "USERNAME",
    "USERDOMAIN",
];

/// Prefixes whose variables every started agent keeps as well.
pub(crate) const PASSTHROUGH_PREFIXES: &[&str] = &["LC_", "XDG_", "OTEL_", "ORBIX_"];

/// Environment variable names Orbix types into a launch line.
pub(crate) fn valid_env_name(name: &str) -> bool {
    let mut chars = name.chars();
    matches!(chars.next(), Some('A'..='Z' | 'a'..='z' | '_'))
        && name.len() <= 256
        && chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '_')
}

/// Checks one `--env` override: a shell-safe name, and a value without control characters
/// when the variable is set rather than passed through.
pub(crate) fn check_env_override(name: &str, value: Option<&str>) -> Result<(), String> {
    if !valid_env_name(name) {
        return Err(format!(
            "env key {name:?} must be a shell-safe variable name"
        ));
    }
    if value.is_some_and(|value| value.chars().any(char::is_control)) {
        return Err(format!(
            "env value for {name} must not contain control characters"
        ));
    }
    Ok(())
}

/// A `[agents] env_passthrough` entry: an exact name or a trailing-`*` prefix glob.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Passthrough {
    Name(String),
    Prefix(String),
}

fn passthrough_entry(entry: &str) -> Option<Passthrough> {
    if valid_env_name(entry) {
        return Some(Passthrough::Name(entry.to_string()));
    }
    let prefix = entry.strip_suffix('*')?;
    valid_env_name(prefix).then(|| Passthrough::Prefix(prefix.to_string()))
}

/// `[agents] env_passthrough` entries that are neither a shell-safe name nor a prefix glob.
pub(crate) fn invalid_passthrough_entries(entries: &[String]) -> Vec<String> {
    entries
        .iter()
        .filter(|entry| passthrough_entry(entry).is_none())
        .cloned()
        .collect()
}

/// The `[agents]` environment policy, resolved once per config load.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct EnvPolicy {
    pub strip: bool,
    names: Vec<String>,
    prefixes: Vec<String>,
    fixed: Vec<(String, String)>,
}

impl EnvPolicy {
    /// Names and prefixes are sorted and deduplicated. Unsafe `fixed` keys are dropped here
    /// and reported by config diagnostics.
    pub(crate) fn new(
        strip: bool,
        passthrough: &[String],
        fixed: &BTreeMap<String, String>,
    ) -> Self {
        let mut names: Vec<String> = PASSTHROUGH_NAMES
            .iter()
            .map(|name| (*name).to_string())
            .collect();
        let mut prefixes: Vec<String> = PASSTHROUGH_PREFIXES
            .iter()
            .map(|prefix| (*prefix).to_string())
            .collect();
        for entry in passthrough {
            match passthrough_entry(entry) {
                Some(Passthrough::Name(name)) => names.push(name),
                Some(Passthrough::Prefix(prefix)) => prefixes.push(prefix),
                None => {}
            }
        }
        names.sort();
        names.dedup();
        prefixes.sort();
        prefixes.dedup();
        Self {
            strip,
            names,
            prefixes,
            fixed: fixed
                .iter()
                .filter(|(name, _)| valid_env_name(name))
                .map(|(name, value)| (name.clone(), value.clone()))
                .collect(),
        }
    }

    /// The environment for one launch. `config_dir_envs` are the kind's configuration-home
    /// variables (kept so the shell's own setting still applies), `assignments` are set in
    /// order after the fixed `[agents.env]`, and `passthrough` names come from `--env NAME`.
    /// Callers validate overrides with [`check_env_override`] first.
    pub(crate) fn launch_env(
        &self,
        config_dir_envs: &[&str],
        assignments: Vec<(String, String)>,
        passthrough: &[String],
    ) -> LaunchEnv {
        let assignments: Vec<(String, String)> =
            self.fixed.iter().cloned().chain(assignments).collect();
        if !self.strip {
            return LaunchEnv {
                allow: None,
                assignments,
            };
        }
        let mut names = self.names.clone();
        names.extend(config_dir_envs.iter().map(|name| (*name).to_string()));
        names.extend_from_slice(passthrough);
        names.sort();
        names.dedup();
        LaunchEnv {
            allow: Some(AllowList {
                names,
                prefixes: self.prefixes.clone(),
            }),
            assignments,
        }
    }
}

/// Environment a started agent runs with, beyond what its pane's shell exports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct LaunchEnv {
    /// Start from an empty environment and keep only these variables of the pane's shell;
    /// `None` inherits the shell's environment unchanged.
    pub allow: Option<AllowList>,
    /// `NAME=value` pairs set for the agent process, in typed order.
    pub assignments: Vec<(String, String)>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AllowList {
    pub names: Vec<String>,
    pub prefixes: Vec<String>,
}

impl LaunchEnv {
    /// The words to type for `argv` in a shell with POSIX command syntax.
    ///
    /// With an allow-list the words are `sh -c '<script>'`: the script, not the interactive
    /// shell, runs the `env -i` re-exports, so the same line works in fish, csh, or nushell.
    /// Prefix families (`LC_*`) are enumerated by the script from the live environment; the
    /// exact names use the unquoted `${NAME+"NAME=$NAME"}`, which leaves an unset variable
    /// unset and keeps a set value as one word.
    #[cfg(unix)]
    pub(crate) fn posix_command(
        &self,
        argv: &[String],
        quote: fn(&str) -> String,
    ) -> Option<String> {
        let Some(allow) = &self.allow else {
            if self.assignments.is_empty() {
                return crate::platform::join_shell_command(argv, quote);
            }
            let mut words = Vec::with_capacity(self.assignments.len() + argv.len() + 1);
            words.push("env".to_string());
            words.extend(
                self.assignments
                    .iter()
                    .map(|(name, value)| format!("{name}={value}")),
            );
            words.extend_from_slice(argv);
            return crate::platform::join_shell_command(&words, quote);
        };
        let mut script = String::new();
        if !allow.prefixes.is_empty() {
            let pattern = format!("^({})[A-Za-z0-9_]*=", allow.prefixes.join("|"));
            script
                .push_str("IFS=$(printf \"\\nX\"); IFS=${IFS%X}; set -f; set -- $(env | grep -E ");
            script.push_str(&quote_sh_double(&pattern));
            script.push_str("); ");
        }
        script.push_str("exec env -i");
        for name in &allow.names {
            script.push_str(&format!(r#" ${{{name}+"{name}=${name}"}}"#));
        }
        if !allow.prefixes.is_empty() {
            script.push_str(" \"$@\"");
        }
        for (name, value) in &self.assignments {
            script.push(' ');
            script.push_str(&quote_sh_double(&format!("{name}={value}")));
        }
        for arg in argv {
            script.push(' ');
            script.push_str(&quote_sh_double(arg));
        }
        crate::platform::join_shell_command(&["sh".to_string(), "-c".to_string(), script], quote)
    }

    /// The script to type for `body` (the launch line in PowerShell syntax). The session's
    /// own variables are restored afterwards, so the pane keeps its environment once the
    /// agent exits.
    pub(crate) fn powershell_command(&self, body: String) -> String {
        let mut script = String::new();
        let mut restore_all = false;
        if let Some(allow) = &self.allow {
            restore_all = true;
            let names = allow
                .names
                .iter()
                .map(|name| crate::platform::quote_powershell_arg(name))
                .collect::<Vec<_>>()
                .join(",");
            script.push_str(&format!(
                "$orbix_keep = @({names}); $orbix_removed = @{{}}; \
                 Get-ChildItem Env: | Where-Object {{ $orbix_keep -notcontains $_.Name"
            ));
            if !allow.prefixes.is_empty() {
                let pattern = format!("^({})", allow.prefixes.join("|"));
                script.push_str(&format!(
                    " -and $_.Name -notmatch {}",
                    crate::platform::quote_powershell_arg(&pattern)
                ));
            }
            script.push_str(
                " } | ForEach-Object { $orbix_removed[$_.Name] = $_.Value; \
                 Remove-Item \"Env:$($_.Name)\" -ErrorAction SilentlyContinue }; ",
            );
        }
        for (index, (name, value)) in self.assignments.iter().enumerate() {
            if restore_all {
                script.push_str(&format!(
                    "if (-not $orbix_removed.ContainsKey({name})) {{ $orbix_removed[{name}] = $null }}; "
                ));
            } else {
                script.push_str(&format!("$orbix_env_{index} = $env:{name}; "));
            }
            script.push_str(&format!(
                "$env:{name} = {}; ",
                crate::platform::quote_powershell_arg(value)
            ));
        }
        script.push_str("try { ");
        script.push_str(&body);
        script.push_str(" } finally {");
        if restore_all {
            script.push_str(
                " $orbix_removed.GetEnumerator() | ForEach-Object { \
                 [Environment]::SetEnvironmentVariable($_.Name, $_.Value) };",
            );
        } else {
            for (index, (name, _)) in self.assignments.iter().enumerate() {
                script.push_str(&format!(
                    " [Environment]::SetEnvironmentVariable({name}, $orbix_env_{index});",
                ));
            }
        }
        script.push_str(" }");
        script
    }
}

/// Double-quoted for a POSIX `sh -c` script: no single quotes, so the outer line stays one
/// plain word for shells whose quoting differs from POSIX.
#[cfg(unix)]
fn quote_sh_double(value: &str) -> String {
    let mut quoted = String::with_capacity(value.len() + 2);
    quoted.push('"');
    for ch in value.chars() {
        if matches!(ch, '\\' | '"' | '$' | '`') {
            quoted.push('\\');
        }
        quoted.push(ch);
    }
    quoted.push('"');
    quoted
}

/// One identity slot: a per-kind configuration home under `<config_dir>/slots/`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AgentSlot {
    pub name: String,
    pub dir: PathBuf,
}

pub(crate) fn valid_slot_name(name: &str) -> bool {
    !name.is_empty()
        && name.len() <= 64
        && !name.starts_with('.')
        && name
            .chars()
            .all(|ch| ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_' | '.'))
}

/// Resolves `<slots_dir>/<kind>/<slot>` and makes sure the directory exists and is private.
pub(crate) fn prepare_slot(
    kind: &str,
    slot: &str,
    slots_dir: &Path,
) -> Result<AgentSlot, SlotError> {
    if !valid_slot_name(slot) {
        return Err(SlotError::InvalidName);
    }
    let dir = slots_dir.join(kind).join(slot);
    match crate::platform::create_private_dir(&dir) {
        Ok(()) => {}
        Err(err) => {
            tracing::warn!(dir = %dir.display(), %err, "failed to create agent slot directory");
            return Err(SlotError::Unavailable);
        }
    }
    Ok(AgentSlot {
        name: slot.to_string(),
        dir: crate::worktree::canonical_or_original(&dir),
    })
}

#[derive(Debug)]
pub(crate) enum SlotError {
    InvalidName,
    Unavailable,
}

/// A slot directory with its disk usage, as reported by `agent slots`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SlotUsage {
    pub kind: String,
    pub name: String,
    pub dir: PathBuf,
    pub size_bytes: u64,
    /// Modification time of the newest file inside the slot, in milliseconds since the epoch.
    pub last_used_ms: Option<u64>,
}

/// Lists the slot directories under `slots_dir`, newest use first.
pub(crate) fn list_slots(slots_dir: &Path, kind: Option<&str>) -> std::io::Result<Vec<SlotUsage>> {
    let root = slots_dir.to_path_buf();
    let mut slots = Vec::new();
    for kind_entry in read_dir(&root)? {
        if !kind_entry.file_type()?.is_dir() {
            continue;
        }
        let kind_name = kind_entry.file_name().to_string_lossy().into_owned();
        if kind.is_some_and(|kind| kind != kind_name) {
            continue;
        }
        for slot_entry in read_dir(&kind_entry.path())? {
            if !slot_entry.file_type()?.is_dir() {
                continue;
            }
            let dir = slot_entry.path();
            let (size_bytes, last_used_ms) = directory_usage(&dir);
            slots.push(SlotUsage {
                kind: kind_name.clone(),
                name: slot_entry.file_name().to_string_lossy().into_owned(),
                dir,
                size_bytes,
                last_used_ms,
            });
        }
    }
    slots.sort_by(|left, right| {
        right
            .last_used_ms
            .cmp(&left.last_used_ms)
            .then_with(|| left.kind.cmp(&right.kind))
            .then_with(|| left.name.cmp(&right.name))
    });
    Ok(slots)
}

fn read_dir(path: &Path) -> std::io::Result<Vec<std::fs::DirEntry>> {
    let entries = match std::fs::read_dir(path) {
        Ok(entries) => entries,
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut entries: Vec<_> = entries.collect::<Result<_, _>>()?;
    entries.sort_by_key(|entry| entry.file_name());
    Ok(entries)
}

/// Total file size and newest modification time below `dir`, without following symlinks.
/// Entries that cannot be read are skipped: a listing must not fail on one locked file.
fn directory_usage(dir: &Path) -> (u64, Option<u64>) {
    let mut size = 0_u64;
    let mut newest: Option<std::time::SystemTime> = None;
    let mut pending = vec![dir.to_path_buf()];
    while let Some(path) = pending.pop() {
        let Ok(entries) = std::fs::read_dir(&path) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            if metadata.file_type().is_symlink() {
                continue;
            }
            if metadata.is_dir() {
                pending.push(entry.path());
                continue;
            }
            size = size.saturating_add(metadata.len());
            if let Ok(modified) = metadata.modified() {
                newest = Some(newest.map_or(modified, |current| current.max(modified)));
            }
        }
    }
    (size, newest.and_then(unix_ms))
}

fn unix_ms(time: std::time::SystemTime) -> Option<u64> {
    time.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn quote(value: &str) -> String {
        format!("'{value}'")
    }

    #[cfg(unix)]
    fn words(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    fn policy(passthrough: &[&str], fixed: &[(&str, &str)]) -> EnvPolicy {
        EnvPolicy::new(
            true,
            &passthrough
                .iter()
                .map(|entry| (*entry).to_string())
                .collect::<Vec<_>>(),
            &fixed
                .iter()
                .map(|(name, value)| ((*name).to_string(), (*value).to_string()))
                .collect(),
        )
    }

    /// The whole typed line, run by the shell Orbix types it into. `env` stands in for the
    /// agent and prints the environment it was started with.
    #[cfg(unix)]
    fn environment_after_launch(
        typed: &str,
        shell_env: &[(&str, &str)],
    ) -> BTreeMap<String, String> {
        let mut command = std::process::Command::new("sh");
        command.arg("-c").arg(typed).env_clear();
        for (name, value) in shell_env {
            command.env(name, value);
        }
        let output = command.output().expect("sh runs the typed line");
        assert!(
            output.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .filter_map(|line| {
                line.split_once('=')
                    .map(|(name, value)| (name.to_string(), value.to_string()))
            })
            .collect()
    }

    #[test]
    fn policy_sorts_allow_lists_and_keeps_only_safe_fixed_keys() {
        let env = policy(
            &["OPENAI_*", "EDITOR", "bad name", "9*", "CLAUDE_CODE_*"],
            &[
                ("OTEL_EXPORTER_OTLP_ENDPOINT", "http://localhost:4318"),
                ("BAD-KEY", "x"),
            ],
        );
        assert_eq!(
            env.prefixes,
            ["CLAUDE_CODE_", "LC_", "OPENAI_", "ORBIX_", "OTEL_", "XDG_"]
        );
        assert!(env.names.windows(2).all(|pair| pair[0] < pair[1]), "sorted");
        assert_eq!(env.names.iter().filter(|name| *name == "EDITOR").count(), 1);
        assert_eq!(
            env.fixed,
            [(
                "OTEL_EXPORTER_OTLP_ENDPOINT".to_string(),
                "http://localhost:4318".to_string()
            )]
        );
        assert_eq!(
            invalid_passthrough_entries(&["EDITOR".into(), "bad name".into(), "9*".into()]),
            ["bad name".to_string(), "9*".to_string()]
        );
    }

    #[test]
    fn env_overrides_reject_unsafe_names_and_values() {
        assert_eq!(check_env_override("PATH", None), Ok(()));
        assert_eq!(check_env_override("KEY", Some("v;1 $x")), Ok(()));
        assert!(
            check_env_override("KEY", Some("v\t1")).is_err(),
            "control characters"
        );
        let err = check_env_override("A B", Some("x")).unwrap_err();
        assert!(err.contains("\"A B\""), "{err}");
        let err = check_env_override("KEY", Some("line\nbreak")).unwrap_err();
        assert!(err.contains("KEY"), "{err}");
        assert!(check_env_override("A-B", None).is_err());
        assert!(check_env_override("", None).is_err());
    }

    #[cfg(unix)]
    #[test]
    fn inherited_environment_only_sets_assignments_ahead_of_the_agent_argv() {
        let env = LaunchEnv {
            allow: None,
            assignments: vec![(
                "CLAUDE_CONFIG_DIR".into(),
                "/home/me with space/slots/claude/work".into(),
            )],
        };
        assert_eq!(
            env.posix_command(&words(&["claude", "--model", "sonnet"]), quote).as_deref(),
            Some("'env' 'CLAUDE_CONFIG_DIR=/home/me with space/slots/claude/work' 'claude' '--model' 'sonnet'")
        );
        assert_eq!(
            env.powershell_command("& 'codex'".into()),
            "$orbix_env_0 = $env:CLAUDE_CONFIG_DIR; $env:CLAUDE_CONFIG_DIR = '/home/me with space/slots/claude/work'; try { & 'codex' } finally { [Environment]::SetEnvironmentVariable(CLAUDE_CONFIG_DIR, $orbix_env_0); }"
        );
        assert_eq!(
            LaunchEnv::default()
                .posix_command(&words(&["pi"]), quote)
                .as_deref(),
            Some("'pi'"),
            "nothing to change leaves the plain command"
        );
    }

    /// The POSIX quoting the platforms use: bare when safe, single-quoted otherwise.
    #[cfg(unix)]
    fn shell_quote(value: &str) -> String {
        if !value.is_empty()
            && value.chars().all(|ch| {
                ch.is_ascii_alphanumeric()
                    || matches!(ch, '@' | '_' | '+' | '=' | ':' | ',' | '.' | '/' | '-')
            })
        {
            return value.to_string();
        }
        format!("'{}'", value.replace('\'', "'\\''"))
    }

    #[cfg(unix)]
    #[test]
    fn allow_listed_posix_command_is_one_plain_single_quoted_word() {
        let env = LaunchEnv {
            allow: Some(AllowList {
                names: words(&["HOME", "PATH"]),
                prefixes: words(&["LC_"]),
            }),
            assignments: vec![("CODEX_HOME".into(), "/slots/codex/work $x".into())],
        };
        let typed = env
            .posix_command(
                &words(&["codex", "--model", "x", "$HOME", "a\"b"]),
                shell_quote,
            )
            .unwrap();
        assert_eq!(
            typed,
            "sh -c 'IFS=$(printf \"\\nX\"); IFS=${IFS%X}; set -f; set -- $(env | grep -E \"^(LC_)[A-Za-z0-9_]*=\"); \
             exec env -i ${HOME+\"HOME=$HOME\"} ${PATH+\"PATH=$PATH\"} \"$@\" \
             \"CODEX_HOME=/slots/codex/work \\$x\" \"codex\" \"--model\" \"x\" \"\\$HOME\" \"a\\\"b\"'"
                .replace("             ", ""),
            "no single quote inside the script, so the line needs no '\\'' escapes for other shells"
        );
        let without_prefixes = LaunchEnv {
            allow: Some(AllowList {
                names: words(&["HOME"]),
                prefixes: Vec::new(),
            }),
            assignments: Vec::new(),
        };
        assert_eq!(
            without_prefixes
                .posix_command(&words(&["pi"]), shell_quote)
                .as_deref(),
            Some("sh -c 'exec env -i ${HOME+\"HOME=$HOME\"} \"pi\"'")
        );
    }

    #[cfg(unix)]
    #[test]
    fn allow_listed_launch_keeps_the_shell_values_and_drops_credentials() {
        let env = policy(
            &["CLAUDE_CODE_*", "OPENCODE_MODEL"],
            &[("OTEL_SERVICE_NAME", "orbix")],
        )
        .launch_env(
            &["CODEX_HOME"],
            vec![
                ("CODEX_HOME".into(), "/tmp/orbix-slots/codex/work".into()),
                ("EXPLICIT_KEY".into(), "sk-explicit".into()),
            ],
            &["MY_TOOL_TOKEN".into()],
        );
        let typed = env.posix_command(&words(&["env"]), quote).unwrap();
        let kept = environment_after_launch(
            &typed,
            &[
                ("PATH", "/usr/bin:/bin"),
                ("HOME", "/home/me"),
                ("TERM", "xterm-256color"),
                ("LANG", "C.UTF-8"),
                ("LC_ALL", "de_DE.UTF-8"),
                ("XDG_CONFIG_HOME", "/home/me/.config"),
                ("ORBIX_PANE_ID", "w1-2"),
                ("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC", "1"),
                ("OPENCODE_MODEL", "x"),
                ("MY_TOOL_TOKEN", "tool"),
                ("ANTHROPIC_API_KEY", "sk-leaked"),
                ("OPENAI_API_KEY", "sk-leaked"),
                ("AWS_SECRET_ACCESS_KEY", "leaked"),
                ("GITHUB_TOKEN", "ghp_leaked"),
                ("CLAUDE_CONFIG_DIR", "/old/claude"),
                ("SHLVL", "1"),
            ],
        );
        let value = |name: &str| kept.get(name).map(String::as_str);
        assert_eq!(value("PATH"), Some("/usr/bin:/bin"));
        assert_eq!(value("HOME"), Some("/home/me"));
        assert_eq!(value("TERM"), Some("xterm-256color"));
        assert_eq!(value("LANG"), Some("C.UTF-8"));
        assert_eq!(value("LC_ALL"), Some("de_DE.UTF-8"));
        assert_eq!(value("XDG_CONFIG_HOME"), Some("/home/me/.config"));
        assert_eq!(value("ORBIX_PANE_ID"), Some("w1-2"));
        assert_eq!(value("CLAUDE_CODE_DISABLE_NONESSENTIAL_TRAFFIC"), Some("1"));
        assert_eq!(value("OPENCODE_MODEL"), Some("x"));
        assert_eq!(value("MY_TOOL_TOKEN"), Some("tool"));
        assert_eq!(value("CODEX_HOME"), Some("/tmp/orbix-slots/codex/work"));
        assert_eq!(value("EXPLICIT_KEY"), Some("sk-explicit"));
        assert_eq!(value("OTEL_SERVICE_NAME"), Some("orbix"));
        for dropped in [
            "ANTHROPIC_API_KEY",
            "OPENAI_API_KEY",
            "AWS_SECRET_ACCESS_KEY",
            "GITHUB_TOKEN",
            "CLAUDE_CONFIG_DIR",
            "SHLVL",
            "EDITOR",
            "PAGER",
        ] {
            assert_eq!(value(dropped), None, "{dropped} must be absent, not empty");
        }
    }

    #[cfg(unix)]
    #[test]
    fn inherited_launch_passes_credentials_through_when_stripping_is_off() {
        let env = EnvPolicy::new(false, &[], &BTreeMap::new()).launch_env(&[], vec![], &[]);
        let typed = env.posix_command(&words(&["env"]), quote).unwrap();
        let kept = environment_after_launch(
            &typed,
            &[("PATH", "/usr/bin:/bin"), ("ANTHROPIC_API_KEY", "sk-kept")],
        );
        assert_eq!(
            kept.get("ANTHROPIC_API_KEY").map(String::as_str),
            Some("sk-kept")
        );
    }

    #[test]
    fn allow_listed_powershell_removes_other_variables_and_restores_the_session() {
        let env = policy(&["CLAUDE_CODE_*"], &[]).launch_env(
            &["CODEX_HOME"],
            vec![("CODEX_HOME".into(), r"C:\slots\codex\work".into())],
            &[],
        );
        let script = env.powershell_command("& 'codex'".into());
        let start = "$orbix_keep = @(APPDATA,CODEX_HOME,COLORTERM,";
        assert!(script.starts_with(start), "{script}");
        assert!(script.contains(
            "Get-ChildItem Env: | Where-Object { $orbix_keep -notcontains $_.Name -and $_.Name -notmatch '^(CLAUDE_CODE_|LC_|ORBIX_|OTEL_|XDG_)' } | ForEach-Object { $orbix_removed[$_.Name] = $_.Value; Remove-Item \"Env:$($_.Name)\" -ErrorAction SilentlyContinue }; "
        ), "{script}");
        assert!(script.contains(
            "if (-not $orbix_removed.ContainsKey(CODEX_HOME)) { $orbix_removed[CODEX_HOME] = $null }; $env:CODEX_HOME = 'C:\\slots\\codex\\work'; try { & 'codex' } finally { $orbix_removed.GetEnumerator() | ForEach-Object { [Environment]::SetEnvironmentVariable($_.Name, $_.Value) }; }"
        ), "{script}");
    }

    fn hours_ago(hours: u64) -> std::time::SystemTime {
        std::time::SystemTime::now() - std::time::Duration::from_secs(hours * 3600)
    }

    fn write_with_mtime(path: PathBuf, contents: &str, modified: std::time::SystemTime) {
        std::fs::write(&path, contents).unwrap();
        std::fs::OpenOptions::new()
            .write(true)
            .open(&path)
            .unwrap()
            .set_modified(modified)
            .unwrap();
    }

    /// Filesystems may round timestamps, so compare to the second.
    fn near(expected: u64, actual: u64) -> bool {
        (i64::try_from(expected).unwrap() - i64::try_from(actual).unwrap()).abs() < 1000
    }

    #[test]
    fn slot_names_stay_shell_safe() {
        for name in ["work", "client-a", "personal_2", "a.b"] {
            assert!(valid_slot_name(name), "{name}");
        }
        for name in ["", ".", "..", "../x", "a/b", "a\\b", ".hidden", "a b", "é"] {
            assert!(!valid_slot_name(name), "{name:?}");
        }
    }

    #[test]
    fn prepare_slot_creates_a_private_directory_under_the_slots_dir() {
        let base = std::env::temp_dir().join(format!("orbix-slot-{}", std::process::id()));
        let slots = base.join("slots");
        let slot = prepare_slot("claude", "work", &slots).unwrap();
        assert_eq!(slot.name, "work");
        assert_eq!(slot.dir, slots.join("claude").join("work"));
        assert!(slot.dir.is_dir());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&slot.dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o700);
        }
        assert!(matches!(
            prepare_slot("claude", "../escape", &slots),
            Err(SlotError::InvalidName)
        ));
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn list_slots_reports_usage_newest_first_and_filters_by_kind() {
        let base = std::env::temp_dir().join(format!("orbix-slots-{}", std::process::id()));
        let slots = base.join("slots");
        let claude = prepare_slot("claude", "old", &slots).unwrap();
        let codex = prepare_slot("codex", "new", &slots).unwrap();
        // Pinned modification times keep "newest first" independent of write ordering.
        write_with_mtime(claude.dir.join("settings.json"), "12345", hours_ago(2));
        std::fs::create_dir_all(codex.dir.join("sessions")).unwrap();
        write_with_mtime(
            codex.dir.join("sessions").join("a.jsonl"),
            "1234567890",
            hours_ago(1),
        );
        write_with_mtime(codex.dir.join("not-a-dir"), "x", hours_ago(3));
        std::fs::write(slots.join("stray"), "x").unwrap();

        let all = list_slots(&slots, None).unwrap();
        assert_eq!(
            all.iter()
                .map(|slot| (slot.kind.as_str(), slot.name.as_str()))
                .collect::<Vec<_>>(),
            [("codex", "new"), ("claude", "old")],
            "the newest modification wins and both report their recursive size"
        );
        assert_eq!(
            all[0].size_bytes, 11,
            "every file below the slot counts, including loose ones"
        );
        assert_eq!(all[1].size_bytes, 5);
        assert!(near(
            all[0].last_used_ms.unwrap(),
            unix_ms(hours_ago(1)).unwrap()
        ));
        assert!(near(
            all[1].last_used_ms.unwrap(),
            unix_ms(hours_ago(2)).unwrap()
        ));
        assert!(all[0].last_used_ms > all[1].last_used_ms);
        assert_eq!(
            list_slots(&slots, Some("claude")).unwrap()[0].kind,
            "claude"
        );
        assert!(list_slots(&slots, Some("pi")).unwrap().is_empty());
        assert!(list_slots(&base.join("missing"), None).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&base);
    }
}
