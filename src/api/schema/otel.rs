//! `otel.status`: what `[otel]` makes the server export, with headers
//! redacted, and what became of every record handed to the exporter.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::cli::projection::{Field, Input};

crate::cli::projection::cli_params! {
    #[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
    pub struct OtelStatusParams => OtelStatusProjection {
        /// CLI-only: print JSON.
        #[serde(skip)]
        #[schemars(skip)]
        pub json: bool => Field::new(false).input(Input::flag("json", |slot, _| { *slot = true; Ok(()) })),
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct OtelStatus {
    /// Whether a background exporter is running; false without a valid `endpoint`.
    pub enabled: bool,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub endpoint: Option<String>,
    pub protocol: String,
    pub service_name: String,
    /// Header names with every value replaced by `[redacted]`.
    pub headers: BTreeMap<String, String>,
    pub export: Vec<String>,
    /// How batches are posted: `curl`, or `curl_missing` when no `curl` is on
    /// the server's `PATH` (export is off then). Omitted without an `endpoint`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub transport: Option<String>,
    /// The posting `curl`'s version, when there is one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub curl_version: Option<String>,
    pub counters: crate::otel::Counters,
}

/// The status of `config` and `counters`, headers redacted, with the `curl`
/// the exporter found so the answer says what posts rather than probing again.
pub(crate) fn status_with(
    config: &crate::config::OtelConfig,
    counters: crate::otel::Counters,
    enabled: bool,
    curl_version: Option<String>,
) -> OtelStatus {
    let with_endpoint = config
        .endpoint
        .as_deref()
        .is_some_and(|e| !e.trim().is_empty());
    OtelStatus {
        transport: with_endpoint.then(|| {
            if curl_version.is_some() {
                "curl".to_owned()
            } else {
                "curl_missing".to_owned()
            }
        }),
        curl_version: with_endpoint.then_some(curl_version).flatten(),
        enabled,
        endpoint: config.endpoint.clone().filter(|e| !e.trim().is_empty()),
        protocol: config.protocol.clone(),
        service_name: config.service_name_or_default().to_owned(),
        headers: config
            .headers
            .keys()
            .map(|name| (name.clone(), crate::redact::REDACTED.to_owned()))
            .collect(),
        export: config.export.clone(),
        counters,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_redacts_every_header_value() {
        let mut config = crate::config::OtelConfig {
            endpoint: Some("https://otel.example:4318".into()),
            ..crate::config::OtelConfig::default()
        };
        config
            .headers
            .insert("authorization".into(), "Bearer secret".into());
        let status = status_with(&config, Default::default(), true, Some("8.5.0".into()));
        assert_eq!(status.transport.as_deref(), Some("curl"));
        assert_eq!(status.curl_version.as_deref(), Some("8.5.0"));
        assert_eq!(status.headers["authorization"], crate::redact::REDACTED);
        assert_eq!(status.service_name, "orbix");
        let json = serde_json::to_string(&status).unwrap();
        assert!(!json.contains("secret"));
        let args = ["--json"]
            .iter()
            .map(|s| (*s).to_owned())
            .collect::<Vec<_>>();
        let params = crate::cli::projection::parse(
            crate::cli::projection::command("status", OtelStatusProjection::arguments()),
            &args,
            OtelStatusProjection::from_matches,
        )
        .unwrap();
        assert!(params.json);
    }
}
