//! What `orbix night status` shows: every agent Orbix knows, whether it is
//! installed, how much budget it has left, and what it is denied.

use serde::Serialize;

use super::agents::{self, Agent};
use super::clock::{Clock, SystemClock};
use super::usage::{self, Usage};
use crate::config::NightConfig;

#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct UsageJson {
    pub left_percent: Option<f64>,
    pub weekly_left_percent: Option<f64>,
    pub resets_at: Option<String>,
    pub blocked_until: Option<String>,
    pub note: Option<String>,
}

impl From<&Usage> for UsageJson {
    fn from(usage: &Usage) -> Self {
        UsageJson {
            left_percent: usage.left_percent,
            weekly_left_percent: usage.weekly_left_percent,
            resets_at: usage.resets_at.map(rfc3339),
            blocked_until: usage.blocked_until.map(rfc3339),
            note: usage.note.clone(),
        }
    }
}

fn rfc3339(at: time::OffsetDateTime) -> String {
    at.format(&time::format_description::well_known::Rfc3339)
        .unwrap_or_else(|_| super::util::ymd(at))
}

#[derive(Debug, Clone, Serialize)]
pub(crate) struct StatusRow {
    pub name: String,
    pub installed: bool,
    pub path: Option<String>,
    pub usage: UsageJson,
    /// The one line the CLI prints: a bar of what is left and when it resets,
    /// or that the agent reports no usage.
    pub line: String,
    /// The shell commands the agent is told not to run through its own flags.
    pub denied: Vec<String>,
    /// True when no budget can be read, so the agent runs until it says stop.
    pub runs_until_it_says_stop: bool,
    pub reserve_percent: Option<f64>,
    pub weekly_reserve_percent: Option<f64>,
}

/// The catalog agents Orbix has no headless command for; a `[night.agents.<name>]`
/// `command` makes one run.
pub(crate) fn catalog_only(cfg: &NightConfig) -> Vec<&'static str> {
    let known = agents::all(cfg);
    agents::catalog_ids()
        .into_iter()
        .filter(|id| !known.iter().any(|a| a.name == *id))
        .collect()
}

/// Every agent, as `status` lists it. Usage is read from each installed agent
/// through `clock`.
pub(crate) fn rows(cfg: &NightConfig, clock: &dyn Clock) -> Vec<StatusRow> {
    let now = clock.now();
    agents::all(cfg)
        .into_iter()
        .map(|agent| row(&agent, &usage::read(&agent, clock), now))
        .collect()
}

pub(crate) fn row(agent: &Agent, usage: &Usage, now: time::OffsetDateTime) -> StatusRow {
    StatusRow {
        line: if agent.installed() {
            usage::usage_line(agent, usage, now)
        } else {
            format!("not installed (looked for {})", agent.program)
        },
        installed: agent.installed(),
        path: agent.path.as_ref().map(|p| p.display().to_string()),
        runs_until_it_says_stop: !usage.reports_anything(),
        denied: agent.deny.clone(),
        name: agent.name.clone(),
        reserve_percent: agent.reserve_percent,
        weekly_reserve_percent: agent.weekly_reserve_percent,
        usage: UsageJson::from(usage),
    }
}

impl StatusRow {
    /// Whether the agent's own flags deny the listed shell commands.
    pub(crate) fn denies_push(&self) -> bool {
        !self.denied.is_empty()
    }
}

/// The agents as `status` reads them right now.
pub(crate) fn now(cfg: &NightConfig) -> Vec<StatusRow> {
    rows(cfg, &SystemClock::new())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use time::{Month, Time};

    use super::*;

    #[cfg(unix)]
    #[test]
    fn status_lists_installed_agents_with_their_budget() {
        let (dir, claude) = super::super::util::testutil::fake_bin(
            "claude",
            "#!/bin/sh\nprintf '%s' '{\"result\":\"Current session: 40% used (resets 3am)\"}'\n",
        );
        let mut agent = Agent::for_test("claude", &["claude"]);
        agent.path = Some(claude);
        agent.usage = super::super::agents::UsageKind::Claude;
        agent.deny = vec!["git push".into(), "gh".into()];
        let at = time::OffsetDateTime::UNIX_EPOCH
            .replace_year(2026)
            .unwrap()
            .replace_month(Month::December)
            .unwrap()
            .replace_day(27)
            .unwrap()
            .replace_time(Time::from_hms(23, 0, 0).unwrap());
        let claude_row = row(
            &agent,
            &usage::read(&agent, &super::super::clock::ManualClock::new(at)),
            at,
        );
        assert!(claude_row.installed);
        assert!(claude_row.line.contains("60% left"), "{}", claude_row.line);
        assert!(claude_row.denies_push());
        let missing = Agent::for_test("grok", &["grok"]);
        let grok_row = row(&missing, &Usage::default(), at);
        assert!(!grok_row.installed);
        assert!(grok_row.line.starts_with("not installed (looked for grok)"));
        assert!(grok_row.runs_until_it_says_stop);
        drop(dir);
    }

    #[test]
    fn the_catalog_agents_without_a_command_are_named() {
        let only = catalog_only(&NightConfig::default());
        assert!(only.contains(&"devin"));
        assert!(!only.contains(&"claude"));
        let cfg: NightConfig =
            toml::from_str("[agents.devin]\ncommand = [\"devin\", \"-p\", \"{prompt}\"]\n")
                .unwrap();
        assert!(!catalog_only(&cfg).contains(&"devin"));
    }
}
