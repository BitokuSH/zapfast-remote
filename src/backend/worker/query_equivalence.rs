//! A replica answers the window's queries as the server's worker does
//! (remote mode, Phase 5 step 5.5): the same events, in the same order,
//! with the same content on the wire. The server's worker files a first
//! sync and the extras a chat holds (stars, pins, polls and votes, a quote
//! and a mention by privacy id, contacts, calls, statuses), a desktop takes
//! a snapshot, and every query runs on both sides. Each answer is compared
//! as the wire carries it to a window: the worker's rows lose their server
//! paths there, which a replica's rows never had, and the wire drops what
//! only the server knows (a poll's voters by name).
//!
//! All the data is synthetic: made-up ids, names, text and keys.

use super::replica_sync::{Desktop, history, server_worker};
use super::write_batching::synthetic_history;
use super::*;
use crate::archive::PollVote;
use crate::archive::replicated::scratch;
use crate::backend::queries::{self, ArchiveLens};
use crate::model::{
    CallStatus, Contact, Delivery, MentionRef, PAGE, PollState, Quoted, STATUS_LIFE_SECS,
    StatusUpdate,
};
use crate::remote::convert::{BlobResolver, Outbound, ServerFiles, UploadedFiles, outbound};
use crate::remote::wire::{BlobRef, RemoteAccountId, UploadId};

const GROUP: &str = "120363000000000@g.us";
const DIRECT: &str = "491500000001@s.whatsapp.net";
const ME: &str = "15550000000@s.whatsapp.net";
const ME_LID: &str = "88880000001@lid";
/// A group member known to us only by a privacy id in some rows.
const MEMBER_LID: &str = "77770000001";
const MEMBER_PN: &str = "491700000001";
/// Later than every message of the synthetic sync.
const LATE: i64 = 1_800_000_000;

/// A server with no files to publish: rows lose their paths, as on the
/// wire when the client lacks the file.
struct NoFiles;

impl BlobResolver for NoFiles {
    fn publish(&mut self, _: &BlobRef, _: &std::path::Path) -> bool {
        false
    }
    fn name(&mut self, _: &std::path::Path) -> Option<BlobRef> {
        None
    }
    fn resolve(&self, _: &BlobRef) -> Option<std::path::PathBuf> {
        None
    }
}

impl UploadedFiles for NoFiles {
    fn path(&self, _: UploadId) -> Option<std::path::PathBuf> {
        None
    }
    fn upload_of(&self, _: &std::path::Path) -> Option<UploadId> {
        None
    }
    fn stage_pack(&mut self, _: &str, _: &[UploadId]) -> Option<std::path::PathBuf> {
        None
    }
}

fn message(chat: &str, id: &str, timestamp: i64, content: Content) -> Message {
    Message {
        id: id.to_owned(),
        chat: chat.to_owned(),
        sender: chat.to_owned(),
        sender_name: None,
        from_me: false,
        timestamp,
        history_order: None,
        content,
        status: Delivery::None,
        delivered_at: None,
        read_at: None,
        quoted: None,
        reactions: Vec::new(),
        edited: false,
        mentions: Vec::new(),
        forwarded: false,
        thumbnail: None,
    }
}

fn text(chat: &str, id: &str, timestamp: i64, body: &str) -> Message {
    message(
        chat,
        id,
        timestamp,
        Content::Text {
            text: body.to_owned(),
            preview: None,
        },
    )
}

fn poll(id: &str, timestamp: i64) -> Message {
    message(
        GROUP,
        id,
        timestamp,
        Content::Poll {
            question: format!("fixture poll {id}"),
            options: vec!["one".into(), "two".into(), "three".into()],
            state: PollState::default(),
        },
    )
}

fn vote(poll: &str, voter: &str, at: i64, from_me: bool, choices: Vec<usize>) -> PollVote {
    PollVote {
        chat: GROUP.to_owned(),
        poll: poll.to_owned(),
        voter: voter.to_owned(),
        sender: voter.to_owned(),
        update_id: format!("V{at}"),
        at,
        from_me,
        choices: Some(choices),
        encrypted: None,
    }
}

fn call(chat: &str, id: &str, timestamp: i64, status: CallStatus) -> Message {
    message(
        chat,
        id,
        timestamp,
        Content::Call {
            video: false,
            status,
            duration: 30,
            group: false,
            participants: None,
        },
    )
}

fn status(id: &str, sender: &str, timestamp: i64) -> StatusUpdate {
    StatusUpdate {
        id: id.to_owned(),
        sender: sender.to_owned(),
        sender_name: Some("Fixture poster".into()),
        timestamp,
        from_me: false,
        content: Content::Text {
            text: format!("fixture status {id}"),
            preview: None,
        },
        background: Some(0xff00_8000),
        viewed: false,
        download_failed: false,
    }
}

/// Files what a chat holds beyond its messages, as the worker files it.
fn file_extras(archive: &Archive) {
    archive.set_meta("me_pn", ME).unwrap();
    archive.set_meta("me_lid", ME_LID).unwrap();
    archive
        .set_meta("chat_privacy_ready_v1", "complete")
        .unwrap();
    archive.put_lid(MEMBER_LID, MEMBER_PN).unwrap();
    archive
        .upsert_contact(&Contact {
            id: format!("{MEMBER_PN}@s.whatsapp.net"),
            full_name: Some("Fixture Friend".into()),
            first_name: Some("Friend".into()),
            push_name: None,
            saved: true,
        })
        .unwrap();

    // A quote of a member by privacy id that mentions them.
    let mut quoting = text(GROUP, "Q1", LATE, "replying to a fixture line");
    quoting.sender = format!("{MEMBER_PN}@s.whatsapp.net");
    quoting.quoted = Some(Quoted {
        chat: None,
        id: "M5".into(),
        sender: format!("{MEMBER_LID}@lid"),
        sender_name: Some("stale label".into()),
        summary: format!("fixture hello @{MEMBER_LID}"),
        labelled: Some(false),
        mentions: Vec::new(),
    });
    quoting.mentions = vec![MentionRef {
        user: MEMBER_LID.into(),
        id: format!("{MEMBER_LID}@lid"),
    }];
    archive.insert_message(&quoting, None).unwrap();
    let mut mine = text(GROUP, "Q2", LATE + 1, "fixture line of my own");
    mine.from_me = true;
    mine.sender = ME_LID.to_owned();
    mine.quoted = Some(Quoted {
        chat: Some(format!("{MEMBER_LID}@lid")),
        id: "X1".into(),
        sender: ME_LID.to_owned(),
        sender_name: None,
        summary: "a quote across chats".into(),
        labelled: None,
        mentions: vec![MentionRef {
            user: MEMBER_LID.into(),
            id: format!("{MEMBER_LID}:3@lid"),
        }],
    });
    archive.insert_message(&mine, None).unwrap();

    // Two polls: one with a key, votes and its history, one with neither.
    archive.insert_message(&poll("P1", LATE + 2), None).unwrap();
    archive.save_poll(GROUP, "P1", ME, &[5; 32]).unwrap();
    archive
        .save_poll_vote(&vote("P1", ME, LATE + 3, true, vec![0]))
        .unwrap();
    archive
        .save_poll_vote(&vote(
            "P1",
            &format!("{MEMBER_LID}@lid"),
            LATE + 4,
            false,
            vec![0, 2],
        ))
        .unwrap();
    archive.mark_poll_history(GROUP, "P1").unwrap();
    archive.insert_message(&poll("P2", LATE + 5), None).unwrap();

    // Calls, both ways.
    archive
        .insert_message(&call(DIRECT, "C1", LATE + 6, CallStatus::Missed), None)
        .unwrap();
    let mut placed = call(
        DIRECT,
        &format!("{}placed", crate::model::CALL_ENTRY_PREFIX),
        LATE + 7,
        CallStatus::Missed,
    );
    placed.from_me = true;
    archive.insert_message(&placed, None).unwrap();

    // Stars and pins in both chats, one pin expired.
    for (chat, id, at) in [(GROUP, "M5", 10), (GROUP, "Q1", 11), (DIRECT, "C1", 12)] {
        archive.star(chat, id, at).unwrap();
    }
    let now = crate::util::now();
    archive.pin(GROUP, "M9", now - 10, now + 86_400).unwrap();
    archive.pin(GROUP, "P1", now - 5, now + 86_400).unwrap();
    archive.pin(GROUP, "M13", now - 100, now - 50).unwrap();

    // A live status and one past its day.
    archive
        .put_status(&status(
            "S1",
            &format!("{MEMBER_PN}@s.whatsapp.net"),
            now - 60,
        ))
        .unwrap();
    archive
        .put_status(&status("S2", DIRECT, now - STATUS_LIFE_SECS - 60))
        .unwrap();
}

/// The queries a window asks, as many shapes as the archive holds.
fn queries(archive: &Archive) -> Vec<Command> {
    let newest = archive.messages(GROUP, None, PAGE).unwrap();
    let first = newest.first().expect("a full page");
    let before = (first.timestamp, first.id.clone());
    let image = archive
        .messages(GROUP, None, 400)
        .unwrap()
        .into_iter()
        .find(|message| matches!(message.content, Content::Image { .. }))
        .expect("an image in the group")
        .id;
    vec![
        Command::LoadChat {
            chat: GROUP.into(),
            before: None,
        },
        Command::LoadChat {
            chat: GROUP.into(),
            before: Some(before.clone()),
        },
        Command::LoadChat {
            chat: DIRECT.into(),
            before: None,
        },
        Command::LoadChat {
            chat: "499999999999@s.whatsapp.net".into(),
            before: None,
        },
        Command::LoadUntil {
            chat: GROUP.into(),
            id: "M5".into(),
            before: before.clone(),
        },
        Command::LoadUntil {
            chat: GROUP.into(),
            id: "GONE".into(),
            before,
        },
        Command::LoadPins(GROUP.into()),
        Command::LoadPins(DIRECT.into()),
        Command::LoadChatMedia {
            chat: GROUP.into(),
            around: None,
        },
        Command::LoadChatMedia {
            chat: GROUP.into(),
            around: Some(image),
        },
        Command::ListChatShared {
            chat: GROUP.into(),
            request: 7,
        },
        Command::SearchMessages {
            query: "synthetic".into(),
        },
        Command::SearchMessages {
            query: "fixture".into(),
        },
        Command::SearchMessages {
            query: "nothing matches this".into(),
        },
        Command::SearchChatMessages {
            chat: GROUP.into(),
            query: "reply".into(),
            from: None,
            until: None,
        },
        Command::SearchChatMessages {
            chat: GROUP.into(),
            query: "synthetic".into(),
            from: Some(1_700_000_000),
            until: Some(1_700_005_000),
        },
        Command::LoadStarred,
        Command::LoadCallLog,
        Command::LoadStatuses,
    ]
}

/// An event as a window gets it over the wire, to compare: its JSON on the
/// wire, or its debug form for an event the wire does not carry.
fn seen(event: Event) -> String {
    let event = match event {
        Event::Stars { chat, ids } => {
            let mut ids: Vec<String> = ids.into_iter().collect();
            ids.sort();
            Event::Stars {
                chat,
                ids: ids.into_iter().collect(),
            }
        }
        other => other,
    };
    let account = RemoteAccountId("fixture".into());
    let mut files = ServerFiles {
        account: &account,
        blobs: &mut NoFiles,
        uploads: &mut NoFiles,
    };
    let debug = format!("{event:?}");
    match outbound(event, &mut files) {
        Ok(converted) => match converted.value {
            Outbound::Broadcast(body) => serde_json::to_string(&body).unwrap(),
            Outbound::Reply(body) => serde_json::to_string(&body).unwrap(),
        },
        Err(_) => debug,
    }
}

#[test]
fn a_replica_answers_every_query_as_the_servers_worker_does() {
    let folder = scratch();
    let path = folder.path().join("server/archive.db");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let (mut worker, events, _keep) = server_worker(&path);
    history(&mut worker, &events, synthetic_history(12, 400, 7));
    let mut turn = worker.begin_turn();
    file_extras(&worker.archive);
    worker.end_turn(&mut turn);
    // The worker reads its ids, numbers and contacts as it does at start.
    worker.load_state();
    while events.try_recv().is_ok() {}

    let mut desktop = Desktop::new(folder.path(), &path);
    desktop.snapshot();
    let replica = desktop.replica().archive();
    let lens = ArchiveLens::load(replica, worker.locale);

    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let mut compared = 0;
    // Commands are not `Clone`: each side gets its own copy of the list.
    let asked = queries(&worker.archive);
    for (command, again) in asked.into_iter().zip(queries(&worker.archive)) {
        let name = crate::remote::classify::command_name(&command);
        let local = match queries::answer(replica, &lens, again) {
            Ok(events) => events,
            Err(_) => panic!("{name} is a query the replica answers"),
        };
        runtime.block_on(worker.handle_command(command));
        let served: Vec<Event> = events.try_iter().collect();
        assert!(!served.is_empty(), "{name}: the worker answered");
        let served: Vec<String> = served.into_iter().map(seen).collect();
        let local: Vec<String> = local.into_iter().map(seen).collect();
        assert_eq!(served.len(), local.len(), "{name}: as many events");
        for (served, local) in served.iter().zip(&local) {
            assert_eq!(served, local, "{name}: the same event");
        }
        compared += served.len();
    }
    assert!(compared >= 20, "the queries answered something");
}

/// The answers carry what the fixture filed: ids resolved through the
/// archive's numbers, the contact's name, and the poll's votes.
#[test]
fn a_replicas_answers_resolve_people_and_count_votes_from_the_archive() {
    let folder = scratch();
    let path = folder.path().join("server/archive.db");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let (mut worker, events, _keep) = server_worker(&path);
    history(&mut worker, &events, synthetic_history(4, 60, 4));
    file_extras(&worker.archive);
    let mut desktop = Desktop::new(folder.path(), &path);
    desktop.snapshot();
    let replica = desktop.replica().archive();
    let lens = ArchiveLens::load(replica, crate::i18n::Locale::default());

    let page = queries::page(replica, &lens, &GROUP.to_owned(), None);
    let Event::Messages { messages, .. } = page else {
        panic!("a page");
    };
    let quoting = messages.iter().find(|row| row.id == "Q1").unwrap();
    let quoted = quoting.quoted.as_ref().unwrap();
    let member = format!("{MEMBER_PN}@s.whatsapp.net");
    assert_eq!(quoted.sender, member);
    assert_eq!(quoted.sender_name.as_deref(), Some("Fixture Friend"));
    assert_eq!(quoted.summary, format!("fixture hello @{MEMBER_PN}"));
    assert_eq!(quoting.mentions[0].id, member);
    let mine = messages.iter().find(|row| row.id == "Q2").unwrap();
    let quoted = mine.quoted.as_ref().unwrap();
    assert_eq!(quoted.sender, ME);
    assert_eq!(quoted.chat.as_deref(), Some(member.as_str()));
    assert_eq!(quoted.mentions[0].user, MEMBER_PN);
    assert_eq!(quoted.mentions[0].id, member);

    let state = |id: &str| match &messages.iter().find(|row| row.id == id).unwrap().content {
        Content::Poll { state, .. } => state.clone(),
        _ => panic!("a poll"),
    };
    let voted = state("P1");
    assert_eq!(voted.counts, vec![2, 0, 1]);
    assert_eq!(voted.selected, vec![0]);
    assert_eq!(voted.voters, 2);
    assert!(voted.can_vote && voted.history_complete && !voted.refresh_needed);
    assert!(
        voted.votes.is_empty(),
        "the wire never carries voters by name"
    );
    let unknown = state("P2");
    assert!(!unknown.can_vote && !unknown.history_complete && unknown.refresh_needed);

    let Event::Statuses(statuses) = queries::statuses(replica, crate::util::now()) else {
        panic!("statuses");
    };
    assert_eq!(
        statuses
            .iter()
            .map(|post| post.id.as_str())
            .collect::<Vec<_>>(),
        ["S1"],
        "a post past its day is left out"
    );
}

/// A replica opened while its server is out of reach gives the window the
/// state the server's worker replays, less what only a running worker
/// knows: the link, a sync under way, the link preview setting and the
/// blocklist (step 5.6).
#[test]
fn a_replica_gives_the_state_the_servers_worker_replays() {
    let folder = scratch();
    let path = folder.path().join("server/archive.db");
    std::fs::create_dir_all(path.parent().unwrap()).unwrap();
    let (mut worker, events, _keep) = server_worker(&path);
    history(&mut worker, &events, synthetic_history(12, 400, 7));
    let mut turn = worker.begin_turn();
    file_extras(&worker.archive);
    worker.end_turn(&mut turn);
    worker.load_state();
    while events.try_recv().is_ok() {}

    let mut desktop = Desktop::new(folder.path(), &path);
    desktop.snapshot();
    let replica = desktop.replica().archive();
    let lens = ArchiveLens::load(replica, worker.locale);
    let local = queries::startup(replica, &lens);

    worker.replay_state();
    let Some(Event::StateReplay(served)) = events.try_iter().last() else {
        panic!("the worker replays its state");
    };
    let comparable = |events: Vec<Event>| -> Vec<String> {
        events
            .into_iter()
            .filter(|event| {
                !matches!(
                    event,
                    Event::Link(_)
                        | Event::LinkPreviewsDisabled(_)
                        | Event::Syncing(_)
                        | Event::Blocklist { .. }
                )
            })
            .map(|event| match event {
                // The worker lists its contacts from a map.
                Event::Contacts(mut contacts) => {
                    contacts.sort_by(|a, b| a.id.cmp(&b.id));
                    Event::Contacts(contacts)
                }
                other => other,
            })
            .map(seen)
            .collect()
    };
    assert!(
        served
            .iter()
            .any(|event| matches!(event, Event::Chats(chats) if chats.len() >= 12)),
        "the worker showed its chats"
    );
    assert!(
        served.iter().any(|event| matches!(event, Event::Me { .. })),
        "and who we are"
    );
    let served = comparable(served);
    let local = comparable(local);
    assert_eq!(served.len(), local.len(), "as many events");
    for (served, local) in served.iter().zip(&local) {
        assert_eq!(served, local, "the same event");
    }
}
