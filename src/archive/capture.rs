//! Change capture for remote mode's replicas (ADR-007, Phase 5 step 5.2).
//!
//! On a `zapfast-server`, each account's worker writes its `archive.db` in
//! turns: every turn of its loop, and its startup work, runs in one outer
//! batch ([`Archive::begin_batch`]). A SQLite session (the session extension,
//! rusqlite's `session` feature) records what the turn changed in the
//! [`REPLICATED`] tables. Just before the outermost batch commits, its
//! changeset goes into `change_log` in the same file and the same
//! transaction, so a change is either in both the archive and the log or in
//! neither; then the session starts over. A turn that changed nothing writes
//! nothing.
//!
//! Some changes are not shipped as changesets: a schema the log has not seen
//! (its epoch, a hash of the replicated part of `sqlite_master`), data written
//! while the archive opened, the derived-content backfills, and
//! [`Archive::clear`]. Each writes a marker row instead, a `change_log` row
//! with no changeset, and a client behind it takes a snapshot (step 5.3).
//!
//! The log keeps [`RETENTION_SECONDS`] of changes, and at most
//! [`RETENTION_BYTES`] of them (open question Q2's default). Older entries
//! are dropped, and `low_water` records the oldest one still kept, so a
//! client that would need a dropped entry knows to take a snapshot instead.
//!
//! A server restored from a backup gives numbers a second time, to other
//! changes than its desktops already have under them. The log remembers when
//! its file was made, which a copy does not keep: an archive that is a copy
//! goes on [`COPY_GAP`] numbers further, with a marker, so each replica
//! takes a snapshot whatever number it had reached.
//!
//! Only the server's engine turns capture on ([`enable`]), so a desktop
//! built with every feature still writes its archive as upstream does.
//! Nothing here logs a row's content: only counts and sizes.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

pub use super::replicated::{LOCAL, LogState, REPLICATED, schema_epoch};
use super::{Archive, Result};
use rusqlite::session::Session;
use rusqlite::{Connection, OptionalExtension, params};

/// How long the log keeps a change: 30 days (Q2's default).
pub const RETENTION_SECONDS: i64 = 30 * 24 * 60 * 60;

/// The most changeset bytes the log keeps per account: 1 GiB (Q2's
/// default). The newest entry stays even when it alone is larger.
pub const RETENTION_BYTES: u64 = 1 << 30;

/// How many numbers a restored copy leaves out: more than the archive it
/// was copied from can have given since.
const COPY_GAP: i64 = 1_000_000_000;

const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS change_log (
    seq INTEGER PRIMARY KEY AUTOINCREMENT,
    epoch TEXT NOT NULL,
    at INTEGER NOT NULL,
    changeset BLOB
);
CREATE TABLE IF NOT EXISTS change_log_state (
    key TEXT PRIMARY KEY,
    value NOT NULL
);
";

/// `change_log_state` keys.
const EPOCH: &str = "epoch";
const SNAPSHOT_FROM: &str = "snapshot_from";
const LOW_WATER: &str = "low_water";
const DERIVED_PENDING: &str = "derived_pending";
const FILE: &str = "file";

/// What tells the archive's file from a copy of it: when it was made, or
/// where that is not known, its number on the disk.
fn file_mark(archive: &Path) -> Option<String> {
    let file = std::fs::metadata(archive).ok()?;
    let made = file.created().ok().and_then(|made| {
        let made = made.duration_since(std::time::UNIX_EPOCH).ok()?;
        Some(format!("made {}", made.as_nanos()))
    });
    #[cfg(unix)]
    let made = made.or_else(|| {
        use std::os::unix::fs::MetadataExt;
        Some(format!("number {}", file.ino()))
    });
    made
}

/// The number of the newest change an account's archive committed, shared
/// by its worker, which advances it, and the hub, which tags broadcasts
/// with it.
#[derive(Default)]
pub struct ChangeClock {
    seq: AtomicU64,
    /// Told each time the clock moves on: the hub, which announces the
    /// change to its clients.
    listener: Mutex<Option<Arc<dyn Fn() + Send + Sync>>>,
}

impl std::fmt::Debug for ChangeClock {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ChangeClock")
            .field("last", &self.last())
            .finish_non_exhaustive()
    }
}

impl ChangeClock {
    /// The newest committed change, or `None` before the first.
    pub fn last(&self) -> Option<u64> {
        Some(self.seq.load(Ordering::Acquire)).filter(|seq| *seq > 0)
    }

    /// Calls `listener` each time a newer change commits, from the thread
    /// that committed it; it must not wait.
    pub fn listen(&self, listener: impl Fn() + Send + Sync + 'static) {
        *self.listener.lock().unwrap_or_else(PoisonError::into_inner) = Some(Arc::new(listener));
    }

    pub(crate) fn set(&self, seq: u64) {
        let before = self.seq.fetch_max(seq, Ordering::AcqRel);
        if seq > before {
            let listener = self
                .listener
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .clone();
            if let Some(listener) = listener {
                listener();
            }
        }
    }
}

/// The archives whose worker captures changes, by `archive.db` path.
static ENABLED: Mutex<Option<HashMap<PathBuf, Arc<ChangeClock>>>> = Mutex::new(None);

fn enabled<T>(work: impl FnOnce(&mut HashMap<PathBuf, Arc<ChangeClock>>) -> T) -> T {
    let mut guard = ENABLED.lock().unwrap_or_else(PoisonError::into_inner);
    work(guard.get_or_insert_with(HashMap::new))
}

/// Asks the worker that opens `archive` to capture its changes. Called by
/// the server's engine before it starts the worker.
pub fn enable(archive: &Path) -> Arc<ChangeClock> {
    enabled(|clocks| clocks.entry(archive.to_path_buf()).or_default().clone())
}

/// The clock of an archive whose changes are captured.
pub fn clock(archive: &Path) -> Option<Arc<ChangeClock>> {
    enabled(|clocks| clocks.get(archive).cloned())
}

/// Forgets an archive that is gone.
pub fn disable(archive: &Path) {
    enabled(|clocks| clocks.remove(archive));
}

/// The session of an archive whose changes are captured.
pub(super) struct Capture {
    session: Session<'static>,
    clock: Arc<ChangeClock>,
    epoch: String,
    /// How many [`Archive::begin_batch`] are open.
    depth: u32,
    /// Changeset bytes the log holds.
    bytes: u64,
    /// The outermost commit writes a marker instead of a changeset.
    snapshot: bool,
}

// SAFETY: the session belongs to the archive's own connection, which moves
// with it between threads (`Connection` is `Send`, and the bundled SQLite is
// built thread-safe). `Archive` is not `Sync`, so only one thread uses the
// session at a time, and the field is declared before the connection, so
// the session is deleted before the connection closes.
unsafe impl Send for Capture {}

/// A session on every replicated table of `connection`.
///
/// The returned session must be dropped before `connection` closes: the
/// archive keeps it in a field declared before its connection.
fn session(connection: &Connection) -> Result<Session<'static>> {
    let mut session = Session::new(connection)?;
    session.table_filter(Some(|table: &str| REPLICATED.contains(&table)));
    session.attach::<&str>(None)?;
    // SAFETY: a session holds the connection's handle, not a reference into
    // `Connection`, which only ties its lifetime; see `Capture`.
    Ok(unsafe { std::mem::transmute::<Session<'_>, Session<'static>>(session) })
}

fn state(connection: &Connection, key: &str) -> Result<Option<rusqlite::types::Value>> {
    connection
        .query_row(
            "SELECT value FROM change_log_state WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()
}

fn state_number(connection: &Connection, key: &str) -> Result<u64> {
    Ok(match state(connection, key)? {
        Some(rusqlite::types::Value::Integer(value)) => value.max(0) as u64,
        _ => 0,
    })
}

fn set_state(connection: &Connection, key: &str, value: impl rusqlite::ToSql) -> Result<()> {
    connection.execute(
        "INSERT INTO change_log_state (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![key, value],
    )?;
    Ok(())
}

/// The newest `seq` ever given, which `AUTOINCREMENT` keeps even once
/// retention dropped the row.
fn last_seq(connection: &Connection) -> Result<u64> {
    let seq: Option<i64> = connection
        .query_row(
            "SELECT seq FROM sqlite_sequence WHERE name = 'change_log'",
            [],
            |row| row.get(0),
        )
        .optional()?;
    Ok(seq.unwrap_or(0).max(0) as u64)
}

/// A derived-content backfill in progress: its writes are not captured.
#[must_use = "end the backfill with `Archive::end_derived`"]
pub struct Derived {
    changes: u64,
}

impl Archive {
    /// Captures this archive's changes when the server's engine asked for
    /// it ([`enable`]); `archive` is where it was opened from. Returns
    /// whether changes are captured.
    pub fn capture_if_enabled(&self, archive: &Path) -> bool {
        let Some(clock) = clock(archive) else {
            return false;
        };
        match self.start_capture(clock, file_mark(archive)) {
            Ok(()) => true,
            Err(error) => {
                log::error!("archive changes are not captured: {error}");
                false
            }
        }
    }

    /// Whether this archive's changes are captured.
    pub fn capturing(&self) -> bool {
        self.capture.borrow().is_some()
    }

    /// Starts capturing with `clock`, which learns the log's newest change,
    /// into the file `mark` tells from its copies.
    pub(super) fn start_capture(
        &self,
        clock: Arc<ChangeClock>,
        mark: Option<String>,
    ) -> Result<()> {
        // Anything written since the connection opened (`prepare`'s fixups)
        // was not captured.
        let unseen = self.connection.total_changes() > 0;
        self.connection.execute_batch(SCHEMA)?;
        let epoch = schema_epoch(&self.connection)?;
        let known = match state(&self.connection, EPOCH)? {
            Some(rusqlite::types::Value::Text(known)) => Some(known),
            _ => None,
        };
        let pending = state_number(&self.connection, DERIVED_PENDING)? > 0;
        let bytes: i64 = self.connection.query_row(
            "SELECT COALESCE(SUM(length(changeset)), 0) FROM change_log",
            [],
            |row| row.get(0),
        )?;
        let last = last_seq(&self.connection)?;
        clock.set(last);
        let marked = match state(&self.connection, FILE)? {
            Some(rusqlite::types::Value::Text(marked)) => Some(marked),
            _ => None,
        };
        // A log from before this was noted may be a copy as well.
        let copied = last > 0 && mark.is_some() && marked != mark;
        let schema_changed = known.as_deref() != Some(epoch.as_str());
        *self.capture.borrow_mut() = Some(Capture {
            session: session(&self.connection)?,
            clock,
            epoch,
            depth: 0,
            bytes: bytes.max(0) as u64,
            snapshot: false,
        });
        if schema_changed || unseen || pending || copied {
            log::info!(
                "archive change log: snapshot required (schema {}, opening writes {}, backfill {}, file {})",
                if schema_changed { "changed" } else { "same" },
                if unseen { "yes" } else { "no" },
                if pending { "interrupted" } else { "none" },
                if copied { "copied" } else { "same" },
            );
            self.begin_batch()?;
            self.snapshot_required();
            if copied {
                self.connection.execute(
                    "UPDATE sqlite_sequence SET seq = seq + ?1 WHERE name = 'change_log'",
                    [COPY_GAP],
                )?;
            }
            if let Some(mark) = &mark {
                set_state(&self.connection, FILE, mark.as_str())?;
            }
            self.connection.execute(
                "DELETE FROM change_log_state WHERE key = ?1",
                [DERIVED_PENDING],
            )?;
            self.end_batch()?;
        }
        Ok(())
    }

    /// Ships no changeset for the writes of the batch that is open, nor for
    /// any made before it commits: its commit writes a marker, and every
    /// replica older than it takes a snapshot. For `clear`, which empties
    /// the archive, and other changes as large as the archive.
    pub(crate) fn snapshot_required(&self) {
        if let Some(capture) = self.capture.borrow_mut().as_mut() {
            capture.snapshot = true;
            // Nothing recorded now is shipped, so nothing is held for it.
            capture.session.set_enabled(false);
        }
    }

    /// Starts a derived-content backfill, which rewrites rows from data the
    /// archive already holds: it is not captured, and once it wrote
    /// anything, [`Self::end_derived`] marks the log for a snapshot. Call
    /// with no batch open. `None` when changes are not captured.
    pub fn begin_derived(&self) -> Option<Derived> {
        if !self.capturing() {
            return None;
        }
        // Whatever was written before ships as usual, and an interruption
        // from here on is seen at the next start.
        let flushed = self.begin_batch().and_then(|()| {
            set_state(&self.connection, DERIVED_PENDING, 1)?;
            self.end_batch()
        });
        if let Err(error) = flushed {
            log::warn!("archive change log: backfill not recorded: {error}");
        }
        if let Some(capture) = self.capture.borrow_mut().as_mut() {
            capture.session.set_enabled(false);
        }
        Some(Derived {
            changes: self.connection.total_changes(),
        })
    }

    /// Ends a backfill [`Self::begin_derived`] started.
    pub fn end_derived(&self, derived: Option<Derived>) {
        let Some(derived) = derived else {
            return;
        };
        let wrote = self.connection.total_changes() != derived.changes;
        let restarted = self.restart_session();
        let ended = self.begin_batch().and_then(|()| {
            if wrote || restarted.is_err() {
                self.snapshot_required();
            }
            self.connection.execute(
                "DELETE FROM change_log_state WHERE key = ?1",
                [DERIVED_PENDING],
            )?;
            self.end_batch()
        });
        if let Err(error) = restarted.and(ended) {
            log::warn!("archive change log: backfill not recorded: {error}");
        }
    }

    fn restart_session(&self) -> Result<()> {
        let mut capture = self.capture.borrow_mut();
        if let Some(capture) = capture.as_mut() {
            capture.session = session(&self.connection)?;
        }
        Ok(())
    }

    /// The log as a client would read it.
    pub fn change_log_state(&self) -> Result<LogState> {
        Ok(LogState {
            last: last_seq(&self.connection)?,
            snapshot_from: state_number(&self.connection, SNAPSHOT_FROM)?,
            low_water: state_number(&self.connection, LOW_WATER)?.max(1),
        })
    }

    /// `begin_batch` opened a batch.
    pub(super) fn capture_opened(&self) {
        if let Some(capture) = self.capture.borrow_mut().as_mut() {
            capture.depth += 1;
        }
    }

    /// `end_batch` is about to commit or release a batch: the outermost one
    /// writes its changes to the log first. Returns the change number to
    /// publish once the commit succeeds.
    pub(super) fn capture_closing(&self) -> Result<Option<u64>> {
        let mut guard = self.capture.borrow_mut();
        let Some(capture) = guard.as_mut() else {
            return Ok(None);
        };
        capture.depth = capture.depth.saturating_sub(1);
        if capture.depth > 0 {
            return Ok(None);
        }
        let marker = std::mem::take(&mut capture.snapshot);
        let mut changeset = Vec::new();
        if !marker && !capture.session.is_empty() {
            capture.session.changeset_strm(&mut changeset)?;
        }
        // The next turn records from here, whatever this one wrote.
        capture.session = session(&self.connection)?;
        if !marker && changeset.is_empty() {
            return Ok(None);
        }
        let now = crate::util::now();
        self.connection.execute(
            "INSERT INTO change_log (epoch, at, changeset) VALUES (?1, ?2, ?3)",
            params![
                capture.epoch,
                now,
                (!marker).then_some(changeset.as_slice())
            ],
        )?;
        let seq = self.connection.last_insert_rowid().max(0) as u64;
        if marker {
            set_state(&self.connection, SNAPSHOT_FROM, seq as i64)?;
            set_state(&self.connection, EPOCH, capture.epoch.as_str())?;
        }
        capture.bytes += changeset.len() as u64;
        retain(
            &self.connection,
            capture,
            now,
            RETENTION_SECONDS,
            RETENTION_BYTES,
        )?;
        Ok(Some(seq))
    }

    /// `end_batch` committed what [`Self::capture_closing`] logged.
    pub(super) fn capture_committed(&self, seq: Option<u64>) {
        if let (Some(seq), Some(capture)) = (seq, self.capture.borrow().as_ref()) {
            capture.clock.set(seq);
        }
    }

    /// `end_batch` failed to commit, and the batch rolled back with its log
    /// entry; the bytes counted for it are counted again from the log.
    pub(super) fn capture_rolled_back(&self) {
        if let Some(capture) = self.capture.borrow_mut().as_mut() {
            capture.bytes = self
                .connection
                .query_row(
                    "SELECT COALESCE(SUM(length(changeset)), 0) FROM change_log",
                    [],
                    |row| row.get::<_, i64>(0),
                )
                .map_or(capture.bytes, |bytes| bytes.max(0) as u64);
        }
    }

    /// Applies retention as if the time were `now` and the limit of bytes
    /// `max_bytes`, for tests.
    #[cfg(test)]
    pub(crate) fn retain_change_log_at(&self, now: i64, max_bytes: u64) -> Result<()> {
        let mut guard = self.capture.borrow_mut();
        let capture = guard.as_mut().expect("capture is on");
        retain(&self.connection, capture, now, RETENTION_SECONDS, max_bytes)
    }

    /// Captures changes with a clock of the test's own.
    #[cfg(test)]
    pub(crate) fn start_capture_for_test(&self) -> Arc<ChangeClock> {
        let clock = Arc::new(ChangeClock::default());
        self.start_capture(clock.clone(), None)
            .expect("start capture");
        clock
    }

    /// The log's entries and changeset bytes, for benchmarks.
    #[cfg(test)]
    pub(crate) fn change_log_size_for_test(&self) -> (i64, i64) {
        self.connection
            .query_row(
                "SELECT COUNT(*), COALESCE(SUM(length(changeset)), 0) FROM change_log",
                [],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )
            .expect("read the change log")
    }

    #[cfg(test)]
    pub(crate) fn connection_for_test(&self) -> &Connection {
        &self.connection
    }
}

/// Drops the entries older than `max_age` seconds and the oldest past
/// `max_bytes`, never the newest, and records the oldest kept.
fn retain(
    connection: &Connection,
    capture: &mut Capture,
    now: i64,
    max_age: i64,
    max_bytes: u64,
) -> Result<()> {
    let newest = last_seq(connection)?;
    let oldest: Option<(i64, i64)> = connection
        .query_row(
            "SELECT seq, at FROM change_log ORDER BY seq LIMIT 1",
            [],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    let Some((_, oldest_at)) = oldest else {
        return Ok(());
    };
    let too_old = oldest_at < now - max_age;
    if !too_old && capture.bytes <= max_bytes {
        return Ok(());
    }
    // The first entry to keep: past every one too old, and past enough of
    // the oldest to bring the bytes under the limit.
    let mut keep_from = connection
        .query_row(
            "SELECT MIN(seq) FROM change_log WHERE at >= ?1",
            [now - max_age],
            |row| row.get::<_, Option<i64>>(0),
        )?
        .map_or(newest, |seq| seq.max(0) as u64);
    let mut bytes: u64 = connection.query_row(
        "SELECT COALESCE(SUM(length(changeset)), 0) FROM change_log WHERE seq >= ?1",
        [keep_from as i64],
        |row| row.get::<_, i64>(0),
    )? as u64;
    if bytes > max_bytes {
        let mut statement = connection.prepare_cached(
            "SELECT seq, COALESCE(length(changeset), 0) FROM change_log
             WHERE seq >= ?1 AND seq < ?2 ORDER BY seq",
        )?;
        let mut rows = statement.query(params![keep_from as i64, newest as i64])?;
        while bytes > max_bytes
            && let Some(row) = rows.next()?
        {
            let seq: i64 = row.get(0)?;
            let length: i64 = row.get(1)?;
            bytes -= length.max(0) as u64;
            keep_from = seq.max(0) as u64 + 1;
        }
    }
    let dropped =
        connection.execute("DELETE FROM change_log WHERE seq < ?1", [keep_from as i64])?;
    if dropped > 0 {
        set_state(connection, LOW_WATER, keep_from as i64)?;
        log::info!(
            "archive change log: dropped {dropped} entries; {} MiB kept",
            bytes / (1024 * 1024)
        );
    }
    capture.bytes = bytes;
    Ok(())
}

#[cfg(test)]
#[path = "capture_tests.rs"]
mod tests;
