//! A call's media on the connection the desktop already has, for a network
//! that lets no UDP through (ADR-010). TCP delivers everything in order
//! however late, so what waits to be sent waits here, where it can still be
//! let go. The connection's own task takes from here whenever nothing it
//! must deliver waits: first what the two ends tell each other, then sound,
//! whose oldest goes once there is too much of it, then pictures, whole or
//! not at all.
//!
//! What the system already took to send cannot be overtaken any more. While
//! a call is on the connection, pictures and the chunks of files are
//! therefore let out no faster than they arrive ([`Pace`]).

use std::collections::VecDeque;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use super::pace::Pace;
use super::packet::{LINK, Packet};
use crate::remote::codec::MediaPacket;

/// Packets of sound waiting at most: 100 ms.
pub const WAITING: usize = 5;

/// Messages waiting at most; a connection this far behind is gone.
const MESSAGES: usize = 64;

/// The largest chunk of a file that goes while a call is on the connection.
pub const CHUNK: usize = 8 * 1024;

/// One direction of one connection.
#[derive(Debug, Default)]
pub struct MediaQueue {
    waiting: Mutex<Waiting>,
    /// There may be something to take.
    arrived: Notify,
    /// There may be room for something large.
    room: Notify,
}

#[derive(Debug, Default)]
struct Waiting {
    messages: VecDeque<MediaPacket>,
    sound: VecDeque<MediaPacket>,
    /// The pictures' pieces; the last of each closes it.
    pictures: VecDeque<(MediaPacket, bool)>,
    /// How many calls use the connection.
    calls: usize,
    pace: Pace,
}

/// A call on the connection, for as long as this lives.
#[derive(Debug)]
pub struct OnConnection(std::sync::Arc<MediaQueue>);

impl Drop for OnConnection {
    fn drop(&mut self) {
        self.0.lock().calls -= 1;
        self.0.room.notify_one();
    }
}

impl MediaQueue {
    /// A call's media goes this way from here on.
    pub fn enter(self: &std::sync::Arc<Self>) -> OnConnection {
        let mut waiting = self.lock();
        if waiting.calls == 0 {
            waiting.pace = Pace::default();
        }
        waiting.calls += 1;
        drop(waiting);
        OnConnection(self.clone())
    }

    /// Whether a call's media goes this way.
    pub fn is_used(&self) -> bool {
        self.lock().calls > 0
    }

    /// Queues sound, letting the oldest go if [`WAITING`] already wait.
    /// Whether one went.
    pub fn push(&self, packet: MediaPacket) -> bool {
        let mut waiting = self.lock();
        let full = waiting.sound.len() >= WAITING;
        if full {
            waiting.sound.pop_front();
        }
        waiting.sound.push_back(packet);
        drop(waiting);
        self.arrived.notify_one();
        full
    }

    /// Queues what must arrive. `false` if the connection takes nothing any
    /// more.
    pub fn tell(&self, packet: MediaPacket) -> bool {
        let mut waiting = self.lock();
        let room = waiting.messages.len() < MESSAGES;
        if room {
            waiting.messages.push_back(packet);
        }
        drop(waiting);
        self.arrived.notify_one();
        room
    }

    /// Queues one picture's packets.
    pub fn picture(&self, packets: impl Iterator<Item = MediaPacket>) {
        let mut waiting = self.lock();
        let mut packets = packets.peekable();
        while let Some(packet) = packets.next() {
            let last = packets.peek().is_none();
            waiting.pictures.push_back((packet, last));
        }
        drop(waiting);
        self.arrived.notify_one();
    }

    /// How many pictures wait, one half gone included.
    pub fn pictures(&self) -> usize {
        let waiting = self.lock();
        waiting.pictures.iter().filter(|(_, last)| *last).count()
    }

    /// The connection is a new one: nothing of the last is under way on it.
    pub fn reset(&self) {
        let mut waiting = self.lock();
        waiting.messages.clear();
        waiting.sound.clear();
        waiting.pictures.clear();
        waiting.pace = Pace::default();
    }

    /// Lets go of the pictures of `stream` that wait, since nobody expects
    /// them.
    pub fn clear(&self, stream: u32) {
        self.lock()
            .pictures
            .retain(|(packet, _)| packet.stream != stream);
    }

    /// The next packet to send, once there is one. Dropping the future loses
    /// nothing.
    pub async fn next(&self) -> MediaPacket {
        loop {
            if let Some(packet) = self.take() {
                return packet;
            }
            self.arrived.notified().await;
        }
    }

    fn take(&self) -> Option<MediaPacket> {
        let mut waiting = self.lock();
        let waiting = &mut *waiting;
        if let Some(packet) = waiting.messages.pop_front() {
            return Some(packet);
        }
        if let Some(packet) = waiting.sound.pop_front() {
            return Some(packet);
        }
        let idle = waiting.pictures.is_empty();
        if waiting.calls > 0
            && let Some(total) = waiting.pace.mark(idle, Instant::now())
        {
            return Some(link(&Packet::Mark(total)));
        }
        if waiting.calls > 0 && !waiting.pace.room() {
            return None;
        }
        let (packet, _) = waiting.pictures.pop_front()?;
        waiting.pace.sent(packet.packet.len());
        if waiting.pictures.is_empty() {
            self.room.notify_one();
        }
        Some(packet)
    }

    /// Waits until a chunk of a file may go. At once with no call on the
    /// connection.
    pub async fn chunk_room(&self) {
        loop {
            {
                let waiting = self.lock();
                if waiting.calls == 0 || waiting.pace.room() && waiting.pictures.is_empty() {
                    return;
                }
            }
            self.room.notified().await;
        }
    }

    /// A chunk of a file of `bytes` went.
    pub fn chunk_sent(&self, bytes: usize) {
        let mut waiting = self.lock();
        if waiting.calls > 0 {
            waiting.pace.sent(bytes);
        }
        drop(waiting);
        self.arrived.notify_one();
    }

    /// Takes a packet that arrived, if it is one about the connection
    /// itself.
    pub fn heard(&self, packet: &MediaPacket) -> bool {
        if packet.stream != LINK {
            return false;
        }
        match Packet::decode(&packet.packet) {
            Some(Packet::Mark(total)) => {
                self.tell(link(&Packet::Took(total)));
            }
            Some(Packet::Took(total)) => {
                self.lock().pace.arrived(total, Instant::now());
                self.arrived.notify_one();
                self.room.notify_one();
            }
            _ => {}
        }
        true
    }

    /// How long things stand in the connection's queue, as far as was seen
    /// since the last time.
    pub fn take_queued(&self) -> Option<Duration> {
        self.lock().pace.take_queued()
    }

    /// Packets of sound and pictures waiting, for the log.
    pub fn depth(&self) -> (usize, usize) {
        let waiting = self.lock();
        (waiting.sound.len(), waiting.pictures.len())
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Waiting> {
        self.waiting
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }
}

fn link(packet: &Packet) -> MediaPacket {
    MediaPacket {
        stream: LINK,
        packet: packet.encode(),
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::*;

    fn packet(stream: u32) -> MediaPacket {
        MediaPacket {
            stream,
            packet: vec![1; 4000],
        }
    }

    #[tokio::test]
    async fn the_oldest_goes_when_the_connection_is_behind() {
        let queue = MediaQueue::default();
        for stream in 0..WAITING as u32 {
            assert!(!queue.push(packet(stream)));
        }
        assert!(queue.push(packet(99)));
        for expected in [1, 2, 3, 4, 99] {
            assert_eq!(queue.next().await.stream, expected);
        }
        let waiting = tokio::time::timeout(Duration::from_millis(20), queue.next());
        assert!(waiting.await.is_err(), "nothing left");
        queue.push(packet(7));
        assert_eq!(queue.next().await.stream, 7);
    }

    #[tokio::test]
    async fn sound_and_messages_overtake_pictures_which_wait_for_room() {
        let queue = Arc::new(MediaQueue::default());
        let on = queue.enter();
        queue.picture((0..20).map(|_| packet(1)));
        queue.push(packet(2));
        queue.tell(packet(3));
        assert_eq!(queue.next().await.stream, 3);
        assert_eq!(queue.next().await.stream, 2);
        assert_eq!((queue.pictures(), queue.depth()), (1, (0, 20)));
        // Until enough is under way, with marks between.
        let mut marks = Vec::new();
        let mut sent = 0;
        while let Ok(packet) = tokio::time::timeout(Duration::from_millis(20), queue.next()).await {
            match Packet::decode(&packet.packet) {
                Some(Packet::Mark(total)) => marks.push(total),
                _ => sent += 1,
            }
        }
        assert!((5..15).contains(&sent), "{sent} sent");
        let last = *marks.last().unwrap();
        assert_eq!(last, 4000 * sent, "all of it is marked");
        let chunk = tokio::time::timeout(Duration::from_millis(20), queue.chunk_room());
        assert!(chunk.await.is_err(), "nor is there room for a file");
        // Sound still goes.
        queue.push(packet(2));
        assert_eq!(queue.next().await.stream, 2);

        // The other side has it: more goes.
        let other = MediaQueue::default();
        assert!(other.heard(&link(&Packet::Mark(last))));
        let took = other.next().await;
        assert!(queue.heard(&took));
        assert_eq!(queue.next().await.stream, 1);
        queue.clear(1);
        assert_eq!(queue.pictures(), 0);
        assert!(!queue.heard(&packet(1)));

        // Without a call nothing is held back.
        drop(on);
        queue.chunk_sent(10 << 20);
        queue.chunk_room().await;
        assert!(!queue.is_used());
    }
}
