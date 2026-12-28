//! The audit journal: one hash-chained JSON line per mutating api request.
//!
//! The file is `<state_dir>/audit.jsonl`, created `0600` inside a `0700`
//! directory. Every record carries `prev_hash`, the `hash` of the record
//! before it, and its own `hash = sha256(prev_hash || canonical_json(record
//! without hash))`; the first record follows 64 zeros. An edited, inserted, or
//! deleted line therefore breaks the chain at a known `seq`, which
//! [`verify`] reports. Parameters are redacted before they are written: secrets
//! become `[redacted]` and free text is stored as a preview, a length, and a
//! digest, never in full.
//!
//! Writing is best-effort. A failed append is logged and never fails the
//! request, so a full disk costs the journal its records, not the api its
//! availability. [`verify`] cannot see records that were never written; the
//! server log is the only trace of that, and a journal that ends earlier than
//! the session did should be read as incomplete.
//!
//! The chain itself is shared: [`chain_hash`], [`ChainedRecord`], and
//! [`verify_chain`] also back the cost ledger (`ledger.jsonl`), which chains
//! its entries the same way.

use std::fs::File;
use std::io::{self, BufRead, BufReader, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use serde::{de::DeserializeOwned, Deserialize, Serialize};

use crate::api::schema::Method;
use crate::redact::sha256_hex;
use crate::security::{create_private_dir, open_private_append, system_unix_ms};

pub(crate) const JOURNAL_FILE_NAME: &str = "audit.jsonl";
/// `prev_hash` of the first record.
pub const GENESIS_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";
/// How much of the file end is read to find the last record.
const TAIL_BYTES: u64 = 64 * 1024;

/// Who issued a request.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum Actor {
    /// No pane context and no token: a CLI run by the user, or the TUI.
    User,
    /// A CLI run inside a pane (`ORBIX_PANE_ID`), with the pane's agent name
    /// when the server knows it.
    Pane {
        pane_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        agent: Option<String>,
    },
    /// A request signed with an api token; the token's public id.
    Token { token_id: String },
    /// A command a paired phone or linked machine sent through `orbix relay`,
    /// run by the relay as the user: the relay's id and the device it acted
    /// for. The relay is the user's own process; the label says where the
    /// request came from and grants nothing.
    Relay { relay: String, device: String },
    /// The server itself, for a line it writes without a request: a budget
    /// that stopped a task.
    System,
}

/// `sha256(prev_hash || canonical_json(record without hash))`.
pub(crate) fn chain_hash(prev_hash: &str, canonical: &str) -> String {
    let mut input = Vec::with_capacity(prev_hash.len() + canonical.len());
    input.extend_from_slice(prev_hash.as_bytes());
    input.extend_from_slice(canonical.as_bytes());
    sha256_hex(&input)
}

/// One line of a hash-chained file. [`verify_chain`] walks any file whose
/// lines implement it.
pub trait ChainedRecord: DeserializeOwned {
    fn seq(&self) -> u64;
    fn ts(&self) -> Option<u64>;
    fn prev_hash(&self) -> &str;
    fn hash(&self) -> &str;
    fn compute_hash(&self) -> String;
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Error,
}

/// A record as hashed: everything on the line except `hash`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordBody {
    /// 1-based and consecutive while the server runs.
    pub seq: u64,
    /// Unix milliseconds.
    pub ts: u64,
    pub actor: Actor,
    pub method: String,
    /// The request's parameters, redacted.
    pub params: serde_json::Value,
    pub outcome: Outcome,
    /// The error code, present only when the outcome is `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    pub prev_hash: String,
}

impl Actor {
    /// `user`, `pane`, `token`, `relay`, or `system`, as a label an exporter
    /// can carry.
    pub(crate) fn label(&self) -> &'static str {
        match self {
            Self::User => "user",
            Self::Pane { .. } => "pane",
            Self::Token { .. } => "token",
            Self::Relay { .. } => "relay",
            Self::System => "system",
        }
    }
}

impl RecordBody {
    pub fn canonical_json(&self) -> String {
        serde_json::to_string(self).unwrap_or_default()
    }

    pub fn compute_hash(&self) -> String {
        chain_hash(&self.prev_hash, &self.canonical_json())
    }
}

/// One line of the journal.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Record {
    #[serde(flatten)]
    pub body: RecordBody,
    pub hash: String,
}

impl ChainedRecord for Record {
    fn seq(&self) -> u64 {
        self.body.seq
    }

    fn ts(&self) -> Option<u64> {
        Some(self.body.ts)
    }

    fn prev_hash(&self) -> &str {
        &self.body.prev_hash
    }

    fn hash(&self) -> &str {
        &self.hash
    }

    fn compute_hash(&self) -> String {
        self.body.compute_hash()
    }
}

/// What [`verify`] found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Verification {
    /// Records read before the chain broke, or all of them.
    pub count: u64,
    pub first_ts: Option<u64>,
    pub last_ts: Option<u64>,
    pub broken: Option<Broken>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Broken {
    /// `seq` of the first bad record.
    pub seq: u64,
    pub reason: String,
}

#[derive(Default)]
struct ChainState {
    seq: u64,
    prev_hash: String,
    file: Option<File>,
}

/// The open journal of one server. `Clone` shares the chain.
#[derive(Clone)]
pub(crate) struct AuditJournal {
    path: Option<PathBuf>,
    state: std::sync::Arc<Mutex<ChainState>>,
}

impl AuditJournal {
    /// A journal that records nothing.
    pub(crate) fn disabled() -> Self {
        Self {
            path: None,
            state: std::sync::Arc::default(),
        }
    }

    pub(crate) fn open(path: PathBuf) -> Self {
        Self {
            path: Some(path),
            state: std::sync::Arc::default(),
        }
    }

    /// Appends one record. Fails only in the log: the request that caused it
    /// has already been answered.
    pub(crate) fn append(
        &self,
        actor: Actor,
        method: &str,
        params: serde_json::Value,
        outcome: Outcome,
        error: Option<&str>,
    ) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        // The export is opt-in; nothing is cloned for it while it is off.
        let export = crate::otel::global().exports("audit");
        let exported = export.then(|| (actor.clone(), params.clone()));
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        match append_locked(&mut state, path, actor, method, params, outcome, error) {
            Ok(seq) => {
                if let Some((actor, params)) = exported {
                    crate::otel::audit_record(&Record {
                        body: RecordBody {
                            seq,
                            ts: system_unix_ms(),
                            actor,
                            method: method.to_owned(),
                            params,
                            outcome,
                            error: error.map(str::to_owned),
                            prev_hash: String::new(),
                        },
                        hash: String::new(),
                    });
                }
            }
            Err(err) => {
                tracing::error!(path = %path.display(), %err, "audit journal append failed; the request was still answered");
                state.file = None;
            }
        }
    }

    /// Starts a record for `method` when the journal records it and is enabled.
    pub(crate) fn begin(&self, method: &Method) -> Option<PendingRecord> {
        if self.path.is_none() || !method.is_audited() {
            return None;
        }
        let params = match serde_json::to_value(method).ok()? {
            serde_json::Value::Object(mut envelope) => envelope
                .remove("params")
                .unwrap_or(serde_json::Value::Object(Default::default())),
            _ => serde_json::Value::Object(Default::default()),
        };
        Some(PendingRecord {
            journal: self.clone(),
            method: crate::api::api_method_name(method),
            params: crate::redact::redact_value("", &params),
        })
    }
}

/// A record waiting for its outcome.
pub(crate) struct PendingRecord {
    journal: AuditJournal,
    method: &'static str,
    params: serde_json::Value,
}

impl PendingRecord {
    pub(crate) fn finish(self, actor: Actor, outcome: Outcome, error: Option<&str>) {
        self.journal
            .append(actor, self.method, self.params, outcome, error);
    }
}

fn append_locked(
    state: &mut ChainState,
    path: &Path,
    actor: Actor,
    method: &str,
    params: serde_json::Value,
    outcome: Outcome,
    error: Option<&str>,
) -> io::Result<u64> {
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
    let body = RecordBody {
        seq: state.seq + 1,
        ts: system_unix_ms(),
        actor,
        method: method.to_string(),
        params,
        outcome,
        error: error.map(str::to_string),
        prev_hash: state.prev_hash.clone(),
    };
    let hash = body.compute_hash();
    let mut canonical = body.canonical_json();
    canonical.pop();
    writeln!(file, "{canonical},\"hash\":\"{hash}\"}}")?;
    file.flush()?;
    state.seq = body.seq;
    state.prev_hash = hash;
    Ok(body.seq)
}

fn open_chain(path: &Path) -> io::Result<File> {
    if let Some(parent) = path.parent() {
        create_private_dir(parent)?;
    }
    open_private_append(path)
}

/// `seq` and `hash` of the last record, or `None` for an empty or absent file.
/// An unreadable tail yields `None` too, so the next record starts a new
/// genesis that [`verify`] flags instead of a silently repaired chain.
fn read_tail(path: &Path) -> io::Result<Option<(u64, String)>> {
    let mut file = File::open(path)?;
    let size = file.metadata()?.len();
    if size == 0 {
        return Ok(None);
    }
    let start = size.saturating_sub(TAIL_BYTES);
    file.seek(SeekFrom::Start(start))?;
    let mut tail = Vec::with_capacity((size - start) as usize);
    file.read_to_end(&mut tail)?;
    let text = String::from_utf8_lossy(&tail);
    for line in text.lines().rev() {
        let line = line.trim();
        if line.is_empty() {
            continue;
        }
        return Ok(serde_json::from_str::<Record>(line)
            .ok()
            .map(|record| (record.body.seq, record.hash)));
    }
    Ok(None)
}

/// Walks the chain in `path`. An absent file is a valid empty journal.
pub fn verify(path: &Path) -> io::Result<Verification> {
    verify_chain::<Record>(path)
}

/// Walks the hash chain of `R` lines in `path`. An absent file is a valid
/// empty chain; the first bad line ends the walk and is reported.
pub fn verify_chain<R: ChainedRecord>(path: &Path) -> io::Result<Verification> {
    let mut verification = Verification {
        count: 0,
        first_ts: None,
        last_ts: None,
        broken: None,
    };
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(verification),
        Err(err) => return Err(err),
    };
    let mut expected_seq = 1_u64;
    let mut prev_hash = GENESIS_HASH.to_string();
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        let broken = |reason: String| Broken {
            seq: expected_seq,
            reason,
        };
        let record: R = match serde_json::from_str(&line) {
            Ok(record) => record,
            Err(err) => {
                verification.broken = Some(broken(format!(
                    "record {expected_seq} is not a valid record: {err}"
                )));
                return Ok(verification);
            }
        };
        if record.seq() != expected_seq {
            verification.broken = Some(broken(format!(
                "expected seq {expected_seq}, found {}",
                record.seq()
            )));
            return Ok(verification);
        }
        if record.prev_hash() != prev_hash {
            verification.broken = Some(broken(format!(
                "prev_hash {} does not match the previous record's hash {}",
                record.prev_hash(),
                prev_hash
            )));
            return Ok(verification);
        }
        let computed = record.compute_hash();
        if computed != record.hash() {
            verification.broken = Some(broken(format!(
                "hash {} does not match the record's content (computed {computed})",
                record.hash()
            )));
            return Ok(verification);
        }
        if let Some(ts) = record.ts() {
            if verification.first_ts.is_none() {
                verification.first_ts = Some(ts);
            }
            verification.last_ts = Some(ts);
        }
        verification.count = record.seq();
        prev_hash = record.hash().to_owned();
        expected_seq += 1;
    }
    Ok(verification)
}

/// The last `limit` records, oldest first.
pub fn tail(path: &Path, limit: usize) -> io::Result<Vec<Record>> {
    if limit == 0 {
        return Ok(Vec::new());
    }
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut lines: std::collections::VecDeque<String> = std::collections::VecDeque::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if lines.len() == limit {
            lines.pop_front();
        }
        lines.push_back(line);
    }
    Ok(lines
        .into_iter()
        .filter_map(|line| serde_json::from_str(&line).ok())
        .collect())
}

/// Every line of `path` that parses, oldest first. A line that does not parse
/// is left out; [`verify_chain`] reports it.
pub fn read_chain<R: DeserializeOwned>(path: &Path) -> io::Result<Vec<R>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err),
    };
    let mut records = Vec::new();
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        if let Ok(record) = serde_json::from_str(&line) {
            records.push(record);
        }
    }
    Ok(records)
}

/// Summary for `orbix audit status`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JournalStatus {
    pub size_bytes: u64,
    pub records: u64,
    pub last: Option<Record>,
}

pub fn status(path: &Path) -> io::Result<Option<JournalStatus>> {
    let file = match File::open(path) {
        Ok(file) => file,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err),
    };
    let size_bytes = file.metadata()?.len();
    let mut records = 0_u64;
    let mut last_line = None;
    for line in BufReader::new(file).lines() {
        let line = line?;
        if line.trim().is_empty() {
            continue;
        }
        records += 1;
        last_line = Some(line);
    }
    Ok(Some(JournalStatus {
        size_bytes,
        records,
        last: last_line.and_then(|line| serde_json::from_str(&line).ok()),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("orbix-audit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        dir
    }

    fn journal(name: &str) -> (AuditJournal, PathBuf) {
        let path = dir(name).join(JOURNAL_FILE_NAME);
        (AuditJournal::open(path.clone()), path)
    }

    fn params() -> serde_json::Value {
        serde_json::json!({"target_pane_id": "w1-1", "text": "deploy with password: hunter2"})
    }

    fn read(path: &Path) -> Vec<Record> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn records_form_a_hash_chain_that_verifies() {
        let (journal, path) = journal("chain");
        journal.append(Actor::User, "pane.split", params(), Outcome::Ok, None);
        journal.append(
            Actor::Pane {
                pane_id: "w1-2".into(),
                agent: None,
            },
            "agent.send",
            params(),
            Outcome::Error,
            Some("agent_blocked"),
        );
        let records = read(&path);
        assert_eq!(records.len(), 2);
        assert_eq!(records[0].body.seq, 1);
        assert_eq!(records[0].body.prev_hash, GENESIS_HASH);
        assert_eq!(records[1].body.prev_hash, records[0].hash);
        assert_eq!(records[0].hash, records[0].body.compute_hash());
        assert_eq!(records[1].hash, records[1].body.compute_hash());
        assert_eq!(records[0].hash.len(), 64);
        assert!(records[0]
            .hash
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_eq!(records[1].body.error.as_deref(), Some("agent_blocked"));
        assert!(records[0].body.error.is_none());
        let line = std::fs::read_to_string(&path)
            .unwrap()
            .lines()
            .next()
            .unwrap()
            .to_string();
        assert!(line.ends_with(&format!(
            "\"prev_hash\":\"{GENESIS_HASH}\",\"hash\":\"{}\"}}",
            records[0].hash
        )));
        assert_eq!(line.matches('"').count() % 2, 0);

        let verified = verify(&path).unwrap();
        assert_eq!(verified.count, 2);
        assert_eq!(verified.broken, None);
        assert!(verified.first_ts.unwrap() <= verified.last_ts.unwrap());
        assert_eq!(status(&path).unwrap().unwrap().records, 2);
        assert_eq!(
            status(&path).unwrap().unwrap().last.unwrap().hash,
            records[1].hash
        );
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_new_journal_continues_the_chain_after_a_restart() {
        let (first, path) = journal("restart");
        first.append(Actor::User, "pane.split", params(), Outcome::Ok, None);
        drop(first);
        let second = AuditJournal::open(path.clone());
        second.append(Actor::User, "pane.close", params(), Outcome::Ok, None);
        let records = read(&path);
        assert_eq!(records.len(), 2);
        assert_eq!(records[1].body.seq, 2);
        assert_eq!(records[1].body.prev_hash, records[0].hash);
        assert_eq!(verify(&path).unwrap().broken, None);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn tampering_breaks_the_chain_at_the_edited_record() {
        let (journal, path) = journal("tamper");
        for seq in 0..4 {
            journal.append(
                Actor::User,
                &format!("method{seq}"),
                params(),
                Outcome::Ok,
                None,
            );
        }
        let original = std::fs::read_to_string(&path).unwrap();

        // One byte of a method name changes.
        let tampered = original.replacen("method1", "method2", 1);
        std::fs::write(&path, &tampered).unwrap();
        let verified = verify(&path).unwrap();
        assert_eq!(verified.count, 1);
        assert_eq!(verified.broken.as_ref().unwrap().seq, 2);
        assert!(verified.broken.as_ref().unwrap().reason.contains("hash"));

        // A record deleted in the middle.
        let lines: Vec<&str> = original.lines().collect();
        std::fs::write(&path, format!("{}\n{}\n", lines[0], lines[2])).unwrap();
        assert_eq!(verify(&path).unwrap().broken.unwrap().seq, 2);

        // The genesis prev_hash.
        std::fs::write(&path, original.replacen(GENESIS_HASH, &"0".repeat(63), 1)).unwrap();
        assert_eq!(verify(&path).unwrap().broken.unwrap().seq, 1);

        // Restored.
        std::fs::write(&path, &original).unwrap();
        assert_eq!(verify(&path).unwrap().broken, None);
        assert_eq!(verify(&path).unwrap().count, 4);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn an_absent_or_empty_journal_is_a_valid_empty_chain() {
        let dir = std::env::temp_dir().join(format!("orbix-audit-{}-absent", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let path = dir.join(JOURNAL_FILE_NAME);
        assert_eq!(verify(&path).unwrap().count, 0);
        assert!(status(&path).unwrap().is_none());
        assert!(tail(&path, 5).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn journal_file_and_directory_are_private() {
        use std::os::unix::fs::PermissionsExt;

        let (journal, path) = journal("private");
        journal.append(Actor::User, "pane.split", params(), Outcome::Ok, None);
        let dir_mode = std::fs::metadata(path.parent().unwrap())
            .unwrap()
            .permissions()
            .mode()
            & 0o777;
        let file_mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
        assert_eq!(dir_mode, 0o700);
        assert_eq!(file_mode, 0o600);
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[test]
    fn a_disabled_journal_records_nothing() {
        let journal = AuditJournal::disabled();
        journal.append(Actor::User, "pane.split", params(), Outcome::Ok, None);
        let close = Method::PaneClose(crate::api::schema::PaneTarget {
            pane_id: "w1-1".into(),
        });
        assert!(journal.begin(&close).is_none());
    }

    #[test]
    fn begin_redacts_parameters_and_skips_unaudited_methods() {
        let (journal, _path) = journal("begin");
        assert!(journal
            .begin(&Method::PaneList(Default::default()))
            .is_none());
        let split = crate::api::schema::PaneSplitParams {
            caller_pane_id: None,
            grants: Default::default(),
            workspace_id: None,
            target_pane_id: Some("w1-1".into()),
            direction: crate::api::schema::SplitDirection::Down,
            ratio: None,
            cwd: Some("sk-abcdefghijklmnopqrstuvwx".into()),
            focus: false,
            right_click: Default::default(),
            env: [("API_TOKEN".to_string(), "abc".to_string())]
                .into_iter()
                .collect(),
        };
        let pending = journal.begin(&Method::PaneSplit(split)).unwrap();
        assert_eq!(pending.method, "pane.split");
        assert_eq!(pending.params["cwd"], crate::redact::REDACTED);
        assert_eq!(pending.params["env"]["API_TOKEN"], crate::redact::REDACTED);
        assert_eq!(pending.params["target_pane_id"], "w1-1");
        assert_eq!(pending.params["direction"], "down");
        let _ = std::fs::remove_dir_all(_path.parent().unwrap());
    }

    #[test]
    fn tail_returns_the_last_records_oldest_first() {
        let (journal, path) = journal("tail");
        for seq in 0..5 {
            journal.append(Actor::User, &format!("m{seq}"), params(), Outcome::Ok, None);
        }
        let records = tail(&path, 2).unwrap();
        assert_eq!(
            records.iter().map(|r| r.body.seq).collect::<Vec<_>>(),
            vec![4, 5]
        );
        assert_eq!(records[1].body.method, "m4");
        assert!(tail(&path, 0).unwrap().is_empty());
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
