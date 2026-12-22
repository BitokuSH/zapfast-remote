//! The servers this desktop has paired with, and one [`RemoteLink`] to each
//! (Phase 3 steps 3.2 and 3.3).
//!
//! A [`ServerRegistry`] lists each paired server under an id this computer
//! gave it (`s1`, `s2`, ...) with the name shown for it, and nothing else:
//! where the server is, its certificate's fingerprint and this device's id
//! and key are [`ServerSecrets`], which a [`CredentialStore`] keeps. On a
//! desktop that is the OS keyring ([`KeyringCredentials`], under the same
//! service as the archive keys), never a settings file (ADR-005); tests use
//! [`MemoryCredentials`].
//!
//! [`ServerLinks`] opens a server's link the first time one of its accounts
//! opens and hands the same link to every later account of that server, so
//! a desktop holds one connection per server however many of its accounts
//! it shows (ADR-004).
//!
//! `Debug` shows no address and no key; logs name servers by their id only.

use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};

use keyring_core::api::CredentialStore as KeyringStore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use zeroize::Zeroize;

use super::{Credentials, LinkConfig, Reach, RemoteAccount, RemoteLink, ServerState, Timing};
use crate::backend::{Backend, Waker};
use crate::i18n::Locale;
use crate::paths::AccountDirs;
use crate::remote::tls::Fingerprint;
use crate::remote::wire::{DeviceId, RemoteAccountId, Secret};
use crate::settings::RemoteAccountRef;

/// The keyring service the device keys are kept under, the archive keys'.
const KEYRING_SERVICE: &str = "rocks.zapfast.ZapFast";

/// A paired server as this computer names it. Not the server's own name for
/// itself: two desktops may number one server differently.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ServerId(pub String);

impl ServerId {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// One paired server, as the registry file lists it: no address, no
/// fingerprint, no key.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedServer {
    pub id: ServerId,
    /// What the person calls it, shown in Settings and the account switcher.
    pub name: String,
}

/// What pairing with a server gave this device, kept in the OS keyring:
/// where the server is, which certificate is its own, and the device's id
/// and key. `Debug` shows the fingerprint and the device id only.
#[derive(Clone, PartialEq, Eq)]
pub struct ServerSecrets {
    /// `host:port`.
    pub address: String,
    pub fingerprint: Fingerprint,
    pub credentials: Credentials,
}

impl std::fmt::Debug for ServerSecrets {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServerSecrets")
            .field("fingerprint", &self.fingerprint)
            .field("credentials", &self.credentials)
            .finish_non_exhaustive()
    }
}

/// The paired servers, in the order they were paired.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ServerRegistry {
    #[serde(default)]
    pub servers: Vec<PairedServer>,
}

impl ServerRegistry {
    /// Reads the registry at `path`; a missing file is an empty registry.
    pub fn load(path: &Path) -> std::io::Result<Self> {
        match std::fs::read_to_string(path) {
            Ok(contents) => serde_json::from_str(&contents).map_err(std::io::Error::other),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Self::default()),
            Err(error) => Err(error),
        }
    }

    /// The file's contents, for the caller's file writer.
    pub fn contents(&self) -> std::io::Result<String> {
        serde_json::to_string_pretty(self).map_err(std::io::Error::other)
    }

    pub fn get(&self, id: &ServerId) -> Option<&PairedServer> {
        self.servers.iter().find(|server| server.id == *id)
    }

    /// The id the next paired server gets: one past the highest listed, so
    /// a forgotten id is not given out again while a later one is listed.
    pub fn next_id(&self) -> ServerId {
        let next = self
            .servers
            .iter()
            .filter_map(|server| server.id.0.strip_prefix('s')?.parse::<u32>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        ServerId(format!("s{next}"))
    }

    /// Lists a newly paired server under the next free id.
    pub fn add(&mut self, name: String) -> ServerId {
        let id = self.next_id();
        self.insert(id.clone(), name);
        id
    }

    /// Lists a server under `id`, renaming it if it is listed already.
    pub fn insert(&mut self, id: ServerId, name: String) {
        match self.servers.iter_mut().find(|server| server.id == id) {
            Some(known) => known.name = name,
            None => self.servers.push(PairedServer { id, name }),
        }
    }

    /// Forgets a server; whether it was listed.
    pub fn remove(&mut self, id: &ServerId) -> bool {
        let before = self.servers.len();
        self.servers.retain(|server| server.id != *id);
        self.servers.len() != before
    }
}

/// Where each paired server's [`ServerSecrets`] are kept. Calls may wait on
/// the OS keyring, so the window makes them off its thread where it can.
pub trait CredentialStore: Send + Sync {
    /// The secrets of `server`, if this computer has them.
    fn secrets(&self, server: &ServerId) -> Option<ServerSecrets>;
    /// Keeps the secrets a pairing issued for `server`.
    fn save(&self, server: &ServerId, secrets: ServerSecrets) -> std::io::Result<()>;
    /// Forgets `server`'s secrets; a server without any is not an error.
    fn forget(&self, server: &ServerId) -> std::io::Result<()>;
}

/// Secrets held in memory only, for tests and the demo. `Debug` counts them.
#[derive(Default)]
pub struct MemoryCredentials {
    by_server: Mutex<HashMap<ServerId, ServerSecrets>>,
}

impl MemoryCredentials {
    fn locked(&self) -> std::sync::MutexGuard<'_, HashMap<ServerId, ServerSecrets>> {
        self.by_server
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

impl std::fmt::Debug for MemoryCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "MemoryCredentials({})", self.locked().len())
    }
}

impl CredentialStore for MemoryCredentials {
    fn secrets(&self, server: &ServerId) -> Option<ServerSecrets> {
        self.locked().get(server).cloned()
    }

    fn save(&self, server: &ServerId, secrets: ServerSecrets) -> std::io::Result<()> {
        self.locked().insert(server.clone(), secrets);
        Ok(())
    }

    fn forget(&self, server: &ServerId) -> std::io::Result<()> {
        self.locked().remove(server);
        Ok(())
    }
}

/// The stand-in when the OS keyring cannot be opened: nothing is found, and
/// a pairing fails instead of keeping its key where it would be lost.
#[derive(Debug, Default)]
pub struct NoKeyring;

impl CredentialStore for NoKeyring {
    fn secrets(&self, _: &ServerId) -> Option<ServerSecrets> {
        None
    }

    fn save(&self, _: &ServerId, _: ServerSecrets) -> std::io::Result<()> {
        Err(std::io::Error::other("the OS keyring is not available"))
    }

    fn forget(&self, _: &ServerId) -> std::io::Result<()> {
        Ok(())
    }
}

/// One keyring entry's contents. Wiped when dropped.
#[derive(Serialize, Deserialize)]
struct StoredSecrets {
    address: String,
    fingerprint: String,
    device_id: String,
    key: String,
}

impl Drop for StoredSecrets {
    fn drop(&mut self) {
        self.address.zeroize();
        self.device_id.zeroize();
        self.key.zeroize();
    }
}

/// Each paired server's secrets in the OS keyring, one entry per server,
/// named by a digest of this profile's folder and the server's id (never an
/// address). Entries are read once and remembered for the session.
pub struct KeyringCredentials {
    store: Arc<KeyringStore>,
    profile: String,
    known: Mutex<HashMap<ServerId, ServerSecrets>>,
}

impl std::fmt::Debug for KeyringCredentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("KeyringCredentials")
            .finish_non_exhaustive()
    }
}

impl KeyringCredentials {
    /// Entries in `store` for the profile whose settings live in `config`.
    pub fn new(store: Arc<KeyringStore>, config: &Path) -> Self {
        // Separate profiles must not share entries; the name holds a digest,
        // never the folder's path.
        let folder = config.canonicalize().unwrap_or_else(|_| config.to_owned());
        let digest = Sha256::digest(folder.as_os_str().as_encoded_bytes());
        let profile = digest[..8]
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        Self {
            store,
            profile,
            known: Mutex::new(HashMap::new()),
        }
    }

    /// The OS keyring's entries for the profile in `config`.
    pub fn open(config: &Path) -> std::io::Result<Self> {
        Ok(Self::new(os_store()?, config))
    }

    fn known(&self) -> std::sync::MutexGuard<'_, HashMap<ServerId, ServerSecrets>> {
        self.known
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn entry(&self, server: &ServerId) -> std::io::Result<keyring_core::Entry> {
        self.store
            .build(
                KEYRING_SERVICE,
                &format!("server-{}-{}", self.profile, server.0),
                None,
            )
            .map_err(keyring_failure)
    }

    fn read(&self, server: &ServerId) -> std::io::Result<Option<ServerSecrets>> {
        let bytes = match self.entry(server)?.get_secret() {
            Ok(bytes) => zeroize::Zeroizing::new(bytes),
            Err(keyring_core::Error::NoEntry) => return Ok(None),
            Err(error) => return Err(keyring_failure(error)),
        };
        let stored: StoredSecrets = serde_json::from_slice(&bytes).map_err(|_| invalid_entry())?;
        let fingerprint = stored
            .fingerprint
            .parse::<Fingerprint>()
            .map_err(|_| invalid_entry())?;
        Ok(Some(ServerSecrets {
            address: stored.address.clone(),
            fingerprint,
            credentials: Credentials {
                device_id: DeviceId(stored.device_id.clone()),
                key: Secret::new(stored.key.clone()),
            },
        }))
    }
}

impl CredentialStore for KeyringCredentials {
    fn secrets(&self, server: &ServerId) -> Option<ServerSecrets> {
        if let Some(known) = self.known().get(server) {
            return Some(known.clone());
        }
        match self.read(server) {
            Ok(Some(secrets)) => {
                self.known().insert(server.clone(), secrets.clone());
                Some(secrets)
            }
            Ok(None) => None,
            Err(error) => {
                log::warn!(
                    "could not read server {}'s key from the OS keyring: {error}",
                    server.0
                );
                None
            }
        }
    }

    fn save(&self, server: &ServerId, secrets: ServerSecrets) -> std::io::Result<()> {
        let stored = StoredSecrets {
            address: secrets.address.clone(),
            fingerprint: secrets.fingerprint.to_string(),
            device_id: secrets.credentials.device_id.0.clone(),
            key: secrets.credentials.key.expose().to_owned(),
        };
        let bytes =
            zeroize::Zeroizing::new(serde_json::to_vec(&stored).map_err(std::io::Error::other)?);
        let entry = self.entry(server)?;
        entry.set_secret(&bytes).map_err(keyring_failure)?;
        // Read back before the pairing counts: the server issues a key once.
        let saved = zeroize::Zeroizing::new(entry.get_secret().map_err(keyring_failure)?);
        if saved.as_slice() != bytes.as_slice() {
            return Err(std::io::Error::other(
                "the OS keyring did not keep the device key",
            ));
        }
        self.known().insert(server.clone(), secrets);
        Ok(())
    }

    fn forget(&self, server: &ServerId) -> std::io::Result<()> {
        self.known().remove(server);
        match self.entry(server)?.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(error) => Err(keyring_failure(error)),
        }
    }
}

fn invalid_entry() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        "the server's entry in the OS keyring is damaged",
    )
}

/// A keyring error by its text, which names no secret.
fn keyring_failure(error: keyring_core::Error) -> std::io::Error {
    std::io::Error::other(error.to_string())
}

/// The OS keyring: the Secret Service on Linux, the Keychain on macOS, the
/// Credential Manager on Windows, as the archive keys use.
pub(crate) fn os_store() -> std::io::Result<Arc<KeyringStore>> {
    #[cfg(target_os = "linux")]
    let store = zbus_secret_service_keyring_store::Store::new();
    #[cfg(target_os = "macos")]
    let store = apple_native_keyring_store::keychain::Store::new();
    #[cfg(windows)]
    let store = windows_native_keyring_store::Store::new();
    Ok(store.map_err(keyring_failure)? as Arc<KeyringStore>)
}

/// Why a remote account could not be opened. Names no address or key.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum OpenError {
    /// The roster names a server this computer has not paired with.
    UnknownServer(ServerId),
    /// The server is paired, but its credentials are not available.
    NoCredentials(ServerId),
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::UnknownServer(server) => write!(formatter, "server {} is not paired", server.0),
            Self::NoCredentials(server) => {
                write!(formatter, "server {} has no credentials here", server.0)
            }
        }
    }
}

impl std::error::Error for OpenError {}

/// The paired servers and the links open to them, one per server.
pub struct ServerLinks {
    registry: ServerRegistry,
    credentials: Arc<dyn CredentialStore>,
    links: HashMap<ServerId, RemoteLink>,
    app_version: String,
    timing: Timing,
    /// Where remote accounts' replica keys are kept; `None` keeps no
    /// replica (ADR-007).
    replica_keys: Option<crate::remote::replica::ReplicaKeys>,
    /// States shown for servers without a link, for the demo's pages.
    #[cfg(any(test, feature = "demo"))]
    shown: HashMap<ServerId, ServerState>,
}

impl std::fmt::Debug for ServerLinks {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServerLinks")
            .field("servers", &self.registry.servers.len())
            .field("open", &self.links.len())
            .finish_non_exhaustive()
    }
}

impl Default for ServerLinks {
    fn default() -> Self {
        Self::new(
            ServerRegistry::default(),
            Arc::new(MemoryCredentials::default()),
        )
    }
}

impl ServerLinks {
    pub fn new(registry: ServerRegistry, credentials: Arc<dyn CredentialStore>) -> Self {
        Self {
            registry,
            credentials,
            links: HashMap::new(),
            app_version: env!("CARGO_PKG_VERSION").to_owned(),
            timing: Timing::default(),
            replica_keys: None,
            #[cfg(any(test, feature = "demo"))]
            shown: HashMap::new(),
        }
    }

    /// Keeps a replica of each remote account opened from now on, its key
    /// in `keys` (ADR-007).
    pub fn with_replica_keys(mut self, keys: crate::remote::replica::ReplicaKeys) -> Self {
        self.replica_keys = Some(keys);
        self
    }

    /// Sets how links opened from now on speak and wait (tests).
    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }

    /// Where remote accounts' replica keys are kept, if replicas are.
    pub fn replica_keys(&self) -> Option<&crate::remote::replica::ReplicaKeys> {
        self.replica_keys.as_ref()
    }

    pub fn registry(&self) -> &ServerRegistry {
        &self.registry
    }

    pub fn credentials(&self) -> &Arc<dyn CredentialStore> {
        &self.credentials
    }

    /// This build's version, which a pairing hello carries.
    pub fn app_version(&self) -> &str {
        &self.app_version
    }

    /// Lists a newly paired server and keeps its secrets.
    pub fn pair(&mut self, name: String, secrets: ServerSecrets) -> std::io::Result<ServerId> {
        let id = self.registry.add(name);
        if let Err(error) = self.credentials.save(&id, secrets) {
            self.registry.remove(&id);
            return Err(error);
        }
        Ok(id)
    }

    /// Lists a server whose secrets were already saved under `id`, as a
    /// pairing made off the window's thread leaves them.
    pub fn register(&mut self, id: ServerId, name: String) {
        self.registry.insert(id, name);
    }

    /// The link to `server`, opened now if no account of it is open yet.
    pub fn link(&mut self, server: &ServerId, locale: Locale) -> Result<RemoteLink, OpenError> {
        if let Some(link) = self.links.get(server) {
            return Ok(link.clone());
        }
        if self.registry.get(server).is_none() {
            return Err(OpenError::UnknownServer(server.clone()));
        }
        let secrets = self
            .credentials
            .secrets(server)
            .ok_or_else(|| OpenError::NoCredentials(server.clone()))?;
        log::info!("opening the link to server {}", server.0);
        let link = RemoteLink::connect(LinkConfig {
            address: secrets.address,
            fingerprint: secrets.fingerprint,
            credentials: secrets.credentials,
            app_version: self.app_version.clone(),
            locale,
            timing: self.timing,
        });
        self.links.insert(server.clone(), link.clone());
        Ok(link)
    }

    /// The link to `server` if one is open.
    pub fn open_link(&self, server: &ServerId) -> Option<&RemoteLink> {
        self.links.get(server)
    }

    /// Opens a link to every paired server that has none, so Settings can
    /// show each one's state and its accounts can be added. Servers without
    /// secrets here stay closed.
    pub fn connect_all(&mut self, locale: Locale) {
        let ids: Vec<ServerId> = self
            .registry
            .servers
            .iter()
            .map(|server| server.id.clone())
            .collect();
        for id in ids {
            if let Err(error) = self.link(&id, locale) {
                log::warn!("{error}");
            }
        }
    }

    /// The connection's state to `server`, if a link to it is open.
    pub fn state(&self, server: &ServerId) -> Option<ServerState> {
        #[cfg(any(test, feature = "demo"))]
        if let Some(shown) = self.shown.get(server) {
            return Some(shown.clone());
        }
        self.links.get(server).map(RemoteLink::state)
    }

    /// How far this app reaches `server`; `NotPaired` while no link is open
    /// for it.
    pub fn reach(&self, server: &ServerId) -> Reach {
        #[cfg(any(test, feature = "demo"))]
        if let Some(shown) = self.shown.get(server) {
            return shown.reach();
        }
        self.links
            .get(server)
            .map_or(Reach::NotPaired, RemoteLink::reach)
    }

    /// Shows `state` for `server` without a link (the demo's pages).
    #[cfg(any(test, feature = "demo"))]
    pub fn show_state(&mut self, server: &ServerId, state: ServerState) {
        self.shown.insert(server.clone(), state);
    }

    /// Lists `server` under `name` with `link` already open to it (the
    /// demo's server in this process).
    #[cfg(any(test, feature = "demo"))]
    pub fn insert_link(&mut self, server: ServerId, name: String, link: RemoteLink) {
        self.registry.insert(server.clone(), name);
        self.links.insert(server, link);
    }

    /// How many links are open, one per server with an account open.
    pub fn open_links(&self) -> usize {
        self.links.len()
    }

    /// Puts the remote account `place` behind a backend on its server's
    /// link. Its folders `dirs` hold only what this computer keeps of it.
    pub fn open(
        &mut self,
        place: &RemoteAccountRef,
        dirs: AccountDirs,
        locale: Locale,
        waker: Waker,
    ) -> Result<Backend, OpenError> {
        let link = self.link(&ServerId(place.server.clone()), locale)?;
        let account = RemoteAccount {
            server_account: RemoteAccountId(place.account.clone()),
            dirs,
            locale,
            replica: self.replica_keys.clone(),
        };
        Ok(Backend::remote(&link, account, waker))
    }

    /// Unpairs `server`: its link closes once no account uses it, and its
    /// entry is forgotten. Its accounts stay in the roster for the caller to
    /// forget, and its secrets for the caller to forget off the window's
    /// thread ([`CredentialStore::forget`]).
    pub fn forget_server(&mut self, server: &ServerId) {
        self.links.remove(server);
        self.registry.remove(server);
        #[cfg(any(test, feature = "demo"))]
        self.shown.remove(server);
    }
}

#[cfg(test)]
mod tests {
    use keyring_core::api::CredentialStoreApi;

    use super::*;

    fn secrets(address: &str) -> ServerSecrets {
        ServerSecrets {
            address: address.into(),
            fingerprint: Fingerprint([9; 32]),
            credentials: Credentials {
                device_id: DeviceId("desk-fixture".into()),
                key: Secret::new("device-key-fixture"),
            },
        }
    }

    #[test]
    fn the_registry_round_trips_and_numbers_servers_in_turn() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("servers.json");
        assert_eq!(
            ServerRegistry::load(&path).unwrap(),
            ServerRegistry::default()
        );
        let mut registry = ServerRegistry::default();
        let first = registry.add("Home".into());
        let second = registry.add("Office".into());
        assert_eq!((first.as_str(), second.as_str()), ("s1", "s2"));
        assert!(registry.remove(&first));
        let third = registry.add("Lab".into());
        assert_eq!(
            third.as_str(),
            "s3",
            "a forgotten id is not given out again while a later one is listed"
        );
        std::fs::write(&path, registry.contents().unwrap()).unwrap();
        assert_eq!(ServerRegistry::load(&path).unwrap(), registry);
    }

    #[test]
    fn debug_and_the_registry_file_show_no_address_or_key() {
        let dir = tempfile::tempdir().unwrap();
        let mut links = ServerLinks::default();
        let server = links
            .pair("Home".into(), secrets("192.0.2.9:47130"))
            .unwrap();
        let printed = format!("{:?} {:?}", links.registry(), links);
        assert!(!printed.contains("192.0.2.9"));
        assert!(!printed.contains("device-key-fixture"));
        let stored = links.credentials().secrets(&server).unwrap();
        let printed = format!("{stored:?}");
        assert!(!printed.contains("device-key-fixture"), "{printed}");
        assert!(!printed.contains("192.0.2.9"), "{printed}");
        let path = dir.path().join("servers.json");
        std::fs::write(&path, links.registry().contents().unwrap()).unwrap();
        let file = std::fs::read_to_string(&path).unwrap();
        assert!(!file.contains("192.0.2.9"), "{file}");
        assert!(!file.contains("device-key"), "{file}");
        assert!(!file.contains(&Fingerprint([9; 32]).to_string()), "{file}");
    }

    #[test]
    fn the_keyring_keeps_each_servers_secrets_apart_and_forgets_them() {
        let store = keyring_core::mock::Store::new().unwrap();
        let config = tempfile::tempdir().unwrap();
        let other = tempfile::tempdir().unwrap();
        let keyring = KeyringCredentials::new(store.clone(), config.path());
        let (first, second) = (ServerId("s1".into()), ServerId("s2".into()));
        assert_eq!(keyring.secrets(&first), None);
        keyring.save(&first, secrets("192.0.2.1:1")).unwrap();
        keyring.save(&second, secrets("192.0.2.2:2")).unwrap();

        // A fresh reader (the next start) finds them in the keyring itself.
        let again = KeyringCredentials::new(store.clone(), config.path());
        assert_eq!(again.secrets(&first), Some(secrets("192.0.2.1:1")));
        assert_eq!(again.secrets(&second), Some(secrets("192.0.2.2:2")));
        // Another profile's folder has entries of its own.
        let elsewhere = KeyringCredentials::new(store.clone(), other.path());
        assert_eq!(elsewhere.secrets(&first), None);

        again.forget(&first).unwrap();
        again.forget(&first).unwrap();
        let after = KeyringCredentials::new(store.clone(), config.path());
        assert_eq!(after.secrets(&first), None);
        assert_eq!(after.secrets(&second), Some(secrets("192.0.2.2:2")));
        assert!(!format!("{after:?}").contains("device-key-fixture"));

        // A damaged entry reads as missing and is never handed out.
        let entry = store
            .build(
                KEYRING_SERVICE,
                &format!("server-{}-s2", after.profile),
                None,
            )
            .unwrap();
        entry.set_secret(b"not json").unwrap();
        let damaged = KeyringCredentials::new(store, config.path());
        assert_eq!(damaged.secrets(&second), None);
    }

    #[test]
    fn a_pairing_without_a_keyring_fails_and_lists_nothing() {
        let mut links = ServerLinks::new(ServerRegistry::default(), Arc::new(NoKeyring));
        assert!(links.pair("Home".into(), secrets("192.0.2.1:1")).is_err());
        assert!(links.registry().servers.is_empty());
    }

    #[test]
    fn an_account_of_an_unpaired_server_or_one_without_credentials_does_not_open() {
        let folders = tempfile::tempdir().unwrap();
        let dirs = crate::paths::AppDirs::under(folders.path())
            .account(&crate::model::AccountId("2".into()));
        let place = RemoteAccountRef {
            server: "s1".into(),
            account: "1".into(),
        };
        let mut links = ServerLinks::default();
        let error = links
            .open(&place, dirs.clone(), Locale::default(), Waker::default())
            .err();
        assert_eq!(error, Some(OpenError::UnknownServer(ServerId("s1".into()))));
        let mut registry = ServerRegistry::default();
        registry.add("Home".into());
        let mut links = ServerLinks::new(registry, Arc::new(MemoryCredentials::default()));
        let error = links
            .open(&place, dirs, Locale::default(), Waker::default())
            .err();
        assert_eq!(error, Some(OpenError::NoCredentials(ServerId("s1".into()))));
        assert_eq!(links.open_links(), 0);
    }
}
