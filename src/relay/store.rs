//! The relay's files under `<state_dir>/relay/`, each created `0600` inside a
//! `0700` directory: the relay's own id, the devices paired with it (their
//! keys live here and nowhere else on the relay host), the invitations
//! `orbix relay pair` hands out, and — only while `relay serve` runs — the
//! loopback admin endpoint the CLI talks to. Everything is held in memory
//! once open and written through; one relay process owns the directory.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::relay::crypto::{b64, random, DeviceKey, KEY_BYTES};
use crate::security::Clock;

pub(crate) const RELAY_DIR: &str = "relay";
const RELAY_FILE: &str = "relay.json";
const ADMIN_FILE: &str = "admin.json";
const DEVICES_DIR: &str = "devices";
const INVITATIONS_DIR: &str = "invitations";
const ID_BYTES: usize = 9;
/// `base64url(9 bytes)`: the length of every id the relay prints.
const ID_LEN: usize = 12;

/// `phone` or `link`, as the device said when it paired.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum DeviceKind {
    Phone,
    Link,
}

/// A paired phone or machine. The key is the device's credential: whatever
/// proves it can open a session, so the file is the thing to protect.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Device {
    pub id: String,
    key: String,
    pub kind: DeviceKind,
    pub label: String,
    pub created_ms: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_seen_ms: Option<u64>,
}

/// A pairing URL that has not been used yet. It dies at `expires_ms` or at
/// first use, whichever comes first; enrolling replaces its key with a fresh
/// one only the new device holds.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Invitation {
    pub id: String,
    key: String,
    pub created_ms: u64,
    pub expires_ms: u64,
}

impl Device {
    /// The device's key, or `None` for a key no relay of this protocol wrote; a
    /// file that reached the store that way never pairs.
    pub(crate) fn key(&self) -> Option<DeviceKey> {
        DeviceKey::from_b64(&self.key)
    }

    /// Whether the entry is one this relay wrote: a well-formed id and a key.
    fn well_formed(&self) -> bool {
        valid_id(&self.id) && self.key().is_some()
    }
}

impl Invitation {
    pub(crate) fn key(&self) -> Option<DeviceKey> {
        DeviceKey::from_b64(&self.key)
    }

    /// The key as the pairing URL's fragment carries it: the stored text, which
    /// is already the base64url the page reads.
    pub(crate) fn key_b64(&self) -> &str {
        &self.key
    }

    fn well_formed(&self) -> bool {
        valid_id(&self.id) && self.key().is_some()
    }
}

/// What a pairing token names.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Pairing<'a> {
    Invitation(&'a Invitation),
    Device(&'a Device),
}

impl Pairing<'_> {
    /// The key the proof must answer for; `None` only for an entry that should
    /// have been skipped on load.
    pub(crate) fn key(&self) -> Option<DeviceKey> {
        match self {
            Pairing::Invitation(invitation) => invitation.key(),
            Pairing::Device(device) => device.key(),
        }
    }

    /// The device id when the token names one; an invitation has none yet.
    pub(crate) fn device_id(&self) -> Option<&str> {
        match self {
            Pairing::Invitation(_) => None,
            Pairing::Device(device) => Some(&device.id),
        }
    }

    /// The invitation id when the token names one still to be used.
    pub(crate) fn invitation_id(&self) -> Option<&str> {
        match self {
            Pairing::Invitation(invitation) => Some(&invitation.id),
            Pairing::Device(_) => None,
        }
    }
}

/// The loopback endpoint a running relay left for `orbix relay pair`,
/// `status`, and `revoke`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AdminEndpoint {
    pub url: String,
    pub token: String,
}

#[derive(Debug, Default, Serialize)]
struct RelayFile {
    id: String,
}

#[derive(Debug, Default, Deserialize)]
struct RelayFileIn {
    #[serde(default)]
    id: String,
}

pub(crate) struct Store {
    dir: PathBuf,
    clock: Clock,
    relay_id: String,
    devices: BTreeMap<String, Device>,
    invitations: BTreeMap<String, Invitation>,
}

pub(crate) fn relay_dir(state_dir: &Path) -> PathBuf {
    state_dir.join(RELAY_DIR)
}

/// The admin endpoint of the relay serving `state_dir`, when one left one.
pub(crate) fn admin_endpoint(state_dir: &Path) -> Option<AdminEndpoint> {
    read_json(&relay_dir(state_dir).join(ADMIN_FILE))
}

impl Store {
    /// Opens the store under `state_dir/relay`, creating it on demand.
    pub(crate) fn open(state_dir: &Path, clock: Clock) -> io::Result<Self> {
        let dir = relay_dir(state_dir);
        crate::security::create_private_dir(&dir)?;
        crate::security::create_private_dir(&dir.join(DEVICES_DIR))?;
        crate::security::create_private_dir(&dir.join(INVITATIONS_DIR))?;
        let mut relay: RelayFileIn = read_json(&dir.join(RELAY_FILE)).unwrap_or_default();
        if !valid_id(&relay.id) {
            relay.id = new_id()?;
            write_json(
                &dir.join(RELAY_FILE),
                &RelayFile {
                    id: relay.id.clone(),
                },
            )?;
        }
        let store = Self {
            dir,
            clock,
            relay_id: relay.id,
            devices: BTreeMap::new(),
            invitations: BTreeMap::new(),
        };
        store.load()
    }

    fn load(mut self) -> io::Result<Self> {
        for (dir, slot) in [
            (self.dir.join(DEVICES_DIR), 0),
            (self.dir.join(INVITATIONS_DIR), 1),
        ] {
            for entry in fs::read_dir(&dir)? {
                let path = entry?.path();
                if path.extension().is_none_or(|ext| ext != "json") {
                    continue;
                }
                // One truncated or corrupt file must not take the store down with
                // it: every other device still pairs, and the file is named.
                if slot == 0 {
                    match read_json::<Device>(&path) {
                        Some(device) if device.well_formed() => {
                            self.devices.insert(device.id.clone(), device);
                        }
                        _ => {
                            tracing::warn!(path = %path.display(), "skipping an unreadable device file")
                        }
                    }
                } else {
                    match read_json::<Invitation>(&path) {
                        Some(invitation) if invitation.well_formed() => {
                            self.invitations.insert(invitation.id.clone(), invitation);
                        }
                        _ => {
                            tracing::warn!(path = %path.display(), "skipping an unreadable invitation file")
                        }
                    }
                }
            }
        }
        self.prune_expired();
        Ok(self)
    }

    pub(crate) fn relay_id(&self) -> &str {
        &self.relay_id
    }

    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// A fresh invitation valid for `ttl_ms`, or `None` when the fleet is
    /// full: invitations hold a slot until they expire.
    pub(crate) fn create_invitation(
        &mut self,
        ttl_ms: u64,
        max_clients: usize,
    ) -> Option<Invitation> {
        self.prune_expired();
        if self.devices.len() + self.invitations.len() >= max_clients {
            return None;
        }
        let now = self.now_ms();
        let invitation = Invitation {
            id: new_id().ok()?,
            key: b64(&random(KEY_BYTES).ok()?),
            created_ms: now,
            expires_ms: now.saturating_add(ttl_ms),
        };
        write_json(&self.invitation_path(&invitation.id), &invitation).ok()?;
        self.invitations
            .insert(invitation.id.clone(), invitation.clone());
        Some(invitation)
    }

    pub(crate) fn invitations(&self) -> impl Iterator<Item = &Invitation> {
        self.invitations.values()
    }

    /// The invitation or device a pairing token names. Expired invitations
    /// are dropped on the way.
    pub(crate) fn find(&mut self, token: &str) -> Option<Pairing<'_>> {
        self.prune_expired();
        if let Some(invitation) = self
            .invitations
            .values()
            .find(|i| i.key().is_some_and(|key| key.pairing_token() == token))
        {
            return Some(Pairing::Invitation(invitation));
        }
        self.devices
            .values()
            .find(|d| d.key().is_some_and(|key| key.pairing_token() == token))
            .map(Pairing::Device)
    }

    /// Turns a used invitation into a device with a brand-new key: the
    /// invitation's key is dead from here on, so a copied pairing URL
    /// cannot enroll a second device. Returns the device and the key only
    /// that device will hold.
    pub(crate) fn enroll(
        &mut self,
        invitation_id: &str,
        kind: DeviceKind,
        label: &str,
    ) -> io::Result<(Device, DeviceKey)> {
        if self.invitations.remove(invitation_id).is_none() {
            return Err(io::Error::other("the invitation is no longer pending"));
        }
        let _ = fs::remove_file(self.invitation_path(invitation_id));
        let key = DeviceKey::generate()?;
        let device = Device {
            id: new_id()?,
            key: key.to_b64(),
            kind,
            label: label.trim().chars().take(64).collect(),
            created_ms: self.now_ms(),
            last_seen_ms: Some(self.now_ms()),
        };
        write_json(&self.device_path(&device.id), &device)?;
        self.devices.insert(device.id.clone(), device.clone());
        Ok((device, key))
    }

    pub(crate) fn device(&self, id: &str) -> Option<&Device> {
        self.devices.get(id)
    }

    pub(crate) fn devices(&self) -> impl Iterator<Item = &Device> {
        self.devices.values()
    }

    /// Records when a device last proved its key; written at most once a
    /// minute per device so a busy phone does not turn into disk writes.
    pub(crate) fn touch(&mut self, id: &str) {
        let now = self.now_ms();
        let Some(device) = self.devices.get_mut(id) else {
            return;
        };
        let stale = device
            .last_seen_ms
            .is_none_or(|seen| now.saturating_sub(seen) >= 60_000);
        if stale {
            device.last_seen_ms = Some(now);
            let copy = device.clone();
            let _ = write_json(&self.device_path(&copy.id), &copy);
        }
    }

    /// Removes a device and every file of it. `false` when there was none.
    pub(crate) fn revoke(&mut self, id: &str) -> bool {
        let Some(device) = self.devices.remove(id) else {
            return false;
        };
        let _ = fs::remove_file(self.device_path(&device.id));
        true
    }

    /// Removes every device and invitation, so nothing paired can connect.
    pub(crate) fn revoke_all(&mut self) -> usize {
        let removed = self.devices.len();
        for id in self.devices.keys().cloned().collect::<Vec<_>>() {
            self.revoke(&id);
        }
        for id in self.invitations.keys().cloned().collect::<Vec<_>>() {
            let _ = fs::remove_file(self.invitation_path(&id));
        }
        self.invitations.clear();
        removed
    }

    pub(crate) fn write_admin(&self, endpoint: &AdminEndpoint) -> io::Result<()> {
        write_json(&self.dir.join(ADMIN_FILE), endpoint)
    }

    pub(crate) fn clear_admin(&self) {
        let _ = fs::remove_file(self.dir.join(ADMIN_FILE));
    }

    fn prune_expired(&mut self) {
        let now = self.now_ms();
        let expired: Vec<String> = self
            .invitations
            .values()
            .filter(|invitation| now >= invitation.expires_ms)
            .map(|invitation| invitation.id.clone())
            .collect();
        for id in expired {
            let _ = fs::remove_file(self.invitation_path(&id));
            self.invitations.remove(&id);
        }
    }

    fn device_path(&self, id: &str) -> PathBuf {
        self.dir.join(DEVICES_DIR).join(format!("{id}.json"))
    }

    fn invitation_path(&self, id: &str) -> PathBuf {
        self.dir.join(INVITATIONS_DIR).join(format!("{id}.json"))
    }
}

/// Twelve base64url characters: what `orbix relay status` prints for a relay,
/// a device, or an invitation.
fn new_id() -> io::Result<String> {
    random(ID_BYTES).map(|bytes| b64(&bytes))
}

/// A stored id is one this relay wrote: twelve base64url characters and
/// nothing else, so a name cannot carry a path separator into a file name.
fn valid_id(id: &str) -> bool {
    id.len() == ID_LEN
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    serde_json::from_slice(&fs::read(path).ok()?).ok()
}

fn write_json<T: Serialize>(path: &Path, value: &T) -> io::Result<()> {
    let mut json = serde_json::to_vec(value)?;
    json.push(b'\n');
    crate::security::write_private_file(path, &json)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::relay::test_support::TempDir;

    /// A pinned clock beside a store opened with it.
    struct Rig {
        _dir: TempDir,
        dir: PathBuf,
        store: Store,
        clock: Clock,
    }

    fn open() -> Rig {
        let dir = TempDir::new("store");
        let clock = Clock::pinned(1_000);
        let store = Store::open(dir.path(), clock.clone()).unwrap();
        Rig {
            dir: dir.path().to_path_buf(),
            store,
            clock,
            _dir: dir,
        }
    }

    #[test]
    fn a_fresh_store_makes_its_own_id_and_keeps_it() {
        let mut rig = open();
        assert_eq!(
            rig.store.relay_id().len(),
            12,
            "base64url of 9 random bytes"
        );
        assert!(rig.dir.join(RELAY_DIR).join(RELAY_FILE).exists());
        rig.store.create_invitation(60_000, 8).unwrap();
        let again = Store::open(&rig.dir, Clock::pinned(1_000)).unwrap();
        assert_eq!(again.relay_id(), rig.store.relay_id());
        assert_eq!(again.invitations().count(), 1);
    }

    #[cfg(unix)]
    #[test]
    fn files_are_private() {
        use std::os::unix::fs::PermissionsExt;
        let mut rig = open();
        let invitation = rig.store.create_invitation(60_000, 8).unwrap();
        let (device, _) = rig
            .store
            .enroll(&invitation.id, DeviceKind::Phone, "phone")
            .unwrap();
        let relay = rig.dir.join(RELAY_DIR);
        for path in [
            relay.clone(),
            relay.join(DEVICES_DIR),
            relay.join(INVITATIONS_DIR),
            relay.join(RELAY_FILE),
            relay.join(DEVICES_DIR).join(format!("{}.json", device.id)),
        ] {
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert!(mode & 0o077 == 0, "{} is {mode:o}", path.display());
        }
    }

    #[test]
    fn an_invitation_expires_and_holds_a_slot_until_then() {
        // `_dir` stays bound so the directory outlives the store.
        let Rig {
            _dir,
            store,
            clock,
            dir: _,
        } = open();
        let mut store = store;
        let invitation = store.create_invitation(600_000, 1).unwrap();
        assert_eq!(invitation.created_ms, 1_000);
        assert_eq!(invitation.expires_ms, 601_000);
        assert!(
            store.create_invitation(600_000, 1).is_none(),
            "the slot is held"
        );
        let token = invitation.key().unwrap().pairing_token();
        assert!(matches!(store.find(&token), Some(Pairing::Invitation(_))));
        // One millisecond before expiry it still pairs.
        clock.set(600_999);
        assert!(store.find(&token).is_some());
        clock.set(601_000);
        assert!(store.find(&token).is_none(), "expired at the ttl");
        assert_eq!(store.invitations().count(), 0);
        // The slot is free again.
        assert!(store.create_invitation(600_000, 1).is_some());
        assert_eq!(store.invitations().count(), 1);
    }

    #[test]
    fn enrolling_burns_the_invitation_and_rotates_the_key() {
        let Rig {
            _dir,
            store,
            clock: _,
            dir: _,
        } = open();
        let mut store = store;
        let invitation = store.create_invitation(600_000, 8).unwrap();
        let old_token = invitation.key().unwrap().pairing_token();
        let (device, fresh) = store
            .enroll(&invitation.id, DeviceKind::Link, "  laptop \n")
            .unwrap();
        assert_eq!(device.label, "laptop");
        assert_eq!(device.kind, DeviceKind::Link);
        assert_ne!(device.key, invitation.key);
        assert_eq!(device.key, fresh.to_b64());
        assert!(store.find(&old_token).is_none(), "the pairing url is dead");
        assert!(matches!(
            store.find(&fresh.pairing_token()),
            Some(Pairing::Device(_))
        ));
        assert!(store
            .enroll(&invitation.id, DeviceKind::Phone, "x")
            .is_err());
        assert_eq!(store.invitations().count(), 0);
    }

    #[test]
    fn revoking_removes_the_device_and_its_file() {
        let Rig {
            _dir,
            dir,
            store,
            clock: _,
        } = open();
        let mut store = store;
        let invitation = store.create_invitation(600_000, 8).unwrap();
        let (device, key) = store
            .enroll(&invitation.id, DeviceKind::Phone, "phone")
            .unwrap();
        let path = dir
            .join(RELAY_DIR)
            .join(DEVICES_DIR)
            .join(format!("{}.json", device.id));
        assert!(path.exists());
        assert!(store.revoke(&device.id));
        assert!(!store.revoke(&device.id));
        assert!(!path.exists());
        assert!(store.find(&key.pairing_token()).is_none());
        let invitation = store.create_invitation(600_000, 8).unwrap();
        let (device, _) = store
            .enroll(&invitation.id, DeviceKind::Link, "laptop")
            .unwrap();
        let pending = store.create_invitation(600_000, 8).unwrap();
        assert_eq!(store.revoke_all(), 1);
        assert!(store.device(&device.id).is_none());
        assert_eq!(store.invitations().count(), 0);
        assert!(!dir
            .join(RELAY_DIR)
            .join(INVITATIONS_DIR)
            .join(format!("{}.json", pending.id))
            .exists());
    }

    /// A device file that is truncated or corrupt must not take the store down:
    /// it is skipped, and every other device still pairs.
    #[test]
    fn an_unreadable_device_file_is_skipped_and_the_rest_still_pair() {
        let Rig {
            _dir,
            dir,
            store,
            clock: _,
        } = open();
        let mut store = store;
        let invitation = store.create_invitation(600_000, 8).unwrap();
        let (device, key) = store
            .enroll(&invitation.id, DeviceKind::Phone, "phone")
            .unwrap();
        let devices = dir.join(RELAY_DIR).join(DEVICES_DIR);
        let invitation = store.create_invitation(600_000, 8).unwrap();
        let (other, other_key) = store
            .enroll(&invitation.id, DeviceKind::Link, "laptop")
            .unwrap();
        // A crash mid-write, or a bad edit: a truncated device, a file that is
        // not JSON at all, and one whose key is not a key.
        fs::write(
            devices.join("truncated.json"),
            "{\"id\":\"abc\",\"key\":\"A",
        )
        .unwrap();
        fs::write(devices.join("garbage.json"), b"\0\0not json").unwrap();
        fs::write(
            devices.join("badkey.json"),
            serde_json::to_vec(&Device {
                id: "badkey012345".into(),
                key: "not base64url".into(),
                kind: DeviceKind::Link,
                label: "x".into(),
                created_ms: 1,
                last_seen_ms: None,
            })
            .unwrap(),
        )
        .unwrap();

        let reopened = Store::open(&dir, Clock::pinned(2_000)).unwrap();
        let mut ids: Vec<String> = reopened.devices().map(|device| device.id.clone()).collect();
        ids.sort();
        let mut expected = vec![device.id.clone(), other.id.clone()];
        expected.sort();
        assert_eq!(ids, expected, "only the two well-formed devices");
        let mut reopened = reopened;
        assert!(matches!(
            reopened.find(&key.pairing_token()),
            Some(Pairing::Device(_))
        ));
        assert!(matches!(
            reopened.find(&other_key.pairing_token()),
            Some(Pairing::Device(_))
        ));
        assert!(reopened.find("not-a-token").is_none());
        // The junk files stay where they are for the person to look at.
        assert!(devices.join("garbage.json").exists());
    }

    #[test]
    fn last_seen_is_written_once_a_minute() {
        let Rig {
            _dir,
            dir,
            store,
            clock,
        } = open();
        let mut store = store;
        let invitation = store.create_invitation(600_000, 8).unwrap();
        let (device, _) = store
            .enroll(&invitation.id, DeviceKind::Phone, "phone")
            .unwrap();
        let path = dir
            .join(RELAY_DIR)
            .join(DEVICES_DIR)
            .join(format!("{}.json", device.id));
        let written = fs::metadata(&path).unwrap().modified().unwrap();
        clock.set(30_000);
        store.touch(&device.id);
        assert_eq!(
            fs::metadata(&path).unwrap().modified().unwrap(),
            written,
            "not yet a minute"
        );
        clock.set(62_000);
        store.touch(&device.id);
        assert_eq!(store.device(&device.id).unwrap().last_seen_ms, Some(62_000));
        assert_eq!(
            read_json::<Device>(&path).unwrap().last_seen_ms,
            Some(62_000)
        );
    }
}
