//! Small filesystem, process, and text helpers for the night. Every file read
//! is capped and every walk bounded: a night reads the user's notes and
//! sessions, which can be large, and must never load a folder whole.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::LazyLock;
use std::time::{Duration, SystemTime};

use time::OffsetDateTime;

/// Most files one walk returns, so a huge folder cannot take the night down.
pub(crate) const MAX_WALK_FILES: usize = 20_000;

/// A path with `~` expanded to the home folder.
pub(crate) fn expand(path: &str) -> PathBuf {
    crate::worktree::expand_tilde_path(path)
}

/// The text of a file up to `max_bytes`; a longer file is not read at all.
pub(crate) fn read_text_capped(path: &Path, max_bytes: u64) -> Option<String> {
    if std::fs::metadata(path).ok()?.len() > max_bytes {
        return None;
    }
    std::fs::read_to_string(path).ok()
}

/// The last `max_bytes` of a file, lossily decoded.
pub(crate) fn read_tail(path: &Path, max_bytes: u64) -> String {
    read_tail_before(path, None, max_bytes)
}

/// The last `max_bytes` of a file before `end`, so what is appended after a
/// run is not read as part of it.
pub(crate) fn read_tail_before(path: &Path, end: Option<u64>, max_bytes: u64) -> String {
    let Ok(mut file) = std::fs::File::open(path) else {
        return String::new();
    };
    let len = file.metadata().map(|m| m.len()).unwrap_or(0);
    let end = end.unwrap_or(len).min(len);
    let start = end.saturating_sub(max_bytes);
    if std::io::Seek::seek(&mut file, std::io::SeekFrom::Start(start)).is_err() {
        return String::new();
    }
    let mut bytes = Vec::new();
    let _ = file.take(end - start).read_to_end(&mut bytes);
    String::from_utf8_lossy(&bytes).into_owned()
}

/// When a file was last modified, in the local offset, if it says.
pub(crate) fn mtime(path: &Path) -> Option<OffsetDateTime> {
    let modified = std::fs::metadata(path).and_then(|m| m.modified()).ok()?;
    let nanos = i128::try_from(
        modified
            .duration_since(SystemTime::UNIX_EPOCH)
            .ok()?
            .as_nanos(),
    )
    .ok()?;
    OffsetDateTime::from_unix_timestamp_nanos(nanos)
        .ok()
        .map(|at| at.to_offset(crate::night::clock::local_offset()))
}

/// Whether a file was modified within the last `days`.
pub(crate) fn modified_within(path: &Path, days: u32) -> bool {
    let Some(cutoff) = SystemTime::now().checked_sub(Duration::from_secs(u64::from(days) * 86_400))
    else {
        return false;
    };
    std::fs::metadata(path)
        .and_then(|m| m.modified())
        .map(|m| m >= cutoff)
        .unwrap_or(false)
}

/// Days between `when` and `now`, not below zero.
pub(crate) fn age_days(when: OffsetDateTime, now: OffsetDateTime) -> f64 {
    f64::from((now - when).whole_seconds().max(0) as u32) / 86_400.0
}

/// The path with the home folder as `~`, so a note reads `~/notes/ideas.md`.
pub(crate) fn tilde(path: &Path) -> String {
    let home = crate::night::home_dir();
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_string(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

/// The first `max` characters of `text`, ending in `…` when something was cut.
pub(crate) fn cut(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_string();
    }
    let mut out: String = text.chars().take(max.saturating_sub(1)).collect();
    out.push('…');
    out
}

/// A folder-name-safe slug: lowercase words joined by dashes, 40 characters at most.
pub(crate) fn slug(text: &str) -> String {
    let mut out = String::new();
    let mut dash = true;
    for c in text.chars() {
        if out.len() >= 40 {
            break;
        }
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
            dash = false;
        } else if !dash {
            out.push('-');
            dash = true;
        }
    }
    let out = out.trim_end_matches('-').to_string();
    if out.is_empty() {
        "task".to_string()
    } else {
        out
    }
}

/// `tilde`, quoted for a shell when it needs it, so a command built with it can
/// be pasted as is: `~/'My Projects/app'`. The `~/` stays outside the quotes.
pub(crate) fn shell_path(path: &Path) -> String {
    let home = crate::night::home_dir();
    if !home.as_os_str().is_empty() && path == home {
        return "~".to_string();
    }
    let plain = |c: char| {
        c.is_ascii_alphanumeric() || "/._-+@%,:=".contains(c) || (cfg!(windows) && c == '\\')
    };
    let (head, rest) = match path.strip_prefix(&home) {
        Ok(rel) if !home.as_os_str().is_empty() => ("~/", rel.display().to_string()),
        _ => ("", path.display().to_string()),
    };
    if !rest.is_empty() && rest.chars().all(plain) {
        return format!("{head}{rest}");
    }
    format!("{head}'{}'", rest.replace('\'', "'\\''"))
}

/// A percent as the user wrote it: `20` stays `20` and `12.5` stays `12.5`.
pub(crate) fn set_percent(p: f64) -> String {
    if p.fract() == 0.0 {
        format!("{p:.0}")
    } else {
        format!("{p}")
    }
}

/// A bar of `width` cells for a percent left; dots when there is no number.
pub(crate) fn bar(left: Option<f64>, width: usize) -> String {
    match left {
        Some(left) => {
            let filled = ((left.clamp(0.0, 100.0) / 100.0) * width as f64).round();
            let filled = (filled as usize).min(width);
            format!("{}{}", "█".repeat(filled), "░".repeat(width - filled))
        }
        None => "·".repeat(width),
    }
}

/// A span of seconds as `7h 49m`, `45m`, `1d 2h 0m`, or `<1m`.
pub(crate) fn format_span(seconds: i64) -> String {
    let minutes = u64::try_from(seconds.max(0) / 60).unwrap_or(0);
    if minutes == 0 {
        return "<1m".to_string();
    }
    let (hours, mins) = (minutes / 60, minutes % 60);
    if hours >= 24 {
        format!("{}d {}h {mins}m", hours / 24, hours % 24)
    } else if hours > 0 {
        format!("{hours}h {mins}m")
    } else {
        format!("{mins}m")
    }
}

/// `1 run`, `3 runs`: the count with its noun.
pub(crate) fn count(n: usize, one: &str, many: &str) -> String {
    format!("{n} {}", if n == 1 { one } else { many })
}

/// A clock time on the same day as `now`, and with its day otherwise: a weekly
/// window that resets on Wednesday reads `Wed 09:00`, not a bare `09:00`.
pub(crate) fn clock(at: OffsetDateTime, now: OffsetDateTime) -> String {
    if at.date() == now.date() {
        format!("{:02}:{:02}", at.hour(), at.minute())
    } else {
        format!("{} {:02}:{:02}", weekday_short(at), at.hour(), at.minute())
    }
}

/// `YYYY-MM-DD`.
pub(crate) fn ymd(at: OffsetDateTime) -> String {
    format!("{}-{:02}-{:02}", at.year(), u8::from(at.month()), at.day())
}

fn weekday_short(at: OffsetDateTime) -> &'static str {
    match at.weekday() {
        time::Weekday::Monday => "Mon",
        time::Weekday::Tuesday => "Tue",
        time::Weekday::Wednesday => "Wed",
        time::Weekday::Thursday => "Thu",
        time::Weekday::Friday => "Fri",
        time::Weekday::Saturday => "Sat",
        time::Weekday::Sunday => "Sun",
    }
}

/// The files under `root`, up to `max_depth` levels down and `max_files` in
/// all, breadth-first in sorted order, skipping the entries `skip` refuses
/// (called with the path and whether it is a folder). Symbolic links to
/// folders are not followed, so a link back up the tree cannot loop.
pub(crate) fn walk(
    root: &Path,
    max_depth: usize,
    max_files: usize,
    skip: &dyn Fn(&Path, bool) -> bool,
) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut queue: Vec<(PathBuf, usize)> = vec![(root.to_path_buf(), 0)];
    while let Some((dir, depth)) = queue.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        let mut names: Vec<_> = entries.flatten().collect();
        names.sort_by_key(|e| e.file_name());
        for entry in names {
            let path = entry.path();
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let is_dir = kind.is_dir();
            if skip(&path, is_dir) {
                continue;
            }
            if is_dir {
                if depth < max_depth {
                    queue.push((path, depth + 1));
                }
            } else if kind.is_file() {
                out.push(path);
                if out.len() >= max_files {
                    return out;
                }
            }
        }
    }
    out
}

/// What a command printed, and whether it succeeded. Its stderr is dropped:
/// nothing the night runs asks the user anything.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Captured {
    pub ok: bool,
    pub stdout: String,
}

/// Runs `cmd` to completion, or kills it at `timeout`. `None` when it could not
/// start. Output is read while the command runs, so a large reply cannot block it.
pub(crate) fn run_capture(cmd: &mut Command, timeout: Duration) -> Option<Captured> {
    run_capture_until(cmd, timeout, &AtomicBool::new(false))
}

/// `run_capture` that also ends the command once `stop` is set.
pub(crate) fn run_capture_until(
    cmd: &mut Command,
    timeout: Duration,
    stop: &AtomicBool,
) -> Option<Captured> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    let mut child = cmd.spawn().ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = std::thread::spawn(move || {
        let mut bytes = Vec::new();
        let _ = stdout.read_to_end(&mut bytes);
        bytes
    });
    let deadline = std::time::Instant::now() + timeout;
    let status = loop {
        match child.try_wait() {
            Ok(Some(status)) => break Some(status),
            Ok(None) if std::time::Instant::now() < deadline && !stop.load(Ordering::Relaxed) => {
                std::thread::sleep(Duration::from_millis(20));
            }
            _ => {
                let _ = child.kill();
                let _ = child.wait();
                break None;
            }
        }
    };
    let bytes = reader.join().unwrap_or_default();
    Some(Captured {
        ok: status.is_some_and(|s| s.success()),
        stdout: String::from_utf8_lossy(&bytes).into_owned(),
    })
}

/// What a checkpoint commit did: saved with what changed, nothing to save, or failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Checkpoint {
    Saved(String),
    NothingNew,
    Failed,
}

/// Keeps Orbix's own git commands from running hooks or an fsmonitor command.
pub(crate) const NO_HOOKS: [&str; 4] = [
    "-c",
    "core.hooksPath=/dev/null",
    "-c",
    "core.fsmonitor=false",
];

/// Runs `git` in `dir` as Orbix, without hooks or an fsmonitor, so a checkpoint
/// commit never runs the user's `pre-commit` unattended.
pub(crate) fn git(dir: &Path, args: &[&str], timeout: Duration) -> Option<Captured> {
    let mut cmd = Command::new("git");
    cmd.arg("-C")
        .arg(dir)
        .args(NO_HOOKS)
        .args([
            "-c",
            "user.name=orbix",
            "-c",
            "user.email=orbix@localhost",
            "-c",
            "commit.gpgsign=false",
        ])
        .args(args);
    run_capture(&mut cmd, timeout)
}

static DURATION_PART: LazyLock<Option<regex::Regex>> =
    LazyLock::new(|| regex::Regex::new(r"(\d+(?:\.\d+)?)\s*([a-z]+)").ok());

/// A duration like `6h`, `90m`, `1h30m`, or `2d`, as seconds.
pub(crate) fn parse_duration(text: &str) -> Option<u64> {
    let text = text.trim();
    if text.is_empty() {
        return None;
    }
    let part = DURATION_PART.as_ref()?;
    let mut seconds: f64 = 0.0;
    let mut covered = 0usize;
    for part in part.captures_iter(text) {
        let whole = part.get(0)?;
        let n: f64 = part[1].parse().ok()?;
        let unit = match part[2].to_ascii_lowercase().as_str() {
            "d" | "day" | "days" => 86_400.0,
            "h" | "hr" | "hrs" | "hour" | "hours" => 3_600.0,
            "m" | "min" | "mins" | "minute" | "minutes" => 60.0,
            "s" | "sec" | "secs" | "second" | "seconds" => 1.0,
            _ => return None,
        };
        seconds += n * unit;
        covered += whole.as_str().len();
    }
    // Only spaces may sit between the parts: `6h5` is not a duration.
    let rest = text.len() - covered;
    let only_spaces = text.chars().filter(|c| c.is_whitespace()).count() == rest;
    (covered > 0 && only_spaces && seconds > 0.0).then(|| seconds.round() as u64)
}

/// A parking bound (`--park-max`): a duration, or `0` for no parking at all,
/// as milliseconds.
pub(crate) fn parse_park_max_ms(text: &str) -> Option<u64> {
    if text.trim() == "0" {
        return Some(0);
    }
    parse_duration(text).map(|seconds| seconds.saturating_mul(1000))
}

#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) mod testutil {
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    static COUNTER: AtomicU64 = AtomicU64::new(0);

    /// A folder under the system temp dir, unique per test, removed when dropped.
    pub(crate) struct TempDir {
        path: PathBuf,
    }

    impl TempDir {
        pub(crate) fn new(name: &str) -> Self {
            let nanos = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0);
            let path = std::env::temp_dir().join(format!(
                "orbix-night-{name}-{}-{nanos}-{}",
                std::process::id(),
                COUNTER.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::create_dir_all(&path);
            Self { path }
        }

        pub(crate) fn path(&self) -> &Path {
            &self.path
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.path);
        }
    }

    /// A program on PATH for one test: an executable script in a fresh bin folder.
    #[cfg(unix)]
    pub(crate) fn fake_bin(name: &str, body: &str) -> (TempDir, PathBuf) {
        let dir = TempDir::new("bin");
        #[cfg(unix)]
        let file = dir.path().join(name);
        #[cfg(windows)]
        let file = dir.path().join(format!("{name}.cmd"));
        std::fs::write(&file, body).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        let _ = name;
        (dir, file)
    }
}
