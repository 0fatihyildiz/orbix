//! `orbix driver run`: the in-pane bridge of a structured driver.
//!
//! The pane stays a native PTY whose foreground process is this bridge. It
//! listens on the control socket the server named in `ORBIX_DRIVER_SOCKET`,
//! accepts exactly that server (same uid, the pid it recorded in
//! `ORBIX_DRIVER_SERVER_PID`), spawns the agent's adapter with pipes, and then
//! pumps between three sides: the adapter's protocol ([`Backend`]), the pane
//! (a sanitized [`Transcript`]), and the control channel ([`BridgeMessage`]s).
//! Ctrl-C typed in the pane arrives as a byte (the terminal's signal
//! translation is off while the bridge runs) and cancels the turn, like an
//! `interrupt` from the server. When the server disconnects or the adapter
//! exits, the bridge stops the other side and exits: nothing is left running.
//!
//! Unix only: the control channel is a Unix socket.

use std::io::{BufRead, BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::mpsc;
use std::time::{Duration, Instant};

use interprocess::local_socket::traits::{Listener as _, Stream as _};
use interprocess::local_socket::ListenerNonblockingMode;
use interprocess::TryClone as _;

use crate::api::schema::DriverPermissionOption;
use crate::detect::Agent;
use crate::driver::acp::AcpBackend;
use crate::driver::control::{self, BridgeMessage, BridgeState, ServerMessage};
use crate::driver::native::NativeBackend;
use crate::driver::protocol::{AgentEvent, Backend, ToolStatus};
use crate::driver::render::{ToolStatusRender, Transcript};
use crate::driver::DriverTier;
use crate::ipc::{
    bind_local_listener, prepare_socket_path, remove_socket_file_if_owned,
    restrict_socket_permissions, socket_file_identity, LocalListener, LocalStream,
};
use crate::platform::Signal;

/// Environment the server injects into the launch line.
pub(crate) const SOCKET_ENV_VAR: &str = "ORBIX_DRIVER_SOCKET";
pub(crate) const SERVER_PID_ENV_VAR: &str = "ORBIX_DRIVER_SERVER_PID";
const PANE_ENV_VAR: &str = "ORBIX_PANE_ID";

/// How long the bridge waits for the server to connect, matching the deadline
/// the server gives the handshake; after that nothing is left to talk to.
pub(crate) const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);
/// Longest a socket path may be: the kernel's `sun_path` is 104 bytes on macOS.
pub(crate) const MAX_SOCKET_PATH_BYTES: usize = 100;
const SOCKET_MODE: u32 = 0o600;
const ACCEPT_POLL: Duration = Duration::from_millis(25);
const ADAPTER_STOP_GRACE: Duration = Duration::from_secs(2);

/// What `orbix driver run` was asked to run.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct BridgeOptions {
    pub kind: Agent,
    pub tier: DriverTier,
    pub model: Option<String>,
    pub session: Option<String>,
    pub cwd: Option<PathBuf>,
    /// Everything after `--`: the adapter's own flags.
    pub args: Vec<String>,
}

#[derive(Debug)]
struct Launch {
    socket: PathBuf,
    server_pid: u32,
    pane_id: String,
}

impl Launch {
    /// The server's injections; `Err` explains what is missing or malformed.
    fn from_env() -> Result<Self, String> {
        let socket = std::env::var_os(SOCKET_ENV_VAR)
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .ok_or_else(|| {
                format!("{SOCKET_ENV_VAR} is not set: orbix driver run is started by the server")
            })?;
        if !socket.is_absolute() {
            return Err(format!("{SOCKET_ENV_VAR} must be an absolute path"));
        }
        if socket.as_os_str().len() > MAX_SOCKET_PATH_BYTES {
            return Err(format!(
                "{SOCKET_ENV_VAR} is longer than {MAX_SOCKET_PATH_BYTES} bytes: {}",
                socket.display()
            ));
        }
        let server_pid = std::env::var(SERVER_PID_ENV_VAR)
            .ok()
            .and_then(|value| value.trim().parse::<u32>().ok())
            .filter(|pid| *pid > 0)
            .ok_or_else(|| format!("{SERVER_PID_ENV_VAR} is not a process id"))?;
        let pane_id = std::env::var(PANE_ENV_VAR)
            .ok()
            .filter(|pane| !pane.trim().is_empty())
            .ok_or_else(|| format!("{PANE_ENV_VAR} is not set: the bridge runs inside a pane"))?;
        Ok(Self {
            socket,
            server_pid,
            pane_id: pane_id.trim().to_owned(),
        })
    }
}

/// The control socket file, removed on exit while it is still this bridge's.
struct SocketFile {
    path: PathBuf,
    identity: std::io::Result<crate::ipc::SocketFileIdentity>,
}

impl Drop for SocketFile {
    fn drop(&mut self) {
        if let Ok(identity) = &self.identity {
            let _ = remove_socket_file_if_owned(&self.path, identity);
        }
    }
}

/// Binds the control socket: private to this user, after any stale file of a
/// bridge that is gone.
fn listen(socket: &Path) -> std::io::Result<(LocalListener, SocketFile)> {
    let busy = |path: &Path| format!("another bridge already listens on {}", path.display());
    prepare_socket_path(socket, busy)?;
    let listener = bind_local_listener(socket)?;
    restrict_socket_permissions(socket, SOCKET_MODE)?;
    let identity = socket_file_identity(socket);
    Ok((
        listener,
        SocketFile {
            path: socket.to_path_buf(),
            identity,
        },
    ))
}

/// Waits for the server until `deadline`, then checks that it is the server:
/// the same user, and the pid recorded at start.
fn accept_server(
    listener: &LocalListener,
    deadline: Instant,
    server_pid: u32,
) -> Result<LocalStream, String> {
    listener
        .set_nonblocking(ListenerNonblockingMode::Accept)
        .map_err(|err| format!("cannot poll the control socket: {err}"))?;
    loop {
        match listener.accept() {
            Ok(stream) => {
                listener
                    .set_nonblocking(ListenerNonblockingMode::Neither)
                    .map_err(|err| format!("cannot reset the control socket: {err}"))?;
                return check_server(&stream, server_pid).map(|()| stream);
            }
            Err(err)
                if matches!(
                    err.kind(),
                    std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
                ) =>
            {
                if Instant::now() >= deadline {
                    return Err("the server did not connect".to_owned());
                }
                std::thread::sleep(ACCEPT_POLL);
            }
            Err(err) => return Err(format!("cannot accept the server: {err}")),
        }
    }
}

/// The connection is the server's only when the kernel says its peer is the
/// recorded pid under this user.
fn check_server(stream: &LocalStream, server_pid: u32) -> Result<(), String> {
    let Some(peer) = crate::platform::local_stream_peer_credentials(stream) else {
        return Err("this platform does not report who connected".to_owned());
    };
    if peer.uid != crate::platform::current_uid() {
        return Err(format!("refused a connection from uid {}", peer.uid));
    }
    if peer.pid != server_pid {
        return Err(format!(
            "refused a connection from pid {} (the server is {server_pid})",
            peer.pid
        ));
    }
    Ok(())
}

/// The adapter's argv: the catalog command, the model and session flags the
/// kind documents, then the adapter's own flags.
fn adapter_argv(options: &BridgeOptions) -> Vec<String> {
    let command = match options.tier {
        DriverTier::Acp => crate::driver::acp_command(options.kind),
        DriverTier::Native => crate::driver::native_command(options.kind),
        DriverTier::Pty => None,
    }
    .expect("a structured tier has a catalog command");
    let mut argv: Vec<String> = command.argv.iter().map(|arg| (*arg).to_owned()).collect();
    if options.tier == DriverTier::Native {
        if let Some(model) = &options.model {
            argv.extend(["--model".to_owned(), model.clone()]);
        }
        if let Some(session) = &options.session {
            argv.extend(["--resume".to_owned(), session.clone()]);
        }
    }
    argv.extend(options.args.iter().cloned());
    argv
}

/// Starts the adapter with pipes, in the pane's directory, without the
/// control channel's secrets.
fn spawn_adapter(options: &BridgeOptions, cwd: &Path) -> std::io::Result<Child> {
    let argv = adapter_argv(options);
    let Some((program, args)) = argv.split_first() else {
        return Err(std::io::Error::other("the adapter command is empty"));
    };
    Command::new(program)
        .args(args)
        .current_dir(cwd)
        .env_remove(SOCKET_ENV_VAR)
        .env_remove(SERVER_PID_ENV_VAR)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
}

enum Event {
    /// One line of the adapter's stdout.
    Agent(String),
    /// The adapter's stdout closed.
    AgentClosed,
    /// One line of the adapter's stderr.
    Stderr(String),
    /// The adapter's stderr closed; nothing acts on it.
    StderrClosed,
    /// One line from the control channel.
    Control(String),
    /// The server closed the control channel.
    ControlClosed,
    /// Ctrl-C typed in the pane.
    Interrupt,
}

/// Reads lines from `reader` into `tx` as `wrap`, then sends `done`.
fn pump_lines<R: std::io::Read + Send + 'static>(
    name: &str,
    reader: R,
    tx: mpsc::Sender<Event>,
    wrap: fn(String) -> Event,
    done: fn() -> Event,
) {
    let pump = tx.clone();
    let spawned = crate::thread_spawn::spawn_named(name, move || {
        let mut reader = BufReader::new(reader);
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) => break,
                Ok(_) => {
                    let text = line.trim_end_matches(['\n', '\r']).to_owned();
                    if pump.send(wrap(text)).is_err() {
                        return;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = pump.send(done());
    });
    if let Err(err) = spawned {
        let _ = tx.send(done());
        tracing::debug!(%err, "bridge reader could not start");
    }
}

/// Reads the control channel one bounded line at a time.
fn pump_control(stream: LocalStream, tx: mpsc::Sender<Event>) {
    let pump = tx.clone();
    let spawned = crate::thread_spawn::spawn_named("orbix-driver-ctl", move || {
        let mut reader = BufReader::new(stream);
        loop {
            match control::read_line(&mut reader) {
                Ok(Ok(Some(line))) => {
                    if pump.send(Event::Control(line)).is_err() {
                        return;
                    }
                }
                Ok(Ok(None)) => break,
                // A line over the bound is dropped; the channel stays usable.
                Ok(Err(_)) => continue,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        let _ = pump.send(Event::ControlClosed);
    });
    if let Err(err) = spawned {
        let _ = tx.send(Event::ControlClosed);
        tracing::debug!(%err, "bridge control reader could not start");
    }
}

/// Watches the pane's keyboard for Ctrl-C; with the terminal's signal
/// translation off it is the byte 0x03. Everything else is ignored.
fn pump_interrupts(tx: mpsc::Sender<Event>) {
    let spawned = crate::thread_spawn::spawn_named("orbix-driver-keys", move || {
        use std::io::Read as _;

        let mut stdin = std::io::stdin().lock();
        let mut buffer = [0u8; 64];
        loop {
            match stdin.read(&mut buffer) {
                Ok(0) => return,
                Ok(read) => {
                    if buffer[..read].contains(&0x03) && tx.send(Event::Interrupt).is_err() {
                        return;
                    }
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => return,
            }
        }
    });
    if let Err(err) = spawned {
        tracing::debug!(%err, "bridge keyboard reader could not start");
    }
}

/// Stops the adapter: `Terminate` first so it can clean up, `Kill` if it
/// lingers, then reaps it.
fn stop_adapter(child: &mut Child, exited: bool) {
    if exited {
        let _ = child.wait();
        return;
    }
    let pid = child.id();
    {
        crate::platform::signal_processes(&[pid], Signal::Terminate);
        let deadline = Instant::now() + ADAPTER_STOP_GRACE;
        while Instant::now() < deadline {
            match child.try_wait() {
                Ok(Some(_)) => return,
                Ok(None) => std::thread::sleep(Duration::from_millis(20)),
                Err(_) => break,
            }
        }
        crate::platform::signal_processes(&[pid], Signal::Kill);
    }
    let _ = child.wait();
}

/// The exit code of a failed run; a clean run exits 0.
const FAILED: i32 = 1;

/// Runs the bridge until the server disconnects or the adapter exits.
pub(crate) fn run(options: BridgeOptions) -> i32 {
    let launch = match Launch::from_env() {
        Ok(launch) => launch,
        Err(message) => {
            eprintln!("orbix driver: {message}");
            return 2;
        }
    };
    if options.tier == DriverTier::Pty {
        eprintln!("orbix driver: the pty tier needs no bridge");
        return 2;
    }
    let (listener, _socket_file) = match listen(&launch.socket) {
        Ok(bound) => bound,
        Err(err) => {
            eprintln!(
                "orbix driver: cannot listen on {}: {err}",
                launch.socket.display()
            );
            return FAILED;
        }
    };
    let stream = match accept_server(
        &listener,
        Instant::now() + HANDSHAKE_TIMEOUT,
        launch.server_pid,
    ) {
        Ok(stream) => stream,
        Err(reason) => {
            eprintln!("orbix driver: {reason}");
            return FAILED;
        }
    };
    if let Err(err) = stream.set_send_timeout(Some(Duration::from_secs(2))) {
        tracing::debug!(%err, "bridge control send timeout unavailable");
    }
    // The reader half is taken before the writer owns the stream.
    let reader = match stream.try_clone() {
        Ok(reader) => reader,
        Err(err) => {
            eprintln!("orbix driver: cannot read the control channel: {err}");
            return FAILED;
        }
    };
    let mut control = match ControlWriter::new(stream) {
        Ok(writer) => writer,
        Err(err) => {
            eprintln!("orbix driver: cannot use the control channel: {err}");
            return FAILED;
        }
    };
    let hello = BridgeMessage::Hello {
        pane_id: launch.pane_id.clone(),
        pid: std::process::id(),
        kind: crate::detect::agent_label(options.kind).to_owned(),
        tier: options.tier.as_str().to_owned(),
        protocol: 1,
    };
    if control.send(&hello).is_err() {
        eprintln!("orbix driver: the server closed the control channel");
        return FAILED;
    }

    let cwd = options
        .cwd
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from("/")));
    let mut child = match spawn_adapter(&options, &cwd) {
        Ok(child) => child,
        Err(err) => {
            let _ = control.send(&BridgeMessage::Error {
                code: "adapter_start_failed".into(),
                message: format!("{}: {err}", adapter_argv(&options).join(" ")),
            });
            eprintln!("orbix driver: cannot start the adapter: {err}");
            return FAILED;
        }
    };
    let mut transcript = Transcript::new(std::io::stdout().lock());
    transcript.note(&format!(
        "{} over {}, pid {}",
        crate::detect::agent_label(options.kind),
        options.tier.as_str(),
        child.id()
    ));
    transcript.flush();
    // Ctrl-C reaches the bridge as a byte; when stdin is no terminal the bridge
    // simply has no keyboard.
    let _terminal = crate::platform::TerminalNoSignals::stdin().ok();

    let mut backend: Box<dyn Backend> = match options.tier {
        DriverTier::Acp => Box::new(AcpBackend::new(
            cwd.display().to_string(),
            options.session.clone(),
        )),
        DriverTier::Native => Box::new(NativeBackend::default()),
        DriverTier::Pty => unreachable!("checked above"),
    };
    let (tx, rx) = mpsc::channel::<Event>();
    let mut adapter_in = child.stdin.take().map(BufWriter::new);
    // The conversation opens before anything is read: `initialize` for ACP,
    // nothing for the native tier, which starts its session on the first prompt.
    let mut opening = Vec::new();
    backend.start(&mut opening);
    if write_adapter(&mut adapter_in, &opening).is_err() {
        transcript.error("cannot talk to the adapter");
        stop_adapter(&mut child, false);
        return FAILED;
    }
    pump_lines(
        "orbix-driver-out",
        child.stdout.take().expect("stdout is piped"),
        tx.clone(),
        Event::Agent,
        || Event::AgentClosed,
    );
    pump_lines(
        "orbix-driver-err",
        child.stderr.take().expect("stderr is piped"),
        tx.clone(),
        Event::Stderr,
        || Event::StderrClosed,
    );
    pump_control(reader, tx.clone());
    pump_interrupts(tx.clone());
    // The loop keeps the receiver; every sender now lives in a reader thread,
    // so the last reader ending closes the channel.
    drop(tx);

    let mut state = LoopState::default();
    let exit = loop {
        let Ok(event) = rx.recv() else {
            break Exit::ServerGone;
        };
        match event {
            Event::Agent(line) => {
                let mut out = Vec::new();
                let mut events = Vec::new();
                backend.handle(&line, &mut out, &mut events);
                if write_adapter(&mut adapter_in, &out).is_err() {
                    break Exit::AdapterGone(None);
                }
                let mut failure = None;
                for event in events {
                    if let Some(exit) = apply(event, &mut control, &mut transcript, &mut state) {
                        failure = Some(exit);
                        break;
                    }
                }
                if let Some(exit) = failure {
                    break exit;
                }
            }
            Event::AgentClosed => {
                // The adapter's output ended: it is exiting, and reaping it
                // here, from the thread that owns it, gives its status.
                break Exit::AdapterGone(exit_code(child.wait().ok()));
            }
            Event::Stderr(line) => transcript.stderr(&line),
            Event::StderrClosed => {}
            Event::Control(line) => match serde_json::from_str::<ServerMessage>(&line) {
                Ok(message) => {
                    if let Some(exit) = command(
                        message,
                        &launch.pane_id,
                        backend.as_mut(),
                        &mut adapter_in,
                        &mut control,
                        &mut transcript,
                        &mut state,
                        &mut child,
                    ) {
                        break exit;
                    }
                }
                Err(err) => tracing::debug!(%err, "ignoring an unreadable control message"),
            },
            Event::ControlClosed => break Exit::ServerGone,
            Event::Interrupt => interrupt(
                backend.as_mut(),
                &mut adapter_in,
                &mut control,
                &mut transcript,
                &mut state,
                &mut child,
            ),
        }
        transcript.flush();
    };

    stop_adapter(&mut child, matches!(exit, Exit::AdapterGone(_)));
    match exit {
        Exit::ServerGone => {
            transcript.note("server disconnected; the bridge exits");
            0
        }
        Exit::AdapterGone(code) => {
            // A failure the bridge already reported in full is not reported again.
            if !state.stopped_by_us {
                let _ = control.send(&BridgeMessage::Error {
                    code: "adapter_exited".into(),
                    message: format!("the adapter exited with {}", code.unwrap_or(1)),
                });
            }
            transcript.note(&format!("adapter exited with {}", code.unwrap_or(1)));
            if code == Some(0) {
                0
            } else {
                FAILED
            }
        }
    }
}

/// The exit code of an adapter status, `1` when the kernel reported none.
fn exit_code(status: Option<std::process::ExitStatus>) -> Option<i32> {
    status.and_then(|status| status.code())
}

#[derive(Default)]
struct LoopState {
    ready: bool,
    /// The adapter was stopped on purpose (interrupt, shutdown), so its exit
    /// is not a failure to report.
    stopped_by_us: bool,
    blocked: bool,
}

enum Exit {
    ServerGone,
    AdapterGone(Option<i32>),
}

/// Applies one protocol event to the pane and the server.
fn apply(
    event: AgentEvent,
    control: &mut ControlWriter,
    transcript: &mut Transcript<std::io::StdoutLock<'static>>,
    state: &mut LoopState,
) -> Option<Exit> {
    match event {
        AgentEvent::Session(id) => {
            transcript.note(&format!("session {id}"));
            let _ = control.send(&BridgeMessage::Session { id });
        }
        AgentEvent::Ready => {
            state.ready = true;
            let _ = control.send(&BridgeMessage::State {
                state: BridgeState::Idle,
            });
        }
        AgentEvent::Failed { code, message } => {
            transcript.error(&message);
            let _ = control.send(&BridgeMessage::Error {
                code: code.to_owned(),
                message,
            });
            if !state.ready {
                state.stopped_by_us = true;
                return Some(Exit::AdapterGone(None));
            }
        }
        AgentEvent::Text(text) => transcript.text(&text),
        AgentEvent::Thought(text) => transcript.thought(&text),
        AgentEvent::ToolCall { id, title, status } => transcript.tool(
            &id,
            &title,
            match status {
                ToolStatus::Pending => ToolStatusRender::Pending,
                ToolStatus::Running => ToolStatusRender::Running,
                ToolStatus::Completed => ToolStatusRender::Completed,
                ToolStatus::Failed => ToolStatusRender::Failed,
            },
        ),
        AgentEvent::PermissionRequest {
            request_id,
            title,
            options,
        } => {
            report_permission(request_id, title, options, control, transcript, state);
        }
        AgentEvent::Cost(cost) => {
            let _ = control.send(&BridgeMessage::Cost { cost });
        }
        AgentEvent::TurnEnded { stop_reason } => {
            transcript.turn_end(&stop_reason);
            state.blocked = false;
            let done = matches!(stop_reason.as_str(), "end_turn" | "success");
            let _ = control.send(&BridgeMessage::State {
                state: if done {
                    BridgeState::Done
                } else {
                    BridgeState::Idle
                },
            });
        }
    }
    None
}

/// A permission request reaches the approvals queue and the pane.
fn report_permission(
    request_id: String,
    title: String,
    options: Vec<crate::driver::protocol::PermissionOption>,
    control: &mut ControlWriter,
    transcript: &mut Transcript<std::io::StdoutLock<'static>>,
    state: &mut LoopState,
) {
    state.blocked = true;
    let _ = control.send(&BridgeMessage::State {
        state: BridgeState::Blocked,
    });
    let labels: Vec<(usize, &str)> = options
        .iter()
        .enumerate()
        .map(|(index, option)| (index + 1, option.label.as_str()))
        .collect();
    transcript.permission(&title, &labels);
    let _ = control.send(&BridgeMessage::Permission {
        request_id,
        summary: title,
        options: options
            .into_iter()
            .map(|option| DriverPermissionOption {
                id: option.id,
                label: option.label,
                kind: option.kind,
            })
            .collect(),
    });
}

/// Handles one control message from the server.
#[allow(clippy::too_many_arguments)]
fn command(
    message: ServerMessage,
    pane_id: &str,
    backend: &mut dyn Backend,
    adapter_in: &mut Option<BufWriter<std::process::ChildStdin>>,
    control: &mut ControlWriter,
    transcript: &mut Transcript<std::io::StdoutLock<'static>>,
    state: &mut LoopState,
    child: &mut Child,
) -> Option<Exit> {
    let mut out = Vec::new();
    match message {
        ServerMessage::Ping { pane_id: named } => {
            if named != pane_id {
                transcript.error(&format!(
                    "the server named pane {named}; this bridge runs pane {pane_id}"
                ));
                return Some(Exit::ServerGone);
            }
            let _ = control.send(&BridgeMessage::Pong {
                pane_id: pane_id.to_owned(),
            });
        }
        ServerMessage::Prompt { text } => {
            if text.is_empty() || text.len() > control::MAX_PROMPT_BYTES {
                let _ = control.send(&BridgeMessage::Error {
                    code: "invalid_prompt".into(),
                    message: "a prompt must not be empty or exceed 256 KiB".into(),
                });
                return None;
            }
            transcript.prompt(&text);
            backend.prompt(&text, &mut out);
            if backend.is_ready() && backend.is_working() {
                let _ = control.send(&BridgeMessage::State {
                    state: BridgeState::Working,
                });
            }
        }
        ServerMessage::Permission {
            request_id,
            option_id,
        } => {
            backend.permission(&request_id, Some(&option_id), &mut out);
            let label = backend
                .open_permission()
                .and_then(|event| match event {
                    AgentEvent::PermissionRequest { options, .. } => options
                        .into_iter()
                        .find(|option| option.id == option_id)
                        .map(|option| option.label),
                    _ => None,
                })
                .unwrap_or(option_id);
            transcript.answered(&label);
            state.blocked = false;
            let _ = control.send(&BridgeMessage::State {
                state: BridgeState::Working,
            });
            // The adapter may have queued a second request behind the first.
            if let Some(AgentEvent::PermissionRequest {
                request_id,
                title,
                options,
            }) = backend.open_permission()
            {
                report_permission(request_id, title, options, control, transcript, state);
            }
        }
        ServerMessage::Interrupt => {
            interrupt(backend, adapter_in, control, transcript, state, child);
            return None;
        }
    }
    if write_adapter(adapter_in, &out).is_err() {
        return Some(Exit::AdapterGone(None));
    }
    None
}

/// Cancels the turn in progress, from the server or from Ctrl-C in the pane.
fn interrupt(
    backend: &mut dyn Backend,
    adapter_in: &mut Option<BufWriter<std::process::ChildStdin>>,
    control: &mut ControlWriter,
    transcript: &mut Transcript<std::io::StdoutLock<'static>>,
    state: &mut LoopState,
    child: &mut Child,
) {
    if !backend.is_working() && !state.blocked {
        transcript.note("nothing to interrupt");
        return;
    }
    let mut out = Vec::new();
    backend.interrupt(&mut out);
    transcript.note("interrupting");
    if write_adapter(adapter_in, &out).is_err() {
        return;
    }
    if out.is_empty() {
        // The protocol has no cancel (the native tier): the run itself ends,
        // and the bridge reports the turn as cancelled.
        state.stopped_by_us = true;
        stop_adapter(child, false);
        transcript.turn_end("cancelled");
        state.blocked = false;
        let _ = control.send(&BridgeMessage::State {
            state: BridgeState::Idle,
        });
        // The adapter is gone; nothing can take another prompt.
        let _ = control.send(&BridgeMessage::Error {
            code: "adapter_stopped".into(),
            message: "the adapter was stopped by an interrupt; start the agent again to continue"
                .into(),
        });
    }
}

fn write_adapter(
    adapter_in: &mut Option<BufWriter<std::process::ChildStdin>>,
    lines: &[String],
) -> std::io::Result<()> {
    let Some(stdin) = adapter_in else {
        return Err(std::io::Error::other("the adapter's stdin is closed"));
    };
    for line in lines {
        stdin.write_all(line.as_bytes())?;
    }
    stdin.flush()
}

/// The server side of the control channel, as the bridge writes it.
struct ControlWriter {
    stream: LocalStream,
}

impl ControlWriter {
    fn new(stream: LocalStream) -> std::io::Result<Self> {
        stream.set_nonblocking(false)?;
        Ok(Self { stream })
    }

    fn send(&mut self, message: &BridgeMessage) -> std::io::Result<()> {
        let mut line = serde_json::to_string(message).map_err(std::io::Error::other)?;
        line.push('\n');
        self.stream.write_all(line.as_bytes())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn launch_reads_the_server_injections() {
        // Environment is process-global; this test is the only one touching it.
        std::env::set_var(SOCKET_ENV_VAR, "/tmp/orbix-driver-test.sock");
        std::env::set_var(SERVER_PID_ENV_VAR, "42");
        std::env::set_var(PANE_ENV_VAR, "w1:p2");
        let launch = Launch::from_env().unwrap();
        assert_eq!(launch.server_pid, 42);
        assert_eq!(launch.pane_id, "w1:p2");
        std::env::set_var(SERVER_PID_ENV_VAR, "zero");
        assert!(Launch::from_env().unwrap_err().contains(SERVER_PID_ENV_VAR));
        std::env::set_var(SOCKET_ENV_VAR, "relative/path");
        assert!(Launch::from_env().unwrap_err().contains("absolute"));
        std::env::remove_var(SOCKET_ENV_VAR);
        std::env::remove_var(SERVER_PID_ENV_VAR);
        std::env::remove_var(PANE_ENV_VAR);
    }

    #[test]
    fn adapter_argv_follows_the_catalog_and_the_kind_flags() {
        let options = BridgeOptions {
            kind: Agent::Claude,
            tier: DriverTier::Native,
            model: Some("sonnet".into()),
            session: Some("s-1".into()),
            cwd: None,
            args: vec!["--allowedTools".into(), "Read".into()],
        };
        assert_eq!(
            adapter_argv(&options),
            vec![
                "claude",
                "-p",
                "--output-format",
                "stream-json",
                "--input-format",
                "stream-json",
                "--verbose",
                "--model",
                "sonnet",
                "--resume",
                "s-1",
                "--allowedTools",
                "Read"
            ]
        );
        let options = BridgeOptions {
            tier: DriverTier::Acp,
            model: Some("sonnet".into()),
            args: vec!["--debug".into()],
            ..options
        };
        assert_eq!(
            adapter_argv(&options),
            vec![
                "npx",
                "-y",
                "@agentclientprotocol/claude-agent-acp",
                "--debug"
            ]
        );
    }

    #[cfg(unix)]
    #[test]
    fn listen_binds_a_private_socket_and_removes_a_stale_one() {
        let dir = std::env::temp_dir().join(format!("orbix-driver-listen-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("pane.sock");
        let (listener, file) = listen(&socket).unwrap();
        drop(listener);
        drop(file);
        assert!(!socket.exists(), "the socket file goes with its bridge");
        std::fs::write(&socket, "stale").unwrap();
        let (_listener, _file) = listen(&socket).unwrap();
        let mode = std::fs::metadata(&socket).unwrap();
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(mode.permissions().mode() & 0o777, SOCKET_MODE);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn only_the_recorded_server_is_accepted() {
        use crate::ipc::connect_local_stream;
        use crate::platform::PeerCredentials;
        let dir = std::env::temp_dir().join(format!("orbix-driver-peer-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("pane.sock");
        let (listener, file) = listen(&socket).unwrap();
        let deadline = Instant::now() + Duration::from_secs(5);
        let accepted = std::sync::Arc::new(std::sync::Mutex::new(None));
        let writer = std::sync::Arc::clone(&accepted);
        std::thread::spawn(move || {
            if let Ok(stream) = connect_local_stream(&socket) {
                *writer.lock().unwrap() = Some(stream);
            }
        });
        let stream = accept_server(&listener, deadline, std::process::id()).unwrap();
        // The peer is this test process: the recorded pid and uid.
        assert_eq!(
            crate::platform::local_stream_peer_credentials(&stream),
            Some(PeerCredentials {
                pid: std::process::id(),
                uid: crate::platform::current_uid()
            })
        );
        assert!(check_server(&stream, std::process::id()).is_ok());
        let other = check_server(&stream, std::process::id() + 1).unwrap_err();
        assert!(other.contains("refused a connection from pid"), "{other}");
        drop(accepted);
        drop(listener);
        drop(file);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
