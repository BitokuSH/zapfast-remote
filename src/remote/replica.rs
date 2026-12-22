//! A remote account's replica on this computer (ADR-007, FR-D1): where it
//! lives, the key it is encrypted with, and the thread that writes it.
//!
//! The replica is `replica.db` in the account's own state folder,
//! `state/accounts/<id>/`, which only that account uses, so replicas never
//! mix between accounts, and a remote account's folder has no `archive.db`.
//! Its key is random, made for it, and kept in the OS keyring under the
//! archive keys' service as `replica-<digest>`, the digest being of the
//! account's folder (never a path, number or name), so it can never be
//! confused with a local archive's `archive-<digest>` key. A replica whose
//! key is gone, or that cannot be read, is deleted and made again from a
//! snapshot: unlike a local archive, the server holds everything in it. A
//! keyring that is locked leaves the account without a replica, and
//! nothing is deleted.
//!
//! The replica is written on a thread of its own per account
//! ([`ReplicaThread`]), so a large change or an install never holds up the
//! connection; the connection hands it [`Job`]s and hears back [`Done`].
//!
//! The same thread answers the window's queries from the replica (step 5.5,
//! `backend::queries`), on the replica's one connection: no other
//! connection ever has the file open, so an install, which needs the file
//! to itself to leave write-ahead logging, is never refused for a reader,
//! and a query asked while a change applies or a snapshot installs waits
//! for it and is answered from the result, never fails. Queries and changes
//! are answered in the order they were handed over, so an answer and the
//! notices of the changes after it reach the window in that order too. Of
//! several searches waiting, only the newest is answered, as the worker
//! does. A replica gone (an install that failed and left none) hands the
//! query back for the server to answer. While the server is out of reach
//! (step 5.6) the thread also gives the account's state as the archive
//! holds it, in answer to `ReplayState`, so the window opens from the
//! replica.
//!
//! Logs carry counts and sizes only, never a key, a row or a search.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use keyring_core::api::CredentialStoreApi;
use sha2::{Digest, Sha256};
use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::archive::replica::{self, Expected, Replica};
use crate::paths::AccountDirs;

/// The keyring service, the archive keys'.
const KEYRING_SERVICE: &str = "rocks.zapfast.ZapFast";

/// The replica of the account whose folders are `dirs`.
pub fn path(dirs: &AccountDirs) -> PathBuf {
    dirs.state.join("replica.db")
}

/// Where the replicas' keys are kept: the OS keyring on a desktop, an
/// in-memory store in tests. Cheap to clone.
#[derive(Clone)]
pub struct ReplicaKeys {
    store: Arc<dyn CredentialStoreApi + Send + Sync>,
}

impl std::fmt::Debug for ReplicaKeys {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReplicaKeys")
            .finish_non_exhaustive()
    }
}

/// Why a replica's key could not be had.
#[derive(Debug)]
pub enum KeyError {
    /// The keyring is locked or failed; nothing was changed.
    Keyring(String),
    /// The replica's folder could not be named or a stale replica removed.
    Io(std::io::ErrorKind),
}

impl std::fmt::Display for KeyError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Keyring(error) => write!(formatter, "the OS keyring failed: {error}"),
            Self::Io(kind) => write!(formatter, "the replica's folder failed: {kind}"),
        }
    }
}

impl std::error::Error for KeyError {}

impl ReplicaKeys {
    /// The OS keyring.
    pub fn os() -> std::io::Result<Self> {
        Ok(Self {
            store: crate::remote::client::servers::os_store()?,
        })
    }

    /// Keys kept in memory, for tests and the demo.
    pub fn memory() -> Self {
        Self {
            store: keyring_core::mock::Store::new().expect("the in-memory key store"),
        }
    }

    /// The keyring name of the replica at `replica`: a digest of its
    /// folder, so separate profiles and accounts never share one.
    fn identity(replica: &Path) -> Result<String, KeyError> {
        let folder = replica
            .parent()
            .ok_or(KeyError::Io(std::io::ErrorKind::InvalidInput))?;
        std::fs::create_dir_all(folder).map_err(|error| KeyError::Io(error.kind()))?;
        Self::identity_of(replica).ok_or(KeyError::Io(std::io::ErrorKind::NotFound))
    }

    fn entry(&self, replica: &Path) -> Result<keyring_core::Entry, KeyError> {
        self.store
            .build(KEYRING_SERVICE, &Self::identity(replica)?, None)
            .map_err(|error| KeyError::Keyring(error.to_string()))
    }

    /// The key of the replica at `replica`, made now if it has none. A
    /// replica left without its key cannot be read again, so it is deleted
    /// first.
    pub fn key(&self, replica: &Path) -> Result<Zeroizing<[u8; 32]>, KeyError> {
        let entry = self.entry(replica)?;
        match entry.get_secret() {
            Ok(secret) if secret.len() == 32 => {
                let secret = Zeroizing::new(secret);
                let mut key = Zeroizing::new([0; 32]);
                key.copy_from_slice(&secret);
                return Ok(key);
            }
            Ok(_) | Err(keyring_core::Error::NoEntry) => {}
            Err(error) => return Err(KeyError::Keyring(error.to_string())),
        }
        if replica.exists() {
            log::warn!("replica: its key is gone, so it is made again from the server");
        }
        replica::discard(replica).map_err(|error| KeyError::Io(error.kind()))?;
        let mut key = Zeroizing::new([0; 32]);
        getrandom::fill(key.as_mut())
            .map_err(|_| KeyError::Keyring("no randomness for a key".into()))?;
        entry
            .set_secret(key.as_ref())
            .map_err(|error| KeyError::Keyring(error.to_string()))?;
        // Read back before a replica is written under it.
        let saved = Zeroizing::new(
            entry
                .get_secret()
                .map_err(|error| KeyError::Keyring(error.to_string()))?,
        );
        if saved.as_slice() != key.as_ref() {
            return Err(KeyError::Keyring("the key was not kept".into()));
        }
        Ok(key)
    }

    /// Deletes the key of the replica at `replica`, once the replica is
    /// gone for good.
    pub fn forget(&self, replica: &Path) -> Result<(), KeyError> {
        self.forget_identity(&Self::identity(replica)?)
    }

    /// The keyring name of the key of the replica at `replica`, read while
    /// its folder still exists, so the key can be deleted after the folder
    /// (step 5.7); `None` without the folder, which no key was made for.
    pub fn identity_of(replica: &Path) -> Option<String> {
        let folder = replica.parent()?.canonicalize().ok()?;
        let digest = Sha256::digest(folder.as_os_str().as_encoded_bytes());
        Some(format!("replica-{}", crate::settings::hex(&digest)))
    }

    /// Deletes the key named `identity` ([`Self::identity_of`]).
    pub fn forget_identity(&self, identity: &str) -> Result<(), KeyError> {
        let entry = self
            .store
            .build(KEYRING_SERVICE, identity, None)
            .map_err(|error| KeyError::Keyring(error.to_string()))?;
        match entry.delete_credential() {
            Ok(()) | Err(keyring_core::Error::NoEntry) => Ok(()),
            Err(error) => Err(KeyError::Keyring(error.to_string())),
        }
    }

    /// Whether a key named `identity` is kept (tests).
    #[cfg(test)]
    pub fn holds(&self, identity: &str) -> bool {
        self.store
            .build(KEYRING_SERVICE, identity, None)
            .is_ok_and(|entry| entry.get_secret().is_ok())
    }
}

/// How many bytes the replica of the account whose folders are `dirs`
/// takes on this computer: the file, its SQLite side files, and a
/// download or install under way (Settings > Storage, step 5.7).
pub fn footprint(dirs: &AccountDirs) -> u64 {
    let file = path(dirs);
    let mut files: Vec<PathBuf> = ["-wal", "-shm", "-journal"]
        .iter()
        .map(|suffix| {
            let mut side = file.as_os_str().to_owned();
            side.push(suffix);
            PathBuf::from(side)
        })
        .collect();
    files.extend(replica::staging_files(&file));
    files.push(file);
    files
        .iter()
        .filter_map(|file| std::fs::metadata(file).ok())
        .filter(std::fs::Metadata::is_file)
        .map(|metadata| metadata.len())
        .sum()
}

/// One change, whole.
pub struct Change {
    pub seq: u64,
    pub epoch: String,
    pub changeset: Vec<u8>,
}

impl std::fmt::Debug for Change {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Change")
            .field("seq", &self.seq)
            .field("len", &self.changeset.len())
            .finish_non_exhaustive()
    }
}

/// A snapshot downloaded and ready to install.
pub struct Downloaded {
    pub file: PathBuf,
    pub key: Zeroizing<[u8; 32]>,
    pub seq: u64,
    pub epoch: String,
}

impl std::fmt::Debug for Downloaded {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Downloaded")
            .field("seq", &self.seq)
            .finish_non_exhaustive()
    }
}

/// A query for the replica to answer, in the window's language.
pub struct Query {
    pub command: crate::backend::Command,
    pub locale: crate::i18n::Locale,
}

impl std::fmt::Debug for Query {
    // A query carries chats, ids and search terms: named, never printed.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            formatter,
            "Query({})",
            crate::remote::classify::command_name(&self.command)
        )
    }
}

/// What the replica's thread is asked to do.
#[derive(Debug)]
pub enum Job {
    /// Apply these changes, in order.
    Apply(Vec<Change>),
    /// Make the snapshot the replica.
    Install(Downloaded),
    /// Answer a query of the window's.
    Query(Box<Query>),
}

/// Where the replica stands: the change it reflects and its schema epoch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Position {
    pub applied: u64,
    pub epoch: String,
    /// Whether it may answer the window's queries: the server's worker has
    /// confirmed which chats are locked (`chat_privacy_ready_v1`). Until
    /// then the server withholds private content, and answers the queries
    /// itself.
    pub answers: bool,
}

/// The archive's mark of a confirmed lock state, which the worker writes.
const PRIVACY_READY: &str = "chat_privacy_ready_v1";

/// Why a change was not applied, as the connection acts on it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Failure {
    /// The change does not follow the replica's.
    Order,
    /// The change has another schema.
    Epoch,
    /// The replica's rows differ from the server's, or its file failed.
    Diverged,
}

/// What the replica's thread did.
#[derive(Debug)]
pub enum Done {
    /// The replica opened (`Some`), or there is none yet (`None`).
    Opened(Option<Position>),
    /// The key could not be had: the account keeps no replica for now.
    Unavailable,
    /// Every change was applied.
    Applied(Position),
    /// The changes up to `position` were applied, then one failed; nothing
    /// of it changed.
    ApplyFailed {
        position: Option<Position>,
        failure: Failure,
    },
    /// The snapshot is the replica now.
    Installed(Position),
    /// The snapshot was not installed; the replica is as it was.
    InstallFailed(Option<Position>),
    /// A query's answer: the events the worker would emit, in order, with
    /// no paths in them (the connection fills in this computer's files).
    Answered(Vec<crate::backend::Event>),
    /// A query the replica could not answer; the server answers it.
    Unanswered(Box<Query>),
}

/// The thread that owns one account's replica. Dropping it ends the thread
/// once its jobs are done.
pub struct ReplicaThread {
    jobs: std::sync::mpsc::Sender<Job>,
}

impl std::fmt::Debug for ReplicaThread {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("ReplicaThread")
            .finish_non_exhaustive()
    }
}

impl ReplicaThread {
    /// Starts the thread of the replica at `path`: it removes what an
    /// install or download cut short left, opens the replica with its key
    /// from `keys`, and says how it stands through `done`, tagged `tag`.
    pub fn start<T: Clone + Send + 'static>(
        path: PathBuf,
        keys: ReplicaKeys,
        tag: T,
        done: mpsc::UnboundedSender<(T, Done)>,
    ) -> Self {
        Self::start_holding(path, keys, tag, done, std::sync::mpsc::channel().0)
    }

    /// As [`Self::start`]; the thread holds `closed` until it ends, so
    /// whoever has its receiver can wait for the file to be let go (step
    /// 5.7: an account's files are deleted only after).
    pub fn start_holding<T: Clone + Send + 'static>(
        path: PathBuf,
        keys: ReplicaKeys,
        tag: T,
        done: mpsc::UnboundedSender<(T, Done)>,
        closed: std::sync::mpsc::Sender<()>,
    ) -> Self {
        let (jobs, inbox) = std::sync::mpsc::channel();
        let spawned = std::thread::Builder::new()
            .name("zapfast-replica".into())
            .spawn(move || {
                run(path, keys, inbox, |result| {
                    let _ = done.send((tag.clone(), result));
                });
                drop(closed);
            });
        if let Err(error) = spawned {
            log::error!("replica: its thread did not start: {}", error.kind());
        }
        Self { jobs }
    }

    /// Hands the thread a job; ignored once it ended.
    pub fn send(&self, job: Job) {
        let _ = self.jobs.send(job);
    }
}

fn position(replica: &Replica) -> Position {
    Position {
        applied: replica.applied(),
        epoch: replica.epoch().to_owned(),
        answers: replica
            .archive()
            .meta(PRIVACY_READY)
            .ok()
            .flatten()
            .as_deref()
            == Some("complete"),
    }
}

/// Whether `job` is a search, which a newer search replaces.
fn is_search(job: &Job) -> bool {
    matches!(job, Job::Query(query) if matches!(query.command, crate::backend::Command::SearchMessages { .. }))
}

/// Answers `query` from `replica`, or hands it back when there is none.
fn answer(replica: Option<&Replica>, query: Box<Query>) -> Done {
    let Some(replica) = replica else {
        return Done::Unanswered(query);
    };
    let Query { command, locale } = *query;
    let lens = crate::backend::queries::ArchiveLens::load(replica.archive(), locale);
    // The account's state while its server is out of reach (step 5.6):
    // what the archive holds of it, as the server's would start.
    if let crate::backend::Command::ReplayState = command {
        return Done::Answered(vec![crate::backend::Event::StateReplay(
            crate::backend::queries::startup(replica.archive(), &lens),
        )]);
    }
    match crate::backend::queries::answer(replica.archive(), &lens, command) {
        Ok(events) => Done::Answered(events),
        Err(command) => Done::Unanswered(Box::new(Query {
            command: *command,
            locale,
        })),
    }
}

/// Opens the replica at `path`, deleting one that cannot be read.
fn open(path: &Path, key: &[u8; 32]) -> Option<Replica> {
    match Replica::open(path, key) {
        Ok(replica) => replica,
        Err(error) => {
            log::warn!("replica: unreadable, made again from the server: {error}");
            if let Err(error) = replica::discard(path) {
                log::warn!("replica: could not be deleted: {}", error.kind());
            }
            None
        }
    }
}

fn run(
    path: PathBuf,
    keys: ReplicaKeys,
    jobs: std::sync::mpsc::Receiver<Job>,
    done: impl Fn(Done),
) {
    if let Err(error) = replica::clean_staging(&path) {
        log::warn!("replica: staging files left: {}", error.kind());
    }
    let key = match keys.key(&path) {
        Ok(key) => key,
        Err(error) => {
            log::warn!("replica: no key, so no replica for now: {error}");
            done(Done::Unavailable);
            return;
        }
    };
    let mut replica = open(&path, &key);
    if let Some(replica) = &replica {
        log::info!("replica: opened at change {}", replica.applied());
    }
    done(Done::Opened(replica.as_ref().map(position)));
    let mut waiting: std::collections::VecDeque<Job> = std::collections::VecDeque::new();
    while let Some(job) = waiting.pop_front().or_else(|| jobs.recv().ok()) {
        if is_search(&job) {
            // A search waits behind nothing newer of its own kind.
            waiting.extend(jobs.try_iter());
            if waiting.iter().any(is_search) {
                continue;
            }
        }
        match job {
            Job::Query(query) => done(answer(replica.as_ref(), query)),
            Job::Apply(changes) => {
                let Some(open) = replica.as_mut() else {
                    done(Done::ApplyFailed {
                        position: None,
                        failure: Failure::Order,
                    });
                    continue;
                };
                let count = changes.len();
                let bytes: usize = changes.iter().map(|change| change.changeset.len()).sum();
                let mut failed = None;
                for change in changes {
                    if let Err(error) = open.apply(change.seq, &change.epoch, &change.changeset) {
                        log::warn!("replica: change {} not applied: {error}", change.seq);
                        failed = Some(match error {
                            replica::ApplyError::Order { .. } => Failure::Order,
                            replica::ApplyError::Epoch => Failure::Epoch,
                            replica::ApplyError::Conflict | replica::ApplyError::Database(_) => {
                                Failure::Diverged
                            }
                        });
                        break;
                    }
                }
                match failed {
                    None => {
                        log::debug!(
                            "replica: {count} changes applied, {} KiB, now at {}",
                            bytes / 1024,
                            open.applied()
                        );
                        done(Done::Applied(position(open)));
                    }
                    Some(failure) => done(Done::ApplyFailed {
                        position: Some(position(open)),
                        failure,
                    }),
                }
            }
            Job::Install(downloaded) => {
                let expected = Expected {
                    seq: downloaded.seq,
                    epoch: &downloaded.epoch,
                };
                let installed = Replica::install(
                    &path,
                    &downloaded.file,
                    &downloaded.key,
                    &key,
                    expected,
                    replica.take(),
                );
                match installed {
                    Ok(installed) => {
                        log::info!(
                            "replica: snapshot installed at change {}",
                            installed.applied()
                        );
                        let at = position(&installed);
                        replica = Some(installed);
                        done(Done::Installed(at));
                    }
                    Err(error) => {
                        log::warn!("replica: snapshot not installed: {error}");
                        replica = open(&path, &key);
                        done(Done::InstallFailed(replica.as_ref().map(position)));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_replica_has_its_own_key_and_a_lost_key_discards_the_replica() {
        let root = crate::archive::replicated::scratch();
        let keys = ReplicaKeys::memory();
        let first = root.path().join("accounts/1/replica.db");
        let second = root.path().join("accounts/2/replica.db");
        let key = keys.key(&first).unwrap();
        assert_eq!(*key, *keys.key(&first).unwrap(), "the same key again");
        assert_ne!(*key, *keys.key(&second).unwrap(), "another account's key");
        assert!(
            ReplicaKeys::identity(&first)
                .unwrap()
                .starts_with("replica-"),
            "never an archive key's name"
        );

        std::fs::write(&first, b"a replica under the lost key").unwrap();
        keys.forget(&first).unwrap();
        let again = keys.key(&first).unwrap();
        assert_ne!(*again, *key);
        assert!(!first.exists(), "a replica without its key is deleted");
    }

    /// Searches waiting behind one another are answered once, for the
    /// newest; other queries are each answered, in order. Without a replica
    /// each comes back for the server to answer.
    #[test]
    fn of_searches_waiting_only_the_newest_is_answered() {
        use crate::backend::Command;
        let root = crate::archive::replicated::scratch();
        let path = root.path().join("accounts/1/replica.db");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let (jobs, inbox) = std::sync::mpsc::channel();
        let query = |command| {
            Job::Query(Box::new(Query {
                command,
                locale: crate::i18n::Locale::default(),
            }))
        };
        for command in [
            Command::SearchMessages {
                query: "first".into(),
            },
            Command::LoadStarred,
            Command::SearchMessages {
                query: "second".into(),
            },
            Command::SearchMessages {
                query: "third".into(),
            },
            Command::LoadCallLog,
        ] {
            jobs.send(query(command)).unwrap();
        }
        drop(jobs);
        let results = std::sync::Mutex::new(Vec::new());
        run(path, ReplicaKeys::memory(), inbox, |done| {
            results.lock().unwrap().push(done)
        });
        let asked: Vec<String> = results
            .into_inner()
            .unwrap()
            .into_iter()
            .filter_map(|done| match done {
                Done::Opened(None) => None,
                Done::Unanswered(query) => Some(match query.command {
                    Command::SearchMessages { query } => query,
                    other => crate::remote::classify::command_name(&other).to_owned(),
                }),
                other => panic!("unexpected {other:?}"),
            })
            .collect();
        assert_eq!(asked, ["LoadStarred", "third", "LoadCallLog"]);
    }
}
