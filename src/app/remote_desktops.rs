//! Read state, notifications and focus across several desktops of one
//! server account (remote mode, Phase 4 steps 4.2, 4.4 and 4.5): whole
//! windows, each with its own link to a hub in this process whose worker is
//! the sample engine. Each window decides for itself whether to notify and
//! whether to mark a chat read, under the same gates as a local account; a
//! read made on one desktop reaches the others as the chat's update, which
//! clears their unread count and takes back their notification. Every chat,
//! text and id is a fixture.

use std::sync::Arc;
use std::time::{Duration, Instant};

use super::App;
use crate::account::Account;
use crate::backend::{Backend, Command, Event, LinkStatus};
use crate::model::{AccountId, Action, Chat, Content, Delivery, Message};
use crate::paths::AppDirs;
use crate::remote::client::servers::ServerId;
use crate::remote::client::{Credentials, LinkConfig, RemoteAccount, RemoteLink, Timing};
use crate::remote::server::sample::{SampleAccount, SampleEngine};
use crate::remote::server::{DataDir, HubConfig, HubHandle};
use crate::remote::tls::Fingerprint;
use crate::remote::wire::{DeviceId, RemoteAccountId, Secret};
use crate::settings::{AccountSettings, RemoteAccountRef, Settings};

const SERVER: &str = "s1";
/// The server's account every desktop uses.
const ACCOUNT: &str = "1";
const ME: &str = "100000000009@s.whatsapp.net";
const CHAT: &str = "100000000001@s.whatsapp.net";
/// How long a test waits for something that must happen.
const PATIENCE: Duration = Duration::from_secs(10);

/// The hub on a thread of its own, serving the sample account.
struct Server {
    hub: HubHandle,
    engine: Arc<SampleEngine>,
    _stop: tokio::sync::oneshot::Sender<()>,
    _root: tempfile::TempDir,
}

fn chat(unread: u32) -> Chat {
    let mut chat = Chat::new(CHAT.into(), "Fixture Person".into());
    chat.unread = unread;
    chat.last_activity = crate::util::now();
    chat
}

fn message(id: &str) -> Message {
    Message {
        id: id.into(),
        chat: CHAT.into(),
        sender: CHAT.into(),
        sender_name: None,
        from_me: false,
        timestamp: crate::util::now(),
        history_order: None,
        content: Content::text("fixture incoming"),
        status: Delivery::None,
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

fn server() -> Server {
    let root = tempfile::tempdir().unwrap();
    let data = DataDir::at(root.path());
    data.account(&AccountId(ACCOUNT.into())).ensure().unwrap();
    let account = SampleAccount {
        me: ME.into(),
        name: Some("Fixture Me".into()),
        contacts: Vec::new(),
        chats: vec![chat(0)],
        messages: [(CHAT.to_owned(), vec![message("m-0")])]
            .into_iter()
            .collect(),
    };
    let engine = Arc::new(SampleEngine::with([(ACCOUNT.to_owned(), account)]));
    let (ready, started) = std::sync::mpsc::channel::<HubHandle>();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let serving = engine.clone();
    std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async move {
            let (hub, _task) = crate::remote::server::start(data, serving, HubConfig::default())
                .expect("the hub starts");
            ready.send(hub.clone()).unwrap();
            let _ = stopped.await;
            hub.shutdown().await;
        });
    });
    Server {
        hub: started.recv_timeout(PATIENCE).expect("the hub starts"),
        engine,
        _stop: stop,
        _root: root,
    }
}

/// A desktop's own link to the hub.
fn link(server: &Server, device: &str) -> RemoteLink {
    let config = LinkConfig {
        address: "in-process".into(),
        fingerprint: Fingerprint([0; 32]),
        credentials: Credentials {
            device_id: DeviceId(device.into()),
            key: Secret::new("device-key-fixture"),
        },
        app_version: env!("CARGO_PKG_VERSION").into(),
        locale: crate::i18n::Locale::default(),
        timing: Timing::default(),
    };
    crate::remote::client::in_process(
        server.hub.clone(),
        DeviceId(device.into()),
        config,
        Box::new(()),
    )
}

fn place() -> RemoteAccountRef {
    RemoteAccountRef {
        server: SERVER.into(),
        account: ACCOUNT.into(),
    }
}

/// A desktop whose window shows the server account.
fn shown_desktop(server: &Server, root: &std::path::Path, device: &str) -> App {
    let (mut app, _) = App::headless(AppDirs::under(root), Settings::default());
    let link = link(server, device);
    let id = app.account().id.clone();
    app.roster.remote.insert(id.0.clone(), place());
    app.remotes
        .links
        .insert_link(ServerId(SERVER.into()), "home.example".into(), link.clone());
    let remote = RemoteAccount {
        server_account: RemoteAccountId(ACCOUNT.into()),
        dirs: app.account().dirs.clone(),
        locale: app.locale,
        replica: None,
    };
    let waker = app.demo_waker();
    app.backend = Backend::remote(&link, remote, waker);
    app.link = LinkStatus::Starting;
    app.chats.clear();
    settle(&mut [&mut app], |apps| {
        apps[0].link.is_connected() && !apps[0].chats.is_empty()
    });
    app
}

/// A desktop whose window shows a local account, the server account second
/// and out of sight, its remembered chat `CHAT`.
fn hidden_desktop(server: &Server, root: &std::path::Path, device: &str) -> App {
    let dirs = AppDirs::under(root);
    let (mut app, _) = App::headless(dirs.clone(), Settings::default());
    let link = link(server, device);
    let id = app.roster.allocate_remote(place()).unwrap();
    let mut account = Account::detached(&dirs, id, AccountSettings::default())
        .unwrap()
        .0;
    let remote = RemoteAccount {
        server_account: RemoteAccountId(ACCOUNT.into()),
        dirs: account.dirs.clone(),
        locale: app.locale,
        replica: None,
    };
    account.backend = Backend::remote(&link, remote, app.demo_waker());
    account.link = LinkStatus::Starting;
    account.open_chat = Some(CHAT.into());
    app.accounts.push(account);
    app.remotes
        .links
        .insert_link(ServerId(SERVER.into()), "home.example".into(), link);
    app.active = 0;
    settle(&mut [&mut app], |apps| {
        apps[0].accounts[1].link.is_connected() && !apps[0].accounts[1].chats.is_empty()
    });
    app
}

/// Applies what the server sends to every window until `done`.
#[track_caller]
fn settle(apps: &mut [&mut App], done: impl Fn(&[&mut App]) -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done(apps) {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the windows"
        );
        std::thread::sleep(Duration::from_millis(5));
        for app in apps.iter_mut() {
            app.demo_apply_events();
        }
    }
}

/// The server account's copy of `CHAT` in `app`, shown or hidden.
fn unread(app: &App) -> Option<u32> {
    app.accounts
        .iter()
        .find(|account| app.roster.remote_of(&account.id).is_some())
        .and_then(|account| account.chats.iter().find(|chat| chat.id == CHAT))
        .map(|chat| chat.unread)
}

/// The server account's id in `app`.
fn remote_id(app: &App) -> AccountId {
    app.accounts
        .iter()
        .map(|account| account.id.clone())
        .find(|id| app.roster.remote_of(id).is_some())
        .unwrap()
}

/// Whether `app` has a notification for `CHAT` up.
fn notification_up(app: &App) -> bool {
    app.notifications.is_up(&remote_id(app), CHAT)
}

/// The commands the server's worker handled named `name`.
fn heard(server: &Server, name: &str) -> usize {
    server
        .engine
        .heard(ACCOUNT)
        .into_iter()
        .filter(|heard| *heard == name)
        .count()
}

/// Waits until every command each of `apps` sent before has reached the
/// worker: each saves a draft, which its connection carries after them.
fn barrier(server: &Server, apps: &mut [&mut App]) {
    let before = heard(server, "SaveDraft");
    for app in apps.iter() {
        let id = remote_id(app);
        let account = app.accounts.iter().find(|known| known.id == id).unwrap();
        account.backend.send(Command::SaveDraft {
            chat: CHAT.into(),
            text: String::new(),
        });
    }
    let deadline = Instant::now() + PATIENCE;
    while heard(server, "SaveDraft") < before + apps.len() {
        assert!(
            Instant::now() < deadline,
            "timed out waiting for the drafts"
        );
        std::thread::sleep(Duration::from_millis(5));
    }
}

/// WhatsApp brings a message in `CHAT`, as the worker would emit it.
fn a_message_arrives(server: &Server, id: &str, unread: u32) {
    server
        .engine
        .emit(ACCOUNT, Event::ChatUpdated(Box::new(chat(unread))));
    server.engine.emit(
        ACCOUNT,
        Event::Incoming {
            chat: CHAT.into(),
            message: Box::new(message(id)),
            notify: true,
        },
    );
}

/// Desktops away from the chat (one on the chat list, one on the chat with
/// its window unfocused, one with the account out of sight) all notify and
/// none marks the chat read; a read on the first clears the others' counts
/// and takes back their notifications, and they still mark nothing.
#[test]
fn a_read_on_one_desktop_clears_the_others_badges_and_notifications() {
    let server = server();
    let roots: Vec<_> = (0..3).map(|_| tempfile::tempdir().unwrap()).collect();
    let mut list = shown_desktop(&server, roots[0].path(), "desk-list");
    let mut unfocused = shown_desktop(&server, roots[1].path(), "desk-unfocused");
    let mut hidden = hidden_desktop(&server, roots[2].path(), "desk-hidden");
    list.window_focused = true;
    list.window_hidden = false;
    list.open_chat = None;
    unfocused.window_focused = false;
    unfocused.window_hidden = false;
    unfocused.open_chat = Some(CHAT.into());
    // Focused, on the account it shows.
    hidden.window_focused = true;
    hidden.window_hidden = false;

    a_message_arrives(&server, "m-1", 1);
    let mut apps = [&mut list, &mut unfocused, &mut hidden];
    settle(&mut apps, |apps| {
        apps.iter()
            .all(|app| unread(app) == Some(1) && !app.notifications.shown.is_empty())
    });
    barrier(&server, &mut apps);
    assert_eq!(heard(&server, "MarkRead"), 0, "nobody was reading");
    for app in &apps {
        assert_eq!(app.notifications.shown.len(), 1);
        assert!(notification_up(app));
    }

    // The first desktop opens the chat with its window in use.
    apps[0].apply(Action::OpenChat(CHAT.into()), &egui::Context::default());
    settle(&mut apps, |apps| {
        apps.iter().all(|app| unread(app) == Some(0))
    });
    for app in &apps {
        assert!(!notification_up(app), "the read took the notification back");
    }
    barrier(&server, &mut apps);
    assert_eq!(heard(&server, "MarkRead"), 1, "the reader's read alone");
}

/// The case step 4.5 asked about: one desktop focused on the chat, another
/// on the same chat with its window hidden. The focused one reads at once
/// and does not notify; the hidden one notifies, sends no receipt, and
/// clears its count and notification when the read arrives. Nothing fights.
#[test]
fn a_focused_desktop_reads_and_a_hidden_one_on_the_same_chat_follows() {
    let server = server();
    let roots: Vec<_> = (0..2).map(|_| tempfile::tempdir().unwrap()).collect();
    let mut focused = shown_desktop(&server, roots[0].path(), "desk-focused");
    let mut away = shown_desktop(&server, roots[1].path(), "desk-away");
    for app in [&mut focused, &mut away] {
        app.open_chat = Some(CHAT.into());
    }
    focused.window_focused = true;
    focused.window_hidden = false;
    away.window_focused = false;
    away.window_hidden = true;

    for (round, id) in ["m-1", "m-2", "m-3"].into_iter().enumerate() {
        a_message_arrives(&server, id, 1);
        let mut apps = [&mut focused, &mut away];
        settle(&mut apps, |apps| {
            unread(apps[0]) == Some(0)
                && unread(apps[1]) == Some(0)
                && apps[1].notifications.shown.len() == round + 1
        });
        barrier(&server, &mut apps);
        assert_eq!(heard(&server, "MarkRead"), round + 1, "one read a message");
        assert!(
            focused.notifications.shown.is_empty(),
            "the reader is reading"
        );
        assert!(!notification_up(&away), "taken back on the read");
    }
}
