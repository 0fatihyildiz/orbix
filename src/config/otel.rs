//! The `[otel]` table: opt-in OpenTelemetry export. Nothing is sent unless
//! `endpoint` is set; every other key only shapes what an endpoint receives.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

/// The only protocol: OTLP/HTTP with JSON bodies.
pub const DEFAULT_PROTOCOL: &str = "otlp-http/json";
/// What can be exported, each to its own OTLP signal.
pub const SIGNALS: &[&str] = &["ledger", "audit", "tasks"];
const DEFAULT_EXPORT: &[&str] = &["ledger", "audit", "tasks"];

#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct OtelConfig {
    /// OTLP/HTTP receiver, like `https://otel.example:4318`. Unset, nothing
    /// is ever sent and no connection is made.
    pub endpoint: Option<String>,
    /// `otlp-http/json`, the only protocol.
    pub protocol: String,
    /// `service.name` of the exported resource; `orbix` when unset.
    pub service_name: Option<String>,
    /// Extra HTTP headers, like `authorization = "Bearer …"`; shown redacted.
    pub headers: BTreeMap<String, String>,
    /// Which records leave the machine: any of `ledger`, `audit`, `tasks`.
    pub export: Vec<String>,
}

impl Default for OtelConfig {
    fn default() -> Self {
        Self {
            endpoint: None,
            protocol: DEFAULT_PROTOCOL.to_owned(),
            service_name: None,
            headers: BTreeMap::new(),
            export: DEFAULT_EXPORT.iter().map(|s| (*s).to_owned()).collect(),
        }
    }
}

impl OtelConfig {
    /// Whether an endpoint is configured; export is off without one.
    pub fn enabled(&self) -> bool {
        self.endpoint
            .as_deref()
            .is_some_and(|endpoint| !endpoint.trim().is_empty())
    }

    /// Whether `signal` (`ledger`, `audit`, `tasks`) is exported.
    pub fn exports(&self, signal: &str) -> bool {
        self.enabled() && self.export.iter().any(|s| s == signal)
    }

    /// The base URL of the receiver, without a trailing slash.
    pub(crate) fn endpoint(&self) -> &str {
        self.endpoint
            .as_deref()
            .unwrap_or_default()
            .trim()
            .trim_end_matches('/')
    }

    /// `service.name`, defaulting to `orbix`.
    pub fn service_name_or_default(&self) -> &str {
        self.service_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .unwrap_or("orbix")
    }

    /// What is wrong with the `[otel]` table, if anything.
    pub fn diagnostics(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if let Some(endpoint) = self
            .endpoint
            .as_deref()
            .map(str::trim)
            .filter(|e| !e.is_empty())
        {
            if !(endpoint.starts_with("https://") || endpoint.starts_with("http://")) {
                problems.push(format!(
                    "otel.endpoint must start with https:// or http:// (got {endpoint:?}); export stays off"
                ));
            }
            if endpoint.starts_with("http://")
                && !endpoint.starts_with("http://127.0.0.1")
                && !endpoint.starts_with("http://localhost")
                && !endpoint.starts_with("http://[::1]")
            {
                problems.push(
                    "otel.endpoint uses http:// to a non-local host; headers and records travel in clear text"
                        .to_string(),
                );
            }
        }
        if self.protocol.trim() != DEFAULT_PROTOCOL {
            problems.push(format!(
                "otel.protocol must be {DEFAULT_PROTOCOL:?} (got {:?}); export stays off",
                self.protocol
            ));
        }
        for signal in &self.export {
            if !SIGNALS.contains(&signal.as_str()) {
                problems.push(format!(
                    "otel.export entry {signal:?} is not one of {}; ignoring it",
                    SIGNALS.join(", ")
                ));
            }
        }
        problems
    }

    /// Whether the table is well enough formed to export: an endpoint, the one
    /// protocol, and a name with no control characters.
    pub(crate) fn valid(&self) -> bool {
        self.enabled()
            && self.protocol.trim() == DEFAULT_PROTOCOL
            && (self.endpoint().starts_with("https://") || self.endpoint().starts_with("http://"))
            && !self.service_name_or_default().chars().any(char::is_control)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn export_is_off_until_an_endpoint_is_set() {
        let config = OtelConfig::default();
        assert!(!config.enabled());
        assert!(!config.exports("ledger"));
        assert!(!config.valid());
        assert_eq!(config.diagnostics(), Vec::<String>::new());
        assert_eq!(config.service_name_or_default(), "orbix");
        let config: OtelConfig = toml::from_str(
            "endpoint = \"https://otel.example:4318/\"\nservice_name = \"box\"\nexport = [\"tasks\"]\nheaders = { authorization = \"Bearer x\" }\n",
        )
        .unwrap();
        assert!(config.enabled());
        assert!(config.valid());
        assert_eq!(config.endpoint(), "https://otel.example:4318");
        assert_eq!(config.service_name_or_default(), "box");
        assert!(config.exports("tasks"));
        assert!(!config.exports("ledger"));
        assert_eq!(config.diagnostics(), Vec::<String>::new());
    }

    #[test]
    fn diagnostics_name_the_bad_values() {
        let config: OtelConfig = toml::from_str(
            "endpoint = \"otel.example\"\nprotocol = \"grpc\"\nexport = [\"ledger\", \"prom\"]\n",
        )
        .unwrap();
        let problems = config.diagnostics();
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(!config.valid());
        let plain: OtelConfig =
            toml::from_str("endpoint = \"http://collector.lan:4318\"\n").unwrap();
        assert!(plain.diagnostics().iter().any(|p| p.contains("clear text")));
        let local: OtelConfig = toml::from_str("endpoint = \"http://127.0.0.1:4318\"\n").unwrap();
        assert!(local.diagnostics().is_empty());
    }
}
