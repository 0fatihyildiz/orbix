//! The morning report: `REPORT.md` in the night folder, rewritten after every
//! change so it is there even when a night ends early. It says what was picked
//! and why, which answers the agents guessed, what got done and where, and how
//! to keep, continue, or throw each result away.

use std::io;
use std::path::Path;
use time::OffsetDateTime;

use super::run::AgentState;
use super::tasks::{Status, Task};
use super::util;

fn status_word(task: &Task) -> &'static str {
    match task.status {
        Status::Done => "done",
        Status::Failed => "gave up",
        _ if task.runs == 0 => "not started",
        _ if task.state_file("SPEC.md").is_file() => "in progress",
        _ => "grilled halfway",
    }
}

fn excerpt(path: &Path, lines: usize) -> Option<String> {
    let text = std::fs::read_to_string(path).ok()?;
    let excerpt = text
        .lines()
        .skip_while(|line| line.trim().is_empty())
        .take(lines)
        .collect::<Vec<_>>()
        .join("\n");
    (!excerpt.is_empty()).then_some(excerpt)
}

fn strip_marks(line: &str) -> String {
    line.replace("**", "")
        .trim()
        .trim_start_matches(['#', '>', '-', '*', ' '])
        .trim_end_matches(['*', ' '])
        .to_string()
}

/// Where the bracket that ends `text` opens, matching nested brackets.
fn closing_bracket_start(text: &str) -> Option<usize> {
    if !text.ends_with(')') {
        return None;
    }
    let mut depth = 0usize;
    for (i, c) in text.char_indices().rev() {
        match c {
            ')' => depth += 1,
            '(' => {
                depth = depth.checked_sub(1)?;
                if depth == 0 {
                    return Some(i);
                }
            }
            _ => {}
        }
    }
    None
}

fn question_text(line: &str) -> Option<String> {
    let mut t = strip_marks(line);
    // `1. Which stack? (decides the rest)`: a note in brackets after the question mark.
    let note = closing_bracket_start(&t)
        .filter(|open| !t.ends_with('?') && t[..*open].trim_end().ends_with('?'));
    if let Some(open) = note {
        t = strip_marks(t[..open].trim_end());
    }
    if !t.ends_with('?') {
        return None;
    }
    let rest = t.strip_prefix(['Q', 'q']).unwrap_or(&t);
    let digits = rest.trim_start_matches(|c: char| c.is_ascii_digit());
    let t = if digits.len() < rest.len() {
        // `1.`, `1)`, `Q1:`, `1/`, and dashes: `### Q1 — Who is it for?`, `5 - Who pays?`.
        digits.trim_start_matches(['.', ')', ':', '/', '-', '\u{2013}', '\u{2014}', ' '])
    } else {
        t.as_str()
    };
    Some(t.trim().to_string())
}

fn guess_note(line: &str) -> Option<String> {
    // Agents write the mark in many ways: `**Source:** guess`, `*Source:* guess`,
    // `Source: _guess_ — ask …`, and at the end of the answer line
    // (`Svelte. Source: guess`). Emphasis is skipped on both sides of the colon.
    let emphasis = ['*', '_'];
    let t = strip_marks(line);
    let at = t.char_indices().find(|(i, _)| {
        t[*i..]
            .get(..6)
            .is_some_and(|head| head.eq_ignore_ascii_case("source"))
    })?;
    let value = t[at.0 + 6..]
        .trim_start_matches(emphasis)
        .strip_prefix(':')?
        .trim_start_matches(|c: char| emphasis.contains(&c) || c.is_whitespace());
    // The whole first word decides: `guess`, `guessed` or `none`, but not a file such
    // as `guesses.md` or `nonexistent.md`.
    let word_len = value
        .find(|c: char| !c.is_alphanumeric())
        .unwrap_or(value.len());
    let word = value[..word_len].to_lowercase();
    if !matches!(word.as_str(), "guess" | "guessed" | "guesswork" | "none") {
        return None;
    }
    let after = &value[word_len..];
    if after.starts_with(['.', '/']) && after[1..].starts_with(|c: char| c.is_alphanumeric()) {
        return None;
    }
    let unmarked = after.trim_start_matches(emphasis);
    if unmarked.len() < after.len() && unmarked.starts_with(|c: char| c.is_alphanumeric()) {
        return None;
    }
    let marks = [
        '*', '_', '`', ',', ':', ';', '.', '-', '\u{2013}', '\u{2014}',
    ];
    let trimmed = unmarked
        .trim_start_matches(|c: char| marks.contains(&c) || c.is_whitespace())
        .trim_end_matches(|c: char| marks.contains(&c) || c.is_whitespace());
    let note = if let Some(inner) = trimmed.strip_prefix('(').and_then(|s| s.strip_suffix(')')) {
        inner.trim()
    } else {
        trimmed
    };
    Some(note.to_string())
}

/// Answers in a GRILL.md marked `Source: guess`, each with the question it
/// answers and what would settle it.
pub(crate) fn guesses(grill: &str) -> Vec<(Option<String>, String)> {
    let mut found = Vec::new();
    let mut question = None;
    // The open fence's (marker char, run length): a 4-backtick block only ends at 4+
    // backticks with nothing but whitespace after them, and inline ```code``` never
    // opens a fence.
    let mut fence: Option<(char, usize)> = None;
    for line in grill.lines() {
        let trimmed = line.trim_start();
        if let Some((open_ch, open_width)) = fence {
            let run = trimmed.chars().take_while(|&c| c == open_ch).count();
            if run >= open_width && trimmed[run..].trim().is_empty() {
                fence = None;
            }
            continue;
        }
        if let Some(first) = trimmed.chars().next().filter(|&c| c == '`' || c == '~') {
            let run = trimmed.chars().take_while(|&c| c == first).count();
            let rest = &trimmed[run..];
            if run >= 3 && (first == '~' || !rest.contains('`')) {
                fence = Some((first, run));
                continue;
            }
        }
        // A `Source:` line can end in a question of its own (`Source: guess, which stack?`):
        // it is still the source of the answer above, not the next question.
        if let Some(note) = guess_note(line) {
            found.push((question.clone(), note));
        } else if let Some(q) = question_text(line) {
            question = Some(q);
        }
    }
    found
}

const NOTHING_PICKED: &str = "\nNothing was picked tonight. Pin something with `orbix night pin \"...\"` or add ideas to your notes.\n";

/// How the user keeps, continues, or discards a task, as the report lists it.
fn keep_line(task: &Task) -> String {
    let dir = util::tilde(&task.dir);
    match (&task.branch, &task.repo) {
        (Some(branch), Some(repo)) => format!(
            "Keep: `git -C {} log {branch}` and merge it yourself (its checkpoint commits skipped your `pre-commit` and `commit-msg` hooks, so run those checks before you merge) · Continue: `orbix night pin \"continue {dir}\"` · Discard: `git -C {} worktree remove {} && git -C {} branch -D {branch}`, and after your last fix there delete the `.orbix-night/` line from its `.git/info/exclude`",
            repo.display(),
            util::shell_path(repo),
            util::shell_path(&task.dir),
            util::shell_path(repo),
        ),
        _ => format!(
            "Keep: it is already in the folder · Continue: `orbix night pin \"continue {dir}\"` · Discard: delete `{dir}`"
        ),
    }
}

/// Where the report of the night in `dir` is.
pub(crate) fn path(dir: &Path) -> std::path::PathBuf {
    dir.join("REPORT.md")
}

/// Writes `REPORT.md` for the night in `night` and returns its summary line:
/// `2 done, 1 in progress, 14 runs, 3 limits hit · ~/orbix/night/2026-12-27/REPORT.md`.
pub(crate) fn write(
    night: &Path,
    tasks: &[Task],
    agents: &[AgentState],
    start: OffsetDateTime,
    end: OffsetDateTime,
) -> io::Result<String> {
    let done = tasks.iter().filter(|t| t.status == Status::Done).count();
    let progress = tasks
        .iter()
        .filter(|t| t.status == Status::Pending && t.runs > 0)
        .count();
    let gave_up = tasks.iter().filter(|t| t.status == Status::Failed).count();
    // A night where every task gave up must not read like one with nothing to do.
    let gave_up = if gave_up > 0 {
        format!(", {gave_up} gave up")
    } else {
        String::new()
    };
    let runs: u32 = agents.iter().map(|a| a.runs).sum();
    let limits: u32 = agents.iter().map(|a| a.limits).sum();
    let mut s = format!(
        "# orbix night · night of {}\n\n{} → {} · {} · {} · {} · {done} done, {progress} in progress{gave_up}\n\n",
        util::ymd(start),
        format_hm(start),
        format_hm(end),
        util::count(agents.len(), "agent", "agents"),
        util::count(runs as usize, "run", "runs"),
        util::count(limits as usize, "limit hit", "limits hit"),
    );
    let mut guessed = 0;
    let mut section = String::new();
    for task in tasks {
        let Ok(grill) = std::fs::read_to_string(task.state_file("GRILL.md")) else {
            continue;
        };
        let list = guesses(&grill);
        if list.is_empty() {
            continue;
        }
        guessed += list.len();
        section.push_str(&format!(
            "\n{} (`{}`):\n\n",
            task.title,
            util::tilde(&task.state_file("GRILL.md"))
        ));
        for (q, note) in list {
            let q = q.unwrap_or_else(|| "an answer with no question above it".into());
            if note.is_empty() {
                section.push_str(&format!("- {q}\n"));
            } else {
                section.push_str(&format!("- {q} Would settle it: {note}\n"));
            }
        }
    }
    if guessed > 0 {
        s.push_str(&format!(
            "## Guessed answers\n\nNothing in your notes, sessions or files backed {}, so the agent decided on its own. Check {} first.\n{section}\n",
            if guessed == 1 { "this answer" } else { "these answers" },
            if guessed == 1 { "it" } else { "them" },
        ));
    }
    s.push_str("## Agents\n\n| Agent | Runs | Minutes | Limits hit | At the end |\n|---|---|---|---|---|\n");
    for agent in agents {
        let minutes = (agent.worked_seconds + 30) / 60;
        s.push_str(&format!(
            "| {} | {} | {minutes} | {} | {} |\n",
            agent.agent.name,
            agent.runs,
            agent.limits,
            super::run::report_end_state(agent, end)
        ));
    }
    s.push_str("\n## Work\n");
    if tasks.is_empty() {
        s.push_str(NOTHING_PICKED);
    }
    for (n, task) in tasks.iter().enumerate() {
        s.push_str(&format!(
            "\n### {}. {} ({})\n\n",
            n + 1,
            task.title,
            status_word(task)
        ));
        if !task.why.is_empty() {
            s.push_str(&format!("- Why: {}\n", task.why));
        }
        if !task.from.is_empty() {
            s.push_str(&format!("- Came from: {}\n", task.from.join(", ")));
        }
        s.push_str(&format!("- Folder: `{}`\n", util::tilde(&task.dir)));
        if let (Some(branch), Some(repo)) = (&task.branch, &task.repo) {
            s.push_str(&format!(
                "- Branch: `{branch}` in `{}` (local only, nothing pushed)\n",
                util::tilde(repo)
            ));
        }
        if !task.agents.is_empty() {
            s.push_str(&format!(
                "- Worked on by: {} ({})\n",
                task.agents.join(", "),
                util::count(task.runs as usize, "run", "runs")
            ));
        }
        if let Some(summary) = excerpt(&task.state_file("DONE.md"), 20)
            .or_else(|| excerpt(&task.state_file("NOTES.md"), 12))
        {
            s.push('\n');
            for line in summary.lines() {
                s.push_str(&format!("> {}\n", strip_marks(line)));
            }
        }
        s.push('\n');
        s.push_str(&format!("- {}\n", keep_line(task)));
    }
    std::fs::write(path(night), s)?;
    let to_check = if guessed > 0 {
        format!(", {}", util::count(guessed, "guess", "guesses"))
    } else {
        String::new()
    };
    let path = path(night);
    Ok(format!(
        "{done} done, {progress} in progress{gave_up}, {}, {}{to_check} · {}",
        util::count(runs as usize, "run", "runs"),
        util::count(limits as usize, "limit hit", "limits hit"),
        util::tilde(&path)
    ))
}

fn format_hm(at: OffsetDateTime) -> String {
    format!("{:02}:{:02}", at.hour(), at.minute())
}

/// `REPORT.md` of a night folder, if it has one.
pub(crate) fn read(dir: &Path) -> Option<String> {
    util::read_text_capped(&path(dir), 1024 * 1024)
}

#[cfg(test)]
mod tests {
    use time::Month;

    use super::*;

    fn at(hour: u8, minute: u8) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
            .replace_year(2026)
            .unwrap()
            .replace_month(Month::December)
            .unwrap()
            .replace_day(27)
            .unwrap()
            .replace_time(time::Time::from_hms(hour, minute, 0).unwrap())
    }

    #[test]
    fn guessed_answers_are_listed_with_their_questions() {
        let grill = "## Round 1\n\n### 1. Which stack? (decides the rest)\nUse Svelte. **Source:** guess, ask which framework they know\n\n2. Who is it for? \n*Source:* ~/notes/ideas.md\n\n**Source:** _guess_ — ask about the budget\n\n```\nSource: guess inside code\n```\n### 3. Datastore?\nPostgres. `Source: guess`\n";
        let found = guesses(grill);
        assert_eq!(
            found,
            vec![
                (
                    Some("Which stack?".to_string()),
                    "ask which framework they know".to_string()
                ),
                (
                    Some("Who is it for?".to_string()),
                    "ask about the budget".to_string()
                ),
                (Some("Datastore?".to_string()), String::new()),
            ]
        );
        assert!(guesses("# 4. Costs?\nSource: guesses.md").is_empty());
        assert!(guesses("Source: none").len() == 1);
        assert_eq!(
            question_text("### Q1 — Who is it for?").as_deref(),
            Some("Who is it for?")
        );
    }

    #[test]
    fn a_report_lists_agents_work_and_how_to_keep_it() {
        let root = crate::night::util::testutil::TempDir::new("report");
        let night = root.path().join("2026-12-27");
        std::fs::create_dir_all(&night).unwrap();
        let mut done =
            super::super::tasks::pinned("Build a tray icon", "came up twice", &night, &[]);
        super::super::tasks::prepare(&mut done, "2026-12-27", None).unwrap();
        std::fs::write(
            done.state_file("GRILL.md"),
            "1. Which stack?\nSvelte. Source: guess, ask what they know\n",
        )
        .unwrap();
        std::fs::write(
            done.state_file("DONE.md"),
            "**Tray icon** — run `cargo run`\n",
        )
        .unwrap();
        done.status = Status::Done;
        done.runs = 2;
        done.agents = vec!["alpha".into(), "beta".into()];
        let mut stuck =
            super::super::tasks::pinned("Fix the login loop", "pinned", &night, &[done.clone()]);
        super::super::tasks::prepare(&mut stuck, "2026-12-27", None).unwrap();
        std::fs::write(stuck.state_file("SPEC.md"), "# Spec\n").unwrap();
        std::fs::write(
            stuck.state_file("NOTES.md"),
            "# Notes\n- wrote the failing test\n",
        )
        .unwrap();
        stuck.runs = 1;
        let agents = vec![
            AgentState::for_test("alpha", 3, 1, 600, false, false, false, 0),
            AgentState::for_test("beta", 1, 0, 120, true, true, false, 0),
        ];
        let summary = write(
            &night,
            &[done.clone(), stuck.clone()],
            &agents,
            at(23, 41),
            at(7, 30),
        )
        .unwrap();
        assert_eq!(
            summary,
            "1 done, 1 in progress, 4 runs, 1 limit hit, 1 guess · ".to_string()
                + &util::tilde(&night.join("REPORT.md"))
        );
        let text = read(&night).unwrap();
        assert!(text.starts_with("# orbix night · night of 2026-12-27\n\n23:41 → 07:30 · 2 agents · 4 runs · 1 limit hit · 1 done, 1 in progress\n\n## Guessed answers"));
        assert!(
            text.contains("- Which stack? Would settle it: ask what they know"),
            "{text}"
        );
        assert!(guesses("Source: guess").contains(&(None, String::new())));
        assert!(text.contains("| alpha | 3 | 10 | 1 | had budget left |"));
        assert!(text.contains("| beta | 1 | 2 | 0 | kept its morning reserve |"));
        assert!(text.contains("### 1. Build a tray icon (done)"));
        assert!(text.contains("> Tray icon — run `cargo run`"));
        assert!(text.contains("### 2. Fix the login loop (in progress)"));
        assert!(text.contains("> wrote the failing test"));
        assert!(text.contains(&format!(
            "Continue: `orbix night pin \"continue {}\"`",
            util::tilde(&night.join("build-a-tray-icon"))
        )));
        assert!(text.contains("- Why: came up twice"));
        // An empty night still says so.
        let empty = root.path().join("empty");
        std::fs::create_dir_all(&empty).unwrap();
        write(&empty, &[], &[], at(23, 41), at(7, 30)).unwrap();
        assert!(read(&empty).unwrap().contains("Nothing was picked tonight"));
        assert!(read(&root.path().join("none")).is_none());
    }
}
