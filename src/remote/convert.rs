//! Conversion between the process's own [`Command`]s and [`Event`]s and the
//! wire bodies of [`wire`] (Phase 1 step 1.3).
//!
//! [`classify`](crate::remote::classify) is the single source of truth for
//! what may cross: a command classified Local or Internal, or an event
//! classified Local, is refused with [`ConvertError::WrongClass`], never a
//! panic, and every conversion checks that the class of what it built
//! matches the wire body it came from or went to.
//!
//! The four directions:
//!
//! - client, [`request_body`]: a `Command` the window sent becomes a
//!   [`RequestBody`];
//! - server, [`command`] and [`command_for`]: a `RequestBody` becomes the
//!   `Command` the worker expects;
//! - server, [`outbound`]: an `Event` the worker emitted becomes a
//!   [`Broadcast`] or a [`ReplyBody`];
//! - client, [`event_from_broadcast`] and [`event_from_reply`]: those become
//!   the `Event` the window applies.
//!
//! Paths mean nothing on another machine, so they never cross. Each side
//! names its files through traits passed in: the server's [`BlobResolver`]
//! turns its paths into [`BlobRef`]s and back, its [`UploadedFiles`] turns
//! [`UploadId`]s into the files clients streamed; the client's [`MediaCache`]
//! turns a `BlobRef` into its cached copy, if it has one, and its
//! [`Uploads`] turns the files a person picked into `UploadId`s. Paths
//! nested in model rows (a message's attachment, motion clip and card
//! images, a media item, a status's picture, a chat's custom notification
//! sound) are cleared on the server, which publishes each to its
//! `BlobResolver` under a blob derived from the row, and filled on the client
//! from its cache under the same blob, until ADR-007 moves them out of the
//! replicated rows. A path an event or command needs and the side cannot
//! name is an error, never a path on the wire.
//!
//! Cancel flags and upload gates cannot cross either. A conversion recreates
//! them where the other side expects them and lists them in
//! [`Converted::wiring`], so the link (step 1.5, Phase 2) can connect them to
//! a [`Cancel`](wire::Cancel) of the request.
//!
//! Secrets cross as [`Secret`](wire::Secret), taken from and put back into
//! their own types through their accessors, never through `Debug` or
//! `Display`. [`ConvertError`] prints neither secrets nor paths, chat ids or
//! blob names, so it is safe to log.
//!
//! The plain `TryFrom` impls convert with no files at all: a body that needs
//! a path, an upload or a blob fails, and nested row paths are only cleared.

use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

use crate::backend::{Command, Event};
use crate::model::UploadGate;
use crate::remote::classify::{CommandClass, EventClass};
use crate::remote::wire::{
    self, BlobRef, Broadcast, RemoteAccountId, ReplyBody, RequestBody, RequestId, UploadId,
};

mod commands;
mod events;
mod gif;
pub(crate) mod rows;

#[cfg(all(test, any(feature = "remote", feature = "server")))]
mod hostile;
#[cfg(test)]
pub(crate) mod memory;
// The tests build their samples from the demo app.
#[cfg(all(test, feature = "gui"))]
mod tests;

pub use commands::{command, command_for, request_body};
pub use events::{event_from_broadcast, event_from_reply, outbound};

/// What an [`Event`] becomes on the wire: a change every client of the
/// account applies, or an answer for the connection that asked.
#[derive(Clone, Debug)]
pub enum Outbound {
    Broadcast(Broadcast),
    Reply(ReplyBody),
}

/// A converted value and what the caller must connect for it.
#[derive(Debug)]
pub struct Converted<T> {
    pub value: T,
    pub wiring: Vec<Wiring>,
}

/// Whether a desktop copies a file the server holds without being asked.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Copying {
    /// Never: a document, or a file over the automatic limit.
    Asked,
    /// With **Download files automatically** on.
    Automatic,
    /// Always: a sticker, or a status post's file.
    Always,
}

/// A cancel flag or gate a conversion took from, or made for, a value, which
/// only the link can connect to a [`Cancel`](wire::Cancel).
#[derive(Clone, Debug)]
pub enum Wiring {
    /// On the client, the window's flag of a call being placed or a call link
    /// being joined: once it is set, send a `Cancel` of the request. On the
    /// server, the fresh flag handed to the worker: set it when a `Cancel`
    /// names `request` ([`command_for`] fills it in; [`command`] cannot).
    CancelFlag {
        request: Option<RequestId>,
        flag: Arc<AtomicBool>,
    },
    /// On the server, the worker's gate of upload `upload`: cancel it when the
    /// request that sent the file is cancelled. On the client, the fresh gate
    /// handed to the window's strip: once the person cancels it, send a
    /// `Cancel` of the request that sent the file.
    UploadGate { upload: u64, gate: UploadGate },
    /// On the client, a file a row of the event names that the server holds
    /// and the cache lacks: the row went to the window without its path.
    /// Fetch it now if `copying` says so, or once the window asks for it,
    /// and hand the window the path then.
    RowBlob { blob: BlobRef, copying: Copying },
    /// On the client, a broadcast of a state replay that names files the
    /// cache lacks, left out of the replay: fetch `blobs`, then convert
    /// `body` again and deliver it on its own.
    Waiting {
        body: Box<Broadcast>,
        blobs: Vec<BlobRef>,
    },
}

/// The server's files, as clients name them.
pub trait BlobResolver {
    /// Records that `blob` names the server's file at `path`, so the blob
    /// server can hand it out. Returns whether it can.
    fn publish(&mut self, blob: &BlobRef, path: &Path) -> bool;
    /// Names a file whose blob the conversion cannot derive from the event:
    /// one of the account's stickers, or a sticker of a pack shared in a chat.
    fn name(&mut self, path: &Path) -> Option<BlobRef>;
    /// The server's file that a blob an action names stands for.
    fn resolve(&self, blob: &BlobRef) -> Option<PathBuf>;
}

/// The files clients streamed to the server.
pub trait UploadedFiles {
    /// Where the server keeps an upload.
    fn path(&self, upload: UploadId) -> Option<PathBuf>;
    /// The upload a path the worker reports came from, to hand a refused
    /// send's files back to the client that sent them.
    fn upload_of(&self, path: &Path) -> Option<UploadId>;
    /// A folder holding a sticker pack's uploaded stickers in order under the
    /// pack's name, as the worker reads a pack.
    fn stage_pack(&mut self, name: &str, stickers: &[UploadId]) -> Option<PathBuf>;
}

/// The client's copies of the server's files.
pub trait MediaCache {
    /// The client's copy of `blob`, if it has fetched it.
    fn cached(&self, blob: &BlobRef) -> Option<PathBuf>;
    /// The blob a cached file is a copy of, so an action names the server's
    /// file rather than uploading it again.
    fn blob_of(&self, path: &Path) -> Option<BlobRef>;
}

/// The files a client streams to the server for its actions.
pub trait Uploads {
    /// The upload of a file the person picked, started now or earlier.
    fn upload(&mut self, path: &Path) -> Option<UploadId>;
    /// The uploads of a sticker pack folder's stickers, in the pack's order.
    fn upload_pack(&mut self, dir: &Path) -> Option<Vec<UploadId>>;
    /// The file an upload was made from, to hand a refused send back.
    fn path_of(&self, upload: UploadId) -> Option<PathBuf>;
}

/// The server's side of a conversion: the account and its files.
pub struct ServerFiles<'a> {
    pub account: &'a RemoteAccountId,
    pub blobs: &'a mut dyn BlobResolver,
    pub uploads: &'a mut dyn UploadedFiles,
}

/// The client's side of a conversion: the account and its files.
pub struct ClientFiles<'a> {
    pub account: &'a RemoteAccountId,
    pub cache: &'a dyn MediaCache,
    pub uploads: &'a mut dyn Uploads,
}

/// Which classification a [`ConvertError::WrongClass`] names.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Class {
    Command(CommandClass),
    Event(EventClass),
}

/// Why a value did not convert. It names variants only, never a field, so
/// it is safe to log.
#[derive(Clone, PartialEq, Eq)]
pub enum ConvertError {
    /// The variant does not cross the wire: a Local or Internal command, a
    /// Local event.
    WrongClass { name: &'static str, class: Class },
    /// The conversion built a value whose class disagrees with the wire body
    /// it came from or went to. A bug in this module.
    Misclassified { name: &'static str },
    /// A server-wide action or reply, or a blob request, which the hub
    /// answers itself and which has no `Command` or `Event`.
    ServerWide { name: &'static str },
    /// A path this side cannot name for the wire: a file with no upload, a
    /// server file no blob names.
    Unmapped { name: &'static str },
    /// An upload the body names is unknown or expired.
    UnknownUpload { name: &'static str },
    /// A blob the body names is not one the server holds.
    UnknownBlob { name: &'static str },
    /// The body asks for something no desktop's window does.
    Refused { name: &'static str },
    /// Blobs the event needs are not in the client's cache yet: fetch them
    /// and convert the event again.
    NotCached {
        name: &'static str,
        blobs: Vec<BlobRef>,
    },
}

impl ConvertError {
    /// The variant the error is about.
    pub fn name(&self) -> &'static str {
        match self {
            Self::WrongClass { name, .. }
            | Self::Misclassified { name }
            | Self::ServerWide { name }
            | Self::Unmapped { name }
            | Self::UnknownUpload { name }
            | Self::UnknownBlob { name }
            | Self::Refused { name }
            | Self::NotCached { name, .. } => name,
        }
    }
}

impl fmt::Display for ConvertError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::WrongClass { name, class } => {
                write!(formatter, "{name} is {class:?} and does not cross the wire")
            }
            Self::Misclassified { name } => {
                write!(formatter, "{name} converted to a body of another class")
            }
            Self::ServerWide { name } => {
                write!(formatter, "{name} is server-wide and has no counterpart")
            }
            Self::Unmapped { name } => {
                write!(formatter, "{name} names a file this side cannot name")
            }
            Self::UnknownUpload { name } => write!(formatter, "{name} names an unknown upload"),
            Self::UnknownBlob { name } => write!(formatter, "{name} names an unknown blob"),
            Self::Refused { name } => write!(formatter, "{name} asks for what no window does"),
            // The blobs name chats and messages, which stay out of logs.
            Self::NotCached { name, blobs } => {
                write!(
                    formatter,
                    "{name} needs {} blobs not yet cached",
                    blobs.len()
                )
            }
        }
    }
}

impl fmt::Debug for ConvertError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(formatter, "ConvertError({self})")
    }
}

impl std::error::Error for ConvertError {}

/// Files for a conversion with none: nothing uploads, resolves or is
/// cached, and nested row paths are only cleared.
struct NoFiles;

impl BlobResolver for NoFiles {
    fn publish(&mut self, _: &BlobRef, _: &Path) -> bool {
        false
    }
    fn name(&mut self, _: &Path) -> Option<BlobRef> {
        None
    }
    fn resolve(&self, _: &BlobRef) -> Option<PathBuf> {
        None
    }
}

impl UploadedFiles for NoFiles {
    fn path(&self, _: UploadId) -> Option<PathBuf> {
        None
    }
    fn upload_of(&self, _: &Path) -> Option<UploadId> {
        None
    }
    fn stage_pack(&mut self, _: &str, _: &[UploadId]) -> Option<PathBuf> {
        None
    }
}

impl MediaCache for NoFiles {
    fn cached(&self, _: &BlobRef) -> Option<PathBuf> {
        None
    }
    fn blob_of(&self, _: &Path) -> Option<BlobRef> {
        None
    }
}

impl Uploads for NoFiles {
    fn upload(&mut self, _: &Path) -> Option<UploadId> {
        None
    }
    fn upload_pack(&mut self, _: &Path) -> Option<Vec<UploadId>> {
        None
    }
    fn path_of(&self, _: UploadId) -> Option<PathBuf> {
        None
    }
}

/// Runs `convert` with a client side that has no files and no account.
fn without_client_files<T>(convert: impl FnOnce(&mut ClientFiles<'_>) -> T) -> T {
    let account = RemoteAccountId(String::new());
    let (cache, mut uploads) = (NoFiles, NoFiles);
    convert(&mut ClientFiles {
        account: &account,
        cache: &cache,
        uploads: &mut uploads,
    })
}

/// Runs `convert` with a server side that has no files and no account.
fn without_server_files<T>(convert: impl FnOnce(&mut ServerFiles<'_>) -> T) -> T {
    let account = RemoteAccountId(String::new());
    let (mut blobs, mut uploads) = (NoFiles, NoFiles);
    convert(&mut ServerFiles {
        account: &account,
        blobs: &mut blobs,
        uploads: &mut uploads,
    })
}

/// A command as the client sends it, with no files: any path fails, and a
/// cancel flag is dropped unwired.
impl TryFrom<Command> for RequestBody {
    type Error = ConvertError;

    fn try_from(value: Command) -> Result<Self, Self::Error> {
        without_client_files(|files| request_body(value, files)).map(|converted| converted.value)
    }
}

/// A request as the server runs it, with no files: any upload or blob
/// fails, and the fresh cancel flag is not connected to anything.
impl TryFrom<RequestBody> for Command {
    type Error = ConvertError;

    fn try_from(value: RequestBody) -> Result<Self, Self::Error> {
        without_server_files(|files| command(value, files)).map(|converted| converted.value)
    }
}

/// An event as the server sends it, with no files: a path it needs fails,
/// nested row paths are cleared, and an upload gate is dropped unwired.
impl TryFrom<Event> for Outbound {
    type Error = ConvertError;

    fn try_from(value: Event) -> Result<Self, Self::Error> {
        without_server_files(|files| outbound(value, files)).map(|converted| converted.value)
    }
}

/// A notice as the client applies it, with no cache: a blob it needs fails.
impl TryFrom<Broadcast> for Event {
    type Error = ConvertError;

    fn try_from(value: Broadcast) -> Result<Self, ConvertError> {
        without_client_files(|files| event_from_broadcast(value, files))
            .map(|converted| converted.value)
    }
}

/// A reply as the client applies it, with no cache: a blob it needs fails.
impl TryFrom<ReplyBody> for Event {
    type Error = ConvertError;

    fn try_from(value: ReplyBody) -> Result<Self, ConvertError> {
        without_client_files(|files| event_from_reply(value, files))
            .map(|converted| converted.value)
    }
}

/// The blob of one of a chat message's files.
fn message_blob(account: &RemoteAccountId, chat: &str, id: &str, kind: wire::BlobKind) -> BlobRef {
    BlobRef {
        account: account.clone(),
        chat: Some(chat.to_owned()),
        id: id.to_owned(),
        kind,
    }
}
