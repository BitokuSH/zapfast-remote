//! Pairing this desktop with a server (Phase 3 step 3.3, ADR-005): the
//! pasted secret names the server and its certificate, the handshake
//! presents its one-time code, and the server answers with this device's id
//! and key, which go to the OS keyring before the pairing counts.
//!
//! [`pair`] blocks until the server has answered, so the window runs it on
//! a thread of its own. [`PairError`] names what went wrong by kind only:
//! no address, code or key.

use std::time::Duration;

use super::servers::{CredentialStore, ServerId, ServerSecrets};
use super::{Credentials, Stop};
use crate::i18n::Locale;
use crate::remote::connector::{self, ConnectError};
use crate::remote::pairing::{PairingSecret, PairingSecretError};
use crate::remote::wire::{AccountSummary, Refusal, Side};
use crate::util::{Words, words};

/// Why pairing did not happen, or why a paired server stopped answering.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairError {
    /// The pasted text is not a pairing secret this build reads.
    BadSecret(PairingSecretError),
    /// The code is wrong, expired, or used already; the server says not
    /// which.
    CodeRefused,
    /// The server's certificate is not the one the secret names.
    WrongCertificate,
    /// The two sides speak different protocols; `update` is the older one.
    VersionMismatch { update: Side },
    /// The server revoked this device, or no longer knows it.
    Revoked,
    /// The server could not be reached.
    Unreachable,
    /// Too many failed attempts from this address.
    RateLimited { retry_after_secs: u32 },
    /// The server could not read its device list; try again later.
    Unavailable,
    /// The server welcomed the code without issuing a key.
    NoKey,
    /// The OS keyring did not keep the key.
    Keyring,
}

impl PairError {
    /// What the person reads about it, in `locale`.
    pub fn text(self, locale: Locale) -> String {
        match self {
            Self::BadSecret(PairingSecretError::Format) => {
                words(locale, Words::PairingSecretOtherVersion)
            }
            Self::BadSecret(_) => words(locale, Words::PairingSecretBad),
            Self::CodeRefused => words(locale, Words::PairingCodeRefused),
            Self::WrongCertificate => words(locale, Words::ServerWrongCertificate),
            Self::VersionMismatch {
                update: Side::Client,
            } => words(locale, Words::ServerNewer),
            Self::VersionMismatch {
                update: Side::Server,
            } => words(locale, Words::ServerOlder),
            Self::Revoked => words(locale, Words::DeviceRevoked),
            Self::Unreachable => words(locale, Words::ServerUnreachable),
            Self::RateLimited { retry_after_secs } => {
                let minutes = retry_after_secs.div_ceil(60).max(1);
                words(locale, Words::ServerRateLimited).replace("{minutes}", &minutes.to_string())
            }
            Self::Unavailable => words(locale, Words::ServerUnavailable),
            Self::NoKey => words(locale, Words::ServerCouldNot),
            Self::Keyring => words(locale, Words::KeyringUnavailable),
        }
    }

    /// Why a link stopped for good, as the same message.
    pub fn from_stop(stop: Stop) -> Option<Self> {
        match stop {
            Stop::Revoked | Stop::UnknownDevice => Some(Self::Revoked),
            Stop::VersionMismatch { update } => Some(Self::VersionMismatch { update }),
            Stop::WrongCertificate => Some(Self::WrongCertificate),
            Stop::BadPairingCode => Some(Self::CodeRefused),
            Stop::Closed => None,
        }
    }
}

impl From<&ConnectError> for PairError {
    fn from(error: &ConnectError) -> Self {
        match error {
            ConnectError::WrongCertificate => Self::WrongCertificate,
            ConnectError::Refused(Refusal::BadPairingCode) => Self::CodeRefused,
            ConnectError::Refused(Refusal::VersionMismatch { update, .. }) => {
                Self::VersionMismatch { update: *update }
            }
            ConnectError::Refused(Refusal::Revoked | Refusal::UnknownDevice) => Self::Revoked,
            ConnectError::Refused(Refusal::RateLimited { retry_after_secs }) => Self::RateLimited {
                retry_after_secs: *retry_after_secs,
            },
            ConnectError::Refused(Refusal::Unavailable) => Self::Unavailable,
            ConnectError::Network(_)
            | ConnectError::Tls
            | ConnectError::WebSocket
            | ConnectError::Unexpected
            | ConnectError::Closed
            | ConnectError::TimedOut => Self::Unreachable,
        }
    }
}

/// A pairing that worked: the server's accounts as its `Welcome` listed
/// them, for the window to offer.
#[derive(Clone, Debug)]
pub struct Paired {
    pub accounts: Vec<AccountSummary>,
}

/// What one pairing needs.
pub struct PairRequest {
    pub secret: PairingSecret,
    /// The name the server lists this device under.
    pub device_name: String,
    pub app_version: String,
    pub locale: Locale,
    /// The id this computer gives the server once paired.
    pub server: ServerId,
}

impl std::fmt::Debug for PairRequest {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PairRequest")
            .field("secret", &self.secret)
            .field("server", &self.server)
            .finish_non_exhaustive()
    }
}

/// How long the closing handshake after pairing may take.
const CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// Pairs with the server `request.secret` names and keeps the issued key in
/// `store` under `request.server`. Blocks until the server answers (at most
/// [`connector::CONNECT_TIMEOUT`]); call it off the window's thread.
pub fn pair(request: PairRequest, store: &dyn CredentialStore) -> Result<Paired, PairError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|_| PairError::Unreachable)?;
    let hello = request.secret.hello(
        request.app_version,
        request.locale,
        Some(request.device_name),
    );
    let address = request.secret.address().to_owned();
    let fingerprint = request.secret.fingerprint();
    let welcomed = runtime.block_on(async {
        match connector::connect(&address, fingerprint, hello).await {
            Ok((mut link, welcome)) => {
                use crate::remote::transport::Transport;
                let _ = tokio::time::timeout(CLOSE_TIMEOUT, link.close()).await;
                Ok(welcome)
            }
            Err(error) => Err(error),
        }
    });
    let welcome = welcomed.map_err(|error| {
        log::info!("pairing failed: {error}");
        PairError::from(&error)
    })?;
    let key = welcome.device_key.ok_or(PairError::NoKey)?;
    let secrets = ServerSecrets {
        address,
        fingerprint,
        credentials: Credentials {
            device_id: welcome.device_id,
            key,
        },
    };
    store.save(&request.server, secrets).map_err(|error| {
        log::warn!("the device key could not be kept: {error}");
        PairError::Keyring
    })?;
    log::info!("paired with server {}", request.server.0);
    Ok(Paired {
        accounts: welcome.accounts,
    })
}

/// Reads pasted text as a pairing secret.
pub fn parse(text: &str) -> Result<PairingSecret, PairError> {
    PairingSecret::parse(text).map_err(PairError::BadSecret)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_refusal_has_its_own_message() {
        let locale = Locale::English;
        let cases = [
            (
                PairError::BadSecret(PairingSecretError::NotASecret),
                "isn't a ZapFast pairing secret",
            ),
            (
                PairError::BadSecret(PairingSecretError::Format),
                "another version",
            ),
            (PairError::CodeRefused, "expired"),
            (PairError::WrongCertificate, "certificate"),
            (
                PairError::VersionMismatch {
                    update: Side::Client,
                },
                "Update ZapFast",
            ),
            (
                PairError::VersionMismatch {
                    update: Side::Server,
                },
                "Update the server",
            ),
            (PairError::Revoked, "revoked"),
            (PairError::Unreachable, "reach"),
            (
                PairError::RateLimited {
                    retry_after_secs: 90,
                },
                "2 min",
            ),
            (PairError::Unavailable, "try again"),
            (PairError::Keyring, "keyring"),
        ];
        let mut seen = std::collections::HashSet::new();
        for (error, wanted) in cases {
            let text = error.text(locale);
            assert!(text.contains(wanted), "{error:?}: {text}");
            assert!(!text.contains('\u{2014}'), "no em dash: {text}");
            assert!(seen.insert(text), "{error:?} has a message of its own");
        }
    }

    #[test]
    fn connection_failures_map_to_their_kind() {
        use std::io::ErrorKind;
        let cases = [
            (
                ConnectError::Network(ErrorKind::ConnectionRefused),
                PairError::Unreachable,
            ),
            (ConnectError::TimedOut, PairError::Unreachable),
            (ConnectError::WrongCertificate, PairError::WrongCertificate),
            (
                ConnectError::Refused(Refusal::BadPairingCode),
                PairError::CodeRefused,
            ),
            (ConnectError::Refused(Refusal::Revoked), PairError::Revoked),
            (
                ConnectError::Refused(Refusal::UnknownDevice),
                PairError::Revoked,
            ),
            (
                ConnectError::Refused(Refusal::Unavailable),
                PairError::Unavailable,
            ),
            (
                ConnectError::Refused(Refusal::RateLimited {
                    retry_after_secs: 5,
                }),
                PairError::RateLimited {
                    retry_after_secs: 5,
                },
            ),
            (
                ConnectError::Refused(Refusal::VersionMismatch {
                    server: 2,
                    client: 1,
                    update: Side::Client,
                }),
                PairError::VersionMismatch {
                    update: Side::Client,
                },
            ),
        ];
        for (error, wanted) in cases {
            assert_eq!(PairError::from(&error), wanted, "{error:?}");
        }
        assert_eq!(
            PairError::from_stop(Stop::UnknownDevice),
            Some(PairError::Revoked)
        );
        assert_eq!(PairError::from_stop(Stop::Closed), None);
        assert_eq!(
            parse("hello").err(),
            Some(PairError::BadSecret(PairingSecretError::NotASecret))
        );
    }
}
