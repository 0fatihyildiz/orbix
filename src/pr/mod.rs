//! The pull request flow behind `orbix pr`: GitHub through the user's own
//! `gh` (`provider`), the record of who owns a branch (`owners`), the owner
//! resolution from that record and the live panes (`resolve`), what `gh`
//! prints (`gh`), and the fence every delivery to an agent carries (`fence`).
//! The socket methods that compose them are `crate::api::pr`.

pub(crate) mod fence;
pub(crate) mod gh;
pub(crate) mod owners;
pub(crate) mod provider;
pub(crate) mod resolve;
