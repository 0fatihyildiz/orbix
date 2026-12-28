//! Repository trust: which repositories Orbix starts agents in without the
//! `[isolation] untrusted_profile` level. Trust is stored in `<state_dir>/repo-trust.json`,
//! keyed by the repository's common git directory, and a repository without an entry is
//! trusted: existing users see no change until they mark a repository untrusted.
//!
//! A repository is found by walking up for `.git` the way git does, without running git, so
//! a repository's own configuration is never executed or trusted to answer.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};

use crate::security::{create_private_dir, system_unix_ms, write_private_file};

pub(crate) const TRUST_FILE_NAME: &str = "repo-trust.json";

pub(crate) const TRUSTED: &str = "trusted";
pub(crate) const UNTRUSTED: &str = "untrusted";
pub(crate) const NO_REPOSITORY: &str = "none";

/// A repository found around a path: the worktree root that holds `.git`, and the common
/// directory every worktree of the repository shares.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Repository {
    pub workdir: PathBuf,
    pub common_dir: PathBuf,
    /// The worktree root holds a `.git` file (a linked worktree or a submodule) rather
    /// than the repository's own `.git` directory.
    pub linked: bool,
}

impl Repository {
    /// The key trust is stored under: the common directory, canonicalized once here.
    pub(crate) fn key(&self) -> String {
        self.common_dir.display().to_string()
    }
}

/// Walks up from `path` to the nearest `.git` and resolves the common directory: the
/// `.git` directory itself for a plain checkout, else the `gitdir:` it points at and the
/// `commondir` that directory names. `None` outside a repository or for a path that does
/// not exist.
pub(crate) fn repository_at(path: &Path) -> Option<Repository> {
    // Canonical, as `platform::canonicalize` gives it: on Windows without the
    // verbatim prefix, which the mount of `workdir` and the trust file would not
    // resolve. The trust key is this form too, so a mark and a lookup agree.
    let start = crate::platform::canonicalize(path).ok()?;
    for dir in start.ancestors() {
        let dot_git = dir.join(".git");
        if dot_git.is_dir() {
            return Some(Repository {
                workdir: dir.to_path_buf(),
                common_dir: dot_git,
                linked: false,
            });
        }
        if !dot_git.is_file() {
            continue;
        }
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let gitdir = text
            .lines()
            .find_map(|line| line.trim().strip_prefix("gitdir:"))?
            .trim();
        let gitdir = canonicalize_or_self(resolve_against(dir, Path::new(gitdir)));
        let common_dir = match std::fs::read_to_string(gitdir.join("commondir")) {
            Ok(text) => resolve_against(&gitdir, Path::new(text.trim())),
            Err(_) => gitdir.clone(),
        };
        return Some(Repository {
            workdir: dir.to_path_buf(),
            common_dir: canonicalize_or_self(common_dir),
            linked: true,
        });
    }
    None
}

/// `base.join(path)` for a relative path, else `path`: the rule git writes `gitdir:`
/// and `commondir` files with.
fn resolve_against(base: &Path, path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        base.join(path)
    }
}

fn canonicalize_or_self(path: PathBuf) -> PathBuf {
    crate::platform::canonicalize(&path).unwrap_or(path)
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct UntrustedEntry {
    /// The path that was marked, as given.
    pub(crate) path: String,
    /// Unix milliseconds.
    pub(crate) marked_at: u64,
}

#[derive(Default, Serialize, Deserialize)]
struct TrustFile {
    #[serde(default)]
    untrusted: BTreeMap<String, UntrustedEntry>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrustError {
    Unavailable,
}

impl TrustError {
    pub(crate) fn message(self) -> &'static str {
        match self {
            Self::Unavailable => "repository trust store unavailable",
        }
    }
}

/// The trust store of one server. The file is read on every lookup and rewritten
/// atomically after every change, so a CLI and the server always agree.
#[derive(Clone)]
pub(crate) struct TrustStore {
    path: Option<PathBuf>,
    /// Serializes writers within this process.
    writers: Arc<std::sync::Mutex<()>>,
}

impl TrustStore {
    /// In memory only: every repository is trusted and nothing persists.
    pub(crate) fn disabled() -> Self {
        Self {
            path: None,
            writers: Arc::default(),
        }
    }

    pub(crate) fn open(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            writers: Arc::default(),
        }
    }

    /// Whether `common_dir` was marked untrusted. An unreadable store fails closed
    /// for a path that could be in it: nothing is trusted while the file cannot be read.
    pub(crate) fn is_untrusted(&self, common_dir: &str) -> Result<bool, TrustError> {
        Ok(self
            .load()?
            .untrusted
            .contains_key(&canonical_key(common_dir)))
    }

    #[cfg(test)]
    pub(crate) fn entries(&self) -> Result<Vec<(String, UntrustedEntry)>, TrustError> {
        Ok(self.load()?.untrusted.into_iter().collect())
    }

    /// Marks the repository untrusted, or trusted again by removing its entry.
    pub(crate) fn mark(&self, repository: &Repository, untrusted: bool) -> Result<(), TrustError> {
        let Some(path) = self.path.as_deref() else {
            return Ok(());
        };
        let _guard = self
            .writers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let mut file = self.load()?;
        let key = repository.key();
        if untrusted {
            file.untrusted.insert(
                key,
                UntrustedEntry {
                    path: repository.workdir.display().to_string(),
                    marked_at: system_unix_ms(),
                },
            );
        } else {
            file.untrusted.remove(&key);
        }
        if let Some(parent) = path.parent() {
            create_private_dir(parent).map_err(|_| TrustError::Unavailable)?;
        }
        let temporary = path.with_extension("json.tmp");
        let encoded = serde_json::to_vec(&file).map_err(|_| TrustError::Unavailable)?;
        let result = write_private_file(&temporary, &encoded)
            .and_then(|()| std::fs::rename(&temporary, path));
        if let Err(err) = result {
            tracing::error!(path = %path.display(), %err, "repository trust store write failed; the change is not durable");
            return Err(TrustError::Unavailable);
        }
        Ok(())
    }

    fn load(&self) -> Result<TrustFile, TrustError> {
        let Some(path) = self.path.as_deref() else {
            return Ok(TrustFile::default());
        };
        let bytes = match std::fs::read(path) {
            Ok(bytes) => bytes,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => {
                tracing::error!(path = %path.display(), %err, "repository trust store unreadable; no repository is trusted until it is readable");
                return Err(TrustError::Unavailable);
            }
        };
        if bytes.is_empty() {
            return Ok(TrustFile::default());
        }
        serde_json::from_slice(&bytes).map_err(|err| {
            tracing::error!(path = %path.display(), %err, "repository trust store is not valid JSON; no repository is trusted until it is fixed");
            TrustError::Unavailable
        })
    }
}

/// Keys are compared by their canonical path when the directory still exists, so a
/// symlinked repository matches however it was reached.
fn canonical_key(common_dir: &str) -> String {
    let path = PathBuf::from(common_dir);
    canonicalize_or_self(path).display().to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "orbix-trust-{name}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn git_init(repo: &Path, bare: Option<&Path>) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(repo)
            .args(["init", "--quiet"])
            .status()
            .unwrap();
        assert!(status.success());
        if let Some(bare) = bare {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(bare)
                .args(["init", "--quiet", "--bare"])
                .status()
                .unwrap();
            assert!(status.success());
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(["remote", "add", "origin"])
                .arg(bare)
                .status()
                .unwrap();
            assert!(status.success());
        }
    }

    fn commit_all(repo: &Path) {
        for args in [
            &["config", "user.email", "orbix@example.invalid"][..],
            &["config", "user.name", "Orbix Test"][..],
            &["add", "-A"][..],
            &["commit", "--quiet", "-m", "initial", "--no-verify"][..],
        ] {
            let status = std::process::Command::new("git")
                .arg("-C")
                .arg(repo)
                .args(args)
                .status()
                .unwrap();
            assert!(status.success(), "git {}", args.join(" "));
        }
    }

    #[test]
    fn repository_at_finds_the_common_dir_of_linked_worktrees() {
        let base = temp_dir("worktrees");
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo, None);
        std::fs::write(repo.join("README.md"), "x\n").unwrap();
        commit_all(&repo);
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(&repo)
            .args(["worktree", "add", "--quiet"])
            .arg(base.join("linked"))
            .args(["-b", "feature"])
            .status()
            .unwrap();
        assert!(status.success());

        let plain = repository_at(&repo).unwrap();
        assert_eq!(plain.workdir, std::fs::canonicalize(&repo).unwrap());
        assert!(!plain.linked);
        let linked = repository_at(&base.join("linked")).unwrap();
        assert_eq!(
            linked.workdir,
            std::fs::canonicalize(base.join("linked")).unwrap()
        );
        assert!(linked.linked);
        assert_eq!(
            linked.common_dir, plain.common_dir,
            "worktrees share one key"
        );
        assert_eq!(linked.key(), plain.key());
        assert!(repository_at(&base).is_none(), "outside any repository");
        assert!(repository_at(&base.join("missing")).is_none());
    }

    #[test]
    fn repository_at_reads_an_absolute_gitdir_pointer() {
        let base = temp_dir("gitdir");
        let gitdir = base.join("real.git");
        std::fs::create_dir_all(&gitdir).unwrap();
        let checkout = base.join("checkout");
        std::fs::create_dir_all(&checkout).unwrap();
        std::fs::write(
            checkout.join(".git"),
            format!("gitdir: {}\n", gitdir.display()),
        )
        .unwrap();
        let found = repository_at(&checkout).unwrap();
        assert_eq!(found.common_dir, std::fs::canonicalize(&gitdir).unwrap());
        assert_eq!(found.workdir, std::fs::canonicalize(&checkout).unwrap());
        assert!(found.linked);
    }

    #[test]
    fn unknown_repositories_are_trusted_and_untrust_persists_privately() {
        let base = temp_dir("store");
        let store = TrustStore::open(base.join(TRUST_FILE_NAME));
        let repo = base.join("repo");
        std::fs::create_dir_all(&repo).unwrap();
        git_init(&repo, None);
        let repository = repository_at(&repo).unwrap();
        assert!(!store.is_untrusted(&repository.key()).unwrap());
        assert!(store.entries().unwrap().is_empty());

        store.mark(&repository, true).unwrap();
        assert!(store.is_untrusted(&repository.key()).unwrap());
        let entries = store.entries().unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].0, repository.key());
        assert_eq!(entries[0].1.path, repository.workdir.display().to_string());
        // A second process's view of the same file sees the same state.
        let reopened = TrustStore::open(base.join(TRUST_FILE_NAME));
        assert!(reopened.is_untrusted(&repository.key()).unwrap());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(base.join(TRUST_FILE_NAME))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        assert!(
            !base.join("repo-trust.json.tmp").exists(),
            "atomic rename leaves no temp"
        );

        store.mark(&repository, false).unwrap();
        assert!(!store.is_untrusted(&repository.key()).unwrap());
        assert!(store.entries().unwrap().is_empty());
    }

    #[test]
    fn a_broken_store_fails_closed() {
        let base = temp_dir("broken");
        std::fs::create_dir_all(&base).unwrap();
        std::fs::write(base.join(TRUST_FILE_NAME), "{not json").unwrap();
        let store = TrustStore::open(base.join(TRUST_FILE_NAME));
        assert_eq!(
            store.is_untrusted("/anywhere"),
            Err(TrustError::Unavailable)
        );
        // An unreadable store never marks anything, so the error surfaces instead.
        let repository = Repository {
            workdir: base.clone(),
            common_dir: base.clone(),
            linked: false,
        };
        assert_eq!(store.mark(&repository, true), Err(TrustError::Unavailable));
    }

    #[test]
    fn a_disabled_store_trusts_everything_and_writes_nothing() {
        let store = TrustStore::disabled();
        assert!(!store.is_untrusted("/anywhere").unwrap());
        let repository = Repository {
            workdir: PathBuf::from("/tmp/x"),
            common_dir: PathBuf::from("/tmp/x/.git"),
            linked: false,
        };
        store.mark(&repository, true).unwrap();
        assert!(!store.is_untrusted(&repository.key()).unwrap());
    }
}
