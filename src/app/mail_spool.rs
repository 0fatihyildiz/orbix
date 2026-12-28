//! The per-pane mail spool: where `agent send --mode hook` puts a message for
//! the recipient's own hooks to deliver. One JSON-lines file per pane under
//! `<state_dir>/mail/<session>/`, created `0600`. A hook takes the pending messages with
//! `agent.mail_take`, which moves the spool to `<pane>.taking` and answers with
//! its records; the hook acknowledges with `agent.mail_take {ack: true}` once it
//! has emitted them, and only then is the `.taking` file removed. A hook that
//! dies before acknowledging leaves the file, and its next run is handed the
//! same messages again: mail is never lost, and is handed out again only after
//! a crash. A pane's spool goes away when the pane closes or its agent is
//! released.

use std::io::Write;
use std::path::PathBuf;

use crate::api::schema::AgentMailRecord;

/// What one pane's spool holds, keyed by terminal id: the pane whose hook takes
/// it, and how many messages wait for that hook.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct SpooledMail {
    pub pane: String,
    pub count: usize,
}

/// `<pane id with : replaced by ->.jsonl`: the server alone reads and writes it;
/// hooks reach it through `agent.mail_take`. `pane_id` is public (`w1:p2`) and
/// only unique inside one server, so the spool lives under a per-session
/// directory.
pub(crate) fn spool_file(dir: &std::path::Path, pane_id: &str) -> PathBuf {
    dir.join(format!("{}.jsonl", pane_id.replace(':', "-")))
}

/// The session a spool belongs to: the name of an explicitly selected session,
/// else a digest of the socket path override, else the default session. Two
/// servers with a socket path override never share one, whatever their names.
pub(crate) fn session_dir_name(session: Option<&str>, socket_override: Option<&str>) -> String {
    match (session, socket_override) {
        (Some(name), _) => name.to_owned(),
        (None, Some(path)) => {
            // A digest every build computes alike, so the state keyed by it (a
            // spool directory, a container label) is still found after an upgrade.
            use sha2::{Digest, Sha256};
            let digest = Sha256::digest(path.as_bytes());
            let mut first = [0_u8; 8];
            first.copy_from_slice(&digest[..8]);
            format!("socket-{:016x}", u64::from_be_bytes(first))
        }
        (None, None) => "default".to_owned(),
    }
}

/// The name a build before the digest was stable gave a socket override:
/// `DefaultHasher`, which Rust may change between releases. Known only to find
/// what such a build left behind.
fn legacy_session_dir_name(socket_override: &str) -> String {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    socket_override.hash(&mut hasher);
    format!("socket-{:016x}", hasher.finish())
}

/// The running server's session name under `state_dir`: the digest of the socket
/// override, unless a spool directory from before the digest was stable is there
/// and the digest's is not, in which case that name is kept, so the mail and the
/// containers the earlier build keyed by it are still found.
pub(crate) fn session_name_under(
    state_dir: &std::path::Path,
    session: Option<&str>,
    socket_override: Option<&str>,
) -> String {
    let name = session_dir_name(session, socket_override);
    let (None, Some(path)) = (session, socket_override) else {
        return name;
    };
    let legacy = legacy_session_dir_name(path);
    if legacy == name {
        return name;
    }
    let spool = |name: &str| state_dir.join("mail").join(name);
    if spool(&legacy).is_dir() && !spool(&name).exists() {
        legacy
    } else {
        name
    }
}

/// The running server's session name: an explicitly selected session, else a
/// digest of the socket path override, else the default session. State keyed
/// by pane or terminal ids, which are only unique inside one server, carries it.
pub(crate) fn session_name() -> String {
    let session = crate::session::explicit_session_requested()
        .then(crate::session::active_name)
        .flatten();
    let socket_override = std::env::var(crate::api::SOCKET_PATH_ENV_VAR).ok();
    session_name_under(
        &crate::config::state_dir(),
        session.as_deref(),
        socket_override.as_deref(),
    )
}

/// `<state_dir>/mail/<session>` of the running server.
pub(crate) fn spool_dir() -> PathBuf {
    spool_dir_under(&crate::config::state_dir(), Some(&session_name()), None)
}

pub(crate) fn spool_dir_under(
    state_dir: &std::path::Path,
    session: Option<&str>,
    socket_override: Option<&str>,
) -> PathBuf {
    state_dir_under(state_dir, "mail", session, socket_override)
}

/// `<state_dir>/<category>/<session>`: a directory of the running server,
/// named for its session since pane ids are only unique inside one server.
pub(crate) fn state_dir_under(
    state_dir: &std::path::Path,
    category: &str,
    session: Option<&str>,
    socket_override: Option<&str>,
) -> PathBuf {
    state_dir
        .join(category)
        .join(session_dir_name(session, socket_override))
}

/// The spool a hook has taken but not acknowledged yet.
fn taking_file(dir: &std::path::Path, pane_id: &str) -> PathBuf {
    dir.join(format!("{}.taking", pane_id.replace(':', "-")))
}

fn records_of(path: &std::path::Path) -> Vec<AgentMailRecord> {
    std::fs::read_to_string(path)
        .map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        })
        .unwrap_or_default()
}

fn read(dir: &std::path::Path, pane_id: &str) -> Vec<AgentMailRecord> {
    records_of(&spool_file(dir, pane_id))
}

/// Appends one record. The record and its newline go to a file opened for
/// append, so concurrent writers never interleave partial records.
pub(crate) fn append(
    dir: &std::path::Path,
    pane_id: &str,
    record: &AgentMailRecord,
) -> std::io::Result<()> {
    crate::security::create_private_dir(dir)?;
    let path = spool_file(dir, pane_id);
    let mut file = crate::security::open_private_append(&path)?;
    // A damaged last line (a crash mid-write) must not swallow what follows.
    if let Ok(metadata) = file.metadata() {
        if metadata.len() > 0 {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            if !text.ends_with('\n') {
                file.write_all(b"\n")?;
            }
        }
    }
    serde_json::to_writer(&mut file, record)?;
    file.write_all(b"\n")?;
    file.flush()
}

/// How many messages wait for the pane's hook: in the spool, or taken by a hook
/// that has not acknowledged them yet.
pub(crate) fn pending(dir: &std::path::Path, pane_id: &str) -> usize {
    read(dir, pane_id).len() + records_of(&taking_file(dir, pane_id)).len()
}

/// How many messages sit in the spool itself, not yet taken.
#[cfg(test)]
fn spooled(dir: &std::path::Path, pane_id: &str) -> usize {
    read(dir, pane_id).len()
}

/// Hands out every message waiting for the pane: those an earlier hook took but
/// never acknowledged, oldest first, then the spool, which moves to the
/// `.taking` file in the same step. Nothing is deleted until `ack`.
pub(crate) fn take(dir: &std::path::Path, pane_id: &str) -> std::io::Result<Vec<AgentMailRecord>> {
    let path = spool_file(dir, pane_id);
    let taking = taking_file(dir, pane_id);
    let mut messages = records_of(&taking);
    match std::fs::read(&path) {
        Ok(spooled) if !spooled.is_empty() => {
            let mut file = crate::security::open_private_append(&taking)?;
            if !spooled.starts_with(b"\n") && file.metadata().is_ok_and(|m| m.len() > 0) {
                // Keep records on separate lines whichever file ends torn.
                file.write_all(b"\n")?;
            }
            file.write_all(&spooled)?;
            file.flush()?;
            messages.extend(records_of(&path));
            std::fs::write(&path, "")?;
        }
        _ => {}
    }
    Ok(messages)
}

/// The hook acknowledged what it was handed: the taken messages are gone.
pub(crate) fn ack(dir: &std::path::Path, pane_id: &str) -> std::io::Result<()> {
    match std::fs::remove_file(taking_file(dir, pane_id)) {
        Err(err) if err.kind() != std::io::ErrorKind::NotFound => Err(err),
        _ => Ok(()),
    }
}

/// The pane is gone or its agent was released: its mail goes with it.
pub(crate) fn discard(dir: &std::path::Path, pane_id: &str) {
    for path in [spool_file(dir, pane_id), taking_file(dir, pane_id)] {
        match std::fs::remove_file(&path) {
            Err(err) if err.kind() != std::io::ErrorKind::NotFound => {
                tracing::warn!(path = %path.display(), error = %err, "could not remove a mail spool");
            }
            _ => {}
        }
    }
}

/// Every pane id with a spool file or an unacknowledged take under `dir`.
pub(crate) fn spooled_panes(dir: &std::path::Path) -> Vec<String> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let stem = name
                .strip_suffix(".jsonl")
                .or_else(|| name.strip_suffix(".taking"))?;
            Some(stem.replace('-', ":"))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn record(id: &str) -> AgentMailRecord {
        AgentMailRecord {
            id: id.into(),
            ts: 1,
            sender: "lead".into(),
            sender_kind: crate::api::schema::AgentSenderKind::Agent,
            text: "body".into(),
            fenced_text: "fenced".into(),
            mode: "hook".into(),
        }
    }

    fn temp_dir(tag: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        std::env::temp_dir().join(format!(
            "orbix-mail-spool-{tag}-{}-{nanos}",
            std::process::id()
        ))
    }

    /// The digest is the same in every build, so what a previous build keyed by
    /// it is found after an upgrade.
    #[test]
    fn a_socket_override_digests_to_the_same_name_in_every_build() {
        assert_eq!(
            session_dir_name(None, Some("/run/a/orbix.sock")),
            "socket-b7351421c88f0b3f"
        );
        assert_eq!(
            session_dir_name(None, Some("/run/b/orbix.sock")),
            "socket-c7447ba96a2d8922"
        );
        assert_eq!(
            session_dir_name(Some("work"), Some("/run/a/orbix.sock")),
            "work"
        );
        assert_eq!(session_dir_name(None, None), "default");
    }

    /// A spool directory an earlier build keyed by its own digest keeps its name
    /// until it is gone, so nothing it holds is orphaned by the new digest.
    #[test]
    fn a_spool_from_before_the_digest_was_stable_keeps_its_name() {
        let state = std::env::temp_dir().join(format!(
            "orbix-session-name-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_nanos())
                .unwrap_or(0)
        ));
        let path = "/run/a/orbix.sock";
        let stable = session_dir_name(None, Some(path));
        let legacy = legacy_session_dir_name(path);
        assert_ne!(stable, legacy);
        // Nothing left behind: the stable name.
        assert_eq!(session_name_under(&state, None, Some(path)), stable);
        std::fs::create_dir_all(state.join("mail").join(&legacy)).unwrap();
        // Only the earlier build's directory: its name is kept.
        assert_eq!(session_name_under(&state, None, Some(path)), legacy);
        // Both: the stable one is the server's own.
        std::fs::create_dir_all(state.join("mail").join(&stable)).unwrap();
        assert_eq!(session_name_under(&state, None, Some(path)), stable);
        std::fs::remove_dir_all(&state).unwrap();
        // A named session never digests, so nothing to keep.
        assert_eq!(session_name_under(&state, Some("work"), Some(path)), "work");
    }

    #[test]
    fn every_session_keeps_its_own_spool_directory() {
        let state = std::path::Path::new("/state");
        let a = spool_dir_under(state, None, Some("/run/a/orbix.sock"));
        let b = spool_dir_under(state, None, Some("/run/b/orbix.sock"));
        assert_ne!(
            a, b,
            "two servers with a state home in common never share a spool"
        );
        assert_eq!(a, spool_dir_under(state, None, Some("/run/a/orbix.sock")));
        assert_eq!(a.parent(), Some(state.join("mail").as_path()));
        let named = spool_dir_under(state, Some("work"), Some("/run/a/orbix.sock"));
        assert_eq!(
            named,
            state.join("mail").join("work"),
            "a session is named, not digested"
        );
        assert_eq!(
            spool_dir_under(state, None, None),
            state.join("mail").join("default")
        );
    }

    #[test]
    fn records_append_private_and_take_hands_them_out_until_acked() {
        let dir = temp_dir("take");
        assert_eq!(pending(&dir, "w1:p2"), 0);
        assert!(take(&dir, "w1:p2").unwrap().is_empty());
        append(&dir, "w1:p2", &record("a")).unwrap();
        append(&dir, "w1:p2", &record("b")).unwrap();
        append(&dir, "w1:p3", &record("c")).unwrap();
        assert_eq!(spooled(&dir, "w1:p2"), 2);
        assert_eq!(pending(&dir, "w1:p2"), 2);
        let path = spool_file(&dir, "w1:p2");
        assert!(path.ends_with("w1-p2.jsonl"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let taken = take(&dir, "w1:p2").unwrap();
        assert_eq!(
            taken.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"]
        );
        assert_eq!(spooled(&dir, "w1:p2"), 0, "the spool moved aside");
        assert_eq!(
            pending(&dir, "w1:p2"),
            2,
            "mail taken but not acknowledged still waits"
        );
        assert_eq!(pending(&dir, "w1:p3"), 1, "other panes keep their mail");
        // A hook that dies before acknowledging leaves the mail for its next run.
        let again = take(&dir, "w1:p2").unwrap();
        assert_eq!(
            again.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["a", "b"],
            "an unacknowledged take is handed out again"
        );
        append(&dir, "w1:p2", &record("d")).unwrap();
        let merged = take(&dir, "w1:p2").unwrap();
        assert_eq!(
            merged.iter().map(|m| m.id.as_str()).collect::<Vec<_>>(),
            ["a", "b", "d"],
            "new mail joins the unacknowledged mail, oldest first"
        );
        ack(&dir, "w1:p2").unwrap();
        assert!(
            take(&dir, "w1:p2").unwrap().is_empty(),
            "acked mail is gone"
        );
        assert_eq!(pending(&dir, "w1:p2"), 0);
        ack(&dir, "w1:p2").unwrap();
        assert_eq!(pending(&dir, "w1:p3"), 1, "an ack touches one pane only");

        // A torn last line is repaired before the next record.
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"id\":")
            .unwrap();
        append(&dir, "w1:p2", &record("f")).unwrap();
        assert_eq!(spooled(&dir, "w1:p2"), 1);
        assert_eq!(take(&dir, "w1:p2").unwrap()[0].id, "f");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn discard_removes_the_spool_and_the_unacknowledged_take() {
        let dir = temp_dir("discard");
        append(&dir, "w1:p2", &record("a")).unwrap();
        assert_eq!(take(&dir, "w1:p2").unwrap().len(), 1);
        assert_eq!(pending(&dir, "w1:p2"), 1, "a take alone delivers nothing");
        append(&dir, "w1:p2", &record("b")).unwrap();
        append(&dir, "w1:p3", &record("c")).unwrap();
        assert_eq!(
            spooled_panes(&dir)
                .into_iter()
                .collect::<std::collections::BTreeSet<_>>(),
            ["w1:p2".to_owned(), "w1:p3".to_owned()].into()
        );
        discard(&dir, "w1:p2");
        discard(&dir, "w9:p9");
        assert!(take(&dir, "w1:p2").unwrap().is_empty());
        assert_eq!(spooled_panes(&dir), ["w1:p3"]);
        assert_eq!(pending(&dir, "w1:p3"), 1);
        assert_eq!(pending(&dir, "w1:p2"), 0);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
