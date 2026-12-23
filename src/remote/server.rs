//! The server's side of remote mode (Phase 2): the hub that runs every
//! account's worker and serves the desktops connected to it, the listener
//! they connect to, and the data directory it keeps them in.
//!
//! The protocol is private to ZapFast's own desktop app (ADR-001): nothing
//! here is an API for other programs, and no part of the server reads,
//! exports or sends messages on its own.

use std::fmt;

pub mod blobs;
pub mod calls;
pub mod data;
pub mod device_store;
pub mod devices;
pub mod doorway;
pub mod engine;
pub mod files;
pub mod hub;
pub mod identity;
pub mod listener;
pub mod media;
pub mod outgoing;
pub mod presence;
pub mod rate_limit;
pub mod receipts;
pub mod routes;
#[cfg(any(test, feature = "demo"))]
pub mod sample;
pub mod shutdown;
pub mod snapshots;
pub mod uploads;

#[cfg(test)]
mod tests;

pub use data::DataDir;
pub use device_store::{DeviceStore, watch_revocations};
pub use devices::{Admitted, DeviceVerifier, NoDevices};
pub use engine::{Engine, WhatsApp};
pub use hub::{Hub, HubConfig, HubHandle, start};
pub use identity::Identity;
pub use listener::{ListenerConfig, Listening, listen};

/// A connection to the hub, numbered from one in the order they attach.
/// Safe to log: it names no device key or address.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ConnectionId(pub u64);

impl fmt::Display for ConnectionId {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "{}", self.0)
    }
}
