//! Paths nested in model rows: cleared and published on the server, filled
//! from the cache on the client, under a blob derived from the row itself so
//! both sides name the same file the same way.
//!
//! A path the server published crosses as an empty path, which says "the
//! server holds this file under the row's blob" without naming it; a path it
//! cannot name crosses as `None`. The client fills an empty path from its
//! cache, or leaves `None` and reports the blob ([`Wiring::RowBlob`]), so the
//! link fetches it and hands the window the path afterwards.

use std::path::PathBuf;

use super::{ClientFiles, Copying, ServerFiles, Wiring, message_blob};
use crate::backend::Event;
use crate::model::{
    ATTACHMENT_DOWNLOAD_LIMIT, Chat, ChatId, Content, InteractiveCard, MediaItem, Message,
    StatusUpdate,
};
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

/// The declared size of a message's own attachment, which decides whether
/// its copy is fetched without being asked (the 64 MiB automatic rule).
fn declared_size(content: &Content) -> Option<u64> {
    match content {
        Content::Image { media, .. }
        | Content::Sticker { media, .. }
        | Content::Video { media, .. }
        | Content::Audio { media, .. }
        | Content::Document { media, .. } => Some(media.size),
        _ => None,
    }
}

/// Whether a path in a row the server sent says the server holds the file.
fn held(path: &Option<PathBuf>) -> bool {
    path.as_ref()
        .is_some_and(|path| path.as_os_str().is_empty())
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
        if let (Some(taken), Some(blob)) = (path.take(), blob)
            && self.files.blobs.publish(&blob, &taken)
        {
            // Empty: the server holds it under the row's blob.
            *path = Some(PathBuf::new());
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
/// cache when the blob is there, and stays empty otherwise. A file the server
/// holds and the cache lacks is listed in `wiring` with when to fetch it:
/// a document only when asked, other files within the 64 MiB rule.
pub(crate) struct Fill<'f, 'a> {
    pub(crate) files: &'f ClientFiles<'a>,
    pub(crate) wiring: &'f mut Vec<Wiring>,
}

impl Fill<'_, '_> {
    fn fill(
        &mut self,
        path: &mut Option<PathBuf>,
        blob: Option<BlobRef>,
        size: Option<u64>,
        copying: Copying,
    ) {
        let on_server = held(path);
        *path = blob.as_ref().and_then(|blob| self.files.cache.cached(blob));
        if let (None, Some(blob), true) = (path.as_ref(), blob, on_server) {
            self.wiring.push(Wiring::RowBlob {
                copying: if size.is_none_or(|size| size <= ATTACHMENT_DOWNLOAD_LIMIT) {
                    copying
                } else {
                    Copying::Asked
                },
                blob,
            });
        }
    }
}

impl RowVisitor for Fill<'_, '_> {
    fn message(&mut self, message: &mut Message) {
        let account = self.files.account.clone();
        let (chat, id) = (message.chat.clone(), message.id.clone());
        let size = declared_size(&message.content);
        let (document, sticker) = (
            matches!(message.content, Content::Document { .. }),
            matches!(message.content, Content::Sticker { .. }),
        );
        for (kind, path) in content_files(&mut message.content) {
            let blob = kind.map(|kind| message_blob(&account, &chat, &id, kind));
            let own = matches!(kind, Some(BlobKind::Attachment));
            let copying = if document {
                Copying::Asked
            } else if sticker && own {
                Copying::Always
            } else {
                Copying::Automatic
            };
            self.fill(path, blob, own.then_some(size).flatten(), copying);
        }
    }

    fn chat(&mut self, chat: &mut Chat) {
        // Never a file the server names, which would be opened here: a path
        // to another machine's share would show it who is asking.
        if matches!(chat.notification_sound, Some(NotificationSound::Custom(_))) {
            chat.notification_sound = None;
        }
    }

    fn status(&mut self, status: &mut StatusUpdate) {
        let account = self.files.account.clone();
        let (sender, id) = (status.sender.clone(), status.id.clone());
        let size = declared_size(&status.content);
        for (kind, path) in content_files(&mut status.content) {
            let blob = kind.map(|kind| status_blob(&account, &sender, &id, kind));
            let size = matches!(kind, Some(BlobKind::Attachment))
                .then_some(size)
                .flatten();
            self.fill(path, blob, size, Copying::Always);
        }
    }

    fn media_item(&mut self, chat: &ChatId, item: &mut MediaItem) {
        let blob = item_blob(self.files.account, chat, item);
        // An album's items are fetched when the viewer asks for one, never
        // all at once.
        let on_server = held(&item.path);
        item.path = self.files.cache.cached(&blob);
        if item.path.is_none() && on_server {
            self.wiring.push(Wiring::RowBlob {
                blob,
                copying: Copying::Asked,
            });
        }
    }
}

/// The client side of an answer its replica gave (step 5.5): the replica's
/// rows name no files, so each file is this computer's copy of the row's
/// blob when the cache has one. A file the server is known to hold (`held`,
/// what earlier rows and downloads said) and the cache lacks is listed in
/// the wiring, to fetch as a server's reply would have it fetched.
#[cfg(feature = "remote")]
pub(crate) fn fill_local(
    event: &mut Event,
    files: &ClientFiles<'_>,
    held: &dyn Fn(&BlobRef) -> bool,
) -> Vec<Wiring> {
    visit(
        event,
        &mut Mark {
            account: files.account,
            held,
        },
    );
    let mut wiring = Vec::new();
    visit(
        event,
        &mut Fill {
            files,
            wiring: &mut wiring,
        },
    );
    wiring
}

/// Marks each file a row names as the server's when `held` knows it is,
/// and as no file otherwise, as a server's reply would carry it.
#[cfg(feature = "remote")]
struct Mark<'f> {
    account: &'f RemoteAccountId,
    held: &'f dyn Fn(&BlobRef) -> bool,
}

#[cfg(feature = "remote")]
impl Mark<'_> {
    fn mark(&self, path: &mut Option<PathBuf>, blob: Option<BlobRef>) {
        *path = blob
            .filter(|blob| (self.held)(blob))
            .map(|_| PathBuf::new());
    }
}

#[cfg(feature = "remote")]
impl RowVisitor for Mark<'_> {
    fn message(&mut self, message: &mut Message) {
        let (chat, id) = (message.chat.clone(), message.id.clone());
        for (kind, path) in content_files(&mut message.content) {
            let blob = kind.map(|kind| message_blob(self.account, &chat, &id, kind));
            self.mark(path, blob);
        }
    }

    fn chat(&mut self, _: &mut Chat) {}

    fn status(&mut self, status: &mut StatusUpdate) {
        let (sender, id) = (status.sender.clone(), status.id.clone());
        for (kind, path) in content_files(&mut status.content) {
            let blob = kind.map(|kind| status_blob(self.account, &sender, &id, kind));
            self.mark(path, blob);
        }
    }

    fn media_item(&mut self, chat: &ChatId, item: &mut MediaItem) {
        let blob = item_blob(self.account, chat, item);
        self.mark(&mut item.path, Some(blob));
    }
}
