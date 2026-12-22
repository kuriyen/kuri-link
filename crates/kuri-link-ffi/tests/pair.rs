//! The surface a Dart front end binds to, driven from Rust: pair with a back
//! end by the text of its QR code, then call it.

use std::net::{Ipv4Addr, SocketAddr};
use std::str::FromStr;
use std::time::Duration;

use kuri_link::{
    Methods, Node, NodeKey, Pairing, PeerSet, RelayUrl, Relays, StreamError, STREAM_FAILED,
};
use kuri_link_ffi::{Backend, LinkNode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

#[tokio::test(flavor = "multi_thread")]
async fn a_front_end_pairs_by_ticket_text_then_calls() {
    let pairing = Pairing::new(PeerSet::new());
    let echo = Methods::new().unary("echo", |_caller, args| async move { Ok(args) });
    let server = Node::builder()
        .relays(Relays::None)
        .bind_addr(SocketAddr::from((Ipv4Addr::LOCALHOST, 0)))
        .pairing(pairing.clone())
        .serve("echo", echo)
        .bind()
        .await
        .unwrap();
    // Every relay the back end names comes back, not just the first.
    let relays = ["https://relay.example.org", "https://relay.example.net"]
        .map(|r| RelayUrl::from_str(r).unwrap());
    let addr = relays
        .iter()
        .fold(server.bound_addr(), |addr, r| addr.with_relay(r.clone()));
    let ticket = pairing.issue(addr, Duration::from_secs(60));

    let name = format!("kuri-link-{}.key", NodeKey::generate().public().fmt_short());
    let key = std::env::temp_dir().join(name);
    let node = LinkNode::start(key.display().to_string(), Vec::new(), None)
        .await
        .unwrap();
    assert!(
        node.pair("KURI-LINK:".into()).await.is_err(),
        "not a ticket"
    );
    let peer = node.pair(ticket.to_string()).await.expect("pairs");
    assert_eq!(peer.id, server.id().to_string());
    let mut got = peer.relays.clone();
    got.sort();
    let mut want: Vec<String> = relays.iter().map(|r| r.to_string()).collect();
    want.sort();
    assert_eq!(got, want);

    let backend = Backend::Remote { peer };
    let client = node.open_app("echo".into(), backend, None).await.unwrap();
    assert!(!client.is_local());
    let mut hi = Vec::new();
    ciborium::into_writer("hi", &mut hi).unwrap();
    assert_eq!(client.call("echo".into(), hi.clone()).await.unwrap(), hi);

    let _ = std::fs::remove_file(&key);
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_started_with_a_kept_key_is_the_same_device_each_time() {
    let key = kuri_link_ffi::new_key();
    assert_eq!(key.len(), 32);
    let first = LinkNode::start_with_key(key.clone(), Vec::new())
        .await
        .unwrap();
    let id = first.id();
    first.shutdown().await;
    let again = LinkNode::start_with_key(key, Vec::new()).await.unwrap();
    assert_eq!(again.id(), id, "the same key is the same device");
    again.shutdown().await;

    let other = LinkNode::start_with_key(kuri_link_ffi::new_key(), Vec::new())
        .await
        .unwrap();
    assert_ne!(other.id(), id, "a new key is a new device");
    other.shutdown().await;

    for len in [0, 31, 33] {
        let refused = LinkNode::start_with_key(vec![7; len], Vec::new()).await;
        assert!(refused.is_err(), "a key of {len} bytes is refused");
    }
}

/// `take` reads, says how that ended, and then fails if it is told to.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_either_side_gives_up_ends_with_an_error() {
    let (tell, mut seen) = mpsc::unbounded_channel();
    let take = Methods::new().duplex("take", move |_caller, _args, mut io| {
        let tell = tell.clone();
        async move {
            let mut read = String::new();
            let ended = io.recv.read_to_string(&mut read).await;
            let _ = tell.send(ended.map_err(|e| StreamError::of(&e).expect("a reset")));
            let _ = io.send.write_all(b"part").await;
            Err(kuri_link::AppError::Failed("the disk is full".into()))
        }
    });
    kuri_link::register_local("gives-up", take);
    let client = kuri_link_ffi::open_local("gives-up".into()).unwrap();

    // This side does, while it waits for something to read.
    let io = client.open("take".into(), Vec::new()).await.unwrap();
    io.write(b"part".to_vec()).await.unwrap();
    let (read, ()) = tokio::join!(io.read_to_end(), async {
        tokio::time::sleep(Duration::from_millis(50)).await;
        io.reset(17).await;
    });
    let e = read.unwrap_err();
    assert_eq!(e.stream_code, None, "{e}");
    assert_eq!(seen.recv().await, Some(Err(StreamError::Reset(17))));
    assert!(io.write(b"more".to_vec()).await.is_err());
    assert!(io.finish().await.is_err());
    assert!(io.read(1).await.is_err());

    // The back end does.
    let io = client.open("take".into(), Vec::new()).await.unwrap();
    io.write(b"whole".to_vec()).await.unwrap();
    io.finish().await.unwrap();
    let e = io.read_to_end().await.unwrap_err();
    assert_eq!(e.stream_code, Some(STREAM_FAILED), "{e}");
    assert!(e.fault.is_none());
    assert_eq!(seen.recv().await, Some(Ok("whole".len())));
}
