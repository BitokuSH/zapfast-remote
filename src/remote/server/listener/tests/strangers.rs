//! What someone who reaches the port without a code or a key can make the
//! server do: nothing past the handshake's small, short allowance.

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

use super::*;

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
