//! The servers this desktop has paired with, and one [`RemoteLink`] to each
//! (Phase 3 step 3.2).
//!
//! A [`ServerRegistry`] lists each paired server under an id this computer
//! gave it (`s1`, `s2`, ...), with the name shown for it, its address and its
//! certificate's fingerprint. The device key is not in it: a
//! [`CredentialStore`] hands out each server's [`Credentials`], from the OS
//! keyring once step 3.3 adds it, from memory until then and in tests.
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

use serde::{Deserialize, Serialize};

use super::{Credentials, LinkConfig, RemoteAccount, RemoteLink, Timing};
use crate::backend::{Backend, Waker};
use crate::i18n::Locale;
use crate::paths::AccountDirs;
use crate::remote::tls::Fingerprint;
use crate::remote::wire::RemoteAccountId;
use crate::settings::RemoteAccountRef;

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

/// One paired server. `Debug` leaves the address out.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PairedServer {
    pub id: ServerId,
    /// What the person calls it, shown in Settings and the account switcher.
    pub name: String,
    /// `host:port`.
    pub address: String,
    #[serde(with = "fingerprint_hex")]
    pub fingerprint: Fingerprint,
}

impl std::fmt::Debug for PairedServer {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("PairedServer")
            .field("id", &self.id)
            .field("fingerprint", &self.fingerprint)
            .finish_non_exhaustive()
    }
}

mod fingerprint_hex {
    use std::str::FromStr;

    use serde::{Deserialize, Deserializer, Serializer};

    use crate::remote::tls::Fingerprint;

    pub fn serialize<S: Serializer>(value: &Fingerprint, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.collect_str(value)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Fingerprint, D::Error> {
        let text = String::deserialize(deserializer)?;
        Fingerprint::from_str(&text).map_err(serde::de::Error::custom)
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

    /// Lists a newly paired server under the next free id.
    pub fn add(&mut self, name: String, address: String, fingerprint: Fingerprint) -> ServerId {
        let next = self
            .servers
            .iter()
            .filter_map(|server| server.id.0.strip_prefix('s')?.parse::<u32>().ok())
            .max()
            .unwrap_or(0)
            + 1;
        let id = ServerId(format!("s{next}"));
        self.servers.push(PairedServer {
            id: id.clone(),
            name,
            address,
            fingerprint,
        });
        id
    }

    /// Forgets a server; whether it was listed.
    pub fn remove(&mut self, id: &ServerId) -> bool {
        let before = self.servers.len();
        self.servers.retain(|server| server.id != *id);
        self.servers.len() != before
    }
}

/// Where each paired server's device id and key are kept.
pub trait CredentialStore: Send + Sync {
    /// The credentials of `server`, if this computer has them.
    fn credentials(&self, server: &ServerId) -> Option<Credentials>;
    /// Keeps the credentials a pairing issued for `server`.
    fn save(&self, server: &ServerId, credentials: Credentials) -> std::io::Result<()>;
    /// Forgets `server`'s credentials; a server without any is not an error.
    fn forget(&self, server: &ServerId) -> std::io::Result<()>;
}

/// Credentials held in memory only, for tests and until the keyring store
/// of step 3.3. `Debug` counts them.
#[derive(Default)]
pub struct MemoryCredentials {
    by_server: Mutex<HashMap<ServerId, Credentials>>,
}

impl MemoryCredentials {
    fn locked(&self) -> std::sync::MutexGuard<'_, HashMap<ServerId, Credentials>> {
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
    fn credentials(&self, server: &ServerId) -> Option<Credentials> {
        self.locked().get(server).cloned()
    }

    fn save(&self, server: &ServerId, credentials: Credentials) -> std::io::Result<()> {
        self.locked().insert(server.clone(), credentials);
        Ok(())
    }

    fn forget(&self, server: &ServerId) -> std::io::Result<()> {
        self.locked().remove(server);
        Ok(())
    }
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
        }
    }

    /// Sets how links opened from now on speak and wait (tests).
    pub fn with_timing(mut self, timing: Timing) -> Self {
        self.timing = timing;
        self
    }

    pub fn registry(&self) -> &ServerRegistry {
        &self.registry
    }

    pub fn credentials(&self) -> &Arc<dyn CredentialStore> {
        &self.credentials
    }

    /// Lists a newly paired server and keeps its credentials.
    pub fn pair(
        &mut self,
        name: String,
        address: String,
        fingerprint: Fingerprint,
        credentials: Credentials,
    ) -> std::io::Result<ServerId> {
        let id = self.registry.add(name, address, fingerprint);
        if let Err(error) = self.credentials.save(&id, credentials) {
            self.registry.remove(&id);
            return Err(error);
        }
        Ok(id)
    }

    /// The link to `server`, opened now if no account of it is open yet.
    pub fn link(&mut self, server: &ServerId, locale: Locale) -> Result<RemoteLink, OpenError> {
        if let Some(link) = self.links.get(server) {
            return Ok(link.clone());
        }
        let paired = self
            .registry
            .get(server)
            .ok_or_else(|| OpenError::UnknownServer(server.clone()))?;
        let credentials = self
            .credentials
            .credentials(server)
            .ok_or_else(|| OpenError::NoCredentials(server.clone()))?;
        log::info!("opening the link to server {}", server.0);
        let link = RemoteLink::connect(LinkConfig {
            address: paired.address.clone(),
            fingerprint: paired.fingerprint,
            credentials,
            app_version: self.app_version.clone(),
            locale,
            timing: self.timing,
        });
        self.links.insert(server.clone(), link.clone());
        Ok(link)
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
        };
        Ok(Backend::remote(&link, account, waker))
    }

    /// Unpairs `server`: its link closes once no account uses it, and its
    /// entry and credentials are forgotten. Its accounts stay in the roster
    /// for the caller to forget.
    pub fn forget_server(&mut self, server: &ServerId) -> std::io::Result<()> {
        self.links.remove(server);
        self.registry.remove(server);
        self.credentials.forget(server)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::wire::{DeviceId, Secret};

    fn credentials() -> Credentials {
        Credentials {
            device_id: DeviceId("desk-fixture".into()),
            key: Secret::new("device-key-fixture"),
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
        let first = registry.add(
            "Home".into(),
            "192.0.2.1:47130".into(),
            Fingerprint([1; 32]),
        );
        let second = registry.add(
            "Office".into(),
            "192.0.2.2:47130".into(),
            Fingerprint([2; 32]),
        );
        assert_eq!((first.as_str(), second.as_str()), ("s1", "s2"));
        assert!(registry.remove(&first));
        let third = registry.add("Lab".into(), "192.0.2.3:47130".into(), Fingerprint([3; 32]));
        assert_eq!(
            third.as_str(),
            "s3",
            "a forgotten id is not given out again while a later one is listed"
        );
        std::fs::write(&path, registry.contents().unwrap()).unwrap();
        assert_eq!(ServerRegistry::load(&path).unwrap(), registry);
        let stored = std::fs::read_to_string(&path).unwrap();
        assert!(!stored.contains("device-key"), "no key in the file");
    }

    #[test]
    fn debug_shows_no_address_or_key() {
        let mut links = ServerLinks::default();
        let server = links
            .pair(
                "Home".into(),
                "192.0.2.9:47130".into(),
                Fingerprint([9; 32]),
                credentials(),
            )
            .unwrap();
        let printed = format!("{:?} {:?}", links.registry(), links);
        assert!(!printed.contains("192.0.2.9"));
        assert!(!printed.contains("device-key-fixture"));
        let stored = links.credentials().credentials(&server).unwrap();
        assert!(!format!("{stored:?}").contains("device-key-fixture"));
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
        registry.add(
            "Home".into(),
            "192.0.2.1:47130".into(),
            Fingerprint([1; 32]),
        );
        let mut links = ServerLinks::new(registry, Arc::new(MemoryCredentials::default()));
        let error = links
            .open(&place, dirs, Locale::default(), Waker::default())
            .err();
        assert_eq!(error, Some(OpenError::NoCredentials(ServerId("s1".into()))));
        assert_eq!(links.open_links(), 0);
    }
}
