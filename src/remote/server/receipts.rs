//! Which group messages' receipts each connection follows (ADR-006, Phase 4
//! step 4.2).
//!
//! A window follows one message's receipts while its "Message info" is open
//! (`WatchReceipts`). Several desktops may each have one open, on the same
//! message or on different ones, so [`ReceiptWatches`] keeps one watched
//! message per connection and hands the worker the union of them
//! (`Command::WatchReceiptsOf`). The worker rereads every message in that
//! list whenever it changes and rereads one message whenever a receipt for
//! it is filed; each `Receipts` it emits names its chat and message, and
//! goes to the connections following that message and only those
//! ([`ReceiptWatches::watchers`]).
//!
//! - A connection starting to follow a message always has the worker reread
//!   the list, even when another connection follows the same message
//!   already, so the newcomer hears the current receipts at once. The
//!   others hear the same receipts again; the window shows the newest.
//! - A connection that stops following, closes or is dropped leaves the
//!   list. The worker is told only when the union changed.
//!
//! The worker's own interface, `WatchReceipts`, still follows one message,
//! as upstream's window uses it; `WatchReceiptsOf` is the hub's alone and
//! never comes from a window. Nothing here is logged: chat and message ids
//! stay out of logs.

use std::collections::BTreeMap;

use super::ConnectionId;
use crate::backend::Command;
use crate::model::ChatId;

/// One account's followed messages, per connection.
#[derive(Debug, Default)]
pub struct ReceiptWatches {
    /// Each connection's followed message, by chat and message id.
    by_connection: BTreeMap<ConnectionId, (ChatId, String)>,
}

impl ReceiptWatches {
    /// `connection` follows `watched`, or nothing with `None`. Returns what
    /// the worker must be told.
    pub fn watch(
        &mut self,
        connection: ConnectionId,
        watched: Option<(ChatId, String)>,
    ) -> Option<Command> {
        match watched {
            Some(watched) => {
                self.by_connection.insert(connection, watched);
                Some(self.command())
            }
            None => self.forget(connection),
        }
    }

    /// `connection` is gone, or follows nothing any more. Returns what the
    /// worker must be told: nothing unless the union changed.
    pub fn forget(&mut self, connection: ConnectionId) -> Option<Command> {
        let before = self.union();
        self.by_connection.remove(&connection)?;
        (self.union() != before).then(|| self.command())
    }

    /// The connections following `message` in `chat`, in the order they
    /// attached.
    pub fn watchers(&self, chat: &str, message: &str) -> Vec<ConnectionId> {
        self.by_connection
            .iter()
            .filter(|(_, (watched, id))| watched == chat && id == message)
            .map(|(connection, _)| *connection)
            .collect()
    }

    /// Every followed message once, in the order of the first connection
    /// following it.
    fn union(&self) -> Vec<(ChatId, String)> {
        let mut union: Vec<(ChatId, String)> = Vec::new();
        for watched in self.by_connection.values() {
            if !union.contains(watched) {
                union.push(watched.clone());
            }
        }
        union
    }

    fn command(&self) -> Command {
        Command::WatchReceiptsOf(self.union())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn target(chat: &str, message: &str) -> Option<(ChatId, String)> {
        Some((chat.into(), message.into()))
    }

    fn told(command: Option<Command>) -> Option<Vec<(String, String)>> {
        match command {
            Some(Command::WatchReceiptsOf(list)) => Some(list),
            None => None,
            Some(_) => panic!("only WatchReceiptsOf"),
        }
    }

    fn list(entries: &[(&str, &str)]) -> Option<Vec<(String, String)>> {
        Some(
            entries
                .iter()
                .map(|(chat, message)| ((*chat).into(), (*message).into()))
                .collect(),
        )
    }

    #[test]
    fn the_worker_follows_the_union_of_the_connections() {
        let mut watches = ReceiptWatches::default();
        let (a, b, c) = (ConnectionId(1), ConnectionId(2), ConnectionId(3));
        assert_eq!(
            told(watches.watch(a, target("g", "m"))),
            list(&[("g", "m")])
        );
        assert_eq!(
            told(watches.watch(b, target("g", "n"))),
            list(&[("g", "m"), ("g", "n")])
        );
        // The same message again: the worker rereads so `c` hears it now.
        assert_eq!(
            told(watches.watch(c, target("g", "m"))),
            list(&[("g", "m"), ("g", "n")])
        );
        assert_eq!(watches.watchers("g", "m"), [a, c]);
        assert_eq!(watches.watchers("g", "n"), [b]);
        assert!(watches.watchers("g", "other").is_empty());
        assert!(watches.watchers("other", "m").is_empty());

        // `a` moves to another message.
        assert_eq!(
            told(watches.watch(a, target("h", "x"))),
            list(&[("h", "x"), ("g", "n"), ("g", "m")])
        );
        assert_eq!(watches.watchers("g", "m"), [c]);
    }

    #[test]
    fn a_connection_that_stops_or_goes_leaves_the_union() {
        let mut watches = ReceiptWatches::default();
        let (a, b) = (ConnectionId(1), ConnectionId(2));
        watches.watch(a, target("g", "m"));
        watches.watch(b, target("g", "m"));
        // Another still follows the message: nothing changes for the worker.
        assert_eq!(told(watches.watch(a, None)), None);
        assert_eq!(watches.watchers("g", "m"), [b]);
        assert_eq!(told(watches.forget(b)), list(&[]));
        assert!(watches.watchers("g", "m").is_empty());
        // Forgetting a connection that followed nothing tells nothing.
        assert_eq!(told(watches.forget(a)), None);
        assert_eq!(told(watches.watch(ConnectionId(9), None)), None);
    }
}
