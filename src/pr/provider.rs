//! The GitHub provider behind `orbix pr`: the user's own `gh`, run with a
//! timeout and a clean environment. Orbix holds no credential: `gh` signs its
//! own requests from its own login (`gh auth login`) or `GH_TOKEN`, exactly as
//! it would from a shell, and nothing here talks to any host by itself.

use std::ffi::{OsStr, OsString};
use std::io::Read;
use std::path::Path;
use std::process::Stdio;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// The only provider program.
pub(crate) const GH: &str = "gh";
/// `gh auth status` may rotate an expiring token before it answers, so it gets
/// longer than any other call.
pub(crate) const AUTH_TIMEOUT: Duration = Duration::from_secs(60);
/// Every other `gh` (and `git`) call.
pub(crate) const CALL_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest JSON reply kept from one call.
pub(crate) const MAX_JSON_BYTES: usize = 4 * 1024 * 1024;
/// Largest diff kept from `gh pr diff`; a larger one fails instead of
/// growing without bound in server memory.
pub(crate) const MAX_DIFF_BYTES: usize = 32 * 1024 * 1024;
/// Longest tail of `gh`'s stderr quoted in an error.
const STDERR_QUOTE_BYTES: usize = 600;
/// Most stderr kept from one call.
const MAX_STDERR_BYTES: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(20);

/// Variables `gh` and `git` keep from the server's environment, the way
/// [`crate::agent_env`] lets a started agent keep its shell's: names that
/// locate the home, the user, locale, time zone, temporary files, an SSH
/// agent, and `gh`'s own `XDG`/Windows configuration homes. Everything else
/// is dropped, in particular Orbix's own `ORBIX_*` socket and pane variables,
/// which would make `gh` look like it runs inside a pane, and the api token.
const PASSTHROUGH_NAMES: &[&str] = &[
    "HOME",
    "PATH",
    "USER",
    "LOGNAME",
    "LANG",
    "TZ",
    "TMPDIR",
    "TEMP",
    "TMP",
    "SSH_AUTH_SOCK",
    "SSH_AGENT_PID",
    "XDG_CONFIG_HOME",
    "XDG_DATA_HOME",
    "XDG_CACHE_HOME",
    "SystemRoot",
    "WINDIR",
    "ComSpec",
    "PATHEXT",
    "APPDATA",
    "LOCALAPPDATA",
    "PROGRAMDATA",
    "USERPROFILE",
];

/// Prefixes whose variables are kept as well: `gh` reads its configuration
/// and credentials from `GH_*` (`GH_TOKEN`, `GH_HOST`, `GH_CONFIG_DIR`, …).
/// `GITHUB_TOKEN` is deliberately not among them: name it `GH_TOKEN` instead,
/// so one variable decides what reaches GitHub.
const PASSTHROUGH_PREFIXES: &[&str] = &["GH_", "LC_"];

/// Why a provider call did not answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum ProviderError {
    /// `gh` is missing, cannot start, or is not logged in. Nothing else ran.
    Unavailable(String),
    /// GitHub has no pull request for the branch.
    NotFound(String),
    /// The call did not finish within its timeout and was killed.
    Timeout { call: String, seconds: u64 },
    /// `gh` ran and failed; its stderr says why.
    Failed(String),
}

impl ProviderError {
    pub(crate) fn code(&self) -> &'static str {
        match self {
            Self::Unavailable(_) => "pr_provider_unavailable",
            Self::NotFound(_) => "pr_not_found",
            Self::Timeout { .. } => "pr_timeout",
            Self::Failed(_) => "pr_failed",
        }
    }

    pub(crate) fn message(&self) -> String {
        match self {
            Self::Unavailable(message) | Self::NotFound(message) | Self::Failed(message) => {
                message.clone()
            }
            Self::Timeout { call, seconds } => format!(
                "`{call}` did not finish within {seconds}s and was killed; GitHub or the network may be slow"
            ),
        }
    }
}

/// The remedy appended to every `pr_provider_unavailable`.
pub(crate) const REMEDY: &str = "install the GitHub CLI (https://cli.github.com), run `gh auth login`, or export GH_TOKEN; orbix pr uses your own gh login and stores no token";

/// The environment of one provider call: `cwd` plus the allow-listed
/// variables, never the server's whole environment.
#[derive(Debug, Clone)]
pub(crate) struct Provider {
    cwd: OsString,
    env: Vec<(OsString, OsString)>,
}

/// What a call printed, and how it ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Output {
    pub(crate) code: Option<i32>,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: String,
    /// Killed at the timeout.
    pub(crate) killed: bool,
    /// Killed because it printed more than the caller kept.
    pub(crate) overflow: bool,
}

impl Output {
    /// Whether the process exited with `code`.
    pub(crate) fn exited_with(&self, code: i32) -> bool {
        self.code == Some(code)
    }

    pub(crate) fn stderr_quote(&self) -> String {
        let text: String = self.stderr.chars().filter(|c| !c.is_control()).collect();
        let text = text.trim();
        if text.is_empty() {
            return format!("exit status {:?}", self.code);
        }
        let mut quote: String = text.chars().take(STDERR_QUOTE_BYTES).collect();
        if quote.chars().count() < text.chars().count() {
            quote.push('…');
        }
        quote
    }
}

/// The allow-listed environment of a provider call, from `vars`.
pub(crate) fn environment(
    vars: impl IntoIterator<Item = (OsString, OsString)>,
) -> Vec<(OsString, OsString)> {
    let mut env: Vec<(OsString, OsString)> = vars
        .into_iter()
        .filter(|(key, _)| kept(key) && key != "GH_PROMPT_DISABLED")
        .collect();
    env.sort_by(|left, right| left.0.cmp(&right.0));
    // Prompts need a terminal this process does not have; `gh` fails instead
    // of waiting for an answer that never comes.
    env.push(("GH_PROMPT_DISABLED".into(), "1".into()));
    env
}

fn kept(key: &OsStr) -> bool {
    let Some(key) = key.to_str() else {
        return false;
    };
    PASSTHROUGH_NAMES.contains(&key)
        || PASSTHROUGH_PREFIXES
            .iter()
            .any(|prefix| key.starts_with(prefix))
}

impl Provider {
    /// A provider that runs in `cwd` with the allow-listed part of the server's
    /// own environment.
    pub(crate) fn new(cwd: &Path) -> Self {
        Self::with_vars(cwd, std::env::vars_os())
    }

    fn with_vars(cwd: &Path, vars: impl IntoIterator<Item = (OsString, OsString)>) -> Self {
        Self {
            cwd: cwd.as_os_str().to_owned(),
            env: environment(vars),
        }
    }

    /// The arguments `gh` is called with, for messages.
    fn call(program: &str, args: &[&str]) -> String {
        let mut call = String::from(program);
        call.push(' ');
        call.push_str(&args.join(" "));
        call
    }

    /// `gh auth status`: fails with [`ProviderError::Unavailable`] when `gh` is
    /// missing, cannot start, or is not logged in to any host. Never killed
    /// lightly: a refresh that is interrupted can lose the stored credential,
    /// which is why this call has the longest timeout.
    pub(crate) fn auth_status(&self) -> Result<(), ProviderError> {
        let output = match self.spawn(GH, &["auth", "status"], AUTH_TIMEOUT, MAX_JSON_BYTES) {
            Ok(output) => output,
            Err(error) => {
                return Err(unavailable(format!(
                    "`gh auth status` could not start: {error}"
                )))
            }
        };
        if output.killed {
            return Err(unavailable(format!(
                "`gh auth status` did not finish within {}s; run it yourself in a shell, then retry",
                AUTH_TIMEOUT.as_secs()
            )));
        }
        if output.overflow {
            return Err(unavailable(
                "`gh auth status` printed more than Orbix reads from it; is `gh` the GitHub CLI?",
            ));
        }
        if output.exited_with(0) {
            return Ok(());
        }
        let reason = if output.code.is_none() {
            "it was killed by a signal".to_owned()
        } else {
            format!(
                "it exited with status {:?} ({})",
                output.code,
                output.stderr_quote()
            )
        };
        Err(unavailable(format!("`gh auth status` failed: {reason}")))
    }

    /// Runs `gh` with `args` and keeps at most `max_stdout` bytes of its
    /// output; a larger reply fails with [`ProviderError::Failed`].
    pub(crate) fn gh(&self, args: &[&str], max_stdout: usize) -> Result<Output, ProviderError> {
        self.run(GH, args, CALL_TIMEOUT, max_stdout)
    }

    /// Runs `git` with `args` in the same environment as `gh`.
    pub(crate) fn git(&self, args: &[&str]) -> Result<Output, ProviderError> {
        self.run("git", args, CALL_TIMEOUT, MAX_JSON_BYTES)
    }

    fn run(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
        max_stdout: usize,
    ) -> Result<Output, ProviderError> {
        let call = Self::call(program, args);
        let output = self
            .spawn(program, args, timeout, max_stdout)
            .map_err(|error| ProviderError::Failed(format!("`{call}` could not start: {error}")))?;
        if output.killed {
            return Err(ProviderError::Timeout {
                call,
                seconds: timeout.as_secs(),
            });
        }
        if output.overflow {
            return Err(ProviderError::Failed(format!(
                "`{call}` printed more than {max_stdout} bytes; refused to read it all"
            )));
        }
        Ok(output)
    }

    fn spawn(
        &self,
        program: &str,
        args: &[&str],
        timeout: Duration,
        max_stdout: usize,
    ) -> std::io::Result<Output> {
        let mut command = crate::noninteractive_process::command(program);
        command
            .args(args)
            .current_dir(&self.cwd)
            .env_clear()
            .envs(self.env.iter().cloned())
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        crate::platform::isolate_process_group(&mut command);
        let mut child = command.spawn()?;
        let stdout = child.stdout.take().expect("stdout is piped");
        let stderr = child.stderr.take().expect("stderr is piped");
        let overflow = Arc::new(AtomicBool::new(false));
        let out_flag = Arc::clone(&overflow);
        let reader = std::thread::spawn(move || read_capped(stdout, max_stdout, &out_flag));
        let stderr_limit = Arc::new(AtomicBool::new(false));
        let err_flag = Arc::clone(&stderr_limit);
        let err_reader =
            std::thread::spawn(move || read_capped(stderr, MAX_STDERR_BYTES, &err_flag));
        let deadline = Instant::now() + timeout;
        let (status, ended) = loop {
            if overflow.load(Ordering::Relaxed) || stderr_limit.load(Ordering::Relaxed) {
                crate::platform::kill_process_tree(&mut child);
                let _ = child.wait();
                break (None, Ended::Overflow);
            }
            match child.try_wait() {
                Ok(Some(status)) => break (status.code(), Ended::Exited),
                Ok(None) if Instant::now() < deadline => std::thread::sleep(POLL_INTERVAL),
                _ => {
                    crate::platform::kill_process_tree(&mut child);
                    let _ = child.wait();
                    break (None, Ended::Killed);
                }
            }
        };
        let stdout = reader.join().unwrap_or_default();
        let stderr = err_reader.join().unwrap_or_default();
        Ok(Output {
            code: status,
            stdout,
            stderr: String::from_utf8_lossy(&stderr).into_owned(),
            killed: ended == Ended::Killed,
            overflow: ended == Ended::Overflow,
        })
    }
}

/// How a process ended from this side's point of view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ended {
    Exited,
    Killed,
    Overflow,
}

fn unavailable(message: impl Into<String>) -> ProviderError {
    ProviderError::Unavailable(format!("{}. {REMEDY}", message.into()))
}

/// Reads `input` to its end, keeping at most `cap` bytes and flagging the rest.
fn read_capped(mut input: impl Read, cap: usize, overflow: &AtomicBool) -> Vec<u8> {
    let mut out = Vec::new();
    let mut buffer = [0u8; 16 * 1024];
    loop {
        match input.read(&mut buffer) {
            Ok(0) | Err(_) => break,
            Ok(read) => {
                let room = cap.saturating_sub(out.len());
                if read > room {
                    overflow.store(true, Ordering::Relaxed);
                }
                out.extend_from_slice(&buffer[..read.min(room)]);
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pair(key: &str, value: impl AsRef<str>) -> (OsString, OsString) {
        (key.into(), value.as_ref().into())
    }

    #[test]
    fn environment_keeps_the_allow_list_and_drops_orbix_and_other_tokens() {
        let env = environment([
            pair("PATH", "/usr/bin"),
            pair("HOME", "/home/u"),
            pair("GH_TOKEN", "ghp_x"),
            pair("GH_HOST", "github.example"),
            pair("LC_ALL", "C.UTF-8"),
            pair("GITHUB_TOKEN", "ghp_y"),
            pair("ORBIX_SOCKET_PATH", "/tmp/x.sock"),
            pair("ORBIX_PANE_ID", "w1-2"),
            pair("ORBIX_TOKEN", "orbix_t_s"),
            pair("ORBIX_ENV", "1"),
            pair("ANTHROPIC_API_KEY", "sk-ant"),
            pair("CLAUDECODE", "1"),
            pair("XDG_STATE_HOME", "/state"),
        ]);
        let keys: Vec<&str> = env.iter().map(|(key, _)| key.to_str().unwrap()).collect();
        assert_eq!(
            keys,
            [
                "GH_HOST",
                "GH_TOKEN",
                "HOME",
                "LC_ALL",
                "PATH",
                "GH_PROMPT_DISABLED"
            ]
        );
        assert_eq!(env[5].1, "1", "prompts are disabled");
        assert!(env
            .iter()
            .all(|(key, _)| !key.to_string_lossy().starts_with("ORBIX_")));
    }

    #[test]
    fn a_user_who_disabled_prompts_themselves_stays_disabled() {
        let env = environment([pair("GH_PROMPT_DISABLED", "0")]);
        assert_eq!(env.len(), 1);
        assert_eq!(env[0].1, "1");
    }

    #[cfg(unix)]
    #[test]
    fn runs_a_program_in_a_clean_environment_with_its_cwd() {
        let dir = std::env::temp_dir().join(format!("orbix-pr-provider-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let provider = Provider::with_vars(
            &dir,
            [
                pair("PATH", std::env::var("PATH").unwrap()),
                pair("HOME", "/home/u"),
                pair("ORBIX_PANE_ID", "w1-2"),
            ],
        );
        let output = provider
            .run(
                "/bin/sh",
                &[
                    "-c",
                    "pwd; echo \"$HOME:$ORBIX_PANE_ID:$GH_PROMPT_DISABLED\"; echo err >&2; exit 3",
                ],
                CALL_TIMEOUT,
                1024,
            )
            .unwrap();
        assert_eq!(output.code, Some(3));
        assert_eq!(
            String::from_utf8_lossy(&output.stdout)
                .lines()
                .collect::<Vec<_>>(),
            [dir.display().to_string(), "/home/u::1".to_string()]
        );
        assert_eq!(output.stderr.trim(), "err");
        assert!(!output.killed);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn a_slow_program_is_killed_at_the_timeout_and_an_oversized_reply_fails() {
        let provider = Provider::with_vars(
            Path::new("/"),
            [pair("PATH", std::env::var("PATH").unwrap())],
        );
        let started = Instant::now();
        let error = provider
            .run(
                "/bin/sh",
                &["-c", "sleep 5"],
                Duration::from_millis(200),
                1024,
            )
            .unwrap_err();
        assert_eq!(
            error,
            ProviderError::Timeout {
                call: "/bin/sh -c sleep 5".into(),
                seconds: 0
            }
        );
        assert!(started.elapsed() < Duration::from_secs(2));
        let started = Instant::now();
        let error = provider
            .run(
                "/bin/sh",
                &["-c", "head -c 4096 /dev/zero"],
                CALL_TIMEOUT,
                16,
            )
            .unwrap_err();
        assert_eq!(
            error,
            ProviderError::Failed(
                "`/bin/sh -c head -c 4096 /dev/zero` printed more than 16 bytes; refused to read it all".into()
            )
        );
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "an oversized reply does not wait for the timeout"
        );
        let output = provider
            .run(
                "/bin/sh",
                &["-c", "echo oops >&2; exit 4"],
                CALL_TIMEOUT,
                1024,
            )
            .unwrap();
        assert_eq!(output.code, Some(4));
        assert_eq!(output.stderr_quote(), "oops");
    }

    #[cfg(unix)]
    #[test]
    fn auth_status_and_errors_are_classified() {
        use std::os::unix::fs::PermissionsExt;
        let root = std::env::temp_dir().join(format!("orbix-pr-gh-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let bin = |name: &str, script: &str| {
            let dir = root.join(name);
            std::fs::create_dir_all(&dir).unwrap();
            std::fs::write(dir.join("gh"), script).unwrap();
            std::fs::set_permissions(dir.join("gh"), std::fs::Permissions::from_mode(0o755))
                .unwrap();
            dir
        };
        // `with_system` appends the real `gh`'s directories, which the lookup
        // of `std::process::Command` falls back to when a candidate cannot run.
        let provider = |bin: &Path, with_system: bool| {
            let mut dirs = vec![bin.to_path_buf()];
            if with_system {
                dirs.extend([
                    std::path::PathBuf::from("/usr/bin"),
                    std::path::PathBuf::from("/bin"),
                ]);
            }
            let path = std::env::join_paths(dirs).unwrap();
            Provider::with_vars(Path::new("/"), [pair("PATH", path.to_str().unwrap())])
        };
        let logged_in = bin(
            "ok",
            "#!/bin/sh\nprintf '%s\\n' 'github.com' '  ✓ Logged in to github.com account u (GH_TOKEN)'\n",
        );
        assert_eq!(provider(&logged_in, true).auth_status(), Ok(()));

        let logged_out = bin("bad", "#!/bin/sh\necho 'gh: not logged in' >&2\nexit 1\n");
        let error = provider(&logged_out, true).auth_status().unwrap_err();
        assert_eq!(error.code(), "pr_provider_unavailable");
        assert!(
            error.message().starts_with(
                "`gh auth status` failed: it exited with status Some(1) (gh: not logged in). "
            ),
            "{}",
            error.message()
        );
        assert!(error.message().ends_with(REMEDY));
        assert_eq!(
            error.message().matches("gh auth login").count(),
            1,
            "one remedy"
        );

        // A `gh` that cannot start is missing too.
        std::fs::set_permissions(
            logged_out.join("gh"),
            std::fs::Permissions::from_mode(0o000),
        )
        .unwrap();
        let error = provider(&logged_out, false).auth_status().unwrap_err();
        assert_eq!(error.code(), "pr_provider_unavailable");
        assert!(
            error
                .message()
                .starts_with("`gh auth status` could not start: "),
            "{}",
            error.message()
        );
        let _ = std::fs::remove_dir_all(&root);
    }

    #[test]
    fn stderr_quotes_are_bounded_and_stripped_of_controls() {
        let output = Output {
            code: Some(1),
            stdout: Vec::new(),
            stderr: format!("{}\u{1b}[31mboom", "x".repeat(2000)),
            killed: false,
            overflow: false,
        };
        let quote = output.stderr_quote();
        assert!(quote.chars().count() <= STDERR_QUOTE_BYTES + 1, "{quote}");
        assert!(quote.ends_with('…') && !quote.contains('\u{1b}'));
        assert_eq!(
            Output {
                code: Some(2),
                stdout: Vec::new(),
                stderr: " \n".into(),
                killed: false,
                overflow: false,
            }
            .stderr_quote(),
            "exit status Some(2)"
        );
    }
}
