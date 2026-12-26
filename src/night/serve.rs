//! The local page: `orbix night serve` answers on 127.0.0.1 only and reads the
//! files the CLI already writes (`events.jsonl`, `REPORT.md`, `tasks.json`, the
//! pinned queue) plus the live status and ideas. It is one small HTTP/1.1
//! server on `std`, so it needs no new dependency, and it answers only requests
//! whose `Host` is this machine: a page loaded from the internet cannot reach it
//! through a DNS name that resolves to 127.0.0.1. It stores nothing.

use std::io::{Read, Write};
use std::net::{Ipv4Addr, SocketAddr, TcpListener, TcpStream};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde::Serialize;
use time::OffsetDateTime;

use super::clock::SystemClock;
use super::events::{self, Event};
use super::run::{self, Env};
use super::runner::Stop;
use super::status;
use super::tasks::{self, Task};
use crate::config::NightConfig;

/// The port the page listens on unless `--port` names another.
pub(crate) const DEFAULT_PORT: u16 = 7317;
/// The largest request head read: a browser sends a few hundred bytes.
const MAX_HEAD: usize = 16 * 1024;
/// How long the mined ideas are reused before the sources are read again.
const IDEAS_TTL: Duration = Duration::from_secs(60);
/// The most ideas one request answers with.
const MAX_IDEAS: usize = 200;

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Request {
    pub method: String,
    pub path: String,
    pub query: Vec<(String, String)>,
    pub host: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Response {
    pub status: u16,
    pub content_type: &'static str,
    pub allow: Option<&'static str>,
    pub body: String,
}

impl Response {
    fn json(status: u16, value: &serde_json::Value) -> Response {
        Response {
            status,
            content_type: "application/json; charset=utf-8",
            allow: None,
            body: format!("{value}\n"),
        }
    }

    fn error(status: u16, message: &str) -> Response {
        Response::json(status, &serde_json::json!({ "error": message }))
    }

    fn method_not_allowed(allow: &'static str) -> Response {
        Response {
            allow: Some(allow),
            ..Response::error(405, &format!("use {allow}"))
        }
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        431 => "Request Header Fields Too Large",
        _ => "Error",
    }
}

/// What a request can read: the config, the machine's folders, and a short
/// cache of the mined ideas (reading every source takes seconds).
pub(crate) struct Page {
    cfg: NightConfig,
    env: Env,
    port: u16,
    ideas: Mutex<Option<(Instant, Vec<super::ideas::Candidate>)>>,
}

#[derive(Serialize)]
struct NightJson {
    night: Option<String>,
    name: Option<String>,
    running: bool,
    next: usize,
    events: Vec<Event>,
}

/// Serves the page until `stop` is set (Ctrl-C). `port` 0 lets the system pick
/// one, which the page then reports through `on_ready`.
pub(crate) fn run(
    cfg: &NightConfig,
    port: u16,
    stop: Stop,
    env: &Env,
    on_ready: &dyn Fn(u16),
) -> Result<(), String> {
    let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
        .map_err(|e| format!("binding 127.0.0.1:{port}: {e}"))?;
    let bound = listener.local_addr().map_err(|e| e.to_string())?.port();
    let page = Arc::new(Page {
        cfg: cfg.clone(),
        env: env.clone(),
        port: bound,
        ideas: Mutex::new(None),
    });
    on_ready(bound);
    listener.set_nonblocking(true).map_err(|e| e.to_string())?;
    while !stop.stopped() {
        match listener.accept() {
            Ok((stream, _)) => {
                let page = Arc::clone(&page);
                // A thread per connection, joined by nobody: a client that sends nothing
                // for its read timeout must not hold up the page's own polls.
                std::thread::spawn(move || {
                    let _ = serve_connection(stream, &page);
                });
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => return Err(format!("accepting on the page: {err}")),
        }
    }
    Ok(())
}

fn serve_connection(mut stream: TcpStream, page: &Page) -> std::io::Result<()> {
    stream.set_nonblocking(false)?;
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
    let response = match read_head(&mut stream) {
        Ok(head) => match parse_request(&head) {
            Some(request) => route(&request, page),
            None => Response::error(
                400,
                "the request is not `METHOD /path HTTP/1.1` with a Host",
            ),
        },
        Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
            Response::error(431, "the request head is too large")
        }
        Err(err) => return Err(err),
    };
    write_response(&mut stream, &response)
}

fn read_head(stream: &mut TcpStream) -> std::io::Result<String> {
    let mut buf: Vec<u8> = Vec::with_capacity(1024);
    let mut chunk = [0u8; 4096];
    loop {
        if let Some(end) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            return Ok(String::from_utf8_lossy(&buf[..end]).into_owned());
        }
        if buf.len() > MAX_HEAD {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "head too large",
            ));
        }
        match stream.read(&mut chunk) {
            Ok(0) => {
                return Ok(String::from_utf8_lossy(&buf).into_owned());
            }
            Ok(n) => buf.extend_from_slice(&chunk[..n]),
            Err(err) => return Err(err),
        }
    }
}

fn write_response(stream: &mut TcpStream, response: &Response) -> std::io::Result<()> {
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nConnection: close\r\n",
        response.status,
        reason(response.status),
        response.content_type,
        response.body.len()
    );
    if let Some(allow) = response.allow {
        head.push_str(&format!("Allow: {allow}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(response.body.as_bytes())?;
    stream.flush()
}

/// The request line and headers of a request head.
pub(crate) fn parse_request(head: &str) -> Option<Request> {
    let mut lines = head.split("\r\n");
    let first = lines.next()?;
    let mut parts = first.split(' ');
    let (method, target, version) = (parts.next()?, parts.next()?, parts.next()?);
    if !version.starts_with("HTTP/1.") || !target.starts_with('/') {
        return None;
    }
    let mut host = String::new();
    for line in lines {
        if let Some((_header, value)) = line
            .split_once(':')
            .filter(|(header, _)| header.trim().eq_ignore_ascii_case("host"))
        {
            host = value.trim().to_string();
        }
    }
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
    Some(Request {
        method: method.to_string(),
        path: path.to_string(),
        query,
        host,
    })
}

/// The `Host` this page answers to. A name that only resolves here, like
/// `127.0.0.1.nip.io`, is refused, so a page on the internet cannot read this
/// one through DNS rebinding; a port that is not ours is refused the same way.
pub(crate) fn host_answers(host: &str, port: u16) -> bool {
    let host = host.trim();
    let (name, given) = match host.rsplit_once(':') {
        Some((name, given)) if given.chars().all(|c| c.is_ascii_digit()) && !given.is_empty() => {
            (name, Some(given))
        }
        _ => (host, None),
    };
    if given.is_some_and(|given| given.parse::<u16>().ok() != Some(port)) {
        return false;
    }
    matches!(name, "127.0.0.1" | "localhost" | "[::1]")
}

fn query_value<'a>(request: &'a Request, key: &str) -> Option<&'a str> {
    request
        .query
        .iter()
        .find(|(k, _)| k == key)
        .map(|(_, v)| v.as_str())
}

/// Answers a request. The Host is checked before anything is read.
pub(crate) fn route(request: &Request, page: &Page) -> Response {
    if !host_answers(&request.host, page.port) {
        return Response::error(403, "the night page answers only on 127.0.0.1");
    }
    let get_only = |handle: &dyn Fn() -> Response| {
        if matches!(request.method.as_str(), "GET" | "HEAD") {
            handle()
        } else {
            Response::method_not_allowed("GET, HEAD")
        }
    };
    match request.path.as_str() {
        "/" => get_only(&|| Response {
            status: 200,
            content_type: "text/html; charset=utf-8",
            allow: None,
            body: page_html(),
        }),
        "/api/status" => get_only(&|| {
            Response::json(
                200,
                &serde_json::json!({
                    "agents": status::rows(&page.cfg, &SystemClock::new()),
                    "out": page.cfg.out_folder(),
                    "url": format!("http://127.0.0.1:{}", page.port),
                    "night": latest_night(page).map(|p| p.display().to_string()),
                }),
            )
        }),
        "/api/ideas" => get_only(&|| {
            let limit = query_value(request, "limit")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(25)
                .clamp(1, MAX_IDEAS);
            let ranked = ideas(page);
            let cut = &ranked[..limit.min(ranked.len())];
            Response::json(200, &serde_json::json!({ "ideas": cut }))
        }),
        "/api/events" => get_only(&|| {
            let after = query_value(request, "after")
                .and_then(|v| v.parse::<usize>().ok())
                .unwrap_or(0);
            Response::json(
                200,
                &serde_json::to_value(night_json(page, after)).unwrap_or(serde_json::Value::Null),
            )
        }),
        "/api/report" => get_only(&|| {
            let Some(dir) = latest_night(page) else {
                return Response::json(
                    200,
                    &serde_json::json!({ "night": serde_json::Value::Null, "report": "", "tasks": [], "running": false }),
                );
            };
            Response::json(
                200,
                &serde_json::json!({
                    "night": dir.display().to_string(),
                    "report": super::report::read(&dir).unwrap_or_default(),
                    "tasks": tasks_in(&dir),
                    "running": !events::ended(&dir),
                }),
            )
        }),
        "/api/queue" => get_only(&|| {
            let queued =
                std::fs::read_to_string(tasks::queue_path(&page.env.state)).unwrap_or_default();
            Response::json(
                200,
                &serde_json::json!({ "queue": tasks::queue_items(&queued) }),
            )
        }),
        other => Response::error(404, &format!("no {other}")),
    }
}

fn tasks_in(dir: &std::path::Path) -> Vec<Task> {
    std::fs::read_to_string(dir.join("tasks.json"))
        .ok()
        .and_then(|text| serde_json::from_str(&text).ok())
        .unwrap_or_default()
}

fn latest_night(page: &Page) -> Option<std::path::PathBuf> {
    events::nights(&page.cfg.out_folder()).pop()
}

fn night_json(page: &Page, after: usize) -> NightJson {
    let Some(dir) = latest_night(page) else {
        return NightJson {
            night: None,
            name: None,
            running: false,
            next: 0,
            events: Vec::new(),
        };
    };
    let all = events::read(&dir.join("events.jsonl"));
    NightJson {
        running: !events::ended(&dir),
        next: all.len(),
        events: all.into_iter().skip(after).collect(),
        name: dir.file_name().map(|n| n.to_string_lossy().into_owned()),
        night: Some(dir.display().to_string()),
    }
}

/// The ranked ideas, mined at most once per `IDEAS_TTL`.
fn ideas(page: &Page) -> Vec<super::ideas::Candidate> {
    let cached = page
        .ideas
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .as_ref()
        .filter(|(at, _)| at.elapsed() < IDEAS_TTL)
        .map(|(_, ranked)| ranked.clone());
    if let Some(ranked) = cached {
        return ranked;
    }
    let now = OffsetDateTime::now_utc().to_offset(super::clock::local_offset());
    let agents = super::agents::all(&page.cfg);
    let (ranked, _) = run::mine(
        &page.cfg,
        &page.env,
        now,
        &page.cfg.out_folder(),
        &agents,
        MAX_IDEAS,
    );
    *page.ideas.lock().unwrap_or_else(|p| p.into_inner()) = Some((Instant::now(), ranked.clone()));
    ranked
}

fn page_html() -> String {
    let mut html = String::new();
    html.push_str(
        "<!doctype html><html lang=\"en\"><head><meta charset=\"utf-8\"><title>orbix night</title>",
    );
    html.push_str("<meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">");
    html.push_str("<style>body{font:14px/1.5 system-ui,sans-serif;margin:2rem auto;max-width:60rem;padding:0 1rem;background:#111;color:#ddd}h1{font-size:1.4rem}h2{font-size:1.1rem;margin-top:1.5rem}pre{background:#1c1c1c;padding:.75rem;border-radius:6px;overflow:auto;white-space:pre-wrap}table{border-collapse:collapse}td{padding:.15rem .6rem .15rem 0;vertical-align:top}.limit{color:#e8a}li{margin:.2rem 0}small{color:#999}</style></head><body>");
    html.push_str("<h1>orbix night</h1><p id=\"status\"><small>loading…</small></p><h2>Ideas</h2><ol id=\"ideas\"></ol><h2>Tonight</h2><pre id=\"events\">no night has run yet</pre><h2>Report</h2><div id=\"report\"><small>loading…</small></div>");
    html.push_str("<script>async function j(u){const r=await fetch(u);return r.json()}async function tick(){try{const s=await j('/api/status');document.getElementById('status').innerHTML=s.agents.map(a=>'<div><b>'+a.name+'</b> '+a.line+(a.denied.length?' <small>· denies '+a.denied.join(', ')+'</small>':'')+'</div>').join('');const i=await j('/api/ideas?limit=25');document.getElementById('ideas').innerHTML=i.ideas.map(c=>'<li>'+c.text+' <small>· '+c.sources.join(', ')+' ×'+c.mentions+'</small></li>').join('')||'<li>no ideas found</li>';const e=await j('/api/events');document.getElementById('events').textContent=e.events.map(x=>[x.t.slice(11,16),x.kind,x.agent,x.task,x.msg].filter(Boolean).join('  ')).join('\\n')||'no events';const r=await j('/api/report');document.getElementById('report').innerHTML=r.report?'<pre>'+r.report.replace(/&/g,'&amp;').replace(/</g,'&lt;')+'</pre>':'<small>no report yet</small>'}catch(err){document.getElementById('status').textContent=String(err)}}tick();setInterval(tick,5000);</script>");
    html.push_str("</body></html>");
    html
}

#[cfg(test)]
mod tests;
