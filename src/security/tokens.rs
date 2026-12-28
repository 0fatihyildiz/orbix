//! Scoped api tokens. A token is `orbix_<id>_<secret>`: a short public id and
//! 32 random bytes in base64url, printed once by `orbix token create` and never
//! stored. The store keeps `sha256(secret)` per token in
//! `<state_dir>/tokens.json` (`0600`) with the token's grants, scope, and
//! lifetime; a presented token is authenticated by id and a constant-time
//! comparison of its digest, then checked for expiry and revocation against the
//! injected clock. Tokens are the one credential a script can hold without the
//! user's socket: they carry a grant set and may be pinned to one workspace or
//! team, and they are revoked by id.

use std::path::PathBuf;
use std::sync::{Arc, RwLock};

use base64::Engine as _;
use serde::{Deserialize, Serialize};

use crate::redact::sha256_hex;
use crate::security::grants::Grants;
use crate::security::Clock;

const TOKEN_PREFIX: &str = "orbix_";
const ID_BYTES: usize = 6;
const SECRET_BYTES: usize = 32;

/// The environment variable a client sends its token in.
pub(crate) const TOKEN_ENV_VAR: &str = "ORBIX_TOKEN";

/// The message a client gets when it runs inside a pane with a token in its
/// environment; a pane-context process must identify by its pane alone.
pub(crate) const TOKEN_IN_PANE_CONTEXT_MESSAGE: &str = "ORBIX_TOKEN is set in a process that runs inside an Orbix pane; a pane identifies by ORBIX_PANE_ID alone, so unset the token or run from outside the pane";

/// Removes an api token the server itself inherited from a pane's child
/// environment. A pane never carries a token: whatever runs in it is held to
/// the pane's grants, so a lead cannot hand a wider token to a worker by
/// exporting one where the server starts.
pub(crate) fn strip_inherited_token(cmd: &mut portable_pty::CommandBuilder) {
    cmd.env_remove(TOKEN_ENV_VAR);
}

/// What a request presenting a token may do.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct AuthToken {
    pub id: String,
    pub grants: Grants,
    pub workspace_id: Option<String>,
    pub team: Option<String>,
}

/// A token as listed; never the secret or its digest.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct TokenInfo {
    pub id: String,
    pub name: Option<String>,
    pub grants: Grants,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub workspace_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub team: Option<String>,
    /// Unix milliseconds.
    pub created_at: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub revoked_at: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TokenRecord {
    #[serde(flatten)]
    info: TokenInfo,
    secret_hash: String,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct TokenFile {
    #[serde(default)]
    tokens: Vec<TokenRecord>,
}

#[derive(Debug)]
pub(crate) struct TokenRecordDraft {
    pub name: Option<String>,
    pub grants: Grants,
    pub workspace_id: Option<String>,
    pub team: Option<String>,
    pub ttl_ms: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenError {
    Unknown,
    Expired,
    Revoked,
    NotFound,
    Unavailable,
}

impl TokenError {
    pub(crate) fn code(self) -> &'static str {
        match self {
            TokenError::Unknown | TokenError::Expired | TokenError::Revoked => "invalid_token",
            TokenError::NotFound => "token_not_found",
            TokenError::Unavailable => "tokens_unavailable",
        }
    }

    pub(crate) fn message(self) -> String {
        match self {
            TokenError::Unknown => "unknown token".into(),
            TokenError::Expired => "token expired".into(),
            TokenError::Revoked => "token revoked".into(),
            TokenError::NotFound => "token not found".into(),
            TokenError::Unavailable => "token store unavailable".into(),
        }
    }
}

/// The tokens of one server. `Clone` shares the store.
#[derive(Clone)]
pub(crate) struct TokenStore {
    path: Option<PathBuf>,
    clock: Clock,
    state: Arc<RwLock<Vec<TokenRecord>>>,
    loaded: Arc<std::sync::atomic::AtomicBool>,
}

impl TokenStore {
    /// In memory only; nothing persists.
    pub(crate) fn disabled() -> Self {
        Self {
            path: None,
            clock: Clock::new(),
            state: Arc::default(),
            loaded: Arc::new(true.into()),
        }
    }

    /// Tokens live in `path`; the file is read on first use and rewritten
    /// atomically after every change.
    pub(crate) fn open(path: PathBuf, clock: Clock) -> Self {
        Self {
            path: Some(path),
            clock,
            state: Arc::default(),
            loaded: Arc::new(false.into()),
        }
    }

    pub(crate) fn create(
        &self,
        draft: TokenRecordDraft,
    ) -> Result<(TokenInfo, String), TokenError> {
        self.load()?;
        let mut id_bytes = [0u8; ID_BYTES];
        let mut secret_bytes = [0u8; SECRET_BYTES];
        getrandom::fill(&mut id_bytes).map_err(|_| TokenError::Unavailable)?;
        getrandom::fill(&mut secret_bytes).map_err(|_| TokenError::Unavailable)?;
        let id = format!("t{}", hex(&id_bytes));
        let secret = base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(secret_bytes);
        let token = format!("{TOKEN_PREFIX}{id}_{secret}");
        let now = self.clock.now_ms();
        let info = TokenInfo {
            id: id.clone(),
            name: draft.name,
            grants: draft.grants,
            workspace_id: draft.workspace_id,
            team: draft.team,
            created_at: now,
            expires_at: draft
                .ttl_ms
                .filter(|ttl| *ttl > 0)
                .map(|ttl| now.saturating_add(ttl)),
            revoked_at: None,
        };
        let record = TokenRecord {
            info: info.clone(),
            secret_hash: sha256_hex(secret.as_bytes()),
        };
        self.write(|state| state.push(record))?;
        Ok((info, token))
    }

    pub(crate) fn list(&self) -> Result<Vec<TokenInfo>, TokenError> {
        self.load()?;
        Ok(self
            .lock_read()
            .iter()
            .map(|record| record.info.clone())
            .collect())
    }

    pub(crate) fn revoke(&self, id: &str) -> Result<TokenInfo, TokenError> {
        self.load()?;
        let now = self.clock.now_ms();
        let mut revoked = None;
        self.write(|state| {
            if let Some(record) = state.iter_mut().find(|record| record.info.id == id) {
                if record.info.revoked_at.is_none() {
                    record.info.revoked_at = Some(now);
                }
                revoked = Some(record.info.clone());
            }
        })?;
        revoked.ok_or(TokenError::NotFound)
    }

    /// The token a request presented, if it is known, current, and not revoked.
    pub(crate) fn authenticate(
        &self,
        token: &str,
    ) -> Result<AuthToken, (TokenError, Option<String>)> {
        let (id, secret) = split_token(token).ok_or((TokenError::Unknown, None))?;
        self.load().map_err(|error| (error, Some(id.to_owned())))?;
        let state = self.lock_read();
        let record = state
            .iter()
            .find(|record| record.info.id == id)
            .ok_or((TokenError::Unknown, Some(id.to_owned())))?;
        let presented = sha256_hex(secret.as_bytes());
        if !constant_time_eq(presented.as_bytes(), record.secret_hash.as_bytes()) {
            return Err((TokenError::Unknown, Some(id.to_owned())));
        }
        let info = &record.info;
        if info.revoked_at.is_some() {
            return Err((TokenError::Revoked, Some(id.to_owned())));
        }
        if info
            .expires_at
            .is_some_and(|expires| expires <= self.clock.now_ms())
        {
            return Err((TokenError::Expired, Some(id.to_owned())));
        }
        Ok(AuthToken {
            id: id.to_string(),
            grants: info.grants.clone(),
            workspace_id: info.workspace_id.clone(),
            team: info.team.clone(),
        })
    }

    fn load(&self) -> Result<(), TokenError> {
        if self.loaded.load(std::sync::atomic::Ordering::Acquire) {
            return Ok(());
        }
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        let file = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                tracing::error!(path = %path.display(), %err, "token store unreadable; tokens are refused until it is readable");
                return Err(TokenError::Unavailable);
            }
        };
        let parsed: TokenFile = if file.is_empty() {
            TokenFile::default()
        } else {
            match serde_json::from_slice(&file) {
                Ok(parsed) => parsed,
                Err(err) => {
                    tracing::error!(path = %path.display(), %err, "token store is not valid JSON; tokens are refused until it is fixed");
                    return Err(TokenError::Unavailable);
                }
            }
        };
        *self.lock_write() = parsed.tokens;
        self.loaded
            .store(true, std::sync::atomic::Ordering::Release);
        Ok(())
    }

    fn write(&self, update: impl FnOnce(&mut Vec<TokenRecord>)) -> Result<(), TokenError> {
        self.load()?;
        update(&mut self.lock_write());
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            crate::security::create_private_dir(parent).map_err(|_| TokenError::Unavailable)?;
        }
        let temporary = path.with_extension("json.tmp");
        let encoded = serde_json::to_vec(&TokenFile {
            tokens: self.lock_read().clone(),
        })
        .map_err(|_| TokenError::Unavailable)?;
        let result = crate::security::write_private_file(&temporary, &encoded)
            .and_then(|()| std::fs::rename(&temporary, path));
        if let Err(err) = result {
            tracing::error!(path = %path.display(), %err, "token store write failed; the change is not durable");
            return Err(TokenError::Unavailable);
        }
        Ok(())
    }

    fn lock_read(&self) -> std::sync::RwLockReadGuard<'_, Vec<TokenRecord>> {
        self.state
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_write(&self) -> std::sync::RwLockWriteGuard<'_, Vec<TokenRecord>> {
        self.state
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// `orbix_<id>_<secret>` → (`id`, `secret`).
fn split_token(token: &str) -> Option<(&str, &str)> {
    let rest = token.strip_prefix(TOKEN_PREFIX)?;
    let (id, secret) = rest.split_once('_')?;
    (!id.is_empty() && !secret.is_empty()).then_some((id, secret))
}

/// Compares two equal-length byte strings without leaking where they differ.
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

/// Parses `30s`, `10m`, `24h`, `7d`, or a bare number of milliseconds.
pub(crate) fn parse_ttl(raw: &str) -> Result<u64, String> {
    let raw = raw.trim();
    let (digits, unit) = raw.split_at(
        raw.find(|c: char| c.is_ascii_alphabetic())
            .unwrap_or(raw.len()),
    );
    let value: u64 = digits
        .parse()
        .map_err(|_| format!("invalid --ttl {raw}; use 30s, 10m, 24h, 7d, or milliseconds"))?;
    let multiplier = match unit {
        "" | "ms" => 1,
        "s" => 1_000,
        "m" => 60_000,
        "h" => 3_600_000,
        "d" => 86_400_000,
        _ => {
            return Err(format!(
                "invalid --ttl {raw}; use 30s, 10m, 24h, 7d, or milliseconds"
            ))
        }
    };
    value
        .checked_mul(multiplier)
        .ok_or_else(|| format!("invalid --ttl {raw}; out of range"))
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_pane_child_never_inherits_the_servers_token() {
        let mut cmd = portable_pty::CommandBuilder::new("sh");
        cmd.env(super::TOKEN_ENV_VAR, "orbix_inherited_secret");
        strip_inherited_token(&mut cmd);
        assert_eq!(cmd.get_env(super::TOKEN_ENV_VAR), None);
    }

    use super::*;
    use crate::security::grants::Grant;

    fn store(name: &str) -> (TokenStore, PathBuf, Clock) {
        let dir = std::env::temp_dir().join(format!("orbix-tokens-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let clock = Clock::pinned(1_000);
        let path = dir.join("tokens.json");
        (TokenStore::open(path.clone(), clock.clone()), path, clock)
    }

    fn draft(ttl_ms: Option<u64>) -> TokenRecordDraft {
        TokenRecordDraft {
            name: Some("ci".into()),
            grants: Grants::from_iter([Grant::Read, Grant::Write]),
            workspace_id: Some("w1".into()),
            team: None,
            ttl_ms,
        }
    }

    #[test]
    fn a_token_authenticates_by_secret_and_never_persists_it() {
        let (store, path, _clock) = store("create");
        let (info, token) = store.create(draft(Some(60_000))).unwrap();
        assert!(token.starts_with("orbix_t"));
        // The secret is base64url, which contains `_` itself, so only the first
        // `_` after the prefix separates the id from it.
        let (id, secret) = token
            .strip_prefix("orbix_")
            .unwrap()
            .split_once('_')
            .unwrap();
        assert_eq!(id, info.id);
        assert_eq!(secret.len(), 43);
        assert_eq!(info.expires_at, Some(61_000));
        let auth = store.authenticate(&token).unwrap();
        assert_eq!(auth.id, info.id);
        assert_eq!(auth.grants, info.grants);
        assert_eq!(auth.workspace_id.as_deref(), Some("w1"));
        let on_disk = std::fs::read_to_string(&path).unwrap();
        assert!(!on_disk.contains(secret), "the secret is persisted");
        assert!(on_disk.contains(&sha256_hex(secret.as_bytes())));
        assert!(!on_disk.contains(&token));
        assert_eq!(store.list().unwrap(), vec![info]);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn expiry_and_revocation_refuse_a_token() {
        let (store, path, clock) = store("expiry");
        let (info, token) = store.create(draft(Some(1_000))).unwrap();
        assert!(store.authenticate(&token).is_ok());
        clock.set(2_000);
        assert_eq!(
            store.authenticate(&token).unwrap_err().0,
            TokenError::Expired
        );
        clock.set(1_500);
        assert!(store.authenticate(&token).is_ok());
        let revoked = store.revoke(&info.id).unwrap();
        assert_eq!(revoked.revoked_at, Some(1_500));
        assert_eq!(
            store.authenticate(&token).unwrap_err().0,
            TokenError::Revoked
        );
        assert_eq!(store.revoke("tmissing").unwrap_err(), TokenError::NotFound);
        let wrong = format!("orbix_{}_{}", info.id, "A".repeat(43));
        assert_eq!(
            store.authenticate(&wrong).unwrap_err().0,
            TokenError::Unknown
        );
        assert_eq!(
            store.authenticate("orbix_nope_x").unwrap_err().0,
            TokenError::Unknown
        );
        assert_eq!(
            store.authenticate("garbage").unwrap_err().0,
            TokenError::Unknown
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn tokens_reload_from_disk_and_a_broken_file_refuses_every_token() {
        let (store, path, clock) = store("reload");
        let (info, token) = store.create(draft(None)).unwrap();
        assert!(info.expires_at.is_none());
        drop(store);
        let reopened = TokenStore::open(path.clone(), clock.clone());
        assert!(reopened.authenticate(&token).is_ok());
        std::fs::write(&path, "{not json").unwrap();
        let broken = TokenStore::open(path.clone(), clock.clone());
        assert_eq!(
            broken.authenticate(&token).unwrap_err().0,
            TokenError::Unavailable
        );
        assert!(broken.create(draft(None)).is_err());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[cfg(unix)]
    #[test]
    fn the_token_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let (store, path, _clock) = store("private");
        store.create(draft(None)).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        assert!(!path.with_extension("json.tmp").exists());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn ttl_syntax() {
        assert_eq!(parse_ttl("30s").unwrap(), 30_000);
        assert_eq!(parse_ttl("10m").unwrap(), 600_000);
        assert_eq!(parse_ttl("24h").unwrap(), 86_400_000);
        assert_eq!(parse_ttl("7d").unwrap(), 604_800_000);
        assert_eq!(parse_ttl("500").unwrap(), 500);
        assert!(parse_ttl("forever").is_err());
        assert!(parse_ttl("99999999999999999999d").is_err());
        assert!(parse_ttl("5w").is_err());
        assert!(constant_time_eq(b"abc", b"abc"));
        assert!(!constant_time_eq(b"abc", b"abd"));
        assert!(!constant_time_eq(b"abc", b"ab"));
    }
}
