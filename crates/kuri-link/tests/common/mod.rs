//! What several test files share: a home over loopback, relays off, with a
//! gateway, the back ends behind it and the devices paired with it; and a
//! machine that can be frozen.

// Each test file is a crate of its own, and none uses all of this.
#![allow(dead_code)]

use std::future::Future;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::Duration;

use kuri_link::{
    BoxFuture, Client, Gateway, Methods, Node, NodeBuilder, PairedAs, Pairing, PeerSet, Person,
    Registration, Relays, Role, Scope,
};
use tokio::sync::{mpsc, oneshot};

/// How long anything here may take on a machine busy with other work, before
/// it counts as never.
pub const PATIENCE: Duration = Duration::from_secs(40);
const MINUTE: Duration = Duration::from_secs(60);

pub fn loopback() -> SocketAddr {
    SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
}

/// What `work` comes to, within [`PATIENCE`].
pub async fn soon<T>(what: &str, work: impl Future<Output = T>) -> T {
    match tokio::time::timeout(PATIENCE, work).await {
        Ok(done) => done,
        Err(_) => panic!("{what}: not within {PATIENCE:?}"),
    }
}

/// A node over loopback, with nothing decided yet.
pub fn node() -> NodeBuilder {
    Node::builder().relays(Relays::None).bind_addr(loopback())
}

/// `name`'s device.
pub fn device_of(name: &str) -> PairedAs {
    PairedAs::device(Role::App, Some(Person::new(name).unwrap()))
}

/// Waits until `node` is registered with its gateway.
pub async fn registered(node: &Node) {
    let mut registration = node.registration().expect("behind a gateway");
    soon(
        "registering",
        registration.wait_for(|r| *r == Registration::Registered),
    )
    .await
    .expect("the node runs");
}

/// A gateway and the devices paired with it.
pub struct Home {
    pub node: Node,
    pub gateway: Gateway,
    pub phones: Pairing,
}

impl Home {
    pub async fn new() -> Home {
        Home::with(PeerSet::new(), |node| node).await
    }

    /// A home whose devices are `phones`, its gateway's node built as `with`
    /// makes it.
    pub async fn with(phones: PeerSet, with: impl FnOnce(NodeBuilder) -> NodeBuilder) -> Home {
        let phones = Pairing::new(phones);
        let gateway = Gateway::new(PeerSet::new());
        let node = with(node().pairing(phones.clone()).gateway(gateway.clone()))
            .bind()
            .await
            .expect("the gateway binds");
        Home {
            node,
            gateway,
            phones,
        }
    }

    /// A back end that serves `methods` as `app` behind this gateway, paired
    /// and registered.
    pub async fn back_end(&self, app: &str, methods: Methods) -> Node {
        self.join(node().serve(app, methods)).await
    }

    /// Binds `node` behind this gateway, pairs it and waits until it is
    /// registered.
    pub async fn join(&self, node: NodeBuilder) -> Node {
        let at = self.node.bound_addr();
        let node = node
            .behind_gateway(at.clone())
            .bind()
            .await
            .expect("the back end binds");
        node.pair_gateway(&self.gateway.pairing().issue(at, MINUTE))
            .await
            .expect("the back end pairs");
        registered(&node).await;
        node
    }

    /// Pairs `node` with this gateway as `paired`, for every application.
    pub async fn pair(&self, node: &Node, paired: PairedAs) {
        let ticket = self
            .phones
            .issue_as(self.node.bound_addr(), MINUTE, Scope::all(), paired);
        node.pair(&ticket).await.expect("pairs");
    }

    /// A new device paired as `paired`, for every application.
    pub async fn device(&self, paired: PairedAs) -> Node {
        let device = node().bind().await.expect("the device binds");
        self.pair(&device, paired).await;
        device
    }

    /// `node`'s client for `app`, through this gateway.
    pub async fn client(&self, node: &Node, app: &str) -> Client {
        node.connect(self.node.bound_addr(), app)
            .await
            .expect("connects")
    }
}

/// A machine with one thread, which everything on it shares: a runtime of its
/// own, that [`freeze`](Machine::freeze) stops whole, network and timers
/// included, as a computer that hangs stops. Nothing it runs says goodbye.
pub struct Machine {
    work: mpsc::UnboundedSender<BoxFuture<'static, ()>>,
}

impl Machine {
    pub fn new() -> Machine {
        let (work, mut given) = mpsc::unbounded_channel::<BoxFuture<'static, ()>>();
        std::thread::spawn(move || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("a runtime")
                .block_on(async move {
                    while let Some(work) = given.recv().await {
                        tokio::spawn(work);
                    }
                });
        });
        Machine { work }
    }

    /// Runs `work` on this machine and returns what it comes to.
    pub async fn run<T: Send + 'static>(
        &self,
        work: impl Future<Output = T> + Send + 'static,
    ) -> T {
        let (done, told) = oneshot::channel();
        let work = Box::pin(async move { drop(done.send(work.await)) });
        self.work.send(work).expect("the machine runs");
        told.await.expect("the work ends")
    }

    /// Stops everything on this machine for `how_long`, and returns once that
    /// is over.
    pub async fn freeze(&self, how_long: Duration) {
        self.run(async move { std::thread::sleep(how_long) }).await;
    }

    /// Stops everything on this machine until what this returns is dropped.
    pub async fn asleep(&self) -> std::sync::mpsc::Sender<()> {
        let (wake, until) = std::sync::mpsc::channel();
        let (sleeps, told) = oneshot::channel();
        let work = Box::pin(async move {
            let _ = sleeps.send(());
            let _ = until.recv();
        });
        self.work.send(work).expect("the machine runs");
        told.await.expect("the machine runs");
        wake
    }
}
