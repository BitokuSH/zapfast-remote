//! One account's presence and typing as the people at its windows set them
//! (ADR-006, Phase 4 steps 4.1 and 4.3).
//!
//! Every connection says for itself whether its window is in use
//! (`SetOnline`) and whether its person is typing in a chat (`Composing`).
//! [`Presence`] keeps both per connection and turns them into the account's
//! one state, handing back a command for the worker only when that state
//! changes:
//!
//! - Online is the OR of the connections' last `SetOnline`. The worker hears
//!   `SetOnline(true)` when the first connection says so and
//!   `SetOnline(false)` when the last one stops saying so or goes away. The
//!   worker's own linger then applies once: focus moving from one desktop
//!   to another may reach the hub as "A off" before "B on", which the hub
//!   passes on as it comes, and the worker's linger keeps that from showing
//!   the account unavailable. The hub adds no linger of its own.
//! - Typing is kept per chat as the connections typing there, in the order
//!   they started. The worker hears `Composing { composing: true }` when the
//!   first one starts and `composing: false` (WhatsApp's "paused") when the
//!   last one stops or goes away, so two desktops typing in one chat show
//!   one indicator. A repeated start from the connection that started first
//!   is passed on, so a client that refreshes its indicator keeps it fresh
//!   through the hub; repeats from the others are not, and neither is a
//!   stop from a connection that was not typing there.
//!
//! `Composing` carries only whether the person types: ZapFast sends no
//! recording state. Should a recording kind be added, it is a state of its
//! own and is kept per chat and kind in the same way, so one person
//! recording and another typing would each show their own indicator.
//!
//! A connection that closes, and one that misses heartbeats until its
//! transport gives up on it, is [`forgotten`](Presence::forget): it stops
//! holding the account online and stops typing everywhere.
//!
//! Nothing here starts on its own. With no connection the account is
//! offline and types nowhere, which is how every account starts; the server
//! has no flag, environment variable, setting or command that sets presence
//! or typing, and must never gain one (FR-R6).

use std::collections::{BTreeMap, HashMap};

use super::ConnectionId;
use crate::backend::Command;
use crate::model::ChatId;

/// One account's presence and typing, per connection.
#[derive(Debug, Default)]
pub struct Presence {
    /// Each connection's last `SetOnline`.
    online: HashMap<ConnectionId, bool>,
    /// What the worker was last told; `false` before anything was said,
    /// which is how the worker starts.
    told_online: bool,
    /// The connections typing in each chat, the first one first. A chat no
    /// one types in has no entry.
    composing: BTreeMap<ChatId, Vec<ConnectionId>>,
}

impl Presence {
    /// `connection`'s window is in use, or no longer is. Returns what the
    /// worker must hear, if the account's state changed.
    pub fn set_online(&mut self, connection: ConnectionId, online: bool) -> Option<Command> {
        self.online.insert(connection, online);
        self.settle_online()
    }

    /// `connection`'s person started or stopped typing in `chat`. Returns
    /// what the worker must hear: a start when no one typed there, a stop
    /// when the last one stopped, a repeated start from the connection
    /// that started first, and nothing otherwise.
    pub fn composing(
        &mut self,
        connection: ConnectionId,
        chat: ChatId,
        composing: bool,
    ) -> Option<Command> {
        if composing {
            let typing = self.composing.entry(chat.clone()).or_default();
            if typing.first() == Some(&connection) || typing.is_empty() {
                if typing.is_empty() {
                    typing.push(connection);
                }
                return Some(Command::Composing {
                    chat,
                    composing: true,
                });
            }
            if !typing.contains(&connection) {
                typing.push(connection);
            }
            return None;
        }
        let typing = self.composing.get_mut(&chat)?;
        let before = typing.len();
        typing.retain(|known| *known != connection);
        if typing.len() == before || !typing.is_empty() {
            return None;
        }
        self.composing.remove(&chat);
        Some(Command::Composing {
            chat,
            composing: false,
        })
    }

    /// `connection` is gone: it stops typing in every chat and no longer
    /// holds the account online. Returns what the worker must hear, the
    /// stops first.
    pub fn forget(&mut self, connection: ConnectionId) -> Vec<Command> {
        let mut commands = Vec::new();
        let chats: Vec<ChatId> = self
            .composing
            .iter()
            .filter(|(_, typing)| typing.contains(&connection))
            .map(|(chat, _)| chat.clone())
            .collect();
        for chat in chats {
            commands.extend(self.composing(connection, chat, false));
        }
        if self.online.remove(&connection).is_some() {
            commands.extend(self.settle_online());
        }
        commands
    }

    /// Whether the worker was last told the account is online.
    #[cfg(test)]
    pub fn is_online(&self) -> bool {
        self.told_online
    }

    /// How many chats someone types in.
    #[cfg(test)]
    pub fn typing_chats(&self) -> usize {
        self.composing.len()
    }

    fn settle_online(&mut self) -> Option<Command> {
        let wanted = self.online.values().any(|online| *online);
        if wanted == self.told_online {
            return None;
        }
        self.told_online = wanted;
        Some(Command::SetOnline(wanted))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: ConnectionId = ConnectionId(1);
    const B: ConnectionId = ConnectionId(2);
    const C: ConnectionId = ConnectionId(3);
    const CHAT: &str = "fixture-chat";
    const OTHER: &str = "fixture-other";

    fn online(command: Option<Command>) -> Option<bool> {
        match command {
            Some(Command::SetOnline(online)) => Some(online),
            None => None,
            Some(other) => panic!("not presence: {other:?}"),
        }
    }

    fn typing(command: Option<Command>) -> Option<(String, bool)> {
        match command {
            Some(Command::Composing { chat, composing }) => Some((chat, composing)),
            None => None,
            Some(other) => panic!("not typing: {other:?}"),
        }
    }

    fn start(chat: &str) -> Option<(String, bool)> {
        Some((chat.to_owned(), true))
    }

    fn stop(chat: &str) -> Option<(String, bool)> {
        Some((chat.to_owned(), false))
    }

    #[test]
    fn nothing_is_online_or_typing_until_a_connection_says_so() {
        let mut presence = Presence::default();
        assert!(!presence.is_online());
        assert!(presence.forget(A).is_empty());
        assert_eq!(online(presence.set_online(A, false)), None);
        assert_eq!(typing(presence.composing(A, CHAT.into(), false)), None);
        assert!(!presence.is_online());
        assert_eq!(presence.typing_chats(), 0);
    }

    #[test]
    fn online_is_the_or_of_the_connections_told_only_on_change() {
        let mut presence = Presence::default();
        assert_eq!(online(presence.set_online(A, true)), Some(true));
        assert_eq!(online(presence.set_online(A, true)), None);
        assert_eq!(online(presence.set_online(B, true)), None);
        assert_eq!(online(presence.set_online(A, false)), None);
        assert_eq!(online(presence.set_online(B, false)), Some(false));
        assert_eq!(online(presence.set_online(B, false)), None);
    }

    #[test]
    fn focus_moving_between_connections_is_told_as_it_comes() {
        let mut presence = Presence::default();
        assert_eq!(online(presence.set_online(A, true)), Some(true));
        // B gains focus before A hears it lost it: nothing changes.
        assert_eq!(online(presence.set_online(B, true)), None);
        assert_eq!(online(presence.set_online(A, false)), None);
        // A loses focus before B gains it: off, then on, which the
        // worker's linger absorbs.
        assert_eq!(online(presence.set_online(B, false)), Some(false));
        assert_eq!(online(presence.set_online(A, true)), Some(true));
    }

    #[test]
    fn a_connection_that_goes_takes_its_presence_and_typing_with_it() {
        let mut presence = Presence::default();
        presence.set_online(A, true);
        presence.composing(A, CHAT.into(), true);
        presence.composing(A, OTHER.into(), true);
        let commands: Vec<String> = presence
            .forget(A)
            .iter()
            .map(|command| format!("{command:?}"))
            .collect();
        assert_eq!(commands.len(), 3);
        assert!(commands[0].contains("Composing") && commands[0].contains(CHAT));
        assert!(commands[1].contains("Composing") && commands[1].contains(OTHER));
        assert_eq!(commands[2], "SetOnline(false)", "the stops come first");
        assert!(presence.forget(A).is_empty(), "forgotten once");
    }

    #[test]
    fn one_going_leaves_the_others_online() {
        let mut presence = Presence::default();
        presence.set_online(A, true);
        presence.set_online(B, true);
        assert!(presence.forget(A).is_empty());
        assert!(presence.is_online());
        assert_eq!(presence.forget(B).len(), 1);
        assert!(!presence.is_online());
    }

    #[test]
    fn two_typing_in_one_chat_show_one_indicator() {
        let mut presence = Presence::default();
        assert_eq!(
            typing(presence.composing(A, CHAT.into(), true)),
            start(CHAT)
        );
        assert_eq!(typing(presence.composing(B, CHAT.into(), true)), None);
        assert_eq!(typing(presence.composing(B, CHAT.into(), true)), None);
        // One stopping leaves the other typing.
        assert_eq!(typing(presence.composing(A, CHAT.into(), false)), None);
        assert_eq!(
            typing(presence.composing(B, CHAT.into(), false)),
            stop(CHAT)
        );
        assert_eq!(presence.typing_chats(), 0);
    }

    #[test]
    fn the_first_typer_refreshes_and_the_next_one_takes_over() {
        let mut presence = Presence::default();
        assert_eq!(
            typing(presence.composing(A, CHAT.into(), true)),
            start(CHAT)
        );
        assert_eq!(typing(presence.composing(B, CHAT.into(), true)), None);
        assert_eq!(
            typing(presence.composing(A, CHAT.into(), true)),
            start(CHAT)
        );
        assert_eq!(typing(presence.composing(A, CHAT.into(), false)), None);
        assert_eq!(
            typing(presence.composing(B, CHAT.into(), true)),
            start(CHAT)
        );
    }

    #[test]
    fn a_stop_from_one_not_typing_changes_nothing() {
        let mut presence = Presence::default();
        assert_eq!(
            typing(presence.composing(A, CHAT.into(), true)),
            start(CHAT)
        );
        assert_eq!(typing(presence.composing(C, CHAT.into(), false)), None);
        assert_eq!(typing(presence.composing(C, OTHER.into(), false)), None);
        assert_eq!(presence.typing_chats(), 1);
    }

    #[test]
    fn chats_are_apart() {
        let mut presence = Presence::default();
        assert_eq!(
            typing(presence.composing(A, CHAT.into(), true)),
            start(CHAT)
        );
        assert_eq!(
            typing(presence.composing(B, OTHER.into(), true)),
            start(OTHER)
        );
        assert_eq!(presence.forget(A).len(), 1);
        assert_eq!(presence.typing_chats(), 1);
    }

    #[test]
    fn typing_needs_no_presence_and_presence_no_typing() {
        let mut presence = Presence::default();
        assert_eq!(
            typing(presence.composing(A, CHAT.into(), true)),
            start(CHAT)
        );
        assert!(!presence.is_online());
        assert_eq!(
            typing(presence.composing(A, CHAT.into(), false)),
            stop(CHAT)
        );
        assert_eq!(online(presence.set_online(A, true)), Some(true));
        assert_eq!(presence.typing_chats(), 0);
    }
}
