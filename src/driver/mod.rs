//! Structured drivers: running an agent through a protocol instead of a keyboard.
//!
//! [`catalog`] is the tier ladder (ACP, then the native protocol, then PTY)
//! and the documented command behind each tier; the other modules speak the
//! protocols in the in-pane bridge and carry the control channel between that
//! bridge and the server.

pub(crate) mod acp;
#[cfg(unix)]
pub(crate) mod bridge;
pub(crate) mod catalog;
pub(crate) mod control;
pub(crate) mod native;
pub(crate) mod protocol;
pub(crate) mod render;

#[cfg(unix)]
pub(crate) use bridge::BridgeOptions;

pub(crate) use catalog::{
    acp_command, native_command, DriverCapabilities, DriverCommand, DriverTier,
};
