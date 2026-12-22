//! End-to-end over real iroh endpoints on the loopback interface, with relays
//! off — so these tests need no network and no third party.

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kuri_link::{
    Allowlist, BoxFuture, CallError, Client, ConnectFailure, Error, FaultCode, Methods, Node,
    NodeKey, PeerAddr, Relays, Route, Value, Waker,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

const APP: &str = "echo";

/// How long `slow` takes to answer: longer than a request may go without
/// hearing from its peer, so that only the keep-alives on the way show the
/// client that the back end is still there.
const SLOW: Duration = Duration::from_secs(12);

fn loopback() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

fn methods() -> Methods {
    Methods::new()
        .unary("echo", |_caller, args| async move { Ok(args) })
        .unary("slow", |_caller, args| async move {
            tokio::time::sleep(SLOW).await;
            Ok(args)
        })
        .typed(
            "add",
            |_caller, (a, b): (i64, i64)| async move { Ok(a + b) },
        )
        .typed("whoami", |caller, (): ()| async move {
            Ok(caller
                .peer()
                .map(|p| p.to_string())
                .unwrap_or_else(|| "in-process".into()))
        })
        .duplex("upper", |_caller, _args, mut io| async move {
            let fail = |e: std::io::Error| kuri_link::AppError::Failed(e.to_string());
            let mut data = Vec::new();
            io.recv.read_to_end(&mut data).await.map_err(fail)?;
            io.send
                .write_all(&data.to_ascii_uppercase())
                .await
                .map_err(fail)?;
            io.send.shutdown().await.map_err(fail)?;
            Ok(())
        })
}

async fn server_for(paired: &[NodeKey]) -> Node {
    Node::builder()
        .relays(Relays::None)
        .bind_addr(loopback())
        .authorizer(Allowlist::new(paired.iter().map(|k| k.public())))
        .serve(APP, methods())
        .bind()
        .await
        .expect("server binds")
}

async fn client_with(key: NodeKey) -> Node {
    Node::builder()
        .secret_key(key)
        .relays(Relays::None)
        .bind_addr(loopback())
        .bind()
        .await
        .expect("client binds")
}

fn fault_code(e: CallError) -> FaultCode {
    match e {
        CallError::Fault(fault) => fault.code,
        other => panic!("expected a fault, got {other}"),
    }
}

/// The same assertions, run against a back end over the network and one in
/// this process: a front end must not be able to tell them apart.
async fn exercise(client: &Client, expected_caller: &str) {
    let hi = Value::Text("hi".into());
    assert_eq!(client.call("echo", hi.clone()).await.unwrap(), hi);

    let sum: i64 = client.call_typed("add", &(2i64, 3i64)).await.unwrap();
    assert_eq!(sum, 5);

    // Over the network the server sees the key the handshake proved, not
    // anything the client said; in-process there is no key at all.
    let seen: String = client.call_typed("whoami", &()).await.unwrap();
    assert_eq!(seen, expected_caller);

    let mut io = client
        .open("upper", Value::Null)
        .await
        .expect("open accepted");
    io.send.write_all(b"kuri-link").await.unwrap();
    io.send.shutdown().await.unwrap();
    let mut out = Vec::new();
    io.recv.read_to_end(&mut out).await.unwrap();
    assert_eq!(out, b"KURI-LINK");

    let e = client.call("nope", Value::Null).await.unwrap_err();
    assert_eq!(fault_code(e), FaultCode::NoSuchMethod);
    let e = client.open("echo", Value::Null).await.unwrap_err();
    assert_eq!(
        fault_code(e),
        FaultCode::NoSuchMethod,
        "echo is not an open method"
    );
    let e = client
        .call("add", Value::Text("not a pair".into()))
        .await
        .unwrap_err();
    assert_eq!(fault_code(e), FaultCode::BadRequest);

    // Requests run concurrently, each on its own stream.
    let calls = (0..16i64).map(|i| {
        let client = client.clone();
        async move { client.call_typed::<_, i64>("add", &(i, i)).await.unwrap() }
    });
    let sums: Vec<i64> = join_all(calls).await;
    assert_eq!(sums, (0..16).map(|i| 2 * i).collect::<Vec<_>>());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_paired_peer_and_an_in_process_back_end_behave_the_same() {
    let key = NodeKey::generate();
    let server = server_for(std::slice::from_ref(&key)).await;
    let client_node = client_with(key.clone()).await;
    let remote = client_node
        .connect(server.bound_addr(), APP)
        .await
        .expect("connects");
    assert_eq!(remote.peer(), Some(server.id()));
    exercise(&remote, &key.public().to_string()).await;
    // Being told of a network change that did not happen does no harm.
    client_node.network_change().await;
    let hi = Value::Text("hi".into());
    assert_eq!(remote.call("echo", hi.clone()).await.unwrap(), hi);
    // Relays are off, so the only path is the server's own socket.
    let server_socket = *server.bound_addr().addrs.first().unwrap();
    assert_eq!(remote.path().unwrap().route, Route::Direct(server_socket));

    let local = Client::in_process(methods());
    assert_eq!(local.peer(), None);
    assert_eq!(local.path(), None);
    exercise(&local, "in-process").await;

    client_node.shutdown().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_registered_local_back_end_is_found_by_name() {
    kuri_link::register_local("registered-app", methods());
    let client = Client::local("registered-app").expect("registered");
    exercise(&client, "in-process").await;
    assert!(Client::local("never-registered").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn an_unpaired_key_is_denied_on_every_request() {
    let paired = NodeKey::generate();
    let stranger = NodeKey::generate();
    let server = server_for(&[paired]).await;
    let client_node = client_with(stranger).await;
    let client = client_node.connect(server.bound_addr(), APP).await.unwrap();

    let e = client.call("echo", Value::Null).await.unwrap_err();
    assert_eq!(fault_code(e), FaultCode::Denied);
    let e = client.open("upper", Value::Null).await.unwrap_err();
    assert_eq!(fault_code(e), FaultCode::Denied);

    client_node.shutdown().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_with_no_authorizer_serves_nobody() {
    let key = NodeKey::generate();
    let server = Node::builder()
        .relays(Relays::None)
        .bind_addr(loopback())
        .serve(APP, methods())
        .bind()
        .await
        .unwrap();
    let client_node = client_with(key).await;
    let client = client_node.connect(server.bound_addr(), APP).await.unwrap();

    let e = client.call("echo", Value::Null).await.unwrap_err();
    assert_eq!(fault_code(e), FaultCode::Denied);

    client_node.shutdown().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_app_the_peer_does_not_serve_fails_at_the_handshake() {
    let key = NodeKey::generate();
    let server = server_for(std::slice::from_ref(&key)).await;
    let client_node = client_with(key).await;

    let e = client_node
        .connect(server.bound_addr(), "not-served")
        .await
        .unwrap_err();
    assert_eq!(
        e.to_string(),
        format!(
            "connecting to {} for not-served: it answered, but does not serve that app \
             in wire format 1",
            server.id().fmt_short()
        ),
        "the peer was reached, so nothing about where it can be reached from"
    );

    client_node.shutdown().await;
    server.shutdown().await;
}

/// Why the peer was not connected to.
fn failure(e: Error) -> ConnectFailure {
    match e {
        Error::Connect { failure, .. } => failure,
        other => panic!("not about connecting: {other}"),
    }
}

/// A person waits for a home that is off, and not for an app it does not
/// have. Whoever connects can tell the two apart, and so can a client whose
/// connection was lost meanwhile, which dials again for its next request.
#[tokio::test(flavor = "multi_thread")]
async fn a_peer_without_the_app_is_not_a_peer_that_is_gone() {
    let key = NodeKey::generate();
    let paired = key.public();
    let server_key = NodeKey::generate();
    let serve = |socket, app| {
        Node::builder()
            .secret_key(server_key.clone())
            .relays(Relays::None)
            .bind_addr(socket)
            .authorizer(Allowlist::new([paired]))
            .serve(app, methods())
            .bind()
    };
    let server = serve(loopback(), APP).await.unwrap();
    let addr = server.bound_addr();
    let socket = *addr.addrs.first().unwrap();
    let client_node = client_with(key).await;
    let client = client_node.connect(addr.clone(), APP).await.unwrap();
    client.call("echo", Value::Null).await.unwrap();
    let both = || async {
        let (dialed, called) = tokio::join!(
            client_node.connect(addr.clone(), APP),
            client.call("echo", Value::Null)
        );
        let called = match called {
            Err(CallError::Connect(e)) => failure(e),
            other => panic!("not for want of a connection: {other:?}"),
        };
        (dialed.map(drop).map_err(failure), called)
    };

    // No node there, and nothing else that would answer: the test keeps the
    // port to itself, or another node could get it.
    server.shutdown().await;
    let nobody = retaken(|| async { UdpSocket::bind(socket) }).await;
    let unreached = ConnectFailure::Unreached;
    assert_eq!(both().await, (Err(unreached), unreached));

    drop(nobody);
    let server = retaken(|| serve(socket, "another-app")).await;
    let not_served = ConnectFailure::NotServed;
    assert_eq!(both().await, (Err(not_served), not_served));

    // The answer comes before the peer has proven its key, so whatever has
    // the address by now can give it. To connect takes the key.
    let elsewhere = PeerAddr::new(NodeKey::generate().public()).with_addr(socket);
    for (app, expected) in [(APP, not_served), ("another-app", unreached)] {
        let e = client_node.connect(elsewhere.clone(), app).await;
        assert_eq!(e.map(drop).map_err(failure), Err(expected), "{app}");
    }

    client_node.shutdown().await;
    server.shutdown().await;
}

/// What `bind` binds to a port that was just let go. Another test, asking for
/// any free port, may hold it meanwhile.
async fn retaken<T, E, F>(bind: impl Fn() -> F) -> T
where
    F: std::future::Future<Output = Result<T, E>>,
{
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            match bind().await {
                Ok(bound) => return bound,
                Err(_) => tokio::time::sleep(Duration::from_millis(100)).await,
            }
        }
    })
    .await
    .expect("the port is free again")
}

/// The back end goes away and comes back on the same key and socket, as a
/// home server does when it restarts. A phone out of signal for longer than
/// QUIC's idle timeout loses its connection the same way.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_dials_again_once_its_connection_is_lost() {
    let key = NodeKey::generate();
    let paired = key.public();
    let server_key = NodeKey::generate();
    let serve = |socket| {
        Node::builder()
            .secret_key(server_key.clone())
            .relays(Relays::None)
            .bind_addr(socket)
            .authorizer(Allowlist::new([paired]))
            .serve(APP, methods())
            .bind()
    };
    let server = serve(loopback()).await.unwrap();
    let addr = server.bound_addr();
    let socket = *addr.addrs.first().unwrap();
    let client_node = client_with(key).await;
    let client = client_node.connect(addr, APP).await.unwrap();
    let hi = Value::Text("hi".into());
    assert_eq!(client.call("echo", hi.clone()).await.unwrap(), hi);

    server.shutdown().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.path().is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a lost connection has no path");

    let server = retaken(|| serve(socket)).await;
    // Requests that find the connection lost together all get through.
    let calls = (0..8).map(|_| {
        let (client, hi) = (client.clone(), hi.clone());
        async move { client.call("echo", hi).await }
    });
    for reply in join_all(calls).await {
        assert_eq!(reply.unwrap(), hi);
    }
    assert_eq!(client.path().unwrap().route, Route::Direct(socket));

    client_node.shutdown().await;
    server.shutdown().await;
}

/// A back end that takes its time is there all along: the request waits for
/// its reply instead of taking the connection for lost.
#[tokio::test(flavor = "multi_thread")]
async fn a_slow_reply_is_waited_for() {
    let key = NodeKey::generate();
    let server = server_for(std::slice::from_ref(&key)).await;
    let client_node = client_with(key).await;
    let client = client_node.connect(server.bound_addr(), APP).await.unwrap();
    let hi = Value::Text("hi".into());
    assert_eq!(client.call("slow", hi.clone()).await.unwrap(), hi);
    assert!(client.path().is_some(), "the connection is still up");

    client_node.shutdown().await;
    server.shutdown().await;
}

#[derive(Default, Clone)]
struct CountingWaker(Arc<AtomicUsize>);

impl Waker for CountingWaker {
    fn wake<'a>(&'a self, _peer: &'a PeerAddr, _app: &'a str) -> BoxFuture<'a, bool> {
        self.0.fetch_add(1, Ordering::SeqCst);
        Box::pin(async { false })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_waker_gets_one_chance_when_connecting_fails() {
    let waker = CountingWaker::default();
    let client_node = Node::builder()
        .relays(Relays::None)
        .bind_addr(loopback())
        .waker(waker.clone())
        .bind()
        .await
        .unwrap();

    // A peer that serves the app on another key: the handshake fails.
    let other = server_for(&[]).await;
    let wrong = PeerAddr::new(NodeKey::generate().public())
        .with_addr(*other.bound_addr().addrs.iter().next().unwrap());
    assert!(client_node.connect(wrong, APP).await.is_err());
    assert_eq!(waker.0.load(Ordering::SeqCst), 1);

    client_node.shutdown().await;
    other.shutdown().await;
}

/// `futures::future::join_all` without the dependency, on spawned tasks.
async fn join_all<F: std::future::Future + Send + 'static>(
    futs: impl Iterator<Item = F>,
) -> Vec<F::Output>
where
    F::Output: Send + 'static,
{
    let handles: Vec<_> = futs.map(tokio::spawn).collect();
    let mut out = Vec::with_capacity(handles.len());
    for h in handles {
        out.push(h.await.expect("task"));
    }
    out
}
