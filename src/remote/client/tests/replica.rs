//! Desktops keeping a replica of the server's archive over the real link
//! (ADR-007, Phase 5 steps 5.3 and 5.4): the hub answers from a fixture
//! archive whose changes are captured, as a server's worker's are, and the
//! test writes that archive as the worker would. Every chat, message and
//! key is a fixture.

use super::*;
use crate::archive::Archive;
use crate::archive::replica::Replica;
use crate::archive::replicated::assert_same_tables;
use crate::remote::replica::ReplicaKeys;

pub(super) const ARCHIVE_KEY: [u8; 32] = [7; 32];

/// Recording workers whose archives' changes are captured, as the real
/// engine's are; the test opens and writes the archive itself.
pub(super) struct Capturing {
    pub(super) fake: Arc<Fake>,
}

impl Engine for Capturing {
    fn start(&self, dirs: &AccountDirs, waker: Waker) -> Backend {
        crate::archive::capture::enable(&dirs.archive_db());
        self.fake.start(dirs, waker)
    }

    fn key_identity(&self, _dirs: &AccountDirs) -> Option<String> {
        None
    }

    fn forget_key(&self, _identity: &str) -> anyhow::Result<()> {
        Ok(())
    }

    fn archive_key(&self, _dirs: &AccountDirs) -> anyhow::Result<zeroize::Zeroizing<[u8; 32]>> {
        Ok(zeroize::Zeroizing::new(ARCHIVE_KEY))
    }
}

pub(super) fn capturing_server() -> Server {
    let fake = Arc::new(Fake::default());
    let engine = Arc::new(Capturing { fake: fake.clone() });
    Server::start_engine(&["1"], HubConfig::default(), engine, fake)
}

/// Account 1's archive on the server, its changes captured.
pub(super) fn server_archive(server: &Server) -> Archive {
    let path = server_dirs(server, "1").archive_db();
    let archive = Archive::open_encrypted_for_test(&path, &ARCHIVE_KEY).unwrap();
    assert!(archive.capture_if_enabled(&path));
    archive
}

pub(super) fn last_change(server: &Server) -> u64 {
    crate::archive::capture::clock(&server_dirs(server, "1").archive_db())
        .and_then(|clock| clock.last())
        .unwrap()
}

/// One turn of the worker: `count` messages from `first` on, each with a
/// raw protobuf of `raw` bytes.
pub(super) fn turn(archive: &Archive, first: usize, count: usize, raw: usize) {
    archive.begin_batch().unwrap();
    archive.ensure_chat(CHAT, "Fixture").unwrap();
    for n in first..first + count {
        let row =
            crate::archive::tests::message(CHAT, &format!("M{n}"), 1_000 + n as i64, n % 2 == 0);
        archive
            .insert_message(&row, Some(&vec![n as u8; raw]))
            .unwrap();
    }
    archive.end_batch().unwrap();
}

/// A connected desktop with account 1 of `server` that keeps a replica
/// under `keys`, its folders in `root`.
pub(super) fn replica_desktop(
    server: &Server,
    root: &Path,
    keys: &ReplicaKeys,
) -> (RemoteLink, Backend) {
    let link = RemoteLink::connect(server.config());
    let mut remote = account("1", root);
    remote.replica = Some(keys.clone());
    let backend = Backend::remote(&link, remote, Waker::default());
    connected(&link);
    (link, backend)
}

pub(super) fn replica_path(root: &Path) -> PathBuf {
    crate::remote::replica::path(&account("1", root).dirs)
}

/// The replica, once its thread made it.
fn replica(root: &Path, keys: &ReplicaKeys) -> Option<Replica> {
    let path = replica_path(root);
    if !path.exists() {
        return None;
    }
    Replica::open(&path, &*keys.key(&path).ok()?).ok().flatten()
}

pub(super) fn applied(root: &Path, keys: &ReplicaKeys) -> u64 {
    replica(root, keys).map_or(0, |replica| replica.applied())
}

#[track_caller]
pub(super) fn wait_for_change(root: &Path, keys: &ReplicaKeys, seq: u64) {
    wait_until("the replica reaches the change", || {
        applied(root, keys) >= seq
    });
}

#[track_caller]
pub(super) fn assert_same(archive: &Archive, root: &Path, keys: &ReplicaKeys) {
    let replica = replica(root, keys).expect("a replica");
    assert_same_tables(archive.connection_for_test(), replica.connection_for_test());
}

#[cfg(unix)]
pub(super) fn file_id(path: &Path) -> u64 {
    use std::os::unix::fs::MetadataExt;
    std::fs::metadata(path).unwrap().ino()
}

#[test]
fn a_desktop_replica_follows_the_server_and_events_wait_for_their_change() {
    let server = capturing_server();
    let archive = server_archive(&server);
    turn(&archive, 0, 50, 200);
    let root = scratch();
    let keys = ReplicaKeys::memory();
    let (_link, backend) = replica_desktop(&server, root.path(), &keys);
    // The first sync is a snapshot.
    wait_for_change(root.path(), &keys, last_change(&server));
    assert_same(&archive, root.path(), &keys);

    // Each event comes after the change its turn committed, however long
    // that takes to travel and apply.
    let mut first = 50;
    for _ in 0..4 {
        turn(&archive, first, 150, 8_000);
        first += 150;
        let seq = last_change(&server);
        server.emit("1", typing(CHAT));
        event(&backend, is_typing);
        assert!(
            applied(root.path(), &keys) >= seq,
            "the event waited for change {seq}"
        );
    }
    assert_same(&archive, root.path(), &keys);
    // No staging file is left beside it.
    for file in crate::archive::replica::staging_files(&replica_path(root.path())) {
        assert!(!file.exists());
    }
}

#[cfg(unix)]
#[test]
fn a_desktop_away_inside_retention_catches_up_and_one_away_longer_takes_a_snapshot() {
    let server = capturing_server();
    let archive = server_archive(&server);
    turn(&archive, 0, 20, 100);
    let root = scratch();
    let keys = ReplicaKeys::memory();
    let path = replica_path(root.path());
    let (link, backend) = replica_desktop(&server, root.path(), &keys);
    wait_for_change(root.path(), &keys, last_change(&server));
    let made = file_id(&path);
    drop(backend);
    drop(link);

    // Away for a while: the log has every change it missed.
    for n in 0..3 {
        turn(&archive, 20 + n * 10, 10, 100);
    }
    let (link, backend) = replica_desktop(&server, root.path(), &keys);
    wait_for_change(root.path(), &keys, last_change(&server));
    assert_eq!(file_id(&path), made, "caught up without a snapshot");
    assert_same(&archive, root.path(), &keys);
    drop(backend);
    drop(link);

    // Away past the retention period: what it missed is gone from the log.
    for n in 0..3 {
        turn(&archive, 50 + n * 10, 10, 100);
    }
    let now = crate::util::now();
    archive
        .connection_for_test()
        .execute(
            "UPDATE change_log SET at = ?1 WHERE seq < ?2",
            rusqlite::params![
                now - crate::archive::capture::RETENTION_SECONDS - 1,
                last_change(&server) as i64
            ],
        )
        .unwrap();
    archive
        .retain_change_log_at(now, crate::archive::capture::RETENTION_BYTES)
        .unwrap();
    let (_link, _backend) = replica_desktop(&server, root.path(), &keys);
    wait_for_change(root.path(), &keys, last_change(&server));
    assert_ne!(file_id(&path), made, "a snapshot replaced it");
    assert_same(&archive, root.path(), &keys);
}

#[cfg(unix)]
#[test]
fn a_schema_change_on_the_server_gives_the_desktop_a_new_snapshot() {
    let server = capturing_server();
    let archive = server_archive(&server);
    turn(&archive, 0, 20, 100);
    let root = scratch();
    let keys = ReplicaKeys::memory();
    let path = replica_path(root.path());
    let (_link, _backend) = replica_desktop(&server, root.path(), &keys);
    wait_for_change(root.path(), &keys, last_change(&server));
    let made = file_id(&path);
    let before = last_change(&server);

    // The server's worker starts again on a newer schema.
    drop(archive);
    let archive_path = server_dirs(&server, "1").archive_db();
    let archive = Archive::open_encrypted_for_test(&archive_path, &ARCHIVE_KEY).unwrap();
    archive
        .connection_for_test()
        .execute_batch("ALTER TABLE contacts ADD COLUMN fixture TEXT")
        .unwrap();
    assert!(archive.capture_if_enabled(&archive_path));
    assert!(last_change(&server) > before, "a marker");
    turn(&archive, 20, 5, 100);
    wait_until("a snapshot replaces the replica", || {
        file_id(&path) != made && applied(root.path(), &keys) >= last_change(&server)
    });
    assert_same(&archive, root.path(), &keys);
}

#[test]
fn a_desktop_that_keeps_no_replica_hears_every_event_at_once() {
    let server = capturing_server();
    let archive = server_archive(&server);
    turn(&archive, 0, 5, 100);
    let root = scratch();
    let (_link, backend) = desktop(&server, root.path());
    turn(&archive, 5, 5, 100);
    server.emit("1", typing(CHAT));
    event(&backend, is_typing);
    assert!(!replica_path(root.path()).exists());
}
