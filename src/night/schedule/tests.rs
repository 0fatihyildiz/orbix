#[cfg(unix)]
use std::cell::RefCell;
#[cfg(unix)]
use std::collections::BTreeMap;

use time::{Month, Time};

use super::*;
#[cfg(unix)]
use crate::night::util::testutil::TempDir;

fn at(hour: u8, minute: u8) -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH
        .replace_year(2026)
        .unwrap()
        .replace_month(Month::December)
        .unwrap()
        .replace_day(27)
        .unwrap()
        .replace_time(Time::from_hms(hour, minute, 0).unwrap())
}

/// A machine in memory: a temp home with files, a crontab, and the programs it
/// is told it has.
#[cfg(unix)]
struct FakeHost {
    temp: TempDir,
    files: RefCell<BTreeMap<PathBuf, String>>,
    crontab: RefCell<String>,
    programs: &'static [&'static str],
    calls: RefCell<Vec<String>>,
}

#[cfg(unix)]
impl FakeHost {
    fn new(programs: &'static [&'static str], crontab: &str) -> Self {
        FakeHost {
            temp: TempDir::new("schedule"),
            files: RefCell::new(BTreeMap::new()),
            crontab: RefCell::new(crontab.to_string()),
            programs,
            calls: RefCell::new(Vec::new()),
        }
    }

    fn crontab(&self) -> String {
        self.crontab.borrow().clone()
    }

    fn called(&self, call: &str) -> bool {
        self.calls.borrow().iter().any(|c| c == call)
    }
}

#[cfg(unix)]
impl Host for FakeHost {
    fn home(&self) -> PathBuf {
        self.temp.path().to_path_buf()
    }

    fn has(&self, program: &str) -> bool {
        self.programs.contains(&program)
    }

    fn write(&self, path: &Path, text: &str) -> io::Result<()> {
        self.files
            .borrow_mut()
            .insert(path.to_path_buf(), text.to_string());
        std::fs::create_dir_all(path.parent().unwrap_or(Path::new("/")))?;
        std::fs::write(path, text)
    }

    fn remove_file(&self, path: &Path) -> io::Result<()> {
        self.files.borrow_mut().remove(path);
        match std::fs::remove_file(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn capture(&self, program: &str, args: &[String], stdin: Option<&str>) -> Option<Captured> {
        self.calls
            .borrow_mut()
            .push(format!("{program} {}", args.join(" ")));
        let stdout = match (program, args.first().map(String::as_str)) {
            ("crontab", Some("-l")) => self.crontab(),
            ("crontab", Some("-")) => {
                if let Some(text) = stdin {
                    *self.crontab.borrow_mut() = text.to_string();
                }
                String::new()
            }
            _ => String::new(),
        };
        Some(Captured { ok: true, stdout })
    }
}

#[test]
fn a_night_ends_at_the_wake_time_a_duration_or_the_default() {
    let now = at(23, 41);
    let tomorrow = time::Duration::days(1);
    assert_eq!(
        resolve(Some("07:30"), None, "08:00", 90, 45, now)
            .unwrap()
            .wake,
        at(7, 30) + tomorrow
    );
    assert_eq!(
        resolve(None, Some("6h"), "08:00", 90, 45, now)
            .unwrap()
            .wake,
        now + Span::hours(6)
    );
    assert_eq!(
        resolve(None, Some("1h30m"), "08:00", 90, 45, now)
            .unwrap()
            .wake,
        now + Span::minutes(90)
    );
    assert_eq!(
        resolve(None, None, "08:00", 90, 45, now).unwrap().wake,
        at(8, 0) + tomorrow
    );
    // A wake time still ahead today is today's.
    assert_eq!(
        resolve(Some("23:50"), None, "08:00", 90, 45, now)
            .unwrap()
            .wake,
        at(23, 50)
    );
    assert_eq!(next_hhmm("23:41", now).unwrap(), at(23, 41) + tomorrow);
    for (until, duration, wake, message) in [
        (Some("7:30"), None, "08:00", "not HH:MM"),
        (None, Some("6x"), "08:00", "not one like 6h"),
        (None, None, "nope", "wake time"),
    ] {
        assert!(
            resolve(until, duration, wake, 90, 45, now)
                .unwrap_err()
                .contains(message),
            "{message}"
        );
    }
    assert!(resolve(None, None, "08:00", 0, 45, now).is_err());
    assert!(resolve(None, None, "08:00", 90, 0, now).is_err());
}

#[test]
fn runs_are_capped_and_the_summary_line_reads_like_the_night() {
    let now = at(23, 41);
    let schedule = resolve(Some("07:30"), None, "08:00", 90, 45, now).unwrap();
    let (deadline, capped) = schedule.run_deadline(now);
    assert_eq!(deadline, now + Span::minutes(90));
    assert!(!capped);
    let (deadline, capped) = schedule.run_deadline(schedule.wake - Span::minutes(30));
    assert_eq!(deadline, schedule.wake);
    assert!(capped);
    assert_eq!(schedule.remaining(now), 7 * 3600 + 49 * 60);
    assert_eq!(schedule.remaining(schedule.wake + Span::hours(1)), 0);
    assert_eq!(
        schedule.summary_line(now, 6),
        "23:41 → 07:30 (7h 49m) · 90m/run · max 6 tasks"
    );
    assert_eq!(format_hhmm(now), "23:41");
}

#[test]
fn the_schedule_spec_validates_its_times() {
    assert_eq!(
        ScheduleSpec::parse("23:30", Some("07:30")).unwrap(),
        ScheduleSpec {
            at: "23:30".into(),
            until: Some("07:30".into()),
        }
    );
    assert_eq!(
        ScheduleSpec::parse("23:30", None).unwrap().run_args(),
        ["night", "run"]
    );
    assert_eq!(
        ScheduleSpec::parse(" 23:30 ", Some(" 07:30 "))
            .unwrap()
            .run_args(),
        ["night", "run", "--until", "07:30"]
    );
    assert!(ScheduleSpec::parse("7pm", None)
        .unwrap_err()
        .contains("start time"));
    assert!(ScheduleSpec::parse("23:30", Some("nope"))
        .unwrap_err()
        .contains("wake time"));
}

#[test]
fn a_cron_line_is_written_once_however_often_it_is_scheduled() {
    let orbix = Path::new("/home/me/.local/bin/orbix");
    let spec = ScheduleSpec::parse("23:30", Some("07:30")).unwrap();
    let log = Path::new("/home/me/.local/state/orbix/night/schedule.log");
    let line = cron_line(orbix, &spec, log);
    assert_eq!(
        line,
        "30 23 * * * ORBIX_NIGHT_SCHEDULED=1 /home/me/.local/bin/orbix night run --until 07:30 >> /home/me/.local/state/orbix/night/schedule.log 2>&1 # orbix-night"
    );
    let quoted = cron_line(
        Path::new("/home/me/My Apps/orbix"),
        &ScheduleSpec::parse("23:30", None).unwrap(),
        log,
    );
    assert!(quoted.contains("'/home/me/My Apps/orbix' night run >>"));
    let existing = "0 9 * * * backup.sh\n30 22 * * * ORBIX_NIGHT_SCHEDULED=1 /old/orbix night run # orbix-night\n";
    let updated = updated_crontab(existing, &line);
    assert_eq!(updated.matches("orbix-night").count(), 1);
    assert!(updated.starts_with("0 9 * * * backup.sh\n"));
    assert_eq!(updated_crontab(&updated, &line), updated);
    assert_eq!(crontab_without(&updated), "0 9 * * * backup.sh\n");
    assert_eq!(crontab_without(""), "");
}

#[test]
fn systemd_units_run_the_night_daily() {
    let (service, timer) = systemd_units(
        Path::new("/usr/bin/orbix"),
        &ScheduleSpec::parse("23:30", Some("07:30")).unwrap(),
    );
    assert!(
        service.contains("ExecStart=\"/usr/bin/orbix\" \"night\" \"run\" \"--until\" \"07:30\"")
    );
    assert!(service.contains("Environment=ORBIX_NIGHT_SCHEDULED=1"));
    assert!(service.contains("Type=oneshot"));
    assert!(timer.contains("OnCalendar=*-*-* 23:30:00"));
    assert!(timer.contains("WantedBy=timers.target"));
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn scheduling_with_cron_is_idempotent_and_removal_takes_the_line_out() {
    let host = FakeHost::new(&["crontab"], "0 9 * * * backup.sh\n");
    let orbix = Path::new("/usr/bin/orbix");
    let spec = ScheduleSpec::parse("23:30", Some("07:30")).unwrap();
    let said = install(&host, orbix, &spec).unwrap();
    assert!(
        said.starts_with("crontab line runs every day at 23:30"),
        "{said}"
    );
    let said_again = install(&host, orbix, &spec).unwrap();
    assert!(said_again.starts_with("crontab line runs every day at 23:30"));
    let crontab = host.crontab();
    assert_eq!(crontab.matches("orbix-night").count(), 1, "{crontab}");
    assert!(crontab.starts_with("0 9 * * * backup.sh\n"));
    assert!(host.called("crontab -l"));
    assert!(host.called("crontab -"));
    // A changed schedule replaces the old line rather than adding one.
    install(&host, orbix, &ScheduleSpec::parse("01:00", None).unwrap()).unwrap();
    let crontab = host.crontab();
    assert_eq!(crontab.matches("orbix-night").count(), 1);
    assert!(crontab.contains("0 1 * * * "));
    assert!(!crontab.contains("--until 07:30"));
    // Removing takes the line out and keeps the rest.
    assert_eq!(remove(&host).unwrap(), "Orbix night schedule removed");
    assert_eq!(host.crontab(), "0 9 * * * backup.sh\n");
    assert_eq!(
        remove(&host).unwrap(),
        "no Orbix night schedule was installed"
    );
    // Without a scheduler, scheduling says so.
    let none = FakeHost::new(&[], "");
    assert!(install(&none, orbix, &spec)
        .unwrap_err()
        .contains("no scheduler found"));
}

#[cfg(all(unix, not(target_os = "macos")))]
#[test]
fn scheduling_with_systemd_writes_a_timer_and_enables_it() {
    let host = FakeHost::new(&["systemctl", "systemd-run"], "");
    let orbix = Path::new("/usr/bin/orbix");
    let spec = ScheduleSpec::parse("23:30", None).unwrap();
    let said = install(&host, orbix, &spec).unwrap();
    assert!(
        said.contains("systemd user timer orbix-night.timer"),
        "{said}"
    );
    let dir = host.home().join(".config/systemd/user");
    assert!(host.files.borrow().contains_key(&dir.join(SYSTEMD_TIMER)));
    assert!(host.files.borrow().contains_key(&dir.join(SYSTEMD_UNIT)));
    assert!(host.called("systemctl --user daemon-reload"));
    assert!(host.called("systemctl --user enable --now orbix-night.timer"));
    // Installing again replaces the same files.
    install(&host, orbix, &ScheduleSpec::parse("01:00", None).unwrap()).unwrap();
    assert_eq!(host.files.borrow().len(), 2);
    assert_eq!(remove(&host).unwrap(), "Orbix night schedule removed");
    assert!(host.files.borrow().is_empty());
    assert!(host.called("systemctl --user disable --now orbix-night.timer"));
    assert_eq!(
        remove(&host).unwrap(),
        "no Orbix night schedule was installed"
    );
}
