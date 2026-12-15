//! In-memory files for tests: a blob table that is both the server's
//! resolver and the client's cache, and an upload table that is both the
//! client's uploads and the server's store.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};

use super::{BlobResolver, MediaCache, UploadedFiles, Uploads};
use crate::remote::wire::{BlobKind, BlobRef, RemoteAccountId, UploadId};

/// The server's files under `server_root`, which the client caches under
/// `client_root` with the same relative paths, except the blobs in
/// `uncached`.
pub(crate) struct BlobTable {
    pub(crate) account: RemoteAccountId,
    pub(crate) server_root: PathBuf,
    pub(crate) client_root: PathBuf,
    pub(crate) published: HashMap<BlobRef, PathBuf>,
    pub(crate) uncached: HashSet<BlobRef>,
}

impl BlobTable {
    pub(crate) fn new(account: RemoteAccountId, server_root: &Path, client_root: &Path) -> Self {
        Self {
            account,
            server_root: server_root.to_path_buf(),
            client_root: client_root.to_path_buf(),
            published: HashMap::new(),
            uncached: HashSet::new(),
        }
    }

    /// Where the client keeps its copy of a server file.
    pub(crate) fn client_path(&self, server: &Path) -> PathBuf {
        match server.strip_prefix(&self.server_root) {
            Ok(relative) => self.client_root.join(relative),
            Err(_) => server.to_path_buf(),
        }
    }

    fn server_path(&self, client: &Path) -> Option<PathBuf> {
        Some(
            self.server_root
                .join(client.strip_prefix(&self.client_root).ok()?),
        )
    }
}

impl BlobResolver for BlobTable {
    fn publish(&mut self, blob: &BlobRef, path: &Path) -> bool {
        self.published.insert(blob.clone(), path.to_path_buf());
        true
    }

    fn name(&mut self, path: &Path) -> Option<BlobRef> {
        if let Some((blob, _)) = self.published.iter().find(|(_, known)| *known == path) {
            return Some(blob.clone());
        }
        let blob = BlobRef {
            account: self.account.clone(),
            chat: None,
            id: format!("sticker-{}", self.published.len()),
            kind: BlobKind::Sticker,
        };
        self.published.insert(blob.clone(), path.to_path_buf());
        Some(blob)
    }

    fn resolve(&self, blob: &BlobRef) -> Option<PathBuf> {
        self.published.get(blob).cloned()
    }
}

impl MediaCache for BlobTable {
    fn cached(&self, blob: &BlobRef) -> Option<PathBuf> {
        if self.uncached.contains(blob) {
            return None;
        }
        self.published.get(blob).map(|path| self.client_path(path))
    }

    fn blob_of(&self, path: &Path) -> Option<BlobRef> {
        let server = self.server_path(path)?;
        self.published
            .iter()
            .find(|(blob, known)| **known == server && !self.uncached.contains(*blob))
            .map(|(blob, _)| blob.clone())
    }
}

/// Uploads by id, the same path on both sides, and the sticker packs the
/// client may send by folder.
#[derive(Default)]
pub(crate) struct UploadTable {
    pub(crate) files: HashMap<UploadId, PathBuf>,
    /// Each pack folder's stickers, in order.
    pub(crate) packs: HashMap<PathBuf, Vec<PathBuf>>,
}

impl UploadTable {
    fn id_of(&mut self, path: &Path) -> UploadId {
        if let Some(id) = self.upload_of(path) {
            return id;
        }
        let id = UploadId(self.files.len() as u64 + 1);
        self.files.insert(id, path.to_path_buf());
        id
    }
}

impl Uploads for UploadTable {
    fn upload(&mut self, path: &Path) -> Option<UploadId> {
        Some(self.id_of(path))
    }

    fn upload_pack(&mut self, dir: &Path) -> Option<Vec<UploadId>> {
        let stickers = self.packs.get(dir)?.clone();
        Some(stickers.iter().map(|path| self.id_of(path)).collect())
    }

    fn path_of(&self, upload: UploadId) -> Option<PathBuf> {
        self.files.get(&upload).cloned()
    }
}

impl UploadedFiles for UploadTable {
    fn path(&self, upload: UploadId) -> Option<PathBuf> {
        self.files.get(&upload).cloned()
    }

    fn upload_of(&self, path: &Path) -> Option<UploadId> {
        self.files
            .iter()
            .find(|(_, known)| *known == path)
            .map(|(id, _)| *id)
    }

    fn stage_pack(&mut self, name: &str, stickers: &[UploadId]) -> Option<PathBuf> {
        let paths: Vec<PathBuf> = stickers
            .iter()
            .map(|id| self.files.get(id).cloned())
            .collect::<Option<_>>()?;
        self.packs
            .iter()
            .find(|(dir, known)| **known == paths && dir.file_name().is_some_and(|dir| dir == name))
            .map(|(dir, _)| dir.clone())
    }
}
