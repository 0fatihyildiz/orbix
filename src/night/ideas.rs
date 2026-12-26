//! Ideas: the lines mined from notes, sessions, and repositories that say
//! something the user meant to do, merged when they are the same idea and
//! ranked by how often and how recently each came up.

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use time::OffsetDateTime;

use super::redact::redact;
use super::sources::Item;
use super::util;

/// One ranked idea, as `orbix night ideas` lists it and the picker reads it.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct Candidate {
    pub id: usize,
    pub text: String,
    pub sources: Vec<String>,
    pub locations: Vec<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub repo: Option<PathBuf>,
    /// How the session that mentioned it ended, when that looks finished.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ended_with: Option<String>,
    pub mentions: usize,
    pub last_seen: String,
    #[serde(skip)]
    pub score: f64,
    #[serde(skip)]
    pub when: OffsetDateTime,
}

static STRONG: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(ideas?|someday|backlog|wishlist|follow[- ]?ups?|todo|next steps?|not done|later|would be (?:cool|nice|great)|we should (?:build|make|add|try|write)|i want to (?:build|make|write|try|learn)|let'?s (?:build|make)|new (?:product|tool|app|project)|side project|could build)\b",
    )
    .ok()
});
static MEDIUM: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(should|maybe|eventually|explore|research|look into|try out|prototype|experiment)\b")
        .ok()
});
static MARKER_LABEL: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^(?:[-*+]\s+|\d+[.)]\s+)?(\*\*|__)?(?:todo|idea|ideas|next|next steps?|later|someday|follow[- ]?ups?|backlog|not done|wishlist|open questions?)\b\s*(?:\*\*|__)?\s*(?::|[\-–](?:\s|$))(.*)$",
    )
    .ok()
});
static EXCLUDED_HEADING: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"(?i)\b(?:rejected|dropped|discarded|abandoned)\b").ok());
static NOT_DONE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)\bnot\s+done\b").ok());
static DONE: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"(?i)\bdone\b").ok());
static IDEA_HEADING: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)\b(ideas?|to[- ]?dos?|next steps?|later|someday|backlog|wishlist|follow[- ]?ups?|not done|open questions?|roadmap|plans?)\b",
    )
    .ok()
});
static LABEL: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"^\s*(?:(?i:todo|fixme|ideas?)|[A-Z][A-Z0-9_-]*[A-Z0-9])\s*:\s").ok()
});

/// Whether a line starts with an idea marker that has text after it: `TODO: add
/// a menu bar app`, `- **Idea:** ...`, `1. Next steps - ship it`.
pub(crate) fn starts_like_idea(line: &str) -> bool {
    marker_label(line) == Some(true)
}

/// The `Some(with_text)` of a marker label at the start of `line`: `TODO:` with
/// nothing after it is a heading, not an idea.
fn marker_label(line: &str) -> Option<bool> {
    let caps = MARKER_LABEL.as_ref()?.captures(line)?;
    let mut rest = caps.get(2).map_or("", |m| m.as_str()).trim_start();
    if let Some(open) = caps.get(1).map(|m| m.as_str()) {
        rest = rest.strip_prefix(open).unwrap_or(rest);
    }
    Some(!rest.trim().is_empty())
}

/// Whether a Markdown heading introduces ideas: `Ideas`, `Next steps`, `TODO`,
/// but not `Done`, `Rejected ideas`, or `Todoist export`.
pub(crate) fn idea_heading(heading: &str) -> bool {
    if EXCLUDED_HEADING
        .as_ref()
        .is_some_and(|re| re.is_match(heading))
    {
        return false;
    }
    let without_not_done = NOT_DONE
        .as_ref()
        .map(|re| re.replace_all(heading, ""))
        .unwrap_or_else(|| heading.into());
    if DONE
        .as_ref()
        .is_some_and(|re| re.is_match(&without_not_done))
    {
        return false;
    }
    IDEA_HEADING.as_ref().is_some_and(|re| re.is_match(heading))
}

/// How much a piece of text reads like an idea: 2 per strong marker and 0.75
/// per weak one, 4 at most. A question about the weather scores 0.
pub(crate) fn marker_weight(text: &str) -> f64 {
    let s = STRONG.as_ref().map_or(0, |r| r.find_iter(text).count()) as f64;
    let m = MEDIUM.as_ref().map_or(0, |r| r.find_iter(text).count()) as f64;
    (s * 2.0 + m * 0.75).min(4.0)
}

/// Common words that say nothing about what an idea is: `Write tests for the
/// parser` and `Write tests for the exporter` are told apart by `parser` and
/// `exporter`, not by `for` and `the`.
const FILLER_WORDS: &[&str] = &[
    "and", "are", "but", "for", "from", "into", "its", "onto", "our", "than", "that", "the",
    "their", "then", "these", "this", "those", "was", "were", "with", "your",
];

fn has_digit(word: &str) -> bool {
    word.chars().any(|c| c.is_ascii_digit())
}

/// `text` without the `(under "Heading") ` that the notes sources put before a
/// task. Every task under one heading carries the same words there, so leaving
/// them in would make two different tasks under `# Ideas` look alike.
fn without_context(text: &str) -> &str {
    text.strip_prefix("(under \"")
        .and_then(|rest| rest.find("\") ").map(|end| &rest[end + 3..]))
        .unwrap_or(text)
}

/// `text` without a leading `TODO:`, `FIXME:` or `Idea:` label, or an all-caps
/// one like the `NEXT:` or `WAIT:` the Org source puts before an entry.
fn without_label(text: &str) -> &str {
    match LABEL.as_ref().and_then(|re| re.find(text)) {
        Some(m) => &text[m.end()..],
        None => text,
    }
}

/// The words of `text` that tell one idea from another, lowercased. A short
/// word is kept when it has a digit in it: `Node 20` and `Node 22` are two tasks.
fn words(text: &str) -> HashSet<String> {
    without_label(without_context(text))
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.len() > 2 || has_digit(w))
        .map(str::to_lowercase)
        .filter(|w| !FILLER_WORDS.contains(&w.as_str()))
        .collect()
}

/// Whether two word sets describe the same thing: most words in common, or
/// a long shared core. Two texts that both name versions and share no number
/// are about different things however much else they share.
fn similar(a: &HashSet<String>, b: &HashSet<String>) -> bool {
    if a.is_empty() || b.is_empty() {
        return false;
    }
    let numbers = |set: &HashSet<String>| set.iter().filter(|w| has_digit(w)).count();
    if numbers(a) > 0 && numbers(b) > 0 && !a.iter().any(|w| has_digit(w) && b.contains(w)) {
        return false;
    }
    let inter = a.intersection(b).count() as f64;
    let small = a.len().min(b.len()) as f64;
    let union = a.union(b).count() as f64;
    inter / union >= 0.55 || (small >= 6.0 && inter / small >= 0.8)
}

/// How much an idea's age weighs it down: halved every two weeks, 0.15 at the least.
fn recency(when: OffsetDateTime, now: OffsetDateTime) -> f64 {
    (0.5f64).powf(util::age_days(when, now) / 14.0).max(0.15)
}

/// An item's score before merging: its weight, faded by age.
pub(crate) fn base_score(item: &Item, now: OffsetDateTime) -> f64 {
    item.weight * recency(item.when, now)
}

/// Mined items as ranked ideas: redacted, too short ones dropped, those
/// already built on earlier nights (`done`) left out, and the same idea told
/// apart in several places merged into one candidate that ranks higher.
pub(crate) fn rank(
    items: Vec<Item>,
    limit: usize,
    done: &[String],
    now: OffsetDateTime,
) -> Vec<Candidate> {
    let done_sets: Vec<(String, HashSet<String>)> = done
        .iter()
        .map(|d| (d.trim().to_lowercase(), words(d)))
        .filter(|(raw, set)| !raw.is_empty() && !set.is_empty())
        .collect();
    let already_done = |text: &str, set: &HashSet<String>| -> bool {
        let lower = text.to_lowercase();
        done_sets.iter().any(|(raw, dset)| {
            similar(set, dset) || (raw.len() >= 12 && lower.contains(raw.as_str()))
        })
    };
    let mut groups: Vec<(HashSet<String>, Candidate, Option<OffsetDateTime>)> = Vec::new();
    for item in items {
        let text = redact(&item.text);
        if text.trim().len() < 12 {
            continue;
        }
        let set = words(&text);
        if already_done(&text, &set) {
            continue;
        }
        let base = base_score(&item, now);
        if let Some((_, c, ended_when)) = groups.iter_mut().find(|(w, _, _)| similar(w, &set)) {
            merge(c, ended_when, &item, base);
            continue;
        }
        let ended_when = item.ended_with.as_ref().map(|_| item.when);
        groups.push((
            set,
            Candidate {
                id: 0,
                text,
                sources: vec![item.source.clone()],
                locations: vec![item.location.clone()],
                repo: item.repo.clone(),
                ended_with: item.ended_with.as_deref().map(redact),
                mentions: 1,
                last_seen: String::new(),
                score: base,
                when: item.when,
            },
            ended_when,
        ));
    }
    let mut out: Vec<Candidate> = groups.into_iter().map(|(_, c, _)| c).collect();
    out.sort_by(|a, b| {
        b.score
            .total_cmp(&a.score)
            .then_with(|| a.text.cmp(&b.text))
    });
    out.truncate(limit);
    for (i, c) in out.iter_mut().enumerate() {
        c.id = i + 1;
        c.last_seen = util::ymd(c.when);
    }
    out
}

fn merge(c: &mut Candidate, ended_when: &mut Option<OffsetDateTime>, item: &Item, base: f64) {
    c.mentions += 1;
    c.score += base * 0.6 + 0.75;
    if !c.sources.contains(&item.source) {
        c.sources.push(item.source.clone());
    }
    if c.locations.len() < 4 && !c.locations.contains(&item.location) {
        c.locations.push(item.location.clone());
    }
    if item.when > c.when {
        c.when = item.when;
    }
    if c.repo.is_none() {
        c.repo = item.repo.clone();
    }
    let newest = item
        .ended_with
        .as_ref()
        .filter(|_| ended_when.is_none_or(|when| item.when > when));
    if let Some(ending) = newest {
        c.ended_with = Some(redact(ending));
        *ended_when = Some(item.when);
    }
}

#[cfg(test)]
mod tests {
    use time::{Duration, Month};

    use super::*;

    fn at(day: u8, hour: u8) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
            .replace_year(2026)
            .unwrap()
            .replace_month(Month::December)
            .unwrap()
            .replace_day(day)
            .unwrap()
            .replace_time(time::Time::from_hms(hour, 0, 0).unwrap())
    }

    fn item(text: &str, source: &str, weight: f64, when: OffsetDateTime) -> Item {
        Item {
            source: source.into(),
            location: format!("{source}.md"),
            text: text.into(),
            when,
            repo: None,
            weight,
            ended_with: None,
        }
    }

    #[test]
    fn markers() {
        assert!(marker_weight("Idea: a menu bar app for tokens") >= 2.0);
        assert!(marker_weight("we should build a grok adapter later") >= 4.0);
        assert_eq!(marker_weight("fix the failing build"), 0.0);
        assert!(starts_like_idea("Idea: a menu bar app"));
        assert!(starts_like_idea("- **TODO:** add grok"));
        assert!(starts_like_idea("+ TODO: add grok"));
        assert!(starts_like_idea("1. Idea: a menu bar app"));
        assert!(starts_like_idea("2) Idea: a menu bar app"));
        assert!(starts_like_idea("Next steps - ship it"));
        assert!(!starts_like_idea("Next steps:"));
        assert!(!starts_like_idea("**TODO:**"));
        assert!(!starts_like_idea("Traces are examined later with the CLI:"));
        // A dash after a marker word counts only with a space after it: `Next-gen`
        // and `Todo-list` are hyphenated words, not labels.
        assert!(!starts_like_idea("Next-gen consoles ship in March"));
        assert!(!starts_like_idea("Todo-list apps all look the same"));
        assert!(starts_like_idea(
            "Idea - a menu bar app that shows the tokens left"
        ));
        assert!(starts_like_idea("Idea – a menu bar app"));
        assert!(idea_heading("Next steps"));
        assert!(!idea_heading("Breaking Changes"));
        for heading in ["TODO", "TODOs", "To-do", "To-Do", "To-dos", "To do"] {
            assert!(idea_heading(heading), "{heading} is not an idea heading");
        }
        assert!(!idea_heading("Todoist export"));
        assert!(!idea_heading("Rejected ideas"));
        assert!(!idea_heading("Dropped ideas"));
        assert!(!idea_heading("Done"));
        assert!(idea_heading("Not done"));
    }

    #[test]
    fn ideas_that_come_up_more_and_more_recently_rank_higher() {
        let now = at(27, 23);
        let mut items = vec![
            item(
                "Add a menu bar app that shows the tokens left",
                "notes",
                3.0,
                now - Duration::days(1),
            ),
            item(
                "menu bar app showing tokens left",
                "claude session",
                2.0,
                now - Duration::days(2),
            ),
            item(
                "Write the launch post for the side project",
                "notes",
                3.0,
                now - Duration::days(20),
            ),
            item("short", "notes", 3.0, now),
        ];
        let ranked = rank(std::mem::take(&mut items), 10, &[], now);
        assert_eq!(ranked.len(), 2);
        assert_eq!(ranked[0].id, 1);
        assert_eq!(ranked[0].mentions, 2);
        assert_eq!(ranked[0].sources, ["notes", "claude session"]);
        assert_eq!(
            ranked[0].text,
            "Add a menu bar app that shows the tokens left"
        );
        assert_eq!(ranked[0].last_seen, "2026-12-26");
        assert!(ranked[0].score > ranked[1].score);
        assert_eq!(ranked[1].mentions, 1);
        assert!(ranked[0].score > 2.0 * 0.15 * 0.6);
    }

    #[test]
    fn ideas_already_built_and_secrets_are_left_out_or_hidden() {
        let now = at(27, 23);
        let items = vec![
            item("Write tests for the exporter module", "notes", 3.0, now),
            item("Write tests for the parser module", "notes", 3.0, now),
            item(
                "Deploy the site with token=ghp_abcdefghijklmnopqrstuvwxyz0123456789",
                "notes",
                3.0,
                now,
            ),
            item("Upgrade Node 20 to Node 22 in CI", "notes", 3.0, now),
            item(
                "Upgrade Node 18 to Node 20 on the dev box",
                "notes",
                3.0,
                now,
            ),
        ];
        let done = vec!["tests for the exporter module".to_string()];
        let ranked = rank(items, 10, &done, now);
        let texts: Vec<&str> = ranked.iter().map(|c| c.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "Deploy the site with [redacted]",
                "Upgrade Node 18 to Node 20 on the dev box",
                "Upgrade Node 20 to Node 22 in CI",
                "Write tests for the parser module",
            ]
        );
    }

    #[test]
    fn the_limit_truncates_and_ids_stay_sequential() {
        let now = at(27, 23);
        let items: Vec<Item> = (0..5)
            .map(|n| {
                item(
                    &format!("Write part {n} of the secret decoder ring"),
                    "notes",
                    3.0,
                    now,
                )
            })
            .collect();
        let ranked = rank(items, 3, &[], now);
        assert_eq!(ranked.len(), 3);
        assert_eq!(ranked.iter().map(|c| c.id).collect::<Vec<_>>(), [1, 2, 3]);
        assert!(rank(Vec::new(), 3, &[], now).is_empty());
    }
}
