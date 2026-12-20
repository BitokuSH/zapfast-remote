//! A stand-in engine that answers the window's actions the way the worker
//! would, from a small in-memory account: the demo's server account and
//! the tests of several desktops on one server (Phase 3 step 3.6).
//!
//! No WhatsApp and no archive: each account's state is a fixture handed in
//! when the engine is made (chats, their text messages, contacts, our own
//! name), and each action it understands changes that state and emits the
//! events the real worker emits for it, so the hub broadcasts them to every
//! desktop of the account. Anything else is ignored. An account with no
//! fixture is a new one waiting to be linked, with a fixture QR code.
//! Nothing here is logged.

use std::collections::{BTreeMap, HashMap};
use std::sync::Mutex;

use crate::backend::{Backend, Command, Event, LinkStatus, Waker};
use crate::model::{Chat, ChatId, Contact, Content, Delivery, Message, Reaction};
use crate::paths::AccountDirs;

use super::Engine;

/// The QR code a new account on the sample engine shows; a fixture.
pub const SAMPLE_QR: &str = "zapfast-sample-qr-fixture";

/// One account's fixture state.
#[derive(Clone, Debug, Default)]
pub struct SampleAccount {
    /// Our own id and name on the account.
    pub me: String,
    pub name: Option<String>,
    pub contacts: Vec<Contact>,
    /// The chat list, newest first.
    pub chats: Vec<Chat>,
    /// Each chat's messages, oldest first.
    pub messages: HashMap<ChatId, Vec<Message>>,
}

impl SampleAccount {
    /// The account with only its text messages: the sample's attachments
    /// are files on the desktop that made it, which a server would not have.
    pub fn text_only(mut self) -> Self {
        for messages in self.messages.values_mut() {
            messages.retain(|message| matches!(message.content, Content::Text { .. }));
        }
        self
    }
}

/// The engine: each account's worker is a thread over its fixture.
#[derive(Default)]
pub struct SampleEngine {
    accounts: Mutex<HashMap<String, SampleAccount>>,
    /// Each running account's event channel, for tests to emit what
    /// WhatsApp would bring.
    #[cfg(test)]
    outlets: Mutex<HashMap<String, (std::sync::mpsc::Sender<Event>, Waker)>>,
    /// The names of the commands each account's worker handled, in order.
    #[cfg(test)]
    heard: std::sync::Arc<Mutex<HashMap<String, Vec<&'static str>>>>,
}

impl SampleEngine {
    /// An engine whose account `id` (the server's number) starts as
    /// `account`; other accounts start unlinked.
    pub fn with(accounts: impl IntoIterator<Item = (String, SampleAccount)>) -> Self {
        Self {
            accounts: Mutex::new(accounts.into_iter().collect()),
            #[cfg(test)]
            outlets: Mutex::default(),
            #[cfg(test)]
            heard: Default::default(),
        }
    }

    /// Hands account `account`'s desktops `event` as its worker would, as
    /// though WhatsApp brought it.
    #[cfg(test)]
    pub fn emit(&self, account: &str, event: Event) {
        let outlets = self
            .outlets
            .lock()
            .unwrap_or_else(|poison| poison.into_inner());
        let (events, waker) = outlets.get(account).expect("a running account");
        events.send(event).expect("the account's worker runs");
        waker.wake();
    }

    /// The names of the commands account `account`'s worker handled so far.
    #[cfg(test)]
    pub fn heard(&self, account: &str) -> Vec<&'static str> {
        self.heard
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(account)
            .cloned()
            .unwrap_or_default()
    }
}

impl Engine for SampleEngine {
    fn start(&self, dirs: &AccountDirs, waker: Waker) -> Backend {
        let (backend, mut inbox, events) = Backend::recording_with_events();
        let fixture = self
            .accounts
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .get(dirs.id.as_str())
            .cloned();
        let mut worker = SampleWorker::new(fixture);
        #[cfg(test)]
        let heard = {
            self.outlets
                .lock()
                .unwrap_or_else(|poison| poison.into_inner())
                .insert(dirs.id.as_str().to_owned(), (events.clone(), waker.clone()));
            (self.heard.clone(), dirs.id.as_str().to_owned())
        };
        std::thread::Builder::new()
            .name("zapfast-sample-worker".into())
            .spawn(move || {
                // Ends when the hub drops the account's backend.
                while let Some(command) = inbox.blocking_recv() {
                    if matches!(command, Command::Shutdown) {
                        break;
                    }
                    #[cfg(test)]
                    heard
                        .0
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .entry(heard.1.clone())
                        .or_default()
                        .push(crate::remote::classify::command_name(&command));
                    for event in worker.handle(command) {
                        if events.send(event).is_err() {
                            return;
                        }
                    }
                    waker.wake();
                }
            })
            .expect("unable to start a sample worker");
        backend
    }

    fn key_identity(&self, _dirs: &AccountDirs) -> Option<String> {
        None
    }

    fn forget_key(&self, _identity: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// One account's worker state.
struct SampleWorker {
    /// `None` until linked: a new account.
    account: Option<SampleAccount>,
    drafts: BTreeMap<ChatId, String>,
    sent: u64,
}

impl SampleWorker {
    fn new(account: Option<SampleAccount>) -> Self {
        Self {
            account,
            drafts: BTreeMap::new(),
            sent: 0,
        }
    }

    /// The events the worker emits for `command`.
    fn handle(&mut self, command: Command) -> Vec<Event> {
        let Some(account) = self.account.as_mut() else {
            return match command {
                Command::ReplayState => vec![Event::StateReplay(vec![Event::Link(
                    LinkStatus::Unlinked {
                        qr: Some(SAMPLE_QR.into()),
                        pair_code: None,
                        pairing_phone: None,
                    },
                )])],
                _ => Vec::new(),
            };
        };
        match command {
            Command::ReplayState => {
                let drafts = self.drafts.clone().into_iter().collect();
                vec![Event::StateReplay(vec![
                    Event::Link(LinkStatus::Connected),
                    Event::Me {
                        id: account.me.clone(),
                        lid: None,
                        name: account.name.clone(),
                        about: None,
                    },
                    Event::Contacts(account.contacts.clone()),
                    Event::Chats(account.chats.clone()),
                    Event::Drafts(drafts),
                ])]
            }
            Command::LoadChat { chat, before } => {
                // One page holds the whole fixture: an older page is empty.
                let messages = match before {
                    None => account.messages.get(&chat).cloned().unwrap_or_default(),
                    Some(_) => Vec::new(),
                };
                vec![Event::Messages {
                    chat,
                    messages,
                    older: before.is_some(),
                    complete: true,
                }]
            }
            // The fixture is the chat's whole history: the phone has
            // nothing older.
            Command::FetchOlder { chat, .. } => vec![Event::OlderFetched {
                chat,
                more: false,
                silent: false,
            }],
            Command::SendText { chat, text, .. } => {
                self.sent += 1;
                let message = Message {
                    id: format!("sample-sent-{}", self.sent),
                    chat: chat.clone(),
                    sender: account.me.clone(),
                    sender_name: None,
                    from_me: true,
                    timestamp: crate::util::now(),
                    history_order: None,
                    content: Content::text(text),
                    status: Delivery::Sent,
                    delivered_at: None,
                    read_at: None,
                    quoted: None,
                    reactions: Vec::new(),
                    edited: false,
                    mentions: Vec::new(),
                    forwarded: false,
                    thumbnail: None,
                };
                account
                    .messages
                    .entry(chat.clone())
                    .or_default()
                    .push(message.clone());
                let mut events = vec![Event::Messages {
                    chat: chat.clone(),
                    messages: vec![message.clone()],
                    older: false,
                    complete: false,
                }];
                if let Some(row) = account.chats.iter_mut().find(|row| row.id == chat) {
                    row.last_activity = message.timestamp;
                    events.push(Event::ChatUpdated(Box::new(row.clone())));
                }
                events
            }
            Command::EditText { chat, id, text, .. } => {
                Self::update(account, &chat, &id, |message| {
                    message.content = Content::text(text);
                    message.edited = true;
                })
            }
            Command::React {
                chat,
                message,
                emoji,
            } => {
                let me = account.me.clone();
                Self::update(account, &chat, &message, |message| {
                    message.reactions.retain(|reaction| !reaction.from_me);
                    if !emoji.is_empty() {
                        message.reactions.push(Reaction {
                            sender: me,
                            from_me: true,
                            emoji,
                        });
                    }
                })
            }
            Command::Revoke { chat, id } => Self::update(account, &chat, &id, |message| {
                message.content = Content::Revoked;
            }),
            Command::DeleteLocal { chat, id } => {
                let Some(rows) = account.messages.get_mut(&chat) else {
                    return Vec::new();
                };
                let before = rows.len();
                rows.retain(|row| row.id != id);
                if rows.len() == before {
                    return Vec::new();
                }
                vec![Event::MessageDeleted { chat, id }]
            }
            Command::MarkRead { chat, .. } => Self::chat(account, &chat, |row| {
                row.unread = 0;
                row.marked_unread = false;
                row.unread_mention = None;
            }),
            Command::MarkUnread(chat) => Self::chat(account, &chat, |row| {
                row.marked_unread = true;
            }),
            Command::SaveDraft { chat, text } => {
                if text.trim().is_empty() {
                    self.drafts.remove(&chat);
                } else {
                    self.drafts.insert(chat, text);
                }
                vec![Event::Drafts(self.drafts.clone().into_iter().collect())]
            }
            Command::SetGroupName { chat, name } => Self::chat(account, &chat, |row| {
                row.name = name;
                row.group_subject_known = true;
            }),
            Command::ChangeGroupMember {
                chat,
                member,
                change,
            } => {
                use crate::group_admin::MemberChange;
                let mut events = Self::chat(account, &chat, |row| {
                    let settings = row.group_settings.get_or_insert_with(Default::default);
                    match change {
                        MemberChange::Remove => {
                            row.participants.retain(|id| *id != member);
                            settings.admins.retain(|id| *id != member);
                        }
                        MemberChange::Promote => {
                            if !settings.admins.contains(&member) {
                                settings.admins.push(member.clone());
                            }
                        }
                        MemberChange::Demote => settings.admins.retain(|id| *id != member),
                    }
                });
                if !events.is_empty() {
                    events.push(Event::GroupMemberChanged {
                        chat,
                        member,
                        change,
                        result: Ok(()),
                    });
                }
                events
            }
            _ => Vec::new(),
        }
    }

    /// Changes one message with `change` and reports it changed.
    fn update(
        account: &mut SampleAccount,
        chat: &str,
        id: &str,
        change: impl FnOnce(&mut Message),
    ) -> Vec<Event> {
        let Some(message) = account
            .messages
            .get_mut(chat)
            .and_then(|rows| rows.iter_mut().find(|row| row.id == id))
        else {
            return Vec::new();
        };
        change(message);
        vec![Event::MessageUpdated(Box::new(message.clone()))]
    }

    /// Changes one chat with `change` and reports it changed.
    fn chat(account: &mut SampleAccount, chat: &str, change: impl FnOnce(&mut Chat)) -> Vec<Event> {
        let Some(row) = account.chats.iter_mut().find(|row| row.id == chat) else {
            return Vec::new();
        };
        change(row);
        vec![Event::ChatUpdated(Box::new(row.clone()))]
    }
}
