//! A call's devices on this computer: the microphone and speaker of [`super::media`], and the
//! camera, encoder and decoder of [`VideoPipeline`].

use std::time::Instant;

use anyhow::anyhow;

use super::media::FarEnd;
use super::ports::{
    AudioPath, AudioPorts, CallMedia, EngineSignal, MediaOpen, PeerReport, Pictures, VideoPorts,
    Waiting,
};
use super::{
    AudioInput, AudioOutput, RTCP_PAYLOAD_SPECIFIC, VideoPipeline, log_rate_change,
    missing_audio_device_off_thread, require_video,
};

/// This computer's devices, for a call of an account linked here.
#[derive(Default)]
pub struct LocalMedia {
    pub(super) mic: Option<AudioInput>,
    pub(super) speaker: Option<AudioOutput>,
    pub(super) video_pipe: Option<VideoPipeline>,
}

impl LocalMedia {
    /// What one of the peer's reports changes about the camera's rate.
    fn on_peer_report(&mut self, call_id: &str, report: &PeerReport) {
        let Some(pipe) = self.video_pipe.as_mut() else {
            return;
        };
        for item in &report.feedback {
            pipe.feedback.note(item.packet_type, item.fmt, &item.fci);
            // A PLI or a FIR: a picture the peer could not rebuild.
            if item.packet_type == 206 && matches!(item.fmt, 1 | 4) {
                pipe.rate.on_picture_lost(Instant::now());
            }
        }
        // The peer's native video report covers our video stream alone.
        if let Some(block) = report.video_block() {
            if !block.extension.is_empty() {
                pipe.report_extension.clone_from(&block.extension);
            }
            pipe.peer_jitter = Some(block.jitter);
        }
        if let Some(round_trip) = report.round_trip
            && let Some(change) = pipe.rate.on_round_trip(round_trip, Instant::now())
        {
            log_rate_change(call_id, change);
        }
        let blocks: Vec<(u32, u8)> = report
            .blocks
            .iter()
            .map(|block| (block.ssrc, block.fraction_lost))
            .collect();
        let estimates: Vec<u32> = report
            .feedback
            .iter()
            .filter(|item| item.packet_type == RTCP_PAYLOAD_SPECIFIC && item.fmt == 15)
            .filter_map(|item| crate::video_rate::remb_bitrate(&item.fci))
            .collect();
        if let Some(change) = pipe.on_rtcp(report.audio, report.video, &blocks, &estimates) {
            log_rate_change(call_id, change);
        }
        // After the estimates, so that a path falling short is capped at what it carries
        // even when the same packet's REMB says more.
        if let Some(block) = report.video_block()
            && let Some(receiving) = crate::video_rate::peer_receiving(&block.extension)
            && let Some(change) = pipe.on_peer_receiving(receiving)
        {
            log_rate_change(call_id, change);
        }
    }
}

impl CallMedia for LocalMedia {
    fn prepare(&mut self, open: MediaOpen) -> Waiting<'_, Option<Pictures>> {
        Box::pin(async move {
            if let Some(missing) =
                missing_audio_device_off_thread(open.microphone, open.speaker).await
            {
                return Err(anyhow!("no {missing} is available; a call needs one"));
            }
            // Video first: a camera or encoder that will not start refuses the call before any
            // stream exists and before the peer is rung or answered, because a video call must not
            // silently become voice.
            let mut frames = None;
            if open.video {
                match VideoPipeline::start(open.camera, &open.call_id).await {
                    Ok((pipeline, pictures)) => {
                        self.video_pipe = Some(pipeline);
                        frames = Some(pictures);
                    }
                    Err(error) => log::warn!("[CALL] video pipeline could not start: {error}"),
                }
            }
            require_video(open.video, frames.is_some())?;
            Ok(frames)
        })
    }

    fn open_audio(&mut self, microphone: Option<String>, speaker: Option<String>) -> AudioPorts {
        let far_end = FarEnd::new();
        let (mic, microphone) = AudioInput::spawn(microphone, &far_end);
        let (output, speaker) = AudioOutput::spawn(speaker, &far_end);
        self.mic = Some(mic);
        self.speaker = Some(output);
        AudioPorts {
            microphone,
            speaker,
        }
    }

    fn is_open(&self) -> bool {
        self.mic.is_some() || self.speaker.is_some() || self.video_pipe.is_some()
    }

    fn has_video(&self) -> bool {
        self.video_pipe.is_some()
    }

    fn video_ports(&self) -> Option<VideoPorts> {
        self.video_pipe.as_ref().map(|pipe| VideoPorts {
            source: pipe.source(),
            sink: pipe.sink(),
        })
    }

    fn start_video(&mut self, camera: Option<String>, call_id: &str) -> Waiting<'_, Pictures> {
        let call_id = call_id.to_owned();
        Box::pin(async move {
            let (pipe, frames) = VideoPipeline::start(camera, &call_id).await?;
            self.video_pipe = Some(pipe);
            Ok(frames)
        })
    }

    fn stop_video(&mut self) {
        if let Some(mut pipe) = self.video_pipe.take() {
            pipe.shutdown();
        }
    }

    fn camera_running(&self) -> bool {
        self.video_pipe
            .as_ref()
            .is_some_and(VideoPipeline::camera_running)
    }

    fn resume_camera(&mut self, camera: Option<String>) -> Waiting<'_, ()> {
        Box::pin(async move {
            match self.video_pipe.as_mut() {
                Some(pipe) => pipe.resume_camera(camera).await,
                None => Err(anyhow!("this call has no video")),
            }
        })
    }

    fn pause_camera(&mut self) {
        if let Some(pipe) = self.video_pipe.as_mut() {
            pipe.pause_camera();
        }
    }

    fn signal(&mut self, call_id: &str, signal: EngineSignal) {
        if let EngineSignal::PeerReport(report) = &signal {
            self.on_peer_report(call_id, report);
            return;
        }
        let Some(pipe) = self.video_pipe.as_mut() else {
            return;
        };
        let change = match signal {
            EngineSignal::KeyframeNeeded => {
                pipe.force_keyframe();
                None
            }
            EngineSignal::PeerReport(_) => None,
            EngineSignal::SendDrops => pipe.on_send_drops(),
            EngineSignal::FecSent { bytes } => {
                pipe.on_fec_sent(bytes);
                None
            }
            EngineSignal::BecameActive => {
                pipe.rate_share.take_queue_drops();
                None
            }
            // Only once the call is up: while the peer's phone rings nothing drains the queue
            // yet, and what overflows then says nothing about the path.
            EngineSignal::Heartbeat { active } => {
                if pipe.rate_share.take_queue_drops() > 0 && active {
                    pipe.on_capture_drops()
                } else {
                    None
                }
            }
        };
        if let Some(change) = change {
            log_rate_change(call_id, change);
        }
    }

    fn stream_changed(&self) {
        if let Some(speaker) = &self.speaker {
            speaker.relink();
        }
    }

    fn bind_microphone(&self, device: Option<String>) {
        if let Some(mic) = &self.mic {
            mic.bind(device);
        }
    }

    fn bind_speaker(&self, device: Option<String>) {
        if let Some(speaker) = &self.speaker {
            speaker.bind(device);
        }
    }

    fn set_speaker_muted(&self, muted: bool) {
        if let Some(speaker) = &self.speaker {
            speaker.set_muted(muted);
        }
    }

    fn speaker_muted(&self) -> bool {
        self.speaker.as_ref().is_some_and(AudioOutput::is_muted)
    }

    fn microphone_fell_back(&self) -> bool {
        self.mic.as_ref().is_some_and(AudioInput::fell_back)
    }

    fn speaker_fell_back(&self) -> bool {
        self.speaker.as_ref().is_some_and(AudioOutput::fell_back)
    }

    fn audio_path(&self) -> AudioPath {
        AudioPath {
            mic_opens: self.mic.as_ref().map_or(0, AudioInput::opens),
            speaker_opens: self.speaker.as_ref().map_or(0, AudioOutput::opens),
            speaker_stalls: self.speaker.as_ref().map_or(0, AudioOutput::stalls),
            speaker_restarts: self.speaker.as_ref().map_or(0, AudioOutput::restarts),
        }
    }

    fn log_video(&self, call_id: &str, marker: &str, fec_packets: u32, fec_bytes: u64) {
        let Some(pipe) = &self.video_pipe else {
            return;
        };
        let rate = pipe.rate();
        let feedback = pipe.feedback;
        let (round_trip, floor) = pipe.rate.round_trips();
        let counts = pipe.diag.counters.take();
        let millis = |time: Option<std::time::Duration>| {
            time.map_or_else(|| "none".to_owned(), |time| time.as_millis().to_string())
        };
        log::info!(
            "[CALL] video send call_id={} at={} bitrate_kbps={} picture={} max_fps={} \
             peer_nacked_packets={} peer_plis={} peer_firs={} peer_estimates={} \
             peer_estimate_kbps={} rtt_ms={} rtt_floor_ms={} peer_jitter_ms={} \
             peer_report_extension={} encoded_frames={} keyframes={} largest_keyframe_kb={} \
             peer_frames_decoded={} peer_frames_undecodable={} encoder_kbps={} \
             fec_packets_total={} fec_kb_total={}",
            call_id,
            marker,
            rate.bitrate / 1000,
            rate.tier().name,
            rate.tier().fps,
            feedback.nacked_packets,
            feedback.picture_loss,
            feedback.full_intra,
            feedback.estimates,
            feedback
                .last_estimate
                .map_or_else(|| "none".to_owned(), |bps| (bps / 1000).to_string()),
            millis(round_trip),
            millis(floor),
            pipe.peer_jitter
                .map_or_else(|| "none".to_owned(), |ticks| (ticks / 90).to_string()),
            crate::settings::hex(&pipe.report_extension),
            counts.sent_frames,
            counts.sent_keyframes,
            counts.largest_keyframe / 1024,
            counts.decoded,
            counts.undecodable,
            pipe.rate_share.encoder_bitrate(rate) / 1000,
            fec_packets,
            fec_bytes / 1024,
        );
    }

    fn shutdown(&mut self) {
        self.stop_video();
        if let Some(mut mic) = self.mic.take() {
            mic.stop();
        }
        if let Some(mut speaker) = self.speaker.take() {
            speaker.stop();
        }
    }
}
