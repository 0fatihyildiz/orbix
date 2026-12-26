//! Agent sessions: what the user asked Claude Code, Codex, Gemini CLI, and the
//! others in the last `days`, from their session files (one JSON record per
//! line, or one JSON document), and how each session ended. Only what the user
//! typed counts: tool output, injected reminders, and scripted runs do not.

use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};

use serde_json::Value;
use time::OffsetDateTime;

use super::{Context, Item};
use crate::night::agents::Agent;
use crate::night::util;

#[derive(Debug, Default)]
pub(crate) struct Session {
    /// A run Orbix or another tool started: its prompts are not the user's ideas.
    pub scripted: bool,
    pub users: Vec<String>,
    pub last_assistant: Option<String>,
    pub cwd: Option<PathBuf>,
}

#[derive(PartialEq, Clone, Copy)]
enum Role {
    User,
    Assistant,
}

/// The ideas in `agent`'s sessions from the last `days`, and how many session
/// files they came from.
pub(crate) fn read_agent(agent: &Agent, ctx: &Context<'_>) -> (Vec<Item>, usize) {
    let mut items = Vec::new();
    let mut files = 0usize;
    for dir in &agent.sessions {
        let root = util::expand(&dir.dir);
        if !root.is_dir() {
            continue;
        }
        for path in util::walk(&root, 7, util::MAX_WALK_FILES, &|_, _| false) {
            let ext_ok = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| dir.exts.iter().any(|x| x == &e));
            if !ext_ok {
                continue;
            }
            // Folder filters like "/chats/" are written with `/`; Windows paths use `\`.
            let shown = if cfg!(windows) {
                path.to_string_lossy().replace('\\', "/")
            } else {
                path.to_string_lossy().into_owned()
            };
            if shown.contains("/subagents/") {
                continue;
            }
            if dir
                .contains
                .as_ref()
                .is_some_and(|needle| !shown.contains(needle.as_str()))
            {
                continue;
            }
            // Gemini CLI keeps a subagent's chat in a folder named after its parent
            // session, inside `chats/`. Its user turns are prompts the main agent wrote.
            if dir.contains.as_deref() == Some("/chats/")
                && shown
                    .rsplit_once("/chats/")
                    .is_some_and(|(_, rest)| rest.contains('/'))
            {
                continue;
            }
            if !util::modified_within(&path, ctx.days) {
                continue;
            }
            let Some(session) = read_file(&path) else {
                continue;
            };
            if session
                .cwd
                .as_deref()
                .is_some_and(|c| c.starts_with(&ctx.skip_under))
            {
                continue;
            }
            files += 1;
            let when = util::mtime(&path).unwrap_or(ctx.now);
            items.extend(session_items(
                &agent.name,
                &util::tilde(&path),
                when,
                &session,
            ));
        }
    }
    (items, files)
}

fn session_items(agent: &str, location: &str, when: OffsetDateTime, s: &Session) -> Vec<Item> {
    let repo = s.cwd.as_deref().and_then(super::git_root);
    let source = format!("{agent} session");
    let mut out = Vec::new();
    for (n, text) in s.users.iter().enumerate() {
        let weight = crate::night::ideas::marker_weight(text);
        // The first thing the user asked for is always an idea of theirs; a later
        // turn only when it reads like one.
        if n == 0 {
            out.push(Item {
                source: source.clone(),
                location: location.to_string(),
                text: util::cut(text, 600),
                when,
                repo: repo.clone(),
                weight: weight.max(1.0),
                ended_with: s.last_assistant.as_deref().map(|t| util::cut(t, 240)),
            });
        } else if weight >= 2.0 && text.chars().count() >= 40 {
            out.push(Item {
                source: source.clone(),
                location: location.to_string(),
                text: util::cut(text, 600),
                when,
                repo: repo.clone(),
                weight,
                ended_with: None,
            });
        }
    }
    out
}

/// The session in a JSON, JSONL, or plain-line file: every user message and the
/// last assistant message, wherever they sit in the records. `None` when the
/// user said nothing or the run was scripted.
pub(crate) fn read_file(path: &Path) -> Option<Session> {
    let mut session = Session::default();
    match path.extension().and_then(|e| e.to_str()) {
        Some("json") => {
            let text = util::read_text_capped(path, 30 * 1024 * 1024)?;
            let value: Value = serde_json::from_str(&text).ok()?;
            absorb(&value, &mut session, 0);
        }
        _ => {
            let file = std::fs::File::open(path).ok()?;
            for line in BufReader::new(file).split(b'\n').map_while(Result::ok) {
                if line.len() > 2 * 1024 * 1024 {
                    continue;
                }
                absorb_line(&String::from_utf8_lossy(&line), &mut session);
            }
        }
    }
    (!session.users.is_empty() && !session.scripted).then_some(session)
}

fn absorb_line(line: &str, session: &mut Session) {
    let interesting = line.contains("\"user\"")
        || line.contains("\"assistant\"")
        || line.contains("\"gemini\"")
        || line.contains("\"model\"")
        || line.contains("\"USER_INPUT\"")
        || line.contains("\"PLANNER_RESPONSE\"")
        || line.contains("\"session_meta\"")
        || (session.cwd.is_none()
            && (line.contains("\"cwd\"") || line.contains("\"working_dir\"")));
    if !interesting || line.contains("\"isSidechain\":true") {
        return;
    }
    if line.contains("\"entrypoint\":\"sdk") {
        session.scripted = true;
        return;
    }
    let Ok(value) = serde_json::from_str::<Value>(line) else {
        return;
    };
    if value["type"] == "session_meta" && value["payload"]["source"]["subagent"].is_object() {
        session.scripted = true;
        return;
    }
    // Codex writes a `compacted` line when it compacts a session, and its
    // `replacement_history` repeats the turns the file already holds. Claude Code writes the
    // request it sent to the API as an `api-request-blob` line, which repeats them too.
    if matches!(
        value.get("type").and_then(Value::as_str),
        Some("compacted" | "api-request-blob")
    ) {
        return;
    }
    let cwd = find_str(&value, "cwd", 0).or_else(|| {
        // Agy names the folder `working_dir` on its user lines.
        value
            .get("working_dir")
            .and_then(Value::as_str)
            .filter(|d| !d.is_empty())
    });
    if let Some(cwd) = cwd.filter(|_| session.cwd.is_none()) {
        session.cwd = Some(PathBuf::from(cwd));
    }
    // Claude Code marks the user lines it writes itself with `isMeta`: skill and slash
    // command bodies, hook feedback, system reminders, image placeholders and notices from
    // other sessions. None of them is something the user asked for.
    if value.get("isMeta") == Some(&Value::Bool(true)) {
        let mut injected = Session::default();
        absorb(&value, &mut injected, 0);
        session.scripted |= injected.scripted;
        return;
    }
    absorb(&value, session, 0);
}

fn find_str<'a>(value: &'a Value, key: &str, depth: usize) -> Option<&'a str> {
    if depth > 3 {
        return None;
    }
    match value {
        Value::Object(map) => map
            .get(key)
            .and_then(Value::as_str)
            .or_else(|| map.values().find_map(|v| find_str(v, key, depth + 1))),
        _ => None,
    }
}

fn role_of(map: &serde_json::Map<String, Value>) -> Option<Role> {
    for key in ["role", "type", "author", "speaker"] {
        if let Some(r) = map.get(key).and_then(Value::as_str) {
            match r {
                "user" | "human" | "USER_INPUT" => return Some(Role::User),
                "assistant" | "gemini" | "model" | "ai" | "bot" | "PLANNER_RESPONSE" => {
                    return Some(Role::Assistant);
                }
                _ => {}
            }
        }
    }
    None
}

fn absorb(value: &Value, session: &mut Session, depth: usize) {
    if depth > 8 {
        return;
    }
    match value {
        Value::Object(map) => {
            if let Some(role) = role_of(map) {
                let inner_message = map
                    .get("message")
                    .and_then(Value::as_object)
                    .filter(|inner| role_of(inner).is_some());
                if inner_message.is_some() {
                    absorb(&map["message"], session, depth + 1);
                    return;
                }
                // Agy wraps the text in a `message` object with no role of its own.
                let raw_text = if inner_message.is_some() {
                    text_of(map)
                } else {
                    map.get("message")
                        .and_then(Value::as_object)
                        .map_or_else(|| text_of(map), text_of)
                };
                let is_agy_user = map.get("type").and_then(Value::as_str) == Some("USER_INPUT");
                let text = if is_agy_user {
                    unwrap_user_request(&raw_text)
                } else {
                    raw_text.as_str()
                };
                if role == Role::User
                    && (text.contains("[SCHEDULED TASK")
                        || text.contains("Rules for this unattended run")
                        || text.contains("You are choosing work for an unattended overnight run"))
                {
                    session.scripted = true;
                }
                let clean = clean_text(text);
                if !clean.is_empty() {
                    match role {
                        Role::User => {
                            if session.users.len() < 200 && session.users.last() != Some(&clean) {
                                session.users.push(clean);
                            }
                        }
                        Role::Assistant => session.last_assistant = Some(clean),
                    }
                }
                return;
            }
            for v in map.values() {
                absorb(v, session, depth + 1);
            }
        }
        Value::Array(items) => {
            for v in items {
                absorb(v, session, depth + 1);
            }
        }
        _ => {}
    }
}

fn text_of(map: &serde_json::Map<String, Value>) -> String {
    for key in ["content", "text", "message", "parts"] {
        match map.get(key) {
            Some(Value::String(s)) => return s.clone(),
            Some(Value::Array(parts)) => {
                let texts: Vec<&str> = parts
                    .iter()
                    .filter(|p| {
                        let kind = p.get("type").and_then(Value::as_str).unwrap_or("text");
                        matches!(kind, "text" | "input_text" | "output_text")
                    })
                    .filter_map(|p| p.get("text").and_then(Value::as_str))
                    .collect();
                if !texts.is_empty() {
                    return texts.join("\n");
                }
            }
            _ => {}
        }
    }
    String::new()
}

const RELAYED: &str = "The user sent a new message while you were working:";
const RELAYED_END: &str = "This is how Claude Code surfaces";

fn unwrap_user_request(text: &str) -> &str {
    const OPEN: &str = "<USER_REQUEST>";
    const CLOSE: &str = "</USER_REQUEST>";
    let inner = text.find(OPEN).and_then(|start| {
        text[start + OPEN.len()..]
            .find(CLOSE)
            .map(|end| (start, end))
    });
    if let Some((start, end)) = inner {
        return &text[start + OPEN.len()..start + OPEN.len() + end];
    }
    text
}

/// What the user typed, without the text a tool injected around it and without
/// the lines Claude Code and Codex write as the user.
pub(crate) fn clean_text(text: &str) -> String {
    let mut stripped = strip_tagged_blocks(text);
    if let Some(i) = stripped.find(RELAYED) {
        stripped = stripped[i + RELAYED.len()..].to_string();
        if let Some(end) = stripped.find(RELAYED_END) {
            stripped.truncate(end);
        }
    }
    let trimmed = stripped.trim();
    let noise = [
        "[Request interrupted",
        "[SCHEDULED TASK",
        "Caveat: The messages below",
        "This session is being continued",
        "Base directory for this skill",
        "The summarized conversation",
        "Your response above was cut off",
        "Tool loaded",
        // Codex writes a repository's AGENTS.md into the session as a user message.
        "# AGENTS.md instructions for ",
    ];
    if trimmed.chars().count() < 16 || noise.iter().any(|n| trimmed.starts_with(n)) {
        return String::new();
    }
    trimmed.chars().take(3000).collect()
}

/// `text` without the tagged blocks tools inject into it, like
/// `<system-reminder>...</system-reminder>`: the tags and everything between
/// them. A tag with no closing tag is left as text.
pub(crate) fn strip_tagged_blocks(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(start) = rest.find('<') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        let name_end = after
            .find(|c: char| !(c.is_ascii_alphanumeric() || c == '-' || c == '_'))
            .unwrap_or(after.len());
        if name_end == 0 {
            out.push('<');
            rest = after;
            continue;
        }
        let name = &after[..name_end];
        let tail = &after[name_end..];
        if !tail.starts_with(['>', ' ', '\n', '/']) {
            out.push('<');
            rest = after;
            continue;
        }
        let Some(open_end) = tail.find('>') else {
            out.push('<');
            rest = after;
            continue;
        };
        let self_closing = tail[..open_end].trim_end().ends_with('/');
        let body = &tail[open_end + 1..];
        if self_closing {
            rest = body;
            continue;
        }
        let close = format!("</{name}>");
        match body.find(&close) {
            Some(end) => rest = &body[end + close.len()..],
            None => {
                out.push('<');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    out
}

#[cfg(test)]
mod tests {
    use time::Month;

    use super::*;
    use crate::night::util::testutil::TempDir;

    fn at() -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
            .replace_year(2026)
            .unwrap()
            .replace_month(Month::December)
            .unwrap()
            .replace_day(8)
            .unwrap()
    }

    fn write(root: &TempDir, name: &str, body: &str) -> PathBuf {
        let path = root.path().join(name);
        std::fs::write(&path, body).unwrap();
        path
    }

    #[test]
    fn claude_and_codex_sessions_yield_what_the_user_asked() {
        let root = TempDir::new("sessions");
        let claude = write(
            &root,
            "claude.jsonl",
            &[
                r#"{"type":"user","timestamp":"2026-12-07T10:00:00.000Z","cwd":"/home/me/code/app","message":{"role":"user","content":"Add a menu bar app that shows the tokens left"}}"#,
                r#"{"type":"user","timestamp":"2026-12-07T10:01:00.000Z","isMeta":true,"message":{"role":"user","content":"<system-reminder>Base directory for this skill: /skills</system-reminder>"}}"#,
                r#"{"type":"assistant","timestamp":"2026-12-07T10:02:00.000Z","message":{"role":"assistant","model":"claude-sonnet-4","content":[{"type":"text","text":"Done, the menu bar app is in src/menubar."}]}}"#,
                r#"{"type":"user","timestamp":"2026-12-07T10:03:00.000Z","message":{"role":"user","content":"<system-reminder>this is a reminder</system-reminder>we should build a grok adapter later and maybe a tray icon too"}}"#,
                r#"{"type":"user","timestamp":"2026-12-07T10:04:00.000Z","message":{"role":"user","content":"[Request interrupted by user]"}}"#,
                r#"{"type":"user","timestamp":"2026-12-07T10:05:00.000Z","message":{"role":"user","content":"ok"}}"#,
            ]
            .join("\n"),
        );
        let session = read_file(&claude).unwrap();
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/home/me/code/app")));
        assert_eq!(session.users.len(), 2);
        assert_eq!(
            session.users[0],
            "Add a menu bar app that shows the tokens left"
        );
        assert_eq!(
            session.users[1],
            "we should build a grok adapter later and maybe a tray icon too"
        );
        assert!(session
            .last_assistant
            .as_deref()
            .unwrap()
            .starts_with("Done, the menu bar"));
        let items = session_items("claude", "~/x", at(), &session);
        assert_eq!(items.len(), 2);
        assert_eq!(items[0].weight, 1.0);
        assert!(items[1].weight >= 2.0);

        let codex = write(
            &root,
            "codex.jsonl",
            &[
                r#"{"timestamp":"2026-12-07T10:00:00Z","type":"session_meta","payload":{"id":"s1","cwd":"/home/me/code/web","source":"cli"}}"#,
                r##"{"timestamp":"2026-12-07T10:00:01Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"# AGENTS.md instructions for /home/me/code/web\n\nbe nice"}]}}"##,
                r#"{"timestamp":"2026-12-07T10:00:02Z","type":"response_item","payload":{"type":"message","role":"user","content":[{"type":"input_text","text":"TODO: research how every coding agent reports its usage limits"}]}}"#,
                r#"{"timestamp":"2026-12-07T10:00:03Z","type":"compacted","payload":{"replacement_history":[{"role":"user","content":"repeated"}]}}"#,
            ]
            .join("\n"),
        );
        let session = read_file(&codex).unwrap();
        assert_eq!(
            session.users,
            ["TODO: research how every coding agent reports its usage limits"]
        );

        // A subagent or SDK run is not the user's.
        let subagent = write(
            &root,
            "subagent.jsonl",
            &[r#"{"type":"session_meta","payload":{"source":{"subagent":{"name":"x"}}}}"#, r#"{"type":"user","message":{"role":"user","content":"a prompt of the subagent, long enough"}}"#].join("\n"),
        );
        assert!(read_file(&subagent).is_none());
        let sdk = write(
            &root,
            "sdk.jsonl",
            r#"{"type":"user","entrypoint":"sdk","message":{"role":"user","content":"an sdk prompt, long enough to count"}}"#,
        );
        assert!(read_file(&sdk).is_none());
        // A file with no user text.
        assert!(read_file(&write(
            &root,
            "empty.jsonl",
            r#"{"type":"assistant","message":{"role":"assistant","content":"hi"}}"#
        ))
        .is_none());
    }

    #[test]
    fn gemini_and_agy_formats_are_read() {
        let root = TempDir::new("sessions-gemini");
        let gemini = write(
            &root,
            "chat.json",
            r#"{"messages":[{"id":"1","type":"user","timestamp":"2026-12-07T10:00:00Z","content":"Idea: a menu bar app that shows the tokens left"},{"id":"2","type":"gemini","timestamp":"2026-12-07T10:00:01Z","content":"ok"}]}"#,
        );
        let session = read_file(&gemini).unwrap();
        assert_eq!(
            session.users,
            ["Idea: a menu bar app that shows the tokens left"]
        );
        let agy = write(
            &root,
            "transcript.jsonl",
            r#"{"type":"USER_INPUT","timestamp":1765105200000,"message":{"content":"<USER_REQUEST>Next: add a dark mode to the settings pane</USER_REQUEST>"},"working_dir":"/repo"}"#,
        );
        let session = read_file(&agy).unwrap();
        assert_eq!(
            session.users,
            ["Next: add a dark mode to the settings pane"]
        );
        assert_eq!(session.cwd.as_deref(), Some(Path::new("/repo")));
        // A scripted run is not the user's idea.
        let scheduled = write(
            &root,
            "scheduled.jsonl",
            r#"{"type":"user","message":{"role":"user","content":"[SCHEDULED TASK] run the nightly cleanup now please"}}"#,
        );
        assert!(read_file(&scheduled).is_none());
    }

    #[test]
    fn clean_text_and_tagged_blocks() {
        assert_eq!(
            clean_text("Let's <system-reminder>ignore this</system-reminder> add a tray icon"),
            "Let's  add a tray icon"
        );
        assert_eq!(strip_tagged_blocks("<b>bold</b> text"), " text");
        assert_eq!(strip_tagged_blocks("<img src='x'/> ok"), " ok");
        assert_eq!(
            strip_tagged_blocks("a < b and <unclosed"),
            "a < b and <unclosed"
        );
        assert_eq!(
            strip_tagged_blocks(
                "<task-notification><status>done</status></task-notification>after"
            ),
            "after"
        );
        assert_eq!(
            clean_text("The user sent a new message while you were working: add a tray icon that shows the tokens left\nThis is how Claude Code surfaces"),
            "add a tray icon that shows the tokens left"
        );
        assert_eq!(
            clean_text("The user sent a new message while you were working: ok"),
            ""
        );
        assert_eq!(clean_text("too short"), "");
        assert_eq!(clean_text("Caveat: The messages below were generated by the user while running local commands"), "");
    }

    #[test]
    fn read_agent_filters_by_days_folder_and_the_night_folder() {
        let root = TempDir::new("read-agent");
        std::fs::create_dir_all(root.path().join("chats/abc/child")).unwrap();
        write(
            &root,
            "chats/session.jsonl",
            r#"{"type":"user","message":{"role":"user","content":"Add a menu bar app that shows the tokens left"}}"#,
        );
        write(
            &root,
            "chats/abc/child/session.jsonl",
            r#"{"type":"user","message":{"role":"user","content":"a subagent chat prompt, long enough to read"}}"#,
        );
        std::fs::create_dir_all(root.path().join("other")).unwrap();
        write(
            &root,
            "other/session.json",
            r#"{"messages":[{"type":"user","content":"not under chats, long enough"}]}"#,
        );
        let mut agent = crate::night::agents::extra_session_readers().remove(0);
        agent.name = "gemini".into();
        agent.sessions = vec![crate::night::agents::SessionDir {
            dir: root.path().join("chats").display().to_string(),
            exts: vec!["jsonl".into()],
            contains: Some("/chats/".into()),
        }];
        let ctx = Context {
            sources: &crate::config::NightSourcesConfig::default(),
            home: root.path().to_path_buf(),
            config_dir: root.path().to_path_buf(),
            now: at(),
            days: 21,
            skip_under: root.path().join("night"),
        };
        let (items, files) = read_agent(&agent, &ctx);
        assert_eq!(files, 1);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].source, "gemini session");
        assert!(items[0].location.ends_with("chats/session.jsonl"));
        // A session that ran in the night folder is Orbix's own.
        write(
            &root,
            "chats/night.jsonl",
            &format!(
                r#"{{"type":"user","cwd":"{}","message":{{"role":"user","content":"a prompt of the night itself, long enough"}}}}"#,
                root.path().join("night/task").display()
            ),
        );
        let ctx = Context {
            skip_under: root.path().join("night"),
            ..ctx
        };
        let (items, files) = read_agent(&agent, &ctx);
        assert_eq!(files, 1);
        assert_eq!(items.len(), 1);
    }
}
