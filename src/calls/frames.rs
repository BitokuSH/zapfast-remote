//! The access units a call's video is made of, between an encoder or a decoder on this machine and
//! whatever carries them.
//!
//! With the engine in the build they are the library's own types. A desktop that only talks to a
//! server ([`crate::remote`]) has no library, so the same names stand for types of the same shape
//! here, and the camera's and the decoder's code reads the same for both.

use std::time::{Duration, Instant};

#[cfg(feature = "engine")]
pub use whatsapp_rust::prelude::Jid;
#[cfg(feature = "engine")]
pub use whatsapp_rust::voip::{TimedVideoFrame, VideoFrame};

#[cfg(not(feature = "engine"))]
pub use own::{Jid, TimedVideoFrame, VideoFrame};

/// One encoded picture of our camera, `captured` when the camera took it.
#[cfg(feature = "engine")]
pub fn camera_frame(data: Vec<u8>, timestamp: u32, captured: Instant) -> TimedVideoFrame {
    // The library's clock shares no origin with ours, so the capture goes over by its age: the
    // peer reads the time from capture to departure from it.
    let captured_at = whatsapp_rust::wacore::time::Instant::now() - captured.elapsed();
    TimedVideoFrame::builder()
        .data(data)
        .timestamp(timestamp)
        .captured_at(captured_at)
        .build()
}

#[cfg(not(feature = "engine"))]
pub fn camera_frame(data: Vec<u8>, timestamp: u32, captured: Instant) -> TimedVideoFrame {
    TimedVideoFrame {
        data,
        timestamp,
        captured_at: Some(captured),
    }
}

/// How long ago the picture in `frame` was taken.
pub fn age(frame: &TimedVideoFrame) -> Duration {
    frame
        .captured_at
        .map_or(Duration::ZERO, |captured| captured.elapsed())
}

/// One of the peer's encoded pictures, from the `sender` a group call's name.
#[cfg(feature = "engine")]
pub fn peer_frame(
    data: Vec<u8>,
    timestamp: u32,
    keyframe: bool,
    orientation: u8,
    sender: Option<Jid>,
) -> VideoFrame {
    VideoFrame::builder()
        .data(data)
        .timestamp(timestamp)
        .keyframe(keyframe)
        .orientation(orientation)
        .maybe_sender(sender)
        .generation(0)
        .build()
}

#[cfg(not(feature = "engine"))]
pub fn peer_frame(
    data: Vec<u8>,
    timestamp: u32,
    keyframe: bool,
    orientation: u8,
    sender: Option<Jid>,
) -> VideoFrame {
    VideoFrame {
        data,
        timestamp,
        keyframe,
        orientation,
        sender,
    }
}

/// The same person whatever device of theirs sends, as text.
pub fn sender_text(sender: &Jid) -> String {
    sender.to_non_ad().to_string()
}

#[cfg(not(feature = "engine"))]
mod own {
    use std::time::Instant;

    /// Who sent a picture on a group call, as the server names them.
    #[derive(Clone, PartialEq, Eq, Hash)]
    pub struct Jid(String);

    impl std::fmt::Debug for Jid {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("Jid")
        }
    }

    impl Jid {
        /// The server names people, never their devices.
        pub fn to_non_ad(&self) -> Self {
            self.clone()
        }
    }

    impl std::fmt::Display for Jid {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str(&self.0)
        }
    }

    impl std::str::FromStr for Jid {
        type Err = Nobody;

        fn from_str(text: &str) -> Result<Self, Self::Err> {
            if text.is_empty() {
                return Err(Nobody);
            }
            Ok(Self(text.to_owned()))
        }
    }

    /// The text names nobody.
    #[derive(Debug)]
    pub struct Nobody;

    /// One encoded picture of our camera.
    #[derive(Clone, Debug)]
    pub struct TimedVideoFrame {
        pub data: Vec<u8>,
        pub timestamp: u32,
        pub captured_at: Option<Instant>,
    }

    /// One of the peer's encoded pictures.
    #[derive(Clone, Debug)]
    pub struct VideoFrame {
        pub data: Vec<u8>,
        pub timestamp: u32,
        pub keyframe: bool,
        pub orientation: u8,
        pub sender: Option<Jid>,
    }
}
