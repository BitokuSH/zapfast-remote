//! Presence and typing through the hub (ADR-006, Phase 4 steps 4.1 and
//! 4.3): what an account's worker hears as desktops come, go, gain focus
//! and type. The worker-level behaviour (the linger, the policy that keeps
//! whatsapp-rust from announcing on its own) is tested in the worker and in
//! `tests/presence.rs`; a connection that falls silent is tested over real
//! sockets in the listener's tests. Every chat id is a fixture.

use super::*;

const CHAT: &str = "fixture-chat";
const OTHER: &str = "fixture-other";

fn composing(chat: &str, composing: bool) -> Action {
    Action::Composing {
        chat: chat.into(),
        composing,
    }
}

/// What a command means for presence and typing, for comparing.
#[derive(Debug, PartialEq, Eq)]
enum Heard {
    Online(bool),
    Typing(String, bool),
    Other,
}

fn heard(command: Command) -> Heard {
    match command {
        Command::SetOnline(online) => Heard::Online(online),
        Command::Composing { chat, composing } => Heard::Typing(chat, composing),
        _ => Heard::Other,
    }
}

fn typing(chat: &str, composing: bool) -> Heard {
    Heard::Typing(chat.into(), composing)
}

impl Harness {
    /// Everything account `account`'s worker got so far, once `clients`
    /// have been handled.
    async fn heard(&self, account: &str, clients: &mut [&mut Client]) -> Vec<Heard> {
        for client in clients.iter_mut() {
            client.sync().await;
        }
        let mut workers = self.fake.workers.lock().unwrap();
        let worker = workers.get_mut(account).unwrap();
        let mut heard_now = Vec::new();
        while let Ok(command) = worker.inbox.try_recv() {
            heard_now.push(heard(command));
        }
        heard_now
    }
}

#[tokio::test]
async fn with_no_desktop_the_account_is_never_online() {
    let hub = Harness::new(&["1", "2"]);
    assert!(hub.no_command("1").await);
    assert!(hub.no_command("2").await);

    // A desktop that attaches says nothing until its window does.
    let mut quiet = hub.client().await;
    assert!(hub.heard("1", &mut [&mut quiet]).await.is_empty());
    quiet.action(Some("1"), Action::SetOnline(false)).await;
    assert!(hub.heard("1", &mut [&mut quiet]).await.is_empty());
    drop(quiet);
    assert!(hub.no_command("1").await);
    assert!(hub.no_command("2").await);
}

#[tokio::test]
async fn one_desktop_takes_the_account_online_and_offline() {
    let hub = Harness::new(&["1", "2"]);
    let mut one = hub.client().await;

    one.action(Some("1"), Action::SetOnline(true)).await;
    one.action(Some("1"), Action::SetOnline(true)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut one]).await,
        vec![Heard::Online(true)]
    );
    assert!(hub.no_command("2").await, "accounts are apart");
    one.action(Some("1"), Action::SetOnline(false)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut one]).await,
        vec![Heard::Online(false)]
    );
}

#[tokio::test]
async fn focus_moving_between_desktops_keeps_the_account_online() {
    let hub = Harness::new(&["1"]);
    let mut a = hub.client().await;
    let mut b = hub.client().await;

    a.action(Some("1"), Action::SetOnline(true)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut a]).await,
        vec![Heard::Online(true)]
    );
    // B's window gains focus before A hears its own lost it: the worker
    // hears nothing, however often focus moves this way.
    for _ in 0..3 {
        b.action(Some("1"), Action::SetOnline(true)).await;
        b.sync().await;
        a.action(Some("1"), Action::SetOnline(false)).await;
        a.sync().await;
        a.action(Some("1"), Action::SetOnline(true)).await;
        a.sync().await;
        b.action(Some("1"), Action::SetOnline(false)).await;
        b.sync().await;
    }
    assert!(hub.heard("1", &mut [&mut a, &mut b]).await.is_empty());

    // The other order reaches the worker as it came, once each way; the
    // worker's linger (applied there, once) keeps it from showing the
    // account unavailable.
    a.action(Some("1"), Action::SetOnline(false)).await;
    a.sync().await;
    b.action(Some("1"), Action::SetOnline(true)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut a, &mut b]).await,
        vec![Heard::Online(false), Heard::Online(true)]
    );
}

#[tokio::test]
async fn the_last_desktop_going_takes_the_account_offline() {
    let hub = Harness::new(&["1", "2"]);
    let mut a = hub.client().await;
    let mut b = hub.client().await;
    a.action(Some("1"), Action::SetOnline(true)).await;
    a.action(Some("2"), Action::SetOnline(true)).await;
    b.action(Some("1"), Action::SetOnline(true)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut a, &mut b]).await,
        vec![Heard::Online(true)]
    );
    assert_eq!(hub.heard("2", &mut []).await, vec![Heard::Online(true)]);

    drop(a);
    assert_eq!(heard(hub.command("2").await), Heard::Online(false));
    assert!(
        hub.heard("1", &mut [&mut b]).await.is_empty(),
        "B still holds account 1 online"
    );
    drop(b);
    assert_eq!(heard(hub.command("1").await), Heard::Online(false));
    assert!(hub.no_command("1").await);
}

#[tokio::test]
async fn a_desktop_that_sends_a_bad_frame_lets_go_of_the_account() {
    let hub = Harness::new(&["1"]);
    let mut a = hub.client().await;
    a.action(Some("1"), Action::SetOnline(true)).await;
    a.action(Some("1"), composing(CHAT, true)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut a]).await,
        vec![Heard::Online(true), typing(CHAT, true)]
    );
    // A server's frame from a client is a protocol error: the hub drops
    // the connection, and with it the presence and typing it held.
    a.send(Frame::Notice(crate::remote::wire::Notice {
        account: RemoteAccountId("1".into()),
        after_change: None,
        body: Broadcast::Link(LinkState::Connected),
    }))
    .await;
    assert_eq!(heard(hub.command("1").await), typing(CHAT, false));
    assert_eq!(heard(hub.command("1").await), Heard::Online(false));
}

#[tokio::test]
async fn two_desktops_typing_in_one_chat_show_one_indicator() {
    let hub = Harness::new(&["1"]);
    let mut a = hub.client().await;
    let mut b = hub.client().await;

    a.action(Some("1"), composing(CHAT, true)).await;
    a.sync().await;
    b.action(Some("1"), composing(CHAT, true)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut a, &mut b]).await,
        vec![typing(CHAT, true)]
    );
    // B stopping leaves A typing.
    b.action(Some("1"), composing(CHAT, false)).await;
    assert!(hub.heard("1", &mut [&mut b]).await.is_empty());
    // A paused that was never typing there changes nothing either.
    b.action(Some("1"), composing(CHAT, false)).await;
    assert!(hub.heard("1", &mut [&mut b]).await.is_empty());
    // The last one stopping pauses it.
    a.action(Some("1"), composing(CHAT, false)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut a]).await,
        vec![typing(CHAT, false)]
    );
}

#[tokio::test]
async fn a_typing_desktop_cut_off_pauses_its_chats() {
    let hub = Harness::new(&["1", "2"]);
    let mut a = hub.client().await;
    let mut b = hub.client().await;
    a.action(Some("1"), composing(CHAT, true)).await;
    a.action(Some("1"), composing(OTHER, true)).await;
    a.action(Some("2"), composing(CHAT, true)).await;
    a.sync().await;
    b.action(Some("1"), composing(OTHER, true)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut a, &mut b]).await,
        vec![typing(CHAT, true), typing(OTHER, true)]
    );
    assert_eq!(hub.heard("2", &mut []).await, vec![typing(CHAT, true)]);

    // A goes without a word: its chats pause, except where B still types.
    drop(a);
    assert_eq!(heard(hub.command("1").await), typing(CHAT, false));
    assert_eq!(heard(hub.command("2").await), typing(CHAT, false));
    assert!(hub.heard("1", &mut [&mut b]).await.is_empty());

    // B takes over the chat A started in, and its own going pauses it.
    b.action(Some("1"), composing(OTHER, true)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut b]).await,
        vec![typing(OTHER, true)],
        "a refresh from the one now typing first is passed on"
    );
    drop(b);
    assert_eq!(heard(hub.command("1").await), typing(OTHER, false));
    assert!(hub.no_command("1").await);
}

#[tokio::test]
async fn the_first_typer_refreshes_its_indicator_and_the_others_do_not() {
    let hub = Harness::new(&["1"]);
    let mut a = hub.client().await;
    let mut b = hub.client().await;
    a.action(Some("1"), composing(CHAT, true)).await;
    a.sync().await;
    b.action(Some("1"), composing(CHAT, true)).await;
    b.sync().await;
    b.action(Some("1"), composing(CHAT, true)).await;
    b.sync().await;
    a.action(Some("1"), composing(CHAT, true)).await;
    assert_eq!(
        hub.heard("1", &mut [&mut a, &mut b]).await,
        vec![typing(CHAT, true), typing(CHAT, true)]
    );
}
