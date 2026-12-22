//! What a node makes its connections on.
//!
//! Most nodes have one endpoint, whose key is the node's own. A node whose
//! identity only signs (see [`Signer`]) has none with that key. For each back
//! end it connects to it makes an endpoint with a key of its own, a *transport
//! key*, and says on each connection that this key speaks for its identity
//! (see [`crate::speak`]).
//!
//! **A transport key is never written down**: not to a file or a page's
//! storage, not to a log, and nothing public returns one. It lives in the
//! memory of the endpoint made with it and goes with it, so a page that
//! reloads has another. A test below holds the crate to that for what it logs
//! and shows, and `examples/web/harness.mjs` for a page in a real browser.
//!
//! An endpoint shows its relays a statement too, as a token, and can only show
//! the one it was made with. So once it is on no relay and that statement will
//! not get it on one again, because it has ended or the relay refused it, the
//! next connection is made on a new endpoint. The old one stays until the
//! connections made on it have ended, so nothing in flight breaks.

use std::collections::{BTreeSet, HashMap};
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use iroh::endpoint::{presets, ConnectOptions, Connection, PortmapperConfig, RelayStatus};
use iroh::{Endpoint, RelayConfig, RelayMap, RelayMode, SecretKey, Watcher};
use tokio::sync::watch;

use crate::addr::{NodeKey, PeerAddr, PeerId, RelayUrl};
use crate::hooks::Waker;
use crate::node::{dial, lock, now, since, unless_silent, ConnectFailure, Error};
use crate::rt::{Instant, SystemTime};
use crate::signer::Signer;
use crate::speak::{Unsaid, Voice};
use crate::statement::{NotTaken, CARRIES};
use crate::wire::{Fault, FaultCode};
use crate::BoxFuture;

/// What a node makes its connections on.
#[derive(Clone)]
pub(crate) enum Transport {
    /// Its one endpoint, whose key is the node's.
    Own(Endpoint),
    /// Endpoints whose keys speak for the node's.
    Speaking(Arc<Speaking>),
}

impl Transport {
    /// The key of the node, whichever key its connections are made with.
    pub(crate) fn id(&self) -> PeerId {
        match self {
            Transport::Own(endpoint) => PeerId::from_iroh(endpoint.id()),
            Transport::Speaking(speaking) => speaking.voice.signer().id(),
        }
    }

    /// What signs as the node.
    pub(crate) fn signer(&self) -> Arc<dyn Signer> {
        match self {
            Transport::Own(endpoint) => Arc::new(NodeKey::from_iroh(endpoint.secret_key().clone())),
            Transport::Speaking(speaking) => speaking.voice.signer().clone(),
        }
    }

    /// The endpoint whose key is the node's, if there is one: only that one
    /// has an address that peers can dial.
    pub(crate) fn own(&self) -> Option<&Endpoint> {
        match self {
            Transport::Own(endpoint) => Some(endpoint),
            Transport::Speaking(_) => None,
        }
    }

    /// Connects to `app` at `addr` as this node.
    pub(crate) async fn dial(
        &self,
        addr: &PeerAddr,
        app: &str,
        waker: Option<&dyn Waker>,
    ) -> Result<Connection, Error> {
        match self {
            Transport::Own(endpoint) => {
                dial(endpoint, addr, app, waker, ConnectOptions::new()).await
            }
            Transport::Speaking(speaking) => speaking.dial(addr, app, waker).await,
        }
    }

    pub(crate) async fn network_change(&self) {
        match self {
            Transport::Own(endpoint) => endpoint.network_change().await,
            Transport::Speaking(speaking) => speaking.network_change().await,
        }
    }

    /// Finishes once the node has closed.
    pub(crate) fn closed(&self) -> BoxFuture<'static, ()> {
        match self {
            Transport::Own(endpoint) => Box::pin(endpoint.closed()),
            Transport::Speaking(speaking) => {
                let mut closed = speaking.closed.subscribe();
                Box::pin(async move {
                    // It fails only once the node is gone.
                    let _ = closed.wait_for(|closed| *closed).await;
                })
            }
        }
    }

    pub(crate) async fn close(&self) {
        match self {
            Transport::Own(endpoint) => endpoint.close().await,
            Transport::Speaking(speaking) => speaking.close().await,
        }
    }
}

impl std::fmt::Debug for Transport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let kind = match self {
            Transport::Own(_) => "Own",
            Transport::Speaking(_) => "Speaking",
        };
        f.debug_tuple(kind).field(&self.id()).finish()
    }
}

/// The endpoints of a node whose identity only signs, one for each back end it
/// connects to: the statement a relay is shown names the one back end whose
/// relay it is, and no two back ends can tell by the transport key that they
/// serve the same device.
pub(crate) struct Speaking {
    voice: Arc<Voice>,
    bind: Option<SocketAddr>,
    max_frame: usize,
    /// The endpoint that the next connection to a back end is made on.
    current: Mutex<HashMap<PeerId, Arc<Carrier>>>,
    /// Those of no more use, which connections made before still run on.
    leaving: Mutex<Vec<Arc<Carrier>>>,
    /// Held while an endpoint is made, so that connections which find the
    /// last one of no more use make one between them.
    making: tokio::sync::Mutex<()>,
    closed: watch::Sender<bool>,
}

/// An endpoint with a key of its own, and a statement for that key to the back
/// end whose relays it uses.
struct Carrier {
    endpoint: Endpoint,
    relays: BTreeSet<RelayUrl>,
    /// When that statement was signed.
    signed: (Instant, SystemTime),
    /// A connection could not be made on it.
    failed: AtomicBool,
    /// Each connection on it, and each one being made, holds a receiver.
    users: watch::Sender<()>,
}

impl Carrier {
    /// Whether to make the next connection to `addr` on it. How old its
    /// statement is does not matter while it is on a relay, which asks only
    /// when a device connects to it.
    fn is_of_use(&self, addr: &PeerAddr) -> bool {
        if self.endpoint.is_closed() || !addr.relays.is_subset(&self.relays) {
            return false;
        }
        let relays = self.endpoint.home_relay_status().get();
        self.relays.is_empty()
            || relays.iter().any(RelayStatus::is_connected)
            || (!self.failed.load(Ordering::Relaxed)
                && refusal(&relays).is_none()
                && since(self.signed, now()) < CARRIES)
    }
}

impl Speaking {
    /// For a node that `signer` signs for, with statements that hold for
    /// `lasts` on a connection.
    pub(crate) fn new(
        signer: Arc<dyn Signer>,
        lasts: Duration,
        bind: Option<SocketAddr>,
        max_frame: usize,
    ) -> Speaking {
        Speaking {
            voice: Arc::new(Voice::new(signer, lasts)),
            bind,
            max_frame,
            current: Mutex::default(),
            leaving: Mutex::default(),
            making: tokio::sync::Mutex::new(()),
            closed: watch::Sender::new(false),
        }
    }

    /// The endpoint to make the next connection to `addr` on: the one in use,
    /// or a new one, with a new key and statement.
    async fn carrier(self: &Arc<Self>, addr: &PeerAddr) -> Result<Arc<Carrier>, Error> {
        let _making = self.making.lock().await;
        if *self.closed.borrow() {
            return Err(Error::Bind("the node was shut down".into()));
        }
        let current = lock(&self.current).get(&addr.id).cloned();
        if let Some(carrier) = current.filter(|carrier| carrier.is_of_use(addr)) {
            return Ok(carrier);
        }
        let made = Arc::new(self.make(addr).await?);
        tracing::debug!(
            back_end = %addr.id.fmt_short(),
            transport = %PeerId::from_iroh(made.endpoint.id()).fmt_short(),
            "connecting with a new transport key"
        );
        let old = lock(&self.current).insert(addr.id, made.clone());
        if let Some(old) = old {
            self.leave(old);
        }
        Ok(made)
    }

    async fn make(&self, addr: &PeerAddr) -> Result<Carrier, Error> {
        let key = SecretKey::generate();
        let signed = now();
        let relay_mode = if addr.relays.is_empty() {
            RelayMode::Disabled
        } else {
            let transport = PeerId::from_iroh(key.public());
            let token = self.voice.relay_token(&addr.id, &transport).await;
            let token = token.map_err(|e| Error::Bind(e.to_string()))?;
            RelayMode::Custom(RelayMap::from_iter(addr.relays.iter().map(|url| {
                RelayConfig::from(url.to_iroh()).with_auth_token(token.clone())
            })))
        };
        #[allow(unused_mut, reason = "a browser changes nothing more")]
        let mut builder = Endpoint::builder(presets::Minimal)
            .portmapper_config(PortmapperConfig::Disabled)
            .secret_key(key)
            .relay_mode(relay_mode);
        // As for a node with a key of its own; see relay_tls.
        #[cfg(target_os = "fuchsia")]
        {
            let urls: Vec<iroh::RelayUrl> = addr.relays.iter().map(RelayUrl::to_iroh).collect();
            builder = builder.ca_tls_config(crate::relay_tls::ca_tls_config(&urls));
        }
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        if let Some(socket) = self.bind {
            builder = builder
                .clear_ip_transports()
                .bind_addr(socket)
                .map_err(|e| Error::Bind(e.to_string()))?;
        }
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        if self.bind.is_some() {
            return Err(Error::Bind("a browser binds no socket".into()));
        }
        let endpoint = builder.bind().await;
        Ok(Carrier {
            endpoint: endpoint.map_err(|e| Error::Bind(e.to_string()))?,
            relays: addr.relays.clone(),
            signed,
            failed: AtomicBool::new(false),
            users: watch::Sender::new(()),
        })
    }

    /// Closes `old` once the connections on it have ended.
    fn leave(self: &Arc<Self>, old: Arc<Carrier>) {
        lock(&self.leaving).push(old.clone());
        let this = Arc::downgrade(self);
        n0_future::task::spawn(async move {
            old.users.closed().await;
            old.endpoint.close().await;
            if let Some(this) = this.upgrade() {
                lock(&this.leaving).retain(|carrier| !Arc::ptr_eq(carrier, &old));
            }
        });
    }

    async fn dial(
        self: &Arc<Self>,
        addr: &PeerAddr,
        app: &str,
        waker: Option<&dyn Waker>,
    ) -> Result<Connection, Error> {
        // Once the relay has refused this device, a dial that needs it would
        // only run out of time.
        let only_by_relay =
            cfg!(all(target_family = "wasm", target_os = "unknown")) || addr.addrs.is_empty();
        let mut again = true;
        loop {
            let carrier = self.carrier(addr).await?;
            let endpoint = &carrier.endpoint;
            let using = carrier.users.subscribe();
            let refused = tokio::select! {
                dialed = dial(endpoint, addr, app, waker, ConnectOptions::new()) => match dialed {
                    Ok(conn) => return self.speak(endpoint, conn, using, addr, app).await,
                    // It was reached, so nothing is wrong with the endpoint.
                    // It has not proven its key, so nothing was said to it.
                    Err(e @ Error::Connect { failure: ConnectFailure::NotServed, .. }) => {
                        return Err(e);
                    }
                    Err(e) => refusal(&endpoint.home_relay_status().get()).ok_or(e),
                },
                reason = refused(endpoint), if only_by_relay => Ok(reason),
            };
            carrier.failed.store(true, Ordering::Relaxed);
            let reason = refused?;
            match NotTaken::clock_in(&reason) {
                // The statement was from before the relay started, or by a
                // clock that is wrong: once more, by the relay's own.
                Some(now) if again => self.voice.set_clock(&addr.id, now),
                _ => return Err(not_carried(addr, app, reason)),
            }
            again = false;
        }
    }

    /// Says on `conn`, just made on `endpoint`, whom it speaks for, and goes on
    /// saying so until it ends. `using` keeps the endpoint for as long.
    async fn speak(
        &self,
        endpoint: &Endpoint,
        conn: Connection,
        using: watch::Receiver<()>,
        addr: &PeerAddr,
        app: &str,
    ) -> Result<Connection, Error> {
        let transport = PeerId::from_iroh(endpoint.id());
        let max = self.max_frame;
        let said = unless_silent(&conn, async {
            Ok(self.voice.speak(&conn, &transport, true, max).await)
        });
        let reason = match said.await {
            Ok(Ok(left)) => {
                let voice = self.voice.clone();
                let weak = conn.weak_handle();
                n0_future::task::spawn(async move {
                    voice.go_on(weak, transport, left, max).await;
                    drop(using);
                });
                return Ok(conn);
            }
            Ok(Err(Unsaid::Refused(fault))) => match fault.code {
                // What a node from before statements says to a key it does not
                // know, or of a method it does not know.
                FaultCode::Denied | FaultCode::NoSuchMethod => format!(
                    "it does not take a key that only signs, as an older gateway or back end \
                     does not: {fault}"
                ),
                _ => format!("it did not take this device's statement: {fault}"),
            },
            Ok(Err(Unsaid::Signing(e))) => e.to_string(),
            Ok(Err(Unsaid::Wire(e))) | Err(e) => e.to_string(),
        };
        Err(Error::Connect {
            peer: addr.id.fmt_short(),
            app: app.to_owned(),
            failure: ConnectFailure::Unreached,
            reason,
        })
    }

    /// Every endpoint that is not closed.
    fn carriers(&self) -> Vec<Arc<Carrier>> {
        let mut carriers: Vec<_> = lock(&self.current).values().cloned().collect();
        carriers.extend(lock(&self.leaving).iter().cloned());
        carriers
    }

    async fn network_change(&self) {
        for carrier in self.carriers() {
            carrier.endpoint.network_change().await;
        }
    }

    async fn close(&self) {
        self.closed.send_replace(true);
        // An endpoint being made is in its place once this is held.
        let _making = self.making.lock().await;
        let carriers = self.carriers();
        n0_future::join_all(carriers.iter().map(|carrier| carrier.endpoint.close())).await;
    }
}

/// Why its relay refused an endpoint when it last tried to connect, unless it
/// is on another.
fn refusal(relays: &[RelayStatus]) -> Option<String> {
    if relays.iter().any(RelayStatus::is_connected) {
        return None;
    }
    let mut reasons = relays.iter().filter_map(RelayStatus::auth_denied_reason);
    reasons.next().map(str::to_owned)
}

/// Waits for `endpoint`'s relay to refuse it.
async fn refused(endpoint: &Endpoint) -> String {
    let mut status = endpoint.home_relay_status();
    let mut relays = status.get();
    loop {
        if let Some(reason) = refusal(&relays) {
            return reason;
        }
        match status.updated().await {
            Ok(now) => relays = now,
            Err(_) => std::future::pending().await,
        }
    }
}

/// The error for a device that its back end's relay does not carry.
fn not_carried(addr: &PeerAddr, app: &str, reason: String) -> Error {
    let peer = addr.id.fmt_short();
    if NotTaken::is_unpaired(&reason) {
        let fault = Fault::new(FaultCode::Denied, reason);
        return Error::Refused { peer, fault };
    }
    let reason = if reason == NO_REASON {
        "its relay does not carry this device and does not say why; of the relays that carry \
         only paired devices, only one that a gateway serves itself carries a key that only \
         signs, and no older gateway's does"
            .to_owned()
    } else {
        format!("its relay does not take this device's statement: {reason}")
    };
    Error::Connect {
        peer,
        app: app.to_owned(),
        failure: ConnectFailure::Unreached,
        reason,
    }
}

/// What an iroh relay says when it refuses a device without giving a reason.
/// A gateway that takes statements always gives one.
const NO_REASON: &str = "not authorized";

#[cfg(test)]
mod tests {
    use std::io::Write;
    use std::net::Ipv4Addr;

    use ciborium::Value;
    use iroh_relay::server::{Access, AccessControl, ClientRequest, Server, ServerConfig};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::{
        AppError, CallError, Methods, Node, Pairing, PeerSet, Relays, Statements, PAIR_APP,
    };

    const APP: &str = "echo";
    const PATIENCE: Duration = Duration::from_secs(30);

    fn loopback() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
    }

    /// A key that asked to be carried, and why it was not, if so.
    type Asked = (PeerId, Option<String>);

    /// A relay's access that carries `home` and those paired with it, and
    /// keeps every other key that asked, with what it was told.
    #[derive(Debug, Clone)]
    struct Door {
        home: PeerId,
        paired: PeerSet,
        statements: Statements,
        asked: Arc<Mutex<Vec<Asked>>>,
    }

    impl Door {
        fn new(home: PeerId, paired: &PeerSet) -> Door {
            Door {
                home,
                paired: paired.clone(),
                statements: Statements::new(home),
                asked: Arc::default(),
            }
        }
    }

    impl AccessControl for Door {
        async fn on_connect(&self, request: &ClientRequest) -> Access {
            let key = PeerId::from_bytes(request.endpoint_id().as_bytes()).unwrap();
            if key == self.home {
                return Access::Allow;
            }
            let token = request.auth_token().unwrap_or_default();
            let paired = |identity: &PeerId| self.paired.contains(identity);
            let told = self.statements.carried(&key, &token, paired).err();
            let reason = told.map(|e| e.to_string());
            lock(&self.asked).push((key, reason.clone()));
            match reason {
                None => Access::Allow,
                reason => Access::Deny { reason },
            }
        }
    }

    /// The access of a relay that knows no statements, as an older gateway's.
    #[derive(Debug)]
    struct Older;

    impl AccessControl for Older {
        async fn on_connect(&self, _request: &ClientRequest) -> Access {
            Access::Deny { reason: None }
        }
    }

    async fn relay(access: impl AccessControl + 'static) -> (Server, RelayUrl) {
        let mut config = ServerConfig::default();
        let mut relay = iroh_relay::server::RelayConfig::new(loopback());
        relay.access = Arc::new(access);
        config.relay = Some(relay);
        let server = Server::spawn(config).await.expect("the relay runs");
        let url = format!("http://{}", server.http_addr().unwrap());
        (server, url.parse().unwrap())
    }

    /// A back end that serves `echo` and `ticks`, a byte ten times a second,
    /// to `paired`.
    async fn home(key: NodeKey, pairing: Pairing, relays: Relays) -> Node {
        let methods = Methods::new()
            .unary("echo", |_caller, args| async move { Ok(args) })
            .duplex("ticks", |_caller, _args, mut io| async move {
                loop {
                    let sent = io.send.write_all(b".").await;
                    sent.map_err(|e| AppError::Failed(e.to_string()))?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            });
        Node::builder()
            .secret_key(key)
            .relays(relays)
            .bind_addr(loopback())
            .pairing(pairing)
            .serve(APP, methods)
            .bind()
            .await
            .expect("binds")
    }

    /// A node that `key` only signs for, as a web page's, and its endpoints.
    async fn page(key: &NodeKey, lasts: Duration) -> (Node, Arc<Speaking>) {
        let node = Node::builder()
            .identity(key.clone())
            .statement_time(lasts)
            .bind_addr(loopback())
            .bind()
            .await
            .expect("binds");
        let Transport::Speaking(speaking) = node.transport().clone() else {
            panic!("it has an endpoint of its own");
        };
        (node, speaking)
    }

    async fn echo_at(node: &Node, addr: &PeerAddr) -> Result<Value, CallError> {
        let client = node.connect(addr.clone(), APP).await.expect("connects");
        client.call("echo", Value::Text("hi".into())).await
    }

    /// Everything logged on this thread, at every level.
    #[derive(Clone, Default)]
    struct Log(Arc<Mutex<Vec<u8>>>);

    impl Write for Log {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            lock(&self.0).extend_from_slice(bytes);
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    /// Every way the bytes of a key could plausibly be written.
    fn spellings(key: &[u8; 32]) -> Vec<Vec<u8>> {
        use data_encoding::{BASE32_NOPAD, BASE64URL_NOPAD, BASE64_NOPAD, HEXLOWER, HEXUPPER};
        let numbers = format!("{key:?}");
        let numbers = numbers.trim_matches(['[', ']']);
        let mut spellings = vec![key.to_vec(), numbers.as_bytes().to_vec()];
        for encoding in [
            HEXLOWER,
            HEXUPPER,
            BASE64_NOPAD,
            BASE64URL_NOPAD,
            BASE32_NOPAD,
        ] {
            // Without the last characters, which hold bits of what follows.
            let text = encoding.encode(key);
            spellings.push(text.as_bytes()[..40].to_vec());
        }
        spellings.push(BASE32_NOPAD.encode(key).to_lowercase().as_bytes()[..40].to_vec());
        spellings
    }

    fn holds(log: &[u8], needle: &[u8]) -> bool {
        log.windows(needle.len()).any(|part| part == needle)
    }

    /// The invariant of this module, in a process of its own: whether a line
    /// is logged at all is decided for a whole process, so other tests in it
    /// could keep a line from this one.
    #[test]
    fn a_transport_key_is_in_no_log_and_in_nothing_shown() {
        const ALONE: &str = "KURI_LINK_TEST_ALONE";
        if std::env::var_os(ALONE).is_some() {
            return search_what_is_logged_and_shown();
        }
        let this = "transport::tests::a_transport_key_is_in_no_log_and_in_nothing_shown";
        let ran = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", this, "--nocapture"])
            .env(ALONE, "1")
            .output()
            .expect("runs");
        let said = [ran.stdout, ran.stderr].concat();
        let said = String::from_utf8_lossy(&said);
        assert!(ran.status.success() && said.contains("1 passed"), "{said}");
    }

    /// All of it runs on one thread, so one subscriber sees what every part of
    /// it logs, iroh's included.
    #[tokio::main(flavor = "current_thread")]
    async fn search_what_is_logged_and_shown() {
        let log = Log::default();
        let writer = log.clone();
        let subscriber = tracing_subscriber::fmt()
            .with_max_level(tracing::Level::TRACE)
            .with_ansi(false)
            .with_writer(move || writer.clone())
            .finish();
        let logging = tracing::subscriber::set_default(subscriber);

        let (home_key, key) = (NodeKey::generate(), NodeKey::generate());
        let paired = PeerSet::new();
        paired.insert(key.public()).unwrap();
        let (server, url) = relay(Door::new(home_key.public(), &paired)).await;
        let relays = Relays::Custom(vec![url.clone()]);
        let home = home(home_key, Pairing::new(paired.clone()), relays).await;
        let addr = PeerAddr::new(home.id()).with_relay(url);

        let (page, speaking) = page(&key, Duration::from_secs(2)).await;
        let client = page.connect(addr.clone(), APP).await.expect("connects");
        let mut shown = format!("{page:?} {client:?} {:?} {:?}", page.addr(), page.id());
        // Long enough for its statement to be renewed.
        tokio::time::sleep(Duration::from_secs(3)).await;
        let echoed = client.call("echo", Value::Null).await;
        shown.push_str(&format!("{echoed:?}"));
        paired.remove(&key.public()).unwrap();
        let refused = client.call("echo", Value::Null).await;
        shown.push_str(&format!("{refused:?}"));
        let secrets: Vec<[u8; 32]> = speaking
            .carriers()
            .iter()
            .map(|carrier| carrier.endpoint.secret_key().to_bytes())
            .collect();
        let transport = PeerId::from_iroh(speaking.carriers()[0].endpoint.id());
        drop(client);
        page.shutdown().await;
        home.shutdown().await;
        let _ = server.shutdown().await;
        drop(logging);

        let mut log = std::mem::take(&mut *lock(&log.0));
        assert!(
            holds(&log, transport.fmt_short().as_bytes()),
            "it saw the transport key at work"
        );
        log.extend_from_slice(shown.as_bytes());
        assert_eq!(secrets.len(), 1);
        for secret in &secrets {
            for (n, spelling) in spellings(secret).iter().enumerate() {
                assert!(!holds(&log, spelling), "written down, in spelling {n}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_page_left_off_its_relay_connects_anew_and_breaks_nothing() {
        let (home_key, key) = (NodeKey::generate(), NodeKey::generate());
        let paired = PeerSet::new();
        paired.insert(key.public()).unwrap();
        let home = home(home_key, Pairing::new(paired), Relays::None).await;
        // A relay that nothing answers for, besides the address that works.
        let nowhere: RelayUrl = "http://127.0.0.1:1".parse().unwrap();
        let addr = home.bound_addr().with_relay(nowhere);

        let (page, speaking) = page(&key, Duration::from_secs(60)).await;
        let current = || lock(&speaking.current)[&home.id()].clone();
        let client = page.connect(addr.clone(), APP).await.expect("connects");
        let mut ticks = client.open("ticks", Value::Null).await.expect("opens");
        let first = current();
        // As long as nothing failed on it, others are made on it as well.
        assert!(echo_at(&page, &addr).await.is_ok());
        assert!(Arc::ptr_eq(&first, &current()));

        // Nor did it fail when the back end answered that it has no such app.
        let missing = page.connect(addr.clone(), "another-app").await;
        assert!(matches!(
            missing.map(drop),
            Err(Error::Connect {
                failure: ConnectFailure::NotServed,
                ..
            })
        ));
        assert!(echo_at(&page, &addr).await.is_ok());
        assert!(Arc::ptr_eq(&first, &current()));

        first.failed.store(true, Ordering::Relaxed);
        assert!(echo_at(&page, &addr).await.is_ok());
        let second = current();
        assert_ne!(
            first.endpoint.id(),
            second.endpoint.id(),
            "a key of its own"
        );
        assert!(!first.endpoint.is_closed());
        let mut some = [0; 20];
        tokio::time::timeout(PATIENCE, ticks.recv.read_exact(&mut some))
            .await
            .expect("in time")
            .expect("the stream runs on");
        drop(ticks);
        drop(client);
        let left = async {
            while !lock(&speaking.leaving).is_empty() {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(PATIENCE, left).await.expect("it goes");
        assert!(first.endpoint.is_closed(), "once nothing runs on it");
        assert!(!second.endpoint.is_closed());

        page.shutdown().await;
        assert!(second.endpoint.is_closed());
        home.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_relay_that_finds_the_clock_wrong_is_shown_another_statement() {
        let (home_key, key) = (NodeKey::generate(), NodeKey::generate());
        let paired = PeerSet::new();
        paired.insert(key.public()).unwrap();
        let door = Door::new(home_key.public(), &paired);
        let (server, url) = relay(door.clone()).await;
        let relays = Relays::Custom(vec![url.clone()]);
        let home = home(home_key, Pairing::new(paired), relays).await;
        let addr = PeerAddr::new(home.id()).with_relay(url);

        let (page, speaking) = page(&key, Duration::from_secs(60)).await;
        speaking.voice.set_clock(&home.id(), 1_000_000);
        assert!(echo_at(&page, &addr).await.is_ok());
        // The first key goes on trying until its endpoint is closed.
        let asked = lock(&door.asked).clone();
        let (carried, refused): (Vec<_>, Vec<_>) =
            asked.into_iter().partition(|(_, reason)| reason.is_none());
        assert!(!carried.is_empty() && !refused.is_empty());
        for (key, reason) in refused {
            assert!(
                carried.iter().all(|(other, _)| *other != key),
                "each statement is for a key of its own"
            );
            let reason = reason.unwrap_or_default();
            assert!(NotTaken::clock_in(&reason).is_some(), "{reason:?}");
        }

        page.shutdown().await;
        home.shutdown().await;
        let _ = server.shutdown().await;
    }

    /// Whether the relay says it or the back end, an unpaired page's requests
    /// fail alike.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_request_that_the_relay_turns_away_is_refused_as_the_back_end_would() {
        let (home_key, key) = (NodeKey::generate(), NodeKey::generate());
        let paired = PeerSet::new();
        paired.insert(key.public()).unwrap();
        let (server, url) = relay(Door::new(home_key.public(), &paired)).await;
        let relays = Relays::Custom(vec![url.clone()]);
        let home = home(home_key, Pairing::new(paired.clone()), relays).await;
        let addr = PeerAddr::new(home.id()).with_relay(url);

        let (page, speaking) = page(&key, Duration::from_secs(60)).await;
        let client = page.connect(addr, APP).await.expect("connects");
        client.call("echo", Value::Null).await.expect("paired");
        paired.remove(&key.public()).unwrap();
        for lost in [false, true] {
            if lost {
                speaking.carriers()[0].endpoint.close().await;
            }
            let refused = client.call("echo", Value::Null).await;
            assert!(
                matches!(&refused, Err(CallError::Fault(fault)) if fault.code == FaultCode::Denied),
                "{lost}: {refused:?}"
            );
        }

        page.shutdown().await;
        home.shutdown().await;
        let _ = server.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_page_refused_as_a_stranger_is_told_that_the_gateway_may_be_older() {
        async fn refused(page: &Node, addr: PeerAddr, app: &str) -> String {
            match page.connect(addr, app).await {
                Err(Error::Connect { reason, .. }) => reason,
                other => panic!("not refused so: {other:?}"),
            }
        }
        let (page, _) = page(&NodeKey::generate(), Duration::from_secs(60)).await;

        let (server, url) = relay(Older).await;
        let addr = PeerAddr::new(NodeKey::generate().public()).with_relay(url);
        let reason = refused(&page, addr, APP).await;
        assert!(reason.contains("no older gateway's does"), "{reason}");

        // A door knows no statements either, whatever the release.
        let pairing = Pairing::new(PeerSet::new());
        let home = home(NodeKey::generate(), pairing, Relays::None).await;
        let reason = refused(&page, home.bound_addr(), PAIR_APP).await;
        assert!(reason.contains("as an older gateway"), "{reason}");

        page.shutdown().await;
        home.shutdown().await;
        let _ = server.shutdown().await;
    }
}
