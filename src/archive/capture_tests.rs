//! Change capture on encrypted fixture archives. Every chat, message and
//! key here is made up.

use std::collections::BTreeSet;
use std::path::Path;

use rusqlite::Connection;
use rusqlite::fallible_streaming_iterator::FallibleStreamingIterator;
use rusqlite::session::{ChangesetIter, ConflictAction, ConflictType};
use rusqlite::types::Value;

use super::{LOCAL, LogState, REPLICATED, schema_epoch};
use crate::archive::Archive;
use crate::archive::tests::message;
use crate::model::{Content, Delivery, Media, MediaState};

const CHAT: &str = "15550001111@s.whatsapp.net";
const OTHER: &str = "15550002222@s.whatsapp.net";

fn encrypted(path: &Path, key: u8) -> Archive {
    Archive::open_encrypted_for_test(path, &[key; 32]).unwrap()
}

/// The log's rows in order: their number and changeset (none for a marker).
fn log(archive: &Archive) -> Vec<(u64, Option<Vec<u8>>)> {
    archive
        .connection_for_test()
        .prepare("SELECT seq, changeset FROM change_log ORDER BY seq")
        .unwrap()
        .query_map([], |row| Ok((row.get::<_, i64>(0)? as u64, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

/// The tables a changeset touches.
fn tables(changeset: &[u8]) -> BTreeSet<String> {
    let mut input: &[u8] = changeset;
    let reader: &mut dyn std::io::Read = &mut input;
    let mut items = ChangesetIter::start_strm(&reader).unwrap();
    let mut tables = BTreeSet::new();
    while let Some(item) = items.next().unwrap() {
        tables.insert(item.op().unwrap().table_name().to_owned());
    }
    tables
}

/// Applies one changeset in a transaction of its own, as a replica will:
/// a row the replica's own triggers already deleted is skipped, any other
/// conflict aborts.
fn apply(replica: &Connection, changeset: &[u8]) {
    replica.execute_batch("BEGIN").unwrap();
    let mut input: &[u8] = changeset;
    replica
        .apply_strm(
            &mut input,
            None::<fn(&str) -> bool>,
            |conflict, _item| match conflict {
                ConflictType::SQLITE_CHANGESET_NOTFOUND => ConflictAction::SQLITE_CHANGESET_OMIT,
                _ => ConflictAction::SQLITE_CHANGESET_ABORT,
            },
        )
        .unwrap();
    replica.execute_batch("COMMIT").unwrap();
}

/// Every row of `table`, ordered by every column.
fn rows(connection: &Connection, table: &str) -> Vec<Vec<Value>> {
    let columns: i64 = connection
        .query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('{table}')"),
            [],
            |row| row.get(0),
        )
        .unwrap();
    let columns = columns as usize;
    let order: Vec<String> = (1..=columns).map(|n| n.to_string()).collect();
    connection
        .prepare(&format!(
            "SELECT * FROM {table} ORDER BY {}",
            order.join(", ")
        ))
        .unwrap()
        .query_map([], |row| {
            (0..columns).map(|n| row.get::<_, Value>(n)).collect()
        })
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap()
}

fn count(connection: &Connection, table: &str) -> i64 {
    connection
        .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
}

/// One turn of a server's worker: its writes in one outer batch.
fn turn(archive: &Archive, work: impl FnOnce(&Archive)) {
    archive.begin_batch().unwrap();
    work(archive);
    archive.end_batch().unwrap();
}

fn photo(path: &str) -> Content {
    Content::Image {
        caption: Some("a synthetic caption".into()),
        media: Media {
            mime: "image/jpeg".into(),
            size: 10,
            width: Some(4),
            height: Some(3),
            album: None,
            path: Some(path.into()),
            state: MediaState::Idle,
        },
        motion: None,
    }
}

#[test]
fn sqlcipher_is_built_with_the_session_extension() {
    let directory = tempfile::tempdir().unwrap();
    let archive = encrypted(&directory.path().join("archive.db"), 7);
    let connection = archive.connection_for_test();
    let options: Vec<String> = connection
        .prepare("PRAGMA compile_options")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for option in ["ENABLE_SESSION", "ENABLE_PREUPDATE_HOOK", "HAS_CODEC"] {
        assert!(
            options.iter().any(|known| known == option),
            "{option} is not compiled in"
        );
    }
    let cipher: String = connection
        .query_row("PRAGMA cipher_version", [], |row| row.get(0))
        .unwrap();
    assert!(!cipher.is_empty(), "the archive is SQLCipher's");
}

#[test]
fn every_table_is_replicated_or_local() {
    let archive = Archive::in_memory().unwrap();
    archive.start_capture_for_test();
    let tables: BTreeSet<String> = archive
        .connection_for_test()
        .prepare("SELECT name FROM sqlite_master WHERE type = 'table' AND name NOT LIKE 'sqlite_%'")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    for table in &tables {
        assert!(
            REPLICATED.contains(&table.as_str()) ^ LOCAL.contains(&table.as_str()),
            "{table} must be listed in exactly one of REPLICATED and LOCAL"
        );
    }
    for table in REPLICATED.iter().chain(LOCAL) {
        assert!(tables.contains(*table), "{table} is listed but not created");
    }
    // The session extension skips a table without a primary key silently.
    for table in REPLICATED {
        let keyed: bool = archive
            .connection_for_test()
            .query_row(
                &format!("SELECT EXISTS (SELECT 1 FROM pragma_table_info('{table}') WHERE pk > 0)"),
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert!(keyed, "{table} has no primary key");
    }
}

/// Sends, edits, reactions, receipts, stars, a draft, a download and
/// deletions, each turn captured as one changeset, rebuild the server's
/// rows on a replica under another key; the download stays on the server.
#[test]
fn changesets_rebuild_the_archive_on_an_encrypted_replica() {
    let directory = tempfile::tempdir().unwrap();
    let server = encrypted(&directory.path().join("server/archive.db"), 7);
    // The pre-state: an archive opened the same way, under its own key.
    let replica = encrypted(&directory.path().join("replica/archive.db"), 9);
    let clock = server.start_capture_for_test();
    // The first start writes a marker: the log knows no schema yet.
    let marker = log(&server);
    assert_eq!(marker.len(), 1);
    assert!(marker[0].1.is_none());
    assert_eq!(clock.last(), Some(marker[0].0));

    turn(&server, |archive| {
        archive.ensure_chat(CHAT, "Fixture").unwrap();
        archive.ensure_chat(OTHER, "Other fixture").unwrap();
        for n in 0..5 {
            let mut sent = message(CHAT, &format!("SENT{n}"), 1_000 + n, true);
            sent.status = Delivery::Pending;
            archive.insert_message(&sent, Some(b"raw fixture")).unwrap();
        }
        let mut received = message(CHAT, "PHOTO", 1_010, false);
        received.content = photo("/server/cache/photo.jpg");
        archive.insert_message(&received, None).unwrap();
    });
    turn(&server, |archive| {
        archive
            .set_status(CHAT, "SENT0", Delivery::Read, 1_020)
            .unwrap();
        archive
            .set_edited_content(CHAT, "SENT1", &Content::text("edited fixture"), &[])
            .unwrap();
        archive.record_edit_id(CHAT, "EDIT1", "SENT1").unwrap();
        archive
            .set_reaction(CHAT, "SENT2", OTHER, false, "👍")
            .unwrap();
        archive.star(CHAT, "SENT3", 1_030).unwrap();
        archive.set_draft(OTHER, "draft fixture", 1_040).unwrap();
    });
    // An empty turn writes nothing.
    let before = log(&server).len();
    turn(&server, |_| {});
    assert_eq!(log(&server).len(), before);
    turn(&server, |archive| {
        archive
            .put_media_path_at(
                CHAT,
                "PHOTO",
                None,
                Some(Path::new("/server/cache/photo2.jpg")),
            )
            .unwrap();
        archive.delete_message(CHAT, "SENT4").unwrap();
        archive.delete_chat(OTHER).unwrap();
    });

    let entries = log(&server);
    assert_eq!(entries.len(), 4, "one entry a turn that changed something");
    let mut last = 0;
    for (seq, changeset) in &entries {
        assert!(*seq > last, "numbers grow");
        last = *seq;
        let Some(changeset) = changeset else {
            continue;
        };
        for table in tables(changeset) {
            assert!(
                REPLICATED.contains(&table.as_str()),
                "{table} is not replicated"
            );
        }
        apply(replica.connection_for_test(), changeset);
    }
    assert_eq!(clock.last(), Some(last));
    for table in REPLICATED {
        assert_eq!(
            rows(server.connection_for_test(), table),
            rows(replica.connection_for_test(), table),
            "{table} differs"
        );
    }
    assert!(count(server.connection_for_test(), "messages") > 0);
    assert_eq!(count(server.connection_for_test(), "media_files"), 1);
    assert_eq!(count(replica.connection_for_test(), "media_files"), 0);
    assert_eq!(
        replica.message(CHAT, "SENT1").unwrap().unwrap().content,
        Content::text("edited fixture")
    );
    assert!(replica.message(CHAT, "SENT4").unwrap().is_none());
    // The replica's file is not readable with the server's key.
    drop(replica);
    assert!(
        Archive::open_encrypted_for_test(&directory.path().join("replica/archive.db"), &[7; 32])
            .is_err()
    );
}

#[test]
fn the_schema_epoch_follows_the_schema_and_a_new_one_requires_a_snapshot() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("archive.db");
    let archive = encrypted(&path, 7);
    archive.start_capture_for_test();
    turn(&archive, |archive| {
        archive.ensure_chat(CHAT, "Fixture").unwrap()
    });
    let first = archive.change_log_state().unwrap();
    let epoch = schema_epoch(archive.connection_for_test()).unwrap();
    drop(archive);

    // Opening again with the same schema ships on from where it was.
    let archive = encrypted(&path, 7);
    let clock = archive.start_capture_for_test();
    assert_eq!(archive.change_log_state().unwrap(), first);
    assert_eq!(clock.last(), Some(first.last));
    assert!(!first.must_snapshot(first.last));
    drop(archive);

    // A column the log has not seen: a new epoch and a marker.
    let archive = encrypted(&path, 7);
    archive
        .connection_for_test()
        .execute_batch("ALTER TABLE contacts ADD COLUMN fixture TEXT")
        .unwrap();
    archive.start_capture_for_test();
    let changed = schema_epoch(archive.connection_for_test()).unwrap();
    assert_ne!(changed, epoch);
    let state = archive.change_log_state().unwrap();
    assert_eq!(state.last, first.last + 1);
    assert_eq!(state.snapshot_from, state.last);
    assert!(state.must_snapshot(first.last));
    assert!(!state.must_snapshot(state.last));
    let epochs: Vec<String> = archive
        .connection_for_test()
        .prepare("SELECT epoch FROM change_log ORDER BY seq DESC LIMIT 1")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(epochs, std::slice::from_ref(&changed));
    // A local table is not part of the epoch.
    archive
        .connection_for_test()
        .execute_batch("CREATE INDEX media_files_fixture ON media_files (path)")
        .unwrap();
    assert_eq!(
        schema_epoch(archive.connection_for_test()).unwrap(),
        changed
    );
}

#[test]
fn clearing_requires_a_snapshot_instead_of_every_deletion() {
    let archive = Archive::in_memory().unwrap();
    archive.start_capture_for_test();
    turn(&archive, |archive| {
        archive.ensure_chat(CHAT, "Fixture").unwrap();
        archive
            .insert_message(&message(CHAT, "A", 1, false), None)
            .unwrap();
    });
    turn(&archive, |archive| archive.clear().unwrap());
    let entries = log(&archive);
    let (seq, changeset) = entries.last().unwrap();
    assert!(changeset.is_none(), "a marker, not the deletions");
    let state = archive.change_log_state().unwrap();
    assert_eq!(state.snapshot_from, *seq);
    assert!(state.must_snapshot(seq - 1));
    // The session records again after the marker.
    turn(&archive, |archive| {
        archive.ensure_chat(OTHER, "Other").unwrap()
    });
    let entries = log(&archive);
    assert!(entries.last().unwrap().1.is_some());
}

#[test]
fn a_backfill_that_writes_requires_a_snapshot_and_one_that_does_not_ships_nothing() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("archive.db");
    let archive = encrypted(&path, 7);
    archive.start_capture_for_test();
    turn(&archive, |archive| {
        archive.ensure_chat(CHAT, "Fixture").unwrap()
    });
    let before = archive.change_log_state().unwrap();

    let derived = archive.begin_derived();
    assert!(derived.is_some());
    archive.end_derived(derived);
    assert_eq!(archive.change_log_state().unwrap(), before);

    let derived = archive.begin_derived();
    archive
        .insert_message(&message(CHAT, "A", 1, false), None)
        .unwrap();
    archive.end_derived(derived);
    let after = archive.change_log_state().unwrap();
    assert_eq!(after.last, before.last + 1);
    assert_eq!(after.snapshot_from, after.last);
    assert!(log(&archive).last().unwrap().1.is_none());

    // A backfill the process never finished is marked at the next start.
    // The process stops before `end_derived` runs.
    let _interrupted = archive.begin_derived();
    archive
        .insert_message(&message(CHAT, "B", 2, false), None)
        .unwrap();
    drop(archive);
    let archive = encrypted(&path, 7);
    archive.start_capture_for_test();
    let restarted = archive.change_log_state().unwrap();
    assert_eq!(restarted.last, after.last + 1);
    assert_eq!(restarted.snapshot_from, restarted.last);
}

#[test]
fn writes_outside_a_turn_ship_with_the_next_one() {
    let archive = Archive::in_memory().unwrap();
    archive.start_capture_for_test();
    let before = log(&archive).len();
    archive.ensure_chat(CHAT, "Fixture").unwrap();
    assert_eq!(log(&archive).len(), before);
    turn(&archive, |archive| {
        archive.ensure_chat(OTHER, "Other").unwrap()
    });
    let entries = log(&archive);
    assert_eq!(entries.len(), before + 1);
    let tables = tables(entries.last().unwrap().1.as_deref().unwrap());
    assert!(tables.contains("chats"));
}

#[test]
fn nested_batches_ship_once_with_the_outermost() {
    let archive = Archive::in_memory().unwrap();
    archive.start_capture_for_test();
    let before = log(&archive).len();
    turn(&archive, |archive| {
        turn(archive, |archive| {
            archive.ensure_chat(CHAT, "Fixture").unwrap()
        });
        assert_eq!(log(archive).len(), before, "an inner batch ships nothing");
        turn(archive, |archive| {
            archive.ensure_chat(OTHER, "Other").unwrap()
        });
    });
    assert_eq!(log(&archive).len(), before + 1);
}

#[test]
fn retention_drops_old_entries_and_records_the_low_water_mark() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("archive.db");
    let archive = encrypted(&path, 7);
    archive.start_capture_for_test();
    for n in 0..6 {
        turn(&archive, |archive| {
            archive
                .ensure_chat(&format!("1555000{n:04}@s.whatsapp.net"), "Fixture")
                .unwrap();
        });
    }
    let entries = log(&archive);
    let seqs: Vec<u64> = entries.iter().map(|(seq, _)| *seq).collect();
    let now = crate::util::now();
    // The first three are past the retention period.
    archive
        .connection_for_test()
        .execute(
            "UPDATE change_log SET at = ?1 WHERE seq <= ?2",
            rusqlite::params![now - super::RETENTION_SECONDS - 1, seqs[2] as i64],
        )
        .unwrap();
    archive
        .retain_change_log_at(now, super::RETENTION_BYTES)
        .unwrap();
    let kept: Vec<u64> = log(&archive).iter().map(|(seq, _)| *seq).collect();
    assert_eq!(kept, seqs[3..]);
    let state = archive.change_log_state().unwrap();
    assert_eq!(state.low_water, seqs[3]);
    assert!(state.must_snapshot(seqs[1]), "needs a dropped entry");
    assert!(!state.must_snapshot(seqs[2]), "needs only kept entries");

    // Past the byte limit the oldest go, never the newest.
    let newest = *kept.last().unwrap();
    archive.retain_change_log_at(now, 1).unwrap();
    let kept: Vec<u64> = log(&archive).iter().map(|(seq, _)| *seq).collect();
    assert_eq!(kept, [newest]);
    assert_eq!(archive.change_log_state().unwrap().low_water, newest);

    // Numbers go on after the entries are dropped, and after a restart.
    drop(archive);
    let archive = encrypted(&path, 7);
    let clock = archive.start_capture_for_test();
    assert_eq!(clock.last(), Some(newest));
    turn(&archive, |archive| {
        archive.ensure_chat(CHAT, "Fixture").unwrap()
    });
    assert_eq!(log(&archive).last().unwrap().0, newest + 1);
    assert_eq!(
        LogState {
            last: newest + 1,
            snapshot_from: 1,
            low_water: newest,
        },
        archive.change_log_state().unwrap()
    );
}

#[test]
fn an_archive_without_capture_writes_no_log() {
    let archive = Archive::in_memory().unwrap();
    assert!(!archive.capturing());
    turn(&archive, |archive| {
        archive.ensure_chat(CHAT, "Fixture").unwrap()
    });
    assert!(archive.begin_derived().is_none());
    let tables: i64 = archive
        .connection_for_test()
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE name LIKE 'change_log%'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(tables, 0);
    assert!(super::clock(Path::new("/nonexistent/fixture/archive.db")).is_none());
}

#[test]
fn the_engine_enables_an_archive_by_its_path() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("archive.db");
    let archive = encrypted(&path, 7);
    assert!(!archive.capture_if_enabled(&path));
    let clock = super::enable(&path);
    assert!(archive.capture_if_enabled(&path));
    assert!(archive.capturing());
    assert_eq!(
        clock.last(),
        archive.change_log_state().unwrap().last.into()
    );
    assert!(std::sync::Arc::ptr_eq(
        &clock,
        &super::clock(&path).unwrap()
    ));
    super::disable(&path);
    assert!(super::clock(&path).is_none());
}

/// A copy of an archive, as a restored backup is, goes on under numbers the
/// original cannot have given; the original does not, however often it opens.
#[test]
fn a_copy_of_an_archive_goes_on_far_ahead() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("archive.db");
    let capture = |archive: &Archive, path: &Path| {
        super::enable(path);
        assert!(archive.capture_if_enabled(path));
        super::disable(path);
        archive.change_log_state().unwrap()
    };
    let archive = encrypted(&path, 7);
    capture(&archive, &path);
    turn(&archive, |archive| {
        archive.ensure_chat("fixture", "Fixture").unwrap()
    });
    let left = archive.change_log_state().unwrap();
    drop(archive);
    let archive = encrypted(&path, 7);
    assert_eq!(capture(&archive, &path), left, "the same file goes on");
    drop(archive);

    let copy = directory.path().join("copy.db");
    std::fs::copy(&path, &copy).unwrap();
    let archive = encrypted(&copy, 7);
    let state = capture(&archive, &copy);
    assert!(state.last > left.last + 1_000_000);
    assert_eq!(state.snapshot_from, state.last);
    // Wherever a replica of the original was, or gets to.
    for applied in [0, left.last, left.last + 5_000, state.last - 1] {
        assert!(state.must_snapshot(applied));
    }
    assert!(!state.must_snapshot(state.last));
    // Even one ahead of everything here.
    assert!(state.must_snapshot(state.last + 1));
    turn(&archive, |archive| {
        archive.ensure_chat("fixture-2", "Fixture").unwrap()
    });
    assert_eq!(archive.change_log_state().unwrap().last, state.last + 1);
    drop(archive);
    let archive = encrypted(&copy, 7);
    assert_eq!(capture(&archive, &copy).last, state.last + 1);
}

/// A disk that fills up in the middle of a turn: whatever of the turn is
/// kept is logged, so a replica still ends with the archive's rows.
#[test]
fn a_full_disk_loses_no_change_the_archive_kept() {
    use crate::archive::replicated::assert_same_tables;
    let directory = tempfile::tempdir().unwrap();
    let archive = encrypted(&directory.path().join("archive.db"), 7);
    let replica = encrypted(&directory.path().join("replica.db"), 9);
    archive.start_capture_for_test();
    let file = |archive: &Archive, from: usize, raw: usize| {
        (from..from + 20)
            .filter(|n| {
                let row = message("fixture", &format!("M{n}"), *n as i64, false);
                archive.insert_message(&row, Some(&vec![1; raw])).is_ok()
            })
            .count()
    };
    turn(&archive, |archive| {
        archive.ensure_chat("fixture", "Fixture").unwrap();
        assert_eq!(file(archive, 0, 100), 20);
    });
    let pages = |archive: &Archive, limit: i64| {
        archive
            .connection_for_test()
            .query_row(&format!("PRAGMA max_page_count = {limit}"), [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    let used: i64 = archive
        .connection_for_test()
        .query_row("PRAGMA page_count", [], |row| row.get(0))
        .unwrap();
    pages(&archive, used + 8);
    let mut failed = 0;
    for n in 1..4 {
        // As the worker does: a write or a commit that fails is logged and
        // the next turn comes.
        if archive.begin_batch().is_ok() {
            failed += 20 - file(&archive, n * 20, 6_000);
            failed += usize::from(archive.end_batch().is_err());
        }
        assert!(!archive.in_batch_for_test(), "no transaction is left open");
    }
    assert!(failed > 0, "the disk was full");
    pages(&archive, 1_000_000);
    turn(&archive, |archive| {
        assert_eq!(file(archive, 200, 6_000), 20);
    });
    for (_, changeset) in log(&archive).into_iter().skip(1) {
        apply(
            replica.connection_for_test(),
            &changeset.expect("a changeset"),
        );
    }
    assert_same_tables(archive.connection_for_test(), replica.connection_for_test());
}
