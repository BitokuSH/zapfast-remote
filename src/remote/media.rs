//! A call's sound and pictures between the server and the desktop that takes
//! the call (ADR-010, steps 6.3 to 6.6): what both ends share.
//!
//! The server runs the call's engine and has no microphone, speaker, camera
//! or decoder; the desktop has them all. Between them each direction of the
//! sound is a stream of small packets, 20 ms of Opus with a sequence number
//! and the time it was recorded ([`packet`], [`voice`]), and the video the
//! access units the encoder or the peer made ([`video`]). They travel over
//! QUIC on the server's port over UDP ([`quic`]), or, where UDP does not get
//! through, on the connection the desktop already has ([`queue`], [`pace`]),
//! where anything late is dropped rather than queued. [`hop`] is one end of
//! either way, the same for both.
//!
//! [`playout`] is the desktop's side of the far end's voice: it smooths out
//! the network's jitter and conceals what never came. [`uplink`] is the
//! server's side of the microphone: it packs the packets into the engine's
//! frames at once and lets go of what is too old. [`control`] is what the
//! ends tell each other: the camera's state, and the engine's reports, which
//! the rate control beside the encoder reads.
//!
//! Nothing here is an API for other programs, and nothing logs a frame, a
//! number, a token or whose call it is.

use std::time::Duration;

pub mod control;
pub mod hop;
pub mod pace;
pub mod packet;
pub mod playout;
pub mod queue;
pub mod quic;
#[cfg(any(feature = "server", test))]
pub mod uplink;
pub mod video;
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

/// How long an end may hear nothing over QUIC before the call moves to the
/// connection: long past any jitter, and before it counts as lost. Either
/// end moves it, so a network that lets UDP through one way only is found
/// out by the end that hears nothing.
pub const QUIC_SILENT: Duration = Duration::from_secs(2);

/// How long the server keeps a call whose desktop lost its connection while
/// the media still flows, for that same desktop to come back to it. Then it
/// is hung up.
pub const GRACE: Duration = Duration::from_secs(8);

/// How often each end logs what its side of the way did, beside the call's
/// own heartbeat.
pub const LOG_EVERY: Duration = Duration::from_secs(5);
