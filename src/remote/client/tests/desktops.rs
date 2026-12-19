//! Two desktops on one server (Phase 3 step 3.6): two `Backend::remote`
//! handles for the same account, each on a link of its own, against the
//! hub behind its TLS listener with the sample engine answering their
//! actions as the worker would. What one desktop does, the other sees, as
//! the broadcasts the engine emits; what only answers the asker reaches the
//! asker only. Every chat, text and id is a fixture.

use super::*;
use crate::backend::LinkStatus;
use crate::group_admin::MemberChange;
use crate::model::{Chat, Contact, Content, Delivery, Message};
use crate::remote::server::sample::{SampleAccount, SampleEngine};

const ME: &str = "100000000009@s.whatsapp.net";
const GROUP: &str = "120363000000000042@g.us";
const MEMBER: &str = "100000000002@s.whatsapp.net";
const OTHER_MEMBER: &str = "100000000003@s.whatsapp.net";

fn row(chat: &str, id: &str, from_me: bool, text: &str) -> Message {
    Message {
        id: id.into(),
        chat: chat.into(),
        sender: if from_me { ME } else { chat }.into(),
        sender_name: None,
        from_me,
        timestamp: 1_700_000_000,
        history_order: None,
        content: Content::text(text),
        status: if from_me {
            Delivery::Read
        } else {
            Delivery::None
        },
        delivered_at: None,
        read_at: None,
        quoted: None,
        reactions: Vec::new(),
        edited: false,
        mentions: Vec::new(),
        forwarded: false,
        thumbnail: None,
    }
}

/// A person's chat with two unread messages and a group we run.
fn account_fixture() -> SampleAccount {
    let mut person = Chat::new(CHAT.into(), "Fixture Person".into());
    person.unread = 2;
    person.last_activity = 1_700_000_000;
    let mut group = Chat::new(GROUP.into(), "Fixture Group".into());
    group.participants = vec![ME.into(), MEMBER.into(), OTHER_MEMBER.into()];
    group.admin = true;
    group.info_locked = Some(true);
    group.group_settings = Some(crate::model::GroupSettings {
        admins: vec![ME.into()],
        super_admins: vec![ME.into()],
        ..Default::default()
    });
    let messages = [
        (
            CHAT.to_owned(),
            vec![
                row(CHAT, "p-0", false, "fixture hello"),
                row(CHAT, "p-1", false, "fixture question"),
                row(CHAT, "p-2", true, "fixture answer"),
            ],
        ),
        (
            GROUP.to_owned(),
            vec![row(GROUP, "g-0", true, "fixture plan")],
        ),
    ];
    SampleAccount {
        me: ME.into(),
        name: Some("Fixture Me".into()),
        contacts: vec![Contact {
            id: CHAT.into(),
            full_name: Some("Fixture Person".into()),
            first_name: None,
            push_name: None,
            saved: true,
        }],
        chats: vec![person, group],
        messages: messages.into_iter().collect(),
    }
}

/// The server and two desktops of its account 1, each with its state.
struct Desktops {
    first: Backend,
    second: Backend,
    _links: (RemoteLink, RemoteLink),
    _folders: (tempfile::TempDir, tempfile::TempDir),
    _server: Server,
}

fn desktops() -> Desktops {
    let engine = Arc::new(SampleEngine::with([("1".to_owned(), account_fixture())]));
    let server = Server::start_engine(
        &["1"],
        HubConfig::default(),
        engine,
        Arc::new(Fake::default()),
    );
    let folders = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first_link, first) = desktop(&server, folders.0.path());
    let (second_link, second) = desktop(&server, folders.1.path());
    for backend in [&first, &second] {
        // Each desktop asks for the state as it attaches, and gets it.
        let Event::StateReplay(state) = event(backend, is_replay) else {
            unreachable!()
        };
        assert!(state.iter().any(|event| matches!(
            event,
            Event::Chats(chats) if chats.len() == 2
        )));
        assert!(
            state
                .iter()
                .any(|event| matches!(event, Event::Link(LinkStatus::Connected)))
        );
    }
    Desktops {
        first,
        second,
        _links: (first_link, second_link),
        _folders: folders,
        _server: server,
    }
}

impl Desktops {
    /// Both desktops, the one acting first.
    fn both(&self) -> [&Backend; 2] {
        [&self.first, &self.second]
    }
}

/// The first event `backend` delivers that `pick` maps to something.
#[track_caller]
fn heard<T>(backend: &Backend, pick: impl Fn(&Event) -> Option<T>) -> T {
    let events = events_until(backend, |event| pick(event).is_some());
    events.iter().find_map(pick).unwrap()
}

fn text_of(content: &Content) -> Option<&str> {
    match content {
        Content::Text { text, .. } => Some(text),
        _ => None,
    }
}

fn updated<'a>(event: &'a Event, id: &str) -> Option<&'a Message> {
    match event {
        Event::MessageUpdated(message) if message.id == id => Some(message),
        _ => None,
    }
}

#[test]
fn a_text_sent_on_one_desktop_reaches_both() {
    let desktops = desktops();
    desktops.first.send(Command::SendText {
        chat: CHAT.into(),
        text: "fixture from the first desktop".into(),
        quoting: None,
        mentions: Vec::new(),
        preview: None,
    });
    for backend in desktops.both() {
        let message = heard(backend, |event| match event {
            Event::Messages { chat, messages, .. } if chat == CHAT => messages
                .iter()
                .find(|message| text_of(&message.content) == Some("fixture from the first desktop"))
                .cloned(),
            _ => None,
        });
        assert!(message.from_me);
        assert_eq!(message.chat, CHAT);
    }
}

#[test]
fn an_edit_and_a_reaction_on_either_desktop_reach_both() {
    let desktops = desktops();
    desktops.first.send(Command::EditText {
        chat: CHAT.into(),
        id: "p-2".into(),
        text: "fixture answer, edited".into(),
        mentions: Vec::new(),
    });
    for backend in desktops.both() {
        let message = heard(backend, |event| updated(event, "p-2").cloned());
        assert!(message.edited);
        assert_eq!(text_of(&message.content), Some("fixture answer, edited"));
    }

    desktops.second.send(Command::React {
        chat: CHAT.into(),
        message: "p-0".into(),
        emoji: "\u{1f44d}".into(),
    });
    for backend in desktops.both() {
        let message = heard(backend, |event| updated(event, "p-0").cloned());
        assert_eq!(message.reactions.len(), 1);
        assert!(message.reactions[0].from_me);
        assert_eq!(message.reactions[0].emoji, "\u{1f44d}");
    }

    // Taking the reaction back on the first desktop reaches the second too.
    desktops.first.send(Command::React {
        chat: CHAT.into(),
        message: "p-0".into(),
        emoji: String::new(),
    });
    for backend in desktops.both() {
        let message = heard(backend, |event| updated(event, "p-0").cloned());
        assert!(message.reactions.is_empty());
    }
}

#[test]
fn deleting_for_everyone_and_for_me_reach_both() {
    let desktops = desktops();
    desktops.first.send(Command::Revoke {
        chat: CHAT.into(),
        id: "p-2".into(),
    });
    for backend in desktops.both() {
        let message = heard(backend, |event| updated(event, "p-2").cloned());
        assert_eq!(message.content, Content::Revoked);
    }

    desktops.second.send(Command::DeleteLocal {
        chat: CHAT.into(),
        id: "p-1".into(),
    });
    for backend in desktops.both() {
        heard(backend, |event| match event {
            Event::MessageDeleted { chat, id } if chat == CHAT && id == "p-1" => Some(()),
            _ => None,
        });
    }

    // A desktop that opens the chat afterwards gets the page without it.
    desktops.first.send(Command::LoadChat {
        chat: CHAT.into(),
        before: None,
    });
    for backend in desktops.both() {
        let page = heard(backend, |event| match event {
            Event::Messages {
                chat,
                messages,
                older: false,
                complete: true,
            } if chat == CHAT => Some(messages.clone()),
            _ => None,
        });
        let ids: Vec<&str> = page.iter().map(|message| message.id.as_str()).collect();
        assert_eq!(ids, ["p-0", "p-2"]);
    }
}

#[test]
fn read_state_and_drafts_are_shared_by_the_account() {
    let desktops = desktops();
    desktops.second.send(Command::MarkRead {
        chat: CHAT.into(),
        receipts: true,
    });
    for backend in desktops.both() {
        let chat = heard(backend, |event| match event {
            Event::ChatUpdated(chat) if chat.id == CHAT => Some(chat.clone()),
            _ => None,
        });
        assert_eq!(chat.unread, 0);
    }

    desktops.first.send(Command::MarkUnread(CHAT.into()));
    for backend in desktops.both() {
        let chat = heard(backend, |event| match event {
            Event::ChatUpdated(chat) if chat.id == CHAT => Some(chat.clone()),
            _ => None,
        });
        assert!(chat.marked_unread);
    }

    // A draft typed on one desktop shows on the other (last write wins).
    desktops.first.send(Command::SaveDraft {
        chat: CHAT.into(),
        text: "fixture draft".into(),
    });
    for backend in desktops.both() {
        let drafts = heard(backend, |event| match event {
            Event::Drafts(drafts) => Some(drafts.clone()),
            _ => None,
        });
        assert_eq!(drafts, [(CHAT.to_owned(), "fixture draft".to_owned())]);
    }
    desktops.second.send(Command::SaveDraft {
        chat: CHAT.into(),
        text: String::new(),
    });
    for backend in desktops.both() {
        let drafts = heard(backend, |event| match event {
            Event::Drafts(drafts) => Some(drafts.clone()),
            _ => None,
        });
        assert!(drafts.is_empty());
    }

    // A desktop that comes back later gets the drafts with the state.
    desktops.first.send(Command::SaveDraft {
        chat: GROUP.into(),
        text: "fixture group draft".into(),
    });
    heard(&desktops.second, |event| {
        matches!(event, Event::Drafts(drafts) if !drafts.is_empty()).then_some(())
    });
    let folders = tempfile::tempdir().unwrap();
    let (_link, third) = desktop(&desktops._server, folders.path());
    let Event::StateReplay(state) = event(&third, is_replay) else {
        unreachable!()
    };
    assert!(state.iter().any(|event| matches!(
        event,
        Event::Drafts(drafts) if drafts == &[(GROUP.to_owned(), "fixture group draft".to_owned())]
    )));
}

#[test]
fn managing_a_group_answers_the_asker_and_shows_the_change_on_both() {
    let desktops = desktops();
    desktops.first.send(Command::ChangeGroupMember {
        chat: GROUP.into(),
        member: MEMBER.into(),
        change: MemberChange::Remove,
    });
    // The change shows on both desktops, and the answer goes to the
    // desktop that asked, and only there.
    let removed = |event: &Event| match event {
        Event::ChatUpdated(chat) if chat.id == GROUP => Some(chat.participants.clone()),
        _ => None,
    };
    let first = events_until(&desktops.first, |event| {
        matches!(
            event,
            Event::GroupMemberChanged {
                chat,
                member,
                change: MemberChange::Remove,
                result: Ok(()),
            } if chat == GROUP && member == MEMBER
        )
    });
    let second = heard(&desktops.second, removed);
    for participants in [first.iter().find_map(removed).unwrap(), second] {
        assert!(!participants.iter().any(|id| id == MEMBER));
        assert_eq!(participants.len(), 2);
    }
    assert!(!hears(&desktops.second, |event| matches!(
        event,
        Event::GroupMemberChanged { .. }
    )));

    // A rename on the second desktop reaches the first.
    desktops.second.send(Command::SetGroupName {
        chat: GROUP.into(),
        name: "Fixture Group, renamed".into(),
    });
    for backend in desktops.both() {
        let chat = heard(backend, |event| match event {
            Event::ChatUpdated(chat) if chat.id == GROUP => Some(chat.clone()),
            _ => None,
        });
        assert_eq!(chat.name, "Fixture Group, renamed");
    }
}
