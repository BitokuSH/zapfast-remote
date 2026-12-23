//! The packets of a call's media, the same over QUIC and over the
//! connection: a kind, then what it carries, big endian.
//!
//! Sound is a sequence number, the time it was recorded and the Opus bytes,
//! nine bytes before the sound. Its times are milliseconds on the sender's
//! own clock since its side of the call began, so they only ever tell how
//! much later than the others a packet is. A keep-alive carries the
//! sender's clock and the last one heard from the other side with how long
//! ago that was, which measures the round trip without comparing clocks.
//!
//! Video goes as whole pictures over QUIC, a stream each
//! ([`quic`](super::quic)), and on the connection as [`Packet::Piece`]s,
//! which TCP keeps in order. A [`Control`](super::control::Control) message
//! has a stream of its own over QUIC and is a packet on the connection.
//!
//! A kind the receiver does not know is skipped; both ends still speak one
//! protocol version (ADR-012).

/// The most bytes a datagram takes: well under what any path carries whole.
pub const MAX_PACKET: usize = 1100;

/// The most bytes of a picture one packet on the connection carries. Sound
/// waits behind at most the one being written.
pub const MAX_PIECE: usize = 4096;

/// The most bytes a packet on the connection takes.
pub const MAX_CARRIED: usize = PIECE_HEADER + MAX_PIECE;

/// Bytes of a piece before the picture's.
const PIECE_HEADER: usize = 4;

/// The stream number of what the two ends of a connection tell each other
/// about the connection itself, which no call has.
pub const LINK: u32 = u32::MAX;

const SOUND: u8 = 0;
const KEEP: u8 = 1;
const END: u8 = 2;
const PIECE: u8 = 3;
const CONTROL: u8 = 4;
const MARK: u8 = 5;
const TOOK: u8 = 6;

/// Bytes of a sound packet before the sound.
const HEADER: usize = 9;

/// Twenty milliseconds of one side's voice.
#[derive(Clone, PartialEq, Eq)]
pub struct Sound {
    pub sequence: u32,
    /// When its last sample was recorded, on the sender's clock.
    pub at_ms: u32,
    pub opus: Vec<u8>,
}

impl std::fmt::Debug for Sound {
    // Sizes and numbers: never the sound.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Sound")
            .field("sequence", &self.sequence)
            .field("at_ms", &self.at_ms)
            .field("len", &self.opus.len())
            .finish()
    }
}

/// Still here, and when.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Keep {
    /// The sender's clock.
    pub at_ms: u32,
    /// The newest [`Keep::at_ms`] heard from the other side, and how long
    /// before this packet that was.
    pub heard: Option<(u32, u16)>,
}

/// Part of one encoded picture, on the connection.
#[derive(Clone, PartialEq, Eq)]
pub struct Piece {
    /// Which part, from zero: a missing one shows.
    pub index: u16,
    pub last: bool,
    pub bytes: Vec<u8>,
}

impl std::fmt::Debug for Piece {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter
            .debug_struct("Piece")
            .field("index", &self.index)
            .field("last", &self.last)
            .field("len", &self.bytes.len())
            .finish()
    }
}

/// One packet.
#[derive(Clone, PartialEq, Eq)]
pub enum Packet {
    Sound(Sound),
    /// Nothing to say, but still here.
    Keep(Keep),
    /// The call is over on the sender's side, or its devices are gone.
    End,
    Piece(Piece),
    /// An encoded [`Control`](super::control::Control).
    Control(Vec<u8>),
    /// On [`LINK`]: this many bytes went before this in all. The other side
    /// answers [`Packet::Took`] ([`pace`](super::pace)).
    Mark(u64),
    /// On [`LINK`]: everything before that mark arrived.
    Took(u64),
}

impl std::fmt::Debug for Packet {
    // A control message may name people.
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Sound(sound) => sound.fmt(formatter),
            Self::Keep(keep) => keep.fmt(formatter),
            Self::End => formatter.write_str("End"),
            Self::Piece(piece) => piece.fmt(formatter),
            Self::Control(bytes) => write!(formatter, "Control({} bytes)", bytes.len()),
            Self::Mark(total) => write!(formatter, "Mark({total})"),
            Self::Took(total) => write!(formatter, "Took({total})"),
        }
    }
}

impl Packet {
    pub fn encode(&self) -> Vec<u8> {
        match self {
            Self::Sound(sound) => {
                let mut out = Vec::with_capacity(HEADER + sound.opus.len());
                out.push(SOUND);
                out.extend_from_slice(&sound.sequence.to_be_bytes());
                out.extend_from_slice(&sound.at_ms.to_be_bytes());
                out.extend_from_slice(&sound.opus);
                out
            }
            Self::Keep(keep) => {
                let mut out = vec![KEEP];
                out.extend_from_slice(&keep.at_ms.to_be_bytes());
                if let Some((at_ms, held)) = keep.heard {
                    out.extend_from_slice(&at_ms.to_be_bytes());
                    out.extend_from_slice(&held.to_be_bytes());
                }
                out
            }
            Self::End => vec![END],
            Self::Piece(piece) => {
                let mut out = Vec::with_capacity(PIECE_HEADER + piece.bytes.len());
                out.push(PIECE);
                out.push(u8::from(piece.last));
                out.extend_from_slice(&piece.index.to_be_bytes());
                out.extend_from_slice(&piece.bytes);
                out
            }
            Self::Control(bytes) => tagged(CONTROL, bytes),
            Self::Mark(total) => tagged(MARK, &total.to_be_bytes()),
            Self::Took(total) => tagged(TOOK, &total.to_be_bytes()),
        }
    }

    /// The packet `bytes` holds; `None` for one this side does not know or
    /// cannot read, which is skipped.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        let (&kind, rest) = bytes.split_first()?;
        let most = match kind {
            PIECE | CONTROL => MAX_CARRIED,
            _ => MAX_PACKET,
        };
        if bytes.len() > most {
            return None;
        }
        match kind {
            SOUND => {
                let (sequence, rest) = rest.split_first_chunk::<4>()?;
                let (at_ms, opus) = rest.split_first_chunk::<4>()?;
                (!opus.is_empty()).then(|| {
                    Self::Sound(Sound {
                        sequence: u32::from_be_bytes(*sequence),
                        at_ms: u32::from_be_bytes(*at_ms),
                        opus: opus.to_vec(),
                    })
                })
            }
            KEEP => {
                let (at_ms, rest) = rest.split_first_chunk::<4>()?;
                let heard = match rest.split_first_chunk::<4>() {
                    Some((at_ms, held)) => Some((
                        u32::from_be_bytes(*at_ms),
                        u16::from_be_bytes(held.try_into().ok()?),
                    )),
                    None if rest.is_empty() => None,
                    None => return None,
                };
                Some(Self::Keep(Keep {
                    at_ms: u32::from_be_bytes(*at_ms),
                    heard,
                }))
            }
            END => Some(Self::End),
            PIECE => {
                let (&last, rest) = rest.split_first()?;
                let (index, bytes) = rest.split_first_chunk::<2>()?;
                Some(Self::Piece(Piece {
                    index: u16::from_be_bytes(*index),
                    last: last != 0,
                    bytes: bytes.to_vec(),
                }))
            }
            CONTROL => Some(Self::Control(rest.to_vec())),
            MARK => Some(Self::Mark(u64::from_be_bytes(rest.try_into().ok()?))),
            TOOK => Some(Self::Took(u64::from_be_bytes(rest.try_into().ok()?))),
            _ => None,
        }
    }
}

fn tagged(kind: u8, bytes: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(1 + bytes.len());
    out.push(kind);
    out.extend_from_slice(bytes);
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packets_round_trip_and_anything_else_is_skipped() {
        let sound = Packet::Sound(Sound {
            sequence: 0x0102_0304,
            at_ms: u32::MAX,
            opus: vec![9, 8, 7],
        });
        for packet in [
            sound.clone(),
            Packet::Keep(Keep::default()),
            Packet::Keep(Keep {
                at_ms: 7,
                heard: Some((u32::MAX, 12)),
            }),
            Packet::End,
            Packet::Piece(Piece {
                index: 3,
                last: false,
                bytes: vec![1; MAX_PIECE],
            }),
            Packet::Control(vec![5; 40]),
            Packet::Mark(u64::MAX),
            Packet::Took(3),
        ] {
            assert_eq!(Packet::decode(&packet.encode()), Some(packet));
        }
        let bytes = sound.encode();
        assert_eq!(bytes.len(), HEADER + 3);
        for cut in 0..=HEADER {
            assert_eq!(Packet::decode(&bytes[..cut]), None, "{cut} bytes");
        }
        assert_eq!(Packet::decode(&[200, 1, 2]), None, "a kind from later");
        assert_eq!(Packet::decode(&[0; MAX_PACKET + 1]), None);
        assert_eq!(Packet::decode(&[PIECE; MAX_CARRIED + 1]), None);
        assert_eq!(Packet::decode(&[KEEP, 0, 0, 0, 1, 9]), None);
        assert_eq!(Packet::decode(&[MARK, 1]), None);
    }

    #[test]
    fn neither_sound_nor_picture_nor_message_shows() {
        for packet in [
            Packet::Sound(Sound {
                sequence: 1,
                at_ms: 2,
                opus: vec![201, 202],
            }),
            Packet::Piece(Piece {
                index: 0,
                last: true,
                bytes: vec![201, 202],
            }),
            Packet::Control(vec![201, 202]),
        ] {
            let shown = format!("{packet:?}");
            assert!(!shown.contains("201"), "{shown}");
        }
    }
}
