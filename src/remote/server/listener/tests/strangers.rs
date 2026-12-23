//! What someone who reaches the port without a code or a key can make the
//! server do: nothing past the handshake's small, short allowance.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::*;
use crate::remote::server::doorway::MAX_HELLO;

type Tls = tokio_rustls::client::TlsStream<TcpStream>;

async fn tls(server: &Server) -> Tls {
    let tcp = TcpStream::connect(server.address()).await.unwrap();
    let config = crate::remote::tls::client_config(server.fingerprint).unwrap();
    let name = rustls::pki_types::ServerName::try_from("zapfast-server").unwrap();
    tokio_rustls::TlsConnector::from(Arc::new(config))
        .connect(name, tcp)
        .await
        .unwrap()
}

/// How many bytes of `chunk` again and again the server takes before it
/// hangs up.
async fn taken(stream: &mut Tls, chunk: &[u8]) -> usize {
    let mut sent = 0;
    let _ = tokio::time::timeout(PATIENCE, async {
        // Past what the sockets in between hold by themselves.
        while sent < 64 * 1024 * 1024 {
            if stream.write_all(chunk).await.is_err() || stream.flush().await.is_err() {
                return;
            }
            sent += chunk.len();
        }
    })
    .await;
    sent
}

#[tokio::test]
async fn an_endless_upgrade_request_is_cut_short() {
    let server = Server::start().await;
    let mut stream = tls(&server).await;
    stream
        .write_all(b"GET / HTTP/1.1\r\nHost: fixture\r\nX-Fixture: ")
        .await
        .unwrap();
    let started = std::time::Instant::now();
    // One header that never ends.
    let sent = taken(&mut stream, &[b'a'; 8 * 1024]).await;
    assert!(sent < 64 * 1024 * 1024, "the server read on: {sent} bytes");
    assert!(
        started.elapsed() < HANDSHAKE_TIMEOUT / 2,
        "cut by its size, not by the time"
    );
    // The desktops do not notice.
    assert!(server.connect(paired()).await.is_ok());
    server.stop().await;
}

/// This request once stopped the whole process, from inside the WebSocket
/// library.
#[tokio::test]
async fn a_request_for_what_is_no_address_harms_nothing() {
    let server = Server::start().await;
    let mut stream = tls(&server).await;
    stream
        .write_all(
            b"GET /\"<>{} HTTP/1.1\r\nHost: fixture\r\nUpgrade: websocket\r\n\
              Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
              Sec-WebSocket-Version: 13\r\n\r\n",
        )
        .await
        .unwrap();
    let _ = stream.shutdown().await;
    let mut answer = Vec::new();
    let _ = tokio::time::timeout(PATIENCE, stream.read_to_end(&mut answer)).await;
    assert!(server.connect(paired()).await.is_ok());
    server.stop().await;
}

#[tokio::test]
async fn a_first_message_larger_than_a_hello_is_refused_unread() {
    let server = Server::start().await;
    let mut long = paired();
    long.device_name = Some("x".repeat(MAX_HELLO));
    assert!(matches!(
        server.connect(long).await,
        Err(ConnectError::Closed | ConnectError::Unexpected)
    ));
    // Once admitted a desktop sends frames of the full size.
    let (mut link, _) = server.connect(paired()).await.unwrap();
    let text = "a".repeat(100 * 1024);
    send(
        &mut link,
        Frame::Request(Request {
            id: RequestId(1),
            account: Some(crate::remote::wire::RemoteAccountId("1".into())),
            body: RequestBody::Action(Action::SaveDraft {
                chat: "fixture-chat".into(),
                text: text.clone(),
            }),
        }),
    )
    .await;
    assert!(matches!(
        worker_command(&server).await,
        Command::SaveDraft { text: saved, .. } if saved == text
    ));
    server.stop().await;
}

#[tokio::test]
async fn a_slow_caller_has_one_time_for_the_whole_handshake() {
    let handshake = Duration::from_millis(600);
    let config = ListenerConfig {
        idle: Duration::from_secs(30),
        handshake,
    };
    let server = Server::with(config, Arc::new(Fixture)).await;
    let began = std::time::Instant::now();
    let stream = tls(&server).await;
    // The upgrade comes late, the hello never.
    tokio::time::sleep(handshake * 2 / 3).await;
    let (stream, _) = tokio_websockets::ClientBuilder::new()
        .uri("wss://zapfast-server/")
        .unwrap()
        .connect_on(stream)
        .await
        .unwrap();
    let mut link = crate::remote::websocket::WebSocket::new(stream, None);
    let ended = tokio::time::timeout(PATIENCE, link.receive()).await;
    assert!(matches!(ended, Ok(Err(TransportError::Closed))));
    assert!(began.elapsed() < handshake * 5 / 3, "{:?}", began.elapsed());
    server.stop().await;
}

/// Every address of 127.0.0.0/8 is this machine's on Linux alone.
#[cfg(target_os = "linux")]
#[tokio::test]
async fn one_address_cannot_keep_the_desktops_out() {
    let server = Server::start().await;
    let address = server.listening.local_addr();
    let mut held = Vec::new();
    for _ in 0..2 * PENDING_HANDSHAKES {
        let socket = tokio::net::TcpSocket::new_v4().unwrap();
        socket.bind("127.0.0.2:0".parse().unwrap()).unwrap();
        held.push(socket.connect(address).await.unwrap());
    }
    // The first of them wait; those past the share were dropped.
    let mut byte = [0];
    let last = held.last_mut().unwrap();
    let ended = tokio::time::timeout(PATIENCE, last.read(&mut byte)).await;
    assert!(!matches!(ended, Err(_) | Ok(Ok(1..))), "{ended:?}");
    // A desktop at another address gets in meanwhile.
    assert!(server.connect(paired()).await.is_ok());
    server.stop().await;
}
