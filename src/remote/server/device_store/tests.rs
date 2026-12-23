//! The device store over a temporary folder, with fixture addresses and
//! names; every code and key is made by the store itself.

use std::net::{IpAddr, SocketAddr};

use super::*;
use crate::remote::pairing::CODE_LEN;
use crate::remote::server::rate_limit::MAX_FAILURES;

const ADDRESS: &str = "server.example:47130";
const NOW: u64 = 1_700_000_000;

fn peer(last: u8) -> SocketAddr {
    SocketAddr::new(IpAddr::from([192, 0, 2, last]), 50_000)
}

fn store(dir: &tempfile::TempDir) -> DeviceStore {
    DeviceStore::open(dir.path()).unwrap()
}

fn pairing(secret: &PairingSecret, name: Option<&str>) -> Hello {
    secret.hello(
        "test",
        crate::i18n::Locale::default(),
        name.map(str::to_owned),
    )
}

fn device(id: &DeviceId, key: &Secret) -> Hello {
    Hello::new(
        "test",
        DeviceAuth::Device {
            device_id: id.clone(),
            key: key.clone(),
        },
        crate::i18n::Locale::default(),
        None,
    )
}

/// Pairs one device at `NOW` and returns its id and key.
fn paired(store: &DeviceStore) -> (DeviceId, Secret) {
    let secret = store
        .create_code_at(ADDRESS, Fingerprint([1; 32]), NOW)
        .unwrap();
    let admitted = store
        .verify_at(
            &pairing(&secret, Some("Desk")),
            peer(1),
            NOW,
            Instant::now(),
        )
        .unwrap();
    (admitted.device, admitted.issued_key.unwrap())
}

#[test]
fn a_code_pairs_once_and_the_key_admits_after() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let secret = store
        .create_code_at(ADDRESS, Fingerprint([1; 32]), NOW)
        .unwrap();
    assert_eq!(secret.address(), ADDRESS);
    assert_eq!(secret.fingerprint(), Fingerprint([1; 32]));
    let hello = pairing(&secret, Some("  Desk\u{7}top  "));
    let admitted = store
        .verify_at(&hello, peer(1), NOW + 5, Instant::now())
        .unwrap();
    let key = admitted.issued_key.clone().expect("a key is issued");
    assert_eq!(URL_SAFE_NO_PAD.decode(key.expose()).unwrap().len(), 32);
    assert_eq!(admitted.device, DeviceId("1".into()));

    // Used: the same code is refused.
    assert!(matches!(
        store.verify_at(&hello, peer(1), NOW + 6, Instant::now()),
        Err(Refusal::BadPairingCode)
    ));

    let again = store
        .verify_at(
            &device(&admitted.device, &key),
            peer(1),
            NOW + 7,
            Instant::now(),
        )
        .unwrap();
    assert_eq!(again.device, admitted.device);
    assert!(again.issued_key.is_none());

    let listed = store.devices().unwrap();
    assert_eq!(
        listed,
        [DeviceInfo {
            id: DeviceId("1".into()),
            name: Some("Desktop".into()),
            created: NOW + 5,
            last_seen: Some(NOW + 5),
            revoked: None,
        }]
    );

    // The file holds digests only.
    let text = std::fs::read_to_string(store.path()).unwrap();
    assert!(!text.contains(key.expose()));
    assert!(!text.contains(secret.code().to_secret().expose()));
    let key_bytes = URL_SAFE_NO_PAD.decode(key.expose()).unwrap();
    assert!(!text.contains(&hex(&key_bytes)));
    assert!(!text.contains(&hex(secret.code().bytes())));
    assert!(text.contains(&hex(&Sha256::digest(&key_bytes))));
}

#[test]
fn each_pairing_gets_its_own_device_and_key() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let (first, first_key) = paired(&store);
    let (second, second_key) = paired(&store);
    assert_ne!(first, second);
    assert_ne!(first_key, second_key);
    // One device's key does not prove another.
    assert!(matches!(
        store.verify_at(&device(&second, &first_key), peer(1), NOW, Instant::now()),
        Err(Refusal::UnknownDevice)
    ));
}

#[test]
fn an_expired_code_is_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let secret = store
        .create_code_at(ADDRESS, Fingerprint([1; 32]), NOW)
        .unwrap();
    assert_eq!(
        store.pending_codes().unwrap(),
        0,
        "long expired by the clock"
    );
    let late = NOW + CODE_LIFETIME.as_secs();
    assert!(matches!(
        store.verify_at(&pairing(&secret, None), peer(1), late, Instant::now()),
        Err(Refusal::BadPairingCode)
    ));
    // And forgotten.
    assert!(
        !std::fs::read_to_string(store.path())
            .unwrap()
            .contains("code_sha256")
    );
}

#[test]
fn wrong_codes_and_keys_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let (id, key) = paired(&store);
    let wrong_code = PairingSecret::new(
        ADDRESS,
        Fingerprint([1; 32]),
        PairingCode::from_bytes([9; CODE_LEN]),
    )
    .unwrap();
    let cases = [
        (pairing(&wrong_code, None), Refusal::BadPairingCode),
        (
            Hello::new(
                "test",
                DeviceAuth::Pairing {
                    code: Secret::new("not a code"),
                },
                crate::i18n::Locale::default(),
                None,
            ),
            Refusal::BadPairingCode,
        ),
        (device(&id, &Secret::new("short")), Refusal::UnknownDevice),
        (
            device(&id, &Secret::new(URL_SAFE_NO_PAD.encode([0u8; 32]))),
            Refusal::UnknownDevice,
        ),
        (device(&DeviceId("99".into()), &key), Refusal::UnknownDevice),
    ];
    for (n, (hello, refusal)) in cases.into_iter().enumerate() {
        let got = store.verify_at(&hello, peer(10 + n as u8), NOW, Instant::now());
        assert_eq!(format!("{got:?}"), format!("Err({refusal:?})"));
    }
}

#[test]
fn a_revoked_device_is_refused_and_listed() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let (id, key) = paired(&store);
    assert_eq!(store.revoked().unwrap(), []);
    // Revoked from another process: another store over the same folder.
    let other = DeviceStore::open(dir.path()).unwrap();
    assert_eq!(other.revoke(&id).unwrap(), Revoked::Now);
    assert_eq!(other.revoke(&id).unwrap(), Revoked::Already);
    assert_eq!(
        other.revoke(&DeviceId("7".into())).unwrap(),
        Revoked::Unknown
    );
    assert!(matches!(
        store.verify_at(&device(&id, &key), peer(1), NOW, Instant::now()),
        Err(Refusal::Revoked)
    ));
    // A wrong key for a revoked device says nothing about it.
    assert!(matches!(
        store.verify_at(
            &device(&id, &Secret::new(URL_SAFE_NO_PAD.encode([0u8; 32]))),
            peer(1),
            NOW,
            Instant::now()
        ),
        Err(Refusal::UnknownDevice)
    ));
    assert_eq!(store.revoked().unwrap(), [id]);
    assert!(store.devices().unwrap()[0].revoked.is_some());
}

#[test]
fn failures_are_rate_limited_per_address() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let (id, key) = paired(&store);
    let start = Instant::now();
    let wrong = device(&id, &Secret::new(URL_SAFE_NO_PAD.encode([0u8; 32])));
    for _ in 0..MAX_FAILURES {
        assert!(matches!(
            store.verify_at(&wrong, peer(66), NOW, start),
            Err(Refusal::UnknownDevice)
        ));
    }
    // Another port of the same address counts as the same address, and
    // even the right key is not looked at.
    let held = SocketAddr::new(peer(66).ip(), 1);
    match store.verify_at(&device(&id, &key), held, NOW, start) {
        Err(Refusal::RateLimited { retry_after_secs }) => {
            assert!((1..=60).contains(&retry_after_secs), "{retry_after_secs}");
        }
        other => panic!("rate limited, not {other:?}"),
    }
    // Other addresses are not affected.
    assert!(
        store
            .verify_at(&device(&id, &key), peer(67), NOW, start)
            .is_ok()
    );
    // A window later the address may try again.
    let later = start + crate::remote::server::rate_limit::WINDOW;
    assert!(
        store
            .verify_at(&device(&id, &key), peer(66), NOW, later)
            .is_ok()
    );
}

#[cfg(unix)]
#[test]
fn a_store_open_to_others_is_refused_and_kept() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let (id, key) = paired(&store);
    let path = store.path();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600);
    let before = std::fs::read(&path).unwrap();
    for mode in [0o644, 0o640, 0o606] {
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        assert_eq!(
            DeviceStore::open(dir.path()).unwrap_err(),
            StoreError::OpenToOthers { mode }
        );
        // The running store refuses to trust it too, without blaming the device.
        assert!(matches!(
            store.verify_at(&device(&id, &key), peer(1), NOW, Instant::now()),
            Err(Refusal::Unavailable)
        ));
        assert_eq!(std::fs::read(&path).unwrap(), before);
    }
}

#[cfg(unix)]
#[test]
fn a_new_folder_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join("state").join("server");
    let store = DeviceStore::open(&folder).unwrap();
    paired(&store);
    let mode = std::fs::metadata(&folder).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o700);
    assert!(!folder.join("devices.json.new").exists());
}

#[test]
fn a_damaged_store_is_refused_not_replaced() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    paired(&store);
    write(&store.path(), b"{ not json").unwrap();
    assert_eq!(
        DeviceStore::open(dir.path()).unwrap_err(),
        StoreError::Malformed
    );
    assert!(store.create_code(ADDRESS, Fingerprint([1; 32])).is_err());
    assert_eq!(std::fs::read(store.path()).unwrap(), b"{ not json");
}

#[test]
fn writers_in_parallel_lose_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let threads: Vec<_> = (0..8)
        .map(|_| {
            let path = path.clone();
            std::thread::spawn(move || {
                let store = DeviceStore::open(&path).unwrap();
                for _ in 0..3 {
                    paired(&store);
                }
            })
        })
        .collect();
    for thread in threads {
        thread.join().unwrap();
    }
    let devices = store(&dir).devices().unwrap();
    assert_eq!(devices.len(), 24);
    let mut ids: Vec<_> = devices.iter().map(|d| d.id.0.clone()).collect();
    ids.sort();
    ids.dedup();
    assert_eq!(ids.len(), 24);
}

#[test]
fn names_are_cleaned() {
    assert_eq!(clean_name("  Desk  "), Some("Desk".into()));
    assert_eq!(clean_name("a\nb\u{1b}[31m"), Some("ab[31m".into()));
    assert_eq!(clean_name("a\u{202e}b\u{200b}"), Some("ab".into()));
    assert_eq!(clean_name(" \t "), None);
    assert_eq!(
        clean_name(&"é".repeat(100)).unwrap().chars().count(),
        MAX_NAME
    );
}

#[test]
fn digests_compare_whole() {
    assert!(same(&[3; 32], &[3; 32]));
    let mut other = [3; 32];
    other[31] = 4;
    assert!(!same(&[3; 32], &other));
    assert_eq!(unhex(&hex(&[0xab; 32])), Some([0xab; 32]));
    assert_eq!(unhex("zz"), None);
}

#[test]
fn nothing_secret_reaches_debug() {
    let dir = tempfile::tempdir().unwrap();
    let store = store(&dir);
    let secret = store.create_code(ADDRESS, Fingerprint([1; 32])).unwrap();
    let admitted = store
        .verify_at(&pairing(&secret, None), peer(1), unix_now(), Instant::now())
        .unwrap();
    let key = admitted.issued_key.clone().unwrap();
    let code = secret.code().to_secret();
    for shown in [
        format!("{admitted:?}"),
        format!("{store:?}"),
        format!("{secret:?}"),
        format!("{:?}", pairing(&secret, None)),
        format!("{:?}", device(&admitted.device, &key)),
    ] {
        assert!(!shown.contains(key.expose()), "{shown}");
        assert!(!shown.contains(code.expose()), "{shown}");
        assert!(!shown.contains(secret.to_text().as_str()), "{shown}");
    }
}
