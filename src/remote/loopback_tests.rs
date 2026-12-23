//! The whole path of Phase 1 over an in-memory link (step 1.5): a test
//! client converts the window's `Command`s to requests and sends them
//! through a [`Loopback`]; a test server decodes them, converts them back
//! and hands them to a recording [`Backend`] as the worker would get them,
//! then converts the `Event`s the test injects as the worker's into notices
//! and replies; the client turns those back into `Event`s on the window's
//! own channel. Every message goes through the codec on the way.
//!
//! Neither side is the Phase 2 hub or client: no sockets, no TLS, no device
//! authentication, no change log, no blob store beyond the in-memory tables
//! of `convert/memory.rs`.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;

use super::PROTOCOL_VERSION;
use super::codec::{self, BLOB_CHUNK, Message, Reassembler};
use super::convert::memory::{BlobTable, UploadTable};
use super::convert::{
    ClientFiles, ConvertError, Outbound, ServerFiles, Wiring, command_for, event_from_broadcast,
    event_from_reply, outbound, request_body,
};
use super::transport::{Loopback, Transport, TransportError, loopback, loopback_with_capacity};
use super::wire::{
    AccountSummary, Action, Cancel, DeviceAuth, DeviceId, Frame, Hello, Notice, Refusal,
    RemoteAccountId, Reply, ReplyBody, Request, RequestBody, RequestId, Secret, Side, Unrequested,
    Welcome,
};
use crate::backend::{Backend, Command, Event, LinkStatus, Waker};
use crate::i18n::Locale;

const SERVER_ROOT: &str = "/srv/zapfast/cache";
const CLIENT_ROOT: &str = "/client-cache/zapfast";

/// How long a test waits to be sure nothing arrives.
const QUIET: Duration = Duration::from_millis(50);

fn account() -> RemoteAccountId {
    RemoteAccountId("1".into())
}

/// Both sides' files: the blob table is the server's resolver and the
/// client's cache, the upload table the client's uploads and the server's
/// store, so a file uploaded or published on one side is found on the other.
struct Files {
    account: RemoteAccountId,
    blobs: BlobTable,
    uploads: UploadTable,
}

type Shared = Arc<Mutex<Files>>;

fn files() -> Shared {
    Arc::new(Mutex::new(Files {
        account: account(),
        blobs: BlobTable::new(account(), Path::new(SERVER_ROOT), Path::new(CLIENT_ROOT)),
        uploads: UploadTable::default(),
    }))
}

fn with_server<T>(files: &Shared, convert: impl FnOnce(&mut ServerFiles<'_>) -> T) -> T {
    let mut guard = files.lock().unwrap();
    let files = &mut *guard;
    convert(&mut ServerFiles {
        account: &files.account,
        blobs: &mut files.blobs,
        uploads: &mut files.uploads,
    })
}

fn with_client<T>(files: &Shared, convert: impl FnOnce(&mut ClientFiles<'_>) -> T) -> T {
    let mut guard = files.lock().unwrap();
    let files = &mut *guard;
    convert(&mut ClientFiles {
        account: &files.account,
        cache: &files.blobs,
        uploads: &mut files.uploads,
    })
}

// The server side.

/// What the server did with one frame.
#[derive(Debug, PartialEq)]
enum Served {
    Welcomed,
    Refused,
    /// A request became a command for the worker.
    Command(RequestId),
    /// A server-wide request the server answered itself.
    ServerWide(RequestId),
    /// A cancel set the flag of a request still running.
    Cancelled(RequestId),
    /// A cancel named no running request.
    NothingToCancel,
}

/// A connection and who it asked, as the hub will track them.
struct Connection {
    link: Loopback,
    welcomed: bool,
}

/// A stand-in for the hub: one account, any number of connections, and the
/// worker replaced by a recording backend.
struct TestServer {
    connections: Vec<Connection>,
    /// The worker's side: commands land in the recording backend's inbox,
    /// and the events a test injects as the worker's come out of `poll`.
    backend: Backend,
    files: Shared,
    /// The cancel flags handed to the worker, by the request they belong to.
    cancels: HashMap<RequestId, Arc<AtomicBool>>,
}

impl TestServer {
    fn new(
        files: Shared,
    ) -> (
        Self,
        UnboundedReceiver<Command>,
        std::sync::mpsc::Sender<Event>,
    ) {
        let (backend, inbox, events) = Backend::recording_with_events();
        let server = Self {
            connections: Vec::new(),
            backend,
            files,
            cancels: HashMap::new(),
        };
        (server, inbox, events)
    }

    /// Accepts a connection and returns the client's end of it.
    fn connect(&mut self) -> Loopback {
        let (client, server) = loopback();
        self.connections.push(Connection {
            link: server,
            welcomed: false,
        });
        client
    }

    async fn send(&mut self, connection: usize, frame: Frame) {
        let channel = codec::Channel::of(&frame);
        self.connections[connection]
            .link
            .send(Message::Frame { channel, frame })
            .await
            .unwrap();
    }

    /// Receives and handles one frame from `connection`.
    async fn serve(&mut self, connection: usize) -> Served {
        let message = self.connections[connection].link.receive().await.unwrap();
        let Message::Frame { frame, .. } = message else {
            panic!("a frame, not a blob chunk");
        };
        match frame {
            Frame::Hello(hello) => self.welcome(connection, hello).await,
            Frame::Request(request) => {
                assert!(
                    self.connections[connection].welcomed,
                    "no request before the handshake"
                );
                self.request(connection, request).await
            }
            Frame::Cancel(Cancel { id }) => match self.cancels.remove(&id) {
                Some(flag) => {
                    flag.store(true, Ordering::SeqCst);
                    Served::Cancelled(id)
                }
                None => Served::NothingToCancel,
            },
            other => panic!("the server does not expect {other:?}"),
        }
    }

    /// The handshake. Device authentication is Phase 2: this server takes
    /// any device and answers with a fixed test identity.
    async fn welcome(&mut self, connection: usize, hello: Hello) -> Served {
        if let Err(refusal) = hello.version_check() {
            self.send(connection, Frame::Refused(refusal)).await;
            self.connections[connection].link.close().await;
            return Served::Refused;
        }
        self.connections[connection].welcomed = true;
        let welcome = Welcome {
            protocol: PROTOCOL_VERSION,
            server_version: "test".into(),
            device_id: DeviceId("test-device".into()),
            device_key: None,
            accounts: self.accounts(),
            voice_uploads: true,
        };
        self.send(connection, Frame::Welcome(welcome)).await;
        Served::Welcomed
    }

    fn accounts(&self) -> Vec<AccountSummary> {
        vec![AccountSummary {
            account: account(),
            name: Some("Test".into()),
            linked: true,
        }]
    }

    async fn request(&mut self, connection: usize, request: Request) -> Served {
        let id = request.id;
        if let RequestBody::Action(action) = &request.body
            && action.is_server_wide()
        {
            assert!(matches!(action, Action::ListAccounts), "{action:?}");
            let accounts = self.accounts();
            self.send(
                connection,
                Frame::Reply(Reply {
                    id,
                    body: ReplyBody::Accounts { accounts },
                }),
            )
            .await;
            return Served::ServerWide(id);
        }
        assert_eq!(request.account, Some(account()));
        let converted = with_server(&self.files, |files| command_for(request, files)).unwrap();
        for wiring in converted.wiring {
            if let Wiring::CancelFlag {
                request: Some(request),
                flag,
            } = wiring
            {
                self.cancels.insert(request, flag);
            }
        }
        self.backend.send(converted.value);
        Served::Command(id)
    }

    /// Sends every event the worker emitted: a broadcast to every
    /// connection, a reply to `asker` if a request is in flight, else to
    /// every connection as `Unrequested`.
    async fn relay(&mut self, asker: Option<(usize, RequestId)>) -> usize {
        let events = self.backend.poll();
        let count = events.len();
        for event in events {
            let out = with_server(&self.files, |files| outbound(event, files))
                .unwrap()
                .value;
            match (out, asker) {
                (Outbound::Broadcast(body), _) => {
                    let notice = Frame::Notice(Notice {
                        account: account(),
                        after_change: None,
                        body,
                    });
                    self.send_to_all(notice).await;
                }
                (Outbound::Reply(body), Some((connection, id))) => {
                    self.send(connection, Frame::Reply(Reply { id, body }))
                        .await;
                }
                (Outbound::Reply(body), None) => {
                    let frame = Frame::Unrequested(Unrequested {
                        account: account(),
                        body,
                    });
                    self.send_to_all(frame).await;
                }
            }
        }
        count
    }

    async fn send_to_all(&mut self, frame: Frame) {
        for connection in 0..self.connections.len() {
            self.send(connection, frame.clone()).await;
        }
    }
}

// The client side.

/// Why the client gave up.
#[derive(Debug)]
enum ClientError {
    Refused(Refusal),
    Transport(TransportError),
    Unexpected(&'static str),
}

impl std::fmt::Display for ClientError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => write!(formatter, "refused: {refusal:?}"),
            Self::Transport(error) => write!(formatter, "{error}"),
            Self::Unexpected(what) => write!(formatter, "unexpected {what}"),
        }
    }
}

/// What the client did with one frame.
#[derive(Debug)]
enum Received {
    /// An event went to the window; the request it answers, if any.
    Event(Option<RequestId>),
    /// A server-wide reply, which has no `Event`.
    ServerWide(RequestId, ReplyBody),
}

/// A stand-in for the remote client behind `Backend`: the window's commands
/// become requests, notices and replies become events on the window's
/// channel.
struct TestClient {
    link: Loopback,
    files: Shared,
    next_id: u64,
    events: std::sync::mpsc::Sender<Event>,
    waker: Waker,
    /// The window's cancel flags, by the request they would cancel.
    cancels: Vec<(RequestId, Arc<AtomicBool>)>,
}

impl TestClient {
    fn new(link: Loopback, files: Shared) -> (Self, std::sync::mpsc::Receiver<Event>) {
        let (events, window) = std::sync::mpsc::channel();
        let client = Self {
            link,
            files,
            next_id: 0,
            events,
            // No window: waking it is a no-op, as before the first frame.
            waker: Waker::default(),
            cancels: Vec::new(),
        };
        (client, window)
    }

    async fn send(&mut self, frame: Frame) -> Result<(), ClientError> {
        let channel = codec::Channel::of(&frame);
        self.link
            .send(Message::Frame { channel, frame })
            .await
            .map_err(ClientError::Transport)
    }

    async fn frame(&mut self) -> Result<Frame, ClientError> {
        match self.link.receive().await.map_err(ClientError::Transport)? {
            Message::Frame { frame, .. } => Ok(frame),
            _ => Err(ClientError::Unexpected("a chunk or sound")),
        }
    }

    /// Says hello with `protocol` and a fixed test device; the server checks
    /// only the version until Phase 2.
    async fn hello(&mut self, protocol: u32) -> Result<Welcome, ClientError> {
        let mut hello = Hello::new(
            "test",
            DeviceAuth::Device {
                device_id: DeviceId("test-device".into()),
                key: Secret::new("test-device-key"),
            },
            Locale::default(),
            None,
        );
        hello.protocol = protocol;
        self.send(Frame::Hello(hello)).await?;
        match self.frame().await? {
            Frame::Welcome(welcome) if welcome.protocol == PROTOCOL_VERSION => Ok(welcome),
            Frame::Welcome(_) => Err(ClientError::Unexpected("welcome of another version")),
            Frame::Refused(refusal) => Err(ClientError::Refused(refusal)),
            _ => Err(ClientError::Unexpected("frame before welcome")),
        }
    }

    fn fresh_id(&mut self) -> RequestId {
        self.next_id += 1;
        RequestId(self.next_id)
    }

    /// Sends a command the window gave as a request of its own.
    async fn command(&mut self, command: Command) -> Result<RequestId, ConvertError> {
        let converted = with_client(&self.files, |files| request_body(command, files))?;
        let id = self.fresh_id();
        for wiring in converted.wiring {
            if let Wiring::CancelFlag { flag, .. } = wiring {
                self.cancels.push((id, flag));
            }
        }
        let request = Request {
            id,
            account: Some(account()),
            body: converted.value,
        };
        self.send(Frame::Request(request)).await.unwrap();
        Ok(id)
    }

    /// Sends a server-wide action, which names no account.
    async fn server_wide(&mut self, action: Action) -> RequestId {
        assert!(action.is_server_wide());
        let id = self.fresh_id();
        let request = Request {
            id,
            account: None,
            body: RequestBody::Action(action),
        };
        self.send(Frame::Request(request)).await.unwrap();
        id
    }

    /// Sends a `Cancel` for each request whose window flag is now set.
    async fn send_cancels(&mut self) -> usize {
        let (set, waiting) = std::mem::take(&mut self.cancels)
            .into_iter()
            .partition::<Vec<_>, _>(|(_, flag)| flag.load(Ordering::SeqCst));
        self.cancels = waiting;
        for (id, _) in &set {
            self.send(Frame::Cancel(Cancel { id: *id })).await.unwrap();
        }
        set.len()
    }

    /// Receives one frame and hands its event to the window.
    async fn receive(&mut self) -> Result<Received, ClientError> {
        let (event, answers) = match self.frame().await? {
            Frame::Notice(notice) => {
                assert_eq!(notice.account, account());
                let converted = with_client(&self.files, |files| {
                    event_from_broadcast(notice.body, files)
                });
                (converted, None)
            }
            Frame::Reply(Reply {
                id,
                body: body @ ReplyBody::Accounts { .. },
            }) => return Ok(Received::ServerWide(id, body)),
            Frame::Reply(reply) => {
                let converted =
                    with_client(&self.files, |files| event_from_reply(reply.body, files));
                (converted, Some(reply.id))
            }
            Frame::Unrequested(unrequested) => {
                let converted = with_client(&self.files, |files| {
                    event_from_reply(unrequested.body, files)
                });
                (converted, None)
            }
            _ => return Err(ClientError::Unexpected("frame after welcome")),
        };
        let event = event.map_err(|_| ClientError::Unexpected("event did not convert"))?;
        self.events.send(event.value).unwrap();
        self.waker.wake();
        Ok(Received::Event(answers))
    }
}

/// A server with `clients` welcomed clients.
async fn connected(
    clients: usize,
) -> (
    TestServer,
    UnboundedReceiver<Command>,
    std::sync::mpsc::Sender<Event>,
    Vec<(TestClient, std::sync::mpsc::Receiver<Event>)>,
) {
    let files = files();
    let (mut server, inbox, worker) = TestServer::new(files.clone());
    let mut out = Vec::new();
    for connection in 0..clients {
        let (mut client, window) = TestClient::new(server.connect(), files.clone());
        let (welcome, served) =
            tokio::join!(client.hello(PROTOCOL_VERSION), server.serve(connection));
        assert_eq!(served, Served::Welcomed);
        assert_eq!(welcome.unwrap().accounts.len(), 1);
        out.push((client, window));
    }
    (server, inbox, worker, out)
}

fn ping(seq: u64) -> Message {
    let frame = Frame::Ping(super::wire::Ping { seq });
    Message::Frame {
        channel: codec::Channel::of(&frame),
        frame,
    }
}

fn seq_of(message: Message) -> u64 {
    match message {
        Message::Frame {
            frame: Frame::Ping(ping),
            ..
        } => ping.seq,
        other => panic!("expected a ping, got {other:?}"),
    }
}

// The handshake.

#[tokio::test]
async fn the_handshake_welcomes_a_client_of_the_same_version() {
    let (_server, _inbox, _worker, clients) = connected(1).await;
    assert_eq!(clients.len(), 1);
}

#[tokio::test]
async fn a_version_mismatch_is_refused_naming_the_side_to_update() {
    for (protocol, update) in [
        (PROTOCOL_VERSION + 1, Side::Server),
        (PROTOCOL_VERSION - 1, Side::Client),
    ] {
        let files = files();
        let (mut server, _inbox, _worker) = TestServer::new(files.clone());
        let (mut client, _window) = TestClient::new(server.connect(), files);
        let (result, served) = tokio::join!(client.hello(protocol), server.serve(0));
        assert_eq!(served, Served::Refused);
        let Err(ClientError::Refused(Refusal::VersionMismatch {
            server: theirs,
            client: ours,
            update: side,
        })) = result
        else {
            panic!("the client surfaces the refusal, got {result:?}");
        };
        assert_eq!((theirs, ours, side), (PROTOCOL_VERSION, protocol, update));
        // The server closed the connection after refusing.
        assert!(matches!(
            client.frame().await,
            Err(ClientError::Transport(TransportError::Closed))
        ));
    }
}

// Commands.

fn representative_commands() -> Vec<Command> {
    use crate::group_admin::{MemberChange, Permission};
    let chat = "491701111111@s.whatsapp.net".to_owned();
    let other = "491702222222@s.whatsapp.net".to_owned();
    let group = "120363000000000001@g.us".to_owned();
    vec![
        Command::SendText {
            chat: chat.clone(),
            text: "On my way".into(),
            quoting: None,
            mentions: vec![other.clone()],
            preview: None,
        },
        Command::React {
            chat: chat.clone(),
            message: "M1".into(),
            emoji: "👍".into(),
        },
        Command::EditText {
            chat: chat.clone(),
            id: "M2".into(),
            text: "Edited".into(),
            mentions: Vec::new(),
        },
        Command::MarkRead {
            chat: chat.clone(),
            receipts: true,
        },
        Command::SetOnline(true),
        Command::Composing {
            chat: chat.clone(),
            composing: true,
        },
        Command::SetGroupPermission {
            chat: group.clone(),
            permission: Permission::AddMembers,
            members: true,
        },
        Command::ChangeGroupMember {
            chat: group.clone(),
            member: other.clone(),
            change: MemberChange::Remove,
        },
        Command::AnswerCall,
        Command::HangupCall,
        Command::SendStatusText {
            attempt: 1,
            text: "Hello".into(),
            background: 0xff00_80ff,
        },
        Command::VotePoll {
            chat: group.clone(),
            message: "P1".into(),
            choices: vec![0, 2],
        },
        Command::LoadChat {
            chat: chat.clone(),
            before: Some((1_700_000_000, "M1".into())),
        },
        // A file the person picked crosses as an upload and comes back as
        // the server's copy (the in-memory tables keep one path for both).
        Command::SendFiles {
            chat,
            paths: vec![PathBuf::from("/home/person/Pictures/beach.jpg")],
            documents: false,
            view_once: false,
            caption: Some("Look".into()),
            mentions: Vec::new(),
            quoting: None,
        },
    ]
}

#[tokio::test]
async fn commands_cross_the_link_unchanged() {
    let (mut server, mut inbox, _worker, mut clients) = connected(1).await;
    let (client, _window) = &mut clients[0];
    let originals = representative_commands();
    let expected: Vec<String> = originals.iter().map(|c| format!("{c:?}")).collect();
    for (command, expected) in originals.into_iter().zip(expected) {
        let id = client.command(command).await.unwrap();
        assert_eq!(server.serve(0).await, Served::Command(id));
        let delivered = inbox.try_recv().expect("the worker got the command");
        assert_eq!(format!("{delivered:?}"), expected);
    }
    assert!(inbox.try_recv().is_err(), "one command per request");
}

#[tokio::test]
async fn list_accounts_is_answered_by_the_server_alone() {
    let (mut server, mut inbox, _worker, mut clients) = connected(1).await;
    let (client, window) = &mut clients[0];
    let id = client.server_wide(Action::ListAccounts).await;
    assert_eq!(server.serve(0).await, Served::ServerWide(id));
    assert!(inbox.try_recv().is_err(), "no command reaches the worker");
    let Received::ServerWide(answered, ReplyBody::Accounts { accounts }) =
        client.receive().await.unwrap()
    else {
        panic!("the accounts come back");
    };
    assert_eq!(answered, id);
    assert_eq!(accounts[0].account, account());
    assert!(window.try_recv().is_err(), "no event for the window");
}

#[tokio::test]
async fn a_cancel_sets_the_flag_the_worker_holds() {
    let (mut server, mut inbox, _worker, mut clients) = connected(1).await;
    let (client, _window) = &mut clients[0];
    let window_flag = Arc::new(AtomicBool::new(false));
    let id = client
        .command(Command::StartCall {
            chat: "491701111111@s.whatsapp.net".into(),
            video: true,
            generation: 7,
            cancel: window_flag.clone(),
        })
        .await
        .unwrap();
    assert_eq!(server.serve(0).await, Served::Command(id));
    let Ok(Command::StartCall { cancel, .. }) = inbox.try_recv() else {
        panic!("StartCall reaches the worker");
    };
    assert!(!Arc::ptr_eq(&cancel, &window_flag), "a fresh flag");
    assert_eq!(client.send_cancels().await, 0, "nothing to cancel yet");

    // The person hangs up while the call is being placed.
    window_flag.store(true, Ordering::SeqCst);
    assert_eq!(client.send_cancels().await, 1);
    assert_eq!(server.serve(0).await, Served::Cancelled(id));
    assert!(cancel.load(Ordering::SeqCst), "the worker sees the cancel");
    // A second cancel of the same request finds nothing.
    window_flag.store(true, Ordering::SeqCst);
    assert_eq!(client.send_cancels().await, 0);
}

// Events.

fn representative_broadcasts() -> Vec<Event> {
    use crate::model::ChatActivity;
    let chat = "491701111111@s.whatsapp.net".to_owned();
    vec![
        Event::Link(LinkStatus::Connected),
        Event::Typing {
            chat: chat.clone(),
            sender: chat.clone(),
            activity: Some(ChatActivity::Typing),
        },
        Event::ChatRemoved { chat: chat.clone() },
        Event::Me {
            id: chat.clone(),
            lid: Some("1@lid".into()),
            name: Some("Me".into()),
            about: None,
        },
        // Call signaling, without what stays on each side: the client's
        // devices and silenced speaker, and the clock it was started on.
        Event::Call(Box::new(crate::calls::CallUpdate {
            generation: 7,
            chat,
            direction: crate::model::CallDirection::Incoming,
            video: false,
            phase: crate::calls::CallPhase::Ringing,
            started: None,
            muted: false,
            camera_on: false,
            speaker_muted: false,
            remote_video: false,
            video_requested: false,
            outcome: None,
            peer_audio: None,
            lost_devices: Vec::new(),
            microphone: None,
            speaker: None,
            camera: None,
            group: None,
        })),
    ]
}

fn representative_replies() -> Vec<Event> {
    use crate::group_admin::{Failure, Permission};
    let group = "120363000000000001@g.us".to_owned();
    vec![
        Event::PollVoted {
            chat: group.clone(),
            message: "P1".into(),
            error: None,
        },
        Event::StatusPosted { attempt: 1 },
        Event::GroupPermissionSaved {
            chat: group,
            permission: Permission::AddMembers,
            result: Err(Failure::Refused),
        },
        Event::Error("Could not send".into()),
    ]
}

#[tokio::test]
async fn broadcasts_and_replies_cross_the_link_unchanged() {
    let (mut server, _inbox, worker, mut clients) = connected(1).await;
    let (client, window) = &mut clients[0];
    for event in representative_broadcasts() {
        let expected = format!("{event:?}");
        worker.send(event).unwrap();
        assert_eq!(server.relay(None).await, 1);
        assert!(matches!(client.receive().await, Ok(Received::Event(None))));
        assert_eq!(format!("{:?}", window.try_recv().unwrap()), expected);
    }
    for (index, event) in representative_replies().into_iter().enumerate() {
        let expected = format!("{event:?}");
        let id = RequestId(100 + index as u64);
        worker.send(event).unwrap();
        server.relay(Some((0, id))).await;
        let Ok(Received::Event(Some(answered))) = client.receive().await else {
            panic!("a reply");
        };
        assert_eq!(answered, id);
        assert_eq!(format!("{:?}", window.try_recv().unwrap()), expected);
    }
}

#[tokio::test]
async fn a_reply_carrying_a_secret_reaches_the_window_whole() {
    use crate::group_admin::InviteLink;
    let link = "https://chat.whatsapp.com/SecretInvite42";
    let (mut server, _inbox, worker, mut clients) = connected(1).await;
    let (client, window) = &mut clients[0];
    let id = client
        .command(Command::GroupInviteLink {
            chat: "120363000000000001@g.us".into(),
            reset: false,
        })
        .await
        .unwrap();
    assert_eq!(server.serve(0).await, Served::Command(id));
    worker
        .send(Event::GroupInviteLink {
            chat: "120363000000000001@g.us".into(),
            reset: false,
            result: Ok(InviteLink::new(link.into()).unwrap()),
        })
        .unwrap();
    // Look at the frame on the wire: its Debug hides the link.
    let out = with_server(&server.files, |files| {
        outbound(server.backend.poll().remove(0), files)
    })
    .unwrap()
    .value;
    let Outbound::Reply(body) = out else {
        panic!("GroupInviteLink is a reply");
    };
    let frame = Frame::Reply(Reply { id, body });
    assert!(!format!("{frame:?}").contains("SecretInvite42"));
    server.send(0, frame).await;
    assert!(matches!(
        client.receive().await,
        Ok(Received::Event(Some(answered))) if answered == id
    ));
    let Ok(Event::GroupInviteLink {
        result: Ok(back), ..
    }) = window.try_recv()
    else {
        panic!("the link reaches the window");
    };
    assert_eq!(back.as_str(), link);
}

#[tokio::test]
async fn a_media_path_crosses_as_a_blob_and_lands_in_the_client_cache() {
    let (mut server, _inbox, worker, mut clients) = connected(1).await;
    let (client, window) = &mut clients[0];
    let chat = "491701111111@s.whatsapp.net".to_owned();
    let server_file = Path::new(SERVER_ROOT).join("media/m.jpg");
    worker
        .send(Event::Media {
            card: None,
            chat: chat.clone(),
            message: "M".into(),
            result: Ok(server_file.clone()),
        })
        .unwrap();
    server.relay(None).await;
    assert!(matches!(client.receive().await, Ok(Received::Event(None))));
    let Ok(Event::Media {
        chat: back_chat,
        message,
        result: Ok(path),
        ..
    }) = window.try_recv()
    else {
        panic!("Media reaches the window");
    };
    assert_eq!((back_chat, message.as_str()), (chat, "M"));
    assert_eq!(path, Path::new(CLIENT_ROOT).join("media/m.jpg"));
    assert_ne!(path, server_file);
}

// Two clients.

#[tokio::test]
async fn a_broadcast_reaches_every_client_and_a_reply_only_the_asker() {
    let (mut server, _inbox, worker, mut clients) = connected(2).await;

    worker
        .send(Event::Typing {
            chat: "491701111111@s.whatsapp.net".into(),
            sender: "491701111111@s.whatsapp.net".into(),
            activity: None,
        })
        .unwrap();
    server.relay(None).await;
    for (client, window) in &mut clients {
        assert!(matches!(client.receive().await, Ok(Received::Event(None))));
        assert!(matches!(window.try_recv(), Ok(Event::Typing { .. })));
    }

    // The second client votes; only it hears the answer.
    let id = clients[1]
        .0
        .command(Command::VotePoll {
            chat: "120363000000000001@g.us".into(),
            message: "P1".into(),
            choices: vec![1],
        })
        .await
        .unwrap();
    assert_eq!(server.serve(1).await, Served::Command(id));
    worker
        .send(Event::PollVoted {
            chat: "120363000000000001@g.us".into(),
            message: "P1".into(),
            error: None,
        })
        .unwrap();
    server.relay(Some((1, id))).await;
    let (asker, asker_window) = &mut clients[1];
    assert!(matches!(
        asker.receive().await,
        Ok(Received::Event(Some(answered))) if answered == id
    ));
    assert!(matches!(
        asker_window.try_recv(),
        Ok(Event::PollVoted { .. })
    ));
    let (other, other_window) = &mut clients[0];
    assert!(
        tokio::time::timeout(QUIET, other.receive()).await.is_err(),
        "the other client hears nothing"
    );
    assert!(other_window.try_recv().is_err());

    // A reply-class event with no request in flight goes to both.
    worker.send(Event::Error("Sync failed".into())).unwrap();
    server.relay(None).await;
    for (client, window) in &mut clients {
        assert!(matches!(client.receive().await, Ok(Received::Event(None))));
        assert!(matches!(window.try_recv(), Ok(Event::Error(_))));
    }
}

// Blobs, backpressure and closing.

#[tokio::test]
async fn a_blob_crosses_in_chunks_byte_for_byte() {
    let (mut client, mut server) = loopback();
    let data: Vec<u8> = (0..1024 * 1024u32)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .collect();
    let stream = 9;
    let chunks: Vec<_> = codec::chunks(stream, &data).collect();
    assert_eq!(chunks.len(), data.len() / BLOB_CHUNK);
    let send = async {
        for chunk in chunks {
            client.send(Message::Blob(chunk)).await.unwrap();
        }
    };
    let receive = async {
        let mut reassembler = Reassembler::new(stream, data.len() as u64);
        while !reassembler.is_complete() {
            let Message::Blob(chunk) = server.receive().await.unwrap() else {
                panic!("a blob chunk");
            };
            reassembler.accept(chunk).unwrap();
        }
        reassembler.finish().unwrap()
    };
    let ((), received) = tokio::join!(send, receive);
    assert!(received == data, "the file arrives unchanged");
}

#[tokio::test]
async fn a_full_link_makes_the_sender_wait_and_never_drops() {
    let (mut sender, mut receiver) = loopback_with_capacity(2);
    sender.send(ping(1)).await.unwrap();
    sender.send(ping(2)).await.unwrap();
    // The queue is full: a send waits, and a try_send fails without sending.
    assert!(
        tokio::time::timeout(QUIET, sender.send(ping(99)))
            .await
            .is_err(),
        "the third send waits"
    );
    assert_eq!(sender.try_send(&ping(98)), Err(TransportError::Full));
    // Receiving one makes room for the waiting send.
    let (first, sent) = tokio::join!(receiver.receive(), sender.send(ping(3)));
    sent.unwrap();
    assert_eq!(seq_of(first.unwrap()), 1);
    assert_eq!(seq_of(receiver.receive().await.unwrap()), 2);
    assert_eq!(seq_of(receiver.receive().await.unwrap()), 3);
    assert!(
        tokio::time::timeout(QUIET, receiver.receive())
            .await
            .is_err(),
        "nothing else arrived"
    );
}

#[tokio::test]
async fn closing_one_end_closes_the_other() {
    let (mut a, mut b) = loopback();
    a.send(ping(1)).await.unwrap();
    a.close().await;
    // What was sent before the close still arrives, then the link is closed.
    assert_eq!(seq_of(b.receive().await.unwrap()), 1);
    assert_eq!(b.receive().await.unwrap_err(), TransportError::Closed);
    assert_eq!(b.send(ping(2)).await.unwrap_err(), TransportError::Closed);
    assert_eq!(a.send(ping(3)).await.unwrap_err(), TransportError::Closed);
    assert_eq!(a.receive().await.unwrap_err(), TransportError::Closed);

    // Dropping an end closes it too.
    let (c, mut d) = loopback();
    drop(c);
    assert_eq!(d.receive().await.unwrap_err(), TransportError::Closed);
}

#[tokio::test]
async fn garbage_on_the_link_is_a_codec_error() {
    let (mut a, mut b) = loopback();
    a.send_raw(vec![7, 1, 2, 3]).await.unwrap();
    assert!(matches!(
        b.receive().await,
        Err(TransportError::Codec(codec::CodecError::UnknownChannel(7)))
    ));
    // An oversized frame never leaves the sender.
    let (mut a, _b) = loopback();
    let chunk = codec::BlobChunk {
        stream: 1,
        offset: 0,
        total: None,
        extension: None,
        bytes: vec![0; BLOB_CHUNK + 1],
    };
    assert!(matches!(
        a.send(Message::Blob(chunk)).await,
        Err(TransportError::Codec(
            codec::CodecError::ChunkTooLarge { .. }
        ))
    ));
}
