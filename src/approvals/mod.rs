//! Approvals: every agent blocked on an approval or question dialog, the
//! dialog classes a policy can match, and the policy that answers them.
//!
//! [`classes`] reads a blocked agent's dialog and names what it asks for;
//! [`policy`] decides what `[approvals.policy.<kind>]` says about that class;
//! [`BlockedEpisodes`] remembers, per pane, when the agent became blocked and
//! which dialog was last answered automatically, so one dialog is answered
//! once. The server applies all of it; the CLI, the inbox, and the journal
//! only read what it produces.

pub(crate) mod classes;
pub(crate) mod policy;

use std::collections::HashMap;

pub(crate) use classes::{answer_keys, catalog_kind, classes, classify};
pub(crate) use policy::{auto_answers, evaluate, Verdict};

/// Lines of the blocking dialog kept per agent.
pub(crate) const EXCERPT_LINES: usize = 12;

/// The last lines of a detection snapshot, trailing whitespace and blank
/// lines removed: what the inbox shows of a dialog.
pub(crate) fn excerpt(text: &str) -> String {
    let mut lines: Vec<&str> = text.lines().map(str::trim_end).collect();
    while lines.last().is_some_and(|line| line.is_empty()) {
        lines.pop();
    }
    let start = lines.len().saturating_sub(EXCERPT_LINES);
    lines[start..]
        .iter()
        .skip_while(|line| line.is_empty())
        .copied()
        .collect::<Vec<_>>()
        .join("\n")
}

/// `2m04s`-style age for the list and the inbox.
pub(crate) fn format_age(ms: u64) -> String {
    let seconds = ms / 1000;
    let (unit, amount, rest, rest_unit) = if seconds >= 86_400 {
        ("d", seconds / 86_400, (seconds % 86_400) / 3_600, "h")
    } else if seconds >= 3_600 {
        ("h", seconds / 3_600, (seconds % 3_600) / 60, "m")
    } else if seconds >= 60 {
        ("m", seconds / 60, seconds % 60, "s")
    } else {
        return format!("{seconds}s");
    };
    if rest == 0 {
        format!("{amount}{unit}")
    } else {
        format!("{amount}{unit}{rest:02}{rest_unit}")
    }
}

/// Per-pane bookkeeping for blocked agents, keyed by terminal id: when each
/// agent became blocked, and which dialog was last answered automatically, so
/// one dialog is answered once even if detection flickers out of `blocked`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct BlockedEpisodes {
    episodes: HashMap<String, BlockedEpisode>,
    /// Digest of the dialog last answered automatically, per terminal. It
    /// outlives the episode so a dialog that stays on screen through a
    /// detection flicker is not answered twice.
    auto_answered: HashMap<String, String>,
}

/// One stretch of an agent being blocked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockedEpisode {
    /// When the agent became blocked, in Unix milliseconds.
    pub since_ms: u64,
}

impl BlockedEpisodes {
    /// Records a state observation. Returns `true` when the agent just became
    /// blocked; any other state ends the episode.
    pub(crate) fn observe(&mut self, terminal_id: &str, blocked: bool, now_ms: u64) -> bool {
        if !blocked {
            self.episodes.remove(terminal_id);
            return false;
        }
        if self.episodes.contains_key(terminal_id) {
            return false;
        }
        self.episodes
            .insert(terminal_id.to_owned(), BlockedEpisode { since_ms: now_ms });
        true
    }

    /// The open episode of a blocked agent.
    pub(crate) fn get(&self, terminal_id: &str) -> Option<&BlockedEpisode> {
        self.episodes.get(terminal_id)
    }

    /// Forgets a pane that is gone.
    pub(crate) fn remove(&mut self, terminal_id: &str) {
        self.episodes.remove(terminal_id);
        self.auto_answered.remove(terminal_id);
    }

    /// Whether the dialog with `digest` is the one last answered automatically.
    pub(crate) fn auto_answered(&self, terminal_id: &str, digest: &str) -> bool {
        self.auto_answered
            .get(terminal_id)
            .is_some_and(|answered| answered == digest)
    }

    /// Records that the dialog with `digest` was answered automatically.
    pub(crate) fn mark_auto_answered(&mut self, terminal_id: &str, digest: String) {
        self.auto_answered.insert(terminal_id.to_owned(), digest);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ages_read_as_duration_words() {
        assert_eq!(format_age(0), "0s");
        assert_eq!(format_age(59_999), "59s");
        assert_eq!(format_age(60_000), "1m");
        assert_eq!(format_age(124_000), "2m04s");
        assert_eq!(format_age(7_200_000), "2h");
        assert_eq!(format_age(9_060_000), "2h31m");
        assert_eq!(format_age(86_400_000), "1d");
        assert_eq!(format_age(104_400_000), "1d05h");
    }

    #[test]
    fn excerpt_keeps_the_last_trimmed_lines() {
        assert_eq!(excerpt("  a  \n\nb\n\n\n"), "  a\n\nb");
        let long: String = (0..20).map(|n| format!("line {n}\n")).collect();
        assert_eq!(
            excerpt(&long),
            (8..20)
                .map(|n| format!("line {n}"))
                .collect::<Vec<_>>()
                .join("\n")
        );
        assert_eq!(excerpt(""), "");
    }

    #[test]
    fn an_episode_opens_when_blocked_and_closes_when_not() {
        let mut episodes = BlockedEpisodes::default();
        assert!(!episodes.observe("t1", false, 10));
        assert!(episodes.observe("t1", true, 20), "entered blocked");
        assert_eq!(episodes.get("t1").unwrap().since_ms, 20);
        // Staying blocked keeps the same episode and its start time.
        assert!(!episodes.observe("t1", true, 30));
        assert_eq!(episodes.get("t1").unwrap().since_ms, 20);
        assert!(!episodes.observe("t1", false, 40));
        assert!(episodes.get("t1").is_none());
        // A new block is a new episode.
        assert!(episodes.observe("t1", true, 50));
        assert_eq!(episodes.get("t1").unwrap().since_ms, 50);
        assert!(episodes.observe("t2", true, 60));
        episodes.remove("t2");
        assert!(episodes.get("t2").is_none());
        // An unknown pane is harmless.
        assert!(!episodes.observe("t9", false, 70));
    }

    #[test]
    fn an_answered_dialog_is_not_answered_again_across_a_flicker() {
        let mut episodes = BlockedEpisodes::default();
        assert!(!episodes.auto_answered("t1", "digest"));
        episodes.mark_auto_answered("t1", "digest".into());
        assert!(episodes.auto_answered("t1", "digest"));
        assert!(
            !episodes.auto_answered("t1", "other"),
            "a new dialog is a new answer"
        );
        assert!(
            !episodes.auto_answered("t2", "digest"),
            "digests are per pane"
        );
        // The digest outlives the episode but not the pane.
        assert!(episodes.observe("t1", true, 10));
        assert!(
            !episodes.observe("t1", false, 20),
            "leaving blocked ends the episode"
        );
        assert!(episodes.observe("t1", true, 30));
        assert!(episodes.auto_answered("t1", "digest"));
        episodes.remove("t1");
        assert!(!episodes.auto_answered("t1", "digest"));
    }
}
