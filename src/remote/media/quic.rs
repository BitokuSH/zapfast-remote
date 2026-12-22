//! QUIC for a call's sound (ADR-010): one connection per call, on the
//! server's port over UDP, with the server's own certificate and the same
//! pin as the desktop's other connection (ADR-004).
//!
//! The desktop opens one stream and sends [`Ticket`]: its device's id and
//! the call's token, which the server gave it over the connection where the
//! device already proved itself. The server answers one byte, and from there
//! both sides send datagrams, one packet each. A lost datagram is never sent
//! again.
//!
//! The settings are the spike's: the congestion controller is BBR, since
//! Cubic takes a radio's random loss for congestion and starves the call,
//! and the queue of datagrams waiting to go is short, so sound waits for the
//! next packet and not behind a second of older ones.

use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use quinn::crypto::rustls::{QuicClientConfig, QuicServerConfig};
use quinn::{Connection, Endpoint, IdleTimeout, TransportConfig, VarInt};

use super::packet::Packet;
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

/// The close codes. None carries a reason. Zero is what a connection
/// dropped without a word sends, such as one given up while it was dialed,
/// and says nothing about the call.
pub const OVER: VarInt = VarInt::from_u32(3);
pub const REFUSED: VarInt = VarInt::from_u32(1);
/// The call goes on over the desktop's connection.
pub const MOVED: VarInt = VarInt::from_u32(2);

fn transport(streams: u32) -> Arc<TransportConfig> {
    let mut transport = TransportConfig::default();
    transport
        .max_concurrent_bidi_streams(VarInt::from_u32(streams))
        .max_concurrent_uni_streams(VarInt::from_u32(0))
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
        (out.len() <= MAX_TICKET).then_some(out)
    }

    fn decode(bytes: &[u8]) -> Option<Self> {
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

/// The desktop's side: connects to the server at `server`, trusting only
/// the certificate pinned, and hands over `ticket`. `None` if anything
/// fails; the caller gives it [`QUIC_PATIENCE`](super::QUIC_PATIENCE).
pub async fn dial(server: SocketAddr, pinned: Fingerprint, ticket: &Ticket) -> Option<Connection> {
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
    send.finish().ok()?;
    let mut taken = [0];
    answer.read_exact(&mut taken).await.ok()?;
    (taken[0] == TAKEN).then_some(connection)
}

/// The server's side: the ticket a new connection brings, and what answers
/// it. `None` for anything else.
pub async fn ticket(connection: &Connection) -> Option<(Ticket, quinn::SendStream)> {
    let (answer, mut receive) = connection.accept_bi().await.ok()?;
    let bytes = receive.read_to_end(MAX_TICKET).await.ok()?;
    Some((Ticket::decode(&bytes)?, answer))
}

/// Tells the desktop its ticket is taken.
pub async fn take(mut answer: quinn::SendStream) -> bool {
    answer.write_all(&[TAKEN]).await.is_ok() && answer.finish().is_ok()
}

/// Sends one packet, letting the oldest waiting go if too many do. Whether
/// the connection still stands.
pub fn send(connection: &Connection, packet: &Packet) -> bool {
    use quinn::SendDatagramError;
    match connection.send_datagram(packet.encode().into()) {
        Ok(()) | Err(SendDatagramError::TooLarge) => true,
        Err(_) => false,
    }
}

/// The next packet, past what this side does not know; `None` once the
/// connection is gone.
pub async fn receive(connection: &Connection) -> Option<Packet> {
    loop {
        match connection.read_datagram().await {
            Ok(bytes) => {
                if let Some(packet) = Packet::decode(&bytes) {
                    return Some(packet);
                }
            }
            // The other side is done, which is not the network's doing.
            Err(quinn::ConnectionError::ApplicationClosed(closed)) if closed.error_code == OVER => {
                return Some(Packet::End);
            }
            Err(_) => return None,
        }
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
        assert_eq!(Ticket::decode(&bytes), Some(ticket.clone()));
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
