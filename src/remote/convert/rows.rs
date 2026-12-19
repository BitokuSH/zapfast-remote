//! Paths nested in model rows: cleared and published on the server, filled
//! from the cache on the client, under a blob derived from the row itself so
//! both sides name the same file the same way.

use std::path::PathBuf;

use super::{ClientFiles, ServerFiles, message_blob};
use crate::backend::Event;
use crate::model::{Chat, ChatId, Content, InteractiveCard, MediaItem, Message, StatusUpdate};
use crate::remote::wire::{BlobKind, BlobRef, RemoteAccountId};
use crate::settings::NotificationSound;

/// Something done to every model row an event carries.
pub(crate) trait RowVisitor {
    fn message(&mut self, message: &mut Message);
    fn chat(&mut self, chat: &mut Chat);
    fn status(&mut self, status: &mut StatusUpdate);
    fn media_item(&mut self, chat: &ChatId, item: &mut MediaItem);
}

/// Visits every row of `event` that can hold a path. Events whose fields
/// hold paths directly (`Avatar`, `Media`, `Stickers`, ...) are converted
/// field by field instead; the rest carry no row.
pub(crate) fn visit(event: &mut Event, visitor: &mut dyn RowVisitor) {
    match event {
        Event::Chats(chats) | Event::BlocklistMapped { chats, .. } => {
            chats.iter_mut().for_each(|chat| visitor.chat(chat));
        }
        Event::ChatUpdated(chat) => visitor.chat(chat),
        Event::Messages { messages, .. }
        | Event::CallLog(messages)
        | Event::ChatHits { messages, .. }
        | Event::SearchHits { messages, .. } => {
            messages
                .iter_mut()
                .for_each(|message| visitor.message(message));
        }
        Event::MessageUpdated(message) | Event::Incoming { message, .. } => {
            visitor.message(message);
        }
        Event::StarredList(rows) => {
            rows.iter_mut()
                .for_each(|row| visitor.message(&mut row.message));
        }
        Event::Statuses(statuses) => {
            statuses
                .iter_mut()
                .for_each(|status| visitor.status(status));
        }
        Event::ChatShared {
            result: Ok(media), ..
        } => {
            media
                .media
                .iter_mut()
                .chain(media.docs.iter_mut())
                .for_each(|message| visitor.message(message));
        }
        Event::ChatMedia { chat, items, .. } => {
            items
                .iter_mut()
                .for_each(|item| visitor.media_item(chat, item));
        }
        Event::StateReplay(events) => {
            events.iter_mut().for_each(|event| visit(event, visitor));
        }
        _ => {}
    }
}

/// Every downloaded file a message's content may name, with the kind of blob
/// that names it. `None` is a file no blob names (a card nested deeper than
/// a carousel), which the server clears and the client leaves empty.
pub(crate) fn content_files(
    content: &mut Content,
) -> Vec<(Option<BlobKind>, &mut Option<PathBuf>)> {
    let mut files = Vec::new();
    match content {
        Content::Image { media, motion, .. } => {
            files.push((Some(BlobKind::Attachment), &mut media.path));
            if let Some(motion) = motion {
                files.push((Some(BlobKind::MotionClip), &mut motion.path));
            }
        }
        Content::Sticker { media, audio, .. } => {
            files.push((Some(BlobKind::Attachment), &mut media.path));
            if let Some(audio) = audio {
                files.push((Some(BlobKind::MotionClip), &mut audio.path));
            }
        }
        Content::Video { media, .. }
        | Content::Audio { media, .. }
        | Content::Document { media, .. } => {
            files.push((Some(BlobKind::Attachment), &mut media.path));
        }
        Content::Interactive {
            card: Some(card), ..
        } => {
            // The header image downloads as the message's own attachment,
            // each carousel card's by its index (`Command::Download`'s card).
            if let Some(image) = &mut card.image {
                files.push((Some(BlobKind::Attachment), &mut image.path));
            }
            for (index, item) in card.carousel.iter_mut().enumerate() {
                if let Some(image) = &mut item.image {
                    files.push((Some(BlobKind::CardImage { card: index }), &mut image.path));
                }
                nested_cards(&mut item.carousel, &mut files);
            }
        }
        _ => {}
    }
    files
}

fn nested_cards<'a>(
    cards: &'a mut [InteractiveCard],
    files: &mut Vec<(Option<BlobKind>, &'a mut Option<PathBuf>)>,
) {
    for card in cards {
        if let Some(image) = &mut card.image {
            files.push((None, &mut image.path));
        }
        nested_cards(&mut card.carousel, files);
    }
}

/// A status post's blob: its picture or video is the post's own.
fn status_blob(account: &RemoteAccountId, sender: &str, id: &str, kind: BlobKind) -> BlobRef {
    let kind = match kind {
        BlobKind::Attachment => BlobKind::StatusMedia,
        other => other,
    };
    message_blob(account, sender, id, kind)
}

/// A media item's blob, the same as its message's file.
fn item_blob(account: &RemoteAccountId, chat: &ChatId, item: &MediaItem) -> BlobRef {
    let kind = item
        .card
        .map_or(BlobKind::Attachment, |card| BlobKind::CardImage { card });
    message_blob(account, chat, &item.id, kind)
}

/// The server side: every nested path is taken out, and published under its
/// blob where one names it.
pub(crate) struct Strip<'f, 'a> {
    pub(crate) files: &'f mut ServerFiles<'a>,
}

impl Strip<'_, '_> {
    fn take(&mut self, path: &mut Option<PathBuf>, blob: Option<BlobRef>) {
        if let (Some(path), Some(blob)) = (path.take(), blob) {
            self.files.blobs.publish(&blob, &path);
        }
    }
}

impl RowVisitor for Strip<'_, '_> {
    fn message(&mut self, message: &mut Message) {
        let account = self.files.account.clone();
        let (chat, id) = (message.chat.clone(), message.id.clone());
        for (kind, path) in content_files(&mut message.content) {
            let blob = kind.map(|kind| message_blob(&account, &chat, &id, kind));
            self.take(path, blob);
        }
    }

    fn chat(&mut self, chat: &mut Chat) {
        // A custom sound is a file on the server; the client keeps its own
        // choice of sound for each chat (`SetChatSound` is Local).
        if matches!(chat.notification_sound, Some(NotificationSound::Custom(_))) {
            chat.notification_sound = None;
        }
    }

    fn status(&mut self, status: &mut StatusUpdate) {
        let account = self.files.account.clone();
        let (sender, id) = (status.sender.clone(), status.id.clone());
        for (kind, path) in content_files(&mut status.content) {
            let blob = kind.map(|kind| status_blob(&account, &sender, &id, kind));
            self.take(path, blob);
        }
    }

    fn media_item(&mut self, chat: &ChatId, item: &mut MediaItem) {
        let blob = item_blob(self.files.account, chat, item);
        self.take(&mut item.path, Some(blob));
    }
}

/// The client side: every nested path the server cleared is filled from the
/// cache when the blob is there, and stays empty otherwise.
pub(crate) struct Fill<'f, 'a> {
    pub(crate) files: &'f ClientFiles<'a>,
}

impl RowVisitor for Fill<'_, '_> {
    fn message(&mut self, message: &mut Message) {
        let (chat, id) = (message.chat.clone(), message.id.clone());
        for (kind, path) in content_files(&mut message.content) {
            *path = kind.and_then(|kind| {
                self.files
                    .cache
                    .cached(&message_blob(self.files.account, &chat, &id, kind))
            });
        }
    }

    fn chat(&mut self, _: &mut Chat) {
        // The client's own sound for the chat is merged by the client.
    }

    fn status(&mut self, status: &mut StatusUpdate) {
        let (sender, id) = (status.sender.clone(), status.id.clone());
        for (kind, path) in content_files(&mut status.content) {
            *path = kind.and_then(|kind| {
                self.files
                    .cache
                    .cached(&status_blob(self.files.account, &sender, &id, kind))
            });
        }
    }

    fn media_item(&mut self, chat: &ChatId, item: &mut MediaItem) {
        item.path = self
            .files
            .cache
            .cached(&item_blob(self.files.account, chat, item));
    }
}
