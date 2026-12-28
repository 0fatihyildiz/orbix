use std::collections::BTreeMap;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::sync::{Arc, Mutex};

use super::*;

/// A minimal OTLP/HTTP receiver on 127.0.0.1: records every request's path and
/// JSON body, answers each with the next status in `statuses` (then 200).
struct FakeCollector {
    endpoint: String,
    received: Arc<Mutex<Vec<(String, serde_json::Value)>>>,
    statuses: Mutex<std::collections::VecDeque<u16>>,
    release: Arc<Mutex<bool>>,
}

impl FakeCollector {
    fn start(statuses: &[u16]) -> Arc<Self> {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let endpoint = format!("http://{}", listener.local_addr().unwrap());
        let collector = Arc::new(Self {
            endpoint,
            received: Arc::default(),
            statuses: Mutex::new(statuses.iter().copied().collect()),
            release: Arc::new(Mutex::new(false)),
        });
        let server = collector.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(stream) = stream else { continue };
                let server = server.clone();
                std::thread::spawn(move || server.serve(stream));
            }
        });
        collector
    }

    fn serve(&self, mut stream: TcpStream) {
        let mut reader = BufReader::new(stream.try_clone().expect("clone"));
        let mut request_line = String::new();
        if reader.read_line(&mut request_line).is_err() {
            return;
        }
        let path = request_line
            .split_whitespace()
            .nth(1)
            .unwrap_or("/")
            .to_owned();
        let mut content_length = 0_usize;
        loop {
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                break;
            }
            if let Some(value) = line.to_ascii_lowercase().strip_prefix("content-length:") {
                content_length = value.trim().parse().unwrap_or(0);
            }
        }
        let mut body = vec![0_u8; content_length];
        if reader.read_exact(&mut body).is_err() {
            return;
        }
        let _ = &mut stream;
        let parsed = serde_json::from_slice(&body).ok();
        self.received
            .lock()
            .unwrap()
            .push((path, parsed.unwrap_or(serde_json::Value::Null)));
        while !*self.release.lock().unwrap() {
            std::thread::sleep(Duration::from_millis(5));
        }
        let status = self.statuses.lock().unwrap().pop_front().unwrap_or(200);
        let reason = if (200..300).contains(&status) {
            "OK"
        } else {
            "Unavailable"
        };
        let _ = writeln!(
            stream,
            "HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
        );
        let _ = stream.flush();
    }

    fn received(&self) -> Vec<(String, serde_json::Value)> {
        self.received.lock().unwrap().clone()
    }

    /// Waits until the collector has answered `count` requests.
    fn wait_for(&self, count: usize) -> bool {
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if self.received().len() >= count {
                return true;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        false
    }
}

/// The `curl` these tests post through; a missing one fails loudly rather
/// than letting a test pass without posting anything.
fn required_curl() -> String {
    transport::curl_version().expect("the otel export tests need `curl` on PATH")
}

#[test]
fn without_curl_export_is_off_and_the_status_says_so() {
    let collector = FakeCollector::start(&[]);
    let config = enabled(&collector.endpoint);
    let exporter = Exporter::start_with(
        config.clone(),
        Arc::new(transport::curl_post),
        None,
        Duration::from_millis(100),
    );
    assert!(!exporter.enabled(), "nothing can post without curl");
    assert!(!exporter.exports("ledger"));
    exporter.ledger_entry(&sample_entry());
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(collector.received().len(), 0);
    assert_eq!(exporter.counters().queued, 0, "nothing is queued");
    let status = crate::api::schema::status_with(&config, exporter.counters(), false, None);
    assert_eq!(status.transport.as_deref(), Some("curl_missing"));
    assert!(status.curl_version.is_none());
    let status = crate::api::schema::status_with(
        &OtelConfig::default(),
        Default::default(),
        false,
        Some("8.5.0".into()),
    );
    assert_eq!(status.transport, None, "no endpoint, no transport");
}

fn enabled(endpoint: &str) -> OtelConfig {
    OtelConfig {
        endpoint: Some(endpoint.to_owned()),
        service_name: Some("orbix-test".into()),
        ..OtelConfig::default()
    }
}

fn attrs(pairs: &[(&str, &str)]) -> BTreeMap<String, Attr> {
    pairs
        .iter()
        .map(|(k, v)| ((*k).to_owned(), Attr::Str((*v).to_owned())))
        .collect()
}

#[test]
fn a_missing_endpoint_means_zero_connections() {
    let calls = Arc::new(AtomicU64::new(0));
    let counter = calls.clone();
    let transport: Transport = Arc::new(move |_, _, _| {
        counter.fetch_add(1, Ordering::Relaxed);
        Ok(200)
    });
    let exporter = Exporter::start_with(
        OtelConfig::default(),
        transport.clone(),
        Some(required_curl()),
        Duration::from_millis(20),
    );
    assert!(!exporter.enabled());
    exporter.ledger_entry(&sample_entry());
    exporter.budget_breach(Some("r1"));
    exporter.task_started("r1", "orbix.orchestrate.run", BTreeMap::new());
    exporter.agents_active(2);
    std::thread::sleep(Duration::from_millis(60));
    assert_eq!(
        calls.load(Ordering::Relaxed),
        0,
        "no connection without an endpoint"
    );
    assert_eq!(exporter.counters().dropped, 0, "nothing is even queued");
    // An endpoint that is not a URL stays off too.
    let invalid = Exporter::start_with(
        OtelConfig {
            endpoint: Some("otel.example:4318".into()),
            ..OtelConfig::default()
        },
        transport,
        Some(required_curl()),
        Duration::from_millis(20),
    );
    assert!(!invalid.enabled());
}

fn sample_entry() -> crate::ledger::Entry {
    let body = crate::ledger::EntryBody {
        id: "c1".into(),
        seq: 1,
        ts: 1_700_000_000_000,
        source: crate::ledger::Source::Hook,
        pane_id: Some("w1:p1".into()),
        agent: Some("codex".into()),
        kind: Some("codex".into()),
        model: Some("gpt-5.1".into()),
        task: Some("r1".into()),
        cost_usd: crate::ledger::Usd::parse("0.42").unwrap(),
        tokens_in: Some(100),
        tokens_out: Some(50),
        session: None,
        session_cost_usd: None,
        note: Some("token=[redacted]".into()),
        prev_hash: crate::security::audit::GENESIS_HASH.into(),
    };
    crate::ledger::Entry {
        body,
        hash: String::new(),
    }
}

#[test]
fn batches_are_posted_as_otlp_json_and_a_refusal_is_retried() {
    let collector = FakeCollector::start(&[503]);
    *collector.release.lock().unwrap() = true;
    let exporter = Exporter::start_with(
        enabled(&collector.endpoint),
        Arc::new(transport::curl_post),
        Some(required_curl()),
        Duration::from_millis(100),
    );
    assert!(exporter.enabled());
    assert!(exporter.config.exports("ledger"));
    exporter.ledger_entry(&sample_entry());
    exporter.emit(Event::Cost {
        micros: 80_000,
        tokens_in: 0,
        tokens_out: 0,
        kind: None,
        model: None,
        task: None,
    });
    exporter.budget_breach(None);
    exporter.agents_active(3);
    exporter.task_started("r1", "orbix.orchestrate.run", attrs(&[("run.id", "r1")]));
    exporter.task_ended("r1", "ok", attrs(&[("run.status", "done")]));
    assert!(
        collector.wait_for(4),
        "one refused attempt plus three signals: {:?}; counters {:?}",
        collector.received(),
        exporter.counters()
    );
    let received = collector.received();
    let by_path = |path: &str| {
        received
            .iter()
            .filter(|(p, _)| p == path)
            .map(|(_, body)| body.clone())
            .collect::<Vec<_>>()
    };
    let metrics = by_path("/v1/metrics");
    assert_eq!(metrics.len(), 2, "the 503 was retried");
    assert_eq!(metrics[0], metrics[1], "the retry carries the same batch");
    let names: Vec<&str> = metrics[0]["resourceMetrics"][0]["scopeMetrics"][0]["metrics"]
        .as_array()
        .unwrap()
        .iter()
        .map(|metric| metric["name"].as_str().unwrap())
        .collect();
    assert!(names.contains(&"orbix.cost.usd"));
    assert!(names.contains(&"orbix.tokens.input"));
    assert!(names.contains(&"orbix.budget.breaches"));
    assert!(names.contains(&"orbix.agents.active"));
    let cost = &metrics[0]["resourceMetrics"][0]["scopeMetrics"][0]["metrics"][0];
    assert_eq!(cost["sum"]["dataPoints"][0]["asDouble"], 0.42);
    let nano: u128 = cost["sum"]["dataPoints"][0]["timeUnixNano"]
        .as_str()
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        nano >= 1_700_000_000_000_000_000,
        "data points carry a unix-nano time"
    );
    assert_eq!(
        metrics[0]["resourceMetrics"][0]["resource"]["attributes"][0]["value"]["stringValue"],
        "orbix-test"
    );
    let spans = by_path("/v1/traces");
    assert_eq!(spans.len(), 1);
    let span = &spans[0]["resourceSpans"][0]["scopeSpans"][0]["spans"][0];
    assert_eq!(span["name"], "orbix.orchestrate.run");
    assert_eq!(span["status"]["code"], 1);
    assert_eq!(span["attributes"][0]["key"], "run.id");
    let logs = by_path("/v1/logs");
    assert_eq!(logs.len(), 1);
    let record = &logs[0]["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0];
    assert_eq!(record["eventName"], "orbix.ledger.entry");
    let body: serde_json::Value =
        serde_json::from_str(record["body"]["stringValue"].as_str().unwrap()).unwrap();
    assert_eq!(body["cost_usd"], "0.42");
    assert_eq!(body["note"], "token=[redacted]");
    let deadline = Instant::now() + Duration::from_secs(5);
    while exporter.counters().sent < 3 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let counters = exporter.counters();
    assert_eq!((counters.sent, counters.failed, counters.posts), (3, 0, 4));
    assert_eq!(counters.queued, 0);
}

#[test]
fn export_honours_the_signal_list_and_retries_give_up() {
    let collector = FakeCollector::start(&[200, 500, 500, 500, 500]);
    *collector.release.lock().unwrap() = true;
    let exporter = Exporter::start_with(
        OtelConfig {
            export: vec!["tasks".into()],
            ..enabled(&collector.endpoint)
        },
        Arc::new(transport::curl_post),
        Some(required_curl()),
        Duration::from_millis(100),
    );
    exporter.ledger_entry(&sample_entry());
    assert!(
        collector.wait_for(1),
        "metrics only; the ledger log is not exported: {:?}; counters {:?}",
        collector.received(),
        exporter.counters()
    );
    let paths: Vec<String> = collector
        .received()
        .iter()
        .map(|(p, _)| p.clone())
        .collect();
    assert_eq!(paths, ["/v1/metrics"].to_vec());
    // A span whose end is refused four times is dropped, not retried forever.
    exporter.task_started("r2", "orbix.night.run", BTreeMap::new());
    exporter.task_ended("r2", "error", BTreeMap::new());
    let deadline = Instant::now() + Duration::from_secs(20);
    while exporter.counters().failed < 1 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    let counters = exporter.counters();
    assert_eq!(counters.failed, 1);
    assert_eq!(
        counters.posts,
        1 + RETRIES as u64 + 1,
        "metrics once, traces retried"
    );
    let paths: Vec<String> = collector
        .received()
        .iter()
        .map(|(p, _)| p.clone())
        .collect();
    assert_eq!(
        paths,
        [
            "/v1/metrics",
            "/v1/traces",
            "/v1/traces",
            "/v1/traces",
            "/v1/traces"
        ]
        .to_vec()
    );
}

#[test]
fn a_full_queue_drops_events_instead_of_blocking_the_caller() {
    let gate = Arc::new(Mutex::new(false));
    let transport_gate = gate.clone();
    let transport: Transport = Arc::new(move |_, _, _| {
        while !*transport_gate.lock().unwrap() {
            std::thread::sleep(Duration::from_millis(5));
        }
        Ok(200)
    });
    let exporter = Exporter::start_with(
        enabled("http://127.0.0.1:9"),
        transport,
        Some(required_curl()),
        Duration::from_millis(10),
    );
    // The thread is inside the transport, so nothing drains the queue.
    exporter.emit(Event::BudgetBreach);
    let deadline = Instant::now() + Duration::from_secs(5);
    while exporter.counters().posts == 0 && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    let started = Instant::now();
    for _ in 0..QUEUE * 2 {
        exporter.emit(Event::BudgetBreach);
    }
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "emitting never waits on the transport"
    );
    assert!(exporter.counters().dropped as usize >= QUEUE);
    *gate.lock().unwrap() = true;
}
