//! Environment placed in front of an agent command that is typed into a pane's shell.
//!
//! The pane's shell owns the environment; Orbix only chooses the words that are typed.
//! Variables are therefore re-exported by the shell itself (`env -i` plus an allow-list),
//! never copied from the server's process environment, so values a user exports later in
//! the shell still reach the agent while everything else is dropped.

use std::path::{Path, PathBuf};

/// Environment variables a started agent runs with, beyond what its pane's shell exports.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct LaunchEnv {
    /// `NAME=value` pairs set for the agent process, in typed order.
    pub assignments: Vec<(String, String)>,
}

impl LaunchEnv {
    /// The words to type for `argv` in a shell with POSIX command syntax.
    pub(crate) fn posix_command(
        &self,
        argv: &[String],
        quote: fn(&str) -> String,
    ) -> Option<String> {
        let mut words = Vec::with_capacity(self.assignments.len() + argv.len() + 1);
        words.push("env".to_string());
        words.extend(
            self.assignments
                .iter()
                .map(|(name, value)| format!("{name}={value}")),
        );
        words.extend_from_slice(argv);
        crate::platform::join_shell_command(&words, quote)
    }

    /// The script to type for `body` (the launch line in PowerShell syntax), restoring the
    /// session's own variables afterwards so the pane keeps its environment once the agent exits.
    pub(crate) fn powershell_command(&self, body: String) -> String {
        let mut script = String::new();
        for (index, (name, value)) in self.assignments.iter().enumerate() {
            let saved = format!("$orbix_env_{index}");
            script.push_str(&format!("{saved} = $env:{name}; "));
            script.push_str(&format!(
                "$env:{name} = {}; ",
                crate::platform::quote_powershell_arg(value)
            ));
        }
        script.push_str("try { ");
        script.push_str(&body);
        script.push_str(" } finally {");
        for (index, (name, _)) in self.assignments.iter().enumerate() {
            script.push_str(&format!(
                " [Environment]::SetEnvironmentVariable({}, $orbix_env_{index});",
                crate::platform::quote_powershell_arg(name)
            ));
        }
        script.push_str(" }");
        script
    }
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

    fn quote(value: &str) -> String {
        format!("'{value}'")
    }

    fn words(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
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
    fn posix_command_sets_assignments_ahead_of_the_agent_argv() {
        let env = LaunchEnv {
            assignments: vec![(
                "CLAUDE_CONFIG_DIR".into(),
                "/home/me with space/slots/claude/work".into(),
            )],
        };
        assert_eq!(
            env.posix_command(&words(&["claude", "--model", "sonnet"]), quote).as_deref(),
            Some("'env' 'CLAUDE_CONFIG_DIR=/home/me with space/slots/claude/work' 'claude' '--model' 'sonnet'")
        );
    }

    #[test]
    fn powershell_command_restores_the_session_after_the_agent_exits() {
        let env = LaunchEnv {
            assignments: vec![(
                "CODEX_HOME".into(),
                r"C:\Users\me it's\slots\codex\work".into(),
            )],
        };
        assert_eq!(
            env.powershell_command("& 'codex'".into()),
            "$orbix_env_0 = $env:CODEX_HOME; $env:CODEX_HOME = 'C:\\Users\\me it''s\\slots\\codex\\work'; try { & 'codex' } finally { [Environment]::SetEnvironmentVariable(CODEX_HOME, $orbix_env_0); }"
        );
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
