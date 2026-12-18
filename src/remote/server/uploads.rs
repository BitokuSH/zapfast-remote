//! The upload store (ADR-008): files desktops stream to the server for the
//! actions that send them (attachments, a status picture, a group's photo, a
//! sticker), kept under `cache/server/uploads/` in the data directory until
//! they go unused for [`UPLOAD_EXPIRY`].
//!
//! A desktop opens an upload with its size and name and gets an
//! [`UploadId`]; its connection then writes the file in order as blob
//! chunks. Each upload has a folder of its own, private to the server's user
//! (0700), holding one file (0600) under the name the desktop gave, cleaned
//! of folders and control characters, since a document is sent under its
//! file name. Only the device that uploaded a file may name it in an action,
//! and only once all of it is stored.
//!
//! The space is reserved when the upload opens: at most
//! [`UploadLimits::per_file`] for one file and [`UploadLimits::total`] for
//! all of them, so a desktop learns at once that a file will not fit. An
//! upload still being written is discarded when its connection closes, when
//! its request is cancelled, when a chunk does not fit it, and when it
//! expires; whatever a previous run left is removed at startup, since no
//! upload id outlives the process.
//!
//! The table is shared between the hub and the connections' tasks behind a
//! mutex that is held only to look up and update entries, never across file
//! I/O, so a slow disk delays only the connection writing to it.
//!
//! Logs name upload ids, connections and sizes only, never a file name.

use std::cell::Cell;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use tokio::io::AsyncWriteExt;

use super::ConnectionId;
use crate::remote::codec::BlobChunk;
use crate::remote::convert::UploadedFiles;
use crate::remote::wire::{DeviceId, RequestFailure, RequestId, UploadId};

/// The largest file one upload holds: WhatsApp's own limit for a document,
/// and the size the desktop's transfer deadline is reckoned for
/// (`attachment_deadline`).
pub const MAX_UPLOAD: u64 = 2 * 1024 * 1024 * 1024;

/// The most bytes all uploads together may reserve.
pub const MAX_UPLOADS_TOTAL: u64 = 4 * 1024 * 1024 * 1024;

/// The most uploads held at once.
pub const MAX_UPLOAD_COUNT: usize = 1024;

/// How long an upload is kept after it was last written or named by an
/// action.
pub const UPLOAD_EXPIRY: Duration = Duration::from_secs(60 * 60);

/// The longest file name kept, in bytes.
const MAX_NAME: usize = 200;

/// The longest extension kept whole when a name is shortened, in bytes.
const MAX_EXTENSION: usize = 16;

/// How much the upload store holds.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct UploadLimits {
    /// The largest file, in bytes.
    pub per_file: u64,
    /// All files together, in bytes.
    pub total: u64,
    /// How many uploads at once.
    pub count: usize,
    /// How long an unused upload is kept.
    pub expiry: Duration,
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self {
            per_file: MAX_UPLOAD,
            total: MAX_UPLOADS_TOTAL,
            count: MAX_UPLOAD_COUNT,
            expiry: UPLOAD_EXPIRY,
        }
    }
}

/// Where an upload's file stands.
enum State {
    /// Waiting for its next chunk; no file until the first.
    Open(Option<tokio::fs::File>),
    /// A chunk is being written by its connection's task.
    Writing,
    /// All of it is stored.
    Complete,
}

/// One upload.
struct Entry {
    device: DeviceId,
    connection: ConnectionId,
    request: RequestId,
    /// The upload's own folder.
    dir: PathBuf,
    /// The file in it.
    path: PathBuf,
    size: u64,
    written: u64,
    state: State,
    /// When it was last written or named by an action.
    touched: Cell<Instant>,
}

struct Table {
    next: u64,
    entries: HashMap<UploadId, Entry>,
    reserved: u64,
}

impl Table {
    fn remove(&mut self, upload: UploadId) -> Option<Entry> {
        let entry = self.entries.remove(&upload)?;
        self.reserved = self.reserved.saturating_sub(entry.size);
        Some(entry)
    }
}

/// A chunk's upload, taken out of the table to be written.
enum Take {
    Write {
        request: RequestId,
        file: Option<tokio::fs::File>,
        dir: PathBuf,
        path: PathBuf,
        last: bool,
    },
    /// The chunk did not fit; the upload was discarded.
    Refused {
        request: RequestId,
        dir: PathBuf,
    },
    Unknown,
}

/// What writing a chunk came to.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Written {
    /// Stored; more of the file is to come.
    More,
    /// Stored, and the file is whole: answer the request that opened it.
    Complete {
        request: RequestId,
        upload: UploadId,
    },
    /// The chunk did not fit the upload, or could not be written: the upload
    /// was discarded, and the request that opened it fails.
    Failed {
        request: RequestId,
        upload: UploadId,
    },
    /// No upload of this connection has that id (it expired, was cancelled
    /// or is another connection's); the chunk was dropped.
    Unknown,
}

/// Why the upload folder could not be prepared at startup. Names no path.
#[derive(Debug)]
pub struct UploadStoreError(std::io::Error);

impl std::fmt::Display for UploadStoreError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "the upload folder could not be prepared: {}",
            self.0.kind()
        )
    }
}

impl std::error::Error for UploadStoreError {}

/// The uploads of every connection, shared by the hub and the connections'
/// tasks.
pub struct UploadStore {
    root: PathBuf,
    limits: UploadLimits,
    table: Mutex<Table>,
}

impl UploadStore {
    /// The store in `root`, emptied of whatever an earlier run left there
    /// and made private to the server's user.
    pub fn open(root: &Path, limits: UploadLimits) -> Result<Self, UploadStoreError> {
        let leftovers = match std::fs::read_dir(root) {
            Ok(entries) => entries.count(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(UploadStoreError(error)),
        };
        match std::fs::remove_dir_all(root) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => return Err(UploadStoreError(error)),
        }
        make_private_dir(root).map_err(UploadStoreError)?;
        if leftovers > 0 {
            log::info!("removed {leftovers} uploads left by an earlier run");
        }
        Ok(Self {
            root: root.to_path_buf(),
            limits,
            table: Mutex::new(Table {
                next: 1,
                entries: HashMap::new(),
                reserved: 0,
            }),
        })
    }

    pub fn limits(&self) -> UploadLimits {
        self.limits
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Table> {
        // A panic while holding the lock leaves only a table of plain values.
        self.table
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// Opens an upload of `size` bytes named `name` for `device`, written
    /// by `connection` for its request `request`, and reserves its space.
    pub fn begin(
        &self,
        device: &DeviceId,
        connection: ConnectionId,
        request: RequestId,
        name: &str,
        size: u64,
        now: Instant,
    ) -> Result<UploadId, RequestFailure> {
        if size > self.limits.per_file {
            return Err(RequestFailure::TooLarge);
        }
        let mut table = self.lock();
        if table.entries.len() >= self.limits.count
            || table.reserved.saturating_add(size) > self.limits.total
        {
            return Err(RequestFailure::StoreFull);
        }
        let upload = UploadId(table.next);
        table.next += 1;
        let dir = self.root.join(upload.0.to_string());
        let path = dir.join(file_name(name));
        table.reserved += size;
        table.entries.insert(
            upload,
            Entry {
                device: device.clone(),
                connection,
                request,
                dir,
                path,
                size,
                written: 0,
                state: State::Open(None),
                touched: Cell::new(now),
            },
        );
        log::debug!(
            "connection {connection} opened upload {} of {size} bytes",
            upload.0
        );
        Ok(upload)
    }

    /// Writes `chunk`, which `connection` sent, into its upload.
    pub async fn write(&self, connection: ConnectionId, chunk: BlobChunk) -> Written {
        let upload = UploadId(chunk.stream);
        let len = chunk.bytes.len() as u64;
        let (request, file, dir, path, last) = match self.take(connection, upload, &chunk) {
            Take::Write {
                request,
                file,
                dir,
                path,
                last,
            } => (request, file, dir, path, last),
            Take::Refused { request, dir } => {
                remove_dir(&dir).await;
                log::debug!("upload {} discarded: a chunk did not fit", upload.0);
                return Written::Failed { request, upload };
            }
            Take::Unknown => return Written::Unknown,
        };
        let outcome = store(file, &dir, &path, &chunk.bytes, last).await;
        let failed = outcome.as_ref().err().map(std::io::Error::kind);
        let written = self.put_back(upload, request, len, outcome);
        if !matches!(written, Written::More | Written::Complete { .. }) {
            remove_dir(&dir).await;
        }
        if let Some(kind) = failed {
            log::warn!("upload {} could not be written: {kind}", upload.0);
        }
        written
    }

    /// Takes the file of `connection`'s upload out of the table to write
    /// `chunk` into it, or discards the upload when the chunk does not fit.
    fn take(&self, connection: ConnectionId, upload: UploadId, chunk: &BlobChunk) -> Take {
        let mut table = self.lock();
        let Some(entry) = table.entries.get_mut(&upload) else {
            return Take::Unknown;
        };
        if entry.connection != connection {
            return Take::Unknown;
        }
        let request = entry.request;
        let len = chunk.bytes.len() as u64;
        let fits = chunk.total == Some(entry.size)
            && chunk.offset == entry.written
            && entry.written.saturating_add(len) <= entry.size;
        match std::mem::replace(&mut entry.state, State::Writing) {
            State::Open(file) if fits => {
                entry.touched.set(Instant::now());
                Take::Write {
                    request,
                    file,
                    dir: entry.dir.clone(),
                    path: entry.path.clone(),
                    last: entry.written + len == entry.size,
                }
            }
            _ => {
                let dir = entry.dir.clone();
                table.remove(upload);
                Take::Refused { request, dir }
            }
        }
    }

    /// Records a chunk written into `upload`, or discards the upload when
    /// writing failed. An upload discarded meanwhile stays discarded.
    fn put_back(
        &self,
        upload: UploadId,
        request: RequestId,
        len: u64,
        outcome: std::io::Result<Option<tokio::fs::File>>,
    ) -> Written {
        let mut table = self.lock();
        let Some(entry) = table.entries.get_mut(&upload) else {
            return Written::Unknown;
        };
        let Ok(file) = outcome else {
            table.remove(upload);
            return Written::Failed { request, upload };
        };
        entry.written += len;
        entry.touched.set(Instant::now());
        if entry.written == entry.size {
            entry.state = State::Complete;
            log::debug!("upload {} complete", upload.0);
            Written::Complete { request, upload }
        } else {
            entry.state = State::Open(file);
            Written::More
        }
    }

    /// Discards the upload `connection` opened with `request`; the folders
    /// to remove.
    pub fn cancel(&self, connection: ConnectionId, request: RequestId) -> Vec<PathBuf> {
        self.discard(|entry| entry.connection == connection && entry.request == request)
    }

    /// Discards the uploads `connection` had not finished; the folders to
    /// remove.
    pub fn discard_partial(&self, connection: ConnectionId) -> Vec<PathBuf> {
        self.discard(|entry| {
            entry.connection == connection && !matches!(entry.state, State::Complete)
        })
    }

    /// Discards the uploads unused for the store's expiry by `now`; the
    /// folders to remove. One being written is left for its next chunk.
    pub fn expire(&self, now: Instant) -> Vec<PathBuf> {
        let expiry = self.limits.expiry;
        self.discard(|entry| {
            !matches!(entry.state, State::Writing)
                && now.saturating_duration_since(entry.touched.get()) >= expiry
        })
    }

    fn discard(&self, which: impl Fn(&Entry) -> bool) -> Vec<PathBuf> {
        let mut table = self.lock();
        let gone: Vec<UploadId> = table
            .entries
            .iter()
            .filter(|(_, entry)| which(entry))
            .map(|(upload, _)| *upload)
            .collect();
        let mut dirs = Vec::new();
        for upload in gone {
            if let Some(entry) = table.remove(upload) {
                log::debug!("upload {} discarded", upload.0);
                dirs.push(entry.dir);
            }
        }
        dirs
    }

    /// The uploads as `device`'s actions name them; with no device, any
    /// device's (to name a refused send's files back).
    pub fn view(&self, device: Option<&DeviceId>) -> UploadView<'_> {
        UploadView {
            table: self.lock(),
            device: device.cloned(),
        }
    }

    /// How many uploads are held.
    pub fn len(&self) -> usize {
        self.lock().entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many bytes the uploads held reserve.
    pub fn reserved(&self) -> u64 {
        self.lock().reserved
    }
}

/// Removes upload folders, waiting for none of it.
pub async fn remove_dirs(dirs: Vec<PathBuf>) {
    for dir in dirs {
        remove_dir(&dir).await;
    }
}

async fn remove_dir(dir: &Path) {
    match tokio::fs::remove_dir_all(dir).await {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => log::warn!("an upload folder could not be removed: {}", error.kind()),
    }
}

/// Appends `bytes` to the upload's file, making its folder and file on the
/// first chunk; syncs and closes it when the chunk is the last.
async fn store(
    file: Option<tokio::fs::File>,
    dir: &Path,
    path: &Path,
    bytes: &[u8],
    last: bool,
) -> std::io::Result<Option<tokio::fs::File>> {
    let mut file = match file {
        Some(file) => file,
        None => {
            let mut builder = tokio::fs::DirBuilder::new();
            #[cfg(unix)]
            builder.mode(0o700);
            builder.create(dir).await?;
            let mut options = tokio::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            options.mode(0o600);
            options.open(path).await?
        }
    };
    file.write_all(bytes).await?;
    if last {
        file.sync_all().await?;
        return Ok(None);
    }
    Ok(Some(file))
}

/// Creates `dir` and its parents, and makes `dir` private to the server's
/// user.
fn make_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(dir)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(dir, std::fs::Permissions::from_mode(0o700))?;
    }
    Ok(())
}

/// The name an upload's file is kept under: the last part of what the
/// desktop sent, without control characters, at most [`MAX_NAME`] bytes
/// with its extension kept, and `file` when nothing usable is left.
pub fn file_name(name: &str) -> String {
    let last = name.rsplit(['/', '\\']).next().unwrap_or_default();
    let cleaned: String = last
        .chars()
        .map(|c| if c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." {
        return "file".to_owned();
    }
    if cleaned.len() <= MAX_NAME {
        return cleaned.to_owned();
    }
    let extension = cleaned
        .rsplit_once('.')
        .map(|(_, extension)| extension)
        .filter(|extension| !extension.is_empty() && extension.len() <= MAX_EXTENSION);
    let room = match extension {
        Some(extension) => MAX_NAME - extension.len() - 1,
        None => MAX_NAME,
    };
    let mut end = room;
    while !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    match extension {
        Some(extension) => format!("{}.{extension}", &cleaned[..end]),
        None => cleaned[..end].to_owned(),
    }
}

/// The uploads one conversion may name, the table locked while it runs.
pub struct UploadView<'a> {
    table: std::sync::MutexGuard<'a, Table>,
    device: Option<DeviceId>,
}

impl UploadedFiles for UploadView<'_> {
    fn path(&self, upload: UploadId) -> Option<PathBuf> {
        let entry = self.table.entries.get(&upload)?;
        let ours = self
            .device
            .as_ref()
            .is_none_or(|device| *device == entry.device);
        if !ours || !matches!(entry.state, State::Complete) {
            return None;
        }
        entry.touched.set(Instant::now());
        Some(entry.path.clone())
    }

    fn upload_of(&self, path: &Path) -> Option<UploadId> {
        self.table
            .entries
            .iter()
            .find(|(_, entry)| {
                entry.path == path
                    && self
                        .device
                        .as_ref()
                        .is_none_or(|device| *device == entry.device)
            })
            .map(|(upload, _)| *upload)
    }

    /// Sticker packs are read from the worker's own pack folders, which an
    /// upload does not make yet; a pack sent from a desktop fails as an
    /// unknown upload.
    fn stage_pack(&mut self, _: &str, _: &[UploadId]) -> Option<PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests;
