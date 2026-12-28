//! Keys and envelopes of the relay. A device (a phone or a linked machine)
//! holds one 32-byte pairing key and nothing else: no Orbix token, no pane.
//! Every session derives its own key from that key and a fresh salt with
//! HKDF-SHA-256, and everything after pairing travels in AES-256-GCM
//! envelopes whose nonce is the direction and a monotonic sequence number, so
//! a key never encrypts twice under one nonce and a captured envelope cannot
//! be replayed. The pairing key itself never crosses the wire: the client
//! answers a server nonce with HMAC(key, nonce).
//!
//! The same construction is implemented for the browser in
//! `web/crypto.js` (WebCrypto); `tests/fixtures/relay/vectors.json` pins both.

use std::io;

use aes_gcm::aead::consts::{U12, U16};
use aes_gcm::aead::inout::InOutBuf;
use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes256Gcm, Key, Nonce, Tag};
use base64::Engine as _;
use hkdf::Hkdf;
use hmac::{Hmac, Mac};
use serde::{Deserialize, Serialize};
use sha2::Sha256;

pub(crate) const KEY_BYTES: usize = 32;
pub(crate) const SALT_BYTES: usize = 16;
pub(crate) const SID_BYTES: usize = 16;
pub(crate) const SESSION_TOKEN_BYTES: usize = 32;
pub(crate) const PROOF_BYTES: usize = 32;
const TAG_BYTES: usize = 16;
const TOKEN_BYTES: usize = 16;

const HKDF_INFO: &[u8] = b"orbix relay session v1";
const PAIRING_TOKEN_INFO: &[u8] = b"orbix relay pairing token";
const AAD_PREFIX: &[u8] = b"orbix-relay/v1";
/// Every envelope carries a direction tag in its nonce and AAD, so one
/// session key carries several channels without a nonce ever repeating: the
/// client's requests (1), the server's event stream (2), and the server's
/// replies to requests (3). Each channel counts its own sequence numbers.
pub(crate) const DIR_CLIENT_TO_SERVER: u8 = 1;
pub(crate) const DIR_SERVER_TO_CLIENT: u8 = 2;
pub(crate) const DIR_SERVER_TO_REPLY: u8 = 3;

pub(crate) type HmacSha256 = Hmac<Sha256>;

/// A device's pairing key, in base64url without padding.
#[derive(Clone, PartialEq, Eq)]
pub struct DeviceKey([u8; KEY_BYTES]);

impl Drop for DeviceKey {
    fn drop(&mut self) {
        self.0.fill(0);
    }
}

impl std::fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceKey([redacted])")
    }
}

/// Why an envelope was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CryptoError {
    /// Not valid base64url, or shorter than the authentication tag.
    Malformed,
    /// The tag did not verify: a wrong key, a tampered body, or a sequence
    /// number that does not match the one the nonce was built from.
    AuthFailed,
    /// The cipher refused to encrypt, which AES-GCM never does for a slice;
    /// named so no caller has to pretend otherwise.
    SealFailed,
}

/// One encrypted message. `seq` is the per-session counter the nonce is
/// built from; it is authenticated through the nonce and must grow by one
/// per message in each direction.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Envelope {
    pub v: u8,
    pub seq: u64,
    /// base64url of ciphertext followed by the 16-byte tag.
    pub ct: String,
}

/// The symmetric state of one paired session.
#[derive(Clone)]
pub struct SessionCrypto {
    key: [u8; KEY_BYTES],
    sid: [u8; SID_BYTES],
}

pub(crate) fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

pub(crate) fn unb64(text: &str) -> Option<Vec<u8>> {
    base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(text)
        .ok()
}

/// `len` random bytes from the operating system.
pub(crate) fn random(len: usize) -> io::Result<Vec<u8>> {
    let mut bytes = vec![0_u8; len];
    getrandom::fill(&mut bytes).map_err(|err| io::Error::other(err.to_string()))?;
    Ok(bytes)
}

fn hmac(key: &[u8], text: &[u8]) -> [u8; 32] {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC takes a key of any length");
    mac.update(text);
    mac.finalize().into_bytes().into()
}

impl DeviceKey {
    pub fn new(bytes: [u8; KEY_BYTES]) -> Self {
        Self(bytes)
    }

    pub fn generate() -> io::Result<Self> {
        let bytes = random(KEY_BYTES)?;
        let mut key = [0_u8; KEY_BYTES];
        key.copy_from_slice(&bytes);
        Ok(Self(key))
    }

    pub fn from_b64(text: &str) -> Option<Self> {
        let bytes = unb64(text)?;
        let key: [u8; KEY_BYTES] = bytes.try_into().ok()?;
        Some(Self(key))
    }

    /// The key as `orbix relay pair` prints it and the URL fragment carries it.
    pub fn to_b64(&self) -> String {
        b64(&self.0)
    }

    /// The raw bytes, for the rotation envelope that hands a new device its key.
    pub fn to_bytes(&self) -> [u8; KEY_BYTES] {
        self.0
    }

    fn bytes(&self) -> &[u8] {
        &self.0
    }

    /// What the client sends in `Authorization` to start pairing: a one-way
    /// function of the key, so the server can find the invitation or device
    /// without the key ever traveling in clear text.
    pub fn pairing_token(&self) -> String {
        b64(&hmac(self.bytes(), PAIRING_TOKEN_INFO)[..TOKEN_BYTES])
    }

    /// The answer to the server's nonce.
    pub fn proof(&self, nonce: &[u8]) -> String {
        b64(&hmac(self.bytes(), nonce))
    }

    /// Whether `proof` answers `nonce`; constant-time in the proof.
    pub fn verify_proof(&self, nonce: &[u8], proof: &str) -> bool {
        let Some(proof) = unb64(proof).filter(|p| p.len() == PROOF_BYTES) else {
            return false;
        };
        let mut mac =
            HmacSha256::new_from_slice(self.bytes()).expect("HMAC takes a key of any length");
        mac.update(nonce);
        mac.verify_slice(&proof).is_ok()
    }

    /// The session key for a pairing over this key: HKDF-SHA-256 with the
    /// server's fresh salt, so every session has its own key.
    pub fn session(&self, salt: &[u8], sid: [u8; SID_BYTES]) -> SessionCrypto {
        let hk = Hkdf::<Sha256>::new(Some(salt), self.bytes());
        let mut key = [0_u8; KEY_BYTES];
        hk.expand(HKDF_INFO, &mut key)
            .expect("a 32-byte output always fits HKDF-SHA-256");
        SessionCrypto { key, sid }
    }
}

impl SessionCrypto {
    pub fn sid_b64(&self) -> String {
        b64(&self.sid)
    }

    fn nonce(direction: u8, seq: u64) -> Nonce<U12> {
        let mut bytes = [0_u8; 12];
        bytes[3] = direction;
        bytes[4..].copy_from_slice(&seq.to_be_bytes());
        Nonce::from(bytes)
    }

    fn aad(&self, direction: u8) -> Vec<u8> {
        let mut aad = Vec::with_capacity(AAD_PREFIX.len() + SID_BYTES + 1);
        aad.extend_from_slice(AAD_PREFIX);
        aad.extend_from_slice(&self.sid);
        aad.push(direction);
        aad
    }

    fn cipher(&self) -> Aes256Gcm {
        Aes256Gcm::new(&Key::<Aes256Gcm>::from(self.key))
    }

    /// Encrypts `plaintext` as message number `seq` in `direction`.
    pub fn seal(&self, direction: u8, seq: u64, plaintext: &[u8]) -> Result<Envelope, CryptoError> {
        let mut buffer = plaintext.to_vec();
        let tag = self
            .cipher()
            .encrypt_inout_detached(
                &Self::nonce(direction, seq),
                &self.aad(direction),
                InOutBuf::from(buffer.as_mut_slice()),
            )
            .map_err(|_| CryptoError::SealFailed)?;
        buffer.extend_from_slice(&tag);
        Ok(Envelope {
            v: 1,
            seq,
            ct: b64(&buffer),
        })
    }

    /// Decrypts `envelope` when it is message number `seq` in `direction`.
    /// `seq` must be the one the caller expects next: the nonce is built from
    /// it, so an envelope replayed with its original number fails here.
    pub fn open(
        &self,
        direction: u8,
        seq: u64,
        envelope: &Envelope,
    ) -> Result<Vec<u8>, CryptoError> {
        if envelope.v != 1 || envelope.seq != seq {
            return Err(CryptoError::Malformed);
        }
        let mut body = unb64(&envelope.ct).ok_or(CryptoError::Malformed)?;
        if body.len() < TAG_BYTES {
            return Err(CryptoError::Malformed);
        }
        let tag = Tag::<U16>::try_from(&body[body.len() - TAG_BYTES..])
            .map_err(|_| CryptoError::Malformed)?;
        body.truncate(body.len() - TAG_BYTES);
        self.cipher()
            .decrypt_inout_detached(
                &Self::nonce(direction, seq),
                &self.aad(direction),
                InOutBuf::from(body.as_mut_slice()),
                &tag,
            )
            .map_err(|_| CryptoError::AuthFailed)?;
        Ok(body)
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    fn crypto() -> (DeviceKey, SessionCrypto) {
        let key = DeviceKey::new([7_u8; KEY_BYTES]);
        let session = key.session(&[9_u8; SALT_BYTES], [11_u8; SID_BYTES]);
        (key, session)
    }

    #[test]
    fn a_sealed_envelope_opens_with_the_same_session_and_direction() {
        let (_, session) = crypto();
        let envelope = session.seal(DIR_CLIENT_TO_SERVER, 1, b"hello").unwrap();
        assert_eq!(envelope.v, 1);
        assert_eq!(envelope.seq, 1);
        assert_eq!(
            session.open(DIR_CLIENT_TO_SERVER, 1, &envelope).ok(),
            Some(b"hello".to_vec())
        );
        // A new nonce per message: two seals of one plaintext differ.
        let again = session.seal(DIR_CLIENT_TO_SERVER, 2, b"hello").unwrap();
        assert_ne!(envelope.ct, again.ct);
    }

    #[test]
    fn a_wrong_key_direction_or_sequence_refuses() {
        let (key, session) = crypto();
        let envelope = session.seal(DIR_CLIENT_TO_SERVER, 5, b"hello").unwrap();
        assert_eq!(
            session.open(DIR_SERVER_TO_CLIENT, 5, &envelope),
            Err(CryptoError::AuthFailed)
        );
        assert_eq!(
            session.open(DIR_CLIENT_TO_SERVER, 6, &envelope),
            Err(CryptoError::Malformed)
        );
        let mut replayed = envelope.clone();
        replayed.seq = 6;
        assert_eq!(
            session.open(DIR_CLIENT_TO_SERVER, 6, &replayed),
            Err(CryptoError::AuthFailed)
        );
        let other = key.session(&[8_u8; SALT_BYTES], [11_u8; SID_BYTES]);
        assert_eq!(
            other.open(DIR_CLIENT_TO_SERVER, 5, &envelope),
            Err(CryptoError::AuthFailed)
        );
        let other_sid = key.session(&[9_u8; SALT_BYTES], [12_u8; SID_BYTES]);
        assert_eq!(
            other_sid.open(DIR_CLIENT_TO_SERVER, 5, &envelope),
            Err(CryptoError::AuthFailed)
        );
        let mut tampered = envelope.clone();
        tampered.ct = b64(&[0_u8; 32]);
        assert_eq!(
            session.open(DIR_CLIENT_TO_SERVER, 5, &tampered),
            Err(CryptoError::AuthFailed)
        );
        let mut short = envelope.clone();
        short.ct = b64(b"short");
        assert_eq!(
            session.open(DIR_CLIENT_TO_SERVER, 5, &short),
            Err(CryptoError::Malformed)
        );
        let mut unknown = envelope.clone();
        unknown.v = 2;
        assert_eq!(
            session.open(DIR_CLIENT_TO_SERVER, 5, &unknown),
            Err(CryptoError::Malformed)
        );
    }

    #[test]
    fn a_proof_is_a_mac_of_the_nonce_and_verifies_only_for_the_key() {
        let (key, _) = crypto();
        let nonce = [1_u8; 16];
        let proof = key.proof(&nonce);
        assert_eq!(proof.len(), 43, "base64url of 32 bytes without padding");
        assert!(key.verify_proof(&nonce, &proof));
        assert!(!key.verify_proof(&[2_u8; 16], &proof));
        let other = DeviceKey::new([8_u8; KEY_BYTES]);
        assert!(!other.verify_proof(&nonce, &proof));
        assert!(!key.verify_proof(&nonce, "not base64!"));
        assert!(!key.verify_proof(&nonce, &b64(&[0_u8; 31])));
    }

    #[test]
    fn a_pairing_token_is_stable_and_reveals_nothing_reversible() {
        let key = DeviceKey::new([3_u8; KEY_BYTES]);
        assert_eq!(key.pairing_token(), key.pairing_token());
        assert_eq!(
            key.pairing_token().len(),
            22,
            "base64url of 16 bytes without padding"
        );
        assert_ne!(
            key.pairing_token(),
            DeviceKey::new([4_u8; KEY_BYTES]).pairing_token()
        );
        assert!(!key.to_b64().is_empty());
        assert_eq!(
            DeviceKey::from_b64(&key.to_b64()).map(|k| k.to_b64()),
            Some(key.to_b64())
        );
        assert!(DeviceKey::from_b64("not base64!").is_none());
        assert!(DeviceKey::from_b64(&b64(&[1_u8; 31])).is_none());
    }
}
