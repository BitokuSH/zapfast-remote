//! The hub (ADR-014): every account's worker, every client connection, and
//! what goes from one to the other.
//!
//! One task owns all of it, so nothing here is locked. Connections arrive
//! already authenticated ([`listener`](super::listener)) and
//! each gets a task of its own that reads its frames into the hub and writes
//! its bounded queue out. The hub never waits on a client: a frame for a
//! connection whose queue is full disconnects that connection, and the client
//! resyncs when it reconnects. Workers never wait on the hub either: their
//! events queue in the backend's unbounded channel and the hub drains it
//! when the worker wakes it.
//!
//! Each connection hears every account (one connection carries all of a
//! desktop's accounts, ADR-004): broadcasts go to every connection, replies
//! only to the one that asked ([`routes`](super::routes)), and Local events
//! never leave the server. A link status that carries a QR code, pair code or
//! the phone being paired carries them only to the connection that is
//! linking the account; the others hear it unlinked, without them.
//!
//! A connection that attaches an account asks for its state (`ReplayState`);
//! the worker's `StateReplay` answers that connection only, its link state
//! without the QR code unless the connection is the one linking.
//!
//! Presence and typing ([`presence`](super::presence), ADR-006): the worker
//! is told the account is online while any connection last said so, and
//! offline once none does or the last such connection goes away; it is told
//! someone types in a chat when the first connection starts there, and
//! "paused" when the last one stops or goes away. A connection goes away
//! when it closes and when it falls silent past the transport's heartbeat
//! timeout, which ends its task as a close does. The server never holds an
//! account online, or types, on its own.
//!
//! Receipts ([`receipts`](super::receipts)): each connection follows at most
//! one message's receipts (`WatchReceipts`); the worker follows the union
//! of them, and each `Receipts` it emits goes, as `Unrequested`, to the
//! connections following that message and no others. Read, played and
//! viewed marks come only from a connection's request: the hub never makes
//! one.
//!
//! Calls ([`calls`], ADR-010): an offer rings on every
//! connection, the first to answer has the call, and only the connection a
//! call belongs to hears of it and acts on it after that; when it goes away
//! the call is hung up. The workers are told whether any desktop is there
//! to take a call; with none, one rings on the phone alone. A call that is
//! answered or placed gets its sound from the desktop it belongs to
//! ([`media`]), on a task of its own; when that desktop's sound is gone for
//! good the call is hung up.
//!
//! Files (ADR-008): a blob a client fetches streams from a task of its own
//! into the connection's blob queue, which its task sends only when no
//! control frame waits ([`blobs`]); a file a client uploads is
//! written by its connection's task into the shared upload store
//! ([`uploads`](super::uploads)), the one thing here behind a lock. Both
//! answer by request id, and a `Cancel` stops either.
//!
//! What waits for a connection is bounded by its bytes
//! ([`outgoing`](super::outgoing)), not by how many frames it is: a burst of
//! small events, as a first history sync is, drops nobody who reads.
//!
//! Logs name connections, devices and accounts by the hub's numbers, and
//! requests and events by their variant names; never a chat, a message, a
//! number, a key, a QR code or a file's name (ADR-015).

use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::AbortHandle;

use super::ConnectionId;
use super::blobs::{self, BLOB_QUEUE, BLOB_STALL, FetchEnd, MAX_FETCHES};
use super::calls::{self, Calls, Hears};
use super::data::DataDir;
use super::engine::Engine;
use super::files::Published;
use super::media::{self, Ending, MediaDesk};
use super::outgoing::{self, Encoded, OUTGOING_BYTES, Outgoing, Refused, Taker};
use super::presence::Presence;
use super::receipts::ReceiptWatches;
use super::routes::{Route, Routed, Routes};
use super::uploads::{UploadLimits, UploadStore, Written, remove_dirs};
use crate::backend::{Backend, Command, Event, LinkStatus, Waker};
use crate::calls::CallRequest;
use crate::calls::bridge::{CallDesk, DeskCall};
use crate::model::{AccountId, UploadGate};
use crate::paths::AccountDirs;
use crate::remote::classify::{EventClass, event_class, event_name};
use crate::remote::codec::{BlobChunk, Message, split};
use crate::remote::convert::{
    BlobResolver, ConvertError, Outbound, ServerFiles, Wiring, command_for, outbound,
};
use crate::remote::media::queue::{CHUNK, MediaQueue};
use crate::remote::media::{GRACE, LOST_AFTER};
use crate::remote::transport::Transport;
use crate::remote::wire::{
    AccountSummary, Action, BlobRef, BlobRequest, Broadcast, CallMedia, CallName, CallState,
    ChangeSeq, DeviceId, Frame, FrameError, LinkState, Notice, Pong, Rejoin, RemoteAccountId,
    Reply, ReplyBody, Request, RequestBody, RequestFailure, Unrequested, Unsent,
};

mod replication;

/// How many connections one device may have. A desktop has one; a few more
/// are left of it for a while when its network comes and goes. Past it the
/// oldest is dropped.
const MAX_CONNECTIONS: usize = 8;

/// How many accounts the server holds: each is a worker and a session of its
/// own. Far more than one person has.
const MAX_ACCOUNTS: usize = 32;

/// How many frames from all connections wait for the hub; a connection's
/// reader waits while it is full.
const INPUT_QUEUE: usize = 256;

/// How long shutdown lets connections close their transports before it
/// aborts their tasks.
const CONNECTION_GOODBYE: Duration = Duration::from_secs(2);

/// With a window in the build the worker's waker repaints it and cannot
/// call the hub, so the hub looks for events this often instead.
#[cfg(feature = "gui")]
const POLL_WITHOUT_WAKER: Option<Duration> = Some(Duration::from_millis(50));
#[cfg(not(feature = "gui"))]
const POLL_WITHOUT_WAKER: Option<Duration> = None;

/// How the hub is set up.
#[derive(Clone, Copy, Debug)]
pub struct HubConfig {
    /// How many bytes may wait for a connection.
    pub queue: usize,
    /// What the upload store holds.
    pub uploads: UploadLimits,
    /// How long a download waits for its client to take a chunk.
    pub blob_stall: Duration,
    /// Whether the desktops may take calls ([`calls`]); off,
    /// every call rings on the phone alone.
    pub calls: bool,
    /// Whether those calls may have video.
    pub video_calls: bool,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            queue: OUTGOING_BYTES,
            uploads: UploadLimits::default(),
            blob_stall: BLOB_STALL,
            calls: crate::calls::remote_calls_enabled(),
            video_calls: crate::calls::remote_video_calls_enabled(),
        }
    }
}

/// Why the hub did not start. Names no path, so it is safe to log.
#[derive(Debug)]
pub struct StartError(std::io::Error);

impl std::fmt::Display for StartError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the data directory could not be read or prepared: {}",
            self.0.kind()
        )
    }
}

impl std::error::Error for StartError {}

/// What reaches the hub's task.
enum Input {
    Attached {
        connection: ConnectionId,
        device: DeviceId,
        queue: Outgoing,
        blobs: mpsc::Sender<Message>,
        media: Arc<MediaQueue>,
        task: AbortHandle,
        start: oneshot::Sender<()>,
        registered: oneshot::Sender<()>,
    },
    Frame(ConnectionId, Frame),
    /// A chunk of an upload was written.
    Uploaded(ConnectionId, Written),
    /// A download ended.
    Fetched {
        route: Route,
        outcome: Result<(), FetchEnd>,
    },
    Closed(ConnectionId),
    Accounts(oneshot::Sender<Vec<AccountSummary>>),
    /// Devices that were revoked: their connections are dropped.
    Revoked(Vec<DeviceId>),
    Removed {
        account: AccountId,
        result: Result<(), RemoveFailure>,
    },
    /// A call waited long enough for the desktop that was on `connection`.
    GraceOver {
        account: AccountId,
        generation: u64,
        connection: ConnectionId,
    },
    /// A call's desktop is there no more to be heard or to hear.
    SoundLost {
        account: AccountId,
        generation: u64,
    },
    /// A replica's request was answered off the hub's task.
    Replica(replication::Done),
    Shutdown(oneshot::Sender<()>),
}

/// Where removing an account's files stopped. Names no path.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RemoveFailure {
    State(std::io::ErrorKind),
    Cache(std::io::ErrorKind),
    Key,
}

/// The handle connections and the binary hold; cheap to clone.
#[derive(Clone)]
pub struct HubHandle {
    inputs: mpsc::Sender<Input>,
    notify: Arc<Notify>,
    next_connection: Arc<AtomicU64>,
    queue: usize,
    uploads: Arc<UploadStore>,
    media: Arc<MediaDesk>,
}

impl HubHandle {
    /// The calls whose sound the listener's UDP port may bring.
    pub(super) fn media(&self) -> Arc<MediaDesk> {
        self.media.clone()
    }

    /// Hands the hub an authenticated connection from `device`. The hub
    /// sends it each account's link state, then what follows. Returns once
    /// the hub has it, so nothing broadcast after this is missed; `None`
    /// once the hub has stopped.
    pub async fn attach<T>(&self, transport: T, device: DeviceId) -> Option<ConnectionId>
    where
        T: Transport + Send + 'static,
    {
        let connection = ConnectionId(self.next_connection.fetch_add(1, Ordering::Relaxed));
        let (queue, outgoing) = outgoing::queue(self.queue);
        let (blobs, chunks) = mpsc::channel(BLOB_QUEUE);
        let media = Arc::new(MediaQueue::default());
        let (start, started) = oneshot::channel();
        let (registered, known) = oneshot::channel();
        let link = Link {
            connection,
            outgoing,
            chunks,
            media: media.clone(),
            inputs: self.inputs.clone(),
            uploads: self.uploads.clone(),
            desk: self.media.clone(),
        };
        let task = tokio::spawn(serve(link, transport, started));
        let attached = Input::Attached {
            connection,
            device,
            queue,
            blobs,
            media,
            task: task.abort_handle(),
            start,
            registered,
        };
        if self.inputs.send(attached).await.is_err() || known.await.is_err() {
            task.abort();
            return None;
        }
        Some(connection)
    }

    /// The accounts, as `ListAccounts` and the handshake's `Welcome` list
    /// them.
    pub async fn accounts(&self) -> Vec<AccountSummary> {
        let (answer, answered) = oneshot::channel();
        if self.inputs.send(Input::Accounts(answer)).await.is_err() {
            return Vec::new();
        }
        answered.await.unwrap_or_default()
    }

    /// Drops every connection of the `devices` given, which were revoked.
    /// Devices with no connection are passed over.
    pub async fn disconnect_devices(&self, devices: Vec<DeviceId>) {
        let _ = self.inputs.send(Input::Revoked(devices)).await;
    }

    /// Makes the hub look for workers' events now.
    pub fn wake(&self) {
        self.notify.notify_one();
    }

    /// Stops every worker and closes every connection, then the hub.
    pub async fn shutdown(&self) {
        let (done, finished) = oneshot::channel();
        if self.inputs.send(Input::Shutdown(done)).await.is_ok() {
            let _ = finished.await;
        }
    }
}

/// What a connection's own task holds besides its transport.
struct Link {
    connection: ConnectionId,
    /// Control and replication frames, from the hub.
    outgoing: Taker,
    /// Chunks of the blobs the connection fetches.
    chunks: mpsc::Receiver<Message>,
    /// A call's sound, when QUIC does not carry it. The oldest goes when
    /// the connection is behind.
    media: Arc<MediaQueue>,
    inputs: mpsc::Sender<Input>,
    uploads: Arc<UploadStore>,
    desk: Arc<MediaDesk>,
}

/// One connection's own task: its frames into the hub and its uploads into
/// the store; its queue out, and its downloads' chunks whenever no frame
/// waits.
async fn serve<T: Transport>(mut link: Link, mut transport: T, started: oneshot::Receiver<()>) {
    let connection = link.connection;
    // A chunk in smaller ones, while a call's sound shares the connection.
    let mut pieces: VecDeque<BlobChunk> = VecDeque::new();
    let mut why = None;
    if started.await.is_ok() {
        'serving: loop {
            tokio::select! {
                frame = link.outgoing.next() => match frame {
                    Some(frame) => {
                        if let Err(error) = transport.send_encoded(frame.bytes().to_vec()).await {
                            why = Some(error);
                            break;
                        }
                    }
                    None => break,
                },
                packet = link.media.next() => {
                    if let Err(error) = transport.send(Message::Media(packet)).await {
                        why = Some(error);
                        break;
                    }
                }
                // Before a download's chunks, which are nearly always ready: a
                // `Cancel` should not wait for the file's end.
                received = transport.receive() => match received {
                    Ok(Message::Frame { frame, .. }) => {
                        if link.inputs.send(Input::Frame(connection, frame)).await.is_err() {
                            break;
                        }
                    }
                    Ok(Message::Media(packet)) => {
                        if !link.media.heard(&packet) {
                            link.desk.packet(connection, packet);
                        }
                    }
                    Ok(Message::Blob(chunk)) => match link.uploads.write(connection, chunk).await {
                        Written::More => {}
                        Written::Unknown => {
                            log::debug!("connection {connection} sent a chunk of no upload of its own");
                        }
                        written => {
                            if link.inputs.send(Input::Uploaded(connection, written)).await.is_err() {
                                break;
                            }
                        }
                    },
                    Err(error) => {
                        why = Some(error);
                        break;
                    }
                },
                () = link.media.chunk_room(), if !pieces.is_empty() => {
                    if let Some(piece) = pieces.pop_front() {
                        link.media.chunk_sent(piece.bytes.len());
                        if let Err(error) = transport.send(Message::Blob(piece)).await {
                            why = Some(error);
                            break;
                        }
                    }
                }
                chunk = link.chunks.recv(), if pieces.is_empty() => {
                    // Frames already waiting overtake the chunk.
                    while let Some(frame) = link.outgoing.try_next() {
                        if let Err(error) = transport.send_encoded(frame.bytes().to_vec()).await {
                            why = Some(error);
                            break 'serving;
                        }
                    }
                    match chunk {
                        Some(Message::Blob(chunk)) if link.media.is_used() => {
                            pieces.extend(split(chunk, CHUNK));
                        }
                        Some(chunk) => {
                            if let Err(error) = transport.send(chunk).await {
                                why = Some(error);
                                break;
                            }
                        }
                        None => break,
                    }
                },
            }
        }
    }
    if let Some(error) = why {
        match transport.fault() {
            Some(kind) => log::info!("connection {connection} ended: {error} ({kind})"),
            None => log::info!("connection {connection} ended: {error}"),
        }
    }
    transport.close().await;
    let _ = link.inputs.send(Input::Closed(connection)).await;
}

/// A connection as the hub keeps it.
struct Connection {
    device: DeviceId,
    queue: Outgoing,
    /// Its downloads' chunks, which the download tasks wait to queue.
    blobs: mpsc::Sender<Message>,
    /// Its calls' sound, when QUIC does not carry it.
    media: Arc<MediaQueue>,
    task: AbortHandle,
}

/// What a `Cancel` of a request stops.
enum Cancellable {
    Flag(Arc<AtomicBool>),
    Gate {
        upload: u64,
        gate: UploadGate,
    },
    /// A download's task.
    Fetch(AbortHandle),
    /// An upload still being written; the request's id finds it.
    Upload,
}

/// One account and its worker.
struct Slot {
    id: AccountId,
    remote: RemoteAccountId,
    dirs: AccountDirs,
    backend: Backend,
    blobs: Published,
    summary: AccountSummary,
    /// The last link state, without its secrets, for connections that
    /// attach later.
    link: Option<LinkState>,
    /// The connection linking the account, which alone hears its QR code,
    /// pair code and the phone being paired.
    linking: Option<ConnectionId>,
    /// Each connection's presence and typing.
    presence: Presence,
    /// The message whose receipts each connection follows.
    receipts: ReceiptWatches,
    /// Whose the account's call is.
    calls: Calls,
    /// Whether a `RemoveAccount` is in flight.
    removing: bool,
    /// The newest change the worker committed to the archive's change log,
    /// when it captures changes (ADR-007).
    changes: Option<Arc<crate::archive::capture::ChangeClock>>,
}

impl Slot {
    fn new(id: AccountId, dirs: AccountDirs, backend: Backend) -> Self {
        let remote = RemoteAccountId(id.as_str().to_owned());
        let linked = dirs.session_db().exists();
        let changes = crate::archive::capture::clock(&dirs.archive_db());
        Self {
            blobs: Published::new(remote.clone()),
            summary: AccountSummary {
                account: remote.clone(),
                name: None,
                linked,
            },
            id,
            remote,
            dirs,
            backend,
            link: None,
            linking: None,
            presence: Presence::default(),
            receipts: ReceiptWatches::default(),
            calls: Calls::default(),
            removing: false,
            changes,
        }
    }

    /// The change a notice relayed now follows: the newest the worker
    /// committed. An event is relayed after it was emitted, so this is
    /// never older than the newest change committed before it was; a
    /// client that applied it has every change the event can name.
    fn after_change(&self) -> Option<ChangeSeq> {
        self.changes
            .as_ref()
            .and_then(|clock| clock.last())
            .map(ChangeSeq)
    }

    /// Tells the worker what a change of presence or typing changed.
    fn tell(&mut self, commands: impl IntoIterator<Item = Command>) {
        for command in commands {
            self.backend.send(command);
        }
    }
}

/// The hub's state, owned by its task.
pub struct Hub {
    data: DataDir,
    engine: Arc<dyn Engine>,
    accounts: HashMap<AccountId, Slot>,
    /// Accounts whose files are being deleted, whose numbers stay taken.
    removing: HashSet<AccountId>,
    connections: BTreeMap<ConnectionId, Connection>,
    routes: Routes,
    cancels: HashMap<Route, Vec<Cancellable>>,
    uploads: Arc<UploadStore>,
    blob_stall: Duration,
    notify: Arc<Notify>,
    inputs: mpsc::Sender<Input>,
    replication: replication::Replication,
    /// Where the workers' calls ask for a desktop's devices; `None` while the
    /// desktops take no calls.
    desks: Option<async_channel::Sender<DeskCall>>,
    /// The calls whose sound comes from a desktop.
    media: Arc<MediaDesk>,
    video_calls: bool,
}

/// Starts the hub on the current tokio runtime with every account found in
/// `data`, each worker started by `engine`.
pub fn start(
    data: DataDir,
    engine: Arc<dyn Engine>,
    config: HubConfig,
) -> Result<(HubHandle, tokio::task::JoinHandle<()>), StartError> {
    data.ensure().map_err(StartError)?;
    let ids = data.accounts().map_err(StartError)?;
    let uploads =
        Arc::new(UploadStore::open(&data.uploads_dir(), config.uploads).map_err(StartError)?);
    let replication = replication::Replication::open(&data.snapshots_dir()).map_err(StartError)?;
    let notify = Arc::new(Notify::new());
    let (inputs, received) = mpsc::channel(INPUT_QUEUE);
    let (desks, asking) = async_channel::unbounded();
    let media = Arc::new(MediaDesk::default());
    let mut hub = Hub {
        data,
        engine,
        accounts: HashMap::new(),
        removing: HashSet::new(),
        connections: BTreeMap::new(),
        routes: Routes::default(),
        cancels: HashMap::new(),
        uploads: uploads.clone(),
        blob_stall: config.blob_stall,
        notify: notify.clone(),
        inputs: inputs.clone(),
        replication,
        desks: config.calls.then_some(desks),
        media: media.clone(),
        video_calls: config.video_calls,
    };
    for id in ids {
        hub.open(id);
    }
    log::info!("hub started with {} accounts", hub.accounts.len());
    let handle = HubHandle {
        inputs,
        notify,
        next_connection: Arc::new(AtomicU64::new(1)),
        queue: config.queue,
        uploads,
        media,
    };
    let task = tokio::spawn(hub.run(received, asking));
    Ok((handle, task))
}

/// How often the hub looks for expired uploads: often enough that one
/// outlives its expiry by at most a quarter of it, at most once a minute.
fn sweep_every(expiry: Duration) -> Duration {
    (expiry / 4).clamp(Duration::from_millis(10), Duration::from_secs(60))
}

/// A waker that has the hub look for this worker's events.
fn worker_waker(notify: &Arc<Notify>) -> Waker {
    #[cfg(not(feature = "gui"))]
    {
        let notify = notify.clone();
        Waker::new(move || notify.notify_one())
    }
    #[cfg(feature = "gui")]
    {
        // The window's waker cannot call the hub: POLL_WITHOUT_WAKER.
        let _ = notify;
        Waker::default()
    }
}

/// Why a request was not run, for its `Failed` reply.
fn failure(error: &ConvertError) -> RequestFailure {
    match error {
        ConvertError::UnknownUpload { .. } => RequestFailure::UnknownUpload,
        ConvertError::UnknownBlob { .. } => RequestFailure::UnknownBlob,
        ConvertError::ServerWide { .. } => RequestFailure::WrongScope,
        ConvertError::WrongClass { .. }
        | ConvertError::Misclassified { .. }
        | ConvertError::Unmapped { .. }
        | ConvertError::Refused { .. }
        | ConvertError::NotCached { .. } => RequestFailure::Unsupported,
    }
}

/// `state` without the secrets only the linking connection may hear.
fn without_secrets(state: &LinkState) -> LinkState {
    match state {
        LinkState::Unlinked { .. } => LinkState::Unlinked {
            qr: None,
            pair_code: None,
            pairing_phone: None,
        },
        other => other.clone(),
    }
}

/// `frame` as it goes on the wire. One too long for a client is what an
/// account too large for this protocol has; the rest of it still works.
fn encoded(frame: &Frame) -> Option<Encoded> {
    match Encoded::new(frame) {
        Ok(encoded) => Some(encoded),
        Err(error) => {
            log::warn!("a frame was not sent: {error}");
            None
        }
    }
}

impl Hub {
    async fn run(
        mut self,
        mut inputs: mpsc::Receiver<Input>,
        asking: async_channel::Receiver<DeskCall>,
    ) {
        let notify = self.notify.clone();
        let mut poll = POLL_WITHOUT_WAKER.map(tokio::time::interval);
        let mut sweep = tokio::time::interval(sweep_every(self.uploads.limits().expiry));
        sweep.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        loop {
            let tick = async {
                match poll.as_mut() {
                    Some(interval) => {
                        interval.tick().await;
                    }
                    None => std::future::pending::<()>().await,
                }
            };
            tokio::select! {
                input = inputs.recv() => match input {
                    Some(Input::Shutdown(done)) => {
                        self.shutdown().await;
                        let _ = done.send(());
                        return;
                    }
                    Some(input) => self.input(input),
                    None => break,
                },
                () = notify.notified() => self.relay(),
                () = tick => self.relay(),
                Ok(call) = asking.recv() => self.desk_call(call),
                _ = sweep.tick() => {
                    self.expire_uploads();
                    self.expire_snapshots();
                }
            }
        }
        self.shutdown().await;
    }

    /// Starts the worker of account `id`, whose folders exist.
    fn open(&mut self, id: AccountId) -> &mut Slot {
        let dirs = self.data.account(&id);
        let backend = self.engine.start(&dirs, worker_waker(&self.notify));
        log::info!("account {id} started");
        let slot = Slot::new(id.clone(), dirs, backend);
        if let Some(desks) = &self.desks
            && !self.connections.is_empty()
        {
            slot.backend
                .send(Command::CallDesk(CallDesk::Desktops(Some(desks.clone()))));
        }
        self.listen_for_changes(&slot);
        self.accounts.entry(id).or_insert(slot)
    }

    fn input(&mut self, input: Input) {
        match input {
            Input::Attached {
                connection,
                device,
                queue,
                blobs,
                media,
                task,
                start,
                registered,
            } => {
                log::info!("connection {connection} attached for device {}", device.0);
                let same: Vec<ConnectionId> = self
                    .connections
                    .iter()
                    .filter(|(_, link)| link.device == device)
                    .map(|(connection, _)| *connection)
                    .collect();
                for oldest in same
                    .iter()
                    .take((same.len() + 1).saturating_sub(MAX_CONNECTIONS))
                {
                    log::warn!("connection {oldest} closed: its device opened too many");
                    self.disconnect(*oldest);
                }
                self.connections.insert(
                    connection,
                    Connection {
                        device,
                        queue,
                        blobs,
                        media,
                        task,
                    },
                );
                let links: Vec<Frame> = self
                    .accounts
                    .values()
                    .filter_map(|slot| {
                        slot.link.clone().map(|state| {
                            Frame::Notice(Notice {
                                account: slot.remote.clone(),
                                after_change: slot.after_change(),
                                body: Broadcast::Link(state),
                            })
                        })
                    })
                    .collect();
                for frame in links {
                    self.deliver(connection, frame);
                }
                if self.connections.len() == 1 {
                    self.tell_desk();
                }
                let _ = start.send(());
                let _ = registered.send(());
            }
            Input::Frame(connection, frame) => self.frame(connection, frame),
            Input::Uploaded(connection, written) => self.uploaded(connection, written),
            Input::Fetched { route, outcome } => self.fetched(route, outcome),
            Input::Closed(connection) => {
                if self.connections.contains_key(&connection) {
                    log::info!("connection {connection} closed");
                    self.forget(connection);
                }
            }
            Input::Accounts(answer) => {
                let _ = answer.send(self.summaries());
            }
            Input::Revoked(devices) => {
                // First of all their calls, also one that waits for its
                // device.
                self.media.revoke(&devices);
                self.forget_device_replicas(&devices);
                let uploads = self.uploads.discard_devices(&devices);
                if !uploads.is_empty() {
                    tokio::spawn(remove_dirs(uploads));
                }
                let revoked: Vec<ConnectionId> = self
                    .connections
                    .iter()
                    .filter(|(_, link)| devices.contains(&link.device))
                    .map(|(connection, _)| *connection)
                    .collect();
                for connection in revoked {
                    log::info!("connection {connection} closed: its device was revoked");
                    self.disconnect(connection);
                }
            }
            Input::Removed { account, result } => {
                self.removing.remove(&account);
                match result {
                    Ok(()) => log::info!("account {account} removed"),
                    Err(failure) => {
                        log::warn!("account {account} removed, but not all of it: {failure:?}");
                    }
                }
            }
            Input::GraceOver {
                account,
                generation,
                connection,
            } => {
                if let Some(slot) = self.accounts.get_mut(&account)
                    && slot.calls.owner(generation) == Some(connection)
                {
                    log::info!("a call was hung up: its desktop did not come back");
                    let commands = slot.calls.forget(connection, &[]);
                    slot.tell(commands);
                }
            }
            Input::SoundLost {
                account,
                generation,
            } => {
                if let Some(slot) = self.accounts.get(&account)
                    && slot.calls.owner(generation).is_some()
                {
                    log::info!("a call was hung up: its desktop's sound is gone");
                    slot.backend.send(Command::OnCall {
                        generation,
                        request: CallRequest::Hangup,
                    });
                }
            }
            Input::Replica(done) => self.replica_done(done),
            Input::Shutdown(_) => unreachable!("handled by run"),
        }
    }

    /// The accounts in the order they were added.
    fn summaries(&self) -> Vec<AccountSummary> {
        let mut slots: Vec<&Slot> = self
            .accounts
            .values()
            .filter(|slot| !slot.removing)
            .collect();
        slots.sort_by_key(|slot| super::data::number(&slot.id));
        slots.iter().map(|slot| slot.summary.clone()).collect()
    }

    /// Queues `frame` for `connection`, disconnecting it if its queue is
    /// full. Never waits.
    fn deliver(&mut self, connection: ConnectionId, frame: Frame) {
        if self.connections.contains_key(&connection)
            && let Some(frame) = encoded(&frame)
        {
            self.queue(connection, frame);
        }
    }

    fn queue(&mut self, connection: ConnectionId, frame: Encoded) {
        let Some(link) = self.connections.get(&connection) else {
            return;
        };
        match link.queue.push(frame) {
            Ok(()) => {}
            Err(Refused::Full { waiting }) => {
                log::warn!(
                    "connection {connection} is too slow and was disconnected: {} KiB waited",
                    waiting / 1024
                );
                self.disconnect(connection);
            }
            Err(Refused::Closed) => self.disconnect(connection),
        }
    }

    /// Queues `frame` for every connection given, encoded once.
    fn deliver_to(&mut self, connections: Vec<ConnectionId>, frame: &Frame) {
        if connections.is_empty() {
            return;
        }
        if let Some(frame) = encoded(frame) {
            for connection in connections {
                self.queue(connection, frame.clone());
            }
        }
    }

    /// Queues `frame` for every connection.
    fn deliver_all(&mut self, frame: &Frame) {
        self.deliver_to(self.connections.keys().copied().collect(), frame);
    }

    fn reply(&mut self, route: Route, body: ReplyBody) {
        let answer = |body| {
            Frame::Reply(Reply {
                id: route.request,
                body,
            })
        };
        // One waits for this: an answer that cannot go is said to have failed.
        let frame = encoded(&answer(body))
            .or_else(|| encoded(&answer(ReplyBody::Failed(RequestFailure::Unsupported))));
        if let Some(frame) = frame {
            self.queue(route.connection, frame);
        }
    }

    /// Drops a connection: its task stops and its transport closes.
    fn disconnect(&mut self, connection: ConnectionId) {
        if let Some(link) = self.connections.get(&connection) {
            link.task.abort();
        }
        self.forget(connection);
    }

    /// Forgets everything a connection that is gone left behind.
    fn forget(&mut self, connection: ConnectionId) {
        if let Some(link) = self.connections.remove(&connection) {
            log::debug!(
                "connection {connection} of device {} forgotten",
                link.device.0
            );
        }
        // A call whose media goes on waits for its device for a while.
        let kept = self.media.forget(connection, true);
        self.routes.forget_connection(connection);
        let gone: Vec<Route> = self
            .cancels
            .keys()
            .filter(|route| route.connection == connection)
            .copied()
            .collect();
        for route in gone {
            for cancellable in self.cancels.remove(&route).unwrap_or_default() {
                if let Cancellable::Fetch(task) = cancellable {
                    task.abort();
                }
            }
        }
        let partial = self.uploads.discard_partial(connection);
        if !partial.is_empty() {
            log::debug!(
                "connection {connection}: {} unfinished uploads discarded",
                partial.len()
            );
            tokio::spawn(remove_dirs(partial));
        }
        for slot in self.accounts.values_mut() {
            if slot.linking == Some(connection) {
                slot.linking = None;
            }
            let commands = slot.presence.forget(connection);
            slot.tell(commands);
            let command = slot.receipts.forget(connection);
            slot.tell(command);
            for generation in kept.iter().copied() {
                if slot.calls.owner(generation) == Some(connection) {
                    log::info!("a call goes on while its desktop's connection is gone");
                    let inputs = self.inputs.clone();
                    let account = slot.id.clone();
                    tokio::spawn(async move {
                        tokio::time::sleep(GRACE).await;
                        let over = Input::GraceOver {
                            account,
                            generation,
                            connection,
                        };
                        let _ = inputs.send(over).await;
                    });
                }
            }
            let commands = slot.calls.forget(connection, &kept);
            slot.tell(commands);
        }
        if self.connections.is_empty() {
            self.tell_desk();
        }
    }

    /// Tells every worker whether a desktop is there to take a call.
    fn tell_desk(&self) {
        let Some(desks) = &self.desks else {
            return;
        };
        let there = (!self.connections.is_empty()).then(|| desks.clone());
        for slot in self.accounts.values() {
            slot.backend
                .send(Command::CallDesk(CallDesk::Desktops(there.clone())));
        }
    }

    /// A worker's call asks for the devices of the desktop it belongs to:
    /// that desktop is told where to bring its sound, and a task carries it.
    /// The call of a desktop that is gone finds no devices and fails.
    fn desk_call(&mut self, call: DeskCall) {
        let DeskCall { generation, end } = call;
        let owned = self.accounts.values().find_map(|slot| {
            let (connection, name) = slot.calls.owner_name(generation)?;
            Some((slot.id.clone(), slot.remote.clone(), connection, name))
        });
        let Some((account, remote, connection, name)) = owned else {
            log::debug!("a call asked for devices after its desktop went");
            return;
        };
        let Some(link) = self.connections.get(&connection) else {
            return;
        };
        let queue = link.media.clone();
        let device = link.device.clone();
        let Some(place) = self.media.seat(connection, device, generation) else {
            log::warn!("no token for a call's sound: the system has no randomness");
            return;
        };
        let frame = Frame::CallMedia(CallMedia {
            account: remote,
            call: name,
            stream: place.stream,
            token: place.token.clone(),
            quic: place.quic,
        });
        let inputs = self.inputs.clone();
        tokio::spawn(async move {
            if media::carry(end, place, queue, LOST_AFTER).await == Ending::Lost {
                let lost = Input::SoundLost {
                    account,
                    generation,
                };
                let _ = inputs.send(lost).await;
            }
        });
        self.deliver(connection, frame);
    }

    /// A device whose connection was lost under a call is back on this one
    /// and goes on with it.
    fn rejoin(&mut self, route: Route, rejoin: Rejoin) {
        let connection = route.connection;
        let Some(link) = self.connections.get(&connection) else {
            return;
        };
        let rejoined =
            self.media
                .rejoin(rejoin.stream, &link.device, connection, link.media.clone());
        let state = rejoined.and_then(|(number, before)| {
            self.accounts.values_mut().find_map(|slot| {
                slot.calls
                    .rejoin(number, before, connection)
                    .then(|| (slot.id.clone(), slot.calls.state(number)))
            })
        });
        let Some((account, state)) = state else {
            log::debug!("connection {connection}: no call to go on with");
            self.reply(route, ReplyBody::Failed(RequestFailure::CallNotYours));
            return;
        };
        log::info!("connection {connection}: a call goes on");
        self.reply(route, ReplyBody::Rejoined);
        if let Some(state) = state {
            self.tell_call(&account, Hears::Only(connection), state);
        }
    }

    /// A request about a call: whose the call is decides, before the worker
    /// hears of it.
    fn call_request(
        &mut self,
        route: Route,
        id: &AccountId,
        name: Option<CallName>,
        request: CallRequest,
    ) {
        let Some(slot) = self.accounts.get_mut(id) else {
            return;
        };
        match slot.calls.request(route.connection, name, request) {
            Ok(granted) => {
                log::debug!("connection {}: {request:?} a call", route.connection);
                slot.backend.send(granted.command);
                if let Some((hears, state)) = granted.told {
                    self.tell_call(id, hears, state);
                }
            }
            Err(failure) => {
                log::debug!(
                    "connection {}: {request:?} refused: {failure:?}",
                    route.connection
                );
                self.reply(route, ReplyBody::Failed(failure));
            }
        }
    }

    /// Sends a call's state to the connections that are to hear it.
    fn tell_call(&mut self, id: &AccountId, hears: Hears, state: CallState) {
        let Some(slot) = self.accounts.get(id) else {
            return;
        };
        let frame = Frame::Notice(Notice {
            account: slot.remote.clone(),
            after_change: slot.after_change(),
            body: Broadcast::Call(Box::new(state)),
        });
        let connections: Vec<ConnectionId> = self
            .connections
            .keys()
            .copied()
            .filter(|connection| match hears {
                Hears::Everyone => true,
                Hears::Only(only) => *connection == only,
                Hears::AllBut(but) => *connection != but,
            })
            .collect();
        self.deliver_to(connections, &frame);
    }

    fn frame(&mut self, connection: ConnectionId, frame: Frame) {
        if !self.connections.contains_key(&connection) {
            return;
        }
        match frame {
            Frame::Request(request) => self.request(connection, request),
            Frame::Cancel(cancel) => {
                let route = Route {
                    connection,
                    request: cancel.id,
                };
                let waiting = self.cancels.remove(&route);
                // A download that just ended is answered too: its client counts
                // it as running until then.
                let mut answer = waiting.is_none();
                for cancellable in waiting.unwrap_or_default() {
                    match cancellable {
                        Cancellable::Flag(flag) => flag.store(true, Ordering::SeqCst),
                        Cancellable::Gate { gate, .. } => {
                            gate.cancel();
                        }
                        Cancellable::Fetch(task) => {
                            task.abort();
                            answer = true;
                        }
                        Cancellable::Upload => {
                            tokio::spawn(remove_dirs(self.uploads.cancel(connection, cancel.id)));
                            answer = true;
                        }
                    }
                }
                if answer {
                    self.reply(route, ReplyBody::Cancelled);
                }
            }
            Frame::Ping(ping) => self.deliver(connection, Frame::Pong(Pong { seq: ping.seq })),
            Frame::Pong(_) => {}
            Frame::Hello(_)
            | Frame::Welcome(_)
            | Frame::Refused(_)
            | Frame::Reply(_)
            | Frame::Unrequested(_)
            | Frame::Notice(_)
            | Frame::Changed(_)
            | Frame::CallMedia(_)
            | Frame::Error(_) => {
                log::warn!("connection {connection} sent an unexpected frame");
                self.deliver(connection, Frame::Error(FrameError::Unexpected));
                // Let the error go out before the connection closes.
                self.connections.remove(&connection);
                self.forget(connection);
            }
        }
    }

    fn request(&mut self, connection: ConnectionId, request: Request) {
        let route = Route {
            connection,
            request: request.id,
        };
        let Request { id, account, body } = request;
        let body = match body {
            RequestBody::Blob(blob) => {
                self.blob_request(route, account, blob);
                return;
            }
            RequestBody::Replica(replica) => {
                self.replica_request(route, account, replica);
                return;
            }
            RequestBody::Rejoin(rejoin) => {
                self.rejoin(route, rejoin);
                return;
            }
            body => body,
        };
        let mut request = Request { id, account, body };
        if let RequestBody::Action(action) = &request.body
            && action.is_server_wide()
        {
            if request.account.is_some() {
                self.reply(route, ReplyBody::Failed(RequestFailure::WrongScope));
                return;
            }
            match action {
                Action::ListAccounts => {
                    let accounts = self.summaries();
                    self.reply(route, ReplyBody::Accounts { accounts });
                }
                Action::AddAccount => self.add_account(route),
                _ => self.reply(route, ReplyBody::Failed(RequestFailure::Unsupported)),
            }
            return;
        }
        let Some(remote) = request.account.clone() else {
            self.reply(route, ReplyBody::Failed(RequestFailure::WrongScope));
            return;
        };
        let Some(id) = AccountId::parse(&remote.0) else {
            self.reply(route, ReplyBody::Failed(RequestFailure::UnknownAccount));
            return;
        };
        match self.accounts.get(&id) {
            Some(slot) if !slot.removing => {}
            _ => {
                self.reply(route, ReplyBody::Failed(RequestFailure::UnknownAccount));
                return;
            }
        }
        if let RequestBody::Action(action) = &request.body {
            if let Some((name, asked)) = calls::request_of(action) {
                if asked == CallRequest::Camera(true) && !self.video_calls {
                    self.reply(route, ReplyBody::Failed(RequestFailure::Unsupported));
                    return;
                }
                self.call_request(route, &id, name, asked);
                return;
            }
            let places = matches!(
                action,
                Action::StartCall { .. } | Action::JoinCallLink { .. }
            );
            let video = matches!(
                action,
                Action::StartCall { video: true, .. } | Action::JoinCallLink { video: true, .. }
            );
            if places && (self.desks.is_none() || video && !self.video_calls) {
                self.reply(route, ReplyBody::Failed(RequestFailure::Unsupported));
                return;
            }
        }
        self.routes
            .expect(&remote, route, &mut request.body, Instant::now());
        let Some(slot) = self.accounts.get_mut(&id) else {
            return;
        };
        let device = self
            .connections
            .get(&connection)
            .map(|link| link.device.clone());
        let converted = {
            let mut uploads = self.uploads.view(device.as_ref());
            let mut files = ServerFiles {
                account: &remote,
                blobs: &mut slot.blobs,
                uploads: &mut uploads,
            };
            command_for(request, &mut files)
        };
        let converted = match converted {
            Ok(converted) => converted,
            Err(error) => {
                log::warn!("connection {connection}: request not run: {error}");
                self.routes.forget_request(&remote, route);
                self.reply(route, ReplyBody::Failed(failure(&error)));
                return;
            }
        };
        log::debug!("connection {connection}: request for account {id}");
        for wiring in converted.wiring {
            if let Wiring::CancelFlag { flag, .. } = wiring {
                self.cancels
                    .entry(route)
                    .or_default()
                    .push(Cancellable::Flag(flag));
            }
        }
        let Some(slot) = self.accounts.get_mut(&id) else {
            return;
        };
        match converted.value {
            Command::SetOnline(online) => {
                let command = slot.presence.set_online(connection, online);
                slot.tell(command);
            }
            Command::Composing { chat, composing } => {
                let command = slot.presence.composing(connection, chat, composing);
                slot.tell(command);
            }
            Command::WatchReceipts(watched) => {
                let command = slot.receipts.watch(connection, watched);
                slot.tell(command);
            }
            Command::RemoveAccount => {
                slot.removing = true;
                slot.backend.send(Command::RemoveAccount);
            }
            mut command => {
                if let Command::StartCall {
                    generation, cancel, ..
                }
                | Command::JoinCallLink {
                    generation, cancel, ..
                } = &mut command
                {
                    *generation = slot.calls.place(connection, *generation, cancel.clone());
                }
                if matches!(command, Command::PairWithPhone { .. }) {
                    slot.linking = Some(connection);
                }
                slot.backend.send(command);
            }
        }
    }

    /// Answers a request about a file: opens an upload, or starts a
    /// download.
    fn blob_request(
        &mut self,
        route: Route,
        account: Option<RemoteAccountId>,
        request: BlobRequest,
    ) {
        match request {
            BlobRequest::Upload { name, size } => {
                if account.is_some() {
                    self.reply(route, ReplyBody::Failed(RequestFailure::WrongScope));
                    return;
                }
                let Some(device) = self
                    .connections
                    .get(&route.connection)
                    .map(|link| link.device.clone())
                else {
                    return;
                };
                let opened = self.uploads.begin(
                    &device,
                    route.connection,
                    route.request,
                    &name,
                    size,
                    Instant::now(),
                );
                match opened {
                    Ok(upload) => {
                        self.cancels
                            .entry(route)
                            .or_default()
                            .push(Cancellable::Upload);
                        self.reply(route, ReplyBody::UploadReady { upload });
                    }
                    Err(failure) => {
                        log::info!(
                            "connection {}: an upload of {size} bytes was refused: {failure:?}",
                            route.connection
                        );
                        self.reply(route, ReplyBody::Failed(failure));
                    }
                }
            }
            BlobRequest::Snapshot { snapshot, offset } => {
                if let Err(failure) = self.fetch_snapshot(route, account, snapshot, offset) {
                    log::debug!(
                        "connection {}: a snapshot fetch was refused: {failure:?}",
                        route.connection
                    );
                    self.reply(route, ReplyBody::Failed(failure));
                }
            }
            BlobRequest::Fetch { blob } => {
                if let Err(failure) = self.fetch(route, account, blob) {
                    log::debug!(
                        "connection {}: a fetch was refused: {failure:?}",
                        route.connection
                    );
                    self.reply(route, ReplyBody::Failed(failure));
                }
            }
        }
    }

    /// Starts streaming the file `blob` names to the connection that asked.
    fn fetch(
        &mut self,
        route: Route,
        account: Option<RemoteAccountId>,
        blob: BlobRef,
    ) -> Result<(), RequestFailure> {
        let remote = account.ok_or(RequestFailure::WrongScope)?;
        let id = AccountId::parse(&remote.0).ok_or(RequestFailure::UnknownAccount)?;
        let slot = self
            .accounts
            .get(&id)
            .filter(|slot| !slot.removing)
            .ok_or(RequestFailure::UnknownAccount)?;
        if blob.account != remote {
            return Err(RequestFailure::UnknownBlob);
        }
        let path = slot
            .blobs
            .resolve(&blob)
            .ok_or(RequestFailure::UnknownBlob)?;
        let roots = blobs::roots(&slot.dirs);
        let Some(link) = self.connections.get(&route.connection) else {
            return Ok(());
        };
        let running = self
            .cancels
            .iter()
            .filter(|(known, _)| known.connection == route.connection)
            .flat_map(|(_, waiting)| waiting)
            .filter(|cancellable| matches!(cancellable, Cancellable::Fetch(_)))
            .count();
        if running >= MAX_FETCHES {
            return Err(RequestFailure::Busy);
        }
        let sink = link.blobs.clone();
        let inputs = self.inputs.clone();
        let stall = self.blob_stall;
        let task = tokio::spawn(async move {
            let outcome = blobs::stream(route.request.0, path, roots, sink, stall).await;
            let _ = inputs.send(Input::Fetched { route, outcome }).await;
        });
        self.cancels
            .entry(route)
            .or_default()
            .push(Cancellable::Fetch(task.abort_handle()));
        log::debug!(
            "connection {}: fetching a blob of account {id}",
            route.connection
        );
        Ok(())
    }

    /// A download ended: a failure answers its request, a stalled client is
    /// disconnected. One that was cancelled was answered then.
    fn fetched(&mut self, route: Route, outcome: Result<(), FetchEnd>) {
        if !self.take_cancellable(route, |known| matches!(known, Cancellable::Fetch(_))) {
            return;
        }
        match outcome {
            Ok(()) | Err(FetchEnd::Closed) => {}
            Err(FetchEnd::Failed(failure)) => {
                log::debug!(
                    "connection {}: a fetch failed: {failure:?}",
                    route.connection
                );
                self.reply(route, ReplyBody::Failed(failure));
            }
            Err(FetchEnd::Stalled) => {
                log::warn!(
                    "connection {} took no blob chunk for too long and was disconnected",
                    route.connection
                );
                self.disconnect(route.connection);
            }
        }
    }

    /// A connection's upload is whole, or was discarded: answer the request
    /// that opened it.
    fn uploaded(&mut self, connection: ConnectionId, written: Written) {
        let (request, body) = match written {
            Written::Complete { request, upload } => (request, ReplyBody::Uploaded { upload }),
            Written::Failed { request, .. } => {
                (request, ReplyBody::Failed(RequestFailure::UploadBroken))
            }
            Written::More | Written::Unknown => return,
        };
        let route = Route {
            connection,
            request,
        };
        if self.take_cancellable(route, |known| matches!(known, Cancellable::Upload)) {
            self.reply(route, body);
        }
    }

    /// Removes what `which` matches from `route`'s cancellables; whether
    /// there was any.
    fn take_cancellable(&mut self, route: Route, which: impl Fn(&Cancellable) -> bool) -> bool {
        let Some(waiting) = self.cancels.get_mut(&route) else {
            return false;
        };
        let before = waiting.len();
        waiting.retain(|known| !which(known));
        let taken = waiting.len() != before;
        if waiting.is_empty() {
            self.cancels.remove(&route);
        }
        taken
    }

    /// Discards the uploads nobody used for the store's expiry.
    fn expire_uploads(&mut self) {
        let expired = self.uploads.expire(Instant::now());
        if !expired.is_empty() {
            log::debug!("{} uploads expired", expired.len());
            tokio::spawn(remove_dirs(expired));
        }
    }

    /// Starts a new account and answers with its number; its link state
    /// follows, with the QR code for this connection only.
    fn add_account(&mut self, route: Route) {
        if self.accounts.len() + self.removing.len() >= MAX_ACCOUNTS {
            log::warn!("an account was refused: the server holds as many as it may");
            self.reply(route, ReplyBody::Failed(RequestFailure::StoreFull));
            return;
        }
        let known: Vec<AccountId> = self
            .accounts
            .keys()
            .chain(self.removing.iter())
            .cloned()
            .collect();
        let id = match self.data.next_account(&known) {
            Ok(id) => id,
            Err(error) => {
                log::warn!("no number for a new account: {}", error.kind());
                self.reply(route, ReplyBody::Failed(RequestFailure::Storage));
                return;
            }
        };
        if let Err(error) = self.data.account(&id).ensure() {
            log::warn!("account {id} could not be created: {}", error.kind());
            self.reply(route, ReplyBody::Failed(RequestFailure::Storage));
            return;
        }
        let slot = self.open(id);
        slot.linking = Some(route.connection);
        let account = slot.remote.clone();
        log::info!("connection {} added account {}", route.connection, slot.id);
        self.reply(route, ReplyBody::AccountAdded { account });
    }

    /// Hands every event the workers emitted to the connections.
    fn relay(&mut self) {
        let ids: Vec<AccountId> = self.accounts.keys().cloned().collect();
        for id in ids {
            let Some(slot) = self.accounts.get(&id) else {
                continue;
            };
            for event in slot.backend.poll() {
                self.event(&id, event);
            }
        }
        self.announce_changes();
    }

    fn event(&mut self, id: &AccountId, event: Event) {
        let name = event_name(&event);
        if event_class(&event) == EventClass::Local {
            log::trace!("account {id}: {name} stays on the server");
            return;
        }
        let Some(slot) = self.accounts.get_mut(id) else {
            return;
        };
        match &event {
            Event::Link(status) => {
                match status {
                    LinkStatus::Connected => {
                        slot.summary.linked = true;
                        slot.linking = None;
                    }
                    LinkStatus::LoggedOut | LinkStatus::Unlinked { .. } => {
                        slot.summary.linked = false;
                    }
                    _ => {}
                }
                log::info!("account {id}: link {}", status.log_label());
            }
            Event::Me { name, .. } => slot.summary.name = name.clone(),
            _ => {}
        }
        let removed = matches!(event, Event::AccountRemoved);
        let remote = slot.remote.clone();
        let converted = {
            let mut uploads = self.uploads.view(None);
            let mut files = ServerFiles {
                account: &remote,
                blobs: &mut slot.blobs,
                uploads: &mut uploads,
            };
            outbound(event, &mut files)
        };
        let converted = match converted {
            Ok(converted) => converted,
            Err(error) => {
                log::warn!("account {id}: event not sent: {error}");
                return;
            }
        };
        let gates: Vec<(u64, UploadGate)> = converted
            .wiring
            .into_iter()
            .filter_map(|wiring| match wiring {
                Wiring::UploadGate { upload, gate } => Some((upload, gate)),
                Wiring::CancelFlag { .. } | Wiring::RowBlob { .. } | Wiring::Waiting { .. } => None,
            })
            .collect();
        match converted.value {
            Outbound::Broadcast(Broadcast::Link(state)) => self.link(id, &remote, state),
            Outbound::Broadcast(Broadcast::Call(state)) => {
                if let Some((hears, state)) = slot.calls.update(*state) {
                    self.tell_call(id, hears, state);
                }
            }
            Outbound::Broadcast(body) => {
                let frame = Frame::Notice(Notice {
                    account: remote.clone(),
                    after_change: slot.after_change(),
                    body,
                });
                self.deliver_all(&frame);
            }
            Outbound::Reply(ReplyBody::Receipts(receipts)) => {
                let watchers = slot_watchers(&self.accounts, id, &receipts);
                let frame = Frame::Unrequested(Unrequested {
                    account: remote.clone(),
                    body: ReplyBody::Receipts(receipts),
                });
                self.deliver_to(watchers, &frame);
            }
            Outbound::Reply(mut body) => {
                let ended = match &body {
                    ReplyBody::UploadEnded { id } => Some(*id),
                    _ => None,
                };
                match self.routes.route(&remote, &mut body) {
                    Routed::To(route) => {
                        // A long recording is too much for a frame; its
                        // desktop kept the file it came from.
                        if let ReplyBody::SendRefused {
                            unsent: Unsent::Voice(samples),
                            ..
                        } = &mut body
                            && samples.len() > crate::remote::recording::IN_REQUEST
                        {
                            samples.clear();
                        }
                        for (upload, gate) in gates {
                            let waiting = self.cancels.entry(route).or_default();
                            waiting.retain(|known| {
                                !matches!(known, Cancellable::Gate { upload: known, .. } if *known == upload)
                            });
                            waiting.push(Cancellable::Gate { upload, gate });
                        }
                        if let Some(ended) = ended
                            && let Some(waiting) = self.cancels.get_mut(&route)
                        {
                            waiting.retain(|known| {
                                !matches!(known, Cancellable::Gate { upload, .. } if *upload == ended)
                            });
                        }
                        if let ReplyBody::StateReplay(bodies) = &mut body {
                            self.replay_link(id, route.connection, bodies);
                            if let Some(slot) = self.accounts.get(id) {
                                slot.calls.replay(route.connection, bodies);
                            }
                        }
                        self.reply(route, body);
                    }
                    Routed::Everyone => {
                        let frame = Frame::Unrequested(Unrequested {
                            account: remote.clone(),
                            body,
                        });
                        self.deliver_all(&frame);
                    }
                    Routed::Dropped => {
                        log::debug!("account {id}: {name} answers no connection");
                    }
                }
            }
        }
        if removed {
            self.remove(id);
        }
    }

    /// A state replay's link state keeps its QR code and pair code only for
    /// the connection linking the account, as [`Self::link`] sends them.
    fn replay_link(&self, id: &AccountId, connection: ConnectionId, bodies: &mut [Broadcast]) {
        let linking = self
            .accounts
            .get(id)
            .is_some_and(|slot| slot.linking == Some(connection));
        if linking {
            return;
        }
        for body in bodies {
            if let Broadcast::Link(state) = body {
                *state = without_secrets(state);
            }
        }
    }

    /// Relays a link state: whole to the connection linking the account,
    /// without its secrets to the others.
    fn link(&mut self, id: &AccountId, remote: &RemoteAccountId, state: LinkState) {
        let Some(slot) = self.accounts.get_mut(id) else {
            return;
        };
        let public = without_secrets(&state);
        slot.link = Some(public.clone());
        let linking = slot.linking;
        let after_change = slot.after_change();
        let connections: Vec<ConnectionId> = self.connections.keys().copied().collect();
        for connection in connections {
            let body = if Some(connection) == linking {
                state.clone()
            } else {
                public.clone()
            };
            self.deliver(
                connection,
                Frame::Notice(Notice {
                    account: remote.clone(),
                    after_change,
                    body: Broadcast::Link(body),
                }),
            );
        }
    }

    /// The worker has unlinked the account: stop it, then delete its
    /// folders, then its archive key, in the order a desktop removes one.
    fn remove(&mut self, id: &AccountId) {
        let Some(mut slot) = self.accounts.remove(id) else {
            return;
        };
        self.routes.forget_account(&slot.remote);
        self.forget_replicas(id);
        self.removing.insert(slot.id.clone());
        let engine = self.engine.clone();
        let inputs = self.inputs.clone();
        let account = slot.id.clone();
        tokio::task::spawn_blocking(move || {
            slot.backend.shutdown();
            crate::archive::capture::disable(&slot.dirs.archive_db());
            let result = delete_account(engine.as_ref(), &slot.dirs);
            let _ = inputs.blocking_send(Input::Removed { account, result });
        });
    }

    async fn shutdown(&mut self) {
        // Let every connection's task say goodbye: forgetting a connection
        // drops its queues, which ends the task's loop and closes its
        // transport. One that does not finish in time is aborted.
        let connections: Vec<ConnectionId> = self.connections.keys().copied().collect();
        let mut tasks = Vec::with_capacity(connections.len());
        for connection in connections {
            if let Some(link) = self.connections.get(&connection) {
                tasks.push(link.task.clone());
            }
            self.forget(connection);
        }
        // Nobody comes back to a call here: the desktops hear it end.
        self.media.close();
        let deadline = tokio::time::Instant::now() + CONNECTION_GOODBYE;
        while tasks.iter().any(|task| !task.is_finished()) && tokio::time::Instant::now() < deadline
        {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        for task in tasks {
            task.abort();
        }
        let mut backends: Vec<Backend> = std::mem::take(&mut self.accounts)
            .into_values()
            .map(|slot| slot.backend)
            .collect();
        for backend in &mut backends {
            backend.request_shutdown();
        }
        let _ = tokio::task::spawn_blocking(move || {
            let deadline = Instant::now() + Duration::from_secs(10);
            for backend in &mut backends {
                backend.wait_for_shutdown(deadline);
            }
        })
        .await;
        log::info!("hub stopped");
    }
}

/// Deletes a stopped account's folders, then its archive key once its
/// archive is gone, never before.
/// The connections of account `id` following the message `receipts` are
/// for.
fn slot_watchers(
    accounts: &HashMap<AccountId, Slot>,
    id: &AccountId,
    receipts: &crate::model::MessageReceipts,
) -> Vec<ConnectionId> {
    accounts
        .get(id)
        .map(|slot| slot.receipts.watchers(&receipts.chat, &receipts.message))
        .unwrap_or_default()
}

fn delete_account(engine: &dyn Engine, dirs: &AccountDirs) -> Result<(), RemoveFailure> {
    let identity = engine.key_identity(dirs);
    let state = std::fs::remove_dir_all(&dirs.state)
        .err()
        .filter(|error| error.kind() != std::io::ErrorKind::NotFound)
        .map(|error| RemoveFailure::State(error.kind()));
    let cache = std::fs::remove_dir_all(&dirs.cache)
        .err()
        .filter(|error| error.kind() != std::io::ErrorKind::NotFound)
        .map(|error| RemoveFailure::Cache(error.kind()));
    let key = match identity {
        Some(identity) if !dirs.archive_db().exists() => engine
            .forget_key(&identity)
            .err()
            .map(|_| RemoveFailure::Key),
        _ => None,
    };
    match state.or(cache).or(key) {
        Some(failure) => Err(failure),
        None => Ok(()),
    }
}
