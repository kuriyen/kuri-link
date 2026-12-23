//! A node: one iroh endpoint that can serve applications and call others.

use std::net::SocketAddr;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use std::net::{Ipv4Addr, Ipv6Addr};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::Duration;

use ciborium::Value;
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use iroh::endpoint::BindOpts;
use iroh::endpoint::{
    presets, ConnectError, ConnectOptions, ConnectingError, Connection, ConnectionError,
    PortmapperConfig, TransportErrorCode, VarInt,
};
use iroh::protocol::{AcceptError, ProtocolHandler, Router};
use iroh::{Endpoint, RelayMode, TransportAddr, Watcher};
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
use iroh_mdns_address_lookup::MdnsAddressLookup;
use serde::de::DeserializeOwned;
use serde::Serialize;
use tokio::sync::{oneshot, watch};

use crate::addr::{AddrWire, NodeKey, PeerAddr, PeerId, RelayUrl};
use crate::gateway::{Acceptor, Gateway, GATEWAY_APP};
use crate::hooks::{AuthRequest, Authorizer, Caller, DenyAll, Origin, Waker};
use crate::pairing::{Pairing, PAIR_APP};
use crate::places::{Places, PER_DEVICE, PER_GATEWAY};
use crate::portmap::{is_global, is_public, PortMapper};
use crate::rt::{Instant, SystemTime};
use crate::service::{from_value, to_value, AppError, Service};
use crate::signer::Signer;
use crate::speak::{Speaker, SPEAK_METHOD};
use crate::standing::{AskedOnce, Request, Standing, WithPaired};
use crate::statement::{Statements, SPEAKS};
use crate::stream::{code_of, Duplex, STREAM_BROKEN};
use crate::transport::{Speaking, Transport};
use crate::uplink::{Registration, Uplink};
use crate::wire::{
    read_frame, write_frame, Fault, FaultCode, Header, Op, Reply, WireError, DEFAULT_MAX_FRAME,
    WIRE_VERSION,
};

/// The method a back end answers itself, on every application it serves: it
/// sends the caller its own address, then each change of it. A remote
/// [`Client`] asks for it once it makes a request, and dials the address it
/// learns from then on ([`Client::peer_addr`]).
///
/// Reserved (see [`RESERVED_PREFIX`]): a [`Service`] never sees a request
/// for it. An [`Authorizer`] is asked about it like any other method, and
/// asked again before each change is sent; one that refuses it only keeps the
/// caller from learning of changes.
pub const ADDR_METHOD: &str = "kuri-link.addr";

/// The prefix of the method names Kuri Link keeps for itself, such as
/// [`ADDR_METHOD`], which every application a node serves answers. A request
/// for one never reaches an application's [`Service`], and
/// [`NodeBuilder::bind`] refuses a service that lists one among its
/// [`Service::method_names`].
pub const RESERVED_PREFIX: &str = "kuri-link.";

/// The DNS-SD service a node announces itself under on the local network.
#[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
const MDNS_SERVICE: &str = "kuri-link";

/// The shortest gap between two of a back end's address updates, however
/// often its addresses churn.
const ADDR_UPDATE_GAP: Duration = Duration::from_secs(1);

/// How long to wait for a back end whose every address is on its own
/// network. On that network it answers within milliseconds; from anywhere
/// else it never does, and iroh would wait 30 seconds to say so.
const LOCAL_DIAL: Duration = Duration::from_secs(5);

/// The TLS alert a peer ends the handshake with when it serves no application
/// by the name asked for (`no_application_protocol`).
const NO_APPLICATION_PROTOCOL: u8 = 120;

/// How long a request waits to hear anything at all from its peer before it
/// takes the connection for lost. A peer that is there acknowledges the
/// request within a round trip, and while its reply takes longer, the two
/// sides keep each other awake every five seconds (iroh's keep-alive). A peer
/// that crashed and came back does neither: it has forgotten the connection,
/// and the reset it sends is made with a key of its own, which the old
/// connection does not know.
/// Without this, the request would wait out the 30-second idle timeout.
///
/// A device changing networks keeps hearing from its peer, too: the peer
/// answers iroh's tries of paths on the new network, even while the request
/// still waits for one of them to carry it. So a change of networks ends a
/// request this way only when no path at all answers for this long.
const SILENCE: Duration = Duration::from_secs(8);

/// The code a client closes a connection with once its peer went silent
/// during a request.
const SILENT: u32 = 4;

/// How long a connection may go without a word from its peer before a new
/// request stops trusting it and dials again. A peer that is there is heard
/// at least every five seconds (iroh's keep-alive), so this is three of those
/// missed: the peer is gone, or this device was not running to hear it, as
/// when the system suspended an app in the background or the device slept.
/// The peer gives such a connection up after QUIC's 30-second idle timeout,
/// and a request on it would wait out [`SILENCE`] before failing.
const STALE: Duration = Duration::from_secs(15);

/// How often a client looks at its connection for datagrams from the peer.
const LOOK: Duration = Duration::from_secs(5);

/// The code a client closes a connection with when it heard nothing on it
/// for [`STALE`] and dials again.
const STALE_CODE: u32 = 5;

/// Which relays a node may use when no direct path exists.
///
/// There is no default: choosing a relay operator is choosing who sees your
/// connection metadata (who talks to whom, when, how much — never content,
/// which is end-to-end encrypted). So it is always an explicit choice.
#[derive(Debug, Clone)]
pub enum Relays {
    /// Direct paths only: LAN, or addresses known out of band. A node behind
    /// a gateway still reaches the gateway through the gateway's relays.
    None,
    /// Relays you run, e.g. `iroh-relay` on your own host.
    Custom(Vec<RelayUrl>),
    /// The public relays operated by the iroh maintainers.
    PublicDefault,
}

/// Errors from binding a node or connecting to a peer. More cases may come,
/// so a `match` on it needs a wildcard arm.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    #[error("binding the endpoint: {0}")]
    Bind(String),
    /// `peer` was not connected to for `app`. More may be said of it later, so
    /// a pattern for it ends in `..`.
    #[error("connecting to {peer} for {app}: {reason}")]
    #[non_exhaustive]
    Connect {
        peer: String,
        app: String,
        /// What went wrong, for a program to go by.
        failure: ConnectFailure,
        /// The same, and more of it, for a person to read.
        reason: String,
    },
    /// A gateway's relay does not carry this device, because the gateway has
    /// not paired it, or has unpaired it since. Only a node with an
    /// [`identity`](NodeBuilder::identity) is told so; its calls fail with the
    /// same fault.
    #[error("{peer} does not admit this device: {fault}")]
    Refused { peer: String, fault: Fault },
}

/// What went wrong when a peer was dialed. More cases may come, so a `match`
/// on it needs a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum ConnectFailure {
    /// The peer answered, and turned down the application: it serves none by
    /// that name, or none in this library's wire format. The two look the
    /// same, since both are part of the one name that is turned down. A
    /// gateway answers so for an application that no back end has registered
    /// with it, and [`FaultCode::Unavailable`](crate::FaultCode::Unavailable)
    /// for one whose back end is away.
    ///
    /// The answer comes before the peer has proven its key, so it is something
    /// to tell a person, and no reason to forget the peer: whatever has the
    /// peer's old address by now can give it.
    NotServed,
    /// The peer did not answer, or no connection came of it for another
    /// reason.
    Unreached,
}

/// A request that did not produce a result. More cases may come, so a
/// `match` on it needs a wildcard arm.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum CallError {
    /// The server answered with a refusal or a failure.
    #[error(transparent)]
    Fault(#[from] Fault),
    /// The request never completed at the wire level.
    #[error(transparent)]
    Wire(#[from] WireError),
    /// The connection had been lost, and dialing the peer again failed: the
    /// request was not sent.
    #[error(transparent)]
    Connect(#[from] Error),
    /// The result did not decode into the requested type.
    #[error("decoding the result: {0}")]
    Decode(String),
}

/// An application a node serves: its name, what answers it, and who may call
/// it.
type Served = (Arc<str>, Target, Arc<dyn Authorizer>);

/// Configures and binds a [`Node`].
pub struct NodeBuilder {
    key: Option<NodeKey>,
    /// What signs for a node that never holds its own key.
    identity: Option<Arc<dyn Signer>>,
    statement_time: Duration,
    relays: Relays,
    bind: Option<SocketAddr>,
    port: Option<u16>,
    external: Vec<SocketAddr>,
    port_mapping: bool,
    /// The NAT-PMP router to ask instead of the default gateway's.
    #[cfg(test)]
    nat_pmp: Option<std::net::SocketAddrV4>,
    local_discovery: bool,
    authorizer: Option<Arc<dyn Authorizer>>,
    pairing: Option<Pairing>,
    waker: Option<Arc<dyn Waker>>,
    apps: Vec<(String, Arc<dyn Service>)>,
    gateway: Option<Gateway>,
    behind: Option<PeerAddr>,
    max_frame: usize,
    max_streams: Option<u32>,
}

impl Default for NodeBuilder {
    fn default() -> Self {
        NodeBuilder {
            key: None,
            identity: None,
            statement_time: SPEAKS,
            relays: Relays::None,
            bind: None,
            port: None,
            external: Vec::new(),
            port_mapping: false,
            #[cfg(test)]
            nat_pmp: None,
            local_discovery: false,
            authorizer: None,
            pairing: None,
            waker: None,
            apps: Vec::new(),
            gateway: None,
            behind: None,
            max_frame: DEFAULT_MAX_FRAME,
            max_streams: None,
        }
    }
}

impl NodeBuilder {
    /// The node's identity. Without one, a fresh key is generated and the
    /// node is reachable only for this process's lifetime.
    pub fn secret_key(mut self, key: NodeKey) -> Self {
        self.key = Some(key);
        self
    }

    /// Makes the node the device that `signer` signs for, without ever giving
    /// the node that key: for a web page, whose browser keeps the key and
    /// gives it to no one.
    ///
    /// The node connects as a transport key that it makes for itself, keeps
    /// in memory only and never shows, and says on each connection, with a
    /// statement `signer` signs, that this key speaks for the device's. To the
    /// back end the requests are then the device's, with the scope and the
    /// claims it was paired with, for as long as it is paired. The node goes
    /// on saying so while the connection is in use, and streams on it run on
    /// undisturbed. A back end or gateway older than statements refuses it.
    ///
    /// Such a node only connects, and pairs ([`Node::pair`]) with a ticket
    /// that has a temporary key. It serves nothing, and takes no key, port or
    /// router's mapping of its own. Nor does it take relays: it reaches each
    /// back end through those in that back end's address, and shows them a
    /// statement made for that back end. A relay that carries only paired keys
    /// asks [`Statements`](crate::Statements) about it, as the relay that a
    /// gateway serves itself does.
    pub fn identity(mut self, signer: impl Signer) -> Self {
        self.identity = Some(Arc::new(signer));
        self
    }

    /// How long each statement holds that the node says on a connection to
    /// speak for its [`identity`](NodeBuilder::identity): from two seconds up
    /// to ten minutes, which it is by default. This is how long a connection
    /// can outlive the page that opened it, in a thief's hands too. The node
    /// says another at half of it, so with less than about four minutes a page
    /// in the background, where a browser may hold timers back for a minute,
    /// can lose its connections. The next request then makes another.
    pub fn statement_time(mut self, time: Duration) -> Self {
        self.statement_time = time.clamp(Duration::from_secs(2), SPEAKS);
        self
    }

    pub fn relays(mut self, relays: Relays) -> Self {
        self.relays = relays;
        self
    }

    /// Binds only a UDP socket at `addr`, instead of iroh's default sockets on
    /// every interface of both address families.
    ///
    /// Unless `addr` is unspecified (`0.0.0.0`) or loopback, give the node a
    /// relay too ([`NodeBuilder::relays`]): when the address goes away, as when
    /// WiFi drops and its lease lapses, iroh cannot bind it again, and with no
    /// relay to fall back on it closes the node's endpoint for good (see
    /// [`Node::closed`]).
    pub fn bind_addr(mut self, addr: SocketAddr) -> Self {
        self.bind = Some(addr);
        self
    }

    /// Binds iroh's sockets, on every interface of both address families, on
    /// `port` instead of a random port. Ignored with [`NodeBuilder::bind_addr`],
    /// whose address carries its own port.
    ///
    /// A back end that keeps its port keeps its address: the router is asked
    /// to forward the same port from outside (see
    /// [`NodeBuilder::port_mapping`]), so the public address in the tickets it
    /// issued stays good after a restart. Choose a port once, say at random
    /// above 1024, and keep it with the node's key.
    pub fn port(mut self, port: u16) -> Self {
        self.port = Some(port);
        self
    }

    /// An address at which others reach this node, and which it cannot see by
    /// itself: that of the machine a container publishes the node's port on,
    /// or one that a person has the router forward. It is listed in
    /// [`Node::addr`] beside those the node finds, and so in tickets and in
    /// what a back end's callers are told, and is taken as it is: nothing
    /// tries it. Call it again for each more.
    pub fn external_addr(mut self, addr: SocketAddr) -> Self {
        self.external.push(addr);
        self
    }

    /// Whether to ask the router to forward this node's port from outside, by
    /// NAT-PMP or UPnP, so that devices away from home can dial it directly.
    /// Off by default: off, the node sends the router no NAT-PMP, UPnP or PCP
    /// request at all.
    ///
    /// Turned on, the router holds an inbound port that leads to this
    /// machine, for as long as the node runs and up to two hours after it
    /// stops without [`Node::shutdown`]. A router that grants only permanent
    /// mappings, which would outlive the node, is not used.
    ///
    /// A node that serves an application asks for the outside port to equal
    /// its own, keeps the mapping renewed, and lists the outside address in
    /// [`Node::addr`]; [`Node::reach`] says whether the router granted it. A
    /// node that serves nothing leaves mapping to iroh, which lets the router
    /// pick the port.
    pub fn port_mapping(mut self, on: bool) -> Self {
        self.port_mapping = on;
        self
    }

    /// Whether to use mDNS on the local network. Off by default: off, the
    /// node neither announces itself nor looks peers up, and sends no mDNS
    /// packet.
    ///
    /// Turned on, a node that serves an application announces its key and
    /// addresses there, so devices at home find it even after its address on
    /// the home network changed. Everyone on that network then sees the key
    /// and addresses, though only devices the node admits get any further.
    /// Every node with it on looks peers up that way when it dials, but only a
    /// node that serves announces itself. A node bound to loopback does
    /// neither.
    pub fn local_discovery(mut self, on: bool) -> Self {
        self.local_discovery = on;
        self
    }

    /// Who may call this node's applications. Defaults to [`DenyAll`], or,
    /// with [`NodeBuilder::pairing`], to the peers paired so far.
    pub fn authorizer(mut self, authorizer: impl Authorizer) -> Self {
        self.authorizer = Some(Arc::new(authorizer));
        self
    }

    /// Lets devices pair with this node by redeeming tickets that `pairing`
    /// issues.
    ///
    /// The node also serves [`PAIR_APP`], where a live ticket admits its
    /// holder to one call that adds the holder's key to the pairing's
    /// [`PeerSet`](crate::PeerSet). That door is guarded by the pairing alone.
    /// The node's other applications admit that same set, unless
    /// [`NodeBuilder::authorizer`] names an authorizer of its own.
    pub fn pairing(mut self, pairing: Pairing) -> Self {
        self.pairing = Some(pairing);
        self
    }

    pub fn waker(mut self, waker: impl Waker) -> Self {
        self.waker = Some(Arc::new(waker));
        self
    }

    /// Serves `service` as application `app` (ALPN `kuri-link/<v>/<app>`).
    pub fn serve(mut self, app: &str, service: impl Service) -> Self {
        self.apps.push((app.to_owned(), Arc::new(service)));
        self
    }

    /// Makes this node its home's gateway: front ends reach every
    /// application that `gateway`'s back ends register through this node, as
    /// if this node served it.
    ///
    /// The node also serves [`GATEWAY_APP`], the door where back ends pair,
    /// through [`Gateway::pairing`], and register. Front ends are authorized
    /// here, by [`NodeBuilder::authorizer`] or [`NodeBuilder::pairing`] as for
    /// any application, and a back end sees the caller this node vouches for.
    /// The node may still serve applications of its own, whose names no back
    /// end can register.
    pub fn gateway(mut self, gateway: Gateway) -> Self {
        self.gateway = Some(gateway);
        self
    }

    /// Serves this node's applications through the gateway at `gateway`
    /// instead of listening for connections.
    ///
    /// The node dials the gateway, registers its applications there, and
    /// answers the requests the gateway forwards on that connection; it
    /// accepts no connection of its own. It must have paired with the gateway
    /// first ([`Node::pair_gateway`]). If the connection is lost, or the
    /// gateway refuses, the node dials again, waiting longer each time, up to
    /// half a minute, and at once when its own network changes, as when its
    /// WiFi comes back; [`Node::registration`] says where it stands, and
    /// [`Node::gateway_addr`] is the gateway's address as it last heard.
    /// It dials through the relays in that address as well, even with
    /// [`Relays::None`], so a gateway that uses a relay is found wherever its
    /// address has gone.
    ///
    /// A forwarded request's [`Caller`] is the front end the gateway
    /// vouches for, with the gateway's claims. With
    /// [`NodeBuilder::authorizer`], that authorizer decides as well, and its
    /// caller is the one the service sees.
    ///
    /// The node may also call others with [`Node::connect`], as any node
    /// does: a peer elsewhere, or another back end through this same gateway,
    /// once its key is paired there as a service's client as well (see
    /// [`PairedAs::Service`](crate::PairedAs::Service)). Only the connection
    /// it registers on gives up after a few seconds without a word from the
    /// gateway; those it calls on wait as long as any other node's.
    pub fn behind_gateway(mut self, gateway: PeerAddr) -> Self {
        self.behind = Some(gateway);
        self
    }

    pub fn max_frame(mut self, bytes: usize) -> Self {
        self.max_frame = bytes;
        self
    }

    /// How many `open` streams this node runs at once on each connection made
    /// to it, and at least one. One more is not answered until another ends.
    /// Calls have room of their own beside them, so a call goes through
    /// however many streams are open.
    ///
    /// Without it, a device's connection runs 100, and a back end's connection
    /// to its gateway 1000, since the streams of every device share it. The
    /// streams of a device that comes through a gateway count at both: a
    /// device never has more than the gateway lets it, 100 with each
    /// application, whatever the back end says.
    pub fn max_streams(mut self, most: u32) -> Self {
        self.max_streams = Some(most);
        self
    }

    pub async fn bind(self) -> Result<Node, Error> {
        if let Some(signer) = self.identity {
            let serves = !self.apps.is_empty()
                || self.pairing.is_some()
                || self.gateway.is_some()
                || self.behind.is_some();
            let own = self.key.is_some()
                || !matches!(self.relays, Relays::None)
                || self.port.is_some()
                || self.port_mapping
                || self.local_discovery;
            if serves || own {
                return Err(Error::Bind(
                    "a node with an identity that only signs serves nothing, and takes no key, \
                     relays, port, port mapping or local discovery of its own"
                        .into(),
                ));
            }
            let speaking = Speaking::new(signer, self.statement_time, self.bind, self.max_frame);
            return Ok(Node {
                transport: Transport::Speaking(Arc::new(speaking)),
                router: None,
                acceptor: None,
                uplink: None,
                mapper: None,
                unmapped: "the node only connects",
                iroh_maps: false,
                waker: self.waker,
                max_frame: self.max_frame,
            });
        }
        if self.behind.is_some() && (self.gateway.is_some() || self.pairing.is_some()) {
            return Err(Error::Bind(
                "a node behind a gateway pairs no devices and is no gateway itself; \
                 the gateway does both"
                    .into(),
            ));
        }
        let own_authorizer = self.authorizer.clone();
        let authorizer: Arc<dyn Authorizer> = match (self.authorizer, &self.pairing) {
            (Some(own), Some(pairing)) => Arc::new(WithPaired {
                own,
                paired: pairing.peers().clone(),
            }),
            (Some(own), None) => own,
            (None, Some(pairing)) => Arc::new(pairing.peers().clone()),
            (None, None) => Arc::new(DenyAll),
        };
        let max_frame = self.max_frame;
        let max_streams = self.max_streams.unwrap_or(PER_DEVICE);
        for (app, service) in &self.apps {
            if let Some(name) = service
                .method_names()
                .into_iter()
                .find(|name| name.starts_with(RESERVED_PREFIX))
            {
                return Err(Error::Bind(format!(
                    "application {app:?}: method names starting with \
                     {RESERVED_PREFIX:?}, such as {name:?}, are reserved for Kuri Link"
                )));
            }
        }
        // Behind a gateway, the applications are served over the connection
        // to it instead.
        let (mut apps, uplink_apps): (Vec<Served>, _) = match self.behind {
            Some(_) => (Vec::new(), self.apps),
            None => (
                self.apps
                    .into_iter()
                    .map(|(app, service)| {
                        (app.into(), Target::Service(service), authorizer.clone())
                    })
                    .collect(),
                Vec::new(),
            ),
        };
        if let Some(pairing) = self.pairing {
            if apps.iter().any(|(app, _, _)| &**app == PAIR_APP) {
                return Err(Error::Bind(format!(
                    "the application name {PAIR_APP:?} is reserved for pairing"
                )));
            }
            apps.push((
                PAIR_APP.into(),
                Target::Service(Arc::new(pairing.service())),
                Arc::new(AskedOnce(pairing)),
            ));
        }
        if let Some(gateway) = &self.gateway {
            if apps.iter().any(|(app, _, _)| &**app == GATEWAY_APP) {
                return Err(Error::Bind(format!(
                    "the application name {GATEWAY_APP:?} is reserved for a gateway's back ends"
                )));
            }
            gateway.serve_locally(apps.iter().map(|(app, _, _)| app.to_string()));
            let back_ends = gateway.pairing().clone();
            apps.push((
                GATEWAY_APP.into(),
                Target::Door(Arc::new(back_ends.service()), gateway.clone()),
                Arc::new(AskedOnce(back_ends)),
            ));
        }
        let serves = !apps.is_empty();
        let configured_relays: Arc<[RelayUrl]> = match &self.relays {
            Relays::Custom(urls) => urls.clone().into(),
            Relays::None | Relays::PublicDefault => Arc::new([]),
        };

        // A back end maps its own port (see `portmap`), so iroh must not map
        // it as well.
        let maps_own_port = self.port_mapping && serves;
        let iroh_maps = self.port_mapping && !maps_own_port;
        let mut builder = Endpoint::builder(presets::Minimal);
        if !iroh_maps {
            builder = builder.portmapper_config(PortmapperConfig::Disabled);
        }
        if let Some(key) = self.key {
            builder = builder.secret_key(key.into_iroh());
        }
        // Until Fuchsia sets its clock, relay certificates look issued in the
        // future; see relay_tls.
        #[cfg(target_os = "fuchsia")]
        {
            let mut relays: Vec<iroh::RelayUrl> = match &self.relays {
                Relays::None => Vec::new(),
                Relays::Custom(urls) => urls.iter().map(RelayUrl::to_iroh).collect(),
                Relays::PublicDefault => RelayMode::Default.relay_map().urls(),
            };
            if let Some(gateway) = &self.behind {
                relays.extend(gateway.relays.iter().map(RelayUrl::to_iroh));
            }
            builder = builder.ca_tls_config(crate::relay_tls::ca_tls_config(&relays));
        }
        // Fuchsia sends replies from the address its routes choose, so only
        // that one can be dialed; see reply_addr.
        #[cfg(target_os = "fuchsia")]
        {
            let bound = crate::reply_addr::Wildcard::bound(self.bind);
            builder = builder.addr_filter(crate::reply_addr::addr_filter(bound));
        }
        builder = match self.relays {
            // No relay of its own, but those in the gateway's address can
            // still carry the connection to it: a back end finds a gateway
            // that moved by its key.
            Relays::None if self.behind.is_some() => {
                builder.relay_mode(RelayMode::custom(std::iter::empty()))
            }
            Relays::None => builder.relay_mode(RelayMode::Disabled),
            Relays::Custom(urls) => {
                builder.relay_mode(RelayMode::custom(urls.iter().map(RelayUrl::to_iroh)))
            }
            Relays::PublicDefault => builder.relay_mode(RelayMode::Default),
        };
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        if self.bind.is_some() || self.port.is_some() || !self.external.is_empty() {
            return Err(Error::Bind("a browser binds no socket".into()));
        }
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        let bind_error = |e: iroh::endpoint::InvalidSocketAddr| Error::Bind(e.to_string());
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        match (self.bind, self.port) {
            (Some(addr), _) => {
                // On its own, iroh's bind_addr replaces only the default
                // socket of the same address family; the other family's stays
                // on every interface.
                builder = builder
                    .clear_ip_transports()
                    .bind_addr(addr)
                    .map_err(bind_error)?;
            }
            (None, Some(port)) => {
                // As iroh's defaults: IPv4 must bind, IPv6 may fail.
                builder = builder
                    .clear_ip_transports()
                    .bind_addr(SocketAddr::from((Ipv4Addr::UNSPECIFIED, port)))
                    .map_err(bind_error)?
                    .bind_addr_with_opts(
                        SocketAddr::from((Ipv6Addr::UNSPECIFIED, port)),
                        BindOpts::default().set_is_required(false),
                    )
                    .map_err(bind_error)?;
            }
            (None, None) => {}
        }
        for addr in self.external {
            if addr.ip().is_unspecified() || addr.ip().is_multicast() || addr.port() == 0 {
                return Err(Error::Bind(format!("{addr} is no address to reach it at")));
            }
            builder = builder.external_addr(addr);
        }
        let endpoint = builder
            .bind()
            .await
            .map_err(|e| Error::Bind(e.to_string()))?;

        let on_loopback = self.bind.is_some_and(|addr| addr.ip().is_loopback());
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        if self.local_discovery && !on_loopback {
            // Added after binding, so that a network without multicast costs
            // discovery and nothing else.
            let mdns = MdnsAddressLookup::builder()
                .service_name(MDNS_SERVICE)
                .advertise(serves)
                .build(endpoint.id());
            match (mdns, endpoint.address_lookup()) {
                (Ok(mdns), Ok(lookup)) => lookup.add(mdns),
                (Err(e), _) => tracing::info!(error = %e, "no discovery on the local network"),
                (_, Err(e)) => tracing::info!(error = %e, "no discovery on the local network"),
            }
        }

        #[cfg(test)]
        let nat_pmp = self.nat_pmp;
        #[cfg(not(test))]
        let nat_pmp: Option<std::net::SocketAddrV4> = None;
        // The router can forward only to an IPv4 socket it can reach: not
        // one on loopback.
        let unmapped = match (self.port_mapping, iroh_maps) {
            (false, _) => "port mapping is off",
            (true, true) => "the router forwarded no port",
            (true, false) => "no IPv4 socket that a router can forward to",
        };
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        let mapper: Option<PortMapper> = {
            let _ = (maps_own_port, nat_pmp, on_loopback);
            None
        };
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        let mapper = if maps_own_port {
            endpoint
                .bound_sockets()
                .into_iter()
                .find_map(|socket| match socket {
                    SocketAddr::V4(v4) if !v4.ip().is_loopback() => Some(v4),
                    _ => None,
                })
                .map(|v4| {
                    let local_ip = Some(*v4.ip()).filter(|ip| !ip.is_unspecified());
                    PortMapper::spawn(endpoint.clone(), local_ip, v4.port(), nat_pmp)
                })
        } else {
            None
        };

        let (mut router, mut acceptor) = (None, None);
        if serves {
            let own = own_addr(&endpoint, configured_relays);
            let statements = Statements::new(PeerId::from_iroh(endpoint.id()));
            let handlers: Vec<AppHandler> = apps
                .into_iter()
                .map(|(app, target, authorizer)| AppHandler {
                    app,
                    target,
                    authorizer,
                    own: own.clone(),
                    statements: statements.clone(),
                    max_frame,
                    max_streams,
                })
                .collect();
            match self.gateway {
                Some(gateway) => {
                    // What answers each application a back end registers.
                    let forward = AppHandler {
                        app: "".into(),
                        target: Target::Forward(gateway.clone()),
                        authorizer,
                        own,
                        statements,
                        max_frame,
                        max_streams,
                    };
                    acceptor = Some(Acceptor::spawn(
                        endpoint.clone(),
                        gateway,
                        handlers,
                        forward,
                    ));
                }
                None => {
                    let mut builder = Router::builder(endpoint.clone());
                    for handler in handlers {
                        builder = builder.accept(crate::alpn(&handler.app), handler);
                    }
                    router = Some(builder.spawn());
                }
            }
        }
        let uplink = self.behind.map(|gateway| {
            Uplink::spawn(
                endpoint.clone(),
                gateway,
                uplink_apps,
                own_authorizer,
                max_frame,
                self.max_streams.unwrap_or(PER_GATEWAY),
            )
        });

        Ok(Node {
            transport: Transport::Own(endpoint),
            router,
            acceptor,
            uplink,
            mapper,
            unmapped,
            iroh_maps,
            waker: self.waker,
            max_frame,
        })
    }
}

/// One iroh endpoint, serving zero or more applications.
#[derive(Debug)]
pub struct Node {
    transport: Transport,
    router: Option<Router>,
    /// Accepts a gateway's connections, in place of a router.
    acceptor: Option<Acceptor>,
    /// A back end's connection to its gateway.
    pub(crate) uplink: Option<Uplink>,
    /// Keeps a back end's port forwarded by the router.
    mapper: Option<PortMapper>,
    /// Why no port is forwarded, when there is no mapper.
    unmapped: &'static str,
    /// Whether iroh asks the router for a mapping instead.
    iroh_maps: bool,
    waker: Option<Arc<dyn Waker>>,
    max_frame: usize,
}

impl std::fmt::Debug for dyn Waker {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Waker")
    }
}

impl Node {
    pub fn builder() -> NodeBuilder {
        NodeBuilder::default()
    }

    /// The public key peers dial, and the one a back end pairs. Of a node with
    /// an [`identity`](NodeBuilder::identity), that identity: no peer dials it.
    pub fn id(&self) -> PeerId {
        self.transport.id()
    }

    pub(crate) fn transport(&self) -> &Transport {
        &self.transport
    }

    /// Everything iroh currently knows about how to reach this node. On
    /// Fuchsia, without the device's own addresses that replies would not
    /// leave from; see `reply_addr`. Only the key for a node with an
    /// [`identity`](NodeBuilder::identity), which no peer dials.
    pub fn addr(&self) -> PeerAddr {
        let Some(endpoint) = self.transport.own() else {
            return PeerAddr::new(self.id());
        };
        let addr = endpoint.addr();
        #[cfg(target_os = "fuchsia")]
        let addr = crate::reply_addr::dialable(addr, &endpoint.bound_sockets());
        PeerAddr::from_iroh(&addr)
    }

    /// This node's key plus the sockets it is bound to: enough for a peer on
    /// the same host or LAN to dial it with no relay and no lookup service.
    /// A socket bound to every interface (`0.0.0.0` or `[::]`) names no
    /// address a peer can dial and is left out; for such a node use
    /// [`Node::addr`], which lists the interfaces' addresses.
    pub fn bound_addr(&self) -> PeerAddr {
        #[cfg(all(target_family = "wasm", target_os = "unknown"))]
        let sockets: Vec<SocketAddr> = Vec::new();
        #[cfg(not(all(target_family = "wasm", target_os = "unknown")))]
        let sockets = self
            .transport
            .own()
            .map(|endpoint| endpoint.bound_sockets())
            .unwrap_or_default();
        let mut addr = PeerAddr::new(self.id());
        for socket in sockets.into_iter().filter(|s| !s.ip().is_unspecified()) {
            addr = addr.with_addr(socket);
        }
        addr
    }

    /// Whether devices outside this node's network can reach it. Waits up to
    /// `timeout` for the router to answer a request to forward the node's
    /// port, which on a home network takes well under a second; a back end
    /// asks before it issues a ticket, so that the ticket carries the public
    /// address.
    ///
    /// Only IPv4 is judged. A global IPv6 address is listed in
    /// [`Node::addr`] all the same, but whether the router's firewall lets
    /// devices outside reach it cannot be seen from inside.
    pub async fn reach(&self, timeout: Duration) -> Reach {
        let deadline = n0_future::time::Instant::now() + timeout;
        let mapped = match &self.mapper {
            Some(mapper) => mapper.settled(deadline).await.map(SocketAddr::V4),
            None => Err(self.unmapped.to_string()),
        };
        if let Some(external) = mapped.as_ref().ok().filter(|a| is_public(a)) {
            return Reach::Public(*external);
        }
        let Some(endpoint) = self.transport.own() else {
            return Reach::Unmapped(self.unmapped.to_owned());
        };
        #[cfg(not(target_os = "fuchsia"))]
        let own_public = |addr: &iroh::EndpointAddr| addr.ip_addrs().copied().find(is_public);
        // On Fuchsia, only an address replies leave from; see reply_addr.
        #[cfg(target_os = "fuchsia")]
        let own_public = |addr: &iroh::EndpointAddr| {
            crate::reply_addr::dialable(addr.clone(), &endpoint.bound_sockets())
                .ip_addrs()
                .copied()
                .find(is_public)
        };
        let mut watch = endpoint.watch_addr();
        if self.iroh_maps {
            // iroh's mapping, if the router grants one, shows up among the
            // node's addresses.
            while own_public(&watch.get()).is_none() {
                let left = deadline.saturating_duration_since(n0_future::time::Instant::now());
                if n0_future::time::timeout(left, watch.updated())
                    .await
                    .is_err()
                {
                    break;
                }
            }
        }
        // A public address of the node's own: a host with no NAT in front.
        if let Some(public) = own_public(&watch.get()) {
            return Reach::Public(public);
        }
        match mapped {
            Ok(external) => Reach::BehindNat(external),
            Err(reason) => Reach::Unmapped(reason),
        }
    }

    /// Connects to `app` on the peer at `addr`. On failure, a configured
    /// [`Waker`] gets one chance to wake the peer before a single retry.
    ///
    /// When none of `addr`'s addresses can be reached from outside the peer's
    /// own network and it names no relay, connecting gives up after five
    /// seconds rather than iroh's thirty, and says so: the peer can only be
    /// reached from its own network.
    ///
    /// If the connection is lost later, say while a phone is out of signal
    /// for longer than QUIC's idle timeout, the client dials again the same
    /// way before its next request. So it does once the connection has heard
    /// nothing from the peer for 15 seconds, as after the system suspended
    /// the app in the background or the device slept: the peer has given it
    /// up by then, while this side cannot tell until a request goes unheard.
    pub async fn connect(&self, addr: impl Into<PeerAddr>, app: &str) -> Result<Client, Error> {
        let addr = addr.into();
        let conn = self
            .transport
            .dial(&addr, app, self.waker.as_deref())
            .await?;
        let remote = Arc::new(Remote {
            transport: self.transport.clone(),
            id: addr.id,
            addr: watch::Sender::new(addr),
            app: app.to_owned(),
            waker: self.waker.clone(),
            max_frame: self.max_frame,
            link: Mutex::new(Link::new(conn)),
            dialing: tokio::sync::Mutex::new(()),
            following: Mutex::new(None),
        });
        n0_future::task::spawn(look_at(Arc::downgrade(&remote)));
        Ok(Client {
            inner: Inner::Remote(remote),
            credential: None,
        })
    }

    /// Tells the node that the device's network may have changed, so that it
    /// looks for paths over the new network now instead of waiting for the old
    /// ones to time out. On Android, where native code cannot watch the
    /// network, call it from the platform's network callback; elsewhere iroh
    /// notices by itself. Calling it when nothing changed does no harm.
    pub async fn network_change(&self) {
        self.transport.network_change().await;
    }

    /// Where this node stands with its gateway, as it changes: `None` unless
    /// it was built [`behind_gateway`](NodeBuilder::behind_gateway).
    pub fn registration(&self) -> Option<watch::Receiver<Registration>> {
        self.uplink.as_ref().map(Uplink::registration)
    }

    /// The gateway's address as this node last heard it, and its changes:
    /// the gateway tells a registered back end its address and each change,
    /// so keep it and build the node with it next time. `None` unless the
    /// node was built [`behind_gateway`](NodeBuilder::behind_gateway).
    pub fn gateway_addr(&self) -> Option<watch::Receiver<PeerAddr>> {
        self.uplink.as_ref().map(Uplink::gateway_addr)
    }

    /// Finishes once the node's endpoint has closed: after
    /// [`shutdown`](Node::shutdown), or on its own when iroh gave up on the
    /// network under it. iroh does that for good when the one address a node
    /// is bound to goes away and there is no relay to fall back on, and the
    /// node stays unreachable after the address comes back. A program should
    /// then exit, so that whatever runs it starts it again. Only a node that
    /// serves notices by itself; one that only connects finds out from its
    /// failing connections.
    pub fn closed(&self) -> impl std::future::Future<Output = ()> + Send + 'static {
        self.transport.closed()
    }

    /// Stops serving, asks the router to stop forwarding the node's port, and
    /// closes the endpoint.
    pub async fn shutdown(self) {
        if let Some(mapper) = self.mapper {
            mapper.release().await;
        }
        drop(self.uplink);
        match (self.router, self.acceptor) {
            (Some(router), _) => {
                let _ = router.shutdown().await;
            }
            (None, Some(acceptor)) => acceptor.shutdown().await,
            (None, None) => self.transport.close().await,
        }
    }
}

/// Connects to `app` at `addr`, with `options` for this connection alone. On
/// failure, `waker` gets one chance to wake the peer before a single retry.
pub(crate) async fn dial(
    endpoint: &Endpoint,
    addr: &PeerAddr,
    app: &str,
    waker: Option<&dyn Waker>,
    options: ConnectOptions,
) -> Result<Connection, Error> {
    let target = addr.to_iroh();
    let alpn = crate::alpn(app);
    let local = only_local(addr);
    let connect = || async {
        let attempt = async {
            let connecting = endpoint
                .connect_with_opts(target.clone(), &alpn, options.clone())
                .await?;
            Ok::<_, ConnectError>(connecting.await?)
        };
        let done = if local {
            match n0_future::time::timeout(LOCAL_DIAL, attempt).await {
                Ok(done) => done,
                Err(_) => return Err(Failure::Unreached("timed out".to_owned())),
            }
        } else {
            attempt.await
        };
        done.map_err(|e| {
            if not_served(&e) {
                Failure::NotServed
            } else {
                Failure::Unreached(e.to_string())
            }
        })
    };
    let first = connect().await;
    match (first, waker) {
        (Ok(conn), _) => Ok(conn),
        (Err(first), Some(waker)) => {
            if waker.wake(addr, app).await {
                connect().await.map_err(|e| connect_error(addr, app, e))
            } else {
                Err(connect_error(addr, app, first))
            }
        }
        (Err(first), None) => Err(connect_error(addr, app, first)),
    }
}

/// Whether every way to reach `addr` stays inside the peer's own network: no
/// relay, and no address that devices elsewhere could dial.
fn only_local(addr: &PeerAddr) -> bool {
    addr.relays.is_empty() && !addr.addrs.iter().any(is_global)
}

/// Why dialing a peer failed: a [`ConnectFailure`], and what is known of it.
enum Failure {
    NotServed,
    Unreached(String),
}

/// Whether the peer ended the handshake because it does not serve the
/// application, rather than because it could not be reached.
fn not_served(e: &ConnectError) -> bool {
    matches!(
        e,
        ConnectError::Connecting {
            source: ConnectingError::ConnectionError {
                source: ConnectionError::ConnectionClosed(close),
                ..
            },
            ..
        } if close.error_code == TransportErrorCode::crypto(NO_APPLICATION_PROTOCOL)
    )
}

fn connect_error(addr: &PeerAddr, app: &str, failure: Failure) -> Error {
    let (failure, reason) = match failure {
        // It answered, so where it can be reached from is beside the point.
        Failure::NotServed => (
            ConnectFailure::NotServed,
            format!("it answered, but does not serve that app in wire format {WIRE_VERSION}"),
        ),
        Failure::Unreached(mut reason) => {
            if only_local(addr) {
                reason.push_str(
                    "; it has no address outside its own network and no relay, \
                     so only a device on that network can reach it",
                );
            }
            (ConnectFailure::Unreached, reason)
        }
    };
    Error::Connect {
        peer: addr.id.fmt_short(),
        app: app.to_owned(),
        failure,
        reason,
    }
}

/// A handle on one application's back end — on a peer, or in this process.
///
/// The front end does not care which: [`Client::call`] and [`Client::open`]
/// behave the same either way, with the same faults. That is what lets one app
/// switch between a back end on the device and one across the network by
/// configuration alone. Cheap to clone; requests run concurrently.
#[derive(Clone)]
pub struct Client {
    inner: Inner,
    credential: Option<Vec<u8>>,
}

#[derive(Clone)]
enum Inner {
    Remote(Arc<Remote>),
    Local { service: Arc<dyn Service> },
}

/// A back end on a peer: the connection to it, and what it takes to dial
/// again once that connection is lost.
struct Remote {
    transport: Transport,
    id: PeerId,
    /// The peer's address as last known: what it was dialed with, until the
    /// peer tells of a change. Dialed again from here.
    addr: watch::Sender<PeerAddr>,
    app: String,
    waker: Option<Arc<dyn Waker>>,
    max_frame: usize,
    /// The connection, and when it last heard from the peer.
    link: Mutex<Link>,
    /// Held while dialing, so that requests which find the connection lost
    /// at the same time dial once between them.
    dialing: tokio::sync::Mutex<()>,
    /// The connection whose address updates are being read, and what stops
    /// that reading: dropped with a newer connection, or with this.
    following: Mutex<Option<(usize, oneshot::Sender<()>)>>,
}

impl Remote {
    fn current(&self) -> Connection {
        lock(&self.link).conn.clone()
    }

    /// The connection for a new request, dialing again first if the last one
    /// was lost, or heard nothing from the peer for [`STALE`]. A request
    /// already under way when its connection is lost fails instead of being
    /// sent again, since it may have taken effect.
    async fn connection(&self) -> Result<Connection, CallError> {
        let (conn, fresh) = {
            let link = lock(&self.link);
            (link.conn.clone(), link.hearing.fresh(now()))
        };
        if conn.close_reason().is_none() {
            if fresh {
                return Ok(conn);
            }
            tracing::debug!(
                peer = %self.id.fmt_short(),
                "nothing heard on the connection for {} seconds, dialing again",
                STALE.as_secs()
            );
            conn.close(VarInt::from_u32(STALE_CODE), b"heard nothing for a while");
        }
        let _dialing = self.dialing.lock().await;
        let conn = self.current();
        if conn.close_reason().is_none() {
            // Another request dialed while this one waited.
            return Ok(conn);
        }
        let addr = self.addr.borrow().clone();
        let conn = self
            .transport
            .dial(&addr, &self.app, self.waker.as_deref())
            .await
            .map_err(|e| match e {
                // What the request itself would have been told.
                Error::Refused { fault, .. } => CallError::Fault(fault),
                e => CallError::Connect(e),
            })?;
        *lock(&self.link) = Link::new(conn.clone());
        Ok(conn)
    }

    /// Looks at the connection for datagrams from the peer (see [`look_at`]).
    fn look(&self) {
        lock(&self.link).look(now());
    }

    /// Starts reading the peer's address updates on `conn`, unless they are
    /// read there already. `header` asks for them, with the credential of the
    /// client whose request comes first.
    fn follow(self: &Arc<Self>, conn: &Connection, header: Header) {
        let mut following = lock(&self.following);
        if following
            .as_ref()
            .is_some_and(|(id, _)| *id == conn.stable_id())
        {
            return;
        }
        let (stop, stopped) = oneshot::channel();
        *following = Some((conn.stable_id(), stop));
        n0_future::task::spawn(read_addr_updates(
            Arc::downgrade(self),
            conn.clone(),
            header,
            self.max_frame,
            stopped,
        ));
    }

    /// Takes `addr` as the peer's address, if it is one.
    fn learn(&self, addr: PeerAddr) {
        // An empty address, say in the middle of a network change, says
        // nothing about where the peer will be.
        if addr.id != self.id || (addr.addrs.is_empty() && addr.relays.is_empty()) {
            return;
        }
        self.addr.send_if_modified(|known| {
            if *known == addr {
                return false;
            }
            tracing::debug!(peer = %self.id.fmt_short(), ?addr, "the peer's address changed");
            *known = addr;
            true
        });
    }
}

/// Runs `request` on `conn`, unless the connection hears nothing from its
/// peer for [`SILENCE`] meanwhile. Then the connection is closed, so that the
/// next request dials again, and this one fails rather than being sent again,
/// since it may have reached the peer before the peer went quiet.
pub(crate) async fn unless_silent<T>(
    conn: &Connection,
    request: impl std::future::Future<Output = Result<T, WireError>>,
) -> Result<T, WireError> {
    let silent = async {
        let mut heard = conn.stats().udp_rx.datagrams;
        let mut since = n0_future::time::Instant::now();
        loop {
            n0_future::time::sleep(Duration::from_secs(1)).await;
            let now = conn.stats().udp_rx.datagrams;
            if now != heard {
                (heard, since) = (now, n0_future::time::Instant::now());
            } else if since.elapsed() >= SILENCE {
                return;
            }
        }
    };
    tokio::select! {
        done = request => done,
        () = silent => {
            conn.close(VarInt::from_u32(SILENT), b"the peer went silent");
            Err(WireError::Stream(format!(
                "nothing heard from the peer for {} seconds; the next request dials again",
                SILENCE.as_secs()
            )))
        }
    }
}

/// Looks at `remote`'s connection every [`LOOK`] for datagrams from its peer,
/// for as long as the remote is in use.
async fn look_at(remote: Weak<Remote>) {
    loop {
        n0_future::time::sleep(LOOK).await;
        let Some(remote) = remote.upgrade() else {
            return;
        };
        remote.look();
    }
}

/// A remote's connection and its [`Hearing`], under one lock, so that the
/// two are replaced together: a look never counts one connection's datagrams
/// against another's, and a request never takes one connection with
/// another's hearing.
struct Link {
    conn: Connection,
    hearing: Hearing,
}

impl Link {
    /// A connection just made.
    fn new(conn: Connection) -> Self {
        let hearing = Hearing::new(conn.stats().udp_rx.datagrams, now());
        Link { conn, hearing }
    }

    /// Looks at the connection for datagrams from the peer.
    fn look(&mut self, now: (Instant, SystemTime)) {
        let rx = self.conn.stats().udp_rx.datagrams;
        self.hearing.look(rx, now);
    }
}

/// When a connection last heard from its peer, by looking at it every
/// [`LOOK`]. Times are kept on both clocks, since the monotonic one stops
/// while some devices sleep.
#[derive(Debug, Clone, Copy)]
struct Hearing {
    /// Datagrams received on the connection, at the last look.
    rx: u64,
    /// The last look.
    looked: (Instant, SystemTime),
    /// The last look that found new datagrams and came on time.
    heard: (Instant, SystemTime),
    /// Two looks came more than [`STALE`] apart: nothing heard on the
    /// connection counts from then on.
    lost: bool,
}

impl Hearing {
    /// A connection that has just heard from its peer: a new one.
    fn new(rx: u64, now: (Instant, SystemTime)) -> Self {
        Hearing {
            rx,
            looked: now,
            heard: now,
            lost: false,
        }
    }

    /// Looks again, finding `rx` datagrams received. Datagrams count as
    /// hearing from the peer only when this look came on time.
    ///
    /// Looks more than [`STALE`] apart mean that nothing ran here meanwhile,
    /// as when the system suspended the app. The peer may have given the
    /// connection up in that time, and datagrams found afterwards may have
    /// waited in the socket since before then, whether the first look on
    /// waking finds them or a later one does. So the connection is not
    /// trusted again. It is not closed here either: a reply to a request
    /// sent before may still be waiting to be read. The next request dials
    /// again ([`Remote::connection`]).
    ///
    /// Looks up to [`STALE`] apart do not lose the connection: the peer heard
    /// this side's keep-alive every five seconds until then, so it has gone
    /// at most 20 seconds without, short of the 30 it gives up after. What
    /// such a late look finds does not count, but the next look's does.
    fn look(&mut self, rx: u64, now: (Instant, SystemTime)) {
        let gap = since(self.looked, now);
        if gap > STALE {
            self.lost = true;
        } else if rx != self.rx && gap <= LOOK * 2 {
            self.heard = now;
        }
        self.rx = rx;
        self.looked = now;
    }

    /// Whether a new request may trust the connection.
    fn fresh(&self, now: (Instant, SystemTime)) -> bool {
        !self.lost && since(self.heard, now) <= STALE
    }
}

/// The time from `then` to `now`, the longer of the two clocks' answers.
pub(crate) fn since(then: (Instant, SystemTime), now: (Instant, SystemTime)) -> Duration {
    let monotonic = now.0.saturating_duration_since(then.0);
    let wall = now.1.duration_since(then.1).unwrap_or_default();
    monotonic.max(wall)
}

pub(crate) fn now() -> (Instant, SystemTime) {
    (Instant::now(), SystemTime::now())
}

pub(crate) fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Asks the peer on `conn` for [`ADDR_METHOD`] and keeps what it sends in
/// `remote`, until the peer stops sending, the connection ends, or `stopped`
/// fires. A peer from before address updates refuses the method, which ends
/// it at once.
async fn read_addr_updates(
    remote: Weak<Remote>,
    conn: Connection,
    header: Header,
    max_frame: usize,
    stopped: oneshot::Receiver<()>,
) {
    let read = async {
        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| WireError::Stream(e.to_string()))?;
        write_frame(&mut send, &header, max_frame).await?;
        send.finish()
            .map_err(|e| WireError::Stream(e.to_string()))?;
        if let Reply::Err(fault) = read_frame::<Reply>(&mut recv, max_frame).await? {
            return Err(WireError::Stream(format!("refused: {fault}")));
        }
        loop {
            let update: AddrWire = read_frame(&mut recv, max_frame).await?;
            let Some(remote) = remote.upgrade() else {
                return Ok(());
            };
            match update.to_addr() {
                Ok(addr) => remote.learn(addr),
                Err(e) => tracing::debug!(error = %e, "an address update that does not read"),
            }
        }
    };
    tokio::select! {
        ended = read => {
            if let Err(e) = ended {
                tracing::debug!(error = %e, "address updates ended");
            }
        }
        _ = stopped => {}
    }
}

impl std::fmt::Debug for Client {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.inner {
            Inner::Remote(remote) => f
                .debug_struct("Client")
                .field("peer", &remote.id.fmt_short().to_string())
                .finish(),
            Inner::Local { .. } => f
                .debug_struct("Client")
                .field("peer", &"in-process")
                .finish(),
        }
    }
}

/// Which way a connection's data goes. More kinds of path may come, so a
/// `match` on it needs a wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Route {
    /// Straight to the peer at this address: on the same network, or through
    /// NAT by hole punching.
    Direct(SocketAddr),
    /// Through this relay, which forwards packets it cannot read.
    Relay(RelayUrl),
}

/// Whether devices outside a node's network can reach it, as far as the node
/// can tell from inside. More cases may come, so a `match` on it needs a
/// wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub enum Reach {
    /// Devices anywhere can dial this public address: the router forwards it
    /// to the node, or it is the node's own.
    Public(SocketAddr),
    /// The router forwards a port, but from this address, which is not public
    /// itself: the home is behind its ISP's NAT (carrier-grade NAT) or behind
    /// a second router. Devices outside cannot reach the node without a relay.
    BehindNat(SocketAddr),
    /// No port is forwarded, for the reason given: port mapping is off (the
    /// default), or the router does not speak NAT-PMP or UPnP, has them
    /// turned off, or grants only permanent mappings. Devices outside cannot
    /// reach the node without a relay.
    Unmapped(String),
}

/// The path a connection uses at one moment. More fields may come.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct PathInfo {
    pub route: Route,
    /// QUIC's current estimate of the round-trip time on this path.
    pub rtt: Duration,
}

/// Size of the in-memory pipe behind an in-process `open`.
const LOCAL_PIPE: usize = 64 * 1024;

impl Client {
    /// A client for a back end linked into this process. No network, no key,
    /// no authorizer: the process is the trust boundary.
    pub fn in_process(service: impl Service) -> Client {
        Client::in_process_arc(Arc::new(service))
    }

    pub fn in_process_arc(service: Arc<dyn Service>) -> Client {
        Client {
            inner: Inner::Local { service },
            credential: None,
        }
    }

    /// A client for the back end registered under `app` with
    /// [`crate::register_local`], if there is one.
    pub fn local(app: &str) -> Option<Client> {
        crate::local::lookup(app).map(Client::in_process_arc)
    }

    /// Attaches a credential to every request from this client. Kuri Link does
    /// not read it; the server's [`Authorizer`] does. Ignored in-process.
    pub fn with_credential(mut self, credential: Vec<u8>) -> Self {
        self.credential = Some(credential);
        self
    }

    /// The peer's key, or `None` when the back end is in this process.
    pub fn peer(&self) -> Option<PeerId> {
        match &self.inner {
            Inner::Remote(remote) => Some(remote.id),
            Inner::Local { .. } => None,
        }
    }

    /// The back end's address as this client knows it: the one it was dialed
    /// with, replaced whenever the back end tells of a change. A back end
    /// tells a client its address after the client's first request, and again
    /// whenever it changes, say when the ISP gives the home a new IP. The
    /// client dials it from then on. Keep it, and connect to it next time.
    /// `None` in process.
    pub fn peer_addr(&self) -> Option<PeerAddr> {
        match &self.inner {
            Inner::Remote(remote) => Some(remote.addr.borrow().clone()),
            Inner::Local { .. } => None,
        }
    }

    /// Sees each new value of [`Client::peer_addr`], to keep it as it
    /// changes. The receiver's `changed()` fails once every clone of this
    /// client is gone. `None` in process.
    pub fn peer_addr_updates(&self) -> Option<watch::Receiver<PeerAddr>> {
        match &self.inner {
            Inner::Remote(remote) => Some(remote.addr.subscribe()),
            Inner::Local { .. } => None,
        }
    }

    /// The connection for a request to a remote back end, which also starts
    /// reading the back end's address updates there.
    async fn connection(&self, remote: &Arc<Remote>) -> Result<Connection, CallError> {
        let conn = remote.connection().await?;
        remote.follow(&conn, self.header(Op::Open, ADDR_METHOD, Value::Null));
        Ok(conn)
    }

    /// The path requests to a remote back end use now: direct or through a
    /// relay, with its round-trip time. `None` in process, while the
    /// connection has no path selected, or once it is lost; the next request
    /// then dials again.
    ///
    /// A snapshot: iroh moves a connection from a relay to a direct path once
    /// hole punching succeeds, and back when the network changes.
    pub fn path(&self) -> Option<PathInfo> {
        let Inner::Remote(remote) = &self.inner else {
            return None;
        };
        let conn = remote.current();
        if conn.close_reason().is_some() {
            return None;
        }
        let paths = conn.paths();
        let path = paths.iter().find(|p| p.is_selected())?;
        let route = match path.remote_addr() {
            TransportAddr::Ip(addr) => Route::Direct(*addr),
            TransportAddr::Relay(url) => Route::Relay(RelayUrl::from_iroh(url.clone())),
            _ => return None,
        };
        Some(PathInfo {
            route,
            rtt: path.rtt(),
        })
    }

    fn header(&self, op: Op, method: &str, args: Value) -> Header {
        Header::new(op, method, args, self.credential.clone())
    }

    /// Sends `args` to `method` and waits for its single reply.
    pub async fn call(&self, method: &str, args: Value) -> Result<Value, CallError> {
        match &self.inner {
            Inner::Local { service } => service
                .clone()
                .call(in_process_caller(), method.to_owned(), args)
                .await
                .map_err(|e| CallError::Fault(fault_of(e))),
            Inner::Remote(remote) => {
                let max_frame = remote.max_frame;
                let header = self.header(Op::Call, method, args);
                let conn = self.connection(remote).await?;
                let reply = unless_silent(&conn, async {
                    let (mut send, mut recv) = conn
                        .open_bi()
                        .await
                        .map_err(|e| WireError::Stream(e.to_string()))?;
                    write_frame(&mut send, &header, max_frame).await?;
                    send.finish()
                        .map_err(|e| WireError::Stream(e.to_string()))?;
                    read_frame::<Reply>(&mut recv, max_frame).await
                })
                .await?;
                match reply {
                    Reply::Ok(value) => Ok(value),
                    Reply::Err(fault) => Err(fault.into()),
                }
            }
        }
    }

    /// [`Client::call`] with typed arguments and result.
    pub async fn call_typed<A, R>(&self, method: &str, args: &A) -> Result<R, CallError>
    where
        A: Serialize + ?Sized,
        R: DeserializeOwned,
    {
        let args = to_value(args).map_err(|e| CallError::Decode(e.to_string()))?;
        let out = self.call(method, args).await?;
        from_value(out).map_err(|e| CallError::Decode(e.to_string()))
    }

    /// Opens a raw byte stream to `method`, once the back end accepts it.
    pub async fn open(&self, method: &str, args: Value) -> Result<Duplex, CallError> {
        match &self.inner {
            Inner::Local { service } => {
                let run = service
                    .clone()
                    .accept_open(in_process_caller(), method.to_owned(), args)
                    .await
                    .map_err(|e| CallError::Fault(fault_of(e)))?;
                let (ours, theirs) = Duplex::pipe(LOCAL_PIPE);
                n0_future::task::spawn(run(theirs));
                Ok(ours)
            }
            Inner::Remote(remote) => {
                let max_frame = remote.max_frame;
                let header = self.header(Op::Open, method, args);
                let conn = self.connection(remote).await?;
                // Only until the back end accepts: the stream is then the
                // app's, and may stay quiet for as long as the app likes.
                let (send, recv, reply) = unless_silent(&conn, async {
                    let (mut send, mut recv) = conn
                        .open_bi()
                        .await
                        .map_err(|e| WireError::Stream(e.to_string()))?;
                    write_frame(&mut send, &header, max_frame).await?;
                    match read_frame::<Reply>(&mut recv, max_frame).await {
                        Ok(reply) => Ok((send, recv, Ok(reply))),
                        Err(e) => match reset_with(&mut recv) {
                            Some(code) => Ok((send, recv, Err(code))),
                            None => Err(e),
                        },
                    }
                })
                .await?;
                match reply {
                    Ok(Reply::Ok(_)) => Ok(Duplex::quic(send, recv)),
                    Ok(Reply::Err(fault)) => Err(fault.into()),
                    // Only a stream that was accepted is reset; one refused
                    // ends with the fault. The reset overtook the acceptance,
                    // so this is a stream that failed at once, which is how a
                    // back end in this process shows it.
                    Err(code) => Ok(Duplex::quic_reset(send, recv, code)),
                }
            }
        }
    }
}

/// The code `recv` was reset with, if that is why a read just failed. A
/// gateway that lost the back end cannot tell whether the stream had been
/// accepted, so its code does not count.
fn reset_with(recv: &mut iroh::endpoint::RecvStream) -> Option<u32> {
    match n0_future::future::now_or_never(recv.received_reset()) {
        Some(Ok(Some(code))) => Some(code_of(code)).filter(|code| *code != STREAM_BROKEN),
        _ => None,
    }
}

fn in_process_caller() -> Caller {
    Caller {
        origin: Origin::InProcess,
        claims: Value::Null,
    }
}

/// Serves one application: accepts streams, authorizes each request, and
/// dispatches it.
#[derive(Clone)]
pub(crate) struct AppHandler {
    pub(crate) app: Arc<str>,
    pub(crate) target: Target,
    pub(crate) authorizer: Arc<dyn Authorizer>,
    /// This node's address, for [`ADDR_METHOD`].
    pub(crate) own: watch::Receiver<PeerAddr>,
    /// The statements this node takes, for [`SPEAK_METHOD`].
    pub(crate) statements: Statements,
    pub(crate) max_frame: usize,
    pub(crate) max_streams: u32,
}

/// What answers an application's requests.
#[derive(Clone)]
pub(crate) enum Target {
    /// A service in this process.
    Service(Arc<dyn Service>),
    /// A gateway's door for back ends: pairing, which this service answers,
    /// and registering.
    Door(Arc<dyn Service>, Gateway),
    /// The back end that registered the application with this gateway.
    Forward(Gateway),
}

/// Where a node can be reached, kept current until the node closes: what
/// iroh knows, plus the relays the node was told to use, which iroh lists only
/// once it has connected to them. On Fuchsia, as in [`Node::addr`], without
/// the device's own addresses that replies would not leave from; see
/// `reply_addr`. Held by the node's address updates instead of the endpoint
/// itself, which would keep the node's sockets open.
fn own_addr(endpoint: &Endpoint, relays: Arc<[RelayUrl]>) -> watch::Receiver<PeerAddr> {
    #[cfg(target_os = "fuchsia")]
    let sockets = endpoint.bound_sockets();
    let own = move |addr: &iroh::EndpointAddr| {
        #[cfg(target_os = "fuchsia")]
        let addr = &crate::reply_addr::dialable(addr.clone(), &sockets);
        let mut own = PeerAddr::from_iroh(addr);
        own.relays.extend(relays.iter().cloned());
        own
    };
    let mut iroh_addr = endpoint.watch_addr();
    let (tx, rx) = watch::channel(own(&iroh_addr.get()));
    let closed = endpoint.closed();
    n0_future::task::spawn(async move {
        let follow = async {
            while let Ok(addr) = iroh_addr.updated().await {
                tx.send_if_modified(|known| {
                    let now = own(&addr);
                    let changed = *known != now;
                    *known = now;
                    changed
                });
            }
        };
        tokio::select! {
            _ = follow => {}
            _ = closed => {}
        }
    });
    rx
}

impl std::fmt::Debug for AppHandler {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AppHandler")
            .field("app", &self.app)
            .finish()
    }
}

impl ProtocolHandler for AppHandler {
    async fn accept(&self, conn: Connection) -> Result<(), AcceptError> {
        let transport = PeerId::from_iroh(conn.remote_id());
        let speaker = Speaker::new(self.statements.clone(), transport);
        let places = Arc::new(Places::new(self.max_streams));
        while let Ok((send, recv)) = conn.accept_bi().await {
            let this = self.clone();
            let (conn, places, speaker) = (conn.clone(), places.clone(), speaker.clone());
            n0_future::task::spawn(async move {
                if let Err(e) = this
                    .serve_stream(&speaker, &conn, &places, send, recv)
                    .await
                {
                    tracing::debug!(app = %this.app, peer = %transport.fmt_short(), error = %e, "request failed");
                }
            });
        }
        Ok(())
    }
}

impl AppHandler {
    async fn serve_stream(
        &self,
        speaker: &Arc<Speaker>,
        conn: &Connection,
        places: &Places,
        mut send: iroh::endpoint::SendStream,
        mut recv: iroh::endpoint::RecvStream,
    ) -> Result<(), WireError> {
        let max = self.max_frame;
        let Some(header) = read_header(&mut send, &mut recv, max).await? else {
            return Ok(());
        };

        // At a door, where a key pairs or registers itself, no key speaks for
        // another.
        let door = matches!(self.target, Target::Door(..)) || &*self.app == PAIR_APP;
        if header.op == Op::Open && header.method == SPEAK_METHOD && !door {
            return speaker.hear(conn, header.args, send, recv, max).await;
        }
        let Some(peer) = speaker.peer(conn) else {
            return Ok(());
        };
        let request = AuthRequest {
            peer,
            app: &self.app,
            method: &header.method,
            credential: header.cred.as_deref().map(|c| c.as_slice()),
        };
        let (caller, standing) = match Standing::ask(&self.authorizer, request, header.op).await {
            Ok(admitted) => admitted,
            Err(denied) => {
                return refuse(&mut send, Fault::new(FaultCode::Denied, denied.0), max).await
            }
        };
        if header.op == Op::Open && header.method == ADDR_METHOD {
            return self.send_addr(request, send, std::future::pending()).await;
        }
        if let Target::Door(_, gateway) = &self.target {
            if header.op == Op::Open && header.method == crate::gateway::REGISTER_METHOD {
                return gateway.register(self, peer, conn, header.args, send).await;
            }
        }
        if header.method.starts_with(RESERVED_PREFIX) {
            let fault = fault_of(AppError::NoSuchMethod(header.method));
            return refuse(&mut send, fault, max).await;
        }

        places.let_in(conn);
        let mut request = Request {
            caller,
            header,
            send,
            recv,
            max,
            standing,
            place: None,
        };
        if !request.placed(places).await? {
            return Ok(());
        }
        match &self.target {
            Target::Service(service) | Target::Door(service, _) => {
                dispatch(service.clone(), request).await
            }
            Target::Forward(gateway) => gateway.forward(&self.app, request).await,
        }
    }
}

/// Reads a request's header, or answers the fault that keeps it from being
/// read and returns `None`.
pub(crate) async fn read_header(
    send: &mut iroh::endpoint::SendStream,
    recv: &mut iroh::endpoint::RecvStream,
    max: usize,
) -> Result<Option<Header>, WireError> {
    let header: Header = match read_frame(recv, max).await {
        Ok(header) => header,
        Err(e) => {
            refuse(send, Fault::new(FaultCode::BadRequest, e.to_string()), max).await?;
            return Ok(None);
        }
    };
    if header.v != WIRE_VERSION {
        let fault = Fault::new(
            FaultCode::UnsupportedVersion,
            format!(
                "wire version {} (this server speaks {WIRE_VERSION})",
                header.v
            ),
        );
        refuse(send, fault, max).await?;
        return Ok(None);
    }
    Ok(Some(header))
}

/// Runs an authorized request on `service` and answers it. Ends it once its
/// caller may no longer have it; what the service does for it runs on, and
/// finds its stream ended.
pub(crate) async fn dispatch(service: Arc<dyn Service>, request: Request) -> Result<(), WireError> {
    let Request {
        caller,
        header,
        mut send,
        mut recv,
        max,
        mut standing,
        place: _place,
    } = request;
    match header.op {
        Op::Call => {
            let mut call = service.call(caller, header.method, header.args);
            let reply = tokio::select! {
                biased;
                lost = standing.lost() => {
                    n0_future::task::spawn(call);
                    return lost.end(&mut send, &mut recv, false, max).await;
                }
                reply = &mut call => match reply {
                    Ok(value) => Reply::Ok(value),
                    Err(e) => Reply::Err(fault_of(e)),
                },
            };
            let answer = async {
                write_frame(&mut send, &reply, max).await?;
                let finished = send.finish();
                // A large answer may be on its way for a while.
                let _ = send.stopped().await;
                finished.map_err(|e| WireError::Stream(e.to_string()))
            };
            let lost = tokio::select! {
                biased;
                lost = standing.lost() => lost,
                answered = answer => return answered,
            };
            lost.end(&mut send, &mut recv, true, max).await
        }
        Op::Open => {
            let mut accept = service.accept_open(caller, header.method, header.args);
            let accepted = tokio::select! {
                biased;
                lost = standing.lost() => {
                    n0_future::task::spawn(accept);
                    return lost.end(&mut send, &mut recv, false, max).await;
                }
                accepted = &mut accept => accepted,
            };
            let run = match accepted {
                Ok(run) => run,
                Err(e) => return refuse(&mut send, fault_of(e), max).await,
            };
            write_frame(&mut send, &Reply::Ok(Value::Null), max).await?;
            let (io, lent) = Duplex::lend(send, recv);
            n0_future::task::spawn(run(io));
            tokio::select! {
                biased;
                lost = standing.lost() => lent.cut(lost.code()),
                // Later than the handler, if it left the stream to another
                // task or the caller is slow to read.
                () = lent.over() => {}
            }
            Ok(())
        }
    }
}

impl AppHandler {
    /// Serves [`ADDR_METHOD`]: this node's address now, then each change of
    /// it, while the caller listens, its authorizer still admits it, and
    /// `until` has not finished.
    pub(crate) async fn send_addr(
        &self,
        request: AuthRequest<'_>,
        mut send: iroh::endpoint::SendStream,
        until: impl std::future::Future<Output = ()>,
    ) -> Result<(), WireError> {
        tokio::pin!(until);
        let max = self.max_frame;
        write_frame(&mut send, &Reply::Ok(Value::Null), max).await?;
        let mut own = self.own.clone();
        loop {
            let now = own.borrow_and_update().clone();
            write_frame(&mut send, &AddrWire::new(&now), max).await?;
            // Leave as soon as the caller stops listening or the node closes;
            // otherwise wait for a change, then a moment more, so that a
            // burst of changes goes out as one.
            tokio::select! {
                changed = own.changed() => {
                    if changed.is_err() {
                        break;
                    }
                }
                _ = send.stopped() => return Ok(()),
                _ = &mut until => break,
            }
            tokio::select! {
                _ = n0_future::time::sleep(ADDR_UPDATE_GAP) => {}
                _ = send.stopped() => return Ok(()),
                _ = &mut until => break,
            }
            // A device unpaired meanwhile hears of no more changes.
            if self.authorizer.authorize(request).await.is_err() {
                break;
            }
        }
        send.finish().map_err(|e| WireError::Stream(e.to_string()))
    }
}

pub(crate) async fn refuse(
    send: &mut iroh::endpoint::SendStream,
    fault: Fault,
    max: usize,
) -> Result<(), WireError> {
    write_frame(send, &Reply::Err(fault), max).await?;
    send.finish().map_err(|e| WireError::Stream(e.to_string()))
}

pub(crate) fn fault_of(e: AppError) -> Fault {
    match e {
        AppError::NoSuchMethod(m) => Fault::new(FaultCode::NoSuchMethod, m),
        AppError::BadArgs(m) => Fault::new(FaultCode::BadRequest, m),
        AppError::Failed(m) => Fault::new(FaultCode::App, m),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// `secs` after `start` on both clocks.
    fn at(start: (Instant, SystemTime), secs: u64) -> (Instant, SystemTime) {
        let d = Duration::from_secs(secs);
        (start.0 + d, start.1 + d)
    }

    #[test]
    fn a_connection_that_keeps_hearing_its_peer_stays_trusted() {
        let start = now();
        let mut hearing = Hearing::new(10, start);
        for (i, secs) in (5..=60).step_by(5).enumerate() {
            hearing.look(11 + i as u64, at(start, secs));
        }
        assert!(hearing.fresh(at(start, 61)));
    }

    #[test]
    fn a_connection_that_hears_nothing_is_dialed_again() {
        let start = now();
        let mut hearing = Hearing::new(10, start);
        for secs in (5..=20).step_by(5) {
            hearing.look(10, at(start, secs));
        }
        assert!(hearing.fresh(at(start, 15)));
        assert!(!hearing.fresh(at(start, 16)));
    }

    /// The app was suspended for five minutes: the datagrams found on waking
    /// waited in the socket, and the peer gave the connection up meanwhile.
    #[test]
    fn datagrams_found_after_a_suspension_do_not_count() {
        let start = now();
        let mut hearing = Hearing::new(10, start);
        hearing.look(11, at(start, 5));
        hearing.look(14, at(start, 305));
        assert!(!hearing.fresh(at(start, 305)));
        // A request before the first look after waking finds it stale too.
        let mut hearing = Hearing::new(10, start);
        hearing.look(11, at(start, 5));
        assert!(!hearing.fresh(at(start, 305)));
        // Nor does what is heard from then on count: those datagrams too may
        // have waited in the socket.
        hearing.look(14, at(start, 305));
        hearing.look(15, at(start, 310));
        assert!(!hearing.fresh(at(start, 311)));
    }

    /// Waking, the late look comes before the datagrams that waited in the
    /// socket are counted, and the next one finds them.
    #[test]
    fn datagrams_counted_after_the_late_look_do_not_count_either() {
        let start = now();
        let mut hearing = Hearing::new(10, start);
        hearing.look(11, at(start, 5));
        hearing.look(11, at(start, 305));
        hearing.look(14, at(start, 310));
        assert!(!hearing.fresh(at(start, 311)));
    }

    /// The app was suspended for 12 seconds, less than [`STALE`]: the peer,
    /// kept hearing from this side until then, still has the connection, and
    /// what is heard after the late look counts.
    #[test]
    fn a_short_suspension_keeps_the_connection() {
        let start = now();
        let mut hearing = Hearing::new(10, start);
        hearing.look(11, at(start, 5));
        hearing.look(12, at(start, 17));
        assert!(!hearing.fresh(at(start, 21)));
        hearing.look(13, at(start, 22));
        assert!(hearing.fresh(at(start, 23)));
    }

    /// A device whose monotonic clock stopped while it slept: the wall clock
    /// still tells how long it was away.
    #[test]
    fn a_device_that_slept_does_not_trust_the_connection() {
        let start = now();
        let mut hearing = Hearing::new(10, start);
        hearing.look(11, at(start, 5));
        let woke = (
            start.0 + Duration::from_secs(6),
            start.1 + Duration::from_secs(600),
        );
        assert!(!hearing.fresh(woke));
    }

    /// Dialing again replaces the connection and its hearing together, so a
    /// look or a request after it sees the new connection with its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_redial_replaces_the_connection_and_its_hearing_together() {
        let loopback: SocketAddr = (Ipv4Addr::LOCALHOST, 0).into();
        let key = NodeKey::generate();
        let server = Node::builder()
            .relays(Relays::None)
            .bind_addr(loopback)
            .authorizer(crate::hooks::Allowlist::new([key.public()]))
            .serve(
                "test/1",
                crate::service::Methods::new().unary("echo", |_, args| async move { Ok(args) }),
            )
            .bind()
            .await
            .unwrap();
        let client_node = Node::builder()
            .secret_key(key)
            .relays(Relays::None)
            .bind_addr(loopback)
            .bind()
            .await
            .unwrap();
        let client = client_node
            .connect(server.bound_addr(), "test/1")
            .await
            .unwrap();
        let Inner::Remote(remote) = &client.inner else {
            panic!("a peer's client is remote");
        };
        let hi = Value::Text("hi".into());
        assert_eq!(client.call("echo", hi.clone()).await.unwrap(), hi);

        let old = remote.current();
        lock(&remote.link).hearing.lost = true;
        let new = remote.connection().await.unwrap();
        assert_ne!(new.stable_id(), old.stable_id(), "dialed again");
        assert!(old.close_reason().is_some(), "the old connection is closed");
        {
            let mut link = lock(&remote.link);
            assert_eq!(link.conn.stable_id(), new.stable_id());
            assert!(link.hearing.fresh(now()), "the new connection's hearing");
            // The connection may take in a datagram between two readings of
            // its count, so the look's reading lies between the two.
            let before = new.stats().udp_rx.datagrams;
            link.look(now());
            let after = new.stats().udp_rx.datagrams;
            assert!(
                (before..=after).contains(&link.hearing.rx),
                "looked at the new connection"
            );
        }
        assert_eq!(client.call("echo", hi.clone()).await.unwrap(), hi);

        client_node.shutdown().await;
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_bind_address_is_the_only_socket() {
        let node = Node::builder()
            .relays(Relays::None)
            .bind_addr("127.0.0.1:0".parse().unwrap())
            .bind()
            .await
            .unwrap();
        let sockets = node.transport.own().unwrap().bound_sockets();
        assert_eq!(sockets.len(), 1, "bound {sockets:?}");
        assert_eq!(sockets[0].ip(), std::net::Ipv4Addr::LOCALHOST);
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_port_is_bound_on_every_interface_of_both_families() {
        // A free port, found by binding and letting go.
        let port = std::net::UdpSocket::bind("0.0.0.0:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let node = Node::builder()
            .port(port)
            .port_mapping(false)
            .bind()
            .await
            .unwrap();
        let sockets = node.transport.own().unwrap().bound_sockets();
        assert!(
            sockets
                .iter()
                .all(|s| s.port() == port && s.ip().is_unspecified()),
            "bound {sockets:?}"
        );
        assert!(sockets.iter().any(SocketAddr::is_ipv4), "bound {sockets:?}");
        node.shutdown().await;
    }

    /// Binds a back end that asks the NAT-PMP router `nat_pmp`, if it asks
    /// any router at all.
    async fn back_end(builder: NodeBuilder, nat_pmp: &tokio::net::UdpSocket) -> Node {
        let SocketAddr::V4(router) = nat_pmp.local_addr().unwrap() else {
            unreachable!()
        };
        NodeBuilder {
            nat_pmp: Some(router),
            ..builder
        }
        .serve("echo", crate::Methods::new())
        .bind()
        .await
        .unwrap()
    }

    /// Whether `router` hears anything within so many seconds.
    async fn heard(router: &tokio::net::UdpSocket, seconds: u64) -> bool {
        let mut buf = [0u8; 64];
        tokio::time::timeout(Duration::from_secs(seconds), router.recv_from(&mut buf))
            .await
            .is_ok()
    }

    #[tokio::test]
    async fn a_node_asks_no_router_unless_told_to() {
        let router = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let node = back_end(Node::builder(), &router).await;
        assert!(
            !heard(&router, 1).await,
            "a default back end asked the router"
        );
        assert!(node.mapper.is_none() && !node.iroh_maps);
        assert_eq!(
            node.reach(Duration::from_secs(1)).await,
            Reach::Unmapped("port mapping is off".into())
        );
        node.shutdown().await;

        // Nor does a node that serves nothing, which would leave it to iroh.
        let node = Node::builder().bind().await.unwrap();
        assert!(node.mapper.is_none() && !node.iroh_maps);
        node.shutdown().await;

        // Told to, the same back end does ask.
        let node = back_end(Node::builder().port_mapping(true), &router).await;
        // This ends as soon as it did, which takes long on a busy machine only.
        assert!(
            heard(&router, 20).await,
            "the back end did not ask the router"
        );
        assert!(!node.iroh_maps);
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_node_uses_mdns_only_when_told_to() {
        // On every interface, where mDNS would run.
        let mdns = |node: &Node| {
            node.transport
                .own()
                .unwrap()
                .address_lookup()
                .unwrap()
                .len()
        };
        let node = Node::builder()
            .serve("echo", crate::Methods::new())
            .bind()
            .await
            .unwrap();
        assert_eq!(mdns(&node), 0, "a default back end uses mDNS");
        node.shutdown().await;

        let node = Node::builder().bind().await.unwrap();
        assert_eq!(mdns(&node), 0, "a default front end uses mDNS");
        node.shutdown().await;

        let node = Node::builder()
            .local_discovery(true)
            .serve("echo", crate::Methods::new())
            .bind()
            .await
            .unwrap();
        assert_eq!(mdns(&node), 1, "told to, the back end does not use mDNS");
        node.shutdown().await;
    }

    #[tokio::test]
    async fn a_back_end_on_loopback_says_at_once_that_it_is_unmapped() {
        let node = Node::builder()
            .bind_addr("127.0.0.1:0".parse().unwrap())
            .port_mapping(true)
            .serve("echo", crate::Methods::new())
            .bind()
            .await
            .unwrap();
        assert!(node.mapper.is_none(), "a router cannot forward to loopback");
        let start = std::time::Instant::now();
        assert_eq!(
            node.reach(Duration::from_secs(5)).await,
            Reach::Unmapped("no IPv4 socket that a router can forward to".into())
        );
        assert!(
            start.elapsed() < Duration::from_secs(1),
            "{:?}",
            start.elapsed()
        );
        node.shutdown().await;
    }

    #[tokio::test]
    async fn closed_finishes_when_the_endpoint_closes_and_not_before() {
        let node = Node::builder()
            .bind_addr("127.0.0.1:0".parse().unwrap())
            .serve("echo", crate::Methods::new())
            .bind()
            .await
            .unwrap();
        let mut closed = Box::pin(node.closed());
        assert!(
            tokio::time::timeout(Duration::from_millis(100), &mut closed)
                .await
                .is_err(),
            "closed while the endpoint was open"
        );
        node.shutdown().await;
        tokio::time::timeout(Duration::from_secs(5), closed)
            .await
            .expect("still open after shutdown");
    }
}
