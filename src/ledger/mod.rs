//! The cost ledger: one hash-chained JSON line per cost report, under
//! `<state_dir>/ledger.jsonl`. A report comes from a pane's hook, a structured
//! driver, or `ledger add`, and records what an agent spent: US dollars and
//! tokens, with the pane, agent, model, and task it belongs to. Prompts are
//! never stored; a note is redacted and capped like the audit journal's.
//!
//! The chain is the audit journal's: `hash = sha256(prev_hash || canonical
//! json)` with the first entry following 64 zeros, so an edited, inserted, or
//! deleted line breaks [`verify`] at a known `seq`. Appending is best-effort
//! like the journal: a full disk costs the ledger its entry, not the api its
//! availability.
//!
//! Dollars are counted in micro-dollars ([`Usd`]) so a budget compares exact
//! integers; on disk and on the wire a cost is a decimal string.

pub(crate) mod budget;

use std::collections::HashMap;
use std::fs::File;
use std::io::{self, BufRead, BufReader, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};

use crate::security::audit::{self, Broken, ChainedRecord, Verification, GENESIS_HASH};
use crate::security::{create_private_dir, open_private_append, system_unix_ms};

pub(crate) const LEDGER_FILE_NAME: &str = "ledger.jsonl";
/// How much of the file end is read to find the last entry.
const TAIL_BYTES: u64 = 64 * 1024;
/// Longest note kept, in characters.
const NOTE_CHARS: usize = 200;

/// Where a cost report came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    /// A pane's agent hook, posted with its state report.
    Hook,
    /// A structured driver reading the agent's own protocol or files.
    Driver,
    /// `ledger add`, for an agent that reports nothing.
    Manual,
}

impl Source {
    pub fn label(self) -> &'static str {
        match self {
            Self::Hook => "hook",
            Self::Driver => "driver",
            Self::Manual => "manual",
        }
    }
}

/// US dollars, exact to a micro-dollar. Serialized as a decimal string with at
/// most six fraction digits (`"0.42"`, `"12"`, `"1.5"`); deserialized from such a
/// string or a JSON number.
#[derive(
    Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Default, Serialize, Deserialize,
)]
#[serde(try_from = "serde_json::Value", into = "serde_json::Value")]
pub struct Usd(i64);

impl Usd {
    pub const ZERO: Usd = Usd(0);

    /// From micro-dollars.
    pub const fn from_micros(micros: i64) -> Self {
        Self(micros)
    }

    /// Parses a decimal dollar amount, exactly.
    pub fn parse(text: &str) -> Result<Self, String> {
        let text = text.trim();
        if text.is_empty() {
            return Err("cost must be a dollar amount like 0.42".into());
        }
        let (negative, rest) = match text.strip_prefix('-') {
            Some(rest) => (true, rest),
            None => (false, text.strip_prefix('+').unwrap_or(text)),
        };
        let (whole, fraction) = match rest.split_once('.') {
            Some((whole, fraction)) => (whole, fraction),
            None => (rest, ""),
        };
        if whole.is_empty() && fraction.is_empty() {
            return Err(format!(
                "cost must be a dollar amount like 0.42, not {text:?}"
            ));
        }
        if !whole.bytes().all(|b| b.is_ascii_digit())
            || !fraction.bytes().all(|b| b.is_ascii_digit())
        {
            return Err(format!(
                "cost must be a dollar amount like 0.42, not {text:?}"
            ));
        }
        if fraction.len() > 6 {
            return Err(format!("cost {} has more than six decimal places", text));
        }
        let whole: i64 = whole
            .parse()
            .map_err(|_| format!("cost {text:?} is too large"))?;
        let fraction = format!("{fraction:0<6}");
        let fraction: i64 = fraction
            .parse()
            .map_err(|_| format!("cost {text:?} is too large"))?;
        let micros = whole
            .checked_mul(1_000_000)
            .and_then(|micros| micros.checked_add(fraction))
            .ok_or_else(|| format!("cost {text:?} is too large"))?;
        Ok(Self(if negative { -micros } else { micros }))
    }

    /// The amount as a float, for display.
    pub fn as_f64(self) -> f64 {
        self.0 as f64 / 1_000_000.0
    }

    pub fn micros(self) -> i64 {
        self.0
    }

    pub fn is_zero(self) -> bool {
        self.0 == 0
    }

    pub fn is_negative(self) -> bool {
        self.0 < 0
    }

    /// `self + other`, saturating.
    pub fn saturating_add(self, other: Usd) -> Usd {
        Usd(self.0.saturating_add(other.0))
    }

    /// `self - other`, saturating.
    pub fn saturating_sub(self, other: Usd) -> Usd {
        Usd(self.0.saturating_sub(other.0))
    }

    /// The decimal string this amount serializes to.
    pub fn to_decimal(self) -> String {
        let negative = self.0 < 0;
        let micros = self.0.unsigned_abs();
        let whole = micros / 1_000_000;
        let mut text = format!("{whole}.{:0>6}", micros % 1_000_000);
        while text.ends_with('0') {
            text.pop();
        }
        if text.ends_with('.') {
            text.pop();
        }
        if negative && micros != 0 {
            text.insert(0, '-');
        }
        text
    }
}

impl std::fmt::Display for Usd {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.to_decimal())
    }
}

impl TryFrom<serde_json::Value> for Usd {
    type Error = String;

    fn try_from(value: serde_json::Value) -> Result<Self, Self::Error> {
        match value {
            serde_json::Value::String(text) => Self::parse(&text),
            serde_json::Value::Number(number) => Self::parse(&number.to_string()),
            other => Err(format!("cost must be a dollar amount, not {other}")),
        }
    }
}

impl From<Usd> for serde_json::Value {
    fn from(value: Usd) -> Self {
        serde_json::Value::String(value.to_decimal())
    }
}

impl schemars::JsonSchema for Usd {
    fn schema_name() -> std::borrow::Cow<'static, str> {
        std::borrow::Cow::Borrowed("Usd")
    }

    fn json_schema(_: &mut schemars::SchemaGenerator) -> schemars::Schema {
        schemars::json_schema!({
            "type": "string",
            "description": "US dollars as a decimal string with at most six fraction digits, like \"0.42\"",
            "pattern": "^-?[0-9]+(\\.[0-9]{1,6})?$",
            "examples": ["0.42"],
        })
    }
}

/// A cost report before it is recorded.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Draft {
    pub source: Source,
    pub pane_id: Option<String>,
    pub agent: Option<String>,
    pub kind: Option<String>,
    pub model: Option<String>,
    pub task: Option<String>,
    /// What this report adds to the ledger.
    pub cost: Usd,
    pub tokens_in: u64,
    pub tokens_out: u64,
    /// The agent session a cumulative report belongs to.
    pub session: Option<String>,
    /// The session total a cumulative report carried; the entry keeps it so the
    /// next report's delta can be found after a restart.
    pub session_cost: Option<Usd>,
    pub note: Option<String>,
}

/// A cost report as a hook delivers it: either what the turn spent, or the
/// session's running total so far, which the ledger turns into a delta.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Report {
    pub agent: String,
    pub model: Option<String>,
    pub session: Option<String>,
    pub increment: Option<CostSoFar>,
    pub session_total: Option<CostSoFar>,
}

/// Dollars and tokens, as a report states them.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct CostSoFar {
    pub cost: Usd,
    pub tokens_in: u64,
    pub tokens_out: u64,
}

/// The cost a structured driver reads from an agent's own protocol or files:
/// `cost { usd, tokens_in, tokens_out, model }`. There is no producer yet
/// besides tests; [`crate::Security::record_driver_cost`] is the input.
#[derive(Debug, Clone, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
// No producer until the structured drivers land; tests are the only caller now.
#[allow(dead_code)]
pub(crate) struct DriverCost {
    pub usd: Usd,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
}

/// An entry as hashed: everything on the line except `hash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct EntryBody {
    /// `c<seq>`, unique in the file.
    pub id: String,
    /// 1-based and consecutive.
    pub seq: u64,
    /// Unix milliseconds.
    pub ts: u64,
    pub source: Source,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pane_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub kind: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// The task the spend belongs to: a team, an orchestrate run id, or a night.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub task: Option<String>,
    pub cost_usd: Usd,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_in: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tokens_out: Option<u64>,
    /// The agent session a cumulative report was part of.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
    /// The session total a cumulative report carried, after which `cost_usd`
    /// is the delta over the previous report.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_cost_usd: Option<Usd>,
    /// Redacted, at most 200 characters.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub note: Option<String>,
    pub prev_hash: String,
}

impl EntryBody {
    pub fn canonical_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn compute_hash(&self) -> String {
        audit::chain_hash(&self.prev_hash, &self.canonical_json())
    }
}

/// One line of the ledger.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, schemars::JsonSchema)]
pub struct Entry {
    #[serde(flatten)]
    pub body: EntryBody,
    pub hash: String,
}

impl ChainedRecord for Entry {
    fn seq(&self) -> u64 {
        self.body.seq
    }

    fn ts(&self) -> Option<u64> {
        Some(self.body.ts)
    }

    fn prev_hash(&self) -> &str {
        &self.body.prev_hash
    }

    fn compute_hash(&self) -> String {
        self.body.compute_hash()
    }

    fn hash(&self) -> &str {
        &self.hash
    }
}

/// The running total a session reported last.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct SessionTotal {
    cost: i64,
    tokens_in: u64,
    tokens_out: u64,
}

#[derive(Default)]
struct ChainState {
    seq: u64,
    prev_hash: String,
    file: Option<File>,
    /// Last session totals by `(pane, session)`, for cumulative reports.
    sessions: HashMap<(String, String), SessionTotal>,
    /// Whether `sessions` was loaded from the file.
    sessions_loaded: bool,
}

/// The open ledger of one server. `Clone` shares the chain.
#[derive(Clone)]
pub(crate) struct Ledger {
    path: Option<PathBuf>,
    state: Arc<Mutex<ChainState>>,
}

impl Ledger {
    /// A ledger that records nothing.
    pub(crate) fn disabled() -> Self {
        Self {
            path: None,
            state: Arc::default(),
        }
    }

    pub(crate) fn open(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            state: Arc::default(),
        }
    }

    /// The file this ledger appends to; `None` when disabled.
    pub(crate) fn path(&self) -> Option<&Path> {
        self.path.as_deref()
    }

    /// Appends one report. A cumulative report (`Report::session_total`) is
    /// turned into the delta over the session's previous total; a report that
    /// adds nothing new is not an entry. Returns the entry written.
    pub(crate) fn append(&self, draft: Draft) -> Option<Entry> {
        let path = self.path.as_deref()?;
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match append_locked(&mut state, path, draft) {
            Ok(entry) => entry,
            Err(err) => {
                tracing::error!(path = %path.display(), %err, "cost ledger append failed; the request was still answered");
                state.file = None;
                None
            }
        }
    }

    /// The entry a hook report adds, or `None` when the session's total has not
    /// moved since its previous report.
    pub(crate) fn hook_draft(
        &self,
        pane_id: &str,
        report: &Report,
        task: Option<String>,
        note: Option<String>,
    ) -> Option<Draft> {
        let mut draft = Draft {
            source: Source::Hook,
            pane_id: Some(pane_id.to_owned()),
            agent: Some(report.agent.clone()),
            kind: Some(report.agent.clone()),
            model: report.model.clone(),
            task,
            cost: Usd::ZERO,
            tokens_in: 0,
            tokens_out: 0,
            session: report.session.clone(),
            session_cost: None,
            note,
        };
        if let Some(increment) = &report.increment {
            draft.cost = increment.cost;
            draft.tokens_in = increment.tokens_in;
            draft.tokens_out = increment.tokens_out;
            return Some(draft);
        }
        let total = report.session_total.as_ref()?;
        let key = (pane_id.to_owned(), report.session.clone()?);
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !state.sessions_loaded {
            if let Some(path) = self.path.as_deref() {
                state.sessions = load_sessions(path);
            }
            state.sessions_loaded = true;
        }
        let previous = state.sessions.get(&key).copied().unwrap_or_default();
        let current = SessionTotal {
            cost: total.cost.micros(),
            tokens_in: total.tokens_in,
            tokens_out: total.tokens_out,
        };
        // A total that went backwards is a new session under the old id (Claude's
        // `/clear`): the whole total is new spend.
        let (cost, tokens_in, tokens_out) =
            if current.cost < previous.cost || current.tokens_in < previous.tokens_in {
                (total.cost, total.tokens_in, total.tokens_out)
            } else {
                (
                    Usd::from_micros(current.cost - previous.cost),
                    current.tokens_in - previous.tokens_in,
                    current.tokens_out.saturating_sub(previous.tokens_out),
                )
            };
        if cost.is_zero() && tokens_in == 0 && tokens_out == 0 {
            return None;
        }
        state.sessions.insert(key, current);
        draft.session_cost = Some(total.cost);
        draft.cost = cost;
        draft.tokens_in = tokens_in;
        draft.tokens_out = tokens_out;
        Some(draft)
    }
}

fn append_locked(state: &mut ChainState, path: &Path, draft: Draft) -> io::Result<Option<Entry>> {
    // The file stays behind a shared reference: the lock guard borrows it too.
    let mut file = match state.file.as_ref() {
        Some(file) => file,
        None => state.file.insert(open_chain(path)?),
    };
    // Another process (a night run) may have appended since this one last looked.
    let _lock = crate::platform::lock_exclusive(file)?;
    let (seq, prev_hash) = read_tail(path)?.unwrap_or((0, GENESIS_HASH.to_string()));
    state.seq = seq;
    state.prev_hash = prev_hash;
    let note = draft.note.as_deref().map(|note| {
        let capped: String = note.chars().take(NOTE_CHARS).collect();
        crate::redact::redact(&capped)
    });
    let mut body = EntryBody {
        id: String::new(),
        seq: state.seq + 1,
        ts: system_unix_ms(),
        source: draft.source,
        pane_id: draft.pane_id,
        agent: draft.agent,
        kind: draft.kind,
        model: draft.model,
        task: draft.task,
        cost_usd: draft.cost,
        tokens_in: (draft.tokens_in > 0).then_some(draft.tokens_in),
        tokens_out: (draft.tokens_out > 0).then_some(draft.tokens_out),
        session: draft.session,
        session_cost_usd: draft.session_cost,
        note,
        prev_hash: state.prev_hash.clone(),
    };
    body.id = format!("c{}", body.seq);
    let hash = body.compute_hash();
    let mut canonical = body.canonical_json();
    canonical.pop();
    writeln!(file, "{canonical},\"hash\":\"{hash}\"}}")?;
    file.flush()?;
    drop(_lock);
    state.seq = body.seq;
    state.prev_hash = hash.clone();
    Ok(Some(Entry { body, hash }))
}

fn open_chain(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    open_private_append(path)
}

/// `seq` and `hash` of the last entry, or `None` for an empty or absent file.
fn read_tail(path: &Path) -> io::Result<Option<(u64, String)>> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if size == 0 {
        return Ok(None);
    }
    let start = size.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::with_capacity((size - start) as usize);
    std::io::Read::read_to_end(&mut file, &mut tail)?;
    let text = String::from_utf8_lossy(&tail);
    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        return Ok(serde_json::from_str::<Entry>(line)
            .ok()
            .map(|entry| (entry.body.seq, entry.hash)));
    }
    Ok(None)
}

/// The last session total of every `(pane, session)` in the file.
fn load_sessions(path: &Path) -> HashMap<(String, String), SessionTotal> {
    let mut sessions = HashMap::new();
    if let Ok(file) = File::open(path) {
        for line in BufReader::new(file).lines().map_while(Result::ok) {
            let Ok(entry) = serde_json::from_str::<Entry>(&line) else {
                continue;
            };
            if let (Some(pane), Some(session), Some(total)) = (
                entry.body.pane_id,
                entry.body.session,
                entry.body.session_cost_usd,
            ) {
                sessions.insert(
                    (pane, session),
                    SessionTotal {
                        cost: total.micros(),
                        tokens_in: entry.body.tokens_in.unwrap_or_default(),
                        tokens_out: entry.body.tokens_out.unwrap_or_default(),
                    },
                );
            }
        }
    }
    sessions
}

/// Every entry in `path`, oldest first; a line that does not parse is left out,
/// and [`verify`] reports it.
pub fn read(path: &Path) -> io::Result<Vec<Entry>> {
    audit::read_chain::<Entry>(path)
}

/// Walks the chain in `path`. An absent file is a valid empty ledger.
pub fn verify(path: &Path) -> io::Result<Verification> {
    audit::verify_chain::<Entry>(path)
}

/// What went wrong with a [`Broken`] chain, for a report.
pub(crate) fn broken_message(path: &Path, broken: &Broken) -> String {
    format!(
        "ledger chain broken at entry {}: {} ({})",
        broken.seq,
        broken.reason,
        path.display()
    )
}

#[cfg(test)]
mod tests;
