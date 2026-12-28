//! Budgets: the most a task may spend before Orbix stops it. A budget is
//! registered when a run, a spawned agent, or a night starts with `--max-cost`
//! (or `[budgets] default_max_cost`), covers the panes or the task id it owns,
//! and is charged by every ledger entry that names one of them.
//!
//! A breach is journaled first, in the same step that detects it, so the line
//! is there even when the pane is already gone or the stop fails; the stop
//! itself is left to the caller, who knows how to close panes. Each budget
//! journals and stops once.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use super::{Draft, Entry, Ledger, Usd};
use crate::security::audit::{Actor, AuditJournal, Outcome};

/// The journal method of a budget breach.
pub(crate) const EXCEEDED_JOURNAL_METHOD: &str = "budget.exceeded";

/// What a budget is attached to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum BudgetKind {
    /// An `orchestrate run`: its worker panes.
    Run,
    /// One `agent spawn`: the pane it created.
    Agent,
    /// A night: every entry that names the night's task id.
    Night,
}

/// The task id of a night's budget: `night:<folder>`.
pub(crate) fn night_task_id(folder: &str) -> String {
    format!("night:{folder}")
}

struct Budget {
    kind: BudgetKind,
    /// The task its entries name, when the budget has one (a run id, a night id).
    task: Option<String>,
    panes: BTreeSet<String>,
    /// The terminal each pane showed when the budget was registered; a pane
    /// that shows something else is no longer the budget's to close.
    terminals: BTreeMap<String, String>,
    max: Usd,
    spent: Usd,
    breached: Option<Entry>,
}

/// A budget that a ledger entry just pushed past its limit.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Breach {
    pub id: String,
    pub kind: BudgetKind,
    pub task: Option<String>,
    pub max: Usd,
    pub spent: Usd,
    /// `entry` is the ledger entry that crossed the limit.
    pub entry: Entry,
    /// Panes still owned by the budget, with the terminal each must still show.
    pub panes: BTreeMap<String, String>,
}

/// A recorded entry and the budgets it breached, if any.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Recorded {
    pub entry: Entry,
    pub breaches: Vec<Breach>,
}

static BUDGETS: Mutex<BTreeMap<String, Budget>> = Mutex::new(BTreeMap::new());

fn with_budgets<T>(update: impl FnOnce(&mut BTreeMap<String, Budget>) -> T) -> T {
    let mut budgets = BUDGETS
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    update(&mut budgets)
}

/// The limit in force: the flag's when it names one, else the config default
/// when that is above zero.
pub(crate) fn effective_limit(flag: Option<Usd>, default: Usd) -> Option<Usd> {
    flag.or_else(|| (!default.is_zero()).then_some(default))
}

/// Registers a budget of `max` for `id` over `panes` (pane id, terminal id).
/// A limit at or below zero registers nothing: that budget never stops work.
pub(crate) fn register(
    id: &str,
    kind: BudgetKind,
    task: Option<String>,
    panes: impl IntoIterator<Item = (String, String)>,
    max: Usd,
) {
    if max.is_zero() || max.is_negative() {
        return;
    }
    let mut terminals = BTreeMap::new();
    let mut pane_ids = BTreeSet::new();
    for (pane_id, terminal_id) in panes {
        pane_ids.insert(pane_id.clone());
        terminals.insert(pane_id, terminal_id);
    }
    with_budgets(|budgets| match budgets.get_mut(id) {
        Some(budget) => {
            budget.panes.extend(pane_ids);
            budget.terminals.extend(terminals);
            budget.max = max;
        }
        None => {
            budgets.insert(
                id.to_owned(),
                Budget {
                    kind,
                    task,
                    panes: pane_ids,
                    terminals,
                    max,
                    spent: Usd::ZERO,
                    breached: None,
                },
            );
        }
    });
}

/// Adds panes (pane id, terminal id) to a registered budget; nothing for an
/// unknown or unbounded id, so a run without `--max-cost` stays free.
pub(crate) fn add_panes(id: &str, panes: impl IntoIterator<Item = (String, String)>) {
    with_budgets(|budgets| {
        if let Some(budget) = budgets.get_mut(id) {
            for (pane_id, terminal_id) in panes {
                budget.panes.insert(pane_id.clone());
                budget.terminals.insert(pane_id, terminal_id);
            }
        }
    });
}

/// What `id` has spent against its budget, when it has one.
pub(crate) fn spent(id: &str) -> Option<Usd> {
    with_budgets(|budgets| budgets.get(id).map(|budget| budget.spent))
}

/// Forgets a budget: its task ended, so later entries in its panes are free.
pub(crate) fn forget(id: &str) {
    with_budgets(|budgets| {
        budgets.remove(id);
    });
}

/// A pane whose terminal is gone leaves every budget, so nothing that runs
/// in a pane of that id from here on charges a task that is over.
pub(crate) fn forget_terminal(terminal_id: &str) {
    with_budgets(|budgets| {
        for budget in budgets.values_mut() {
            let panes: Vec<String> = budget
                .terminals
                .iter()
                .filter(|(_, shown)| shown.as_str() == terminal_id)
                .map(|(pane, _)| pane.clone())
                .collect();
            for pane in panes {
                budget.panes.remove(&pane);
                budget.terminals.remove(&pane);
            }
        }
        budgets.retain(|_, budget| !(budget.kind == BudgetKind::Agent && budget.panes.is_empty()));
    });
}

/// An agent was released from its pane (it exited, or its name went): its own
/// budget ends with it, and the pane stays in the run or night budget that
/// holds it until the pane closes. A cost report the agent's hooks send after
/// the exit was seen (a Stop or SessionEnd hook) still lands in that pane and
/// must still be charged.
pub(crate) fn release_agent(terminal_id: &str) {
    with_budgets(|budgets| {
        budgets.retain(|_, budget| {
            let own = budget.kind == BudgetKind::Agent
                && budget
                    .terminals
                    .values()
                    .any(|shown| shown.as_str() == terminal_id);
            !own
        });
    });
}

/// The task a pane's entries are attributed to: the run or night that budgets it.
pub(crate) fn task_for_pane(pane_id: &str) -> Option<String> {
    with_budgets(|budgets| {
        budgets
            .values()
            .find(|budget| budget.panes.contains(pane_id))
            .and_then(|budget| budget.task.clone())
    })
}

/// Spends `entry` against every budget that owns its pane or names its task,
/// and returns the ones it just breached. Every budget matches once per entry.
fn charge(entry: &Entry) -> Vec<Breach> {
    with_budgets(|budgets| {
        let mut breached = Vec::new();
        for (id, budget) in budgets.iter_mut() {
            let owns = match (&entry.body.pane_id, &budget.task) {
                (Some(pane), _) if budget.panes.contains(pane) => true,
                (_, Some(task)) => entry.body.task.as_deref() == Some(task.as_str()),
                _ => false,
            };
            if !owns || budget.breached.is_some() {
                continue;
            }
            budget.spent = budget.spent.saturating_add(entry.body.cost_usd);
            if budget.spent > budget.max {
                budget.breached = Some(entry.clone());
                breached.push(Breach {
                    id: id.clone(),
                    kind: budget.kind,
                    task: budget.task.clone(),
                    max: budget.max,
                    spent: budget.spent,
                    entry: entry.clone(),
                    panes: budget.terminals.clone(),
                });
            }
        }
        breached
    })
}

/// Appends `draft` to `ledger` and charges the budgets the entry belongs to.
/// An entry that names no task gets the task of the run or night that budgets
/// its pane. Every new breach is journaled here, before anyone tries to stop
/// anything, so the line exists even when the pane is already gone. `None`
/// when the ledger is disabled or the entry could not be written.
pub(crate) fn record(ledger: &Ledger, audit: &AuditJournal, mut draft: Draft) -> Option<Recorded> {
    if draft.task.is_none() {
        if let Some(pane_id) = draft.pane_id.as_deref() {
            draft.task = task_for_pane(pane_id);
        }
    }
    let entry = ledger.append(draft)?;
    let breaches = charge(&entry);
    for breach in &breaches {
        audit.append(
            Actor::System,
            EXCEEDED_JOURNAL_METHOD,
            journal_record(breach),
            Outcome::Ok,
            None,
        );
    }
    // Export is opt-in and non-blocking; a disabled exporter drops these at once.
    crate::otel::ledger_entry(&entry);
    for breach in &breaches {
        crate::otel::budget_breach(breach.task.as_deref().or(Some(breach.id.as_str())));
    }
    Some(Recorded { entry, breaches })
}

/// The journal parameters of a breach: what was limited, by how much, and what
/// pushed it over. Redacted by the journal like every other line.
pub(crate) fn journal_record(breach: &Breach) -> serde_json::Value {
    let body = &breach.entry.body;
    serde_json::json!({
        "budget": breach.id,
        "kind": breach.kind,
        "task": breach.task,
        "limit_usd": breach.max,
        "spent_usd": breach.spent,
        "entry": body.id,
        "entry_cost_usd": body.cost_usd,
        "pane_id": body.pane_id,
        "agent": body.agent,
        "source": body.source,
    })
}

/// Stops every breached budget: a run is marked `budget_exceeded`, and each
/// pane the budget still owns (pane id, the terminal it must still show) is
/// handed to `close`. A pane that is gone or reused is simply not closed.
pub(crate) fn stop(breaches: &[Breach], mut close: impl FnMut(&str, &str)) {
    for breach in breaches {
        if breach.kind == BudgetKind::Run {
            crate::api::orchestrate::mark_budget_exceeded(&breach.id);
        }
        if breach.kind == BudgetKind::Night {
            crate::night::budget_exceeded(&breach.id);
        }
        for (pane_id, terminal_id) in &breach.panes {
            close(pane_id, terminal_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ledger::{CostSoFar, Report, Source};

    fn draft(pane: &str, task: Option<&str>, cost: &str) -> Draft {
        Draft {
            source: Source::Hook,
            pane_id: Some(pane.into()),
            agent: Some("pi".into()),
            kind: Some("pi".into()),
            model: None,
            task: task.map(str::to_owned),
            cost: Usd::parse(cost).unwrap(),
            tokens_in: 0,
            tokens_out: 0,
            session: None,
            session_cost: None,
            note: None,
        }
    }

    fn record_into(ledger: &Ledger, audit: &AuditJournal, draft: Draft) -> Option<Recorded> {
        record(ledger, audit, draft)
    }

    fn dir(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("orbix-budget-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn budgets_charge_panes_and_tasks_and_breach_once() {
        // The budget registry is one for the whole process: tests that touch it
        // take the shared lock, so their panes and tasks never meet.
        let _registry = crate::config::test_config_env_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let dir = dir("charge");
        let ledger = Ledger::open(dir.join("ledger.jsonl"));
        let audit = AuditJournal::open(dir.join("audit.jsonl"));
        register(
            "budget-test-run",
            BudgetKind::Run,
            Some("budget-test-run".into()),
            [("w1:p1".to_owned(), "t1".to_owned())],
            Usd::parse("1").unwrap(),
        );
        register(
            &night_task_id("x"),
            BudgetKind::Night,
            Some(night_task_id("x")),
            [],
            Usd::parse("2").unwrap(),
        );
        let first = record_into(&ledger, &audit, draft("w1:p1", None, "0.42"))
            .unwrap()
            .entry;
        assert_eq!(first.body.cost_usd.to_decimal(), "0.42");
        assert_eq!(first.body.task.as_deref(), Some("budget-test-run"));
        // A task match charges the night budget too.
        record_into(
            &ledger,
            &audit,
            draft("w9:p9", Some(&night_task_id("x")), "0.5"),
        )
        .unwrap();
        let exact = record_into(&ledger, &audit, draft("w1:p1", None, "0.58")).unwrap();
        assert!(
            exact.breaches.is_empty(),
            "exactly at the limit does not stop"
        );
        let over = record_into(&ledger, &audit, draft("w1:p1", None, "0.01")).unwrap();
        assert_eq!(
            over.breaches.len(),
            1,
            "spent {:?} of {:?}",
            spent("budget-test-run"),
            over.entry.body.cost_usd
        );
        assert_eq!(over.breaches[0].spent.to_decimal(), "1.01");
        assert_eq!(over.breaches[0].max.to_decimal(), "1");
        let again = record_into(&ledger, &audit, draft("w1:p1", None, "5")).unwrap();
        assert!(
            again.breaches.is_empty(),
            "a breached budget journals and stops once"
        );
        let journal = crate::security::audit::read_chain::<crate::security::audit::Record>(
            &dir.join("audit.jsonl"),
        )
        .unwrap();
        let lines: Vec<_> = journal
            .iter()
            .filter(|record| record.body.method == EXCEEDED_JOURNAL_METHOD)
            .collect();
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].body.actor, Actor::System);
        assert_eq!(lines[0].body.params["budget"], "budget-test-run");
        assert_eq!(lines[0].body.params["limit_usd"], "1");
        assert_eq!(lines[0].body.params["spent_usd"], "1.01");
        assert_eq!(lines[0].body.params["entry"], over.entry.body.id);
        assert_eq!(lines[0].body.params["pane_id"], "w1:p1");
        forget("budget-test-run");
        forget(&night_task_id("x"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn zero_or_negative_limits_register_nothing() {
        // The budget registry is one for the whole process: tests that touch it
        // take the shared lock, so their panes and tasks never meet.
        let _registry = crate::config::test_config_env_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        register("budget-test-zero", BudgetKind::Agent, None, [], Usd::ZERO);
        register(
            "budget-test-negative",
            BudgetKind::Agent,
            None,
            [],
            Usd::parse("-1").unwrap(),
        );
        assert!(spent("budget-test-zero").is_none());
        assert!(spent("budget-test-negative").is_none());
        assert_eq!(
            effective_limit(None, Usd::ZERO),
            None,
            "0 means no default budget"
        );
        assert_eq!(
            effective_limit(Some(Usd::parse("0.5").unwrap()), Usd::parse("2").unwrap()),
            Some(Usd::parse("0.5").unwrap()),
            "the flag wins over the default"
        );
        assert_eq!(
            effective_limit(None, Usd::parse("2").unwrap()),
            Some(Usd::parse("2").unwrap())
        );
    }

    #[test]
    fn an_ended_agent_leaves_its_own_budget_and_its_pane_stays_in_the_runs() {
        // The budget registry is one for the whole process: tests that touch it
        // take the shared lock, so their panes and tasks never meet.
        let _registry = crate::config::test_config_env_lock()
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        register(
            "budget-forget-agent",
            BudgetKind::Agent,
            None,
            [("w1:p1".to_owned(), "t1".to_owned())],
            Usd::parse("1").unwrap(),
        );
        register(
            "budget-forget-run",
            BudgetKind::Run,
            Some("budget-forget-run".into()),
            [
                ("w1:p1".to_owned(), "t1".to_owned()),
                ("w1:p2".to_owned(), "t2".to_owned()),
            ],
            Usd::parse("5").unwrap(),
        );
        // Another pane's agent budget is not this terminal's.
        register(
            "budget-forget-other",
            BudgetKind::Agent,
            None,
            [("w1:p9".to_owned(), "t9".to_owned())],
            Usd::parse("1").unwrap(),
        );
        release_agent("t1");
        assert!(
            spent("budget-forget-agent").is_none(),
            "the agent's budget went with it"
        );
        assert!(spent("budget-forget-other").is_some());
        let run = spent("budget-forget-run").expect("the run still goes");
        assert_eq!(run, Usd::ZERO);
        let dir = dir("forget");
        let ledger = Ledger::open(dir.join("ledger.jsonl"));
        let audit = AuditJournal::open(dir.join("audit.jsonl"));
        // A cost report that lands after the exit was seen still charges the run.
        let entry = record_into(&ledger, &audit, draft("w1:p1", None, "9")).unwrap();
        assert_eq!(
            entry.entry.body.task.as_deref(),
            Some("budget-forget-run"),
            "{:?}",
            entry.entry.body.task
        );
        assert_eq!(spent("budget-forget-run"), Some(Usd::parse("9").unwrap()));
        assert_eq!(entry.breaches.len(), 1, "the run's limit is 5");
        assert_eq!(task_for_pane("w1:p1").as_deref(), Some("budget-forget-run"));
        // The pane itself gone: it leaves the run, and charges nothing more.
        forget_terminal("t1");
        assert!(task_for_pane("w1:p1").is_none());
        let entry = record_into(&ledger, &audit, draft("w1:p1", None, "9")).unwrap();
        assert!(
            entry.entry.body.task.is_none(),
            "{:?}",
            entry.entry.body.task
        );
        assert!(entry.breaches.is_empty());
        assert_eq!(task_for_pane("w1:p2").as_deref(), Some("budget-forget-run"));
        // The run ends: its budget goes, and its other pane is free too.
        forget("budget-forget-run");
        assert!(spent("budget-forget-run").is_none());
        assert!(task_for_pane("w1:p2").is_none());
        forget("budget-forget-other");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn ledger_delta_turns_a_session_total_into_the_new_spend() {
        let dir = dir("delta");
        let ledger = Ledger::open(dir.join("ledger.jsonl"));
        let audit = AuditJournal::open(dir.join("audit.jsonl"));
        let report = |usd: &str, tokens: u64| Report {
            agent: "claude".into(),
            model: Some("opus".into()),
            session: Some("s1".into()),
            increment: None,
            session_total: Some(CostSoFar {
                cost: Usd::parse(usd).unwrap(),
                tokens_in: tokens,
                tokens_out: tokens / 10,
            }),
        };
        let draft = ledger
            .report_draft(Source::Hook, "w7:p7", &report("1.50", 1_000), None, None)
            .unwrap();
        assert_eq!(draft.cost.to_decimal(), "1.5");
        assert!(record_into(&ledger, &audit, draft)
            .unwrap()
            .breaches
            .is_empty());
        let draft = ledger
            .report_draft(Source::Hook, "w7:p7", &report("2.10", 1_400), None, None)
            .unwrap();
        assert_eq!(draft.cost.to_decimal(), "0.6");
        assert_eq!(draft.tokens_in, 400);
        record_into(&ledger, &audit, draft).unwrap();
        let draft = ledger.report_draft(Source::Hook, "w7:p7", &report("2.10", 1_400), None, None);
        assert!(draft.is_none(), "a total that did not move adds no entry");
        let draft = ledger
            .report_draft(Source::Hook, "w7:p7", &report("0.30", 200), None, None)
            .unwrap();
        assert_eq!(
            draft.cost.to_decimal(),
            "0.3",
            "a total that went backwards is a new session"
        );
        record_into(&ledger, &audit, draft).unwrap();
        // A fresh ledger finds the last total in the file, so the delta survives a restart.
        let restarted = Ledger::open(dir.join("ledger.jsonl"));
        let draft = restarted
            .report_draft(Source::Hook, "w7:p7", &report("0.45", 300), None, None)
            .unwrap();
        assert_eq!(draft.cost.to_decimal(), "0.15");
        let entries = super::super::read(&dir.join("ledger.jsonl")).unwrap();
        assert_eq!(entries.len(), 3);
        assert_eq!(entries[0].body.session.as_deref(), Some("s1"));
        assert_eq!(
            entries[0].body.session_cost_usd,
            Some(Usd::parse("1.5").unwrap())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }
}
