//! The application's hooks: identity, authorization, and waking.

use std::collections::HashSet;
use std::io;
use std::path::Path;

use ciborium::Value;
use tokio::sync::watch;

use crate::addr::{NodeKey, PeerAddr, PeerId};
use crate::peers::{Person, Role};
use crate::BoxFuture;

/// Loads a node's secret key from `path`, creating one if the file does not
/// exist. The file holds the raw 32 key bytes; on Unix it is created mode 0600.
///
/// A node's key *is* its address: peers dial the public half. Keep the file
/// for as long as the node should stay reachable at the same identity.
pub fn load_or_create_key(path: &Path) -> io::Result<NodeKey> {
    match std::fs::read(path) {
        Ok(bytes) => {
            let bytes: [u8; 32] = bytes.as_slice().try_into().map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidData, "key file is not 32 bytes")
            })?;
            Ok(NodeKey::from_bytes(&bytes))
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            let key = NodeKey::generate();
            let mut opts = std::fs::OpenOptions::new();
            opts.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                opts.mode(0o600);
            }
            use std::io::Write;
            opts.open(path)?.write_all(&key.to_bytes())?;
            Ok(key)
        }
        Err(e) => Err(e),
    }
}

/// What the authorizer is asked about one request. More fields may come, so
/// only Kuri Link makes one.
#[derive(Debug, Clone, Copy)]
#[non_exhaustive]
pub struct AuthRequest<'a> {
    /// The caller's key, proven during the QUIC/TLS handshake. Not a claim:
    /// the connection could not exist unless the peer holds the private half.
    /// Or the key that one speaks for, by a statement it signed for this
    /// connection, as a web page's does (see
    /// [`NodeBuilder::identity`](crate::NodeBuilder::identity)). On a back end
    /// behind a gateway, it is the key the gateway proved and vouches for.
    pub peer: PeerId,
    /// The application the connection was opened for.
    pub app: &'a str,
    /// The method being called or opened.
    pub method: &'a str,
    /// Whatever credential the caller attached, untouched by Kuri Link.
    pub credential: Option<&'a [u8]>,
}

/// Where a request came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Origin {
    /// The back end is linked into the same process as the caller. No network,
    /// no key: the trust boundary is the process itself, so no authorizer runs.
    InProcess,
    /// A peer, identified by the key it proved during the handshake, or by
    /// the one that key speaks for (see
    /// [`NodeBuilder::identity`](crate::NodeBuilder::identity)), or, on a back
    /// end behind a gateway, by the key the gateway vouches for.
    Peer(PeerId),
}

/// Who is calling, as the authorizer vouches for them. Handed to the method.
#[derive(Debug, Clone, PartialEq)]
pub struct Caller {
    pub origin: Origin,
    /// Anything the authorizer wants the method to know — a role, a scope.
    pub claims: Value,
}

impl Caller {
    /// The peer's key, or `None` for an in-process call.
    pub fn peer(&self) -> Option<PeerId> {
        match self.origin {
            Origin::Peer(id) => Some(id),
            Origin::InProcess => None,
        }
    }

    /// Whose the calling peer is, as the claims say: `{"person": NAME}`,
    /// which a [`PeerSet`](crate::PeerSet) gives the peers it keeps for a
    /// person. `None` when the claims name no one, or name someone in a
    /// form that is not a [`Person`]'s.
    ///
    /// Behind a gateway, a back end with no authorizer of its own gets the
    /// gateway's claims: there this is whom the gateway paired the device
    /// for. Only claims from a trusted authorizer say anything; never read a
    /// person from a request's own arguments.
    pub fn person(&self) -> Option<Person> {
        self.text("person").and_then(|name| Person::new(name).ok())
    }

    /// The calling device's role, as the claims say: `{"role": ROLE}`,
    /// which a [`PeerSet`](crate::PeerSet) gives every device it keeps.
    /// `None` when the claims say none, or one that is not a device's, such
    /// as a service's: read that as the narrowest, never as any role.
    pub fn role(&self) -> Option<Role> {
        self.text("role").and_then(|role| role.parse().ok())
    }

    /// The service whose client pairing is calling, as the claims say:
    /// `{"service": NAME, "role": "service"}` with no person, which a
    /// [`PeerSet`](crate::PeerSet) gives a key paired as a service. `None`
    /// for anything else, claims that name a person as well included.
    pub fn service(&self) -> Option<Person> {
        let name = self.text("service")?;
        (self.text("role") == Some("service") && !self.has("person"))
            .then(|| Person::new(name).ok())
            .flatten()
    }

    /// The agent calling and whom it acts for, as the claims say:
    /// `{"agent": NAME, "for": PERSON, "role": "agent"}` with no person and
    /// no service, which a [`PeerSet`](crate::PeerSet) gives a key paired as
    /// an agent. `None` for anything else.
    ///
    /// What an agent may do for its person is each back end's to say, method
    /// by method. It is never the person: [`Caller::person`] is `None`.
    pub fn agent(&self) -> Option<Agent> {
        let (name, acts_for) = (self.text("agent")?, self.text("for")?);
        let alone = !self.has("person") && !self.has("service");
        if self.text("role") != Some("agent") || !alone {
            return None;
        }
        Some(Agent {
            name: Person::new(name).ok()?,
            acts_for: Person::new(acts_for).ok()?,
        })
    }

    /// The text the claims hold under `key`, if they hold exactly one entry
    /// for it and it is text.
    fn text(&self, key: &str) -> Option<&str> {
        let Value::Map(entries) = &self.claims else {
            return None;
        };
        let mut named = entries.iter().filter_map(|(k, v)| match (k, v) {
            (Value::Text(k), v) if k == key => Some(v),
            _ => None,
        });
        match (named.next(), named.next()) {
            (Some(Value::Text(text)), None) => Some(text.as_str()),
            _ => None,
        }
    }

    /// Whether the claims hold any entry under `key`.
    fn has(&self, key: &str) -> bool {
        let Value::Map(entries) = &self.claims else {
            return false;
        };
        entries
            .iter()
            .any(|(k, _)| matches!(k, Value::Text(k) if k == key))
    }
}

/// An agent as it calls ([`Caller::agent`]).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Agent {
    /// Its name.
    pub name: Person,
    /// The person it acts for.
    pub acts_for: Person,
}

/// A refusal, with a reason the caller is shown.
#[derive(Debug, Clone, thiserror::Error)]
#[error("{0}")]
pub struct Denied(pub String);

/// Decides, per request, whether a caller may proceed.
///
/// Called for every request rather than once per connection, so a credential
/// that expires or is revoked stops working on the next request, not the
/// next reconnect. While a request is under way it is asked again at each
/// change that [`changes`](Authorizer::changes) tells of, so a device that is
/// unpaired, say, loses its open streams at once:
///
/// - an `open` stream whose caller is refused by now ends with an error on
///   both sides, code [`STREAM_DENIED`](crate::STREAM_DENIED);
/// - one whose caller is let in with other claims ends as well, with
///   [`STREAM_CLAIMS_CHANGED`](crate::STREAM_CLAIMS_CHANGED), for its method
///   went by the claims it was given at the start. So claims say who the
///   caller is, and not, for example, when it asked;
/// - a call that is refused by now has five seconds left to be answered, and
///   is refused after that.
///
/// A request whose answer is what it was notices nothing.
pub trait Authorizer: Send + Sync + 'static {
    fn authorize<'a>(&'a self, req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>>;

    /// What tells that [`authorize`](Authorizer::authorize) may answer
    /// otherwise from now on: each send on one of these channels is such a
    /// change, whomever it concerns. A [`PeerSet`](crate::PeerSet) names its
    /// own and its household's.
    ///
    /// Called once for each request. With none, as by default, a request is
    /// asked about only when it is made. On a node with
    /// [`pairing`](crate::NodeBuilder::pairing), a change of the paired devices
    /// counts whether it is named here or not.
    fn changes(&self) -> Vec<watch::Receiver<()>> {
        Vec::new()
    }
}

/// Refuses everyone. The default, so a node serves nothing until it is told
/// whom to serve.
#[derive(Debug, Default, Clone, Copy)]
pub struct DenyAll;

impl Authorizer for DenyAll {
    fn authorize<'a>(&'a self, _req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>> {
        Box::pin(async { Err(Denied("this node authorizes nobody".into())) })
    }
}

/// Admits a fixed set of peer keys, given when the node is built. For a set
/// that grows as devices pair and survives restarts, use
/// [`PeerSet`](crate::PeerSet) with [`Pairing`](crate::Pairing).
#[derive(Debug, Default, Clone)]
pub struct Allowlist {
    peers: HashSet<PeerId>,
}

impl Allowlist {
    pub fn new(peers: impl IntoIterator<Item = PeerId>) -> Self {
        Allowlist {
            peers: peers.into_iter().collect(),
        }
    }

    pub fn contains(&self, peer: &PeerId) -> bool {
        self.peers.contains(peer)
    }
}

impl Authorizer for Allowlist {
    fn authorize<'a>(&'a self, req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>> {
        let admitted = self.peers.contains(&req.peer);
        Box::pin(async move {
            if admitted {
                Ok(Caller {
                    origin: Origin::Peer(req.peer),
                    claims: Value::Null,
                })
            } else {
                Err(Denied(format!(
                    "{} is not paired with this node",
                    req.peer.fmt_short()
                )))
            }
        })
    }
}

/// Called when connecting fails, before one retry: the place to wake a back
/// end that sleeps to save power. Return `true` to retry.
pub trait Waker: Send + Sync + 'static {
    fn wake<'a>(&'a self, peer: &'a PeerAddr, app: &'a str) -> BoxFuture<'a, bool>;
}
