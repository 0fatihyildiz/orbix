//! `orbix relay serve|pair|status|revoke|link`: the self-hosted relay for a
//! fleet view and approvals from a phone. `serve` is the listener; `pair`,
//! `status`, and `revoke` talk to a running relay over loopback with the
//! admin token it leaves under the state directory; `link` is the client a
//! second machine runs. Everything here is CLI-only: the relay adds no
//! socket API methods.

use std::io::{self, Write};
use std::process::Command as Process;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use clap::{Arg, ArgAction, ArgMatches, Command};

use crate::config::{Config, ListenAddress, RelayConfig};
use crate::relay::client;
use crate::relay::crypto::DeviceKey;
use crate::relay::link::{self, LinkError};
use crate::relay::server::{self, Options};
use crate::relay::store::{admin_endpoint, AdminEndpoint};

const HELP: &str = "Usage:
  orbix relay serve [--listen ADDR:PORT] [--json]
  orbix relay pair [--ttl DURATION] [--host HOST] [--url BASE] [--json]
  orbix relay status [--json]
  orbix relay revoke <ID> [--json]
  orbix relay revoke --all [--invitations] [--json]
  orbix relay link [--url URL] [--token KEY] [--name LABEL]

A self-hosted relay: one machine runs `serve`, a phone opens the link `pair`
prints, and from then on the phone sees every machine's agents and answers
the blocked ones with no Orbix credential on it. Everything after pairing is
end-to-end encrypted (HKDF-SHA-256 session keys, AES-256-GCM envelopes); the
relay host runs in your own OS-user trust domain, so it can answer approvals
exactly as you could. `listen` is 127.0.0.1:8787 unless `[relay] listen` or
--listen says otherwise; 0.0.0.0 reaches a LAN or VPN. Over plain HTTP the
page uses its own built-in AES-256-GCM; https makes it use WebCrypto and is
still recommended for a LAN. Links speak plain http: use a VPN or an SSH
tunnel across the internet. See docs/relay.";

fn flag(name: &'static str) -> Arg {
    Arg::new(name).long(name).action(ArgAction::SetTrue)
}

fn option(name: &'static str, value_name: &'static str) -> Arg {
    Arg::new(name)
        .long(name)
        .value_name(value_name)
        .action(ArgAction::Set)
}

pub(crate) fn command() -> Command {
    Command::new("relay")
        .about("Serve a phone the fleet and take approvals, end-to-end encrypted")
        .subcommand_required(true)
        .arg_required_else_help(true)
        .subcommand(
            Command::new("serve")
                .about("Run the relay on this machine until Ctrl-C")
                .arg(
                    option("listen", "ADDR:PORT")
                        .help("127.0.0.1:8787 by default (this machine only); 0.0.0.0:PORT for a LAN or VPN; port 0 picks a free one"),
                )
                .arg(flag("json").help("Print the listening address as JSON")),
        )
        .subcommand(
            Command::new("pair")
                .about("Print a one-use pairing link for a phone or another machine")
                .arg(option("ttl", "DURATION").help("How long the link stays valid (default [relay] pairing_ttl, 10m)"))
                .arg(option("host", "HOST").help("Host name or address phones reach the relay on (default: the listen address, or this machine's name for 0.0.0.0)"))
                .arg(option("url", "BASE").help("Base URL phones reach the relay at, as the TLS reverse proxy in front of it publishes it (https://relay.example.com); printed in place of http://<host>:<port>"))
                .arg(flag("json").help("Print the link and key as JSON")),
        )
        .subcommand(
            Command::new("status")
                .about("List paired phones, linked machines, and pending invitations")
                .arg(flag("json").help("Print JSON")),
        )
        .subcommand(
            Command::new("revoke")
                .about("Forget a paired device so its key opens nothing")
                .arg(Arg::new("id").value_name("ID").help("The device id `relay status` lists"))
                .arg(flag("all").help("Revoke every device"))
                .arg(flag("invitations").help("Also expire every pending pairing link"))
                .arg(flag("json").help("Print JSON")),
        )
        .subcommand(
            Command::new("link")
                .about("Push this machine to a relay and run the commands it sends (run on the other machine)")
                .arg(option("url", "URL").help("The relay, or a full pairing link with its #k= fragment"))
                .arg(option("token", "KEY").help("The pairing key from `orbix relay pair`, when --url is the bare relay"))
                .arg(option("name", "LABEL").help("What the fleet calls this machine (default: its host name)")),
        )
        .after_help(HELP)
}

enum Operation {
    Serve {
        listen: Option<String>,
        json: bool,
    },
    Pair {
        ttl: Option<String>,
        host: Option<String>,
        url: Option<String>,
        json: bool,
    },
    Status {
        json: bool,
    },
    Revoke {
        id: Option<String>,
        all: bool,
        invitations: bool,
        json: bool,
    },
    Link {
        url: Option<String>,
        token: Option<String>,
        name: Option<String>,
    },
}

pub(super) fn run_relay_command(args: &[String]) -> io::Result<i32> {
    let operation = match crate::cli::projection::parse(
        command().bin_name("orbix relay"),
        args,
        from_matches,
    ) {
        Ok(operation) => operation,
        Err(crate::cli::projection::ParseError::Clap(error)) => {
            return crate::cli::print_clap_error(&error);
        }
        Err(crate::cli::projection::ParseError::Usage(message)) => {
            eprintln!("{message}");
            return Ok(2);
        }
        Err(crate::cli::projection::ParseError::Io(error)) => return Err(error),
    };
    let config = Config::load().config;
    if !config.relay.enabled {
        return refuse(
            &config.relay,
            "relay_disabled",
            "[relay] enabled = false in config.toml; the relay is off on this machine",
            matches!(
                operation,
                Operation::Serve { json: true, .. }
                    | Operation::Pair { json: true, .. }
                    | Operation::Status { json: true }
                    | Operation::Revoke { json: true, .. }
            ),
        );
    }
    match operation {
        Operation::Serve { listen, json } => serve(&config.relay, listen, json),
        Operation::Pair {
            ttl,
            host,
            url,
            json,
        } => pair(&config.relay, ttl, host, url, json),
        Operation::Status { json } => status(json),
        Operation::Revoke {
            id,
            all,
            invitations,
            json,
        } => revoke(id, all, invitations, json),
        Operation::Link { url, token, name } => link_command(url, token, name),
    }
}

fn from_matches(matches: &ArgMatches) -> Result<Operation, crate::cli::projection::ParseError> {
    use crate::cli::projection::ParseError;
    let Some((name, matches)) = matches.subcommand() else {
        return Err(ParseError::Usage("missing relay command".into()));
    };
    let text = |name: &str| matches.get_one::<String>(name).cloned();
    let on = |name: &str| matches.get_flag(name);
    Ok(match name {
        "serve" => Operation::Serve {
            listen: text("listen"),
            json: on("json"),
        },
        "pair" => Operation::Pair {
            ttl: text("ttl"),
            host: text("host"),
            url: text("url"),
            json: on("json"),
        },
        "status" => Operation::Status { json: on("json") },
        "revoke" => {
            let id = text("id");
            if on("all") == id.is_some() {
                return Err(ParseError::Usage(
                    "orbix relay revoke takes a device id or --all, not both".into(),
                ));
            }
            if on("invitations") && !on("all") {
                return Err(ParseError::Usage(
                    "orbix relay revoke: --invitations goes with --all".into(),
                ));
            }
            Operation::Revoke {
                id,
                all: on("all"),
                invitations: on("invitations"),
                json: on("json"),
            }
        }
        "link" => Operation::Link {
            url: text("url"),
            token: text("token"),
            name: text("name"),
        },
        other => return Err(ParseError::Usage(format!("unknown relay command: {other}"))),
    })
}

/// The address `serve` listens on: `--listen`, else `[relay] listen`, which
/// may not name port 0 since a pairing link has to name the port.
fn listen_for(relay: &RelayConfig, listen: Option<&str>) -> Result<ListenAddress, RelayError> {
    let (text, from_flag) = match listen {
        Some(text) => (text.to_owned(), true),
        None => (relay.listen.clone(), false),
    };
    let address = ListenAddress::parse(&text).map_err(|message| RelayError {
        code: "relay_listen_invalid".into(),
        message,
    })?;
    if !from_flag && address.addr.port() == 0 {
        return Err(RelayError {
            code: "relay_listen_invalid".into(),
            message: "relay.listen names port 0; a pairing link cannot name a random port".into(),
        });
    }
    Ok(address)
}

fn serve(relay: &RelayConfig, listen: Option<String>, json: bool) -> io::Result<i32> {
    let address = match listen_for(relay, listen.as_deref()) {
        Ok(found) => found,
        Err(error) => return refuse(relay, &error.code, &error.message, json),
    };
    let options = Options {
        listen: address.addr,
        pairing_ttl_ms: relay.effective_pairing_ttl_ms(),
        max_clients: relay.effective_max_clients(),
    };
    let stop = Arc::new(AtomicBool::new(false));
    let trigger = Arc::clone(&stop);
    let _ = ctrlc::set_handler(move || trigger.store(true, Ordering::SeqCst));
    let announce_host = relay.advertise_host(&address, None);
    let outcome = server::serve(options, Arc::clone(&stop), &|port, relay_id| {
        let listen = address.addr.ip().to_string();
        if json {
            println!(
                "{}",
                serde_json::json!({
                    "id": relay_id,
                    "listen": format!("{listen}:{port}"),
                    "url": format!("http://{announce_host}:{port}/"),
                    "loopback": address.loopback,
                })
            );
        } else {
            println!("relay {relay_id} listening on http://{announce_host}:{port} · Ctrl-C stops");
            if !address.loopback {
                println!("reachable from the LAN; pair a phone with `orbix relay pair` (https recommended, plain http works)");
            } else {
                println!("pair a phone with `orbix relay pair`");
            }
        }
        let _ = io::stdout().flush();
    });
    match outcome {
        Ok(()) => Ok(0),
        Err(message) => {
            eprintln!("orbix relay serve: {message}");
            Ok(1)
        }
    }
}

struct RelayError {
    code: String,
    message: String,
}

impl RelayError {
    fn new(code: &str, message: impl Into<String>) -> Self {
        Self {
            code: code.to_owned(),
            message: message.into(),
        }
    }
}

/// Reports a relay error: an envelope on stderr for `--json`, a sentence
/// otherwise; exit code 1.
fn refuse(_relay: &RelayConfig, code: &str, message: &str, json: bool) -> io::Result<i32> {
    if json {
        eprintln!(
            "{}",
            serde_json::json!({ "error": { "code": code, "message": message } })
        );
    } else {
        eprintln!("orbix relay: {message} ({code})");
    }
    Ok(1)
}

fn refuse_err(json: bool, error: &RelayError) -> io::Result<i32> {
    refuse(&RelayConfig::default(), &error.code, &error.message, json)
}

/// The running relay's loopback endpoint, or why there is none to talk to.
fn admin() -> Result<AdminEndpoint, RelayError> {
    let state_dir = crate::config::state_dir();
    admin_endpoint(&state_dir).ok_or_else(|| {
        RelayError::new(
            "relay_not_running",
            format!(
                "no relay is serving {}; start one with `orbix relay serve`",
                crate::relay::store::relay_dir(&state_dir).display()
            ),
        )
    })
}

fn admin_request(
    admin: &AdminEndpoint,
    method: &str,
    path: &str,
    body: &serde_json::Value,
) -> Result<serde_json::Value, RelayError> {
    let (url, _) = client::parse_http_url(&admin.url)
        .map_err(|message| RelayError::new("relay_unreachable", message))?;
    let reply = client::request(
        &url,
        method,
        path,
        Some(&admin.token),
        body.to_string().as_bytes(),
    )
    .map_err(|err| {
        RelayError::new(
            "relay_not_running",
            format!("the relay at {} did not answer: {err}", admin.url),
        )
    })?;
    if reply.status != 200 {
        return Err(RelayError::new(
            &reply
                .error_code()
                .unwrap_or_else(|| "relay_error".to_owned()),
            reply
                .error_message()
                .unwrap_or_else(|| "the relay refused the request".to_owned()),
        ));
    }
    Ok(serde_json::from_slice(&reply.body).unwrap_or_default())
}

/// The base a `--url` names, checked: `http://` or `https://`, a host and a
/// port that parses, an optional path, and no query or fragment, since the
/// pairing link adds its own. The trailing slash goes.
fn pairing_base(text: &str) -> Result<String, String> {
    let text = text.trim();
    let (scheme, rest) = text
        .split_once("://")
        .ok_or_else(|| format!("--url {text:?} must start with http:// or https://"))?;
    if !scheme.eq_ignore_ascii_case("http") && !scheme.eq_ignore_ascii_case("https") {
        return Err(format!("--url {text:?} must use http:// or https://"));
    }
    if text.contains(['?', '#']) {
        return Err(format!(
            "--url {text:?} takes no query or fragment: the pairing link adds its own"
        ));
    }
    let authority = rest.split('/').next().unwrap_or_default();
    if authority.is_empty() || authority.contains('@') {
        return Err(format!("--url {text:?} names no host"));
    }
    // The port, when the authority has one; an IPv6 address goes in brackets.
    let port = if let Some(bracketed) = authority.strip_prefix('[') {
        let Some((_, after)) = bracketed.split_once(']') else {
            return Err(format!("--url {text:?} has no valid [ipv6]:port"));
        };
        match after.strip_prefix(':') {
            Some(port) => Some(port),
            None if after.is_empty() => None,
            None => return Err(format!("--url {text:?} has no valid port")),
        }
    } else {
        match authority.rsplit_once(':') {
            Some((_, port)) if !port.contains(':') => Some(port),
            Some(_) => {
                return Err(format!(
                    "--url {text:?} names an IPv6 address outside brackets"
                ))
            }
            None => None,
        }
    };
    if port.is_some_and(|port| port.parse::<u16>().is_err()) {
        return Err(format!("--url {text:?} has no valid port"));
    }
    let path = rest[authority.len()..].trim_end_matches('/');
    Ok(format!(
        "{}://{}{}",
        scheme.to_ascii_lowercase(),
        authority,
        path
    ))
}

fn pair(
    relay: &RelayConfig,
    ttl: Option<String>,
    host: Option<String>,
    url: Option<String>,
    json: bool,
) -> io::Result<i32> {
    let admin = match admin() {
        Ok(admin) => admin,
        Err(error) => return refuse_err(json, &error),
    };
    let ttl_ms = match ttl.as_deref() {
        None => relay.effective_pairing_ttl_ms(),
        Some(text) => match crate::security::tokens::parse_ttl(text) {
            Ok(ms) if ms >= 1_000 => ms,
            Ok(_) => {
                return refuse(
                    relay,
                    "relay_ttl_invalid",
                    &format!("--ttl {text:?} is under a second"),
                    json,
                );
            }
            Err(_) => {
                return refuse(
                    relay,
                    "relay_ttl_invalid",
                    &format!("--ttl {text:?} is not a duration like 10m, 90s, or 1h"),
                    json,
                );
            }
        },
    };
    let invited = match admin_request(
        &admin,
        "POST",
        "/admin/pair",
        &serde_json::json!({ "ttl_ms": ttl_ms }),
    ) {
        Ok(invited) => invited,
        Err(error) => return refuse_err(json, &error),
    };
    let listen = match listen_for(relay, None) {
        Ok(found) => found,
        Err(error) => return refuse_err(json, &error),
    };
    let advertise = relay.advertise_host(&listen, host.as_deref());
    let port = admin
        .url
        .rsplit_once(':')
        .and_then(|(_, port)| port.trim_end_matches('/').parse::<u16>().ok())
        .unwrap_or(80);
    let key = invited["key"].as_str().unwrap_or_default().to_owned();
    // Behind a TLS reverse proxy the relay is reached at the proxy's address,
    // not at its own listen address: `--url` names it.
    let base = match url.as_deref() {
        Some(base) => match pairing_base(base) {
            Ok(base) => base,
            Err(message) => return refuse(relay, "relay_url_invalid", &message, json),
        },
        None => format!("http://{advertise}:{port}"),
    };
    let url = format!("{base}/#k={key}");
    let expires_ms = invited["expires_ms"].as_u64().unwrap_or_default();
    if json {
        println!(
            "{}",
            serde_json::json!({
                "url": url,
                "key": key,
                "id": invited["id"],
                "expires_ms": expires_ms,
                "ttl_ms": ttl_ms,
                "host": advertise,
                "port": port,
            })
        );
        return Ok(0);
    }
    let mut out = std::io::stdout().lock();
    writeln!(out, "pairing link · one use · expires in {}", age(ttl_ms))?;
    writeln!(out)?;
    writeln!(out, "  {url}")?;
    writeln!(out)?;
    if base.starts_with("https://") {
        // The link client speaks plain http only.
        writeln!(out, "open it on your phone. A linked machine speaks plain http: pair it with --url http://<host>:<port>, or reach the relay through an SSH tunnel.")?;
    } else {
        writeln!(out, "open it on your phone, or on another machine run:")?;
        writeln!(out, "  orbix relay link --url {url}")?;
    }
    print_qr(&mut out, &url)?;
    Ok(0)
}

/// A QR code through `qrencode` when it is installed; a hint when it is not.
fn print_qr(out: &mut impl Write, url: &str) -> io::Result<()> {
    match Process::new("qrencode")
        .arg("-t")
        .arg("UTF8")
        .arg(url)
        .output()
    {
        Ok(output) if output.status.success() => {
            writeln!(out)?;
            out.write_all(&output.stdout)?;
            Ok(())
        }
        Ok(output) => {
            if !output.stderr.is_empty() {
                writeln!(
                    out,
                    "qrencode: {}",
                    String::from_utf8_lossy(&output.stderr).trim()
                )?;
            }
            Ok(())
        }
        Err(_) => {
            writeln!(out, "(install `qrencode` to print the link as a QR code)")?;
            Ok(())
        }
    }
}

fn status(json: bool) -> io::Result<i32> {
    let admin = match admin() {
        Ok(admin) => admin,
        Err(error) => return refuse_err(json, &error),
    };
    let status = match admin_request(&admin, "GET", "/admin/status", &serde_json::Value::Null) {
        Ok(status) => status["relay"].clone(),
        Err(error) => return refuse_err(json, &error),
    };
    if json {
        println!("{status}");
        return Ok(0);
    }
    let now = crate::security::system_unix_ms();
    println!(
        "relay {} · listening on {} · pairing links last {} · {} slots",
        status["id"].as_str().unwrap_or("?"),
        status["listen"].as_str().unwrap_or("?"),
        age(status["pairing_ttl_ms"].as_u64().unwrap_or(0)),
        status["max_clients"].as_u64().unwrap_or(0)
    );
    let devices = status["devices"].as_array().cloned().unwrap_or_default();
    if devices.is_empty() {
        println!("no paired devices; `orbix relay pair` makes a link");
    } else {
        println!("devices:");
        for device in &devices {
            println!(
                "  {:<14} {:<6} {:<24} {:<8} paired {} · seen {}",
                device["id"].as_str().unwrap_or("?"),
                device["kind"].as_str().unwrap_or("?"),
                truncate(device["label"].as_str().unwrap_or("-"), 24),
                if device["online"] == true {
                    "online"
                } else {
                    "offline"
                },
                day(device["created_ms"].as_u64().unwrap_or(0)),
                device["last_seen_ms"]
                    .as_u64()
                    .map(|seen| age(now.saturating_sub(seen)))
                    .unwrap_or_else(|| "never".into()),
            );
        }
    }
    let invitations = status["invitations"]
        .as_array()
        .cloned()
        .unwrap_or_default();
    if !invitations.is_empty() {
        println!("pending pairing links:");
        for invitation in &invitations {
            println!(
                "  {:<14} expires in {}",
                invitation["id"].as_str().unwrap_or("?"),
                age(invitation["expires_ms"]
                    .as_u64()
                    .unwrap_or(0)
                    .saturating_sub(now))
            );
        }
    }
    Ok(0)
}

fn revoke(id: Option<String>, all: bool, invitations: bool, json: bool) -> io::Result<i32> {
    let admin = match admin() {
        Ok(admin) => admin,
        Err(error) => return refuse_err(json, &error),
    };
    let body = serde_json::json!({
        "device": if all { "all".to_owned() } else { id.clone().unwrap_or_default() },
        "invitations": invitations,
    });
    let revoked = match admin_request(&admin, "POST", "/admin/revoke", &body) {
        Ok(revoked) => revoked["revoked"].clone(),
        Err(error) => return refuse_err(json, &error),
    };
    let ids: Vec<String> = revoked
        .as_array()
        .map(|ids| {
            ids.iter()
                .filter_map(|id| id.as_str().map(str::to_owned))
                .collect()
        })
        .unwrap_or_default();
    if !all && ids.is_empty() {
        return refuse_err(
            json,
            &RelayError::new(
                "relay_unknown_device",
                format!("no device has the id {}", id.unwrap_or_default()),
            ),
        );
    }
    if json {
        println!(
            "{}",
            serde_json::json!({ "revoked": ids, "invitations": invitations })
        );
        return Ok(0);
    }
    for id in &ids {
        println!("revoked {id}; its key opens nothing now");
    }
    if invitations {
        println!("expired every pending pairing link");
    }
    Ok(0)
}

fn link_command(
    url: Option<String>,
    token: Option<String>,
    name: Option<String>,
) -> io::Result<i32> {
    let state_dir = crate::config::state_dir();
    let name =
        name.unwrap_or_else(|| crate::platform::hostname().unwrap_or_else(|| "machine".to_owned()));
    let (url, key, fresh) = match (url.as_deref(), token.as_deref()) {
        (Some(text), token) => {
            let (url, fragment) = match client::parse_http_url(text) {
                Ok(parsed) => parsed,
                Err(message) => {
                    eprintln!("orbix relay link: {message}");
                    return Ok(2);
                }
            };
            let from_fragment = fragment
                .as_deref()
                .and_then(|fragment| fragment.split('&').find_map(|pair| pair.strip_prefix("k=")));
            let key = match from_fragment.or(token) {
                Some(key) => match DeviceKey::from_b64(key.trim()) {
                    Some(key) => key,
                    None => {
                        eprintln!("orbix relay link: --token is not a pairing key (base64url of 32 bytes, as `orbix relay pair` prints)");
                        return Ok(2);
                    }
                },
                None => {
                    eprintln!("orbix relay link: --url carries no #k= fragment; pass the key with --token");
                    return Ok(2);
                }
            };
            (url, key, true)
        }
        (None, Some(_)) => {
            eprintln!("orbix relay link: --token goes with --url");
            return Ok(2);
        }
        (None, None) => match link::saved_link(&state_dir) {
            Some(saved) => {
                let (url, _) = match client::parse_http_url(&saved.url) {
                    Ok(parsed) => parsed,
                    Err(message) => {
                        eprintln!("orbix relay link: the saved link is unusable: {message}");
                        return Ok(1);
                    }
                };
                let Some(key) = saved.key() else {
                    eprintln!("orbix relay link: the saved link's key is not a key; pair again with --url and --token");
                    return Ok(1);
                };
                (url, key, false)
            }
            None => {
                eprintln!("orbix relay link: nothing is linked yet; pass --url (a pairing link from `orbix relay pair`) and --token");
                return Ok(2);
            }
        },
    };
    let stop = Arc::new(AtomicBool::new(false));
    let trigger = Arc::clone(&stop);
    let _ = ctrlc::set_handler(move || trigger.store(true, Ordering::SeqCst));
    if fresh {
        eprintln!("linking to {} as {name} · Ctrl-C stops", url.display);
    } else {
        eprintln!("linked to {} as {name} · Ctrl-C stops", url.display);
    }
    match link::run(&url, &key, &name, &state_dir, stop) {
        Ok(()) => Ok(0),
        // The relay no longer knows this machine: named, so a script that
        // runs the link can tell it from a relay that is merely unreachable.
        Err(LinkError::Revoked(message)) => refuse(
            &RelayConfig::default(),
            "relay_link_revoked",
            &message,
            false,
        ),
        Err(LinkError::Other(message)) => {
            eprintln!("orbix relay link: {message}");
            Ok(1)
        }
    }
}

fn truncate(text: &str, max: usize) -> String {
    if text.chars().count() <= max {
        return text.to_owned();
    }
    let mut cut: String = text.chars().take(max.saturating_sub(1)).collect();
    cut.push('…');
    cut
}

/// `2m`, `1h30m`, `3d`, as the relay's own durations read.
fn age(ms: u64) -> String {
    crate::approvals::format_age(ms)
}

fn day(ms: u64) -> String {
    match ms.checked_mul(1_000_000) {
        Some(nanos) => time::OffsetDateTime::from_unix_timestamp_nanos(nanos as i128)
            .map(|at| at.date().to_string())
            .unwrap_or_else(|_| "?".to_owned()),
        None => "?".to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::pairing_base;

    /// `--url` names the base a reverse proxy publishes; the pairing link adds
    /// the path's end, the fragment, and nothing else may sneak in with it.
    #[test]
    fn a_pairing_base_is_checked_and_normalized() {
        assert_eq!(
            pairing_base("https://relay.example.com").unwrap(),
            "https://relay.example.com"
        );
        assert_eq!(
            pairing_base("HTTPS://Relay.Example.com:8443/orbix/").unwrap(),
            "https://Relay.Example.com:8443/orbix"
        );
        assert_eq!(
            pairing_base("  http://[::1]:8787/ ").unwrap(),
            "http://[::1]:8787"
        );
        assert_eq!(pairing_base("http://host").unwrap(), "http://host");
        for bad in [
            "relay.example.com",
            "ftp://relay.example.com",
            "https://relay.example.com/#k=abc",
            "https://relay.example.com/?x=1",
            "https://",
            "https://user@relay.example.com",
            "https://relay.example.com:port",
        ] {
            let message = pairing_base(bad).expect_err(bad);
            assert!(message.contains("--url"), "{bad:?}: {message}");
        }
    }
}
