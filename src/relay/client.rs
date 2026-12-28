//! The relay's HTTP client on `std::net::TcpStream`: the CLI talking to its
//! own relay over loopback, and `orbix relay link` on a linked machine. It
//! speaks plain `http://` only — there is no TLS crate in the tree — so a
//! link that must cross the internet goes through a VPN or an SSH tunnel,
//! which the docs say. Browsers terminate TLS themselves.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::{TcpStream, ToSocketAddrs};
use std::time::Duration;

const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const READ_TIMEOUT: Duration = Duration::from_secs(15);
/// The relay comments every fifteen seconds; nothing for longer than this
/// means the connection died without a FIN.
const STREAM_IDLE_TIMEOUT: Duration = Duration::from_secs(25);
const MAX_HEAD_BYTES: usize = 16 * 1024;
const MAX_BODY_BYTES: usize = 256 * 1024;

/// An `http://host[:port]` base, without a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Url {
    /// What `TcpStream::connect` takes: a name, an IPv4, or a bare IPv6.
    pub host: String,
    pub port: u16,
    /// `host[:port]` as written in a URL and a `Host` header.
    pub display: String,
}

impl Url {
    pub fn base(&self) -> String {
        format!("http://{}", self.display)
    }
}

#[derive(Debug)]
pub(crate) struct Reply {
    pub status: u16,
    pub body: Vec<u8>,
}

impl Reply {
    fn error_field(&self, field: &str) -> Option<String> {
        serde_json::from_slice::<serde_json::Value>(&self.body)
            .ok()?
            .get(field)?
            .as_str()
            .map(str::to_owned)
    }

    /// The body's error code, when it is the relay's one error shape.
    pub fn error_code(&self) -> Option<String> {
        self.error_field("error")
    }

    /// The body's error message, when it is the relay's one error shape.
    pub fn error_message(&self) -> Option<String> {
        self.error_field("message")
    }
}

/// Parses `http://host[:port][/path][#fragment]`; `Err` says what is wrong
/// in the user's terms. The fragment, when present, is returned apart.
pub(crate) fn parse_http_url(text: &str) -> Result<(Url, Option<String>), String> {
    let text = text.trim();
    let (scheme, rest) = text
        .split_once("://")
        .ok_or_else(|| format!("relay url {text:?} must start with http://"))?;
    if !scheme.eq_ignore_ascii_case("http") {
        return Err(format!(
            "relay url {text:?} must use http://; the relay speaks plain http, so terminate TLS in a reverse proxy for phones, or reach it through a VPN or an SSH tunnel for links"
        ));
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    let fragment = text
        .split_once('#')
        .map(|(_, fragment)| fragment.to_owned());
    let (host, port) = split_authority(authority)?;
    if host.is_empty() {
        return Err(format!("relay url {text:?} names no host"));
    }
    Ok((
        Url {
            host,
            port,
            display: authority.to_owned(),
        },
        fragment,
    ))
}

fn split_authority(authority: &str) -> Result<(String, u16), String> {
    if let Some(bracketed) = authority.strip_prefix('[') {
        let (host, rest) = bracketed
            .split_once(']')
            .ok_or_else(|| format!("relay host {authority:?} is not a valid [ipv6]:port"))?;
        let port = match rest {
            "" => 80,
            rest => rest
                .strip_prefix(':')
                .and_then(|port| port.parse().ok())
                .ok_or_else(|| format!("relay host {authority:?} has no valid port"))?,
        };
        return Ok((host.to_owned(), port));
    }
    Ok(match authority.rsplit_once(':') {
        Some((host, port)) => (
            host.to_owned(),
            port.parse()
                .map_err(|_| format!("relay host {authority:?} has no valid port"))?,
        ),
        None => (authority.to_owned(), 80),
    })
}

fn connect(url: &Url) -> io::Result<TcpStream> {
    let addresses: Vec<_> = (url.host.as_str(), url.port)
        .to_socket_addrs()
        .map_err(|err| io::Error::other(format!("{}: {err}", url.display)))?
        .collect();
    let mut last = io::Error::new(io::ErrorKind::AddrNotAvailable, "the host names no address");
    for addr in addresses {
        match TcpStream::connect_timeout(&addr, CONNECT_TIMEOUT) {
            Ok(stream) => return Ok(stream),
            Err(err) => last = err,
        }
    }
    Err(io::Error::new(
        last.kind(),
        format!("{}: {last}", url.display),
    ))
}

fn write_request(
    stream: &mut TcpStream,
    url: &Url,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &[u8],
) -> io::Result<()> {
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        url.display,
        body.len()
    );
    if let Some(bearer) = bearer {
        head.push_str("Authorization: Bearer ");
        head.push_str(bearer);
        head.push_str("\r\n");
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    stream.flush()
}

/// Reads the response head: the status, past every header.
fn read_status(reader: &mut impl BufRead) -> io::Result<u16> {
    let mut total = 0_usize;
    let mut status: Option<u16> = None;
    loop {
        let mut line = String::new();
        let read = reader.read_line(&mut line)?;
        if read == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "the relay closed the connection without answering",
            ));
        }
        total += read;
        if total > MAX_HEAD_BYTES {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                "the relay's head is too large",
            ));
        }
        let line = line.trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        if status.is_none() {
            let mut parts = line.split(' ');
            let version = parts.next().unwrap_or_default();
            let code = parts.next().unwrap_or_default();
            if !version.starts_with("HTTP/1.") {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the relay did not answer HTTP/1.1",
                ));
            }
            status = Some(code.parse().map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the relay's status line is malformed",
                )
            })?);
        }
    }
    status.ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, "the relay's head was empty"))
}

fn read_body(reader: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut body = Vec::new();
    reader.read_to_end(&mut body)?;
    if body.len() > MAX_BODY_BYTES {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the relay's body is too large",
        ));
    }
    Ok(body)
}

/// One request, one reply; the relay closes the connection after it.
pub(crate) fn request(
    url: &Url,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &[u8],
) -> io::Result<Reply> {
    let mut stream = connect(url)?;
    stream.set_read_timeout(Some(READ_TIMEOUT))?;
    write_request(&mut stream, url, method, path, bearer, body)?;
    let mut reader = BufReader::new(stream);
    let status = read_status(&mut reader)?;
    let body = read_body(&mut reader)?;
    Ok(Reply { status, body })
}

/// A server-sent-events stream: `data:` lines, in order, until the relay
/// or the network closes it.
pub(crate) struct EventStream {
    reader: BufReader<TcpStream>,
    pub status: u16,
}

pub(crate) fn open_event_stream(
    url: &Url,
    path: &str,
    bearer: Option<&str>,
) -> io::Result<EventStream> {
    let mut stream = connect(url)?;
    stream.set_read_timeout(Some(STREAM_IDLE_TIMEOUT))?;
    write_request(&mut stream, url, "GET", path, bearer, &[])?;
    let mut reader = BufReader::new(stream);
    let status = read_status(&mut reader)?;
    Ok(EventStream { reader, status })
}

impl EventStream {
    /// The next `data:` payload, or `None` at a clean end of stream.
    pub fn next_event(&mut self) -> io::Result<Option<String>> {
        loop {
            let mut line = String::new();
            if self.reader.read_line(&mut line)? == 0 {
                return Ok(None);
            }
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            return Ok(Some(data.trim().to_owned()));
        }
    }

    /// The rest of a reply that is not a stream: an error body.
    pub fn body(self) -> io::Result<Vec<u8>> {
        let mut reader = self.reader;
        read_body(&mut reader)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::http::{
        read_request, write_response, write_sse_comment, write_sse_event, write_sse_head, Response,
    };

    #[test]
    fn urls_parse_into_host_port_and_fragment() {
        let (url, fragment) = parse_http_url("http://192.168.1.5:8787/#k=KEY").unwrap();
        assert_eq!(url.host, "192.168.1.5");
        assert_eq!(url.port, 8787);
        assert_eq!(url.base(), "http://192.168.1.5:8787");
        assert_eq!(fragment.as_deref(), Some("k=KEY"));
        let (url, fragment) = parse_http_url(" http://relay.lan ").unwrap();
        assert_eq!((url.host.as_str(), url.port), ("relay.lan", 80));
        assert_eq!(fragment, None);
        let (url, _) = parse_http_url("http://[::1]:8787/#k=K").unwrap();
        assert_eq!(
            (url.host.as_str(), url.port, url.display.as_str()),
            ("::1", 8787, "[::1]:8787")
        );
        assert_eq!(split_authority("[::1]").unwrap(), ("::1".into(), 80));
        for bad in [
            "https://relay.example",
            "192.168.1.5:8787",
            "http://",
            "http://host:port",
            "http://[::1:8787",
        ] {
            assert!(parse_http_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn requests_and_streams_round_trip_against_the_relay_head() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let url = Url {
            host: "127.0.0.1".into(),
            port,
            display: format!("127.0.0.1:{port}"),
        };
        let server = std::thread::spawn(move || {
            let peer = "127.0.0.1:1".parse().unwrap();
            // The first connection is closed before the second is served, or
            // the client's read-to-end would wait on it.
            let request = {
                let (mut first, _) = listener.accept().unwrap();
                let request = read_request(&mut first, peer).unwrap();
                write_response(&mut first, &Response::error(401, "unauthorized", "no")).unwrap();
                request
            };
            let (mut second, _) = listener.accept().unwrap();
            let stream_request = read_request(&mut second, peer).unwrap();
            write_sse_head(&mut second).unwrap();
            write_sse_comment(&mut second, "ping").unwrap();
            write_sse_event(&mut second, "{\"a\":1}").unwrap();
            write_sse_event(&mut second, "{\"a\":2}").unwrap();
            (request, stream_request)
        });
        let reply = request(&url, "POST", "/api/command", Some("t0k"), br#"{"x":1}"#).unwrap();
        assert_eq!(reply.status, 401);
        assert_eq!(reply.error_code(), Some("unauthorized".to_owned()));
        assert_eq!(reply.error_message(), Some("no".to_owned()));
        let mut stream = open_event_stream(&url, "/api/events", Some("t0k")).unwrap();
        assert_eq!(stream.status, 200);
        assert_eq!(stream.next_event().unwrap().as_deref(), Some("{\"a\":1}"));
        assert_eq!(stream.next_event().unwrap().as_deref(), Some("{\"a\":2}"));
        assert_eq!(stream.next_event().unwrap(), None);
        let (request, stream_request) = server.join().unwrap();
        assert_eq!(
            (
                request.method.as_str(),
                request.path.as_str(),
                request.bearer()
            ),
            ("POST", "/api/command", Some("t0k"))
        );
        assert_eq!(request.body, br#"{"x":1}"#);
        assert_eq!(
            (stream_request.method.as_str(), stream_request.path.as_str()),
            ("GET", "/api/events")
        );
    }

    #[test]
    fn a_refused_connection_reports_the_address() {
        let url = Url {
            host: "127.0.0.1".into(),
            port: 1,
            display: "127.0.0.1:1".into(),
        };
        let error = request(&url, "GET", "/api/pair", None, &[]).unwrap_err();
        assert!(error.to_string().contains("127.0.0.1:1"), "{error}");
    }
}
