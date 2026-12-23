//! What a paired device that is broken, or in the wrong hands, can make the
//! hub hold and do. It is the person's own device, so it may do to the
//! accounts whatever a window may; it may not take the server down or use it
//! to reach other machines.

use super::*;
use crate::remote::wire::{BlobRequest, GifChoice, RequestFailure};

#[tokio::test]
async fn a_device_that_opens_connection_after_connection_loses_the_oldest() {
    let hub = Harness::new(&["1"]);
    let (near, far) = loopback();
    let mut other = hub.attach_as("other-device", near, far).await;
    let mut first = hub.client().await;
    let mut kept = Vec::new();
    for _ in 0..8 {
        kept.push(hub.client().await);
    }
    first.until_closed().await;
    for client in &mut kept {
        client.sync().await;
    }
    other.sync().await;
}

/// A device that takes nothing, on a server with its usual limits: what
/// waits for it is bounded by bytes, and then it goes.
#[tokio::test]
async fn a_client_that_reads_nothing_is_given_up_after_so_many_bytes() {
    use crate::remote::server::outgoing::OUTGOING_BYTES;
    let hub = Harness::new(&["1"]);
    let mut reads = hub.client().await;
    let (near, far) = crate::remote::transport::loopback_with_capacity(1);
    let mut stuck = hub.attach(near, far).await;
    const EACH: usize = 900 * 1024;
    let mut told = 0;
    // Half as much again as may wait.
    while told * EACH < OUTGOING_BYTES * 3 / 2 {
        hub.emit("1", Event::Error("x".repeat(EACH)));
        assert!(matches!(reads.frame().await, Frame::Unrequested(_)));
        told += 1;
    }
    // What the connection held is gone with it; two were on their way.
    assert!(stuck.until_closed().await <= 3);
    reads.sync().await;
}

#[tokio::test]
async fn a_server_holds_a_bounded_number_of_accounts() {
    let ids: Vec<String> = (1..=32).map(|id| id.to_string()).collect();
    let ids: Vec<&str> = ids.iter().map(String::as_str).collect();
    let hub = Harness::new(&ids);
    let mut client = hub.client().await;
    client.action(None, Action::AddAccount).await;
    assert!(matches!(
        client.reply().await.body,
        ReplyBody::Failed(RequestFailure::StoreFull)
    ));
    assert!(!hub.data.account(&AccountId("33".into())).state.exists());
}

#[tokio::test]
async fn a_gif_is_downloaded_from_where_gifs_are_only() {
    let hub = Harness::new(&["1"]);
    let mut client = hub.client().await;
    let gif = |mp4: &str| Action::SendGif {
        chat: "fixture-chat".into(),
        gif: GifChoice {
            id: "fixture".into(),
            mp4: mp4.into(),
            width: 1,
            height: 1,
        },
        quoting: None,
    };
    client
        .action(Some("1"), gif("http://169.254.169.254/latest/meta-data/"))
        .await;
    assert!(matches!(
        client.reply().await.body,
        ReplyBody::Failed(RequestFailure::Unsupported)
    ));
    assert!(hub.no_command("1").await, "the worker never hears of it");
    client
        .action(Some("1"), gif("https://media.giphy.com/fixture.mp4"))
        .await;
    assert!(matches!(hub.command("1").await, Command::SendGif { .. }));
}

#[tokio::test]
async fn a_revoked_device_leaves_no_files_behind() {
    let hub = Harness::new(&["1"]);
    let mut client = hub.client().await;
    client
        .request(
            None,
            RequestBody::Blob(BlobRequest::Upload {
                name: "fixture.jpg".into(),
                size: 4,
            }),
        )
        .await;
    let ReplyBody::UploadReady { upload } = client.reply().await.body else {
        panic!("an upload");
    };
    for chunk in crate::remote::codec::chunks(upload.0, b"data") {
        client.link.send(Message::Blob(chunk)).await.unwrap();
    }
    assert!(matches!(
        client.reply().await.body,
        ReplyBody::Uploaded { .. }
    ));
    let folder = hub.data.uploads_dir().join(upload.0.to_string());
    assert!(folder.exists());
    hub.handle
        .disconnect_devices(vec![DeviceId("test-device".into())])
        .await;
    client.until_closed().await;
    tokio::time::timeout(PATIENCE, async {
        while folder.exists() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("its files are deleted");
}
