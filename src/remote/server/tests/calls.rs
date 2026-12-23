//! Calls through the hub: who a call rings for, whose it becomes, and what
//! the worker is told when its desktop goes. The worker's side of it is in
//! `backend/worker/calls.rs`.

use super::*;
use crate::calls::bridge::CallDesk;
use crate::calls::{CallOutcome, CallPhase, CallRequest, CallUpdate};
use crate::model::CallDirection;
use crate::remote::wire::{CallName, CallState};

const CALLER: &str = "15550002222@s.whatsapp.net";

fn hub() -> Harness {
    Harness::with_config(
        &["1"],
        HubConfig {
            calls: true,
            video_calls: true,
            ..HubConfig::default()
        },
    )
}

/// The worker's word on call `number`.
fn call(number: u64, direction: CallDirection, phase: CallPhase) -> Event {
    let mut update = CallUpdate::placing(number, CALLER.into(), false);
    update.direction = direction;
    update.phase = phase;
    Event::Call(Box::new(update))
}

fn ringing(number: u64) -> Event {
    call(number, CallDirection::Incoming, CallPhase::Incoming)
}

impl Harness {
    /// Whether the next word to the worker is that a desktop is there.
    async fn desk(&self) -> bool {
        match self.command("1").await {
            Command::CallDesk(CallDesk::Desktops(there)) => there.is_some(),
            other => panic!("where calls find their devices, not {other:?}"),
        }
    }

    async fn on_call(&self) -> (u64, CallRequest) {
        match self.command("1").await {
            Command::OnCall {
                generation,
                request,
            } => (generation, request),
            other => panic!("a call request, not {other:?}"),
        }
    }
}

impl Client {
    async fn call(&mut self) -> CallState {
        match self.notice().await {
            Broadcast::Call(state) => *state,
            other => panic!("a call, not {other:?}"),
        }
    }

    async fn refused(&mut self) {
        assert!(matches!(
            self.reply().await.body,
            ReplyBody::Failed(RequestFailure::CallNotYours)
        ));
    }

    async fn start_call(&mut self, generation: u64) {
        let action = Action::StartCall {
            chat: CALLER.into(),
            video: false,
            generation,
        };
        self.action(Some("1"), action).await;
    }
}

fn answer(number: u64) -> Action {
    Action::AnswerCall {
        call: Some(CallName::Server(number)),
    }
}

#[tokio::test]
async fn two_desktops_answer_at_once_and_one_has_the_call() {
    let hub = hub();
    let mut one = hub.client().await;
    let mut two = hub.client().await;
    assert!(hub.desk().await);
    hub.emit("1", ringing(5));
    for client in [&mut one, &mut two] {
        let state = client.call().await;
        assert_eq!(state.call, CallName::Server(5));
        assert_eq!(state.phase, CallPhase::Incoming);
    }

    one.action(Some("1"), answer(5)).await;
    two.action(Some("1"), answer(5)).await;
    assert_eq!(hub.on_call().await, (5, CallRequest::Answer));
    assert!(hub.no_command("1").await, "the worker answers once");

    // Which of the two frames the hub took first is the network's choice.
    let (mut won, mut lost) = (one, two);
    let first = tokio::select! {
        frame = won.frame() => (true, frame),
        frame = lost.frame() => (false, frame),
    };
    if first.0 {
        std::mem::swap(&mut won, &mut lost);
    }
    let Frame::Notice(notice) = first.1 else {
        panic!("how the call ended here");
    };
    let Broadcast::Call(ended) = notice.body else {
        panic!("a call");
    };
    assert_eq!(ended.call, CallName::Server(5));
    assert!(!ended.phase.is_live(), "it stops ringing");
    assert_eq!(ended.outcome, Some(CallOutcome::AnsweredElsewhere));
    lost.refused().await;

    // From here the call is the winner's alone.
    hub.emit("1", call(5, CallDirection::Incoming, CallPhase::Active));
    assert_eq!(won.call().await.phase, CallPhase::Active);
    assert!(lost.quiet().await);
    for action in [
        Action::HangupCall {
            call: Some(CallName::Server(5)),
        },
        Action::SetCallMuted {
            call: Some(CallName::Server(5)),
            muted: true,
        },
    ] {
        lost.action(Some("1"), action).await;
        lost.refused().await;
    }
    assert!(hub.no_command("1").await);
    let camera = Action::SetCallCamera {
        call: Some(CallName::Server(5)),
        on: true,
    };
    won.action(Some("1"), camera).await;
    assert_eq!(hub.on_call().await, (5, CallRequest::Camera(true)));
}

#[tokio::test]
async fn a_decline_on_one_desktop_stops_both() {
    let hub = hub();
    let mut one = hub.client().await;
    let mut two = hub.client().await;
    assert!(hub.desk().await);
    hub.emit("1", ringing(5));
    one.call().await;
    two.call().await;
    let decline = Action::DeclineCall {
        call: Some(CallName::Server(5)),
    };
    two.action(Some("1"), decline).await;
    assert_eq!(hub.on_call().await, (5, CallRequest::Decline));
    hub.emit("1", call(5, CallDirection::Incoming, CallPhase::Ended));
    for client in [&mut one, &mut two] {
        assert!(!client.call().await.phase.is_live());
    }
}

#[tokio::test]
async fn a_call_is_hung_up_when_its_desktop_goes() {
    let hub = hub();
    let mut one = hub.client().await;
    let mut two = hub.client().await;
    assert!(hub.desk().await);
    hub.emit("1", ringing(5));
    one.call().await;
    two.call().await;
    two.action(Some("1"), answer(5)).await;
    assert_eq!(hub.on_call().await, (5, CallRequest::Answer));
    assert_eq!(
        one.call().await.outcome,
        Some(CallOutcome::AnsweredElsewhere)
    );
    drop(two);
    assert_eq!(hub.on_call().await, (5, CallRequest::Hangup));
    hub.emit("1", call(5, CallDirection::Incoming, CallPhase::Ended));
    assert!(one.quiet().await, "it was over for this one already");

    // One being placed is given up, by its flag and by word.
    one.start_call(1).await;
    let Command::StartCall {
        generation, cancel, ..
    } = hub.command("1").await
    else {
        panic!("StartCall");
    };
    drop(one);
    assert_eq!(hub.on_call().await, (generation, CallRequest::Hangup));
    assert!(cancel.load(std::sync::atomic::Ordering::SeqCst));
    assert!(!hub.desk().await, "and nobody is left to take a call");
}

#[tokio::test]
async fn calls_two_desktops_number_alike_stay_apart() {
    let hub = hub();
    let mut one = hub.client().await;
    let mut two = hub.client().await;
    assert!(hub.desk().await);
    let mut numbers = Vec::new();
    for client in [&mut one, &mut two] {
        client.start_call(3).await;
        let Command::StartCall { generation, .. } = hub.command("1").await else {
            panic!("StartCall");
        };
        numbers.push(generation);
    }
    assert_ne!(numbers[0], numbers[1]);
    hub.emit(
        "1",
        call(numbers[0], CallDirection::Outgoing, CallPhase::Dialing),
    );
    // One call at a time: the worker refuses the second.
    hub.emit(
        "1",
        call(numbers[1], CallDirection::Outgoing, CallPhase::Failed),
    );
    let (first, second) = (one.call().await, two.call().await);
    assert_eq!(first.call, CallName::Desktop(3));
    assert_eq!(first.phase, CallPhase::Dialing);
    assert_eq!(second.call, CallName::Desktop(3));
    assert_eq!(second.phase, CallPhase::Failed);

    let hang_up = || Action::HangupCall {
        call: Some(CallName::Desktop(3)),
    };
    two.action(Some("1"), hang_up()).await;
    two.refused().await;
    one.action(Some("1"), hang_up()).await;
    assert_eq!(hub.on_call().await, (numbers[0], CallRequest::Hangup));
}

/// The workers hear whether anyone is there to take a call, an account
/// added meanwhile included.
#[tokio::test]
async fn the_worker_knows_whether_a_desktop_is_there() {
    let hub = hub();
    assert!(hub.no_command("1").await, "nobody yet");
    let mut one = hub.client().await;
    assert!(hub.desk().await);
    let two = hub.client().await;
    one.action(None, Action::AddAccount).await;
    let ReplyBody::AccountAdded { account } = one.reply().await.body else {
        panic!("AccountAdded");
    };
    assert!(matches!(
        hub.command(&account.0).await,
        Command::CallDesk(CallDesk::Desktops(Some(_)))
    ));
    drop(one);
    assert!(hub.no_command("1").await, "one is still there");
    drop(two);
    assert!(!hub.desk().await);
}

/// Both kinds of call are on. Where video is not, placing one, joining one or
/// turning the camera on is refused here, whatever the window offers.
#[tokio::test]
async fn a_server_without_video_calls_refuses_every_way_to_one() {
    let usual = HubConfig::default();
    assert!(usual.calls && usual.video_calls);
    let voice = HubConfig {
        video_calls: false,
        ..usual
    };
    let hub = Harness::with_config(&["1"], voice);
    let mut client = hub.client().await;
    assert!(hub.desk().await);
    let place = Action::StartCall {
        chat: CALLER.into(),
        video: true,
        generation: 1,
    };
    let join = Action::JoinCallLink {
        token: Secret::new("fixture-token"),
        video: true,
        generation: 2,
    };
    for action in [place, join] {
        client.action(Some("1"), action).await;
        assert!(matches!(
            client.reply().await.body,
            ReplyBody::Failed(RequestFailure::Unsupported)
        ));
    }
    hub.emit("1", ringing(5));
    client.call().await;
    client.action(Some("1"), answer(5)).await;
    assert_eq!(hub.on_call().await, (5, CallRequest::Answer));
    let camera = |on| Action::SetCallCamera {
        call: Some(CallName::Server(5)),
        on,
    };
    client.action(Some("1"), camera(true)).await;
    assert!(matches!(
        client.reply().await.body,
        ReplyBody::Failed(RequestFailure::Unsupported)
    ));
    client.action(Some("1"), camera(false)).await;
    assert_eq!(hub.on_call().await, (5, CallRequest::Camera(false)));
}

/// While remote calls are off nothing of a call reaches the worker: it is
/// told of no desktop, so every offer stays the phone's.
#[tokio::test]
async fn with_remote_calls_off_no_call_is_placed_or_taken() {
    let hub = Harness::new(&["1"]);
    let mut client = hub.client().await;
    client.start_call(1).await;
    assert!(matches!(
        client.reply().await.body,
        ReplyBody::Failed(RequestFailure::Unsupported)
    ));
    client.action(Some("1"), answer(5)).await;
    client.refused().await;
    assert!(hub.no_command("1").await);
}
