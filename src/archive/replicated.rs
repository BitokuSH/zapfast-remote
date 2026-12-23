//! What a replica shares with the server's archive (ADR-007): which tables
//! replicate and which stay on the machine that wrote them, the schema
//! epoch a changeset is applied under, and what the change log tells a
//! client. Used by the server's change capture and feed, and by the
//! client's replica.

use std::path::Path;

use rusqlite::Connection;
use sha2::{Digest, Sha256};

use super::Result;

/// The tables a replica receives. Every archive table is either here or in
/// [`LOCAL`]; a test fails on one that is in neither.
pub const REPLICATED: &[&str] = &[
    "chat_removals",
    "chats",
    "communities",
    "community_subgroups",
    "contacts",
    "drafts",
    "edit_ids",
    "favorite_changes",
    "favorite_stickers",
    "favorites",
    "group_receipts",
    "lids",
    "local_chat_labels",
    "local_labels",
    "message_pins",
    "message_removals",
    "messages",
    "meta",
    "motion_clips",
    "pending_message_removals",
    "poll_history",
    "poll_votes",
    "polls",
    "removed_recent_stickers",
    "stars",
    "statuses",
    "stickers",
];

/// The tables that stay on the machine that wrote them: its own files and
/// folder names (step 5.1), and the change log itself. SQLite's own
/// `sqlite_*` tables are neither replicated nor listed.
pub const LOCAL: &[&str] = &[
    "media_files",
    "status_files",
    "sticker_files",
    "local_meta",
    "change_log",
    "change_log_state",
];

/// What a client needs to know of the log to tell whether changesets can
/// bring its replica up to date (steps 5.3 and 5.4).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LogState {
    /// The newest change, 0 before the first.
    pub last: u64,
    /// The newest marker: a replica older than it takes a snapshot.
    pub snapshot_from: u64,
    /// The oldest change still kept: a replica that needs an older one
    /// takes a snapshot.
    pub low_water: u64,
}

impl LogState {
    /// Whether a replica that reflects change `applied` must take a
    /// snapshot rather than apply the changes after it. One further than
    /// the log is of an archive that was since restored from a backup.
    pub fn must_snapshot(&self, applied: u64) -> bool {
        applied < self.snapshot_from
            || applied.saturating_add(1) < self.low_water
            || applied > self.last
    }
}

/// A hash of the replicated tables' schema: their tables, indexes and
/// triggers as `sqlite_master` holds them, sorted. A replica applies a
/// changeset only under the epoch it was captured under.
pub fn schema_epoch(connection: &Connection) -> Result<String> {
    let mut statement = connection.prepare(
        "SELECT type, name, tbl_name, sql FROM sqlite_master
         WHERE sql IS NOT NULL ORDER BY type, name",
    )?;
    let rows = statement.query_map([], |row| {
        Ok((
            row.get::<_, String>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, String>(2)?,
            row.get::<_, String>(3)?,
        ))
    })?;
    let mut hash = Sha256::new();
    for row in rows {
        let (kind, name, table, sql) = row?;
        if !REPLICATED.contains(&table.as_str()) {
            continue;
        }
        for part in [&kind, &name, &sql] {
            hash.update(part.as_bytes());
            hash.update([0]);
        }
    }
    Ok(crate::settings::hex(&hash.finalize()))
}

/// Removes a file that may not exist.
pub(crate) fn remove_if_present(path: &Path) -> std::io::Result<()> {
    match std::fs::remove_file(path) {
        Err(error) if error.kind() != std::io::ErrorKind::NotFound => Err(error),
        _ => Ok(()),
    }
}

/// A temporary folder for tests' archives, replicas and snapshots, under the
/// build's own folder rather than `/tmp`, which is small.
#[cfg(test)]
pub(crate) fn scratch() -> tempfile::TempDir {
    let base = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
    std::fs::create_dir_all(&base).expect("make the scratch folder");
    tempfile::tempdir_in(base).expect("make a scratch folder")
}

/// Every row of `table`, ordered by every column, for comparing a replica
/// with the archive it copies.
#[cfg(all(test, feature = "server"))]
pub(crate) fn table_rows(connection: &Connection, table: &str) -> Vec<Vec<rusqlite::types::Value>> {
    let columns: i64 = connection
        .query_row(
            &format!("SELECT COUNT(*) FROM pragma_table_info('{table}')"),
            [],
            |row| row.get(0),
        )
        .expect("count the columns");
    let columns = columns as usize;
    let order: Vec<String> = (1..=columns).map(|n| n.to_string()).collect();
    connection
        .prepare(&format!(
            "SELECT * FROM {table} ORDER BY {}",
            order.join(", ")
        ))
        .expect("read the table")
        .query_map([], |row| {
            (0..columns)
                .map(|n| row.get::<_, rusqlite::types::Value>(n))
                .collect()
        })
        .expect("read the rows")
        .collect::<rusqlite::Result<_>>()
        .expect("read the rows")
}

/// Asserts that every replicated table holds the same rows in both.
#[cfg(all(test, feature = "server"))]
#[track_caller]
pub(crate) fn assert_same_tables(archive: &Connection, replica: &Connection) {
    for table in REPLICATED {
        let expected = table_rows(archive, table);
        let found = table_rows(replica, table);
        assert!(
            expected == found,
            "{table} differs: {} rows on the server, {} in the replica",
            expected.len(),
            found.len()
        );
    }
}

/// Where a step of a snapshot or of a replica's install stops early in
/// tests, as if the process were killed there.
#[cfg(test)]
pub(crate) mod fail {
    use std::cell::Cell;

    thread_local! {
        static AT: Cell<Option<&'static str>> = const { Cell::new(None) };
    }

    /// Makes the step named `step` fail on this thread, once.
    #[cfg(feature = "server")]
    pub(crate) fn at(step: &'static str) {
        AT.with(|at| at.set(Some(step)));
    }

    pub(crate) fn check(step: &'static str) -> anyhow::Result<()> {
        if AT.with(|at| at.get()) == Some(step) {
            AT.with(|at| at.set(None));
            anyhow::bail!("stopped at {step}");
        }
        Ok(())
    }
}

#[cfg(not(test))]
pub(crate) mod fail {
    #[inline(always)]
    pub(crate) fn check(_step: &'static str) -> anyhow::Result<()> {
        Ok(())
    }
}
