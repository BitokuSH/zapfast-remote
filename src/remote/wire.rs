//! The types that cross the wire between a remote client and the server
//! (ADR-003): the handshake, the envelopes of one connection, and the bodies
//! that mirror every [`Command`](crate::backend::Command) classified Action or
//! Query and every [`Event`](crate::backend::Event) classified Broadcast or
//! Reply in [`classify`](super::classify).
//!
//! The protocol is private to ZapFast's own desktop app and versioned with it
//! ([`PROTOCOL_VERSION`](super::PROTOCOL_VERSION), ADR-012). It is not an API
//! and promises no stability.
//!
//! Body variants keep the names of the `Command` and `Event` variants they
//! mirror, so converting between them stays mechanical. Where a field means
//! nothing on another machine it is replaced on the wire, and a comment on the
//! field says so: a media path becomes a [`BlobRef`], a file the client sends
//! becomes an [`UploadId`], a cancel flag becomes a [`Cancel`] of the request,
//! a channel back becomes the request's [`RequestId`].
//!
//! Secrets (pairing codes, device keys, invite codes and links, QR payloads,
//! pair codes, call link tokens, the phone number being paired) travel as
//! [`Secret`], whose `Debug` prints `<redacted>` (ADR-015).
//!
//! Every struct and struct variant has named fields, which the MessagePack
//! codec of step 1.4 keeps by name (ADR-003).

use std::fmt;

use serde::{Deserialize, Serialize};

use crate::model::ChatId;

/// Defines a wire enum and `NAMES`, its variants' names, which a test holds
/// against the classification so the wire cannot drift from `Command` and
/// `Event`.
macro_rules! wire_enum {
    (
        $(#[$meta:meta])*
        pub enum $name:ident {
            $(
                $(#[$variant_meta:meta])*
                $variant:ident $({ $($fields:tt)* })? $(( $($items:tt)* ))?
            ),* $(,)?
        }
    ) => {
        $(#[$meta])*
        pub enum $name {
            $(
                $(#[$variant_meta])*
                $variant $({ $($fields)* })? $(( $($items)* ))?,
            )*
        }

        impl $name {
            /// The name of every variant, in declaration order.
            pub const NAMES: &'static [&'static str] = &[$(stringify!($variant)),*];
        }
    };
}

mod actions;
mod notices;
mod replica;
mod replies;

pub use actions::{Action, GifChoice, QueryBody, VoiceUpload};
pub use notices::{Broadcast, CallName, CallState, LinkState};
pub use replica::{
    CHANGES_BUDGET, ChangeBatch, ChangePiece, Changed, ReplicaRequest, SnapshotId, SnapshotReady,
};
pub use replies::{ReplyBody, RequestFailure, Unsent, ViewedPack};

/// A secret on the wire. Its `Debug` never prints it, so a wire value logged
/// by mistake cannot leak it (ADR-015).
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Secret(String);

impl Secret {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// The secret itself, for the code that must use it. Never log it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl From<String> for Secret {
    fn from(value: String) -> Self {
        Self(value)
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str("<redacted>")
    }
}

/// Numbers a request on one connection; its reply and its cancel name it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RequestId(pub u64);

/// An account as the server names it, which is not the client's own
/// [`AccountId`](crate::model::AccountId) folder.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct RemoteAccountId(pub String);

/// A paired desktop, as the server names it.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct DeviceId(pub String);

/// The number of an archive changeset in the account's change log (ADR-007).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ChangeSeq(pub u64);

/// A file the client streamed to the server, which an action then names
/// (ADR-008). Uploads expire if no action uses them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct UploadId(pub u64);

/// A file held by the server that a client may fetch (ADR-008), in place of
/// the server's own path.
#[derive(Clone, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub struct BlobRef {
    pub account: RemoteAccountId,
    /// The chat of the message the file belongs to; `None` for avatars and
    /// the account's stickers.
    pub chat: Option<ChatId>,
    /// The message id; the avatar's chat id; the sticker's hash; the status
    /// post's id.
    pub id: String,
    pub kind: BlobKind,
}

/// Which of a message's (or an account's) files a [`BlobRef`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum BlobKind {
    /// The message's own attachment.
    Attachment,
    /// An interactive message's card image, by the index downloads use.
    CardImage { card: usize },
    /// The stored thumbnail.
    Thumbnail,
    /// A motion photo's clip or an audio sticker's sound.
    MotionClip,
    /// One of the account's favorite, recent or received stickers.
    Sticker,
    /// One sticker of a pack shared in a chat, by its place in the pack.
    PackSticker { index: usize },
    /// A profile picture, the info dialog's size when `full`.
    Avatar { full: bool },
    /// A status post's picture or video.
    StatusMedia,
}

/// A sticker an action names: one the server already holds, or one the
/// client made or keeps in its own packs and uploaded.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum StickerFile {
    Known { blob: BlobRef },
    Uploaded { upload: UploadId },
}

/// The client's first frame on a connection.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Hello {
    /// The client's [`PROTOCOL_VERSION`](super::PROTOCOL_VERSION).
    pub protocol: u32,
    pub app_version: String,
    pub device: DeviceAuth,
    /// The client's language, in which the server words its replies.
    pub locale: crate::i18n::Locale,
    /// The name the server lists the device under, sent when pairing.
    pub device_name: Option<String>,
}

impl Hello {
    /// A hello carrying this build's [`PROTOCOL_VERSION`](super::PROTOCOL_VERSION).
    pub fn new(
        app_version: impl Into<String>,
        device: DeviceAuth,
        locale: crate::i18n::Locale,
        device_name: Option<String>,
    ) -> Self {
        Self {
            protocol: super::PROTOCOL_VERSION,
            app_version: app_version.into(),
            device,
            locale,
            device_name,
        }
    }

    /// What the server answers when the client's protocol is not its own
    /// (ADR-012): the refusal names the side that should update.
    pub fn version_check(&self) -> Result<(), Refusal> {
        let server = super::PROTOCOL_VERSION;
        if self.protocol == server {
            return Ok(());
        }
        Err(Refusal::VersionMismatch {
            server,
            client: self.protocol,
            update: if self.protocol < server {
                Side::Client
            } else {
                Side::Server
            },
        })
    }
}

/// How a client proves who it is (ADR-005).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum DeviceAuth {
    /// The one-time code from `zapfast-server pair`.
    Pairing { code: Secret },
    /// A paired device's id and key.
    Device { device_id: DeviceId, key: Secret },
}

/// The server's answer to a [`Hello`] it accepts.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Welcome {
    pub protocol: u32,
    pub server_version: String,
    pub device_id: DeviceId,
    /// The device key issued to a client that paired; `None` otherwise.
    pub device_key: Option<Secret>,
    pub accounts: Vec<AccountSummary>,
    /// Whether the server takes a voice message as an upload
    /// ([`VoiceUpload`]). One from before that says nothing.
    #[serde(default)]
    pub voice_uploads: bool,
}

/// One account the server runs, as the account switcher lists it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct AccountSummary {
    pub account: RemoteAccountId,
    /// Our own name on the account, once known.
    pub name: Option<String>,
    /// Whether the account is linked to a phone.
    pub linked: bool,
}

/// The server's answer to a [`Hello`] it refuses; the connection then closes.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Refusal {
    /// The protocol versions differ (ADR-012).
    VersionMismatch {
        server: u32,
        client: u32,
        /// The side with the older version, which should update.
        update: Side,
    },
    /// No paired device has this id and key.
    UnknownDevice,
    /// The device was revoked with `zapfast-server devices revoke`.
    Revoked,
    /// The pairing code is wrong, expired or used; which one is not said.
    BadPairingCode,
    /// Too many failed attempts from this address.
    RateLimited { retry_after_secs: u32 },
    /// The server could not read its device list; nothing is wrong with
    /// the device, which should try again later and keep its key.
    Unavailable,
}

/// One end of the connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum Side {
    Client,
    Server,
}

/// A client's request: an action, or a query until the replica exists.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Request {
    pub id: RequestId,
    /// The account it is for; `None` for the server-wide actions
    /// ([`Action::is_server_wide`]).
    pub account: Option<RemoteAccountId>,
    pub body: RequestBody,
}

/// What a [`Request`] asks.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum RequestBody {
    Action(Action),
    /// Answered from the client's replica from Phase 5, when it stops
    /// crossing the wire.
    Query(QueryBody),
    /// A file to fetch or to upload (ADR-008), which the hub answers itself.
    Blob(BlobRequest),
    /// About the client's replica of the account (ADR-007), which the hub
    /// answers itself.
    Replica(ReplicaRequest),
    /// About a call whose connection was lost, which the hub answers itself.
    Rejoin(Rejoin),
}

/// The desktop lost its connection under a call whose media went on over
/// QUIC, and asks for the call back on this one. Only the device the call
/// belongs to gets it, and only for a short while. Answered
/// [`ReplyBody::Rejoined`], or [`RequestFailure::CallNotYours`] when it is
/// over or another's.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Rejoin {
    /// The call's media, as [`CallMedia::stream`] numbered it.
    pub stream: u32,
}

/// A request about a file rather than an account's state (ADR-008). The hub
/// answers it; no worker sees it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum BlobRequest {
    /// Streams a file the server holds; the request names the blob's
    /// account. The file comes as blob channel chunks whose `stream` is this
    /// request's id, in order, each naming the file's length, so `offset`
    /// over `total` is the progress and the chunk that reaches `total` is the
    /// last. Control frames overtake chunks still queued. A blob the server
    /// does not hold fails [`RequestFailure::UnknownBlob`], a file gone from
    /// the server's disk [`RequestFailure::BlobGone`]. An attachment never
    /// downloaded has no blob yet: the action that downloads it
    /// ([`Action::Download`], [`Action::DownloadMotion`]) is answered by a
    /// broadcast naming its blob. A [`Cancel`] stops the stream and is
    /// answered [`ReplyBody::Cancelled`]; chunks already queued may still
    /// arrive before it.
    Fetch { blob: BlobRef },
    /// Opens an upload of `size` bytes. Server-wide: the request names no
    /// account. Answered [`ReplyBody::UploadReady`] with the id the client
    /// then sends the file under, as blob channel chunks in order from offset
    /// 0, each naming `size` as the total (an empty file is one empty
    /// chunk), and [`ReplyBody::Uploaded`] once all of it is stored. Actions
    /// of the same device may name it until it goes unused for an hour; a
    /// connection that closes first discards it, and so does a [`Cancel`].
    Upload {
        /// The file's name, which a document is sent under. Never logged.
        name: String,
        size: u64,
    },
    /// Streams the snapshot file [`SnapshotReady`] named, from `offset`, as
    /// a fetch streams a file: blob chunks whose `stream` is this request's
    /// id, each naming the file's length. A snapshot the server no longer
    /// holds fails [`RequestFailure::UnknownBlob`].
    Snapshot { snapshot: SnapshotId, offset: u64 },
}

/// The server's answer to one request, sent only to the connection that
/// made it.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Reply {
    pub id: RequestId,
    pub body: ReplyBody,
}

/// A reply-class event raised with no request in flight, such as an archive
/// or sync failure's `Error`, which the server sends to every connection of
/// the account; and a followed message's `Receipts`, which it sends to the
/// connections following that message (`WatchReceipts`) only.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Unrequested {
    pub account: RemoteAccountId,
    pub body: ReplyBody,
}

/// A change to the account's state, sent to every connection of the account.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Notice {
    pub account: RemoteAccountId,
    /// The changeset the client applies before this notice, if any (ADR-007).
    pub after_change: Option<ChangeSeq>,
    pub body: Broadcast,
}

/// A call the connection answered or placed wants its media: the server's
/// engine is ready for the desktop's devices. The desktop
/// connects over QUIC to the UDP port with the number it reached the server
/// at and shows `token`, or, where that does not work soon, sends its
/// packets on this connection under `stream` (`media`). Only the connection
/// the call belongs to hears this.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct CallMedia {
    pub account: RemoteAccountId,
    pub call: CallName,
    /// Numbers the call's media, also on a later connection of this device.
    pub stream: u32,
    /// Lets one QUIC connection of this device bring this call's media, once
    /// and soon.
    pub token: Secret,
    /// Whether the server listens for QUIC at all.
    pub quic: bool,
}

/// Stops a request still running: a call being placed, a call link being
/// joined, a file the worker is sending, a blob being fetched or uploaded.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Cancel {
    pub id: RequestId,
}

/// A heartbeat; the other side answers with a [`Pong`] of the same `seq`.
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Ping {
    pub seq: u64,
}

/// The answer to a [`Ping`].
#[derive(Clone, Copy, Debug, Serialize, Deserialize)]
pub struct Pong {
    pub seq: u64,
}

/// Why a frame was not taken; the connection closes after it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum FrameError {
    /// The frame did not decode.
    Malformed,
    /// The frame came at the wrong time, such as a request before `Hello`.
    Unexpected,
}

/// Everything one channel of a connection carries.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub enum Frame {
    Hello(Hello),
    Welcome(Welcome),
    Refused(Refusal),
    Request(Request),
    Reply(Reply),
    Unrequested(Unrequested),
    Notice(Notice),
    Cancel(Cancel),
    Ping(Ping),
    Pong(Pong),
    Error(FrameError),
    /// The newest change an account's server logged (ADR-007).
    Changed(Changed),
    /// Where the sound of a call of this connection's goes (ADR-010).
    CallMedia(CallMedia),
}

#[cfg(test)]
pub(crate) mod tests;
