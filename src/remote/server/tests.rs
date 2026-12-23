//! The hub in process: test clients over loopback connections, and workers
//! replaced by recording backends whose events the tests inject. No
//! WhatsApp, no sockets, no user data: the accounts are empty folders in a
//! temporary data directory and every chat id and text is a fixture.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;

use super::engine::Engine;
use super::hub::{HubConfig, HubHandle};
use super::{ConnectionId, DataDir};
use crate::backend::{Backend, Command, Event, LinkStatus, Waker};
use crate::model::AccountId;
use crate::paths::AccountDirs;
use crate::remote::codec::{Channel, Message};
use crate::remote::transport::{Loopback, Transport, TransportError, loopback};
use crate::remote::wire::{
    AccountSummary, Action, Broadcast, ChangeSeq, DeviceId, Frame, LinkState, Ping,
    RemoteAccountId, Reply, ReplyBody, Request, RequestBody, RequestFailure, RequestId, Secret,
};

/// How long a test waits to be sure nothing arrives.
const QUIET: Duration = Duration::from_millis(60);

/// How long a test waits for something that must arrive.
const PATIENCE: Duration = Duration::from_secs(5);

const QR: &str = "qr-fixture-payload";
const PAIR_CODE: &str = "PAIR-FIXTURE";
const PHONE: &str = "+00 fixture";

/// One account's stand-in worker: what it was told, and where its events go.
struct Worker {
    inbox: UnboundedReceiver<Command>,
    events: std::sync::mpsc::Sender<Event>,
}

/// An engine of recording backends, which logs what removal does in order.
#[derive(Default)]
struct Fake {
    workers: Mutex<HashMap<String, Worker>>,
    log: Mutex<Vec<String>>,
}

impl Engine for Fake {
    fn start(&self, dirs: &AccountDirs, _waker: Waker) -> Backend {
        // As the real engine does; the tests advance the clock themselves.
        crate::archive::capture::enable(&dirs.archive_db());
        let (backend, inbox, events) = Backend::recording_with_events();
        self.workers
            .lock()
            .unwrap()
            .insert(dirs.id.as_str().to_owned(), Worker { inbox, events });
        self.log.lock().unwrap().push(format!("start {}", dirs.id));
        backend
    }

    fn key_identity(&self, dirs: &AccountDirs) -> Option<String> {
        let exists = dirs.state.exists();
        self.log
            .lock()
            .unwrap()
            .push(format!("identity {} folder {exists}", dirs.id));
        Some(format!("key-{}", dirs.id))
    }

    fn forget_key(&self, identity: &str) -> anyhow::Result<()> {
        self.log.lock().unwrap().push(format!("forget {identity}"));
        Ok(())
    }
}

struct Harness {
    handle: HubHandle,
    fake: Arc<Fake>,
    data: DataDir,
    _root: tempfile::TempDir,
}

/// The usual hub, whose workers hear of no desktop: that is their first
/// word otherwise, and only the tests of calls are about it.
fn no_calls() -> HubConfig {
    HubConfig {
        calls: false,
        ..HubConfig::default()
    }
}

impl Harness {
    /// A hub over a data directory holding `accounts`.
    fn new(accounts: &[&str]) -> Self {
        Self::with_config(accounts, no_calls())
    }

    fn with_config(accounts: &[&str], config: HubConfig) -> Self {
        Self::over(tempfile::tempdir().unwrap(), accounts, config)
    }

    /// A hub over the data directory at `root`, which may hold files
    /// already.
    fn over(root: tempfile::TempDir, accounts: &[&str], config: HubConfig) -> Self {
        let data = DataDir::at(root.path());
        for id in accounts {
            data.account(&AccountId((*id).into())).ensure().unwrap();
        }
        let fake = Arc::new(Fake::default());
        let (handle, _task) = super::start(data.clone(), fake.clone(), config).unwrap();
        Self {
            handle,
            fake,
            data,
            _root: root,
        }
    }

    async fn client(&self) -> Client {
        let (client, server) = loopback();
        self.attach(client, server).await
    }

    async fn attach(&self, client: Loopback, server: Loopback) -> Client {
        self.attach_as("test-device", client, server).await
    }

    async fn attach_as(&self, device: &str, client: Loopback, server: Loopback) -> Client {
        let connection = self
            .handle
            .attach(server, DeviceId(device.into()))
            .await
            .unwrap();
        Client {
            link: client,
            next: 0,
            _connection: connection,
        }
    }

    /// Hands `event` to the hub as account `account`'s worker would.
    fn emit(&self, account: &str, event: Event) {
        self.fake.workers.lock().unwrap()[account]
            .events
            .send(event)
            .unwrap();
        self.handle.wake();
    }

    /// The next command account `account`'s worker gets.
    async fn command(&self, account: &str) -> Command {
        tokio::time::timeout(PATIENCE, async {
            loop {
                if let Some(worker) = self.fake.workers.lock().unwrap().get_mut(account)
                    && let Ok(command) = worker.inbox.try_recv()
                {
                    return command;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the worker gets a command")
    }

    /// Whether account `account`'s worker got nothing more.
    async fn no_command(&self, account: &str) -> bool {
        tokio::time::sleep(QUIET).await;
        self.fake
            .workers
            .lock()
            .unwrap()
            .get_mut(account)
            .unwrap()
            .inbox
            .try_recv()
            .is_err()
    }
}

/// A desktop's end of a connection.
struct Client {
    link: Loopback,
    next: u64,
    _connection: ConnectionId,
}

impl Client {
    async fn send(&mut self, frame: Frame) {
        let channel = Channel::of(&frame);
        self.link
            .send(Message::Frame { channel, frame })
            .await
            .unwrap();
    }

    async fn request(&mut self, account: Option<&str>, body: RequestBody) -> RequestId {
        self.next += 1;
        let id = RequestId(self.next);
        let request = Request {
            id,
            account: account.map(|account| RemoteAccountId(account.into())),
            body,
        };
        self.send(Frame::Request(request)).await;
        id
    }

    async fn action(&mut self, account: Option<&str>, action: Action) -> RequestId {
        self.request(account, RequestBody::Action(action)).await
    }

    async fn frame(&mut self) -> Frame {
        match tokio::time::timeout(PATIENCE, self.link.receive())
            .await
            .expect("a frame arrives")
            .expect("the connection is open")
        {
            Message::Frame { frame, .. } => frame,
            other => panic!("a frame, not {other:?}"),
        }
    }

    async fn reply(&mut self) -> Reply {
        match self.frame().await {
            Frame::Reply(reply) => reply,
            other => panic!("a reply, not {other:?}"),
        }
    }

    async fn notice(&mut self) -> Broadcast {
        match self.frame().await {
            Frame::Notice(notice) => notice.body,
            other => panic!("a notice, not {other:?}"),
        }
    }

    /// Waits until the hub has handled everything this client sent: it
    /// handles a connection's frames in order, so its `Pong` comes after.
    async fn sync(&mut self) {
        self.next += 1;
        let seq = self.next;
        self.send(Frame::Ping(Ping { seq })).await;
        assert!(matches!(self.frame().await, Frame::Pong(pong) if pong.seq == seq));
    }

    /// Whether nothing arrives for a while.
    async fn quiet(&mut self) -> bool {
        tokio::time::timeout(QUIET, self.link.receive())
            .await
            .is_err()
    }

    /// Reads until the hub closes the connection; how many frames came.
    async fn until_closed(&mut self) -> usize {
        let mut count = 0;
        loop {
            match tokio::time::timeout(PATIENCE, self.link.receive())
                .await
                .expect("the connection closes")
            {
                Ok(_) => count += 1,
                Err(TransportError::Closed) => return count,
                Err(error) => panic!("{error}"),
            }
        }
    }
}

fn chat_removed(chat: &str) -> Event {
    Event::ChatRemoved { chat: chat.into() }
}

#[tokio::test]
async fn a_reply_goes_only_to_the_connection_that_asked() {
    let hub = Harness::new(&["1"]);
    let mut asker = hub.client().await;
    let mut other = hub.client().await;

    let id = asker
        .action(
            Some("1"),
            Action::VotePoll {
                chat: "fixture-group".into(),
                message: "fixture-poll".into(),
                choices: vec![0],
            },
        )
        .await;
    assert!(matches!(
        hub.command("1").await,
        Command::VotePoll { chat, .. } if chat == "fixture-group"
    ));
    hub.emit(
        "1",
        Event::PollVoted {
            chat: "fixture-group".into(),
            message: "fixture-poll".into(),
            error: None,
        },
    );
    let reply = asker.reply().await;
    assert_eq!(reply.id, id);
    assert!(matches!(
        reply.body,
        ReplyBody::PollVoted { error: None, .. }
    ));
    assert!(other.quiet().await);
}

#[tokio::test]
async fn numbers_two_clients_chose_alike_reach_their_own_client() {
    let hub = Harness::new(&["1"]);
    let mut first = hub.client().await;
    let mut second = hub.client().await;
    let create = || Action::CreateGroup {
        request: 7,
        subject: "Fixture group".into(),
        members: vec!["fixture-member".into()],
        picture: None,
    };

    first.action(Some("1"), create()).await;
    let Command::CreateGroup { request: a, .. } = hub.command("1").await else {
        panic!("CreateGroup");
    };
    let asked = second.action(Some("1"), create()).await;
    let Command::CreateGroup { request: b, .. } = hub.command("1").await else {
        panic!("CreateGroup");
    };
    assert_ne!(a, b, "the hub numbers each request itself");

    hub.emit(
        "1",
        Event::GroupCreated {
            request: b,
            result: Err(crate::new_group::CreateFailure::Offline),
        },
    );
    let reply = second.reply().await;
    assert_eq!(reply.id, asked);
    assert!(matches!(
        reply.body,
        ReplyBody::GroupCreated { request: 7, .. }
    ));
    assert!(first.quiet().await);
}

#[tokio::test]
async fn broadcasts_reach_every_connection_and_local_events_none() {
    let hub = Harness::new(&["1"]);
    let mut one = hub.client().await;
    let mut two = hub.client().await;

    // A Local event first: had it crossed, it would arrive before the chat.
    hub.emit(
        "1",
        Event::GifAnimated {
            id: "fixture-gif".into(),
            path: None,
        },
    );
    hub.emit("1", chat_removed("fixture-chat"));
    for client in [&mut one, &mut two] {
        assert!(matches!(
            client.notice().await,
            Broadcast::ChatRemoved { chat } if chat == "fixture-chat"
        ));
        assert!(client.quiet().await);
    }
}

/// Each notice names the newest change the worker committed when the hub
/// relayed it, so the numbers never go back (ADR-007).
#[tokio::test]
async fn broadcasts_carry_the_change_they_follow() {
    let hub = Harness::new(&["1"]);
    let mut client = hub.client().await;
    let clock =
        crate::archive::capture::clock(&hub.data.account(&AccountId("1".into())).archive_db())
            .expect("the engine enabled capture");
    async fn notice(hub: &Harness, client: &mut Client, event: Event) -> Option<ChangeSeq> {
        hub.emit("1", event);
        loop {
            match client.frame().await {
                Frame::Notice(notice) => return notice.after_change,
                // The clock moving on is announced too (step 5.4).
                Frame::Changed(_) => {}
                other => panic!("a notice, not {other:?}"),
            }
        }
    }

    assert_eq!(
        notice(&hub, &mut client, chat_removed("fixture-0")).await,
        None
    );
    clock.set(3);
    assert_eq!(
        notice(&hub, &mut client, chat_removed("fixture-1")).await,
        Some(ChangeSeq(3))
    );
    clock.set(5);
    let mut last = ChangeSeq(0);
    for n in 2..5 {
        let after = notice(&hub, &mut client, chat_removed(&format!("fixture-{n}")))
            .await
            .unwrap();
        assert!(after >= last);
        last = after;
    }
    assert_eq!(last, ChangeSeq(5));
    // A link notice too, and a clock never goes back.
    clock.set(4);
    assert_eq!(
        notice(&hub, &mut client, Event::Link(LinkStatus::Connected)).await,
        Some(ChangeSeq(5))
    );
}

/// Every connection hears of each newer change, so its replica pulls even
/// when no notice follows (ADR-007, step 5.4).
#[tokio::test]
async fn each_new_change_is_announced_to_every_connection() {
    let hub = Harness::new(&["1"]);
    let mut one = hub.client().await;
    let mut two = hub.client().await;
    let clock =
        crate::archive::capture::clock(&hub.data.account(&AccountId("1".into())).archive_db())
            .expect("the engine enabled capture");
    clock.set(7);
    for client in [&mut one, &mut two] {
        match client.frame().await {
            Frame::Changed(changed) => {
                assert_eq!(changed.account.0, "1");
                assert_eq!(changed.last, ChangeSeq(7));
            }
            other => panic!("an announcement, not {other:?}"),
        }
    }
    // A clock that does not move on announces nothing.
    clock.set(7);
    assert!(one.quiet().await);
}

#[tokio::test]
async fn an_error_with_no_request_reaches_everyone() {
    let hub = Harness::new(&["1"]);
    let mut one = hub.client().await;
    let mut two = hub.client().await;
    hub.emit("1", Event::Error("Fixture failure".into()));
    for client in [&mut one, &mut two] {
        match client.frame().await {
            Frame::Unrequested(unrequested) => {
                assert_eq!(unrequested.account, RemoteAccountId("1".into()));
                assert!(matches!(unrequested.body, ReplyBody::Error(_)));
            }
            other => panic!("unrequested, not {other:?}"),
        }
    }
}

#[tokio::test]
async fn a_slow_client_is_disconnected_and_the_others_keep_receiving() {
    let hub = Harness::with_config(
        &["1"],
        HubConfig {
            // A few small frames.
            queue: 1024,
            ..no_calls()
        },
    );
    let mut fast = hub.client().await;
    // A client that never reads, behind a link that holds one message.
    let (slow_end, server_end) = crate::remote::transport::loopback_with_capacity(1);
    let mut slow = hub.attach(slow_end, server_end).await;

    const SENT: usize = 16;
    for index in 0..SENT {
        hub.emit("1", chat_removed(&format!("fixture-{index}")));
        assert!(matches!(
            fast.notice().await,
            Broadcast::ChatRemoved { chat } if chat == format!("fixture-{index}")
        ));
    }
    let received = slow.until_closed().await;
    assert!(
        received < SENT,
        "the slow client was cut off, after {received}"
    );

    // The hub and the fast client carry on.
    hub.emit("1", chat_removed("fixture-after"));
    assert!(matches!(fast.notice().await, Broadcast::ChatRemoved { .. }));
    fast.send(Frame::Ping(Ping { seq: 9 })).await;
    assert!(matches!(fast.frame().await, Frame::Pong(pong) if pong.seq == 9));
}

fn unlinked(qr: Option<&str>, pair_code: Option<&str>, phone: Option<&str>) -> Event {
    Event::Link(LinkStatus::Unlinked {
        qr: qr.map(Into::into),
        pair_code: pair_code.map(Into::into),
        pairing_phone: phone.map(Into::into),
    })
}

#[tokio::test]
async fn adding_an_account_shows_its_qr_code_to_the_asker_only() {
    let hub = Harness::new(&[]);
    let mut asker = hub.client().await;
    let mut other = hub.client().await;

    let id = asker.action(None, Action::AddAccount).await;
    let reply = asker.reply().await;
    assert_eq!(reply.id, id);
    assert!(matches!(
        &reply.body,
        ReplyBody::AccountAdded { account } if account.0 == "1"
    ));
    assert!(hub.data.account(&AccountId::first()).state.is_dir());

    hub.emit("1", unlinked(Some(QR), None, None));
    match asker.notice().await {
        Broadcast::Link(LinkState::Unlinked { qr, .. }) => {
            assert_eq!(qr.as_ref().map(Secret::expose), Some(QR));
        }
        other => panic!("unlinked, not {other:?}"),
    }
    let public = other.notice().await;
    assert!(matches!(
        public,
        Broadcast::Link(LinkState::Unlinked {
            qr: None,
            pair_code: None,
            pairing_phone: None
        })
    ));

    // A desktop that connects later hears the state, without the code.
    let mut later = hub.client().await;
    assert!(matches!(
        later.notice().await,
        Broadcast::Link(LinkState::Unlinked { qr: None, .. })
    ));

    // Pairing by phone number moves the codes to the connection asking.
    other
        .action(
            Some("1"),
            Action::PairWithPhone {
                phone: Secret::new(PHONE),
            },
        )
        .await;
    assert!(matches!(
        hub.command("1").await,
        Command::PairWithPhone { .. }
    ));
    hub.emit("1", unlinked(None, Some(PAIR_CODE), Some(PHONE)));
    match other.notice().await {
        Broadcast::Link(LinkState::Unlinked {
            pair_code,
            pairing_phone,
            ..
        }) => {
            assert_eq!(pair_code.as_ref().map(Secret::expose), Some(PAIR_CODE));
            assert_eq!(pairing_phone.as_ref().map(Secret::expose), Some(PHONE));
        }
        other => panic!("unlinked, not {other:?}"),
    }
    for client in [&mut asker, &mut later] {
        let frame = client.frame().await;
        let shown = format!("{frame:?}");
        assert!(!shown.contains(PAIR_CODE) && !shown.contains(PHONE));
        assert!(matches!(
            frame,
            Frame::Notice(notice) if matches!(notice.body, Broadcast::Link(LinkState::Unlinked { pair_code: None, pairing_phone: None, .. }))
        ));
    }

    // Once linked, the account is listed as such.
    hub.emit("1", Event::Link(LinkStatus::Connected));
    for client in [&mut asker, &mut other, &mut later] {
        assert!(matches!(
            client.notice().await,
            Broadcast::Link(LinkState::Connected)
        ));
    }
    let listed = hub.handle.accounts().await;
    assert!(listed[0].linked);
}

fn names(accounts: &[AccountSummary]) -> Vec<(&str, Option<&str>)> {
    accounts
        .iter()
        .map(|summary| (summary.account.0.as_str(), summary.name.as_deref()))
        .collect()
}

#[tokio::test]
async fn accounts_are_listed_in_order_with_their_names() {
    let hub = Harness::new(&["2", "1"]);
    let mut client = hub.client().await;
    hub.emit(
        "2",
        Event::Me {
            id: "fixture-own-id".into(),
            lid: None,
            name: Some("Fixture Two".into()),
            about: None,
        },
    );
    assert!(matches!(client.notice().await, Broadcast::Me { .. }));

    let id = client.action(None, Action::ListAccounts).await;
    let reply = client.reply().await;
    assert_eq!(reply.id, id);
    let ReplyBody::Accounts { accounts } = reply.body else {
        panic!("accounts");
    };
    assert_eq!(names(&accounts), [("1", None), ("2", Some("Fixture Two"))]);
    assert_eq!(names(&hub.handle.accounts().await), names(&accounts));
}

#[tokio::test]
async fn requests_name_their_account_and_server_wide_ones_none() {
    let hub = Harness::new(&["1"]);
    let mut client = hub.client().await;
    let cases = [
        (Some("1"), Action::ListAccounts, RequestFailure::WrongScope),
        (None, Action::Unlink, RequestFailure::WrongScope),
        (Some("9"), Action::Unlink, RequestFailure::UnknownAccount),
        (Some("../1"), Action::Unlink, RequestFailure::UnknownAccount),
    ];
    for (account, action, expected) in cases {
        let id = client.action(account, action).await;
        let reply = client.reply().await;
        assert_eq!(reply.id, id);
        assert!(
            matches!(reply.body, ReplyBody::Failed(failure) if failure == expected),
            "{:?}",
            reply.body
        );
    }
    assert!(hub.no_command("1").await);
}

#[tokio::test]
async fn removing_an_account_stops_it_then_deletes_its_folders_then_its_key() {
    let hub = Harness::new(&["1", "2"]);
    let mut asker = hub.client().await;
    let mut other = hub.client().await;
    let dirs = hub.data.account(&AccountId("2".into()));
    std::fs::create_dir_all(dirs.media_cache_dir()).unwrap();

    asker.action(Some("2"), Action::RemoveAccount).await;
    assert!(matches!(hub.command("2").await, Command::RemoveAccount));
    // While the worker unlinks, the account is no longer offered.
    assert_eq!(names(&hub.handle.accounts().await), [("1", None)]);

    hub.emit("2", Event::AccountRemoved);
    for client in [&mut asker, &mut other] {
        assert!(matches!(client.notice().await, Broadcast::AccountRemoved));
    }
    assert!(matches!(hub.command("2").await, Command::Shutdown));
    tokio::time::timeout(PATIENCE, async {
        while !hub
            .fake
            .log
            .lock()
            .unwrap()
            .iter()
            .any(|line| line.starts_with("forget"))
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the key is forgotten");
    assert!(!dirs.state.exists() && !dirs.cache.exists());
    let log = hub.fake.log.lock().unwrap().clone();
    assert_eq!(
        log[2..],
        [
            "identity 2 folder true".to_owned(),
            "forget key-2".to_owned()
        ]
    );

    let id = asker.action(Some("2"), Action::Unlink).await;
    let reply = asker.reply().await;
    assert_eq!(reply.id, id);
    assert!(matches!(
        reply.body,
        ReplyBody::Failed(RequestFailure::UnknownAccount)
    ));
    assert!(hub.data.account(&AccountId::first()).state.is_dir());
}

#[tokio::test]
async fn the_account_is_online_while_any_connection_says_so() {
    let hub = Harness::new(&["1"]);
    let mut one = hub.client().await;
    let mut two = hub.client().await;

    one.action(Some("1"), Action::SetOnline(true)).await;
    assert!(matches!(hub.command("1").await, Command::SetOnline(true)));
    two.action(Some("1"), Action::SetOnline(true)).await;
    two.sync().await;
    one.action(Some("1"), Action::SetOnline(false)).await;
    assert!(hub.no_command("1").await, "the other still wants it online");

    // The last one going away takes the account offline.
    drop(two);
    assert!(matches!(hub.command("1").await, Command::SetOnline(false)));
}

mod blobs;
mod calls;
mod limits;
mod presence;
mod receipts;
