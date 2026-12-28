//! Server-wide security state shared by the api socket layer and the app: the
//! audit journal, the cost ledger, the per-pane grant registry, and the scoped
//! api tokens. One `Security` value is created when the headless server starts
//! and cloned into every api connection; the app holds the same value so panes
//! it creates can inherit grants. A `detached()` value keeps everything in
//! memory and writes nothing, which is what the TUI's own `App` and unit
//! tests get.

pub(crate) mod audit;
pub(crate) mod caller;
pub(crate) mod classify;
pub(crate) mod grants;
pub(crate) mod tokens;

#[cfg(unix)]
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn system_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

/// Unix milliseconds, from the system clock or pinned to a fixed value so
/// expiry can be tested without sleeping.
#[derive(Clone, Default)]
pub(crate) struct Clock(Arc<AtomicU64>);

impl Clock {
    /// The system clock.
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// A clock that always reads `now_ms` until [`Clock::set`] moves it.
    #[cfg(test)]
    pub(crate) fn pinned(now_ms: u64) -> Self {
        Self(Arc::new(AtomicU64::new(now_ms)))
    }

    pub(crate) fn now_ms(&self) -> u64 {
        match self.0.load(Ordering::Relaxed) {
            0 => system_unix_ms(),
            pinned => pinned,
        }
    }

    #[cfg(test)]
    pub(crate) fn set(&self, now_ms: u64) {
        self.0.store(now_ms.max(1), Ordering::Relaxed);
    }
}

#[derive(Clone)]
pub struct Security {
    audit: audit::AuditJournal,
    ledger: crate::ledger::Ledger,
    registry: grants::GrantRegistry,
    tokens: tokens::TokenStore,
    trust: crate::isolation::trust::TrustStore,
}

impl Security {
    /// In memory only: the journal is disabled and every pane is unrestricted.
    /// The TUI's own `App` and unit tests get this.
    pub(crate) fn detached() -> Self {
        Self {
            audit: audit::AuditJournal::disabled(),
            ledger: crate::ledger::Ledger::disabled(),
            registry: grants::GrantRegistry::default(),
            tokens: tokens::TokenStore::disabled(),
            trust: crate::isolation::trust::TrustStore::disabled(),
        }
    }

    /// Opens the stores under `state_dir`, creating the directory (`0700`) on
    /// demand. Nothing here fails the server: an unusable journal or token file
    /// is logged when it is first touched, and the api keeps serving.
    pub(crate) fn open(state_dir: PathBuf) -> Self {
        Self {
            audit: audit::AuditJournal::open(state_dir.join(audit::JOURNAL_FILE_NAME)),
            ledger: crate::ledger::Ledger::open(state_dir.join(crate::ledger::LEDGER_FILE_NAME)),
            registry: grants::GrantRegistry::default(),
            tokens: tokens::TokenStore::open(state_dir.join("tokens.json"), Clock::new()),
            trust: crate::isolation::trust::TrustStore::open(
                state_dir.join(crate::isolation::trust::TRUST_FILE_NAME),
            ),
        }
    }

    pub(crate) fn audit(&self) -> &audit::AuditJournal {
        &self.audit
    }

    pub(crate) fn ledger(&self) -> &crate::ledger::Ledger {
        &self.ledger
    }

    /// Writes a cost report to the ledger and charges the budgets it belongs
    /// to; every budget the entry pushes past its limit is journaled here and
    /// returned, still to be stopped by the caller.
    pub(crate) fn record_cost(
        &self,
        draft: crate::ledger::Draft,
    ) -> Option<crate::ledger::budget::Recorded> {
        crate::ledger::budget::record(&self.ledger, &self.audit, draft)
    }

    /// A structured driver's cost report for `pane_id`, the session's running
    /// total: the `driver` ledger source records the delta over the previous
    /// report. Charges budgets like any other entry.
    pub(crate) fn record_driver_cost(
        &self,
        pane_id: &str,
        report: &crate::ledger::Report,
        task: Option<String>,
    ) -> Option<crate::ledger::budget::Recorded> {
        let draft =
            self.ledger
                .report_draft(crate::ledger::Source::Driver, pane_id, report, task, None)?;
        self.record_cost(draft)
    }

    pub(crate) fn registry(&self) -> &grants::GrantRegistry {
        &self.registry
    }

    pub(crate) fn tokens(&self) -> &tokens::TokenStore {
        &self.tokens
    }

    pub(crate) fn trust(&self) -> &crate::isolation::trust::TrustStore {
        &self.trust
    }
}

/// Creates `path` and every missing parent as a directory only the user may
/// enter. On Windows the directory inherits the profile's access control.
pub(crate) fn create_private_dir(path: &Path) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;

        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true).mode(0o700).create(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::create_dir_all(path)
    }
}

/// Opens `path` for appending, creating it as a file only the user may read or
/// write when it does not exist yet.
pub(crate) fn open_private_append(path: &Path) -> std::io::Result<std::fs::File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .mode(0o600)
            .open(path)
    }
    #[cfg(not(unix))]
    {
        std::fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(path)
    }
}

/// Writes `contents` to `path` as a file only the user may read or write,
/// replacing an existing file.
pub(crate) fn write_private_file(path: &Path, contents: &[u8]) -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;

        let mut file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(path)?;
        file.write_all(contents)?;
        file.flush()
    }
    #[cfg(not(unix))]
    {
        std::fs::write(path, contents)
    }
}
