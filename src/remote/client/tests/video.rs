//! A call's video from one end to the other, through the sound tests'
//! network. The camera is the made-up one of `calls::fake_camera`, its
//! encoder and the decoder the real ones, and the peer is an echo: it sends
//! back what our camera sent, as a one-to-one call's peer or as a group's
//! member.

use std::sync::atomic::{AtomicU32, AtomicU64, AtomicUsize};

use whatsapp_rust::voip::{TimedVideoFrame, VideoSink as _, VideoSource as _};

use super::calls::{asked, call, server, worker_says};
#[cfg(target_os = "linux")]
use super::sound::processor_time;
use super::sound::{SOON, Sounding, Weather, desks, desktop_runtime, median, placed, speak};
use super::*;
use crate::call_audio::fake;
#[cfg(target_os = "linux")]
use crate::calls::bridge::CallDesk;
use crate::calls::ports::{EngineSignal, MediaOpen, Pictures, VideoPorts};
use crate::calls::{CallPhase, CallRequest, VideoTick, frames, next_generation};
use crate::model::CallDirection;
use crate::settings::DevicePreferences;

/// The peer: it echoes the camera, except while it is told not to.
#[derive(Clone, Default)]
struct Echo {
    /// Pictures of ours it got.
    seen: Arc<AtomicUsize>,
    /// And their bytes.
    bytes: Arc<AtomicU64>,
    /// How old each was when it came, in milliseconds.
    ages: Arc<Mutex<Vec<(Instant, Duration)>>>,
    /// Pictures of the peer's lost on their way to the server, from now on.
    lose: Arc<AtomicU32>,
    keys: Arc<Mutex<Vec<Instant>>>,
    /// When each came, and when it was taken on the camera's own clock.
    times: Arc<Mutex<Vec<(Instant, u32)>>>,
}

impl Echo {
    fn start(
        &self,
        runtime: &tokio::runtime::Runtime,
        ports: VideoPorts,
        sender: Option<&str>,
    ) -> tokio::task::AbortHandle {
        let ours = ports.source.timed_frames().expect("a camera");
        let theirs = ports.sink.playout();
        let echo = self.clone();
        let sender = sender.map(|sender| sender.parse().unwrap());
        let echoing = runtime.spawn(async move {
            // It lives as long as the queues do.
            let _ports = ports;
            while let Ok(frame) = ours.recv().await {
                echo.note(&frame);
                let keyframe = crate::call_diag::has_idr(&frame.data);
                if echo.lose.load(Ordering::SeqCst) > 0 {
                    echo.lose.fetch_sub(1, Ordering::SeqCst);
                    continue;
                }
                let _ = theirs.try_send(frames::peer_frame(
                    frame.data,
                    frame.timestamp,
                    keyframe,
                    0,
                    sender.clone(),
                ));
            }
        });
        echoing.abort_handle()
    }

    fn note(&self, frame: &TimedVideoFrame) {
        let now = Instant::now();
        self.seen.fetch_add(1, Ordering::SeqCst);
        self.bytes
            .fetch_add(frame.data.len() as u64, Ordering::SeqCst);
        self.times.lock().unwrap().push((now, frame.timestamp));
        self.ages.lock().unwrap().push((now, frames::age(frame)));
        if crate::call_diag::has_idr(&frame.data) {
            self.keys.lock().unwrap().push(now);
        }
    }

    fn seen(&self) -> usize {
        self.seen.load(Ordering::SeqCst)
    }
}

/// When the desktop drew each of the peer's pictures.
fn drawn(
    call: &Sounding,
    runtime: &tokio::runtime::Runtime,
) -> tokio::task::JoinHandle<Vec<Instant>> {
    let pictures = call.desk.pictures.clone();
    runtime.spawn(async move {
        let mut drawn = Vec::new();
        while let Ok(Ok((_, tick))) =
            tokio::time::timeout(Duration::from_secs(3), pictures.recv()).await
        {
            if matches!(tick, VideoTick::Remote(_)) {
                drawn.push(Instant::now());
            }
        }
        drawn
    })
}

/// Five seconds of a video call both ways with the sound on.
fn filmed(set: impl FnOnce(&Weather), least: usize) {
    let server = server(true);
    let runtime = desktop_runtime();
    let mut call = placed(&server, &runtime, Some("fake:90"), set);
    let echo = Echo::default();
    echo.start(&runtime, call.media.video_ports().unwrap(), None);
    let drawing = drawn(&call, &runtime);
    let began = Instant::now();
    let spoken = speak(&call, &runtime, Duration::from_secs(5), true);
    let (down, up) = (median(&spoken.down, began), median(&spoken.up, began));
    assert!(down < SOON && up < SOON, "{down:?} down, {up:?} up");
    let seen = echo.seen();
    assert!(seen >= least, "{seen} of ours reached the engine");
    let age = median(&echo.ages.lock().unwrap(), began);
    assert!(age < Duration::from_millis(400), "{age:?} old");
    call.media.shutdown();
    let drawn = runtime.block_on(drawing).unwrap().len();
    assert!(drawn >= least, "{drawn} of the peer's were drawn");
}

#[test]
fn a_calls_video_goes_both_ways_over_quic() {
    filmed(|_| {}, 60);
}

#[test]
fn a_calls_video_goes_over_the_connection_where_udp_is_blocked() {
    filmed(|weather| weather.no_udp.store(true, Ordering::SeqCst), 60);
}

#[test]
fn a_calls_video_goes_on_through_loss() {
    filmed(
        |weather| {
            weather.loss.store(30, Ordering::SeqCst);
            weather.jitter.store(15, Ordering::SeqCst);
        },
        40,
    );
}

/// A way to the server that carries less than a call's video: the camera's
/// rate comes down to it, the pictures stay fresh and the sound prompt.
#[test]
fn a_narrow_way_to_the_server_lowers_the_rate() {
    let server = server(true);
    let runtime = desktop_runtime();
    let mut call = placed(&server, &runtime, Some("fake:busy"), |weather| {
        weather.no_udp.store(true, Ordering::SeqCst);
        // 400 kbit/s, of which the sound takes a part.
        weather.carries.store(50, Ordering::SeqCst);
    });
    let echo = Echo::default();
    let ports = call.media.video_ports().unwrap();
    let ours = ports.source.timed_frames().unwrap();
    let noted = echo.clone();
    runtime.spawn(async move {
        while let Ok(frame) = ours.recv().await {
            noted.note(&frame);
        }
    });
    call.media.signal("", EngineSignal::BecameActive);
    let began = Instant::now();
    speak(&call, &runtime, Duration::from_secs(8), true);
    let before = echo.bytes.load(Ordering::SeqCst);
    let from = Instant::now();
    let spoken = speak(&call, &runtime, Duration::from_secs(6), true);
    let rate = (echo.bytes.load(Ordering::SeqCst) - before) * 8 / from.elapsed().as_millis() as u64;
    assert!((60..400).contains(&rate), "{rate} kbit/s");
    let (down, up) = (median(&spoken.down, began), median(&spoken.up, began));
    let soon = 2 * SOON;
    assert!(down < soon && up < soon, "{down:?} down, {up:?} up");
    let age = median(&echo.ages.lock().unwrap(), from);
    assert!(age < Duration::from_millis(900), "{age:?} old");
    let _ports = ports;
}

/// A window with a camera of its own picks and an account on the server.
fn window(server: &Server, root: &Path, camera: Option<&str>) -> (RemoteLink, Backend) {
    let (link, backend) = desktop(server, root);
    backend.send(Command::SetPreferredDevices(DevicePreferences {
        camera: camera.map(str::to_owned),
        ..DevicePreferences::default()
    }));
    (link, backend)
}

/// The pictures the window hears of within `length`: ours, and the peer's
/// with whose they are.
fn shown(backend: &Backend, length: Duration) -> (usize, Vec<Option<String>>) {
    let until = Instant::now() + length;
    let (mut ours, mut theirs) = (0, Vec::new());
    loop {
        for event in backend.poll() {
            if let Event::CallVideo {
                local,
                remote,
                from,
            } = event
            {
                ours += usize::from(local.is_some());
                if remote.is_some() {
                    theirs.push(from);
                }
            }
        }
        if Instant::now() >= until {
            return (ours, theirs);
        }
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// The worker's word on an active video call, with what the peer sends.
fn says(server: &Server, number: u64, change: impl FnOnce(&mut crate::calls::CallUpdate)) {
    let mut update = crate::calls::CallUpdate::placing(number, CHAT.into(), true);
    update.direction = CallDirection::Outgoing;
    update.phase = CallPhase::Active;
    change(&mut update);
    server.emit("1", Event::Call(Box::new(update)));
}

fn place(server: &Server, backend: &Backend, video: bool) -> u64 {
    backend.send(Command::StartCall {
        chat: CHAT.into(),
        video,
        generation: next_generation(),
        cancel: Arc::new(AtomicBool::new(false)),
    });
    let placed = server.command("1", |command| matches!(command, Command::StartCall { .. }));
    let Command::StartCall {
        generation,
        video: asked,
        ..
    } = placed
    else {
        unreachable!()
    };
    assert_eq!(asked, video);
    generation
}

fn quiet() -> (fake::Fixture, fake::Speaker) {
    fake::install(vec![0.0; 1600], 1, 16_000, (16_000, 1))
}

/// The next thing a desktop says of the peer's pictures.
#[track_caller]
fn seen(server: &Server, pictures: &Pictures) -> Option<String> {
    let tick = server
        .runtime
        .block_on(async { tokio::time::timeout(PATIENCE, pictures.recv()).await });
    match tick {
        Ok(Ok(VideoTick::Seen(sender))) => sender.map(|sender| sender.to_string()),
        _ => panic!("the desktop says it sees the peer"),
    }
}

#[test]
fn a_window_shows_a_video_call_and_its_camera_goes_off_and_on() {
    let _devices = quiet();
    let server = server(true);
    let folder = scratch();
    let (_link, backend) = window(&server, folder.path(), Some("fake:90"));
    let desks = desks(&server);
    let number = place(&server, &backend, true);
    let mut media = desks.devices(number);
    let open = MediaOpen {
        video: true,
        ..MediaOpen::default()
    };
    let pictures = server.runtime.block_on(media.prepare(open)).unwrap();
    let pictures = pictures.expect("pictures of a video call");
    assert!(media.camera_running());
    let echo = Echo::default();
    let echoing = echo.start(&server.runtime, media.video_ports().unwrap(), None);

    // The peer is drawn once the call says they send video, which follows
    // from the desktop's own word that their picture is there.
    says(&server, number, |_| {});
    assert_eq!(seen(&server, &pictures), None);
    let (ours, theirs) = shown(&backend, QUIET);
    assert!(ours > 0, "our own camera's");
    assert!(theirs.is_empty(), "not yet");
    says(&server, number, |update| update.remote_video = true);
    let (_, theirs) = shown(&backend, Duration::from_secs(1));
    assert!(theirs.len() > 5 && theirs.iter().all(Option::is_none));
    // They stop: a last picture on its way does not begin it again.
    while pictures.try_recv().is_ok() {}
    says(&server, number, |_| {});
    std::thread::sleep(QUIET);
    shown(&backend, Duration::ZERO);
    let (_, theirs) = shown(&backend, QUIET);
    assert!(theirs.is_empty());
    assert!(pictures.try_recv().is_err());

    // The camera off: nothing of ours comes any more, and on again it does.
    media.pause_camera();
    assert!(!media.camera_running());
    std::thread::sleep(Duration::from_millis(500));
    let before = echo.seen();
    std::thread::sleep(QUIET);
    assert_eq!(echo.seen(), before);
    // The engine is given another source.
    echoing.abort();
    server
        .runtime
        .block_on(media.resume_camera(None))
        .expect("the camera opens again");
    assert!(media.camera_running());
    let again = Echo::default();
    again.start(&server.runtime, media.video_ports().unwrap(), None);
    wait_until("our pictures come again", || again.seen() > 10);
    assert_eq!(
        again.keys.lock().unwrap().len(),
        1,
        "from a keyframe, which is all it takes"
    );

    // Another camera, picked here.
    backend.send(Command::SetCallCameraDevice(Some("fake:200".into())));
    std::thread::sleep(Duration::from_millis(500));
    let now = again.seen();
    wait_until("the other camera's come", || again.seen() > now + 10);
    media.shutdown();
    says(&server, number, |update| update.phase = CallPhase::Ended);
    event(
        &backend,
        |event| matches!(event, Event::Call(call) if !call.phase.is_live()),
    );
}

/// The camera comes on in a voice call; a computer that has none sees the
/// peer all the same, and one whose camera is unplugged says so.
#[test]
fn a_camera_comes_on_mid_call_and_may_be_missing_or_go() {
    let _devices = quiet();
    let server = server(true);
    let folder = scratch();
    let (_link, backend) = window(&server, folder.path(), Some("fake:90:30"));
    let desks = desks(&server);
    let number = place(&server, &backend, false);
    let mut media = desks.devices(number);
    let opened = server
        .runtime
        .block_on(media.prepare(MediaOpen::default()))
        .unwrap();
    assert!(opened.is_none());
    says(&server, number, |update| update.video = false);
    call(&backend);
    backend.send(Command::SetCallCamera(true));
    assert_eq!(asked(&server), (number, CallRequest::Camera(true)));
    server
        .runtime
        .block_on(media.start_video(None, ""))
        .expect("video in a voice call");
    assert!(media.camera_running());
    let echo = Echo::default();
    echo.start(&server.runtime, media.video_ports().unwrap(), None);
    wait_until("our pictures come", || echo.seen() > 5);
    // It ends after its thirty pictures.
    wait_until("the engine hears the camera is gone", || {
        !media.camera_running()
    });
    media.shutdown();

    let without = scratch();
    drop(backend);
    let (_link, backend) = window(&server, without.path(), None);
    let number = place(&server, &backend, true);
    let mut media = desks.devices(number);
    let open = MediaOpen {
        video: true,
        ..MediaOpen::default()
    };
    let pictures = server.runtime.block_on(media.prepare(open));
    assert!(pictures.expect("the call goes on").is_some());
    assert!(!media.camera_running(), "it only receives");
    assert!(media.has_video());
    media.shutdown();
}

/// The server gets no picture of a camera the person did not turn on, and
/// none after they turned it off, whatever it asks for or leaves out.
#[test]
fn a_camera_is_only_ever_turned_on_by_the_person() {
    let _devices = quiet();
    let server = server(true);
    let folder = scratch();
    let (_link, backend) = window(&server, folder.path(), Some("fake:90"));
    let desks = desks(&server);
    let number = place(&server, &backend, false);
    let mut media = desks.devices(number);
    let opened = media.prepare(MediaOpen::default());
    assert!(server.runtime.block_on(opened).unwrap().is_none());
    says(&server, number, |update| update.video = false);
    call(&backend);
    // Nobody pressed the camera button of this voice call.
    let _ = server.runtime.block_on(media.start_video(None, ""));
    assert!(!media.camera_running(), "it stays off");
    let echo = Echo::default();
    if let Some(ports) = media.video_ports() {
        echo.start(&server.runtime, ports, None);
    }
    let (ours, _) = shown(&backend, 2 * QUIET);
    assert_eq!((ours, echo.seen()), (0, 0));

    backend.send(Command::SetCallCamera(true));
    assert_eq!(asked(&server), (number, CallRequest::Camera(true)));
    server
        .runtime
        .block_on(media.resume_camera(None))
        .expect("the person turned it on");
    assert!(media.camera_running());
    wait_until("our pictures come", || shown(&backend, QUIET).0 > 3);

    // Off again, though the engine never asks for that.
    backend.send(Command::SetCallCamera(false));
    assert_eq!(asked(&server), (number, CallRequest::Camera(false)));
    std::thread::sleep(Duration::from_millis(500));
    shown(&backend, Duration::ZERO);
    assert_eq!(shown(&backend, 2 * QUIET).0, 0);
    media.shutdown();
}

/// A group's members keep their names on the way, and each picture reaches
/// the tile the worker says is theirs.
#[test]
fn a_groups_pictures_reach_their_own_tiles() {
    let _devices = quiet();
    let server = server(true);
    let folder = scratch();
    let (_link, backend) = window(&server, folder.path(), Some("fake:90"));
    let desks = desks(&server);
    let number = place(&server, &backend, true);
    let mut media = desks.devices(number);
    let open = MediaOpen {
        video: true,
        ..MediaOpen::default()
    };
    let pictures = server
        .runtime
        .block_on(media.prepare(open))
        .unwrap()
        .unwrap();
    let echo = Echo::default();
    let (member, tile) = ("200000000001@lid", "100000000002@s.whatsapp.net");
    echo.start(&server.runtime, media.video_ports().unwrap(), Some(member));
    let group = |video| crate::calls::GroupCall {
        participants: vec![crate::calls::Participant {
            id: tile.into(),
            joined: true,
            video,
        }],
        ..Default::default()
    };
    says(&server, number, |update| update.group = Some(group(false)));
    assert_eq!(seen(&server, &pictures).as_deref(), Some(member));
    media.signal(
        "",
        EngineSignal::Tile {
            sender: member.into(),
            id: tile.into(),
        },
    );
    says(&server, number, |update| update.group = Some(group(true)));
    let (_, theirs) = shown(&backend, Duration::from_secs(1));
    assert!(theirs.len() > 3);
    assert!(theirs.iter().all(|from| from.as_deref() == Some(tile)));
    media.shutdown();
}

/// A picture of the peer's that is lost, or that does not decode, is made
/// good by a keyframe the desktop's side asks for.
#[test]
fn a_picture_that_cannot_be_decoded_asks_the_peer_for_a_keyframe() {
    let server = server(true);
    let runtime = desktop_runtime();
    let mut call = placed(&server, &runtime, Some("fake:90"), |_| {});
    let ports = call.media.video_ports().unwrap();
    let theirs = ports.sink.playout();
    // No picture at all, and nothing before it.
    let broken = frames::peer_frame(vec![0, 0, 0, 1, 0x65, 1, 2, 3], 1, true, 0, None);
    theirs.try_send(broken).unwrap();
    let asked = runtime.block_on(async {
        tokio::time::timeout(PATIENCE, call.pictures.as_ref().unwrap().recv()).await
    });
    assert!(matches!(asked, Ok(Ok(VideoTick::Lost))));
    call.media.shutdown();
}

/// A video call on a server account rings on the desktops as a voice call
/// does, and is answered with the camera.
#[test]
fn a_video_call_rings_and_is_answered_with_the_camera() {
    let _devices = quiet();
    let server = server(true);
    let folder = scratch();
    let (_link, backend) = window(&server, folder.path(), Some("fake:90"));
    let desks = desks(&server);
    let ringing = next_generation();
    says(&server, ringing, |update| {
        update.direction = CallDirection::Incoming;
        update.phase = CallPhase::Incoming;
    });
    assert!(call(&backend).video);
    backend.send(Command::AnswerCall);
    assert_eq!(asked(&server), (ringing, CallRequest::Answer));
    let mut media = desks.devices(ringing);
    let open = MediaOpen {
        video: true,
        ..MediaOpen::default()
    };
    assert!(server.runtime.block_on(media.prepare(open)).is_ok());
    assert!(media.camera_running());
    media.shutdown();
    worker_says(&server, ringing, CallDirection::Incoming, CallPhase::Ended);
}

/// Measures the pictures' way: `cargo test --release --all-features --lib --
/// --ignored --nocapture call_video_bench`. For each weather: the sound's
/// delay while the video runs, how old our pictures are when the engine has
/// them, how long after a picture of the peer's is lost they are drawn
/// again, and the server's processor time.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "a measurement, about three minutes"]
fn call_video_bench() {
    let weathers = [
        ("QUIC, clean", 0, 0, false),
        ("QUIC, 1% loss, 20 ms jitter", 10, 20, false),
        ("QUIC, 3% loss, 20 ms jitter", 30, 20, false),
        ("the connection, clean", 0, 0, true),
    ];
    for (name, loss, jitter, no_udp) in weathers {
        let server = server(true);
        let runtime = desktop_runtime();
        let mut call = placed(&server, &runtime, Some("fake:busy"), |weather| {
            weather.loss.store(loss, Ordering::SeqCst);
            weather.jitter.store(jitter, Ordering::SeqCst);
            weather.no_udp.store(no_udp, Ordering::SeqCst);
        });
        call.media.signal("", EngineSignal::BecameActive);
        let echo = Echo::default();
        echo.start(&runtime, call.media.video_ports().unwrap(), None);
        // The peer makes the keyframe it is asked for, as our camera does.
        let (encoder, losing) = (echo.clone(), Arc::new(Mutex::new(Vec::new())));
        let lost = losing.clone();
        let breaking = runtime.spawn(async move {
            for _ in 0..8 {
                tokio::time::sleep(Duration::from_millis(3300)).await;
                encoder.lose.store(3, Ordering::SeqCst);
                lost.lock().unwrap().push(Instant::now());
            }
        });
        let asks = call.pictures.take().unwrap();
        let signals = call.media;
        let asking = runtime.spawn(async move {
            let mut signals = signals;
            while let Ok(tick) = asks.recv().await {
                if matches!(tick, VideoTick::Lost) {
                    signals.signal("", EngineSignal::KeyframeNeeded);
                }
            }
        });
        call.media = CallDesk::Desktops(None).devices(0);
        let drawing = drawn(&call, &runtime);
        let processor = processor_time("tokio-");
        let began = Instant::now();
        let spoken = speak(&call, &runtime, Duration::from_secs(28), false);
        let took = began.elapsed().as_secs_f64();
        let used = processor_time("tokio-") - processor;
        let _ = runtime.block_on(breaking);
        asking.abort();
        let drawn = runtime.block_on(drawing).unwrap();
        let at = |mut delays: Vec<Duration>, part: usize| {
            delays.sort();
            delays[(delays.len() - 1) * part / 100].as_millis()
        };
        let only = |delays: &[(Instant, Duration)]| -> Vec<Duration> {
            delays.iter().map(|(_, delay)| *delay).collect()
        };
        let again: Vec<Duration> = losing
            .lock()
            .unwrap()
            .iter()
            .filter_map(|lost| {
                // The longest pause that began within half a second of it.
                drawn
                    .windows(2)
                    .filter(|pair| pair[1] > *lost && pair[0] < *lost + Duration::from_millis(500))
                    .map(|pair| pair[1] - pair[0])
                    .max()
            })
            .collect();
        // The two clocks are apart by some time, at most that of the quickest.
        let times = echo.times.lock().unwrap().clone();
        let (first, stamp) = times[0];
        let offsets: Vec<i64> = times
            .iter()
            .map(|(came, taken)| {
                (*came - first).as_micros() as i64 - i64::from(taken - stamp) * 100 / 9
            })
            .collect();
        let quickest = *offsets.iter().min().unwrap();
        let ages: Vec<Duration> = offsets
            .iter()
            .map(|offset| Duration::from_micros((offset - quickest) as u64))
            .collect();
        println!(
            "{name}: sound down {} ms (p95 {}), up {} ms (p95 {}); pictures {} (p95 {}) ms \
             after the quickest, \
             {:.1} a second, {:.0} kbit/s, {:.1} a second drawn; {} pauses of {} ms (worst {}); \
             server {:.1}% of a core",
            at(only(&spoken.down), 50),
            at(only(&spoken.down), 95),
            at(only(&spoken.up), 50),
            at(only(&spoken.up), 95),
            at(ages.clone(), 50),
            at(ages, 95),
            echo.seen() as f64 / took,
            echo.bytes.load(Ordering::SeqCst) as f64 * 8.0 / took / 1000.0,
            drawn.len() as f64 / took,
            again.len(),
            at(again.clone(), 50),
            at(again, 100),
            used / took * 100.0
        );
        call.desk.pump.abort();
    }
}
