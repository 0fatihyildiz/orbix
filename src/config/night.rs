//! The `[night]` table: what `orbix night` reads from config.toml.

use std::collections::BTreeMap;

use serde::Deserialize;

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default)]
pub struct NightConfig {
    /// Default wake time for `orbix night run`, as HH:MM.
    pub wake: String,
    /// Folder the night folders go in. Each night gets a YYYY-MM-DD folder inside it.
    pub out: String,
    /// How many days back sessions, notes, and TODO comments are read for ideas.
    pub days: u32,
    /// Most tasks one night takes on, pins included.
    pub max_tasks: usize,
    /// Tasks picked from the ranked ideas at the start of a night.
    pub first_pick: usize,
    /// Agent that reads the ideas and picks tonight's work. Empty picks the agent with the most budget left.
    pub picker: Option<String>,
    /// Longest single agent run, in minutes.
    pub run_minutes: u64,
    /// Minutes an agent waits after a usage limit that names no reset time.
    pub retry_minutes: u64,
    /// Percent left at which a run is checkpointed, for agents that report their budget.
    pub save_at_percent: f64,
    /// Per-agent settings keyed by agent name, like `[night.agents.claude]`.
    pub agents: BTreeMap<String, NightAgentConfig>,
    /// Where ideas come from.
    pub sources: NightSourcesConfig,
}

impl Default for NightConfig {
    fn default() -> Self {
        Self {
            wake: default_wake(),
            out: default_out(),
            days: 21,
            max_tasks: 6,
            first_pick: 3,
            picker: None,
            run_minutes: 90,
            retry_minutes: 45,
            save_at_percent: 1.0,
            agents: BTreeMap::new(),
            sources: NightSourcesConfig::default(),
        }
    }
}

impl NightConfig {
    /// What is wrong with the `[night]` table, if anything, in the order the
    /// settings are read. A value the night cannot run with is refused before
    /// any agent starts.
    pub fn diagnostics(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if !is_hhmm(&self.wake) {
            problems.push(format!(
                "night.wake must be HH:MM, 24-hour (got {:?})",
                self.wake
            ));
        }
        if self.out.trim().is_empty() {
            problems.push("night.out must name a folder, like \"~/orbix/night\"".to_string());
        }
        if self.days == 0 {
            problems.push("night.days must be at least 1".to_string());
        }
        if self.max_tasks == 0 {
            problems.push("night.max_tasks must be at least 1".to_string());
        }
        if self.first_pick == 0 {
            problems.push("night.first_pick must be at least 1".to_string());
        }
        if self.run_minutes == 0 {
            problems.push("night.run_minutes must be at least 1".to_string());
        }
        if self.retry_minutes == 0 {
            problems.push("night.retry_minutes must be at least 1".to_string());
        }
        if !(0.0..=100.0).contains(&self.save_at_percent) {
            problems.push(format!(
                "night.save_at_percent must be between 0 and 100 (got {})",
                self.save_at_percent
            ));
        }
        for (name, agent) in &self.agents {
            for (key, value) in [
                ("reserve_percent", agent.reserve_percent),
                ("weekly_reserve_percent", agent.weekly_reserve_percent),
            ] {
                if let Some(value) = value.filter(|v| !(0.0..=100.0).contains(v)) {
                    problems.push(format!(
                        "night.agents.{name}.{key} must be between 0 and 100 (got {value})"
                    ));
                }
            }
            let command = agent.command.as_ref().filter(|c| !c.is_empty());
            if command.is_some_and(|command| command.iter().any(|part| part.trim().is_empty())) {
                problems.push(format!(
                    "night.agents.{name}.command must not contain empty words"
                ));
            }
            if agent
                .limit_patterns
                .iter()
                .any(|pattern| pattern.trim().is_empty())
            {
                problems.push(format!(
                    "night.agents.{name}.limit_patterns must not contain empty patterns"
                ));
            }
            for pattern in &agent.limit_patterns {
                if !pattern.trim().is_empty() && regex::Regex::new(pattern).is_err() {
                    problems.push(format!(
                        "night.agents.{name}.limit_patterns has a pattern that is not valid regex: {pattern:?}"
                    ));
                }
            }
        }
        problems
    }
}

fn default_wake() -> String {
    "07:30".to_string()
}

fn default_out() -> String {
    "~/orbix/night".to_string()
}

/// `HH:MM` with a 24-hour hour.
pub(crate) fn is_hhmm(text: &str) -> bool {
    parse_hhmm(text).is_some()
}

/// The hour and minute of `HH:MM`, or None when `text` is not one.
pub(crate) fn parse_hhmm(text: &str) -> Option<(u8, u8)> {
    let (hour, minute) = text.trim().split_once(':')?;
    if hour.len() != 2 || minute.len() != 2 {
        return None;
    }
    let hour: u8 = hour.parse().ok()?;
    let minute: u8 = minute.parse().ok()?;
    (hour < 24 && minute < 60).then_some((hour, minute))
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NightSourcesConfig {
    /// Sources left out, by name: markdown, org, repos, github, or an agent name for its sessions.
    pub skip: Vec<String>,
    /// When set, only these sources are read.
    pub only: Option<Vec<String>>,
    /// Note folders read for ideas. Replaces the default notes folders.
    pub markdown: Vec<String>,
    /// Org folders or files read for ideas. Default: the Markdown folders, then ~/org and ~/notes.
    pub org: Vec<String>,
    /// Files or folders never read as notes or TODO comments.
    pub exclude: Vec<String>,
    /// Folders whose repositories are scanned for TODO and FIXME comments. Replaces the defaults.
    pub repos: Vec<String>,
}

impl Default for NightSourcesConfig {
    fn default() -> Self {
        Self {
            skip: Vec::new(),
            only: None,
            markdown: Vec::new(),
            org: Vec::new(),
            exclude: Vec::new(),
            repos: Vec::new(),
        }
    }
}

impl NightSourcesConfig {
    /// Whether the source named `name` is read.
    pub fn on(&self, name: &str) -> bool {
        if self.skip.iter().any(|s| s == name) {
            return false;
        }
        match &self.only {
            Some(only) => only.iter().any(|s| s == name),
            None => true,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct NightAgentConfig {
    /// Set false to leave an agent out of the night.
    pub enabled: Option<bool>,
    /// Command template replacing the built-in one. `{prompt}` is where the prompt goes.
    pub command: Option<Vec<String>>,
    /// Shell commands to deny on top of the built-in deny list, like "git push".
    pub deny: Vec<String>,
    /// How a custom command takes the deny list, for an agent Orbix has no built-in
    /// command for: "claude", "agy", or "copilot" flag syntax, where `{deny}` sits in `command`.
    pub deny_style: Option<String>,
    /// Regexes that mark the agent's reply as a usage limit, on top of the built-in ones.
    pub limit_patterns: Vec<String>,
    /// Session folders to read for ideas and limits, replacing the built-in ones.
    pub sessions: Option<Vec<String>>,
    /// Percent of the 5-hour window kept for the morning. 0 or unset spends it all.
    pub reserve_percent: Option<f64>,
    /// Percent of the weekly window kept, whatever the 5-hour window says.
    pub weekly_reserve_percent: Option<f64>,
    /// Daily request limit of a Gemini account, so `status` can estimate what is left.
    pub daily_requests: Option<u64>,
}

impl Default for NightAgentConfig {
    fn default() -> Self {
        Self {
            enabled: None,
            command: None,
            deny: Vec::new(),
            deny_style: None,
            limit_patterns: Vec::new(),
            sessions: None,
            reserve_percent: None,
            weekly_reserve_percent: None,
            daily_requests: None,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_are_the_documented_ones() {
        let night = NightConfig::default();
        assert_eq!(night.wake, "07:30");
        assert_eq!(night.out, "~/orbix/night");
        assert_eq!(night.days, 21);
        assert_eq!(night.max_tasks, 6);
        assert_eq!(night.first_pick, 3);
        assert_eq!(night.run_minutes, 90);
        assert!(night.diagnostics().is_empty());
    }

    #[test]
    fn the_night_table_and_agent_tables_parse() {
        let config: crate::config::Config = toml::from_str(
            r#"
[night]
wake = "08:00"
[night.sources]
markdown = ["~/vault"]
[night.agents.claude]
reserve_percent = 20
deny = ["git push --force"]
[night.agents.mine]
command = ["my-agent", "--yes", "{prompt}"]
"#,
        )
        .unwrap();
        assert_eq!(config.night.wake, "08:00");
        assert_eq!(config.night.sources.markdown, ["~/vault"]);
        assert_eq!(config.night.agents["claude"].reserve_percent, Some(20.0));
        assert_eq!(
            config.night.agents["mine"].command.as_deref(),
            Some(&["my-agent".to_string(), "--yes".into(), "{prompt}".into()][..])
        );
        assert!(config.night.diagnostics().is_empty());
    }

    #[test]
    fn a_config_without_night_keys_has_the_defaults() {
        let config: crate::config::Config = toml::from_str("[theme]\nname = \"nord\"\n").unwrap();
        assert_eq!(config.night, NightConfig::default());
    }

    #[test]
    fn values_the_night_cannot_run_with_are_named() {
        let config: crate::config::Config = toml::from_str(
            r#"
[night]
wake = "7 o'clock"
out = " "
days = 0
max_tasks = 0
first_pick = 0
run_minutes = 0
retry_minutes = 0
save_at_percent = 101
[night.agents.codex]
reserve_percent = 140
weekly_reserve_percent = -1
limit_patterns = ["", "("]
[night.agents.mine]
command = ["", "run"]
"#,
        )
        .unwrap();
        let problems = config.night.diagnostics();
        for expected in [
            "night.wake must be HH:MM",
            "night.out must name a folder",
            "night.days must be at least 1",
            "night.max_tasks must be at least 1",
            "night.first_pick must be at least 1",
            "night.run_minutes must be at least 1",
            "night.retry_minutes must be at least 1",
            "night.save_at_percent must be between 0 and 100 (got 101)",
            "night.agents.codex.reserve_percent must be between 0 and 100 (got 140)",
            "night.agents.codex.weekly_reserve_percent must be between 0 and 100 (got -1)",
            "night.agents.codex.limit_patterns must not contain empty patterns",
            "night.agents.codex.limit_patterns has a pattern that is not valid regex",
            "night.agents.mine.command must not contain empty words",
        ] {
            assert!(
                problems.iter().any(|p| p.starts_with(expected)),
                "{expected} not in {problems:?}"
            );
        }
        assert_eq!(problems.len(), 13);
    }

    #[test]
    fn hhmm_parses_only_a_24_hour_clock_time() {
        assert_eq!(parse_hhmm("07:30"), Some((7, 30)));
        assert_eq!(parse_hhmm(" 23:59 "), Some((23, 59)));
        for bad in ["7:30", "24:00", "12:60", "07:30:00", "nope", ""] {
            assert_eq!(parse_hhmm(bad), None, "{bad}");
        }
    }

    #[test]
    fn skip_and_only_choose_the_sources() {
        let mut sources = NightSourcesConfig::default();
        assert!(sources.on("markdown"));
        sources.skip.push("github".into());
        assert!(!sources.on("github"));
        assert!(sources.on("markdown"));
        sources.only = Some(vec!["markdown".into()]);
        assert!(sources.on("markdown"));
        assert!(!sources.on("org"));
        assert!(!sources.on("github"));
    }
}
