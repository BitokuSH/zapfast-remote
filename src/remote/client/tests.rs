//! `Backend::remote` against the Phase 2 hub behind its real TLS listener
//! on 127.0.0.1, the workers replaced by recording backends whose events
//! the tests inject. No WhatsApp and no user data: the accounts are empty
//! folders in temporary directories, and every chat, text, device id and
//! key is a fixture.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::SocketAddr;
use std::path::Path;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::backend::Backend;
use crate::model::AccountId;
use crate::remote::server::{
    Admitted, DataDir, DeviceVerifier, Engine, HubConfig, HubHandle, Identity, ListenerConfig,
    Listening, listen,
};

mod burst;
mod calls;
mod copying;
mod desktops;
mod grace;
mod hop;
mod offline;
mod queries;
mod replica;
mod robust;
mod sending;
mod sound;
mod video;

/// How long a test waits for something that must happen.
const PATIENCE: Duration = Duration::from_secs(10);
/// How long a test waits to be sure something does not happen.
const QUIET: Duration = Duration::from_millis(300);

const DEVICE: &str = "desk-fixture";
/// Another computer of the same person.
const OTHER: &str = "other-desk-fixture";
const KEY: &str = "device-key-fixture";
const CHAT: &str = "100000000001@s.whatsapp.net";

/// One account's stand-in worker.
struct Worker {
    inbox: UnboundedReceiver<Command>,
    /// What came while a desktop attached, for the test to find.
    held: VecDeque<Command>,
    events: std::sync::mpsc::Sender<Event>,
}

impl Worker {
    fn next(&mut self) -> Option<Command> {
        self.held.pop_front().or_else(|| self.inbox.try_recv().ok())
    }
}

/// Recording workers, by account folder.
#[derive(Default)]
struct Fake {
    workers: Mutex<HashMap<String, Worker>>,
}

impl Engine for Fake {
    fn start(&self, dirs: &AccountDirs, _waker: Waker) -> Backend {
        let (backend, inbox, events) = Backend::recording_with_events();
        let worker = Worker {
            inbox,
            held: VecDeque::new(),
            events,
        };
        self.workers
            .lock()
            .unwrap()
            .insert(dirs.id.as_str().to_owned(), worker);
        backend
    }

    fn key_identity(&self, _dirs: &AccountDirs) -> Option<String> {
        None
    }

    fn forget_key(&self, _identity: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// One paired device, which a test may revoke. Counts every handshake.
#[derive(Default)]
struct Devices {
    revoked: Mutex<HashSet<String>>,
    handshakes: AtomicUsize,
    /// The server speaks a newer protocol than any desktop here.
    updated: AtomicBool,
}

impl DeviceVerifier for Devices {
    fn verify(&self, hello: &Hello, _peer: SocketAddr) -> Result<Admitted, Refusal> {
        self.handshakes.fetch_add(1, Ordering::SeqCst);
        if self.updated.load(Ordering::SeqCst) {
            return Err(Refusal::VersionMismatch {
                server: hello.protocol + 1,
                client: hello.protocol,
                update: Side::Client,
            });
        }
        match &hello.device {
            DeviceAuth::Device { device_id, key } if [DEVICE, OTHER].contains(&&*device_id.0) => {
                if self.revoked.lock().unwrap().contains(&device_id.0) {
                    Err(Refusal::Revoked)
                } else if key.expose() == KEY {
                    Ok(Admitted {
                        device: device_id.clone(),
                        issued_key: None,
                    })
                } else {
                    Err(Refusal::UnknownDevice)
                }
            }
            DeviceAuth::Device { .. } => Err(Refusal::UnknownDevice),
            DeviceAuth::Pairing { .. } => Err(Refusal::BadPairingCode),
        }
    }
}

/// A hub with `accounts`, listening on 127.0.0.1, on a runtime of its own.
struct Server {
    runtime: tokio::runtime::Runtime,
    hub: HubHandle,
    listening: Listening,
    fingerprint: Fingerprint,
    fake: Arc<Fake>,
    devices: Arc<Devices>,
    data: DataDir,
    _root: Arc<tempfile::TempDir>,
}

/// A temporary folder for fixture files too large for `/tmp`, under the
/// build's own folder.
fn scratch() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
    std::fs::create_dir_all(&base).unwrap();
    tempfile::tempdir_in(base).unwrap()
}

impl Server {
    fn start(accounts: &[&str]) -> Self {
        Self::start_with(accounts, HubConfig::default())
    }

    fn start_with(accounts: &[&str], config: HubConfig) -> Self {
        let fake = Arc::new(Fake::default());
        Self::start_engine(accounts, config, fake.clone(), fake)
    }

    /// A hub whose workers `engine` starts; `fake` stays empty unless it is
    /// the engine.
    fn start_engine(
        accounts: &[&str],
        config: HubConfig,
        engine: Arc<dyn Engine>,
        fake: Arc<Fake>,
    ) -> Self {
        Self::start_on(
            Arc::new(scratch()),
            "127.0.0.1:0",
            accounts,
            config,
            engine,
            fake,
        )
    }

    /// [`Self::start_engine`] over the data in `root`, listening on
    /// `address`, as a server that starts again does.
    fn start_on(
        root: Arc<tempfile::TempDir>,
        address: &str,
        accounts: &[&str],
        config: HubConfig,
        engine: Arc<dyn Engine>,
        fake: Arc<Fake>,
    ) -> Self {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let data = DataDir::at(root.path());
        for id in accounts {
            data.account(&AccountId((*id).into())).ensure().unwrap();
        }
        let devices = Arc::new(Devices::default());
        let (hub, listening, fingerprint) = runtime.block_on(async {
            let (hub, _task) = crate::remote::server::start(data.clone(), engine, config).unwrap();
            let (identity, _) = Identity::load_or_create(&data.identity_dir()).unwrap();
            let listening = loop {
                let listening = listen(
                    address,
                    &identity,
                    hub.clone(),
                    devices.clone(),
                    ListenerConfig::default(),
                )
                .await
                .unwrap();
                // Another test may have the UDP port of the number picked.
                if listening.has_udp() || !address.ends_with(":0") {
                    break listening;
                }
                listening.stop();
            };
            (hub, listening, identity.fingerprint())
        });
        Self {
            runtime,
            hub,
            listening,
            fingerprint,
            fake,
            devices,
            data,
            _root: root,
        }
    }

    fn config(&self) -> LinkConfig {
        LinkConfig {
            address: self.listening.local_addr().to_string(),
            fingerprint: self.fingerprint,
            credentials: Credentials {
                device_id: DeviceId(DEVICE.into()),
                key: Secret::new(KEY),
            },
            app_version: "test".into(),
            locale: Locale::default(),
            timing: Timing {
                heartbeat: Duration::from_millis(200),
                idle: Duration::from_secs(5),
                backoff_min: Duration::from_millis(20),
                backoff_max: Duration::from_millis(200),
                watch_tick: Duration::from_millis(20),
                replica_hold: Duration::from_millis(500),
                catch_up: Duration::from_secs(5),
            },
        }
    }

    /// Hands `event` to the hub as account `account`'s worker would.
    fn emit(&self, account: &str, event: Event) {
        self.fake.workers.lock().unwrap()[account]
            .events
            .send(event)
            .unwrap();
        self.hub.wake();
    }

    /// The next command account `account`'s worker gets that `wanted`
    /// accepts; others are skipped.
    fn command(&self, account: &str, wanted: impl Fn(&Command) -> bool) -> Command {
        let deadline = Instant::now() + PATIENCE;
        loop {
            if let Some(worker) = self.fake.workers.lock().unwrap().get_mut(account) {
                while let Some(command) = worker.next() {
                    if wanted(&command) {
                        return command;
                    }
                }
            }
            assert!(Instant::now() < deadline, "the worker gets the command");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    /// Waits until the hub knows a desktop that just connected, which its
    /// asking for the state tells. That is a moment after it is welcomed,
    /// and what a worker says in between reaches nobody. Every command stays
    /// for the test. A server without the fake engine is not asked.
    #[track_caller]
    fn attached(&self, account: &str) {
        wait_until("the desktop asks for the state", || {
            let mut workers = self.fake.workers.lock().unwrap();
            let Some(worker) = workers.get_mut(account) else {
                return true;
            };
            while let Ok(command) = worker.inbox.try_recv() {
                let asked = matches!(command, Command::ReplayState);
                worker.held.push_back(command);
                if asked {
                    return true;
                }
            }
            false
        });
    }

    /// Every command account `account`'s worker got so far.
    fn commands(&self, account: &str) -> Vec<Command> {
        let mut workers = self.fake.workers.lock().unwrap();
        let worker = workers.get_mut(account).unwrap();
        std::iter::from_fn(|| worker.next()).collect()
    }

    /// Drops every connection of the paired device, as revoking does.
    fn drop_connections(&self) {
        self.runtime
            .block_on(self.hub.disconnect_devices(vec![DeviceId(DEVICE.into())]));
    }
}

impl Drop for Server {
    fn drop(&mut self) {
        self.listening.stop();
        self.runtime.block_on(self.hub.shutdown());
    }
}

/// A remote account's desktop folders, in a temporary directory.
fn account(server_account: &str, root: &Path) -> RemoteAccount {
    let dirs = crate::paths::AppDirs::under(root).account(&AccountId("7".into()));
    dirs.ensure().unwrap();
    RemoteAccount {
        server_account: RemoteAccountId(server_account.into()),
        dirs,
        locale: Locale::default(),
        replica: None,
    }
}

#[track_caller]
fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

fn connected(link: &RemoteLink) {
    wait_until("the link connects", || link.state().is_connected());
}

/// The next event `backend` delivers that `wanted` accepts.
#[track_caller]
fn event(backend: &Backend, wanted: impl Fn(&Event) -> bool) -> Event {
    let deadline = Instant::now() + PATIENCE;
    loop {
        if let Some(event) = backend.poll().into_iter().find(|event| wanted(event)) {
            return event;
        }
        assert!(Instant::now() < deadline, "the event arrives");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// Whether `backend` delivers an event `wanted` accepts within [`QUIET`].
fn hears(backend: &Backend, wanted: impl Fn(&Event) -> bool) -> bool {
    let deadline = Instant::now() + QUIET;
    while Instant::now() < deadline {
        if backend.poll().iter().any(&wanted) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    false
}

fn typing(chat: &str) -> Event {
    Event::Typing {
        chat: chat.into(),
        sender: chat.into(),
        activity: None,
    }
}

fn is_typing(event: &Event) -> bool {
    matches!(event, Event::Typing { chat, .. } if chat == CHAT)
}

#[test]
fn an_action_reaches_the_worker_and_its_broadcast_comes_back() {
    let server = Server::start(&["1"]);
    let link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let backend = Backend::remote(&link, account("1", folders.path()), Waker::default());
    connected(&link);

    backend.send(Command::SendText {
        chat: CHAT.into(),
        text: "fixture text".into(),
        quoting: None,
        mentions: Vec::new(),
        preview: None,
    });
    let sent = server.command("1", |command| matches!(command, Command::SendText { .. }));
    let Command::SendText { chat, text, .. } = sent else {
        unreachable!()
    };
    assert_eq!((chat.as_str(), text.as_str()), (CHAT, "fixture text"));

    server.emit("1", Event::ChatRemoved { chat: CHAT.into() });
    let removed = event(&backend, |event| matches!(event, Event::ChatRemoved { .. }));
    assert!(matches!(removed, Event::ChatRemoved { chat } if chat == CHAT));
}

#[test]
fn a_query_gets_its_reply() {
    let server = Server::start(&["1"]);
    let link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let backend = Backend::remote(&link, account("1", folders.path()), Waker::default());
    connected(&link);

    backend.send(Command::SearchMessages {
        query: "fixture query".into(),
    });
    server.command(
        "1",
        |command| matches!(command, Command::SearchMessages { query } if query == "fixture query"),
    );
    server.emit(
        "1",
        Event::SearchHits {
            query: "fixture query".into(),
            messages: Vec::new(),
        },
    );
    let hits = event(&backend, |event| matches!(event, Event::SearchHits { .. }));
    assert!(
        matches!(hits, Event::SearchHits { query, messages } if query == "fixture query" && messages.is_empty())
    );
}

#[test]
fn a_local_command_runs_here_and_never_reaches_the_server() {
    let server = Server::start(&["1"]);
    let link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let backend = Backend::remote(&link, account("1", folders.path()), Waker::default());
    connected(&link);
    // Whatever the hub tells the worker on its own as the desktop attaches.
    std::thread::sleep(QUIET);
    let _ = server.commands("1");

    let target: crate::model::AttachmentId = 3;
    backend.send(Command::PreparePicturePreview {
        target,
        width: 2,
        height: 2,
        rgba: Arc::new(vec![255; 16]),
    });
    let ready = event(&backend, |event| {
        matches!(event, Event::PicturePreviewReady { .. })
    });
    let Event::PicturePreviewReady { target: got, image } = ready else {
        unreachable!()
    };
    assert_eq!(got, target);
    assert_eq!(image.expect("a preview").size, [2, 2]);

    // An internal command from the window goes nowhere either.
    backend.send(Command::Relink);
    std::thread::sleep(QUIET);
    assert!(server.commands("1").is_empty());
}

#[test]
fn the_link_reconnects_after_a_drop_and_events_continue() {
    let server = Server::start(&["1"]);
    let link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let backend = Backend::remote(&link, account("1", folders.path()), Waker::default());
    connected(&link);
    backend.send(Command::SetOnline(true));
    server.command("1", |command| matches!(command, Command::SetOnline(true)));

    let mut states = link.watch_state();
    server.drop_connections();
    // The account goes offline with the connection, and online again once
    // the link has dialed again and repeated its presence.
    server.command("1", |command| matches!(command, Command::SetOnline(false)));
    server.command("1", |command| matches!(command, Command::SetOnline(true)));
    connected(&link);
    assert!(
        states.has_changed().unwrap(),
        "the state went through a reconnect"
    );

    server.emit("1", typing(CHAT));
    event(&backend, is_typing);
    // Requests go through the new connection too.
    backend.send(Command::SearchMessages {
        query: "after".into(),
    });
    server.command(
        "1",
        |command| matches!(command, Command::SearchMessages { query } if query == "after"),
    );
    let _ = states.borrow_and_update();
}

/// The presence and typing commands account `account`'s worker got so far.
fn presence_heard(server: &Server, account: &str) -> Vec<String> {
    server
        .commands(account)
        .into_iter()
        .filter(|command| matches!(command, Command::SetOnline(_) | Command::Composing { .. }))
        .map(|command| format!("{command:?}"))
        .collect()
}

#[test]
fn two_desktops_typing_show_one_indicator_until_the_last_one_goes() {
    let server = Server::start(&["1"]);
    let folders = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first_link, first) = desktop(&server, folders.0.path());
    let (second_link, second) = desktop(&server, folders.1.path());
    for backend in [&first, &second] {
        backend.send(Command::SetOnline(true));
        backend.send(Command::Composing {
            chat: CHAT.into(),
            composing: true,
        });
    }
    server.command("1", |command| matches!(command, Command::SetOnline(true)));
    server.command("1", |command| {
        matches!(
            command,
            Command::Composing {
                composing: true,
                ..
            }
        )
    });
    std::thread::sleep(QUIET);
    assert_eq!(
        presence_heard(&server, "1"),
        Vec::<String>::new(),
        "the second desktop's presence and typing add nothing"
    );

    // The first desktop goes: the second still holds both.
    drop(first);
    drop(first_link);
    std::thread::sleep(QUIET);
    assert_eq!(presence_heard(&server, "1"), Vec::<String>::new());

    // The last one goes without a word: the chat pauses, then the account
    // goes offline.
    drop(second);
    drop(second_link);
    let paused = server.command("1", |command| {
        matches!(command, Command::Composing { .. } | Command::SetOnline(_))
    });
    assert!(matches!(
        paused,
        Command::Composing {
            ref chat,
            composing: false
        } if chat == CHAT
    ));
    server.command("1", |command| matches!(command, Command::SetOnline(false)));
}

fn group_receipts(message: &str) -> Event {
    Event::Receipts(crate::model::MessageReceipts {
        chat: "120363000000000042@g.us".into(),
        message: message.into(),
        recipients: Vec::new(),
    })
}

fn receipts_for(message: &str) -> impl Fn(&Event) -> bool + '_ {
    move |event| matches!(event, Event::Receipts(receipts) if receipts.message == message)
}

fn is_followed<'a>(wanted: &'a [&'a str]) -> impl Fn(&Command) -> bool + 'a {
    move |command| {
        matches!(command, Command::WatchReceiptsOf(list)
            if list.iter().map(|(_, message)| message.as_str()).collect::<Vec<_>>() == wanted)
    }
}

/// Two desktops with "Message info" open on different group messages each
/// hear their own message's receipts, and follow them again after a
/// reconnect without the window asking twice.
#[test]
fn each_desktop_follows_its_own_receipts_across_a_reconnect() {
    let server = Server::start(&["1"]);
    let folders = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (first_link, first) = desktop(&server, folders.0.path());
    let (_second_link, second) = desktop(&server, folders.1.path());
    let group = "120363000000000042@g.us";
    first.send(Command::WatchReceipts(Some((group.into(), "m".into()))));
    server.command("1", is_followed(&["m"]));
    second.send(Command::WatchReceipts(Some((group.into(), "n".into()))));
    server.command("1", is_followed(&["m", "n"]));

    server.emit("1", group_receipts("m"));
    event(&first, receipts_for("m"));
    assert!(!hears(&second, receipts_for("m")));
    server.emit("1", group_receipts("n"));
    event(&second, receipts_for("n"));
    assert!(!hears(&first, receipts_for("n")));

    // Both connections drop: the hub lets go of both messages, and each
    // link follows its window's message again once it is back.
    server.drop_connections();
    server.command("1", is_followed(&[]));
    connected(&first_link);
    wait_until("both desktops follow again", || {
        server
            .commands("1")
            .iter()
            .any(|command| matches!(command, Command::WatchReceiptsOf(list) if list.len() == 2))
    });
    server.emit("1", group_receipts("m"));
    event(&first, receipts_for("m"));
    assert!(!hears(&second, receipts_for("m")));

    // Closing the dialog stops following.
    first.send(Command::WatchReceipts(None));
    server.command("1", is_followed(&["n"]));
    server.emit("1", group_receipts("m"));
    assert!(!hears(&first, receipts_for("m")));
}

#[test]
fn a_revoked_device_stops_for_good() {
    let server = Server::start(&["1"]);
    let link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let backend = Backend::remote(&link, account("1", folders.path()), Waker::default());
    connected(&link);

    server.devices.revoked.lock().unwrap().insert(DEVICE.into());
    server.drop_connections();
    wait_until("the link stops", || {
        matches!(link.state(), ServerState::Stopped(Stop::Revoked))
    });
    let handshakes = server.devices.handshakes.load(Ordering::SeqCst);
    // Many backoff periods later it has not dialed again.
    std::thread::sleep(Duration::from_millis(600));
    assert_eq!(server.devices.handshakes.load(Ordering::SeqCst), handshakes);
    link.reconnect_now();
    std::thread::sleep(QUIET);
    assert_eq!(server.devices.handshakes.load(Ordering::SeqCst), handshakes);
    assert!(matches!(link.state(), ServerState::Stopped(Stop::Revoked)));

    // An action the person takes is answered, not queued.
    backend.send(Command::SendText {
        chat: CHAT.into(),
        text: "fixture text".into(),
        quoting: None,
        mentions: Vec::new(),
        preview: None,
    });
    event(&backend, |event| matches!(event, Event::Error(_)));
}

/// A wake handle that notes whether the window would be repainted.
struct Wakes {
    #[cfg(feature = "gui")]
    ctx: egui::Context,
    #[cfg(not(feature = "gui"))]
    count: Arc<AtomicUsize>,
}

impl Wakes {
    fn new() -> (Waker, Self) {
        #[cfg(feature = "gui")]
        {
            let waker = Waker::default();
            let ctx = egui::Context::default();
            waker.attach(&ctx);
            (waker, Self { ctx })
        }
        #[cfg(not(feature = "gui"))]
        {
            let count = Arc::new(AtomicUsize::new(0));
            let counted = count.clone();
            let waker = Waker::new(move || {
                counted.fetch_add(1, Ordering::SeqCst);
            });
            (waker, Self { count })
        }
    }

    /// Whether the window was woken since it last drew a frame.
    fn woken(&self) -> bool {
        #[cfg(feature = "gui")]
        {
            self.ctx.has_requested_repaint()
        }
        #[cfg(not(feature = "gui"))]
        {
            self.count.load(Ordering::SeqCst) > 0
        }
    }

    /// Draws a frame, as the window does after a wake.
    fn drawn(&self) {
        #[cfg(feature = "gui")]
        {
            let mut frame = self.ctx.run_ui(Default::default(), |_| {});
            // Nothing paints it.
            frame.textures_delta.clear();
        }
        #[cfg(not(feature = "gui"))]
        self.count.store(0, Ordering::SeqCst);
    }
}

/// The window draws the connection (step 3.5), so each change of it wakes
/// the window: no repaint timer polls the state.
#[test]
fn a_change_of_the_connection_wakes_the_window() {
    let server = Server::start(&["1"]);
    let link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let (waker, wakes) = Wakes::new();
    let _backend = Backend::remote(&link, account("1", folders.path()), waker);
    connected(&link);
    assert_eq!(link.reach(), Reach::Up);
    wait_until("the opening settles", || {
        std::thread::sleep(Duration::from_millis(60));
        wakes.drawn();
        std::thread::sleep(Duration::from_millis(60));
        !wakes.woken()
    });

    // The connection drops and the link tries again.
    server.drop_connections();
    wait_until("the window is told", || wakes.woken());
    wait_until("the link is back", || link.reach() == Reach::Up);

    // Then the server refuses this computer for good.
    wait_until("the window is quiet", || {
        std::thread::sleep(Duration::from_millis(60));
        wakes.drawn();
        !wakes.woken()
    });
    server.devices.revoked.lock().unwrap().insert(DEVICE.into());
    server.drop_connections();
    wait_until("the link stops", || {
        link.reach() == Reach::Stopped(Stop::Revoked)
    });
    assert!(wakes.woken(), "the stop reaches the window");
}

#[test]
fn two_accounts_on_one_link_hear_only_their_own() {
    let server = Server::start(&["1", "2"]);
    let link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let first = Backend::remote(&link, account("1", folders.path()), Waker::default());
    let second = Backend::remote(&link, account("2", folders.path()), Waker::default());
    connected(&link);
    let ServerState::Connected { accounts } = link.state() else {
        unreachable!()
    };
    assert_eq!(accounts.len(), 2);
    server.attached("1");
    server.attached("2");

    server.emit("2", typing(CHAT));
    event(&second, is_typing);
    assert!(!hears(&first, is_typing));

    server.emit("1", typing(CHAT));
    event(&first, is_typing);
    assert!(!hears(&second, is_typing));

    // Each one's commands reach its own worker.
    second.send(Command::SearchMessages {
        query: "second".into(),
    });
    server.command(
        "2",
        |command| matches!(command, Command::SearchMessages { query } if query == "second"),
    );
    assert!(
        !server
            .commands("1")
            .iter()
            .any(|command| matches!(command, Command::SearchMessages { .. }))
    );
}

#[test]
fn a_closed_backend_lets_its_account_go() {
    let server = Server::start(&["1"]);
    let link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let mut backend = Backend::remote(&link, account("1", folders.path()), Waker::default());
    connected(&link);
    backend.shutdown();
    // A later account on the same server attaches afresh and hears it.
    let again = Backend::remote(&link, account("1", folders.path()), Waker::default());
    std::thread::sleep(QUIET);
    server.emit("1", typing(CHAT));
    event(&again, is_typing);
}

#[test]
fn backoff_doubles_up_to_its_cap_with_jitter() {
    let timing = Timing {
        backoff_min: Duration::from_millis(100),
        backoff_max: Duration::from_secs(1),
        ..Timing::default()
    };
    for _ in 0..50 {
        let first = backoff(1, &timing);
        assert!(first >= Duration::from_millis(50) && first <= Duration::from_millis(100));
        let third = backoff(3, &timing);
        assert!(third >= Duration::from_millis(200) && third <= Duration::from_millis(400));
        let late = backoff(40, &timing);
        assert!(late >= Duration::from_millis(500) && late <= Duration::from_secs(1));
    }
}

#[test]
fn every_command_a_person_took_is_an_action() {
    use crate::remote::classify::COMMANDS;
    let named = [
        "ReplyInteractive",
        "Forward",
        "CreatePoll",
        "VotePoll",
        "EditText",
        "Revoke",
        "DeleteLocal",
        "React",
        "CreateGroup",
        "SetProfile",
        "SetGroupName",
        "SetGroupDescription",
        "SetGroupPicture",
        "StartCall",
    ];
    for name in named {
        let row = COMMANDS.iter().find(|row| row.variant == name);
        assert!(row.is_some(), "{name} is not a command");
        assert!(told_by_person(name));
    }
    // What the window asks for by itself is never refused out loud.
    for name in ["MarkRead", "ChatOpened", "FetchAvatar", "SetOnline"] {
        assert!(!told_by_person(name), "{name}");
    }
}

#[test]
fn only_refusals_retrying_cannot_change_stop_the_link() {
    let stops = |error: ConnectError| matches!(after_failure(&error), After::Stop(_));
    assert!(stops(ConnectError::Refused(Refusal::Revoked)));
    assert!(stops(ConnectError::Refused(Refusal::UnknownDevice)));
    assert!(stops(ConnectError::Refused(Refusal::VersionMismatch {
        server: 2,
        client: 1,
        update: Side::Client,
    })));
    assert!(stops(ConnectError::WrongCertificate));
    assert!(!stops(ConnectError::Refused(Refusal::Unavailable)));
    assert!(!stops(ConnectError::TimedOut));
    assert!(!stops(ConnectError::Network(
        std::io::ErrorKind::ConnectionRefused
    )));
    let After::Retry { at_least } = after_failure(&ConnectError::Refused(Refusal::RateLimited {
        retry_after_secs: 7,
    })) else {
        panic!("a rate limit is waited out");
    };
    assert_eq!(at_least, Duration::from_secs(7));
}

#[test]
fn debug_shows_no_key_or_address() {
    let server_address = "192.0.2.7:47130";
    let config = LinkConfig {
        address: server_address.into(),
        fingerprint: Fingerprint([7; 32]),
        credentials: Credentials {
            device_id: DeviceId(DEVICE.into()),
            key: Secret::new(KEY),
        },
        app_version: "test".into(),
        locale: Locale::default(),
        timing: Timing::default(),
    };
    let printed = format!("{config:?}");
    assert!(!printed.contains(KEY));
    assert!(!printed.contains(server_address));
    assert!(printed.contains(DEVICE));
    let state = ServerState::Connected {
        accounts: vec![crate::remote::wire::AccountSummary {
            account: RemoteAccountId("1".into()),
            name: Some("Fixture Name".into()),
            linked: true,
        }],
    };
    assert_eq!(format!("{state:?}"), "Connected(1)");
}

/// A second desktop's link to the same server, as another paired computer
/// would open it.
fn second_desktop(server: &Server) -> RemoteLink {
    RemoteLink::connect(server.config())
}

fn chat_list(name: &str) -> Event {
    Event::Chats(vec![crate::model::Chat::new(CHAT.into(), name.into())])
}

fn is_replay(event: &Event) -> bool {
    matches!(event, Event::StateReplay(_))
}

#[test]
fn an_attaching_account_gets_the_state_and_the_others_do_not() {
    let server = Server::start(&["1"]);
    let first_link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let first = Backend::remote(&first_link, account("1", folders.path()), Waker::default());
    connected(&first_link);
    server.command("1", |command| matches!(command, Command::ReplayState));
    server.emit(
        "1",
        Event::StateReplay(vec![
            Event::Link(crate::backend::LinkStatus::Connected),
            chat_list("Fixture Chat"),
        ]),
    );
    let Event::StateReplay(replayed) = event(&first, is_replay) else {
        unreachable!()
    };
    assert!(matches!(
        replayed.as_slice(),
        [Event::Link(crate::backend::LinkStatus::Connected), Event::Chats(chats)]
            if chats.len() == 1 && chats[0].id == CHAT
    ));

    // A second desktop attaches: its replay reaches it alone, with the QR
    // code left out, since that desktop is not the one linking.
    let second_link = second_desktop(&server);
    let second = Backend::remote(&second_link, account("1", folders.path()), Waker::default());
    connected(&second_link);
    server.command("1", |command| matches!(command, Command::ReplayState));
    server.emit(
        "1",
        Event::StateReplay(vec![
            Event::Link(crate::backend::LinkStatus::Unlinked {
                qr: Some("qr-fixture".into()),
                pair_code: None,
                pairing_phone: None,
            }),
            chat_list("Fixture Chat"),
        ]),
    );
    let Event::StateReplay(replayed) = event(&second, is_replay) else {
        unreachable!()
    };
    assert!(matches!(
        replayed.first(),
        Some(Event::Link(crate::backend::LinkStatus::Unlinked {
            qr: None,
            ..
        }))
    ));
    assert!(!hears(&first, is_replay), "the first desktop has its state");

    // A replay nobody asked for goes nowhere.
    server.emit("1", Event::StateReplay(vec![chat_list("Unasked")]));
    assert!(!hears(&first, is_replay));
    assert!(!hears(&second, is_replay));
}

#[test]
fn a_reconnect_asks_for_the_state_again() {
    let server = Server::start(&["1"]);
    let link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let backend = Backend::remote(&link, account("1", folders.path()), Waker::default());
    connected(&link);
    server.command("1", |command| matches!(command, Command::ReplayState));
    server.drop_connections();
    server.command("1", |command| matches!(command, Command::ReplayState));
    server.emit("1", Event::StateReplay(vec![chat_list("Again")]));
    event(&backend, is_replay);
}

#[test]
fn a_chat_opens_and_pages_through_the_server() {
    let server = Server::start(&["1"]);
    let link = RemoteLink::connect(server.config());
    let folders = tempfile::tempdir().unwrap();
    let backend = Backend::remote(&link, account("1", folders.path()), Waker::default());
    connected(&link);

    backend.send(Command::LoadChat {
        chat: CHAT.into(),
        before: None,
    });
    server.command(
        "1",
        |command| matches!(command, Command::LoadChat { chat, before: None } if chat == CHAT),
    );
    server.emit(
        "1",
        Event::Messages {
            chat: CHAT.into(),
            messages: Vec::new(),
            older: false,
            complete: true,
        },
    );
    server.emit(
        "1",
        Event::Stars {
            chat: CHAT.into(),
            ids: vec!["fixture-id".into()],
        },
    );
    let mut heard = Vec::new();
    wait_until("the page and its stars arrive", || {
        heard.extend(backend.poll());
        heard.iter().any(
            |event| matches!(event, Event::Messages { chat, older: false, .. } if chat == CHAT),
        ) && heard
            .iter()
            .any(|event| matches!(event, Event::Stars { chat, .. } if chat == CHAT))
    });

    // An older page from the archive, then from the phone.
    backend.send(Command::LoadChat {
        chat: CHAT.into(),
        before: Some((1_700_000_000, "fixture-id".into())),
    });
    server.command("1", |command| {
        matches!(
            command,
            Command::LoadChat {
                before: Some(_),
                ..
            }
        )
    });
    server.emit(
        "1",
        Event::Messages {
            chat: CHAT.into(),
            messages: Vec::new(),
            older: true,
            complete: true,
        },
    );
    event(&backend, |event| {
        matches!(event, Event::Messages { older: true, .. })
    });
    backend.send(Command::FetchOlder {
        chat: CHAT.into(),
        explicit: true,
    });
    server.command(
        "1",
        |command| matches!(command, Command::FetchOlder { chat, explicit: true } if chat == CHAT),
    );
}

#[test]
fn unlinking_on_the_server_reaches_every_desktop() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let here_link = RemoteLink::connect(server.config());
    let here = Backend::remote(&here_link, account("1", folders.path()), Waker::default());
    connected(&here_link);
    server.attached("1");
    let there_link = second_desktop(&server);
    let there = Backend::remote(&there_link, account("1", folders.path()), Waker::default());
    connected(&there_link);
    server.attached("1");

    here.send(Command::RemoveAccount);
    server.command("1", |command| matches!(command, Command::RemoveAccount));
    server.emit("1", Event::AccountRemoved);
    event(&here, |event| matches!(event, Event::AccountRemoved));
    event(&there, |event| matches!(event, Event::AccountRemoved));
}

#[test]
fn two_accounts_of_one_server_share_one_link() {
    use super::servers::{MemoryCredentials, ServerLinks, ServerRegistry};
    let server = Server::start(&["1", "2"]);
    let config = server.config();
    let mut registry = ServerRegistry::default();
    let id = registry.add("Fixture server".into());
    let credentials = MemoryCredentials::default();
    super::servers::CredentialStore::save(
        &credentials,
        &id,
        super::servers::ServerSecrets {
            address: config.address.clone(),
            fingerprint: config.fingerprint,
            credentials: config.credentials.clone(),
        },
    )
    .unwrap();
    let mut links = ServerLinks::new(registry, Arc::new(credentials)).with_timing(config.timing);
    let folders = tempfile::tempdir().unwrap();
    let dirs = |number: &str| {
        let dirs = crate::paths::AppDirs::under(folders.path()).account(&AccountId(number.into()));
        dirs.ensure().unwrap();
        dirs
    };
    let place = |account: &str| crate::settings::RemoteAccountRef {
        server: id.0.clone(),
        account: account.into(),
    };
    let first = links
        .open(&place("1"), dirs("5"), Locale::default(), Waker::default())
        .unwrap();
    let second = links
        .open(&place("2"), dirs("6"), Locale::default(), Waker::default())
        .unwrap();
    assert_eq!(links.open_links(), 1);
    let link = links.link(&id, Locale::default()).unwrap();
    connected(&link);
    std::thread::sleep(QUIET);
    assert_eq!(server.devices.handshakes.load(Ordering::SeqCst), 1);

    server.emit("2", typing(CHAT));
    event(&second, is_typing);
    assert!(!hears(&first, is_typing));
    // Neither made a session or an archive on this computer.
    for number in ["5", "6"] {
        let dirs = dirs(number);
        assert!(!dirs.session_db().exists());
        assert!(!dirs.archive_db().exists());
    }
}

#[test]
fn a_link_request_is_answered_by_the_server_or_refused_while_offline() {
    let server = Server::start(&["1"]);
    let link = RemoteLink::connect(server.config());
    connected(&link);
    let (answers, answered) = std::sync::mpsc::channel();
    let sender = answers.clone();
    link.request(None, Action::ListAccounts, move |reply| {
        sender.send(reply).unwrap();
    });
    let reply = answered.recv_timeout(PATIENCE).unwrap();
    assert!(
        matches!(&reply, Ok(ReplyBody::Accounts { accounts }) if accounts.len() == 1 && accounts[0].account.0 == "1"),
        "{reply:?}"
    );
    // A server-wide action naming an account is refused by the server.
    let sender = answers.clone();
    link.request(
        Some(RemoteAccountId("1".into())),
        Action::ListAccounts,
        move |reply| sender.send(reply).unwrap(),
    );
    assert!(matches!(
        answered.recv_timeout(PATIENCE).unwrap(),
        Err(RequestError::Failed(RequestFailure::WrongScope))
    ));

    drop(server);
    wait_until("the link notices", || !link.state().is_connected());
    link.request(None, Action::AddAccount, move |reply| {
        answers.send(reply).unwrap();
    });
    assert!(matches!(
        answered.recv_timeout(PATIENCE).unwrap(),
        Err(RequestError::NotConnected)
    ));
}

// Media (step 3.4): fixture files only, written by the tests.

/// Account `id`'s folders on the server.
fn server_dirs(server: &Server, id: &str) -> AccountDirs {
    server.data.account(&AccountId(id.into()))
}

/// A fixture file of `len` bytes, each byte its offset's low bits.
fn fixture(path: &Path, len: usize) -> Vec<u8> {
    let bytes: Vec<u8> = (0..len).map(|at| (at % 251) as u8).collect();
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    std::fs::write(path, &bytes).unwrap();
    bytes
}

/// Every event `backend` delivers until one `last` accepts, that one
/// included.
#[track_caller]
fn events_until(backend: &Backend, last: impl Fn(&Event) -> bool) -> Vec<Event> {
    let deadline = Instant::now() + PATIENCE;
    let mut seen = Vec::new();
    loop {
        // The whole batch is kept: what came with the last one is not lost.
        let batch = backend.poll();
        let done = batch.iter().any(&last);
        seen.extend(batch);
        if done {
            return seen;
        }
        assert!(Instant::now() < deadline, "the event arrives");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// A downloaded attachment, as the server's worker reports it.
fn media_event(message: &str, path: &Path) -> Event {
    Event::Media {
        card: None,
        chat: CHAT.into(),
        message: message.into(),
        result: Ok(path.to_path_buf()),
    }
}

fn is_media(message: &str) -> impl Fn(&Event) -> bool + '_ {
    move |event| matches!(event, Event::Media { message: id, .. } if id == message)
}

fn download(message: &str, manual: bool) -> Command {
    Command::Download {
        manual,
        card: None,
        chat: CHAT.into(),
        message: message.into(),
    }
}

/// `backend`'s window asks for the file of `message`, which the server's
/// worker hears of.
#[track_caller]
fn asks_for(server: &Server, backend: &Backend, message: &str) {
    backend.send(download(message, true));
    server.command(
        "1",
        |command| matches!(command, Command::Download { message: id, .. } if id == message),
    );
}

/// The local path a `Media` event hands the window.
fn media_path(event: &Event) -> PathBuf {
    match event {
        Event::Media {
            result: Ok(path), ..
        } => path.clone(),
        other => panic!("not a downloaded file: {other:?}"),
    }
}

/// A connected desktop with account 1 of `server`, its folders in `root`.
fn desktop(server: &Server, root: &Path) -> (RemoteLink, Backend) {
    let desktop = desktop_with(server.config(), root);
    server.attached("1");
    desktop
}

fn desktop_with(config: LinkConfig, root: &Path) -> (RemoteLink, Backend) {
    let link = RemoteLink::connect(config);
    let backend = Backend::remote(&link, account("1", root), Waker::default());
    connected(&link);
    (link, backend)
}

#[test]
fn a_downloaded_attachment_is_fetched_and_the_window_gets_a_local_copy() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    let on_server = server_dirs(&server, "1").media_cache_dir().join("m1.jpg");
    let bytes = fixture(&on_server, 600 * 1024);

    asks_for(&server, &backend, "m1");
    server.emit("1", media_event("m1", &on_server));
    let seen = events_until(&backend, is_media("m1"));
    let local = media_path(seen.last().unwrap());
    assert!(local.starts_with(account("1", folders.path()).dirs.media_cache_dir()));
    assert_eq!(local.extension().unwrap(), "jpg", "the server's extension");
    assert_eq!(std::fs::read(&local).unwrap(), bytes);
    // The ring moved with the chunks, up to the whole file.
    let rings: Vec<u8> = seen
        .iter()
        .filter_map(|event| match event {
            Event::DownloadProgress {
                chat,
                message,
                percent,
            } if chat == CHAT && message == "m1" => Some(*percent),
            _ => None,
        })
        .collect();
    assert!(rings.len() >= 3, "a ring for each chunk: {rings:?}");
    assert!(rings.windows(2).all(|pair| pair[0] < pair[1]));
    assert_eq!(rings.last(), Some(&100));

    // The same file named again comes from the copy: the server's is gone,
    // so a second fetch would fail.
    std::fs::remove_file(&on_server).unwrap();
    server.emit("1", media_event("m1", &on_server));
    let again = event(&backend, is_media("m1"));
    assert_eq!(media_path(&again), local);
    // The window asking for it again is answered from the copy too.
    backend.send(Command::Download {
        manual: true,
        card: None,
        chat: CHAT.into(),
        message: "m1".into(),
    });
    assert_eq!(media_path(&event(&backend, is_media("m1"))), local);
    std::thread::sleep(QUIET);
    assert!(
        !server
            .commands("1")
            .iter()
            .any(|command| matches!(command, Command::Download { .. }))
    );
}

#[test]
fn more_fetches_than_the_server_runs_at_once_all_arrive() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    let cache = server_dirs(&server, "1").media_cache_dir();
    let mut expected = HashMap::new();
    for index in 0..20 {
        let id = format!("m{index}");
        let path = cache.join(format!("{id}.png"));
        expected.insert(id.clone(), fixture(&path, 300 * 1024 + index));
        asks_for(&server, &backend, &id);
        server.emit("1", media_event(&id, &path));
    }
    let mut arrived = HashMap::new();
    let deadline = Instant::now() + PATIENCE;
    while arrived.len() < expected.len() {
        for event in backend.poll() {
            if let Event::Media { message, .. } = &event {
                arrived.insert(message.clone(), std::fs::read(media_path(&event)).unwrap());
            }
        }
        assert!(Instant::now() < deadline, "every file arrives");
        std::thread::sleep(Duration::from_millis(2));
    }
    assert_eq!(arrived, expected);
}

#[test]
fn a_file_gone_from_the_server_fails_for_the_bubble_to_retry() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    let gone = server_dirs(&server, "1").media_cache_dir().join("gone.jpg");

    asks_for(&server, &backend, "m1");
    server.emit("1", media_event("m1", &gone));
    let failed = event(&backend, is_media("m1"));
    let Event::Media {
        result: Err(text), ..
    } = failed
    else {
        panic!("a failure: {failed:?}")
    };
    assert_eq!(text, words(Locale::default(), Words::FetchFailed));
    // Never a toast.
    assert!(!hears(&backend, |event| matches!(event, Event::Error(_))));
}

#[test]
fn a_message_deleted_mid_fetch_cancels_it() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    let on_server = server_dirs(&server, "1").media_cache_dir().join("big.mp4");
    fixture(&on_server, 8 * 1024 * 1024);

    asks_for(&server, &backend, "m1");
    server.emit("1", media_event("m1", &on_server));
    server.emit(
        "1",
        Event::MessageDeleted {
            chat: CHAT.into(),
            id: "m1".into(),
        },
    );
    event(&backend, |event| {
        matches!(event, Event::MessageDeleted { .. })
    });
    assert!(!hears(&backend, is_media("m1")));
    // Nothing of it stays here, whole or partial.
    let kept = walk(&account("1", folders.path()).dirs.cache);
    assert!(kept.is_empty(), "{} files left", kept.len());
    // The connection carries on.
    server.emit("1", typing(CHAT));
    event(&backend, is_typing);
}

/// Every file under `dir`.
fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut folders = vec![dir.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder).into_iter().flatten().flatten() {
            if entry.file_type().unwrap().is_dir() {
                folders.push(entry.path());
            } else {
                files.push(entry.path());
            }
        }
    }
    files
}

/// A message with a picture whose file is at `path` on the server, of
/// declared size `size`.
fn picture(id: &str, path: &Path, size: u64) -> crate::model::Message {
    crate::model::Message {
        id: id.into(),
        chat: CHAT.into(),
        sender: CHAT.into(),
        sender_name: None,
        from_me: false,
        timestamp: 1,
        history_order: None,
        content: crate::model::Content::Image {
            caption: None,
            media: crate::model::Media {
                mime: "image/png".into(),
                size,
                width: None,
                height: None,
                album: None,
                path: Some(path.to_path_buf()),
                state: crate::model::MediaState::Idle,
            },
            motion: None,
        },
        status: crate::model::Delivery::None,
        delivered_at: None,
        read_at: None,
        quoted: None,
        reactions: Vec::new(),
        edited: false,
        mentions: Vec::new(),
        forwarded: false,
        thumbnail: None,
    }
}

#[test]
fn a_page_of_messages_fetches_small_files_and_big_ones_when_asked() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    backend.copy_by_itself(true);
    let cache = server_dirs(&server, "1").media_cache_dir();
    let small = cache.join("small.png");
    let small_bytes = fixture(&small, 1000);
    let big = cache.join("big.png");
    let big_bytes = fixture(&big, 2000);
    let over_limit = crate::model::ATTACHMENT_DOWNLOAD_LIMIT + 1;

    server.emit(
        "1",
        Event::Messages {
            chat: CHAT.into(),
            messages: vec![
                picture("small", &small, 1000),
                picture("big", &big, over_limit),
            ],
            older: false,
            complete: true,
        },
    );
    // The small file may come in the same batch as the page.
    let mut seen = events_until(&backend, |event| matches!(event, Event::Messages { .. }));
    let Some(Event::Messages { messages, .. }) = seen
        .iter()
        .find(|event| matches!(event, Event::Messages { .. }))
    else {
        unreachable!()
    };
    assert!(
        messages
            .iter()
            .all(|message| message.content.media().unwrap().path.is_none()),
        "the page comes at once, without the files"
    );
    if !seen.iter().any(is_media("small")) {
        seen.extend(events_until(&backend, is_media("small")));
    }
    let fetched = seen.into_iter().find(is_media("small")).unwrap();
    assert_eq!(std::fs::read(media_path(&fetched)).unwrap(), small_bytes);
    assert!(
        !hears(&backend, is_media("big")),
        "over the automatic limit"
    );

    // The person clicks it: the server's copy comes, and the server is not
    // asked to download it again.
    backend.send(Command::Download {
        manual: true,
        card: None,
        chat: CHAT.into(),
        message: "big".into(),
    });
    let fetched = event(&backend, is_media("big"));
    assert_eq!(std::fs::read(media_path(&fetched)).unwrap(), big_bytes);
    std::thread::sleep(QUIET);
    assert!(
        !server
            .commands("1")
            .iter()
            .any(|command| matches!(command, Command::Download { .. }))
    );

    // A copy gone from here is fetched again; once the server's is gone
    // too, the server is asked to download it again.
    std::fs::remove_file(&big).unwrap();
    let local = media_path(&fetched);
    std::fs::remove_file(&local).unwrap();
    backend.send(Command::AttachmentMissing {
        chat: CHAT.into(),
        message: "big".into(),
        card: None,
        path: local,
    });
    let asked = server.command("1", |command| matches!(command, Command::Download { .. }));
    assert!(matches!(asked, Command::Download { message, .. } if message == "big"));
}

#[test]
fn avatars_and_stickers_come_as_local_copies_and_a_sticker_goes_back_by_its_blob() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    let dirs = server_dirs(&server, "1");
    let avatar = dirs.avatar_file(CHAT, false);
    let avatar_bytes = fixture(&avatar, 4000);
    let sticker = dirs.sticker_cache_dir().join("fixture.webp");
    let sticker_bytes = fixture(&sticker, 3000);

    server.emit(
        "1",
        Event::Avatar {
            id: CHAT.into(),
            full: false,
            path: Some(avatar.clone()),
        },
    );
    let got = event(&backend, |event| matches!(event, Event::Avatar { .. }));
    let Event::Avatar {
        path: Some(local), ..
    } = got
    else {
        panic!("a picture: {got:?}")
    };
    assert!(local.starts_with(account("1", folders.path()).dirs.avatar_cache_dir()));
    assert_eq!(std::fs::read(&local).unwrap(), avatar_bytes);

    server.emit(
        "1",
        Event::Stickers {
            favorites: vec![sticker.clone()],
            packs: Vec::new(),
            recent: Vec::new(),
            received: Vec::new(),
            emojis: HashMap::from([(sticker.clone(), vec!["fixture-emoji".to_owned()])]),
        },
    );
    let got = event(&backend, |event| matches!(event, Event::Stickers { .. }));
    let Event::Stickers {
        favorites, emojis, ..
    } = got
    else {
        unreachable!()
    };
    assert_eq!(favorites.len(), 1);
    let local = favorites[0].clone();
    assert_eq!(std::fs::read(&local).unwrap(), sticker_bytes);
    assert_eq!(local.extension().unwrap(), "webp");
    assert_eq!(emojis[&local], vec!["fixture-emoji".to_owned()]);

    // Sending it names the server's own file; nothing is uploaded.
    backend.send(Command::SendSticker {
        chat: CHAT.into(),
        path: local,
        quoting: None,
    });
    let sent = server.command("1", |command| {
        matches!(command, Command::SendSticker { .. })
    });
    let Command::SendSticker { path, .. } = sent else {
        unreachable!()
    };
    assert_eq!(path, sticker);
}

/// The worker's `SendFiles` that `send` leads to.
fn send_files(chat: &str, paths: Vec<PathBuf>) -> Command {
    Command::SendFiles {
        chat: chat.into(),
        paths,
        documents: true,
        view_once: false,
        caption: Some("fixture caption".into()),
        mentions: Vec::new(),
        quoting: None,
    }
}

#[test]
fn an_attachment_is_uploaded_before_its_send_reaches_the_server() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    let files = scratch();
    let first = files.path().join("report fixture.pdf");
    let first_bytes = fixture(&first, 700 * 1024);
    let second = files.path().join("empty.txt");
    let second_bytes = fixture(&second, 0);

    backend.send(send_files(CHAT, vec![first.clone(), second.clone()]));
    let sent = server.command("1", |command| matches!(command, Command::SendFiles { .. }));
    let Command::SendFiles {
        paths,
        documents,
        caption,
        ..
    } = sent
    else {
        unreachable!()
    };
    assert!(documents);
    assert_eq!(caption.as_deref(), Some("fixture caption"));
    assert_eq!(paths.len(), 2);
    assert!(
        paths
            .iter()
            .all(|path| path.starts_with(server.data.uploads_dir()))
    );
    assert_eq!(paths[0].file_name().unwrap(), "report fixture.pdf");
    assert_eq!(std::fs::read(&paths[0]).unwrap(), first_bytes);
    assert_eq!(std::fs::read(&paths[1]).unwrap(), second_bytes);

    // Each attachment had its strip, from 0 to the whole file, then ended.
    let mut seen = Vec::new();
    while seen
        .iter()
        .filter(|event| matches!(event, Event::UploadEnded { .. }))
        .count()
        < 2
    {
        seen.extend(events_until(&backend, |event| {
            matches!(event, Event::UploadEnded { .. })
        }));
    }
    let percents: Vec<(u64, u8)> = seen
        .iter()
        .filter_map(|event| match event {
            Event::UploadProgress { id, percent, .. } => Some((*id, *percent)),
            _ => None,
        })
        .collect();
    let strips: HashSet<u64> = percents.iter().map(|(id, _)| *id).collect();
    assert_eq!(strips.len(), 2);
    for strip in strips {
        let mine: Vec<u8> = percents
            .iter()
            .filter(|(id, _)| *id == strip)
            .map(|(_, percent)| *percent)
            .collect();
        assert_eq!(mine.first(), Some(&0));
        assert_eq!(mine.last(), Some(&100));
    }
}

#[test]
fn cancelling_an_upload_sends_nothing() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    let files = scratch();
    let file = files.path().join("long.mp4");
    fixture(&file, 16 * 1024 * 1024);

    backend.send(send_files(CHAT, vec![file]));
    // Cancelled the moment its strip shows.
    let deadline = Instant::now() + PATIENCE;
    let (id, gate) = 'strip: loop {
        for event in backend.poll() {
            if let Event::UploadProgress { id, gate, .. } = event {
                break 'strip (id, gate);
            }
        }
        assert!(Instant::now() < deadline, "the strip shows");
        std::hint::spin_loop();
    };
    assert!(gate.cancel());
    event(
        &backend,
        |event| matches!(event, Event::UploadEnded { id: ended } if *ended == id),
    );
    std::thread::sleep(QUIET);
    assert!(
        !server
            .commands("1")
            .iter()
            .any(|command| matches!(command, Command::SendFiles { .. }))
    );
    assert!(!hears(&backend, |event| matches!(
        event,
        Event::SendRefused { .. } | Event::Error(_)
    )));
}

#[test]
fn a_file_too_large_for_the_server_is_handed_back() {
    let config = HubConfig {
        uploads: crate::remote::server::uploads::UploadLimits {
            per_file: 1000,
            ..Default::default()
        },
        ..Default::default()
    };
    let server = Server::start_with(&["1"], config);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    let files = scratch();
    let file = files.path().join("large.bin");
    fixture(&file, 5000);

    backend.send(send_files(CHAT, vec![file.clone()]));
    let refused = event(&backend, |event| matches!(event, Event::SendRefused { .. }));
    let Event::SendRefused {
        chat,
        unsent,
        reason,
        ..
    } = refused
    else {
        unreachable!()
    };
    assert_eq!(chat, CHAT);
    assert_eq!(reason, crate::backend::Refusal::TooLargeForServer);
    assert!(matches!(
        unsent,
        crate::backend::Unsent::Files { paths, documents: true, caption: Some(_), .. } if paths == vec![file]
    ));
    assert!(
        !server
            .commands("1")
            .iter()
            .any(|command| matches!(command, Command::SendFiles { .. }))
    );
}

#[test]
fn the_media_cache_is_measured_and_emptied_here() {
    let server = Server::start(&["1"]);
    let folders = tempfile::tempdir().unwrap();
    let (_link, backend) = desktop(&server, folders.path());
    let on_server = server_dirs(&server, "1").media_cache_dir().join("m1.jpg");
    fixture(&on_server, 5000);
    asks_for(&server, &backend, "m1");
    server.emit("1", media_event("m1", &on_server));
    let local = media_path(&event(&backend, is_media("m1")));
    // The replica counts too, and clearing leaves it (step 5.7).
    let replica = crate::remote::replica::path(&account("1", folders.path()).dirs);
    fixture(&replica, 3000);
    fixture(
        &std::path::PathBuf::from(format!("{}-wal", replica.display())),
        1000,
    );

    backend.send(Command::LoadStorageStats { token: 4 });
    let measured = event(&backend, |event| {
        matches!(event, Event::StorageStats { .. })
    });
    let Event::StorageStats {
        stats: Some(stats),
        token: 4,
        cleared: false,
    } = measured
    else {
        panic!("a measurement: {measured:?}")
    };
    assert_eq!(stats.files_total(), 1);
    assert_eq!(stats.replica_bytes, 4000);

    backend.send(Command::ClearMediaCache { token: 5 });
    let cleared = event(&backend, |event| {
        matches!(event, Event::StorageStats { .. })
    });
    assert!(matches!(
        cleared,
        Event::StorageStats {
            cleared: true,
            token: 5,
            ..
        }
    ));
    assert!(!local.exists());
    assert!(replica.exists(), "clearing the media keeps the replica");
    // Asked for again, it is fetched again rather than taken as cached.
    asks_for(&server, &backend, "m1");
    server.emit("1", media_event("m1", &on_server));
    let again = media_path(&event(&backend, is_media("m1")));
    assert!(again.exists());
}
