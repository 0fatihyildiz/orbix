//! `orbix relay serve`: the self-hosted relay. One HTTP/1.1 listener on
//! `std::net::TcpListener` serves the phone page and the pairing handshake,
//! and from then on nothing but ciphertext: the fleet state, a stream of
//! updates, and the phone's commands. The relay host's own Orbix is read once
//! a second; linked machines push theirs. A command for this machine runs
//! here as the `relay` actor; one for a link is queued on its stream. Only
//! the CLI on this machine, holding the admin token `serve` leaves under the
//! state directory and reaching it over loopback, can pair, list, or revoke.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{Receiver, Sender};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};

use crate::relay::crypto::{b64, random, Envelope, SESSION_TOKEN_BYTES};
use crate::relay::http::{self, Request, Response};
use crate::relay::machine::Machine;
use crate::relay::protocol::{
    ClientMessage, Command, FleetState, MachineState, Origin, RelayError, ServerMessage,
};
use crate::relay::session::{Channel, PairRefused, Reject, Sessions};
use crate::relay::store::{AdminEndpoint, DeviceKind, Pairing, Store};

/// How often the relay reads its own Orbix.
const POLL_INTERVAL: Duration = Duration::from_secs(1);
/// A comment on every idle stream, so proxies and phones keep it open.
const HEARTBEAT: Duration = Duration::from_secs(15);
/// How long a linked machine has to answer a command before the phone is
/// told it did not.
pub(crate) const LINK_COMMAND_TIMEOUT_MS: u64 = 30_000;
/// Connections served at once, streams included; above it the relay answers
/// 503 rather than spawning a thread per stranger.
const MAX_CONNECTIONS: usize = 64;
const MAX_LABEL_CHARS: usize = 64;
/// Every this many collector ticks, idle sessions are forgotten.
const SWEEP_EVERY_TICKS: u64 = 30;

pub(crate) struct Options {
    pub listen: SocketAddr,
    pub pairing_ttl_ms: u64,
    pub max_clients: usize,
}

/// What a phone's stream is told: the fleet changed, or a command of its
/// session ended.
#[derive(Clone)]
enum Notice {
    Fleet,
    Result(ServerMessage),
}

type CommandQueue = Arc<(Mutex<VecDeque<ServerMessage>>, Condvar)>;

struct Link {
    /// A stream is open on this relay right now.
    online: bool,
    /// The machine's last snapshot of itself.
    state: Option<MachineState>,
    /// Commands waiting for the stream, and the wake-up for them. A new
    /// stream installs a new queue, which ends the loop of the stream it
    /// replaces.
    queue: CommandQueue,
}

/// A command a phone sent to a linked machine that has not answered yet.
#[derive(Clone, Debug, PartialEq, Eq)]
struct Pending {
    /// The phone session that sent the command.
    session: String,
    machine: String,
    expires_ms: u64,
}

struct State {
    store: Store,
    sessions: Sessions,
    local: MachineState,
    links: BTreeMap<String, Link>,
    pending: HashMap<String, Pending>,
}

impl State {
    /// The command `id` that waits on `machine`, taken out of the waiting set.
    /// `None` when nothing waits under that id, or when what waits is another
    /// machine's command: ids are the phone's to choose, so a link's answer is
    /// only believed for a command the relay sent to that link.
    fn take_pending(&mut self, id: &str, machine: &str) -> Option<Pending> {
        if self
            .pending
            .get(id)
            .is_some_and(|pending| pending.machine == machine)
        {
            self.pending.remove(id)
        } else {
            None
        }
    }
}

struct Page {
    html: String,
    /// `Content-Security-Policy`: only the page's own hashed script and
    /// style, and fetches to this origin.
    csp: String,
}

pub(crate) struct Relay {
    state: Mutex<State>,
    clock: crate::security::Clock,
    machine: Machine,
    options: Options,
    admin: AdminEndpoint,
    page: Page,
    subscribers: Mutex<Vec<(String, Sender<Notice>)>>,
    /// Set by Ctrl-C; every loop ends when it reads true.
    stop: Arc<AtomicBool>,
    connections: Arc<AtomicUsize>,
}

enum Routed {
    Response(Response),
    /// A phone's event stream for the session.
    Events(String),
    /// A linked machine's command stream for the session.
    Link(String),
}

/// Serves until `stop` is set. `on_ready` hears the bound port (0 picks one)
/// and the relay's id.
pub(crate) fn serve(
    options: Options,
    stop: Arc<AtomicBool>,
    on_ready: &dyn Fn(u16, &str),
) -> Result<(), String> {
    let state_dir = crate::config::state_dir();
    let clock = crate::security::Clock::new();
    let store = Store::open(&state_dir, clock.clone()).map_err(|err| {
        format!(
            "opening {}: {err}",
            crate::relay::store::relay_dir(&state_dir).display()
        )
    })?;
    let relay_id = store.relay_id().to_owned();
    let hostname = crate::platform::hostname().unwrap_or_else(|| "orbix".to_owned());
    let machine = Machine::open(relay_id.clone(), hostname, relay_id.clone());
    let listener = TcpListener::bind(options.listen)
        .map_err(|err| format!("binding {}: {err}", options.listen))?;
    let bound = listener.local_addr().map_err(|err| err.to_string())?;
    listener
        .set_nonblocking(true)
        .map_err(|err| err.to_string())?;
    let admin = AdminEndpoint {
        url: format!(
            "http://{}:{}/",
            if bound.is_ipv4() {
                "127.0.0.1"
            } else {
                "[::1]"
            },
            bound.port()
        ),
        token: b64(&random(SESSION_TOKEN_BYTES).map_err(|err| err.to_string())?),
    };
    store
        .write_admin(&admin)
        .map_err(|err| format!("writing the admin endpoint: {err}"))?;
    let relay = Arc::new(Relay {
        state: Mutex::new(State {
            store,
            sessions: Sessions::default(),
            local: MachineState {
                id: relay_id,
                name: machine.name().to_owned(),
                online: false,
                error: Some("not read yet".to_owned()),
                workspaces: Vec::new(),
                agents: Vec::new(),
                runs: Vec::new(),
            },
            links: BTreeMap::new(),
            pending: HashMap::new(),
        }),
        clock,
        machine,
        options,
        admin,
        page: page(),
        subscribers: Mutex::new(Vec::new()),
        stop: Arc::clone(&stop),
        connections: Arc::default(),
    });
    let id = relay.lock().store.relay_id().to_owned();
    on_ready(bound.port(), &id);

    let collector = Arc::clone(&relay);
    crate::thread_spawn::spawn_named("relay-collect", move || collector.collect())
        .map_err(|err| format!("starting the collector: {err}"))?;

    let outcome = accept_loop(&listener, &relay, &stop);
    relay.lock().store.clear_admin();
    outcome
}

fn accept_loop(
    listener: &TcpListener,
    relay: &Arc<Relay>,
    stop: &AtomicBool,
) -> Result<(), String> {
    while !stop.load(Ordering::Relaxed) {
        match listener.accept() {
            Ok((stream, _)) => {
                if relay.connections.load(Ordering::Relaxed) >= MAX_CONNECTIONS {
                    let mut stream = stream;
                    let _ = http::write_response(
                        &mut stream,
                        &Response::error(503, "busy", "too many connections"),
                    );
                    continue;
                }
                let relay = Arc::clone(relay);
                // A thread per connection, joined by nobody: a phone holding a
                // stream open must not hold up the accept loop.
                crate::thread_spawn::spawn_named("relay-connection", move || {
                    relay.serve_connection(stream)
                })
                .map_err(|err| format!("serving a connection: {err}"))?;
            }
            Err(err) if err.kind() == std::io::ErrorKind::WouldBlock => {
                std::thread::sleep(Duration::from_millis(50));
            }
            Err(err) => return Err(format!("accepting on the relay: {err}")),
        }
    }
    Ok(())
}

impl Relay {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn subscribers(&self) -> MutexGuard<'_, Vec<(String, Sender<Notice>)>> {
        self.subscribers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn now_ms(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Whether Ctrl-C asked the relay to stop.
    fn stopped(&self) -> bool {
        self.stop.load(Ordering::Relaxed)
    }

    /// Counts a connection for the cap while it lives.
    fn serve_connection(self: Arc<Self>, stream: TcpStream) {
        struct Counted(Arc<AtomicUsize>);
        impl Drop for Counted {
            fn drop(&mut self) {
                self.0.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let connections = Arc::clone(&self.connections);
        connections.fetch_add(1, Ordering::Relaxed);
        let _counted = Counted(connections);
        let _ = self.handle(stream);
    }

    fn handle(self: &Arc<Self>, mut stream: TcpStream) -> std::io::Result<()> {
        let peer = stream
            .peer_addr()
            .unwrap_or(SocketAddr::from(([0, 0, 0, 0], 0)));
        let request = match http::read_request(&mut stream, peer) {
            Ok(request) => request,
            Err(err) if err.kind() == std::io::ErrorKind::InvalidData => {
                let status = if err.to_string().contains("head") {
                    431
                } else {
                    400
                };
                return http::write_response(
                    &mut stream,
                    &Response::error(status, "bad_request", &err.to_string()),
                );
            }
            // A request still arriving when its deadline passed: told so, and the
            // connection, which held a slot of the cap, is closed.
            Err(err) if err.kind() == std::io::ErrorKind::TimedOut => {
                return http::write_response(
                    &mut stream,
                    &Response::error(408, "request_timeout", &err.to_string()),
                );
            }
            Err(_) => return Ok(()),
        };
        match self.route(&request) {
            Routed::Response(response) => http::write_response(&mut stream, &response),
            Routed::Events(bearer) => self.stream_events(&mut stream, &bearer),
            Routed::Link(bearer) => self.stream_link(&mut stream, &bearer),
        }
    }

    /// Answers everything but the two streams, which take the socket.
    fn route(self: &Arc<Self>, request: &Request) -> Routed {
        let (method, path) = (request.method.as_str(), request.path.as_str());
        match (method, path) {
            ("GET" | "HEAD", "/") => Routed::Response(Response {
                status: 200,
                content_type: "text/html; charset=utf-8",
                headers: vec![("Content-Security-Policy", self.page.csp.clone())],
                body: self.page.html.as_bytes().to_vec(),
            }),
            ("GET", "/api/pair") => Routed::Response(self.pair_challenge(request)),
            ("POST", "/api/pair") => Routed::Response(self.pair_prove(request)),
            ("GET", "/api/state") => Routed::Response(self.state_envelope(request)),
            ("GET", "/api/events") => match self.session_bearer(request) {
                Ok(bearer) => Routed::Events(bearer),
                Err(response) => Routed::Response(response),
            },
            ("POST", "/api/command") => Routed::Response(self.command(request)),
            ("POST", "/api/link/state") => Routed::Response(self.link_state(request)),
            ("POST", "/api/link/result") => Routed::Response(self.link_result(request)),
            ("GET", "/api/link/events") => match self.link_bearer(request) {
                Ok(bearer) => Routed::Link(bearer),
                Err(response) => Routed::Response(response),
            },
            ("GET", "/admin/status") | ("POST", "/admin/pair") | ("POST", "/admin/revoke") => {
                self.admin(request)
            }
            (
                _,
                "/" | "/api/pair" | "/api/state" | "/api/events" | "/api/command"
                | "/api/link/state" | "/api/link/result" | "/api/link/events" | "/admin/status"
                | "/admin/pair" | "/admin/revoke",
            ) => Routed::Response(Response {
                status: 405,
                content_type: "application/json; charset=utf-8",
                headers: vec![("Allow", allowed_methods(path).to_owned())],
                body: b"{\"error\":\"method_not_allowed\",\"message\":\"use another method\"}\n"
                    .to_vec(),
            }),
            _ => Routed::Response(Response::error(404, "not_found", "no such path")),
        }
    }

    /// The session a request's bearer names, or the refusal to answer with.
    fn session_bearer(&self, request: &Request) -> Result<String, Response> {
        let bearer = request
            .bearer()
            .ok_or_else(|| Response::error(401, "unauthorized", "pair first"))?;
        let mut state = self.lock();
        match state.sessions.get(bearer) {
            Some(session) => {
                let device = session.device.to_owned();
                state.store.touch(&device);
                Ok(bearer.to_owned())
            }
            None => Err(Response::error(401, "unauthorized", "pair again")),
        }
    }

    /// The session of a linked machine: a device that paired as a link.
    fn link_bearer(&self, request: &Request) -> Result<String, Response> {
        let bearer = self.session_bearer(request)?;
        let state = self.lock();
        match state.sessions.get(&bearer) {
            Some(session) if session.kind == DeviceKind::Link => Ok(bearer),
            Some(_) => Err(Response::error(
                403,
                "not_a_link",
                "this session did not pair as a link",
            )),
            None => Err(Response::error(401, "unauthorized", "pair again")),
        }
    }

    fn pair_challenge(&self, request: &Request) -> Response {
        let Some(token) = request.bearer() else {
            return Response::error(401, "unauthorized", "a pairing token is required");
        };
        let mut state = self.lock();
        if state.store.find(token).is_none() {
            return Response::error(
                401,
                "unknown_pairing",
                "no invitation or device has this token",
            );
        }
        match state
            .sessions
            .challenge(&self.clock, request.peer_ip(), token)
        {
            Ok(challenge) => Response::json(
                200,
                &serde_json::json!({
                    "salt": b64(&challenge.salt),
                    "nonce": b64(&challenge.nonce),
                    "sid": b64(&challenge.sid),
                }),
            ),
            Err(PairRefused::Throttled) => throttled(),
            Err(_) => Response::error(401, "pairing_denied", "start pairing again"),
        }
    }

    fn pair_prove(&self, request: &Request) -> Response {
        let Some(token) = request.bearer() else {
            return Response::error(401, "unauthorized", "a pairing token is required");
        };
        let body: serde_json::Value = match serde_json::from_slice(&request.body) {
            Ok(body) => body,
            Err(_) => return Response::error(400, "bad_request", "the body is not JSON"),
        };
        let Some(proof) = body.get("proof").and_then(|proof| proof.as_str()) else {
            return Response::error(400, "bad_request", "proof is required");
        };
        let label: String = body
            .get("label")
            .and_then(|label| label.as_str())
            .unwrap_or_default()
            .chars()
            .filter(|c| !c.is_control())
            .take(MAX_LABEL_CHARS)
            .collect();
        let mut state = self.lock();
        let Some(pairing) = state.store.find(token) else {
            return Response::error(
                401,
                "unknown_pairing",
                "no invitation or device has this token",
            );
        };
        // A device pairs again as what it enrolled as: its kind decides what its
        // bearer may push and read, so a phone's key never becomes a link's by
        // saying so. Only an invitation takes the kind from the request.
        let kind = match pairing {
            Pairing::Device(device) => device.kind,
            Pairing::Invitation(_) => match body.get("kind").and_then(|kind| kind.as_str()) {
                None | Some("phone") => DeviceKind::Phone,
                Some("link") => DeviceKind::Link,
                Some(_) => {
                    return Response::error(400, "bad_request", "kind must be phone or link")
                }
            },
        };
        let Some(key) = pairing.key() else {
            return Response::error(
                401,
                "unknown_pairing",
                "no invitation or device has this token",
            );
        };
        let known_device = pairing.device_id().map(str::to_owned);
        let invitation = pairing.invitation_id().map(str::to_owned);
        let (bearer, _) = match state.sessions.prove(
            &self.clock,
            request.peer_ip(),
            token,
            &key,
            proof,
            known_device.clone().unwrap_or_default(),
            kind,
        ) {
            Ok(opened) => opened,
            Err(PairRefused::Throttled) => return throttled(),
            Err(_) => {
                return Response::error(
                    401,
                    "pairing_denied",
                    "the proof did not answer the nonce, or the challenge expired; start pairing again",
                );
            }
        };
        // A used invitation becomes a device with a fresh key, handed over
        // inside the session the invitation's key opened: message zero.
        let rotate = match invitation {
            Some(invitation_id) => match state.store.enroll(&invitation_id, kind, &label) {
                Ok((device, fresh)) => {
                    let _ = state.sessions.set_device(&bearer, device.id.clone());
                    state.sessions.seal_rotation(&bearer, &fresh).ok()
                }
                Err(err) => {
                    state.sessions.remove(&bearer);
                    return Response::error(500, "enroll_failed", &err.to_string());
                }
            },
            None => None,
        };
        let (sid, device) = match state.sessions.get(&bearer) {
            Some(session) => (Some(session.crypto.sid_b64()), Some(session.device.clone())),
            None => (None, None),
        };
        Response::json(
            200,
            &serde_json::json!({
                "session": bearer,
                "sid": sid,
                "device": device,
                "rotate": rotate,
            }),
        )
    }

    fn state_envelope(&self, request: &Request) -> Response {
        let bearer = match self.session_bearer(request) {
            Ok(bearer) => bearer,
            Err(response) => return response,
        };
        let mut state = self.lock();
        let fleet = fleet(&state);
        match state
            .sessions
            .seal(&bearer, &ServerMessage::State { fleet }, Channel::Reply)
        {
            Ok(envelope) => envelope_response(200, &envelope),
            Err(reject) => rejected(reject),
        }
    }

    /// Runs a phone's command, or queues it for a linked machine.
    fn command(self: &Arc<Self>, request: &Request) -> Response {
        let bearer = match self.session_bearer(request) {
            Ok(bearer) => bearer,
            Err(response) => return response,
        };
        let envelope: Envelope = match serde_json::from_slice(&request.body) {
            Ok(envelope) => envelope,
            Err(_) => return Response::error(400, "bad_request", "the body is not an envelope"),
        };
        let command = {
            let mut state = self.lock();
            match state.sessions.accept(&self.clock, &bearer, &envelope) {
                Ok(ClientMessage::Command { command }) => command,
                Ok(_) => return Response::error(400, "bad_request", "expected a command"),
                Err(reject) => return rejected(reject),
            }
        };
        let message = self.run_or_dispatch(&bearer, command);
        let mut state = self.lock();
        match state.sessions.seal(&bearer, &message, Channel::Reply) {
            Ok(envelope) => envelope_response(200, &envelope),
            Err(reject) => rejected(reject),
        }
    }

    /// The outcome to tell the phone right away: a result for this machine,
    /// `accepted` for a link, or a refusal.
    fn run_or_dispatch(&self, bearer: &str, command: Command) -> ServerMessage {
        if let Err(reason) = command.action.validate() {
            return refusal(&command, RelayError::new("invalid_command", reason));
        }
        let (relay, device, local) = {
            let state = self.lock();
            let Some(session) = state.sessions.get(bearer) else {
                return refusal(&command, RelayError::new("unauthorized", "pair again"));
            };
            (
                state.store.relay_id().to_owned(),
                session.device.to_owned(),
                command.machine == state.store.relay_id(),
            )
        };
        let origin = Origin { relay, device };
        if local {
            return match self.machine.execute(&command.id, &origin, &command.action) {
                Ok(detail) => ServerMessage::Result {
                    id: command.id,
                    machine: command.machine,
                    ok: true,
                    error: None,
                    detail: Some(detail),
                },
                Err(error) => refusal(&command, error),
            };
        }
        let mut state = self.lock();
        let online = state
            .links
            .get(&command.machine)
            .is_some_and(|link| link.online);
        if !online {
            return refusal(
                &command,
                RelayError::new(
                    "machine_offline",
                    "that machine is not connected to the relay",
                ),
            );
        }
        state.pending.insert(
            command.id.clone(),
            Pending {
                session: bearer.to_owned(),
                machine: command.machine.clone(),
                expires_ms: self.now_ms() + LINK_COMMAND_TIMEOUT_MS,
            },
        );
        let queue = Arc::clone(&state.links[&command.machine].queue);
        let message = ServerMessage::Dispatch {
            id: command.id.clone(),
            origin,
            action: command.action.clone(),
        };
        queue
            .0
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push_back(message);
        queue.1.notify_all();
        ServerMessage::Accepted {
            id: command.id,
            machine: command.machine,
        }
    }

    /// A linked machine's snapshot of itself.
    fn link_state(&self, request: &Request) -> Response {
        let bearer = match self.link_bearer(request) {
            Ok(bearer) => bearer,
            Err(response) => return response,
        };
        let envelope: Envelope = match serde_json::from_slice(&request.body) {
            Ok(envelope) => envelope,
            Err(_) => return Response::error(400, "bad_request", "the body is not an envelope"),
        };
        let mut state = self.lock();
        let message = match state.sessions.accept(&self.clock, &bearer, &envelope) {
            Ok(message) => message,
            Err(reject) => return rejected(reject),
        };
        let ClientMessage::State { mut machine } = message else {
            return Response::error(400, "bad_request", "expected a state push");
        };
        let Some(device) = state.sessions.device_of(&bearer).map(str::to_owned) else {
            return Response::error(401, "unauthorized", "pair again");
        };
        machine.id = device.clone();
        machine.name = state
            .store
            .device(&device)
            .map(|device| device.label.clone())
            .unwrap_or_default();
        // A snapshot may arrive just before the link's stream registers it;
        // the entry is created here, offline until the stream opens.
        let link = state.links.entry(device.clone()).or_insert_with(|| Link {
            online: false,
            state: None,
            queue: Arc::new((Mutex::new(VecDeque::new()), Condvar::new())),
        });
        let changed = link.state.as_ref() != Some(&machine);
        link.state = Some(machine);
        drop(state);
        if changed {
            self.publish_fleet();
        }
        Response::json(200, &serde_json::json!({ "ok": true }))
    }

    /// A linked machine's answer to a command the relay dispatched.
    fn link_result(&self, request: &Request) -> Response {
        let bearer = match self.link_bearer(request) {
            Ok(bearer) => bearer,
            Err(response) => return response,
        };
        let envelope: Envelope = match serde_json::from_slice(&request.body) {
            Ok(envelope) => envelope,
            Err(_) => return Response::error(400, "bad_request", "the body is not an envelope"),
        };
        let mut state = self.lock();
        let message = match state.sessions.accept(&self.clock, &bearer, &envelope) {
            Ok(message) => message,
            Err(reject) => return rejected(reject),
        };
        let ClientMessage::Result { id, ok, error } = message else {
            return Response::error(400, "bad_request", "expected a result");
        };
        let machine = state
            .sessions
            .device_of(&bearer)
            .unwrap_or_default()
            .to_owned();
        // Only the machine a command was sent to may answer it: a result from
        // another link, for a command that is still waiting, leaves it waiting.
        let pending = state.take_pending(&id, &machine);
        drop(state);
        // A result nobody waits for (timed out, made up, or already answered) is dropped.
        if let Some(pending) = pending {
            self.notify(
                &pending.session,
                Notice::Result(ServerMessage::Result {
                    id,
                    machine,
                    ok,
                    error,
                    detail: None,
                }),
            );
        }
        Response::json(200, &serde_json::json!({ "ok": true }))
    }

    /// The CLI on this machine: pair, status, revoke. Loopback and the admin
    /// token, or nothing is here.
    fn admin(self: &Arc<Self>, request: &Request) -> Routed {
        let authorized = request.peer_ip().is_loopback()
            && request.bearer().is_some_and(|bearer| {
                crate::security::tokens::constant_time_eq(
                    bearer.as_bytes(),
                    self.admin.token.as_bytes(),
                )
            });
        if !authorized {
            return Routed::Response(Response::error(404, "not_found", "no such path"));
        }
        let response = match (request.method.as_str(), request.path.as_str()) {
            ("GET", "/admin/status") => {
                let state = self.lock();
                let devices: Vec<serde_json::Value> = state
                    .store
                    .devices()
                    .map(|device| {
                        let online = match device.kind {
                            DeviceKind::Link => {
                                state.links.get(&device.id).is_some_and(|link| link.online)
                            }
                            DeviceKind::Phone => state.sessions.any_device(&device.id),
                        };
                        serde_json::json!({
                            "id": device.id,
                            "kind": device.kind,
                            "label": device.label,
                            "created_ms": device.created_ms,
                            "last_seen_ms": device.last_seen_ms,
                            "online": online,
                        })
                    })
                    .collect();
                let invitations: Vec<serde_json::Value> = state
                    .store
                    .invitations()
                    .map(|invitation| serde_json::json!({ "id": invitation.id, "expires_ms": invitation.expires_ms }))
                    .collect();
                Response::json(
                    200,
                    &serde_json::json!({
                        "relay": {
                            "id": state.store.relay_id(),
                            "listen": self.options.listen.to_string(),
                            "url": self.admin.url,
                            "pairing_ttl_ms": self.options.pairing_ttl_ms,
                            "max_clients": self.options.max_clients,
                            "devices": devices,
                            "invitations": invitations,
                        }
                    }),
                )
            }
            ("POST", "/admin/pair") => {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).unwrap_or_default();
                let ttl_ms = body
                    .get("ttl_ms")
                    .and_then(|ttl| ttl.as_u64())
                    .unwrap_or(self.options.pairing_ttl_ms);
                let mut state = self.lock();
                match state
                    .store
                    .create_invitation(ttl_ms, self.options.max_clients)
                {
                    Some(invitation) => Response::json(
                        200,
                        &serde_json::json!({
                            "id": invitation.id,
                            "key": invitation.key_b64(),
                            "expires_ms": invitation.expires_ms,
                            "ttl_ms": ttl_ms,
                        }),
                    ),
                    None => Response::error(
                        409,
                        "relay_full",
                        "every pairing slot is used; revoke a device or wait for an invitation to expire",
                    ),
                }
            }
            ("POST", "/admin/revoke") => {
                let body: serde_json::Value =
                    serde_json::from_slice(&request.body).unwrap_or_default();
                let target = body
                    .get("device")
                    .and_then(|device| device.as_str())
                    .unwrap_or_default();
                let invitations = body
                    .get("invitations")
                    .and_then(|flag| flag.as_bool())
                    .unwrap_or(false);
                let revoked = self.revoke(target, invitations);
                Response::json(200, &serde_json::json!({ "revoked": revoked }))
            }
            _ => Response::error(405, "method_not_allowed", "use another method"),
        };
        Routed::Response(response)
    }

    /// Revokes a device by id (`all` for every one) and, asked to, every
    /// pending invitation; their sessions and streams end with them, and
    /// commands waiting on a revoked link are answered `machine_offline`.
    fn revoke(&self, target: &str, invitations: bool) -> Vec<String> {
        let (revoked, unanswered) = {
            let mut state = self.lock();
            let revoked: Vec<String> = if target == "all" {
                state
                    .store
                    .devices()
                    .map(|device| device.id.clone())
                    .collect()
            } else if state.store.device(target).is_some() {
                vec![target.to_owned()]
            } else {
                Vec::new()
            };
            for id in &revoked {
                state.store.revoke(id);
                state.sessions.revoke_device(id);
                state.links.remove(id);
            }
            let unanswered: Vec<(String, Pending)> = state
                .pending
                .iter()
                .filter(|(_, pending)| revoked.contains(&pending.machine))
                .map(|(id, pending)| (id.clone(), pending.clone()))
                .collect();
            for (id, _) in &unanswered {
                state.pending.remove(id);
            }
            if invitations {
                state.store.revoke_all();
            }
            (revoked, unanswered)
        };
        // Streams of sessions that no longer exist end on their next wake;
        // their senders go now so nothing is sealed for them.
        self.subscribers()
            .retain(|(bearer, _)| self.lock().sessions.get(bearer).is_some());
        for (id, pending) in unanswered {
            self.notify(
                &pending.session,
                Notice::Result(ServerMessage::Result {
                    id,
                    machine: pending.machine,
                    ok: false,
                    error: Some(RelayError::new(
                        "machine_offline",
                        "that machine was revoked before answering",
                    )),
                    detail: None,
                }),
            );
        }
        self.publish_fleet();
        revoked
    }

    /// Tells every phone stream that the fleet changed.
    fn publish_fleet(&self) {
        self.subscribers()
            .retain(|(_, sender)| sender.send(Notice::Fleet).is_ok());
    }

    /// Tells the streams of one session something.
    fn notify(&self, bearer: &str, notice: Notice) {
        self.subscribers()
            .retain(|(session, sender)| session != bearer || sender.send(notice.clone()).is_ok());
    }

    /// The phone's stream: the fleet now, then every change and every
    /// result, until the relay stops, the session ends, or the phone leaves.
    fn stream_events(
        self: &Arc<Self>,
        stream: &mut TcpStream,
        bearer: &str,
    ) -> std::io::Result<()> {
        let (sender, receiver) = std::sync::mpsc::channel();
        self.subscribers().push((bearer.to_owned(), sender));
        let outcome = http::write_sse_head(stream).and_then(|()| {
            let now = fleet(&self.lock());
            self.send_message(stream, bearer, &ServerMessage::State { fleet: now })?;
            let mut heartbeat = Instant::now();
            loop {
                if self.stopped() || !self.session_alive(bearer) {
                    return Ok(());
                }
                match receiver.recv_timeout(Duration::from_secs(1)) {
                    Ok(notice) => {
                        let (fleet_changed, results) = collect_notices(notice, &receiver);
                        if fleet_changed {
                            let now = fleet(&self.lock());
                            self.send_message(
                                stream,
                                bearer,
                                &ServerMessage::State { fleet: now },
                            )?;
                        }
                        for result in results {
                            self.send_message(stream, bearer, &result)?;
                        }
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {}
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return Ok(()),
                }
                if heartbeat.elapsed() >= HEARTBEAT {
                    http::write_sse_comment(stream, "ping")?;
                    heartbeat = Instant::now();
                }
            }
        });
        self.subscribers().retain(|(session, _)| session != bearer);
        outcome
    }

    /// The linked machine's stream: queued commands as they come, until the
    /// relay stops, the device is revoked, or a newer stream replaces it.
    fn stream_link(self: &Arc<Self>, stream: &mut TcpStream, bearer: &str) -> std::io::Result<()> {
        let device = match self.link_device(bearer) {
            Some(device) => device,
            None => {
                return http::write_response(
                    stream,
                    &Response::error(403, "not_a_link", "this session did not pair as a link"),
                );
            }
        };
        let queue: CommandQueue = Arc::new((Mutex::new(VecDeque::new()), Condvar::new()));
        {
            let mut state = self.lock();
            match state.links.get_mut(&device) {
                Some(link) => {
                    link.online = true;
                    link.queue = Arc::clone(&queue);
                }
                None => {
                    state.links.insert(
                        device.clone(),
                        Link {
                            online: true,
                            state: None,
                            queue: Arc::clone(&queue),
                        },
                    );
                }
            }
        }
        self.publish_fleet();
        let outcome = http::write_sse_head(stream).and_then(|()| {
            let mut heartbeat = Instant::now();
            loop {
                if self.stopped() {
                    return Ok(());
                }
                let messages = {
                    let mut queued = queue
                        .0
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if queued.is_empty() {
                        let (woken, _) = queue
                            .1
                            .wait_timeout(queued, Duration::from_secs(1))
                            .map_err(|err| std::io::Error::other(err.to_string()))?;
                        queued = woken;
                    }
                    queued.drain(..).collect::<Vec<_>>()
                };
                if !self.link_stream_current(bearer, &queue) {
                    return Ok(());
                }
                for message in messages {
                    self.send_message(stream, bearer, &message)?;
                }
                if heartbeat.elapsed() >= HEARTBEAT {
                    http::write_sse_comment(stream, "ping")?;
                    heartbeat = Instant::now();
                }
            }
        });
        let went_offline = {
            let mut state = self.lock();
            match state.links.get_mut(&device) {
                Some(link) if Arc::ptr_eq(&link.queue, &queue) => {
                    link.online = false;
                    true
                }
                _ => false,
            }
        };
        if went_offline {
            self.fail_pending(&device, "that machine left the relay before answering");
            self.publish_fleet();
        }
        outcome
    }

    fn link_device(&self, bearer: &str) -> Option<String> {
        let state = self.lock();
        match state.sessions.get(bearer) {
            Some(session) if session.kind == DeviceKind::Link => Some(session.device.clone()),
            _ => None,
        }
    }

    /// Whether this queue is still the link's: a newer stream replaced it,
    /// the device was revoked, or it went away.
    fn link_stream_current(&self, bearer: &str, queue: &CommandQueue) -> bool {
        let state = self.lock();
        let Some(session) = state.sessions.get(bearer) else {
            return false;
        };
        state
            .links
            .get(&session.device)
            .is_some_and(|link| Arc::ptr_eq(&link.queue, queue) && link.online)
    }

    fn session_alive(&self, bearer: &str) -> bool {
        self.lock().sessions.get(bearer).is_some()
    }

    fn send_message(
        &self,
        stream: &mut TcpStream,
        bearer: &str,
        message: &ServerMessage,
    ) -> std::io::Result<()> {
        let envelope = {
            let mut state = self.lock();
            state
                .sessions
                .seal(bearer, message, Channel::Stream)
                .map_err(|_| {
                    std::io::Error::new(std::io::ErrorKind::BrokenPipe, "the session ended")
                })?
        };
        let json = serde_json::to_string(&envelope)
            .map_err(|err| std::io::Error::other(err.to_string()))?;
        http::write_sse_event(stream, &json)
    }

    /// Commands a link never answered, because it went away.
    fn fail_pending(&self, device: &str, why: &str) {
        let unanswered: Vec<(String, Pending)> = {
            let mut state = self.lock();
            let unanswered: Vec<(String, Pending)> = state
                .pending
                .iter()
                .filter(|(_, pending)| pending.machine == device)
                .map(|(id, pending)| (id.clone(), pending.clone()))
                .collect();
            for (id, _) in &unanswered {
                state.pending.remove(id);
            }
            unanswered
        };
        for (id, pending) in unanswered {
            self.notify(
                &pending.session,
                Notice::Result(ServerMessage::Result {
                    id,
                    machine: pending.machine,
                    ok: false,
                    error: Some(RelayError::new("machine_offline", why)),
                    detail: None,
                }),
            );
        }
    }

    /// Reads the host's Orbix once a second, tells the phones when it
    /// changed, and expires commands nobody answered and idle sessions.
    fn collect(self: Arc<Self>) {
        let mut ticks = 0_u64;
        while !self.stopped() {
            let snapshot = self.machine.snapshot(self.now_ms());
            let now = self.now_ms();
            let (changed, timed_out) = {
                let mut state = self.lock();
                let changed = state.local != snapshot;
                state.local = snapshot;
                let timed_out: Vec<(String, Pending)> = state
                    .pending
                    .iter()
                    .filter(|(_, pending)| now >= pending.expires_ms)
                    .map(|(id, pending)| (id.clone(), pending.clone()))
                    .collect();
                for (id, _) in &timed_out {
                    state.pending.remove(id);
                }
                if ticks.is_multiple_of(SWEEP_EVERY_TICKS) {
                    state.sessions.sweep(now);
                }
                (changed, timed_out)
            };
            if changed {
                self.publish_fleet();
            }
            for (id, pending) in timed_out {
                self.notify(
                    &pending.session,
                    Notice::Result(ServerMessage::Result {
                        id,
                        machine: pending.machine,
                        ok: false,
                        error: Some(RelayError::new(
                            "command_timeout",
                            "the machine did not answer in time",
                        )),
                        detail: None,
                    }),
                );
            }
            ticks += 1;
            std::thread::sleep(POLL_INTERVAL);
        }
    }
}

fn allowed_methods(path: &str) -> &'static str {
    match path {
        "/" => "GET, HEAD",
        "/api/pair" => "GET, POST",
        "/api/state" | "/api/events" | "/api/link/events" | "/admin/status" => "GET",
        _ => "POST",
    }
}

fn collect_notices(first: Notice, receiver: &Receiver<Notice>) -> (bool, Vec<ServerMessage>) {
    let mut fleet_changed = matches!(first, Notice::Fleet);
    let mut results = Vec::new();
    if let Notice::Result(message) = first {
        results.push(message);
    }
    for extra in receiver.try_iter() {
        match extra {
            Notice::Fleet => fleet_changed = true,
            Notice::Result(message) => results.push(message),
        }
    }
    (fleet_changed, results)
}

fn refusal(command: &Command, error: RelayError) -> ServerMessage {
    ServerMessage::Result {
        id: command.id.clone(),
        machine: command.machine.clone(),
        ok: false,
        error: Some(error),
        detail: None,
    }
}

fn fleet(state: &State) -> FleetState {
    FleetState {
        machines: std::iter::once(state.local.clone())
            .chain(state.links.values().filter_map(|link| {
                link.state.clone().map(|mut machine| {
                    machine.online = link.online && machine.online;
                    machine
                })
            }))
            .collect(),
    }
}

fn envelope_response(status: u16, envelope: &Envelope) -> Response {
    Response::json(status, &serde_json::to_value(envelope).unwrap_or_default())
}

fn rejected(reject: Reject) -> Response {
    match reject {
        Reject::Replay => Response::error(
            403,
            "replayed_envelope",
            "that envelope was already used; envelopes must advance their sequence",
        ),
        Reject::Malformed => {
            Response::error(400, "malformed_envelope", "the envelope is not well formed")
        }
        Reject::AuthFailed => {
            Response::error(400, "bad_envelope", "the envelope did not authenticate")
        }
        Reject::SealFailed => Response::error(500, "internal", "the relay could not seal a reply"),
        Reject::RateLimited => {
            Response::error(429, "rate_limited", "too many commands; wait a minute")
        }
        Reject::Revoked => Response::error(401, "unauthorized", "pair again"),
    }
}

fn throttled() -> Response {
    Response::error(
        429,
        "throttled",
        "too many pairing attempts or wrong proofs; wait a minute",
    )
}

/// The phone page: the template with its script and style inlined, and a
/// CSP that admits exactly those by hash.
fn page() -> Page {
    const TEMPLATE: &str = include_str!("web/index.html");
    const FALLBACK: &str = include_str!("web/fallback.js");
    const CRYPTO: &str = include_str!("web/crypto.js");
    const APP: &str = include_str!("web/app.js");
    let script = format!("{FALLBACK}\n{CRYPTO}\n{APP}");
    let html = TEMPLATE.replace(
        "<!--__RELAY_SCRIPT__-->",
        &format!("<script type=\"module\">{script}</script>"),
    );
    let style = html
        .split_once("<style>")
        .and_then(|(_, rest)| rest.split_once("</style>"))
        .map(|(style, _)| style)
        .unwrap_or_default();
    let hash = |text: &str| {
        let digest = Sha256::digest(text.as_bytes());
        format!("'sha256-{}'", b64(&digest))
    };
    Page {
        csp: format!(
            "default-src 'none'; script-src {}; style-src {}; connect-src 'self'; img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            hash(&script),
            hash(style)
        ),
        html,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_page_admits_only_its_own_script_and_style() {
        let page = page();
        assert!(page.html.contains("<script type=\"module\">"));
        assert!(!page.html.contains("__RELAY_SCRIPT__"));
        assert!(page
            .csp
            .starts_with("default-src 'none'; script-src 'sha256-"));
        assert!(page.csp.contains("; style-src 'sha256-"));
        assert!(page.csp.contains("connect-src 'self'"));
        assert!(page.csp.contains("frame-ancestors 'none'"));
        assert!(!page.csp.contains("unsafe-inline"));
        let script = html_between(&page.html, "<script type=\"module\">", "</script>");
        assert_eq!(hash_of(script), html_between(&page.csp, "script-src ", ";"));
        let style = html_between(&page.html, "<style>", "</style>");
        assert_eq!(hash_of(style), html_between(&page.csp, "style-src ", ";"));
    }

    fn html_between<'a>(html: &'a str, start: &str, end: &str) -> &'a str {
        html.split_once(start)
            .and_then(|(_, rest)| rest.split_once(end))
            .map(|(inside, _)| inside)
            .unwrap_or_default()
    }

    fn hash_of(text: &str) -> String {
        format!("'sha256-{}'", b64(&Sha256::digest(text.as_bytes())))
    }

    #[test]
    fn a_link_is_online_only_while_connected_and_its_orbix_answers() {
        let dir = crate::relay::test_support::TempDir::new("fleet");
        let mut state = State {
            store: Store::open(dir.path(), crate::security::Clock::pinned(1)).unwrap(),
            sessions: Sessions::default(),
            local: MachineState {
                id: "r1".into(),
                name: "host".into(),
                online: true,
                error: None,
                workspaces: vec![],
                agents: vec![],
                runs: vec![],
            },
            links: BTreeMap::new(),
            pending: HashMap::new(),
        };
        let link = |online: bool, machine_online: bool| Link {
            online,
            state: Some(MachineState {
                id: "d1".into(),
                name: "laptop".into(),
                online: machine_online,
                error: None,
                workspaces: vec![],
                agents: vec![],
                runs: vec![],
            }),
            queue: Arc::new((Mutex::new(VecDeque::new()), Condvar::new())),
        };
        state.links.insert("d1".into(), link(true, true));
        assert_eq!(
            fleet(&state)
                .machines
                .iter()
                .map(|m| m.online)
                .collect::<Vec<_>>(),
            [true, true]
        );
        state.links.insert("d1".into(), link(false, true));
        assert_eq!(
            fleet(&state)
                .machines
                .iter()
                .map(|m| m.online)
                .collect::<Vec<_>>(),
            [true, false]
        );
        state.links.insert("d1".into(), link(true, false));
        assert_eq!(
            fleet(&state)
                .machines
                .iter()
                .map(|m| m.online)
                .collect::<Vec<_>>(),
            [true, false]
        );
        // A link that has not pushed a snapshot yet is not listed.
        state.links.get_mut("d1").unwrap().state = None;
        assert_eq!(fleet(&state).machines.len(), 1);
    }

    /// A relay over a store whose phone `device` already paired, holding `key`.
    fn relay_with_phone(
        dir: &crate::relay::test_support::TempDir,
    ) -> (Arc<Relay>, String, crate::relay::crypto::DeviceKey) {
        let clock = crate::security::Clock::pinned(1);
        let mut store = Store::open(dir.path(), clock.clone()).unwrap();
        let invitation = store.create_invitation(600_000, 8).unwrap();
        let (device, key) = store
            .enroll(&invitation.id, DeviceKind::Phone, "phone")
            .unwrap();
        let relay = Arc::new(Relay {
            state: Mutex::new(State {
                store,
                sessions: Sessions::default(),
                local: MachineState {
                    id: "r1".into(),
                    name: "host".into(),
                    online: true,
                    error: None,
                    workspaces: vec![],
                    agents: vec![],
                    runs: vec![],
                },
                links: BTreeMap::new(),
                pending: HashMap::new(),
            }),
            clock,
            machine: Machine::open("r1".into(), "host".into(), "r1".into()),
            options: Options {
                listen: "127.0.0.1:0".parse().unwrap(),
                pairing_ttl_ms: 600_000,
                max_clients: 8,
            },
            admin: AdminEndpoint {
                url: "http://127.0.0.1:1/".into(),
                token: "admin".into(),
            },
            page: page(),
            subscribers: Mutex::new(Vec::new()),
            stop: Arc::default(),
            connections: Arc::default(),
        });
        (relay, device.id.clone(), key)
    }

    /// One request through `handle`, as the relay serves it: the status and the
    /// JSON body it answered with.
    fn serve_once(relay: Arc<Relay>, request: &[u8]) -> (u16, serde_json::Value) {
        use std::io::{Read, Write};
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            relay.handle(stream).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client.write_all(request).unwrap();
        client.shutdown(std::net::Shutdown::Write).unwrap();
        let mut reply = String::new();
        client.read_to_string(&mut reply).unwrap();
        server.join().unwrap();
        let status: u16 = reply
            .split_whitespace()
            .nth(1)
            .and_then(|status| status.parse().ok())
            .unwrap_or(0);
        let (_, body) = reply.split_once("\r\n\r\n").unwrap_or(("", ""));
        (
            status,
            serde_json::from_str(body).unwrap_or(serde_json::Value::Null),
        )
    }

    /// Only the machine a command was sent to may answer it: another link's
    /// result leaves the command waiting, and ids are the phone's to choose.
    #[test]
    fn a_result_from_another_machine_leaves_the_command_waiting() {
        let dir = crate::relay::test_support::TempDir::new("pending");
        let mut state = State {
            store: Store::open(dir.path(), crate::security::Clock::pinned(1)).unwrap(),
            sessions: Sessions::default(),
            local: MachineState {
                id: "r1".into(),
                name: "host".into(),
                online: true,
                error: None,
                workspaces: vec![],
                agents: vec![],
                runs: vec![],
            },
            links: BTreeMap::new(),
            pending: HashMap::new(),
        };
        state.pending.insert(
            "c1".into(),
            Pending {
                session: "phone".into(),
                machine: "laptop".into(),
                expires_ms: 1_000,
            },
        );
        assert_eq!(state.take_pending("c1", "desktop"), None);
        assert_eq!(state.pending.len(), 1, "the command still waits");
        assert!(state.take_pending("c2", "laptop").is_none());
        let taken = state
            .take_pending("c1", "laptop")
            .expect("its own machine answers");
        assert_eq!(taken.session, "phone");
        assert!(state.pending.is_empty());
        assert!(
            state.take_pending("c1", "laptop").is_none(),
            "answered once"
        );
    }

    /// A phone's key pairs again as a phone: the kind a request states is taken
    /// for an invitation only, so a phone never reads the link stream by asking.
    #[test]
    fn a_known_device_pairs_again_as_what_it_enrolled_as() {
        use crate::relay::crypto::unb64;
        let dir = crate::relay::test_support::TempDir::new("rekind");
        let (relay, _device, key) = relay_with_phone(&dir);
        let token = key.pairing_token();
        let (status, challenge) = serve_once(
            Arc::clone(&relay),
            format!("GET /api/pair HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\n\r\n")
                .as_bytes(),
        );
        assert_eq!(status, 200, "{challenge}");
        let proof = key
            .proof(&unb64(challenge["nonce"].as_str().unwrap()).expect("the nonce is base64url"));
        let body = format!(r#"{{"proof":"{proof}","kind":"link","label":"not a link"}}"#);
        let (status, opened) = serve_once(
            Arc::clone(&relay),
            format!(
                "POST /api/pair HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {token}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n\r\n{body}",
                body.len()
            )
            .as_bytes(),
        );
        assert_eq!(status, 200, "{opened}");
        let bearer = opened["session"].as_str().unwrap().to_owned();
        let state = relay.lock();
        let session = state.sessions.get(&bearer).expect("the session opened");
        assert_eq!(session.kind, DeviceKind::Phone, "a phone stays a phone");
        drop(state);
        // The bearer that asked to be a link may not open the link stream.
        let (status, refused) = serve_once(
            Arc::clone(&relay),
            format!(
                "GET /api/link/events HTTP/1.1\r\nHost: x\r\nAuthorization: Bearer {bearer}\r\n\r\n"
            )
            .as_bytes(),
        );
        assert_eq!(status, 403, "{refused}");
        assert_eq!(refused["error"], "not_a_link");
    }

    #[test]
    fn every_path_names_its_methods() {
        assert_eq!(allowed_methods("/"), "GET, HEAD");
        assert_eq!(allowed_methods("/api/pair"), "GET, POST");
        assert_eq!(allowed_methods("/api/events"), "GET");
        assert_eq!(allowed_methods("/admin/revoke"), "POST");
    }
}
