//! Runs one agent turn: its headless command in the task folder, output
//! streamed to a log file, a deadline, the night's stop flag, and a tick every
//! second for the caller to checkpoint, read the budget, or stop the run. When
//! the turn ends, everything the agent started is ended with it.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use time::OffsetDateTime;

use super::agents::Agent;
use super::clock::Clock;
use super::limits::{self, Matcher};
use super::util;

/// The night's stop flag, shared by every run and wait. Ctrl-C sets it; a test
/// sets its own, so two nights in one test process never stop each other.
#[derive(Debug, Clone, Default)]
pub(crate) struct Stop(Arc<AtomicBool>);

impl Stop {
    /// Asks every run and every wait to end.
    pub(crate) fn stop(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub(crate) fn stopped(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }

    /// The flag itself, for the clocks and command runners that take one.
    pub(crate) fn flag(&self) -> &AtomicBool {
        &self.0
    }
}

/// What the caller says once a second while the agent runs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TickAction {
    Continue,
    /// End the run now; what it wrote stays.
    Stop,
}

/// How a turn ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Outcome {
    Ok,
    /// The agent said it hit its usage limit, which lifts at the given time if it said when.
    Limit(Option<OffsetDateTime>),
    /// The caller's tick ended the run (a reserve, a checkpoint at low budget, Ctrl-C).
    Stopped,
    Failed(String),
    /// Still running at the deadline, or the night was stopped; ended at that time.
    Timeout(OffsetDateTime),
    /// The night was stopped while the agent ran (Ctrl-C): what it wrote stays.
    Interrupted,
}

/// How often the agent is asked about, and the tick called.
const POLL: Duration = Duration::from_millis(250);
const TICK_EVERY: Duration = Duration::from_secs(1);
/// Bytes of the reply's end read for a limit message.
const TAIL_BYTES: u64 = 8192;

/// Where the hooks of a headless run report what it spends, named to the
/// agent in `ORBIX_NIGHT_COST_FILE`: one JSON object per line,
/// `{"usd":"0.42","tokens_in":120,"tokens_out":30,"model":"…"}`. The runner
/// reads it while the agent runs and records each line in the cost ledger
/// under the night's task.
pub(crate) fn cost_file(log: &Path) -> PathBuf {
    log.with_extension("costs.jsonl")
}

/// Runs `agent` with `prompt` in `cwd`, appending what it prints to `log`,
/// until it exits, `deadline` passes on `clock`, the night is stopped, or the
/// tick says stop.
pub(crate) fn invoke(
    agent: &Agent,
    matcher: &Matcher,
    prompt: &str,
    cwd: &Path,
    log: &Path,
    deadline: OffsetDateTime,
    clock: &dyn Clock,
    stop: &Stop,
    tick: &mut dyn FnMut() -> TickAction,
) -> Outcome {
    let argv = agent.argv(prompt);
    let Some((bin, args)) = argv.split_first() else {
        return Outcome::Failed("empty command".into());
    };
    if stop.stopped() {
        return Outcome::Interrupted;
    }
    if clock.now() >= deadline {
        return Outcome::Timeout(clock.now());
    }
    let start_len = std::fs::metadata(log).map(|m| m.len()).unwrap_or(0);
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(log)
    else {
        return Outcome::Failed(format!("cannot write {}", log.display()));
    };
    let Ok(err_file) = file.try_clone() else {
        return Outcome::Failed("cannot clone log handle".into());
    };
    // This run's hooks start with an empty cost file, so an earlier run's
    // reports are never counted twice.
    let costs = cost_file(log);
    let _ = std::fs::write(&costs, b"");
    let mut cmd = Command::new(bin);
    cmd.args(args)
        .current_dir(cwd)
        .env("ORBIX_NIGHT", "1")
        .env("ORBIX_NIGHT_COST_FILE", &costs)
        .env("CI", "1")
        .stdin(Stdio::null())
        .stdout(Stdio::from(file))
        .stderr(Stdio::from(err_file));
    // The agent leads its own process group, so every tool it starts ends with it.
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    let mut child = match cmd.spawn() {
        Ok(child) => child,
        Err(e) => return Outcome::Failed(format!("could not start {bin}: {e}")),
    };
    let mut last_tick = Instant::now();
    let mut status = None;
    let mut timed_out_at = None;
    while status.is_none() {
        match child.try_wait() {
            Ok(Some(exit)) => status = Some(exit),
            Ok(None) => {
                if stop.stopped() || clock.now() >= deadline {
                    timed_out_at = Some(clock.now());
                    break;
                }
                std::thread::sleep(POLL);
                if last_tick.elapsed() >= TICK_EVERY {
                    last_tick = Instant::now();
                    if tick() == TickAction::Stop {
                        break;
                    }
                }
            }
            Err(e) => {
                terminate(&mut child);
                return Outcome::Failed(format!("could not wait for {bin}: {e}"));
            }
        }
    }
    let end_len = std::fs::metadata(log).map(|m| m.len()).unwrap_or(start_len);
    let written = end_len.saturating_sub(start_len);
    let tail = util::read_tail_before(log, Some(end_len), written.min(TAIL_BYTES));
    // A tool the agent started and left running, like a dev server or a test watcher, would
    // keep running all night. The log is read first: what a tool writes while it is being
    // stopped must not judge the agent's run.
    terminate(&mut child);
    let Some(status) = status else {
        return match timed_out_at {
            Some(_) if stop.stopped() && clock.now() < deadline => Outcome::Interrupted,
            Some(at) => Outcome::Timeout(at),
            None => Outcome::Stopped,
        };
    };
    let exit = if status.success() {
        limits::ExitStatus::Ok
    } else {
        limits::ExitStatus::Failed
    };
    if matcher.hit(&tail, exit, written) {
        return Outcome::Limit(limits::parse_reset(&tail, clock.now()));
    }
    if status.success() {
        return Outcome::Ok;
    }
    let last = tail
        .lines()
        .rev()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("");
    let how = match status.code() {
        Some(code) => format!("exit {code}"),
        None => {
            signal_of(&status).map_or_else(|| "exit -1".into(), |s| format!("killed by signal {s}"))
        }
    };
    Outcome::Failed(if last.is_empty() {
        how
    } else {
        format!("{how}: {}", util::cut(last, 120))
    })
}

/// The signal that ended the process, where the platform reports one.
fn signal_of(status: &std::process::ExitStatus) -> Option<i32> {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;
        status.signal()
    }
    #[cfg(not(unix))]
    {
        let _ = status;
        None
    }
}

/// Ends the agent's process group: the agent and every tool it started. TERM
/// first, so they can save; whatever is still running after 10 s gets KILL.
pub(crate) fn terminate(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        let group = child.id() as libc::pid_t;
        // SAFETY: kill(2) with a negative pid only signals that process group; signal 0 only
        // checks it still has a process in it.
        let signal = |sig| unsafe { libc::kill(-group, sig) } == 0;
        if signal(libc::SIGTERM) {
            let mut left = true;
            for _ in 0..20 {
                // Reap the agent once it exits, or it stays in the group as a zombie.
                let _ = child.try_wait();
                if !signal(0) {
                    left = false;
                    break;
                }
                std::thread::sleep(Duration::from_millis(500));
            }
            if left {
                signal(libc::SIGKILL);
            }
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

#[cfg(test)]
mod tests {
    #[cfg(unix)]
    use time::{Month, Time};

    #[cfg(unix)]
    use super::*;
    #[cfg(unix)]
    use crate::night::util::testutil::TempDir;

    #[cfg(unix)]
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

    #[cfg(unix)]
    fn sh(script: &str) -> Agent {
        Agent::for_test("sh", &["sh", "-c", script, "sh", "{prompt}"])
    }

    /// `sh -c script sh prompt`: the prompt is `$1`, so a script reads it from there.
    #[cfg(unix)]
    fn run(
        script: &str,
        prompt: &str,
        deadline: OffsetDateTime,
        clock: &dyn Clock,
    ) -> (Outcome, TempDir) {
        let tmp = TempDir::new("runner");
        let outcome = invoke(
            &sh(script),
            &Matcher::new(&[]),
            prompt,
            tmp.path(),
            &tmp.path().join("log.txt"),
            deadline,
            clock,
            &Stop::default(),
            &mut || TickAction::Continue,
        );
        (outcome, tmp)
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_runs_in_the_folder_with_its_output_logged_and_the_night_variables() {
        let clock = super::super::clock::ManualClock::new(at(23, 0));
        let (outcome, tmp) = run(
            "printf 'hello from %s in %s night=%s\\n' \"$1\" \"$(basename \"$PWD\")\" \"$ORBIX_NIGHT\" > out.txt",
            "the prompt",
            at(7, 30) + time::Duration::days(1),
            &clock,
        );
        assert_eq!(outcome, Outcome::Ok);
        assert_eq!(
            std::fs::read_to_string(tmp.path().join("out.txt")).unwrap(),
            format!(
                "hello from the prompt in {} night=1\n",
                tmp.path().file_name().unwrap().to_string_lossy()
            )
        );
        // The prompt is `$1` and `sh` itself writes nothing to the log.
        assert!(std::fs::read_to_string(tmp.path().join("log.txt"))
            .unwrap()
            .is_empty());
    }

    #[cfg(unix)]
    #[test]
    fn a_limit_message_ends_the_turn_with_its_reset_time_and_a_failure_is_reported() {
        let clock = super::super::clock::ManualClock::new(at(23, 0));
        let (outcome, _) = run(
            "echo 'working on it'; echo \"You've hit your limit · resets 3am\"; exit 1",
            "p",
            at(7, 30) + time::Duration::days(1),
            &clock,
        );
        assert_eq!(
            outcome,
            Outcome::Limit(Some(at(3, 0) + time::Duration::days(1)))
        );
        let (outcome, _) = run(
            "echo 'Error: 429 Too Many Requests' >&2; exit 1",
            "p",
            at(7, 30) + time::Duration::days(1),
            &clock,
        );
        assert_eq!(outcome, Outcome::Limit(None));
        let (outcome, tmp) = run(
            "echo 'the build failed: missing crate' >&2; exit 3",
            "p",
            at(7, 30) + time::Duration::days(1),
            &clock,
        );
        assert_eq!(
            outcome,
            Outcome::Failed("exit 3: the build failed: missing crate".into())
        );
        assert!(std::fs::read_to_string(tmp.path().join("log.txt"))
            .unwrap()
            .contains("missing crate"));
        // A long successful reply that mentions a limit early on is a finished task.
        let (outcome, _) = run(
            "python3 -c 'print(\"hit your limit\"); print(\"x\"*5000)' 2>/dev/null || echo",
            "p",
            at(7, 30) + time::Duration::days(1),
            &clock,
        );
        assert_eq!(outcome, Outcome::Ok);
    }

    #[cfg(unix)]
    #[test]
    fn a_deadline_a_stop_or_a_tick_ends_the_run_and_kills_what_it_started() {
        let clock = super::super::clock::ManualClock::new(at(23, 0));
        // The deadline has passed: nothing runs.
        let (outcome, tmp) = run("echo ran > out.txt", "p", at(22, 0), &clock);
        assert_eq!(outcome, Outcome::Timeout(at(23, 0)));
        assert!(!tmp.path().join("out.txt").exists());
        // The tick stops a long run, and the process group goes with it. The tool
        // writes its own pid, so the check never matches an unrelated process.
        let tmp = TempDir::new("runner-stop");
        let tool_pid = tmp.path().join("tool.pid");
        let mut ticks = 0;
        let outcome = invoke(
            &sh(&format!(
                "sleep 30 & echo $! > '{}'; wait",
                tool_pid.display()
            )),
            &Matcher::new(&[]),
            "p",
            tmp.path(),
            &tmp.path().join("log.txt"),
            at(7, 30) + time::Duration::days(1),
            &clock,
            &Stop::default(),
            &mut || {
                ticks += 1;
                if ticks >= 2 {
                    TickAction::Stop
                } else {
                    TickAction::Continue
                }
            },
        );
        assert_eq!(outcome, Outcome::Stopped);
        assert!(ticks >= 2);
        let tool: libc::pid_t = std::fs::read_to_string(&tool_pid)
            .unwrap()
            .trim()
            .parse()
            .unwrap();
        let alive = || {
            // SAFETY: signal 0 only checks that the process exists.
            unsafe { libc::kill(tool, 0) == 0 }
        };
        let mut left = alive();
        for _ in 0..20 {
            if !left {
                break;
            }
            std::thread::sleep(Duration::from_millis(50));
            left = alive();
        }
        assert!(!left, "a tool the agent started is still running: {tool}");
        // Ctrl-C: the stop flag ends the run before anything starts.
        let stop = Stop::default();
        stop.stop();
        assert!(stop.stopped());
        let tmp = TempDir::new("runner-stopped");
        let outcome = invoke(
            &sh("echo ran > out.txt"),
            &Matcher::new(&[]),
            "p",
            tmp.path(),
            &tmp.path().join("log.txt"),
            at(7, 30) + time::Duration::days(1),
            &clock,
            &stop,
            &mut || TickAction::Continue,
        );
        assert_eq!(outcome, Outcome::Interrupted);
        assert!(!tmp.path().join("out.txt").exists());
        let other = Stop::default();
        assert!(!other.stopped());
    }

    #[cfg(unix)]
    #[test]
    fn an_agent_that_cannot_start_is_a_failure_not_a_panic() {
        let clock = super::super::clock::ManualClock::new(at(23, 0));
        let tmp = TempDir::new("runner-missing");
        let mut agent = sh("echo hi");
        agent.command = Vec::new();
        assert_eq!(
            invoke(
                &agent,
                &Matcher::new(&[]),
                "p",
                tmp.path(),
                &tmp.path().join("log"),
                at(7, 30) + time::Duration::days(1),
                &clock,
                &Stop::default(),
                &mut || TickAction::Continue
            ),
            Outcome::Failed("empty command".into())
        );
        let mut missing = sh("echo hi");
        missing.command = vec!["/no/such/orbix-agent-xyz".into()];
        assert!(matches!(
            invoke(&missing, &Matcher::new(&[]), "p", tmp.path(), &tmp.path().join("log"), at(7, 30) + time::Duration::days(1), &clock, &Stop::default(), &mut || TickAction::Continue),
            Outcome::Failed(msg) if msg.starts_with("could not start")
        ));
    }
}
