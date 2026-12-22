//! Sound on the connection the desktop already has, for a network that lets
//! no UDP through (ADR-010). TCP delivers everything in order however late,
//! so what waits to be sent waits here, where the oldest goes once there is
//! a newer one: a stall costs the sound it held up, and no delay after it.
//! The connection's own task takes from here whenever nothing it must
//! deliver waits.

use std::collections::VecDeque;
use std::sync::Mutex;

use tokio::sync::Notify;

use crate::remote::codec::MediaPacket;

/// Packets waiting at most: 100 ms of sound.
pub const WAITING: usize = 5;

/// One direction of one connection.
#[derive(Debug, Default)]
pub struct MediaQueue {
    waiting: Mutex<VecDeque<MediaPacket>>,
    arrived: Notify,
}

impl MediaQueue {
    /// Queues a packet, letting the oldest go if [`WAITING`] already wait.
    /// Whether one went.
    pub fn push(&self, packet: MediaPacket) -> bool {
        let mut waiting = self.lock();
        let full = waiting.len() >= WAITING;
        if full {
            waiting.pop_front();
        }
        waiting.push_back(packet);
        drop(waiting);
        self.arrived.notify_one();
        full
    }

    /// The oldest packet waiting, once there is one. Dropping the future
    /// loses nothing.
    pub async fn next(&self) -> MediaPacket {
        loop {
            if let Some(packet) = self.lock().pop_front() {
                return packet;
            }
            self.arrived.notified().await;
        }
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, VecDeque<MediaPacket>> {
        self.waiting
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn the_oldest_goes_when_the_connection_is_behind() {
        let queue = MediaQueue::default();
        let packet = |stream| MediaPacket {
            stream,
            packet: vec![1],
        };
        for stream in 0..WAITING as u32 {
            assert!(!queue.push(packet(stream)));
        }
        assert!(queue.push(packet(99)));
        for expected in [1, 2, 3, 4, 99] {
            assert_eq!(queue.next().await.stream, expected);
        }
        let waiting = tokio::time::timeout(std::time::Duration::from_millis(20), queue.next());
        assert!(waiting.await.is_err(), "nothing left");
        queue.push(packet(7));
        assert_eq!(queue.next().await.stream, 7);
    }
}
