#[cfg(unix)]
use std::io::Write as _;
#[cfg(unix)]
use std::process::Command;

use time::OffsetDateTime;

#[cfg(unix)]
use super::testutil::fake_bin;
use super::testutil::TempDir;
use super::*;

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
fn text_helpers_cut_and_slug() {
    assert_eq!(cut("short", 10), "short");
    assert_eq!(cut("a long sentence", 8), "a long …");
    assert_eq!(cut("a long sentence", 1), "…");
    assert_eq!(slug("Menu bar app for tokens!"), "menu-bar-app-for-tokens");
    assert_eq!(slug("!!!"), "task");
    assert!(slug(&"word ".repeat(20)).len() <= 40);
    assert_eq!(set_percent(20.0), "20");
    assert_eq!(set_percent(12.5), "12.5");
    let home = crate::night::home_dir();
    assert_eq!(tilde(&home), "~");
    assert_eq!(tilde(&home.join("notes").join("a.md")), "~/notes/a.md");
    assert_eq!(tilde(Path::new("/elsewhere/a.md")), "/elsewhere/a.md");
}

#[test]
fn bars_spans_and_counts() {
    assert_eq!(bar(Some(65.0), 12), "████████░░░░");
    assert_eq!(bar(Some(0.0), 4), "░░░░");
    assert_eq!(bar(Some(150.0), 4), "████");
    assert_eq!(bar(None, 3), "···");
    assert_eq!(format_span(7 * 3600 + 49 * 60), "7h 49m");
    assert_eq!(format_span(45 * 60), "45m");
    assert_eq!(format_span(30), "<1m");
    assert_eq!(format_span(-5), "<1m");
    assert_eq!(format_span(26 * 3600), "1d 2h 0m");
    assert_eq!(count(1, "run", "runs"), "1 run");
    assert_eq!(count(3, "run", "runs"), "3 runs");
    assert_eq!(clock(at(3, 5), at(1, 0)), "03:05");
    assert_eq!(
        clock(at(3, 5) + time::Duration::days(3), at(1, 0)),
        "Wed 03:05"
    );
    assert_eq!(ymd(at(3, 5)), "2026-12-27");
}

#[test]
fn a_walk_is_bounded_sorted_and_skips() {
    let root = TempDir::new("walk");
    std::fs::create_dir_all(root.path().join("b/inner")).unwrap();
    std::fs::create_dir_all(root.path().join("a")).unwrap();
    std::fs::write(root.path().join("z.txt"), "z").unwrap();
    std::fs::write(root.path().join("a/1.md"), "1").unwrap();
    std::fs::write(root.path().join("b/inner/2.md"), "2").unwrap();
    let files = walk(root.path(), 3, 100, &|p, is_dir| {
        is_dir && p.file_name().is_some_and(|n| n == "b")
    });
    assert_eq!(
        files,
        vec![root.path().join("z.txt"), root.path().join("a/1.md")]
    );
    let files = walk(root.path(), 0, 100, &|_, _| false);
    assert_eq!(files, vec![root.path().join("z.txt")]);
    let files = walk(root.path(), 3, 1, &|_, _| false);
    assert_eq!(files.len(), 1);
    assert!(walk(&root.path().join("missing"), 3, 1, &|_, _| false).is_empty());
}

#[test]
fn tails_and_caps() {
    let root = TempDir::new("tail");
    let file = root.path().join("log.txt");
    std::fs::write(&file, "0123456789").unwrap();
    assert_eq!(read_tail(&file, 4), "6789");
    assert_eq!(read_tail(&file, 100), "0123456789");
    assert_eq!(read_tail_before(&file, Some(5), 4), "1234");
    assert_eq!(read_tail_before(&file, Some(15), 4), "6789");
    assert_eq!(read_text_capped(&file, 5), None);
    assert_eq!(read_text_capped(&file, 50).as_deref(), Some("0123456789"));
    assert!(read_tail(&root.path().join("none"), 4).is_empty());
    assert!(mtime(&file).is_some());
    assert!(modified_within(&file, 1));
    assert!(!modified_within(&root.path().join("none"), 1));
    assert_eq!(age_days(at(1, 0), at(3, 0)), 2.0 / 24.0);
    assert_eq!(age_days(at(3, 0), at(1, 0)), 0.0);
}

#[cfg(unix)]
#[test]
fn a_command_is_captured_or_cut_off() {
    let mut fast = Command::new("echo");
    fast.arg("hello");
    assert_eq!(
        run_capture(&mut fast, Duration::from_secs(5)),
        Some(Captured {
            ok: true,
            stdout: "hello\n".to_string()
        })
    );
    let mut failing = Command::new("false");
    assert_eq!(
        run_capture(&mut failing, Duration::from_secs(5)).map(|c| c.ok),
        Some(false)
    );
    let mut slow = Command::new("sleep");
    slow.arg("5");
    assert_eq!(
        run_capture(&mut slow, Duration::from_millis(200)).map(|c| c.ok),
        Some(false)
    );
    let stop = AtomicBool::new(true);
    let mut stopped = Command::new("sleep");
    stopped.arg("5");
    let start = std::time::Instant::now();
    assert!(run_capture_until(&mut stopped, Duration::from_secs(30), &stop).is_some());
    assert!(start.elapsed() < Duration::from_secs(2));
    let mut missing = Command::new("orbix-no-such-command-xyz");
    assert!(run_capture(&mut missing, Duration::from_secs(1)).is_none());
}

#[cfg(unix)]
#[test]
fn a_large_reply_does_not_block_the_command() {
    let (dir, script) = fake_bin("big", "#!/bin/sh\nyes x | head -c 300000\n");
    let mut cmd = Command::new(&script);
    let out = run_capture(&mut cmd, Duration::from_secs(20)).unwrap();
    assert!(out.ok);
    assert_eq!(out.stdout.len(), 300_000);
    drop(dir);
}

#[cfg(unix)]
#[test]
fn git_runs_without_hooks() {
    let root = TempDir::new("git");
    let init = git(root.path(), &["init", "-q"], Duration::from_secs(20)).unwrap();
    assert!(init.ok);
    let hooks = root.path().join("hooks");
    std::fs::create_dir_all(&hooks).unwrap();
    let mut hook = std::fs::File::create(hooks.join("pre-commit")).unwrap();
    hook.write_all(b"#!/bin/sh\ntouch hook-ran\n").unwrap();
    drop(hook);
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(
        hooks.join("pre-commit"),
        std::fs::Permissions::from_mode(0o755),
    )
    .unwrap();
    std::fs::write(root.path().join("a.txt"), "a").unwrap();
    assert!(
        git(root.path(), &["add", "-A"], Duration::from_secs(20))
            .unwrap()
            .ok
    );
    let commit = git(
        root.path(),
        &["commit", "-q", "--no-verify", "-m", "checkpoint"],
        Duration::from_secs(20),
    )
    .unwrap();
    assert!(commit.ok);
    // The hook would have written outside the repository; Orbix's git never ran it.
    assert!(!root.path().join("hook-ran").exists());
}

#[test]
fn durations_parse() {
    assert_eq!(parse_duration("6h"), Some(6 * 3600));
    assert_eq!(parse_duration("90m"), Some(90 * 60));
    assert_eq!(parse_duration("1h30m"), Some(90 * 60));
    assert_eq!(parse_duration("2d"), Some(2 * 86_400));
    assert_eq!(parse_duration("45s"), Some(45));
    assert_eq!(parse_duration("1h 30m"), Some(90 * 60));
    for bad in ["", "h", "6x", "6h!", "-1h", "6h5", "0h"] {
        assert_eq!(parse_duration(bad), None, "{bad}");
    }
}
