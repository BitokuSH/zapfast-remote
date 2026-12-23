//! How much a connection may have under way while a call's sound is on it.
//!
//! TCP delivers in order, and the system takes far more to send than the
//! network carries at once. A picture or a file's chunk handed over before a
//! packet of sound is therefore in front of it all the way, and a second of
//! them is a second's delay. So while a call uses the connection, everything
//! large waits here until what went before it arrived: the sender marks how
//! far it got ([`Packet::Mark`](super::packet::Packet::Mark)), the other
//! side says when that mark reached it, and what may be under way in between
//! grows while marks come back promptly and shrinks when they stand in a
//! queue. A connection without a call on it is not held back.

use std::collections::VecDeque;
use std::time::{Duration, Instant};

/// Bytes under way to begin with, at least and at most.
const START: u64 = 32 * 1024;
const LEAST: u64 = 12 * 1024;
const MOST: u64 = 1024 * 1024;
/// How much a prompt mark adds.
const RISE: u64 = 4 * 1024;
/// A mark this much later than the quickest stood in a queue.
const QUEUED: Duration = Duration::from_millis(40);
/// Bytes between two marks, unless nothing more goes.
const MARK_EVERY: u64 = 8 * 1024;
/// The quickest mark is one of the last while, since a path can change.
const FLOOR_LIFE: Duration = Duration::from_secs(20);

#[derive(Debug)]
pub struct Pace {
    sent: u64,
    marked: u64,
    arrived: u64,
    window: u64,
    marks: VecDeque<(u64, Instant)>,
    /// The quickest mark of this while and of the one before.
    floor: [Option<Duration>; 2],
    floor_since: Option<Instant>,
    cut_at: Option<Instant>,
    /// The least time over the quickest since it was last asked.
    queued: Option<Duration>,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            sent: 0,
            marked: 0,
            arrived: 0,
            window: START,
            marks: VecDeque::new(),
            floor: [None; 2],
            floor_since: None,
            cut_at: None,
            queued: None,
        }
    }
}

impl Pace {
    /// Whether more may go now.
    pub fn room(&self) -> bool {
        self.sent - self.arrived < self.window
    }

    pub fn sent(&mut self, bytes: usize) {
        self.sent += bytes as u64;
    }

    /// The mark to send now, if one is due: `idle` when nothing large
    /// follows.
    pub fn mark(&mut self, idle: bool, now: Instant) -> Option<u64> {
        let unmarked = self.sent - self.marked;
        if unmarked == 0 || unmarked < MARK_EVERY && !idle && self.room() {
            return None;
        }
        self.marked = self.sent;
        self.marks.push_back((self.sent, now));
        Some(self.sent)
    }

    /// The other side has everything up to the mark `total`.
    pub fn arrived(&mut self, total: u64, now: Instant) {
        let limited = !self.room();
        let mut took = None;
        while let Some(&(mark, at)) = self.marks.front() {
            if mark > total {
                break;
            }
            self.marks.pop_front();
            self.arrived = mark;
            took = Some(now.saturating_duration_since(at));
        }
        let Some(took) = took else {
            return;
        };
        if self
            .floor_since
            .is_none_or(|since| now.duration_since(since) >= FLOOR_LIFE)
        {
            self.floor_since = Some(now);
            self.floor = [None, self.floor[0]];
        }
        self.floor[0] = Some(self.floor[0].map_or(took, |floor| floor.min(took)));
        let floor = self.floor.iter().flatten().min().copied().unwrap_or(took);
        let queued = took.saturating_sub(floor);
        self.queued = Some(self.queued.map_or(queued, |least| least.min(queued)));
        if queued >= QUEUED {
            // Once per round trip: the marks behind this one stood in the
            // same queue.
            if self.cut_at.is_none_or(|at| now.duration_since(at) >= took) {
                self.cut_at = Some(now);
                self.window = (self.window * 7 / 10).max(LEAST);
            }
        } else if limited {
            self.window = (self.window + RISE).min(MOST);
        }
    }

    /// How long things stand in the connection's queue: the least of what
    /// the marks said since the last time.
    pub fn take_queued(&mut self) -> Option<Duration> {
        self.queued.take()
    }

    pub fn window(&self) -> u64 {
        self.window
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A link of `rate` bytes a millisecond with a round trip of `trip`
    /// milliseconds, filled as fast as it is let: what a packet of sound
    /// stands behind, in milliseconds, at its worst after the first seconds,
    /// and the bytes carried.
    fn fill(rate: u64, trip: u64) -> (u64, u64) {
        let start = Instant::now();
        let mut pace = Pace::default();
        let (mut free_at, mut worst, mut carried) = (0, 0, 0);
        let mut under_way: VecDeque<(u64, u64)> = VecDeque::new();
        for ms in 0..20_000 {
            let now = start + Duration::from_millis(ms);
            while let Some(&(due, total)) = under_way.front()
                && due <= ms
            {
                under_way.pop_front();
                pace.arrived(total, now);
            }
            while pace.room() {
                pace.sent(MARK_EVERY as usize);
                free_at = u64::max(free_at, ms) + MARK_EVERY / rate;
                carried += MARK_EVERY;
                if let Some(total) = pace.mark(false, now) {
                    under_way.push_back((free_at + trip, total));
                }
            }
            if ms > 5_000 {
                worst = worst.max(free_at.saturating_sub(ms));
            }
        }
        (worst, carried)
    }

    #[test]
    fn a_link_is_used_without_a_queue_on_it() {
        for (rate, trip) in [(125, 20), (1250, 20), (1250, 100), (12_500, 10)] {
            let (worst, carried) = fill(rate, trip);
            let could = rate * 20_000;
            assert!(worst < 130, "{rate} B/ms, {trip} ms: {worst} ms behind");
            assert!(
                carried * 2 > could,
                "{rate} B/ms, {trip} ms: {carried} of {could}"
            );
        }
        // Even a link slower than a call's video stands no more than what
        // is least under way.
        let (worst, _) = fill(30, 40);
        assert!(worst < 2 * LEAST / 30 + 300, "{worst} ms behind");
    }

    #[test]
    fn a_mark_goes_when_enough_did_or_nothing_follows() {
        let mut pace = Pace::default();
        let now = Instant::now();
        assert_eq!(pace.mark(true, now), None, "nothing to mark");
        pace.sent(100);
        assert_eq!(pace.mark(false, now), None);
        assert_eq!(pace.mark(true, now), Some(100));
        assert_eq!(pace.mark(true, now), None);
        pace.sent(START as usize);
        assert!(!pace.room());
        assert_eq!(pace.mark(false, now), Some(100 + START));
        // One nobody sent changes nothing.
        pace.arrived(50, now);
        assert!(!pace.room());
        pace.arrived(100 + START, now + Duration::from_millis(5));
        assert!(pace.room() && pace.take_queued().is_some());
        assert_eq!(pace.take_queued(), None);
    }
}
