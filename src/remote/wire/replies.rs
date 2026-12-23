//! Reply bodies: every `Event` classified Reply, by the same variant name,
//! plus the answers to server-wide actions and the request failures.

use serde::{Deserialize, Serialize};

use super::{
    AccountSummary, BlobRef, Broadcast, ChangeBatch, RemoteAccountId, Secret, SnapshotReady,
    UploadId,
};
use crate::backend::Refusal as SendRefusal;
use crate::group_admin::{Added, Failure as GroupFailure, MemberChange, Permission};
use crate::model::{
    ChatId, ChatMedia, InviteInfo, MediaItem, Message, MessageReceipts, ReplyTarget,
};
use crate::new_group::{CreateFailure, Created};
use crate::privacy::PrivacyKind;

/// A sticker pack shared in a chat, as the server downloaded it, in place of
/// `StickerPack`, whose folder and files are the server's paths.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ViewedPack {
    pub name: String,
    /// Its stickers, in order, as [`BlobKind::PackSticker`](super::BlobKind)
    /// blobs of the message.
    pub stickers: Vec<BlobRef>,
    pub publisher: String,
}

/// `Unsent` on the wire: what a refused send carried, returned to its sender.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Unsent {
    Text(String),
    Location {
        latitude: f64,
        longitude: f64,
    },
    Voice(Vec<f32>),
    Files {
        /// The uploads the send named, in place of the client's paths.
        uploads: Vec<UploadId>,
        documents: bool,
        view_once: bool,
        caption: Option<String>,
    },
    Image {
        width: u32,
        height: u32,
        #[serde(with = "crate::remote::bytes")]
        rgba: Vec<u8>,
        view_once: bool,
        caption: Option<String>,
    },
    Sticker,
    Gif,
}

/// Why the server did not run a request; the worker's own failures travel as
/// the reply events that report them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum RequestFailure {
    /// The server has no such account, or it was removed.
    UnknownAccount,
    /// A server-wide action named an account, or an account's action named
    /// none.
    WrongScope,
    /// An upload the action names is unknown or expired.
    UnknownUpload,
    /// A blob the action names is unknown.
    UnknownBlob,
    /// This server cannot run it.
    Unsupported,
    /// The server could not create or remove the account's files.
    Storage,
    /// The blob's file is no longer on the server's disk.
    BlobGone,
    /// The upload is larger than the server takes in one file.
    TooLarge,
    /// The server holds as many uploads as it allows; one must finish being
    /// used or expire first.
    StoreFull,
    /// The upload's chunks did not fit it (out of order, past its size), or
    /// the server could not write them; it was discarded.
    UploadBroken,
    /// The connection is already fetching as many blobs as it may.
    Busy,
    /// The call the action names is another desktop's, or is over.
    CallNotYours,
}

wire_enum! {
    /// The answer to one request.
    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub enum ReplyBody {
        // Server-wide (ADR-014).
        /// Answers `ListAccounts`.
        Accounts {
            accounts: Vec<AccountSummary>,
        },
        /// Answers `AddAccount`; its link state follows as notices for the
        /// new account, the QR code only to this connection.
        AccountAdded {
            account: RemoteAccountId,
        },
        /// The request was cancelled before it finished.
        Cancelled,
        /// The call goes on on this connection; answers a
        /// [`Rejoin`](super::Rejoin).
        Rejoined,
        /// The request was not run.
        Failed(RequestFailure),
        /// Answers an upload: the id its chunks and the actions name.
        UploadReady {
            upload: UploadId,
        },
        /// The whole upload is stored; actions may name it now.
        Uploaded {
            upload: UploadId,
        },
        /// Answers `ReplicaRequest::Changes`.
        Changes(ChangeBatch),
        /// Answers `ReplicaRequest::Snapshot`.
        SnapshotReady(SnapshotReady),

        // Answers to queries.
        Stars {
            chat: ChatId,
            ids: Vec<String>,
        },
        ChatHits {
            chat: ChatId,
            query: String,
            from: Option<i64>,
            until: Option<i64>,
            messages: Vec<Message>,
            truncated: bool,
        },
        SearchHits {
            query: String,
            messages: Vec<Message>,
        },
        ChatShared {
            request: u64,
            result: Result<ChatMedia, String>,
        },
        ChatMedia {
            chat: ChatId,
            around: Option<String>,
            items: Vec<MediaItem>,
        },
        HistoryUnavailable {
            chat: ChatId,
            error: String,
        },
        ForwardLimit {
            from_chat: ChatId,
            messages: Vec<String>,
            limit: usize,
        },
        Receipts(MessageReceipts),
        /// Answers `ReplayState`: the account's state, as the notices that
        /// carry it, to the asking connection only.
        StateReplay(Vec<Broadcast>),

        // Answers to actions.
        InteractiveReplyState {
            chat: ChatId,
            message: String,
            pending: bool,
        },
        PollCreated {
            chat: ChatId,
            error: Option<String>,
        },
        PollVoted {
            chat: ChatId,
            message: String,
            error: Option<String>,
        },
        CommunitiesRefreshFailed(String),
        SubgroupJoined {
            community: ChatId,
            subgroup: ChatId,
            error: Option<String>,
        },
        /// The pack's name and publisher, its stickers as blobs.
        StickerPackPreview(Result<ViewedPack, String>),
        /// `gate` stays out: it is the sending client's own, and a cancel is
        /// a `Cancel` of the request.
        UploadProgress {
            id: u64,
            chat: ChatId,
            name: String,
            percent: u8,
            seconds_left: Option<u32>,
        },
        UploadEnded {
            id: u64,
        },
        AccountPrivacySaved {
            kind: PrivacyKind,
        },
        AccountPrivacyFailed {
            kind: PrivacyKind,
        },
        InvitePreview {
            /// The invite code, a secret.
            code: Secret,
            result: Result<InviteInfo, String>,
        },
        InviteJoined {
            /// The invite code, a secret.
            code: Secret,
            result: Result<(ChatId, bool), String>,
        },
        GroupInviteLink {
            chat: ChatId,
            reset: bool,
            /// The link, a secret, in place of `InviteLink`, which the
            /// receiving side checks again when it converts it.
            result: Result<Secret, GroupFailure>,
        },
        GroupMembersAdded {
            chat: ChatId,
            result: Result<Added, GroupFailure>,
        },
        GroupPermissionSaved {
            chat: ChatId,
            permission: Permission,
            result: Result<(), GroupFailure>,
        },
        GroupMemberChanged {
            chat: ChatId,
            member: ChatId,
            change: MemberChange,
            result: Result<(), GroupFailure>,
        },
        GroupCreated {
            request: u64,
            result: Result<Created, CreateFailure>,
        },
        ContactFailed {
            request: u64,
            error: String,
        },
        ContactReady {
            request: u64,
            id: String,
            name: Option<String>,
        },
        StatusPosted {
            attempt: u64,
        },
        StatusFailed {
            attempt: u64,
            error: String,
        },
        SendRefused {
            chat: ChatId,
            quoting: Option<ReplyTarget>,
            unsent: Unsent,
            reason: SendRefusal,
        },
        Info(String),
        Error(String),
    }
}
