//! Where ideas come from. Each source reads something the user already wrote
//! (agent sessions, Markdown and Org notes, TODO comments in repositories, GitHub
//! issues) and hands back short items; the notes sources share the Markdown
//! reader here. Reading stays on the machine: nothing leaves it until the ideas
//! are redacted and ranked.

pub(crate) mod github;
pub(crate) mod notes;
pub(crate) mod org;
pub(crate) mod repos;
pub(crate) mod sessions;

use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use regex::Regex;
use serde::Serialize;
use time::OffsetDateTime;

use super::agents::Agent;
use crate::config::NightSourcesConfig;

/// One mined snippet: a line of a note, what the user asked an agent, a TODO
/// comment, or an issue, with where it came from and when.
#[derive(Debug, Clone)]
pub(crate) struct Item {
    pub source: String,
    pub location: String,
    pub text: String,
    pub when: OffsetDateTime,
    pub repo: Option<PathBuf>,
    pub weight: f64,
    /// How the session that held it ended, when that looks finished.
    pub ended_with: Option<String>,
}

/// What one source read, for the night's `read N sources` line.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub(crate) struct SourceReport {
    pub name: String,
    pub items: usize,
    pub note: String,
}

/// What every source needs: the config, the home folder, the time, and the
/// folder the night writes into (its own sessions are not ideas).
#[derive(Debug, Clone)]
pub(crate) struct Context<'a> {
    pub sources: &'a NightSourcesConfig,
    pub home: PathBuf,
    pub config_dir: PathBuf,
    pub now: OffsetDateTime,
    pub days: u32,
    pub skip_under: PathBuf,
}

/// Reads every source that is on and present, in a stable order. The agent
/// sessions come first, then notes, repository comments, and issues.
pub(crate) fn collect(ctx: &Context<'_>, agents: &[Agent]) -> (Vec<Item>, Vec<SourceReport>) {
    let mut items = Vec::new();
    let mut reports = Vec::new();
    let mut add = |name: String, found: Vec<Item>, note: String| {
        reports.push(SourceReport {
            items: found.len(),
            name,
            note,
        });
        items.extend(found);
    };

    for agent in agents
        .iter()
        .filter(|a| !a.sessions.is_empty() && ctx.sources.on(&a.name))
    {
        let (found, files) = sessions::read_agent(agent, ctx);
        if files > 0 {
            add(
                format!("{} sessions", agent.name),
                found,
                super::util::count(files, "file", "files"),
            );
        }
    }
    for reader in super::agents::extra_session_readers() {
        if !ctx.sources.on(&reader.name) {
            continue;
        }
        let (found, files) = sessions::read_agent(&reader, ctx);
        if files > 0 {
            add(
                format!("{} sessions", reader.name),
                found,
                super::util::count(files, "file", "files"),
            );
        }
    }

    let repo_list = repos::discover(ctx);
    if ctx.sources.on("markdown") {
        let (found, files) = notes::markdown(ctx, &repo_list);
        if files > 0 {
            add(
                "markdown notes".to_string(),
                found,
                super::util::count(files, "file", "files"),
            );
        }
    }
    if ctx.sources.on("org") {
        let (found, files) = org::org(ctx);
        if files > 0 {
            add(
                "org notes".to_string(),
                found,
                super::util::count(files, "file", "files"),
            );
        }
    }
    if ctx.sources.on("repos") && !repo_list.is_empty() {
        let exclusions = excluded_paths(ctx);
        let found = repos::todos(&repo_list, ctx, &exclusions);
        add(
            "TODO comments".to_string(),
            found,
            super::util::count(repo_list.len(), "repo", "repos"),
        );
    }
    if ctx.sources.on("github") {
        if let Some(found) = github::issues(&repo_list) {
            add(
                "GitHub issues".to_string(),
                found,
                "assigned or opened by you".to_string(),
            );
        }
    }
    // A line already read by a notes source is not counted again as a TODO comment.
    let noted: std::collections::BTreeSet<String> = items
        .iter()
        .filter(|i| i.source != "TODO comment")
        .map(|i| i.location.clone())
        .collect();
    items.retain(|i| i.source != "TODO comment" || !noted.contains(&i.location));
    (items, reports)
}

/// The exclusions as resolved paths.
fn excluded_paths(ctx: &Context<'_>) -> Vec<PathBuf> {
    ctx.sources
        .exclude
        .iter()
        .map(|p| super::util::expand(p))
        .filter(|p| !p.as_os_str().is_empty())
        .map(|p| std::fs::canonicalize(&p).unwrap_or(p))
        .collect()
}

/// Whether `path` is one of the excluded files or folders, or inside one. A
/// path that cannot be resolved is excluded: a vanished file must not let its
/// text through.
pub(crate) fn excluded(path: &Path, exclusions: &[PathBuf]) -> bool {
    if exclusions.is_empty() {
        return false;
    }
    let Ok(real) = std::fs::canonicalize(path) else {
        return true;
    };
    exclusions
        .iter()
        .any(|p| path.starts_with(p) || real.starts_with(p))
}

/// The root of the git repository `start` is in, if any.
pub(crate) fn git_root(start: &Path) -> Option<PathBuf> {
    let mut dir = Some(start);
    while let Some(d) = dir {
        if d.join(".git").exists() {
            return Some(d.to_path_buf());
        }
        dir = d.parent();
    }
    None
}

/// Count nested Markdown blockquotes, with or without spaces between the marks.
fn blockquote(mut line: &str) -> (usize, &str) {
    let mut depth = 0;
    while let Some(rest) = line.strip_prefix('>') {
        depth += 1;
        line = rest.trim_start();
    }
    (depth, line)
}

fn code_fence(line: &str) -> Option<&str> {
    let marker = *line.as_bytes().first()?;
    if !matches!(marker, b'`' | b'~') {
        return None;
    }
    let width = line.bytes().take_while(|&byte| byte == marker).count();
    let info = &line[width..];
    (width >= 3 && (marker != b'`' || !info.contains('`'))).then_some(&line[..width])
}

/// A Markdown heading's level and text: 1 to 6 `#` marks, then a space or the
/// end of the line. `#work` or `#project/orbix` is an Obsidian or Logseq tag,
/// not a heading. Markdown allows an optional closing run of `#` marks,
/// preceded by a space or tab: `## Ideas ##` is the heading `Ideas`, but the
/// `#` in `## Learn C#` is part of a word.
fn heading_level_and_text(line: &str) -> Option<(u8, String)> {
    let marks = line.bytes().take_while(|&b| b == b'#').count();
    let rest = &line[marks..];
    if !(1..=6).contains(&marks) || !(rest.is_empty() || rest.starts_with([' ', '\t'])) {
        return None;
    }
    let text = rest.trim_end();
    let closing = text.bytes().rev().take_while(|&b| b == b'#').count();
    let before = &text[..text.len() - closing];
    let title = if closing > 0 && before.ends_with([' ', '\t']) {
        before.trim()
    } else {
        text.trim()
    };
    Some((marks as u8, plain_heading(title)))
}

fn heading_text(line: &str) -> Option<String> {
    heading_level_and_text(line).map(|(_, text)| text)
}

/// A heading as it reads: without the `**`, `__`, `*` or `_` around its words. A
/// `_` or `*` inside a word, like `snake_case`, or standing alone, like `a * b`,
/// stays.
fn plain_heading(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        if c != '*' && c != '_' {
            out.push(c);
            i += 1;
            continue;
        }
        let end = i + chars[i..].iter().take_while(|&&m| m == c).count();
        let before = i.checked_sub(1).and_then(|b| chars.get(b).copied());
        let after = chars.get(end).copied();
        let word = |ch: Option<char>| ch.is_some_and(char::is_alphanumeric);
        let space = |ch: Option<char>| ch.is_none_or(char::is_whitespace);
        // A mark opens emphasis before a word or closes it after one; inside a word,
        // or between spaces, it is text.
        let opens = !word(before) && !space(after);
        let closes = !space(before) && !word(after);
        if !(opens || closes) {
            out.extend(&chars[i..end]);
        }
        i = end;
    }
    out
}

/// What follows a Markdown list marker (`-`, `*`, `+`, `1.` or `1)`) and its
/// space, or None when the line is not a list item.
fn after_list_marker(line: &str) -> Option<&str> {
    let digits = line.bytes().take_while(u8::is_ascii_digit).count();
    let rest = match digits {
        0 => line.strip_prefix(['-', '*', '+'])?,
        1..=9 => line[digits..].strip_prefix(['.', ')'])?,
        _ => return None,
    };
    rest.starts_with([' ', '\t']).then(|| rest.trim_start())
}

/// A list item's text without a one-character status box in front, like
/// Obsidian's `[/]`, `[>]` or `[!]`. A link or note in brackets, like `[[Page]]`
/// or `[draft]`, stays.
fn without_status_box(item: &str) -> &str {
    let mut chars = item.chars();
    match (chars.next(), chars.next(), chars.next(), chars.next()) {
        (Some('['), Some(c), Some(']'), Some(' ' | '\t')) if !c.is_whitespace() && c != '[' => {
            chars.as_str().trim_start()
        }
        _ => item,
    }
}

/// A Markdown thematic break: three or more `-`, `*` or `_` of one kind
/// (`---`, `***`, `* * *`), which reads as a break rather than a list item.
fn thematic_break(line: &str) -> bool {
    let mut marks = line.chars().filter(|c| !matches!(c, ' ' | '\t'));
    let Some(first) = marks.next() else {
        return false;
    };
    matches!(first, '-' | '*' | '_') && marks.clone().count() >= 2 && marks.all(|c| c == first)
}

static STANDALONE_HTML: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(
        r"(?i)^<(?:[a-z][a-z0-9-]*(?:\s+[^>]*)?/?|/[a-z][a-z0-9-]*|summary(?:\s+[^>]*)?>[^<]*</summary)>$",
    )
    .ok()
});

/// A line that ends a task's continuation: a link reference or footnote
/// definition, a standalone image or embed, or a standalone HTML tag.
fn non_continuation_line(line: &str) -> bool {
    if let Some(label) = line.strip_prefix('[') {
        if let Some((name, after)) = label.split_once("]:") {
            if !name.contains(']') && !after.trim().is_empty() {
                return true;
            }
        }
    }
    if let Some(rest) = line.strip_prefix("![") {
        let embed = rest.starts_with('[') && rest.ends_with("]]");
        if embed || (rest.contains("](") && rest.ends_with(')')) {
            return true;
        }
    }
    line.starts_with('<') && STANDALONE_HTML.as_ref().is_some_and(|re| re.is_match(line))
}

/// A Logseq block property line, like `id:: 6571a2b3-...` or `collapsed:: true`.
/// `see the Foo::bar docs` is not one.
fn logseq_property(line: &str) -> bool {
    let Some((name, after)) = line.split_once("::") else {
        return false;
    };
    !name.is_empty()
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && (after.is_empty() || after.starts_with([' ', '\t']))
}

/// A line Logseq adds under a block that is not part of the task: a planning
/// line (`SCHEDULED: <2026-12-14 Mon>`, `DEADLINE: <...>`) or a drawer line
/// (`:LOGBOOK:`, `:PROPERTIES:`, `:END:`).
fn logseq_planning(line: &str) -> bool {
    if line.starts_with("SCHEDULED:") || line.starts_with("DEADLINE:") {
        return true;
    }
    line.strip_prefix(':')
        .and_then(|rest| rest.strip_suffix(':'))
        .is_some_and(|name| {
            !name.is_empty()
                && name
                    .bytes()
                    .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit() || b == b'_')
        })
}

/// A Logseq Org block marker line, like `#+BEGIN_COMMENT` or `#+end_src`: whether
/// it opens (`true`) or closes (`false`) a block, and the block name in capitals.
fn org_block_marker(line: &str) -> Option<(bool, String)> {
    let rest = line.strip_prefix("#+")?;
    let (opens, rest) = if rest
        .get(..6)
        .is_some_and(|s| s.eq_ignore_ascii_case("BEGIN_"))
    {
        (true, &rest[6..])
    } else if rest
        .get(..4)
        .is_some_and(|s| s.eq_ignore_ascii_case("END_"))
    {
        (false, &rest[4..])
    } else {
        return None;
    };
    let name: String = rest
        .chars()
        .take_while(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '-'))
        .collect();
    let after = &rest[name.len()..];
    (!name.is_empty() && (after.is_empty() || after.starts_with([' ', '\t'])))
        .then(|| (opens, name.to_ascii_uppercase()))
}

/// Org blocks whose contents are not note text, as in a code fence.
fn org_block_is_skipped(name: &str) -> bool {
    matches!(name, "COMMENT" | "EXAMPLE" | "SRC" | "QUERY" | "EXPORT")
}

/// Whether a quoted line opens an Obsidian `[!todo]` callout: any case, and
/// folded `-` or `+`.
fn is_todo_callout(line: &str) -> bool {
    line.strip_prefix("[!")
        .and_then(|rest| rest.split_once(']'))
        .is_some_and(|(kind, _)| {
            kind.strip_suffix(['-', '+'])
                .unwrap_or(kind)
                .eq_ignore_ascii_case("todo")
        })
}

/// The signs of an Obsidian Tasks task, which the plugin keeps at the end of a
/// task line: `📅 🛫 ⏳ ➕` with a date, `🔺 ⏫ 🔼 🔽 ⏬` priorities, `🆔 ⛔` task
/// ids, `🏁 keep`/`🏁 delete`, and `🔁` with a recurrence rule. They are metadata
/// that changes each time a task is rescheduled, not the idea.
const DATE_SIGNS: [char; 4] = ['📅', '⏳', '🛫', '➕'];
const PRIORITY_SIGNS: [char; 5] = ['🔺', '⏫', '🔼', '🔽', '⏬'];
const ID_SIGNS: [char; 2] = ['🆔', '⛔'];
const DONE_SIGN: char = '🏁';
const RECURRENCE_SIGN: char = '🔁';

fn without_task_signs(text: &str) -> String {
    if !text.chars().any(|c| {
        DATE_SIGNS.contains(&c)
            || PRIORITY_SIGNS.contains(&c)
            || ID_SIGNS.contains(&c)
            || c == DONE_SIGN
            || c == RECURRENCE_SIGN
            || c == '['
            || c == '('
    }) {
        return text.to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let mut kept: Vec<char> = Vec::with_capacity(chars.len());
    let mut rest = 0;
    while rest < chars.len() {
        let c = chars[rest];
        if c == '`' {
            // A field-shaped example inside a code span is content, not metadata:
            // "Document `[due:: tomorrow]` syntax" keeps its example.
            let mut close = rest + 1;
            while close < chars.len() && chars[close] != '`' {
                close += 1;
            }
            kept.extend_from_slice(&chars[rest..close.min(chars.len() - 1) + 1]);
            rest = close + 1;
            continue;
        }
        let after = &chars[rest + 1..];
        // Emoji may carry a variation selector right after them.
        let after = if after.first() == Some(&'\u{fe0f}') {
            &after[1..]
        } else {
            after
        };
        let dropped = if PRIORITY_SIGNS.contains(&c) {
            Some(0)
        } else if DATE_SIGNS.contains(&c) {
            date_len(after)
        } else if ID_SIGNS.contains(&c) {
            id_list_len(after)
        } else if c == DONE_SIGN {
            let spaces = after.iter().copied().take_while(|&w| w == ' ').count();
            ["keep", "delete"]
                .iter()
                .find_map(|word| word_len(&after[spaces..], word))
                .map(|n| spaces + n)
        } else if c == RECURRENCE_SIGN {
            // Only a recognisable rule goes; a `🔁` in prose, and whatever follows a
            // rule, stay.
            recurrence_len(after)
        } else if c == '[' {
            dataview_len(&chars[rest..], ']')
        } else if c == '(' {
            dataview_len(&chars[rest..], ')')
        } else {
            None
        };
        match dropped {
            Some(n) => rest += 1 + n,
            None => {
                kept.push(c);
                rest += 1;
            }
        }
    }
    kept.into_iter()
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_word(ch: char) -> bool {
    ch.is_ascii_alphanumeric() || matches!(ch, '-' | '_')
}

fn word_len(chars: &[char], word: &str) -> Option<usize> {
    let len = word.chars().count();
    (chars.len() >= len
        && chars[..len]
            .iter()
            .zip(word.chars())
            .all(|(a, b)| a.eq_ignore_ascii_case(&b))
        && chars.get(len).is_none_or(|c| !is_word(*c)))
    .then_some(len)
}

/// A `YYYY-MM-DD` date at the start of `chars`, with the spaces before it.
fn date_len(mut chars: &[char]) -> Option<usize> {
    let spaces = chars.iter().copied().take_while(|&c| c == ' ').count();
    chars = &chars[spaces..];
    let date = chars.get(..10)?;
    let shaped = date.iter().enumerate().all(|(i, b)| {
        if i == 4 || i == 7 {
            *b == '-'
        } else {
            b.is_ascii_digit()
        }
    });
    (shaped && chars.get(10).is_none_or(|c| !c.is_ascii_digit())).then_some(spaces + 10)
}

/// A task id or a comma-separated list of them: `beta1`, `beta1, blog2`.
fn id_list_len(chars: &[char]) -> Option<usize> {
    let spaces = chars.iter().copied().take_while(|&c| c == ' ').count();
    let chars = &chars[spaces..];
    let first = chars.iter().copied().take_while(|&c| is_word(c)).count();
    if first == 0 {
        return None;
    }
    let mut len = first;
    loop {
        let spaces = chars[len..]
            .iter()
            .copied()
            .take_while(|&c| c == ' ')
            .count();
        let Some(rest) = chars
            .get(len + spaces..)
            .filter(|r| r.first() == Some(&','))
        else {
            break;
        };
        let rest = &rest[1..];
        let rest = &rest[rest.iter().copied().take_while(|&c| c == ' ').count()..];
        let next = rest.iter().copied().take_while(|&c| is_word(c)).count();
        if next == 0 {
            break;
        }
        len = chars.len() - rest.len() + next;
    }
    Some(spaces + len)
}

/// A Dataview field: `[due:: 2026-12-18]` or `(repeat:: every day)`, closed by
/// `close`. A link or note in brackets, like `[[Page]]` or `[draft]`, stays.
fn dataview_len(chars: &[char], close: char) -> Option<usize> {
    let inner = &chars[1..chars.iter().position(|c| *c == close)?];
    let name = inner.iter().take_while(|c| **c != ':').count();
    (name > 0
        && inner[..name]
            .iter()
            .all(|c| c.is_ascii_alphanumeric() || *c == '_')
        && inner.get(name) == Some(&':')
        && inner.get(name + 1) == Some(&':'))
    .then_some(inner.len() + 2)
}

/// A recurrence rule: `every [count] unit [on ...] [when done]`, where a unit is
/// a day, week, month, year, a weekday or a month name. Only lowercase words are
/// consumed, so the rule stops before any other sign, tag or text, which stays.
fn recurrence_len(chars: &[char]) -> Option<usize> {
    let lead = chars.iter().copied().take_while(|&c| c == ' ').count();
    let text: String = chars[lead..].iter().collect();
    let mut words = text.split(' ').filter(|w| !w.is_empty());
    if words.next() != Some("every") {
        return None;
    }
    let mut used = "every".len();
    let mut rest = words.next()?;
    used += rest.len() + 1;
    if rest.bytes().all(|b| b.is_ascii_digit()) || rest == "other" {
        rest = words.next()?;
        used += rest.len() + 1;
    }
    let named = matches!(
        rest,
        "monday" | "tuesday" | "wednesday" | "thursday" | "friday" | "saturday" | "sunday"
    );
    let unit = rest.ends_with("day")
        || rest.ends_with("days")
        || rest.ends_with("week")
        || rest.ends_with("weeks")
        || rest.ends_with("month")
        || rest.ends_with("months")
        || rest.ends_with("year")
        || rest.ends_with("years")
        || rest.ends_with("weekday")
        || rest.ends_with("weekdays")
        || rest.ends_with("weekend")
        || rest.ends_with("weekends");
    if !(named || unit) {
        return None;
    }
    // An `on …` clause and `when done` belong to the rule.
    let mut more = 0;
    for word in words {
        // Weekday and month names are capitalized.
        let lower = word.bytes().all(|b| b.is_ascii_alphabetic());
        if !lower || more >= 5 {
            break;
        }
        more += 1;
        used += word.len() + 1;
    }
    Some((lead + used).min(chars.len()))
}

/// The ideas in a Markdown note: unchecked boxes, `TODO:` and `Idea:` lines,
/// and list items under headings like *Ideas* or *Next steps*. Code fences,
/// front matter, comments, checked boxes, and Logseq bookkeeping are not read.
pub(crate) fn lines_with_ideas(
    body: &str,
    source: &str,
    location: &str,
    when: OffsetDateTime,
    repo: Option<PathBuf>,
) -> Vec<Item> {
    let mut out = Vec::new();
    // Some Windows editors put a byte order mark in front of the file.
    let body = body.strip_prefix('\u{feff}').unwrap_or(body);
    let lines: Vec<&str> = body.lines().collect();
    let mut headings: Vec<(u8, String)> = Vec::new();
    let mut open_fence: Option<(usize, String)> = None;
    let mut open_org_block: Option<(usize, String)> = None;
    let mut open_comment: Option<&'static str> = None;
    let mut skip_next = false;
    // The quote depth of the Obsidian `[!todo]` callout the line is in: its plain
    // list items are ideas.
    let mut todo_callout: Option<usize> = None;
    let mut front_matter = lines.first().is_some_and(|l| l.trim() == "---")
        && lines.iter().skip(1).any(|l| l.trim() == "---");
    for (i, raw) in lines.iter().enumerate() {
        if skip_next {
            skip_next = false;
            continue;
        }
        // Front matter and fences are read from the raw line, so a `<!--` in a YAML
        // value opens no comment.
        if front_matter {
            if i > 0 && raw.trim() == "---" {
                front_matter = false;
            }
            continue;
        }
        let (depth, quoted) = blockquote(raw.trim());
        // A callout ends at the first line that is not quoted.
        if depth == 0 {
            todo_callout = None;
        }
        let fence = code_fence(quoted);
        // A quoted fence ends with its quote. Deeper quote marks inside it are literal.
        if let Some((open_depth, open)) = &open_fence {
            let closes = depth == *open_depth
                && fence.is_some_and(|marker| marker.starts_with(open.as_str()));
            if depth >= *open_depth {
                if closes {
                    open_fence = None;
                }
                continue;
            }
        }
        open_fence = None;
        // A quoted Org block ends with its quote, like a quoted fence. Inside a skipped
        // block nothing is read and no heading is set; only the matching `#+END_`
        // line closes it.
        if let Some((open_depth, open)) = &open_org_block {
            let closes = depth == *open_depth
                && org_block_marker(quoted).is_some_and(|(opens, name)| !opens && name == *open);
            if depth >= *open_depth {
                if closes {
                    open_org_block = None;
                }
                continue;
            }
        }
        open_org_block = None;
        if let Some((opens, name)) = org_block_marker(quoted).filter(|_| open_comment.is_none()) {
            if opens && org_block_is_skipped(&name) {
                open_org_block = Some((depth, name));
            }
            // A marker line itself is never an idea, whatever block it names.
            continue;
        }
        if let Some(marker) = fence.filter(|_| open_comment.is_none()) {
            open_fence = Some((depth, marker.to_string()));
            continue;
        }
        let visible;
        let line = if open_comment.is_some() || quoted.contains("%%") || quoted.contains("<!--") {
            let (text, comment) = outside_comments(quoted, open_comment);
            open_comment = comment;
            visible = text;
            visible.trim()
        } else {
            quoted
        };
        if let Some(marker) = code_fence(line) {
            open_fence = Some((depth, marker.to_string()));
            continue;
        }
        if line.is_empty() {
            continue;
        }
        if depth > 0 && line.starts_with("[!") {
            todo_callout = is_todo_callout(line).then_some(depth);
        }
        // A heading inside a quote must not change the surrounding note's heading.
        let hit = if depth == 0 {
            heading_hit(line, lines.get(i + 1).copied())
        } else {
            None
        };
        if let Some((level, h, setext)) = hit {
            let parent = headings
                .last()
                .map(|(_, t)| t.as_str())
                .unwrap_or("")
                .to_string();
            let as_idea = super::ideas::starts_like_idea(&h).then(|| h.clone());
            headings.retain(|(l, _)| *l < level);
            headings.push((level, h));
            skip_next = setext;
            if let Some(idea) = as_idea {
                let mut text = String::new();
                if !parent.is_empty() {
                    text.push_str(&format!("(under \"{parent}\") "));
                }
                text.push_str(&idea);
                let start = text.len() - idea.len();
                let continues = usize::from(open_comment.is_none()) * 2;
                for next in lines.iter().skip(i + 1).take(continues) {
                    let (next_depth, next) = blockquote(next.trim());
                    if next_depth != depth || ends_continuation(next) {
                        break;
                    }
                    text.push(' ');
                    text.push_str(next);
                }
                let kept = start + text[start..].trim_end().len();
                text.truncate(kept);
                out.push(Item {
                    source: source.to_string(),
                    location: format!("{location}:{}", i + 1),
                    text: super::util::cut(&text, 500),
                    when,
                    repo: repo.clone(),
                    weight: 2.5,
                    ended_with: None,
                });
            }
            continue;
        }
        // `- - - -` or `* * * *` is a thematic break, not a list item: Markdown reads a
        // line that could be either as a break.
        let item = after_list_marker(line).filter(|_| !thematic_break(line));
        let unchecked = item.and_then(|rest| {
            // A short Logseq task is left to the line rules below, so it still counts
            // under a heading like `# TODO`, as before.
            rest.strip_prefix("[ ]")
                .or_else(|| rest.strip_prefix("[/]"))
                .map(|task| without_task_signs(task.trim()))
                .or_else(|| {
                    logseq_open_task(rest)
                        .map(|task| without_task_signs(task.trim()))
                        .filter(|task| task.len() >= 8)
                })
        });
        // `[-]` is a cancelled task (Obsidian): closed, like a checked box. Logseq's
        // `DONE` and `CANCELED` blocks are closed the same way.
        let checked = item.is_some_and(|rest| {
            rest.starts_with("[x]")
                || rest.starts_with("[X]")
                || rest.starts_with("[-]")
                || logseq_marker(rest, &["DONE", "CANCELED", "CANCELLED"]).is_some()
        });
        // A list item struck through whole was crossed out: dropped, like a checked box.
        let struck = item.is_some_and(|rest| {
            let text = rest
                .strip_prefix("[ ]")
                .or_else(|| rest.strip_prefix("[/]"))
                .unwrap_or(rest)
                .trim();
            let text = logseq_open_task(text).unwrap_or(text);
            text.len() > 4
                && text.starts_with("~~")
                && text.ends_with("~~")
                && !text[2..text.len() - 2].contains("~~")
        });
        if struck {
            continue;
        }
        let list_item = item.is_some() && !checked;
        let weight = match unchecked.as_deref() {
            Some(rest) if rest.len() >= 8 => 3.0,
            Some(_) => 0.0,
            None if super::ideas::starts_like_idea(line) => 2.5,
            None if list_item
                && (headings.iter().any(|(_, h)| super::ideas::idea_heading(h))
                    || todo_callout == Some(depth))
                && line.len() >= 12 =>
            {
                2.5
            }
            None => 0.0,
        };
        if weight < 1.0 {
            continue;
        }
        let mut text = String::new();
        if let Some(heading) = headings
            .last()
            .map(|(_, heading)| heading.as_str())
            .filter(|heading| !heading.is_empty())
        {
            text.push_str(&format!("(under \"{heading}\") "));
        }
        let start = text.len();
        // A short Logseq task that fell through to the line rules is cleaned like the others.
        let short_task = item.is_some_and(|rest| logseq_open_task(rest).is_some());
        match unchecked.as_deref() {
            Some(task) => text.push_str(task),
            None if short_task => text.push_str(&without_task_signs(line)),
            // A list item is its text, as a box is: not the `- ` before it, nor a status box
            // of Obsidian's other kinds, like `[/]` (in progress) or `[>]` (moved on).
            None => text.push_str(item.map_or(line, without_status_box)),
        }
        // A comment left open on this line hides the lines after it.
        let continues = usize::from(open_comment.is_none()) * 2;
        for next in lines.iter().skip(i + 1).take(continues) {
            let (next_depth, next) = blockquote(next.trim());
            if next_depth != depth || ends_continuation(next) {
                break;
            }
            text.push(' ');
            if unchecked.is_some() {
                text.push_str(&without_task_signs(next));
            } else {
                text.push_str(next);
            }
        }
        let trimmed = text[start..].trim_end();
        text.truncate(start + trimmed.len());
        out.push(Item {
            source: source.to_string(),
            location: format!("{location}:{}", i + 1),
            text: super::util::cut(&text, 500),
            when,
            repo: repo.clone(),
            weight,
            ended_with: None,
        });
    }
    out
}

/// The heading a line makes, with whether it is a setext heading (then the next
/// line, its underline, is skipped). In Logseq every line is a block, so a
/// heading is a list item: `- ## Ideas`, with its children indented under it.
fn heading_hit(line: &str, next: Option<&str>) -> Option<(u8, String, bool)> {
    if let Some((level, text)) = heading_level_and_text(line) {
        return Some((level, text, false));
    }
    if let Some((level, text)) = after_list_marker(line).and_then(heading_level_and_text) {
        return Some((level, text, false));
    }
    let next = next?.trim();
    if after_list_marker(line).is_none()
        && !next.is_empty()
        && (next.chars().all(|c| c == '=') || next.chars().all(|c| c == '-'))
    {
        let level = if next.starts_with('=') { 1 } else { 2 };
        return Some((level, plain_heading(line.trim()), true));
    }
    None
}

/// Whether a line that follows a task ends it instead of continuing it.
fn ends_continuation(next: &str) -> bool {
    let next = next.trim();
    next.is_empty()
        || next.starts_with("[!")
        || comment_opener(next).is_some()
        || heading_text(next).is_some()
        || thematic_break(next)
        || next.starts_with('|')
        || non_continuation_line(next)
        || after_list_marker(next).is_some()
        || logseq_property(next)
        || logseq_planning(next)
        || org_block_marker(next).is_some()
        || code_fence(next).is_some()
        || super::ideas::starts_like_idea(next)
}

/// The first comment opener in `rest` that is not inside inline code, as its
/// byte offset, the opener and its closing mark. A code span opens with a run
/// of backticks and closes with a run of the same length on the same line; an
/// unmatched run is literal text, so a comment after it still opens.
fn comment_opener(rest: &str) -> Option<(usize, &'static str, &'static str)> {
    let bytes = rest.as_bytes();
    let mut at = 0;
    while at < bytes.len() {
        // An escaped backtick opens no code span, and an escaped backslash escapes
        // nothing: only an odd number of backslashes before a backtick leaves it escaped.
        if bytes[at] == b'\\' && matches!(bytes.get(at + 1), Some(b'`' | b'\\')) {
            at += 2;
            continue;
        }
        if bytes[at] == b'`' {
            let width = bytes[at..].iter().take_while(|&&b| b == b'`').count();
            let mut scan = at + width;
            let mut closed = None;
            while scan < bytes.len() {
                if bytes[scan] == b'`' {
                    let run = bytes[scan..].iter().take_while(|&&b| b == b'`').count();
                    if run == width {
                        closed = Some(scan + run);
                        break;
                    }
                    scan += run;
                } else {
                    scan += rest[scan..].chars().next().map_or(1, char::len_utf8);
                }
            }
            at = closed.unwrap_or(at + width);
            continue;
        }
        for (start, close) in [("%%", "%%"), ("<!--", "-->")] {
            if rest[at..].starts_with(start) {
                return Some((at, start, close));
            }
        }
        at += rest[at..].chars().next().map_or(1, char::len_utf8);
    }
    None
}

/// The text of `line` outside comments, and the comment still open at its end:
/// Obsidian's `%% ... %%` and HTML's `<!-- ... -->`, which may span lines.
/// Nothing in a comment is shown in the note, so nothing in it is an idea.
fn outside_comments(line: &str, mut open: Option<&'static str>) -> (String, Option<&'static str>) {
    let mut out = String::new();
    let mut rest = line;
    loop {
        if let Some(close) = open {
            let Some(end) = rest.find(close) else {
                return (out, open);
            };
            rest = &rest[end + close.len()..];
            open = None;
            continue;
        }
        let Some((at, start, close)) = comment_opener(rest) else {
            out.push_str(rest);
            return (out, None);
        };
        out.push_str(&rest[..at]);
        rest = &rest[at + start.len()..];
        open = Some(close);
    }
}

/// What follows a Logseq task marker from `markers` (`TODO Write the post`): the
/// marker in capitals, as Logseq writes it, then a space.
fn logseq_marker<'a>(rest: &'a str, markers: &[&str]) -> Option<&'a str> {
    markers.iter().find_map(|m| {
        rest.strip_prefix(m)
            .filter(|after| after.starts_with([' ', '\t']))
    })
}

/// The text of an open Logseq task: a block that starts with `TODO`, `DOING`,
/// `LATER`, `NOW`, `WAITING`, `WAIT`, `STARTED` or `IN-PROGRESS`, the markers
/// Logseq gives a task until it is `DONE` or `CANCELED`.
fn logseq_open_task(rest: &str) -> Option<&str> {
    logseq_marker(
        rest,
        &[
            "TODO",
            "DOING",
            "LATER",
            "NOW",
            "WAITING",
            "WAIT",
            "STARTED",
            "IN-PROGRESS",
        ],
    )
    .map(without_priority)
}

/// `task` without a Logseq priority like `[#A]` right at its start.
fn without_priority(task: &str) -> &str {
    let task = task.trim_start();
    let mut chars = task.chars();
    if chars.next() == Some('[')
        && chars.next() == Some('#')
        && chars.next().is_some_and(|c| c.is_ascii_uppercase())
        && chars.next() == Some(']')
    {
        let after = chars.as_str();
        if after.is_empty() || after.starts_with([' ', '\t']) {
            return after.trim_start();
        }
    }
    task
}

#[cfg(test)]
mod tests;
