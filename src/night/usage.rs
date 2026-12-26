//! What is left of each agent's budget, read from the agent itself or from its
//! session files, so a night can plan with it: an agent already at its limit
//! waits for its reset, and the one with the most left picks the work. Where
//! no budget can be read the agent reports nothing and runs until it says stop.

use std::collections::{BTreeMap, HashSet};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde_json::Value;
use time::OffsetDateTime;

use super::agents::{Agent, UsageKind};
use super::clock::Clock;
use super::limits::{self, Matcher};
use super::util;

#[derive(Debug, Clone, Default, PartialEq)]
pub(crate) struct Usage {
    pub left_percent: Option<f64>,
    pub resets_at: Option<OffsetDateTime>,
    pub weekly_left_percent: Option<f64>,
    /// When a limit that was hit lifts, if one was hit and has not lifted.
    pub blocked_until: Option<OffsetDateTime>,
    pub note: Option<String>,
}

impl Usage {
    /// The smaller of the two windows, or the one that is known.
    pub(crate) fn min_left_percent(&self) -> Option<f64> {
        match (self.left_percent, self.weekly_left_percent) {
            (Some(p), Some(w)) => Some(p.min(w)),
            (p, w) => p.or(w),
        }
    }

    pub(crate) fn reports_anything(&self) -> bool {
        self.left_percent.is_some() || self.weekly_left_percent.is_some()
    }
}

/// How long a usage probe's answer is reused, so a long night does not ask
/// the agent every minute.
const PROBE_TTL: Duration = Duration::from_secs(5 * 60);

/// The agent's usage, read the way its kind allows.
pub(crate) fn read(agent: &Agent, clock: &dyn Clock) -> Usage {
    let now = clock.now();
    match agent.usage {
        UsageKind::Claude => claude(agent, now),
        UsageKind::Codex => newest_files(agent, 5, 14)
            .into_iter()
            .find_map(|file| codex_file(&file, now))
            .unwrap_or_default(),
        UsageKind::Agy => agy(agent, now),
        UsageKind::Gemini => gemini(agent, now),
        UsageKind::None => Usage::default(),
    }
}

/// The newest session files of `agent`, modified within `days`.
fn newest_files(agent: &Agent, count: usize, days: u32) -> Vec<PathBuf> {
    let mut files: Vec<(OffsetDateTime, PathBuf)> = Vec::new();
    for dir in &agent.sessions {
        let root = util::expand(&dir.dir);
        if !root.is_dir() {
            continue;
        }
        for path in util::walk(&root, 6, util::MAX_WALK_FILES, &|_, _| false) {
            let ext_ok = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| dir.exts.iter().any(|x| x == e));
            if !ext_ok || !util::modified_within(&path, days) {
                continue;
            }
            if let Some(at) = util::mtime(&path) {
                files.push((at, path));
            }
        }
    }
    files.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    files.into_iter().take(count).map(|(_, p)| p).collect()
}

/// The usage the newest Codex session with a `rate_limits` record states.
pub(crate) fn codex_file(path: &Path, now: OffsetDateTime) -> Option<Usage> {
    let tail = util::read_tail(path, 256 * 1024);
    let line = tail
        .lines()
        .rev()
        .filter(|l| l.contains("\"rate_limits\""))
        .find_map(codex_rate_limits_line)?;
    let window = |key: &str| -> Option<(f64, Option<OffsetDateTime>)> {
        let w = line.get(key)?;
        let used = w.get("used_percent")?.as_f64()?;
        let reset = w
            .get("resets_at")
            .and_then(Value::as_i64)
            .and_then(|s| OffsetDateTime::from_unix_timestamp(s).ok())
            .map(|at| at.to_offset(now.offset()));
        Some((used, reset))
    };
    let mut usage = Usage::default();
    if let Some((used, reset)) = window("primary") {
        let expired = reset.is_some_and(|r| r <= now);
        usage.left_percent = Some(if expired { 100.0 } else { 100.0 - used });
        usage.resets_at = reset.filter(|r| *r > now);
        if !expired && used >= 100.0 {
            usage.blocked_until = reset;
        }
    }
    if let Some((used, reset)) = window("secondary") {
        let expired = reset.is_some_and(|r| r <= now);
        usage.weekly_left_percent = Some(if expired { 100.0 } else { 100.0 - used });
        if !expired && used >= 100.0 {
            usage.blocked_until = reset.max(usage.blocked_until);
        }
    }
    let reached = line
        .get("rate_limit_reached_type")
        .is_some_and(|v| !v.is_null());
    if reached && usage.blocked_until.is_none() {
        usage.blocked_until = usage.resets_at;
    }
    usage.note = Some(format!("from {}", util::tilde(path)));
    Some(usage)
}

fn codex_rate_limits_line(line: &str) -> Option<Value> {
    let value: Value = serde_json::from_str(line).ok()?;
    find_key(&value, "rate_limits")
        .filter(|limits| {
            limits.is_object()
                && ["primary", "secondary"].iter().any(|key| {
                    limits
                        .get(*key)
                        .and_then(|w| w.get("used_percent"))
                        .and_then(Value::as_f64)
                        .is_some()
                })
        })
        .cloned()
}

fn find_key<'a>(value: &'a Value, key: &str) -> Option<&'a Value> {
    match value {
        Value::Object(map) => {
            if let Some(v) = map.get(key) {
                return Some(v);
            }
            map.values().find_map(|v| find_key(v, key))
        }
        Value::Array(items) => items.iter().find_map(|v| find_key(v, key)),
        _ => None,
    }
}

fn claude(agent: &Agent, now: OffsetDateTime) -> Usage {
    let matcher = Matcher::new(&agent.limit_patterns);
    let hit = claude_files(&newest_files(agent, 6, 7), &matcher, now);
    match claude_probe(agent, now) {
        Some(usage) if hit.blocked_until > usage.blocked_until => Usage {
            blocked_until: hit.blocked_until,
            note: hit.note,
            ..usage
        },
        Some(usage) => usage,
        None => hit,
    }
}

fn probe_cache() -> &'static Mutex<BTreeMap<String, (Instant, String)>> {
    static CACHE: OnceLock<Mutex<BTreeMap<String, (Instant, String)>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(BTreeMap::new()))
}

/// Asks Claude Code for its usage with `claude -p /usage`, at most once per
/// `PROBE_TTL` per agent: the probe is itself a small run of the agent.
fn claude_probe(agent: &Agent, now: OffsetDateTime) -> Option<Usage> {
    let bin = agent
        .path
        .as_deref()
        .or_else(|| agent.command.first().map(Path::new))?;
    // Keyed by the binary too: two installs of one agent do not share an answer.
    let key = format!("{}:{}", agent.name, bin.display());
    let cache = probe_cache()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let fresh = cache
        .get(&key)
        .filter(|(at, _)| at.elapsed() < PROBE_TTL)
        .map(|(_, text)| text.clone());
    drop(cache);
    let text = match fresh {
        Some(text) => text,
        None => {
            let mut cmd = Command::new(bin);
            cmd.args(["-p", "/usage", "--output-format", "json"])
                .args(["--safe-mode", "--no-session-persistence"]);
            let text = util::run_capture(&mut cmd, Duration::from_secs(30))
                .filter(|out| out.ok)
                .map(|out| out.stdout)
                .unwrap_or_default();
            probe_cache()
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(key.clone(), (Instant::now(), text.clone()));
            text
        }
    };
    claude_json(&text, now)
}

/// The usage in the JSON reply of `claude -p /usage`, whose `result` reads:
/// `Current session: 65% used (resets 3am)` and `Current week (all models): 80% used`.
pub(crate) fn claude_json(text: &str, now: OffsetDateTime) -> Option<Usage> {
    let value: Value = serde_json::from_str(text).ok()?;
    let report = find_key(&value, "result")?.as_str()?;
    let window = |label: &str| -> Option<(f64, Option<OffsetDateTime>)> {
        let line = report.lines().find_map(|l| l.strip_prefix(label))?;
        let (used, rest) = line.split_once("% used")?;
        let used: f64 = used.trim().parse().ok()?;
        let reset = limits::parse_reset(rest, now);
        let expired = reset.is_some_and(|r| r <= now);
        let left = if expired {
            100.0
        } else {
            (100.0 - used).max(0.0)
        };
        Some((left, reset.filter(|_| !expired)))
    };
    let mut usage = Usage::default();
    if let Some((left, reset)) = window("Current session:") {
        usage.left_percent = Some(left);
        usage.resets_at = reset;
        usage.blocked_until = reset.filter(|_| left <= 0.0);
    }
    if let Some((left, reset)) = window("Current week (all models):") {
        usage.weekly_left_percent = Some(left);
        usage.blocked_until = reset.filter(|_| left <= 0.0).max(usage.blocked_until);
    }
    usage.note = Some("from claude /usage".into());
    usage.reports_anything().then_some(usage)
}

/// How long after a limit a reply in another session can still belong to a
/// request sent before it.
const CLAUDE_IN_FLIGHT_MINUTES: i64 = 10;

/// The latest limit that has not reset in `files`, with the message it was read
/// from. A limit is over once Claude replies in any session.
fn claude_files(files: &[PathBuf], matcher: &Matcher, now: OffsetDateTime) -> Usage {
    let last_reply = files.iter().filter_map(|f| claude_last_reply(f)).max();
    let mut usage = Usage::default();
    for file in files {
        let Some((hit_at, reset, note)) = claude_file(file, matcher, now) else {
            continue;
        };
        let in_flight = last_reply.is_none_or(|reply| {
            i64::try_from((reply - hit_at).whole_seconds()).unwrap_or(i64::MAX)
                <= CLAUDE_IN_FLIGHT_MINUTES * 60
        });
        if in_flight && usage.blocked_until.is_none_or(|latest| reset > latest) {
            usage.blocked_until = Some(reset);
            usage.note = Some(note);
        }
    }
    usage
}

/// When Claude last answered in this session. Claude Code also writes `<synthetic>`
/// assistant rows of its own, which are not answers.
fn claude_last_reply(path: &Path) -> Option<OffsetDateTime> {
    let tail = util::read_tail(path, 256 * 1024);
    tail.lines().rev().take(400).find_map(|line| {
        let value: Value = serde_json::from_str(line).ok()?;
        if value.get("type").and_then(Value::as_str) != Some("assistant")
            || claude_is_error(&value)
            || value.pointer("/message/model").and_then(Value::as_str) == Some("<synthetic>")
        {
            return None;
        }
        claude_time(&value)
    })
}

fn claude_is_error(value: &Value) -> bool {
    value
        .get("isApiErrorMessage")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        || value.get("error").is_some_and(|v| !v.is_null())
}

fn claude_time(value: &Value) -> Option<OffsetDateTime> {
    let text = value.get("timestamp").and_then(Value::as_str)?;
    OffsetDateTime::parse(text, &time::format_description::well_known::Rfc3339).ok()
}

/// The limit this session ended on, if it has not reset: when it was hit, when
/// it resets, and its message.
fn claude_file(
    path: &Path,
    matcher: &Matcher,
    now: OffsetDateTime,
) -> Option<(OffsetDateTime, OffsetDateTime, String)> {
    let tail = util::read_tail(path, 256 * 1024);
    let fallback_time = util::mtime(path).unwrap_or(now);
    for line in tail.lines().rev().take(400) {
        let Ok(value) = serde_json::from_str::<Value>(line) else {
            continue;
        };
        if !claude_is_error(&value) {
            // A non-error assistant reply after an earlier limit error means the limit cleared.
            if value.get("type").and_then(Value::as_str) == Some("assistant") {
                break;
            }
            continue;
        }
        let text = message_text(&value);
        if text.len() > 400 || !matcher.hit(&text, limits::ExitStatus::Failed, text.len() as u64) {
            continue;
        }
        let event_time = claude_time(&value)
            .map(|at| at.to_offset(now.offset()))
            .unwrap_or(fallback_time);
        let reset = limits::parse_reset(&text, event_time)?;
        if reset > now {
            return Some((event_time, reset, util::cut(&text, 80)));
        }
        break;
    }
    None
}

fn message_text(value: &Value) -> String {
    match value.pointer("/message/content") {
        Some(Value::String(s)) => s.clone(),
        Some(Value::Array(items)) => items
            .iter()
            .filter_map(|i| i.get("text").and_then(Value::as_str))
            .collect::<Vec<_>>()
            .join(" "),
        _ => String::new(),
    }
}

fn agy(agent: &Agent, now: OffsetDateTime) -> Usage {
    let Some(bin) = agent
        .path
        .as_deref()
        .or_else(|| agent.command.first().map(Path::new))
    else {
        return Usage::default();
    };
    let mut cmd = Command::new(bin);
    cmd.args(["usage", "--json"]);
    let Some(out) = util::run_capture(&mut cmd, Duration::from_secs(10)) else {
        return Usage::default();
    };
    if !out.ok {
        return Usage::default();
    }
    agy_json(&out.stdout, model_arg(&agent.command), now).unwrap_or_default()
}

fn model_arg(command: &[String]) -> Option<&str> {
    let mut iter = command.iter();
    while let Some(arg) = iter.next() {
        if arg == "--model" {
            return iter.next().map(String::as_str);
        }
        if let Some(val) = arg.strip_prefix("--model=") {
            return Some(val);
        }
    }
    None
}

/// The group to read when `agy usage --json` reports several model groups:
/// the one `--model` names, else the one with the least left in any window.
fn select_agy_group<'a>(
    groups: &'a [Value],
    model: Option<&str>,
    now: OffsetDateTime,
) -> Option<&'a Value> {
    if let Some(m) = model {
        let needle = m.to_ascii_lowercase();
        let by_text = groups.iter().find(|g| {
            let desc = g.get("description").and_then(Value::as_str).unwrap_or("");
            let name = g.get("name").and_then(Value::as_str).unwrap_or("");
            desc.to_ascii_lowercase().contains(&needle)
                || name.to_ascii_lowercase().contains(&needle)
        });
        if by_text.is_some() {
            return by_text;
        }
        let family = if needle.contains("claude") || needle.contains("gpt") {
            Some(("claude", "gpt"))
        } else if needle.contains("gemini") {
            Some(("gemini", "gemini"))
        } else {
            None
        };
        if let Some(g) = family.and_then(|(a, b)| {
            groups.iter().find(|g| {
                let name = g
                    .get("name")
                    .and_then(Value::as_str)
                    .unwrap_or("")
                    .to_ascii_lowercase();
                name.contains(a) || name.contains(b)
            })
        }) {
            return Some(g);
        }
    }
    let mut best: Option<&Value> = None;
    let mut best_min = f64::INFINITY;
    for g in groups {
        let min_left = g
            .get("buckets")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|b| parse_agy_bucket(b, now).map(|(left, _, _)| left))
            .fold(f64::INFINITY, f64::min);
        if best.is_none() || min_left < best_min {
            best = Some(g);
            best_min = min_left;
        }
    }
    best.or_else(|| groups.first())
}

fn parse_agy_bucket(
    bucket: &Value,
    now: OffsetDateTime,
) -> Option<(f64, Option<OffsetDateTime>, bool)> {
    let frac = bucket.get("remaining_fraction")?.as_f64()?;
    let left = frac.clamp(0.0, 1.0) * 100.0;
    let reset = bucket
        .get("reset_time")
        .and_then(Value::as_str)
        .filter(|s| !s.is_empty())
        .and_then(|s| OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok())
        .map(|dt| dt.to_offset(now.offset()));
    let expired = reset.is_some_and(|r| r <= now);
    Some((if expired { 100.0 } else { left }, reset, expired))
}

/// The usage in the reply of `agy usage --json`: model groups, each with a 5-hour
/// and a weekly bucket as a remaining fraction and a reset time.
pub(crate) fn agy_json(text: &str, model: Option<&str>, now: OffsetDateTime) -> Option<Usage> {
    let value: Value = serde_json::from_str(text).ok()?;
    if value
        .get("status")
        .and_then(Value::as_str)
        .is_some_and(|status| status != "SUCCESS")
    {
        return None;
    }
    let groups = value.pointer("/command/data/groups")?.as_array()?;
    if groups.is_empty() {
        return None;
    }
    let group = select_agy_group(groups, model, now)?;
    let buckets = group.get("buckets")?.as_array()?;

    let mut usage = Usage::default();
    let primary = buckets
        .iter()
        .find(|b| b.get("window").and_then(Value::as_str) == Some("5h"))
        .or_else(|| {
            buckets
                .iter()
                .find(|b| b.get("window").and_then(Value::as_str) != Some("weekly"))
        });
    if let Some((left, reset, expired)) = primary.and_then(|b| parse_agy_bucket(b, now)) {
        usage.left_percent = Some(left);
        usage.resets_at = reset.filter(|r| *r > now);
        if !expired && left <= 0.0 {
            usage.blocked_until = reset;
        }
    }
    let weekly = buckets
        .iter()
        .find(|b| b.get("window").and_then(Value::as_str) == Some("weekly"));
    if let Some((left, reset, expired)) = weekly.and_then(|b| parse_agy_bucket(b, now)) {
        usage.weekly_left_percent = Some(left);
        if !expired && left <= 0.0 {
            usage.blocked_until = reset.max(usage.blocked_until);
        }
    }
    usage.note = Some(match group.get("name").and_then(Value::as_str) {
        Some(name) if !name.is_empty() => format!("from agy usage ({name})"),
        _ => "from agy usage".into(),
    });
    usage.reports_anything().then_some(usage)
}

/// Gemini CLI keeps no quota on disk (the numbers come from the API when you run
/// `/stats`), but it records every model reply with a timestamp in its session
/// files. With the daily request limit of the account (`daily_requests`) the
/// replies of the last 24 hours estimate what is left.
fn gemini(agent: &Agent, now: OffsetDateTime) -> Usage {
    let Some(limit) = agent.daily_requests.filter(|l| *l > 0) else {
        return Usage::default();
    };
    let since = now - time::Duration::hours(24);
    let mut seen = HashSet::new();
    // A session file that cannot be read would count as zero replies and overstate
    // what is left, so then give no estimate.
    let unread = || Usage {
        note: Some("could not read every Gemini session file, so no estimate".into()),
        ..Usage::default()
    };
    for dir in &agent.sessions {
        let root = util::expand(&dir.dir);
        match std::fs::metadata(&root) {
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(_) => return unread(),
        }
        for path in util::walk(&root, 6, util::MAX_WALK_FILES, &|_, _| false) {
            let is_session = path
                .extension()
                .and_then(|e| e.to_str())
                .is_some_and(|e| e == "json" || e == "jsonl")
                && path.components().any(|c| c.as_os_str() == "chats");
            if !is_session {
                continue;
            }
            let Some(modified) = util::mtime(&path) else {
                return unread();
            };
            if modified < now - time::Duration::days(2) {
                continue;
            }
            let Some(text) = util::read_text_capped(&path, 64 * 1024 * 1024) else {
                return unread();
            };
            if !gemini_replies(&text, &path.to_string_lossy(), since, &mut seen) {
                return unread();
            }
        }
    }
    gemini_usage(seen.len() as u64, limit)
}

/// Collects the ids of the model replies in one session file that are newer than
/// `since`. Older Gemini CLI versions write one JSON object with a `messages`
/// array, newer ones one message per line. Returns false when the file looks
/// half-written (Gemini rewrites old-style files in place).
pub(crate) fn gemini_replies(
    text: &str,
    tag: &str,
    since: OffsetDateTime,
    seen: &mut HashSet<String>,
) -> bool {
    fn take(msg: &Value, since: OffsetDateTime, seen: &mut HashSet<String>, fallback: String) {
        if msg.get("type").and_then(Value::as_str) != Some("gemini") {
            return;
        }
        let recent = msg
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| {
                OffsetDateTime::parse(s, &time::format_description::well_known::Rfc3339).ok()
            })
            .is_some_and(|t| t >= since);
        if recent {
            let id = msg.get("id").and_then(Value::as_str).map(str::to_string);
            seen.insert(id.unwrap_or(fallback));
        }
    }
    let mut values: Vec<Value> = Vec::new();
    if let Ok(whole) = serde_json::from_str::<Value>(text) {
        values.push(whole);
    } else {
        let lines: Vec<&str> = text.lines().filter(|l| !l.trim().is_empty()).collect();
        for (i, line) in lines.iter().enumerate() {
            match serde_json::from_str(line) {
                Ok(value) => values.push(value),
                // Only the last line may be cut off, while a new message is being appended.
                Err(_) if i + 1 == lines.len() => {}
                Err(_) => return false,
            }
        }
        if values.is_empty() {
            return false;
        }
    }
    for (n, value) in values.iter().enumerate() {
        match value.get("messages").and_then(Value::as_array) {
            Some(messages) => {
                for (i, m) in messages.iter().enumerate() {
                    take(m, since, seen, format!("{tag}:{n}:{i}"));
                }
            }
            None => take(value, since, seen, format!("{tag}:{n}")),
        }
    }
    true
}

pub(crate) fn gemini_usage(used: u64, limit: u64) -> Usage {
    let left = (100.0 - used as f64 * 100.0 / limit as f64).clamp(0.0, 100.0);
    Usage {
        left_percent: Some(left),
        note: Some(format!(
            "about {used} of {limit} requests in the last 24 hours, counted from its session files"
        )),
        ..Usage::default()
    }
}

/// The one line `status` and the night's start print for an agent: a bar of what
/// is left and when it resets, or that the agent reports no usage.
pub(crate) fn usage_line(agent: &Agent, usage: &Usage, now: OffsetDateTime) -> String {
    let mut s = if let Some(until) = usage.blocked_until.filter(|u| *u > now) {
        format!(
            "{} at its limit until {} (in {})",
            util::bar(Some(0.0), 12),
            util::clock(until, now),
            util::format_span((until - now).whole_seconds())
        )
    } else {
        // With only the weekly window known, as for a Codex session with no primary
        // window, the bar shows that number, as the reserve uses it.
        let shown = match (usage.left_percent, usage.weekly_left_percent) {
            (Some(left), _) => Some((left, "left")),
            (None, Some(week)) => Some((week, "left this week")),
            (None, None) => None,
        };
        match shown {
            Some((left, what)) => {
                let mut line = format!("{} {:>3.0}% {what}", util::bar(Some(left), 12), left);
                if let Some(r) = usage.resets_at {
                    line.push_str(&format!(
                        " · resets {} (in {})",
                        util::clock(r, now),
                        util::format_span((r - now).whole_seconds())
                    ));
                }
                if let Some(w) = usage
                    .weekly_left_percent
                    .filter(|_| usage.left_percent.is_some())
                {
                    line.push_str(&format!(" · week {w:.0}% left"));
                }
                line
            }
            None => format!(
                "{} no usage report · runs until {} says stop",
                util::bar(None, 12),
                agent.name
            ),
        }
    };
    if let Some(reserve) = agent.reserve_percent.filter(|r| *r > 0.0) {
        s.push_str(&format!(" · reserve {}%", util::set_percent(reserve)));
    }
    if let Some(reserve) = agent.weekly_reserve_percent.filter(|r| *r > 0.0) {
        s.push_str(&format!(
            " · weekly reserve {}%",
            util::set_percent(reserve)
        ));
    }
    s
}

#[cfg(test)]
mod tests {
    use time::{Duration, Month};

    use super::*;
    use crate::night::agents;
    use crate::night::clock::ManualClock;
    use crate::night::util::testutil::TempDir;

    fn at(hour: u8, minute: u8) -> OffsetDateTime {
        OffsetDateTime::UNIX_EPOCH
            .replace_year(2026)
            .unwrap()
            .replace_month(Month::December)
            .unwrap()
            .replace_day(8)
            .unwrap()
            .replace_time(time::Time::from_hms(hour, minute, 0).unwrap())
    }

    fn builtin(name: &str) -> Agent {
        agents::all(&crate::config::NightConfig::default())
            .into_iter()
            .find(|a| a.name == name)
            .unwrap()
    }

    fn jsonl(path: &Path, lines: &[&str]) {
        std::fs::write(path, lines.join("\n")).unwrap();
    }

    #[test]
    fn codex_usage_comes_from_the_newest_session_with_rate_limits() {
        let root = TempDir::new("codex");
        let old = root.path().join("old.jsonl");
        jsonl(
            &old,
            &[
                r#"{"timestamp":"2026-12-08T01:00:00Z","payload":{"type":"token_count","info":{"total_token_usage":1}}}"#,
                r#"{"timestamp":"2026-12-08T01:00:00Z","payload":{"type":"event_msg","rate_limits":{"primary":{"used_percent":90.0,"resets_at":1797000000},"secondary":{"used_percent":10.0,"resets_at":1800000000}}}}"#,
            ],
        );
        let now = at(2, 0);
        let usage = codex_file(&old, now).unwrap();
        assert_eq!(usage.left_percent, Some(10.0));
        assert_eq!(usage.weekly_left_percent, Some(90.0));
        assert_eq!(
            usage.resets_at.map(|r| r.unix_timestamp()),
            Some(1_797_000_000)
        );
        assert!(usage.blocked_until.is_none());
        assert_eq!(
            usage.note.as_deref(),
            Some(format!("from {}", old.display()).as_str())
        );
        // A session that hit its limit blocks until the reset.
        jsonl(
            &old,
            &[
                r#"{"payload":{"rate_limits":{"primary":{"used_percent":100.0,"resets_at":1797000000},"secondary":{"used_percent":50.0,"resets_at":1800000000}},"rate_limit_reached_type":"primary"}}"#,
            ],
        );
        let usage = codex_file(&old, now).unwrap();
        assert_eq!(usage.left_percent, Some(0.0));
        assert_eq!(
            usage.blocked_until.map(|r| r.unix_timestamp()),
            Some(1_797_000_000)
        );
        // A reset in the past means the window is full again.
        let later = at(23, 0) + Duration::days(5);
        let usage = codex_file(&old, later).unwrap();
        assert_eq!(usage.left_percent, Some(100.0));
        assert!(usage.blocked_until.is_none());
        // A file with no rate_limits says nothing.
        jsonl(&old, &[r#"{"payload":{"type":"event_msg"}}"#]);
        assert!(codex_file(&old, now).is_none());
    }

    #[test]
    fn claude_usage_reads_the_usage_report() {
        let now = at(23, 41);
        let text = r#"{"result":"Current session: 65% used (resets 3am)\nCurrent week (all models): 80% used (resets Mon 3pm)","is_error":false}"#;
        // The report uses real line breaks; the `\n` above is escaped JSON, so parse it.
        let value: Value = serde_json::from_str(text).unwrap();
        let report = value["result"].as_str().unwrap();
        let usage = claude_json(
            &format!(
                "{{\"result\":{}}}",
                serde_json::to_string(&format!("{report}\n")).unwrap()
            ),
            now,
        )
        .unwrap();
        assert_eq!(usage.left_percent, Some(35.0));
        assert_eq!(usage.weekly_left_percent, Some(20.0));
        assert_eq!(usage.resets_at, Some(at(3, 0) + Duration::days(1)));
        assert!(usage.blocked_until.is_none());
        assert!(claude_json(r#"{"result":"You're all set"}"#, now).is_none());
        assert!(claude_json("not json", now).is_none());
        let empty = claude_json(
            &serde_json::json!({"result": "Current session: 100% used (resets 3am)"}).to_string(),
            now,
        )
        .unwrap();
        assert_eq!(empty.left_percent, Some(0.0));
        assert_eq!(empty.blocked_until, Some(at(3, 0) + Duration::days(1)));
    }

    #[test]
    fn a_limit_in_a_claude_session_blocks_until_it_resets_unless_claude_replied_after() {
        let root = TempDir::new("claude-sessions");
        let file = root.path().join("session.jsonl");
        let now = at(23, 41);
        jsonl(
            &file,
            &[
                r#"{"type":"user","timestamp":"2026-12-08T23:30:00Z","message":{"content":"hi"}}"#,
                r#"{"type":"assistant","timestamp":"2026-12-08T23:35:00Z","isApiErrorMessage":true,"message":{"content":"Claude AI usage limit reached|1797000000"}}"#,
            ],
        );
        let claude = builtin("claude");
        let matcher = Matcher::new(&claude.limit_patterns);
        let usage = claude_files(std::slice::from_ref(&file), &matcher, now);
        assert_eq!(
            usage.blocked_until.map(|r| r.unix_timestamp()),
            Some(1_797_000_000)
        );
        assert!(usage.note.as_deref().unwrap().contains("usage limit"));
        // A reply after the limit means it cleared.
        jsonl(
            &file,
            &[
                r#"{"type":"assistant","timestamp":"2026-12-08T23:35:00Z","isApiErrorMessage":true,"message":{"content":"Claude AI usage limit reached|1797000000"}}"#,
                r#"{"type":"assistant","timestamp":"2026-12-08T23:40:00Z","message":{"model":"claude-sonnet","content":[{"type":"text","text":"done"}]}}"#,
            ],
        );
        let usage = claude_files(&[file.clone()], &matcher, now);
        assert!(usage.blocked_until.is_none());
        // A limit message that is not an error row is not a limit.
        jsonl(
            &file,
            &[
                r#"{"type":"assistant","timestamp":"2026-12-08T23:40:00Z","message":{"content":"Added a note about the Claude AI usage limit to the README. Tests pass."}}"#,
            ],
        );
        let usage = claude_files(&[file], &matcher, now);
        assert!(usage.blocked_until.is_none());
    }

    #[test]
    fn agy_usage_reads_the_group_with_the_least_left() {
        let now = at(23, 41);
        let reset = (now + Duration::hours(2))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let text = serde_json::json!({
            "status": "SUCCESS",
            "command": {"data": {"groups": [
                {"name": "Gemini 3 Pro", "buckets": [
                    {"window": "5h", "remaining_fraction": 0.8, "reset_time": reset},
                    {"window": "weekly", "remaining_fraction": 0.5, "reset_time": reset}
                ]},
                {"name": "Claude Sonnet", "buckets": [
                    {"window": "5h", "remaining_fraction": 0.2, "reset_time": reset},
                    {"window": "weekly", "remaining_fraction": 0.9, "reset_time": reset}
                ]}
            ]}}
        })
        .to_string();
        let usage = agy_json(&text, None, now).unwrap();
        assert_eq!(usage.left_percent, Some(20.0));
        assert_eq!(usage.weekly_left_percent, Some(90.0));
        assert_eq!(
            usage.note.as_deref(),
            Some("from agy usage (Claude Sonnet)")
        );
        let usage = agy_json(&text, Some("gemini"), now).unwrap();
        assert_eq!(usage.left_percent, Some(80.0));
        assert!(agy_json(&text.replace("SUCCESS", "ERROR"), None, now).is_none());
        let empty = serde_json::json!({"status": "SUCCESS", "command": {"data": {"groups": [{"name": "x", "buckets": [{"window": "5h", "remaining_fraction": 0.0, "reset_time": reset}]}]}}}).to_string();
        let usage = agy_json(&empty, None, now).unwrap();
        assert_eq!(usage.blocked_until.map(|b| b.hour()), Some(1));
    }

    #[test]
    fn gemini_replies_are_counted_from_both_session_formats() {
        let now = at(23, 41);
        let mut seen = HashSet::new();
        let old = (now - Duration::hours(30))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let recent = (now - Duration::hours(2))
            .format(&time::format_description::well_known::Rfc3339)
            .unwrap();
        let jsonl = format!(
            r#"{{"type":"user","timestamp":"{recent}"}}
{{"type":"gemini","id":"a","timestamp":"{old}"}}
{{"type":"gemini","id":"b","timestamp":"{recent}"}}
{{"type":"gemini","id":"b","timestamp":"{recent}"}}"#
        );
        assert!(gemini_replies(
            &jsonl,
            "f",
            now - Duration::hours(24),
            &mut seen
        ));
        assert_eq!(seen.len(), 1);
        let whole = format!(
            r#"{{"messages":[{{"type":"gemini","id":"c","timestamp":"{recent}"}},{{"type":"user","timestamp":"{recent}"}}]}}"#
        );
        assert!(gemini_replies(
            &whole,
            "g",
            now - Duration::hours(24),
            &mut seen
        ));
        assert_eq!(seen.len(), 2);
        // A cut line before the last one means the file is half-written.
        assert!(!gemini_replies(
            "{bad\n{\"type\":\"gemini\"}",
            "h",
            now,
            &mut seen
        ));
        let usage = gemini_usage(250, 1000);
        assert_eq!(usage.left_percent, Some(75.0));
        assert_eq!(gemini_usage(5000, 1000).left_percent, Some(0.0));
    }

    #[cfg(unix)]
    #[test]
    fn read_runs_the_installed_probe() {
        use crate::night::util::testutil::fake_bin;
        let now = at(23, 41);
        let clock = ManualClock::new(now);
        let (_dir, claude) = fake_bin(
            "claude",
            "#!/bin/sh\nprintf '%s' '{\"result\":\"Current session: 40% used (resets 3am)\\nCurrent week (all models): 10% used (resets Mon 3pm)\"}'\n",
        );
        let mut agent = builtin("claude");
        agent.sessions.clear();
        agent.path = Some(claude);
        let usage = read(&agent, &clock);
        assert_eq!(usage.left_percent, Some(60.0));
        assert_eq!(usage.weekly_left_percent, Some(90.0));
        let (_dir, agy) = fake_bin("agy", "#!/bin/sh\nprintf '%s' '{\"status\":\"SUCCESS\",\"command\":{\"data\":{\"groups\":[{\"name\":\"Claude\",\"buckets\":[{\"window\":\"5h\",\"remaining_fraction\":0.25,\"reset_time\":\"\"},{\"window\":\"weekly\",\"remaining_fraction\":1,\"reset_time\":\"\"}]}]}}}'\n");
        let mut agent = builtin("agy");
        agent.sessions.clear();
        agent.path = Some(agy);
        let usage = read(&agent, &clock);
        assert_eq!(usage.left_percent, Some(25.0));
        // An agent that reports nothing.
        let usage = read(&builtin("grok"), &clock);
        assert!(!usage.reports_anything());
    }

    #[test]
    fn usage_lines_show_bars_resets_reserves_and_nothing() {
        let now = at(23, 41);
        let mut codex = builtin("codex");
        codex.reserve_percent = Some(25.0);
        let blocked = Usage {
            left_percent: Some(0.0),
            blocked_until: Some(now + Duration::minutes(45)),
            ..Usage::default()
        };
        let line = usage_line(&codex, &blocked, now);
        assert!(
            line.starts_with("░░░░░░░░░░░░ at its limit until Wed 00:26 (in 45m)"),
            "{line}"
        );
        assert!(line.ends_with(" · reserve 25%"));
        let unavail = usage_line(&codex, &Usage::default(), now);
        assert!(unavail.contains("no usage report · runs until codex says stop"));
        assert!(unavail.contains("reserve 25%"));
        let fresh = Usage {
            left_percent: Some(65.0),
            weekly_left_percent: Some(80.0),
            resets_at: Some(now + Duration::minutes(90)),
            ..Usage::default()
        };
        let line = usage_line(&codex, &fresh, now);
        assert!(line.contains(" 65% left"), "{line}");
        assert!(line.contains("· resets Wed 01:11 (in 1h 30m)"));
        assert!(line.contains("· week 80% left"));
        codex.reserve_percent = Some(0.0);
        codex.weekly_reserve_percent = Some(30.0);
        assert!(usage_line(&codex, &Usage::default(), now).contains("weekly reserve 30%"));
        let weekly_only = Usage {
            weekly_left_percent: Some(40.0),
            ..Usage::default()
        };
        assert!(usage_line(&codex, &weekly_only, now).contains("40% left this week"));
    }
}
