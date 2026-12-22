//! The server's end of a call's sound (ADR-010, step 6.3): what carries it
//! between the engine and the desktop the call belongs to.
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
//! A call whose desktop goes silent for [`LOST_AFTER`](crate::remote::media::LOST_AFTER) is over: the hub
//! hangs it up. Nothing here logs whose call it is.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::sync::{Semaphore, mpsc};

use super::ConnectionId;
use super::rate_limit::RateLimiter;
use crate::calls::bridge::{ANSWER_LIMIT, DesktopEnd, DeviceRequest, Fed};
use crate::remote::codec::MediaPacket;
use crate::remote::media::packet::{Packet, Sound};
use crate::remote::media::queue::MediaQueue;
use crate::remote::media::uplink::Uplink;
use crate::remote::media::voice::{SAMPLES, Voice};
use crate::remote::media::{KEEP, quic};
use crate::remote::wire::{DeviceId, Secret};

/// How long a call's token lets a connection in: as long as the engine
/// waits for the desktop.
pub const TOKEN_LIFE: Duration = ANSWER_LIMIT;

/// How many QUIC handshakes may wait at once.
const PENDING: usize = 16;
/// How long one has, its token included.
const HANDSHAKE: Duration = Duration::from_secs(5);
/// Packets from the desktop's own connection waiting for the call's task.
const ARRIVALS: usize = 16;

/// The engine's frames waiting that count as a delay rather than jitter,
/// and over how many frames before one goes.
const STANDING: usize = 2;
const STANDING_FRAMES: u32 = 25;

/// Something for a call from its desktop.
pub enum Arrival {
    /// A QUIC connection that showed the call's token.
    Quic(quinn::Connection),
    /// A packet on the desktop's own connection.
    Packet(Vec<u8>),
}

struct Seat {
    /// The token's digest, until it is shown.
    token: Option<[u8; 32]>,
    expires: Instant,
    device: DeviceId,
    arrivals: mpsc::Sender<Arrival>,
}

/// The calls waiting for or carrying their desktop's sound.
#[derive(Default)]
pub struct MediaDesk {
    seats: Mutex<HashMap<(ConnectionId, u32), Seat>>,
    next: AtomicU32,
    /// The server listens for QUIC.
    quic: AtomicBool,
}

/// One call's place: its number and token for the desktop, and what
/// arrives for it. Dropping it gives the place up.
pub struct Reservation {
    desk: Arc<MediaDesk>,
    connection: ConnectionId,
    pub stream: u32,
    pub token: Secret,
    /// Whether QUIC is worth trying.
    pub quic: bool,
    arrivals: mpsc::Receiver<Arrival>,
}

impl Drop for Reservation {
    fn drop(&mut self) {
        self.desk.lock().remove(&(self.connection, self.stream));
    }
}

fn digest(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

impl MediaDesk {
    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<(ConnectionId, u32), Seat>> {
        self.seats
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    /// The server listens for QUIC, or no longer does.
    pub fn listens(&self, listening: bool) {
        self.quic.store(listening, Ordering::Relaxed);
    }

    /// Makes a place for a call of `connection`, which `device` holds.
    /// `None` if the system has no randomness to give.
    pub fn seat(
        self: &Arc<Self>,
        connection: ConnectionId,
        device: DeviceId,
    ) -> Option<Reservation> {
        self.seat_for(connection, device, TOKEN_LIFE)
    }

    fn seat_for(
        self: &Arc<Self>,
        connection: ConnectionId,
        device: DeviceId,
        life: Duration,
    ) -> Option<Reservation> {
        let mut bytes = [0_u8; 32];
        getrandom::fill(&mut bytes).ok()?;
        let token: String = bytes.iter().map(|byte| format!("{byte:02x}")).collect();
        let stream = self.next.fetch_add(1, Ordering::Relaxed);
        let (sender, arrivals) = mpsc::channel(ARRIVALS);
        self.lock().insert(
            (connection, stream),
            Seat {
                token: Some(digest(&token)),
                expires: Instant::now() + life,
                device,
                arrivals: sender,
            },
        );
        Some(Reservation {
            desk: self.clone(),
            connection,
            stream,
            token: Secret::new(token),
            quic: self.quic.load(Ordering::Relaxed),
            arrivals,
        })
    }

    /// A packet of a call's on `connection`. One for no call of that
    /// connection, or that its task is too far behind to take, is dropped.
    pub fn packet(&self, connection: ConnectionId, packet: MediaPacket) {
        if let Some(seat) = self.lock().get(&(connection, packet.stream)) {
            let _ = seat.arrivals.try_send(Arrival::Packet(packet.packet));
        }
    }

    /// `connection` is gone, and its calls' sound with it.
    pub fn forget(&self, connection: ConnectionId) {
        self.lock().retain(|(of, _), _| *of != connection);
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
    fn withdraw(&self, connection: ConnectionId, stream: u32) {
        if let Some(seat) = self.lock().get_mut(&(connection, stream)) {
            seat.token = None;
        }
    }
}

/// Takes the QUIC connections of the desktops that calls wait for. Runs
/// until the endpoint closes.
pub async fn accept(endpoint: quinn::Endpoint, desk: Arc<MediaDesk>) {
    let pending = Arc::new(Semaphore::new(PENDING));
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
        let Ok(permit) = pending.clone().try_acquire_owned() else {
            incoming.refuse();
            continue;
        };
        if refused {
            incoming.refuse();
            continue;
        }
        let (desk, limits) = (desk.clone(), limits.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let Ok(Some(connection)) =
                tokio::time::timeout(HANDSHAKE, async { incoming.await.ok() }).await
            else {
                log::debug!("a call's connection did not finish its handshake");
                return;
            };
            let admitted = tokio::time::timeout(HANDSHAKE, async {
                let (ticket, answer) = quic::ticket(&connection).await?;
                let arrivals = desk.redeem(&ticket)?;
                quic::take(answer).await.then_some(arrivals)
            })
            .await
            .ok()
            .flatten();
            match admitted {
                Some(arrivals) => {
                    let _ = arrivals.send(Arrival::Quic(connection)).await;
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

/// Which way the sound goes.
enum Way {
    Quic(quinn::Connection),
    /// The desktop's own connection.
    Connection,
}

/// Carries one call's sound until the call or the desktop is done.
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
    let began = Instant::now();
    let mut way: Option<Way> = None;
    let mut opening = None;
    let mut heard = began;
    let mut said = began;
    let mut slices: Vec<i16> = Vec::with_capacity(2 * SAMPLES);
    let mut standing = Standing::default();
    let mut keep = tokio::time::interval(KEEP);
    keep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let send = |way: &Option<Way>, packet: &Packet| match way {
        Some(Way::Quic(connection)) => {
            quic::send(connection, packet);
        }
        Some(Way::Connection) => {
            queue.push(MediaPacket {
                stream: place.stream,
                packet: packet.encode(),
            });
        }
        None => {}
    };
    let ending = loop {
        let connection = match &way {
            Some(Way::Quic(connection)) => Some(connection.clone()),
            _ => None,
        };
        let from_quic = async {
            match &connection {
                Some(connection) => quic::receive(connection).await,
                None => std::future::pending().await,
            }
        };
        let due = uplink.due();
        let frame_due = async {
            match due {
                Some(due) => tokio::time::sleep_until(due.into()).await,
                None => std::future::pending().await,
            }
        };
        let packet = tokio::select! {
            request = end.request() => {
                match request {
                    None => break Ending::Over,
                    Some(DeviceRequest::Open { video: false, answer }) => {
                        // Until the desktop's sound is here.
                        if way.is_some() {
                            answer.opened(false);
                        } else {
                            opening = Some(answer);
                        }
                    }
                    Some(
                        DeviceRequest::Open { answer, .. }
                        | DeviceRequest::StartVideo(answer)
                        | DeviceRequest::ResumeCamera(answer),
                    ) => answer.refused("video on a server account is the phone's for now".into()),
                    Some(_) => {}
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
                    if let Some(sound) = voice.packet(samples, since(began)) {
                        send(&way, &Packet::Sound(sound));
                        said = Instant::now();
                    }
                }
                slices.drain(..whole);
                continue;
            }
            arrival = place.arrivals.recv() => match arrival {
                None => break Ending::Lost,
                Some(Arrival::Quic(connection)) => {
                    log::info!("a call's sound goes over QUIC");
                    way = Some(Way::Quic(connection));
                    None
                }
                Some(Arrival::Packet(bytes)) => {
                    if !matches!(way, Some(Way::Connection)) {
                        log::info!("a call's sound goes over the desktop's connection");
                        place.desk.withdraw(place.connection, place.stream);
                        if let Some(Way::Quic(connection)) = way.replace(Way::Connection) {
                            connection.close(quic::MOVED, &[]);
                        }
                    }
                    Packet::decode(&bytes)
                }
            },
            packet = from_quic => match packet {
                Some(packet) => Some(packet),
                None => {
                    // The desktop may still come back on its connection.
                    log::info!("a call's QUIC connection was lost");
                    way = None;
                    continue;
                }
            },
            () = frame_due => {
                if let Some(frame) = uplink.flush(Instant::now()) {
                    standing.feed(&end, frame);
                }
                continue;
            }
            _ = keep.tick() => {
                if opening.is_none() && heard.elapsed() >= patience {
                    break Ending::Lost;
                }
                if said.elapsed() >= KEEP {
                    send(&way, &Packet::Keep);
                }
                continue;
            }
        };
        heard = Instant::now();
        if let Some(answer) = opening.take() {
            answer.opened(false);
        }
        match packet {
            Some(Packet::Sound(sound)) => hear(&mut uplink, &mut standing, &end, sound),
            Some(Packet::End) => break Ending::Lost,
            Some(Packet::Keep) | None => {}
        }
    };
    send(&way, &Packet::End);
    if let Some(Way::Quic(connection)) = &way {
        connection.close(quic::OVER, &[]);
    }
    log::info!(
        "a call's sound ended after {} s: {:?}, {} frames let go",
        began.elapsed().as_secs(),
        uplink.counts(),
        standing.shed
    );
    ending
}

fn hear(uplink: &mut Uplink, standing: &mut Standing, end: &DesktopEnd, sound: Sound) {
    for frame in uplink.push(sound, Instant::now()) {
        standing.feed(end, frame);
    }
}

/// Milliseconds since `began`, as packets carry.
fn since(began: Instant) -> u32 {
    began.elapsed().as_millis() as u32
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
