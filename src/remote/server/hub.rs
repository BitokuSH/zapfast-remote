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
//! Presence: the worker is told the account is online while any connection
//! last said so, and offline once none does or the last such connection
//! goes away, so the server never holds an account online on its own
//! (ADR-006). Heartbeats, typing and the rest of Phase 4 build on this.
//!
//! Logs name connections, devices and accounts by the hub's numbers, and
//! requests and events by their variant names; never a chat, a message, a
//! number, a key or a QR code (ADR-015).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::error::TrySendError;
use tokio::sync::{Notify, mpsc, oneshot};
use tokio::task::AbortHandle;

use super::ConnectionId;
use super::data::DataDir;
use super::engine::Engine;
use super::files::{NoUploads, Published};
use super::routes::{Route, Routed, Routes};
use crate::backend::{Backend, Command, Event, LinkStatus, Waker};
use crate::model::{AccountId, UploadGate};
use crate::paths::AccountDirs;
use crate::remote::classify::{EventClass, event_class, event_name};
use crate::remote::codec::{Channel, Message};
use crate::remote::convert::{ConvertError, Outbound, ServerFiles, Wiring, command_for, outbound};
use crate::remote::transport::Transport;
use crate::remote::wire::{
    AccountSummary, Action, Broadcast, DeviceId, Frame, FrameError, LinkState, Notice, Pong,
    RemoteAccountId, Reply, ReplyBody, Request, RequestBody, RequestFailure, Unrequested,
};

/// How many messages wait for a connection before it counts as too slow
/// and is disconnected.
pub const OUTGOING_QUEUE: usize = 256;

/// How many frames from all connections wait for the hub; a connection's
/// reader waits while it is full.
const INPUT_QUEUE: usize = 256;

/// With a window in the build the worker's waker repaints it and cannot
/// call the hub, so the hub looks for events this often instead.
#[cfg(feature = "gui")]
const POLL_WITHOUT_WAKER: Option<Duration> = Some(Duration::from_millis(50));
#[cfg(not(feature = "gui"))]
const POLL_WITHOUT_WAKER: Option<Duration> = None;

/// How the hub is set up.
#[derive(Clone, Copy, Debug)]
pub struct HubConfig {
    /// Each connection's outgoing queue, in messages, at least one.
    pub queue: usize,
}

impl Default for HubConfig {
    fn default() -> Self {
        Self {
            queue: OUTGOING_QUEUE,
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
            "the data directory could not be read: {}",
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
        queue: mpsc::Sender<Message>,
        task: AbortHandle,
        start: oneshot::Sender<()>,
        registered: oneshot::Sender<()>,
    },
    Frame(ConnectionId, Frame),
    Closed(ConnectionId),
    Accounts(oneshot::Sender<Vec<AccountSummary>>),
    /// Devices that were revoked: their connections are dropped.
    Revoked(Vec<DeviceId>),
    Removed {
        account: AccountId,
        result: Result<(), RemoveFailure>,
    },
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
}

impl HubHandle {
    /// Hands the hub an authenticated connection from `device`. The hub
    /// sends it each account's link state, then what follows. Returns once
    /// the hub has it, so nothing broadcast after this is missed; `None`
    /// once the hub has stopped.
    pub async fn attach<T>(&self, transport: T, device: DeviceId) -> Option<ConnectionId>
    where
        T: Transport + Send + 'static,
    {
        let connection = ConnectionId(self.next_connection.fetch_add(1, Ordering::Relaxed));
        let (queue, outgoing) = mpsc::channel(self.queue.max(1));
        let (start, started) = oneshot::channel();
        let (registered, known) = oneshot::channel();
        let inputs = self.inputs.clone();
        let task = tokio::spawn(serve(connection, transport, outgoing, inputs, started));
        let attached = Input::Attached {
            connection,
            device,
            queue,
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

/// One connection's own task: its frames into the hub, its queue out.
async fn serve<T: Transport>(
    connection: ConnectionId,
    mut transport: T,
    mut outgoing: mpsc::Receiver<Message>,
    inputs: mpsc::Sender<Input>,
    started: oneshot::Receiver<()>,
) {
    if started.await.is_ok() {
        loop {
            tokio::select! {
                message = outgoing.recv() => match message {
                    Some(message) => {
                        if transport.send(message).await.is_err() {
                            break;
                        }
                    }
                    None => break,
                },
                received = transport.receive() => match received {
                    Ok(Message::Frame { frame, .. }) => {
                        if inputs.send(Input::Frame(connection, frame)).await.is_err() {
                            break;
                        }
                    }
                    // Uploads are step 2.5; until then a chunk is unexpected.
                    Ok(Message::Blob(_)) => {
                        let frame = Frame::Error(FrameError::Unexpected);
                        let channel = Channel::of(&frame);
                        let _ = transport.send(Message::Frame { channel, frame }).await;
                        break;
                    }
                    Err(_) => break,
                },
            }
        }
    }
    transport.close().await;
    let _ = inputs.send(Input::Closed(connection)).await;
}

/// A connection as the hub keeps it.
struct Connection {
    device: DeviceId,
    queue: mpsc::Sender<Message>,
    task: AbortHandle,
}

/// What a `Cancel` of a request stops.
enum Cancellable {
    Flag(Arc<AtomicBool>),
    Gate { upload: u64, gate: UploadGate },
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
    /// Each connection's last `SetOnline`.
    online: HashMap<ConnectionId, bool>,
    /// What the worker was last told.
    told_online: bool,
    /// Whether a `RemoveAccount` is in flight.
    removing: bool,
}

impl Slot {
    fn new(id: AccountId, dirs: AccountDirs, backend: Backend) -> Self {
        let remote = RemoteAccountId(id.as_str().to_owned());
        let linked = dirs.session_db().exists();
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
            online: HashMap::new(),
            told_online: false,
            removing: false,
        }
    }

    /// Tells the worker whether any connection wants the account online,
    /// when that changed.
    fn update_presence(&mut self) {
        let wanted = self.online.values().any(|online| *online);
        if wanted != self.told_online {
            self.told_online = wanted;
            self.backend.send(Command::SetOnline(wanted));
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
    notify: Arc<Notify>,
    inputs: mpsc::Sender<Input>,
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
    let notify = Arc::new(Notify::new());
    let (inputs, received) = mpsc::channel(INPUT_QUEUE);
    let mut hub = Hub {
        data,
        engine,
        accounts: HashMap::new(),
        removing: HashSet::new(),
        connections: BTreeMap::new(),
        routes: Routes::default(),
        cancels: HashMap::new(),
        notify: notify.clone(),
        inputs: inputs.clone(),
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
    };
    let task = tokio::spawn(hub.run(received));
    Ok((handle, task))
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

fn frame_message(frame: Frame) -> Message {
    Message::Frame {
        channel: Channel::of(&frame),
        frame,
    }
}

impl Hub {
    async fn run(mut self, mut inputs: mpsc::Receiver<Input>) {
        let notify = self.notify.clone();
        let mut poll = POLL_WITHOUT_WAKER.map(tokio::time::interval);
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
            }
        }
        self.shutdown().await;
    }

    /// Starts the worker of account `id`, whose folders exist.
    fn open(&mut self, id: AccountId) -> &mut Slot {
        let dirs = self.data.account(&id);
        let backend = self.engine.start(&dirs, worker_waker(&self.notify));
        log::info!("account {id} started");
        self.accounts
            .entry(id.clone())
            .or_insert_with(|| Slot::new(id, dirs, backend))
    }

    fn input(&mut self, input: Input) {
        match input {
            Input::Attached {
                connection,
                device,
                queue,
                task,
                start,
                registered,
            } => {
                log::info!("connection {connection} attached for device {}", device.0);
                self.connections.insert(
                    connection,
                    Connection {
                        device,
                        queue,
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
                                after_change: None,
                                body: Broadcast::Link(state),
                            })
                        })
                    })
                    .collect();
                for frame in links {
                    self.deliver(connection, frame);
                }
                let _ = start.send(());
                let _ = registered.send(());
            }
            Input::Frame(connection, frame) => self.frame(connection, frame),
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
        let Some(link) = self.connections.get(&connection) else {
            return;
        };
        match link.queue.try_send(frame_message(frame)) {
            Ok(()) => {}
            Err(TrySendError::Full(_)) => {
                log::warn!("connection {connection} is too slow and was disconnected");
                self.disconnect(connection);
            }
            Err(TrySendError::Closed(_)) => self.disconnect(connection),
        }
    }

    /// Queues `frame` for every connection.
    fn deliver_all(&mut self, frame: &Frame) {
        let connections: Vec<ConnectionId> = self.connections.keys().copied().collect();
        for connection in connections {
            self.deliver(connection, frame.clone());
        }
    }

    fn reply(&mut self, route: Route, body: ReplyBody) {
        self.deliver(
            route.connection,
            Frame::Reply(Reply {
                id: route.request,
                body,
            }),
        );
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
        self.routes.forget_connection(connection);
        self.cancels
            .retain(|route, _| route.connection != connection);
        for slot in self.accounts.values_mut() {
            if slot.linking == Some(connection) {
                slot.linking = None;
            }
            slot.online.remove(&connection);
            slot.update_presence();
        }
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
                for cancellable in self.cancels.remove(&route).unwrap_or_default() {
                    match cancellable {
                        Cancellable::Flag(flag) => flag.store(true, Ordering::SeqCst),
                        Cancellable::Gate { gate, .. } => {
                            gate.cancel();
                        }
                    }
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
            | Frame::Error(_) => {
                log::warn!("connection {connection} sent an unexpected frame");
                self.deliver(connection, Frame::Error(FrameError::Unexpected));
                // Let the error go out before the connection closes.
                self.connections.remove(&connection);
                self.forget(connection);
            }
        }
    }

    fn request(&mut self, connection: ConnectionId, mut request: Request) {
        let route = Route {
            connection,
            request: request.id,
        };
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
        self.routes
            .expect(&remote, route, &mut request.body, Instant::now());
        let Some(slot) = self.accounts.get_mut(&id) else {
            return;
        };
        let converted = {
            let mut uploads = NoUploads;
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
                slot.online.insert(connection, online);
                slot.update_presence();
            }
            Command::RemoveAccount => {
                slot.removing = true;
                slot.backend.send(Command::RemoveAccount);
            }
            command => {
                if matches!(command, Command::PairWithPhone { .. }) {
                    slot.linking = Some(connection);
                }
                slot.backend.send(command);
            }
        }
    }

    /// Starts a new account and answers with its number; its link state
    /// follows, with the QR code for this connection only.
    fn add_account(&mut self, route: Route) {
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
            let mut uploads = NoUploads;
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
                Wiring::CancelFlag { .. } => None,
            })
            .collect();
        match converted.value {
            Outbound::Broadcast(Broadcast::Link(state)) => self.link(id, &remote, state),
            Outbound::Broadcast(body) => {
                let frame = Frame::Notice(Notice {
                    account: remote.clone(),
                    after_change: None,
                    body,
                });
                self.deliver_all(&frame);
            }
            Outbound::Reply(mut body) => {
                let ended = match &body {
                    ReplyBody::UploadEnded { id } => Some(*id),
                    _ => None,
                };
                match self.routes.route(&remote, &mut body) {
                    Routed::To(route) => {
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

    /// Relays a link state: whole to the connection linking the account,
    /// without its secrets to the others.
    fn link(&mut self, id: &AccountId, remote: &RemoteAccountId, state: LinkState) {
        let Some(slot) = self.accounts.get_mut(id) else {
            return;
        };
        let public = without_secrets(&state);
        slot.link = Some(public.clone());
        let linking = slot.linking;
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
                    after_change: None,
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
        self.removing.insert(slot.id.clone());
        let engine = self.engine.clone();
        let inputs = self.inputs.clone();
        let account = slot.id.clone();
        tokio::task::spawn_blocking(move || {
            slot.backend.shutdown();
            let result = delete_account(engine.as_ref(), &slot.dirs);
            let _ = inputs.blocking_send(Input::Removed { account, result });
        });
    }

    async fn shutdown(&mut self) {
        let connections: Vec<ConnectionId> = self.connections.keys().copied().collect();
        for connection in connections {
            self.disconnect(connection);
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
