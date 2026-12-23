//! The WebSocket's opening (RFC 6455, section 4) on both ends.
//!
//! The WebSocket library has one of its own, which is not used: it panics on
//! a request whose path is no URI, on the server, and on an answer whose
//! `Sec-WebSocket-Accept` is too long, on the desktop, and gathers either in
//! memory for as long as it goes on. The release build aborts on a panic, so
//! one line from anyone who reaches the port would have stopped the server
//! with every account on it (step 7.1). This one reads the few words that
//! matter, from at most [`MAX_HEAD`] bytes, and takes nothing for granted.
//! What follows the head stays in the stream.

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};

/// The most bytes a request or an answer may have.
pub const MAX_HEAD: usize = 4 * 1024;

/// What the key is hashed with, from the RFC.
const GUID: &[u8] = b"258EAFA5-E914-47DA-95CA-C5AB0DC85B11";

/// The path and host the desktop names. The server serves one kind of
/// connection and looks at neither.
const HOST: &str = "zapfast-server";

/// Why there is no WebSocket. Holds nothing the other end said.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpgradeError {
    /// The connection failed or ended.
    Closed,
    /// More than [`MAX_HEAD`] bytes and no end.
    TooLong,
    /// Not the opening of a WebSocket.
    Unexpected,
}

/// The head of a request or answer, up to and with its empty line. Read a
/// byte at a time, from a stream that has its own buffer, so that nothing
/// after it is taken.
async fn head<S: AsyncRead + Unpin>(stream: &mut S) -> Result<Vec<u8>, UpgradeError> {
    let mut head = Vec::with_capacity(512);
    while !head.ends_with(b"\r\n\r\n") {
        if head.len() >= MAX_HEAD {
            return Err(UpgradeError::TooLong);
        }
        head.push(stream.read_u8().await.map_err(|_| UpgradeError::Closed)?);
    }
    Ok(head)
}

/// The value of the header `name`, without the spaces around it, if the head
/// has it exactly once.
fn header<'a>(head: &'a [u8], name: &str) -> Option<&'a [u8]> {
    let mut found = head
        .split(|byte| *byte == b'\n')
        .skip(1)
        .filter_map(|line| {
            let colon = line.iter().position(|byte| *byte == b':')?;
            line[..colon]
                .eq_ignore_ascii_case(name.as_bytes())
                .then(|| line[colon + 1..].trim_ascii())
        });
    let value = found.next()?;
    found.next().is_none().then_some(value)
}

/// What answers `key`.
fn answer(key: &[u8]) -> String {
    let mut digest = ring::digest::Context::new(&ring::digest::SHA1_FOR_LEGACY_USE_ONLY);
    digest.update(key);
    digest.update(GUID);
    STANDARD.encode(digest.finish())
}

/// The key of a request that asks for a WebSocket.
fn key(head: &[u8]) -> Option<&[u8]> {
    let line = head.split(|byte| *byte == b'\r').next()?;
    let asks = line.starts_with(b"GET ")
        && line.ends_with(b" HTTP/1.1")
        && header(head, "Upgrade")?.eq_ignore_ascii_case(b"websocket")
        && header(head, "Sec-WebSocket-Version")? == b"13";
    let key = header(head, "Sec-WebSocket-Key")?;
    // Sixteen bytes in base64.
    (asks && key.len() == 24 && STANDARD.decode(key).is_ok_and(|key| key.len() == 16))
        .then_some(key)
}

/// The server's end: reads the request and answers it.
pub async fn accept<S>(stream: &mut S) -> Result<(), UpgradeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let head = head(stream).await?;
    let (answer, taken) = match key(&head) {
        Some(key) => (
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\n\
                 Connection: Upgrade\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                answer(key)
            ),
            Ok(()),
        ),
        None => (
            "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n".to_owned(),
            Err(UpgradeError::Unexpected),
        ),
    };
    write(stream, &answer).await?;
    taken
}

/// The desktop's end: asks, and checks the answer.
pub async fn request<S>(stream: &mut S) -> Result<(), UpgradeError>
where
    S: AsyncRead + AsyncWrite + Unpin,
{
    let mut key = [0; 16];
    getrandom::fill(&mut key).map_err(|_| UpgradeError::Closed)?;
    let key = STANDARD.encode(key);
    let request = format!(
        "GET / HTTP/1.1\r\nHost: {HOST}\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\
         Sec-WebSocket-Key: {key}\r\nSec-WebSocket-Version: 13\r\n\r\n"
    );
    write(stream, &request).await?;
    let head = head(stream).await?;
    let switched = head.starts_with(b"HTTP/1.1 101 ")
        && header(&head, "Sec-WebSocket-Accept") == Some(answer(key.as_bytes()).as_bytes());
    switched.then_some(()).ok_or(UpgradeError::Unexpected)
}

async fn write<S: AsyncWrite + Unpin>(stream: &mut S, text: &str) -> Result<(), UpgradeError> {
    let written = async {
        stream.write_all(text.as_bytes()).await?;
        stream.flush().await
    };
    written.await.map_err(|_| UpgradeError::Closed)
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn answered(request: &[u8]) -> (Result<(), UpgradeError>, String) {
        let (mut far, mut near) = tokio::io::duplex(2 * MAX_HEAD);
        far.write_all(request).await.unwrap();
        far.shutdown().await.unwrap();
        let taken = accept(&mut near).await;
        drop(near);
        let mut said = String::new();
        far.read_to_string(&mut said).await.unwrap();
        (taken, said)
    }

    #[tokio::test]
    async fn both_ends_open_and_what_follows_stays_in_the_stream() {
        let (mut desktop, mut server) = tokio::io::duplex(1024);
        let (asked, taken) = tokio::join!(request(&mut desktop), async {
            let taken = accept(&mut server).await;
            server.write_all(b"next").await.unwrap();
            taken
        });
        assert_eq!((asked, taken), (Ok(()), Ok(())));
        let mut next = [0; 4];
        desktop.read_exact(&mut next).await.unwrap();
        assert_eq!(&next, b"next");
    }

    #[tokio::test]
    async fn the_answer_is_the_rfcs() {
        let (taken, said) = answered(
            b"GET /chat HTTP/1.1\r\nhost: x\r\nupgrade: WebSocket\r\nConnection: Upgrade\r\n\
              Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\nSec-WebSocket-Version: 13\r\n\r\n",
        )
        .await;
        assert_eq!(taken, Ok(()));
        assert!(said.contains("Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n"));
    }

    /// The library's client is taken, and its server takes this one's.
    #[tokio::test]
    async fn it_speaks_to_the_librarys_own_opening() {
        let (desktop, mut server) = tokio::io::duplex(4096);
        let library = tokio_websockets::ClientBuilder::new()
            .uri("ws://zapfast-server/")
            .unwrap();
        let (asked, taken) = tokio::join!(library.connect_on(desktop), accept(&mut server));
        assert!(asked.is_ok());
        assert_eq!(taken, Ok(()));
    }

    /// The first of these stopped the process while the library read it.
    #[tokio::test]
    async fn a_request_that_is_none_is_refused() {
        let rest = "Upgrade: websocket\r\nSec-WebSocket-Version: 13\r\n\
                    Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\r\n";
        let (taken, _) = answered(format!("GET /\"<> HTTP/1.1\r\n{rest}").as_bytes()).await;
        assert_eq!(taken, Ok(()), "the path is not looked at");
        for request in [
            format!("POST / HTTP/1.1\r\n{rest}"),
            format!("GET / HTTP/1.0\r\n{rest}"),
            "GET / HTTP/1.1\r\n\r\n".to_owned(),
            format!("GET / HTTP/1.1\r\nSec-WebSocket-Key: a\r\n{rest}"),
            format!("GET / HTTP/1.1\r\n{}", rest.replace("ZQ==", "")),
            format!("GET / HTTP/1.1\r\n{}", rest.replace("13", "12")),
            "\r\n\r\n".to_owned(),
        ] {
            let (taken, said) = answered(request.as_bytes()).await;
            assert_eq!(taken, Err(UpgradeError::Unexpected), "{request:?}");
            assert!(said.starts_with("HTTP/1.1 400 "));
        }
        let (taken, said) = answered(&[b'a'; MAX_HEAD + 1]).await;
        assert_eq!((taken, said.as_str()), (Err(UpgradeError::TooLong), ""));
        assert_eq!(answered(b"GET / HT").await.0, Err(UpgradeError::Closed));
    }

    /// The second kind stopped the desktop.
    #[tokio::test]
    async fn an_answer_that_is_none_is_refused() {
        for said in [
            "HTTP/1.1 200 OK\r\n\r\n".to_owned(),
            format!(
                "HTTP/1.1 101 Switching Protocols\r\nSec-WebSocket-Accept: {}\r\n\r\n",
                "A".repeat(400)
            ),
            "HTTP/1.1 101 Switching Protocols\r\n\
             Sec-WebSocket-Accept: s3pPLMBiTxaQ9kYGzzhZRbK+xOo=\r\n\r\n"
                .to_owned(),
        ] {
            let (mut desktop, mut server) = tokio::io::duplex(4096);
            server.write_all(said.as_bytes()).await.unwrap();
            assert_eq!(request(&mut desktop).await, Err(UpgradeError::Unexpected));
        }
    }
}
