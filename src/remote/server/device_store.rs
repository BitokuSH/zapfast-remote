//! The paired desktops and the pairing codes not yet used (ADR-005), in one
//! private file beside the server's certificate.
//!
//! `zapfast-server pair` adds a code here, and a desktop presenting it in
//! its `Hello` within [`CODE_LIFETIME`] is admitted once: the code is
//! consumed, the desktop gets a new device id and a random 256-bit device
//! key, returned once in its `Welcome`. The file keeps only the SHA-256 of
//! each code and each key, which cannot be turned back into either; keys
//! and codes are random, so a plain digest is enough, and digests are
//! compared without stopping at the first differing byte.
//!
//! Every reader and writer (the running server's handshakes, and the
//! `pair`, `devices` and `status` commands in another process) takes an
//! exclusive lock on [`LOCK_FILE`] beside the file, reads the file afresh,
//! and replaces it in one step (a private file written, synced and renamed
//! over it), so neither loses the other's change and nobody reads half a
//! file. The running server reads it on every handshake, so a new code works
//! at once, and [`watch_revocations`] reads it every few seconds to drop the
//! connections of revoked devices.
//!
//! The file has mode 0600 in a 0700 folder on Unix; one open to others is
//! refused, never trusted. Failed codes and keys are counted per address
//! ([`RateLimiter`]). Nothing here logs a code, a key, an address or a
//! device's name; device ids are the store's own numbers.

use std::fmt;
use std::io::Write;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use super::devices::{Admitted, DeviceVerifier};
use super::hub::HubHandle;
use super::rate_limit::RateLimiter;
use crate::remote::pairing::{CODE_LIFETIME, PairingCode, PairingSecret, PairingSecretError};
use crate::remote::tls::Fingerprint;
use crate::remote::wire::{DeviceAuth, DeviceId, Hello, Refusal, Secret};

/// The store's file, in the server's own folder.
pub const DEVICES_FILE: &str = "devices.json";

/// The file every reader and writer locks first.
pub const LOCK_FILE: &str = "devices.lock";

/// How long a device name may be, in characters; longer ones are cut.
pub const MAX_NAME: usize = 64;

/// How many codes may wait at once; the oldest go first.
const MAX_CODES: usize = 32;

/// How stale a device's last-seen time may get before a connection rewrites
/// it, so a desktop reconnecting in a loop does not rewrite the file each time.
const LAST_SEEN_STEP: u64 = 60;

/// How often [`watch_revocations`] reads the file.
pub const REVOCATION_CHECK: Duration = Duration::from_secs(2);

/// The layout of the file this build writes.
const FILE_VERSION: u32 = 1;

/// Why the store could not be read or written. Names no path, code or key,
/// so it is safe to log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StoreError {
    /// Reading, locking or writing failed.
    Io(std::io::ErrorKind),
    /// The file may be read or written by others than its owner.
    OpenToOthers { mode: u32 },
    /// The file is not a device list this build can read.
    Malformed,
    /// The system's random source failed.
    Random,
    /// The address for a pairing secret is not `host:port`.
    Address,
}

impl fmt::Display for StoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(kind) => write!(formatter, "the device list: {kind}"),
            Self::OpenToOthers { mode } => write!(
                formatter,
                "the device list is open to others (mode {mode:o}); make it 0600"
            ),
            Self::Malformed => formatter.write_str("the device list could not be read"),
            Self::Random => formatter.write_str("no random numbers for a pairing code or key"),
            Self::Address => formatter.write_str("the address must be host:port"),
        }
    }
}

impl std::error::Error for StoreError {}

impl From<std::io::Error> for StoreError {
    fn from(error: std::io::Error) -> Self {
        Self::Io(error.kind())
    }
}

/// A paired device as `zapfast-server devices` lists it. Times are Unix
/// seconds.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DeviceInfo {
    pub id: DeviceId,
    /// The name the desktop gave when it paired.
    pub name: Option<String>,
    pub created: u64,
    pub last_seen: Option<u64>,
    pub revoked: Option<u64>,
}

/// What `devices revoke` did.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Revoked {
    Now,
    Already,
    Unknown,
}

/// The file's contents.
#[derive(Default, Serialize, Deserialize)]
struct Book {
    version: u32,
    /// The number the next paired device takes.
    next_device: u64,
    devices: Vec<Device>,
    codes: Vec<Code>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Device {
    id: String,
    name: Option<String>,
    /// SHA-256 of the device key, in hex.
    key_sha256: String,
    created: u64,
    last_seen: Option<u64>,
    revoked: Option<u64>,
}

#[derive(Clone, Serialize, Deserialize)]
struct Code {
    /// SHA-256 of the code, in hex.
    code_sha256: String,
    expires: u64,
}

impl Book {
    fn forget_expired_codes(&mut self, now: u64) -> bool {
        let before = self.codes.len();
        self.codes.retain(|code| code.expires > now);
        self.codes.len() != before
    }
}

/// The device list in the server's folder, and the failures counted per
/// address. Implements [`DeviceVerifier`] for the listener.
pub struct DeviceStore {
    dir: PathBuf,
    limiter: Mutex<RateLimiter>,
}

impl fmt::Debug for DeviceStore {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("DeviceStore")
            .finish_non_exhaustive()
    }
}

/// Unix seconds now.
pub fn unix_now() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |since| since.as_secs())
}

impl DeviceStore {
    /// The store in `dir` (the data directory's server folder), which is
    /// made, private, if missing. Reads the file once, so a file open to
    /// others or unreadable stops the caller now rather than at the first
    /// handshake.
    pub fn open(dir: &Path) -> Result<Self, StoreError> {
        Self::with_limiter(dir, RateLimiter::default())
    }

    /// [`open`](Self::open) with its own rate limit.
    pub fn with_limiter(dir: &Path, limiter: RateLimiter) -> Result<Self, StoreError> {
        let store = Self {
            dir: dir.to_owned(),
            limiter: Mutex::new(limiter),
        };
        store.locked(|_| ((), false))?;
        Ok(store)
    }

    /// The path of the store's file.
    pub fn path(&self) -> PathBuf {
        self.dir.join(DEVICES_FILE)
    }

    /// A new pairing code, valid for [`CODE_LIFETIME`] and one use, and the
    /// secret that carries it with `address` and `fingerprint`.
    pub fn create_code(
        &self,
        address: &str,
        fingerprint: Fingerprint,
    ) -> Result<PairingSecret, StoreError> {
        self.create_code_at(address, fingerprint, unix_now())
    }

    /// [`create_code`](Self::create_code) as if it were `now`.
    pub fn create_code_at(
        &self,
        address: &str,
        fingerprint: Fingerprint,
        now: u64,
    ) -> Result<PairingSecret, StoreError> {
        let code = PairingCode::generate().map_err(|_| StoreError::Random)?;
        let secret = PairingSecret::new(address, fingerprint, code)
            .map_err(|_: PairingSecretError| StoreError::Address)?;
        let digest = hex(&Sha256::digest(secret.code().bytes()));
        self.locked(|book| {
            book.forget_expired_codes(now);
            book.codes.push(Code {
                code_sha256: digest,
                expires: now + CODE_LIFETIME.as_secs(),
            });
            let excess = book.codes.len().saturating_sub(MAX_CODES);
            book.codes.drain(..excess);
            ((), true)
        })?;
        Ok(secret)
    }

    /// Every paired device, revoked ones included, in the order they paired.
    pub fn devices(&self) -> Result<Vec<DeviceInfo>, StoreError> {
        self.locked(|book| {
            let devices = book
                .devices
                .iter()
                .map(|device| DeviceInfo {
                    id: DeviceId(device.id.clone()),
                    name: device.name.clone(),
                    created: device.created,
                    last_seen: device.last_seen,
                    revoked: device.revoked,
                })
                .collect();
            (devices, false)
        })
    }

    /// How many pairing codes are still unused and unexpired.
    pub fn pending_codes(&self) -> Result<usize, StoreError> {
        let now = unix_now();
        self.locked(|book| {
            let pending = book.codes.iter().filter(|code| code.expires > now).count();
            (pending, false)
        })
    }

    /// Revokes device `id`: its key is refused from now on.
    pub fn revoke(&self, id: &DeviceId) -> Result<Revoked, StoreError> {
        let now = unix_now();
        self.locked(
            |book| match book.devices.iter_mut().find(|device| device.id == id.0) {
                None => (Revoked::Unknown, false),
                Some(device) if device.revoked.is_some() => (Revoked::Already, false),
                Some(device) => {
                    device.revoked = Some(now);
                    (Revoked::Now, true)
                }
            },
        )
    }

    /// The ids of the revoked devices.
    pub fn revoked(&self) -> Result<Vec<DeviceId>, StoreError> {
        self.locked(|book| {
            let revoked = book
                .devices
                .iter()
                .filter(|device| device.revoked.is_some())
                .map(|device| DeviceId(device.id.clone()))
                .collect();
            (revoked, false)
        })
    }

    /// [`DeviceVerifier::verify`] at the given times: `now` in Unix seconds
    /// for codes and last-seen, `instant` for the rate limit.
    pub fn verify_at(
        &self,
        hello: &Hello,
        peer: SocketAddr,
        now: u64,
        instant: Instant,
    ) -> Result<Admitted, Refusal> {
        let address = peer.ip();
        if let Some(wait) = self
            .limiter
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .check(address, instant)
        {
            log::debug!("a handshake was held back after repeated failures");
            return Err(Refusal::RateLimited {
                retry_after_secs: u32::try_from(wait.as_secs().max(1)).unwrap_or(u32::MAX),
            });
        }
        let result = match &hello.device {
            DeviceAuth::Pairing { code } => self.pair(code, hello.device_name.as_deref(), now),
            DeviceAuth::Device { device_id, key } => self.prove(device_id, key, now),
        };
        let result = result.unwrap_or_else(|error| {
            log::error!("{error}");
            Err(Refusal::Unavailable)
        });
        if matches!(
            result,
            Err(Refusal::BadPairingCode | Refusal::UnknownDevice)
        ) {
            self.limiter
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .fail(address, instant);
        }
        result
    }

    /// Consumes `code` and pairs a new device under `name`.
    fn pair(
        &self,
        code: &Secret,
        name: Option<&str>,
        now: u64,
    ) -> Result<Result<Admitted, Refusal>, StoreError> {
        let Some(code) = PairingCode::from_secret(code) else {
            return Ok(Err(Refusal::BadPairingCode));
        };
        let digest: [u8; 32] = Sha256::digest(code.bytes()).into();
        let mut key = Zeroizing::new([0u8; 32]);
        getrandom::fill(key.as_mut()).map_err(|_| StoreError::Random)?;
        let key_digest = hex(&Sha256::digest(key.as_slice()));
        let name = name.and_then(clean_name);
        self.locked(|book| {
            let expired = book.forget_expired_codes(now);
            let found = book
                .codes
                .iter()
                .position(|entry| unhex(&entry.code_sha256).is_some_and(|d| same(&d, &digest)));
            let Some(found) = found else {
                return (Err(Refusal::BadPairingCode), expired);
            };
            book.codes.remove(found);
            book.next_device = book.next_device.max(1);
            let id = book.next_device.to_string();
            book.next_device += 1;
            book.devices.push(Device {
                id: id.clone(),
                name,
                key_sha256: key_digest,
                created: now,
                last_seen: Some(now),
                revoked: None,
            });
            log::info!("device {id} paired");
            let admitted = Admitted {
                device: DeviceId(id),
                issued_key: Some(Secret::new(URL_SAFE_NO_PAD.encode(key.as_slice()))),
            };
            (Ok(admitted), true)
        })
    }

    /// Admits device `id` if `key` is its own and it is not revoked.
    fn prove(
        &self,
        id: &DeviceId,
        key: &Secret,
        now: u64,
    ) -> Result<Result<Admitted, Refusal>, StoreError> {
        let Some(key) = URL_SAFE_NO_PAD
            .decode(key.expose())
            .ok()
            .map(Zeroizing::new)
            .filter(|key| key.len() == 32)
        else {
            return Ok(Err(Refusal::UnknownDevice));
        };
        let digest: [u8; 32] = Sha256::digest(key.as_slice()).into();
        self.locked(|book| {
            let Some(device) = book.devices.iter_mut().find(|device| device.id == id.0) else {
                return (Err(Refusal::UnknownDevice), false);
            };
            if !unhex(&device.key_sha256).is_some_and(|stored| same(&stored, &digest)) {
                return (Err(Refusal::UnknownDevice), false);
            }
            if device.revoked.is_some() {
                return (Err(Refusal::Revoked), false);
            }
            let stale = device
                .last_seen
                .is_none_or(|seen| now.saturating_sub(seen) >= LAST_SEEN_STEP);
            if stale {
                device.last_seen = Some(now);
            }
            let admitted = Admitted {
                device: id.clone(),
                issued_key: None,
            };
            (Ok(admitted), stale)
        })
    }

    /// Runs `change` on the file's contents under the lock, writing them
    /// back when it says it changed them.
    fn locked<T>(&self, change: impl FnOnce(&mut Book) -> (T, bool)) -> Result<T, StoreError> {
        make_dir(&self.dir)?;
        let mut options = std::fs::OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        let lock = options.open(self.dir.join(LOCK_FILE))?;
        lock.lock()?;
        let path = self.path();
        let mut book = match read(&path)? {
            Some(text) => {
                let book: Book =
                    serde_json::from_slice(text.as_slice()).map_err(|_| StoreError::Malformed)?;
                if book.version != FILE_VERSION {
                    return Err(StoreError::Malformed);
                }
                book
            }
            None => Book {
                version: FILE_VERSION,
                next_device: 1,
                ..Book::default()
            },
        };
        let (out, changed) = change(&mut book);
        if changed {
            let text = Zeroizing::new(
                serde_json::to_vec_pretty(&book).map_err(|_| StoreError::Malformed)?,
            );
            write(&path, &text)?;
        }
        drop(lock);
        Ok(out)
    }
}

impl DeviceVerifier for DeviceStore {
    fn verify(&self, hello: &Hello, peer: SocketAddr) -> Result<Admitted, Refusal> {
        self.verify_at(hello, peer, unix_now(), Instant::now())
    }
}

/// Reads the store every `period` and drops the connections of revoked
/// devices, whichever process revoked them. Runs until aborted.
pub fn watch_revocations(
    store: Arc<DeviceStore>,
    hub: HubHandle,
    period: Duration,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(period);
        interval.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            interval.tick().await;
            let store = store.clone();
            match tokio::task::spawn_blocking(move || store.revoked()).await {
                Ok(Ok(revoked)) if !revoked.is_empty() => hub.disconnect_devices(revoked).await,
                Ok(Ok(_)) => {}
                Ok(Err(error)) => log::warn!("{error}"),
                Err(_) => {}
            }
        }
    })
}

/// A device name as it is kept: trimmed, without control characters or
/// those that disguise the text around them in the operator's terminal, at
/// most [`MAX_NAME`] characters; `None` when nothing is left.
fn clean_name(name: &str) -> Option<String> {
    let cleaned: String = name
        .chars()
        .filter(|c| !c.is_control() && !crate::safety::disguises(*c))
        .collect::<String>()
        .trim()
        .chars()
        .take(MAX_NAME)
        .collect();
    let cleaned = cleaned.trim_end().to_owned();
    (!cleaned.is_empty()).then_some(cleaned)
}

/// Whether two digests are equal, looking at every byte whatever the first
/// difference.
fn same(a: &[u8; 32], b: &[u8; 32]) -> bool {
    let difference = a
        .iter()
        .zip(b)
        .fold(0u8, |acc, (x, y)| std::hint::black_box(acc | (x ^ y)));
    difference == 0
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<[u8; 32]> {
    // A digest has a fingerprint's shape: 64 hexadecimal digits.
    text.parse::<Fingerprint>().ok().map(|digest| digest.0)
}

/// The file's bytes, or `None` when there is none. A file open to others is
/// refused rather than trusted.
fn read(path: &Path) -> Result<Option<Zeroizing<Vec<u8>>>, StoreError> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error.into()),
    };
    private(&file.metadata()?)?;
    let mut bytes = Zeroizing::new(Vec::new());
    std::io::Read::read_to_end(&mut file, &mut bytes)?;
    Ok(Some(bytes))
}

fn private(metadata: &std::fs::Metadata) -> Result<(), StoreError> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = metadata.permissions().mode();
        if mode & 0o077 != 0 {
            return Err(StoreError::OpenToOthers { mode: mode & 0o777 });
        }
    }
    #[cfg(not(unix))]
    let _ = metadata;
    Ok(())
}

/// Creates `dir`, private to the server's user where it is new.
fn make_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)
}

/// Replaces the file in one step: a private file beside it is written,
/// synced, then renamed over it. Only called under the lock.
fn write(path: &Path, bytes: &[u8]) -> Result<(), StoreError> {
    let mut staging = path.as_os_str().to_owned();
    staging.push(".new");
    let staging = PathBuf::from(staging);
    let _ = std::fs::remove_file(&staging);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let mut file = options.open(&staging)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .and_then(|()| std::fs::rename(&staging, path));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&staging);
        return Err(error.into());
    }
    if let Some(parent) = path.parent()
        && let Ok(directory) = std::fs::File::open(parent)
    {
        let _ = directory.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests;
