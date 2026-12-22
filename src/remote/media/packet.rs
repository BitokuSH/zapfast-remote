//! The packets of a call's sound, the same over QUIC and over the
//! connection: a kind, then for sound a sequence number, the time it was
//! recorded, and the Opus bytes. Nine bytes before the sound, big endian.
//!
//! Times are milliseconds on the sender's own clock since its side of the
//! call began, so they only ever tell how much later than the others a
//! packet is. A kind the receiver does not know is skipped, which leaves
//! room for reports and video beside the sound; both ends still speak one
//! protocol version (ADR-012).

/// The most bytes a packet takes: well under what any path carries whole.
pub const MAX_PACKET: usize = 1100;

const SOUND: u8 = 0;
const KEEP: u8 = 1;
const END: u8 = 2;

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

/// One packet.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Packet {
    Sound(Sound),
    /// Nothing to say, but still here.
    Keep,
    /// The call is over on the sender's side, or its devices are gone.
    End,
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
            Self::Keep => vec![KEEP],
            Self::End => vec![END],
        }
    }

    /// The packet `bytes` holds; `None` for one this side does not know or
    /// cannot read, which is skipped.
    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_PACKET {
            return None;
        }
        let (&kind, rest) = bytes.split_first()?;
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
            KEEP => Some(Self::Keep),
            END => Some(Self::End),
            _ => None,
        }
    }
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
        for packet in [sound.clone(), Packet::Keep, Packet::End] {
            assert_eq!(Packet::decode(&packet.encode()), Some(packet));
        }
        let bytes = sound.encode();
        assert_eq!(bytes.len(), HEADER + 3);
        for cut in 0..=HEADER {
            assert_eq!(Packet::decode(&bytes[..cut]), None, "{cut} bytes");
        }
        assert_eq!(Packet::decode(&[200, 1, 2]), None, "a kind from later");
        assert_eq!(Packet::decode(&[0; MAX_PACKET + 1]), None);
    }

    #[test]
    fn the_sound_never_shows() {
        let sound = Packet::Sound(Sound {
            sequence: 1,
            at_ms: 2,
            opus: vec![201, 202],
        });
        let shown = format!("{sound:?}");
        assert!(!shown.contains("201"), "{shown}");
    }
}
