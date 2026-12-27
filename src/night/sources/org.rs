//! Org-mode notes: open TODO entries (with the file's own `#+TODO:` keywords),
//! open checkboxes, and `Idea:` lines. Done entries and their children,
//! `COMMENT` and `:ARCHIVE:` subtrees, archived files, and source blocks are
//! not read.

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use time::OffsetDateTime;

use super::notes::MAX_DEPTH;
use super::{Context, Item};
use crate::night::util;

/// Keywords that mark reference material rather than an action.
const NOTE_KEYWORDS: &[&str] = &["REF", "REFERENCE", "NOTE", "NOTES"];
const MAX_FILE_BYTES: u64 = 4 * 1024 * 1024;
const DEFAULT_DIRS: &[&str] = &["~/org", "~/Org", "~/Documents/org", "~/notes", "~/Notes"];

static TAGS: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r":([^\s:]+(?:[^\s:]*[^\s:])?):$").ok());
static TIMESTAMP: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"[<\[]\d{4}-\d{2}-\d{2}(?:\s+\w+)?(?:\s+\d{1,2}:\d{2}(?:-\d{1,2}:\d{2})?)?(?:\s+\w+)?[>\]]")
        .ok()
});
static COOKIE: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\[[0-9]*(?:/[0-9]*|%)\]").ok());

/// The Org notes read, and how many files they came from.
pub(crate) fn org(ctx: &Context<'_>) -> (Vec<Item>, usize) {
    let exclusions = super::excluded_paths(ctx);
    let max_age = (ctx.days * 8).max(60);
    let mut files: Vec<PathBuf> = Vec::new();
    let mut seen = std::collections::BTreeSet::new();
    for root in org_dirs(ctx) {
        if root.is_file() {
            files.push(root);
            continue;
        }
        let skip = |path: &Path, is_dir: bool| {
            super::excluded(path, &exclusions) || (is_dir && is_archive_name(path))
        };
        for path in util::walk(&root, MAX_DEPTH, util::MAX_WALK_FILES, &skip) {
            if is_org(&path)
                && !is_archive_name(&path)
                && util::modified_within(&path, max_age)
                && seen.insert(std::fs::canonicalize(&path).unwrap_or_else(|_| path.clone()))
            {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut items = Vec::new();
    let mut read = 0usize;
    for path in &files {
        let Some(body) = util::read_text_capped(path, MAX_FILE_BYTES) else {
            continue;
        };
        if file_archived(&body) {
            continue;
        }
        read += 1;
        let when = util::mtime(path).unwrap_or(ctx.now);
        items.extend(parse(
            &body,
            "org",
            &util::tilde(path),
            when,
            super::git_root(path),
        ));
    }
    (items, read)
}

/// The org folders or files: those `sources.org` names, else the Markdown ones
/// when they were set, else the default folders.
fn org_dirs(ctx: &Context<'_>) -> Vec<PathBuf> {
    let mut dirs: Vec<PathBuf> = ctx.sources.org.iter().map(|d| util::expand(d)).collect();
    if dirs.is_empty() {
        dirs.extend(ctx.sources.markdown.iter().map(|d| util::expand(d)));
    }
    if dirs.is_empty() {
        dirs.extend(DEFAULT_DIRS.iter().map(|d| util::expand(d)));
    }
    dirs.retain(|d| d.exists());
    dirs.sort();
    let mut seen = std::collections::BTreeSet::new();
    dirs.retain(|d| seen.insert(std::fs::canonicalize(d).unwrap_or_else(|_| d.clone())));
    dirs
}

fn is_org(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("org"))
}

/// `archive.org`, `*_archive.org`, and `archive/` folders.
fn is_archive_name(path: &Path) -> bool {
    let name = path
        .file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default();
    if path.is_dir() {
        return name.eq_ignore_ascii_case("archive") || name.eq_ignore_ascii_case("archives");
    }
    if is_org(path) {
        let lower = name.to_ascii_lowercase();
        return lower == "archive.org" || lower.ends_with("_archive.org");
    }
    false
}

/// True when `#+FILETAGS:` gives the whole file the `ARCHIVE` tag.
fn file_archived(lines: &str) -> bool {
    lines.lines().any(|l| {
        let l = l.trim_start();
        if !l.to_ascii_lowercase().starts_with("#+filetags:") {
            return false;
        }
        l["#+filetags:".len()..]
            .split(|c: char| c == ':' || c.is_whitespace())
            .any(|t| t == "ARCHIVE")
    })
}

fn is_heading(line: &str) -> bool {
    let stars = line.bytes().take_while(|&b| b == b'*').count();
    stars > 0 && matches!(line.as_bytes().get(stars), Some(b' ' | b'\t'))
}

/// Blank out `#+begin_NAME` … `#+end_NAME` blocks and `:PROPERTIES:`-style
/// drawers, keeping line numbers. A block counts only when its own end marker
/// comes before the next heading, as in Org, so an unclosed example hides nothing.
fn mask_blocks<'a>(lines: &[&'a str]) -> Vec<&'a str> {
    let mut out = lines.to_vec();
    let mut i = 0;
    while i < lines.len() {
        let trimmed = lines[i].trim_start();
        let lower = trimmed.to_ascii_lowercase();
        let end_marker = if lower.starts_with("#+begin_") {
            Some(format!(
                "#+end_{}",
                lower[7..].split_whitespace().next().unwrap_or("")
            ))
        } else if trimmed.starts_with(':') && trimmed.ends_with(':') && trimmed.len() > 2 {
            Some(":end:".to_string())
        } else {
            None
        };
        if let Some(end_marker) = end_marker {
            let end = (i + 1..lines.len())
                .take_while(|&j| !is_heading(lines[j]))
                .find(|&j| {
                    let t = lines[j].trim().to_ascii_lowercase();
                    t.starts_with(&end_marker)
                });
            if let Some(end) = end {
                for line in &mut out[i..=end] {
                    *line = "";
                }
                i = end + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

/// Workflow keywords from `#+TODO:` lines anywhere in the file, as Org reads
/// them: in each sequence the words after `|` are done states; with no done
/// word, the last word is the done state.
fn keywords(lines: &[&str]) -> (Vec<String>, Vec<String>) {
    let mut open = Vec::new();
    let mut done = Vec::new();
    for line in lines {
        let line = line.trim_start();
        let lower = line.to_ascii_lowercase();
        let Some(rest) = ["#+todo:", "#+seq_todo:", "#+typ_todo:"]
            .iter()
            .find_map(|p| lower.starts_with(p).then(|| &line[p.len()..]))
        else {
            continue;
        };
        let words: Vec<&str> = rest
            .split_whitespace()
            .map(|w| w.split('(').next().unwrap_or(w))
            .filter(|w| !w.is_empty())
            .collect();
        let (before, after) = match words.iter().position(|w| *w == "|") {
            Some(bar) => (words[..bar].to_vec(), words[bar + 1..].to_vec()),
            None => match words.split_last() {
                Some((last, rest)) => (rest.to_vec(), vec![*last]),
                None => (Vec::new(), Vec::new()),
            },
        };
        open.extend(before.into_iter().map(String::from));
        done.extend(after.into_iter().map(String::from));
    }
    if open.is_empty() && done.is_empty() {
        open.extend(
            [
                "TODO",
                "NEXT",
                "LATER",
                "NOW",
                "DOING",
                "WAITING",
                "WAIT",
                "STARTED",
                "IN-PROGRESS",
            ]
            .iter()
            .map(|s| s.to_string()),
        );
        done.extend(
            ["DONE", "CANCELED", "CANCELLED"]
                .iter()
                .map(|s| s.to_string()),
        );
    } else if done.is_empty() {
        // No done state anywhere in the file: Org makes the last keyword one.
        done.extend(open.pop());
    }
    (open, done)
}

struct Heading {
    level: usize,
    keyword: Option<String>,
    title: String,
    done: bool,
    /// A `COMMENT` heading or an `:ARCHIVE:` tag comments out its whole subtree.
    hidden: bool,
}

fn heading(line: &str, open: &[String], done: &[String]) -> Heading {
    let level = line.bytes().take_while(|&b| b == b'*').count();
    let mut rest = line[level..].trim();
    let mut keyword = None;
    let (first, after) = rest.split_once([' ', '\t']).unwrap_or((rest, ""));
    if open.iter().chain(done).any(|k| k == first) {
        keyword = Some(first.to_string());
        rest = after.trim();
    }
    // A priority cookie: [#A] or a number such as [#27].
    let cookie = rest.strip_prefix("[#").and_then(|cookie| {
        let end = cookie.find(']')?;
        (end > 0 && cookie[..end].chars().all(|c| c.is_ascii_alphanumeric()))
            .then(|| cookie[end + 1..].trim_start())
    });
    if let Some(after) = cookie {
        rest = after;
    }
    let hidden = rest == "COMMENT" || rest.starts_with("COMMENT ");
    if hidden {
        rest = rest["COMMENT".len()..].trim_start();
    }
    let mut title = rest.to_string();
    // A tag tail: `:home:weekend:`; tags are words without spaces.
    let tag_start = TAGS
        .as_ref()
        .and_then(|re| re.find(&title))
        .map(|m| m.start())
        .filter(|&start| start > 0 && title[..start].ends_with(' '));
    if let Some(start) = tag_start {
        title.truncate(start);
    }
    let archive = TAGS
        .as_ref()
        .and_then(|re| re.find(rest))
        .is_some_and(|m| m.as_str().split(':').any(|t| t == "ARCHIVE"));
    let title = TIMESTAMP
        .as_ref()
        .map(|re| re.replace_all(&title, "").into_owned())
        .unwrap_or_else(|| title.clone());
    let title = COOKIE
        .as_ref()
        .map(|re| re.replace_all(&title, "").into_owned())
        .unwrap_or(title);
    let is_note = keyword
        .as_deref()
        .is_some_and(|k| NOTE_KEYWORDS.contains(&k));
    let is_done = done.iter().any(|k| Some(k) == keyword.as_ref()) || is_note;
    Heading {
        level,
        keyword: keyword.filter(|_| !is_note),
        title: title.split_whitespace().collect::<Vec<_>>().join(" "),
        done: is_done,
        hidden: hidden || archive,
    }
}

/// What follows a plain list marker (`-`, `+`, `*`, or `1.`) in an Org line.
fn list_item(raw: &str) -> Option<&str> {
    let rest = raw.trim_start();
    let rest = rest.strip_prefix(['-', '+', '*']).or_else(|| {
        let digits = rest.bytes().take_while(u8::is_ascii_digit).count();
        (digits > 0)
            .then(|| &rest[digits..])
            .and_then(|r| r.strip_prefix(['.', ')']))
    })?;
    rest.strip_prefix([' ', '\t'])
}

/// A checkbox item: the text after `[ ]`, `[/]`, or `[-]` is open; `[X]` and `[x]` are done.
fn checkbox(raw: &str) -> Option<(&str, bool)> {
    let item = list_item(raw)?;
    let after = item.strip_prefix('[')?;
    let (state, rest) = after.split_once(']')?;
    let open = state.trim().is_empty() || state == "/" || state == "-";
    Some((rest, open))
}

fn drawer_line(line: &str) -> bool {
    line.trim_start().starts_with(':') && line.trim_end().ends_with(':')
}

fn planning_line(line: &str) -> bool {
    ["SCHEDULED:", "DEADLINE:", "CLOSED:"]
        .iter()
        .any(|p| line.trim_start().starts_with(p))
}

fn table_line(line: &str) -> bool {
    line.trim_start().starts_with('|')
}

/// The ideas in one Org file.
pub(crate) fn parse(
    body: &str,
    source: &str,
    location: &str,
    when: OffsetDateTime,
    repo: Option<PathBuf>,
) -> Vec<Item> {
    let lines: Vec<&str> = body.lines().collect();
    let (open, done) = keywords(&lines);
    let masked = mask_blocks(&lines);
    let mut out = Vec::new();
    let mut headings: Vec<Heading> = Vec::new();
    let push = |out: &mut Vec<Item>, i: usize, text: String, weight: f64| {
        let text = text.split_whitespace().collect::<Vec<_>>().join(" ");
        if text.chars().count() >= 6 {
            out.push(Item {
                source: source.to_string(),
                location: format!("{location}:{}", i + 1),
                text: util::cut(&text, 500),
                when,
                repo: repo.clone(),
                weight,
                ended_with: None,
            });
        }
    };
    for (i, raw) in lines.iter().enumerate().take(masked.len()) {
        let line = raw.trim();
        if line.is_empty() || line.starts_with("#+") {
            continue;
        }
        if is_heading(line) {
            let h = heading(line, &open, &done);
            // Only the headings that stay are the ancestors: a done or commented
            // sibling above does not hide this one.
            headings.retain(|p| p.level < h.level);
            let hidden = headings.iter().any(|p| p.hidden) || h.hidden;
            let done_subtree = headings.iter().any(|p| p.done) || h.done;
            let entry = (!hidden && !done_subtree).then(|| (h.keyword.clone(), h.title.clone()));
            headings.push(Heading {
                done: done_subtree,
                hidden,
                ..h
            });
            if let Some((Some(keyword), title)) = entry {
                push(&mut out, i, format!("{keyword}: {title}"), 3.0);
            }
            continue;
        }
        if drawer_line(line) || planning_line(line) || table_line(line) {
            continue;
        }
        let hidden = headings.iter().any(|h| h.hidden);
        let done_subtree = headings.iter().any(|h| h.done);
        if hidden || done_subtree {
            continue;
        }
        if let Some((text, open)) = checkbox(line) {
            if !open {
                continue;
            }
            let text = text.trim();
            // A checkbox whose own line is empty may hold its text on the next line.
            let text = if text.is_empty() {
                masked.get(i + 1).copied().unwrap_or("").trim()
            } else {
                text
            };
            push(&mut out, i, text.to_string(), 3.0);
            continue;
        }
        if crate::night::ideas::starts_like_idea(line) {
            push(&mut out, i, line.to_string(), 2.5);
            continue;
        }
        // A plain list item under a heading that introduces ideas.
        let under_ideas = headings
            .last()
            .is_some_and(|h| crate::night::ideas::idea_heading(&h.title));
        if let Some(item) = list_item(line).filter(|item| item.chars().count() >= 12 && under_ideas)
        {
            push(&mut out, i, item.to_string(), 2.5);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use time::Month;

    use super::*;

    fn at() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
            .replace_year(2026)
            .unwrap()
            .replace_month(Month::December)
            .unwrap()
            .replace_day(8)
            .unwrap()
    }

    fn texts(body: &str) -> Vec<String> {
        parse(body, "org", "~/notes/inbox.org", at(), None)
            .into_iter()
            .map(|i| i.text)
            .collect()
    }

    #[test]
    fn open_entries_checkboxes_and_idea_lines_are_read() {
        let body = r#"
#+TODO: TODO NEXT WAIT(d) | DONE CANCELED
* Inbox
** NEXT Write the launch post                                   :home:
SCHEDULED: <2026-12-09 Wed>
:PROPERTIES:
:ID: 20261204T091824
:END:
** WAIT Ask Dana about the logo
** DONE Ship the decoder ring
*** NEXT A child of a done entry is done too
** REFERENCE Org mode manual
A note under a reference entry is not a task.
** SOMEDAY Learn the zither is not in this file's keywords, so it is a plain heading
* Ideas
Idea: a menu bar app that shows the tokens left
- [ ] Add a dark mode to the menu bar app
- [X] Add a light mode
- [/] Half done is still open
- an item under an Ideas heading that is long enough
* COMMENT A commented-out subtree
** NEXT Not read
* Archive                                                 :ARCHIVE:
** NEXT Also not read
#+BEGIN_SRC rust
// TODO: looks like a task but is code
#+END_SRC
"#;
        assert_eq!(
            texts(body),
            [
                "NEXT: Write the launch post",
                "WAIT: Ask Dana about the logo",
                "Idea: a menu bar app that shows the tokens left",
                "Add a dark mode to the menu bar app",
                "Half done is still open",
                "an item under an Ideas heading that is long enough",
            ]
        );
    }

    #[test]
    fn archived_files_and_defaults() {
        assert!(file_archived("#+FILETAGS: :home:ARCHIVE:\n* TODO x\n"));
        assert!(!file_archived("#+FILETAGS: :home:\n* TODO x\n"));
        assert_eq!(
            keywords(&["* TODO x"]).0,
            [
                "TODO",
                "NEXT",
                "LATER",
                "NOW",
                "DOING",
                "WAITING",
                "WAIT",
                "STARTED",
                "IN-PROGRESS"
            ]
        );
        // No done state in the file: Org makes the last keyword the done one.
        assert_eq!(keywords(&["#+TODO: A B C"]).0, ["A", "B"]);
        assert_eq!(keywords(&["#+TODO: A B C"]).1, ["C"]);
        assert_eq!(keywords(&["#+TODO: A | B C"]).1, ["B", "C"]);
        assert_eq!(
            texts("* TODO A task\n- [ ] A checkbox\n"),
            ["TODO: A task", "A checkbox"]
        );
    }
}
