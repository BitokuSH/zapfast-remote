//! The codec and framing of one connection (ADR-003, ADR-004, ADR-008).
//!
//! One binary WebSocket message carries one frame: a channel tag byte, then
//! MessagePack with named fields. The control and replication channels carry
//! a [`wire::Frame`](crate::remote::wire::Frame); the blob channel carries a
//! [`BlobChunk`] of a file being uploaded or fetched. A call's sound is QUIC
//! (ADR-010); where that does not get through, the media channel carries its
//! packets as they are, a [`MediaPacket`] each, not MessagePack.
//!
//! Limits are checked on the length alone before anything is parsed:
//! [`MAX_FRAME`] for a frame, [`BLOB_CHUNK`] of bytes for a chunk. A server
//! may send a desktop longer ones, [`MAX_SERVER_FRAME`], since an account's
//! chat list with its groups' members is one frame. [`encode`]
//! refuses what [`decode`] would refuse, so the sender splits blobs with
//! [`chunks`] and a [`Reassembler`] puts them back. Neither function panics
//! on any input.
//!
//! Byte fields are MessagePack `bin` ([`bytes`](super::bytes)); everything
//! else is a map keyed by field name, so a decoder skips a field it does not
//! know. What breaks the encoding is listed in ADR-012's terms in the phase 1
//! plan: renaming or removing a field or variant, changing a type; adding an
//! optional field does not.
//!
//! [`CodecError`] holds sizes and tags only, never payload bytes, names or
//! the text of a serde error, which could echo a secret.

use std::fmt;
use std::io::Cursor;

use serde::{Deserialize, Serialize};

use crate::remote::wire::Frame;

/// The largest encoded control or replication message, tag included.
pub const MAX_FRAME: usize = 1024 * 1024;

/// The largest one a server sends and a desktop takes. An older desktop
/// takes none over [`MAX_FRAME`], and an older server sends none.
pub const MAX_SERVER_FRAME: usize = 16 * 1024 * 1024;

/// The most bytes one blob chunk carries.
pub const BLOB_CHUNK: usize = 256 * 1024;

/// Room beside a chunk's bytes for its tag and fields.
const BLOB_OVERHEAD: usize = 256;

/// The largest encoded blob message, tag included.
pub const MAX_BLOB_MESSAGE: usize = BLOB_CHUNK + BLOB_OVERHEAD;

/// The largest encoded media message, tag included.
pub const MAX_MEDIA_MESSAGE: usize = 1 + 4 + super::media::packet::MAX_CARRIED;

/// How deeply nested a value may be; the model's rows are shallow.
const MAX_DEPTH: usize = 64;

/// The logical channel of a message on the one connection (ADR-004).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Channel {
    /// Handshake, requests, replies, cancels and heartbeats.
    Control = 0,
    /// Changesets and notices of the replica (ADR-007).
    Replication = 1,
    /// Chunks of uploads and downloads (ADR-008).
    Blob = 2,
    /// Packets of a call's sound, without QUIC (ADR-010).
    Media = 3,
}

impl Channel {
    fn from_tag(tag: u8) -> Option<Self> {
        match tag {
            0 => Some(Self::Control),
            1 => Some(Self::Replication),
            2 => Some(Self::Blob),
            3 => Some(Self::Media),
            _ => None,
        }
    }

    /// The channel a frame travels on: notices and change announcements
    /// replicate, the rest control.
    pub fn of(frame: &Frame) -> Self {
        match frame {
            Frame::Notice(_) | Frame::Changed(_) => Self::Replication,
            _ => Self::Control,
        }
    }

    /// The longest message on it, a frame being at most `max_frame`.
    fn limit(self, max_frame: usize) -> usize {
        match self {
            Self::Control | Self::Replication => max_frame,
            Self::Blob => MAX_BLOB_MESSAGE,
            Self::Media => MAX_MEDIA_MESSAGE,
        }
    }
}

/// One packet of a call's sound on this connection. Encoded as the stream's
/// number, big endian, then the packet as it is.
#[derive(Clone, PartialEq, Eq)]
pub struct MediaPacket {
    /// The call, as [`CallMedia`](super::wire::CallMedia) numbered it.
    pub stream: u32,
    pub packet: Vec<u8>,
}

impl fmt::Debug for MediaPacket {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("MediaPacket")
            .field("stream", &self.stream)
            .field("len", &self.packet.len())
            .finish()
    }
}

/// A piece of a file in flight.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlobChunk {
    /// The upload's [`UploadId`](super::wire::UploadId) or the request id of
    /// the fetch it answers, as the link chooses.
    pub stream: u64,
    /// Where `bytes` starts in the file.
    pub offset: u64,
    /// The file's length, once the sender knows it; every chunk after one
    /// that named it repeats it.
    pub total: Option<u64>,
    /// The file's extension on the sender's disk, on a fetch's first chunk,
    /// so the client's copy opens and decodes as the server's does. At most
    /// [`MAX_EXTENSION`] bytes; never logged.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub extension: Option<String>,
    #[serde(with = "crate::remote::bytes")]
    pub bytes: Vec<u8>,
}

/// The longest extension a chunk carries.
pub const MAX_EXTENSION: usize = 16;

/// Whether `extension` may name a file's type on either side: short and
/// plain (letters, digits, `-` and `_`), as the worker names its files, so
/// it can never make a path climb or point elsewhere.
pub fn plain_extension(extension: &str) -> bool {
    !extension.is_empty()
        && extension.len() <= MAX_EXTENSION
        && extension
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

impl fmt::Debug for BlobChunk {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("BlobChunk")
            .field("stream", &self.stream)
            .field("offset", &self.offset)
            .field("total", &self.total)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// What one WebSocket message holds.
#[derive(Clone, Debug)]
pub enum Message {
    Frame { channel: Channel, frame: Frame },
    Blob(BlobChunk),
    Media(MediaPacket),
}

/// Why a message was not encoded or decoded. Carries no payload.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CodecError {
    /// The message is longer than its channel allows.
    TooLarge { len: usize, max: usize },
    /// A blob chunk carries more than [`BLOB_CHUNK`] bytes.
    ChunkTooLarge { len: usize },
    /// No bytes at all.
    Empty,
    /// The channel tag is not one of ours.
    UnknownChannel(u8),
    /// A frame on the blob channel, or a chunk on another.
    WrongChannel,
    /// The body is not valid for its type.
    Malformed,
    /// The body ends before its value does.
    Truncated,
    /// Bytes follow the value.
    Trailing,
    /// The value cannot be encoded.
    Unencodable,
}

impl fmt::Display for CodecError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::TooLarge { len, max } => write!(formatter, "message of {len} bytes over {max}"),
            Self::ChunkTooLarge { len } => write!(formatter, "chunk of {len} bytes over limit"),
            Self::Empty => formatter.write_str("empty message"),
            Self::UnknownChannel(tag) => write!(formatter, "unknown channel tag {tag}"),
            Self::WrongChannel => formatter.write_str("body does not belong on this channel"),
            Self::Malformed => formatter.write_str("malformed message"),
            Self::Truncated => formatter.write_str("truncated message"),
            Self::Trailing => formatter.write_str("trailing bytes after message"),
            Self::Unencodable => formatter.write_str("value cannot be encoded"),
        }
    }
}

impl std::error::Error for CodecError {}

/// Encodes a frame on the channel [`Channel::of`] names.
pub fn encode_frame(frame: &Frame) -> Result<Vec<u8>, CodecError> {
    encode_on(Channel::of(frame), frame, MAX_FRAME)
}

/// [`encode_frame`] for a frame of the server's to a desktop.
#[cfg(feature = "server")]
pub fn encode_from_server(frame: &Frame) -> Result<Vec<u8>, CodecError> {
    encode_on(Channel::of(frame), frame, MAX_SERVER_FRAME)
}

/// Encodes a blob chunk.
pub fn encode_blob(chunk: &BlobChunk) -> Result<Vec<u8>, CodecError> {
    if chunk.bytes.len() > BLOB_CHUNK {
        return Err(CodecError::ChunkTooLarge {
            len: chunk.bytes.len(),
        });
    }
    finish(Channel::Blob, chunk, MAX_FRAME)
}

/// Encodes a message; refuses one [`decode`] would refuse for its size.
pub fn encode(message: &Message) -> Result<Vec<u8>, CodecError> {
    match message {
        Message::Frame { channel, frame } => encode_on(*channel, frame, MAX_FRAME),
        Message::Blob(chunk) => encode_blob(chunk),
        Message::Media(media) => {
            let mut out = Vec::with_capacity(5 + media.packet.len());
            out.push(Channel::Media as u8);
            out.extend_from_slice(&media.stream.to_be_bytes());
            out.extend_from_slice(&media.packet);
            within(Channel::Media, out, MAX_FRAME)
        }
    }
}

fn encode_on(channel: Channel, frame: &Frame, max_frame: usize) -> Result<Vec<u8>, CodecError> {
    if matches!(channel, Channel::Blob | Channel::Media) {
        return Err(CodecError::WrongChannel);
    }
    finish(channel, frame, max_frame)
}

fn finish<T: Serialize>(
    channel: Channel,
    value: &T,
    max_frame: usize,
) -> Result<Vec<u8>, CodecError> {
    let mut out = vec![channel as u8];
    let mut serializer = rmp_serde::Serializer::new(&mut out).with_struct_map();
    value
        .serialize(&mut serializer)
        .map_err(|_| CodecError::Unencodable)?;
    within(channel, out, max_frame)
}

/// `out`, unless it is longer than `channel` allows.
fn within(channel: Channel, out: Vec<u8>, max_frame: usize) -> Result<Vec<u8>, CodecError> {
    let max = channel.limit(max_frame);
    if out.len() > max {
        return Err(CodecError::TooLarge {
            len: out.len(),
            max,
        });
    }
    Ok(out)
}

/// Decodes one WebSocket message. Checks the length and the tag before it
/// parses, and the whole message must be consumed.
pub fn decode(input: &[u8]) -> Result<Message, CodecError> {
    decode_within(input, MAX_FRAME)
}

/// [`decode`] for an end that takes frames of up to `max_frame` bytes.
pub fn decode_within(input: &[u8], max_frame: usize) -> Result<Message, CodecError> {
    let (&tag, body) = input.split_first().ok_or(CodecError::Empty)?;
    let channel = Channel::from_tag(tag).ok_or(CodecError::UnknownChannel(tag))?;
    let max = channel.limit(max_frame);
    if input.len() > max {
        return Err(CodecError::TooLarge {
            len: input.len(),
            max,
        });
    }
    match channel {
        Channel::Blob => {
            let chunk: BlobChunk = parse(body)?;
            if chunk.bytes.len() > BLOB_CHUNK {
                return Err(CodecError::ChunkTooLarge {
                    len: chunk.bytes.len(),
                });
            }
            Ok(Message::Blob(chunk))
        }
        Channel::Media => {
            let (stream, packet) = body.split_first_chunk::<4>().ok_or(CodecError::Truncated)?;
            Ok(Message::Media(MediaPacket {
                stream: u32::from_be_bytes(*stream),
                packet: packet.to_vec(),
            }))
        }
        channel => Ok(Message::Frame {
            channel,
            frame: parse(body)?,
        }),
    }
}

/// Decodes a message that must be a frame, and returns it with its channel.
pub fn decode_frame(input: &[u8]) -> Result<(Channel, Frame), CodecError> {
    match decode(input)? {
        Message::Frame { channel, frame } => Ok((channel, frame)),
        Message::Blob(_) | Message::Media(_) => Err(CodecError::WrongChannel),
    }
}

fn parse<T: for<'de> Deserialize<'de>>(body: &[u8]) -> Result<T, CodecError> {
    let mut cursor = Cursor::new(body);
    let mut deserializer = rmp_serde::Deserializer::new(&mut cursor);
    deserializer.set_max_depth(MAX_DEPTH);
    let value = T::deserialize(&mut deserializer).map_err(|error| match error {
        rmp_serde::decode::Error::InvalidMarkerRead(io)
        | rmp_serde::decode::Error::InvalidDataRead(io)
            if io.kind() == std::io::ErrorKind::UnexpectedEof =>
        {
            CodecError::Truncated
        }
        _ => CodecError::Malformed,
    })?;
    if cursor.position() as usize != body.len() {
        return Err(CodecError::Trailing);
    }
    Ok(value)
}

/// Splits a file into chunks of at most [`BLOB_CHUNK`] bytes, each carrying
/// the file's length. An empty file is one empty chunk.
pub fn chunks(stream: u64, data: &[u8]) -> impl Iterator<Item = BlobChunk> + '_ {
    let total = data.len() as u64;
    let count = data.len().div_ceil(BLOB_CHUNK).max(1);
    (0..count).map(move |index| {
        let start = index * BLOB_CHUNK;
        let end = (start + BLOB_CHUNK).min(data.len());
        BlobChunk {
            stream,
            offset: start as u64,
            total: Some(total),
            extension: None,
            bytes: data[start..end].to_vec(),
        }
    })
}

/// `chunk` as smaller ones of at most `size` bytes, in order.
pub fn split(chunk: BlobChunk, size: usize) -> impl Iterator<Item = BlobChunk> {
    let count = chunk.bytes.len().div_ceil(size).max(1);
    (0..count).map(move |index| {
        let start = index * size;
        let end = (start + size).min(chunk.bytes.len());
        BlobChunk {
            stream: chunk.stream,
            offset: chunk.offset + start as u64,
            total: chunk.total,
            extension: chunk.extension.clone().filter(|_| index == 0),
            bytes: chunk.bytes[start..end].to_vec(),
        }
    })
}

/// Why a chunk was not accepted by a [`Reassembler`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChunkError {
    /// The chunk belongs to another stream.
    Stream,
    /// The chunk starts past the end of what arrived.
    Gap,
    /// The chunk starts before the end of what arrived.
    Overlap,
    /// The chunk runs past the file's length.
    OverLength,
    /// The file's length differs from the one first given, or was withdrawn.
    TotalChanged,
    /// The file is longer than the receiver accepts.
    TooBig,
    /// The file is already complete.
    Complete,
}

impl fmt::Display for ChunkError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(match self {
            Self::Stream => "chunk of another stream",
            Self::Gap => "gap before chunk",
            Self::Overlap => "chunk overlaps earlier bytes",
            Self::OverLength => "chunk past the file's length",
            Self::TotalChanged => "file length changed",
            Self::TooBig => "file over the limit",
            Self::Complete => "chunk after the end",
        })
    }
}

impl std::error::Error for ChunkError {}

/// Collects one file's chunks, which must arrive in order.
pub struct Reassembler {
    stream: u64,
    max_total: u64,
    total: Option<u64>,
    data: Vec<u8>,
}

impl Reassembler {
    /// Accepts a file of at most `max_total` bytes on `stream`.
    pub fn new(stream: u64, max_total: u64) -> Self {
        Self {
            stream,
            max_total,
            total: None,
            data: Vec::new(),
        }
    }

    /// Takes the next chunk. A rejected chunk changes nothing.
    pub fn accept(&mut self, chunk: BlobChunk) -> Result<(), ChunkError> {
        if chunk.stream != self.stream {
            return Err(ChunkError::Stream);
        }
        if self.is_complete() {
            return Err(ChunkError::Complete);
        }
        let total = match (self.total, chunk.total) {
            (Some(known), Some(given)) if known != given => return Err(ChunkError::TotalChanged),
            (Some(_), None) => return Err(ChunkError::TotalChanged),
            (known, given) => given.or(known),
        };
        if total.is_some_and(|total| total > self.max_total) {
            return Err(ChunkError::TooBig);
        }
        let have = self.data.len() as u64;
        if chunk.offset > have {
            return Err(ChunkError::Gap);
        }
        if chunk.offset < have {
            return Err(ChunkError::Overlap);
        }
        let end = have
            .checked_add(chunk.bytes.len() as u64)
            .ok_or(ChunkError::OverLength)?;
        if end > total.unwrap_or(self.max_total) {
            return Err(if total.is_some() {
                ChunkError::OverLength
            } else {
                ChunkError::TooBig
            });
        }
        self.total = total;
        self.data.extend_from_slice(&chunk.bytes);
        Ok(())
    }

    /// Whether the file's length is known and all of it has arrived.
    pub fn is_complete(&self) -> bool {
        self.total == Some(self.data.len() as u64)
    }

    /// How many bytes have arrived.
    pub fn received(&self) -> u64 {
        self.data.len() as u64
    }

    /// The file, once complete.
    pub fn finish(self) -> Option<Vec<u8>> {
        self.is_complete().then_some(self.data)
    }
}

#[cfg(test)]
pub(crate) mod tests;
