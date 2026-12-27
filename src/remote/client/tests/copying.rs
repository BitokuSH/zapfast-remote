//! Which of the server's files a desktop copies by itself: with **Download
//! files automatically** on what is not a document, with it off stickers
//! only, and never what another desktop's click brought to the server.

use super::*;
use crate::model::{Content, Media, MediaState};

const KINDS: [&str; 5] = ["photo", "video", "audio", "sticker", "document"];

fn row(kind: &str, path: &Path) -> crate::model::Message {
    let mut row = picture(kind, path, 1000);
    let Content::Image { media, .. } = row.content else {
        unreachable!()
    };
    row.content = of_kind(kind, media);
    row
}

fn of_kind(kind: &str, media: Media) -> Content {
    match kind {
        "photo" => Content::Image {
            caption: None,
            media,
            motion: None,
        },
        "video" => Content::Video {
            caption: None,
            media,
            seconds: None,
            gif: false,
            note: false,
        },
        "audio" => Content::Audio {
            media,
            seconds: None,
            voice_note: true,
            waveform: Vec::new(),
        },
        "sticker" => Content::Sticker {
            media,
            animated: false,
            audio: None,
        },
        "document" => Content::Document {
            media,
            file_name: "Fixture.apk".into(),
            caption: None,
            pages: None,
        },
        other => panic!("no {other}"),
    }
}

/// A page with one message of each kind, the server holding every file.
fn page(server: &Server) -> (Event, HashMap<&'static str, Vec<u8>>) {
    let cache = server_dirs(server, "1").media_cache_dir();
    let mut files = HashMap::new();
    let messages = KINDS
        .iter()
        .enumerate()
        .map(|(index, kind)| {
            let path = cache.join(format!("{kind}.bin"));
            files.insert(*kind, fixture(&path, 1000 + index));
            row(kind, &path)
        })
        .collect();
    let page = Event::Messages {
        chat: CHAT.into(),
        messages,
        older: false,
        complete: true,
    };
    (page, files)
}

/// The messages whose files `backend` gets by itself.
fn copied(backend: &Backend) -> Vec<String> {
    let deadline = Instant::now() + 3 * QUIET;
    let mut got = Vec::new();
    while Instant::now() < deadline {
        for event in backend.poll() {
            match event {
                Event::Media { message, .. } => got.push(message),
                Event::Messages { messages, .. } => assert!(messages.iter().all(|row| {
                    let media = row.content.media().unwrap();
                    media.path.is_none() && media.state == MediaState::Idle
                })),
                _ => {}
            }
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    got.sort();
    got
}

#[test]
fn documents_wait_for_a_click_and_the_rest_follows_the_setting() {
    for (automatic, expected) in [
        (true, &["audio", "photo", "sticker", "video"][..]),
        (false, &["sticker"][..]),
    ] {
        let server = Server::start(&["1"]);
        let folders = scratch();
        let (_link, backend) = desktop(&server, folders.path());
        backend.copy_by_itself(automatic);
        let (page, files) = page(&server);
        server.emit("1", page);
        assert_eq!(copied(&backend), expected, "automatic {automatic}");
        // A click brings the server's copy, and WhatsApp is not asked.
        backend.send(download("document", true));
        let got = event(&backend, is_media("document"));
        assert_eq!(std::fs::read(media_path(&got)).unwrap(), files["document"]);
        assert!(
            !server
                .commands("1")
                .iter()
                .any(|command| matches!(command, Command::Download { .. }))
        );
    }
}

/// Both desktops have the setting on. One asks for a file that the server has
/// to download; the other neither shows that nor copies the file, and gets
/// the server's copy once it is asked too.
#[test]
fn another_desktops_click_brings_the_file_to_the_server_only() {
    let server = Server::start(&["1"]);
    let folders = scratch();
    let (_one, asking) = desktop(&server, &folders.path().join("one"));
    let mut config = server.config();
    config.credentials.device_id = DeviceId(OTHER.into());
    let (_two, other) = desktop_with(config, &folders.path().join("two"));
    server.attached("1");
    for backend in [&asking, &other] {
        backend.copy_by_itself(true);
    }
    let path = server_dirs(&server, "1").media_cache_dir().join("m1.apk");
    let bytes = fixture(&path, 5000);

    asks_for(&server, &asking, "m1");
    server.emit(
        "1",
        Event::DownloadProgress {
            chat: CHAT.into(),
            message: "m1".into(),
            percent: 40,
        },
    );
    event(&asking, |event| {
        matches!(event, Event::DownloadProgress { percent: 40, .. })
    });
    server.emit("1", media_event("m1", &path));
    let got = event(&asking, is_media("m1"));
    assert_eq!(std::fs::read(media_path(&got)).unwrap(), bytes);
    server.emit("1", typing(CHAT));
    let heard = events_until(&other, is_typing);
    assert!(
        !heard
            .iter()
            .any(|event| matches!(event, Event::Media { .. } | Event::DownloadProgress { .. })),
        "{heard:?}"
    );
    assert!(!hears(&other, is_media("m1")));

    other.send(download("m1", true));
    let got = event(&other, is_media("m1"));
    assert_eq!(std::fs::read(media_path(&got)).unwrap(), bytes);
    assert!(
        !server
            .commands("1")
            .iter()
            .any(|command| matches!(command, Command::Download { .. }))
    );

    // A failure is only the one's who asked.
    asks_for(&server, &asking, "m2");
    server.emit(
        "1",
        Event::Media {
            card: None,
            chat: CHAT.into(),
            message: "m2".into(),
            result: Err("Fixture failure".into()),
        },
    );
    event(&asking, is_media("m2"));
    assert!(!hears(&other, is_media("m2")));
}

/// The desktop that sent a document sees it as the others do: to be
/// downloaded with a click.
#[test]
fn a_document_sent_from_here_is_not_copied_back() {
    let server = Server::start(&["1"]);
    let folders = scratch();
    let (_link, backend) = desktop(&server, folders.path());
    backend.copy_by_itself(true);
    let file = folders.path().join("Fixture.apk");
    fixture(&file, 3000);
    backend.send(send_files(CHAT, vec![file]));
    server.command("1", |command| matches!(command, Command::SendFiles { .. }));
    let kept = server_dirs(&server, "1").media_cache_dir().join("sent.apk");
    fixture(&kept, 3000);
    let mut sent = row("document", &kept);
    sent.from_me = true;
    server.emit("1", Event::MessageUpdated(Box::new(sent)));
    let shown = event(&backend, |event| matches!(event, Event::MessageUpdated(_)));
    let Event::MessageUpdated(shown) = shown else {
        unreachable!()
    };
    let media = shown.content.media().unwrap();
    assert!(media.path.is_none() && media.state == MediaState::Idle);
    assert!(!hears(&backend, is_media("document")));
}
