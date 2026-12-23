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
//!
//! A slow way is not a silent one: a chat list of megabytes may take longer
//! than the timeout to cross it. So a send counts from when the other end
//! last took any of it, and a desktop counts a server heard while a part of
//! a message arrives ([`Watched`]). A server does not do the same: what a
//! desktop sends is small, and one that says nothing whole is gone.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::Instant;

use super::codec::{self, CodecError, MAX_BLOB_MESSAGE, MAX_FRAME, MAX_SERVER_FRAME, Message};
use super::transport::{Transport, TransportError};

/// How long a connection may stay silent before it is closed.
pub const IDLE_TIMEOUT: Duration = Duration::from_secs(30);

/// How often a client with nothing else to send sends a `Ping`.
pub const HEARTBEAT: Duration = Duration::from_secs(10);

/// The largest WebSocket message a server accepts: the codec's largest
/// message on any channel. A longer one closes the connection before it is
/// read into memory. A desktop accepts up to [`MAX_SERVER_FRAME`].
pub const MAX_MESSAGE: usize = if MAX_FRAME > MAX_BLOB_MESSAGE {
    MAX_FRAME
} else {
    MAX_BLOB_MESSAGE
};

/// How long closing waits for the other end to acknowledge.
const CLOSE_GRACE: Duration = Duration::from_secs(2);

/// The WebSocket limits of a server.
pub fn limits() -> tokio_websockets::Limits {
    tokio_websockets::Limits::default().max_payload_len(Some(MAX_MESSAGE))
}

/// The WebSocket limits of a desktop.
pub fn desktop_limits() -> tokio_websockets::Limits {
    tokio_websockets::Limits::default().max_payload_len(Some(MAX_SERVER_FRAME))
}

/// When bytes last went each way.
#[derive(Clone, Debug)]
pub struct Activity(Arc<Marks>);

#[derive(Debug)]
struct Marks {
    began: Instant,
    /// Milliseconds since then.
    read: AtomicU64,
    written: AtomicU64,
}

impl Activity {
    fn mark(&self, which: impl Fn(&Marks) -> &AtomicU64) {
        let now = self.0.began.elapsed().as_millis() as u64;
        which(&self.0).store(now, Ordering::Relaxed);
    }

    fn read(&self) -> Instant {
        self.0.began + Duration::from_millis(self.0.read.load(Ordering::Relaxed))
    }

    fn written(&self) -> Instant {
        self.0.began + Duration::from_millis(self.0.written.load(Ordering::Relaxed))
    }
}

/// A stream that notes when bytes last went through it.
#[derive(Debug)]
pub struct Watched<S> {
    inner: S,
    activity: Activity,
}

impl<S> Watched<S> {
    pub fn new(inner: S) -> (Self, Activity) {
        let activity = Activity(Arc::new(Marks {
            began: Instant::now(),
            read: AtomicU64::new(0),
            written: AtomicU64::new(0),
        }));
        let watched = Self {
            inner,
            activity: activity.clone(),
        };
        (watched, activity)
    }

    fn wrote(&self, written: &Poll<std::io::Result<usize>>) {
        if matches!(written, Poll::Ready(Ok(count)) if *count > 0) {
            self.activity.mark(|marks| &marks.written);
        }
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buffer.filled().len();
        let read = Pin::new(&mut self.inner).poll_read(context, buffer);
        if buffer.filled().len() > before {
            self.activity.mark(|marks| &marks.read);
        }
        read
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        bytes: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        let written = Pin::new(&mut self.inner).poll_write(context, bytes);
        self.wrote(&written);
        written
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        slices: &[std::io::IoSlice<'_>],
    ) -> Poll<std::io::Result<usize>> {
        let written = Pin::new(&mut self.inner).poll_write_vectored(context, slices);
        self.wrote(&written);
        written
    }

    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_flush(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_flush(context)
    }

    fn poll_shutdown(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
    ) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.inner).poll_shutdown(context)
    }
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
    /// When the stream was last written to, for a send that takes long.
    activity: Option<Activity>,
    /// This end is a desktop's: it takes a server's long frames, and hears
    /// the server while one arrives.
    desktop: bool,
    fault: Option<std::io::ErrorKind>,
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
            activity: None,
            desktop: false,
            fault: None,
        }
    }

    /// Counts a send from when any of it was last taken, as `activity` of
    /// the stream says.
    pub fn watching(mut self, activity: Activity) -> Self {
        self.activity = Some(activity);
        self
    }

    /// Makes this end a desktop's.
    #[cfg(any(feature = "remote", test))]
    pub fn of_desktop(mut self) -> Self {
        self.desktop = true;
        self
    }

    /// When a part of a message last arrived, for a desktop.
    fn part_heard(&self) -> Option<Instant> {
        self.activity
            .as_ref()
            .filter(|_| self.desktop)
            .map(Activity::read)
    }

    /// Takes messages of any size a desktop may send from here on, once the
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

fn fault_of(error: &tokio_websockets::Error) -> Option<std::io::ErrorKind> {
    match error {
        tokio_websockets::Error::Io(error) => Some(error.kind()),
        _ => None,
    }
}

impl<S> Transport for WebSocket<S>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    async fn send(&mut self, message: Message) -> Result<(), TransportError> {
        self.send_encoded(codec::encode(&message)?).await
    }

    async fn send_encoded(&mut self, message: Vec<u8>) -> Result<(), TransportError> {
        let sending = self.stream.send(tokio_websockets::Message::binary(message));
        let mut sending = Box::pin(sending);
        let mut taken = Instant::now();
        let sent = loop {
            let Some(idle) = self.idle else {
                break sending.as_mut().await;
            };
            if let Ok(sent) = tokio::time::timeout_at(taken + idle, &mut sending).await {
                break sent;
            }
            match self.activity.as_ref().map(Activity::written) {
                Some(written) if written > taken => taken = written,
                _ => return Err(TransportError::Idle),
            }
        };
        drop(sending);
        sent.map_err(|error| {
            self.fault = fault_of(&error);
            TransportError::Closed
        })
    }

    async fn receive(&mut self) -> Result<Message, TransportError> {
        loop {
            let next = match self.deadline {
                Some(deadline) => {
                    match tokio::time::timeout_at(deadline, self.stream.next()).await {
                        Ok(next) => next,
                        Err(_) => {
                            let part = self.part_heard().zip(self.idle);
                            match part.map(|(heard, idle)| heard + idle) {
                                Some(later) if later > deadline => {
                                    self.deadline = Some(later);
                                    continue;
                                }
                                _ => return Err(TransportError::Idle),
                            }
                        }
                    }
                }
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
                Some(Err(error)) => {
                    self.fault = fault_of(&error);
                    return Err(TransportError::Closed);
                }
                Some(Ok(message)) => message,
            };
            if message.is_binary() {
                self.deadline = self.idle.map(|idle| Instant::now() + idle);
                let max_frame = if self.desktop {
                    MAX_SERVER_FRAME
                } else {
                    MAX_FRAME
                };
                return Ok(codec::decode_within(message.as_payload(), max_frame)?);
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

    fn fault(&self) -> Option<std::io::ErrorKind> {
        self.fault
    }

    fn heard(&self) -> Option<std::time::Instant> {
        self.part_heard().map(Instant::into_std)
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

    /// A slow way that keeps taking bytes is neither end's silence.
    #[tokio::test]
    async fn a_long_frame_on_a_slow_way_outlasts_the_idle_timeout() {
        let idle = Duration::from_millis(150);
        let (near, mut way_in) = tokio::io::duplex(1024);
        let (mut way_out, far) = tokio::io::duplex(1024);
        // About 200 KB a second, one way; the other way nothing goes.
        let slow = tokio::spawn(async move {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let mut part = [0; 1024];
            while let Ok(count @ 1..) = way_in.read(&mut part).await {
                tokio::time::sleep(Duration::from_millis(5)).await;
                if way_out.write_all(&part[..count]).await.is_err() {
                    break;
                }
            }
            std::future::pending::<()>().await;
        });
        let (near, written) = Watched::new(near);
        let server = tokio_websockets::ServerBuilder::new().serve(near);
        let mut server = WebSocket::new(server, Some(idle)).watching(written);
        let (far, read) = Watched::new(far);
        let desktop = tokio_websockets::ClientBuilder::new()
            .limits(desktop_limits())
            .take_over(far);
        let mut desktop = WebSocket::new(desktop, Some(idle))
            .watching(read)
            .of_desktop();

        let long = Frame::Error(crate::remote::wire::FrameError::Unexpected);
        let mut long = codec::encode_frame(&long).unwrap();
        // Not a frame that decodes; how it travels is what counts here.
        long.resize(150 * 1024, 0);
        let started = Instant::now();
        let (sent, received) = tokio::join!(server.send_encoded(long), desktop.receive());
        assert_eq!(sent, Ok(()));
        assert!(matches!(
            received,
            Err(TransportError::Codec(CodecError::Trailing))
        ));
        assert!(started.elapsed() > 3 * idle, "it was slow");
        assert!(desktop.heard().is_some() && server.heard().is_none());
        // Then nothing comes, and that is silence.
        assert_eq!(desktop.receive().await.unwrap_err(), TransportError::Idle);
        slow.abort();
    }

    #[tokio::test]
    async fn only_a_desktop_takes_a_long_frame() {
        let (client, server) = tokio::io::duplex(64 * 1024);
        let client = tokio_websockets::ClientBuilder::new()
            .limits(desktop_limits())
            .take_over(client);
        let server = tokio_websockets::ServerBuilder::new()
            .limits(limits())
            .serve(server);
        let mut client = WebSocket::new(client, None).of_desktop();
        let mut server = WebSocket::new(server, None);
        let frame = Frame::Hello(crate::remote::wire::Hello::new(
            "x".repeat(2 * MAX_FRAME),
            crate::remote::wire::DeviceAuth::Pairing {
                code: crate::remote::wire::Secret::new("fixture"),
            },
            crate::i18n::Locale::default(),
            None,
        ));
        assert!(codec::encode_frame(&frame).is_err(), "a desktop sends none");
        let long = codec::encode_from_server(&frame).unwrap();
        let (sent, received) = tokio::join!(server.send_encoded(long.clone()), client.receive());
        assert_eq!(sent, Ok(()));
        assert!(received.is_ok());
        let sending = client.send_encoded(long);
        let (_, received) = tokio::join!(
            tokio::time::timeout(Duration::from_millis(200), sending),
            server.receive()
        );
        assert!(matches!(
            received,
            Err(TransportError::Codec(CodecError::TooLarge { .. }))
        ));
    }

    #[test]
    fn the_limit_is_the_largest_codec_message() {
        assert_eq!(MAX_MESSAGE, MAX_FRAME.max(MAX_BLOB_MESSAGE));
    }
}
