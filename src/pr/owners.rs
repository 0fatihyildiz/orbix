//! `<state_dir>/pr/owners.json`: which agent owns a branch, one table per
//! repository. The repository is keyed by its git common directory, the way
//! the task lists are, so every worktree of a repository shares one table.
//! The file is read, mutated, and replaced whole under a lock file; a
//! missing or unreadable file answers "nobody" and is reported, never fatal to
//! a read.

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Branches a repository may have assignments for; the cap keeps a runaway
/// script from growing the file without bound.
const MAX_BRANCHES_PER_REPOSITORY: usize = 1024;

type Branches = BTreeMap<String, String>;

#[derive(serde::Serialize, serde::Deserialize)]
struct Registry {
    version: u32,
    #[serde(default)]
    repositories: BTreeMap<String, Branches>,
}

impl Default for Registry {
    fn default() -> Self {
        Self {
            version: 1,
            repositories: BTreeMap::new(),
        }
    }
}

/// The assignments of every repository, in one file.
pub(crate) struct Owners {
    path: PathBuf,
}

impl Owners {
    /// The store under `state_dir`, created on the first assignment.
    pub(crate) fn open(state_dir: &Path) -> Self {
        Self {
            path: state_dir.join("pr").join("owners.json"),
        }
    }

    fn lock_path(&self) -> PathBuf {
        self.path.with_file_name(".owners.json.lock")
    }

    fn load(&self) -> io::Result<Registry> {
        let text = match std::fs::read_to_string(&self.path) {
            Ok(text) => text,
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Registry::default()),
            Err(err) => return Err(err),
        };
        serde_json::from_str(&text).map_err(|err| io::Error::new(io::ErrorKind::InvalidData, err))
    }

    /// The agent assigned to `branch` of the repository keyed `repo`, if any.
    /// A file that cannot be read answers `None` and is logged.
    pub(crate) fn assigned(&self, repo: &str, branch: &str) -> Option<String> {
        let registry = match self.load() {
            Ok(registry) => registry,
            Err(err) => {
                tracing::warn!(path = %self.path.display(), %err, "pr owner assignments unreadable");
                return None;
            }
        };
        registry
            .repositories
            .get(repo)
            .and_then(|branches| branches.get(branch))
            .cloned()
    }

    /// Records that `agent` owns `branch` of the repository keyed `repo`,
    /// replacing any earlier assignment for that branch.
    pub(crate) fn assign(&self, repo: &str, branch: &str, agent: &str) -> io::Result<()> {
        let lock_path = self.lock_path();
        if let Some(parent) = lock_path.parent() {
            crate::security::create_private_dir(parent)?;
        }
        let lock = OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .open(&lock_path)?;
        lock.lock()?;
        let mut registry = self.load()?;
        let branches = registry.repositories.entry(repo.to_owned()).or_default();
        if !branches.contains_key(branch) && branches.len() >= MAX_BRANCHES_PER_REPOSITORY {
            return Err(io::Error::other(format!(
                "this repository already has {MAX_BRANCHES_PER_REPOSITORY} branch assignments"
            )));
        }
        branches.insert(branch.to_owned(), agent.to_owned());
        let temporary = self.path.with_extension("json.tmp");
        let _ = std::fs::remove_file(&temporary);
        let mut file = crate::platform::create_private_state_file(&temporary)?;
        file.write_all(serde_json::to_string_pretty(&registry)?.as_bytes())?;
        file.sync_all()?;
        drop(file);
        if let Err(err) = crate::platform::replace_file(&temporary, &self.path) {
            let _ = std::fs::remove_file(&temporary);
            return Err(err);
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir =
            std::env::temp_dir().join(format!("orbix-pr-owners-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    #[test]
    fn assignments_are_per_repository_and_survive_reopening() {
        let state = dir("repositories");
        let owners = Owners::open(&state);
        assert_eq!(owners.assigned("/repo", "main"), None);
        owners.assign("/repo", "feat", "worker").unwrap();
        owners.assign("/other", "feat", "reviewer").unwrap();
        assert!(state.join("pr").join("owners.json").is_file());
        let reopened = Owners::open(&state);
        assert_eq!(
            reopened.assigned("/repo", "feat").as_deref(),
            Some("worker")
        );
        assert_eq!(
            reopened.assigned("/other", "feat").as_deref(),
            Some("reviewer")
        );
        assert_eq!(reopened.assigned("/repo", "main"), None);
        // A second assignment for the same branch replaces the first.
        reopened.assign("/repo", "feat", "lead").unwrap();
        assert_eq!(reopened.assigned("/repo", "feat").as_deref(), Some("lead"));
        let text = std::fs::read_to_string(reopened.path).unwrap();
        assert!(
            text.contains("\"version\": 1") && text.ends_with("}"),
            "{text}"
        );
        let _ = std::fs::remove_dir_all(&state);
    }

    #[cfg(unix)]
    #[test]
    fn the_file_is_private_and_an_unreadable_one_answers_nobody() {
        use std::os::unix::fs::PermissionsExt;

        let state = dir("private");
        let owners = Owners::open(&state);
        owners.assign("/repo", "feat", "worker").unwrap();
        let dir_mode = std::fs::metadata(state.join("pr"))
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&owners.path)
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        assert_eq!((dir_mode, file_mode), (0o700, 0o600));
        std::fs::write(&owners.path, "not json").unwrap();
        assert_eq!(owners.assigned("/repo", "feat"), None);
        assert!(
            owners.assign("/repo", "x", "worker").is_err(),
            "a corrupt file is never overwritten"
        );
        let _ = std::fs::remove_dir_all(&state);
    }

    #[test]
    fn a_repository_is_capped() {
        let state = dir("cap");
        let owners = Owners::open(&state);
        for index in 0..MAX_BRANCHES_PER_REPOSITORY {
            owners
                .assign("/repo", &format!("b{index}"), "worker")
                .unwrap();
        }
        let error = owners
            .assign("/repo", "one-too-many", "worker")
            .unwrap_err();
        assert!(
            error.to_string().contains("1024 branch assignments"),
            "{error}"
        );
        owners.assign("/repo", "b0", "lead").unwrap();
        assert_eq!(owners.assigned("/repo", "b0").as_deref(), Some("lead"));
        let _ = std::fs::remove_dir_all(&state);
    }
}
