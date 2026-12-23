//! What the engine tells a call's encoder and decoder, and what the encoder makes of it.
//!
//! The signals are plain numbers, so they also cross to a desktop whose engine is on a server
//! ([`crate::remote`]): the camera's rate control runs beside the encoder either way.

use std::time::Instant;

use serde::{Deserialize, Serialize};

use super::{RTCP_PAYLOAD_SPECIFIC, VideoPipeline, log_rate_change};

/// What the engine tells the encoder and the decoder, wherever they run.
///
/// The camera's rate follows the peer's own reports, and the rate control sits beside the encoder,
/// so the reports are read here and the numbers handed over.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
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
    /// Whose tile a group call's `sender` has, as the call's own updates name the person. Only a
    /// desktop away from the engine is told: beside it the worker finds the tile itself.
    Tile { sender: String, id: String },
}

/// One RTCP packet, reduced to what the rate control and the log read.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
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
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ReportBlock {
    pub ssrc: u32,
    pub fraction_lost: u8,
    pub jitter: u32,
    /// WhatsApp's own extension to the block ([`crate::video_rate::peer_receiving`]).
    pub extension: Vec<u8>,
}

/// One feedback message: a NACK, a picture lost, a receiver estimate.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Feedback {
    pub packet_type: u8,
    pub fmt: u8,
    pub fci: Vec<u8>,
}

impl PeerReport {
    /// Reads the report in `event`; `None` when it is some other event.
    #[cfg(feature = "engine")]
    pub fn of(event: &whatsapp_rust::voip::CallEvent) -> Option<Self> {
        let whatsapp_rust::voip::CallEvent::RtcpReceived {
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

impl VideoPipeline {
    /// What the engine learned, for the encoder and its rate. `call_id` is for the log.
    pub fn signal(&mut self, call_id: &str, signal: EngineSignal) {
        if let EngineSignal::PeerReport(report) = &signal {
            self.on_peer_report(call_id, report);
            return;
        }
        let change = match signal {
            EngineSignal::KeyframeNeeded => {
                self.force_keyframe();
                None
            }
            EngineSignal::PeerReport(_) | EngineSignal::Tile { .. } => None,
            EngineSignal::SendDrops => self.on_send_drops(),
            EngineSignal::FecSent { bytes } => {
                self.on_fec_sent(bytes);
                None
            }
            EngineSignal::BecameActive => {
                self.rate_share.take_queue_drops();
                None
            }
            // Only once the call is up: while the peer's phone rings nothing drains the queue
            // yet, and what overflows then says nothing about the path.
            EngineSignal::Heartbeat { active } => {
                if self.rate_share.take_queue_drops() > 0 && active {
                    self.on_capture_drops()
                } else {
                    None
                }
            }
        };
        if let Some(change) = change {
            log_rate_change(call_id, change);
        }
    }

    /// What one of the peer's reports changes about the camera's rate.
    fn on_peer_report(&mut self, call_id: &str, report: &PeerReport) {
        for item in &report.feedback {
            self.feedback.note(item.packet_type, item.fmt, &item.fci);
            // A PLI or a FIR: a picture the peer could not rebuild.
            if item.packet_type == 206 && matches!(item.fmt, 1 | 4) {
                self.rate.on_picture_lost(Instant::now());
            }
        }
        // The peer's native video report covers our video stream alone.
        if let Some(block) = report.video_block() {
            if !block.extension.is_empty() {
                self.report_extension.clone_from(&block.extension);
            }
            self.peer_jitter = Some(block.jitter);
        }
        if let Some(round_trip) = report.round_trip
            && let Some(change) = self.rate.on_round_trip(round_trip, Instant::now())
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
        if let Some(change) = self.on_rtcp(report.audio, report.video, &blocks, &estimates) {
            log_rate_change(call_id, change);
        }
        // After the estimates, so that a path falling short is capped at what it carries
        // even when the same packet's REMB says more.
        if let Some(block) = report.video_block()
            && let Some(receiving) = crate::video_rate::peer_receiving(&block.extension)
            && let Some(change) = self.on_peer_receiving(receiving)
        {
            log_rate_change(call_id, change);
        }
    }

    /// Where the camera's encoded frames wait for whatever sends them.
    #[cfg(feature = "remote")]
    pub fn camera_frames(&self) -> async_channel::Receiver<super::TimedVideoFrame> {
        self.line.rx.clone()
    }

    /// Where the peer's encoded frames go to be decoded.
    #[cfg(feature = "remote")]
    pub fn decoder(&self) -> async_channel::Sender<super::VideoFrame> {
        self.remote_tx.clone()
    }

    /// A frame of the camera's was let go after it left the encoder, on the way to the engine or
    /// because the engine was behind.
    #[cfg(feature = "remote")]
    pub fn let_go(&mut self) {
        self.rate_share.note_queue_drop();
    }

    /// The way to an engine on another machine, looked at once in a while: `queued` is how long
    /// frames stand in a queue on it, when that is known. Frames let go since the last time cut the
    /// rate if the call is `active`, as the heartbeat does beside the engine, only sooner.
    #[cfg(feature = "remote")]
    pub fn on_way(&mut self, queued: Option<std::time::Duration>, active: bool) {
        let now = Instant::now();
        let dropped = self.rate_share.take_queue_drops() > 0 && active;
        let change = if dropped {
            self.on_capture_drops()
        } else {
            queued
                .filter(|_| active)
                .and_then(|queued| self.rate.on_queue(queued, now))
        };
        if let Some(change) = change {
            log_rate_change("", change);
        }
    }

    /// Logs what the video direction did, beside the FEC the engine sent.
    pub fn log_send(&self, call_id: &str, marker: &str, fec_packets: u32, fec_bytes: u64) {
        let rate = self.rate();
        let feedback = self.feedback;
        let (round_trip, floor) = self.rate.round_trips();
        let counts = self.diag.counters.take();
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
            self.peer_jitter
                .map_or_else(|| "none".to_owned(), |ticks| (ticks / 90).to_string()),
            crate::settings::hex(&self.report_extension),
            counts.sent_frames,
            counts.sent_keyframes,
            counts.largest_keyframe / 1024,
            counts.decoded,
            counts.undecodable,
            self.rate_share.encoder_bitrate(rate) / 1000,
            fec_packets,
            fec_bytes / 1024,
        );
    }
}
