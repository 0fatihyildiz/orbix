//! Minimal HTTP/1.1 for the relay on `std::net::TcpListener`, after
//! `orbix night serve`: one request per connection (`Connection: close`), a
//! bounded head and body, and server-sent events written straight to the
//! stream. No chunked encoding and no keep-alive: a phone's browser and the
//! `relay link` client both manage with a connection per request, and the
//! relay never buffers an unbounded stream from the network.

use std::io::{self, BufReader, Read, Write};
use std::net::{IpAddr, SocketAddr, TcpStream};
use std::time::{Duration, Instant};

pub(crate) const MAX_HEAD_BYTES: usize = 16 * 1024;
pub(crate) const MAX_BODY_BYTES: usize = 256 * 1024;
/// The body bound of `/api/link/state` once its head names a link bearer: a fleet
/// snapshot with many blocked agents, each carrying its dialog excerpt, sealed
/// and base64-encoded. A request that names none is held to the envelope bound
/// before any of its body is read.
pub(crate) const MAX_STATE_BODY_BYTES: usize = 4 * 1024 * 1024;
const READ_TIMEOUT: Duration = Duration::from_secs(10);
/// How long a whole request, head and body together, may take to arrive. Per-read
/// timeouts alone let a client that trickles a byte at a time hold a connection,
/// and with it one of the relay's connection slots, for as long as it likes.
const REQUEST_DEADLINE: Duration = Duration::from_secs(15);
const WRITE_TIMEOUT: Duration = Duration::from_secs(10);

#[derive(Debug)]
pub(crate) struct Request {
    pub method: String,
    pub path: String,
    headers: Vec<(String, String)>,
    pub body: Vec<u8>,
    pub peer: SocketAddr,
}

impl Request {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }

    /// The bearer credential of `Authorization: Bearer <token>`.
    pub fn bearer(&self) -> Option<&str> {
        let value = self.header("authorization")?;
        let (scheme, token) = value.split_once(' ')?;
        scheme
            .eq_ignore_ascii_case("bearer")
            .then_some(token.trim())
    }

    pub fn peer_ip(&self) -> IpAddr {
        self.peer.ip()
    }
}

pub(crate) struct Response {
    pub status: u16,
    pub content_type: &'static str,
    /// Extra headers beyond the standard set every response carries.
    pub headers: Vec<(&'static str, String)>,
    pub body: Vec<u8>,
}

impl Response {
    pub fn json(status: u16, value: &serde_json::Value) -> Response {
        let mut body = serde_json::to_vec(value).unwrap_or_default();
        body.push(b'\n');
        Response {
            status,
            content_type: "application/json; charset=utf-8",
            headers: Vec::new(),
            body,
        }
    }

    /// The one error shape: `{"error": "<code>", "message": "..."}`.
    pub fn error(status: u16, code: &str, message: &str) -> Response {
        Response::json(
            status,
            &serde_json::json!({ "error": code, "message": message }),
        )
    }
}

pub(crate) fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        409 => "Conflict",
        413 => "Payload Too Large",
        429 => "Too Many Requests",
        408 => "Request Timeout",
        431 => "Request Header Fields Too Large",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

/// Reads one request: the head, then exactly `Content-Length` body bytes, both
/// within [`REQUEST_DEADLINE`]. A head or body over its bound, a body without a
/// length, or a chunked body is `ErrorKind::InvalidData`; the caller answers 400
/// (431 for the head). A request that is still arriving when the deadline passes
/// is `ErrorKind::TimedOut`.
pub(crate) fn read_request(stream: &mut TcpStream, peer: SocketAddr) -> io::Result<Request> {
    read_request_within(stream, peer, REQUEST_DEADLINE)
}

/// How much of a request may arrive before it is cut off: `None` while time is
/// left (the stream's read timeout is set to what remains of it), `Err` once the
/// deadline has passed.
fn arm(stream: &mut TcpStream, deadline: Instant) -> io::Result<()> {
    let remaining = deadline.saturating_duration_since(Instant::now());
    if remaining.is_zero() {
        return Err(request_expired());
    }
    stream.set_read_timeout(Some(READ_TIMEOUT.min(remaining)))
}

/// A read that gave up: the socket stopped answering, or the request ran out of
/// time. Either way the request did not arrive in time.
fn read_failed(err: io::Error) -> io::Error {
    match err.kind() {
        io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut => request_expired(),
        _ => err,
    }
}

fn request_expired() -> io::Error {
    io::Error::new(
        io::ErrorKind::TimedOut,
        "the request did not arrive in time",
    )
}

/// [`read_request`] with the caller's deadline, for the tests of the cutoff.
pub(crate) fn read_request_within(
    stream: &mut TcpStream,
    peer: SocketAddr,
    budget: Duration,
) -> io::Result<Request> {
    let deadline = Instant::now() + budget;
    let mut reader = BufReader::new(stream);
    let mut head: Vec<u8> = Vec::with_capacity(1024);
    // Read the head byte-wise through the buffer so the body stays unread.
    let mut byte = [0_u8; 1];
    loop {
        if head.ends_with(b"\r\n\r\n") {
            break;
        }
        arm(reader.get_mut(), deadline)?;
        match reader.read(&mut byte) {
            Ok(0) => break,
            Ok(_) => {
                head.push(byte[0]);
                if head.len() > MAX_HEAD_BYTES {
                    return Err(oversized("the request head is too large"));
                }
            }
            Err(err) => return Err(read_failed(err)),
        }
    }
    let head = String::from_utf8_lossy(&head);
    let (method, path, headers) = parse_head(&head)
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "malformed request head"))?;
    let length = headers
        .iter()
        .find(|(key, _)| key.eq_ignore_ascii_case("content-length"))
        .map(|(_, value)| value.trim().parse::<usize>())
        .transpose()
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "bad content-length"))?
        .unwrap_or(0);
    if length > body_bound(path.as_str(), &headers) {
        return Err(oversized("the request body is too large"));
    }
    let mut body = vec![0_u8; length];
    let mut filled = 0;
    while filled < body.len() {
        arm(reader.get_mut(), deadline)?;
        match reader.read(&mut body[filled..]) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the body ended early",
                ))
            }
            Ok(read) => filled += read,
            Err(err) => return Err(read_failed(err)),
        }
    }
    Ok(Request {
        method,
        path,
        headers,
        body,
        peer,
    })
}

/// The most body bytes a request to `path` may carry: a linked machine's state
/// push is a whole fleet snapshot, everything else is an envelope or a proof. The
/// snapshot bound is for a request that already names a bearer: the session check
/// that follows reads the body, so an unnamed request is cut to the envelope bound
/// first.
fn body_bound(path: &str, headers: &[(String, String)]) -> usize {
    let names_bearer = headers.iter().any(|(key, value)| {
        key.eq_ignore_ascii_case("authorization")
            && value
                .trim()
                .strip_prefix("Bearer ")
                .is_some_and(|token| !token.trim().is_empty())
    });
    if path == "/api/link/state" && names_bearer {
        MAX_STATE_BODY_BYTES
    } else {
        MAX_BODY_BYTES
    }
}

fn oversized(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

/// The request line and headers of a head: `METHOD /path HTTP/1.x`.
type Head = (String, String, Vec<(String, String)>);

pub(crate) fn parse_head(head: &str) -> Option<Head> {
    let mut lines = head.split("\r\n");
    let mut first = lines.next()?.split(' ');
    let method = first.next()?;
    let target = first.next()?;
    let version = first.next()?;
    if method.is_empty()
        || !method.bytes().all(|b| b.is_ascii_uppercase())
        || !version.starts_with("HTTP/1.")
    {
        return None;
    }
    let path = target.split(['?', '#']).next()?;
    if !path.starts_with('/') {
        return None;
    }
    let mut headers = Vec::new();
    for line in lines {
        if line.is_empty() {
            continue;
        }
        let (key, value) = line.split_once(':')?;
        headers.push((key.trim().to_owned(), value.trim().to_owned()));
    }
    Some((method.to_owned(), path.to_owned(), headers))
}

/// Writes a complete response and ends the connection.
pub(crate) fn write_response(stream: &mut TcpStream, response: &Response) -> io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    let mut head = format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nReferrer-Policy: no-referrer\r\nX-Frame-Options: DENY\r\nConnection: close\r\n",
        response.status,
        reason(response.status),
        response.content_type,
        response.body.len()
    );
    for (name, value) in &response.headers {
        head.push_str(name);
        head.push_str(": ");
        head.push_str(value);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(&response.body)?;
    stream.flush()
}

/// Begins a stream of events; the caller keeps the stream and writes events.
pub(crate) fn write_sse_head(stream: &mut TcpStream) -> io::Result<()> {
    stream.set_write_timeout(Some(WRITE_TIMEOUT))?;
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-store\r\nX-Content-Type-Options: nosniff\r\nX-Accel-Buffering: no\r\nConnection: close\r\n\r\n",
    )?;
    stream.flush()
}

/// One `data:` event. `data` is one line of JSON; a newline in it would end
/// the event early, so it is refused rather than escaped.
pub(crate) fn write_sse_event(stream: &mut TcpStream, data: &str) -> io::Result<()> {
    if data.contains(['\n', '\r']) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "an event payload must be one line",
        ));
    }
    stream.write_all(b"data: ")?;
    stream.write_all(data.as_bytes())?;
    stream.write_all(b"\n\n")?;
    stream.flush()
}

/// A comment that keeps idle proxies and browsers from closing the stream.
pub(crate) fn write_sse_comment(stream: &mut TcpStream, text: &str) -> io::Result<()> {
    stream.write_all(b": ")?;
    stream.write_all(text.as_bytes())?;
    stream.write_all(b"\n\n")?;
    stream.flush()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_head_parses_into_method_path_and_headers() {
        let (method, path, headers) = parse_head(
            "GET /api/state?x=1 HTTP/1.1\r\nHost: phone\r\nAuthorization: Bearer abc\r\n\r\n",
        )
        .unwrap();
        assert_eq!(method, "GET");
        assert_eq!(path, "/api/state");
        assert_eq!(headers.len(), 2);
        let request = Request {
            method,
            path,
            headers,
            body: Vec::new(),
            peer: "127.0.0.1:5".parse().unwrap(),
        };
        assert_eq!(request.bearer(), Some("abc"));
        assert_eq!(request.header("HOST"), Some("phone"));
        assert_eq!(request.peer_ip(), IpAddr::V4(std::net::Ipv4Addr::LOCALHOST));
        for malformed in [
            "",
            "GET",
            "GET /",
            "GET / HTTP/2.0",
            "GET nope HTTP/1.1",
            "GET / HTTP/1.1\r\nbad",
        ] {
            assert!(parse_head(malformed).is_none(), "{malformed:?}");
        }
        let request = Request {
            method: "GET".into(),
            path: "/".into(),
            headers: vec![("Authorization".into(), "Basic zzz".into())],
            body: Vec::new(),
            peer: "127.0.0.1:5".parse().unwrap(),
        };
        assert_eq!(request.bearer(), None);
    }

    #[test]
    fn a_request_round_trips_with_its_body() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, peer) = listener.accept().unwrap();
            let request = read_request(&mut stream, peer).unwrap();
            let response = Response::json(
                200,
                &serde_json::json!({ "echo": String::from_utf8_lossy(&request.body) }),
            );
            write_response(&mut stream, &response).unwrap();
            request
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let body = br#"{"v":1,"seq":1,"ct":"abc"}"#;
        write!(
            client,
            "POST /api/command HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer t\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n",
            body.len()
        )
        .unwrap();
        client.write_all(body).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        let request = server.join().unwrap();
        assert_eq!(request.method, "POST");
        assert_eq!(request.path, "/api/command");
        assert_eq!(request.bearer(), Some("t"));
        assert_eq!(request.body, body.to_vec());
        assert!(reply.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(reply.contains("Content-Type: application/json; charset=utf-8\r\n"));
        assert!(reply.contains("Cache-Control: no-store\r\n"));
        assert!(reply.contains("Connection: close\r\n\r\n{\"echo\":\"{\\\"v\\\":1,\\\"seq\\\":1,\\\"ct\\\":\\\"abc\\\"}\"}\n"));
    }

    #[test]
    fn oversized_or_unbounded_bodies_are_refused() {
        for (head, expected) in [
            (
                format!(
                    "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
                    MAX_BODY_BYTES + 1
                ),
                "the request body is too large",
            ),
            (
                "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: nope\r\n\r\n".to_string(),
                "bad content-length",
            ),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, peer) = listener.accept().unwrap();
                read_request(&mut stream, peer).unwrap_err()
            });
            let mut client = TcpStream::connect(addr).unwrap();
            client.write_all(head.as_bytes()).unwrap();
            let error = server.join().unwrap();
            assert_eq!(error.kind(), io::ErrorKind::InvalidData);
            assert_eq!(error.to_string(), expected);
        }
    }

    /// A client that trickles its request a byte at a time never holds the
    /// connection past the deadline, whatever each read's own timeout allows.
    #[test]
    fn a_trickling_request_is_cut_off_at_its_deadline() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, peer) = listener.accept().unwrap();
            let started = Instant::now();
            let error =
                read_request_within(&mut stream, peer, Duration::from_millis(300)).unwrap_err();
            (error, started.elapsed())
        });
        let mut client = TcpStream::connect(addr).unwrap();
        let request = format!(
            "POST /api/command HTTP/1.1\r\nHost: x\r\nContent-Length: {}\r\n\r\n",
            MAX_BODY_BYTES
        );
        let deadline = Instant::now() + Duration::from_secs(5);
        for byte in request
            .bytes()
            .chain(std::iter::repeat_n(b'x', MAX_BODY_BYTES))
        {
            if client.write_all(&[byte]).is_err() || Instant::now() > deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        let (error, elapsed) = server.join().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::TimedOut, "{error}");
        assert_eq!(error.to_string(), "the request did not arrive in time");
        assert!(
            elapsed < Duration::from_secs(2),
            "the cutoff came at {elapsed:?}"
        );
    }

    /// A linked machine's state push is a whole fleet snapshot and gets a larger
    /// body bound than an envelope or a proof; every other path keeps the small one.
    #[test]
    fn a_state_push_may_carry_more_than_a_command() {
        let oversized = MAX_BODY_BYTES + 64 * 1024;
        // The snapshot bound is for a request that names a bearer; one that
        // names none is held to the envelope bound before its body is read.
        for (path, bound, bearer, accepted) in [
            ("/api/link/state", oversized, true, true),
            ("/api/link/state", oversized, false, false),
            ("/api/link/state", MAX_BODY_BYTES, false, true),
            ("/api/command", oversized, true, false),
            ("/api/command", MAX_BODY_BYTES, false, true),
        ] {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let server = std::thread::spawn(move || {
                let (mut stream, peer) = listener.accept().unwrap();
                read_request_within(&mut stream, peer, REQUEST_DEADLINE)
            });
            let mut client = TcpStream::connect(addr).unwrap();
            let authorization = if bearer {
                "Authorization: Bearer t\r\n"
            } else {
                ""
            };
            write!(
                client,
                "POST {path} HTTP/1.1\r\nHost: x\r\n{authorization}Content-Length: {bound}\r\n\r\n"
            )
            .unwrap();
            if accepted {
                let sent = std::thread::spawn(move || {
                    let chunk = vec![b'x'; 64 * 1024];
                    let mut left = bound;
                    while left > 0 {
                        let n = left.min(chunk.len());
                        if client.write_all(&chunk[..n]).is_err() {
                            break;
                        }
                        left -= n;
                    }
                });
                let request = server.join().unwrap().unwrap();
                sent.join().unwrap();
                assert_eq!(request.body.len(), bound, "{path}");
            } else {
                let error = server.join().unwrap().unwrap_err();
                assert_eq!(error.kind(), io::ErrorKind::InvalidData, "{path}");
                assert_eq!(error.to_string(), "the request body is too large");
            }
        }
    }

    #[test]
    fn events_are_one_data_line_each() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            write_sse_head(&mut stream).unwrap();
            write_sse_comment(&mut stream, "ping").unwrap();
            write_sse_event(&mut stream, "{\"a\":1}").unwrap();
            assert!(write_sse_event(&mut stream, "{\"a\":\n1}").is_err());
            write_sse_event(&mut stream, "{\"a\":2}").unwrap();
        });
        let mut client = BufReader::new(TcpStream::connect(addr).unwrap());
        let mut text = String::new();
        client.read_to_string(&mut text).unwrap();
        server.join().unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n"));
        assert!(text.ends_with(": ping\n\ndata: {\"a\":1}\n\ndata: {\"a\":2}\n\n"));
    }
}
