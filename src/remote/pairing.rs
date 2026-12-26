//! The pairing secret (ADR-005): the text `zapfast-server pair` prints and
//! the person pastes into the desktop app once.
//!
//! ```text
//! zapfast-remote:1:<base64url( host:port | cert-sha256 | pairing-code )>
//! ```
//!
//! The base64url part (no padding) encodes, in this order:
//!
//! - one byte, the length of the address (1 to 255);
//! - the address the desktop dials, `host:port`, in UTF-8;
//! - the 32 bytes of the server certificate's SHA-256 fingerprint, which the
//!   desktop pins ([`tls`](super::tls));
//! - the 16 bytes of the one-time pairing code.
//!
//! The code is a secret until it is used or expires ([`CODE_LIFETIME`]), so
//! [`PairingSecret`] and [`PairingCode`] print neither it nor the address
//! from `Debug`, and nothing here implements `Display`: the text exists only
//! where [`PairingSecret::to_text`] is asked for it.

use std::fmt;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use zeroize::{Zeroize, Zeroizing};

use super::tls::Fingerprint;
use super::wire::{DeviceAuth, Hello, Secret};

/// What every pairing secret starts with.
pub const PREFIX: &str = "zapfast-remote:";

/// The version of the secret's layout this build reads and writes.
pub const FORMAT: u32 = 1;

/// How long a pairing code stays valid after `zapfast-server pair` makes it.
pub const CODE_LIFETIME: Duration = Duration::from_secs(10 * 60);

/// How many bytes a pairing code has (128 bits, ADR-005).
pub const CODE_LEN: usize = 16;

/// The one-time code a new desktop presents. Its `Debug` hides it.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingCode([u8; CODE_LEN]);

impl PairingCode {
    /// A new code from the system's random source.
    pub fn generate() -> Result<Self, getrandom::Error> {
        let mut bytes = [0; CODE_LEN];
        getrandom::fill(&mut bytes)?;
        Ok(Self(bytes))
    }

    pub fn from_bytes(bytes: [u8; CODE_LEN]) -> Self {
        Self(bytes)
    }

    /// The code's bytes. Never log them.
    pub fn bytes(&self) -> &[u8; CODE_LEN] {
        &self.0
    }

    /// The code as `Hello` carries it: base64url without padding.
    pub fn to_secret(&self) -> Secret {
        Secret::new(URL_SAFE_NO_PAD.encode(self.0))
    }

    /// The code a `Hello` carried, if it has the shape of one.
    pub fn from_secret(secret: &Secret) -> Option<Self> {
        let mut decoded = Zeroizing::new(URL_SAFE_NO_PAD.decode(secret.expose()).ok()?);
        let bytes: [u8; CODE_LEN] = decoded.as_slice().try_into().ok()?;
        decoded.zeroize();
        Some(Self(bytes))
    }
}

impl Drop for PairingCode {
    fn drop(&mut self) {
        self.0.zeroize();
    }
}

impl fmt::Debug for PairingCode {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("PairingCode(<redacted>)")
    }
}

/// Everything a desktop needs to pair: where the server is, which
/// certificate is its own, and the one-time code.
#[derive(Clone, PartialEq, Eq)]
pub struct PairingSecret {
    address: String,
    fingerprint: Fingerprint,
    code: PairingCode,
}

/// Why text is not a pairing secret. Holds none of the text, so it is safe
/// to show or log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PairingSecretError {
    /// It does not start with `zapfast-remote:`.
    NotASecret,
    /// It is a pairing secret of a layout this build does not know.
    Format,
    /// The part after the version is not base64url.
    Encoding,
    /// The decoded bytes are too short, too long, or name no address.
    Length,
    /// The address is not `host:port` in UTF-8.
    Address,
}

impl fmt::Display for PairingSecretError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::NotASecret => "this is not a ZapFast pairing secret",
            Self::Format => "this pairing secret comes from another ZapFast version",
            Self::Encoding | Self::Length => "this pairing secret is damaged or incomplete",
            Self::Address => "this pairing secret names no server address",
        })
    }
}

impl std::error::Error for PairingSecretError {}

impl PairingSecret {
    /// A secret for `address` (`host:port`), checked as [`parse`](Self::parse)
    /// would check it.
    pub fn new(
        address: impl Into<String>,
        fingerprint: Fingerprint,
        code: PairingCode,
    ) -> Result<Self, PairingSecretError> {
        let address = address.into();
        check_address(&address)?;
        Ok(Self {
            address,
            fingerprint,
            code,
        })
    }

    /// Reads a pasted secret. Spaces and line breaks around it are ignored.
    pub fn parse(text: &str) -> Result<Self, PairingSecretError> {
        let rest = text
            .trim()
            .strip_prefix(PREFIX)
            .ok_or(PairingSecretError::NotASecret)?;
        let (version, payload) = rest.split_once(':').ok_or(PairingSecretError::Format)?;
        if version.parse::<u32>().ok() != Some(FORMAT) {
            return Err(PairingSecretError::Format);
        }
        let bytes = Zeroizing::new(
            URL_SAFE_NO_PAD
                .decode(payload)
                .map_err(|_| PairingSecretError::Encoding)?,
        );
        let (&length, rest) = bytes.split_first().ok_or(PairingSecretError::Length)?;
        let length = usize::from(length);
        if length == 0 || rest.len() != length + 32 + CODE_LEN {
            return Err(PairingSecretError::Length);
        }
        let (address, rest) = rest.split_at(length);
        let (fingerprint, code) = rest.split_at(32);
        let address = std::str::from_utf8(address)
            .map_err(|_| PairingSecretError::Address)?
            .to_owned();
        check_address(&address)?;
        let fingerprint = Fingerprint(
            fingerprint
                .try_into()
                .map_err(|_| PairingSecretError::Length)?,
        );
        let code = PairingCode(code.try_into().map_err(|_| PairingSecretError::Length)?);
        Ok(Self {
            address,
            fingerprint,
            code,
        })
    }

    /// The secret as the person pastes it. Never log it.
    pub fn to_text(&self) -> Zeroizing<String> {
        let mut bytes = Zeroizing::new(Vec::with_capacity(1 + self.address.len() + 32 + CODE_LEN));
        // `check_address` keeps it within one byte's count.
        bytes.push(self.address.len() as u8);
        bytes.extend_from_slice(self.address.as_bytes());
        bytes.extend_from_slice(&self.fingerprint.0);
        bytes.extend_from_slice(&self.code.0);
        let mut text = Zeroizing::new(format!("{PREFIX}{FORMAT}:"));
        URL_SAFE_NO_PAD.encode_string(bytes.as_slice(), &mut text);
        text
    }

    /// The address to dial, `host:port`.
    pub fn address(&self) -> &str {
        &self.address
    }

    /// The fingerprint of the certificate to pin.
    pub fn fingerprint(&self) -> Fingerprint {
        self.fingerprint
    }

    pub fn code(&self) -> &PairingCode {
        &self.code
    }

    /// The `Hello` that pairs a desktop with this secret, under `device_name`
    /// in the server's device list.
    pub fn hello(
        &self,
        app_version: impl Into<String>,
        locale: crate::i18n::Locale,
        device_name: Option<String>,
    ) -> Hello {
        Hello::new(
            app_version,
            DeviceAuth::Pairing {
                code: self.code.to_secret(),
            },
            locale,
            device_name,
        )
    }
}

impl fmt::Debug for PairingSecret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PairingSecret")
            .field("address", &"<redacted>")
            .field("fingerprint", &self.fingerprint)
            .field("code", &self.code)
            .finish()
    }
}

/// `host:port`, with a host, a port, and no more than one length byte holds.
/// A URL (`https://host:port`) is refused: nothing could be reached there.
fn check_address(address: &str) -> Result<(), PairingSecretError> {
    if address.is_empty() || address.len() > usize::from(u8::MAX) {
        return Err(PairingSecretError::Address);
    }
    if address.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return Err(PairingSecretError::Address);
    }
    let (host, port) = address
        .rsplit_once(':')
        .ok_or(PairingSecretError::Address)?;
    if host.is_empty() || host == "[]" || host.contains('/') || port.parse::<u16>().is_err() {
        return Err(PairingSecretError::Address);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PairingSecret {
        PairingSecret::new(
            "server.example:47130",
            Fingerprint([7; 32]),
            PairingCode::from_bytes([0xa5; CODE_LEN]),
        )
        .unwrap()
    }

    #[test]
    fn a_secret_round_trips() {
        let secret = fixture();
        let text = secret.to_text();
        assert!(text.starts_with("zapfast-remote:1:"), "{}", *text);
        assert!(
            text["zapfast-remote:1:".len()..]
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
        );
        let parsed = PairingSecret::parse(&format!("  {}\n", *text)).unwrap();
        assert_eq!(parsed, secret);
        assert_eq!(parsed.address(), "server.example:47130");
        assert_eq!(parsed.fingerprint(), Fingerprint([7; 32]));
        assert_eq!(parsed.code().bytes(), &[0xa5; CODE_LEN]);

        for address in [
            "[::1]:1",
            "192.0.2.4:443",
            &format!("{}:1", "h".repeat(253)),
        ] {
            let secret = PairingSecret::new(
                address,
                Fingerprint([1; 32]),
                PairingCode::generate().unwrap(),
            )
            .unwrap();
            assert_eq!(PairingSecret::parse(&secret.to_text()).unwrap(), secret);
        }
    }

    #[test]
    fn the_code_round_trips_through_hello() {
        let secret = fixture();
        let hello = secret.hello("test", crate::i18n::Locale::default(), Some("Desk".into()));
        let DeviceAuth::Pairing { code } = &hello.device else {
            panic!("a pairing hello");
        };
        assert_eq!(PairingCode::from_secret(code).as_ref(), Some(secret.code()));
        assert_eq!(hello.device_name.as_deref(), Some("Desk"));
        assert_eq!(PairingCode::from_secret(&Secret::new("short")), None);
        assert_eq!(PairingCode::from_secret(&Secret::new("!!")), None);
    }

    #[test]
    fn other_text_is_refused_by_kind() {
        let text = fixture().to_text();
        let payload = &text["zapfast-remote:1:".len()..];
        let encode = |bytes: &[u8]| format!("zapfast-remote:1:{}", URL_SAFE_NO_PAD.encode(bytes));
        let cases: Vec<(String, PairingSecretError)> = vec![
            (String::new(), PairingSecretError::NotASecret),
            ("hello".into(), PairingSecretError::NotASecret),
            (payload.to_owned(), PairingSecretError::NotASecret),
            ("zapfast-remote:".into(), PairingSecretError::Format),
            (
                format!("zapfast-remote:2:{payload}"),
                PairingSecretError::Format,
            ),
            (
                format!("zapfast-remote:x:{payload}"),
                PairingSecretError::Format,
            ),
            ("zapfast-remote:1:***".into(), PairingSecretError::Encoding),
            (
                format!("zapfast-remote:1:{payload}="),
                PairingSecretError::Encoding,
            ),
            ("zapfast-remote:1:".into(), PairingSecretError::Length),
            (
                format!("zapfast-remote:1:{}", &payload[..payload.len() - 4]),
                PairingSecretError::Length,
            ),
            (encode(&[0; 49]), PairingSecretError::Length),
            (
                encode(&[[4].as_slice(), b"\xff\xfe:1", &[0; 48]].concat()),
                PairingSecretError::Address,
            ),
            (
                encode(&[[4].as_slice(), b"host", &[0; 48]].concat()),
                PairingSecretError::Address,
            ),
            (
                encode(&[[8].as_slice(), b"h:999999", &[0; 48]].concat()),
                PairingSecretError::Address,
            ),
        ];
        for (text, error) in cases {
            assert_eq!(PairingSecret::parse(&text), Err(error), "{text}");
        }
        for address in [
            "",
            "host",
            ":1",
            "host:",
            "host:port",
            "a b:1",
            "h:65536",
            "https://host:1",
            "host/path:1",
        ] {
            assert_eq!(
                PairingSecret::new(
                    address,
                    Fingerprint([0; 32]),
                    PairingCode::from_bytes([0; 16])
                ),
                Err(PairingSecretError::Address),
                "{address}"
            );
        }
        let long = format!("{}:1", "h".repeat(254));
        assert_eq!(
            PairingSecret::new(long, Fingerprint([0; 32]), PairingCode::from_bytes([0; 16])),
            Err(PairingSecretError::Address)
        );
    }

    #[test]
    fn debug_shows_neither_the_code_nor_the_address() {
        let secret = fixture();
        let code = secret.code().to_secret();
        for shown in [format!("{secret:?}"), format!("{:?}", secret.code())] {
            assert!(!shown.contains(code.expose()), "{shown}");
            assert!(!shown.contains("server.example"), "{shown}");
            assert!(!shown.contains("a5"), "{shown}");
            assert!(!shown.contains("165"), "{shown}");
        }
        assert!(format!("{secret:?}").contains(&Fingerprint([7; 32]).to_string()));
        let hello = secret.hello("test", crate::i18n::Locale::default(), None);
        assert!(!format!("{hello:?}").contains(code.expose()));
    }
}
