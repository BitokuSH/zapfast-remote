//! The listener on real sockets on 127.0.0.1, dialed by the client's own
//! connector. The workers are recording stand-ins, the accounts empty
//! folders in a temporary data directory, and every device id and key a
//! fixture.

use std::ffi::OsString;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc::UnboundedReceiver;

use super::*;
use crate::backend::{Backend, Command, Event, Waker};
use crate::model::AccountId;
use crate::paths::AccountDirs;
use crate::remote::connector::{self, ConnectError, Connection};
use crate::remote::server::devices::{Admitted, NoDevices};
use crate::remote::server::{DataDir, Engine, HubConfig};
use crate::remote::tls::Fingerprint;
use crate::remote::websocket::MAX_MESSAGE;
use crate::remote::wire::{
    Action, DeviceAuth, DeviceId, Ping, Pong, Reply, ReplyBody, Request, RequestBody, RequestId,
    Secret, Side,
};

/// How long a test waits for something that must happen.
const PATIENCE: Duration = Duration::from_secs(5);

const DEVICE: &str = "desk-fixture";
const KEY: &str = "device-key-fixture";
const REVOKED: &str = "revoked-fixture";

/// Workers that record and never speak.
#[derive(Default)]
struct Silent {
    kept: Mutex<Vec<(UnboundedReceiver<Command>, std::sync::mpsc::Sender<Event>)>>,
}

impl Engine for Silent {
    fn start(&self, _dirs: &AccountDirs, _waker: Waker) -> Backend {
        let (backend, inbox, events) = Backend::recording_with_events();
        self.kept.lock().unwrap().push((inbox, events));
        backend
    }

    fn key_identity(&self, _dirs: &AccountDirs) -> Option<String> {
        None
    }

    fn forget_key(&self, _identity: &str) -> anyhow::Result<()> {
        Ok(())
    }
}

/// One paired device, one revoked.
struct Fixture;

impl DeviceVerifier for Fixture {
    fn verify(&self, hello: &Hello, _peer: SocketAddr) -> Result<Admitted, Refusal> {
        match &hello.device {
            DeviceAuth::Device { device_id, key } if device_id.0 == DEVICE => {
                if key.expose() == KEY {
                    Ok(Admitted {
                        device: device_id.clone(),
                        issued_key: None,
                    })
                } else {
                    Err(Refusal::UnknownDevice)
                }
            }
            DeviceAuth::Device { device_id, .. } if device_id.0 == REVOKED => Err(Refusal::Revoked),
            DeviceAuth::Device { .. } => Err(Refusal::UnknownDevice),
            DeviceAuth::Pairing { .. } => Err(Refusal::BadPairingCode),
        }
    }
}

/// The tests here are about connections; a call has its own.
fn config_without_calls() -> HubConfig {
    HubConfig {
        calls: false,
        ..HubConfig::default()
    }
}

struct Server {
    data: DataDir,
    hub: HubHandle,
    listening: Listening,
    fingerprint: Fingerprint,
    _engine: Arc<Silent>,
    _root: Option<tempfile::TempDir>,
}

impl Server {
    async fn start() -> Self {
        Self::with(ListenerConfig::default(), Arc::new(Fixture)).await
    }

    async fn with(config: ListenerConfig, verifier: Arc<dyn DeviceVerifier>) -> Self {
        let root = tempfile::tempdir().unwrap();
        let mut server = Self::on(DataDir::at(root.path()), config, verifier).await;
        server._root = Some(root);
        server
    }

    /// A server over `data`, whose account 1 is made if missing.
    async fn on(data: DataDir, config: ListenerConfig, verifier: Arc<dyn DeviceVerifier>) -> Self {
        data.account(&AccountId("1".into())).ensure().unwrap();
        let engine = Arc::new(Silent::default());
        let (hub, _task) =
            crate::remote::server::start(data.clone(), engine.clone(), config_without_calls())
                .unwrap();
        let (identity, _) = Identity::load_or_create(&data.identity_dir()).unwrap();
        let listening = listen("127.0.0.1:0", &identity, hub.clone(), verifier, config)
            .await
            .unwrap();
        Self {
            data,
            hub,
            listening,
            fingerprint: identity.fingerprint(),
            _engine: engine,
            _root: None,
        }
    }

    fn address(&self) -> String {
        self.listening.local_addr().to_string()
    }

    async fn connect(&self, hello: Hello) -> Result<(Connection, Welcome), ConnectError> {
        connector::connect(&self.address(), self.fingerprint, hello).await
    }

    async fn stop(self) -> DataDir {
        self.listening.stop();
        self.hub.shutdown().await;
        self.data
    }
}

fn hello(device: &str, key: &str) -> Hello {
    Hello::new(
        "test",
        DeviceAuth::Device {
            device_id: DeviceId(device.into()),
            key: Secret::new(key),
        },
        crate::i18n::Locale::default(),
        None,
    )
}

fn paired() -> Hello {
    hello(DEVICE, KEY)
}

async fn send(link: &mut Connection, frame: Frame) {
    link.send(super::frame(frame)).await.unwrap();
}

async fn next_frame(link: &mut Connection) -> Frame {
    match tokio::time::timeout(PATIENCE, link.receive())
        .await
        .expect("a frame arrives")
        .expect("the connection is open")
    {
        Message::Frame { frame, .. } => frame,
        other => panic!("a frame, not {other:?}"),
    }
}

/// Waits for the server to close the connection.
async fn closed(link: &mut Connection) -> TransportError {
    tokio::time::timeout(PATIENCE, async {
        loop {
            match link.receive().await {
                Ok(_) => continue,
                Err(error) => return error,
            }
        }
    })
    .await
    .expect("the server closes the connection")
}

#[tokio::test]
async fn a_paired_device_is_welcomed_and_reaches_the_hub() {
    let server = Server::start().await;
    let (mut link, welcome) = server.connect(paired()).await.unwrap();
    assert_eq!(welcome.protocol, crate::remote::PROTOCOL_VERSION);
    assert_eq!(welcome.device_id, DeviceId(DEVICE.into()));
    assert!(welcome.device_key.is_none());
    let accounts: Vec<&str> = welcome
        .accounts
        .iter()
        .map(|summary| summary.account.0.as_str())
        .collect();
    assert_eq!(accounts, ["1"]);

    send(
        &mut link,
        Frame::Request(Request {
            id: RequestId(4),
            account: None,
            body: RequestBody::Action(Action::ListAccounts),
        }),
    )
    .await;
    match next_frame(&mut link).await {
        Frame::Reply(Reply {
            id: RequestId(4),
            body: ReplyBody::Accounts { accounts },
        }) => assert_eq!(accounts.len(), 1),
        other => panic!("the accounts, not {other:?}"),
    }
    send(&mut link, Frame::Ping(Ping { seq: 9 })).await;
    assert!(matches!(
        next_frame(&mut link).await,
        Frame::Pong(Pong { seq: 9 })
    ));
    link.close().await;
    server.stop().await;
}

#[tokio::test]
async fn the_client_refuses_a_certificate_it_did_not_pin() {
    let server = Server::start().await;
    let other = Server::start().await;
    for pinned in [Fingerprint([0; 32]), other.fingerprint] {
        let refused = connector::connect(&server.address(), pinned, paired()).await;
        assert!(
            matches!(refused, Err(ConnectError::WrongCertificate)),
            "{refused:?}"
        );
    }
    // The pinned one still works.
    assert!(server.connect(paired()).await.is_ok());
    server.stop().await;
    other.stop().await;
}

#[tokio::test]
async fn another_protocol_version_is_refused() {
    let server = Server::start().await;
    let mut newer = paired();
    newer.protocol = crate::remote::PROTOCOL_VERSION + 1;
    match server.connect(newer).await {
        Err(ConnectError::Refused(Refusal::VersionMismatch {
            server: version,
            client,
            update: Side::Server,
        })) => {
            assert_eq!(version, crate::remote::PROTOCOL_VERSION);
            assert_eq!(client, crate::remote::PROTOCOL_VERSION + 1);
        }
        other => panic!("a version refusal, not {other:?}"),
    }
    server.stop().await;
}

#[tokio::test]
async fn unknown_and_revoked_devices_are_refused() {
    let server = Server::start().await;
    for (hello, expected) in [
        (hello(DEVICE, "wrong-key-fixture"), "UnknownDevice"),
        (hello("stranger-fixture", KEY), "UnknownDevice"),
        (hello(REVOKED, KEY), "Revoked"),
    ] {
        match server.connect(hello).await {
            Err(ConnectError::Refused(refusal)) => {
                assert_eq!(format!("{refusal:?}"), expected);
            }
            other => panic!("{expected}, not {other:?}"),
        }
    }
    server.stop().await;
}

#[tokio::test]
async fn a_server_without_devices_admits_nobody() {
    let server = Server::with(ListenerConfig::default(), Arc::new(NoDevices)).await;
    assert!(matches!(
        server.connect(paired()).await,
        Err(ConnectError::Refused(Refusal::UnknownDevice))
    ));
    let pairing = Hello::new(
        "test",
        DeviceAuth::Pairing {
            code: Secret::new("pairing-code-fixture"),
        },
        crate::i18n::Locale::default(),
        Some("fixture desk".into()),
    );
    assert!(matches!(
        server.connect(pairing).await,
        Err(ConnectError::Refused(Refusal::BadPairingCode))
    ));
    server.stop().await;
}

#[tokio::test]
async fn a_silent_connection_is_closed_and_heartbeats_keep_one_open() {
    let config = ListenerConfig {
        idle: Duration::from_millis(300),
        handshake: HANDSHAKE_TIMEOUT,
    };
    let server = Server::with(config, Arc::new(Fixture)).await;

    let (mut silent, _) = server.connect(paired()).await.unwrap();
    let started = tokio::time::Instant::now();
    let (mut beating, _) = server.connect(paired()).await.unwrap();
    for seq in 0..8 {
        send(&mut beating, Frame::Ping(Ping { seq })).await;
        assert!(matches!(
            next_frame(&mut beating).await,
            Frame::Pong(Pong { seq: answered }) if answered == seq
        ));
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(closed(&mut silent).await, TransportError::Closed);
    assert!(started.elapsed() >= Duration::from_millis(300));

    // The one that kept beating is still there.
    send(&mut beating, Frame::Ping(Ping { seq: 99 })).await;
    assert!(matches!(
        next_frame(&mut beating).await,
        Frame::Pong(Pong { seq: 99 })
    ));
    server.stop().await;
}

/// The next command account 1's worker gets.
async fn worker_command(server: &Server) -> Command {
    tokio::time::timeout(PATIENCE, async {
        loop {
            if let Ok(command) = server._engine.kept.lock().unwrap()[0].0.try_recv() {
                return command;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the worker gets a command")
}

#[tokio::test]
async fn a_desktop_that_falls_silent_lets_go_of_presence_and_typing() {
    let config = ListenerConfig {
        idle: Duration::from_millis(300),
        handshake: HANDSHAKE_TIMEOUT,
    };
    let server = Server::with(config, Arc::new(Fixture)).await;
    let (mut silent, _) = server.connect(paired()).await.unwrap();
    for (id, action) in [
        (1, Action::SetOnline(true)),
        (
            2,
            Action::Composing {
                chat: "fixture-chat".into(),
                composing: true,
            },
        ),
    ] {
        send(
            &mut silent,
            Frame::Request(Request {
                id: RequestId(id),
                account: Some(crate::remote::wire::RemoteAccountId("1".into())),
                body: RequestBody::Action(action),
            }),
        )
        .await;
    }
    assert!(matches!(
        worker_command(&server).await,
        Command::SetOnline(true)
    ));
    assert!(matches!(
        worker_command(&server).await,
        Command::Composing {
            composing: true,
            ..
        }
    ));

    // The desktop's socket stays open but it says nothing more, as a
    // machine that froze or slept would: once the idle timeout passes the
    // server lets it go, and the account stops typing and goes offline.
    let started = tokio::time::Instant::now();
    assert!(matches!(
        worker_command(&server).await,
        Command::Composing {
            composing: false,
            ..
        }
    ));
    assert!(started.elapsed() >= Duration::from_millis(200));
    assert!(matches!(
        worker_command(&server).await,
        Command::SetOnline(false)
    ));
    assert_eq!(closed(&mut silent).await, TransportError::Closed);
    server.stop().await;
}

#[tokio::test]
async fn an_oversized_message_closes_the_connection() {
    let server = Server::start().await;
    let (mut link, _) = server.connect(paired()).await.unwrap();
    // The server may hang up before it has all of it.
    let _ = link.send_raw(vec![0u8; MAX_MESSAGE + 1]).await;
    assert_eq!(closed(&mut link).await, TransportError::Closed);

    // The server itself carries on.
    let (mut fresh, _) = server.connect(paired()).await.unwrap();
    send(&mut fresh, Frame::Ping(Ping { seq: 1 })).await;
    assert!(matches!(
        next_frame(&mut fresh).await,
        Frame::Pong(Pong { seq: 1 })
    ));
    server.stop().await;
}

#[tokio::test]
async fn the_certificate_survives_a_restart() {
    let root = tempfile::tempdir().unwrap();
    let first = Server::on(
        DataDir::at(root.path()),
        ListenerConfig::default(),
        Arc::new(Fixture),
    )
    .await;
    let pinned = first.fingerprint;
    let data = first.stop().await;

    let second = Server::on(data, ListenerConfig::default(), Arc::new(Fixture)).await;
    assert_eq!(second.fingerprint, pinned);
    assert!(
        connector::connect(&second.address(), pinned, paired())
            .await
            .is_ok()
    );
    second.stop().await;
}

#[cfg(unix)]
#[tokio::test]
async fn a_shared_identity_file_stops_the_listener() {
    use std::os::unix::fs::PermissionsExt;
    let root = tempfile::tempdir().unwrap();
    let data = DataDir::at(root.path());
    Identity::load_or_create(&data.identity_dir()).unwrap();
    let path = data
        .identity_dir()
        .join(super::super::identity::IDENTITY_FILE);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        Identity::load_or_create(&data.identity_dir()).unwrap_err(),
        IdentityError::OpenToOthers { mode: 0o644 }
    );
}

#[test]
fn the_listen_flag_names_the_address() {
    let args = |list: &[&str]| -> Vec<OsString> { list.iter().map(OsString::from).collect() };
    assert_eq!(
        listen_address(args(&["--data-dir", "/srv/zapfast"])),
        Ok(default_address())
    );
    assert_eq!(
        listen_address(args(&["--listen", "127.0.0.1:9000"])),
        Ok("127.0.0.1:9000".to_owned())
    );
    assert_eq!(
        listen_address(args(&["--data-dir", "x", "--listen=[::]:9000"])),
        Ok("[::]:9000".to_owned())
    );
    assert_eq!(
        listen_address(args(&["--listen"])),
        Err(ListenError::MissingValue)
    );
    assert_eq!(
        listen_address(args(&["--listen="])),
        Err(ListenError::MissingValue)
    );
    assert_eq!(default_address(), "0.0.0.0:47130");
}

#[test]
fn listen_errors_name_no_address() {
    let shown = ListenError::Bind(std::io::ErrorKind::AddrInUse).to_string();
    assert!(!shown.contains("127.0.0.1"), "{shown}");
}

mod fuzz;
mod pairing;
mod strangers;

#[tokio::test]
async fn blobs_cross_real_sockets_both_ways() {
    use crate::remote::codec::{BLOB_CHUNK, Reassembler, chunks};
    use crate::remote::wire::{BlobRequest, Broadcast, UploadId};

    let server = Server::start().await;
    let (mut link, _) = server.connect(paired()).await.unwrap();
    let bytes: Vec<u8> = (0..2 * BLOB_CHUNK + 77).map(|i| (i % 251) as u8).collect();
    let media = server
        .data
        .account(&AccountId("1".into()))
        .media_cache_dir();
    std::fs::create_dir_all(&media).unwrap();
    let path = media.join("fixture.bin");
    std::fs::write(&path, &bytes).unwrap();
    server._engine.kept.lock().unwrap()[0]
        .1
        .send(Event::Media {
            card: None,
            chat: "fixture-chat".into(),
            message: "fixture-message".into(),
            result: Ok(path),
        })
        .unwrap();
    server.hub.wake();
    let blob = loop {
        if let Frame::Notice(notice) = next_frame(&mut link).await
            && let Broadcast::Media {
                result: Ok(blob), ..
            } = notice.body
        {
            break blob;
        }
    };

    send(
        &mut link,
        Frame::Request(Request {
            id: RequestId(5),
            account: Some(blob.account.clone()),
            body: RequestBody::Blob(BlobRequest::Fetch { blob }),
        }),
    )
    .await;
    let mut file = Reassembler::new(5, u64::MAX);
    while !file.is_complete() {
        match tokio::time::timeout(PATIENCE, link.receive()).await {
            Ok(Ok(Message::Blob(chunk))) => file.accept(chunk).unwrap(),
            other => panic!("a chunk, not {other:?}"),
        }
    }
    assert_eq!(file.finish().unwrap(), bytes);

    send(
        &mut link,
        Frame::Request(Request {
            id: RequestId(6),
            account: None,
            body: RequestBody::Blob(BlobRequest::Upload {
                name: "fixture.bin".into(),
                size: bytes.len() as u64,
            }),
        }),
    )
    .await;
    let upload = match next_frame(&mut link).await {
        Frame::Reply(Reply {
            id: RequestId(6),
            body: ReplyBody::UploadReady { upload },
        }) => upload,
        other => panic!("an upload id, not {other:?}"),
    };
    for chunk in chunks(upload.0, &bytes) {
        link.send(Message::Blob(chunk)).await.unwrap();
    }
    assert!(matches!(
        next_frame(&mut link).await,
        Frame::Reply(Reply {
            id: RequestId(6),
            body: ReplyBody::Uploaded { upload: UploadId(done) },
        }) if done == upload.0
    ));
    let stored = server
        .data
        .uploads_dir()
        .join(upload.0.to_string())
        .join("fixture.bin");
    assert_eq!(std::fs::read(stored).unwrap(), bytes);
    link.close().await;
    server.stop().await;
}

#[tokio::test]
async fn shutting_down_closes_connections_and_stops_accepting() {
    let server = Server::start().await;
    let (mut link, _) = server.connect(paired()).await.unwrap();
    let (mut other, _) = server.connect(paired()).await.unwrap();
    let began = std::time::Instant::now();
    // The clients read and answer the close, as a desktop does.
    let (stopped, _, _) = tokio::join!(
        crate::remote::server::shutdown::graceful(
            &server.listening,
            &server.hub,
            Duration::from_secs(20)
        ),
        async {
            closed(&mut link).await;
            link.close().await;
        },
        async {
            closed(&mut other).await;
            other.close().await;
        },
    );
    assert!(stopped);
    assert!(
        began.elapsed() < Duration::from_secs(1),
        "connections closed themselves, not by the abort after the goodbye time"
    );
    // Nothing is accepted any more, and the hub has stopped.
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(server.connect(paired()).await.is_err());
    assert!(server.hub.accounts().await.is_empty());
}
