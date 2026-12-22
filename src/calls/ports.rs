//! What a call needs from the machine its person sits at, apart from the call itself.
//!
//! [`super::Call`] is the engine side: whatsapp-rust's session, the signaling, the phases, the
//! frame queues the library reads and writes, and its statistics. Everything that touches a
//! microphone, a speaker, a camera, an encoder or a decoder is the device side, and lies behind
//! [`CallMedia`]. There are two:
//!
//! - [`super::local::LocalMedia`]: this computer's own devices, for an account linked here.
//! - [`super::bridge::BridgeMedia`]: a desktop's devices, for an account on a server, which has
//!   none. Its other end ([`super::bridge::DesktopEnd`]) is what a media connection to that
//!   desktop feeds and drains.
//!
//! The four ports are the ones the library asks for, with their frames as it defines them: the
//! microphone's 16 kHz mono PCM in ([`AudioPorts::microphone`]), the mixed PCM out
//! ([`AudioPorts::speaker`]), our camera's H.264 access units in ([`VideoPorts::source`]), and the
//! peer's out ([`VideoPorts::sink`]). Whatever fills them must keep up: a full queue loses frames,
//! never makes the engine wait.
//!
//! What the engine tells the devices crosses as an [`EngineSignal`], and what they tell it as a
//! [`VideoTick`]. Both are small enough for a control channel.

use std::future::Future;
use std::pin::Pin;

use anyhow::Result;
use whatsapp_rust::voip::{CallEvent, TimedVideoFrame, VideoFrame, VideoSink, VideoSource};

use super::{VIDEO_TS_STRIDE, VideoTick};

/// What a device operation that has to wait answers with.
pub type Waiting<'a, T> = Pin<Box<dyn Future<Output = Result<T>> + Send + 'a>>;

/// Where the pictures and the camera's trouble come from ([`VideoTick`]).
pub type Pictures = async_channel::Receiver<VideoTick>;

/// The devices a call asks for. A desktop's own picks stand for `None`, and a device id means
/// something only on the machine that listed it.
#[derive(Clone, Debug, Default)]
pub struct MediaOpen {
    /// The call's id once it has one, for the log.
    pub call_id: String,
    pub video: bool,
    pub microphone: Option<String>,
    pub speaker: Option<String>,
    pub camera: Option<String>,
}

/// The engine's two audio ports.
pub struct AudioPorts {
    /// 16 kHz mono frames from the microphone. The engine re-cuts them itself.
    pub microphone: async_channel::Receiver<Vec<i16>>,
    /// The mixed 16 kHz mono frames to play.
    pub speaker: async_channel::Sender<Vec<i16>>,
}

/// The engine's two video ports.
pub struct VideoPorts {
    pub source: LocalVideoSource,
    pub sink: RemoteVideoSink,
}

/// The `VideoSource` the engine pulls access units from.
pub struct LocalVideoSource {
    timed: async_channel::Receiver<TimedVideoFrame>,
    /// Never fed: the engine uses the timestamped channel above.
    empty: async_channel::Receiver<Vec<u8>>,
}

impl LocalVideoSource {
    /// A source that reads `frames`, or with `None` (no camera running) a closed timestamped
    /// channel, so the feed simply sees no frames.
    pub fn new(frames: Option<async_channel::Receiver<TimedVideoFrame>>) -> Self {
        let (empty_tx, empty) = async_channel::bounded::<Vec<u8>>(1);
        drop(empty_tx);
        let timed = frames.unwrap_or_else(|| {
            let (unused, closed) = async_channel::bounded::<TimedVideoFrame>(1);
            drop(unused);
            closed
        });
        Self { timed, empty }
    }
}

impl VideoSource for LocalVideoSource {
    fn frames(&self) -> async_channel::Receiver<Vec<u8>> {
        self.empty.clone()
    }

    fn timed_frames(&self) -> Option<async_channel::Receiver<TimedVideoFrame>> {
        Some(self.timed.clone())
    }

    fn rtp_timestamp_stride(&self) -> u32 {
        VIDEO_TS_STRIDE
    }
}

/// The `VideoSink` the engine hands the peer's access units to.
pub struct RemoteVideoSink {
    pub(super) tx: async_channel::Sender<VideoFrame>,
}

impl VideoSink for RemoteVideoSink {
    fn playout(&self) -> async_channel::Sender<VideoFrame> {
        self.tx.clone()
    }
}

/// What the engine tells the encoder and the decoder, wherever they run.
///
/// The camera's rate follows the peer's own reports, and the rate control sits beside the encoder,
/// so the reports are read here and the numbers handed over.
#[derive(Clone, Debug, PartialEq)]
pub enum EngineSignal {
    /// Our video cannot go on the wire until a keyframe does.
    KeyframeNeeded,
    /// What one RTCP packet from the peer says about our video.
    PeerReport(PeerReport),
    /// The relay connection could not take all the video queued for it.
    SendDrops,
    /// All the FEC bytes sent so far in the call, which the encoder leaves room for.
    FecSent { bytes: u64 },
    /// The call has just become active: what the camera's queue lost while the peer's phone rang
    /// says nothing about the path.
    BecameActive,
    /// The call's heartbeat, which counts the frames the camera could not hand over.
    Heartbeat { active: bool },
}

/// One RTCP packet, reduced to what the rate control and the log read.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct PeerReport {
    pub audio: bool,
    pub video: bool,
    pub blocks: Vec<ReportBlock>,
    /// The shortest round trip the packet's report blocks measure. Worked out where the packet
    /// arrived, since it is that machine's clock the blocks answer.
    pub round_trip: Option<std::time::Duration>,
    pub feedback: Vec<Feedback>,
}

/// One report block's numbers.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct ReportBlock {
    pub ssrc: u32,
    pub fraction_lost: u8,
    pub jitter: u32,
    /// WhatsApp's own extension to the block ([`crate::video_rate::peer_receiving`]).
    pub extension: Vec<u8>,
}

/// One feedback message: a NACK, a picture lost, a receiver estimate.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Feedback {
    pub packet_type: u8,
    pub fmt: u8,
    pub fci: Vec<u8>,
}

impl PeerReport {
    /// Reads the report in `event`; `None` when it is some other event.
    pub fn of(event: &CallEvent) -> Option<Self> {
        let CallEvent::RtcpReceived {
            reports_audio,
            reports_video,
            report_blocks,
            feedback,
            ..
        } = event
        else {
            return None;
        };
        // Every block answering one of our sender reports measures the same path, audio's
        // as well as video's; the shortest is the one least held up on the way.
        let now = crate::video_rate::ntp_middle(std::time::SystemTime::now());
        let round_trip = report_blocks
            .iter()
            .filter_map(|block| {
                crate::video_rate::round_trip(
                    block.last_sender_report,
                    block.delay_since_last_sender_report,
                    now,
                )
            })
            .min();
        Some(Self {
            audio: *reports_audio,
            video: *reports_video,
            blocks: report_blocks
                .iter()
                .map(|block| ReportBlock {
                    ssrc: block.ssrc,
                    fraction_lost: block.fraction_lost,
                    jitter: block.jitter,
                    extension: block.profile_extension.clone(),
                })
                .collect(),
            round_trip,
            feedback: feedback
                .iter()
                .map(|item| Feedback {
                    packet_type: item.packet_type,
                    fmt: item.fmt,
                    fci: item.fci.clone(),
                })
                .collect(),
        })
    }

    /// The block about our video, when the report covers nothing else.
    pub fn video_block(&self) -> Option<&ReportBlock> {
        (self.video && !self.audio)
            .then(|| self.blocks.first())
            .flatten()
    }
}

/// How often each end of the audio path was opened and reopened, for the log.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct AudioPath {
    pub mic_opens: usize,
    pub speaker_opens: usize,
    pub speaker_stalls: usize,
    pub speaker_restarts: usize,
}

/// The device side of one call.
///
/// It starts holding nothing. [`CallMedia::prepare`] checks the devices and starts the camera,
/// which can refuse the call before anyone is rung; [`CallMedia::open_audio`] then opens the
/// sound. Dropping it, or [`CallMedia::shutdown`], releases every device.
pub trait CallMedia: std::any::Any + Send {
    /// Checks that a call can be held on the devices `open` names and, for a video call, starts
    /// the camera's direction. Returns where its pictures arrive. Nothing stays open on an error.
    fn prepare(&mut self, open: MediaOpen) -> Waiting<'_, Option<Pictures>>;

    /// Opens the microphone and the speaker, once [`CallMedia::prepare`] said the call can be held.
    fn open_audio(&mut self, microphone: Option<String>, speaker: Option<String>) -> AudioPorts;

    /// Whether any device is held for the call.
    fn is_open(&self) -> bool;

    /// Whether the call has a video direction.
    fn has_video(&self) -> bool;

    /// The engine's ends of the video direction. A camera that is off gives a source without
    /// frames.
    fn video_ports(&self) -> Option<VideoPorts>;

    /// Starts the video direction in a voice call.
    fn start_video(&mut self, camera: Option<String>, call_id: &str) -> Waiting<'_, Pictures>;

    /// Gives back the video direction.
    fn stop_video(&mut self);

    /// Whether the camera is capturing right now.
    fn camera_running(&self) -> bool;

    /// Starts the camera again, on `camera`, in a call that has video.
    fn resume_camera(&mut self, camera: Option<String>) -> Waiting<'_, ()>;

    /// Turns the camera off and keeps the video direction, so the peer is still seen.
    fn pause_camera(&mut self);

    /// Tells the encoder and the decoder what the engine learned. `call_id` is for the log.
    fn signal(&mut self, call_id: &str, signal: EngineSignal);

    /// A stream of this call has just been opened or closed on the machine's audio graph.
    fn stream_changed(&self) {}

    /// Moves the microphone, and the engine's port with it.
    fn bind_microphone(&self, _device: Option<String>) {}

    /// Moves the speaker, and the engine's port with it.
    fn bind_speaker(&self, _device: Option<String>) {}

    /// Silences what the call plays, for the person here only.
    fn set_speaker_muted(&self, _muted: bool) {}

    fn speaker_muted(&self) -> bool {
        false
    }

    /// Whether the microphone had to move to the system's default.
    fn microphone_fell_back(&self) -> bool {
        false
    }

    /// Whether the speaker had to move to the system's default.
    fn speaker_fell_back(&self) -> bool {
        false
    }

    fn audio_path(&self) -> AudioPath {
        AudioPath::default()
    }

    /// Logs what the video direction did, beside the FEC the engine sent.
    fn log_video(&self, _call_id: &str, _marker: &str, _fec_packets: u32, _fec_bytes: u64) {}

    /// Releases every device. Safe to call twice.
    fn shutdown(&mut self);
}
