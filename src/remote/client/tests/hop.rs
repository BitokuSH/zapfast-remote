//! The pictures' way, both ends of it ([`Hop`]) over real QUIC on 127.0.0.1
//! through the sound tests' weather, and over a connection's queues. The
//! pictures are bytes that say which they are.

use super::sound::Relay;
use super::*;
use crate::remote::codec::MediaPacket;
use crate::remote::media::control::Control;
use crate::remote::media::hop::{Heard, Hop, Picture};
use crate::remote::media::packet::{MAX_PIECE, Packet, Piece};
use crate::remote::media::queue::MediaQueue;
use crate::remote::media::quic;
use crate::remote::media::video::{MAX_ENCODED, MAX_UNIT, Unit};

/// A server that lets anyone in, and a desktop connected to it through a
/// relay.
async fn link() -> (Relay, quinn::Endpoint, quic::Link, quic::Link) {
    link_through(true).await
}

/// The same, or with the desktop connected to the server directly.
async fn link_through(relayed: bool) -> (Relay, quinn::Endpoint, quic::Link, quic::Link) {
    let folder = scratch();
    let (identity, _) = Identity::load_or_create(folder.path()).unwrap();
    let config = quic::server_config(&identity.server_config().unwrap(), 8).unwrap();
    let endpoint =
        quinn::Endpoint::server(config, (std::net::Ipv4Addr::LOCALHOST, 0).into()).unwrap();
    let relay = Relay::to(endpoint.local_addr().unwrap()).await;
    let address = if relayed {
        relay.address
    } else {
        endpoint.local_addr().unwrap()
    };
    let ticket = quic::Ticket {
        device: DeviceId(DEVICE.into()),
        token: Secret::new("fixture-token"),
    };
    let server = async {
        let connection = endpoint.accept().await.unwrap().await.unwrap();
        let (ticket, asking) = quic::ticket(&connection).await.unwrap();
        assert_eq!(ticket.device, DeviceId(DEVICE.into()));
        asking.take().await.unwrap()
    };
    let desktop = async {
        quic::dial(address, identity.fingerprint(), &ticket)
            .await
            .unwrap()
    };
    let (server, desktop) = tokio::join!(server, desktop);
    (relay, endpoint, server, desktop)
}

/// Two ends over QUIC.
async fn ends() -> (Relay, quinn::Endpoint, Hop, Hop) {
    let (relay, endpoint, server, desktop) = link().await;
    let mut near = Hop::new(Arc::default(), 1);
    let mut far = Hop::new(Arc::default(), 1);
    near.use_quic(desktop);
    far.use_quic(server);
    (relay, endpoint, near, far)
}

/// Bytes only picture `number` has, as many as a video's vary in.
fn data(number: u32, keyframe: bool) -> Vec<u8> {
    let length = match (number, keyframe) {
        (0, _) => MAX_UNIT,
        (_, true) => 60_000,
        _ => 1 + (number as usize * 7919) % 9_000,
    };
    (0..length)
        .map(|at| (at as u32).wrapping_mul(31).wrapping_add(number) as u8)
        .collect()
}

fn picture(number: u32, keyframe: bool, sender: Option<&str>) -> Picture {
    Picture {
        source: 0,
        timestamp: number,
        age: Duration::ZERO,
        keyframe,
        orientation: (number % 4) as u8,
        sender: sender.map(str::to_owned),
        data: data(number, keyframe),
    }
}

#[track_caller]
fn is_intact(unit: &Unit) {
    assert!(unit.data == data(unit.timestamp, unit.keyframe));
    assert_eq!(u32::from(unit.orientation), unit.timestamp % 4);
}

/// What arrives at `far` until nothing did for a while, and how often it
/// asks for a keyframe.
async fn arrives(far: &mut Hop) -> Vec<Unit> {
    let mut arrived = Vec::new();
    while let Ok(heard) = tokio::time::timeout(Duration::from_millis(700), far.next()).await {
        if let Heard::Pictures(units) = heard {
            arrived.extend(units);
        }
    }
    arrived
}

#[tokio::test(flavor = "multi_thread")]
async fn pictures_arrive_whole_and_in_order_over_quic() {
    let (relay, _endpoint, mut near, mut far) = ends().await;
    let senders = [None, Some("100000000001@lid"), Some("100000000002@lid")];
    let sending = async {
        for number in 0..90 {
            // Each datagram its own time, so streams overtake each other.
            let jitter = if number < 3 { 0 } else { 15 };
            relay.weather.jitter.store(jitter, Ordering::SeqCst);
            // A slow computer takes longer over the largest.
            tokio::time::timeout(PATIENCE, async {
                while !near.room() {
                    near.next().await;
                }
            })
            .await
            .unwrap();
            assert!(near.picture(picture(number, number < 3, senders[number as usize % 3])));
            tokio::time::timeout(
                Duration::from_millis(if number < 3 { 400 } else { 20 }),
                async {
                    loop {
                        near.next().await;
                    }
                },
            )
            .await
            .unwrap_err();
        }
    };
    let (arrived, ()) = tokio::join!(arrives(&mut far), sending);
    assert_eq!(arrived.len(), 90, "{}", far.describe());
    // The log says how the way does, and nothing of who is on it.
    for end in [&near, &far] {
        let said = end.describe();
        assert!(said.starts_with("way=quic "), "{said}");
        for value in said.split(' ').skip(1) {
            let (_, value) = value.split_once('=').unwrap();
            assert!(value.parse::<u32>().is_ok(), "{said}");
        }
    }
    for (index, sender) in senders.iter().enumerate() {
        let theirs: Vec<&Unit> = arrived
            .iter()
            .filter(|unit| unit.sender.as_deref() == *sender)
            .collect();
        let numbers: Vec<u32> = theirs.iter().map(|unit| unit.timestamp).collect();
        let expected: Vec<u32> = (0..90).filter(|at| *at as usize % 3 == index).collect();
        assert_eq!(numbers, expected, "each sender's in its own order");
        for unit in theirs {
            is_intact(unit);
        }
    }
    assert_eq!(near.counts.pictures_dropped, 0);
    assert_eq!(near.take_dropped(), 0);
}

/// One that does not get through in time is let go, what builds on it with
/// it, and the other side asks for a keyframe, from which it goes on.
#[tokio::test(flavor = "multi_thread")]
async fn after_a_loss_it_goes_on_from_a_keyframe() {
    let (relay, _endpoint, mut near, mut far) = ends().await;
    let mut asked = 0;
    let mut arrived: Vec<Unit> = Vec::new();
    let began = Instant::now();
    let mut tick = tokio::time::interval(Duration::from_millis(40));
    let (mut number, mut key) = (1, true);
    while began.elapsed() < Duration::from_secs(4) {
        // Nothing passes for most of a second.
        let out = began.elapsed().as_millis();
        relay
            .weather
            .no_udp
            .store((1000..1800).contains(&out), Ordering::SeqCst);
        tokio::select! {
            _ = tick.tick() => {
                near.picture(picture(number, key, None));
                number += 1;
                key = near.take_dropped() > 0;
            }
            heard = near.next() => if let Heard::Message(message) = heard {
                assert!(message.0 == Control::Keyframe { behind: false });
                asked += 1;
                key = true;
            },
            heard = far.next() => if let Heard::Pictures(units) = heard {
                arrived.extend(units);
            },
        }
    }
    let mut last = 0;
    for unit in &arrived {
        is_intact(unit);
        assert!(unit.timestamp > last, "in order");
        // Nothing that builds on a picture that is not there.
        assert!(unit.timestamp == last + 1 || unit.keyframe, "a gap");
        last = unit.timestamp;
    }
    assert!(arrived.len() > 40 && arrived.len() < number as usize);
    assert!(number - last < 5, "it went on: {last} of {number}");
    assert!(asked > 0 || near.counts.pictures_dropped > 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn oversized_pictures_are_refused_and_the_next_arrives() {
    let (_relay, _endpoint, desktop, server) = link().await;
    let mut near = Hop::new(Arc::default(), 1);
    near.use_quic(desktop);
    let huge = Picture {
        data: vec![0; MAX_UNIT + 1],
        ..picture(1, true, None)
    };
    assert!(!near.picture(huge), "not even sent");
    assert_eq!(near.counts.oversized, 1);
    // One who sends it all the same.
    server
        .picture(vec![0; MAX_ENCODED + 1], Duration::from_secs(2))
        .await;
    let garbage = server.picture(vec![0xff; 100], Duration::from_secs(2));
    let mut far = Hop::new(Arc::default(), 1);
    far.use_quic(server);
    let (_, unit) = tokio::join!(garbage, async {
        far.picture(picture(3, true, None));
        loop {
            if let Heard::Pictures(units) = near.next().await
                && let Some(unit) = units.into_iter().next()
            {
                break unit;
            }
        }
    });
    is_intact(&unit);
    while let Ok(heard) = tokio::time::timeout(Duration::from_millis(100), near.next()).await {
        assert!(!matches!(heard, Heard::Gone { .. }));
    }
    assert_eq!(near.counts.oversized, 3);
}

/// The connection's way without a network: what one end's queue gives is
/// carried to the other by hand.
#[tokio::test]
async fn on_the_connection_a_picture_waits_its_turn_and_a_stale_one_goes() {
    let queue: Arc<MediaQueue> = Arc::default();
    let mut near = Hop::new(queue.clone(), 7);
    let mut far = Hop::new(Arc::default(), 7);
    near.use_connection();
    far.use_connection();
    assert!(near.picture(picture(0, true, Some("100000000001@lid"))));
    assert!(near.picture(picture(1, false, Some("100000000001@lid"))));
    // The connection is behind: this one is let go, and so is what builds
    // on it, room or not.
    assert!(!near.room());
    assert!(!near.picture(picture(2, false, Some("100000000001@lid"))));
    near.tick();

    let mut arrived = Vec::new();
    let mut first = true;
    while let Ok(MediaPacket { stream, packet }) =
        tokio::time::timeout(Duration::from_millis(20), queue.next()).await
    {
        let decoded = Packet::decode(&packet);
        if first {
            assert!(matches!(decoded, Some(Packet::Keep(_))), "it goes first");
            first = false;
        }
        if let Some(Packet::Mark(total)) = decoded {
            // As the other end's connection answers.
            queue.heard(&MediaPacket {
                stream,
                packet: Packet::Took(total).encode(),
            });
        } else if let Heard::Pictures(units) = far.carried(&packet) {
            arrived.extend(units);
        }
    }
    assert_eq!(arrived.len(), 2);
    for unit in &arrived {
        is_intact(unit);
        assert_eq!(unit.sender.as_deref(), Some("100000000001@lid"));
    }
    assert!(near.room());
    assert!(!near.picture(picture(3, false, Some("100000000001@lid"))));
    assert!(near.picture(picture(4, true, Some("100000000001@lid"))));
    // A picture held up at the camera is as stale.
    let late = Picture {
        age: Duration::from_secs(1),
        ..picture(5, false, Some("100000000001@lid"))
    };
    assert!(!near.picture(late));

    // One of too many pieces is refused as it grows.
    let refused = far.counts.oversized;
    for index in 0..=(MAX_ENCODED / MAX_PIECE + 1) as u16 {
        far.carried(
            &Packet::Piece(Piece {
                index,
                last: false,
                bytes: vec![0; MAX_PIECE],
            })
            .encode(),
        );
    }
    assert!(far.counts.oversized > refused);
}

/// An end that leaves QUIC for the connection says so by how it closes it,
/// and one that is done with the call does not.
#[tokio::test(flavor = "multi_thread")]
async fn an_end_that_moves_says_so() {
    for moves in [true, false] {
        let (_relay, _endpoint, mut near, mut far) = ends().await;
        if moves {
            far.use_connection();
        } else {
            far.end();
        }
        let gone = async {
            loop {
                match near.next().await {
                    Heard::Gone { moved } => break moved,
                    Heard::End => break false,
                    _ => {}
                }
            }
        };
        assert_eq!(tokio::time::timeout(PATIENCE, gone).await, Ok(moves));
    }
}

/// How long pictures take, one at a time, through the relay and without it.
/// It measures and asserts nothing: run it with `--ignored --nocapture`.
#[ignore = "a measurement"]
#[tokio::test(flavor = "multi_thread")]
async fn how_long_a_picture_takes() {
    for relayed in [true, false] {
        let (_relay, _endpoint, server, desktop) = link_through(relayed).await;
        for size in [9_000, 60_000, 200_000, MAX_UNIT] {
            let mut took = Vec::new();
            for _ in 0..5 {
                let began = Instant::now();
                let through = desktop.picture(vec![1; size], Duration::from_secs(5)).await;
                took.push(through.then(|| began.elapsed().as_millis()));
            }
            println!("relayed={relayed} size={size} ms={took:?}");
        }
        drop(server);
    }
}
