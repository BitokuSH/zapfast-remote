//! What waits for one connection: the frames its task has not sent yet.
//!
//! The hub never waits for a client, so what a client has not taken waits
//! here, and here is where a client that takes nothing is found out. The
//! bound is on bytes, not on frames: one turn of a worker brings thousands
//! of small events at once (each contact of a first history sync is one),
//! more than any connection's task can send before the hub is done with
//! them, and a client is not slow for that. Bytes are what the server's
//! memory is made of, and how far behind a client really is.
//!
//! A frame is encoded once, whoever it goes to, and every queue it waits in
//! shares those bytes ([`Encoded`]). Of whole lists (the chats, the labels,
//! the number of the newest change), which say everything again each time,
//! an older one that waits is let go for a newer one once a client is behind
//! ([`BEHIND`]): it would only be drawn over.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use tokio::sync::Notify;

use crate::remote::codec::{CodecError, encode_from_server};
use crate::remote::wire::{Broadcast, Frame, RemoteAccountId};

/// How many bytes wait for a connection before it counts as too slow and is
/// disconnected. Twice the largest frame, so one always fits behind another.
pub const OUTGOING_BYTES: usize = 32 * 1024 * 1024;

/// What a waiting frame counts beside its bytes, or small ones would cost
/// more memory than was counted.
const OVERHEAD: usize = 128;

/// From how many waiting bytes on a client is behind.
const BEHIND: usize = 1024 * 1024;

/// Which whole list a frame is.
#[derive(Clone, Debug, PartialEq, Eq)]
struct List {
    account: RemoteAccountId,
    kind: &'static str,
}

impl List {
    fn of(frame: &Frame) -> Option<Self> {
        let (account, kind) = match frame {
            Frame::Changed(changed) => (&changed.account, "Changed"),
            Frame::Notice(notice) => (
                &notice.account,
                match &notice.body {
                    Broadcast::Chats(_) => "Chats",
                    Broadcast::Labels(_) => "Labels",
                    Broadcast::Communities(_) => "Communities",
                    Broadcast::Drafts(_) => "Drafts",
                    _ => return None,
                },
            ),
            _ => return None,
        };
        Some(Self {
            account: account.clone(),
            kind,
        })
    }
}

/// A frame as it goes on the wire. Cloning shares the bytes.
#[derive(Clone)]
pub struct Encoded {
    bytes: Arc<[u8]>,
    list: Option<List>,
}

impl std::fmt::Debug for Encoded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Encoded")
            .field("len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

impl Encoded {
    /// Encodes `frame`; fails for one longer than a client takes.
    pub fn new(frame: &Frame) -> Result<Self, CodecError> {
        Ok(Self {
            bytes: encode_from_server(frame)?.into(),
            list: List::of(frame),
        })
    }

    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    fn cost(&self) -> usize {
        self.bytes.len() + OVERHEAD
    }
}

/// Why a frame was not queued.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Refused {
    /// The client is too far behind: `waiting` bytes wait for it.
    Full { waiting: usize },
    /// The connection's task ended.
    Closed,
}

#[derive(Default)]
struct Waiting {
    frames: VecDeque<Encoded>,
    bytes: usize,
    /// The hub or the connection's task let go of its end.
    closed: bool,
}

struct Shared {
    waiting: Mutex<Waiting>,
    arrived: Notify,
    limit: usize,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, Waiting> {
        self.waiting.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn close(&self) {
        self.lock().closed = true;
        self.arrived.notify_one();
    }
}

/// The hub's end.
pub struct Outgoing(Arc<Shared>);

/// The connection's task's end.
pub struct Taker(Arc<Shared>);

/// A queue of at most `limit` bytes. One frame always fits in an empty one.
pub fn queue(limit: usize) -> (Outgoing, Taker) {
    let shared = Arc::new(Shared {
        waiting: Mutex::default(),
        arrived: Notify::new(),
        limit,
    });
    (Outgoing(shared.clone()), Taker(shared))
}

impl Outgoing {
    /// Queues `frame` behind the others. Never waits.
    pub fn push(&self, frame: Encoded) -> Result<(), Refused> {
        let mut waiting = self.0.lock();
        if waiting.closed {
            return Err(Refused::Closed);
        }
        let after = waiting.bytes + frame.cost();
        if after > BEHIND.min(self.0.limit) && frame.list.is_some() {
            let waiting = &mut *waiting;
            let bytes = &mut waiting.bytes;
            waiting.frames.retain(|older| {
                let stays = older.list != frame.list;
                if !stays {
                    *bytes -= older.cost();
                }
                stays
            });
        }
        if !waiting.frames.is_empty() && waiting.bytes + frame.cost() > self.0.limit {
            return Err(Refused::Full {
                waiting: waiting.bytes,
            });
        }
        waiting.bytes += frame.cost();
        waiting.frames.push_back(frame);
        drop(waiting);
        self.0.arrived.notify_one();
        Ok(())
    }
}

impl Drop for Outgoing {
    fn drop(&mut self) {
        self.0.close();
    }
}

impl Taker {
    /// The next frame if one waits.
    pub fn try_next(&mut self) -> Option<Encoded> {
        let mut waiting = self.0.lock();
        let frame = waiting.frames.pop_front()?;
        waiting.bytes -= frame.cost();
        Some(frame)
    }

    /// The next frame once there is one; `None` once the hub let go of its
    /// end and nothing waits. Dropping the future loses nothing.
    pub async fn next(&mut self) -> Option<Encoded> {
        loop {
            if let Some(frame) = self.try_next() {
                return Some(frame);
            }
            if self.0.lock().closed {
                // Whatever was queued before it closed goes out first.
                return self.try_next();
            }
            self.0.arrived.notified().await;
        }
    }
}

impl Drop for Taker {
    fn drop(&mut self) {
        let mut waiting = self.0.lock();
        waiting.closed = true;
        waiting.frames = VecDeque::new();
        waiting.bytes = 0;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::model::Chat;
    use crate::remote::wire::{ChangeSeq, Changed, Notice, Ping};

    fn ping(seq: u64) -> Encoded {
        Encoded::new(&Frame::Ping(Ping { seq })).unwrap()
    }

    fn notice(account: &str, body: Broadcast) -> Encoded {
        Encoded::new(&Frame::Notice(Notice {
            account: RemoteAccountId(account.into()),
            after_change: None,
            body,
        }))
        .unwrap()
    }

    /// A chat list of about `size` bytes.
    fn chats(account: &str, size: usize) -> Encoded {
        let mut chat = Chat::new("fixture".into(), "Fixture".into());
        chat.group_description = Some("x".repeat(size));
        notice(account, Broadcast::Chats(vec![chat]))
    }

    #[tokio::test]
    async fn frames_come_out_in_order_and_the_last_ones_after_the_hub_let_go() {
        let (hub, mut task) = queue(OUTGOING_BYTES);
        let sent: Vec<Encoded> = (0..3).map(ping).collect();
        for frame in &sent {
            hub.push(frame.clone()).unwrap();
        }
        assert_eq!(task.next().await.unwrap().bytes(), sent[0].bytes());
        drop(hub);
        assert_eq!(task.next().await.unwrap().bytes(), sent[1].bytes());
        assert_eq!(task.next().await.unwrap().bytes(), sent[2].bytes());
        assert!(task.next().await.is_none());
    }

    #[tokio::test]
    async fn the_bound_is_on_bytes_and_every_frame_counts() {
        let limit = 64 * 1024;
        let (hub, mut task) = queue(limit);
        let mut queued = 0;
        let waiting = loop {
            match hub.push(ping(queued)) {
                Ok(()) => queued += 1,
                Err(Refused::Full { waiting }) => break waiting,
                Err(other) => panic!("{other:?}"),
            }
        };
        assert!(waiting <= limit && waiting > limit - 1024);
        assert!(queued as usize <= limit / OVERHEAD, "no frame is free");
        // Room again as soon as one is taken.
        task.try_next().unwrap();
        hub.push(ping(0)).unwrap();
        while task.try_next().is_some() {}
        assert_eq!(hub.0.lock().bytes, 0);
        // An empty queue takes a frame of any size.
        hub.push(chats("1", 2 * limit)).unwrap();
        assert!(matches!(hub.push(ping(0)), Err(Refused::Full { .. })));
        drop(task);
        assert_eq!(hub.push(ping(0)), Err(Refused::Closed));
        assert_eq!(hub.0.lock().bytes, 0, "and frees what waited");
    }

    #[tokio::test]
    async fn a_client_behind_gets_the_newest_list_only() {
        let (hub, mut task) = queue(OUTGOING_BYTES);
        // Not behind: every one arrives.
        for _ in 0..3 {
            hub.push(chats("1", 100)).unwrap();
        }
        assert_eq!(hub.0.lock().frames.len(), 3);
        while task.try_next().is_some() {}

        let other = chats("2", 100);
        hub.push(other.clone()).unwrap();
        // 200 MB of lists in all, for a client that takes nothing.
        for _ in 0..200 {
            hub.push(ping(7)).unwrap();
            hub.push(chats("1", 1024 * 1024)).unwrap();
        }
        let newest = chats("1", 1024 * 1024 + 1);
        hub.push(newest.clone()).unwrap();
        let mut left = Vec::new();
        while let Some(frame) = task.try_next() {
            left.push(frame);
        }
        assert_eq!(left.len(), 202, "the other account's, the pings, one list");
        assert_eq!(left[0].bytes(), other.bytes());
        assert_eq!(left[201].bytes(), newest.bytes());
        assert_eq!(hub.0.lock().bytes, 0);
    }

    #[test]
    fn a_changes_number_replaces_an_older_one() {
        let changed = |last| {
            Encoded::new(&Frame::Changed(Changed {
                account: RemoteAccountId("1".into()),
                last: ChangeSeq(last),
            }))
            .unwrap()
        };
        assert_eq!(changed(1).list, changed(2).list);
        assert_eq!(ping(1).list, None);
    }
}
