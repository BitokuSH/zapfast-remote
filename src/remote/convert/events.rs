//! `Event` to [`Broadcast`] or [`ReplyBody`] on the server, and back on the
//! client.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::rows::{self, Fill, Strip};
use super::{
    Class, ClientFiles, ConvertError, Converted, Outbound, ServerFiles, Wiring, message_blob,
};
use crate::backend::{Event, LinkStatus, Unsent};
use crate::calls::CallUpdate;
use crate::group_admin::{Failure as GroupFailure, InviteLink};
use crate::model::{StickerPack, UploadGate};
use crate::remote::classify::{EventClass, event_class, event_name};
use crate::remote::wire::{
    BlobKind, BlobRef, Broadcast, CallName, CallState, LinkState, ReplyBody, Secret,
    Unsent as WireUnsent, ViewedPack,
};

/// What an event the worker emitted becomes on the wire, on the server.
/// Paths nested in its rows are cleared and published; paths it carries
/// itself become blobs, or fail if the server cannot name them. An upload's
/// gate is listed in the wiring for the link to cancel.
pub fn outbound(
    mut event: Event,
    files: &mut ServerFiles<'_>,
) -> Result<Converted<Outbound>, ConvertError> {
    let name = event_name(&event);
    let class = event_class(&event);
    if class == EventClass::Local {
        return Err(ConvertError::WrongClass {
            name,
            class: Class::Event(class),
        });
    }
    rows::visit(&mut event, &mut Strip { files: &mut *files });
    let mut wiring = Vec::new();
    let value = to_wire(event, files, &mut wiring)?;
    let built = match value {
        Outbound::Broadcast(_) => EventClass::Broadcast,
        Outbound::Reply(_) => EventClass::Reply,
    };
    if built != class {
        return Err(ConvertError::Misclassified { name });
    }
    Ok(Converted { value, wiring })
}

/// The event a notice becomes on the client, its paths filled from the cache.
pub fn event_from_broadcast(
    body: Broadcast,
    files: &mut ClientFiles<'_>,
) -> Result<Converted<Event>, ConvertError> {
    let event = from_broadcast(body, files)?;
    finish(event, files, EventClass::Broadcast, Vec::new())
}

/// The event a reply becomes on the client, its paths filled from the cache.
/// An upload's fresh gate is listed in the wiring: once the person cancels
/// it, the link sends a `Cancel` of the request that sent the file.
pub fn event_from_reply(
    body: ReplyBody,
    files: &mut ClientFiles<'_>,
) -> Result<Converted<Event>, ConvertError> {
    let mut wiring = Vec::new();
    let event = from_reply(body, files, &mut wiring)?;
    finish(event, files, EventClass::Reply, wiring)
}

fn finish(
    mut event: Event,
    files: &ClientFiles<'_>,
    expected: EventClass,
    mut wiring: Vec<Wiring>,
) -> Result<Converted<Event>, ConvertError> {
    if event_class(&event) != expected {
        return Err(ConvertError::Misclassified {
            name: event_name(&event),
        });
    }
    rows::visit(
        &mut event,
        &mut Fill {
            files,
            wiring: &mut wiring,
        },
    );
    Ok(Converted {
        value: event,
        wiring,
    })
}

/// Publishes a file the event names under a blob derived from the event.
fn publish(
    files: &mut ServerFiles<'_>,
    blob: BlobRef,
    path: &Path,
    name: &'static str,
) -> Result<BlobRef, ConvertError> {
    if files.blobs.publish(&blob, path) {
        Ok(blob)
    } else {
        Err(ConvertError::Unmapped { name })
    }
}

/// Names a file the event cannot derive a blob for.
fn named(
    files: &mut ServerFiles<'_>,
    path: &Path,
    name: &'static str,
) -> Result<BlobRef, ConvertError> {
    files
        .blobs
        .name(path)
        .ok_or(ConvertError::Unmapped { name })
}

fn call_state(update: CallUpdate) -> CallState {
    CallState {
        call: CallName::Server(update.generation),
        chat: update.chat,
        direction: update.direction,
        video: update.video,
        phase: update.phase,
        active_for_ms: update
            .started
            .map(|started| u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX)),
        muted: update.muted,
        camera_on: update.camera_on,
        remote_video: update.remote_video,
        video_requested: update.video_requested,
        outcome: update.outcome,
        peer_audio: update.peer_audio,
        group: update.group,
    }
}

/// The client's call update. Its devices, lost devices and silenced speaker
/// are the client's own and start empty here, for the client to merge.
fn call_update(state: CallState) -> CallUpdate {
    CallUpdate {
        generation: state.call.number(),
        chat: state.chat,
        direction: state.direction,
        video: state.video,
        phase: state.phase,
        started: state.active_for_ms.map(|ms| {
            Instant::now()
                .checked_sub(Duration::from_millis(ms))
                .unwrap_or_else(Instant::now)
        }),
        muted: state.muted,
        camera_on: state.camera_on,
        speaker_muted: false,
        remote_video: state.remote_video,
        video_requested: state.video_requested,
        outcome: state.outcome,
        peer_audio: state.peer_audio,
        lost_devices: Vec::new(),
        microphone: None,
        speaker: None,
        camera: None,
        group: state.group,
    }
}

fn link_state(status: LinkStatus) -> LinkState {
    match status {
        LinkStatus::Starting => LinkState::Starting,
        LinkStatus::Unlinked {
            qr,
            pair_code,
            pairing_phone,
        } => LinkState::Unlinked {
            qr: qr.map(Secret::from),
            pair_code: pair_code.map(Secret::from),
            pairing_phone: pairing_phone.map(Secret::from),
        },
        LinkStatus::Connecting => LinkState::Connecting,
        LinkStatus::Connected => LinkState::Connected,
        LinkStatus::Disconnected { reason } => LinkState::Disconnected { reason },
        LinkStatus::LoggedOut => LinkState::LoggedOut,
        LinkStatus::Failed(reason) => LinkState::Failed { reason },
    }
}

fn link_status(state: LinkState) -> LinkStatus {
    let open = |secret: Secret| secret.expose().to_owned();
    match state {
        LinkState::Starting => LinkStatus::Starting,
        LinkState::Unlinked {
            qr,
            pair_code,
            pairing_phone,
        } => LinkStatus::Unlinked {
            qr: qr.map(open),
            pair_code: pair_code.map(open),
            pairing_phone: pairing_phone.map(open),
        },
        LinkState::Connecting => LinkStatus::Connecting,
        LinkState::Connected => LinkStatus::Connected,
        LinkState::Disconnected { reason } => LinkStatus::Disconnected { reason },
        LinkState::LoggedOut => LinkStatus::LoggedOut,
        LinkState::Failed { reason } => LinkStatus::Failed(reason),
    }
}

fn to_wire(
    event: Event,
    files: &mut ServerFiles<'_>,
    wiring: &mut Vec<Wiring>,
) -> Result<Outbound, ConvertError> {
    use Outbound::{Broadcast as B, Reply as R};
    let account = files.account.clone();
    Ok(match event {
        Event::Link(status) => B(Broadcast::Link(link_state(status))),
        Event::Me {
            id,
            lid,
            name,
            about,
        } => B(Broadcast::Me {
            id,
            lid,
            name,
            about,
        }),
        Event::Chats(chats) => B(Broadcast::Chats(chats)),
        Event::ChatUpdated(chat) => B(Broadcast::ChatUpdated(chat)),
        Event::ChatRemoved { chat } => B(Broadcast::ChatRemoved { chat }),
        Event::ChatCleared { chat, through } => B(Broadcast::ChatCleared { chat, through }),
        Event::Messages {
            chat,
            messages,
            older,
            complete,
        } => B(Broadcast::Messages {
            chat,
            messages,
            older,
            complete,
        }),
        Event::MessageUpdated(message) => B(Broadcast::MessageUpdated(message)),
        Event::MessageDeleted { chat, id } => B(Broadcast::MessageDeleted { chat, id }),
        Event::Incoming {
            chat,
            message,
            notify,
        } => B(Broadcast::Incoming {
            chat,
            message,
            notify,
        }),
        Event::Typing {
            chat,
            sender,
            activity,
        } => B(Broadcast::Typing {
            chat,
            sender,
            activity,
        }),
        Event::Presence {
            id,
            online,
            last_seen,
        } => B(Broadcast::Presence {
            id,
            online,
            last_seen,
        }),
        Event::Contacts(contacts) => B(Broadcast::Contacts(contacts)),
        Event::Avatar { id, full, path } => {
            let blob = match path {
                Some(path) => {
                    let blob = BlobRef {
                        account,
                        chat: None,
                        id: id.clone(),
                        kind: BlobKind::Avatar { full },
                    };
                    Some(publish(files, blob, &path, "Avatar")?)
                }
                None => None,
            };
            B(Broadcast::Avatar { id, full, blob })
        }
        Event::Media {
            card,
            chat,
            message,
            result,
        } => {
            let result = match result {
                Ok(path) => {
                    let kind =
                        card.map_or(BlobKind::Attachment, |card| BlobKind::CardImage { card });
                    Ok(publish(
                        files,
                        message_blob(&account, &chat, &message, kind),
                        &path,
                        "Media",
                    )?)
                }
                Err(error) => Err(error),
            };
            B(Broadcast::Media {
                card,
                chat,
                message,
                result,
            })
        }
        Event::Motion {
            chat,
            message,
            result,
        } => {
            let result = match result {
                Ok(path) => Ok(publish(
                    files,
                    message_blob(&account, &chat, &message, BlobKind::MotionClip),
                    &path,
                    "Motion",
                )?),
                Err(error) => Err(error),
            };
            B(Broadcast::Motion {
                chat,
                message,
                result,
            })
        }
        Event::DownloadProgress {
            chat,
            message,
            percent,
        } => B(Broadcast::DownloadProgress {
            chat,
            message,
            percent,
        }),
        Event::Labels(labels) => B(Broadcast::Labels(labels)),
        Event::Communities(communities) => B(Broadcast::Communities(communities)),
        Event::Drafts(drafts) => B(Broadcast::Drafts(drafts)),
        Event::StarChanged {
            chat,
            message,
            starred,
            local,
        } => B(Broadcast::StarChanged {
            chat,
            message,
            starred,
            local,
        }),
        Event::StarredList(rows) => B(Broadcast::StarredList(rows)),
        Event::Pins { chat, items } => B(Broadcast::Pins { chat, items }),
        Event::PinChanged {
            chat,
            message,
            pinned,
        } => B(Broadcast::PinChanged {
            chat,
            message,
            pinned,
        }),
        Event::ChatSharedChanged(chat) => B(Broadcast::ChatSharedChanged(chat)),
        // `packs` stays out: sticker packs are kept on each computer.
        Event::Stickers {
            favorites,
            packs: _,
            recent,
            received,
            emojis,
        } => {
            let mut name_all = |paths: Vec<PathBuf>| {
                paths
                    .iter()
                    .map(|path| named(files, path, "Stickers"))
                    .collect::<Result<Vec<_>, _>>()
            };
            let favorites = name_all(favorites)?;
            let recent = name_all(recent)?;
            let received = name_all(received)?;
            let mut emojis = emojis
                .into_iter()
                .map(|(path, emojis)| Ok((named(files, &path, "Stickers")?, emojis)))
                .collect::<Result<Vec<_>, ConvertError>>()?;
            // A map has no order; the wire's list gets a stable one.
            emojis.sort_by(|a, b| a.0.id.cmp(&b.0.id));
            B(Broadcast::Stickers {
                favorites,
                recent,
                received,
                emojis,
            })
        }
        Event::Blocklist { state, error } => B(Broadcast::Blocklist { state, error }),
        Event::BlocklistMapped {
            from,
            to,
            chats,
            state,
        } => B(Broadcast::BlocklistMapped {
            from,
            to,
            chats,
            state,
        }),
        Event::LinkPreviewsDisabled(disabled) => B(Broadcast::LinkPreviewsDisabled(disabled)),
        Event::Syncing(syncing) => B(Broadcast::Syncing(syncing)),
        Event::SyncProgress(percent) => B(Broadcast::SyncProgress(percent)),
        Event::OlderFetched { chat, more, silent } => {
            B(Broadcast::OlderFetched { chat, more, silent })
        }
        Event::ReceiptsPrivacy { disabled } => B(Broadcast::ReceiptsPrivacy { disabled }),
        Event::AccountPrivacy { values, failed } => B(Broadcast::AccountPrivacy { values, failed }),
        Event::PinLimit(limit) => B(Broadcast::PinLimit(limit)),
        Event::Call(update) => B(Broadcast::Call(Box::new(call_state(*update)))),
        Event::PhoneOnlyCall(update) => B(Broadcast::PhoneOnlyCall(Box::new(call_state(*update)))),
        Event::CallLog(messages) => B(Broadcast::CallLog(messages)),
        Event::Statuses(statuses) => B(Broadcast::Statuses(statuses)),
        Event::GroupSaving { chat, saving } => B(Broadcast::GroupSaving { chat, saving }),
        Event::TimerSaving { chat, saving } => B(Broadcast::TimerSaving { chat, saving }),
        Event::AccountRemoved => B(Broadcast::AccountRemoved),
        Event::ArchiveFailed { archived, failure } => {
            B(Broadcast::ArchiveFailed { archived, failure })
        }

        Event::Stars { chat, ids } => R(ReplyBody::Stars { chat, ids }),
        Event::ChatHits {
            chat,
            query,
            from,
            until,
            messages,
            truncated,
        } => R(ReplyBody::ChatHits {
            chat,
            query,
            from,
            until,
            messages,
            truncated,
        }),
        Event::SearchHits { query, messages } => R(ReplyBody::SearchHits { query, messages }),
        Event::ChatShared { request, result } => R(ReplyBody::ChatShared { request, result }),
        Event::ChatMedia {
            chat,
            around,
            items,
        } => R(ReplyBody::ChatMedia {
            chat,
            around,
            items,
        }),
        Event::HistoryUnavailable { chat, error } => {
            R(ReplyBody::HistoryUnavailable { chat, error })
        }
        Event::ForwardLimit {
            from_chat,
            messages,
            limit,
        } => R(ReplyBody::ForwardLimit {
            from_chat,
            messages,
            limit,
        }),
        Event::Receipts(receipts) => R(ReplyBody::Receipts(receipts)),
        Event::StateReplay(events) => {
            let mut bodies = Vec::with_capacity(events.len());
            for event in events {
                let name = event_name(&event);
                if event_class(&event) != EventClass::Broadcast {
                    log::debug!("{name} is not part of an account's state");
                    continue;
                }
                match to_wire(event, files, &mut Vec::new()) {
                    Ok(Outbound::Broadcast(body)) => bodies.push(body),
                    Ok(Outbound::Reply(_)) => {
                        log::debug!("{name} left out of a state replay: misclassified");
                    }
                    Err(error) => log::debug!("left out of a state replay: {error}"),
                }
            }
            R(ReplyBody::StateReplay(bodies))
        }
        Event::InteractiveReplyState {
            chat,
            message,
            pending,
        } => R(ReplyBody::InteractiveReplyState {
            chat,
            message,
            pending,
        }),
        Event::PollCreated { chat, error } => R(ReplyBody::PollCreated { chat, error }),
        Event::PollVoted {
            chat,
            message,
            error,
        } => R(ReplyBody::PollVoted {
            chat,
            message,
            error,
        }),
        Event::CommunitiesRefreshFailed(error) => R(ReplyBody::CommunitiesRefreshFailed(error)),
        Event::SubgroupJoined {
            community,
            subgroup,
            error,
        } => R(ReplyBody::SubgroupJoined {
            community,
            subgroup,
            error,
        }),
        Event::StickerPackPreview(result) => R(ReplyBody::StickerPackPreview(match result {
            Ok((pack, publisher)) => Ok(ViewedPack {
                name: pack.name,
                stickers: pack
                    .stickers
                    .iter()
                    .map(|path| named(files, path, "StickerPackPreview"))
                    .collect::<Result<_, _>>()?,
                publisher,
            }),
            Err(error) => Err(error),
        })),
        Event::UploadProgress {
            id,
            gate,
            chat,
            name,
            percent,
            seconds_left,
        } => {
            wiring.push(Wiring::UploadGate { upload: id, gate });
            R(ReplyBody::UploadProgress {
                id,
                chat,
                name,
                percent,
                seconds_left,
            })
        }
        Event::UploadEnded { id } => R(ReplyBody::UploadEnded { id }),
        Event::AccountPrivacySaved { kind } => R(ReplyBody::AccountPrivacySaved { kind }),
        Event::AccountPrivacyFailed { kind } => R(ReplyBody::AccountPrivacyFailed { kind }),
        Event::InvitePreview { code, result } => R(ReplyBody::InvitePreview {
            code: Secret::from(code),
            result,
        }),
        Event::InviteJoined { code, result } => R(ReplyBody::InviteJoined {
            code: Secret::from(code),
            result,
        }),
        Event::GroupInviteLink {
            chat,
            reset,
            result,
        } => R(ReplyBody::GroupInviteLink {
            chat,
            reset,
            result: result.map(|link| Secret::new(link.as_str())),
        }),
        Event::GroupMembersAdded { chat, result } => {
            R(ReplyBody::GroupMembersAdded { chat, result })
        }
        Event::GroupPermissionSaved {
            chat,
            permission,
            result,
        } => R(ReplyBody::GroupPermissionSaved {
            chat,
            permission,
            result,
        }),
        Event::GroupMemberChanged {
            chat,
            member,
            change,
            result,
        } => R(ReplyBody::GroupMemberChanged {
            chat,
            member,
            change,
            result,
        }),
        Event::GroupCreated { request, result } => R(ReplyBody::GroupCreated { request, result }),
        Event::ContactFailed { request, error } => R(ReplyBody::ContactFailed { request, error }),
        Event::ContactReady { request, id, name } => {
            R(ReplyBody::ContactReady { request, id, name })
        }
        Event::StatusPosted { attempt } => R(ReplyBody::StatusPosted { attempt }),
        Event::StatusFailed { attempt, error } => R(ReplyBody::StatusFailed { attempt, error }),
        Event::SendRefused {
            chat,
            quoting,
            unsent,
            reason,
        } => R(ReplyBody::SendRefused {
            chat,
            quoting,
            unsent: wire_unsent(unsent, files)?,
            reason,
        }),
        Event::Info(text) => R(ReplyBody::Info(text)),
        Event::Error(text) => R(ReplyBody::Error(text)),

        // `classify` placed everything else Local, which the caller refused
        // before this; a variant classified otherwise and missing above
        // lands here too, and is reported as such.
        other => {
            return Err(ConvertError::WrongClass {
                name: event_name(&other),
                class: Class::Event(event_class(&other)),
            });
        }
    })
}

fn wire_unsent(unsent: Unsent, files: &ServerFiles<'_>) -> Result<WireUnsent, ConvertError> {
    Ok(match unsent {
        Unsent::Text(text) => WireUnsent::Text(text),
        Unsent::Location {
            latitude,
            longitude,
        } => WireUnsent::Location {
            latitude,
            longitude,
        },
        Unsent::Voice(samples) => WireUnsent::Voice(samples),
        Unsent::Files {
            paths,
            documents,
            view_once,
            caption,
        } => WireUnsent::Files {
            uploads: paths
                .iter()
                .map(|path| {
                    files.uploads.upload_of(path).ok_or(ConvertError::Unmapped {
                        name: "SendRefused",
                    })
                })
                .collect::<Result<_, _>>()?,
            documents,
            view_once,
            caption,
        },
        Unsent::Image {
            width,
            height,
            rgba,
            view_once,
            caption,
        } => WireUnsent::Image {
            width,
            height,
            rgba,
            view_once,
            caption,
        },
        Unsent::Sticker => WireUnsent::Sticker,
        Unsent::Gif => WireUnsent::Gif,
    })
}

/// The client's copies of the blobs an event needs, noting each one missing.
struct Copies<'f, 'a> {
    files: &'f ClientFiles<'a>,
    missing: Vec<BlobRef>,
}

impl Copies<'_, '_> {
    fn get(&mut self, blob: &BlobRef) -> PathBuf {
        self.files.cache.cached(blob).unwrap_or_else(|| {
            self.missing.push(blob.clone());
            PathBuf::new()
        })
    }

    fn done<T>(self, name: &'static str, value: T) -> Result<T, ConvertError> {
        if self.missing.is_empty() {
            Ok(value)
        } else {
            Err(ConvertError::NotCached {
                name,
                blobs: self.missing,
            })
        }
    }
}

fn from_broadcast(body: Broadcast, files: &ClientFiles<'_>) -> Result<Event, ConvertError> {
    let mut copies = Copies {
        files,
        missing: Vec::new(),
    };
    Ok(match body {
        Broadcast::Link(state) => Event::Link(link_status(state)),
        Broadcast::Me {
            id,
            lid,
            name,
            about,
        } => Event::Me {
            id,
            lid,
            name,
            about,
        },
        Broadcast::Chats(chats) => Event::Chats(chats),
        Broadcast::ChatUpdated(chat) => Event::ChatUpdated(chat),
        Broadcast::ChatRemoved { chat } => Event::ChatRemoved { chat },
        Broadcast::ChatCleared { chat, through } => Event::ChatCleared { chat, through },
        Broadcast::Messages {
            chat,
            messages,
            older,
            complete,
        } => Event::Messages {
            chat,
            messages,
            older,
            complete,
        },
        Broadcast::MessageUpdated(message) => Event::MessageUpdated(message),
        Broadcast::MessageDeleted { chat, id } => Event::MessageDeleted { chat, id },
        Broadcast::Incoming {
            chat,
            message,
            notify,
        } => Event::Incoming {
            chat,
            message,
            notify,
        },
        Broadcast::Typing {
            chat,
            sender,
            activity,
        } => Event::Typing {
            chat,
            sender,
            activity,
        },
        Broadcast::Presence {
            id,
            online,
            last_seen,
        } => Event::Presence {
            id,
            online,
            last_seen,
        },
        Broadcast::Contacts(contacts) => Event::Contacts(contacts),
        Broadcast::Avatar { id, full, blob } => {
            let path = blob.as_ref().map(|blob| copies.get(blob));
            copies.done("Avatar", Event::Avatar { id, full, path })?
        }
        Broadcast::Media {
            card,
            chat,
            message,
            result,
        } => {
            let result = result.map(|blob| copies.get(&blob));
            copies.done(
                "Media",
                Event::Media {
                    card,
                    chat,
                    message,
                    result,
                },
            )?
        }
        Broadcast::Motion {
            chat,
            message,
            result,
        } => {
            let result = result.map(|blob| copies.get(&blob));
            copies.done(
                "Motion",
                Event::Motion {
                    chat,
                    message,
                    result,
                },
            )?
        }
        Broadcast::DownloadProgress {
            chat,
            message,
            percent,
        } => Event::DownloadProgress {
            chat,
            message,
            percent,
        },
        Broadcast::Labels(labels) => Event::Labels(labels),
        Broadcast::Communities(communities) => Event::Communities(communities),
        Broadcast::Drafts(drafts) => Event::Drafts(drafts),
        Broadcast::StarChanged {
            chat,
            message,
            starred,
            local,
        } => Event::StarChanged {
            chat,
            message,
            starred,
            local,
        },
        Broadcast::StarredList(rows) => Event::StarredList(rows),
        Broadcast::Pins { chat, items } => Event::Pins { chat, items },
        Broadcast::PinChanged {
            chat,
            message,
            pinned,
        } => Event::PinChanged {
            chat,
            message,
            pinned,
        },
        Broadcast::ChatSharedChanged(chat) => Event::ChatSharedChanged(chat),
        Broadcast::Stickers {
            favorites,
            recent,
            received,
            emojis,
        } => {
            let favorites = favorites.iter().map(|blob| copies.get(blob)).collect();
            let recent = recent.iter().map(|blob| copies.get(blob)).collect();
            let received = received.iter().map(|blob| copies.get(blob)).collect();
            let emojis: HashMap<_, _> = emojis
                .into_iter()
                .map(|(blob, emojis)| (copies.get(&blob), emojis))
                .collect();
            copies.done(
                "Stickers",
                Event::Stickers {
                    favorites,
                    // The client adds its own packs.
                    packs: Vec::new(),
                    recent,
                    received,
                    emojis,
                },
            )?
        }
        Broadcast::Blocklist { state, error } => Event::Blocklist { state, error },
        Broadcast::BlocklistMapped {
            from,
            to,
            chats,
            state,
        } => Event::BlocklistMapped {
            from,
            to,
            chats,
            state,
        },
        Broadcast::LinkPreviewsDisabled(disabled) => Event::LinkPreviewsDisabled(disabled),
        Broadcast::Syncing(syncing) => Event::Syncing(syncing),
        Broadcast::SyncProgress(percent) => Event::SyncProgress(percent),
        Broadcast::OlderFetched { chat, more, silent } => {
            Event::OlderFetched { chat, more, silent }
        }
        Broadcast::ReceiptsPrivacy { disabled } => Event::ReceiptsPrivacy { disabled },
        Broadcast::AccountPrivacy { values, failed } => Event::AccountPrivacy { values, failed },
        Broadcast::PinLimit(limit) => Event::PinLimit(limit),
        Broadcast::Call(state) => Event::Call(Box::new(call_update(*state))),
        Broadcast::PhoneOnlyCall(state) => Event::PhoneOnlyCall(Box::new(call_update(*state))),
        Broadcast::CallLog(messages) => Event::CallLog(messages),
        Broadcast::Statuses(statuses) => Event::Statuses(statuses),
        Broadcast::GroupSaving { chat, saving } => Event::GroupSaving { chat, saving },
        Broadcast::TimerSaving { chat, saving } => Event::TimerSaving { chat, saving },
        Broadcast::AccountRemoved => Event::AccountRemoved,
        Broadcast::ArchiveFailed { archived, failure } => {
            Event::ArchiveFailed { archived, failure }
        }
    })
}

fn from_reply(
    body: ReplyBody,
    files: &ClientFiles<'_>,
    wiring: &mut Vec<Wiring>,
) -> Result<Event, ConvertError> {
    let mut copies = Copies {
        files,
        missing: Vec::new(),
    };
    Ok(match body {
        ReplyBody::Accounts { .. } => return Err(ConvertError::ServerWide { name: "Accounts" }),
        ReplyBody::AccountAdded { .. } => {
            return Err(ConvertError::ServerWide {
                name: "AccountAdded",
            });
        }
        ReplyBody::Cancelled => return Err(ConvertError::ServerWide { name: "Cancelled" }),
        ReplyBody::Rejoined => return Err(ConvertError::ServerWide { name: "Rejoined" }),
        ReplyBody::Failed(_) => return Err(ConvertError::ServerWide { name: "Failed" }),
        ReplyBody::UploadReady { .. } => {
            return Err(ConvertError::ServerWide {
                name: "UploadReady",
            });
        }
        ReplyBody::Uploaded { .. } => return Err(ConvertError::ServerWide { name: "Uploaded" }),
        ReplyBody::Changes(_) => return Err(ConvertError::ServerWide { name: "Changes" }),
        ReplyBody::SnapshotReady(_) => {
            return Err(ConvertError::ServerWide {
                name: "SnapshotReady",
            });
        }

        ReplyBody::Stars { chat, ids } => Event::Stars { chat, ids },
        ReplyBody::ChatHits {
            chat,
            query,
            from,
            until,
            messages,
            truncated,
        } => Event::ChatHits {
            chat,
            query,
            from,
            until,
            messages,
            truncated,
        },
        ReplyBody::SearchHits { query, messages } => Event::SearchHits { query, messages },
        ReplyBody::ChatShared { request, result } => Event::ChatShared { request, result },
        ReplyBody::ChatMedia {
            chat,
            around,
            items,
        } => Event::ChatMedia {
            chat,
            around,
            items,
        },
        ReplyBody::HistoryUnavailable { chat, error } => Event::HistoryUnavailable { chat, error },
        ReplyBody::ForwardLimit {
            from_chat,
            messages,
            limit,
        } => Event::ForwardLimit {
            from_chat,
            messages,
            limit,
        },
        ReplyBody::Receipts(receipts) => Event::Receipts(receipts),
        ReplyBody::StateReplay(bodies) => Event::StateReplay(
            bodies
                .into_iter()
                .filter_map(|body| match from_broadcast(body.clone(), files) {
                    Ok(event) => Some(event),
                    // Delivered on its own once its files are here.
                    Err(ConvertError::NotCached { blobs, .. }) => {
                        wiring.push(Wiring::Waiting {
                            body: Box::new(body),
                            blobs,
                        });
                        None
                    }
                    Err(error) => {
                        log::debug!("left out of a state replay: {error}");
                        None
                    }
                })
                .collect(),
        ),
        ReplyBody::InteractiveReplyState {
            chat,
            message,
            pending,
        } => Event::InteractiveReplyState {
            chat,
            message,
            pending,
        },
        ReplyBody::PollCreated { chat, error } => Event::PollCreated { chat, error },
        ReplyBody::PollVoted {
            chat,
            message,
            error,
        } => Event::PollVoted {
            chat,
            message,
            error,
        },
        ReplyBody::CommunitiesRefreshFailed(error) => Event::CommunitiesRefreshFailed(error),
        ReplyBody::SubgroupJoined {
            community,
            subgroup,
            error,
        } => Event::SubgroupJoined {
            community,
            subgroup,
            error,
        },
        ReplyBody::StickerPackPreview(result) => {
            let result = result.map(|pack| {
                let stickers: Vec<PathBuf> =
                    pack.stickers.iter().map(|blob| copies.get(blob)).collect();
                // The folder the copies share, which adding the pack reads.
                let dir = stickers
                    .first()
                    .and_then(|path| path.parent())
                    .filter(|dir| stickers.iter().all(|path| path.parent() == Some(*dir)))
                    .map(Path::to_path_buf)
                    .unwrap_or_default();
                (
                    StickerPack {
                        name: pack.name,
                        dir,
                        stickers,
                        local: false,
                    },
                    pack.publisher,
                )
            });
            copies.done("StickerPackPreview", Event::StickerPackPreview(result))?
        }
        ReplyBody::UploadProgress {
            id,
            chat,
            name,
            percent,
            seconds_left,
        } => {
            let gate = UploadGate::default();
            wiring.push(Wiring::UploadGate {
                upload: id,
                gate: gate.clone(),
            });
            Event::UploadProgress {
                id,
                gate,
                chat,
                name,
                percent,
                seconds_left,
            }
        }
        ReplyBody::UploadEnded { id } => Event::UploadEnded { id },
        ReplyBody::AccountPrivacySaved { kind } => Event::AccountPrivacySaved { kind },
        ReplyBody::AccountPrivacyFailed { kind } => Event::AccountPrivacyFailed { kind },
        ReplyBody::InvitePreview { code, result } => Event::InvitePreview {
            code: code.expose().to_owned(),
            result,
        },
        ReplyBody::InviteJoined { code, result } => Event::InviteJoined {
            code: code.expose().to_owned(),
            result,
        },
        ReplyBody::GroupInviteLink {
            chat,
            reset,
            result,
        } => Event::GroupInviteLink {
            chat,
            reset,
            // Checked again: a link that is not WhatsApp's own reads as a
            // failure, as the worker reports one it cannot take.
            result: result.and_then(|link| {
                InviteLink::new(link.expose().to_owned()).ok_or(GroupFailure::Failed)
            }),
        },
        ReplyBody::GroupMembersAdded { chat, result } => Event::GroupMembersAdded { chat, result },
        ReplyBody::GroupPermissionSaved {
            chat,
            permission,
            result,
        } => Event::GroupPermissionSaved {
            chat,
            permission,
            result,
        },
        ReplyBody::GroupMemberChanged {
            chat,
            member,
            change,
            result,
        } => Event::GroupMemberChanged {
            chat,
            member,
            change,
            result,
        },
        ReplyBody::GroupCreated { request, result } => Event::GroupCreated { request, result },
        ReplyBody::ContactFailed { request, error } => Event::ContactFailed { request, error },
        ReplyBody::ContactReady { request, id, name } => Event::ContactReady { request, id, name },
        ReplyBody::StatusPosted { attempt } => Event::StatusPosted { attempt },
        ReplyBody::StatusFailed { attempt, error } => Event::StatusFailed { attempt, error },
        ReplyBody::SendRefused {
            chat,
            quoting,
            unsent,
            reason,
        } => Event::SendRefused {
            chat,
            quoting,
            unsent: client_unsent(unsent, files)?,
            reason,
        },
        ReplyBody::Info(text) => Event::Info(text),
        ReplyBody::Error(text) => Event::Error(text),
    })
}

fn client_unsent(unsent: WireUnsent, files: &ClientFiles<'_>) -> Result<Unsent, ConvertError> {
    Ok(match unsent {
        WireUnsent::Text(text) => Unsent::Text(text),
        WireUnsent::Location {
            latitude,
            longitude,
        } => Unsent::Location {
            latitude,
            longitude,
        },
        WireUnsent::Voice(samples) => Unsent::Voice(samples),
        WireUnsent::Files {
            uploads,
            documents,
            view_once,
            caption,
        } => Unsent::Files {
            paths: uploads
                .into_iter()
                .map(|upload| {
                    files
                        .uploads
                        .path_of(upload)
                        .ok_or(ConvertError::UnknownUpload {
                            name: "SendRefused",
                        })
                })
                .collect::<Result<_, _>>()?,
            documents,
            view_once,
            caption,
        },
        WireUnsent::Image {
            width,
            height,
            rgba,
            view_once,
            caption,
        } => {
            // The window makes a texture of it, which must be the size it says.
            let size = u64::from(width) * u64::from(height);
            if size.checked_mul(4) != Some(rgba.len() as u64) {
                return Err(ConvertError::Refused {
                    name: "SendRefused",
                });
            }
            Unsent::Image {
                width,
                height,
                rgba,
                view_once,
                caption,
            }
        }
        WireUnsent::Sticker => Unsent::Sticker,
        WireUnsent::Gif => Unsent::Gif,
    })
}
