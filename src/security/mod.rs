//! Server-wide security state shared by the api socket layer and the app: the
//! audit journal, the per-pane grant registry, and the scoped api tokens. One
//! `Security` value is created when the headless server starts and cloned into
//! every api connection; the app holds the same value so panes it creates can
//! inherit grants. A `detached()` value keeps everything in memory and writes
//! nothing, which is what the TUI's own `App` and unit tests get.

pub(crate) mod audit;
pub(crate) mod classify;
pub(crate) mod grants;

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) fn system_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|since| since.as_millis().min(u128::from(u64::MAX)) as u64)
        .unwrap_or(0)
}

#[derive(Clone)]
pub struct Security {
    audit: audit::AuditJournal,
    registry: grants::GrantRegistry,
}

impl Security {
    /// In memory only: the journal is disabled and every pane is unrestricted.
    /// The TUI's own `App` and unit tests get this.
    pub(crate) fn detached() -> Self {
        Self {
            audit: audit::AuditJournal::disabled(),
            registry: grants::GrantRegistry::default(),
        }
    }

    /// Opens the stores under `state_dir`, creating the directory (`0700`) on
    /// demand. Nothing here fails the server: an unusable journal or token file
    /// is logged when it is first touched, and the api keeps serving.
    pub(crate) fn open(state_dir: PathBuf) -> Self {
        Self {
            audit: audit::AuditJournal::open(state_dir.join(audit::JOURNAL_FILE_NAME)),
            registry: grants::GrantRegistry::default(),
        }
    }

    pub(crate) fn audit(&self) -> &audit::AuditJournal {
        &self.audit
    }

    pub(crate) fn registry(&self) -> &grants::GrantRegistry {
        &self.registry
    }
}

/// The pane a request says it comes from, through the `caller_pane_id` or
/// `from_pane_id` parameter of the methods that carry one. The request envelope
/// carries the same identity for every method and takes precedence over this.
pub(crate) fn param_caller_pane_id(method: &crate::api::schema::Method) -> Option<&str> {
    use crate::api::schema::Method;
    match method {
        Method::AgentSpawn(params) => params.caller_pane_id.as_deref(),
        Method::AgentInbox(params) => params.caller_pane_id.as_deref(),
        Method::OrchestrateRun(params) => params.caller_pane_id.as_deref(),
        Method::PaneCurrent(params) => params.caller_pane_id.as_deref(),
        Method::AgentSend(params) => params.from_pane_id.as_deref(),
        Method::AgentBroadcast(params) => params.from_pane_id.as_deref(),
        _ => None,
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
