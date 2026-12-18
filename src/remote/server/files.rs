//! The server's side of a conversion's files until the blob store and
//! uploads of step 2.5: published blobs are remembered so a later action can
//! name them, and no upload is known yet.

use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};

use crate::remote::convert::{BlobResolver, UploadedFiles};
use crate::remote::wire::{BlobKind, BlobRef, RemoteAccountId, UploadId};

/// How many blobs an account remembers; the oldest are forgotten first.
pub const MAX_PUBLISHED: usize = 65_536;

/// The files an account's events named, by blob.
pub struct Published {
    account: RemoteAccountId,
    paths: HashMap<BlobRef, PathBuf>,
    blobs: HashMap<PathBuf, BlobRef>,
    order: VecDeque<BlobRef>,
    next_name: u64,
}

impl Published {
    pub fn new(account: RemoteAccountId) -> Self {
        Self {
            account,
            paths: HashMap::new(),
            blobs: HashMap::new(),
            order: VecDeque::new(),
            next_name: 1,
        }
    }

    pub fn len(&self) -> usize {
        self.paths.len()
    }

    pub fn is_empty(&self) -> bool {
        self.paths.is_empty()
    }

    fn insert(&mut self, blob: BlobRef, path: PathBuf) {
        if let Some(old) = self.paths.insert(blob.clone(), path.clone()) {
            self.blobs.remove(&old);
        } else {
            self.order.push_back(blob.clone());
        }
        self.blobs.insert(path, blob);
        while self.order.len() > MAX_PUBLISHED {
            if let Some(oldest) = self.order.pop_front()
                && let Some(path) = self.paths.remove(&oldest)
            {
                self.blobs.remove(&path);
            }
        }
    }
}

impl BlobResolver for Published {
    fn publish(&mut self, blob: &BlobRef, path: &Path) -> bool {
        self.insert(blob.clone(), path.to_path_buf());
        true
    }

    fn name(&mut self, path: &Path) -> Option<BlobRef> {
        if let Some(blob) = self.blobs.get(path) {
            return Some(blob.clone());
        }
        let blob = BlobRef {
            account: self.account.clone(),
            chat: None,
            id: format!("sticker-{}", self.next_name),
            kind: BlobKind::Sticker,
        };
        self.next_name += 1;
        self.insert(blob.clone(), path.to_path_buf());
        Some(blob)
    }

    fn resolve(&self, blob: &BlobRef) -> Option<PathBuf> {
        self.paths.get(blob).cloned()
    }
}

/// No uploads until step 2.5: an action naming one fails as unknown.
pub struct NoUploads;

impl UploadedFiles for NoUploads {
    fn path(&self, _: UploadId) -> Option<PathBuf> {
        None
    }

    fn upload_of(&self, _: &Path) -> Option<UploadId> {
        None
    }

    fn stage_pack(&mut self, _: &str, _: &[UploadId]) -> Option<PathBuf> {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn published_blobs_resolve_and_stickers_get_stable_names() {
        let mut published = Published::new(RemoteAccountId("1".into()));
        let blob = BlobRef {
            account: RemoteAccountId("1".into()),
            chat: Some("chat".into()),
            id: "message".into(),
            kind: BlobKind::Attachment,
        };
        assert!(published.publish(&blob, Path::new("/data/media/a.jpg")));
        assert_eq!(
            published.resolve(&blob),
            Some(PathBuf::from("/data/media/a.jpg"))
        );
        let sticker = published.name(Path::new("/data/stickers/s.webp")).unwrap();
        assert_eq!(sticker.kind, BlobKind::Sticker);
        assert_eq!(
            published.name(Path::new("/data/stickers/s.webp")),
            Some(sticker.clone())
        );
        assert_eq!(
            published.name(Path::new("/data/media/a.jpg")),
            Some(blob.clone())
        );
        assert_eq!(published.len(), 2);
    }
}
