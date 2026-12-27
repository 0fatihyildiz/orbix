//! The per-pane mail spool: where `agent send --mode hook` puts a message for
//! the recipient's own hooks to deliver. One JSON-lines file per pane under
//! `<state_dir>/mail/`, created `0600`; a hook takes the pending messages and
//! the file is emptied only after they were read out (write-ahead), so a hook
//! that dies mid-way leaves the message for its next run.

use std::io::Write;
use std::path::PathBuf;

use crate::api::schema::AgentMailRecord;

/// `<pane id with : replaced by ->.jsonl`: the hooks compute the same name.
pub(crate) fn spool_file(dir: &std::path::Path, pane_id: &str) -> PathBuf {
    dir.join(format!("{}.jsonl", pane_id.replace(':', "-")))
}

fn read(dir: &std::path::Path, pane_id: &str) -> Vec<AgentMailRecord> {
    std::fs::read_to_string(spool_file(dir, pane_id))
        .map(|text| {
            text.lines()
                .filter_map(|line| serde_json::from_str(line).ok())
                .collect()
        })
        .unwrap_or_default()
}

/// Appends one record. The line is one `write` on a file opened for append, so
/// concurrent writers never interleave partial records.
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

/// How many messages wait in the pane's spool.
#[cfg(test)]
pub(crate) fn pending(dir: &std::path::Path, pane_id: &str) -> usize {
    read(dir, pane_id).len()
}

/// Takes every pending message: the spool is emptied first, then the messages
/// are returned to be emitted.
pub(crate) fn take(dir: &std::path::Path, pane_id: &str) -> std::io::Result<Vec<AgentMailRecord>> {
    let path = spool_file(dir, pane_id);
    let messages = read(dir, pane_id);
    if messages.is_empty() {
        return Ok(messages);
    }
    std::fs::write(&path, "")?;
    Ok(messages)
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

    #[test]
    fn records_append_private_and_take_empties_the_spool() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir =
            std::env::temp_dir().join(format!("orbix-mail-spool-{}-{nanos}", std::process::id()));
        assert_eq!(pending(&dir, "w1:p2"), 0);
        assert!(take(&dir, "w1:p2").unwrap().is_empty());
        append(&dir, "w1:p2", &record("a")).unwrap();
        append(&dir, "w1:p2", &record("b")).unwrap();
        append(&dir, "w1:p3", &record("c")).unwrap();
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
        assert_eq!(pending(&dir, "w1:p2"), 0);
        assert_eq!(pending(&dir, "w1:p3"), 1, "other panes keep their mail");
        // A torn last line is repaired before the next record.
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"{\"id\":")
            .unwrap();
        append(&dir, "w1:p2", &record("d")).unwrap();
        assert_eq!(pending(&dir, "w1:p2"), 1);
        assert_eq!(take(&dir, "w1:p2").unwrap()[0].id, "d");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
