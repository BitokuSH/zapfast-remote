//! The hub's side of the replicas (ADR-007, Phase 5 steps 5.3 and 5.4).
//!
//! The hub answers a client's replica requests itself; no worker sees them.
//! Reading the change log and making a snapshot both open the account's
//! archive on a connection of their own ([`Feed`], [`feed::snapshot`]), on
//! a blocking thread, so neither the hub's task nor the worker waits for
//! them; their answers come back as [`Done`] inputs. One reader per
//! account is kept between requests.
//!
//! A snapshot file is the asking device's ([`Snapshots`]): its transport
//! key goes into the reply and is forgotten, its file streams like any blob
//! from the offset the client asks, and it is deleted once released,
//! unused, or its account removed.
//!
//! Each time an account's change clock moves on, the hub announces the
//! newest change to every connection ([`Changed`]), so clients pull what
//! they lack even when no notice follows the change. Logs name accounts,
//! connections and snapshots by number, with counts and sizes only.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Instant;

use zeroize::Zeroizing;

use super::{Cancellable, ConnectionId, Hub, Input, Route, Slot};
use crate::archive::feed::{self, Feed};
use crate::model::AccountId;
use crate::remote::server::blobs::{self, MAX_FETCHES};
use crate::remote::server::snapshots::{self, SNAPSHOT_EXPIRY, Snapshots};
use crate::remote::wire::{
    CHANGES_BUDGET, ChangeBatch, ChangePiece, ChangeSeq, Changed, DeviceId, Frame, RemoteAccountId,
    ReplicaRequest, ReplyBody, RequestFailure, Secret, SnapshotId, SnapshotReady,
};

/// How many reads of a change log one connection may have under way: a
/// desktop has one for each account. Each waits on a thread of its own.
pub(super) const MAX_READS: usize = super::MAX_ACCOUNTS;

/// What the hub keeps for the replicas.
pub(super) struct Replication {
    snapshots: Snapshots,
    /// Each account's reader of its change log, opened at its first use.
    feeds: HashMap<AccountId, Arc<Mutex<Option<Feed>>>>,
    /// The newest change announced for each account.
    announced: HashMap<AccountId, u64>,
    /// Each connection's reads under way.
    reads: HashMap<ConnectionId, usize>,
}

impl Replication {
    /// The replicas' state, with the snapshots in `dir`, emptied.
    pub(super) fn open(dir: &std::path::Path) -> std::io::Result<Self> {
        Ok(Self {
            snapshots: Snapshots::open(dir)?,
            feeds: HashMap::new(),
            announced: HashMap::new(),
            reads: HashMap::new(),
        })
    }
}

/// Blocking work for a replica, finished.
pub(super) enum Done {
    Changes {
        route: Route,
        result: Result<ChangeBatch, RequestFailure>,
    },
    Snapshot {
        route: Route,
        id: SnapshotId,
        result: Result<feed::Snapshot, RequestFailure>,
        key: Zeroizing<[u8; 32]>,
    },
}

fn batch(changes: feed::Changes) -> ChangeBatch {
    ChangeBatch {
        pieces: changes
            .pieces
            .into_iter()
            .map(|piece| ChangePiece {
                seq: ChangeSeq(piece.seq),
                epoch: piece.epoch,
                total: piece.total,
                offset: piece.offset,
                bytes: piece.bytes,
            })
            .collect(),
        last: ChangeSeq(changes.last),
        must_snapshot: changes.must_snapshot,
    }
}

/// Deletes snapshot files off the hub's task.
fn remove_files(paths: Vec<std::path::PathBuf>) {
    if paths.is_empty() {
        return;
    }
    tokio::task::spawn_blocking(move || {
        for path in paths {
            snapshots::remove(&path);
        }
    });
}

impl Hub {
    /// The account a replica request names, if it is one whose changes are
    /// captured.
    fn replica_slot(&self, account: Option<RemoteAccountId>) -> Result<&Slot, RequestFailure> {
        let remote = account.ok_or(RequestFailure::WrongScope)?;
        let id = AccountId::parse(&remote.0).ok_or(RequestFailure::UnknownAccount)?;
        let slot = self
            .accounts
            .get(&id)
            .filter(|slot| !slot.removing)
            .ok_or(RequestFailure::UnknownAccount)?;
        if slot.changes.is_none() {
            return Err(RequestFailure::Unsupported);
        }
        Ok(slot)
    }

    /// Answers a request about a client's replica.
    pub(super) fn replica_request(
        &mut self,
        route: Route,
        account: Option<RemoteAccountId>,
        request: ReplicaRequest,
    ) {
        let device = self
            .connections
            .get(&route.connection)
            .map(|link| link.device.clone());
        let Some(device) = device else {
            return;
        };
        let (id, dirs) = match self.replica_slot(account) {
            Ok(slot) => (slot.id.clone(), slot.dirs.clone()),
            Err(failure) => {
                if !matches!(request, ReplicaRequest::Release { .. }) {
                    self.reply(route, ReplyBody::Failed(failure));
                }
                return;
            }
        };
        let engine = self.engine.clone();
        let inputs = self.inputs.clone();
        match request {
            ReplicaRequest::Changes { after, offset } => {
                let reads = self.replication.reads.entry(route.connection).or_default();
                if *reads >= MAX_READS {
                    self.reply(route, ReplyBody::Failed(RequestFailure::Busy));
                    return;
                }
                *reads += 1;
                let feed = self
                    .replication
                    .feeds
                    .entry(id.clone())
                    .or_default()
                    .clone();
                tokio::task::spawn_blocking(move || {
                    let mut guard = feed.lock().unwrap_or_else(PoisonError::into_inner);
                    let read = (|| {
                        if guard.is_none() {
                            let key = engine.archive_key(&dirs)?;
                            *guard = Some(Feed::open_with_key(&dirs.archive_db(), &key)?);
                        }
                        let feed = guard.as_mut().expect("opened above");
                        feed.changes(after.0, offset, CHANGES_BUDGET)
                    })();
                    let result = read.map(batch).map_err(|error| {
                        log::warn!("account {id}: the change log could not be read: {error}");
                        // Opened again at the next request.
                        *guard = None;
                        RequestFailure::Unsupported
                    });
                    drop(guard);
                    let _ = inputs.blocking_send(Input::Replica(Done::Changes { route, result }));
                });
            }
            ReplicaRequest::Snapshot => {
                let reserved = self
                    .replication
                    .snapshots
                    .reserve(&id, &device, Instant::now());
                let (snapshot, path, replaced) = match reserved {
                    Ok(reserved) => reserved,
                    Err(failure) => {
                        log::info!(
                            "connection {}: a snapshot was refused: {failure:?}",
                            route.connection
                        );
                        self.reply(route, ReplyBody::Failed(failure));
                        return;
                    }
                };
                remove_files(replaced);
                log::info!(
                    "connection {}: snapshot {} of account {id} started",
                    route.connection,
                    snapshot.0
                );
                tokio::task::spawn_blocking(move || {
                    let mut key = Zeroizing::new([0; 32]);
                    let made = getrandom::fill(key.as_mut())
                        .map_err(|_| anyhow::anyhow!("no randomness for a transport key"))
                        .and_then(|()| {
                            let archive_key = engine.archive_key(&dirs)?;
                            feed::snapshot(&dirs.archive_db(), &archive_key, &path, &key)
                        });
                    let result = made.map_err(|error| {
                        log::warn!("account {id}: a snapshot failed: {error}");
                        RequestFailure::Storage
                    });
                    let _ = inputs.blocking_send(Input::Replica(Done::Snapshot {
                        route,
                        id: snapshot,
                        result,
                        key,
                    }));
                });
            }
            ReplicaRequest::Release { snapshot } => {
                if let Some(path) = self.replication.snapshots.release(snapshot, &device) {
                    log::debug!("snapshot {} released", snapshot.0);
                    remove_files(vec![path]);
                }
            }
        }
    }

    /// Answers a replica request whose blocking work is done.
    pub(super) fn replica_done(&mut self, done: Done) {
        match done {
            Done::Changes { route, result } => {
                if let Some(reads) = self.replication.reads.get_mut(&route.connection) {
                    *reads = reads.saturating_sub(1);
                    if *reads == 0 {
                        self.replication.reads.remove(&route.connection);
                    }
                }
                let body = match result {
                    Ok(batch) => ReplyBody::Changes(batch),
                    Err(failure) => ReplyBody::Failed(failure),
                };
                self.reply(route, body);
            }
            Done::Snapshot {
                route,
                id,
                result,
                key,
            } => match result {
                Ok(made) => {
                    // The key goes with the answer or not at all.
                    let there = self.connections.contains_key(&route.connection);
                    let gone = self
                        .replication
                        .snapshots
                        .finished(id, there, Instant::now());
                    if let Some(path) = gone {
                        log::debug!("snapshot {} is nobody's any more", id.0);
                        remove_files(vec![path]);
                        return;
                    }
                    let body = ReplyBody::SnapshotReady(SnapshotReady {
                        snapshot: id,
                        seq: ChangeSeq(made.seq),
                        epoch: made.epoch,
                        size: made.size,
                        key: Secret::new(crate::settings::hex(key.as_ref())),
                    });
                    self.reply(route, body);
                }
                Err(failure) => {
                    let gone = self
                        .replication
                        .snapshots
                        .finished(id, false, Instant::now());
                    remove_files(gone.into_iter().collect());
                    self.reply(route, ReplyBody::Failed(failure));
                }
            },
        }
    }

    /// Starts streaming snapshot `snapshot` from `offset` to the connection
    /// that asked, which must be the device it was made for.
    pub(super) fn fetch_snapshot(
        &mut self,
        route: Route,
        account: Option<RemoteAccountId>,
        snapshot: SnapshotId,
        offset: u64,
    ) -> Result<(), RequestFailure> {
        let id = self.replica_slot(account)?.id.clone();
        let Some(link) = self.connections.get(&route.connection) else {
            return Ok(());
        };
        let device = link.device.clone();
        let sink = link.blobs.clone();
        let path = self
            .replication
            .snapshots
            .path(snapshot, &id, &device, Instant::now())
            .ok_or(RequestFailure::UnknownBlob)?;
        let running = self
            .cancels
            .iter()
            .filter(|(known, _)| known.connection == route.connection)
            .flat_map(|(_, waiting)| waiting)
            .filter(|cancellable| matches!(cancellable, Cancellable::Fetch(_)))
            .count();
        if running >= MAX_FETCHES {
            return Err(RequestFailure::Busy);
        }
        let inputs = self.inputs.clone();
        let stall = self.blob_stall;
        let task = tokio::spawn(async move {
            let outcome = blobs::stream_own(route.request.0, path, offset, sink, stall).await;
            let _ = inputs.send(Input::Fetched { route, outcome }).await;
        });
        self.cancels
            .entry(route)
            .or_default()
            .push(Cancellable::Fetch(task.abort_handle()));
        log::debug!(
            "connection {}: fetching snapshot {} from {} KiB",
            route.connection,
            snapshot.0,
            offset / 1024
        );
        Ok(())
    }

    /// Has the hub look for events, and announce changes, each time an
    /// account's archive commits one.
    pub(super) fn listen_for_changes(&self, slot: &Slot) {
        if let Some(clock) = &slot.changes {
            let notify = self.notify.clone();
            clock.listen(move || notify.notify_one());
        }
    }

    /// Tells every connection of each account whose archive committed a
    /// change since the last announcement.
    pub(super) fn announce_changes(&mut self) {
        let mut frames = Vec::new();
        for slot in self.accounts.values() {
            let Some(last) = slot.changes.as_ref().and_then(|clock| clock.last()) else {
                continue;
            };
            let announced = self
                .replication
                .announced
                .entry(slot.id.clone())
                .or_default();
            if last > *announced {
                *announced = last;
                frames.push(Frame::Changed(Changed {
                    account: slot.remote.clone(),
                    last: ChangeSeq(last),
                }));
            }
        }
        for frame in frames {
            self.deliver_all(&frame);
        }
    }

    /// Deletes the snapshots no one fetched for their expiry.
    pub(super) fn expire_snapshots(&mut self) {
        let expired = self
            .replication
            .snapshots
            .expire(Instant::now(), SNAPSHOT_EXPIRY);
        if !expired.is_empty() {
            log::debug!("{} snapshots expired", expired.len());
            remove_files(expired);
        }
    }

    /// Deletes the snapshots of devices that were revoked.
    pub(super) fn forget_device_replicas(&mut self, devices: &[DeviceId]) {
        remove_files(self.replication.snapshots.forget_devices(devices));
    }

    /// Forgets an account's reader and snapshots as it is removed.
    pub(super) fn forget_replicas(&mut self, id: &AccountId) {
        self.replication.feeds.remove(id);
        self.replication.announced.remove(id);
        let gone = self.replication.snapshots.forget_account(id);
        remove_files(gone);
    }
}
