//! Who may connect: the seam between the listener's handshake and the
//! device store of step 2.4 (ADR-005).
//!
//! The listener hands each [`Hello`](crate::remote::wire::Hello)'s
//! [`DeviceAuth`] to a [`DeviceVerifier`] and serves the connection only if
//! it is admitted. Until pairing exists the server runs with [`NoDevices`],
//! which admits nobody.

use std::net::SocketAddr;

use crate::remote::wire::{DeviceAuth, DeviceId, Refusal, Secret};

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
    /// Admits the device `auth` proves, or names the refusal. `peer` is the
    /// address the connection came from, for rate limiting; never log it
    /// beside the device.
    fn verify(&self, auth: &DeviceAuth, peer: SocketAddr) -> Result<Admitted, Refusal>;
}

/// The verifier of a server with no device store: every key is unknown and
/// every pairing code wrong.
#[derive(Clone, Copy, Debug, Default)]
pub struct NoDevices;

impl DeviceVerifier for NoDevices {
    fn verify(&self, auth: &DeviceAuth, _peer: SocketAddr) -> Result<Admitted, Refusal> {
        Err(match auth {
            DeviceAuth::Pairing { .. } => Refusal::BadPairingCode,
            DeviceAuth::Device { .. } => Refusal::UnknownDevice,
        })
    }
}
