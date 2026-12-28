//! Structured drivers: running an agent through a protocol instead of a keyboard.
//!
//! [`catalog`] is the tier ladder (ACP, then the native protocol, then PTY)
//! and the documented command behind each tier; the other modules speak the
//! protocols in the in-pane bridge and carry the control channel between that
//! bridge and the server.

#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) mod acp;
#[cfg(unix)]
pub(crate) mod bridge;
pub(crate) mod catalog;
pub(crate) mod control;
pub(crate) mod hub;
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) mod native;
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) mod protocol;
#[cfg_attr(not(unix), allow(dead_code))]
pub(crate) mod render;

pub(crate) use control::{
    BridgeOptions, HANDSHAKE_TIMEOUT, MAX_SOCKET_PATH_BYTES, SERVER_PID_ENV_VAR, SOCKET_ENV_VAR,
};
pub(crate) use hub::DriverHub;

pub(crate) use catalog::{
    acp_command, native_command, negotiate, resume_plan, DriverCapabilities, DriverCommand,
    DriverPreference, DriverTier, Negotiated,
};
pub(crate) use control::DriverEvent;

/// Whether this platform can run a structured driver at all.
pub(crate) const STRUCTURED_DRIVERS: bool = cfg!(unix);
