//! The snapshot files the server makes for its clients' replicas (ADR-007,
//! step 5.3).
//!
//! Each snapshot is one file in the server's cache, `snapshots/<n>.db`,
//! encrypted with a transport key that lives only in the hub's memory and
//! the reply that hands it to the client. A file belongs to the device and
//! account it was made for: only that device may fetch it, a newer
//! snapshot for the same pair replaces it, and it is deleted once the
//! client releases it, once it goes unused for [`SNAPSHOT_EXPIRY`], with
//! its account, and at every start (the folder is emptied, since no key
//! for an older file survives a restart). At most [`MAX_SNAPSHOTS`] exist
//! at once. Logs name snapshots by number only.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use crate::model::AccountId;
use crate::remote::wire::{DeviceId, RequestFailure, SnapshotId};

/// How long a snapshot no one fetches is kept.
pub const SNAPSHOT_EXPIRY: Duration = Duration::from_secs(10 * 60);

/// How many snapshots exist at once, for every device and account.
pub const MAX_SNAPSHOTS: usize = 8;

struct Entry {
    account: AccountId,
    device: DeviceId,
    path: PathBuf,
    used: Instant,
}

/// The snapshot files and whom each is for.
pub struct Snapshots {
    dir: PathBuf,
    entries: HashMap<SnapshotId, Entry>,
    next: u64,
}

impl std::fmt::Debug for Snapshots {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Snapshots")
            .field("held", &self.entries.len())
            .finish_non_exhaustive()
    }
}

/// The files of a snapshot: its own and the working copy beside it.
pub fn files_of(path: &Path) -> [PathBuf; 2] {
    [path.to_owned(), path.with_extension("export")]
}

/// Deletes a snapshot's files.
pub fn remove(path: &Path) {
    for file in files_of(path) {
        if let Err(error) = std::fs::remove_file(&file)
            && error.kind() != std::io::ErrorKind::NotFound
        {
            log::warn!("a snapshot file could not be deleted: {}", error.kind());
        }
    }
}

impl Snapshots {
    /// The snapshots in `dir`, which is made, and emptied of what an
    /// earlier run left.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        let mut builder = std::fs::DirBuilder::new();
        builder.recursive(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            builder.mode(0o700);
        }
        builder.create(dir)?;
        let mut left = 0;
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            if entry.file_type()?.is_file() {
                std::fs::remove_file(entry.path())?;
                left += 1;
            }
        }
        if left > 0 {
            log::info!("{left} snapshot files from an earlier run deleted");
        }
        Ok(Self {
            dir: dir.to_owned(),
            entries: HashMap::new(),
            next: 1,
        })
    }

    /// Reserves a snapshot of `account` for `device`: its number, its path,
    /// and the files of the one it replaces, for the caller to delete.
    pub fn reserve(
        &mut self,
        account: &AccountId,
        device: &DeviceId,
        now: Instant,
    ) -> Result<(SnapshotId, PathBuf, Vec<PathBuf>), RequestFailure> {
        let replaced: Vec<SnapshotId> = self
            .entries
            .iter()
            .filter(|(_, entry)| entry.account == *account && entry.device == *device)
            .map(|(id, _)| *id)
            .collect();
        let gone: Vec<PathBuf> = replaced
            .iter()
            .filter_map(|id| self.entries.remove(id))
            .map(|entry| entry.path)
            .collect();
        if self.entries.len() >= MAX_SNAPSHOTS {
            return Err(RequestFailure::StoreFull);
        }
        let id = SnapshotId(self.next);
        self.next += 1;
        let path = self.dir.join(format!("{}.db", id.0));
        self.entries.insert(
            id,
            Entry {
                account: account.clone(),
                device: device.clone(),
                path: path.clone(),
                used: now,
            },
        );
        Ok((id, path, gone))
    }

    /// The file of snapshot `id` if it is `device`'s of `account`, marked
    /// used.
    pub fn path(
        &mut self,
        id: SnapshotId,
        account: &AccountId,
        device: &DeviceId,
        now: Instant,
    ) -> Option<PathBuf> {
        let entry = self
            .entries
            .get_mut(&id)
            .filter(|entry| entry.account == *account && entry.device == *device)?;
        entry.used = now;
        Some(entry.path.clone())
    }

    /// Forgets snapshot `id` if it is `device`'s; its file, to delete.
    pub fn release(&mut self, id: SnapshotId, device: &DeviceId) -> Option<PathBuf> {
        if self.entries.get(&id)?.device != *device {
            return None;
        }
        self.entries.remove(&id).map(|entry| entry.path)
    }

    /// Forgets the snapshots unused since `expiry` before `now`; their
    /// files, to delete.
    pub fn expire(&mut self, now: Instant, expiry: Duration) -> Vec<PathBuf> {
        self.take_where(|entry| now.saturating_duration_since(entry.used) >= expiry)
    }

    /// Forgets every snapshot of `account`; their files, to delete.
    pub fn forget_account(&mut self, account: &AccountId) -> Vec<PathBuf> {
        self.take_where(|entry| entry.account == *account)
    }

    fn take_where(&mut self, which: impl Fn(&Entry) -> bool) -> Vec<PathBuf> {
        let ids: Vec<SnapshotId> = self
            .entries
            .iter()
            .filter(|(_, entry)| which(entry))
            .map(|(id, _)| *id)
            .collect();
        ids.into_iter()
            .filter_map(|id| self.entries.remove(&id))
            .map(|entry| entry.path)
            .collect()
    }

    /// How many snapshots are held.
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Whether none is held.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn device(name: &str) -> DeviceId {
        DeviceId(name.into())
    }

    #[test]
    fn a_snapshot_is_its_device_s_and_a_newer_one_replaces_it() {
        let root = crate::archive::replicated::scratch();
        let dir = root.path().join("snapshots");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("9.db"), b"left by an earlier run").unwrap();
        let mut snapshots = Snapshots::open(&dir).unwrap();
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 0);

        let account = AccountId("1".into());
        let now = Instant::now();
        let (first, path, gone) = snapshots.reserve(&account, &device("a"), now).unwrap();
        assert!(gone.is_empty());
        assert!(path.starts_with(&dir));
        assert_eq!(
            snapshots.path(first, &account, &device("b"), now),
            None,
            "another device cannot fetch it"
        );
        assert_eq!(
            snapshots.path(first, &account, &device("a"), now),
            Some(path.clone())
        );
        let (second, _, gone) = snapshots.reserve(&account, &device("a"), now).unwrap();
        assert_ne!(first, second);
        assert_eq!(gone, vec![path]);
        assert_eq!(snapshots.release(second, &device("b")), None);
        assert!(snapshots.release(second, &device("a")).is_some());
        assert!(snapshots.is_empty());
    }

    #[test]
    fn snapshots_expire_unused_are_bounded_and_go_with_their_account() {
        let root = crate::archive::replicated::scratch();
        let mut snapshots = Snapshots::open(&root.path().join("snapshots")).unwrap();
        let now = Instant::now();
        for n in 0..MAX_SNAPSHOTS {
            snapshots
                .reserve(&AccountId("1".into()), &device(&n.to_string()), now)
                .unwrap();
        }
        assert_eq!(
            snapshots
                .reserve(&AccountId("2".into()), &device("x"), now)
                .unwrap_err(),
            RequestFailure::StoreFull
        );
        let (kept, _, _) = snapshots
            .reserve(&AccountId("1".into()), &device("0"), now + SNAPSHOT_EXPIRY)
            .unwrap();
        let expired = snapshots.expire(now + SNAPSHOT_EXPIRY, SNAPSHOT_EXPIRY);
        assert_eq!(expired.len(), MAX_SNAPSHOTS - 1);
        assert_eq!(snapshots.len(), 1);
        assert!(
            snapshots
                .path(kept, &AccountId("1".into()), &device("0"), now)
                .is_some()
        );
        assert_eq!(snapshots.forget_account(&AccountId("1".into())).len(), 1);
        assert!(snapshots.is_empty());
    }
}
