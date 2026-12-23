//! The window's side of paired servers (remote mode, Phase 3 step 3.3):
//! pairing from Settings > Servers, forgetting a server, and adding an
//! account on one from the account switcher.
//!
//! Pairing and every request to a server run off the window's thread; their
//! outcomes come back as [`ServerNews`] on a channel the window drains each
//! frame ([`App::poll_servers`]), each one waking it. The pasted secret is a
//! view field of the Servers page, wiped once a pairing works.
//!
//! Adding on a server first asks for its accounts (`ListAccounts`), so an
//! account another desktop linked can be added here as it is; a new one is
//! made with `AddAccount`, and the server sends its QR code and pairing code
//! to this desktop alone. Cancelling a new account before it is linked
//! removes it on the server as well, since no other desktop has it.

use std::collections::HashSet;
use std::sync::mpsc::{Receiver, Sender, channel};

use zeroize::Zeroize;

use super::App;
use crate::model::{AccountId, Dialog, LinkPlace};
use crate::remote::client::pair::{self, PairError, PairRequest, Paired};
use crate::remote::client::servers::ServerId;
use crate::remote::client::{RequestError, ServerState};
use crate::remote::wire::{AccountSummary, Action as WireAction, RemoteAccountId, ReplyBody};
use crate::settings::RemoteAccountRef;
use crate::util::{Words, words};

/// An outcome from off the window's thread.
pub enum ServerNews {
    /// A pairing ended; on success the key is in the keyring under `server`.
    Paired {
        server: ServerId,
        name: String,
        result: Result<Paired, PairError>,
    },
    /// A server's accounts, asked for to add one.
    Accounts {
        server: ServerId,
        result: Result<Vec<AccountSummary>, RequestError>,
    },
    /// A new account made on a server.
    Added {
        server: ServerId,
        result: Result<RemoteAccountId, RequestError>,
    },
}

/// What the window keeps about servers between frames.
pub struct ServersWindow {
    /// The Servers page's secret field. Wiped once a pairing works.
    pub secret: String,
    /// The Servers page's device name field; `None` until the page first
    /// shows, when it starts as the computer's name.
    pub device_name: Option<String>,
    /// The server a pairing under way will be listed as.
    pub pairing: Option<ServerId>,
    /// Why the last pairing failed, shown under the form.
    pub error: Option<PairError>,
    /// A new account made on a server and not linked yet, which cancelling
    /// removes on the server too.
    pub fresh: Option<AccountId>,
    /// The server accounts offered by the dialog, for the server it names.
    pub offer: Option<(ServerId, Vec<AccountSummary>)>,
    /// Servers asked for their accounts or a new one, not answered yet.
    pub asking: HashSet<ServerId>,
    /// Where the first account runs, while the linking screen asks.
    pub place: LinkPlace,
    /// A server just paired from the linking screen, to link a new account
    /// on once its connection is up.
    pub link_when_up: Option<ServerId>,
    news: Sender<ServerNews>,
    inbox: Receiver<ServerNews>,
}

impl Default for ServersWindow {
    fn default() -> Self {
        let (news, inbox) = channel();
        Self {
            secret: String::new(),
            device_name: None,
            pairing: None,
            error: None,
            fresh: None,
            offer: None,
            asking: HashSet::new(),
            place: LinkPlace::default(),
            link_when_up: None,
            news,
            inbox,
        }
    }
}

impl std::fmt::Debug for ServersWindow {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ServersWindow")
            .field("pairing", &self.pairing)
            .field("error", &self.error)
            .field("fresh", &self.fresh)
            .finish_non_exhaustive()
    }
}

impl ServersWindow {
    /// Wipes the pasted secret.
    pub fn clear_secret(&mut self) {
        self.secret.zeroize();
        self.secret = String::new();
    }
}

/// What a server's state reads as in Settings, and whether it is a problem.
pub fn state_text(locale: crate::i18n::Locale, state: Option<&ServerState>) -> (String, bool) {
    match state {
        Some(ServerState::Connected { .. }) => (words(locale, Words::ServerConnected), false),
        Some(ServerState::Connecting { attempt }) if *attempt <= 1 => {
            (words(locale, Words::ServerConnecting), false)
        }
        Some(ServerState::Connecting { .. }) => (words(locale, Words::ServerConnecting), true),
        Some(ServerState::Waiting { retry_in, .. }) => (
            words(locale, Words::ServerRetrying)
                .replace("{seconds}", &retry_in.as_secs().max(1).to_string()),
            true,
        ),
        Some(ServerState::Stopped(stop)) => match PairError::from_stop(*stop) {
            Some(error) => (error.text(locale), true),
            None => (words(locale, Words::ServerNotOpen), true),
        },
        None => (words(locale, Words::ServerNotOpen), true),
    }
}

/// What the window says about a server it cannot reach, and whether the
/// next step is pairing again (Settings > Servers). `None` while it is
/// reached. No retry time is shown: the state is read when it changes, and
/// a countdown would need a repaint timer.
pub fn reach_text(
    locale: crate::i18n::Locale,
    reach: crate::remote::client::Reach,
) -> Option<(String, bool)> {
    use crate::remote::client::{Reach, Stop};
    Some(match reach {
        Reach::Up => return None,
        Reach::Reconnecting => (words(locale, Words::ServerBannerRetrying), false),
        Reach::NotPaired => (words(locale, Words::ServerNotPaired), true),
        Reach::Stopped(stop) => {
            let text = match PairError::from_stop(stop) {
                Some(error) => error.text(locale),
                None => words(locale, Words::ServerNotOpen),
            };
            // A refusal of this computer's key or certificate is mended by
            // pairing again. A version mismatch is mended by updating, and a
            // closed link only by restarting.
            let pair = matches!(
                stop,
                Stop::Revoked | Stop::UnknownDevice | Stop::WrongCertificate | Stop::BadPairingCode
            );
            (text, pair)
        }
    })
}

/// A request's failure as the person reads it.
fn request_text(locale: crate::i18n::Locale, error: RequestError) -> String {
    match error {
        RequestError::NotConnected => words(locale, Words::ServerNotConnected),
        RequestError::Failed(_) => words(locale, Words::ServerCouldNot),
    }
}

/// The name a newly paired server is listed under: the host it is reached
/// at, which the person chose when setting it up.
fn server_name(address: &str) -> String {
    let host = address
        .rsplit_once(':')
        .map_or(address, |(host, _)| host)
        .trim_start_matches('[')
        .trim_end_matches(']');
    if host.is_empty() {
        address.to_owned()
    } else {
        host.to_owned()
    }
}

impl App {
    /// Handles what pairings and server requests sent back since the last
    /// frame.
    pub(super) fn poll_servers(&mut self) {
        self.link_place_tick();
        while let Ok(news) = self.remotes.window.inbox.try_recv() {
            match news {
                ServerNews::Paired {
                    server,
                    name,
                    result,
                } => self.paired(server, name, result),
                ServerNews::Accounts { server, result } => {
                    self.remotes.window.asking.remove(&server);
                    match result {
                        Ok(accounts) => self.offer_server_accounts(server, accounts, true),
                        Err(error) => self.toast_error(request_text(self.locale, error)),
                    }
                }
                ServerNews::Added { server, result } => {
                    self.remotes.window.asking.remove(&server);
                    match result {
                        Ok(account) => {
                            self.add_remote(
                                RemoteAccountRef {
                                    server: server.0,
                                    account: account.0,
                                },
                                true,
                            );
                        }
                        Err(error) => self.toast_error(request_text(self.locale, error)),
                    }
                }
            }
        }
    }

    /// Pairs with the secret in the Servers page's field, on a thread of its
    /// own. One pairing at a time.
    pub(super) fn pair_server(&mut self) {
        if self.remotes.window.pairing.is_some() {
            return;
        }
        let secret = match pair::parse(&self.remotes.window.secret) {
            Ok(secret) => secret,
            Err(error) => {
                self.remotes.window.error = Some(error);
                return;
            }
        };
        let device_name = self
            .remotes
            .window
            .device_name
            .as_deref()
            .map(str::trim)
            .filter(|name| !name.is_empty())
            .map_or_else(default_device_name, str::to_owned);
        let server = self.remotes.links.registry().next_id();
        let name = server_name(secret.address());
        let request = PairRequest {
            secret,
            device_name,
            app_version: self.remotes.links.app_version().to_owned(),
            locale: self.locale,
            server: server.clone(),
        };
        let store = self.remotes.links.credentials().clone();
        let news = self.remotes.window.news.clone();
        let waker = self.waker.clone();
        self.remotes.window.pairing = Some(server.clone());
        self.remotes.window.error = None;
        let started = std::thread::Builder::new()
            .name("zapfast-pair".into())
            .spawn(move || {
                let result = pair::pair(request, &*store);
                let _ = news.send(ServerNews::Paired {
                    server,
                    name,
                    result,
                });
                waker.wake();
            });
        if started.is_err() {
            self.remotes.window.pairing = None;
            self.remotes.window.error = Some(PairError::Unreachable);
        }
    }

    fn paired(&mut self, server: ServerId, name: String, result: Result<Paired, PairError>) {
        self.remotes.window.pairing = None;
        let paired = match result {
            Ok(paired) => paired,
            Err(error) => {
                self.remotes.window.error = Some(error);
                return;
            }
        };
        self.remotes.window.error = None;
        self.remotes.window.clear_secret();
        self.remotes.links.register(server.clone(), name.clone());
        self.save_servers();
        if let Err(error) = self.remotes.links.link(&server, self.locale) {
            log::warn!("{error}");
        }
        self.toast(words(self.locale, Words::PairedWith).replace("{server}", &name));
        if self.choosing_link_place() {
            self.first_account_on(server, paired.accounts);
            return;
        }
        if !paired.accounts.is_empty() {
            self.offer_server_accounts(server, paired.accounts, false);
        }
    }

    /// Writes the registry of paired servers, which holds no secret.
    fn save_servers(&mut self) {
        match self.remotes.links.registry().contents() {
            Ok(contents) => self.files.write(
                &self.dirs.servers_file(),
                contents,
                fastframe_file::Access::Default,
            ),
            Err(error) => log::warn!("could not save servers.json: {}", error.kind()),
        }
    }

    /// The keyring name of the key of the replica in `dirs`, read before its
    /// folder goes (step 5.7); `None` where this window keeps no replicas.
    pub(super) fn replica_key_of(&self, dirs: &crate::paths::AccountDirs) -> Option<String> {
        self.remotes.links.replica_keys()?;
        crate::remote::replica::ReplicaKeys::identity_of(&crate::remote::replica::path(dirs))
    }

    /// Deletes the replica key `identity` once the replica in `dirs` is
    /// gone, never before: a key that outlives its replica is only a
    /// leftover, a replica without its key is lost.
    pub(super) fn forget_replica_key(
        &self,
        identity: Option<String>,
        dirs: &crate::paths::AccountDirs,
    ) {
        let (Some(identity), Some(keys)) = (identity, self.remotes.links.replica_keys()) else {
            return;
        };
        if crate::remote::replica::path(dirs).exists() {
            log::warn!("a removed account's replica is still there; its key stays");
            return;
        }
        if let Err(error) = keys.forget_identity(&identity) {
            log::warn!("could not delete a removed account's replica key: {error}");
        }
    }

    /// Deletes the files and replica key of server account `account`,
    /// which this window has not opened: no backend holds them.
    fn remove_closed_files(&self, account: &AccountId) {
        let dirs = self.dirs.account(account);
        let replica_key = self.replica_key_of(&dirs);
        for folder in [&dirs.state, &dirs.cache] {
            if let Err(error) = std::fs::remove_dir_all(folder)
                && error.kind() != std::io::ErrorKind::NotFound
            {
                log::warn!(
                    "could not delete a forgotten account's files: {}",
                    error.kind()
                );
            }
        }
        self.forget_replica_key(replica_key, &dirs);
    }

    /// Forgets server `id` on this computer: its accounts here (never on
    /// the server, which keeps them for other desktops), its link, its
    /// entry, and its key in the keyring.
    pub(super) fn forget_server(&mut self, id: &str) {
        let server = ServerId(id.to_owned());
        if self.remotes.links.registry().get(&server).is_none() {
            return;
        }
        let accounts: Vec<AccountId> = self
            .roster
            .remote
            .iter()
            .filter(|(_, place)| place.server == id)
            .filter_map(|(account, _)| AccountId::parse(account))
            .collect();
        for account in accounts {
            if self.remotes.window.fresh.as_ref() == Some(&account) {
                self.remotes.window.fresh = None;
            }
            if let Some(index) = self.accounts.iter().position(|known| known.id == account) {
                self.finish_removed(index);
            } else {
                self.remove_closed_files(&account);
            }
            self.roster.forget_remote(&account);
        }
        self.remotes.links.forget_server(&server);
        if self
            .remotes
            .window
            .offer
            .as_ref()
            .is_some_and(|(offered, _)| *offered == server)
        {
            self.remotes.window.offer = None;
        }
        self.save_servers();
        self.save_roster();
        let store = self.remotes.links.credentials().clone();
        let forgotten = std::thread::Builder::new()
            .name("zapfast-forget".into())
            .spawn(move || {
                if let Err(error) = store.forget(&server) {
                    log::warn!("could not delete server {}'s key: {error}", server.0);
                }
            });
        if forgotten.is_err() {
            log::warn!("could not start deleting server {id}'s key");
        }
    }

    /// Starts adding an account on server `id`: asks for its accounts, to
    /// offer one this desktop lacks before making a new one.
    pub(super) fn add_account_on(&mut self, id: &str) {
        let server = ServerId(id.to_owned());
        let link = match self.remotes.links.link(&server, self.locale) {
            Ok(link) => link,
            Err(error) => {
                log::warn!("{error}");
                self.toast_error(words(self.locale, Words::ServerNotConnected));
                return;
            }
        };
        if !self.remotes.window.asking.insert(server.clone()) {
            return;
        }
        let news = self.remotes.window.news.clone();
        let waker = self.waker.clone();
        link.request(None, WireAction::ListAccounts, move |reply| {
            let result = reply.map(|body| match body {
                ReplyBody::Accounts { accounts } => accounts,
                _ => Vec::new(),
            });
            let _ = news.send(ServerNews::Accounts { server, result });
            waker.wake();
        });
    }

    /// Makes a new account on server `id`; its linking screen follows.
    pub(super) fn link_new_account_on(&mut self, id: &str) {
        let server = ServerId(id.to_owned());
        self.remotes.window.offer = None;
        let link = match self.remotes.links.link(&server, self.locale) {
            Ok(link) => link,
            Err(error) => {
                log::warn!("{error}");
                self.toast_error(words(self.locale, Words::ServerNotConnected));
                return;
            }
        };
        if !self.remotes.window.asking.insert(server.clone()) {
            return;
        }
        let news = self.remotes.window.news.clone();
        let waker = self.waker.clone();
        link.request(None, WireAction::AddAccount, move |reply| {
            let result = reply.and_then(|body| match body {
                ReplyBody::AccountAdded { account } => Ok(account),
                _ => Err(RequestError::NotConnected),
            });
            let _ = news.send(ServerNews::Added { server, result });
            waker.wake();
        });
    }

    /// Offers the accounts of `server` this desktop does not have. With
    /// none, a new one is made if `or_new`.
    pub(super) fn offer_server_accounts(
        &mut self,
        server: ServerId,
        accounts: Vec<AccountSummary>,
        or_new: bool,
    ) {
        let missing: Vec<AccountSummary> = accounts
            .into_iter()
            .filter(|summary| {
                !self
                    .roster
                    .remote
                    .values()
                    .any(|place| place.server == server.0 && place.account == summary.account.0)
            })
            .collect();
        if missing.is_empty() {
            if or_new {
                self.link_new_account_on(&server.0);
            }
            return;
        }
        self.remotes.window.offer = Some((server.clone(), missing));
        self.dialog = Some(Dialog::ServerAccounts(server.0));
    }

    /// Before a remote account is forgotten here: a new one never linked is
    /// removed on its server too, since no other desktop has it.
    pub(super) fn remove_fresh_on_server(&mut self, id: &AccountId) {
        if self.remotes.window.fresh.as_ref() != Some(id) {
            return;
        }
        self.remotes.window.fresh = None;
        if let Some(account) = self.accounts.iter().find(|account| account.id == *id)
            && !account.is_linked()
        {
            account.backend.send(crate::backend::Command::RemoveAccount);
        }
    }
}

/// The name this computer is listed under on a server unless the person
/// gives another: its host name, else the app's.
pub fn default_device_name() -> String {
    let host = crate::util::hostname();
    let host = host.trim();
    if host.is_empty() {
        "ZapFast".to_owned()
    } else {
        host.to_owned()
    }
}

#[cfg(test)]
mod tests;
