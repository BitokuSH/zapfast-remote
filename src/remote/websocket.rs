//! The remote connection's [`Transport`] over a WebSocket (ADR-004): one
//! binary WebSocket message per encoded [`Message`], at most [`MAX_MESSAGE`]
//! bytes, inside TLS.
//!
//! Heartbeats: each side must hear a message at least every
//! [`IDLE_TIMEOUT`], or [`Transport::receive`] fails with
//! [`TransportError::Idle`] and the caller closes. A client with nothing else
//! to say sends a [`Ping`](super::wire::Ping) every [`HEARTBEAT`], which the
//! server answers with a `Pong`, so both sides hear from each other. The 30
//! seconds are ADR-006's: a desktop that has gone quiet that long no longer
//! holds its accounts online. WebSocket-level pings and pongs do not count;
//! they are answered by the library and never reach the caller.
//!
//! A send that the other end does not take within the same timeout fails
//! with [`TransportError::Idle`] too. A peer that froze or lost its network
//! stops reading, and once its socket's buffers are full a send would
//! otherwise wait until the operating system gives up on the connection,
//! many minutes later, with the receive and its timeout never polled
//! meanwhile.

use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::time::Instant;

use super::codec::{self, CodecError, MAX_BLOB_MESSAGE, MAX_FRAME, Message};
use super::transport::{Transport, TransportError};

/// How long a connection may stay silent before it is closed.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a client with nothing else to send sends a `Ping`.
pub const HEARTBEAT: Duration = Duration::from_secs(10);

/// The largest WebSocket message either side accepts: the codec's largest
/// message on any channel. A longer one closes the connection before it is
/// read into memory.
pub const MAX_MESSAGE: usize = if MAX_FRAME > MAX_BLOB_MESSAGE {
    MAX_FRAME
} else {
    MAX_BLOB_MESSAGE
};

/// How long closing waits for the other end to acknowledge.
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// The WebSocket limits both sides use.
pub fn limits() -> tokio_websockets::Limits {
    tokio_websockets::Limits::default().max_payload_len(Some(MAX_MESSAGE))
}

/// How many WebSocket-level pings and pongs a connection may carry in all.
/// ZapFast sends none; the library answers each ping from a queue without a
/// bound, which an end that never reads would let grow.
const MAX_CONTROL_FRAMES: usize = 64;

/// One end of a remote connection over a WebSocket on `S`.
pub struct WebSocket<S> {
    stream: tokio_websockets::WebSocketStream<S>,
    idle: Option<Duration>,
    deadline: Option<Instant>,
    peer: Option<std::net::SocketAddr>,
    control_frames: usize,
}

impl<S> std::fmt::Debug for WebSocket<S> {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("WebSocket")
            .field("idle", &self.idle)
            .finish_non_exhaustive()
    }
}

impl<S> WebSocket<S>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    /// Wraps an open WebSocket. `idle` is how long a receive waits for the
    /// next message before failing with [`TransportError::Idle`]; `None`
    /// waits forever.
    pub fn new(stream: tokio_websockets::WebSocketStream<S>, idle: Option<Duration>) -> Self {
        Self {
            stream,
            idle,
            deadline: idle.map(|idle| Instant::now() + idle),
            peer: None,
            control_frames: 0,
        }
    }

    /// Takes messages of any size either side may send from here on, once the
    /// other end proved who it is, and hands out the stream under the
    /// WebSocket, whose own limit goes as well.
    #[cfg(feature = "server")]
    pub fn widen(&mut self) -> &mut S {
        *self.stream.limits_mut() = limits();
        self.stream.get_mut()
    }

    /// Remembers the address the other end was reached at.
    #[cfg(any(feature = "remote", test))]
    pub fn reached_at(mut self, peer: Option<std::net::SocketAddr>) -> Self {
        self.peer = peer;
        self
    }

    /// Sends bytes that skipped the codec, to test what a receiver does with
    /// them.
    #[cfg(all(test, feature = "server"))]
    pub(crate) async fn send_raw(&mut self, bytes: Vec<u8>) -> Result<(), TransportError> {
        self.stream
            .send(tokio_websockets::Message::binary(bytes))
            .await
            .map_err(|_| TransportError::Closed)
    }
}

impl<S> Transport for WebSocket<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    async fn send(&mut self, message: Message) -> Result<(), TransportError> {
        let bytes = codec::encode(&message)?;
        let sending = self.stream.send(tokio_websockets::Message::binary(bytes));
        let sent = match self.idle {
            Some(idle) => tokio::time::timeout(idle, sending)
                .await
                .map_err(|_| TransportError::Idle)?,
            None => sending.await,
        };
        sent.map_err(|_| TransportError::Closed)
    }

    async fn receive(&mut self) -> Result<Message, TransportError> {
        loop {
            let next = match self.deadline {
                Some(deadline) => tokio::time::timeout_at(deadline, self.stream.next())
                    .await
                    .map_err(|_| TransportError::Idle)?,
                None => self.stream.next().await,
            };
            let message = match next {
                None => return Err(TransportError::Closed),
                Some(Err(tokio_websockets::Error::PayloadTooLong { len, max_len })) => {
                    return Err(TransportError::Codec(CodecError::TooLarge {
                        len,
                        max: max_len,
                    }));
                }
                Some(Err(_)) => return Err(TransportError::Closed),
                Some(Ok(message)) => message,
            };
            if message.is_binary() {
                self.deadline = self.idle.map(|idle| Instant::now() + idle);
                return Ok(codec::decode(message.as_payload())?);
            }
            if message.is_text() {
                return Err(TransportError::Codec(CodecError::Malformed));
            }
            if message.is_close() {
                return Err(TransportError::Closed);
            }
            // A WebSocket ping or pong, which the library has answered.
            self.control_frames += 1;
            if self.control_frames > MAX_CONTROL_FRAMES {
                return Err(TransportError::Codec(CodecError::Malformed));
            }
        }
    }

    fn peer(&self) -> Option<std::net::SocketAddr> {
        self.peer
    }

    async fn close(&mut self) {
        let _ = tokio::time::timeout(CLOSE_GRACE, self.stream.close()).await;
    }
}

#[cfg(all(test, feature = "server"))]
mod tests {
    use super::*;
    use crate::remote::codec::Channel;
    use crate::remote::wire::{Frame, Ping};

    type Duplex = WebSocket<tokio::io::DuplexStream>;

    /// A client and a server end over memory, without TLS.
    fn pair(idle: Option<Duration>) -> (Duplex, Duplex) {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let client = tokio_websockets::ClientBuilder::new()
            .limits(limits())
            .take_over(client);
        let server = tokio_websockets::ServerBuilder::new()
            .limits(limits())
            .serve(server);
        (WebSocket::new(client, idle), WebSocket::new(server, idle))
    }

    fn ping(seq: u64) -> Message {
        let frame = Frame::Ping(Ping { seq });
        Message::Frame {
            channel: Channel::of(&frame),
            frame,
        }
    }

    #[tokio::test]
    async fn messages_cross_both_ways() {
        let (mut client, mut server) = pair(None);
        client.send(ping(1)).await.unwrap();
        assert!(matches!(
            server.receive().await,
            Ok(Message::Frame {
                frame: Frame::Ping(Ping { seq: 1 }),
                ..
            })
        ));
        server.send(ping(2)).await.unwrap();
        assert!(matches!(
            client.receive().await,
            Ok(Message::Frame {
                frame: Frame::Ping(Ping { seq: 2 }),
                ..
            })
        ));
        let closing = tokio::spawn(async move { client.close().await });
        assert_eq!(server.receive().await.unwrap_err(), TransportError::Closed);
        closing.await.unwrap();
    }

    #[tokio::test]
    async fn a_message_over_the_limit_is_refused_unread() {
        let (mut client, mut server) = pair(None);
        let sending = tokio::spawn(async move {
            let _ = client.send_raw(vec![0; MAX_MESSAGE + 1]).await;
            client
        });
        assert_eq!(
            server.receive().await.unwrap_err(),
            TransportError::Codec(CodecError::TooLarge {
                len: MAX_MESSAGE + 1,
                max: MAX_MESSAGE
            })
        );
        drop(server);
        let _ = sending.await;
    }

    #[tokio::test]
    async fn a_flood_of_websocket_pings_ends_the_connection() {
        let (mut client, mut server) = pair(None);
        let flood = tokio::spawn(async move {
            for _ in 0..2 * MAX_CONTROL_FRAMES {
                let ping = tokio_websockets::Message::ping("fixture");
                if client.stream.send(ping).await.is_err() {
                    break;
                }
            }
            client
        });
        assert_eq!(
            server.receive().await.unwrap_err(),
            TransportError::Codec(CodecError::Malformed)
        );
        drop(server);
        let _ = flood.await;
    }

    #[tokio::test]
    async fn silence_past_the_idle_timeout_fails_the_receive() {
        let idle = Duration::from_millis(50);
        let (mut client, mut server) = pair(Some(idle));
        client.send(ping(1)).await.unwrap();
        assert!(server.receive().await.is_ok());
        let started = Instant::now();
        assert_eq!(server.receive().await.unwrap_err(), TransportError::Idle);
        assert!(started.elapsed() >= idle);
    }

    #[tokio::test]
    async fn a_send_the_other_end_does_not_take_fails_after_the_idle_timeout() {
        use crate::remote::codec::{BLOB_CHUNK, chunks};

        let idle = Duration::from_millis(50);
        // The other end never reads, and a chunk is larger than the
        // memory pipe's buffer.
        let (_client, mut server) = pair(Some(idle));
        let data = vec![7; 4 * BLOB_CHUNK];
        let started = Instant::now();
        let mut failed = None;
        for chunk in chunks(1, &data) {
            if let Err(error) = server.send(Message::Blob(chunk)).await {
                failed = Some(error);
                break;
            }
        }
        assert_eq!(failed, Some(TransportError::Idle));
        assert!(started.elapsed() >= idle);
    }

    #[test]
    fn the_limit_is_the_largest_codec_message() {
        assert_eq!(MAX_MESSAGE, MAX_FRAME.max(MAX_BLOB_MESSAGE));
    }
}
