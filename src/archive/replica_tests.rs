//! A replica made from a fixture server archive's snapshot and kept up to
//! date from its change log, interrupted at every step that writes. Every
//! chat, message and key here is made up.

use std::path::{Path, PathBuf};

use super::*;
use crate::archive::Archive;
use crate::archive::feed::{self, Feed};
use crate::archive::replicated::{assert_same_tables, fail, scratch};
use crate::archive::tests::message;
use crate::model::Content;

pub(super) const CHAT: &str = "15550001111@s.whatsapp.net";
const OTHER: &str = "15550002222@s.whatsapp.net";
const SERVER_KEY: [u8; 32] = [7; 32];
const TRANSPORT: [u8; 32] = [3; 32];
pub(super) const CLIENT_KEY: [u8; 32] = [9; 32];

/// A server's archive and a client's replica of it, in one folder.
pub(super) struct Pair {
    folder: tempfile::TempDir,
    archive: Archive,
    pub(super) feed: Feed,
}

impl Pair {
    pub(super) fn new() -> Self {
        let folder = scratch();
        let path = folder.path().join("server/archive.db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let archive = Archive::open_encrypted_for_test(&path, &SERVER_KEY).unwrap();
        archive.start_capture_for_test();
        std::fs::create_dir_all(folder.path().join("client")).unwrap();
        let feed = Feed::open_with_key(&path, &SERVER_KEY).unwrap();
        Self {
            folder,
            archive,
            feed,
        }
    }

    fn archive_path(&self) -> PathBuf {
        self.folder.path().join("server/archive.db")
    }

    fn replica_path(&self) -> PathBuf {
        self.folder.path().join("client/replica.db")
    }

    pub(super) fn turn(&self, work: impl FnOnce(&Archive)) {
        self.archive.begin_batch().unwrap();
        work(&self.archive);
        self.archive.end_batch().unwrap();
    }

    /// Makes a snapshot and puts it where a download leaves it.
    fn download(&self) -> feed::Snapshot {
        let staging = self.folder.path().join("server/1.snapshot");
        let made = feed::snapshot(&self.archive_path(), &SERVER_KEY, &staging, &TRANSPORT).unwrap();
        std::fs::rename(&staging, &staging_files(&self.replica_path())[0]).unwrap();
        made
    }

    pub(super) fn install(&self, previous: Option<Replica>) -> Result<Replica> {
        let made = self.download();
        Replica::install(
            &self.replica_path(),
            &staging_files(&self.replica_path())[0],
            &TRANSPORT,
            &CLIENT_KEY,
            Expected {
                seq: made.seq,
                epoch: &made.epoch,
            },
            previous,
        )
    }

    /// Applies every change the log has after the replica's, in replies
    /// of `budget` bytes; the changeset bytes it took.
    fn pull(&mut self, replica: &mut Replica, budget: usize) -> u64 {
        let mut bytes = 0;
        let mut partial: Vec<u8> = Vec::new();
        loop {
            let reply = self
                .feed
                .changes(replica.applied(), partial.len() as u64, budget)
                .unwrap();
            assert!(!reply.must_snapshot);
            if reply.pieces.is_empty() {
                return bytes;
            }
            for piece in reply.pieces {
                bytes += piece.bytes.len() as u64;
                partial.extend_from_slice(&piece.bytes);
                if partial.len() as u64 == piece.total.unwrap() {
                    replica
                        .apply(piece.seq, &piece.epoch, &std::mem::take(&mut partial))
                        .unwrap();
                }
            }
        }
    }

    fn assert_same(&self, replica: &Replica) {
        assert_same_tables(
            self.archive.connection_for_test(),
            replica.connection_for_test(),
        );
    }
}

fn count(connection: &rusqlite::Connection, table: &str) -> i64 {
    connection
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

fn staging_left(path: &Path) -> Vec<PathBuf> {
    staging_files(path)
        .into_iter()
        .filter(|file| file.exists())
        .collect()
}

pub(super) fn some_messages(archive: &Archive, first: usize, count: usize) {
    archive.ensure_chat(CHAT, "Fixture").unwrap();
    for n in first..first + count {
        let row = message(CHAT, &format!("M{n}"), 1_000 + n as i64, n % 3 == 0);
        archive.insert_message(&row, Some(b"raw fixture")).unwrap();
    }
}

#[test]
fn a_replica_follows_the_log_and_matches_the_server_table_by_table() {
    let mut pair = Pair::new();
    pair.turn(|archive| some_messages(archive, 0, 20));
    let mut replica = pair.install(None).unwrap();
    pair.assert_same(&replica);
    assert!(staging_left(&pair.replica_path()).is_empty());

    pair.turn(|archive| {
        archive.ensure_chat(OTHER, "Other fixture").unwrap();
        some_messages(archive, 20, 10);
        archive
            .set_edited_content(CHAT, "M1", &Content::text("edited fixture"), &[])
            .unwrap();
        archive
            .set_reaction(CHAT, "M2", OTHER, false, "👍")
            .unwrap();
        archive.star(CHAT, "M3", 2_000).unwrap();
        archive.set_draft(OTHER, "draft fixture", 2_010).unwrap();
    });
    pair.turn(|archive| {
        archive.delete_message(CHAT, "M4").unwrap();
        archive.delete_chat(OTHER).unwrap();
    });
    pair.pull(&mut replica, 1 << 20);
    pair.assert_same(&replica);
    let applied = replica.applied();
    assert_eq!(applied, pair.feed.state().unwrap().last);

    // What it reached is on disk with its rows.
    drop(replica);
    let replica = Replica::open(&pair.replica_path(), &CLIENT_KEY)
        .unwrap()
        .unwrap();
    assert_eq!(replica.applied(), applied);
    pair.assert_same(&replica);
}

#[test]
fn a_change_out_of_order_of_another_schema_or_in_conflict_changes_nothing() {
    let mut pair = Pair::new();
    pair.turn(|archive| some_messages(archive, 0, 5));
    let mut replica = pair.install(None).unwrap();
    let at = replica.applied();
    pair.turn(|archive| some_messages(archive, 5, 1));
    pair.turn(|archive| {
        archive
            .set_edited_content(CHAT, "M0", &Content::text("edited fixture"), &[])
            .unwrap();
    });
    let reply = pair.feed.changes(at, 0, 1 << 20).unwrap();
    let [first, second] = &reply.pieces[..] else {
        panic!("two changes");
    };

    assert!(matches!(
        replica.apply(second.seq, &second.epoch, &second.bytes),
        Err(ApplyError::Order { .. })
    ));
    assert!(matches!(
        replica.apply(first.seq, "another schema", &first.bytes),
        Err(ApplyError::Epoch)
    ));
    assert_eq!(replica.applied(), at);
    replica
        .apply(first.seq, &first.epoch, &first.bytes)
        .unwrap();

    // The replica lost the row the next change edits: a conflict.
    replica
        .connection_for_test()
        .execute("DELETE FROM messages WHERE id = 'M0'", [])
        .unwrap();
    let before = count(replica.connection_for_test(), "messages");
    assert!(matches!(
        replica.apply(second.seq, &second.epoch, &second.bytes),
        Err(ApplyError::Conflict)
    ));
    assert_eq!(replica.applied(), first.seq);
    assert_eq!(count(replica.connection_for_test(), "messages"), before);
    drop(replica);
    let reopened = Replica::open(&pair.replica_path(), &CLIENT_KEY)
        .unwrap()
        .unwrap();
    assert_eq!(reopened.applied(), first.seq);
}

#[test]
fn a_replica_stopped_mid_apply_keeps_its_old_state() {
    let mut pair = Pair::new();
    pair.turn(|archive| some_messages(archive, 0, 5));
    let mut replica = pair.install(None).unwrap();
    let at = replica.applied();
    pair.turn(|archive| some_messages(archive, 5, 30));
    let reply = pair.feed.changes(at, 0, 1 << 20).unwrap();
    let change = &reply.pieces[0];
    let messages = count(replica.connection_for_test(), "messages");

    fail::at("apply commit");
    assert!(
        replica
            .apply(change.seq, &change.epoch, &change.bytes)
            .is_err()
    );
    // As a process killed there: the file has no part of the change.
    drop(replica);
    let mut replica = Replica::open(&pair.replica_path(), &CLIENT_KEY)
        .unwrap()
        .unwrap();
    assert_eq!(replica.applied(), at);
    assert_eq!(count(replica.connection_for_test(), "messages"), messages);
    pair.pull(&mut replica, 1 << 20);
    pair.assert_same(&replica);
}

#[test]
fn an_interrupted_install_leaves_the_old_replica_readable() {
    let pair = Pair::new();
    pair.turn(|archive| some_messages(archive, 0, 10));
    let replica = pair.install(None).unwrap();
    let old = replica.applied();
    let old_messages = count(replica.connection_for_test(), "messages");
    pair.turn(|archive| some_messages(archive, 10, 10));

    let mut replica = Some(replica);
    for step in ["install checked", "install exported", "install verified"] {
        fail::at(step);
        assert!(pair.install(replica.take()).is_err(), "{step}");
        assert!(
            staging_left(&pair.replica_path()).is_empty(),
            "{step} left a staging file"
        );
        let reopened = Replica::open(&pair.replica_path(), &CLIENT_KEY)
            .unwrap()
            .unwrap();
        assert_eq!(reopened.applied(), old, "{step}");
        assert_eq!(
            count(reopened.connection_for_test(), "messages"),
            old_messages
        );
        replica = Some(reopened);
    }

    // A download cut short is cleaned away before anything else.
    std::fs::write(&staging_files(&pair.replica_path())[0], b"half a snapshot").unwrap();
    std::fs::write(&staging_files(&pair.replica_path())[1], b"half a replica").unwrap();
    clean_staging(&pair.replica_path()).unwrap();
    assert!(staging_left(&pair.replica_path()).is_empty());

    // A snapshot that is not what was announced is refused.
    let made = pair.download();
    let wrong = Replica::install(
        &pair.replica_path(),
        &staging_files(&pair.replica_path())[0],
        &TRANSPORT,
        &CLIENT_KEY,
        Expected {
            seq: made.seq,
            epoch: "another schema",
        },
        replica.take(),
    );
    assert!(wrong.is_err());
    let replica = Replica::open(&pair.replica_path(), &CLIENT_KEY)
        .unwrap()
        .unwrap();
    assert_eq!(replica.applied(), old);

    let installed = pair.install(Some(replica)).unwrap();
    assert!(installed.applied() > old);
    pair.assert_same(&installed);
    assert!(staging_left(&pair.replica_path()).is_empty());
}

#[test]
fn a_replica_reads_only_with_its_own_key() {
    let pair = Pair::new();
    pair.turn(|archive| some_messages(archive, 0, 3));
    drop(pair.install(None).unwrap());
    let path = pair.replica_path();
    assert!(Replica::open(&path, &SERVER_KEY).is_err());
    assert!(Replica::open(&path, &TRANSPORT).is_err());
    let plain = rusqlite::Connection::open(&path).unwrap();
    assert!(
        plain
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| row
                .get::<_, i64>(0))
            .is_err()
    );
    assert!(Replica::open(&path, &CLIENT_KEY).unwrap().is_some());
    // A file that is not a replica is refused, not taken for an empty one.
    let stranger = pair.folder.path().join("client/stranger.db");
    drop(crate::archive::encryption::keyed(&stranger, &CLIENT_KEY).unwrap());
    assert!(Replica::open(&stranger, &CLIENT_KEY).is_err());
    assert!(
        Replica::open(&pair.folder.path().join("client/none.db"), &CLIENT_KEY)
            .unwrap()
            .is_none()
    );
}

#[test]
fn a_schema_change_on_the_server_forces_a_snapshot() {
    let pair = Pair::new();
    pair.turn(|archive| some_messages(archive, 0, 3));
    let replica = pair.install(None).unwrap();
    let at = replica.applied();
    let old_epoch = replica.epoch().to_owned();

    // The server restarts with a new column.
    let path = pair.archive_path();
    let Pair {
        folder, archive, ..
    } = pair;
    drop(archive);
    let archive = Archive::open_encrypted_for_test(&path, &SERVER_KEY).unwrap();
    archive
        .connection_for_test()
        .execute_batch("ALTER TABLE contacts ADD COLUMN fixture TEXT")
        .unwrap();
    archive.start_capture_for_test();
    let mut pair = Pair {
        feed: Feed::open_with_key(&path, &SERVER_KEY).unwrap(),
        folder,
        archive,
    };
    pair.turn(|archive| some_messages(archive, 3, 2));
    assert!(pair.feed.changes(at, 0, 1 << 20).unwrap().must_snapshot);
    // A change of the new schema does not apply to the old replica.
    let state = pair.feed.state().unwrap();
    let after_marker = pair.feed.changes(state.snapshot_from, 0, 1 << 20).unwrap();
    let change = &after_marker.pieces[0];
    let mut replica = replica;
    assert!(matches!(
        replica.apply(at + 1, &change.epoch, &change.bytes),
        Err(ApplyError::Epoch)
    ));

    let mut replica = pair.install(Some(replica)).unwrap();
    assert_ne!(replica.epoch(), old_epoch);
    pair.assert_same(&replica);
    pair.turn(|archive| some_messages(archive, 5, 2));
    pair.pull(&mut replica, 1 << 20);
    pair.assert_same(&replica);
}

#[test]
fn a_new_snapshot_keeps_this_computers_files_for_rows_it_still_has() {
    let pair = Pair::new();
    pair.turn(|archive| some_messages(archive, 0, 5));
    let replica = pair.install(None).unwrap();
    replica
        .connection_for_test()
        .execute_batch(
            "INSERT INTO media_files (chat, id, slot, path) VALUES
                ('15550001111@s.whatsapp.net', 'M1', '', '/desk/cache/kept.jpg'),
                ('15550001111@s.whatsapp.net', 'M2', '', '/desk/cache/gone.jpg');",
        )
        .unwrap();
    pair.turn(|archive| {
        archive.delete_message(CHAT, "M2").unwrap();
    });
    let replica = pair.install(Some(replica)).unwrap();
    let paths: Vec<String> = replica
        .connection_for_test()
        .prepare("SELECT path FROM media_files")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(paths, ["/desk/cache/kept.jpg"]);
    pair.assert_same(&replica);
}

/// Installs a snapshot that `tamper` changed first, announced as it is, as a
/// server in the wrong hands would.
fn install_tampered(pair: &Pair, previous: Option<Replica>, tamper: &str) -> Result<Replica> {
    let made = pair.download();
    let download = staging_files(&pair.replica_path())[0].clone();
    let connection = keyed(&download, &TRANSPORT).unwrap();
    connection.execute_batch(tamper).unwrap();
    let epoch = schema_epoch(&connection).unwrap();
    drop(connection);
    Replica::install(
        &pair.replica_path(),
        &download,
        &TRANSPORT,
        &CLIENT_KEY,
        Expected {
            seq: made.seq,
            epoch: &epoch,
        },
        previous,
    )
}

#[test]
fn a_snapshot_with_code_of_its_own_is_not_installed() {
    let pair = Pair::new();
    pair.turn(|archive| some_messages(archive, 0, 3));
    let mut replica = pair.install(None).unwrap();
    for hostile in [
        "CREATE TRIGGER plant AFTER INSERT ON messages BEGIN
            INSERT OR REPLACE INTO media_files VALUES (NEW.chat, NEW.id, 'media', '/etc/passwd');
         END",
        "CREATE VIEW peek AS SELECT * FROM messages",
        "DROP TABLE contacts; CREATE VIEW contacts AS SELECT * FROM chats",
        "CREATE TABLE replica_state (key TEXT, value)",
        "CREATE TABLE another (x)",
    ] {
        let refused = install_tampered(&pair, Some(replica), hostile);
        assert!(refused.is_err(), "{hostile}");
        assert!(staging_left(&pair.replica_path()).is_empty());
        // The replica there was goes on.
        replica = Replica::open(&pair.replica_path(), &CLIENT_KEY)
            .unwrap()
            .unwrap();
        pair.assert_same(&replica);
    }
}

#[test]
fn a_snapshot_names_no_file_of_this_computer() {
    let pair = Pair::new();
    pair.turn(|archive| some_messages(archive, 0, 3));
    let replica = install_tampered(
        &pair,
        None,
        "INSERT INTO media_files VALUES ('15550001111@s.whatsapp.net', 'M1', 'media', '/etc/passwd');
         INSERT INTO sticker_files VALUES ('fixture', '/etc/passwd');
         INSERT INTO status_files VALUES ('fixture', '/etc/passwd');
         INSERT INTO local_meta VALUES ('download_folder:fixture', '/etc');",
    )
    .unwrap();
    for table in ["media_files", "sticker_files", "status_files", "local_meta"] {
        assert_eq!(count(replica.connection_for_test(), table), 0, "{table}");
    }
    pair.assert_same(&replica);
}

/// SQLite itself takes such a change as one of a table it does not have, but
/// the name once stopped the process on its way there.
#[test]
fn a_change_of_a_table_that_does_not_replicate_is_refused() {
    let mut pair = Pair::new();
    pair.turn(|archive| some_messages(archive, 0, 3));
    let mut replica = pair.install(None).unwrap();
    pair.turn(|archive| some_messages(archive, 3, 1));
    let at = replica.applied();
    let change = pair.feed.changes(at, 0, 1 << 20).unwrap().pieces.remove(0);
    let names: [&[u8]; 2] = [b"messag\xffs\0", b"media_f\0"];
    for name in names {
        let mut changeset = change.bytes.clone();
        let table = b"messages\0";
        let found = changeset
            .windows(table.len())
            .position(|window| window == table)
            .unwrap();
        changeset.splice(found..found + table.len(), name.iter().copied());
        assert!(replica.apply(at + 1, &change.epoch, &changeset).is_err());
        assert_eq!(replica.applied(), at);
    }
    replica.apply(at + 1, &change.epoch, &change.bytes).unwrap();
    pair.assert_same(&replica);
}
