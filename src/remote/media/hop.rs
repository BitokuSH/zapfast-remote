//! One end of the way between the server and the desktop (ADR-010): QUIC, or
//! the connection the desktop has, with the same things on it. Each end's
//! task feeds it, asks it for what arrived ([`Hop::next`]) and keeps the
//! time ([`Hop::tick`]).
//!
//! What it can tell of the way itself is its own: the round trip, how long
//! pictures stand in a queue on it, what it let go. The desktop's rate
//! control hears of it, since a camera's video is held up by the way to the
//! server as much as by the peer's.

use std::collections::VecDeque;
use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;

use super::KEEP;
use super::control::Control;
use super::packet::{Keep, Packet, Sound};
use super::queue::{MediaQueue, OnConnection};
use super::quic::{self, Arrived, Link};
use super::video::{self, Joined, Joiner, Order, Ordered, Outgoing, Unit};
use crate::remote::codec::MediaPacket;

/// Pictures under way over QUIC at most, well under the streams there are.
const UNDER_WAY: usize = 20;
/// How long the oldest picture may be under way, round trips aside, before
/// no more go.
const BEHIND: Duration = Duration::from_millis(250);
/// How long a picture has to get through, round trips aside; a keyframe,
/// many times the size, has twice that.
const LIFE: Duration = Duration::from_millis(400);
const MOST_LIFE: Duration = Duration::from_millis(1500);
/// A picture of the camera's older than this when it could go is let go,
/// unless others can start from it.
const STALE: Duration = Duration::from_millis(600);
/// Pictures waiting on the connection at most.
const WAITING: usize = 2;

/// Which way the media goes.
enum Way {
    /// None yet, or the one there was is gone.
    Nowhere,
    Quic(Box<Link>),
    /// The desktop's own connection.
    Connection {
        _on: OnConnection,
    },
}

/// What arrived.
#[derive(Debug)]
pub enum Heard {
    Sound(Sound),
    /// Pictures, in order. `ask` when the other side was asked for a
    /// keyframe.
    Pictures(Vec<Unit>),
    Message(Box<Message>),
    /// The other side is done.
    End,
    /// Something this end needs to do nothing about.
    Nothing,
    /// QUIC is gone; `moved` when the other side left it for the
    /// connection, since it heard nothing over it.
    Gone {
        moved: bool,
    },
}

/// A message, which shows nothing of itself.
pub struct Message(pub Control);

impl std::fmt::Debug for Message {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("Message")
    }
}

/// A picture to send.
pub struct Picture {
    pub source: u32,
    pub timestamp: u32,
    pub age: Duration,
    pub keyframe: bool,
    pub orientation: u8,
    pub sender: Option<String>,
    pub data: Vec<u8>,
}

/// What went and came, for the log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    pub sound_sent: u64,
    /// Let go for a newer one before it was sent.
    pub sound_dropped: u64,
    pub sound_heard: u64,
    pub pictures_sent: u64,
    /// Not sent, or not through in time.
    pub pictures_dropped: u64,
    pub pictures_heard: u64,
    pub oversized: u64,
}

struct Done {
    id: u64,
    sender: Option<String>,
    through: bool,
}

pub struct Hop {
    way: Way,
    queue: Arc<MediaQueue>,
    stream: u32,
    began: Instant,
    heard: Instant,
    kept: Option<Instant>,
    /// The other side's clock as last heard.
    theirs: Option<(u32, Instant)>,
    round_trip: Option<Duration>,
    outgoing: Outgoing,
    order: Order,
    joiner: Joiner,
    under_way: VecDeque<(u64, Instant)>,
    next: u64,
    done: mpsc::UnboundedSender<Done>,
    ended: mpsc::UnboundedReceiver<Done>,
    /// The quickest a picture got through, and the least any took over that
    /// since it was last asked.
    floor: Option<Duration>,
    queued: Option<Duration>,
    /// Pictures let go since it was last asked.
    dropped: u32,
    pub counts: Counts,
}

impl Hop {
    /// An end that has no way yet. `queue` and `stream` are the connection's
    /// and this call's number on it.
    pub fn new(queue: Arc<MediaQueue>, stream: u32) -> Self {
        let (done, ended) = mpsc::unbounded_channel();
        let now = Instant::now();
        Self {
            way: Way::Nowhere,
            queue,
            stream,
            began: now,
            heard: now,
            kept: None,
            theirs: None,
            round_trip: None,
            outgoing: Outgoing::default(),
            order: Order::default(),
            joiner: Joiner::default(),
            under_way: VecDeque::new(),
            next: 0,
            done,
            ended,
            floor: None,
            queued: None,
            dropped: 0,
            counts: Counts::default(),
        }
    }

    pub fn is_up(&self) -> bool {
        !matches!(self.way, Way::Nowhere)
    }

    pub fn is_quic(&self) -> bool {
        matches!(self.way, Way::Quic(_))
    }

    /// Milliseconds since this end began, as packets carry.
    pub fn clock(&self) -> u32 {
        self.began.elapsed().as_millis() as u32
    }

    pub fn age(&self) -> Duration {
        self.began.elapsed()
    }

    /// How long nothing arrived.
    pub fn silent(&self) -> Duration {
        self.heard.elapsed()
    }

    /// The media goes over `link`.
    pub fn use_quic(&mut self, link: Link) {
        self.change(Way::Quic(Box::new(link)));
    }

    /// The media goes over the connection. What was under way over QUIC is
    /// lost, and the other side is told that way is closed.
    pub fn use_connection(&mut self) {
        if matches!(self.way, Way::Connection { .. }) {
            return;
        }
        if let Way::Quic(link) = &self.way {
            link.close(quic::MOVED);
        }
        let on = self.queue.enter();
        self.change(Way::Connection { _on: on });
    }

    /// The connection is another one now, where the call goes by the same
    /// number.
    pub fn reconnected(&mut self, queue: Arc<MediaQueue>) {
        self.queue = queue;
        if matches!(self.way, Way::Connection { .. }) {
            let on = self.queue.enter();
            self.change(Way::Connection { _on: on });
        }
    }

    fn change(&mut self, way: Way) {
        self.queue.clear(self.stream);
        self.way = way;
        self.outgoing.restart();
        self.joiner = Joiner::default();
        self.under_way.clear();
        self.floor = None;
        self.queued = None;
        self.kept = None;
    }

    /// Sends 20 ms of sound.
    pub fn sound(&mut self, sound: Sound) {
        self.counts.sound_sent += 1;
        self.packet(&Packet::Sound(sound));
    }

    fn packet(&mut self, packet: &Packet) {
        match &self.way {
            Way::Quic(link) => link.send(packet),
            Way::Connection { .. } => {
                let packet = self.carry(packet);
                self.counts.sound_dropped += u64::from(self.queue.push(packet));
            }
            Way::Nowhere => {}
        }
    }

    fn carry(&self, packet: &Packet) -> MediaPacket {
        MediaPacket {
            stream: self.stream,
            packet: packet.encode(),
        }
    }

    /// Tells the other side something.
    pub fn tell(&mut self, message: &Control) {
        let Some(bytes) = message.encode() else {
            return;
        };
        let told = match &self.way {
            Way::Quic(link) => link.tell(bytes),
            Way::Connection { .. } => self.queue.tell(self.carry(&Packet::Control(bytes))),
            Way::Nowhere => false,
        };
        if !told {
            log::debug!("a message about a call's media was not sent");
        }
    }

    /// Ends this side's use of the way, and says so.
    pub fn end(&mut self) {
        match &self.way {
            Way::Quic(link) => link.close(quic::OVER),
            Way::Connection { .. } => {
                self.queue.clear(self.stream);
                self.queue.tell(self.carry(&Packet::End));
            }
            Way::Nowhere => {}
        }
        self.way = Way::Nowhere;
    }

    fn quic_round_trip(&self) -> Duration {
        match &self.way {
            Way::Quic(link) => link.round_trip(),
            _ => Duration::ZERO,
        }
    }

    /// Whether a picture given now would go soon. Where there is none, what
    /// is taken from the camera would only grow old here.
    pub fn room(&self) -> bool {
        match &self.way {
            Way::Quic(_) => {
                self.under_way.len() < UNDER_WAY
                    && self.under_way.front().is_none_or(|(_, since)| {
                        since.elapsed() < BEHIND + 2 * self.quic_round_trip()
                    })
            }
            Way::Connection { .. } => self.queue.pictures() < WAITING,
            Way::Nowhere => false,
        }
    }

    /// Sends `picture`, or lets it go: for want of room, for its size, or
    /// because one it builds on was. Whether it went.
    pub fn picture(&mut self, picture: Picture) -> bool {
        let fresh = picture.keyframe || picture.age < STALE;
        let room = fresh && self.room();
        let mut unit = Unit {
            sequence: 0,
            source: picture.source,
            timestamp: picture.timestamp,
            age_ms: picture.age.as_millis().min(u128::from(u16::MAX)) as u16,
            keyframe: picture.keyframe,
            orientation: picture.orientation,
            sender: picture.sender,
            data: picture.data,
        };
        let fits = unit.fits();
        self.counts.oversized += u64::from(!fits);
        let sender = unit.sender.clone();
        let Some(sequence) = self
            .outgoing
            .admit(sender.as_deref(), unit.keyframe, room && fits)
        else {
            self.counts.pictures_dropped += 1;
            // One that only follows another that was is nothing new.
            self.dropped += u32::from(!(room && fits));
            return false;
        };
        unit.sequence = sequence;
        self.counts.pictures_sent += 1;
        match &self.way {
            Way::Quic(link) => {
                let least = if unit.keyframe { 2 * LIFE } else { LIFE };
                let life = (least + 2 * link.round_trip()).min(MOST_LIFE);
                let sending = link.picture(unit.encode(), life);
                let (id, done) = (self.next, self.done.clone());
                self.next += 1;
                self.under_way.push_back((id, Instant::now()));
                tokio::spawn(async move {
                    let through = sending.await;
                    let _ = done.send(Done {
                        id,
                        sender,
                        through,
                    });
                });
            }
            Way::Connection { .. } => {
                let stream = self.stream;
                let packets = video::pieces(&unit).map(|packet| MediaPacket {
                    stream,
                    packet: packet.encode(),
                });
                self.queue.picture(packets);
            }
            Way::Nowhere => {}
        }
        true
    }

    /// What arrives over QUIC, or falls due, next. Dropping the future loses
    /// nothing.
    pub async fn next(&mut self) -> Heard {
        let due = self.order.due();
        let missing = async {
            match due {
                Some(due) => tokio::time::sleep_until(due.into()).await,
                None => std::future::pending().await,
            }
        };
        let arrived = async {
            match &mut self.way {
                Way::Quic(link) => link.receive().await,
                _ => std::future::pending().await,
            }
        };
        tokio::select! {
            arrived = arrived => match arrived {
                Some(arrived) => self.take(arrived),
                None => {
                    let moved = matches!(&self.way, Way::Quic(link) if link.was_moved());
                    self.change(Way::Nowhere);
                    Heard::Gone { moved }
                }
            },
            Some(done) = self.ended.recv() => {
                self.through(done);
                Heard::Nothing
            }
            () = missing => {
                let ordered = self.order.flush(Instant::now());
                self.ordered(ordered)
            }
        }
    }

    /// Takes a packet that came on the connection.
    pub fn carried(&mut self, bytes: &[u8]) -> Heard {
        match Packet::decode(bytes) {
            Some(packet) => self.take(Arrived::Packet(packet)),
            None => Heard::Nothing,
        }
    }

    fn take(&mut self, arrived: Arrived) -> Heard {
        let now = Instant::now();
        self.heard = now;
        let unit = match arrived {
            Arrived::Packet(Packet::Sound(sound)) => {
                self.counts.sound_heard += 1;
                return Heard::Sound(sound);
            }
            Arrived::Packet(Packet::Keep(keep)) => {
                self.theirs = Some((keep.at_ms, now));
                if let Some((at_ms, held)) = keep.heard {
                    let since = self.clock().saturating_sub(at_ms);
                    let trip = since.saturating_sub(u32::from(held));
                    self.round_trip = Some(Duration::from_millis(u64::from(trip)));
                }
                return Heard::Nothing;
            }
            Arrived::Packet(Packet::End) => return Heard::End,
            Arrived::Packet(Packet::Mark(_) | Packet::Took(_)) => return Heard::Nothing,
            Arrived::Packet(Packet::Control(bytes)) | Arrived::Message(bytes) => {
                return Control::decode(&bytes).map_or(Heard::Nothing, |control| {
                    Heard::Message(Box::new(Message(control)))
                });
            }
            Arrived::Packet(Packet::Piece(piece)) => match self.joiner.push(piece) {
                Joined::More => return Heard::Nothing,
                Joined::Unit(unit) => Some(unit),
                Joined::Refused => None,
            },
            Arrived::Unit(bytes) => Unit::decode(&bytes),
            Arrived::Oversized => None,
        };
        let Some(unit) = unit else {
            self.counts.oversized += 1;
            return Heard::Nothing;
        };
        self.counts.pictures_heard += 1;
        let ordered = self.order.push(unit, now);
        self.ordered(ordered)
    }

    fn ordered(&mut self, ordered: Ordered) -> Heard {
        if ordered.ask {
            self.tell(&Control::Keyframe { behind: false });
        }
        Heard::Pictures(ordered.units)
    }

    /// A picture's stream ended.
    fn through(&mut self, done: Done) {
        let Some(at) = self.under_way.iter().position(|(id, _)| *id == done.id) else {
            // From before the way changed.
            return;
        };
        let Some((_, since)) = self.under_way.remove(at) else {
            return;
        };
        if !done.through {
            self.outgoing.failed(done.sender.as_deref());
            self.counts.pictures_dropped += 1;
            self.dropped += 1;
            return;
        }
        let took = since.elapsed();
        let floor = self.floor.map_or(took, |floor| floor.min(took));
        self.floor = Some(floor);
        let queued = took - floor;
        self.queued = Some(self.queued.map_or(queued, |least| least.min(queued)));
    }

    /// Says that this end is still here, whenever that is due.
    pub fn tick(&mut self) {
        let now = Instant::now();
        if self.kept.is_some_and(|at| now.duration_since(at) < KEEP) {
            return;
        }
        self.kept = Some(now);
        let heard = self
            .theirs
            .map(|(at_ms, at)| (at_ms, now.duration_since(at).as_millis()))
            .and_then(|(at_ms, held)| Some((at_ms, u16::try_from(held).ok()?)));
        let keep = Packet::Keep(Keep {
            at_ms: self.clock(),
            heard,
        });
        self.packet(&keep);
    }

    /// The round trip to the other end, once it is known.
    pub fn round_trip(&self) -> Option<Duration> {
        match &self.way {
            Way::Quic(link) => Some(link.round_trip()),
            _ => self.round_trip,
        }
    }

    /// Pictures let go since the last time.
    pub fn take_dropped(&mut self) -> u32 {
        std::mem::take(&mut self.dropped)
    }

    /// How long pictures stand in a queue on this way, as far as was seen
    /// since the last time: what the one held up least took over the
    /// quickest ever.
    pub fn take_queued(&mut self) -> Option<Duration> {
        match &self.way {
            Way::Connection { .. } => self.queue.take_queued(),
            _ => self.queued.take().or_else(|| {
                // None got through at all: then the oldest tells.
                let (_, since) = self.under_way.front()?;
                Some(since.elapsed().saturating_sub(self.floor?))
            }),
        }
    }

    /// The hop's numbers, for the log: none of them says whose call it is.
    pub fn describe(&self) -> String {
        let (sound, pictures) = match &self.way {
            Way::Quic(link) => (link.waiting() / 80, self.under_way.len()),
            _ => self.queue.depth(),
        };
        format!(
            "way={} rtt_ms={} sound_sent={} sound_dropped={} sound_received={} video_sent={} \
             video_dropped={} video_received={} video_late={} video_missing={} video_useless={} \
             oversized={} waiting_sound={sound} waiting_video={pictures}",
            match self.way {
                Way::Nowhere => "none",
                Way::Quic(_) => "quic",
                Way::Connection { .. } => "connection",
            },
            self.round_trip()
                .map_or_else(|| "none".to_owned(), |trip| trip.as_millis().to_string()),
            self.counts.sound_sent,
            self.counts.sound_dropped,
            self.counts.sound_heard,
            self.counts.pictures_sent,
            self.counts.pictures_dropped,
            self.counts.pictures_heard,
            self.order.late,
            self.order.missing,
            self.order.useless,
            self.counts.oversized,
        )
    }
}
