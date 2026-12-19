//! The upload store alone, over a temporary folder and fixture bytes.

use super::*;
use crate::remote::codec::chunks;

fn device(name: &str) -> DeviceId {
    DeviceId(name.into())
}

fn small() -> UploadLimits {
    UploadLimits {
        per_file: 1024 * 1024,
        total: 2 * 1024 * 1024,
        count: 4,
        expiry: Duration::from_secs(60),
    }
}

fn store(limits: UploadLimits) -> (tempfile::TempDir, PathBuf, UploadStore) {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("cache/server/uploads");
    let store = UploadStore::open(&dir, limits).unwrap();
    (root, dir, store)
}

/// Fixture bytes that differ from chunk to chunk.
fn fixture(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

const ONE: ConnectionId = ConnectionId(1);
const TWO: ConnectionId = ConnectionId(2);

async fn upload_whole(store: &UploadStore, bytes: &[u8], name: &str) -> UploadId {
    let upload = store
        .begin(
            &device("a"),
            ONE,
            RequestId(1),
            name,
            bytes.len() as u64,
            Instant::now(),
        )
        .unwrap();
    let mut last = Written::Unknown;
    for chunk in chunks(upload.0, bytes) {
        last = store.write(ONE, chunk).await;
    }
    assert_eq!(
        last,
        Written::Complete {
            request: RequestId(1),
            upload
        }
    );
    upload
}

#[test]
fn names_lose_folders_and_control_characters() {
    assert_eq!(file_name("report.pdf"), "report.pdf");
    assert_eq!(file_name("../../etc/passwd"), "passwd");
    assert_eq!(file_name("C:\\Users\\x\\photo.jpg"), "photo.jpg");
    assert_eq!(file_name("a\nb\u{0}c.txt"), "a_b_c.txt");
    for empty in ["", "  ", ".", "..", "folder/", "/"] {
        assert_eq!(file_name(empty), "file", "{empty:?}");
    }
    let long = format!("{}.mp4", "é".repeat(300));
    let short = file_name(&long);
    assert!(short.len() <= MAX_NAME, "{}", short.len());
    assert!(short.ends_with(".mp4"));
    let no_extension = "x".repeat(500);
    assert_eq!(file_name(&no_extension).len(), MAX_NAME);
}

#[tokio::test]
async fn an_upload_is_stored_privately_and_named_by_its_device_only() {
    let (_root, dir, store) = store(small());
    let bytes = fixture(600 * 1024);
    let upload = upload_whole(&store, &bytes, "fixture.bin").await;

    let path = store.view(Some(&device("a"))).path(upload).unwrap();
    assert!(path.starts_with(&dir));
    assert_eq!(path.file_name().unwrap(), "fixture.bin");
    assert_eq!(std::fs::read(&path).unwrap(), bytes);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = |path: &Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode(&path), 0o600);
        assert_eq!(mode(path.parent().unwrap()), 0o700);
        assert_eq!(mode(&dir), 0o700);
    }

    assert_eq!(store.view(Some(&device("b"))).path(upload), None);
    assert_eq!(store.view(None).upload_of(&path), Some(upload));
    assert_eq!(store.view(Some(&device("b"))).upload_of(&path), None);
    assert_eq!(store.reserved(), bytes.len() as u64);
}

#[tokio::test]
async fn an_unfinished_upload_cannot_be_named() {
    let (_root, _dir, store) = store(small());
    let bytes = fixture(300 * 1024);
    let upload = store
        .begin(
            &device("a"),
            ONE,
            RequestId(1),
            "f",
            bytes.len() as u64,
            Instant::now(),
        )
        .unwrap();
    let first = chunks(upload.0, &bytes).next().unwrap();
    assert_eq!(store.write(ONE, first).await, Written::More);
    assert_eq!(store.view(Some(&device("a"))).path(upload), None);
}

#[tokio::test]
async fn an_empty_file_is_one_empty_chunk() {
    let (_root, _dir, store) = store(small());
    let upload = upload_whole(&store, &[], "empty.txt").await;
    let path = store.view(None).path(upload).unwrap();
    assert_eq!(std::fs::read(path).unwrap(), Vec::<u8>::new());
}

#[test]
fn sizes_over_the_limits_are_refused() {
    let (_root, _dir, store) = store(small());
    let now = Instant::now();
    let begin = |size| store.begin(&device("a"), ONE, RequestId(1), "f", size, now);
    assert_eq!(begin(1024 * 1024 + 1), Err(RequestFailure::TooLarge));
    begin(1024 * 1024).unwrap();
    begin(1024 * 1024).unwrap();
    assert_eq!(begin(1), Err(RequestFailure::StoreFull));
    // Cancelling one gives its space back.
    assert_eq!(store.cancel(ONE, RequestId(1)).len(), 2);
    assert_eq!(store.reserved(), 0);
    for _ in 0..4 {
        begin(0).unwrap();
    }
    assert_eq!(begin(0), Err(RequestFailure::StoreFull), "count");
}

#[tokio::test]
async fn a_chunk_that_does_not_fit_discards_the_upload() {
    let (_root, dir, store) = store(small());
    let bytes = fixture(600 * 1024);
    let now = Instant::now();

    // A gap.
    let upload = store
        .begin(
            &device("a"),
            ONE,
            RequestId(1),
            "f",
            bytes.len() as u64,
            now,
        )
        .unwrap();
    let mut pieces = chunks(upload.0, &bytes);
    assert_eq!(
        store.write(ONE, pieces.next().unwrap()).await,
        Written::More
    );
    assert!(dir.join(upload.0.to_string()).exists());
    pieces.next();
    assert_eq!(
        store.write(ONE, pieces.next().unwrap()).await,
        Written::Failed {
            request: RequestId(1),
            upload
        }
    );
    assert!(!dir.join(upload.0.to_string()).exists());
    assert!(store.is_empty());
    assert_eq!(store.reserved(), 0);

    // Another length, more than the length, and no length.
    for (total, extra) in [(Some(1), 0), (Some(10), 1), (None, 0)] {
        let upload = store
            .begin(&device("a"), ONE, RequestId(2), "f", 10, now)
            .unwrap();
        let chunk = BlobChunk {
            stream: upload.0,
            offset: 0,
            total,
            extension: None,
            bytes: vec![0; 10 + extra],
        };
        assert!(
            matches!(store.write(ONE, chunk).await, Written::Failed { .. }),
            "{total:?} {extra}"
        );
    }
    assert!(store.is_empty());
}

#[tokio::test]
async fn another_connection_cannot_write_into_an_upload() {
    let (_root, _dir, store) = store(small());
    let upload = store
        .begin(&device("a"), ONE, RequestId(1), "f", 4, Instant::now())
        .unwrap();
    let chunk = chunks(upload.0, b"abcd").next().unwrap();
    assert_eq!(store.write(TWO, chunk.clone()).await, Written::Unknown);
    let unknown = BlobChunk {
        stream: 999,
        ..chunk.clone()
    };
    assert_eq!(store.write(ONE, unknown).await, Written::Unknown);
    assert!(matches!(
        store.write(ONE, chunk).await,
        Written::Complete { .. }
    ));
}

#[tokio::test]
async fn closing_a_connection_discards_only_its_unfinished_uploads() {
    let (_root, dir, store) = store(small());
    let done = upload_whole(&store, b"done", "done.txt").await;
    let partial = store
        .begin(
            &device("a"),
            ONE,
            RequestId(2),
            "f",
            300 * 1024,
            Instant::now(),
        )
        .unwrap();
    let first = chunks(partial.0, &fixture(300 * 1024)).next().unwrap();
    assert_eq!(store.write(ONE, first).await, Written::More);
    store
        .begin(&device("a"), TWO, RequestId(1), "f", 4, Instant::now())
        .unwrap();

    let dirs = store.discard_partial(ONE);
    assert_eq!(dirs, vec![dir.join(partial.0.to_string())]);
    remove_dirs(dirs).await;
    assert!(!dir.join(partial.0.to_string()).exists());
    assert!(store.view(None).path(done).is_some());
    assert_eq!(
        store.len(),
        2,
        "the finished one and the other connection's"
    );
}

#[tokio::test]
async fn unused_uploads_expire_and_naming_one_keeps_it() {
    let expiry = Duration::from_millis(300);
    let (_root, dir, store) = store(UploadLimits { expiry, ..small() });
    let kept = upload_whole(&store, b"kept", "a").await;
    let dropped = upload_whole(&store, b"dropped", "b").await;
    assert!(store.expire(Instant::now()).is_empty());

    tokio::time::sleep(expiry / 2).await;
    // Naming `kept` in an action counts as using it.
    assert!(store.view(None).path(kept).is_some());
    tokio::time::sleep(expiry / 2 + Duration::from_millis(50)).await;
    let expired = store.expire(Instant::now());
    assert_eq!(expired, vec![dir.join(dropped.0.to_string())]);
    remove_dirs(expired).await;
    assert!(!dir.join(dropped.0.to_string()).exists());
    assert!(store.view(None).path(dropped).is_none());
    assert!(store.view(None).path(kept).is_some());
}

#[test]
fn startup_removes_what_an_earlier_run_left() {
    let root = tempfile::tempdir().unwrap();
    let dir = root.path().join("uploads");
    std::fs::create_dir_all(dir.join("7")).unwrap();
    std::fs::write(dir.join("7/left.bin"), b"left").unwrap();
    std::fs::write(dir.join("stray"), b"stray").unwrap();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o755)).unwrap();
    }

    let store = UploadStore::open(&dir, small()).unwrap();
    assert!(store.is_empty());
    assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(&dir).unwrap().permissions().mode() & 0o777;
        assert_eq!(mode, 0o700);
    }
}
