//! What a server in the wrong hands says of this computer: nothing in it
//! makes the window open a file that is not one of its own copies, or stop.

use std::path::{Path, PathBuf};

use super::memory::{BlobTable, UploadTable};
use super::{ClientFiles, ConvertError, event_from_broadcast, event_from_reply};
use crate::backend::Event;
use crate::model::{Chat, Content, Media, MediaState, Motion};
use crate::remote::wire::{Broadcast, RemoteAccountId, ReplyBody, Unsent};
use crate::settings::NotificationSound;

fn with_files<T>(work: impl FnOnce(&mut ClientFiles<'_>) -> T) -> T {
    let account = RemoteAccountId("1".into());
    let cache = BlobTable::new(
        account.clone(),
        Path::new("/srv/fixture"),
        Path::new("/desk/fixture"),
    );
    let mut uploads = UploadTable::default();
    work(&mut ClientFiles {
        account: &account,
        cache: &cache,
        uploads: &mut uploads,
    })
}

#[test]
fn a_chats_sound_is_never_a_file_the_server_names() {
    let mut chat = Chat::new("fixture@s.whatsapp.net".into(), "Fixture".into());
    chat.notification_sound = Some(NotificationSound::Custom(PathBuf::from(
        r"\\192.0.2.1\share\ding.wav",
    )));
    let bodies = [
        Broadcast::ChatUpdated(Box::new(chat.clone())),
        Broadcast::Chats(vec![chat]),
    ];
    for body in bodies {
        let event = with_files(|files| event_from_broadcast(body, files)).unwrap();
        let chat = match event.value {
            Event::ChatUpdated(chat) => *chat,
            Event::Chats(mut chats) => chats.remove(0),
            _ => panic!("a chat"),
        };
        assert_eq!(chat.notification_sound, None);
    }
}

#[test]
fn a_messages_file_is_never_a_path_the_server_names() {
    let content = Content::Image {
        caption: None,
        media: Media {
            mime: "image/jpeg".into(),
            size: 1,
            width: None,
            height: None,
            album: None,
            path: Some("/etc/passwd".into()),
            state: MediaState::default(),
        },
        motion: Some(Motion {
            path: Some("/etc/passwd".into()),
            ..Motion::default()
        }),
    };
    let message = crate::model::Message {
        id: "A".into(),
        chat: "fixture@s.whatsapp.net".into(),
        sender: "fixture@s.whatsapp.net".into(),
        content,
        ..crate::remote::wire::tests::message()
    };
    let body = Broadcast::MessageUpdated(Box::new(message));
    let event = with_files(|files| event_from_broadcast(body, files)).unwrap();
    let Event::MessageUpdated(message) = event.value else {
        panic!("a message");
    };
    let Content::Image { media, motion, .. } = message.content else {
        panic!("a picture");
    };
    assert_eq!((media.path, motion.unwrap().path), (None, None));
}

#[test]
fn a_picture_handed_back_has_the_size_it_says() {
    let refused = |width, height, len| {
        let body = ReplyBody::SendRefused {
            chat: "fixture@s.whatsapp.net".into(),
            quoting: None,
            unsent: Unsent::Image {
                width,
                height,
                rgba: vec![0; len],
                view_once: false,
                caption: None,
            },
            reason: crate::backend::Refusal::Offline,
        };
        with_files(|files| event_from_reply(body, files)).map(|_| ())
    };
    assert_eq!(refused(2, 3, 24), Ok(()));
    for (width, height, len) in [(2, 3, 23), (0, 0, 4), (u32::MAX, u32::MAX, 4), (1, 1, 0)] {
        assert_eq!(
            refused(width, height, len),
            Err(ConvertError::Refused {
                name: "SendRefused"
            }),
            "{width}x{height} in {len} bytes"
        );
    }
}
