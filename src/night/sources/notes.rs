//! Markdown notes: Obsidian vaults, Logseq graphs, `~/notes`, Claude's memory
//! files, and `TODO.md`/`IDEAS.md`-style files at the top of repositories. The
//! lines are read with the shared Markdown reader in `super`.

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::{Context, Item};
use crate::night::util;

/// Notes folders read when `sources.markdown` names none.
pub(crate) const DEFAULT_DIRS: &[&str] = &[
    "~/notes",
    "~/Notes",
    "~/Documents/notes",
    "~/Documents/Notes",
    "~/Obsidian",
    "~/Documents/Obsidian",
    "~/Library/Mobile Documents/iCloud~md~obsidian/Documents",
    "~/Library/Mobile Documents/iCloud~com~logseq~logseq/Documents",
    "~/Documents/logseq",
    "~/logseq",
    "~/Library/Application Support/Claude/side-session-notes",
];

/// Files at the top of a repository that hold its tasks and ideas.
pub(crate) const REPO_NOTE_FILES: &[&str] = &[
    "TODO.md",
    "IDEAS.md",
    "ROADMAP.md",
    "BACKLOG.md",
    "NOTES.md",
    "PLAN.md",
];

/// Deepest folder level searched under a notes folder.
pub(crate) const MAX_DEPTH: usize = 8;
const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// The Markdown notes read, and how many files they came from.
pub(crate) fn markdown(ctx: &Context<'_>, repos: &[PathBuf]) -> (Vec<Item>, usize) {
    let exclusions = super::excluded_paths(ctx);
    let max_age = (ctx.days * 8).max(60);
    let mut files: Vec<(PathBuf, Option<PathBuf>)> = Vec::new();
    for dir in note_dirs(ctx) {
        if super::excluded(&dir, &exclusions) {
            continue;
        }
        let skip = |path: &Path, is_dir: bool| skip_entry(path, is_dir, &exclusions);
        for path in util::walk(&dir, MAX_DEPTH, util::MAX_WALK_FILES, &skip) {
            if is_markdown(&path) && util::modified_within(&path, max_age) {
                files.push((path, None));
            }
        }
    }
    for file in note_files(ctx) {
        if !super::excluded(&file, &exclusions) && util::modified_within(&file, max_age) {
            files.push((file, None));
        }
    }
    for repo in repos {
        if super::excluded(repo, &exclusions) {
            continue;
        }
        // Compare names without regard to case, so `todo.md` is read on any disk,
        // under the name it has there.
        let Ok(entries) = std::fs::read_dir(repo) else {
            continue;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            let is_note = name
                .to_str()
                .is_some_and(|n| REPO_NOTE_FILES.iter().any(|f| f.eq_ignore_ascii_case(n)));
            let path = entry.path();
            if is_note
                && !super::excluded(&path, &exclusions)
                && path.is_file()
                && util::modified_within(&path, max_age)
            {
                files.push((path, Some(repo.clone())));
            }
        }
    }
    files.sort();
    // A file listed by name and also found in a listed folder is read once. When one of
    // the entries carries its repo, the surviving entry keeps it.
    let mut seen: BTreeSet<PathBuf> = BTreeSet::new();
    files.retain(|(path, _)| {
        seen.insert(std::fs::canonicalize(path).unwrap_or_else(|_| path.clone()))
    });
    let mut items = Vec::new();
    let mut read = 0usize;
    for (path, repo) in &files {
        let Some(body) = util::read_text_capped(path, MAX_FILE_BYTES) else {
            continue;
        };
        read += 1;
        let when = util::mtime(path).unwrap_or(ctx.now);
        items.extend(super::lines_with_ideas(
            &body,
            "markdown",
            &util::tilde(path),
            when,
            repo.clone(),
        ));
    }
    (items, read)
}

/// `ideas.md`, `ideas.markdown` and `TODO.MD` are all Markdown notes.
fn is_markdown(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("md") || e.eq_ignore_ascii_case("markdown"))
}

/// The notes folders: those `sources.markdown` names, or the default ones with
/// Obsidian's registered vaults and Claude's memory folders. Folders that are
/// not there are left out, and one folder reached by two names is kept once.
pub(crate) fn note_dirs(ctx: &Context<'_>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = ctx
        .sources
        .markdown
        .iter()
        .map(|d| util::expand(d))
        .collect();
    if ctx.sources.markdown.is_empty() {
        dirs.extend(DEFAULT_DIRS.iter().map(|d| util::expand(d)));
        dirs.extend(obsidian_vault_dirs(
            &ctx.config_dir
                .parent()
                .unwrap_or(&ctx.config_dir)
                .join("obsidian/obsidian.json"),
        ));
        dirs.extend(claude_memory_dirs());
    }
    dirs.retain(|d| d.is_dir());
    dirs.sort();
    let mut seen = BTreeSet::new();
    dirs.retain(|d| seen.insert(std::fs::canonicalize(d).unwrap_or_else(|_| d.clone())));
    dirs
}

/// Single Markdown files listed by name in `sources.markdown`.
fn note_files(ctx: &Context<'_>) -> Vec<PathBuf> {
    ctx.sources
        .markdown
        .iter()
        .map(|d| util::expand(d))
        .filter(|p| p.is_file() && is_markdown(p))
        .collect()
}

/// The vaults Obsidian's local registry names, for vaults outside the usual folders.
fn obsidian_vault_dirs(registry: &Path) -> Vec<PathBuf> {
    let Some(text) = util::read_text_capped(registry, 2 * 1024 * 1024) else {
        return Vec::new();
    };
    let Ok(config) = serde_json::from_str::<serde_json::Value>(&text) else {
        return Vec::new();
    };
    let Some(vaults) = config.get("vaults").and_then(|v| v.as_object()) else {
        return Vec::new();
    };
    vaults
        .values()
        .filter_map(|vault| vault.get("path").and_then(|p| p.as_str()))
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
        .collect()
}

/// The `memory` folder of each Claude project, wherever Claude keeps its files.
fn claude_memory_dirs() -> Vec<PathBuf> {
    let projects = super::super::agents::moved_home("~/.claude/projects");
    let Ok(entries) = std::fs::read_dir(util::expand(&projects)) else {
        return Vec::new();
    };
    entries.flatten().map(|p| p.path().join("memory")).collect()
}

/// Whether a walk entry is not a note: excluded paths, hidden folders, Logseq's
/// internal `logseq` folder, `node_modules`, `archive/` folders, and project
/// folders (a vault may hold a repository).
fn skip_entry(path: &Path, is_dir: bool, exclusions: &[PathBuf]) -> bool {
    if super::excluded(path, exclusions) {
        return true;
    }
    if !is_dir {
        return false;
    }
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if name == "node_modules"
        || name.eq_ignore_ascii_case("archive")
        || name.eq_ignore_ascii_case("archives")
    {
        return true;
    }
    if path.join("config.edn").is_file() && name.eq_ignore_ascii_case("logseq") {
        return true;
    }
    let is_obsidian = path.join(".obsidian").is_dir();
    let project = ["package.json", "Cargo.toml", "pyproject.toml", "go.mod"]
        .iter()
        .any(|m| path.join(m).exists())
        || (path.join(".git").exists() && !is_obsidian);
    project
}
