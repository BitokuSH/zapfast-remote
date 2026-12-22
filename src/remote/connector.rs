//! The client's side of dialing a `zapfast-server` (ADR-004): TCP, TLS that
//! accepts only the pinned certificate, the WebSocket, then the handshake.
//!
//! The server's certificate is trusted by its fingerprint alone, whatever
//! address it is reached at, so a bare IP address works and no certificate
//! authority is consulted. The client sends [`Hello`]; the server answers
//! [`Welcome`] and the connection carries on, or a [`Refusal`] and closes.
//!
//! [`ConnectError`] names what failed by kind only: no address, key or
//! frame, so it is safe to log.

use std::fmt;
use std::sync::Arc;
use std::time::Duration;

use rustls::pki_types::ServerName;
use tokio::net::TcpStream;

use super::codec::{Channel, Message};
use super::tls::{self, Fingerprint};
use super::transport::{Transport, TransportError};
use super::websocket::{IDLE_TIMEOUT, WebSocket, limits};
use super::wire::{Frame, Hello, Refusal, Welcome};

/// How long dialing, TLS, the WebSocket upgrade and the handshake may take
/// together.
pub const CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// The path the client asks for. The server serves one connection kind and
/// does not look at it.
const URI: &str = "wss://zapfast-server/";

/// A connection to a server, after its `Welcome`.
pub type Connection = WebSocket<tokio_rustls::client::TlsStream<TcpStream>>;

/// Why a connection was not made.
#[derive(Clone, Debug)]
pub enum ConnectError {
    /// The address did not resolve or answer.
    Network(std::io::ErrorKind),
    /// The server's certificate is not the pinned one (FR-P5).
    WrongCertificate,
    /// TLS failed for another reason.
    Tls,
    /// The WebSocket upgrade failed.
    WebSocket,
    /// The server refused the handshake.
    Refused(Refusal),
    /// The server answered with something other than `Welcome` or a refusal.
    Unexpected,
    /// The connection closed before the server answered.
    Closed,
    /// It took longer than [`CONNECT_TIMEOUT`].
    TimedOut,
}

impl fmt::Display for ConnectError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Network(kind) => write!(formatter, "the server did not answer: {kind}"),
            Self::WrongCertificate => {
                formatter.write_str("the server's certificate is not the paired one")
            }
            Self::Tls => formatter.write_str("TLS with the server failed"),
            Self::WebSocket => formatter.write_str("the WebSocket upgrade failed"),
            Self::Refused(refusal) => write!(formatter, "the server refused: {refusal:?}"),
            Self::Unexpected => formatter.write_str("the server answered out of turn"),
            Self::Closed => formatter.write_str("the server closed the connection"),
            Self::TimedOut => formatter.write_str("connecting took too long"),
        }
    }
}

impl std::error::Error for ConnectError {}

/// Dials `address` (`host:port`), trusts only the certificate whose
/// fingerprint is `pinned`, and says `hello`. Returns the connection and the
/// server's `Welcome`.
pub async fn connect(
    address: &str,
    pinned: Fingerprint,
    hello: Hello,
) -> Result<(Connection, Welcome), ConnectError> {
    tokio::time::timeout(CONNECT_TIMEOUT, dial(address, pinned, hello))
        .await
        .unwrap_or(Err(ConnectError::TimedOut))
}

async fn dial(
    address: &str,
    pinned: Fingerprint,
    hello: Hello,
) -> Result<(Connection, Welcome), ConnectError> {
    let tcp = TcpStream::connect(address)
        .await
        .map_err(|error| ConnectError::Network(error.kind()))?;
    let _ = tcp.set_nodelay(true);
    let peer = tcp.peer_addr().ok();
    let config = tls::client_config(pinned).map_err(|_| ConnectError::Tls)?;
    let name = ServerName::try_from(tls::SERVER_NAME).map_err(|_| ConnectError::Tls)?;
    let stream = tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .map_err(|error| tls_failure(&error))?;
    let (stream, _) = tokio_websockets::ClientBuilder::new()
        .uri(URI)
        .map_err(|_| ConnectError::WebSocket)?
        .limits(limits())
        .connect_on(stream)
        .await
        .map_err(|_| ConnectError::WebSocket)?;
    let mut link = WebSocket::new(stream, Some(IDLE_TIMEOUT)).reached_at(peer);
    let frame = Frame::Hello(hello);
    link.send(Message::Frame {
        channel: Channel::of(&frame),
        frame,
    })
    .await
    .map_err(|_| ConnectError::Closed)?;
    match link.receive().await {
        Ok(Message::Frame {
            frame: Frame::Welcome(welcome),
            ..
        }) => Ok((link, welcome)),
        Ok(Message::Frame {
            frame: Frame::Refused(refusal),
            ..
        }) => {
            link.close().await;
            Err(ConnectError::Refused(refusal))
        }
        Ok(_) => {
            link.close().await;
            Err(ConnectError::Unexpected)
        }
        Err(TransportError::Idle) => Err(ConnectError::TimedOut),
        Err(_) => Err(ConnectError::Closed),
    }
}

/// Tells a certificate that is not the pinned one from other TLS failures.
fn tls_failure(error: &std::io::Error) -> ConnectError {
    match error
        .get_ref()
        .and_then(|inner| inner.downcast_ref::<rustls::Error>())
    {
        Some(error) if tls::is_wrong_certificate(error) => ConnectError::WrongCertificate,
        Some(_) => ConnectError::Tls,
        None => ConnectError::Network(error.kind()),
    }
}
