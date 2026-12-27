//! The server's end of a call's media (ADR-010, steps 6.3 to 6.6): what
//! carries it between the engine and the desktop the call belongs to.
//!
//! The hub hands each call that asks for devices to a task of its own
//! ([`MediaDesk::seat`], [`carry`]). The desktop is told a stream number and
//! a token ([`CallMedia`](crate::remote::wire::CallMedia)) and brings its
//! sound either over QUIC, showing the token, or on its own connection under
//! that number. Only then is the engine told the devices are open, so a call
//! is not answered before its sound has a way.
//!
//! The token is 256 random bits, kept here as its SHA-256 only. It lets in
//! one QUIC connection, within [`TOKEN_LIFE`], for the one call it was made
//! for and the one device whose connection that call belongs to: whoever
//! shows it first uses it up, whether or not the rest is right. On its own
//! connection the desktop has already proved who it is, and a stream number
//! only counts on the connection it was given to.
//!
//! The UDP port answers nobody while no call is waiting for its desktop
//! ([`accept`]). While one is, an address is made to prove it is its own
//! before any handshake is paid for, handshakes are few and short, and an
//! address that shows wrong tokens is refused for a while.
//!
//! Pictures pass through whole and unread. What the engine wants of the
//! camera goes to the desktop as one state that is said again until it is
//! answered (`Camera`), and the engine's reports on our video go along, to
//! the rate control beside the encoder.
//!
//! A call whose desktop goes silent for [`LOST_AFTER`](crate::remote::media::LOST_AFTER) is over: the hub
//! hangs it up. One whose desktop only lost its connection, while its media
//! still comes over QUIC, keeps its seat for a while, for that same device
//! to come back to ([`MediaDesk::forget`], [`MediaDesk::rejoin`]). Nothing
//! here logs whose call it is, and nothing here writes a frame anywhere.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::mpsc;

use super::ConnectionId;
use super::doorway::Doorway;
use super::rate_limit::RateLimiter;
use crate::calls::VideoTick;
use crate::calls::bridge::{ANSWER_LIMIT, Answer, DesktopEnd, DeviceRequest, Fed};
use crate::calls::frames;
use crate::remote::codec::MediaPacket;
use crate::remote::media::control::{Control, Have, Want, bounded};
use crate::remote::media::hop::{Heard, Hop, Message, Picture};
use crate::remote::media::packet::Sound;
use crate::remote::media::queue::MediaQueue;
use crate::remote::media::uplink::Uplink;
use crate::remote::media::video::{MAX_SENDER, Unit};
use crate::remote::media::voice::{SAMPLES, Voice};
use crate::remote::media::{KEEP, LOG_EVERY, QUIC_SILENT, quic};
use crate::remote::wire::{DeviceId, Secret};

/// How long a call's token lets a connection in: as long as the engine
/// waits for the desktop.
pub const TOKEN_LIFE: Duration = ANSWER_LIMIT;

/// How many QUIC handshakes may wait at once, and how many from one address.
const PENDING: usize = 16;
const PENDING_PER_ADDRESS: usize = 4;
/// How long one has, its token included.
const HANDSHAKE: Duration = Duration::from_secs(5);
/// Packets from the desktop's own connection waiting for the call's task: a
/// keyframe's pieces and more.
const ARRIVALS: usize = 256;
/// How often the peer is asked for a keyframe at most, for pictures the
/// desktop lacks, and the desktop for those the engine does.
const ASK_EVERY: Duration = Duration::from_millis(500);

/// The engine's frames waiting that count as a delay rather than jitter,
/// and over how many frames before one goes.
const STANDING: usize = 2;
const STANDING_FRAMES: u32 = 25;

/// Something for a call from its desktop.
pub enum Arrival {
    /// A QUIC connection that showed the call's token.
    Quic(quic::Link),
    /// A packet on the desktop's own connection.
    Packet(Vec<u8>),
    /// The desktop is back on another connection.
    Rejoined(Arc<MediaQueue>),
}

struct Seat {
    /// The token's digest, until it is shown.
    token: Option<[u8; 32]>,
    expires: Instant,
    device: DeviceId,
    connection: ConnectionId,
    /// The call's number on this server.
    call: u64,
    /// When the desktop was last heard over QUIC, in milliseconds since the
    /// desk began; zero while that is not the way.
    flowing: Arc<AtomicU64>,
    arrivals: mpsc::Sender<Arrival>,
}

/// The calls waiting for or carrying their desktop's sound.
pub struct MediaDesk {
    /// By stream number, which no two calls of this process share.
    seats: Mutex<HashMap<u32, Seat>>,
    next: AtomicU32,
    /// The server listens for QUIC.
    quic: AtomicBool,
    began: Instant,
}

impl Default for MediaDesk {
    fn default() -> Self {
        // Not where the last process began, so a desktop that asks for a
        // call from before a restart names none of this one's.
        let mut first = [0; 4];
        let _ = getrandom::fill(&mut first);
        Self {
            seats: Mutex::default(),
            next: AtomicU32::new(u32::from_be_bytes(first) >> 2),
            quic: AtomicBool::new(false),
            began: Instant::now(),
        }
    }
}

/// One call's place: its number and token for the desktop, and what
/// arrives for it. Dropping it gives the place up.
pub struct Reservation {
    desk: Arc<MediaDesk>,
    flowing: Arc<AtomicU64>,
    pub stream: u32,
    pub token: Secret,
    /// Whether QUIC is worth trying.
    pub quic: bool,
    arrivals: mpsc::Receiver<Arrival>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.desk.lock().remove(&self.stream);
    }
}

impl Reservation {
    /// The desktop was heard over QUIC so long ago, or that is not the way
    /// (any more).
    fn flows(&self, over_quic: Option<Duration>) {
        let heard = over_quic.map_or(0, |ago| {
            let ago = ago.as_millis() as u64;
            self.desk.now().saturating_sub(ago).max(1)
        });
        self.flowing.store(heard, Ordering::Relaxed);
    }
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl MediaDesk {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<u32, Seat>> {
        self.seats
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn now(&self) -> u64 {
        self.began.elapsed().as_millis() as u64 + 1
    }

    /// The server listens for QUIC, or no longer does.
    pub fn listens(&self, listening: bool) {
        self.quic.store(listening, Ordering::Relaxed);
    }

    /// Makes a place for the call `call` of `connection`, which `device`
    /// holds. `None` if the system has no randomness to give.
    pub fn seat(
        self: &Arc<Self>,
        connection: ConnectionId,
        device: DeviceId,
        call: u64,
    ) -> Option<Reservation> {
        self.seat_for(connection, device, call, TOKEN_LIFE)
    }

    fn seat_for(
        self: &Arc<Self>,
        connection: ConnectionId,
        device: DeviceId,
        call: u64,
        life: Duration,
    ) -> Option<Reservation> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).ok()?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let stream = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, arrivals) = mpsc::channel(ARRIVALS);
        let flowing = Arc::new(AtomicU64::new(0));
        self.lock().insert(
            stream,
            Seat {
                token: Some(digest(&token)),
                expires: Instant::now() + life,
                device,
                connection,
                call,
                flowing: flowing.clone(),
                arrivals: sender,
            },
        );
        Some(Reservation {
            desk: self.clone(),
            flowing,
            stream,
            token: Secret::new(token),
            quic: self.quic.load(Ordering::Relaxed),
            arrivals,
        })
    }

    /// A packet of a call's on `connection`. One for no call of that
    /// connection, or that its task is too far behind to take, is dropped.
    pub fn packet(&self, connection: ConnectionId, packet: MediaPacket) {
        if let Some(seat) = self
            .lock()
            .get(&packet.stream)
            .filter(|seat| seat.connection == connection)
        {
            let _ = seat.arrivals.try_send(Arrival::Packet(packet.packet));
        }
    }

    /// `connection` is gone, and its calls' media with it, except with
    /// `grace` where that still comes over QUIC: the calls returned keep
    /// their seat, for their device to come back.
    pub fn forget(&self, connection: ConnectionId, grace: bool) -> Vec<u64> {
        let now = self.now();
        let recent = QUIC_SILENT.as_millis() as u64;
        let mut kept = Vec::new();
        self.lock().retain(|_, seat| {
            if seat.connection != connection {
                return true;
            }
            let heard = seat.flowing.load(Ordering::Relaxed);
            let keep = grace && heard > 0 && now.saturating_sub(heard) < recent;
            if keep {
                kept.push(seat.call);
            }
            keep
        });
        kept
    }

    /// The server stops, and every call with it.
    pub fn close(&self) {
        self.lock().clear();
    }

    /// Devices that were revoked hold no call.
    pub fn revoke(&self, devices: &[DeviceId]) {
        self.lock()
            .retain(|_, seat| !devices.contains(&seat.device));
    }

    /// `device` is back on `connection` and goes on with the call whose
    /// media is `stream`, if that is its own: the call and the connection it
    /// had.
    pub fn rejoin(
        &self,
        stream: u32,
        device: &DeviceId,
        connection: ConnectionId,
        queue: Arc<MediaQueue>,
    ) -> Option<(u64, ConnectionId)> {
        let mut seats = self.lock();
        let seat = seats
            .get_mut(&stream)
            .filter(|seat| seat.device == *device)?;
        seat.arrivals.try_send(Arrival::Rejoined(queue)).ok()?;
        let before = std::mem::replace(&mut seat.connection, connection);
        Some((seat.call, before))
    }

    /// Whether any call waits for a QUIC connection.
    fn expects(&self) -> bool {
        let now = Instant::now();
        self.lock()
            .values()
            .any(|seat| seat.token.is_some() && seat.expires > now)
    }

    /// Uses up the token `ticket` shows. The call it is for, if it is still
    /// good and the device's own.
    fn redeem(&self, ticket: &quic::Ticket) -> Option<mpsc::Sender<Arrival>> {
        let shown = digest(ticket.token.expose());
        let mut seats = self.lock();
        let seat = seats.values_mut().find(|seat| seat.token == Some(shown))?;
        seat.token = None;
        (seat.expires > Instant::now() && seat.device == ticket.device)
            .then(|| seat.arrivals.clone())
    }

    /// The call's sound comes another way: its token lets nobody in.
    fn withdraw(&self, stream: u32) {
        if let Some(seat) = self.lock().get_mut(&stream) {
            seat.token = None;
        }
    }
}

/// Takes the QUIC connections of the desktops that calls wait for. Runs
/// until the endpoint closes.
pub async fn accept(endpoint: quinn::Endpoint, desk: Arc<MediaDesk>) {
    let doorway = Doorway::new(PENDING, PENDING_PER_ADDRESS);
    let limits = Arc::new(Mutex::new(RateLimiter::default()));
    while let Some(incoming) = endpoint.accept().await {
        if !desk.expects() {
            incoming.ignore();
            continue;
        }
        if !incoming.remote_address_validated() {
            let _ = incoming.retry();
            continue;
        }
        let address = incoming.remote_address().ip();
        let refused = limits
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
            .check(address, Instant::now())
            .is_some();
        let Some(place) = doorway.enter(address) else {
            incoming.refuse();
            continue;
        };
        if refused {
            incoming.refuse();
            continue;
        }
        let (desk, limits) = (desk.clone(), limits.clone());
        tokio::spawn(async move {
            let _place = place;
            let Ok(Some(connection)) =
                tokio::time::timeout(HANDSHAKE, async { incoming.await.ok() }).await
            else {
                log::debug!("a call's connection did not finish its handshake");
                return;
            };
            let admitted = tokio::time::timeout(HANDSHAKE, async {
                let (ticket, asking) = quic::ticket(&connection).await?;
                let arrivals = desk.redeem(&ticket)?;
                Some((arrivals, asking.take().await?))
            })
            .await
            .ok()
            .flatten();
            match admitted {
                Some((arrivals, link)) => {
                    let _ = arrivals.send(Arrival::Quic(link)).await;
                }
                None => {
                    log::info!("a call's connection was refused: no token of a waiting call");
                    connection.close(quic::REFUSED, &[]);
                    limits
                        .lock()
                        .unwrap_or_else(|poison| poison.into_inner())
                        .fail(address, Instant::now());
                }
            }
        });
    }
}

/// How a call's sound ended here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Ending {
    /// The call is over.
    Over,
    /// The desktop went away or silent while the call was up.
    Lost,
}

/// What the engine wants of the desktop's camera, and what it has of it.
#[derive(Default)]
struct Camera {
    want: Want,
    /// Whether the desktop said it heard.
    answered: bool,
    /// The engine waits for the desktop's word.
    waiting: Option<Answer>,
    /// The call has video, both ends agreed.
    up: bool,
    /// The camera whose pictures the engine is given.
    source: Option<u32>,
    /// Pictures are let go up to the next keyframe.
    broken: bool,
    /// Pictures the engine was too far behind to take.
    behind: u64,
    /// When the desktop, and the peer, was last asked for a keyframe.
    wanted: Option<Instant>,
    asked: Option<Instant>,
}

impl Camera {
    /// The engine wants something else. An answer still waited for has no
    /// one to hear it any more.
    fn wants(&mut self, video: bool, camera: bool, waiting: Option<Answer>) {
        self.want = Want {
            id: self.want.id + 1,
            video,
            camera,
        };
        self.answered = false;
        self.waiting = waiting;
    }

    /// Says what is wanted to a desktop that has not said it heard.
    fn say(&self, hop: &mut Hop) {
        if self.want.id > 0 && !self.answered {
            hop.tell(&Control::Want(self.want));
        }
    }

    /// The desktop's word on what it was asked.
    fn has(&mut self, have: Have, end: &DesktopEnd, hop: &mut Hop) {
        if have.id != self.want.id {
            return;
        }
        self.answered = true;
        let Some(answer) = self.waiting.take() else {
            if !have.camera {
                end.camera_stopped();
            }
            return;
        };
        let camera = have.camera;
        let heard = match have.refused {
            Some(reason) => {
                answer.refused(reason);
                false
            }
            None => {
                if camera {
                    end.new_camera();
                }
                answer.opened(camera)
            }
        };
        if !heard {
            // The engine goes on as it was before it asked: with the peer's
            // pictures if it had them.
            self.wants(self.up, false, None);
            self.say(hop);
            return;
        }
        self.up = true;
    }

    /// Hands the engine a picture of the desktop's camera.
    fn picture(&mut self, unit: Unit, end: &DesktopEnd, hop: &mut Hop) {
        if !self.want.camera || self.waiting.is_some() {
            return;
        }
        if self.source != Some(unit.source) {
            // Another camera, or the first: what the one before left in the
            // engine's queue goes.
            self.source = Some(unit.source);
            self.broken = true;
            end.new_camera();
        }
        if self.broken && !unit.keyframe {
            // Its keyframe came before the engine took any, or was let go.
            let now = Instant::now();
            if self.wanted.is_none_or(|at| now >= at + ASK_EVERY) {
                self.wanted = Some(now);
                hop.tell(&Control::Keyframe { behind: false });
            }
            return;
        }
        // Its way here is half a round trip more.
        let way = hop.round_trip().unwrap_or_default() / 2;
        let captured = Instant::now()
            .checked_sub(Duration::from_millis(u64::from(unit.age_ms)) + way)
            .unwrap_or_else(Instant::now);
        self.broken = false;
        if end.camera(frames::camera_frame(unit.data, unit.timestamp, captured)) == Fed::Behind {
            self.behind += 1;
            self.broken = true;
            self.wanted = Some(Instant::now());
            hop.tell(&Control::Keyframe { behind: true });
        }
    }

    /// Asks the peer for a keyframe, unless that was only just done.
    fn ask_peer(&mut self, end: &DesktopEnd) {
        let now = Instant::now();
        if self.asked.is_none_or(|at| now >= at + ASK_EVERY) {
            self.asked = Some(now);
            end.picture(VideoTick::Lost);
        }
    }
}

/// Carries one call's media until the call or the desktop is done.
pub async fn carry(
    end: DesktopEnd,
    mut place: Reservation,
    queue: Arc<MediaQueue>,
    patience: Duration,
) -> Ending {
    let (Ok(mut voice), Ok(mut uplink)) = (Voice::new(), Uplink::new()) else {
        log::warn!("Opus did not start; a call has no sound");
        return Ending::Lost;
    };
    let mut hop = Hop::new(queue, place.stream);
    let mut camera = Camera::default();
    let mut opening = None;
    let mut came = false;
    let mut slices: Vec<i16> = Vec::with_capacity(2 * SAMPLES);
    let mut standing = Standing::default();
    let mut keep = tokio::time::interval(KEEP);
    keep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut logged = Instant::now();
    let ending = loop {
        let due = uplink.due();
        let frame_due = async {
            match due {
                Some(due) => tokio::time::sleep_until(due.into()).await,
                None => std::future::pending().await,
            }
        };
        let heard = tokio::select! {
            request = end.request() => {
                match request {
                    None => break Ending::Over,
                    // Until the desktop's sound is here.
                    Some(DeviceRequest::Open { video: false, answer }) => {
                        // A desktop that opened its camera lets it go.
                        camera.wants(false, false, None);
                        camera.say(&mut hop);
                        if hop.is_up() {
                            answer.opened(false);
                        } else {
                            opening = Some(answer);
                        }
                    }
                    Some(
                        DeviceRequest::Open { answer, .. }
                        | DeviceRequest::StartVideo(answer)
                        | DeviceRequest::ResumeCamera(answer),
                    ) => {
                        camera.wants(true, true, Some(answer));
                        camera.say(&mut hop);
                    }
                    Some(DeviceRequest::PauseCamera) => {
                        camera.wants(camera.want.video, false, None);
                        camera.say(&mut hop);
                    }
                    Some(DeviceRequest::StopVideo) => {
                        camera.wants(false, false, None);
                        camera.up = false;
                        camera.say(&mut hop);
                    }
                    Some(DeviceRequest::Signal(signal)) => {
                        hop.tell(&Control::Signal(bounded(signal)));
                    }
                }
                continue;
            }
            slice = end.speaker() => {
                let Some(slice) = slice else {
                    break Ending::Over;
                };
                slices.extend(slice);
                let whole = slices.len() / SAMPLES * SAMPLES;
                for samples in slices.as_chunks::<SAMPLES>().0 {
                    if let Some(sound) = voice.packet(samples, hop.clock()) {
                        hop.sound(sound);
                    }
                }
                slices.drain(..whole);
                continue;
            }
            frame = end.peer_video() => {
                let Some(frame) = frame else {
                    break Ending::Over;
                };
                if camera.want.video {
                    let went = hop.picture(Picture {
                        source: 0,
                        timestamp: frame.timestamp,
                        age: Duration::ZERO,
                        keyframe: frame.keyframe,
                        orientation: frame.orientation,
                        sender: frame.sender.as_ref().map(frames::sender_text),
                        data: frame.data,
                    });
                    if !went {
                        camera.ask_peer(&end);
                    }
                }
                continue;
            }
            arrival = place.arrivals.recv() => match arrival {
                None => break Ending::Lost,
                Some(Arrival::Quic(link)) => {
                    log::info!("a call's media goes over QUIC");
                    hop.use_quic(link);
                    camera.say(&mut hop);
                    Heard::Nothing
                }
                Some(Arrival::Packet(bytes)) => {
                    if hop.is_quic() || !hop.is_up() {
                        log::info!("a call's media goes over the desktop's connection");
                        place.desk.withdraw(place.stream);
                        hop.use_connection();
                        camera.say(&mut hop);
                    }
                    hop.carried(&bytes)
                }
                Some(Arrival::Rejoined(queue)) => {
                    log::info!("a call's desktop is back");
                    hop.reconnected(queue);
                    continue;
                }
            },
            heard = hop.next() => match heard {
                Heard::Gone { .. } => {
                    // The desktop may still come back on its connection.
                    log::info!("a call's QUIC connection was lost");
                    place.flows(None);
                    continue;
                }
                heard => heard,
            },
            () = frame_due => {
                if let Some(frame) = uplink.flush(Instant::now()) {
                    standing.feed(&end, frame);
                }
                continue;
            }
            _ = keep.tick() => {
                // Until it comes the engine itself waits, only so long.
                let asked = opening.is_some() || camera.waiting.is_some();
                if (came || !asked) && hop.silent() >= patience {
                    break Ending::Lost;
                }
                if hop.is_quic() && hop.silent() >= QUIC_SILENT {
                    // The desktop may hear this end and not know it is not
                    // heard: a packet on its connection says so.
                    log::info!("nothing arrives over a call's QUIC; its media moves");
                    place.desk.withdraw(place.stream);
                    hop.use_connection();
                }
                hop.tick();
                camera.say(&mut hop);
                if hop.take_dropped() > 0 {
                    camera.ask_peer(&end);
                }
                if logged.elapsed() >= LOG_EVERY {
                    logged = Instant::now();
                    log::info!("[CALL] {}", describe(&hop, &uplink, &standing, &camera));
                }
                continue;
            }
        };
        came = true;
        place.flows(hop.is_quic().then(|| hop.silent()));
        if let Some(answer) = opening.take() {
            answer.opened(false);
        }
        match heard {
            Heard::Sound(sound) => hear(&mut uplink, &mut standing, &end, sound),
            Heard::Pictures(units) => {
                for unit in units {
                    camera.picture(unit, &end, &mut hop);
                }
            }
            Heard::Message(message) => match *message {
                Message(Control::Have(have)) => camera.has(have, &end, &mut hop),
                Message(Control::Seen(None)) => end.picture(VideoTick::Seen(None)),
                Message(Control::Seen(Some(sender))) => {
                    if sender.len() <= MAX_SENDER
                        && let Ok(sender) = sender.parse()
                    {
                        end.picture(VideoTick::Seen(Some(sender)));
                    }
                }
                Message(Control::Undecodable | Control::Keyframe { .. }) => camera.ask_peer(&end),
                // Not the desktop's to say.
                Message(Control::Want(_) | Control::Signal(_)) => {}
            },
            Heard::End => break Ending::Lost,
            Heard::Nothing | Heard::Gone { .. } => {}
        }
    };
    let numbers = describe(&hop, &uplink, &standing, &camera);
    hop.end();
    log::info!(
        "[CALL] a call's media ended after {} s: {numbers}",
        hop.age().as_secs()
    );
    ending
}

/// A call's numbers for the log.
fn describe(hop: &Hop, uplink: &Uplink, standing: &Standing, camera: &Camera) -> String {
    let said = uplink.counts();
    format!(
        "hop end=server {} microphone_concealed={} microphone_late={} microphone_shed={} \
         engine_video_behind={}",
        hop.describe(),
        said.concealed,
        said.dropped,
        standing.shed,
        camera.behind
    )
}

fn hear(uplink: &mut Uplink, standing: &mut Standing, end: &DesktopEnd, sound: Sound) {
    for frame in uplink.push(sound, Instant::now()) {
        standing.feed(end, frame);
    }
}

/// Keeps a burst from leaving a delay in the engine's queue: it takes 60 ms
/// every 60 ms, so what once waits there goes on waiting. When more than one
/// frame has waited behind each one fed for a while, one is let go.
struct Standing {
    fewest: usize,
    fed: u32,
    shed: u64,
}

impl Default for Standing {
    fn default() -> Self {
        Self {
            fewest: usize::MAX,
            fed: 0,
            shed: 0,
        }
    }
}

impl Standing {
    fn feed(&mut self, end: &DesktopEnd, frame: Vec<i16>) {
        if self.fed >= STANDING_FRAMES {
            let surplus = self.fewest >= STANDING;
            self.fed = 0;
            self.fewest = usize::MAX;
            if surplus {
                self.shed += 1;
                return;
            }
        }
        if end.microphone(frame) == Fed::Behind {
            self.shed += 1;
        }
        self.fed += 1;
        self.fewest = self.fewest.min(end.microphone_waiting());
    }
}

#[cfg(test)]
mod tests;
