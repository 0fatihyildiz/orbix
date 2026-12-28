//! OTLP/JSON payloads. Pure functions from aggregated records to the bodies
//! POSTed to `/v1/metrics`, `/v1/traces`, and `/v1/logs`, so the field names
//! are pinned by tests rather than by what a collector happens to accept.

use std::collections::BTreeMap;

use serde_json::{json, Value};

use crate::config::OtelConfig;

pub(crate) const SCOPE_NAME: &str = "orbix";

/// A resource attribute value.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Attr {
    Str(String),
    Int(i64),
}

impl Attr {
    fn to_value(&self) -> Value {
        match self {
            Attr::Str(text) => json!({"stringValue": text}),
            Attr::Int(n) => json!({"intValue": n.to_string()}),
        }
    }
}

pub(crate) fn attributes(attrs: &BTreeMap<String, Attr>) -> Value {
    Value::Array(
        attrs
            .iter()
            .map(|(key, value)| json!({"key": key, "value": value.to_value()}))
            .collect(),
    )
}

/// `time_unix_nano` as OTLP/JSON spells a uint64: a decimal string.
pub(crate) fn unix_nano(unix_ms: u64) -> String {
    (u128::from(unix_ms) * 1_000_000).to_string()
}

pub(crate) fn resource(config: &OtelConfig) -> Value {
    let mut attrs = BTreeMap::new();
    attrs.insert(
        "service.name".to_owned(),
        Attr::Str(config.service_name_or_default().to_owned()),
    );
    attrs.insert(
        "service.version".to_owned(),
        Attr::Str(crate::build_info::version().to_owned()),
    );
    json!({"attributes": attributes(&attrs)})
}

/// A cumulative metric: `name`, `unit`, and the data points since start.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Sum {
    pub name: &'static str,
    pub unit: &'static str,
    pub description: &'static str,
    /// Attributes → value (micro-dollars for `Double` sums, a count otherwise).
    pub points: BTreeMap<BTreeMap<String, Attr>, i64>,
    pub double: bool,
}

impl Sum {
    fn to_value(&self, time_ms: u64) -> Value {
        let points: Vec<Value> = self
            .points
            .iter()
            .map(|(attrs, value)| {
                let mut point =
                    json!({"attributes": attributes(attrs), "timeUnixNano": unix_nano(time_ms)});
                if self.double {
                    point["asDouble"] = json!((*value as f64) / 1_000_000.0);
                } else {
                    point["asInt"] = json!(value.to_string());
                }
                point
            })
            .collect();
        json!({
            "name": self.name,
            "description": self.description,
            "unit": self.unit,
            "sum": {
                "dataPoints": points,
                "aggregationTemporality": 2,
                "isMonotonic": true,
            },
        })
    }
}

/// A gauge with one int point.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Gauge {
    pub name: &'static str,
    pub unit: &'static str,
    pub description: &'static str,
    pub value: i64,
}

impl Gauge {
    fn to_value(&self, time_ms: u64) -> Value {
        json!({
            "name": self.name,
            "description": self.description,
            "unit": self.unit,
            "gauge": {
                "dataPoints": [{
                    "timeUnixNano": unix_nano(time_ms),
                    "asInt": self.value.to_string(),
                }],
            },
        })
    }
}

/// The `/v1/metrics` body.
pub(crate) fn metrics_payload(
    config: &OtelConfig,
    sums: &[Sum],
    gauges: &[Gauge],
    time_ms: u64,
) -> Value {
    json!({
        "resourceMetrics": [{
            "resource": resource(config),
            "scopeMetrics": [{
                "scope": {"name": SCOPE_NAME},
                "metrics": sums
                    .iter()
                    .map(|sum| sum.to_value(time_ms))
                    .chain(gauges.iter().map(|gauge| gauge.to_value(time_ms)))
                    .collect::<Vec<_>>(),
            }],
        }],
    })
}

/// A task as one span, from its start to its end.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Span {
    pub trace_id: String,
    pub span_id: String,
    pub name: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub attributes: BTreeMap<String, Attr>,
    /// `ok`, `error`, or `unset` per OTLP's status code.
    pub status: &'static str,
}

/// 32 lowercase hex characters, from a id plus salt so tests can pin it.
pub(crate) fn hex_id(text: &str, len: usize) -> String {
    crate::redact::sha256_hex(text.as_bytes())[..len].to_owned()
}

/// The `/v1/traces` body.
pub(crate) fn traces_payload(config: &OtelConfig, spans: &[Span]) -> Value {
    json!({
        "resourceSpans": [{
            "resource": resource(config),
            "scopeSpans": [{
                "scope": {"name": SCOPE_NAME},
                "spans": spans.iter().map(|span| {
                    let status_code = match span.status {
                        "ok" => 1,
                        "error" => 2,
                        _ => 0,
                    };
                    json!({
                        "traceId": span.trace_id,
                        "spanId": span.span_id,
                        "name": span.name,
                        "kind": 1,
                        "startTimeUnixNano": unix_nano(span.start_ms),
                        "endTimeUnixNano": unix_nano(span.end_ms),
                        "attributes": attributes(&span.attributes),
                        "status": {"code": status_code},
                    })
                }).collect::<Vec<_>>(),
            }],
        }],
    })
}

/// One exported log record: an audit line or a ledger entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct LogRecord {
    pub time_ms: u64,
    pub severity: &'static str,
    pub event_name: &'static str,
    pub body: Value,
    pub attributes: BTreeMap<String, Attr>,
}

/// The `/v1/logs` body.
pub(crate) fn logs_payload(config: &OtelConfig, records: &[LogRecord]) -> Value {
    let severity_number = |severity: &str| match severity {
        "ERROR" => 17,
        "WARN" => 13,
        _ => 9,
    };
    json!({
        "resourceLogs": [{
            "resource": resource(config),
            "scopeLogs": [{
                "scope": {"name": SCOPE_NAME},
                "logRecords": records.iter().map(|record| {
                    json!({
                        "timeUnixNano": unix_nano(record.time_ms),
                        "severityNumber": severity_number(record.severity),
                        "severityText": record.severity,
                        "eventName": record.event_name,
                        "body": {"stringValue": record.body.to_string()},
                        "attributes": attributes(&record.attributes),
                    })
                }).collect::<Vec<_>>(),
            }],
        }],
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> OtelConfig {
        OtelConfig {
            endpoint: Some("http://127.0.0.1:4318".into()),
            ..OtelConfig::default()
        }
    }

    fn attrs(pairs: &[(&str, Attr)]) -> BTreeMap<String, Attr> {
        pairs
            .iter()
            .map(|(k, v)| ((*k).to_owned(), v.clone()))
            .collect()
    }

    #[test]
    fn payloads_use_otlp_json_field_names() {
        let mut points = BTreeMap::new();
        points.insert(attrs(&[("kind", Attr::Str("codex".into()))]), 420_000);
        let sums = [Sum {
            name: "orbix.cost.usd",
            unit: "USD",
            description: "cost",
            points,
            double: true,
        }];
        let gauges = [Gauge {
            name: "orbix.agents.active",
            unit: "{agent}",
            description: "active",
            value: 3,
        }];
        let metrics = metrics_payload(&config(), &sums, &gauges, 1_000);
        assert_eq!(
            metrics["resourceMetrics"][0]["resource"]["attributes"][0]["key"],
            "service.name"
        );
        assert_eq!(
            metrics["resourceMetrics"][0]["resource"]["attributes"][0]["value"]["stringValue"],
            "orbix"
        );
        let metric = &metrics["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0];
        assert_eq!(metric["name"], "orbix.cost.usd");
        assert_eq!(
            metric["sum"]["dataPoints"][0]["attributes"][0]["value"]["stringValue"],
            "codex"
        );
        assert_eq!(metric["sum"]["dataPoints"][0]["asDouble"], 0.42);
        assert_eq!(metric["sum"]["dataPoints"][0]["timeUnixNano"], "1000000000");
        assert_eq!(metric["sum"]["aggregationTemporality"], 2);
        let gauge = &metrics["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][1];
        assert_eq!(gauge["gauge"]["dataPoints"][0]["asInt"], "3");

        let span = Span {
            trace_id: hex_id("r1", 32),
            span_id: hex_id("r1", 16),
            name: "orbix.orchestrate.run".into(),
            start_ms: 1_000,
            end_ms: 2_000,
            attributes: attrs(&[
                ("run.id", Attr::Str("r1".into())),
                ("limit", Attr::Int(1_000_000)),
            ]),
            status: "error",
        };
        let traces = traces_payload(&config(), &[span]);
        let wire = &traces["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
        assert_eq!(wire["traceId"].as_str().unwrap().len(), 32);
        assert_eq!(wire["spanId"].as_str().unwrap().len(), 16);
        assert_eq!(wire["startTimeUnixNano"], "1000000000");
        assert_eq!(wire["endTimeUnixNano"], "2000000000");
        assert_eq!(wire["status"]["code"], 2);
        let limit = wire["attributes"]
            .as_array()
            .unwrap()
            .iter()
            .find(|attr| attr["key"] == "limit")
            .unwrap();
        assert_eq!(limit["value"]["intValue"], "1000000");

        let record = LogRecord {
            time_ms: 3_000,
            severity: "INFO",
            event_name: "orbix.ledger.entry",
            body: json!({"cost_usd": "0.42"}),
            attributes: attrs(&[("source", Attr::Str("hook".into()))]),
        };
        let logs = logs_payload(&config(), &[record]);
        let wire = &logs["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0];
        assert_eq!(wire["timeUnixNano"], "3000000000");
        assert_eq!(wire["severityNumber"], 9);
        assert_eq!(wire["body"]["stringValue"], "{\"cost_usd\":\"0.42\"}");
        assert_eq!(wire["attributes"][0]["key"], "source");
    }
}
