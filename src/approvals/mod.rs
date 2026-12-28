//! Approvals: every agent blocked on an approval or question dialog, the
//! dialog classes a policy can match, and the policy that answers them.
//!
//! [`classes()`] reads a blocked agent's dialog and names what it asks for;
//! [`policy`] decides what `[approvals.policy.<kind>]` says about that class;
//! [`BlockedEpisodes`] remembers, per pane, when the agent became blocked and
//! which dialog was last answered automatically, so one dialog is answered
//! once. The server applies all of it; the CLI, the inbox, and the journal
//! only read what it produces.

pub(crate) mod classes;
pub(crate) mod policy;

use std::collections::HashMap;
use std::time::{Duration, Instant};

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

/// How long an agent must stay unblocked before the dialog it was answered
/// counts as new: long enough for a detection flicker to pass, short enough
/// that a retry after a deny is answered on its own merits.
const UNBLOCKED_GRACE_MS: u64 = 2_000;

/// Automatic answers one blocked episode gets at most.
pub(crate) const ANSWERS_PER_EPISODE: usize = 1;

/// How often a blocked agent's dialog is read again for the policy while the
/// agent stays blocked: a dialog whose options render after detection fired is
/// answered on the next read instead of never.
pub(crate) const RECHECK_INTERVAL: Duration = Duration::from_millis(250);

/// Per-pane bookkeeping for blocked agents, keyed by terminal id: when each
/// agent became blocked, the dialog last evaluated against the policy, and
/// which dialog was last answered automatically, so one dialog is answered
/// once even if detection flickers out of `blocked`.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(crate) struct BlockedEpisodes {
    episodes: HashMap<String, BlockedEpisode>,
    /// Per terminal, the dialog last answered automatically and, once the agent
    /// is seen unblocked, when that was. The digest outlives the episode so a
    /// dialog that stays on screen through a flicker is not answered twice, and
    /// is forgotten after [`UNBLOCKED_GRACE_MS`] unblocked so a dialog the agent
    /// shows again later is answered again.
    auto_answered: HashMap<String, AnsweredDialog>,
}

/// One stretch of an agent being blocked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BlockedEpisode {
    /// When the agent became blocked, in Unix milliseconds.
    pub since_ms: u64,
    /// Digest of the dialog the policy last evaluated in this episode: the
    /// policy skips a screen it has already read.
    evaluated_digest: Option<String>,
    /// The dialog as last read, whatever the policy did with it: its digest and
    /// when. A dialog is only answered once two reads at least a recheck apart
    /// saw the same screen, so a dialog still rendering, or redrawing a spinner
    /// or a timer between reads, is left alone.
    last_read: Option<(String, Instant)>,
    /// Dialogs answered automatically in this episode. One episode gets one
    /// answer: a screen that keeps changing is not answered over and over.
    answers: usize,
    /// When the policy reads the dialog again, in server monotonic time.
    next_recheck: Instant,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct AnsweredDialog {
    digest: String,
    unblocked_since_ms: Option<u64>,
}

impl BlockedEpisodes {
    /// Records a state observation. Returns `true` when the agent just became
    /// blocked; any other state ends the episode.
    pub(crate) fn observe(&mut self, terminal_id: &str, blocked: bool, now_ms: u64) -> bool {
        // An answer is remembered only across a flicker: once the agent has
        // stayed unblocked for the grace period, the same dialog counts as new.
        let unblocked_for = self
            .auto_answered
            .get(terminal_id)
            .and_then(|answered| answered.unblocked_since_ms)
            .is_some_and(|since| now_ms.saturating_sub(since) >= UNBLOCKED_GRACE_MS);
        if unblocked_for {
            self.auto_answered.remove(terminal_id);
        }
        if !blocked {
            self.episodes.remove(terminal_id);
            if let Some(answered) = self.auto_answered.get_mut(terminal_id) {
                answered.unblocked_since_ms.get_or_insert(now_ms);
            }
            return false;
        }
        if self.episodes.contains_key(terminal_id) {
            return false;
        }
        self.episodes.insert(
            terminal_id.to_owned(),
            BlockedEpisode {
                since_ms: now_ms,
                evaluated_digest: None,
                last_read: None,
                answers: 0,
                next_recheck: Instant::now() + RECHECK_INTERVAL,
            },
        );
        true
    }

    /// The terminals whose blocked dialog the policy reads again at `now`.
    pub(crate) fn due_for_recheck(&self, now: Instant) -> Vec<String> {
        self.episodes
            .iter()
            .filter(|(_, episode)| episode.next_recheck <= now)
            .map(|(terminal_id, _)| terminal_id.clone())
            .collect()
    }

    /// Records that the policy read the terminal's dialog at `now`.
    pub(crate) fn mark_rechecked(&mut self, terminal_id: &str, now: Instant) {
        if let Some(episode) = self.episodes.get_mut(terminal_id) {
            episode.next_recheck = now + RECHECK_INTERVAL;
        }
    }

    /// When the next blocked dialog is read again, if any.
    pub(crate) fn next_recheck(&self) -> Option<Instant> {
        self.episodes
            .values()
            .map(|episode| episode.next_recheck)
            .min()
    }

    /// Records a read of the dialog with `digest` at `now` and tells whether it
    /// is stable: the read before it, at least [`RECHECK_INTERVAL`] earlier, saw
    /// the same screen. Two reads of one redraw closer together prove nothing.
    pub(crate) fn read_stable_digest(
        &mut self,
        terminal_id: &str,
        digest: String,
        now: Instant,
    ) -> bool {
        let Some(episode) = self.episodes.get_mut(terminal_id) else {
            return false;
        };
        let stable = episode.last_read.as_ref().is_some_and(|(seen, at)| {
            *seen == digest && now.duration_since(*at) >= RECHECK_INTERVAL
        });
        episode.last_read = Some((digest, now));
        stable
    }

    /// Whether the episode already answered a dialog automatically.
    pub(crate) fn answer_cap_reached(&self, terminal_id: &str) -> bool {
        self.episodes
            .get(terminal_id)
            .is_some_and(|episode| episode.answers >= ANSWERS_PER_EPISODE)
    }

    /// Records an automatic answer in the open episode.
    pub(crate) fn mark_answered(&mut self, terminal_id: &str) {
        if let Some(episode) = self.episodes.get_mut(terminal_id) {
            episode.answers += 1;
        }
    }

    /// Whether the policy already evaluated the dialog with `digest` in the
    /// open episode.
    pub(crate) fn evaluated(&self, terminal_id: &str, digest: &str) -> bool {
        self.episodes
            .get(terminal_id)
            .is_some_and(|episode| episode.evaluated_digest.as_deref() == Some(digest))
    }

    /// Records that the policy evaluated the dialog with `digest`.
    pub(crate) fn mark_evaluated(&mut self, terminal_id: &str, digest: String) {
        if let Some(episode) = self.episodes.get_mut(terminal_id) {
            episode.evaluated_digest = Some(digest);
        }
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
            .is_some_and(|answered| answered.digest == digest)
    }

    /// Records that the dialog with `digest` was answered automatically.
    pub(crate) fn mark_auto_answered(&mut self, terminal_id: &str, digest: String) {
        self.auto_answered.insert(
            terminal_id.to_owned(),
            AnsweredDialog {
                digest,
                unblocked_since_ms: None,
            },
        );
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
        // The digest outlives a flicker out of blocked ...
        assert!(episodes.observe("t1", true, 10));
        assert!(!episodes.observe("t1", false, 20));
        assert!(episodes.observe("t1", true, 30));
        assert!(episodes.auto_answered("t1", "digest"));
        // ... but not a real unblock: once the agent stayed unblocked for the
        // grace period, the same dialog is answered again.
        assert!(!episodes.observe("t1", false, 40));
        assert!(
            episodes.auto_answered("t1", "digest"),
            "still inside the grace period"
        );
        // The agent shows the dialog again after staying unblocked past the grace.
        assert!(episodes.observe("t1", true, 40 + UNBLOCKED_GRACE_MS));
        assert!(
            !episodes.auto_answered("t1", "digest"),
            "a dialog shown again after a real unblock is a new answer"
        );
        assert!(!episodes.observe("t1", false, 50 + UNBLOCKED_GRACE_MS));
        assert!(!episodes.auto_answered("t1", "digest"));
        episodes.remove("t1");
        assert!(!episodes.auto_answered("t1", "digest"));
    }

    #[test]
    fn a_blocked_dialog_is_rechecked_on_a_cadence() {
        let mut episodes = BlockedEpisodes::default();
        assert!(episodes.next_recheck().is_none());
        assert!(episodes.observe("t1", true, 10));
        assert!(episodes.observe("t2", true, 10));
        let first = episodes.next_recheck().unwrap();
        assert!(first > Instant::now() && first <= Instant::now() + RECHECK_INTERVAL);
        assert!(episodes.due_for_recheck(Instant::now()).is_empty());
        let now = first + Duration::from_millis(1);
        let mut due = episodes.due_for_recheck(now);
        due.sort();
        assert_eq!(due, ["t1".to_owned(), "t2".to_owned()]);
        episodes.mark_rechecked("t1", now);
        assert_eq!(episodes.due_for_recheck(now), ["t2".to_owned()]);
        let next = episodes.next_recheck().unwrap();
        assert!(
            next <= now + RECHECK_INTERVAL,
            "t2 is still on the cadence: {next:?}"
        );
        // The episode's own end removes it from the cadence.
        assert!(!episodes.observe("t2", false, 20));
        assert_eq!(episodes.next_recheck(), Some(now + RECHECK_INTERVAL));
        assert_eq!(
            episodes.due_for_recheck(now + RECHECK_INTERVAL),
            ["t1".to_owned()],
            "only the open episode stays on the cadence"
        );
    }

    #[test]
    fn a_dialog_is_stable_after_two_equal_reads_and_an_episode_answers_once() {
        let mut episodes = BlockedEpisodes::default();
        let t0 = Instant::now();
        let read = |episodes: &mut BlockedEpisodes, digest: &str, later_ms: u64| {
            episodes.read_stable_digest("t1", digest.into(), t0 + Duration::from_millis(later_ms))
        };
        assert!(
            !episodes.read_stable_digest("t9", "a".into(), t0),
            "no episode, nothing stable"
        );
        assert!(episodes.observe("t1", true, 10));
        // The first read has nothing to compare with.
        assert!(!read(&mut episodes, "a", 0));
        // A second read at once saw the same screen but proves nothing: a redraw
        // may simply not have happened yet.
        assert!(!read(&mut episodes, "a", 10));
        // The read a recheck later confirms the screen.
        assert!(read(&mut episodes, "a", 260));
        // A screen that changed since the last read is not stable, whatever came before.
        assert!(!read(&mut episodes, "b", 510));
        assert!(!read(&mut episodes, "a", 760));
        assert!(!episodes.answer_cap_reached("t1"));
        episodes.mark_answered("t1");
        assert!(episodes.answer_cap_reached("t1"));
        // A new episode may answer again.
        assert!(!episodes.observe("t1", false, 20));
        assert!(episodes.observe("t1", true, 30));
        assert!(!episodes.answer_cap_reached("t1"));
        assert!(
            !episodes.read_stable_digest("t1", "a".into(), t0 + Duration::from_secs(1)),
            "reads start over"
        );
    }

    #[test]
    fn the_policy_is_re_evaluated_only_when_the_blocked_screen_changes() {
        let mut episodes = BlockedEpisodes::default();
        assert!(episodes.observe("t1", true, 10));
        assert!(!episodes.evaluated("t1", "half-rendered"));
        episodes.mark_evaluated("t1", "half-rendered".into());
        assert!(episodes.evaluated("t1", "half-rendered"));
        // The options line renders: a new digest is a new evaluation.
        assert!(!episodes.evaluated("t1", "complete"));
        episodes.mark_evaluated("t1", "complete".into());
        assert!(episodes.evaluated("t1", "complete"));
        assert!(!episodes.evaluated("t1", "half-rendered"));
        // A new episode evaluates from scratch.
        assert!(!episodes.observe("t1", false, 20));
        assert!(episodes.observe("t1", true, 30));
        assert!(!episodes.evaluated("t1", "complete"));
        // A pane without an episode evaluates nothing.
        episodes.mark_evaluated("t9", "digest".into());
        assert!(!episodes.evaluated("t9", "digest"));
    }
}
