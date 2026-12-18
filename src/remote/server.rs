//! The server's side of remote mode (Phase 2): the hub that runs every
//! account's worker and serves the desktops connected to it, and the data
//! directory it keeps them in.
//!
//! The protocol is private to ZapFast's own desktop app (ADR-001): nothing
//! here is an API for other programs, and no part of the server reads,
//! exports or sends messages on its own.

use std::fmt;

pub mod data;
pub mod engine;
pub mod files;
pub mod routes;

pub use data::DataDir;
pub use engine::{Engine, WhatsApp};

/// A connection to the hub, numbered from one in the order they attach.
/// Safe to log: it names no device key or address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnectionId(pub u64);

impl fmt::Display for ConnectionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}
