//! A call's sound from one end to the other: the engine's ports as a call
//! has them, the hub, its listener on 127.0.0.1 over TCP and UDP, and the
//! desktop's task. The peer is the test, the voice is synthesised, and the
//! network between is a [`Relay`] that loses, delays, reorders, stalls or
//! blocks. No test opens a device: most hand the desktop's task plain
//! queues, and the whole link runs on the fake ones of `call_audio`.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicU32, AtomicU64};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UdpSocket};

use super::super::video;
use super::super::voice::{Ending, Line, Told, carry};
use super::calls::{asked, call, server, start_call, worker_says};
use super::*;
use crate::call_audio::fake;
use crate::calls::bridge::CallDesk;
use crate::calls::ports::{AudioPorts, CallMedia, MediaOpen, Pictures};
use crate::calls::{CallOutcome, CallPhase, CallRequest, VideoTick, next_generation};
use crate::model::CallDirection;
use crate::remote::codec::{BLOB_CHUNK, chunks, split};
use crate::remote::media::queue::{CHUNK, MediaQueue};
use crate::remote::media::voice::SAMPLES;
use crate::remote::media::{LOST_AFTER, quic};
use crate::remote::wire::{BlobRequest, CallMedia as Sound};

/// Samples in a millisecond.
const MS: usize = 16;
/// The engine's microphone frame.
const FRAME: usize = 3 * SAMPLES;

/// What the network does to a relay's packets.
#[derive(Default)]
pub(super) struct Weather {
    /// Lost, in thousandths.
    pub(super) loss: AtomicU32,
    /// The most a datagram is held up, in milliseconds; each its own time,
    /// so they also overtake each other.
    pub(super) jitter: AtomicU32,
    /// No datagram passes.
    pub(super) no_udp: AtomicBool,
    /// None passes to the desktop, or none to the server.
    pub(super) no_down: AtomicBool,
    pub(super) no_up: AtomicBool,
    /// Every connection is cut, and none comes up.
    pub(super) no_tcp: AtomicBool,
    /// What a connection carries each way, in bytes a millisecond; nought
    /// for as much as it will.
    pub(super) carries: AtomicU32,
    /// Nothing at all passes, for now.
    pub(super) stalled: AtomicBool,
    /// Bytes the connections carried, both ways.
    pub(super) passed: AtomicU64,
    dice: AtomicU64,
    /// Bytes of datagrams the desktop and the server sent.
    pub(super) up: AtomicU64,
    pub(super) down: AtomicU64,
}

impl Weather {
    fn roll(&self, below: u32) -> u32 {
        // A plain congruential generator: the same weather on every run.
        let next = |x: u64| {
            x.wrapping_mul(6_364_136_223_846_793_005)
                .wrapping_add(1_442_695_040_888_963_407)
        };
        let before = self
            .dice
            .fetch_update(Ordering::SeqCst, Ordering::SeqCst, |x| Some(next(x)))
            .unwrap();
        ((next(before) >> 33) % u64::from(below.max(1))) as u32
    }

    /// How long this datagram takes; `None` for ever.
    fn datagram(&self, up: bool) -> Option<Duration> {
        let blocked = if up { &self.no_up } else { &self.no_down };
        if self.no_udp.load(Ordering::SeqCst)
            || blocked.load(Ordering::SeqCst)
            || self.stalled.load(Ordering::SeqCst)
            || self.roll(1000) < self.loss.load(Ordering::SeqCst)
        {
            return None;
        }
        let jitter = self.jitter.load(Ordering::SeqCst);
        Some(Duration::from_millis(u64::from(self.roll(jitter + 1))))
    }
}

/// A network between a desktop and the server: the same port over TCP and
/// UDP, as the server's own.
pub(super) struct Relay {
    pub(super) address: SocketAddr,
    pub(super) weather: Arc<Weather>,
    /// Where new connections go: a server that started again elsewhere.
    pub(super) server: Arc<Mutex<SocketAddr>>,
}

impl Relay {
    pub(super) async fn to(server: SocketAddr) -> Self {
        let target = Arc::new(Mutex::new(server));
        let (tcp, udp) = loop {
            let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
            if let Ok(udp) = UdpSocket::bind(tcp.local_addr().unwrap()).await {
                break (tcp, udp);
            }
        };
        let address = tcp.local_addr().unwrap();
        let weather = Arc::new(Weather::default());
        let sky = weather.clone();
        let there = target.clone();
        tokio::spawn(async move {
            while let Ok((near, _)) = tcp.accept().await {
                if sky.no_tcp.load(Ordering::SeqCst) {
                    continue;
                }
                let server = *there.lock().unwrap();
                let Ok(far) = TcpStream::connect(server).await else {
                    continue;
                };
                near.set_nodelay(true).unwrap();
                far.set_nodelay(true).unwrap();
                let (near_in, near_out) = near.into_split();
                let (far_in, far_out) = far.into_split();
                tokio::spawn(pass(near_in, far_out, sky.clone()));
                tokio::spawn(pass(far_in, near_out, sky.clone()));
            }
        });
        tokio::spawn(datagrams(Arc::new(udp), server, weather.clone()));
        Self {
            address,
            weather,
            server: target,
        }
    }
}

/// One direction of a TCP connection, which waits out a stall and then
/// delivers everything at once, as TCP does.
async fn pass(
    mut from: tokio::net::tcp::OwnedReadHalf,
    mut to: tokio::net::tcp::OwnedWriteHalf,
    weather: Arc<Weather>,
) {
    let mut buffer = vec![0; 2 * 1024];
    let mut free = Instant::now();
    loop {
        if weather.no_tcp.load(Ordering::SeqCst) {
            return;
        }
        let reading = from.read(&mut buffer);
        let read = match tokio::time::timeout(Duration::from_millis(20), reading).await {
            Ok(Ok(read)) => read,
            Ok(Err(_)) => return,
            Err(_) => continue,
        };
        while weather.stalled.load(Ordering::SeqCst) {
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
        if read == 0 || to.write_all(&buffer[..read]).await.is_err() {
            break;
        }
        weather.passed.fetch_add(read as u64, Ordering::SeqCst);
        let carries = weather.carries.load(Ordering::SeqCst);
        if let Some(took) = (read as u64 * 1000).checked_div(u64::from(carries)) {
            free = free.max(Instant::now()) + Duration::from_micros(took);
            tokio::time::sleep_until(free.into()).await;
        }
    }
}

/// Waits `delay`, and not at all for none: the shortest wait of a timer is
/// 15 ms on Windows.
async fn later(delay: Duration) {
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
}

async fn datagrams(near: Arc<UdpSocket>, server: SocketAddr, weather: Arc<Weather>) {
    let mut ways: HashMap<SocketAddr, Arc<UdpSocket>> = HashMap::new();
    let mut buffer = vec![0; 2048];
    loop {
        let Ok((read, from)) = near.recv_from(&mut buffer).await else {
            continue;
        };
        let far = match ways.get(&from) {
            Some(far) => far.clone(),
            None => {
                let far = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
                far.connect(server).await.unwrap();
                ways.insert(from, far.clone());
                let (near, back, weather) = (near.clone(), far.clone(), weather.clone());
                tokio::spawn(async move {
                    let mut buffer = vec![0; 2048];
                    while let Ok(read) = back.recv(&mut buffer).await {
                        weather.down.fetch_add(read as u64, Ordering::SeqCst);
                        if let Some(after) = weather.datagram(false) {
                            let (near, bytes) = (near.clone(), buffer[..read].to_vec());
                            tokio::spawn(async move {
                                later(after).await;
                                let _ = near.send_to(&bytes, from).await;
                            });
                        }
                    }
                });
                far
            }
        };
        weather.up.fetch_add(read as u64, Ordering::SeqCst);
        if let Some(after) = weather.datagram(true) {
            let bytes = buffer[..read].to_vec();
            tokio::spawn(async move {
                later(after).await;
                let _ = far.send(&bytes).await;
            });
        }
    }
}

/// A desktop without devices or a window: the connection of its own, and
/// the task that carries a call's sound, between plain queues.
pub(super) struct Desk {
    frames: mpsc::UnboundedSender<Frame>,
    recorded: async_channel::Sender<Vec<i16>>,
    played: async_channel::Receiver<Vec<i16>>,
    pongs: mpsc::UnboundedReceiver<Instant>,
    ended: mpsc::UnboundedReceiver<Ending>,
    /// Files the server says it has, bytes of them that came, and chunks to
    /// send.
    files: mpsc::UnboundedReceiver<BlobRef>,
    fetched: Arc<AtomicU64>,
    uploads: mpsc::UnboundedSender<BlobChunk>,
    /// Pictures for the window.
    pub(super) pictures: async_channel::Receiver<(u64, VideoTick)>,
    told: mpsc::UnboundedReceiver<Told>,
    pub(super) pump: tokio::task::JoinHandle<()>,
}

impl Desk {
    async fn connect(server: &Server, relay: &Relay, camera: Option<String>) -> Self {
        let hello = Hello::new(
            "test",
            DeviceAuth::Device {
                device_id: DeviceId(DEVICE.into()),
                key: Secret::new(KEY),
            },
            Locale::default(),
            None,
        );
        let address = relay.address.to_string();
        let pinned = server.fingerprint;
        let (mut link, _) = crate::remote::connector::connect(&address, pinned, hello)
            .await
            .unwrap();
        let (frames, mut sending) = mpsc::unbounded_channel::<Frame>();
        let (recorded, recording) = async_channel::bounded(4);
        let (playing, played) = async_channel::bounded(5);
        let (pong, pongs) = mpsc::unbounded_channel();
        let (ending, ended) = mpsc::unbounded_channel();
        let (pictures_in, pictures) = async_channel::bounded(8);
        let (telling, told) = mpsc::unbounded_channel();
        let (has, files) = mpsc::unbounded_channel();
        let (uploads, mut uploading) = mpsc::unbounded_channel::<BlobChunk>();
        let fetched = Arc::new(AtomicU64::new(0));
        let fetching = fetched.clone();
        let queue = Arc::new(MediaQueue::default());
        let pump = tokio::spawn(async move {
            let mut arrivals: Option<mpsc::Sender<Vec<u8>>> = None;
            let mut chunks: VecDeque<BlobChunk> = VecDeque::new();
            loop {
                tokio::select! {
                                    frame = sending.recv() => {
                                        let Some(frame) = frame else { return };
                                        send_frame(&mut link, frame).await.unwrap();
                                    }
                                    packet = queue.next() => {
                                        if link.send(Message::Media(packet)).await.is_err() {
                                            return;
                                        }
                                    }
                                    // As the desktop's own link sends a file.
                                    Some(chunk) = uploading.recv(), if chunks.is_empty() => {
                                        chunks.extend(split(chunk, CHUNK));
                                    }
                                    () = queue.chunk_room(), if !chunks.is_empty() => {
                                        let chunk = chunks.pop_front().unwrap();
                                        queue.chunk_sent(chunk.bytes.len());
                                        if link.send(Message::Blob(chunk)).await.is_err() {
                                            return;
                                        }
                                    }
                                    message = link.receive() => match message {
                                        Ok(Message::Blob(chunk)) => {
                                            fetching.fetch_add(chunk.bytes.len() as u64, Ordering::SeqCst);
                                        }
                                        Ok(Message::Frame { frame: Frame::Notice(Notice {
                                            body: Broadcast::Media { result: Ok(blob), .. }, ..
                                        }), .. }) => {
                                            let _ = has.send(blob);
                                        }
                                        Ok(Message::Media(packet)) => {
                                            if queue.heard(&packet) {
                                                continue;
                                            }
                                            if let Some(arrivals) = &arrivals {
                                                let _ = arrivals.try_send(packet.packet);
                                            }
                                        }
                                        Ok(Message::Frame { frame: Frame::Pong(_), .. }) => {
                                            let _ = pong.send(Instant::now());
                                        }
                                        Ok(Message::Frame { frame: Frame::CallMedia(media), .. }) => {
                                            let Sound { stream, token, quic, .. } = media;
                                            let (sender, arriving) = mpsc::channel(256);
                                            arrivals = Some(sender);
                                            let ticket = quic::Ticket { device: DeviceId(DEVICE.into()), token };
                                            let video = camera.is_some();
                                            let studio =
                                                video::open(
                1, camera.clone(), video, video::Consent::new(true), pictures_in.clone()).await;
                                            let line = Line {
                                                session: 1,
                                                told: telling.clone(),
                                                studio,
                                                flowing: Arc::default(),
                                                recorded: recording.clone(),
                                                consent: video::Consent::new(true),
                                                played: playing.clone(),
                                                arriving,
                                                queue: queue.clone(),
                                                stream,
                                                quic: link
                                                    .peer()
                                                    .filter(|_| quic)
                                                    .map(|server| (server, pinned, ticket)),
                                            };
                                            let ending = ending.clone();
                                            tokio::spawn(async move {
                                                let _ = ending.send(carry(line).await);
                                            });
                                        }
                                        Ok(_) => {}
                                        Err(_) => return,
                                    }
                                }
            }
        });
        Self {
            frames,
            recorded,
            played,
            pongs,
            ended,
            files,
            fetched,
            uploads,
            pictures,
            told,
            pump,
        }
    }

    /// How long the server takes to answer on the control channel.
    async fn ping(&mut self) -> Duration {
        let began = Instant::now();
        self.frames.send(Frame::Ping(Ping { seq: 1 })).unwrap();
        tokio::time::timeout(PATIENCE, self.pongs.recv())
            .await
            .expect("the server answers")
            .unwrap()
            - began
    }
}

/// A call up between the engine's ports and a [`Desk`].
pub(super) struct Sounding {
    pub(super) desk: Desk,
    pub(super) ports: AudioPorts,
    /// What the desktop says of the peer's video.
    pub(super) pictures: Option<Pictures>,
    pub(super) media: Box<dyn CallMedia>,
    pub(super) weather: Arc<Weather>,
    generation: u64,
}

/// Where the worker finds the devices of its calls, a desktop being there.
pub(super) fn desks(server: &Server) -> CallDesk {
    let desks = server.command("1", |command| {
        matches!(command, Command::CallDesk(CallDesk::Desktops(Some(_))))
    });
    let Command::CallDesk(desks) = desks else {
        unreachable!()
    };
    desks
}

/// The desktop's threads, apart from the server's.
pub(super) fn desktop_runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("desk")
        .enable_all()
        .build()
        .unwrap()
}

/// Brings up a voice call that the desktop placed, through weather `set`
/// made.
fn sounding(
    server: &Server,
    runtime: &tokio::runtime::Runtime,
    set: impl FnOnce(&Weather),
) -> Sounding {
    placed(server, runtime, None, set)
}

/// Brings up a call that the desktop placed, one with video where it has a
/// `camera`.
pub(super) fn placed(
    server: &Server,
    runtime: &tokio::runtime::Runtime,
    camera: Option<&str>,
    set: impl FnOnce(&Weather),
) -> Sounding {
    let video = camera.is_some();
    let (desk, weather) = runtime.block_on(async {
        let relay = Relay::to(server.listening.local_addr()).await;
        set(&relay.weather);
        let desk = Desk::connect(server, &relay, camera.map(str::to_owned)).await;
        (desk, relay.weather)
    });
    let desks = desks(server);
    let action = Action::StartCall {
        chat: CHAT.into(),
        video,
        generation: 1,
    };
    let request = Request {
        id: RequestId(1),
        account: Some(RemoteAccountId("1".into())),
        body: RequestBody::Action(action),
    };
    desk.frames.send(Frame::Request(request)).unwrap();
    let placed = server.command("1", |command| matches!(command, Command::StartCall { .. }));
    let Command::StartCall { generation, .. } = placed else {
        unreachable!()
    };
    let mut media = desks.devices(generation);
    let open = MediaOpen {
        video,
        ..MediaOpen::default()
    };
    let opened = runtime.block_on(media.prepare(open));
    let pictures = opened.expect("the desktop's devices");
    assert_eq!(pictures.is_some(), video);
    let ports = media.open_audio(None, None);
    Sounding {
        desk,
        ports,
        pictures,
        media,
        weather,
        generation,
    }
}

/// `count` samples of a voice-like tone that is on for the first 100 ms of
/// every `period` samples and silent otherwise, from sample `from`.
pub(super) fn knocks(from: usize, count: usize, period: usize) -> Vec<i16> {
    (from..from + count)
        .map(|at| {
            if at % period >= 100 * MS {
                return 0;
            }
            let time = at as f64 / 16_000.0;
            let tone = |pitch: f64| (time * pitch * std::f64::consts::TAU).sin();
            ((tone(220.0) + 0.6 * tone(440.0) + 0.4 * tone(880.0)) * 6_000.0) as i16
        })
        .collect()
}

/// When each knock began, on one side of a call.
#[derive(Default)]
struct Knocks {
    began: Vec<Instant>,
    quiet: usize,
    frames: usize,
}

impl Knocks {
    /// `samples` said or heard, starting now.
    fn note(&mut self, samples: &[i16]) {
        let now = Instant::now();
        self.frames += 1;
        for (index, sample) in samples.iter().enumerate() {
            if sample.unsigned_abs() < 2_500 {
                self.quiet += 1;
                continue;
            }
            // A pause of 150 ms ends the last one.
            if self.quiet > 150 * MS {
                let into = Duration::from_micros((index as u64 * 1_000_000) / 16_000);
                self.began.push(now + into);
            }
            self.quiet = 0;
        }
    }
}

/// How long after each knock said it was heard: the first within half a
/// second of it.
fn delays(said: &Knocks, heard: &Knocks) -> Vec<(Instant, Duration)> {
    said.began
        .iter()
        .filter_map(|said| {
            let heard = heard
                .began
                .iter()
                .find(|heard| **heard >= *said && **heard - *said < Duration::from_millis(500))?;
            Some((*said, *heard - *said))
        })
        .collect()
}

/// What [`speak`] measured, down (engine to speaker) and up (microphone to
/// engine). A frame counts as said once it is whole, as it can go no
/// earlier, and as heard when it is taken: what is measured is what the way
/// adds to one queue between the two.
pub(super) struct Spoken {
    pub(super) down: Vec<(Instant, Duration)>,
    pub(super) up: Vec<(Instant, Duration)>,
    down_frames: (usize, usize),
    up_frames: (usize, usize),
}

/// Speaks both ways for `length`. With `paced` both listeners take a frame
/// as often as one lasts, as a speaker and the engine do; without, each as
/// it comes.
pub(super) fn speak(
    call: &Sounding,
    runtime: &tokio::runtime::Runtime,
    length: Duration,
    paced: bool,
) -> Spoken {
    const PERIOD: usize = 600 * MS;
    let until = Instant::now() + length;
    let speaker = call.ports.speaker.clone();
    let engine = call.ports.microphone.clone();
    let recorded = call.desk.recorded.clone();
    let played = call.desk.played.clone();
    let every = |ms| {
        let mut every = tokio::time::interval(Duration::from_millis(ms));
        every.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Burst);
        every
    };
    runtime.block_on(async move {
        let peer = tokio::spawn(async move {
            let (mut said, mut at, mut tick) = (Knocks::default(), 0, every(20));
            while Instant::now() < until {
                tick.tick().await;
                let slice = knocks(at, SAMPLES, PERIOD);
                at += SAMPLES;
                said.note(&slice);
                let _ = speaker.try_send(slice);
            }
            said
        });
        let person = tokio::spawn(async move {
            let (mut said, mut at, mut tick) = (Knocks::default(), 0, every(60));
            while Instant::now() < until {
                tick.tick().await;
                let frame = knocks(at, FRAME, PERIOD);
                at += FRAME;
                said.note(&frame);
                let _ = recorded.try_send(frame);
            }
            said
        });
        // The speaker takes a slice every 20 ms once it has one, as a
        // device does; the engine a microphone frame every 60.
        let listen = |from: async_channel::Receiver<Vec<i16>>, ms| async move {
            let (mut heard, mut tick) = (Knocks::default(), every(ms));
            let until = until + Duration::from_millis(300);
            while Instant::now() < until {
                if paced {
                    tick.tick().await;
                    if let Ok(samples) = from.try_recv() {
                        heard.note(&samples);
                    }
                } else if let Ok(Ok(samples)) =
                    tokio::time::timeout(Duration::from_millis(ms), from.recv()).await
                {
                    heard.note(&samples);
                }
            }
            heard
        };
        let speaker = tokio::spawn(listen(played, 20));
        let engine = tokio::spawn(listen(engine, 60));
        let (peer, person) = (peer.await.unwrap(), person.await.unwrap());
        let (speaker, engine) = (speaker.await.unwrap(), engine.await.unwrap());
        Spoken {
            down: delays(&peer, &speaker),
            up: delays(&person, &engine),
            down_frames: (peer.frames, speaker.frames),
            up_frames: (person.frames, engine.frames),
        }
    })
}

/// The middle of the delays of what was said after `from`.
#[track_caller]
pub(super) fn median(delays: &[(Instant, Duration)], from: Instant) -> Duration {
    let mut delays: Vec<Duration> = delays
        .iter()
        .filter(|(said, _)| *said >= from)
        .map(|(_, delay)| *delay)
        .collect();
    delays.sort();
    assert!(!delays.is_empty(), "something is heard");
    delays[delays.len() / 2]
}

/// The delay a call may have on a quiet network, with room for a busy
/// computer that runs the other tests.
/// Windows' timers wake up to 15 ms late at each step of the relay, which on
/// a narrow network adds up; without the pacing it would be seconds.
pub(super) const SOON: Duration = Duration::from_millis(if cfg!(windows) { 400 } else { 250 });

fn both_ways(set: impl FnOnce(&Weather)) {
    let server = server(true);
    let runtime = desktop_runtime();
    let mut call = sounding(&server, &runtime, set);
    let began = Instant::now();
    let spoken = speak(&call, &runtime, Duration::from_secs(4), true);
    let (down, up) = (median(&spoken.down, began), median(&spoken.up, began));
    assert!(down < SOON && up < SOON, "{down:?} down, {up:?} up");
    // Most of it is there, neither thinned out nor padded.
    for (said, heard) in [spoken.down_frames, spoken.up_frames] {
        assert!(heard * 10 >= said * 8, "{heard} of {said} frames");
        assert!(heard <= said + said / 10 + 10, "{heard} of {said} frames");
    }
    // The control channel answers with the sound on.
    assert!(runtime.block_on(call.desk.ping()) < Duration::from_secs(1));
    // The call ends: the desktop's task is told at once.
    call.media.shutdown();
    let ended = runtime.block_on(async {
        tokio::time::timeout(Duration::from_secs(2), call.desk.ended.recv()).await
    });
    assert_eq!(ended.unwrap(), Some(Ending::Over));
}

#[test]
fn a_calls_sound_goes_both_ways_over_quic() {
    both_ways(|_| {});
}

/// Lost, late and overtaken datagrams cost a little of the voice, and no
/// delay that grows.
#[test]
fn loss_and_reordering_are_covered_up() {
    both_ways(|weather| {
        weather.loss.store(30, Ordering::SeqCst);
        weather.jitter.store(30, Ordering::SeqCst);
    });
}

/// UDP goes nowhere, as on many a guest network: the call comes up on the
/// connection.
#[test]
fn a_call_goes_over_the_connection_where_udp_is_blocked() {
    both_ways(|weather| weather.no_udp.store(true, Ordering::SeqCst));
}

/// A second of nothing, after which TCP delivers all of it at once: the
/// sound held up is not played late, and what follows is as prompt as
/// before.
#[test]
fn a_stall_on_the_connection_leaves_no_delay() {
    let server = server(true);
    let runtime = desktop_runtime();
    let mut call = sounding(&server, &runtime, |weather| {
        weather.no_udp.store(true, Ordering::SeqCst);
    });
    let weather = call.weather.clone();
    let began = Instant::now();
    let stall = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(2));
        weather.stalled.store(true, Ordering::SeqCst);
        std::thread::sleep(Duration::from_millis(1200));
        weather.stalled.store(false, Ordering::SeqCst);
    });
    let spoken = speak(&call, &runtime, Duration::from_secs(8), true);
    stall.join().unwrap();
    let after = began + Duration::from_millis(4500);
    let (down, up) = (median(&spoken.down, after), median(&spoken.up, after));
    assert!(down < SOON && up < SOON, "{down:?} down, {up:?} up");
    assert!(runtime.block_on(call.desk.ping()) < Duration::from_secs(1));
}

/// A call over QUIC goes on over the connection when UDP stops.
#[test]
fn a_call_moves_to_the_connection_when_udp_stops() {
    let server = server(true);
    let runtime = desktop_runtime();
    let call = sounding(&server, &runtime, |_| {});
    assert!(call.weather.up.load(Ordering::SeqCst) > 0, "over QUIC");
    speak(&call, &runtime, Duration::from_secs(1), true);
    call.weather.no_udp.store(true, Ordering::SeqCst);
    let began = Instant::now();
    let spoken = speak(&call, &runtime, Duration::from_secs(6), true);
    let after = began + Duration::from_millis(3500);
    assert!(median(&spoken.down, after) < SOON);
    assert!(median(&spoken.up, after) < SOON);
}

/// UDP stops one way only, which only the end that hears nothing can tell:
/// the call goes on over the connection, both ways.
fn one_way(set: impl FnOnce(&Weather)) {
    let server = server(true);
    let runtime = desktop_runtime();
    let mut call = sounding(&server, &runtime, |_| {});
    speak(&call, &runtime, Duration::from_secs(1), true);
    assert!(call.desk.told.try_recv().is_err());
    set(&call.weather);
    let began = Instant::now();
    let spoken = speak(&call, &runtime, Duration::from_secs(7), true);
    let after = began + Duration::from_millis(4000);
    assert!(median(&spoken.down, after) < SOON);
    assert!(median(&spoken.up, after) < SOON);
    // The next call is told not to try UDP.
    assert!(matches!(
        call.desk.told.try_recv(),
        Ok(Told::NoUdp { server }) if server.ip().is_loopback()
    ));
    assert!(call.desk.ended.try_recv().is_err(), "it goes on");
    let commands = server.commands("1");
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, Command::OnCall { .. }))
    );
}

#[test]
fn a_call_moves_when_udp_stops_reaching_the_desktop() {
    one_way(|weather| weather.no_down.store(true, Ordering::SeqCst));
}

#[test]
fn a_call_moves_when_udp_stops_reaching_the_server() {
    one_way(|weather| weather.no_up.store(true, Ordering::SeqCst));
}

/// Large files go both ways on the connection the call is on, over a
/// network they fill: the sound is as prompt as without them, and they still
/// get through. How much of the network they get on a machine that has time
/// is `pace::tests`' to say: on a busy one marks come late, and a file waits.
#[test]
fn a_large_file_leaves_the_sound_alone() {
    let server = server(true);
    let runtime = desktop_runtime();
    let mut call = sounding(&server, &runtime, |weather| {
        weather.no_udp.store(true, Ordering::SeqCst);
        // 8 Mbit/s.
        weather.carries.store(1000, Ordering::SeqCst);
    });
    let path = server_dirs(&server, "1").media_cache_dir().join("m1.mp4");
    fixture(&path, 24 << 20);
    server.emit("1", media_event("m1", &path));
    let blob =
        runtime.block_on(async { tokio::time::timeout(PATIENCE, call.desk.files.recv()).await });
    let request = Request {
        id: RequestId(9),
        account: Some(RemoteAccountId("1".into())),
        body: RequestBody::Blob(BlobRequest::Fetch {
            blob: blob.unwrap().unwrap(),
        }),
    };
    call.desk.frames.send(Frame::Request(request)).unwrap();
    for chunk in chunks(77, &vec![7; 96 * BLOB_CHUNK]) {
        call.desk.uploads.send(chunk).unwrap();
    }
    let began = Instant::now();
    let spoken = speak(&call, &runtime, Duration::from_secs(8), true);
    let after = began + Duration::from_secs(1);
    let (down, up) = (median(&spoken.down, after), median(&spoken.up, after));
    assert!(down < SOON && up < SOON, "{down:?} down, {up:?} up");
    let fetched = call.desk.fetched.load(Ordering::SeqCst);
    let could = 1000 * began.elapsed().as_millis() as u64;
    assert!(fetched * 12 > could, "{fetched} of {could} bytes");
}

/// A desktop whose task is gone while its connection stands leaves the call
/// without sound, and the server hangs it up rather than keep it open.
#[test]
fn a_call_without_its_desktops_sound_is_hung_up() {
    let server = server(true);
    let runtime = desktop_runtime();
    let call = sounding(&server, &runtime, |_| {});
    let began = Instant::now();
    call.desk.recorded.close();
    assert_eq!(asked(&server), (call.generation, CallRequest::Hangup));
    assert!(began.elapsed() < LOST_AFTER + Duration::from_secs(4));
    drop(call);
}

/// A whole desktop, its devices the fake ones: what the peer says reaches
/// the speaker, the microphone reaches the engine, the pickers and the
/// speaker's mute stay here, and the end closes the devices.
#[test]
fn a_window_takes_a_call_with_its_own_devices() {
    let voice = (0..16_000)
        .map(|at| (at as f32 * 300.0 * std::f32::consts::TAU / 16_000.0).sin() * 0.4)
        .collect();
    let (_devices, speaker) = fake::install(voice, 1, 16_000, (16_000, 1));
    let server = server(true);
    let folder = scratch();
    let (_link, backend) = desktop(&server, folder.path());
    let ringing = next_generation();
    let desks = desks(&server);
    worker_says(
        &server,
        ringing,
        CallDirection::Incoming,
        CallPhase::Incoming,
    );
    let shown = call(&backend);
    backend.send(Command::AnswerCall);
    assert_eq!(asked(&server), (ringing, CallRequest::Answer));
    wait_until("the speaker opens", || speaker.opened_count() == 1);
    let mut media = desks.devices(ringing);
    let media_open = server.runtime.block_on(media.prepare(MediaOpen::default()));
    assert!(media_open.is_ok());
    let ports = media.open_audio(None, None);
    worker_says(&server, ringing, CallDirection::Incoming, CallPhase::Active);
    assert_eq!(call(&backend).phase, CallPhase::Active);

    let loud = |samples: &[f32]| samples.iter().any(|sample| sample.abs() > 0.05);
    let say = |ports: &AudioPorts| {
        for index in 0..25 {
            let slice = crate::remote::media::voice::hum(index * SAMPLES, SAMPLES);
            let _ = ports.speaker.try_send(slice);
            std::thread::sleep(Duration::from_millis(20));
        }
    };
    say(&ports);
    wait_until("the peer is heard", || {
        speaker.written().iter().any(|block| loud(block))
    });
    let deadline = Instant::now() + PATIENCE;
    loop {
        assert!(Instant::now() < deadline, "the person is heard");
        if let Ok(frame) = ports.microphone.try_recv()
            && frame.iter().any(|sample| sample.unsigned_abs() > 300)
        {
            assert_eq!(frame.len(), FRAME);
            break;
        }
        std::thread::sleep(Duration::from_millis(5));
    }

    // Silencing the speaker is this computer's own affair.
    backend.send(Command::SetCallSpeakerMuted(true));
    let muted = call(&backend);
    assert!(muted.speaker_muted);
    assert_eq!(muted.generation, shown.generation);
    std::thread::sleep(Duration::from_millis(400));
    let before = speaker.written_count();
    say(&ports);
    assert!(
        !speaker.written()[before..].iter().any(|block| loud(block)),
        "nothing is heard"
    );
    // So is another speaker, while the server's own news keep both.
    backend.send(Command::SetCallSpeaker(Some("desk speakers".into())));
    assert_eq!(call(&backend).speaker.as_deref(), Some("desk speakers"));
    wait_until("the other speaker opens", || {
        speaker.opened().last() == Some(&Some("desk speakers".into()))
    });
    worker_says(&server, ringing, CallDirection::Incoming, CallPhase::Active);
    let update = call(&backend);
    assert!(update.speaker_muted);
    assert_eq!(update.speaker.as_deref(), Some("desk speakers"));
    // The microphone's mute goes to the engine, which tells the peer.
    backend.send(Command::SetCallMuted(true));
    assert_eq!(asked(&server), (ringing, CallRequest::Mute(true)));
    // And what it hears stays here, whatever the server says of it.
    std::thread::sleep(Duration::from_millis(500));
    while ports.microphone.try_recv().is_ok() {}
    std::thread::sleep(Duration::from_millis(500));
    assert!(
        ports.microphone.try_recv().is_err(),
        "a muted microphone is not sent"
    );
    worker_says(&server, ringing, CallDirection::Incoming, CallPhase::Active);
    assert!(call(&backend).muted);
    backend.send(Command::SetCallMuted(false));
    assert_eq!(asked(&server), (ringing, CallRequest::Mute(false)));
    wait_until("the person is heard again", || {
        ports
            .microphone
            .try_recv()
            .is_ok_and(|frame| frame.iter().any(|sample| sample.unsigned_abs() > 300))
    });

    media.shutdown();
    worker_says(&server, ringing, CallDirection::Incoming, CallPhase::Ended);
    assert!(!call(&backend).phase.is_live());
    wait_until("the speaker is let go", || {
        let written = speaker.written_count();
        std::thread::sleep(Duration::from_millis(200));
        speaker.written_count() == written
    });
}

/// Hanging up lets the microphone and the speaker go at once, also when the
/// server never says that the call is over.
#[test]
fn hanging_up_closes_the_microphone_whatever_the_server_says() {
    let (_devices, speaker) = fake::install(vec![0.3; 1600], 1, 16_000, (16_000, 1));
    let server = server(true);
    let folder = scratch();
    let (_link, backend) = desktop(&server, folder.path());
    let ringing = next_generation();
    let desks = desks(&server);
    worker_says(
        &server,
        ringing,
        CallDirection::Incoming,
        CallPhase::Incoming,
    );
    call(&backend);
    backend.send(Command::AnswerCall);
    assert_eq!(asked(&server), (ringing, CallRequest::Answer));
    let mut media = desks.devices(ringing);
    let opened = server.runtime.block_on(media.prepare(MediaOpen::default()));
    assert!(opened.is_ok());
    let ports = media.open_audio(None, None);
    worker_says(&server, ringing, CallDirection::Incoming, CallPhase::Active);
    call(&backend);
    wait_until("the person is heard", || {
        ports.microphone.try_recv().is_ok()
    });

    backend.send(Command::HangupCall);
    assert_eq!(asked(&server), (ringing, CallRequest::Hangup));
    // The worker says nothing more, and the engine goes on.
    wait_until("the speaker is let go", || {
        let written = speaker.written_count();
        std::thread::sleep(Duration::from_millis(200));
        speaker.written_count() == written
    });
    while ports.microphone.try_recv().is_ok() {}
    std::thread::sleep(Duration::from_millis(300));
    assert!(ports.microphone.try_recv().is_err(), "nothing is heard");
    media.shutdown();
}

/// Without a microphone the call is not taken: the server never hears that
/// anyone tried, and the window says why.
#[test]
fn a_computer_without_devices_takes_no_call() {
    let _none = fake::none();
    let server = server(true);
    let folder = scratch();
    let (_link, backend) = desktop(&server, folder.path());
    let generation = next_generation();
    backend.send(start_call(generation));
    let mut said = false;
    let mut failed = None;
    wait_until("the window hears", || {
        for event in backend.poll() {
            match event {
                Event::Error(text) => said |= text.contains("no microphone is available"),
                Event::Call(update) => failed = Some(update),
                _ => {}
            }
        }
        said && failed.is_some()
    });
    let failed = failed.unwrap();
    assert_eq!(failed.generation, generation);
    assert_eq!(failed.outcome, Some(CallOutcome::Failed));
    std::thread::sleep(QUIET);
    let commands = server.commands("1");
    assert!(
        !commands
            .iter()
            .any(|command| matches!(command, Command::StartCall { .. }))
    );
}

/// The processor time of the threads named `name`, in seconds.
#[cfg(target_os = "linux")]
pub(super) fn processor_time(name: &str) -> f64 {
    let mut ticks = 0;
    for thread in std::fs::read_dir("/proc/self/task").unwrap().flatten() {
        let Ok(stat) = std::fs::read_to_string(thread.path().join("stat")) else {
            continue;
        };
        let (Some(open), Some(close)) = (stat.find('('), stat.rfind(')')) else {
            continue;
        };
        if stat[open + 1..close].starts_with(name) {
            let fields: Vec<&str> = stat[close + 2..].split(' ').collect();
            ticks += fields[11].parse::<u64>().unwrap() + fields[12].parse::<u64>().unwrap();
        }
    }
    ticks as f64 / 100.0
}

/// Measures the way: `cargo test --release --all-features --lib -- --ignored
/// --nocapture call_sound_bench`. Prints, for each weather, the delay each
/// direction adds, its bitrate on the wire and the server's processor time.
#[cfg(target_os = "linux")]
#[test]
#[ignore = "a measurement, about two and a half minutes"]
fn call_sound_bench() {
    let length = Duration::from_secs(20);
    let weathers = [
        ("QUIC, clean", 0, 0, false),
        ("QUIC, 30 ms jitter", 0, 30, false),
        ("QUIC, 1% loss", 10, 0, false),
        ("QUIC, 1% loss, 30 ms jitter", 10, 30, false),
        ("QUIC, 3% loss, 30 ms jitter", 30, 30, false),
        ("the connection, clean", 0, 0, true),
    ];
    for (name, loss, jitter, no_udp) in weathers {
        let server = server(true);
        let runtime = desktop_runtime();
        let call = sounding(&server, &runtime, |weather| {
            weather.loss.store(loss, Ordering::SeqCst);
            weather.jitter.store(jitter, Ordering::SeqCst);
            weather.no_udp.store(no_udp, Ordering::SeqCst);
        });
        let bytes = || {
            (
                call.weather.down.load(Ordering::SeqCst),
                call.weather.up.load(Ordering::SeqCst),
            )
        };
        let (before, processor) = (bytes(), processor_time("tokio-"));
        let began = Instant::now();
        let spoken = speak(&call, &runtime, length, false);
        let took = began.elapsed().as_secs_f64();
        let after = bytes();
        let used = processor_time("tokio-") - processor;
        let rate = |bytes: u64| bytes as f64 * 8.0 / took / 1000.0;
        let show = |delays: &[(Instant, Duration)]| {
            let mut delays: VecDeque<u128> =
                delays.iter().map(|(_, delay)| delay.as_millis()).collect();
            delays.make_contiguous().sort_unstable();
            let at = |part: usize| delays[(delays.len() - 1) * part / 100];
            format!("{} ms (p95 {})", at(50), at(95))
        };
        println!(
            "{name}: down {}, {:.0} kbit/s, {}/{} frames; up {}, {:.0} kbit/s, {}/{} frames; \
             server {:.2}% of a core",
            show(&spoken.down),
            rate(after.0 - before.0),
            spoken.down_frames.1,
            spoken.down_frames.0,
            show(&spoken.up),
            rate(after.1 - before.1),
            spoken.up_frames.1,
            spoken.up_frames.0,
            used / took * 100.0
        );
        call.desk.pump.abort();
    }
}
