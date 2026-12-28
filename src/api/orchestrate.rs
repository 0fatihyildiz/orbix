//! `orchestrate.run` / `orchestrate.status` / `orchestrate.stop`: declarative multi-agent
//! runs composed on the api connection thread from the primitives a lead would otherwise
//! type (`agent.spawn`, `agent.send`, `agent.get`, `agent.read`). Runs live in memory only.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::api::agent_spawn::{dispatch, encode_error, encode_success, start_agent_in_pane};
use crate::api::schema::{
    AgentDelivery, AgentInboxParams, AgentMessageMode, AgentReadParams, AgentSendParams,
    AgentSpawnParams, AgentStartParams, AgentStatus, ErrorBody, FanoutParams, IsolationRequest,
    Method, OrchestrateLayout, OrchestrateReportWorkers, OrchestrateRun, OrchestrateRunParams,
    OrchestrateRunSummary, OrchestrateStatus, OrchestrateTarget, OrchestrateWorker,
    OrchestrateWorkerReport, OrchestrateWorkerSpec, OrchestrateWorktree, PaneTarget, ReadFormat,
    ReadSource, ResponseResult, SplitDirection, WorktreeCreateParams, DEFAULT_FANOUT_KIND,
};
use crate::api::ApiRequestSender;
use crate::app::agents::valid_agent_team;
use crate::ledger::budget::{self, BudgetKind};
use crate::ledger::Usd;
use crate::security::Security;

const POLL_INTERVAL: Duration = Duration::from_millis(100);
/// A worker that shows no turn within this window after injection counts as settled.
const ACTIVITY_WINDOW: Duration = Duration::from_secs(5);
const DEFAULT_STARTUP_TIMEOUT_MS: u64 = 30_000;
const READ_TAIL_LINES: u32 = 40;
/// The most workers one fan-out may start: each is a pane with a paid agent
/// behind it, so a mistyped `--count` stops here.
pub(crate) const MAX_FANOUT_WORKERS: u32 = 32;
static RUNS: Mutex<BTreeMap<String, OrchestrateRun>> = Mutex::new(BTreeMap::new());
static NEXT_RUN_ID: AtomicU64 = AtomicU64::new(1);
/// Finished runs kept for `orchestrate.status` and `orchestrate.list`, on top
/// of every run still going: the newest ones, by start time.
const MAX_FINISHED_RUNS: usize = 200;

fn with_run<T>(run_id: &str, update: impl FnOnce(&mut OrchestrateRun) -> T) -> Option<T> {
    let (result, ended) = {
        let mut runs = RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let was_running = runs
            .get(run_id)
            .is_some_and(|run| !run.status.is_terminal());
        let result = runs.get_mut(run_id).map(update);
        let ended = was_running && runs.get(run_id).is_some_and(|run| run.status.is_terminal());
        if ended {
            prune_finished_runs(&mut runs);
        }
        (result, ended)
    };
    // The run is over, so its panes are the user's now: a later entry in one
    // of them must neither charge the finished run nor close the pane.
    if ended {
        budget::forget(run_id);
    }
    result
}

/// Forgets the finished runs beyond the newest [`MAX_FINISHED_RUNS`], oldest
/// start first. A run still going is never forgotten, however many there are.
fn prune_finished_runs(runs: &mut BTreeMap<String, OrchestrateRun>) {
    let finished = runs.values().filter(|run| run.status.is_terminal()).count();
    if finished <= MAX_FINISHED_RUNS {
        return;
    }
    let mut oldest: Vec<(u64, String)> = runs
        .values()
        .filter(|run| run.status.is_terminal())
        .map(|run| (run.created_at, run.run_id.clone()))
        .collect();
    oldest.sort();
    let forgotten = oldest.len() - MAX_FINISHED_RUNS;
    for (_, run_id) in oldest.into_iter().take(forgotten) {
        runs.remove(&run_id);
    }
}

fn run_status(run_id: &str) -> Option<OrchestrateStatus> {
    with_run(run_id, |run| run.status)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

fn invalid_plan(message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        code: "orchestrate_invalid_plan".into(),
        message: message.into(),
        candidates: Vec::new(),
        isolation: None,
    }
}

fn error_body(code: &str, message: impl Into<String>) -> ErrorBody {
    ErrorBody {
        code: code.into(),
        message: message.into(),
        candidates: Vec::new(),
        isolation: None,
    }
}

/// Decodes an encoded error response produced by [`dispatch`].
fn decode_error(response: String) -> ErrorBody {
    serde_json::from_str::<crate::api::schema::ErrorResponse>(&response)
        .map(|error| error.error)
        .unwrap_or_else(|_| error_body("internal_error", response))
}

fn settled(status: AgentStatus) -> bool {
    matches!(
        status,
        AgentStatus::Idle | AgentStatus::Done | AgentStatus::Blocked
    )
}

fn validate_plan(params: &OrchestrateRunParams) -> Result<(), ErrorBody> {
    if params.workers.is_empty() {
        return Err(invalid_plan("plan needs at least one worker"));
    }
    let mut names = BTreeSet::new();
    for worker in &params.workers {
        if !valid_agent_team(&worker.name) {
            return Err(error_body(
                "invalid_agent_name",
                format!(
                    "worker name {} must start with a lowercase letter and contain only lowercase letters, digits, '-' or '_' (1-32 characters)",
                    worker.name
                ),
            ));
        }
        if !names.insert(worker.name.as_str()) {
            return Err(invalid_plan(format!(
                "duplicate worker name {}",
                worker.name
            )));
        }
        let Some(kind) = crate::detect::parse_agent_label(&worker.kind) else {
            return Err(error_body(
                "unsupported_agent_kind",
                format!("unsupported interactive agent kind {}", worker.kind),
            ));
        };
        match worker.model.as_deref() {
            Some("") => {
                return Err(error_body(
                    "invalid_agent_model",
                    "agent model must not be empty",
                ))
            }
            Some(_) if crate::detect::interactive_agent_model_flag(kind).is_none() => {
                return Err(error_body(
                    "agent_model_unsupported",
                    format!("agent kind {} does not support a model flag", worker.kind),
                ))
            }
            _ => {}
        }
        if worker.task.trim().is_empty() {
            return Err(invalid_plan(format!(
                "worker {} needs a non-empty task",
                worker.name
            )));
        }
        if worker
            .args
            .iter()
            .any(|arg| arg.chars().any(char::is_control))
        {
            return Err(error_body(
                "invalid_agent_argument",
                "agent arguments cannot be encoded safely for the target shell",
            ));
        }
    }
    if params
        .team
        .as_deref()
        .is_some_and(|team| !valid_agent_team(team))
    {
        return Err(error_body(
            "invalid_agent_team",
            crate::app::agents::INVALID_AGENT_TEAM_MESSAGE,
        ));
    }
    Ok(())
}

/// The next run id. Fan-out takes one before it names its workers.
fn next_run_id() -> String {
    format!("r{}", NEXT_RUN_ID.fetch_add(1, Ordering::Relaxed))
}

fn register(run_id: String, params: &OrchestrateRunParams) {
    crate::otel::task_started(
        &run_id,
        "orbix.orchestrate.run",
        [
            (
                "run.id".to_owned(),
                crate::otel::otlp::Attr::Str(run_id.clone()),
            ),
            (
                "run.workers".to_owned(),
                crate::otel::otlp::Attr::Int(params.workers.len() as i64),
            ),
            (
                "run.max_cost_usd".to_owned(),
                crate::otel::otlp::Attr::Str(
                    params
                        .max_cost
                        .map(|cost| cost.to_decimal())
                        .unwrap_or_else(|| "none".into()),
                ),
            ),
        ]
        .into_iter()
        .collect(),
    );
    // The budget covers the worker panes as they appear; entries in them are
    // attributed to the run from here on.
    if let Some(max_cost) = budget::effective_limit(
        params.max_cost,
        Usd::from_micros(params.default_max_cost_micros),
    ) {
        budget::register(&run_id, BudgetKind::Run, Some(run_id.clone()), [], max_cost);
    }
    let run = OrchestrateRun {
        run_id: run_id.clone(),
        team: params.team.clone(),
        layout: params.layout,
        status: OrchestrateStatus::Running,
        created_at: now_ms(),
        workers: params
            .workers
            .iter()
            .map(|worker| OrchestrateWorker {
                name: worker.name.clone(),
                kind: worker.kind.clone(),
                model: worker.model.clone(),
                pane_id: String::new(),
                terminal_id: String::new(),
                workspace_id: None,
                cwd: worker.cwd.clone(),
                worktree_path: None,
                isolation: None,
                task: worker.task.clone(),
                agent_status: None,
                task_delivery: None,
                reply: None,
                reply_source: None,
                error: None,
            })
            .collect(),
        report: None,
    };
    let mut runs = RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    runs.insert(run_id, run);
    prune_finished_runs(&mut runs);
}

/// How a run's end reads on its span: a finished run is `ok`, one that ran
/// out of time, failed, or spent its budget is `error`.
fn span_status(status: OrchestrateStatus) -> &'static str {
    match status {
        OrchestrateStatus::Done => "ok",
        OrchestrateStatus::TimedOut
        | OrchestrateStatus::BudgetExceeded
        | OrchestrateStatus::Failed => "error",
        OrchestrateStatus::Running | OrchestrateStatus::Stopped => "unset",
    }
}

fn run_attributes(
    status: OrchestrateStatus,
) -> std::collections::BTreeMap<String, crate::otel::otlp::Attr> {
    [(
        "run.status".to_owned(),
        crate::otel::otlp::Attr::Str(
            serde_json::to_value(status)
                .ok()
                .and_then(|value| value.as_str().map(str::to_owned))
                .unwrap_or_default(),
        ),
    )]
    .into_iter()
    .collect()
}

/// Marks a run as stopped by its budget: only a running run changes, so a run
/// that already finished keeps its status while its breach is still journaled.
pub(crate) fn mark_budget_exceeded(run_id: &str) {
    with_run(run_id, |run| {
        if run.status == OrchestrateStatus::Running {
            run.status = OrchestrateStatus::BudgetExceeded;
        }
    });
}

pub(crate) fn run_orchestration(
    request_id: String,
    params: OrchestrateRunParams,
    api_tx: &ApiRequestSender,
    drivers: &crate::driver::DriverHub,
    security: &Security,
) -> String {
    if let Err(error) = validate_plan(&params) {
        return encode_error_body(&request_id, error);
    }
    let run_id = next_run_id();
    start_run(&request_id, params, run_id, api_tx, drivers, security)
}

/// `orchestrate.fanout`: one run of `count` workers on one prompt. The run id is
/// taken first so the workers can be named `fan-<run>-1..N`; the plan is then
/// driven exactly like `orchestrate.run`, so worktree caps, status, stop, and
/// the report apply unchanged.
pub(crate) fn fanout(
    request_id: String,
    params: FanoutParams,
    api_tx: &ApiRequestSender,
    drivers: &crate::driver::DriverHub,
    security: &Security,
) -> String {
    if params.count == 0 || params.count > MAX_FANOUT_WORKERS || params.prompt.trim().is_empty() {
        return encode_error_body(
            &request_id,
            invalid_plan(format!(
                "fan-out needs a count from 1 to {MAX_FANOUT_WORKERS} and a non-empty prompt"
            )),
        );
    }
    let run_id = next_run_id();
    let kind = params
        .kind
        .unwrap_or_else(|| DEFAULT_FANOUT_KIND.to_owned());
    let worktree = params.worktree.then_some(OrchestrateWorktree::Spec {
        branch: None,
        path: None,
        base: None,
        label: None,
    });
    let workers: Vec<OrchestrateWorkerSpec> = (1..=params.count)
        .map(|index| OrchestrateWorkerSpec {
            name: format!("fan-{run_id}-{index}"),
            kind: kind.clone(),
            model: params.model.clone(),
            cwd: params.cwd.clone(),
            args: Vec::new(),
            isolation: params.isolation,
            worktree: worktree.clone(),
            task: fanout_task(&run_id, index, params.count, &params.prompt),
        })
        .collect();
    start_run(
        &request_id,
        OrchestrateRunParams {
            plan_path: String::new(),
            no_wait: false,
            timeout_override_ms: None,
            team: params.team,
            layout: params.layout,
            wait: params.wait,
            timeout: params.timeout,
            workers,
            caller_pane_id: params.caller_pane_id,
            caller_pid: params.caller_pid,
            max_cost: params.max_cost,
            park_max_ms: params.park_max_ms,
            default_max_cost_micros: 0,
            driver: params.driver,
        },
        run_id,
        api_tx,
        drivers,
        security,
    )
}

/// The message every fan-out worker receives: its place in the run, how claims
/// and reservations divide the work, then the prompt.
fn fanout_task(run_id: &str, index: u32, count: u32, prompt: &str) -> String {
    format!(
        "You are worker {index} of {count} in fan-out run {run_id}, all working on the same prompt \
         in the same repository. Before you change a file, pick a task with `orbix task list` and \
         claim it with `orbix task claim <id>` (a task_already_claimed answer means pick another), \
         then reserve the files you will change with `orbix reserve <paths>`: a reservation_conflict \
         means another worker holds that path, so choose another task or path, never edit it, and \
         never wait. When your part is done, run `orbix task done <id> --summary <what you did>`. Your prompt: {prompt}"
    )
}

/// Drives a validated plan: settles the speaker, registers the run, and waits
/// for it or hands it to its own thread.
fn start_run(
    request_id: &str,
    mut params: OrchestrateRunParams,
    run_id: String,
    api_tx: &ApiRequestSender,
    drivers: &crate::driver::DriverHub,
    security: &Security,
) -> String {
    // The config default is resolved here, once, so a later reload does not
    // change a running run's budget.
    params.default_max_cost_micros = crate::config::Config::load()
        .config
        .budgets
        .default_max_cost_micros();
    let speaker = settle_speaker(&mut params, request_id, api_tx);
    register(run_id.clone(), &params);
    if params.wait {
        return execute(
            request_id, &run_id, &params, &speaker, api_tx, drivers, security,
        );
    }
    // The run continues on its own thread; the caller gets the live record right away.
    let thread = (
        request_id.to_owned(),
        run_id.clone(),
        params.clone(),
        speaker,
        api_tx.clone(),
        drivers.clone(),
        security.clone(),
    );
    if let Err(err) = crate::thread_spawn::spawn_named("orbix-orchestrate", move || {
        let (request_id, run_id, params, speaker, api_tx, drivers, security) = thread;
        let _ = execute(
            &request_id,
            &run_id,
            &params,
            &speaker,
            &api_tx,
            &drivers,
            &security,
        );
    }) {
        with_run(&run_id, |run| run.status = OrchestrateStatus::Failed);
        return encode_error(
            request_id,
            "orchestrate_spawn_failed",
            format!("could not start the run thread: {err}"),
        );
    }
    match snapshot(&run_id, api_tx) {
        Some(run) => encode_success(
            request_id.to_owned(),
            ResponseResult::OrchestrateRun { run },
        ),
        None => run_not_found(request_id, &run_id),
    }
}

/// Who the run's tasks speak as and whose inbox its replies are read from: the
/// caller the app resolves now, while the caller's process is alive and the
/// server can still check its pid. A `--no-wait` run outlives that process, and
/// a later check would find it gone and make the run an unnamed agent. The
/// human is `None` (a request without a caller pane); anyone else keeps the pane.
fn settle_speaker(
    params: &mut OrchestrateRunParams,
    request_id: &str,
    api_tx: &ApiRequestSender,
) -> Option<String> {
    if params.caller_pid.is_none() {
        return params.caller_pane_id.clone();
    }
    let who = dispatch(
        request_id,
        "caller",
        Method::AgentInbox(AgentInboxParams {
            caller_pid: params.caller_pid,
            caller_pane_id: params.caller_pane_id.clone(),
            all: true,
            wait: false,
            timeout_ms: None,
            json: false,
        }),
        api_tx,
    );
    params.caller_pid = None;
    match who {
        Ok(ResponseResult::AgentInbox { to, .. }) if to == "user" => None,
        _ => params.caller_pane_id.clone(),
    }
}

fn run_not_found(request_id: &str, run_id: &str) -> String {
    encode_error(
        request_id,
        "orchestrate_run_not_found",
        format!("no orchestrate run {run_id}"),
    )
}

fn encode_error_body(request_id: &str, error: ErrorBody) -> String {
    encode_error(request_id, &error.code, error.message)
}

/// Drives one run to completion and returns the report response.
fn execute(
    request_id: &str,
    run_id: &str,
    params: &OrchestrateRunParams,
    speaker: &Option<String>,
    api_tx: &ApiRequestSender,
    drivers: &crate::driver::DriverHub,
    security: &Security,
) -> String {
    let started = Instant::now();
    let deadline = params.timeout.map(|ms| started + Duration::from_millis(ms));
    let startup_timeout_ms = deadline
        .map(|deadline| {
            deadline
                .saturating_duration_since(started)
                .as_millis()
                .min(u128::from(DEFAULT_STARTUP_TIMEOUT_MS)) as u64
        })
        .unwrap_or(DEFAULT_STARTUP_TIMEOUT_MS)
        .clamp(3_001, DEFAULT_STARTUP_TIMEOUT_MS);

    // 1. Create every worker pane up front so the agents start in parallel.
    let mut previous_pane: Option<String> = None;
    for (index, worker) in params.workers.iter().enumerate() {
        match spawn_worker(
            request_id,
            run_id,
            worker,
            index,
            previous_pane.as_deref(),
            params,
            startup_timeout_ms,
            api_tx,
            drivers,
            security,
        ) {
            Ok(pane_id) => previous_pane = Some(pane_id),
            Err(error) => {
                abort(run_id, request_id, api_tx);
                return encode_error(
                    request_id,
                    "orchestrate_spawn_failed",
                    format!(
                        "worker {} could not be spawned: {}",
                        worker.name, error.message
                    ),
                );
            }
        }
    }

    // 2. As each worker becomes ready, deliver its task as a message from the caller.
    let mut task_ts: BTreeMap<String, u64> = BTreeMap::new();
    let mut task_ids: BTreeMap<String, String> = BTreeMap::new();
    for (index, worker) in params.workers.iter().enumerate() {
        if run_status(run_id) != Some(OrchestrateStatus::Running) {
            break;
        }
        match wait_ready(request_id, &worker.name, deadline, api_tx) {
            Ok(()) => {
                let sent = send_task(request_id, worker, speaker, api_tx);
                match sent {
                    Ok(ResponseResult::AgentMessageSent {
                        message, delivery, ..
                    }) => {
                        task_ts.insert(worker.name.clone(), message.ts);
                        task_ids.insert(worker.name.clone(), message.id);
                        with_run(run_id, |run| {
                            if let Some(record) = run.workers.get_mut(index) {
                                record.task_delivery = Some(delivery);
                            }
                        });
                    }
                    Ok(_) => {
                        record_error(
                            run_id,
                            index,
                            error_body(
                                "internal_error",
                                "agent.send returned an unexpected result",
                            ),
                        );
                    }
                    Err(response) => record_error(run_id, index, decode_error(response)),
                }
            }
            Err(error) => record_error(run_id, index, error),
        }
    }

    // 3. Wait for every tasked worker to settle.
    for (index, worker) in params.workers.iter().enumerate() {
        if run_status(run_id) != Some(OrchestrateStatus::Running) {
            break;
        }
        let Some(task_id) = task_ids.get(&worker.name) else {
            continue;
        };
        let delivery = with_run(run_id, |run| {
            run.workers
                .get(index)
                .and_then(|record| record.task_delivery)
        })
        .flatten()
        .unwrap_or(AgentDelivery::Queued);
        match wait_turn(
            request_id,
            run_id,
            index,
            worker,
            task_id,
            delivery,
            deadline,
            params
                .park_max_ms
                .unwrap_or(super::wait::DEFAULT_PARK_MAX_MS),
            api_tx,
        ) {
            Ok(status) => {
                with_run(run_id, |run| {
                    if let Some(record) = run.workers.get_mut(index) {
                        record.agent_status = Some(status);
                    }
                });
            }
            Err(error) => record_error(run_id, index, error),
        }
    }

    // 4. Collect replies: a message back to the caller wins, else the pane tail.
    let stopped = run_status(run_id) != Some(OrchestrateStatus::Running);
    for (index, worker) in params.workers.iter().enumerate() {
        if stopped || !task_ids.contains_key(&worker.name) {
            break;
        }
        let (reply, source) = collect_reply(
            request_id,
            &worker.name,
            task_ts.get(&worker.name).copied().unwrap_or(0),
            speaker.as_deref(),
            api_tx,
        );
        with_run(run_id, |run| {
            if let Some(record) = run.workers.get_mut(index) {
                record.reply = reply;
                record.reply_source = source;
            }
        });
    }

    // 5. Finalize.
    let report = with_run(run_id, |run| {
        if run.status == OrchestrateStatus::Running {
            run.status = if run
                .workers
                .iter()
                .any(|worker| worker.error.as_ref().is_some_and(|e| e.code == "timeout"))
            {
                OrchestrateStatus::TimedOut
            } else {
                OrchestrateStatus::Done
            };
        }
        let workers: OrchestrateReportWorkers = run
            .workers
            .iter()
            .map(|worker| {
                (
                    worker.name.clone(),
                    OrchestrateWorkerReport {
                        name: worker.name.clone(),
                        pane_id: worker.pane_id.clone(),
                        state: worker.agent_status,
                        reply: worker.reply.clone(),
                        reply_source: worker.reply_source.clone(),
                        error: worker.error.clone(),
                    },
                )
            })
            .collect();
        run.report = serde_json::to_value(&workers).ok();
        (run.status, workers)
    });
    let Some((status, workers)) = report else {
        return run_not_found(request_id, run_id);
    };
    crate::otel::task_ended(run_id, span_status(status), run_attributes(status));
    encode_success(
        request_id.to_owned(),
        ResponseResult::OrchestrateReport {
            run_id: run_id.to_owned(),
            status,
            workers,
        },
    )
}

/// Hands the worker its task as a message from the caller, injected.
fn send_task(
    request_id: &str,
    worker: &OrchestrateWorkerSpec,
    speaker: &Option<String>,
    api_tx: &ApiRequestSender,
) -> crate::api::agent_spawn::Dispatched {
    dispatch(
        request_id,
        "task",
        Method::AgentSend(AgentSendParams {
            caller_pid: None,
            to: worker.name.clone(),
            text: worker.task.clone(),
            from_pane_id: speaker.clone(),
            team: false,
            inject: true,
            interrupt: false,
            wait: false,
            timeout_ms: None,
            mode: AgentMessageMode::Queue,
            from_user: None,
            sender_kind: None,
        }),
        api_tx,
    )
}

fn record_error(run_id: &str, index: usize, error: ErrorBody) {
    with_run(run_id, |run| {
        if let Some(record) = run.workers.get_mut(index) {
            record.error = Some(error);
        }
    });
}

/// Closes the panes a failed spawn left behind and marks the run failed.
fn abort(run_id: &str, request_id: &str, api_tx: &ApiRequestSender) {
    let panes: Vec<String> = with_run(run_id, |run| {
        run.status = OrchestrateStatus::Failed;
        run.workers
            .iter()
            .filter(|worker| !worker.pane_id.is_empty())
            .map(|worker| worker.pane_id.clone())
            .collect()
    })
    .unwrap_or_default();
    for pane_id in panes {
        let _ = dispatch(
            request_id,
            "abort",
            Method::PaneClose(PaneTarget { pane_id }),
            api_tx,
        );
    }
}

fn spawn_worker(
    request_id: &str,
    run_id: &str,
    worker: &OrchestrateWorkerSpec,
    index: usize,
    previous_pane: Option<&str>,
    params: &OrchestrateRunParams,
    startup_timeout_ms: u64,
    api_tx: &ApiRequestSender,
    drivers: &crate::driver::DriverHub,
    security: &Security,
) -> Result<String, ErrorBody> {
    let team = params.team.clone();
    let mut launched_isolation = crate::api::schema::IsolationInfo {
        level: crate::api::schema::IsolationLevel::None,
        source: crate::api::schema::IsolationSource::Inherit,
        runtime: None,
        image: None,
        workdir: None,
        network: None,
        read_only: None,
    };
    let start = AgentStartParams {
        name: worker.name.clone(),
        kind: worker.kind.clone(),
        model: worker.model.clone(),
        pane_id: String::new(),
        args: worker.args.clone(),
        slot: None,
        env: Default::default(),
        timeout_ms: Some(startup_timeout_ms),
        // Fan-out passes its `--driver` through; a plan keeps the terminal UI.
        driver: params.driver,
        isolation: worker.isolation,
    };
    // `isolation: worktree` with no worktree spec gets a detached checkout at HEAD.
    let worktree = worker
        .worktree
        .clone()
        .or((worker.isolation == IsolationRequest::Worktree).then_some(
            OrchestrateWorktree::Spec {
                branch: None,
                path: None,
                base: None,
                label: None,
            },
        ));
    let (pane, workspace_id, worktree_path, in_worktree) = match &worktree {
        Some(worktree) => {
            let (branch, path, base, label) = match worktree {
                OrchestrateWorktree::Branch(branch) => (Some(branch.clone()), None, None, None),
                OrchestrateWorktree::Spec {
                    branch,
                    path,
                    base,
                    label,
                } => (branch.clone(), path.clone(), base.clone(), label.clone()),
            };
            let created = dispatch(
                request_id,
                "worktree",
                Method::WorktreeCreate(WorktreeCreateParams {
                    caller_pane_id: None,
                    workspace_id: None,
                    cwd: worker.cwd.clone(),
                    branch,
                    path,
                    base,
                    label,
                    focus: false,
                    trust_repository: false,
                    managed_by: crate::api::schema::ManagedBy::Orchestrate,
                }),
                api_tx,
            )
            .map_err(decode_error)?;
            let ResponseResult::WorktreeCreated {
                root_pane,
                workspace,
                worktree,
                ..
            } = created
            else {
                return Err(error_body(
                    "internal_error",
                    "worktree.create returned an unexpected result",
                ));
            };
            (
                root_pane,
                Some(workspace.workspace_id),
                Some(worktree.path),
                true,
            )
        }
        None => {
            // `auto`: the first worker splits beside the caller, each next one below its
            // predecessor. `right`/`down`: every worker splits off the caller pane.
            let (target_pane_id, caller_pane_id, direction) = match (params.layout, previous_pane) {
                (OrchestrateLayout::Auto, Some(previous)) => {
                    (Some(previous.to_owned()), None, SplitDirection::Down)
                }
                (OrchestrateLayout::Down, _) => {
                    (None, params.caller_pane_id.clone(), SplitDirection::Down)
                }
                _ => (None, params.caller_pane_id.clone(), SplitDirection::Right),
            };
            // `agent.spawn` is composed on this layer, so call the composer directly.
            let spawned = crate::api::agent_spawn::spawn_agent(
                format!("{request_id}:spawn"),
                AgentSpawnParams {
                    grants: Default::default(),
                    name: worker.name.clone(),
                    kind: worker.kind.clone(),
                    model: worker.model.clone(),
                    pane_id: target_pane_id,
                    tab_id: None,
                    cwd: worker.cwd.clone(),
                    direction: Some(direction),
                    focus: false,
                    timeout_ms: Some(startup_timeout_ms),
                    args: worker.args.clone(),
                    caller_pane_id,
                    team: team.clone(),
                    slot: None,
                    env: Default::default(),
                    driver: params.driver,
                    max_cost: None,
                    isolation: worker.isolation,
                    prompt: None,
                    wait: false,
                },
                api_tx,
                drivers,
                security,
            );
            let spawned = crate::api::agent_spawn::decode(spawned).map_err(decode_error)?;
            let ResponseResult::AgentSpawned {
                pane,
                agent,
                isolation,
                ..
            } = spawned
            else {
                return Err(error_body(
                    "internal_error",
                    "agent.spawn returned an unexpected result",
                ));
            };
            launched_isolation = isolation.unwrap_or_default();
            (pane, Some(agent.workspace_id), None, false)
        }
    };
    let pane_id = pane.pane_id.clone();
    with_run(run_id, |run| {
        if let Some(record) = run.workers.get_mut(index) {
            record.pane_id = pane.pane_id.clone();
            record.terminal_id = pane.terminal_id.clone();
            record.workspace_id = workspace_id;
            record.worktree_path = worktree_path;
        }
    });
    budget::add_panes(run_id, [(pane_id.clone(), pane.terminal_id.clone())]);
    // A worktree worker starts in its new workspace's root pane instead of a
    // split, through the same tail as a split: the bridge awaited, the
    // fallback of `auto`, and the pane's own budget.
    if in_worktree {
        let started = start_agent_in_pane(request_id, &pane, start.clone(), team.clone(), api_tx)
            .and_then(|started| {
                crate::api::agent_spawn::finish_spawn(
                    request_id, &pane, start, started, team, None, api_tx, drivers,
                )
            });
        match started {
            Ok(started) => {
                let isolation = checkout_isolation(started.isolation);
                with_run(run_id, |run| {
                    if let Some(record) = run.workers.get_mut(index) {
                        record.isolation = Some(isolation);
                    }
                });
            }
            Err(response) => return Err(decode_error(response)),
        }
    } else {
        with_run(run_id, |run| {
            if let Some(record) = run.workers.get_mut(index) {
                record.isolation = Some(launched_isolation.clone());
            }
        });
    }
    Ok(pane_id)
}

/// A worker in its own worktree checkout runs at `worktree` isolation at the very least,
/// whatever `inherit` resolved to.
fn checkout_isolation(
    mut isolation: crate::api::schema::IsolationInfo,
) -> crate::api::schema::IsolationInfo {
    if isolation.level < crate::api::schema::IsolationLevel::Worktree {
        isolation.level = crate::api::schema::IsolationLevel::Worktree;
    }
    isolation
}

fn agent_get(
    request_id: &str,
    name: &str,
    api_tx: &ApiRequestSender,
) -> Result<crate::api::schema::AgentInfo, ErrorBody> {
    match dispatch(
        request_id,
        "agent",
        Method::AgentGet(crate::api::schema::AgentTarget {
            target: name.to_owned(),
        }),
        api_tx,
    ) {
        Ok(ResponseResult::AgentInfo { agent }) => Ok(agent),
        Ok(_) => Err(error_body(
            "internal_error",
            "agent.get returned an unexpected result",
        )),
        Err(response) => Err(decode_error(response)),
    }
}

/// Blocks until the worker accepts input (interactive-ready) or the nearest deadline.
fn wait_ready(
    request_id: &str,
    name: &str,
    deadline: Option<Instant>,
    api_tx: &ApiRequestSender,
) -> Result<(), ErrorBody> {
    let startup_deadline = Instant::now() + Duration::from_millis(DEFAULT_STARTUP_TIMEOUT_MS);
    let deadline = match deadline {
        Some(deadline) => deadline.min(startup_deadline),
        None => startup_deadline,
    };
    loop {
        match agent_get(request_id, name, api_tx) {
            Ok(agent) => {
                if agent.interactive_ready || !agent.launch_pending {
                    return Ok(());
                }
            }
            Err(error) if error.code == "agent_not_found" || error.code == "agent_not_running" => {
                return Err(error_body(
                    "agent_not_found",
                    format!("worker {name} disappeared before it was ready"),
                ))
            }
            Err(error) => return Err(error),
        }
        if Instant::now() >= deadline {
            return Err(error_body(
                "timeout",
                format!("timed out waiting for worker {name} to become ready"),
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Tracks one worker from task injection to its next settled state.
/// Parks a run makes for one worker before it gives up on the worker. Claude
/// Code itself stops after three automatic continuations through usage limits
/// (<https://code.claude.com/docs/en/interactive-mode#wait-for-a-usage-limit-to-reset>).
const MAX_PARKS_PER_WORKER: usize = 3;
/// Polls after a park before a still-blocked worker counts as blocked again.
const AFTER_RESET_POLLS: usize = 20;

fn wait_turn(
    request_id: &str,
    run_id: &str,
    index: usize,
    worker: &OrchestrateWorkerSpec,
    task_id: &str,
    delivery: AgentDelivery,
    deadline: Option<Instant>,
    park_max_ms: u64,
    api_tx: &ApiRequestSender,
) -> Result<AgentStatus, ErrorBody> {
    let pane_id = with_run(run_id, |run| {
        run.workers.get(index).map(|record| record.pane_id.clone())
    })
    .flatten()
    .unwrap_or_default();
    let mut injected_at: Option<(Instant, u64)> = None;
    let mut activity_seen = false;
    let mut parks = 0_usize;
    loop {
        if deadline.is_some_and(|deadline| Instant::now() >= deadline) {
            return Err(error_body(
                "timeout",
                format!("timed out waiting for worker {} to settle", worker.name),
            ));
        }
        let mut agent = agent_get(request_id, &worker.name, api_tx)?;
        // A usage limit is a wait, not the end of the worker's task: park until
        // it lifts (bounded), then follow the turn the agent continues by
        // itself; the task it was given is never sent again.
        if let Some(park) =
            super::wait::park_duration(&agent, &[], park_max_ms, crate::security::system_unix_ms())
        {
            if parks >= MAX_PARKS_PER_WORKER {
                return Ok(AgentStatus::Blocked);
            }
            parks += 1;
            if let Some(deadline) = deadline.filter(|deadline| *deadline - Instant::now() <= park) {
                std::thread::sleep(deadline - Instant::now());
                return Err(error_body(
                    "timeout",
                    format!("timed out waiting for worker {} to settle", worker.name),
                ));
            }
            let started = Instant::now();
            while started.elapsed() < park {
                if run_status(run_id) != Some(OrchestrateStatus::Running) {
                    return Ok(AgentStatus::Blocked);
                }
                std::thread::sleep(POLL_INTERVAL.min(park - started.elapsed()));
            }
            // The agent may still be showing the dialog for a moment after the
            // reset; give it a short while to move on before deciding.
            for _ in 0..AFTER_RESET_POLLS {
                agent = agent_get(request_id, &worker.name, api_tx)?;
                if agent.agent_status != AgentStatus::Blocked {
                    break;
                }
                std::thread::sleep(POLL_INTERVAL);
            }
            match agent.agent_status {
                // The agent continued by itself; track that turn.
                AgentStatus::Working => {
                    injected_at = Some((Instant::now(), agent.state_change_seq));
                    activity_seen = true;
                }
                // Still blocked: the next pass decides whether to park again.
                AgentStatus::Blocked => {}
                // The agent finished its turn once the limit lifted.
                status => return Ok(status),
            }
            std::thread::sleep(POLL_INTERVAL);
            continue;
        }
        let Some((injected_time, injection_seq)) = injected_at else {
            if agent.agent_status == AgentStatus::Blocked {
                // Blocked agents never accept queued input; the task stays in the inbox.
                return Ok(AgentStatus::Blocked);
            }
            if delivery == AgentDelivery::Injected
                || task_injected(request_id, &pane_id, task_id, api_tx)
            {
                injected_at = Some((Instant::now(), agent.state_change_seq));
            }
            std::thread::sleep(POLL_INTERVAL);
            continue;
        };
        if agent.state_change_seq > injection_seq {
            if settled(agent.agent_status) {
                return Ok(agent.agent_status);
            }
            if agent.agent_status == AgentStatus::Working {
                activity_seen = true;
            }
        } else if !activity_seen && injected_time.elapsed() > ACTIVITY_WINDOW {
            // No observed turn after injection; treat the worker as settled as-is.
            return Ok(agent.agent_status);
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn task_injected(
    request_id: &str,
    pane_id: &str,
    task_id: &str,
    api_tx: &ApiRequestSender,
) -> bool {
    matches!(
        dispatch(
            request_id,
            "inbox",
            Method::AgentInbox(AgentInboxParams {
                caller_pid: None,
                caller_pane_id: Some(pane_id.to_owned()),
                all: true,
                wait: false,
                timeout_ms: None,
                json: false,
            }),
            api_tx,
        ),
        Ok(ResponseResult::AgentInbox { messages, .. }) if messages.iter().any(|message| message.id == task_id && message.injected)
    )
}

fn collect_reply(
    request_id: &str,
    worker_name: &str,
    task_ts: u64,
    caller_pane_id: Option<&str>,
    api_tx: &ApiRequestSender,
) -> (Option<String>, Option<String>) {
    if let Ok(ResponseResult::AgentInbox { messages, .. }) = dispatch(
        request_id,
        "replies",
        Method::AgentInbox(AgentInboxParams {
            caller_pid: None,
            caller_pane_id: caller_pane_id.map(str::to_owned),
            all: true,
            wait: false,
            timeout_ms: None,
            json: false,
        }),
        api_tx,
    ) {
        if let Some(reply) = messages
            .iter()
            .rfind(|message| message.from == worker_name && message.ts >= task_ts)
        {
            return (Some(reply.body.clone()), Some("inbox".into()));
        }
    }
    if let Ok(ResponseResult::PaneRead { read }) = dispatch(
        request_id,
        "read",
        Method::AgentRead(AgentReadParams {
            target: worker_name.to_owned(),
            source: ReadSource::RecentUnwrapped,
            lines: Some(READ_TAIL_LINES),
            format: ReadFormat::Text,
            strip_ansi: true,
        }),
        api_tx,
    ) {
        let tail = read.text.trim();
        if !tail.is_empty() {
            return (Some(tail.to_owned()), Some("read".into()));
        }
    }
    (None, None)
}

fn snapshot(run_id: &str, api_tx: &ApiRequestSender) -> Option<OrchestrateRun> {
    let mut run = with_run(run_id, |run| run.clone())?;
    if matches!(
        run.status,
        OrchestrateStatus::Stopped | OrchestrateStatus::BudgetExceeded
    ) {
        // Every worker pane the run still owned was closed; a name that still resolves
        // for a moment must not make one worker look alive.
        for worker in &mut run.workers {
            worker.agent_status = None;
        }
        return Some(run);
    }
    let statuses: Vec<Option<AgentStatus>> = run
        .workers
        .iter()
        .map(|worker| {
            agent_get("orchestrate:status", &worker.name, api_tx)
                .ok()
                .map(|agent| agent.agent_status)
        })
        .collect();
    for (worker, status) in run.workers.iter_mut().zip(statuses) {
        if status.is_some() {
            worker.agent_status = status;
        }
    }
    Some(run)
}

pub(crate) fn status(
    request_id: String,
    target: OrchestrateTarget,
    api_tx: &ApiRequestSender,
) -> String {
    match snapshot(&target.run_id, api_tx) {
        Some(run) => encode_success(request_id, ResponseResult::OrchestrateRun { run }),
        None => run_not_found(&request_id, &target.run_id),
    }
}

/// `orchestrate.list`: every run this server still remembers, newest first, as
/// a summary: each run still going and the newest [`MAX_FINISHED_RUNS`] finished
/// ones. Nothing is looked up per worker.
pub(crate) fn list(request_id: String) -> String {
    let runs = RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
    encode_success(
        request_id,
        ResponseResult::OrchestrateList {
            runs: summaries(&runs),
        },
    )
}

/// The runs newest first, by start time and then id, as `orchestrate.list`
/// states them.
fn summaries(runs: &BTreeMap<String, OrchestrateRun>) -> Vec<OrchestrateRunSummary> {
    let mut runs: Vec<OrchestrateRunSummary> = runs
        .values()
        .map(|run| OrchestrateRunSummary {
            run_id: run.run_id.clone(),
            status: run.status,
            team: run.team.clone(),
            worker_count: run.workers.len(),
            started_at: run.created_at,
        })
        .collect();
    runs.sort_by(|left, right| {
        right
            .started_at
            .cmp(&left.started_at)
            .then_with(|| left.run_id.cmp(&right.run_id))
    });
    runs
}

/// Closes only the panes the run created and that still show the run's terminal.
pub(crate) fn stop(
    request_id: String,
    target: OrchestrateTarget,
    api_tx: &ApiRequestSender,
) -> String {
    let Some(run) = with_run(&target.run_id, |run| run.clone()) else {
        return run_not_found(&request_id, &target.run_id);
    };
    let mut closed = Vec::new();
    let mut errors: BTreeMap<String, String> = BTreeMap::new();
    if run.status.is_terminal() {
        // Finished runs close nothing; their panes are the user's now.
        return encode_success(
            request_id,
            ResponseResult::OrchestrateStopped {
                run_id: target.run_id,
                status: run.status,
                closed,
                errors,
            },
        );
    }
    for worker in run
        .workers
        .iter()
        .filter(|worker| !worker.pane_id.is_empty())
    {
        let pane_id = worker.pane_id.clone();
        match dispatch(
            &request_id,
            "pane",
            Method::PaneGet(PaneTarget {
                pane_id: pane_id.clone(),
            }),
            api_tx,
        ) {
            Ok(ResponseResult::PaneInfo { pane }) if pane.terminal_id == worker.terminal_id => {
                match dispatch(
                    &request_id,
                    "close",
                    Method::PaneClose(PaneTarget {
                        pane_id: pane_id.clone(),
                    }),
                    api_tx,
                ) {
                    Ok(_) => closed.push(pane_id),
                    Err(response) => {
                        let error = decode_error(response);
                        errors.insert(pane_id, error.code);
                    }
                }
            }
            // Missing or reused panes are not ours anymore.
            Ok(_) => {}
            Err(response) => {
                let error = decode_error(response);
                if error.code != "pane_not_found" {
                    errors.insert(pane_id, error.code);
                }
            }
        }
    }
    let status = with_run(&target.run_id, |run| {
        if run.status == OrchestrateStatus::Running {
            run.status = OrchestrateStatus::Stopped;
        }
        run.status
    })
    .unwrap_or(run.status);
    crate::otel::task_ended(&target.run_id, "unset", run_attributes(status));
    encode_success(
        request_id,
        ResponseResult::OrchestrateStopped {
            run_id: target.run_id,
            status,
            closed,
            errors,
        },
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn worker(name: &str, task: &str) -> OrchestrateWorkerSpec {
        OrchestrateWorkerSpec {
            name: name.into(),
            kind: "pi".into(),
            model: None,
            cwd: None,
            args: Vec::new(),
            worktree: None,
            isolation: IsolationRequest::Inherit,
            task: task.into(),
        }
    }

    fn plan(workers: Vec<OrchestrateWorkerSpec>) -> OrchestrateRunParams {
        OrchestrateRunParams {
            plan_path: String::new(),
            no_wait: false,
            timeout_override_ms: None,
            team: None,
            layout: OrchestrateLayout::Auto,
            wait: true,
            timeout: None,
            max_cost: None,
            park_max_ms: None,
            default_max_cost_micros: 0,
            driver: crate::driver::DriverPreference::Pty,
            workers,
            caller_pane_id: None,
            caller_pid: None,
        }
    }

    #[test]
    fn plan_validation_reports_the_matching_agent_error_codes() {
        assert_eq!(
            validate_plan(&plan(vec![])).unwrap_err().code,
            "orchestrate_invalid_plan"
        );
        let duplicate = plan(vec![worker("a", "t"), worker("a", "t")]);
        assert_eq!(
            validate_plan(&duplicate).unwrap_err().code,
            "orchestrate_invalid_plan"
        );
        let bad_name = plan(vec![worker("Bad", "t")]);
        assert_eq!(
            validate_plan(&bad_name).unwrap_err().code,
            "invalid_agent_name"
        );
        let bad_kind = plan(vec![OrchestrateWorkerSpec {
            kind: "nope".into(),
            ..worker("a", "t")
        }]);
        assert_eq!(
            validate_plan(&bad_kind).unwrap_err().code,
            "unsupported_agent_kind"
        );
        let no_task = plan(vec![worker("a", "  ")]);
        assert_eq!(
            validate_plan(&no_task).unwrap_err().code,
            "orchestrate_invalid_plan"
        );
        let mut model = worker("a", "t");
        model.kind = "mastracode".into();
        model.model = Some("x".into());
        assert_eq!(
            validate_plan(&plan(vec![model])).unwrap_err().code,
            "agent_model_unsupported"
        );
        let mut team = plan(vec![worker("a", "t")]);
        team.team = Some("Bad Team".into());
        assert_eq!(validate_plan(&team).unwrap_err().code, "invalid_agent_team");
        assert!(validate_plan(&plan(vec![worker("a", "t")])).is_ok());
    }

    #[test]
    fn plan_json_deserializes_into_the_run_params() {
        let parsed: OrchestrateRunParams = serde_json::from_str(
            r#"{"team":"backend","layout":"down","wait":false,"timeout":5000,
                "workers":[{"name":"worker-a","kind":"codex","model":"gpt-5.1","task":"go"},
                            {"name":"worker-b","kind":"claude","worktree":"orch/b","task":"check","args":["--x"]}]}"#,
        )
        .unwrap();
        assert_eq!(parsed.team.as_deref(), Some("backend"));
        assert_eq!(parsed.layout, OrchestrateLayout::Down);
        assert!(!parsed.wait);
        assert_eq!(
            parsed.workers[1].worktree,
            Some(OrchestrateWorktree::Branch("orch/b".into()))
        );
        assert_eq!(parsed.workers[1].args, ["--x"]);
        assert_eq!((parsed.plan_path, parsed.no_wait), (String::new(), false));
        assert_eq!(parsed.max_cost, None);
        let budgeted: OrchestrateRunParams = serde_json::from_str(
            r#"{"max_cost":"0.5","park_max_ms":60000,"workers":[{"name":"w","kind":"pi","task":"go"}]}"#,
        )
        .unwrap();
        assert_eq!(
            budgeted.max_cost.map(|c| c.to_decimal()),
            Some("0.5".into())
        );
        assert_eq!(budgeted.park_max_ms, Some(60_000));
    }

    fn fanout_with_count(count: u32) -> FanoutParams {
        FanoutParams {
            count,
            prompt: "go".into(),
            kind: None,
            driver: crate::driver::DriverPreference::Auto,
            isolation: IsolationRequest::Inherit,
            max_cost: None,
            park_max_ms: None,
            model: None,
            team: None,
            worktree: false,
            cwd: None,
            layout: OrchestrateLayout::Auto,
            wait: true,
            timeout: None,
            no_wait: false,
            timeout_override_ms: None,
            task_file: None,
            json: false,
            caller_pane_id: None,
            caller_pid: None,
        }
    }

    #[test]
    fn fanout_refuses_a_count_out_of_range_before_starting_anything() {
        let (api_tx, _api_rx) = tokio::sync::mpsc::unbounded_channel();
        let security = Security::detached();
        let drivers = crate::driver::DriverHub::default();
        let next_id = NEXT_RUN_ID.load(Ordering::Relaxed);
        for count in [0, MAX_FANOUT_WORKERS + 1, u32::MAX] {
            let response = fanout(
                "cli:fanout".into(),
                fanout_with_count(count),
                &api_tx,
                &drivers,
                &security,
            );
            let error: crate::api::schema::ErrorResponse = serde_json::from_str(&response).unwrap();
            assert_eq!(error.error.code, "orchestrate_invalid_plan", "{count}");
            assert!(
                error
                    .error
                    .message
                    .contains(&format!("1 to {MAX_FANOUT_WORKERS}")),
                "{}",
                error.error.message
            );
        }
        // Nothing was started: a refused fan-out takes not even a run id.
        assert_eq!(NEXT_RUN_ID.load(Ordering::Relaxed), next_id);
    }

    #[test]
    fn a_run_that_ends_takes_its_budget_with_it() {
        let _registry = crate::config::test_config_env_lock()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let run = |id: &str| OrchestrateRun {
            run_id: id.into(),
            team: None,
            layout: OrchestrateLayout::Auto,
            status: OrchestrateStatus::Running,
            created_at: 0,
            workers: vec![],
            report: None,
        };
        let finished = "budget-forget-finished".to_owned();
        let stopped = "budget-forget-stopped".to_owned();
        {
            let mut runs = RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            runs.insert(finished.clone(), run(&finished));
            runs.insert(stopped.clone(), run(&stopped));
        }
        for (id, pane, terminal) in [(&finished, "w1:p1", "t1"), (&stopped, "w1:p2", "t2")] {
            budget::register(
                id,
                BudgetKind::Run,
                Some(id.clone()),
                [(pane.to_owned(), terminal.to_owned())],
                Usd::parse("1").unwrap(),
            );
            assert_eq!(budget::task_for_pane(pane).as_deref(), Some(id.as_str()));
        }
        // A finished run's panes are the user's now: nothing in them charges it.
        with_run(&finished, |run| run.status = OrchestrateStatus::Done);
        assert!(budget::spent(&finished).is_none());
        assert!(budget::task_for_pane("w1:p1").is_none());
        // A budget breach ends the run the same way, whatever it set its status to.
        mark_budget_exceeded(&stopped);
        assert_eq!(
            run_status(&stopped),
            Some(OrchestrateStatus::BudgetExceeded)
        );
        assert!(budget::spent(&stopped).is_none());
        assert!(budget::task_for_pane("w1:p2").is_none());
        RUNS.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&finished);
        RUNS.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&stopped);
    }

    #[test]
    fn budget_exceeded_is_terminal_and_keeps_a_finished_run_as_it_was() {
        assert!(OrchestrateStatus::BudgetExceeded.is_terminal());
        let run = OrchestrateRun {
            run_id: "budget-mark-test".into(),
            team: None,
            layout: OrchestrateLayout::Auto,
            status: OrchestrateStatus::Running,
            created_at: 0,
            workers: vec![],
            report: None,
        };
        RUNS.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(run.run_id.clone(), run.clone());
        mark_budget_exceeded("budget-mark-test");
        assert_eq!(
            run_status("budget-mark-test"),
            Some(OrchestrateStatus::BudgetExceeded)
        );
        let mut finished = run;
        finished.status = OrchestrateStatus::Done;
        RUNS.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(finished.run_id.clone(), finished);
        mark_budget_exceeded("budget-mark-test");
        assert_eq!(
            run_status("budget-mark-test"),
            Some(OrchestrateStatus::Done)
        );
        RUNS.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove("budget-mark-test");
    }

    #[test]
    fn finished_runs_beyond_the_newest_two_hundred_are_forgotten() {
        let run = |id: &str, status: OrchestrateStatus, created_at: u64| OrchestrateRun {
            run_id: id.into(),
            team: None,
            layout: OrchestrateLayout::Auto,
            status,
            created_at,
            workers: vec![],
            report: None,
        };
        let mut runs = BTreeMap::new();
        for index in 0..205 {
            let id = format!("prune-finished-{index}");
            runs.insert(id.clone(), run(&id, OrchestrateStatus::Done, index));
        }
        // Older than all of them, and never forgotten: still going.
        runs.insert(
            "prune-running".into(),
            run("prune-running", OrchestrateStatus::Running, 0),
        );
        prune_finished_runs(&mut runs);
        assert_eq!(runs.len(), MAX_FINISHED_RUNS + 1);
        assert!(runs.contains_key("prune-running"));
        for index in 0..5 {
            assert!(
                !runs.contains_key(&format!("prune-finished-{index}")),
                "the oldest finished run is forgotten first"
            );
        }
        assert!(runs.contains_key("prune-finished-5"));
        let listed = summaries(&runs);
        assert_eq!(listed.len(), MAX_FINISHED_RUNS + 1);
        assert!(
            listed
                .windows(2)
                .all(|pair| pair[0].started_at >= pair[1].started_at),
            "newest first"
        );
        assert_eq!(listed.last().unwrap().run_id, "prune-running");
        // Under the bound nothing goes, whatever the run's age.
        prune_finished_runs(&mut runs);
        assert_eq!(runs.len(), MAX_FINISHED_RUNS + 1);

        // A run that ends now goes through the same path and stays: the
        // registry holds far fewer finished runs than the bound.
        let id = "prune-transition".to_owned();
        RUNS.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(id.clone(), run(&id, OrchestrateStatus::Running, u64::MAX));
        with_run(&id, |run| run.status = OrchestrateStatus::Done);
        assert_eq!(run_status(&id), Some(OrchestrateStatus::Done));
        RUNS.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&id);
    }

    #[test]
    fn list_reports_every_run_newest_first_without_workers() {
        let run = |id: &str, status: OrchestrateStatus, team: Option<&str>, created_at: u64| {
            OrchestrateRun {
                run_id: id.into(),
                team: team.map(str::to_owned),
                layout: OrchestrateLayout::Auto,
                status,
                created_at,
                workers: vec![],
                report: None,
            }
        };
        let mut older = run("list-older", OrchestrateStatus::Done, Some("backend"), 10);
        older.workers.push(OrchestrateWorker {
            name: "worker-a".into(),
            kind: "pi".into(),
            model: None,
            pane_id: "w1:p2".into(),
            terminal_id: "t2".into(),
            workspace_id: None,
            cwd: None,
            worktree_path: None,
            isolation: None,
            task: "t".into(),
            agent_status: None,
            task_delivery: None,
            reply: None,
            reply_source: None,
            error: None,
        });
        let newest = run("list-newest", OrchestrateStatus::Running, None, 30);
        {
            let mut runs = RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
            runs.insert(older.run_id.clone(), older.clone());
            runs.insert(newest.run_id.clone(), newest.clone());
        }
        let response = list("cli:orchestrate:list".into());
        let listed: serde_json::Value = serde_json::from_str(&response).unwrap();
        let mine: Vec<&serde_json::Value> = listed["result"]["runs"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|run| {
                run["run_id"]
                    .as_str()
                    .unwrap_or_default()
                    .starts_with("list-")
            })
            .collect();
        assert_eq!(mine.len(), 2, "{}", listed["result"]["runs"]);
        assert_eq!(
            mine[0],
            &serde_json::json!({ "run_id": "list-newest", "status": "running", "worker_count": 0, "started_at": 30 })
        );
        assert_eq!(
            mine[1],
            &serde_json::json!({ "run_id": "list-older", "status": "done", "team": "backend", "worker_count": 1, "started_at": 10 })
        );
        let mut runs = RUNS.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        runs.remove("list-older");
        runs.remove("list-newest");
    }

    #[test]
    fn stopped_runs_report_every_worker_without_a_live_status() {
        let run = OrchestrateRun {
            run_id: "stopped-test".into(),
            team: None,
            layout: OrchestrateLayout::Auto,
            status: OrchestrateStatus::Stopped,
            created_at: 0,
            workers: vec![OrchestrateWorker {
                name: "worker-a".into(),
                kind: "pi".into(),
                model: None,
                pane_id: "w1:p2".into(),
                terminal_id: "t2".into(),
                workspace_id: None,
                cwd: None,
                worktree_path: None,
                isolation: None,
                task: "t".into(),
                agent_status: Some(AgentStatus::Idle),
                task_delivery: None,
                reply: None,
                reply_source: None,
                error: None,
            }],
            report: None,
        };
        RUNS.lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(run.run_id.clone(), run);
        // No app answers on this channel: a stopped run must not probe agent state at all.
        let (api_tx, _api_rx) = tokio::sync::mpsc::unbounded_channel();
        let snapshot = snapshot("stopped-test", &api_tx).unwrap();
        assert_eq!(snapshot.workers[0].agent_status, None);
    }

    #[test]
    fn settled_statuses_are_idle_done_and_blocked() {
        assert!(settled(AgentStatus::Idle));
        assert!(settled(AgentStatus::Done));
        assert!(settled(AgentStatus::Blocked));
        assert!(!settled(AgentStatus::Working));
        assert!(!settled(AgentStatus::Unknown));
    }
}
