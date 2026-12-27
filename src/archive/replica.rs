//! A remote account's replica (ADR-007, Phase 5 steps 5.3 and 5.4): the
//! server's archive, copied to this computer and kept up to date with the
//! changes the server logs, in a SQLCipher file under a key of this
//! computer's own.
//!
//! A replica is only ever made from a snapshot ([`Replica::install`]), so
//! its schema is the server's, and it is opened without `Archive::prepare`:
//! the migrations and data fixups would make it differ from the server.
//! Besides the server's tables it has `replica_state`, which records the
//! change it reflects and the schema epoch, and the local tables (its own
//! files, empty in a snapshot), which no change touches.
//!
//! [`Replica::apply`] takes the server's changes one at a time and in order,
//! each in one transaction with the number it reaches. A row the replica's
//! own triggers already deleted is skipped; any other conflict, a change out
//! of order or one captured under another schema changes nothing and is an
//! error, after which the caller takes a snapshot.
//!
//! [`Replica::install`] turns a downloaded snapshot into the replica: it is
//! opened with its transport key and checked, exported under this
//! computer's key into a file beside the replica, which is checked again,
//! and only then renamed over the replica, as the plaintext migration does
//! (`encryption::open`). Until the rename the old replica is untouched and
//! readable; an interruption leaves at most staging files, which the next
//! [`clean_staging`] removes. A snapshot is another machine's database, so
//! it is only taken if it holds the archive's own tables and triggers and
//! nothing else (`archive/replica_schema.rs`), and the local
//! tables are emptied of whatever it says of this computer's files. Nothing
//! here logs a row: counts and sizes
//! only.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use anyhow::{Context, Result, ensure};
use rusqlite::session::{ChangesetIter, ConflictAction, ConflictType};
use rusqlite::{Connection, OptionalExtension, params};

use super::encryption::{key_literal, keyed, private_file};
use super::replica_schema;
use super::replicated::{REPLICATED, fail, remove_if_present, schema_epoch};

/// The replica's own record of what it reflects; not a server table.
pub const STATE_TABLE: &str = "replica_state";

const STATE_SCHEMA: &str = "CREATE TABLE IF NOT EXISTS replica_state (
    key TEXT PRIMARY KEY,
    value NOT NULL
)";

const APPLIED: &str = "applied";
const EPOCH: &str = "epoch";

/// The local tables a new snapshot takes over from the replica it
/// replaces, and the row each file belongs to.
const KEPT_LOCAL: &[(&str, &str)] = &[
    (
        "media_files",
        "EXISTS (SELECT 1 FROM installing.messages m WHERE m.chat = f.chat AND m.id = f.id)",
    ),
    (
        "status_files",
        "EXISTS (SELECT 1 FROM installing.statuses s WHERE s.id = f.id)",
    ),
    (
        "sticker_files",
        "EXISTS (SELECT 1 FROM installing.stickers s WHERE s.hash = f.hash)",
    ),
    ("local_meta", "1"),
];

/// Why a change was not applied. The replica is as it was.
#[derive(Debug)]
pub enum ApplyError {
    /// The change is not the one after the replica's.
    Order { applied: u64, seq: u64 },
    /// The change was captured under another schema.
    Epoch,
    /// The replica's rows differ from the server's.
    Conflict,
    /// The database failed.
    Database(rusqlite::Error),
}

impl std::fmt::Display for ApplyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Order { applied, seq } => {
                write!(formatter, "change {seq} does not follow {applied}")
            }
            Self::Epoch => formatter.write_str("the change has another schema"),
            Self::Conflict => formatter.write_str("the replica differs from the server"),
            Self::Database(error) => write!(formatter, "{error}"),
        }
    }
}

impl std::error::Error for ApplyError {}

impl From<rusqlite::Error> for ApplyError {
    fn from(error: rusqlite::Error) -> Self {
        Self::Database(error)
    }
}

/// What a snapshot must be to become the replica.
#[derive(Clone, Copy, Debug)]
pub struct Expected<'a> {
    pub seq: u64,
    pub epoch: &'a str,
}

/// A replica, open. Its rows are read as an [`Archive`](super::Archive)'s
/// ([`Replica::archive`]), on the replica's own connection, so a reader
/// never holds the file while an install replaces it.
pub struct Replica {
    archive: super::Archive,
    path: PathBuf,
    applied: u64,
    epoch: String,
}

impl std::fmt::Debug for Replica {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Replica")
            .field("applied", &self.applied)
            .finish_non_exhaustive()
    }
}

/// The files beside a replica that an install or a download leaves while it
/// runs: the downloaded snapshot and the replica being installed.
pub fn staging_files(path: &Path) -> [PathBuf; 2] {
    [
        path.with_extension("db.download"),
        path.with_extension("db.installing"),
    ]
}

/// Removes what an install or a download cut short left beside `path`.
pub fn clean_staging(path: &Path) -> std::io::Result<()> {
    for file in staging_files(path) {
        remove_if_present(&file)?;
    }
    Ok(())
}

/// Removes the replica at `path` and its SQLite side files, as when its key
/// is gone or it cannot be read; the next snapshot makes it again.
pub fn discard(path: &Path) -> std::io::Result<()> {
    clean_staging(path)?;
    for suffix in ["-wal", "-shm", "-journal"] {
        let mut side = path.as_os_str().to_owned();
        side.push(suffix);
        remove_if_present(Path::new(&side))?;
    }
    remove_if_present(path)
}

fn state_value(
    connection: &Connection,
    schema: &str,
    key: &str,
) -> Result<Option<rusqlite::types::Value>> {
    Ok(connection
        .query_row(
            &format!("SELECT value FROM {schema}.{STATE_TABLE} WHERE key = ?1"),
            [key],
            |row| row.get(0),
        )
        .optional()?)
}

fn integrity(connection: &Connection) -> Result<()> {
    let result: String = connection.query_row("PRAGMA integrity_check", [], |row| row.get(0))?;
    ensure!(result == "ok", "the replica failed its integrity check");
    Ok(())
}

fn has_table(connection: &Connection, schema: &str, table: &str) -> Result<bool> {
    Ok(connection.query_row(
        &format!(
            "SELECT EXISTS(SELECT 1 FROM {schema}.sqlite_master WHERE type = 'table' AND name = ?1)"
        ),
        [table],
        |row| row.get(0),
    )?)
}

fn sync_file(path: &Path) -> std::io::Result<()> {
    // FlushFileBuffers on Windows requires a writable handle.
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)?
        .sync_all()
}

/// Makes a replica at `path` under `key` without a server, from what `fill`
/// files in a new archive, as reflecting change `applied` and with the
/// server's privacy state confirmed: the demo's offline pages and tests,
/// which have no snapshot to install. Its schema is this build's.
#[cfg(any(test, feature = "demo"))]
pub fn seed(
    path: &Path,
    key: &[u8; 32],
    applied: u64,
    fill: impl FnOnce(&super::Archive) -> Result<()>,
) -> Result<()> {
    let archive = super::Archive::open_with_key(path, key)?;
    archive.begin_batch()?;
    fill(&archive)?;
    archive.set_meta("chat_privacy_ready_v1", "complete")?;
    archive.end_batch()?;
    let connection = &archive.connection;
    connection.execute_batch(STATE_SCHEMA)?;
    let epoch = schema_epoch(connection)?;
    connection.execute(
        &format!("INSERT OR REPLACE INTO {STATE_TABLE} (key, value) VALUES (?1, ?2), (?3, ?4)"),
        params![APPLIED, applied as i64, EPOCH, epoch],
    )?;
    connection.execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")?;
    Ok(())
}

/// Fails unless each row of `changeset` is of a table that replicates. Read
/// before SQLite applies it: rusqlite panics on a table name that is no
/// text where it asks the filter, and the release build stops on a panic.
fn replicated_only(changeset: &[u8]) -> Result<(), ApplyError> {
    use rusqlite::fallible_streaming_iterator::FallibleStreamingIterator;
    let mut input: &[u8] = changeset;
    let input: &mut dyn std::io::Read = &mut input;
    let mut rows = ChangesetIter::start_strm(&input)?;
    while let Some(row) = rows.next()? {
        if !REPLICATED.contains(&row.op()?.table_name()) {
            return Err(ApplyError::Conflict);
        }
    }
    Ok(())
}

/// Does `change` to a file, again for up to a second where another program
/// holds it: Windows refuses to replace an open file, and a virus scanner
/// opens new ones for a moment. A failed install downloads a whole snapshot
/// again.
fn patiently(mut change: impl FnMut() -> std::io::Result<()>) -> std::io::Result<()> {
    let mut left = if cfg!(windows) { 50 } else { 0 };
    loop {
        match change() {
            Err(_) if left > 0 => {
                left -= 1;
                std::thread::sleep(std::time::Duration::from_millis(20));
            }
            done => return done,
        }
    }
}

impl Replica {
    /// Opens the replica at `path` with `key`; `None` when there is none.
    /// One that cannot be read with `key`, or whose record does not match
    /// its schema, is an error: the caller discards it and takes a
    /// snapshot.
    pub fn open(path: &Path, key: &[u8; 32]) -> Result<Option<Self>> {
        if !path.try_exists()? {
            return Ok(None);
        }
        let connection = keyed(path, key)?;
        connection.execute_batch("PRAGMA journal_mode = WAL; PRAGMA synchronous = NORMAL;")?;
        replica_schema::distrust(&connection)?;
        replica_schema::check(&connection, &[STATE_TABLE])?;
        ensure!(
            has_table(&connection, "main", STATE_TABLE)?,
            "the file is not a replica"
        );
        let applied = match state_value(&connection, "main", APPLIED)? {
            Some(rusqlite::types::Value::Integer(applied)) if applied >= 0 => applied as u64,
            _ => anyhow::bail!("the replica does not say what it reflects"),
        };
        let epoch = match state_value(&connection, "main", EPOCH)? {
            Some(rusqlite::types::Value::Text(epoch)) => epoch,
            _ => anyhow::bail!("the replica does not say its schema"),
        };
        ensure!(
            schema_epoch(&connection)? == epoch,
            "the replica's schema is not the one it records"
        );
        // Searches fold text with the archive's own SQL function, which
        // each connection registers; it writes nothing.
        super::register_search_key(&connection)?;
        Ok(Some(Self {
            // Opened as it is: no migration or fixup, as the module says.
            archive: super::Archive {
                #[cfg(feature = "server")]
                capture: std::cell::RefCell::new(None),
                connection,
            },
            path: path.to_owned(),
            applied,
            epoch,
        }))
    }

    /// The newest change the replica reflects.
    pub fn applied(&self) -> u64 {
        self.applied
    }

    /// The schema epoch its changes must have.
    pub fn epoch(&self) -> &str {
        &self.epoch
    }

    /// The replica's rows, to read. Nothing may write through it: every
    /// change comes from the server through [`Replica::apply`].
    pub fn archive(&self) -> &super::Archive {
        &self.archive
    }

    /// Applies change `seq`, captured under `epoch`, in one transaction
    /// that also records it. On any error nothing changed.
    pub fn apply(&mut self, seq: u64, epoch: &str, changeset: &[u8]) -> Result<(), ApplyError> {
        if seq != self.applied + 1 {
            return Err(ApplyError::Order {
                applied: self.applied,
                seq,
            });
        }
        if epoch != self.epoch {
            return Err(ApplyError::Epoch);
        }
        replicated_only(changeset)?;
        let diverged = Arc::new(AtomicBool::new(false));
        let transaction = self.archive.connection.transaction()?;
        let flag = diverged.clone();
        let mut input: &[u8] = changeset;
        let applied = transaction.apply_strm(
            &mut input,
            // Only the server's tables; the replica's own are never touched.
            Some(|table: &str| REPLICATED.contains(&table)),
            move |conflict, item| {
                let deleting = item
                    .op()
                    .is_ok_and(|op| op.code() == rusqlite::hooks::Action::SQLITE_DELETE);
                match conflict {
                    // A row the replica's own triggers already deleted,
                    // as the server's did.
                    ConflictType::SQLITE_CHANGESET_NOTFOUND if deleting => {
                        ConflictAction::SQLITE_CHANGESET_OMIT
                    }
                    _ => {
                        flag.store(true, Ordering::SeqCst);
                        ConflictAction::SQLITE_CHANGESET_ABORT
                    }
                }
            },
        );
        if diverged.load(Ordering::SeqCst) {
            return Err(ApplyError::Conflict);
        }
        applied?;
        transaction.execute(
            &format!("UPDATE {STATE_TABLE} SET value = ?1 WHERE key = ?2"),
            params![seq as i64, APPLIED],
        )?;
        if fail::check("apply commit").is_err() {
            // Dropped without a commit, as a process killed here leaves it.
            return Err(ApplyError::Conflict);
        }
        transaction.commit()?;
        self.applied = seq;
        Ok(())
    }

    /// Turns the snapshot downloaded to `download` (under `transport`) into
    /// the replica at `path` (under `key`), replacing `previous`, the
    /// replica there now if it could be opened. The local tables' rows
    /// whose message, status or sticker the snapshot has are carried over.
    ///
    /// On failure the replica at `path` is as it was (open again with
    /// [`Replica::open`]: `previous` is closed either way) and the staging
    /// files are gone; the download too, since it is no good.
    pub fn install(
        path: &Path,
        download: &Path,
        transport: &[u8; 32],
        key: &[u8; 32],
        expected: Expected<'_>,
        previous: Option<Replica>,
    ) -> Result<Replica> {
        let installing = staging_files(path)[1].clone();
        let installed = Self::install_through(
            path,
            download,
            &installing,
            transport,
            key,
            expected,
            previous,
        );
        if installed.is_err() {
            let _ = remove_if_present(&installing);
        }
        let _ = remove_if_present(download);
        installed
    }

    fn install_through(
        path: &Path,
        download: &Path,
        installing: &Path,
        transport: &[u8; 32],
        key: &[u8; 32],
        expected: Expected<'_>,
        previous: Option<Replica>,
    ) -> Result<Replica> {
        ensure!(
            i64::try_from(expected.seq).is_ok(),
            "the snapshot's change has no such number"
        );
        let incoming = keyed(download, transport).context("the snapshot cannot be read")?;
        replica_schema::distrust(&incoming)?;
        replica_schema::check(&incoming, &[])?;
        integrity(&incoming)?;
        ensure!(
            schema_epoch(&incoming)? == expected.epoch,
            "the snapshot's schema is not the one announced"
        );
        ensure!(
            !has_table(&incoming, "main", "change_log")?,
            "the snapshot carries the server's change log"
        );
        // This computer's files are this computer's word alone.
        for (table, _) in KEPT_LOCAL {
            if has_table(&incoming, "main", table)? {
                incoming.execute(&format!("DELETE FROM {table}"), [])?;
            }
        }
        fail::check("install checked")?;

        remove_if_present(installing)?;
        private_file(installing)?;
        incoming.execute(
            "ATTACH DATABASE ?1 AS installing KEY ?2",
            params![
                installing
                    .to_str()
                    .context("the replica path is not UTF-8")?,
                &*key_literal(key)
            ],
        )?;
        incoming.query_row("SELECT sqlcipher_export('installing')", [], |_| Ok(()))?;
        for pragma in ["user_version", "application_id"] {
            let value: i64 = incoming.pragma_query_value(None, pragma, |row| row.get(0))?;
            incoming.pragma_update(Some("installing"), pragma, value)?;
        }
        incoming.execute_batch(
            &STATE_SCHEMA.replace(STATE_TABLE, &format!("installing.{STATE_TABLE}")),
        )?;
        incoming.execute(
            &format!("INSERT INTO installing.{STATE_TABLE} (key, value) VALUES (?1, ?2), (?3, ?4)"),
            params![APPLIED, expected.seq as i64, EPOCH, expected.epoch],
        )?;
        fail::check("install exported")?;
        if let Some(previous) = &previous {
            let carried = Self::carry_local(&incoming, &previous.path, key);
            if let Err(error) = carried {
                log::warn!("replica: this computer's files were not carried over: {error}");
            }
        }
        incoming.execute_batch("DETACH DATABASE installing")?;
        drop(incoming);

        let verified = keyed(installing, key)?;
        integrity(&verified)?;
        ensure!(
            schema_epoch(&verified)? == expected.epoch,
            "the installed replica's schema is not the snapshot's"
        );
        ensure!(
            matches!(
                state_value(&verified, "main", APPLIED)?,
                Some(rusqlite::types::Value::Integer(seq)) if seq as u64 == expected.seq
            ),
            "the installed replica does not record its change"
        );
        drop(verified);
        sync_file(installing)?;
        fail::check("install verified")?;

        // The old replica leaves no write-ahead log that the new file would
        // be read with.
        if let Some(previous) = previous {
            previous.close_for_replace()?;
        }
        for suffix in ["-wal", "-shm"] {
            let mut side = path.as_os_str().to_owned();
            side.push(suffix);
            patiently(|| remove_if_present(Path::new(&side)))?;
        }
        patiently(|| std::fs::rename(installing, path))
            .context("the replica could not be replaced")?;
        #[cfg(unix)]
        if let Some(parent) = path.parent() {
            std::fs::File::open(parent)?.sync_all()?;
        }
        Replica::open(path, key)?.context("the installed replica is gone")
    }

    /// Copies this computer's file records from the replica at `old` into
    /// the one being installed, for the rows the snapshot still has.
    fn carry_local(incoming: &Connection, old: &Path, key: &[u8; 32]) -> Result<()> {
        incoming.execute(
            "ATTACH DATABASE ?1 AS old KEY ?2",
            params![
                old.to_str().context("the replica path is not UTF-8")?,
                &*key_literal(key)
            ],
        )?;
        let carried = (|| -> Result<usize> {
            let mut rows = 0;
            for (table, belongs) in KEPT_LOCAL {
                if !has_table(incoming, "old", table)? || !has_table(incoming, "installing", table)?
                {
                    continue;
                }
                rows += incoming.execute(
                    &format!(
                        "INSERT OR IGNORE INTO installing.{table} SELECT * FROM old.{table} f WHERE {belongs}"
                    ),
                    [],
                )?;
            }
            Ok(rows)
        })();
        incoming.execute_batch("DETACH DATABASE old")?;
        let rows = carried?;
        log::debug!("replica: {rows} file records carried over");
        Ok(())
    }

    /// Closes the replica so its file can be replaced: everything in its
    /// write-ahead log is written into it and the log is removed.
    fn close_for_replace(self) -> Result<()> {
        let connection = self.archive.connection;
        connection.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))?;
        let mode: String =
            connection.query_row("PRAGMA journal_mode = DELETE", [], |row| row.get(0))?;
        ensure!(mode == "delete", "the replica is in use elsewhere");
        connection
            .close()
            .map_err(|(_, error)| error)
            .context("the replica could not be closed")
    }

    /// The replica's connection, for comparing it with the server's
    /// archive in tests.
    #[cfg(all(test, feature = "server"))]
    pub(crate) fn connection_for_test(&self) -> &Connection {
        &self.archive.connection
    }
}

#[cfg(all(test, feature = "server"))]
#[path = "replica_tests.rs"]
mod tests;

#[cfg(all(test, feature = "server"))]
#[path = "replica_fuzz.rs"]
mod fuzz;
