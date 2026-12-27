//! The network side of the server (ADR-004): one TCP port, TLS with the
//! server's own certificate, a WebSocket inside it, then the handshake. The
//! UDP port with the same number takes calls' sound over QUIC
//! ([`media`](super::media)); if it cannot be bound, calls use the
//! desktops' connections instead.
//!
//! A desktop's first frame is a [`Hello`]. The server answers [`Welcome`]
//! and hands the connection to the hub, or answers a [`Refusal`] (another
//! protocol version, an unknown or revoked device, a wrong pairing code) and
//! closes. A connection that does not finish TLS, the upgrade and its
//! `Hello` within [`HANDSHAKE_TIMEOUT`] is dropped, at most
//! [`PENDING_HANDSHAKES`] wait at once and only a share of them from one
//! address, and until its device is admitted a connection may send no more
//! than those take ([`doorway`](super::doorway)). Once attached, a connection silent
//! for [`IDLE_TIMEOUT`] is closed;
//! the hub answers each `Ping` with a `Pong`.
//!
//! Logs say what happened by kind: never an address, a key, a code or a
//! frame's content.

use std::ffi::OsString;
use std::fmt;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

use super::devices::DeviceVerifier;
use super::doorway::{Doorway, MAX_HELLO, Metered, PENDING_PER_ADDRESS, UNPROVEN_BYTES};
use super::hub::HubHandle;
use super::identity::{Identity, IdentityError};
use crate::remote::PROTOCOL_VERSION;
use crate::remote::codec::{Channel, Message};
use crate::remote::transport::{Transport, TransportError};
use crate::remote::upgrade;
use crate::remote::websocket::{IDLE_TIMEOUT, Watched, WebSocket};
use crate::remote::wire::{DeviceId, Frame, FrameError, Hello, Refusal, Welcome};

/// The port the server listens on when `--listen` names none.
pub const DEFAULT_PORT: u16 = 47130;

/// The command-line flag naming the address to listen on, `host:port`.
pub const LISTEN_FLAG: &str = "--listen";

/// How long TLS, the WebSocket upgrade and the `Hello` may take together.
pub const HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How many connections may be in their handshake at once; more are
/// dropped as they arrive.
pub const PENDING_HANDSHAKES: usize = 64;

/// How often the log says that connections were dropped as they arrived.
const SAY_DROPPED_EVERY: Duration = Duration::from_secs(10);

/// The address to listen on when `--listen` is not given: every IPv4
/// interface, on [`DEFAULT_PORT`].
pub fn default_address() -> String {
    format!("0.0.0.0:{DEFAULT_PORT}")
}

/// How the listener treats its connections.
#[derive(Clone, Copy, Debug)]
pub struct ListenerConfig {
    /// How long an attached connection may stay silent.
    pub idle: Duration,
    /// How long a new connection has to say `Hello`.
    pub handshake: Duration,
}

impl Default for ListenerConfig {
    fn default() -> Self {
        Self {
            idle: IDLE_TIMEOUT,
            handshake: HANDSHAKE_TIMEOUT,
        }
    }
}

/// Why the listener did not start. Names no address or path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ListenError {
    /// `--listen` was given without an address after it.
    MissingValue,
    /// The address could not be bound.
    Bind(std::io::ErrorKind),
    /// The certificate could not be loaded or made.
    Identity(IdentityError),
}

impl fmt::Display for ListenError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::MissingValue => write!(formatter, "{LISTEN_FLAG} needs host:port"),
            Self::Bind(kind) => write!(formatter, "could not listen: {kind}"),
            Self::Identity(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ListenError {}

/// The address `--listen` names among `args` (the program's arguments after
/// its name), else [`default_address`].
pub fn listen_address(args: impl IntoIterator<Item = OsString>) -> Result<String, ListenError> {
    let mut args = args.into_iter();
    while let Some(arg) = args.next() {
        if arg == LISTEN_FLAG {
            return match args.next().and_then(|value| value.into_string().ok()) {
                Some(value) if !value.is_empty() => Ok(value),
                _ => Err(ListenError::MissingValue),
            };
        }
        if let Some(value) = arg
            .to_str()
            .and_then(|arg| arg.strip_prefix(LISTEN_FLAG))
            .and_then(|rest| rest.strip_prefix('='))
        {
            return if value.is_empty() {
                Err(ListenError::MissingValue)
            } else {
                Ok(value.to_owned())
            };
        }
    }
    Ok(default_address())
}

/// A listener that is running.
pub struct Listening {
    address: SocketAddr,
    task: JoinHandle<()>,
    /// Takes calls' sound, when UDP could be bound. It has the port, with
    /// the connections it let in.
    quic: Option<JoinHandle<()>>,
}

impl Listening {
    /// The address it is bound to, with the port chosen when `:0` was asked.
    pub fn local_addr(&self) -> SocketAddr {
        self.address
    }

    /// Whether UDP could be bound too.
    #[cfg(all(test, feature = "remote"))]
    pub(crate) fn has_udp(&self) -> bool {
        self.quic.is_some()
    }

    /// Stops accepting connections. Those already attached stay with the
    /// hub.
    pub fn stop(&self) {
        self.task.abort();
        if let Some(quic) = &self.quic {
            quic.abort();
        }
    }

    /// The accepting task, which runs until stopped.
    pub fn task(self) -> JoinHandle<()> {
        self.task
    }
}

/// Binds `address` (`host:port`) and serves `identity`'s certificate there,
/// handing every connection `verifier` admits to `hub`.
pub async fn listen(
    address: &str,
    identity: &Identity,
    hub: HubHandle,
    verifier: Arc<dyn DeviceVerifier>,
    config: ListenerConfig,
) -> Result<Listening, ListenError> {
    let tls = identity.server_config().map_err(ListenError::Identity)?;
    let media = hub.media();
    let quic_tls = tls.clone();
    let acceptor = tokio_rustls::TlsAcceptor::from(tls);
    let listener = TcpListener::bind(address)
        .await
        .map_err(|error| ListenError::Bind(error.kind()))?;
    let address = listener
        .local_addr()
        .map_err(|error| ListenError::Bind(error.kind()))?;
    let quic = match listen_quic(address, &quic_tls) {
        Ok(quic) => {
            media.listens(true);
            Some(tokio::spawn(super::media::accept(quic, media)))
        }
        Err(kind) => {
            log::warn!("no UDP on the port: {kind}; calls use the desktops' connections");
            None
        }
    };
    let doorway = Doorway::new(PENDING_HANDSHAKES, PENDING_PER_ADDRESS);
    let task = tokio::spawn(async move {
        // Dropped since that was last said: a flood must not fill the log.
        let mut dropped: u64 = 0;
        let mut said: Option<tokio::time::Instant> = None;
        loop {
            let (stream, peer) = match listener.accept().await {
                Ok(accepted) => accepted,
                Err(error) => {
                    log::warn!("accepting a connection failed: {}", error.kind());
                    // Out of descriptors, say: let some close first.
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    continue;
                }
            };
            let Some(place) = doorway.enter(peer.ip()) else {
                dropped += 1;
                if said.is_none_or(|at| at.elapsed() >= SAY_DROPPED_EVERY) {
                    log::warn!("too many connections in their handshake; {dropped} were dropped");
                    said = Some(tokio::time::Instant::now());
                    dropped = 0;
                }
                continue;
            };
            let _ = stream.set_nodelay(true);
            let acceptor = acceptor.clone();
            let hub = hub.clone();
            let verifier = verifier.clone();
            tokio::spawn(async move {
                let link = handshake(stream, peer, &acceptor, &hub, verifier, config).await;
                drop(place);
                if let Some((link, device)) = link
                    && hub.attach(link, device).await.is_none()
                {
                    log::debug!("a connection arrived as the hub stopped");
                }
            });
        }
    });
    Ok(Listening {
        address,
        task,
        quic,
    })
}

/// QUIC on the UDP port at `address`, with the certificate of `tls`.
fn listen_quic(
    address: SocketAddr,
    tls: &rustls::ServerConfig,
) -> Result<quinn::Endpoint, std::io::ErrorKind> {
    let config = crate::remote::media::quic::server_config(tls, PENDING_HANDSHAKES)
        .map_err(|_| std::io::ErrorKind::Unsupported)?;
    quinn::Endpoint::server(config, address).map_err(|error| error.kind())
}

type ServerLink<S> = WebSocket<Metered<Watched<S>>>;

/// TLS, the upgrade and the `Hello`: the connection and its device once it
/// is welcomed, `None` once it is refused or gone.
async fn handshake(
    stream: TcpStream,
    peer: SocketAddr,
    acceptor: &tokio_rustls::TlsAcceptor,
    hub: &HubHandle,
    verifier: Arc<dyn DeviceVerifier>,
    config: ListenerConfig,
) -> Option<(
    ServerLink<tokio_rustls::server::TlsStream<TcpStream>>,
    DeviceId,
)> {
    // One time for all of it, or a slow caller holds its place twice as long.
    let deadline = tokio::time::Instant::now() + config.handshake;
    let stream = match tokio::time::timeout_at(deadline, acceptor.accept(stream)).await {
        Ok(Ok(stream)) => stream,
        Ok(Err(error)) => {
            log::debug!("a connection failed TLS: {}", error.kind());
            return None;
        }
        Err(_) => {
            log::debug!("a connection took too long to open");
            return None;
        }
    };
    greet(stream, peer, hub, verifier, config, deadline).await
}

/// What follows inside TLS, on `stream`, until `deadline`.
async fn greet<S>(
    stream: S,
    peer: SocketAddr,
    hub: &HubHandle,
    verifier: Arc<dyn DeviceVerifier>,
    config: ListenerConfig,
    deadline: tokio::time::Instant,
) -> Option<(ServerLink<S>, DeviceId)>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    let opened = tokio::time::timeout_at(deadline, async {
        let limits = tokio_websockets::Limits::default().max_payload_len(Some(MAX_HELLO));
        let builder = tokio_websockets::ServerBuilder::new().limits(limits);
        let (stream, activity) = Watched::new(stream);
        let mut stream = Metered::new(stream, UNPROVEN_BYTES);
        match upgrade::accept(&mut stream).await {
            Ok(()) => {
                Some(WebSocket::new(builder.serve(stream), Some(config.idle)).watching(activity))
            }
            Err(_) => {
                log::debug!("a connection failed the WebSocket upgrade");
                None
            }
        }
    });
    let mut link = match opened.await {
        Ok(Some(link)) => link,
        Ok(None) => return None,
        Err(_) => {
            log::debug!("a connection took too long to open");
            return None;
        }
    };
    let hello = match tokio::time::timeout_at(deadline, link.receive()).await {
        Ok(Ok(Message::Frame {
            frame: Frame::Hello(hello),
            ..
        })) => hello,
        Ok(Ok(_)) => return abandon(link, FrameError::Unexpected, config).await,
        Ok(Err(TransportError::Codec(_))) => {
            return abandon(link, FrameError::Malformed, config).await;
        }
        Ok(Err(_)) | Err(_) => {
            log::debug!("a connection closed before its hello");
            link.close().await;
            return None;
        }
    };
    match admit(hello, peer, verifier).await {
        Ok(admitted) => {
            let welcome = Welcome {
                protocol: PROTOCOL_VERSION,
                server_version: env!("CARGO_PKG_VERSION").to_owned(),
                device_id: admitted.device.clone(),
                device_key: admitted.issued_key,
                accounts: hub.accounts().await,
                voice_uploads: true,
            };
            link.widen().lift();
            say(&mut link, Frame::Welcome(welcome), config).await.ok()?;
            Some((link, admitted.device))
        }
        Err(refusal) => {
            // One held back tries as often as it likes, which the log need not
            // show each time.
            let level = match refusal {
                Refusal::RateLimited { .. } => log::Level::Debug,
                _ => log::Level::Info,
            };
            log::log!(level, "a connection was refused: {refusal:?}");
            let _ = say(&mut link, Frame::Refused(refusal), config).await;
            link.close().await;
            None
        }
    }
}

/// The protocol version first (ADR-012), then the device, on a blocking
/// thread since the device store reads and writes a file.
async fn admit(
    hello: Hello,
    peer: SocketAddr,
    verifier: Arc<dyn DeviceVerifier>,
) -> Result<super::devices::Admitted, Refusal> {
    hello.version_check()?;
    tokio::task::spawn_blocking(move || verifier.verify(&hello, peer))
        .await
        .unwrap_or(Err(Refusal::Unavailable))
}

/// Says why the first frame was not taken, then closes.
async fn abandon<S, T>(
    mut link: ServerLink<S>,
    error: FrameError,
    config: ListenerConfig,
) -> Option<T>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    log::debug!("a connection's first frame was not a hello: {error:?}");
    let _ = say(&mut link, Frame::Error(error), config).await;
    link.close().await;
    None
}

/// Sends the handshake's answer, for which a caller that does not read has no
/// longer than it had to say hello.
async fn say<S>(
    link: &mut ServerLink<S>,
    answer: Frame,
    config: ListenerConfig,
) -> Result<(), TransportError>
where
    S: AsyncRead + AsyncWrite + Unpin + Send,
{
    tokio::time::timeout(config.handshake, link.send(frame(answer)))
        .await
        .unwrap_or(Err(TransportError::Idle))
}

fn frame(frame: Frame) -> Message {
    Message::Frame {
        channel: Channel::of(&frame),
        frame,
    }
}

#[cfg(test)]
mod tests;
