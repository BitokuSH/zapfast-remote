//! A call's devices on this computer: the microphone and speaker of [`super::media`], and the
//! camera, encoder and decoder of [`VideoPipeline`].

use anyhow::anyhow;

use super::media::FarEnd;
use super::ports::{
    AudioPath, AudioPorts, CallMedia, EngineSignal, MediaOpen, Pictures, VideoPorts, Waiting,
};
use super::{
    AudioInput, AudioOutput, VideoPipeline, missing_audio_device_off_thread, require_video,
};

/// This computer's devices, for a call of an account linked here.
#[derive(Default)]
pub struct LocalMedia {
    pub(super) mic: Option<AudioInput>,
    pub(super) speaker: Option<AudioOutput>,
    pub(super) video_pipe: Option<VideoPipeline>,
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
        if let Some(pipe) = self.video_pipe.as_mut() {
            pipe.signal(call_id, signal);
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
        if let Some(pipe) = &self.video_pipe {
            pipe.log_send(call_id, marker, fec_packets, fec_bytes);
        }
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
