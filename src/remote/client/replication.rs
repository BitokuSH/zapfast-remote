//! Following each account's replica on the connection (ADR-007, Phase 5
//! steps 5.3 and 5.4).
//!
//! Each attached account with a replica has a [`Follower`]: its replica's
//! thread ([`ReplicaThread`]), where the replica stands, and what is in
//! flight. Changes are pulled ([`wire::ReplicaRequest`](crate::remote::wire::ReplicaRequest)):
//! once per connection, whenever the server announces a newer change
//! ([`Changed`](crate::remote::wire::Changed)) or a notice names one the
//! replica lacks, and again while a reply leaves it behind. A reply's whole
//! changes go to the thread in order; a large change comes in pieces and
//! is asked for again from the byte it reached, also after a reconnect.
//!
//! A gap in the numbers, a marker, a change that fails to apply (a
//! conflict, or a schema epoch unlike the replica's), the server saying the
//! log cannot bring the replica up to date, or no replica at all, each
//! lead to a snapshot: asked for, downloaded into a staging file beside the
//! replica (resumed from the byte it reached after a reconnect, while the
//! server keeps the file), installed by the thread, then released. Until
//! the install has verified the new file, the old replica is untouched.
//!
//! Notices wait for their change: one that names a change the replica has
//! not applied is held, with every notice after it so their order stays,
//! until the replica reaches it ("at least this": the hub may tag a notice
//! with the change before the one its turn is still writing). A replica
//! that does not get there within [`Timing::replica_hold`](super::Timing)
//! lets them go anyway; if it made no progress at all meanwhile it is
//! stuck, and it takes a snapshot. While there is no replica to wait for
//! (none yet, a snapshot under way, no key, or a server that keeps no log)
//! notices pass at once. A call's state never waits, and passes the notices
//! that do: it rings, is answered and ends at once. Its entry in the
//! history (`CallLog`) waits like any other notice.
//!
//! Queries (step 5.5) go to the replica's thread once it is ready
//! ([`Replication::answers`]): installed, and its server having confirmed
//! which chats are locked. Ready means installed, not caught up: a page
//! read a change or two behind is followed by the notices of the changes
//! after it, which wait for the replica as every notice does, so the window
//! ends where the server is. Until then, and for an account whose replica
//! cannot be kept, the server answers them as before.
//!
//! As with fetches, this module decides and the connection sends: each step
//! returns [`Step`]s. Logs name accounts by the server's number, with
//! counts and sizes only.

use std::collections::{HashMap, VecDeque};
use std::io::Write;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use tokio::sync::mpsc;
use zeroize::Zeroizing;

use crate::archive::replica::staging_files;
use crate::remote::codec::BlobChunk;
use crate::remote::replica::{Change, Done, Downloaded, Job, Position, ReplicaKeys, ReplicaThread};
use crate::remote::wire::{
    BlobRequest, Broadcast, Cancel, ChangeBatch, ChangeSeq, Frame, RemoteAccountId, ReplicaRequest,
    ReplyBody, Request, RequestBody, RequestFailure, RequestId, SnapshotId, SnapshotReady,
};

/// The largest change taken in pieces; a larger one is cheaper as a
/// snapshot.
pub(super) const MAX_CHANGE: u64 = 256 * 1024 * 1024;
/// The first wait after a failed snapshot or a busy server.
const RETRY_MIN: Duration = Duration::from_secs(1);
/// The longest wait between tries.
const RETRY_MAX: Duration = Duration::from_secs(60);

/// What the connection does after a step.
#[derive(Debug)]
pub(super) enum Step {
    /// Send this frame.
    Frame(Frame),
    /// Hand this notice on to the account, as it arrived.
    Deliver(RemoteAccountId, Broadcast),
    /// The replica answered a query with these events.
    Answered(RemoteAccountId, Vec<crate::backend::Event>),
    /// The replica could not answer this query: send it to the server.
    Ask(RemoteAccountId, crate::backend::Command),
}

/// Which follower a thread's answer is for.
pub(super) type Tag = (RemoteAccountId, u64);

/// What is in flight for a replica.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Phase {
    Idle,
    /// Asked for changes.
    Pulling(RequestId),
    /// Its thread applies changes.
    Applying,
    /// Asked for a snapshot.
    Asking(RequestId),
    /// Fetching the snapshot's file.
    Fetching(RequestId),
    /// Its thread installs the snapshot.
    Installing,
}

/// A change arriving in pieces.
struct Partial {
    seq: u64,
    epoch: String,
    total: u64,
    bytes: Vec<u8>,
}

/// A snapshot being downloaded.
struct Download {
    snapshot: SnapshotId,
    seq: u64,
    epoch: String,
    size: u64,
    key: Zeroizing<[u8; 32]>,
    path: PathBuf,
    file: Option<std::fs::File>,
    written: u64,
}

/// One account's replica as the connection follows it.
struct Follower {
    sink: u64,
    thread: ReplicaThread,
    path: PathBuf,
    /// Its thread said how the replica stands.
    opened: bool,
    /// No key: no replica while this account is attached.
    off: bool,
    /// The server keeps no change log for the account: nothing more is
    /// asked on this connection.
    unsupported: bool,
    position: Option<Position>,
    phase: Phase,
    /// A batch of changes arrived on this connection.
    pulled: bool,
    want_pull: bool,
    need_snapshot: bool,
    server_last: u64,
    partial: Option<Partial>,
    download: Option<Download>,
    /// Notices waiting for their change, with it.
    held: VecDeque<(u64, Broadcast)>,
    held_since: Option<Instant>,
    /// When data last arrived or was applied.
    progress: Instant,
    failures: u32,
    retry_at: Option<Instant>,
}

impl Follower {
    fn applied(&self) -> u64 {
        self.position
            .as_ref()
            .map_or(0, |position| position.applied)
    }

    fn snapshotting(&self) -> bool {
        self.need_snapshot
            || self.position.is_none()
            || self.download.is_some()
            || matches!(
                self.phase,
                Phase::Asking(_) | Phase::Fetching(_) | Phase::Installing
            )
    }

    /// Whether this replica answers queries.
    fn answers(&self) -> bool {
        self.opened
            && !self.off
            && !self.unsupported
            && self
                .position
                .as_ref()
                .is_some_and(|position| position.answers)
    }

    /// Whether notices wait for this replica.
    fn following(&self) -> bool {
        self.opened && !self.off && !self.unsupported && !self.snapshotting()
    }

    fn request(&self) -> Option<RequestId> {
        match self.phase {
            Phase::Pulling(id) | Phase::Asking(id) | Phase::Fetching(id) => Some(id),
            Phase::Idle | Phase::Applying | Phase::Installing => None,
        }
    }

    fn back_off(&mut self, now: Instant) {
        self.failures = self.failures.saturating_add(1);
        let wait = RETRY_MIN
            .saturating_mul(1 << self.failures.min(6))
            .min(RETRY_MAX);
        self.retry_at = Some(now + wait);
    }

    /// Drops the download and its file.
    fn drop_download(&mut self) {
        if let Some(download) = self.download.take() {
            drop(download.file);
            let _ = std::fs::remove_file(&download.path);
        }
    }
}

/// Every followed replica of the connection's accounts.
pub(super) struct Replication {
    followers: HashMap<RemoteAccountId, Follower>,
    done: mpsc::UnboundedSender<(Tag, Done)>,
    hold: Duration,
    online: bool,
}

fn request(id: RequestId, account: &RemoteAccountId, body: RequestBody) -> Step {
    Step::Frame(Frame::Request(Request {
        id,
        account: Some(account.clone()),
        body,
    }))
}

fn next_id(next_request: &mut u64) -> RequestId {
    let id = RequestId(*next_request);
    *next_request += 1;
    id
}

fn parse_key(hex: &str) -> Option<Zeroizing<[u8; 32]>> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut key = Zeroizing::new([0; 32]);
    for (index, byte) in key.iter_mut().enumerate() {
        *byte = u8::from_str_radix(&hex[index * 2..index * 2 + 2], 16).ok()?;
    }
    Some(key)
}

impl Replication {
    /// Followers that hear their threads through `done` and hold notices
    /// at most `hold`.
    pub(super) fn new(done: mpsc::UnboundedSender<(Tag, Done)>, hold: Duration) -> Self {
        Self {
            followers: HashMap::new(),
            done,
            hold,
            online: false,
        }
    }

    /// Follows the replica at `path` of `account`, attached as `sink`. Its
    /// thread holds `closed` until it ends.
    pub(super) fn register(
        &mut self,
        account: RemoteAccountId,
        sink: u64,
        path: PathBuf,
        keys: ReplicaKeys,
        closed: std::sync::mpsc::Sender<()>,
    ) {
        let thread = ReplicaThread::start_holding(
            path.clone(),
            keys,
            (account.clone(), sink),
            self.done.clone(),
            closed,
        );
        self.followers.insert(
            account,
            Follower {
                sink,
                thread,
                path,
                opened: false,
                off: false,
                unsupported: false,
                position: None,
                phase: Phase::Idle,
                pulled: false,
                want_pull: true,
                need_snapshot: false,
                server_last: 0,
                partial: None,
                download: None,
                held: VecDeque::new(),
                held_since: None,
                progress: Instant::now(),
                failures: 0,
                retry_at: None,
            },
        );
    }

    /// Stops following `account`'s replica if `sink` is the one attached.
    pub(super) fn unregister(&mut self, account: &RemoteAccountId, sink: u64) {
        if self
            .followers
            .get(account)
            .is_some_and(|follower| follower.sink == sink)
            && let Some(mut follower) = self.followers.remove(account)
        {
            follower.drop_download();
        }
    }

    /// Whether `account`'s replica answers its queries now.
    pub(super) fn answers(&self, account: &RemoteAccountId) -> bool {
        self.followers.get(account).is_some_and(Follower::answers)
    }

    /// Whether a connection is up.
    pub(super) fn is_online(&self) -> bool {
        self.online
    }

    /// Whether `account`'s replica has caught up with its server on this
    /// connection (step 5.6): it asked for changes at least once, applied
    /// every one up to the newest the server named, and holds no notice
    /// back. A replica the notices do not wait for (none, none yet, a
    /// snapshot under way, no key, no log on the server) is caught up as
    /// far as the window is concerned: the server answers for it.
    pub(super) fn caught_up(&self, account: &RemoteAccountId) -> bool {
        let Some(follower) = self.followers.get(account) else {
            return true;
        };
        if !follower.following() {
            return true;
        }
        follower.pulled
            && follower.phase == Phase::Idle
            && follower.partial.is_none()
            && follower.held.is_empty()
            && follower.applied() >= follower.server_last
    }

    /// Hands `account`'s replica a query; its answer comes back as a
    /// [`Step::Answered`], after whatever the thread was handed before.
    pub(super) fn query(&self, account: &RemoteAccountId, query: crate::remote::replica::Query) {
        if let Some(follower) = self.followers.get(account) {
            follower.thread.send(Job::Query(Box::new(query)));
        }
    }

    /// A connection is up: every replica asks what it lacks.
    pub(super) fn connected(&mut self, next_request: &mut u64) -> Vec<Step> {
        self.online = true;
        let accounts: Vec<RemoteAccountId> = self.followers.keys().cloned().collect();
        let mut steps = Vec::new();
        for account in accounts {
            if let Some(follower) = self.followers.get_mut(&account) {
                follower.unsupported = false;
                // A server restored from a backup has not got as far as the
                // last connection said, and is not to be asked for it.
                follower.server_last = 0;
                follower.want_pull = true;
                follower.pulled = false;
            }
            steps.extend(self.kick(&account, next_request));
        }
        steps
    }

    /// The connection is gone: requests in flight are forgotten (a
    /// download and a change in pieces resume from where they stopped),
    /// and held notices go on, since nothing more will come for them.
    pub(super) fn lost(&mut self) -> Vec<Step> {
        self.online = false;
        let mut steps = Vec::new();
        for (account, follower) in &mut self.followers {
            if follower.request().is_some() {
                follower.phase = Phase::Idle;
            }
            follower.held_since = None;
            steps.extend(
                follower
                    .held
                    .drain(..)
                    .map(|(_, body)| Step::Deliver(account.clone(), body)),
            );
        }
        steps
    }

    /// A notice for `account`, which follows change `after`: held while
    /// the replica lacks it, else handed on.
    pub(super) fn notice(
        &mut self,
        account: RemoteAccountId,
        after: Option<ChangeSeq>,
        body: Broadcast,
        next_request: &mut u64,
    ) -> Vec<Step> {
        let Some(follower) = self.followers.get_mut(&account) else {
            return vec![Step::Deliver(account, body)];
        };
        if !follower.following() {
            return vec![Step::Deliver(account, body)];
        }
        let tag = after.map_or(0, |seq| seq.0);
        // A call rings, is answered and ends when it does, not when the
        // replica gets there. Calls stay in order among themselves, since
        // none is ever held; the replica is still sent after the change.
        if matches!(body, Broadcast::Call(_) | Broadcast::PhoneOnlyCall(_)) {
            if tag > follower.applied() {
                follower.want_pull = true;
                follower.server_last = follower.server_last.max(tag);
            }
            let mut steps = vec![Step::Deliver(account.clone(), body)];
            steps.extend(self.kick(&account, next_request));
            return steps;
        }
        if !follower.held.is_empty() {
            follower.held.push_back((tag, body));
            return Vec::new();
        }
        if tag <= follower.applied() {
            return vec![Step::Deliver(account, body)];
        }
        follower.held.push_back((tag, body));
        follower.held_since = Some(Instant::now());
        follower.want_pull = true;
        follower.server_last = follower.server_last.max(tag);
        self.kick(&account, next_request)
    }

    /// The server logged change `last` for `account`.
    pub(super) fn changed(
        &mut self,
        account: &RemoteAccountId,
        last: ChangeSeq,
        next_request: &mut u64,
    ) -> Vec<Step> {
        let Some(follower) = self.followers.get_mut(account) else {
            return Vec::new();
        };
        follower.server_last = follower.server_last.max(last.0);
        if last.0 > follower.applied() {
            follower.want_pull = true;
        }
        self.kick(account, next_request)
    }

    /// Takes the server's answer to request `id`, if it is a replica's.
    pub(super) fn reply(
        &mut self,
        id: RequestId,
        body: &ReplyBody,
        next_request: &mut u64,
    ) -> Option<Vec<Step>> {
        let account = self
            .followers
            .iter()
            .find(|(_, follower)| follower.request() == Some(id))
            .map(|(account, _)| account.clone())?;
        let follower = self.followers.get_mut(&account)?;
        let phase = follower.phase;
        follower.phase = Phase::Idle;
        let now = Instant::now();
        match (phase, body) {
            (Phase::Pulling(_), ReplyBody::Changes(batch)) => {
                return Some(self.changes(&account, batch, next_request));
            }
            (Phase::Asking(_), ReplyBody::SnapshotReady(ready)) => {
                self.ready(&account, ready);
            }
            (_, ReplyBody::Failed(failure)) => {
                log::debug!(
                    "remote account {}: a replica request failed: {failure:?}",
                    account.0
                );
                match failure {
                    RequestFailure::Unsupported => follower.unsupported = true,
                    RequestFailure::UnknownBlob | RequestFailure::BlobGone => {
                        // The snapshot expired: ask for a new one.
                        follower.drop_download();
                        follower.need_snapshot = true;
                        follower.back_off(now);
                    }
                    _ => follower.back_off(now),
                }
            }
            // A stream that ended without its last chunk: start it again.
            (Phase::Fetching(_), _) => {}
            (_, _) => follower.back_off(now),
        }
        let mut steps = self.release(&account);
        steps.extend(self.kick(&account, next_request));
        Some(steps)
    }

    /// A batch of changes arrived.
    fn changes(
        &mut self,
        account: &RemoteAccountId,
        batch: &ChangeBatch,
        next_request: &mut u64,
    ) -> Vec<Step> {
        let Some(follower) = self.followers.get_mut(account) else {
            return Vec::new();
        };
        follower.server_last = follower.server_last.max(batch.last.0);
        follower.want_pull = false;
        follower.pulled = true;
        follower.progress = Instant::now();
        if batch.must_snapshot {
            log::info!(
                "remote account {}: the server's log cannot bring the replica up to date",
                account.0
            );
            follower.partial = None;
            follower.need_snapshot = true;
        }
        let mut ready = Vec::new();
        for piece in &batch.pieces {
            if follower.need_snapshot {
                break;
            }
            let expected = follower.applied() + 1 + ready.len() as u64;
            let fits = match &follower.partial {
                Some(partial) => {
                    piece.seq.0 == partial.seq
                        && piece.offset == partial.bytes.len() as u64
                        && piece.total == Some(partial.total)
                }
                None => piece.seq.0 == expected && piece.offset == 0,
            };
            let Some(total) = piece.total.filter(|_| fits) else {
                log::info!(
                    "remote account {}: {} at change {}, taking a snapshot",
                    account.0,
                    if fits { "a marker" } else { "a gap" },
                    piece.seq.0
                );
                follower.partial = None;
                follower.need_snapshot = true;
                break;
            };
            if total > MAX_CHANGE {
                log::info!(
                    "remote account {}: change {} is too large, taking a snapshot",
                    account.0,
                    piece.seq.0
                );
                follower.partial = None;
                follower.need_snapshot = true;
                break;
            }
            let partial = follower.partial.get_or_insert_with(|| Partial {
                seq: piece.seq.0,
                epoch: piece.epoch.clone(),
                total,
                bytes: Vec::new(),
            });
            partial.bytes.extend_from_slice(&piece.bytes);
            if partial.bytes.len() as u64 > partial.total {
                follower.partial = None;
                follower.need_snapshot = true;
                break;
            }
            if partial.bytes.len() as u64 == partial.total
                && let Some(whole) = follower.partial.take()
            {
                ready.push(Change {
                    seq: whole.seq,
                    epoch: whole.epoch,
                    changeset: whole.bytes,
                });
            }
        }
        if !ready.is_empty() {
            follower.phase = Phase::Applying;
            follower.thread.send(Job::Apply(ready));
            return Vec::new();
        }
        let mut steps = self.release(account);
        steps.extend(self.kick(account, next_request));
        steps
    }

    /// A snapshot is ready on the server: its download starts.
    fn ready(&mut self, account: &RemoteAccountId, ready: &SnapshotReady) {
        let Some(follower) = self.followers.get_mut(account) else {
            return;
        };
        let now = Instant::now();
        let Some(key) = parse_key(ready.key.expose()) else {
            log::warn!(
                "remote account {}: a snapshot came with no usable key",
                account.0
            );
            follower.back_off(now);
            return;
        };
        follower.drop_download();
        let path = staging_files(&follower.path)[0].clone();
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let file = match options.open(&path) {
            Ok(file) => file,
            Err(error) => {
                log::warn!(
                    "remote account {}: the snapshot cannot be written: {}",
                    account.0,
                    error.kind()
                );
                follower.back_off(now);
                return;
            }
        };
        log::info!(
            "remote account {}: downloading a snapshot of {} KiB at change {}",
            account.0,
            ready.size / 1024,
            ready.seq.0
        );
        follower.progress = now;
        follower.download = Some(Download {
            snapshot: ready.snapshot,
            seq: ready.seq.0,
            epoch: ready.epoch.clone(),
            size: ready.size,
            key,
            path,
            file: Some(file),
            written: 0,
        });
    }

    /// Takes a blob chunk, if it is of a snapshot being downloaded.
    pub(super) fn chunk(&mut self, chunk: &BlobChunk) -> Option<Vec<Step>> {
        let (account, follower) = self.followers.iter_mut().find(
            |(_, follower)| matches!(follower.phase, Phase::Fetching(id) if id.0 == chunk.stream),
        )?;
        let account = account.clone();
        let now = Instant::now();
        let id = RequestId(chunk.stream);
        let download = follower.download.as_mut()?;
        let fits = chunk.offset == download.written
            && chunk.total == Some(download.size)
            && download.written + chunk.bytes.len() as u64 <= download.size;
        let written = fits
            && download
                .file
                .as_mut()
                .is_some_and(|file| file.write_all(&chunk.bytes).is_ok());
        if !written {
            log::warn!(
                "remote account {}: the snapshot's download broke off",
                account.0
            );
            follower.drop_download();
            follower.need_snapshot = true;
            follower.phase = Phase::Idle;
            follower.back_off(now);
            return Some(vec![Step::Frame(Frame::Cancel(Cancel { id }))]);
        }
        download.written += chunk.bytes.len() as u64;
        follower.progress = now;
        if download.written < download.size {
            return Some(Vec::new());
        }
        let synced = download
            .file
            .take()
            .is_some_and(|file| file.sync_all().is_ok());
        if !synced {
            follower.drop_download();
            follower.need_snapshot = true;
            follower.phase = Phase::Idle;
            follower.back_off(now);
            return Some(Vec::new());
        }
        follower.phase = Phase::Installing;
        follower.thread.send(Job::Install(Downloaded {
            file: download.path.clone(),
            key: download.key.clone(),
            seq: download.seq,
            epoch: download.epoch.clone(),
        }));
        Some(Vec::new())
    }

    /// What a replica's thread did.
    pub(super) fn done(&mut self, tag: Tag, done: Done, next_request: &mut u64) -> Vec<Step> {
        let (account, sink) = tag;
        let Some(follower) = self
            .followers
            .get_mut(&account)
            .filter(|follower| follower.sink == sink)
        else {
            return Vec::new();
        };
        let now = Instant::now();
        let mut steps = Vec::new();
        match done {
            Done::Answered(events) => return vec![Step::Answered(account, events)],
            Done::Unanswered(query) => return vec![Step::Ask(account, query.command)],
            Done::Opened(position) => {
                follower.opened = true;
                follower.need_snapshot = position.is_none();
                follower.position = position;
            }
            Done::Unavailable => {
                follower.opened = true;
                follower.off = true;
            }
            Done::Applied(position) => {
                follower.phase = Phase::Idle;
                follower.position = Some(position);
                follower.progress = now;
                follower.failures = 0;
            }
            Done::ApplyFailed { position, failure } => {
                log::info!(
                    "remote account {}: a change did not apply ({failure:?}), taking a snapshot",
                    account.0
                );
                follower.phase = Phase::Idle;
                if position.is_some() {
                    follower.position = position;
                }
                follower.partial = None;
                follower.need_snapshot = true;
            }
            Done::Installed(position) => {
                follower.phase = Phase::Idle;
                follower.position = Some(position);
                follower.need_snapshot = false;
                follower.failures = 0;
                follower.retry_at = None;
                follower.progress = now;
                follower.partial = None;
                // The server went on while the snapshot travelled.
                follower.want_pull = true;
                if let Some(download) = follower.download.take() {
                    let id = next_id(next_request);
                    steps.push(request(
                        id,
                        &account,
                        RequestBody::Replica(ReplicaRequest::Release {
                            snapshot: download.snapshot,
                        }),
                    ));
                }
            }
            Done::InstallFailed(position) => {
                follower.phase = Phase::Idle;
                follower.position = position;
                follower.need_snapshot = true;
                if let Some(download) = follower.download.take() {
                    let id = next_id(next_request);
                    steps.push(request(
                        id,
                        &account,
                        RequestBody::Replica(ReplicaRequest::Release {
                            snapshot: download.snapshot,
                        }),
                    ));
                }
                follower.back_off(now);
            }
        }
        steps.extend(self.release(&account));
        steps.extend(self.kick(&account, next_request));
        steps
    }

    /// Lets notices wait no longer than the hold allows, and retries what
    /// waited for its time.
    pub(super) fn tick(&mut self, next_request: &mut u64) -> Vec<Step> {
        let now = Instant::now();
        let accounts: Vec<RemoteAccountId> = self.followers.keys().cloned().collect();
        let mut steps = Vec::new();
        for account in accounts {
            let Some(follower) = self.followers.get_mut(&account) else {
                continue;
            };
            if let Some(since) = follower.held_since
                && now.saturating_duration_since(since) >= self.hold
            {
                log::info!(
                    "remote account {}: {} notices waited too long for the replica",
                    account.0,
                    follower.held.len()
                );
                if follower.progress < since && follower.phase == Phase::Idle {
                    // Nothing arrived or applied all that time: stuck.
                    follower.need_snapshot = true;
                }
                follower.held_since = None;
                steps.extend(
                    follower
                        .held
                        .drain(..)
                        .map(|(_, body)| Step::Deliver(account.clone(), body)),
                );
            }
            if follower.retry_at.is_some_and(|at| at <= now) {
                follower.retry_at = None;
            }
            steps.extend(self.kick(&account, next_request));
        }
        steps
    }

    /// Whether [`Self::tick`] has anything to do.
    pub(super) fn is_waiting(&self) -> bool {
        self.followers
            .values()
            .any(|follower| follower.held_since.is_some() || follower.retry_at.is_some())
    }

    /// Hands on the held notices whose change the replica reached, all of
    /// them once it no longer follows.
    fn release(&mut self, account: &RemoteAccountId) -> Vec<Step> {
        let Some(follower) = self.followers.get_mut(account) else {
            return Vec::new();
        };
        let following = follower.following();
        let applied = follower.applied();
        let mut steps = Vec::new();
        while let Some((tag, _)) = follower.held.front() {
            if following && *tag > applied {
                break;
            }
            if let Some((_, body)) = follower.held.pop_front() {
                steps.push(Step::Deliver(account.clone(), body));
            }
        }
        if follower.held.is_empty() {
            follower.held_since = None;
        }
        steps
    }

    /// Asks the server for what the replica lacks, when nothing is in
    /// flight.
    fn kick(&mut self, account: &RemoteAccountId, next_request: &mut u64) -> Vec<Step> {
        let online = self.online;
        let Some(follower) = self.followers.get_mut(account) else {
            return Vec::new();
        };
        if !online
            || !follower.opened
            || follower.off
            || follower.unsupported
            || follower.phase != Phase::Idle
            || follower.retry_at.is_some_and(|at| at > Instant::now())
        {
            return Vec::new();
        }
        if let Some(download) = &follower.download {
            let id = next_id(next_request);
            follower.phase = Phase::Fetching(id);
            return vec![request(
                id,
                account,
                RequestBody::Blob(BlobRequest::Snapshot {
                    snapshot: download.snapshot,
                    offset: download.written,
                }),
            )];
        }
        if follower.need_snapshot || follower.position.is_none() {
            let id = next_id(next_request);
            follower.phase = Phase::Asking(id);
            return vec![request(
                id,
                account,
                RequestBody::Replica(ReplicaRequest::Snapshot),
            )];
        }
        let applied = follower.applied();
        if follower.want_pull || applied < follower.server_last || follower.partial.is_some() {
            let id = next_id(next_request);
            follower.phase = Phase::Pulling(id);
            follower.want_pull = false;
            let offset = follower
                .partial
                .as_ref()
                .map_or(0, |partial| partial.bytes.len() as u64);
            return vec![request(
                id,
                account,
                RequestBody::Replica(ReplicaRequest::Changes {
                    after: ChangeSeq(applied),
                    offset,
                }),
            )];
        }
        Vec::new()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::CallPhase;
    use crate::remote::wire::{ChangePiece, SnapshotReady};

    const EPOCH: &str = "epoch-fixture";

    fn account() -> RemoteAccountId {
        RemoteAccountId("1".into())
    }

    /// A follower whose replica stands at `applied`; its thread's answers
    /// are the test's to give, so what the thread says is ignored.
    struct Harness {
        replication: Replication,
        next: u64,
        _done: mpsc::UnboundedReceiver<(Tag, Done)>,
        folder: tempfile::TempDir,
    }

    impl Harness {
        fn new(hold: Duration, applied: Option<u64>) -> (Self, Vec<Step>) {
            let folder = crate::archive::replicated::scratch();
            let (done, mut receiver) = mpsc::unbounded_channel();
            let mut replication = Replication::new(done, hold);
            replication.register(
                account(),
                1,
                folder.path().join("replica.db"),
                ReplicaKeys::memory(),
                std::sync::mpsc::channel().0,
            );
            // The thread has cleaned its staging files and opened nothing;
            // from here on its answers are the test's.
            assert!(matches!(
                receiver.blocking_recv(),
                Some((_, Done::Opened(None)))
            ));
            let mut harness = Self {
                replication,
                next: 1,
                _done: receiver,
                folder,
            };
            assert!(harness.connected().is_empty(), "nothing before it opened");
            let steps = harness.done(Done::Opened(applied.map(position)));
            (harness, steps)
        }

        fn connected(&mut self) -> Vec<Step> {
            self.replication.connected(&mut self.next)
        }

        fn done(&mut self, done: Done) -> Vec<Step> {
            self.replication.done((account(), 1), done, &mut self.next)
        }

        fn notice(&mut self, tag: u64, name: &str) -> Vec<Step> {
            self.replication.notice(
                account(),
                Some(ChangeSeq(tag)),
                notice(name),
                &mut self.next,
            )
        }

        fn reply(&mut self, id: RequestId, body: ReplyBody) -> Vec<Step> {
            self.replication
                .reply(id, &body, &mut self.next)
                .expect("a replica's request")
        }

        fn follower(&self) -> &Follower {
            &self.replication.followers[&account()]
        }
    }

    fn position(applied: u64) -> Position {
        Position {
            applied,
            epoch: EPOCH.into(),
            answers: true,
        }
    }

    fn notice(name: &str) -> Broadcast {
        Broadcast::Me {
            id: name.into(),
            lid: None,
            name: None,
            about: None,
        }
    }

    /// The notices handed on, by name.
    fn delivered(steps: &[Step]) -> Vec<String> {
        steps
            .iter()
            .filter_map(|step| match step {
                Step::Deliver(_, Broadcast::Me { id, .. }) => Some(id.clone()),
                _ => None,
            })
            .collect()
    }

    /// The one request among `steps`.
    #[track_caller]
    fn request(steps: &[Step]) -> (RequestId, RequestBody) {
        let requests: Vec<(RequestId, RequestBody)> = steps
            .iter()
            .filter_map(|step| match step {
                Step::Frame(Frame::Request(request)) => Some((request.id, request.body.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(requests.len(), 1, "one request: {steps:?}");
        requests.into_iter().next().unwrap()
    }

    #[track_caller]
    fn pulls_after(steps: &[Step], after: u64) -> RequestId {
        match request(steps) {
            (
                id,
                RequestBody::Replica(ReplicaRequest::Changes {
                    after: asked,
                    offset: 0,
                }),
            ) if asked.0 == after => id,
            other => panic!("not a pull after {after}: {other:?}"),
        }
    }

    #[track_caller]
    fn asks_for_a_snapshot(steps: &[Step]) -> RequestId {
        match request(steps) {
            (id, RequestBody::Replica(ReplicaRequest::Snapshot)) => id,
            other => panic!("not a snapshot: {other:?}"),
        }
    }

    fn piece(seq: u64, total: Option<u64>) -> ChangePiece {
        ChangePiece {
            seq: ChangeSeq(seq),
            epoch: EPOCH.into(),
            total,
            offset: 0,
            bytes: vec![0; total.unwrap_or(0).min(1024) as usize],
        }
    }

    fn batch(pieces: Vec<ChangePiece>, last: u64, must_snapshot: bool) -> ReplyBody {
        ReplyBody::Changes(ChangeBatch {
            pieces,
            last: ChangeSeq(last),
            must_snapshot,
        })
    }

    /// The window may send once the replica is where the server is: pulled
    /// on this connection, every change named applied (step 5.6).
    #[test]
    fn a_replica_is_caught_up_once_it_applied_the_servers_newest_change() {
        let (mut harness, steps) = Harness::new(Duration::from_secs(60), Some(5));
        let caught_up = |harness: &Harness| harness.replication.caught_up(&account());
        assert!(!caught_up(&harness), "nothing pulled yet");
        let pull = pulls_after(&steps, 5);
        assert!(
            harness
                .reply(pull, batch(vec![piece(6, Some(8))], 7, false))
                .is_empty()
        );
        assert!(!caught_up(&harness), "applying");
        let steps = harness.done(Done::Applied(position(6)));
        assert!(!caught_up(&harness), "the server named a newer change");
        let pull = pulls_after(&steps, 6);
        harness.reply(pull, batch(vec![piece(7, Some(8))], 7, false));
        assert!(harness.done(Done::Applied(position(7))).is_empty());
        assert!(caught_up(&harness));
        // A new connection pulls again before it counts.
        let steps = harness.connected();
        pulls_after(&steps, 7);
        assert!(!caught_up(&harness));
        // Without a replica to wait for, there is nothing to catch up.
        harness.done(Done::Unavailable);
        assert!(caught_up(&harness));
    }

    #[test]
    fn a_transport_key_is_64_hex_digits() {
        let key = parse_key(&"0f".repeat(32)).unwrap();
        assert_eq!(*key, [0x0f; 32]);
        assert!(parse_key("0f").is_none());
        assert!(parse_key(&"zz".repeat(32)).is_none());
    }

    #[test]
    fn notices_wait_for_their_change_in_order() {
        let (mut harness, steps) = Harness::new(Duration::from_secs(60), Some(5));
        let pull = pulls_after(&steps, 5);
        // Nothing to wait for: on at once.
        assert_eq!(delivered(&harness.notice(5, "now")), ["now"]);
        // One the replica lacks waits, and every notice after it.
        assert!(harness.notice(7, "first").is_empty());
        assert!(harness.notice(6, "second").is_empty());
        let steps = harness.reply(
            pull,
            batch(vec![piece(6, Some(3)), piece(7, Some(4))], 7, false),
        );
        assert!(steps.is_empty(), "the thread applies them");
        assert_eq!(harness.follower().phase, Phase::Applying);
        // Only once the replica has the change.
        assert!(delivered(&harness.done(Done::Applied(position(6)))).is_empty());
        let steps = harness.done(Done::Applied(position(7)));
        assert_eq!(delivered(&steps), ["first", "second"]);
        assert!(!harness.replication.is_waiting());
        // "At least": a tag older than the replica passes.
        assert_eq!(delivered(&harness.notice(6, "late")), ["late"]);
    }

    /// Ringing and hanging up are for now, whatever the replica lacks; the
    /// other notices keep their order and their wait.
    #[test]
    fn a_calls_state_never_waits_for_the_replica() {
        let calls = |steps: &[Step]| -> Vec<CallPhase> {
            steps
                .iter()
                .filter_map(|step| match step {
                    Step::Deliver(_, Broadcast::Call(state) | Broadcast::PhoneOnlyCall(state)) => {
                        Some(state.phase)
                    }
                    _ => None,
                })
                .collect()
        };
        let state = |phase: CallPhase| {
            let mut state = super::super::calls::not_placed("chat".into(), false, 3, false);
            state.phase = phase;
            Box::new(state)
        };
        let (mut harness, steps) = Harness::new(Duration::from_secs(60), Some(5));
        let pull = pulls_after(&steps, 5);
        harness.reply(pull, batch(Vec::new(), 5, false));
        // A call that names a change the replica lacks is on at once, and
        // the replica goes after the change.
        let say = |harness: &mut Harness, tag, body| {
            harness
                .replication
                .notice(account(), Some(ChangeSeq(tag)), body, &mut harness.next)
        };
        let ringing = Broadcast::Call(state(CallPhase::Incoming));
        let steps = say(&mut harness, 7, ringing);
        assert_eq!(calls(&steps), [CallPhase::Incoming]);
        let pull = pulls_after(&steps, 5);
        // It passes a notice that waits, which goes on waiting.
        assert!(harness.notice(7, "message").is_empty());
        let ended = Broadcast::Call(state(CallPhase::Ended));
        assert_eq!(calls(&say(&mut harness, 8, ended)), [CallPhase::Ended]);
        let phone = Broadcast::PhoneOnlyCall(state(CallPhase::Incoming));
        assert_eq!(calls(&say(&mut harness, 8, phone)), [CallPhase::Incoming]);
        harness.reply(
            pull,
            batch(vec![piece(6, Some(3)), piece(7, Some(4))], 7, false),
        );
        let steps = harness.done(Done::Applied(position(7)));
        assert_eq!(delivered(&steps), ["message"]);
    }

    #[test]
    fn a_stuck_replica_lets_its_notices_go_and_takes_a_snapshot() {
        let (mut harness, steps) = Harness::new(Duration::from_millis(30), Some(5));
        let pull = pulls_after(&steps, 5);
        harness.reply(pull, batch(Vec::new(), 5, false));
        let steps = harness.notice(9, "waits");
        assert!(delivered(&steps).is_empty());
        let pull = pulls_after(&steps, 5);
        // The server is busy: nothing arrives.
        assert!(
            delivered(&harness.reply(pull, ReplyBody::Failed(RequestFailure::Busy))).is_empty()
        );
        assert!(harness.replication.is_waiting());
        std::thread::sleep(Duration::from_millis(40));
        let steps = harness.replication.tick(&mut harness.next);
        assert_eq!(delivered(&steps), ["waits"]);
        assert!(harness.follower().need_snapshot);
        // While it takes the snapshot, notices pass.
        assert_eq!(delivered(&harness.notice(10, "passes")), ["passes"]);
    }

    #[test]
    fn a_gap_a_marker_or_the_server_saying_so_takes_a_snapshot() {
        for (name, reply) in [
            ("a gap", batch(vec![piece(7, Some(3))], 7, false)),
            ("a marker", batch(vec![piece(6, None)], 6, false)),
            ("the server", batch(Vec::new(), 9, true)),
            (
                "too large",
                batch(
                    vec![ChangePiece {
                        bytes: Vec::new(),
                        ..piece(6, Some(MAX_CHANGE + 1))
                    }],
                    6,
                    false,
                ),
            ),
        ] {
            let (mut harness, steps) = Harness::new(Duration::from_secs(60), Some(5));
            let pull = pulls_after(&steps, 5);
            let steps = harness.reply(pull, reply);
            asks_for_a_snapshot(&steps);
            assert!(harness.follower().need_snapshot, "{name}");
        }
        // A change that does not apply.
        let (mut harness, steps) = Harness::new(Duration::from_secs(60), Some(5));
        let pull = pulls_after(&steps, 5);
        harness.reply(pull, batch(vec![piece(6, Some(3))], 6, false));
        let steps = harness.done(Done::ApplyFailed {
            position: Some(position(5)),
            failure: crate::remote::replica::Failure::Diverged,
        });
        asks_for_a_snapshot(&steps);
        // No replica at all.
        let (_, steps) = Harness::new(Duration::from_secs(60), None);
        asks_for_a_snapshot(&steps);
    }

    #[test]
    fn a_change_in_pieces_resumes_from_its_byte() {
        let (mut harness, steps) = Harness::new(Duration::from_secs(60), Some(5));
        let pull = pulls_after(&steps, 5);
        let mut first = piece(6, Some(10));
        first.bytes.truncate(4);
        let steps = harness.reply(pull, batch(vec![first], 6, false));
        match request(&steps) {
            (_, RequestBody::Replica(ReplicaRequest::Changes { after, offset })) => {
                assert_eq!((after.0, offset), (5, 4));
            }
            other => panic!("{other:?}"),
        }
        // Also on the next connection.
        harness.replication.lost();
        match request(&harness.connected()) {
            (id, RequestBody::Replica(ReplicaRequest::Changes { after, offset })) => {
                assert_eq!((after.0, offset), (5, 4));
                let mut rest = piece(6, Some(10));
                rest.offset = 4;
                rest.bytes.truncate(6);
                assert!(harness.reply(id, batch(vec![rest], 6, false)).is_empty());
                assert_eq!(harness.follower().phase, Phase::Applying);
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn a_snapshot_download_resumes_after_a_reconnect() {
        let (mut harness, steps) = Harness::new(Duration::from_secs(60), None);
        let asked = asks_for_a_snapshot(&steps);
        let steps = harness.reply(
            asked,
            ReplyBody::SnapshotReady(SnapshotReady {
                snapshot: SnapshotId(4),
                seq: ChangeSeq(20),
                epoch: EPOCH.into(),
                size: 10,
                key: crate::remote::wire::Secret::new("0f".repeat(32)),
            }),
        );
        let fetch = match request(&steps) {
            (id, RequestBody::Blob(BlobRequest::Snapshot { snapshot, offset })) => {
                assert_eq!((snapshot, offset), (SnapshotId(4), 0));
                id
            }
            other => panic!("{other:?}"),
        };
        let chunk = |stream: RequestId, offset: u64, bytes: &[u8]| BlobChunk {
            stream: stream.0,
            offset,
            total: Some(10),
            extension: None,
            bytes: bytes.to_vec(),
        };
        assert_eq!(
            harness
                .replication
                .chunk(&chunk(fetch, 0, b"abcd"))
                .map(|steps| steps.len()),
            Some(0)
        );
        let download = staging_files(&harness.folder.path().join("replica.db"))[0].clone();
        assert_eq!(std::fs::read(&download).unwrap(), b"abcd");
        // Notices do not wait for a replica being replaced.
        assert_eq!(delivered(&harness.notice(30, "passes")), ["passes"]);

        harness.replication.lost();
        let fetch = match request(&harness.connected()) {
            (id, RequestBody::Blob(BlobRequest::Snapshot { snapshot, offset })) => {
                assert_eq!((snapshot, offset), (SnapshotId(4), 4));
                id
            }
            other => panic!("{other:?}"),
        };
        // A chunk from elsewhere in the file breaks the download off.
        let steps = harness
            .replication
            .chunk(&chunk(fetch, 0, b"abcdef"))
            .unwrap();
        assert!(matches!(&steps[..], [Step::Frame(Frame::Cancel(_))]));
        assert!(harness.follower().download.is_none());
        assert!(!download.exists());
        assert!(harness.follower().need_snapshot);
    }

    #[test]
    fn a_server_that_keeps_no_log_holds_nothing_back() {
        let (mut harness, steps) = Harness::new(Duration::from_secs(60), Some(5));
        let pull = pulls_after(&steps, 5);
        assert!(
            harness
                .reply(pull, ReplyBody::Failed(RequestFailure::Unsupported))
                .is_empty()
        );
        assert_eq!(delivered(&harness.notice(9, "passes")), ["passes"]);
        assert!(
            harness
                .replication
                .changed(&account(), ChangeSeq(12), &mut harness.next)
                .is_empty()
        );
        // A new connection asks again.
        pulls_after(&harness.connected(), 5);
    }
}
