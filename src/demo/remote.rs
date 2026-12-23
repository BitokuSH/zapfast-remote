//! A server account in the demo (Phase 3 step 3.6): the account on screen
//! moves to a hub running in this process, its workers the sample engine
//! (`remote::server::sample`) serving the demo's own sample account, and
//! the window reaches it over an in-memory link through `Backend::remote`,
//! as it reaches a real server. The chat list, the conversation and what
//! the person does in them go through the wire and the hub; only TLS, the
//! socket and the device check are left out. Everything is a fixture: the
//! sample's text messages, no WhatsApp and nothing paired.
//!
//! Pages: `remote-account` (connected), `remote-reconnecting` (the server
//! out of reach, trying again), `remote-stopped` (the server revoked this
//! computer), `remote-linking` (a new account on the server, waiting to
//! be linked, showing the server's QR code), and `remote-offline` and
//! `remote-offline-search` (Phase 5 step 5.6: the server out of reach from
//! the start, the account read-only and read from this computer's replica,
//! which the demo makes from the sample; its search answered there too).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::app::App;
use crate::backend::{Backend, Command, LinkStatus};
use crate::i18n::Locale;
use crate::remote::client::servers::ServerId;
use crate::remote::client::{
    Credentials, LinkConfig, RemoteAccount, RemoteLink, ServerState, Stop, Timing,
};
use crate::remote::server::sample::{SampleAccount, SampleEngine};
use crate::remote::server::{DataDir, HubConfig, HubHandle};
use crate::remote::tls::Fingerprint;
use crate::remote::wire::{Action, DeviceId, RemoteAccountId, ReplyBody, Secret};
use crate::settings::RemoteAccountRef;

/// The demo server's id in this computer's list, and its name.
const SERVER: &str = "s1";
const SERVER_NAME: &str = "home.example";
/// The demo server's account that holds the sample.
const ACCOUNT: &str = "1";
/// How long a page waits for the server's answer before drawing anyway.
const PATIENCE: Duration = Duration::from_secs(10);

/// Applies the demo flag `part` if it is one of these pages.
pub(super) fn apply(app: &mut App, part: &str) -> bool {
    match part {
        "remote-account" => on_server(app),
        "remote-reconnecting" => {
            on_server(app);
            app.remotes.links.show_state(
                &ServerId(SERVER.into()),
                ServerState::Waiting {
                    attempt: 2,
                    retry_in: Duration::from_secs(4),
                },
            );
        }
        "remote-stopped" => {
            on_server(app);
            app.remotes.links.show_state(
                &ServerId(SERVER.into()),
                ServerState::Stopped(Stop::Revoked),
            );
        }
        "remote-linking" => linking(app),
        "remote-offline" => offline(app),
        "remote-offline-search" => {
            offline(app);
            search_offline(app, OFFLINE_QUERY);
        }
        _ => return false,
    }
    true
}

/// The sample account as the server's worker holds it: what `populate`
/// put in the window, text messages only.
fn sample(app: &App) -> SampleAccount {
    let messages: HashMap<_, _> = app
        .conversations
        .iter()
        .map(|(chat, conversation)| (chat.clone(), conversation.messages.clone()))
        .collect();
    SampleAccount {
        me: app.me.clone().unwrap_or_default(),
        name: app.me_name.clone(),
        contacts: app.contacts.values().cloned().collect(),
        chats: app.chats.clone(),
        messages,
    }
    .text_only()
}

/// Starts the hub with the sample engine on a thread of its own and links
/// to it in memory. The hub stops once the link's connection ends, when the
/// window has let go of every account using it.
fn start_server(app: &App, account: SampleAccount) -> RemoteLink {
    let root = app.dirs.state.join("demo-server");
    let data = DataDir::at(&root);
    // The sample's account exists before the hub starts, as on a server
    // that linked it long ago.
    let _ = data
        .account(&crate::model::AccountId(ACCOUNT.into()))
        .ensure();
    let engine = Arc::new(SampleEngine::with([(ACCOUNT.to_owned(), account)]));
    let (ready, hub) = std::sync::mpsc::channel::<HubHandle>();
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    std::thread::Builder::new()
        .name("zapfast-demo-server".into())
        .spawn(move || {
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads(1)
                .enable_all()
                .build()
                .expect("the demo server's runtime");
            runtime.block_on(async move {
                let Ok((hub, _task)) =
                    crate::remote::server::start(data, engine, HubConfig::default())
                else {
                    log::warn!("the demo server did not start");
                    return;
                };
                let _ = ready.send(hub.clone());
                // Dropping the link's end of `stop` stops the hub.
                let _ = stopped.await;
                hub.shutdown().await;
            });
        })
        .expect("the demo server's thread");
    let hub = hub.recv().expect("the demo server starts");
    let config = LinkConfig {
        address: "in-process".into(),
        fingerprint: Fingerprint([0; 32]),
        credentials: Credentials {
            device_id: DeviceId("demo-desktop".into()),
            key: Secret::new("demo-device-key-fixture"),
        },
        app_version: env!("CARGO_PKG_VERSION").into(),
        locale: Locale::default(),
        timing: Timing::default(),
    };
    crate::remote::client::in_process(hub, DeviceId("demo-desktop".into()), config, Box::new(stop))
}

/// Moves the account on screen to `account` on the demo server, behind
/// `link`, with nothing in the window but what the server sends.
fn attach(app: &mut App, link: &RemoteLink, account: &str) {
    attach_keeping(app, link, account, None);
}

/// As [`attach`]; with `replica`, the account keeps a replica, its key
/// there.
fn attach_keeping(
    app: &mut App,
    link: &RemoteLink,
    account: &str,
    replica: Option<crate::remote::replica::ReplicaKeys>,
) {
    let id = app.account().id.clone();
    app.roster.remote.insert(
        id.0.clone(),
        RemoteAccountRef {
            server: SERVER.into(),
            account: account.into(),
        },
    );
    app.remotes
        .links
        .insert_link(ServerId(SERVER.into()), SERVER_NAME.into(), link.clone());
    let remote = RemoteAccount {
        server_account: RemoteAccountId(account.into()),
        dirs: app.account().dirs.clone(),
        locale: app.locale,
        replica,
    };
    let waker = app.demo_waker();
    app.backend = Backend::remote(link, remote, waker);
    app.link = LinkStatus::Starting;
    app.me = None;
    app.me_name = None;
    app.chats.clear();
    app.conversations.clear();
    app.contacts.clear();
}

/// Applies what the server sends until `done`, or [`PATIENCE`] runs out.
fn settle(app: &mut App, done: impl Fn(&App) -> bool) {
    let deadline = Instant::now() + PATIENCE;
    while !done(app) && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
        app.demo_apply_events();
    }
}

/// The sample account, on the demo server: its chats replayed by the
/// server, and the chat that was open loaded from it.
fn on_server(app: &mut App) {
    if app.roster.remote_of(&app.account().id).is_some() {
        return;
    }
    let open = app.open_chat.clone();
    let link = start_server(app, sample(app));
    attach(app, &link, ACCOUNT);
    settle(app, |app| !app.chats.is_empty() && app.link.is_connected());
    if let Some(chat) = open {
        app.backend.send(Command::LoadChat {
            chat: chat.clone(),
            before: None,
        });
        // The window may make the chat's entry before its page arrives.
        settle(app, |app| {
            app.conversations
                .get(&chat)
                .is_some_and(|conversation| !conversation.messages.is_empty())
        });
    }
}

/// What the offline search page looks for: a word of the sample's.
const OFFLINE_QUERY: &str = "do";

/// The sample account with its server out of reach since this window
/// opened: the account's replica, made here from the sample's text
/// messages, gives the chat list and the open chat, and the account is
/// read-only.
fn offline(app: &mut App) {
    if app.roster.remote_of(&app.account().id).is_some() {
        return;
    }
    let open = app.open_chat.clone();
    let account = sample(app);
    let keys = crate::remote::replica::ReplicaKeys::memory();
    let path = crate::remote::replica::path(&app.account().dirs);
    let seeded = keys
        .key(&path)
        .map_err(anyhow::Error::from)
        .and_then(|key| {
            crate::archive::replica::seed(&path, &key, 1, |archive| {
                archive.set_meta("me_pn", &account.me)?;
                if let Some(name) = &account.name {
                    archive.set_meta("me_name", name)?;
                }
                for contact in &account.contacts {
                    archive.upsert_contact(contact)?;
                }
                for chat in &account.chats {
                    archive.upsert_chat(chat)?;
                }
                for messages in account.messages.values() {
                    for message in messages {
                        archive.insert_message(message, None)?;
                    }
                }
                Ok(())
            })
        });
    if let Err(error) = seeded {
        log::warn!("the demo's replica was not made: {error:#}");
        return;
    }
    let link = crate::remote::client::unreachable(LinkConfig {
        address: "unreachable".into(),
        fingerprint: Fingerprint([0; 32]),
        credentials: Credentials {
            device_id: DeviceId("demo-desktop".into()),
            key: Secret::new("demo-device-key-fixture"),
        },
        app_version: env!("CARGO_PKG_VERSION").into(),
        locale: app.locale,
        timing: Timing::default(),
    });
    attach_keeping(app, &link, ACCOUNT, Some(keys));
    settle(app, |app| !app.chats.is_empty());
    if let Some(chat) = open {
        app.backend.send(Command::LoadChat {
            chat: chat.clone(),
            before: None,
        });
        settle(app, |app| {
            app.conversations
                .get(&chat)
                .is_some_and(|conversation| !conversation.messages.is_empty())
        });
    }
}

/// Searches the offline account for `query`, as typing in the chat list's
/// search does; the replica answers.
fn search_offline(app: &mut App, query: &str) {
    app.search = query.into();
    app.search_hits.clear();
    app.backend.send(Command::SearchMessages {
        query: query.into(),
    });
    settle(app, |app| !app.search_hits.is_empty());
}

/// A new account made on the demo server from this desktop, as "Add
/// account" makes one: it waits to be linked, and the server shows this
/// desktop its QR code.
fn linking(app: &mut App) {
    let link = start_server(app, SampleAccount::default());
    let (answer, answered) = std::sync::mpsc::channel();
    let deadline = Instant::now() + PATIENCE;
    while !link.state().is_connected() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    link.request(None, Action::AddAccount, move |reply| {
        let _ = answer.send(reply);
    });
    let Ok(Ok(ReplyBody::AccountAdded { account })) = answered.recv_timeout(PATIENCE) else {
        log::warn!("the demo server made no account");
        return;
    };
    attach(app, &link, &account.0);
    app.open_chat = None;
    settle(app, |app| matches!(app.link, LinkStatus::Unlinked { .. }));
}

#[cfg(test)]
mod tests {
    use super::super::apply_flags;
    use super::super::tests::{app, render};
    use super::*;

    /// Every remote state, on its own and with the screens a server account
    /// shows, in both themes.
    const PAGES: [&str; 20] = [
        "remote-account",
        "remote-account,light",
        "remote-account,settings",
        "remote-account,chat-menu",
        "remote-account,drafts",
        "remote-reconnecting",
        "remote-reconnecting,light",
        "remote-reconnecting,settings",
        "remote-stopped",
        "remote-stopped,light",
        "remote-stopped,settings",
        "remote-linking",
        "remote-linking,light",
        "remote-linking,settings",
        "remote-offline",
        "remote-offline,light",
        "remote-offline,settings",
        "remote-offline,chat-menu",
        "remote-offline-search",
        "remote-offline-search,light",
    ];

    /// What a screen reader is told is on screen after `app` settles.
    fn labels(app: &mut App) -> Vec<String> {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        app.attach(&ctx);
        let mut labels = Vec::new();
        for _ in 0..3 {
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(1180.0, 780.0),
                    )),
                    ..Default::default()
                },
                |ui| {
                    let ctx = ui.ctx().clone();
                    app.background_frame(&ctx);
                    app.frame_ui(ui);
                },
            );
            output.textures_delta.clear();
            labels = output
                .platform_output
                .accesskit_update
                .expect("accessibility tree")
                .nodes
                .iter()
                .filter_map(|(_, node)| node.label().map(str::to_owned))
                .collect();
        }
        labels
    }

    #[test]
    fn every_remote_page_lays_out() {
        let ctx = egui::Context::default();
        for page in PAGES {
            let mut app = app();
            app.attach(&ctx);
            apply_flags(&mut app, Some(page));
            render(&mut app, &ctx);
            // Narrow, as a window beside another.
            for _ in 0..3 {
                let mut output = ctx.run_ui(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(520.0, 640.0),
                        )),
                        ..Default::default()
                    },
                    |ui| {
                        let ctx = ui.ctx().clone();
                        app.background_frame(&ctx);
                        app.frame_ui(ui);
                    },
                );
                output.textures_delta.clear();
            }
        }
    }

    /// The chat list and the open conversation come from the server: the
    /// window was emptied, and the sample's chats and texts are back.
    #[test]
    fn the_server_account_shows_the_sample_from_the_server() {
        let mut app = app();
        let chats = app.chats.len();
        let open = app.open_chat.clone().expect("the sample opens a chat");
        apply_flags(&mut app, Some("remote-account"));
        assert_eq!(app.chats.len(), chats);
        assert!(app.link.is_connected());
        assert!(!app.server_down());
        let messages = &app.conversations[&open].messages;
        assert!(!messages.is_empty());
        assert!(
            messages
                .iter()
                .all(|message| matches!(message.content, crate::model::Content::Text { .. }))
        );
        let shown = labels(&mut app);
        assert!(
            shown.iter().any(|label| label == "Message"),
            "the composer is there: {shown:?}"
        );
    }

    /// While calls on a server account are the phone's
    /// (`calls::REMOTE_VOICE_CALLS_ENABLED`), its header offers none, and one
    /// asked for some other way is answered with a word instead of a call.
    #[test]
    fn a_server_account_offers_no_call_while_its_calls_are_the_phones() {
        let mut app = app();
        apply_flags(&mut app, Some("remote-account"));
        let offers = |app: &mut App| labels(app).iter().any(|label| label == "Voice call");
        {
            let _on = crate::calls::override_remote_calls(true, true);
            assert!(offers(&mut app));
        }
        let _off = crate::calls::override_remote_calls(false, false);
        assert!(!offers(&mut app));

        let chat = app.open_chat.clone().unwrap();
        let ctx = egui::Context::default();
        for action in [
            crate::model::Action::StartCall(chat.clone()),
            crate::model::Action::OpenUrl(
                "https://call.whatsapp.com/voice/AbCdEf1234567890".into(),
            ),
        ] {
            app.toasts.clear();
            app.actions.push(action);
            render(&mut app, &ctx);
            let said = crate::util::words(app.locale, crate::util::Words::CallsOnPhone);
            assert!(app.toasts.iter().any(|toast| toast.message == said));
        }
        assert!(app.call.is_none() && app.dialog.is_none());

        // A person's call to it says where to answer, and shows no call.
        let mut ringing = crate::calls::CallUpdate::placing(1, chat, false);
        ringing.direction = crate::model::CallDirection::Incoming;
        ringing.phase = crate::calls::CallPhase::Incoming;
        app.handle_phone_only_call(ringing);
        assert!(app.call.is_none());
        assert!(app.toasts.iter().any(|toast| {
            toast
                .message
                .ends_with("is calling you. Answer on your phone.")
        }),);
    }

    /// Calls on a server account happen here, with video or without: both are
    /// offered, the call screen has the camera, and a peer who wants video
    /// is said to.
    #[test]
    fn a_server_account_offers_voice_and_video_calls() {
        let mut app = app();
        apply_flags(&mut app, Some("remote-account"));
        let shown = labels(&mut app);
        for offered in ["Voice call", "Video call"] {
            assert!(shown.iter().any(|label| label == offered), "{offered}");
        }
        let chat = app.open_chat.clone().unwrap();
        let mut up = crate::calls::CallUpdate::placing(2, chat, false);
        up.phase = crate::calls::CallPhase::Active;
        app.handle_call_update(up);
        let shown = labels(&mut app);
        assert!(shown.iter().any(|label| label == "Mute"), "{shown:?}");
        assert!(
            shown.iter().any(|label| label == "Start video"),
            "{shown:?}"
        );
    }

    /// With video switched off (`calls::REMOTE_VIDEO_CALLS_ENABLED`) voice
    /// calls still happen here and video calls on the phone: nothing offers
    /// one, and one asked for some other way is answered with a word.
    #[test]
    fn a_server_account_without_video_offers_voice_calls_alone() {
        let _voice = crate::calls::override_remote_calls(true, false);
        let mut app = app();
        apply_flags(&mut app, Some("remote-account"));
        let offers = |app: &mut App, what: &str| labels(app).iter().any(|label| label == what);
        assert!(offers(&mut app, "Voice call"));
        assert!(!offers(&mut app, "Video call"));
        {
            let _on = crate::calls::override_remote_calls(true, true);
            assert!(offers(&mut app, "Video call"));
        }

        let chat = app.open_chat.clone().unwrap();
        let ctx = egui::Context::default();
        for action in [
            crate::model::Action::StartVideoCall(chat.clone()),
            crate::model::Action::OpenUrl(
                "https://call.whatsapp.com/video/AbCdEf1234567890".into(),
            ),
        ] {
            app.toasts.clear();
            app.actions.push(action);
            render(&mut app, &ctx);
            let said = crate::util::words(app.locale, crate::util::Words::VideoCallsOnPhone);
            assert!(app.toasts.iter().any(|toast| toast.message == said));
        }
        assert!(app.call.is_none() && app.dialog.is_none());

        // A group's video call is left to the phone for its video, not for
        // being a group's.
        let mut ringing =
            crate::calls::CallUpdate::placing(1, "120363000000000001@g.us".into(), true);
        ringing.direction = crate::model::CallDirection::Incoming;
        ringing.phase = crate::calls::CallPhase::Incoming;
        app.handle_phone_only_call(ringing);
        assert!(app.call.is_none());
        assert!(
            app.toasts
                .iter()
                .any(|toast| toast.message.ends_with(". Answer on your phone."))
        );

        // On the call screen a voice call has no camera to turn on, nor a
        // word about the peer wanting one.
        let mut up = crate::calls::CallUpdate::placing(2, chat, false);
        up.phase = crate::calls::CallPhase::Active;
        up.video_requested = true;
        app.handle_call_update(up);
        let shown = labels(&mut app);
        assert!(shown.iter().any(|label| label == "Mute"), "{shown:?}");
        assert!(
            !shown
                .iter()
                .any(|label| label.contains("camera") || label == "Start video")
        );
    }

    /// A text sent from the window goes to the server and comes back as
    /// the server's broadcast, into the open conversation.
    #[test]
    fn a_text_sent_on_the_server_account_comes_back_from_the_server() {
        let mut app = app();
        apply_flags(&mut app, Some("remote-account"));
        let open = app.open_chat.clone().unwrap();
        let before = app.conversations[&open].messages.len();
        app.backend.send(Command::SendText {
            chat: open.clone(),
            text: "fixture sent through the demo server".into(),
            quoting: None,
            mentions: Vec::new(),
            preview: None,
        });
        settle(&mut app, |app| {
            app.conversations[&open].messages.len() > before
        });
        let last = app.conversations[&open].messages.last().unwrap();
        assert!(last.from_me);
        assert!(matches!(
            &last.content,
            crate::model::Content::Text { text, .. } if text == "fixture sent through the demo server"
        ));
    }

    /// The server out of reach disables the account; a revoked computer
    /// offers to pair again.
    #[test]
    fn the_remote_states_show_their_banners() {
        for (page, wanted, pair) in [
            ("remote-reconnecting", "Trying again", false),
            ("remote-stopped", "revoked this computer", true),
        ] {
            let mut app = app();
            apply_flags(&mut app, Some(page));
            assert!(app.server_down(), "{page}");
            let (said, offers) = crate::ui::servers::banner_line(&app).expect("a banner");
            assert!(said.contains(wanted), "{page}: {said}");
            assert_eq!(offers, pair, "{page}");
            let shown = labels(&mut app);
            assert!(
                !shown.iter().any(|label| label == "Message"),
                "{page}: the composer is off: {shown:?}"
            );
        }
    }

    /// With its server out of reach from the start, the account opens from
    /// its replica: the chat list and the open chat are the sample's, one
    /// banner says it is read-only, the composer is gone, and what would
    /// send is refused with one message (step 5.6).
    #[test]
    fn offline_the_account_reads_from_its_replica_under_one_banner() {
        let mut app = app();
        let chats = app.chats.len();
        let open = app.open_chat.clone().expect("the sample opens a chat");
        apply_flags(&mut app, Some("remote-offline"));
        assert_eq!(app.chats.len(), chats, "every chat, from the replica");
        assert!(!app.conversations[&open].messages.is_empty());
        assert!(app.server_down());
        assert!(app.backend.read_only());
        let (said, offers) = crate::ui::servers::banner_line(&app).expect("a banner");
        assert!(said.contains("read-only"), "{said}");
        assert!(!offers);
        assert!(crate::ui::servers::catching_up_line(&app).is_none());
        let shown = labels(&mut app);
        assert!(
            !shown.iter().any(|label| label == "Message"),
            "the composer is off: {shown:?}"
        );
        // A reaction is refused before the window changes anything.
        let message = app.conversations[&open].messages.last().unwrap().id.clone();
        app.actions.push(crate::model::Action::React {
            chat: open.clone(),
            message,
            emoji: "👍".into(),
        });
        app.actions
            .push(crate::model::Action::SetPinned(open.clone(), true));
        let ctx = egui::Context::default();
        render(&mut app, &ctx);
        let refused = crate::util::words(app.locale, crate::util::Words::ServerReadOnly);
        let errors: Vec<&str> = app
            .toasts
            .iter()
            .map(|toast| toast.message.as_str())
            .filter(|message| *message == refused)
            .collect();
        assert_eq!(errors, [refused.as_str()], "one message, once");
    }

    /// Search works offline: the replica answers it.
    #[test]
    fn offline_search_is_answered_by_the_replica() {
        let mut app = app();
        apply_flags(&mut app, Some("remote-offline-search"));
        assert!(app.server_down());
        assert!(!app.search_hits.is_empty());
        assert_eq!(app.search, OFFLINE_QUERY);
    }

    /// A new account on the server waits to be linked with the QR code the
    /// server sent this desktop.
    #[test]
    fn linking_on_the_server_shows_its_qr_code() {
        let mut app = app();
        apply_flags(&mut app, Some("remote-linking"));
        assert!(matches!(
            &app.link,
            LinkStatus::Unlinked { qr: Some(qr), .. }
                if qr == crate::remote::server::sample::SAMPLE_QR
        ));
        assert!(!app.is_linked());
        assert!(app.chats.is_empty());
        let place = app.roster.remote_of(&app.account().id).cloned().unwrap();
        assert_eq!(place.server, SERVER);
        assert_ne!(place.account, ACCOUNT, "a new account, not the sample's");
    }
}
