//! QUIC for a call's media (ADR-010): one connection per call, on the
//! server's port over UDP, with the server's own certificate and the same
//! pin as the desktop's other connection (ADR-004).
//!
//! The desktop opens one stream and sends [`Ticket`]: its device's id and
//! the call's token, which the server gave it over the connection where the
//! device already proved itself. The server answers one byte, and the stream
//! stays open for what the two ends tell each other
//! ([`control`](super::control)). Sound goes as datagrams, one packet each,
//! and a lost one is never sent again. Each encoded picture has a stream of
//! its own, so one that needs a lost packet again holds up nothing but
//! itself; one that is not through in time is reset.
//!
//! The settings are the spike's: the congestion controller is BBR, since
//! Cubic takes a radio's random loss for congestion and starves the call,
//! and the queue of datagrams waiting to go is short, so sound waits for the
//! next packet and not behind a second of older ones. Datagrams go before
//! any stream, and messages before pictures.
//!
//! What the other side may make this one hold is bounded: [`UNITS`] streams
//! of at most one picture each, and one message at a time.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Connection, Endpoint, IdleTimeout, TransportConfig, VarInt};
use tokio::sync::mpsc;

use super::control::MAX_CONTROL;
use super::packet::Packet;
use super::video::MAX_ENCODED;
use crate::remote::tls::{self, Fingerprint};
use crate::remote::wire::{DeviceId, Secret};

/// What the two ends call this protocol in the handshake.
const ALPN: &[u8] = b"zapfast-media";
/// The first byte of the ticket.
const TICKET_VERSION: u8 = 1;
/// The server's answer to a ticket it takes.
const TAKEN: u8 = 1;
/// The most bytes a ticket has.
pub const MAX_TICKET: usize = 512;
/// How long a connection may be silent. Both sides speak several times a
/// second, and a call gives up on its own first.
const IDLE: Duration = Duration::from_secs(10);
/// The round trip assumed before one is measured, which decides how soon a
/// lost handshake packet is sent again.
const FIRST_RTT: Duration = Duration::from_millis(100);
/// Bytes of datagrams waiting to go, about ten packets of sound.
const SEND_BUFFER: usize = 1024;
/// Bytes of datagrams waiting to be read.
const RECEIVE_BUFFER: usize = 16 * 1024;
/// Pictures under way at most, each way: more than a second of a call's.
/// Past it the sender lets pictures go before it opens a stream.
pub const UNITS: u32 = 32;
/// Bytes of all streams under way at most, each way.
const STREAMS_WINDOW: u32 = 2 * MAX_ENCODED as u32;
/// Messages waiting to go, and what arrived waiting for the call's task.
const MESSAGES: usize = 64;
const ARRIVALS: usize = 32;
/// The stream of messages goes before the pictures'.
const FIRST: i32 = 1;

/// The close codes. None carries a reason. Zero is what a connection
/// dropped without a word sends, such as one given up while it was dialed,
/// and says nothing about the call.
pub const OVER: VarInt = VarInt::from_u32(3);
pub const REFUSED: VarInt = VarInt::from_u32(1);
/// The call goes on over the desktop's connection.
pub const MOVED: VarInt = VarInt::from_u32(2);
/// A picture's stream given up, by whoever has no more use for it.
const STALE: VarInt = VarInt::from_u32(4);

fn transport(streams: u32) -> Arc<TransportConfig> {
    let mut transport = TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(VarInt::from_u32(streams))
        .max_concurrent_uni_streams(VarInt::from_u32(UNITS))
        .stream_receive_window(VarInt::from_u32(MAX_ENCODED as u32))
        .receive_window(VarInt::from_u32(STREAMS_WINDOW))
        .send_window(u64::from(STREAMS_WINDOW))
        .max_idle_timeout(IdleTimeout::try_from(IDLE).ok())
        .initial_rtt(FIRST_RTT)
        .datagram_send_buffer_size(SEND_BUFFER)
        .datagram_receive_buffer_size(Some(RECEIVE_BUFFER))
        .congestion_controller_factory(Arc::new(quinn::congestion::BbrConfig::default()));
    Arc::new(transport)
}

/// The server's setup, from its TLS for the other connection. `pending` is
/// how many handshakes may wait at once; the rest are refused.
pub fn server_config(
    tls: &rustls::ServerConfig,
    pending: usize,
) -> Result<quinn::ServerConfig, rustls::Error> {
    let mut tls = tls.clone();
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = QuicServerConfig::try_from(tls)
        .map_err(|_| rustls::Error::General("no QUIC cipher suite".into()))?;
    let mut config = quinn::ServerConfig::with_crypto(Arc::new(crypto));
    config
        .transport_config(transport(1))
        .max_incoming(pending)
        .incoming_buffer_size(16 * 1024)
        .incoming_buffer_size_total(256 * 1024);
    Ok(config)
}

fn client_config(pinned: Fingerprint) -> Option<quinn::ClientConfig> {
    let mut tls = tls::client_config(pinned).ok()?;
    tls.alpn_protocols = vec![ALPN.to_vec()];
    let crypto = QuicClientConfig::try_from(tls).ok()?;
    let mut config = quinn::ClientConfig::new(Arc::new(crypto));
    config.transport_config(transport(0));
    Some(config)
}

/// Who a desktop says it is, and the token of the call whose sound it
/// brings.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Ticket {
    pub device: DeviceId,
    pub token: Secret,
}

impl Ticket {
    fn encode(&self) -> Option<Vec<u8>> {
        let device = self.device.0.as_bytes();
        let mut out = vec![TICKET_VERSION, u8::try_from(device.len()).ok()?];
        out.extend_from_slice(device);
        out.extend_from_slice(self.token.expose().as_bytes());
        (out.len() <= MAX_TICKET).then(|| framed(&out))
    }

    /// Its bytes without the length before them.
    #[cfg(test)]
    pub(crate) fn encoded_for_test(&self) -> Vec<u8> {
        self.encode().expect("a ticket fits")[2..].to_vec()
    }

    pub(crate) fn decode(bytes: &[u8]) -> Option<Self> {
        let (&[version, length], rest) = bytes.split_first_chunk::<2>()?;
        if version != TICKET_VERSION {
            return None;
        }
        let (device, token) = rest.split_at_checked(usize::from(length))?;
        Some(Self {
            device: DeviceId(std::str::from_utf8(device).ok()?.to_owned()),
            token: Secret::new(std::str::from_utf8(token).ok()?),
        })
    }
}

/// `bytes` after their length, as the messages' stream carries them.
fn framed(bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(2 + bytes.len());
    out.extend_from_slice(&(bytes.len() as u16).to_be_bytes());
    out.extend_from_slice(bytes);
    out
}

/// The next message on `stream`, of at most `most` bytes. Not to be dropped
/// half way.
async fn message(stream: &mut quinn::RecvStream, most: usize) -> Option<Vec<u8>> {
    let mut length = [0; 2];
    stream.read_exact(&mut length).await.ok()?;
    let length = usize::from(u16::from_be_bytes(length));
    if length > most {
        return None;
    }
    let mut bytes = vec![0; length];
    stream.read_exact(&mut bytes).await.ok()?;
    Some(bytes)
}

/// The desktop's side: connects to the server at `server`, trusting only
/// the certificate pinned, and hands over `ticket`. `None` if anything
/// fails; the caller gives it [`QUIC_PATIENCE`](super::QUIC_PATIENCE).
pub async fn dial(server: SocketAddr, pinned: Fingerprint, ticket: &Ticket) -> Option<Link> {
    let any: SocketAddr = if server.is_ipv4() {
        (std::net::Ipv4Addr::UNSPECIFIED, 0).into()
    } else {
        (std::net::Ipv6Addr::UNSPECIFIED, 0).into()
    };
    let endpoint = Endpoint::client(any).ok()?;
    let connection = endpoint
        .connect_with(client_config(pinned)?, server, tls::SERVER_NAME)
        .ok()?
        .await
        .ok()?;
    let (mut send, mut answer) = connection.open_bi().await.ok()?;
    send.write_all(&ticket.encode()?).await.ok()?;
    let mut taken = [0];
    answer.read_exact(&mut taken).await.ok()?;
    (taken[0] == TAKEN).then(|| Link::new(connection, send, answer))
}

/// A connection whose ticket is not answered yet.
pub struct Asking {
    connection: Connection,
    send: quinn::SendStream,
    receive: quinn::RecvStream,
}

/// The server's side: the ticket a new connection brings, and what answers
/// it. `None` for anything else.
pub async fn ticket(connection: &Connection) -> Option<(Ticket, Asking)> {
    let (send, mut receive) = connection.accept_bi().await.ok()?;
    let bytes = message(&mut receive, MAX_TICKET).await?;
    let asking = Asking {
        connection: connection.clone(),
        send,
        receive,
    };
    Some((Ticket::decode(&bytes)?, asking))
}

impl Asking {
    /// Tells the desktop its ticket is taken.
    pub async fn take(mut self) -> Option<Link> {
        self.send.write_all(&[TAKEN]).await.ok()?;
        Some(Link::new(self.connection, self.send, self.receive))
    }
}

/// What arrived beside the datagrams.
#[derive(Debug, PartialEq, Eq)]
pub enum Arrived {
    Packet(Packet),
    /// A picture, encoded, and an encoded message.
    Unit(Vec<u8>),
    Message(Vec<u8>),
    /// A picture larger than any may be.
    Oversized,
}

/// A call's connection. Its tasks stop with it.
pub struct Link {
    connection: Connection,
    messages: mpsc::Sender<Vec<u8>>,
    arrived: mpsc::Receiver<Arrived>,
    tasks: Vec<tokio::task::AbortHandle>,
}

impl Drop for Link {
    fn drop(&mut self) {
        for task in &self.tasks {
            task.abort();
        }
    }
}

impl Link {
    fn new(
        connection: Connection,
        mut send: quinn::SendStream,
        mut receive: quinn::RecvStream,
    ) -> Self {
        let (messages, mut sending) = mpsc::channel::<Vec<u8>>(MESSAGES);
        let (arrivals, arrived) = mpsc::channel(ARRIVALS);
        let _ = send.set_priority(FIRST);
        let writes = tokio::spawn(async move {
            while let Some(message) = sending.recv().await {
                if send.write_all(&framed(&message)).await.is_err() {
                    return;
                }
            }
        });
        let told = arrivals.clone();
        let reads = tokio::spawn(async move {
            while let Some(bytes) = message(&mut receive, MAX_CONTROL).await {
                if told.send(Arrived::Message(bytes)).await.is_err() {
                    return;
                }
            }
        });
        let from = connection.clone();
        let units = tokio::spawn(async move {
            // As many at once as the other side may have streams, and one
            // that ends takes its task along.
            let mut reading = tokio::task::JoinSet::new();
            while let Ok(mut stream) = from.accept_uni().await {
                while reading.try_join_next().is_some() {}
                let arrivals = arrivals.clone();
                reading.spawn(async move {
                    let arrived = match stream.read_to_end(MAX_ENCODED).await {
                        Ok(bytes) => Arrived::Unit(bytes),
                        Err(quinn::ReadToEndError::TooLong) => {
                            let _ = stream.stop(STALE);
                            Arrived::Oversized
                        }
                        // Given up by the sender, which says so by what
                        // follows, or the connection is gone.
                        Err(_) => return,
                    };
                    let _ = arrivals.send(arrived).await;
                });
            }
        });
        Self {
            connection,
            messages,
            arrived,
            tasks: vec![
                writes.abort_handle(),
                reads.abort_handle(),
                units.abort_handle(),
            ],
        }
    }

    /// Sends one datagram, letting the oldest waiting go if too many do.
    pub fn send(&self, packet: &Packet) {
        let _ = self.connection.send_datagram(packet.encode().into());
    }

    /// Sends a message, in order. `false` if too many wait.
    pub fn tell(&self, message: Vec<u8>) -> bool {
        self.messages.try_send(message).is_ok()
    }

    /// Sends one encoded picture on a stream of its own, within `life`.
    /// Whether all of it was taken by the other side.
    pub fn picture(&self, unit: Vec<u8>, life: Duration) -> impl Future<Output = bool> + use<> {
        let connection = self.connection.clone();
        async move {
            let Ok(Ok(mut stream)) = tokio::time::timeout(life, connection.open_uni()).await else {
                return false;
            };
            let sent = tokio::time::timeout(life, async {
                stream.write_all(&unit).await.ok()?;
                stream.finish().ok()?;
                stream.stopped().await.ok()
            })
            .await;
            match sent {
                Ok(Some(None)) => true,
                _ => {
                    let _ = stream.reset(STALE);
                    false
                }
            }
        }
    }

    /// What arrives next, past the datagrams this side does not know; `None`
    /// once the connection is gone. Dropping the future loses nothing.
    pub async fn receive(&mut self) -> Option<Arrived> {
        loop {
            let datagram = tokio::select! {
                biased;
                datagram = self.connection.read_datagram() => datagram,
                Some(arrived) = self.arrived.recv() => return Some(arrived),
            };
            match datagram {
                Ok(bytes) => {
                    if let Some(packet) = Packet::decode(&bytes) {
                        return Some(Arrived::Packet(packet));
                    }
                }
                // The other side is done, which is not the network's doing.
                Err(quinn::ConnectionError::ApplicationClosed(closed))
                    if closed.error_code == OVER =>
                {
                    return Some(Arrived::Packet(Packet::End));
                }
                Err(_) => return None,
            }
        }
    }

    pub fn round_trip(&self) -> Duration {
        self.connection.rtt()
    }

    /// Datagrams' bytes waiting to go, for the log.
    pub fn waiting(&self) -> usize {
        SEND_BUFFER.saturating_sub(self.connection.datagram_send_buffer_space())
    }

    /// Whether the other side closed it because the media goes over the
    /// connection now.
    pub fn was_moved(&self) -> bool {
        matches!(
            self.connection.close_reason(),
            Some(quinn::ConnectionError::ApplicationClosed(closed)) if closed.error_code == MOVED
        )
    }

    /// Closes it, saying why.
    pub fn close(&self, code: VarInt) {
        self.connection.close(code, &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_ticket_round_trips_and_shows_no_token() {
        let ticket = Ticket {
            device: DeviceId("desk-fixture".into()),
            token: Secret::new("token-fixture"),
        };
        let bytes = ticket.encode().unwrap();
        assert_eq!(bytes[..2], (bytes.len() as u16 - 2).to_be_bytes());
        let bytes = &bytes[2..];
        assert_eq!(Ticket::decode(bytes), Some(ticket.clone()));
        assert!(!format!("{ticket:?}").contains("token-fixture"));
        assert_eq!(Ticket::decode(&bytes[..10]), None, "cut short");
        assert_eq!(Ticket::decode(&[2, 0]), None, "another version");
        assert_eq!(Ticket::decode(&[]), None);
        let long = Ticket {
            device: DeviceId("d".repeat(300)),
            ..ticket
        };
        assert!(long.encode().is_none());
    }
}
