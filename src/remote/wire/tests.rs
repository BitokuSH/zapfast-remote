use serde::Serialize;
use serde::de::DeserializeOwned;

use super::*;
use crate::remote::classify::{COMMANDS, CommandClass, EVENTS, EventClass};

/// Encodes, decodes and encodes again; the two encodings must agree.
/// Every kind of frame the tests here build, for the fuzz tests to collect.
#[cfg(any(feature = "remote", feature = "server"))]
pub(crate) fn every_frame() {
    handshake_frames_round_trip();
    refusals_round_trip();
    server_wide_requests_round_trip();
    blob_requests_round_trip();
    replica_frames_round_trip();
    messaging_round_trips();
    queries_round_trip();
    read_state_and_presence_round_trip();
    group_admin_round_trips();
    call_signaling_round_trips();
    statuses_and_polls_round_trip();
    link_round_trips();
}

fn round_trip<T: Serialize + DeserializeOwned + 'static>(value: &T) {
    // Every frame built here crosses the MessagePack codec as well.
    #[cfg(any(feature = "remote", feature = "server"))]
    if let Some(frame) = (value as &dyn std::any::Any).downcast_ref::<Frame>() {
        crate::remote::codec::tests::exercise(frame);
    }
    let encoded = serde_json::to_value(value).expect("encodes");
    let decoded: T = serde_json::from_value(encoded.clone()).expect("decodes");
    assert_eq!(
        serde_json::to_value(&decoded).expect("encodes again"),
        encoded
    );
}

fn account() -> RemoteAccountId {
    RemoteAccountId("1".into())
}

fn chat() -> ChatId {
    "123@s.whatsapp.net".into()
}

fn group() -> ChatId {
    "456@g.us".into()
}

pub(crate) fn message() -> crate::model::Message {
    crate::model::Message {
        id: "ABC".into(),
        chat: chat(),
        sender: chat(),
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
        thumbnail: Some(vec![1, 2, 3]),
    }
}

fn blob(kind: BlobKind) -> BlobRef {
    BlobRef {
        account: account(),
        chat: Some(chat()),
        id: "ABC".into(),
        kind,
    }
}

fn request(id: u64, account: Option<RemoteAccountId>, body: RequestBody) -> Frame {
    Frame::Request(Request {
        id: RequestId(id),
        account,
        body,
    })
}

fn action(id: u64, body: Action) -> Frame {
    request(id, Some(account()), RequestBody::Action(body))
}

fn notice(body: Broadcast) -> Frame {
    Frame::Notice(Notice {
        account: account(),
        after_change: Some(ChangeSeq(42)),
        body,
    })
}

fn reply(id: u64, body: ReplyBody) -> Frame {
    Frame::Reply(Reply {
        id: RequestId(id),
        body,
    })
}

fn call_state() -> CallState {
    CallState {
        call: CallName::Server(7),
        chat: group(),
        direction: crate::model::CallDirection::Incoming,
        video: true,
        phase: crate::calls::CallPhase::Active,
        active_for_ms: Some(12_000),
        muted: false,
        camera_on: true,
        remote_video: true,
        video_requested: false,
        outcome: None,
        peer_audio: Some(crate::calls::PeerAudio::Silent(
            crate::calls::SilenceReason::NoDecoder,
        )),
        group: Some(crate::calls::GroupCall {
            caller: Some(chat()),
            participants: vec![crate::calls::Participant {
                id: chat(),
                joined: true,
                video: true,
            }],
            link: false,
        }),
    }
}

#[test]
fn every_classified_variant_has_a_wire_variant_of_the_same_name() {
    for row in COMMANDS {
        let names = match row.class {
            CommandClass::Action => Action::NAMES,
            CommandClass::Query => QueryBody::NAMES,
            CommandClass::Local | CommandClass::Internal => continue,
        };
        assert!(
            names.contains(&row.variant),
            "Command::{} ({:?}) has no wire variant",
            row.variant,
            row.class
        );
    }
    for row in EVENTS {
        let names = match row.class {
            EventClass::Broadcast => Broadcast::NAMES,
            EventClass::Reply => ReplyBody::NAMES,
            EventClass::Local => continue,
        };
        assert!(
            names.contains(&row.variant),
            "Event::{} ({:?}) has no wire variant",
            row.variant,
            row.class
        );
    }
}

#[test]
fn every_wire_variant_mirrors_a_classified_variant_or_is_the_wire_s_own() {
    fn check<C: PartialEq + Copy + std::fmt::Debug>(
        names: &[&str],
        rows: &[crate::remote::classify::Row<C>],
        class: C,
        own: &[&str],
    ) {
        for name in names {
            let mirrored = rows
                .iter()
                .any(|row| row.variant == *name && row.class == class);
            assert!(
                mirrored || own.contains(name),
                "wire variant {name} mirrors no {class:?}"
            );
        }
    }
    check(
        Action::NAMES,
        COMMANDS,
        CommandClass::Action,
        &["ListAccounts", "AddAccount"],
    );
    check(QueryBody::NAMES, COMMANDS, CommandClass::Query, &[]);
    check(Broadcast::NAMES, EVENTS, EventClass::Broadcast, &[]);
    check(
        ReplyBody::NAMES,
        EVENTS,
        EventClass::Reply,
        &[
            "Accounts",
            "AccountAdded",
            "Cancelled",
            "Failed",
            "Rejoined",
            "UploadReady",
            "Uploaded",
            "Changes",
            "SnapshotReady",
        ],
    );
}

#[test]
fn handshake_frames_round_trip() {
    let frames = [
        Frame::Hello(Hello {
            protocol: crate::remote::PROTOCOL_VERSION,
            app_version: "1.0.0".into(),
            device: DeviceAuth::Pairing {
                code: Secret::new("pairing-code"),
            },
            locale: crate::i18n::Locale::PortugueseBrazil,
            device_name: Some("Desk".into()),
        }),
        Frame::Hello(Hello {
            protocol: 1,
            app_version: "1.0.0".into(),
            device: DeviceAuth::Device {
                device_id: DeviceId("d1".into()),
                key: Secret::new("device-key"),
            },
            locale: crate::i18n::Locale::default(),
            device_name: None,
        }),
        Frame::Welcome(Welcome {
            protocol: 1,
            server_version: "1.0.0".into(),
            device_id: DeviceId("d1".into()),
            device_key: Some(Secret::new("device-key")),
            accounts: vec![AccountSummary {
                account: account(),
                name: Some("Me".into()),
                linked: true,
            }],
            voice_uploads: true,
        }),
        Frame::Ping(Ping { seq: 1 }),
        Frame::Pong(Pong { seq: 1 }),
        Frame::Cancel(Cancel { id: RequestId(9) }),
        Frame::Error(FrameError::Malformed),
        Frame::Unrequested(Unrequested {
            account: account(),
            body: ReplyBody::Error("The archive could not be written.".into()),
        }),
    ];
    for frame in &frames {
        round_trip(frame);
    }
}

#[test]
fn refusals_round_trip() {
    for refusal in [
        Refusal::VersionMismatch {
            server: 2,
            client: 1,
            update: Side::Client,
        },
        Refusal::UnknownDevice,
        Refusal::Revoked,
        Refusal::BadPairingCode,
        Refusal::RateLimited {
            retry_after_secs: 60,
        },
        Refusal::Unavailable,
    ] {
        round_trip(&Frame::Refused(refusal));
    }
}

#[test]
fn server_wide_requests_round_trip() {
    assert!(Action::ListAccounts.is_server_wide());
    assert!(Action::AddAccount.is_server_wide());
    assert!(!Action::RemoveAccount.is_server_wide());
    for frame in [
        request(1, None, RequestBody::Action(Action::ListAccounts)),
        request(2, None, RequestBody::Action(Action::AddAccount)),
        action(3, Action::RemoveAccount),
        reply(
            1,
            ReplyBody::Accounts {
                accounts: vec![AccountSummary {
                    account: account(),
                    name: None,
                    linked: false,
                }],
            },
        ),
        reply(2, ReplyBody::AccountAdded { account: account() }),
        reply(3, ReplyBody::Failed(RequestFailure::WrongScope)),
        reply(4, ReplyBody::Cancelled),
    ] {
        round_trip(&frame);
    }
}

#[test]
fn blob_requests_round_trip() {
    let failures = [
        RequestFailure::UnknownBlob,
        RequestFailure::BlobGone,
        RequestFailure::TooLarge,
        RequestFailure::StoreFull,
        RequestFailure::UploadBroken,
        RequestFailure::Busy,
    ];
    let mut frames = vec![
        request(
            1,
            Some(account()),
            RequestBody::Blob(BlobRequest::Fetch {
                blob: blob(BlobKind::Attachment),
            }),
        ),
        request(
            2,
            None,
            RequestBody::Blob(BlobRequest::Upload {
                name: "fixture.pdf".into(),
                size: 300 * 1024,
            }),
        ),
        reply(
            2,
            ReplyBody::UploadReady {
                upload: UploadId(7),
            },
        ),
        reply(
            2,
            ReplyBody::Uploaded {
                upload: UploadId(7),
            },
        ),
    ];
    frames.extend(
        failures
            .into_iter()
            .map(|failure| reply(1, ReplyBody::Failed(failure))),
    );
    for frame in &frames {
        round_trip(frame);
    }
}

#[test]
fn replica_frames_round_trip() {
    let frames = [
        request(
            1,
            Some(account()),
            RequestBody::Replica(ReplicaRequest::Changes {
                after: ChangeSeq(41),
                offset: 0,
            }),
        ),
        request(
            2,
            Some(account()),
            RequestBody::Replica(ReplicaRequest::Changes {
                after: ChangeSeq(41),
                offset: 512 * 1024,
            }),
        ),
        request(
            3,
            Some(account()),
            RequestBody::Replica(ReplicaRequest::Snapshot),
        ),
        request(
            4,
            Some(account()),
            RequestBody::Replica(ReplicaRequest::Release {
                snapshot: SnapshotId(9),
            }),
        ),
        request(
            5,
            Some(account()),
            RequestBody::Blob(BlobRequest::Snapshot {
                snapshot: SnapshotId(9),
                offset: 256 * 1024,
            }),
        ),
        reply(
            1,
            ReplyBody::Changes(ChangeBatch {
                pieces: vec![
                    ChangePiece {
                        seq: ChangeSeq(42),
                        epoch: "epoch-fixture".into(),
                        total: Some(3),
                        offset: 0,
                        bytes: vec![1, 2, 3],
                    },
                    ChangePiece {
                        seq: ChangeSeq(43),
                        epoch: "epoch-fixture".into(),
                        total: None,
                        offset: 0,
                        bytes: Vec::new(),
                    },
                ],
                last: ChangeSeq(43),
                must_snapshot: false,
            }),
        ),
        reply(
            2,
            ReplyBody::Changes(ChangeBatch {
                pieces: Vec::new(),
                last: ChangeSeq(90),
                must_snapshot: true,
            }),
        ),
        reply(
            3,
            ReplyBody::SnapshotReady(SnapshotReady {
                snapshot: SnapshotId(9),
                seq: ChangeSeq(43),
                epoch: "epoch-fixture".into(),
                size: 4 * 1024 * 1024,
                key: Secret::new("0f".repeat(32)),
            }),
        ),
        Frame::Changed(Changed {
            account: account(),
            last: ChangeSeq(44),
        }),
        Frame::CallMedia(CallMedia {
            account: account(),
            call: CallName::Desktop(7),
            stream: 3,
            token: Secret::new("token-fixture"),
            quic: true,
        }),
    ];
    for frame in &frames {
        round_trip(frame);
    }
    assert!(!format!("{frames:?}").contains("token-fixture"));
    // A changeset's bytes are never printed.
    let printed = format!("{:?}", frames[5]);
    assert!(!printed.contains("[1, 2, 3]"), "{printed}");
}

#[test]
fn messaging_round_trips() {
    let quoting = Some(crate::model::ReplyTarget {
        id: "Q".into(),
        chat: Some(group()),
    });
    for frame in [
        action(
            1,
            Action::SendText {
                chat: chat(),
                text: "hi @all".into(),
                quoting: quoting.clone(),
                mentions: vec!["mention-all".into()],
                preview: None,
            },
        ),
        action(
            2,
            Action::SendFiles {
                chat: chat(),
                uploads: vec![UploadId(1), UploadId(2)],
                documents: true,
                view_once: false,
                caption: Some("files".into()),
                mentions: Vec::new(),
                quoting: None,
            },
        ),
        action(
            3,
            Action::SendSticker {
                chat: chat(),
                sticker: StickerFile::Known {
                    blob: BlobRef {
                        account: account(),
                        chat: None,
                        id: "hash".into(),
                        kind: BlobKind::Sticker,
                    },
                },
                quoting,
            },
        ),
        action(
            4,
            Action::SendGif {
                chat: chat(),
                gif: GifChoice {
                    id: "g".into(),
                    mp4: "https://media.giphy.com/g.mp4".into(),
                    width: 200,
                    height: 100,
                },
                quoting: None,
            },
        ),
        action(
            5,
            Action::SendVoice {
                chat: chat(),
                samples: vec![0.0, 0.5, -0.25],
                quoting: None,
                upload: None,
            },
        ),
        action(
            6,
            Action::SetMuted {
                chat: chat(),
                until: Some(0),
            },
        ),
        action(7, Action::DeleteChat(chat())),
        action(
            8,
            Action::SendStickerPack {
                chat: chat(),
                name: "Pack".into(),
                stickers: vec![UploadId(3)],
            },
        ),
        notice(Broadcast::Messages {
            chat: chat(),
            messages: vec![message()],
            older: false,
            complete: true,
        }),
        notice(Broadcast::Incoming {
            chat: chat(),
            message: Box::new(message()),
            notify: true,
        }),
        notice(Broadcast::ChatUpdated(Box::new(crate::model::Chat::new(
            chat(),
            "Sample".into(),
        )))),
        notice(Broadcast::Media {
            card: Some(1),
            chat: chat(),
            message: "ABC".into(),
            result: Ok(blob(BlobKind::CardImage { card: 1 })),
        }),
        notice(Broadcast::Motion {
            chat: chat(),
            message: "ABC".into(),
            result: Err("No longer on WhatsApp's servers".into()),
        }),
        notice(Broadcast::Stickers {
            favorites: vec![blob(BlobKind::Sticker)],
            recent: Vec::new(),
            received: Vec::new(),
            emojis: vec![(blob(BlobKind::Sticker), vec!["😀".into()])],
        }),
        notice(Broadcast::StarredList(vec![crate::archive::Starred {
            message: message(),
            starred_at: 1_700_000_100,
        }])),
        notice(Broadcast::Pins {
            chat: chat(),
            items: vec![crate::archive::Pinned {
                chat: chat(),
                id: "ABC".into(),
                pinned_at: 1,
                expires_at: 2,
                text: "hello".into(),
                from_me: true,
                sent_at: 0,
                pinner: crate::archive::Pinner::here(),
            }],
        }),
        reply(
            9,
            ReplyBody::SendRefused {
                chat: chat(),
                quoting: None,
                unsent: Unsent::Files {
                    uploads: vec![UploadId(1)],
                    documents: false,
                    view_once: true,
                    caption: None,
                },
                reason: crate::backend::Refusal::Offline,
            },
        ),
        reply(
            10,
            ReplyBody::StickerPackPreview(Ok(ViewedPack {
                name: "Pack".into(),
                stickers: vec![blob(BlobKind::PackSticker { index: 0 })],
                publisher: "Someone".into(),
            })),
        ),
        reply(
            11,
            ReplyBody::UploadProgress {
                id: 1,
                chat: chat(),
                name: "photo.jpg".into(),
                percent: 50,
                seconds_left: Some(3),
            },
        ),
    ] {
        round_trip(&frame);
    }
}

#[test]
fn queries_round_trip() {
    for body in [
        QueryBody::LoadChat {
            chat: chat(),
            before: Some((1_700_000_000, "ABC".into())),
        },
        QueryBody::SearchChatMessages {
            chat: chat(),
            query: "x".into(),
            from: Some(1),
            until: None,
        },
        QueryBody::LoadStatuses,
        QueryBody::LoadStarred,
    ] {
        round_trip(&request(1, Some(account()), RequestBody::Query(body)));
    }
    for body in [
        ReplyBody::Stars {
            chat: chat(),
            ids: vec!["ABC".into()],
        },
        ReplyBody::ChatShared {
            request: 3,
            result: Ok(crate::model::ChatMedia::collect(
                chat(),
                vec![message()],
                10,
            )),
        },
        ReplyBody::ChatMedia {
            chat: chat(),
            around: None,
            items: vec![crate::model::MediaItem {
                id: "ABC".into(),
                card: None,
                timestamp: 1,
                video: false,
                path: None,
                thumbnail: Some(vec![9]),
                sender: chat(),
                sender_name: None,
            }],
        },
        ReplyBody::Receipts(crate::model::MessageReceipts {
            chat: group(),
            message: "ABC".into(),
            recipients: vec![crate::model::Recipient {
                id: chat(),
                expected: true,
                delivered_at: Some(1),
                read_at: None,
                played_at: None,
            }],
        }),
    ] {
        round_trip(&reply(1, body));
    }
}

#[test]
fn read_state_and_presence_round_trip() {
    for frame in [
        action(1, Action::SetOnline(true)),
        action(
            2,
            Action::MarkRead {
                chat: chat(),
                receipts: true,
            },
        ),
        action(3, Action::MarkUnread(chat())),
        action(
            4,
            Action::MarkPlayed {
                chat: chat(),
                message: "ABC".into(),
                sender: chat(),
                receipts: false,
            },
        ),
        notice(Broadcast::Typing {
            chat: group(),
            sender: chat(),
            activity: Some(crate::model::ChatActivity::RecordingAudio),
        }),
        notice(Broadcast::Presence {
            id: chat(),
            online: false,
            last_seen: Some(1),
        }),
        notice(Broadcast::Contacts(vec![crate::model::Contact {
            id: chat(),
            full_name: Some("Sample".into()),
            ..Default::default()
        }])),
        notice(Broadcast::Blocklist {
            state: crate::blocking::Blocklist {
                ids: Some([chat()].into_iter().collect()),
                ..Default::default()
            },
            error: Some(crate::blocking::Failure::Offline),
        }),
        notice(Broadcast::AccountPrivacy {
            values: vec![(
                crate::privacy::PrivacyKind::LastSeen,
                crate::privacy::PrivacyChoice::Contacts,
            )],
            failed: false,
        }),
        notice(Broadcast::ArchiveFailed {
            archived: true,
            failure: crate::backend::ArchiveFailure::Write,
        }),
    ] {
        round_trip(&frame);
    }
}

#[test]
fn group_admin_round_trips() {
    use crate::group_admin::{Added, Failure, MemberChange, Permission, Refusal};
    for frame in [
        action(
            1,
            Action::ChangeGroupMember {
                chat: group(),
                member: chat(),
                change: MemberChange::Promote,
            },
        ),
        action(
            2,
            Action::SetGroupPermission {
                chat: group(),
                permission: Permission::ApproveMembers,
                members: false,
            },
        ),
        action(
            3,
            Action::CreateGroup {
                request: 1,
                subject: "Group".into(),
                members: vec![chat()],
                picture: Some(UploadId(4)),
            },
        ),
        action(4, Action::PreviewInvite(Secret::new("invitecode"))),
        reply(
            1,
            ReplyBody::GroupMembersAdded {
                chat: group(),
                result: Ok(Added {
                    chat: group(),
                    added: vec![chat()],
                    refused: vec![(chat(), Refusal::Privacy)],
                }),
            },
        ),
        reply(
            2,
            ReplyBody::GroupInviteLink {
                chat: group(),
                reset: false,
                result: Ok(Secret::new("https://chat.whatsapp.com/abc")),
            },
        ),
        reply(
            3,
            ReplyBody::GroupMemberChanged {
                chat: group(),
                member: chat(),
                change: MemberChange::Remove,
                result: Err(Failure::RateLimited),
            },
        ),
        reply(
            4,
            ReplyBody::GroupCreated {
                request: 1,
                result: Ok(crate::new_group::Created {
                    chat: group(),
                    unadded: Vec::new(),
                }),
            },
        ),
        reply(
            5,
            ReplyBody::GroupCreated {
                request: 2,
                result: Err(crate::new_group::CreateFailure::NameTooLong),
            },
        ),
        reply(
            6,
            ReplyBody::InvitePreview {
                code: Secret::new("invitecode"),
                result: Ok(crate::model::InviteInfo {
                    id: group(),
                    subject: "Group".into(),
                    description: None,
                    members: 3,
                    approval: true,
                }),
            },
        ),
        notice(Broadcast::GroupSaving {
            chat: group(),
            saving: true,
        }),
    ] {
        round_trip(&frame);
    }
}

#[test]
fn call_signaling_round_trips() {
    for frame in [
        action(
            1,
            Action::StartCall {
                chat: chat(),
                video: true,
                generation: 7,
            },
        ),
        action(
            2,
            Action::JoinCallLink {
                token: Secret::new("call-token"),
                video: false,
                generation: 8,
            },
        ),
        action(
            3,
            Action::AnswerCall {
                call: Some(CallName::Server(7)),
            },
        ),
        action(
            4,
            Action::DeclineCall {
                call: Some(CallName::Server(7)),
            },
        ),
        action(
            5,
            Action::HangupCall {
                call: Some(CallName::Desktop(7)),
            },
        ),
        action(
            6,
            Action::SetCallMuted {
                call: Some(CallName::Desktop(7)),
                muted: true,
            },
        ),
        action(
            7,
            Action::SetCallCamera {
                call: None,
                on: true,
            },
        ),
        reply(7, ReplyBody::Failed(RequestFailure::CallNotYours)),
        request(8, None, RequestBody::Rejoin(Rejoin { stream: 3 })),
        reply(8, ReplyBody::Rejoined),
        notice(Broadcast::Call(Box::new(CallState {
            call: CallName::Desktop(7),
            ..call_state()
        }))),
        Frame::Cancel(Cancel { id: RequestId(1) }),
        notice(Broadcast::Call(Box::new(call_state()))),
        notice(Broadcast::PhoneOnlyCall(Box::new(CallState {
            outcome: Some(crate::calls::CallOutcome::Missed),
            ..call_state()
        }))),
        notice(Broadcast::CallLog(vec![message()])),
    ] {
        round_trip(&frame);
    }
}

#[test]
fn statuses_and_polls_round_trip() {
    let status = crate::model::StatusUpdate {
        id: "S".into(),
        sender: chat(),
        sender_name: None,
        timestamp: 1,
        from_me: false,
        content: crate::model::Content::text("status"),
        background: Some(0xff00_00ff),
        viewed: false,
        download_failed: false,
    };
    for frame in [
        action(
            1,
            Action::SendStatusImage {
                attempt: 1,
                upload: UploadId(5),
                caption: Some("caption".into()),
            },
        ),
        action(
            2,
            Action::MarkStatusViewed {
                id: "S".into(),
                sender: chat(),
                receipts: true,
            },
        ),
        notice(Broadcast::Statuses(vec![status])),
        reply(
            2,
            ReplyBody::StatusFailed {
                attempt: 1,
                error: "no".into(),
            },
        ),
        action(
            3,
            Action::CreatePoll {
                chat: group(),
                draft: crate::model::PollDraft::default(),
            },
        ),
        action(
            4,
            Action::VotePoll {
                chat: group(),
                message: "P".into(),
                choices: vec![0, 2],
            },
        ),
        reply(
            4,
            ReplyBody::PollVoted {
                chat: group(),
                message: "P".into(),
                error: None,
            },
        ),
    ] {
        round_trip(&frame);
    }
}

#[test]
fn link_round_trips() {
    for state in [
        LinkState::Starting,
        LinkState::Unlinked {
            qr: Some(Secret::new("qr")),
            pair_code: None,
            pairing_phone: None,
        },
        LinkState::Disconnected {
            reason: "timeout".into(),
        },
        LinkState::Failed {
            reason: "no".into(),
        },
    ] {
        round_trip(&notice(Broadcast::Link(state)));
    }
    round_trip(&action(
        1,
        Action::PairWithPhone {
            phone: Secret::new("573001234567"),
        },
    ));
}

#[test]
fn debug_never_prints_a_secret() {
    let secrets = [
        "pairing-code-0123456789",
        "device-key-0123456789",
        "qr-payload-that-links-an-account",
        "PAIRCODE",
        "573001234567",
        "https://chat.whatsapp.com/InviteCode123",
        "InviteCode123",
        "call-link-token-0123",
        "transport-key-0123456789abcdef",
    ];
    let frames = [
        Frame::Hello(Hello {
            protocol: 1,
            app_version: "1.0.0".into(),
            device: DeviceAuth::Pairing {
                code: Secret::new(secrets[0]),
            },
            locale: crate::i18n::Locale::default(),
            device_name: Some("Desk".into()),
        }),
        Frame::Hello(Hello {
            protocol: 1,
            app_version: "1.0.0".into(),
            device: DeviceAuth::Device {
                device_id: DeviceId("d1".into()),
                key: Secret::new(secrets[1]),
            },
            locale: crate::i18n::Locale::default(),
            device_name: None,
        }),
        Frame::Welcome(Welcome {
            protocol: 1,
            server_version: "1.0.0".into(),
            device_id: DeviceId("d1".into()),
            device_key: Some(Secret::new(secrets[1])),
            accounts: Vec::new(),
            voice_uploads: true,
        }),
        notice(Broadcast::Link(LinkState::Unlinked {
            qr: Some(Secret::new(secrets[2])),
            pair_code: Some(Secret::new(secrets[3])),
            pairing_phone: Some(Secret::new(secrets[4])),
        })),
        action(
            1,
            Action::PairWithPhone {
                phone: Secret::new(secrets[4]),
            },
        ),
        reply(
            2,
            ReplyBody::GroupInviteLink {
                chat: group(),
                reset: true,
                result: Ok(Secret::new(secrets[5])),
            },
        ),
        action(3, Action::PreviewInvite(Secret::new(secrets[6]))),
        action(4, Action::JoinInvite(Secret::new(secrets[6]))),
        reply(
            5,
            ReplyBody::InviteJoined {
                code: Secret::new(secrets[6]),
                result: Ok((group(), false)),
            },
        ),
        action(
            6,
            Action::JoinCallLink {
                token: Secret::new(secrets[7]),
                video: true,
                generation: 1,
            },
        ),
        reply(
            7,
            ReplyBody::SnapshotReady(SnapshotReady {
                snapshot: SnapshotId(1),
                seq: ChangeSeq(1),
                epoch: "epoch-fixture".into(),
                size: 1,
                key: Secret::new(secrets[8]),
            }),
        ),
    ];
    for frame in &frames {
        let printed = format!("{frame:?}");
        assert!(printed.contains("<redacted>"), "{printed}");
        for secret in secrets {
            assert!(
                !printed.contains(secret),
                "Debug printed a secret: {printed}"
            );
        }
        // The secret still travels.
        let encoded = serde_json::to_string(frame).unwrap();
        assert!(secrets.iter().any(|secret| encoded.contains(secret)));
    }
}

/// Step 7.2 lets a voice message be an upload without a new protocol: a
/// server that says nothing of it takes none, and one that does is read by
/// a desktop that knows nothing of it.
#[test]
fn a_server_from_before_voice_uploads_is_told_apart() {
    #[derive(serde::Serialize, serde::Deserialize)]
    struct Before {
        protocol: u32,
        server_version: String,
        device_id: DeviceId,
        device_key: Option<Secret>,
        accounts: Vec<AccountSummary>,
    }
    let before = Before {
        protocol: 6,
        server_version: "1.0.0".into(),
        device_id: DeviceId("d1".into()),
        device_key: None,
        accounts: Vec::new(),
    };
    let read: Welcome = rmp_serde::from_slice(&rmp_serde::to_vec_named(&before).unwrap()).unwrap();
    assert!(!read.voice_uploads);
    let now = Welcome {
        voice_uploads: true,
        ..read
    };
    let read: Before = rmp_serde::from_slice(&rmp_serde::to_vec_named(&now).unwrap()).unwrap();
    assert_eq!(read.protocol, 6);
}
