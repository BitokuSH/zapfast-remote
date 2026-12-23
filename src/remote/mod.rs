//! Remote mode: a ZapFast client that talks to a `zapfast-server` over the
//! network instead of running the WhatsApp engine in its own process.
//! The server owns the account, the archive, and the connection to WhatsApp;
//! the client draws the interface and sends the person's actions.
//! Both sides must speak the same [`PROTOCOL_VERSION`].

/// Version of the wire protocol between a remote client and the server.
pub const PROTOCOL_VERSION: u32 = 6;

pub mod bytes;
pub mod classify;
#[cfg(feature = "remote")]
pub mod client;
#[cfg(any(feature = "remote", feature = "server"))]
pub mod codec;
#[cfg(any(feature = "remote", all(test, feature = "server")))]
pub mod connector;
pub mod convert;
#[cfg(feature = "server")]
pub mod key_file;
#[cfg(any(feature = "remote", feature = "server"))]
pub mod media;
#[cfg(any(feature = "remote", feature = "server"))]
pub mod pairing;
pub mod recording;
#[cfg(feature = "remote")]
pub mod replica;
#[cfg(feature = "server")]
pub mod server;
#[cfg(any(feature = "remote", feature = "server"))]
pub mod tls;
#[cfg(any(feature = "remote", feature = "server"))]
pub mod transport;
#[cfg(any(feature = "remote", feature = "server"))]
pub mod upgrade;
pub mod waker;
#[cfg(any(feature = "remote", feature = "server"))]
pub mod websocket;
pub mod wire;

#[cfg(test)]
mod coverage;
#[cfg(all(test, any(feature = "remote", feature = "server")))]
pub(crate) mod fuzz;
#[cfg(test)]
mod loopback_tests;
