//! Calls go through beside `open` streams that last, however many there are.

mod common;

use std::time::Duration;

use common::{device_of, node, soon, Home};
use kuri_link::{
    AppError, CallError, Client, Duplex, FaultCode, Methods, Node, NodeBuilder, PeerSet, Value,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::time::timeout;

const APP: &str = "hall";

/// `hold` says that it runs, and goes on until its caller ends the stream.
/// `hi` answers.
fn hall() -> Methods {
    Methods::new()
        .duplex("hold", |_caller, _args, mut io| async move {
            let fail = |e: std::io::Error| AppError::Failed(e.to_string());
            io.send.write_all(b"!").await.map_err(fail)?;
            io.recv.read_to_end(&mut Vec::new()).await.map_err(fail)?;
            Ok(())
        })
        .unary("hi", |_caller, _args| async move {
            Ok(Value::Text("hi".into()))
        })
}

/// A stream that runs until it is dropped.
async fn hold(client: &Client) -> Duplex {
    let opened = soon("opening", client.open("hold", Value::Null)).await;
    let mut io = opened.unwrap();
    assert_eq!(soon("running", io.recv.read_u8()).await.unwrap(), b'!');
    io
}

async fn says_hi(client: &Client) {
    let hi = soon("calling", client.call("hi", Value::Null)).await;
    assert_eq!(hi.unwrap(), Value::Text("hi".into()));
}

/// Two homes with the hall in them: in the first a back end behind the
/// gateway serves it, in the second the gateway's own node, as any node serves
/// devices itself. Whichever it is was built as `with` makes it.
async fn halls(with: impl Fn(NodeBuilder) -> NodeBuilder) -> [(Home, Option<Node>); 2] {
    let behind = Home::new().await;
    let back_end = behind.join(with(node().serve(APP, hall()))).await;
    let itself = Home::with(PeerSet::new(), |node| with(node.serve(APP, hall()))).await;
    [(behind, Some(back_end)), (itself, None)]
}

async fn close(devices: impl IntoIterator<Item = Node>, (home, back_end): (Home, Option<Node>)) {
    for device in devices.into_iter().chain(back_end) {
        device.shutdown().await;
    }
    home.node.shutdown().await;
}

/// Everything the devices of a home have open with one back end shares one
/// connection.
#[tokio::test(flavor = "multi_thread")]
async fn calls_go_through_beside_hundreds_of_streams_to_a_back_end() {
    let home = Home::new().await;
    let back_end = home.back_end(APP, hall()).await;
    let (mut devices, mut held) = (Vec::new(), Vec::new());
    for _ in 0..4 {
        let device = home.device(device_of("ana")).await;
        let client = home.client(&device, APP).await;
        for _ in 0..80 {
            held.push(hold(&client).await);
        }
        devices.push((device, client));
    }
    for (_, client) in &devices {
        says_hi(client).await;
    }
    drop(held);
    let devices = devices.into_iter().map(|(device, _)| device);
    close(devices, (home, Some(back_end))).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_with_as_many_streams_as_it_may_have_still_calls() {
    for home in halls(|node| node).await {
        let device = home.0.device(device_of("ana")).await;
        let client = home.0.client(&device, APP).await;
        let mut held = Vec::new();
        for _ in 0..100 {
            held.push(hold(&client).await);
        }
        says_hi(&client).await;
        drop(held);
        close([device], home).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn an_application_says_how_many_streams_run_at_once() {
    for home in halls(|node| node.max_streams(2)).await {
        let device = home.0.device(device_of("ana")).await;
        let client = home.0.client(&device, APP).await;
        let first = hold(&client).await;
        let _second = hold(&client).await;
        let third = hold(&client);
        tokio::pin!(third);
        let early = timeout(Duration::from_millis(500), &mut third).await;
        assert!(early.is_err(), "three at once");
        says_hi(&client).await;
        drop(first);
        third.await;
        close([device], home).await;
    }
}

/// A front end that opens a stream and gives up on it, again and again, has
/// one waiting at most.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_given_up_while_it_waits_takes_no_room() {
    for home in halls(|node| node.max_streams(1)).await {
        let device = home.0.device(device_of("ana")).await;
        let client = home.0.client(&device, APP).await;
        let held = hold(&client).await;
        for _ in 0..20 {
            let waits = client.open("hold", Value::Null);
            assert!(timeout(Duration::from_millis(50), waits).await.is_err());
        }
        says_hi(&client).await;
        drop(held);
        hold(&client).await;
        close([device], home).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_waits_is_refused_once_its_device_is_unpaired() {
    for home in halls(|node| node.max_streams(1)).await {
        let device = home.0.device(device_of("ana")).await;
        let client = home.0.client(&device, APP).await;
        let _held = hold(&client).await;
        let waits = client.open("hold", Value::Null);
        tokio::pin!(waits);
        let early = timeout(Duration::from_millis(500), &mut waits).await;
        assert!(early.is_err(), "two at once");
        home.0.phones.peers().remove(&device.id()).unwrap();
        match soon("refusing", waits).await {
            Err(CallError::Fault(fault)) => assert_eq!(fault.code, FaultCode::Denied),
            other => panic!("not refused: {other:?}"),
        }
        close([device], home).await;
    }
}
