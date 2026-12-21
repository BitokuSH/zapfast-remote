//! The replica's requests and answers (ADR-007, Phase 5 steps 5.3 and 5.4).
//!
//! A client keeps each account's archive as a replica and follows the
//! server's change log by pulling: it asks for the changes after the one
//! it applied ([`ReplicaRequest::Changes`]), and the server answers one
//! [`ChangeBatch`] of at most [`CHANGES_BUDGET`] changeset bytes, so a reply
//! always fits a frame; a larger change comes in pieces, and the client asks
//! again from the byte it reached. As changes commit, the server announces
//! the newest number ([`Changed`]) to every connection, and a notice names
//! the change it follows (`Notice::after_change`); either tells a client
//! that is behind to pull. Pulling keeps the pace the client's: the hub
//! never queues changes a slow client has not asked for.
//!
//! A client with no replica, or one the log cannot bring up to date, asks
//! for a snapshot ([`ReplicaRequest::Snapshot`]). The server copies the
//! archive into a file under a transport key made for it and answers
//! [`SnapshotReady`] with the key, which crosses only this authenticated
//! connection and is a [`Secret`]. The file comes as blob chunks
//! ([`BlobRequest::Snapshot`](super::BlobRequest::Snapshot)), from any
//! offset, so a download cut short resumes where it stopped while the
//! server keeps the file; [`ReplicaRequest::Release`] lets the server
//! delete it once installed.

use std::fmt;

use serde::{Deserialize, Serialize};

use super::{ChangeSeq, RemoteAccountId, Secret};

/// The most changeset bytes one [`ChangeBatch`] carries, well under the
/// frame limit with room for its fields.
pub const CHANGES_BUDGET: usize = 512 * 1024;

/// A snapshot file the server holds for one client.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct SnapshotId(pub u64);

/// What a client asks about its replica of the request's account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum ReplicaRequest {
    /// The changes after `after`, of which the client already has the first
    /// `offset` bytes of the next. Answered [`ChangeBatch`].
    Changes { after: ChangeSeq, offset: u64 },
    /// A new snapshot. Answered [`SnapshotReady`]; a snapshot the same
    /// device asked for earlier for the account is dropped.
    Snapshot,
    /// The snapshot is installed or abandoned; the server deletes its file.
    /// Not answered.
    Release { snapshot: SnapshotId },
}

/// One piece of a change.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChangePiece {
    pub seq: ChangeSeq,
    /// The schema epoch the change was captured under.
    pub epoch: String,
    /// The changeset's whole length; `None` for a marker, which carries no
    /// changeset and asks every replica behind it for a snapshot.
    pub total: Option<u64>,
    /// Where `bytes` starts in the changeset.
    pub offset: u64,
    #[serde(with = "crate::remote::bytes")]
    pub bytes: Vec<u8>,
}

impl fmt::Debug for ChangePiece {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("ChangePiece")
            .field("seq", &self.seq)
            .field("total", &self.total)
            .field("offset", &self.offset)
            .field("len", &self.bytes.len())
            .finish_non_exhaustive()
    }
}

/// The answer to [`ReplicaRequest::Changes`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ChangeBatch {
    /// In order from the change asked for; empty when there is none.
    pub pieces: Vec<ChangePiece>,
    /// The newest change the server has logged.
    pub last: ChangeSeq,
    /// The log can no longer bring this replica up to date (it fell behind
    /// retention, or a marker follows it): take a snapshot.
    pub must_snapshot: bool,
}

/// The answer to [`ReplicaRequest::Snapshot`].
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct SnapshotReady {
    pub snapshot: SnapshotId,
    /// The change the snapshot reflects.
    pub seq: ChangeSeq,
    /// Its schema epoch, which every later change must have.
    pub epoch: String,
    /// The file's length.
    pub size: u64,
    /// The file's transport key, 64 hex digits, made for this snapshot
    /// alone. Never logged or stored by the server.
    pub key: Secret,
}

/// The newest change an account's server logged, announced to every
/// connection on the replication channel as changes commit.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Changed {
    pub account: RemoteAccountId,
    pub last: ChangeSeq,
}
