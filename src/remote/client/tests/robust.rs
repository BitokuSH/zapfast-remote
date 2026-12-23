//! Desktops and a server through what a week brings (step 7.2): lost, slow
//! and stalled networks, desktops killed at any moment, servers that stop,
//! are killed, updated, or restored from a backup, and full disks.
//!
//! [`a_week_in_small`] does all of the ordinary ones in random order, the
//! same order every time for one seed. An ordinary run is short;
//! `ZAPFAST_SOAK_SECONDS` makes it and [`reconnects_leave_nothing_behind`]
//! go on for that long, and `ZAPFAST_SOAK_SEED` picks another order:
//!
//! ```sh
//! ZAPFAST_SOAK_SECONDS=1200 cargo test --release --all-features --lib \
//!     a_week_in_small -- --nocapture
//! ```

use super::replica::*;
use super::sound::Relay;
use super::*;
use crate::archive::Archive;
use crate::remote::fuzz::Rng;
use crate::remote::replica::ReplicaKeys;

fn variable(name: &str) -> Option<u64> {
    std::env::var(name).ok()?.parse().ok()
}

/// A server that may stop and start again over the same data.
struct Place {
    server: Option<Server>,
    archive: Option<Archive>,
    root: Arc<tempfile::TempDir>,
}

/// A capturing server over the data in `root`.
fn serve_from(root: &Arc<tempfile::TempDir>) -> Server {
    let fake = Arc::new(Fake::default());
    Server::start_on(
        root.clone(),
        "127.0.0.1:0",
        &["1"],
        HubConfig::default(),
        Arc::new(Capturing { fake: fake.clone() }),
        fake,
    )
}

impl Place {
    fn new() -> Self {
        Self::over(Arc::new(scratch()))
    }

    fn over(root: Arc<tempfile::TempDir>) -> Self {
        let mut place = Self {
            server: None,
            archive: None,
            root,
        };
        place.start();
        place
    }

    fn start(&mut self) {
        let server = serve_from(&self.root);
        self.archive = Some(server_archive(&server));
        self.server = Some(server);
    }

    fn stop(&mut self) {
        self.server = None;
        self.archive = None;
    }

    fn server(&self) -> &Server {
        self.server.as_ref().expect("the server runs")
    }

    fn archive(&self) -> &Archive {
        self.archive.as_ref().expect("the server runs")
    }
}

/// One person's computer: its folder and keys, and a network of its own to
/// the server.
struct Seat {
    device: &'static str,
    root: tempfile::TempDir,
    keys: ReplicaKeys,
    relay: Relay,
    up: Option<(RemoteLink, Backend)>,
}

impl Seat {
    fn new(network: &tokio::runtime::Runtime, place: &Place, device: &'static str) -> Self {
        let server = place.server().listening.local_addr();
        Self {
            device,
            root: scratch(),
            keys: ReplicaKeys::memory(),
            relay: network.block_on(Relay::to(server)),
            up: None,
        }
    }

    fn config(&self, place: &Place) -> LinkConfig {
        let mut config = place.server().config();
        config.address = self.relay.address.to_string();
        config.credentials.device_id = DeviceId(self.device.into());
        config
    }

    fn open(&mut self, config: LinkConfig) {
        let link = RemoteLink::connect(config);
        let mut remote = account("1", self.root.path());
        remote.replica = Some(self.keys.clone());
        let backend = Backend::remote(&link, remote, Waker::default());
        self.up = Some((link, backend));
    }

    /// The program ends at once, whatever it was doing.
    fn kill(&mut self) {
        self.up = None;
        // Its replica's thread lets go of the file.
        let path = replica_path(self.root.path());
        wait_until("the replica is let go", || {
            !path.exists() || {
                let mut log = path.clone().into_os_string();
                log.push("-wal");
                !Path::new(&log).exists()
            }
        });
    }

    fn backend(&self) -> &Backend {
        &self.up.as_ref().expect("the desktop runs").1
    }

    fn link(&self) -> &RemoteLink {
        &self.up.as_ref().expect("the desktop runs").0
    }

    fn follows(&self, server: &Server, archive: &Archive) {
        let deadline = Instant::now() + 4 * PATIENCE;
        let last = last_change(server);
        while applied(self.root.path(), &self.keys) != last {
            assert!(
                Instant::now() < deadline,
                "{} is at {} of {last}, its link {:?}",
                self.device,
                applied(self.root.path(), &self.keys),
                self.link().state(),
            );
            std::thread::sleep(Duration::from_millis(10));
        }
        assert_same(archive, self.root.path(), &self.keys);
    }
}

fn network() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .thread_name("network")
        .enable_all()
        .build()
        .unwrap()
}

/// The last thing the worker heard of the account's presence.
fn presence_now(server: &Server, before: bool) -> bool {
    server
        .commands("1")
        .into_iter()
        .filter_map(|command| match command {
            Command::SetOnline(online) => Some(online),
            _ => None,
        })
        .next_back()
        .unwrap_or(before)
}

/// This process's memory in KiB and its open files.
fn footprint() -> (u64, usize) {
    let status = std::fs::read_to_string("/proc/self/status").unwrap_or_default();
    let resident = status
        .lines()
        .find_map(|line| line.strip_prefix("VmRSS:"))
        .and_then(|rest| rest.split_whitespace().next()?.parse().ok())
        .unwrap_or(0);
    let files = std::fs::read_dir("/proc/self/fd").map_or(0, Iterator::count);
    (resident, files)
}

/// Whatever happens in between, at the end each desktop holds exactly the
/// server's rows, hears what comes next, and once all are gone nobody holds
/// the account online.
#[test]
fn a_week_in_small() {
    let seed = variable("ZAPFAST_SOAK_SEED").unwrap_or(1);
    let length = variable("ZAPFAST_SOAK_SECONDS").map(Duration::from_secs);
    let mut rng = Rng::new(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15));
    let network = network();
    let mut place = Place::new();
    turn(place.archive(), 0, 200, 2_000);
    let mut seats = [
        Seat::new(&network, &place, DEVICE),
        Seat::new(&network, &place, OTHER),
    ];
    let mut next = 200;
    let mut online = false;
    let mut counts = [0u32; 10];
    let began = Instant::now();
    let mut said = Instant::now();
    let mut step = 0;
    while length.map_or(step < 120, |length| began.elapsed() < length) {
        step += 1;
        let what = rng.below(20);
        let which = rng.below(seats.len());
        let seat = &mut seats[which];
        match what {
            // The server files messages and tells of them.
            0..=8 => {
                let count = 1 + rng.below(30);
                turn(place.archive(), next, count, 200 + rng.below(4_000));
                next += count;
                place.server().emit("1", typing(CHAT));
                counts[0] += 1;
            }
            // And a change too large for one reply.
            9 => {
                turn(place.archive(), next, 40, 30_000);
                next += 40;
                counts[1] += 1;
            }
            10 | 11 => {
                match seat.up {
                    Some(_) => seat.kill(),
                    None => {
                        let config = seat.config(&place);
                        seat.open(config);
                    }
                }
                counts[2] += 1;
            }
            12 | 13 => {
                seat.relay.weather.no_tcp.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(30 + rng.below(60) as u64));
                seat.relay.weather.no_tcp.store(false, Ordering::SeqCst);
                counts[3] += 1;
            }
            14 => {
                seat.relay.weather.stalled.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(rng.below(400) as u64));
                seat.relay.weather.stalled.store(false, Ordering::SeqCst);
                counts[4] += 1;
            }
            15 => {
                // 300 KB a second, or as fast as it goes.
                let carries = [0, 0, 300][rng.below(3)];
                seat.relay.weather.carries.store(carries, Ordering::SeqCst);
                counts[5] += 1;
            }
            16 => {
                place.stop();
                std::thread::sleep(Duration::from_millis(rng.below(100) as u64));
                place.start();
                online = false;
                counts[6] += 1;
            }
            17 => {
                // Killed in the middle of a turn, which is then not there.
                let archive = place.archive.take().unwrap();
                archive.begin_batch().unwrap();
                let row = crate::archive::tests::message(CHAT, "half", 9, false);
                archive.insert_message(&row, None).unwrap();
                drop(archive);
                place.stop();
                place.start();
                online = false;
                counts[7] += 1;
            }
            _ => {
                if seat.up.is_some() {
                    let shown = rng.below(2) == 0;
                    seat.backend().send(Command::SetOnline(shown));
                    counts[8] += 1;
                }
            }
        }
        if matches!(what, 16 | 17) {
            let address = place.server().listening.local_addr();
            for seat in &seats {
                *seat.relay.server.lock().unwrap() = address;
            }
        }
        for seat in &seats {
            if let Some((_, backend)) = &seat.up {
                let _ = backend.poll();
            }
        }
        online = presence_now(place.server(), online);
        std::thread::sleep(Duration::from_millis(rng.below(40) as u64));
        if length.is_some() && said.elapsed() >= Duration::from_secs(60) {
            said = Instant::now();
            let (memory, files) = footprint();
            println!(
                "a_week_in_small: {} s, {step} steps, {next} messages, {} MiB, {files} files",
                began.elapsed().as_secs(),
                memory / 1024
            );
        }
    }

    for seat in &mut seats {
        seat.relay.weather.carries.store(0, Ordering::SeqCst);
        if seat.up.is_none() {
            let config = seat.config(&place);
            seat.open(config);
        }
        seat.backend().send(Command::SetOnline(true));
    }
    turn(place.archive(), next, 3, 100);
    next += 3;
    for seat in &seats {
        seat.follows(place.server(), place.archive());
        connected(seat.link());
    }
    let (messages, distinct, half): (i64, i64, i64) = place
        .archive()
        .connection_for_test()
        .query_row(
            "SELECT COUNT(*), COUNT(DISTINCT id), COUNT(*) FILTER (WHERE id = 'half') FROM messages",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    let filed = next as i64;
    assert_eq!((messages, distinct, half), (filed, filed, 0));
    for seat in &seats {
        let _ = seat.backend().poll();
    }
    place.server().emit("1", typing(CHAT));
    for seat in &seats {
        event(seat.backend(), is_typing);
        for file in crate::archive::replica::staging_files(&replica_path(seat.root.path())) {
            assert!(!file.exists(), "no staging file is left");
        }
    }
    wait_until("the account is online", || {
        online = presence_now(place.server(), online);
        online
    });
    for seat in &mut seats {
        seat.kill();
    }
    wait_until("nobody holds the account online", || {
        online = presence_now(place.server(), online);
        !online
    });
    let (memory, files) = footprint();
    println!(
        "a_week_in_small: {step} steps in {} s, seed {seed}, {next} messages, {} MiB, {files} files; \
         turns {}, large {}, desktops started or killed {}, cut {}, stalled {}, slowed {}, \
         restarts {}, kills {}, presence {}",
        began.elapsed().as_secs(),
        memory / 1024,
        counts[0],
        counts[1],
        counts[2],
        counts[3],
        counts[4],
        counts[5],
        counts[6],
        counts[7],
        counts[8],
    );
}

/// Desktops come and go; the server keeps nothing of one that is gone. The
/// process's memory is only looked at in a long run, where nothing else
/// runs beside it.
#[test]
fn reconnects_leave_nothing_behind() {
    let length = variable("ZAPFAST_SOAK_SECONDS").map(Duration::from_secs);
    let server = capturing_server();
    let archive = server_archive(&server);
    turn(&archive, 0, 50, 500);
    let files = scratch();
    let large = files.path().join("fixture.bin");
    fixture(&large, 600 * 1024);
    let folders = scratch();
    let keys = ReplicaKeys::memory();
    let began = Instant::now();
    let mut cycles = 0;
    let mut marks: Vec<(u64, usize)> = Vec::new();
    let mut next_mark = Duration::ZERO;
    while length.map_or(cycles < 15, |length| began.elapsed() < length) {
        let (link, backend) = replica_desktop(&server, folders.path(), &keys);
        backend.send(Command::SetOnline(true));
        backend.send(Command::Composing {
            chat: CHAT.into(),
            composing: true,
        });
        server.command("1", |command| {
            matches!(
                command,
                Command::Composing {
                    composing: true,
                    ..
                }
            )
        });
        // It goes in the middle of an upload.
        backend.send(send_files(CHAT, vec![large.clone()]));
        if cycles % 3 == 0 {
            server.drop_connections();
        }
        drop(backend);
        drop(link);
        let (mut offline, mut paused) = (false, false);
        wait_until("it lets go of presence and typing", || {
            for command in server.commands("1") {
                match command {
                    Command::SetOnline(online) => offline = !online,
                    Command::Composing { composing, .. } => paused = !composing,
                    _ => {}
                }
            }
            offline && paused
        });
        cycles += 1;
        if let Some(length) = length
            && began.elapsed() >= next_mark
        {
            next_mark = began.elapsed() + length / 20;
            marks.push(footprint());
            let (memory, files) = marks[marks.len() - 1];
            println!(
                "reconnects_leave_nothing_behind: {} s, {cycles} cycles, {memory} KiB, {files} files",
                began.elapsed().as_secs()
            );
        }
    }
    wait_until("no upload is left", || {
        std::fs::read_dir(server.data.uploads_dir()).map_or(0, Iterator::count) <= cycles
            && std::fs::read_dir(server.data.snapshots_dir()).map_or(0, Iterator::count) == 0
    });
    if marks.len() >= 10 {
        // After the first quarter the caches are as large as they get.
        let (early, last) = (marks[marks.len() / 4], marks[marks.len() - 1]);
        assert!(
            last.0 <= early.0 + early.0 / 4 + 16 * 1024,
            "memory grew from {} to {} KiB",
            early.0,
            last.0
        );
        assert!(
            last.1 <= early.1 + 8,
            "open files grew from {} to {}",
            early.1,
            last.1
        );
    }
}

/// A desktop killed with half a snapshot on its disk starts over cleanly.
#[test]
fn a_desktop_killed_in_the_middle_of_a_snapshot_takes_another() {
    let network = network();
    let place = Place::new();
    turn(place.archive(), 0, 200, 20_000);
    let mut seat = Seat::new(&network, &place, DEVICE);
    // Four megabytes at two a second.
    seat.relay.weather.carries.store(2_000, Ordering::SeqCst);
    let config = seat.config(&place);
    seat.open(config.clone());
    let [download, _] = crate::archive::replica::staging_files(&replica_path(seat.root.path()));
    wait_until("some of it is here", || {
        std::fs::metadata(&download).is_ok_and(|file| file.len() > 500_000)
    });
    seat.kill();
    assert!(!replica_path(seat.root.path()).exists());
    turn(place.archive(), 200, 10, 100);
    seat.relay.weather.carries.store(0, Ordering::SeqCst);
    seat.open(config);
    seat.follows(place.server(), place.archive());
    assert!(!download.exists());
    wait_until("the server's copies are gone", || {
        std::fs::read_dir(place.server().data.snapshots_dir()).map_or(0, Iterator::count) == 0
    });
}

/// Copies a folder, as a backup does: new files with the old bytes.
fn copy_folder(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let target = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &target);
        } else {
            std::fs::copy(entry.path(), target).unwrap();
        }
    }
}

/// One turn that files a person nobody knew, which conflicts with nothing a
/// replica may have: only the numbers can tell that it does not belong.
fn learn(archive: &Archive, number: usize) {
    archive.begin_batch().unwrap();
    archive
        .upsert_contact(&crate::model::Contact {
            id: format!("{number:012}@s.whatsapp.net"),
            full_name: Some(format!("Fixture {number}")),
            first_name: None,
            push_name: None,
            saved: false,
        })
        .unwrap();
    archive.end_batch().unwrap();
}

/// The server's data restored from a backup older than the desktops: they
/// had changes under numbers that the restored server gives to others. One
/// stayed open all along, one comes back once the numbers are past its own.
#[test]
fn desktops_ahead_of_a_restored_server_end_where_it_is() {
    let network = network();
    let mut place = Place::new();
    turn(place.archive(), 0, 20, 100);
    let mut open = Seat::new(&network, &place, DEVICE);
    let mut away = Seat::new(&network, &place, OTHER);
    for seat in [&mut open, &mut away] {
        let config = seat.config(&place);
        seat.open(config);
        seat.follows(place.server(), place.archive());
    }

    // The backup, taken with the server stopped.
    let data = place.root.clone();
    place.stop();
    let backup = Arc::new(scratch());
    copy_folder(data.path(), backup.path());

    // The server goes on; everyone follows it.
    let mut place = Place::over(data);
    let moved = |seats: &[&Seat], place: &Place| {
        for seat in seats {
            *seat.relay.server.lock().unwrap() = place.server().listening.local_addr();
        }
    };
    moved(&[&open, &away], &place);
    for n in 0..5 {
        learn(place.archive(), n);
    }
    open.follows(place.server(), place.archive());
    away.follows(place.server(), place.archive());
    away.kill();

    // Its disk is lost, and the backup takes its place.
    place.stop();
    let place = Place::over(backup);
    moved(&[&open, &away], &place);
    for n in 0..9 {
        learn(place.archive(), 100 + n);
    }
    open.follows(place.server(), place.archive());
    let config = away.config(&place);
    away.open(config);
    away.follows(place.server(), place.archive());

    // Nobody goes on asking for what the lost server had.
    std::thread::sleep(QUIET);
    let before = open.relay.weather.passed.load(Ordering::SeqCst);
    std::thread::sleep(Duration::from_secs(1));
    let asked = open.relay.weather.passed.load(Ordering::SeqCst) - before;
    assert!(asked < 20_000, "{asked} bytes in a quiet second");
}

/// The server is updated, its archive's schema with it, and speaks another
/// protocol: the desktop says which side to update, still reads its copy,
/// and goes on by itself once the versions match.
#[test]
fn an_updated_server_is_told_apart_and_followed_once_versions_match() {
    let network = network();
    let mut place = Place::new();
    turn(place.archive(), 0, 20, 100);
    let mut seat = Seat::new(&network, &place, DEVICE);
    let config = seat.config(&place);
    seat.open(config);
    seat.follows(place.server(), place.archive());

    place.stop();
    place.start();
    place.server().devices.updated.store(true, Ordering::SeqCst);
    place
        .archive()
        .connection_for_test()
        .execute_batch("ALTER TABLE contacts ADD COLUMN fixture TEXT")
        .unwrap();
    let path = server_dirs(place.server(), "1").archive_db();
    assert!(place.archive().capture_if_enabled(&path));
    turn(place.archive(), 20, 5, 100);
    *seat.relay.server.lock().unwrap() = place.server().listening.local_addr();
    let update_this = Reach::Stopped(Stop::VersionMismatch {
        update: Side::Client,
    });
    wait_until("the desktop says what is wrong", || {
        seat.link().reach() == update_this
    });
    // It knocks again, and shows nothing else meanwhile.
    let knocks = || {
        let devices = &place.server().devices;
        devices.handshakes.load(Ordering::SeqCst)
    };
    let before = knocks();
    wait_until("it knocks again", || {
        assert_eq!(seat.link().reach(), update_this);
        knocks() >= before + 3
    });
    place
        .server()
        .devices
        .updated
        .store(false, Ordering::SeqCst);
    connected(seat.link());
    seat.follows(place.server(), place.archive());
}

/// A full disk on either side holds a replica up and spoils nothing: what
/// was there stays readable, and it goes on once there is room.
#[test]
fn a_disk_that_takes_nothing_is_tried_again() {
    let network = network();
    let place = Place::new();
    turn(place.archive(), 0, 20, 100);
    let mut seat = Seat::new(&network, &place, DEVICE);
    // The desktop cannot write the snapshot, then the server cannot make it.
    let folder = replica_path(seat.root.path());
    let config = seat.config(&place);
    account("1", seat.root.path());
    let [download, _] = crate::archive::replica::staging_files(&folder);
    let snapshots = place.server().data.snapshots_dir();
    std::fs::remove_dir(&snapshots).unwrap();
    std::fs::write(&snapshots, b"no folder").unwrap();
    seat.open(config);
    connected(seat.link());
    std::thread::sleep(QUIET);
    assert!(seat.link().state().is_connected(), "the connection stays");
    assert!(!folder.exists());
    // Only now is there a folder on the server, and none may be made here.
    std::fs::create_dir(&download).unwrap();
    std::fs::write(download.join("fixture"), b"in the way").unwrap();
    std::fs::remove_file(&snapshots).unwrap();
    std::fs::create_dir(&snapshots).unwrap();
    wait_until("a snapshot was made for nothing", || {
        std::fs::read_dir(&snapshots).unwrap().count() > 0
    });
    assert!(!folder.exists());
    std::fs::remove_dir_all(&download).unwrap();
    seat.follows(place.server(), place.archive());
}
