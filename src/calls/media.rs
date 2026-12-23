//! A call's devices and pictures: the microphone, the speaker, the camera, and the conversion of
//! decoded video into pictures for the window.
//!
//! A desktop build uses the real ones ([`crate::call_audio`], [`crate::camera`], [`crate::video`]).
//! A build without a window has no devices: its stand-ins list nothing, open nothing, and say so,
//! so no call is answered or placed there. Every offer rings on the phone only instead
//! (`Worker::ring_on_phone_only`), and [`AVAILABLE`] tells the worker to route it there.

/// Whether this build has call devices. Without them the worker never answers, places or joins a
/// call: offers ring on the phone only, and nothing goes back to WhatsApp about them.
pub const AVAILABLE: bool = cfg!(feature = "gui");

#[cfg(all(feature = "gui", test))]
pub use super::fake_camera::{Read, Source, cameras};
#[cfg(feature = "gui")]
pub use crate::call_audio::{
    AudioInput, AudioOutput, FarEnd, RATE, microphones, speakers, unavailable,
};
#[cfg(all(feature = "gui", not(test)))]
pub use crate::camera::{Read, Source, cameras};
#[cfg(all(feature = "gui", any(feature = "engine", feature = "remote")))]
pub(crate) use crate::video::{orientation_turns, rgb_image};

#[cfg(not(feature = "gui"))]
pub use null::*;

/// Scales `size` to the largest even size with the same shape that fits
/// `bounds` either way round, never upscaling.
pub fn fit_even(size: (usize, usize), bounds: (usize, usize)) -> (usize, usize) {
    let even = |value: f64| (((value.round() as usize) / 2) * 2).max(2);
    if size.0 == 0 || size.1 == 0 {
        return (even(bounds.0 as f64), even(bounds.1 as f64));
    }
    let (long, short) = (bounds.0.max(bounds.1), bounds.0.min(bounds.1));
    let (fit_w, fit_h) = if size.0 >= size.1 {
        (long, short)
    } else {
        (short, long)
    };
    let scale = (fit_w as f64 / size.0 as f64)
        .min(fit_h as f64 / size.1 as f64)
        .min(1.0);
    (even(size.0 as f64 * scale), even(size.1 as f64 * scale))
}

/// The stand-ins of a build without devices. They keep the call's own code compiling unchanged;
/// none of them is reached at run time, since [`unavailable`] refuses every call before a stream
/// would open.
#[cfg(not(feature = "gui"))]
mod null {
    /// The engine's audio clock, as the desktop's.
    pub const RATE: u32 = 16_000;

    /// Why a call cannot start here.
    const NO_DEVICES: &str = "this build has no microphone or speaker";

    /// No microphones.
    pub fn microphones() -> Vec<(String, String)> {
        Vec::new()
    }

    /// No speakers.
    pub fn speakers() -> Vec<(String, String)> {
        Vec::new()
    }

    /// No cameras.
    pub fn cameras() -> Vec<(String, String)> {
        Vec::new()
    }

    /// Every call is missing its devices.
    pub fn unavailable(_microphone: Option<&str>, _speaker: Option<&str>) -> Option<&'static str> {
        Some(NO_DEVICES)
    }

    /// What the speaker played, for the microphone's echo canceller: nothing here.
    #[derive(Clone, Default)]
    pub struct FarEnd;

    impl FarEnd {
        pub fn new() -> Self {
            Self
        }
    }

    /// A microphone that never sends a frame.
    pub struct AudioInput;

    impl AudioInput {
        pub fn spawn(
            _target: Option<String>,
            _far_end: &FarEnd,
        ) -> (Self, async_channel::Receiver<Vec<i16>>) {
            let (_, frames) = async_channel::bounded(1);
            (Self, frames)
        }

        pub fn bind(&self, _target: Option<String>) {}

        pub fn stop(&mut self) {}

        pub fn fell_back(&self) -> bool {
            false
        }

        pub fn opens(&self) -> usize {
            0
        }
    }

    /// A speaker that plays nothing.
    pub struct AudioOutput;

    impl AudioOutput {
        pub fn spawn(
            _target: Option<String>,
            _far_end: &FarEnd,
        ) -> (Self, async_channel::Sender<Vec<i16>>) {
            let (frames, _) = async_channel::bounded(1);
            (Self, frames)
        }

        pub fn set_muted(&self, _muted: bool) {}

        pub fn is_muted(&self) -> bool {
            false
        }

        pub fn relink(&self) {}

        pub fn bind(&self, _target: Option<String>) {}

        pub fn stop(&mut self) {}

        pub fn fell_back(&self) -> bool {
            false
        }

        pub fn opens(&self) -> usize {
            0
        }

        pub fn stalls(&self) -> usize {
            0
        }

        pub fn restarts(&self) -> usize {
            0
        }
    }

    /// What one camera read did.
    pub enum Read {
        Frame(std::time::Instant),
        Idle,
        Ended,
    }

    /// A camera that never opens.
    pub struct Source;

    impl Source {
        pub fn open(_id: Option<&str>, _budget: (usize, usize), _fps: u32) -> Result<Self, String> {
            Err("this build has no camera".to_owned())
        }

        pub fn size(&self) -> (usize, usize) {
            (0, 0)
        }

        pub fn fps(&self) -> u32 {
            0
        }

        pub fn read(&mut self, _out: &mut [u8], _size: (usize, usize)) -> Read {
            Read::Ended
        }

        pub fn skip(&mut self) -> Read {
            Read::Ended
        }

        pub fn stop(&mut self) {}
    }

    /// No picture: nothing is decoded where no call is answered.
    pub fn rgb_image(
        _y: &[u8],
        _u: &[u8],
        _v: &[u8],
        _strides: (usize, usize, usize),
        _size: (usize, usize),
        _out: (usize, usize),
        _turns: u8,
    ) -> crate::model::Rgba {
        crate::model::Rgba::default()
    }

    /// No turn.
    pub fn orientation_turns(_orientation: u8) -> u8 {
        0
    }
}
