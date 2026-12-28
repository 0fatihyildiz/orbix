//! One agent's night: claim a task, run it for a phase, handle how the run
//! ended, and look for the next task until the wake time, a reserve, three
//! failures in a row, or nothing left ends it.

use std::sync::Mutex;
use std::time::Instant;

use super::{any_takeable, choose, clock_of, format_hm, reserve_hit, reserve_idle, Night, Shared};
use crate::night::events::{self};
use crate::night::prompts;
use crate::night::runner::{self, Outcome, TickAction};
use crate::night::tasks::{self, Phase, Status};
use crate::night::usage;
use crate::night::util;
use crate::night::util::Checkpoint;

/// How often the budget is read while an agent runs.
const CHECK_EVERY: std::time::Duration = std::time::Duration::from_secs(60);
/// How often a long run is checkpointed.
const CHECKPOINT_EVERY: std::time::Duration = std::time::Duration::from_secs(15 * 60);
/// How long a worker with nothing to claim waits before looking again.
const IDLE_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

pub(super) fn worker(i: usize, shared: &Mutex<Shared>, night: &Night<'_>) {
    let lock = || {
        shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    };
    let (agent, matcher) = {
        let s = lock();
        let a = s.agents[i].agent.clone();
        let m = crate::night::limits::Matcher::new(&a.limit_patterns);
        (a, m)
    };
    let me = agent.name.clone();
    let wake = night.schedule.wake;
    let retry_minutes = night.schedule.retry_minutes;
    let live_usage = agent.usage != crate::night::agents::UsageKind::None;
    let has_reserve = agent.reserve_percent.is_some() || agent.weekly_reserve_percent.is_some();
    loop {
        let now = night.now();
        if now >= wake || night.stop.stopped() {
            break;
        }
        let (blocked, retired) = {
            let s = lock();
            (s.agents[i].blocked_until, s.agents[i].retired)
        };
        if retired {
            break;
        }
        if night.budget_hit() {
            // The breach is journaled already; every agent of the night stops here.
            lock().agents[i].retired = true;
            night.emit(
                events::kind::IDLE,
                &me,
                "",
                "the night spent its --max-cost, so it is done for tonight",
            );
            break;
        }
        if let Some(until) = blocked {
            if until > now {
                if until >= wake {
                    lock().agents[i].retired = true;
                    night.emit(
                        events::kind::IDLE,
                        &me,
                        "",
                        &format!(
                            "resets at {}, after your wake time, so it is done for tonight",
                            clock_of(until, now)
                        ),
                    );
                    break;
                }
                night.clock.sleep_until(until.min(wake), night.stop.flag());
                continue;
            }
            lock().agents[i].blocked_until = None;
            night.emit(events::kind::BACK, &me, "", "window reset, back to work");
        }
        if has_reserve && live_usage {
            let current = usage::read(&agent, night.clock);
            if let Some(hit) = reserve_hit(&agent, &current) {
                let mut s = lock();
                s.agents[i].retired = true;
                s.agents[i].weekly_reserved = hit.2;
                s.agents[i].morning_reserved = !hit.2;
                drop(s);
                night.emit(events::kind::IDLE, &me, "", &reserve_idle(hit));
                break;
            }
        }
        if night.now() >= wake || night.stop.stopped() {
            break;
        }
        let picked = {
            let mut s = lock();
            let now = night.now();
            let ready_peers: Vec<String> = s
                .agents
                .iter()
                .enumerate()
                .filter(|(j, a)| {
                    *j != i && !a.retired && a.blocked_until.is_none_or(|until| until <= now)
                })
                .map(|(_, a)| a.agent.name.clone())
                .collect();
            let peers: Vec<&str> = ready_peers.iter().map(String::as_str).collect();
            match choose(&s.tasks, &me, &peers) {
                Some(idx) => {
                    s.tasks[idx].status = Status::Running;
                    Some((idx, s.tasks[idx].clone()))
                }
                None => None,
            }
        };
        let Some((idx, task)) = picked else {
            // Nothing to claim: wait while another agent may free a task, else retire.
            let busy = {
                let s = lock();
                let other_active = s
                    .agents
                    .iter()
                    .enumerate()
                    .any(|(j, a)| j != i && !a.retired);
                (other_active && any_takeable(&s.tasks))
                    || s.tasks.iter().any(|t| t.status == Status::Running)
            };
            if busy {
                night.clock.pause(IDLE_WAIT, night.stop.flag());
                continue;
            }
            lock().agents[i].retired = true;
            night.emit(events::kind::IDLE, &me, "", "nothing left to work on");
            break;
        };
        if task.last_agent.as_deref().is_some_and(|prev| prev != me) {
            night.emit(events::kind::HANDOFF, &me, &task.slug, "");
        }
        let grilling = matches!(task.phase(), Phase::Grill);
        let brief = prompts::Brief {
            kind: &task.kind,
            in_subdir: task.branch.is_some(),
        };
        let (prompt, label) = match task.phase() {
            Phase::Grill => (prompts::grill(&brief), "grilling"),
            Phase::Build { continuing } => (
                prompts::build(
                    &brief,
                    if continuing {
                        prompts::BuildMode::Continuing
                    } else {
                        prompts::BuildMode::Fresh
                    },
                ),
                "building",
            ),
        };
        let started = night.now();
        let (deadline, capped_by_wake) = night.schedule.run_deadline(started);
        let phase_detail = if capped_by_wake {
            format!(
                "{label} · last {} before wake",
                util::format_span((deadline - started).whole_seconds())
            )
        } else {
            format!(
                "{label} · {} left",
                util::format_span((deadline - started).whole_seconds())
            )
        };
        night.emit(events::kind::PHASE, &me, &task.slug, &phase_detail);
        let run_no = task.runs + 1;
        let logs = task.state_dir().join("logs");
        let _ = std::fs::create_dir_all(&logs);
        let log_path = logs.join(format!("{run_no:02}-{me}-{label}.log"));
        let mut last_save = Instant::now();
        let mut last_check = Instant::now();
        let mut low_saved = false;
        // Why the tick asked to stop (a reserve), with whether it was the weekly one.
        let mut reserve_stop: Option<(String, bool)> = None;
        let mut budget_stop = false;
        // What the run's hooks have reported so far, as a byte offset into its cost file.
        let mut cost_offset = 0_u64;
        let mut tick = || -> TickAction {
            night.record_costs(&me, &log_path, &mut cost_offset);
            if night.budget_hit() {
                budget_stop = true;
                return TickAction::Stop;
            }
            if last_check.elapsed() >= CHECK_EVERY {
                last_check = Instant::now();
                if live_usage {
                    let current = usage::read(&agent, night.clock);
                    if let Some((left, reserve, weekly)) = reserve_hit(&agent, &current) {
                        low_saved = true;
                        let shown = util::set_percent(reserve);
                        reserve_stop = Some((
                            if weekly {
                                format!("{left:.0}% of the week left, weekly reserve {shown}%")
                            } else {
                                format!("{left:.0}% left, reserve {shown}%")
                            },
                            weekly,
                        ));
                    } else if let Some(left) = current
                        .min_left_percent()
                        .filter(|left| !low_saved && *left <= night.save_at)
                    {
                        low_saved = true;
                        let why = format!("{left:.0}% left");
                        if let Checkpoint::Saved(stat) = tasks::checkpoint(
                            &task.dir,
                            &format!("orbix night: {me} saved mid-run ({why})"),
                        ) {
                            night.emit(
                                events::kind::SAVED,
                                &me,
                                &task.slug,
                                &format!("{why} · {stat}"),
                            );
                            night.refresh(shared);
                        }
                    }
                }
            }
            if reserve_stop.is_none() && last_save.elapsed() >= CHECKPOINT_EVERY {
                let why = "checkpoint";
                match tasks::checkpoint(
                    &task.dir,
                    &format!("orbix night: {me} saved mid-run ({why})"),
                ) {
                    Checkpoint::Saved(stat) => {
                        night.emit(
                            events::kind::SAVED,
                            &me,
                            &task.slug,
                            &format!("{why} · {stat}"),
                        );
                        night.refresh(shared);
                    }
                    Checkpoint::NothingNew => {}
                    Checkpoint::Failed => {}
                }
                last_save = Instant::now();
            }
            if reserve_stop.is_some() {
                TickAction::Stop
            } else {
                TickAction::Continue
            }
        };
        let outcome = runner::invoke(
            &agent,
            &matcher,
            &prompt,
            &task.dir,
            &log_path,
            deadline,
            night.clock,
            night.stop,
            &mut tick,
        );
        // `invoke` has ended the agent and its tools, and no other worker can claim the
        // task until it goes back to Pending below, so a lock still here was left by a
        // killed git. Left in place, it would refuse the save after this run and every later one.
        tasks::clear_stale_index_lock(&task.dir);
        // Write NOTES.md and checkpoint while this worker still owns the task, so another
        // worker cannot claim it before the handoff note and commit finish.
        let ended_externally = matches!(outcome, Outcome::Interrupted)
            || matches!(outcome, Outcome::Timeout(at) if at >= wake)
            || (matches!(outcome, Outcome::Timeout(_)) && night.stop.stopped());
        let stop_reason = match &outcome {
            Outcome::Ok => None,
            Outcome::Limit(_) => Some("it hit its usage limit".to_string()),
            Outcome::Stopped => Some(if budget_stop {
                "the night spent its --max-cost".to_string()
            } else {
                reserve_stop
                    .as_ref()
                    .map(|(reason, _)| format!("it reached its reserve ({reason})"))
                    .unwrap_or_else(|| "it was stopped".to_string())
            }),
            Outcome::Interrupted => Some("you stopped the night".to_string()),
            Outcome::Timeout(at) if *at >= wake => {
                Some("the night ended at your wake time".to_string())
            }
            Outcome::Timeout(_) => Some("its run took too long".to_string()),
            Outcome::Failed(_) => Some("it exited with an error".to_string()),
        };
        if let Some(why) = &stop_reason {
            let tail = util::read_tail(&log_path, 4096);
            let last = tail
                .lines()
                .rev()
                .find(|l| !l.trim().is_empty())
                .unwrap_or("");
            let _ = tasks::note_stop(
                &task.dir,
                &task.state_dir(),
                &me,
                why,
                &util::cut(last, 160),
                &format_hm(night.now()),
            );
        }
        let msg = format!(
            "orbix night: {me} run {run_no} ({label}){}",
            stop_reason
                .as_deref()
                .map(|why| format!(", stopped: {why}"))
                .unwrap_or_default()
        );
        if let Checkpoint::Saved(stat) = tasks::checkpoint(&task.dir, &msg) {
            night.emit(events::kind::SAVED, &me, &task.slug, &stat);
        }
        let mut s = lock();
        let st = &mut s.agents[i];
        st.runs += 1;
        st.worked_seconds += (night.now() - started).whole_seconds().max(0);
        let mut retire = false;
        match &outcome {
            Outcome::Limit(reset) => {
                st.limits += 1;
                st.failures_in_row = 0;
                let until = reset
                    .filter(|r| *r > night.now())
                    .unwrap_or_else(|| night.now() + time::Duration::minutes(retry_minutes as i64));
                st.blocked_until = Some(until);
                night.emit(
                    events::kind::LIMIT,
                    &me,
                    &task.slug,
                    &format!(
                        "back at {} · {} goes back in the queue",
                        clock_of(until, night.now()),
                        task.slug
                    ),
                );
            }
            Outcome::Ok => st.failures_in_row = 0,
            Outcome::Stopped => {
                st.failures_in_row = 0;
                st.retired = true;
                if let Some((_, weekly)) = &reserve_stop {
                    st.weekly_reserved = *weekly;
                    st.morning_reserved = !*weekly;
                }
                let reached = match &reserve_stop {
                    Some((reason, true)) => format!("{reason}, weekly reserve"),
                    Some((reason, false)) => format!("{reason}, morning reserve"),
                    None => "stopped".to_string(),
                };
                night.emit(
                    events::kind::IDLE,
                    &me,
                    &task.slug,
                    &format!(
                        "reached its {reached} · {} goes back in the queue",
                        task.slug
                    ),
                );
            }
            Outcome::Interrupted => {}
            Outcome::Timeout(_) if ended_externally => {}
            Outcome::Failed(_) | Outcome::Timeout(_) => {
                st.failures_in_row += 1;
                retire = st.failures_in_row >= 3;
                st.retired = retire;
            }
        }
        let t = &mut s.tasks[idx];
        t.runs += 1;
        t.last_agent = Some(me.clone());
        if !t.agents.contains(&me) {
            t.agents.push(me.clone());
        }
        t.status = Status::Pending;
        if matches!(outcome, Outcome::Limit(_)) {
            if !t.limited_by.contains(&me) {
                t.limited_by.push(me.clone());
            }
        } else {
            t.limited_by.clear();
        }
        let slug = t.slug.clone();
        match &outcome {
            Outcome::Ok if grilling => {
                if t.state_file("SPEC.md").is_file() {
                    night.emit(events::kind::MADE, &me, &slug, "SPEC.md");
                } else {
                    t.failures += 1;
                    night.emit(
                        events::kind::FAIL,
                        &me,
                        &slug,
                        "finished without writing SPEC.md",
                    );
                }
            }
            Outcome::Ok if t.finished() => {
                t.status = Status::Done;
                night.emit(events::kind::DONE, &me, &slug, "");
            }
            Outcome::Ok => night.emit(events::kind::MADE, &me, &slug, "progress saved"),
            Outcome::Failed(msg) => {
                t.failures += 1;
                night.emit(events::kind::FAIL, &me, &slug, msg);
            }
            Outcome::Timeout(_) if ended_externally => {}
            Outcome::Timeout(_) => {
                t.failures += 1;
                night.emit(
                    events::kind::FAIL,
                    &me,
                    &slug,
                    &format!(
                        "still running after {} min, stopped it",
                        night.schedule.run_minutes
                    ),
                );
            }
            _ => {}
        }
        if t.status != Status::Done && t.failures >= 3 {
            t.status = Status::Failed;
            t.note.push_str("\n(gave up after repeated failures)");
        }
        if retire {
            night.emit(
                events::kind::RETIRE,
                &me,
                "",
                "stopped after 3 failures in a row",
            );
        }
        drop(s);
        night.refresh(shared);
    }
}
