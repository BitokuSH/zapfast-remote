//! A remote account while its server is out of reach (ADR-009, Phase 5
//! step 5.6): read-only, from its replica, with nothing queued.
//!
//! Each command the window sends while the link is down is handled here by
//! what it is ([`while_offline`]): a query is answered by the replica, when
//! it may answer; a file the window asks for comes from this computer's
//! cache, or its bubble says the server is needed; presence and the
//! followed receipts are remembered for the next connection; what the
//! window asks for by itself (pages from the phone, pictures, read
//! receipts) is dropped quietly; and everything else a person did is
//! refused with one message ([`Words::ServerReadOnly`]), never sent later.
//!
//! [`Access`] says whether an account may send: only once its server is
//! reached and this computer caught up with it (the server's state
//! replayed, the replica at the server's newest change), so the window
//! never offers what it would have to take back. The connection sets it;
//! [`Backend::read_only`](crate::backend::Backend::read_only) reads it.
//!
//! [`Words::ServerReadOnly`]: crate::util::Words::ServerReadOnly

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use crate::backend::Command;
use crate::remote::classify::{CommandClass, command_class, command_name};

/// Whether one remote account may send: false (read-only) from the moment
/// it is attached until the connection has caught up with its server, and
/// again from the moment the connection is lost. Cheap to clone; every
/// clone shares the one state.
#[derive(Clone, Debug, Default)]
pub struct Access(Arc<AtomicBool>);

impl Access {
    /// Whether the account is read-only now.
    pub fn read_only(&self) -> bool {
        !self.0.load(Ordering::SeqCst)
    }

    /// Lets the account send, or stops it. Whether it changed.
    pub(super) fn set_writable(&self, writable: bool) -> bool {
        self.0.swap(writable, Ordering::SeqCst) != writable
    }
}

/// What a `Backend::remote` keeps of its account's link: whether it may
/// send, and a way to wait until the account's replica thread has let go
/// of the replica's file.
#[derive(Debug)]
pub struct RemoteHandle {
    access: Access,
    /// The window's **Download files automatically**.
    copies: Arc<AtomicBool>,
    /// Disconnected once the replica's thread ended (at once for an
    /// account without a replica).
    closed: std::sync::mpsc::Receiver<()>,
}

impl RemoteHandle {
    pub(super) fn new(
        access: Access,
        copies: Arc<AtomicBool>,
        closed: std::sync::mpsc::Receiver<()>,
    ) -> Self {
        Self {
            access,
            copies,
            closed,
        }
    }

    /// Whether files of the server's are copied without being asked for.
    /// Until this is said, none is but stickers.
    pub fn copy_by_itself(&self, automatic: bool) {
        self.copies.store(automatic, Ordering::Relaxed);
    }

    /// Whether the account is read-only now (ADR-009).
    pub fn read_only(&self) -> bool {
        self.access.read_only()
    }

    /// Waits at most `patience` for the account's replica thread to end,
    /// once the account was shut down, so its files can be deleted. Whether
    /// it ended.
    pub fn wait_closed(&self, patience: Duration) -> bool {
        let deadline = std::time::Instant::now() + patience;
        loop {
            let left = deadline.saturating_duration_since(std::time::Instant::now());
            match self.closed.recv_timeout(left) {
                Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => return true,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => return false,
                Ok(()) => {}
            }
        }
    }
}

/// What becomes of a command sent while the server is out of reach.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Offline {
    /// Kept for the next connection: presence and the followed receipts.
    Remember,
    /// A query: the replica answers it if it may, else it is dropped.
    Replica,
    /// A file the window asks for: from the cache, or its bubble says the
    /// server is needed (only when a person asked for it).
    File,
    /// Something the window asks for by itself: dropped quietly.
    Quiet,
    /// Something a person did: refused with the one read-only message.
    Refuse,
}

/// The actions the window sends by itself, never as something a person
/// did: while offline they are dropped without a word. Every other action
/// is refused out loud.
const BACKGROUND: &[&str] = &[
    "RefreshPoll",
    "FetchStatusMedia",
    "FetchAvatar",
    "FetchOlder",
    "SetHistoryPrefetch",
    "EnsureChat",
    "SaveDraft",
    "Composing",
    "MarkRead",
    "MarkPlayed",
    "MarkStatusViewed",
    "SetKeepChatsArchived",
    "FetchBlocklist",
    "FetchAccountPrivacy",
    "RefreshCommunities",
    "ChatOpened",
    "ForwardLimit",
    "RecentStickers",
    "ReplayState",
    "Reconnect",
];

/// What becomes of `command` while the server is out of reach.
pub(super) fn while_offline(command: &Command) -> Offline {
    match command {
        Command::SetOnline(_) | Command::WatchReceipts(_) => return Offline::Remember,
        Command::Download { .. } | Command::DownloadMotion { .. } => return Offline::File,
        _ => {}
    }
    match command_class(command) {
        CommandClass::Query => Offline::Replica,
        CommandClass::Action if told_by_person(command_name(command)) => Offline::Refuse,
        // Local and internal commands never reach the connection.
        CommandClass::Action | CommandClass::Local | CommandClass::Internal => Offline::Quiet,
    }
}

/// Whether the command named `name` is something a person did, rather than
/// a request the window makes by itself (pages, pictures, presence).
pub(super) fn told_by_person(name: &str) -> bool {
    !BACKGROUND.contains(&name) && !matches!(name, "SetOnline" | "WatchReceipts")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::remote::classify::COMMANDS;

    /// Every quiet name is an action the classification lists, so a renamed
    /// command cannot start toasting by accident.
    #[test]
    fn the_quiet_list_names_actions() {
        for name in BACKGROUND {
            let row = COMMANDS.iter().find(|row| row.variant == *name);
            assert!(
                row.is_some_and(|row| row.class == CommandClass::Action),
                "{name} is not an action"
            );
        }
    }

    #[test]
    fn offline_a_query_goes_to_the_replica_and_a_send_is_refused() {
        assert_eq!(while_offline(&Command::LoadStarred), Offline::Replica);
        assert_eq!(
            while_offline(&Command::SendText {
                chat: "fixture@s.whatsapp.net".into(),
                text: "fixture".into(),
                quoting: None,
                mentions: Vec::new(),
                preview: None,
            }),
            Offline::Refuse
        );
        assert_eq!(
            while_offline(&Command::MarkRead {
                chat: "fixture@s.whatsapp.net".into(),
                receipts: true,
            }),
            Offline::Quiet
        );
        assert_eq!(while_offline(&Command::SetOnline(true)), Offline::Remember);
        assert_eq!(
            while_offline(&Command::DownloadMotion {
                chat: "fixture@s.whatsapp.net".into(),
                message: "fixture".into(),
            }),
            Offline::File
        );
    }

    #[test]
    fn access_starts_read_only_and_is_shared() {
        let access = Access::default();
        let shared = access.clone();
        assert!(shared.read_only());
        assert!(access.set_writable(true));
        assert!(!access.set_writable(true), "no change");
        assert!(!shared.read_only());
    }
}
