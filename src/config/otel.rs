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
}
