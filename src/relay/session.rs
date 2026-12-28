//! Paired sessions and what they may do. A session exists after a device
//! proved its key: it has its own HKDF key, a bearer token that only names it
//! (useless without the key, since everything it fetches is ciphertext), a
//! monotonic counter per direction, and a command budget. The first counter
//! stops replays: an envelope whose `seq` does not exceed the last one
//! accepted is refused before it is decrypted, and the nonce is built from
//! `seq`, so a replayed envelope fails the tag even if the check were skipped.
//! Proof failures and pairing attempts are counted per address and throttled.

use std::collections::{HashMap, VecDeque};
use std::io;
use std::net::IpAddr;

use crate::relay::crypto::{
    b64, random, CryptoError, DeviceKey, Envelope, SessionCrypto, PROOF_BYTES, SALT_BYTES,
    SESSION_TOKEN_BYTES, SID_BYTES,
};
use crate::relay::protocol::{ClientMessage, ServerMessage};
use crate::relay::store::DeviceKind;
use crate::security::Clock;

/// How long a nonce waits for its proof.
pub(crate) const PROOF_TTL_MS: u64 = 60_000;

/// Pairing challenges one address may start per window.
pub(crate) const PAIR_REQUESTS_PER_WINDOW: usize = 60;
/// Wrong proofs from one address inside the window before it is throttled.
pub(crate) const MAX_PROOF_FAILURES: usize = 5;
pub(crate) const THROTTLE_WINDOW_MS: u64 = 60_000;
/// Commands one session may send per minute.
pub(crate) const COMMANDS_PER_MINUTE: usize = 60;
/// A session with no request for this long is forgotten; the device pairs again.
pub(crate) const SESSION_IDLE_MS: u64 = 60 * 60_000;

pub(crate) struct Session {
    /// The bearer the client presents after pairing; the key to `Sessions`.
    pub token: String,
    pub device: String,
    pub kind: DeviceKind,
    pub crypto: SessionCrypto,
    /// The last client sequence number accepted.
    c2s_seq: u64,
    /// The last sequence number sent on each server channel.
    stream_seq: u64,
    reply_seq: u64,
    last_used_ms: u64,
    /// Unix milliseconds of recent commands, for the budget.
    commands: VecDeque<u64>,
}

/// A nonce the relay issued and waits to see answered.
pub(crate) struct Challenge {
    pub nonce: Vec<u8>,
    pub salt: Vec<u8>,
    pub sid: [u8; SID_BYTES],
    pub expires_ms: u64,
}

/// The two ways the server talks to a client. Each counts its own sequence
/// numbers, so a reply racing an event on the stream never looks like a
/// replay to the client.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Channel {
    /// The long-lived event stream.
    Stream,
    /// The answer to one request.
    Reply,
}

impl Channel {
    fn direction(self) -> u8 {
        match self {
            Self::Stream => crate::relay::crypto::DIR_SERVER_TO_CLIENT,
            Self::Reply => crate::relay::crypto::DIR_SERVER_TO_REPLY,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PairRefused {
    /// The address started too many pairings or got too many proofs wrong.
    Throttled,
    /// The proof did not answer the nonce, or the challenge expired.
    Denied,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Reject {
    /// `seq` did not exceed the last one accepted: a replay.
    Replay,
    Malformed,
    AuthFailed,
    /// The cipher refused to seal a reply; the request itself was fine.
    SealFailed,
    RateLimited,
    /// The device was revoked while the session lived.
    Revoked,
}

impl From<CryptoError> for Reject {
    fn from(error: CryptoError) -> Self {
        match error {
            CryptoError::Malformed => Reject::Malformed,
            CryptoError::AuthFailed => Reject::AuthFailed,
            CryptoError::SealFailed => Reject::SealFailed,
        }
    }
}

/// Sliding windows counted per address or per session.
#[derive(Default)]
struct Windows {
    hits: HashMap<IpAddr, VecDeque<u64>>,
}

fn prune_within(queue: &mut VecDeque<u64>, now: u64, window_ms: u64) {
    while queue
        .front()
        .is_some_and(|at| now.saturating_sub(*at) >= window_ms)
    {
        queue.pop_front();
    }
}

impl Windows {
    /// How many hits `ip` has inside `window_ms`.
    fn count(&mut self, ip: IpAddr, now: u64, window_ms: u64) -> usize {
        let queue = self.hits.entry(ip).or_default();
        prune_within(queue, now, window_ms);
        queue.len()
    }

    fn record(&mut self, ip: IpAddr, now: u64, window_ms: u64) -> usize {
        let queue = self.hits.entry(ip).or_default();
        prune_within(queue, now, window_ms);
        queue.push_back(now);
        queue.len()
    }

    fn clear(&mut self, ip: IpAddr) {
        self.hits.remove(&ip);
    }

    fn sweep(&mut self, now: u64) {
        self.hits.retain(|_, queue| {
            prune_within(queue, now, THROTTLE_WINDOW_MS);
            !queue.is_empty()
        });
    }
}

#[derive(Default)]
pub(crate) struct Sessions {
    map: HashMap<String, Session>,
    challenges: HashMap<String, Challenge>,
    pair_requests: Windows,
    failures: Windows,
}

impl Sessions {
    /// Starts pairing for `token` from `ip`: a fresh nonce, salt, and session
    /// id, good for [`PROOF_TTL_MS`]. The same address may start
    /// [`PAIR_REQUESTS_PER_WINDOW`] pairings per window, and none while it is
    /// throttled for wrong proofs.
    pub(crate) fn challenge(
        &mut self,
        clock: &Clock,
        ip: IpAddr,
        token: &str,
    ) -> Result<&Challenge, PairRefused> {
        let now = clock.now_ms();
        self.sweep(now);
        if self.failures.count(ip, now, THROTTLE_WINDOW_MS) > MAX_PROOF_FAILURES
            || self.pair_requests.count(ip, now, THROTTLE_WINDOW_MS) >= PAIR_REQUESTS_PER_WINDOW
        {
            return Err(PairRefused::Throttled);
        }
        self.pair_requests.record(ip, now, THROTTLE_WINDOW_MS);
        let nonce = random(PROOF_BYTES).map_err(|_| PairRefused::Denied)?;
        let salt = random(SALT_BYTES).map_err(|_| PairRefused::Denied)?;
        let challenge = Challenge {
            nonce,
            salt,
            sid: sid().map_err(|_| PairRefused::Denied)?,
            expires_ms: now + PROOF_TTL_MS,
        };
        self.challenges.insert(token.to_owned(), challenge);
        Ok(&self.challenges[token])
    }

    /// Checks the answer to the live challenge and opens a session. A wrong
    /// proof is counted per address; past [`MAX_PROOF_FAILURES`] inside the
    /// window the address is throttled instead of told whether it was wrong.
    pub(crate) fn prove(
        &mut self,
        clock: &Clock,
        ip: IpAddr,
        token: &str,
        key: &DeviceKey,
        proof: &str,
        device: String,
        kind: DeviceKind,
    ) -> Result<(String, SessionCrypto), PairRefused> {
        let now = clock.now_ms();
        let Some(challenge) = self.challenges.get(token) else {
            return Err(PairRefused::Denied);
        };
        let fresh = now < challenge.expires_ms;
        let matches = fresh && key.verify_proof(&challenge.nonce, proof);
        if !fresh {
            self.challenges.remove(token);
            return Err(PairRefused::Denied);
        }
        if self.failures.count(ip, now, THROTTLE_WINDOW_MS) > MAX_PROOF_FAILURES {
            return Err(PairRefused::Throttled);
        }
        if !matches {
            return if self.failures.record(ip, now, THROTTLE_WINDOW_MS) > MAX_PROOF_FAILURES {
                Err(PairRefused::Throttled)
            } else {
                Err(PairRefused::Denied)
            };
        }
        self.failures.clear(ip);
        let Some(challenge) = self.challenges.remove(token) else {
            return Err(PairRefused::Denied);
        };
        let session = Session {
            token: b64(&random(SESSION_TOKEN_BYTES).map_err(|_| PairRefused::Denied)?),
            device,
            kind,
            crypto: key.session(&challenge.salt, challenge.sid),
            c2s_seq: 0,
            stream_seq: 0,
            reply_seq: 0,
            last_used_ms: now,
            commands: VecDeque::new(),
        };
        let token = session.token.clone();
        let crypto = session.crypto.clone();
        self.map.insert(token.clone(), session);
        Ok((token, crypto))
    }

    pub(crate) fn get(&self, bearer: &str) -> Option<&Session> {
        self.map.get(bearer)
    }

    /// Opens a client envelope: replay check first, then the tag, then the
    /// command budget. `seq` must exceed the last one this session sent.
    pub(crate) fn accept(
        &mut self,
        clock: &Clock,
        bearer: &str,
        envelope: &Envelope,
    ) -> Result<ClientMessage, Reject> {
        let now = clock.now_ms();
        let session = self.map.get_mut(bearer).ok_or(Reject::Revoked)?;
        if envelope.seq == 0 || envelope.seq <= session.c2s_seq {
            return Err(Reject::Replay);
        }
        let plaintext = session.crypto.open(
            crate::relay::crypto::DIR_CLIENT_TO_SERVER,
            envelope.seq,
            envelope,
        )?;
        session.c2s_seq = envelope.seq;
        session.last_used_ms = now;
        let message: ClientMessage =
            serde_json::from_slice(&plaintext).map_err(|_| Reject::Malformed)?;
        if matches!(message, ClientMessage::Command { .. }) {
            prune_within(&mut session.commands, now, 60_000);
            if session.commands.len() >= COMMANDS_PER_MINUTE {
                return Err(Reject::RateLimited);
            }
            session.commands.push_back(now);
        }
        Ok(message)
    }

    /// Seals the next envelope of a session on `channel`.
    pub(crate) fn seal(
        &mut self,
        bearer: &str,
        message: &ServerMessage,
        channel: Channel,
    ) -> Result<Envelope, Reject> {
        let session = self.map.get_mut(bearer).ok_or(Reject::Revoked)?;
        let counter = match channel {
            Channel::Stream => &mut session.stream_seq,
            Channel::Reply => &mut session.reply_seq,
        };
        let seq = *counter + 1;
        let plaintext = serde_json::to_vec(message).map_err(|_| Reject::Malformed)?;
        let envelope = session.crypto.seal(channel.direction(), seq, &plaintext)?;
        *counter = seq;
        Ok(envelope)
    }

    /// Seals the rotation a new device gets in place of the key it paired
    /// with: reply number zero, carrying the raw new key.
    pub(crate) fn seal_rotation(
        &mut self,
        bearer: &str,
        new_key: &DeviceKey,
    ) -> Result<Envelope, Reject> {
        let session = self.map.get_mut(bearer).ok_or(Reject::Revoked)?;
        session
            .crypto
            .seal(Channel::Reply.direction(), 0, &new_key.to_bytes())
            .map_err(Reject::from)
    }

    pub(crate) fn device_of(&self, bearer: &str) -> Option<&str> {
        self.map.get(bearer).map(|session| session.device.as_str())
    }

    /// Names the device a just-opened session belongs to: an invitation
    /// becomes a device only after its proof checked out.
    pub(crate) fn set_device(&mut self, bearer: &str, device: String) -> bool {
        match self.map.get_mut(bearer) {
            Some(session) => {
                session.device = device;
                true
            }
            None => false,
        }
    }

    /// Ends one session (a pairing that could not be completed).
    pub(crate) fn remove(&mut self, bearer: &str) {
        self.map.remove(bearer);
    }

    /// Whether `device` has a live session.
    pub(crate) fn any_device(&self, device: &str) -> bool {
        self.map.values().any(|session| session.device == device)
    }

    /// Ends every session of a revoked device; returns how many.
    pub(crate) fn revoke_device(&mut self, device: &str) -> usize {
        let before = self.map.len();
        self.map.retain(|_, session| session.device != device);
        before - self.map.len()
    }

    /// Forgets idle sessions, stale challenges, and old window entries.
    pub(crate) fn sweep(&mut self, now: u64) {
        self.challenges
            .retain(|_, challenge| now < challenge.expires_ms);
        self.map
            .retain(|_, session| now.saturating_sub(session.last_used_ms) < SESSION_IDLE_MS);
        self.pair_requests.sweep(now);
        self.failures.sweep(now);
    }
}

fn sid() -> io::Result<[u8; SID_BYTES]> {
    random(SID_BYTES)?
        .try_into()
        .map_err(|_| io::Error::other("the session id is not 16 bytes"))
}

#[cfg(test)]
mod tests {
    use super::*;

    const LOCAL: IpAddr = IpAddr::V4(std::net::Ipv4Addr::LOCALHOST);
    const OTHER: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(10, 0, 0, 2));

    fn key() -> DeviceKey {
        DeviceKey::new([5_u8; 32])
    }

    struct Paired {
        sessions: Sessions,
        clock: Clock,
        bearer: String,
        crypto: SessionCrypto,
        seq: u64,
    }

    fn paired() -> Paired {
        let mut sessions = Sessions::default();
        let clock = Clock::pinned(1_000);
        let key = key();
        let token = key.pairing_token();
        let nonce = sessions
            .challenge(&clock, LOCAL, &token)
            .unwrap()
            .nonce
            .clone();
        let (bearer, crypto) = sessions
            .prove(
                &clock,
                LOCAL,
                &token,
                &key,
                &key.proof(&nonce),
                "dev-1".into(),
                DeviceKind::Phone,
            )
            .unwrap();
        Paired {
            sessions,
            clock,
            bearer,
            crypto,
            seq: 0,
        }
    }

    fn command(id: &str) -> ClientMessage {
        serde_json::from_value(serde_json::json!({
            "type": "command",
            "id": id,
            "machine": "m1",
            "action": {"type": "agent.interrupt", "target": "w1:p1"},
        }))
        .unwrap()
    }

    impl Paired {
        /// Seals the next client envelope.
        fn seal(&mut self, message: &ClientMessage) -> Envelope {
            self.seq += 1;
            self.crypto
                .seal(
                    crate::relay::crypto::DIR_CLIENT_TO_SERVER,
                    self.seq,
                    &serde_json::to_vec(message).unwrap(),
                )
                .unwrap()
        }

        fn accept(&mut self, envelope: &Envelope) -> Result<ClientMessage, Reject> {
            self.sessions.accept(&self.clock, &self.bearer, envelope)
        }
    }

    #[test]
    fn a_proof_opens_a_session_and_a_wrong_one_does_not() {
        let mut sessions = Sessions::default();
        let clock = Clock::pinned(1_000);
        let key = key();
        let token = key.pairing_token();
        let nonce = sessions
            .challenge(&clock, LOCAL, &token)
            .unwrap()
            .nonce
            .clone();
        let other = DeviceKey::new([6_u8; 32]);
        assert_eq!(
            sessions
                .prove(
                    &clock,
                    LOCAL,
                    &token,
                    &key,
                    &key.proof(&[9; 32]),
                    "d".into(),
                    DeviceKind::Phone
                )
                .err(),
            Some(PairRefused::Denied),
            "a proof of another nonce"
        );
        assert_eq!(
            sessions
                .prove(
                    &clock,
                    LOCAL,
                    &token,
                    &key,
                    &other.proof(&nonce),
                    "d".into(),
                    DeviceKind::Phone
                )
                .err(),
            Some(PairRefused::Denied),
            "another key's proof"
        );
        let (bearer, crypto) = sessions
            .prove(
                &clock,
                LOCAL,
                &token,
                &key,
                &key.proof(&nonce),
                "dev-1".into(),
                DeviceKind::Link,
            )
            .unwrap();
        assert_eq!(bearer.len(), 43, "base64url of 32 bytes");
        assert_eq!(sessions.device_of(&bearer), Some("dev-1"));
        // The session answers envelopes with a key derived from the same salt.
        let message = ServerMessage::Accepted {
            id: "c".into(),
            machine: "m".into(),
        };
        let sealed = sessions.seal(&bearer, &message, Channel::Stream).unwrap();
        let opened = crypto
            .open(
                crate::relay::crypto::DIR_SERVER_TO_CLIENT,
                sealed.seq,
                &sealed,
            )
            .unwrap();
        let opened: ServerMessage = serde_json::from_slice(&opened).unwrap();
        assert_eq!(opened, message);
        // The challenge was consumed: the same proof again is denied.
        assert_eq!(
            sessions
                .prove(
                    &clock,
                    LOCAL,
                    &token,
                    &key,
                    &key.proof(&nonce),
                    "dev-2".into(),
                    DeviceKind::Link
                )
                .err(),
            Some(PairRefused::Denied)
        );
        assert!(sessions.get("not a bearer").is_none());
    }

    #[test]
    fn a_challenge_expires() {
        let mut sessions = Sessions::default();
        let clock = Clock::pinned(1_000);
        let key = key();
        let token = key.pairing_token();
        let nonce = sessions
            .challenge(&clock, LOCAL, &token)
            .unwrap()
            .nonce
            .clone();
        clock.set(1_000 + PROOF_TTL_MS - 1);
        let proof = key.proof(&nonce);
        assert!(
            sessions
                .prove(
                    &clock,
                    LOCAL,
                    &token,
                    &key,
                    &proof,
                    "d".into(),
                    DeviceKind::Phone
                )
                .is_ok(),
            "one millisecond before expiry the proof still opens a session"
        );
        // A challenge lives once: a new one, left to expire, proves nothing.
        let nonce = sessions
            .challenge(&clock, LOCAL, &token)
            .unwrap()
            .nonce
            .clone();
        clock.set(1_000 + PROOF_TTL_MS + PROOF_TTL_MS);
        assert_eq!(
            sessions
                .prove(
                    &clock,
                    LOCAL,
                    &token,
                    &key,
                    &key.proof(&nonce),
                    "d".into(),
                    DeviceKind::Phone
                )
                .err(),
            Some(PairRefused::Denied),
            "an expired challenge is refused even with the right proof"
        );
    }

    #[test]
    fn wrong_proofs_are_throttled_per_address() {
        let mut sessions = Sessions::default();
        let clock = Clock::pinned(1_000);
        let key = key();
        let token = key.pairing_token();
        let nonce = sessions
            .challenge(&clock, LOCAL, &token)
            .unwrap()
            .nonce
            .clone();
        for _ in 0..MAX_PROOF_FAILURES {
            assert_eq!(
                sessions
                    .prove(
                        &clock,
                        LOCAL,
                        &token,
                        &key,
                        "wrong",
                        "d".into(),
                        DeviceKind::Phone
                    )
                    .err(),
                Some(PairRefused::Denied)
            );
        }
        // The next wrong proof tips it over: throttled from here on.
        assert_eq!(
            sessions
                .prove(
                    &clock,
                    LOCAL,
                    &token,
                    &key,
                    "wrong",
                    "d".into(),
                    DeviceKind::Phone
                )
                .err(),
            Some(PairRefused::Throttled)
        );
        // Even the right proof is refused while throttled.
        assert_eq!(
            sessions
                .prove(
                    &clock,
                    LOCAL,
                    &token,
                    &key,
                    &key.proof(&nonce),
                    "d".into(),
                    DeviceKind::Phone
                )
                .err(),
            Some(PairRefused::Throttled)
        );
        // And a fresh pairing from that address too.
        assert_eq!(
            sessions.challenge(&clock, LOCAL, &token).err(),
            Some(PairRefused::Throttled)
        );
        // Another address is unaffected.
        let nonce = sessions
            .challenge(&clock, OTHER, &token)
            .unwrap()
            .nonce
            .clone();
        assert!(sessions
            .prove(
                &clock,
                OTHER,
                &token,
                &key,
                &key.proof(&nonce),
                "d".into(),
                DeviceKind::Phone
            )
            .is_ok());
        // The window passes and the address may try again.
        clock.set(1_000 + THROTTLE_WINDOW_MS + 1);
        assert!(sessions.challenge(&clock, LOCAL, &token).is_ok());
    }

    #[test]
    fn pairing_requests_are_rate_limited_per_address() {
        let mut sessions = Sessions::default();
        let clock = Clock::pinned(1_000);
        for _ in 0..PAIR_REQUESTS_PER_WINDOW {
            assert!(sessions.challenge(&clock, LOCAL, "any").is_ok());
        }
        assert_eq!(
            sessions.challenge(&clock, LOCAL, "any").err(),
            Some(PairRefused::Throttled)
        );
        assert!(sessions.challenge(&clock, OTHER, "any").is_ok());
        clock.set(1_000 + THROTTLE_WINDOW_MS);
        assert!(sessions.challenge(&clock, LOCAL, "any").is_ok());
    }

    #[test]
    fn envelopes_must_advance_the_sequence() {
        let mut paired = paired();
        let first = paired.seal(&command("c1"));
        assert!(matches!(
            paired.accept(&first),
            Ok(ClientMessage::Command { .. })
        ));
        // The same envelope again is a replay, refused before any decryption.
        assert_eq!(paired.accept(&first), Err(Reject::Replay));
        let second = paired.seal(&command("c2"));
        assert!(paired.accept(&second).is_ok());
        // A replay with the sequence number edited upward fails the tag.
        let mut edited = first.clone();
        edited.seq = 3;
        assert_eq!(paired.accept(&edited), Err(Reject::AuthFailed));
        // Sequence zero is never valid, and neither is a session that is not known.
        let zero = paired
            .crypto
            .seal(crate::relay::crypto::DIR_CLIENT_TO_SERVER, 0, b"{}")
            .unwrap();
        assert_eq!(paired.accept(&zero), Err(Reject::Replay));
        assert_eq!(
            paired.sessions.accept(&paired.clock, "stranger", &second),
            Err(Reject::Revoked)
        );
    }

    #[test]
    fn an_envelope_of_another_session_refuses() {
        let mut first = paired();
        let mut stranger = paired();
        let envelope = first.seal(&command("c1"));
        assert_eq!(stranger.accept(&envelope), Err(Reject::AuthFailed));
    }

    #[test]
    fn commands_are_rate_limited_per_session() {
        let mut paired = paired();
        for n in 0..COMMANDS_PER_MINUTE {
            let envelope = paired.seal(&command(&format!("c{n}")));
            assert!(paired.accept(&envelope).is_ok());
        }
        let over = paired.seal(&command("over"));
        assert_eq!(paired.accept(&over), Err(Reject::RateLimited));
        // A link's result is not a command and is not budgeted.
        let push = paired.seal(&ClientMessage::Result {
            id: "c1".into(),
            ok: true,
            error: None,
        });
        assert!(paired.accept(&push).is_ok());
        paired.clock.set(1_000 + 60_000);
        let later = paired.seal(&command("later"));
        assert!(paired.accept(&later).is_ok());
    }

    #[test]
    fn server_envelopes_count_up_and_the_rotation_is_message_zero() {
        let mut paired = paired();
        let message = ServerMessage::Accepted {
            id: "c1".into(),
            machine: "m1".into(),
        };
        let first = paired
            .sessions
            .seal(&paired.bearer, &message, Channel::Stream)
            .unwrap();
        let second = paired
            .sessions
            .seal(&paired.bearer, &message, Channel::Stream)
            .unwrap();
        assert_eq!((first.seq, second.seq), (1, 2));
        assert!(paired
            .crypto
            .open(crate::relay::crypto::DIR_SERVER_TO_CLIENT, 2, &first)
            .is_err());
        let fresh = DeviceKey::new([42_u8; 32]);
        let rotation = paired
            .sessions
            .seal_rotation(&paired.bearer, &fresh)
            .unwrap();
        assert_eq!(rotation.seq, 0);
        assert_eq!(
            paired
                .crypto
                .open(crate::relay::crypto::DIR_SERVER_TO_REPLY, 0, &rotation)
                .unwrap(),
            fresh.to_bytes()
        );
        // The reply channel counts on its own, starting after the rotation.
        let reply = paired
            .sessions
            .seal(&paired.bearer, &message, Channel::Reply)
            .unwrap();
        assert_eq!(reply.seq, 1);
        let opened: ServerMessage = serde_json::from_slice(
            &paired
                .crypto
                .open(crate::relay::crypto::DIR_SERVER_TO_REPLY, 1, &reply)
                .unwrap(),
        )
        .unwrap();
        assert_eq!(opened, message);
        assert!(paired
            .crypto
            .open(crate::relay::crypto::DIR_SERVER_TO_CLIENT, 1, &reply)
            .is_err());
        assert_eq!(
            paired.sessions.seal("stranger", &message, Channel::Stream),
            Err(Reject::Revoked)
        );
    }

    #[test]
    fn idle_sessions_and_revoked_devices_are_forgotten() {
        let mut first = paired();
        assert_eq!(first.sessions.revoke_device("other"), 0);
        assert!(first.sessions.get(&first.bearer).is_some());
        assert_eq!(first.sessions.revoke_device("dev-1"), 1);
        assert!(first.sessions.get(&first.bearer).is_none());

        let mut later = paired();
        later.clock.set(1_000 + SESSION_IDLE_MS - 1);
        later.sessions.sweep(later.clock.now_ms());
        assert!(later.sessions.get(&later.bearer).is_some());
        later.clock.set(1_000 + SESSION_IDLE_MS);
        later.sessions.sweep(later.clock.now_ms());
        assert!(later.sessions.get(&later.bearer).is_none());
    }
}
