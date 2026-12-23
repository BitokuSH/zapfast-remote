//! What a server feeds the replicas of one account's archive (ADR-007,
//! Phase 5 steps 5.3 and 5.4): the changes after a number, and snapshots.
//!
//! Both read the archive on a connection of their own, never the worker's,
//! so the worker keeps writing while a client catches up: in WAL mode a
//! reader is not blocked by a writer, even one whose turn holds the write
//! transaction while it waits for the network. A read transaction does hold
//! back the checkpoint for as long as it lasts, so each one here is kept
//! short: [`Feed::changes`] reads one reply's worth, and [`snapshot`] holds
//! its transaction only while `sqlcipher_export` copies the archive.
//!
//! A snapshot is a copy of the archive's replicated tables, encrypted with a
//! transport key made for it and handed to the client inside the
//! authenticated connection, never written down. The copy is made with
//! `sqlcipher_export` inside one read transaction that also reads the
//! change number and the schema epoch it reflects. The export copies every
//! table, so the local tables are then emptied and the change log dropped
//! in that first copy, and a `VACUUM INTO` writes the final file without
//! their pages, so no path of the server's and no old changeset reaches a
//! client. Nothing here logs a row: only counts, sizes and timings.

use std::path::Path;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use rusqlite::{Connection, OptionalExtension, params};
use zeroize::Zeroizing;

use super::encryption::{key_literal, keyed, private_file};
use super::replicated::{LOCAL, LogState, fail, remove_if_present, schema_epoch};

/// The tables of the change log, which no snapshot carries.
const LOG_TABLES: [&str; 2] = ["change_log", "change_log_state"];

/// How long a reader waits for a lock the writer holds briefly (a
/// checkpoint) before it gives up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// The archive key of an account whose archive exists, from the keyring
/// or, on a server, the key file. Never makes a key: a snapshot is only
/// ever read from an archive the worker already opened.
pub fn existing_key(archive: &Path) -> Result<Zeroizing<[u8; 32]>> {
    ensure!(archive.try_exists()?, "the account has no archive yet");
    let identity = super::encryption::archive_key_identity(archive)?;
    let entry = super::encryption::platform_store()?
        .build("rocks.zapfast.ZapFast", &identity, None)
        .map_err(|error| anyhow::anyhow!("{error}"))?;
    let secret = Zeroizing::new(
        entry
            .get_secret()
            .map_err(|error| anyhow::anyhow!("{error}"))
            .context("the archive key could not be read")?,
    );
    ensure!(secret.len() == 32, "the archive key is invalid");
    let mut key = Zeroizing::new([0; 32]);
    key.copy_from_slice(&secret);
    Ok(key)
}

/// Whether `key` opens the encrypted archive at `archive`. Changes nothing.
pub fn opens(archive: &Path, key: &[u8; 32]) -> bool {
    super::encryption::read_only(archive, key).is_ok()
}

/// One piece of a change: all of it, or the part of a large one that fits
/// a reply.
#[derive(Clone, PartialEq, Eq)]
pub struct Piece {
    pub seq: u64,
    pub epoch: String,
    /// The changeset's whole length; `None` for a marker, which carries no
    /// changeset and asks every replica behind it for a snapshot.
    pub total: Option<u64>,
    /// Where `bytes` starts in the changeset.
    pub offset: u64,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for Piece {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Piece")
            .field("seq", &self.seq)
            .field("total", &self.total)
            .field("offset", &self.offset)
            .field("len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// What [`Feed::changes`] read.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    /// In order, from the change after the one asked about.
    pub pieces: Vec<Piece>,
    /// The newest change in the log.
    pub last: u64,
    /// The replica cannot catch up from the log and takes a snapshot.
    pub must_snapshot: bool,
}

/// A reader of one account's change log.
pub struct Feed {
    connection: Connection,
}

impl std::fmt::Debug for Feed {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.debug_struct("Feed").finish_non_exhaustive()
    }
}

/// The log's newest change, which `AUTOINCREMENT` keeps once retention
/// dropped its row.
fn last_seq(connection: &Connection) -> rusqlite::Result<u64> {
    let seq: Option<i64> = connection
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'change_log'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(seq.unwrap_or(0).max(0) as u64)
}

fn state_number(connection: &Connection, key: &str) -> rusqlite::Result<u64> {
    let value: Option<i64> = connection
        .query_row(
            "SELECT value FROM change_log_state WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(value.unwrap_or(0).max(0) as u64)
}

fn log_state(connection: &Connection) -> rusqlite::Result<LogState> {
    Ok(LogState {
        last: last_seq(connection)?,
        snapshot_from: state_number(connection, "snapshot_from")?,
        low_water: state_number(connection, "low_water")?.max(1),
    })
}

fn has_table(connection: &Connection, schema: &str, table: &str) -> rusqlite::Result<bool> {
    connection.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?1)"
        ),
        [table],
        |row| row.get(0),
    )
}

impl Feed {
    /// Reads the change log of the archive at `archive`, which its worker
    /// has open, with its own key.
    pub fn open(archive: &Path) -> Result<Self> {
        Self::open_with_key(archive, &*existing_key(archive)?)
    }

    /// Reads the change log of the archive at `archive` under `key`.
    pub fn open_with_key(archive: &Path, key: &[u8; 32]) -> Result<Self> {
        ensure!(archive.try_exists()?, "the account has no archive yet");
        let connection = keyed(archive, key)?;
        connection.busy_timeout(BUSY_TIMEOUT)?;
        ensure!(
            has_table(&connection, "main", "change_log")?,
            "the archive has no change log"
        );
        Ok(Self { connection })
    }

    /// The log as a client would read it.
    pub fn state(&self) -> Result<LogState> {
        Ok(log_state(&self.connection)?)
    }

    /// The changes after `after`, starting `offset` bytes into the first
    /// (a large change the client has partly), at most `budget` changeset
    /// bytes. A change larger than what is left of the budget is cut, and
    /// the reply ends with its first part; a marker ends the reply too.
    pub fn changes(&mut self, after: u64, offset: u64, budget: usize) -> Result<Changes> {
        let transaction = self.connection.transaction()?;
        let state = log_state(&transaction)?;
        let mut changes = Changes {
            pieces: Vec::new(),
            last: state.last,
            must_snapshot: state.must_snapshot(after),
        };
        if changes.must_snapshot || after >= state.last {
            return Ok(changes);
        }
        let mut statement = transaction.prepare_cached(
            "SELECT epoch, length(changeset), substr(changeset, ?2 + 1, ?3)
             FROM change_log WHERE seq = ?1",
        )?;
        let mut left = budget.max(1) as u64;
        let mut seq = after + 1;
        let mut start = offset;
        while seq <= state.last && left > 0 {
            let row: Option<(String, Option<i64>, Option<Vec<u8>>)> = statement
                .query_row(params![seq as i64, start as i64, left as i64], |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })
                .optional()?;
            let Some((epoch, length, bytes)) = row else {
                // Numbers are never skipped, so a missing one was dropped.
                changes.must_snapshot = true;
                break;
            };
            let Some(length) = length.map(|length| length.max(0) as u64) else {
                changes.pieces.push(Piece {
                    seq,
                    epoch,
                    total: None,
                    offset: 0,
                    bytes: Vec::new(),
                });
                break;
            };
            let bytes = bytes.unwrap_or_default();
            ensure!(start <= length, "the asked offset is past the change");
            let whole = start + bytes.len() as u64 == length;
            left = left.saturating_sub(bytes.len() as u64);
            changes.pieces.push(Piece {
                seq,
                epoch,
                total: Some(length),
                offset: start,
                bytes,
            });
            if !whole {
                break;
            }
            seq += 1;
            start = 0;
        }
        drop(statement);
        transaction.commit()?;
        Ok(changes)
    }
}

/// What [`snapshot`] wrote.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Snapshot {
    /// The change the copy reflects.
    pub seq: u64,
    /// The copy's schema epoch.
    pub epoch: String,
    /// The file's length.
    pub size: u64,
    /// How long the archive's read transaction lasted.
    pub held: Duration,
    /// How long the whole snapshot took.
    pub took: Duration,
}

/// Writes a snapshot of the archive at `archive` (under `key`) to
/// `staging`, encrypted with `transport`. The file at `staging` and its
/// working copy beside it are replaced; on failure neither is left.
pub fn snapshot(
    archive: &Path,
    key: &[u8; 32],
    staging: &Path,
    transport: &[u8; 32],
) -> Result<Snapshot> {
    let export = staging.with_extension("export");
    let made = snapshot_through(archive, key, staging, &export, transport);
    let _ = remove_if_present(&export);
    if made.is_err() {
        let _ = remove_if_present(staging);
    }
    made
}

fn snapshot_through(
    archive: &Path,
    key: &[u8; 32],
    staging: &Path,
    export: &Path,
    transport: &[u8; 32],
) -> Result<Snapshot> {
    let started = Instant::now();
    remove_if_present(export)?;
    remove_if_present(staging)?;
    private_file(export)?;
    let source = keyed(archive, key)?;
    source.busy_timeout(BUSY_TIMEOUT)?;
    ensure!(
        has_table(&source, "main", "change_log")?,
        "the archive has no change log"
    );
    source.execute(
        "ATTACH DATABASE ?1 AS snapshot KEY ?2",
        params![
            export.to_str().context("the snapshot path is not UTF-8")?,
            &*key_literal(transport)
        ],
    )?;
    // The copy and the number it reflects come from one read transaction.
    source.execute_batch("BEGIN")?;
    let read_started = Instant::now();
    let copied = (|| -> Result<(u64, String)> {
        let seq = last_seq(&source)?;
        let epoch = schema_epoch(&source)?;
        source.query_row("SELECT sqlcipher_export('snapshot')", [], |_| Ok(()))?;
        // sqlcipher_export does not copy SQLite's application/user version.
        for pragma in ["user_version", "application_id"] {
            let value: i64 = source.pragma_query_value(None, pragma, |row| row.get(0))?;
            source.pragma_update(Some("snapshot"), pragma, value)?;
        }
        fail::check("snapshot export")?;
        Ok((seq, epoch))
    })();
    let (seq, epoch) = match copied {
        Ok(copied) => {
            source.execute_batch("COMMIT")?;
            copied
        }
        Err(error) => {
            let _ = source.execute_batch("ROLLBACK");
            return Err(error);
        }
    };
    let held = read_started.elapsed();
    source.execute_batch("DETACH DATABASE snapshot")?;
    drop(source);

    // The local tables keep their (empty) schema, which the client's own
    // files fill; the log goes whole.
    let copy = keyed(export, transport)?;
    for table in LOCAL {
        if !has_table(&copy, "main", table)? {
            continue;
        }
        if LOG_TABLES.contains(table) {
            copy.execute_batch(&format!("DROP TABLE {table}"))?;
        } else {
            copy.execute_batch(&format!("DELETE FROM {table}"))?;
        }
    }
    fail::check("snapshot strip")?;
    private_file(staging)?;
    copy.execute(
        "VACUUM INTO ?1",
        [staging.to_str().context("the snapshot path is not UTF-8")?],
    )?;
    drop(copy);
    fail::check("snapshot vacuum")?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(staging)?
        .sync_all()?;
    let size = std::fs::metadata(staging)?.len();
    let snapshot = Snapshot {
        seq,
        epoch,
        size,
        held,
        took: started.elapsed(),
    };
    log::info!(
        "archive snapshot: {} KiB at change {seq}; read for {} ms, {} ms in all",
        size / 1024,
        held.as_millis(),
        snapshot.took.as_millis()
    );
    Ok(snapshot)
}

#[cfg(test)]
#[path = "feed_tests.rs"]
mod tests;
