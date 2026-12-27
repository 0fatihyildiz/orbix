use time::{Month, OffsetDateTime};

use super::*;
use crate::night::util::testutil::TempDir;

fn at() -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH
        .replace_year(2026)
        .unwrap()
        .replace_month(Month::December)
        .unwrap()
        .replace_day(27)
        .unwrap()
}

#[cfg(unix)]
fn committed_repo(path: &Path) {
    std::fs::create_dir_all(path).unwrap();
    for args in [
        vec!["init", "-q"],
        vec!["config", "user.email", "me@example.com"],
        vec!["config", "user.name", "Me"],
    ] {
        assert!(util::git(path, &args, Duration::from_secs(20)).unwrap().ok);
    }
    std::fs::write(path.join("README.md"), "test\n").unwrap();
    assert!(
        util::git(path, &["add", "README.md"], Duration::from_secs(20))
            .unwrap()
            .ok
    );
    assert!(
        util::git(
            path,
            &["commit", "-q", "-m", "initial"],
            Duration::from_secs(20)
        )
        .unwrap()
        .ok
    );
}

#[test]
fn picks_come_from_the_last_json_list_and_tasks_from_picks() {
    let output = "Thinking about it...\n[{\"title\": \"Grok adapter\", \"kind\": \"build\", \"why\": \"came up 3 times\", \"brief\": \"a working adapter\", \"candidates\": [2]}]\nSome more prose with [brackets] and [1, 2].";
    let picks = parse_picks(output);
    assert_eq!(picks.len(), 1);
    assert_eq!(picks[0].title, "Grok adapter");
    assert!(parse_picks("no list here").is_empty());
    assert!(parse_picks("[{\"title\": \"x\", \"candidates\": \"bad\"}]").is_empty());

    let night = TempDir::new("night");
    let candidates = vec![Candidate {
        id: 2,
        text: "we should build a grok adapter later".into(),
        sources: vec!["claude session".into()],
        locations: vec!["~/.claude/projects/x.jsonl".into()],
        repo: None,
        ended_with: None,
        mentions: 3,
        last_seen: "2026-12-26".into(),
        score: 4.0,
        when: at(),
    }];
    let task = from_pick(&picks[0], &candidates, night.path(), &[]);
    assert_eq!(task.slug, "grok-adapter");
    assert_eq!(task.dir, night.path().join("grok-adapter"));
    assert_eq!(task.kind, "build");
    assert_eq!(
        task.note,
        "- \"we should build a grok adapter later\" (~/.claude/projects/x.jsonl)"
    );
    assert_eq!(task.from, ["~/.claude/projects/x.jsonl"]);
    let again = from_pick(
        &picks[0],
        &candidates,
        night.path(),
        std::slice::from_ref(&task),
    );
    assert_eq!(again.slug, "grok-adapter-2");
    // A fix with a repository no candidate names is a build.
    let fix = Pick {
        title: "Fix the login loop".into(),
        kind: Some("fix".into()),
        repo: Some("/nowhere".into()),
        why: None,
        brief: None,
        candidates: vec![],
    };
    assert_eq!(
        from_pick(&fix, &candidates, night.path(), &[]).kind,
        "build"
    );
    let odd = Pick {
        title: "Odd".into(),
        kind: Some("weird".into()),
        repo: None,
        why: None,
        brief: None,
        candidates: vec![],
    };
    assert_eq!(
        from_pick(&odd, &candidates, night.path(), &[]).kind,
        "build"
    );
}

#[test]
fn pins_become_tasks_and_continue_takes_up_an_old_one() {
    let night = TempDir::new("pins");
    let pinned_task = pinned(
        "Research how agents report usage limits",
        "You pinned this.",
        night.path(),
        &[],
    );
    assert_eq!(pinned_task.kind, "research");
    assert_eq!(pinned_task.brief, "Research how agents report usage limits");
    assert_eq!(
        pinned_task.dir,
        night.path().join("research-how-agents-report-usage-limits")
    );
    let build = pinned(
        "A menu bar app that shows the tokens left",
        "pinned",
        night.path(),
        std::slice::from_ref(&pinned_task),
    );
    assert_eq!(build.kind, "build");
    let with_repo = pinned(
        &with_repo(Path::new("/nowhere/repo"), "fix the flaky test"),
        "pinned",
        night.path(),
        &[],
    );
    // A folder that is not a git repository makes no fix.
    assert_eq!(with_repo.kind, "build");
    assert_eq!(with_repo.title, "[repo /nowhere/repo] fix the flaky test");

    std::fs::create_dir_all(night.path().join("old-task")).unwrap();
    std::fs::write(
        night.path().join("old-task/TASK.md"),
        "# Grok adapter\n\nKind: research\n",
    )
    .unwrap();
    let continued = pinned(
        &format!("continue {}", night.path().join("old-task").display()),
        "You pinned this.",
        night.path(),
        &[],
    );
    assert_eq!(continued.title, "Grok adapter");
    assert_eq!(continued.kind, "research");
    assert_eq!(continued.dir, night.path().join("old-task"));
    assert!(continued.branch.is_none());
    assert_eq!(continued.phase(), Phase::Grill);
    std::fs::write(night.path().join("old-task/SPEC.md"), "# spec\n").unwrap();
    assert!(matches!(
        continued.phase(),
        Phase::Build { continuing: false }
    ));
    std::fs::write(night.path().join("old-task/NOTES.md"), "# notes\n").unwrap();
    assert!(matches!(
        continued.phase(),
        Phase::Build { continuing: true }
    ));
    assert!(!continued.finished());
    std::fs::write(night.path().join("old-task/DONE.md"), "# done\n").unwrap();
    assert!(continued.finished());
}

#[cfg(unix)]
#[test]
fn a_task_folder_is_a_git_repo_and_a_fix_is_a_worktree_on_its_own_branch() {
    let root = TempDir::new("prepare");
    let night = root.path().join("night");
    std::fs::create_dir_all(&night).unwrap();
    let mut task = pinned(
        "Build a tray icon that shows the tokens left",
        "pinned",
        &night,
        &[],
    );
    prepare(&mut task, "2026-12-27", None).unwrap();
    assert!(task.dir.join(".git").is_dir());
    assert!(task.state_file("TASK.md").is_file());
    let task_md = std::fs::read_to_string(task.state_file("TASK.md")).unwrap();
    assert!(task_md.starts_with("# Build a tray icon that shows the tokens left\n\nKind: build\n"));
    assert_eq!(task.state_dir(), task.dir);
    // The first checkpoint commits TASK.md, the next the agent's work, then nothing new.
    assert!(matches!(
        checkpoint(&task.dir, "orbix: prepare"),
        Checkpoint::Saved(_)
    ));
    std::fs::write(task.dir.join("main.rs"), "fn main() {}\n").unwrap();
    assert!(matches!(
        checkpoint(&task.dir, "orbix: claude run 1"),
        Checkpoint::Saved(_)
    ));
    assert_eq!(
        checkpoint(&task.dir, "orbix: again"),
        Checkpoint::NothingNew
    );
    let log = util::git(&task.dir, &["log", "--format=%s"], Duration::from_secs(20)).unwrap();
    assert_eq!(log.stdout.trim(), "orbix: claude run 1\norbix: prepare");
    // Nothing of Orbix's own is committed.
    let files = util::git(&task.dir, &["ls-files"], Duration::from_secs(20)).unwrap();
    assert_eq!(files.stdout.trim(), "TASK.md\nmain.rs");

    let repo = root.path().join("code/app");
    committed_repo(&repo);
    let mut fix = pinned(
        &with_repo(&repo, "fix the flaky login test"),
        "pinned",
        &night,
        &[task.clone()],
    );
    assert_eq!(fix.kind, "fix");
    prepare(&mut fix, "2026-12-27", None).unwrap();
    assert_eq!(
        fix.branch.as_deref(),
        Some("orbix/night/2026-12-27-fix-the-flaky-login-test")
    );
    assert!(fix.dir.join(".git").is_file());
    assert_eq!(fix.state_dir(), fix.dir.join(STATE_DIR));
    assert!(fix.state_file("TASK.md").is_file());
    assert!(!fix.dir.join("TASK.md").exists());
    assert!(std::fs::read_to_string(repo.join(".git/info/exclude"))
        .unwrap()
        .contains(&format!(
            "{STATE_DIR}/
"
        )));
    let worktrees = util::git(&repo, &["worktree", "list"], Duration::from_secs(20)).unwrap();
    assert!(worktrees.stdout.contains(&fix.dir.display().to_string()));
    std::fs::write(fix.dir.join("login.rs"), "fixed\n").unwrap();
    assert!(matches!(
        checkpoint(&fix.dir, "orbix: codex run 1"),
        Checkpoint::Saved(_)
    ));
    let listed = util::git(&fix.dir, &["ls-files"], Duration::from_secs(20)).unwrap();
    // Orbix's own state folder is excluded from the user's commits.
    assert_eq!(listed.stdout.trim(), "README.md\nlogin.rs");
    note_stop(
        &fix.dir,
        &fix.state_dir(),
        "codex",
        "it hit its usage limit",
        "writing tests",
        "02:14",
    )
    .unwrap();
    assert!(fix.state_file("NOTES.md").is_file());
    let notes = std::fs::read_to_string(fix.state_file("NOTES.md")).unwrap();
    assert!(notes.contains("codex stopped: it hit its usage limit"));
    assert!(notes
        .contains("carry on with the grilling (.orbix-night/TASK.md and .orbix-night/GRILL.md)"));
    assert!(notes.contains("Its last output: \"writing tests\""));
    // A second fix in the same repo gets its own branch.
    let mut second = pinned(
        &with_repo(&repo, "fix the other test"),
        "pinned",
        &night,
        &[fix.clone()],
    );
    prepare(&mut second, "2026-12-27", None).unwrap();
    assert_eq!(
        second.branch.as_deref(),
        Some("orbix/night/2026-12-27-fix-the-other-test")
    );
    // A continued fix keeps its branch and archives a finished marker.
    let mut continued = pinned(
        &format!("continue {}", fix.dir.display()),
        "pinned",
        &night,
        &[],
    );
    assert_eq!(continued.branch.as_deref(), fix.branch.as_deref());
    std::fs::write(fix.state_file("DONE.md"), "done\n").unwrap();
    prepare(&mut continued, "2026-12-28", None).unwrap();
    assert!(fix.state_file("DONE.previous.md").is_file());
    assert!(!fix.state_file("DONE.md").exists());
}

#[cfg(unix)]
#[test]
fn a_stale_index_lock_is_cleared_only_in_a_task_with_its_own_git() {
    let root = TempDir::new("lock");
    let mut task = pinned("Build something", "pinned", root.path(), &[]);
    prepare(&mut task, "2026-12-27", None).unwrap();
    let lock = task.dir.join(".git/index.lock");
    std::fs::write(&lock, "").unwrap();
    clear_stale_index_lock(&task.dir);
    assert!(!lock.exists());
    let plain = root.path().join("plain");
    std::fs::create_dir_all(&plain).unwrap();
    clear_stale_index_lock(&plain);
}

#[test]
fn the_queue_pins_once_takes_and_restores() {
    let state = TempDir::new("queue");
    assert_eq!(
        queue_items("- a\n- b\n\n- \n"),
        vec!["a".to_string(), "b".to_string()]
    );
    assert!(queue_items("\u{feff}- first\n") == vec!["first".to_string()]);
    pin(state.path(), "  add a tray icon  ").unwrap();
    pin(state.path(), "Add a TRAY   icon").unwrap();
    pin(state.path(), "write the launch post").unwrap();
    assert!(pin(state.path(), "   ").is_err());
    let queued = queue_items(&std::fs::read_to_string(queue_path(state.path())).unwrap());
    assert_eq!(queued, ["add a tray icon", "write the launch post"]);
    // The night takes the pins that fit; the rest wait.
    let (taken, kept) = take_queue(state.path(), |pins| {
        pins.iter()
            .filter(|p| p.starts_with("write"))
            .cloned()
            .collect()
    })
    .unwrap();
    assert_eq!(taken, ["add a tray icon", "write the launch post"]);
    assert_eq!(kept, ["write the launch post"]);
    assert_eq!(
        queue_items(&std::fs::read_to_string(queue_path(state.path())).unwrap()),
        ["write the launch post"]
    );
    // A pin added meanwhile stays once when the taken ones go back on top.
    pin(state.path(), "new pin").unwrap();
    restore_queue(
        state.path(),
        &["add a tray icon", "write the launch post"].map(String::from),
    )
    .unwrap();
    assert_eq!(
        queue_items(&std::fs::read_to_string(queue_path(state.path())).unwrap()),
        ["add a tray icon", "write the launch post", "new pin"]
    );
    restore_queue(state.path(), &[]).unwrap();
    let (taken, kept) = take_queue(state.path(), |_| Vec::new()).unwrap();
    assert_eq!(taken.len(), 3);
    assert!(kept.is_empty());
    assert_eq!(
        std::fs::read_to_string(queue_path(state.path())).unwrap(),
        String::new()
    );
    let (taken, _) = take_queue(&state.path().join("missing-state"), |_| Vec::new()).unwrap();
    assert!(taken.is_empty());
}

#[test]
fn finished_tasks_are_remembered_once_and_bounded() {
    let state = TempDir::new("history");
    let night = TempDir::new("history-night");
    let mut done = pinned(
        "Build a menu bar app that shows the tokens left",
        "pinned",
        night.path(),
        &[],
    );
    prepare(&mut done, "2026-12-27", None).unwrap();
    done.status = Status::Done;
    let mut pending = pinned(
        "Another task that is not done yet",
        "pinned",
        night.path(),
        &[done.clone()],
    );
    prepare(&mut pending, "2026-12-27", None).unwrap();
    remember_tasks(state.path(), &[pending.clone()]);
    assert!(load_history(state.path()).is_empty());
    remember_tasks(state.path(), &[done.clone(), pending.clone()]);
    remember_tasks(state.path(), &[done.clone()]);
    let history = load_history(state.path());
    assert_eq!(history.len(), 1);
    assert_eq!(
        history[0].title,
        "Build a menu bar app that shows the tokens left"
    );
    assert_eq!(
        history[0].brief,
        "Build a menu bar app that shows the tokens left"
    );
    let mut many = Vec::new();
    for n in 0..105 {
        let mut t = pinned(&format!("task number {n}"), "pinned", night.path(), &many);
        prepare(&mut t, "2026-12-27", None).unwrap();
        t.status = Status::Done;
        many.push(t);
    }
    remember_tasks(state.path(), &many);
    assert_eq!(load_history(state.path()).len(), MAX_HISTORY);
}
