//! Conversion tests. The round trips run over the demo's sample account
//! (`demo::populate` and its scenes), so every Action and Broadcast built
//! from it crosses `to wire -> JSON -> from wire` and comes back unchanged
//! apart from the documented substitutions.

use std::collections::{BTreeSet, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use serde::Serialize;
use serde::de::DeserializeOwned;

use super::memory::{BlobTable, UploadTable};
use super::rows::{self, RowVisitor, content_files};
use super::*;
use crate::app::App;
use crate::backend::{Command, Event, LinkStatus, Unsent};
use crate::model::{
    Chat, ChatId, ChatMedia, Content, Gif, MediaItem, Message, ReplyTarget, StatusUpdate,
    StickerPack,
};
use crate::paths::AppDirs;
use crate::remote::classify::{
    COMMANDS, CommandClass, EVENTS, EventClass, command_class, command_name, event_class,
    event_name,
};
use crate::remote::wire::{Action, BlobKind, StickerFile};
use crate::settings::{NotificationSound, Settings};

const CLIENT_ROOT: &str = "/client-cache/zapfast";

/// One side's view of the other's files: the blob table is the server's
/// resolver and the client's cache, the upload table the client's uploads
/// and the server's store.
struct Files {
    account: RemoteAccountId,
    blobs: BlobTable,
    uploads: UploadTable,
}

impl Files {
    fn new(server_root: &Path) -> Self {
        let account = RemoteAccountId("1".into());
        Self {
            blobs: BlobTable::new(account.clone(), server_root, Path::new(CLIENT_ROOT)),
            uploads: UploadTable::default(),
            account,
        }
    }

    fn server(&mut self) -> ServerFiles<'_> {
        ServerFiles {
            account: &self.account,
            blobs: &mut self.blobs,
            uploads: &mut self.uploads,
        }
    }

    fn client(&mut self) -> ClientFiles<'_> {
        ClientFiles {
            account: &self.account,
            cache: &self.blobs,
            uploads: &mut self.uploads,
        }
    }

    fn server_root(&self) -> String {
        self.blobs.server_root.to_string_lossy().into_owned()
    }
}

/// The demo's sample account, with one scene applied.
struct Demo {
    app: App,
    root: PathBuf,
    _dir: tempfile::TempDir,
}

fn demo(scene: Option<&str>) -> Demo {
    let dir = tempfile::Builder::new()
        .prefix("zapfast-convert-")
        .tempdir()
        .unwrap();
    let (mut app, _events) = App::headless(AppDirs::under(dir.path()), Settings::default());
    crate::demo::populate(&mut app);
    crate::demo::apply_flags(&mut app, scene);
    Demo {
        app,
        root: dir.path().to_path_buf(),
        _dir: dir,
    }
}

/// The scenes whose sample data the round trips cover: the base account
/// and those that add media, motion, carousels, polls, statuses, stickers,
/// labels, communities, stars and calls.
const SCENES: &[Option<&str>] = &[
    None,
    Some("photos"),
    Some("media-album"),
    Some("motion"),
    Some("video"),
    Some("carousel"),
    Some("interactive-media"),
    Some("poll-results"),
    Some("message-info"),
    Some("updates-picture"),
    Some("stickers"),
    Some("sticker-sound-bubble"),
    Some("sticker-pack-message"),
    Some("labels"),
    Some("communities"),
    Some("starred"),
    Some("call-entries"),
];

fn through_json<T: Serialize + DeserializeOwned>(value: &T) -> (T, serde_json::Value) {
    let encoded = serde_json::to_value(value).expect("encodes");
    let decoded = serde_json::from_value(encoded.clone()).expect("decodes");
    (decoded, encoded)
}

fn strings<'a>(value: &'a serde_json::Value, out: &mut Vec<&'a str>) {
    match value {
        serde_json::Value::String(text) => out.push(text),
        serde_json::Value::Array(items) => items.iter().for_each(|item| strings(item, out)),
        serde_json::Value::Object(map) => {
            for (key, item) in map {
                out.push(key);
                strings(item, out);
            }
        }
        _ => {}
    }
}

/// No string on the wire, key or value, holds a path under `root`.
fn assert_no_path(value: &serde_json::Value, root: &str, what: &str) {
    let mut found = Vec::new();
    strings(value, &mut found);
    assert!(
        found.iter().all(|text| !text.contains(root)),
        "{what} carries a local path on the wire"
    );
}

// Events.

/// Sends an event from the server to the client: converted, encoded and
/// decoded, converted back. Returns the client's event and the wire JSON.
fn event_trip(event: Event, files: &mut Files) -> (Converted<Event>, serde_json::Value) {
    let name = event_name(&event);
    let out = outbound(event, &mut files.server()).unwrap_or_else(|error| panic!("{error}"));
    let root = files.server_root();
    match out.value {
        Outbound::Broadcast(body) => {
            #[cfg(any(feature = "remote", feature = "server"))]
            through_codec(wire::Frame::Notice(wire::Notice {
                account: RemoteAccountId("1".into()),
                after_change: None,
                body: body.clone(),
            }));
            let (body, json) = through_json(&body);
            assert_no_path(&json, &root, name);
            let back = event_from_broadcast(body, &mut files.client())
                .unwrap_or_else(|error| panic!("{error}"));
            (back, json)
        }
        Outbound::Reply(body) => {
            #[cfg(any(feature = "remote", feature = "server"))]
            through_codec(wire::Frame::Reply(wire::Reply {
                id: RequestId(1),
                body: body.clone(),
            }));
            let (body, json) = through_json(&body);
            assert_no_path(&json, &root, name);
            let back = event_from_reply(body, &mut files.client())
                .unwrap_or_else(|error| panic!("{error}"));
            (back, json)
        }
    }
}

/// The same wire value through the MessagePack codec: it must round trip,
/// and survive the codec's mutation pass.
#[cfg(any(feature = "remote", feature = "server"))]
fn through_codec(frame: wire::Frame) {
    crate::remote::codec::tests::exercise(&frame);
}

fn json_round<T: Serialize + DeserializeOwned>(value: &mut T) {
    *value = through_json(value).0;
}

/// The documented substitutions on rows: download state is not encoded, a
/// custom sound stays on the server, and a card nested past a carousel has
/// no blob.
struct Normalize;

impl RowVisitor for Normalize {
    fn message(&mut self, message: &mut Message) {
        json_round(message);
        for (kind, path) in content_files(&mut message.content) {
            if kind.is_none() {
                *path = None;
            }
        }
    }

    fn chat(&mut self, chat: &mut Chat) {
        json_round(chat);
        if matches!(chat.notification_sound, Some(NotificationSound::Custom(_))) {
            chat.notification_sound = None;
        }
    }

    fn status(&mut self, status: &mut StatusUpdate) {
        json_round(status);
        for (kind, path) in content_files(&mut status.content) {
            if kind.is_none() {
                *path = None;
            }
        }
    }

    fn media_item(&mut self, _: &ChatId, _: &mut MediaItem) {}
}

/// What the client should see: the event with the row substitutions made,
/// and every server path moved to where the client caches it.
fn expected(mut event: Event, files: &Files) -> String {
    rows::visit(&mut event, &mut Normalize);
    format!("{event:?}").replace(&as_debugged(&files.server_root()), CLIENT_ROOT)
}

/// `path` as `Debug` writes it inside a value: Windows' separators doubled.
fn as_debugged(path: &str) -> String {
    let quoted = format!("{path:?}");
    quoted[1..quoted.len() - 1].to_owned()
}

fn sorted<K: Ord + Clone, V: Clone>(map: &HashMap<K, V>) -> Vec<(K, V)> {
    let mut items: Vec<_> = map.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
    items.sort_by(|a, b| a.0.cmp(&b.0));
    items
}

/// The events the demo account's state gives: its chats, every
/// conversation, the answers about them, and the account's lists.
fn demo_events(demo: &Demo) -> Vec<Event> {
    let app = &demo.app;
    let mut events = vec![
        Event::Chats(app.chats.clone()),
        Event::Contacts(sorted(&app.contacts).into_iter().map(|(_, c)| c).collect()),
        Event::Labels(app.labels.clone()),
        Event::Communities(app.communities.clone()),
        Event::StarredList(app.starred.clone()),
        Event::CallLog(app.call_log.clone()),
        Event::Statuses(app.statuses.clone()),
        Event::Drafts(sorted(&app.drafts)),
    ];
    if let Some(chat) = app.chats.first() {
        events.push(Event::ChatUpdated(Box::new(chat.clone())));
        events.push(Event::BlocklistMapped {
            from: chat.id.clone(),
            to: chat.id.clone(),
            chats: app.chats.iter().take(3).cloned().collect(),
            state: Default::default(),
        });
    }
    let mut chats: Vec<_> = app.conversations.keys().cloned().collect();
    chats.sort();
    for chat in chats {
        let messages = app.conversations[&chat].messages.clone();
        let Some(last) = messages.last().cloned() else {
            continue;
        };
        events.push(Event::MessageUpdated(Box::new(last.clone())));
        events.push(Event::Incoming {
            chat: chat.clone(),
            message: Box::new(last),
            notify: true,
        });
        events.push(Event::ChatMedia {
            chat: chat.clone(),
            around: None,
            items: messages.iter().flat_map(MediaItem::of_message).collect(),
        });
        events.push(Event::ChatShared {
            request: 1,
            result: Ok(ChatMedia::collect(chat.clone(), messages.clone(), 500)),
        });
        events.push(Event::SearchHits {
            query: "a".into(),
            messages: messages.clone(),
        });
        events.push(Event::ChatHits {
            chat: chat.clone(),
            query: "a".into(),
            from: None,
            until: Some(1),
            messages: messages.clone(),
            truncated: false,
        });
        events.push(Event::Messages {
            chat,
            messages,
            older: false,
            complete: true,
        });
    }
    events
}

/// Whether any message of the scenes carried a downloaded file, so the
/// round trips really cover filling paths from the cache.
fn has_files(event: &mut Event) -> bool {
    struct Any(bool);
    impl RowVisitor for Any {
        fn message(&mut self, message: &mut Message) {
            self.0 |= content_files(&mut message.content)
                .iter()
                .any(|(kind, path)| kind.is_some() && path.is_some());
        }
        fn chat(&mut self, _: &mut Chat) {}
        fn status(&mut self, status: &mut StatusUpdate) {
            self.0 |= content_files(&mut status.content)
                .iter()
                .any(|(_, path)| path.is_some());
        }
        fn media_item(&mut self, _: &ChatId, item: &mut MediaItem) {
            self.0 |= item.path.is_some();
        }
    }
    let mut any = Any(false);
    rows::visit(event, &mut any);
    any.0
}

#[test]
fn every_broadcast_and_reply_from_the_demo_survives_the_wire() {
    let mut with_files = BTreeSet::new();
    let mut statuses_with_files = false;
    for scene in SCENES {
        let demo = demo(*scene);
        let mut files = Files::new(&demo.root);
        for (original, mut copy) in demo_events(&demo).into_iter().zip(demo_events(&demo)) {
            if has_files(&mut copy) {
                with_files.insert(event_name(&copy));
                statuses_with_files |= matches!(copy, Event::Statuses(_));
            }
            let name = event_name(&original);
            let (back, _) = event_trip(original, &mut files);
            assert_eq!(event_name(&back.value), name);
            assert_eq!(
                format!("{:?}", back.value),
                expected(copy, &files),
                "{name} in scene {scene:?}"
            );
        }
    }
    // The scenes hold downloaded attachments, carousel images, motion clips
    // and status pictures, so filling from the cache is exercised.
    for name in [
        "Messages",
        "Incoming",
        "ChatMedia",
        "ChatShared",
        "SearchHits",
    ] {
        assert!(
            with_files.contains(name),
            "no scene had a downloaded file in {name}"
        );
    }
    assert!(statuses_with_files, "no status scene had a picture");
}

#[test]
fn no_server_path_reaches_a_client() {
    for scene in SCENES {
        let demo = demo(*scene);
        let mut files = Files::new(&demo.root);
        let root = files.server_root();
        for event in demo_events(&demo) {
            let name = event_name(&event);
            let out = outbound(event, &mut files.server()).unwrap();
            let json = match &out.value {
                Outbound::Broadcast(body) => serde_json::to_value(body).unwrap(),
                Outbound::Reply(body) => serde_json::to_value(body).unwrap(),
            };
            assert_no_path(&json, &root, name);
            // Nor through `Debug`, which a log line would use.
            assert!(!format!("{:?}", out.value).contains(&root), "{name}");
        }
        // Whatever was published is fetchable by blob, and named only by it.
        for blob in files.blobs.published.keys() {
            assert!(!serde_json::to_string(blob).unwrap().contains(&root));
        }
    }
}

#[test]
fn rows_paths_stay_empty_until_the_client_has_the_blob() {
    let demo = demo(Some("photos"));
    let mut files = Files::new(&demo.root);
    let event = demo
        .app
        .conversations
        .iter()
        .map(|(chat, conversation)| Event::Messages {
            chat: chat.clone(),
            messages: conversation.messages.clone(),
            older: false,
            complete: true,
        })
        .find_map(|mut event| has_files(&mut event).then_some(event))
        .expect("the photos scene has downloaded photos");
    let out = outbound(event, &mut files.server()).unwrap().value;
    // Nothing is cached yet.
    files.blobs.uncached = files.blobs.published.keys().cloned().collect();
    let Outbound::Broadcast(body) = out else {
        panic!("Messages is a broadcast");
    };
    let converted = event_from_broadcast(body, &mut files.client()).unwrap();
    let mut back = converted.value;
    assert!(!has_files(&mut back));
    // Each file the server holds is listed for the link to fetch, once, and
    // only those.
    let listed: HashSet<BlobRef> = converted
        .wiring
        .iter()
        .map(|wiring| match wiring {
            Wiring::RowBlob { blob, copying } => {
                assert_eq!(*copying, Copying::Automatic, "the scene's photos are small");
                blob.clone()
            }
            other => panic!("only rows' files are listed: {other:?}"),
        })
        .collect();
    assert_eq!(listed.len(), converted.wiring.len());
    assert_eq!(
        listed,
        files
            .blobs
            .published
            .keys()
            .cloned()
            .collect::<HashSet<_>>()
    );
}

fn server_file(demo: &Demo, name: &str) -> PathBuf {
    demo.root.join("cache").join(name)
}

fn call_update(started: Option<Instant>) -> crate::calls::CallUpdate {
    crate::calls::CallUpdate {
        generation: 7,
        chat: "491701111111@s.whatsapp.net".into(),
        direction: crate::model::CallDirection::Outgoing,
        video: true,
        phase: crate::calls::CallPhase::Active,
        started,
        muted: true,
        camera_on: true,
        speaker_muted: true,
        remote_video: true,
        video_requested: false,
        outcome: None,
        peer_audio: Some(crate::calls::PeerAudio::Stalled),
        lost_devices: Vec::new(),
        microphone: Some("mic".into()),
        speaker: Some("speaker".into()),
        camera: Some("camera".into()),
        group: Some(crate::calls::GroupCall::default()),
    }
}

/// One event of every Broadcast and Reply variant the demo state does not
/// already give, with paths under the demo's root.
fn other_events(demo: &Demo) -> Vec<Event> {
    use crate::group_admin::{Added, Failure, InviteLink, MemberChange, Permission};
    let chat = demo.app.chats[0].id.clone();
    let group = "120363000000000001@g.us".to_owned();
    let message = demo.app.conversations[&chat].messages[0].id.clone();
    vec![
        Event::Link(LinkStatus::Connected),
        Event::Link(LinkStatus::Failed("gone".into())),
        Event::Me {
            id: chat.clone(),
            lid: Some("1@lid".into()),
            name: Some("Me".into()),
            about: None,
        },
        Event::ChatRemoved { chat: chat.clone() },
        Event::ChatCleared {
            chat: chat.clone(),
            through: 5,
        },
        Event::MessageDeleted {
            chat: chat.clone(),
            id: message.clone(),
        },
        Event::Typing {
            chat: group.clone(),
            sender: chat.clone(),
            activity: Some(crate::model::ChatActivity::RecordingAudio),
        },
        Event::Presence {
            id: chat.clone(),
            online: true,
            last_seen: None,
        },
        Event::Avatar {
            id: chat.clone(),
            full: true,
            path: Some(server_file(demo, "avatars/full.jpg")),
        },
        Event::Avatar {
            id: group.clone(),
            full: false,
            path: None,
        },
        Event::Media {
            card: Some(1),
            chat: chat.clone(),
            message: message.clone(),
            result: Ok(server_file(demo, "media/card-1.jpg")),
        },
        Event::Media {
            card: None,
            chat: chat.clone(),
            message: message.clone(),
            result: Err("No longer on WhatsApp's servers".into()),
        },
        Event::Motion {
            chat: chat.clone(),
            message: message.clone(),
            result: Ok(server_file(demo, "media/clip.mp4")),
        },
        Event::DownloadProgress {
            chat: chat.clone(),
            message: message.clone(),
            percent: 40,
        },
        Event::StarChanged {
            chat: chat.clone(),
            message: message.clone(),
            starred: true,
            local: false,
        },
        Event::Pins {
            chat: chat.clone(),
            items: Vec::new(),
        },
        Event::PinChanged {
            chat: chat.clone(),
            message: message.clone(),
            pinned: true,
        },
        Event::ChatSharedChanged(chat.clone()),
        Event::Blocklist {
            state: Default::default(),
            error: Some(crate::blocking::Failure::Offline),
        },
        Event::LinkPreviewsDisabled(true),
        Event::Syncing(true),
        Event::SyncProgress(42),
        Event::OlderFetched {
            chat: chat.clone(),
            more: true,
            silent: false,
        },
        Event::ReceiptsPrivacy { disabled: true },
        Event::StateReplay(vec![
            Event::Link(LinkStatus::Connected),
            Event::Chats(demo.app.chats.clone()),
            Event::LinkPreviewsDisabled(false),
        ]),
        Event::AccountPrivacy {
            values: vec![(
                crate::privacy::PrivacyKind::LastSeen,
                crate::privacy::PrivacyChoice::Contacts,
            )],
            failed: false,
        },
        Event::PinLimit(3),
        Event::GroupSaving {
            chat: group.clone(),
            saving: true,
        },
        Event::TimerSaving {
            chat: group.clone(),
            saving: false,
        },
        Event::AccountRemoved,
        Event::ArchiveFailed {
            archived: false,
            failure: crate::backend::ArchiveFailure::Read,
        },
        Event::Stars {
            chat: chat.clone(),
            ids: vec![message.clone()],
        },
        Event::HistoryUnavailable {
            chat: chat.clone(),
            error: "offline".into(),
        },
        Event::ForwardLimit {
            from_chat: chat.clone(),
            messages: vec![message.clone()],
            limit: 5,
        },
        Event::Receipts(crate::model::MessageReceipts {
            chat: group.clone(),
            message: message.clone(),
            recipients: vec![crate::model::Recipient {
                id: chat.clone(),
                expected: true,
                delivered_at: Some(1),
                read_at: None,
                played_at: None,
            }],
        }),
        Event::InteractiveReplyState {
            chat: chat.clone(),
            message: message.clone(),
            pending: true,
        },
        Event::PollCreated {
            chat: group.clone(),
            error: None,
        },
        Event::PollVoted {
            chat: group.clone(),
            message: message.clone(),
            error: Some("no".into()),
        },
        Event::CommunitiesRefreshFailed("no".into()),
        Event::SubgroupJoined {
            community: group.clone(),
            subgroup: group.clone(),
            error: None,
        },
        Event::StickerPackPreview(Ok((
            StickerPack {
                name: "Fun".into(),
                dir: server_file(demo, "preview/Fun"),
                stickers: vec![
                    server_file(demo, "preview/Fun/0.webp"),
                    server_file(demo, "preview/Fun/1.webp"),
                ],
                local: false,
            },
            "Someone".into(),
        ))),
        Event::StickerPackPreview(Err("gone".into())),
        Event::UploadEnded { id: 3 },
        Event::AccountPrivacySaved {
            kind: crate::privacy::PrivacyKind::Online,
        },
        Event::AccountPrivacyFailed {
            kind: crate::privacy::PrivacyKind::Online,
        },
        Event::InvitePreview {
            code: "AbCdEf123".into(),
            result: Ok(crate::model::InviteInfo {
                id: group.clone(),
                subject: "Group".into(),
                description: None,
                members: 3,
                approval: false,
            }),
        },
        Event::InviteJoined {
            code: "AbCdEf123".into(),
            result: Ok((group.clone(), true)),
        },
        Event::GroupInviteLink {
            chat: group.clone(),
            reset: true,
            result: Ok(InviteLink::new("https://chat.whatsapp.com/AbCdEf123".into()).unwrap()),
        },
        Event::GroupInviteLink {
            chat: group.clone(),
            reset: false,
            result: Err(Failure::Refused),
        },
        Event::GroupMembersAdded {
            chat: group.clone(),
            result: Ok(Added {
                chat: group.clone(),
                added: vec![chat.clone()],
                refused: Vec::new(),
            }),
        },
        Event::GroupPermissionSaved {
            chat: group.clone(),
            permission: Permission::EditInfo,
            result: Ok(()),
        },
        Event::GroupMemberChanged {
            chat: group.clone(),
            member: chat.clone(),
            change: MemberChange::Demote,
            result: Err(Failure::Timeout),
        },
        Event::GroupCreated {
            request: 4,
            result: Ok(crate::new_group::Created {
                chat: group.clone(),
                unadded: vec![chat.clone()],
            }),
        },
        Event::ContactFailed {
            request: 5,
            error: "no".into(),
        },
        Event::ContactReady {
            request: 5,
            id: chat.clone(),
            name: Some("Ada".into()),
        },
        Event::StatusPosted { attempt: 2 },
        Event::StatusFailed {
            attempt: 2,
            error: "no".into(),
        },
        Event::SendRefused {
            chat: chat.clone(),
            quoting: Some(ReplyTarget {
                id: message.clone(),
                chat: None,
            }),
            unsent: Unsent::Text("hi".into()),
            reason: crate::backend::Refusal::Blocked,
        },
        Event::SendRefused {
            chat: chat.clone(),
            quoting: None,
            unsent: Unsent::Image {
                width: 1,
                height: 1,
                rgba: vec![1, 2, 3, 4],
                view_once: true,
                caption: None,
            },
            reason: crate::backend::Refusal::UnsupportedViewOnce,
        },
        Event::Info("saved".into()),
        Event::Error("failed".into()),
    ]
}

#[test]
fn every_other_broadcast_and_reply_survives_the_wire() {
    let demo = demo(None);
    let mut files = Files::new(&demo.root);
    for (original, copy) in other_events(&demo).into_iter().zip(other_events(&demo)) {
        let name = event_name(&original);
        let (back, _) = event_trip(original, &mut files);
        assert_eq!(
            format!("{:?}", back.value),
            expected(copy, &files),
            "{name}"
        );
    }
}

#[test]
fn a_state_replay_carries_only_the_account_s_state() {
    let demo = demo(None);
    let mut files = Files::new(&demo.root);
    let replay = Event::StateReplay(vec![
        Event::Syncing(false),
        Event::Error("not state".into()),
        Event::SearchHits {
            query: "q".into(),
            messages: Vec::new(),
        },
        Event::Chats(Vec::new()),
    ]);
    let (back, _) = event_trip(replay, &mut files);
    let Event::StateReplay(events) = back.value else {
        panic!("a replay");
    };
    assert!(matches!(
        events.as_slice(),
        [Event::Syncing(false), Event::Chats(chats)] if chats.is_empty()
    ));
}

#[test]
fn every_broadcast_and_reply_variant_is_covered() {
    let demo = demo(None);
    let mut names: BTreeSet<&str> = demo_events(&demo)
        .iter()
        .chain(other_events(&demo).iter())
        .map(event_name)
        .collect();
    // Tested on their own below.
    names.extend(["Stickers", "Call", "PhoneOnlyCall", "UploadProgress"]);
    names.insert("SendRefused");
    for row in EVENTS {
        if matches!(row.class, EventClass::Broadcast | EventClass::Reply) {
            assert!(
                names.contains(row.variant),
                "{} is not round-tripped",
                row.variant
            );
        }
    }
}

#[test]
fn stickers_cross_as_blobs_and_come_back_as_cached_copies() {
    let demo = demo(Some("stickers"));
    let mut files = Files::new(&demo.root);
    let favorite = server_file(&demo, "stickers/fav.webp");
    let recent = server_file(&demo, "stickers/recent.webp");
    let received = server_file(&demo, "stickers/received.webp");
    let mut favorites = vec![favorite.clone()];
    favorites.extend(demo.app.stickers_saved.iter().cloned());
    let event = Event::Stickers {
        favorites: favorites.clone(),
        packs: vec![StickerPack {
            name: "Mine".into(),
            dir: demo.root.join("packs/Mine"),
            stickers: vec![demo.root.join("packs/Mine/a.webp")],
            local: true,
        }],
        recent: vec![recent.clone()],
        received: vec![received.clone()],
        emojis: [
            (favorite.clone(), vec!["😀".into()]),
            (recent.clone(), vec!["🎉".into()]),
        ]
        .into_iter()
        .collect(),
    };
    let (back, json) = event_trip(event, &mut files);
    // Each computer keeps its own packs.
    assert!(!json.to_string().contains("Mine"));
    let Event::Stickers {
        favorites: back_favorites,
        packs,
        recent: back_recent,
        received: back_received,
        emojis,
    } = back.value
    else {
        panic!("Stickers comes back as Stickers");
    };
    let client = |path: &PathBuf| files.blobs.client_path(path);
    assert_eq!(
        back_favorites,
        favorites.iter().map(client).collect::<Vec<_>>()
    );
    assert_eq!(back_recent, vec![client(&recent)]);
    assert_eq!(back_received, vec![client(&received)]);
    assert!(packs.is_empty());
    assert_eq!(emojis.len(), 2);
    assert_eq!(emojis[&client(&favorite)], vec!["😀".to_owned()]);
    assert_eq!(emojis[&client(&recent)], vec!["🎉".to_owned()]);
}

#[test]
fn a_call_crosses_without_the_server_s_devices_or_clock() {
    let demo = demo(None);
    let mut files = Files::new(&demo.root);
    let started = Instant::now() - Duration::from_secs(30);
    for (event, phone_only) in [
        (Event::Call(Box::new(call_update(Some(started)))), false),
        (Event::PhoneOnlyCall(Box::new(call_update(None))), true),
    ] {
        let (back, json) = event_trip(event, &mut files);
        assert!(!json.to_string().contains("\"mic\""));
        let update = match back.value {
            Event::Call(update) if !phone_only => update,
            Event::PhoneOnlyCall(update) if phone_only => update,
            other => panic!("{} came back", event_name(&other)),
        };
        let original = call_update(update.started.map(|_| started));
        // The call's own state crosses whole.
        assert_eq!(update.generation, original.generation);
        assert_eq!(update.chat, original.chat);
        assert_eq!(update.direction, original.direction);
        assert_eq!(update.phase, original.phase);
        assert_eq!(update.muted, original.muted);
        assert_eq!(update.camera_on, original.camera_on);
        assert_eq!(update.remote_video, original.remote_video);
        assert_eq!(update.peer_audio, original.peer_audio);
        assert_eq!(update.group, original.group);
        // The devices and the silenced speaker are the client's own.
        assert!(!update.speaker_muted);
        assert!(update.lost_devices.is_empty());
        assert_eq!(
            (update.microphone, update.speaker, update.camera),
            (None, None, None)
        );
        // `started` is rebuilt from how long the call has been up.
        match update.started {
            Some(at) => {
                assert!(!phone_only);
                let drift =
                    at.saturating_duration_since(started) + started.saturating_duration_since(at);
                assert!(drift < Duration::from_secs(5));
            }
            None => assert!(phone_only),
        }
    }
}

#[test]
fn upload_gates_are_wired_on_both_sides() {
    let demo = demo(None);
    let mut files = Files::new(&demo.root);
    let gate = crate::model::UploadGate::default();
    let event = Event::UploadProgress {
        id: 9,
        gate: gate.clone(),
        chat: demo.app.chats[0].id.clone(),
        name: "photo.jpg".into(),
        percent: 0,
        seconds_left: None,
    };
    let out = outbound(event, &mut files.server()).unwrap();
    let [
        Wiring::UploadGate {
            upload: 9,
            gate: wired,
        },
    ] = &out.wiring[..]
    else {
        panic!("the server lists the worker's gate");
    };
    // The link cancels the worker's own gate.
    assert!(wired.cancel());
    assert!(gate.is_cancelled());
    let Outbound::Reply(body) = out.value else {
        panic!("UploadProgress is a reply");
    };
    let back = event_from_reply(through_json(&body).0, &mut files.client()).unwrap();
    let Event::UploadProgress { gate: fresh, .. } = &back.value else {
        panic!("UploadProgress comes back");
    };
    let [
        Wiring::UploadGate {
            upload: 9,
            gate: watched,
        },
    ] = &back.wiring[..]
    else {
        panic!("the client lists the strip's gate");
    };
    // The window cancels the gate the link watches.
    assert!(fresh.cancel());
    assert!(watched.is_cancelled());
}

#[test]
fn refused_files_go_back_to_the_paths_they_were_uploaded_from() {
    let demo = demo(None);
    let mut files = Files::new(&demo.root);
    let picked = demo.root.join("picked/report.pdf");
    let upload = Uploads::upload(&mut files.uploads, &picked).unwrap();
    let event = Event::SendRefused {
        chat: demo.app.chats[0].id.clone(),
        quoting: None,
        unsent: Unsent::Files {
            paths: vec![picked.clone()],
            documents: true,
            view_once: false,
            caption: Some("report".into()),
        },
        reason: crate::backend::Refusal::Offline,
    };
    let out = outbound(event, &mut files.server()).unwrap();
    let Outbound::Reply(ReplyBody::SendRefused {
        unsent: wire::Unsent::Files { uploads, .. },
        ..
    }) = &out.value
    else {
        panic!("the files cross as uploads");
    };
    assert_eq!(uploads, &vec![upload]);
    let Outbound::Reply(body) = out.value else {
        unreachable!()
    };
    let back = event_from_reply(body, &mut files.client()).unwrap().value;
    let Event::SendRefused {
        unsent: Unsent::Files { paths, .. },
        ..
    } = back
    else {
        panic!("SendRefused comes back");
    };
    assert_eq!(paths, vec![picked]);
}

#[test]
fn an_event_needing_blobs_the_client_lacks_asks_for_them() {
    let demo = demo(None);
    let mut files = Files::new(&demo.root);
    let chat = demo.app.chats[0].id.clone();
    let event = Event::Media {
        card: None,
        chat: chat.clone(),
        message: "M".into(),
        result: Ok(server_file(&demo, "media/m.jpg")),
    };
    let Outbound::Broadcast(body) = outbound(event, &mut files.server()).unwrap().value else {
        panic!("Media is a broadcast");
    };
    let blob = message_blob(&files.account, &chat, "M", BlobKind::Attachment);
    files.blobs.uncached.insert(blob.clone());
    let error = event_from_broadcast(body.clone(), &mut files.client()).unwrap_err();
    assert_eq!(
        error,
        ConvertError::NotCached {
            name: "Media",
            blobs: vec![blob.clone()]
        }
    );
    // The message's chat and id stay out of the error's text.
    assert!(!error.to_string().contains(&chat));
    assert!(!format!("{error:?}").contains(&chat));
    files.blobs.uncached.clear();
    assert!(event_from_broadcast(body, &mut files.client()).is_ok());
}

#[test]
fn without_files_paths_fail_and_rows_are_only_cleared() {
    let demo = demo(Some("photos"));
    let chat = demo.app.chats[0].id.clone();
    let root = demo.root.to_string_lossy().into_owned();
    let media = Event::Media {
        card: None,
        chat: chat.clone(),
        message: "M".into(),
        result: Ok(server_file(&demo, "media/m.jpg")),
    };
    assert_eq!(
        Outbound::try_from(media).unwrap_err(),
        ConvertError::Unmapped { name: "Media" }
    );
    let messages = Event::Messages {
        chat: chat.clone(),
        messages: demo.app.conversations[&chat].messages.clone(),
        older: false,
        complete: true,
    };
    let Outbound::Broadcast(body) = Outbound::try_from(messages).unwrap() else {
        panic!("Messages is a broadcast");
    };
    assert_no_path(&serde_json::to_value(&body).unwrap(), &root, "Messages");
    let mut back = Event::try_from(body).unwrap();
    assert!(!has_files(&mut back));
    assert_eq!(
        RequestBody::try_from(Command::SendFiles {
            chat,
            paths: vec![demo.root.join("a.jpg")],
            documents: false,
            view_once: false,
            caption: None,
            mentions: Vec::new(),
            quoting: None,
        })
        .unwrap_err(),
        ConvertError::Unmapped { name: "SendFiles" }
    );
}

// Commands.

/// Paths the sample commands name, with the server's copies set up.
struct CommandFiles {
    picked: PathBuf,
    second: PathBuf,
    cached_sticker: PathBuf,
    new_sticker: PathBuf,
    recent_sticker: PathBuf,
    pack: PathBuf,
    group_picture: PathBuf,
    status_picture: PathBuf,
}

fn command_files(demo: &Demo, files: &mut Files) -> CommandFiles {
    let client = Path::new(CLIENT_ROOT);
    // Stickers the server holds and the client has fetched.
    for name in ["stickers/fav.webp", "stickers/recent.webp"] {
        files.blobs.name(&server_file(demo, name)).unwrap();
    }
    let pack = demo.root.join("packs/Fun");
    files
        .uploads
        .packs
        .insert(pack.clone(), vec![pack.join("0.webp"), pack.join("1.webp")]);
    CommandFiles {
        picked: demo.root.join("picked/photo.jpg"),
        second: demo.root.join("picked/notes.pdf"),
        cached_sticker: client.join("stickers/fav.webp"),
        new_sticker: demo.root.join("made/new.webp"),
        recent_sticker: client.join("stickers/recent.webp"),
        pack,
        group_picture: demo.root.join("picked/group.jpg"),
        status_picture: demo.root.join("picked/status.jpg"),
    }
}

/// One command of every Action and Query variant, named from the demo's
/// sample chats and messages.
fn sample_commands(demo: &Demo, paths: &CommandFiles) -> Vec<Command> {
    use crate::group_admin::{MemberChange, Permission};
    let app = &demo.app;
    let chat = app.chats[0].id.clone();
    let other = app.chats[1].id.clone();
    let group = app
        .chats
        .iter()
        .find(|chat| chat.id.ends_with("@g.us"))
        .map_or_else(
            || "120363000000000001@g.us".to_owned(),
            |chat| chat.id.clone(),
        );
    let messages = &app.conversations[&chat].messages;
    let message = messages[0].id.clone();
    let last = messages.last().unwrap().id.clone();
    let quoting = Some(ReplyTarget {
        id: message.clone(),
        chat: Some(other.clone()),
    });
    let status = app
        .statuses
        .first()
        .map_or_else(|| "status-1".to_owned(), |status| status.id.clone());
    let flag = || Arc::new(AtomicBool::new(false));
    vec![
        Command::SendText {
            chat: chat.clone(),
            text: "On my way".into(),
            quoting: quoting.clone(),
            mentions: vec![other.clone()],
            preview: None,
        },
        Command::SendLocation {
            chat: chat.clone(),
            latitude: 52.52,
            longitude: 13.405,
            quoting: None,
        },
        Command::ReplyInteractive {
            chat: chat.clone(),
            message: message.clone(),
            button: 1,
            choice: Some(2),
        },
        Command::Forward {
            from_chat: chat.clone(),
            messages: vec![message.clone(), last.clone()],
            to_chats: vec![other.clone(), group.clone()],
        },
        Command::SendFiles {
            chat: chat.clone(),
            paths: vec![paths.picked.clone(), paths.second.clone()],
            documents: false,
            view_once: true,
            caption: Some("Look".into()),
            mentions: Vec::new(),
            quoting: quoting.clone(),
        },
        Command::SendImage {
            chat: chat.clone(),
            width: 2,
            height: 1,
            rgba: vec![255, 0, 0, 255, 0, 255, 0, 255],
            view_once: false,
            caption: None,
            mentions: Vec::new(),
            quoting: None,
        },
        Command::SendVoice {
            chat: chat.clone(),
            samples: vec![0.0, 0.25, -0.5],
            quoting: None,
        },
        Command::SendSticker {
            chat: chat.clone(),
            path: paths.cached_sticker.clone(),
            quoting: None,
        },
        Command::SendSticker {
            chat: chat.clone(),
            path: paths.new_sticker.clone(),
            quoting: quoting.clone(),
        },
        Command::SendGif {
            chat: chat.clone(),
            gif: Gif {
                id: "gif-1".into(),
                still: Some(demo.root.join("gifs/still.png")),
                animated: Some(demo.root.join("gifs/animated.webp")),
                animated_source: Some(("https://media.giphy.com/a.webp".into(), "webp".into())),
                mp4: "https://media.giphy.com/a.mp4".into(),
                width: 200,
                height: 120,
            },
            quoting: None,
        },
        Command::SendStickerPack {
            chat: chat.clone(),
            dir: paths.pack.clone(),
        },
        Command::CreatePoll {
            chat: group.clone(),
            draft: crate::model::PollDraft {
                question: "Lunch?".into(),
                options: vec!["Yes".into(), "No".into()],
                multiple: false,
            },
        },
        Command::VotePoll {
            chat: group.clone(),
            message: message.clone(),
            choices: vec![0],
        },
        Command::RefreshPoll {
            chat: group.clone(),
            message: message.clone(),
        },
        Command::EditText {
            chat: chat.clone(),
            id: last.clone(),
            text: "Edited".into(),
            mentions: Vec::new(),
        },
        Command::Revoke {
            chat: chat.clone(),
            id: last.clone(),
        },
        Command::DeleteLocal {
            chat: chat.clone(),
            id: last.clone(),
        },
        Command::React {
            chat: chat.clone(),
            message: message.clone(),
            emoji: "👍".into(),
        },
        Command::SetMessagePinned {
            chat: chat.clone(),
            message: message.clone(),
            pinned: true,
        },
        Command::SetStar {
            chat: chat.clone(),
            message: message.clone(),
            starred: true,
        },
        Command::Download {
            manual: true,
            card: Some(1),
            chat: chat.clone(),
            message: message.clone(),
        },
        Command::DownloadMotion {
            chat: chat.clone(),
            message: message.clone(),
        },
        Command::FetchStatusMedia { id: status.clone() },
        Command::FetchAvatar {
            id: chat.clone(),
            full: true,
            force: false,
        },
        Command::FetchOlder {
            chat: chat.clone(),
            explicit: true,
        },
        Command::ReloadHistory {
            chat: chat.clone(),
            message: message.clone(),
        },
        Command::SetHistoryPrefetch {
            on: true,
            focused: Some(chat.clone()),
        },
        Command::EnsureChat {
            chat: other.clone(),
            name: "Grace".into(),
        },
        Command::SaveDraft {
            chat: chat.clone(),
            text: "Draft".into(),
        },
        Command::SetOnline(true),
        Command::Composing {
            chat: chat.clone(),
            composing: true,
        },
        Command::MarkRead {
            chat: chat.clone(),
            receipts: true,
        },
        Command::MarkUnread(chat.clone()),
        Command::MarkPlayed {
            chat: chat.clone(),
            message: message.clone(),
            sender: other.clone(),
            receipts: false,
        },
        Command::MarkStatusViewed {
            id: status.clone(),
            sender: other.clone(),
            receipts: true,
        },
        Command::SetMuted(chat.clone(), Some(0)),
        Command::SetLocked(chat.clone(), true),
        Command::SetPinned(chat.clone(), true),
        Command::SetArchived(chat.clone(), false),
        Command::SetFavorite(chat.clone(), true),
        Command::CreateLabel {
            name: "Work".into(),
            color_hex: "#ff0000".into(),
        },
        Command::UpdateLabel {
            id: "1".into(),
            name: "Home".into(),
            color_hex: "#00ff00".into(),
        },
        Command::DeleteLabel("1".into()),
        Command::SetChatLabels {
            chat: chat.clone(),
            labels: vec!["1".into()],
        },
        Command::SetChatVoiceSpeed {
            chat: chat.clone(),
            speed: Some(1.5),
        },
        Command::SetDisappearingTimer {
            chat: group.clone(),
            seconds: 86_400,
        },
        Command::SetKeepChatsArchived(true),
        Command::DeleteChat(other.clone()),
        Command::ClearChat(other.clone()),
        Command::LeaveGroup {
            chat: group.clone(),
            archive: true,
        },
        Command::FetchBlocklist,
        Command::SetBlocked {
            chat: other.clone(),
            blocked: true,
        },
        Command::SaveContact {
            id: other.clone(),
            full_name: "Grace Hopper".into(),
            first_name: Some("Grace".into()),
            to_phone: true,
        },
        Command::NewContact {
            request: 3,
            phone: "+1 202 555 0137".into(),
            full_name: Some("Sample".into()),
            first_name: None,
            to_phone: false,
        },
        Command::FetchAccountPrivacy,
        Command::SetAccountPrivacy {
            kind: crate::privacy::PrivacyKind::LastSeen,
            choice: crate::privacy::PrivacyChoice::Nobody,
        },
        Command::SetProfile {
            name: Some("Carmine".into()),
            about: None,
        },
        Command::SetProfilePicture(vec![0xff, 0xd8, 0xff]),
        Command::SetGroupName {
            chat: group.clone(),
            name: "Trip".into(),
        },
        Command::SetGroupDescription {
            chat: group.clone(),
            description: "Plans".into(),
        },
        Command::SetGroupPicture {
            chat: group.clone(),
            jpeg: None,
        },
        Command::CreateGroup {
            request: 4,
            subject: "New".into(),
            members: vec![chat.clone(), other.clone()],
            picture: Some(paths.group_picture.clone()),
        },
        Command::CreateGroup {
            request: 5,
            subject: "Plain".into(),
            members: vec![chat.clone()],
            picture: None,
        },
        Command::GroupInviteLink {
            chat: group.clone(),
            reset: true,
        },
        Command::AddGroupMembers {
            chat: group.clone(),
            members: vec![other.clone()],
        },
        Command::SetGroupPermission {
            chat: group.clone(),
            permission: Permission::AddMembers,
            members: true,
        },
        Command::ChangeGroupMember {
            chat: group.clone(),
            member: other.clone(),
            change: MemberChange::Remove,
        },
        Command::RefreshCommunities,
        Command::JoinCommunitySubgroup {
            community: group.clone(),
            subgroup: group.clone(),
        },
        Command::PreviewInvite("AbCdEf123".into()),
        Command::JoinInvite("AbCdEf123".into()),
        Command::SaveSticker {
            path: paths.new_sticker.clone(),
        },
        Command::SaveSticker {
            path: paths.recent_sticker.clone(),
        },
        Command::ForgetSticker {
            path: paths.cached_sticker.clone(),
        },
        Command::RemoveRecentSticker {
            path: paths.recent_sticker.clone(),
        },
        Command::ViewStickerPack {
            chat: chat.clone(),
            message: message.clone(),
        },
        Command::SendStatusText {
            attempt: 1,
            text: "Hello".into(),
            background: 0xff00_80ff,
        },
        Command::SendStatusImage {
            attempt: 2,
            path: paths.status_picture.clone(),
            caption: Some("View".into()),
        },
        Command::StartCall {
            chat: chat.clone(),
            video: true,
            generation: 7,
            cancel: flag(),
        },
        Command::JoinCallLink {
            token: "call-link-token".into(),
            video: false,
            generation: 8,
            cancel: flag(),
        },
        Command::AnswerCall,
        Command::DeclineCall,
        Command::HangupCall,
        Command::SetCallMuted(true),
        Command::SetCallCamera(false),
        Command::PairWithPhone("+49 170 0000000".into()),
        Command::Unlink,
        Command::RemoveAccount,
        Command::Reconnect,
        Command::LoadChat {
            chat: chat.clone(),
            before: Some((1_700_000_000, message.clone())),
        },
        Command::ChatOpened(chat.clone()),
        Command::LoadUntil {
            chat: chat.clone(),
            id: message.clone(),
            before: (1_700_000_000, last.clone()),
        },
        Command::LoadPins(chat.clone()),
        Command::LoadChatMedia {
            chat: chat.clone(),
            around: Some(message.clone()),
        },
        Command::ListChatShared {
            chat: chat.clone(),
            request: 6,
        },
        Command::SearchMessages {
            query: "station".into(),
        },
        Command::SearchChatMessages {
            chat: chat.clone(),
            query: "station".into(),
            from: Some(1),
            until: None,
        },
        Command::LoadStarred,
        Command::LoadCallLog,
        Command::LoadStatuses,
        Command::ForwardLimit {
            from_chat: chat.clone(),
            messages: vec![message.clone()],
        },
        Command::WatchReceipts(Some((chat.clone(), message))),
        Command::WatchReceipts(None),
        Command::RecentStickers,
        Command::ReplayState,
    ]
}

/// The documented substitutions on commands: a GIF's tiles stay on the
/// client, and a sticker the server holds is named by the server's path.
fn expected_command(mut command: Command, files: &Files) -> String {
    if let Command::SendGif { gif, .. } = &mut command {
        gif.still = None;
        gif.animated = None;
        gif.animated_source = None;
    }
    format!("{command:?}").replace(CLIENT_ROOT, &as_debugged(&files.server_root()))
}

#[test]
fn every_action_and_query_from_the_demo_survives_the_wire() {
    let demo = demo(None);
    let mut files = Files::new(&demo.root.join("cache"));
    let paths = command_files(&demo, &mut files);
    let root = demo.root.to_string_lossy().into_owned();
    let originals = sample_commands(&demo, &paths);
    let copies = sample_commands(&demo, &paths);
    let mut covered = BTreeSet::new();
    for (original, copy) in originals.into_iter().zip(copies) {
        let name = command_name(&original);
        let class = command_class(&original);
        covered.insert(name);
        let body = request_body(original, &mut files.client())
            .unwrap_or_else(|error| panic!("{error}"))
            .value;
        #[cfg(any(feature = "remote", feature = "server"))]
        through_codec(wire::Frame::Request(wire::Request {
            id: RequestId(1),
            account: None,
            body: body.clone(),
        }));
        let (body, json) = through_json(&body);
        // Neither side's paths cross.
        assert_no_path(&json, &root, name);
        assert_no_path(&json, CLIENT_ROOT, name);
        assert_eq!(
            matches!(body, RequestBody::Action(_)),
            class == CommandClass::Action,
            "{name}"
        );
        let back = command(body, &mut files.server())
            .unwrap_or_else(|error| panic!("{error}"))
            .value;
        assert_eq!(
            format!("{back:?}"),
            expected_command(copy, &files),
            "{name}"
        );
    }
    for row in COMMANDS {
        if matches!(row.class, CommandClass::Action | CommandClass::Query) {
            assert!(
                covered.contains(row.variant),
                "{} is not round-tripped",
                row.variant
            );
        }
    }
}

#[test]
fn sticker_files_are_named_by_blob_when_the_server_has_them() {
    let demo = demo(None);
    let mut files = Files::new(&demo.root.join("cache"));
    let paths = command_files(&demo, &mut files);
    let chat = demo.app.chats[0].id.clone();
    let body = |path: &PathBuf, files: &mut Files| {
        request_body(
            Command::SendSticker {
                chat: chat.clone(),
                path: path.clone(),
                quoting: None,
            },
            &mut files.client(),
        )
        .unwrap()
        .value
    };
    let RequestBody::Action(Action::SendSticker {
        sticker: StickerFile::Known { .. },
        ..
    }) = body(&paths.cached_sticker, &mut files)
    else {
        panic!("a cached sticker is named by its blob");
    };
    let RequestBody::Action(Action::SendSticker {
        sticker: StickerFile::Uploaded { .. },
        ..
    }) = body(&paths.new_sticker, &mut files)
    else {
        panic!("a new sticker is uploaded");
    };
    // A sticker the server does not hold cannot be forgotten by path.
    assert_eq!(
        request_body(
            Command::ForgetSticker {
                path: paths.new_sticker.clone()
            },
            &mut files.client()
        )
        .unwrap_err(),
        ConvertError::Unmapped {
            name: "ForgetSticker"
        }
    );
    // Nor can the server forget a blob it does not hold.
    let unknown = message_blob(&files.account, &chat, "nope", BlobKind::Sticker);
    assert_eq!(
        command(
            RequestBody::Action(Action::ForgetSticker { sticker: unknown }),
            &mut files.server()
        )
        .unwrap_err(),
        ConvertError::UnknownBlob {
            name: "ForgetSticker"
        }
    );
    assert_eq!(
        command(
            RequestBody::Action(Action::SendStatusImage {
                attempt: 1,
                upload: wire::UploadId(999),
                caption: None,
            }),
            &mut files.server()
        )
        .unwrap_err(),
        ConvertError::UnknownUpload {
            name: "SendStatusImage"
        }
    );
}

#[test]
fn cancel_flags_are_wired_to_the_request() {
    let demo = demo(None);
    let mut files = Files::new(&demo.root);
    let flag = Arc::new(AtomicBool::new(false));
    let converted = request_body(
        Command::StartCall {
            chat: demo.app.chats[0].id.clone(),
            video: false,
            generation: 3,
            cancel: flag.clone(),
        },
        &mut files.client(),
    )
    .unwrap();
    // The client watches the window's own flag.
    let [
        Wiring::CancelFlag {
            request: None,
            flag: watched,
        },
    ] = &converted.wiring[..]
    else {
        panic!("the client lists the window's flag");
    };
    assert!(Arc::ptr_eq(watched, &flag));
    let request = wire::Request {
        id: RequestId(41),
        account: Some(files.account.clone()),
        body: converted.value,
    };
    let converted = command_for(request, &mut files.server()).unwrap();
    let Command::StartCall { cancel, .. } = &converted.value else {
        panic!("StartCall comes back");
    };
    let [
        Wiring::CancelFlag {
            request: Some(RequestId(41)),
            flag: wired,
        },
    ] = &converted.wiring[..]
    else {
        panic!("the server lists the worker's flag under the request");
    };
    // A `Cancel { id: 41 }` sets the flag the worker holds.
    wired.store(true, Ordering::SeqCst);
    assert!(cancel.load(Ordering::SeqCst));
}

#[test]
fn server_wide_bodies_have_no_command_or_event() {
    for action in [Action::ListAccounts, Action::AddAccount] {
        let error = Command::try_from(RequestBody::Action(action)).unwrap_err();
        assert!(matches!(error, ConvertError::ServerWide { .. }), "{error}");
    }
    for blob in [
        wire::BlobRequest::Fetch {
            blob: BlobRef {
                account: RemoteAccountId("1".into()),
                chat: None,
                id: "fixture".into(),
                kind: wire::BlobKind::Sticker,
            },
        },
        wire::BlobRequest::Upload {
            name: "fixture.txt".into(),
            size: 1,
        },
    ] {
        let error = Command::try_from(RequestBody::Blob(blob)).unwrap_err();
        assert!(matches!(error, ConvertError::ServerWide { .. }), "{error}");
    }
    for reply in [
        ReplyBody::Accounts {
            accounts: Vec::new(),
        },
        ReplyBody::AccountAdded {
            account: RemoteAccountId("2".into()),
        },
        ReplyBody::Cancelled,
        ReplyBody::Failed(wire::RequestFailure::UnknownAccount),
        ReplyBody::UploadReady {
            upload: UploadId(1),
        },
        ReplyBody::Uploaded {
            upload: UploadId(1),
        },
    ] {
        let error = Event::try_from(reply).unwrap_err();
        assert!(matches!(error, ConvertError::ServerWide { .. }), "{error}");
    }
}

// Secrets.

#[test]
fn secrets_cross_without_being_printed() {
    use crate::group_admin::InviteLink;
    let code = "SecretInvite42";
    let link = "https://chat.whatsapp.com/SecretInvite42";
    let token = "secret-call-token";
    let phone = "+49 170 5550000";
    let (qr, pair) = ("secret-qr-payload", "SECRETPC");
    let printed = |text: &str| {
        [code, token, phone, qr, pair]
            .iter()
            .any(|s| text.contains(s))
    };

    for command in [
        Command::PreviewInvite(code.into()),
        Command::JoinInvite(code.into()),
        Command::PairWithPhone(phone.into()),
        Command::JoinCallLink {
            token: token.into(),
            video: true,
            generation: 1,
            cancel: Arc::new(AtomicBool::new(false)),
        },
    ] {
        let name = command_name(&command);
        let body = RequestBody::try_from(command).unwrap();
        assert!(!printed(&format!("{body:?}")), "{name}");
        let back = Command::try_from(through_json(&body).0).unwrap();
        let secret = match &back {
            Command::PreviewInvite(code) | Command::JoinInvite(code) => code.clone(),
            Command::PairWithPhone(phone) => phone.clone(),
            Command::JoinCallLink { token, .. } => token.clone(),
            _ => panic!("{name} came back as {}", command_name(&back)),
        };
        assert!(printed(&secret), "{name} lost its secret");
    }

    let events = vec![
        Event::Link(LinkStatus::Unlinked {
            qr: Some(qr.into()),
            pair_code: Some(pair.into()),
            pairing_phone: Some(phone.into()),
        }),
        Event::InvitePreview {
            code: code.into(),
            result: Err("expired".into()),
        },
        Event::InviteJoined {
            code: code.into(),
            result: Err("full".into()),
        },
        Event::GroupInviteLink {
            chat: "1@g.us".into(),
            reset: false,
            result: Ok(InviteLink::new(link.into()).unwrap()),
        },
    ];
    for event in events {
        let name = event_name(&event);
        let out = Outbound::try_from(event).unwrap();
        assert!(!printed(&format!("{out:?}")), "{name}");
        let back = match out {
            Outbound::Broadcast(body) => Event::try_from(through_json(&body).0).unwrap(),
            Outbound::Reply(body) => Event::try_from(through_json(&body).0).unwrap(),
        };
        match back {
            Event::Link(LinkStatus::Unlinked {
                qr: Some(back_qr),
                pair_code: Some(back_pair),
                pairing_phone: Some(back_phone),
            }) => assert_eq!((&*back_qr, &*back_pair, &*back_phone), (qr, pair, phone)),
            Event::InvitePreview { code: back, .. } | Event::InviteJoined { code: back, .. } => {
                assert_eq!(back, code);
            }
            Event::GroupInviteLink {
                result: Ok(back), ..
            } => assert_eq!(back.as_str(), link),
            other => panic!("{name} came back as {}", event_name(&other)),
        }
    }
}

#[test]
fn an_invite_link_that_is_not_whatsapp_s_reads_as_a_failure() {
    let reply = ReplyBody::GroupInviteLink {
        chat: "1@g.us".into(),
        reset: false,
        result: Ok(wire::Secret::new("https://example.com/phish")),
    };
    let Event::GroupInviteLink { result, .. } = Event::try_from(reply).unwrap() else {
        panic!("GroupInviteLink comes back");
    };
    assert_eq!(result, Err(crate::group_admin::Failure::Failed));
}

// Wrong classes.

/// Commands classified Local or Internal that can be built without a
/// window, a runtime or an update in hand: most of them.
fn local_and_internal_commands(demo: &Demo) -> Vec<Command> {
    let chat = demo.app.chats[0].id.clone();
    let path = demo.root.join("file");
    vec![
        Command::PickFiles {
            chat: chat.clone(),
            documents: false,
        },
        Command::PickStatusImage { token: 1 },
        Command::PickProfilePicture,
        Command::PickGroupPicture(chat.clone()),
        Command::PickNewGroupPicture,
        Command::PickNotificationSound { mention: true },
        Command::PickChatSound(chat.clone()),
        Command::PickDownloadFolder,
        Command::PickWallpaperImage,
        Command::RemoveWallpaperImage,
        Command::SaveAttachmentAs {
            source: path.clone(),
            name: "a".into(),
        },
        Command::SaveAttachments {
            files: vec![(path.clone(), "a".into())],
        },
        Command::AttachmentMissing {
            chat: chat.clone(),
            message: "M".into(),
            card: None,
            path: path.clone(),
        },
        Command::ShowFileInFolder {
            chat: chat.clone(),
            message: "M".into(),
            path: path.clone(),
        },
        Command::OpenLog(path.clone()),
        Command::PrepareClipboardImage(path.clone()),
        Command::PickStickerPicture,
        Command::LoadStorageStats { token: 1 },
        Command::ClearMediaCache { token: 1 },
        Command::ImportStickerUrl {
            url: "https://example.com".into(),
        },
        Command::PickStickerArchive,
        Command::CreateStickerPack { name: "P".into() },
        Command::SetStickerPack {
            pack: path.clone(),
            sticker: path.clone(),
            member: true,
        },
        Command::DeleteStickerPack { dir: path.clone() },
        Command::AddStickerPack {
            dir: path.clone(),
            name: "P".into(),
        },
        Command::SetChatExportAllowed(true),
        Command::ExportChat {
            request: 1,
            chat: chat.clone(),
            include_media: true,
        },
        Command::CancelChatExport,
        Command::FetchLinkPreview {
            url: "https://example.com".into(),
        },
        Command::SearchGifs {
            query: "cat".into(),
            key: "key".into(),
            offset: 0,
            request: 1,
        },
        Command::FetchGifAnimation {
            id: "g".into(),
            url: "https://example.com".into(),
            extension: "webp".into(),
        },
        Command::SetCallSpeakerMuted(true),
        Command::SetCallMicrophone(None),
        Command::SetCallSpeaker(None),
        Command::SetCallCameraDevice(None),
        Command::RefreshCallDevices,
        Command::SetPreferredDevices(Default::default()),
        Command::SetChatSound {
            chat: chat.clone(),
            sound: None,
        },
        Command::SetDownloadFolder(None),
        Command::SetProxy(String::new()),
        Command::SetLocale(Default::default()),
        Command::Resumed,
        Command::StartOverArchive,
        Command::Shutdown,
        Command::CheckForUpdates,
        Command::InspectUpdate,
        // Internal.
        Command::BlocklistFetched {
            generation: 1,
            result: Err(()),
        },
        Command::BlockedSet {
            generation: 1,
            chat: chat.clone(),
            blocked: true,
            result: Ok(()),
        },
        Command::PollHistoryFailed {
            chat: chat.clone(),
            message: "M".into(),
            requested: Instant::now(),
        },
        Command::PollVoted {
            chat: chat.clone(),
            message: "M".into(),
            choices: Vec::new(),
            at: 1,
            result: Err("no".into()),
        },
        Command::ChatExportTarget {
            request: 1,
            include_media: false,
            target: None,
        },
        Command::ReadSyncFinished {
            chat: chat.clone(),
            through: 1,
            success: true,
        },
        Command::UnreadSyncFinished {
            chat: chat.clone(),
            marked_at: 1,
            success: true,
        },
        Command::Starred {
            chat: chat.clone(),
            message: "M".into(),
            starred: true,
            generation: 1,
            session: 1,
            result: Ok(()),
        },
        Command::OlderSent {
            chat: chat.clone(),
            serial: 1,
            request: "r".into(),
        },
        Command::OlderFailed {
            chat: chat.clone(),
            serial: 1,
            error: "e".into(),
        },
        Command::GroupInfoFailed {
            chat: chat.clone(),
            request_generation: 1,
            permanent: true,
        },
        Command::EditSent {
            chat: chat.clone(),
            id: "M".into(),
            edit: "E".into(),
            session: 1,
        },
        Command::RevokeAccepted {
            chat: chat.clone(),
            id: "M".into(),
            files: vec![path.clone()],
        },
        Command::RevokeFailed {
            chat: chat.clone(),
            id: "M".into(),
            restore: None,
            error: "e".into(),
        },
        Command::StatusDownloaded {
            session: 1,
            id: "S".into(),
            result: Ok(path.clone()),
        },
        Command::StatusFailed {
            session: 1,
            attempt: 1,
            error: "e".into(),
        },
        Command::FavoritePushed {
            hash: "h".into(),
            updated_at: 1,
            result: Err("e".into()),
        },
        Command::FavoritesPushed,
        Command::FavoritesRecovered { complete: true },
        Command::WatchReceiptsOf(vec![(chat.clone(), "M".into())]),
        #[cfg(feature = "engine")]
        Command::CallDesk(Default::default()),
        Command::OnCall {
            generation: 1,
            request: crate::calls::CallRequest::Answer,
        },
        Command::FirstNamesRecovered { complete: true },
        Command::BotNames {
            generation: 1,
            names: Vec::new(),
            failed: false,
        },
        Command::StarsRecovered { complete: true },
        Command::FavoriteFetched {
            hash: "h".into(),
            result: Ok(path.clone()),
        },
        Command::TimerSet {
            chat: chat.clone(),
            session: 1,
            seconds: 1,
            result: Err("e".into()),
        },
        Command::ProfileSaved {
            name: None,
            about: None,
            picture: false,
        },
        Command::StickerPackImported {
            result: Err("e".into()),
        },
        Command::StickerPicturePicked {
            result: Err("e".into()),
        },
        Command::StickerMade {
            result: Ok(path.clone()),
            chat: None,
            quoting: None,
        },
        Command::ContactSaved {
            generation: 1,
            id: chat.clone(),
            name: "n".into(),
            first_name: None,
            error: None,
        },
        Command::Archived {
            chat: chat.clone(),
            archived: true,
            at: 1,
            request: 1,
            result: Ok(()),
        },
        Command::ChatDeleted {
            chat: chat.clone(),
            deleted: true,
            through: 1,
        },
        Command::ChatCleared {
            chat: chat.clone(),
            cleared: true,
            through: 1,
        },
        Command::FavoritesSent {
            through: 1,
            at: 1,
            success: true,
        },
        Command::Relink,
        Command::Sent {
            chat: chat.clone(),
            id: "M".into(),
            error: None,
        },
        Command::Downloaded {
            card: None,
            chat: chat.clone(),
            id: "M".into(),
            result: Ok(path.clone()),
        },
        Command::MotionDownloaded {
            chat: chat.clone(),
            id: "M".into(),
            result: Ok(path.clone()),
        },
        Command::StickerFetched {
            hash: "h".into(),
            result: Ok(path.clone()),
        },
        Command::AvatarFetched {
            id: chat.clone(),
            full: false,
            path: Some(path.clone()),
        },
        Command::AvatarFailed {
            id: chat.clone(),
            full: false,
            force: false,
            attempt: 1,
        },
        Command::MeInfo { about: None },
        Command::GifAnimated {
            id: "g".into(),
            path: None,
        },
        Command::Picked {
            chat: chat.clone(),
            paths: vec![path.clone()],
            documents: false,
        },
        Command::LearnNumbers(Vec::new()),
        Command::ChannelMutes(Vec::new()),
        Command::ChannelNames {
            generation: 1,
            names: Vec::new(),
        },
        Command::ChannelPictures(None),
        Command::InviteJoined {
            code: "c".into(),
            result: Err("e".into()),
        },
        Command::PairCode {
            result: Err("e".into()),
        },
        Command::ReceiptsPrivacy { disabled: true },
        Command::AccountPrivacy {
            values: Vec::new(),
            failed: true,
        },
        Command::AccountPrivacySaved {
            kind: crate::privacy::PrivacyKind::Online,
        },
        Command::AccountPrivacyFailed {
            kind: crate::privacy::PrivacyKind::Online,
        },
        Command::CommunitiesRefreshFailed {
            session: 1,
            generation: 1,
            error: "e".into(),
        },
        Command::JoinSubgroupResult {
            session: 1,
            community: chat.clone(),
            subgroup: chat.clone(),
            result: Ok(()),
        },
        Command::ChatExportProgress {
            request: 1,
            counts: Default::default(),
        },
        Command::ChatExportFinished {
            request: 1,
            result: Ok(None),
        },
        Command::EditSettled {
            chat: chat.clone(),
            id: "M".into(),
            generation: 1,
            accepted: Err("e".into()),
        },
        Command::MessageDeletedForMe {
            generation: 1,
            chat: chat.clone(),
            id: "M".into(),
            outcome: crate::backend::MessageRemovalOutcome::Accepted,
        },
        Command::StatusPosted {
            session: 1,
            attempt: 1,
            id: "S".into(),
            content: Content::text("status"),
            background: None,
        },
        Command::GroupEdited {
            chat: chat.clone(),
            edit: crate::backend::GroupEdit::Timer(1),
            session: 1,
            result: Ok(()),
        },
        Command::GroupManaged {
            chat: chat.clone(),
            answer: crate::backend::GroupAnswer::Added(Err(crate::group_admin::Failure::Failed)),
        },
        Command::StickerPackViewed {
            result: Err("e".into()),
        },
        Command::ContactChecked {
            generation: 1,
            request: 1,
            phone: "1".into(),
            full_name: None,
            first_name: None,
            to_phone: false,
            registered: Err("e".into()),
        },
        Command::MessagePinned {
            chat: chat.clone(),
            message: "M".into(),
            pinned: true,
            at: 1,
            generation: 1,
            session: 1,
            expires_at: 2,
            result: Ok(()),
        },
        Command::StorageMeasured {
            stats: None,
            token: 1,
            cleared: false,
        },
        Command::GroupRecipients {
            chat: chat.clone(),
            id: "M".into(),
            recipients: Vec::new(),
            lids: Vec::new(),
            stored: tokio::sync::mpsc::unbounded_channel().0,
        },
        Command::CommunitiesLoaded {
            session: 1,
            generation: 1,
            communities: Vec::new(),
        },
        Command::GifResults {
            query: "cat".into(),
            offset: 0,
            request: 1,
            results: Err(crate::model::GifError {
                message: "e".into(),
                bad_key: false,
            }),
        },
        Command::PollCreated {
            chat: chat.clone(),
            draft: Default::default(),
            result: Err("e".into()),
        },
        Command::GroupCreated {
            request: 1,
            result: Err(crate::new_group::CreateFailure::NameTooLong),
            picture: None,
        },
        Command::GroupCommunityMeta {
            chat: chat.clone(),
            request_generation: 1,
            parent_group_jid: None,
            is_parent_group: false,
            is_default_sub_group: false,
        },
    ]
}

/// Events classified Local that can be built without a window or an
/// update in hand: most of them.
fn local_events(demo: &Demo) -> Vec<Event> {
    let chat = demo.app.chats[0].id.clone();
    let path = demo.root.join("file");
    vec![
        Event::LinkPreview {
            url: "https://example.com".into(),
            preview: None,
        },
        Event::Picked {
            chat: chat.clone(),
            paths: vec![path.clone()],
            documents: false,
        },
        Event::StickerPicture {
            path: path.clone(),
            width: 1,
            height: 1,
            transparent: true,
        },
        Event::ChatSoundPicked {
            chat: chat.clone(),
            path: path.clone(),
        },
        Event::DownloadFolderPicked(path.clone()),
        Event::WallpaperImagePicked(Ok(path.clone())),
        Event::NotificationSoundPicked {
            mention: false,
            path: path.clone(),
        },
        Event::NewGroupPicture(Err("e".into())),
        Event::StatusImagePicked {
            token: 1,
            path: Some(path.clone()),
        },
        Event::ClipboardImage(Err("e".into())),
        Event::Gifs {
            query: "cat".into(),
            offset: 0,
            request: 1,
            results: Err(crate::model::GifError {
                message: "e".into(),
                bad_key: true,
            }),
        },
        Event::GifAnimated {
            id: "g".into(),
            path: None,
        },
        Event::ChatExportProgress {
            request: 1,
            counts: Default::default(),
        },
        Event::ChatExportFinished {
            request: 1,
            result: Ok(None),
        },
        Event::StorageStats {
            stats: None,
            token: 1,
            cleared: false,
        },
        Event::CallVideo {
            local: None,
            remote: None,
            from: None,
        },
        Event::UpdateAvailable {
            version: "1".into(),
            url: "https://example.com".into(),
        },
        Event::UpdateSupport(Err("e".into())),
        Event::UpdateProgress {
            received: 1,
            total: 2,
        },
        Event::UpdateDownloaded(Err("e".into())),
        Event::UpdateInstalling(Ok(())),
    ]
}

#[test]
fn local_and_internal_variants_are_refused_by_name() {
    let demo = demo(None);
    let mut files = Files::new(&demo.root);
    let mut refused = BTreeSet::new();
    for command in local_and_internal_commands(&demo) {
        let name = command_name(&command);
        let class = command_class(&command);
        assert!(
            matches!(class, CommandClass::Local | CommandClass::Internal),
            "{name}"
        );
        let error = request_body(command, &mut files.client()).unwrap_err();
        assert_eq!(
            error,
            ConvertError::WrongClass {
                name,
                class: Class::Command(class)
            }
        );
        refused.insert(name);
    }
    let classified: BTreeSet<_> = COMMANDS
        .iter()
        .filter(|row| matches!(row.class, CommandClass::Local | CommandClass::Internal))
        .map(|row| row.variant)
        .collect();
    // Nearly all of the table; the rest carry a window's, a picture's or an
    // update's types, a decoded vote or an outbound row with its send turn.
    assert!(
        refused.len() * 10 >= classified.len() * 9,
        "{} of {}",
        refused.len(),
        classified.len()
    );

    let mut refused = BTreeSet::new();
    for event in local_events(&demo) {
        let name = event_name(&event);
        assert_eq!(event_class(&event), EventClass::Local, "{name}");
        let error = outbound(event, &mut files.server()).unwrap_err();
        assert_eq!(
            error,
            ConvertError::WrongClass {
                name,
                class: Class::Event(EventClass::Local)
            }
        );
        // The error names the variant only.
        assert!(
            !error
                .to_string()
                .contains(&demo.root.to_string_lossy().into_owned())
        );
        refused.insert(name);
    }
    let classified = EVENTS
        .iter()
        .filter(|row| row.class == EventClass::Local)
        .count();
    assert!(
        refused.len() * 10 >= classified * 8,
        "{} of {classified}",
        refused.len()
    );
}

#[test]
fn variant_names_match_the_classification_table() {
    let demo = demo(None);
    let paths = command_files(&demo, &mut Files::new(&demo.root));
    for command in sample_commands(&demo, &paths)
        .into_iter()
        .chain(local_and_internal_commands(&demo))
    {
        let name = command_name(&command);
        let row = COMMANDS.iter().find(|row| row.variant == name).unwrap();
        assert_eq!(row.class, command_class(&command), "{name}");
    }
    for event in other_events(&demo).into_iter().chain(local_events(&demo)) {
        let name = event_name(&event);
        let row = EVENTS.iter().find(|row| row.variant == name).unwrap();
        assert_eq!(row.class, event_class(&event), "{name}");
    }
}

#[test]
fn content_files_name_each_downloaded_file_once() {
    let demo = demo(Some("carousel"));
    let mut card = demo
        .app
        .conversations
        .values()
        .flat_map(|conversation| &conversation.messages)
        .find(|message| {
            matches!(&message.content, Content::Interactive { card: Some(card), .. } if !card.carousel.is_empty())
        })
        .cloned()
        .expect("the carousel scene has an interactive message");
    let kinds: Vec<_> = content_files(&mut card.content)
        .into_iter()
        .map(|(kind, _)| kind)
        .collect();
    let unique: BTreeSet<_> = kinds.iter().map(|kind| format!("{kind:?}")).collect();
    assert_eq!(unique.len(), kinds.len());
    assert!(kinds.contains(&Some(BlobKind::CardImage { card: 0 })));
}
