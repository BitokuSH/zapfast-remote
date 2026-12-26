//! The desktop's side of remote mode (Phase 3 step 3.1): a [`RemoteLink`]
//! is one connection to one `zapfast-server`, shared by every account this
//! desktop uses on it, and [`Backend::remote`](crate::backend::Backend::remote)
//! puts one of those accounts behind the same `send` and `poll` surface as a
//! local account (ADR-002), so `Account`, `App` and the views do not change.
//!
//! The link runs on a tokio runtime of its own, on its own thread. It dials
//! with the pinned certificate and the device key ([`connector`]), sends a
//! [`Ping`] every [`Timing::heartbeat`], counts a connection silent for
//! [`Timing::idle`] as gone, and reconnects after a loss with exponential
//! backoff and jitter, capped at [`Timing::backoff_max`]. A refusal that
//! retrying cannot change (a revoked or unknown device, a certificate that is
//! not the paired one) stops the link for good: [`ServerState::Stopped`] says
//! why, and nothing is retried. Another protocol version stops it too, but
//! it knocks again every [`Timing::backoff_max`], still showing why: a
//! desktop updated before its server goes on by itself once that is. After a
//! reconnect the hub hears every account again by itself; the link sends
//! each account's last `SetOnline` again, since the hub keeps presence per
//! connection (ADR-006), and the message whose receipts the account's
//! "Message info" follows, since the hub keeps that per connection too.
//!
//! The window holds only what the server tells it and what the replica
//! answers, so each account asks for its state (`Command::ReplayState`, which
//! holds the server's runtime state) when it attaches and again after every
//! reconnect: the server's worker answers with its startup events in one
//! `Event::StateReplay`, to this connection alone.
//!
//! Each account's commands go through a router by their class
//! ([`classify`]): Actions are converted ([`convert`]) and sent as requests;
//! Queries go to the account's replica once it is ready (step 5.5, the
//! `replication` module), and to the server as requests until then; Local
//! ones run in this process (the `local` module) without the WhatsApp
//! engine; Internal ones never come from the window and are dropped. A
//! query the replica answers comes back as the same events a server's reply
//! would give, with this computer's copies of their files. Notices and replies come back as `Event`s on the account's own
//! channel, a reply found by its request id, and wake the window. While the
//! link is down nothing is queued (ADR-009): the account is read-only (the
//! `offline` module). Its replica answers the window's queries and, when
//! the account is attached with no server to ask, gives its state; an
//! action the person took is refused with one message; a file comes from
//! the cache or its bubble says the server is needed. Once the server is
//! reached again the account stays read-only until this computer caught up
//! (the state replayed, the replica at the server's newest change), so the
//! window never offers what it would take back.
//!
//! Media (step 3.4) travels as blobs (ADR-008): an event that names files
//! the account's cache lacks waits while they are fetched (the `fetch`
//! module), a row's file the server holds is fetched by itself within the
//! automatic download rule, and a command that sends files waits while they
//! are uploaded (the `upload` module). Each account's copies live in its own
//! cache folders (the `media` module), so the window sees local paths as it
//! does for a local account.
//!
//! A call on a server account has its microphone and speaker here (step 6.3,
//! the `voice` module): they open before the server hears that a call is
//! answered or placed, and its sound goes over QUIC, or over this
//! connection where UDP does not get through.
//!
//! Logs name accounts by the server's number and commands and events by
//! variant only: no message content, chat, key or address.
//!
//! [`connector`]: super::connector
//! [`classify`]: super::classify
//! [`convert`]: super::convert

use std::collections::{HashMap, HashSet, VecDeque};
use std::future::Future;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use super::classify::{CommandClass, command_class, command_name};
use super::codec::{self, BlobChunk, Message, split};
use super::connector::{self, ConnectError};
use super::convert::{
    ClientFiles, ConvertError, Copying, MediaCache, Uploads, Wiring, event_from_broadcast,
    event_from_reply, request_body,
};
use super::media::queue::CHUNK;
use super::recording;
use super::tls::Fingerprint;
use super::transport::{Transport, TransportError};
use super::websocket::{HEARTBEAT, IDLE_TIMEOUT};
use super::wire::{
    AccountSummary, Action, BlobKind, BlobRef, Broadcast, CallName, CallState, Cancel, DeviceAuth,
    DeviceId, Frame, Hello, Notice, Ping, Pong, Refusal, Rejoin, RemoteAccountId, Reply, ReplyBody,
    Request, RequestBody, RequestFailure, RequestId, Secret, Side, Unrequested, UploadId,
    VoiceUpload,
};
use crate::backend::{Command, Event, Refusal as NotSent, Unsent, Waker};
use crate::i18n::Locale;
use crate::model::{ChatId, UploadGate};
use crate::paths::AccountDirs;
use crate::util::{Words, words};

mod calls;
mod fetch;
mod local;
mod made;
mod media;
mod offline;
pub mod pair;
mod replication;
pub mod servers;
#[cfg(all(test, feature = "server"))]
mod tests;
mod upload;
mod video;
mod voice;

use fetch::{Effect, Fetches, Parked};
use media::ClientMedia;
#[cfg(all(test, feature = "server"))]
use offline::told_by_person;
pub use offline::{Access, RemoteHandle};
use offline::{Offline, while_offline};
use replication::{Replication, Step};
use upload::{ReadChunk, Sending, UploadBook};

/// How long a request is remembered for its replies. The hub keeps its
/// routes as long (step 2.2).
const REQUEST_MEMORY: Duration = Duration::from_secs(10 * 60);
/// The most requests remembered at once; the oldest go first.
const MAX_REQUESTS: usize = 1024;
/// The most cancel flags and upload gates watched at once.
const MAX_WATCHES: usize = 256;
/// The most downloads asked of the server remembered at once.
const MAX_DOWNLOADS: usize = 4096;

/// A paired device's id and key. The key never leaves through `Debug`.
#[derive(Clone, PartialEq, Eq)]
pub struct Credentials {
    pub device_id: DeviceId,
    pub key: Secret,
}

impl std::fmt::Debug for Credentials {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Credentials")
            .field("device_id", &self.device_id)
            .finish_non_exhaustive()
    }
}

/// How often the link speaks and how long it waits.
#[derive(Clone, Copy, Debug)]
pub struct Timing {
    /// How often a `Ping` goes out.
    pub heartbeat: Duration,
    /// How long the server may stay silent before the connection counts as
    /// gone.
    pub idle: Duration,
    /// The wait before the first retry; each failed attempt doubles it.
    pub backoff_min: Duration,
    /// The longest wait between attempts.
    pub backoff_max: Duration,
    /// How often cancel flags and upload gates are looked at.
    pub watch_tick: Duration,
    /// The longest a notice waits for the replica to reach the change it
    /// follows (ADR-007).
    pub replica_hold: Duration,
    /// The longest an account stays read-only after its server is reached
    /// again while this computer catches up (step 5.6).
    pub catch_up: Duration,
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            heartbeat: HEARTBEAT,
            idle: IDLE_TIMEOUT,
            backoff_min: Duration::from_millis(500),
            backoff_max: Duration::from_secs(60),
            watch_tick: Duration::from_millis(100),
            replica_hold: Duration::from_secs(3),
            catch_up: Duration::from_secs(10),
        }
    }
}

/// Where a link connects and as whom. `Debug` shows neither the address nor
/// the key.
#[derive(Clone)]
pub struct LinkConfig {
    /// `host:port`.
    pub address: String,
    pub fingerprint: Fingerprint,
    pub credentials: Credentials,
    pub app_version: String,
    /// The language the server should word its replies in.
    pub locale: Locale,
    pub timing: Timing,
}

impl std::fmt::Debug for LinkConfig {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("LinkConfig")
            .field("fingerprint", &self.fingerprint)
            .field("credentials", &self.credentials)
            .field("timing", &self.timing)
            .finish_non_exhaustive()
    }
}

/// Why a link stopped for good.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Stop {
    /// The device was revoked on the server.
    Revoked,
    /// The server knows no device with this id and key.
    UnknownDevice,
    /// The two sides speak different protocols; `update` is the older one.
    VersionMismatch { update: Side },
    /// The server's certificate is not the one this device paired with.
    WrongCertificate,
    /// The server refused a pairing code (only a pairing hello has one).
    BadPairingCode,
    /// The link was closed here.
    Closed,
}

/// The connection between this app and one server, apart from each
/// account's link to WhatsApp (`LinkStatus`).
#[derive(Clone)]
pub enum ServerState {
    /// Dialing; `attempt` counts from 1 since the last connection.
    Connecting { attempt: u32 },
    /// Welcomed, with the server's accounts as it listed them.
    Connected { accounts: Vec<AccountSummary> },
    /// Waiting before the next attempt.
    Waiting { attempt: u32, retry_in: Duration },
    /// Stopped for good.
    Stopped(Stop),
}

impl ServerState {
    pub fn is_connected(&self) -> bool {
        matches!(self, Self::Connected { .. })
    }

    /// What the window needs of the state: no account list, and no retry
    /// time, which would be stale a second after it was read.
    pub fn reach(&self) -> Reach {
        match self {
            Self::Connected { .. } => Reach::Up,
            Self::Connecting { .. } | Self::Waiting { .. } => Reach::Reconnecting,
            Self::Stopped(stop) => Reach::Stopped(*stop),
        }
    }
}

/// How far this app reaches its server, for the window's banner and for
/// disabling what would send (step 3.5). Cheap to copy, unlike
/// [`ServerState`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Reach {
    /// Connected and welcomed.
    Up,
    /// Dialing or waiting for the next try; the link retries by itself.
    Reconnecting,
    /// Stopped for good; only the person can fix it.
    Stopped(Stop),
    /// No link is open for the server: this computer holds no pairing for
    /// it (or its key could not be read).
    NotPaired,
}

impl std::fmt::Debug for ServerState {
    // The accounts carry our names on them: counted, never printed.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Connecting { attempt } => write!(formatter, "Connecting({attempt})"),
            Self::Connected { accounts } => write!(formatter, "Connected({})", accounts.len()),
            Self::Waiting { attempt, retry_in } => {
                write!(formatter, "Waiting({attempt}, {retry_in:?})")
            }
            Self::Stopped(stop) => write!(formatter, "Stopped({stop:?})"),
        }
    }
}

/// Why a request made on the link itself ([`RemoteLink::request`]) has no
/// answer.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RequestError {
    /// The server could not be reached, or the connection ended first.
    NotConnected,
    /// The server did not run it.
    Failed(RequestFailure),
}

/// What hears the answer to a request made on the link itself. Called once,
/// on the link's thread.
pub type Answer = Box<dyn FnOnce(Result<ReplyBody, RequestError>) + Send>;

/// The files a remote account's conversions use: its copies of the
/// server's files and its uploads.
pub(crate) struct AccountFiles {
    media: ClientMedia,
    uploads: UploadBook,
}

impl AccountFiles {
    fn new(account: &RemoteAccount) -> Self {
        Self {
            media: ClientMedia::new(account.server_account.clone(), &account.dirs),
            uploads: UploadBook::default(),
        }
    }

    fn client<'a>(&'a mut self, account: &'a RemoteAccountId) -> ClientFiles<'a> {
        ClientFiles {
            account,
            cache: &self.media,
            uploads: &mut self.uploads,
        }
    }
}

/// One account of a server, as this desktop keeps it.
#[derive(Clone, Debug)]
pub struct RemoteAccount {
    /// The account as the server names it.
    pub server_account: RemoteAccountId,
    /// The desktop's folders for it, which hold only what this computer
    /// makes (edited pictures, made stickers) and, from step 3.4, the media
    /// cache.
    pub dirs: AccountDirs,
    /// The interface's language from the first moment.
    pub locale: Locale,
    /// Where the key of the account's replica is kept (ADR-007); `None`
    /// keeps no replica, and notices are not held for one.
    pub replica: Option<crate::remote::replica::ReplicaKeys>,
}

/// One connection to a server, shared by its accounts. Cloning shares it;
/// the connection ends once every clone and every account using it is gone.
#[derive(Clone)]
pub struct RemoteLink {
    shared: Arc<Shared>,
}

/// What a link's handles and routers share.
pub(crate) struct Shared {
    control: mpsc::UnboundedSender<Control>,
    state: watch::Receiver<ServerState>,
    runtime: tokio::runtime::Handle,
    next_sink: AtomicU64,
    locale: Mutex<Locale>,
}

impl Shared {
    fn set_locale(&self, locale: Locale) {
        *self
            .locale
            .lock()
            .unwrap_or_else(|poison| poison.into_inner()) = locale;
        let _ = self.control.send(Control::SetLocale(locale));
    }

    fn reconnect_now(&self) {
        let _ = self.control.send(Control::Reconnect);
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let _ = self.control.send(Control::Close);
    }
}

impl std::fmt::Debug for RemoteLink {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("RemoteLink")
            .field("state", &*self.shared.state.borrow())
            .finish()
    }
}

/// A message to the connection task.
enum Control {
    Register {
        account: RemoteAccountId,
        sink: Sink,
        /// The replica's file and keys, when it keeps one, and what its
        /// thread holds until it ends.
        replica: Option<ReplicaFiles>,
    },
    Unregister {
        account: RemoteAccountId,
        sink: u64,
    },
    Send {
        account: RemoteAccountId,
        sink: u64,
        command: Box<Command>,
    },
    /// A request of the link itself rather than an attached account's: a
    /// server-wide one, or one about an account no window shows.
    Request {
        account: Option<RemoteAccountId>,
        action: Action,
        answer: Answer,
    },
    /// A command about a call's devices, which are this computer's.
    Devices {
        account: RemoteAccountId,
        command: Box<Command>,
    },
    SetLocale(Locale),
    Reconnect,
    Close,
}

/// A replica to follow: its file, its keys, and what its thread holds
/// until it ends.
type ReplicaFiles = (
    PathBuf,
    crate::remote::replica::ReplicaKeys,
    std::sync::mpsc::Sender<()>,
);

/// Where one account's events go.
struct Sink {
    id: u64,
    events: std::sync::mpsc::Sender<Event>,
    waker: Waker,
    files: AccountFiles,
    /// Whether the account may send (step 5.6).
    access: Access,
    /// Whether files are copied without being asked for, as the window's
    /// setting says.
    copies: Arc<AtomicBool>,
}

impl Sink {
    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
        self.waker.wake();
    }

    /// Lets the account send, or stops it; the window hears of a change.
    fn set_writable(&self, writable: bool) {
        if self.access.set_writable(writable) {
            self.waker.wake();
        }
    }
}

impl RemoteLink {
    /// Starts a link to the server `config` names; it connects in the
    /// background and keeps reconnecting until it stops for good.
    pub fn connect(config: LinkConfig) -> Self {
        let dial = Pinned {
            address: config.address.clone(),
            fingerprint: config.fingerprint,
        };
        Self::start(dial, config)
    }

    fn start<D: Dial>(dial: D, config: LinkConfig) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("zapfast-remote")
            .enable_all()
            .build()
            .expect("unable to start the remote link's runtime");
        let (control, inbox) = mpsc::unbounded_channel();
        let (state_tx, state) = watch::channel(ServerState::Connecting { attempt: 1 });
        let (reads_tx, reads) = mpsc::channel(upload::READ_AHEAD);
        let (replica_tx, replica_done) = mpsc::unbounded_channel();
        let (voice_tx, voice_told) = mpsc::unbounded_channel();
        let (made_tx, made_done) = mpsc::unbounded_channel();
        let voice = voice::Voice::new(
            voice_tx,
            config.credentials.device_id.clone(),
            config.fingerprint,
        );
        let shared = Arc::new(Shared {
            control,
            state,
            runtime: runtime.handle().clone(),
            next_sink: AtomicU64::new(1),
            locale: Mutex::new(config.locale),
        });
        let connection = Connection::<D> {
            locale: config.locale,
            credentials: config.credentials,
            app_version: config.app_version,
            timing: config.timing,
            inbox,
            state: state_tx,
            accounts: HashMap::new(),
            online: HashMap::new(),
            receipts: HashMap::new(),
            requests: Requests::default(),
            downloads: HashSet::new(),
            answers: HashMap::new(),
            watches: Vec::new(),
            fetches: Fetches::default(),
            sending: Sending::new(reads_tx),
            reads,
            statuses: HashMap::new(),
            outbox: VecDeque::new(),
            replication: Replication::new(replica_tx, config.timing.replica_hold),
            replica_done,
            catching: HashMap::new(),
            calls: calls::Calls::default(),
            voice,
            voice_told,
            chunks: VecDeque::new(),
            recordings: false,
            made: made_tx,
            made_done,
            sent_files: HashMap::new(),
            sent_voices: HashMap::new(),
            next_request: 1,
            next_ping: 1,
            dialer: std::marker::PhantomData,
        };
        std::thread::Builder::new()
            .name("zapfast-remote".into())
            .spawn(move || {
                runtime.block_on(connection.run(dial));
                runtime.shutdown_timeout(Duration::from_secs(2));
            })
            .expect("unable to start the remote link's thread");
        Self { shared }
    }

    /// The connection's state now.
    pub fn state(&self) -> ServerState {
        self.shared.state.borrow().clone()
    }

    /// The connection's reach now, without copying its accounts.
    pub fn reach(&self) -> Reach {
        self.shared.state.borrow().reach()
    }

    /// Follows the connection's state.
    pub fn watch_state(&self) -> watch::Receiver<ServerState> {
        self.shared.state.clone()
    }

    /// Sends `action` as a request of the link itself: server-wide
    /// (`ListAccounts`, `AddAccount`) with no `account`, or about `account`
    /// when no window has it attached. `answer` hears the reply once, or
    /// [`RequestError::NotConnected`] if the server cannot be reached or
    /// the connection ends first; nothing is queued (ADR-009).
    pub fn request(
        &self,
        account: Option<RemoteAccountId>,
        action: Action,
        answer: impl FnOnce(Result<ReplyBody, RequestError>) + Send + 'static,
    ) {
        let control = Control::Request {
            account,
            action,
            answer: Box::new(answer),
        };
        if let Err(mpsc::error::SendError(Control::Request { answer, .. })) =
            self.shared.control.send(control)
        {
            answer(Err(RequestError::NotConnected));
        }
    }

    /// Drops the connection and dials again at once, as after the computer
    /// woke. A stopped link stays stopped.
    pub fn reconnect_now(&self) {
        self.shared.reconnect_now();
    }

    /// Puts one of the server's accounts behind a command queue and an
    /// event channel, as [`Backend::remote`](crate::backend::Backend::remote)
    /// hands them to the window.
    pub(crate) fn attach(
        &self,
        account: RemoteAccount,
        waker: Waker,
    ) -> (
        mpsc::UnboundedSender<Command>,
        std::sync::mpsc::Receiver<Event>,
        RemoteHandle,
    ) {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, event_rx) = std::sync::mpsc::channel();
        let sink = self.shared.next_sink.fetch_add(1, Ordering::Relaxed);
        let files = AccountFiles::new(&account);
        let media = files.media.clone();
        let access = Access::default();
        let copies = Arc::new(AtomicBool::new(false));
        // Without a replica nothing holds it, and the wait ends at once.
        let (closed, closed_rx) = std::sync::mpsc::channel();
        let replica = account
            .replica
            .clone()
            .map(|keys| (crate::remote::replica::path(&account.dirs), keys, closed));
        let _ = self.shared.control.send(Control::Register {
            account: account.server_account.clone(),
            sink: Sink {
                id: sink,
                events: events.clone(),
                waker: waker.clone(),
                files,
                access: access.clone(),
                copies: copies.clone(),
            },
            replica,
        });
        self.shared.set_locale(account.locale);
        let router = Router {
            account: account.server_account,
            sink,
            link: self.shared.clone(),
            local: local::Local {
                dirs: account.dirs,
                locale: account.locale,
                events,
                waker,
                reroute: commands.downgrade(),
                link: self.shared.clone(),
                media,
            },
        };
        self.shared.runtime.spawn(router.run(command_rx));
        (
            commands,
            event_rx,
            RemoteHandle::new(access, copies, closed_rx),
        )
    }
}

/// One account's commands, sorted by class.
struct Router {
    account: RemoteAccountId,
    sink: u64,
    link: Arc<Shared>,
    local: local::Local,
}

impl Router {
    async fn run(mut self, mut commands: mpsc::UnboundedReceiver<Command>) {
        while let Some(command) = commands.recv().await {
            match command_class(&command) {
                CommandClass::Action | CommandClass::Query => {
                    let _ = self.link.control.send(Control::Send {
                        account: self.account.clone(),
                        sink: self.sink,
                        command: Box::new(command),
                    });
                }
                CommandClass::Local => {
                    if self.local.handle(command) == local::Handled::Shutdown {
                        break;
                    }
                }
                CommandClass::Internal => {
                    log::debug!(
                        "remote account {}: dropped {}, which only the worker sends itself",
                        self.account.0,
                        command_name(&command)
                    );
                }
            }
        }
        let _ = self.link.control.send(Control::Unregister {
            account: self.account,
            sink: self.sink,
        });
    }
}

/// Dials the server and says hello.
pub(crate) trait Dial: Send + 'static {
    type Link: Transport + Send;
    fn dial(
        &mut self,
        hello: Hello,
    ) -> impl Future<Output = Result<(Self::Link, super::wire::Welcome), ConnectError>> + Send;
}

/// The network's dialer: TLS pinned to the paired certificate.
struct Pinned {
    address: String,
    fingerprint: Fingerprint,
}

impl Dial for Pinned {
    type Link = connector::Connection;

    async fn dial(
        &mut self,
        hello: Hello,
    ) -> Result<(Self::Link, super::wire::Welcome), ConnectError> {
        connector::connect(&self.address, self.fingerprint, hello).await
    }
}

/// A link to a hub in this process over an in-memory transport, with no
/// socket, TLS or device check: the demo's server account. `keep` lives as
/// long as the link's connection task and is dropped with it.
#[cfg(all(feature = "server", any(test, feature = "demo")))]
pub(crate) fn in_process(
    hub: crate::remote::server::HubHandle,
    device: DeviceId,
    config: LinkConfig,
    keep: Box<dyn Send>,
) -> RemoteLink {
    RemoteLink::start(
        InProcess {
            hub,
            device,
            _keep: keep,
        },
        config,
    )
}

/// Dials a hub in this process, as the listener would after the handshake.
#[cfg(all(feature = "server", any(test, feature = "demo")))]
struct InProcess {
    hub: crate::remote::server::HubHandle,
    device: DeviceId,
    _keep: Box<dyn Send>,
}

#[cfg(all(feature = "server", any(test, feature = "demo")))]
impl Dial for InProcess {
    type Link = super::transport::Loopback;

    async fn dial(
        &mut self,
        _hello: Hello,
    ) -> Result<(Self::Link, super::wire::Welcome), ConnectError> {
        let (client, server) = super::transport::loopback();
        let accounts = self.hub.accounts().await;
        self.hub
            .attach(server, self.device.clone())
            .await
            .ok_or(ConnectError::Closed)?;
        let welcome = super::wire::Welcome {
            protocol: super::PROTOCOL_VERSION,
            server_version: env!("CARGO_PKG_VERSION").to_owned(),
            device_id: self.device.clone(),
            device_key: None,
            accounts,
            voice_uploads: true,
        };
        Ok((client, welcome))
    }
}

/// A link to a server that is never reached, as with the network unplugged:
/// every attempt fails and is retried. The demo's offline page.
#[cfg(all(feature = "gui", feature = "server", any(test, feature = "demo")))]
pub(crate) fn unreachable(config: LinkConfig) -> RemoteLink {
    RemoteLink::start(Unreachable, config)
}

/// Dials nothing and fails, as a server out of reach does.
#[cfg(all(feature = "gui", feature = "server", any(test, feature = "demo")))]
struct Unreachable;

#[cfg(all(feature = "gui", feature = "server", any(test, feature = "demo")))]
impl Dial for Unreachable {
    type Link = super::transport::Loopback;

    async fn dial(
        &mut self,
        _hello: Hello,
    ) -> Result<(Self::Link, super::wire::Welcome), ConnectError> {
        Err(ConnectError::TimedOut)
    }
}

/// What a failed attempt leads to.
enum After {
    Retry { at_least: Duration },
    Stop(Stop),
}

fn after_failure(error: &ConnectError) -> After {
    match error {
        ConnectError::Refused(Refusal::Revoked) => After::Stop(Stop::Revoked),
        ConnectError::Refused(Refusal::UnknownDevice) => After::Stop(Stop::UnknownDevice),
        ConnectError::Refused(Refusal::VersionMismatch { update, .. }) => {
            After::Stop(Stop::VersionMismatch { update: *update })
        }
        ConnectError::Refused(Refusal::BadPairingCode) => After::Stop(Stop::BadPairingCode),
        ConnectError::WrongCertificate => After::Stop(Stop::WrongCertificate),
        ConnectError::Refused(Refusal::RateLimited { retry_after_secs }) => After::Retry {
            at_least: Duration::from_secs(u64::from(*retry_after_secs)),
        },
        ConnectError::Refused(Refusal::Unavailable)
        | ConnectError::Network(_)
        | ConnectError::Tls
        | ConnectError::WebSocket
        | ConnectError::Unexpected
        | ConnectError::Closed
        | ConnectError::TimedOut => After::Retry {
            at_least: Duration::ZERO,
        },
    }
}

/// The wait before attempt `attempt` (from 1): the minimum doubled for each
/// earlier failure, capped, then a random point in its upper half, so many
/// desktops cut off together do not all come back at once.
fn backoff(attempt: u32, timing: &Timing) -> Duration {
    let doublings = attempt.saturating_sub(1).min(20);
    let base = timing
        .backoff_min
        .saturating_mul(1 << doublings)
        .min(timing.backoff_max);
    let spread = (rand::random::<u32>() % 1001) as f64 / 1000.0;
    base.mul_f64(0.5 + 0.5 * spread)
}

/// Why serving one connection ended.
enum Ended {
    /// Gone: dial again after a wait.
    Lost(TransportError),
    /// Asked to reconnect: dial again now.
    Again,
    /// Closed here: stop.
    Closed,
}

/// Requests in flight, by id, to route their replies to their account.
#[derive(Default)]
struct Requests {
    by_id: HashMap<RequestId, RemoteAccountId>,
    order: VecDeque<(RequestId, Instant)>,
}

impl Requests {
    fn insert(&mut self, id: RequestId, account: RemoteAccountId) {
        let now = Instant::now();
        while let Some(&(oldest, at)) = self.order.front() {
            if self.order.len() < MAX_REQUESTS && now.duration_since(at) < REQUEST_MEMORY {
                break;
            }
            self.order.pop_front();
            self.by_id.remove(&oldest);
        }
        self.order.push_back((id, now));
        self.by_id.insert(id, account);
    }

    fn account(&self, id: RequestId) -> Option<&RemoteAccountId> {
        self.by_id.get(&id)
    }

    fn clear(&mut self) {
        self.by_id.clear();
        self.order.clear();
    }
}

/// Remembers the message `account` follows the receipts of, for the next
/// connection.
fn follow_receipts(
    receipts: &mut HashMap<RemoteAccountId, (ChatId, String)>,
    account: &RemoteAccountId,
    watched: &Option<(ChatId, String)>,
) {
    match watched {
        Some(watched) => {
            receipts.insert(account.clone(), watched.clone());
        }
        None => {
            receipts.remove(account);
        }
    }
}

/// A flag or gate that cancels a request once set.
enum Watch {
    /// The window's flag of a call being placed or joined.
    Flag(Arc<AtomicBool>, Instant),
    /// The upload strip's gate of a file being sent.
    Gate(UploadGate, Instant),
}

/// Which blobs a notice takes the fetches of.
type BlobFilter = Box<dyn Fn(&BlobRef) -> bool>;

/// An account being caught up with after its server was reached.
struct CatchUp {
    since: Instant,
    /// The server's state for it arrived.
    replayed: bool,
}

/// The task that owns the connection.
struct Connection<D: Dial> {
    locale: Locale,
    credentials: Credentials,
    app_version: String,
    timing: Timing,
    inbox: mpsc::UnboundedReceiver<Control>,
    state: watch::Sender<ServerState>,
    accounts: HashMap<RemoteAccountId, Sink>,
    /// Each account's last `SetOnline`, sent again on every connection.
    online: HashMap<RemoteAccountId, bool>,
    /// Each account's followed message (`WatchReceipts`), asked for again on
    /// every connection.
    receipts: HashMap<RemoteAccountId, (ChatId, String)>,
    requests: Requests,
    /// The files whose download this window asked the server for. What the
    /// server says of others' is not this window's to show or copy.
    downloads: HashSet<BlobRef>,
    /// The link's own requests in flight, by id, and when each was sent.
    answers: HashMap<RequestId, (Answer, Instant)>,
    watches: Vec<(RequestId, Watch)>,
    /// Files being fetched into the accounts' caches.
    fetches: Fetches,
    /// Commands waiting for their files to upload.
    sending: Sending,
    /// Chunks the uploads read from disk.
    reads: mpsc::Receiver<ReadChunk>,
    /// Each account's last statuses, handed again once a post's file is
    /// here.
    statuses: HashMap<RemoteAccountId, Broadcast>,
    /// What the media steps decided, for [`Connection::flush`] to carry out.
    outbox: VecDeque<Effect>,
    /// Each account's replica (ADR-007).
    replication: Replication,
    /// What the replicas' threads did.
    replica_done: mpsc::UnboundedReceiver<(replication::Tag, crate::remote::replica::Done)>,
    /// The accounts this connection is catching up with, still read-only:
    /// since when, and whether their state was replayed (step 5.6).
    catching: HashMap<RemoteAccountId, CatchUp>,
    /// Which call each account is on, by this desktop's numbers.
    calls: calls::Calls,
    /// The devices and the sound of the call this computer is in.
    voice: voice::Voice,
    voice_told: mpsc::UnboundedReceiver<voice::Told>,
    /// Chunks of files waiting for room beside a call's sound.
    chunks: VecDeque<BlobChunk>,
    /// Whether this server takes a recording as a file.
    recordings: bool,
    /// What came of making files of what commands carry.
    made: mpsc::UnboundedSender<made::Made>,
    made_done: mpsc::UnboundedReceiver<made::Made>,
    /// Files made here that were sent, and what deletes each in a while.
    sent_files: HashMap<PathBuf, tokio::task::AbortHandle>,
    /// The recordings sent as files on this connection, to hand back.
    sent_voices: HashMap<RequestId, SentVoice>,
    next_request: u64,
    next_ping: u64,
    /// The dialer's link type, which `serve` takes.
    dialer: std::marker::PhantomData<fn() -> D>,
}

/// A recording sent as a file, should the server refuse it.
struct SentVoice {
    file: PathBuf,
    chat: ChatId,
    quoting: Option<crate::model::ReplyTarget>,
}

/// What this computer has to say beside what the server says: a call, or a
/// file that was made to be sent.
enum Aside {
    Made(Box<made::Made>),
    Told(voice::Told),
    Picture(u64, crate::calls::VideoTick),
    /// Nobody took the call back in time.
    GiveUp,
}

/// The next of it. Dropping the future loses nothing.
async fn aside(
    made: &mut mpsc::UnboundedReceiver<made::Made>,
    told: &mut mpsc::UnboundedReceiver<voice::Told>,
    voice: &voice::Voice,
) -> Aside {
    let given_up = async {
        match voice.gives_up() {
            Some(at) => tokio::time::sleep_until(at.into()).await,
            None => std::future::pending().await,
        }
    };
    tokio::select! {
        Some(made) = made.recv() => Aside::Made(Box::new(made)),
        Some(told) = told.recv() => Aside::Told(told),
        Ok((session, tick)) = voice.pictures.recv() => Aside::Picture(session, tick),
        () = given_up => Aside::GiveUp,
    }
}

impl<D: Dial> Connection<D> {
    fn set_state(&self, state: ServerState) {
        self.state.send_replace(state);
        // The window draws the connection's state (step 3.5).
        for sink in self.accounts.values() {
            sink.waker.wake();
        }
    }

    fn hello(&self) -> Hello {
        Hello::new(
            self.app_version.clone(),
            DeviceAuth::Device {
                device_id: self.credentials.device_id.clone(),
                key: self.credentials.key.clone(),
            },
            self.locale,
            None,
        )
    }

    async fn run(mut self, mut dial: D) {
        let mut attempt: u32 = 1;
        let mut outdated = false;
        loop {
            if !outdated {
                self.set_state(ServerState::Connecting { attempt });
            }
            let hello = self.hello();
            let dialed = {
                let dialing = dial.dial(hello);
                tokio::pin!(dialing);
                loop {
                    tokio::select! {
                        dialed = &mut dialing => break Some(dialed),
                        control = self.inbox.recv() => {
                            if !self.offline(control) {
                                break None;
                            }
                        }
                        Some((tag, done)) = self.replica_done.recv() => self.replica_offline(tag, done),
                        aside = aside(&mut self.made_done, &mut self.voice_told, &self.voice) => self.aside(aside),
                    }
                }
            };
            let Some(dialed) = dialed else {
                self.set_state(ServerState::Stopped(Stop::Closed));
                return;
            };
            let wait = match dialed {
                Ok((link, welcome)) => {
                    log::info!(
                        "connected to the server, {} accounts",
                        welcome.accounts.len()
                    );
                    attempt = 1;
                    outdated = false;
                    self.recordings = welcome.voice_uploads;
                    self.set_state(ServerState::Connected {
                        accounts: welcome.accounts,
                    });
                    match self.serve(link).await {
                        Ended::Closed => {
                            self.set_state(ServerState::Stopped(Stop::Closed));
                            return;
                        }
                        Ended::Again => continue,
                        Ended::Lost(_) => backoff(attempt, &self.timing),
                    }
                }
                Err(error) => match after_failure(&error) {
                    After::Stop(stop @ Stop::VersionMismatch { .. }) => {
                        if !outdated {
                            log::warn!("the server speaks another version: {stop:?}");
                            self.set_state(ServerState::Stopped(stop));
                            self.give_up_call(None);
                        }
                        outdated = true;
                        self.timing.backoff_max
                    }
                    After::Stop(stop) => {
                        log::warn!("the server refused this device for good: {stop:?}");
                        self.set_state(ServerState::Stopped(stop));
                        self.give_up_call(None);
                        self.stopped().await;
                        return;
                    }
                    After::Retry { at_least } => {
                        log::info!("could not reach the server: {error}");
                        backoff(attempt, &self.timing).max(at_least)
                    }
                },
            };
            if !outdated {
                self.set_state(ServerState::Waiting {
                    attempt,
                    retry_in: wait,
                });
            }
            attempt = attempt.saturating_add(1);
            let sleep = tokio::time::sleep(wait);
            tokio::pin!(sleep);
            loop {
                tokio::select! {
                    () = &mut sleep => break,
                    control = self.inbox.recv() => {
                        if matches!(control, Some(Control::Reconnect)) {
                            break;
                        }
                        if !self.offline(control) {
                            self.set_state(ServerState::Stopped(Stop::Closed));
                            return;
                        }
                    }
                    Some((tag, done)) = self.replica_done.recv() => self.replica_offline(tag, done),
                    aside = aside(&mut self.made_done, &mut self.voice_told, &self.voice) => self.aside(aside),
                }
            }
        }
    }

    /// Handles a control message while there is no connection. False once
    /// the link is closed.
    fn offline(&mut self, control: Option<Control>) -> bool {
        match control {
            None | Some(Control::Close) => false,
            Some(Control::Register {
                account,
                sink,
                replica,
            }) => {
                self.register(account, sink, replica);
                true
            }
            Some(Control::Unregister { account, sink }) => {
                self.unregister(&account, sink);
                self.settle_offline();
                true
            }
            Some(Control::SetLocale(locale)) => {
                self.locale = locale;
                true
            }
            Some(Control::Devices { account, command }) => {
                self.devices(&account, *command);
                true
            }
            Some(Control::Request { answer, .. }) => {
                answer(Err(RequestError::NotConnected));
                true
            }
            Some(Control::Reconnect) => true,
            Some(Control::Send {
                account,
                sink,
                command,
            }) => {
                self.unsent(&account, sink, *command);
                true
            }
        }
    }

    /// After a refusal for good: commands are answered, nothing is dialed,
    /// and the replicas still answer the window.
    async fn stopped(&mut self) {
        loop {
            tokio::select! {
                control = self.inbox.recv() => {
                    let Some(control) = control else {
                        return;
                    };
                    if matches!(control, Control::Reconnect) {
                        continue;
                    }
                    if !self.offline(Some(control)) {
                        return;
                    }
                }
                Some((tag, done)) = self.replica_done.recv() => self.replica_offline(tag, done),
                aside = aside(&mut self.made_done, &mut self.voice_told, &self.voice) => self.aside(aside),
            }
        }
    }

    /// What a replica's thread did while the server is out of reach: no
    /// request goes out, notices and answers reach the window, and a query
    /// the replica could not answer is dropped. A replica that opens ready
    /// to answer gives the account's state, so the window opens from it
    /// (step 5.6).
    fn replica_offline(&mut self, tag: replication::Tag, done: crate::remote::replica::Done) {
        let account = tag.0.clone();
        let opened = matches!(done, crate::remote::replica::Done::Opened(_));
        let steps = self.replication.done(tag, done, &mut self.next_request);
        self.offline_steps(steps);
        if opened && self.replication.answers(&account) {
            log::info!(
                "remote account {}: the server is out of reach; reading from the replica",
                account.0
            );
            self.replication.query(
                &account,
                crate::remote::replica::Query {
                    command: Command::ReplayState,
                    locale: self.locale,
                },
            );
        }
    }

    /// Carries out what the replicas decided with no connection.
    fn offline_steps(&mut self, steps: Vec<Step>) {
        for step in steps {
            match step {
                Step::Deliver(account, body) => self.notice(account, body),
                Step::Answered(account, events) => self.answered(account, events),
                Step::Ask(account, command) => log::debug!(
                    "remote account {}: {} not answered, the server is not connected",
                    account.0,
                    command_name(&command)
                ),
                Step::Frame(_) => {}
            }
        }
        self.settle_offline();
    }

    /// Lets each account being caught up with send once it is: its state
    /// replayed and its replica where the server is, or after
    /// [`Timing::catch_up`] whatever happened.
    fn settle_access(&mut self) {
        if self.catching.is_empty() {
            return;
        }
        let patience = self.timing.catch_up;
        let replication = &self.replication;
        let ready: Vec<RemoteAccountId> = self
            .catching
            .iter()
            .filter(|(account, catch_up)| {
                (catch_up.replayed && replication.caught_up(account))
                    || catch_up.since.elapsed() >= patience
            })
            .map(|(account, _)| account.clone())
            .collect();
        for account in ready {
            if let Some(catch_up) = self.catching.remove(&account)
                && let Some(sink) = self.accounts.get(&account)
            {
                if !catch_up.replayed || !self.replication.caught_up(&account) {
                    log::info!(
                        "remote account {}: not caught up in time; sending is on anyway",
                        account.0
                    );
                }
                sink.set_writable(true);
            }
        }
    }

    fn register(&mut self, account: RemoteAccountId, sink: Sink, replica: Option<ReplicaFiles>) {
        if self.accounts.contains_key(&account) {
            log::warn!(
                "remote account {} was attached twice; the newer one takes its events",
                account.0
            );
        }
        if let Some((path, keys, closed)) = replica {
            self.replication
                .register(account.clone(), sink.id, path, keys, closed);
        }
        self.catching.remove(&account);
        self.accounts.insert(account, sink);
    }

    fn unregister(&mut self, account: &RemoteAccountId, sink: u64) {
        if self
            .accounts
            .get(account)
            .is_some_and(|known| known.id == sink)
        {
            self.accounts.remove(account);
            self.replication.unregister(account, sink);
            self.online.remove(account);
            self.receipts.remove(account);
            self.statuses.remove(account);
            self.calls.forget(account);
            self.voice.forget(account);
            let fetches = self.fetches.cancel_where(|blob| blob.account == *account);
            let uploads = self.sending.forget(account);
            self.outbox.extend(fetches.into_iter().chain(uploads));
        }
    }

    /// A command while the server cannot be reached: nothing is queued
    /// (ADR-009), and the account is read-only (the `offline` module).
    /// Presence and the followed receipts are remembered for the next
    /// connection; a query goes to the replica; a file comes from the cache
    /// or says the server is needed; something the person sent or changed
    /// is refused with the one read-only message, and the window's own
    /// background requests are dropped quietly.
    fn unsent(&mut self, account: &RemoteAccountId, sink: u64, command: Command) {
        let Some(target) = self.accounts.get(account).filter(|known| known.id == sink) else {
            return;
        };
        let name = command_name(&command);
        // A call that goes on without a connection is ended by its media's
        // end, which the server hears.
        if matches!(command, Command::HangupCall) && self.voice.holds() == Some(account) {
            self.voice.give_up(None);
            if let Some(state) = self.calls.hung_up(account) {
                self.tell_call(account, state);
            }
            return;
        }
        match while_offline(&command) {
            Offline::Remember => match command {
                Command::SetOnline(online) => {
                    self.online.insert(account.clone(), online);
                }
                Command::WatchReceipts(watched) => {
                    follow_receipts(&mut self.receipts, account, &watched);
                }
                _ => {}
            },
            Offline::Replica if self.replication.answers(account) => {
                log::debug!(
                    "remote account {}: {name} answered by the replica, offline",
                    account.0
                );
                self.replication.query(
                    account,
                    crate::remote::replica::Query {
                        command,
                        locale: self.locale,
                    },
                );
            }
            Offline::File => {
                let Some((blob, manual)) = fetch::asked_blob(account, &command) else {
                    return;
                };
                // A copy here plays; one the cache lacks needs the server,
                // which the bubble says when a person asked for it.
                let result = match target.files.media.cached(&blob) {
                    Some(path) => Ok(path),
                    None if manual => Err(words(self.locale, Words::FileNeedsServer)),
                    None => return,
                };
                if let Some(event) = fetch::update(&blob, result) {
                    target.emit(event);
                }
            }
            Offline::Refuse => {
                log::debug!(
                    "remote account {}: {name} refused, the account is read-only",
                    account.0
                );
                let read_only = Event::Error(words(self.locale, Words::ServerReadOnly));
                // What was typed as the connection went is not lost with it.
                let command = match upload::hand_back(command, NotSent::Offline) {
                    Ok(refused) => {
                        target.emit(refused);
                        target.emit(read_only);
                        return;
                    }
                    Err(command) => *command,
                };
                target.emit(read_only);
                // The window drew the call it asked for.
                let state = match command {
                    Command::StartCall {
                        chat,
                        video,
                        generation,
                        ..
                    } => calls::not_placed(chat, video, generation, false),
                    Command::JoinCallLink {
                        video, generation, ..
                    } => calls::not_placed(String::new(), video, generation, true),
                    _ => return,
                };
                self.tell_call(account, state);
            }
            Offline::Replica | Offline::Quiet => log::debug!(
                "remote account {}: {name} not sent, the server is not connected",
                account.0
            ),
        }
    }

    /// One of the window's commands about a call's devices.
    fn devices(&mut self, account: &RemoteAccountId, command: Command) {
        if let Some((account, update)) = self.voice.command(account, command) {
            self.redraw_call(&account, update);
        }
    }

    /// Hands the window a call whose devices changed.
    fn redraw_call(&self, account: &RemoteAccountId, update: crate::calls::CallUpdate) {
        if let Some(sink) = self.accounts.get(account) {
            sink.emit(Event::Call(Box::new(update)));
        }
    }

    /// Hands the window the machine's devices, for its pickers.
    fn list_devices(&self, account: &RemoteAccountId) {
        if let Some(sink) = self.accounts.get(account) {
            sink.emit(Event::CallDevices(Box::new(self.voice.list())));
        }
    }

    /// What a call has to say with no connection: the pickers are served,
    /// and one whose media goes on is shown until it is lost too or nobody
    /// took it back in time.
    fn aside(&mut self, aside: Aside) {
        match aside {
            Aside::Told(told) => self.voice_offline(told),
            Aside::Picture(session, tick) => self.picture(session, tick),
            Aside::GiveUp => self.give_up_call(None),
            Aside::Made(made) => {
                self.made(*made);
                self.settle_offline();
            }
        }
    }

    /// Has the file made of what `command` carries, off this task.
    fn make(&mut self, account: RemoteAccountId, command: Command) {
        let Some(target) = self.accounts.get(&account) else {
            return;
        };
        let folder = target.files.media.made_folder();
        let slot = self.sending.hold(&account, &command);
        let done = self.made.clone();
        tokio::task::spawn_blocking(move || {
            let made = made::make(&folder, &command);
            let _ = done.send(made::Made {
                account,
                slot,
                original: command,
                made,
            });
        });
    }

    /// A command's file was made: it is uploaded, or the command handed back
    /// if it could not be made or the connection went meanwhile.
    fn made(&mut self, made: made::Made) {
        let made::Made {
            account,
            slot,
            original,
            made,
        } = made;
        match made {
            Some((command, path)) if self.sending.holds(slot) => {
                let effects = self.sending.start(
                    &account,
                    Some(slot),
                    command,
                    vec![path],
                    self.locale,
                    &mut self.next_request,
                );
                self.outbox.extend(effects);
            }
            made => {
                if let Some((_, path)) = &made {
                    made::remove(path);
                }
                let effects = self.sending.let_go(slot);
                self.outbox.extend(effects);
                self.refused(&account, original, NotSent::NotUploaded);
            }
        }
    }

    /// Hands a command that was not sent back to the window.
    fn refused(&self, account: &RemoteAccountId, command: Command, reason: NotSent) {
        let Some(sink) = self.accounts.get(account) else {
            return;
        };
        sink.emit(match upload::hand_back(command, reason) {
            // Pixels that are no picture would be none in the composer.
            Ok(Event::SendRefused {
                unsent:
                    Unsent::Image {
                        width,
                        height,
                        rgba,
                        ..
                    },
                ..
            }) if u64::from(width) * u64::from(height) * 4 != rgba.len() as u64 => {
                Event::Error(words(self.locale, Words::UploadFailed))
            }
            Ok(event) => event,
            Err(_) => Event::Error(words(self.locale, Words::UploadFailed)),
        });
    }

    /// Files made here went out: each is deleted once the server had time to
    /// refuse the send.
    fn sent(&mut self, uploads: &HashMap<PathBuf, UploadId>) {
        self.sent_files
            .retain(|_, deleting| !deleting.is_finished());
        for path in uploads.keys().filter(|path| made::is_made(path)) {
            let file = path.clone();
            let deleting = tokio::spawn(async move {
                tokio::time::sleep(made::KEEP).await;
                made::remove(&file);
            });
            self.sent_files
                .insert(path.clone(), deleting.abort_handle());
        }
    }

    /// Puts back what a refusal names but does not carry: a recording's
    /// samples. A picture's file stays, since the composer has it again.
    fn take_back(&mut self, id: Option<RequestId>, body: &mut ReplyBody) {
        let voice = id.and_then(|id| self.sent_voices.remove(&id));
        match body {
            ReplyBody::SendRefused {
                unsent: super::wire::Unsent::Files { uploads, .. },
                ..
            } => {
                for upload in uploads {
                    let path = self
                        .accounts
                        .values()
                        .find_map(|sink| sink.files.uploads.path_of(*upload));
                    if let Some(deleting) = path.and_then(|path| self.sent_files.remove(&path)) {
                        deleting.abort();
                    }
                }
            }
            ReplyBody::SendRefused {
                unsent: super::wire::Unsent::Voice(samples),
                ..
            } => {
                if let Some(voice) = voice {
                    *samples = recording::read(&voice.file).unwrap_or_default();
                    made::remove(&voice.file);
                }
            }
            ReplyBody::Failed(_) => {
                if let Some(voice) = voice {
                    *body = ReplyBody::SendRefused {
                        chat: voice.chat,
                        quoting: voice.quoting,
                        unsent: super::wire::Unsent::Voice(
                            recording::read(&voice.file).unwrap_or_default(),
                        ),
                        reason: NotSent::NotUploaded,
                    };
                    made::remove(&voice.file);
                }
            }
            _ => {}
        }
    }

    fn voice_offline(&mut self, told: voice::Told) {
        match told {
            voice::Told::Listed { account, list } => {
                self.voice.listed(list);
                self.list_devices(&account);
            }
            voice::Told::NoUdp { server } => self.voice.without_udp(server),
            voice::Told::Tile {
                session,
                sender,
                id,
            } => self.voice.tile(session, sender, id),
            voice::Told::Over { session } => {
                if self.voice.holds().is_some()
                    && let Some(account) = self.voice.ended(session)
                {
                    self.cut_call(&account);
                }
            }
            voice::Told::Lost { session } => {
                if let Some(account) = self.voice.ended(session) {
                    self.cut_call(&account);
                }
            }
            // Its command went with the connection.
            voice::Told::Ready { .. } => {}
        }
    }

    /// Hands the window a picture of a call.
    fn picture(&mut self, session: u64, tick: crate::calls::VideoTick) {
        if let Some((account, event)) = self.voice.picture(session, tick)
            && let Some(sink) = self.accounts.get(&account)
        {
            sink.emit(event);
        }
    }

    /// The call that went on without a connection is over, with `id` only
    /// if that asked for it back.
    fn give_up_call(&mut self, id: Option<RequestId>) {
        if let Some(account) = self.voice.give_up(id) {
            log::info!("a call ended: it was not taken back in time");
            self.cut_call(&account);
        }
    }

    /// Ends the call the window shows on `account`.
    fn cut_call(&mut self, account: &RemoteAccountId) {
        if let Some(state) = self.calls.cut(account) {
            self.tell_call(account, state);
        }
    }

    /// What a call's devices or its sound have to say.
    async fn voice_told(
        &mut self,
        link: &mut D::Link,
        told: voice::Told,
    ) -> Result<(), TransportError> {
        match told {
            voice::Told::Ready {
                session,
                list,
                devices,
            } => {
                let Some(waiting) = self.voice.ready(session, list, devices) else {
                    return Ok(());
                };
                let voice::Waiting {
                    account,
                    command,
                    devices,
                } = waiting;
                self.list_devices(&account);
                let given_up = matches!(
                    &command,
                    Command::StartCall { cancel, .. } | Command::JoinCallLink { cancel, .. }
                        if cancel.load(Ordering::SeqCst)
                );
                if let Err(missing) = devices {
                    log::warn!("a call was not taken: this computer has no {missing}");
                    let said = no_device(self.locale, &command, missing);
                    if let Some(sink) = self.accounts.get(&account) {
                        sink.emit(Event::Error(said));
                    }
                }
                if devices.is_err() || given_up {
                    self.voice.forget(&account);
                    if let Some(state) = voice::not_placed(&command) {
                        self.tell_call(&account, state);
                    }
                    return Ok(());
                }
                let id = RequestId(self.next_request);
                self.convert_and_send(link, account, command, HashMap::new())
                    .await?;
                self.voice.sent(id);
                Ok(())
            }
            voice::Told::Lost { session } => {
                let Some(account) = self.voice.ended(session) else {
                    return Ok(());
                };
                log::warn!("a call ended: the server's sound is gone");
                let hang_up = Command::HangupCall;
                self.convert_and_send(link, account.clone(), hang_up, HashMap::new())
                    .await?;
                self.cut_call(&account);
                Ok(())
            }
            told => {
                self.voice_offline(told);
                Ok(())
            }
        }
    }

    /// Hands the window the state of a call that this desktop decided.
    fn tell_call(&mut self, account: &RemoteAccountId, state: CallState) {
        let Some(sink) = self.accounts.get_mut(account) else {
            return;
        };
        let body = Broadcast::Call(Box::new(state));
        if let Ok(converted) = event_from_broadcast(body, &mut sink.files.client(account)) {
            sink.emit(converted.value);
        }
    }

    async fn serve(&mut self, mut link: D::Link) -> Ended {
        let ended = self.serving(&mut link).await;
        if let Ended::Lost(error) = &ended {
            match link.fault() {
                Some(kind) => log::info!("lost the connection to the server: {error} ({kind})"),
                None => log::info!("lost the connection to the server: {error}"),
            }
        }
        // Read-only from this moment: nothing more can be sent (ADR-009).
        self.catching.clear();
        for sink in self.accounts.values() {
            sink.set_writable(false);
        }
        link.close().await;
        self.requests.clear();
        self.watches.clear();
        self.sent_voices.clear();
        // Fetches start again on the next connection; uploads do not
        // (ADR-009), and what they were sending is handed back.
        self.fetches.lost();
        let lost = self.sending.lost(self.locale);
        self.outbox.extend(lost);
        self.settle_offline();
        for step in self.replication.lost() {
            match step {
                Step::Deliver(account, body) => self.notice(account, body),
                Step::Answered(account, events) => self.answered(account, events),
                Step::Frame(_) | Step::Ask(..) => {}
            }
        }
        for (_, (answer, _)) in self.answers.drain() {
            answer(Err(RequestError::NotConnected));
        }
        self.chunks.clear();
        // A call that still waited for its devices is not asked for.
        let waited = self.voice.lost();
        if matches!(ended, Ended::Closed) {
            self.voice.give_up(None);
        }
        // The server hangs up a call of this desktop's, and nothing more is
        // heard of any, except one whose media goes on.
        for (account, state) in self.calls.lost(self.voice.holds()) {
            self.tell_call(&account, state);
        }
        if let Some((account, command)) = waited
            && let Some(state) = voice::not_placed(&command)
        {
            self.tell_call(&account, state);
        }
        ended
    }

    /// Asks for the call back that went on without a connection, before the
    /// server is asked for its state, which then has it.
    async fn rejoin(&mut self, link: &mut D::Link) -> Result<(), TransportError> {
        let id = RequestId(self.next_request);
        let Some((account, stream)) = self.voice.back(id) else {
            return Ok(());
        };
        self.next_request += 1;
        self.requests.insert(id, account.clone());
        send_frame(
            link,
            Frame::Request(Request {
                id,
                account: Some(account),
                body: RequestBody::Rejoin(Rejoin { stream }),
            }),
        )
        .await
    }

    async fn serving(&mut self, link: &mut D::Link) -> Ended {
        if let Err(error) = self.rejoin(link).await {
            return Ended::Lost(error);
        }
        let replay: Vec<RemoteAccountId> = self
            .online
            .iter()
            .filter(|(account, online)| **online && self.accounts.contains_key(*account))
            .map(|(account, _)| account.clone())
            .collect();
        for account in replay {
            let sink = self.accounts[&account].id;
            if let Err(error) = self
                .send_command(link, account, sink, Command::SetOnline(true))
                .await
            {
                return Ended::Lost(error);
            }
        }
        let followed: Vec<(RemoteAccountId, (ChatId, String))> = self
            .receipts
            .iter()
            .filter(|(account, _)| self.accounts.contains_key(*account))
            .map(|(account, watched)| (account.clone(), watched.clone()))
            .collect();
        for (account, watched) in followed {
            let sink = self.accounts[&account].id;
            let command = Command::WatchReceipts(Some(watched));
            if let Err(error) = self.send_command(link, account, sink, command).await {
                return Ended::Lost(error);
            }
        }
        // Whatever changed while away, each account starts again from the
        // server's state, asked for this connection alone.
        let attached: Vec<(RemoteAccountId, u64)> = self
            .accounts
            .iter()
            .map(|(account, sink)| (account.clone(), sink.id))
            .collect();
        for (account, sink) in attached {
            self.catch_up(&account);
            if let Err(error) = self
                .send_command(link, account, sink, Command::ReplayState)
                .await
            {
                return Ended::Lost(error);
            }
        }
        // Fetches cut short by the last connection start again.
        if let Err(error) = self.flush(link).await {
            return Ended::Lost(error);
        }
        // Each replica asks what it lacks.
        let steps = self.replication.connected(&mut self.next_request);
        if let Err(error) = self.steps(link, steps).await {
            return Ended::Lost(error);
        }
        let mut heartbeat = tokio::time::interval(self.timing.heartbeat);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let mut watching = tokio::time::interval(self.timing.watch_tick);
        watching.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut heard = Instant::now();
        let media = self.voice.queue.clone();
        loop {
            self.settle_access();
            tokio::select! {
                received = link.receive() => match received {
                    Ok(message) => {
                        heard = Instant::now();
                        if let Err(error) = self.receive(link, message).await {
                            return Ended::Lost(error);
                        }
                    }
                    Err(error) => {
                        return Ended::Lost(error);
                    }
                },
                control = self.inbox.recv() => match control {
                    None | Some(Control::Close) => return Ended::Closed,
                    Some(Control::Reconnect) => return Ended::Again,
                    Some(Control::Register { account, sink, replica }) => {
                        let id = sink.id;
                        self.register(account.clone(), sink, replica);
                        self.catch_up(&account);
                        if let Err(error) = self.send_command(link, account, id, Command::ReplayState).await {
                            return Ended::Lost(error);
                        }
                    }
                    Some(Control::Unregister { account, sink }) => {
                        self.unregister(&account, sink);
                        if let Err(error) = self.flush(link).await {
                            return Ended::Lost(error);
                        }
                    }
                    Some(Control::SetLocale(locale)) => self.locale = locale,
                    Some(Control::Devices { account, command }) => self.devices(&account, *command),
                    Some(Control::Request { account, action, answer }) => {
                        if let Err(error) = self.send_own(link, account, action, answer).await {
                            return Ended::Lost(error);
                        }
                    }
                    Some(Control::Send { account, sink, command }) => {
                        if let Err(error) = self.send_command(link, account, sink, *command).await {
                            return Ended::Lost(error);
                        }
                    }
                },
                packet = media.next() => {
                    if let Err(error) = link.send(Message::Media(packet)).await {
                        return Ended::Lost(error);
                    }
                }
                () = media.chunk_room(), if !self.chunks.is_empty() => {
                    if let Some(chunk) = self.chunks.pop_front() {
                        media.chunk_sent(chunk.bytes.len());
                        if let Err(error) = link.send(Message::Blob(chunk)).await {
                            return Ended::Lost(error);
                        }
                    }
                }
                aside = aside(&mut self.made_done, &mut self.voice_told, &self.voice) => match aside {
                    Aside::Told(told) => {
                        if let Err(error) = self.voice_told(link, told).await {
                            return Ended::Lost(error);
                        }
                    }
                    Aside::Made(made) => {
                        self.made(*made);
                        if let Err(error) = self.flush(link).await {
                            return Ended::Lost(error);
                        }
                    }
                    aside => self.aside(aside),
                },
                _ = heartbeat.tick() => {
                    // A part of a long message is a sign of the server too.
                    let heard = link.heard().map_or(heard, |part| part.max(heard));
                    if heard.elapsed() >= self.timing.idle {
                        return Ended::Lost(TransportError::Idle);
                    }
                    let seq = self.next_ping;
                    self.next_ping += 1;
                    if let Err(error) = send_frame(link, Frame::Ping(Ping { seq })).await {
                        return Ended::Lost(error);
                    }
                }
                Some(read) = self.reads.recv(), if self.chunks.is_empty() => {
                    let effects = self.sending.read_done(read, self.locale);
                    self.outbox.extend(effects);
                    if let Err(error) = self.flush(link).await {
                        return Ended::Lost(error);
                    }
                }
                Some((tag, done)) = self.replica_done.recv() => {
                    let steps = self.replication.done(tag, done, &mut self.next_request);
                    if let Err(error) = self.steps(link, steps).await {
                        return Ended::Lost(error);
                    }
                }
                _ = watching.tick(), if !self.watches.is_empty()
                    || !self.catching.is_empty()
                    || self.sending.is_active()
                    || self.fetches.is_waiting()
                    || self.replication.is_waiting()
                    || self.voice.is_active() => {
                    if let Some((account, update)) = self.voice.tick() {
                        self.redraw_call(&account, update);
                    }
                    if let Err(error) = self.cancel_watched(link).await {
                        return Ended::Lost(error);
                    }
                    let steps = self.replication.tick(&mut self.next_request);
                    if let Err(error) = self.steps(link, steps).await {
                        return Ended::Lost(error);
                    }
                    let cancelled = self.sending.watch(self.locale);
                    self.outbox.extend(cancelled);
                    if let Err(error) = self.flush(link).await {
                        return Ended::Lost(error);
                    }
                }
            }
        }
    }

    /// Starts catching up with `account` on this connection: read-only
    /// until [`Self::settle_access`] lets it send.
    fn catch_up(&mut self, account: &RemoteAccountId) {
        if let Some(sink) = self.accounts.get(account) {
            sink.set_writable(false);
            self.catching.insert(
                account.clone(),
                CatchUp {
                    since: Instant::now(),
                    replayed: false,
                },
            );
        }
    }

    /// Sends one of an account's commands: a file the window asks for that
    /// the server holds is fetched instead, and a command that sends files
    /// waits for their uploads.
    async fn send_command(
        &mut self,
        link: &mut D::Link,
        account: RemoteAccountId,
        sink: u64,
        command: Command,
    ) -> Result<(), TransportError> {
        let locale = self.locale;
        let Some(target) = self.accounts.get(&account).filter(|known| known.id == sink) else {
            return Ok(());
        };
        if let Command::SetOnline(online) = command {
            self.online.insert(account.clone(), online);
        }
        if let Command::WatchReceipts(watched) = &command {
            follow_receipts(&mut self.receipts, &account, watched);
        }
        if command_class(&command) == CommandClass::Query && self.replication.answers(&account) {
            return self.ask_replica(link, account, command).await;
        }
        if let Some((blob, manual)) = fetch::asked_blob(&account, &command) {
            if let Some(path) = target.files.media.cached(&blob) {
                if let Some(event) = fetch::update(&blob, Ok(path)) {
                    target.emit(event);
                }
                return Ok(());
            }
            if self.fetches.is_wanted(&blob) || self.fetches.is_held(&blob) {
                let media = target.files.media.clone();
                self.fetches.asked(&account, &media, blob, manual);
                return self.flush(link).await;
            }
        }
        self.voice.person(&account, &command);
        if matches!(command, Command::HangupCall | Command::DeclineCall) {
            let sent = self
                .convert_and_send(link, account.clone(), command, HashMap::new())
                .await;
            self.voice.hung_up(&account);
            return sent;
        }
        // A call opens this computer's microphone and speaker first.
        if let Some((call, video)) = voice::call_of(&command, self.calls.shown(&account)) {
            self.voice.open(account, call, video, command);
            return Ok(());
        }
        match made::plan(&command, self.recordings) {
            made::Plan::AsItIs => {}
            made::Plan::File => {
                self.make(account, command);
                return Ok(());
            }
            made::Plan::ServerTooOld => {
                log::info!("a long recording was not sent: the server takes none as a file");
                self.refused(&account, command, NotSent::NotUploaded);
                if let Some(target) = self.accounts.get(&account) {
                    target.emit(Event::Error(words(locale, Words::ServerOlder)));
                }
                return Ok(());
            }
        }
        let Some(target) = self.accounts.get(&account) else {
            return Ok(());
        };
        let paths = upload::files_to_upload(&command, &target.files.media);
        if !paths.is_empty() {
            let effects = self.sending.start(
                &account,
                None,
                command,
                paths,
                locale,
                &mut self.next_request,
            );
            self.outbox.extend(effects);
            return self.flush(link).await;
        }
        self.convert_and_send(link, account, command, HashMap::new())
            .await
    }

    /// Hands a query to the account's replica (step 5.5). A chat's newest
    /// page also opens the chat on the server: what that asks of WhatsApp
    /// (a group's details, a person's presence) goes as an action.
    async fn ask_replica(
        &mut self,
        link: &mut D::Link,
        account: RemoteAccountId,
        command: Command,
    ) -> Result<(), TransportError> {
        let opened = match &command {
            Command::LoadChat { chat, before: None } => Some(chat.clone()),
            _ => None,
        };
        log::debug!(
            "remote account {}: {} answered by the replica",
            account.0,
            command_name(&command)
        );
        self.replication.query(
            &account,
            crate::remote::replica::Query {
                command,
                locale: self.locale,
            },
        );
        match opened {
            Some(chat) => {
                self.convert_and_send(link, account, Command::ChatOpened(chat), HashMap::new())
                    .await
            }
            None => Ok(()),
        }
    }

    /// Hands the window the events its replica answered a query with, each
    /// with this computer's copies of the files its rows name; a file the
    /// server is known to hold and the cache lacks is fetched as for a
    /// server's reply.
    fn answered(&mut self, account: RemoteAccountId, events: Vec<Event>) {
        // The state a replica gave while the server was out of reach is
        // older than the server's, which a connection asks for.
        if self.replication.is_online()
            && events
                .iter()
                .any(|event| matches!(event, Event::StateReplay(_)))
        {
            return;
        }
        let fetches = &self.fetches;
        let Some(sink) = self.accounts.get_mut(&account) else {
            return;
        };
        let media = sink.files.media.clone();
        let mut rows = Vec::new();
        for mut event in events {
            let files = sink.files.client(&account);
            let wiring =
                super::convert::rows::fill_local(&mut event, &files, &|blob| fetches.is_held(blob));
            sink.emit(event);
            rows.extend(wiring);
        }
        self.wire_rows(&account, &media, rows);
    }

    /// Converts a command, its files named by `uploads`, and sends it.
    async fn convert_and_send(
        &mut self,
        link: &mut D::Link,
        account: RemoteAccountId,
        command: Command,
        uploads: HashMap<PathBuf, UploadId>,
    ) -> Result<(), TransportError> {
        let locale = self.locale;
        let Some(target) = self.accounts.get_mut(&account) else {
            return Ok(());
        };
        let name = command_name(&command);
        if let Some((blob, _)) = fetch::asked_blob(&account, &command) {
            if self.downloads.len() >= MAX_DOWNLOADS {
                self.downloads.clear();
            }
            self.downloads.insert(blob);
        }
        let recorded = match &command {
            Command::SendVoice { chat, quoting, .. } => {
                uploads.iter().next().map(|(file, upload)| {
                    let voice = SentVoice {
                        file: file.clone(),
                        chat: chat.clone(),
                        quoting: quoting.clone(),
                    };
                    (*upload, voice)
                })
            }
            _ => None,
        };
        target.files.uploads.prepare(uploads);
        let converted = request_body(command, &mut target.files.client(&account));
        target.files.uploads.settle();
        let mut converted = match converted {
            Ok(converted) => converted,
            Err(error) => {
                log::debug!("remote account {}: {error}", account.0);
                if matches!(
                    error,
                    ConvertError::Unmapped { .. } | ConvertError::UnknownUpload { .. }
                ) {
                    target.emit(Event::Error(local::not_yet(locale)));
                }
                return Ok(());
            }
        };
        let id = RequestId(self.next_request);
        self.next_request += 1;
        for wiring in converted.wiring {
            if let Wiring::CancelFlag { flag, .. } = wiring {
                self.watch(id, Watch::Flag(flag, Instant::now()));
            }
        }
        log::debug!("remote account {}: request {} {name}", account.0, id.0);
        self.requests.insert(id, account.clone());
        self.calls.sending(&account, id, &mut converted.value);
        if let Some((upload, voice)) = recorded {
            if let RequestBody::Action(Action::SendVoice { upload: named, .. }) =
                &mut converted.value
            {
                let bytes = std::fs::metadata(&voice.file).map_or(0, |file| file.len());
                *named = Some(VoiceUpload {
                    upload,
                    samples: bytes / 2,
                });
            }
            self.sent_voices.insert(id, voice);
        }
        let frame = Frame::Request(Request {
            id,
            account: Some(account.clone()),
            body: converted.value,
        });
        match codec::encode_frame(&frame) {
            Ok(bytes) => link.send_encoded(bytes).await,
            Err(error) => {
                // This send is refused; the connection is as good as before.
                log::warn!("remote account {}: {name} was not sent: {error}", account.0);
                if let Some(state) = self.calls.refused(&account, id) {
                    self.tell_call(&account, state);
                }
                if let (Some(sink), Frame::Request(request)) = (self.accounts.get(&account), frame)
                {
                    sink.emit(too_large(self.locale, request.body));
                }
                Ok(())
            }
        }
    }

    /// Carries out what the media steps decided, then starts the fetches
    /// that may start.
    async fn flush(&mut self, link: &mut D::Link) -> Result<(), TransportError> {
        loop {
            while let Some(effect) = self.outbox.pop_front() {
                match effect {
                    Effect::Frame(frame) => send_frame(link, frame).await?,
                    // Beside a call they go when there is room.
                    Effect::Blob(chunk)
                        if self.voice.queue.is_used() || !self.chunks.is_empty() =>
                    {
                        self.chunks.extend(split(chunk, CHUNK));
                    }
                    Effect::Blob(chunk) => link.send(Message::Blob(chunk)).await?,
                    Effect::Ask(account, command) => {
                        self.convert_and_send(link, account, command, HashMap::new())
                            .await?;
                    }
                    Effect::Send {
                        account,
                        command,
                        uploads,
                    } => {
                        self.sent(&uploads);
                        self.convert_and_send(link, account, *command, uploads)
                            .await?;
                    }
                    effect => self.settle(effect),
                }
            }
            let started = self.fetches.pump(&mut self.next_request);
            if started.is_empty() {
                return Ok(());
            }
            self.outbox.extend(started);
        }
    }

    /// Carries out what needs no connection; what does is dropped, since
    /// there is none.
    fn settle_offline(&mut self) {
        while let Some(effect) = self.outbox.pop_front() {
            self.settle(effect);
        }
    }

    /// Carries out one effect that needs no connection.
    fn settle(&mut self, effect: Effect) {
        match effect {
            Effect::Emit(account, event) => {
                if let Some(sink) = self.accounts.get(&account) {
                    sink.emit(event);
                }
            }
            Effect::Failed(account, blob, failure) => {
                log::debug!("remote account {}: a fetch failed: {failure:?}", account.0);
                let text = words(self.locale, Words::FetchFailed);
                if let (Some(sink), Some(event)) =
                    (self.accounts.get(&account), fetch::update(&blob, Err(text)))
                {
                    sink.emit(event);
                }
            }
            Effect::Deliver {
                account,
                parked,
                failed,
            } => {
                let text = words(self.locale, Words::FetchFailed);
                match parked {
                    Parked::Broadcast(body) => {
                        if let Some(body) = fetch::without(body, &failed, &text) {
                            self.notice(account, body);
                        }
                    }
                    Parked::Reply(body) => {
                        self.reply(None, account, fetch::reply_without(body, &failed, &text));
                    }
                }
            }
            Effect::Statuses(account) => {
                if let Some(body) = self.statuses.get(&account).cloned() {
                    self.notice(account, body);
                }
            }
            Effect::Frame(_) | Effect::Blob(_) | Effect::Ask(..) | Effect::Send { .. } => {}
        }
    }

    /// Delivers a notice to its account. One that names files the cache
    /// lacks waits for them; a row's file the server holds is fetched
    /// after, or when asked.
    fn notice(&mut self, account: RemoteAccountId, mut body: Broadcast) {
        let mut call: Option<CallName> = None;
        match &mut body {
            Broadcast::Call(state) => {
                call = Some(state.call);
                if !state.phase.is_live() {
                    self.voice.over(&account, state.call);
                }
                if !self.calls.heard(&account, state, false) {
                    return;
                }
            }
            Broadcast::PhoneOnlyCall(state) => {
                self.calls.heard(&account, state, true);
            }
            _ => {}
        }
        if self.is_others_download(&account, &body) {
            return;
        }
        // A message or chat gone takes its fetches with it.
        let gone: Option<BlobFilter> = match &body {
            Broadcast::MessageDeleted { chat, id } => {
                let (account, chat, id) = (account.clone(), chat.clone(), id.clone());
                Some(Box::new(move |blob: &BlobRef| {
                    blob.account == account
                        && blob.chat.as_deref() == Some(chat.as_str())
                        && blob.id == id
                }))
            }
            Broadcast::ChatRemoved { chat } => {
                let (account, chat) = (account.clone(), chat.clone());
                Some(Box::new(move |blob: &BlobRef| {
                    blob.account == account && blob.chat.as_deref() == Some(chat.as_str())
                }))
            }
            _ => None,
        };
        if let Some(gone) = gone {
            let cancels = self.fetches.cancel_where(gone);
            self.outbox.extend(cancels);
        }
        let keep = matches!(
            body,
            Broadcast::Avatar { .. }
                | Broadcast::Media { .. }
                | Broadcast::Motion { .. }
                | Broadcast::Stickers { .. }
                | Broadcast::Statuses(_)
        )
        .then(|| body.clone());
        let Some(sink) = self.accounts.get_mut(&account) else {
            return;
        };
        let media = sink.files.media.clone();
        match event_from_broadcast(body, &mut sink.files.client(&account)) {
            Ok(mut converted) => {
                if let (Some(call), Event::Call(update)) = (call, &mut converted.value) {
                    self.voice.dress(&account, call, update);
                }
                sink.emit(converted.value);
                match keep {
                    Some(statuses @ Broadcast::Statuses(_)) => {
                        self.statuses.insert(account.clone(), statuses);
                    }
                    // A picture taken from the cache is checked against the
                    // server's, which may be newer.
                    Some(Broadcast::Avatar {
                        blob: Some(blob), ..
                    }) => self.fetches.revalidate(&account, &media, &blob),
                    _ => {}
                }
                self.wire_rows(&account, &media, converted.wiring);
            }
            Err(ConvertError::NotCached { blobs, .. }) => {
                if let Some(body) = keep {
                    self.fetches
                        .park(&account, &media, Parked::Broadcast(body), blobs);
                }
            }
            Err(error) => log::debug!("remote account {}: {error}", account.0),
        }
    }

    /// Whether `body` tells of a download that this window did not ask for:
    /// another desktop did. Of a file that came it is remembered that the
    /// server has it, so a click here brings it without WhatsApp; the window
    /// asks by itself for what it shows by itself. A copy that is here
    /// already is this window's to hear of.
    fn is_others_download(&mut self, account: &RemoteAccountId, body: &Broadcast) -> bool {
        let named = |kind, chat: &ChatId, message: &String| BlobRef {
            account: account.clone(),
            chat: Some(chat.clone()),
            id: message.clone(),
            kind,
        };
        let (blob, held) = match body {
            Broadcast::DownloadProgress { chat, message, .. } => {
                return !self.downloads.iter().any(|blob| {
                    blob.account == *account
                        && blob.id == *message
                        && blob.chat.as_ref() == Some(chat)
                });
            }
            Broadcast::Media {
                card,
                chat,
                message,
                result,
            } => {
                let kind = card.map_or(BlobKind::Attachment, |card| BlobKind::CardImage { card });
                (named(kind, chat, message), result.is_ok())
            }
            Broadcast::Motion {
                chat,
                message,
                result,
            } => (named(BlobKind::MotionClip, chat, message), result.is_ok()),
            _ => return false,
        };
        let Some(sink) = self.accounts.get(account) else {
            return false;
        };
        let here = held && sink.files.media.cached(&blob).is_some();
        if here || !held {
            // The last there is to hear of it.
            return !self.downloads.remove(&blob) && !here;
        }
        if self.downloads.contains(&blob) {
            return false;
        }
        let media = sink.files.media.clone();
        self.fetches.row(account, &media, blob, false);
        true
    }

    /// Fetches, or remembers, the files rows named that the cache lacks, and
    /// holds back the parts of a replay that wait for theirs.
    fn wire_rows(&mut self, account: &RemoteAccountId, media: &ClientMedia, wiring: Vec<Wiring>) {
        for wiring in wiring {
            match wiring {
                Wiring::RowBlob { blob, copying } => {
                    let automatic = match copying {
                        Copying::Asked => false,
                        Copying::Always => true,
                        Copying::Automatic => self
                            .accounts
                            .get(account)
                            .is_some_and(|sink| sink.copies.load(Ordering::Relaxed)),
                    };
                    self.fetches.row(account, media, blob, automatic);
                }
                Wiring::Waiting { body, blobs } => {
                    self.fetches
                        .park(account, media, Parked::Broadcast(*body), blobs);
                }
                Wiring::CancelFlag { .. } | Wiring::UploadGate { .. } => {}
            }
        }
    }

    /// Sends a request of the link itself, remembering who hears its
    /// answer. Answers waited on too long are given up first.
    async fn send_own(
        &mut self,
        link: &mut D::Link,
        account: Option<RemoteAccountId>,
        action: Action,
        answer: Answer,
    ) -> Result<(), TransportError> {
        let expired: Vec<RequestId> = self
            .answers
            .iter()
            .filter(|(_, (_, at))| at.elapsed() >= REQUEST_MEMORY)
            .map(|(id, _)| *id)
            .collect();
        for id in expired {
            if let Some((answer, _)) = self.answers.remove(&id) {
                answer(Err(RequestError::NotConnected));
            }
        }
        let id = RequestId(self.next_request);
        self.next_request += 1;
        log::debug!("link request {}", id.0);
        let frame = Frame::Request(Request {
            id,
            account,
            body: RequestBody::Action(action),
        });
        match codec::encode_frame(&frame) {
            Ok(bytes) => {
                self.answers.insert(id, (answer, Instant::now()));
                link.send_encoded(bytes).await
            }
            Err(error) => {
                log::warn!("link request {} was not sent: {error}", id.0);
                answer(Err(RequestError::Failed(RequestFailure::TooLarge)));
                Ok(())
            }
        }
    }

    fn watch(&mut self, id: RequestId, watch: Watch) {
        if self.watches.len() >= MAX_WATCHES {
            self.watches.remove(0);
        }
        self.watches.push((id, watch));
    }

    /// Sends a `Cancel` for each request whose flag or gate was set, and
    /// forgets the ones that cannot be set any more.
    async fn cancel_watched(&mut self, link: &mut D::Link) -> Result<(), TransportError> {
        let mut cancels = Vec::new();
        self.watches.retain(|(id, watch)| match watch {
            Watch::Flag(flag, since) => {
                if flag.load(Ordering::SeqCst) {
                    cancels.push(*id);
                    false
                } else {
                    since.elapsed() < REQUEST_MEMORY
                }
            }
            Watch::Gate(gate, since) => {
                if gate.is_cancelled() {
                    cancels.push(*id);
                    false
                } else {
                    since.elapsed() < REQUEST_MEMORY
                }
            }
        });
        for id in cancels {
            send_frame(link, Frame::Cancel(Cancel { id })).await?;
        }
        Ok(())
    }

    /// Handles one message from the server.
    async fn receive(
        &mut self,
        link: &mut D::Link,
        message: Message,
    ) -> Result<(), TransportError> {
        let frame = match message {
            Message::Frame { frame, .. } => frame,
            Message::Blob(chunk) => {
                if let Some(steps) = self.replication.chunk(&chunk) {
                    return self.steps(link, steps).await;
                }
                let effects = self.fetches.chunk(chunk);
                self.outbox.extend(effects);
                return self.flush(link).await;
            }
            Message::Media(packet) => {
                if !self.voice.queue.heard(&packet) {
                    self.voice.packet(packet);
                }
                return Ok(());
            }
        };
        match frame {
            Frame::Notice(Notice {
                account,
                after_change,
                body,
            }) => {
                let steps =
                    self.replication
                        .notice(account, after_change, body, &mut self.next_request);
                return self.steps(link, steps).await;
            }
            Frame::Changed(changed) => {
                let steps = self.replication.changed(
                    &changed.account,
                    changed.last,
                    &mut self.next_request,
                );
                return self.steps(link, steps).await;
            }
            Frame::Reply(Reply { id, body }) => {
                if let Some(steps) = self.replication.reply(id, &body, &mut self.next_request) {
                    return self.steps(link, steps).await;
                } else if let Some(effects) = self.fetches.reply(id, &body) {
                    self.outbox.extend(effects);
                } else if let Some(effects) = self.sending.reply(id, &body, self.locale) {
                    self.outbox.extend(effects);
                } else if let Some((answer, _)) = self.answers.remove(&id) {
                    answer(match body {
                        ReplyBody::Failed(failure) => Err(RequestError::Failed(failure)),
                        body => Ok(body),
                    });
                } else if let Some(account) = self.requests.account(id).cloned() {
                    self.reply(Some(id), account, body);
                }
            }
            Frame::CallMedia(media) => self.voice.begin(media, link.peer()),
            Frame::Unrequested(Unrequested { account, body }) => self.reply(None, account, body),
            Frame::Ping(Ping { seq }) => send_frame(link, Frame::Pong(Pong { seq })).await?,
            Frame::Pong(_) => {}
            Frame::Error(error) => log::warn!("the server did not take a frame: {error:?}"),
            Frame::Hello(_)
            | Frame::Welcome(_)
            | Frame::Refused(_)
            | Frame::Request(_)
            | Frame::Cancel(_) => log::warn!("the server sent a frame out of turn"),
        }
        self.flush(link).await
    }

    /// Carries out what the replicas decided: frames go out, notices on to
    /// their accounts; then whatever that queued.
    async fn steps(&mut self, link: &mut D::Link, steps: Vec<Step>) -> Result<(), TransportError> {
        for step in steps {
            match step {
                Step::Frame(frame) => send_frame(link, frame).await?,
                Step::Deliver(account, body) => self.notice(account, body),
                Step::Answered(account, events) => self.answered(account, events),
                Step::Ask(account, command) => {
                    self.convert_and_send(link, account, command, HashMap::new())
                        .await?;
                }
            }
        }
        self.flush(link).await
    }

    /// Delivers a reply, or one raised with no request, to its account. One
    /// that names files the cache lacks waits for them.
    fn reply(&mut self, id: Option<RequestId>, account: RemoteAccountId, mut body: ReplyBody) {
        let locale = self.locale;
        self.take_back(id, &mut body);
        if let ReplyBody::StateReplay(bodies) = &mut body {
            for body in bodies {
                if let Broadcast::Call(state) = body {
                    self.calls.heard(&account, state, false);
                }
            }
        }
        if matches!(body, ReplyBody::Failed(_))
            && let Some(id) = id
        {
            self.voice.refused(id);
            self.give_up_call(Some(id));
            if let Some(state) = self.calls.refused(&account, id) {
                self.tell_call(&account, state);
            }
        }
        if matches!(body, ReplyBody::Rejoined) {
            self.voice.settled();
        }
        if matches!(body, ReplyBody::StateReplay(_))
            && let Some(catch_up) = self.catching.get_mut(&account)
        {
            // Before the window hears it, so a replica already where the
            // server is never shows an account that cannot send yet.
            catch_up.replayed = true;
            self.settle_access();
        }
        let Some(sink) = self.accounts.get_mut(&account) else {
            return;
        };
        match body {
            ReplyBody::Failed(failure) => {
                log::debug!(
                    "remote account {}: a request failed: {failure:?}",
                    account.0
                );
                // Another desktop was quicker, or the call just ended: the
                // window hears that as the call's own state.
                if failure != RequestFailure::CallNotYours {
                    sink.emit(Event::Error(failure_text(locale, failure)));
                }
                return;
            }
            // Server-wide answers are the link's own; uploads are answered
            // above.
            ReplyBody::Cancelled
            | ReplyBody::Rejoined
            | ReplyBody::Accounts { .. }
            | ReplyBody::AccountAdded { .. }
            | ReplyBody::UploadReady { .. }
            | ReplyBody::Uploaded { .. }
            | ReplyBody::Changes(_)
            | ReplyBody::SnapshotReady(_) => return,
            _ => {}
        }
        let keep = matches!(body, ReplyBody::StickerPackPreview(Ok(_))).then(|| body.clone());
        let media = sink.files.media.clone();
        match event_from_reply(body, &mut sink.files.client(&account)) {
            Ok(converted) => {
                sink.emit(converted.value);
                let mut rows = Vec::new();
                for wiring in converted.wiring {
                    match wiring {
                        Wiring::UploadGate { gate, .. } => {
                            if let Some(id) = id {
                                self.watch(id, Watch::Gate(gate, Instant::now()));
                            }
                        }
                        other => rows.push(other),
                    }
                }
                self.wire_rows(&account, &media, rows);
            }
            Err(ConvertError::NotCached { blobs, .. }) => {
                if let Some(body) = keep {
                    self.fetches
                        .park(&account, &media, Parked::Reply(body), blobs);
                }
            }
            Err(error) => log::debug!("remote account {}: {error}", account.0),
        }
    }
}

/// What the person reads when the server did not run a request.
fn failure_text(locale: Locale, failure: RequestFailure) -> String {
    match failure {
        RequestFailure::UnknownAccount => words(locale, Words::AccountNotOnServer),
        _ => words(locale, Words::ServerCouldNot),
    }
}

/// What the person reads when this computer has no microphone or speaker for
/// the call `command` answers or places.
fn no_device(locale: Locale, command: &Command, missing: &str) -> String {
    use crate::util::{Words, words};
    let said = if matches!(command, Command::AnswerCall) {
        words(locale, Words::CallNotAnswered)
    } else {
        words(locale, Words::CallNotStarted)
    };
    said.replace(
        "{error}",
        &format!("no {missing} is available; a call needs one"),
    )
}

/// What the window hears of a request too long for a frame: its content
/// back where the composer takes it.
fn too_large(locale: Locale, body: RequestBody) -> Event {
    let (chat, quoting, unsent) = match body {
        RequestBody::Action(Action::SendText {
            chat,
            text,
            quoting,
            ..
        }) => (chat, quoting, Unsent::Text(text)),
        RequestBody::Action(Action::SendVoice {
            chat,
            samples,
            quoting,
            ..
        }) => (chat, quoting, Unsent::Voice(samples)),
        _ => return Event::Error(words(locale, Words::UploadTooLarge)),
    };
    Event::SendRefused {
        chat,
        quoting,
        unsent,
        reason: NotSent::TooLargeForServer,
    }
}

/// Sends one of the connection's own frames. One that does not encode is
/// left out: that is no fault of the connection's.
async fn send_frame<T: Transport>(link: &mut T, frame: Frame) -> Result<(), TransportError> {
    match codec::encode_frame(&frame) {
        Ok(bytes) => link.send_encoded(bytes).await,
        Err(error) => {
            log::warn!("a frame was not sent: {error}");
            Ok(())
        }
    }
}
