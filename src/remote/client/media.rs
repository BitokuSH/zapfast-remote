//! A remote account's copies of the server's files (ADR-008, step 3.4):
//! where each blob's copy lives in the account's cache folders on this
//! computer, and the [`MediaCache`] the conversions read.
//!
//! A blob's copy is `<root>/server/<kind>/<stem>/f<length>.<extension>`:
//! the root is the account's media cache for a message's or a status's
//! files, its avatar cache for profile pictures and its sticker cache for
//! stickers, so Settings counts and clears media as it does for a local
//! account. The stem spells the blob's chat and id in hex, so a sticker's
//! copy names its blob again when it is sent ([`MediaCache::blob_of`]); a
//! blob too long for that is named by its SHA-256 and is uploaded instead.
//! The file name carries the length, so a picture that changed on the
//! server under the same blob (a new profile picture) gets a new path and
//! the window draws it afresh, while the same length is the same copy.
//! The extension is the server's, as the first chunk names it.
//!
//! A copy is written beside its final name as a hidden `.part` file (which
//! storage measurement leaves out) and renamed once whole. Lookups are
//! remembered, and folders are read only on a miss.

use std::collections::HashMap;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use sha2::Digest;

use crate::paths::AccountDirs;
use crate::remote::convert::MediaCache;
use crate::remote::wire::{BlobKind, BlobRef, RemoteAccountId};

/// The longest stem spelled in hex; longer ones are digests.
const MAX_STEM: usize = 160;

/// The folder under each root that holds the server's files.
const SERVER: &str = "server";

/// One remote account's copies. Cloning shares the remembered lookups.
#[derive(Clone)]
pub(crate) struct ClientMedia {
    inner: Arc<Inner>,
}

struct Inner {
    account: RemoteAccountId,
    media: PathBuf,
    avatars: PathBuf,
    stickers: PathBuf,
    /// Copies found or written, by blob.
    known: Mutex<HashMap<BlobRef, PathBuf>>,
}

impl std::fmt::Debug for ClientMedia {
    // Blobs name chats and messages: counted, never printed.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "ClientMedia({})", self.known().len())
    }
}

/// Where a fetch writes, and where the copy ends up.
pub(crate) struct Slot {
    pub(crate) staging: PathBuf,
    pub(crate) target: PathBuf,
}

impl ClientMedia {
    pub(crate) fn new(account: RemoteAccountId, dirs: &AccountDirs) -> Self {
        Self {
            inner: Arc::new(Inner {
                account,
                media: dirs.media_cache_dir().join(SERVER),
                avatars: dirs.avatar_cache_dir().join(SERVER),
                stickers: dirs.sticker_cache_dir().join(SERVER),
                known: Mutex::new(HashMap::new()),
            }),
        }
    }

    /// The account, as its server names it.
    pub(crate) fn account(&self) -> &RemoteAccountId {
        &self.inner.account
    }

    /// Where files are made of what a command carries in memory (the
    /// [`made`](super::made) module).
    pub(super) fn made_folder(&self) -> PathBuf {
        self.inner.media.with_file_name(super::made::FOLDER)
    }

    fn known(&self) -> std::sync::MutexGuard<'_, HashMap<BlobRef, PathBuf>> {
        self.inner
            .known
            .lock()
            .unwrap_or_else(|poison| poison.into_inner())
    }

    fn root(&self, kind: BlobKind) -> &Path {
        match kind {
            BlobKind::Avatar { .. } => &self.inner.avatars,
            BlobKind::Sticker => &self.inner.stickers,
            _ => &self.inner.media,
        }
    }

    /// The folder that holds `blob`'s copy.
    fn folder(&self, blob: &BlobRef) -> PathBuf {
        self.root(blob.kind)
            .join(kind_folder(blob.kind))
            .join(stem(blob))
    }

    /// The copy of `blob` on disk, if there is one, and its length.
    pub(crate) fn copy(&self, blob: &BlobRef) -> Option<(PathBuf, u64)> {
        let path = self.cached(blob)?;
        let length = std::fs::metadata(&path).ok()?.len();
        Some((path, length))
    }

    /// Where a fetch of `blob` (`length` bytes, the server's `extension`)
    /// writes, under a staging name `stream` keeps apart.
    pub(crate) fn slot(
        &self,
        blob: &BlobRef,
        length: u64,
        extension: Option<&str>,
        stream: u64,
    ) -> io::Result<Slot> {
        let folder = self.folder(blob);
        std::fs::create_dir_all(&folder)?;
        let name = match extension {
            Some(extension) => format!("f{length}.{extension}"),
            None => format!("f{length}"),
        };
        Ok(Slot {
            staging: folder.join(format!(".{stream}.part")),
            target: folder.join(name),
        })
    }

    /// Puts a whole copy in place: the staging file becomes the target, and
    /// an older copy of the blob goes.
    pub(crate) fn commit(&self, blob: &BlobRef, slot: &Slot) -> io::Result<()> {
        if let Some(folder) = slot.target.parent()
            && let Ok(entries) = std::fs::read_dir(folder)
        {
            for entry in entries.flatten() {
                let path = entry.path();
                if path != slot.target && is_copy(&path) {
                    let _ = std::fs::remove_file(&path);
                }
            }
        }
        std::fs::rename(&slot.staging, &slot.target)?;
        self.known().insert(blob.clone(), slot.target.clone());
        Ok(())
    }

    /// Forgets the copy at `path`, which is gone.
    pub(crate) fn forget(&self, path: &Path) {
        self.known().retain(|_, known| known != path);
    }

    /// Forgets every copy under the media cache, which was just emptied.
    pub(crate) fn forget_media(&self) {
        let media = self.inner.media.clone();
        self.known().retain(|_, known| !known.starts_with(&media));
    }
}

impl MediaCache for ClientMedia {
    fn cached(&self, blob: &BlobRef) -> Option<PathBuf> {
        if blob.account != self.inner.account {
            return None;
        }
        if let Some(path) = self.known().get(blob) {
            return Some(path.clone());
        }
        let found = std::fs::read_dir(self.folder(blob))
            .ok()?
            .flatten()
            .map(|entry| entry.path())
            .find(|path| is_copy(path))?;
        self.known().insert(blob.clone(), found.clone());
        Some(found)
    }

    fn blob_of(&self, path: &Path) -> Option<BlobRef> {
        let roots = [&self.inner.media, &self.inner.avatars, &self.inner.stickers];
        let relative = roots.iter().find_map(|root| path.strip_prefix(root).ok())?;
        let mut parts = relative.iter().map(|part| part.to_str());
        let (Some(Some(kind)), Some(Some(stem)), Some(Some(file)), None) =
            (parts.next(), parts.next(), parts.next(), parts.next())
        else {
            return None;
        };
        if !is_copy(Path::new(file)) {
            return None;
        }
        let (chat, id) = parse_stem(stem)?;
        let blob = BlobRef {
            account: self.inner.account.clone(),
            chat,
            id,
            kind: parse_kind(kind)?,
        };
        // Only the folder its own blob names, never one made up to match.
        (self.root(blob.kind).join(relative) == path).then_some(blob)
    }
}

/// Whether `path` names a whole copy, not a fetch being written.
fn is_copy(path: &Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with('f'))
}

fn kind_folder(kind: BlobKind) -> String {
    match kind {
        BlobKind::Attachment => "attachment".into(),
        BlobKind::CardImage { card } => format!("card-{card}"),
        BlobKind::Thumbnail => "thumbnail".into(),
        BlobKind::MotionClip => "motion".into(),
        BlobKind::Sticker => "sticker".into(),
        BlobKind::PackSticker { index } => format!("pack-{index}"),
        BlobKind::Avatar { full: false } => "avatar".into(),
        BlobKind::Avatar { full: true } => "avatar-full".into(),
        BlobKind::StatusMedia => "status".into(),
    }
}

fn parse_kind(folder: &str) -> Option<BlobKind> {
    let number = |prefix: &str| folder.strip_prefix(prefix)?.parse().ok();
    Some(match folder {
        "attachment" => BlobKind::Attachment,
        "thumbnail" => BlobKind::Thumbnail,
        "motion" => BlobKind::MotionClip,
        "sticker" => BlobKind::Sticker,
        "avatar" => BlobKind::Avatar { full: false },
        "avatar-full" => BlobKind::Avatar { full: true },
        "status" => BlobKind::StatusMedia,
        _ => {
            if let Some(card) = number("card-") {
                BlobKind::CardImage { card }
            } else {
                BlobKind::PackSticker {
                    index: number("pack-")?,
                }
            }
        }
    })
}

/// The blob's folder name: `c<chat>-<id>` or `n-<id>` in hex, or `h` and
/// the SHA-256 of both when that is too long.
fn stem(blob: &BlobRef) -> String {
    let spelled = match &blob.chat {
        Some(chat) => format!("c{}-{}", hex(chat.as_bytes()), hex(blob.id.as_bytes())),
        None => format!("n-{}", hex(blob.id.as_bytes())),
    };
    if spelled.len() <= MAX_STEM {
        return spelled;
    }
    let mut digest = sha2::Sha256::new();
    digest.update(blob.chat.as_deref().unwrap_or_default().as_bytes());
    digest.update([0]);
    digest.update(blob.id.as_bytes());
    format!("h{}", hex(&digest.finalize()))
}

fn parse_stem(stem: &str) -> Option<(Option<String>, String)> {
    let (chat, id) = stem.split_once('-')?;
    let chat = match chat {
        "n" => None,
        _ => Some(unhex(chat.strip_prefix('c')?)?),
    };
    Some((chat, unhex(id)?))
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

fn unhex(text: &str) -> Option<String> {
    if !text.len().is_multiple_of(2) {
        return None;
    }
    let bytes = (0..text.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(text.get(at..at + 2)?, 16).ok())
        .collect::<Option<Vec<u8>>>()?;
    String::from_utf8(bytes).ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn media(root: &Path) -> ClientMedia {
        let dirs = crate::paths::AppDirs::under(root).account(&crate::model::AccountId("4".into()));
        ClientMedia::new(RemoteAccountId("9".into()), &dirs)
    }

    fn blob(chat: Option<&str>, id: &str, kind: BlobKind) -> BlobRef {
        BlobRef {
            account: RemoteAccountId("9".into()),
            chat: chat.map(str::to_owned),
            id: id.into(),
            kind,
        }
    }

    fn store(
        media: &ClientMedia,
        blob: &BlobRef,
        bytes: &[u8],
        extension: Option<&str>,
    ) -> PathBuf {
        let slot = media.slot(blob, bytes.len() as u64, extension, 1).unwrap();
        std::fs::write(&slot.staging, bytes).unwrap();
        media.commit(blob, &slot).unwrap();
        slot.target
    }

    #[test]
    fn every_kind_of_blob_comes_back_from_its_copy() {
        let root = tempfile::tempdir().unwrap();
        let media = media(root.path());
        let kinds = [
            BlobKind::Attachment,
            BlobKind::CardImage { card: 3 },
            BlobKind::Thumbnail,
            BlobKind::MotionClip,
            BlobKind::Sticker,
            BlobKind::PackSticker { index: 12 },
            BlobKind::Avatar { full: false },
            BlobKind::Avatar { full: true },
            BlobKind::StatusMedia,
        ];
        for kind in kinds {
            for chat in [Some("100000000001@s.whatsapp.net"), None] {
                let blob = blob(chat, "FIXTURE-ID/../+=", kind);
                let path = store(&media, &blob, b"fixture", Some("webp"));
                assert_eq!(media.cached(&blob), Some(path.clone()));
                assert_eq!(media.blob_of(&path), Some(blob.clone()), "{kind:?}");
                assert_eq!(path.extension().unwrap(), "webp");
            }
        }
        // A fresh cache over the same folders finds them on disk.
        let again = self::media(root.path());
        let blob = blob(None, "FIXTURE-ID/../+=", BlobKind::Sticker);
        assert!(again.cached(&blob).is_some());
    }

    #[test]
    fn a_new_length_replaces_the_copy_and_a_long_id_is_a_digest() {
        let root = tempfile::tempdir().unwrap();
        let media = media(root.path());
        let avatar = blob(
            None,
            "100000000001@s.whatsapp.net",
            BlobKind::Avatar { full: false },
        );
        let old = store(&media, &avatar, b"old", Some("jpg"));
        let new = store(&media, &avatar, b"newer", Some("jpg"));
        assert_ne!(old, new);
        assert!(!old.exists());
        assert_eq!(media.copy(&avatar), Some((new, 5)));

        let long = blob(None, &"x".repeat(200), BlobKind::Sticker);
        let path = store(&media, &long, b"sticker", Some("webp"));
        assert_eq!(media.cached(&long), Some(path.clone()));
        assert_eq!(media.blob_of(&path), None, "a digest names no blob");
    }

    #[test]
    fn files_that_are_not_copies_name_no_blob() {
        let root = tempfile::tempdir().unwrap();
        let media = media(root.path());
        let blob = blob(Some("c"), "m", BlobKind::Attachment);
        let path = store(&media, &blob, b"x", None);
        assert_eq!(media.blob_of(&path), Some(blob.clone()));
        assert_eq!(media.blob_of(&path.with_file_name(".1.part")), None);
        assert_eq!(media.blob_of(&root.path().join("elsewhere")), None);
        let other = RemoteAccountId("10".into());
        assert_eq!(
            media.cached(&BlobRef {
                account: other,
                ..blob.clone()
            }),
            None
        );
        media.forget_media();
        std::fs::remove_file(&path).unwrap();
        assert_eq!(media.cached(&blob), None);
    }
}
