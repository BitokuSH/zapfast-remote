//! A call's devices on a desktop, for an account that runs on a server.
//!
//! The server owns the call's session and has no devices, so [`BridgeMedia`] stands where
//! [`super::local::LocalMedia`] does for a local account and opens nothing. What the engine reads
//! and writes ends at a [`DesktopEnd`], which whatever carries the call's media to the desktop
//! holds: it answers the requests, feeds the microphone and the camera, and drains the speaker,
//! the peer's video and the engine's signals.
//!
//! The queues are the local devices' own sizes, and nothing here waits on the desktop except a
//! request with an answer, for at most [`ANSWER_LIMIT`]. An end that is gone fails at once, so a
//! call never goes on believing in a microphone nobody holds.
//!
//! No frame, name or number is logged here.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Result, anyhow};
use tokio::sync::oneshot;
use whatsapp_rust::voip::{TimedVideoFrame, VideoFrame};

use super::VideoTick;
use super::ports::{
    AudioPorts, CallMedia, EngineSignal, LocalVideoSource, MediaOpen, Pictures, RemoteVideoSink,
    VideoPorts, Waiting,
};

/// How long the desktop may take to open what a call asks for. The worker waits for it, so it is
/// short: a desktop opens its devices before it answers a call.
pub const ANSWER_LIMIT: Duration = Duration::from_secs(10);

/// Microphone frames waiting for the engine, as [`crate::call_audio`]'s input holds.
const MIC_QUEUE: usize = 4;
/// Frames waiting for the speaker, as [`crate::call_audio`]'s output holds.
const SPEAKER_QUEUE: usize = 5;
/// Access units waiting for the engine, as the local camera's line holds.
const CAMERA_QUEUE: usize = 4;
/// The peer's access units waiting for the decoder, and its answers, as the local ones.
const PICTURE_QUEUE: usize = 8;
/// Requests and signals waiting for the desktop. Signals past it are lost: each is a report on a
/// moment, and the next one says more.
const REQUEST_QUEUE: usize = 32;

/// What the call asks of the desktop's devices.
#[derive(Debug)]
pub enum DeviceRequest {
    /// Open the microphone and the speaker, and with `video` the camera and the decoder.
    Open {
        video: bool,
        answer: Answer,
    },
    /// Start the video direction in a call that has only sound.
    StartVideo(Answer),
    /// Turn the camera back on.
    ResumeCamera(Answer),
    /// Turn the camera off, and keep the decoder.
    PauseCamera,
    /// Give back the video direction, both ways.
    StopVideo,
    Signal(EngineSignal),
}

/// The desktop's word on a request that waits for one.
#[derive(Debug)]
pub struct Answer {
    camera: Arc<AtomicBool>,
    reply: oneshot::Sender<Result<(), String>>,
}

impl Answer {
    /// The devices are open. `camera` says whether the camera runs: a computer without one still
    /// takes part in a video call. `false` if the call no longer waits for it.
    pub fn opened(self, camera: bool) -> bool {
        let before = self.camera.swap(camera, Ordering::Relaxed);
        let heard = self.reply.send(Ok(())).is_ok();
        if !heard {
            self.camera.store(before, Ordering::Relaxed);
        }
        heard
    }

    /// They cannot be opened, in words for the log and the person.
    pub fn refused(self, reason: String) {
        let _ = self.reply.send(Err(reason));
    }
}

/// What became of a frame handed to the engine.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Fed {
    Queued,
    /// The engine is behind: the frame, or for sound the oldest one waiting, was let go.
    Behind,
    /// The call is over.
    Closed,
}

/// The engine side of a call whose devices are on a desktop.
pub struct BridgeMedia {
    requests: async_channel::Sender<DeviceRequest>,
    microphone: async_channel::Receiver<Vec<i16>>,
    speaker: async_channel::Sender<Vec<i16>>,
    camera_frames: async_channel::Receiver<TimedVideoFrame>,
    peer_video: async_channel::Sender<VideoFrame>,
    pictures: Pictures,
    camera: Arc<AtomicBool>,
    audio: bool,
    video: bool,
    /// [`ANSWER_LIMIT`], or a test's own.
    limit: Duration,
}

/// The desktop's side of a call's media. Dropping it leaves the call without devices.
pub struct DesktopEnd {
    requests: async_channel::Receiver<DeviceRequest>,
    microphone: async_channel::Sender<Vec<i16>>,
    /// The microphone's queue again, to let its oldest frame go.
    microphone_queue: async_channel::Receiver<Vec<i16>>,
    speaker: async_channel::Receiver<Vec<i16>>,
    camera_frames: async_channel::Sender<TimedVideoFrame>,
    camera_queue: async_channel::Receiver<TimedVideoFrame>,
    peer_video: async_channel::Receiver<VideoFrame>,
    pictures: async_channel::Sender<VideoTick>,
    camera: Arc<AtomicBool>,
}

/// The two ends of one call's media.
pub fn bridge() -> (BridgeMedia, DesktopEnd) {
    let (request_tx, requests) = async_channel::bounded(REQUEST_QUEUE);
    let (microphone_tx, microphone) = async_channel::bounded(MIC_QUEUE);
    let (speaker, speaker_rx) = async_channel::bounded(SPEAKER_QUEUE);
    let (camera_tx, camera_frames) = async_channel::bounded(CAMERA_QUEUE);
    let (peer_video, peer_video_rx) = async_channel::bounded(PICTURE_QUEUE);
    let (pictures_tx, pictures) = async_channel::bounded(PICTURE_QUEUE);
    let camera = Arc::new(AtomicBool::new(false));
    (
        BridgeMedia {
            requests: request_tx,
            microphone: microphone.clone(),
            speaker,
            camera_frames: camera_frames.clone(),
            peer_video,
            pictures,
            camera: Arc::clone(&camera),
            audio: false,
            video: false,
            limit: ANSWER_LIMIT,
        },
        DesktopEnd {
            requests,
            microphone: microphone_tx,
            microphone_queue: microphone,
            speaker: speaker_rx,
            camera_frames: camera_tx,
            camera_queue: camera_frames,
            peer_video: peer_video_rx,
            pictures: pictures_tx,
            camera,
        },
    )
}

impl BridgeMedia {
    /// Asks the desktop and waits for its answer, which names what could not be opened.
    async fn ask(&self, request: impl FnOnce(Answer) -> DeviceRequest) -> Result<()> {
        let (reply, answered) = oneshot::channel();
        let request = request(Answer {
            camera: Arc::clone(&self.camera),
            reply,
        });
        let asked = async {
            self.requests
                .send(request)
                .await
                .map_err(|_| anyhow!("the computer that takes this call is gone"))?;
            answered
                .await
                .map_err(|_| anyhow!("the computer that takes this call is gone"))?
                .map_err(|reason| anyhow!(reason))
        };
        tokio::time::timeout(self.limit, asked)
            .await
            .map_err(|_| anyhow!("the computer that takes this call did not open its devices"))?
    }

    /// Tells the desktop something it need not answer.
    fn tell(&self, request: DeviceRequest) {
        if self.requests.try_send(request).is_err() {
            log::debug!("[CALL] the desktop did not take a call request");
        }
    }
}

impl CallMedia for BridgeMedia {
    fn prepare(&mut self, open: MediaOpen) -> Waiting<'_, Option<Pictures>> {
        Box::pin(async move {
            let video = open.video;
            self.ask(|answer| DeviceRequest::Open { video, answer })
                .await?;
            self.video = video;
            Ok(video.then(|| self.pictures.clone()))
        })
    }

    fn open_audio(&mut self, _microphone: Option<String>, _speaker: Option<String>) -> AudioPorts {
        self.audio = true;
        AudioPorts {
            microphone: self.microphone.clone(),
            speaker: self.speaker.clone(),
        }
    }

    fn is_open(&self) -> bool {
        self.audio || self.video
    }

    fn has_video(&self) -> bool {
        self.video
    }

    fn video_ports(&self) -> Option<VideoPorts> {
        self.video.then(|| VideoPorts {
            source: LocalVideoSource::new(
                self.camera_running().then(|| self.camera_frames.clone()),
            ),
            sink: RemoteVideoSink {
                tx: self.peer_video.clone(),
            },
        })
    }

    fn start_video(&mut self, _camera: Option<String>, _call_id: &str) -> Waiting<'_, Pictures> {
        Box::pin(async move {
            self.ask(DeviceRequest::StartVideo).await?;
            self.video = true;
            Ok(self.pictures.clone())
        })
    }

    fn stop_video(&mut self) {
        if std::mem::take(&mut self.video) {
            self.tell(DeviceRequest::StopVideo);
        }
        self.camera.store(false, Ordering::Relaxed);
    }

    fn camera_running(&self) -> bool {
        self.video && self.camera.load(Ordering::Relaxed)
    }

    fn resume_camera(&mut self, _camera: Option<String>) -> Waiting<'_, ()> {
        Box::pin(async move {
            if !self.video {
                return Err(anyhow!("this call has no video"));
            }
            self.ask(DeviceRequest::ResumeCamera).await
        })
    }

    fn pause_camera(&mut self) {
        self.camera.store(false, Ordering::Relaxed);
        self.tell(DeviceRequest::PauseCamera);
    }

    fn signal(&mut self, _call_id: &str, signal: EngineSignal) {
        // All of them are about video.
        if self.video {
            self.tell(DeviceRequest::Signal(signal));
        }
    }

    fn shutdown(&mut self) {
        self.audio = false;
        self.video = false;
        self.camera.store(false, Ordering::Relaxed);
        // The desktop's end sees each queue close, and lets its devices go.
        self.requests.close();
        self.microphone.close();
        self.speaker.close();
        self.camera_frames.close();
        self.peer_video.close();
    }
}

impl Drop for BridgeMedia {
    fn drop(&mut self) {
        self.shutdown();
    }
}

impl DesktopEnd {
    /// What the call asks next; `None` once the call is over.
    pub async fn request(&self) -> Option<DeviceRequest> {
        self.requests.recv().await.ok()
    }

    /// Hands the engine a 16 kHz mono microphone frame. When the engine is behind the oldest frame
    /// waiting goes, so what is heard is never a second old.
    pub fn microphone(&self, frame: Vec<i16>) -> Fed {
        let mut frame = frame;
        let mut fed = Fed::Queued;
        loop {
            match self.microphone.try_send(frame) {
                Ok(()) => return fed,
                Err(async_channel::TrySendError::Closed(_)) => return Fed::Closed,
                Err(async_channel::TrySendError::Full(refused)) => {
                    let _ = self.microphone_queue.try_recv();
                    fed = Fed::Behind;
                    frame = refused;
                }
            }
        }
    }

    /// How many microphone frames the engine has yet to take.
    pub fn microphone_waiting(&self) -> usize {
        self.microphone_queue.len()
    }

    /// The next frame to play; `None` once the call is over.
    pub async fn speaker(&self) -> Option<Vec<i16>> {
        self.speaker.recv().await.ok()
    }

    /// Hands the engine one encoded access unit. The encoder must make a keyframe after one that
    /// was not queued.
    pub fn camera(&self, frame: TimedVideoFrame) -> Fed {
        match self.camera_frames.try_send(frame) {
            Ok(()) => Fed::Queued,
            Err(async_channel::TrySendError::Full(_)) => Fed::Behind,
            Err(async_channel::TrySendError::Closed(_)) => Fed::Closed,
        }
    }

    /// Another camera, or the same one again, sends from here on: what the one before left queued
    /// goes, so the new one's first frame, a keyframe, is the next the engine sends.
    pub fn new_camera(&self) {
        while self.camera_queue.try_recv().is_ok() {}
        self.camera.store(true, Ordering::Relaxed);
    }

    /// The camera stopped by itself, which the call then tells the peer.
    pub fn camera_stopped(&self) {
        self.camera.store(false, Ordering::Relaxed);
    }

    /// The peer's next access unit to decode; `None` once the call is over.
    pub async fn peer_video(&self) -> Option<VideoFrame> {
        self.peer_video.recv().await.ok()
    }

    /// Tells the call that a picture of the peer's is on the screen ([`VideoTick::Seen`]) or could
    /// not be decoded ([`VideoTick::Lost`]). The pictures themselves stay on the desktop.
    pub fn picture(&self, tick: VideoTick) {
        let _ = self.pictures.try_send(tick);
    }
}

/// One call's media end, for the desktop that owns the call.
pub struct DeskCall {
    /// The call's generation on this machine, which its updates carry too.
    pub generation: u64,
    pub end: DesktopEnd,
}

/// Where an account's calls find their devices.
#[derive(Clone)]
pub enum CallDesk {
    /// On this computer.
    Here,
    /// On the desktops of the account's people. `None` while there is none to take a call: every
    /// offer is then left to the phone.
    Desktops(Option<async_channel::Sender<DeskCall>>),
}

impl Default for CallDesk {
    /// This computer, or in a build without devices no desktop yet.
    fn default() -> Self {
        if super::media::AVAILABLE {
            Self::Here
        } else {
            Self::Desktops(None)
        }
    }
}

impl std::fmt::Debug for CallDesk {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Here => "Here",
            Self::Desktops(None) => "Desktops(None)",
            Self::Desktops(Some(_)) => "Desktops(Some)",
        })
    }
}

impl CallDesk {
    /// Whether a call can be answered or placed now.
    pub fn takes_calls(&self) -> bool {
        match self {
            Self::Here => super::media::AVAILABLE,
            Self::Desktops(desktops) => desktops.as_ref().is_some_and(|desks| !desks.is_closed()),
        }
    }

    /// Whether the devices are on another computer, so this one neither looks for any nor speaks
    /// to WhatsApp about a call without being asked.
    pub fn is_remote(&self) -> bool {
        matches!(self, Self::Desktops(_))
    }

    /// The devices for the call `generation`. On a desktop its end is handed over at once; with
    /// nobody to take it, the call's first request fails.
    pub fn devices(&self, generation: u64) -> Box<dyn CallMedia> {
        match self {
            Self::Here => Box::new(super::local::LocalMedia::default()),
            Self::Desktops(desktops) => {
                let (media, end) = bridge();
                if let Some(desks) = desktops {
                    let _ = desks.try_send(DeskCall { generation, end });
                }
                Box::new(media)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::ports::{PeerReport, ReportBlock};
    use super::super::tests::{accept, dialing, pipeline_with_a_running_camera, terminate};
    use super::super::{CallPhase, LocalMedia};
    use super::*;
    use whatsapp_rust::voip::{CallEvent, VideoSink as _, VideoSource as _};

    fn frame(timestamp: u32) -> TimedVideoFrame {
        TimedVideoFrame::builder()
            .data(vec![0, 0, 0, 1, 9])
            .timestamp(timestamp)
            .build()
    }

    fn open(video: bool) -> MediaOpen {
        MediaOpen {
            video,
            ..MediaOpen::default()
        }
    }

    /// A desktop that opens whatever it is asked to, and keeps what else it is told.
    async fn desktop(end: &DesktopEnd, camera: bool) {
        match end.request().await.expect("a request") {
            DeviceRequest::Open { answer, .. }
            | DeviceRequest::StartVideo(answer)
            | DeviceRequest::ResumeCamera(answer) => {
                end.new_camera();
                answer.opened(camera);
            }
            other => panic!("an open, not {other:?}"),
        }
    }

    #[tokio::test]
    async fn sound_crosses_both_ways_and_the_oldest_waiting_frame_goes_first() {
        let (mut media, end) = bridge();
        assert!(!media.is_open());
        let (opened, ()) = tokio::join!(media.prepare(open(false)), desktop(&end, false));
        assert!(opened.unwrap().is_none(), "a voice call has no pictures");
        let audio = media.open_audio(None, None);
        assert!(media.is_open() && !media.has_video());
        assert!(media.video_ports().is_none());

        for sample in 0..MIC_QUEUE as i16 {
            assert_eq!(end.microphone(vec![sample; 960]), Fed::Queued);
        }
        assert_eq!(end.microphone(vec![99; 960]), Fed::Behind);
        assert_eq!(audio.microphone.recv().await.unwrap()[0], 1, "0 was let go");
        audio.speaker.try_send(vec![7; 320]).unwrap();
        assert_eq!(end.speaker().await, Some(vec![7; 320]));

        // The call over: both ends of every queue say so.
        media.shutdown();
        assert_eq!(end.microphone(vec![0; 960]), Fed::Closed);
        assert_eq!(end.speaker().await, None);
        assert!(end.request().await.is_none());
        assert!(end.peer_video().await.is_none());
    }

    #[tokio::test]
    async fn video_crosses_both_ways_and_a_new_camera_starts_afresh() {
        let (mut media, end) = bridge();
        let (opened, ()) = tokio::join!(media.prepare(open(true)), desktop(&end, true));
        let pictures = opened.unwrap().expect("pictures of a video call");
        assert!(media.camera_running());
        let ports = media.video_ports().expect("video ports");
        let engine = ports.source.timed_frames().expect("a timed source");
        for timestamp in 0..CAMERA_QUEUE as u32 {
            assert_eq!(end.camera(frame(timestamp)), Fed::Queued);
        }
        assert_eq!(end.camera(frame(50)), Fed::Behind, "refused, not queued");
        end.new_camera();
        assert_eq!(end.camera(frame(60)), Fed::Queued);
        assert_eq!(engine.recv().await.unwrap().timestamp, 60);

        ports
            .sink
            .playout()
            .try_send(
                VideoFrame::builder()
                    .data(vec![1])
                    .timestamp(3)
                    .keyframe(true)
                    .orientation(0)
                    .generation(0)
                    .build(),
            )
            .unwrap();
        assert_eq!(end.peer_video().await.unwrap().data, [1]);
        end.picture(VideoTick::Seen(None));
        assert!(matches!(pictures.recv().await, Ok(VideoTick::Seen(None))));

        // Off, the source has no frames; an unplugged camera reads as off too.
        media.pause_camera();
        assert!(matches!(
            end.request().await,
            Some(DeviceRequest::PauseCamera)
        ));
        assert!(!media.camera_running() && media.has_video());
        let source = media.video_ports().unwrap().source;
        assert!(source.timed_frames().unwrap().is_closed());
        let (resumed, ()) = tokio::join!(media.resume_camera(None), desktop(&end, true));
        resumed.unwrap();
        assert!(media.camera_running());
        end.camera_stopped();
        assert!(!media.camera_running());
    }

    #[tokio::test]
    async fn a_desktop_that_refuses_is_gone_or_says_nothing_fails_the_call() {
        let (mut media, end) = bridge();
        let refuse = async {
            let Some(DeviceRequest::Open { answer, .. }) = end.request().await else {
                panic!("an open");
            };
            answer.refused("no microphone is available".to_owned());
        };
        let (refused, ()) = tokio::join!(media.prepare(open(false)), refuse);
        assert_eq!(
            refused.unwrap_err().to_string(),
            "no microphone is available"
        );
        media.limit = Duration::from_millis(20);
        assert!(media.prepare(open(false)).await.is_err(), "no answer");
        drop(end);
        media.limit = Duration::from_secs(3600);
        assert!(
            media.prepare(open(false)).await.is_err(),
            "nobody there, and at once"
        );
        assert!(!media.is_open());

        // A desk nobody serves is the same.
        let desk = CallDesk::Desktops(None);
        assert!(!desk.takes_calls());
        assert!(desk.devices(1).prepare(open(true)).await.is_err());
        let (desks, taken) = async_channel::unbounded();
        let desk = CallDesk::Desktops(Some(desks));
        assert!(desk.takes_calls());
        let _media = desk.devices(5);
        assert_eq!(taken.try_recv().unwrap().generation, 5);
        drop(taken);
        assert!(!desk.takes_calls());
    }

    /// The engine side against a scripted peer: the same signaling and media events move the call
    /// the way they move a local one, and what the encoder must know reaches the desktop, whose
    /// own rate control then lands where a local call's does.
    #[tokio::test]
    async fn a_scripted_peer_drives_a_call_whose_devices_are_on_a_desktop() {
        use whatsapp_rust::voip_control::MediaRtcpReportBlock;
        let report = CallEvent::RtcpReceived {
            packet_types: vec![201],
            sender_ssrc: 1,
            referenced_ssrcs: vec![9],
            reports_audio: false,
            reports_video: true,
            report_blocks: vec![
                MediaRtcpReportBlock::builder()
                    .ssrc(9)
                    .fraction_lost(128)
                    .cumulative_lost(0)
                    .extended_highest_sequence(0)
                    .jitter(90)
                    .last_sender_report(0)
                    .delay_since_last_sender_report(0)
                    .profile_extension(vec![0xab; 24])
                    .build(),
            ],
            feedback: Vec::new(),
        };
        let events = [
            CallEvent::RelayAllocated,
            CallEvent::VideoKeyframeNeeded,
            report,
            CallEvent::OutboundMediaDropped {
                video_access_units: 2,
                packets: 40,
            },
        ];

        let mut here = dialing();
        here.video = true;
        here.video_pipe = Some(pipeline_with_a_running_camera());
        let (mut media, end) = bridge();
        let (opened, ()) = tokio::join!(media.prepare(open(true)), desktop(&end, true));
        opened.unwrap();
        media.open_audio(None, None);
        let mut there = dialing();
        there.video = true;
        there.use_devices(Box::new(media));

        assert!(there.update().camera_on);
        for call in [&mut here, &mut there] {
            assert_eq!(
                call.signaling(&accept()).map(|update| update.phase),
                Some(CallPhase::Connecting)
            );
        }
        for event in &events {
            let (local, remote) = (here.media(event), there.media(event));
            assert_eq!(
                local.map(|update| update.phase),
                remote.map(|update| update.phase)
            );
        }
        assert_eq!(there.phase(), CallPhase::Active);
        there.check_video_queue();
        here.check_video_queue();

        // The desktop's side, with a pipeline of its own.
        let mut encoder = LocalMedia {
            video_pipe: Some(pipeline_with_a_running_camera()),
            ..LocalMedia::default()
        };
        let mut signals = Vec::new();
        while let Ok(request) = end.requests.try_recv() {
            let DeviceRequest::Signal(signal) = request else {
                panic!("signals only, not {request:?}");
            };
            encoder.signal("", signal.clone());
            signals.push(signal);
        }
        assert_eq!(
            signals,
            [
                EngineSignal::BecameActive,
                EngineSignal::KeyframeNeeded,
                EngineSignal::PeerReport(PeerReport {
                    audio: false,
                    video: true,
                    blocks: vec![ReportBlock {
                        ssrc: 9,
                        fraction_lost: 128,
                        jitter: 90,
                        extension: vec![0xab; 24],
                    }],
                    round_trip: None,
                    feedback: Vec::new(),
                }),
                EngineSignal::SendDrops,
                EngineSignal::Heartbeat { active: true },
            ]
        );
        let rate = |media: &LocalMedia| media.video_pipe.as_ref().unwrap().rate();
        assert_eq!(rate(&encoder).bitrate, rate(&here).bitrate);
        assert!(rate(&encoder).bitrate < crate::video_rate::START_BITRATE);

        // The peer hangs up: the desktop's queues close, and its devices go.
        assert_eq!(
            there.signaling(&terminate(None)).map(|update| update.phase),
            Some(CallPhase::Ended)
        );
        assert_eq!(end.microphone(vec![0; 960]), Fed::Closed);
        assert!(end.request().await.is_none());
    }
}
