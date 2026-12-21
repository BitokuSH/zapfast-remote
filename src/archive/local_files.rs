//! Files and names that belong to this machine, kept apart from the rows
//! that describe messages.
//!
//! Where a downloaded attachment lives, which folder a chat's saved files go
//! to, and which file a recent sticker was cached in are true of one machine
//! only: another copy of the same archive (a remote account's replica, ADR-007)
//! downloads its own files, or none. So `messages.content`, `statuses.content`,
//! `stickers` and `meta` carry no path, and these tables do:
//!
//! - `media_files`: a message's downloaded files, one per slot (the
//!   attachment or a card's header picture, a motion photo's clip, an audio
//!   sticker's sound, each carousel card's picture).
//! - `status_files`: a status post's downloaded picture or video.
//! - `sticker_files`: the cached file of a phone's recent sticker.
//! - `local_meta`: per-machine settings, such as the download folders chats
//!   were given.
//!
//! Readers put the paths back, so a [`Message`] or [`StatusUpdate`] looks as
//! it always did. A write of a message's content replaces the message's
//! files with the paths that content holds, as when the paths lived in it.
//!
//! The same migration gives `messages` its `arrival` column: the order in
//! which rows were filed, which breaks timestamp ties where `rowid` used to.
//! A rowid is this file's own and would differ in a replica.

use std::path::{Path, PathBuf};

use rusqlite::{Connection, OptionalExtension, params};

use super::{Archive, Batch, Result};
use crate::model::{Content, Message, StatusUpdate};

pub(super) const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS media_files (
    chat TEXT NOT NULL,
    id TEXT NOT NULL,
    slot TEXT NOT NULL,
    path TEXT NOT NULL,
    PRIMARY KEY (chat, id, slot)
);
CREATE TRIGGER IF NOT EXISTS delete_media_files AFTER DELETE ON messages BEGIN
    DELETE FROM media_files WHERE chat = OLD.chat AND id = OLD.id;
END;
CREATE TABLE IF NOT EXISTS status_files (
    id TEXT PRIMARY KEY,
    path TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS delete_status_files AFTER DELETE ON statuses BEGIN
    DELETE FROM status_files WHERE id = OLD.id;
END;
CREATE TABLE IF NOT EXISTS sticker_files (
    hash TEXT PRIMARY KEY,
    path TEXT NOT NULL
);
CREATE TRIGGER IF NOT EXISTS delete_sticker_files AFTER DELETE ON stickers BEGIN
    DELETE FROM sticker_files WHERE hash = OLD.hash;
END;
CREATE TABLE IF NOT EXISTS local_meta (
    key TEXT PRIMARY KEY,
    value TEXT NOT NULL
);
";

/// The arrival order's index and the trigger that numbers a row filed
/// without one. They name `messages.arrival`, which `MIGRATIONS` adds, so
/// they are created after it.
pub(super) const ARRIVAL: &str = "
CREATE INDEX IF NOT EXISTS messages_arrival ON messages (arrival);
CREATE TRIGGER IF NOT EXISTS number_arrival AFTER INSERT ON messages
WHEN NEW.arrival IS NULL BEGIN
    UPDATE messages SET arrival = (SELECT COALESCE(MAX(arrival), 0) + 1 FROM messages)
    WHERE rowid = NEW.rowid;
END;
";

/// The next arrival number, for a row being inserted.
pub(super) const NEXT_ARRIVAL: &str = "(SELECT COALESCE(MAX(arrival), 0) + 1 FROM messages)";

/// `meta` key recording that the archive has this layout, and its version.
const VERSION_KEY: &str = "local_files";
const VERSION: &str = "1";

/// Messages moved per transaction, so a large archive's write-ahead log
/// stays small and an interrupted move resumes where it stopped.
const MIGRATION_CHUNK: i64 = 2_000;

/// `meta` key prefixes that `local_meta` holds instead: the download
/// folders chats were given (`backend::worker::download_folders`).
const LOCAL_META_PREFIXES: [&str; 2] = ["download_folder:", "download_folder_owner:"];

/// One of a message's downloaded files.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Slot {
    /// The attachment, or an interactive card's header picture.
    Media,
    /// A motion photo's clip.
    Motion,
    /// An audio sticker's sound.
    Audio,
    /// A carousel card's picture, by the card's index.
    Card(usize),
}

impl Slot {
    /// The slot a card index names, as `Action::Download` counts them.
    pub(super) fn at(card: Option<usize>) -> Self {
        card.map_or(Self::Media, Self::Card)
    }

    fn key(self) -> String {
        match self {
            Self::Media => "media".into(),
            Self::Motion => "motion".into(),
            Self::Audio => "audio".into(),
            Self::Card(index) => format!("card:{index}"),
        }
    }

    fn parse(key: &str) -> Option<Self> {
        match key {
            "media" => Some(Self::Media),
            "motion" => Some(Self::Motion),
            "audio" => Some(Self::Audio),
            _ => key.strip_prefix("card:")?.parse().ok().map(Self::Card),
        }
    }

    /// The JSON pointer of this slot's path in stored content, for the
    /// migration. The attachment's place depends on the content's kind.
    fn pointers(self) -> Vec<String> {
        match self {
            Self::Media => vec!["/media/path".into(), "/card/image/path".into()],
            Self::Motion => vec!["/motion/path".into()],
            Self::Audio => vec!["/audio/path".into()],
            Self::Card(index) => vec![format!("/card/carousel/{index}/image/path")],
        }
    }
}

/// Whether `content` has a place for a downloaded file.
fn holds_files(content: &Content) -> bool {
    content.media().is_some() || matches!(content, Content::Interactive { card: Some(_), .. })
}

/// The file `slot` names in `content`, when `content` has that place.
fn place(content: &mut Content, slot: Slot) -> Option<&mut Option<PathBuf>> {
    match slot {
        Slot::Media => content.media_mut().map(|media| &mut media.path),
        Slot::Card(index) => content
            .media_at_mut(Some(index))
            .map(|media| &mut media.path),
        Slot::Motion => match content {
            Content::Image { motion, .. } => Some(&mut motion.get_or_insert_default().path),
            _ => None,
        },
        Slot::Audio => match content {
            Content::Sticker {
                audio: Some(audio), ..
            } => Some(&mut audio.path),
            _ => None,
        },
    }
}

/// Every downloaded file `content` names, by slot.
fn files_of(content: &Content) -> Vec<(Slot, &Path)> {
    let mut files = Vec::new();
    if let Some(path) = content.media().and_then(|media| media.path.as_deref()) {
        files.push((Slot::Media, path));
    }
    match content {
        Content::Image {
            motion: Some(motion),
            ..
        } => {
            if let Some(path) = motion.path.as_deref() {
                files.push((Slot::Motion, path));
            }
        }
        Content::Sticker {
            audio: Some(audio), ..
        } => {
            if let Some(path) = audio.path.as_deref() {
                files.push((Slot::Audio, path));
            }
        }
        Content::Interactive {
            card: Some(card), ..
        } => {
            for (index, item) in card.carousel.iter().enumerate() {
                if let Some(path) = item.image.as_ref().and_then(|media| media.path.as_deref()) {
                    files.push((Slot::Card(index), path));
                }
            }
        }
        _ => {}
    }
    files
}

/// `content` as `messages.content` and `statuses.content` store it: without
/// the paths of its downloaded files.
pub(super) fn stored(content: &Content) -> String {
    let json = if files_of(content).is_empty() {
        serde_json::to_string(content)
    } else {
        let mut bare = content.clone();
        for slot in [Slot::Media, Slot::Motion, Slot::Audio] {
            if let Some(path) = place_if_present(&mut bare, slot) {
                *path = None;
            }
        }
        if let Content::Interactive {
            card: Some(card), ..
        } = &mut bare
        {
            for item in &mut card.carousel {
                if let Some(media) = item.image.as_mut() {
                    media.path = None;
                }
            }
        }
        serde_json::to_string(&bare)
    };
    json.unwrap_or_default()
}

/// Like [`place`], without creating a motion photo's clip that is not there.
fn place_if_present(content: &mut Content, slot: Slot) -> Option<&mut Option<PathBuf>> {
    if slot == Slot::Motion && matches!(content, Content::Image { motion: None, .. }) {
        return None;
    }
    place(content, slot)
}

/// A path as `media_files` stores it. A path that is not valid UTF-8 was
/// never storable: serialising it into content failed.
fn text(path: &Path) -> Option<&str> {
    path.to_str()
}

impl Archive {
    /// Replaces the files recorded for message `id` with those `content`
    /// names. Called after each write of the message's content.
    ///
    /// Content without files only deletes, which writes nothing where there
    /// was nothing; files already recorded as they are are not written again.
    pub(super) fn write_files(&self, chat: &str, id: &str, content: &Content) -> Result<()> {
        let mut wanted: Vec<(String, String)> = files_of(content)
            .into_iter()
            .filter_map(|(slot, path)| Some((slot.key(), text(path)?.to_owned())))
            .collect();
        if !wanted.is_empty() {
            let mut recorded = self.files(chat, id)?;
            recorded.sort();
            wanted.sort();
            if recorded == wanted {
                return Ok(());
            }
        }
        self.set_files(chat, id, &wanted)
    }

    /// Records one of a message's files, or forgets it. Returns whether a
    /// row was written or removed.
    pub(super) fn put_file(
        &self,
        chat: &str,
        id: &str,
        slot: Slot,
        path: Option<&Path>,
    ) -> Result<bool> {
        let changed = match path.and_then(text) {
            Some(path) => self
                .connection
                .prepare_cached(
                    "INSERT INTO media_files (chat, id, slot, path) VALUES (?1, ?2, ?3, ?4)
                     ON CONFLICT(chat, id, slot) DO UPDATE SET path = excluded.path",
                )?
                .execute(params![chat, id, slot.key(), path])?,
            None => self
                .connection
                .prepare_cached(
                    "DELETE FROM media_files WHERE chat = ?1 AND id = ?2 AND slot = ?3",
                )?
                .execute(params![chat, id, slot.key()])?,
        };
        Ok(changed > 0)
    }

    /// The files recorded for message `id`, by slot key.
    pub(super) fn files(&self, chat: &str, id: &str) -> Result<Vec<(String, String)>> {
        self.connection
            .prepare_cached("SELECT slot, path FROM media_files WHERE chat = ?1 AND id = ?2")?
            .query_map(params![chat, id], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect()
    }

    /// Replaces message `id`'s recorded files with `files`, as [`Archive::files`]
    /// read them from another copy.
    pub(super) fn set_files(&self, chat: &str, id: &str, files: &[(String, String)]) -> Result<()> {
        self.connection
            .prepare_cached("DELETE FROM media_files WHERE chat = ?1 AND id = ?2")?
            .execute(params![chat, id])?;
        for (slot, path) in files {
            self.connection
                .prepare_cached(
                    "INSERT OR REPLACE INTO media_files (chat, id, slot, path) VALUES (?1, ?2, ?3, ?4)",
                )?
                .execute(params![chat, id, slot, path])?;
        }
        Ok(())
    }

    /// Puts message `id`'s recorded files into `content`, read without them.
    /// A path content still carries (written by a build before this layout)
    /// stays unless a recorded one replaces it.
    pub(super) fn fill_files(&self, chat: &str, id: &str, content: &mut Content) -> Result<()> {
        if !holds_files(content) {
            return Ok(());
        }
        fill(content, &self.files(chat, id)?);
        Ok(())
    }

    /// [`Archive::fill_files`] for each message.
    pub(super) fn fill_messages(&self, messages: &mut [Message]) -> Result<()> {
        for message in messages {
            self.fill_files(&message.chat, &message.id, &mut message.content)?;
        }
        Ok(())
    }

    /// Messages read without their files, with them.
    pub(super) fn filled(&self, messages: Result<Vec<Message>>) -> Result<Vec<Message>> {
        let mut messages = messages?;
        self.fill_messages(&mut messages)?;
        Ok(messages)
    }

    /// Copies the files of the messages a merge moves from chat `?1` into
    /// chat `?2`, before the merge's upsert, as that upsert settles their
    /// content: a message `?2` lacks takes its files along, and one whose
    /// moved copy is the more edited takes that copy's files in place of its
    /// own. `rows` is a condition on the moved rows (`f`) and `parameters`
    /// fill its placeholders after the two chats.
    pub(super) fn move_files(
        transaction: &Batch<'_>,
        rows: &str,
        parameters: &[&dyn rusqlite::ToSql],
    ) -> Result<()> {
        transaction.execute(
            &format!(
                "DELETE FROM media_files WHERE chat = ?2 AND id IN (
                     SELECT f.id FROM messages f JOIN messages t ON t.chat = ?2 AND t.id = f.id
                     WHERE f.chat = ?1 AND f.edited > t.edited AND {rows})"
            ),
            parameters,
        )?;
        transaction.execute(
            &format!(
                "INSERT INTO media_files (chat, id, slot, path)
                 SELECT ?2, mf.id, mf.slot, mf.path FROM media_files mf
                 JOIN messages f ON f.chat = mf.chat AND f.id = mf.id
                 LEFT JOIN messages t ON t.chat = ?2 AND t.id = f.id
                 WHERE mf.chat = ?1 AND (t.id IS NULL OR f.edited > t.edited) AND {rows}
                 ON CONFLICT(chat, id, slot) DO UPDATE SET path = excluded.path"
            ),
            parameters,
        )?;
        Ok(())
    }

    /// Message files in `slots` (SQL list of slot keys or a `LIKE` pattern
    /// condition on `slot`), with their message.
    pub(super) fn recorded_files(
        &self,
        slots: &str,
    ) -> Result<Vec<(String, String, String, PathBuf)>> {
        self.connection
            .prepare(&format!(
                "SELECT chat, id, slot, path FROM media_files WHERE {slots}"
            ))?
            .query_map([], |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    PathBuf::from(row.get::<_, String>(3)?),
                ))
            })?
            .collect()
    }

    /// Records a status post's downloaded file. A post's file is never
    /// forgotten while the post lasts.
    pub(super) fn put_status_file(&self, id: &str, path: &Path) -> Result<()> {
        if let Some(path) = text(path) {
            self.connection.execute(
                "INSERT INTO status_files (id, path) VALUES (?1, ?2)
                 ON CONFLICT(id) DO UPDATE SET path = excluded.path",
                params![id, path],
            )?;
        }
        Ok(())
    }

    /// Records a recent sticker's cached file, when the sticker is listed.
    pub(super) fn put_sticker_file(&self, hash: &str, path: &Path) -> Result<()> {
        self.connection.execute(
            "INSERT INTO sticker_files (hash, path) SELECT hash, ?2 FROM stickers WHERE hash = ?1
             ON CONFLICT(hash) DO UPDATE SET path = excluded.path",
            params![hash, path.to_string_lossy()],
        )?;
        Ok(())
    }

    /// A setting of this machine's, such as a chat's download folder.
    pub fn local_meta(&self, key: &str) -> Result<Option<String>> {
        self.connection
            .query_row(
                "SELECT value FROM local_meta WHERE key = ?1",
                params![key],
                |row| row.get(0),
            )
            .optional()
    }

    pub fn set_local_meta(&self, key: &str, value: &str) -> Result<()> {
        self.connection.execute(
            "INSERT INTO local_meta (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }
}

/// A carousel card's index from its slot key.
pub(super) fn card_of(slot: &str) -> Option<usize> {
    match Slot::parse(slot)? {
        Slot::Card(index) => Some(index),
        _ => None,
    }
}

/// Puts recorded `files` (slot key, path) into `content`.
pub(super) fn fill(content: &mut Content, files: &[(String, String)]) {
    for (slot, path) in files {
        if let Some(place) = Slot::parse(slot).and_then(|slot| place(content, slot)) {
            *place = Some(PathBuf::from(path));
        }
    }
}

/// The status post's file, from `status_files`, put into its content.
pub(super) fn fill_status(status: &mut StatusUpdate, path: Option<String>) {
    if let (Some(path), Some(media)) = (path, super::status_media_mut(&mut status.content)) {
        media.path = Some(PathBuf::from(path));
    }
}

/// Moves every path out of replicated rows into the tables above and numbers
/// the messages' arrival, once (`meta` `local_files`). Messages move in
/// chunks, each its own transaction; the rest moves in one. Rerunning after
/// an interruption picks up the rows still without an arrival number.
pub(super) fn migrate(connection: &Connection) -> Result<()> {
    let done: Option<String> = connection
        .query_row(
            "SELECT value FROM meta WHERE key = ?1",
            params![VERSION_KEY],
            |row| row.get(0),
        )
        .optional()?;
    if done.as_deref() == Some(VERSION) {
        return Ok(());
    }
    let mut moved = Moved::default();
    while migrate_chunk(connection, &mut moved)? {}
    let batch = Batch::begin(connection)?;
    moved.statuses = migrate_statuses(&batch)?;
    moved.stickers = batch.execute(
        "INSERT INTO sticker_files (hash, path)
         SELECT hash, path FROM stickers WHERE path IS NOT NULL
         ON CONFLICT(hash) DO UPDATE SET path = excluded.path",
        [],
    )?;
    batch.execute("UPDATE stickers SET path = NULL WHERE path IS NOT NULL", [])?;
    for prefix in LOCAL_META_PREFIXES {
        moved.settings += batch.execute(
            "INSERT INTO local_meta (key, value)
             SELECT key, value FROM meta WHERE substr(key, 1, length(?1)) = ?1
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![prefix],
        )?;
        batch.execute(
            "DELETE FROM meta WHERE substr(key, 1, length(?1)) = ?1",
            params![prefix],
        )?;
    }
    batch.execute(
        "INSERT INTO meta (key, value) VALUES (?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![VERSION_KEY, VERSION],
    )?;
    batch.commit()?;
    if moved != Moved::default() {
        log::info!(
            "moved local files out of the archive's shared rows: {} messages numbered, \
             {} message files, {} status files, {} sticker files, {} folder names; \
             {} contents kept as stored",
            moved.numbered,
            moved.files,
            moved.statuses,
            moved.stickers,
            moved.settings,
            moved.kept,
        );
    }
    Ok(())
}

/// What the migration moved, counted for its one log line.
#[derive(Default, PartialEq, Eq)]
struct Moved {
    numbered: usize,
    files: usize,
    kept: usize,
    statuses: usize,
    stickers: usize,
    settings: usize,
}

/// Numbers and strips one chunk of messages without an arrival number, in
/// rowid order, which is the order they were filed in. Returns whether there
/// was one.
fn migrate_chunk(connection: &Connection, moved: &mut Moved) -> Result<bool> {
    let batch = Batch::begin(connection)?;
    let rows: Vec<(i64, String, String, String)> = batch
        .prepare(
            "SELECT rowid, chat, id, content FROM messages WHERE arrival IS NULL
             ORDER BY rowid LIMIT ?1",
        )?
        .query_map(params![MIGRATION_CHUNK], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
        })?
        .collect::<Result<_>>()?;
    if rows.is_empty() {
        return Ok(false);
    }
    let mut number = batch.prepare("UPDATE messages SET arrival = rowid WHERE rowid = ?1")?;
    let mut strip =
        batch.prepare("UPDATE messages SET arrival = rowid, content = ?2 WHERE rowid = ?1")?;
    let mut record = batch.prepare(
        "INSERT INTO media_files (chat, id, slot, path) VALUES (?1, ?2, ?3, ?4)
         ON CONFLICT(chat, id, slot) DO UPDATE SET path = excluded.path",
    )?;
    for (rowid, chat, id, content) in rows {
        moved.numbered += 1;
        match split_paths(&content) {
            Some(Split { content, files }) => {
                for (slot, path) in &files {
                    record.execute(params![chat, id, slot.key(), path])?;
                }
                moved.files += files.len();
                strip.execute(params![rowid, content])?;
            }
            None => {
                number.execute(params![rowid])?;
            }
        }
    }
    drop((number, strip, record));
    batch.commit()?;
    Ok(true)
}

/// Stored content with its paths taken out.
#[derive(Debug, PartialEq)]
struct Split {
    content: String,
    files: Vec<(Slot, String)>,
}

/// Takes the paths out of `json`, stored content written before this layout.
/// `None` when it holds none, or is not JSON.
///
/// Content this build reads and writes back unchanged is rewritten as this
/// build writes it, so a later write of the same content changes nothing.
/// Anything else (content a newer build wrote, or that this build would not
/// write back as it is) loses only its paths, every other field kept.
fn split_paths(json: &str) -> Option<Split> {
    if !json.contains("\"path\"") {
        return None;
    }
    let mut value: serde_json::Value = serde_json::from_str(json).ok()?;
    let mut files = Vec::new();
    let carousel = value
        .pointer("/card/carousel")
        .and_then(serde_json::Value::as_array)
        .map_or(0, Vec::len);
    let slots = [Slot::Media, Slot::Motion, Slot::Audio]
        .into_iter()
        .chain((0..carousel).map(Slot::Card));
    for slot in slots {
        for pointer in slot.pointers() {
            if let Some(place) = value.pointer_mut(&pointer)
                && let Some(path) = place.as_str()
            {
                files.push((slot, path.to_owned()));
                *place = serde_json::Value::Null;
            }
        }
    }
    if files.is_empty() {
        return None;
    }
    let readable = serde_json::from_str::<Content>(json)
        .ok()
        .filter(|content| serde_json::to_string(content).ok().as_deref() == Some(json));
    let content = match readable {
        Some(content) => stored(&content),
        None => serde_json::to_string(&value).ok()?,
    };
    Some(Split { content, files })
}

/// Moves the paths in `statuses.content` to `status_files`. Returns how many.
fn migrate_statuses(batch: &Batch<'_>) -> Result<usize> {
    let rows: Vec<(String, String)> = batch
        .prepare("SELECT id, content FROM statuses WHERE content LIKE '%\"path\"%'")?
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
        .collect::<Result<_>>()?;
    let mut moved = 0;
    for (id, json) in rows {
        let Some(Split { content, files }) = split_paths(&json) else {
            continue;
        };
        for (slot, path) in files {
            if slot == Slot::Media {
                batch.execute(
                    "INSERT INTO status_files (id, path) VALUES (?1, ?2)
                     ON CONFLICT(id) DO UPDATE SET path = excluded.path",
                    params![id, path],
                )?;
                moved += 1;
            }
        }
        batch.execute(
            "UPDATE statuses SET content = ?2 WHERE id = ?1",
            params![id, content],
        )?;
    }
    Ok(moved)
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use rusqlite::params;

    use super::super::Archive;
    use super::{MIGRATION_CHUNK, Moved, Slot, migrate, migrate_chunk, split_paths, stored};
    use crate::model::{Content, InteractiveCard, Media, MediaState, Motion};

    const KEY: [u8; 32] = [5; 32];
    const CHAT: &str = "15550001@s.whatsapp.net";

    fn media(path: Option<&str>) -> Media {
        Media {
            mime: "image/jpeg".into(),
            size: 10,
            width: Some(4),
            height: Some(3),
            album: None,
            path: path.map(PathBuf::from),
            state: MediaState::Idle,
        }
    }

    fn photo(path: &str, clip: Option<&str>) -> Content {
        Content::Image {
            caption: Some("a synthetic caption".into()),
            media: media(Some(path)),
            motion: clip.map(|clip| Motion {
                path: Some(PathBuf::from(clip)),
                state: MediaState::Idle,
            }),
        }
    }

    fn sticker(path: &str, sound: &str) -> Content {
        Content::Sticker {
            media: media(Some(path)),
            animated: false,
            audio: Some(Motion {
                path: Some(PathBuf::from(sound)),
                state: MediaState::Idle,
            }),
        }
    }

    fn carousel(header: &str, cards: [Option<&str>; 3]) -> Content {
        Content::Interactive {
            text: "synthetic offer".into(),
            card: Some(Box::new(InteractiveCard {
                body: "synthetic card".into(),
                image: Some(media(Some(header))),
                carousel: cards
                    .into_iter()
                    .map(|path| InteractiveCard {
                        body: "synthetic item".into(),
                        image: Some(media(path)),
                        ..Default::default()
                    })
                    .collect(),
                ..Default::default()
            })),
        }
    }

    /// Takes a new archive back to the layout before this module: content
    /// keeps its paths and `messages` has no arrival order.
    fn downgrade(archive: &Archive) {
        archive
            .connection
            .execute_batch(
                "DROP TRIGGER number_arrival; DROP INDEX messages_arrival;
                 ALTER TABLE messages DROP COLUMN arrival;
                 DROP TRIGGER delete_media_files; DROP TABLE media_files;
                 DROP TRIGGER delete_status_files; DROP TABLE status_files;
                 DROP TRIGGER delete_sticker_files; DROP TABLE sticker_files;
                 DROP TABLE local_meta;
                 DELETE FROM meta WHERE key = 'local_files';",
            )
            .unwrap();
    }

    /// Files a message as the old layout did: its content with its paths.
    fn old_message(archive: &Archive, id: &str, timestamp: i64, content: &Content, edited: bool) {
        archive
            .connection
            .execute(
                "INSERT INTO messages (chat, id, sender, from_me, timestamp, content, edited, raw)
                 VALUES (?1, ?2, ?1, 0, ?3, ?4, ?5, x'0a00')",
                params![
                    CHAT,
                    id,
                    timestamp,
                    serde_json::to_string(content).unwrap(),
                    edited
                ],
            )
            .unwrap();
    }

    /// Every row of every table, to tell two states of one archive apart.
    fn dump(archive: &Archive) -> Vec<String> {
        let tables: Vec<String> = archive
            .connection
            .prepare("SELECT name FROM sqlite_master WHERE type = 'table' ORDER BY name")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        let mut rows = Vec::new();
        for table in tables {
            let mut statement = archive
                .connection
                .prepare(&format!("SELECT * FROM {table} ORDER BY 1, 2"))
                .unwrap();
            let columns = statement.column_count();
            rows.extend(
                statement
                    .query_map([], |row| {
                        let values: Vec<rusqlite::types::Value> = (0..columns)
                            .map(|column| row.get(column))
                            .collect::<rusqlite::Result<_>>()?;
                        Ok(format!("{table}: {values:?}"))
                    })
                    .unwrap()
                    .map(Result::unwrap),
            );
        }
        rows
    }

    fn path(archive: &Archive, id: &str) -> Option<PathBuf> {
        archive
            .message(CHAT, id)
            .unwrap()
            .unwrap()
            .content
            .media()
            .and_then(|media| media.path.clone())
    }

    #[test]
    fn every_archive_table_has_a_primary_key() {
        let directory = tempfile::tempdir().unwrap();
        let archive =
            Archive::open_encrypted_for_test(&directory.path().join("archive.db"), &KEY).unwrap();
        let tables: Vec<String> = archive
            .connection
            .prepare(
                "SELECT name FROM sqlite_master WHERE type = 'table'
                 AND name NOT LIKE 'sqlite_%' ORDER BY name",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(tables.len() > 20, "{tables:?}");
        for table in tables {
            let keyed: bool = archive
                .connection
                .query_row(
                    "SELECT EXISTS (SELECT 1 FROM pragma_table_info(?1) WHERE pk > 0)",
                    [&table],
                    |row| row.get(0),
                )
                .unwrap();
            assert!(keyed, "{table} has no primary key");
        }
    }

    #[test]
    fn stored_content_carries_no_path_and_reads_back_whole() {
        let archive = Archive::in_memory().unwrap();
        let mut row = super::super::tests::message(CHAT, "card", 10, false);
        row.content = carousel("header.jpg", [Some("one.jpg"), None, Some("three.jpg")]);
        archive.insert_message(&row, None).unwrap();
        let mut row = super::super::tests::message(CHAT, "sticker", 11, false);
        row.content = sticker("sticker.webp", "sound.ogg");
        archive.insert_message(&row, None).unwrap();
        let mut row = super::super::tests::message(CHAT, "photo", 12, false);
        row.content = photo("photo.jpg", Some("clip.mp4"));
        archive.insert_message(&row, None).unwrap();

        let contents: Vec<String> = archive
            .connection
            .prepare("SELECT content FROM messages")
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for content in contents {
            assert!(
                !content.contains(".jpg") && !content.contains(".webp"),
                "{content}"
            );
            assert!(
                !content.contains(".ogg") && !content.contains(".mp4"),
                "{content}"
            );
        }
        for id in ["card", "sticker", "photo"] {
            let read = archive.message(CHAT, id).unwrap().unwrap();
            let expected = match id {
                "card" => carousel("header.jpg", [Some("one.jpg"), None, Some("three.jpg")]),
                "sticker" => sticker("sticker.webp", "sound.ogg"),
                _ => photo("photo.jpg", Some("clip.mp4")),
            };
            assert_eq!(read.content, expected, "{id}");
        }
        let page = archive.messages(CHAT, None, 10).unwrap();
        assert_eq!(
            page.iter()
                .map(|message| message.content.media().and_then(|media| media.path.clone()))
                .collect::<Vec<_>>(),
            ["header.jpg", "sticker.webp", "photo.jpg"]
                .map(|path| Some(PathBuf::from(path)))
                .to_vec()
        );

        // A write of content without a file forgets the file, as when the
        // path lived in the content.
        let mut bare = photo("photo.jpg", None);
        bare.media_mut().unwrap().path = None;
        assert!(archive.set_content(CHAT, "photo", &bare, false).unwrap());
        assert_eq!(path(&archive, "photo"), None);
        let remaining: i64 = archive
            .connection
            .query_row(
                "SELECT COUNT(*) FROM media_files WHERE id = 'photo'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(remaining, 0);
        // A deleted message takes its files along.
        archive.delete_message(CHAT, "card").unwrap();
        assert!(archive.carousel_media_paths().unwrap().is_empty());
    }

    #[test]
    fn a_download_records_its_file_without_rewriting_the_message() {
        let archive = Archive::in_memory().unwrap();
        let mut row = super::super::tests::message(CHAT, "card", 10, false);
        row.content = carousel("header.jpg", [None, None, None]);
        row.content.media_mut().unwrap().path = None;
        archive.insert_message(&row, None).unwrap();
        let before: String = archive
            .connection
            .query_row("SELECT content FROM messages", [], |row| row.get(0))
            .unwrap();
        archive
            .connection
            .execute_batch(
                "CREATE TRIGGER refuse_content BEFORE UPDATE OF content ON messages
                 BEGIN SELECT RAISE(ABORT, 'fixture failure'); END;",
            )
            .unwrap();
        let mut updated = archive
            .put_media_path_at(CHAT, "card", Some(1), Some(Path::new("two.jpg")))
            .unwrap()
            .unwrap();
        assert_eq!(
            updated.content.media_at_mut(Some(1)).unwrap().path,
            Some(PathBuf::from("two.jpg"))
        );
        assert_eq!(
            archive.carousel_media_paths().unwrap(),
            vec![(CHAT.into(), "card".into(), 1, PathBuf::from("two.jpg"))]
        );
        // A card the message does not have records nothing.
        assert!(
            archive
                .put_media_path_at(CHAT, "card", Some(7), Some(Path::new("x.jpg")))
                .unwrap()
                .is_none()
        );
        let after: String = archive
            .connection
            .query_row("SELECT content FROM messages", [], |row| row.get(0))
            .unwrap();
        assert_eq!(before, after);
    }

    #[test]
    fn old_archives_move_their_paths_out_and_keep_their_order() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("archive.db");
        {
            let archive = Archive::open_encrypted_for_test(&file, &KEY).unwrap();
            downgrade(&archive);
            // Same second, filed out of id order: the order they were filed
            // in is what breaks the tie.
            old_message(
                &archive,
                "c",
                100,
                &photo("c.jpg", Some("c-clip.mp4")),
                false,
            );
            old_message(
                &archive,
                "a",
                100,
                &Content::text("plain".to_owned()),
                false,
            );
            old_message(&archive, "b", 100, &sticker("b.webp", "b.ogg"), false);
            old_message(
                &archive,
                "card",
                90,
                &carousel("header.jpg", [Some("one.jpg"), None, Some("three.jpg")]),
                false,
            );
            // An edited caption: the stored content is the edit, which only
            // the archive has (its raw protobuf holds the original).
            let mut edited = photo("e.jpg", None);
            if let Content::Image { caption, .. } = &mut edited {
                *caption = Some("edited caption".into());
            }
            old_message(&archive, "e", 80, &edited, true);
            // Content a newer build wrote, which this build cannot read.
            archive
                .connection
                .execute(
                    "INSERT INTO messages (chat, id, sender, from_me, timestamp, content)
                     VALUES (?1, 'future', ?1, 0, 70,
                        '{\"kind\":\"hologram\",\"media\":{\"path\":\"future.bin\",\"depth\":3}}')",
                    [CHAT],
                )
                .unwrap();
            archive
                .connection
                .execute_batch(&format!(
                    "INSERT INTO statuses (id, sender, timestamp, content)
                     VALUES ('status', '{CHAT}', 100, '{}');
                     INSERT INTO statuses (id, sender, timestamp, content)
                     VALUES ('text-status', '{CHAT}', 100, '{}');
                     INSERT INTO stickers (hash, raw, last_used, path)
                     VALUES ('cached', x'00', 5, 'cached.webp'), ('missing', x'00', 4, NULL);
                     INSERT INTO meta (key, value) VALUES
                        ('download_folder:{CHAT}', 'Synthetic' || char(31) || 'Synthetic'),
                        ('download_folder_owner:synthetic', '{CHAT}'),
                        ('derived', '4');",
                    serde_json::to_string(&photo("status.jpg", None)).unwrap(),
                    serde_json::to_string(&Content::text("words".to_owned())).unwrap(),
                ))
                .unwrap();
        }
        let archive = Archive::open_encrypted_for_test(&file, &KEY).unwrap();

        // Every path is where it was, for every reader.
        assert_eq!(path(&archive, "c"), Some(PathBuf::from("c.jpg")));
        let Content::Image { motion, .. } = archive.message(CHAT, "c").unwrap().unwrap().content
        else {
            panic!("a photo");
        };
        assert_eq!(motion.unwrap().path, Some(PathBuf::from("c-clip.mp4")));
        assert_eq!(
            archive.message(CHAT, "b").unwrap().unwrap().content,
            sticker("b.webp", "b.ogg")
        );
        assert_eq!(
            archive.message(CHAT, "card").unwrap().unwrap().content,
            carousel("header.jpg", [Some("one.jpg"), None, Some("three.jpg")])
        );
        let edited = archive.message(CHAT, "e").unwrap().unwrap();
        assert!(edited.edited);
        let Content::Image { caption, media, .. } = edited.content else {
            panic!("a photo");
        };
        assert_eq!(caption.as_deref(), Some("edited caption"));
        assert_eq!(media.path, Some(PathBuf::from("e.jpg")));
        let mut media_paths = archive.media_paths().unwrap();
        media_paths.sort();
        assert_eq!(
            media_paths
                .into_iter()
                .map(|(_, id, path)| (id, path))
                .collect::<Vec<_>>(),
            [
                ("b", "b.webp"),
                ("c", "c.jpg"),
                ("card", "header.jpg"),
                ("e", "e.jpg"),
                ("future", "future.bin")
            ]
            .map(|(id, path)| (id.to_owned(), PathBuf::from(path)))
            .to_vec()
        );
        let mut clips = archive.motion_paths().unwrap();
        clips.sort();
        assert_eq!(
            clips
                .into_iter()
                .map(|(_, _, path)| path)
                .collect::<Vec<_>>(),
            [PathBuf::from("b.ogg"), PathBuf::from("c-clip.mp4")]
        );
        assert_eq!(archive.carousel_media_paths().unwrap().len(), 2);
        assert_eq!(
            archive.status("status").unwrap().unwrap().content,
            photo("status.jpg", None)
        );
        let stickers = archive.phone_stickers().unwrap();
        assert_eq!(stickers[0].path, Some(PathBuf::from("cached.webp")));
        assert_eq!(stickers[1].path, None);
        assert_eq!(
            archive
                .local_meta("download_folder_owner:synthetic")
                .unwrap()
                .as_deref(),
            Some(CHAT)
        );
        assert!(
            archive
                .local_meta(&format!("download_folder:{CHAT}"))
                .unwrap()
                .is_some()
        );
        assert_eq!(archive.meta("derived").unwrap().as_deref(), Some("4"));
        assert_eq!(
            archive.meta("download_folder_owner:synthetic").unwrap(),
            None
        );

        // The shared rows hold no path any more; the unreadable content kept
        // everything else.
        let shared: Vec<String> = archive
            .connection
            .prepare(
                "SELECT content FROM messages UNION ALL SELECT content FROM statuses
                 UNION ALL SELECT COALESCE(path, '') FROM stickers",
            )
            .unwrap()
            .query_map([], |row| row.get(0))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        for value in &shared {
            assert!(
                !["jpg", "webp", "ogg", "mp4", "bin"]
                    .iter()
                    .any(|extension| value.contains(extension)),
                "{value}"
            );
        }
        let future: String = archive
            .connection
            .query_row(
                "SELECT content FROM messages WHERE id = 'future'",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&future).unwrap(),
            serde_json::json!({"kind": "hologram", "media": {"path": null, "depth": 3}})
        );
        // Readable content is stored as this build stores it, so writing the
        // same content again changes nothing.
        let stored_photo: String = archive
            .connection
            .query_row("SELECT content FROM messages WHERE id = 'c'", [], |row| {
                row.get(0)
            })
            .unwrap();
        assert_eq!(stored_photo, stored(&photo("c.jpg", Some("c-clip.mp4"))));

        // Ties keep the order the messages were filed in, and a message
        // filed now comes after them.
        let mut late = super::super::tests::message(CHAT, "0-late", 100, false);
        late.content = Content::text("late".to_owned());
        archive.insert_message(&late, None).unwrap();
        let order: Vec<String> = archive
            .messages(CHAT, None, 20)
            .unwrap()
            .into_iter()
            .map(|message| message.id)
            .collect();
        assert_eq!(order, ["future", "e", "card", "c", "a", "b", "0-late"]);
        let arrivals: Vec<(i64, i64)> = archive
            .connection
            .prepare("SELECT rowid, arrival FROM messages ORDER BY rowid")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<rusqlite::Result<_>>()
            .unwrap();
        assert!(
            arrivals.iter().all(|(rowid, arrival)| rowid == arrival),
            "{arrivals:?}"
        );

        // Opening again, or running the migration again, changes nothing.
        let first = dump(&archive);
        drop(archive);
        let archive = Archive::open_encrypted_for_test(&file, &KEY).unwrap();
        assert_eq!(dump(&archive), first);
        archive
            .connection
            .execute("DELETE FROM meta WHERE key = 'local_files'", [])
            .unwrap();
        migrate(&archive.connection).unwrap();
        assert_eq!(dump(&archive), first);
    }

    #[test]
    fn an_interrupted_migration_resumes_where_it_stopped() {
        let archive = Archive::in_memory().unwrap();
        downgrade(&archive);
        let count = MIGRATION_CHUNK + 5;
        for n in 0..count {
            let content = if n % 2 == 0 {
                photo(&format!("{n}.jpg"), None)
            } else {
                Content::text(format!("text {n}"))
            };
            old_message(&archive, &format!("m{n:05}"), 1, &content, false);
        }
        archive
            .connection
            .execute_batch(
                "ALTER TABLE messages ADD COLUMN arrival INTEGER;
                 CREATE TABLE media_files (chat TEXT NOT NULL, id TEXT NOT NULL,
                    slot TEXT NOT NULL, path TEXT NOT NULL, PRIMARY KEY (chat, id, slot));
                 CREATE TABLE status_files (id TEXT PRIMARY KEY, path TEXT NOT NULL);
                 CREATE TABLE sticker_files (hash TEXT PRIMARY KEY, path TEXT NOT NULL);
                 CREATE TABLE local_meta (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
            )
            .unwrap();
        archive.connection.execute_batch(super::ARRIVAL).unwrap();
        // One chunk commits, then the process stops.
        let mut moved = Moved::default();
        assert!(migrate_chunk(&archive.connection, &mut moved).unwrap());
        assert_eq!(moved.numbered, MIGRATION_CHUNK as usize);
        let left: i64 = archive
            .connection
            .query_row(
                "SELECT COUNT(*) FROM messages WHERE arrival IS NULL",
                [],
                |row| row.get(0),
            )
            .unwrap();
        assert_eq!(left, 5);
        migrate(&archive.connection).unwrap();
        let files: i64 = archive
            .connection
            .query_row("SELECT COUNT(*) FROM media_files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(files, (count + 1) / 2);
        let order: Vec<String> = archive
            .messages(CHAT, None, count as usize)
            .unwrap()
            .into_iter()
            .map(|message| message.id)
            .collect();
        let filed: Vec<String> = (0..count).map(|n| format!("m{n:05}")).collect();
        assert_eq!(order, filed);
        assert_eq!(path(&archive, "m02004"), Some(PathBuf::from("2004.jpg")));
    }

    #[test]
    fn split_paths_takes_only_paths() {
        assert_eq!(
            split_paths(r#"{"kind":"text","text":"a \"path\" here"}"#),
            None
        );
        assert_eq!(split_paths("not json \"path\""), None);
        let split = split_paths(
            &serde_json::to_string(&carousel("h.jpg", [None, Some("two.jpg"), None])).unwrap(),
        )
        .unwrap();
        assert_eq!(
            split.files,
            [
                (Slot::Media, "h.jpg".to_owned()),
                (Slot::Card(1), "two.jpg".to_owned())
            ]
        );
        assert_eq!(
            split.content,
            stored(&carousel("h.jpg", [None, Some("two.jpg"), None]))
        );
    }

    /// Times the migration of an old-layout archive of synthetic messages,
    /// one in ten a downloaded photo. `ZAPFAST_BENCH_MESSAGES` sets the count.
    #[test]
    #[ignore = "a benchmark: run alone with --ignored --nocapture"]
    fn migration_bench() {
        let messages: i64 = std::env::var("ZAPFAST_BENCH_MESSAGES")
            .ok()
            .and_then(|value| value.parse().ok())
            .unwrap_or(40_000);
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("archive.db");
        {
            let archive = Archive::open_encrypted_for_test(&file, &KEY).unwrap();
            downgrade(&archive);
            let batch = super::Batch::begin(&archive.connection).unwrap();
            let raw = vec![7u8; 600];
            for n in 0..messages {
                let content = if n % 10 == 0 {
                    photo(&format!("/cache/media/{n}.jpg"), None)
                } else {
                    Content::text(format!("synthetic message number {n} with some words"))
                };
                batch
                    .execute(
                        "INSERT INTO messages (chat, id, sender, from_me, timestamp, content, raw)
                         VALUES (?1, ?2, ?1, 0, ?3, ?4, ?5)",
                        params![
                            format!("{}@s.whatsapp.net", n % 400),
                            format!("M{n}"),
                            1_700_000_000 + n / 3,
                            serde_json::to_string(&content).unwrap(),
                            raw
                        ],
                    )
                    .unwrap();
            }
            batch.commit().unwrap();
            archive
                .connection
                .execute_batch("PRAGMA wal_checkpoint(TRUNCATE)")
                .unwrap();
        }
        let size = |path: &Path| std::fs::metadata(path).map_or(0, |metadata| metadata.len());
        let before = size(&file);
        let started = std::time::Instant::now();
        let archive = Archive::open_encrypted_for_test(&file, &KEY).unwrap();
        let seconds = started.elapsed().as_secs_f64();
        let files: i64 = archive
            .connection
            .query_row("SELECT COUNT(*) FROM media_files", [], |row| row.get(0))
            .unwrap();
        assert_eq!(files, (messages + 9) / 10);
        println!(
            "migration: {messages} messages ({files} with a file) in {seconds:.2} s; \
             archive.db {:.1} MiB before, {:.1} MiB after, wal {:.1} MiB",
            before as f64 / 1_048_576.0,
            size(&file) as f64 / 1_048_576.0,
            size(&file.with_extension("db-wal")) as f64 / 1_048_576.0,
        );
    }
}
