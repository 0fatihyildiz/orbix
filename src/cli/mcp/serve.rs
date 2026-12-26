//! The stdio loop: reads JSON-RPC lines and writes one response line each.

use std::io::{self, BufRead, Write};

use serde_json::Value;

use super::protocol::{Action, Session};

/// Serves MCP over stdin/stdout until stdin closes; returns the exit code.
pub(crate) fn serve() -> io::Result<i32> {
    let mut session = Session::new();
    for line in io::stdin().lock().lines() {
        let line = match line {
            Ok(line) => line,
            Err(_) => break,
        };
        if let Action::Respond(response) = session.handle_line(&line) {
            write_line(&response);
        }
    }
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
