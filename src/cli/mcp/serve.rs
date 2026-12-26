//! The stdio loop: reads JSON-RPC lines, answers pings and protocol errors
//! inline, and runs tool calls on a worker so the loop keeps reading.

use std::io::{self, BufRead, Write};
use std::sync::mpsc;
use std::sync::Arc;
use std::thread;

use serde_json::Value;

use super::protocol::{Action, Job, Session};
use super::runner::{CommandRunner, Runner};

/// Serves MCP over stdin/stdout until stdin closes; returns the exit code.
pub(crate) fn serve() -> io::Result<i32> {
    let runner: Arc<dyn Runner> = Arc::new(CommandRunner::from_env()?);
    let mut session = Session::new();
    let (sender, receiver) = mpsc::channel::<Job>();
    let worker = thread::Builder::new()
        .name("orbix-mcp-tools".to_owned())
        .spawn({
            let runner = Arc::clone(&runner);
            move || {
                for job in receiver {
                    write_line(&job.run(&*runner));
                }
            }
        })?;
    for line in io::stdin().lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        let response = match session.handle_line(&line) {
            Action::None => None,
            Action::Respond(response) => Some(response),
            Action::Call(job) => match sender.send(job) {
                Ok(()) => None,
                // The worker is gone: the call cannot run anymore.
                Err(_) => None,
            },
        };
        if let Some(response) = response {
            write_line(&response);
        }
    }
    // stdin closed: let the worker finish the call it is on.
    drop(sender);
    let _ = worker.join();
    Ok(0)
}

/// One JSON message per line; nothing else ever reaches stdout.
fn write_line(response: &Value) {
    let stdout = io::stdout();
    let mut out = stdout.lock();
    if serde_json::to_writer(&mut out, response).is_ok() {
        let _ = out.write_all(b"\n");
        let _ = out.flush();
    }
}
