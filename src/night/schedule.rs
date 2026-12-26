//! When a night starts and ends, and how a night is scheduled to run on its
//! own: a systemd user timer on Linux, a crontab line on Linux without systemd
//! and on macOS, and a Task Scheduler task on Windows. Each is one named entry
//! that is replaced, never duplicated.

use std::io;
use std::path::{Path, PathBuf};
use std::time::Duration;

use time::{Duration as Span, OffsetDateTime};

use super::util::{self, Captured};
use crate::config::parse_hhmm;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Schedule {
    /// When the night ends and the report is written.
    pub wake: OffsetDateTime,
    /// Longest single agent run.
    pub run_minutes: u64,
    /// How long an agent waits after a limit that named no reset time.
    pub retry_minutes: u64,
}

/// The next `HH:MM` after `now`, tomorrow's when today's has passed.
pub(crate) fn next_hhmm(text: &str, now: OffsetDateTime) -> Result<OffsetDateTime, String> {
    let (hour, minute) =
        parse_hhmm(text).ok_or_else(|| format!("time {text:?} is not HH:MM, 24-hour"))?;
    let time =
        time::Time::from_hms(hour, minute, 0).map_err(|_| "time is out of range".to_string())?;
    let mut date = Some(now.date());
    for _ in 0..2 {
        let candidate = date
            .unwrap_or(now.date())
            .with_time(time)
            .assume_offset(now.offset());
        if candidate > now {
            return Ok(candidate);
        }
        date = date.and_then(|d| d.next_day());
    }
    Err("that time does not come round again".to_string())
}

/// The schedule of a night from `--until HH:MM` or `--run-duration <span>`,
/// the config's default wake time, and the run and retry lengths.
pub(crate) fn resolve(
    until: Option<&str>,
    duration: Option<&str>,
    default_wake: &str,
    run_minutes: u64,
    retry_minutes: u64,
    now: OffsetDateTime,
) -> Result<Schedule, String> {
    if run_minutes == 0 {
        return Err("run duration must be at least 1 minute".to_string());
    }
    if retry_minutes == 0 {
        return Err("retry minutes must be at least 1".to_string());
    }
    let wake = match (duration, until) {
        (Some(span), _) => {
            let seconds = util::parse_duration(span)
                .ok_or_else(|| format!("duration {span:?} is not one like 6h, 90m or 1h30m"))?;
            now.checked_add(Span::seconds(
                i64::try_from(seconds).map_err(|_| "duration is too large".to_string())?,
            ))
            .ok_or_else(|| "duration is too large".to_string())?
        }
        (None, Some(t)) => next_hhmm(t, now)?,
        (None, None) => next_hhmm(default_wake, now).map_err(|e| format!("wake time: {e}"))?,
    };
    Ok(Schedule {
        wake,
        run_minutes,
        retry_minutes,
    })
}

impl Schedule {
    /// When a run that started at `started` must end, and whether the wake
    /// time cut it shorter than the run length allows.
    pub(crate) fn run_deadline(&self, started: OffsetDateTime) -> (OffsetDateTime, bool) {
        let cap = started.checked_add(Span::minutes(self.run_minutes as i64));
        match cap {
            Some(cap) if cap <= self.wake => (cap, false),
            _ => (self.wake, true),
        }
    }

    /// Seconds until the wake time, not below zero.
    pub(crate) fn remaining(&self, now: OffsetDateTime) -> i64 {
        (self.wake - now).whole_seconds().max(0)
    }

    /// The first line of a night: start, wake, span, run length, task limit.
    pub(crate) fn summary_line(&self, now: OffsetDateTime, max_tasks: usize) -> String {
        let span_minutes =
            self.wake.unix_timestamp().div_euclid(60) - now.unix_timestamp().div_euclid(60);
        format!(
            "{} → {} ({}) · {}m/run · max {}",
            format_hhmm(now),
            format_hhmm(self.wake),
            util::format_span(span_minutes * 60),
            self.run_minutes,
            util::count(max_tasks, "task", "tasks")
        )
    }
}

pub(crate) fn format_hhmm(at: OffsetDateTime) -> String {
    format!("{:02}:{:02}", at.hour(), at.minute())
}

/// What `orbix night schedule` installs: a start time and an optional wake time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ScheduleSpec {
    pub at: String,
    pub until: Option<String>,
}

impl ScheduleSpec {
    pub(crate) fn parse(at: &str, until: Option<&str>) -> Result<ScheduleSpec, String> {
        if parse_hhmm(at).is_none() {
            return Err(format!("start time {at:?} is not HH:MM, 24-hour"));
        }
        let until = match until {
            Some(t) if parse_hhmm(t).is_none() => {
                return Err(format!("wake time {t:?} is not HH:MM, 24-hour"));
            }
            Some(t) => Some(t.trim().to_string()),
            None => None,
        };
        Ok(ScheduleSpec {
            at: at.trim().to_string(),
            until,
        })
    }

    /// The arguments `orbix night run` gets on the schedule.
    pub(crate) fn run_args(&self) -> Vec<String> {
        let mut args = vec!["night".to_string(), "run".to_string()];
        if let Some(until) = &self.until {
            args.push("--until".to_string());
            args.push(until.clone());
        }
        args
    }
}

/// The name of the schedule everywhere: the systemd units, the cron marker,
/// and the Task Scheduler task.
pub(crate) const NAME: &str = "orbix-night";
const CRON_MARKER: &str = "# orbix-night";
const SYSTEMD_UNIT: &str = "orbix-night.service";
const SYSTEMD_TIMER: &str = "orbix-night.timer";

/// What a scheduled night needs from the machine: the home folder, files, and
/// commands. The system does them for real; a test keeps them in memory.
pub(crate) trait Host {
    fn home(&self) -> PathBuf;
    fn has(&self, program: &str) -> bool;
    fn write(&self, path: &Path, text: &str) -> io::Result<()>;
    fn remove_file(&self, path: &Path) -> io::Result<()>;
    fn capture(&self, program: &str, args: &[String], stdin: Option<&str>) -> Option<Captured>;
}

/// The real machine.
pub(crate) struct SystemHost;

impl Host for SystemHost {
    fn home(&self) -> PathBuf {
        super::home_dir()
    }

    fn has(&self, program: &str) -> bool {
        super::agents::which(program).is_some()
    }

    fn write(&self, path: &Path, text: &str) -> io::Result<()> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn capture(&self, program: &str, args: &[String], stdin: Option<&str>) -> Option<Captured> {
        use std::io::Write;
        use std::process::Stdio;
        let mut cmd = std::process::Command::new(program);
        cmd.args(args);
        cmd.stdout(Stdio::piped()).stderr(Stdio::null());
        let feed = stdin.map(str::as_bytes);
        cmd.stdin(if feed.is_some() {
            Stdio::piped()
        } else {
            Stdio::null()
        });
        let mut child = cmd.spawn().ok()?;
        if let (Some(bytes), Some(mut pipe)) = (feed, child.stdin.take()) {
            let _ = pipe.write_all(bytes);
        }
        let mut stdout = child.stdout.take()?;
        let reader = std::thread::spawn(move || {
            let mut bytes = Vec::new();
            let _ = std::io::Read::read_to_end(&mut stdout, &mut bytes);
            bytes
        });
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break None,
            }
        };
        let bytes = reader.join().unwrap_or_default();
        Some(Captured {
            ok: status.is_some_and(|s| s.success()),
            stdout: String::from_utf8_lossy(&bytes).into_owned(),
        })
    }
}

/// The crontab line of a scheduled night.
pub(crate) fn cron_line(orbix: &Path, spec: &ScheduleSpec, log: &Path) -> String {
    let (hour, minute) = parse_hhmm(&spec.at).unwrap_or((0, 0));
    let args = spec
        .run_args()
        .iter()
        .map(|a| shell_word(a))
        .collect::<Vec<_>>()
        .join(" ");
    format!(
        "{minute} {hour} * * * ORBIX_NIGHT_SCHEDULED=1 {} {} >> {} 2>&1 {CRON_MARKER}",
        shell_word(&orbix.display().to_string()),
        args,
        shell_word(&log.display().to_string())
    )
}

/// A word quoted for a shell, so a path with a space stays one word.
fn shell_word(word: &str) -> String {
    if word
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || "/._-+=:@,%".contains(c))
    {
        word.to_string()
    } else {
        format!("'{}'", word.replace('\'', "'\\''"))
    }
}

/// The crontab with Orbix's line replaced: every line marked as Orbix's goes,
/// the new one is appended once.
pub(crate) fn updated_crontab(existing: &str, line: &str) -> String {
    let mut out = String::new();
    for row in existing.lines() {
        if row.contains(CRON_MARKER) {
            continue;
        }
        out.push_str(row);
        out.push('\n');
    }
    out.push_str(line);
    out.push('\n');
    out
}

/// The crontab without Orbix's line.
pub(crate) fn crontab_without(existing: &str) -> String {
    let mut out = String::new();
    for row in existing.lines() {
        if row.contains(CRON_MARKER) {
            continue;
        }
        out.push_str(row);
        out.push('\n');
    }
    out
}

/// The systemd user units of a scheduled night: a service that runs it and a
/// timer that starts the service daily.
pub(crate) fn systemd_units(orbix: &Path, spec: &ScheduleSpec) -> (String, String) {
    let mut run = format!("\"{}\"", orbix.display().to_string().replace('"', "\\\""));
    for arg in spec.run_args() {
        run.push_str(&format!(" \"{}\"", arg.replace('"', "\\\"")));
    }
    let service = format!(
        "[Unit]\nDescription=Orbix night: run the coding agents while you sleep\n\n[Service]\nType=oneshot\nEnvironment=ORBIX_NIGHT_SCHEDULED=1\nExecStart={run}\n"
    );
    let timer = format!(
        "[Unit]\nDescription=Run Orbix night every day\n\n[Timer]\nOnCalendar=*-*-* {}:{}:00\nPersistent=false\n\n[Install]\nWantedBy=timers.target\n",
        parse_hhmm(&spec.at).map(|(h, _)| h).unwrap_or(0),
        parse_hhmm(&spec.at).map(|(_, m)| m).unwrap_or(0)
    );
    (service, timer)
}

/// Where the night's own log goes when scheduled.
pub(crate) fn scheduled_log(home: &Path) -> PathBuf {
    super::state_dir().join("schedule.log")
}

/// Installs the schedule for this user, replacing Orbix's earlier one. Says
/// what was installed.
pub(crate) fn install(
    host: &dyn Host,
    orbix: &Path,
    spec: &ScheduleSpec,
) -> Result<String, String> {
    let home = host.home();
    if cfg!(windows) {
        let mut args = vec![
            "/Create".to_string(),
            "/F".to_string(),
            "/SC".to_string(),
            "DAILY".to_string(),
            "/ST".to_string(),
            spec.at.clone(),
            "/TN".to_string(),
            NAME.to_string(),
        ];
        let mut command = format!("\"{}\"", orbix.display().to_string().replace('"', "\\\""));
        for arg in spec.run_args() {
            command.push_str(&format!(" {}", shell_word(&arg)));
        }
        args.push("/TR".to_string());
        args.push(command);
        let out = host
            .capture("schtasks", &args, None)
            .ok_or("schtasks is not available")?;
        if !out.ok {
            return Err(format!(
                "schtasks refused: {}",
                util::cut(out.stdout.trim(), 200)
            ));
        }
        return Ok(format!(
            "Task Scheduler task \"{NAME}\" runs every day at {}",
            spec.at
        ));
    }
    if cfg!(target_os = "linux") && host.has("systemctl") && host.has("systemd-run") {
        let dir = home.join(".config/systemd/user");
        let (service, timer) = systemd_units(orbix, spec);
        host.write(&dir.join(SYSTEMD_UNIT), &service)
            .map_err(|e| format!("writing {SYSTEMD_UNIT}: {e}"))?;
        host.write(&dir.join(SYSTEMD_TIMER), &timer)
            .map_err(|e| format!("writing {SYSTEMD_TIMER}: {e}"))?;
        for args in [
            vec!["--user", "daemon-reload"],
            vec!["--user", "enable", "--now", SYSTEMD_TIMER],
        ] {
            let args: Vec<String> = args.iter().map(|a| a.to_string()).collect();
            let out = host
                .capture("systemctl", &args, None)
                .ok_or("systemctl is not available")?;
            if !out.ok {
                return Err(format!(
                    "systemctl {} refused: {}",
                    args.join(" "),
                    util::cut(out.stdout.trim(), 200)
                ));
            }
        }
        return Ok(format!(
            "systemd user timer {SYSTEMD_TIMER} runs every day at {}",
            spec.at
        ));
    }
    if !host.has("crontab") {
        return Err("no scheduler found: install systemd or cron".to_string());
    }
    let existing = host
        .capture("crontab", &["-l".to_string()], None)
        .map(|out| out.stdout)
        .unwrap_or_default();
    let line = cron_line(orbix, spec, &scheduled_log(&home));
    let updated = updated_crontab(&existing, &line);
    let out = host
        .capture("crontab", &["-".to_string()], Some(&updated))
        .ok_or("crontab is not available")?;
    if !out.ok {
        return Err("crontab refused the updated crontab".to_string());
    }
    Ok(format!(
        "crontab line runs every day at {} (log: {})",
        spec.at,
        util::tilde(&scheduled_log(&home))
    ))
}

/// Removes Orbix's schedule. Says what was removed, or that there was none.
pub(crate) fn remove(host: &dyn Host) -> Result<String, String> {
    let home = host.home();
    if cfg!(windows) {
        let out = host.capture(
            "schtasks",
            &[
                "/Delete".to_string(),
                "/F".to_string(),
                "/TN".to_string(),
                NAME.to_string(),
            ],
            None,
        );
        return match out {
            Some(out) if out.ok => Ok(format!("Task Scheduler task \"{NAME}\" removed")),
            Some(out) => Err(format!(
                "schtasks refused: {}",
                util::cut(out.stdout.trim(), 200)
            )),
            None => Err("schtasks is not available".to_string()),
        };
    }
    let dir = home.join(".config/systemd/user");
    let had_timer = dir.join(SYSTEMD_TIMER).exists();
    if cfg!(target_os = "linux") && had_timer && host.has("systemctl") {
        let args: Vec<String> = ["--user", "disable", "--now", SYSTEMD_TIMER]
            .iter()
            .map(|a| a.to_string())
            .collect();
        let _ = host.capture("systemctl", &args, None);
    }
    host.remove_file(&dir.join(SYSTEMD_TIMER))
        .map_err(|e| e.to_string())?;
    host.remove_file(&dir.join(SYSTEMD_UNIT))
        .map_err(|e| e.to_string())?;
    if had_timer && host.has("systemctl") {
        let args: Vec<String> = ["--user", "daemon-reload"]
            .iter()
            .map(|a| a.to_string())
            .collect();
        let _ = host.capture("systemctl", &args, None);
    }
    let mut removed = had_timer;
    if host.has("crontab") {
        let existing = host
            .capture("crontab", &["-l".to_string()], None)
            .map(|out| out.stdout)
            .unwrap_or_default();
        if existing.contains(CRON_MARKER) {
            let updated = crontab_without(&existing);
            let out = host.capture("crontab", &["-".to_string()], Some(&updated));
            if out.is_none_or(|out| !out.ok) {
                return Err("crontab refused the updated crontab".to_string());
            }
            removed = true;
        }
    }
    Ok(if removed {
        "Orbix night schedule removed".to_string()
    } else {
        "no Orbix night schedule was installed".to_string()
    })
}

#[cfg(test)]
mod tests;
