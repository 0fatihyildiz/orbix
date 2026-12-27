//! The night's event stream: every step is appended to `events.jsonl` in the
//! night folder, with a stable schema, so `replay` and `serve` can read a night
//! back and the morning report can be rebuilt. Nothing is ever rewritten.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};
use time::OffsetDateTime;

use super::util;

/// The kinds an event can have. A reader that meets another kind shows it as
/// a plain line, so a newer Orbix never breaks an older `replay`.
pub(crate) mod kind {
    pub(crate) const START: &str = "start";
    pub(crate) const AGENT: &str = "agent";
    pub(crate) const MINED: &str = "mined";
    pub(crate) const NOTE: &str = "note";
    pub(crate) const PICKED: &str = "picked";
    pub(crate) const PHASE: &str = "phase";
    pub(crate) const MADE: &str = "made";
    pub(crate) const LIMIT: &str = "limit";
    pub(crate) const HANDOFF: &str = "handoff";
    pub(crate) const BACK: &str = "back";
    pub(crate) const SAVED: &str = "saved";
    pub(crate) const DONE: &str = "done";
    pub(crate) const FAIL: &str = "fail";
    pub(crate) const RETIRE: &str = "retire";
    pub(crate) const IDLE: &str = "idle";
    pub(crate) const END: &str = "end";
    pub(crate) const EMPTY: &str = "empty";
}

/// One line of `events.jsonl`. `t` is RFC 3339 in the machine's offset; the
/// empty `agent` and `task` are kept, so every line has the same five fields.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Event {
    pub t: String,
    pub kind: String,
    #[serde(default)]
    pub agent: String,
    #[serde(default)]
    pub task: String,
    #[serde(default)]
    pub msg: String,
}

impl Event {
    pub(crate) fn now(kind: &str, agent: &str, task: &str, msg: &str, at: OffsetDateTime) -> Event {
        Event {
            t: at
                .format(&time::format_description::well_known::Rfc3339)
                .unwrap_or_else(|_| util::ymd(at)),
            kind: kind.to_string(),
            agent: agent.to_string(),
            task: task.to_string(),
            msg: msg.to_string(),
        }
    }

    /// `HH:MM` as written in `t`, without parsing it: the clock time sits at
    /// the same place in every RFC 3339 stamp.
    pub(crate) fn clock(&self) -> &str {
        self.t.get(11..16).unwrap_or("")
    }
}

/// The callback that sees every event as it happens, in addition to the file.
type Sink = Box<dyn FnMut(&Event) + Send>;

/// Where the night's events go, and who else is told: the file, and a sink
/// that prints each event as it happens.
pub(crate) struct Log {
    file: Mutex<Option<File>>,
    sink: Mutex<Sink>,
}

impl Log {
    /// Appends to `path` (created if needed); a file that cannot be opened is
    /// not fatal, the night still runs and the sink still sees every event.
    pub(crate) fn open(path: &Path, sink: impl FnMut(&Event) + Send + 'static) -> Log {
        let file = OpenOptions::new().create(true).append(true).open(path).ok();
        Log {
            file: Mutex::new(file),
            sink: Mutex::new(Box::new(sink)),
        }
    }

    pub(crate) fn emit(&self, kind: &str, agent: &str, task: &str, msg: &str, at: OffsetDateTime) {
        let event = Event::now(kind, agent, task, msg, at);
        let line = serde_json::to_string(&event).ok();
        if let (Ok(mut handle), Some(line)) = (self.file.lock(), line) {
            if let Some(file) = handle.as_mut() {
                let _ = writeln!(file, "{line}");
            }
        }
        if let Ok(mut sink) = self.sink.lock() {
            sink(&event);
        }
    }
}

/// Most of `events.jsonl` read at once: a night of events is a few hundred
/// lines, and a reader must not load a runaway file whole.
pub(crate) const MAX_EVENTS_BYTES: u64 = 16 * 1024 * 1024;

/// The events in `path`, in order; lines that are not events are skipped.
pub(crate) fn read(path: &Path) -> Vec<Event> {
    let Some(text) = util::read_text_capped(path, MAX_EVENTS_BYTES) else {
        return Vec::new();
    };
    text.lines()
        .filter_map(|l| serde_json::from_str(l).ok())
        .collect()
}

/// The event files of every night under `out`, oldest first: the folders that
/// hold an `events.jsonl`, by the time it was last written.
pub(crate) fn nights(out: &Path) -> Vec<PathBuf> {
    let Ok(entries) = std::fs::read_dir(out) else {
        return Vec::new();
    };
    let mut nights: Vec<(OffsetDateTime, PathBuf)> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.join("events.jsonl").is_file())
        .filter_map(|p| Some((util::mtime(&p.join("events.jsonl"))?, p)))
        .collect();
    nights.sort_by_key(|(at, _)| *at);
    nights.into_iter().map(|(_, p)| p).collect()
}

/// Whether the night in `dir` has ended: it logged an `end` or `empty` event.
pub(crate) fn ended(dir: &Path) -> bool {
    read(&dir.join("events.jsonl"))
        .iter()
        .any(|e| matches!(e.kind.as_str(), "end" | "empty"))
}

/// The condensed, deterministic view `replay` prints: one line per event,
/// its clock time, kind, agent, task, and message, two spaces apart, with the
/// empty ones left out.
pub(crate) fn condensed(events: &[Event]) -> String {
    let mut out = String::new();
    for e in events {
        out.push_str(&line(e));
        out.push('\n');
    }
    out
}

/// One event as the night prints it while it runs: its clock time, kind, agent,
/// task, and message, two spaces apart, with the empty ones left out.
pub(crate) fn line(e: &Event) -> String {
    let mut parts = vec![e.clock().to_string(), e.kind.clone()];
    for part in [&e.agent, &e.task, &e.msg] {
        if !part.is_empty() {
            parts.push(part.clone());
        }
    }
    parts.join("  ")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::night::util::testutil::TempDir;

    fn at(hour: u8, minute: u8) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
            .replace_year(2026)
            .unwrap()
            .replace_month(time::Month::December)
            .unwrap()
            .replace_day(27)
            .unwrap()
            .replace_time(time::Time::from_hms(hour, minute, 0).unwrap())
    }

    #[test]
    fn events_are_appended_with_a_stable_shape_and_read_back() {
        let root = TempDir::new("events");
        let path = root.path().join("events.jsonl");
        let seen = std::sync::Arc::new(Mutex::new(Vec::new()));
        let sink = std::sync::Arc::clone(&seen);
        let log = Log::open(&path, move |e| sink.lock().unwrap().push(e.clone()));
        log.emit(kind::START, "", "", "23:41 → 07:30", at(23, 41));
        log.emit(
            kind::PHASE,
            "claude",
            "grok-adapter",
            "grilling · 7h left",
            at(23, 42),
        );
        log.emit(
            kind::LIMIT,
            "claude",
            "grok-adapter",
            "back at 01:30",
            at(2, 14),
        );
        let text = std::fs::read_to_string(&path).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3);
        assert_eq!(
            lines[0],
            r#"{"t":"2026-12-27T23:41:00Z","kind":"start","agent":"","task":"","msg":"23:41 → 07:30"}"#
        );
        assert_eq!(seen.lock().unwrap().len(), 3);
        let events = read(&path);
        assert_eq!(events.len(), 3);
        assert_eq!(events[1].agent, "claude");
        assert_eq!(events[1].task, "grok-adapter");
        assert_eq!(events[1].clock(), "23:42");
        // A reader skips what is not an event and ignores fields it does not know.
        std::fs::write(
            &path,
            "garbage\n{\"t\":\"2026-12-27T23:41:00Z\",\"kind\":\"start\",\"extra\":1}\n",
        )
        .unwrap();
        let events = read(&path);
        assert_eq!(
            events,
            vec![Event {
                t: "2026-12-27T23:41:00Z".into(),
                kind: "start".into(),
                agent: String::new(),
                task: String::new(),
                msg: String::new(),
            }]
        );
        assert!(read(&root.path().join("none")).is_empty());
    }

    #[test]
    fn replay_is_condensed_and_deterministic() {
        let events = vec![
            Event::now(kind::START, "", "", "23:41 → 07:30", at(23, 41)),
            Event::now(kind::AGENT, "claude", "", "65% left", at(23, 41)),
            Event::now(kind::HANDOFF, "codex", "grok-adapter", "", at(2, 14)),
        ];
        assert_eq!(
            condensed(&events),
            "23:41  start  23:41 → 07:30\n\
             23:41  agent  claude  65% left\n\
             02:14  handoff  codex  grok-adapter\n"
        );
        assert_eq!(condensed(&[]), "");
    }

    #[test]
    fn nights_are_listed_oldest_first_and_an_ended_night_is_known() {
        let root = TempDir::new("nights");
        for name in ["2026-12-27", "2026-12-26"] {
            std::fs::create_dir_all(root.path().join(name)).unwrap();
            std::fs::write(root.path().join(name).join("events.jsonl"), "").unwrap();
        }
        std::fs::create_dir_all(root.path().join("not-a-night")).unwrap();
        let listed = nights(root.path());
        assert_eq!(listed.len(), 2);
        assert!(listed.iter().any(|p| p.ends_with("2026-12-26")));
        assert!(!ended(&root.path().join("2026-12-27")));
        std::fs::write(
            root.path().join("2026-12-27/events.jsonl"),
            "{\"t\":\"2026-12-27T07:30:00Z\",\"kind\":\"end\",\"msg\":\"2 done\"}\n",
        )
        .unwrap();
        assert!(ended(&root.path().join("2026-12-27")));
        assert!(nights(&root.path().join("missing")).is_empty());
    }
}
