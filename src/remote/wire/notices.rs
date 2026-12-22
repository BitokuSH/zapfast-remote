//! Notice bodies: every `Event` classified Broadcast, by the same variant
//! name.

use serde::{Deserialize, Serialize};

use super::{BlobRef, Secret};
use crate::archive::{Pinned, Starred};
use crate::backend::ArchiveFailure;
use crate::blocking::{Blocklist, Failure as BlockFailure};
use crate::calls::{CallOutcome, CallPhase, GroupCall, PeerAudio};
use crate::model::{
    CallDirection, Chat, ChatActivity, ChatId, CommunityInfo, Contact, Label, Message, StatusUpdate,
};
use crate::privacy::{PrivacyChoice, PrivacyKind};

/// `LinkStatus` on the wire, with its QR payload, pair code and phone number
/// as [`Secret`]s. The hub sends an `Unlinked` that carries them only to the
/// connection that asked to link (ADR-014).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum LinkState {
    Starting,
    Unlinked {
        qr: Option<Secret>,
        pair_code: Option<Secret>,
        pairing_phone: Option<Secret>,
    },
    Connecting,
    Connected,
    Disconnected {
        reason: String,
    },
    LoggedOut,
    Failed {
        reason: String,
    },
}

/// Which call is meant. `CallUpdate::generation` counts the calls of one
/// process, so the bare number says nothing on another machine: two desktops
/// give the same one to different calls (step 6.2).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum CallName {
    /// The server's number for it. Good on this connection only.
    Server(u64),
    /// The number the desktop on this connection gave a call it placed.
    Desktop(u64),
}

impl CallName {
    /// The number alone.
    pub fn number(self) -> u64 {
        match self {
            Self::Server(number) | Self::Desktop(number) => number,
        }
    }
}

/// `CallUpdate` on the wire: the call's protocol state, which the server
/// owns. The devices, the lost devices and the silenced speaker are the
/// client's own (ADR-010) and stay out.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct CallState {
    /// In place of `generation`.
    pub call: CallName,
    pub chat: String,
    pub direction: CallDirection,
    pub video: bool,
    pub phase: CallPhase,
    /// How long ago the call became active, in milliseconds, in place of
    /// `started`, an `Instant` that means nothing on another machine.
    pub active_for_ms: Option<u64>,
    pub muted: bool,
    pub camera_on: bool,
    pub remote_video: bool,
    pub video_requested: bool,
    pub outcome: Option<CallOutcome>,
    pub peer_audio: Option<PeerAudio>,
    pub group: Option<GroupCall>,
}

wire_enum! {
    /// A change to the account's state that every client applies.
    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub enum Broadcast {
        Link(LinkState),
        Me {
            id: String,
            lid: Option<String>,
            name: Option<String>,
            about: Option<String>,
        },
        Chats(Vec<Chat>),
        ChatUpdated(Box<Chat>),
        ChatRemoved {
            chat: ChatId,
        },
        ChatCleared {
            chat: ChatId,
            through: i64,
        },
        Messages {
            chat: ChatId,
            messages: Vec<Message>,
            older: bool,
            complete: bool,
        },
        MessageUpdated(Box<Message>),
        MessageDeleted {
            chat: ChatId,
            id: String,
        },
        Incoming {
            chat: ChatId,
            message: Box<Message>,
            notify: bool,
        },
        Typing {
            chat: ChatId,
            sender: String,
            activity: Option<ChatActivity>,
        },
        Presence {
            id: String,
            online: bool,
            last_seen: Option<i64>,
        },
        Contacts(Vec<Contact>),
        Avatar {
            id: String,
            full: bool,
            /// The picture, in place of the server's path.
            blob: Option<BlobRef>,
        },
        Media {
            card: Option<usize>,
            chat: ChatId,
            message: String,
            /// The file, in place of the server's path.
            result: Result<BlobRef, String>,
        },
        Motion {
            chat: ChatId,
            message: String,
            /// The clip, in place of the server's path.
            result: Result<BlobRef, String>,
        },
        DownloadProgress {
            chat: ChatId,
            message: String,
            percent: u8,
        },
        Labels(Vec<Label>),
        Communities(Vec<CommunityInfo>),
        Drafts(Vec<(ChatId, String)>),
        StarChanged {
            chat: ChatId,
            message: String,
            starred: bool,
            local: bool,
        },
        StarredList(Vec<Starred>),
        Pins {
            chat: ChatId,
            items: Vec<Pinned>,
        },
        PinChanged {
            chat: ChatId,
            message: String,
            pinned: bool,
        },
        ChatSharedChanged(ChatId),
        /// The account's stickers as blobs, in place of the server's paths.
        /// `packs` stays out: sticker packs are kept on each computer, and
        /// each client adds its own.
        Stickers {
            favorites: Vec<BlobRef>,
            recent: Vec<BlobRef>,
            received: Vec<BlobRef>,
            /// Each sticker's emoji, keyed by blob instead of path.
            emojis: Vec<(BlobRef, Vec<String>)>,
        },
        Blocklist {
            state: Blocklist,
            error: Option<BlockFailure>,
        },
        BlocklistMapped {
            from: ChatId,
            to: ChatId,
            chats: Vec<Chat>,
            state: Blocklist,
        },
        LinkPreviewsDisabled(bool),
        Syncing(bool),
        SyncProgress(u32),
        OlderFetched {
            chat: ChatId,
            more: bool,
            silent: bool,
        },
        ReceiptsPrivacy {
            disabled: bool,
        },
        AccountPrivacy {
            values: Vec<(PrivacyKind, PrivacyChoice)>,
            failed: bool,
        },
        PinLimit(usize),
        Call(Box<CallState>),
        PhoneOnlyCall(Box<CallState>),
        CallLog(Vec<Message>),
        Statuses(Vec<StatusUpdate>),
        GroupSaving {
            chat: ChatId,
            saving: bool,
        },
        TimerSaving {
            chat: ChatId,
            saving: bool,
        },
        AccountRemoved,
        ArchiveFailed {
            archived: bool,
            failure: ArchiveFailure,
        },
    }
}
