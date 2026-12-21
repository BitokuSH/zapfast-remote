//! A server's worker writes its archive in turns (ADR-007, Phase 5 step 5.2).
//!
//! Each turn of the loop, and the startup work around the backfills, runs in
//! one outer archive batch, so the changes it makes commit together with the
//! changeset `archive::capture` logs for them. The backfills run outside any
//! turn and are not captured: a replica takes a snapshot after them instead.
//! On a desktop, and on any archive whose changes are not captured, every
//! function here does nothing, and writes commit as they always did.

use super::Worker;
use crate::archive::Archive;
use crate::paths::AccountDirs;

/// What `Worker::begin_backfills` hands to `Worker::end_backfills`.
#[cfg(feature = "server")]
pub(super) type Backfills = Option<crate::archive::capture::Derived>;
#[cfg(not(feature = "server"))]
pub(super) struct Backfills;

/// Starts capture on an archive the server's engine asked it for, and opens
/// the first turn: the startup work up to the backfills.
#[cfg_attr(not(feature = "server"), expect(unused_variables))]
pub(super) fn first(archive: &Archive, dirs: &AccountDirs) -> bool {
    #[cfg(feature = "server")]
    if archive.capture_if_enabled(&dirs.archive_db()) {
        return match archive.begin_batch() {
            Ok(()) => true,
            Err(error) => {
                log::warn!("archive writes not batched: {error}");
                false
            }
        };
    }
    false
}

impl Worker {
    /// Opens the batch a turn runs in, when changes are captured.
    pub(super) fn begin_turn(&self) -> bool {
        #[cfg(feature = "server")]
        if self.archive.capturing() {
            return self.open_batch();
        }
        false
    }

    /// Commits the turn `turn` names, if one is open, with its changeset.
    pub(super) fn end_turn(&self, turn: &mut bool) {
        if std::mem::take(turn) {
            self.close_batch(true);
        }
    }

    /// Starts the derived-content backfills. Call with no turn open.
    #[cfg(feature = "server")]
    pub(super) fn begin_backfills(&self) -> Backfills {
        self.archive.begin_derived()
    }

    /// Ends what `begin_backfills` started: a backfill that wrote anything
    /// marks the change log for a snapshot.
    #[cfg(feature = "server")]
    pub(super) fn end_backfills(&self, backfills: Backfills) {
        self.archive.end_derived(backfills);
    }

    #[cfg(not(feature = "server"))]
    pub(super) fn begin_backfills(&self) -> Backfills {
        Backfills
    }

    #[cfg(not(feature = "server"))]
    pub(super) fn end_backfills(&self, _: Backfills) {}
}

#[cfg(all(test, feature = "server"))]
#[path = "turns_tests.rs"]
mod tests;
