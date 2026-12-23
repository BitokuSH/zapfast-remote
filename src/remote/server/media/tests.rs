//! Who gets in on the UDP port, over real QUIC on 127.0.0.1. Every token,
//! device id and address is a fixture. A whole call is in the client's
//! tests, which have both ends.

use std::net::SocketAddr;

use super::*;
use crate::remote::media::packet::{Keep, Packet};
use crate::remote::server::Identity;
use crate::remote::tls::Fingerprint;

const PATIENCE: Duration = Duration::from_secs(5);
const KEEP: Packet = Packet::Keep(Keep {
    at_ms: 5,
    heard: None,
});

struct Port {
    desk: Arc<MediaDesk>,
    address: SocketAddr,
    pinned: Fingerprint,
    endpoint: quinn::Endpoint,
}

impl Port {
    async fn open() -> Self {
        let folder = tempfile::tempdir().unwrap();
        let (identity, _) = Identity::load_or_create(folder.path()).unwrap();
        let tls = identity.server_config().unwrap();
        let config = quic::server_config(&tls, PENDING).unwrap();
        let endpoint =
            quinn::Endpoint::server(config, (std::net::Ipv4Addr::LOCALHOST, 0).into()).unwrap();
        let desk = Arc::new(MediaDesk::default());
        desk.listens(true);
        tokio::spawn(accept(endpoint.clone(), desk.clone()));
        Self {
            desk,
            address: endpoint.local_addr().unwrap(),
            pinned: identity.fingerprint(),
            endpoint,
        }
    }

    fn seat(&self) -> Reservation {
        self.desk.seat(ConnectionId(1), device("one"), 1).unwrap()
    }

    async fn dial(&self, device: DeviceId, token: &Secret) -> Option<quic::Link> {
        let ticket = quic::Ticket {
            device,
            token: token.clone(),
        };
        tokio::time::timeout(PATIENCE, quic::dial(self.address, self.pinned, &ticket))
            .await
            .expect("an answer either way")
    }
}

impl Drop for Port {
    fn drop(&mut self) {
        self.endpoint.close(quic::OVER, &[]);
    }
}

fn device(name: &str) -> DeviceId {
    DeviceId(format!("{name}-fixture"))
}

#[tokio::test]
async fn a_token_lets_its_own_device_in_once() {
    let port = Port::open().await;
    let mut place = port.seat();
    assert!(place.quic);
    let connection = port.dial(device("one"), &place.token).await.expect("in");
    let Some(Arrival::Quic(mut arrived)) = place.arrivals.recv().await else {
        panic!("the call hears of it");
    };
    connection.send(&KEEP);
    assert_eq!(
        arrived.receive().await,
        Some(quic::Arrived::Packet(KEEP.clone()))
    );

    // Shown again, it is worth nothing, also while another call waits.
    let other = port.desk.seat(ConnectionId(2), device("two"), 2).unwrap();
    assert!(port.dial(device("one"), &place.token).await.is_none());
    drop(other);
}

#[tokio::test]
async fn a_wrong_or_stolen_token_is_refused_and_a_stolen_one_used_up() {
    let port = Port::open().await;
    let place = port.seat();
    let wrong = Secret::new("0f".repeat(32));
    assert!(port.dial(device("one"), &wrong).await.is_none());
    // A guess costs the call nothing.
    assert!(port.desk.expects());
    // Another device with the right token: refused, and nobody uses it now.
    assert!(port.dial(device("two"), &place.token).await.is_none());
    assert!(!port.desk.expects());
    let _waiting = port.desk.seat(ConnectionId(2), device("two"), 2).unwrap();
    assert!(port.dial(device("one"), &place.token).await.is_none());
}

#[tokio::test]
async fn an_expired_token_is_refused() {
    let port = Port::open().await;
    let place = port
        .desk
        .seat_for(ConnectionId(1), device("one"), 1, Duration::from_millis(1))
        .unwrap();
    tokio::time::sleep(Duration::from_millis(5)).await;
    let _waiting = port.seat();
    assert!(port.dial(device("one"), &place.token).await.is_none());
}

/// With no call waiting the port says nothing at all, and with one it stops
/// listening to an address that keeps guessing.
#[tokio::test]
async fn the_port_is_silent_without_a_call_and_tires_of_guesses() {
    let port = Port::open().await;
    let ticket = quic::Ticket {
        device: device("one"),
        token: Secret::new("0f".repeat(32)),
    };
    let dialed = tokio::time::timeout(
        Duration::from_millis(300),
        quic::dial(port.address, port.pinned, &ticket),
    )
    .await;
    assert!(dialed.is_err(), "no answer, not even a refusal");

    let place = port.seat();
    for _ in 0..50 {
        assert!(port.dial(device("one"), &ticket.token).await.is_none());
    }
    assert!(
        port.dial(device("one"), &place.token).await.is_none(),
        "the address is refused for a while, whatever it shows"
    );
    assert!(port.desk.expects(), "before its token is even read");
}

#[tokio::test]
async fn a_calls_number_counts_only_on_its_own_connection() {
    let desk = Arc::new(MediaDesk::default());
    let mut place = desk.seat(ConnectionId(1), device("one"), 1).unwrap();
    assert!(!place.quic, "nothing listens");
    let packet = MediaPacket {
        stream: place.stream,
        packet: KEEP.encode(),
    };
    desk.packet(ConnectionId(2), packet.clone());
    assert!(place.arrivals.try_recv().is_err());
    desk.packet(ConnectionId(1), packet.clone());
    assert!(matches!(place.arrivals.try_recv(), Ok(Arrival::Packet(_))));
    // More than the call takes is dropped, not waited for.
    for _ in 0..3 * ARRIVALS {
        desk.packet(ConnectionId(1), packet.clone());
    }
    assert!(desk.forget(ConnectionId(1), true).is_empty());
    let mut left = 0;
    while place.arrivals.recv().await.is_some() {
        left += 1;
    }
    assert_eq!(left, ARRIVALS, "then the call hears its desktop is gone");
    drop(place);
    assert!(desk.lock().is_empty());
}

/// A call whose media flows over QUIC keeps its seat when the connection
/// goes, for its own device alone.
#[tokio::test]
async fn a_seat_waits_for_its_own_device_while_its_media_flows() {
    let desk = Arc::new(MediaDesk::default());
    let mut place = desk.seat(ConnectionId(1), device("one"), 7).unwrap();
    let rejoin = |of: &str, connection| {
        desk.rejoin(
            place.stream,
            &device(of),
            ConnectionId(connection),
            Arc::default(),
        )
    };
    place.flows(Some(Duration::ZERO));
    assert!(desk.forget(ConnectionId(2), true).is_empty(), "not its own");
    assert_eq!(desk.forget(ConnectionId(1), true), [7]);
    assert!(rejoin("two", 3).is_none(), "another's");
    assert_eq!(rejoin("one", 3), Some((7, ConnectionId(1))));
    assert!(matches!(
        place.arrivals.try_recv(),
        Ok(Arrival::Rejoined(_))
    ));
    // Its number counts on the new connection now.
    let packet = MediaPacket {
        stream: place.stream,
        packet: KEEP.encode(),
    };
    desk.packet(ConnectionId(1), packet.clone());
    assert!(place.arrivals.try_recv().is_err());
    desk.packet(ConnectionId(3), packet);
    assert!(place.arrivals.try_recv().is_ok());
    // On the connection nothing outlives it, nor does a revoked device's.
    place.flows(None);
    assert!(desk.forget(ConnectionId(3), true).is_empty());
    assert!(place.arrivals.recv().await.is_none());
    let mut place = desk.seat(ConnectionId(4), device("two"), 8).unwrap();
    place.flows(Some(Duration::ZERO));
    desk.revoke(&[device("two")]);
    assert!(place.arrivals.recv().await.is_none());
    assert!(desk.forget(ConnectionId(4), true).is_empty());
}

#[test]
fn a_token_is_never_shown() {
    let desk = Arc::new(MediaDesk::default());
    let place = desk.seat(ConnectionId(1), device("one"), 1).unwrap();
    assert_eq!(place.token.expose().len(), 64);
    assert!(!format!("{:?}", place.token).contains(place.token.expose()));
}

/// Names the folder both dumps are asked into, for the child process of
/// [`the_server_writes_no_dump`].
const CHILD: &str = "ZAPFAST_TEST_SERVER_DUMPS";

/// A call with sound and pictures both ways, the desktop played by hand.
async fn whole_call() {
    let desk = Arc::new(MediaDesk::default());
    let place = desk.seat(ConnectionId(1), device("one"), 1).unwrap();
    let stream = place.stream;
    let (desks, asked) = async_channel::unbounded();
    let mut media = crate::calls::bridge::CallDesk::Desktops(Some(desks)).devices(1);
    let end = asked.recv().await.unwrap().end;
    let (to_desktop, to_server) = (Arc::new(MediaQueue::default()), Arc::default());
    let carrying = tokio::spawn(carry(end, place, to_desktop.clone(), PATIENCE));
    let mut hop = Hop::new(Arc::clone(&to_server), stream);
    hop.use_connection();
    hop.tick();
    let desktop = tokio::spawn(async move {
        let mut voice = Voice::new().unwrap();
        let mut slice = tokio::time::interval(Duration::from_millis(20));
        let (mut heard, mut seen) = (0, 0);
        while heard < 20 || seen < 5 {
            tokio::select! {
                _ = slice.tick() => {
                    let samples = crate::remote::media::voice::hum(0, SAMPLES);
                    if let Some(sound) = voice.packet(&samples, hop.clock()) {
                        hop.sound(sound);
                    }
                    let keyframe = Picture {
                        source: 1,
                        timestamp: hop.clock() * 90,
                        age: Duration::ZERO,
                        keyframe: true,
                        orientation: 0,
                        sender: None,
                        data: vec![0, 0, 0, 1, 0x65, 9],
                    };
                    hop.picture(keyframe);
                }
                packet = to_server.next() => {
                    if !to_desktop.heard(&packet) {
                        desk.packet(ConnectionId(1), packet);
                    }
                }
                packet = to_desktop.next() => {
                    if to_server.heard(&packet) {
                        continue;
                    }
                    match hop.carried(&packet.packet) {
                        Heard::Sound(_) => heard += 1,
                        Heard::Pictures(units) => seen += units.len(),
                        Heard::Message(message) => if let Control::Want(want) = message.0 {
                            hop.tell(&Control::Have(Have {
                                id: want.id,
                                camera: want.camera,
                                refused: None,
                            }));
                        },
                        _ => {}
                    }
                }
            }
        }
    });
    let open = crate::calls::ports::MediaOpen {
        video: true,
        ..Default::default()
    };
    assert!(media.prepare(open).await.is_ok());
    let audio = media.open_audio(None, None);
    let video = media.video_ports().unwrap();
    let camera = whatsapp_rust::voip::VideoSource::timed_frames(&video.source).unwrap();
    let sink = whatsapp_rust::voip::VideoSink::playout(&video.sink);
    let (mut said, mut taken) = (0, 0);
    while !desktop.is_finished() || said == 0 || taken == 0 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        let _ = audio
            .speaker
            .try_send(crate::remote::media::voice::hum(0, SAMPLES));
        let _ = sink.try_send(frames::peer_frame(vec![0, 0, 0, 1, 0x65], 1, true, 0, None));
        said += usize::from(audio.microphone.try_recv().is_ok());
        taken += usize::from(camera.try_recv().is_ok());
    }
    desktop.await.unwrap();
    media.shutdown();
    assert_eq!(carrying.await.unwrap(), Ending::Over);
}

/// The dumps are a desktop's: a server asked for both, by the variables a
/// desktop reads, writes nothing of a call it carries.
#[tokio::test]
async fn the_server_writes_no_dump() {
    if std::env::var_os(CHILD).is_some() {
        whole_call().await;
        return;
    }
    let base = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("target/tmp");
    std::fs::create_dir_all(&base).unwrap();
    let folder = tempfile::tempdir_in(base).unwrap();
    // The variables are read once a process, so it takes another one.
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "remote::server::media::tests::the_server_writes_no_dump",
        ])
        .env(CHILD, "1")
        .env("ZAPFAST_CALL_AUDIO_DUMP", folder.path())
        .env("ZAPFAST_CALL_VIDEO_DUMP", folder.path())
        .output()
        .unwrap();
    let said = String::from_utf8_lossy(&child.stdout);
    assert!(
        child.status.success() && said.contains("1 passed"),
        "{said}"
    );
    assert_eq!(std::fs::read_dir(folder.path()).unwrap().count(), 0);
}
