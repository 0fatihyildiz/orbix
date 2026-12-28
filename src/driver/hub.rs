//! The server side of the control channel (Unix only): the [`DriverHub`]
//! holds one link per structured-driver pane, starts the thread that connects
//! to each pane's bridge, checks the bridge's `hello`, and carries the
//! bridge's events into the app loop as [`AppEvent::DriverEvent`]s.
//!
//! A link is only ever the bridge of the pane it was launched for: the peer
//! pid the kernel reports must be the `hello` pid, run under this user, and
//! stand in the pane's foreground job. The api layer waits on a launch's
//! handshake with [`DriverHub::wait_handshake`]; nothing else blocks.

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
    fn finish(&self, outcome: HandshakeOutcome) {
        if let Ok(mut slot) = self.outcome.lock() {
            slot.get_or_insert(outcome);
        }
        self.done.notify_all();
    }
}

/// A live control channel: the bridge of one pane.
struct DriverLink {
    pane_id: PaneId,
    stream: LocalStream,
}

/// Keyed by terminal id, so the api layer can name a pane by the id it answers with.
#[derive(Default)]
struct HubState {
    links: HashMap<String, DriverLink>,
    handshakes: HashMap<String, Arc<Handshake>>,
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
        let terminal_id = launch.terminal_id.as_str().to_owned();
        self.lock()
            .handshakes
            .insert(terminal_id.clone(), Arc::clone(&handshake));
        let hub = self.clone();
        let spawned = crate::thread_spawn::spawn_named("orbix-driver-link", move || {
            hub.link(launch, handshake);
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
        let handshake = self.lock().handshakes.get(terminal_id).cloned()?;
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

    /// Ends a launch whose handshake did not finish in time: the link closes,
    /// which makes the bridge exit, and the launch counts as failed.
    pub(crate) fn abandon(&self, terminal_id: &str, code: &str, message: &str) {
        self.remove(terminal_id);
        if let Some(handshake) = self.lock().handshakes.get(terminal_id).cloned() {
            handshake.finish(HandshakeOutcome::Failed {
                code: code.to_owned(),
                message: message.to_owned(),
            });
        }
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

    /// Closes a pane's link; the bridge exits once its channel closes.
    pub(crate) fn remove(&self, terminal_id: &str) {
        self.lock().links.remove(terminal_id);
    }

    /// The link thread: connect, check the bridge, then carry its events.
    fn link(&self, launch: DriverLaunch, handshake: Arc<Handshake>) {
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
        let fail = |hub: &DriverHub, code: &str, message: String| {
            let _ = event_tx.blocking_send(AppEvent::DriverEvent {
                pane_id,
                terminal_id: terminal_id.clone(),
                event: DriverEvent::Closed { after_ready: false },
            });
            handshake.finish(HandshakeOutcome::Failed {
                code: code.to_owned(),
                message,
            });
            hub.lock().handshakes.remove(terminal_id.as_str());
        };
        let stream = match self.connect(&socket) {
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
        let mut link = DriverLink { pane_id, stream };
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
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
        self.lock()
            .links
            .insert(terminal_id.as_str().to_owned(), link);
        let _ = event_tx.blocking_send(AppEvent::DriverEvent {
            pane_id,
            terminal_id: terminal_id.clone(),
            event: DriverEvent::Connected {
                bridge_pid: peer.pid,
            },
        });
        handshake.finish(HandshakeOutcome::Ready);
        self.lock().handshakes.remove(terminal_id.as_str());
        self.pump(&terminal_id, pane_id, reader, event_tx);
    }

    /// Connects to the pane's bridge before `deadline`, trying until it listens.
    fn connect(&self, socket: &Path) -> Result<LocalStream, String> {
        let deadline = Instant::now() + HANDSHAKE_TIMEOUT;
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

    /// Reads the bridge's `hello` and its first state within `deadline`.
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
                    if pane_id != public_pane_id
                        || pid != peer_pid
                        || reported_kind != expected_kind
                        || reported_tier != tier.as_str()
                    {
                        return Err(refused(format!(
                            "the bridge identified itself as {reported_kind} over {reported_tier} for pane {pane_id} (pid {pid}), not as this pane's bridge"
                        )));
                    }
                }
                // The bridge reports before it is asked anything: a state
                // means the adapter's session exists, an error ends the launch,
                // and anything else it says on the way up (its session id,
                // cost) reaches the app like every later report.
                BridgeMessage::Error { code, message } => {
                    return Err(refused(format!("{code}: {message}")));
                }
                reported => {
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
                Ok(Err(_)) => continue,
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            };
            let Ok(message) = decode(&line) else {
                continue;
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
            event: DriverEvent::Closed { after_ready: true },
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
}
