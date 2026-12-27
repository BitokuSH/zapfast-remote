//! A call whose desktop loses its connection to the server, on whole
//! desktops with the made-up devices: while the call's media goes on over
//! QUIC that desktop, and no other, may come back to it for a few seconds.

use super::calls::{asked, call, server, worker_says};
use super::sound::{Relay, desks};
use super::*;
use crate::call_audio::fake;
use crate::calls::bridge::CallDesk;
use crate::calls::ports::{AudioPorts, CallMedia, MediaOpen};
use crate::calls::{CallOutcome, CallPhase, CallRequest, CallUpdate, next_generation};
use crate::model::CallDirection;
use crate::remote::media::voice::{SAMPLES, hum};
use crate::remote::media::{GRACE, LOST_AFTER};
use crate::remote::wire::Rejoin;

/// A desktop in a call, behind a network a test can cut.
struct InCall {
    server: Server,
    relay: Relay,
    link: RemoteLink,
    backend: Backend,
    desks: CallDesk,
    media: Box<dyn CallMedia>,
    ports: AudioPorts,
    speaker: fake::Speaker,
    number: u64,
    shown: CallUpdate,
    _devices: fake::Fixture,
    _folder: tempfile::TempDir,
}

fn in_call(udp: bool) -> InCall {
    let (devices, speaker) = fake::install(vec![0.3; 1600], 1, 16_000, (16_000, 1));
    let server = server(true);
    let relay = server
        .runtime
        .block_on(Relay::to(server.listening.local_addr()));
    relay.weather.no_udp.store(!udp, Ordering::SeqCst);
    let folder = scratch();
    let config = LinkConfig {
        address: relay.address.to_string(),
        ..server.config()
    };
    let (link, backend) = desktop_with(config, folder.path());
    server.attached("1");
    let desks = desks(&server);
    let number = next_generation();
    worker_says(
        &server,
        number,
        CallDirection::Incoming,
        CallPhase::Incoming,
    );
    call(&backend);
    backend.send(Command::AnswerCall);
    assert_eq!(asked(&server), (number, CallRequest::Answer));
    let mut media = desks.devices(number);
    let opened = server.runtime.block_on(media.prepare(MediaOpen::default()));
    assert!(opened.is_ok());
    let ports = media.open_audio(None, None);
    worker_says(&server, number, CallDirection::Incoming, CallPhase::Active);
    let shown = call(&backend);
    assert_eq!(shown.phase, CallPhase::Active);
    let call = InCall {
        server,
        relay,
        link,
        backend,
        desks,
        media,
        ports,
        speaker,
        number,
        shown,
        _devices: devices,
        _folder: folder,
    };
    call.sounds("before");
    call
}

impl InCall {
    fn cut(&self, cut: bool) {
        self.relay.weather.no_tcp.store(cut, Ordering::SeqCst);
    }

    /// The peer is heard here and the person there.
    #[track_caller]
    fn sounds(&self, when: &str) {
        while self.ports.microphone.try_recv().is_ok() {}
        let before = self.speaker.written_count();
        let (mut heard, mut said, mut at) = (false, false, 0);
        wait_until(when, || {
            let _ = self.ports.speaker.try_send(hum(at, SAMPLES));
            at += SAMPLES;
            std::thread::sleep(Duration::from_millis(15));
            heard |= self.speaker.written()[before..]
                .iter()
                .flatten()
                .any(|sample| sample.abs() > 0.05);
            said |= self.ports.microphone.try_recv().is_ok();
            heard && said
        });
    }

    /// Nobody hung the call up, and the window still has it.
    #[track_caller]
    fn is_up(&self) {
        let ended = |command: &Command| matches!(command, Command::OnCall { request, .. } if *request == CallRequest::Hangup);
        assert!(!self.server.commands("1").iter().any(ended));
        for event in self.backend.poll() {
            if let Event::Call(update) = event {
                assert!(update.phase.is_live());
                assert_eq!(update.generation, self.shown.generation);
            }
        }
    }

    /// The window hears the call end, and not of another.
    #[track_caller]
    fn ends(&self) -> CallUpdate {
        let ended = loop {
            let update = call(&self.backend);
            assert_eq!(update.generation, self.shown.generation);
            if !update.phase.is_live() {
                break update;
            }
        };
        assert!(!hears(&self.backend, |event| matches!(
            event,
            Event::Call(_)
        )));
        ended
    }
}

#[test]
fn the_owner_comes_back_to_its_call() {
    let call = in_call(true);
    call.cut(true);
    wait_until("the connection is gone", || {
        !call.link.state().is_connected()
    });
    std::thread::sleep(Duration::from_secs(2));
    call.sounds("with no connection");
    call.is_up();
    call.cut(false);
    connected(&call.link);
    call.backend.send(Command::SetCallMuted(true));
    wait_until("the call takes orders again", || {
        call.server.commands("1").iter().any(|command| {
            matches!(command, Command::OnCall { generation, request }
                if *generation == call.number && *request == CallRequest::Mute(true))
        })
    });
    // Muted, the microphone's sound would not leave this computer.
    call.backend.send(Command::SetCallMuted(false));
    // Long after, it is still there, and what the server says of it comes.
    std::thread::sleep(GRACE + Duration::from_secs(1));
    call.sounds("after the grace");
    call.is_up();
    // On a computer that stood still for too long the media has moved to the
    // connection, and rightly goes with it.
    let sent = call.relay.weather.up.load(Ordering::SeqCst);
    wait_until("the media is still on UDP", || {
        call.relay.weather.up.load(Ordering::SeqCst) > sent
    });
    // Once more, at once: the server has not yet missed the last one.
    call.link.reconnect_now();
    std::thread::sleep(Duration::from_millis(500));
    connected(&call.link);
    call.sounds("again");
    call.is_up();
    worker_says(
        &call.server,
        call.number,
        CallDirection::Incoming,
        CallPhase::Ended,
    );
    assert_eq!(call.ends().phase, CallPhase::Ended);
}

/// Nobody else may have the call meanwhile, nor hears of it; then it is hung
/// up, and the window that had it says it was cut off.
#[test]
fn a_call_nobody_comes_back_to_is_hung_up() {
    let call = in_call(true);
    let began = Instant::now();
    call.cut(true);
    wait_until("the connection is gone", || {
        !call.link.state().is_connected()
    });
    let refused = call.server.runtime.block_on(async {
        let hello = Hello::new(
            "test",
            DeviceAuth::Device {
                device_id: DeviceId(OTHER.into()),
                key: Secret::new(KEY),
            },
            Locale::default(),
            None,
        );
        let address = call.server.listening.local_addr().to_string();
        let (mut other, _) =
            crate::remote::connector::connect(&address, call.server.fingerprint, hello)
                .await
                .unwrap();
        // Whatever number it guesses.
        for stream in 0..4 {
            let request = Request {
                id: RequestId(u64::from(stream)),
                account: Some(RemoteAccountId("1".into())),
                body: RequestBody::Rejoin(Rejoin { stream }),
            };
            send_frame(&mut other, Frame::Request(request))
                .await
                .unwrap();
        }
        let mut refused = 0;
        while refused < 4 {
            match other.receive().await.unwrap() {
                Message::Frame {
                    frame:
                        Frame::Reply(Reply {
                            body: ReplyBody::Failed(RequestFailure::CallNotYours),
                            ..
                        }),
                    ..
                } => refused += 1,
                Message::Frame {
                    frame:
                        Frame::Notice(Notice {
                            body: Broadcast::Call(_),
                            ..
                        }),
                    ..
                } => panic!("it hears of the call"),
                _ => {}
            }
        }
        refused
    });
    assert_eq!(refused, 4);
    call.is_up();
    let deadline = began + GRACE + Duration::from_secs(4);
    wait_until("the server hangs up", || {
        call.server.commands("1").iter().any(|command| {
            matches!(command, Command::OnCall { generation, request }
                if *generation == call.number && *request == CallRequest::Hangup)
        })
    });
    assert!(began.elapsed() > GRACE - Duration::from_secs(1));
    assert!(Instant::now() < deadline);
    // What the worker does then.
    drop(call.media);
    let ended = loop {
        let update = super::calls::call(&call.backend);
        if !update.phase.is_live() {
            break update;
        }
    };
    assert_eq!(ended.outcome, Some(CallOutcome::ConnectionLost));
}

/// The person may hang up all the same: the server hears it from the media.
#[test]
fn a_call_without_a_connection_can_be_hung_up() {
    let call = in_call(true);
    call.cut(true);
    wait_until("the connection is gone", || {
        !call.link.state().is_connected()
    });
    let began = Instant::now();
    call.backend.send(Command::HangupCall);
    let ended = call.ends();
    assert_eq!((ended.phase, ended.outcome), (CallPhase::Ended, None));
    assert_eq!(asked(&call.server), (call.number, CallRequest::Hangup));
    assert!(began.elapsed() < Duration::from_secs(3), "at once");
}

/// Media that went with the connection leaves nothing to come back to.
#[test]
fn a_call_on_the_connection_goes_with_it() {
    let call = in_call(false);
    let began = Instant::now();
    call.cut(true);
    assert_eq!(asked(&call.server), (call.number, CallRequest::Hangup));
    assert_eq!(call.ends().outcome, Some(CallOutcome::ConnectionLost));
    assert!(began.elapsed() < Duration::from_secs(4));
}

#[test]
fn a_revoked_device_has_no_grace() {
    let call = in_call(true);
    let revoked = &call.server.devices.revoked;
    revoked.lock().unwrap().insert(DEVICE.into());
    call.server.drop_connections();
    assert_eq!(asked(&call.server), (call.number, CallRequest::Hangup));
    assert_eq!(call.ends().outcome, Some(CallOutcome::ConnectionLost));
}

/// A server that stops, however it does, ends the call in the window.
#[test]
fn a_server_that_goes_away_ends_the_call() {
    let call = in_call(true);
    let began = Instant::now();
    call.server.listening.stop();
    call.server.runtime.block_on(call.server.hub.shutdown());
    assert_eq!(call.ends().outcome, Some(CallOutcome::ConnectionLost));
    assert!(began.elapsed() < Duration::from_secs(3), "at once");

    drop(call);
    let call = in_call(true);
    let began = Instant::now();
    // As when it is killed: nothing says goodbye.
    call.cut(true);
    call.relay.weather.no_udp.store(true, Ordering::SeqCst);
    assert_eq!(call.ends().outcome, Some(CallOutcome::ConnectionLost));
    assert!(began.elapsed() < LOST_AFTER + Duration::from_secs(3));
}

/// Where UDP did not get through the next call does not wait for it again.
#[test]
fn the_next_call_does_not_try_udp_where_the_last_could_not() {
    let call = in_call(false);
    let tried = call.relay.weather.up.load(Ordering::SeqCst);
    assert!(tried > 0, "the first did");
    worker_says(
        &call.server,
        call.number,
        CallDirection::Incoming,
        CallPhase::Ended,
    );
    call.ends();
    drop(call.media);
    let number = next_generation();
    worker_says(
        &call.server,
        number,
        CallDirection::Incoming,
        CallPhase::Incoming,
    );
    super::calls::call(&call.backend);
    call.backend.send(Command::AnswerCall);
    assert_eq!(asked(&call.server).0, number);
    let mut media = call.desks.devices(number);
    let began = Instant::now();
    let opened = call
        .server
        .runtime
        .block_on(media.prepare(MediaOpen::default()));
    assert!(opened.is_ok());
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "{:?} until the sound had a way",
        began.elapsed()
    );
    assert_eq!(call.relay.weather.up.load(Ordering::SeqCst), tried);
}
