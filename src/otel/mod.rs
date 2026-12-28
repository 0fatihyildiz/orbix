//! Opt-in OpenTelemetry export of what Orbix already records: ledger entries
//! and audit lines as logs, cost and tokens as metrics, a span per
//! orchestrate or night task. Nothing is sent unless `[otel] endpoint` is set;
//! a fresh install never connects anywhere.
//!
//! A background thread owns the work. Producers hand it events over a bounded
//! queue and never wait: a full queue drops the event and counts it. The
//! thread batches, POSTs each OTLP/JSON signal to `<endpoint>/v1/<signal>`,
//! retries with backoff, and gives up on a batch rather than grow. A failure
//! is counted and logged, and never reaches the request that produced the
//! record.

pub(crate) mod otlp;
pub(crate) mod transport;

#[cfg(test)]
mod tests;

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use otlp::{Attr, Gauge, LogRecord, Span, Sum};
use serde::{Deserialize, Serialize};

use crate::config::OtelConfig;
pub(crate) use transport::Transport;

/// Events waiting to be exported; at most this many, then events are dropped.
const QUEUE: usize = 1024;
/// How often a batch goes out while events keep arriving.
const FLUSH_INTERVAL: Duration = Duration::from_secs(5);
/// Retries per signal batch, with the delay doubling from one second.
const RETRIES: u32 = 3;

/// One thing that happened, as the exporter sees it.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Event {
    Cost {
        micros: i64,
        tokens_in: u64,
        tokens_out: u64,
        kind: Option<String>,
        model: Option<String>,
        task: Option<String>,
    },
    BudgetBreach,
    AgentsActive(usize),
    TaskStarted {
        id: String,
        name: &'static str,
        start_ms: u64,
        attributes: BTreeMap<String, Attr>,
    },
    TaskEnded {
        id: String,
        end_ms: u64,
        status: &'static str,
        attributes: BTreeMap<String, Attr>,
    },
    Log(LogRecord),
}

/// What became of everything handed to the exporter.
#[derive(Debug, Default)]
struct SharedCounters {
    sent: AtomicU64,
    failed: AtomicU64,
    dropped: AtomicU64,
    posts: AtomicU64,
    queued: AtomicU64,
}

/// A readable copy of the counters, for `orbix otel status`.
#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema,
)]
pub struct Counters {
    /// Signal batches a receiver accepted.
    pub sent: u64,
    /// Batches dropped after their retries, or that could not be posted.
    pub failed: u64,
    /// Events dropped because the queue was full or export is off.
    pub dropped: u64,
    /// Posts attempted, including retries.
    pub posts: u64,
    /// Events waiting for the next batch.
    pub queued: u64,
}

/// The exporter of one server. `Clone` shares the queue and the counters.
#[derive(Clone)]
pub(crate) struct Exporter {
    config: Arc<OtelConfig>,
    /// The `curl` that posts, when there is one; export stays off without it.
    curl_version: Option<String>,
    tx: Option<SyncSender<Event>>,
    counters: Arc<SharedCounters>,
}

impl Exporter {
    /// An exporter that sends nothing.
    pub(crate) fn disabled() -> Self {
        Self {
            config: Arc::new(OtelConfig::default()),
            curl_version: None,
            tx: None,
            counters: Arc::default(),
        }
    }

    /// The exporter for `config`: a background thread when export is on, the
    /// disabled one otherwise.
    pub(crate) fn start(config: OtelConfig) -> Self {
        Self::start_with(
            config,
            Arc::new(transport::curl_post),
            transport::curl_version(),
            FLUSH_INTERVAL,
        )
    }

    fn start_with(
        config: OtelConfig,
        transport: Transport,
        curl_version: Option<String>,
        flush_interval: Duration,
    ) -> Self {
        let counters = Arc::new(SharedCounters::default());
        if config.valid() && curl_version.is_none() {
            tracing::warn!("otel export is off: no `curl` on PATH to post with");
        }
        if !config.valid() || curl_version.is_none() {
            if config.enabled() {
                tracing::warn!(
                    "otel export is off: endpoint, protocol, or service_name is invalid; see `orbix config check`"
                );
            }
            return Self {
                config: Arc::new(config),
                curl_version,
                tx: None,
                counters,
            };
        }
        let (tx, rx) = sync_channel::<Event>(QUEUE);
        let thread_config = config.clone();
        let thread_counters = counters.clone();
        let started = crate::thread_spawn::spawn_named("orbix-otel", move || {
            run(
                thread_config,
                rx,
                transport,
                flush_interval,
                thread_counters,
            );
        });
        if started.is_err() {
            tracing::warn!("otel export thread could not start; nothing will be exported");
            return Self {
                config: Arc::new(config),
                curl_version,
                tx: None,
                counters,
            };
        }
        Self {
            config: Arc::new(config),
            curl_version,
            tx: Some(tx),
            counters,
        }
    }

    pub(crate) fn enabled(&self) -> bool {
        self.tx.is_some()
    }

    /// The `curl` that posts, when there is one.
    pub(crate) fn curl_version(&self) -> Option<&str> {
        self.curl_version.as_deref()
    }

    /// Whether `signal` is exported; nothing is without a `curl` to post with.
    pub(crate) fn exports(&self, signal: &str) -> bool {
        self.curl_version.is_some() && self.config.exports(signal)
    }

    pub(crate) fn config(&self) -> &OtelConfig {
        &self.config
    }

    pub(crate) fn counters(&self) -> Counters {
        Counters {
            sent: self.counters.sent.load(Ordering::Relaxed),
            failed: self.counters.failed.load(Ordering::Relaxed),
            dropped: self.counters.dropped.load(Ordering::Relaxed),
            posts: self.counters.posts.load(Ordering::Relaxed),
            queued: self.counters.queued.load(Ordering::Relaxed),
        }
    }

    /// Hands `event` to the exporter without waiting. Off export, or a full
    /// queue, drops it and counts that.
    pub(crate) fn emit(&self, event: Event) {
        let Some(tx) = &self.tx else {
            self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            return;
        };
        match tx.try_send(event) {
            Ok(()) => {
                self.counters.queued.fetch_add(1, Ordering::Relaxed);
            }
            Err(TrySendError::Full(_) | TrySendError::Disconnected(_)) => {
                self.counters.dropped.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Hands `event` over only when `signal` (`ledger`, `audit`, `tasks`) is
    /// exported, so a disabled signal produces no drop.
    pub(crate) fn emit_if(&self, signal: &str, event: impl FnOnce() -> Event) {
        if self.exports(signal) {
            self.emit(event());
        }
    }
}

static EXPORTER: OnceLock<Exporter> = OnceLock::new();

/// The process-wide exporter; disabled until [`init`] runs at server start.
pub(crate) fn global() -> &'static Exporter {
    EXPORTER.get_or_init(Exporter::disabled)
}

/// Starts the process-wide exporter from the loaded config.
pub(crate) fn init(config: OtelConfig) -> &'static Exporter {
    EXPORTER.get_or_init(|| Exporter::start(config))
}

impl Exporter {
    /// A ledger entry: cost and token metrics, and a log record when `ledger` is exported.
    pub(crate) fn ledger_entry(&self, entry: &crate::ledger::Entry) {
        if !self.enabled() {
            return;
        }
        let body = &entry.body;
        if self.exports("tasks") {
            self.emit(Event::Cost {
                micros: body.cost_usd.micros(),
                tokens_in: body.tokens_in.unwrap_or_default(),
                tokens_out: body.tokens_out.unwrap_or_default(),
                kind: body.kind.clone(),
                model: body.model.clone(),
                task: body.task.clone(),
            });
        }
        self.emit_if("ledger", || {
            let mut attributes = BTreeMap::new();
            attributes.insert("ledger.id".to_owned(), Attr::Str(body.id.clone()));
            attributes.insert(
                "ledger.source".to_owned(),
                Attr::Str(body.source.label().to_owned()),
            );
            LogRecord {
                time_ms: body.ts,
                severity: "INFO",
                event_name: "orbix.ledger.entry",
                // The entry as the ledger stores it: costs as decimal strings and
                // the note already redacted.
                body: serde_json::to_value(&entry.body).unwrap_or(serde_json::Value::Null),
                attributes,
            }
            .into_event()
        });
    }

    /// An audit journal line, as a log record when `audit` is exported. Parameters
    /// travel as the journal keeps them: redacted, free text as a digest.
    pub(crate) fn audit_record(&self, record: &crate::security::audit::Record) {
        if !self.exports("audit") {
            return;
        }
        let body = &record.body;
        let mut attributes = BTreeMap::new();
        attributes.insert("audit.seq".to_owned(), Attr::Int(body.seq as i64));
        attributes.insert(
            "audit.actor".to_owned(),
            Attr::Str(body.actor.label().to_owned()),
        );
        attributes.insert(
            "audit.outcome".to_owned(),
            Attr::Str(if body.outcome == crate::security::audit::Outcome::Ok {
                "ok".to_owned()
            } else {
                "error".to_owned()
            }),
        );
        if let Some(error) = &body.error {
            attributes.insert("audit.error".to_owned(), Attr::Str(error.clone()));
        }
        self.emit(Event::Log(LogRecord {
            time_ms: body.ts,
            severity: if body.outcome == crate::security::audit::Outcome::Ok {
                "INFO"
            } else {
                "WARN"
            },
            event_name: "orbix.audit",
            body: serde_json::json!({"method": body.method, "params": body.params}),
            attributes,
        }));
    }

    /// A budget breach: one count, and the span of the task it stopped is an error.
    pub(crate) fn budget_breach(&self, task: Option<&str>) {
        if !self.exports("tasks") {
            return;
        }
        self.emit(Event::BudgetBreach);
        if let Some(task) = task {
            self.emit(Event::TaskEnded {
                id: task.to_owned(),
                end_ms: crate::security::system_unix_ms(),
                status: "error",
                attributes: BTreeMap::new(),
            });
        }
    }

    /// A task (run or night) started; its span goes out when it ends.
    pub(crate) fn task_started(
        &self,
        id: &str,
        name: &'static str,
        attributes: BTreeMap<String, Attr>,
    ) {
        if self.exports("tasks") {
            self.emit(Event::TaskStarted {
                id: id.to_owned(),
                name,
                start_ms: crate::security::system_unix_ms(),
                attributes,
            });
        }
    }

    /// A task ended with `status` (`ok` or `error`).
    pub(crate) fn task_ended(
        &self,
        id: &str,
        status: &'static str,
        attributes: BTreeMap<String, Attr>,
    ) {
        if self.exports("tasks") {
            self.emit(Event::TaskEnded {
                id: id.to_owned(),
                end_ms: crate::security::system_unix_ms(),
                status,
                attributes,
            });
        }
    }

    /// How many agents are running right now, sampled when the agent list is read.
    pub(crate) fn agents_active(&self, count: usize) {
        if self.exports("tasks") {
            self.emit(Event::AgentsActive(count));
        }
    }
}

impl LogRecord {
    fn into_event(self) -> Event {
        Event::Log(self)
    }
}

/// A ledger entry: cost and token metrics, and a log record when `ledger` is exported.
pub(crate) fn ledger_entry(entry: &crate::ledger::Entry) {
    global().ledger_entry(entry)
}

/// An audit journal line, as a log record when `audit` is exported.
pub(crate) fn audit_record(record: &crate::security::audit::Record) {
    global().audit_record(record)
}

/// A budget breach: one count, and the span of the task it stopped is an error.
pub(crate) fn budget_breach(task: Option<&str>) {
    global().budget_breach(task)
}

/// A task (run or night) started; its span goes out when it ends.
pub(crate) fn task_started(id: &str, name: &'static str, attributes: BTreeMap<String, Attr>) {
    global().task_started(id, name, attributes)
}

/// A task ended with `status` (`ok` or `error`).
pub(crate) fn task_ended(id: &str, status: &'static str, attributes: BTreeMap<String, Attr>) {
    global().task_ended(id, status, attributes)
}

/// How many agents are running right now, sampled when the agent list is read.
pub(crate) fn agents_active(count: usize) {
    global().agents_active(count)
}

/// What the exporter thread accumulates between batches.
#[derive(Default)]
struct State {
    cost: BTreeMap<BTreeMap<String, Attr>, i64>,
    tokens_in: BTreeMap<BTreeMap<String, Attr>, u64>,
    tokens_out: BTreeMap<BTreeMap<String, Attr>, u64>,
    breaches: i64,
    agents_active: Option<i64>,
    /// Tasks that started and have not ended; ended ones become spans.
    open: BTreeMap<String, (String, u64, BTreeMap<String, Attr>)>,
    spans: Vec<Span>,
    logs: Vec<LogRecord>,
    metrics_dirty: bool,
}

impl State {
    fn apply(&mut self, event: Event, config: &OtelConfig) {
        match event {
            Event::Cost {
                micros,
                tokens_in,
                tokens_out,
                kind,
                model,
                task,
            } => {
                let mut attrs = BTreeMap::new();
                attrs.insert(
                    "kind".to_owned(),
                    Attr::Str(kind.unwrap_or_else(|| "none".into())),
                );
                attrs.insert(
                    "model".to_owned(),
                    Attr::Str(model.unwrap_or_else(|| "none".into())),
                );
                attrs.insert(
                    "task".to_owned(),
                    Attr::Str(task.unwrap_or_else(|| "none".into())),
                );
                *self.cost.entry(attrs.clone()).or_insert(0) += micros;
                *self.tokens_in.entry(attrs.clone()).or_insert(0) += tokens_in;
                *self.tokens_out.entry(attrs).or_insert(0) += tokens_out;
                self.metrics_dirty = true;
            }
            Event::BudgetBreach => {
                self.breaches += 1;
                self.metrics_dirty = true;
            }
            Event::AgentsActive(count) => {
                self.agents_active = Some(count as i64);
                self.metrics_dirty = true;
            }
            Event::TaskStarted {
                id,
                name,
                start_ms,
                attributes,
            } => {
                self.open
                    .insert(id, (name.to_owned(), start_ms, attributes));
            }
            Event::TaskEnded {
                id,
                end_ms,
                status,
                attributes,
            } => {
                if let Some((name, start_ms, mut attrs)) = self.open.remove(&id) {
                    attrs.extend(attributes);
                    attrs.insert("task.status".to_owned(), Attr::Str(status.to_owned()));
                    self.spans.push(Span {
                        trace_id: otlp::hex_id(&id, 32),
                        span_id: otlp::hex_id(&id, 16),
                        name,
                        start_ms,
                        end_ms,
                        attributes: attrs,
                        status,
                    });
                }
            }
            Event::Log(record) => self.logs.push(record),
        }
        let _ = config;
    }

    fn metrics(&self) -> (Vec<Sum>, Vec<Gauge>) {
        let dims = BTreeMap::new();
        let mut sums = vec![Sum {
            name: "orbix.cost.usd",
            unit: "USD",
            description: "Cost recorded in the ledger, by agent kind, model, and task.",
            points: self.cost.clone(),
            double: true,
        }];
        for (name, description, points) in [
            (
                "orbix.tokens.input",
                "Input tokens recorded in the ledger.",
                &self.tokens_in,
            ),
            (
                "orbix.tokens.output",
                "Output tokens recorded in the ledger.",
                &self.tokens_out,
            ),
        ] {
            sums.push(Sum {
                name,
                unit: "{token}",
                description,
                points: points
                    .iter()
                    .map(|(attrs, count)| {
                        (attrs.clone(), i64::try_from(*count).unwrap_or(i64::MAX))
                    })
                    .collect(),
                double: false,
            });
        }
        let mut points = BTreeMap::new();
        points.insert(dims, self.breaches);
        sums.push(Sum {
            name: "orbix.budget.breaches",
            unit: "{breach}",
            description: "Budgets that stopped a task since the server started.",
            points,
            double: false,
        });
        let gauges = self
            .agents_active
            .map(|count| {
                vec![Gauge {
                    name: "orbix.agents.active",
                    unit: "{agent}",
                    description: "Agents running in Orbix panes right now.",
                    value: count,
                }]
            })
            .unwrap_or_default();
        (sums, gauges)
    }
}

/// The exporter thread: batch, then post each non-empty signal with retries.
fn run(
    config: OtelConfig,
    rx: std::sync::mpsc::Receiver<Event>,
    transport: Transport,
    flush_interval: Duration,
    counters: Arc<SharedCounters>,
) {
    let mut state = State::default();
    let mut last_flush = Instant::now();
    loop {
        let wait = flush_interval.saturating_sub(last_flush.elapsed());
        match rx.recv_timeout(wait) {
            Ok(event) => {
                counters.queued.fetch_sub(1, Ordering::Relaxed);
                state.apply(event, &config);
                // Drain what is already queued, up to a batch's worth.
                for _ in 0..QUEUE {
                    match rx.try_recv() {
                        Ok(event) => {
                            counters.queued.fetch_sub(1, Ordering::Relaxed);
                            state.apply(event, &config);
                        }
                        Err(_) => break,
                    }
                }
            }
            Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
            Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                for event in rx.try_iter() {
                    state.apply(event, &config);
                }
                flush(&config, &mut state, &transport, &counters);
                return;
            }
        }
        if last_flush.elapsed() >= flush_interval {
            flush(&config, &mut state, &transport, &counters);
            last_flush = Instant::now();
        }
    }
}

fn flush(config: &OtelConfig, state: &mut State, transport: &Transport, counters: &SharedCounters) {
    let now = crate::security::system_unix_ms();
    if state.metrics_dirty {
        let (sums, gauges) = state.metrics();
        post(
            config,
            transport,
            counters,
            "metrics",
            otlp::metrics_payload(config, &sums, &gauges, now),
        );
        state.metrics_dirty = false;
    }
    if !state.spans.is_empty() {
        let spans = std::mem::take(&mut state.spans);
        post(
            config,
            transport,
            counters,
            "traces",
            otlp::traces_payload(config, &spans),
        );
    }
    if !state.logs.is_empty() {
        let records = std::mem::take(&mut state.logs);
        post(
            config,
            transport,
            counters,
            "logs",
            otlp::logs_payload(config, &records),
        );
    }
}

/// Posts one signal batch, retrying a failed attempt with doubling delays.
fn post(
    config: &OtelConfig,
    transport: &Transport,
    counters: &SharedCounters,
    signal: &str,
    body: serde_json::Value,
) {
    let url = format!("{}/v1/{signal}", config.endpoint());
    let body = body.to_string();
    let mut delay = Duration::from_secs(1);
    for attempt in 0..=RETRIES {
        if attempt > 0 {
            std::thread::sleep(delay);
            delay = (delay * 2).min(Duration::from_secs(30));
        }
        counters.posts.fetch_add(1, Ordering::Relaxed);
        match transport(&url, &config.headers, &body) {
            Ok(status) if (200..300).contains(&status) => {
                counters.sent.fetch_add(1, Ordering::Relaxed);
                return;
            }
            Ok(status) => {
                tracing::debug!(signal, status, attempt, "otel export attempt refused");
            }
            Err(err) => {
                tracing::debug!(signal, %err, attempt, "otel export attempt failed");
            }
        }
    }
    counters.failed.fetch_add(1, Ordering::Relaxed);
    tracing::warn!(signal, "otel export batch dropped after its retries");
}
