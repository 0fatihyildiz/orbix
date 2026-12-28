use std::path::PathBuf;
use std::sync::Arc;

use time::{Month, OffsetDateTime, Time};

use super::*;
use crate::night::agents::Agent;
use crate::night::clock::ManualClock;
use crate::night::runner::Stop;
use crate::night::util::testutil::TempDir;

fn at(hour: u8, minute: u8) -> OffsetDateTime {
    at_on(27, hour, minute)
}

fn at_on(day: u8, hour: u8, minute: u8) -> OffsetDateTime {
    OffsetDateTime::UNIX_EPOCH
        .replace_year(2026)
        .unwrap()
        .replace_month(Month::December)
        .unwrap()
        .replace_day(day)
        .unwrap()
        .replace_time(Time::from_hms(hour, minute, 0).unwrap())
}

/// An agent that picks two tasks, grills, then builds; the first agent to build
/// the task titled "Limit task" hits its usage limit once (resetting in 30
/// minutes), any later build finishes the task.
#[cfg(unix)]
const AGENT: &str = r#"#!/bin/sh
name="$(basename "$0")"
prompt="$1"
case "$prompt" in
  "You are choosing work"*)
    printf '%s\n' '[{"title":"Limit task","kind":"build","why":"came up twice","brief":"a working limit task","candidates":[]},{"title":"Other task","kind":"build","why":"pinned","brief":"another task","candidates":[]}]'
    exit 0;;
esac
if printf '%s' "$prompt" | grep -q "grill this idea"; then
  printf '# Grill\n\n1. Which stack?\nSvelte. Source: guess, ask what they know\n' > GRILL.md
  printf '# Spec\n\nBuild it.\n' > SPEC.md
  exit 0
fi
printf '# Notes\n\n- %s wrote step 1\n' "$name" >> NOTES.md
if grep -q "Limit task" TASK.md && [ ! -f .limit-hit ]; then
  : > .limit-hit
  echo "working on it"
  echo "You've hit your limit · resets in 30m"
  exit 1
fi
printf '# Done\n\n- %s finished it\n' "$name" > DONE.md
echo "done"
"#;

#[cfg(unix)]
fn fake_agent(dir: &TempDir, name: &str, body: &str) -> Agent {
    let path = dir.path().join("bin");
    std::fs::create_dir_all(&path).unwrap();
    let script = path.join(name);
    std::fs::write(&script, body).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut agent = Agent::for_test(name, &[&script.display().to_string(), "{prompt}"]);
    agent.path = Some(script);
    agent
}

fn env(root: &TempDir) -> Env {
    Env {
        config_dir: root.path().join("config"),
        state: root.path().join("state"),
    }
}

/// A config that reads one note from `notes` and nothing else of the machine.
fn config(notes: Option<&Path>) -> NightConfig {
    NightConfig {
        first_pick: 2,
        sources: crate::config::NightSourcesConfig {
            only: Some(vec!["markdown".to_string()]),
            markdown: notes
                .map(|n| vec![n.display().to_string()])
                .unwrap_or_default(),
            ..crate::config::NightSourcesConfig::default()
        },
        ..NightConfig::default()
    }
}

/// A folder holding one note with two ideas, so the picker has candidates.
#[cfg(unix)]
fn notes(root: &TempDir) -> PathBuf {
    let notes = root.path().join("notes");
    std::fs::create_dir_all(&notes).unwrap();
    std::fs::write(
        notes.join("ideas.md"),
        "# Ideas\n- [ ] a menu bar app that shows the tokens left\n- [ ] a tray icon for the menu bar app\n",
    )
    .unwrap();
    notes
}

#[cfg(unix)]
fn kinds(dir: &Path) -> Vec<(String, String, String)> {
    events::read(&dir.join("events.jsonl"))
        .into_iter()
        .map(|e| (e.kind, e.agent, e.task))
        .collect()
}

#[cfg(unix)]
#[test]
fn a_limit_hands_the_task_over_and_the_agent_returns_after_its_reset() {
    let root = TempDir::new("night-run");
    let out = root.path().join("out");
    let agents = vec![
        fake_agent(&root, "alpha", AGENT),
        fake_agent(&root, "beta", AGENT),
    ];
    let clock = Arc::new(ManualClock::new(at(23, 41)));
    let progress = Arc::new(|_line: &str| {});
    let summary = run(
        &config(Some(&notes(&root))),
        &Options {
            until: Some("07:30".into()),
            out: Some(out.clone()),
            ..Options::default()
        },
        &env(&root),
        agents,
        clock.clone(),
        Stop::default(),
        progress,
    )
    .unwrap();
    let dir = &summary.night;
    assert_eq!(*dir, out.join("2026-12-27"));
    let log = kinds(dir);
    let find = |kind: &str, task: &str| {
        log.iter()
            .filter(|(k, _, t)| k == kind && t == task)
            .count()
    };
    assert_eq!(find(events::kind::LIMIT, "limit-task"), 1, "{log:?}");
    assert_eq!(find(events::kind::HANDOFF, "limit-task"), 1, "{log:?}");
    assert_eq!(find(events::kind::BACK, ""), 1, "{log:?}");
    assert_eq!(find(events::kind::DONE, "limit-task"), 1, "{log:?}");
    assert_eq!(find(events::kind::DONE, "other-task"), 1, "{log:?}");
    assert_eq!(
        log.iter()
            .filter(|(k, _, _)| k == events::kind::PICKED)
            .count(),
        2
    );
    assert_eq!(
        log.last().map(|(k, _, _)| k.as_str()),
        Some(events::kind::END)
    );
    let limited_by = log
        .iter()
        .find(|(k, _, t)| k == events::kind::LIMIT && t == "limit-task")
        .map(|(_, a, _)| a.clone())
        .unwrap();
    let took_over = log
        .iter()
        .find(|(k, _, t)| k == events::kind::HANDOFF && t == "limit-task")
        .map(|(_, a, _)| a.clone())
        .unwrap();
    assert_ne!(limited_by, took_over);
    assert_eq!(
        log.iter()
            .find(|(k, _, _)| k == events::kind::BACK)
            .map(|(_, a, _)| a.clone()),
        Some(limited_by.clone())
    );
    // The handoff continued from NOTES.md, and the morning report says what happened.
    let notes = std::fs::read_to_string(dir.join("limit-task/NOTES.md")).unwrap();
    assert!(notes.contains("wrote step 1"));
    assert!(notes.contains(&format!("{limited_by} stopped: it hit its usage limit")));
    assert!(notes.contains("The next agent continues from here"));
    assert!(dir.join("limit-task/DONE.md").is_file());
    assert!(dir.join("limit-task/SPEC.md").is_file());
    assert!(dir.join("limit-task/.git").is_dir());
    assert!(dir.join("limit-task/logs").is_dir());
    assert_eq!(
        summary
            .tasks
            .iter()
            .filter(|t| t.status == Status::Done)
            .count(),
        2
    );
    assert!(
        summary.summary.starts_with("2 done, 0 in progress"),
        "{}",
        summary.summary
    );
    assert!(
        summary.summary.contains("1 limit hit, 2 guesses"),
        "{}",
        summary.summary
    );
    let report = std::fs::read_to_string(&summary.report).unwrap();
    assert!(report.contains("## Guessed answers"));
    assert!(report.contains("- Which stack? Would settle it: ask what they know"));
    assert_eq!(summary.agents.iter().map(|a| a.limits).sum::<u32>(), 1);
    assert!(!summary.stopped);
    assert!(clock.now() >= at(23, 41) + time::Duration::minutes(30));
    // A second night the same day gets its own folder.
    let again = night_dir(&out, "2026-12-27").unwrap();
    assert_eq!(again, out.join("2026-12-27-2"));
}

#[cfg(unix)]
#[test]
fn a_stopped_night_still_writes_the_report() {
    let root = TempDir::new("night-stop");
    let mut agent = fake_agent(
        &root,
        "gamma",
        &AGENT.replace("echo \"done\"", "sleep 31; echo \"done\""),
    );
    // Only one task: the first prompt, so no picker runs.
    agent.command = vec![
        agent.path.clone().unwrap().display().to_string(),
        "{prompt}".into(),
    ];
    let stop = Stop::default();
    let trigger = stop.clone();
    let seen = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let progress: Arc<dyn Fn(&str) + Send + Sync> = {
        let seen = Arc::clone(&seen);
        Arc::new(move |line: &str| {
            if line.contains("building") && !seen.swap(true, std::sync::atomic::Ordering::SeqCst) {
                trigger.stop();
            }
        })
    };
    let clock = Arc::new(ManualClock::new(at(23, 41)));
    let summary = run(
        &config(None),
        &Options {
            prompt: Some("Build a tray icon".into()),
            until: Some("07:30".into()),
            out: Some(root.path().join("out")),
            ..Options::default()
        },
        &env(&root),
        vec![agent],
        clock,
        stop.clone(),
        progress,
    )
    .unwrap();
    assert!(summary.stopped);
    assert!(stop.stopped());
    assert_eq!(summary.tasks.len(), 1);
    assert_eq!(summary.tasks[0].title, "Build a tray icon");
    assert_eq!(summary.tasks[0].status, Status::Pending);
    let log = kinds(&summary.night);
    assert_eq!(
        log.last().map(|(k, _, _)| k.as_str()),
        Some(events::kind::END)
    );
    let notes = std::fs::read_to_string(summary.night.join("build-a-tray-icon/NOTES.md")).unwrap();
    assert!(
        notes.contains("gamma stopped: you stopped the night"),
        "{notes}"
    );
    assert!(summary.report.is_file());
    assert!(summary.summary.contains("0 done, 1 in progress"));
    assert!(summary.summary.contains("stopped"), "{}", summary.summary);
    // The build never finished: nothing of the agent's is left running.
    let left = std::process::Command::new("pgrep")
        .args(["-f", "sleep 31"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    assert!(left.is_empty(), "{left}");
}

#[cfg(unix)]
#[test]
fn a_night_stops_at_its_budget_when_its_agents_hooks_report_cost() {
    let root = TempDir::new("night-budget");
    // A build whose hooks keep reporting 0.6 dollars through the run's cost
    // file while it works, the way a bundled Stop hook reports a session total.
    let spending = r#"#!/bin/sh
name="$(basename "$0")"
prompt="$1"
if printf '%s' "$prompt" | grep -q "grill this idea"; then
  printf '# Grill\n\n1. Which stack?\nSvelte. Source: guess, ask what they know\n' > GRILL.md
  printf '# Spec\n\nBuild it.\n' > SPEC.md
  exit 0
fi
printf '# Notes\n\n- %s wrote step 1\n' "$name" >> NOTES.md
while :; do
  printf '%s\n' '{"usd":"0.6","tokens_in":100,"tokens_out":20,"model":"test-model"}' >> "$ORBIX_NIGHT_COST_FILE"
  sleep 0.2
done
"#;
    let mut agent = fake_agent(&root, "spender", spending);
    agent.command = vec![
        agent.path.clone().unwrap().display().to_string(),
        "{prompt}".into(),
    ];
    // Its own date: budgets are registered process-wide under the night's
    // task id, and another test's night ending on the same date would forget
    // this one's budget before its agent is stopped.
    let summary = run(
        &config(None),
        &Options {
            prompt: Some("Build a tray icon".into()),
            until: Some("07:30".into()),
            out: Some(root.path().join("out")),
            max_cost: Some(crate::ledger::Usd::parse("1").unwrap()),
            ..Options::default()
        },
        &env(&root),
        vec![agent],
        Arc::new(ManualClock::new(at_on(28, 23, 41))),
        Stop::default(),
        Arc::new(|_: &str| {}),
    )
    .unwrap();
    assert!(!summary.stopped, "the night was not stopped by hand");
    assert!(
        summary
            .summary
            .contains("the night spent its budget: 1.2 of 1"),
        "{}",
        summary.summary
    );
    assert_eq!(summary.tasks.len(), 1);
    assert_eq!(
        summary.tasks[0].status,
        Status::Pending,
        "the task goes back to the queue"
    );
    let log = kinds(&summary.night);
    assert!(
        log.iter().any(|(kind, _, _)| kind == events::kind::IDLE),
        "{log:?}"
    );
    let lines = events::read(&summary.night.join("events.jsonl"));
    assert!(
        lines.iter().any(|event| event.kind == events::kind::END
            && event.msg.contains("the night spent its budget: 1.2 of 1")),
        "{lines:?}"
    );
    // The breach is journaled with the night's task, and the entries are the
    // hooks' records under that task, chained like every ledger entry.
    let journal = crate::security::audit::read_chain::<crate::security::audit::Record>(
        &root.path().join("audit.jsonl"),
    )
    .unwrap();
    let breach = journal
        .iter()
        .find(|record| record.body.method == "budget.exceeded")
        .expect("the breach is journaled");
    assert_eq!(breach.body.params["budget"], "night:2026-12-28");
    assert_eq!(breach.body.params["kind"], "night");
    assert_eq!(breach.body.params["limit_usd"], "1");
    assert_eq!(breach.body.params["spent_usd"], "1.2");
    assert_eq!(breach.body.actor, crate::security::audit::Actor::System);
    let ledger_path = root.path().join("ledger.jsonl");
    let entries = crate::ledger::read(&ledger_path).unwrap();
    assert!(entries.len() >= 2);
    for entry in &entries {
        assert_eq!(entry.body.source, crate::ledger::Source::Hook);
        assert_eq!(entry.body.task.as_deref(), Some("night:2026-12-28"));
        assert_eq!(entry.body.agent.as_deref(), Some("spender"));
        assert_eq!(entry.body.model.as_deref(), Some("test-model"));
        assert_eq!(entry.body.tokens_in, Some(100));
    }
    assert!(crate::ledger::verify(&ledger_path)
        .unwrap()
        .broken
        .is_none());
    let notes = std::fs::read_to_string(summary.night.join("build-a-tray-icon/NOTES.md")).unwrap();
    assert!(
        notes.contains("stopped: the night spent its --max-cost"),
        "{notes}"
    );
    assert!(
        !super::super::budget_hit("night:2026-12-28"),
        "cleared when the night ends"
    );
}

#[cfg(unix)]
#[test]
fn a_night_with_nothing_to_do_and_a_stopped_picker_start_are_clean() {
    let root = TempDir::new("night-empty");
    let agents = vec![fake_agent(&root, "alpha", AGENT)];
    let summary = run(
        &config(None),
        &Options {
            out: Some(root.path().join("out")),
            ..Options::default()
        },
        &env(&root),
        agents,
        Arc::new(ManualClock::new(at(23, 41))),
        Stop::default(),
        Arc::new(|_: &str| {}),
    )
    .unwrap();
    let log = kinds(&summary.night);
    assert_eq!(
        log.last().map(|(k, _, _)| k.as_str()),
        Some(events::kind::EMPTY)
    );
    assert!(summary.tasks.is_empty());
    assert!(summary.summary.starts_with("0 done, 0 in progress"));
    assert!(std::fs::read_to_string(&summary.report)
        .unwrap()
        .contains("Nothing was picked tonight"));
    // Pins beyond max_tasks wait; a pin runs before any idea.
    tasks::pin(&env(&root).state, "Write the launch post").unwrap();
    tasks::pin(&env(&root).state, "A second pinned task").unwrap();
    let summary = run(
        &config(None),
        &Options {
            max_tasks: Some(1),
            out: Some(root.path().join("out")),
            ..Options::default()
        },
        &env(&root),
        vec![fake_agent(&root, "alpha", AGENT)],
        Arc::new(ManualClock::new(at(23, 41))),
        Stop::default(),
        Arc::new(|_: &str| {}),
    )
    .unwrap();
    assert_eq!(summary.tasks.len(), 1);
    assert_eq!(summary.tasks[0].title, "Write the launch post");
    assert_eq!(
        tasks::queue_items(&std::fs::read_to_string(tasks::queue_path(&env(&root).state)).unwrap()),
        ["A second pinned task"]
    );
    assert_eq!(summary.tasks[0].status, Status::Done);
}

#[test]
fn bad_options_are_refused_before_anything_runs() {
    let root = TempDir::new("night-bad");
    let cfg = config(None);
    let env = env(&root);
    let clock = Arc::new(ManualClock::new(at(23, 41)));
    let ok = Options::default();
    assert!(run(
        &cfg,
        &ok,
        &env,
        Vec::new(),
        clock.clone(),
        Stop::default(),
        Arc::new(|_: &str| {})
    )
    .is_err());
    let mut uninstalled = Agent::for_test("alpha", &["true"]);
    uninstalled.path = None;
    assert!(run(
        &cfg,
        &ok,
        &env,
        vec![uninstalled],
        clock.clone(),
        Stop::default(),
        Arc::new(|_: &str| {})
    )
    .unwrap_err()
    .contains("no coding agent found on PATH"));
    let mut agent = Agent::for_test("alpha", &["true"]);
    agent.path = Some(PathBuf::from("/bin/true"));
    let unknown = Options {
        agents: Some(vec!["nope".into()]),
        ..Options::default()
    };
    assert!(run(
        &cfg,
        &unknown,
        &env,
        vec![agent.clone()],
        clock.clone(),
        Stop::default(),
        Arc::new(|_: &str| {})
    )
    .unwrap_err()
    .contains("unknown agent \"nope\""));
    let zero = Options {
        max_tasks: Some(0),
        ..Options::default()
    };
    assert!(run(
        &cfg,
        &zero,
        &env,
        vec![agent],
        clock,
        Stop::default(),
        Arc::new(|_: &str| {})
    )
    .unwrap_err()
    .contains("at least 1"));
    let mut bad_cfg = config(None);
    bad_cfg.wake = "7pm".into();
    assert!(run(
        &bad_cfg,
        &ok,
        &env,
        Vec::new(),
        Arc::new(ManualClock::new(at(23, 41))),
        Stop::default(),
        Arc::new(|_: &str| {})
    )
    .unwrap_err()
    .starts_with("config: night.wake"));
    assert!(schedule::resolve(Some("25:00"), None, "07:30", 90, 45, at(23, 41)).is_err());
    assert_eq!(
        night_dir(&root.path().join("missing/deeper"), "2026-12-27").unwrap(),
        root.path().join("missing/deeper/2026-12-27")
    );
}

#[test]
fn choosing_prefers_continuity_then_the_fewest_runs_and_yields_a_task_the_agent_limited() {
    let night = PathBuf::from("/n");
    let mut a = tasks::pinned("Task A", "", &night, &[]);
    a.runs = 2;
    a.last_agent = Some("alpha".into());
    let mut b = tasks::pinned("Task B", "", &night, &[a.clone()]);
    b.runs = 1;
    let mut c = tasks::pinned("Task C", "", &night, &[a.clone(), b.clone()]);
    c.runs = 0;
    c.limited_by = vec!["alpha".into()];
    let tasks = vec![a, b, c];
    assert_eq!(choose(&tasks, "alpha", &["beta"]), Some(0));
    assert_eq!(choose(&tasks, "beta", &["alpha"]), Some(2));
    assert_eq!(choose(&tasks, "beta", &[]), Some(2));
    // Alpha is the only one left: it takes the task it limited.
    assert_eq!(choose(&tasks, "alpha", &[]), Some(0));
    let mut running = tasks.clone();
    for t in &mut running {
        t.status = Status::Running;
    }
    assert!(!any_takeable(&running));
    assert_eq!(choose(&running, "alpha", &[]), None);
    let (first, wait) = runs_first(
        Some("the prompt"),
        &["the prompt".into(), "a".into(), "b".into()],
        2,
    );
    assert_eq!(first, ["the prompt", "a"]);
    assert_eq!(wait, ["b"]);
    let states = vec![
        AgentState::for_test("grok", 0, 0, 0, false, false, false, 0),
        AgentState::for_test("codex", 0, 0, 0, false, false, false, 0),
    ];
    assert_eq!(picker_order(&states, Some("grok")), [0, 1]);
    assert_eq!(picker_order(&states, None), [1, 0]);
}

#[test]
fn reserves_hold_an_agent_back() {
    let mut agent = Agent::for_test("codex", &["true"]);
    agent.reserve_percent = Some(20.0);
    agent.weekly_reserve_percent = Some(30.0);
    let mut usage = Usage {
        left_percent: Some(50.0),
        weekly_left_percent: Some(10.0),
        ..Usage::default()
    };
    assert_eq!(reserve_hit(&agent, &usage), Some((10.0, 30.0, true)));
    usage.weekly_left_percent = Some(80.0);
    assert_eq!(reserve_hit(&agent, &usage), None);
    usage.left_percent = Some(15.0);
    assert_eq!(reserve_hit(&agent, &usage), Some((15.0, 20.0, false)));
    assert!(reserve_idle((15.0, 20.0, false)).contains("at 15% left (reserve 20%)"));
    assert!(reserve_idle((10.0, 30.0, true)).contains("weekly reserve 30%"));
    assert_eq!(
        mining_line(&["markdown notes".to_string()], 529, 60),
        "read 1 source (markdown notes) · 529 snippets → 60 ideas"
    );
    assert_eq!(
        mining_line(&[], 0, 0),
        "read 0 sources · 0 snippets → 0 ideas"
    );
    assert_eq!(
        pick_failure(&Outcome::Limit(None)),
        "it hit its usage limit"
    );
    assert_eq!(
        pick_failure(&Outcome::Timeout(at(1, 5))),
        "still running at 01:05, stopped it"
    );
    assert_eq!(
        report_end_state(
            &AgentState::for_test("x", 0, 0, 0, true, false, false, 3),
            at(1, 0)
        ),
        "stopped after failures"
    );
    assert_eq!(
        report_end_state(
            &AgentState::for_test("x", 0, 0, 0, true, false, false, 0),
            at(1, 0)
        ),
        "nothing left to work on"
    );
}
