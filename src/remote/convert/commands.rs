//! `Command` to [`RequestBody`] on the client, and back on the server.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use super::{Class, ClientFiles, ConvertError, Converted, ServerFiles, Wiring};
use crate::backend::Command;
use crate::model::Gif;
use crate::remote::classify::{CommandClass, command_class, command_name};
use crate::remote::wire::{
    Action, BlobRequest, GifChoice, QueryBody, Request, RequestBody, Secret, StickerFile, UploadId,
};

/// The request a command the window sent becomes, on the client. A cancel
/// flag stays with the client, listed in the wiring: once it is set, the
/// link sends a `Cancel` of the request.
pub fn request_body(
    command: Command,
    files: &mut ClientFiles<'_>,
) -> Result<Converted<RequestBody>, ConvertError> {
    let name = command_name(&command);
    let class = command_class(&command);
    if matches!(class, CommandClass::Local | CommandClass::Internal) {
        return Err(ConvertError::WrongClass {
            name,
            class: Class::Command(class),
        });
    }
    let mut wiring = Vec::new();
    let body = to_wire(command, files, &mut wiring)?;
    let built = match body {
        RequestBody::Action(_) => CommandClass::Action,
        RequestBody::Query(_) => CommandClass::Query,
        RequestBody::Blob(_) | RequestBody::Replica(_) | RequestBody::Rejoin(_) => {
            return Err(ConvertError::Misclassified { name });
        }
    };
    if built != class {
        return Err(ConvertError::Misclassified { name });
    }
    Ok(Converted {
        value: body,
        wiring,
    })
}

/// The command a request becomes on the server. The fresh cancel flag of
/// `StartCall` and `JoinCallLink` is listed in the wiring with no request;
/// [`command_for`] names it.
pub fn command(
    body: RequestBody,
    files: &mut ServerFiles<'_>,
) -> Result<Converted<Command>, ConvertError> {
    let mut wiring = Vec::new();
    let (expected, command) = match body {
        RequestBody::Action(action) => (
            CommandClass::Action,
            from_action(action, files, &mut wiring)?,
        ),
        RequestBody::Query(query) => (CommandClass::Query, from_query(query)),
        RequestBody::Blob(blob) => {
            return Err(ConvertError::ServerWide {
                name: blob_request_name(&blob),
            });
        }
        RequestBody::Replica(_) => return Err(ConvertError::ServerWide { name: "Replica" }),
        RequestBody::Rejoin(_) => return Err(ConvertError::ServerWide { name: "Rejoin" }),
    };
    if command_class(&command) != expected {
        return Err(ConvertError::Misclassified {
            name: command_name(&command),
        });
    }
    Ok(Converted {
        value: command,
        wiring,
    })
}

/// [`command`] for a whole request, its cancel flags wired to its id.
pub fn command_for(
    request: Request,
    files: &mut ServerFiles<'_>,
) -> Result<Converted<Command>, ConvertError> {
    let mut converted = command(request.body, files)?;
    for wire in &mut converted.wiring {
        if let Wiring::CancelFlag { request: slot, .. } = wire {
            *slot = Some(request.id);
        }
    }
    Ok(converted)
}

/// The variant name of a blob request, which the hub answers itself.
fn blob_request_name(request: &BlobRequest) -> &'static str {
    match request {
        BlobRequest::Fetch { .. } => "Fetch",
        BlobRequest::Upload { .. } => "Upload",
        BlobRequest::Snapshot { .. } => "Snapshot",
    }
}

fn upload(
    files: &mut ClientFiles<'_>,
    path: &Path,
    name: &'static str,
) -> Result<UploadId, ConvertError> {
    files
        .uploads
        .upload(path)
        .ok_or(ConvertError::Unmapped { name })
}

/// A sticker the server already holds is named by its blob; any other is
/// uploaded.
fn sticker_file(
    files: &mut ClientFiles<'_>,
    path: &Path,
    name: &'static str,
) -> Result<StickerFile, ConvertError> {
    match files.cache.blob_of(path) {
        Some(blob) => Ok(StickerFile::Known { blob }),
        None => Ok(StickerFile::Uploaded {
            upload: upload(files, path, name)?,
        }),
    }
}

fn to_wire(
    command: Command,
    files: &mut ClientFiles<'_>,
    wiring: &mut Vec<Wiring>,
) -> Result<RequestBody, ConvertError> {
    use RequestBody::{Action as A, Query as Q};
    Ok(match command {
        Command::SendText {
            chat,
            text,
            quoting,
            mentions,
            preview,
        } => A(Action::SendText {
            chat,
            text,
            quoting,
            mentions,
            preview,
        }),
        Command::SendLocation {
            chat,
            latitude,
            longitude,
            quoting,
        } => A(Action::SendLocation {
            chat,
            latitude,
            longitude,
            quoting,
        }),
        Command::ReplyInteractive {
            chat,
            message,
            button,
            choice,
        } => A(Action::ReplyInteractive {
            chat,
            message,
            button,
            choice,
        }),
        Command::Forward {
            from_chat,
            messages,
            to_chats,
        } => A(Action::Forward {
            from_chat,
            messages,
            to_chats,
        }),
        Command::SendFiles {
            chat,
            paths,
            documents,
            view_once,
            caption,
            mentions,
            quoting,
        } => A(Action::SendFiles {
            chat,
            uploads: paths
                .iter()
                .map(|path| upload(files, path, "SendFiles"))
                .collect::<Result<_, _>>()?,
            documents,
            view_once,
            caption,
            mentions,
            quoting,
        }),
        Command::SendImage {
            chat,
            width,
            height,
            rgba,
            view_once,
            caption,
            mentions,
            quoting,
        } => A(Action::SendImage {
            chat,
            width,
            height,
            rgba,
            view_once,
            caption,
            mentions,
            quoting,
        }),
        Command::SendVoice {
            chat,
            samples,
            quoting,
        } => A(Action::SendVoice {
            chat,
            samples,
            quoting,
            // The connection names it.
            upload: None,
        }),
        Command::SendSticker {
            chat,
            path,
            quoting,
        } => A(Action::SendSticker {
            chat,
            sticker: sticker_file(files, &path, "SendSticker")?,
            quoting,
        }),
        Command::SendGif { chat, gif, quoting } => A(Action::SendGif {
            chat,
            gif: GifChoice {
                id: gif.id,
                mp4: gif.mp4,
                width: gif.width,
                height: gif.height,
            },
            quoting,
        }),
        Command::SendStickerPack { chat, dir } => {
            let name = dir
                .file_name()
                .map(|name| name.to_string_lossy().into_owned())
                .ok_or(ConvertError::Unmapped {
                    name: "SendStickerPack",
                })?;
            let stickers = files
                .uploads
                .upload_pack(&dir)
                .ok_or(ConvertError::Unmapped {
                    name: "SendStickerPack",
                })?;
            A(Action::SendStickerPack {
                chat,
                name,
                stickers,
            })
        }
        Command::CreatePoll { chat, draft } => A(Action::CreatePoll { chat, draft }),
        Command::VotePoll {
            chat,
            message,
            choices,
        } => A(Action::VotePoll {
            chat,
            message,
            choices,
        }),
        Command::RefreshPoll { chat, message } => A(Action::RefreshPoll { chat, message }),
        Command::EditText {
            chat,
            id,
            text,
            mentions,
        } => A(Action::EditText {
            chat,
            id,
            text,
            mentions,
        }),
        Command::Revoke { chat, id } => A(Action::Revoke { chat, id }),
        Command::DeleteLocal { chat, id } => A(Action::DeleteLocal { chat, id }),
        Command::React {
            chat,
            message,
            emoji,
        } => A(Action::React {
            chat,
            message,
            emoji,
        }),
        Command::SetMessagePinned {
            chat,
            message,
            pinned,
        } => A(Action::SetMessagePinned {
            chat,
            message,
            pinned,
        }),
        Command::SetStar {
            chat,
            message,
            starred,
        } => A(Action::SetStar {
            chat,
            message,
            starred,
        }),
        Command::Download {
            manual,
            card,
            chat,
            message,
        } => A(Action::Download {
            manual,
            card,
            chat,
            message,
        }),
        Command::DownloadMotion { chat, message } => A(Action::DownloadMotion { chat, message }),
        Command::FetchStatusMedia { id } => A(Action::FetchStatusMedia { id }),
        Command::FetchAvatar { id, full, force } => A(Action::FetchAvatar { id, full, force }),
        Command::FetchOlder { chat, explicit } => A(Action::FetchOlder { chat, explicit }),
        Command::ReloadHistory { chat, message } => A(Action::ReloadHistory { chat, message }),
        Command::SetHistoryPrefetch { on, focused } => {
            A(Action::SetHistoryPrefetch { on, focused })
        }
        Command::EnsureChat { chat, name } => A(Action::EnsureChat { chat, name }),
        Command::SaveDraft { chat, text } => A(Action::SaveDraft { chat, text }),

        Command::SetOnline(online) => A(Action::SetOnline(online)),
        Command::Composing { chat, composing } => A(Action::Composing { chat, composing }),
        Command::MarkRead { chat, receipts } => A(Action::MarkRead { chat, receipts }),
        Command::MarkUnread(chat) => A(Action::MarkUnread(chat)),
        Command::MarkPlayed {
            chat,
            message,
            sender,
            receipts,
        } => A(Action::MarkPlayed {
            chat,
            message,
            sender,
            receipts,
        }),
        Command::MarkStatusViewed {
            id,
            sender,
            receipts,
        } => A(Action::MarkStatusViewed {
            id,
            sender,
            receipts,
        }),

        Command::SetMuted(chat, until) => A(Action::SetMuted { chat, until }),
        Command::SetLocked(chat, locked) => A(Action::SetLocked { chat, locked }),
        Command::SetPinned(chat, pinned) => A(Action::SetPinned { chat, pinned }),
        Command::SetArchived(chat, archived) => A(Action::SetArchived { chat, archived }),
        Command::SetFavorite(chat, favorite) => A(Action::SetFavorite { chat, favorite }),
        Command::CreateLabel { name, color_hex } => A(Action::CreateLabel { name, color_hex }),
        Command::UpdateLabel {
            id,
            name,
            color_hex,
        } => A(Action::UpdateLabel {
            id,
            name,
            color_hex,
        }),
        Command::DeleteLabel(id) => A(Action::DeleteLabel(id)),
        Command::SetChatLabels { chat, labels } => A(Action::SetChatLabels { chat, labels }),
        Command::SetChatVoiceSpeed { chat, speed } => A(Action::SetChatVoiceSpeed { chat, speed }),
        Command::SetDisappearingTimer { chat, seconds } => {
            A(Action::SetDisappearingTimer { chat, seconds })
        }
        Command::SetKeepChatsArchived(keep) => A(Action::SetKeepChatsArchived(keep)),
        Command::DeleteChat(chat) => A(Action::DeleteChat(chat)),
        Command::ClearChat(chat) => A(Action::ClearChat(chat)),
        Command::LeaveGroup { chat, archive } => A(Action::LeaveGroup { chat, archive }),

        Command::FetchBlocklist => A(Action::FetchBlocklist),
        Command::SetBlocked { chat, blocked } => A(Action::SetBlocked { chat, blocked }),
        Command::SaveContact {
            id,
            full_name,
            first_name,
            to_phone,
        } => A(Action::SaveContact {
            id,
            full_name,
            first_name,
            to_phone,
        }),
        Command::NewContact {
            request,
            phone,
            full_name,
            first_name,
            to_phone,
        } => A(Action::NewContact {
            request,
            phone,
            full_name,
            first_name,
            to_phone,
        }),
        Command::FetchAccountPrivacy => A(Action::FetchAccountPrivacy),
        Command::SetAccountPrivacy { kind, choice } => {
            A(Action::SetAccountPrivacy { kind, choice })
        }
        Command::SetProfile { name, about } => A(Action::SetProfile { name, about }),
        Command::SetProfilePicture(jpeg) => A(Action::SetProfilePicture(jpeg)),

        Command::SetGroupName { chat, name } => A(Action::SetGroupName { chat, name }),
        Command::SetGroupDescription { chat, description } => {
            A(Action::SetGroupDescription { chat, description })
        }
        Command::SetGroupPicture { chat, jpeg } => A(Action::SetGroupPicture { chat, jpeg }),
        Command::CreateGroup {
            request,
            subject,
            members,
            picture,
        } => A(Action::CreateGroup {
            request,
            subject,
            members,
            picture: picture
                .map(|path| upload(files, &path, "CreateGroup"))
                .transpose()?,
        }),
        Command::GroupInviteLink { chat, reset } => A(Action::GroupInviteLink { chat, reset }),
        Command::AddGroupMembers { chat, members } => A(Action::AddGroupMembers { chat, members }),
        Command::SetGroupPermission {
            chat,
            permission,
            members,
        } => A(Action::SetGroupPermission {
            chat,
            permission,
            members,
        }),
        Command::ChangeGroupMember {
            chat,
            member,
            change,
        } => A(Action::ChangeGroupMember {
            chat,
            member,
            change,
        }),
        Command::RefreshCommunities => A(Action::RefreshCommunities),
        Command::JoinCommunitySubgroup {
            community,
            subgroup,
        } => A(Action::JoinCommunitySubgroup {
            community,
            subgroup,
        }),
        Command::PreviewInvite(code) => A(Action::PreviewInvite(Secret::from(code))),
        Command::JoinInvite(code) => A(Action::JoinInvite(Secret::from(code))),

        Command::SaveSticker { path } => A(Action::SaveSticker {
            sticker: sticker_file(files, &path, "SaveSticker")?,
        }),
        Command::ForgetSticker { path } => A(Action::ForgetSticker {
            sticker: files.cache.blob_of(&path).ok_or(ConvertError::Unmapped {
                name: "ForgetSticker",
            })?,
        }),
        Command::RemoveRecentSticker { path } => A(Action::RemoveRecentSticker {
            sticker: files.cache.blob_of(&path).ok_or(ConvertError::Unmapped {
                name: "RemoveRecentSticker",
            })?,
        }),
        Command::ViewStickerPack { chat, message } => A(Action::ViewStickerPack { chat, message }),

        Command::SendStatusText {
            attempt,
            text,
            background,
        } => A(Action::SendStatusText {
            attempt,
            text,
            background,
        }),
        Command::SendStatusImage {
            attempt,
            path,
            caption,
        } => A(Action::SendStatusImage {
            attempt,
            upload: upload(files, &path, "SendStatusImage")?,
            caption,
        }),

        Command::StartCall {
            chat,
            video,
            generation,
            cancel,
        } => {
            wiring.push(Wiring::CancelFlag {
                request: None,
                flag: cancel,
            });
            A(Action::StartCall {
                chat,
                video,
                generation,
            })
        }
        Command::JoinCallLink {
            token,
            video,
            generation,
            cancel,
        } => {
            wiring.push(Wiring::CancelFlag {
                request: None,
                flag: cancel,
            });
            A(Action::JoinCallLink {
                token: Secret::from(token),
                video,
                generation,
            })
        }
        Command::AnswerCall => A(Action::AnswerCall { call: None }),
        Command::DeclineCall => A(Action::DeclineCall { call: None }),
        Command::HangupCall => A(Action::HangupCall { call: None }),
        Command::SetCallMuted(muted) => A(Action::SetCallMuted { call: None, muted }),
        Command::SetCallCamera(on) => A(Action::SetCallCamera { call: None, on }),

        Command::PairWithPhone(phone) => A(Action::PairWithPhone {
            phone: Secret::from(phone),
        }),
        Command::Unlink => A(Action::Unlink),
        Command::RemoveAccount => A(Action::RemoveAccount),
        Command::Reconnect => A(Action::Reconnect),

        Command::LoadChat { chat, before } => Q(QueryBody::LoadChat { chat, before }),
        Command::LoadUntil { chat, id, before } => Q(QueryBody::LoadUntil { chat, id, before }),
        Command::LoadPins(chat) => Q(QueryBody::LoadPins(chat)),
        Command::LoadChatMedia { chat, around } => Q(QueryBody::LoadChatMedia { chat, around }),
        Command::ListChatShared { chat, request } => Q(QueryBody::ListChatShared { chat, request }),
        Command::SearchMessages { query } => Q(QueryBody::SearchMessages { query }),
        Command::SearchChatMessages {
            chat,
            query,
            from,
            until,
        } => Q(QueryBody::SearchChatMessages {
            chat,
            query,
            from,
            until,
        }),
        Command::LoadStarred => Q(QueryBody::LoadStarred),
        Command::LoadCallLog => Q(QueryBody::LoadCallLog),
        Command::LoadStatuses => Q(QueryBody::LoadStatuses),
        Command::ForwardLimit {
            from_chat,
            messages,
        } => A(Action::ForwardLimit {
            from_chat,
            messages,
        }),
        Command::WatchReceipts(target) => A(Action::WatchReceipts(target)),
        Command::RecentStickers => A(Action::RecentStickers),
        Command::ReplayState => A(Action::ReplayState),
        Command::ChatOpened(chat) => A(Action::ChatOpened(chat)),

        // `classify` placed everything else Local or Internal, which the
        // caller refused before this; a variant classified Action or Query
        // and missing above lands here too, and is reported as such.
        other => {
            return Err(ConvertError::WrongClass {
                name: command_name(&other),
                class: Class::Command(command_class(&other)),
            });
        }
    })
}

fn uploaded(
    files: &ServerFiles<'_>,
    upload: UploadId,
    name: &'static str,
) -> Result<std::path::PathBuf, ConvertError> {
    files
        .uploads
        .path(upload)
        .ok_or(ConvertError::UnknownUpload { name })
}

fn sticker_path(
    files: &ServerFiles<'_>,
    sticker: StickerFile,
    name: &'static str,
) -> Result<std::path::PathBuf, ConvertError> {
    match sticker {
        StickerFile::Known { blob } => files
            .blobs
            .resolve(&blob)
            .ok_or(ConvertError::UnknownBlob { name }),
        StickerFile::Uploaded { upload } => uploaded(files, upload, name),
    }
}

/// A fresh cancel flag for the worker, listed for the link to set.
fn cancel_flag(wiring: &mut Vec<Wiring>) -> Arc<AtomicBool> {
    let flag = Arc::new(AtomicBool::new(false));
    wiring.push(Wiring::CancelFlag {
        request: None,
        flag: flag.clone(),
    });
    flag
}

fn from_action(
    action: Action,
    files: &mut ServerFiles<'_>,
    wiring: &mut Vec<Wiring>,
) -> Result<Command, ConvertError> {
    Ok(match action {
        Action::ListAccounts => {
            return Err(ConvertError::ServerWide {
                name: "ListAccounts",
            });
        }
        Action::AddAccount => return Err(ConvertError::ServerWide { name: "AddAccount" }),

        Action::SendText {
            chat,
            text,
            quoting,
            mentions,
            preview,
        } => Command::SendText {
            chat,
            text,
            quoting,
            mentions,
            preview,
        },
        Action::SendLocation {
            chat,
            latitude,
            longitude,
            quoting,
        } => Command::SendLocation {
            chat,
            latitude,
            longitude,
            quoting,
        },
        Action::ReplyInteractive {
            chat,
            message,
            button,
            choice,
        } => Command::ReplyInteractive {
            chat,
            message,
            button,
            choice,
        },
        Action::Forward {
            from_chat,
            messages,
            to_chats,
        } => Command::Forward {
            from_chat,
            messages,
            to_chats,
        },
        Action::SendFiles {
            chat,
            uploads,
            documents,
            view_once,
            caption,
            mentions,
            quoting,
        } => Command::SendFiles {
            chat,
            paths: uploads
                .into_iter()
                .map(|upload| uploaded(files, upload, "SendFiles"))
                .collect::<Result<_, _>>()?,
            documents,
            view_once,
            caption,
            mentions,
            quoting,
        },
        Action::SendImage {
            chat,
            width,
            height,
            rgba,
            view_once,
            caption,
            mentions,
            quoting,
        } => Command::SendImage {
            chat,
            width,
            height,
            rgba,
            view_once,
            caption,
            mentions,
            quoting,
        },
        Action::SendVoice {
            chat,
            samples,
            quoting,
            upload,
        } => Command::SendVoice {
            chat,
            samples: match upload {
                Some(voice) => {
                    let path = uploaded(files, voice.upload, "SendVoice")?;
                    let samples = crate::remote::recording::read(&path)
                        .map_err(|_| ConvertError::Refused { name: "SendVoice" })?;
                    if samples.len() as u64 != voice.samples {
                        return Err(ConvertError::Refused { name: "SendVoice" });
                    }
                    samples
                }
                None => samples,
            },
            quoting,
        },
        Action::SendSticker {
            chat,
            sticker,
            quoting,
        } => Command::SendSticker {
            chat,
            path: sticker_path(files, sticker, "SendSticker")?,
            quoting,
        },
        Action::SendGif { gif, .. } if !super::gif::may_download(&gif.mp4) => {
            return Err(ConvertError::Refused { name: "SendGif" });
        }
        Action::SendGif { chat, gif, quoting } => Command::SendGif {
            chat,
            // The tiles are the client's own; the server needs the MP4 only.
            gif: Gif {
                id: gif.id,
                still: None,
                animated: None,
                animated_source: None,
                mp4: gif.mp4,
                width: gif.width,
                height: gif.height,
            },
            quoting,
        },
        Action::SendStickerPack {
            chat,
            name,
            stickers,
        } => Command::SendStickerPack {
            chat,
            dir: files
                .uploads
                .stage_pack(&name, &stickers)
                .ok_or(ConvertError::UnknownUpload {
                    name: "SendStickerPack",
                })?,
        },
        Action::CreatePoll { chat, draft } => Command::CreatePoll { chat, draft },
        Action::VotePoll {
            chat,
            message,
            choices,
        } => Command::VotePoll {
            chat,
            message,
            choices,
        },
        Action::RefreshPoll { chat, message } => Command::RefreshPoll { chat, message },
        Action::EditText {
            chat,
            id,
            text,
            mentions,
        } => Command::EditText {
            chat,
            id,
            text,
            mentions,
        },
        Action::Revoke { chat, id } => Command::Revoke { chat, id },
        Action::DeleteLocal { chat, id } => Command::DeleteLocal { chat, id },
        Action::React {
            chat,
            message,
            emoji,
        } => Command::React {
            chat,
            message,
            emoji,
        },
        Action::SetMessagePinned {
            chat,
            message,
            pinned,
        } => Command::SetMessagePinned {
            chat,
            message,
            pinned,
        },
        Action::SetStar {
            chat,
            message,
            starred,
        } => Command::SetStar {
            chat,
            message,
            starred,
        },
        Action::Download {
            manual,
            card,
            chat,
            message,
        } => Command::Download {
            manual,
            card,
            chat,
            message,
        },
        Action::DownloadMotion { chat, message } => Command::DownloadMotion { chat, message },
        Action::FetchStatusMedia { id } => Command::FetchStatusMedia { id },
        Action::FetchAvatar { id, full, force } => Command::FetchAvatar { id, full, force },
        Action::FetchOlder { chat, explicit } => Command::FetchOlder { chat, explicit },
        Action::ReloadHistory { chat, message } => Command::ReloadHistory { chat, message },
        Action::SetHistoryPrefetch { on, focused } => Command::SetHistoryPrefetch { on, focused },
        Action::EnsureChat { chat, name } => Command::EnsureChat { chat, name },
        Action::SaveDraft { chat, text } => Command::SaveDraft { chat, text },

        Action::SetOnline(online) => Command::SetOnline(online),
        Action::Composing { chat, composing } => Command::Composing { chat, composing },
        Action::MarkRead { chat, receipts } => Command::MarkRead { chat, receipts },
        Action::MarkUnread(chat) => Command::MarkUnread(chat),
        Action::MarkPlayed {
            chat,
            message,
            sender,
            receipts,
        } => Command::MarkPlayed {
            chat,
            message,
            sender,
            receipts,
        },
        Action::MarkStatusViewed {
            id,
            sender,
            receipts,
        } => Command::MarkStatusViewed {
            id,
            sender,
            receipts,
        },

        Action::SetMuted { chat, until } => Command::SetMuted(chat, until),
        Action::SetLocked { chat, locked } => Command::SetLocked(chat, locked),
        Action::SetPinned { chat, pinned } => Command::SetPinned(chat, pinned),
        Action::SetArchived { chat, archived } => Command::SetArchived(chat, archived),
        Action::SetFavorite { chat, favorite } => Command::SetFavorite(chat, favorite),
        Action::CreateLabel { name, color_hex } => Command::CreateLabel { name, color_hex },
        Action::UpdateLabel {
            id,
            name,
            color_hex,
        } => Command::UpdateLabel {
            id,
            name,
            color_hex,
        },
        Action::DeleteLabel(id) => Command::DeleteLabel(id),
        Action::SetChatLabels { chat, labels } => Command::SetChatLabels { chat, labels },
        Action::SetChatVoiceSpeed { chat, speed } => Command::SetChatVoiceSpeed { chat, speed },
        Action::SetDisappearingTimer { chat, seconds } => {
            Command::SetDisappearingTimer { chat, seconds }
        }
        Action::SetKeepChatsArchived(keep) => Command::SetKeepChatsArchived(keep),
        Action::DeleteChat(chat) => Command::DeleteChat(chat),
        Action::ClearChat(chat) => Command::ClearChat(chat),
        Action::LeaveGroup { chat, archive } => Command::LeaveGroup { chat, archive },

        Action::FetchBlocklist => Command::FetchBlocklist,
        Action::SetBlocked { chat, blocked } => Command::SetBlocked { chat, blocked },
        Action::SaveContact {
            id,
            full_name,
            first_name,
            to_phone,
        } => Command::SaveContact {
            id,
            full_name,
            first_name,
            to_phone,
        },
        Action::NewContact {
            request,
            phone,
            full_name,
            first_name,
            to_phone,
        } => Command::NewContact {
            request,
            phone,
            full_name,
            first_name,
            to_phone,
        },
        Action::FetchAccountPrivacy => Command::FetchAccountPrivacy,
        Action::SetAccountPrivacy { kind, choice } => Command::SetAccountPrivacy { kind, choice },
        Action::SetProfile { name, about } => Command::SetProfile { name, about },
        Action::SetProfilePicture(jpeg) => Command::SetProfilePicture(jpeg),

        Action::SetGroupName { chat, name } => Command::SetGroupName { chat, name },
        Action::SetGroupDescription { chat, description } => {
            Command::SetGroupDescription { chat, description }
        }
        Action::SetGroupPicture { chat, jpeg } => Command::SetGroupPicture { chat, jpeg },
        Action::CreateGroup {
            request,
            subject,
            members,
            picture,
        } => Command::CreateGroup {
            request,
            subject,
            members,
            picture: picture
                .map(|upload| uploaded(files, upload, "CreateGroup"))
                .transpose()?,
        },
        Action::GroupInviteLink { chat, reset } => Command::GroupInviteLink { chat, reset },
        Action::AddGroupMembers { chat, members } => Command::AddGroupMembers { chat, members },
        Action::SetGroupPermission {
            chat,
            permission,
            members,
        } => Command::SetGroupPermission {
            chat,
            permission,
            members,
        },
        Action::ChangeGroupMember {
            chat,
            member,
            change,
        } => Command::ChangeGroupMember {
            chat,
            member,
            change,
        },
        Action::RefreshCommunities => Command::RefreshCommunities,
        Action::JoinCommunitySubgroup {
            community,
            subgroup,
        } => Command::JoinCommunitySubgroup {
            community,
            subgroup,
        },
        Action::PreviewInvite(code) => Command::PreviewInvite(code.expose().to_owned()),
        Action::JoinInvite(code) => Command::JoinInvite(code.expose().to_owned()),

        Action::SaveSticker { sticker } => Command::SaveSticker {
            path: sticker_path(files, sticker, "SaveSticker")?,
        },
        Action::ForgetSticker { sticker } => Command::ForgetSticker {
            path: files
                .blobs
                .resolve(&sticker)
                .ok_or(ConvertError::UnknownBlob {
                    name: "ForgetSticker",
                })?,
        },
        Action::RemoveRecentSticker { sticker } => Command::RemoveRecentSticker {
            path: files
                .blobs
                .resolve(&sticker)
                .ok_or(ConvertError::UnknownBlob {
                    name: "RemoveRecentSticker",
                })?,
        },
        Action::ViewStickerPack { chat, message } => Command::ViewStickerPack { chat, message },

        Action::SendStatusText {
            attempt,
            text,
            background,
        } => Command::SendStatusText {
            attempt,
            text,
            background,
        },
        Action::SendStatusImage {
            attempt,
            upload,
            caption,
        } => Command::SendStatusImage {
            attempt,
            path: uploaded(files, upload, "SendStatusImage")?,
            caption,
        },

        Action::StartCall {
            chat,
            video,
            generation,
        } => Command::StartCall {
            chat,
            video,
            generation,
            cancel: cancel_flag(wiring),
        },
        Action::JoinCallLink {
            token,
            video,
            generation,
        } => Command::JoinCallLink {
            token: token.expose().to_owned(),
            video,
            generation,
            cancel: cancel_flag(wiring),
        },
        // The hub acts on the call these name and never gets here
        // (`server/calls.rs`).
        Action::AnswerCall { .. } => Command::AnswerCall,
        Action::DeclineCall { .. } => Command::DeclineCall,
        Action::HangupCall { .. } => Command::HangupCall,
        Action::SetCallMuted { muted, .. } => Command::SetCallMuted(muted),
        Action::SetCallCamera { on, .. } => Command::SetCallCamera(on),

        Action::PairWithPhone { phone } => Command::PairWithPhone(phone.expose().to_owned()),
        Action::Unlink => Command::Unlink,
        Action::RemoveAccount => Command::RemoveAccount,
        Action::Reconnect => Command::Reconnect,
        Action::ChatOpened(chat) => Command::ChatOpened(chat),
        Action::ForwardLimit {
            from_chat,
            messages,
        } => Command::ForwardLimit {
            from_chat,
            messages,
        },
        Action::WatchReceipts(target) => Command::WatchReceipts(target),
        Action::RecentStickers => Command::RecentStickers,
        Action::ReplayState => Command::ReplayState,
    })
}

fn from_query(query: QueryBody) -> Command {
    match query {
        QueryBody::LoadChat { chat, before } => Command::LoadChat { chat, before },
        QueryBody::LoadUntil { chat, id, before } => Command::LoadUntil { chat, id, before },
        QueryBody::LoadPins(chat) => Command::LoadPins(chat),
        QueryBody::LoadChatMedia { chat, around } => Command::LoadChatMedia { chat, around },
        QueryBody::ListChatShared { chat, request } => Command::ListChatShared { chat, request },
        QueryBody::SearchMessages { query } => Command::SearchMessages { query },
        QueryBody::SearchChatMessages {
            chat,
            query,
            from,
            until,
        } => Command::SearchChatMessages {
            chat,
            query,
            from,
            until,
        },
        QueryBody::LoadStarred => Command::LoadStarred,
        QueryBody::LoadCallLog => Command::LoadCallLog,
        QueryBody::LoadStatuses => Command::LoadStatuses,
    }
}
