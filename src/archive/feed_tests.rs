//! What a server feeds replicas, read from encrypted fixture archives.
//! Every chat, message and key here is made up.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use super::*;
use crate::archive::Archive;
use crate::archive::replicated::{REPLICATED, assert_same_tables, fail, scratch};
use crate::archive::tests::message;

const CHAT: &str = "15550001111@s.whatsapp.net";
const KEY: [u8; 32] = [7; 32];
const TRANSPORT: [u8; 32] = [3; 32];

fn encrypted(path: &Path) -> Archive {
    Archive::open_encrypted_for_test(path, &KEY).unwrap()
}

fn turn(archive: &Archive, work: impl FnOnce(&Archive)) {
    archive.begin_batch().unwrap();
    work(archive);
    archive.end_batch().unwrap();
}

/// Files `count` messages from `first` on, with a raw protobuf of `raw`
/// bytes each, in one turn.
fn messages(archive: &Archive, first: usize, count: usize, raw: usize) {
    turn(archive, |archive| {
        archive.ensure_chat(CHAT, "Fixture").unwrap();
        for n in first..first + count {
            let row = message(CHAT, &format!("M{n}"), 1_000 + n as i64, n % 2 == 0);
            archive
                .insert_message(&row, Some(&vec![n as u8; raw]))
                .unwrap();
        }
    });
}

fn files_in(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    names.sort();
    names
}

/// Joins pieces back into whole changes, as a client does.
fn whole(pieces: &[Piece]) -> Vec<(u64, Vec<u8>)> {
    let mut changes: Vec<(u64, Vec<u8>)> = Vec::new();
    for piece in pieces {
        match changes.last_mut() {
            Some((seq, bytes)) if *seq == piece.seq => bytes.extend_from_slice(&piece.bytes),
            _ => changes.push((piece.seq, piece.bytes.clone())),
        }
    }
    changes
}

#[test]
fn changes_come_in_order_cut_to_the_budget_and_resume_from_a_byte() {
    let directory = scratch();
    let path = directory.path().join("archive.db");
    let archive = encrypted(&path);
    let clock = archive.start_capture_for_test();
    let marker = clock.last().unwrap();
    messages(&archive, 0, 3, 100);
    messages(&archive, 3, 40, 4_000);
    messages(&archive, 43, 2, 100);
    let last = clock.last().unwrap();
    assert_eq!(last, marker + 3);
    let logged: Vec<(u64, Vec<u8>)> = archive
        .connection_for_test()
        .prepare("SELECT seq, changeset FROM change_log WHERE changeset IS NOT NULL ORDER BY seq")
        .unwrap()
        .query_map([], |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();

    let mut feed = Feed::open_with_key(&path, &KEY).unwrap();
    assert_eq!(feed.state().unwrap().last, last);
    // Everything at once.
    let all = feed.changes(marker, 0, 1 << 20).unwrap();
    assert!(!all.must_snapshot);
    assert_eq!(all.last, last);
    assert_eq!(whole(&all.pieces), logged);
    // Nothing after the newest.
    let none = feed.changes(last, 0, 1 << 20).unwrap();
    assert!(none.pieces.is_empty() && !none.must_snapshot);

    // A small budget: the large change comes in pieces, each reply asked
    // from the byte the last one reached.
    let mut pieces = Vec::new();
    let mut after = marker;
    let mut offset = 0;
    let mut replies = 0;
    while after < last {
        let reply = feed.changes(after, offset, 16 * 1024).unwrap();
        assert!(!reply.must_snapshot);
        replies += 1;
        for piece in &reply.pieces {
            let total = piece.total.unwrap();
            assert_eq!(piece.offset, offset);
            assert!(piece.bytes.len() <= 16 * 1024);
            if piece.offset + piece.bytes.len() as u64 == total {
                after = piece.seq;
                offset = 0;
            } else {
                offset += piece.bytes.len() as u64;
            }
        }
        pieces.extend(reply.pieces);
    }
    assert!(replies > 3, "the large change took several replies");
    assert_eq!(whole(&pieces), logged);
    // An offset past the change is refused.
    assert!(feed.changes(marker, 1 << 30, 1024).is_err());
}

#[test]
fn a_marker_ends_the_reply_and_a_dropped_change_requires_a_snapshot() {
    let directory = scratch();
    let path = directory.path().join("archive.db");
    let archive = encrypted(&path);
    let clock = archive.start_capture_for_test();
    let marker = clock.last().unwrap();
    let mut feed = Feed::open_with_key(&path, &KEY).unwrap();
    // A replica from before the first marker has no way through it.
    let before = feed.changes(0, 0, 1 << 20).unwrap();
    assert!(before.must_snapshot);
    assert!(before.pieces.is_empty());

    for n in 0..4 {
        messages(&archive, n * 10, 10, 50);
    }
    let seqs: Vec<u64> = (marker + 1..=clock.last().unwrap()).collect();
    // A replica inside the retention period catches up from the log.
    let inside = feed.changes(seqs[0], 0, 1 << 20).unwrap();
    assert!(!inside.must_snapshot);
    assert_eq!(inside.pieces.len(), 3);

    // The first two age out.
    let now = crate::util::now();
    archive
        .connection_for_test()
        .execute(
            "UPDATE change_log SET at = ?1 WHERE seq <= ?2",
            rusqlite::params![
                now - crate::archive::capture::RETENTION_SECONDS - 1,
                seqs[1] as i64
            ],
        )
        .unwrap();
    archive
        .retain_change_log_at(now, crate::archive::capture::RETENTION_BYTES)
        .unwrap();
    // One away past retention takes a snapshot; one that has every kept
    // change does not.
    assert!(feed.changes(seqs[0], 0, 1 << 20).unwrap().must_snapshot);
    let kept = feed.changes(seqs[1], 0, 1 << 20).unwrap();
    assert!(!kept.must_snapshot);
    assert_eq!(kept.pieces.len(), 2);

    // A schema change writes a marker, which ends the reply.
    drop(archive);
    let archive = encrypted(&path);
    archive
        .connection_for_test()
        .execute_batch("ALTER TABLE contacts ADD COLUMN fixture TEXT")
        .unwrap();
    let clock = archive.start_capture_for_test();
    messages(&archive, 100, 2, 50);
    let reply = feed.changes(seqs[3], 0, 1 << 20).unwrap();
    assert!(reply.must_snapshot, "the marker starts a new schema");
    let state = feed.state().unwrap();
    assert_eq!(state.last, clock.last().unwrap());
    // A replica at the marker follows the new schema's changes.
    let after_marker = feed.changes(state.snapshot_from, 0, 1 << 20).unwrap();
    assert!(!after_marker.must_snapshot);
    assert_eq!(after_marker.pieces.len(), 1);
    assert_eq!(
        after_marker.pieces[0].epoch,
        crate::archive::replicated::schema_epoch(archive.connection_for_test()).unwrap()
    );
}

#[test]
fn a_marker_inside_the_log_is_a_piece_without_a_changeset() {
    let directory = scratch();
    let path = directory.path().join("archive.db");
    let archive = encrypted(&path);
    let clock = archive.start_capture_for_test();
    messages(&archive, 0, 2, 50);
    let before = clock.last().unwrap();
    turn(&archive, |archive| {
        archive.snapshot_required();
        archive
            .ensure_chat("15550003333@s.whatsapp.net", "Cleared fixture")
            .unwrap();
    });
    messages(&archive, 2, 2, 50);
    let mut feed = Feed::open_with_key(&path, &KEY).unwrap();
    let state = feed.state().unwrap();
    // Seen from before it, the marker means a snapshot.
    assert!(state.must_snapshot(before));
    let reply = feed.changes(before, 0, 1 << 20).unwrap();
    assert!(reply.must_snapshot);
}

#[test]
fn a_snapshot_holds_the_replicated_tables_under_its_transport_key_only() {
    let directory = scratch();
    let path = directory.path().join("archive.db");
    let archive = encrypted(&path);
    let clock = archive.start_capture_for_test();
    messages(&archive, 0, 50, 300);
    // A file the server downloaded: its path is the server's alone.
    archive
        .connection_for_test()
        .execute(
            "INSERT INTO media_files (chat, id, slot, path) VALUES (?1, 'M3', '', ?2)",
            [CHAT, "/server/cache/fixture.jpg"],
        )
        .unwrap();
    let staging = directory.path().join("snapshots/1.snapshot");
    std::fs::create_dir_all(staging.parent().unwrap()).unwrap();
    let made = snapshot(&path, &KEY, &staging, &TRANSPORT).unwrap();
    assert_eq!(made.seq, clock.last().unwrap());
    assert_eq!(
        made.epoch,
        crate::archive::replicated::schema_epoch(archive.connection_for_test()).unwrap()
    );
    assert_eq!(made.size, std::fs::metadata(&staging).unwrap().len());
    assert_eq!(files_in(staging.parent().unwrap()), ["1.snapshot"]);

    // Not with the archive's key, nor as plain SQLite.
    assert!(crate::archive::encryption::keyed(&staging, &KEY).is_err());
    let plain = rusqlite::Connection::open(&staging).unwrap();
    assert!(
        plain
            .query_row("SELECT COUNT(*) FROM sqlite_master", [], |row| row
                .get::<_, i64>(0))
            .is_err()
    );
    let copy = crate::archive::encryption::keyed(&staging, &TRANSPORT).unwrap();
    assert_same_tables(archive.connection_for_test(), &copy);
    for table in ["change_log", "change_log_state"] {
        let present: bool = copy
            .query_row(
                "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE name = ?1)",
                [table],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!present, "{table} is not in a snapshot");
    }
    for table in LOCAL
        .iter()
        .filter(|table| !table.starts_with("change_log"))
    {
        let rows: i64 = copy
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(rows, 0, "{table} is the server's own");
    }
    let raw_server = archive
        .connection_for_test()
        .query_row("SELECT COUNT(*) FROM media_files", [], |row| {
            row.get::<_, i64>(0)
        })
        .unwrap();
    assert_eq!(raw_server, 1);
    let versions = |connection: &rusqlite::Connection| -> (i64, i64) {
        (
            connection
                .pragma_query_value(None, "user_version", |row| row.get(0))
                .unwrap(),
            connection
                .pragma_query_value(None, "application_id", |row| row.get(0))
                .unwrap(),
        )
    };
    assert_eq!(versions(&copy), versions(archive.connection_for_test()));
    assert!(REPLICATED.contains(&"messages"));
}

#[test]
fn an_interrupted_snapshot_leaves_no_file() {
    let directory = scratch();
    let path = directory.path().join("archive.db");
    let archive = encrypted(&path);
    archive.start_capture_for_test();
    messages(&archive, 0, 20, 100);
    let folder = directory.path().join("snapshots");
    std::fs::create_dir_all(&folder).unwrap();
    let staging = folder.join("1.snapshot");
    for step in ["snapshot export", "snapshot strip", "snapshot vacuum"] {
        fail::at(step);
        assert!(
            snapshot(&path, &KEY, &staging, &TRANSPORT).is_err(),
            "{step}"
        );
        assert!(files_in(&folder).is_empty(), "{step} left a file");
    }
    // The archive goes on as it was.
    messages(&archive, 20, 2, 100);
    snapshot(&path, &KEY, &staging, &TRANSPORT).unwrap();
    assert_eq!(files_in(&folder), ["1.snapshot"]);
}

/// A snapshot reads in a transaction of its own while the worker writes:
/// the worker is never refused, and the read is held only for the export.
#[test]
fn the_worker_writes_on_while_a_snapshot_is_made() {
    let directory = scratch();
    let path = directory.path().join("archive.db");
    let archive = encrypted(&path);
    archive.start_capture_for_test();
    for n in 0..20 {
        messages(&archive, n * 250, 250, 1_000);
    }
    drop(archive);

    let stop = Arc::new(AtomicBool::new(false));
    let turns = Arc::new(AtomicUsize::new(0));
    let writer = {
        let path = path.clone();
        let stop = stop.clone();
        let turns = turns.clone();
        std::thread::spawn(move || {
            let archive = encrypted(&path);
            archive.start_capture_for_test();
            let mut n = 100_000;
            let mut slowest = Duration::ZERO;
            while !stop.load(Ordering::SeqCst) {
                let started = Instant::now();
                messages(&archive, n, 5, 500);
                slowest = slowest.max(started.elapsed());
                n += 5;
                turns.fetch_add(1, Ordering::SeqCst);
            }
            slowest
        })
    };
    while turns.load(Ordering::SeqCst) < 2 {
        std::thread::sleep(Duration::from_millis(1));
    }
    let staging = directory.path().join("1.snapshot");
    let before = turns.load(Ordering::SeqCst);
    let made = snapshot(&path, &KEY, &staging, &TRANSPORT).unwrap();
    let during = turns.load(Ordering::SeqCst) - before;
    let wal = std::fs::metadata(path.with_extension("db-wal")).map_or(0, |meta| meta.len());
    stop.store(true, Ordering::SeqCst);
    let slowest = writer.join().expect("every write went through");
    println!(
        "snapshot of {} KiB: read held {} ms, {} ms in all; {during} writer turns meanwhile, slowest {} ms; WAL {} KiB",
        made.size / 1024,
        made.held.as_millis(),
        made.took.as_millis(),
        slowest.as_millis(),
        wal / 1024
    );
    assert!(made.held <= made.took);
    // The copy is consistent: it reflects exactly the changes up to its
    // number, whatever the writer committed meanwhile.
    let copy = crate::archive::encryption::keyed(&staging, &TRANSPORT).unwrap();
    let copied: i64 = copy
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    let archive = encrypted(&path);
    let logged_after: i64 = archive
        .connection_for_test()
        .query_row(
            "SELECT COUNT(*) FROM change_log WHERE seq > ?1",
            [made.seq as i64],
            |row| row.get(0),
        )
        .unwrap();
    let total: i64 = archive
        .connection_for_test()
        .query_row("SELECT COUNT(*) FROM messages", [], |row| row.get(0))
        .unwrap();
    assert_eq!(copied + 5 * logged_after, total);
}
