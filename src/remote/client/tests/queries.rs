//! A desktop's replica answers its window's queries (Phase 5 step 5.5): once
//! the replica is installed and the server has confirmed the archive's
//! privacy state, no query reaches the server, through an install too, and
//! older history is paged from the replica before the server asks the
//! phone. Every chat, message and key is a fixture.

use super::replica::{
    capturing_server, last_change, replica_desktop, server_archive, turn, wait_for_change,
};
use super::*;
use crate::archive::Archive;
use crate::remote::classify::{CommandClass, command_class, command_name};
use crate::remote::replica::ReplicaKeys;

/// Records that the server's worker confirmed the archive's privacy state,
/// as it does once it may show what the archive holds.
pub(super) fn confirm_privacy(archive: &Archive) {
    archive.begin_batch().unwrap();
    archive
        .set_meta("chat_privacy_ready_v1", "complete")
        .unwrap();
    archive.end_batch().unwrap();
}

/// Waits until the desktop's link has applied the server's latest change:
/// an event emitted now reaches the window only after it.
fn caught_up(server: &Server, backend: &Backend, root: &Path, keys: &ReplicaKeys) {
    wait_for_change(root, keys, last_change(server));
    server.emit("1", typing(CHAT));
    event(backend, is_typing);
}

/// Whether an event answers a query.
type Answers = fn(&Event) -> bool;

/// The queries a window sends, each with whether an event answers it.
fn queries() -> Vec<(Command, Answers)> {
    vec![
        (
            Command::LoadChat {
                chat: CHAT.into(),
                before: None,
            },
            |event| matches!(event, Event::Messages { chat, older: false, .. } if chat == CHAT),
        ),
        (
            Command::LoadPins(CHAT.into()),
            |event| matches!(event, Event::Pins { chat, .. } if chat == CHAT),
        ),
        (
            Command::LoadUntil {
                chat: CHAT.into(),
                id: "M3".into(),
                before: (1_030, "M30".into()),
            },
            |event| matches!(event, Event::Messages { messages, older: true, .. } if !messages.is_empty()),
        ),
        (
            Command::LoadChatMedia {
                chat: CHAT.into(),
                around: None,
            },
            |event| matches!(event, Event::ChatMedia { .. }),
        ),
        (
            Command::ListChatShared {
                chat: CHAT.into(),
                request: 3,
            },
            |event| matches!(event, Event::ChatShared { .. }),
        ),
        (
            Command::SearchMessages {
                query: "message".into(),
            },
            |event| matches!(event, Event::SearchHits { .. }),
        ),
        (
            Command::SearchChatMessages {
                chat: CHAT.into(),
                query: "message".into(),
                from: None,
                until: None,
            },
            |event| matches!(event, Event::ChatHits { .. }),
        ),
        (Command::LoadStarred, |event| {
            matches!(event, Event::StarredList(_))
        }),
        (Command::LoadCallLog, |event| {
            matches!(event, Event::CallLog(_))
        }),
        (Command::LoadStatuses, |event| {
            matches!(event, Event::Statuses(_))
        }),
    ]
}

/// The queries among the commands the server's worker got, by name.
fn queries_served(server: &Server) -> Vec<&'static str> {
    server
        .commands("1")
        .iter()
        .filter(|command| command_class(command) == CommandClass::Query)
        .map(command_name)
        .collect()
}

#[test]
fn a_ready_replica_answers_every_query_and_none_reaches_the_server() {
    let server = capturing_server();
    let archive = server_archive(&server);
    turn(&archive, 0, 60, 100);
    confirm_privacy(&archive);
    let root = scratch();
    let keys = ReplicaKeys::memory();
    let (_link, backend) = replica_desktop(&server, root.path(), &keys);
    caught_up(&server, &backend, root.path(), &keys);
    let _ = server.commands("1");

    for (command, answers) in queries() {
        let name = command_name(&command);
        backend.send(command);
        let deadline = Instant::now() + PATIENCE;
        loop {
            if backend.poll().iter().any(answers) {
                break;
            }
            assert!(Instant::now() < deadline, "{name} is answered");
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    // A chat's newest page tells the server it was opened, for the group
    // details and presence only it can ask WhatsApp for.
    server.command(
        "1",
        |command| matches!(command, Command::ChatOpened(chat) if chat == CHAT),
    );
    std::thread::sleep(QUIET);
    assert_eq!(queries_served(&server), Vec::<&str>::new());
}

#[test]
fn queries_go_to_the_server_until_it_confirmed_the_archives_privacy() {
    let server = capturing_server();
    let archive = server_archive(&server);
    turn(&archive, 0, 10, 100);
    let root = scratch();
    let keys = ReplicaKeys::memory();
    let (_link, backend) = replica_desktop(&server, root.path(), &keys);
    caught_up(&server, &backend, root.path(), &keys);
    let _ = server.commands("1");

    backend.send(Command::LoadStarred);
    server.command("1", |command| matches!(command, Command::LoadStarred));

    // Once confirmed, the replica answers.
    confirm_privacy(&archive);
    caught_up(&server, &backend, root.path(), &keys);
    backend.send(Command::LoadStarred);
    event(&backend, |event| matches!(event, Event::StarredList(_)));
    std::thread::sleep(QUIET);
    assert_eq!(queries_served(&server), Vec::<&str>::new());
}

#[test]
fn older_history_pages_from_the_replica_before_the_server_asks_the_phone() {
    let server = capturing_server();
    let archive = server_archive(&server);
    turn(&archive, 0, 2 * crate::model::PAGE + 5, 100);
    confirm_privacy(&archive);
    let root = scratch();
    let keys = ReplicaKeys::memory();
    let (_link, backend) = replica_desktop(&server, root.path(), &keys);
    caught_up(&server, &backend, root.path(), &keys);
    let _ = server.commands("1");

    // The window pages back through the replica until its first message.
    let mut before = None;
    let mut pages = 0;
    loop {
        backend.send(Command::LoadChat {
            chat: CHAT.into(),
            before: before.clone(),
        });
        let Event::Messages {
            messages, complete, ..
        } = event(&backend, |event| matches!(event, Event::Messages { .. }))
        else {
            unreachable!();
        };
        pages += 1;
        if complete {
            break;
        }
        let first = messages.first().unwrap();
        before = Some((first.timestamp, first.id.clone()));
    }
    assert_eq!(pages, 3);
    // Then the phone is asked, by the server.
    backend.send(Command::FetchOlder {
        chat: CHAT.into(),
        explicit: true,
    });
    server.command(
        "1",
        |command| matches!(command, Command::FetchOlder { chat, explicit: true } if chat == CHAT),
    );
    // What the phone sends lands in the replica, and the window reads it
    // from there.
    archive.begin_batch().unwrap();
    for n in 0..5 {
        let row = crate::archive::tests::message(CHAT, &format!("OLD{n}"), 500 + n, false);
        archive.insert_message(&row, None).unwrap();
    }
    archive.end_batch().unwrap();
    caught_up(&server, &backend, root.path(), &keys);
    let first = archive.messages(CHAT, None, 1_000).unwrap()[5].clone();
    backend.send(Command::LoadChat {
        chat: CHAT.into(),
        before: Some((first.timestamp, first.id)),
    });
    let Event::Messages { messages, .. } =
        event(&backend, |event| matches!(event, Event::Messages { .. }))
    else {
        unreachable!();
    };
    assert_eq!(messages.len(), 5);
    std::thread::sleep(QUIET);
    assert_eq!(queries_served(&server), Vec::<&str>::new());
}

/// An install replaces the replica's file: queries sent before, while and
/// after it happens are all answered, from the replica, and the install
/// finishes.
#[cfg(unix)]
#[test]
fn queries_during_an_install_wait_for_it_and_are_answered() {
    use super::replica::{ARCHIVE_KEY, applied, file_id, replica_path};
    let server = capturing_server();
    let archive = server_archive(&server);
    turn(&archive, 0, 400, 2_000);
    confirm_privacy(&archive);
    let root = scratch();
    let keys = ReplicaKeys::memory();
    let path = replica_path(root.path());
    let (_link, backend) = replica_desktop(&server, root.path(), &keys);
    caught_up(&server, &backend, root.path(), &keys);
    let made = file_id(&path);
    let _ = server.commands("1");

    // The server's worker starts again on a newer schema: the desktop takes
    // a new snapshot while its window keeps asking.
    drop(archive);
    let archive_path = server_dirs(&server, "1").archive_db();
    let archive = Archive::open_encrypted_for_test(&archive_path, &ARCHIVE_KEY).unwrap();
    archive
        .connection_for_test()
        .execute_batch("ALTER TABLE contacts ADD COLUMN fixture TEXT")
        .unwrap();
    assert!(archive.capture_if_enabled(&archive_path));
    turn(&archive, 400, 5, 100);
    let mut asked = 0;
    let mut answered = 0;
    let deadline = Instant::now() + PATIENCE;
    while file_id(&path) == made || applied(root.path(), &keys) < last_change(&server) {
        assert!(Instant::now() < deadline, "the install finishes");
        backend.send(Command::LoadChat {
            chat: CHAT.into(),
            before: Some((2_000, "M999".into())),
        });
        asked += 1;
        answered += backend
            .poll()
            .iter()
            .filter(|event| matches!(event, Event::Messages { .. }))
            .count();
        std::thread::sleep(Duration::from_millis(2));
    }
    wait_until("every query is answered", || {
        answered += backend
            .poll()
            .iter()
            .filter(|event| matches!(event, Event::Messages { .. }))
            .count();
        answered == asked
    });
    assert!(asked > 0);
    std::thread::sleep(QUIET);
    assert_eq!(queries_served(&server), Vec::<&str>::new());
}
