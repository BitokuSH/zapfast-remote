//! Accounts that run on a paired server (remote mode, Phase 3 step 3.2).
//!
//! The roster says which accounts are remote
//! ([`AccountRoster::remote`](crate::settings::AccountRoster::remote)).
//! Such an account's folders on this computer hold only what this computer
//! keeps of it (its window settings and, from step 3.4, the media cache): no
//! worker runs here, so no session or archive is ever created for it. A
//! build without the `remote` feature, or a computer missing the server's
//! pairing, keeps the account listed but detached, so nothing about it is
//! lost and nothing is created for it.

use super::{Account, resolve_wallpaper_path};
use crate::backend::{Backend, Waker};
use crate::model::AccountId;
use crate::paths::{AccountDirs, AppDirs};
use crate::settings::{AccountRoster, AccountSettings, RemoteAccountRef};

/// The paired servers and their links, for opening remote accounts, and
/// the window's pairing and adding under way. Empty in a build without
/// remote mode.
#[derive(Debug, Default)]
pub struct Remotes {
    #[cfg(feature = "remote")]
    pub links: crate::remote::client::servers::ServerLinks,
    #[cfg(feature = "remote")]
    pub window: crate::app::servers::ServersWindow,
}

impl Remotes {
    /// The servers this computer paired with, read from `dirs`, with their
    /// keys in the OS keyring.
    pub fn load(dirs: &AppDirs) -> Self {
        #[cfg(feature = "remote")]
        {
            use crate::remote::client::servers::{
                CredentialStore, KeyringCredentials, NoKeyring, ServerLinks, ServerRegistry,
            };
            let registry = ServerRegistry::load(&dirs.servers_file()).unwrap_or_else(|error| {
                log::warn!("could not read the paired servers: {}", error.kind());
                ServerRegistry::default()
            });
            // Tests never touch the OS keyring.
            let credentials: std::sync::Arc<dyn CredentialStore> = if cfg!(test) {
                std::sync::Arc::new(crate::remote::client::servers::MemoryCredentials::default())
            } else {
                match KeyringCredentials::open(&dirs.config) {
                    Ok(keyring) => std::sync::Arc::new(keyring),
                    Err(error) => {
                        log::warn!("the OS keyring is not available for server keys: {error}");
                        std::sync::Arc::new(NoKeyring)
                    }
                }
            };
            let mut links = ServerLinks::new(registry, credentials);
            // Each remote account's replica has a key of its own in the OS
            // keyring; without the keyring no replica is kept.
            if !cfg!(test) {
                match crate::remote::replica::ReplicaKeys::os() {
                    Ok(keys) => links = links.with_replica_keys(keys),
                    Err(error) => {
                        log::warn!("the OS keyring is not available for replica keys: {error}")
                    }
                }
            }
            Self {
                links,
                window: Default::default(),
            }
        }
        #[cfg(not(feature = "remote"))]
        {
            let _ = dirs;
            Self::default()
        }
    }

    /// Opens a link to each paired server no account has opened yet, so
    /// Settings shows its state and its accounts can be added.
    pub fn connect_all(&mut self, locale: crate::i18n::Locale) {
        #[cfg(feature = "remote")]
        self.links.connect_all(locale);
        #[cfg(not(feature = "remote"))]
        let _ = locale;
    }

    /// A backend for the remote account at `place`, or `None` when this
    /// build or this computer cannot reach its server.
    fn open(
        &mut self,
        place: &RemoteAccountRef,
        dirs: &AccountDirs,
        locale: crate::i18n::Locale,
        waker: &Waker,
    ) -> Option<Backend> {
        #[cfg(feature = "remote")]
        {
            match self.links.open(place, dirs.clone(), locale, waker.clone()) {
                Ok(backend) => Some(backend),
                Err(error) => {
                    log::warn!("remote account {} stays offline: {error}", dirs.id);
                    None
                }
            }
        }
        #[cfg(not(feature = "remote"))]
        {
            let _ = (place, locale, waker);
            log::warn!(
                "account {} is on a server, and this build has no remote mode",
                dirs.id
            );
            None
        }
    }
}

impl Account {
    /// Opens account `id` as the roster places it: a local account through
    /// [`Account::spawn`], a remote one on its server's link.
    pub fn open(
        app_dirs: &AppDirs,
        id: AccountId,
        roster: &AccountRoster,
        legacy: &crate::settings::Settings,
        waker: &Waker,
        remotes: &mut Remotes,
    ) -> std::io::Result<Self> {
        match roster.remote_of(&id) {
            None => Self::spawn(app_dirs, id, legacy, waker),
            Some(place) => Self::remote(app_dirs, id, place, legacy, waker, remotes),
        }
    }

    /// Opens a remote account. Its folders are made for this computer's
    /// own files; settings from before the account list existed never
    /// apply to it.
    fn remote(
        app_dirs: &AppDirs,
        id: AccountId,
        place: &RemoteAccountRef,
        legacy: &crate::settings::Settings,
        waker: &Waker,
        remotes: &mut Remotes,
    ) -> std::io::Result<Self> {
        let dirs = app_dirs.account(&id);
        dirs.ensure()?;
        let path = dirs.settings_file();
        let mut settings = if path.exists() {
            AccountSettings::load(&path)
        } else {
            AccountSettings::default()
        };
        resolve_wallpaper_path(&dirs, &mut settings);
        let locale = crate::i18n::resolve(legacy.interface_language);
        let backend = remotes
            .open(place, &dirs, locale, waker)
            .unwrap_or_else(|| Backend::detached().0);
        Ok(Self::new(id, dirs, settings, backend))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_remote_account_makes_no_session_or_archive_here() {
        let root = tempfile::tempdir().unwrap();
        let dirs = AppDirs::under(root.path());
        let mut roster = AccountRoster::default();
        let id = roster
            .allocate_remote(RemoteAccountRef {
                server: "s1".into(),
                account: "1".into(),
            })
            .unwrap();
        let mut remotes = Remotes::load(&dirs);
        let account = Account::open(
            &dirs,
            id.clone(),
            &roster,
            &crate::settings::Settings::default(),
            &Waker::default(),
            &mut remotes,
        )
        .unwrap();
        assert!(account.backend.is_offline(), "no pairing: detached");
        std::thread::sleep(std::time::Duration::from_millis(100));
        let folder = dirs.account(&id);
        assert!(!folder.session_db().exists());
        assert!(!folder.archive_db().exists());
        assert!(!folder.settings_file().exists(), "nothing migrated into it");
    }
}
