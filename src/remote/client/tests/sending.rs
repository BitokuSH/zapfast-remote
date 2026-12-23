//! Sending what is far larger than a frame: a pasted picture, a recording,
//! a picked photo. The connection stays, and the server's worker gets each
//! send once, whole (step 7.2).

use super::*;
use crate::backend::{Refusal, Unsent};
use crate::model::ReplyTarget;
use crate::remote::client::made::FOLDER;

fn handshakes(server: &Server) -> usize {
    server.devices.handshakes.load(Ordering::SeqCst)
}

/// Pixels that compress badly, as a photo's do.
fn pixels(width: u32, height: u32) -> Vec<u8> {
    let mut rng = crate::remote::fuzz::Rng::new(u64::from(width) << 20 | u64::from(height));
    (0..width as usize * height as usize)
        .flat_map(|_| {
            let [a, b, c, ..] = rng.next().to_le_bytes();
            [a, b, c, 255]
        })
        .collect()
}

fn quote() -> ReplyTarget {
    ReplyTarget {
        id: "quoted-fixture".into(),
        chat: None,
    }
}

fn paste(width: u32, height: u32, caption: &str) -> Command {
    Command::SendImage {
        chat: CHAT.into(),
        width,
        height,
        rgba: pixels(width, height),
        view_once: true,
        caption: Some(caption.into()),
        mentions: vec!["mentioned-fixture".into()],
        quoting: Some(quote()),
    }
}

fn is_send(command: &Command) -> bool {
    matches!(
        command,
        Command::SendFiles { .. }
            | Command::SendImage { .. }
            | Command::SendVoice { .. }
            | Command::SendText { .. }
    )
}

/// The files made on the desktop to be sent that are still there.
fn left(root: &Path) -> usize {
    let folder = account("1", root).dirs.media_cache_dir().join(FOLDER);
    std::fs::read_dir(folder).map_or(0, Iterator::count)
}

#[track_caller]
fn refused(backend: &Backend) -> (Unsent, Refusal, Option<ReplyTarget>) {
    match event(backend, |event| matches!(event, Event::SendRefused { .. })) {
        Event::SendRefused {
            unsent,
            reason,
            quoting,
            ..
        } => (unsent, reason, quoting),
        _ => unreachable!(),
    }
}

#[test]
fn a_pasted_picture_arrives_whole_and_the_connection_stays() {
    let server = Server::start(&["1"]);
    let folders = scratch();
    let (_link, backend) = desktop(&server, folders.path());
    let before = handshakes(&server);
    let sizes = [(1920, 1080), (3840, 2160), (40, 30)];
    for (width, height) in sizes {
        backend.send(paste(width, height, &format!("fixture {width}")));
    }
    // In the order they were pasted, though the last is made first.
    for (width, height) in sizes {
        let Command::SendFiles {
            chat,
            paths,
            documents: false,
            view_once: true,
            caption,
            mentions,
            quoting,
        } = server.command("1", is_send)
        else {
            panic!("a photo to send");
        };
        assert_eq!(chat, CHAT);
        assert_eq!(caption, Some(format!("fixture {width}")));
        assert_eq!(mentions, ["mentioned-fixture"]);
        assert_eq!(quoting, Some(quote()));
        assert_eq!(paths.len(), 1);
        assert!(crate::util::is_view_once_photo_file(&paths[0]));
        // The very bytes the worker would have made of the pixels.
        let mut expected = Vec::new();
        let picture = image::RgbaImage::from_raw(width, height, pixels(width, height)).unwrap();
        image::codecs::jpeg::JpegEncoder::new_with_quality(&mut expected, 88)
            .encode_image(&image::DynamicImage::ImageRgba8(picture).to_rgb8())
            .unwrap();
        assert!(std::fs::read(&paths[0]).unwrap() == expected);
    }
    std::thread::sleep(QUIET);
    assert!(!server.commands("1").iter().any(is_send), "each once");
    assert_eq!(handshakes(&server), before, "the connection stayed");
}

#[test]
fn a_minutes_recording_arrives_whole_and_the_connection_stays() {
    let server = Server::start(&["1"]);
    let folders = scratch();
    let (_link, backend) = desktop(&server, folders.path());
    let before = handshakes(&server);
    let recorded = |seconds: usize| -> Vec<f32> {
        (0..seconds * 48_000)
            .map(|n| (n as f32 * 0.03).sin() * 0.8)
            .collect()
    };
    for seconds in [60, 1] {
        backend.send(Command::SendVoice {
            chat: CHAT.into(),
            samples: recorded(seconds),
            quoting: Some(quote()),
        });
        let Command::SendVoice {
            chat,
            samples,
            quoting,
        } = server.command("1", is_send)
        else {
            panic!("a recording to send");
        };
        assert_eq!((&*chat, quoting.clone()), (CHAT, Some(quote())));
        let expected = recorded(seconds);
        assert_eq!(samples.len(), expected.len());
        assert!(
            samples
                .iter()
                .zip(&expected)
                .all(|(a, b)| (a - b).abs() < 1.0 / 32_000.0)
        );
        // The worker refuses it: the recording comes back, not its name.
        server.emit(
            "1",
            Event::SendRefused {
                chat,
                quoting,
                unsent: Unsent::Voice(samples.clone()),
                reason: Refusal::Offline,
            },
        );
        let (unsent, reason, _) = refused(&backend);
        assert_eq!(reason, Refusal::Offline);
        assert!(matches!(unsent, Unsent::Voice(back) if back == samples));
    }
    std::thread::sleep(QUIET);
    assert!(!server.commands("1").iter().any(is_send), "each once");
    assert_eq!(handshakes(&server), before, "the connection stayed");
    assert_eq!(left(folders.path()), 0);
}

#[test]
fn a_picked_photo_of_megabytes_arrives() {
    let server = Server::start(&["1"]);
    let folders = scratch();
    let (_link, backend) = desktop(&server, folders.path());
    let before = handshakes(&server);
    let photo = folders.path().join("photo.jpg");
    let bytes = fixture(&photo, 9 * 1024 * 1024 + 7);
    backend.send(Command::SendFiles {
        chat: CHAT.into(),
        paths: vec![photo.clone()],
        documents: false,
        view_once: false,
        caption: None,
        mentions: Vec::new(),
        quoting: None,
    });
    let Command::SendFiles { paths, .. } = server.command("1", is_send) else {
        panic!("a photo to send");
    };
    assert_eq!(paths[0].file_name(), photo.file_name());
    assert!(std::fs::read(&paths[0]).unwrap() == bytes);
    assert_eq!(handshakes(&server), before);
}

/// The worker refuses a pasted picture: its photo is in the composer again,
/// and may be sent from there.
#[test]
fn a_refused_picture_comes_back_to_the_composer() {
    let server = Server::start(&["1"]);
    let folders = scratch();
    let (_link, backend) = desktop(&server, folders.path());
    backend.send(paste(64, 48, "fixture"));
    let Command::SendFiles { paths, .. } = server.command("1", is_send) else {
        panic!("a photo to send");
    };
    let sent = std::fs::read(&paths[0]).unwrap();
    server.emit(
        "1",
        Event::SendRefused {
            chat: CHAT.into(),
            quoting: Some(quote()),
            unsent: Unsent::Files {
                paths,
                documents: false,
                view_once: true,
                caption: Some("fixture".into()),
            },
            reason: Refusal::Blocked,
        },
    );
    let (unsent, reason, quoting) = refused(&backend);
    assert_eq!((reason, quoting), (Refusal::Blocked, Some(quote())));
    let Unsent::Files {
        paths,
        view_once: true,
        caption: Some(_),
        ..
    } = unsent
    else {
        panic!("a photo");
    };
    assert_eq!(std::fs::read(&paths[0]).unwrap(), sent);
}

/// Whatever is lost with the connection comes back, a picture that is just
/// being made and a text that went a moment too late alike.
#[test]
fn what_a_lost_connection_cuts_short_comes_back() {
    let server = Server::start(&["1"]);
    let folders = scratch();
    let (link, backend) = desktop(&server, folders.path());
    server.listening.stop();
    backend.send(paste(1920, 1080, "fixture"));
    server.drop_connections();
    let (unsent, ..) = refused(&backend);
    match unsent {
        Unsent::Image {
            width: 1920, rgba, ..
        } => assert_eq!(rgba, pixels(1920, 1080)),
        Unsent::Files { paths, .. } => assert!(paths[0].exists()),
        other => panic!("the picture, not {other:?}"),
    }
    wait_until("the link notices", || !link.state().is_connected());
    backend.send(Command::SendText {
        chat: CHAT.into(),
        text: "fixture text".into(),
        quoting: None,
        mentions: Vec::new(),
        preview: None,
    });
    let (unsent, ..) = refused(&backend);
    assert_eq!(unsent, Unsent::Text("fixture text".into()));
}

/// What no frame holds is refused, and the connection is none the worse.
#[test]
fn a_request_too_long_for_a_frame_is_a_refused_send() {
    let server = Server::start(&["1"]);
    let folders = scratch();
    let (link, backend) = desktop(&server, folders.path());
    let before = handshakes(&server);
    let text = "x".repeat(2 * 1024 * 1024);
    backend.send(Command::SendText {
        chat: CHAT.into(),
        text: text.clone(),
        quoting: Some(quote()),
        mentions: Vec::new(),
        preview: None,
    });
    let (unsent, reason, quoting) = refused(&backend);
    assert!(unsent == Unsent::Text(text));
    assert_eq!(
        (reason, quoting),
        (Refusal::TooLargeForServer, Some(quote()))
    );
    for command in [
        Command::SetProfilePicture(vec![1; 2 * 1024 * 1024]),
        Command::SetGroupPicture {
            chat: CHAT.into(),
            jpeg: Some(vec![1; 2 * 1024 * 1024]),
        },
        Command::Forward {
            from_chat: CHAT.into(),
            messages: vec!["m".repeat(1024); 2048],
            to_chats: vec![CHAT.into()],
        },
    ] {
        backend.send(command);
        event(&backend, |event| matches!(event, Event::Error(_)));
    }
    // Pixels that are no picture are none in the composer either.
    let Command::SendImage { chat, .. } = paste(8, 8, "") else {
        unreachable!()
    };
    backend.send(Command::SendImage {
        chat,
        width: 8,
        height: 8,
        rgba: vec![0; 5],
        view_once: false,
        caption: None,
        mentions: Vec::new(),
        quoting: None,
    });
    event(&backend, |event| matches!(event, Event::Error(_)));

    let (answers, answered) = std::sync::mpsc::channel();
    link.request(
        None,
        Action::SetProfilePicture(vec![1; 2 * 1024 * 1024]),
        move |answer| answers.send(answer).unwrap(),
    );
    assert!(matches!(
        answered.recv_timeout(PATIENCE).unwrap(),
        Err(RequestError::Failed(RequestFailure::TooLarge))
    ));
    server.emit("1", typing(CHAT));
    event(&backend, is_typing);
    assert_eq!(handshakes(&server), before, "the connection stayed");
}
