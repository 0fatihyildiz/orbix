//! The `[tasks]` table: how long a file reservation lasts by default.

use serde::{Deserialize, Serialize};

/// `[tasks]`
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct TasksConfig {
    /// How long `orbix reserve` keeps a path when `--ttl` is not given, as a
    /// duration like `30m`, `24h`, or `7d`; `0` never expires.
    pub reservation_ttl: String,
}

/// The default `[tasks] reservation_ttl`.
pub const DEFAULT_RESERVATION_TTL: &str = "24h";
/// `DEFAULT_RESERVATION_TTL` in milliseconds.
const DEFAULT_RESERVATION_TTL_MS: u64 = 86_400_000;

impl Default for TasksConfig {
    fn default() -> Self {
        Self {
            reservation_ttl: DEFAULT_RESERVATION_TTL.into(),
        }
    }
}

impl TasksConfig {
    /// `reservation_ttl` in milliseconds; `Ok(0)` never expires.
    pub fn reservation_ttl_ms(&self) -> Result<u64, ()> {
        crate::security::tokens::parse_ttl(&self.reservation_ttl).map_err(|_| ())
    }

    /// `reservation_ttl` in milliseconds, the default when the value does not parse.
    pub fn effective_reservation_ttl_ms(&self) -> u64 {
        self.reservation_ttl_ms()
            .unwrap_or(DEFAULT_RESERVATION_TTL_MS)
    }

    /// What is wrong with the `[tasks]` table, in table order. A bad value is
    /// reported and then ignored, so the default applies.
    pub fn diagnostics(&self) -> Vec<String> {
        match self.reservation_ttl_ms() {
            Ok(_) => Vec::new(),
            Err(()) => vec![format!(
                "tasks.reservation_ttl {:?} is not a duration like \"24h\" or \"0\"; using \"{DEFAULT_RESERVATION_TTL}\"",
                self.reservation_ttl
            )],
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reservation_ttl_defaults_and_parses_like_token_ttls() {
        let config: crate::config::Config = toml::from_str("onboarding = false\n").unwrap();
        assert_eq!(config.tasks, TasksConfig::default());
        assert_eq!(config.tasks.reservation_ttl_ms(), Ok(86_400_000));
        assert!(config.tasks.diagnostics().is_empty());
        let config: crate::config::Config =
            toml::from_str("[tasks]\nreservation_ttl = \"90m\"\n").unwrap();
        assert_eq!(config.tasks.reservation_ttl_ms(), Ok(5_400_000));
        let config: crate::config::Config =
            toml::from_str("[tasks]\nreservation_ttl = \"0\"\n").unwrap();
        assert_eq!(config.tasks.reservation_ttl_ms(), Ok(0), "0 never expires");
        let config: crate::config::Config =
            toml::from_str("[tasks]\nreservation_ttl = \"forever\"\n").unwrap();
        assert_eq!(config.tasks.reservation_ttl_ms(), Err(()));
        assert_eq!(
            config.tasks.diagnostics(),
            ["tasks.reservation_ttl \"forever\" is not a duration like \"24h\" or \"0\"; using \"24h\""]
        );
    }
}
