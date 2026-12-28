//! The `[relay]` table: the self-hosted relay behind `orbix relay serve` and
//! `orbix relay link`. Nothing listens until `serve` is run; the table only
//! says where, for how long a pairing URL stays valid, and how many devices
//! may pair.

use serde::{Deserialize, Serialize};

/// `[relay]`
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(default)]
pub struct RelayConfig {
    /// Whether `orbix relay serve` and `orbix relay link` may run. `false`
    /// makes both refuse with `relay_disabled`, for a host whose policy
    /// forbids a relay; nothing else in Orbix reads it.
    pub enabled: bool,
    /// Where `orbix relay serve` listens: `127.0.0.1:8787` (this machine
    /// only) or `0.0.0.0:8787` (every interface, for a LAN or VPN).
    pub listen: String,
    /// How long a pairing URL stays valid before a device uses it, as a
    /// duration like `10m`; one use regardless.
    pub pairing_ttl: String,
    /// Most phones and linked machines paired at once; an invitation holds a
    /// slot until it expires or is used.
    pub max_clients: usize,
}

/// The default `[relay] listen`.
pub const DEFAULT_LISTEN: &str = "127.0.0.1:8787";
/// The default `[relay] pairing_ttl`.
pub const DEFAULT_PAIRING_TTL: &str = "10m";
/// `[relay] max_clients` may not exceed this: each device is a key on disk
/// and, while connected, a thread and a stream.
pub const MAX_CLIENTS_CEILING: usize = 64;
const DEFAULT_PAIRING_TTL_MS: u64 = 600_000;
const DEFAULT_MAX_CLIENTS: usize = 8;

impl Default for RelayConfig {
    fn default() -> Self {
        Self {
            enabled: true,
            listen: DEFAULT_LISTEN.into(),
            pairing_ttl: DEFAULT_PAIRING_TTL.into(),
            max_clients: DEFAULT_MAX_CLIENTS,
        }
    }
}

/// A parsed `[relay] listen`: the socket address and whether it is this
/// machine only.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ListenAddress {
    pub addr: std::net::SocketAddr,
    /// `127.0.0.1` or `::1`: reached from this machine only.
    pub loopback: bool,
}

impl ListenAddress {
    /// Parses `ip:port`. `0.0.0.0` and `::` listen everywhere; any other
    /// non-loopback address is refused, because the CLI reaches its own relay
    /// over loopback and `0.0.0.0` already covers every interface.
    pub fn parse(text: &str) -> Result<Self, String> {
        let addr: std::net::SocketAddr = text.parse().map_err(|_| {
            format!("relay listen {text:?} is not an ip:port like \"127.0.0.1:8787\"")
        })?;
        let loopback = addr.ip().is_loopback();
        let unspecified = addr.ip().is_unspecified();
        if !loopback && !unspecified {
            return Err(format!(
                "relay listen {text:?} is not loopback; bind 0.0.0.0 (or ::) to reach other interfaces"
            ));
        }
        Ok(Self { addr, loopback })
    }
}

impl RelayConfig {
    /// `pairing_ttl` in milliseconds; `Err` when it does not parse or is
    /// shorter than a second, which would make pairing impossible.
    pub fn pairing_ttl_ms(&self) -> Result<u64, String> {
        let ms = crate::security::tokens::parse_ttl(&self.pairing_ttl)
            .map_err(|_| format!("relay.pairing_ttl {:?} is not a duration like \"10m\"; using \"{DEFAULT_PAIRING_TTL}\"", self.pairing_ttl))?;
        if ms < 1_000 {
            return Err(format!(
                "relay.pairing_ttl {:?} is under a second; using \"{DEFAULT_PAIRING_TTL}\"",
                self.pairing_ttl
            ));
        }
        Ok(ms)
    }

    /// `pairing_ttl` in milliseconds, the default when the value is bad.
    pub fn effective_pairing_ttl_ms(&self) -> u64 {
        self.pairing_ttl_ms().unwrap_or(DEFAULT_PAIRING_TTL_MS)
    }

    /// `max_clients` within its ceiling; the default when it is zero.
    pub fn effective_max_clients(&self) -> usize {
        match self.max_clients {
            0 => DEFAULT_MAX_CLIENTS,
            n => n.min(MAX_CLIENTS_CEILING),
        }
    }

    /// The host a pairing URL names: the listen address when it is
    /// loopback, else this machine's name on the network, resolved to an
    /// address a phone can reach; `advertise` overrides both.
    pub fn advertise_host(&self, listen: &ListenAddress, advertise: Option<&str>) -> String {
        if let Some(host) = advertise.map(str::trim).filter(|host| !host.is_empty()) {
            return host.to_owned();
        }
        if listen.loopback {
            return listen.addr.ip().to_string();
        }
        let hostname = crate::platform::hostname().unwrap_or_default();
        std::net::ToSocketAddrs::to_socket_addrs(&(hostname.as_str(), 0))
            .ok()
            .and_then(|addresses| {
                addresses
                    .map(|address| address.ip())
                    .find(|ip| ip.is_ipv4() && !ip.is_loopback())
            })
            .map(|ip| ip.to_string())
            .unwrap_or(hostname)
    }

    /// What is wrong with the `[relay]` table, in table order. A bad value is
    /// reported and then ignored, so the default applies; a bad `listen`
    /// makes `serve` refuse instead, since the default would be a different
    /// machine's choice.
    pub fn diagnostics(&self) -> Vec<String> {
        let mut problems = Vec::new();
        if let Ok(listen) = ListenAddress::parse(&self.listen) {
            if listen.addr.port() == 0 {
                problems.push(
                    "relay.listen port 0 picks a random port, which a pairing link cannot name; `orbix relay serve` will refuse"
                        .to_owned(),
                );
            }
        } else {
            problems.push(format!(
                "relay.listen {:?} is not a loopback or 0.0.0.0 ip:port like \"127.0.0.1:8787\"; `orbix relay serve` will refuse",
                self.listen
            ));
        }
        if let Err(problem) = self.pairing_ttl_ms() {
            problems.push(problem);
        }
        if self.max_clients > MAX_CLIENTS_CEILING {
            problems.push(format!(
                "relay.max_clients {} is over {MAX_CLIENTS_CEILING}; using {MAX_CLIENTS_CEILING}",
                self.max_clients
            ));
        }
        problems
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_table_defaults_to_this_machine_only() {
        let config: crate::config::Config = toml::from_str("onboarding = false\n").unwrap();
        assert_eq!(config.relay, RelayConfig::default());
        assert!(config.relay.enabled);
        assert_eq!(config.relay.diagnostics(), Vec::<String>::new());
        assert_eq!(config.relay.pairing_ttl_ms(), Ok(600_000));
        assert_eq!(config.relay.effective_max_clients(), 8);
        let listen = ListenAddress::parse(&config.relay.listen).unwrap();
        assert!(listen.loopback);
        assert_eq!(config.relay.advertise_host(&listen, None), "127.0.0.1");
        assert_eq!(
            config.relay.advertise_host(&listen, Some("relay.lan")),
            "relay.lan"
        );
        assert_eq!(
            config.relay.advertise_host(&listen, Some("  ")),
            "127.0.0.1"
        );
    }

    #[test]
    fn listen_accepts_loopback_and_unspecified_only() {
        assert!(ListenAddress::parse("127.0.0.1:8787").unwrap().loopback);
        assert!(ListenAddress::parse("[::1]:9000").unwrap().loopback);
        assert!(!ListenAddress::parse("0.0.0.0:8787").unwrap().loopback);
        assert!(!ListenAddress::parse("[::]:8787").unwrap().loopback);
        // Port 0 is how `serve --listen 127.0.0.1:0` asks for a free port.
        assert!(ListenAddress::parse("127.0.0.1:0").unwrap().loopback);
        for bad in [
            "192.168.1.5:8787",
            "127.0.0.1",
            "localhost:8787",
            "127.0.0.1:99999",
        ] {
            assert!(ListenAddress::parse(bad).is_err(), "{bad}");
        }
        let config: crate::config::Config =
            toml::from_str("[relay]\nlisten = \"0.0.0.0:0\"\n").unwrap();
        assert!(config.relay.diagnostics()[0].contains("port 0"));
    }

    #[test]
    fn diagnostics_name_the_bad_values_and_the_defaults_apply() {
        let config: crate::config::Config = toml::from_str(
            "[relay]\nlisten = \"10.0.0.1:8787\"\npairing_ttl = \"soon\"\nmax_clients = 1000\n",
        )
        .unwrap();
        let problems = config.relay.diagnostics();
        assert_eq!(problems.len(), 3, "{problems:?}");
        assert!(problems[0].contains("10.0.0.1:8787"));
        assert!(problems[1].contains("\"soon\""));
        assert!(problems[2].contains("1000"));
        assert_eq!(config.relay.effective_pairing_ttl_ms(), 600_000);
        assert_eq!(config.relay.effective_max_clients(), MAX_CLIENTS_CEILING);
        let config: crate::config::Config =
            toml::from_str("[relay]\nenabled = false\nmax_clients = 0\npairing_ttl = \"5ms\"\n")
                .unwrap();
        assert!(!config.relay.enabled);
        assert_eq!(config.relay.effective_max_clients(), 8);
        assert!(config.relay.diagnostics()[0].contains("under a second"));
        let config: crate::config::Config =
            toml::from_str("[relay]\npairing_ttl = \"90s\"\nmax_clients = 3\n").unwrap();
        assert_eq!(config.relay.pairing_ttl_ms(), Ok(90_000));
        assert_eq!(config.relay.effective_max_clients(), 3);
        assert!(config.relay.diagnostics().is_empty());
    }
}
