//! `worktree prune`: collects the worktrees Orbix automation created once they are merged
//! (or, with `--older-than`, stale) and no pane is inside them.
//!
//! Only registry records with `managed_by` `orchestrate` or `night` are candidates. The
//! user's own checkouts, with or without a record, and anything with an open pane are left
//! alone, and a branch is never deleted: removal is a plain `git worktree remove`, which Git
//! refuses for a checkout with uncommitted work.

use std::collections::HashSet;
use std::path::PathBuf;

use crate::api::schema::{WorktreePruneEntry, WorktreePruneReason};
use crate::persist::worktree_registry::{self, WorktreeRecord};

#[derive(Debug)]
pub(crate) struct WorktreePruneReport {
    pub removed: Vec<WorktreePruneEntry>,
    pub skipped: Vec<WorktreePruneEntry>,
}

/// The prune result together with the repository it ran against.
#[derive(Debug)]
pub(crate) struct PruneOutcome {
    pub repo_key: String,
    pub repo_root: PathBuf,
    pub report: WorktreePruneReport,
}

/// Everything the prune pass needs, captured on the app thread before Git runs on a worker.
pub(crate) struct PruneInput {
    pub registry_path: PathBuf,
    pub repo_root: PathBuf,
    pub parent_checkout: PathBuf,
    pub records: Vec<WorktreeRecord>,
    /// Canonical working directories of every live pane.
    pub pane_cwds: Vec<PathBuf>,
    /// Checkouts with a create or remove in flight.
    pub in_flight: HashSet<PathBuf>,
    pub older_than_days: Option<u32>,
    pub merged_only: bool,
    pub dry_run: bool,
    pub trust_repository: bool,
    pub now_ms: u64,
}

const MS_PER_DAY: u64 = 86_400_000;

pub(crate) fn prune(input: PruneInput) -> WorktreePruneReport {
    let mut report = WorktreePruneReport {
        removed: Vec::new(),
        skipped: Vec::new(),
    };
    // Fail closed: only checkouts Git lists as worktrees of the targeted repository are
    // candidates, whatever the registry says.
    let listed: HashSet<PathBuf> =
        crate::worktree::list_existing_worktrees(&input.repo_root, input.trust_repository)
            .unwrap_or_default()
            .into_iter()
            .map(|entry| crate::worktree::canonical_or_original(&entry.path))
            .collect();
    for record in input.records {
        let entry = |reason, message: Option<String>| WorktreePruneEntry {
            path: record.path.clone(),
            branch: record.branch.clone(),
            managed_by: record.managed_by,
            reason,
            message,
        };
        let path = PathBuf::from(&record.path);
        if !path.exists() {
            // Removed outside Orbix (or its checkout moved): only the record is left.
            if !input.dry_run {
                let _ = worktree_registry::forget(&input.registry_path, &record.path);
            }
            report.removed.push(entry(WorktreePruneReason::Stale, None));
            continue;
        }
        if record.managed_by.is_user() {
            report
                .skipped
                .push(entry(WorktreePruneReason::UserManaged, None));
            continue;
        }
        let canonical = crate::worktree::canonical_or_original(&path);
        if !listed.contains(&canonical) {
            report
                .skipped
                .push(entry(WorktreePruneReason::NotWorktree, None));
            continue;
        }
        if input.in_flight.contains(&canonical) {
            report
                .skipped
                .push(entry(WorktreePruneReason::InProgress, None));
            continue;
        }
        if input
            .pane_cwds
            .iter()
            .any(|cwd| cwd.starts_with(&canonical))
        {
            report
                .skipped
                .push(entry(WorktreePruneReason::OpenPanes, None));
            continue;
        }
        let age_days = input.now_ms.saturating_sub(record.created_at) / MS_PER_DAY;
        let older_than = input
            .older_than_days
            .filter(|_| !input.merged_only)
            .map(u64::from)
            .is_some_and(|days| age_days >= days);
        let reason = match crate::worktree::worktree_merged(
            &input.repo_root,
            &input.parent_checkout,
            &path,
            record.branch.as_deref(),
            input.trust_repository,
        ) {
            Some(true)
                if input
                    .older_than_days
                    .filter(|_| input.merged_only)
                    .map(u64::from)
                    .is_none_or(|days| age_days >= days) =>
            {
                WorktreePruneReason::Merged
            }
            _ if older_than => WorktreePruneReason::OlderThan,
            _ => {
                report
                    .skipped
                    .push(entry(WorktreePruneReason::Unmerged, None));
                continue;
            }
        };
        if input.dry_run {
            report.removed.push(entry(reason, None));
            continue;
        }
        let command = crate::worktree::build_worktree_remove_command(
            &input.repo_root,
            &path,
            false,
            input.trust_repository,
        );
        match crate::worktree::run_worktree_remove_command_with_recovery(
            &command,
            &input.repo_root,
            &path,
            false,
            input.trust_repository,
        ) {
            Ok(()) => {
                let _ = worktree_registry::forget(&input.registry_path, &record.path);
                report.removed.push(entry(reason, None));
            }
            Err(err) if crate::worktree::is_dirty_worktree_remove_error(&err) => {
                report
                    .skipped
                    .push(entry(WorktreePruneReason::Dirty, Some(err)));
            }
            Err(err) => report
                .skipped
                .push(entry(WorktreePruneReason::Failed, Some(err))),
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::ManagedBy;
    use crate::persist::worktree_registry::WorktreeRecord;

    /// One private directory per test holds the repository, its worktrees, and the registry;
    /// cleanup removes only this directory, never anything it does not contain.
    struct Base(PathBuf);

    impl Base {
        fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let base = std::env::temp_dir().join(format!(
                "orbix-wt-test-{name}-{}-{nanos}",
                std::process::id()
            ));
            std::fs::create_dir_all(&base).unwrap();
            Self(base)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }

        fn repo(&self) -> PathBuf {
            self.0.join("repo")
        }
    }

    impl Drop for Base {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn git(dir: &std::path::Path, args: &[&str]) {
        let status = std::process::Command::new("git")
            .arg("-C")
            .arg(dir)
            .args(args)
            .status()
            .unwrap();
        assert!(
            status.success(),
            "git -C {} {}",
            dir.display(),
            args.join(" ")
        );
    }

    fn repo(base: &Base) -> PathBuf {
        let repo = base.repo();
        std::fs::create_dir_all(&repo).unwrap();
        git(&repo, &["init", "--quiet"]);
        git(&repo, &["config", "user.email", "orbix@example.invalid"]);
        git(&repo, &["config", "user.name", "Orbix Test"]);
        std::fs::write(repo.join("README.md"), "test\n").unwrap();
        git(&repo, &["add", "README.md"]);
        git(&repo, &["commit", "--quiet", "-m", "initial"]);
        repo
    }

    /// A worktree of `repo` at `<base>/<name>` with one commit; merged into `repo` when asked.
    fn worktree(repo: &std::path::Path, name: &str, merge: bool) -> (PathBuf, String) {
        let branch = format!("worktree/{name}");
        let path = repo.parent().unwrap().join(name);
        git(
            repo,
            &[
                "worktree",
                "add",
                "--quiet",
                "-b",
                &branch,
                path.to_str().unwrap(),
                "HEAD",
            ],
        );
        std::fs::write(path.join(format!("{name}.md")), "work\n").unwrap();
        git(&path, &["add", "."]);
        git(&path, &["commit", "--quiet", "-m", name]);
        if merge {
            git(repo, &["merge", "--quiet", "--no-ff", &branch]);
        }
        (path, branch)
    }

    fn record(path: &std::path::Path, branch: &str, managed_by: ManagedBy) -> WorktreeRecord {
        WorktreeRecord {
            path: crate::worktree::canonical_or_original(path)
                .display()
                .to_string(),
            repo_key: String::new(),
            repo_root: String::new(),
            branch: Some(branch.into()),
            base: None,
            created_at: 0,
            last_used_at: 0,
            managed_by,
        }
    }

    fn input(repo: &std::path::Path, records: Vec<WorktreeRecord>) -> PruneInput {
        PruneInput {
            registry_path: repo
                .parent()
                .unwrap()
                .join("registry")
                .join("worktrees.json"),
            repo_root: repo.to_path_buf(),
            parent_checkout: repo.to_path_buf(),
            records,
            pane_cwds: Vec::new(),
            in_flight: HashSet::new(),
            older_than_days: None,
            merged_only: false,
            dry_run: false,
            trust_repository: false,
            now_ms: 10 * MS_PER_DAY,
        }
    }

    fn reasons(
        entries: &[WorktreePruneEntry],
    ) -> Vec<(PathBuf, WorktreePruneReason, Option<String>)> {
        let mut paths: Vec<_> = entries
            .iter()
            .map(|entry| {
                (
                    crate::worktree::canonical_or_original(std::path::Path::new(&entry.path)),
                    entry.reason,
                    entry.message.clone(),
                )
            })
            .collect();
        paths.sort_by(|left, right| left.0.cmp(&right.0));
        paths
    }

    #[test]
    fn prune_dry_run_reports_then_removes_only_merged_orchestrate_trees() {
        let base = Base::new("dry-run");
        let repo = repo(&base);
        let (merged, _) = worktree(&repo, "merged", true);
        let (unmerged, unmerged_branch) = worktree(&repo, "unmerged", false);
        let (theirs, _) = worktree(&repo, "theirs", true);
        let registry_path = input(&repo, Vec::new()).registry_path;
        worktree_registry::record(
            &registry_path,
            record(&merged, "worktree/merged", ManagedBy::Orchestrate),
        )
        .unwrap();
        worktree_registry::record(
            &registry_path,
            record(&unmerged, &unmerged_branch, ManagedBy::Orchestrate),
        )
        .unwrap();
        worktree_registry::record(
            &registry_path,
            record(&theirs, "worktree/theirs", ManagedBy::User),
        )
        .unwrap();
        let records = worktree_registry::load(&registry_path);

        let mut dry = input(&repo, records.clone());
        dry.registry_path = registry_path.clone();
        dry.dry_run = true;
        let report = prune(dry);
        assert_eq!(
            reasons(&report.removed),
            [(merged.clone(), WorktreePruneReason::Merged, None)]
        );
        assert_eq!(
            reasons(&report.skipped),
            [
                (theirs.clone(), WorktreePruneReason::UserManaged, None),
                (unmerged.clone(), WorktreePruneReason::Unmerged, None),
            ]
        );
        assert!(
            merged.exists() && unmerged.exists() && theirs.exists(),
            "a dry run removes nothing"
        );
        assert_eq!(worktree_registry::load(&registry_path).len(), 3);

        let mut open = input(&repo, records.clone());
        open.registry_path = registry_path.clone();
        open.pane_cwds = vec![crate::worktree::canonical_or_original(&merged).join("src")];
        let report = prune(open);
        assert_eq!(
            reasons(&report.skipped),
            [
                (merged.clone(), WorktreePruneReason::OpenPanes, None),
                (theirs.clone(), WorktreePruneReason::UserManaged, None),
                (unmerged.clone(), WorktreePruneReason::Unmerged, None),
            ]
        );
        assert!(merged.exists(), "a pane inside the checkout keeps it");

        let mut real = input(&repo, records);
        real.registry_path = registry_path.clone();
        let report = prune(real);
        assert_eq!(
            reasons(&report.removed),
            [(merged.clone(), WorktreePruneReason::Merged, None)]
        );
        assert!(!merged.exists(), "git worktree remove ran");
        assert!(unmerged.exists() && theirs.exists());
        let remaining: Vec<_> = worktree_registry::load(&registry_path)
            .into_iter()
            .map(|record| record.path)
            .collect();
        assert_eq!(
            remaining,
            [theirs.display().to_string(), unmerged.display().to_string()],
            "only the removed checkout's record is dropped"
        );
        assert!(
            base.path().exists(),
            "the private base directory outlives the prune; only its Drop removes it"
        );
    }

    #[test]
    fn prune_older_than_admits_stale_unmerged_trees_but_merged_only_keeps_the_rule() {
        let base = Base::new("older");
        let repo = repo(&base);
        let (unmerged, branch) = worktree(&repo, "unmerged", false);
        let registry_path = input(&repo, Vec::new()).registry_path;
        let mut old = record(&unmerged, &branch, ManagedBy::Night);
        old.created_at = 0;
        let records = vec![old];

        let mut strict = input(&repo, records.clone());
        strict.registry_path = registry_path.clone();
        strict.older_than_days = Some(5);
        strict.merged_only = true;
        strict.dry_run = true;
        let report = prune(strict);
        assert_eq!(
            report.skipped[0].reason,
            WorktreePruneReason::Unmerged,
            "--merged keeps unmerged trees regardless of age"
        );
        assert!(unmerged.exists());

        let mut lenient = input(&repo, records);
        lenient.registry_path = registry_path.clone();
        lenient.older_than_days = Some(5);
        let report = prune(lenient);
        assert_eq!(report.removed[0].reason, WorktreePruneReason::OlderThan);
        assert!(!unmerged.exists());
    }

    /// Regression: prune touches nothing it cannot prove is a registered worktree of the
    /// targeted repository, however it is named or recorded, and nothing sits outside it.
    #[test]
    fn prune_never_touches_look_alikes_unrelated_dirs_or_stale_records_pointing_at_them() {
        let base = Base::new("look-alikes");
        let repo = repo(&base);
        let (legit, legit_branch) = worktree(&repo, "worker", true);
        // Same naming scheme as a worktree, next to the repo, but never a worktree.
        let look_alike = base.path().join("look-alike-worker");
        std::fs::create_dir_all(&look_alike).unwrap();
        std::fs::write(look_alike.join("keep.txt"), "keep\n").unwrap();
        // A sibling with a similar name to the whole test directory.
        let sibling = base.path().parent().unwrap().join(format!(
            "{}-sibling",
            base.path().file_name().unwrap().to_string_lossy()
        ));
        std::fs::create_dir_all(&sibling).unwrap();
        std::fs::write(sibling.join("keep.txt"), "keep\n").unwrap();
        struct Sibling(PathBuf);
        impl Drop for Sibling {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let _sibling_guard = Sibling(sibling.clone());

        let registry_path = input(&repo, Vec::new()).registry_path;
        let now = crate::persist::worktree_registry::now_ms();
        let mut stale = record(&look_alike, "worktree/look-alike", ManagedBy::Orchestrate);
        stale.created_at = 0;
        stale.last_used_at = now;
        worktree_registry::record(&registry_path, stale).unwrap();
        worktree_registry::record(
            &registry_path,
            record(&legit, &legit_branch, ManagedBy::Orchestrate),
        )
        .unwrap();
        let mut records = worktree_registry::load(&registry_path);
        records.push(WorktreeRecord {
            path: base.path().display().to_string(),
            managed_by: ManagedBy::Night,
            ..record(base.path(), "worktree/base", ManagedBy::Night)
        });
        let temp_dir = std::env::temp_dir();
        records.push(WorktreeRecord {
            path: temp_dir.display().to_string(),
            managed_by: ManagedBy::Orchestrate,
            ..record(&temp_dir, "worktree/tmp", ManagedBy::Orchestrate)
        });

        let mut run = input(&repo, records);
        run.registry_path = registry_path.clone();
        run.older_than_days = Some(0);
        let report = prune(run);
        assert_eq!(
            reasons(&report.removed),
            [(legit.clone(), WorktreePruneReason::Merged, None)],
            "only the real, merged worktree goes"
        );
        let skipped = reasons(&report.skipped);
        for path in [look_alike.as_path(), base.path(), temp_dir.as_path()] {
            assert!(
                skipped.iter().any(|(skipped, reason, _)| skipped
                    == &crate::worktree::canonical_or_original(path)
                    && *reason == WorktreePruneReason::NotWorktree),
                "{path:?} must be reported as not_a_worktree: {skipped:?}"
            );
        }
        assert!(
            look_alike.join("keep.txt").exists()
                && sibling.join("keep.txt").exists()
                && base.path().join("repo").exists()
                && std::env::temp_dir().exists(),
            "nothing outside the registered worktree was removed"
        );
        assert!(!legit.exists());
    }
}
