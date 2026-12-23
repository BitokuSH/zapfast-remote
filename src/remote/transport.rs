//! One connection between a remote client and the server, as a stream of
//! [`Message`]s each way (Phase 1 step 1.5).
//!
//! A [`Transport`] carries the unit the [`codec`] produces: one encoded
//! message, a channel tag and its body, per send. Every
//! implementation encodes on send and decodes on receive with that codec, so
//! whatever crosses a transport has passed the codec's limits and checks.
//!
//! [`loopback`] connects two ends in memory through bounded channels, for
//! tests and for linking the two halves inside one process.
//! [`websocket`](super::websocket) is the network's, over TLS (ADR-004), one
//! binary WebSocket message per encoded message.

use std::fmt;
use std::future::Future;

use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use super::codec::{self, CodecError, Message};

/// How many encoded messages a loopback end holds before [`Transport::send`]
/// waits for the other end to receive. At the largest message of each
/// channel this is 32 MiB in flight at most.
pub const LOOPBACK_CAPACITY: usize = 32;

/// Why a send or receive did not happen. Carries no payload, so it is safe
/// to log.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TransportError {
    /// This end was closed, or the other end closed or went away. A receive
    /// returns it once every message already sent has been received.
    Closed,
    /// The other end's queue is full ([`Loopback::try_send`] only). The
    /// message was not sent.
    Full,
    /// The message did not encode, or what arrived did not decode.
    Codec(CodecError),
    /// Nothing arrived for longer than the connection allows; the other end
    /// counts as gone ([`websocket`](super::websocket) only).
    Idle,
}

impl fmt::Display for TransportError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Closed => formatter.write_str("connection closed"),
            Self::Full => formatter.write_str("connection queue full"),
            Self::Codec(error) => write!(formatter, "codec: {error}"),
            Self::Idle => formatter.write_str("connection silent too long"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<CodecError> for TransportError {
    fn from(error: CodecError) -> Self {
        Self::Codec(error)
    }
}

/// One end of a connection.
///
/// Messages arrive in the order they were sent. A transport never drops a
/// message on its own: a send that cannot be queued waits, and one that can
/// never be delivered fails with [`TransportError::Closed`].
pub trait Transport {
    /// Encodes and sends one message. Waits while the other end's queue is
    /// full; fails once either end is closed.
    fn send(&mut self, message: Message)
    -> impl Future<Output = Result<(), TransportError>> + Send;

    /// Sends one message that is encoded already, as the hub's are.
    fn send_encoded(
        &mut self,
        message: Vec<u8>,
    ) -> impl Future<Output = Result<(), TransportError>> + Send;

    /// Receives and decodes the next message. Fails with
    /// [`TransportError::Closed`] once the other end has closed and
    /// everything it sent has been received. A message that does not decode
    /// fails with [`TransportError::Codec`]; the caller then closes.
    fn receive(&mut self) -> impl Future<Output = Result<Message, TransportError>> + Send;

    /// When anything last came from the other end, part of a message
    /// included; `None` where only whole messages are seen.
    fn heard(&self) -> Option<std::time::Instant> {
        None
    }

    /// What the network said when the connection failed, for the log.
    fn fault(&self) -> Option<std::io::ErrorKind> {
        None
    }

    /// The address of the other end, which a call's QUIC goes to as well
    /// (ADR-010); `None` where there is no network between.
    fn peer(&self) -> Option<std::net::SocketAddr> {
        None
    }

    /// Closes this end: later sends from either end fail, and the other end
    /// receives what was already queued, then [`TransportError::Closed`].
    fn close(&mut self) -> impl Future<Output = ()> + Send;
}

/// One end of an in-memory connection made by [`loopback`].
pub struct Loopback {
    outgoing: Option<mpsc::Sender<Vec<u8>>>,
    incoming: mpsc::Receiver<Vec<u8>>,
}

/// Two connected ends, each holding [`LOOPBACK_CAPACITY`] messages from the
/// other.
pub fn loopback() -> (Loopback, Loopback) {
    loopback_with_capacity(LOOPBACK_CAPACITY)
}

/// [`loopback`] with another capacity per direction, at least one.
pub fn loopback_with_capacity(capacity: usize) -> (Loopback, Loopback) {
    let (to_b, from_a) = mpsc::channel(capacity.max(1));
    let (to_a, from_b) = mpsc::channel(capacity.max(1));
    (
        Loopback {
            outgoing: Some(to_b),
            incoming: from_b,
        },
        Loopback {
            outgoing: Some(to_a),
            incoming: from_a,
        },
    )
}

impl Loopback {
    /// Sends without waiting: fails with [`TransportError::Full`] when the
    /// other end's queue is full, as a hub does to a client too slow to keep
    /// up (ADR-014). A failed message was not sent.
    pub fn try_send(&mut self, message: &Message) -> Result<(), TransportError> {
        let bytes = codec::encode(message)?;
        let outgoing = self.outgoing.as_ref().ok_or(TransportError::Closed)?;
        outgoing.try_send(bytes).map_err(|error| match error {
            TrySendError::Full(_) => TransportError::Full,
            TrySendError::Closed(_) => TransportError::Closed,
        })
    }
}

#[cfg(test)]
impl Loopback {
    /// Queues bytes that skipped the codec, to test what a receiver does
    /// with them.
    pub(super) async fn send_raw(&mut self, bytes: Vec<u8>) -> Result<(), TransportError> {
        let outgoing = self.outgoing.as_ref().ok_or(TransportError::Closed)?;
        outgoing
            .send(bytes)
            .await
            .map_err(|_| TransportError::Closed)
    }
}

impl Transport for Loopback {
    async fn send(&mut self, message: Message) -> Result<(), TransportError> {
        self.send_encoded(codec::encode(&message)?).await
    }

    async fn send_encoded(&mut self, message: Vec<u8>) -> Result<(), TransportError> {
        let outgoing = self.outgoing.as_ref().ok_or(TransportError::Closed)?;
        outgoing
            .send(message)
            .await
            .map_err(|_| TransportError::Closed)
    }

    async fn receive(&mut self) -> Result<Message, TransportError> {
        let bytes = self.incoming.recv().await.ok_or(TransportError::Closed)?;
        // Either end may be a desktop's.
        Ok(codec::decode_within(&bytes, codec::MAX_SERVER_FRAME)?)
    }

    async fn close(&mut self) {
        self.outgoing = None;
        self.incoming.close();
    }
}
