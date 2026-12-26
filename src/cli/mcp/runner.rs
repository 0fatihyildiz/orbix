//! Runs Orbix CLI commands for MCP tool calls and shapes their results.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

/// A validated tool invocation: CLI argv, optional stdin text, and the time bound.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Invocation {
    pub(crate) args: Vec<String>,
    pub(crate) stdin: Option<String>,
    pub(crate) limit: Duration,
}

/// Why a run ended without a CLI exit status.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Failure {
    Cancelled,
    TimedOut,
}

/// One CLI run as the tool layer sees it.
#[derive(Debug)]
pub(crate) struct Outcome {
    code: Option<i32>,
    stdout: String,
    stderr: String,
    failure: Option<Failure>,
    spawn_error: Option<String>,
}

impl Outcome {
    /// The child could not be spawned.
    fn failed(message: impl Into<String>) -> Self {
        Self {
            code: None,
            stdout: String::new(),
            stderr: String::new(),
            failure: None,
            spawn_error: Some(message.into()),
        }
    }

    #[cfg(test)]
    pub(crate) fn ok(stdout: impl Into<String>) -> Self {
        Self {
            code: Some(0),
            stdout: stdout.into(),
            stderr: String::new(),
            failure: None,
            spawn_error: None,
        }
    }

    #[cfg(test)]
    pub(crate) fn exited(code: i32, stderr: impl Into<String>) -> Self {
        Self {
            code: Some(code),
            stdout: String::new(),
            stderr: stderr.into(),
            failure: None,
            spawn_error: None,
        }
    }

    pub(crate) fn cancelled() -> Self {
        Self {
            code: None,
            stdout: String::new(),
            stderr: String::new(),
            failure: Some(Failure::Cancelled),
            spawn_error: None,
        }
    }
}

/// Executes one invocation; the real one spawns this binary's CLI.
pub(crate) trait Runner: Send + Sync {
    fn run(&self, invocation: &Invocation, cancel: &Cancel) -> Outcome;
}

/// Cancellation shared by the stdio loop and the worker: the loop raises it,
/// the runner's child dies.
#[derive(Default)]
pub(crate) struct Cancel {
    cancelled: AtomicBool,
    child: Mutex<Option<Arc<Mutex<Child>>>>,
}

impl Cancel {
    pub(crate) fn is_cancelled(&self) -> bool {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(crate) fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
        self.kill_child();
    }

    fn attach(&self, child: Arc<Mutex<Child>>) {
        *locked(&self.child) = Some(child);
        if self.is_cancelled() {
            self.kill_child();
        }
    }

    fn kill_child(&self) {
        if let Some(child) = locked(&self.child).as_ref() {
            let _ = locked(child).kill();
        }
    }
}

/// Spawns `current_exe()` with the CLI argv; `ORBIX_MCP_CHILD` replaces the binary.
pub(crate) struct CommandRunner {
    exe: PathBuf,
    prefix: Vec<String>,
}

impl CommandRunner {
    pub(crate) fn new(exe: PathBuf, prefix: Vec<String>) -> Self {
        Self { exe, prefix }
    }

    /// The binary is `ORBIX_MCP_CHILD` when set, else this executable. A
    /// `--machine` launch of the server forwards every tool to that machine.
    pub(crate) fn from_env() -> std::io::Result<Self> {
        let exe = match std::env::var_os("ORBIX_MCP_CHILD") {
            Some(path) => PathBuf::from(path),
            None => std::env::current_exe()?,
        };
        let mut prefix = Vec::new();
        if let Some(machine) = super::super::target::machine_selector() {
            prefix.push("--machine".to_owned());
            prefix.push(machine);
        }
        Ok(Self::new(exe, prefix))
    }
}

const POLL_INTERVAL: Duration = Duration::from_millis(20);

impl Runner for CommandRunner {
    fn run(&self, invocation: &Invocation, cancel: &Cancel) -> Outcome {
        let mut command = Command::new(&self.exe);
        command
            .args(&self.prefix)
            .args(&invocation.args)
            // The child must never see the JSON-RPC stream on its own stdio.
            .stdin(if invocation.stdin.is_some() {
                Stdio::piped()
            } else {
                Stdio::null()
            })
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = match command.spawn() {
            Ok(child) => child,
            Err(err) => return Outcome::failed(format!("spawn failed: {err}")),
        };
        let stdout = read_in_thread(child.stdout.take());
        let stderr = read_in_thread(child.stderr.take());
        if let Some(text) = &invocation.stdin {
            if let Some(mut stdin) = child.stdin.take() {
                let text = text.clone();
                thread::spawn(move || {
                    let _ = stdin.write_all(text.as_bytes());
                    // Dropping the handle closes the pipe, so the child sees EOF.
                });
            }
        }
        let child = Arc::new(Mutex::new(child));
        cancel.attach(child.clone());
        let deadline = Instant::now() + invocation.limit;
        // Cancellation and the deadline are checked before `try_wait` so a child the
        // loop did not kill itself still reports why it ended.
        let code = loop {
            let failure = if cancel.is_cancelled() {
                Some(Failure::Cancelled)
            } else if Instant::now() >= deadline {
                Some(Failure::TimedOut)
            } else {
                None
            };
            if let Some(failure) = failure {
                let _ = locked(&child).kill();
                let _ = locked(&child).wait();
                // A killed child may leave grandchildren holding the pipes; the
                // readers finish on their own and the outcome ignores them.
                return Outcome {
                    code: None,
                    stdout: String::new(),
                    stderr: String::new(),
                    failure: Some(failure),
                    spawn_error: None,
                };
            }
            if let Some(status) = locked(&child).try_wait().ok().flatten() {
                break status.code();
            }
            thread::sleep(POLL_INTERVAL);
        };
        Outcome {
            code,
            stdout: join_read(stdout),
            stderr: join_read(stderr),
            failure: None,
            spawn_error: None,
        }
    }
}

fn read_in_thread(reader: Option<impl Read + Send + 'static>) -> thread::JoinHandle<String> {
    thread::spawn(move || {
        let mut text = String::new();
        if let Some(mut reader) = reader {
            let mut bytes = Vec::new();
            if reader.read_to_end(&mut bytes).is_ok() {
                text = String::from_utf8_lossy(&bytes).into_owned();
            }
        }
        text
    })
}

fn join_read(reader: thread::JoinHandle<String>) -> String {
    reader.join().unwrap_or_default()
}

fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Shapes a run as a `tools/call` result: CLI output verbatim, failures as `isError`.
pub(crate) fn tool_result(outcome: Outcome, invocation: &Invocation) -> Value {
    if let Some(message) = outcome.spawn_error {
        return error_text(message);
    }
    if outcome.failure == Some(Failure::Cancelled) {
        return error_text("cancelled");
    }
    if outcome.failure == Some(Failure::TimedOut) {
        let ms = invocation.limit.as_millis();
        return error_text(format!(
            "timeout: orbix {} exceeded {ms} ms",
            invocation.args.join(" ")
        ));
    }
    let stdout = outcome.stdout.trim_end_matches('\n');
    let stderr = outcome.stderr.trim_end_matches('\n');
    match outcome.code {
        Some(0) => text_or_default(stdout, stderr),
        Some(1) => error_text(cli_error(stderr)),
        Some(2) => error_text(stderr),
        Some(code) => error_text(
            non_empty(stderr)
                .map(str::to_owned)
                .unwrap_or_else(|| format!("exited with status {code}")),
        ),
        None => error_text(
            non_empty(stderr)
                .map(str::to_owned)
                .unwrap_or_else(|| "terminated by signal".to_owned()),
        ),
    }
}

fn text_or_default(stdout: &str, stderr: &str) -> Value {
    let text = non_empty(stdout)
        .or_else(|| non_empty(stderr))
        .unwrap_or("ok");
    json!({ "content": [{ "type": "text", "text": text }] })
}

fn error_text(text: impl Into<String>) -> Value {
    json!({ "content": [{ "type": "text", "text": text.into() }], "isError": true })
}

fn non_empty(text: &str) -> Option<&str> {
    if text.trim().is_empty() {
        None
    } else {
        Some(text)
    }
}

/// Exit 1 prints the CLI's error envelope; surface `code: message` when it is JSON.
fn cli_error(stderr: &str) -> String {
    let trimmed = stderr.trim();
    match serde_json::from_str::<Value>(trimmed) {
        Ok(Value::Object(envelope)) if envelope.get("error").is_some() => {
            let error = &envelope["error"];
            match (error["code"].as_str(), error["message"].as_str()) {
                (Some(code), Some(message)) => format!("{code}: {message}"),
                _ => trimmed.to_owned(),
            }
        }
        _ => trimmed.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invocation(args: &[&str]) -> Invocation {
        Invocation {
            args: args.iter().map(|arg| (*arg).to_owned()).collect(),
            stdin: None,
            limit: Duration::from_secs(5),
        }
    }

    #[test]
    fn tool_result_keeps_output_verbatim_and_shapes_failures() {
        let invocation = invocation(&["agent", "list"]);
        let ok = tool_result(
            Outcome::ok("{\"id\":\"cli:agent:list\",\"result\":{}}\n"),
            &invocation,
        );
        assert_eq!(
            ok,
            json!({"content": [{"type": "text", "text": "{\"id\":\"cli:agent:list\",\"result\":{}}"}]})
        );
        let quiet = tool_result(Outcome::ok("\n"), &invocation);
        assert_eq!(quiet["content"][0]["text"], "ok");
        let quiet_stderr = tool_result(
            Outcome {
                stderr: "warning: something\n".into(),
                ..Outcome::ok("")
            },
            &invocation,
        );
        assert_eq!(quiet_stderr["content"][0]["text"], "warning: something");

        let envelope = tool_result(
            Outcome::exited(
                1,
                "{\"id\":\"cli:agent:get\",\"error\":{\"code\":\"agent_not_found\",\"message\":\"no agent named nobody\"}}\n",
            ),
            &invocation,
        );
        assert_eq!(envelope["isError"], true);
        assert_eq!(
            envelope["content"][0]["text"],
            "agent_not_found: no agent named nobody"
        );
        let raw = tool_result(Outcome::exited(1, "not json\n"), &invocation);
        assert_eq!(raw["content"][0]["text"], "not json");
        assert_eq!(raw["isError"], true);
        let usage = tool_result(
            Outcome::exited(2, "error: unexpected argument\n"),
            &invocation,
        );
        assert_eq!(usage["content"][0]["text"], "error: unexpected argument");
        assert_eq!(usage["isError"], true);
    }

    #[test]
    fn tool_result_reports_cancellation_timeouts_and_spawn_failures() {
        let invocation = invocation(&["agent", "wait", "reviewer"]);
        let cancelled = tool_result(Outcome::cancelled(), &invocation);
        assert_eq!(cancelled["isError"], true);
        assert_eq!(cancelled["content"][0]["text"], "cancelled");

        let timed_out = tool_result(
            Outcome {
                failure: Some(Failure::TimedOut),
                ..Outcome::cancelled()
            },
            &invocation,
        );
        assert_eq!(
            timed_out["content"][0]["text"],
            "timeout: orbix agent wait reviewer exceeded 5000 ms"
        );

        let spawn = tool_result(Outcome::failed("spawn failed: no such file"), &invocation);
        assert_eq!(spawn["content"][0]["text"], "spawn failed: no such file");
        assert_eq!(spawn["isError"], true);
    }

    #[cfg(unix)]
    #[test]
    fn command_runner_captures_output_stdin_and_exit_codes() {
        let runner = CommandRunner::new(PathBuf::from("/bin/sh"), vec!["-c".to_owned()]);
        let cancel = Cancel::default();

        let echoed = runner.run(
            &Invocation {
                args: vec!["cat".to_owned()],
                stdin: Some("{\"workers\":[]}".to_owned()),
                limit: Duration::from_secs(5),
            },
            &cancel,
        );
        assert_eq!(
            tool_result(echoed, &invocation(&["cat"]))["content"][0]["text"],
            "{\"workers\":[]}"
        );

        let failing = runner.run(
            &Invocation {
                args: vec!["echo out; echo err >&2; exit 3".to_owned()],
                stdin: None,
                limit: Duration::from_secs(5),
            },
            &cancel,
        );
        assert_eq!(
            tool_result(failing, &invocation(&["sh"]))["content"][0]["text"],
            "err"
        );
    }

    #[cfg(unix)]
    #[test]
    fn command_runner_kills_the_child_on_timeout_or_cancellation() {
        let runner = CommandRunner::new(PathBuf::from("/bin/sh"), vec!["-c".to_owned()]);
        let sleep = Invocation {
            args: vec!["sleep 30".to_owned()],
            stdin: None,
            limit: Duration::from_millis(150),
        };
        let started = Instant::now();
        let timed_out = runner.run(&sleep, &Cancel::default());
        assert_eq!(timed_out.failure, Some(Failure::TimedOut));
        assert!(started.elapsed() < Duration::from_secs(5));

        let cancel = Arc::new(Cancel::default());
        let cancel_signal = Arc::clone(&cancel);
        thread::spawn(move || {
            thread::sleep(Duration::from_millis(150));
            cancel_signal.cancel();
        });
        let started = Instant::now();
        let cancelled = runner.run(
            &Invocation {
                limit: Duration::from_secs(30),
                ..sleep
            },
            &cancel,
        );
        assert_eq!(cancelled.failure, Some(Failure::Cancelled));
        assert!(started.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn command_runner_reports_a_missing_binary() {
        let runner = CommandRunner::new(PathBuf::from("/nonexistent/orbix"), Vec::new());
        let outcome = runner.run(&invocation(&["status", "--json"]), &Cancel::default());
        assert_eq!(outcome.code, None);
        assert!(outcome
            .spawn_error
            .as_deref()
            .is_some_and(|message| message.starts_with("spawn failed: ")));
    }
}
