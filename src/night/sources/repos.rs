//! The user's repositories: `TODO:` and `FIXME:` comments in repositories they
//! committed to recently, found with `git grep` in the repositories under the
//! usual code folders. aider's chat history is read the same way.

use std::path::{Path, PathBuf};
use std::time::Duration;

use super::{Context, Item};
use crate::night::util;

const DEFAULT_ROOTS: &[&str] = &[
    "~/Desktop",
    "~/code",
    "~/Code",
    "~/dev",
    "~/Developer",
    "~/projects",
    "~/Projects",
    "~/src",
    "~/work",
    "~/repos",
    "~/git",
];

const MAX_REPOS: usize = 300;
const MAX_TODOS_PER_REPO: usize = 15;

/// The git repositories under the configured roots (or the usual code
/// folders), two levels down at most, each once however many names reach it.
pub(crate) fn discover(ctx: &Context<'_>) -> Vec<PathBuf> {
    let roots: Vec<PathBuf> = if ctx.sources.repos.is_empty() {
        DEFAULT_ROOTS.iter().map(|r| util::expand(r)).collect()
    } else {
        ctx.sources.repos.iter().map(|r| util::expand(r)).collect()
    };
    let exclusions = super::excluded_paths(ctx);
    let mut out = Vec::new();
    for root in roots {
        if super::excluded(&root, &exclusions) {
            continue;
        }
        if root.join(".git").exists() {
            out.push(root.clone());
        }
        let Ok(level1) = std::fs::read_dir(&root) else {
            continue;
        };
        let mut level1: Vec<_> = level1.flatten().collect();
        level1.sort_by_key(|e| e.file_name());
        for a in level1 {
            let a = a.path();
            if !a.is_dir()
                || a.file_name()
                    .is_some_and(|n| n.to_string_lossy().starts_with('.'))
                || super::excluded(&a, &exclusions)
            {
                continue;
            }
            if a.join(".git").exists() {
                out.push(a);
                continue;
            }
            let Ok(level2) = std::fs::read_dir(&a) else {
                continue;
            };
            let mut level2: Vec<_> = level2.flatten().collect();
            level2.sort_by_key(|e| e.file_name());
            for b in level2 {
                let b = b.path();
                if b.is_dir() && b.join(".git").exists() && !super::excluded(&b, &exclusions) {
                    out.push(b);
                }
            }
        }
    }
    out.sort();
    // `~/code` and `~/Code` are one folder on a case-insensitive disk, and a link is one
    // folder under two names: keep the first spelling of each real repository.
    let mut seen = std::collections::BTreeSet::new();
    out.retain(|repo| seen.insert(std::fs::canonicalize(repo).unwrap_or_else(|_| repo.clone())));
    out.truncate(MAX_REPOS);
    out
}

/// The git directory of `repo`: `.git` as a folder, or the folder a linked
/// worktree's `.git` file points at.
fn git_dir(repo: &Path) -> Option<PathBuf> {
    let git = repo.join(".git");
    if !git.is_file() {
        return Some(git);
    }
    // A linked worktree's .git file can point to an absolute or relative directory.
    let pointer = util::read_text_capped(&git, 64 * 1024)?;
    let path = pointer.lines().next()?.strip_prefix("gitdir: ")?;
    (!path.is_empty()).then(|| repo.join(path))
}

/// Whether the repository was used within `days`: its index, HEAD, or fetch
/// state changed.
fn active(repo: &Path, days: u32) -> bool {
    let Some(git) = git_dir(repo) else {
        return false;
    };
    ["index", "HEAD", "FETCH_HEAD"]
        .iter()
        .any(|f| util::modified_within(&git.join(f), days))
}

/// Whether the user committed to `repo` within `days`, going by the email git
/// is configured with there.
fn mine(repo: &Path, days: u32) -> bool {
    let email = util::git(repo, &["config", "user.email"], Duration::from_secs(5))
        .map(|o| o.stdout.trim().to_string())
        .unwrap_or_default();
    if email.is_empty() {
        return false;
    }
    util::git(
        repo,
        &[
            "log",
            "-1",
            "--format=%h",
            &format!("--since={days}.days"),
            "--fixed-strings",
            &format!("--author=<{email}>"),
        ],
        Duration::from_secs(10),
    )
    .is_some_and(|o| o.ok && !o.stdout.trim().is_empty())
}

/// The `TODO:` and `FIXME:` comments in repositories the user committed to
/// recently, at most a few per file and per repository.
pub(crate) fn todos(repos: &[PathBuf], ctx: &Context<'_>, exclusions: &[PathBuf]) -> Vec<Item> {
    let mut items = Vec::new();
    for repo in repos
        .iter()
        .filter(|r| !super::excluded(r, exclusions) && active(r, ctx.days) && mine(r, ctx.days))
    {
        let Some(out) = util::git(
            repo,
            &[
                "grep",
                "-n",
                "-z",
                "-I",
                "-E",
                "--max-count=3",
                "(TODO|FIXME)[:(]",
            ],
            Duration::from_secs(15),
        ) else {
            continue;
        };
        if !out.ok {
            continue;
        }
        let when = git_dir(repo)
            .and_then(|git| util::mtime(&git.join("index")))
            .unwrap_or(ctx.now);
        let mut kept = 0usize;
        // With -z, git grep separates the path and line number with NULs.
        // Only the matching text ends at a newline, which can also occur in a path.
        let mut output = out.stdout.as_str();
        while kept < MAX_TODOS_PER_REPO {
            let Some((file, rest)) = output.split_once('\0') else {
                break;
            };
            let Some((num, rest)) = rest.split_once('\0') else {
                break;
            };
            let Some((text, rest)) = rest.split_once('\n') else {
                break;
            };
            output = rest;
            if file.contains("node_modules")
                || file.contains("vendor/")
                || file.contains("third_party/")
                || file.ends_with(".min.js")
                || file.ends_with(".min.css")
                || file.ends_with(".map")
                // Lossy decoding can name a different existing file.
                || (!exclusions.is_empty() && file.contains('\u{fffd}'))
                || super::excluded(&repo.join(file), exclusions)
            {
                continue;
            }
            let text = todo_text(text);
            if text.split_whitespace().count() < 5 {
                continue;
            }
            items.push(Item {
                source: "TODO comment".into(),
                location: format!("{}:{num}", util::tilde(&repo.join(file))),
                text: util::cut(text, 300),
                when,
                repo: Some(repo.clone()),
                weight: 0.8,
                ended_with: None,
            });
            kept += 1;
        }
    }
    items
}

/// The comment from its `TODO` or `FIXME` up to a closing `*/`, `-->`, `-}` and
/// the like: code before or after it is not part of the idea.
pub(crate) fn todo_text(line: &str) -> &str {
    let start = ["TODO:", "TODO(", "FIXME:", "FIXME("]
        .iter()
        .filter_map(|mark| line.find(mark))
        .min()
        .unwrap_or(0);
    let text = &line[start..];
    let end = [
        "*/", "-->", "#}", "--}}", "%>", "*)", "-}", "|#", " ?>", "*@",
    ]
    .iter()
    .filter_map(|mark| text.find(mark))
    .min()
    .unwrap_or(text.len());
    text[..end].trim_end_matches(|c: char| c == '*' || c.is_whitespace())
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use time::{Month, OffsetDateTime};

    use super::*;
    #[cfg(unix)]
    use crate::night::util::testutil::TempDir;

    #[cfg(unix)]
    fn at() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
            .replace_year(2026)
            .unwrap()
            .replace_month(Month::December)
            .unwrap()
            .replace_day(8)
            .unwrap()
    }

    #[cfg(unix)]
    fn ctx<'a>(root: &'a TempDir, sources: &'a crate::config::NightSourcesConfig) -> Context<'a> {
        Context {
            sources,
            config_dir: root.path().to_path_buf(),
            now: at(),
            days: 21,
            skip_under: root.path().join("night"),
        }
    }

    #[test]
    fn todo_text_keeps_the_comment_only() {
        assert_eq!(
            todo_text("  // TODO: add a dark mode to the menu bar app"),
            "TODO: add a dark mode to the menu bar app"
        );
        assert_eq!(
            todo_text("/* FIXME: the tray icon leaks on macOS */ fn main() {}"),
            "FIXME: the tray icon leaks on macOS"
        );
        assert_eq!(
            todo_text("x := compute() // TODO(theo): handle empty input"),
            "TODO(theo): handle empty input"
        );
        assert_eq!(todo_text("let a = 1;"), "let a = 1;");
    }

    #[cfg(unix)]
    #[test]
    fn repos_are_discovered_and_their_todos_read_once_committed() {
        // The default roots expand `~` and git reads the home it is given:
        // both come from the environment, which only this lock holds still.
        let _guard = crate::config::test_config_env_lock()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let root = TempDir::new("repos");
        let sources = crate::config::NightSourcesConfig::default();
        let repo = root.path().join("code/app");
        std::fs::create_dir_all(&repo).unwrap();
        for args in [
            vec!["init", "-q"],
            vec!["config", "user.email", "me@example.com"],
            vec!["config", "user.name", "Me"],
        ] {
            assert!(util::git(&repo, &args, Duration::from_secs(20)).unwrap().ok);
        }
        // The default roots are the usual code folders, not a temporary one.
        assert_eq!(discover(&ctx(&root, &sources)), Vec::<PathBuf>::new());
        let sources: crate::config::NightSourcesConfig = toml::from_str(&format!(
            "repos = [\"{}\"]\n",
            root.path().join("code").display()
        ))
        .unwrap();
        assert_eq!(discover(&ctx(&root, &sources)), vec![repo.clone()]);
        std::fs::create_dir_all(repo.join("src")).unwrap();
        std::fs::write(
            repo.join("src/main.rs"),
            "fn main() {\n    // TODO: add a dark mode to the menu bar app\n    // FIXME: the tray icon leaks on macOS when the lid closes\n    // TODO: short\n}\n",
        )
        .unwrap();
        std::fs::create_dir_all(repo.join("node_modules/x")).unwrap();
        std::fs::write(
            repo.join("node_modules/x/index.js"),
            "// TODO: this one is in node_modules and long enough\n",
        )
        .unwrap();
        assert!(
            util::git(&repo, &["add", "-A"], Duration::from_secs(20))
                .unwrap()
                .ok
        );
        assert!(
            util::git(
                &repo,
                &["commit", "-q", "-m", "init"],
                Duration::from_secs(20)
            )
            .unwrap()
            .ok
        );
        let found = todos(std::slice::from_ref(&repo), &ctx(&root, &sources), &[]);
        let texts: Vec<&str> = found.iter().map(|i| i.text.as_str()).collect();
        assert_eq!(
            texts,
            [
                "TODO: add a dark mode to the menu bar app",
                "FIXME: the tray icon leaks on macOS when the lid closes"
            ]
        );
        assert!(found[0].location.ends_with("src/main.rs:2"));
        assert_eq!(found[0].repo.as_deref(), Some(repo.as_path()));
        assert_eq!(found[0].source, "TODO comment");
        // An excluded file is not read.
        let exclusions = vec![repo.join("src")];
        assert!(todos(&[repo], &ctx(&root, &sources), &exclusions).is_empty());
    }
}
