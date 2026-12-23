//! Where the first account runs. A build with remote mode asks on the
//! linking screen, before this computer asks WhatsApp for a code of its
//! own: on a server, which every computer shares and which is linked once,
//! or here.
//!
//! Until a place is chosen a local account that never started is held: its
//! backend waits for its startup permit, so there is no session, archive or
//! QR code to throw away. Once a server's account is linked, the unused
//! local one goes.

use super::App;
use crate::model::LinkPlace;

impl App {
    /// The startup permits of the backends that may start now.
    pub fn take_startups(&mut self) -> Vec<tokio::sync::oneshot::Sender<()>> {
        #[cfg(feature = "remote")]
        let holding = self.remotes.window.place != LinkPlace::Here;
        #[cfg(not(feature = "remote"))]
        let holding = false;
        self.accounts
            .iter_mut()
            .filter(|account| !(holding && account.never_started()))
            .filter_map(|account| account.backend.take_startup())
            .collect()
    }

    /// Asks where to run on a start with a single account of this computer.
    pub(super) fn ask_link_place(&mut self) {
        if self.accounts.len() == 1 && self.roster.remote_of(&self.account().id).is_none() {
            self.set_link_place(LinkPlace::Ask);
        }
    }

    pub(super) fn set_link_place(&mut self, place: LinkPlace) {
        #[cfg(feature = "remote")]
        {
            self.remotes.window.place = place;
            // The next frame hands out a held startup permit.
            self.waker.wake();
        }
        #[cfg(not(feature = "remote"))]
        let _ = place;
    }
}

#[cfg(feature = "remote")]
mod remote {
    use super::{App, LinkPlace};
    use crate::account::Account;
    use crate::backend::LinkStatus;
    use crate::model::AccountId;
    use crate::remote::client::ServerState;
    use crate::remote::client::servers::ServerId;
    use crate::remote::wire::AccountSummary;
    use crate::settings::RemoteAccountRef;

    /// Whether a local account holds nothing: it never started, or waits to
    /// be linked without a chat. One whose session or archive is on disk but
    /// not read yet does not count.
    fn is_blank(account: &Account) -> bool {
        account.chats.is_empty()
            && match &account.link {
                LinkStatus::Starting => account.never_started(),
                LinkStatus::Unlinked { .. } => true,
                _ => false,
            }
    }

    impl App {
        /// Whether the account on screen is this computer's first, unlinked
        /// and not being linked by phone number, so it may still run on a
        /// server instead.
        pub fn may_choose_link_place(&self) -> bool {
            let account = self.account();
            !self.adding_account
                && self.roster.remote_of(&account.id).is_none()
                && !matches!(
                    &account.link,
                    LinkStatus::Unlinked { pair_code, pairing_phone, .. }
                        if pair_code.is_some() || pairing_phone.is_some()
                )
                // A build without local accounts starts none.
                && (is_blank(account)
                    || (cfg!(not(feature = "local"))
                        && matches!(account.link, LinkStatus::Starting)))
        }

        /// Whether the linking screen asks where the account runs.
        pub fn choosing_link_place(&self) -> bool {
            self.remotes.window.place != LinkPlace::Here && self.may_choose_link_place()
        }

        /// After pairing from the linking screen: shows the server's one
        /// linked account, offers several, or links a new one.
        pub(in crate::app) fn first_account_on(
            &mut self,
            server: ServerId,
            accounts: Vec<AccountSummary>,
        ) {
            match accounts.as_slice() {
                [] => self.remotes.window.link_when_up = Some(server),
                [only] if only.linked => {
                    let account = only.account.0.clone();
                    self.add_remote_account(RemoteAccountRef {
                        server: server.0,
                        account,
                    });
                }
                _ => self.offer_server_accounts(server, accounts, false),
            }
        }

        /// What waits on a server's connection or on its account: linking a
        /// new account once the first is up, and letting go of the unused
        /// local account once the second is linked.
        pub(in crate::app) fn link_place_tick(&mut self) {
            if let Some(server) = self.remotes.window.link_when_up.clone() {
                match self.remotes.links.state(&server) {
                    Some(ServerState::Connected { .. }) => {
                        self.remotes.window.link_when_up = None;
                        self.link_new_account_on(&server.0);
                    }
                    Some(ServerState::Stopped(_)) | None => {
                        self.remotes.window.link_when_up = None;
                    }
                    Some(_) => {}
                }
            }
            if self.remotes.window.place == LinkPlace::Here
                || self.roster.remote_of(&self.account().id).is_none()
                || !self.account().is_linked()
            {
                return;
            }
            self.remotes.window.place = LinkPlace::Here;
            let blank: Vec<(AccountId, bool)> = self
                .accounts
                .iter()
                .filter(|account| self.roster.remote_of(&account.id).is_none() && is_blank(account))
                .map(|account| (account.id.clone(), account.never_started()))
                .collect();
            for (id, never_started) in blank {
                if !never_started {
                    // Its worker stops first and reports back.
                    self.remove_account(id);
                } else if let Some(index) =
                    self.accounts.iter().position(|account| account.id == id)
                {
                    self.finish_removed(index);
                }
            }
        }
    }
}
