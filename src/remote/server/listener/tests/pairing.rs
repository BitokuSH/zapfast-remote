//! Pairing and device keys over real sockets on 127.0.0.1, against the
//! device store in a temporary folder. Codes and keys are the store's own;
//! names are fixtures.

use std::sync::OnceLock;

use super::*;
use crate::remote::pairing::{CODE_LIFETIME, PairingCode, PairingSecret};
use crate::remote::server::device_store::{DeviceStore, unix_now, watch_revocations};
use crate::remote::server::rate_limit::RateLimiter;

const NAME: &str = "Fixture Laptop";

/// A server whose verifier is a device store of its own.
async fn served(limiter: RateLimiter) -> (Server, Arc<DeviceStore>, tempfile::TempDir) {
    let folder = tempfile::tempdir().unwrap();
    let store = Arc::new(DeviceStore::with_limiter(folder.path(), limiter).unwrap());
    let server = Server::with(ListenerConfig::default(), store.clone()).await;
    (server, store, folder)
}

fn locale() -> crate::i18n::Locale {
    crate::i18n::Locale::default()
}

/// Pairs over the socket as the desktop would: everything from the secret.
async fn pair(secret: &PairingSecret) -> Result<(Connection, Welcome), ConnectError> {
    connector::connect(
        secret.address(),
        secret.fingerprint(),
        secret.hello("test", locale(), Some(NAME.into())),
    )
    .await
}

fn with_key(welcome: &Welcome, key: &Secret) -> Hello {
    Hello::new(
        "test",
        DeviceAuth::Device {
            device_id: welcome.device_id.clone(),
            key: key.clone(),
        },
        locale(),
        None,
    )
}

fn refusal(result: Result<(Connection, Welcome), ConnectError>) -> String {
    match result {
        Err(ConnectError::Refused(refusal)) => format!("{refusal:?}"),
        Err(other) => panic!("a refusal, not {other:?}"),
        Ok(_) => panic!("a refusal, not a welcome"),
    }
}

async fn ping(link: &mut Connection) {
    send(link, Frame::Ping(Ping { seq: 9 })).await;
    assert!(matches!(
        next_frame(link).await,
        Frame::Pong(Pong { seq: 9 })
    ));
}

#[tokio::test]
async fn a_paired_desktop_reconnects_with_its_key_and_the_code_is_spent() {
    let (server, store, _folder) = served(RateLimiter::default()).await;
    let secret = store
        .create_code(&server.address(), server.fingerprint)
        .unwrap();
    let (mut link, welcome) = pair(&secret).await.unwrap();
    let key = welcome.device_key.clone().expect("the key is issued once");
    ping(&mut link).await;
    link.close().await;

    let (mut again, second) = server.connect(with_key(&welcome, &key)).await.unwrap();
    assert_eq!(second.device_id, welcome.device_id);
    assert!(second.device_key.is_none(), "issued only when pairing");
    ping(&mut again).await;

    assert_eq!(refusal(pair(&secret).await), "BadPairingCode");
    let listed = store.devices().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].name.as_deref(), Some(NAME));
    server.stop().await;
}

#[tokio::test]
async fn an_expired_code_is_refused() {
    let (server, store, _folder) = served(RateLimiter::default()).await;
    let issued = unix_now() - CODE_LIFETIME.as_secs() - 1;
    let secret = store
        .create_code_at(&server.address(), server.fingerprint, issued)
        .unwrap();
    assert_eq!(refusal(pair(&secret).await), "BadPairingCode");
    assert!(store.devices().unwrap().is_empty());
    server.stop().await;
}

#[tokio::test]
async fn the_client_refuses_a_secret_naming_another_certificate() {
    let (server, store, _folder) = served(RateLimiter::default()).await;
    let secret = store
        .create_code(&server.address(), server.fingerprint)
        .unwrap();
    let forged = PairingSecret::new(
        secret.address(),
        Fingerprint([0; 32]),
        PairingCode::from_bytes(*secret.code().bytes()),
    )
    .unwrap();
    assert!(matches!(
        pair(&forged).await,
        Err(ConnectError::WrongCertificate)
    ));
    // The code never reached the server, so it still pairs.
    assert!(pair(&secret).await.is_ok());
    server.stop().await;
}

#[tokio::test]
async fn a_revoked_desktop_is_disconnected_and_refused() {
    let (server, store, folder) = served(RateLimiter::default()).await;
    let watch = watch_revocations(store.clone(), server.hub.clone(), Duration::from_millis(50));
    let secret = store
        .create_code(&server.address(), server.fingerprint)
        .unwrap();
    let (mut link, welcome) = pair(&secret).await.unwrap();
    let key = welcome.device_key.clone().unwrap();
    ping(&mut link).await;

    // `zapfast-server devices revoke` runs in another process, with a store
    // of its own over the same folder.
    let command = DeviceStore::open(folder.path()).unwrap();
    command.revoke(&welcome.device_id).unwrap();
    closed(&mut link).await;
    assert_eq!(
        refusal(server.connect(with_key(&welcome, &key)).await),
        "Revoked"
    );
    watch.abort();
    server.stop().await;
}

#[tokio::test]
async fn repeated_failures_are_held_back() {
    let (server, store, _folder) = served(RateLimiter::new(3, Duration::from_secs(60))).await;
    let secret = store
        .create_code(&server.address(), server.fingerprint)
        .unwrap();
    let (_link, welcome) = pair(&secret).await.unwrap();
    let key = welcome.device_key.clone().unwrap();
    let wrong = Secret::new(PairingCode::from_bytes([3; 16]).to_secret().expose());
    for _ in 0..3 {
        assert_eq!(
            refusal(server.connect(with_key(&welcome, &wrong)).await),
            "UnknownDevice"
        );
    }
    // Even the right key waits now.
    match server.connect(with_key(&welcome, &key)).await {
        Err(ConnectError::Refused(Refusal::RateLimited { retry_after_secs })) => {
            assert!((1..=60).contains(&retry_after_secs));
        }
        Err(other) => panic!("rate limited, not {other:?}"),
        Ok(_) => panic!("rate limited, not welcomed"),
    }
    server.stop().await;
}

/// Every log record of this crate, kept for the scrubbing test.
struct Capture(Mutex<Vec<String>>);

impl log::Log for Capture {
    fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
        metadata.target().starts_with("zapfast")
    }

    fn log(&self, record: &log::Record<'_>) {
        if self.enabled(record.metadata()) {
            let line = format!("{} {} {}", record.level(), record.target(), record.args());
            self.0.lock().unwrap().push(line);
        }
    }

    fn flush(&self) {}
}

/// The process's logger: installed by the first test that asks. No other
/// test in this crate installs one.
fn capture() -> &'static Capture {
    static CAPTURE: OnceLock<&'static Capture> = OnceLock::new();
    CAPTURE.get_or_init(|| {
        let capture: &'static Capture = Box::leak(Box::new(Capture(Mutex::new(Vec::new()))));
        log::set_logger(capture).expect("no other logger in the test binary");
        log::set_max_level(log::LevelFilter::Debug);
        capture
    })
}

#[tokio::test]
async fn a_pairing_session_logs_no_secret() {
    let capture = capture();
    let (server, store, folder) = served(RateLimiter::new(3, Duration::from_secs(60))).await;
    let watch = watch_revocations(store.clone(), server.hub.clone(), Duration::from_millis(50));
    let secret = store
        .create_code(&server.address(), server.fingerprint)
        .unwrap();
    let text = secret.to_text();
    let code = secret.code().to_secret();

    let (link, welcome) = pair(&secret).await.unwrap();
    drop(link);
    let key = welcome.device_key.clone().unwrap();
    let (mut again, _) = server.connect(with_key(&welcome, &key)).await.unwrap();
    assert_eq!(refusal(pair(&secret).await), "BadPairingCode");
    let wrong = Secret::new(format!("{}x", key.expose()));
    assert_eq!(
        refusal(server.connect(with_key(&welcome, &wrong)).await),
        "UnknownDevice"
    );
    DeviceStore::open(folder.path())
        .unwrap()
        .revoke(&welcome.device_id)
        .unwrap();
    closed(&mut again).await;
    assert_eq!(
        refusal(server.connect(with_key(&welcome, &key)).await),
        "Revoked"
    );
    watch.abort();
    let address = server.address();
    server.stop().await;

    let logged = capture.0.lock().unwrap().join("\n");
    assert!(logged.contains("paired"), "the capture works");
    assert!(logged.contains("revoked"), "the capture works");
    let key_bytes = base64::Engine::decode(
        &base64::engine::general_purpose::URL_SAFE_NO_PAD,
        key.expose(),
    )
    .unwrap();
    let hex = |bytes: &[u8]| -> String { bytes.iter().map(|b| format!("{b:02x}")).collect() };
    for secret_text in [
        text.as_str(),
        &text["zapfast-remote:1:".len()..],
        code.expose(),
        &hex(secret.code().bytes()),
        key.expose(),
        &hex(&key_bytes),
        &format!("{key_bytes:?}"),
        &address,
        NAME,
    ] {
        assert!(
            !logged.contains(secret_text),
            "the log holds a secret, an address or a name"
        );
    }
}

/// The server's whole folder copied to another computer: the desktops know
/// it by its certificate and it knows them, so nobody pairs again.
#[tokio::test]
async fn a_server_restored_elsewhere_keeps_its_desktops() {
    fn copy(from: &std::path::Path, to: &std::path::Path) {
        std::fs::create_dir_all(to).unwrap();
        for entry in std::fs::read_dir(from).unwrap() {
            let entry = entry.unwrap();
            if entry.file_type().unwrap().is_dir() {
                copy(&entry.path(), &to.join(entry.file_name()));
            } else {
                std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
            }
        }
    }
    let old = tempfile::tempdir().unwrap();
    let data = DataDir::at(old.path());
    let store = Arc::new(DeviceStore::open(&data.identity_dir()).unwrap());
    let server = Server::on(data, ListenerConfig::default(), store.clone()).await;
    let pinned = server.fingerprint;
    let secret = store.create_code(&server.address(), pinned).unwrap();
    let (mut link, welcome) = pair(&secret).await.unwrap();
    let key = welcome.device_key.clone().expect("a key");
    link.close().await;
    server.stop().await;

    let new = tempfile::tempdir().unwrap();
    copy(old.path(), new.path());
    drop(old);
    let data = DataDir::at(new.path());
    let store = Arc::new(DeviceStore::open(&data.identity_dir()).unwrap());
    let server = Server::on(data, ListenerConfig::default(), store).await;
    assert_eq!(server.fingerprint, pinned);
    let hello = with_key(&welcome, &key);
    let (mut link, _) = connector::connect(&server.address(), pinned, hello)
        .await
        .unwrap();
    ping(&mut link).await;
    server.stop().await;
}
