//! What a database from the server may hold before this computer runs SQL
//! on it (ADR-007, step 7.1).
//!
//! A snapshot is a whole database made on another machine. Its rows are only
//! data, but a schema is code: a view stands in for a table, a trigger runs
//! with every write, and an expression in either may call functions. The
//! server is the person's own, yet one that was broken into must not get
//! further than its own data. So a snapshot, and the replica made of it,
//! holds the archive's tables, plain ones, with indexes and exactly the
//! triggers this build's archive has, and SQLite is told to trust none of
//! its expressions with anything but the harmless built-in functions.

use std::collections::BTreeMap;
use std::sync::OnceLock;

use anyhow::{Context, Result, ensure};
use rusqlite::Connection;

use super::replicated::{LOCAL, REPLICATED};

/// SQLite's own tables that a database may have.
const SQLITE: &[&str] = &["sqlite_sequence", "sqlite_stat1", "sqlite_stat4"];

/// Has SQLite treat `connection`'s schema as written by someone else.
pub(super) fn distrust(connection: &Connection) -> Result<()> {
    connection.execute_batch("PRAGMA trusted_schema = OFF; PRAGMA cell_size_check = ON;")?;
    Ok(())
}

/// The triggers of this build's own archive, by name.
fn triggers() -> Result<&'static BTreeMap<String, String>> {
    static KNOWN: OnceLock<BTreeMap<String, String>> = OnceLock::new();
    if let Some(known) = KNOWN.get() {
        return Ok(known);
    }
    let archive = super::Archive::in_memory()?;
    let known = archive
        .connection
        .prepare("SELECT name, sql FROM sqlite_master WHERE type = 'trigger'")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<rusqlite::Result<_>>()?;
    Ok(KNOWN.get_or_init(|| known))
}

/// Fails unless `connection`'s database holds only what an archive does, and
/// the tables named in `besides`.
pub(super) fn check(connection: &Connection, besides: &[&str]) -> Result<()> {
    let known = |table: &str| {
        REPLICATED.contains(&table) || LOCAL.contains(&table) || besides.contains(&table)
    };
    let mut statement =
        connection.prepare("SELECT type, name, tbl_name, sql FROM sqlite_master")?;
    let mut rows = statement.query([])?;
    while let Some(row) = rows.next()? {
        let (kind, name, table): (String, String, String) = (row.get(0)?, row.get(1)?, row.get(2)?);
        let sql: Option<String> = row.get(3)?;
        let allowed = match kind.as_str() {
            "table" => {
                let plain = sql.as_deref().is_some_and(|sql| {
                    sql.trim_start()
                        .to_ascii_uppercase()
                        .starts_with("CREATE TABLE")
                });
                plain && name == table && (known(&table) || SQLITE.contains(&table.as_str()))
            }
            "index" => known(&table),
            "trigger" => {
                sql.as_deref().context("a trigger without a body")?
                    == triggers()?.get(&name).map_or("", String::as_str)
            }
            _ => false,
        };
        ensure!(
            allowed,
            "the database holds a {} no archive has",
            match kind.as_str() {
                known @ ("table" | "index" | "trigger" | "view") => known,
                _ => "thing",
            }
        );
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn this_builds_own_archive_passes() {
        let archive = crate::archive::Archive::in_memory().unwrap();
        distrust(&archive.connection).unwrap();
        check(&archive.connection, &[]).unwrap();
        assert!(!triggers().unwrap().is_empty());
        // Its indexes and triggers work with nothing trusted.
        archive.ensure_chat("fixture-chat", "Fixture").unwrap();
        archive
            .connection
            .execute_batch(
                "INSERT INTO messages (chat, id, sender, from_me, timestamp, content)
                    VALUES ('fixture-chat', 'a', 'x', 0, 1, '{}');
                 DELETE FROM messages;",
            )
            .unwrap();
    }

    #[test]
    fn anything_an_archive_does_not_have_is_refused() {
        for hostile in [
            "CREATE TABLE extra (x)",
            "CREATE VIEW peek AS SELECT * FROM messages",
            "CREATE TRIGGER plant AFTER INSERT ON messages BEGIN
                INSERT INTO media_files VALUES (NEW.chat, NEW.id, 'media', '/etc/passwd'); END",
            // One of the archive's own by name, with another body.
            "DROP TRIGGER delete_media_files;
             CREATE TRIGGER delete_media_files AFTER DELETE ON messages BEGIN
                DELETE FROM chats; END",
            // A view in a table's place.
            "DROP TABLE local_meta;
             CREATE VIEW local_meta AS SELECT id AS key, id AS value FROM messages",
        ] {
            let archive = crate::archive::Archive::in_memory().unwrap();
            archive.connection.execute_batch(hostile).unwrap();
            assert!(check(&archive.connection, &[]).is_err(), "{hostile}");
        }
        let archive = crate::archive::Archive::in_memory().unwrap();
        archive
            .connection
            .execute_batch("CREATE TABLE replica_state (key, value)")
            .unwrap();
        assert!(check(&archive.connection, &["replica_state"]).is_ok());
        assert!(check(&archive.connection, &[]).is_err());
    }
}
