//! One direction's Opus: 16 kHz mono, the engine's own clock, in packets of
//! 20 ms (spike 0.5). Each packet also carries a rougher copy of the one
//! before it (Opus's in-band FEC), so a single lost packet is rebuilt from
//! the next instead of guessed at.

use super::packet::Sound;

/// The engine's clock.
pub const RATE: u32 = 16_000;
/// Samples in one packet: 20 ms.
pub const SAMPLES: usize = 320;
/// How long one packet lasts.
pub const PACKET_MS: u32 = 20;

/// What the encoder aims at: transparent for a voice that WhatsApp's codec
/// is about to narrow or already has, with room for the copy.
const BITRATE: i32 = 32_000;
/// The loss the encoder prepares for, which sets how good the copy is.
const EXPECTED_LOSS: i32 = 10;
/// The most bytes a packet may take; at the bitrate one takes about 80.
const MAX_OPUS: usize = 400;

/// One side's voice on its way out.
pub struct Voice {
    encoder: opus::Encoder,
    sequence: u32,
}

impl Voice {
    pub fn new() -> Result<Self, opus::Error> {
        let mut encoder = opus::Encoder::new(RATE, opus::Channels::Mono, opus::Application::Voip)?;
        encoder.set_bitrate(opus::Bitrate::Bits(BITRATE))?;
        encoder.set_inband_fec(true)?;
        encoder.set_packet_loss_perc(EXPECTED_LOSS)?;
        Ok(Self {
            encoder,
            sequence: 0,
        })
    }

    /// The next packet: [`SAMPLES`] samples, the last recorded at `at_ms`.
    /// `None`, with its number used up, if Opus refuses them.
    pub fn packet(&mut self, samples: &[i16], at_ms: u32) -> Option<Sound> {
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        let opus = self.encoder.encode_vec(samples, MAX_OPUS).ok()?;
        Some(Sound {
            sequence,
            at_ms,
            opus,
        })
    }
}

/// The other side's voice on its way in.
pub struct Listener {
    decoder: opus::Decoder,
}

impl Listener {
    pub fn new() -> Result<Self, opus::Error> {
        Ok(Self {
            decoder: opus::Decoder::new(RATE, opus::Channels::Mono)?,
        })
    }

    /// A packet's samples; concealed if the packet is not Opus.
    pub fn heard(&mut self, sound: &Sound) -> Vec<i16> {
        self.decode(&sound.opus, false)
            .unwrap_or_else(|| self.missed(None))
    }

    /// The samples of a packet that did not come: from the copy in `next`,
    /// the one after it, or carried on from what was heard before.
    pub fn missed(&mut self, next: Option<&Sound>) -> Vec<i16> {
        next.and_then(|next| self.decode(&next.opus, true))
            .or_else(|| self.decode(&[], false))
            .unwrap_or_else(|| vec![0; SAMPLES])
    }

    fn decode(&mut self, opus: &[u8], fec: bool) -> Option<Vec<i16>> {
        let mut samples = vec![0; SAMPLES];
        match self.decoder.decode(opus, &mut samples, fec) {
            Ok(SAMPLES) => Some(samples),
            _ => None,
        }
    }
}

/// A test voice: a vowel-like tone whose pitch wanders, as loud as speech.
#[cfg(test)]
pub(crate) fn hum(from: usize, count: usize) -> Vec<i16> {
    (from..from + count)
        .map(|index| {
            let t = index as f64 / f64::from(RATE);
            let phase = std::f64::consts::TAU * (160.0 * t + 6.0 * (0.7 * t).sin());
            let voice: f64 = (1..8)
                .map(|harmonic| (phase * f64::from(harmonic)).sin() / f64::from(harmonic))
                .sum();
            (voice * 4_000.0) as i16
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn loudness(samples: &[i16]) -> f64 {
        let sum: f64 = samples.iter().map(|s| f64::from(*s).powi(2)).sum();
        (sum / samples.len() as f64).sqrt()
    }

    /// How far `heard` is from `other`, against `other`'s own loudness.
    fn distance(heard: &[i16], other: &[i16]) -> f64 {
        let apart: Vec<i16> = heard
            .iter()
            .zip(other)
            .map(|(a, b)| a.saturating_sub(*b))
            .collect();
        loudness(&apart) / loudness(other)
    }

    /// [`hum`] in syllables over a little noise: Opus adds the copy only
    /// where it hears someone speak.
    fn syllables(from: usize, count: usize) -> Vec<i16> {
        hum(from, count)
            .into_iter()
            .enumerate()
            .map(|(index, sample)| {
                let at = from + index;
                let t = at as f64 / f64::from(RATE);
                let loud = (std::f64::consts::PI * 3.0 * t).sin().powi(2);
                let dice = (at as u64).wrapping_mul(6_364_136_223_846_793_005) >> 40;
                let noise = dice as f64 / 16_777_216.0 - 0.5;
                (f64::from(sample) * loud + noise * 30.0) as i16
            })
            .collect()
    }

    #[test]
    fn a_lost_packet_is_rebuilt_from_the_next() {
        let mut voice = Voice::new().unwrap();
        let packets: Vec<Sound> = (0..200)
            .map(|index| {
                let samples = syllables(index * SAMPLES, SAMPLES);
                voice.packet(&samples, 0).unwrap()
            })
            .collect();
        let bytes: usize = packets.iter().map(|packet| packet.opus.len()).sum();
        let bitrate = bytes * 8 * 50 / packets.len();
        assert!((16_000..40_000).contains(&bitrate), "{bitrate} bit/s");

        let mut whole = Listener::new().unwrap();
        let clean: Vec<Vec<i16>> = packets.iter().map(|sound| whole.heard(sound)).collect();
        // How far off a lost packet is, on average, with one in ten lost.
        let off = |copy: bool| {
            let mut listener = Listener::new().unwrap();
            let mut off = Vec::new();
            for (index, sound) in packets.iter().enumerate() {
                if index % 10 != 5 {
                    listener.heard(sound);
                    continue;
                }
                let heard = listener.missed(packets.get(index + 1).filter(|_| copy));
                assert_eq!(heard.len(), SAMPLES);
                if index > 20 && loudness(&clean[index]) > 1_500.0 {
                    off.push(distance(&heard, &clean[index]));
                }
            }
            off.iter().sum::<f64>() / off.len() as f64
        };
        let (copied, guessed) = (off(true), off(false));
        assert!(
            copied < 0.2 && copied < guessed / 2.0,
            "{copied} from the copy, {guessed} carried on"
        );
    }

    #[test]
    fn nonsense_is_concealed() {
        let mut listener = Listener::new().unwrap();
        let sound = Sound {
            sequence: 0,
            at_ms: 0,
            opus: vec![0xff; 3],
        };
        assert_eq!(listener.heard(&sound).len(), SAMPLES);
        assert_eq!(listener.missed(None).len(), SAMPLES);
    }
}
