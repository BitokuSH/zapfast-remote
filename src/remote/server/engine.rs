//! What runs an account's worker for the hub: the real WhatsApp engine, or a
//! stand-in in tests.

use crate::backend::{Backend, Command, Waker};
use crate::calls::bridge::CallDesk;
use crate::paths::AccountDirs;

/// Starts an account's worker and forgets its archive key once the account
/// is gone. Shared by the hub and the thread that removes an account.
pub trait Engine: Send + Sync + 'static {
    /// Starts the worker of the account in `dirs`, which exist. Each event
    /// it emits calls `waker`.
    fn start(&self, dirs: &AccountDirs, waker: Waker) -> Backend;

    /// The identity of the account's archive key, read while its folders
    /// still exist; `None` when it cannot be named.
    fn key_identity(&self, dirs: &AccountDirs) -> Option<String>;

    /// Deletes the archive key `identity` names. Called only once the
    /// account's archive is gone.
    fn forget_key(&self, identity: &str) -> anyhow::Result<()>;

    /// The key of the account's archive, which exists, for reading its
    /// change log and making snapshots of it on connections of the hub's
    /// own (ADR-007). Never makes a key.
    fn archive_key(&self, dirs: &AccountDirs) -> anyhow::Result<zeroize::Zeroizing<[u8; 32]>> {
        crate::archive::feed::existing_key(&dirs.archive_db())
    }
}

/// The worker of the desktop app, headless: whatsapp-rust, the archive and
/// downloads, with the archive key in the server's key file (ADR-013).
#[derive(Clone, Copy, Debug, Default)]
pub struct WhatsApp;

impl Engine for WhatsApp {
    fn start(&self, dirs: &AccountDirs, waker: Waker) -> Backend {
        // Each turn of the worker commits with its changeset (ADR-007).
        crate::archive::capture::enable(&dirs.archive_db());
        if let Ok(keys) = crate::remote::key_file::Store::from_env() {
            match keys.adopt(&dirs.archive_db()) {
                Ok(true) => log::info!(
                    "account {}: its folder moved; its archive's key was found",
                    dirs.id
                ),
                Ok(false) => {}
                Err(_) => log::warn!(
                    "account {}: the archive keys could not be read or written",
                    dirs.id
                ),
            }
        }
        // The worker words its errors in one language; each client keeps
        // its own for what it draws.
        let mut backend = Backend::spawn(dirs.clone(), crate::i18n::Locale::default(), waker);
        // A desktop waits for its first frame; a server has none to wait for.
        if let Some(startup) = backend.take_startup() {
            let _ = startup.send(());
        }
        // Never this machine's own devices, even in a build that has them:
        // the hub says once a desktop is there to take a call.
        backend.send(Command::CallDesk(CallDesk::Desktops(None)));
        backend
    }

    fn key_identity(&self, dirs: &AccountDirs) -> Option<String> {
        crate::archive::archive_key_identity(&dirs.archive_db()).ok()
    }

    fn forget_key(&self, identity: &str) -> anyhow::Result<()> {
        crate::archive::forget_archive_key(identity)
    }
}
