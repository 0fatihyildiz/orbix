//! Shared work for several agents in one repository: a task list with atomic
//! claims and file reservations that report conflicts instead of blocking.
//!
//! One JSON file per scope under `<state_dir>/tasks/` holds both. The scope is
//! the repository's git common directory (every worktree of a repository shares
//! one list), else the caller's directory itself. Every change reads, mutates,
//! and atomically replaces the whole file under a lock file, so two servers on
//! one state directory never interleave. Nothing queues: a claim or a
//! reservation that conflicts is an answer. The lock file itself is waited for
//! only as long as [`crate::platform::lock_exclusive`] waits (a few seconds,
//! should another process hold it), after which the change answers
//! `tasks_unavailable` rather than stall the server.
//!
//! Reservations are coordination hints, not locks. Every caller is the same
//! operating-system account, so an agent that ignores the list can still write
//! a reserved path (see `security`). A reservation ends at its TTL, when its
//! holder releases it, when the app sees the holder's pane close or its agent
//! released ([`TaskStore::release_terminal`]), and after a restart when the
//! holder's pane did not come back ([`TaskStore::retain_live_panes`]).

use std::collections::BTreeMap;
use std::fs::OpenOptions;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use serde::{Deserialize, Serialize};

use crate::api::schema::{Reservation, TaskHolder, TaskRecord, TaskStatus, TaskStatusFilter};
use crate::redact::redact;
use crate::security::Clock;

/// The state file's format version.
const VERSION: u32 = 1;
/// Longest title kept, in characters.
const MAX_TITLE_CHARS: usize = 200;
/// Longest readable part of a scope's file name, in bytes.
const MAX_FILE_NAME_READABLE_BYTES: usize = 48;

/// The list a working directory belongs to, and the checkout its paths are
/// made relative to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Scope {
    /// The repository's git common directory, else the directory itself.
    pub key: String,
    /// The caller's checkout: a worktree root, a repository root, or the directory itself.
    pub root: PathBuf,
    /// `root` with symlinks resolved, so an absolute path spelled either way is accepted.
    pub canonical_root: PathBuf,
}

/// The scope of the caller's working directory.
pub(crate) fn scope_of(cwd: &Path) -> Scope {
    match crate::workspace::git_space_metadata(cwd) {
        Some(space) => Scope {
            key: space.key,
            root: space.repo_root.clone(),
            canonical_root: crate::worktree::canonical_or_original(&space.repo_root),
        },
        None => Scope {
            key: crate::worktree::canonical_or_original(cwd)
                .display()
                .to_string(),
            root: cwd.to_path_buf(),
            canonical_root: crate::worktree::canonical_or_original(cwd),
        },
    }
}

/// Why a task or reservation request was refused: an error code, its message,
/// and the structured fields the error envelope carries beside them.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct TaskError {
    pub code: &'static str,
    pub message: String,
    pub details: BTreeMap<&'static str, serde_json::Value>,
}

impl TaskError {
    fn new(code: &'static str, message: impl Into<String>) -> Self {
        Self {
            code,
            message: message.into(),
            details: BTreeMap::new(),
        }
    }

    fn with(mut self, key: &'static str, value: impl Serialize) -> Self {
        self.details.insert(
            key,
            serde_json::to_value(value).unwrap_or(serde_json::Value::Null),
        );
        self
    }
}

/// A reservation as the file keeps it, beside what the API reports.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
struct StoredReservation {
    #[serde(flatten)]
    reservation: Reservation,
    /// The holder's terminal while it lives, so its end releases the reservation.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    terminal_id: Option<String>,
    /// The server session that made it: pane and terminal ids are only unique
    /// inside one server, so another server never releases it.
    #[serde(default)]
    session: String,
}

impl StoredReservation {
    fn holder(&self) -> TaskHolder {
        TaskHolder::of(
            self.reservation.agent.as_deref(),
            self.reservation.pane_id.as_deref(),
        )
    }
}

/// One scope's file.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
struct State {
    version: u32,
    /// The highest task id handed out.
    #[serde(default)]
    last_id: u64,
    #[serde(default)]
    tasks: Vec<TaskRecord>,
    #[serde(default)]
    reservations: Vec<StoredReservation>,
}

impl State {
    fn prune(&mut self, now: u64) {
        self.reservations
            .retain(|reservation| reservation.reservation.expires_at.is_none_or(|at| at > now));
    }

    fn task_mut(&mut self, id: &str) -> Option<&mut TaskRecord> {
        self.tasks.iter_mut().find(|task| task.id == id)
    }
}

/// The task lists and reservations of every scope, under one directory.
pub(crate) struct TaskStore {
    /// `<state_dir>/tasks`; `None` keeps nothing, which is what the TUI's own
    /// app and unit tests get.
    dir: Option<PathBuf>,
    session: String,
    clock: Clock,
    /// `[tasks] reservation_ttl` in milliseconds; `0` never expires.
    default_ttl_ms: AtomicU64,
}

impl TaskStore {
    pub(crate) fn open(dir: PathBuf, session: impl Into<String>, default_ttl_ms: u64) -> Self {
        Self {
            dir: Some(dir),
            session: session.into(),
            clock: Clock::new(),
            default_ttl_ms: AtomicU64::new(default_ttl_ms),
        }
    }

    /// A store that answers from an empty list and keeps nothing.
    pub(crate) fn detached() -> Self {
        Self {
            dir: None,
            session: String::new(),
            clock: Clock::new(),
            default_ttl_ms: AtomicU64::new(0),
        }
    }

    pub(crate) fn set_default_ttl_ms(&self, ttl_ms: u64) {
        self.default_ttl_ms.store(ttl_ms, Ordering::Relaxed);
    }

    pub(crate) fn default_ttl_ms(&self) -> u64 {
        self.default_ttl_ms.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn pin_clock(&self, now_ms: u64) {
        self.clock.set(now_ms);
    }

    fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Adds one open task; `notes` is redacted before it is kept.
    pub(crate) fn add(
        &self,
        scope: &Scope,
        title: &str,
        notes: Option<&str>,
        priority: i64,
    ) -> Result<TaskRecord, TaskError> {
        let title = title.trim();
        if title.is_empty()
            || title.chars().count() > MAX_TITLE_CHARS
            || title.chars().any(char::is_control)
        {
            return Err(TaskError::new(
                "invalid_task_title",
                format!("task title must be 1 to {MAX_TITLE_CHARS} characters without control characters"),
            ));
        }
        let notes = redacted(notes);
        self.change(scope, |state, now| {
            state.last_id += 1;
            let task = TaskRecord {
                id: format!("t{}", state.last_id),
                status: TaskStatus::Open,
                title: title.to_owned(),
                notes,
                priority,
                created_at: now,
                claimed_by: None,
                claimed_at: None,
                done_at: None,
                summary: None,
            };
            state.tasks.push(task.clone());
            Ok(task)
        })
    }

    /// The scope's tasks by status, highest priority first, oldest first within
    /// a priority.
    pub(crate) fn list(
        &self,
        scope: &Scope,
        status: TaskStatusFilter,
    ) -> Result<Vec<TaskRecord>, TaskError> {
        self.inspect(scope, |state, _| {
            let mut tasks: Vec<TaskRecord> = state
                .tasks
                .iter()
                .filter(|task| status == TaskStatusFilter::All || status == task.status.into())
                .cloned()
                .collect();
            tasks.sort_by(|a, b| {
                b.priority
                    .cmp(&a.priority)
                    .then(a.created_at.cmp(&b.created_at))
                    .then(a.id.cmp(&b.id))
            });
            Ok(tasks)
        })
    }

    /// Claims a task for `holder`. The first claimant wins; a later one gets
    /// `task_already_claimed` and nothing changes. Claiming a task the holder
    /// already has changes nothing either.
    pub(crate) fn claim(
        &self,
        scope: &Scope,
        task_id: &str,
        holder: &TaskHolder,
    ) -> Result<TaskRecord, TaskError> {
        self.change(scope, |state, now| {
            let task = state
                .task_mut(task_id)
                .ok_or_else(|| task_not_found(task_id))?;
            match &task.status {
                TaskStatus::Open => {}
                TaskStatus::Done => {
                    return Err(TaskError::new(
                        "task_already_done",
                        format!("task {task_id} is already done"),
                    ))
                }
                TaskStatus::Claimed => {
                    if !task
                        .claimed_by
                        .as_ref()
                        .is_some_and(|claimed| claimed.matches(holder))
                    {
                        return Err(already_claimed(task_id, task));
                    }
                    return Ok(task.clone());
                }
            }
            task.status = TaskStatus::Claimed;
            task.claimed_by = Some(holder.clone());
            task.claimed_at = Some(now);
            Ok(task.clone())
        })
    }

    /// Marks a claimed task done. Only its holder may, or the human outside any
    /// pane; a task already done stays as it is.
    pub(crate) fn done(
        &self,
        scope: &Scope,
        task_id: &str,
        holder: &TaskHolder,
        summary: Option<&str>,
    ) -> Result<TaskRecord, TaskError> {
        let summary = redacted(summary);
        self.change(scope, |state, now| {
            let task = state
                .task_mut(task_id)
                .ok_or_else(|| task_not_found(task_id))?;
            match &task.status {
                TaskStatus::Open => {
                    return Err(TaskError::new(
                        "task_not_claimed",
                        format!("task {task_id} is open; claim it before marking it done"),
                    ))
                }
                TaskStatus::Done => {
                    check_holder(task, holder)?;
                    return Ok(task.clone());
                }
                TaskStatus::Claimed => {}
            }
            check_holder(task, holder)?;
            task.status = TaskStatus::Done;
            task.done_at = Some(now);
            if summary.is_some() {
                task.summary = summary;
            }
            Ok(task.clone())
        })
    }

    /// Gives a claimed task back to the list. Only its holder may, or the human
    /// outside any pane; an open task stays open and a done task stays done.
    pub(crate) fn release_task(
        &self,
        scope: &Scope,
        task_id: &str,
        holder: &TaskHolder,
    ) -> Result<TaskRecord, TaskError> {
        self.change(scope, |state, _| {
            let task = state_task(state, task_id)?;
            match &task.status {
                TaskStatus::Open => return Ok(task.clone()),
                TaskStatus::Done => {
                    return Err(TaskError::new(
                        "task_already_done",
                        format!("task {task_id} is done; there is nothing to release"),
                    ))
                }
                TaskStatus::Claimed => {}
            }
            check_holder(task, holder)?;
            task.status = TaskStatus::Open;
            task.claimed_by = None;
            task.claimed_at = None;
            Ok(task.clone())
        })
    }

    /// Reserves every path for `holder`, or nothing when one of them overlaps
    /// another holder's active reservation. A path the holder already has is
    /// renewed until the new expiry.
    pub(crate) fn reserve(
        &self,
        scope: &Scope,
        holder: &TaskHolder,
        terminal_id: Option<&str>,
        paths: &[String],
        task: Option<&str>,
        ttl_ms: u64,
    ) -> Result<Vec<Reservation>, TaskError> {
        self.change(scope, |state, now| {
            if let Some(task) = task {
                if state.task_mut(task).is_none() {
                    return Err(task_not_found(task));
                }
            }
            let conflicts: Vec<Reservation> = state
                .reservations
                .iter()
                .filter(|reservation| !reservation.holder().matches(holder))
                .filter(|reservation| {
                    paths
                        .iter()
                        .any(|path| overlaps(path, &reservation.reservation.path))
                })
                .map(|reservation| reservation.reservation.clone())
                .collect();
            if !conflicts.is_empty() {
                let paths = paths.join(", ");
                return Err(TaskError::new(
                    "reservation_conflict",
                    format!(
                        "{paths} conflicts with another holder's reservation; nothing was reserved"
                    ),
                )
                .with("conflicts", conflicts));
            }
            let expires_at = expiry(now, ttl_ms);
            let mut placed = Vec::with_capacity(paths.len());
            for path in paths {
                let index = state
                    .reservations
                    .iter()
                    .position(|reservation| &reservation.reservation.path == path);
                let reservation = match index {
                    Some(index) => {
                        let existing = &mut state.reservations[index];
                        existing.reservation.expires_at = expires_at;
                        existing.terminal_id = terminal_id.map(str::to_owned);
                        if task.is_some() {
                            existing.reservation.task = task.map(str::to_owned);
                        }
                        existing.reservation.clone()
                    }
                    None => {
                        let reservation = Reservation {
                            path: path.clone(),
                            holder: holder.name(),
                            agent: holder.agent.clone(),
                            pane_id: holder.pane_id.clone(),
                            task: task.map(str::to_owned),
                            since: now,
                            expires_at,
                        };
                        state.reservations.push(StoredReservation {
                            reservation: reservation.clone(),
                            terminal_id: terminal_id.map(str::to_owned),
                            session: self.session.clone(),
                        });
                        reservation
                    }
                };
                placed.push(reservation);
            }
            state
                .reservations
                .sort_by(|a, b| a.reservation.path.cmp(&b.reservation.path));
            Ok(placed)
        })
    }

    /// Every active reservation of the scope, by path.
    pub(crate) fn reservations(&self, scope: &Scope) -> Result<Vec<Reservation>, TaskError> {
        self.inspect(scope, |state, _| {
            Ok(state
                .reservations
                .iter()
                .map(|reservation| reservation.reservation.clone())
                .collect())
        })
    }

    /// Releases the reservations of `holder` on `paths`, or every one of the
    /// holder's reservations when `paths` is `None`. The human outside any pane
    /// releases anyone's. Answers with what was released.
    pub(crate) fn release_reservations(
        &self,
        scope: &Scope,
        holder: &TaskHolder,
        paths: Option<&[String]>,
    ) -> Result<Vec<Reservation>, TaskError> {
        self.change(scope, |state, _| {
            let mut released = Vec::new();
            state.reservations.retain(|reservation| {
                let ours = holder.pane_id.is_none() || reservation.holder().matches(holder);
                let named = paths.is_none_or(|paths| paths.contains(&reservation.reservation.path));
                if ours && named {
                    released.push(reservation.reservation.clone());
                    false
                } else {
                    true
                }
            });
            Ok(released)
        })
    }

    /// Ends every reservation of this server whose holder's terminal is gone:
    /// the pane closed, or its agent was released.
    pub(crate) fn release_terminal(&self, terminal_id: &str) {
        let Some(dir) = &self.dir else {
            return;
        };
        self.for_each_file(dir, |state| {
            let before = state.reservations.len();
            state.reservations.retain(|reservation| {
                !(reservation.terminal_id.as_deref() == Some(terminal_id)
                    && reservation.session == self.session)
            });
            state.reservations.len() != before
        });
    }

    /// After a restart: reservations whose pane did not come back end, and the
    /// rest follow their pane's new terminal. `live` answers a pane's terminal id.
    pub(crate) fn retain_live_panes(&self, live: impl Fn(&str) -> Option<String>) {
        let Some(dir) = &self.dir else {
            return;
        };
        self.for_each_file(dir, |state| {
            let before = state.clone();
            let gone: Vec<String> = state
                .reservations
                .iter()
                .filter(|reservation| reservation.session == self.session)
                .filter_map(|reservation| reservation.reservation.pane_id.clone())
                .filter(|pane_id| live(pane_id).is_none())
                .collect();
            state.reservations.retain(|reservation| {
                !reservation
                    .reservation
                    .pane_id
                    .as_ref()
                    .is_some_and(|pane_id| gone.contains(pane_id))
            });
            for reservation in &mut state.reservations {
                if reservation.session != self.session {
                    continue;
                }
                if let Some(terminal_id) =
                    reservation.reservation.pane_id.as_deref().and_then(&live)
                {
                    reservation.terminal_id = Some(terminal_id);
                }
            }
            state.reservations != before.reservations
        })
    }

    /// Reads one scope's file under its lock, lets `mutation` change it, and
    /// writes it back when the mutation succeeded.
    fn change<T>(
        &self,
        scope: &Scope,
        mutation: impl FnOnce(&mut State, u64) -> Result<T, TaskError>,
    ) -> Result<T, TaskError> {
        self.with_state(scope, true, mutation)
    }

    /// Reads one scope's file under its lock without writing it back.
    fn inspect<T>(
        &self,
        scope: &Scope,
        read: impl FnOnce(&mut State, u64) -> Result<T, TaskError>,
    ) -> Result<T, TaskError> {
        self.with_state(scope, false, read)
    }

    /// A store that keeps nothing runs `mutation` on an empty list.
    fn with_state<T>(
        &self,
        scope: &Scope,
        save_changes: bool,
        mutation: impl FnOnce(&mut State, u64) -> Result<T, TaskError>,
    ) -> Result<T, TaskError> {
        let Some(dir) = &self.dir else {
            return mutation(&mut State::default(), self.now());
        };
        let path = dir.join(file_name(&scope.key));
        let result = with_lock_file(&path, |state| {
            *state = load(&path);
            let now = self.now();
            state.prune(now);
            let result = mutation(state, now)?;
            if save_changes {
                save(&path, state)?;
            }
            Ok(result)
        });
        result.map_err(|err| match err {
            LockedError::Task(error) => error,
            LockedError::Io(err) => TaskError::new(
                "tasks_unavailable",
                format!("could not read or write {}: {err}", path.display()),
            ),
        })
    }

    /// Runs `change` on every scope file under the directory and writes back
    /// the ones it changed. Best effort: an unreadable file is logged and left.
    fn for_each_file(&self, dir: &Path, change: impl Fn(&mut State) -> bool) {
        let Ok(entries) = std::fs::read_dir(dir) else {
            return;
        };
        for path in entries.flatten().map(|entry| entry.path()) {
            if path.extension().is_none_or(|extension| extension != "json") {
                continue;
            }
            if let Err(err) = with_lock_file(&path, |state| {
                *state = load(&path);
                if change(state) {
                    save(&path, state)?;
                }
                Ok(())
            }) {
                tracing::warn!(path = %path.display(), error = ?err, "could not update the task list");
            }
        }
    }
}

#[derive(Debug)]
enum LockedError {
    Task(TaskError),
    Io(io::Error),
}

impl From<io::Error> for LockedError {
    fn from(err: io::Error) -> Self {
        LockedError::Io(err)
    }
}

impl From<TaskError> for LockedError {
    fn from(error: TaskError) -> Self {
        LockedError::Task(error)
    }
}

/// Opens (or creates) the lock file beside `path`, holds it, and runs `work`
/// with the state to fill and change. Claims run on the app loop, so the
/// lock is waited for only as long as [`crate::platform::lock_exclusive`]
/// waits; a process that holds it longer fails the change with
/// `tasks_unavailable` instead of freezing every pane.
fn with_lock_file<T>(
    path: &Path,
    work: impl FnOnce(&mut State) -> Result<T, LockedError>,
) -> Result<T, LockedError> {
    let lock_path = lock_path(path);
    if let Some(parent) = lock_path.parent() {
        crate::security::create_private_dir(parent)?;
    }
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&lock_path)?;
    let _held = crate::platform::lock_exclusive(&lock)?;
    let mut state = State::default();
    work(&mut state)
}

fn lock_path(path: &Path) -> PathBuf {
    let name = path
        .file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .unwrap_or_else(|| "scope.json".to_owned());
    path.with_file_name(format!(".{name}.lock"))
}

/// The scope's file name: the readable part of its key and a digest of the
/// whole key, so two scopes never share a file and no name grows past a
/// file system's limit.
fn file_name(key: &str) -> String {
    let readable: String = key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, '.' | '-' | '_') {
                c
            } else {
                '-'
            }
        })
        .collect();
    let readable = readable.trim_matches('-');
    let cut = readable
        .char_indices()
        .nth(MAX_FILE_NAME_READABLE_BYTES)
        .map_or(readable.len(), |(index, _)| index);
    let readable = if readable[..cut].is_empty() {
        "scope"
    } else {
        &readable[..cut]
    };
    let digest = crate::redact::sha256_hex(key.as_bytes());
    format!("{readable}-{digest}.json", digest = &digest[..12])
}

/// The file's state; a missing file is an empty list and a damaged one is
/// logged and read as empty, so one bad write cannot wedge every worker.
fn load(path: &Path) -> State {
    let text = match std::fs::read_to_string(path) {
        Ok(text) => text,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return State::default(),
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "could not read task list; using an empty one");
            return State::default();
        }
    };
    match serde_json::from_str(&text) {
        Ok(state) => state,
        Err(err) => {
            tracing::warn!(path = %path.display(), %err, "task list is not valid; using an empty one");
            State::default()
        }
    }
}

/// Replaces the file atomically with the state, created `0600`.
fn save(path: &Path, state: &mut State) -> io::Result<()> {
    state.version = VERSION;
    let temporary = path.with_extension("json.tmp");
    let _ = std::fs::remove_file(&temporary);
    let mut file = crate::platform::create_private_state_file(&temporary)?;
    file.write_all(serde_json::to_string_pretty(state)?.as_bytes())?;
    file.sync_all()?;
    drop(file);
    if let Err(err) = crate::platform::replace_file(&temporary, path) {
        let _ = std::fs::remove_file(&temporary);
        return Err(err);
    }
    Ok(())
}

/// A repo-relative path spelled from `root`: `/`-separated, without `.` or
/// empty components. `..` is refused, and so is an absolute path that lies
/// outside the checkout.
pub(crate) fn normalize_path(raw: &str, scope: &Scope) -> Result<String, TaskError> {
    #[cfg(windows)]
    let raw = raw.replace('\\', "/");
    #[cfg(not(windows))]
    let raw = raw.to_owned();
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(TaskError::new(
            "reservation_invalid_path",
            "a reservation path must not be empty",
        ));
    }
    if raw.chars().any(char::is_control) {
        return Err(TaskError::new(
            "reservation_invalid_path",
            format!("reservation path {raw:?} contains control characters"),
        ));
    }
    let outside = || {
        TaskError::new(
            "path_outside_repo",
            format!(
                "{raw:?} is outside the repository {}; name the path from its root",
                scope.root.display()
            ),
        )
    };
    let relative = if Path::new(raw).is_absolute() {
        let path = Path::new(raw);
        path.strip_prefix(&scope.root)
            .or_else(|_| path.strip_prefix(&scope.canonical_root))
            .map_err(|_| outside())?
            .to_string_lossy()
            .into_owned()
    } else {
        raw.to_owned()
    };
    let mut parts: Vec<&str> = Vec::new();
    for part in relative.split('/') {
        match part {
            "" | "." => {}
            ".." => return Err(outside()),
            part => parts.push(part),
        }
    }
    if parts.is_empty() {
        return Err(TaskError::new(
            "reservation_invalid_path",
            format!("{raw:?} names the repository root itself; name a file or directory inside it"),
        ));
    }
    Ok(parts.join("/"))
}

/// Whether `a` equals `b`, lies under it, or lies above it.
fn overlaps(a: &str, b: &str) -> bool {
    a == b || under(a, b) || under(b, a)
}

fn under(path: &str, directory: &str) -> bool {
    path.strip_prefix(directory)
        .is_some_and(|rest| rest.starts_with('/'))
}

fn expiry(since: u64, ttl_ms: u64) -> Option<u64> {
    (ttl_ms > 0).then(|| since.saturating_add(ttl_ms))
}

/// Free text as kept: redacted, and `None` when blank.
fn redacted(text: Option<&str>) -> Option<String> {
    let text = redact(text?.trim());
    (!text.is_empty()).then_some(text)
}

fn task_not_found(task_id: &str) -> TaskError {
    TaskError::new(
        "task_not_found",
        format!("no task {task_id} in this repository's list"),
    )
}

fn already_claimed(task_id: &str, task: &TaskRecord) -> TaskError {
    let holder = task
        .claimed_by
        .as_ref()
        .map(TaskHolder::name)
        .unwrap_or_default();
    TaskError::new(
        "task_already_claimed",
        format!("task {task_id} is already claimed by {holder}; nothing changed"),
    )
    .with("claimed_by", task.claimed_by.clone().unwrap_or_default())
}

/// A pane caller may finish or give back only what it holds; the human
/// outside any pane may act on any task.
fn check_holder(task: &TaskRecord, holder: &TaskHolder) -> Result<(), TaskError> {
    if holder.pane_id.is_none()
        || task
            .claimed_by
            .as_ref()
            .is_some_and(|claimed| claimed.matches(holder))
    {
        return Ok(());
    }
    let claimed_by = task.claimed_by.clone().unwrap_or_default();
    Err(TaskError::new(
        "task_claimed_by_other",
        format!(
            "task {} is claimed by {}; only that holder or the human may change it",
            task.id,
            claimed_by.name()
        ),
    )
    .with("claimed_by", claimed_by))
}

fn state_task<'a>(state: &'a mut State, task_id: &str) -> Result<&'a mut TaskRecord, TaskError> {
    state
        .task_mut(task_id)
        .ok_or_else(|| task_not_found(task_id))
}

impl From<TaskStatus> for TaskStatusFilter {
    fn from(status: TaskStatus) -> Self {
        match status {
            TaskStatus::Open => TaskStatusFilter::Open,
            TaskStatus::Claimed => TaskStatusFilter::Claimed,
            TaskStatus::Done => TaskStatusFilter::Done,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scope(name: &str) -> Scope {
        let root = PathBuf::from(name);
        Scope {
            key: name.into(),
            canonical_root: root.clone(),
            root,
        }
    }

    fn holder(agent: &str, pane: Option<&str>) -> TaskHolder {
        TaskHolder::of(Some(agent), pane)
    }

    fn temp_store(name: &str) -> (TaskStore, PathBuf) {
        let dir = std::env::temp_dir().join(format!("orbix-tasks-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let store = TaskStore::open(dir.clone(), "default", 3_600_000);
        store.pin_clock(1_000_000);
        (store, dir)
    }

    fn error<T: std::fmt::Debug>(result: Result<T, TaskError>) -> TaskError {
        result.expect_err("expected a refusal")
    }

    #[test]
    fn task_ids_are_short_stable_strings_and_lists_order_by_priority() {
        let (store, dir) = temp_store("ids");
        let scope = scope("/repo/.git");
        let first = store
            .add(&scope, "  Fix login  ", Some("password: hunter2"), 0)
            .unwrap();
        let second = store.add(&scope, "Add tests", None, 2).unwrap();
        let third = store.add(&scope, "Ship it", None, 2).unwrap();
        assert_eq!(
            (first.id.as_str(), second.id.as_str(), third.id.as_str()),
            ("t1", "t2", "t3")
        );
        assert_eq!(first.title, "Fix login");
        assert_eq!(first.notes.as_deref(), Some("[redacted]"));
        assert_eq!(first.status, TaskStatus::Open);
        assert_eq!(first.created_at, 1_000_000);
        // A new store on the same directory continues the ids.
        let reopened = TaskStore::open(dir.clone(), "default", 0);
        assert_eq!(reopened.add(&scope, "Later", None, 0).unwrap().id, "t4");
        let listed = store.list(&scope, TaskStatusFilter::Open).unwrap();
        assert_eq!(
            listed
                .iter()
                .map(|task| task.id.as_str())
                .collect::<Vec<_>>(),
            ["t2", "t3", "t1", "t4"],
            "highest priority first, oldest first within a priority"
        );
        assert_eq!(
            error(store.add(&scope, "   ", None, 0)).code,
            "invalid_task_title"
        );
        assert_eq!(
            error(store.add(&scope, &"x".repeat(MAX_TITLE_CHARS + 1), None, 0)).code,
            "invalid_task_title"
        );
        let file = dir.join(file_name("/repo/.git"));
        assert_eq!(
            file.file_name().unwrap().to_string_lossy(),
            "repo-.git-6b4ca2db35cf.json"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn the_first_claimant_wins_and_nothing_changes_for_the_second() {
        let (store, dir) = temp_store("claim");
        let scope = scope("/repo/.git");
        store.add(&scope, "Fix login", None, 0).unwrap();
        let a = holder("worker-a", Some("w1:p2"));
        let b = holder("worker-b", Some("w1:p3"));
        let claimed = store.claim(&scope, "t1", &a).unwrap();
        assert_eq!(claimed.status, TaskStatus::Claimed);
        assert_eq!(claimed.claimed_by, Some(a.clone()));
        assert_eq!(claimed.claimed_at, Some(1_000_000));
        // The holder claiming again changes nothing; another holder is refused.
        store.pin_clock(2_000_000);
        assert_eq!(store.claim(&scope, "t1", &a).unwrap(), claimed);
        let refused = error(store.claim(&scope, "t1", &b));
        assert_eq!(refused.code, "task_already_claimed");
        assert!(refused.message.contains("worker-a"));
        assert_eq!(
            refused.details.get("claimed_by"),
            Some(&serde_json::to_value(a.clone()).unwrap())
        );
        assert_eq!(
            store.list(&scope, TaskStatusFilter::Claimed).unwrap(),
            std::slice::from_ref(&claimed),
            "the record is untouched"
        );
        assert_eq!(error(store.claim(&scope, "t9", &b)).code, "task_not_found");
        // A pane's agent may be renamed; the pane is still the holder.
        assert!(store
            .claim(&scope, "t1", &holder("renamed", Some("w1:p2")))
            .is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn done_and_release_follow_the_holder_and_the_human_outside_a_pane() {
        let (store, dir) = temp_store("done");
        let scope = scope("/repo/.git");
        store.add(&scope, "Fix login", None, 0).unwrap();
        store.add(&scope, "Add tests", None, 0).unwrap();
        let worker = holder("worker", Some("w1:p2"));
        let other = holder("other", Some("w1:p3"));
        let human = TaskHolder::default();
        assert_eq!(
            error(store.done(&scope, "t1", &worker, None)).code,
            "task_not_claimed"
        );
        assert_eq!(
            store.release_task(&scope, "t1", &worker,).unwrap().status,
            TaskStatus::Open,
            "releasing an open task changes nothing"
        );
        store.claim(&scope, "t1", &worker).unwrap();
        let refused = error(store.done(&scope, "t1", &other, Some("nope")));
        assert_eq!(refused.code, "task_claimed_by_other");
        assert_eq!(
            error(store.release_task(&scope, "t1", &other)).code,
            "task_claimed_by_other"
        );
        store.pin_clock(3_000_000);
        let done = store
            .done(&scope, "t1", &worker, Some("Fixed it; token=abc123"))
            .unwrap();
        assert_eq!(done.status, TaskStatus::Done);
        assert_eq!(done.done_at, Some(3_000_000));
        assert_eq!(done.summary.as_deref(), Some("Fixed it; [redacted]"));
        assert_eq!(
            store.done(&scope, "t1", &worker, Some("ignored")).unwrap(),
            done,
            "done is idempotent"
        );
        assert_eq!(
            error(store.claim(&scope, "t1", &other)).code,
            "task_already_done"
        );
        assert_eq!(
            error(store.release_task(&scope, "t1", &human)).code,
            "task_already_done"
        );
        // The human outside any pane finishes and releases anyone's task.
        store.claim(&scope, "t2", &other).unwrap();
        let released = store.release_task(&scope, "t2", &human).unwrap();
        assert_eq!(
            (released.status, released.claimed_by, released.claimed_at),
            (TaskStatus::Open, None, None)
        );
        let all = store.list(&scope, TaskStatusFilter::All).unwrap();
        assert!(all
            .iter()
            .all(|task| task.id != "t2" || task.claimed_by.is_none()));
        assert_eq!(
            all.iter().find(|task| task.id == "t1").unwrap().claimed_by,
            Some(worker),
            "a finished task keeps the holder that finished it"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reservations_conflict_on_equal_under_and_over_paths_but_not_with_the_holder() {
        let (store, dir) = temp_store("reserve");
        let scope = scope("/repo");
        let a = holder("worker-a", Some("w1:p2"));
        let b = holder("worker-b", Some("w1:p3"));
        let paths = |raw: &[&str]| {
            raw.iter()
                .map(|p| normalize_path(p, &scope).unwrap())
                .collect::<Vec<_>>()
        };
        let placed = store
            .reserve(
                &scope,
                &a,
                Some("term_2"),
                &paths(&["src/app.rs", "docs/"]),
                None,
                60_000,
            )
            .unwrap();
        assert_eq!(
            placed.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            ["src/app.rs", "docs"]
        );
        assert_eq!(placed[0].holder, "worker-a");
        assert_eq!(placed[0].expires_at, Some(1_060_000));
        assert_eq!(placed[1].since, 1_000_000);
        // Equal, under, and over all conflict, both ways between directory and file.
        for raw in ["src/app.rs", "./src/app.rs", "src", "src/", "docs/guide.md"] {
            let refused =
                error(store.reserve(&scope, &b, Some("term_3"), &paths(&[raw]), None, 60_000));
            assert_eq!(refused.code, "reservation_conflict", "{raw}");
            let conflicts = refused.details["conflicts"].as_array().unwrap();
            assert_eq!(conflicts.len(), 1, "{raw}");
            assert_eq!(conflicts[0]["holder"], "worker-a");
            assert_eq!(conflicts[0]["pane_id"], "w1:p2");
            assert_eq!(conflicts[0]["since"], 1_000_000);
        }
        // A sibling that merely shares a prefix does not.
        assert!(store
            .reserve(
                &scope,
                &b,
                Some("term_3"),
                &paths(&["src/app.rs.bak"]),
                None,
                60_000
            )
            .is_ok());
        // The holder overlaps itself and renews.
        store.pin_clock(1_030_000);
        let renewed = store
            .reserve(
                &scope,
                &a,
                Some("term_2"),
                &paths(&["src/app.rs", "docs/intro.md"]),
                Some("t1"),
                60_000,
            )
            .unwrap_err();
        assert_eq!(
            renewed.code, "task_not_found",
            "a task must exist to be linked"
        );
        store.add(&scope, "Use docs", None, 0).unwrap();
        let renewed = store
            .reserve(
                &scope,
                &a,
                Some("term_2"),
                &paths(&["src/app.rs", "docs/intro.md"]),
                Some("t1"),
                60_000,
            )
            .unwrap();
        assert_eq!(renewed[0].since, 1_000_000, "the original since is kept");
        assert_eq!(renewed[0].expires_at, Some(1_090_000), "renewed from now");
        assert_eq!(renewed[0].task.as_deref(), Some("t1"));
        assert_eq!(renewed[1].since, 1_030_000);
        assert_eq!(store.reservations(&scope).unwrap().len(), 4);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_conflicting_call_reserves_nothing() {
        let (store, dir) = temp_store("all-or-nothing");
        let scope = scope("/repo");
        let a = holder("a", Some("w1:p2"));
        let b = holder("b", Some("w1:p3"));
        let paths = |raw: &[&str]| {
            raw.iter()
                .map(|p| normalize_path(p, &scope).unwrap())
                .collect::<Vec<_>>()
        };
        store
            .reserve(&scope, &a, None, &paths(&["src/"]), None, 0)
            .unwrap();
        let refused = error(store.reserve(
            &scope,
            &b,
            None,
            &paths(&["LICENSE", "src/api.rs", "README.md"]),
            None,
            0,
        ));
        assert_eq!(refused.code, "reservation_conflict");
        assert!(refused.message.contains("LICENSE, src/api.rs, README.md"));
        assert_eq!(
            store
                .reservations(&scope)
                .unwrap()
                .iter()
                .map(|r| r.path.as_str())
                .collect::<Vec<_>>(),
            ["src"],
            "the free paths of a conflicting call are not reserved"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reservations_expire_at_their_ttl_and_release_by_path_all_and_terminal() {
        let (store, dir) = temp_store("expiry");
        let scope = scope("/repo");
        let a = holder("a", Some("w1:p2"));
        let b = holder("b", Some("w1:p3"));
        let paths = |raw: &[&str]| {
            raw.iter()
                .map(|p| normalize_path(p, &scope).unwrap())
                .collect::<Vec<_>>()
        };
        store
            .reserve(&scope, &a, Some("term_2"), &paths(&["short"]), None, 1_000)
            .unwrap();
        store
            .reserve(&scope, &a, Some("term_2"), &paths(&["forever"]), None, 0)
            .unwrap();
        assert_eq!(store.reservations(&scope).unwrap().len(), 2);
        store.pin_clock(2_001_000);
        assert!(
            store
                .reserve(&scope, &b, Some("term_3"), &paths(&["short"]), None, 0)
                .is_ok(),
            "an expired reservation no longer conflicts"
        );
        assert_eq!(
            store
                .reservations(&scope)
                .unwrap()
                .iter()
                .map(|r| r.path.as_str())
                .collect::<Vec<_>>(),
            ["forever", "short"],
            "the expired one is dropped and the new one kept"
        );
        let released = store
            .release_reservations(&scope, &a, Some(&paths(&["short", "forever"])))
            .unwrap();
        assert_eq!(
            released.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),
            ["forever"],
            "only the holder's paths are released"
        );
        store
            .reserve(&scope, &b, Some("term_3"), &paths(&["b1", "b2"]), None, 0)
            .unwrap();
        store.release_terminal("term_3");
        assert!(
            store.reservations(&scope).unwrap().is_empty(),
            "a closed pane or released agent ends its reservations"
        );
        assert_eq!(
            store.release_reservations(&scope, &a, None).unwrap().len(),
            0
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn reservations_follow_panes_across_a_restart() {
        let (store, dir) = temp_store("restart");
        let scope = scope("/repo");
        let a = holder("a", Some("w1:p2"));
        let human = TaskHolder::default();
        let paths = |raw: &[&str]| {
            raw.iter()
                .map(|p| normalize_path(p, &scope).unwrap())
                .collect::<Vec<_>>()
        };
        store
            .reserve(&scope, &a, Some("term_old"), &paths(&["src/"]), None, 0)
            .unwrap();
        store
            .reserve(&scope, &human, None, &paths(&["docs/"]), None, 0)
            .unwrap();
        // Another server's reservation with the same pane id stays untouched.
        let other = StoredReservation {
            reservation: Reservation {
                path: "lib/".into(),
                holder: "w1:p9".into(),
                agent: None,
                pane_id: Some("w1:p9".into()),
                task: None,
                since: 0,
                expires_at: None,
            },
            terminal_id: Some("term_9".into()),
            session: "socket-abc".into(),
        };
        let path = dir.join(file_name("/repo"));
        with_lock_file(&path, |state| {
            *state = load(&path);
            state.reservations.push(other);
            save(&path, state)?;
            Ok(())
        })
        .unwrap();
        store.retain_live_panes(|pane_id| (pane_id == "w1:p2").then(|| "term_new".to_owned()));
        let kept = store.reservations(&scope).unwrap();
        assert_eq!(kept.iter().map(|r| r.path.as_str()).collect::<Vec<_>>(),             ["docs", "src", "lib/"],
            "a pane that did not come back loses its reservation; the human's and another server's stay");
        store.release_terminal("term_new");
        assert_eq!(
            store
                .reservations(&scope)
                .unwrap()
                .iter()
                .map(|r| r.path.as_str())
                .collect::<Vec<_>>(),
            ["docs", "lib/"],
            "the restored pane's reservation followed its new terminal"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn paths_are_normalized_and_outside_paths_are_refused() {
        let scope = scope("/repo");
        assert_eq!(
            normalize_path(" src///api/./x.rs ", &scope).unwrap(),
            "src/api/x.rs"
        );
        assert_eq!(
            normalize_path("/repo/src/x.rs", &scope).unwrap(),
            "src/x.rs"
        );
        assert_eq!(
            normalize_path("../other/x.rs", &scope).unwrap_err().code,
            "path_outside_repo"
        );
        assert_eq!(
            normalize_path("src/../lib/x.rs", &scope).unwrap_err().code,
            "path_outside_repo"
        );
        assert_eq!(
            normalize_path("/etc/passwd", &scope).unwrap_err().code,
            "path_outside_repo"
        );
        assert_eq!(
            normalize_path("", &scope).unwrap_err().code,
            "reservation_invalid_path"
        );
        assert_eq!(
            normalize_path(".", &scope).unwrap_err().code,
            "reservation_invalid_path"
        );
        assert_eq!(
            normalize_path("a\nb", &scope).unwrap_err().code,
            "reservation_invalid_path"
        );
        let long = "/elsewhere/".to_owned() + &"x".repeat(300);
        let scope = Scope {
            key: long.clone(),
            root: PathBuf::from(&long),
            canonical_root: PathBuf::from(&long),
        };
        assert_eq!(
            normalize_path(&format!("{long}/f.rs"), &scope).unwrap(),
            "f.rs"
        );
        assert!(file_name(&long).len() < 80, "{}", file_name(&long));
        assert_eq!(file_name("///"), "scope-732c4e971163.json");
        assert_eq!(file_name("/repo/.git"), file_name("/repo/.git"));
        assert_ne!(file_name("/repo/.git"), file_name("/repo/-git"));
    }

    #[test]
    fn the_file_is_private_and_a_damaged_one_reads_as_empty() {
        let (store, dir) = temp_store("file");
        let scope = scope("/repo/.git");
        store.add(&scope, "Fix login", None, 0).unwrap();
        let path = dir.join(file_name("/repo/.git"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let text = std::fs::read_to_string(&path).unwrap();
        let value: serde_json::Value = serde_json::from_str(&text).unwrap();
        assert_eq!(value["version"], VERSION);
        assert_eq!(value["tasks"][0]["id"], "t1");
        std::fs::write(&path, "{not json").unwrap();
        assert!(store
            .list(&scope, TaskStatusFilter::All)
            .unwrap()
            .is_empty());
        assert_eq!(
            store.add(&scope, "Again", None, 0).unwrap().id,
            "t1",
            "a damaged list starts over"
        );
        assert!(
            dir.join(lock_path(&path).file_name().unwrap()).exists(),
            "the lock file lives beside the list"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_detached_store_keeps_nothing_and_answers_from_an_empty_list() {
        let store = TaskStore::detached();
        let scope = scope("/repo");
        let task = store.add(&scope, "Fix login", None, 0).unwrap();
        assert_eq!(task.id, "t1");
        assert!(store
            .list(&scope, TaskStatusFilter::All)
            .unwrap()
            .is_empty());
        assert!(store.reservations(&scope).unwrap().is_empty());
        store.release_terminal("term_1");
        store.retain_live_panes(|_| None);
        assert_eq!(store.default_ttl_ms(), 0);
        store.set_default_ttl_ms(5);
        assert_eq!(store.default_ttl_ms(), 5);
    }

    #[test]
    fn overlap_is_component_wise() {
        assert!(overlaps("src", "src"));
        assert!(overlaps("src/a.rs", "src"));
        assert!(overlaps("src", "src/a.rs"));
        assert!(!overlaps("src/app.rs", "src/app.rs.bak"));
        assert!(!overlaps("srcx", "src"));
        assert_eq!(expiry(10, 0), None);
        assert_eq!(expiry(10, 5), Some(15));
        assert_eq!(expiry(u64::MAX, 1), Some(u64::MAX));
        assert_eq!(redacted(Some("  ")), None);
        assert_eq!(redacted(None), None);
        assert_eq!(
            redacted(Some("see token=abc")),
            Some("see [redacted]".into())
        );
    }
}
