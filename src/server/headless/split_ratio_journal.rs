//! One journal line per split drag. The TUI sends `layout.set_split_ratio`
//! every ~33 ms while a border is dragged, and each request is an audited
//! `manage` action; one line per request would fill the journal with the
//! intermediate ratios of a single drag. The requests of one drag replace each
//! other, and the line is written once the drag has been quiet for [`QUIET`],
//! with the final ratio.

use std::time::{Duration, Instant};

use crate::api::schema::Method;
use crate::security::audit::{Actor, Outcome, PendingRecord};

/// How long after the last ratio of a drag its journal line is written.
pub(super) const QUIET: Duration = Duration::from_millis(400);

/// The border a drag moves: the client, its tab and pane if any, and the split path.
pub(super) type SplitRatioKey = (u64, Option<String>, Option<String>, Vec<bool>);

pub(super) struct SplitRatioJournal {
    key: SplitRatioKey,
    record: PendingRecord,
    outcome: Option<(Outcome, Option<String>)>,
    flush_at: Instant,
}

impl SplitRatioJournal {
    /// The border a ratio request moves, or `None` for any other method.
    pub(super) fn key(client_id: u64, method: &Method) -> Option<SplitRatioKey> {
        let Method::LayoutSetSplitRatio(params) = method else {
            return None;
        };
        Some((
            client_id,
            params.tab_id.clone(),
            params.pane_id.clone(),
            params.path.clone(),
        ))
    }

    /// Opens the line of a ratio request. An open line for another border is
    /// handed back to be written, since that drag is over; one for the same
    /// border is dropped, since this request supersedes it. `None` when the
    /// journal records nothing for the request.
    pub(super) fn open(
        previous: Option<Self>,
        key: SplitRatioKey,
        method: &Method,
        now: Instant,
        begin: impl FnOnce(&Method) -> Option<PendingRecord>,
    ) -> (Option<Self>, Option<Self>) {
        let finished = match previous {
            Some(open) if open.key != key => Some(open),
            _ => None,
        };
        let open = begin(method).map(|record| Self {
            key,
            record,
            outcome: None,
            flush_at: now + QUIET,
        });
        (open, finished)
    }

    pub(super) fn is_due(&self, now: Instant) -> bool {
        now >= self.flush_at
    }

    pub(super) fn deadline(&self) -> Instant {
        self.flush_at
    }

    /// The reply to the request: what the line records.
    pub(super) fn set_outcome(&mut self, outcome: Outcome, error: Option<String>) {
        self.outcome = Some((outcome, error));
    }

    /// Writes the line: with the reply's outcome, or as an error when no reply
    /// arrived.
    pub(super) fn write(self) {
        let (outcome, error) = self
            .outcome
            .unwrap_or((Outcome::Error, Some("no_response".to_owned())));
        self.record.finish(Actor::User, outcome, error.as_deref());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::schema::LayoutSetSplitRatioParams;
    use crate::security::audit::AuditJournal;

    fn dir(name: &str) -> std::path::PathBuf {
        let dir =
            std::env::temp_dir().join(format!("orbix-split-ratio-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn ratio(value: f32) -> Method {
        Method::LayoutSetSplitRatio(LayoutSetSplitRatioParams {
            tab_id: Some("w1:t1".into()),
            pane_id: None,
            path: vec![true],
            ratio: value,
        })
    }

    fn right_border() -> SplitRatioKey {
        (7, Some("w1:t1".into()), None, vec![true])
    }

    fn records(path: &std::path::Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap_or_default()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn one_drag_is_one_line_with_its_final_ratio() {
        let dir = dir("one-drag");
        let path = dir.join("audit.jsonl");
        let journal = AuditJournal::open(path.clone());
        let now = Instant::now();
        let (mut open, finished) =
            SplitRatioJournal::open(None, right_border(), &ratio(0.3), now, |m| journal.begin(m));
        assert!(finished.is_none());
        // The drag keeps sending; every request but the last is superseded.
        for (step, value) in [0.4, 0.5, 0.6].into_iter().enumerate() {
            let at = now + Duration::from_millis(33 * (step as u64 + 1));
            let (next, finished) =
                SplitRatioJournal::open(open, right_border(), &ratio(value), at, |m| {
                    journal.begin(m)
                });
            open = next;
            assert!(finished.is_none());
            assert!(
                !open.as_ref().unwrap().is_due(at),
                "quiet while the drag sends"
            );
        }
        assert!(records(&path).is_empty(), "nothing is written mid-drag");
        let mut open = open.unwrap();
        assert!(!open.is_due(now + Duration::from_millis(99) + QUIET - Duration::from_millis(1)));
        assert!(open.is_due(now + Duration::from_millis(99) + QUIET));
        open.set_outcome(Outcome::Ok, None);
        open.write();
        let written = records(&path);
        assert_eq!(written.len(), 1, "{written:?}");
        assert_eq!(written[0]["method"], "layout.set_split_ratio");
        assert_eq!(
            written[0]["params"]["ratio"].as_f64(),
            Some(f64::from(0.6_f32))
        );
        assert_eq!(written[0]["outcome"], "ok");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_drag_on_another_border_writes_the_open_line() {
        let dir = dir("two-borders");
        let path = dir.join("audit.jsonl");
        let journal = AuditJournal::open(path.clone());
        let now = Instant::now();
        let (open, _) =
            SplitRatioJournal::open(None, right_border(), &ratio(0.3), now, |m| journal.begin(m));
        let (second, finished) = SplitRatioJournal::open(
            open,
            (7, Some("w1:t1".into()), None, vec![false]),
            &ratio(0.7),
            now + Duration::from_millis(33),
            |m| journal.begin(m),
        );
        let mut finished = finished.expect("the first drag is over");
        assert!(second.is_some());
        finished.set_outcome(Outcome::Ok, None);
        finished.write();
        let written = records(&path);
        assert_eq!(written.len(), 1);
        assert_eq!(
            written[0]["params"]["ratio"].as_f64(),
            Some(f64::from(0.3_f32)),
            "the first drag's last ratio"
        );
        second.unwrap().write();
        assert_eq!(records(&path).len(), 2);
        assert_eq!(
            records(&path)[1]["params"]["ratio"].as_f64(),
            Some(f64::from(0.7_f32))
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_line_without_a_reply_is_an_error_and_an_unaudited_request_opens_none() {
        let dir = dir("no-reply");
        let path = dir.join("audit.jsonl");
        let journal = AuditJournal::open(path.clone());
        let now = Instant::now();
        let (open, _) =
            SplitRatioJournal::open(None, right_border(), &ratio(0.5), now, |m| journal.begin(m));
        open.unwrap().write();
        let written = records(&path);
        assert_eq!(written[0]["outcome"], "error");
        assert_eq!(written[0]["error"], "no_response");
        let (none, _) = SplitRatioJournal::open(None, right_border(), &ratio(0.5), now, |_| None);
        assert!(none.is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
