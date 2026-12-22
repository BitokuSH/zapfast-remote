//! The desktop's microphone on the server, between the network and the
//! engine: packets become the engine's 60 ms frames as soon as they can.
//!
//! The person's voice is already behind by the time it is here and the
//! engine has a queue of its own that lets the oldest go, so nothing waits
//! to smooth the network's jitter out. A desktop records 60 ms at a time
//! and sends it as three packets; once the three are in, the frame goes. A
//! packet missing or out of order is waited for 20 ms, then rebuilt
//! from the copy the next one carries or carried on from the sound before.
//! What a stall held up for more than [`STALE`] is dropped rather than
//! said late.

use std::time::{Duration, Instant};

use super::packet::Sound;
use super::playout::Lateness;
use super::voice::Listener;

/// Packets in one of the engine's frames.
pub const GROUP: u32 = 3;
/// How long a frame waits for a packet it lacks.
const PATIENCE: Duration = Duration::from_millis(20);
/// How much later than the quickest a packet may be and still be said.
pub const STALE: u32 = 150;
/// How long everything may be stale before the route counts as changed.
const ROUTE_CHANGED: Duration = Duration::from_secs(1);

/// What became of the microphone's packets.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Said {
    pub heard: u64,
    /// Rebuilt or carried on.
    pub concealed: u64,
    /// Too old to be said, or after their frame went.
    pub dropped: u64,
}

struct Group {
    number: u32,
    slots: [Option<Sound>; GROUP as usize],
    since: Instant,
}

/// One call's microphone.
pub struct Uplink {
    listener: Listener,
    lateness: Lateness,
    stale_since: Option<Instant>,
    group: Option<Group>,
    /// The first group not yet handed on.
    next: u32,
    counts: Said,
}

impl Uplink {
    pub fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            listener: Listener::new()?,
            lateness: Lateness::default(),
            stale_since: None,
            group: None,
            next: 0,
            counts: Said::default(),
        })
    }

    pub fn counts(&self) -> Said {
        self.counts
    }

    /// A packet arrived. Returns the engine's frames it completes.
    pub fn push(&mut self, sound: Sound, now: Instant) -> Vec<Vec<i16>> {
        let mut frames = Vec::new();
        if self.is_stale(&sound, now) {
            self.counts.dropped += 1;
            return frames;
        }
        let number = sound.sequence / GROUP;
        if number < self.next
            || self
                .group
                .as_ref()
                .is_some_and(|group| number < group.number)
        {
            self.counts.dropped += 1;
            return frames;
        }
        if self
            .group
            .as_ref()
            .is_some_and(|group| group.number < number)
        {
            let after = (sound.sequence.is_multiple_of(GROUP)
                && self.group.as_ref().is_some_and(|g| g.number + 1 == number))
            .then_some(&sound);
            frames.extend(self.finish(after));
        }
        if self.group.is_none() {
            // One frame lost whole is carried on through. More is a gap the
            // listener hears as one: filling it would only add delay.
            if self.next > 0 && number == self.next + 1 {
                frames.push(self.lost());
            }
            self.group = Some(Group {
                number,
                slots: Default::default(),
                since: now,
            });
        }
        if let Some(group) = &mut self.group {
            let slot = (sound.sequence % GROUP) as usize;
            group.slots[slot] = Some(sound);
            if group.slots.iter().all(Option::is_some) {
                frames.extend(self.finish(None));
            }
        }
        frames
    }

    /// When [`Self::flush`] is due: a frame waits for a packet it lacks.
    pub fn due(&self) -> Option<Instant> {
        self.group.as_ref().map(|group| group.since + PATIENCE)
    }

    /// The frame that waited long enough, with what it lacks concealed.
    pub fn flush(&mut self, now: Instant) -> Option<Vec<i16>> {
        self.due().filter(|due| *due <= now)?;
        self.finish(None)
    }

    fn is_stale(&mut self, sound: &Sound, now: Instant) -> bool {
        if self.lateness.of(sound.at_ms, now) <= STALE {
            self.stale_since = None;
            return false;
        }
        let since = *self.stale_since.get_or_insert(now);
        if now.duration_since(since) < ROUTE_CHANGED {
            return true;
        }
        // Not a stall's leftovers: everything takes longer now.
        self.lateness.forget();
        self.stale_since = None;
        self.lateness.of(sound.at_ms, now);
        false
    }

    fn finish(&mut self, after: Option<&Sound>) -> Option<Vec<i16>> {
        let Group { number, slots, .. } = self.group.take()?;
        self.next = number + 1;
        let mut frame = Vec::with_capacity(960);
        for (index, slot) in slots.iter().enumerate() {
            frame.extend(match slot {
                Some(sound) => {
                    self.counts.heard += 1;
                    self.listener.heard(sound)
                }
                None => {
                    self.counts.concealed += 1;
                    let next = match slots.get(index + 1) {
                        Some(next) => next.as_ref(),
                        None => after,
                    };
                    self.listener.missed(next)
                }
            });
        }
        Some(frame)
    }

    fn lost(&mut self) -> Vec<i16> {
        self.counts.concealed += u64::from(GROUP);
        (0..GROUP)
            .flat_map(|_| self.listener.missed(None))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::super::voice::{PACKET_MS, SAMPLES, Voice, hum};
    use super::*;

    fn sounds(count: u32) -> Vec<Sound> {
        let mut voice = Voice::new().unwrap();
        (0..count)
            .map(|index| {
                let samples = hum(index as usize * SAMPLES, SAMPLES);
                voice.packet(&samples, index * PACKET_MS).unwrap()
            })
            .collect()
    }

    #[test]
    fn three_packets_make_the_engines_frame_at_once() {
        let mut uplink = Uplink::new().unwrap();
        let now = Instant::now();
        let mut frames = 0;
        for sound in sounds(9) {
            let last = sound.sequence % GROUP == GROUP - 1;
            let made = uplink.push(sound, now);
            assert_eq!(made.len(), usize::from(last));
            assert!(made.iter().all(|frame| frame.len() == 960));
            frames += made.len();
        }
        assert_eq!(frames, 3);
        assert_eq!(uplink.counts().heard, 9);
        assert!(uplink.due().is_none());
    }

    #[test]
    fn packets_of_a_frame_may_come_in_any_order() {
        let mut uplink = Uplink::new().unwrap();
        let now = Instant::now();
        let sounds = sounds(3);
        assert!(uplink.push(sounds[2].clone(), now).is_empty());
        assert!(uplink.push(sounds[0].clone(), now).is_empty());
        assert_eq!(uplink.push(sounds[1].clone(), now).len(), 1);
        assert_eq!(uplink.counts().concealed, 0);
    }

    #[test]
    fn a_packet_lost_is_waited_for_a_moment_then_concealed() {
        let mut uplink = Uplink::new().unwrap();
        let now = Instant::now();
        let sounds = sounds(12);
        uplink.push(sounds[0].clone(), now);
        uplink.push(sounds[2].clone(), now);
        assert!(uplink.flush(now).is_none(), "not yet");
        let due = uplink.due().unwrap();
        assert_eq!(uplink.flush(due).unwrap().len(), 960);
        assert_eq!(uplink.counts().concealed, 1);
        assert!(uplink.push(sounds[1].clone(), due).is_empty(), "too late");
        assert_eq!(uplink.counts().dropped, 1);
        // The last of a frame missing: the next frame's first finishes it.
        uplink.push(sounds[3].clone(), due);
        uplink.push(sounds[4].clone(), due);
        assert_eq!(uplink.push(sounds[6].clone(), due).len(), 1);
        // A whole frame lost is one frame carried on.
        uplink.push(sounds[7].clone(), due);
        assert_eq!(uplink.push(sounds[8].clone(), due).len(), 1);
    }

    #[test]
    fn what_a_stall_held_up_is_not_said_late() {
        let mut uplink = Uplink::new().unwrap();
        let began = Instant::now();
        let sounds = sounds(400);
        let at = |ms: u32| began + Duration::from_millis(u64::from(ms));
        let mut said = 0;
        for sound in &sounds[..30] {
            said += uplink.push(sound.clone(), at(sound.at_ms)).len();
        }
        assert_eq!(said, 10);
        // 600 ms of it arrive at once.
        let resumed = at(60 * PACKET_MS);
        let burst: usize = sounds[30..60]
            .iter()
            .map(|sound| uplink.push(sound.clone(), resumed).len())
            .sum();
        assert!((1..=3).contains(&burst), "{burst} frames");
        // A route that takes longer from here is not a stall.
        let late: usize = sounds[60..180]
            .iter()
            .map(|sound| uplink.push(sound.clone(), at(sound.at_ms + 400)).len())
            .sum();
        assert!(late >= 20, "{late} frames");
    }
}
