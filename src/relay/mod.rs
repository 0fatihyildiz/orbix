//! The relay: `orbix relay serve` on one machine, a phone's browser, and
//! `orbix relay link` on the others. A phone that approves a blocked agent
//! holds one pairing key and nothing else — no Orbix token, no pane, no SSH
//! key — and the network between it and the relay sees only ciphertext.
//! [`crypto`] is the construction, [`protocol`] the vocabulary inside the
//! envelopes, [`store`] and [`session`] what the relay remembers, [`server`]
//! the listener, [`link`] the client on a linked machine, and [`machine`]
//! the one place that talks to a local Orbix.
//!
//! The relay process runs in the same OS-user trust domain as Orbix on its
//! host: it can answer approvals there, exactly as the user could. What the
//! encryption protects is the path and the phone.

pub(crate) mod client;
pub(crate) mod crypto;
pub(crate) mod http;
pub(crate) mod link;
pub(crate) mod machine;
pub(crate) mod protocol;
pub(crate) mod server;
pub(crate) mod session;
pub(crate) mod store;

#[cfg(test)]
pub(crate) mod test_support {
    use std::path::{Path, PathBuf};

    /// A private directory under the system temp dir that a test removes
    /// when it ends. Each one is named for the test binary, the test, and
    /// the moment, so two tests never share one.
    pub(crate) struct TempDir(PathBuf);

    impl TempDir {
        pub(crate) fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|since| since.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir()
                .join(format!("orbix-relay-{name}-{}-{nanos}", std::process::id()));
            std::fs::create_dir_all(&path).expect("the temp dir is creatable");
            Self(path)
        }

        pub(crate) fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
}

#[cfg(test)]
mod vectors {
    use crate::relay::crypto::{
        b64, DeviceKey, Envelope, SessionCrypto, DIR_CLIENT_TO_SERVER, DIR_SERVER_TO_CLIENT,
        DIR_SERVER_TO_REPLY,
    };
    use std::path::Path;

    /// Fixed inputs, so every run derives the same outputs.
    const KEY: [u8; 32] = [0x0b; 32];
    /// The fresh key a new device is handed inside the rotation envelope.
    const FRESH: [u8; 32] = [0x11; 32];
    const SALT: [u8; 16] = [0x5a; 16];
    const SID: [u8; 16] = [0xa5; 16];

    fn fixture_path() -> std::path::PathBuf {
        Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/relay/vectors.json")
    }

    /// The vectors, derived from the fixed inputs.
    fn vectors() -> serde_json::Value {
        let key = DeviceKey::new(KEY);
        let nonce = [0x42_u8; 32];
        let session: SessionCrypto = key.session(&SALT, SID);
        let envelope = |direction: u8, seq: u64, plaintext: &str| {
            let sealed = session.seal(direction, seq, plaintext.as_bytes()).unwrap();
            serde_json::json!({ "seq": seq, "plaintext": plaintext, "envelope": sealed })
        };
        serde_json::json!({
            "note": "Derived by src/relay/mod.rs; regenerate with ORBIX_RELAY_EMIT_VECTORS=<path> cargo test --bin orbix relay_vectors_emit. The browser section is what WebCrypto sealed: RELAY_UPDATE_VECTORS=1 bun test src/relay/web.",
            "hkdf_info": "orbix relay session v1",
            "aad_prefix": "orbix-relay/v1",
            "pairing": {
                "key": b64(&KEY),
                "nonce": b64(&nonce),
                "token": key.pairing_token(),
                "proof": key.proof(&nonce),
            },
            "session": {
                "salt": b64(&SALT),
                "sid": b64(&SID),
                "client_to_server": [
                    envelope(DIR_CLIENT_TO_SERVER, 1, "{\"type\":\"command\",\"id\":\"c1\",\"machine\":\"m1\",\"action\":{\"type\":\"approvals.answer\",\"target\":\"w1:p1\",\"answer\":\"yes\"}}"),
                    envelope(DIR_CLIENT_TO_SERVER, 2, "{\"type\":\"result\",\"id\":\"c1\",\"ok\":true}"),
                ],
                "server_to_client": [
                    envelope(DIR_SERVER_TO_CLIENT, 1, "{\"type\":\"state\",\"fleet\":{\"machines\":[]}}"),
                    envelope(DIR_SERVER_TO_CLIENT, 2, "{\"type\":\"result\",\"id\":\"c1\",\"machine\":\"m1\",\"ok\":true}"),
                ],
                "server_to_reply": [
                    envelope(DIR_SERVER_TO_REPLY, 1, "{\"type\":\"accepted\",\"id\":\"c1\",\"machine\":\"m1\"}"),
                ],
                "rotation": {
                    "key": b64(&FRESH),
                    "envelope": session.seal(DIR_SERVER_TO_REPLY, 0, &FRESH).unwrap(),
                },
            },
        })
    }

    /// Writes the vectors to the path named by `ORBIX_RELAY_EMIT_VECTORS`.
    /// The fixture itself must stay a committed, reviewed file: this only
    /// regenerates it.
    #[test]
    fn relay_vectors_emit() {
        let Ok(path) = std::env::var("ORBIX_RELAY_EMIT_VECTORS") else {
            return;
        };
        let mut value = vectors();
        // Keep the browser-made section across regenerations: it is the one
        // thing Rust cannot produce.
        let existing = std::fs::read_to_string(&path)
            .ok()
            .and_then(|existing| serde_json::from_str::<serde_json::Value>(&existing).ok());
        if let Some(browser) = existing
            .as_ref()
            .and_then(|existing| existing.get("browser"))
        {
            value["browser"] = browser.clone();
        }
        std::fs::write(
            &path,
            format!("{}\n", serde_json::to_string_pretty(&value).unwrap()),
        )
        .unwrap();
    }

    /// The committed vectors are what this build derives: a change in the
    /// construction, or a stale fixture, fails here.
    #[test]
    fn relay_vectors_match_the_fixture() {
        let fixture: serde_json::Value = serde_json::from_str(
            &std::fs::read_to_string(fixture_path())
                .expect("tests/fixtures/relay/vectors.json is committed"),
        )
        .unwrap();
        let derived = vectors();
        for section in ["pairing", "session"] {
            assert_eq!(
                fixture[section], derived[section],
                "{section} drifted; regenerate the fixture"
            );
        }
        // The rotation envelope carries the raw fresh key, not JSON.
        let rotation = &fixture["session"]["rotation"];
        let envelope: Envelope = serde_json::from_value(rotation["envelope"].clone()).unwrap();
        let session = DeviceKey::new(KEY).session(&SALT, SID);
        let fresh = session.open(DIR_SERVER_TO_REPLY, 0, &envelope).unwrap();
        assert_eq!(b64(&fresh), rotation["key"].as_str().unwrap());
        assert_eq!(fresh, FRESH);
        // What the browser encrypted, Rust opens: the loop closed the other way.
        let browser = &fixture["browser"];
        let key = DeviceKey::from_b64(browser["key"].as_str().unwrap()).unwrap();
        let salt: Vec<u8> = crate::relay::crypto::unb64(browser["salt"].as_str().unwrap()).unwrap();
        let sid: Vec<u8> = crate::relay::crypto::unb64(browser["sid"].as_str().unwrap()).unwrap();
        let mut sid_bytes = [0_u8; 16];
        sid_bytes.copy_from_slice(&sid);
        let session = key.session(&salt, sid_bytes);
        let envelope: Envelope = serde_json::from_value(browser["envelope"].clone()).unwrap();
        let plaintext = session
            .open(
                DIR_CLIENT_TO_SERVER,
                browser["seq"].as_u64().unwrap(),
                &envelope,
            )
            .expect("the browser's envelope opens on the Rust side");
        assert_eq!(
            String::from_utf8_lossy(&plaintext),
            browser["plaintext"].as_str().unwrap()
        );
    }
}
