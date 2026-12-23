//! The window's side of accounts on a paired server (remote mode, Phase 3
//! step 3.2): adding one, unlinking it on its server, and the account that
//! takes the place of a server's last one.
//!
//! Removing a remote account (`Action::RemoveAccount`) forgets it on this
//! computer only: its roster entry and its folders here go, and the server
//! is never asked anything. Unlinking it (`Action::UnlinkRemoteAccount`) is
//! a separate request to the server, which removes the account for every
//! desktop; each desktop then forgets it when the server reports it gone
//! (`Event::AccountRemoved`).

use super::App;
use crate::account::Account;
use crate::backend::Command;
use crate::model::AccountId;
use crate::settings::RemoteAccountRef;

impl App {
    /// Shows the server account `place`, adding it to the roster unless it
    /// is listed already, when the window switches to it instead.
    pub(super) fn add_remote_account(&mut self, place: RemoteAccountRef) {
        self.add_remote(place, false);
    }

    /// As [`Self::add_remote_account`]; a `fresh` account was made on its
    /// server just now and waits to be linked here, so cancelling it before
    /// it is linked removes it on the server too.
    pub(super) fn add_remote(&mut self, place: RemoteAccountRef, fresh: bool) {
        let id = match self.roster.allocate_remote(place) {
            Ok(id) => id,
            Err(listed) => {
                self.switch_account(&listed);
                return;
            }
        };
        let opened = Account::open(
            &self.dirs,
            id.clone(),
            &self.roster,
            &self.settings,
            &self.waker,
            &mut self.remotes,
        );
        match opened {
            Ok(account) => {
                self.show_added_account(account);
                // An account that exists on its server already: leaving it
                // before its state arrives must not forget it. A fresh one
                // is being linked, and leaving it cancels that.
                self.adding_account = fresh;
                #[cfg(feature = "remote")]
                if fresh {
                    self.remotes.window.fresh = Some(id);
                }
            }
            Err(error) => {
                self.roster.forget_remote(&id);
                self.roster.order.retain(|known| known != id.as_str());
                self.toast_add_failed(&error);
            }
        }
    }

    /// Pairing, forgetting and adding on servers, in a build with remote
    /// mode; nothing otherwise.
    pub(super) fn server_action(&mut self, action: crate::model::Action) {
        use crate::model::Action;
        #[cfg(feature = "remote")]
        match action {
            Action::PairServer => self.pair_server(),
            Action::ForgetServer(id) => self.forget_server(&id),
            Action::AddAccountOn(id) => self.add_account_on(&id),
            Action::LinkNewAccountOn(id) => self.link_new_account_on(&id),
            Action::ChooseLinkPlace(place) => self.set_link_place(place),
            _ => {}
        }
        #[cfg(not(feature = "remote"))]
        if let Action::PairServer
        | Action::ForgetServer(_)
        | Action::AddAccountOn(_)
        | Action::LinkNewAccountOn(_)
        | Action::ChooseLinkPlace(_) = action
        {
            log::debug!("this build has no remote mode");
        }
    }

    /// How far this window reaches the server of the account on screen;
    /// `None` for a local account.
    #[cfg(feature = "remote")]
    pub fn server_reach(&self) -> Option<crate::remote::client::Reach> {
        let place = self.roster.remote_of(&self.account().id)?;
        Some(
            self.remotes
                .links
                .reach(&crate::remote::client::servers::ServerId(
                    place.server.clone(),
                )),
        )
    }

    /// Whether the account on screen is read-only (ADR-009): on a server
    /// this window cannot reach now, or one this computer is still catching
    /// up with. Nothing that would send is offered, and what would send is
    /// refused (`read_only`); what this computer keeps is still shown.
    pub fn server_down(&self) -> bool {
        #[cfg(feature = "remote")]
        {
            self.server_reach()
                .is_some_and(|reach| reach != crate::remote::client::Reach::Up)
                || self.backend.read_only()
        }
        #[cfg(not(feature = "remote"))]
        false
    }

    /// Whether the account on screen is on a server it reaches, and only
    /// catching up with it before it may send again (step 5.6).
    pub fn catching_up(&self) -> bool {
        #[cfg(feature = "remote")]
        {
            self.server_reach() == Some(crate::remote::client::Reach::Up)
                && self.backend.read_only()
        }
        #[cfg(not(feature = "remote"))]
        false
    }

    /// What stands in place of the composer while the account on screen is
    /// read-only: why sending is off, and when it is back.
    pub fn send_off_text(&self) -> String {
        crate::util::words(
            self.locale,
            if self.catching_up() {
                crate::util::Words::ServerSendCatchingUp
            } else {
                crate::util::Words::ServerSendOff
            },
        )
    }

    /// Asks the server to unlink account `id` and delete it there, for every
    /// desktop. The account stays here until the server reports it gone.
    pub(super) fn unlink_remote_account(&mut self, id: &AccountId) {
        if self.roster.remote_of(id).is_none() {
            log::warn!("account {id} is not on a server; nothing to unlink there");
            return;
        }
        if let Some(account) = self.accounts.iter().find(|account| account.id == *id) {
            account.backend.send(Command::RemoveAccount);
        }
    }

    /// Adds a new local account, waiting to be linked, behind the others,
    /// for when a server's last account goes. Whether there is one.
    pub(super) fn push_replacement_account(&mut self) -> bool {
        let id = self.roster.allocate();
        let Some(account) = self.new_local_account(id) else {
            return false;
        };
        account.backend.send(Command::SetDownloadFolder(
            self.settings.download_folder.clone(),
        ));
        account
            .backend
            .send(Command::SetPreferredDevices(self.settings.devices.clone()));
        account.backend.send(Command::SetKeepChatsArchived(
            self.settings.keep_chats_archived,
        ));
        self.accounts.push(account);
        self.set_link_place(crate::model::LinkPlace::Ask);
        true
    }
}

/// What the demo's server account (`demo::remote`) needs of the window: its
/// waker, and the backends' events applied now rather than at the next
/// frame.
#[cfg(all(
    any(test, feature = "demo"),
    feature = "gui",
    feature = "remote",
    feature = "server"
))]
impl App {
    pub(crate) fn demo_waker(&self) -> crate::backend::Waker {
        self.waker.clone()
    }

    pub(crate) fn demo_apply_events(&mut self) {
        self.handle_events();
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::backend::{Backend, Event};
    use crate::model::Action;
    use crate::paths::AppDirs;
    use crate::settings::{AccountRoster, AccountSettings, Settings};

    fn place(account: &str) -> RemoteAccountRef {
        RemoteAccountRef {
            server: "s1".into(),
            account: account.into(),
        }
    }

    /// Account 1 local, and a remote account behind a recording backend,
    /// its folders holding a cached file and its settings.
    fn with_remote(
        root: &std::path::Path,
    ) -> (
        App,
        UnboundedReceiver<Command>,
        std::sync::mpsc::Sender<Event>,
        AccountId,
    ) {
        let dirs = AppDirs::under(root);
        let mut app = App::headless(dirs.clone(), Settings::default()).0;
        let id = app.roster.allocate_remote(place("3")).unwrap();
        let mut account = Account::detached(&dirs, id.clone(), AccountSettings::default())
            .unwrap()
            .0;
        let (backend, commands, events) = Backend::recording_with_events();
        account.backend = backend;
        std::fs::create_dir_all(account.dirs.media_cache_dir()).unwrap();
        std::fs::write(account.dirs.media_cache_dir().join("photo.jpg"), b"photo").unwrap();
        std::fs::write(account.dirs.settings_file(), "{}").unwrap();
        app.accounts.push(account);
        app.active = 0;
        (app, commands, events, id)
    }

    fn recorded(commands: &mut UnboundedReceiver<Command>) -> Vec<Command> {
        std::iter::from_fn(|| commands.try_recv().ok()).collect()
    }

    fn saved_roster(app: &App) -> AccountRoster {
        assert!(app.files.flush(Duration::from_secs(10)));
        AccountRoster::load(&app.dirs.accounts_file()).unwrap()
    }

    #[test]
    fn removing_a_remote_account_forgets_it_here_and_asks_the_server_nothing() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, mut commands, _events, id) = with_remote(root.path());
        let dirs = app.accounts[1].dirs.clone();
        let first = app.accounts[0].dirs.clone();
        let ctx = egui::Context::default();
        app.apply(Action::RemoveAccount(id.clone()), &ctx);
        assert_eq!(app.accounts.len(), 1);
        assert_eq!(app.account().id, AccountId::first());
        assert!(!dirs.state.exists(), "its settings here are gone");
        assert!(!dirs.cache.exists(), "its cache here is gone");
        assert!(first.state.exists(), "the other account is untouched");
        assert!(
            !recorded(&mut commands)
                .iter()
                .any(|command| matches!(command, Command::RemoveAccount | Command::Unlink)),
            "the server is not asked to unlink"
        );
        let roster = saved_roster(&app);
        assert_eq!(roster.order, ["1".to_string()]);
        assert!(roster.remote.is_empty());
    }

    #[test]
    fn unlinking_on_the_server_waits_for_it_then_forgets_the_account() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, mut commands, events, id) = with_remote(root.path());
        let dirs = app.accounts[1].dirs.clone();
        let ctx = egui::Context::default();
        app.apply(Action::UnlinkRemoteAccount(id.clone()), &ctx);
        assert!(
            recorded(&mut commands)
                .iter()
                .any(|command| matches!(command, Command::RemoveAccount))
        );
        assert_eq!(app.accounts.len(), 2, "kept until the server says so");
        assert!(dirs.cache.exists());

        events.send(Event::AccountRemoved).unwrap();
        app.handle_events();
        assert_eq!(app.accounts.len(), 1);
        assert!(!dirs.cache.exists());
        assert!(
            !recorded(&mut commands)
                .iter()
                .any(|command| matches!(command, Command::Unlink)),
            "nothing else goes to the server"
        );
        assert!(saved_roster(&app).remote.is_empty());
    }

    #[test]
    fn a_local_account_is_not_unlinked_through_the_server_action() {
        let directory = tempfile::tempdir().unwrap();
        let (mut app, _events) =
            App::headless(AppDirs::under(directory.path()), Settings::default());
        let (backend, mut commands) = Backend::recording();
        app.accounts[0].backend = backend;
        let ctx = egui::Context::default();
        app.apply(Action::UnlinkRemoteAccount(AccountId::first()), &ctx);
        assert!(recorded(&mut commands).is_empty());
    }

    #[test]
    fn a_servers_last_account_gives_way_to_a_new_local_one() {
        let root = tempfile::tempdir().unwrap();
        let dirs = AppDirs::under(root.path());
        let mut roster = AccountRoster {
            order: Vec::new(),
            ..AccountRoster::default()
        };
        let id = roster.allocate_remote(place("1")).unwrap();
        let (account, events) =
            Account::detached(&dirs, id.clone(), AccountSettings::default()).unwrap();
        let mut app = App::with_accounts(
            dirs,
            Settings::default(),
            roster,
            vec![account],
            0,
            crate::backend::Waker::default(),
        );
        events.send(Event::AccountRemoved).unwrap();
        app.handle_events();
        assert_eq!(app.accounts.len(), 1);
        assert_ne!(app.account().id, id);
        let roster = saved_roster(&app);
        assert_eq!(roster.order, [app.account().id.0.clone()]);
        assert!(roster.remote.is_empty());
    }

    #[test]
    fn adding_a_listed_server_account_shows_it_instead_of_a_copy() {
        let root = tempfile::tempdir().unwrap();
        let (mut app, _commands, _events, id) = with_remote(root.path());
        let ctx = egui::Context::default();
        app.apply(
            Action::AddRemoteAccount {
                server: "s1".into(),
                account: "3".into(),
            },
            &ctx,
        );
        assert_eq!(app.accounts.len(), 2);
        assert_eq!(app.account().id, id);

        // A new one opens detached here, with nothing paired, and makes no
        // session or archive.
        app.apply(
            Action::AddRemoteAccount {
                server: "s1".into(),
                account: "4".into(),
            },
            &ctx,
        );
        assert_eq!(app.accounts.len(), 3);
        let added = app.account();
        assert!(added.backend.is_offline());
        assert!(!added.dirs.session_db().exists());
        assert!(!added.dirs.archive_db().exists());
        assert!(!app.adding_account);
        assert_eq!(
            saved_roster(&app).remote_of(&app.account().id),
            Some(&place("4"))
        );
    }
}
