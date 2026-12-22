//! Pairing: one-time tickets that turn into lasting entries in a [`PeerSet`].
//!
//! A back end issues a [`Ticket`]: its address and a one-time token that
//! expires. A front end gets the ticket out of band, usually by scanning a QR
//! code, dials the address and calls `pair` with the token. The back end
//! spends the token and admits the key the handshake proved. From then on that
//! key is admitted like any paired peer, and the ticket is worthless.
//!
//! A device that can reach the back end only through a relay, such as a web
//! page, cannot redeem an ordinary ticket: a relay that carries only paired
//! keys refuses it before it gets there. For such a device the back end
//! issues a ticket with a temporary key ([`Pairing::issue_with_key`]). The
//! device connects *as* that key, which the back end lets the relay carry
//! while the ticket is live, and calls `pair-key` to pair its own long-term
//! key, which it proves by a signature. The temporary key is admitted to that
//! one method once, and never paired itself.

use std::collections::HashMap;
use std::fmt;
use std::str::FromStr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use ciborium::Value;
use serde::{Deserialize, Serialize};
use tokio::sync::watch;

use crate::addr::{NodeKey, PeerAddr, PeerId};
use crate::gateway::GATEWAY_APP;
use crate::hooks::{AuthRequest, Authorizer, Caller, Denied, Origin};
use crate::node::{CallError, Error, Node, Relays};
use crate::peers::PeerSet;
use crate::peers::{not_paired, PairedAs, Person, Role, Scope, WebOrigin};
use crate::service::{AppError, Service};
use crate::signer::SignError;
use crate::transport::Transport;
use crate::BoxFuture;

/// The application a node with pairing serves for redeeming tickets (ALPN
/// `kuri-link/<v>/pair`). Reserved: such a node refuses to bind if it is also
/// asked to serve an application of this name.
pub const PAIR_APP: &str = "pair";

/// The method of [`PAIR_APP`] that pairs the key the caller connected with.
pub const PAIR_METHOD: &str = "pair";

/// The method of [`PAIR_APP`] that pairs another key, which the caller proves
/// by a signature. Only a ticket's temporary key may call it, once.
pub const PAIR_KEY_METHOD: &str = "pair-key";

/// Opens every message a `pair-key` signature covers, so that such a
/// signature means nothing anywhere else.
const PAIR_KEY_DOMAIN: &[u8] = b"kuri-link/pair-key/v1\0";

const TICKET_PREFIX: &str = "KURI-LINK:";
const TICKET_VERSION: u32 = 1;

/// The longest a ticket stays redeemable. A ticket is meant to be shown and
/// scanned on the spot; one that lingers is a standing invitation.
const MAX_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// The longest a ticket with a temporary key stays redeemable. Such a ticket
/// works from anywhere a relay reaches, not only where its QR code is shown.
const MAX_KEYED_TTL: Duration = Duration::from_secs(60 * 60);

/// A one-time pairing secret: 128 random bits. `Debug` never shows them.
#[derive(Clone, Copy, PartialEq, Eq, Hash)]
pub struct PairToken([u8; 16]);

impl PairToken {
    fn generate() -> Self {
        let mut bytes = [0u8; 16];
        getrandom::fill(&mut bytes).expect("the operating system's random source failed");
        PairToken(bytes)
    }

    /// The bytes a front end presents as its credential when redeeming.
    pub fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }
}

impl fmt::Debug for PairToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PairToken(..)")
    }
}

/// What a pairing QR code carries: where the back end is, a one-time token,
/// and, for a device that reaches the back end only through a relay, a
/// temporary key to connect with.
///
/// The text form is `KURI-LINK:` followed by base32, characters a QR code's
/// alphanumeric mode encodes compactly. Reading it back accepts lower case and
/// ignores whitespace. Until it is redeemed or expires, the text is a secret:
/// whoever presents it first can pair. Passed in a link, it belongs after the
/// `#`, which a browser never sends to a server.
///
/// Tickets come from [`Pairing::issue`], [`Pairing::issue_with_key`] and
/// parsing; more fields may come, so code outside this crate does not build
/// one field by field. `Debug` shows neither the token nor the key's secret.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub struct Ticket {
    pub addr: PeerAddr,
    pub token: PairToken,
    /// The temporary key of a ticket from [`Pairing::issue_with_key`]: a
    /// device connects as this key to call `pair-key`. `None` in an ordinary
    /// ticket, and in one an older reader made.
    pub key: Option<NodeKey>,
}

impl PartialEq for Ticket {
    fn eq(&self, other: &Ticket) -> bool {
        self.addr == other.addr
            && self.token == other.token
            && self.key.as_ref().map(NodeKey::to_bytes) == other.key.as_ref().map(NodeKey::to_bytes)
    }
}

impl Eq for Ticket {}

/// The CBOR inside a ticket's text. Named keys, like the wire format, so a
/// later version can add fields that this one ignores.
#[derive(Serialize, Deserialize)]
struct TicketWire {
    v: u32,
    id: serde_bytes::ByteBuf,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    ip: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    relay: Vec<String>,
    token: serde_bytes::ByteBuf,
    /// The temporary secret key. Readers before it ignore it, and redeem the
    /// ticket the ordinary way.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    tkey: Option<serde_bytes::ByteBuf>,
}

/// Why a ticket's text could not be read.
#[derive(Debug, Clone, thiserror::Error)]
#[error("not a pairing ticket: {0}")]
pub struct TicketError(String);

impl Ticket {
    /// The ticket's name: what a home's setup keeps of it, to ask the back
    /// end whether it was redeemed and by whom ([`Pairing::ticket`]), or to
    /// withdraw it ([`Pairing::withdraw`]). Hashed from the token, so it
    /// pairs nothing and says nothing of the token.
    pub fn id(&self) -> String {
        ticket_id(&self.token)
    }
}

/// What [`Ticket::id`] says: 32 lower-case hex digits.
fn ticket_id(token: &PairToken) -> String {
    let mut hasher = blake3::Hasher::new_derive_key("kuri-link 2026-12 ticket id");
    hasher.update(token.as_bytes());
    data_encoding::HEXLOWER.encode(&hasher.finalize().as_bytes()[..16])
}

/// Where a ticket stands, by its [`Ticket::id`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TicketState {
    /// Not yet redeemed, and not expired.
    Live,
    /// Presented by a device, which is being paired now: soon `Redeemed`,
    /// or `Gone` if the pairing fails.
    Redeeming,
    /// Redeemed: the key it paired.
    Redeemed(PeerId),
    /// Expired, withdrawn, or never issued here; or redeemed more than a day
    /// ago, or before the back end last started.
    Gone,
}

/// How long [`Pairing::ticket`] remembers whom a ticket paired.
const REDEEMED_KEPT: Duration = Duration::from_secs(24 * 60 * 60);
/// How long a ticket presented at the door is `Redeeming` at most: a device
/// that presented it and never called the method has given up by then.
const REDEEMING_AT_MOST: Duration = Duration::from_secs(2 * 60);

impl fmt::Display for Ticket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let wire = TicketWire {
            v: TICKET_VERSION,
            id: serde_bytes::ByteBuf::from(self.addr.id.as_bytes().to_vec()),
            ip: self.addr.addrs.iter().map(|a| a.to_string()).collect(),
            relay: self.addr.relays.iter().map(|u| u.to_string()).collect(),
            token: serde_bytes::ByteBuf::from(self.token.0.to_vec()),
            tkey: self
                .key
                .as_ref()
                .map(|key| serde_bytes::ByteBuf::from(key.to_bytes().to_vec())),
        };
        let mut cbor = Vec::new();
        ciborium::into_writer(&wire, &mut cbor).map_err(|_| fmt::Error)?;
        let text = data_encoding::BASE32_NOPAD.encode(&cbor);
        write!(f, "{TICKET_PREFIX}{text}")
    }
}

impl FromStr for Ticket {
    type Err = TicketError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let text = s
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_uppercase();
        let body = text
            .strip_prefix(TICKET_PREFIX)
            .ok_or_else(|| TicketError(format!("it does not start with {TICKET_PREFIX}")))?;
        let cbor = data_encoding::BASE32_NOPAD
            .decode(body.as_bytes())
            .map_err(|e| TicketError(format!("base32: {e}")))?;
        let wire: TicketWire = ciborium::from_reader(cbor.as_slice())
            .map_err(|e| TicketError(format!("cbor: {e}")))?;
        if wire.v != TICKET_VERSION {
            return Err(TicketError(format!(
                "version {} (this build reads {TICKET_VERSION})",
                wire.v
            )));
        }
        let addr = PeerAddr::from_parts(&wire.id, &wire.ip, &wire.relay)
            .map_err(|e| TicketError(e.to_string()))?;
        let token: [u8; 16] = wire
            .token
            .as_slice()
            .try_into()
            .map_err(|_| TicketError("the token is not 16 bytes".into()))?;
        let key = match wire.tkey {
            None => None,
            Some(bytes) => {
                let bytes: [u8; 32] = bytes
                    .as_slice()
                    .try_into()
                    .map_err(|_| TicketError("the temporary key is not 32 bytes".into()))?;
                Some(NodeKey::from_bytes(&bytes))
            }
        };
        Ok(Ticket {
            addr,
            token: PairToken(token),
            key,
        })
    }
}

/// Issues pairing tickets and turns redeemed ones into entries in a [`PeerSet`].
///
/// Install it with [`NodeBuilder::pairing`](crate::NodeBuilder::pairing). The
/// node then serves [`PAIR_APP`], whose one method adds the caller's proven
/// key to the set. A live ticket's token admits its holder to that method and
/// nothing else, and is spent the moment it is presented there, whether or
/// not the pairing then succeeds, so a ticket admits one device at most.
///
/// Tickets live only in memory: a restart withdraws every one. Cheap to
/// clone; clones share tickets and peers.
#[derive(Clone)]
pub struct Pairing {
    peers: PeerSet,
    tokens: Arc<Mutex<HashMap<PairToken, Outstanding>>>,
    /// The tickets redeemed lately, by name: the key each paired, and when;
    /// and those presented at the door whose pairing is under way.
    redeemed: Redeemed,
    /// The application whose method `pair` redeems a ticket: [`PAIR_APP`],
    /// or a gateway's own door for back ends.
    door: &'static str,
}

/// A ticket not yet redeemed, as the back end keeps it. Of a temporary key
/// only the public half is kept; the secret half is only in the ticket.
#[derive(Clone)]
struct Outstanding {
    expires: Instant,
    /// Who issued the ticket: the key in its address.
    issuer: PeerId,
    temporary: Option<PeerId>,
    /// What the device that redeems it may use.
    scope: Scope,
    /// What the device that redeems it is paired as.
    pairs: Pairs,
}

/// What a ticket pairs its device as.
#[derive(Clone, Debug, PartialEq)]
enum Pairs {
    /// As tickets did before roles: a new device as a preview one, `person`'s
    /// if named; one already paired keeps what it is, and its person unless
    /// one is named.
    Kept(Option<Person>),
    /// As this, which a device already paired must already be.
    As(PairedAs),
}

impl Outstanding {
    fn live(&self) -> bool {
        self.expires > Instant::now()
    }
}

impl Pairing {
    /// Pairing that adds each redeemed ticket's holder to `peers`.
    pub fn new(peers: PeerSet) -> Self {
        Pairing::with_door(peers, PAIR_APP)
    }

    pub(crate) fn with_door(peers: PeerSet, door: &'static str) -> Self {
        Pairing {
            peers,
            tokens: Arc::default(),
            redeemed: Arc::default(),
            door,
        }
    }

    /// The paired peers: what pairing adds to, and what to remove a device
    /// from to unpair it.
    pub fn peers(&self) -> &PeerSet {
        &self.peers
    }

    /// Issues a ticket for the back end at `addr`, usually [`Node::addr`],
    /// good for one device within `ttl`. `ttl` is capped at a day.
    pub fn issue(&self, addr: PeerAddr, ttl: Duration) -> Ticket {
        self.issue_scoped(addr, ttl, Scope::all())
    }

    /// As [`Pairing::issue`], for a device that may use only what `scope`
    /// names. The scope lives with the ticket on this side; the ticket itself
    /// does not carry it.
    ///
    /// A device already paired that redeems the ticket gets its scope in
    /// place of the one it had, never a merge of the two: a device that had
    /// everything and redeems a read-only ticket is read-only from then on.
    /// To give it everything again, have it redeem a ticket from
    /// [`Pairing::issue`].
    pub fn issue_scoped(&self, addr: PeerAddr, ttl: Duration, scope: Scope) -> Ticket {
        self.issue_for(addr, ttl, scope, None)
    }

    /// As [`Pairing::issue_scoped`], for `person`'s device: the device that
    /// redeems it is kept as theirs (see [`PeerSet::insert_for`]). With no
    /// `person`, a device already paired stays whose it was.
    pub fn issue_for(
        &self,
        addr: PeerAddr,
        ttl: Duration,
        scope: Scope,
        person: Option<Person>,
    ) -> Ticket {
        self.outstanding(addr, ttl.min(MAX_TTL), None, scope, Pairs::Kept(person))
    }

    /// As [`Pairing::issue_scoped`], for a device paired as `paired`: a
    /// device with a role, perhaps a person's, a service's client, or an
    /// agent. A key already paired redeems it only if it is already paired as
    /// the same service, as the same agent for the same person, or with the
    /// same role (see [`PeerSet::insert_as`]); the ticket is spent either
    /// way. A `paired` that [`PairedAs::check`] refuses pairs nothing.
    pub fn issue_as(
        &self,
        addr: PeerAddr,
        ttl: Duration,
        scope: Scope,
        paired: PairedAs,
    ) -> Ticket {
        self.outstanding(addr, ttl.min(MAX_TTL), None, scope, Pairs::As(paired))
    }

    /// Issues a ticket that carries a temporary key, for a device that can
    /// reach the back end at `addr` only through a relay, such as a web page.
    /// Good for one device within `ttl`, capped at an hour.
    ///
    /// While the ticket is live, [`Pairing::carries`] says yes to its
    /// temporary key, so a relay that asks can carry it. The key is admitted
    /// to `pair-key` alone, once, and is never paired itself. An older
    /// device ignores the key and redeems the ticket the ordinary way, with
    /// its own key; that too spends the temporary one.
    pub fn issue_with_key(&self, addr: PeerAddr, ttl: Duration) -> Ticket {
        self.issue_with_key_scoped(addr, ttl, Scope::all())
    }

    /// As [`Pairing::issue_with_key`], for a device that may use only what
    /// `scope` names.
    pub fn issue_with_key_scoped(&self, addr: PeerAddr, ttl: Duration, scope: Scope) -> Ticket {
        self.issue_with_key_for(addr, ttl, scope, None)
    }

    /// As [`Pairing::issue_with_key_scoped`], for `person`'s device.
    pub fn issue_with_key_for(
        &self,
        addr: PeerAddr,
        ttl: Duration,
        scope: Scope,
        person: Option<Person>,
    ) -> Ticket {
        self.keyed(addr, ttl, scope, Pairs::Kept(person))
    }

    /// As [`Pairing::issue_with_key_scoped`], for a device paired as
    /// `paired`, as [`Pairing::issue_as`] says.
    pub fn issue_with_key_as(
        &self,
        addr: PeerAddr,
        ttl: Duration,
        scope: Scope,
        paired: PairedAs,
    ) -> Ticket {
        self.keyed(addr, ttl, scope, Pairs::As(paired))
    }

    fn keyed(&self, addr: PeerAddr, ttl: Duration, scope: Scope, pairs: Pairs) -> Ticket {
        let key = NodeKey::generate();
        let mut ticket = self.outstanding(
            addr,
            ttl.min(MAX_KEYED_TTL),
            Some(key.public()),
            scope,
            pairs,
        );
        ticket.key = Some(key);
        ticket
    }

    fn outstanding(
        &self,
        addr: PeerAddr,
        ttl: Duration,
        temporary: Option<PeerId>,
        scope: Scope,
        pairs: Pairs,
    ) -> Ticket {
        let token = PairToken::generate();
        let now = Instant::now();
        let mut tokens = self.tokens();
        tokens.retain(|_, ticket| ticket.expires > now);
        tokens.insert(
            token,
            Outstanding {
                expires: now + ttl,
                issuer: addr.id,
                temporary,
                scope,
                pairs,
            },
        );
        Ticket {
            addr,
            token,
            key: None,
        }
    }

    /// Whether `key` is the temporary key of a ticket still live: whom a
    /// relay that asks the back end may carry, besides the paired peers.
    pub fn carries(&self, key: &PeerId) -> bool {
        self.tokens()
            .values()
            .any(|ticket| ticket.live() && ticket.temporary == Some(*key))
    }

    /// Whether a relay may carry `key` on a connection whose `Origin` header
    /// said `origin`, or that had none: a paired peer reached from there
    /// (see [`PeerSet::relays`]), or the temporary key of a ticket still live
    /// for a device that would be. A ticket from before roles pairs a device
    /// that may live in any web page.
    pub fn relays(&self, key: &PeerId, origin: Option<&str>) -> bool {
        self.peers.relays(key, origin)
            || self.tokens().values().any(|ticket| {
                ticket.live()
                    && ticket.temporary == Some(*key)
                    && match &ticket.pairs {
                        Pairs::As(paired) => paired.reached_from(origin),
                        Pairs::Kept(_) => true,
                    }
            })
    }

    /// Where the ticket named `id` ([`Ticket::id`]) stands.
    pub fn ticket(&self, id: &str) -> TicketState {
        let live = self
            .tokens()
            .iter()
            .any(|(token, ticket)| ticket.live() && ticket_id(token) == id);
        if live {
            return TicketState::Live;
        }
        let mut redeemed = lock(&self.redeemed);
        redeemed.prune();
        if let Some((key, _)) = redeemed.paired.get(id) {
            TicketState::Redeemed(*key)
        } else if redeemed.pairing.contains_key(id) {
            TicketState::Redeeming
        } else {
            TicketState::Gone
        }
    }

    /// Withdraws the ticket named `id` ([`Ticket::id`]). Returns whether it
    /// could still have been redeemed.
    pub fn withdraw(&self, id: &str) -> bool {
        let mut tokens = self.tokens();
        let found = tokens
            .iter()
            .find(|(token, _)| ticket_id(token) == id)
            .map(|(token, ticket)| (*token, ticket.live()));
        match found {
            Some((token, live)) => {
                tokens.remove(&token);
                live
            }
            None => false,
        }
    }

    /// Withdraws `ticket`. Returns whether it could still have been redeemed.
    pub fn revoke(&self, ticket: &Ticket) -> bool {
        let removed = self.tokens().remove(&ticket.token);
        removed.is_some_and(|ticket| ticket.live())
    }

    /// Withdraws every ticket not yet redeemed.
    pub fn revoke_all(&self) {
        self.tokens().clear();
    }

    /// Spends `token`. Returns its ticket if it was live.
    fn redeem(&self, token: &[u8]) -> Option<(PairToken, Outstanding)> {
        let token = PairToken(<[u8; 16]>::try_from(token).ok()?);
        self.tokens()
            .remove(&token)
            .filter(Outstanding::live)
            .map(|ticket| (token, ticket))
    }

    fn tokens(&self) -> MutexGuard<'_, HashMap<PairToken, Outstanding>> {
        self.tokens
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// The service behind [`PAIR_APP`].
    pub(crate) fn service(&self) -> PairService {
        PairService {
            peers: self.peers.clone(),
            redeemed: self.redeemed.clone(),
        }
    }
}

impl fmt::Debug for Pairing {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Pairing")
            .field("peers", &self.peers)
            .field("outstanding_tickets", &self.tokens().len())
            .finish()
    }
}

impl Authorizer for Pairing {
    fn authorize<'a>(&'a self, req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>> {
        // Past the door, the peer set alone decides: it reads a key's scope
        // and person at once, so an unpairing between the two never admits
        // a request as no one's.
        if req.app != self.door {
            return self.peers.authorize(req);
        }
        // Presented at the pairing door, a token is spent whatever happens
        // next, so one ticket can never admit a second device.
        let ticket = if req.method == PAIR_METHOD || req.method == PAIR_KEY_METHOD {
            req.credential.and_then(|token| self.redeem(token))
        } else {
            None
        };
        let claims = if req.method == PAIR_KEY_METHOD {
            // Only the ticket's own temporary key, which the handshake proved,
            // and the method learns which ticket it came with.
            ticket
                .filter(|(_, ticket)| ticket.temporary == Some(req.peer))
                .map(|(token, ticket)| pair_key_claims(&ticket, &token))
                .ok_or_else(|| not_paired(&req.peer))
        } else {
            // A temporary key never pairs itself: it would outlive its ticket.
            // A redeemed ticket hands its scope to the method; a device
            // already paired may call the door without one, and keeps its own.
            match ticket.filter(|(_, ticket)| ticket.temporary != Some(req.peer)) {
                Some((token, ticket)) => Ok(scope_claims(&ticket, ticket_id(&token))),
                None if self.peers.stands(&req.peer) => Ok(Value::Null),
                None => Err(not_paired(&req.peer)),
            }
        };
        if let Some(id) = claims.as_ref().ok().and_then(claimed_ticket) {
            let mut redeemed = lock(&self.redeemed);
            redeemed.prune();
            redeemed.pairing.insert(id, Instant::now());
        }
        Box::pin(async move {
            claims.map(|claims| Caller {
                origin: Origin::Peer(req.peer),
                claims,
            })
        })
    }

    fn changes(&self) -> Vec<watch::Receiver<()>> {
        self.peers.changes()
    }
}

/// What a `pair-key` signature covers, fixed-length fields after a domain
/// string: who issued the ticket, so the signature is worth nothing at
/// another back end; the temporary key and the token, so it is worth nothing
/// with another ticket; and the key being paired, which the signature proves.
pub(crate) fn pair_key_message(
    issuer: &PeerId,
    temporary: &PeerId,
    token: &[u8; 16],
    key: &PeerId,
) -> Vec<u8> {
    let mut message = Vec::with_capacity(PAIR_KEY_DOMAIN.len() + 32 + 32 + 16 + 32);
    message.extend_from_slice(PAIR_KEY_DOMAIN);
    message.extend_from_slice(issuer.as_bytes());
    message.extend_from_slice(temporary.as_bytes());
    message.extend_from_slice(token);
    message.extend_from_slice(key.as_bytes());
    message
}

/// What the door tells `pair` about the ticket its caller presented: the
/// scope the device is to have, and whose it is if the ticket says.
fn scope_claims(ticket: &Outstanding, id: String) -> Value {
    let mut claims = vec![
        (Value::Text("scope".into()), scope_value(&ticket.scope)),
        (Value::Text("ticket".into()), Value::Text(id)),
    ];
    claims.extend(pairs_entries(ticket));
    Value::Map(claims)
}

/// What the ticket pairs its device as, in the door's claims: `person` for
/// a ticket from before roles; `role`, and `person` if named, for a device;
/// `service` for a service; `agent`, and the `person` it acts for, for an
/// agent.
fn pairs_entries(ticket: &Outstanding) -> Vec<(Value, Value)> {
    let text = |s: &str| Value::Text(s.into());
    match &ticket.pairs {
        Pairs::Kept(person) => person
            .iter()
            .map(|p| (text("person"), text(p.as_str())))
            .collect(),
        Pairs::As(PairedAs::Device {
            role,
            person,
            origin,
        }) => person
            .iter()
            .map(|p| (text("person"), text(p.as_str())))
            .chain([(text("role"), text(role.as_str()))])
            .chain(origin.iter().map(|o| (text("origin"), text(o.as_str()))))
            .collect(),
        Pairs::As(PairedAs::Service(name)) => vec![(text("service"), text(name.as_str()))],
        Pairs::As(PairedAs::Agent { name, acts_for }) => vec![
            (text("agent"), text(name.as_str())),
            (text("person"), text(acts_for.as_str())),
        ],
    }
}

/// A scope as the door hands it on: null for everything, else its rules,
/// none of them for nothing.
fn scope_value(scope: &Scope) -> Value {
    if scope.is_all() {
        Value::Null
    } else {
        Value::Array(scope.rules().map(|r| Value::Text(r.into())).collect())
    }
}

/// The scope in the door's claims: `None` for null claims, which the door
/// gives a device already paired that presented no ticket. A ticket's
/// claims are a map with exactly one `scope`. The door writes them from a
/// checked scope, so anything else is a bug, and it fails the pairing rather
/// than pairing more than meant.
fn claimed_scope(claims: &Value) -> Result<Option<(Scope, Pairs)>, AppError> {
    let malformed = || AppError::Failed("the ticket's scope is malformed".into());
    let entries = match claims {
        Value::Null => return Ok(None),
        Value::Map(entries) => entries,
        _ => return Err(malformed()),
    };
    let mut scopes = entries.iter().filter_map(|(k, v)| match k {
        Value::Text(k) if k == "scope" => Some(v),
        _ => None,
    });
    let (Some(value), None) = (scopes.next(), scopes.next()) else {
        return Err(malformed());
    };
    let scope = match value {
        Value::Null => Scope::all(),
        Value::Array(rules) => {
            let rules = rules
                .iter()
                .map(|rule| rule.as_text().map(str::to_owned))
                .collect::<Option<Vec<String>>>()
                .ok_or_else(malformed)?;
            if rules.is_empty() {
                Scope::none()
            } else {
                Scope::only(rules).map_err(|_| malformed())?
            }
        }
        _ => return Err(malformed()),
    };
    // At most one of each, and each well formed: the door wrote them from
    // checked ones.
    let one = |key: &str| -> Result<Option<&str>, AppError> {
        let mut found = entries.iter().filter_map(|(k, v)| match k {
            Value::Text(k) if k == key => Some(v),
            _ => None,
        });
        match (found.next(), found.next()) {
            (None, _) => Ok(None),
            (Some(Value::Text(text)), None) => Ok(Some(text.as_str())),
            _ => Err(malformed()),
        }
    };
    let name = |text: &str| Person::new(text).map_err(|_| malformed());
    let person = one("person")?.map(name).transpose()?;
    let role = one("role")?
        .map(|r| r.parse::<Role>().map_err(|_| malformed()))
        .transpose()?;
    let origin = one("origin")?
        .map(|o| WebOrigin::new(o).map_err(|_| malformed()))
        .transpose()?;
    let agent = one("agent")?.map(name).transpose()?;
    let pairs = match (one("service")?, role, origin) {
        (None, None, None) if agent.is_some() => Pairs::As(PairedAs::Agent {
            name: agent.expect("there is one"),
            acts_for: person.ok_or_else(malformed)?,
        }),
        _ if agent.is_some() => return Err(malformed()),
        (Some(service), None, None) if person.is_none() => {
            Pairs::As(PairedAs::Service(name(service)?))
        }
        (Some(_), _, _) => return Err(malformed()),
        (None, Some(role), origin) => Pairs::As(PairedAs::Device {
            role,
            person,
            origin,
        }),
        (None, None, None) => Pairs::Kept(person),
        (None, None, Some(_)) => return Err(malformed()),
    };
    if let Pairs::As(paired) = &pairs {
        paired.check().map_err(|_| malformed())?;
    }
    Ok(Some((scope, pairs)))
}

/// What the door tells `pair-key` about the ticket its caller presented.
fn pair_key_claims(ticket: &Outstanding, token: &PairToken) -> Value {
    let mut claims = vec![
        (Value::Text("scope".into()), scope_value(&ticket.scope)),
        (Value::Text("ticket".into()), Value::Text(ticket_id(token))),
        (
            Value::Text("issuer".into()),
            Value::Bytes(ticket.issuer.as_bytes().to_vec()),
        ),
        (
            Value::Text("token".into()),
            Value::Bytes(token.as_bytes().to_vec()),
        ),
    ];
    claims.extend(pairs_entries(ticket));
    Value::Map(claims)
}

/// The `name` entry of a CBOR map, as `N` bytes.
fn field<const N: usize>(map: &Value, name: &str) -> Option<[u8; N]> {
    let Value::Map(entries) = map else {
        return None;
    };
    entries.iter().find_map(|(k, v)| match (k, v) {
        (Value::Text(k), Value::Bytes(v)) if k == name => v.as_slice().try_into().ok(),
        _ => None,
    })
}

/// Adds a key to the peer set. Reached only by a caller the pairing
/// admitted: already paired, holding a live token it has just spent, or, for
/// `pair-key`, connected as the temporary key of the ticket it presented.
pub(crate) struct PairService {
    peers: PeerSet,
    redeemed: Redeemed,
}

/// Tickets redeemed lately, by name: the key each paired, and when; and
/// those presented at the door whose pairing is under way, since when.
type Redeemed = Arc<Mutex<Redemptions>>;

#[derive(Default)]
struct Redemptions {
    paired: HashMap<String, (PeerId, Instant)>,
    pairing: HashMap<String, Instant>,
}

impl Redemptions {
    fn prune(&mut self) {
        self.paired
            .retain(|_, (_, at)| at.elapsed() < REDEEMED_KEPT);
        self.pairing
            .retain(|_, at| at.elapsed() < REDEEMING_AT_MOST);
    }
}

/// Ends a ticket's `Redeeming` however its pairing ends: as `Redeemed` if
/// [`Pairing::finish`] said whom it paired, else as `Gone`.
struct Finishing {
    redeemed: Redeemed,
    id: Option<String>,
    paired: Option<PeerId>,
}

impl Drop for Finishing {
    fn drop(&mut self) {
        let Some(id) = self.id.take() else {
            return;
        };
        let mut redeemed = lock(&self.redeemed);
        redeemed.pairing.remove(&id);
        if let Some(peer) = self.paired {
            redeemed.prune();
            redeemed.paired.insert(id, (peer, Instant::now()));
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// The name of the ticket the door's claims came with, if one did.
fn claimed_ticket(claims: &Value) -> Option<String> {
    let Value::Map(entries) = claims else {
        return None;
    };
    entries.iter().find_map(|(k, v)| match (k, v) {
        (Value::Text(k), Value::Text(id)) if k == "ticket" => Some(id.clone()),
        _ => None,
    })
}

impl PairService {
    /// The key `pair-key` pairs: the one its arguments name, if their
    /// signature proves it for this ticket.
    fn proven_key(caller: &Caller, args: &Value) -> Result<PeerId, AppError> {
        let temporary = caller
            .peer()
            .ok_or_else(|| AppError::Failed("only a peer can pair".into()))?;
        let (Some(issuer), Some(token)) = (
            field::<32>(&caller.claims, "issuer"),
            field::<16>(&caller.claims, "token"),
        ) else {
            return Err(AppError::Failed(
                "pair-key needs a ticket's temporary key".into(),
            ));
        };
        let issuer = PeerId::from_bytes(&issuer)
            .map_err(|_| AppError::Failed("pair-key needs a ticket's temporary key".into()))?;
        let (Some(key), Some(sig)) = (field::<32>(args, "key"), field::<64>(args, "sig")) else {
            return Err(AppError::BadArgs(
                "pair-key takes {key: 32 bytes, sig: 64 bytes}".into(),
            ));
        };
        let key = PeerId::from_bytes(&key).map_err(|e| AppError::BadArgs(e.to_string()))?;
        if key == temporary {
            return Err(AppError::Failed(
                "the long-term key cannot be the temporary one".into(),
            ));
        }
        if !key.verify(&pair_key_message(&issuer, &temporary, &token, &key), &sig) {
            return Err(AppError::Failed(
                "the signature does not prove the key".into(),
            ));
        }
        Ok(key)
    }
}

impl Service for PairService {
    fn call(
        self: Arc<Self>,
        caller: Caller,
        method: String,
        args: Value,
    ) -> BoxFuture<'static, Result<Value, AppError>> {
        Box::pin(async move {
            let mut finishing = Finishing {
                redeemed: self.redeemed.clone(),
                id: claimed_ticket(&caller.claims),
                paired: None,
            };
            let peer = match method.as_str() {
                PAIR_METHOD => caller
                    .peer()
                    .ok_or_else(|| AppError::Failed("only a peer can pair".into()))?,
                PAIR_KEY_METHOD => PairService::proven_key(&caller, &args)?,
                _ => return Err(AppError::NoSuchMethod(method)),
            };
            let Some((scope, pairs)) = claimed_scope(&caller.claims)? else {
                // Already paired, presenting no ticket: nothing to store, and
                // nothing is ever added this way, so a device unpaired a
                // moment ago is not brought back.
                return if method == PAIR_METHOD && self.peers.contains(&peer) {
                    Ok(Value::Null)
                } else {
                    Err(AppError::Failed("no ticket was presented".into()))
                };
            };
            // The set may write a file and sync it; keep that off the runtime.
            let peers = self.peers.clone();
            let stored = crate::rt::spawn_blocking(move || match pairs {
                Pairs::Kept(person) => peers.insert_for(peer, scope, person),
                Pairs::As(paired) => peers.insert_as(peer, scope, paired),
            })
            .await
            .map_err(|e| e.to_string())
            .and_then(|inserted| inserted.map_err(|e| e.to_string()));
            match stored {
                Ok(_) => {
                    finishing.paired = Some(peer);
                    Ok(Value::Null)
                }
                Err(e) => Err(AppError::Failed(format!("storing the pairing: {e}"))),
            }
        })
    }
}

/// Why pairing with a back end failed. More cases may come, so a `match` on
/// it needs a wildcard arm.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum PairError {
    /// The back end could not be reached.
    #[error(transparent)]
    Connect(#[from] Error),
    /// The back end refused the ticket (spent, expired, withdrawn, or never
    /// issued: [`FaultCode::Denied`](crate::FaultCode::Denied)), or the
    /// request failed on the way.
    #[error("pairing: {0}")]
    Call(#[from] CallError),
    /// This node's [`identity`](crate::NodeBuilder::identity) could not sign.
    #[error(transparent)]
    Signing(#[from] SignError),
    /// The ticket has no temporary key, and a node with an
    /// [`identity`](crate::NodeBuilder::identity) pairs only by one: an
    /// ordinary ticket pairs the key that a device connects as, which is no
    /// long-term one here. The ticket was not presented, and is still good.
    #[error(
        "this ticket is for a device that connects as its own key; a web page pairs with a \
         ticket for a browser, which carries a temporary key"
    )]
    NoTemporaryKey,
}

impl Node {
    /// Redeems `ticket` with the back end that issued it, which from then on
    /// admits this node's key. Returns the back end's address, to keep and
    /// pass to [`Node::connect`] later.
    ///
    /// A ticket with a temporary key is redeemed through a second, short-lived
    /// node bound to that key and to the ticket's relays: it calls `pair-key`
    /// with this node's key and signature, and shuts down. That works where
    /// only a relay reaches the back end.
    pub async fn pair(&self, ticket: &Ticket) -> Result<PeerAddr, PairError> {
        match &ticket.key {
            None => self.redeem(ticket, PAIR_APP).await,
            Some(temporary) => self.redeem_by_key(ticket, temporary).await,
        }
    }

    async fn redeem_by_key(
        &self,
        ticket: &Ticket,
        temporary: &NodeKey,
    ) -> Result<PeerAddr, PairError> {
        let me = self.transport().signer();
        let message = pair_key_message(
            &ticket.addr.id,
            &temporary.public(),
            ticket.token.as_bytes(),
            &me.id(),
        );
        let signature = me.sign(&message).await?;
        let args = Value::Map(vec![
            (
                Value::Text("key".into()),
                Value::Bytes(me.id().as_bytes().to_vec()),
            ),
            (Value::Text("sig".into()), Value::Bytes(signature.to_vec())),
        ]);
        let relays = &ticket.addr.relays;
        let door = Node::builder()
            .secret_key(temporary.clone())
            .relays(if relays.is_empty() {
                Relays::None
            } else {
                Relays::Custom(relays.iter().cloned().collect())
            })
            .bind()
            .await?;
        let called = async {
            let client = door
                .connect(ticket.addr.clone(), PAIR_APP)
                .await?
                .with_credential(ticket.token.as_bytes().to_vec());
            client.call(PAIR_KEY_METHOD, args).await?;
            Ok::<_, PairError>(())
        }
        .await;
        door.shutdown().await;
        called.map(|()| ticket.addr.clone())
    }

    /// Redeems `ticket`, which a gateway's [`Gateway::pairing`] issued, so
    /// that the gateway admits this node as a back end. Returns the gateway's
    /// address, to keep and pass to
    /// [`NodeBuilder::behind_gateway`](crate::NodeBuilder::behind_gateway).
    /// A node built behind that gateway already dials it again at once.
    ///
    /// [`Gateway::pairing`]: crate::Gateway::pairing
    pub async fn pair_gateway(&self, ticket: &Ticket) -> Result<PeerAddr, PairError> {
        let gateway = self.redeem(ticket, GATEWAY_APP).await?;
        if let Some(uplink) = &self.uplink {
            uplink.retry();
        }
        Ok(gateway)
    }

    async fn redeem(&self, ticket: &Ticket, door: &str) -> Result<PeerAddr, PairError> {
        if matches!(self.transport(), Transport::Speaking(_)) {
            return Err(PairError::NoTemporaryKey);
        }
        let client = self
            .connect(ticket.addr.clone(), door)
            .await?
            .with_credential(ticket.token.as_bytes().to_vec());
        client.call(PAIR_METHOD, Value::Null).await?;
        Ok(ticket.addr.clone())
    }
}

#[cfg(test)]
mod tests {

    #[test]
    fn claims_without_exactly_one_valid_scope_pair_nothing() {
        let text = |s: &str| Value::Text(s.into());
        assert!(matches!(claimed_scope(&Value::Null), Ok(None)));
        let one = Value::Map(vec![(text("scope"), Value::Array(vec![text("pub/get")]))]);
        assert_eq!(
            claimed_scope(&one).unwrap(),
            Some((Scope::only(["pub/get"]).unwrap(), Pairs::Kept(None)))
        );
        let theirs = Value::Map(vec![
            (text("scope"), Value::Null),
            (text("person"), text("ana")),
        ]);
        assert_eq!(
            claimed_scope(&theirs).unwrap(),
            Some((Scope::all(), Pairs::Kept(Some(Person::new("ana").unwrap()))))
        );
        let device = Value::Map(vec![
            (text("scope"), Value::Null),
            (text("person"), text("ana")),
            (text("role"), text("setup")),
        ]);
        assert_eq!(
            claimed_scope(&device).unwrap(),
            Some((
                Scope::all(),
                Pairs::As(PairedAs::device(
                    Role::Setup,
                    Some(Person::new("ana").unwrap())
                ))
            ))
        );
        let service = Value::Map(vec![
            (text("scope"), Value::Null),
            (text("service"), text("setup")),
        ]);
        assert_eq!(
            claimed_scope(&service).unwrap(),
            Some((
                Scope::all(),
                Pairs::As(PairedAs::Service(Person::new("setup").unwrap()))
            ))
        );
        for bad in [
            vec![(text("role"), text("service"))],
            vec![(text("role"), text("app")), (text("role"), text("app"))],
            vec![
                (text("service"), text("setup")),
                (text("role"), text("app")),
            ],
            vec![
                (text("service"), text("setup")),
                (text("person"), text("ana")),
            ],
            vec![(text("service"), text("Setup"))],
            vec![(text("agent"), text("tinker"))],
            vec![
                (text("agent"), text("tinker")),
                (text("person"), text("ana")),
                (text("role"), text("app")),
            ],
            vec![
                (text("agent"), text("tinker")),
                (text("person"), text("ana")),
                (text("service"), text("setup")),
            ],
        ] {
            let claims = Value::Map([vec![(text("scope"), Value::Null)], bad].concat());
            assert!(claimed_scope(&claims).is_err(), "{claims:?}");
        }
        let none = Value::Map(vec![(text("issuer"), Value::Bytes(vec![0; 32]))]);
        let twice = Value::Map(vec![
            (text("scope"), Value::Null),
            (text("scope"), Value::Array(vec![text("pub/get")])),
        ]);
        let bad = Value::Map(vec![(text("scope"), Value::Array(vec![text("a/b/c")]))]);
        let nothing = Value::Map(vec![(text("scope"), Value::Array(vec![]))]);
        assert_eq!(
            claimed_scope(&nothing).unwrap(),
            Some((Scope::none(), Pairs::Kept(None)))
        );
        let two_persons = Value::Map(vec![
            (text("scope"), Value::Null),
            (text("person"), text("ana")),
            (text("person"), text("bo")),
        ]);
        let bad_person = Value::Map(vec![
            (text("scope"), Value::Null),
            (text("person"), text("Ana")),
        ]);
        for claims in [none, twice, bad, two_persons, bad_person, text("x")] {
            assert!(claimed_scope(&claims).is_err(), "{claims:?}");
        }
    }

    use super::*;
    use crate::addr::{NodeKey, PeerId};

    // Written by the first version of pairing, which spoke iroh's types
    // directly. Peer files and tickets already in use must keep reading the
    // same way, whatever carries them.
    const PEER: &str = "ea4a6c63e29c520abef5507b132ec5f9954776aebebe7b92421eea691446d22c";
    const TICKET: &str = "KURI-LINK:UVQXMALCNFSFQIHKJJWGHYU4KIFL55KQPMJS5RPZSVDXNLV6XZ5ZEQQ65JURIRWSFRRGS4ECOAYTSMROGAXDELRUGA5DIMJSGM2HIWZSGAYDCOTEMI4DUORUGBOTUNBRGIZTIZLSMVWGC6MBPANGQ5DUOBZTULZPOJSWYYLZFZSXQYLNOBWGKLTPOJTS6ZLUN5VWK3SQCEIRCEIRCEIRCEIRCEIRCEIRCE";
    const BARE: &str = "KURI-LINK:UNQXMALCNFSFQIHKJJWGHYU4KIFL55KQPMJS5RPZSVDXNLV6XZ5ZEQQ65JURIRWSFRSXI33LMVXFAIRCEIRCEIRCEIRCEIRCEIRCEIQ";

    #[test]
    fn keys_and_tickets_read_and_write_as_they_always_have() {
        let id = NodeKey::from_bytes(&[7; 32]).public();
        assert_eq!(id.to_string(), PEER);
        assert_eq!(PEER.parse::<PeerId>().unwrap(), id);
        assert_eq!(PEER.to_uppercase().parse::<PeerId>().unwrap(), id);

        let addr = PeerAddr::new(id)
            .with_addr("192.0.2.40:41234".parse().unwrap())
            .with_addr("[2001:db8::40]:41234".parse().unwrap())
            .with_relay("https://relay.example.org".parse().unwrap());
        let ticket = Ticket {
            addr,
            token: PairToken([0x11; 16]),
            key: None,
        };
        assert_eq!(ticket.to_string(), TICKET);
        assert_eq!(TICKET.parse::<Ticket>().unwrap(), ticket);

        let bare = Ticket {
            addr: PeerAddr::new(id),
            token: PairToken([0x22; 16]),
            key: None,
        };
        assert_eq!(bare.to_string(), BARE);
        assert_eq!(BARE.parse::<Ticket>().unwrap(), bare);
    }

    /// A ticket with a temporary key, as this version writes it: the map
    /// `{v: 1, id, relay, token: 0x33…, tkey: 0x55…}`, checked with a CBOR
    /// reader apart from this crate's.
    const KEYED: &str = "KURI-LINK:UVQXMALCNFSFQIHKJJWGHYU4KIFL55KQPMJS5RPZSVDXNLV6XZ5ZEQQ65JURIRWSFRSXEZLMMF4YC6A2NB2HI4DTHIXS64TFNRQXSLTFPBQW24DMMUXG64THF5SXI33LMVXFAMZTGMZTGMZTGMZTGMZTGMZTGM3EORVWK6KYEBKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVKVK";

    fn keyed() -> Ticket {
        let id = NodeKey::from_bytes(&[7; 32]).public();
        Ticket {
            addr: PeerAddr::new(id).with_relay("https://relay.example.org".parse().unwrap()),
            token: PairToken([0x33; 16]),
            key: Some(NodeKey::from_bytes(&[0x55; 32])),
        }
    }

    #[test]
    fn a_ticket_with_a_temporary_key_reads_and_writes_the_same() {
        assert_eq!(keyed().to_string(), KEYED);
        let read: Ticket = KEYED.parse().unwrap();
        assert_eq!(read, keyed());
        assert_eq!(read.key.unwrap().to_bytes(), [0x55; 32]);
    }

    #[test]
    fn a_ticket_never_shows_its_secrets_in_debug() {
        let pairing = Pairing::new(PeerSet::new());
        let ticket = pairing.issue_with_key(PeerAddr::new(issuer()), Duration::from_secs(60));
        let shown = format!("{ticket:?} {ticket:#?}").to_lowercase();
        let token = ticket.token.as_bytes().to_vec();
        let secret = ticket.key.as_ref().unwrap().to_bytes().to_vec();
        for bytes in [token, secret] {
            for form in [
                data_encoding::HEXLOWER.encode(&bytes),
                data_encoding::BASE32_NOPAD.encode(&bytes).to_lowercase(),
                format!("{bytes:?}"),
            ] {
                assert!(!shown.contains(&form), "{form} in {shown}");
            }
        }
        assert!(shown.contains(&ticket.key.as_ref().unwrap().public().fmt_short()));
    }

    #[test]
    fn a_reader_before_the_temporary_key_reads_the_rest_of_the_ticket() {
        // What 0.3 reads: the same map without `tkey`.
        #[derive(Deserialize)]
        struct Before {
            v: u32,
            id: serde_bytes::ByteBuf,
            #[serde(default)]
            relay: Vec<String>,
            token: serde_bytes::ByteBuf,
        }
        let body = KEYED.strip_prefix(TICKET_PREFIX).unwrap();
        let cbor = data_encoding::BASE32_NOPAD.decode(body.as_bytes()).unwrap();
        let before: Before = ciborium::from_reader(cbor.as_slice()).unwrap();
        assert_eq!(before.v, TICKET_VERSION);
        assert_eq!(before.id.as_slice(), keyed().addr.id.as_bytes());
        assert_eq!(before.relay, vec!["https://relay.example.org/".to_owned()]);
        assert_eq!(before.token.as_slice(), &[0x33; 16]);
    }

    #[test]
    fn a_temporary_key_of_the_wrong_length_is_refused() {
        let mut ticket = keyed().to_string();
        // Rewrite the CBOR with a 31-byte `tkey`.
        let body = ticket.split_off(TICKET_PREFIX.len());
        let cbor = data_encoding::BASE32_NOPAD.decode(body.as_bytes()).unwrap();
        let mut wire: TicketWire = ciborium::from_reader(cbor.as_slice()).unwrap();
        wire.tkey = Some(serde_bytes::ByteBuf::from(vec![0x55; 31]));
        let mut cbor = Vec::new();
        ciborium::into_writer(&wire, &mut cbor).unwrap();
        let text = format!(
            "{TICKET_PREFIX}{}",
            data_encoding::BASE32_NOPAD.encode(&cbor)
        );
        assert!(text.parse::<Ticket>().is_err());
    }

    const ISSUER: [u8; 32] = [7; 32];

    fn issuer() -> PeerId {
        NodeKey::from_bytes(&ISSUER).public()
    }

    /// Asks `pairing`'s door about `peer` calling `method` with `token`.
    fn door(pairing: &Pairing, peer: PeerId, method: &str, token: &[u8]) -> Option<Caller> {
        let req = AuthRequest {
            peer,
            app: PAIR_APP,
            method,
            credential: Some(token),
        };
        futures_lite_block_on(pairing.authorize(req)).ok()
    }

    /// A device paired for a person carries their name in the claims of
    /// every request the pairing admits; one paired for no one, none.
    #[test]
    fn a_persons_device_is_admitted_with_their_name() {
        let peers = PeerSet::new();
        let (hers, other) = (NodeKey::generate().public(), NodeKey::generate().public());
        let ana = Person::new("ana").unwrap();
        peers
            .insert_for(hers, Scope::all(), Some(ana.clone()))
            .unwrap();
        peers.insert(other).unwrap();
        let pairing = Pairing::new(peers);
        let ask = |peer| {
            let req = AuthRequest {
                peer,
                app: "echo",
                method: "read",
                credential: None,
            };
            futures_lite_block_on(pairing.authorize(req)).unwrap()
        };
        assert_eq!(ask(hers).person(), Some(ana));
        assert_eq!(ask(other).person(), None);
        assert_eq!(ask(other).role(), Some(Role::Preview));
    }

    #[test]
    fn a_removed_persons_device_is_refused_at_the_pairing_door_too() {
        use crate::household::{Given, Household};
        let peers = PeerSet::new().with_household(Household::new());
        let (bo, ana) = (NodeKey::generate().public(), NodeKey::generate().public());
        for (key, name) in [(bo, "bo"), (ana, "ana")] {
            let person = Some(Person::new(name).unwrap());
            peers
                .insert_as(key, Scope::all(), PairedAs::device(Role::App, person))
                .unwrap();
        }
        let pairing = Pairing::new(peers);
        for method in [crate::node::ADDR_METHOD, PAIR_METHOD] {
            assert!(door(&pairing, bo, method, &[]).is_some(), "{method}");
        }
        pairing
            .peers()
            .household()
            .unwrap()
            .set(Given::from_words(1, ["ana=owner", "bo=removed"]).unwrap())
            .unwrap();
        for method in [crate::node::ADDR_METHOD, PAIR_METHOD] {
            assert!(door(&pairing, bo, method, &[]).is_none(), "{method}");
            assert!(door(&pairing, ana, method, &[]).is_some(), "{method}");
        }
        // Nor does the home's relay carry it.
        assert!(!pairing.peers().relays(&bo, None));
        assert!(pairing.peers().relays(&ana, None));
    }

    /// A device paired for one method of an app still reaches that app's
    /// reserved methods, through which it follows the back end's address,
    /// and no other method or app.
    #[test]
    fn a_scoped_device_follows_the_address_of_an_app_it_may_use() {
        let peers = PeerSet::new();
        let phone = NodeKey::generate().public();
        peers
            .insert_scoped(phone, Scope::only(["echo/read"]).unwrap())
            .unwrap();
        let pairing = Pairing::new(peers);
        let ask = |app: &str, method: &str| {
            let req = AuthRequest {
                peer: phone,
                app,
                method,
                credential: None,
            };
            futures_lite_block_on(pairing.authorize(req)).is_ok()
        };
        assert!(ask("echo", "read"));
        assert!(ask("echo", crate::ADDR_METHOD));
        assert!(!ask("echo", "write"));
        assert!(!ask("build", crate::ADDR_METHOD));
    }

    fn futures_lite_block_on<T>(f: BoxFuture<'_, T>) -> T {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(f)
    }

    fn call(
        pairing: &Pairing,
        caller: Caller,
        method: &str,
        args: Value,
    ) -> Result<Value, AppError> {
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(Arc::new(pairing.service()).call(caller, method.into(), args))
    }

    fn pair_key_args(key: &PeerId, sig: &[u8; 64]) -> Value {
        Value::Map(vec![
            (
                Value::Text("key".into()),
                Value::Bytes(key.as_bytes().to_vec()),
            ),
            (Value::Text("sig".into()), Value::Bytes(sig.to_vec())),
        ])
    }

    /// A browser ticket from a fresh pairing, its temporary key's public
    /// half, and a long-term key with its proper signature.
    fn browser() -> (Pairing, Ticket, PeerId, NodeKey, [u8; 64]) {
        let pairing = Pairing::new(PeerSet::new());
        let ticket = pairing.issue_with_key(PeerAddr::new(issuer()), Duration::from_secs(60));
        let temporary = ticket.key.as_ref().unwrap().public();
        let long = NodeKey::generate();
        let sig = long.sign(&pair_key_message(
            &issuer(),
            &temporary,
            ticket.token.as_bytes(),
            &long.public(),
        ));
        (pairing, ticket, temporary, long, sig)
    }

    #[test]
    fn the_signed_message_is_laid_out_as_documented() {
        // Built by hand from the documented layout, not by the function the
        // service checks with, so a field it drops or moves shows here.
        let (pairing, ticket, temporary, long, _) = browser();
        let mut message = b"kuri-link/pair-key/v1\0".to_vec();
        message.extend_from_slice(issuer().as_bytes());
        message.extend_from_slice(temporary.as_bytes());
        message.extend_from_slice(ticket.token.as_bytes());
        message.extend_from_slice(long.public().as_bytes());
        assert_eq!(message.len(), 22 + 32 + 32 + 16 + 32);
        let sig = long.sign(&message);
        let caller = door(
            &pairing,
            temporary,
            PAIR_KEY_METHOD,
            ticket.token.as_bytes(),
        )
        .unwrap();
        call(
            &pairing,
            caller,
            PAIR_KEY_METHOD,
            pair_key_args(&long.public(), &sig),
        )
        .expect("a signature over the documented message pairs");
        assert!(pairing.peers().contains(&long.public()));
    }

    #[test]
    fn setup_learns_by_a_tickets_name_whom_it_paired_and_can_withdraw_it() {
        let pairing = Pairing::new(PeerSet::new());
        let addr = || PeerAddr::new(issuer());
        let minute = Duration::from_secs(60);

        // An ordinary ticket, redeemed by the device's own key.
        let ticket = pairing.issue(addr(), minute);
        let id = ticket.id();
        assert_eq!(id.len(), 32);
        assert!(id
            .bytes()
            .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
        assert_ne!(id, data_encoding::HEXLOWER.encode(ticket.token.as_bytes()));
        assert_eq!(pairing.ticket(&id), TicketState::Live);
        let phone = NodeKey::generate().public();
        let caller = door(&pairing, phone, PAIR_METHOD, ticket.token.as_bytes()).unwrap();
        call(&pairing, caller, PAIR_METHOD, Value::Null).unwrap();
        assert_eq!(pairing.ticket(&id), TicketState::Redeemed(phone));
        assert!(!pairing.withdraw(&id), "spent");

        // A browser's ticket names the long-term key it paired, not the
        // temporary one.
        let (pairing, ticket, temporary, long, sig) = browser();
        let caller = door(
            &pairing,
            temporary,
            PAIR_KEY_METHOD,
            ticket.token.as_bytes(),
        )
        .unwrap();
        call(
            &pairing,
            caller,
            PAIR_KEY_METHOD,
            pair_key_args(&long.public(), &sig),
        )
        .unwrap();
        assert_eq!(
            pairing.ticket(&ticket.id()),
            TicketState::Redeemed(long.public())
        );

        // Expired, a ticket is gone and cannot be withdrawn.
        let expired = pairing.issue(addr(), Duration::ZERO);
        assert_eq!(pairing.ticket(&expired.id()), TicketState::Gone);
        assert!(!pairing.withdraw(&expired.id()));

        // Presented at the door, it is being redeemed until the pairing
        // ends, never gone in between.
        let ticket = pairing.issue(addr(), minute);
        let phone = NodeKey::generate().public();
        let caller = door(&pairing, phone, PAIR_METHOD, ticket.token.as_bytes()).unwrap();
        assert_eq!(pairing.ticket(&ticket.id()), TicketState::Redeeming);
        call(&pairing, caller, PAIR_METHOD, Value::Null).unwrap();
        assert_eq!(pairing.ticket(&ticket.id()), TicketState::Redeemed(phone));

        // A browser's ticket whose signature proves nothing pairs no one.
        let (bad, ticket, temporary, long, _) = browser();
        let caller = door(&bad, temporary, PAIR_KEY_METHOD, ticket.token.as_bytes()).unwrap();
        assert_eq!(bad.ticket(&ticket.id()), TicketState::Redeeming);
        let wrong = long.sign(b"not the message");
        assert!(call(
            &bad,
            caller,
            PAIR_KEY_METHOD,
            pair_key_args(&long.public(), &wrong)
        )
        .is_err());
        assert_eq!(bad.ticket(&ticket.id()), TicketState::Gone);

        // Withdrawn, a ticket pairs nothing.
        let ticket = pairing.issue(addr(), minute);
        assert!(pairing.withdraw(&ticket.id()));
        assert_eq!(pairing.ticket(&ticket.id()), TicketState::Gone);
        assert!(!pairing.withdraw(&ticket.id()));
        let late = NodeKey::generate().public();
        assert!(door(&pairing, late, PAIR_METHOD, ticket.token.as_bytes()).is_none());
        assert!(!pairing.peers().contains(&late));
        assert_eq!(pairing.ticket("0123"), TicketState::Gone);

        // A ticket whose pairing fails pairs no one, and names no one.
        let set = PeerSet::new();
        let pairing = Pairing::new(set.clone());
        let service = NodeKey::generate().public();
        set.insert_as(
            service,
            Scope::all(),
            PairedAs::Service(Person::new("setup").unwrap()),
        )
        .unwrap();
        let ticket = pairing.issue_for(
            addr(),
            minute,
            Scope::all(),
            Some(Person::new("ana").unwrap()),
        );
        let caller = door(&pairing, service, PAIR_METHOD, ticket.token.as_bytes()).unwrap();
        assert!(call(&pairing, caller, PAIR_METHOD, Value::Null).is_err());
        assert_eq!(pairing.ticket(&ticket.id()), TicketState::Gone);
    }

    #[test]
    fn a_tickets_origin_reaches_the_relay_and_the_device() {
        let pairing = Pairing::new(PeerSet::new());
        let setup = PairedAs::Device {
            role: Role::Setup,
            person: Some(Person::new("ana").unwrap()),
            origin: Some(WebOrigin::new("https://setup.example").unwrap()),
        };
        let ticket = pairing.issue_with_key_as(
            PeerAddr::new(issuer()),
            Duration::from_secs(60),
            Scope::all(),
            setup.clone(),
        );
        let temporary = ticket.key.as_ref().unwrap().public();
        // The relay carries the temporary key from the setup page alone.
        assert!(pairing.relays(&temporary, Some("https://setup.example")));
        assert!(!pairing.relays(&temporary, Some("https://evil.example")));
        assert!(!pairing.relays(&temporary, None));
        // And the door hands the origin on, to be kept with the device.
        let outstanding = pairing.tokens().get(&ticket.token).cloned().unwrap();
        assert_eq!(
            claimed_scope(&scope_claims(&outstanding, ticket.id())).unwrap(),
            Some((Scope::all(), Pairs::As(setup)))
        );
        // A ticket for an app is carried natively alone; one from before
        // roles, from anywhere.
        let app = pairing.issue_with_key_as(
            PeerAddr::new(issuer()),
            Duration::from_secs(60),
            Scope::all(),
            PairedAs::device(Role::App, None),
        );
        let app = app.key.unwrap().public();
        assert!(pairing.relays(&app, None));
        assert!(!pairing.relays(&app, Some("https://setup.example")));
        let old = pairing.issue_with_key(PeerAddr::new(issuer()), Duration::from_secs(60));
        let old = old.key.unwrap().public();
        assert!(pairing.relays(&old, None) && pairing.relays(&old, Some("null")));
        pairing.revoke_all();
        assert!(!pairing.relays(&temporary, Some("https://setup.example")));

        let text = |s: &str| Value::Text(s.into());
        let origin_alone = Value::Map(vec![
            (text("scope"), Value::Null),
            (text("origin"), text("https://setup.example")),
        ]);
        assert!(claimed_scope(&origin_alone).is_err());
        let bound_app = Value::Map(vec![
            (text("scope"), Value::Null),
            (text("role"), text("app")),
            (text("origin"), text("https://setup.example")),
        ]);
        assert!(claimed_scope(&bound_app).is_err());
        let unread = Value::Map(vec![
            (text("scope"), Value::Null),
            (text("role"), text("setup")),
            (text("origin"), text("setup.example")),
        ]);
        assert!(claimed_scope(&unread).is_err());
    }

    #[test]
    fn the_temporary_key_pairs_a_long_term_key_it_proves() {
        let (pairing, ticket, temporary, long, sig) = browser();
        assert!(pairing.carries(&temporary));
        let caller = door(
            &pairing,
            temporary,
            PAIR_KEY_METHOD,
            ticket.token.as_bytes(),
        )
        .expect("the temporary key is admitted to pair-key");
        call(
            &pairing,
            caller,
            PAIR_KEY_METHOD,
            pair_key_args(&long.public(), &sig),
        )
        .unwrap();
        assert!(pairing.peers().contains(&long.public()));
        assert!(
            !pairing.peers().contains(&temporary),
            "never the temporary key"
        );
        assert!(!pairing.carries(&temporary), "void once redeemed");
        assert!(
            door(
                &pairing,
                temporary,
                PAIR_KEY_METHOD,
                ticket.token.as_bytes()
            )
            .is_none(),
            "spent"
        );
    }

    #[test]
    fn only_the_tickets_own_temporary_key_may_call_pair_key() {
        let (pairing, ticket, temporary, long, _) = browser();
        assert!(door(
            &pairing,
            long.public(),
            PAIR_KEY_METHOD,
            ticket.token.as_bytes()
        )
        .is_none());
        // Presented, the token is spent, and the temporary key with it.
        assert!(!pairing.carries(&temporary));
        assert!(door(
            &pairing,
            temporary,
            PAIR_KEY_METHOD,
            ticket.token.as_bytes()
        )
        .is_none());
    }

    #[test]
    fn pair_key_needs_a_ticket_even_from_a_paired_peer() {
        let pairing = Pairing::new(PeerSet::new());
        let paired = NodeKey::generate().public();
        pairing.peers().insert(paired).unwrap();
        assert!(door(&pairing, paired, PAIR_KEY_METHOD, &[0; 16]).is_none());
        assert!(
            door(&pairing, paired, PAIR_METHOD, &[0; 16]).is_some(),
            "pair, as before"
        );
    }

    #[test]
    fn pair_key_with_an_ordinary_ticket_is_refused() {
        let pairing = Pairing::new(PeerSet::new());
        let ticket = pairing.issue(PeerAddr::new(issuer()), Duration::from_secs(60));
        let anyone = NodeKey::generate().public();
        assert!(door(&pairing, anyone, PAIR_KEY_METHOD, ticket.token.as_bytes()).is_none());
    }

    #[test]
    fn the_temporary_key_cannot_pair_itself_and_spends_the_ticket_trying() {
        let (pairing, ticket, temporary, _, _) = browser();
        assert!(door(&pairing, temporary, PAIR_METHOD, ticket.token.as_bytes()).is_none());
        assert!(!pairing.carries(&temporary));
        assert!(door(
            &pairing,
            temporary,
            PAIR_KEY_METHOD,
            ticket.token.as_bytes()
        )
        .is_none());
    }

    #[test]
    fn a_device_with_its_own_key_may_redeem_a_browser_ticket_the_ordinary_way() {
        let (pairing, ticket, temporary, _, _) = browser();
        let phone = NodeKey::generate().public();
        let caller = door(&pairing, phone, PAIR_METHOD, ticket.token.as_bytes()).expect("admitted");
        call(&pairing, caller, PAIR_METHOD, Value::Null).unwrap();
        assert!(pairing.peers().contains(&phone));
        assert!(
            !pairing.carries(&temporary),
            "the temporary key is void with it"
        );
    }

    #[test]
    fn a_signature_proves_one_key_for_one_ticket_at_one_issuer() {
        let token_of = |t: &Ticket| *t.token.as_bytes();
        // Each case: who signs, and the message fields; a bad one fails and
        // still spends the ticket.
        type Bend = fn(&mut [u8; 32], &mut [u8; 32], &mut [u8; 16], &mut [u8; 32]);
        let cases: [(&str, Bend); 4] = [
            ("another issuer", |i, _, _, _| i[0] ^= 1),
            ("another temporary key", |_, t, _, _| t[0] ^= 1),
            ("another token", |_, _, k, _| k[0] ^= 1),
            ("another key", |_, _, _, l| l[0] ^= 1),
        ];
        for (what, bend) in cases {
            let (pairing, ticket, temporary, long, _) = browser();
            let (mut i, mut t, mut k, mut l) = (
                *issuer().as_bytes(),
                *temporary.as_bytes(),
                token_of(&ticket),
                *long.public().as_bytes(),
            );
            bend(&mut i, &mut t, &mut k, &mut l);
            let mut message = PAIR_KEY_DOMAIN.to_vec();
            for part in [&i[..], &t[..], &k[..], &l[..]] {
                message.extend_from_slice(part);
            }
            let sig = long.sign(&message);
            let caller = door(
                &pairing,
                temporary,
                PAIR_KEY_METHOD,
                ticket.token.as_bytes(),
            )
            .unwrap();
            let refused = call(
                &pairing,
                caller,
                PAIR_KEY_METHOD,
                pair_key_args(&long.public(), &sig),
            );
            assert!(refused.is_err(), "{what}");
            assert!(!pairing.peers().contains(&long.public()), "{what}");
            assert!(!pairing.carries(&temporary), "{what}: spent");
        }
    }

    #[test]
    fn the_signature_is_over_the_domain_string() {
        let (pairing, ticket, temporary, long, _) = browser();
        let message = pair_key_message(
            &issuer(),
            &temporary,
            ticket.token.as_bytes(),
            &long.public(),
        );
        let sig = long.sign(&message[PAIR_KEY_DOMAIN.len()..]);
        let caller = door(
            &pairing,
            temporary,
            PAIR_KEY_METHOD,
            ticket.token.as_bytes(),
        )
        .unwrap();
        assert!(call(
            &pairing,
            caller,
            PAIR_KEY_METHOD,
            pair_key_args(&long.public(), &sig)
        )
        .is_err());
    }

    #[test]
    fn a_signature_by_another_key_proves_nothing() {
        let (pairing, ticket, temporary, long, _) = browser();
        let other = NodeKey::generate();
        let sig = other.sign(&pair_key_message(
            &issuer(),
            &temporary,
            ticket.token.as_bytes(),
            &long.public(),
        ));
        let caller = door(
            &pairing,
            temporary,
            PAIR_KEY_METHOD,
            ticket.token.as_bytes(),
        )
        .unwrap();
        assert!(call(
            &pairing,
            caller,
            PAIR_KEY_METHOD,
            pair_key_args(&long.public(), &sig)
        )
        .is_err());
        assert!(!pairing.peers().contains(&long.public()));
    }

    #[test]
    fn the_long_term_key_cannot_be_the_temporary_one() {
        let (pairing, ticket, temporary, _, _) = browser();
        let own = ticket.key.as_ref().unwrap();
        let sig = own.sign(&pair_key_message(
            &issuer(),
            &temporary,
            ticket.token.as_bytes(),
            &temporary,
        ));
        let caller = door(
            &pairing,
            temporary,
            PAIR_KEY_METHOD,
            ticket.token.as_bytes(),
        )
        .unwrap();
        assert!(call(
            &pairing,
            caller,
            PAIR_KEY_METHOD,
            pair_key_args(&temporary, &sig)
        )
        .is_err());
        assert!(!pairing.peers().contains(&temporary));
    }

    #[test]
    fn pair_key_refuses_malformed_arguments() {
        let (pairing, ticket, temporary, long, sig) = browser();
        let caller = door(
            &pairing,
            temporary,
            PAIR_KEY_METHOD,
            ticket.token.as_bytes(),
        )
        .unwrap();
        let short = Value::Map(vec![
            (
                Value::Text("key".into()),
                Value::Bytes(long.public().as_bytes()[..31].to_vec()),
            ),
            (Value::Text("sig".into()), Value::Bytes(sig.to_vec())),
        ]);
        assert!(matches!(
            call(&pairing, caller, PAIR_KEY_METHOD, short),
            Err(AppError::BadArgs(_))
        ));
    }

    #[test]
    fn a_caller_without_the_doors_claims_cannot_use_pair_key() {
        let (pairing, _, temporary, long, sig) = browser();
        let caller = Caller {
            origin: Origin::Peer(temporary),
            claims: Value::Null,
        };
        assert!(call(
            &pairing,
            caller,
            PAIR_KEY_METHOD,
            pair_key_args(&long.public(), &sig)
        )
        .is_err());
    }

    #[test]
    fn a_temporary_key_is_carried_only_while_its_ticket_is_live() {
        let pairing = Pairing::new(PeerSet::new());
        let addr = PeerAddr::new(issuer());

        let expired = pairing.issue_with_key(addr.clone(), Duration::ZERO);
        assert!(!pairing.carries(&expired.key.unwrap().public()), "expired");

        let revoked = pairing.issue_with_key(addr.clone(), Duration::from_secs(60));
        let key = revoked.key.as_ref().unwrap().public();
        assert!(pairing.carries(&key));
        assert!(pairing.revoke(&revoked));
        assert!(!pairing.carries(&key), "revoked");

        let all = pairing.issue_with_key(addr.clone(), Duration::from_secs(60));
        let key = all.key.as_ref().unwrap().public();
        pairing.revoke_all();
        assert!(!pairing.carries(&key), "all revoked");

        let kept = pairing.issue_with_key(addr, Duration::from_secs(60));
        let key = kept.key.as_ref().unwrap().public();
        assert!(
            !Pairing::new(pairing.peers().clone()).carries(&key),
            "a restart"
        );
        assert!(
            !pairing.carries(&NodeKey::generate().public()),
            "a stranger"
        );
    }

    #[test]
    fn a_browser_ticket_lives_an_hour_at_most() {
        let pairing = Pairing::new(PeerSet::new());
        let ticket = pairing.issue_with_key(PeerAddr::new(issuer()), Duration::from_secs(86_400));
        let expires = pairing.tokens()[&ticket.token].expires;
        assert!(expires <= Instant::now() + MAX_KEYED_TTL);
        let ordinary = pairing.issue(PeerAddr::new(issuer()), Duration::from_secs(86_400));
        assert!(pairing.tokens()[&ordinary.token].expires > Instant::now() + MAX_KEYED_TTL);
    }
}
