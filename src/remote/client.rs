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
//! retrying cannot change (a revoked or unknown device, another protocol
//! version, a certificate that is not the paired one) stops the link for
//! good: [`ServerState::Stopped`] says why, and nothing is retried. After a
//! reconnect the hub hears every account again by itself; the link sends
//! each account's last `SetOnline` again, since the hub keeps presence per
//! connection (ADR-006).
//!
//! Until the replica (Phase 5) the window holds only what the server tells
//! it, so each account asks for its state (`Command::ReplayState`) when it
//! attaches and again after every reconnect: the server's worker answers
//! with its startup events in one `Event::StateReplay`, to this connection
//! alone.
//!
//! Each account's commands go through a router by their class
//! ([`classify`]): Actions and Queries are converted ([`convert`]) and sent
//! as requests; Local ones run in this process (the `local` module) without the
//! WhatsApp engine; Internal ones never come from the window and are
//! dropped. Notices and replies come back as `Event`s on the account's own
//! channel, a reply found by its request id, and wake the window. While the
//! link is down nothing is queued (ADR-009): an action the person took is
//! answered with an error instead.
//!
//! Media is step 3.4: the conversion's file seams ([`MediaCache`] and
//! [`Uploads`]) are [`NoMedia`] for now, so an event that needs a file not
//! cached yet is dropped and a command that would upload one fails with a
//! "not yet" error, while text flows work.
//!
//! Logs name accounts by the server's number and commands and events by
//! variant only: no message content, chat, key or address.
//!
//! [`connector`]: super::connector
//! [`classify`]: super::classify
//! [`convert`]: super::convert

use std::collections::{HashMap, VecDeque};
use std::future::Future;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};

use super::classify::{CommandClass, command_class, command_name};
use super::codec::{Channel, Message};
use super::connector::{self, ConnectError};
use super::convert::{
    ClientFiles, ConvertError, MediaCache, Uploads, Wiring, event_from_broadcast, event_from_reply,
    request_body,
};
use super::tls::Fingerprint;
use super::transport::{Transport, TransportError};
use super::websocket::{HEARTBEAT, IDLE_TIMEOUT};
use super::wire::{
    AccountSummary, Action, BlobRef, Cancel, DeviceAuth, DeviceId, Frame, Hello, Notice, Ping,
    Pong, Refusal, RemoteAccountId, Reply, ReplyBody, Request, RequestBody, RequestFailure,
    RequestId, Secret, Side, Unrequested, UploadId,
};
use crate::backend::{Command, Event, Waker};
use crate::i18n::Locale;
use crate::model::UploadGate;
use crate::paths::AccountDirs;
use crate::util::{Words, words};

mod local;
pub mod pair;
pub mod servers;
#[cfg(all(test, feature = "server"))]
mod tests;

/// How long a request is remembered for its replies. The hub keeps its
/// routes as long (step 2.2).
const REQUEST_MEMORY: Duration = Duration::from_secs(10 * 60);
/// The most requests remembered at once; the oldest go first.
const MAX_REQUESTS: usize = 1024;
/// The most cancel flags and upload gates watched at once.
const MAX_WATCHES: usize = 256;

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
}

impl Default for Timing {
    fn default() -> Self {
        Self {
            heartbeat: HEARTBEAT,
            idle: IDLE_TIMEOUT,
            backoff_min: Duration::from_millis(500),
            backoff_max: Duration::from_secs(60),
            watch_tick: Duration::from_millis(100),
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
/// server's files and its uploads (step 3.4).
pub struct AccountFiles {
    pub cache: Box<dyn MediaCache + Send>,
    pub uploads: Box<dyn Uploads + Send>,
}

impl Default for AccountFiles {
    fn default() -> Self {
        Self {
            cache: Box::new(NoMedia),
            uploads: Box::new(NoMedia),
        }
    }
}

/// The media seam until step 3.4: nothing is cached and nothing uploads.
/// An event naming a file is dropped, and a command sending one fails.
pub struct NoMedia;

impl MediaCache for NoMedia {
    fn cached(&self, _: &BlobRef) -> Option<PathBuf> {
        None
    }
    fn blob_of(&self, _: &Path) -> Option<BlobRef> {
        None
    }
}

impl Uploads for NoMedia {
    fn upload(&mut self, _: &Path) -> Option<UploadId> {
        None
    }
    fn upload_pack(&mut self, _: &Path) -> Option<Vec<UploadId>> {
        None
    }
    fn path_of(&self, _: UploadId) -> Option<PathBuf> {
        None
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
    SetLocale(Locale),
    Reconnect,
    Close,
}

/// Where one account's events go.
struct Sink {
    id: u64,
    events: std::sync::mpsc::Sender<Event>,
    waker: Waker,
    files: AccountFiles,
}

impl Sink {
    fn emit(&self, event: Event) {
        let _ = self.events.send(event);
        self.waker.wake();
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
            requests: Requests::default(),
            answers: HashMap::new(),
            watches: Vec::new(),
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
        files: AccountFiles,
    ) -> (
        mpsc::UnboundedSender<Command>,
        std::sync::mpsc::Receiver<Event>,
    ) {
        let (commands, command_rx) = mpsc::unbounded_channel();
        let (events, event_rx) = std::sync::mpsc::channel();
        let sink = self.shared.next_sink.fetch_add(1, Ordering::Relaxed);
        let _ = self.shared.control.send(Control::Register {
            account: account.server_account.clone(),
            sink: Sink {
                id: sink,
                events: events.clone(),
                waker: waker.clone(),
                files,
            },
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
            },
        };
        self.shared.runtime.spawn(router.run(command_rx));
        (commands, event_rx)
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
    Lost,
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

/// A flag or gate that cancels a request once set.
enum Watch {
    /// The window's flag of a call being placed or joined.
    Flag(Arc<AtomicBool>, Instant),
    /// The upload strip's gate of a file being sent.
    Gate(UploadGate, Instant),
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
    requests: Requests,
    /// The link's own requests in flight, by id, and when each was sent.
    answers: HashMap<RequestId, (Answer, Instant)>,
    watches: Vec<(RequestId, Watch)>,
    next_request: u64,
    next_ping: u64,
    /// The dialer's link type, which `serve` takes.
    dialer: std::marker::PhantomData<fn() -> D>,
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
        loop {
            self.set_state(ServerState::Connecting { attempt });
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
                    self.set_state(ServerState::Connected {
                        accounts: welcome.accounts,
                    });
                    match self.serve(link).await {
                        Ended::Closed => {
                            self.set_state(ServerState::Stopped(Stop::Closed));
                            return;
                        }
                        Ended::Again => continue,
                        Ended::Lost => {
                            log::info!("lost the connection to the server");
                            backoff(attempt, &self.timing)
                        }
                    }
                }
                Err(error) => match after_failure(&error) {
                    After::Stop(stop) => {
                        log::warn!("the server refused this device for good: {stop:?}");
                        self.set_state(ServerState::Stopped(stop));
                        self.stopped().await;
                        return;
                    }
                    After::Retry { at_least } => {
                        log::info!("could not reach the server: {error}");
                        backoff(attempt, &self.timing).max(at_least)
                    }
                },
            };
            self.set_state(ServerState::Waiting {
                attempt,
                retry_in: wait,
            });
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
                }
            }
        }
    }

    /// Handles a control message while there is no connection. False once
    /// the link is closed.
    fn offline(&mut self, control: Option<Control>) -> bool {
        match control {
            None | Some(Control::Close) => false,
            Some(Control::Register { account, sink }) => {
                self.register(account, sink);
                true
            }
            Some(Control::Unregister { account, sink }) => {
                self.unregister(&account, sink);
                true
            }
            Some(Control::SetLocale(locale)) => {
                self.locale = locale;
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

    /// After a refusal for good: commands are answered, nothing is dialed.
    async fn stopped(&mut self) {
        while let Some(control) = self.inbox.recv().await {
            if matches!(control, Control::Reconnect) {
                continue;
            }
            if !self.offline(Some(control)) {
                return;
            }
        }
    }

    fn register(&mut self, account: RemoteAccountId, sink: Sink) {
        if self.accounts.contains_key(&account) {
            log::warn!(
                "remote account {} was attached twice; the newer one takes its events",
                account.0
            );
        }
        self.accounts.insert(account, sink);
    }

    fn unregister(&mut self, account: &RemoteAccountId, sink: u64) {
        if self
            .accounts
            .get(account)
            .is_some_and(|known| known.id == sink)
        {
            self.accounts.remove(account);
            self.online.remove(account);
        }
    }

    /// A command while the server cannot be reached: nothing is queued
    /// (ADR-009). Presence is remembered for the next connection; something
    /// the person sent or changed is answered with an error, and the
    /// window's own background requests are dropped quietly.
    fn unsent(&mut self, account: &RemoteAccountId, sink: u64, command: Command) {
        let Some(target) = self.accounts.get(account).filter(|known| known.id == sink) else {
            return;
        };
        if let Command::SetOnline(online) = command {
            self.online.insert(account.clone(), online);
            return;
        }
        let name = command_name(&command);
        log::debug!(
            "remote account {}: {name} not sent, the server is not connected",
            account.0
        );
        if told_by_person(name) {
            target.emit(Event::Error(words(self.locale, Words::ServerNotConnected)));
        }
    }

    async fn serve(&mut self, mut link: D::Link) -> Ended {
        let ended = self.serving(&mut link).await;
        link.close().await;
        self.requests.clear();
        self.watches.clear();
        for (_, (answer, _)) in self.answers.drain() {
            answer(Err(RequestError::NotConnected));
        }
        ended
    }

    async fn serving(&mut self, link: &mut D::Link) -> Ended {
        let replay: Vec<RemoteAccountId> = self
            .online
            .iter()
            .filter(|(account, online)| **online && self.accounts.contains_key(*account))
            .map(|(account, _)| account.clone())
            .collect();
        for account in replay {
            let sink = self.accounts[&account].id;
            if self
                .send_command(link, account, sink, Command::SetOnline(true))
                .await
                .is_err()
            {
                return Ended::Lost;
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
            if self
                .send_command(link, account, sink, Command::ReplayState)
                .await
                .is_err()
            {
                return Ended::Lost;
            }
        }
        let mut heartbeat = tokio::time::interval(self.timing.heartbeat);
        heartbeat.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        heartbeat.tick().await;
        let mut watching = tokio::time::interval(self.timing.watch_tick);
        watching.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        let mut heard = Instant::now();
        loop {
            tokio::select! {
                received = link.receive() => match received {
                    Ok(message) => {
                        heard = Instant::now();
                        if self.receive(link, message).await.is_err() {
                            return Ended::Lost;
                        }
                    }
                    Err(error) => {
                        log::debug!("the server's connection ended: {error}");
                        return Ended::Lost;
                    }
                },
                control = self.inbox.recv() => match control {
                    None | Some(Control::Close) => return Ended::Closed,
                    Some(Control::Reconnect) => return Ended::Again,
                    Some(Control::Register { account, sink }) => {
                        let id = sink.id;
                        self.register(account.clone(), sink);
                        if self.send_command(link, account, id, Command::ReplayState).await.is_err() {
                            return Ended::Lost;
                        }
                    }
                    Some(Control::Unregister { account, sink }) => {
                        self.unregister(&account, sink);
                    }
                    Some(Control::SetLocale(locale)) => self.locale = locale,
                    Some(Control::Request { account, action, answer }) => {
                        if self.send_own(link, account, action, answer).await.is_err() {
                            return Ended::Lost;
                        }
                    }
                    Some(Control::Send { account, sink, command }) => {
                        if self.send_command(link, account, sink, *command).await.is_err() {
                            return Ended::Lost;
                        }
                    }
                },
                _ = heartbeat.tick() => {
                    if heard.elapsed() >= self.timing.idle {
                        log::info!("the server went silent");
                        return Ended::Lost;
                    }
                    let seq = self.next_ping;
                    self.next_ping += 1;
                    if send_frame(link, Frame::Ping(Ping { seq })).await.is_err() {
                        return Ended::Lost;
                    }
                }
                _ = watching.tick(), if !self.watches.is_empty() => {
                    if self.cancel_watched(link).await.is_err() {
                        return Ended::Lost;
                    }
                }
            }
        }
    }

    /// Converts and sends one of an account's commands.
    async fn send_command(
        &mut self,
        link: &mut D::Link,
        account: RemoteAccountId,
        sink: u64,
        command: Command,
    ) -> Result<(), TransportError> {
        let locale = self.locale;
        let Some(target) = self
            .accounts
            .get_mut(&account)
            .filter(|known| known.id == sink)
        else {
            return Ok(());
        };
        if let Command::SetOnline(online) = command {
            self.online.insert(account.clone(), online);
        }
        let name = command_name(&command);
        let converted = request_body(
            command,
            &mut ClientFiles {
                account: &account,
                cache: &*target.files.cache,
                uploads: &mut *target.files.uploads,
            },
        );
        let converted = match converted {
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
        send_frame(
            link,
            Frame::Request(Request {
                id,
                account: Some(account),
                body: converted.value,
            }),
        )
        .await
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
        self.answers.insert(id, (answer, Instant::now()));
        send_frame(
            link,
            Frame::Request(Request {
                id,
                account,
                body: RequestBody::Action(action),
            }),
        )
        .await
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
            // Blob chunks are step 3.4's.
            Message::Blob(_) => {
                log::debug!("dropped a blob chunk nobody fetched");
                return Ok(());
            }
        };
        match frame {
            Frame::Notice(Notice { account, body, .. }) => {
                let Some(sink) = self.accounts.get_mut(&account) else {
                    return Ok(());
                };
                let converted = event_from_broadcast(
                    body,
                    &mut ClientFiles {
                        account: &account,
                        cache: &*sink.files.cache,
                        uploads: &mut *sink.files.uploads,
                    },
                );
                match converted {
                    Ok(converted) => sink.emit(converted.value),
                    Err(error) => log::debug!("remote account {}: {error}", account.0),
                }
            }
            Frame::Reply(Reply { id, body }) => {
                if let Some((answer, _)) = self.answers.remove(&id) {
                    answer(match body {
                        ReplyBody::Failed(failure) => Err(RequestError::Failed(failure)),
                        body => Ok(body),
                    });
                } else if let Some(account) = self.requests.account(id).cloned() {
                    self.reply(Some(id), account, body);
                }
            }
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
        Ok(())
    }

    /// Delivers a reply, or one raised with no request, to its account.
    fn reply(&mut self, id: Option<RequestId>, account: RemoteAccountId, body: ReplyBody) {
        let locale = self.locale;
        let Some(sink) = self.accounts.get_mut(&account) else {
            return;
        };
        match body {
            ReplyBody::Failed(failure) => {
                log::debug!(
                    "remote account {}: a request failed: {failure:?}",
                    account.0
                );
                sink.emit(Event::Error(failure_text(locale, failure)));
                return;
            }
            // Server-wide answers and uploads are steps 3.2 to 3.4's.
            ReplyBody::Cancelled
            | ReplyBody::Accounts { .. }
            | ReplyBody::AccountAdded { .. }
            | ReplyBody::UploadReady { .. }
            | ReplyBody::Uploaded { .. } => return,
            _ => {}
        }
        let converted = event_from_reply(
            body,
            &mut ClientFiles {
                account: &account,
                cache: &*sink.files.cache,
                uploads: &mut *sink.files.uploads,
            },
        );
        match converted {
            Ok(converted) => {
                sink.emit(converted.value);
                if let Some(id) = id {
                    for wiring in converted.wiring {
                        if let Wiring::UploadGate { gate, .. } = wiring {
                            self.watch(id, Watch::Gate(gate, Instant::now()));
                        }
                    }
                }
            }
            Err(error) => log::debug!("remote account {}: {error}", account.0),
        }
    }
}

/// Whether a command is something the person sent or changed, rather than
/// a request the window makes by itself (pages, pictures, presence).
fn told_by_person(name: &str) -> bool {
    name.starts_with("Send")
        || matches!(
            name,
            "ReplyInteractive"
                | "Forward"
                | "CreatePoll"
                | "VotePoll"
                | "EditText"
                | "Revoke"
                | "DeleteLocal"
                | "React"
                | "CreateGroup"
                | "SetProfile"
                | "SetGroupName"
                | "SetGroupDescription"
                | "SetGroupPicture"
                | "StartCall"
        )
}

/// What the person reads when the server did not run a request.
fn failure_text(locale: Locale, failure: RequestFailure) -> String {
    match failure {
        RequestFailure::UnknownAccount => words(locale, Words::AccountNotOnServer),
        _ => words(locale, Words::ServerCouldNot),
    }
}

async fn send_frame<T: Transport>(link: &mut T, frame: Frame) -> Result<(), TransportError> {
    let channel = Channel::of(&frame);
    link.send(Message::Frame { channel, frame }).await
}
