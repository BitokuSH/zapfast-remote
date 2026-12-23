//! Codec tests: round trips, limits, chunking, and fuzz-style loops with a
//! fixed-seed generator (no new tooling; `cargo fuzz` would be the long-term
//! tool, see the phase 1 plan).
//!
//! [`exercise`] is also called for every frame the wire and conversion tests
//! build, so each sample they hold crosses the codec too.

use super::*;
use crate::remote::wire::{
    Action, Broadcast, ChangeSeq, DeviceAuth, DeviceId, Frame, FrameError, Hello, Notice, Ping,
    RemoteAccountId, Reply, ReplyBody, Request, RequestBody, RequestId, Secret,
};

/// A tiny xorshift generator, so a failure repeats.
pub(crate) struct Rng(u64);

impl Rng {
    pub(crate) fn new(seed: u64) -> Self {
        Self(seed | 1)
    }

    pub(crate) fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub(crate) fn below(&mut self, bound: usize) -> usize {
        (self.next() % bound.max(1) as u64) as usize
    }
}

/// Feeds `input` to the decoder; whatever comes back is fine except a panic,
/// and a value that decodes must encode and decode to the same bytes again.
fn decode_survives(input: &[u8]) {
    if let Ok(message) = decode(input)
        && let Ok(again) = encode(&message)
    {
        let second = decode(&again).expect("what encodes decodes");
        assert_eq!(encode(&second).unwrap(), again);
    }
}

thread_local! {
    /// What [`exercise`] saw encoded on this thread, while [`collected`] runs.
    static SEEN: std::cell::RefCell<Option<Vec<Vec<u8>>>> = const { std::cell::RefCell::new(None) };
}

/// The encoded frames `samples` exercises, this module's own first: what the
/// fuzz tests begin from.
pub(crate) fn collected(more: impl FnOnce()) -> Vec<Vec<u8>> {
    SEEN.with(|seen| *seen.borrow_mut() = Some(Vec::new()));
    samples().iter().for_each(exercise);
    more();
    SEEN.with(|seen| seen.borrow_mut().take())
        .unwrap_or_default()
}

/// Round trip and stability of one frame, then a light mutation pass.
pub(crate) fn exercise(frame: &Frame) {
    let encoded = match encode_frame(frame) {
        Ok(encoded) => encoded,
        Err(CodecError::TooLarge { .. }) => return,
        Err(error) => panic!("{error}"),
    };
    SEEN.with(|seen| {
        if let Some(seen) = &mut *seen.borrow_mut() {
            seen.push(encoded.clone());
        }
    });
    let (channel, decoded) = decode_frame(&encoded).expect("decodes");
    assert_eq!(channel, Channel::of(frame));
    // Compared as JSON, which drops what serde skips (a poll's votes) on both.
    assert_eq!(
        serde_json::to_value(&decoded).unwrap(),
        serde_json::to_value(frame).unwrap()
    );
    assert_eq!(encode_frame(&decoded).unwrap(), encoded);
    mutate(&encoded, 24);
}

/// Truncations, bit flips and a header lying about its length.
fn mutate(encoded: &[u8], flips: usize) {
    let mut rng = Rng::new(encoded.len() as u64 * 2_654_435_761 + 7);
    let step = (encoded.len() / 64).max(1);
    for cut in (0..encoded.len()).step_by(step) {
        let result = decode(&encoded[..cut]);
        assert!(result.is_err(), "a truncation at {cut} decoded");
        decode_survives(&encoded[..cut]);
    }
    for _ in 0..flips {
        let mut copy = encoded.to_vec();
        let at = rng.below(copy.len());
        copy[at] ^= 1 << rng.below(8);
        decode_survives(&copy);
    }
}

fn account() -> RemoteAccountId {
    RemoteAccountId("1".into())
}

fn sample_message() -> crate::model::Message {
    crate::model::Message {
        id: "ABC".into(),
        chat: "123@s.whatsapp.net".into(),
        sender: "123@s.whatsapp.net".into(),
        sender_name: Some("Sample".into()),
        from_me: false,
        timestamp: 1_700_000_000,
        history_order: Some(3),
        content: crate::model::Content::text("hello"),
        status: crate::model::Delivery::Read,
        delivered_at: Some(1_700_000_001),
        read_at: None,
        quoted: None,
        reactions: Vec::new(),
        edited: false,
        mentions: Vec::new(),
        forwarded: false,
        thumbnail: Some((0..=255).cycle().take(4096).collect()),
    }
}

fn samples() -> Vec<Frame> {
    let hello = |auth| {
        Frame::Hello(Hello::new(
            "1.0.0",
            auth,
            crate::i18n::Locale::default(),
            Some("Desk".into()),
        ))
    };
    vec![
        hello(DeviceAuth::Pairing {
            code: Secret::new("pairing-code"),
        }),
        hello(DeviceAuth::Device {
            device_id: DeviceId("d1".into()),
            key: Secret::new("device-key"),
        }),
        Frame::Ping(Ping { seq: u64::MAX }),
        Frame::Error(FrameError::Malformed),
        Frame::Request(Request {
            id: RequestId(9),
            account: Some(account()),
            body: RequestBody::Action(Action::SendImage {
                chat: "123@s.whatsapp.net".into(),
                width: 16,
                height: 16,
                rgba: vec![0xAB; 16 * 16 * 4],
                view_once: false,
                caption: Some("caption".into()),
                mentions: Vec::new(),
                quoting: None,
            }),
        }),
        Frame::Notice(Notice {
            account: account(),
            after_change: Some(ChangeSeq(42)),
            body: Broadcast::Messages {
                chat: "123@s.whatsapp.net".into(),
                messages: vec![sample_message(), sample_message()],
                older: false,
                complete: true,
            },
        }),
        Frame::Reply(Reply {
            id: RequestId(1),
            body: ReplyBody::Info("saved".into()),
        }),
    ]
}

#[test]
fn samples_round_trip_and_are_stable() {
    for frame in samples() {
        exercise(&frame);
    }
}

#[test]
fn channels_follow_the_frame() {
    let frames = samples();
    let notice = frames
        .iter()
        .find(|frame| matches!(frame, Frame::Notice(_)))
        .unwrap();
    assert_eq!(encode_frame(notice).unwrap()[0], Channel::Replication as u8);
    assert_eq!(encode_frame(&frames[2]).unwrap()[0], Channel::Control as u8);
    // A frame may be sent on either of the two frame channels, never on blobs.
    let on = |channel| {
        encode(&Message::Frame {
            channel,
            frame: frames[2].clone(),
        })
    };
    assert!(on(Channel::Replication).is_ok());
    assert_eq!(on(Channel::Blob).unwrap_err(), CodecError::WrongChannel);
}

#[test]
fn fields_are_named_and_unknown_ones_are_ignored() {
    #[derive(Serialize)]
    struct Future {
        seq: u64,
        added_later: String,
    }
    #[derive(Serialize)]
    enum FutureFrame {
        Ping(Future),
    }
    let mut bytes = vec![Channel::Control as u8];
    bytes.extend(
        rmp_serde::to_vec_named(&FutureFrame::Ping(Future {
            seq: 5,
            added_later: "ignored".into(),
        }))
        .unwrap(),
    );
    match decode_frame(&bytes).unwrap().1 {
        Frame::Ping(ping) => assert_eq!(ping.seq, 5),
        other => panic!("{other:?}"),
    }
    // The name is on the wire, so a reordering cannot swap two fields.
    let ping = encode_frame(&Frame::Ping(Ping { seq: 1 })).unwrap();
    assert!(ping.windows(3).any(|window| window == b"seq"));
}

#[test]
fn byte_fields_are_bin_and_smaller_than_sequences() {
    let message = sample_message();
    let frame = Frame::Notice(Notice {
        account: account(),
        after_change: None,
        body: Broadcast::Messages {
            chat: message.chat.clone(),
            messages: vec![message],
            older: false,
            complete: false,
        },
    });
    let bin = encode_frame(&frame).unwrap();
    // The same frame with the thumbnail as a plain sequence.
    let mut plain = vec![Channel::Replication as u8];
    plain.extend(rmp_serde::to_vec_named(&serde_json::to_value(&frame).unwrap()).unwrap());
    println!(
        "thumbnail frame: bin {} bytes, sequence {} bytes",
        bin.len(),
        plain.len()
    );
    assert!(bin.len() + 1500 < plain.len());
}

#[test]
fn limits_are_enforced_before_parsing() {
    let huge = vec![Channel::Control as u8; MAX_FRAME + 1];
    assert_eq!(
        decode(&huge).unwrap_err(),
        CodecError::TooLarge {
            len: MAX_FRAME + 1,
            max: MAX_FRAME
        }
    );
    let mut blob = vec![Channel::Blob as u8];
    blob.resize(MAX_BLOB_MESSAGE + 1, 0);
    assert!(matches!(decode(&blob), Err(CodecError::TooLarge { .. })));
    assert_eq!(decode(&[]).unwrap_err(), CodecError::Empty);
    assert_eq!(
        decode(&[9, 1, 2]).unwrap_err(),
        CodecError::UnknownChannel(9)
    );
    assert_eq!(decode(&[255]).unwrap_err(), CodecError::UnknownChannel(255));

    // An encode over the limit is refused: a control frame carrying too much.
    let big = Frame::Request(Request {
        id: RequestId(1),
        account: None,
        body: RequestBody::Action(Action::SetProfilePicture(vec![0; MAX_FRAME])),
    });
    assert!(matches!(
        encode_frame(&big),
        Err(CodecError::TooLarge { .. })
    ));
    let chunk = BlobChunk {
        stream: 1,
        offset: 0,
        total: None,
        extension: None,
        bytes: vec![0; BLOB_CHUNK + 1],
    };
    assert!(matches!(
        encode_blob(&chunk),
        Err(CodecError::ChunkTooLarge { .. })
    ));
    // The longest extension and the largest numbers still fit the overhead.
    let max = BlobChunk {
        stream: u64::MAX,
        offset: u64::MAX,
        total: Some(u64::MAX),
        extension: Some("x".repeat(MAX_EXTENSION)),
        bytes: vec![7; BLOB_CHUNK],
    };
    let encoded = encode_blob(&max).unwrap();
    assert!(encoded.len() <= MAX_BLOB_MESSAGE);
    assert!(
        matches!(decode(&encoded), Ok(Message::Blob(chunk)) if chunk.bytes.len() == BLOB_CHUNK)
    );
}

#[test]
fn truncated_and_trailing_data_are_refused() {
    let encoded = encode_frame(&Frame::Ping(Ping { seq: 3 })).unwrap();
    assert_eq!(
        decode(&encoded[..encoded.len() - 1]).unwrap_err(),
        CodecError::Truncated
    );
    let mut longer = encoded.clone();
    longer.push(0);
    assert_eq!(decode(&longer).unwrap_err(), CodecError::Trailing);
    // A blob tag on a frame body, and the other way round.
    let mut wrong = encoded;
    wrong[0] = Channel::Blob as u8;
    assert!(decode(&wrong).is_err());
    let chunk = encode_blob(&BlobChunk {
        stream: 1,
        offset: 0,
        total: Some(0),
        extension: None,
        bytes: Vec::new(),
    })
    .unwrap();
    let mut as_frame = chunk;
    as_frame[0] = Channel::Control as u8;
    assert!(decode(&as_frame).is_err());
}

#[test]
fn a_calls_sound_round_trips_unread() {
    for packet in [Vec::new(), vec![1, 2, 3], vec![9; 1100]] {
        let sound = MediaPacket {
            stream: 0x0102_0304,
            packet,
        };
        let encoded = encode(&Message::Media(sound.clone())).unwrap();
        assert_eq!(encoded.len(), 5 + sound.packet.len(), "its number and tag");
        assert!(!format!("{sound:?}").contains("1, 2, 3"));
        let Ok(Message::Media(decoded)) = decode(&encoded) else {
            panic!("a packet");
        };
        assert_eq!(decoded, sound);
    }
    assert!(decode(&[Channel::Media as u8, 0, 0]).is_err(), "no number");
    let long = MediaPacket {
        stream: 0,
        packet: vec![0; MAX_MEDIA_MESSAGE],
    };
    assert!(encode(&Message::Media(long)).is_err());
    assert!(decode(&vec![Channel::Media as u8; MAX_MEDIA_MESSAGE + 1]).is_err());
}

#[test]
fn errors_never_show_payloads() {
    let secret = "very-secret-device-key";
    let mut frame = encode_frame(&samples()[1]).unwrap();
    let at = frame
        .windows(secret.len().min(10))
        .position(|window| window == &b"device-key"[..window.len().min(10)])
        .unwrap();
    frame[at] ^= 0xFF; // corrupt inside the key's string
    frame.truncate(frame.len() - 1);
    let error = decode(&frame).unwrap_err();
    for text in [format!("{error}"), format!("{error:?}")] {
        assert!(!text.contains("key") && !text.contains("secret"), "{text}");
    }
    let chunk = BlobChunk {
        stream: 1,
        offset: 0,
        total: None,
        extension: None,
        bytes: b"private".to_vec(),
    };
    assert!(!format!("{chunk:?}").contains("private"));
}

#[test]
fn chunking_covers_the_file_exactly() {
    let data: Vec<u8> = (0..BLOB_CHUNK * 2 + 10).map(|i| (i % 251) as u8).collect();
    let pieces: Vec<_> = chunks(4, &data).collect();
    assert_eq!(pieces.len(), 3);
    assert_eq!(pieces[1].offset, BLOB_CHUNK as u64);
    assert_eq!(pieces[2].bytes.len(), 10);
    assert!(
        pieces
            .iter()
            .all(|piece| piece.total == Some(data.len() as u64))
    );
    let mut reassembler = Reassembler::new(4, 1 << 30);
    for piece in pieces {
        assert!(!reassembler.is_complete());
        let encoded = encode_blob(&piece).unwrap();
        let Ok(Message::Blob(piece)) = decode(&encoded) else {
            panic!()
        };
        reassembler.accept(piece).unwrap();
    }
    assert!(reassembler.is_complete());
    assert_eq!(reassembler.finish().unwrap(), data);

    // Empty and exact-multiple files.
    assert_eq!(chunks(1, &[]).count(), 1);
    assert_eq!(chunks(1, &vec![0; BLOB_CHUNK]).count(), 1);
    let mut empty = Reassembler::new(1, 10);
    empty.accept(chunks(1, &[]).next().unwrap()).unwrap();
    assert_eq!(empty.finish().unwrap(), Vec::<u8>::new());
}

#[test]
fn a_split_chunk_is_the_same_file() {
    let data: Vec<u8> = (0..BLOB_CHUNK + 10).map(|i| (i % 251) as u8).collect();
    let mut whole = chunks(4, &data).collect::<Vec<_>>();
    whole[0].extension = Some("jpg".into());
    let pieces: Vec<_> = whole
        .into_iter()
        .flat_map(|chunk| split(chunk, 8 * 1024))
        .collect();
    assert!(pieces.iter().all(|piece| piece.bytes.len() <= 8 * 1024));
    let named = pieces.iter().filter(|piece| piece.extension.is_some());
    assert_eq!(named.count(), 1);
    assert_eq!(pieces[0].extension.as_deref(), Some("jpg"));
    let mut reassembler = Reassembler::new(4, 1 << 30);
    for piece in pieces {
        reassembler.accept(piece).unwrap();
    }
    assert_eq!(reassembler.finish().unwrap(), data);
    // An empty file's one chunk stays one.
    let empty = chunks(1, &[]).next().unwrap();
    assert_eq!(split(empty, 8).count(), 1);
}

#[test]
fn the_reassembler_refuses_what_does_not_fit() {
    let chunk = |offset: u64, total: Option<u64>, len: usize| BlobChunk {
        stream: 1,
        offset,
        total,
        extension: None,
        bytes: vec![1; len],
    };
    let mut r = Reassembler::new(1, 100);
    r.accept(chunk(0, Some(30), 10)).unwrap();
    assert_eq!(r.accept(chunk(20, Some(30), 10)), Err(ChunkError::Gap));
    assert_eq!(r.accept(chunk(5, Some(30), 10)), Err(ChunkError::Overlap));
    assert_eq!(r.accept(chunk(0, Some(30), 10)), Err(ChunkError::Overlap));
    assert_eq!(
        r.accept(chunk(10, Some(31), 10)),
        Err(ChunkError::TotalChanged)
    );
    assert_eq!(r.accept(chunk(10, None, 10)), Err(ChunkError::TotalChanged));
    assert_eq!(
        r.accept(chunk(10, Some(30), 21)),
        Err(ChunkError::OverLength)
    );
    let mut other = chunk(10, Some(30), 10);
    other.stream = 2;
    assert_eq!(r.accept(other), Err(ChunkError::Stream));
    // Nothing above changed the state.
    assert_eq!(r.received(), 10);
    r.accept(chunk(10, Some(30), 20)).unwrap();
    assert!(r.is_complete());
    assert_eq!(r.accept(chunk(30, Some(30), 1)), Err(ChunkError::Complete));
    assert_eq!(
        Reassembler::new(1, 100).accept(chunk(0, Some(101), 1)),
        Err(ChunkError::TooBig)
    );
    // A length learned late, and an unknown one that outgrows the limit.
    let mut late = Reassembler::new(1, 100);
    late.accept(chunk(0, None, 10)).unwrap();
    late.accept(chunk(10, Some(15), 5)).unwrap();
    assert!(late.is_complete());
    let mut unbounded = Reassembler::new(1, 15);
    unbounded.accept(chunk(0, None, 10)).unwrap();
    assert_eq!(
        unbounded.accept(chunk(10, None, 10)),
        Err(ChunkError::TooBig)
    );
    assert_eq!(
        unbounded.accept(chunk(u64::MAX, None, 1)),
        Err(ChunkError::Gap)
    );
    // A total below what already arrived.
    assert_eq!(
        unbounded.accept(chunk(10, Some(5), 0)),
        Err(ChunkError::OverLength)
    );
    assert!(unbounded.finish().is_none());
}

#[test]
fn the_decoder_survives_random_and_hostile_input() {
    let mut rng = Rng::new(0x5EED);
    // Random bytes under every tag, and under none.
    for round in 0..4000 {
        let len = rng.below(if round % 10 == 0 { 3000 } else { 64 });
        let mut input: Vec<u8> = (0..len).map(|_| rng.next() as u8).collect();
        if round % 3 != 0 && !input.is_empty() {
            input[0] = (round % 3) as u8 - 1 + (round % 2) as u8;
        }
        decode_survives(&input);
    }
    // Headers that claim far more than the message holds.
    for tag in [
        Channel::Control as u8,
        Channel::Replication as u8,
        Channel::Blob as u8,
    ] {
        for header in [
            &[0xdd, 0xff, 0xff, 0xff, 0xff][..],
            &[0xdf, 0xff, 0xff, 0xff, 0xff],
            &[0xdb, 0xff, 0xff, 0xff, 0xff],
            &[0xc6, 0xff, 0xff, 0xff, 0xff],
            &[0x81, 0xdb, 0xff, 0xff, 0xff, 0xff],
            &[
                0x84, 0xa5, b's', b't', b'r', b'e', b'a', b'm', 0xc6, 0xff, 0xff, 0xff, 0xff,
            ],
        ] {
            let mut input = vec![tag];
            input.extend_from_slice(header);
            assert!(decode(&input).is_err());
        }
        // Nested arrays far past the depth limit.
        let mut deep = vec![tag];
        deep.extend(std::iter::repeat_n(0x91u8, 100_000.min(MAX_FRAME - 2)));
        assert!(decode(&deep).is_err());
        // A maximum-size message of noise.
        let mut noise = vec![tag];
        noise.extend((0..MAX_FRAME / 2).map(|_| rng.next() as u8));
        decode_survives(&noise);
    }
}

#[test]
fn every_sample_survives_truncation_and_bit_flips() {
    for frame in samples() {
        let encoded = encode_frame(&frame).unwrap();
        // Every truncation, not a sample of them.
        for cut in 0..encoded.len().min(6000) {
            assert!(decode(&encoded[..cut]).is_err(), "cut at {cut}");
        }
        let mut rng = Rng::new(encoded.len() as u64);
        for _ in 0..400 {
            let mut copy = encoded.clone();
            for _ in 0..1 + rng.below(3) {
                let at = rng.below(copy.len());
                copy[at] ^= 1 << rng.below(8);
            }
            decode_survives(&copy);
        }
    }
    let chunk = BlobChunk {
        stream: 3,
        offset: 70,
        total: Some(9000),
        extension: None,
        bytes: vec![5; 500],
    };
    let encoded = encode_blob(&chunk).unwrap();
    for cut in 0..encoded.len() {
        assert!(decode(&encoded[..cut]).is_err());
    }
    mutate(&encoded, 500);
}

#[test]
fn the_handshake_carries_the_protocol_version() {
    let hello = Hello::new(
        "1.0.0",
        DeviceAuth::Device {
            device_id: DeviceId("d".into()),
            key: Secret::new("k"),
        },
        crate::i18n::Locale::default(),
        None,
    );
    assert_eq!(hello.protocol, crate::remote::PROTOCOL_VERSION);
    assert!(hello.version_check().is_ok());
    let (_, back) = decode_frame(&encode_frame(&Frame::Hello(hello.clone())).unwrap()).unwrap();
    let Frame::Hello(back) = back else { panic!() };
    assert_eq!(back.protocol, crate::remote::PROTOCOL_VERSION);

    use crate::remote::wire::{Refusal, Side};
    let older = Hello {
        protocol: 0,
        ..hello.clone()
    };
    assert!(matches!(
        older.version_check(),
        Err(Refusal::VersionMismatch {
            server: crate::remote::PROTOCOL_VERSION,
            client: 0,
            update: Side::Client
        })
    ));
    let newer = Hello {
        protocol: crate::remote::PROTOCOL_VERSION + 1,
        ..hello
    };
    assert!(matches!(
        newer.version_check(),
        Err(Refusal::VersionMismatch {
            update: Side::Server,
            ..
        })
    ));
}
