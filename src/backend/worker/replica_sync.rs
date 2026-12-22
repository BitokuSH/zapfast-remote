//! A remote desktop's replica of a server's archive, kept up to date while
//! the server's worker files a first sync, a replay of it, the phone's
//! deletions and a catch-up (ADR-007, Phase 5 steps 5.3 and 5.4): the
//! fixtures of `write_batching` and `catch_up_bench`, smaller. After each
//! step the replica holds what the server's archive holds, table by table.
//!
//! `replica_bandwidth_bench` is ignored, so it never runs with the suite:
//! it measures what a first sync (a snapshot) and a week's catch-up (the
//! changes) cost on the wire (NFR-5). Run it alone:
//!
//! ```sh
//! cargo test --release --all-features --lib replica_bandwidth_bench -- --ignored --nocapture
//! ```
//!
//! `ZAPFAST_BENCH_CHATS` and `ZAPFAST_BENCH_MESSAGES` size the first sync,
//! `ZAPFAST_BENCH_WEEK` the catch-up's messages. All the data is
//! synthetic: made-up ids, names, text and keys.

use std::path::{Path, PathBuf};

use super::catch_up_bench::backlog_message;
use super::write_batching::{deletion, synthetic_history};
use super::*;
use crate::archive::feed::{self, Feed};
use crate::archive::replica::{Expected, Replica, staging_files};
use crate::archive::replicated::{assert_same_tables, scratch};
use crate::remote::codec::{chunks, encode_blob, encode_frame};
use crate::remote::wire::{
    CHANGES_BUDGET, ChangeBatch, ChangePiece, ChangeSeq, Frame, Reply, ReplyBody, RequestId,
};

const ME_IN_GROUPS: &str = "15550000000@s.whatsapp.net";
const SERVER_KEY: [u8; 32] = [7; 32];
const TRANSPORT: [u8; 32] = [3; 32];
const CLIENT_KEY: [u8; 32] = [9; 32];

fn setting(name: &str, default: usize) -> usize {
    std::env::var(name)
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(default)
}

fn mib(bytes: u64) -> f64 {
    bytes as f64 / (1024.0 * 1024.0)
}

/// A server's worker whose archive at `path` captures its changes.
pub(super) fn server_worker(path: &Path) -> (Worker, std::sync::mpsc::Receiver<Event>, impl Sized) {
    let (mut worker, events, commands, wa) = super::receipt_tests::worker();
    worker.archive = Archive::open_encrypted_for_test(path, &SERVER_KEY).unwrap();
    worker.archive.start_capture_for_test();
    worker.me_pn = Some(ME_IN_GROUPS.to_owned());
    (worker, events, (commands, wa))
}

/// Runs `queued` through the worker's event loop, all queued at once, as
/// the runtime hands them over.
fn run_events(
    worker: &mut Worker,
    events: &std::sync::mpsc::Receiver<Event>,
    queued: Vec<RuntimeEvent>,
) {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let (sender, mut waiting) = mpsc::unbounded_channel();
    for event in queued {
        let _ = sender.send(event);
    }
    drop(sender);
    runtime.block_on(async {
        while let Some(event) = waiting.recv().await {
            // One turn a pass, as the worker's loop runs on a server.
            let mut turn = worker.begin_turn();
            worker.runtime_events(event, &mut waiting).await;
            worker.end_turn(&mut turn);
            while events.try_recv().is_ok() {}
        }
    });
}

/// A catch-up of `count` messages in `chats` chats, in the library's
/// batches of 200.
fn catch_up(worker: &Worker, prefix: &str, count: usize, chats: usize) -> Vec<RuntimeEvent> {
    let batch: Vec<_> = (0..count)
        .map(|n| backlog_message(prefix, n, chats, 1_760_000_000))
        .collect();
    batch
        .chunks(200)
        .map(|chunk| RuntimeEvent::WhatsApp {
            session: worker.account_session,
            event: Arc::new(wa_events::Event::Messages(
                wa_events::MessageBatch::builder()
                    .messages(chunk.to_vec().into())
                    .origin(wa_events::BatchOrigin::OfflineDrain)
                    .build(),
            )),
        })
        .collect()
}

pub(super) fn history(
    worker: &mut Worker,
    events: &std::sync::mpsc::Receiver<Event>,
    chunks: Vec<ParsedHistory>,
) {
    for chunk in chunks {
        let mut turn = worker.begin_turn();
        worker.apply_history(chunk, true);
        worker.end_turn(&mut turn);
        while events.try_recv().is_ok() {}
    }
}

/// A desktop's replica of the archive at `archive`.
pub(super) struct Desktop {
    archive: PathBuf,
    replica_path: PathBuf,
    feed: Feed,
    replica: Option<Replica>,
}

/// What reached the desktop, as the wire carries it.
#[derive(Default, Debug)]
struct Carried {
    replies: usize,
    changes: usize,
    changeset: u64,
    wire: u64,
}

impl Desktop {
    pub(super) fn new(folder: &Path, archive: &Path) -> Self {
        let replica_path = folder.join("desktop/replica.db");
        std::fs::create_dir_all(replica_path.parent().unwrap()).unwrap();
        Self {
            archive: archive.to_owned(),
            feed: Feed::open_with_key(archive, &SERVER_KEY).unwrap(),
            replica_path,
            replica: None,
        }
    }

    /// Takes a snapshot; the bytes its blob chunks take on the wire.
    pub(super) fn snapshot(&mut self) -> u64 {
        let staging = self.archive.with_file_name("1.snapshot");
        let made = feed::snapshot(&self.archive, &SERVER_KEY, &staging, &TRANSPORT).unwrap();
        let file = std::fs::read(&staging).unwrap();
        let wire: u64 = chunks(1, &file)
            .map(|chunk| encode_blob(&chunk).unwrap().len() as u64)
            .sum();
        let download = staging_files(&self.replica_path)[0].clone();
        std::fs::rename(&staging, &download).unwrap();
        let installed = Replica::install(
            &self.replica_path,
            &download,
            &TRANSPORT,
            &CLIENT_KEY,
            Expected {
                seq: made.seq,
                epoch: &made.epoch,
            },
            self.replica.take(),
        )
        .unwrap();
        self.replica = Some(installed);
        wire
    }

    /// Pulls every change after the replica's, as the client asks for them.
    fn pull(&mut self) -> Carried {
        let replica = self.replica.as_mut().expect("a snapshot first");
        let mut carried = Carried::default();
        let mut partial: Vec<u8> = Vec::new();
        loop {
            let reply = self
                .feed
                .changes(replica.applied(), partial.len() as u64, CHANGES_BUDGET)
                .unwrap();
            assert!(!reply.must_snapshot, "the log covers the replica");
            if reply.pieces.is_empty() {
                return carried;
            }
            let frame = Frame::Reply(Reply {
                id: RequestId(1),
                body: ReplyBody::Changes(ChangeBatch {
                    pieces: reply
                        .pieces
                        .iter()
                        .map(|piece| ChangePiece {
                            seq: ChangeSeq(piece.seq),
                            epoch: piece.epoch.clone(),
                            total: piece.total,
                            offset: piece.offset,
                            bytes: piece.bytes.clone(),
                        })
                        .collect(),
                    last: ChangeSeq(reply.last),
                    must_snapshot: false,
                }),
            });
            carried.wire += encode_frame(&frame).unwrap().len() as u64;
            carried.replies += 1;
            for piece in reply.pieces {
                carried.changeset += piece.bytes.len() as u64;
                partial.extend_from_slice(&piece.bytes);
                if partial.len() as u64 == piece.total.unwrap() {
                    replica
                        .apply(piece.seq, &piece.epoch, &std::mem::take(&mut partial))
                        .unwrap();
                    carried.changes += 1;
                }
            }
        }
    }

    /// The replica, once a snapshot is installed.
    pub(super) fn replica(&self) -> &Replica {
        self.replica.as_ref().expect("a snapshot first")
    }

    #[track_caller]
    fn assert_same(&self, worker: &Worker) {
        assert_same_tables(
            worker.archive.connection_for_test(),
            self.replica.as_ref().unwrap().connection_for_test(),
        );
    }
}

#[test]
fn a_replica_holds_what_the_servers_worker_filed_table_by_table() {
    let folder = scratch();
    let path = folder.path().join("server/archive.db");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let (mut worker, events, _keep) = server_worker(&path);
    let mut desktop = Desktop::new(folder.path(), &path);

    // Half a first sync, then the desktop links and takes a snapshot.
    let mut chunks = synthetic_history(30, 900, 7);
    let rest = chunks.split_off(chunks.len() / 2);
    history(&mut worker, &events, chunks);
    desktop.snapshot();
    desktop.assert_same(&worker);

    // The rest of it, and a replay of all of it, as the phone sends.
    history(&mut worker, &events, rest);
    let carried = desktop.pull();
    assert!(carried.changes > 0);
    desktop.assert_same(&worker);
    history(&mut worker, &events, synthetic_history(30, 900, 7));
    desktop.pull();
    desktop.assert_same(&worker);

    // The phone's deletions, half naming messages the archive has.
    let chat_ids: Vec<String> = worker
        .archive
        .chats()
        .unwrap()
        .into_iter()
        .map(|chat| chat.id)
        .collect();
    let removals: Vec<RuntimeEvent> = (0..200)
        .map(|i| {
            let chat = &chat_ids[i % chat_ids.len()];
            let id = if i % 2 == 0 {
                format!("M{}", i * 3 + 1)
            } else {
                format!("GONE{i}")
            };
            deletion(&worker, chat, &id)
        })
        .collect();
    run_events(&mut worker, &events, removals);
    desktop.pull();
    desktop.assert_same(&worker);

    // A catch-up after time away, then it is read.
    let backlog = catch_up(&worker, "B", 600, 20);
    run_events(&mut worker, &events, backlog);
    desktop.pull();
    desktop.assert_same(&worker);
    let mut turn = worker.begin_turn();
    for chat in worker.archive.chats().unwrap().into_iter().take(10) {
        worker.archive.set_unread(&chat.id, 0).unwrap();
    }
    worker.end_turn(&mut turn);
    desktop.pull();
    desktop.assert_same(&worker);

    // A second desktop that links now gets the same from a snapshot.
    let other = folder.path().join("second");
    std::fs::create_dir_all(&other).unwrap();
    let mut second = Desktop::new(&other, &path);
    second.snapshot();
    second.assert_same(&worker);
}

#[test]
#[ignore = "a benchmark: run alone with --ignored --nocapture"]
fn replica_bandwidth_bench() {
    let chats = setting("ZAPFAST_BENCH_CHATS", 2_000);
    let messages = setting("ZAPFAST_BENCH_MESSAGES", 40_000);
    let week = setting("ZAPFAST_BENCH_WEEK", 15_000);
    let folder = scratch();
    let path = folder.path().join("server/archive.db");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let (mut worker, events, _keep) = server_worker(&path);

    history(&mut worker, &events, synthetic_history(chats, messages, 40));
    let archive_size = std::fs::metadata(&path).map_or(0, |meta| meta.len())
        + std::fs::metadata(path.with_extension("db-wal")).map_or(0, |meta| meta.len());
    let mut desktop = Desktop::new(folder.path(), &path);
    let started = Instant::now();
    let snapshot = desktop.snapshot();
    let took = started.elapsed();
    println!(
        "first sync: {chats} chats, {messages} messages; archive {:.1} MiB; snapshot on the wire {:.1} MiB, made and installed in {:.2} s",
        mib(archive_size),
        mib(snapshot),
        took.as_secs_f64()
    );

    // A week away: the catch-up the phone sends, then most of it read.
    let backlog = catch_up(&worker, "W", week, 60);
    run_events(&mut worker, &events, backlog);
    let mut turn = worker.begin_turn();
    for chat in worker.archive.chats().unwrap().into_iter().take(60) {
        worker.archive.set_unread(&chat.id, 0).unwrap();
    }
    worker.end_turn(&mut turn);
    let started = Instant::now();
    let carried = desktop.pull();
    let took = started.elapsed();
    desktop.assert_same(&worker);
    println!(
        "a week's catch-up: {week} messages; {} changes in {} replies, changesets {:.2} MiB, on the wire {:.2} MiB ({:.2} KiB a message), applied in {:.2} s",
        carried.changes,
        carried.replies,
        mib(carried.changeset),
        mib(carried.wire),
        carried.wire as f64 / 1024.0 / week as f64,
        took.as_secs_f64()
    );
    let fresh = Desktop::new(&folder.path().join("fresh"), &path).snapshot();
    println!(
        "the same desktop by a new snapshot instead: {:.1} MiB",
        mib(fresh)
    );
}
