//! A desktop whose server is out of reach (ADR-009, Phase 5 step 5.6): the
//! account opens from its replica, every chat opens and search finds its
//! rows (success criterion 3), what a person does is refused with one
//! message and never queued, a file this computer has plays and one it
//! lacks says the server is needed, and once the server is back the
//! account may send only after this computer caught up. Every chat,
//! message and key is a fixture.

use super::queries::confirm_privacy;
use super::replica::{
    applied, capturing_server, last_change, replica_desktop, server_archive, turn, wait_for_change,
};
use super::*;
use crate::archive::Archive;
use crate::remote::replica::ReplicaKeys;
use crate::remote::wire::{BlobKind, BlobRef};
use crate::util::{Words, words};

/// The fixture's chats, each with a word only its messages hold.
const CHATS: [(&str, &str); 4] = [
    ("100000000011@s.whatsapp.net", "aubergine"),
    ("100000000012@s.whatsapp.net", "bergamot"),
    ("100000000013@s.whatsapp.net", "cardamom"),
    ("120363000000014@g.us", "dragonfruit"),
];

/// Files the fixture's chats, ten messages each, in one turn.
fn file_chats(archive: &Archive) {
    archive.begin_batch().unwrap();
    for (index, (chat, word)) in CHATS.iter().enumerate() {
        archive
            .ensure_chat(chat, &format!("Fixture {word}"))
            .unwrap();
        for n in 0..10 {
            let id = format!("{word}-{n}");
            let mut row = crate::archive::tests::message(
                chat,
                &id,
                2_000 + (index * 100 + n) as i64,
                n % 3 == 0,
            );
            row.content = crate::model::Content::text(format!("fixture {word} number {n}"));
            archive.insert_message(&row, None).unwrap();
        }
    }
    archive.end_batch().unwrap();
}

/// A desktop of account 1 that kept a replica of `server`'s fixture and
/// caught up, then let go: its folders in the returned folder.
fn desktop_that_caught_up(server: &Server, keys: &ReplicaKeys) -> tempfile::TempDir {
    let root = scratch();
    let (link, backend) = replica_desktop(server, root.path(), keys);
    wait_for_change(root.path(), keys, last_change(server));
    server.command("1", |command| matches!(command, Command::ReplayState));
    server.emit("1", Event::StateReplay(Vec::new()));
    wait_until("the account may send", || !backend.read_only());
    drop(backend);
    drop(link);
    root
}

/// The same account on the same computer, its server gone.
fn offline_desktop(config: LinkConfig, root: &Path, keys: &ReplicaKeys) -> (RemoteLink, Backend) {
    let link = RemoteLink::connect(config);
    let mut remote = account("1", root);
    remote.replica = Some(keys.clone());
    let backend = Backend::remote(&link, remote, Waker::default());
    (link, backend)
}

/// Success criterion 3: with the network unplugged, a desktop restarted
/// opens and searches every chat, from its replica alone.
#[test]
fn with_the_server_unplugged_every_chat_opens_and_search_finds_its_rows() {
    let server = capturing_server();
    let archive = server_archive(&server);
    file_chats(&archive);
    confirm_privacy(&archive);
    let keys = ReplicaKeys::memory();
    let root = desktop_that_caught_up(&server, &keys);
    let config = server.config();
    drop(archive);
    drop(server);

    let (link, backend) = offline_desktop(config, root.path(), &keys);
    assert!(backend.read_only(), "read-only from the start");
    // The account opens from the replica: who we are does not matter here,
    // the chat list does.
    let opened = event(&backend, |event| matches!(event, Event::StateReplay(_)));
    let Event::StateReplay(state) = opened else {
        unreachable!();
    };
    let chats = state
        .iter()
        .find_map(|event| match event {
            Event::Chats(chats) => Some(chats.clone()),
            _ => None,
        })
        .expect("the chat list");
    for (chat, _) in CHATS {
        assert!(
            chats.iter().any(|known| known.id == chat),
            "a chat is listed"
        );
    }
    assert!(
        !state.iter().any(|event| matches!(event, Event::Link(_))),
        "the link to WhatsApp is the server's to say"
    );

    // Every chat opens, with its messages, newest page first.
    for (chat, word) in CHATS {
        backend.send(Command::LoadChat {
            chat: chat.into(),
            before: None,
        });
        let page = event(
            &backend,
            |event| matches!(event, Event::Messages { chat: on, older: false, .. } if on == chat),
        );
        let Event::Messages { messages, .. } = page else {
            unreachable!();
        };
        assert_eq!(messages.len(), 10, "every message of the chat");
        assert!(messages.iter().all(|message| message.id.starts_with(word)));
    }
    // Search finds each chat's rows, and only them.
    for (chat, word) in CHATS {
        backend.send(Command::SearchMessages { query: word.into() });
        let hits = event(
            &backend,
            |event| matches!(event, Event::SearchHits { query, .. } if query == word),
        );
        let Event::SearchHits { messages, .. } = hits else {
            unreachable!();
        };
        assert_eq!(messages.len(), 10, "every row with the word");
        assert!(messages.iter().all(|message| message.chat == chat));
    }
    backend.send(Command::SearchChatMessages {
        chat: CHATS[0].0.into(),
        query: "number 7".into(),
        from: None,
        until: None,
    });
    event(
        &backend,
        |event| matches!(event, Event::ChatHits { messages, .. } if messages.len() == 1),
    );
    // The other lists the window reads come from the replica too.
    backend.send(Command::LoadStarred);
    event(&backend, |event| matches!(event, Event::StarredList(_)));
    backend.send(Command::LoadCallLog);
    event(&backend, |event| matches!(event, Event::CallLog(_)));
    backend.send(Command::LoadStatuses);
    event(&backend, |event| matches!(event, Event::Statuses(_)));

    assert!(!link.state().is_connected());
    assert!(backend.read_only(), "still read-only");
}

/// What a person does while offline is refused with one message, never
/// queued; what the window asks for by itself says nothing; a file this
/// computer has plays, and one it lacks says the server is needed.
#[test]
fn offline_sends_are_refused_with_one_message_and_files_come_from_the_cache() {
    let server = capturing_server();
    let archive = server_archive(&server);
    file_chats(&archive);
    confirm_privacy(&archive);
    let keys = ReplicaKeys::memory();
    let root = desktop_that_caught_up(&server, &keys);
    let config = server.config();
    drop(archive);
    drop(server);

    // A picture this computer fetched while the server was there.
    let (chat, word) = CHATS[1];
    let cached = format!("{word}-1");
    let dirs = account("1", root.path()).dirs;
    let media = super::super::media::ClientMedia::new(RemoteAccountId("1".into()), &dirs);
    let blob = BlobRef {
        account: RemoteAccountId("1".into()),
        chat: Some(chat.into()),
        id: cached.clone(),
        kind: BlobKind::Attachment,
    };
    let slot = media.slot(&blob, 4, Some("jpg"), 1).unwrap();
    std::fs::write(&slot.staging, b"jpeg").unwrap();
    media.commit(&blob, &slot).unwrap();

    let (_link, backend) = offline_desktop(config, root.path(), &keys);
    event(&backend, |event| matches!(event, Event::StateReplay(_)));
    let refused = words(Locale::default(), Words::ServerReadOnly);
    for command in [
        Command::SendText {
            chat: chat.into(),
            text: "fixture never sent".into(),
            quoting: None,
            mentions: Vec::new(),
            preview: None,
        },
        Command::React {
            chat: chat.into(),
            message: format!("{word}-2"),
            emoji: "👍".into(),
        },
        Command::StartCall {
            chat: chat.into(),
            video: false,
            generation: 1,
            cancel: Arc::new(AtomicBool::new(false)),
        },
    ] {
        backend.send(command);
        let said = event(&backend, |event| matches!(event, Event::Error(_)));
        assert!(
            matches!(&said, Event::Error(text) if *text == refused),
            "{said:?}"
        );
    }
    backend.send(Command::MarkRead {
        chat: chat.into(),
        receipts: true,
    });
    backend.send(Command::Download {
        manual: false,
        card: None,
        chat: chat.into(),
        message: format!("{word}-3"),
    });
    assert!(
        !hears(&backend, |event| matches!(
            event,
            Event::Error(_) | Event::Media { .. }
        )),
        "the window's own requests say nothing"
    );

    backend.send(Command::Download {
        manual: true,
        card: None,
        chat: chat.into(),
        message: cached.clone(),
    });
    let here = event(&backend, |event| matches!(event, Event::Media { .. }));
    assert!(
        matches!(&here, Event::Media { message, result: Ok(path), .. }
            if *message == cached && *path == slot.target),
        "a copy here plays"
    );
    backend.send(Command::Download {
        manual: true,
        card: None,
        chat: chat.into(),
        message: format!("{word}-4"),
    });
    let needed = words(Locale::default(), Words::FileNeedsServer);
    let missing = event(&backend, |event| matches!(event, Event::Media { .. }));
    assert!(
        matches!(&missing, Event::Media { result: Err(text), .. } if *text == needed),
        "a copy this computer lacks needs the server"
    );
}

/// Back online, the account stays read-only until the replica has every
/// change the server made while it was away, and is never let go before.
#[test]
fn back_online_the_account_sends_only_once_it_caught_up() {
    let server = capturing_server();
    let archive = server_archive(&server);
    file_chats(&archive);
    confirm_privacy(&archive);
    let keys = ReplicaKeys::memory();
    let root = scratch();
    let mut config = server.config();
    // Away long enough for the server to move on meanwhile.
    config.timing.backoff_min = Duration::from_millis(800);
    config.timing.backoff_max = Duration::from_millis(800);
    let link = RemoteLink::connect(config);
    let mut remote = account("1", root.path());
    remote.replica = Some(keys.clone());
    let backend = Backend::remote(&link, remote, Waker::default());
    connected(&link);
    assert!(backend.read_only(), "read-only until caught up");
    wait_for_change(root.path(), &keys, last_change(&server));
    server.command("1", |command| matches!(command, Command::ReplayState));
    server.emit("1", Event::StateReplay(Vec::new()));
    wait_until("the account may send", || !backend.read_only());

    server.drop_connections();
    wait_until("the loss makes it read-only", || backend.read_only());
    turn(&archive, 100, 300, 2_000);
    let away = last_change(&server);
    server.command("1", |command| matches!(command, Command::ReplayState));
    server.emit("1", Event::StateReplay(Vec::new()));
    wait_until("it may send again", || !backend.read_only());
    assert!(
        applied(root.path(), &keys) >= away,
        "not before the replica had what changed while away"
    );
    let deadline = Instant::now() + QUIET;
    while Instant::now() < deadline {
        assert!(!backend.read_only(), "and it stays so");
        std::thread::sleep(Duration::from_millis(5));
    }
}
