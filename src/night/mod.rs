//! Overnight autonomous mode: `orbix night ...`.
//!
//! Mines ideas from the user's own notes, agent sessions, and repositories,
//! then runs the installed coding agents headless on them while the user
//! sleeps, within each agent's usage limits. Nothing here touches the TUI or
//! the server; `cli::night` is the only caller. Ideas and prompts are treated
//! as data, secrets are redacted before anything enters a prompt, and every
//! agent runs inside its own task folder with pushing and publishing denied
//! through the agent's own permission flags where it has them.

pub(crate) mod agents;
pub(crate) mod awake;
pub(crate) mod clock;
pub(crate) mod events;
pub(crate) mod ideas;
pub(crate) mod limits;
pub(crate) mod prompts;
pub(crate) mod report;
pub(crate) mod run;
pub(crate) mod runner;
pub(crate) mod schedule;
pub(crate) mod serve;
pub(crate) mod sources;
pub(crate) mod status;
pub(crate) mod tasks;
pub(crate) mod usage;
pub(crate) mod util;

use std::collections::BTreeSet;
use std::path::PathBuf;
use std::sync::Mutex;

use crate::config::NightConfig;

/// The nights whose budget was breached, by night id, as `budget::stop` tells
/// the night's workers to end their agents.
static BUDGET_HITS: Mutex<BTreeSet<String>> = Mutex::new(BTreeSet::new());

/// Records that `night_id` spent its `--max-cost`.
pub(crate) fn budget_exceeded(night_id: &str) {
    BUDGET_HITS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(night_id.to_owned());
}

/// Whether `night_id` has breached its budget since it started.
pub(crate) fn budget_hit(night_id: &str) -> bool {
    BUDGET_HITS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .contains(night_id)
}

/// Forgets `night_id`'s breach, when its night ends.
pub(crate) fn budget_hit_clear(night_id: &str) {
    BUDGET_HITS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .remove(night_id);
}

/// Where night mode keeps its own files: the pinned queue and the history of
/// finished ideas, under Orbix's state folder.
pub(crate) fn state_dir() -> PathBuf {
    crate::config::state_dir().join("night")
}

/// The folder the night folders go in, from the config (`~` expanded) or as
/// given on the command line (a relative folder is read from where the user
/// runs the command).
pub(crate) fn out_dir(configured: &str, given: Option<&str>) -> PathBuf {
    let folder = given.filter(|g| !g.trim().is_empty()).unwrap_or(configured);
    match std::env::current_dir() {
        Ok(cwd) if !crate::worktree::expand_tilde_path(folder).is_absolute() => cwd.join(folder),
        _ => crate::worktree::expand_tilde_path(folder),
    }
}

/// The home folder, for the default session and notes folders.
pub(crate) fn home_dir() -> PathBuf {
    crate::worktree::expand_tilde_path("~")
}

impl NightConfig {
    /// The out folder, `~` expanded.
    pub(crate) fn out_folder(&self) -> PathBuf {
        out_dir(&self.out, None)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_out_folder_follows_the_config_or_the_flag_and_makes_relative_paths_absolute() {
        let _guard = crate::config::test_config_env_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert_eq!(
            NightConfig::default().out_folder(),
            home_dir().join("orbix").join("night")
        );
        let cwd = std::env::current_dir().unwrap();
        assert_eq!(out_dir("~/orbix/night", Some("nights")), cwd.join("nights"));
        assert_eq!(
            out_dir("~/orbix/night", Some("  ")),
            home_dir().join("orbix").join("night")
        );
        assert_eq!(
            out_dir("relative/out", None),
            cwd.join("relative").join("out")
        );
        assert!(state_dir().ends_with("night"));
    }
}
