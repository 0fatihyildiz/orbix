//! `orbix relay link`: a second machine in the fleet. It pairs with the
//! relay like a phone does — proves the key, keeps the fresh key the relay
//! hands back — then pushes its own snapshot whenever it changes, reads
//! commands off the relay's stream, runs each one against its own Orbix as
//! the `relay` actor, and posts the result. The relay host never reaches
//! into this machine: everything it knows about the machine arrives
//! encrypted from here.

use std::io;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::relay::client::{open_event_stream, request, Reply, Url};
use crate::relay::crypto::{
    unb64, DeviceKey, Envelope, SessionCrypto, DIR_CLIENT_TO_SERVER, DIR_SERVER_TO_CLIENT,
    DIR_SERVER_TO_REPLY, KEY_BYTES, SALT_BYTES, SID_BYTES,
};
use crate::relay::machine::Machine;
use crate::relay::protocol::{ClientMessage, ServerMessage};
use crate::relay::store::relay_dir;

/// How often the machine reads its own Orbix.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// Longest to wait before trying the relay again.
const MAX_BACKOFF: Duration = Duration::from_secs(30);
const LINK_FILE: &str = "link.json";

/// Why `relay link` gave up.
#[derive(Debug)]
pub(crate) enum LinkError {
    /// The relay no longer knows this machine's key: it was revoked.
    Revoked(String),
    Other(String),
}

/// What `relay link` keeps under `<state_dir>/relay/link.json`: the relay it
/// belongs to and the key it was enrolled with, so the next run needs no
/// new invitation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SavedLink {
    pub url: String,
    key: String,
    pub device: String,
    pub name: String,
}

impl SavedLink {
    pub(crate) fn key(&self) -> Option<DeviceKey> {
        DeviceKey::from_b64(&self.key)
    }
}

pub(crate) fn saved_link(state_dir: &Path) -> Option<SavedLink> {
    serde_json::from_slice(&std::fs::read(relay_dir(state_dir).join(LINK_FILE)).ok()?).ok()
}

fn save(state_dir: &Path, link: &SavedLink) -> io::Result<()> {
    let dir = relay_dir(state_dir);
    crate::security::create_private_dir(&dir)?;
    crate::security::write_private_file(
        &dir.join(LINK_FILE),
        format!("{}\n", serde_json::to_string(link)?).as_bytes(),
    )
}

/// One paired session with the relay, shared by the pusher and the stream.
struct Session {
    bearer: String,
    crypto: SessionCrypto,
    c2s_seq: u64,
}

impl Session {
    fn seal(&mut self, message: &ClientMessage) -> io::Result<Envelope> {
        self.c2s_seq += 1;
        self.crypto
            .seal(
                DIR_CLIENT_TO_SERVER,
                self.c2s_seq,
                &serde_json::to_vec(message)?,
            )
            .map_err(|err| io::Error::other(format!("sealing for the relay: {err:?}")))
    }
}

/// An envelope as the bytes the relay reads.
fn envelope_body(envelope: &Envelope) -> Vec<u8> {
    serde_json::to_vec(envelope).unwrap_or_default()
}

type Shared = Arc<Mutex<Session>>;

/// Links this machine to the relay at `url` with `key` (an invitation's, the
/// first time, or the device key a earlier run saved) until `stop` is set.
/// Saves the enrollment under the state directory as soon as it exists.
pub(crate) fn run(
    url: &Url,
    key: &DeviceKey,
    name: &str,
    state_dir: &Path,
    stop: Arc<AtomicBool>,
) -> Result<(), LinkError> {
    let hostname = crate::platform::hostname().unwrap_or_else(|| "orbix".to_owned());
    let mut backoff = Duration::from_secs(1);
    let mut key = key.clone();
    let mut reported_waiting = false;
    while !stop.load(Ordering::Relaxed) {
        match pair(url, &key, name) {
            Ok((session, rotated, device)) => {
                if let Some(fresh) = rotated {
                    key = fresh.clone();
                    let saved = SavedLink {
                        url: url.base(),
                        key: fresh.to_b64(),
                        device: device.clone(),
                        name: name.to_owned(),
                    };
                    save(state_dir, &saved).map_err(|err| {
                        LinkError::Other(format!(
                            "saving the link under {}: {err}",
                            relay_dir(state_dir).display()
                        ))
                    })?;
                }
                reported_waiting = false;
                backoff = Duration::from_secs(1);
                eprintln!("linked to {} as {device} ({hostname})", url.display);
                serve(url, session, &hostname, &stop);
            }
            Err(PairError::Revoked(why)) => return Err(LinkError::Revoked(why)),
            Err(PairError::Unreachable(why)) => {
                if !reported_waiting {
                    eprintln!("waiting for the relay at {}: {why}", url.display);
                    reported_waiting = true;
                }
            }
            Err(PairError::Other(why)) => eprintln!("orbix relay link: {why}"),
        }
        let wait_until = std::time::Instant::now() + backoff;
        while std::time::Instant::now() < wait_until && !stop.load(Ordering::Relaxed) {
            std::thread::sleep(Duration::from_millis(100));
        }
        backoff = (backoff * 2).min(MAX_BACKOFF);
    }
    Ok(())
}

enum PairError {
    Revoked(String),
    Unreachable(String),
    Other(String),
}

/// Pairs with the relay: the challenge, the proof, and the fresh key a new
/// device gets. Returns the session, the rotated key when there is one, and
/// the device id.
fn pair(
    url: &Url,
    key: &DeviceKey,
    name: &str,
) -> Result<(Shared, Option<DeviceKey>, String), PairError> {
    let bearer = key.pairing_token();
    let challenge = request(url, "GET", "/api/pair", Some(&bearer), &[])
        .map_err(|err| PairError::Unreachable(err.to_string()))?;
    let challenge = check(challenge)?;
    let salt: Vec<u8> = unb64(
        challenge
            .get("salt")
            .and_then(|salt| salt.as_str())
            .ok_or_else(|| PairError::Other("the relay's challenge has no salt".into()))?,
    )
    .ok_or_else(|| PairError::Other("the relay's salt is not base64url".into()))?;
    let nonce = unb64(
        challenge
            .get("nonce")
            .and_then(|nonce| nonce.as_str())
            .ok_or_else(|| PairError::Other("the relay's challenge has no nonce".into()))?,
    )
    .ok_or_else(|| PairError::Other("the relay's nonce is not base64url".into()))?;
    let sid_text = challenge
        .get("sid")
        .and_then(|sid| sid.as_str())
        .ok_or_else(|| PairError::Other("the relay's challenge has no sid".into()))?;
    let sid_bytes = unb64(sid_text)
        .filter(|sid| sid.len() == SID_BYTES)
        .ok_or_else(|| PairError::Other("the relay's sid is not 16 bytes".into()))?;
    let mut sid = [0_u8; SID_BYTES];
    sid.copy_from_slice(&sid_bytes);
    if salt.len() != SALT_BYTES {
        return Err(PairError::Other("the relay's salt is not 16 bytes".into()));
    }
    let proof = serde_json::json!({ "proof": key.proof(&nonce), "kind": "link", "label": name });
    let opened = request(
        url,
        "POST",
        "/api/pair",
        Some(&bearer),
        proof.to_string().as_bytes(),
    )
    .map_err(|err| PairError::Unreachable(err.to_string()))?;
    let opened = check(opened)?;
    let token = opened
        .get("session")
        .and_then(|session| session.as_str())
        .ok_or_else(|| PairError::Other("the relay opened no session".into()))?
        .to_owned();
    let device = opened
        .get("device")
        .and_then(|device| device.as_str())
        .unwrap_or_default()
        .to_owned();
    let session = Arc::new(Mutex::new(Session {
        bearer: token,
        crypto: key.session(&salt, sid),
        c2s_seq: 0,
    }));
    let rotated = match opened.get("rotate") {
        Some(serde_json::Value::Null) | None => Ok(None),
        Some(value) => {
            let envelope: Envelope = serde_json::from_value(value.clone()).map_err(|err| {
                PairError::Other(format!("the relay's rotation is not an envelope: {err}"))
            })?;
            let fresh = session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .crypto
                .open(DIR_SERVER_TO_REPLY, 0, &envelope)
                .map_err(|_| PairError::Other("the relay's rotation did not decrypt".into()))?;
            if fresh.len() != KEY_BYTES {
                return Err(PairError::Other("the relay's rotation is not a key".into()));
            }
            let mut key = [0_u8; KEY_BYTES];
            key.copy_from_slice(&fresh);
            Ok(Some(DeviceKey::new(key)))
        }
    }?;
    Ok((session, rotated, device))
}

/// Turns a reply into its JSON, or names why pairing cannot continue.
fn check(reply: Reply) -> Result<serde_json::Value, PairError> {
    let body = serde_json::from_slice::<serde_json::Value>(&reply.body).unwrap_or_default();
    match reply.status {
        200 => Ok(body),
        401 => Err(PairError::Revoked(format!(
            "the relay refused this machine's key ({}); pair again with a new invitation from `orbix relay pair`",
            body.get("message").and_then(|m| m.as_str()).unwrap_or("unknown key")
        ))),
        429 => Err(PairError::Unreachable("the relay is throttling this address".to_owned())),
        _ => Err(PairError::Other(format!(
            "the relay answered {}: {}",
            reply.status,
            body.get("message").and_then(|m| m.as_str()).unwrap_or("")
        ))),
    }
}

/// Pushes this machine's snapshot while a thread runs the commands the relay
/// dispatches; returns when the stream ends, so the caller reconnects.
fn serve(url: &Url, session: Shared, hostname: &str, stop: &AtomicBool) {
    let stream_session = Arc::clone(&session);
    let stream_url = url.clone();
    let stream_host = hostname.to_owned();
    let dispatch = crate::thread_spawn::spawn_named("relay-link-dispatch", move || {
        dispatch_loop(&stream_url, stream_session, &stream_host)
    });
    let Ok(dispatch) = dispatch else {
        return;
    };
    // The relay names this machine by its device id, whatever the snapshot
    // calls itself; the pusher only reads.
    let machine = Machine::open(String::new(), hostname.to_owned(), String::new());
    let mut last: Option<crate::relay::protocol::MachineState> = None;
    while !stop.load(Ordering::Relaxed) && !dispatch.is_finished() {
        let snapshot = machine.snapshot(crate::security::system_unix_ms());
        if last.as_ref() != Some(&snapshot) {
            let sealed = session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .seal(&ClientMessage::State {
                    machine: snapshot.clone(),
                });
            let Ok(envelope) = sealed else { return };
            match request(
                url,
                "POST",
                "/api/link/state",
                Some(&bearer_of(&session)),
                &envelope_body(&envelope),
            ) {
                Ok(reply) if reply.status == 200 => last = Some(snapshot),
                Ok(reply) if reply.status == 401 => {
                    eprintln!(
                        "orbix relay link: the relay ended this session ({}); pairing again",
                        reply.status
                    );
                    return;
                }
                Ok(_) | Err(_) => {}
            }
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn bearer_of(session: &Shared) -> String {
    session
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .bearer
        .clone()
}

/// Reads commands off the relay's stream and answers each one.
fn dispatch_loop(url: &Url, session: Shared, hostname: &str) {
    let bearer = bearer_of(&session);
    let mut s2c_seq = 0_u64;
    let mut machine: Option<Machine> = None;
    let mut stream = match open_event_stream(url, "/api/link/events", Some(&bearer)) {
        Ok(stream) => stream,
        Err(err) => {
            eprintln!(
                "orbix relay link: the command stream at {} failed: {err}",
                url.display
            );
            return;
        }
    };
    if stream.status != 200 {
        let refused = stream
            .body()
            .ok()
            .and_then(|body| serde_json::from_slice::<serde_json::Value>(&body).ok());
        if let Some(parsed) = refused {
            eprintln!(
                "orbix relay link: the relay refused the command stream ({}: {})",
                parsed["error"].as_str().unwrap_or("error"),
                parsed["message"].as_str().unwrap_or("")
            );
        }
        return;
    }
    loop {
        let event = match stream.next_event() {
            Ok(Some(event)) => event,
            Ok(None) => return,
            Err(_) => return,
        };
        let envelope: Envelope = match serde_json::from_str(&event) {
            Ok(envelope) => envelope,
            Err(_) => return,
        };
        s2c_seq += 1;
        let plaintext = {
            let session = session
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match session
                .crypto
                .open(DIR_SERVER_TO_CLIENT, s2c_seq, &envelope)
            {
                Ok(plaintext) => plaintext,
                Err(_) => return,
            }
        };
        let message: ServerMessage = match serde_json::from_slice(&plaintext) {
            Ok(message) => message,
            Err(_) => return,
        };
        let ServerMessage::Dispatch { id, origin, action } = message else {
            continue;
        };
        let machine = machine.get_or_insert_with(|| {
            Machine::open(
                origin.relay.clone(),
                hostname.to_owned(),
                origin.relay.clone(),
            )
        });
        let result = match machine.execute(&id, &origin, &action) {
            Ok(_) => ClientMessage::Result {
                id,
                ok: true,
                error: None,
            },
            Err(error) => ClientMessage::Result {
                id,
                ok: false,
                error: Some(error),
            },
        };
        let envelope = match session
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .seal(&result)
        {
            Ok(envelope) => envelope,
            Err(_) => return,
        };
        if request(
            url,
            "POST",
            "/api/link/result",
            Some(&bearer),
            &envelope_body(&envelope),
        )
        .is_err()
        {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_saved_link_round_trips_privately() {
        let dir = crate::relay::test_support::TempDir::new("link");
        assert!(saved_link(dir.path()).is_none());
        let key = DeviceKey::generate().unwrap();
        let saved = SavedLink {
            url: "http://relay.lan:8787".into(),
            key: key.to_b64(),
            device: "dev-1".into(),
            name: "laptop".into(),
        };
        save(dir.path(), &saved).unwrap();
        assert_eq!(saved_link(dir.path()), Some(saved));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(relay_dir(dir.path()).join(LINK_FILE))
                .unwrap()
                .permissions()
                .mode()
                & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
