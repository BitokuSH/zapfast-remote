//! Followed receipts through the hub (ADR-006, Phase 4 step 4.2): each
//! connection follows its own message, the worker follows the union, and a
//! message's receipts reach the connections following it and no others.
//! Read, played and viewed marks reach the worker only from a connection.
//! Every chat and message id is a fixture.

use super::*;
use crate::model::{MessageReceipts, Recipient};
use crate::remote::wire::{QueryBody, Unrequested};

const GROUP: &str = "fixture-group@g.us";

fn watch(message: Option<&str>) -> RequestBody {
    RequestBody::Query(QueryBody::WatchReceipts(
        message.map(|message| (GROUP.into(), message.into())),
    ))
}

fn receipts(message: &str) -> Event {
    Event::Receipts(MessageReceipts {
        chat: GROUP.into(),
        message: message.into(),
        recipients: vec![Recipient {
            id: "fixture-member".into(),
            expected: true,
            delivered_at: Some(1),
            read_at: None,
            played_at: None,
        }],
    })
}

/// The followed list the worker was told, or `None` for anything else.
fn followed(command: Command) -> Option<Vec<String>> {
    match command {
        Command::WatchReceiptsOf(list) => Some(
            list.into_iter()
                .map(|(chat, message)| {
                    assert_eq!(chat, GROUP);
                    message
                })
                .collect(),
        ),
        _ => None,
    }
}

impl Client {
    /// The next frame, which must be a followed message's receipts.
    async fn receipts_of(&mut self) -> String {
        match self.frame().await {
            Frame::Unrequested(Unrequested {
                account,
                body: ReplyBody::Receipts(receipts),
            }) => {
                assert_eq!(account.0, "1");
                assert_eq!(receipts.chat, GROUP);
                receipts.message
            }
            other => panic!("receipts, not {other:?}"),
        }
    }
}

#[tokio::test]
async fn each_connection_hears_only_the_receipts_it_follows() {
    let hub = Harness::new(&["1"]);
    let mut a = hub.client().await;
    let mut b = hub.client().await;
    let mut c = hub.client().await;

    a.request(Some("1"), watch(Some("m"))).await;
    assert_eq!(followed(hub.command("1").await), Some(vec!["m".into()]));
    b.request(Some("1"), watch(Some("n"))).await;
    assert_eq!(
        followed(hub.command("1").await),
        Some(vec!["m".into(), "n".into()])
    );
    // The same message as `a`: the worker rereads, so `c` hears it now.
    c.request(Some("1"), watch(Some("m"))).await;
    assert_eq!(
        followed(hub.command("1").await),
        Some(vec!["m".into(), "n".into()])
    );

    hub.emit("1", receipts("m"));
    assert_eq!(a.receipts_of().await, "m");
    assert_eq!(c.receipts_of().await, "m");
    assert!(b.quiet().await, "b follows another message");
    hub.emit("1", receipts("n"));
    assert_eq!(b.receipts_of().await, "n");
    assert!(a.quiet().await);
    assert!(c.quiet().await);
    // A message nobody follows reaches nobody.
    hub.emit("1", receipts("other"));
    for client in [&mut a, &mut b, &mut c] {
        assert!(client.quiet().await);
    }
}

#[tokio::test]
async fn a_connection_that_stops_or_closes_drops_its_interest() {
    let hub = Harness::new(&["1"]);
    let mut a = hub.client().await;
    let mut b = hub.client().await;
    a.request(Some("1"), watch(Some("m"))).await;
    b.request(Some("1"), watch(Some("m"))).await;
    hub.command("1").await;
    hub.command("1").await;

    // `a` closes its "Message info": `b` still follows, the worker too.
    a.request(Some("1"), watch(None)).await;
    a.sync().await;
    assert!(hub.no_command("1").await);
    hub.emit("1", receipts("m"));
    assert_eq!(b.receipts_of().await, "m");
    assert!(a.quiet().await, "a stopped following");

    // `b`'s connection closes: nobody follows, and the worker stops.
    drop(b);
    assert_eq!(followed(hub.command("1").await), Some(Vec::new()));
    hub.emit("1", receipts("m"));
    assert!(a.quiet().await);
}

/// The hub never makes a read, played or viewed mark of its own: with
/// desktops attached, following receipts, going online and leaving, the
/// worker hears none.
#[tokio::test]
async fn read_played_and_viewed_marks_come_only_from_a_connection() {
    let hub = Harness::new(&["1"]);
    let mut a = hub.client().await;
    a.action(Some("1"), Action::SetOnline(true)).await;
    a.request(Some("1"), watch(Some("m"))).await;
    a.sync().await;
    hub.emit("1", receipts("m"));
    a.receipts_of().await;
    drop(a);
    tokio::time::sleep(QUIET).await;
    let heard: Vec<Command> = {
        let mut workers = hub.fake.workers.lock().unwrap();
        let worker = workers.get_mut("1").unwrap();
        std::iter::from_fn(|| worker.inbox.try_recv().ok()).collect()
    };
    assert!(
        heard
            .iter()
            .any(|command| matches!(command, Command::SetOnline(false))),
        "the desktop left: {heard:?}"
    );
    assert!(
        !heard.iter().any(|command| matches!(
            command,
            Command::MarkRead { .. }
                | Command::MarkUnread(_)
                | Command::MarkPlayed { .. }
                | Command::MarkStatusViewed { .. }
        )),
        "the hub made a mark: {heard:?}"
    );

    // A desktop's own mark is passed on as it was sent.
    let mut b = hub.client().await;
    b.action(
        Some("1"),
        Action::MarkRead {
            chat: GROUP.into(),
            receipts: false,
        },
    )
    .await;
    assert!(matches!(
        hub.command("1").await,
        Command::MarkRead { chat, receipts: false } if chat == GROUP
    ));
}
