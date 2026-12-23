//! Blobs and uploads through the hub (ADR-008): fixture files in the
//! temporary data directory, fetched and uploaded over loopback
//! connections. No real media and no user data.

use std::path::{Path, PathBuf};
use std::time::Instant;

use super::*;
use crate::remote::codec::{BLOB_CHUNK, BlobChunk, Reassembler, chunks};
use crate::remote::server::uploads::UploadLimits;
use crate::remote::transport::loopback_with_capacity;
use crate::remote::wire::{BlobKind, BlobRef, BlobRequest, Cancel, UploadId};

const CHAT: &str = "fixture-chat";

/// Fixture bytes that differ from chunk to chunk.
fn fixture(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 253) as u8).collect()
}

fn account_dirs(hub: &Harness, account: &str) -> AccountDirs {
    let dirs = hub.data.account(&AccountId(account.into()));
    std::fs::create_dir_all(dirs.media_cache_dir()).unwrap();
    dirs
}

/// Writes `bytes` into account `account`'s media cache as `name`.
fn media_file(hub: &Harness, account: &str, name: &str, bytes: &[u8]) -> PathBuf {
    let path = account_dirs(hub, account).media_cache_dir().join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

/// Has account `account`'s worker report `path` as message `message`'s
/// download; the blob each client hears it under.
async fn publish(
    hub: &Harness,
    account: &str,
    message: &str,
    path: &Path,
    clients: &mut [&mut Client],
) -> BlobRef {
    hub.emit(
        account,
        Event::Media {
            card: None,
            chat: CHAT.into(),
            message: message.into(),
            result: Ok(path.to_path_buf()),
        },
    );
    let mut heard = None;
    for client in clients {
        match client.notice().await {
            Broadcast::Media {
                result: Ok(blob), ..
            } => heard = Some(blob),
            other => panic!("the download's notice, not {other:?}"),
        }
    }
    heard.expect("a client hears it")
}

fn fixture_blob(account: &str, id: &str) -> BlobRef {
    BlobRef {
        account: RemoteAccountId(account.into()),
        chat: Some(CHAT.into()),
        id: id.into(),
        kind: BlobKind::Attachment,
    }
}

impl Client {
    /// The next message of any channel.
    async fn message(&mut self) -> Message {
        tokio::time::timeout(PATIENCE, self.link.receive())
            .await
            .expect("a message arrives")
            .expect("the connection is open")
    }

    async fn fetch(&mut self, account: &str, blob: BlobRef) -> RequestId {
        self.request(
            Some(account),
            RequestBody::Blob(BlobRequest::Fetch { blob }),
        )
        .await
    }

    /// Reads chunks of `stream` until the file is whole; the offsets seen.
    async fn whole_blob(&mut self, stream: RequestId, max: u64) -> (Vec<u8>, Vec<u64>) {
        let mut file = Reassembler::new(stream.0, max);
        let mut offsets = Vec::new();
        while !file.is_complete() {
            match self.message().await {
                Message::Blob(chunk) => {
                    offsets.push(chunk.offset);
                    file.accept(chunk).expect("chunks arrive in order");
                }
                other => panic!("a chunk, not {other:?}"),
            }
        }
        (file.finish().unwrap(), offsets)
    }

    async fn chunk(&mut self, chunk: BlobChunk) {
        self.link.send(Message::Blob(chunk)).await.unwrap();
    }

    /// Opens an upload of `bytes`; its id.
    async fn open_upload(&mut self, name: &str, size: u64) -> (RequestId, UploadId) {
        let id = self
            .request(
                None,
                RequestBody::Blob(BlobRequest::Upload {
                    name: name.into(),
                    size,
                }),
            )
            .await;
        let reply = self.reply().await;
        assert_eq!(reply.id, id);
        match reply.body {
            ReplyBody::UploadReady { upload } => (id, upload),
            other => panic!("an upload id, not {other:?}"),
        }
    }

    /// Uploads `bytes` whole under `name`.
    async fn upload(&mut self, name: &str, bytes: &[u8]) -> UploadId {
        let (id, upload) = self.open_upload(name, bytes.len() as u64).await;
        for chunk in chunks(upload.0, bytes) {
            self.chunk(chunk).await;
        }
        let reply = self.reply().await;
        assert_eq!(reply.id, id);
        assert!(
            matches!(reply.body, ReplyBody::Uploaded { upload: done } if done == upload),
            "{:?}",
            reply.body
        );
        upload
    }

    async fn failure(&mut self, id: RequestId) -> RequestFailure {
        let reply = self.reply().await;
        assert_eq!(reply.id, id);
        match reply.body {
            ReplyBody::Failed(failure) => failure,
            other => panic!("a failure, not {other:?}"),
        }
    }

    async fn send_files(&mut self, uploads: Vec<UploadId>) -> RequestId {
        self.action(
            Some("1"),
            Action::SendFiles {
                chat: CHAT.into(),
                uploads,
                documents: true,
                view_once: false,
                caption: None,
                mentions: Vec::new(),
                quoting: None,
            },
        )
        .await
    }
}

async fn eventually(what: &str, check: impl Fn() -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !check() {
        assert!(Instant::now() < deadline, "{what}");
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

// Downloads.

#[tokio::test]
async fn a_blob_streams_in_chunks_to_the_asker_only() {
    let hub = Harness::new(&["1"]);
    let mut asker = hub.client().await;
    let mut other = hub.client().await;
    let bytes = fixture(2 * BLOB_CHUNK + 1000);
    let path = media_file(&hub, "1", "fixture.bin", &bytes);
    let blob = publish(
        &hub,
        "1",
        "fixture-message",
        &path,
        &mut [&mut asker, &mut other],
    )
    .await;

    let id = asker.fetch("1", blob).await;
    let (received, offsets) = asker.whole_blob(id, u64::MAX).await;
    assert_eq!(received, bytes);
    assert_eq!(offsets, [0, BLOB_CHUNK as u64, 2 * BLOB_CHUNK as u64]);
    assert!(asker.quiet().await, "nothing follows the last chunk");
    assert!(other.quiet().await);

    // An empty file is one empty chunk.
    let path = media_file(&hub, "1", "empty.bin", b"");
    let blob = publish(
        &hub,
        "1",
        "empty-message",
        &path,
        &mut [&mut asker, &mut other],
    )
    .await;
    let id = asker.fetch("1", blob).await;
    assert_eq!(asker.whole_blob(id, 0).await, (Vec::new(), vec![0]));
}

#[tokio::test]
async fn blobs_the_server_does_not_hold_are_refused() {
    let hub = Harness::new(&["1", "2"]);
    let mut client = hub.client().await;
    let path = media_file(&hub, "1", "fixture.bin", b"fixture");
    let blob = publish(&hub, "1", "fixture-message", &path, &mut [&mut client]).await;

    let id = client
        .fetch("1", fixture_blob("1", "never-published"))
        .await;
    assert_eq!(client.failure(id).await, RequestFailure::UnknownBlob);
    // Asked under another account than the blob's.
    let id = client.fetch("2", blob.clone()).await;
    assert_eq!(client.failure(id).await, RequestFailure::UnknownBlob);
    let id = client
        .request(
            None,
            RequestBody::Blob(BlobRequest::Fetch { blob: blob.clone() }),
        )
        .await;
    assert_eq!(client.failure(id).await, RequestFailure::WrongScope);
    let id = client.fetch("9", blob.clone()).await;
    assert_eq!(client.failure(id).await, RequestFailure::UnknownAccount);

    // Published, then gone from disk.
    std::fs::remove_file(&path).unwrap();
    let id = client.fetch("1", blob).await;
    assert_eq!(client.failure(id).await, RequestFailure::BlobGone);
    assert!(client.quiet().await);
}

#[tokio::test]
async fn files_outside_the_account_s_media_are_never_served() {
    let hub = Harness::new(&["1", "2"]);
    let mut client = hub.client().await;
    let dirs = account_dirs(&hub, "1");
    // The archive, another account's media, and a way out through `..`.
    std::fs::write(dirs.archive_db(), b"fixture-archive").unwrap();
    let foreign = media_file(&hub, "2", "theirs.bin", b"fixture-theirs");
    let climbing = dirs
        .media_cache_dir()
        .join("..")
        .join("..")
        .join("..")
        .join("..")
        .join("state/accounts/1/archive.db");
    assert!(climbing.exists());
    let mut paths = vec![dirs.archive_db(), foreign, climbing];
    // A link in the media folder to a file outside it.
    #[cfg(unix)]
    {
        let link = dirs.media_cache_dir().join("link.bin");
        std::os::unix::fs::symlink(dirs.archive_db(), &link).unwrap();
        paths.push(link);
    }
    // The media folder itself.
    paths.push(dirs.media_cache_dir());

    for (index, path) in paths.iter().enumerate() {
        let blob = publish(
            &hub,
            "1",
            &format!("message-{index}"),
            path,
            &mut [&mut client],
        )
        .await;
        let id = client.fetch("1", blob).await;
        assert_eq!(
            client.failure(id).await,
            RequestFailure::UnknownBlob,
            "path {index}"
        );
        assert!(client.quiet().await, "no chunk of path {index}");
    }

    // A link inside the media folder to a file inside it is served.
    #[cfg(unix)]
    {
        let target = media_file(&hub, "1", "inside.bin", b"fixture-inside");
        let link = dirs.media_cache_dir().join("inside-link.bin");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let blob = publish(&hub, "1", "inside", &link, &mut [&mut client]).await;
        let id = client.fetch("1", blob).await;
        assert_eq!(client.whole_blob(id, 64).await.0, b"fixture-inside");
    }
}

/// 16 chunks, more than a slow client's link and the blob queue hold.
fn big_fixture() -> Vec<u8> {
    fixture(16 * BLOB_CHUNK)
}

#[tokio::test]
async fn a_cancel_stops_a_download() {
    let hub = Harness::new(&["1"]);
    let (near, far) = loopback_with_capacity(2);
    let mut client = hub.attach(near, far).await;
    let bytes = big_fixture();
    let path = media_file(&hub, "1", "big.bin", &bytes);
    let blob = publish(&hub, "1", "big", &path, &mut [&mut client]).await;

    let id = client.fetch("1", blob).await;
    let mut received = 0;
    assert!(matches!(client.message().await, Message::Blob(_)));
    received += 1;
    client.send(Frame::Cancel(Cancel { id })).await;
    loop {
        // Read slowly, as a client on a slow link does.
        tokio::time::sleep(Duration::from_millis(20)).await;
        match client.message().await {
            Message::Blob(chunk) => {
                assert_eq!(chunk.stream, id.0);
                received += 1;
            }
            Message::Frame {
                frame: Frame::Reply(reply),
                ..
            } => {
                assert_eq!(reply.id, id);
                assert!(matches!(reply.body, ReplyBody::Cancelled));
                break;
            }
            other => panic!("{other:?}"),
        }
    }
    // Chunks queued before the cancel may still come; then nothing.
    while let Ok(Ok(message)) = tokio::time::timeout(QUIET, client.link.receive()).await {
        assert!(matches!(message, Message::Blob(_)));
        received += 1;
    }
    assert!(received < 16, "{received} of 16 chunks came");
    // The connection carries on.
    client.sync().await;
}

/// The client counts a fetch it cancelled as running until it is answered.
#[tokio::test]
async fn a_cancel_that_comes_after_the_end_is_answered() {
    let hub = Harness::new(&["1"]);
    let mut client = hub.client().await;
    let path = media_file(&hub, "1", "small.bin", b"small");
    let blob = publish(&hub, "1", "small", &path, &mut [&mut client]).await;
    let id = client.fetch("1", blob).await;
    assert_eq!(client.whole_blob(id, 1 << 20).await.0, b"small");
    tokio::time::sleep(QUIET).await;
    client.send(Frame::Cancel(Cancel { id })).await;
    let reply = client.reply().await;
    assert_eq!(reply.id, id);
    assert!(matches!(reply.body, ReplyBody::Cancelled));
}

#[tokio::test]
async fn a_slow_blob_reader_does_not_hold_up_control_frames() {
    let hub = Harness::new(&["1"]);
    let (near, far) = loopback_with_capacity(2);
    let mut slow = hub.attach(near, far).await;
    let mut other = hub.client().await;
    let bytes = big_fixture();
    let path = media_file(&hub, "1", "big.bin", &bytes);
    let blob = publish(&hub, "1", "big", &path, &mut [&mut slow, &mut other]).await;

    let id = slow.fetch("1", blob).await;
    // The slow client reads nothing: its link holds two chunks, its task
    // waits to send a third, its blob queue is full.
    tokio::time::sleep(QUIET).await;
    // The other client is served at once.
    let started = Instant::now();
    other.sync().await;
    hub.emit("1", chat_removed("fixture-gone"));
    assert!(matches!(
        other.notice().await,
        Broadcast::ChatRemoved { .. }
    ));
    assert!(started.elapsed() < Duration::from_secs(1));

    // The slow client's notice overtakes every chunk not yet on its link.
    let mut file = Reassembler::new(id.0, u64::MAX);
    let mut chunks_before_notice = None;
    let mut chunks = 0;
    while !file.is_complete() || chunks_before_notice.is_none() {
        match slow.message().await {
            Message::Blob(chunk) => {
                file.accept(chunk).unwrap();
                chunks += 1;
            }
            Message::Frame {
                frame: Frame::Notice(notice),
                ..
            } => {
                assert!(matches!(notice.body, Broadcast::ChatRemoved { .. }));
                chunks_before_notice = Some(chunks);
            }
            other => panic!("{other:?}"),
        }
    }
    assert_eq!(file.finish().unwrap(), bytes);
    let before = chunks_before_notice.unwrap();
    assert!(before <= 3, "the notice waited behind {before} chunks");
}

#[tokio::test]
async fn a_client_that_takes_no_chunk_is_disconnected() {
    let config = HubConfig {
        blob_stall: Duration::from_millis(200),
        ..no_calls()
    };
    let hub = Harness::with_config(&["1"], config);
    let (near, far) = loopback_with_capacity(2);
    let mut stuck = hub.attach(near, far).await;
    let mut other = hub.client().await;
    let path = media_file(&hub, "1", "big.bin", &big_fixture());
    let blob = publish(&hub, "1", "big", &path, &mut [&mut stuck, &mut other]).await;

    stuck.fetch("1", blob).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let queued = stuck.until_closed().await;
    assert!(queued < 16, "{queued}");
    other.sync().await;
}

// Uploads.

#[tokio::test]
async fn an_upload_is_stored_then_sent_by_an_action() {
    let hub = Harness::new(&["1"]);
    let mut client = hub.client().await;
    let bytes = fixture(BLOB_CHUNK + 4000);
    let upload = client.upload("fixture report.pdf", &bytes).await;

    client.send_files(vec![upload]).await;
    let Command::SendFiles {
        paths, documents, ..
    } = hub.command("1").await
    else {
        panic!("SendFiles");
    };
    assert!(documents);
    let [path] = &paths[..] else {
        panic!("one file");
    };
    assert!(path.starts_with(hub.data.uploads_dir()));
    assert_eq!(path.file_name().unwrap(), "fixture report.pdf");
    assert_eq!(std::fs::read(path).unwrap(), bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&hub.data.uploads_dir()), 0o700);
    }

    // Another desktop cannot name it; the same desktop's other connection can.
    let (near, far) = loopback();
    let mut stranger = hub.attach_as("other-device", near, far).await;
    let id = stranger.send_files(vec![upload]).await;
    assert_eq!(stranger.failure(id).await, RequestFailure::UnknownUpload);
    let mut again = hub.client().await;
    again.send_files(vec![upload]).await;
    assert!(matches!(hub.command("1").await, Command::SendFiles { .. }));
}

#[tokio::test]
async fn an_upload_over_the_limits_is_refused() {
    let config = HubConfig {
        uploads: UploadLimits {
            per_file: 1024,
            total: 1536,
            ..UploadLimits::default()
        },
        ..no_calls()
    };
    let hub = Harness::with_config(&["1"], config);
    let mut client = hub.client().await;
    let upload = |size| {
        RequestBody::Blob(BlobRequest::Upload {
            name: "fixture.bin".into(),
            size,
        })
    };

    let id = client.request(None, upload(1025)).await;
    assert_eq!(client.failure(id).await, RequestFailure::TooLarge);
    client.open_upload("fixture.bin", 1024).await;
    let id = client.request(None, upload(1024)).await;
    assert_eq!(client.failure(id).await, RequestFailure::StoreFull);
    let id = client.request(Some("1"), upload(1)).await;
    assert_eq!(client.failure(id).await, RequestFailure::WrongScope);
}

#[tokio::test]
async fn a_chunk_that_does_not_fit_breaks_the_upload() {
    let hub = Harness::new(&["1"]);
    let mut client = hub.client().await;
    let bytes = fixture(BLOB_CHUNK + 10);
    let (id, upload) = client.open_upload("fixture.bin", bytes.len() as u64).await;
    let mut pieces = chunks(upload.0, &bytes);
    pieces.next();
    client.chunk(pieces.next().unwrap()).await;
    assert_eq!(client.failure(id).await, RequestFailure::UploadBroken);
    let action = client.send_files(vec![upload]).await;
    assert_eq!(client.failure(action).await, RequestFailure::UnknownUpload);
}

#[tokio::test]
async fn unused_uploads_expire() {
    let config = HubConfig {
        uploads: UploadLimits {
            expiry: Duration::from_millis(200),
            ..UploadLimits::default()
        },
        ..no_calls()
    };
    let hub = Harness::with_config(&["1"], config);
    let mut client = hub.client().await;
    let upload = client.upload("fixture.bin", b"fixture").await;
    let folder = hub.data.uploads_dir().join(upload.0.to_string());
    assert!(folder.exists());

    eventually("the upload's folder is removed", || !folder.exists()).await;
    let id = client.send_files(vec![upload]).await;
    assert_eq!(client.failure(id).await, RequestFailure::UnknownUpload);
}

#[tokio::test]
async fn closing_a_connection_discards_its_unfinished_upload() {
    let hub = Harness::new(&["1"]);
    let mut client = hub.client().await;
    let finished = client.upload("done.bin", b"fixture").await;
    let bytes = fixture(BLOB_CHUNK + 10);
    let (_, partial) = client.open_upload("fixture.bin", bytes.len() as u64).await;
    client
        .chunk(chunks(partial.0, &bytes).next().unwrap())
        .await;
    client.sync().await;
    let folder = hub.data.uploads_dir().join(partial.0.to_string());
    let file = folder.join("fixture.bin");
    assert_eq!(std::fs::metadata(&file).unwrap().len(), BLOB_CHUNK as u64);

    client.link.close().await;
    drop(client);
    eventually("the unfinished upload is removed", || !folder.exists()).await;
    // A finished upload stays for the device's next connection.
    let mut again = hub.client().await;
    again.send_files(vec![finished]).await;
    assert!(matches!(hub.command("1").await, Command::SendFiles { .. }));
}

#[tokio::test]
async fn a_cancel_discards_an_upload() {
    let hub = Harness::new(&["1"]);
    let mut client = hub.client().await;
    let bytes = fixture(BLOB_CHUNK + 10);
    let (id, upload) = client.open_upload("fixture.bin", bytes.len() as u64).await;
    client.chunk(chunks(upload.0, &bytes).next().unwrap()).await;
    client.send(Frame::Cancel(Cancel { id })).await;
    let reply = client.reply().await;
    assert_eq!(reply.id, id);
    assert!(matches!(reply.body, ReplyBody::Cancelled));
    let folder = hub.data.uploads_dir().join(upload.0.to_string());
    eventually("the cancelled upload is removed", || !folder.exists()).await;
    // A chunk after the cancel goes nowhere.
    client.chunk(chunks(upload.0, &bytes).nth(1).unwrap()).await;
    client.sync().await;
    assert!(!folder.exists());
}

#[tokio::test]
async fn startup_empties_the_upload_folder() {
    let root = tempfile::tempdir().unwrap();
    let uploads = DataDir::at(root.path()).uploads_dir();
    std::fs::create_dir_all(uploads.join("3")).unwrap();
    std::fs::write(uploads.join("3/left.bin"), b"fixture-left").unwrap();

    let hub = Harness::over(root, &["1"], no_calls());
    assert_eq!(
        std::fs::read_dir(hub.data.uploads_dir()).unwrap().count(),
        0
    );
    let mut client = hub.client().await;
    let id = client.send_files(vec![UploadId(3)]).await;
    assert_eq!(client.failure(id).await, RequestFailure::UnknownUpload);
}
