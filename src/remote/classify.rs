//! Where every [`Command`] and [`Event`] goes in remote mode (ADR-003).
//!
//! Each variant is placed in exactly one class by an exhaustive `match` with
//! no wildcard arm, so a variant added upstream does not compile until it is
//! classified here. The same list, with a one-line reason per variant and the
//! product decision it waits on, if any, also builds [`COMMANDS`] and
//! [`EVENTS`], from which a test checks the reviewed table in
//! `design/remote/plan/phase-1-classification.md`.
//!
//! An event's class describes it as the server's worker emits it. Answers to
//! a [`CommandClass::Query`] are [`EventClass::Reply`]: in the remote client
//! they come from its own replica, still only to the view that asked.

use crate::backend::{Command, Event};

/// Where a [`Command`] runs in remote mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum CommandClass {
    /// Sent by the window and run on the server: it changes WhatsApp's state
    /// or the archive, or needs the server's WhatsApp connection, engine,
    /// files or runtime state.
    Action,
    /// Answered only by reading the archive, so the remote client answers it
    /// from its own replica (ADR-007, `backend::queries`) and nothing
    /// crosses the wire once the replica is ready.
    Query,
    /// Stays in the client process: pickers, the clipboard, local files and
    /// devices, local settings, app updates.
    Local,
    /// The worker's message to itself, such as the result of a task it
    /// spawned. It never crosses the wire.
    Internal,
}

/// Who receives an [`Event`] in remote mode.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum EventClass {
    /// Sent by the server to every client of the account, which all apply it.
    Broadcast,
    /// Sent only to the client whose request it answers.
    Reply,
    /// Produced inside the client and never sent by the server.
    Local,
}

/// One classified variant, for the reviewed table.
#[derive(Clone, Copy, Debug)]
pub struct Row<C: 'static> {
    /// The variant's name.
    pub variant: &'static str,
    /// Its class.
    pub class: C,
    /// Why it has that class, in one line.
    pub reason: &'static str,
    /// The product decision the class waits on, if any.
    pub decision: Option<&'static str>,
}

macro_rules! decision {
    () => {
        None
    };
    ($decision:literal) => {
        Some($decision)
    };
}

/// Builds the classifying function and the table from one list, so the two
/// cannot disagree. Each entry is
/// `Enum::Variant [{ .. } | (..)] => Class, "reason" [, "decision"];`.
/// An entry's attributes (a `cfg` for a variant only some builds have) apply
/// to its match arms; the table lists every variant of every build.
macro_rules! classify {
    (
        $(#[$fn_meta:meta])*
        fn $function:ident($value:ident: &$enum:ident) -> $class:ident;
        $(#[$name_meta:meta])*
        fn $name_fn:ident;
        $(#[$table_meta:meta])*
        const $table:ident;
        $(
            $(#[$row_meta:meta])*
            $owner:ident :: $variant:ident
            $({ $($fields:tt)* })?
            $(( $($items:tt)* ))?
            => $which:ident, $reason:literal $(, $decision:literal)?;
        )*
    ) => {
        $(#[$fn_meta])*
        pub fn $function($value: &$enum) -> $class {
            match $value {
                $(
                    $(#[$row_meta])*
                    $owner::$variant $({ $($fields)* })? $(( $($items)* ))? => $class::$which,
                )*
            }
        }

        $(#[$name_meta])*
        pub fn $name_fn($value: &$enum) -> &'static str {
            match $value {
                $(
                    $(#[$row_meta])*
                    $owner::$variant $({ $($fields)* })? $(( $($items)* ))? => stringify!($variant),
                )*
            }
        }

        $(#[$table_meta])*
        pub const $table: &[Row<$class>] = &[
            $(
                Row {
                    variant: stringify!($variant),
                    class: $class::$which,
                    reason: $reason,
                    decision: decision!($($decision)?),
                },
            )*
        ];
    };
}

classify! {
    /// The class of a command in remote mode.
    fn command_class(command: &Command) -> CommandClass;
    /// The command's variant name, as [`COMMANDS`] lists it. Never prints a
    /// field, so it is safe to log.
    fn command_name;
    /// Every command variant with its class, reason and open decision.
    const COMMANDS;

    // Action: messages and their state.
    Command::SendText { .. } => Action, "Sends a message to WhatsApp.";
    Command::SendLocation { .. } => Action, "Sends a message to WhatsApp.";
    Command::ReplyInteractive { .. } => Action, "Sends a reply to WhatsApp, resolved from the archived raw message.";
    Command::Forward { .. } => Action, "Sends messages to WhatsApp, built from archived raw messages.";
    Command::SendFiles { .. } => Action, "Sends attachments; the paths become upload ids (ADR-008).";
    Command::SendImage { .. } => Action, "Sends a pasted picture; its pixels travel with the request.";
    Command::SendVoice { .. } => Action, "Sends a voice message; encoding may move to the client (ADR-008).";
    Command::SendSticker { .. } => Action, "Sends a sticker; the path becomes an upload id or a known sticker.";
    Command::SendGif { .. } => Action, "The server downloads the GIF's MP4 by URL and sends it.";
    Command::SendStickerPack { .. } => Action, "Sends a sticker pack message; the pack's files are uploaded first.";
    Command::CreatePoll { .. } => Action, "Sends a poll and stores its secret in the server archive.";
    Command::VotePoll { .. } => Action, "Sends a vote to WhatsApp.";
    Command::RefreshPoll { .. } => Action, "May ask the phone for poll history.";
    Command::EditText { .. } => Action, "Sends an edit to WhatsApp.";
    Command::Revoke { .. } => Action, "Deletes a message for everyone on WhatsApp.";
    Command::DeleteLocal { .. } => Action, "Delete for me syncs to the account's other devices.";
    Command::React { .. } => Action, "Sends a reaction to WhatsApp.";
    Command::SetMessagePinned { .. } => Action, "Pins a message for everyone in the chat.";
    Command::SetStar { .. } => Action, "Stars sync with the phone through app state.", "stars";
    Command::Download { .. } => Action, "Downloads from WhatsApp into the server; the client fetches the blob.";
    Command::DownloadMotion { .. } => Action, "Downloads a motion clip from WhatsApp, as Download.";
    Command::FetchStatusMedia { .. } => Action, "Downloads a status's media from WhatsApp.";
    Command::FetchAvatar { .. } => Action, "Fetches a profile picture from WhatsApp.";
    Command::FetchOlder { .. } => Action, "Asks the phone for older history.";
    Command::ReloadHistory { .. } => Action, "Asks the phone for history before a message.";
    Command::SetHistoryPrefetch { .. } => Action, "Steers the server's background history fetch; the hub combines clients.";
    Command::EnsureChat { .. } => Action, "Writes a chat row to the archive before its first message.";
    Command::SaveDraft { .. } => Action, "Writes the draft to the archive, so it reaches every client.", "drafts";

    // Action: presence and read state, only ever from a window (ADR-006).
    Command::SetOnline(..) => Action, "Presence; the hub ORs the clients' values (ADR-006).";
    Command::Composing { .. } => Action, "Typing state; the hub cancels it when the connection goes (ADR-006).";
    Command::MarkRead { .. } => Action, "Read state and receipts (ADR-006).";
    Command::MarkUnread(..) => Action, "Unread mark, synced with the phone.";
    Command::MarkPlayed { .. } => Action, "Played receipt and the archive's played mark.";
    Command::MarkStatusViewed { .. } => Action, "Status view receipt and the archive's seen mark.";

    // Action: chats and their settings.
    Command::SetMuted(..) => Action, "Mute syncs with the phone.", "mute";
    Command::SetLocked(..) => Action, "Chat lock syncs with the phone.", "lock";
    Command::SetPinned(..) => Action, "Chat pin syncs with the phone.";
    Command::SetArchived(..) => Action, "Archive state syncs with the phone.";
    Command::SetFavorite(..) => Action, "Favorites sync with the phone.", "favorites";
    Command::CreateLabel { .. } => Action, "Labels live only in the archive; shared through the server.", "labels";
    Command::UpdateLabel { .. } => Action, "Labels live only in the archive; shared through the server.", "labels";
    Command::DeleteLabel(..) => Action, "Labels live only in the archive; shared through the server.", "labels";
    Command::SetChatLabels { .. } => Action, "Labels live only in the archive; shared through the server.", "labels";
    Command::SetChatVoiceSpeed { .. } => Action, "A per-chat column in the archive.", "voice speed";
    Command::SetDisappearingTimer { .. } => Action, "Changes the chat's timer on WhatsApp for everyone.", "disappearing timer";
    Command::SetKeepChatsArchived(..) => Action, "Decides how the server's worker files new messages.", "keep archived";
    Command::DeleteChat(..) => Action, "Deletes the chat on the phone, then in the archive.";
    Command::ClearChat(..) => Action, "Clears the chat on the phone, then in the archive.";
    Command::LeaveGroup { .. } => Action, "Leaves a group or channel on WhatsApp.";

    // Action: contacts, privacy and the profile.
    Command::FetchBlocklist => Action, "Asks WhatsApp for the blocklist.";
    Command::SetBlocked { .. } => Action, "Blocks or unblocks on WhatsApp.";
    Command::SaveContact { .. } => Action, "Saves a contact through contact sync.";
    Command::NewContact { .. } => Action, "Checks a number with WhatsApp.";
    Command::FetchAccountPrivacy => Action, "Asks the phone for the privacy settings.";
    Command::SetAccountPrivacy { .. } => Action, "Writes a privacy setting on WhatsApp.";
    Command::SetProfile { .. } => Action, "Changes our name or About on WhatsApp.";
    Command::SetProfilePicture(..) => Action, "Today the worker sends it after its picker; remotely the client picks, crops, then sends this.";

    // Action: groups, communities and invites.
    Command::SetGroupName { .. } => Action, "Renames a group on WhatsApp.";
    Command::SetGroupDescription { .. } => Action, "Changes a group's description on WhatsApp.";
    Command::SetGroupPicture { .. } => Action, "Sets or removes a group photo on WhatsApp.";
    Command::CreateGroup { .. } => Action, "Creates a group; its staged picture becomes an upload id.";
    Command::GroupInviteLink { .. } => Action, "Asks WhatsApp for the invite link.";
    Command::AddGroupMembers { .. } => Action, "Adds members on WhatsApp.";
    Command::SetGroupPermission { .. } => Action, "Changes a group permission on WhatsApp.";
    Command::ChangeGroupMember { .. } => Action, "Promotes, demotes or removes a member on WhatsApp.";
    Command::RefreshCommunities => Action, "Asks WhatsApp for communities and subgroups.";
    Command::JoinCommunitySubgroup { .. } => Action, "Joins a subgroup on WhatsApp.";
    Command::PreviewInvite(..) => Action, "Asks WhatsApp about an invite; needs the server's connection.";
    Command::JoinInvite(..) => Action, "Joins a group on WhatsApp.";

    // Action: stickers that are WhatsApp state.
    Command::SaveSticker { .. } => Action, "Favorite stickers sync with the phone.";
    Command::ForgetSticker { .. } => Action, "Favorite stickers sync with the phone.";
    Command::RemoveRecentSticker { .. } => Action, "Takes a sticker out of Recent here and on the phone.";
    Command::ViewStickerPack { .. } => Action, "Downloads a pack shared in a chat from WhatsApp.";

    // Action: statuses.
    Command::SendStatusText { .. } => Action, "Posts a status.";
    Command::SendStatusImage { .. } => Action, "Posts a status; the path becomes an upload id.";

    // Action: calls; signaling runs on the server (ADR-010).
    Command::StartCall { .. } => Action, "Places a call; the cancel flag becomes a cancel request.";
    Command::JoinCallLink { .. } => Action, "Joins a call link; the cancel flag becomes a cancel request.";
    Command::AnswerCall => Action, "Answers on WhatsApp; the first client to answer wins (ADR-010).";
    Command::DeclineCall => Action, "Declines on WhatsApp.";
    Command::HangupCall => Action, "Ends the call on WhatsApp.";
    Command::SetCallMuted(..) => Action, "Mutes through the engine, which tells the peer.";
    Command::SetCallCamera(..) => Action, "Asks the peer for video or stops it; the client runs the camera.";

    // Action: the link to WhatsApp.
    Command::PairWithPhone(..) => Action, "Asks WhatsApp for a pairing code.";
    Command::Unlink => Action, "Unlinks the server's device from the phone.";
    Command::RemoveAccount => Action, "Unlinks the account and deletes its folders on the server.", "remove account";
    Command::Reconnect => Action, "Reconnects the server's WhatsApp link.";

    // Query: answered from the replica (step 5.5).
    Command::LoadChat { .. } => Query, "A page from the archive; its group-info refresh and presence subscription split off as ChatOpened.";
    Command::LoadUntil { .. } => Query, "Reads a range of the archive.";
    Command::LoadPins(..) => Query, "Reads the chat's pins.";
    Command::LoadChatMedia { .. } => Query, "Reads the chat's photos and videos.";
    Command::ListChatShared { .. } => Query, "Reads the chat's media, documents and links.";
    Command::SearchMessages { .. } => Query, "Searches the archive.";
    Command::SearchChatMessages { .. } => Query, "Searches one chat in the archive.";
    Command::LoadStarred => Query, "Reads the starred list.";
    Command::LoadCallLog => Query, "Reads the call entries.";
    Command::LoadStatuses => Query, "Reads the statuses still inside their 24 hours; expiry pruning stays on the server.";

    // Action: reads that need the server (step 5.5).
    Command::ChatOpened(..) => Action, "Opening a chat asks WhatsApp for a group's details and a person's presence; the replica answers the page.";
    Command::ForwardLimit { .. } => Action, "The forwarding score is in the raw protobuf, which only the engine decodes.";
    Command::WatchReceipts(..) => Action, "Per connection: the server pushes the followed message's receipts as they change.";
    Command::WatchReceiptsOf(..) => Internal, "The server hub's union of its desktops' WatchReceipts; never from a window.";
    Command::RecentStickers => Action, "The picker's stickers are files on the server, fetched and downloaded there.";
    Command::ReplayState => Action, "The account's startup state includes the server's runtime state (link, sync, calls), asked once per connection.";

    // Local: pickers and local files.
    #[cfg(feature = "gui")]
    Command::PickFiles { .. } => Local, "File picker.";
    #[cfg(feature = "gui")]
    Command::PickStatusImage { .. } => Local, "File picker.";
    #[cfg(feature = "gui")]
    Command::PickProfilePicture => Local, "File picker; the client then sends SetProfilePicture.";
    #[cfg(feature = "gui")]
    Command::PickGroupPicture(..) => Local, "File picker; the client then sends SetGroupPicture.";
    #[cfg(feature = "gui")]
    Command::PickNewGroupPicture => Local, "File picker and crop; CreateGroup carries the result.";
    #[cfg(feature = "gui")]
    Command::PickNotificationSound { .. } => Local, "File picker for a local sound.";
    #[cfg(feature = "gui")]
    Command::PickChatSound(..) => Local, "File picker for a local sound.";
    #[cfg(feature = "gui")]
    Command::PickDownloadFolder => Local, "Folder picker.";
    #[cfg(feature = "gui")]
    Command::PickWallpaperImage => Local, "File picker; the wallpaper is a local file.";
    #[cfg(feature = "gui")]
    Command::RemoveWallpaperImage => Local, "Deletes the local wallpaper copy.";
    #[cfg(feature = "gui")]
    Command::SaveAttachmentAs { .. } => Local, "Save dialog and a local copy.";
    #[cfg(feature = "gui")]
    Command::SaveAttachments { .. } => Local, "Folder picker and local copies.";
    Command::AttachmentMissing { .. } => Local, "Repairs a local media path; paths are client-local tables (ADR-007).";
    #[cfg(feature = "gui")]
    Command::ShowFileInFolder { .. } => Local, "Opens the system file manager.";
    #[cfg(feature = "gui")]
    Command::OpenLog(..) => Local, "Opens the client's own log.";
    Command::PrepareClipboardImage(..) => Local, "Decodes a local file for the clipboard.";
    Command::PreparePicturePreview { .. } => Local, "Picture editing is local work (ADR-008).";
    Command::InspectPicture { .. } => Local, "Picture editing is local work (ADR-008).";
    Command::ApplyPictureEdit { .. } => Local, "Picture editing is local work (ADR-008).";
    #[cfg(feature = "gui")]
    Command::PickStickerPicture => Local, "File picker for the sticker maker.";
    Command::MakeSticker { .. } => Local, "Sticker making is local work; the client then sends or saves the sticker.";
    Command::LoadStorageStats { .. } => Local, "Measures the client's own media cache.";
    Command::ClearMediaCache { .. } => Local, "Empties the client's own media cache and local paths.";

    // Local: sticker packs kept on this computer.
    Command::ImportStickerUrl { .. } => Local, "Imports into the local packs folder.", "sticker packs";
    #[cfg(feature = "gui")]
    Command::PickStickerArchive => Local, "File picker and import into the local packs folder.", "sticker packs";
    Command::CreateStickerPack { .. } => Local, "Creates a folder in the local packs folder.", "sticker packs";
    Command::SetStickerPack { .. } => Local, "Edits a pack in the local packs folder.", "sticker packs";
    Command::DeleteStickerPack { .. } => Local, "Deletes a pack in the local packs folder.", "sticker packs";
    Command::AddStickerPack { .. } => Local, "Copies a viewed pack into the local packs folder.", "sticker packs";

    // Local: export, link previews and GIF search.
    Command::SetChatExportAllowed(..) => Local, "The export switch guards a local file.", "export";
    #[cfg(feature = "gui")]
    Command::ExportChat { .. } => Local, "Writes a local file from the replica and local media.", "export";
    Command::CancelChatExport => Local, "Stops a local export.", "export";
    Command::FetchLinkPreview { .. } => Local, "Reads a web page for the composer; SendText carries the result.", "link preview";
    Command::SearchGifs { .. } => Local, "Calls GIPHY with the client's key; tiles go to the local cache.", "GIF search";
    Command::FetchGifAnimation { .. } => Local, "Downloads a tile preview into the local cache.", "GIF search";

    // Local: devices, settings and the process.
    Command::SetCallSpeakerMuted(..) => Local, "Silences playback here; the peer is not told.";
    Command::SetCallMicrophone(..) => Local, "Devices belong to the client (ADR-010).";
    Command::SetCallSpeaker(..) => Local, "Devices belong to the client (ADR-010).";
    Command::SetCallCameraDevice(..) => Local, "Devices belong to the client (ADR-010).";
    Command::RefreshCallDevices => Local, "Lists the client's devices.";
    Command::SetPreferredDevices(..) => Local, "Device preferences of this computer.";
    Command::SetChatSound { .. } => Local, "Names a sound file on this computer.", "chat sound";
    Command::SetDownloadFolder(..) => Local, "A folder on this computer (ADR-014).";
    Command::SetProxy(..) => Local, "Remotely the client's proxy reaches only the server (ADR-014).", "proxy";
    Command::SetLocale(..) => Local, "The client's language.", "locale";
    Command::Resumed => Local, "This computer woke; it reconnects to the server, not WhatsApp.";
    Command::StartOverArchive => Local, "Remotely it discards the replica and takes a snapshot.";
    Command::Shutdown => Local, "Closes this client's backend, never the server's worker.";
    #[cfg(feature = "gui")]
    Command::CheckForUpdates => Local, "App updates of this computer.";
    #[cfg(feature = "gui")]
    Command::InspectUpdate => Local, "App updates of this computer.";
    #[cfg(feature = "gui")]
    Command::DownloadUpdate { .. } => Local, "App updates of this computer.";
    #[cfg(feature = "gui")]
    Command::InstallUpdate { .. } => Local, "App updates of this computer.";

    // Internal: results of the worker's own tasks.
    Command::BlocklistFetched { .. } => Internal, "Result of a blocklist fetch.";
    Command::BlockedSet { .. } => Internal, "Result of a block change.";
    Command::PollHistoryFailed { .. } => Internal, "Result of a poll history request.";
    Command::PollCreated { .. } => Internal, "Result of a poll send.";
    Command::PollVoted { .. } => Internal, "Result of a vote.";
    Command::PollDecoded { .. } => Internal, "Result of vote decryption.";
    Command::ChatExportTarget { .. } => Internal, "Step of a chat export.";
    Command::ChatExportProgress { .. } => Internal, "Step of a chat export.";
    Command::ChatExportFinished { .. } => Internal, "Step of a chat export.";
    Command::ReadSyncFinished { .. } => Internal, "Result of a read-state sync.";
    Command::UnreadSyncFinished { .. } => Internal, "Result of an unread-mark sync.";
    Command::Starred { .. } => Internal, "Result of a star request.";
    Command::OlderSent { .. } => Internal, "Id of a history request.";
    Command::OlderFailed { .. } => Internal, "Result of a history request.";
    Command::GroupInfoFailed { .. } => Internal, "Result of a group metadata request.";
    Command::EditSent { .. } => Internal, "Id of a sent edit.";
    Command::EditSettled { .. } => Internal, "Result of an edit.";
    Command::RevokeAccepted { .. } => Internal, "Result of a revoke.";
    Command::RevokeFailed { .. } => Internal, "Result of a revoke.";
    Command::MessageDeletedForMe { .. } => Internal, "Result of a deletion sync.";
    Command::StatusPosted { .. } => Internal, "Result of a status post.";
    Command::StatusDownloaded { .. } => Internal, "Result of a status download.";
    Command::StatusFailed { .. } => Internal, "Result of a status post.";
    Command::FavoritePushed { .. } => Internal, "Result of a favorite sticker sync.";
    Command::FavoritesPushed => Internal, "Result of a favorite sticker sync.";
    Command::FavoritesRecovered { .. } => Internal, "Result of a one-time replay.";
    #[cfg(feature = "engine")]
    Command::CallDesk(..) => Internal, "The hub says which desktops can take a call.";
    Command::OnCall { .. } => Internal, "The hub hands on a desktop's word about a call.";
    Command::FirstNamesRecovered { .. } => Internal, "Result of a one-time replay.";
    Command::BotNames { .. } => Internal, "Result of a profile query.";
    Command::StarsRecovered { .. } => Internal, "Result of a one-time replay.";
    Command::FavoriteFetched { .. } => Internal, "Result of a sticker download.";
    Command::TimerSet { .. } => Internal, "Result of a timer change.";
    Command::GroupCreated { .. } => Internal, "Result of group creation.";
    Command::GroupManaged { .. } => Internal, "Result of a group management request.";
    Command::GroupEdited { .. } => Internal, "Result of a group edit.";
    Command::ProfileSaved { .. } => Internal, "Result of a profile change.";
    Command::StickerPackImported { .. } => Internal, "Result of a pack import.";
    Command::StickerPackViewed { .. } => Internal, "Result of a shared pack download.";
    Command::StickerPicturePicked { .. } => Internal, "Result of the sticker maker's picker.";
    Command::StickerMade { .. } => Internal, "Result of the sticker maker.";
    Command::PicturePreviewReady { .. } => Internal, "Result of a picture preview.";
    Command::PictureInspected { .. } => Internal, "Result of a picture inspection.";
    Command::PictureEdited { .. } => Internal, "Result of a picture edit.";
    Command::ContactSaved { .. } => Internal, "Result of a contact save.";
    Command::ContactChecked { .. } => Internal, "Result of a number check.";
    Command::Archived { .. } => Internal, "Result of an archive change.";
    Command::ChatDeleted { .. } => Internal, "Result of a chat deletion.";
    Command::ChatCleared { .. } => Internal, "Result of a chat clear.";
    Command::MessagePinned { .. } => Internal, "Result of a message pin.";
    Command::FavoritesSent { .. } => Internal, "Result of a favorites sync.";
    Command::Relink => Internal, "The worker restarts its own client.";
    Command::Sent { .. } => Internal, "Result of a send.";
    Command::Downloaded { .. } => Internal, "Result of a download.";
    Command::MotionDownloaded { .. } => Internal, "Result of a download.";
    Command::StickerFetched { .. } => Internal, "Result of a sticker download.";
    Command::AvatarFetched { .. } => Internal, "Result of a picture fetch.";
    Command::AvatarFailed { .. } => Internal, "Result of a picture fetch.";
    Command::MeInfo { .. } => Internal, "Result of an About fetch.";
    Command::GifResults { .. } => Internal, "Result of a GIF search.";
    Command::GifAnimated { .. } => Internal, "Result of a GIF preview download.";
    Command::StorageMeasured { .. } => Internal, "Result of a cache measurement.";
    Command::Picked { .. } => Internal, "Result of the file picker.";
    Command::Outbound { .. } => Internal, "An uploaded attachment ready to send.";
    Command::LearnNumbers(..) => Internal, "Numbers learned from group metadata.";
    Command::GroupRecipients { .. } => Internal, "A send's audience, with a channel back.";
    Command::GroupInfo { .. } => Internal, "Result of a group metadata request.";
    Command::GroupCommunityMeta { .. } => Internal, "Result of a community metadata request.";
    Command::CommunitiesLoaded { .. } => Internal, "Result of a communities refresh.";
    Command::CommunitiesRefreshFailed { .. } => Internal, "Result of a communities refresh.";
    Command::JoinSubgroupResult { .. } => Internal, "Result of a subgroup join.";
    Command::PairCode { .. } => Internal, "Result of a pairing code request.";
    Command::ReceiptsPrivacy { .. } => Internal, "Result of a privacy fetch.";
    Command::AccountPrivacy { .. } => Internal, "Result of a privacy fetch.";
    Command::AccountPrivacySaved { .. } => Internal, "Result of a privacy change.";
    Command::AccountPrivacyFailed { .. } => Internal, "Result of a privacy change.";
    Command::ChannelMutes(..) => Internal, "Result of a channel query.";
    Command::ChannelNames { .. } => Internal, "Result of a channel query.";
    Command::ChannelPictures(..) => Internal, "Result of a channel query.";
    Command::InviteJoined { .. } => Internal, "Result of an invite join.";
}

classify! {
    /// The class of an event in remote mode.
    fn event_class(event: &Event) -> EventClass;
    /// The event's variant name, as [`EVENTS`] lists it. Never prints a
    /// field, so it is safe to log.
    fn event_name;
    /// Every event variant with its class, reason and open decision.
    const EVENTS;

    // Broadcast: the account's state, which every client applies.
    Event::Link(..) => Broadcast, "Link state; the hub limits who sees a QR code (ADR-014).";
    Event::Me { .. } => Broadcast, "Our identity.";
    Event::Chats(..) => Broadcast, "The chat list.";
    Event::ChatUpdated(..) => Broadcast, "One chat changed.";
    Event::ChatRemoved { .. } => Broadcast, "A chat was deleted.";
    Event::ChatCleared { .. } => Broadcast, "A chat was cleared.";
    Event::Messages { .. } => Broadcast, "New or changed rows; remotely pages come from the replica, so the server sends only these.";
    Event::MessageUpdated(..) => Broadcast, "A message changed.";
    Event::MessageDeleted { .. } => Broadcast, "A message was deleted.";
    Event::Incoming { .. } => Broadcast, "A live message; each client decides its own notification (ADR-006).";
    Event::Typing { .. } => Broadcast, "Someone is typing.";
    Event::Presence { .. } => Broadcast, "Someone's presence.";
    Event::Contacts(..) => Broadcast, "Contacts changed.";
    Event::Avatar { .. } => Broadcast, "A profile picture is ready; the path becomes a blob.";
    Event::Media { .. } => Broadcast, "An attachment is ready, often fetched unasked; the path becomes a blob.";
    Event::Motion { .. } => Broadcast, "A motion clip is ready, as Media.";
    Event::DownloadProgress { .. } => Broadcast, "Server download progress; every client may show the message.";
    Event::Labels(..) => Broadcast, "The labels.";
    Event::Communities(..) => Broadcast, "The communities.";
    Event::Drafts(..) => Broadcast, "The drafts, if drafts are shared.", "drafts";
    Event::StarChanged { .. } => Broadcast, "A star changed; `local` means a click on some client.";
    Event::StarredList(..) => Broadcast, "Also refreshed unasked after a star replay.";
    Event::Pins { .. } => Broadcast, "Also refreshed unasked when pins change.";
    Event::PinChanged { .. } => Broadcast, "A message pin changed.";
    Event::ChatSharedChanged(..) => Broadcast, "A chat's shared media changed.";
    Event::Stickers { .. } => Broadcast, "Favorites and recents changed; each client adds its local packs.";
    Event::Blocklist { .. } => Broadcast, "The blocklist.";
    Event::BlocklistMapped { .. } => Broadcast, "A privacy id mapped to a number.";
    Event::LinkPreviewsDisabled(..) => Broadcast, "The phone's link preview setting.";
    Event::Syncing(..) => Broadcast, "History sync state.";
    Event::SyncProgress(..) => Broadcast, "History sync progress.";
    Event::OlderFetched { .. } => Broadcast, "A chat's history state; every client waiting on it stops.";
    Event::ReceiptsPrivacy { .. } => Broadcast, "The read receipt setting.";
    Event::AccountPrivacy { .. } => Broadcast, "The privacy settings.";
    Event::PinLimit(..) => Broadcast, "How many chats may be pinned.";
    Event::Call(..) => Broadcast, "Call state; the hub tells the others when one client answers (ADR-010).";
    Event::PhoneOnlyCall(..) => Broadcast, "A group call to answer on the phone.";
    Event::CallLog(..) => Broadcast, "Also refreshed unasked when a call link entry is filed.";
    Event::Statuses(..) => Broadcast, "Also refreshed unasked as statuses arrive or expire.";
    Event::GroupSaving { .. } => Broadcast, "A group edit is in flight for the chat.";
    Event::TimerSaving { .. } => Broadcast, "A timer change is in flight for the chat.";
    Event::AccountRemoved => Broadcast, "The account is gone for every client.";
    Event::ArchiveFailed { .. } => Broadcast, "The server's archive failed; a replica failure is the client's own.";

    // Reply: the answer to one client's request.
    Event::Stars { .. } => Reply, "Answers LoadChat.";
    Event::StateReplay(..) => Reply, "Answers ReplayState; the state the others already have.";
    Event::ChatHits { .. } => Reply, "Answers SearchChatMessages.";
    Event::SearchHits { .. } => Reply, "Answers SearchMessages.";
    Event::ChatShared { .. } => Reply, "Answers ListChatShared.";
    Event::ChatMedia { .. } => Reply, "Answers LoadChatMedia.";
    Event::HistoryUnavailable { .. } => Reply, "Answers LoadUntil.";
    Event::ForwardLimit { .. } => Reply, "Answers ForwardLimit.";
    Event::Receipts(..) => Reply, "Answers the client's own WatchReceipts.";
    Event::InteractiveReplyState { .. } => Reply, "The asking client's button state; the message itself is broadcast.";
    Event::PollCreated { .. } => Reply, "Answers CreatePoll.";
    Event::PollVoted { .. } => Reply, "Answers VotePoll.";
    Event::CommunitiesRefreshFailed(..) => Reply, "Answers RefreshCommunities.";
    Event::SubgroupJoined { .. } => Reply, "Answers JoinCommunitySubgroup.";
    Event::StickerPackPreview(..) => Reply, "Answers ViewStickerPack.";
    Event::UploadProgress { .. } => Reply, "The sending client's upload strip.";
    Event::UploadEnded { .. } => Reply, "The sending client's upload strip.";
    Event::AccountPrivacySaved { .. } => Reply, "Answers SetAccountPrivacy.";
    Event::AccountPrivacyFailed { .. } => Reply, "Answers SetAccountPrivacy.";
    Event::InvitePreview { .. } => Reply, "Answers PreviewInvite.";
    Event::InviteJoined { .. } => Reply, "Answers JoinInvite; the new chat is broadcast.";
    Event::GroupInviteLink { .. } => Reply, "Answers GroupInviteLink; a secret, never broadcast.";
    Event::GroupMembersAdded { .. } => Reply, "Answers AddGroupMembers.";
    Event::GroupPermissionSaved { .. } => Reply, "Answers SetGroupPermission.";
    Event::GroupMemberChanged { .. } => Reply, "Answers ChangeGroupMember.";
    Event::GroupCreated { .. } => Reply, "Answers CreateGroup.";
    Event::ContactFailed { .. } => Reply, "Answers NewContact.";
    Event::ContactReady { .. } => Reply, "Answers NewContact.";
    Event::StatusPosted { .. } => Reply, "Answers a status post.";
    Event::StatusFailed { .. } => Reply, "Answers a status post.";
    Event::SendRefused { .. } => Reply, "Returns the refused send to its sender.";
    Event::Info(..) => Reply, "A toast for an action; one with no request goes to every client.";
    Event::Error(..) => Reply, "A toast for an action; one with no request goes to every client.";

    // Local: produced inside the client.
    Event::LinkPreview { .. } => Local, "Answers FetchLinkPreview, a local fetch.", "link preview";
    Event::Picked { .. } => Local, "File picker.";
    Event::StickerPicture { .. } => Local, "Sticker maker's picker.";
    Event::ChatSoundPicked { .. } => Local, "File picker.";
    Event::DownloadFolderPicked(..) => Local, "Folder picker.";
    Event::WallpaperImagePicked(..) => Local, "File picker.";
    Event::NotificationSoundPicked { .. } => Local, "File picker.";
    Event::NewGroupPicture(..) => Local, "File picker and crop.";
    Event::StatusImagePicked { .. } => Local, "File picker.";
    Event::PicturePreviewReady { .. } => Local, "Picture editing.";
    Event::PictureInspected { .. } => Local, "Picture editing.";
    Event::PictureEdited { .. } => Local, "Picture editing.";
    Event::ClipboardImage(..) => Local, "Clipboard.";
    Event::Gifs { .. } => Local, "GIF search runs in the client.", "GIF search";
    Event::GifAnimated { .. } => Local, "GIF tile preview in the local cache.", "GIF search";
    Event::ChatExportProgress { .. } => Local, "Local export.", "export";
    Event::ChatExportFinished { .. } => Local, "Local export.", "export";
    Event::StorageStats { .. } => Local, "The client's own media cache.";
    Event::CallDevices(..) => Local, "The client's devices.";
    Event::CallVideo { .. } => Local, "Frames decoded and captured on the client (ADR-010).";
    Event::UpdateAvailable { .. } => Local, "App updates.";
    #[cfg(feature = "gui")]
    Event::UpdateSupport(..) => Local, "App updates.";
    Event::UpdateProgress { .. } => Local, "App updates.";
    #[cfg(feature = "gui")]
    Event::UpdateDownloaded(..) => Local, "App updates.";
    Event::UpdateInstalling(..) => Local, "App updates.";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::backend::LinkStatus;

    const TABLE: &str = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/design/remote/plan/phase-1-classification.md"
    );
    const BEGIN: &str = "<!-- generated by remote::classify::tests, do not edit by hand -->\n";
    const END: &str = "<!-- end of generated table -->\n";

    fn count<C: PartialEq + Copy>(rows: &[Row<C>], class: C) -> usize {
        rows.iter().filter(|row| row.class == class).count()
    }

    fn rows<C: std::fmt::Debug>(out: &mut String, heading: &str, rows: &[Row<C>]) {
        out.push_str(&format!(
            "\n## {heading}\n\n| Variant | Class | Reason | Decision |\n| --- | --- | --- | --- |\n"
        ));
        for row in rows {
            out.push_str(&format!(
                "| `{}` | {:?} | {} | {} |\n",
                row.variant,
                row.class,
                row.reason,
                row.decision.unwrap_or("")
            ));
        }
    }

    /// The table as the design folder keeps it, built from [`COMMANDS`] and
    /// [`EVENTS`].
    fn table() -> String {
        let mut out = String::from(BEGIN);
        out.push_str("\n| Class | Count |\n| --- | --- |\n");
        for class in [
            CommandClass::Action,
            CommandClass::Query,
            CommandClass::Local,
            CommandClass::Internal,
        ] {
            out.push_str(&format!(
                "| Command {class:?} | {} |\n",
                count(COMMANDS, class)
            ));
        }
        out.push_str(&format!("| Commands | {} |\n", COMMANDS.len()));
        for class in [EventClass::Broadcast, EventClass::Reply, EventClass::Local] {
            out.push_str(&format!("| Event {class:?} | {} |\n", count(EVENTS, class)));
        }
        out.push_str(&format!("| Events | {} |\n", EVENTS.len()));
        rows(&mut out, "Commands", COMMANDS);
        rows(&mut out, "Events", EVENTS);
        out.push('\n');
        out.push_str(END);
        out
    }

    /// The committed table matches the code. Run with
    /// `ZAPFAST_BLESS_CLASSIFICATION=1` to rewrite it after a change.
    #[test]
    fn table_matches_the_design_folder() {
        let generated = table();
        let document = std::fs::read_to_string(TABLE).expect("the classification table exists");
        let (Some(start), Some(end)) = (document.find(BEGIN), document.find(END)) else {
            panic!("the classification table has no generated section");
        };
        let committed = &document[start..end + END.len()];
        if committed == generated {
            return;
        }
        if std::env::var_os("ZAPFAST_BLESS_CLASSIFICATION").is_some() {
            let rewritten = format!(
                "{}{generated}{}",
                &document[..start],
                &document[end + END.len()..]
            );
            std::fs::write(TABLE, rewritten).expect("the classification table is writable");
            return;
        }
        panic!(
            "the classification table is out of date; rerun with ZAPFAST_BLESS_CLASSIFICATION=1\n{generated}"
        );
    }

    #[test]
    fn rows_are_named_once_and_explained() {
        for rows in [
            COMMANDS.iter().map(|row| row.variant).collect::<Vec<_>>(),
            EVENTS.iter().map(|row| row.variant).collect(),
        ] {
            let unique: std::collections::HashSet<_> = rows.iter().collect();
            assert_eq!(unique.len(), rows.len());
        }
        let texts = COMMANDS
            .iter()
            .map(|row| (row.reason, row.decision))
            .chain(EVENTS.iter().map(|row| (row.reason, row.decision)));
        for (reason, decision) in texts {
            assert!(!reason.trim().is_empty());
            for text in std::iter::once(reason).chain(decision) {
                assert!(!text.contains('|'), "{text}");
                assert!(!text.contains('\u{2014}'), "{text}");
            }
        }
    }

    #[test]
    fn commands_spot_checks() {
        let chat = || "123@s.whatsapp.net".to_owned();
        let cases = [
            (
                Command::SendText {
                    chat: chat(),
                    text: "hi".into(),
                    quoting: None,
                    mentions: Vec::new(),
                    preview: None,
                },
                CommandClass::Action,
            ),
            (Command::SetOnline(true), CommandClass::Action),
            (
                Command::Composing {
                    chat: chat(),
                    composing: true,
                },
                CommandClass::Action,
            ),
            (
                Command::MarkRead {
                    chat: chat(),
                    receipts: true,
                },
                CommandClass::Action,
            ),
            (Command::AnswerCall, CommandClass::Action),
            (
                Command::LoadChat {
                    chat: chat(),
                    before: None,
                },
                CommandClass::Query,
            ),
            (
                Command::SearchMessages { query: "x".into() },
                CommandClass::Query,
            ),
            (Command::LoadStarred, CommandClass::Query),
            (Command::CancelChatExport, CommandClass::Local),
            (Command::SetCallMicrophone(None), CommandClass::Local),
            (Command::StartOverArchive, CommandClass::Local),
            (Command::Shutdown, CommandClass::Local),
            (
                Command::Sent {
                    chat: chat(),
                    id: "id".into(),
                    error: None,
                },
                CommandClass::Internal,
            ),
            (Command::Relink, CommandClass::Internal),
        ];
        for (command, class) in cases {
            assert_eq!(command_class(&command), class, "{command:?}");
        }
    }

    #[test]
    fn events_spot_checks() {
        let cases = [
            (Event::Link(LinkStatus::Connected), EventClass::Broadcast),
            (Event::Chats(Vec::new()), EventClass::Broadcast),
            (
                Event::Typing {
                    chat: "123@s.whatsapp.net".into(),
                    sender: "123@s.whatsapp.net".into(),
                    activity: None,
                },
                EventClass::Broadcast,
            ),
            (Event::AccountRemoved, EventClass::Broadcast),
            (
                Event::SearchHits {
                    query: "x".into(),
                    messages: Vec::new(),
                },
                EventClass::Reply,
            ),
            (
                Event::InvitePreview {
                    code: "code".into(),
                    result: Err("no".into()),
                },
                EventClass::Reply,
            ),
            (Event::Error("no".into()), EventClass::Reply),
            (
                Event::Picked {
                    chat: "123@s.whatsapp.net".into(),
                    paths: Vec::new(),
                    documents: false,
                },
                EventClass::Local,
            ),
            (
                Event::UpdateProgress {
                    received: 1,
                    total: 2,
                },
                EventClass::Local,
            ),
        ];
        for (event, class) in cases {
            assert_eq!(event_class(&event), class, "{event:?}");
        }
    }
}
