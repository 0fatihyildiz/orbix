use std::io::{Read, Write};
use std::net::TcpStream;
use std::path::PathBuf;

use super::*;

fn env(root: &crate::night::util::testutil::TempDir) -> Env {
    Env {
        config_dir: root.path().join("config"),
        state: root.path().join("state"),
    }
}

fn page(root: &crate::night::util::testutil::TempDir, port: u16) -> Page {
    Page {
        cfg: NightConfig {
            out: root.path().join("out").display().to_string(),
            sources: crate::config::NightSourcesConfig {
                only: Some(vec!["__none__".to_string()]),
                ..crate::config::NightSourcesConfig::default()
            },
            ..NightConfig::default()
        },
        env: env(root),
        port,
        ideas: Mutex::new(None),
    }
}

fn request(method: &str, target: &str, host: &str) -> Request {
    let (path, query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };
    let query = query
        .split('&')
        .filter(|pair| !pair.is_empty())
        .map(|pair| match pair.split_once('=') {
            Some((key, value)) => (key.to_string(), value.to_string()),
            None => (pair.to_string(), String::new()),
        })
        .collect();
    Request {
        method: method.into(),
        path: path.into(),
        query,
        host: host.into(),
    }
}

#[test]
fn only_a_local_host_is_answered() {
    assert!(host_answers("127.0.0.1:7317", 7317));
    assert!(host_answers("localhost:7317", 7317));
    assert!(host_answers("127.0.0.1", 7317));
    assert!(host_answers("[::1]:7317", 7317));
    assert!(!host_answers("127.0.0.1:9999", 7317));
    assert!(!host_answers("127.0.0.1.nip.io:7317", 7317));
    assert!(!host_answers("evil.example", 7317));
    assert!(!host_answers("", 7317));
    assert!(!host_answers("192.168.1.2:7317", 7317));
}

#[test]
fn routes_serve_what_the_cli_writes_and_refuse_other_hosts_and_methods() {
    let root = crate::night::util::testutil::TempDir::new("serve");
    let page = page(&root, 7317);
    let forbidden = route(&request("GET", "/api/queue", "evil.example:7317"), &page);
    assert_eq!(forbidden.status, 403);
    assert!(forbidden.body.contains("answers only on 127.0.0.1"));
    // The queue the CLI writes.
    tasks::pin(&page.env.state, "a pinned task").unwrap();
    let queued = route(&request("GET", "/api/queue", "127.0.0.1:7317"), &page);
    assert_eq!(queued.status, 200);
    assert_eq!(queued.content_type, "application/json; charset=utf-8");
    assert_eq!(queued.body.trim(), r#"{"queue":["a pinned task"]}"#);
    let post = route(&request("POST", "/api/queue", "localhost"), &page);
    assert_eq!(post.status, 405);
    assert_eq!(post.allow, Some("GET, HEAD"));
    assert_eq!(
        route(&request("GET", "/nope", "localhost"), &page).status,
        404
    );
    let index = route(&request("GET", "/", "localhost"), &page);
    assert_eq!(index.status, 200);
    assert!(index.content_type.starts_with("text/html"));
    assert!(index.body.contains("/api/status"));
    assert!(!index.body.contains("evil"));
    // A night the CLI wrote is served: its events from an offset and its report.
    let night = run::night_dir(&PathBuf::from(&page.cfg.out), "2026-12-27").unwrap();
    std::fs::write(
        night.join("events.jsonl"),
        "{\"t\":\"2026-12-27T23:41:00Z\",\"kind\":\"start\",\"msg\":\"23:41 → 07:30\"}\n{\"t\":\"2026-12-27T23:42:00Z\",\"kind\":\"phase\",\"agent\":\"claude\",\"task\":\"t\",\"msg\":\"grilling\"}\n",
    )
    .unwrap();
    std::fs::write(night.join("REPORT.md"), "# orbix night\n\n2 done\n").unwrap();
    std::fs::write(night.join("tasks.json"), "[]").unwrap();
    let mut events = request("GET", "/api/events", "localhost");
    events.query = vec![("after".into(), "1".into())];
    let served = route(&events, &page);
    assert_eq!(served.status, 200);
    assert_eq!(
        serde_json::from_str::<serde_json::Value>(&served.body).unwrap(),
        serde_json::json!({
            "night": night.display().to_string(),
            "name": "2026-12-27",
            "running": true,
            "next": 2,
            "events": [{"t": "2026-12-27T23:42:00Z", "kind": "phase", "agent": "claude", "task": "t", "msg": "grilling"}],
        })
    );
    let report = route(&request("GET", "/api/report", "localhost"), &page);
    assert!(report
        .body
        .contains("\"report\":\"# orbix night\\n\\n2 done\\n\""));
    assert!(report.body.contains("\"running\":true"));
    let status = route(&request("GET", "/api/status", "localhost"), &page);
    assert_eq!(status.status, 200);
    assert!(status.body.contains("\"url\":\"http://127.0.0.1:7317\""));
    let ideas = route(&request("GET", "/api/ideas?limit=5", "localhost"), &page);
    assert_eq!(ideas.status, 200);
    assert!(ideas.body.contains("\"ideas\":[]"));
    // Parsing: a head without a Host or with a bad request line is refused.
    assert!(parse_request("GET / HTTP/1.1\r\nHost: localhost\r\n").is_some());
    assert!(parse_request("GET /\r\nHost: localhost\r\n").is_none());
    assert!(parse_request("GET / HTTP/2\r\nHost: localhost\r\n").is_none());
    let parsed =
        parse_request("GET /api/ideas?limit=5&flag HTTP/1.1\r\nHost: 127.0.0.1\r\nX: y\r\n")
            .unwrap();
    assert_eq!(
        parsed.query,
        [
            ("limit".to_string(), "5".to_string()),
            ("flag".to_string(), String::new())
        ]
    );
    assert_eq!(parsed.host, "127.0.0.1");
}

#[test]
fn a_request_over_a_socket_is_answered_or_refused_by_its_host() {
    let root = crate::night::util::testutil::TempDir::new("serve-live");
    let cfg = NightConfig {
        out: root.path().join("out").display().to_string(),
        sources: crate::config::NightSourcesConfig {
            only: Some(vec!["__none__".to_string()]),
            ..crate::config::NightSourcesConfig::default()
        },
        ..NightConfig::default()
    };
    let env = env(&root);
    tasks::pin(&env.state, "pinned over the wire").unwrap();
    let stop = Stop::default();
    let trigger = stop.clone();
    let ready = std::sync::mpsc::channel();
    let tx = ready.0;
    let server = std::thread::spawn(move || {
        run(&cfg, 0, trigger, &env, &|port| {
            let _ = tx.send(port);
        })
    });
    let port = ready.1.recv_timeout(Duration::from_secs(5)).unwrap();
    let get = |host: &str| {
        let mut stream = TcpStream::connect(("127.0.0.1", port)).unwrap();
        stream
            .write_all(format!("GET /api/queue HTTP/1.1\r\nHost: {host}\r\n\r\n").as_bytes())
            .unwrap();
        let mut text = String::new();
        stream.read_to_string(&mut text).unwrap();
        text
    };
    let ok = get("127.0.0.1");
    assert!(ok.starts_with("HTTP/1.1 200 OK"), "{ok}");
    assert!(ok.ends_with("{\"queue\":[\"pinned over the wire\"]}\n"));
    let rebinding = get("127.0.0.1.nip.io");
    assert!(
        rebinding.starts_with("HTTP/1.1 403 Forbidden"),
        "{rebinding}"
    );
    let other_port = get("localhost:1");
    assert!(
        other_port.starts_with("HTTP/1.1 403 Forbidden"),
        "{other_port}"
    );
    stop.stop();
    server.join().unwrap().unwrap();
}

#[test]
fn a_port_that_is_taken_is_reported() {
    let root = crate::night::util::testutil::TempDir::new("serve-busy");
    let holder = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = holder.local_addr().unwrap().port();
    let cfg = NightConfig::default();
    let env = env(&root);
    let error = run(&cfg, port, Stop::default(), &env, &|_| {}).unwrap_err();
    assert!(
        error.starts_with(&format!("binding 127.0.0.1:{port}")),
        "{error}"
    );
}
