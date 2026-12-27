//! Opt-in asciinema v2 recording of a pane.
//!
//! `orbix record start` attaches a [`Recorder`] to a pane's runtime. The PTY
//! reader thread pushes raw output into a bounded queue that a writer thread
//! drains into a newline-delimited JSON `.cast` file: a header line, then
//! `[seconds, "o", text]` events. Input is recorded only when the recorder was
//! started with `--input`, as the format asks. Nothing on the pane's path can
//! fail or block: the queue never waits, and a writer that cannot keep up or
//! cannot write marks the recording failed and lets the pane run on.
//!
//! Format reference: <https://docs.asciinema.org/manual/asciicast/v2/>.

use std::fs::OpenOptions;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, Sender, SyncSender, TrySendError};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

/// Queued PTY reads before a lagging writer fails the recording instead of
/// slowing the pane.
const QUEUE_CHUNKS: usize = 8192;
/// How long a stop waits for the writer to flush and close the file.
const STOP_TIMEOUT: Duration = Duration::from_secs(2);
const LAGGING: &str = "the writer could not keep up with the pane's output";

pub(crate) const CAST_SUFFIX: &str = ".cast";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RecordingState {
    Recording,
    Stopped,
    Failed,
}

/// What `record status` and `record stop` report for one pane.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RecordingStatus {
    pub path: PathBuf,
    pub input: bool,
    /// Unix milliseconds when the recording started.
    pub started_unix_ms: u64,
    pub size_bytes: u64,
    pub state: RecordingState,
    pub error: Option<String>,
}

pub(crate) struct RecorderOptions {
    pub path: PathBuf,
    pub width: u16,
    pub height: u16,
    pub command: Option<String>,
    pub shell: String,
    pub term: String,
    pub input: bool,
}

enum Event {
    Output(Instant, Vec<u8>),
    Input(Instant, Vec<u8>),
    Resize(Instant, u16, u16),
}

struct Shared {
    path: PathBuf,
    input: bool,
    started_unix_ms: u64,
    started_at: Instant,
    size_bytes: AtomicU64,
    /// Set by the pane when the queue is full; the writer stops on it.
    lagging: AtomicBool,
    /// `None` while the recording runs; then how the writer ended or, until it
    /// does, that a stop asked it to.
    stop: Mutex<Option<Stop>>,
}

/// How a recorder's writer stands.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Stop {
    /// The stop closed the queue and the writer is still draining it.
    Draining,
    Finished,
    Failed(String),
}

/// One recording attached to one pane. Dropping it stops the recording.
pub(crate) struct Recorder {
    shared: Arc<Shared>,
    tx: Option<SyncSender<Event>>,
    done: Option<Receiver<()>>,
}

impl Recorder {
    /// Creates the cast file (`0600`, never over an existing one), writes the
    /// header, and starts the writer thread.
    pub(crate) fn start(options: RecorderOptions) -> io::Result<Self> {
        let RecorderOptions {
            path,
            width,
            height,
            command,
            shell,
            term,
            input,
        } = options;
        if let Some(parent) = path
            .parent()
            .filter(|parent| !parent.as_os_str().is_empty())
        {
            crate::security::create_private_dir(parent)?;
        }
        let file = open_new_private(&path)?;
        let started_unix_ms = crate::security::system_unix_ms();
        let mut writer = BufWriter::new(file);
        let header = header_line(&CastHeader {
            width,
            height,
            timestamp: started_unix_ms / 1000,
            command: command.as_deref(),
            shell: &shell,
            term: &term,
        })?;
        writer.write_all(header.as_bytes())?;
        writer.flush()?;
        let (tx, rx) = sync_channel(QUEUE_CHUNKS);
        let (done_tx, done_rx) = std::sync::mpsc::channel();
        let shared = Arc::new(Shared {
            path,
            input,
            started_unix_ms,
            started_at: Instant::now(),
            size_bytes: AtomicU64::new(header.len() as u64),
            lagging: AtomicBool::new(false),
            stop: Mutex::new(None),
        });
        let thread_shared = Arc::clone(&shared);
        crate::thread_spawn::spawn_named("orbix-recorder", move || {
            run_writer(writer, &rx, &thread_shared, &done_tx);
        })?;
        Ok(Self {
            shared,
            tx: Some(tx),
            done: Some(done_rx),
        })
    }

    /// Raw bytes the pane's program wrote.
    pub(crate) fn output(&self, bytes: &[u8]) {
        if !bytes.is_empty() {
            self.push(Event::Output(Instant::now(), bytes.to_vec()));
        }
    }

    /// Bytes typed into the pane; kept only when started with input recording.
    pub(crate) fn input(&self, bytes: &[u8]) {
        if self.shared.input && !bytes.is_empty() {
            self.push(Event::Input(Instant::now(), bytes.to_vec()));
        }
    }

    pub(crate) fn resize(&self, cols: u16, rows: u16) {
        self.push(Event::Resize(Instant::now(), cols, rows));
    }

    /// Whether typed input belongs in this cast.
    pub(crate) fn records_input(&self) -> bool {
        self.shared.input
    }

    pub(crate) fn status(&self) -> RecordingStatus {
        let stop = self.stop_slot();
        let (state, error) = match stop.as_ref() {
            None if self.shared.lagging.load(Ordering::Acquire) => {
                (RecordingState::Failed, Some(LAGGING.to_owned()))
            }
            None => (RecordingState::Recording, None),
            // A writer still draining completes the cast on its own; the stop
            // only stopped waiting for it.
            Some(Stop::Draining | Stop::Finished) => (RecordingState::Stopped, None),
            Some(Stop::Failed(reason)) => (RecordingState::Failed, Some(reason.clone())),
        };
        RecordingStatus {
            path: self.shared.path.clone(),
            input: self.shared.input,
            started_unix_ms: self.shared.started_unix_ms,
            size_bytes: self.shared.size_bytes.load(Ordering::Acquire),
            state,
            error,
        }
    }

    /// Ends the recording and waits for the file to be complete.
    pub(crate) fn stop(mut self) -> RecordingStatus {
        self.finish(STOP_TIMEOUT);
        self.status()
    }

    /// Closes the queue and waits up to `wait` for the writer to flush and
    /// close the file; a writer that needs longer finishes on its own thread.
    fn finish(&mut self, wait: Duration) {
        let closed = self.tx.take().is_some();
        let Some(done) = self.done.take() else {
            return;
        };
        if closed && done.recv_timeout(wait).is_err() {
            let mut slot = self.stop_slot();
            if slot.is_none() {
                *slot = Some(Stop::Draining);
            }
        }
    }

    fn stop_slot(&self) -> std::sync::MutexGuard<'_, Option<Stop>> {
        self.shared
            .stop
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
    }

    fn push(&self, event: Event) {
        let Some(tx) = &self.tx else {
            return;
        };
        match tx.try_send(event) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                // The pane never waits for its recorder; a gap ends the cast.
                self.shared.lagging.store(true, Ordering::Release);
            }
            Err(TrySendError::Disconnected(_)) => {}
        }
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        // A closed pane leaves a complete cast behind: the writer gets its
        // usual bound to flush the last bytes and close the file.
        self.finish(STOP_TIMEOUT);
    }
}

/// `<dir>/<utc yyyymmdd-hhmmss>-<pane id>.cast`.
pub(crate) fn default_path(dir: &Path, pane_id: &str, unix_ms: u64) -> PathBuf {
    let (year, month, day, hour, minute, second) = utc_date_time(unix_ms / 1000);
    let pane: String = pane_id
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { '-' })
        .collect();
    dir.join(format!(
        "{year:04}{month:02}{day:02}-{hour:02}{minute:02}{second:02}-{pane}{CAST_SUFFIX}"
    ))
}

/// UTC calendar date and time of a unix timestamp, as
/// `(year, month 1-12, day 1-31, hour, minute, second)` (proleptic Gregorian).
fn utc_date_time(unix_seconds: u64) -> (u32, u32, u32, u32, u32, u32) {
    let days = (unix_seconds / 86_400) as i64;
    let of_day = unix_seconds % 86_400;
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let day_of_era = z - era * 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let year = year_of_era + era * 400;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_pointer = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_pointer + 2) / 5 + 1;
    let month = if month_pointer < 10 {
        month_pointer + 3
    } else {
        month_pointer - 9
    };
    (
        (if month <= 2 { year + 1 } else { year }) as u32,
        month as u32,
        day as u32,
        (of_day / 3_600) as u32,
        (of_day % 3_600 / 60) as u32,
        (of_day % 60) as u32,
    )
}

struct CastHeader<'a> {
    width: u16,
    height: u16,
    timestamp: u64,
    command: Option<&'a str>,
    shell: &'a str,
    term: &'a str,
}

fn header_line(header: &CastHeader<'_>) -> io::Result<String> {
    let mut env = serde_json::Map::new();
    env.insert("SHELL".into(), header.shell.into());
    env.insert("TERM".into(), header.term.into());
    let mut object = serde_json::Map::new();
    object.insert("version".into(), 2.into());
    object.insert("width".into(), u64::from(header.width).into());
    object.insert("height".into(), u64::from(header.height).into());
    object.insert("timestamp".into(), header.timestamp.into());
    if let Some(command) = header.command {
        object.insert("command".into(), command.into());
    }
    object.insert("env".into(), serde_json::Value::Object(env));
    let mut line = serde_json::to_string(&serde_json::Value::Object(object))?;
    line.push('\n');
    Ok(line)
}

/// Creates `path` as a file only the user may read or write; fails when it exists.
fn open_new_private(path: &Path) -> io::Result<std::fs::File> {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}

fn run_writer(
    writer: BufWriter<std::fs::File>,
    rx: &Receiver<Event>,
    shared: &Shared,
    done: &Sender<()>,
) {
    let outcome = match write_events(writer, rx, shared) {
        Ok(()) if shared.lagging.load(Ordering::Acquire) => Stop::Failed(LAGGING.to_owned()),
        Ok(()) => Stop::Finished,
        Err(err) => Stop::Failed(err.to_string()),
    };
    *shared.stop.lock().unwrap_or_else(PoisonError::into_inner) = Some(outcome);
    // The pane keeps its sender until the recorder is dropped; empty the queue
    // so a lagging recording never leaves a full channel behind.
    while rx.try_recv().is_ok() {}
    let _ = done.send(());
}

fn write_events(
    mut writer: BufWriter<std::fs::File>,
    rx: &Receiver<Event>,
    shared: &Shared,
) -> io::Result<()> {
    let seconds = |at: Instant| at.duration_since(shared.started_at).as_secs_f64();
    let mut pending_output = Vec::new();
    let mut pending_input = Vec::new();
    let mut written = shared.size_bytes.load(Ordering::Acquire);
    let mut emit = |writer: &mut BufWriter<std::fs::File>, line: String| -> io::Result<()> {
        writer.write_all(line.as_bytes())?;
        written += line.len() as u64;
        shared.size_bytes.store(written, Ordering::Release);
        writer.flush()
    };
    while let Ok(event) = rx.recv() {
        if shared.lagging.load(Ordering::Acquire) {
            // Bytes were dropped before this point; the cast ends at its last
            // complete event rather than continuing with a silent gap.
            return Ok(());
        }
        let line = match event {
            Event::Output(at, bytes) => {
                pending_output.extend(bytes);
                event_line(seconds(at), "o", &mut pending_output)
            }
            Event::Input(at, bytes) => {
                pending_input.extend(bytes);
                event_line(seconds(at), "i", &mut pending_input)
            }
            Event::Resize(at, cols, rows) => {
                Some(format!("[{:.6},\"r\",\"{cols}x{rows}\"]\n", seconds(at)))
            }
        };
        if let Some(line) = line {
            emit(&mut writer, line)?;
        }
    }
    // The channel closed: keep any character the program had not finished
    // writing, as a replacement, so the file ends well-formed.
    let now = shared.started_at.elapsed().as_secs_f64();
    for (code, pending) in [("o", &mut pending_output), ("i", &mut pending_input)] {
        if !pending.is_empty() {
            let text = String::from_utf8_lossy(pending).into_owned();
            emit(
                &mut writer,
                format!("[{now:.6},\"{code}\",{}]\n", serde_json::to_string(&text)?),
            )?;
        }
    }
    writer
        .into_inner()
        .map_err(|err| err.into_error())?
        .sync_all()
}

/// One event line from `pending`, or `None` while it holds only the start of
/// a multi-byte character that a later read completes.
fn event_line(seconds: f64, code: &str, pending: &mut Vec<u8>) -> Option<String> {
    let text = drain_text(pending);
    (!text.is_empty()).then(|| {
        format!(
            "[{seconds:.6},\"{code}\",{}]\n",
            serde_json::to_string(&text).unwrap_or_default()
        )
    })
}

/// Decodes every complete UTF-8 character from the front of `pending` and
/// leaves an incomplete trailing sequence in place; invalid bytes become U+FFFD.
fn drain_text(pending: &mut Vec<u8>) -> String {
    let mut text = String::new();
    loop {
        match std::str::from_utf8(pending) {
            Ok(valid) => {
                text.push_str(valid);
                pending.clear();
                return text;
            }
            Err(error) => {
                let valid = error.valid_up_to();
                text.push_str(std::str::from_utf8(&pending[..valid]).unwrap_or_default());
                match error.error_len() {
                    Some(invalid) => {
                        text.push('\u{FFFD}');
                        pending.drain(..valid + invalid);
                    }
                    None => {
                        pending.drain(..valid);
                        return text;
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn header() -> CastHeader<'static> {
        CastHeader {
            width: 80,
            height: 24,
            timestamp: 1_504_467_315,
            command: Some("/bin/bash -l"),
            shell: "/bin/bash",
            term: "xterm-ghostty",
        }
    }

    /// A directory this test owns under the temp dir, removed by the caller.
    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "orbix-rec-{tag}-{}-{}",
            std::process::id(),
            crate::security::system_unix_ms()
        ));
        assert!(
            !dir.exists(),
            "unique temp dir already exists: {}",
            dir.display()
        );
        dir
    }

    #[test]
    fn header_matches_asciicast_v2() {
        let line = header_line(&header()).unwrap();
        let value: serde_json::Value = serde_json::from_str(&line).unwrap();
        assert_eq!(value["version"], 2);
        assert_eq!(value["width"], 80);
        assert_eq!(value["height"], 24);
        assert_eq!(value["timestamp"], 1_504_467_315);
        assert_eq!(value["command"], "/bin/bash -l");
        assert_eq!(
            value["env"],
            serde_json::json!({"SHELL": "/bin/bash", "TERM": "xterm-ghostty"})
        );
        assert!(line.ends_with('\n'));
        let minimal = header_line(&CastHeader {
            command: None,
            ..header()
        })
        .unwrap();
        let value: serde_json::Value = serde_json::from_str(&minimal).unwrap();
        assert!(value.get("command").is_none());
    }

    #[test]
    fn event_lines_reassemble_split_characters_and_escape_controls() {
        let mut pending = Vec::new();
        assert_eq!(event_line(0.5, "o", &mut pending), None);
        pending.extend_from_slice(b"w\xc3");
        assert_eq!(
            event_line(1.0, "o", &mut pending),
            Some("[1.000000,\"o\",\"w\"]\n".into())
        );
        assert_eq!(event_line(1.5, "o", &mut pending), None);
        pending.extend_from_slice(b"\xb6rld\x1b[31m\n");
        assert_eq!(
            event_line(2.25, "o", &mut pending),
            Some("[2.250000,\"o\",\"örld\\u001b[31m\\n\"]\n".into())
        );
        pending.extend_from_slice(b"\xffok");
        assert_eq!(
            event_line(3.0, "i", &mut pending),
            Some("[3.000000,\"i\",\"\u{fffd}ok\"]\n".into())
        );
    }

    #[test]
    fn utc_date_time_matches_known_timestamps() {
        assert_eq!(utc_date_time(0), (1970, 1, 1, 0, 0, 0));
        assert_eq!(utc_date_time(1_504_467_315), (2017, 9, 3, 19, 35, 15));
        assert_eq!(utc_date_time(951_782_400), (2000, 2, 29, 0, 0, 0));
        assert_eq!(utc_date_time(4_102_444_800), (2100, 1, 1, 0, 0, 0));
        assert_eq!(utc_date_time(1_000_000_000), (2001, 9, 9, 1, 46, 40));
    }

    #[test]
    fn default_path_names_the_pane_and_the_start_time() {
        let path = default_path(Path::new("/tmp/casts"), "w1:p2", 1_504_467_315_000);
        assert_eq!(path, PathBuf::from("/tmp/casts/20170903-193515-w1-p2.cast"));
        assert_eq!(
            default_path(Path::new("/tmp/casts"), "p_1_2", 0),
            PathBuf::from("/tmp/casts/19700101-000000-p-1-2.cast")
        );
    }

    fn options(path: PathBuf, input: bool) -> RecorderOptions {
        RecorderOptions {
            path,
            width: 40,
            height: 12,
            command: Some("printf demo".into()),
            shell: "/bin/sh".into(),
            term: "xterm-ghostty".into(),
            input,
        }
    }

    fn cast_lines(path: &Path) -> Vec<serde_json::Value> {
        std::fs::read_to_string(path)
            .unwrap()
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect()
    }

    #[test]
    fn a_writer_still_draining_after_a_stop_reports_stopped_and_completes_the_cast() {
        let dir = temp_dir("draining");
        let path = dir.join("session.cast");
        let mut recorder = Recorder::start(options(path.clone(), false)).unwrap();
        recorder.output(b"tail bytes\n");
        // Closing the queue without waiting leaves the writer draining: that is a
        // stopped recording whose last bytes are still being flushed, not a failure.
        recorder.finish(Duration::ZERO);
        let status = recorder.status();
        assert_eq!(status.state, RecordingState::Stopped, "{status:?}");
        assert!(status.error.is_none(), "{status:?}");
        drop(recorder);
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !std::fs::read_to_string(&path)
            .map(|text| text.contains("tail bytes"))
            .unwrap_or(false)
            && std::time::Instant::now() < deadline
        {
            std::thread::sleep(Duration::from_millis(10));
        }
        let lines = cast_lines(&path);
        assert!(
            lines.iter().any(|event| event[2]
                .as_str()
                .is_some_and(|text| text.contains("tail bytes"))),
            "the cast completes after the stop: {lines:?}"
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn recorder_writes_a_complete_cast_and_keeps_input_opt_in() {
        let dir = temp_dir("complete");
        let path = dir.join("session.cast");
        let recorder = Recorder::start(options(path.clone(), false)).unwrap();
        assert_eq!(recorder.status().state, RecordingState::Recording);
        recorder.output(b"hello ");
        recorder.input(b"typed\n");
        recorder.output(b"w\xc3");
        recorder.output(b"\xb6rld\n");
        recorder.resize(100, 50);
        let status = recorder.stop();
        assert_eq!(status.state, RecordingState::Stopped);
        assert_eq!(status.path, path);
        let contents = std::fs::read_to_string(&path).unwrap();
        let lines = cast_lines(&path);
        assert_eq!(lines[0]["width"], 40);
        assert_eq!(lines[0]["height"], 12);
        assert_eq!(lines[0]["command"], "printf demo");
        let events = &lines[1..];
        let times: Vec<f64> = events
            .iter()
            .map(|event| event[0].as_f64().unwrap())
            .collect();
        assert!(times.windows(2).all(|pair| pair[0] <= pair[1]), "{times:?}");
        let output: String = events
            .iter()
            .filter(|event| event[1] == "o")
            .map(|event| event[2].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(output, "hello wörld\n");
        assert!(
            events.iter().all(|event| event[1] != "i"),
            "input stays off"
        );
        assert_eq!(events.last().unwrap()[1], "r");
        assert_eq!(events.last().unwrap()[2], "100x50");
        assert_eq!(status.size_bytes, contents.len() as u64);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
            assert_eq!(
                std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777,
                0o700
            );
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_existing_path_is_never_overwritten() {
        let dir = temp_dir("exists");
        let path = dir.join("taken.cast");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(&path, "keep").unwrap();
        let error = Recorder::start(options(path.clone(), true)).err().unwrap();
        assert_eq!(error.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "keep");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn input_events_are_recorded_only_when_enabled() {
        let dir = temp_dir("input");
        let path = dir.join("with-input.cast");
        let recorder = Recorder::start(options(path.clone(), true)).unwrap();
        assert!(recorder.records_input());
        recorder.input(b"ls\r");
        let status = recorder.stop();
        assert_eq!(status.state, RecordingState::Stopped);
        assert!(status.input);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert!(contents.contains("[0."), "{contents}");
        assert!(contents.contains("\"i\",\"ls\\r\""), "{contents}");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn dropping_a_recorder_finishes_its_file() {
        let dir = temp_dir("drop");
        let path = dir.join("dropped.cast");
        let recorder = Recorder::start(options(path.clone(), false)).unwrap();
        recorder.output(b"before drop\n");
        drop(recorder);
        let contents = std::fs::read_to_string(&path).unwrap();
        assert_eq!(contents.lines().count(), 2);
        assert!(contents.ends_with("\"before drop\\n\"]\n"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_incomplete_trailing_character_is_kept_as_a_replacement() {
        let dir = temp_dir("trailing");
        let path = dir.join("trailing.cast");
        let recorder = Recorder::start(options(path.clone(), false)).unwrap();
        recorder.output(b"ok\xc3");
        let status = recorder.stop();
        assert_eq!(status.state, RecordingState::Stopped);
        let lines = cast_lines(&path);
        // The complete part is one event; the dangling byte is flushed as a
        // replacement when the recording ends.
        assert_eq!(lines[1][2], "ok");
        let output: String = lines[1..]
            .iter()
            .filter(|event| event[1] == "o")
            .map(|event| event[2].as_str().unwrap().to_owned())
            .collect();
        assert_eq!(output, "ok\u{fffd}");
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
