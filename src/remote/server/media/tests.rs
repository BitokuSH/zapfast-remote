//! Who gets in on the UDP port, over real QUIC on 127.0.0.1. Every token,
//! device id and address is a fixture. A whole call is in the client's
//! tests, which have both ends.

use std::net::SocketAddr;

use super::*;
use crate::remote::media::packet::Packet;
use crate::remote::server::Identity;
use crate::remote::tls::Fingerprint;

const PATIENCE: Duration = Duration::from_secs(5);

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
        self.desk.seat(ConnectionId(1), device("one")).unwrap()
    }

    async fn dial(&self, device: DeviceId, token: &Secret) -> Option<quinn::Connection> {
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
    let Some(Arrival::Quic(arrived)) = place.arrivals.recv().await else {
        panic!("the call hears of it");
    };
    assert!(quic::send(&connection, &Packet::Keep));
    assert_eq!(quic::receive(&arrived).await, Some(Packet::Keep));

    // Shown again, it is worth nothing, also while another call waits.
    let other = port.desk.seat(ConnectionId(2), device("two")).unwrap();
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
    let _waiting = port.desk.seat(ConnectionId(2), device("two")).unwrap();
    assert!(port.dial(device("one"), &place.token).await.is_none());
}

#[tokio::test]
async fn an_expired_token_is_refused() {
    let port = Port::open().await;
    let place = port
        .desk
        .seat_for(ConnectionId(1), device("one"), Duration::from_millis(1))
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
    let mut place = desk.seat(ConnectionId(1), device("one")).unwrap();
    assert!(!place.quic, "nothing listens");
    let packet = MediaPacket {
        stream: place.stream,
        packet: Packet::Keep.encode(),
    };
    desk.packet(ConnectionId(2), packet.clone());
    assert!(place.arrivals.try_recv().is_err());
    desk.packet(ConnectionId(1), packet.clone());
    assert!(matches!(place.arrivals.try_recv(), Ok(Arrival::Packet(_))));
    // More than the call takes is dropped, not waited for.
    for _ in 0..3 * ARRIVALS {
        desk.packet(ConnectionId(1), packet.clone());
    }
    desk.forget(ConnectionId(1));
    let mut left = 0;
    while place.arrivals.recv().await.is_some() {
        left += 1;
    }
    assert_eq!(left, ARRIVALS, "then the call hears its desktop is gone");
    drop(place);
    assert!(desk.lock().is_empty());
}

#[test]
fn a_token_is_never_shown() {
    let desk = Arc::new(MediaDesk::default());
    let place = desk.seat(ConnectionId(1), device("one")).unwrap();
    assert_eq!(place.token.expose().len(), 64);
    assert!(!format!("{:?}", place.token).contains(place.token.expose()));
}
