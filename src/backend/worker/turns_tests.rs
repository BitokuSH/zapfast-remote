//! A server's worker commits each turn with one changeset. The messages are
//! the catch-up benchmark's synthetic backlog.

use super::super::*;

fn queued(worker: &Worker, count: usize) -> mpsc::UnboundedReceiver<RuntimeEvent> {
    let (sender, waiting) = mpsc::unbounded_channel();
    let messages: Vec<_> = (0..count)
        .map(|n| super::super::catch_up_bench::backlog_message("T", n, 6, 1_760_000_000))
        .collect();
    for chunk in messages.chunks(20) {
        let event = wa_events::Event::Messages(
            wa_events::MessageBatch::builder()
                .messages(chunk.to_vec().into())
                .origin(wa_events::BatchOrigin::OfflineDrain)
                .build(),
        );
        let _ = sender.send(RuntimeEvent::WhatsApp {
            session: worker.account_session,
            event: Arc::new(event),
        });
    }
    waiting
}

fn logged(worker: &Worker) -> i64 {
    worker
        .archive
        .connection_for_test()
        .query_row("SELECT COUNT(*) FROM change_log", [], |row| row.get(0))
        .unwrap()
}

#[test]
fn a_turn_commits_with_one_changeset() {
    let directory = tempfile::tempdir().unwrap();
    let (mut worker, events, _commands, _wa) = super::super::receipt_tests::worker();
    worker.archive =
        Archive::open_encrypted_for_test(&directory.path().join("archive.db"), &[7; 32]).unwrap();
    // Without capture a turn is no batch, and writes commit as they did.
    let mut turn = worker.begin_turn();
    assert!(!turn);
    assert!(!worker.archive.in_batch_for_test());
    worker.end_turn(&mut turn);

    let clock = worker.archive.start_capture_for_test();
    let before = logged(&worker);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut waiting = queued(&worker, 120);
    let mut turn = worker.begin_turn();
    assert!(turn);
    runtime.block_on(async {
        // Several runs of events, each batched on its own as on a desktop,
        // nest inside the turn.
        while let Ok(event) = waiting.try_recv() {
            worker.runtime_events(event, &mut waiting).await;
            while events.try_recv().is_ok() {}
        }
    });
    assert_eq!(
        logged(&worker),
        before,
        "nothing ships before the turn ends"
    );
    worker.end_turn(&mut turn);
    assert!(!turn);
    assert!(!worker.archive.in_batch_for_test());
    assert_eq!(logged(&worker), before + 1);
    assert_eq!(
        clock.last(),
        Some(worker.archive.change_log_state().unwrap().last)
    );
    assert_eq!(worker.archive.count_messages_for_test().unwrap(), 120);

    // A turn that changes nothing ships nothing.
    let mut turn = worker.begin_turn();
    worker.end_turn(&mut turn);
    assert_eq!(logged(&worker), before + 1);
}

#[test]
fn backfills_without_work_leave_the_log_alone() {
    let directory = tempfile::tempdir().unwrap();
    let (mut worker, events, _commands, _wa) = super::super::receipt_tests::worker();
    worker.archive =
        Archive::open_encrypted_for_test(&directory.path().join("archive.db"), &[7; 32]).unwrap();
    worker.archive.start_capture_for_test();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut waiting = queued(&worker, 60);
    let mut turn = worker.begin_turn();
    runtime.block_on(async {
        while let Ok(event) = waiting.try_recv() {
            worker.runtime_events(event, &mut waiting).await;
        }
    });
    worker.end_turn(&mut turn);
    while events.try_recv().is_ok() {}
    // The startup backfills, as `run` calls them: the first pass may bring
    // the archive up to date, after which a restart finds nothing to do and
    // ships nothing, nor asks for a snapshot.
    let startup = |worker: &mut Worker| {
        let backfills = worker.begin_backfills();
        worker.backfill();
        worker.backfill_wrapped_stickers();
        worker.backfill_extended_polls();
        worker.backfill_media_albums();
        worker.backfill_video_notes();
        worker.backfill_view_once();
        worker.backfill_motion_photos();
        worker.backfill_hd_copies();
        worker.backfill_group_status_mentions();
        worker.backfill_interactive();
        worker.adopt_broadcast_lists();
        worker.relocate_media();
        worker.end_backfills(backfills);
    };
    startup(&mut worker);
    let settled = worker.archive.change_log_state().unwrap();
    startup(&mut worker);
    assert_eq!(worker.archive.change_log_state().unwrap(), settled);
}
