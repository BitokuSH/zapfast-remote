//! Serving blobs (ADR-008): the file a [`BlobRef`](crate::remote::wire::BlobRef)
//! names, streamed to the connection that asked for it.
//!
//! The hub resolves a blob through the account's table of published files
//! ([`files`](super::files)), which only the worker's own events fill, so a
//! client can name a file but never a path. Before a byte is read the path
//! is resolved again on disk, links and `..` included, and must lie inside
//! the account's media folders ([`roots`]): its cache (media, avatars,
//! stickers, GIFs) and its saved stickers. Anything else, such as the
//! session or the archive, or another account's files, is refused as a blob
//! the server does not hold.
//!
//! Each fetch is a task of its own that reads the file one
//! [`BLOB_CHUNK`] at a time and hands the chunks to the connection's blob
//! queue, [`BLOB_QUEUE`] chunks deep, waiting while it is full. The
//! connection's task sends a chunk only when no control frame is waiting,
//! so replies, notices and pongs overtake a download, and the file is read
//! only as fast as the client takes it: a download never fills the
//! connection's control queue, and holds at most one queue of chunks in
//! memory. A client that takes no chunk for [`BLOB_STALL`] is too slow and
//! is disconnected, as one whose control queue fills is (ADR-014).

use std::path::{Path, PathBuf};
use std::time::Duration;

use tokio::io::AsyncReadExt;
use tokio::sync::mpsc;

use crate::paths::AccountDirs;
use crate::remote::codec::{BLOB_CHUNK, BlobChunk, Message, plain_extension};
use crate::remote::wire::RequestFailure;

/// How many chunks wait for a connection, from all its downloads.
pub const BLOB_QUEUE: usize = 4;

/// How many blobs one connection may fetch at once.
pub const MAX_FETCHES: usize = 8;

/// How long a download waits for the client to take a chunk before the
/// connection counts as too slow.
pub const BLOB_STALL: Duration = Duration::from_secs(60);

/// How a download ended short of its last chunk.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FetchEnd {
    /// The file could not be served: the request fails with this.
    Failed(RequestFailure),
    /// The client took no chunk for the stall time.
    Stalled,
    /// The connection is gone.
    Closed,
}

/// The folders an account's blobs may come from.
pub fn roots(dirs: &AccountDirs) -> Vec<PathBuf> {
    vec![dirs.cache.clone(), dirs.saved_sticker_dir()]
}

/// Opens `path` if it is a file inside one of `roots`, links resolved, with
/// its length.
async fn open_under(
    path: &Path,
    roots: &[PathBuf],
) -> Result<(tokio::fs::File, u64), RequestFailure> {
    let gone = |error: std::io::Error| match error.kind() {
        std::io::ErrorKind::NotFound => RequestFailure::BlobGone,
        _ => RequestFailure::UnknownBlob,
    };
    let real = tokio::fs::canonicalize(path).await.map_err(gone)?;
    let mut inside = false;
    for root in roots {
        if let Ok(root) = tokio::fs::canonicalize(root).await
            && real.starts_with(&root)
            && real != root
        {
            inside = true;
            break;
        }
    }
    if !inside {
        return Err(RequestFailure::UnknownBlob);
    }
    let file = tokio::fs::File::open(&real).await.map_err(gone)?;
    let metadata = file.metadata().await.map_err(gone)?;
    if !metadata.is_file() {
        return Err(RequestFailure::UnknownBlob);
    }
    Ok((file, metadata.len()))
}

/// The extension a fetch's first chunk carries: the file's own, if it is
/// plain ([`plain_extension`]).
pub fn extension_of(path: &Path) -> Option<String> {
    let extension = path.extension()?.to_str()?;
    plain_extension(extension).then(|| extension.to_owned())
}

/// Streams the file at `path` as chunks of `stream` into `sink`, if it lies
/// inside `roots`. An empty file is one empty chunk; a file that shrinks
/// while it is read is gone.
pub async fn stream(
    stream: u64,
    path: PathBuf,
    roots: Vec<PathBuf>,
    sink: mpsc::Sender<Message>,
    stall: Duration,
) -> Result<(), FetchEnd> {
    let (file, total) = open_under(&path, &roots).await.map_err(FetchEnd::Failed)?;
    send(stream, file, total, 0, extension_of(&path), sink, stall).await
}

/// Streams a file the hub made itself, a snapshot, from `offset`, so a
/// download cut short resumes. An offset past the end fails as a file the
/// server does not hold.
pub async fn stream_own(
    stream: u64,
    path: PathBuf,
    offset: u64,
    sink: mpsc::Sender<Message>,
    stall: Duration,
) -> Result<(), FetchEnd> {
    use tokio::io::AsyncSeekExt;
    let gone = |_| FetchEnd::Failed(RequestFailure::UnknownBlob);
    let mut file = tokio::fs::File::open(&path).await.map_err(gone)?;
    let total = file.metadata().await.map_err(gone)?.len();
    if offset > total {
        return Err(FetchEnd::Failed(RequestFailure::UnknownBlob));
    }
    file.seek(std::io::SeekFrom::Start(offset))
        .await
        .map_err(gone)?;
    send(stream, file, total, offset, None, sink, stall).await
}

/// Sends `file`, `total` bytes long, from `offset` to its end.
async fn send(
    stream: u64,
    mut file: tokio::fs::File,
    total: u64,
    mut offset: u64,
    mut extension: Option<String>,
    sink: mpsc::Sender<Message>,
    stall: Duration,
) -> Result<(), FetchEnd> {
    loop {
        let want = (total - offset).min(BLOB_CHUNK as u64) as usize;
        let mut bytes = vec![0; want];
        let mut filled = 0;
        while filled < want {
            match file.read(&mut bytes[filled..]).await {
                Ok(0) => return Err(FetchEnd::Failed(RequestFailure::BlobGone)),
                Ok(read) => filled += read,
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
                Err(_) => return Err(FetchEnd::Failed(RequestFailure::BlobGone)),
            }
        }
        let chunk = BlobChunk {
            stream,
            offset,
            total: Some(total),
            extension: extension.take(),
            bytes,
        };
        offset += want as u64;
        match tokio::time::timeout(stall, sink.send(Message::Blob(chunk))).await {
            Ok(Ok(())) => {}
            Ok(Err(_)) => return Err(FetchEnd::Closed),
            Err(_) => return Err(FetchEnd::Stalled),
        }
        if offset >= total {
            return Ok(());
        }
    }
}
