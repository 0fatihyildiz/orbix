//! The server side of the control channel (Unix only): the [`DriverHub`]
//! holds one link per structured-driver pane, starts the thread that connects
//! to each pane's bridge, checks the bridge's `hello`, and carries the
//! bridge's events into the app loop as [`AppEvent::DriverEvent`]s.
//!
//! A link is only ever the bridge of the pane it was launched for: its first
//! message must be the `hello` that names the pane, the kind, and the tier,
//! whose pid is the peer pid the kernel reports, run under this user, and
//! standing in the pane's foreground job. The api layer waits on a launch's
//! handshake with [`DriverHub::wait_handshake`]; nothing else blocks. A launch
//! has one deadline, from the typed line, for connecting and for the
//! handshake: a bridge that is still slow when the api layer gives up on it
//! never becomes a link, even if it finishes its handshake late.

use std::collections::HashMap;
use std::io::{BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use interprocess::local_socket::traits::Stream as _;
use interprocess::TryClone as _;

use crate::detect::Agent;
use crate::driver::control::{self, BridgeMessage, DriverEvent, ServerMessage};
use crate::driver::{DriverTier, HANDSHAKE_TIMEOUT};
use crate::events::AppEvent;
use crate::ipc::{connect_local_stream, LocalStream};
use crate::layout::PaneId;
use crate::terminal::TerminalId;

const CONNECT_POLL: Duration = Duration::from_millis(25);
const SEND_TIMEOUT: Duration = Duration::from_secs(2);

/// `<state_dir>/drivers/<session>`: the control sockets of one server, named
/// per pane, private to this user.
pub(crate) fn drivers_dir() -> PathBuf {
    use std::hash::{Hash, Hasher};

    let session = crate::session::explicit_session_requested()
        .then(crate::session::active_name)
        .flatten();
    // A Unix socket path is bounded, so the per-server key stays short: the
    // session name, else eight hex digits of the overridden socket path.
    let key = match (
        session.as_deref(),
        std::env::var(crate::api::SOCKET_PATH_ENV_VAR).ok(),
    ) {
        (Some(name), _) => name.to_owned(),
        (None, Some(path)) => {
            let mut hasher = std::collections::hash_map::DefaultHasher::new();
            path.hash(&mut hasher);
            format!("s-{:08x}", hasher.finish() as u32)
        }
        (None, None) => "default".to_owned(),
    };
    crate::config::state_dir().join("drivers").join(key)
}

/// The control socket of one pane, named for its public pane id.
pub(crate) fn socket_path_for(drivers_dir: &Path, public_pane_id: &str) -> PathBuf {
    drivers_dir.join(format!("{}.sock", public_pane_id.replace(':', "-")))
}

/// What a launch tells the hub about the pane it typed the bridge into.
#[derive(Debug, Clone)]
pub(crate) struct DriverLaunch {
    pub terminal_id: TerminalId,
    pub pane_id: PaneId,
    /// The pane's public id, which the bridge echoes in its `hello`.
    pub public_pane_id: String,
    pub kind: Agent,
    pub tier: DriverTier,
    pub socket: PathBuf,
    /// The pane's shell: the bridge must stand in its foreground job.
    pub shell_pid: Option<u32>,
    pub event_tx: tokio::sync::mpsc::Sender<AppEvent>,
}

/// How a launch's handshake ended.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum HandshakeOutcome {
    /// The bridge reported its first state: the adapter's session exists.
    Ready,
    Failed {
        code: String,
        message: String,
    },
}

#[derive(Debug, Default)]
struct Handshake {
    outcome: Mutex<Option<HandshakeOutcome>>,
    done: Condvar,
}

impl Handshake {
    /// Records `outcome` and wakes the api layer, unless the launch already
    /// ended another way; `false` when it did.
    fn finish(&self, outcome: HandshakeOutcome) -> bool {
        let mut slot = self
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if slot.is_some() {
            return false;
        }
        *slot = Some(outcome);
        drop(slot);
        self.done.notify_all();
        true
    }
}

/// A launch whose handshake the api layer may still be waiting on.
struct PendingLaunch {
    handshake: Arc<Handshake>,
    pane_id: PaneId,
    terminal_id: TerminalId,
    event_tx: tokio::sync::mpsc::Sender<AppEvent>,
}

/// A live control channel: the bridge of one pane.
struct DriverLink {
    pane_id: PaneId,
    terminal_id: TerminalId,
    stream: LocalStream,
    event_tx: tokio::sync::mpsc::Sender<AppEvent>,
}

/// Keyed by terminal id, so the api layer can name a pane by the id it answers with.
#[derive(Default)]
struct HubState {
    links: HashMap<String, DriverLink>,
    handshakes: HashMap<String, PendingLaunch>,
}

#[derive(Clone, Default)]
pub(crate) struct DriverHub {
    state: Arc<Mutex<HubState>>,
}

impl DriverHub {
    fn lock(&self) -> std::sync::MutexGuard<'_, HubState> {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Starts the link thread for a pane whose launch line was just typed.
    /// The thread connects to the bridge, checks it, and reports from then on.
    pub(crate) fn launch(&self, launch: DriverLaunch) -> std::io::Result<()> {
        let handshake = Arc::new(Handshake::default());
        // One deadline for the whole launch, counted from the typed line: the
        // api layer waits the same span from its own, later start, so a slow
        // bridge fails here, releases its pane, and only then times out there.
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
        let terminal_id = launch.terminal_id.as_str().to_owned();
        self.lock().handshakes.insert(
            terminal_id.clone(),
            PendingLaunch {
                handshake: Arc::clone(&handshake),
                pane_id: launch.pane_id,
                terminal_id: launch.terminal_id.clone(),
                event_tx: launch.event_tx.clone(),
            },
        );
        let hub = self.clone();
        let spawned = crate::thread_spawn::spawn_named("orbix-driver-link", move || {
            hub.link(launch, handshake, deadline);
        });
        if let Err(err) = spawned {
            self.lock().handshakes.remove(&terminal_id);
            return Err(err);
        }
        Ok(())
    }

    /// Blocks until the launch's handshake ends or `deadline` passes.
    pub(crate) fn wait_handshake(
        &self,
        terminal_id: &str,
        deadline: Instant,
    ) -> Option<HandshakeOutcome> {
        let handshake = self
            .lock()
            .handshakes
            .get(terminal_id)
            .map(|pending| Arc::clone(&pending.handshake))?;
        let mut slot = handshake
            .outcome
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        while slot.is_none() {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return None;
            }
            let (guarded, _) = handshake
                .done
                .wait_timeout(slot, remaining)
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            slot = guarded;
        }
        slot.clone()
    }

    /// Ends a launch whose handshake did not finish in time. The launch counts
    /// as failed, its link (connected, or still connecting) is closed so the
    /// bridge exits, and the pane is told the launch never came up, which
    /// releases it for the terminal fallback of `auto`.
    pub(crate) fn abandon(&self, terminal_id: &str, code: &str, message: &str) {
        let (link, pending) = {
            let mut state = self.lock();
            (
                state.links.remove(terminal_id),
                state.handshakes.remove(terminal_id),
            )
        };
        let (pane_id, terminal_id, event_tx) = match (pending, link) {
            (Some(pending), _) => {
                pending.handshake.finish(HandshakeOutcome::Failed {
                    code: code.to_owned(),
                    message: message.to_owned(),
                });
                (pending.pane_id, pending.terminal_id, pending.event_tx)
            }
            // A link that became ready just before this call: it closes, and
            // the launch still counts as failed.
            (None, Some(link)) => (link.pane_id, link.terminal_id, link.event_tx),
            (None, None) => return,
        };
        let _ = event_tx.blocking_send(AppEvent::DriverEvent {
            pane_id,
            terminal_id,
            event: DriverEvent::Closed {
                after_ready: false,
                reason: Some(format!("{code}: {message}")),
            },
        });
    }

    /// Sends one message to the pane's bridge.
    pub(crate) fn send(&self, terminal_id: &str, message: &ServerMessage) -> Result<(), String> {
        let mut line = serde_json::to_string(message).map_err(|err| err.to_string())?;
        line.push('\n');
        let mut state = self.lock();
        let Some(link) = state.links.get_mut(terminal_id) else {
            return Err("the agent's driver bridge is not connected".to_owned());
        };
        link.stream
            .write_all(line.as_bytes())
            .and_then(|()| link.stream.flush())
            .map_err(|err| format!("the driver bridge did not take the message: {err}"))
    }

    /// The link thread: connect, check the bridge, then carry its events.
    fn link(&self, launch: DriverLaunch, handshake: Arc<Handshake>, deadline: Instant) {
        let DriverLaunch {
            terminal_id,
            pane_id,
            public_pane_id,
            kind,
            tier,
            socket,
            shell_pid,
            event_tx,
        } = launch;
        // Only the first end of the launch tells the pane: an abandoned launch
        // was already reported, and a second report would land on the terminal
        // agent that took the pane over.
        let fail = |hub: &DriverHub, code: &str, message: String| {
            if handshake.finish(HandshakeOutcome::Failed {
                code: code.to_owned(),
                message: message.clone(),
            }) {
                let _ = event_tx.blocking_send(AppEvent::DriverEvent {
                    pane_id,
                    terminal_id: terminal_id.clone(),
                    event: DriverEvent::Closed {
                        after_ready: false,
                        reason: Some(format!("{code}: {message}")),
                    },
                });
            }
            hub.lock().handshakes.remove(terminal_id.as_str());
        };
        let stream = match self.connect(&socket, deadline) {
            Ok(stream) => stream,
            Err(message) => return fail(self, "driver_handshake_failed", message),
        };
        let Some(peer) = crate::platform::local_stream_peer_credentials(&stream) else {
            return fail(
                self,
                "driver_handshake_failed",
                "this platform does not report who connected".to_owned(),
            );
        };
        if peer.uid != crate::platform::current_uid() {
            return fail(
                self,
                "driver_handshake_failed",
                format!("refused a bridge under uid {}", peer.uid),
            );
        }
        if shell_pid.is_some_and(|shell_pid| {
            crate::platform::foreground_job(shell_pid)
                .is_some_and(|job| !job.processes.iter().any(|process| process.pid == peer.pid))
        }) {
            return fail(
                self,
                "driver_handshake_failed",
                format!("refused a bridge (pid {}) outside the pane", peer.pid),
            );
        }
        if stream.set_send_timeout(Some(SEND_TIMEOUT)).is_err() {
            return fail(
                self,
                "driver_handshake_failed",
                "cannot bound writes to the bridge".to_owned(),
            );
        }
        let reader = match stream.try_clone() {
            Ok(reader) => reader,
            Err(err) => {
                return fail(
                    self,
                    "driver_handshake_failed",
                    format!("cannot read the bridge: {err}"),
                )
            }
        };
        let mut link = DriverLink {
            pane_id,
            terminal_id: terminal_id.clone(),
            stream,
            event_tx: event_tx.clone(),
        };
        if let Err((code, message)) = self.handshake(
            &mut link,
            &reader,
            &terminal_id,
            &public_pane_id,
            kind,
            tier,
            peer.pid,
            deadline,
            &event_tx,
        ) {
            return fail(self, &code, message);
        }
        // The launch may have been abandoned while the bridge was slow. Only
        // one lock hold decides: a launch still pending becomes a link, and
        // anything else is closed, so the bridge exits instead of serving a
        // pane the api layer already gave up on.
        {
            let mut state = self.lock();
            if state.handshakes.remove(terminal_id.as_str()).is_none() {
                tracing::debug!(
                    terminal = %terminal_id,
                    "refused a driver bridge whose launch was abandoned"
                );
                return;
            }
            state.links.insert(terminal_id.as_str().to_owned(), link);
        }
        let _ = event_tx.blocking_send(AppEvent::DriverEvent {
            pane_id,
            terminal_id: terminal_id.clone(),
            event: DriverEvent::Connected {
                bridge_pid: peer.pid,
            },
        });
        handshake.finish(HandshakeOutcome::Ready);
        self.pump(&terminal_id, pane_id, reader, event_tx);
    }

    /// Connects to the pane's bridge before `deadline`, trying until it listens.
    fn connect(&self, socket: &Path, deadline: Instant) -> Result<LocalStream, String> {
        loop {
            match connect_local_stream(socket) {
                Ok(stream) => return Ok(stream),
                Err(_) if Instant::now() < deadline => std::thread::sleep(CONNECT_POLL),
                Err(err) => {
                    return Err(format!(
                        "the bridge did not start listening on {}: {err}",
                        socket.display()
                    ))
                }
            }
        }
    }

    /// Reads the bridge's `hello` and its first state within `deadline`. The
    /// `hello` comes first: any other report before it ends the launch.
    #[allow(clippy::too_many_arguments)]
    fn handshake(
        &self,
        link: &mut DriverLink,
        reader: &LocalStream,
        terminal_id: &TerminalId,
        public_pane_id: &str,
        kind: Agent,
        tier: DriverTier,
        peer_pid: u32,
        deadline: Instant,
        event_tx: &tokio::sync::mpsc::Sender<AppEvent>,
    ) -> Result<(), (String, String)> {
        let mut reader = BufReader::new(reader);
        let refused = |message: String| ("driver_handshake_failed".to_owned(), message);
        let mut hello_seen = false;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() || link.stream.set_recv_timeout(Some(remaining)).is_err() {
                return Err(refused(
                    "the driver bridge did not finish its handshake in time".to_owned(),
                ));
            }
            let line = match control::read_line(&mut reader) {
                Ok(Ok(Some(line))) => line,
                Ok(Ok(None)) => {
                    return Err(refused(
                        "the driver bridge closed its channel before its first state".to_owned(),
                    ))
                }
                Ok(Err(_)) => continue,
                Err(err) => {
                    return Err(refused(format!(
                        "the driver bridge closed its channel: {err}"
                    )))
                }
            };
            let message = match decode(&line) {
                Ok(message) => message,
                Err(message) => return Err(refused(message)),
            };
            match message {
                BridgeMessage::Hello {
                    pane_id,
                    pid,
                    kind: reported_kind,
                    tier: reported_tier,
                    ..
                } => {
                    let expected_kind = crate::detect::agent_label(kind);
                    if hello_seen {
                        return Err(refused(
                            "the driver bridge introduced itself twice".to_owned(),
                        ));
                    }
                    if pane_id != public_pane_id
                        || pid != peer_pid
                        || reported_kind != expected_kind
                        || reported_tier != tier.as_str()
                    {
                        return Err(refused(format!(
                            "the bridge identified itself as {reported_kind} over {reported_tier} for pane {pane_id} (pid {pid}), not as this pane's bridge"
                        )));
                    }
                    hello_seen = true;
                }
                // The bridge reports before it is asked anything: a state
                // means the adapter's session exists, an error ends the launch,
                // and anything else it says on the way up (its session id,
                // cost) reaches the app like every later report.
                BridgeMessage::Error { code, message } => {
                    return Err(refused(format!("{code}: {message}")));
                }
                reported => {
                    if !hello_seen {
                        return Err(refused(
                            "the driver bridge reported before its hello: its first message must name the pane it was launched for".to_owned(),
                        ));
                    }
                    let Some(event) = event_of(reported) else {
                        continue;
                    };
                    let ready = matches!(event, DriverEvent::State(_));
                    let _ = event_tx.blocking_send(AppEvent::DriverEvent {
                        pane_id: link.pane_id,
                        terminal_id: terminal_id.clone(),
                        event,
                    });
                    if ready {
                        return Ok(());
                    }
                }
            }
        }
    }

    /// Carries the bridge's events to the app until its channel closes.
    fn pump(
        &self,
        terminal_id: &TerminalId,
        pane_id: PaneId,
        reader: LocalStream,
        event_tx: tokio::sync::mpsc::Sender<AppEvent>,
    ) {
        let _ = reader.set_recv_timeout(None);
        let mut reader = BufReader::new(reader);
        loop {
            let line = match control::read_line(&mut reader) {
                Ok(Ok(Some(line))) => line,
                Ok(Ok(None)) => break,
                Ok(Err(_)) => {
                    tracing::warn!(
                        terminal = %terminal_id,
                        "dropped an over-long line from a driver bridge"
                    );
                    continue;
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let message = match decode(&line) {
                Ok(message) => message,
                Err(err) => {
                    // A refused permission request leaves the agent blocked
                    // with nothing in `approvals list`; this line is its trace.
                    tracing::warn!(
                        terminal = %terminal_id,
                        %err,
                        "ignored a line from a driver bridge"
                    );
                    continue;
                }
            };
            let Some(event) = event_of(message) else {
                continue;
            };
            if event_tx
                .blocking_send(AppEvent::DriverEvent {
                    pane_id,
                    terminal_id: terminal_id.clone(),
                    event,
                })
                .is_err()
            {
                return;
            }
        }
        self.lock().links.remove(terminal_id.as_str());
        let _ = event_tx.blocking_send(AppEvent::DriverEvent {
            pane_id,
            terminal_id: terminal_id.clone(),
            event: DriverEvent::Closed {
                after_ready: true,
                reason: None,
            },
        });
    }
}

/// The app-loop event a bridge report carries; `None` for the messages the
/// app does not act on (its identity and liveness answers).
fn event_of(message: BridgeMessage) -> Option<DriverEvent> {
    Some(match message {
        BridgeMessage::State { state } => DriverEvent::State(state.agent_state()),
        BridgeMessage::Permission {
            request_id,
            summary,
            options,
        } => DriverEvent::Permission {
            request_id,
            summary,
            options,
        },
        BridgeMessage::Session { id } => DriverEvent::Session { id },
        BridgeMessage::Cost { cost } => DriverEvent::Cost(cost),
        BridgeMessage::Error { code, message } => {
            tracing::warn!(code, "driver bridge error: {message}");
            DriverEvent::Failed { code, message }
        }
        BridgeMessage::Hello { .. } | BridgeMessage::Pong { .. } => return None,
    })
}

/// Decodes and bounds-checks one bridge line.
fn decode(line: &str) -> Result<BridgeMessage, String> {
    let message: BridgeMessage =
        serde_json::from_str(line).map_err(|err| format!("unreadable bridge message: {err}"))?;
    control::validate_incoming(message)
        .map_err(|_| "a bridge message outside the server's bounds".to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::driver::control::BridgeState;

    #[test]
    fn decoding_bounds_bridge_messages() {
        assert!(decode("not json").is_err());
        assert!(decode(r#"{"type":"session","id":"bad\nid"}"#).is_err());
        let ready = decode(r#"{"type":"state","state":"working"}"#).unwrap();
        assert!(matches!(
            ready,
            BridgeMessage::State {
                state: BridgeState::Working
            }
        ));
    }

    /// A fake bridge on a private socket: it accepts the server, writes each
    /// line of `lines` after the delay before it, and closes.
    #[cfg(unix)]
    fn fake_bridge(lines: Vec<(Duration, String)>) -> (PathBuf, std::thread::JoinHandle<()>) {
        use interprocess::local_socket::traits::Listener as _;

        let dir = std::env::temp_dir().join(format!(
            "orbix-driver-hub-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|elapsed| elapsed.as_nanos())
                .unwrap_or_default()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("pane.sock");
        let listener = crate::ipc::bind_local_listener(&socket).unwrap();
        let handle = std::thread::spawn(move || {
            let mut stream = listener.accept().unwrap();
            for (delay, line) in lines {
                std::thread::sleep(delay);
                if stream.write_all(format!("{line}\n").as_bytes()).is_err() {
                    break;
                }
            }
            drop(stream);
            let _ = std::fs::remove_dir_all(&dir);
        });
        (socket, handle)
    }

    /// The `hello` of a correct bridge for the pane `w1:p2`, run by this process.
    #[cfg(unix)]
    fn hello() -> String {
        format!(
            r#"{{"type":"hello","pane_id":"w1:p2","pid":{},"kind":"claude","tier":"acp","protocol":1}}"#,
            std::process::id()
        )
    }

    #[cfg(unix)]
    const IDLE: &str = r#"{"type":"state","state":"idle"}"#;

    /// Launches a link against a fake bridge that says `lines`, as the pane
    /// `w1:p2` running claude over ACP.
    #[cfg(unix)]
    fn launch(
        lines: Vec<(Duration, String)>,
    ) -> (
        DriverHub,
        TerminalId,
        tokio::sync::mpsc::Receiver<AppEvent>,
        std::thread::JoinHandle<()>,
    ) {
        let (socket, bridge) = fake_bridge(lines);
        let (event_tx, rx) = tokio::sync::mpsc::channel(16);
        let hub = DriverHub::default();
        let terminal_id = TerminalId::alloc();
        hub.launch(DriverLaunch {
            terminal_id: terminal_id.clone(),
            pane_id: PaneId::alloc(),
            public_pane_id: "w1:p2".into(),
            kind: Agent::Claude,
            tier: DriverTier::Acp,
            socket,
            shell_pid: None,
            event_tx,
        })
        .unwrap();
        (hub, terminal_id, rx, bridge)
    }

    #[cfg(unix)]
    fn soon() -> Instant {
        Instant::now() + Duration::from_secs(5)
    }

    #[cfg(unix)]
    fn ping(hub: &DriverHub, terminal_id: &str) -> Result<(), String> {
        hub.send(
            terminal_id,
            &ServerMessage::Ping {
                pane_id: "w1:p2".into(),
            },
        )
    }

    #[cfg(unix)]
    #[test]
    fn a_bridge_that_reports_before_its_hello_ends_its_launch() {
        let early_state = r#"{"type":"state","state":"working"}"#;
        let (hub, terminal_id, mut rx, bridge) = launch(vec![
            (Duration::ZERO, early_state.to_owned()),
            (Duration::from_millis(100), hello()),
            (Duration::ZERO, early_state.to_owned()),
        ]);
        let outcome = hub.wait_handshake(terminal_id.as_str(), soon()).unwrap();
        let HandshakeOutcome::Failed { code, message } = outcome else {
            panic!("a state before the hello must not complete the handshake");
        };
        assert_eq!(code, "driver_handshake_failed");
        assert!(message.contains("before its hello"), "{message}");
        // The pane hears the launch fail and nothing else: no link, no `Connected`.
        match rx.blocking_recv() {
            Some(AppEvent::DriverEvent {
                terminal_id: reported,
                event:
                    DriverEvent::Closed {
                        after_ready: false,
                        reason: Some(reason),
                    },
                ..
            }) => {
                assert_eq!(reported, terminal_id);
                assert!(
                    reason.starts_with("driver_handshake_failed: ")
                        && reason.contains("before its hello"),
                    "{reason}"
                )
            }
            _ => panic!("the launch failure must reach the pane first"),
        }
        assert!(rx.try_recv().is_err(), "no link means no `Connected`");
        assert!(ping(&hub, terminal_id.as_str()).is_err());
        bridge.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn hello_then_state_makes_a_link() {
        let (hub, terminal_id, mut rx, bridge) = launch(vec![
            (Duration::ZERO, hello()),
            (Duration::ZERO, IDLE.to_owned()),
        ]);
        assert_eq!(
            hub.wait_handshake(terminal_id.as_str(), soon()),
            Some(HandshakeOutcome::Ready)
        );
        // The bridge's first state reaches the app, then the connection.
        for expected in ["state", "connected"] {
            match rx.blocking_recv() {
                Some(AppEvent::DriverEvent {
                    event: DriverEvent::State(_),
                    ..
                }) if expected == "state" => {}
                Some(AppEvent::DriverEvent {
                    event: DriverEvent::Connected { .. },
                    ..
                }) if expected == "connected" => {}
                _ => panic!("expected the bridge's {expected} report next"),
            }
        }
        // The bridge closes: the link ends with `after_ready`, as a crash does.
        assert!(matches!(
            rx.blocking_recv(),
            Some(AppEvent::DriverEvent {
                event: DriverEvent::Closed {
                    after_ready: true,
                    ..
                },
                ..
            })
        ));
        bridge.join().unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn a_late_bridge_never_becomes_a_link_once_its_launch_was_abandoned() {
        let (hub, terminal_id, mut rx, bridge) = launch(vec![
            (Duration::from_millis(300), hello()),
            (Duration::ZERO, IDLE.to_owned()),
        ]);
        // The api layer's wait runs out while the bridge is still slow, so it
        // gives the launch up.
        let message = "the driver bridge did not finish its handshake in time";
        assert_eq!(
            hub.wait_handshake(
                terminal_id.as_str(),
                Instant::now() + Duration::from_millis(50)
            ),
            None
        );
        hub.abandon(terminal_id.as_str(), "driver_handshake_failed", message);
        match rx.blocking_recv() {
            Some(AppEvent::DriverEvent {
                event:
                    DriverEvent::Closed {
                        after_ready: false,
                        reason: Some(reason),
                    },
                ..
            }) => assert!(reason.contains(message), "{reason}"),
            _ => panic!("the pane must hear the launch fail at once"),
        }
        assert!(ping(&hub, terminal_id.as_str()).is_err());
        // The bridge finishes its handshake late; the link thread has read it
        // by now and must have refused it.
        bridge.join().unwrap();
        std::thread::sleep(Duration::from_millis(200));
        assert!(ping(&hub, terminal_id.as_str()).is_err());
        while let Ok(AppEvent::DriverEvent { event, .. }) = rx.try_recv() {
            assert!(
                !matches!(event, DriverEvent::Connected { .. }),
                "an abandoned launch must not report a connection"
            );
        }
    }

    #[cfg(unix)]
    #[test]
    fn connecting_stops_at_the_launch_deadline() {
        let hub = DriverHub::default();
        let started = Instant::now();
        let missing = std::env::temp_dir().join("orbix-driver-hub-missing.sock");
        assert!(hub
            .connect(&missing, started)
            .unwrap_err()
            .contains("did not start listening"));
        assert!(started.elapsed() < Duration::from_secs(1));
    }
}
