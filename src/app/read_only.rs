//! A server account while it is read-only (ADR-009, Phase 5 step 5.6): its
//! server out of reach, or this computer still catching up with it.
//!
//! The window reads it from [`App::server_down`]: one banner says why, the
//! composer gives way to a line saying when sending is back, and the views
//! that wait for a connection (`App::is_connected`) are off. What a person
//! still reaches that would send (a menu's Star, Pin or Delete, a call
//! button, the group's settings) is refused here, before the window
//! changes anything, with the same one message the link gives anything
//! that gets past it ([`Words::ServerReadOnly`]). Nothing is queued.
//! Reading, searching, the media this computer has, and everything local
//! keep working.
//!
//! [`Words::ServerReadOnly`]: crate::util::Words::ServerReadOnly

use super::App;
use crate::model::Action;
use crate::util::{Words, words};

/// Whether `action` would make the account send something to WhatsApp, or
/// change what its server keeps.
pub(super) fn sends(action: &Action) -> bool {
    matches!(
        action,
        Action::SetBlocked { .. }
            | Action::StartCall(_)
            | Action::StartVideoCall(_)
            | Action::PostStatusText { .. }
            | Action::PostStatusImage { .. }
            | Action::SendText { .. }
            | Action::SendLocation { .. }
            | Action::ReplyInteractive { .. }
            | Action::CreatePoll { .. }
            | Action::VotePoll { .. }
            | Action::MarkUnread(_)
            | Action::ReloadHistory { .. }
            | Action::StartRecording
            | Action::SendRecording
            | Action::JoinCallLink { .. }
            | Action::ConfirmForward
            | Action::Edit(_)
            | Action::DeleteForEveryone { .. }
            | Action::DeleteForMe { .. }
            | Action::SetStar { .. }
            | Action::SendFiles(_)
            | Action::OpenReactionPicker { .. }
            | Action::SendSticker(_)
            | Action::SaveSticker(_)
            | Action::ForgetSticker(_)
            | Action::RemoveRecentSticker(_)
            | Action::SaveContact { .. }
            | Action::NewContact { .. }
            | Action::SendGif(_)
            | Action::React { .. }
            | Action::SetArchived(..)
            | Action::LeaveGroup { .. }
            | Action::DeleteChat(_)
            | Action::ClearChat(_)
            | Action::SetPinned(..)
            | Action::SetMessagePinned { .. }
            | Action::SetFavorite(..)
            | Action::JoinCommunitySubgroup { .. }
            | Action::SetChatLabels { .. }
            | Action::CreateLabel { .. }
            | Action::UpdateLabel { .. }
            | Action::DeleteLabel(_)
            | Action::MuteAllChannels(_)
            | Action::CreateGroup
            | Action::FetchInviteLink(_)
            | Action::ResetInviteLink(_)
            | Action::AddGroupMembers
            | Action::SetGroupPermission { .. }
            | Action::ChangeGroupMember { .. }
            | Action::SetAccountPrivacy { .. }
            | Action::SetChatVoiceSpeed { .. }
            | Action::SetDisappearingTimer { .. }
            | Action::SetProfile { .. }
            | Action::PickProfilePicture
            | Action::SetGroupName { .. }
            | Action::SetGroupDescription { .. }
            | Action::PickGroupPicture(_)
            | Action::RemoveGroupPicture(_)
            | Action::PairWithPhone(_)
            | Action::Unlink
            | Action::UnlinkRemoteAccount(_)
            | Action::SetMuted(..)
            | Action::SetLocked(..)
            | Action::SendPending { .. }
    )
}

impl App {
    /// Refuses `action` while the account on screen is read-only and the
    /// action would send: the one message says so. Whether it was refused.
    pub(super) fn refused_while_read_only(&mut self, action: &Action) -> bool {
        if !sends(action) || !self.server_down() {
            return false;
        }
        log::debug!("an action was refused: the account is read-only");
        self.toast_error(words(self.locale, Words::ServerReadOnly));
        true
    }
}
