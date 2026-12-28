//! The HTTP transport: one POST per OTLP signal batch, through the `curl`
//! the updater already uses, so export adds no Rust HTTP or TLS dependency
//! and HTTPS works wherever the update check does.

use std::collections::BTreeMap;
use std::io::Write;
use std::time::Duration;

use crate::noninteractive_process::curl_command;

/// Posts `body` to `url` and answers the status code.
pub(crate) type Transport = std::sync::Arc<
    dyn Fn(&str, &BTreeMap<String, String>, &str) -> Result<u16, String> + Send + Sync,
>;

const TIMEOUT: Duration = Duration::from_secs(15);

/// The `curl` the exporter would post through (`8.5.0`), or `None` when none
/// answers on the server's `PATH`; export is off then.
pub(crate) fn curl_version() -> Option<String> {
    let output = curl_command()
        .arg("--version")
        .stderr(std::process::Stdio::null())
        .output()
        .ok()?;
    output.status.success().then(|| {
        String::from_utf8_lossy(&output.stdout)
            .lines()
            .next()
            .and_then(|line| line.split_whitespace().nth(1).map(str::to_owned))
    })?
}

pub(crate) fn curl_post(
    url: &str,
    headers: &BTreeMap<String, String>,
    body: &str,
) -> Result<u16, String> {
    let mut command = curl_command();
    command
        .arg("--silent")
        .arg("--show-error")
        .arg("--output")
        .arg(if cfg!(windows) { "NUL" } else { "/dev/null" })
        .arg("--write-out")
        .arg("%{http_code}")
        .arg("--max-time")
        .arg(TIMEOUT.as_secs().to_string())
        .arg("--request")
        .arg("POST")
        .arg("--header")
        .arg("Content-Type: application/json")
        // Bodies go straight out; no 100-continue round trip per batch.
        .arg("Expect:")
        .arg("--data-binary")
        .arg("@-")
        .arg("--url")
        .arg(url);
    for (name, value) in headers {
        // A header travels as one `name: value` argument, never through a shell.
        if name.contains(['\r', '\n', ':']) || value.contains(['\r', '\n']) {
            return Err(format!("otel header {name:?} has invalid characters"));
        }
        command.arg("--header").arg(format!("{name}: {value}"));
    }
    command.stdout(std::process::Stdio::piped());
    let mut child = command
        .stdin(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .spawn()
        .map_err(|err| format!("could not start curl: {err}"))?;
    let mut stdin = child
        .stdin
        .take()
        .ok_or_else(|| "curl had no stdin".to_string())?;
    stdin
        .write_all(body.as_bytes())
        .map_err(|err| format!("could not write the request body: {err}"))?;
    // curl reads `@-` to EOF before it connects; the pipe must close first.
    drop(stdin);
    let output = child
        .wait_with_output()
        .map_err(|err| format!("curl did not finish: {err}"))?;
    let status = String::from_utf8_lossy(&output.stdout).trim().to_owned();
    status
        .parse::<u16>()
        .map_err(|_| format!("curl answered {:?} instead of a status code", status))
}
