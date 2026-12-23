//! One account's call as the desktops connected see it (ADR-010, step 6.2):
//! which desktop a call belongs to, and who hears of it.
//!
//! The rules:
//!
//! - An offer rings on every connection. The first `AnswerCall` binds the
//!   call to the connection it came from, before the worker has even begun
//!   to answer; the others hear at once that it was answered on another
//!   device, and stop ringing. From then on only that connection hears of
//!   the call and may act on it.
//! - While it rings unbound, a `DeclineCall` from any connection declines
//!   it for all.
//! - A call a connection places belongs to that connection from the start,
//!   refusals included, and the others never hear of it.
//! - A request about a call that belongs to another connection, or that is
//!   over, is refused ([`RequestFailure::CallNotYours`]) and never reaches
//!   the worker. Muting and the camera need a call that is one's own.
//! - When the connection a call belongs to goes away, the call is hung up,
//!   placed or not, and the worker files it. One whose media still comes
//!   over QUIC is kept for a few seconds
//!   ([`GRACE`](crate::remote::media::GRACE)), in which the same device can
//!   go on with it on another connection ([`Calls::rejoin`]). Nobody else
//!   takes it over. A call that only rings stays ringing: it may still be
//!   answered elsewhere.
//!
//! Numbers: a call's generation counts calls in one process, so two
//! desktops' numbers, and the server's, are the same small integers for
//! different calls. The worker therefore only ever sees numbers of this
//! process: [`Calls::place`] takes one here for a call a desktop places. On
//! the wire a call is a [`CallName`], either the server's number or, to the
//! desktop that placed it, that desktop's own; a desktop turns the server's
//! into one of its own as it hears it (`client/calls.rs`).
//!
//! Nothing here starts, answers or ends a call that no person asked for,
//! except ending one whose person is gone.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use super::ConnectionId;
use crate::backend::Command;
use crate::calls::{CallOutcome, CallPhase, CallRequest, next_generation};
use crate::model::CallDirection;
use crate::remote::wire::{Action, Broadcast, CallName, CallState, RequestFailure};

/// Who hears of a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Hears {
    Everyone,
    Only(ConnectionId),
    /// Every connection but this one.
    AllBut(ConnectionId),
}

/// What a request about a call leads to.
#[derive(Debug)]
pub struct Granted {
    /// What the worker is told.
    pub command: Command,
    /// What the other connections hear at once.
    pub told: Option<(Hears, CallState)>,
}

/// The connection a call belongs to.
#[derive(Clone, Copy, Debug)]
struct Owner {
    connection: ConnectionId,
    /// The desktop's own number for a call it placed.
    placed: Option<u64>,
}

/// The call that is up or ringing.
#[derive(Debug)]
struct Current {
    number: u64,
    owner: Option<Owner>,
    /// Someone declined it, and the worker has not said so yet.
    declined: bool,
    /// As the worker last said it, with the server's number.
    state: CallState,
}

/// A call a connection asked for, of which the worker has said nothing yet.
#[derive(Debug)]
struct Placing {
    owner: Owner,
    cancel: Arc<AtomicBool>,
}

/// One account's calls.
#[derive(Debug, Default)]
pub struct Calls {
    current: Option<Current>,
    placing: BTreeMap<u64, Placing>,
}

/// The request about a call that `action` makes, and the call it names.
pub fn request_of(action: &Action) -> Option<(Option<CallName>, CallRequest)> {
    Some(match action {
        Action::AnswerCall { call } => (*call, CallRequest::Answer),
        Action::DeclineCall { call } => (*call, CallRequest::Decline),
        Action::HangupCall { call } => (*call, CallRequest::Hangup),
        Action::SetCallMuted { call, muted } => (*call, CallRequest::Mute(*muted)),
        Action::SetCallCamera { call, on } => (*call, CallRequest::Camera(*on)),
        _ => return None,
    })
}

impl Owner {
    /// The call's name as its owner knows it.
    fn name(&self, number: u64) -> CallName {
        self.placed
            .map_or(CallName::Server(number), CallName::Desktop)
    }
}

impl Calls {
    /// `connection` places a call it knows as `generation`. Returns the
    /// number the worker is to know it by.
    pub fn place(
        &mut self,
        connection: ConnectionId,
        generation: u64,
        cancel: Arc<AtomicBool>,
    ) -> u64 {
        let number = next_generation();
        self.placing.insert(
            number,
            Placing {
                owner: Owner {
                    connection,
                    placed: Some(generation),
                },
                cancel,
            },
        );
        number
    }

    /// The worker says where a call is. Returns who hears it, and as what;
    /// `None` for a call whose desktop is gone.
    pub fn update(&mut self, state: CallState) -> Option<(Hears, CallState)> {
        let CallName::Server(number) = state.call else {
            return None;
        };
        let live = state.phase.is_live();
        let owner = match (&self.current, self.placing.remove(&number)) {
            (_, Some(placing)) => Some(placing.owner),
            (Some(current), None) if current.number == number => current.owner,
            // A call placed here that nobody is waiting for any more.
            (_, None) if state.direction == CallDirection::Outgoing => return None,
            _ => None,
        };
        let heard = address(&state, number, owner);
        if live {
            let declined = self
                .current
                .as_ref()
                .is_some_and(|current| current.number == number && current.declined);
            self.current = Some(Current {
                number,
                owner,
                declined,
                state,
            });
        } else if self
            .current
            .as_ref()
            .is_some_and(|current| current.number == number)
        {
            self.current = None;
        }
        Some(heard)
    }

    /// `connection` asks something of the call it names.
    pub fn request(
        &mut self,
        connection: ConnectionId,
        name: Option<CallName>,
        request: CallRequest,
    ) -> Result<Granted, RequestFailure> {
        let refused = Err(RequestFailure::CallNotYours);
        let Some(name) = name else {
            return refused;
        };
        // A call still being placed can only be given up.
        if let CallName::Desktop(generation) = name
            && let Some((number, placing)) = self.placing.iter().find(|(_, placing)| {
                placing.owner.connection == connection && placing.owner.placed == Some(generation)
            })
        {
            if !matches!(request, CallRequest::Hangup | CallRequest::Decline) {
                return refused;
            }
            placing.cancel.store(true, Ordering::SeqCst);
            return Ok(granted(*number, CallRequest::Hangup));
        }
        let Some(current) = self.current.as_mut() else {
            return refused;
        };
        let number = current.number;
        match current.owner {
            Some(owner) => {
                if owner.connection != connection || owner.name(number) != name {
                    return refused;
                }
                Ok(granted(number, request))
            }
            None if current.declined || name != CallName::Server(number) => refused,
            None => match request {
                CallRequest::Answer => {
                    current.owner = Some(Owner {
                        connection,
                        placed: None,
                    });
                    let elsewhere = CallState {
                        phase: CallPhase::Failed,
                        outcome: Some(CallOutcome::AnsweredElsewhere),
                        ..current.state.clone()
                    };
                    Ok(Granted {
                        told: Some((Hears::AllBut(connection), elsewhere)),
                        ..granted(number, request)
                    })
                }
                CallRequest::Decline | CallRequest::Hangup => {
                    current.declined = true;
                    Ok(granted(number, CallRequest::Decline))
                }
                CallRequest::Mute(_) | CallRequest::Camera(_) => refused,
            },
        }
    }

    /// A state replay for `connection`: a call that belongs to another
    /// connection is not in it, and its own goes by the name it knows.
    pub fn replay(&self, connection: ConnectionId, bodies: &mut Vec<Broadcast>) {
        bodies.retain_mut(|body| {
            let Broadcast::Call(state) = body else {
                return true;
            };
            let CallName::Server(number) = state.call else {
                return false;
            };
            let owner = match (&self.current, self.placing.get(&number)) {
                (_, Some(placing)) => Some(placing.owner),
                (Some(current), None) if current.number == number => current.owner,
                // Over since, or its desktop is gone.
                _ => return false,
            };
            match address(state, number, owner) {
                (Hears::Only(only), _) if only != connection => false,
                (_, addressed) => {
                    **state = addressed;
                    true
                }
            }
        });
    }

    /// `connection` is gone: what it placed is given up and the call it was
    /// on is hung up, except those in `kept`, which wait for their device.
    /// Returns what the worker is told.
    pub fn forget(&mut self, connection: ConnectionId, kept: &[u64]) -> Vec<Command> {
        let mut commands = Vec::new();
        self.placing.retain(|number, placing| {
            if placing.owner.connection != connection || kept.contains(number) {
                return true;
            }
            placing.cancel.store(true, Ordering::SeqCst);
            commands.push(granted(*number, CallRequest::Hangup).command);
            false
        });
        if let Some(current) = &self.current
            && !kept.contains(&current.number)
            && current
                .owner
                .is_some_and(|owner| owner.connection == connection)
        {
            commands.push(granted(current.number, CallRequest::Hangup).command);
        }
        commands
    }

    /// The device of the call `number` goes on with it on `to`, after it was
    /// on `from`. `false` if there is no such call.
    pub fn rejoin(&mut self, number: u64, from: ConnectionId, to: ConnectionId) -> bool {
        let owner = match self.placing.get_mut(&number) {
            Some(placing) => Some(&mut placing.owner),
            None => self
                .current
                .as_mut()
                .filter(|current| current.number == number)
                .and_then(|current| current.owner.as_mut()),
        };
        match owner.filter(|owner| owner.connection == from) {
            Some(owner) => {
                owner.connection = to;
                true
            }
            None => false,
        }
    }

    /// Where the call `number` is, as its connection is to hear it.
    pub fn state(&self, number: u64) -> Option<CallState> {
        let current = self
            .current
            .as_ref()
            .filter(|current| current.number == number)?;
        Some(address(&current.state, number, current.owner).1)
    }

    /// The connection the call `number` belongs to, which its media goes to.
    pub fn owner(&self, number: u64) -> Option<ConnectionId> {
        self.owner_name(number).map(|(connection, _)| connection)
    }

    /// The connection the call `number` belongs to, and the name the call
    /// has there.
    pub fn owner_name(&self, number: u64) -> Option<(ConnectionId, CallName)> {
        let owner = match self.placing.get(&number) {
            Some(placing) => placing.owner,
            None => self
                .current
                .as_ref()
                .filter(|current| current.number == number)
                .and_then(|current| current.owner)?,
        };
        Some((owner.connection, owner.name(number)))
    }
}

fn granted(generation: u64, request: CallRequest) -> Granted {
    Granted {
        command: Command::OnCall {
            generation,
            request,
        },
        told: None,
    }
}

/// Who hears `state` of the call `number`, and under which name.
fn address(state: &CallState, number: u64, owner: Option<Owner>) -> (Hears, CallState) {
    match owner {
        None => (Hears::Everyone, state.clone()),
        Some(owner) => (
            Hears::Only(owner.connection),
            CallState {
                call: owner.name(number),
                ..state.clone()
            },
        ),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const A: ConnectionId = ConnectionId(1);
    const B: ConnectionId = ConnectionId(2);
    const C: ConnectionId = ConnectionId(3);
    const D: ConnectionId = ConnectionId(4);

    fn state(number: u64, direction: CallDirection, phase: CallPhase) -> CallState {
        CallState {
            call: CallName::Server(number),
            chat: "15550002222@s.whatsapp.net".into(),
            direction,
            video: false,
            phase,
            active_for_ms: None,
            muted: false,
            camera_on: false,
            remote_video: false,
            video_requested: false,
            outcome: None,
            peer_audio: None,
            group: None,
        }
    }

    fn incoming(number: u64, phase: CallPhase) -> CallState {
        state(number, CallDirection::Incoming, phase)
    }

    fn outgoing(number: u64, phase: CallPhase) -> CallState {
        state(number, CallDirection::Outgoing, phase)
    }

    /// What the worker is told, by number and request.
    fn told(command: &Command) -> (u64, CallRequest) {
        let Command::OnCall {
            generation,
            request,
        } = command
        else {
            panic!("a call request, not {command:?}");
        };
        (*generation, *request)
    }

    #[test]
    fn the_first_answer_wins_and_the_others_stop_ringing() {
        let mut calls = Calls::default();
        let (hears, _) = calls.update(incoming(5, CallPhase::Incoming)).unwrap();
        assert_eq!(hears, Hears::Everyone);
        let name = Some(CallName::Server(5));
        // Nothing but answering or declining is anyone's before that.
        assert!(calls.request(A, name, CallRequest::Mute(true)).is_err());
        assert!(calls.request(A, None, CallRequest::Answer).is_err());

        let won = calls.request(B, name, CallRequest::Answer).unwrap();
        assert_eq!(told(&won.command), (5, CallRequest::Answer));
        let (hears, elsewhere) = won.told.unwrap();
        assert_eq!(hears, Hears::AllBut(B));
        assert_eq!(elsewhere.outcome, Some(CallOutcome::AnsweredElsewhere));
        assert!(!elsewhere.phase.is_live());
        assert_eq!(calls.owner(5), Some(B));

        for request in [
            CallRequest::Answer,
            CallRequest::Decline,
            CallRequest::Hangup,
            CallRequest::Mute(true),
            CallRequest::Camera(true),
        ] {
            assert_eq!(
                calls.request(A, name, request).unwrap_err(),
                RequestFailure::CallNotYours
            );
            assert_eq!(
                told(&calls.request(B, name, request).unwrap().command),
                (5, request)
            );
        }
        let (hears, _) = calls.update(incoming(5, CallPhase::Active)).unwrap();
        assert_eq!(hears, Hears::Only(B));
        let (hears, _) = calls.update(incoming(5, CallPhase::Ended)).unwrap();
        assert_eq!(hears, Hears::Only(B));
        assert!(calls.request(B, name, CallRequest::Hangup).is_err());
    }

    #[test]
    fn a_decline_from_anyone_declines_for_all() {
        let mut calls = Calls::default();
        calls.update(incoming(5, CallPhase::Incoming));
        let declined = calls
            .request(A, Some(CallName::Server(5)), CallRequest::Decline)
            .unwrap();
        assert_eq!(told(&declined.command), (5, CallRequest::Decline));
        assert!(
            calls
                .request(B, Some(CallName::Server(5)), CallRequest::Answer)
                .is_err(),
            "declined is declined"
        );
        let (hears, _) = calls.update(incoming(5, CallPhase::Ended)).unwrap();
        assert_eq!(hears, Hears::Everyone);
    }

    #[test]
    fn a_placed_call_is_its_desktops_alone_under_its_own_number() {
        let mut calls = Calls::default();
        // Both desktops count their calls from one.
        let first = calls.place(A, 1, Arc::default());
        let second = calls.place(B, 1, Arc::default());
        assert_ne!(first, second);
        let (hears, heard) = calls.update(outgoing(first, CallPhase::Dialing)).unwrap();
        assert_eq!((hears, heard.call), (Hears::Only(A), CallName::Desktop(1)));
        // The worker has one call at a time: the second is refused, to B.
        let (hears, heard) = calls.update(outgoing(second, CallPhase::Failed)).unwrap();
        assert_eq!((hears, heard.call), (Hears::Only(B), CallName::Desktop(1)));

        // "Call 1" is A's own from A, and nothing from B.
        let name = Some(CallName::Desktop(1));
        assert!(calls.request(B, name, CallRequest::Hangup).is_err());
        assert!(
            calls
                .request(B, Some(CallName::Server(first)), CallRequest::Hangup)
                .is_err()
        );
        let hung_up = calls.request(A, name, CallRequest::Hangup).unwrap();
        assert_eq!(told(&hung_up.command), (first, CallRequest::Hangup));
    }

    #[test]
    fn a_call_goes_with_its_desktop() {
        let mut calls = Calls::default();
        calls.update(incoming(5, CallPhase::Incoming));
        assert!(
            calls.forget(A, &[]).is_empty(),
            "a ringing call is nobody's"
        );
        calls
            .request(B, Some(CallName::Server(5)), CallRequest::Answer)
            .unwrap();
        assert!(calls.forget(A, &[]).is_empty());
        let commands = calls.forget(B, &[]);
        assert_eq!(commands.len(), 1);
        assert_eq!(told(&commands[0]), (5, CallRequest::Hangup));
        // Until the worker is done with it, it is still nobody else's.
        assert!(
            calls
                .request(A, Some(CallName::Server(5)), CallRequest::Answer)
                .is_err()
        );
        calls.update(incoming(5, CallPhase::Ended));

        // One not placed yet is given up, and its end is nobody's news.
        let cancel = Arc::new(AtomicBool::new(false));
        let number = calls.place(A, 9, cancel.clone());
        let commands = calls.forget(A, &[]);
        assert_eq!(told(&commands[0]), (number, CallRequest::Hangup));
        assert!(cancel.load(Ordering::SeqCst));
        assert!(calls.update(outgoing(number, CallPhase::Failed)).is_none());
        assert!(calls.update(outgoing(number, CallPhase::Dialing)).is_none());
    }

    #[test]
    fn a_call_that_is_kept_goes_on_with_its_own_connection_only() {
        let mut calls = Calls::default();
        let number = calls.place(A, 1, Arc::default());
        assert!(calls.forget(A, &[number]).is_empty(), "kept while placed");
        assert!(!calls.rejoin(number, B, B), "it was never B's");
        assert!(calls.rejoin(number, A, C));
        assert!(calls.state(number).is_none(), "nothing said of it yet");
        calls.update(outgoing(number, CallPhase::Active));
        assert_eq!(calls.owner(number), Some(C));

        assert!(calls.forget(C, &[number]).is_empty());
        let name = Some(CallName::Desktop(1));
        for connection in [B, D] {
            assert!(
                calls
                    .request(connection, name, CallRequest::Hangup)
                    .is_err()
            );
        }
        assert!(calls.rejoin(number, C, D));
        assert_eq!(calls.state(number).unwrap().call, CallName::Desktop(1));
        let hung_up = calls.request(D, name, CallRequest::Hangup).unwrap();
        assert_eq!(told(&hung_up.command), (number, CallRequest::Hangup));
        assert_eq!(calls.forget(D, &[]).len(), 1);
        calls.update(outgoing(number, CallPhase::Ended));
        assert!(!calls.rejoin(number, D, A), "over");
    }

    #[test]
    fn a_replay_carries_a_call_only_to_whom_it_concerns() {
        let replay = |calls: &Calls, connection, state: &CallState| {
            let mut bodies = vec![
                Broadcast::Syncing(false),
                Broadcast::Call(Box::new(state.clone())),
            ];
            calls.replay(connection, &mut bodies);
            assert!(matches!(bodies[0], Broadcast::Syncing(false)));
            bodies.pop().and_then(|body| match body {
                Broadcast::Call(state) => Some(state.call),
                _ => None,
            })
        };
        let mut calls = Calls::default();
        let ringing = incoming(5, CallPhase::Incoming);
        assert_eq!(replay(&calls, A, &ringing), None, "over since");
        calls.update(ringing.clone());
        assert_eq!(replay(&calls, A, &ringing), Some(CallName::Server(5)));
        calls
            .request(B, Some(CallName::Server(5)), CallRequest::Answer)
            .unwrap();
        assert_eq!(replay(&calls, A, &ringing), None);
        assert_eq!(replay(&calls, B, &ringing), Some(CallName::Server(5)));
    }
}
