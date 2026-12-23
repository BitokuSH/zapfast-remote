//! The camera of a test. No test opens a real one: this stands where [`crate::camera`] does, and
//! opens only under a name that begins with `fake:`, so a call that picks no camera is one on a
//! computer without any.
//!
//! `fake:<luma>` is a bar moving over a flat grey of that brightness, 640 by 360 at 25 frames a
//! second in real time; `fake:<luma>:<frames>` is unplugged after that many. `fake:busy` is noise,
//! which costs all the rate the encoder has.

use std::time::{Duration, Instant};

pub use crate::camera::Read;

const SIZE: (usize, usize) = (640, 360);
const FPS: u32 = 25;

/// None that anything would find by itself.
pub fn cameras() -> Vec<(String, String)> {
    Vec::new()
}

pub struct Source {
    luma: u8,
    left: Option<u32>,
    busy: bool,
    began: Instant,
    taken: u32,
}

impl Source {
    pub fn open(id: Option<&str>, _budget: (usize, usize), _fps: u32) -> Result<Self, String> {
        let busy = id == Some("fake:busy");
        let mut parts = id
            .and_then(|id| id.strip_prefix("fake:"))
            .ok_or("no camera is connected")?
            .split(':');
        Ok(Self {
            luma: parts
                .next()
                .and_then(|luma| if busy { Some(128) } else { luma.parse().ok() })
                .ok_or("not a camera")?,
            left: parts.next().and_then(|frames| frames.parse().ok()),
            busy,
            began: Instant::now(),
            taken: 0,
        })
    }

    pub fn size(&self) -> (usize, usize) {
        SIZE
    }

    pub fn fps(&self) -> u32 {
        FPS
    }

    pub fn read(&mut self, out: &mut [u8], size: (usize, usize)) -> Read {
        let read = self.skip();
        let (width, height) = size;
        let (luma, chroma) = out.split_at_mut(width * height);
        let bar = self.taken as usize * 8 % width;
        for row in luma.chunks_exact_mut(width) {
            row.fill(self.luma);
            row[bar..(bar + width / 8).min(width)].fill(self.luma ^ 0x60);
        }
        if self.busy {
            for (at, sample) in luma.iter_mut().enumerate() {
                let cell = (at % width / 8 + at / width / 8 * 80 + self.taken as usize) as u32;
                *sample = 64 + (cell.wrapping_mul(2_654_435_761) >> 25) as u8;
            }
        }
        chroma.fill(128);
        read
    }

    pub fn skip(&mut self) -> Read {
        if let Some(left) = &mut self.left {
            if *left == 0 {
                return Read::Ended;
            }
            *left -= 1;
        }
        self.taken += 1;
        let due = self.began + Duration::from_secs(1) * self.taken / FPS;
        std::thread::sleep(due.saturating_duration_since(Instant::now()));
        Read::Frame(Instant::now())
    }

    pub fn stop(&mut self) {}
}
