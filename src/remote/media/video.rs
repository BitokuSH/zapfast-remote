//! A call's pictures between the server and the desktop (ADR-010, step
//! 6.4): encoded access units as the camera's encoder or the peer made them,
//! never decoded on the way.
//!
//! A delta picture is only worth something on top of the one before it. So
//! each end counts what it sends, per sender on a group call, and the
//! receiver hands units on in that order: one that is missing is waited for
//! a moment ([`PATIENCE`]), then given up, and what follows is let go until
//! a keyframe. A keyframe that is here never waits for anything before it.
//! The sending end does the same with what it could not send ([`Outgoing`]).
//!
//! Every size and count that comes from the network is bounded here.

use std::collections::{BTreeMap, HashMap};
use std::time::{Duration, Instant};

use super::packet::{MAX_PIECE, Packet, Piece};

/// The most bytes one encoded picture has. A 720p keyframe at the rates a
/// call runs is well under 200 KB.
pub const MAX_UNIT: usize = 512 * 1024;

/// The longest a unit takes with its header.
pub const MAX_ENCODED: usize = MAX_UNIT + HEADER + 1 + MAX_SENDER;

/// The longest name of a sender on a group call.
pub const MAX_SENDER: usize = 96;

/// How many senders are kept apart at once, as many as are decoded.
const MAX_SENDERS: usize = 16;

/// How long a unit that arrived waits for the one before it: a lost packet
/// is sent again within a round trip or two.
pub const PATIENCE: Duration = Duration::from_millis(300);

/// How many units of one sender wait for one that is missing.
const MAX_WAITING: usize = 24;

/// While a stream cannot go on without a keyframe, how often one is asked
/// for again.
const ASK_EVERY: Duration = Duration::from_millis(500);

/// Bytes of a unit before the sender and the picture.
const HEADER: usize = 15;

const KEYFRAME: u8 = 1;
const NAMED: u8 = 8;

/// One encoded picture.
#[derive(Clone, PartialEq, Eq)]
pub struct Unit {
    /// Where it comes among its sender's.
    pub sequence: u32,
    /// Which camera took it: it counts up when another one starts.
    pub source: u32,
    /// 90 kHz.
    pub timestamp: u32,
    /// How old the picture was when it was sent.
    pub age_ms: u16,
    pub keyframe: bool,
    /// Quarter turns, as the peer's phone says it is held.
    pub orientation: u8,
    /// Whose it is, on a group call.
    pub sender: Option<String>,
    pub data: Vec<u8>,
}

impl std::fmt::Debug for Unit {
    // Neither the picture nor whose it is.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Unit")
            .field("sequence", &self.sequence)
            .field("source", &self.source)
            .field("keyframe", &self.keyframe)
            .field("named", &self.sender.is_some())
            .field("len", &self.data.len())
            .finish()
    }
}

impl Unit {
    /// Whether it may be sent at all.
    pub fn fits(&self) -> bool {
        self.data.len() <= MAX_UNIT
            && self
                .sender
                .as_ref()
                .is_none_or(|sender| sender.len() <= MAX_SENDER)
    }

    pub fn encode(&self) -> Vec<u8> {
        let sender = self.sender.as_deref();
        let mut out = Vec::with_capacity(HEADER + 1 + MAX_SENDER + self.data.len());
        out.push(
            (u8::from(self.keyframe) * KEYFRAME)
                | ((self.orientation & 3) << 1)
                | (u8::from(sender.is_some()) * NAMED),
        );
        out.extend_from_slice(&self.sequence.to_be_bytes());
        out.extend_from_slice(&self.source.to_be_bytes());
        out.extend_from_slice(&self.timestamp.to_be_bytes());
        out.extend_from_slice(&self.age_ms.to_be_bytes());
        if let Some(sender) = sender {
            out.push(sender.len() as u8);
            out.extend_from_slice(sender.as_bytes());
        }
        out.extend_from_slice(&self.data);
        out
    }

    /// The unit `bytes` holds; `None` for anything else, one too large or
    /// one without a picture included.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (&flags, rest) = bytes.split_first()?;
        let (sequence, rest) = rest.split_first_chunk::<4>()?;
        let (source, rest) = rest.split_first_chunk::<4>()?;
        let (timestamp, rest) = rest.split_first_chunk::<4>()?;
        let (age_ms, mut rest) = rest.split_first_chunk::<2>()?;
        let mut sender = None;
        if flags & NAMED != 0 {
            let (&length, after) = rest.split_first()?;
            let (name, after) = after.split_at_checked(usize::from(length))?;
            sender = Some(std::str::from_utf8(name).ok()?.to_owned());
            rest = after;
        }
        let unit = Self {
            sequence: u32::from_be_bytes(*sequence),
            source: u32::from_be_bytes(*source),
            timestamp: u32::from_be_bytes(*timestamp),
            age_ms: u16::from_be_bytes(*age_ms),
            keyframe: flags & KEYFRAME != 0,
            orientation: flags >> 1 & 3,
            sender,
            data: rest.to_vec(),
        };
        (unit.fits() && !unit.data.is_empty()).then_some(unit)
    }
}

/// The packets `unit` goes in on the connection.
pub fn pieces(unit: &Unit) -> impl Iterator<Item = Packet> {
    let encoded = unit.encode();
    let count = encoded.len().div_ceil(MAX_PIECE);
    (0..count).map(move |index| {
        let start = index * MAX_PIECE;
        let end = (start + MAX_PIECE).min(encoded.len());
        Packet::Piece(Piece {
            index: index as u16,
            last: index + 1 == count,
            bytes: encoded[start..end].to_vec(),
        })
    })
}

/// Puts the pieces that came on the connection together again.
#[derive(Debug, Default)]
pub struct Joiner {
    bytes: Option<Vec<u8>>,
    /// The part that comes next.
    next: u16,
}

/// What a piece made.
#[derive(Debug, PartialEq, Eq)]
pub enum Joined {
    More,
    Unit(Unit),
    /// Too large, a part missing, or no unit: let go.
    Refused,
}

impl Joiner {
    pub fn push(&mut self, piece: Piece) -> Joined {
        if piece.index == 0 {
            self.bytes = Some(Vec::new());
            self.next = 0;
        }
        // The rest of one that was refused, or that began before this.
        let Some(bytes) = &mut self.bytes else {
            return Joined::More;
        };
        if piece.index != self.next || bytes.len() + piece.bytes.len() > MAX_ENCODED {
            self.bytes = None;
            return Joined::Refused;
        }
        bytes.extend_from_slice(&piece.bytes);
        // Pieces of nothing could go round; a picture has far fewer.
        self.next = self.next.wrapping_add(1);
        if !piece.last {
            return Joined::More;
        }
        self.bytes
            .take()
            .and_then(|bytes| Unit::decode(&bytes))
            .map_or(Joined::Refused, Joined::Unit)
    }
}

/// Numbers what one end sends, and keeps a delta picture whose reference
/// was not sent from going at all.
#[derive(Debug, Default)]
pub struct Outgoing {
    lanes: HashMap<Option<String>, SendLane>,
}

#[derive(Debug, Default)]
struct SendLane {
    next: u32,
    /// Something was let go: only a keyframe goes on from here.
    broken: bool,
}

impl Outgoing {
    /// The number the next picture of `sender` goes under, or `None` when it
    /// is let go: for want of `room`, or because one before it was.
    pub fn admit(&mut self, sender: Option<&str>, keyframe: bool, room: bool) -> Option<u32> {
        let key = sender.map(str::to_owned);
        if self.lanes.len() >= MAX_SENDERS && !self.lanes.contains_key(&key) {
            // More senders than anyone decodes: those of before start over.
            self.lanes.clear();
        }
        let lane = self.lanes.entry(key).or_default();
        if !room || lane.broken && !keyframe {
            lane.broken = true;
            return None;
        }
        lane.broken = false;
        lane.next += 1;
        Some(lane.next - 1)
    }

    /// One that was admitted did not make it.
    pub fn failed(&mut self, sender: Option<&str>) {
        if let Some(lane) = self.lanes.get_mut(&sender.map(str::to_owned)) {
            lane.broken = true;
        }
    }

    /// Nothing sent so far can be counted on: every stream starts again at a
    /// keyframe.
    pub fn restart(&mut self) {
        for lane in self.lanes.values_mut() {
            lane.broken = true;
        }
    }
}

/// What the receiving end hands on.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Ordered {
    pub units: Vec<Unit>,
    /// A stream cannot go on without a keyframe: the sending end is asked.
    pub ask: bool,
}

/// Puts one end's units in order.
#[derive(Debug, Default)]
pub struct Order {
    lanes: HashMap<Option<String>, ReceiveLane>,
    began: u64,
    /// Never arrived, or too late.
    pub missing: u64,
    pub late: u64,
    /// Arrived and let go, waiting for a keyframe.
    pub useless: u64,
}

#[derive(Debug, Default)]
struct ReceiveLane {
    began: u64,
    next: u32,
    broken: bool,
    asked: Option<Instant>,
    waiting: BTreeMap<u32, (Unit, Instant)>,
}

impl Order {
    /// Takes a unit that arrived, and returns what can be shown now.
    pub fn push(&mut self, unit: Unit, now: Instant) -> Ordered {
        let key = unit.sender.clone();
        if !self.lanes.contains_key(&key) {
            if self.lanes.len() >= MAX_SENDERS
                && let Some(oldest) = self
                    .lanes
                    .iter()
                    .min_by_key(|(_, lane)| lane.began)
                    .map(|(key, _)| key.clone())
            {
                self.lanes.remove(&oldest);
            }
            self.began += 1;
            let lane = ReceiveLane {
                began: self.began,
                ..ReceiveLane::default()
            };
            self.lanes.insert(key.clone(), lane);
        }
        let mut ordered = Ordered::default();
        if let Some(mut lane) = self.lanes.remove(&key) {
            if unit.sequence < lane.next {
                self.late += 1;
            } else {
                lane.waiting.insert(unit.sequence, (unit, now));
                self.drain(&mut lane, now, &mut ordered);
            }
            self.lanes.insert(key, lane);
        }
        ordered
    }

    /// When a missing unit is given up, if one is missing.
    pub fn due(&self) -> Option<Instant> {
        self.lanes
            .values()
            .filter_map(|lane| lane.waiting.values().next())
            .map(|(_, since)| *since + PATIENCE)
            .min()
    }

    /// Gives up what has been missing for too long.
    pub fn flush(&mut self, now: Instant) -> Ordered {
        let mut ordered = Ordered::default();
        let mut lanes = std::mem::take(&mut self.lanes);
        for lane in lanes.values_mut() {
            self.drain(lane, now, &mut ordered);
        }
        self.lanes = lanes;
        ordered
    }

    fn drain(&mut self, lane: &mut ReceiveLane, now: Instant, ordered: &mut Ordered) {
        while let Some((&first, (_, since))) = lane.waiting.first_key_value() {
            if first != lane.next {
                // A picture to start from makes what is missing before it
                // worth nothing.
                let fresh = lane
                    .waiting
                    .iter()
                    .rev()
                    .find(|(_, (unit, _))| unit.keyframe)
                    .map(|(sequence, _)| *sequence);
                if let Some(fresh) = fresh {
                    self.missing += u64::from(first - lane.next);
                    let after = lane.waiting.split_off(&fresh);
                    self.useless += lane.waiting.len() as u64;
                    lane.waiting = after;
                    lane.next = fresh;
                } else if lane.waiting.len() > MAX_WAITING || now >= *since + PATIENCE {
                    self.missing += u64::from(first - lane.next);
                    lane.next = first;
                    lane.broken = true;
                } else {
                    return;
                }
            }
            let Some((_, (unit, _))) = lane.waiting.pop_first() else {
                return;
            };
            lane.next = unit.sequence.saturating_add(1);
            if unit.keyframe {
                lane.broken = false;
                lane.asked = None;
            }
            if !lane.broken {
                ordered.units.push(unit);
                continue;
            }
            self.useless += 1;
            if lane.asked.is_none_or(|at| now >= at + ASK_EVERY) {
                lane.asked = Some(now);
                ordered.ask = true;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unit(sequence: u32, keyframe: bool) -> Unit {
        Unit {
            sequence,
            source: 1,
            timestamp: sequence * 3600,
            age_ms: 4,
            keyframe,
            orientation: 3,
            sender: None,
            data: vec![sequence as u8; 10],
        }
    }

    fn numbers(ordered: &Ordered) -> Vec<u32> {
        ordered.units.iter().map(|unit| unit.sequence).collect()
    }

    #[test]
    fn a_unit_round_trips_whole_and_in_pieces() {
        let named = Unit {
            sender: Some("sender-fixture".into()),
            data: (0..3 * MAX_PIECE).map(|at| at as u8).collect(),
            ..unit(7, true)
        };
        for unit in [unit(1, false), named] {
            assert_eq!(Unit::decode(&unit.encode()), Some(unit.clone()));
            let mut joiner = Joiner::default();
            let mut joined = Vec::new();
            for packet in pieces(&unit) {
                let Some(Packet::Piece(piece)) = Packet::decode(&packet.encode()) else {
                    panic!("a piece");
                };
                joined.push(joiner.push(piece));
            }
            assert_eq!(joined.pop(), Some(Joined::Unit(unit.clone())));
            assert!(joined.iter().all(|joined| *joined == Joined::More));
            let shown = format!("{unit:?}");
            assert!(!shown.contains("sender-fixture"), "{shown}");
        }
        let bytes = unit(1, true).encode();
        for cut in 0..=HEADER {
            assert_eq!(Unit::decode(&bytes[..cut]), None, "{cut} bytes");
        }
    }

    #[test]
    fn what_is_too_large_is_refused() {
        let large = Unit {
            data: vec![1; MAX_UNIT + 1],
            ..unit(1, true)
        };
        assert!(!large.fits());
        assert_eq!(Unit::decode(&large.encode()), None);
        // However many pieces come, no more than one unit is held.
        let mut joiner = Joiner::default();
        let piece = |index| Piece {
            index,
            last: false,
            bytes: vec![0; MAX_PIECE],
        };
        let refused = (0..1000)
            .map(|index| joiner.push(piece(index)))
            .position(|joined| joined == Joined::Refused);
        assert_eq!(refused, Some(MAX_ENCODED / MAX_PIECE));
        assert!(joiner.bytes.is_none());
        // So is one with a part missing.
        assert_eq!(joiner.push(piece(0)), Joined::More);
        assert_eq!(joiner.push(piece(2)), Joined::Refused);
        // The next one is taken.
        let whole = pieces(&unit(2, true)).next();
        let Some(Packet::Piece(whole)) = whole else {
            panic!("a piece");
        };
        assert_eq!(joiner.push(whole), Joined::Unit(unit(2, true)));
    }

    #[test]
    fn units_that_overtook_each_other_are_put_in_order() {
        let mut order = Order::default();
        let now = Instant::now();
        assert_eq!(numbers(&order.push(unit(0, true), now)), [0]);
        assert_eq!(numbers(&order.push(unit(2, false), now)), [0; 0]);
        assert_eq!(numbers(&order.push(unit(3, false), now)), [0; 0]);
        assert_eq!(order.due(), Some(now + PATIENCE));
        assert_eq!(numbers(&order.push(unit(1, false), now)), [1, 2, 3]);
        assert_eq!(order.due(), None);
        assert_eq!(numbers(&order.push(unit(1, false), now)), [0; 0]);
        assert_eq!((order.late, order.missing), (1, 0));
    }

    #[test]
    fn after_one_that_never_comes_only_a_keyframe_goes_on() {
        let mut order = Order::default();
        let now = Instant::now();
        order.push(unit(0, true), now);
        order.push(unit(2, false), now);
        let early = order.flush(now + PATIENCE / 2);
        assert_eq!(early, Ordered::default());
        let given_up = order.flush(now + PATIENCE);
        assert!(given_up.units.is_empty() && given_up.ask);
        // Asked once in a while, not for each.
        let next = order.push(unit(3, false), now + PATIENCE);
        assert!(next.units.is_empty() && !next.ask);
        assert!(order.push(unit(4, false), now + PATIENCE + ASK_EVERY).ask);
        let after = order.push(unit(5, true), now + PATIENCE + ASK_EVERY);
        assert_eq!(numbers(&after), [5]);
        assert_eq!((order.missing, order.useless), (1, 3));

        // One that is here already does not wait for what is missing.
        order.push(unit(7, false), now);
        assert_eq!(numbers(&order.push(unit(8, true), now)), [8]);
        assert_eq!(numbers(&order.push(unit(9, false), now)), [9]);
    }

    #[test]
    fn each_sender_has_an_order_of_its_own() {
        let from = |sender: &str, sequence, keyframe| Unit {
            sender: Some(sender.into()),
            ..unit(sequence, keyframe)
        };
        let mut order = Order::default();
        let now = Instant::now();
        order.push(from("one", 0, true), now);
        assert!(order.push(from("one", 2, false), now).units.is_empty());
        let other = order.push(from("two", 0, true), now);
        assert_eq!(other.units[0].sender.as_deref(), Some("two"));
        for sender in 0..100 {
            order.push(from(&sender.to_string(), 5, false), now);
        }
        assert!(order.lanes.len() <= MAX_SENDERS);
    }

    #[test]
    fn what_was_not_sent_takes_its_followers_with_it() {
        let mut out = Outgoing::default();
        assert_eq!(out.admit(None, true, true), Some(0));
        assert_eq!(out.admit(None, false, true), Some(1));
        assert_eq!(out.admit(None, false, false), None, "no room");
        assert_eq!(out.admit(None, false, true), None, "nothing to build on");
        assert_eq!(out.admit(Some("other"), false, true), Some(0));
        assert_eq!(out.admit(None, true, true), Some(2));
        out.failed(None);
        assert_eq!(out.admit(None, false, true), None);
        assert_eq!(out.admit(None, true, true), Some(3));
        out.restart();
        assert_eq!(out.admit(Some("other"), false, true), None);
    }
}
