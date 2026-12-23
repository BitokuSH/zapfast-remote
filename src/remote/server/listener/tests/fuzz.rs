//! Broken handshakes, thousands of them (see [`fuzz`](crate::remote::fuzz)):
//! inside TLS on a stream in memory, and before it on a real socket.

use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::*;
use crate::remote::fuzz::{mutated, rounds};

/// One WebSocket message as a client sends it. The mask is zero, so what is
/// changed at random is the message itself.
fn masked(opcode: u8, payload: &[u8]) -> Vec<u8> {
    let mut out = vec![0x80 | opcode];
    match u16::try_from(payload.len()) {
        Ok(length) if length > 125 => {
            out.push(0x80 | 126);
            out.extend_from_slice(&length.to_be_bytes());
        }
        _ => out.push(0x80 | payload.len() as u8),
    }
    out.extend_from_slice(&[0; 4]);
    out.extend_from_slice(payload);
    out
}

/// The upgrade request, then `frames`.
fn opening(frames: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"GET / HTTP/1.1\r\nHost: zapfast-server\r\nUpgrade: websocket\r\n\
        Connection: Upgrade\r\nSec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
        Sec-WebSocket-Version: 13\r\n\r\n"
        .to_vec();
    for frame in frames {
        out.extend_from_slice(frame);
    }
    out
}

fn said(hello: Hello) -> Vec<u8> {
    let encoded = crate::remote::codec::encode(&super::super::frame(Frame::Hello(hello))).unwrap();
    masked(2, &encoded)
}

/// Nobody gets in without the device's key, every caller is done with in
/// time, and the server goes on serving.
#[test]
fn fuzz_handshake() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let config = ListenerConfig {
        idle: Duration::from_secs(2),
        handshake: Duration::from_secs(2),
    };
    let server = runtime.block_on(Server::with(config, Arc::new(Fixture)));
    let pairing = Hello::new(
        "test",
        DeviceAuth::Pairing {
            code: Secret::new("AAAAAAAAAAAAAAAAAAAAAA"),
        },
        crate::i18n::Locale::default(),
        Some("fixture desk".into()),
    );
    let ping = super::super::frame(Frame::Ping(Ping { seq: 1 }));
    let ping = masked(2, &crate::remote::codec::encode(&ping).unwrap());
    let corpus = [
        opening(&[said(paired())]),
        opening(&[said(hello(DEVICE, "wrong-key-fixture"))]),
        opening(&[said(hello(REVOKED, KEY))]),
        opening(&[said(pairing)]),
        opening(&[masked(9, b"ping"), masked(10, b""), said(paired())]),
        opening(&[ping, masked(8, &[])]),
        opening(&[masked(1, b"text")]),
    ];
    let greeting = |input: Vec<u8>| {
        runtime.block_on(async {
            let (mut far, near) = tokio::io::duplex(1 << 20);
            let peer = "127.0.0.1:9".parse().unwrap();
            let deadline = tokio::time::Instant::now() + config.handshake;
            let greeted =
                super::super::greet(near, peer, &server.hub, Arc::new(Fixture), config, deadline);
            let caller = async {
                let _ = far.write_all(&input).await;
                let _ = far.shutdown().await;
                let mut answer = Vec::new();
                let _ = far.read_to_end(&mut answer).await;
            };
            let both = async {
                tokio::pin!(caller);
                tokio::pin!(greeted);
                tokio::select! {
                    greeted = &mut greeted => greeted.map(|(_, device)| device),
                    () = &mut caller => greeted.await.map(|(_, device)| device),
                }
            };
            tokio::time::timeout(3 * config.handshake, both)
                .await
                .expect("a caller is done with in time")
        })
    };
    assert_eq!(
        greeting(corpus[0].clone()),
        Some(DeviceId(DEVICE.into())),
        "unchanged, it is welcome"
    );
    let holds = |input: &[u8], text: &str| {
        input
            .windows(text.len())
            .any(|window| window == text.as_bytes())
    };
    let mut admitted = 0_u64;
    rounds("handshake", 600, |rng| {
        let input = mutated(rng, &corpus);
        if let Some(device) = greeting(input.clone()) {
            admitted += 1;
            assert_eq!(device.0, DEVICE);
            assert!(holds(&input, KEY), "nobody gets in without the key");
        }
    });
    println!("fuzz_handshake: {admitted} still had the key and were admitted");

    // And before TLS is up, over a socket.
    let mut first = Vec::new();
    let name = rustls::pki_types::ServerName::try_from("zapfast-server").unwrap();
    let tls = crate::remote::tls::client_config(server.fingerprint).unwrap();
    let mut client = rustls::ClientConnection::new(Arc::new(tls), name).unwrap();
    client.write_tls(&mut first).unwrap();
    let corpus = [first];
    rounds("handshake_tls", 200, |rng| {
        let input = mutated(rng, &corpus);
        runtime.block_on(async {
            let mut stream = TcpStream::connect(server.address()).await.unwrap();
            let _ = stream.write_all(&input).await;
            let _ = stream.shutdown().await;
            let mut answer = Vec::new();
            let _ = tokio::time::timeout(3 * config.handshake, stream.read_to_end(&mut answer))
                .await
                .expect("a caller is done with in time");
        });
    });
    runtime.block_on(async {
        assert!(server.connect(paired()).await.is_ok());
        server.stop().await;
    });
}
