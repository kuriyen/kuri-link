//! Pairing a device that reaches the gateway only through a relay, as a web
//! page does. The relay here carries only whom the gateway's pairing allows,
//! as a home's relay that asks its gateway does: the gateway, the devices
//! paired with it, and the temporary key of a browser ticket still live.

use std::net::{Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh_relay::server::{Access, AccessControl, ClientRequest};
use kuri_link::{
    CallError, ConnectFailure, Error, FaultCode, Gateway, Methods, Node, NodeKey, Pairing,
    PeerAddr, PeerId, PeerSet, Person, Registration, RelayUrl, Relays, Scope, Value, PAIR_APP,
    PAIR_KEY_METHOD,
};

const APP: &str = "echo";
const MINUTE: Duration = Duration::from_secs(60);
const PATIENCE: Duration = Duration::from_secs(40);

fn loopback() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

fn echo(name: &'static str) -> Methods {
    Methods::new().unary("echo", move |_caller, args| async move {
        Ok(Value::Array(vec![Value::Text(name.into()), args]))
    })
}

/// Whom the relay carries: the phones' pairing decides, plus a fixed list.
#[derive(Debug, Clone)]
struct Carried {
    phones: Arc<Mutex<Option<PhonesView>>>,
    also: Arc<Mutex<Vec<PeerId>>>,
}

#[derive(Clone)]
struct PhonesView(Pairing);

impl std::fmt::Debug for PhonesView {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("PhonesView")
    }
}

impl Carried {
    fn admits(&self, key: &PeerId) -> bool {
        let phones = self.phones.lock().unwrap().clone();
        self.also.lock().unwrap().contains(key)
            || phones.is_some_and(|PhonesView(p)| p.peers().contains(key) || p.carries(key))
    }
}

impl AccessControl for Carried {
    async fn on_connect(&self, request: &ClientRequest) -> Access {
        let key = PeerId::from_bytes(request.endpoint_id().as_bytes()).unwrap();
        if self.admits(&key) {
            Access::Allow
        } else {
            Access::Deny { reason: None }
        }
    }
}

async fn relayed(key: NodeKey, url: &RelayUrl) -> Node {
    Node::builder()
        .secret_key(key)
        .relays(Relays::Custom(vec![url.clone()]))
        .bind_addr(loopback())
        .bind()
        .await
        .expect("binds")
}

/// Calls `echo` on `app` at `addr` as `node`, connecting afresh.
async fn echo_at(node: &Node, addr: &PeerAddr, app: &str) -> Result<Value, CallError> {
    let client = node.connect(addr.clone(), app).await.expect("connects");
    client.call("echo", Value::Text("hi".into())).await
}

fn denied(result: Result<Value, CallError>) -> bool {
    matches!(result, Err(CallError::Fault(fault)) if fault.code == FaultCode::Denied)
}

async fn settles(node: &Node) {
    let mut registration = node.registration().expect("behind a gateway");
    tokio::time::timeout(
        PATIENCE,
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("registers")
    .expect("runs");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_browser_pairs_through_the_relay_and_its_temporary_key_reaches_nothing() {
    let carried = Carried {
        phones: Arc::default(),
        also: Arc::default(),
    };
    let mut config = iroh_relay::server::ServerConfig::default();
    let mut relay_config = iroh_relay::server::RelayConfig::new(loopback());
    relay_config.access = Arc::new(carried.clone());
    config.relay = Some(relay_config);
    let relay = iroh_relay::server::Server::spawn(config)
        .await
        .expect("the relay runs");
    let url: RelayUrl = format!("http://{}", relay.http_addr().unwrap())
        .parse()
        .unwrap();

    // The gateway, a back end behind it serving `echo`, and elsewhere a
    // device that serves `echo` to a key it paired with on its own.
    let phones = Pairing::new(PeerSet::new());
    *carried.phones.lock().unwrap() = Some(PhonesView(phones.clone()));
    let gateway = Gateway::new(PeerSet::new());
    let home_key = NodeKey::generate();
    let camera_key = NodeKey::generate();
    let elsewhere_key = NodeKey::generate();
    carried.also.lock().unwrap().extend([
        home_key.public(),
        camera_key.public(),
        elsewhere_key.public(),
    ]);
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
        .serve(APP, echo("camera"))
        .behind_gateway(home_addr.clone())
        .bind()
        .await
        .unwrap();
    camera
        .pair_gateway(&gateway.pairing().issue(home_addr.clone(), MINUTE))
        .await
        .unwrap();
    settles(&camera).await;
    let elsewhere = Node::builder()
        .secret_key(elsewhere_key)
        .relays(Relays::Custom(vec![url.clone()]))
        .bind_addr(loopback())
        .pairing(Pairing::new(PeerSet::new()))
        .serve(APP, echo("elsewhere"))
        .bind()
        .await
        .unwrap();
    let elsewhere_addr = PeerAddr::new(elsewhere.id()).with_relay(url.clone());

    let ticket = phones.issue_with_key(home_addr.clone(), MINUTE);
    let temporary = ticket.key.clone().unwrap();
    assert!(carried.admits(&temporary.public()), "carried while live");

    // Connected as the temporary key, it is refused everywhere but at
    // `pair-key`: by the gateway's forwarded app, and by another device.
    let intruder = relayed(temporary.clone(), &url).await;
    assert!(denied(echo_at(&intruder, &home_addr, APP).await));
    assert!(denied(echo_at(&intruder, &elsewhere_addr, APP).await));

    // The browser pairs its own key, through the relay. Its own node only
    // signs: `pair` goes through a node bound to the temporary key. So it
    // has no relay of its own here, and is not refused by the relay first
    // and left waiting on a reconnect, as a node that connects before it is
    // paired would be.
    let key = NodeKey::generate();
    assert!(!carried.admits(&key.public()), "not before it pairs");
    let signer = Node::builder()
        .secret_key(key.clone())
        .relays(Relays::None)
        .bind_addr(loopback())
        .bind()
        .await
        .unwrap();
    signer.pair(&ticket).await.expect("pairs through the relay");
    signer.shutdown().await;
    assert!(phones.peers().contains(&key.public()));
    assert!(!phones.peers().contains(&temporary.public()));
    assert!(carried.admits(&key.public()), "carried once paired");
    assert!(!carried.admits(&temporary.public()), "void once redeemed");

    // Once paired, it reaches the back end through the relay.
    let browser = relayed(key, &url).await;
    let reply = echo_at(&browser, &home_addr, APP).await.unwrap();
    assert_eq!(
        reply,
        Value::Array(vec!["camera".into(), "hi".into()]),
        "forwarded to the back end"
    );
    // Through a relay too, an app the home does not have is not a home that
    // is off.
    let missing = browser.connect(home_addr.clone(), "not-registered").await;
    assert!(
        matches!(
            missing.map(drop),
            Err(Error::Connect {
                failure: ConnectFailure::NotServed,
                ..
            })
        ),
        "the gateway answered"
    );

    // The temporary key still holds its relay connection, as a relay asks
    // only on connect, and is refused everywhere, the pairing door included.
    assert!(denied(echo_at(&intruder, &home_addr, APP).await));
    assert!(denied(echo_at(&intruder, &elsewhere_addr, APP).await));
    let door = intruder
        .connect(home_addr.clone(), PAIR_APP)
        .await
        .unwrap()
        .with_credential(ticket.token.as_bytes().to_vec());
    assert!(denied(door.call(PAIR_KEY_METHOD, Value::Null).await));

    // A ticket with a scope and a person pairs its browser within the one
    // and as the other's, by `pair-key` too, and its temporary key is not
    // paired.
    let only_echo = Scope::only([format!("{APP}/echo")]).unwrap();
    let ana = Person::new("ana").unwrap();
    let scoped = phones.issue_with_key_for(
        home_addr.clone(),
        MINUTE,
        only_echo.clone(),
        Some(ana.clone()),
    );
    let scoped_temporary = scoped.key.clone().unwrap();
    let narrow_key = NodeKey::generate();
    let signer = Node::builder()
        .secret_key(narrow_key.clone())
        .relays(Relays::None)
        .bind_addr(loopback())
        .bind()
        .await
        .unwrap();
    signer.pair(&scoped).await.expect("pairs within its scope");
    signer.shutdown().await;
    assert_eq!(phones.peers().scope(&narrow_key.public()), Some(only_echo));
    assert_eq!(phones.peers().person(&narrow_key.public()), Some(ana));
    assert!(!phones.peers().contains(&scoped_temporary.public()));
    let narrow = relayed(narrow_key, &url).await;
    assert!(echo_at(&narrow, &home_addr, APP).await.is_ok(), "in scope");
    let client = narrow.connect(home_addr.clone(), APP).await.unwrap();
    assert!(
        denied(client.call("other", Value::Null).await),
        "out of scope"
    );

    for node in [intruder, browser, narrow, elsewhere, camera, home] {
        node.shutdown().await;
    }
    let _ = relay.shutdown().await;
}

/// A relay says nothing of a peer that is not there, so the device waits until
/// it gives up. A home that is there says at once that it has no such app.
#[tokio::test(flavor = "multi_thread")]
async fn a_home_that_is_off_is_not_one_without_the_app_through_the_relay_either() {
    let mut config = iroh_relay::server::ServerConfig::default();
    config.relay = Some(iroh_relay::server::RelayConfig::new(loopback()));
    let relay = iroh_relay::server::Server::spawn(config).await.unwrap();
    let url: RelayUrl = format!("http://{}", relay.http_addr().unwrap())
        .parse()
        .unwrap();
    let home = Node::builder()
        .relays(Relays::Custom(vec![url.clone()]))
        .bind_addr(loopback())
        .pairing(Pairing::new(PeerSet::new()))
        .serve("another-app", echo("home"))
        .bind()
        .await
        .unwrap();
    let home_addr = PeerAddr::new(home.id()).with_relay(url.clone());
    let browser = relayed(NodeKey::generate(), &url).await;
    let dial = || async {
        let dialed = tokio::time::timeout(PATIENCE, browser.connect(home_addr.clone(), APP));
        match dialed.await.expect("an answer, or none for too long") {
            Err(Error::Connect { failure, .. }) => failure,
            other => panic!("not about connecting: {:?}", other.map(drop)),
        }
    };
    assert_eq!(dial().await, ConnectFailure::NotServed);
    home.shutdown().await;
    assert_eq!(dial().await, ConnectFailure::Unreached);

    browser.shutdown().await;
    let _ = relay.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_ticket_without_its_temporary_key_cannot_pair_through_the_relay() {
    let carried = Carried {
        phones: Arc::default(),
        also: Arc::default(),
    };
    let mut config = iroh_relay::server::ServerConfig::default();
    let mut relay_config = iroh_relay::server::RelayConfig::new(loopback());
    relay_config.access = Arc::new(carried.clone());
    config.relay = Some(relay_config);
    let relay = iroh_relay::server::Server::spawn(config).await.unwrap();
    let url: RelayUrl = format!("http://{}", relay.http_addr().unwrap())
        .parse()
        .unwrap();
    let phones = Pairing::new(PeerSet::new());
    *carried.phones.lock().unwrap() = Some(PhonesView(phones.clone()));
    let home_key = NodeKey::generate();
    carried.also.lock().unwrap().push(home_key.public());
    let home = Node::builder()
        .secret_key(home_key)
        .relays(Relays::Custom(vec![url.clone()]))
        .bind_addr(loopback())
        .pairing(phones.clone())
        .serve(APP, echo("home"))
        .bind()
        .await
        .unwrap();
    let home_addr = PeerAddr::new(home.id()).with_relay(url.clone());

    // As a reader before the temporary key sees a browser ticket: the
    // relay does not carry its own, unpaired key, so it never gets there.
    let mut ticket = phones.issue_with_key(home_addr, MINUTE);
    ticket.key = None;
    let browser = relayed(NodeKey::generate(), &url).await;
    let attempt = tokio::time::timeout(Duration::from_secs(20), browser.pair(&ticket)).await;
    assert!(
        !matches!(attempt, Ok(Ok(_))),
        "an unpaired key is not carried"
    );
    assert!(!phones.peers().contains(&browser.id()));

    browser.shutdown().await;
    home.shutdown().await;
    let _ = relay.shutdown().await;
}
