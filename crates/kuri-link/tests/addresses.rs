//! A back end's address as its front ends know it: told by the back end,
//! dialed from then on, and given up on quickly when it cannot be reached
//! from here. Over real iroh endpoints, with relays, port mapping and mDNS
//! off, so these tests need no router and no third party. Also the method
//! names reserved for that.

use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use kuri_link::{
    Allowlist, AppError, AuthRequest, Authorizer, BoxFuture, CallError, Caller, Denied, FaultCode,
    Methods, Node, NodeKey, PeerAddr, PeerId, Relays, Route, Service, Value, ADDR_METHOD,
};
use std::sync::Arc;

const APP: &str = "echo";

fn echo() -> Methods {
    Methods::new().unary("echo", |_caller, args| async move { Ok(args) })
}

fn loopback() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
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

/// A free port, found by binding and letting go.
fn free_port() -> u16 {
    std::net::UdpSocket::bind("0.0.0.0:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

/// Forwards UDP between whoever sends to it and `to`, until the task is
/// aborted: an address that reaches the back end only while a test wants it
/// to.
async fn udp_forwarder(to: SocketAddr) -> (SocketAddr, tokio::task::JoinHandle<()>) {
    let front = tokio::net::UdpSocket::bind(loopback()).await.unwrap();
    let back = tokio::net::UdpSocket::bind(loopback()).await.unwrap();
    back.connect(to).await.unwrap();
    let addr = front.local_addr().unwrap();
    let task = tokio::spawn(async move {
        let mut sender = None;
        let mut up = vec![0u8; 65536];
        let mut down = vec![0u8; 65536];
        loop {
            tokio::select! {
                Ok((n, from)) = front.recv_from(&mut up) => {
                    sender = Some(from);
                    let _ = back.send(&up[..n]).await;
                }
                Ok(n) = back.recv(&mut down) => {
                    if let Some(sender) = sender {
                        let _ = front.send_to(&down[..n], sender).await;
                    }
                }
            }
        }
    });
    (addr, task)
}

/// The back end goes away and comes back on the same key and port, while the
/// client was given only an address that stops working at the restart: a
/// forwarder on loopback, which the back end does not list. Once the client
/// has made a request it learns the back end's own addresses, and only by
/// dialing one of those can it reach the back end again.
#[tokio::test(flavor = "multi_thread")]
async fn a_client_learns_its_back_ends_address_and_dials_that() {
    let key = NodeKey::generate();
    let paired = key.public();
    let server_key = NodeKey::generate();
    let port = free_port();
    let serve = || {
        Node::builder()
            .secret_key(server_key.clone())
            .relays(Relays::None)
            .port(port)
            .port_mapping(false)
            .local_discovery(false)
            .authorizer(Allowlist::new([paired]))
            .serve(APP, echo())
            .bind()
    };
    let server = serve().await.unwrap();
    let listed = server.addr();
    let Some(&elsewhere) = listed.addrs.iter().find(|a| a.is_ipv4()) else {
        // A host with no interface but loopback: nothing to learn here.
        server.shutdown().await;
        return;
    };
    let (forwarder, forwarding) =
        udp_forwarder(SocketAddr::from((Ipv4Addr::LOCALHOST, port))).await;
    let given = PeerAddr::new(server.id()).with_addr(forwarder);
    assert!(!listed.addrs.contains(&forwarder));

    // On every interface: a socket on loopback reaches nothing else.
    let client_node = Node::builder()
        .secret_key(key)
        .relays(Relays::None)
        .port_mapping(false)
        .local_discovery(false)
        .bind()
        .await
        .unwrap();
    let client = client_node.connect(given.clone(), APP).await.unwrap();
    assert_eq!(client.peer_addr(), Some(given));
    let mut updates = client.peer_addr_updates().unwrap();
    let hi = Value::Text("hi".into());
    assert_eq!(client.call("echo", hi.clone()).await.unwrap(), hi);
    tokio::time::timeout(Duration::from_secs(5), updates.changed())
        .await
        .expect("the back end tells its address")
        .unwrap();
    let learned = client.peer_addr().unwrap();
    assert_eq!(learned.id, server.id());
    assert!(learned.addrs.contains(&elsewhere), "learned {learned:?}");

    server.shutdown().await;
    tokio::time::timeout(Duration::from_secs(5), async {
        while client.path().is_some() {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("a lost connection has no path");
    // From here on, the address the client was given leads nowhere.
    forwarding.abort();
    let server = serve().await.unwrap();
    assert_eq!(client.call("echo", hi.clone()).await.unwrap(), hi);
    let Some(Route::Direct(used)) = client.path().map(|p| p.route) else {
        panic!("no direct path: {:?}", client.path());
    };
    assert!(!used.ip().is_loopback(), "dialed {used}");

    client_node.shutdown().await;
    server.shutdown().await;
}

/// Admits `peer` to everything but address updates.
struct NoUpdates(PeerId);

impl Authorizer for NoUpdates {
    fn authorize<'a>(&'a self, req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>> {
        let admitted = req.peer == self.0 && req.method != ADDR_METHOD;
        Box::pin(async move {
            if admitted {
                Ok(Caller {
                    origin: kuri_link::Origin::Peer(req.peer),
                    claims: Value::Null,
                })
            } else {
                Err(Denied("no".into()))
            }
        })
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_back_end_that_refuses_updates_still_serves() {
    let key = NodeKey::generate();
    let server = Node::builder()
        .relays(Relays::None)
        .bind_addr(loopback())
        .authorizer(NoUpdates(key.public()))
        .serve(APP, echo())
        .bind()
        .await
        .unwrap();
    let given = server.bound_addr();
    let client_node = client_with(key).await;
    let client = client_node.connect(given.clone(), APP).await.unwrap();
    let mut updates = client.peer_addr_updates().unwrap();
    for _ in 0..3 {
        let hi = Value::Text("hi".into());
        assert_eq!(client.call("echo", hi.clone()).await.unwrap(), hi);
    }
    assert!(
        tokio::time::timeout(Duration::from_secs(2), updates.changed())
            .await
            .is_err(),
        "no update came"
    );
    assert_eq!(client.peer_addr(), Some(given));

    client_node.shutdown().await;
    server.shutdown().await;
}

/// Every address a private one, and no relay: from anywhere but that network
/// nothing will ever answer, so waiting iroh's 30 seconds helps nobody.
#[tokio::test(flavor = "multi_thread")]
async fn a_back_end_reachable_only_on_its_own_network_is_given_up_on_soon() {
    let client_node = client_with(NodeKey::generate()).await;
    let elsewhere = PeerAddr::new(NodeKey::generate().public())
        .with_addr("192.168.250.77:47555".parse().unwrap());
    let start = Instant::now();
    let e = client_node.connect(elsewhere, APP).await.unwrap_err();
    let took = start.elapsed();
    assert!(took < Duration::from_secs(8), "took {took:?}");
    assert!(
        e.to_string()
            .contains("only a device on that network can reach it"),
        "{e}"
    );
    client_node.shutdown().await;
}

/// Answers every method it is asked, reserved ones included, with its name.
struct AnswersAnything;

impl Service for AnswersAnything {
    fn call(
        self: Arc<Self>,
        _caller: Caller,
        method: String,
        _args: Value,
    ) -> BoxFuture<'static, Result<Value, AppError>> {
        Box::pin(async move { Ok(Value::Text(method)) })
    }
}

#[tokio::test]
async fn a_method_name_reserved_for_kuri_link_cannot_be_served() {
    let refused = Node::builder()
        .bind_addr(loopback())
        .serve(
            APP,
            echo().unary("kuri-link.mine", |_, args| async move { Ok(args) }),
        )
        .bind()
        .await
        .expect_err("a reserved name is refused");
    assert!(refused.to_string().contains("reserved"), "{refused}");

    // A service that cannot list its methods never sees a reserved one.
    let key = NodeKey::generate();
    let server = Node::builder()
        .relays(Relays::None)
        .bind_addr(loopback())
        .authorizer(Allowlist::new([key.public()]))
        .serve(APP, AnswersAnything)
        .bind()
        .await
        .unwrap();
    let client_node = client_with(key).await;
    let client = client_node.connect(server.bound_addr(), APP).await.unwrap();
    let mine = Value::Text("mine".into());
    assert_eq!(client.call("mine", Value::Null).await.unwrap(), mine);
    for reserved in [ADDR_METHOD, "kuri-link.other"] {
        match client.call(reserved, Value::Null).await {
            Err(CallError::Fault(fault)) => assert_eq!(fault.code, FaultCode::NoSuchMethod),
            other => panic!("{reserved}: {other:?}"),
        }
    }

    client_node.shutdown().await;
    server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn an_address_given_from_outside_is_one_that_can_be_dialed() {
    let with = |addr: &str| {
        Node::builder()
            .relays(Relays::None)
            .bind_addr(loopback())
            .external_addr(addr.parse().unwrap())
            .bind()
    };
    for wrong in ["0.0.0.0:4433", "[::]:4433", "192.0.2.7:0", "224.0.0.1:4433"] {
        assert!(with(wrong).await.is_err(), "{wrong}");
    }
    let node = with("192.0.2.7:4433").await.unwrap();
    let listed = node.addr().addrs;
    assert!(
        listed.contains(&"192.0.2.7:4433".parse().unwrap()),
        "{listed:?}"
    );
    node.shutdown().await;
}
