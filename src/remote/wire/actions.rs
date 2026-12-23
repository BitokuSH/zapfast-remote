//! Request bodies: every `Command` classified Action or Query, by the same
//! variant name, and the server-wide actions.

use serde::{Deserialize, Serialize};

use super::{BlobRef, CallName, Secret, StickerFile, UploadId};
use crate::backend::PageKey;
use crate::group_admin::{MemberChange, Permission};
use crate::model::{ChatId, ComposedPreview, PollDraft, ReplyTarget};
use crate::privacy::{PrivacyChoice, PrivacyKind};

/// The GIF a person chose. `Gif`'s still and animated tiles are files in the
/// client's own cache; the server needs only what it sends.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct GifChoice {
    pub id: String,
    /// The MP4 the server downloads and sends.
    pub mp4: String,
    pub width: u32,
    pub height: u32,
}

/// A voice message uploaded first ([`recording`](crate::remote::recording)).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoiceUpload {
    pub upload: UploadId,
    /// How many samples it has.
    pub samples: u64,
}

wire_enum! {
    /// A change a person asked for at a window, run by the server.
    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub enum Action {
        // Server-wide (ADR-014).
        /// Lists the server's accounts. Server-wide: the request names no
        /// account.
        ListAccounts,
        /// Starts a new account on the server. Server-wide: the request names
        /// no account. Its QR code and pair code reach only the asking
        /// connection.
        AddAccount,

        // Messages and their state.
        SendText {
            chat: ChatId,
            text: String,
            quoting: Option<ReplyTarget>,
            mentions: Vec<String>,
            preview: Option<ComposedPreview>,
        },
        SendLocation {
            chat: ChatId,
            latitude: f64,
            longitude: f64,
            quoting: Option<ReplyTarget>,
        },
        ReplyInteractive {
            chat: ChatId,
            message: String,
            button: usize,
            choice: Option<usize>,
        },
        Forward {
            from_chat: ChatId,
            messages: Vec<String>,
            to_chats: Vec<ChatId>,
        },
        SendFiles {
            chat: ChatId,
            /// The files, uploaded first, in place of the client's paths.
            uploads: Vec<UploadId>,
            documents: bool,
            view_once: bool,
            caption: Option<String>,
            mentions: Vec<String>,
            quoting: Option<ReplyTarget>,
        },
        SendImage {
            chat: ChatId,
            width: u32,
            height: u32,
            #[serde(with = "crate::remote::bytes")]
            rgba: Vec<u8>,
            view_once: bool,
            caption: Option<String>,
            mentions: Vec<String>,
            quoting: Option<ReplyTarget>,
        },
        SendVoice {
            chat: ChatId,
            /// Empty with an `upload`.
            samples: Vec<f32>,
            quoting: Option<ReplyTarget>,
            /// The samples as a file, for more than a frame holds.
            #[serde(default, skip_serializing_if = "Option::is_none")]
            upload: Option<VoiceUpload>,
        },
        SendSticker {
            chat: ChatId,
            /// In place of the sticker's path.
            sticker: StickerFile,
            quoting: Option<ReplyTarget>,
        },
        SendGif {
            chat: ChatId,
            gif: GifChoice,
            quoting: Option<ReplyTarget>,
        },
        SendStickerPack {
            chat: ChatId,
            /// The pack folder's name, in place of its path: packs are kept
            /// on each computer.
            name: String,
            /// The pack's stickers, uploaded first, in order.
            stickers: Vec<UploadId>,
        },
        CreatePoll {
            chat: ChatId,
            draft: PollDraft,
        },
        VotePoll {
            chat: ChatId,
            message: String,
            choices: Vec<usize>,
        },
        RefreshPoll {
            chat: ChatId,
            message: String,
        },
        EditText {
            chat: ChatId,
            id: String,
            text: String,
            mentions: Vec<String>,
        },
        Revoke {
            chat: ChatId,
            id: String,
        },
        DeleteLocal {
            chat: ChatId,
            id: String,
        },
        React {
            chat: ChatId,
            message: String,
            emoji: String,
        },
        SetMessagePinned {
            chat: ChatId,
            message: String,
            pinned: bool,
        },
        SetStar {
            chat: ChatId,
            message: String,
            starred: bool,
        },
        Download {
            manual: bool,
            card: Option<usize>,
            chat: ChatId,
            message: String,
        },
        DownloadMotion {
            chat: ChatId,
            message: String,
        },
        FetchStatusMedia {
            id: String,
        },
        FetchAvatar {
            id: String,
            full: bool,
            force: bool,
        },
        FetchOlder {
            chat: ChatId,
            explicit: bool,
        },
        ReloadHistory {
            chat: ChatId,
            message: String,
        },
        SetHistoryPrefetch {
            on: bool,
            focused: Option<ChatId>,
        },
        EnsureChat {
            chat: ChatId,
            name: String,
        },
        SaveDraft {
            chat: ChatId,
            text: String,
        },

        // Presence and read state, only ever from a window (ADR-006).
        SetOnline(bool),
        Composing {
            chat: ChatId,
            composing: bool,
        },
        MarkRead {
            chat: ChatId,
            receipts: bool,
        },
        MarkUnread(ChatId),
        MarkPlayed {
            chat: ChatId,
            message: String,
            sender: String,
            receipts: bool,
        },
        MarkStatusViewed {
            id: String,
            sender: String,
            receipts: bool,
        },

        // Chats and their settings. `Command`'s two-field tuples get names.
        SetMuted {
            chat: ChatId,
            until: Option<i64>,
        },
        SetLocked {
            chat: ChatId,
            locked: bool,
        },
        SetPinned {
            chat: ChatId,
            pinned: bool,
        },
        SetArchived {
            chat: ChatId,
            archived: bool,
        },
        SetFavorite {
            chat: ChatId,
            favorite: bool,
        },
        CreateLabel {
            name: String,
            color_hex: String,
        },
        UpdateLabel {
            id: String,
            name: String,
            color_hex: String,
        },
        DeleteLabel(String),
        SetChatLabels {
            chat: ChatId,
            labels: Vec<String>,
        },
        SetChatVoiceSpeed {
            chat: ChatId,
            speed: Option<f32>,
        },
        SetDisappearingTimer {
            chat: ChatId,
            seconds: u32,
        },
        SetKeepChatsArchived(bool),
        DeleteChat(ChatId),
        ClearChat(ChatId),
        LeaveGroup {
            chat: ChatId,
            archive: bool,
        },

        // Contacts, privacy and the profile.
        FetchBlocklist,
        SetBlocked {
            chat: ChatId,
            blocked: bool,
        },
        SaveContact {
            id: String,
            full_name: String,
            first_name: Option<String>,
            to_phone: bool,
        },
        NewContact {
            request: u64,
            phone: String,
            full_name: Option<String>,
            first_name: Option<String>,
            to_phone: bool,
        },
        FetchAccountPrivacy,
        SetAccountPrivacy {
            kind: PrivacyKind,
            choice: PrivacyChoice,
        },
        SetProfile {
            name: Option<String>,
            about: Option<String>,
        },
        /// The picture the client picked and cropped, as JPEG.
        SetProfilePicture(#[serde(with = "crate::remote::bytes")] Vec<u8>),

        // Groups, communities and invites.
        SetGroupName {
            chat: ChatId,
            name: String,
        },
        SetGroupDescription {
            chat: ChatId,
            description: String,
        },
        SetGroupPicture {
            chat: ChatId,
            #[serde(with = "crate::remote::bytes::option")]
            jpeg: Option<Vec<u8>>,
        },
        CreateGroup {
            request: u64,
            subject: String,
            members: Vec<ChatId>,
            /// The staged picture, uploaded first, in place of its path.
            picture: Option<UploadId>,
        },
        GroupInviteLink {
            chat: ChatId,
            reset: bool,
        },
        AddGroupMembers {
            chat: ChatId,
            members: Vec<ChatId>,
        },
        SetGroupPermission {
            chat: ChatId,
            permission: Permission,
            members: bool,
        },
        ChangeGroupMember {
            chat: ChatId,
            member: ChatId,
            change: MemberChange,
        },
        RefreshCommunities,
        JoinCommunitySubgroup {
            community: ChatId,
            subgroup: ChatId,
        },
        /// The invite code, a secret: anyone holding it can join.
        PreviewInvite(Secret),
        /// The invite code, a secret.
        JoinInvite(Secret),

        // Stickers that are WhatsApp state.
        SaveSticker {
            /// In place of the sticker's path.
            sticker: StickerFile,
        },
        ForgetSticker {
            /// A favorite the server holds, in place of its path.
            sticker: BlobRef,
        },
        RemoveRecentSticker {
            /// A recent sticker the server holds, in place of its path.
            sticker: BlobRef,
        },
        ViewStickerPack {
            chat: ChatId,
            message: String,
        },

        // Statuses.
        SendStatusText {
            attempt: u64,
            text: String,
            background: u32,
        },
        SendStatusImage {
            attempt: u64,
            /// The picture, uploaded first, in place of its path.
            upload: UploadId,
            caption: Option<String>,
        },

        // Calls; signaling runs on the server (ADR-010). The cancel flag of
        // `StartCall` and `JoinCallLink` is a `Cancel` of the request.
        StartCall {
            chat: ChatId,
            video: bool,
            generation: u64,
        },
        JoinCallLink {
            /// The call link's token, a secret.
            token: Secret,
            video: bool,
            generation: u64,
        },
        // The rest name the call they are about, which the client fills in
        // (`client/calls.rs`); the hub refuses one that names none.
        AnswerCall {
            call: Option<CallName>,
        },
        DeclineCall {
            call: Option<CallName>,
        },
        HangupCall {
            call: Option<CallName>,
        },
        SetCallMuted {
            call: Option<CallName>,
            muted: bool,
        },
        SetCallCamera {
            call: Option<CallName>,
            on: bool,
        },

        // The link to WhatsApp.
        PairWithPhone {
            /// The phone number to pair, never logged.
            phone: Secret,
        },
        Unlink,
        /// Unlinks the account and removes it on the server, for every
        /// desktop. The request names the account. Removing it from one
        /// computer only is the client's own step and never crosses.
        RemoveAccount,
        Reconnect,

        // Reads that need the server (step 5.5): its engine, files or
        // runtime state.
        /// A chat was opened and its page read from the replica: the server
        /// asks WhatsApp for a group's details and a person's presence.
        ChatOpened(ChatId),
        ForwardLimit {
            from_chat: ChatId,
            messages: Vec<String>,
        },
        /// The chat and message to follow, or `None` to stop. Per connection.
        WatchReceipts(Option<(ChatId, String)>),
        RecentStickers,
        /// The account's state as a window attaching needs it; answered by
        /// `ReplyBody::StateReplay` to this connection only.
        ReplayState,
    }
}

impl Action {
    /// Whether the request carries no account: it is about the server.
    pub fn is_server_wide(&self) -> bool {
        matches!(self, Self::ListAccounts | Self::AddAccount)
    }
}

wire_enum! {
    /// A read of the archive. The server answers it only until the asking
    /// desktop's replica is ready (step 5.5); from then on the replica does
    /// and it no longer crosses the wire.
    #[derive(Clone, Debug, Serialize, Deserialize)]
    pub enum QueryBody {
        LoadChat {
            chat: ChatId,
            before: Option<PageKey>,
        },
        LoadUntil {
            chat: ChatId,
            id: String,
            before: PageKey,
        },
        LoadPins(ChatId),
        LoadChatMedia {
            chat: ChatId,
            around: Option<String>,
        },
        ListChatShared {
            chat: ChatId,
            request: u64,
        },
        SearchMessages {
            query: String,
        },
        SearchChatMessages {
            chat: ChatId,
            query: String,
            from: Option<i64>,
            until: Option<i64>,
        },
        LoadStarred,
        LoadCallLog,
        LoadStatuses,
    }
}
