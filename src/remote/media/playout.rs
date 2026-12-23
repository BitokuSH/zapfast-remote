//! The far end's voice on the desktop, between the network and the speaker:
//! a small buffer that adapts to the network's jitter and never grows
//! (spike 0.5, "Sync and jitter").
//!
//! [`Playout::tick`] gives the speaker one 20 ms slice every 20 ms, as a
//! local call's engine does. It holds one to three packets, as many as the
//! last seconds' jitter asks for. A packet that did not come is rebuilt from
//! the copy the next one carries, or carried on from the sound before it. A
//! burst after a stall is cut back to the target at once past [`MOST`], and
//! a packet at a time when more than the target keeps waiting, so a stall
//! costs the sound it held up and no lasting delay.

use std::collections::{BTreeMap, VecDeque};
use std::time::{Duration, Instant};

use super::packet::Sound;
use super::voice::{Listener, PACKET_MS};

/// The most packets waiting before the oldest go: 100 ms.
pub const MOST: u32 = 5;
/// The fewest and the most packets the buffer aims to hold: 20 to 60 ms.
const TARGET: std::ops::RangeInclusive<u32> = 1..=3;
/// What it aims at until it has seen enough packets to know the jitter.
const FIRST_TARGET: u32 = 2;
/// How many packets' lateness the target is chosen by: two seconds.
const SEEN: usize = 100;
/// How many packets it takes to know the jitter.
const ENOUGH: usize = 25;
/// How many slices in a row are carried on with nothing arriving, before
/// the speaker is left silent and the buffer fills again.
const CARRY_ON: u32 = 5;
/// How many ticks more than the target must keep waiting before one goes.
const SURPLUS_TICKS: u32 = 50;

/// How much later than the quickest recent one each packet arrives, with
/// two clocks that never agreed on a time and drift apart.
#[derive(Debug, Default)]
pub struct Lateness {
    began: Option<Instant>,
    /// The quickest offset of the window being filled, and of the one before.
    quickest: Option<i64>,
    before: Option<i64>,
    window: Option<Instant>,
}

/// How long the quickest packet stays the measure: long against jitter,
/// short against a route that changed or clocks that drift.
const WINDOW: Duration = Duration::from_secs(5);

impl Lateness {
    /// How many milliseconds later than the quickest recent packet one
    /// stamped `at_ms` arrives at `now`.
    pub fn of(&mut self, at_ms: u32, now: Instant) -> u32 {
        let began = *self.began.get_or_insert(now);
        let arrived = i64::try_from(now.duration_since(began).as_millis()).unwrap_or(i64::MAX);
        let offset = arrived - i64::from(at_ms);
        let window = *self.window.get_or_insert(now);
        if now.duration_since(window) >= WINDOW {
            self.before = self.quickest.take();
            self.window = Some(now);
        }
        self.quickest = Some(self.quickest.map_or(offset, |known| known.min(offset)));
        let quickest = self
            .before
            .into_iter()
            .chain(self.quickest)
            .min()
            .unwrap_or(offset);
        u32::try_from(offset - quickest).unwrap_or(0)
    }

    /// Measures from the next packet on, since the route has changed.
    pub fn forget(&mut self) {
        *self = Self::default();
    }
}

/// What became of the far end's packets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Heard {
    pub played: u64,
    /// Rebuilt from the copy in the packet after.
    pub rebuilt: u64,
    /// Carried on from the sound before.
    pub concealed: u64,
    /// Came after their turn.
    pub late: u64,
    /// Let go to keep the delay down.
    pub shed: u64,
}

/// How long the buffer waits to fill to its target.
const FILL_LIMIT: Duration = Duration::from_millis(100);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum State {
    /// Nothing came yet, or nothing has for a while.
    Dry,
    /// Waiting for the target before sound plays, since then.
    Filling(Instant),
    Playing,
}

/// The buffer.
pub struct Playout {
    listener: Listener,
    waiting: BTreeMap<u32, Sound>,
    /// The packet whose turn is next; earlier ones are late.
    next: u32,
    state: State,
    lateness: Lateness,
    seen: VecDeque<u32>,
    /// Slices carried on without moving `next`: the sound now runs this
    /// much later, unless the packet missing turns out to be lost.
    stretched: u32,
    /// Slices carried on in a row with nothing waiting.
    dry: u32,
    /// The fewest packets waiting over the ticks counted.
    surplus: (u32, u32),
    counts: Heard,
}

impl Playout {
    pub fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            listener: Listener::new()?,
            waiting: BTreeMap::new(),
            next: 0,
            state: State::Dry,
            lateness: Lateness::default(),
            seen: VecDeque::with_capacity(SEEN),
            stretched: 0,
            dry: 0,
            surplus: (u32::MAX, 0),
            counts: Heard::default(),
        })
    }

    pub fn counts(&self) -> Heard {
        self.counts
    }

    /// How many packets the buffer aims to hold now.
    pub fn target(&self) -> u32 {
        if self.seen.len() < ENOUGH {
            return FIRST_TARGET;
        }
        let mut seen: Vec<u32> = self.seen.iter().copied().collect();
        seen.sort_unstable();
        let most = seen[(seen.len() * 95 / 100).min(seen.len() - 1)];
        (1 + most.div_ceil(PACKET_MS)).clamp(*TARGET.start(), *TARGET.end())
    }

    /// A packet arrived.
    pub fn push(&mut self, sound: Sound, now: Instant) {
        let late = self.lateness.of(sound.at_ms, now);
        if self.seen.len() == SEEN {
            self.seen.pop_front();
        }
        self.seen.push_back(late);
        if sound.sequence < self.next {
            self.counts.late += 1;
            return;
        }
        // The buffer fills from the first packet after nothing.
        if self.waiting.is_empty() && self.state != State::Playing {
            self.state = State::Filling(now);
        }
        self.waiting.insert(sound.sequence, sound);
    }

    /// The next 20 ms for the speaker; `None` while there is nothing to
    /// play, before the first packet and after a stall.
    pub fn tick(&mut self, now: Instant) -> Option<Vec<i16>> {
        let target = self.target();
        match self.state {
            State::Dry => return None,
            State::Filling(since) => {
                let first = *self.waiting.first_key_value()?.0;
                if self.held_from(first) < target && now.duration_since(since) < FILL_LIMIT {
                    return None;
                }
                self.state = State::Playing;
                self.next = first;
            }
            State::Playing => {}
        }
        self.dry_out(target);
        loop {
            if let Some(sound) = self.waiting.remove(&self.next) {
                self.next = self.next.saturating_add(1);
                self.stretched = 0;
                self.dry = 0;
                self.counts.played += 1;
                return Some(self.listener.heard(&sound));
            }
            if self.waiting.is_empty() {
                self.dry += 1;
                if self.dry > CARRY_ON {
                    self.dry = 0;
                    self.stretched = 0;
                    self.state = State::Dry;
                    return None;
                }
                self.stretched += 1;
                self.counts.concealed += 1;
                return Some(self.listener.missed(None));
            }
            // It is lost, or later than its turn.
            self.next = self.next.saturating_add(1);
            if self.stretched > 0 {
                // Its place was already filled while nothing came.
                self.stretched -= 1;
                continue;
            }
            let after = self.waiting.get(&self.next);
            if after.is_some() {
                self.counts.rebuilt += 1;
            } else {
                self.counts.concealed += 1;
            }
            return Some(self.listener.missed(after));
        }
    }

    /// How many packets wait from `first` on, those missing between
    /// included.
    fn held_from(&self, first: u32) -> u32 {
        self.waiting
            .last_key_value()
            .map_or(0, |(last, _)| last.saturating_add(1).saturating_sub(first))
    }

    /// Lets the oldest go when more waits than should.
    fn dry_out(&mut self, target: u32) {
        let held = self.held_from(self.next);
        let excess = if held > MOST { held - target } else { 0 };
        let (fewest, ticks) = self.surplus;
        self.surplus = (fewest.min(held), ticks + 1);
        let steady = self.surplus.1 >= SURPLUS_TICKS;
        let excess = if steady && self.surplus.0 > target && excess == 0 {
            1
        } else {
            excess
        };
        if steady || excess > 0 {
            self.surplus = (u32::MAX, 0);
        }
        if excess == 0 {
            return;
        }
        // At once: the other end numbers its packets as it likes, and
        // counting up to a number far off would take the speaker's time.
        self.next = self.next.saturating_add(excess);
        let kept = self.waiting.split_off(&self.next);
        for sound in std::mem::replace(&mut self.waiting, kept).into_values() {
            // Heard but not played, so the next one follows on.
            self.listener.heard(&sound);
            self.counts.shed += 1;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::voice::{SAMPLES, Voice, hum};
    use super::*;

    /// A sender and a buffer, on a clock the test moves.
    struct Line {
        voice: Voice,
        playout: Playout,
        began: Instant,
        sent: u32,
    }

    impl Line {
        fn new() -> Self {
            Self {
                voice: Voice::new().unwrap(),
                playout: Playout::new().unwrap(),
                began: Instant::now(),
                sent: 0,
            }
        }

        fn at(&self, ms: u32) -> Instant {
            self.began + Duration::from_millis(u64::from(ms))
        }

        fn sound(&mut self) -> Sound {
            let samples = hum(self.sent as usize * SAMPLES, SAMPLES);
            let sound = self.voice.packet(&samples, self.sent * PACKET_MS).unwrap();
            self.sent += 1;
            sound
        }

        /// Runs `ticks` slices from slice `from`; `delay` says how late each
        /// packet arrives, `None` for one that never does. Returns whether
        /// each slice had sound.
        fn run(&mut self, ticks: u32, delay: impl Fn(u32) -> Option<u32>) -> Vec<bool> {
            let from = self.sent;
            let mut arrivals: Vec<(u32, Sound)> = Vec::new();
            for _ in 0..ticks {
                let sound = self.sound();
                if let Some(delay) = delay(sound.sequence) {
                    arrivals.push((sound.at_ms + delay, sound));
                }
            }
            arrivals.sort_by_key(|(at, _)| *at);
            let mut arrivals = arrivals.into_iter().peekable();
            (from..from + ticks)
                .map(|slice| {
                    // The speaker's clock ticks between arrivals.
                    let now = slice * PACKET_MS + 10;
                    while let Some((at, sound)) = arrivals.next_if(|(at, _)| *at <= now) {
                        let at = self.at(at);
                        self.playout.push(sound, at);
                    }
                    let now = self.at(now);
                    self.playout.tick(now).is_some()
                })
                .collect()
        }

        fn held(&self) -> u32 {
            self.playout.held_from(self.playout.next)
        }
    }

    #[test]
    fn a_number_from_far_away_takes_no_time() {
        let mut line = Line::new();
        line.run(20, |_| Some(5));
        let mut sound = line.sound();
        let began = Instant::now();
        for sequence in [u32::MAX - 1, u32::MAX, u32::MAX, 0, u32::MAX] {
            sound.sequence = sequence;
            for tick in 0..20 {
                line.playout.push(sound.clone(), line.at(500 + tick * 20));
                line.playout.tick(line.at(500 + tick * 20));
            }
        }
        assert!(began.elapsed() < Duration::from_millis(500));
        assert!(line.playout.waiting.len() <= MOST as usize);
    }

    #[test]
    fn a_steady_line_plays_everything_in_order_with_little_waiting() {
        let mut line = Line::new();
        assert!(line.playout.tick(line.began).is_none(), "nothing yet");
        let sounded = line.run(200, |_| Some(5));
        assert!(sounded.iter().skip(4).all(|sounded| *sounded));
        let counts = line.playout.counts();
        assert_eq!((counts.concealed, counts.rebuilt, counts.late), (0, 0, 0));
        assert_eq!(line.playout.target(), 1, "no jitter, one packet");
        assert!(line.held() <= 1, "{}", line.held());
        assert!(counts.shed <= 1);
    }

    #[test]
    fn a_lost_packet_is_rebuilt_and_costs_no_delay() {
        let mut line = Line::new();
        // Some jitter keeps the next packet in hand.
        line.run(300, |sequence| {
            (sequence % 25 != 20).then_some(if sequence % 7 == 0 { 24 } else { 2 })
        });
        let counts = line.playout.counts();
        assert!(counts.rebuilt >= 8, "{counts:?}");
        assert!(counts.concealed <= 4, "{counts:?}");
        assert!(line.held() <= 3);
    }

    #[test]
    fn packets_out_of_order_are_played_in_order() {
        let mut line = Line::new();
        // Every fifth comes after the one behind it.
        line.run(200, |sequence| Some(if sequence % 5 == 0 { 25 } else { 1 }));
        let counts = line.playout.counts();
        assert!(counts.late + counts.rebuilt <= 2, "{counts:?}");
        assert_eq!(line.playout.target(), 3, "a packet more for the jitter");
    }

    #[test]
    fn a_stall_leaves_no_delay_behind() {
        let mut line = Line::new();
        line.run(100, |_| Some(2));
        // 400 ms arrive at once, late.
        line.run(100, |sequence| {
            Some(if (100..120).contains(&sequence) {
                (120 - sequence) * PACKET_MS
            } else {
                2
            })
        });
        assert!(line.held() <= MOST, "{}", line.held());
        assert!(line.playout.counts().late + line.playout.counts().shed >= 10);
        line.run(300, |_| Some(2));
        assert!(line.held() <= 1, "back to where it was: {}", line.held());
    }

    #[test]
    fn a_long_silence_is_left_silent_and_starts_again() {
        let mut line = Line::new();
        line.run(50, |_| Some(2));
        let gap = line.run(50, |_| None);
        assert!(!gap[CARRY_ON as usize + 3..].iter().any(|sounded| *sounded));
        let again = line.run(50, |_| Some(2));
        assert!(again.iter().skip(4).all(|sounded| *sounded));
    }

    #[test]
    fn a_faster_clock_on_the_other_side_adds_no_delay() {
        let mut line = Line::new();
        for slice in 0..3_000_u32 {
            let now = line.at(slice * PACKET_MS);
            let sound = line.sound();
            line.playout.push(sound, now);
            // Two packets in a hundred more than are played.
            if slice % 50 == 0 {
                let sound = line.sound();
                line.playout.push(sound, now);
            }
            line.playout.tick(now);
            assert!(line.held() <= MOST);
        }
    }

    #[test]
    fn lateness_is_measured_from_the_quickest_recent_packet() {
        let began = Instant::now();
        let at = |ms: u64| began + Duration::from_millis(ms);
        let mut lateness = Lateness::default();
        assert_eq!(lateness.of(1_000, at(50)), 0);
        assert_eq!(lateness.of(1_020, at(100)), 30);
        assert_eq!(lateness.of(1_040, at(80)), 0, "quicker than the first");
        // The route takes 100 ms more from here: it is late, then normal.
        let mut last = 0;
        for step in 1..700_u32 {
            last = lateness.of(1_040 + step * 20, at(180 + u64::from(step) * 20));
            if step == 1 {
                assert_eq!(last, 100);
            }
        }
        assert_eq!(last, 0);
    }
}
