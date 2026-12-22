//! A web page whose long-term key its browser keeps to itself: the page's
//! node connects as a key of its own, and says whom it speaks for. All of it
//! goes through a relay that carries only paired keys, as a page's does, but
//! for what a relay makes no difference to.

mod common;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use common::{loopback, node, soon, Home, PATIENCE};
use iroh_relay::server::{Access, AccessControl, ClientRequest, Server, ServerConfig};
use kuri_link::{
    AppError, BoxFuture, CallError, ConnectFailure, Duplex, Error, FaultCode, Gateway, Methods,
    Node, NodeKey, PairError, PairedAs, Pairing, PeerAddr, PeerId, PeerSet, Person, Registration,
    RelayUrl, Relays, Role, Scope, SignError, Signer, Statements, StreamError, Value,
    STREAM_DENIED,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

const APP: &str = "echo";
const MINUTE: Duration = Duration::from_secs(60);

/// `whoami`, the caller's key and claims; and `ticks`, a byte ten times a
/// second for as long as the caller listens.
fn methods() -> Methods {
    Methods::new()
        .unary("whoami", |caller, _args| async move {
            let key = caller.peer().map(|peer| Value::Text(peer.to_string()));
            Ok(Value::Array(vec![
                key.unwrap_or(Value::Null),
                caller.claims,
            ]))
        })
        .duplex("ticks", |_caller, _args, mut io| async move {
            loop {
                let sent = io.send.write_all(b".").await;
                sent.map_err(|e| AppError::Failed(e.to_string()))?;
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
        })
}

/// A relay that carries `own` keys, whom the phones' pairing allows, and a key
/// that speaks for one of these. It keeps every other key that asked with a
/// token.
#[derive(Clone)]
struct Carried {
    own: Vec<PeerId>,
    phones: Pairing,
    statements: Statements,
    speaking: Arc<Mutex<Vec<PeerId>>>,
}

impl std::fmt::Debug for Carried {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Carried")
    }
}

impl AccessControl for Carried {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let key = PeerId::from_bytes(request.endpoint_id().as_bytes()).unwrap();
        if self.own.contains(&key) || self.phones.relays(&key, None) {
            return Access::Allow;
        }
        let Some(token) = request.auth_token() else {
            return Access::Deny { reason: None };
        };
        self.speaking.lock().unwrap().push(key);
        let paired = |identity: &PeerId| self.phones.peers().relays(identity, None);
        match self.statements.carried(&key, &token, paired) {
            Ok(_) => Access::Allow,
            Err(e) => Access::Deny {
                reason: Some(e.to_string()),
            },
        }
    }
}

impl Carried {
    fn asked(&self) -> Vec<PeerId> {
        self.speaking.lock().unwrap().clone()
    }
}

async fn relay(access: Carried) -> (Server, RelayUrl) {
    let mut config = ServerConfig::default();
    let mut relay = iroh_relay::server::RelayConfig::new(loopback());
    relay.access = Arc::new(access);
    config.relay = Some(relay);
    let server = Server::spawn(config).await.expect("the relay runs");
    let url = format!("http://{}", server.http_addr().unwrap());
    (server, url.parse().unwrap())
}

/// A web page, just loaded: `key` is what its browser keeps.
async fn page(key: &NodeKey, statements: Duration) -> Node {
    Node::builder()
        .identity(key.clone())
        .statement_time(statements)
        .bind_addr(loopback())
        .bind()
        .await
        .expect("binds")
}

/// Why there is no connection.
fn failure<T>(connected: Result<T, Error>) -> ConnectFailure {
    match connected.map(drop) {
        Err(Error::Connect { failure, .. }) => failure,
        other => panic!("not about connecting: {other:?}"),
    }
}

/// How the other end ends `io`, of which more may come before that.
async fn ending(io: &mut Duplex) -> StreamError {
    let rest = &mut Vec::new();
    let ended = soon("ending", io.recv.read_to_end(rest)).await;
    let e = ended.expect_err("cut off, not over");
    StreamError::of(&e).unwrap_or_else(|| panic!("not the other end's doing: {e:?}"))
}

/// What a stream ends with whose caller may no longer have it.
const CUT: StreamError = StreamError::Reset(STREAM_DENIED);

fn denied<T>(result: Result<T, CallError>) -> bool {
    matches!(result, Err(CallError::Fault(fault)) if fault.code == FaultCode::Denied)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_page_whose_key_only_signs_pairs_calls_and_is_out_once_unpaired() {
    // A gateway that serves its own relay, and a back end behind it.
    let (home_key, camera_key) = (NodeKey::generate(), NodeKey::generate());
    let phones = Pairing::new(PeerSet::new());
    let carried = Carried {
        own: vec![home_key.public(), camera_key.public()],
        phones: phones.clone(),
        statements: Statements::new(home_key.public()),
        speaking: Arc::default(),
    };
    let (server, url) = relay(carried.clone()).await;
    let gateway = Gateway::new(PeerSet::new());
    let home = Node::builder()
        .secret_key(home_key)
        .relays(Relays::Custom(vec![url.clone()]))
        .bind_addr(loopback())
        .pairing(phones.clone())
        .gateway(gateway.clone())
        .bind()
        .await
        .unwrap();
    let home_addr = PeerAddr::new(home.id()).with_relay(url.clone());
    let camera = Node::builder()
        .secret_key(camera_key)
        .relays(Relays::Custom(vec![url.clone()]))
        .bind_addr(loopback())
        .serve(APP, methods())
        .behind_gateway(home_addr.clone())
        .bind()
        .await
        .unwrap();
    camera
        .pair_gateway(&gateway.pairing().issue(home_addr.clone(), MINUTE))
        .await
        .unwrap();
    let mut registration = camera.registration().unwrap();
    let registered = registration.wait_for(|r| *r == Registration::Registered);
    tokio::time::timeout(PATIENCE, registered)
        .await
        .expect("registers")
        .expect("runs");

    // The page pairs the key it signs with, by a ticket for a browser.
    let key = NodeKey::generate();
    let first = page(&key, Duration::from_secs(6)).await;
    assert_eq!(first.id(), key.public());
    assert_eq!(first.addr(), PeerAddr::new(key.public()));
    let ana = PairedAs::device(Role::Page, Some(Person::new("ana").unwrap()));
    let scope = Scope::only([format!("{APP}/whoami"), format!("{APP}/ticks")]).unwrap();
    let ticket = phones.issue_with_key_as(home_addr.clone(), MINUTE, scope, ana.clone());
    let paired_with = first.pair(&ticket).await.expect("pairs");
    assert_eq!(phones.peers().paired_as(&key.public()), Some(ana.clone()));
    assert!(carried.asked().is_empty(), "the ticket's own key did it");

    // To the back end behind the gateway its requests are the paired key's,
    // with whose it is and within its scope.
    let me = Value::Array(vec![Value::Text(key.public().to_string()), ana.claims()]);
    let client = first.connect(paired_with.clone(), APP).await.unwrap();
    assert_eq!(client.call("whoami", Value::Null).await.unwrap(), me);
    assert!(denied(client.call("other", Value::Null).await));
    // An app that the home does not have is not one that is out of reach.
    let missing = first.connect(paired_with.clone(), "not-registered").await;
    assert_eq!(failure(missing), ConnectFailure::NotServed);

    // A stream outlives the statement its connection was opened with, twice
    // over: the page signs others beside it.
    let mut ticks = client.open("ticks", Value::Null).await.unwrap();
    let mut some = vec![0; 130];
    tokio::time::timeout(PATIENCE, ticks.recv.read_exact(&mut some))
        .await
        .expect("in time")
        .expect("the stream runs on");
    assert_eq!(client.call("whoami", Value::Null).await.unwrap(), me);

    // Loaded again, it connects as another key, and is still the same device.
    let before = carried.asked();
    assert!(!before.is_empty());
    let second = page(&key, Duration::from_secs(6)).await;
    let again = second.connect(paired_with.clone(), APP).await.unwrap();
    assert_eq!(again.call("whoami", Value::Null).await.unwrap(), me);
    let since = carried.asked();
    assert!(since.iter().any(|transport| !before.contains(transport)));
    assert!(!since.contains(&key.public()), "never as its own");

    // Unpaired, it is out: its stream ends at once, its next request on either
    // connection is refused, and so is it at the relay, which says why.
    phones.peers().remove(&key.public()).unwrap();
    assert_eq!(ending(&mut ticks).await, CUT);
    assert!(denied(client.call("whoami", Value::Null).await));
    assert!(denied(again.call("whoami", Value::Null).await));
    let third = page(&key, Duration::from_secs(6)).await;
    let refused = tokio::time::timeout(PATIENCE, third.connect(paired_with, APP)).await;
    match refused.expect("without running out of time") {
        Err(Error::Refused { fault, .. }) => assert_eq!(fault.code, FaultCode::Denied),
        other => panic!("it was let in, or not told: {other:?}"),
    }

    drop(ticks);
    for node in [first, second, third, camera, home] {
        node.shutdown().await;
    }
    let _ = server.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_only_signs_neither_serves_nor_pairs_the_key_it_connects_as() {
    let signs = || Node::builder().identity(NodeKey::generate());
    for builder in [
        signs().serve(APP, methods()),
        signs().pairing(Pairing::new(PeerSet::new())),
        signs().gateway(Gateway::new(PeerSet::new())),
        signs().behind_gateway(PeerAddr::new(NodeKey::generate().public())),
        signs().secret_key(NodeKey::generate()),
        signs().relays(Relays::Custom(vec!["http://setup.example"
            .parse()
            .unwrap()])),
        signs().port(0),
        signs().port_mapping(true),
        signs().local_discovery(true),
    ] {
        assert!(matches!(builder.bind().await, Err(Error::Bind(_))));
    }

    // An ordinary ticket pairs the key that a device connects as.
    let phones = Pairing::new(PeerSet::new());
    let home = Node::builder()
        .bind_addr(loopback())
        .pairing(phones.clone())
        .bind()
        .await
        .unwrap();
    let page = signs().bind_addr(loopback()).bind().await.unwrap();
    let ticket = phones.issue(home.bound_addr(), MINUTE);
    assert!(matches!(
        page.pair(&ticket).await,
        Err(PairError::NoTemporaryKey)
    ));
    assert!(phones.peers().is_empty());
    // It was not spent on that.
    let device = Node::builder().bind_addr(loopback()).bind().await.unwrap();
    device.pair(&ticket).await.expect("still good");

    for node in [page, device, home] {
        node.shutdown().await;
    }
}

/// Follows `ticks` until it ends, then tells whose it was and why.
fn told_of(left: mpsc::UnboundedSender<(PeerId, StreamError)>) -> Methods {
    Methods::new().duplex("ticks", move |caller, _args, mut io| {
        let left = left.clone();
        async move {
            let e = loop {
                match io.send.write_all(b".").await {
                    Ok(()) => tokio::time::sleep(Duration::from_millis(50)).await,
                    Err(e) => break e,
                }
            };
            let who = caller.peer().expect("a device's");
            let why = StreamError::of(&e).expect("the other end's doing");
            let _ = left.send((who, why));
            Ok(())
        }
    })
}

/// When what is paired changes, the home asks again about every stream that is
/// open: about a page's by the key it paired, not by the one it connected as,
/// which nothing is paired with. So it does behind a gateway and by itself.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_keeps_or_loses_its_open_streams_by_the_key_it_speaks_for() {
    let changes: [fn(&PeerSet, &PeerId); 2] = [
        |devices, key| assert!(devices.remove(key).unwrap()),
        |devices, key| {
            let without = Scope::only(["another-app"]).unwrap();
            assert!(devices.rescope(*key, without).unwrap());
        },
    ];
    for behind_a_gateway in [true, false] {
        for change in changes {
            let (tell, mut left) = mpsc::unbounded_channel();
            let (home, back_end) = if behind_a_gateway {
                let home = Home::new().await;
                let back_end = home.back_end(APP, told_of(tell)).await;
                (home, Some(back_end))
            } else {
                let serves = |node: kuri_link::NodeBuilder| node.serve(APP, told_of(tell));
                (Home::with(PeerSet::new(), serves).await, None)
            };
            let devices = home.phones.peers();
            let mut pages = Vec::new();
            for name in ["ana", "bo"] {
                let page = page(&NodeKey::generate(), 10 * MINUTE).await;
                let of = PairedAs::device(Role::Page, Some(Person::new(name).unwrap()));
                let at = home.node.bound_addr();
                let ticket = home.phones.issue_with_key_as(at, MINUTE, Scope::all(), of);
                let at = page.pair(&ticket).await.expect("pairs");
                let client = page.connect(at, APP).await.expect("connects");
                let ticks = client.open("ticks", Value::Null).await.expect("opens");
                pages.push((page, client, ticks));
            }
            let [(ana, _, anas), (bo, bos_client, bos)] = &mut pages[..] else {
                unreachable!("two pages");
            };

            change(devices, &bo.id());
            assert_eq!(ending(bos).await, CUT);
            let (who, why) = soon("the method", left.recv()).await.unwrap();
            assert_eq!((who, why), (bo.id(), StreamError::Stopped(STREAM_DENIED)));
            assert!(denied(bos_client.open("ticks", Value::Null).await));

            // The other page was asked about as well, and may stay.
            let mut some = [0; 40];
            let more = soon("more", anas.recv.read_exact(&mut some)).await;
            more.expect("the stream runs on");
            assert!(devices.contains(&ana.id()) && left.try_recv().is_err());

            for (page, client, ticks) in pages {
                drop((client, ticks));
                page.shutdown().await;
            }
            if let Some(back_end) = back_end {
                back_end.shutdown().await;
            }
            home.node.shutdown().await;
        }
    }
}

/// A page says again whom it speaks for beside its streams, and is not kept
/// waiting when it has as many of them open as it may.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_goes_on_speaking_when_its_streams_take_every_place() {
    let (tell, mut left) = mpsc::unbounded_channel();
    let one = |node: kuri_link::NodeBuilder| node.max_streams(1).serve(APP, told_of(tell));
    let home = Home::with(PeerSet::new(), one).await;
    let key = NodeKey::generate();
    home.phones.peers().insert(key.public()).unwrap();
    let page = page(&key, Duration::from_secs(2)).await;
    let at = home.node.bound_addr();
    let client = page.connect(at, APP).await.expect("connects");
    let mut ticks = client.open("ticks", Value::Null).await.expect("opens");
    let next = {
        let client = client.clone();
        tokio::spawn(async move { client.open("ticks", Value::Null).await })
    };

    // Longer than two statements hold.
    tokio::time::sleep(Duration::from_secs(5)).await;
    assert!(!next.is_finished(), "it waits for the first to end");
    let mut some = [0; 60];
    let more = soon("more", ticks.recv.read_exact(&mut some)).await;
    more.expect("the stream runs on");
    assert!(left.try_recv().is_err());
    ticks.reset(17);
    let next = soon("the next stream", next).await.expect("runs");
    next.expect("opens on the same connection");

    page.shutdown().await;
    home.node.shutdown().await;
}

/// Signs as `key`, and counts how often.
#[derive(Clone)]
struct Counting {
    key: NodeKey,
    signed: Arc<AtomicUsize>,
}

impl Signer for Counting {
    fn id(&self) -> PeerId {
        self.key.public()
    }

    fn sign<'a>(&'a self, message: &'a [u8]) -> BoxFuture<'a, Result<[u8; 64], SignError>> {
        self.signed.fetch_add(1, Ordering::Relaxed);
        Signer::sign(&self.key, message)
    }
}

/// Whoever has the home's address can answer that it does not serve the app,
/// without having proven the home's key. A page then has not said whom it
/// speaks for, and thinks no worse of the home for it.
#[tokio::test(flavor = "multi_thread")]
async fn a_page_told_that_an_app_is_not_served_has_said_nothing_yet() {
    let home = Home::new().await;
    let camera = home.back_end(APP, methods()).await;
    let (key, signed) = (NodeKey::generate(), Arc::new(AtomicUsize::new(0)));
    home.phones.peers().insert(key.public()).unwrap();
    let signer = Counting {
        key,
        signed: signed.clone(),
    };
    let page = || async { node().identity(signer.clone()).bind().await.expect("binds") };

    // At another node, where the home was.
    let another = node().serve(APP, methods()).bind().await.expect("binds");
    let mut moved = PeerAddr::new(home.node.id());
    for socket in &another.bound_addr().addrs {
        moved = moved.with_addr(*socket);
    }
    let stray = page().await;
    let missing = stray.connect(moved.clone(), "not-registered").await;
    assert_eq!(failure(missing), ConnectFailure::NotServed);
    let imposter = stray.connect(moved, APP).await;
    assert_eq!(failure(imposter), ConnectFailure::Unreached);

    // At the home itself.
    let page = page().await;
    let at = home.node.bound_addr();
    let missing = page.connect(at.clone(), "not-registered").await;
    assert_eq!(failure(missing), ConnectFailure::NotServed);
    assert_eq!(signed.load(Ordering::Relaxed), 0);
    let client = page.connect(at.clone(), APP).await.expect("connects");
    client.call("whoami", Value::Null).await.expect("paired");
    assert_eq!(signed.load(Ordering::Relaxed), 1, "to the home alone");

    // The other node pairs with no one, and says the same at that door. It was
    // not shown the ticket.
    let ticket = home.phones.issue_with_key(at, MINUTE);
    let mut astray = ticket.clone();
    astray.addr = another.bound_addr();
    match page.pair(&astray).await {
        Err(PairError::Connect(e)) => {
            assert_eq!(failure::<()>(Err(e)), ConnectFailure::NotServed);
        }
        other => panic!("not about connecting: {other:?}"),
    }
    page.pair(&ticket).await.expect("still good");

    for node in [page, stray, another, camera, home.node] {
        node.shutdown().await;
    }
}
