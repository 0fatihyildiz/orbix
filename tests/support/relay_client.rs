//! A phone as the integration tests play it: the pairing handshake and the
//! envelope construction written from the protocol description in
//! `src/relay/crypto.rs`, not shared with the binary, over a plain
//! `TcpStream`. Every test that pairs through this checks that an independent
//! implementation of the construction talks to the relay.

use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;

use aes_gcm::aead::consts::{U12, U16};
use aes_gcm::aead::inout::InOutBuf;
use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce, Tag};
use base64::Engine as _;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use sha2::Sha256;

pub const DIR_CLIENT_TO_SERVER: u8 = 1;
pub const DIR_SERVER_TO_STREAM: u8 = 2;
pub const DIR_SERVER_TO_REPLY: u8 = 3;

pub fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub fn unb64(text: &str) -> Vec<u8> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .expect("base64url")
}

fn hmac(key: &[u8], text: &[u8]) -> Vec<u8> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("any key length");
    mac.update(text);
    mac.finalize().into_bytes().to_vec()
}

/// What `Authorization` carries to start pairing.
pub fn pairing_token(key: &[u8]) -> String {
    b64(&hmac(key, b"orbix relay pairing token")[..16])
}

pub fn proof(key: &[u8], nonce: &[u8]) -> String {
    b64(&hmac(key, nonce))
}

/// An `http://host:port` relay.
#[derive(Debug, Clone)]
pub struct RelayUrl {
    pub host: String,
    pub port: u16,
}

impl RelayUrl {
    pub fn parse(text: &str) -> Self {
        let (host, port) = text
            .trim_start_matches("http://")
            .trim_end_matches('/')
            .rsplit_once(':')
            .expect("host:port");
        Self {
            host: host.to_owned(),
            port: port.parse().expect("port"),
        }
    }
}

#[derive(Debug)]
pub struct Reply {
    pub status: u16,
    pub body: serde_json::Value,
}

/// One request over a fresh connection; the relay answers and closes.
pub fn request(
    url: &RelayUrl,
    method: &str,
    path: &str,
    bearer: Option<&str>,
    body: &[u8],
) -> io::Result<Reply> {
    let mut stream = TcpStream::connect((url.host.as_str(), url.port))?;
    stream.set_read_timeout(Some(std::time::Duration::from_secs(15)))?;
    let mut head = format!(
        "{method} {path} HTTP/1.1\r\nHost: {}:{}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
        url.host,
        url.port,
        body.len()
    );
    if let Some(bearer) = bearer {
        head.push_str(&format!("Authorization: Bearer {bearer}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes())?;
    stream.write_all(body)?;
    let mut reader = BufReader::new(stream);
    let status = read_status(&mut reader)?;
    let mut rest = String::new();
    reader.read_to_string(&mut rest)?;
    let body = serde_json::from_str(&rest).unwrap_or(serde_json::Value::Null);
    Ok(Reply { status, body })
}

fn read_status(reader: &mut impl BufRead) -> io::Result<u16> {
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line)? == 0 {
            return Err(io::Error::new(io::ErrorKind::UnexpectedEof, "no head"));
        }
        if line.starts_with("HTTP/1.1 ") {
            let status: u16 = line["HTTP/1.1 ".len()..]
                .split_whitespace()
                .next()
                .and_then(|status| status.parse().ok())
                .ok_or_else(|| io::Error::other("bad status line"))?;
            // Drain the headers.
            while !line.ends_with("\r\n\r\n") {
                let mut header = String::new();
                if reader.read_line(&mut header)? == 0 {
                    break;
                }
                line.push_str(&header);
            }
            return Ok(status);
        }
    }
}

/// A paired session: one key, one counter each way, one bearer.
pub struct Session {
    pub bearer: String,
    pub device: String,
    key: [u8; 32],
    sid: Vec<u8>,
    c2s: u64,
    reply_seq: u64,
}

impl Session {
    /// Pairs with `key`; a first pairing returns the fresh key the relay
    /// hands back inside the rotation.
    pub fn pair(url: &RelayUrl, key: &[u8], kind: &str) -> io::Result<(Self, Option<[u8; 32]>)> {
        let token = pairing_token(key);
        let challenge = request(url, "GET", "/api/pair", Some(&token), &[])?;
        if challenge.status != 200 {
            return Err(io::Error::other(format!(
                "the relay refused to start pairing: {} {}",
                challenge.status, challenge.body
            )));
        }
        let nonce = unb64(challenge.body["nonce"].as_str().expect("nonce"));
        let salt = unb64(challenge.body["salt"].as_str().expect("salt"));
        let sid = unb64(challenge.body["sid"].as_str().expect("sid"));
        let body = serde_json::json!({ "proof": proof(key, &nonce), "kind": kind, "label": format!("test {kind}") });
        let opened = request(
            url,
            "POST",
            "/api/pair",
            Some(&token),
            body.to_string().as_bytes(),
        )?;
        if opened.status != 200 {
            return Err(io::Error::other(format!(
                "the relay refused the proof: {} {}",
                opened.status, opened.body
            )));
        }
        let hk = Hkdf::<Sha256>::new(Some(&salt), key);
        let mut session_key = [0_u8; 32];
        hk.expand(b"orbix relay session v1", &mut session_key)
            .expect("32 bytes fit");
        let session = Self {
            bearer: opened.body["session"].as_str().expect("session").to_owned(),
            device: opened.body["device"]
                .as_str()
                .unwrap_or_default()
                .to_owned(),
            key: session_key,
            sid,
            c2s: 0,
            reply_seq: 0,
        };
        let rotated = match &opened.body["rotate"] {
            serde_json::Value::Null => None,
            envelope => {
                let raw = session.open_raw(DIR_SERVER_TO_REPLY, 0, envelope);
                Some(raw.try_into().expect("a 32-byte key"))
            }
        };
        Ok((session, rotated))
    }

    fn aad(&self, direction: u8) -> Vec<u8> {
        let mut aad = b"orbix-relay/v1".to_vec();
        aad.extend_from_slice(&self.sid);
        aad.push(direction);
        aad
    }

    fn nonce(direction: u8, seq: u64) -> Nonce<U12> {
        let mut bytes = [0_u8; 12];
        bytes[3] = direction;
        bytes[4..].copy_from_slice(&seq.to_be_bytes());
        Nonce::from(bytes)
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new(&Key::<Aes256Gcm>::from(self.key))
    }

    fn seal(&mut self, direction: u8, seq: u64, plaintext: &[u8]) -> serde_json::Value {
        let mut buffer = plaintext.to_vec();
        let tag = self
            .cipher()
            .encrypt_inout_detached(
                &Self::nonce(direction, seq),
                &self.aad(direction),
                InOutBuf::from(buffer.as_mut_slice()),
            )
            .expect("encrypt");
        buffer.extend_from_slice(&tag);
        serde_json::json!({ "v": 1, "seq": seq, "ct": b64(&buffer) })
    }

    /// Opens an envelope as message `seq` of `direction`, to raw bytes.
    pub fn open_raw(&self, direction: u8, seq: u64, envelope: &serde_json::Value) -> Vec<u8> {
        assert_eq!(
            envelope["seq"].as_u64(),
            Some(seq),
            "the envelope's sequence"
        );
        let mut body = unb64(envelope["ct"].as_str().expect("ct"));
        let tag = Tag::<U16>::try_from(&body[body.len() - 16..]).expect("a 16-byte tag");
        body.truncate(body.len() - 16);
        self.cipher()
            .decrypt_inout_detached(
                &Self::nonce(direction, seq),
                &self.aad(direction),
                InOutBuf::from(body.as_mut_slice()),
                &tag,
            )
            .expect("the envelope authenticates");
        body
    }

    /// Opens an envelope to the JSON it carries.
    pub fn open(&self, direction: u8, seq: u64, envelope: &serde_json::Value) -> serde_json::Value {
        serde_json::from_slice(&self.open_raw(direction, seq, envelope)).expect("JSON inside")
    }

    /// The next client envelope.
    pub fn seal_request(&mut self, plaintext: &serde_json::Value) -> serde_json::Value {
        self.c2s += 1;
        self.seal(
            DIR_CLIENT_TO_SERVER,
            self.c2s,
            plaintext.to_string().as_bytes(),
        )
    }

    /// `GET /api/state`: the fleet decrypted, and the ciphertext it came in
    /// as, so a test can check what the wire carried.
    pub fn state(&mut self, url: &RelayUrl) -> io::Result<(serde_json::Value, String)> {
        let reply = request(url, "GET", "/api/state", Some(&self.bearer), &[])?;
        assert_eq!(reply.status, 200, "{reply:?}");
        let ct = reply.body["ct"].as_str().unwrap_or_default().to_owned();
        self.reply_seq += 1;
        let message = self.open(DIR_SERVER_TO_REPLY, self.reply_seq, &reply.body);
        assert_eq!(message["type"], "state", "{message}");
        Ok((message["fleet"].clone(), ct))
    }

    /// `POST /api/command` with a sealed envelope; the reply is the sealed
    /// result, which is returned opened, or the relay's plaintext refusal.
    pub fn command(&mut self, url: &RelayUrl, envelope: &serde_json::Value) -> io::Result<Reply> {
        let reply = request(
            url,
            "POST",
            "/api/command",
            Some(&self.bearer),
            envelope.to_string().as_bytes(),
        )?;
        if reply.status == 200 {
            self.reply_seq += 1;
            return Ok(Reply {
                status: 200,
                body: self.open(DIR_SERVER_TO_REPLY, self.reply_seq, &reply.body),
            });
        }
        Ok(reply)
    }

    /// Opens `GET /api/events` and reads one event: the fleet now, or the
    /// next message once it arrives. The stream counts its own sequence
    /// numbers, so the session stays usable while it is open.
    pub fn open_events(&self, url: &RelayUrl) -> io::Result<Events> {
        let mut stream = TcpStream::connect((url.host.as_str(), url.port))?;
        stream.set_read_timeout(Some(std::time::Duration::from_secs(20)))?;
        write!(
            stream,
            "GET /api/events HTTP/1.1\r\nHost: {}:{}\r\nAuthorization: Bearer {}\r\nConnection: close\r\n\r\n",
            url.host,
            url.port,
            self.bearer
        )?;
        let mut reader = BufReader::new(stream);
        assert_eq!(read_status(&mut reader)?, 200, "the stream opens");
        Ok(Events {
            reader,
            key: self.key,
            sid: self.sid.clone(),
            stream_seq: 0,
        })
    }
}

/// An open event stream, reading one envelope at a time.
pub struct Events {
    reader: BufReader<TcpStream>,
    key: [u8; 32],
    sid: Vec<u8>,
    stream_seq: u64,
}

impl Events {
    /// The next message on the stream, decrypted.
    pub fn next_message(&mut self) -> io::Result<serde_json::Value> {
        loop {
            let mut line = String::new();
            if self.reader.read_line(&mut line)? == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "the stream ended",
                ));
            }
            let Some(data) = line.strip_prefix("data:") else {
                continue;
            };
            let envelope: serde_json::Value = serde_json::from_str(data.trim())?;
            self.stream_seq += 1;
            let cipher = Aes256Gcm::new(&Key::<Aes256Gcm>::from(self.key));
            let mut aad = b"orbix-relay/v1".to_vec();
            aad.extend_from_slice(&self.sid);
            aad.push(DIR_SERVER_TO_STREAM);
            let mut body = unb64(envelope["ct"].as_str().expect("ct"));
            assert_eq!(envelope["seq"].as_u64(), Some(self.stream_seq));
            let tag = Tag::<U16>::try_from(&body[body.len() - 16..]).expect("a 16-byte tag");
            body.truncate(body.len() - 16);
            cipher
                .decrypt_inout_detached(
                    &Session::nonce(DIR_SERVER_TO_STREAM, self.stream_seq),
                    &aad,
                    InOutBuf::from(body.as_mut_slice()),
                    &tag,
                )
                .expect("the stream envelope authenticates");
            return Ok(serde_json::from_slice(&body).expect("JSON inside"));
        }
    }
}
