//! Calls on a server account from the desktops' side, over the TLS
//! listener: the window's own commands and events, with the worker played
//! by the test.

use super::*;
use crate::call_audio::fake;
use crate::calls::{CallOutcome, CallPhase, CallRequest, CallUpdate, next_generation};
use crate::model::CallDirection;

pub(super) fn server(calls: bool) -> Server {
    let fake = Arc::new(Fake::default());
    let config = HubConfig {
        calls,
        video_calls: calls,
        ..HubConfig::default()
    };
    Server::start_engine(&["1"], config, fake.clone(), fake)
}

/// A microphone that hears nothing and a speaker, for a call to open.
fn quiet_devices() -> (fake::Fixture, fake::Speaker) {
    fake::install(vec![0.0; 1600], 1, 16_000, (16_000, 1))
}

/// The next call the window hears of.
#[track_caller]
pub(super) fn call(backend: &Backend) -> CallUpdate {
    match event(backend, |event| matches!(event, Event::Call(_))) {
        Event::Call(update) => *update,
        _ => unreachable!(),
    }
}

/// The next thing asked of a call, past what is not about one.
pub(super) fn asked(server: &Server) -> (u64, CallRequest) {
    let command = server.command("1", |command| matches!(command, Command::OnCall { .. }));
    match command {
        Command::OnCall {
            generation,
            request,
        } => (generation, request),
        _ => unreachable!(),
    }
}

pub(super) fn worker_says(
    server: &Server,
    number: u64,
    direction: CallDirection,
    phase: CallPhase,
) {
    let mut update = CallUpdate::placing(number, CHAT.into(), false);
    update.direction = direction;
    update.phase = phase;
    server.emit("1", Event::Call(Box::new(update)));
}

pub(super) fn start_call(generation: u64) -> Command {
    Command::StartCall {
        chat: CHAT.into(),
        video: false,
        generation,
        cancel: Arc::new(AtomicBool::new(false)),
    }
}

#[test]
fn a_call_rings_on_both_desktops_until_one_answers() {
    let (_devices, _speaker) = quiet_devices();
    let server = server(true);
    let folders = (scratch(), scratch());
    let (_first_link, first) = desktop(&server, folders.0.path());
    let (second_link, second) = desktop(&server, folders.1.path());
    let ringing = next_generation();
    worker_says(
        &server,
        ringing,
        CallDirection::Incoming,
        CallPhase::Incoming,
    );
    let (here, there) = (call(&first), call(&second));
    assert_eq!(here.phase, CallPhase::Incoming);
    assert!(
        here.generation > ringing && there.generation > ringing,
        "numbers of the desktops' own"
    );

    second.send(Command::AnswerCall);
    assert_eq!(asked(&server), (ringing, CallRequest::Answer));
    let gone = call(&first);
    assert_eq!(gone.generation, here.generation);
    assert_eq!(gone.outcome, Some(CallOutcome::AnsweredElsewhere));
    // Too late: nothing is asked of the worker, and nothing is said.
    first.send(Command::AnswerCall);
    assert!(!hears(&first, |event| matches!(event, Event::Error(_))));

    worker_says(&server, ringing, CallDirection::Incoming, CallPhase::Active);
    let up = call(&second);
    assert_eq!(
        (up.generation, up.phase),
        (there.generation, CallPhase::Active)
    );
    second.send(Command::SetCallMuted(true));
    assert_eq!(asked(&server), (ringing, CallRequest::Mute(true)));
    second.send(Command::SetCallCamera(true));
    assert_eq!(asked(&server), (ringing, CallRequest::Camera(true)));

    // Its connection goes, and the call with it, on both ends.
    second_link.reconnect_now();
    assert_eq!(asked(&server), (ringing, CallRequest::Hangup));
    let over = call(&second);
    assert_eq!(over.generation, there.generation);
    assert!(!over.phase.is_live());
    assert_eq!(over.outcome, Some(CallOutcome::ConnectionLost));
}

#[test]
fn a_decline_on_one_desktop_ends_the_ring_on_both() {
    let server = server(true);
    let folders = (scratch(), scratch());
    let (_first_link, first) = desktop(&server, folders.0.path());
    let (_second_link, second) = desktop(&server, folders.1.path());
    let ringing = next_generation();
    worker_says(
        &server,
        ringing,
        CallDirection::Incoming,
        CallPhase::Incoming,
    );
    let (here, there) = (call(&first), call(&second));
    first.send(Command::DeclineCall);
    assert_eq!(asked(&server), (ringing, CallRequest::Decline));
    worker_says(&server, ringing, CallDirection::Incoming, CallPhase::Ended);
    for (backend, shown) in [(&first, here), (&second, there)] {
        let over = call(backend);
        assert_eq!(over.generation, shown.generation);
        assert!(!over.phase.is_live());
    }
}

#[test]
fn a_placed_call_keeps_the_windows_number() {
    let (_devices, _speaker) = quiet_devices();
    let server = server(true);
    let folders = (scratch(), scratch());
    let (_link, backend) = desktop(&server, folders.0.path());
    let (_other_link, other) = desktop(&server, folders.1.path());
    let generation = next_generation();
    backend.send(start_call(generation));
    let command = server.command("1", |command| matches!(command, Command::StartCall { .. }));
    let Command::StartCall {
        generation: number, ..
    } = command
    else {
        unreachable!();
    };
    assert_ne!(number, generation, "the server's own");
    worker_says(&server, number, CallDirection::Outgoing, CallPhase::Dialing);
    let dialing = call(&backend);
    assert_eq!(
        (dialing.generation, dialing.phase),
        (generation, CallPhase::Dialing)
    );
    assert!(!hears(&other, |event| matches!(event, Event::Call(_))));
    backend.send(Command::HangupCall);
    assert_eq!(asked(&server), (number, CallRequest::Hangup));

    // A link is joined the same way.
    worker_says(&server, number, CallDirection::Outgoing, CallPhase::Ended);
    call(&backend);
    let generation = next_generation();
    backend.send(Command::JoinCallLink {
        token: "fixture-token".into(),
        video: false,
        generation,
        cancel: Arc::new(AtomicBool::new(false)),
    });
    let command = server.command("1", |command| {
        matches!(command, Command::JoinCallLink { .. })
    });
    assert!(matches!(
        command,
        Command::JoinCallLink { token, .. } if token == "fixture-token"
    ));
}

/// A server that takes no calls refuses the request, and the window's call
/// does not stay "Connecting…".
#[test]
fn a_call_the_server_refuses_fails_in_the_window() {
    let (_devices, _speaker) = quiet_devices();
    let server = server(false);
    let folder = scratch();
    let (_link, backend) = desktop(&server, folder.path());
    let generation = next_generation();
    backend.send(start_call(generation));
    let refused = call(&backend);
    assert_eq!(refused.generation, generation);
    assert_eq!(refused.outcome, Some(CallOutcome::Failed));
}
