//! Orbix-created worktrees, recorded in `<state_dir>/worktrees.json`.
//!
//! Only checkouts Orbix created through `worktree create` (directly or for an
//! `orchestrate run` worker) or a night run have a record. A checkout made with
//! `git worktree add` and opened later has none: it reports `managed_by = "user"`,
//! is never counted toward `worktrees.max_per_repo`, and is never pruned.

use std::fs::OpenOptions;
use std::io;
use std::path::{Path, PathBuf};

use tracing::warn;

use crate::api::schema::ManagedBy;

pub fn default_path() -> PathBuf {
    crate::config::state_dir().join("worktrees.json")
}

fn lock_path(path: &Path) -> PathBuf {
    let file_name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "worktrees.json".to_string());
    path.with_file_name(format!(".{file_name}.lock"))
}

/// What Orbix remembers about a worktree it created. Times are milliseconds since the epoch.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct WorktreeRecord {
    /// Checkout path, canonicalized when the record was written.
    pub path: String,
    pub repo_key: String,
    pub repo_root: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    /// Commit the branch started from.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub base: Option<String>,
    pub created_at: u64,
    #[serde(default)]
    pub last_used_at: u64,
    #[serde(default)]
    pub managed_by: ManagedBy,
}

/// Reads the registry, applies `mutation`, and writes it back sorted by path.
pub fn update<T>(
    path: &Path,
    mutation: impl FnOnce(&mut Vec<WorktreeRecord>) -> T,
) -> io::Result<T> {
    let lock_path = lock_path(path);
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    lock.lock()?;
    let mut records = load_from_path_strict(path)?;
    let result = mutation(&mut records);
    records.sort_by(|left, right| left.path.cmp(&right.path));
    records.dedup_by(|left, right| left.path == right.path);
    let temporary = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&temporary);
    let mut file = crate::platform::create_private_state_file(&temporary)?;
    use std::io::Write as _;
    file.write_all(
        serde_json::to_string_pretty(&Registry {
            worktrees: &records,
        })?
        .as_bytes(),
    )?;
    file.sync_all()?;
    drop(file);
    if let Err(err) = crate::platform::replace_file(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    Ok(result)
}

/// Records (or replaces the record of) a checkout Orbix created.
pub fn record(path: &Path, record: WorktreeRecord) -> io::Result<()> {
    update(path, |records| {
        records.retain(|existing| existing.path != record.path);
        records.push(record);
    })
}

/// Notes that a managed checkout was used (opened, created, or listed as open).
pub fn touch(path: &Path, checkout: &str, at_ms: u64) -> io::Result<()> {
    update(path, |records| {
        if let Some(record) = records.iter_mut().find(|record| record.path == checkout) {
            record.last_used_at = at_ms;
        }
    })
}

/// Drops the record of a checkout that no longer exists.
pub fn forget(path: &Path, checkout: &str) -> io::Result<()> {
    update(path, |records| {
        records.retain(|existing| existing.path != checkout)
    })
}

/// Every record, or none when the file is missing or unreadable.
pub fn load(path: &Path) -> Vec<WorktreeRecord> {
    load_from_path_strict(path).unwrap_or_else(|err| {
        warn!(path = %path.display(), %err, "failed to read worktree registry");
        Vec::new()
    })
}

fn load_from_path_strict(path: &Path) -> io::Result<Vec<WorktreeRecord>> {
    let content = match std::fs::read_to_string(path) {
        Ok(content) => content,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let registry: RegistryOwned = serde_json::from_str(&content)
        .map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))?;
    Ok(registry.worktrees)
}

#[derive(serde::Serialize)]
struct Registry<'a> {
    worktrees: &'a [WorktreeRecord],
}

#[derive(serde::Deserialize)]
struct RegistryOwned {
    #[serde(default)]
    worktrees: Vec<WorktreeRecord>,
}

/// The name of the base branch a checkout's branch should be merged into for pruning: the
/// head of the parent checkout Orbix created it from.
pub(crate) fn now_ms() -> u64 {
    unix_ms(std::time::SystemTime::now()).unwrap_or(0)
}

pub(crate) fn unix_ms(time: std::time::SystemTime) -> Option<u64> {
    time.duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|since| u64::try_from(since.as_millis()).ok())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample(path: &str, created_at: u64) -> WorktreeRecord {
        WorktreeRecord {
            path: path.into(),
            repo_key: "/repo/.git".into(),
            repo_root: "/repo".into(),
            branch: Some("worktree/a".into()),
            base: Some("abc123".into()),
            created_at,
            last_used_at: created_at,
            managed_by: ManagedBy::Orchestrate,
        }
    }

    #[test]
    fn registry_round_trips_replaces_and_touches_records_by_path() {
        let base =
            std::env::temp_dir().join(format!("orbix-worktree-registry-{}", std::process::id()));
        let path = base.join("config").join("worktrees.json");
        assert!(load(&path).is_empty());
        record(Path::new(&path), sample("/w/b", 2)).unwrap();
        record(Path::new(&path), sample("/w/a", 1)).unwrap();
        record(Path::new(&path), sample("/w/b", 3)).unwrap();
        touch(Path::new(&path), "/w/a", 9).unwrap();
        let loaded = load(&path);
        assert_eq!(
            loaded
                .iter()
                .map(|entry| (entry.path.as_str(), entry.created_at, entry.last_used_at))
                .collect::<Vec<_>>(),
            [("/w/a", 1, 9), ("/w/b", 3, 3)],
            "sorted by path, a re-record replaces the old entry, touch updates use time"
        );
        assert_eq!(loaded[0].managed_by, ManagedBy::Orchestrate);
        let json: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(json["worktrees"][0]["managed_by"], "orchestrate");
        std::fs::write(
            &path,
            "{\"worktrees\": [{\"path\": \"/legacy\", \"repo_key\": \"/repo/.git\", \"repo_root\": \"/repo\", \"created_at\": 9}]}",
        )
        .unwrap();
        assert_eq!(
            load(&path),
            vec![WorktreeRecord {
                path: "/legacy".into(),
                repo_key: "/repo/.git".into(),
                repo_root: "/repo".into(),
                branch: None,
                base: None,
                created_at: 9,
                last_used_at: 0,
                managed_by: ManagedBy::User
            }],
            "records without managed_by, branch, base, or last_used_at are user-managed"
        );
        forget(Path::new(&path), "/legacy").unwrap();
        assert!(load(&path).is_empty());
        std::fs::write(&path, "not json").unwrap();
        assert!(load(&path).is_empty(), "a corrupt registry reads as empty");
        let _ = std::fs::remove_dir_all(&base);
    }

    #[cfg(unix)]
    #[test]
    fn registry_file_is_private() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!(
            "orbix-worktree-registry-mode-{}",
            std::process::id()
        ));
        let path = base.join("worktrees.json");
        record(Path::new(&path), sample("/w/a", 1)).unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o600);
        let _ = std::fs::remove_dir_all(&base);
    }
}
