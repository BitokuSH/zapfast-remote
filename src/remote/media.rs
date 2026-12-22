//! A call's sound between the server and the desktop that takes the call
//! (ADR-010, step 6.3): what both ends share.
//!
//! The server runs the call's engine and has no microphone or speaker; the
//! desktop has both. Between them each direction is a stream of small
//! packets, 20 ms of Opus with a sequence number and the time it was
//! recorded ([`packet`], [`voice`]). They travel as QUIC datagrams on the
//! server's port over UDP ([`quic`]), where a lost packet is only missing,
//! or, where UDP does not get through, on the connection the desktop already
//! has ([`queue`]), where anything late is dropped rather than queued.
//!
//! [`playout`] is the desktop's side of the far end's voice: it smooths out
//! the network's jitter and conceals what never came. [`uplink`] is the
//! server's side of the microphone: it packs the packets into the engine's
//! frames at once and lets go of what is too old.
//!
//! Nothing here is an API for other programs, and nothing logs a frame, a
//! number, a token or whose call it is.

use std::time::Duration;

pub mod packet;
pub mod playout;
pub mod queue;
pub mod quic;
#[cfg(any(feature = "server", test))]
pub mod uplink;
pub mod voice;

/// How long QUIC has to come up before the call's sound takes the
/// connection to the server instead. The person waits this long, on a
/// network without UDP, before an answered call has sound.
pub const QUIC_PATIENCE: Duration = Duration::from_millis(1500);

/// How often an end with nothing to say says so, so silence means the
/// channel is gone and not that nobody speaks.
pub const KEEP: Duration = Duration::from_millis(500);

/// How long an end may hear nothing before the channel counts as gone and
/// the call ends.
pub const LOST_AFTER: Duration = Duration::from_secs(5);
