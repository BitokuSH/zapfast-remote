//! What the two ends of a call's media tell each other beside the sound and
//! the pictures (ADR-010, step 6.4): what the engine asks of the desktop's
//! camera, what became of it, and the engine's word on how the video goes.
//!
//! It must all arrive and in order, so it has a stream of its own over QUIC
//! and a place before everything else on the connection. A call that moves
//! from one to the other may lose what was under way: what must not be lost
//! ([`Want`]) is said again until it is answered, and doing it twice is
//! doing it once.
//!
//! Some of it names people on a group call, so nothing here has a `Debug`
//! that shows it.

use serde::{Deserialize, Serialize};

use super::packet::MAX_PIECE;
use crate::calls::signals::EngineSignal;

/// The most bytes a message takes.
pub const MAX_CONTROL: usize = MAX_PIECE;

/// The longest reason a desktop gives.
const MAX_REASON: usize = 200;

/// What of its camera the call wants from the desktop.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Want {
    /// Counts up with every change, so an answer names what it answers.
    pub id: u32,
    /// The call has video: the peer's pictures are decoded.
    pub video: bool,
    /// And ours are taken.
    pub camera: bool,
}

/// The desktop's word on a [`Want`], and on a camera that stopped by itself
/// later.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Have {
    pub id: u32,
    pub camera: bool,
    /// Why what was wanted could not be, in words for the person.
    pub refused: Option<String>,
}

/// One message.
#[derive(Clone, PartialEq, Serialize, Deserialize)]
pub enum Control {
    /// To the desktop.
    Want(Want),
    Signal(EngineSignal),
    /// To the server.
    Have(Have),
    /// The peer's picture is on the screen, or on a group call this
    /// member's.
    Seen(Option<String>),
    /// The peer's picture cannot be decoded without a keyframe.
    Undecodable,
    /// To the end whose video this is: it cannot go on without a keyframe.
    /// `behind` when the engine could not keep up with it.
    Keyframe {
        behind: bool,
    },
}

impl Control {
    /// `None` for one too long to send, which nothing here makes.
    pub fn encode(&self) -> Option<Vec<u8>> {
        let bytes = rmp_serde::to_vec(self).ok()?;
        (bytes.len() <= MAX_CONTROL).then_some(bytes)
    }

    pub fn decode(bytes: &[u8]) -> Option<Self> {
        if bytes.len() > MAX_CONTROL {
            return None;
        }
        rmp_serde::from_slice(bytes).ok()
    }
}

/// `reason`, short enough to send.
pub fn reason(reason: &str) -> String {
    reason.chars().take(MAX_REASON).collect()
}

/// A peer's report as it may cross: it came from the network, and what is
/// read of it is short.
pub fn bounded(signal: EngineSignal) -> EngineSignal {
    let EngineSignal::PeerReport(mut report) = signal else {
        return signal;
    };
    report.blocks.truncate(8);
    for block in &mut report.blocks {
        block.extension.truncate(64);
    }
    report.feedback.truncate(16);
    for item in &mut report.feedback {
        item.fci.truncate(64);
    }
    EngineSignal::PeerReport(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::calls::signals::{Feedback, PeerReport, ReportBlock};

    #[test]
    fn messages_round_trip_and_a_huge_report_is_cut() {
        let huge = EngineSignal::PeerReport(PeerReport {
            audio: false,
            video: true,
            blocks: vec![
                ReportBlock {
                    extension: vec![255; 5_000],
                    ..ReportBlock::default()
                };
                100
            ],
            round_trip: Some(std::time::Duration::from_millis(41)),
            feedback: vec![
                Feedback {
                    fci: vec![255; 5_000],
                    ..Feedback::default()
                };
                100
            ],
        });
        assert!(Control::Signal(huge.clone()).encode().is_none());
        let messages = [
            Control::Want(Want {
                id: 3,
                video: true,
                camera: false,
            }),
            Control::Signal(bounded(huge)),
            Control::Signal(EngineSignal::KeyframeNeeded),
            Control::Have(Have {
                id: 3,
                camera: true,
                refused: Some(reason(&"é".repeat(500))),
            }),
            Control::Seen(None),
            Control::Seen(Some("sender-fixture".into())),
            Control::Undecodable,
            Control::Keyframe { behind: true },
        ];
        for message in messages {
            let bytes = message.encode().expect("short enough");
            assert!(Control::decode(&bytes) == Some(message));
        }
        assert!(Control::decode(&[0xc1; 9]).is_none());
        assert!(Control::decode(&vec![0; MAX_CONTROL + 1]).is_none());
    }
}
