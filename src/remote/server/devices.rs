//! Who may connect: the seam between the listener's handshake and the
//! device store (ADR-005).
//!
//! The listener hands each [`Hello`] to a [`DeviceVerifier`] and serves the
//! connection only if it is admitted. The server runs with the
//! [`DeviceStore`](super::DeviceStore); [`NoDevices`] admits nobody.

use std::net::SocketAddr;

use crate::remote::wire::{DeviceAuth, DeviceId, Hello, Refusal, Secret};

/// A device the verifier let in.
#[derive(Clone, Debug)]
pub struct Admitted {
    pub device: DeviceId,
    /// The key issued to a device that has just paired, which its `Welcome`
    /// carries once; `None` for a device that proved a key it already had.
    pub issued_key: Option<Secret>,
}

/// Decides whether a handshake's device may connect.
pub trait DeviceVerifier: Send + Sync + 'static {
    /// Admits the device `hello` proves, or names the refusal. `peer` is the
    /// address the connection came from, for rate limiting; never log it
    /// beside the device. It may block briefly on files: the listener calls
    /// it off the async threads.
    fn verify(&self, hello: &Hello, peer: SocketAddr) -> Result<Admitted, Refusal>;
}

/// The verifier of a server with no device store: every key is unknown and
/// every pairing code wrong.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoDevices;

impl DeviceVerifier for NoDevices {
    fn verify(&self, hello: &Hello, _peer: SocketAddr) -> Result<Admitted, Refusal> {
        Err(match hello.device {
            DeviceAuth::Pairing { .. } => Refusal::BadPairingCode,
            DeviceAuth::Device { .. } => Refusal::UnknownDevice,
        })
    }
}
