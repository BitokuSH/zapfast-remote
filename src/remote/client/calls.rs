//! Which call a remote account is on, by this desktop's own numbers (ADR-010,
//! step 6.2).
//!
//! A call's generation counts the calls of one process, and the window
//! compares them across all its accounts to tell a newer call from an older
//! one. A server's numbers mean nothing here, so each call the server tells
//! of by its own number ([`CallName::Server`]) gets one from
//! [`next_generation`] the first time it is heard; one placed here keeps the
//! number the window gave it. A request about a call goes out with the name
//! the server knows, which the window never sees.
//!
//! When the connection goes away the server hangs up a call of ours, and
//! this desktop can hear nothing more of any: the call the window shows ends
//! here ([`Calls::lost`]), unless its media still comes and it is asked back
//! on the next connection. One that still rings on the server comes back
//! with the next connection's state, as a call of its own.

use std::collections::{BTreeMap, HashMap};

use super::RequestId;
use crate::calls::{CallOutcome, CallPhase, next_generation};
use crate::model::CallDirection;
use crate::remote::wire::{Action, CallName, CallState, RemoteAccountId, RequestBody};

/// How many of a server's calls keep their number here. An account has one
/// at a time, and a few that ring on the phone only.
const REMEMBERED: usize = 16;

/// Every remote account's calls on one link.
#[derive(Default)]
pub(super) struct Calls {
    accounts: HashMap<RemoteAccountId, AccountCalls>,
}

#[derive(Default)]
struct AccountCalls {
    /// The numbers here of the server's calls.
    numbers: BTreeMap<u64, u64>,
    /// The call the window shows, as the server names it and as it was last
    /// told.
    shown: Option<(CallName, CallState)>,
    /// The request that placed it, until the server says a word about it.
    placed_by: Option<RequestId>,
    /// The call this desktop ended by itself, of which the window hears no
    /// more.
    cut: Option<CallName>,
}

/// The call a request asks for, not placed: the window's answer when the
/// request never reaches a worker.
pub(super) fn not_placed(chat: String, video: bool, generation: u64, link: bool) -> CallState {
    CallState {
        phase: CallPhase::Failed,
        outcome: Some(CallOutcome::Failed),
        ..placing(chat, video, generation, link)
    }
}

fn placing(chat: String, video: bool, generation: u64, link: bool) -> CallState {
    CallState {
        call: CallName::Desktop(generation),
        group: link.then(|| crate::calls::GroupCall {
            link: true,
            ..Default::default()
        }),
        chat,
        direction: CallDirection::Outgoing,
        video,
        phase: CallPhase::Placing,
        active_for_ms: None,
        muted: false,
        camera_on: false,
        remote_video: false,
        video_requested: false,
        outcome: None,
        peer_audio: None,
    }
}

/// The end this desktop gives a call it can hear nothing more of.
fn cut_off(mut state: CallState) -> CallState {
    if state.phase == CallPhase::Placing {
        state.phase = CallPhase::Failed;
        state.outcome = Some(CallOutcome::Failed);
        return state;
    }
    state.phase = if state.phase == CallPhase::Active {
        CallPhase::Ended
    } else {
        CallPhase::Failed
    };
    state.outcome = Some(CallOutcome::ConnectionLost);
    state
}

impl Calls {
    /// The server says where a call is; `phone_only` for one that rings on
    /// the phone alone. Gives it this desktop's number. `false` when the
    /// window is not to hear it: the call ended here already.
    pub(super) fn heard(
        &mut self,
        account: &RemoteAccountId,
        state: &mut CallState,
        phone_only: bool,
    ) -> bool {
        let calls = self.accounts.entry(account.clone()).or_default();
        let name = state.call;
        let live = state.phase.is_live();
        if let CallName::Server(number) = name {
            let here = match calls.numbers.remove(&number) {
                Some(here) => here,
                None => next_generation(),
            };
            if live {
                calls.numbers.insert(number, here);
                if calls.numbers.len() > REMEMBERED {
                    calls.numbers.pop_first();
                }
            }
            state.call = CallName::Desktop(here);
        }
        if phone_only {
            return true;
        }
        if calls.cut == Some(name) {
            return false;
        }
        if live {
            calls.shown = Some((name, state.clone()));
            calls.placed_by = None;
        } else if calls
            .shown
            .as_ref()
            .is_some_and(|(shown, _)| *shown == name)
        {
            calls.shown = None;
            calls.placed_by = None;
        }
        true
    }

    /// The server's name for the call the window shows, and whether that has
    /// video.
    pub(super) fn shown(&self, account: &RemoteAccountId) -> Option<(CallName, bool)> {
        let (name, state) = self.accounts.get(account)?.shown.as_ref()?;
        Some((*name, state.video))
    }

    /// Ends the call the window shows here, since the server cannot be heard
    /// on it: its end, for the window.
    pub(super) fn cut(&mut self, account: &RemoteAccountId) -> Option<CallState> {
        let calls = self.accounts.get_mut(account)?;
        let (name, state) = calls.shown.take()?;
        calls.placed_by = None;
        calls.cut = Some(name);
        Some(cut_off(state))
    }

    /// A request goes out as `id`: one about a call is given the name of the
    /// call the window shows, and one that places a call is remembered.
    pub(super) fn sending(
        &mut self,
        account: &RemoteAccountId,
        id: RequestId,
        body: &mut RequestBody,
    ) {
        let RequestBody::Action(action) = body else {
            return;
        };
        let state = match action {
            Action::StartCall {
                chat,
                video,
                generation,
            } => placing(chat.clone(), *video, *generation, false),
            Action::JoinCallLink {
                video, generation, ..
            } => placing(String::new(), *video, *generation, true),
            Action::AnswerCall { call }
            | Action::DeclineCall { call }
            | Action::HangupCall { call }
            | Action::SetCallMuted { call, .. }
            | Action::SetCallCamera { call, .. } => {
                *call = self
                    .accounts
                    .get(account)
                    .and_then(|calls| calls.shown.as_ref())
                    .map(|(name, _)| *name);
                return;
            }
            _ => return,
        };
        let calls = self.accounts.entry(account.clone()).or_default();
        // A call the server spoke of is the one it goes on with.
        if calls.shown.is_none() || calls.placed_by.is_some() {
            calls.shown = Some((state.call, state));
            calls.placed_by = Some(id);
        }
    }

    /// Request `id` was not run: the call it was to place, if it was one, for
    /// the window to take down.
    pub(super) fn refused(
        &mut self,
        account: &RemoteAccountId,
        id: RequestId,
    ) -> Option<CallState> {
        let calls = self.accounts.get_mut(account)?;
        calls.placed_by.take_if(|placed| *placed == id)?;
        calls.shown.take().map(|(_, state)| cut_off(state))
    }

    /// The person hung up a call while the server cannot be told: its end,
    /// for the window.
    pub(super) fn hung_up(&mut self, account: &RemoteAccountId) -> Option<CallState> {
        let mut state = self.cut(account)?;
        state.phase = CallPhase::Ended;
        state.outcome = None;
        Some(state)
    }

    /// The connection is gone: the calls the window shows, ended, except
    /// that of the account `kept`.
    pub(super) fn lost(
        &mut self,
        kept: Option<&RemoteAccountId>,
    ) -> Vec<(RemoteAccountId, CallState)> {
        let kept = kept.and_then(|account| self.accounts.remove_entry(account));
        let lost = self
            .accounts
            .drain()
            .filter_map(|(account, calls)| calls.shown.map(|(_, state)| (account, cut_off(state))))
            .collect();
        self.accounts.extend(kept);
        lost
    }

    pub(super) fn forget(&mut self, account: &RemoteAccountId) {
        self.accounts.remove(account);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn account(id: &str) -> RemoteAccountId {
        RemoteAccountId(id.into())
    }

    fn ringing(number: u64) -> CallState {
        CallState {
            call: CallName::Server(number),
            direction: CallDirection::Incoming,
            phase: CallPhase::Incoming,
            ..placing("15550002222@s.whatsapp.net".into(), false, 0, false)
        }
    }

    fn number(state: &CallState) -> u64 {
        let CallName::Desktop(number) = state.call else {
            panic!("a number of this desktop's");
        };
        number
    }

    fn answer(calls: &mut Calls, account: &RemoteAccountId) -> Option<CallName> {
        let mut body = RequestBody::Action(Action::AnswerCall { call: None });
        calls.sending(account, RequestId(1), &mut body);
        let RequestBody::Action(Action::AnswerCall { call }) = body else {
            unreachable!();
        };
        call
    }

    #[test]
    fn a_servers_calls_get_numbers_of_this_desktop_and_go_back_by_the_servers() {
        let mut calls = Calls::default();
        let (one, two) = (account("1"), account("2"));
        // Two servers' accounts could both name their call 3.
        let (mut first, mut second) = (ringing(3), ringing(3));
        calls.heard(&one, &mut first, false);
        calls.heard(&two, &mut second, false);
        assert!(number(&first) < number(&second), "in the order heard");
        let mut again = ringing(3);
        calls.heard(&one, &mut again, false);
        assert_eq!(number(&again), number(&first), "the same call");
        assert_eq!(answer(&mut calls, &one), Some(CallName::Server(3)));

        // One on the phone only takes a number, and not the call's place.
        let mut phone = ringing(4);
        calls.heard(&one, &mut phone, true);
        assert_ne!(number(&phone), number(&first));
        assert_eq!(answer(&mut calls, &one), Some(CallName::Server(3)));

        let mut ended = ringing(3);
        ended.phase = CallPhase::Ended;
        calls.heard(&one, &mut ended, false);
        assert_eq!(number(&ended), number(&first));
        assert_eq!(answer(&mut calls, &one), None, "no call to name");
        assert_eq!(answer(&mut calls, &two), Some(CallName::Server(3)));
    }

    #[test]
    fn a_call_placed_here_ends_when_its_request_or_the_connection_does() {
        let mut calls = Calls::default();
        let one = account("1");
        let place = |calls: &mut Calls, id, generation| {
            let mut body = RequestBody::Action(Action::StartCall {
                chat: "15550002222@s.whatsapp.net".into(),
                video: true,
                generation,
            });
            calls.sending(&one, RequestId(id), &mut body);
        };
        place(&mut calls, 7, 40);
        assert_eq!(answer(&mut calls, &one), Some(CallName::Desktop(40)));
        assert!(calls.refused(&one, RequestId(6)).is_none());
        let refused = calls.refused(&one, RequestId(7)).unwrap();
        assert_eq!(number(&refused), 40);
        assert_eq!(refused.outcome, Some(CallOutcome::Failed));

        place(&mut calls, 8, 41);
        let mut dialing = placing("15550002222@s.whatsapp.net".into(), true, 41, false);
        dialing.phase = CallPhase::Dialing;
        calls.heard(&one, &mut dialing, false);
        assert_eq!(number(&dialing), 41, "its own number");
        assert!(calls.refused(&one, RequestId(8)).is_none(), "it was placed");
        let lost = calls.lost(None);
        assert_eq!(lost.len(), 1);
        assert_eq!(number(&lost[0].1), 41);
        assert_eq!(lost[0].1.outcome, Some(CallOutcome::ConnectionLost));
        assert!(calls.lost(None).is_empty());
    }
}
