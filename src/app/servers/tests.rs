//! Pairing, forgetting and adding accounts on servers from the window. The
//! tests that talk to a server run the Phase 2 hub and its real device store
//! behind the TLS listener on 127.0.0.1, with recording workers instead of
//! WhatsApp; every account, code and key is a fixture.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::*;
use crate::backend::{Backend, Command};
use crate::model::Action;
use crate::paths::AppDirs;
use crate::remote::client::Credentials;
use crate::remote::client::servers::{
    CredentialStore, MemoryCredentials, ServerLinks, ServerRegistry, ServerSecrets,
};
use crate::remote::tls::Fingerprint;
use crate::remote::wire::{DeviceId, Secret};
use crate::settings::{AccountSettings, Settings};

/// How long a test waits for something that must happen.
const PATIENCE: Duration = Duration::from_secs(10);

fn wait_until(what: &str, mut condition: impl FnMut() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !condition() {
        assert!(Instant::now() < deadline, "timed out waiting: {what}");
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// A window with one local account and the given servers' links.
fn window(root: &std::path::Path, links: ServerLinks) -> App {
    let (mut app, _) = App::headless(AppDirs::under(root), Settings::default());
    app.remotes.links = links;
    app
}

/// Applies `action` as the window would after a frame.
fn apply(app: &mut App, action: Action) {
    app.apply(action, &egui::Context::default());
}

#[test]
fn text_that_is_not_a_secret_is_refused_before_anything_is_dialed() {
    let root = tempfile::tempdir().unwrap();
    let mut app = window(root.path(), ServerLinks::default());
    app.remotes.window.secret = "zapfast-remote:1:***".into();
    apply(&mut app, Action::PairServer);
    assert_eq!(app.remotes.window.pairing, None);
    assert!(matches!(
        app.remotes.window.error,
        Some(PairError::BadSecret(_))
    ));
    assert!(app.remotes.links.registry().servers.is_empty());
}

#[test]
fn forgetting_a_server_forgets_its_accounts_here_and_asks_it_nothing() {
    let root = tempfile::tempdir().unwrap();
    let mut registry = ServerRegistry::default();
    let server = registry.add("Home".into());
    let other = registry.add("Office".into());
    let credentials = Arc::new(MemoryCredentials::default());
    for id in [&server, &other] {
        credentials
            .save(
                id,
                ServerSecrets {
                    address: "192.0.2.1:47130".into(),
                    fingerprint: Fingerprint([1; 32]),
                    credentials: Credentials {
                        device_id: DeviceId("desk-fixture".into()),
                        key: Secret::new("device-key-fixture"),
                    },
                },
            )
            .unwrap();
    }
    let mut app = window(root.path(), ServerLinks::new(registry, credentials.clone()));
    let mut recorders = Vec::new();
    let mut folders = Vec::new();
    for (server, account) in [(&server, "1"), (&server, "2"), (&other, "1")] {
        let id = app
            .roster
            .allocate_remote(RemoteAccountRef {
                server: server.0.clone(),
                account: account.into(),
            })
            .unwrap();
        let mut opened =
            crate::account::Account::detached(&app.dirs, id.clone(), AccountSettings::default())
                .unwrap()
                .0;
        let (backend, commands) = Backend::recording();
        opened.backend = backend;
        folders.push(opened.dirs.state.clone());
        recorders.push(commands);
        app.accounts.push(opened);
    }
    app.active = 1;

    apply(&mut app, Action::ForgetServer(server.0.clone()));
    assert_eq!(
        app.accounts.len(),
        2,
        "the local account and the other server's"
    );
    assert!(!folders[0].exists() && !folders[1].exists());
    assert!(folders[2].exists());
    for commands in &mut recorders[..2] {
        let sent: Vec<Command> = std::iter::from_fn(|| commands.try_recv().ok()).collect();
        assert!(
            !sent
                .iter()
                .any(|command| matches!(command, Command::RemoveAccount | Command::Unlink)),
            "the server keeps the account for other desktops"
        );
    }
    assert_eq!(app.roster.remote.len(), 1);
    assert!(app.remotes.links.registry().get(&server).is_none());
    assert!(app.remotes.links.registry().get(&other).is_some());
    wait_until("the key is deleted", || {
        credentials.secrets(&server).is_none()
    });
    assert!(credentials.secrets(&other).is_some());
    assert!(app.files.flush(PATIENCE));
    let saved = ServerRegistry::load(&app.dirs.servers_file()).unwrap();
    assert_eq!(saved.servers.len(), 1);
}

/// Files a replica (with its SQLite side files and an install under way)
/// and a cached picture for the account in `dirs`, the replica's key in
/// `keys`; the key's keyring name.
fn leave_files(
    dirs: &crate::paths::AccountDirs,
    keys: &crate::remote::replica::ReplicaKeys,
) -> String {
    use crate::remote::replica::{ReplicaKeys, path};
    let replica = path(dirs);
    keys.key(&replica).unwrap();
    let identity = ReplicaKeys::identity_of(&replica).unwrap();
    assert!(keys.holds(&identity));
    for suffix in ["", "-wal", "-shm"] {
        std::fs::write(format!("{}{suffix}", replica.display()), b"fixture").unwrap();
    }
    for staging in crate::archive::replica::staging_files(&replica) {
        std::fs::write(staging, b"fixture").unwrap();
    }
    let media = dirs.media_cache_dir().join("server/attachment/00");
    std::fs::create_dir_all(&media).unwrap();
    std::fs::write(media.join("f4.jpg"), b"jpeg").unwrap();
    identity
}

/// Every file under `dirs`' folders, by path.
fn left(dirs: &crate::paths::AccountDirs) -> Vec<std::path::PathBuf> {
    fn walk(folder: &std::path::Path, found: &mut Vec<std::path::PathBuf>) {
        for entry in std::fs::read_dir(folder).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                walk(&path, found);
            } else {
                found.push(path);
            }
        }
    }
    let mut found = Vec::new();
    walk(&dirs.state, &mut found);
    walk(&dirs.cache, &mut found);
    found
}

/// Removing a server's account here, or forgetting its server, leaves
/// nothing of it behind (step 5.7): its replica with its side and staging
/// files, its media cache, its replica key, and with the server the
/// server's credentials, each only after the backend stopped and the
/// files went.
#[test]
fn removing_a_server_account_or_its_server_leaves_nothing_behind() {
    let root = tempfile::tempdir().unwrap();
    let mut registry = ServerRegistry::default();
    let server = registry.add("Home".into());
    let credentials = Arc::new(MemoryCredentials::default());
    credentials
        .save(
            &server,
            ServerSecrets {
                address: "192.0.2.1:47130".into(),
                fingerprint: Fingerprint([1; 32]),
                credentials: Credentials {
                    device_id: DeviceId("desk-fixture".into()),
                    key: Secret::new("device-key-fixture"),
                },
            },
        )
        .unwrap();
    let keys = crate::remote::replica::ReplicaKeys::memory();
    let links = ServerLinks::new(registry, credentials.clone()).with_replica_keys(keys.clone());
    let mut app = window(root.path(), links);
    let mut opened = Vec::new();
    for account in ["1", "2", "3"] {
        let id = app
            .roster
            .allocate_remote(RemoteAccountRef {
                server: server.0.clone(),
                account: account.into(),
            })
            .unwrap();
        let dirs = app.dirs.account(&id);
        dirs.ensure().unwrap();
        let identity = leave_files(&dirs, &keys);
        opened.push((id, dirs, identity));
    }
    // The third account is not open in this window: its files go too.
    for (id, _, _) in &opened[..2] {
        let mut account =
            crate::account::Account::detached(&app.dirs, id.clone(), AccountSettings::default())
                .unwrap()
                .0;
        account.backend = Backend::recording().0;
        app.accounts.push(account);
    }

    let (first, dirs, identity) = &opened[0];
    apply(&mut app, Action::RemoveAccount(first.clone()));
    assert!(left(dirs).is_empty(), "{:?}", left(dirs));
    assert!(!keys.holds(identity), "the replica key is gone");
    assert!(keys.holds(&opened[1].2), "the others' keys stay");
    assert!(credentials.secrets(&server).is_some(), "the server stays");

    apply(&mut app, Action::ForgetServer(server.0.clone()));
    for (_, dirs, identity) in &opened[1..] {
        assert!(left(dirs).is_empty(), "{:?}", left(dirs));
        assert!(!keys.holds(identity), "the replica key is gone");
    }
    wait_until("the server's key is deleted", || {
        credentials.secrets(&server).is_none()
    });
    assert_eq!(app.accounts.len(), 1, "the local account alone");
}

/// The linking screen's question holds a local account that never started,
/// so no code is asked of WhatsApp; choosing this computer starts it.
#[test]
fn this_computers_whatsapp_waits_until_it_is_chosen() {
    use crate::backend::Waker;
    use crate::model::LinkPlace;
    let root = tempfile::tempdir().unwrap();
    let (backend, mut started) = Backend::detached_with_startup();
    let mut app = App::with_backend(
        AppDirs::under(root.path()),
        Settings::default(),
        backend,
        Waker::default(),
    );
    app.ask_link_place();
    assert!(app.choosing_link_place());
    assert!(app.take_startups().is_empty());
    apply(&mut app, Action::ChooseLinkPlace(LinkPlace::Server));
    assert!(app.choosing_link_place());
    assert!(app.take_startups().is_empty());
    apply(&mut app, Action::ChooseLinkPlace(LinkPlace::Here));
    assert!(!app.choosing_link_place());
    for startup in app.take_startups() {
        startup.send(()).unwrap();
    }
    assert_eq!(started.try_recv(), Ok(()));
}

/// An account that has something on disk is no first start: it starts at
/// once, and is never the blank one a server's account replaces.
#[test]
fn an_account_already_here_is_neither_held_nor_replaced() {
    use crate::backend::Waker;
    let root = tempfile::tempdir().unwrap();
    let (backend, _started) = Backend::detached_with_startup();
    let mut app = App::with_backend(
        AppDirs::under(root.path()),
        Settings::default(),
        backend,
        Waker::default(),
    );
    std::fs::write(app.account().dirs.archive_db(), b"fixture").unwrap();
    app.ask_link_place();
    if cfg!(feature = "local") {
        assert!(!app.choosing_link_place());
    }
    assert_eq!(app.take_startups().len(), 1);

    let id = app
        .roster
        .allocate_remote(RemoteAccountRef {
            server: "s1".into(),
            account: "1".into(),
        })
        .unwrap();
    let mut account = crate::account::Account::detached(&app.dirs, id, AccountSettings::default())
        .unwrap()
        .0;
    account.link = crate::backend::LinkStatus::Connected;
    app.accounts.push(account);
    app.active = 1;
    app.link_place_tick();
    assert_eq!(app.accounts.len(), 2);
    assert!(app.accounts[0].dirs.archive_db().exists());
}

#[test]
fn a_servers_state_reads_as_words() {
    use crate::remote::client::Stop;
    let locale = crate::i18n::Locale::English;
    assert_eq!(
        state_text(
            locale,
            Some(&ServerState::Connected {
                accounts: Vec::new()
            })
        ),
        ("Connected".to_owned(), false)
    );
    let (revoked, trouble) = state_text(locale, Some(&ServerState::Stopped(Stop::Revoked)));
    assert!(trouble && revoked.contains("revoked"), "{revoked}");
    let (waiting, trouble) = state_text(
        locale,
        Some(&ServerState::Waiting {
            attempt: 3,
            retry_in: Duration::from_secs(8),
        }),
    );
    assert!(trouble && waiting.contains('8'), "{waiting}");
    assert!(state_text(locale, None).1);
    assert_eq!(server_name("192.0.2.4:47130"), "192.0.2.4");
    assert_eq!(server_name("[::1]:47130"), "::1");
    assert_eq!(server_name("home.example:1"), "home.example");
}

#[cfg(feature = "server")]
mod live {
    use std::collections::HashMap;
    use std::sync::Mutex;

    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::backend::Event;
    use crate::backend::{LinkStatus, Waker};
    use crate::model::AccountId;
    use crate::paths::AccountDirs;
    use crate::remote::client::Timing;
    use crate::remote::client::{LinkConfig, RemoteAccount, RemoteLink};
    use crate::remote::server::{
        DataDir, DeviceStore, Engine, HubConfig, HubHandle, Identity, ListenerConfig, Listening,
        listen,
    };
    use crate::remote::wire::RemoteAccountId;

    fn timing() -> Timing {
        Timing {
            heartbeat: Duration::from_millis(200),
            idle: Duration::from_secs(5),
            backoff_min: Duration::from_millis(20),
            backoff_max: Duration::from_millis(200),
            watch_tick: Duration::from_millis(20),
            replica_hold: Duration::from_millis(500),
            catch_up: Duration::from_secs(5),
        }
    }

    /// Lets the window take in what came back until `done` holds.
    fn settle(app: &mut App, what: &str, mut done: impl FnMut(&App) -> bool) {
        wait_until(what, || {
            app.handle_events();
            done(app)
        });
    }

    /// One account's stand-in worker.
    struct Worker {
        inbox: UnboundedReceiver<Command>,
        events: std::sync::mpsc::Sender<Event>,
    }

    /// Recording workers, by account folder.
    #[derive(Default)]
    struct Fake {
        workers: Mutex<HashMap<String, Worker>>,
    }

    impl Engine for Fake {
        fn start(&self, dirs: &AccountDirs, _waker: Waker) -> Backend {
            let (backend, inbox, events) = Backend::recording_with_events();
            self.workers
                .lock()
                .unwrap()
                .insert(dirs.id.as_str().to_owned(), Worker { inbox, events });
            backend
        }

        fn key_identity(&self, _dirs: &AccountDirs) -> Option<String> {
            None
        }

        fn forget_key(&self, _identity: &str) -> anyhow::Result<()> {
            Ok(())
        }
    }

    /// A hub with its real device store, listening on 127.0.0.1.
    struct Server {
        runtime: tokio::runtime::Runtime,
        hub: HubHandle,
        listening: Listening,
        fingerprint: Fingerprint,
        devices: Arc<DeviceStore>,
        fake: Arc<Fake>,
        _root: tempfile::TempDir,
    }

    impl Server {
        fn start(accounts: &[&str]) -> Self {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(2)
                .enable_all()
                .build()
                .unwrap();
            let root = tempfile::tempdir().unwrap();
            let data = DataDir::at(root.path().join("data"));
            data.ensure().unwrap();
            for id in accounts {
                data.account(&AccountId((*id).into())).ensure().unwrap();
            }
            let devices = Arc::new(DeviceStore::open(&root.path().join("devices")).unwrap());
            let fake = Arc::new(Fake::default());
            let (hub, listening, fingerprint) = runtime.block_on(async {
                let (hub, _task) =
                    crate::remote::server::start(data.clone(), fake.clone(), HubConfig::default())
                        .unwrap();
                let (identity, _) = Identity::load_or_create(&data.identity_dir()).unwrap();
                let listening = listen(
                    "127.0.0.1:0",
                    &identity,
                    hub.clone(),
                    devices.clone(),
                    ListenerConfig::default(),
                )
                .await
                .unwrap();
                (hub, listening, identity.fingerprint())
            });
            Self {
                runtime,
                hub,
                listening,
                fingerprint,
                devices,
                fake,
                _root: root,
            }
        }

        /// A fresh pairing secret's text, as `zapfast-server pair` prints it.
        fn secret(&self) -> String {
            self.devices
                .create_code(&self.listening.local_addr().to_string(), self.fingerprint)
                .unwrap()
                .to_text()
                .to_string()
        }

        /// Hands `event` to the hub as account `account`'s worker would.
        fn emit(&self, account: &str, event: Event) {
            self.fake.workers.lock().unwrap()[account]
                .events
                .send(event)
                .unwrap();
            self.hub.wake();
        }

        /// Waits for account `account`'s worker to get a command `wanted`
        /// accepts; others are skipped.
        fn command(&self, account: &str, wanted: impl Fn(&Command) -> bool) {
            wait_until("the worker gets the command", || {
                let mut workers = self.fake.workers.lock().unwrap();
                let Some(worker) = workers.get_mut(account) else {
                    return false;
                };
                while let Ok(command) = worker.inbox.try_recv() {
                    if wanted(&command) {
                        return true;
                    }
                }
                false
            });
        }
    }

    impl Drop for Server {
        fn drop(&mut self) {
            self.listening.stop();
            self.runtime.block_on(self.hub.shutdown());
        }
    }

    /// A window paired with `server` from its Settings page.
    fn paired_window(server: &Server, root: &std::path::Path) -> App {
        let mut app = window(root, ServerLinks::default().with_timing(timing()));
        app.remotes.window.secret = server.secret();
        app.remotes.window.device_name = Some("Desk fixture".into());
        apply(&mut app, Action::PairServer);
        settle(&mut app, "the pairing ends", |app| {
            app.remotes.window.pairing.is_none()
        });
        assert_eq!(app.remotes.window.error, None);
        wait_until("the link connects", || {
            app.remotes
                .links
                .state(&first_server())
                .is_some_and(|state| state.is_connected())
        });
        app
    }

    fn first_server() -> ServerId {
        ServerId("s1".into())
    }

    #[test]
    fn pairing_from_settings_keeps_the_key_and_lists_the_server() {
        let server = Server::start(&[]);
        let root = tempfile::tempdir().unwrap();
        let secret = server.secret();
        let mut app = window(root.path(), ServerLinks::default().with_timing(timing()));
        app.remotes.window.secret = secret.clone();
        app.remotes.window.device_name = Some("Desk fixture".into());
        apply(&mut app, Action::PairServer);
        assert!(app.remotes.window.pairing.is_some());
        settle(&mut app, "the pairing ends", |app| {
            app.remotes.window.pairing.is_none()
        });
        assert_eq!(app.remotes.window.error, None);
        assert!(app.remotes.window.secret.is_empty(), "the secret is wiped");
        let id = first_server();
        let listed = app.remotes.links.registry().get(&id).unwrap();
        assert_eq!(listed.name, "127.0.0.1");
        let secrets = app.remotes.links.credentials().secrets(&id).unwrap();
        assert_eq!(secrets.fingerprint, server.fingerprint);
        assert_eq!(secrets.address, server.listening.local_addr().to_string());
        let devices = server.devices.devices().unwrap();
        assert_eq!(devices.len(), 1);
        assert_eq!(devices[0].name.as_deref(), Some("Desk fixture"));

        // The registry file holds the name and nothing secret.
        assert!(app.files.flush(PATIENCE));
        let file = std::fs::read_to_string(app.dirs.servers_file()).unwrap();
        assert!(!file.contains("127.0.0.1:"), "{file}");
        assert!(!file.contains(secrets.credentials.key.expose()), "{file}");
        assert!(!file.contains(&server.fingerprint.to_string()), "{file}");

        // Its link opens with the key it was given.
        wait_until("the link connects", || {
            app.remotes
                .links
                .state(&id)
                .is_some_and(|state| state.is_connected())
        });

        // The same secret a second time is refused: the code is used.
        app.remotes.window.secret = secret;
        apply(&mut app, Action::PairServer);
        settle(&mut app, "the second pairing ends", |app| {
            app.remotes.window.pairing.is_none()
        });
        assert_eq!(app.remotes.window.error, Some(PairError::CodeRefused));
        assert!(!app.remotes.window.secret.is_empty(), "kept to correct");
        assert_eq!(app.remotes.links.registry().servers.len(), 1);
    }

    #[test]
    fn a_secret_naming_another_certificate_is_refused_as_such() {
        let server = Server::start(&[]);
        let root = tempfile::tempdir().unwrap();
        let mut app = window(root.path(), ServerLinks::default().with_timing(timing()));
        let wrong = crate::remote::pairing::PairingSecret::new(
            server.listening.local_addr().to_string(),
            Fingerprint([3; 32]),
            crate::remote::pairing::PairingCode::generate().unwrap(),
        )
        .unwrap();
        app.remotes.window.secret = wrong.to_text().to_string();
        apply(&mut app, Action::PairServer);
        settle(&mut app, "the pairing ends", |app| {
            app.remotes.window.pairing.is_none()
        });
        assert_eq!(app.remotes.window.error, Some(PairError::WrongCertificate));
        assert!(app.remotes.links.registry().servers.is_empty());
        assert!(server.devices.devices().unwrap().is_empty());
    }

    /// Pairs `app` with `server` from the linking screen.
    fn pair_first(server: &Server, app: &mut App) {
        app.ask_link_place();
        apply(
            app,
            Action::ChooseLinkPlace(crate::model::LinkPlace::Server),
        );
        app.remotes.window.secret = server.secret();
        apply(app, Action::PairServer);
    }

    /// The first computer: pairing leads straight to the server's QR code,
    /// and once it is scanned no local account is left.
    #[test]
    fn pairing_first_links_whatsapp_on_the_server_alone() {
        let server = Server::start(&[]);
        let root = tempfile::tempdir().unwrap();
        let mut app = window(root.path(), ServerLinks::default().with_timing(timing()));
        pair_first(&server, &mut app);
        settle(&mut app, "the server's account shows", |app| {
            app.remotes.window.fresh.is_some()
        });
        assert_eq!(app.accounts.len(), 2, "cancelling leads back to the choice");
        let id = app.account().id.clone();
        let number = app.roster.remote_of(&id).unwrap().account.clone();
        server.command(&number, |command| matches!(command, Command::ReplayState));
        server.emit(&number, Event::Link(LinkStatus::Connected));
        settle(&mut app, "the unused local account goes", |app| {
            app.accounts.len() == 1
        });
        assert_eq!(app.account().id, id);
        assert!(!app.choosing_link_place());
    }

    /// Every further computer: pairing alone opens the account that is
    /// linked on the server, with no code to scan.
    #[test]
    fn a_second_computer_only_pairs() {
        let server = Server::start(&["1"]);
        server.emit("1", Event::Link(LinkStatus::Connected));
        wait_until("the server lists the account as linked", || {
            let paired = pair::pair(
                PairRequest {
                    secret: pair::parse(&server.secret()).unwrap(),
                    device_name: "First desk".into(),
                    app_version: "test".into(),
                    locale: crate::i18n::Locale::default(),
                    server: first_server(),
                },
                &MemoryCredentials::default(),
            )
            .unwrap();
            paired.accounts[0].linked
        });
        let root = tempfile::tempdir().unwrap();
        let mut app = window(root.path(), ServerLinks::default().with_timing(timing()));
        pair_first(&server, &mut app);
        settle(&mut app, "the account shows", |app| {
            app.roster.remote_of(&app.account().id).is_some()
        });
        assert_eq!(app.dialog, None, "one account needs no question");
        assert_eq!(app.remotes.window.fresh, None);
        assert_eq!(server.fake.workers.lock().unwrap().len(), 1);
    }

    /// Adds an account on the paired server from the switcher; with none
    /// to offer, a new one is made and its linking screen shows.
    fn add_fresh(server: &Server, app: &mut App) -> AccountId {
        apply(app, Action::AddAccountOn(first_server().0));
        settle(app, "the new account shows", |app| app.accounts.len() == 2);
        assert!(app.adding_account, "the linking screen shows");
        let id = app.account().id.clone();
        assert_eq!(app.remotes.window.fresh.as_ref(), Some(&id));
        let place = app.roster.remote_of(&id).unwrap().clone();
        assert_eq!(place.server, "s1");
        // The window attached it and asked for its state.
        server.command(&place.account, |command| {
            matches!(command, Command::ReplayState)
        });
        id
    }

    #[test]
    fn a_new_account_on_a_server_shows_its_qr_code_on_this_desktop_only() {
        let server = Server::start(&[]);
        let root = tempfile::tempdir().unwrap();
        let mut app = paired_window(&server, root.path());
        let id = add_fresh(&server, &mut app);
        let number = app.roster.remote_of(&id).unwrap().account.clone();

        // Another desktop attaches the same account.
        let store = MemoryCredentials::default();
        let other = pair::pair(
            PairRequest {
                secret: pair::parse(&server.secret()).unwrap(),
                device_name: "Other desk".into(),
                app_version: "test".into(),
                locale: crate::i18n::Locale::default(),
                server: first_server(),
            },
            &store,
        )
        .unwrap();
        assert_eq!(other.accounts.len(), 1, "the new account is listed");
        let secrets = store.secrets(&first_server()).unwrap();
        let link = RemoteLink::connect(LinkConfig {
            address: secrets.address,
            fingerprint: secrets.fingerprint,
            credentials: secrets.credentials,
            app_version: "test".into(),
            locale: crate::i18n::Locale::default(),
            timing: timing(),
        });
        let folders = tempfile::tempdir().unwrap();
        let dirs = AppDirs::under(folders.path()).account(&AccountId("9".into()));
        dirs.ensure().unwrap();
        let there = Backend::remote(
            &link,
            RemoteAccount {
                server_account: RemoteAccountId(number.clone()),
                dirs,
                locale: crate::i18n::Locale::default(),
                replica: None,
            },
            Waker::default(),
        );
        server.command(&number, |command| matches!(command, Command::ReplayState));

        server.emit(
            &number,
            Event::Link(LinkStatus::Unlinked {
                qr: Some("qr-fixture".into()),
                pair_code: None,
                pairing_phone: None,
            }),
        );
        settle(
            &mut app,
            "the QR code arrives here",
            |app| matches!(&app.account().link, LinkStatus::Unlinked { qr: Some(qr), .. } if qr == "qr-fixture"),
        );
        let mut heard = None;
        wait_until("the other desktop hears the link", || {
            heard = there
                .poll()
                .into_iter()
                .find(|event| matches!(event, Event::Link(_)));
            heard.is_some()
        });
        assert!(
            matches!(
                heard,
                Some(Event::Link(LinkStatus::Unlinked {
                    qr: None,
                    pair_code: None,
                    ..
                }))
            ),
            "{heard:?}"
        );
    }

    #[test]
    fn a_second_desktop_is_offered_the_account_the_first_one_added() {
        let server = Server::start(&["1"]);
        let root = tempfile::tempdir().unwrap();
        let mut app = paired_window(&server, root.path());
        // Pairing found the account and offers it.
        assert_eq!(app.dialog, Some(Dialog::ServerAccounts("s1".into())));
        app.dialog = None;
        app.remotes.window.offer = None;

        apply(&mut app, Action::AddAccountOn("s1".into()));
        settle(&mut app, "the accounts are offered", |app| {
            app.dialog.is_some()
        });
        assert_eq!(app.dialog, Some(Dialog::ServerAccounts("s1".into())));
        let (offered_by, offered) = app.remotes.window.offer.clone().unwrap();
        assert_eq!(offered_by, first_server());
        assert_eq!(offered.len(), 1);
        assert_eq!(offered[0].account.0, "1");

        apply(
            &mut app,
            Action::AddRemoteAccount {
                server: "s1".into(),
                account: "1".into(),
            },
        );
        assert_eq!(app.accounts.len(), 2);
        assert!(!app.adding_account, "it exists already: nothing to cancel");
        assert_eq!(app.remotes.window.fresh, None);
        server.command("1", |command| matches!(command, Command::ReplayState));

        // Listed here now, it is not offered again: a new one is made.
        apply(&mut app, Action::AddAccountOn("s1".into()));
        settle(&mut app, "a new account shows", |app| {
            app.accounts.len() == 3
        });
        assert!(app.remotes.window.fresh.is_some());
    }

    #[test]
    fn cancelling_a_new_account_removes_it_on_the_server() {
        let server = Server::start(&[]);
        let root = tempfile::tempdir().unwrap();
        let mut app = paired_window(&server, root.path());
        let id = add_fresh(&server, &mut app);
        let number = app.roster.remote_of(&id).unwrap().account.clone();

        apply(&mut app, Action::CancelAddAccount);
        assert_eq!(app.accounts.len(), 1);
        assert_eq!(app.account().id, AccountId::first());
        assert!(app.roster.remote.is_empty());
        assert_eq!(app.remotes.window.fresh, None);
        server.command(&number, |command| matches!(command, Command::RemoveAccount));
    }
}
