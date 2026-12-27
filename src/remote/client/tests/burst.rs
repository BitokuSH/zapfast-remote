//! What an account's first history sync puts on every desktop's connection
//! at once: thousands of small events in one turn of the worker, and the
//! whole chat list again and again, which with large groups is megabytes.
//! A desktop that reads is never dropped for it (step 7.2).

use super::*;
use crate::model::{Chat, Contact};

/// A contact as the history's push names bring them, one event each.
fn contact(number: usize) -> Event {
    Event::Contacts(vec![Contact {
        id: format!("{number:012}@s.whatsapp.net"),
        full_name: None,
        first_name: None,
        push_name: Some(format!("Fixture {number}")),
        saved: false,
    }])
}

/// A list of `groups` groups of `members` people each.
fn groups(groups: usize, members: usize) -> Vec<Chat> {
    let people: Vec<String> = (0..members)
        .map(|n| format!("{n:015}@s.whatsapp.net"))
        .collect();
    (0..groups)
        .map(|n| {
            let mut chat = Chat::new(format!("{n:018}@g.us"), format!("Fixture {n}"));
            chat.participants.clone_from(&people);
            chat
        })
        .collect()
}

/// The two desktops of the server the trouble was seen on.
fn two(server: &Server, folders: &tempfile::TempDir) -> [(RemoteLink, Backend); 2] {
    let root = |name: &str| folders.path().join(name);
    let mut other = server.config();
    other.credentials.device_id = DeviceId(OTHER.into());
    let one = desktop(server, &root("one"));
    let two = desktop_with(other, &root("two"));
    server.attached("1");
    [one, two]
}

fn handshakes(server: &Server) -> usize {
    server.devices.handshakes.load(Ordering::SeqCst)
}

/// Queues `events` as one turn of the worker does, before the hub looks.
fn at_once(server: &Server, events: impl Iterator<Item = Event>) {
    {
        let workers = server.fake.workers.lock().unwrap();
        for event in events {
            workers["1"].events.send(event).unwrap();
        }
    }
    server.hub.wake();
}

/// Ten seconds after a phone scanned the QR code, both desktops of a real
/// server were "too slow" in the same second: more events than the queue
/// had places came out of one turn, before any connection's task had run.
#[test]
fn a_burst_like_a_first_sync_reaches_every_healthy_desktop() {
    const CONTACTS: usize = 6_000;
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let desktops = two(&server, &folders);
    let before = handshakes(&server);
    for turn in 0..3 {
        at_once(
            &server,
            (0..CONTACTS)
                .map(contact)
                .chain([Event::SyncProgress(turn)]),
        );
    }
    for (link, backend) in &desktops {
        let mut heard = 0;
        let mut last = None;
        wait_until("everything arrives", || {
            for event in backend.poll() {
                match event {
                    Event::Contacts(_) => heard += 1,
                    Event::SyncProgress(turn) => last = Some(turn),
                    _ => {}
                }
            }
            last == Some(2) || !link.state().is_connected()
        });
        assert_eq!(heard, 3 * CONTACTS, "each once, and none lost");
    }
    assert_eq!(handshakes(&server), before, "nobody had to come back");
}

/// A dropped connection would lose the file being sent.
#[test]
fn a_file_being_sent_outlasts_a_burst() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    let before = handshakes(&server);
    let files = scratch();
    let file = files.path().join("fixture.bin");
    let bytes = fixture(&file, 12 * 1024 * 1024);
    backend.send(send_files(CHAT, vec![file]));
    for _ in 0..10 {
        at_once(&server, (0..2_000).map(contact));
        std::thread::sleep(Duration::from_millis(5));
    }
    // Says how far it came if it does not arrive.
    let began = Instant::now();
    let (mut progress, mut refused) = (None, false);
    let paths = loop {
        for event in backend.poll() {
            match event {
                Event::UploadProgress { percent, .. } => {
                    progress = Some((percent, began.elapsed()))
                }
                Event::SendRefused { .. } => refused = true,
                _ => {}
            }
        }
        let sent = server.commands("1").into_iter().find_map(|command| {
            if let Command::SendFiles { paths, .. } = command {
                Some(paths)
            } else {
                None
            }
        });
        if let Some(paths) = sent {
            break paths;
        }
        assert!(
            began.elapsed() < PATIENCE && !refused,
            "after {:?}: refused={refused} progress={progress:?} handshakes={} (before {before})",
            began.elapsed(),
            handshakes(&server)
        );
        std::thread::sleep(Duration::from_millis(5));
    };
    assert_eq!(std::fs::read(&paths[0]).unwrap(), bytes);
    assert_eq!(handshakes(&server), before);
}

/// 80 groups of 700 people are a list of nearly two megabytes, more than
/// any frame could be: the connection ended, and again after each
/// reconnect, since the account's state has the list in it.
#[test]
fn a_chat_list_of_megabytes_reaches_the_desktops() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let desktops = two(&server, &folders);
    let before = handshakes(&server);
    at_once(&server, [Event::Chats(groups(80, 700))].into_iter());
    for (_, backend) in &desktops {
        let list = event(backend, |event| matches!(event, Event::Chats(_)));
        assert!(
            matches!(list, Event::Chats(chats) if chats.len() == 80 && chats[79].participants.len() == 700)
        );
    }
    assert_eq!(handshakes(&server), before, "nobody had to come back");
}
