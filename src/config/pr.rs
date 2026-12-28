//! The `[pr]` table: how `orbix pr` reaches GitHub and the bounds of what it
//! delivers to agents. The provider is the user's own `gh`; Orbix stores no
//! credential of its own.

use serde::{Deserialize, Serialize};

/// The only provider `orbix pr` talks to GitHub through.
pub const DEFAULT_PROVIDER: &str = "gh";
/// The default `[pr] diff_max_bytes`, 256 KiB.
pub const DEFAULT_DIFF_MAX_BYTES: u64 = 256 * 1024;
/// The default `[pr] checks_poll`.
pub const DEFAULT_CHECKS_POLL: &str = "15s";
/// The default `[pr] checks_timeout`.
pub const DEFAULT_CHECKS_TIMEOUT: &str = "20m";

/// `[pr]`
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct PrConfig {
    /// `gh`: everything goes through the user's own GitHub CLI, which
    /// authenticates from its own login or `GH_TOKEN`.
    pub provider: String,
    /// Base branch `pr create` opens against when `--base` is not given.
    /// Unset, the repository's default branch is used.
    pub base: Option<String>,
    /// Most bytes of a pull request diff `pr diff` submits to the owning
    /// agent; the rest is pointed at through the saved full diff.
    pub diff_max_bytes: u64,
    /// How long `pr checks --watch` waits between two `gh pr checks` calls,
    /// as a duration with one unit such as `15s`, `1m`, or `90s`.
    pub checks_poll: String,
    /// How long `pr checks --watch` waits for the checks to finish at most,
    /// as a duration like `20m`; `0` never times out.
    pub checks_timeout: String,
}

impl Default for PrConfig {
    fn default() -> Self {
        Self {
            provider: DEFAULT_PROVIDER.to_owned(),
            base: None,
            diff_max_bytes: DEFAULT_DIFF_MAX_BYTES,
            checks_poll: DEFAULT_CHECKS_POLL.to_owned(),
            checks_timeout: DEFAULT_CHECKS_TIMEOUT.to_owned(),
        }
    }
}

impl PrConfig {
    /// The provider, when it is one Orbix implements.
    pub fn provider(&self) -> Result<&'static str, ()> {
        match self.provider.trim() {
            DEFAULT_PROVIDER => Ok(DEFAULT_PROVIDER),
            _ => Err(()),
        }
    }

    /// `base` without surrounding whitespace, when it names one.
    pub fn base(&self) -> Option<&str> {
        self.base
            .as_deref()
            .map(str::trim)
            .filter(|base| !base.is_empty())
    }

    /// `checks_poll` in milliseconds; `Ok(0)` means no waiting between polls.
    pub fn checks_poll_ms(&self) -> Result<u64, ()> {
        crate::security::tokens::parse_ttl(&self.checks_poll).map_err(|_| ())
    }

    /// `checks_timeout` in milliseconds; `Ok(0)` never times out.
    pub fn checks_timeout_ms(&self) -> Result<u64, ()> {
        crate::security::tokens::parse_ttl(&self.checks_timeout).map_err(|_| ())
    }

    /// `checks_poll` in milliseconds, the default when the value does not parse.
    pub fn effective_checks_poll_ms(&self) -> u64 {
        self.checks_poll_ms()
            .unwrap_or_else(|_| Self::default().checks_poll_ms().unwrap_or(15_000))
    }

    /// `checks_timeout` in milliseconds, the default when the value does not parse.
    pub fn effective_checks_timeout_ms(&self) -> u64 {
        self.checks_timeout_ms()
            .unwrap_or_else(|_| Self::default().checks_timeout_ms().unwrap_or(1_200_000))
    }

    /// What is wrong with the `[pr]` table, in table order. A bad value is
    /// reported and then ignored, so the default applies.
    pub fn diagnostics(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if self.provider().is_err() {
            problems.push(format!(
                "pr.provider must be {DEFAULT_PROVIDER:?} (got {:?}); using \"{DEFAULT_PROVIDER}\"",
                self.provider
            ));
        }
        if self
            .base
            .as_deref()
            .is_some_and(|base| base.trim().is_empty() || base.chars().any(char::is_control))
        {
            problems.push(
                "pr.base must name a branch without control characters; using the repository default branch"
                    .to_string(),
            );
        }
        if self.checks_poll_ms().is_err() {
            problems.push(format!(
                "pr.checks_poll {:?} is not a duration like \"15s\"; using \"{DEFAULT_CHECKS_POLL}\"",
                self.checks_poll
            ));
        }
        if self.checks_timeout_ms().is_err() {
            problems.push(format!(
                "pr.checks_timeout {:?} is not a duration like \"20m\" or \"0\"; using \"{DEFAULT_CHECKS_TIMEOUT}\"",
                self.checks_timeout
            ));
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pr_defaults_and_parses_like_the_other_duration_keys() {
        let config: crate::config::Config = toml::from_str("onboarding = false\n").unwrap();
        assert_eq!(config.pr, PrConfig::default());
        assert_eq!(config.pr.provider(), Ok("gh"));
        assert_eq!(config.pr.base(), None);
        assert_eq!(config.pr.diff_max_bytes, 262_144);
        assert_eq!(config.pr.checks_poll_ms(), Ok(15_000));
        assert_eq!(config.pr.checks_timeout_ms(), Ok(1_200_000));
        assert!(config.pr.diagnostics().is_empty());
        let config: crate::config::Config = toml::from_str(
            "[pr]\nbase = \" develop \"\ndiff_max_bytes = 4096\nchecks_poll = \"90s\"\nchecks_timeout = \"0\"\n",
        )
        .unwrap();
        assert_eq!(config.pr.base(), Some("develop"));
        assert_eq!(config.pr.diff_max_bytes, 4096);
        assert_eq!(config.pr.checks_poll_ms(), Ok(90_000));
        assert_eq!(config.pr.checks_timeout_ms(), Ok(0), "0 never times out");
        assert!(config.pr.diagnostics().is_empty());
    }

    #[test]
    fn diagnostics_name_the_bad_values_and_the_defaults_apply() {
        let config: PrConfig = toml::from_str(
            "provider = \"gitlab\"\nbase = \"\\u001b[31m\"\nchecks_poll = \"often\"\nchecks_timeout = \"forever\"\n",
        )
        .unwrap();
        assert_eq!(config.provider(), Err(()));
        let poll: PrConfig = toml::from_str("checks_poll = \"2m30s\"\n").unwrap();
        assert_eq!(poll.checks_poll_ms(), Err(()), "one unit per duration");
        assert_eq!(poll.effective_checks_poll_ms(), 15_000);
        let timeout: PrConfig = toml::from_str("checks_timeout = \"7d\"\n").unwrap();
        assert_eq!(timeout.checks_timeout_ms(), Ok(604_800_000));
        assert_eq!(
            config.diagnostics(),
            [
                "pr.provider must be \"gh\" (got \"gitlab\"); using \"gh\"",
                "pr.base must name a branch without control characters; using the repository default branch",
                "pr.checks_poll \"often\" is not a duration like \"15s\"; using \"15s\"",
                "pr.checks_timeout \"forever\" is not a duration like \"20m\" or \"0\"; using \"20m\"",
            ]
        );
        assert_eq!(
            config.base(),
            Some("\u{1b}[31m"),
            "diagnostics report; the caller drops it"
        );
        assert_eq!(config.effective_checks_poll_ms(), 15_000);
        assert_eq!(config.effective_checks_timeout_ms(), 1_200_000);
    }
}
