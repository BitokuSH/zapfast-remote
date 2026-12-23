//! Changesets from a server in the wrong hands, changed at random, applied to
//! a replica (see [`fuzz`](crate::remote::fuzz)).

use super::tests::{CLIENT_KEY, Pair};
use super::*;
use crate::remote::fuzz::{mutated, rounds};

/// The changesets a server logged while it filed, changed and deleted rows.
fn logged() -> (Pair, Vec<Vec<u8>>) {
    let mut pair = Pair::new();
    pair.turn(|archive| super::tests::some_messages(archive, 0, 12));
    pair.turn(|archive| {
        archive.set_draft("fixture-chat", "a draft", 5).unwrap();
        archive.create_label("Fixture", "#112233", 5).unwrap();
        archive.set_meta("fixture", "value").unwrap();
    });
    pair.turn(|archive| {
        archive.delete_message(super::tests::CHAT, "M2").unwrap();
        super::tests::some_messages(archive, 12, 3);
    });
    let mut changes = Vec::new();
    let mut after = pair.feed.state().unwrap().snapshot_from;
    loop {
        let read = pair.feed.changes(after, 0, 1 << 20).unwrap();
        if read.pieces.is_empty() {
            break;
        }
        for piece in read.pieces {
            after = piece.seq;
            if !piece.bytes.is_empty() {
                changes.push(piece.bytes);
            }
        }
    }
    (pair, changes)
}

/// A change is applied whole or not at all, never touches what is this
/// computer's own, and the replica stays a sound database either way. Each
/// round has a replica of its own, as the snapshot left it.
#[test]
fn fuzz_changesets() {
    let (pair, corpus) = logged();
    assert!(corpus.len() >= 3);
    let replica = pair.install(None).unwrap();
    let path = replica.path.clone();
    replica.close_for_replace().unwrap();
    let pristine = std::fs::read(&path).unwrap();
    let mut applied = 0_u64;
    rounds("changesets", 40, |rng| {
        discard(&path).unwrap();
        std::fs::write(&path, &pristine).unwrap();
        let mut replica = Replica::open(&path, &CLIENT_KEY).unwrap().unwrap();
        let epoch = replica.epoch().to_owned();
        for _ in 0..20 {
            let bytes = mutated(rng, &corpus);
            let at = replica.applied();
            let reached = match replica.apply(at + 1, &epoch, &bytes) {
                Ok(()) => {
                    applied += 1;
                    at + 1
                }
                Err(_) => at,
            };
            assert_eq!(replica.applied(), reached);
            let connection = &replica.archive.connection;
            assert!(connection.is_autocommit(), "nothing is half done");
            assert!(matches!(
                state_value(connection, "main", APPLIED).unwrap(),
                Some(rusqlite::types::Value::Integer(stored)) if stored as u64 == reached
            ));
        }
        let connection = &replica.archive.connection;
        integrity(connection).unwrap();
        for (table, _) in KEPT_LOCAL {
            let rows: i64 = connection
                .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                    row.get(0)
                })
                .unwrap();
            assert_eq!(rows, 0, "{table}");
        }
        // The window reads whatever rows it was given.
        let locale = crate::i18n::Locale::default();
        let lens = crate::backend::queries::ArchiveLens::load(&replica.archive, locale);
        let _ = crate::backend::queries::startup(&replica.archive, &lens);
        for command in [
            crate::backend::Command::LoadChat {
                chat: super::tests::CHAT.into(),
                before: None,
            },
            crate::backend::Command::LoadCallLog,
            crate::backend::Command::LoadStarred,
        ] {
            let _ = crate::backend::queries::answer(&replica.archive, &lens, command);
        }
    });
    println!("fuzz_changesets: {applied} changes still applied");
}
