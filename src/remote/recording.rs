//! A voice message on its way to the server as a file, when it is too long
//! for a frame: its samples as 16-bit little-endian numbers, 48,000 a
//! second, with nothing around them. The server's worker encodes it as it
//! encodes one recorded beside it.

use std::io::Read;
use std::path::Path;

/// The most samples that go in the request itself, four seconds; more would
/// not fit a frame.
pub const IN_REQUEST: usize = 4 * 48_000;

/// The most samples a file may hold: twenty minutes. The recorder stops at
/// fifteen.
pub const LONGEST: u64 = 20 * 60 * 48_000;

const SAMPLE: u64 = 2;

/// Writes `samples` to `file`.
#[cfg(feature = "remote")]
pub fn write(file: std::fs::File, samples: &[f32]) -> std::io::Result<()> {
    use std::io::{BufWriter, Write};
    let mut out = BufWriter::new(file);
    for sample in samples {
        let sample = (sample.clamp(-1.0, 1.0) * f32::from(i16::MAX)).round() as i16;
        out.write_all(&sample.to_le_bytes())?;
    }
    out.flush()
}

/// Reads the samples in the file at `path`; fails for one that is not whole
/// samples or longer than [`LONGEST`].
pub fn read(path: &Path) -> std::io::Result<Vec<f32>> {
    let mut file = std::fs::File::open(path)?;
    let length = file.metadata()?.len();
    if !length.is_multiple_of(SAMPLE) || length / SAMPLE > LONGEST {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut bytes = Vec::with_capacity(length as usize);
    file.read_to_end(&mut bytes)?;
    Ok(bytes
        .as_chunks::<{ SAMPLE as usize }>()
        .0
        .iter()
        .map(|sample| f32::from(i16::from_le_bytes(*sample)) / f32::from(i16::MAX))
        .collect())
}
