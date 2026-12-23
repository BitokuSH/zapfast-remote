//! Fuzz-style tests on the stable toolchain (step 7.1): valid input,
//! changed at random, handed to what reads the network.
//!
//! Each target is an ordinary test. An ordinary run does a fixed number of
//! rounds, the same ones each time; `ZAPFAST_FUZZ_SECONDS` makes it go on for
//! that long instead, as CI does. A round depends only on the seed and its
//! number, so a failure, which names both, is run again alone:
//!
//! ```sh
//! ZAPFAST_FUZZ_SECONDS=600 cargo test --release --all-features --lib fuzz_ -- --nocapture
//! ZAPFAST_FUZZ_SEED=1 ZAPFAST_FUZZ_ROUND=4711 cargo test ... fuzz_codec
//! ```
//!
//! What a target checks beside not panicking is written at each. Panics are
//! what matters most: the release build aborts on one, so one message would
//! take every account down.

use std::time::{Duration, Instant};

pub(crate) use super::codec::tests::Rng;

/// Bytes that mean something to a parser: limits, and MessagePack's markers.
const TELLING: &[u8] = &[
    0x00, 0x01, 0x7f, 0x80, 0x90, 0xa0, 0xc0, 0xc1, 0xc2, 0xc4, 0xc6, 0xca, 0xcb, 0xcf, 0xd3, 0xd9,
    0xdb, 0xdc, 0xdd, 0xde, 0xdf, 0xe0, 0xff,
];

fn variable(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

thread_local! {
    static PANICS: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Counts this thread's panics, those that a library catches again included:
/// the release build does not get as far as catching one.
fn count_panics() {
    static HOOK: std::sync::Once = std::sync::Once::new();
    HOOK.call_once(|| {
        let before = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |panic| {
            PANICS.with(|panics| panics.set(panics.get() + 1));
            before(panic);
        }));
    });
}

/// Names the round a panic happened in.
struct Round {
    target: &'static str,
    seed: u64,
    round: u64,
}

impl Drop for Round {
    fn drop(&mut self) {
        if std::thread::panicking() {
            eprintln!(
                "fuzz_{}: failed at ZAPFAST_FUZZ_SEED={} ZAPFAST_FUZZ_ROUND={}",
                self.target, self.seed, self.round
            );
        }
    }
}

/// Runs `round` of `target` with a generator of its own each time: `rounds`
/// times, or for as long as the environment says.
pub(crate) fn rounds(target: &'static str, rounds: u64, mut round: impl FnMut(&mut Rng)) {
    count_panics();
    let seed = variable("ZAPFAST_FUZZ_SEED").unwrap_or(1);
    let mut one = |number: u64| {
        let _named = Round {
            target,
            seed,
            round: number,
        };
        // Neighbouring numbers begin far apart.
        let mixed = (seed ^ number.wrapping_mul(0x9e37_79b9_7f4a_7c15)).wrapping_mul(0xbf58_476d);
        let mut rng = Rng::new(mixed);
        for _ in 0..4 {
            rng.next();
        }
        round(&mut rng);
        assert_eq!(PANICS.with(std::cell::Cell::get), 0, "a panic was caught");
    };
    if let Some(number) = variable("ZAPFAST_FUZZ_ROUND") {
        one(number);
        return;
    }
    let length = variable("ZAPFAST_FUZZ_SECONDS").map(Duration::from_secs);
    let began = Instant::now();
    let mut number = 0;
    while length.map_or(number < rounds, |length| began.elapsed() < length) {
        one(number);
        number += 1;
    }
    println!(
        "fuzz_{target}: {number} rounds in {} s, seed {seed}",
        began.elapsed().as_secs()
    );
}

/// One of `corpus`, changed in one to eight places, or now and then nothing
/// but noise.
pub(crate) fn mutated(rng: &mut Rng, corpus: &[Vec<u8>]) -> Vec<u8> {
    if rng.below(64) == 0 {
        return (0..rng.below(300)).map(|_| rng.next() as u8).collect();
    }
    let mut bytes = corpus[rng.below(corpus.len())].clone();
    for _ in 0..=rng.below(8) {
        if bytes.is_empty() {
            break;
        }
        let at = rng.below(bytes.len());
        let run = 1 + rng.below(16.min(bytes.len() - at));
        match rng.below(9) {
            0 => bytes[at] ^= 1 << rng.below(8),
            1 => bytes[at] = TELLING[rng.below(TELLING.len())],
            2 => bytes[at] = rng.next() as u8,
            3 => {
                bytes.drain(at..at + run);
            }
            4 => {
                let again = bytes[at..at + run].to_vec();
                bytes.splice(at..at, again);
            }
            5 => {
                let byte = TELLING[rng.below(TELLING.len())];
                bytes.splice(at..at, std::iter::repeat_n(byte, run));
            }
            6 => bytes[at..at + run].fill(0xff),
            7 => bytes.truncate(at),
            _ => {
                let other = &corpus[rng.below(corpus.len())];
                if !other.is_empty() {
                    let from = rng.below(other.len());
                    let to = (from + 1 + rng.below(64)).min(other.len());
                    bytes.splice(at..at, other[from..to].iter().copied());
                }
            }
        }
    }
    bytes
}

mod codec {
    use super::*;
    use crate::remote::codec::{self, Message, Reassembler, plain_extension};
    use crate::remote::convert::memory::{BlobTable, UploadTable};
    use crate::remote::convert::{
        ClientFiles, ServerFiles, command_for, event_from_broadcast, event_from_reply,
    };
    use crate::remote::pairing::PairingSecret;
    use crate::remote::wire::{Frame, RemoteAccountId};

    /// Bytes that decode encode again to a message that decodes the same;
    /// both ends' conversions take whatever decodes, and the client's never
    /// give the window a file outside its own cache.
    #[test]
    fn fuzz_codec() {
        let corpus = codec::tests::collected(crate::remote::wire::tests::every_frame);
        let mut chunks: Vec<Vec<u8>> = codec::chunks(3, &[7; 600])
            .map(|chunk| codec::encode_blob(&chunk).unwrap())
            .collect();
        chunks.extend(corpus);
        let corpus = chunks;
        let account = RemoteAccountId("1".into());
        let mut decoded = 0_u64;
        rounds("codec", 4_000, |rng| {
            let bytes = mutated(rng, &corpus);
            let Ok(message) = codec::decode(&bytes) else {
                return;
            };
            decoded += 1;
            if let Ok(again) = codec::encode(&message) {
                let second = codec::decode(&again).expect("what encodes decodes");
                assert_eq!(codec::encode(&second).unwrap(), again);
            }
            // Never a value of what it holds.
            let _ = format!("{message:?}");
            let mut blobs = BlobTable::new(
                account.clone(),
                std::path::Path::new("/srv/fixture"),
                std::path::Path::new("/desk/fixture"),
            );
            let mut uploads = UploadTable::default();
            match message {
                Message::Frame { frame, .. } => match frame {
                    Frame::Request(request) => {
                        let mut files = ServerFiles {
                            account: &account,
                            blobs: &mut blobs,
                            uploads: &mut uploads,
                        };
                        let _ = command_for(request, &mut files);
                    }
                    Frame::Notice(notice) => {
                        let mut files = ClientFiles {
                            account: &account,
                            cache: &blobs,
                            uploads: &mut uploads,
                        };
                        let _ = event_from_broadcast(notice.body, &mut files);
                    }
                    Frame::Reply(reply) => {
                        let mut files = ClientFiles {
                            account: &account,
                            cache: &blobs,
                            uploads: &mut uploads,
                        };
                        let _ = event_from_reply(reply.body, &mut files);
                    }
                    _ => {}
                },
                Message::Blob(chunk) => {
                    assert!(chunk.bytes.len() <= codec::BLOB_CHUNK);
                    if let Some(extension) = &chunk.extension
                        && plain_extension(extension)
                    {
                        let name = format!("f1.{extension}");
                        assert_eq!(std::path::Path::new(&name).components().count(), 1);
                    }
                    let mut whole = Reassembler::new(chunk.stream, 1 << 20);
                    let _ = whole.accept(chunk);
                    assert!(whole.received() <= 1 << 20);
                }
                Message::Media(_) => {}
            }
        });
        println!(
            "fuzz_codec: {} kinds of message, {decoded} changed ones still decoded",
            corpus.len()
        );
    }

    /// A pasted secret is read or refused, and one read is written the same.
    #[test]
    fn fuzz_pairing_secret() {
        use crate::remote::pairing::PairingCode;
        use crate::remote::tls::Fingerprint;
        let secret = PairingSecret::new(
            "server.example.org:47130",
            Fingerprint([5; 32]),
            PairingCode::from_bytes([9; 16]),
        )
        .unwrap();
        let corpus = [secret.to_text().as_bytes().to_vec()];
        rounds("pairing_secret", 4_000, |rng| {
            let bytes = mutated(rng, &corpus);
            let text = String::from_utf8_lossy(&bytes);
            if let Ok(read) = PairingSecret::parse(&text) {
                assert!(PairingSecret::parse(&read.to_text()) == Ok(read));
            }
        });
    }
}

// The server's end of the sound is in it.
#[cfg(feature = "server")]
mod media {
    use std::sync::Arc;

    use super::*;
    use crate::remote::codec::MediaPacket;
    use crate::remote::media::control::{Control, Have, Want};
    use crate::remote::media::hop::{Heard, Hop};
    use crate::remote::media::packet::{Keep, LINK, Packet, Sound};
    use crate::remote::media::playout::Playout;
    use crate::remote::media::queue::MediaQueue;
    use crate::remote::media::uplink::Uplink;
    use crate::remote::media::video::{MAX_UNIT, Unit, pieces};
    use crate::remote::media::voice::{SAMPLES, Voice, hum};

    /// A few packets of every kind, as both ends send them.
    fn packets() -> Vec<Vec<u8>> {
        let mut voice = Voice::new().unwrap();
        let mut packets: Vec<Packet> = (0..6)
            .filter_map(|index| voice.packet(&hum(index * SAMPLES, SAMPLES), index as u32 * 20))
            .map(Packet::Sound)
            .collect();
        for sequence in 0..4 {
            packets.extend(pieces(&Unit {
                sequence,
                source: 1,
                timestamp: sequence * 3_600,
                age_ms: 5,
                keyframe: sequence == 0,
                orientation: 1,
                sender: (sequence % 2 == 0).then(|| "200000000001@lid".into()),
                data: vec![7; 40 + 5_000 * sequence as usize],
            }));
        }
        let want = Want {
            id: 1,
            video: true,
            camera: true,
        };
        let have = Have {
            id: 1,
            camera: false,
            refused: Some("fixture".into()),
        };
        for control in [
            Control::Want(want),
            Control::Have(have),
            Control::Seen(Some("200000000001@lid".into())),
            Control::Undecodable,
            Control::Keyframe { behind: true },
        ] {
            packets.push(Packet::Control(control.encode().unwrap()));
        }
        packets.push(Packet::Keep(Keep {
            at_ms: 40,
            heard: Some((20, 3)),
        }));
        packets.push(Packet::Mark(9_000));
        packets.push(Packet::Took(9_000));
        packets.iter().map(Packet::encode).collect()
    }

    /// A stream of broken packets goes through each end's whole way: what
    /// decodes encodes to the same bytes, no picture is over its limit, the
    /// sound's frames keep their size, and nothing grows or stands still.
    #[test]
    fn fuzz_media() {
        let corpus = packets();
        // The timers of a hop need a runtime around them.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _inside = runtime.enter();
        rounds("media", 150, |rng| {
            let queue = Arc::new(MediaQueue::default());
            let mut hop = Hop::new(queue.clone(), 1);
            hop.use_connection();
            let mut uplink = Uplink::new().unwrap();
            let mut playout = Playout::new().unwrap();
            let began = Instant::now();
            for step in 0..60_u64 {
                let bytes = if rng.below(3) == 0 {
                    corpus[rng.below(corpus.len())].clone()
                } else {
                    mutated(rng, &corpus)
                };
                if let Some(packet) = Packet::decode(&bytes) {
                    let again = packet.encode();
                    assert_eq!(Packet::decode(&again), Some(packet));
                }
                if let Some(unit) = Unit::decode(&bytes) {
                    assert!(unit.data.len() <= MAX_UNIT);
                    assert_eq!(Unit::decode(&unit.encode()), Some(unit));
                }
                queue.heard(&MediaPacket {
                    stream: LINK,
                    packet: bytes.clone(),
                });
                let now = began + Duration::from_millis(step * 10 + rng.below(40) as u64);
                match hop.carried(&bytes) {
                    Heard::Sound(sound) => sounds(&mut uplink, &mut playout, sound, now),
                    Heard::Pictures(units) => {
                        assert!(units.iter().all(|unit| unit.data.len() <= MAX_UNIT));
                    }
                    _ => {}
                }
                let _ = uplink.flush(now);
                if let Some(slice) = playout.tick(now) {
                    assert_eq!(slice.len(), SAMPLES);
                }
                hop.tick();
            }
            let spent = began.elapsed();
            assert!(
                spent < Duration::from_secs(5),
                "{spent:?} for sixty packets"
            );
        });
    }

    fn sounds(uplink: &mut Uplink, playout: &mut Playout, sound: Sound, now: Instant) {
        for frame in uplink.push(sound.clone(), now) {
            assert_eq!(frame.len(), 3 * SAMPLES);
        }
        playout.push(sound, now);
    }
}

mod ticket {
    use super::*;
    use crate::remote::media::quic::Ticket;
    use crate::remote::wire::{DeviceId, Secret};

    /// The first bytes of a QUIC connection, before its token is known.
    #[test]
    fn fuzz_ticket() {
        let ticket = Ticket {
            device: DeviceId("12".into()),
            token: Secret::new("ab".repeat(32)),
        };
        let corpus = [ticket.encoded_for_test()];
        assert_eq!(Ticket::decode(&corpus[0]), Some(ticket));
        rounds("ticket", 4_000, |rng| {
            let bytes = mutated(rng, &corpus);
            if let Some(ticket) = Ticket::decode(&bytes) {
                assert!(ticket.device.0.len() + ticket.token.expose().len() <= bytes.len());
            }
        });
    }
}
