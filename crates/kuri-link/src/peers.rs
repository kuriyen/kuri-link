//! The peers a node admits: shared, mutable, and optionally kept in a file.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::addr::PeerId;
use ciborium::Value;
use tokio::sync::watch;

use crate::hooks::{AuthRequest, Authorizer, Caller, Denied, Origin};
use crate::household::Household;
use crate::BoxFuture;

/// The keys a node admits. Cheap to clone: clones share one set, so the code
/// that adds peers and the authorizer that checks them always agree.
///
/// Opened on a file, every change is written through before the call returns:
/// one key per line, the file replaced atomically and kept mode 0600, so a
/// restart keeps every pairing. If the write fails the error is returned and
/// the set in memory errs toward admitting less, so it never admits more than
/// the file: an insert is undone, and a removal stands.
/// The write is synchronous (a small file and an fsync); async code that
/// changes the set often should do it on a blocking thread.
///
/// Each peer is admitted within a [`Scope`]: every application, or only some
/// applications or methods, and is paired as a device with a [`Role`],
/// which may belong to a [`Person`], or as a service, or as an agent that
/// acts for a person ([`PairedAs`]). In the file a peer's line is its key,
/// followed by its scope's rules when it has any, then by `@` and its
/// person's name when it has one and `@role:ROLE`; or, for a service,
/// `@service:NAME`; or, for an agent, `@PERSON @agent:NAME`.
///
/// As an [`Authorizer`] it admits exactly its members, each to its scope,
/// re-checked on every request and at each change of the set or its
/// household: a peer removed while connected loses the streams it has open,
/// and is refused from its next request.
#[derive(Clone, Default)]
pub struct PeerSet {
    inner: Arc<RwLock<Inner>>,
    /// The household whose claims each device's requests carry, if the set
    /// has one.
    household: Option<Household>,
    /// Tells of each change, for what must act as soon as a peer leaves: the
    /// streams it has open, and a gateway whose back end is unpaired.
    changes: Arc<watch::Sender<()>>,
}

#[derive(Default)]
struct Inner {
    peers: BTreeMap<PeerId, Scope>,
    /// What each peer is paired as: a device with its role, and whose it
    /// is; or a service. Every peer in `peers` has one.
    holders: BTreeMap<PeerId, PairedAs>,
    file: Option<PathBuf>,
    /// The last write failed, so the file may admit more than memory does.
    /// The next call that changes nothing writes it again all the same, so a
    /// retry of an unpairing or a narrowing does finish it.
    stale: bool,
}

/// Which applications, and which of their methods, a peer may use.
///
/// Either everything, or a list of rules, each an application (`pub`) or one
/// method of one (`pub/get`). Rules contain no whitespace and at most one
/// `/`, and neither part is empty, so an application or a method whose own
/// name holds a `/` or whitespace cannot be named in a rule. A rule for a
/// whole application allows every method it has, including any it adds
/// later; method rules (`pub/get`) allow only what they name, so a method
/// added later is not granted by them.
///
/// Kuri Link's own pairing door is not governed by a scope: a device's scope
/// says what it may use once paired. Nor are Kuri Link's reserved methods of
/// an application the scope names at all, such as
/// [`ADDR_METHOD`](crate::ADDR_METHOD), through which a client follows the
/// back end's address: a device allowed only `pub/get` still learns where
/// `pub` has moved.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Scope {
    /// `None` is everything.
    rules: Option<BTreeSet<String>>,
}

/// A rule that is not `app` or `app/method`, or a scope with no rules.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct ScopeError(String);

impl Scope {
    /// Every application and every method: what a peer paired without a
    /// scope has.
    pub fn all() -> Self {
        Scope { rules: None }
    }

    /// Nothing at all: a device that stays paired, as what it is, and may
    /// use no application until its scope is changed.
    pub fn none() -> Self {
        Scope {
            rules: Some(BTreeSet::new()),
        }
    }

    /// Only what `rules` name, each `app` or `app/method`. At least one
    /// rule, so that a list left empty by mistake is not read as a choice;
    /// [`Scope::none`] is nothing.
    pub fn only<I, S>(rules: I) -> Result<Self, ScopeError>
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        let mut set = BTreeSet::new();
        for rule in rules {
            let rule = rule.into();
            check_rule(&rule)?;
            set.insert(rule);
        }
        if set.is_empty() {
            return Err(ScopeError(
                "a scope names at least one application or method".into(),
            ));
        }
        Ok(Scope { rules: Some(set) })
    }

    /// Whether the scope is everything.
    pub fn is_all(&self) -> bool {
        self.rules.is_none()
    }

    /// Whether the scope is nothing.
    pub fn is_none(&self) -> bool {
        self.rules.as_ref().is_some_and(BTreeSet::is_empty)
    }

    /// The rules, in a stable order; empty for everything and for nothing,
    /// which [`is_all`](Scope::is_all) and [`is_none`](Scope::is_none) tell
    /// apart.
    pub fn rules(&self) -> impl Iterator<Item = &str> {
        self.rules.iter().flatten().map(String::as_str)
    }

    /// Whether a request for `method` of `app` falls within the scope.
    pub fn allows(&self, app: &str, method: &str) -> bool {
        let Some(rules) = &self.rules else {
            return true;
        };
        if method.starts_with(crate::node::RESERVED_PREFIX) {
            return rules
                .iter()
                .any(|rule| rule.split_once('/').map_or(rule.as_str(), |(a, _)| a) == app);
        }
        rules.iter().any(|rule| match rule.split_once('/') {
            None => rule == app,
            Some((a, m)) => a == app && m == method,
        })
    }
}

impl fmt::Display for Scope {
    /// `all apps`, `nothing`, or `only` and the rules separated by spaces,
    /// which no list of rules can be mistaken for.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.rules {
            None => f.write_str("all apps"),
            Some(rules) if rules.is_empty() => f.write_str("nothing"),
            Some(rules) => {
                f.write_str("only")?;
                for rule in rules {
                    f.write_str(" ")?;
                    f.write_str(rule)?;
                }
                Ok(())
            }
        }
    }
}

fn check_rule(rule: &str) -> Result<(), ScopeError> {
    let bad = |why: &str| Err(ScopeError(format!("scope rule {rule:?}: {why}")));
    if rule.chars().any(|c| c.is_whitespace() || c.is_control()) {
        return bad("no whitespace or control characters");
    }
    if rule.starts_with('#') {
        return bad("cannot start with #");
    }
    if rule.starts_with(PERSON_MARK) {
        return bad("cannot start with @, which marks a person");
    }
    let mut parts = rule.split('/');
    let (app, method, rest) = (parts.next(), parts.next(), parts.next());
    if rest.is_some() {
        return bad("at most one /");
    }
    if app.is_none_or(str::is_empty) || method.is_some_and(str::is_empty) {
        return bad("app or app/method, neither empty");
    }
    Ok(())
}

/// What starts a person's name in a peers file, and what no application's
/// name may start with, so the two are never read for each other.
pub const PERSON_MARK: char = '@';

/// The longest name a person can have, in bytes.
pub const MAX_PERSON: usize = 64;

/// What a paired device is for, said in the claims of each of its requests
/// as `{"role": ROLE}`. A device's role is given when it pairs and never
/// changes: pairing it again for another role is refused, so a device paired
/// as one thing is unpaired and another paired to be something else.
///
/// Which methods each role may use is the back end's to say; the gateway
/// only says which role the device has. A service's client pairing has no
/// role of these, and says `"role": "service"` ([`PairedAs::Service`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Role {
    /// The native app on a person's phone or computer.
    App,
    /// A home's setup page, for its person.
    Setup,
    /// An app's web page, for its person.
    Page,
    /// A preview page. The narrowest role, and the one a device paired
    /// without a role is given.
    Preview,
}

/// Every [`Role`], narrowest last.
pub const ROLES: [Role; 4] = [Role::App, Role::Setup, Role::Page, Role::Preview];

impl Role {
    /// The role as the claims and the peers file say it.
    pub fn as_str(self) -> &'static str {
        match self {
            Role::App => "app",
            Role::Setup => "setup",
            Role::Page => "page",
            Role::Preview => "preview",
        }
    }
}

impl fmt::Display for Role {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A word that is not a [`Role`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not a role: app, setup, page or preview")]
pub struct RoleError(String);

impl FromStr for Role {
    type Err = RoleError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        ROLES
            .into_iter()
            .find(|role| role.as_str() == s)
            .ok_or_else(|| RoleError(s.to_owned()))
    }
}

/// A web page's origin, as a browser names it in the `Origin` header of
/// every connection it makes: `http://` or `https://` and a host, with a
/// port only when it is not the scheme's own. Read ignoring case, with the
/// scheme's own port and one trailing `/` dropped, and an IPv6 address
/// written as the URL standard writes it, so `HTTPS://Setup.Example:443/` is
/// `https://setup.example` and `http://[0:0::0001]` is `http://[::1]`.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WebOrigin(String);

/// Text that is not a [`WebOrigin`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0:?} is not a web origin: http:// or https://, a host, perhaps a port, and no path")]
pub struct WebOriginError(String);

impl WebOrigin {
    pub fn new(text: &str) -> Result<WebOrigin, WebOriginError> {
        let bad = || WebOriginError(text.to_owned());
        let lower = text.to_ascii_lowercase();
        let (scheme, rest) = lower.split_once("://").ok_or_else(bad)?;
        let own_port = match scheme {
            "http" => "80",
            "https" => "443",
            _ => return Err(bad()),
        };
        let rest = rest.strip_suffix('/').unwrap_or(rest);
        let (host, port) = match rest.strip_prefix('[') {
            // An IPv6 address, in brackets.
            Some(v6) => {
                let (address, after) = v6.split_once(']').ok_or_else(bad)?;
                let address = address.parse::<std::net::Ipv6Addr>().map_err(|_| bad())?;
                let port = match after {
                    "" => None,
                    after => Some(after.strip_prefix(':').ok_or_else(bad)?),
                };
                (format!("[{}]", ipv6_as_browsers_say_it(address)), port)
            }
            None => {
                let (host, port) = match rest.rsplit_once(':') {
                    Some((host, port)) => (host, Some(port)),
                    None => (rest, None),
                };
                let fits = !host.is_empty()
                    && host.len() <= 253
                    && host.bytes().all(|b| {
                        b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.' || b == b'-'
                    });
                if !fits {
                    return Err(bad());
                }
                (host.to_owned(), port)
            }
        };
        let port = match port {
            None => None,
            Some(port) => {
                if port.is_empty() || !port.bytes().all(|b| b.is_ascii_digit()) {
                    return Err(bad());
                }
                let number = port.parse::<u16>().map_err(|_| bad())?;
                if number == 0 {
                    return Err(bad());
                }
                let number = number.to_string();
                (number != own_port).then_some(number)
            }
        };
        Ok(WebOrigin(match port {
            Some(port) => format!("{scheme}://{host}:{port}"),
            None => format!("{scheme}://{host}"),
        }))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// An IPv6 address as the URL standard writes it, and so as a browser says
/// it in an `Origin`: eight groups of lower-case hex without leading zeros,
/// the first longest run of two or more zero groups as `::`, and never a
/// dotted IPv4 tail, which Rust's own form uses for a mapped address.
fn ipv6_as_browsers_say_it(address: std::net::Ipv6Addr) -> String {
    let groups = address.segments();
    let (mut run, mut best) = ((0, 0), (0, 0));
    for (i, group) in groups.iter().enumerate() {
        if *group == 0 {
            run = if run.1 == 0 {
                (i, 1)
            } else {
                (run.0, run.1 + 1)
            };
            if run.1 > best.1 {
                best = run;
            }
        } else {
            run = (0, 0);
        }
    }
    let hex = |groups: &[u16]| {
        groups
            .iter()
            .map(|g| format!("{g:x}"))
            .collect::<Vec<_>>()
            .join(":")
    };
    if best.1 < 2 {
        return hex(&groups);
    }
    let (start, end) = (best.0, best.0 + best.1);
    format!("{}::{}", hex(&groups[..start]), hex(&groups[end..]))
}

impl fmt::Display for WebOrigin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for WebOrigin {
    type Err = WebOriginError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        WebOrigin::new(s)
    }
}

/// What a paired key is paired as.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum PairedAs {
    /// A device with a role, and the person it is for if it is anyone's.
    /// Its requests claim `{"person": NAME, "role": ROLE}`, without
    /// `person` when it is no one's.
    ///
    /// A device may be bound to the origin of the web page it lives in: a
    /// relay then carries its key only from a browser on that origin (see
    /// [`PairedAs::reached_from`]). An [`Role::App`] device never is.
    Device {
        role: Role,
        person: Option<Person>,
        origin: Option<WebOrigin>,
    },
    /// A back end's client pairing, by the service's name, which follows
    /// [`Person`]'s rule. Its requests claim
    /// `{"service": NAME, "role": "service"}` and name no person.
    Service(Person),
    /// A program that acts for a person without being a device of theirs,
    /// such as one a language model drives. Its requests claim
    /// `{"agent": NAME, "for": PERSON, "role": "agent"}`: no `person`, and
    /// none of what a [`Household`] says of that person, so a back end that
    /// knows nothing of agents takes it for no one. It is refused whenever
    /// the person's own devices are: while the household is held, and once
    /// the person was removed. It is refused as well while the household
    /// does not hold the person: a device then claims that it is in no
    /// household, which an agent has no claim to say.
    Agent {
        /// The agent's name, which follows [`Person`]'s rule.
        name: Person,
        /// Whom it acts for.
        acts_for: Person,
    },
}

impl PairedAs {
    /// A device paired with no role named and for no one: the narrowest.
    pub const fn preview() -> PairedAs {
        PairedAs::Device {
            role: Role::Preview,
            person: None,
            origin: None,
        }
    }

    /// A device with `role`, `person`'s if named, bound to no origin.
    pub const fn device(role: Role, person: Option<Person>) -> PairedAs {
        PairedAs::Device {
            role,
            person,
            origin: None,
        }
    }

    /// The person, for a device that is someone's. `None` for an agent,
    /// which is not whom it acts for: match on [`PairedAs::Agent`] to ask
    /// that.
    pub fn person(&self) -> Option<&Person> {
        match self {
            PairedAs::Device { person, .. } => person.as_ref(),
            PairedAs::Service(_) | PairedAs::Agent { .. } => None,
        }
    }

    /// Whose removal from the household ends the pairing: a device's person,
    /// and whom an agent acts for.
    pub(crate) fn ends_with(&self) -> Option<&Person> {
        match self {
            PairedAs::Agent { acts_for, .. } => Some(acts_for),
            PairedAs::Device { .. } | PairedAs::Service(_) => self.person(),
        }
    }

    /// The claims every request from a key paired as this carries.
    pub fn claims(&self) -> Value {
        let text = |s: &str| Value::Text(s.into());
        match self {
            PairedAs::Device { role, person, .. } => {
                let mut claims = Vec::with_capacity(2);
                if let Some(person) = person {
                    claims.push((text("person"), text(person.as_str())));
                }
                claims.push((text("role"), text(role.as_str())));
                Value::Map(claims)
            }
            PairedAs::Service(name) => Value::Map(vec![
                (text("service"), text(name.as_str())),
                (text("role"), text("service")),
            ]),
            PairedAs::Agent { name, acts_for } => Value::Map(vec![
                (text("agent"), text(name.as_str())),
                (text("for"), text(acts_for.as_str())),
                (text("role"), text("agent")),
            ]),
        }
    }

    /// Whether a key paired as `self` may be paired again as `next`: as the
    /// same service, as the same agent for the same person, or as a device
    /// with the same role and origin.
    fn same_kind(&self, next: &PairedAs) -> bool {
        match (self, next) {
            (
                PairedAs::Device {
                    role: a,
                    origin: a_origin,
                    ..
                },
                PairedAs::Device {
                    role: b,
                    origin: b_origin,
                    ..
                },
            ) => a == b && a_origin == b_origin,
            (PairedAs::Service(a), PairedAs::Service(b)) => a == b,
            (a @ PairedAs::Agent { .. }, b @ PairedAs::Agent { .. }) => a == b,
            _ => false,
        }
    }

    /// Refuses what no key is paired as: an app bound to a web origin. An
    /// app is the native one; its key never lives in a web page.
    pub fn check(&self) -> Result<(), PairedAsError> {
        match self {
            PairedAs::Device {
                role: Role::App,
                origin: Some(origin),
                ..
            } => Err(PairedAsError(format!(
                "an app's key never lives in a web page, so is never bound to {origin}"
            ))),
            _ => Ok(()),
        }
    }

    /// Whether a relay may carry a key paired as this on a connection whose
    /// `Origin` header said `origin`, or that had none, as a native client's
    /// has none.
    ///
    /// A device bound to an origin is carried only from that origin. One
    /// bound to none is carried only with no `Origin`, except a `page` or
    /// `preview` device, which may live in any web page. An `app` device, a
    /// service's client and an agent are carried only with no `Origin`, even
    /// a device made bound by hand past [`PairedAs::check`]. An `Origin` that does not read,
    /// such as a sandboxed page's `null`, is a browser's and matches no
    /// origin.
    pub fn reached_from(&self, origin: Option<&str>) -> bool {
        let said = origin.map(WebOrigin::new);
        match self {
            // An app is native, whatever it was built with.
            PairedAs::Service(_)
            | PairedAs::Agent { .. }
            | PairedAs::Device {
                role: Role::App, ..
            } => said.is_none(),
            PairedAs::Device {
                role,
                origin: bound,
                ..
            } => match (bound, said) {
                (Some(bound), Some(Ok(said))) => *bound == said,
                (Some(_), _) => false,
                (None, None) => true,
                (None, Some(_)) => matches!(role, Role::Page | Role::Preview),
            },
        }
    }
}

/// What no key is paired as (see [`PairedAs::check`]).
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PairedAsError(String);

/// Whose a paired key is: a person's name in this home, `1` to
/// [`MAX_PERSON`] bytes of lower-case ASCII letters, digits and `-`.
///
/// A node that admits a peer on behalf of a person says so in the claims of
/// every request the peer makes, as `{"person": NAME}`; see
/// [`Caller::person`](crate::Caller::person). A back end keeps what it keeps
/// per person under this name, so a name once given should never be given
/// to someone else.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Person(String);

/// A name that is not a [`Person`]'s.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct PersonError(String);

impl Person {
    pub fn new(name: impl Into<String>) -> Result<Self, PersonError> {
        let name = name.into();
        let fits = !name.is_empty()
            && name.len() <= MAX_PERSON
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-');
        if fits {
            Ok(Person(name))
        } else {
            Err(PersonError(format!(
                "{name:?} is not a person's name: 1 to {MAX_PERSON} bytes of \
                 a-z, 0-9 and -"
            )))
        }
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Person {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for Person {
    type Err = PersonError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Person::new(s)
    }
}

impl PeerSet {
    /// An empty set kept only in memory.
    pub fn new() -> Self {
        Self::default()
    }

    /// The set kept in the file at `path`, read now if the file exists.
    ///
    /// Blank lines and lines starting with `#` are ignored, so the file can be
    /// annotated by hand; annotations do not survive the next change.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        let (peers, holders) = match std::fs::read_to_string(&path) {
            Ok(text) => parse(&text)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(e),
        };
        Ok(PeerSet {
            inner: Arc::new(RwLock::new(Inner {
                peers,
                holders,
                file: Some(path),
                stale: false,
            })),
            ..PeerSet::default()
        })
    }

    /// The same set, whose devices' requests carry `household`'s claims as
    /// well: `household`, `minor` and `owner`, the narrowest for what it
    /// does not hold. While the household is held, as after a start until
    /// setup gives it again, no device is admitted at all; a service is. A
    /// device of a person the household says was removed is refused, though
    /// it is still paired. An agent is served as the devices of the person it
    /// acts for are, with none of these claims, and only while the household
    /// holds that person.
    ///
    /// Clones made before share the peers and not the household, so attach
    /// it before handing the set to a [`Pairing`](crate::Pairing).
    pub fn with_household(mut self, household: Household) -> PeerSet {
        self.household = Some(household);
        self
    }

    /// The household the set's devices are claimed by, if it has one.
    pub fn household(&self) -> Option<&Household> {
        self.household.as_ref()
    }

    pub fn contains(&self, peer: &PeerId) -> bool {
        self.read().peers.contains_key(peer)
    }

    /// The scope `peer` is admitted within, if it is admitted.
    pub fn scope(&self, peer: &PeerId) -> Option<Scope> {
        self.read().peers.get(peer).cloned()
    }

    /// Whose `peer` is, if it is admitted and is someone's device. `None`
    /// for an agent; [`PeerSet::paired_as`] says whom it acts for.
    pub fn person(&self, peer: &PeerId) -> Option<Person> {
        self.paired_as(peer)
            .and_then(|paired| paired.person().cloned())
    }

    /// What `peer` is paired as, if it is admitted.
    pub fn paired_as(&self, peer: &PeerId) -> Option<PairedAs> {
        let inner = self.read();
        inner
            .peers
            .contains_key(peer)
            .then(|| inner.holders.get(peer).cloned())
            .flatten()
    }

    /// Whether `peer` is paired, and not the device or the agent of a person
    /// the household says was removed, nor the agent of one it does not hold,
    /// which nothing serves though it is still paired. Read at once, so an
    /// unpairing meanwhile admits no one.
    pub(crate) fn stands(&self, peer: &PeerId) -> bool {
        self.stands_in(&self.read(), peer)
    }

    fn stands_in(&self, inner: &Inner, peer: &PeerId) -> bool {
        let gone = match (&self.household, inner.holders.get(peer)) {
            (Some(household), Some(paired)) => gone(household, paired).is_some(),
            _ => false,
        };
        inner.peers.contains_key(peer) && !gone
    }

    /// Whether `peer` is admitted, to `method` of `app`, as the authorizer
    /// would: no device is while the household is held, nor a removed
    /// person's at all.
    pub fn allows(&self, peer: &PeerId, app: &str, method: &str) -> bool {
        let inner = self.read();
        // Asked before whether the person was removed: setup's copy ends the
        // hold and says who was removed at once, so a device it removes is
        // seen as held or as removed, never as neither.
        let held = self.household.as_ref().is_some_and(Household::held)
            && !matches!(inner.holders.get(peer), Some(PairedAs::Service(_)));
        !held
            && self.stands_in(&inner, peer)
            && inner
                .peers
                .get(peer)
                .is_some_and(|scope| scope.allows(app, method))
    }

    /// Whether a relay may carry `peer` on a connection whose `Origin`
    /// header said `origin`, or that had none: whether it is paired, not a
    /// removed person's, and reached from there as
    /// [`PairedAs::reached_from`] says.
    pub fn relays(&self, peer: &PeerId, origin: Option<&str>) -> bool {
        let inner = self.read();
        self.stands_in(&inner, peer)
            && inner
                .holders
                .get(peer)
                .unwrap_or(&PairedAs::preview())
                .reached_from(origin)
    }

    /// The peers, in a stable order.
    pub fn peers(&self) -> Vec<PeerId> {
        self.read().peers.keys().copied().collect()
    }

    /// The peers with their scopes, in a stable order.
    pub fn entries(&self) -> Vec<(PeerId, Scope)> {
        self.read()
            .peers
            .iter()
            .map(|(peer, scope)| (*peer, scope.clone()))
            .collect()
    }

    pub fn len(&self) -> usize {
        self.read().peers.len()
    }

    pub fn is_empty(&self) -> bool {
        self.read().peers.is_empty()
    }

    /// Admits `peer` to everything. Returns `false` if it was already
    /// admitted, in which case its scope is left as it was.
    ///
    /// If the file cannot be written, `peer` is not admitted and the error is
    /// returned. A failure after the file was replaced leaves the file ahead
    /// of memory: the peer is admitted from the next restart, not now.
    pub fn insert(&self, peer: PeerId) -> io::Result<bool> {
        let mut inner = self.write();
        if inner.peers.contains_key(&peer) {
            inner.retry()?;
            return Ok(false);
        }
        inner.peers.insert(peer, Scope::all());
        inner.holders.insert(peer, PairedAs::preview());
        if let Err(e) = inner.persist() {
            inner.peers.remove(&peer);
            inner.holders.remove(&peer);
            return Err(e);
        }
        self.changed();
        Ok(true)
    }

    /// Admits `peer` within `scope`, replacing the scope it had if it was
    /// already admitted: scopes are replaced, never merged. Returns `false`
    /// if nothing changed.
    ///
    /// If the file cannot be written the error is returned, and the set in
    /// memory keeps whichever of the old and new scopes admits less, when one
    /// of them does: an insert is undone, a narrowing stands, and a widening
    /// is undone. Two scopes neither of which contains the other leave the
    /// peer out of the set in memory, which never admits more than the file;
    /// the next write then leaves it out of the file as well, so the device
    /// must pair again.
    pub fn insert_scoped(&self, peer: PeerId, scope: Scope) -> io::Result<bool> {
        self.insert_for(peer, scope, None)
    }

    /// Gives `peer`, already admitted, `scope` in place of the one it has,
    /// and leaves what it is paired as: how a home's setup widens or narrows
    /// a device when what its person may use changes, without the device
    /// pairing again. Returns `false` if nothing changed.
    ///
    /// A peer not admitted is refused with [`io::ErrorKind::NotFound`] and
    /// is not admitted, even one unpaired a moment before. A device of a
    /// person removed from the household is refused as pairing it would be;
    /// one held until setup gives the household again is not, so that setup
    /// can narrow it before it is served. If the file cannot be written, the
    /// scope is kept as [`PeerSet::insert_scoped`] keeps it.
    pub fn rescope(&self, peer: PeerId, scope: Scope) -> io::Result<bool> {
        self.insert_with(peer, scope, Household::refuses_rescope, |old| {
            old.cloned().ok_or_else(|| {
                io::Error::new(
                    io::ErrorKind::NotFound,
                    format!("{} is not paired", peer.fmt_short()),
                )
            })
        })
    }

    /// As [`PeerSet::insert_scoped`], and makes `peer` `person`'s. With no
    /// `person`, a peer already admitted stays whose it was, and a new one
    /// belongs to no one. A new peer is a [`Role::Preview`] device; one
    /// already admitted keeps what it was paired as. Returns `false` if
    /// nothing changed.
    ///
    /// If the file cannot be written, the scope is kept as
    /// [`PeerSet::insert_scoped`] keeps it, and the person goes back to whom
    /// it was. A service's key, or an agent's, cannot be made a person's:
    /// that is refused with [`io::ErrorKind::InvalidInput`] and changes
    /// nothing.
    pub fn insert_for(
        &self,
        peer: PeerId,
        scope: Scope,
        person: Option<Person>,
    ) -> io::Result<bool> {
        self.insert_with(peer, scope, Household::refuses, |old| match (old, person) {
            (None, person) => Ok(PairedAs::device(Role::Preview, person)),
            (
                Some(PairedAs::Device {
                    role,
                    person: had,
                    origin,
                }),
                person,
            ) => Ok(PairedAs::Device {
                role: *role,
                person: person.or_else(|| had.clone()),
                origin: origin.clone(),
            }),
            (Some(kept), None) => Ok(kept.clone()),
            (Some(kept), Some(_)) => Err(invalid_input(format!(
                "{} is paired as {} and cannot be a person's",
                peer.fmt_short(),
                describe(kept)
            ))),
        })
    }

    /// As [`PeerSet::insert_scoped`], paired as `paired`: a device with a
    /// role and perhaps a person, a service, or an agent. A device paired as
    /// a device with no person stays whose it was.
    ///
    /// What a key is paired as never changes: a key already admitted as a
    /// service is paired again only as the same service, an agent only as
    /// the same one for the same person, and a device only with the same
    /// role. Anything else is refused with
    /// [`io::ErrorKind::InvalidInput`] and changes nothing; unpair the key
    /// and pair it anew. Otherwise as [`PeerSet::insert_for`].
    pub fn insert_as(&self, peer: PeerId, scope: Scope, paired: PairedAs) -> io::Result<bool> {
        self.insert_with(peer, scope, Household::refuses, |old| match (old, paired) {
            (None, paired) => Ok(paired),
            (Some(old), next) if !old.same_kind(&next) => Err(invalid_input(format!(
                "{} is paired as {}, and that never changes: unpair it to pair it as {}",
                peer.fmt_short(),
                describe(old),
                describe(&next)
            ))),
            (
                Some(PairedAs::Device { person: had, .. }),
                PairedAs::Device {
                    role,
                    person,
                    origin,
                },
            ) => Ok(PairedAs::Device {
                role,
                person: person.or_else(|| had.clone()),
                origin,
            }),
            (Some(_), next) => Ok(next),
        })
    }

    /// Admits `peer` within `scope`, paired as what `next` makes of what it
    /// was paired as, if anything, unless `refuses` says why its person may
    /// not have it.
    fn insert_with(
        &self,
        peer: PeerId,
        scope: Scope,
        refuses: impl FnOnce(&Household, &Person) -> Option<String>,
        next: impl FnOnce(Option<&PairedAs>) -> io::Result<PairedAs>,
    ) -> io::Result<bool> {
        let mut inner = self.write();
        let admitted = inner.peers.contains_key(&peer);
        let old_holder = admitted
            .then(|| inner.holders.get(&peer).cloned())
            .flatten();
        let new_holder = next(old_holder.as_ref())?;
        new_holder
            .check()
            .map_err(|e| invalid_input(e.to_string()))?;
        if let (Some(household), Some(person)) = (&self.household, new_holder.ends_with()) {
            if let Some(why) = refuses(household, person) {
                return Err(io::Error::new(io::ErrorKind::PermissionDenied, why));
            }
        }
        let old = inner.peers.insert(peer, scope.clone());
        if old.as_ref() == Some(&scope) && Some(&new_holder) == old_holder.as_ref() {
            inner.retry()?;
            return Ok(false);
        }
        inner.holders.insert(peer, new_holder);
        if let Err(e) = inner.persist() {
            match &old_holder {
                Some(holder) => inner.holders.insert(peer, holder.clone()),
                None => inner.holders.remove(&peer),
            };
            match old {
                Some(old) if narrower_or_equal(&scope, &old) => {
                    self.changed();
                }
                Some(old) if narrower_or_equal(&old, &scope) => {
                    inner.peers.insert(peer, old);
                }
                _ => {
                    inner.peers.remove(&peer);
                    inner.holders.remove(&peer);
                    self.changed();
                }
            }
            return Err(e);
        }
        self.changed();
        Ok(true)
    }

    /// Stops admitting `peer`, at once: the streams it has open end too.
    /// Returns `false` if it was not admitted.
    ///
    /// If the file cannot be written, the error is returned but the removal
    /// stands: unpairing never fails open. The file may still list `peer`, so
    /// it could be admitted again after a restart; retry the removal, which
    /// writes the file again even though `peer` is already gone.
    pub fn remove(&self, peer: &PeerId) -> io::Result<bool> {
        let mut inner = self.write();
        if inner.peers.remove(peer).is_none() {
            inner.retry()?;
            return Ok(false);
        }
        inner.holders.remove(peer);
        let written = inner.persist();
        // Only now, for whoever hears of it asks about its peer, and would
        // wait for the file to be written while holding up everything else.
        self.changed();
        written?;
        Ok(true)
    }

    /// Sees each change to the set.
    pub(crate) fn watch(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    fn changed(&self) {
        self.changes.send_replace(());
    }

    fn read(&self) -> RwLockReadGuard<'_, Inner> {
        self.inner
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, Inner> {
        self.inner
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

impl fmt::Debug for PeerSet {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let inner = self.read();
        f.debug_struct("PeerSet")
            .field("peers", &inner.peers.len())
            .field("file", &inner.file)
            .finish()
    }
}

impl Authorizer for PeerSet {
    fn authorize<'a>(&'a self, req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>> {
        let verdict = {
            let inner = self.read();
            match inner.peers.get(&req.peer) {
                None => Err(not_paired(&req.peer)),
                Some(scope) if scope.allows(req.app, req.method) => Ok(inner
                    .holders
                    .get(&req.peer)
                    .cloned()
                    .unwrap_or(PairedAs::preview())),
                Some(_) => Err(out_of_scope(&req)),
            }
        };
        let verdict = verdict.and_then(|paired| {
            let mut claims = paired.claims();
            let outsider = matches!(paired, PairedAs::Service(_));
            if let (Some(household), false) = (&self.household, outsider) {
                let Some(said) = household.claims(paired.person()) else {
                    return Err(Denied(
                        "the gateway serves no device until setup has brought its household \
                         up to date"
                            .into(),
                    ));
                };
                // Asked after the claims were read: a removal between the two
                // refuses, and none is ever taken back.
                if let Some(why) = gone(household, &paired) {
                    return Err(Denied(why));
                }
                // An agent is no one in the household: what its person may
                // do there is theirs to do.
                let device = matches!(paired, PairedAs::Device { .. });
                if let (true, Value::Map(entries)) = (device, &mut claims) {
                    entries.extend(said);
                }
            }
            Ok(claims)
        });
        Box::pin(async move {
            verdict.map(|claims| Caller {
                origin: Origin::Peer(req.peer),
                claims,
            })
        })
    }

    fn changes(&self) -> Vec<watch::Receiver<()>> {
        let household = self.household.as_ref().map(Household::watch);
        std::iter::once(self.watch()).chain(household).collect()
    }
}

/// Why nothing serves a key paired as `paired`, if its person has left the
/// household. One the household does not hold, and does not say was removed,
/// is still served as a device, which claims that it is in no household; an
/// agent cannot say so of whom it acts for, and is refused.
fn gone(household: &Household, paired: &PairedAs) -> Option<String> {
    let person = paired.ends_with()?;
    if household.removed(person) {
        return Some(format!("{person} was removed from the household"));
    }
    let agent = matches!(paired, PairedAs::Agent { .. });
    (agent && household.member(person).is_none())
        .then(|| format!("{person} is not in the household, so nothing acts for them"))
}

fn invalid_input(why: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why)
}

/// What a key is paired as, for people.
fn describe(paired: &PairedAs) -> String {
    match paired {
        PairedAs::Device {
            role,
            origin: Some(origin),
            ..
        } => format!("a device with the role {role} at {origin}"),
        PairedAs::Device { role, .. } => format!("a device with the role {role}"),
        PairedAs::Service(name) => format!("the service {name}"),
        PairedAs::Agent { name, acts_for } => format!("{acts_for}'s agent {name}"),
    }
}

/// Whether everything `a` allows, `b` allows too.
fn narrower_or_equal(a: &Scope, b: &Scope) -> bool {
    match (&a.rules, &b.rules) {
        (_, None) => true,
        (None, Some(_)) => false,
        (Some(a), Some(_)) => a.iter().all(|rule| match rule.split_once('/') {
            // An app rule is within `b` only if `b` has the same app rule.
            None => b.rules().any(|r| r == rule),
            Some((app, method)) => b.allows(app, method),
        }),
    }
}

pub(crate) fn not_paired(peer: &PeerId) -> Denied {
    Denied(format!("{} is not paired with this node", peer.fmt_short()))
}

pub(crate) fn out_of_scope(req: &AuthRequest<'_>) -> Denied {
    Denied(format!(
        "{} is not allowed {}/{}",
        req.peer.fmt_short(),
        req.app,
        req.method
    ))
}

impl Inner {
    /// Writes the file again if the last write failed.
    fn retry(&mut self) -> io::Result<()> {
        if self.stale {
            self.persist()?;
        }
        Ok(())
    }

    fn persist(&mut self) -> io::Result<()> {
        let result = self.write_file();
        self.stale = result.is_err();
        result
    }

    fn write_file(&self) -> io::Result<()> {
        let Some(path) = &self.file else {
            return Ok(());
        };
        let mut text = String::new();
        for (peer, scope) in &self.peers {
            text.push_str(&peer.to_string());
            for rule in scope.rules() {
                text.push(' ');
                text.push_str(rule);
            }
            if scope.is_none() {
                text.push_str(&format!(" {PERSON_MARK}{NOTHING_WORD}"));
            }
            match self.holders.get(peer).unwrap_or(&PairedAs::preview()) {
                PairedAs::Device {
                    role,
                    person,
                    origin,
                } => {
                    if let Some(person) = person {
                        text.push(' ');
                        text.push(PERSON_MARK);
                        text.push_str(person.as_str());
                    }
                    text.push_str(&format!(" {PERSON_MARK}{ROLE_WORD}{role}"));
                    if let Some(origin) = origin {
                        text.push_str(&format!(" {PERSON_MARK}{ORIGIN_WORD}{origin}"));
                    }
                }
                PairedAs::Service(name) => {
                    text.push_str(&format!(" {PERSON_MARK}{SERVICE_WORD}{name}"));
                }
                PairedAs::Agent { name, acts_for } => {
                    text.push_str(&format!(
                        " {PERSON_MARK}{acts_for} {PERSON_MARK}{AGENT_WORD}{name}"
                    ));
                }
            }
            text.push('\n');
        }
        write_atomically(path, text.as_bytes())
    }
}

type Parsed = (BTreeMap<PeerId, Scope>, BTreeMap<PeerId, PairedAs>);

/// What starts a role after the `@` in a peers file. No person's name holds
/// a `:`, so neither this nor [`SERVICE_WORD`] is ever read as one.
const ROLE_WORD: &str = "role:";
/// What starts a service's name after the `@` in a peers file.
const SERVICE_WORD: &str = "service:";
/// What starts an agent's name after the `@` in a peers file.
const AGENT_WORD: &str = "agent:";
/// What starts a device's web origin after the `@` in a peers file.
const ORIGIN_WORD: &str = "origin:";
/// What stands in a peers file, after the `@`, for a scope of nothing, since
/// a line with no rules is a scope of everything.
const NOTHING_WORD: &str = "scope:none";

/// A peers file: each line a key, its rules, and words starting with `@`,
/// which may stand anywhere after the key: at most one `@NAME` and one
/// `@role:ROLE` and one `@origin:ORIGIN` for a device, one `@service:NAME`
/// alone, or one `@agent:NAME` and the `@NAME` it acts for; and
/// `@scope:none` in place of rules, for a key that may use nothing. A device with
/// no role is a [`Role::Preview`] one, as a file from before roles has.
/// A node from before roles, or before agents, refuses a file that has them,
/// rather than read one as a person's name.
fn parse(text: &str) -> io::Result<Parsed> {
    let invalid = |why: String| io::Error::new(io::ErrorKind::InvalidData, why);
    let entries = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(|line| {
            let mut words = line.split_whitespace();
            let key = words.next().unwrap_or_default();
            let peer = PeerId::from_str(key).map_err(|e| invalid(format!("peer {key}: {e}")))?;
            let bad = |why: &str| invalid(format!("peer {key}: {why}"));
            let (marked, rules): (Vec<&str>, Vec<&str>) =
                words.partition(|word| word.starts_with(PERSON_MARK));
            let (mut person, mut role, mut service, mut origin) = (None, None, None, None);
            let mut agent = None;
            let mut nothing = false;
            for word in marked {
                let word = &word[PERSON_MARK.len_utf8()..];
                if word == NOTHING_WORD {
                    nothing = true;
                } else if let Some(name) = word.strip_prefix(ROLE_WORD) {
                    let r = Role::from_str(name).map_err(|e| bad(&e.to_string()))?;
                    if role.replace(r).is_some() {
                        return Err(bad("more than one role"));
                    }
                } else if let Some(text) = word.strip_prefix(ORIGIN_WORD) {
                    let o = WebOrigin::new(text).map_err(|e| bad(&e.to_string()))?;
                    if origin.replace(o).is_some() {
                        return Err(bad("more than one origin"));
                    }
                } else if let Some(name) = word.strip_prefix(SERVICE_WORD) {
                    let n = Person::new(name)
                        .map_err(|_| bad(&format!("{name:?} is not a service's name")))?;
                    if service.replace(n).is_some() {
                        return Err(bad("more than one service"));
                    }
                } else if let Some(name) = word.strip_prefix(AGENT_WORD) {
                    let n = Person::new(name)
                        .map_err(|_| bad(&format!("{name:?} is not an agent's name")))?;
                    if agent.replace(n).is_some() {
                        return Err(bad("more than one agent"));
                    }
                } else {
                    let p = Person::new(word).map_err(|e| bad(&e.to_string()))?;
                    if person.replace(p).is_some() {
                        return Err(bad("more than one person"));
                    }
                }
            }
            let paired = match (service, person, role, origin) {
                (None, Some(acts_for), None, None) if agent.is_some() => PairedAs::Agent {
                    name: agent.expect("there is one"),
                    acts_for,
                },
                _ if agent.is_some() => {
                    return Err(bad(
                        "an agent acts for a person, and has no role or origin of a device's",
                    ));
                }
                (Some(name), None, None, None) => PairedAs::Service(name),
                (Some(_), _, _, _) => {
                    return Err(bad(
                        "a service has no person, and no role or origin of a device's",
                    ));
                }
                (None, person, role, origin) => PairedAs::Device {
                    role: role.unwrap_or(Role::Preview),
                    person,
                    origin,
                },
            };
            paired.check().map_err(|e| bad(&e.to_string()))?;
            let scope = if nothing && !rules.is_empty() {
                return Err(bad("rules, and @scope:none, which is none"));
            } else if nothing {
                Scope::none()
            } else if rules.is_empty() {
                Scope::all()
            } else {
                Scope::only(rules).map_err(|e| invalid(format!("peer {key}: {e}")))?
            };
            Ok((peer, scope, paired))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut peers = BTreeMap::new();
    let mut holders = BTreeMap::new();
    for (peer, scope, paired) in entries {
        // Two lines for one key would leave its scope to their order.
        if peers.insert(peer, scope).is_some() {
            return Err(invalid(format!("peer {peer} is listed twice")));
        }
        holders.insert(peer, paired);
    }
    Ok((peers, holders))
}

/// Writes `bytes` beside `path`, then renames over it, so a reader sees the
/// old file or the new one and never half of either.
pub(crate) fn write_atomically(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let mut file = opts.open(&tmp)?;
    // `mode` applies only when the file is created; a leftover from a crash
    // keeps whatever it had.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
    }
    file.write_all(bytes)?;
    file.sync_all()?;
    std::fs::rename(&tmp, path)?;
    // The rename lives in the directory; until that is synced too, a power
    // cut can bring back the old file and drop the change.
    #[cfg(unix)]
    {
        let dir = match path.parent() {
            Some(dir) if !dir.as_os_str().is_empty() => dir,
            _ => Path::new("."),
        };
        std::fs::File::open(dir)?.sync_all()?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addr::NodeKey;

    #[test]
    fn a_scope_allows_what_its_rules_name() {
        let scope = Scope::only(["pub/get", "pub/list", "chat"]).unwrap();
        assert!(scope.allows("pub", "get"));
        assert!(!scope.allows("pub", "publish"));
        assert!(scope.allows("chat", "anything"));
        assert!(!scope.allows("pub-build", "chat"));
        // Kuri Link's reserved methods of a named app, and no other app's.
        assert!(scope.allows("pub", crate::ADDR_METHOD));
        assert!(!scope.allows("pub-build", crate::ADDR_METHOD));
        assert!(Scope::all().allows("x", "y"));
        assert_eq!(scope.to_string(), "only chat pub/get pub/list");
        assert_eq!(Scope::all().to_string(), "all apps");
        assert_eq!(
            Scope::only(["all", "apps"]).unwrap().to_string(),
            "only all apps"
        );
    }

    #[test]
    fn bad_rules_and_empty_scopes_are_refused() {
        for rule in [
            "", "/", "pub/", "/get", "a/b/c", "pub get", "#pub", "p\u{7}",
        ] {
            assert!(Scope::only([rule]).is_err(), "{rule:?}");
        }
        assert!(Scope::only(Vec::<String>::new()).is_err());
    }

    /// Nothing is not everything, though neither has a rule: in the set, in
    /// its file, and when it is read again.
    #[test]
    fn a_scope_of_nothing_is_kept_as_nothing() {
        let none = Scope::none();
        assert!(none.is_none() && !none.is_all() && !Scope::all().is_none());
        assert!(!none.allows("pub", "get") && !none.allows("pub", crate::ADDR_METHOD));
        assert_eq!(none.to_string(), "nothing");
        assert!(narrower_or_equal(&none, &Scope::only(["pub"]).unwrap()));
        assert!(!narrower_or_equal(&Scope::only(["pub"]).unwrap(), &none));

        let dir = std::env::temp_dir().join(format!("kuri-link-nothing-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers");
        let key = NodeKey::generate().public();
        let page = PairedAs::device(Role::Page, Some(Person::new("ana").unwrap()));
        let set = PeerSet::open(&path).unwrap();
        set.insert_as(key, Scope::only(["pub/get"]).unwrap(), page.clone())
            .unwrap();
        assert!(set.rescope(key, Scope::none()).unwrap());
        assert!(!set.allows(&key, "pub", "get"));
        let set = PeerSet::open(&path).unwrap();
        assert_eq!(set.scope(&key), Some(Scope::none()));
        assert_eq!(set.paired_as(&key), Some(page), "still paired as it was");
        assert!(!set.allows(&key, "pub", "get"));
        assert!(set.rescope(key, Scope::only(["pub"]).unwrap()).unwrap());
        let set = PeerSet::open(&path).unwrap();
        assert!(set.allows(&key, "pub", "get"), "and given something again");
        std::fs::write(&path, format!("{key} pub @scope:none\n")).unwrap();
        assert!(PeerSet::open(&path).is_err(), "rules and none at once");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn scopes_are_kept_in_the_file_and_a_bare_key_is_everything() {
        let dir = std::env::temp_dir().join(format!("kuri-link-scope-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers");
        let (a, b) = (NodeKey::generate().public(), NodeKey::generate().public());
        std::fs::write(&path, format!("# hand-written\n{a}\n")).unwrap();
        let set = PeerSet::open(&path).unwrap();
        assert_eq!(set.scope(&a), Some(Scope::all()));
        let narrow = Scope::only(["pub/get"]).unwrap();
        assert!(set.insert_scoped(b, narrow.clone()).unwrap());
        assert!(!set.insert_scoped(b, narrow.clone()).unwrap());
        assert!(!set.insert(b).unwrap(), "insert leaves a scope alone");
        assert!(set.allows(&b, "pub", "get"));
        assert!(!set.allows(&b, "pub", "publish"));
        let again = PeerSet::open(&path).unwrap();
        assert_eq!(again.scope(&a), Some(Scope::all()));
        assert_eq!(again.scope(&b), Some(narrow));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_key_listed_twice_is_refused() {
        let dir = std::env::temp_dir().join(format!("kuri-link-twice-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers");
        let a = NodeKey::generate().public();
        std::fs::write(&path, format!("{a} echo/read\n{a}\n")).unwrap();
        assert!(PeerSet::open(&path).is_err());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A narrowing whose write failed is written by its retry, which changes
    /// nothing in memory. The write is made to fail by a directory where the
    /// file goes, which no rename can replace, as root or not.
    #[test]
    fn retrying_a_failed_narrowing_writes_the_file() {
        let dir = std::env::temp_dir().join(format!("kuri-link-retry-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers");
        let set = PeerSet::open(&path).unwrap();
        let a = NodeKey::generate().public();
        set.insert(a).unwrap();
        let narrow = Scope::only(["echo/read"]).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        std::fs::write(path.join("in-the-way"), b"").unwrap();
        assert!(set.insert_scoped(a, narrow.clone()).is_err());
        assert_eq!(set.scope(&a), Some(narrow.clone()), "a narrowing stands");
        std::fs::remove_dir_all(&path).unwrap();
        assert!(!set.insert_scoped(a, narrow.clone()).unwrap());
        assert_eq!(PeerSet::open(&path).unwrap().scope(&a), Some(narrow));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_persons_name_is_lower_case_letters_digits_and_dashes() {
        for name in ["ana", "bo-2", "x", &"a".repeat(MAX_PERSON)] {
            assert!(Person::new(name).is_ok(), "{name:?}");
        }
        for name in [
            "",
            "Ana",
            "ana bo",
            "ana_bo",
            "@ana",
            "é",
            &"a".repeat(MAX_PERSON + 1),
        ] {
            assert!(Person::new(name).is_err(), "{name:?}");
        }
        assert!(
            Scope::only(["@ana"]).is_err(),
            "@ marks a person, never a rule"
        );
    }

    /// A node from before persons keeps `@NAME` as a rule and writes rules
    /// back sorted, which puts it first; it is read the same wherever it is.
    #[test]
    fn a_person_is_read_anywhere_on_the_line_and_written_last() {
        let dir = std::env::temp_dir().join(format!("kuri-link-person-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers");
        let [a, b, c, d] = [(); 4].map(|()| NodeKey::generate().public());
        std::fs::write(
            &path,
            format!("{a} @ana pub/get\n{b} pub/get @bo pub/put\n{c} @cy\n{d} pub\n"),
        )
        .unwrap();
        let set = PeerSet::open(&path).unwrap();
        let ana = Person::new("ana").unwrap();
        assert_eq!(set.person(&a), Some(ana.clone()));
        assert_eq!(set.scope(&a), Some(Scope::only(["pub/get"]).unwrap()));
        assert_eq!(set.person(&b), Some(Person::new("bo").unwrap()));
        assert_eq!(
            set.scope(&b),
            Some(Scope::only(["pub/get", "pub/put"]).unwrap())
        );
        assert_eq!(set.person(&c), Some(Person::new("cy").unwrap()));
        assert_eq!(
            set.scope(&c),
            Some(Scope::all()),
            "a person alone is no rule"
        );
        assert_eq!(set.person(&d), None);
        // Any change writes the whole file, each person after the rules,
        // and the role last.
        set.remove(&d).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(&format!("{a} pub/get @ana @role:preview\n")),
            "{text}"
        );
        assert!(
            text.contains(&format!("{b} pub/get pub/put @bo @role:preview\n")),
            "{text}"
        );
        assert!(text.contains(&format!("{c} @cy @role:preview\n")), "{text}");
        assert_eq!(PeerSet::open(&path).unwrap().person(&a), Some(ana));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_line_with_two_persons_or_a_bad_one_is_refused() {
        let dir = std::env::temp_dir().join(format!("kuri-link-persons-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers");
        let a = NodeKey::generate().public();
        for line in [
            format!("{a} @ana @bo\n"),
            format!("{a} @Ana\n"),
            format!("{a} @\n"),
        ] {
            std::fs::write(&path, &line).unwrap();
            assert!(PeerSet::open(&path).is_err(), "{line:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn pairing_again_keeps_whose_a_key_is_unless_it_names_someone() {
        let set = PeerSet::new();
        let a = NodeKey::generate().public();
        let (ana, bo) = (Person::new("ana").unwrap(), Person::new("bo").unwrap());
        assert!(set.insert_for(a, Scope::all(), Some(ana.clone())).unwrap());
        let narrow = Scope::only(["pub/get"]).unwrap();
        assert!(set.insert_scoped(a, narrow.clone()).unwrap());
        assert_eq!(set.person(&a), Some(ana.clone()), "kept");
        assert!(
            !set.insert_for(a, narrow.clone(), Some(ana)).unwrap(),
            "nothing changed"
        );
        assert!(
            set.insert_for(a, narrow, Some(bo.clone())).unwrap(),
            "only the person changed"
        );
        assert_eq!(set.person(&a), Some(bo));
        set.remove(&a).unwrap();
        set.insert(a).unwrap();
        assert_eq!(set.person(&a), None, "unpaired is forgotten, person too");
    }

    #[test]
    fn a_persons_requests_carry_their_name_and_no_one_elses_carry_any() {
        let set = PeerSet::new();
        let (a, b) = (NodeKey::generate().public(), NodeKey::generate().public());
        set.insert_for(a, Scope::all(), Some(Person::new("ana").unwrap()))
            .unwrap();
        set.insert(b).unwrap();
        let ask = |peer| {
            let req = AuthRequest {
                peer,
                app: "pub",
                method: "get",
                credential: None,
            };
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(set.authorize(req))
                .unwrap()
        };
        let text = |s: &str| Value::Text(s.into());
        let theirs = ask(a);
        assert_eq!(theirs.person(), Some(Person::new("ana").unwrap()));
        assert_eq!(
            theirs.claims,
            Value::Map(vec![
                (text("person"), text("ana")),
                (text("role"), text("preview"))
            ])
        );
        // No one's: no person, and still a role, the narrowest.
        assert_eq!(
            ask(b).claims,
            Value::Map(vec![(text("role"), text("preview"))])
        );
        assert_eq!(ask(b).person(), None);
        assert_eq!(ask(b).role(), Some(Role::Preview));
    }

    fn ask(set: &PeerSet, peer: PeerId) -> Caller {
        ask_for(set, peer, "dot").unwrap()
    }

    fn ask_for(set: &PeerSet, peer: PeerId, app: &str) -> Result<Caller, Denied> {
        let req = AuthRequest {
            peer,
            app,
            method: "household.state",
            credential: None,
        };
        tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap()
            .block_on(set.authorize(req))
    }

    #[test]
    fn a_device_says_its_role_and_a_service_its_name() {
        let set = PeerSet::new();
        let (phone, setup) = (NodeKey::generate().public(), NodeKey::generate().public());
        let ana = Person::new("ana").unwrap();
        set.insert_as(
            phone,
            Scope::all(),
            PairedAs::device(Role::App, Some(ana.clone())),
        )
        .unwrap();
        set.insert_as(
            setup,
            Scope::only(["dot"]).unwrap(),
            PairedAs::Service(Person::new("setup").unwrap()),
        )
        .unwrap();
        let hers = ask(&set, phone);
        assert_eq!(
            (hers.person(), hers.role(), hers.service()),
            (Some(ana), Some(Role::App), None)
        );
        let service = ask(&set, setup);
        assert_eq!(service.person(), None);
        assert_eq!(service.role(), None);
        assert_eq!(service.service(), Some(Person::new("setup").unwrap()));
        let text = |s: &str| Value::Text(s.into());
        assert_eq!(
            service.claims,
            Value::Map(vec![
                (text("service"), text("setup")),
                (text("role"), text("service"))
            ])
        );
    }

    #[test]
    fn a_household_says_its_claims_and_holds_devices_but_not_services() {
        use crate::household::{Given, Household};
        let dir = std::env::temp_dir().join(format!("kuri-link-held-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("household");
        let (phone, setup) = (NodeKey::generate().public(), NodeKey::generate().public());
        let anyone = NodeKey::generate().public();
        let people = PeerSet::new();
        people
            .insert_as(
                phone,
                Scope::all(),
                PairedAs::device(Role::App, Some(Person::new("bo").unwrap())),
            )
            .unwrap();
        people
            .insert_as(anyone, Scope::all(), PairedAs::device(Role::Preview, None))
            .unwrap();
        people
            .insert_as(
                setup,
                Scope::all(),
                PairedAs::Service(Person::new("setup").unwrap()),
            )
            .unwrap();
        let household = Household::open(&path).unwrap();
        household
            .set(Given::from_words(4, ["ana=owner", "bo=minor"]).unwrap())
            .unwrap();
        let set = people.clone().with_household(household);
        let text = |s: &str| Value::Text(s.into());
        assert_eq!(
            ask(&set, phone).claims,
            Value::Map(vec![
                (text("person"), text("bo")),
                (text("role"), text("app")),
                (text("household"), Value::Bool(true)),
                (text("minor"), Value::Bool(true)),
                (text("owner"), Value::Bool(false)),
            ])
        );
        // A device for no one is the narrowest.
        let Value::Map(claims) = ask(&set, anyone).claims else {
            panic!("claims are a map")
        };
        assert_eq!(
            claims[1..],
            [
                (text("household"), Value::Bool(false)),
                (text("minor"), Value::Bool(true)),
                (text("owner"), Value::Bool(false)),
            ]
        );
        // A service's claims carry no household: it is no one.
        let caller = ask(&set, setup);
        assert_eq!(caller.service(), Some(Person::new("setup").unwrap()));
        let Value::Map(claims) = caller.claims else {
            panic!("claims are a map")
        };
        assert!(claims
            .iter()
            .all(|(k, _)| *k != text("household") && *k != text("minor") && *k != text("owner")));

        // Started again: the copy setup gave holds every device, and no
        // service.
        let set = people.with_household(Household::open(&path).unwrap());
        let req = |peer| AuthRequest {
            peer,
            app: "dot",
            method: "household.state",
            credential: None,
        };
        let block_on = |f| {
            tokio::runtime::Builder::new_current_thread()
                .build()
                .unwrap()
                .block_on(f)
        };
        assert!(block_on(set.authorize(req(phone))).is_err());
        assert!(block_on(set.authorize(req(anyone))).is_err());
        assert!(block_on(set.authorize(req(setup))).is_ok());
        assert!(!set.allows(&phone, "dot", "household.state"));
        assert!(set.allows(&setup, "dot", "household.state"));
        // Nor is a device paired for anyone while held: setup may have
        // removed them while the gateway was down.
        let new = NodeKey::generate().public();
        let ana_app = PairedAs::device(Role::App, Some(Person::new("ana").unwrap()));
        let e = set
            .insert_as(new, Scope::all(), ana_app.clone())
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(!set.contains(&new));
        set.household()
            .unwrap()
            .set(Given::from_words(5, ["ana=owner", "bo=removed"]).unwrap())
            .unwrap();
        assert!(block_on(set.authorize(req(anyone))).is_ok());
        // Bo's own device, still paired, is refused at once: it does not
        // wait for setup to unpair it.
        let Denied(why) = block_on(set.authorize(req(phone))).unwrap_err();
        assert!(why.contains("bo was removed"), "{why}");
        assert!(set.contains(&phone));
        assert!(!set.allows(&phone, "dot", "household.state"));
        // A ticket issued for bo before bo was removed pairs no one.
        let late = NodeKey::generate().public();
        let e = set
            .insert_for(late, Scope::all(), Some(Person::new("bo").unwrap()))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert!(!set.contains(&late));
        // Nor is bo's old device paired again, with a ticket for no one,
        // which keeps whose a device was.
        let e = set.insert_for(phone, Scope::all(), None).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        set.insert_as(new, Scope::all(), ana_app).unwrap();
        assert!(set.allows(&new, "dot", "household.state"));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn what_a_key_is_paired_as_never_changes() {
        let set = PeerSet::new();
        let (phone, setup) = (NodeKey::generate().public(), NodeKey::generate().public());
        let device = |role, person: Option<&str>| {
            PairedAs::device(role, person.map(|p| Person::new(p).unwrap()))
        };
        let service = |name: &str| PairedAs::Service(Person::new(name).unwrap());
        set.insert_as(phone, Scope::all(), device(Role::Page, Some("ana")))
            .unwrap();
        set.insert_as(setup, Scope::all(), service("setup"))
            .unwrap();
        let refused = [
            (phone, device(Role::App, Some("ana"))),
            (phone, service("setup")),
            (setup, service("pub-drive")),
            (setup, device(Role::Setup, None)),
        ];
        for (peer, next) in refused {
            let before = set.paired_as(&peer);
            let e = set
                .insert_as(peer, Scope::only(["x"]).unwrap(), next)
                .unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "{e}");
            assert_eq!(set.paired_as(&peer), before);
            assert_eq!(set.scope(&peer), Some(Scope::all()));
        }
        // A service's key is no one's.
        let e = set
            .insert_for(setup, Scope::all(), Some(Person::new("ana").unwrap()))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        // The same role again narrows the scope and keeps the person.
        assert!(set
            .insert_as(
                phone,
                Scope::only(["pub"]).unwrap(),
                device(Role::Page, None)
            )
            .unwrap());
        assert_eq!(set.paired_as(&phone), Some(device(Role::Page, Some("ana"))));
        // A pairing from before roles keeps what the key was paired as.
        set.insert_scoped(setup, Scope::only(["dot"]).unwrap())
            .unwrap();
        assert_eq!(set.paired_as(&setup), Some(service("setup")));
    }

    #[test]
    fn roles_and_services_are_kept_in_the_file() {
        let dir = std::env::temp_dir().join(format!("kuri-link-roles-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers");
        let (a, b, c) = (
            NodeKey::generate().public(),
            NodeKey::generate().public(),
            NodeKey::generate().public(),
        );
        {
            let set = PeerSet::open(&path).unwrap();
            set.insert_as(
                a,
                Scope::only(["pub"]).unwrap(),
                PairedAs::device(Role::Setup, Some(Person::new("ana").unwrap())),
            )
            .unwrap();
            set.insert_as(
                b,
                Scope::all(),
                PairedAs::Service(Person::new("setup").unwrap()),
            )
            .unwrap();
        }
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(&format!("{a} pub @ana @role:setup\n")),
            "{text}"
        );
        assert!(text.contains(&format!("{b} @service:setup\n")), "{text}");
        // A line from before roles is a preview device's.
        std::fs::write(&path, format!("{text}{c} @bo\n")).unwrap();
        let set = PeerSet::open(&path).unwrap();
        assert_eq!(
            set.paired_as(&a),
            Some(PairedAs::device(
                Role::Setup,
                Some(Person::new("ana").unwrap())
            ))
        );
        assert_eq!(
            set.paired_as(&b),
            Some(PairedAs::Service(Person::new("setup").unwrap()))
        );
        assert_eq!(
            set.paired_as(&c),
            Some(PairedAs::device(
                Role::Preview,
                Some(Person::new("bo").unwrap())
            ))
        );
        for bad in [
            format!("{c} @role:app @role:page"),
            format!("{c} @role:service"),
            format!("{c} @role:owner"),
            format!("{c} @service:setup @ana"),
            format!("{c} @service:setup @role:app"),
            format!("{c} @service:setup @service:dot"),
            format!("{c} @service:Setup"),
        ] {
            std::fs::write(&path, format!("{bad}\n")).unwrap();
            let e = PeerSet::open(&path).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn web_origins_read_as_a_browser_says_them() {
        for (text, read) in [
            ("https://setup.example", "https://setup.example"),
            ("HTTPS://Setup.Example:443/", "https://setup.example"),
            ("http://home.lan:80", "http://home.lan"),
            ("http://home.lan:8080", "http://home.lan:8080"),
            ("https://192.168.1.2:8443", "https://192.168.1.2:8443"),
            ("http://[::1]:3000", "http://[::1]:3000"),
            ("https://[2001:db8::1]", "https://[2001:db8::1]"),
            ("https://[2001:0DB8::0001]", "https://[2001:db8::1]"),
            ("http://[0:0:0:0:0:0:0:1]:3000", "http://[::1]:3000"),
            ("https://[::ffff:192.0.2.1]", "https://[::ffff:c000:201]"),
            ("https://[1:0:0:2:0:0:0:3]", "https://[1:0:0:2::3]"),
            ("https://[1:0:2:0:3:0:4:0]", "https://[1:0:2:0:3:0:4:0]"),
            ("https://[::]", "https://[::]"),
        ] {
            assert_eq!(WebOrigin::new(text).unwrap().as_str(), read, "{text}");
        }
        for bad in [
            "",
            "null",
            "setup.example",
            "ftp://setup.example",
            "https://",
            "https://setup.example/page",
            "https://setup.example?x",
            "https://user@setup.example",
            "https://setup.example:",
            "https://setup.example:0",
            "https://setup.example:65536",
            "https://setup.example:+1",
            "https://set up.example",
            "https://[::1",
            "https://[nope]",
            "https://[::1]x",
        ] {
            assert!(WebOrigin::new(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn a_device_bound_to_an_origin_is_carried_only_from_it() {
        let origin = |s: &str| Some(WebOrigin::new(s).unwrap());
        let bound = |role| PairedAs::Device {
            role,
            person: None,
            origin: origin("https://setup.example"),
        };
        let at = Some("https://setup.example");
        let elsewhere = Some("https://evil.example");
        let sandboxed = Some("null");
        // Bound: from that origin alone, however the browser spells it.
        for role in [Role::Setup, Role::Page, Role::Preview] {
            assert!(bound(role).reached_from(at));
            assert!(bound(role).reached_from(Some("HTTPS://SETUP.EXAMPLE:443")));
            assert!(!bound(role).reached_from(elsewhere));
            assert!(!bound(role).reached_from(sandboxed));
            assert!(!bound(role).reached_from(None), "nor from a native client");
        }
        // Unbound: an app, setup or service only natively; a page anywhere.
        for paired in [
            PairedAs::device(Role::App, None),
            PairedAs::device(Role::Setup, None),
            PairedAs::Service(Person::new("setup").unwrap()),
        ] {
            assert!(paired.reached_from(None), "{paired:?}");
            assert!(!paired.reached_from(at), "{paired:?}");
            assert!(!paired.reached_from(sandboxed), "{paired:?}");
        }
        for role in [Role::Page, Role::Preview] {
            let paired = PairedAs::device(role, None);
            assert!(paired.reached_from(None) && paired.reached_from(elsewhere));
            assert!(paired.reached_from(sandboxed));
        }
        // An app is never bound to an origin, and one made bound by hand,
        // past `check`, is still carried only natively.
        assert!(bound(Role::App).check().is_err());
        assert!(!bound(Role::App).reached_from(at));
        assert!(bound(Role::App).reached_from(None));

        let set = PeerSet::new();
        let (setup, app, gone) = (
            NodeKey::generate().public(),
            NodeKey::generate().public(),
            NodeKey::generate().public(),
        );
        set.insert_as(setup, Scope::all(), bound(Role::Setup))
            .unwrap();
        set.insert_as(app, Scope::all(), PairedAs::device(Role::App, None))
            .unwrap();
        assert!(set.relays(&setup, at) && !set.relays(&setup, None));
        assert!(set.relays(&app, None) && !set.relays(&app, at));
        assert!(!set.relays(&gone, None), "not paired, not carried");
        let e = set
            .insert_as(gone, Scope::all(), bound(Role::App))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert!(!set.contains(&gone));
        // Its origin never changes, as its role never does.
        let moved = PairedAs::Device {
            role: Role::Setup,
            person: None,
            origin: origin("https://evil.example"),
        };
        let e = set.insert_as(setup, Scope::all(), moved).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        let unbound = PairedAs::device(Role::Setup, None);
        let e = set
            .insert_as(setup, Scope::all(), unbound.clone())
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "nor is it unbound");
        assert!(set.relays(&setup, at));
        set.insert_as(setup, Scope::all(), bound(Role::Setup))
            .expect("paired again as it is");
        let native_setup = NodeKey::generate().public();
        set.insert_as(native_setup, Scope::all(), unbound).unwrap();
        let e = set
            .insert_as(native_setup, Scope::all(), bound(Role::Setup))
            .unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput, "nor bound later");
        // Paired again without a role named, it keeps its origin.
        set.insert_for(setup, Scope::all(), Some(Person::new("ana").unwrap()))
            .unwrap();
        assert!(set.relays(&setup, at) && !set.relays(&setup, None));
    }

    #[test]
    fn setup_widens_and_narrows_a_device_it_paired_and_no_other() {
        let set = PeerSet::new();
        let (phone, stranger) = (NodeKey::generate().public(), NodeKey::generate().public());
        let paired = PairedAs::Device {
            role: Role::Setup,
            person: Some(Person::new("ana").unwrap()),
            origin: Some(WebOrigin::new("https://setup.example").unwrap()),
        };
        set.insert_as(phone, Scope::only(["pub/get"]).unwrap(), paired.clone())
            .unwrap();
        assert!(set
            .rescope(phone, Scope::only(["pub", "dot"]).unwrap())
            .unwrap());
        assert!(set.allows(&phone, "dot", "household.state"));
        assert_eq!(
            set.paired_as(&phone),
            Some(paired.clone()),
            "still what it was"
        );
        assert!(!set
            .rescope(phone, Scope::only(["pub", "dot"]).unwrap())
            .unwrap());
        assert!(set
            .rescope(phone, Scope::only(["pub/get"]).unwrap())
            .unwrap());
        assert!(!set.allows(&phone, "dot", "household.state"));
        assert_eq!(set.paired_as(&phone), Some(paired));

        for key in [stranger, phone] {
            set.remove(&phone).unwrap();
            let e = set.rescope(key, Scope::all()).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::NotFound);
            assert!(!set.contains(&key), "never admitted by a rescope");
        }
    }

    #[test]
    fn a_rescope_is_kept_and_refused_for_whom_the_household_refuses() {
        use crate::household::{Given, Household};
        let dir = std::env::temp_dir().join(format!("kuri-link-rescope-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers");
        let (ana, bo) = (NodeKey::generate().public(), NodeKey::generate().public());
        let household = Household::new();
        let set = PeerSet::open(&path)
            .unwrap()
            .with_household(household.clone());
        let device = |name: &str| PairedAs::device(Role::App, Some(Person::new(name).unwrap()));
        let narrow = Scope::only(["pub/get"]).unwrap();
        set.insert_as(ana, narrow.clone(), device("ana")).unwrap();
        set.insert_as(bo, narrow.clone(), device("bo")).unwrap();
        set.rescope(ana, Scope::all()).unwrap();
        assert_eq!(
            PeerSet::open(&path).unwrap().scope(&ana),
            Some(Scope::all())
        );

        household
            .set(Given::from_words(1, ["ana=adult", "bo=removed"]).unwrap())
            .unwrap();
        let e = set.rescope(bo, Scope::all()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        assert_eq!(set.scope(&bo), Some(narrow.clone()));
        set.rescope(ana, narrow.clone()).unwrap();
        assert_eq!(PeerSet::open(&path).unwrap().scope(&ana), Some(narrow));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// After a start, setup narrows a device before it gives the household
    /// that has the device served again.
    #[test]
    fn a_held_device_can_be_narrowed_and_none_paired() {
        use crate::household::{Given, Household};
        let dir =
            std::env::temp_dir().join(format!("kuri-link-held-rescope-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let given = || Given::from_words(1, ["ana=adult", "bo=removed"]).unwrap();
        let ana = NodeKey::generate().public();
        let bo = NodeKey::generate().public();
        let device = |name: &str| PairedAs::device(Role::App, Some(Person::new(name).unwrap()));
        let open = || {
            let household = Household::open(dir.join("household")).unwrap();
            PeerSet::open(dir.join("peers"))
                .unwrap()
                .with_household(household)
        };
        let set = open();
        set.insert_as(ana, Scope::all(), device("ana")).unwrap();
        set.insert_as(bo, Scope::all(), device("bo")).unwrap();
        set.household().unwrap().set(given()).unwrap();

        let set = open();
        assert!(set.household().unwrap().held());
        let narrow = Scope::only(["pub/get"]).unwrap();
        assert!(set.rescope(ana, narrow.clone()).unwrap());
        assert!(!set.allows(&ana, "pub", "get"), "still held");
        for (key, name) in [(NodeKey::generate().public(), "ana"), (ana, "ana")] {
            let e = set
                .insert_as(key, Scope::all(), device(name))
                .expect_err("pairs none");
            assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        }
        let e = set.rescope(bo, narrow.clone()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::PermissionDenied);
        set.household().unwrap().set(given()).unwrap();
        assert!(set.allows(&ana, "pub", "get") && !set.allows(&ana, "pub", "put"));
        assert_eq!(set.scope(&ana), Some(narrow));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_peers_file_keeps_a_devices_origin() {
        let dir = std::env::temp_dir().join(format!("kuri-link-origin-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers");
        let a = NodeKey::generate().public();
        let setup = PairedAs::Device {
            role: Role::Setup,
            person: Some(Person::new("ana").unwrap()),
            origin: Some(WebOrigin::new("https://setup.example").unwrap()),
        };
        PeerSet::open(&path)
            .unwrap()
            .insert_as(a, Scope::all(), setup.clone())
            .unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(
            text.contains(&format!(
                "{a} @ana @role:setup @origin:https://setup.example\n"
            )),
            "{text}"
        );
        assert_eq!(PeerSet::open(&path).unwrap().paired_as(&a), Some(setup));
        for bad in [
            format!("{a} @role:setup @origin:setup.example"),
            format!("{a} @role:setup @origin:https://a.example @origin:https://b.example"),
            format!("{a} @role:app @origin:https://setup.example"),
            format!("{a} @service:setup @origin:https://setup.example"),
        ] {
            std::fs::write(&path, format!("{bad}\n")).unwrap();
            let e = PeerSet::open(&path).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_agent_acts_for_its_person_and_is_not_them() {
        use crate::household::{Given, Household};
        let dir = std::env::temp_dir().join(format!("kuri-link-agent-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("peers");
        let person = |name: &str| Person::new(name).unwrap();
        let agent = |name: &str, whom: &str| PairedAs::Agent {
            name: person(name),
            acts_for: person(whom),
        };
        let key = NodeKey::generate().public();
        let scope = Scope::only(["pub-build"]).unwrap();
        let set = PeerSet::open(&path).unwrap();
        set.insert_as(key, scope.clone(), agent("tinker", "ana"))
            .unwrap();

        // It says whom it acts for, and is no one itself.
        let caller = ask_for(&set, key, "pub-build").unwrap();
        let text = |s: &str| Value::Text(s.into());
        let claims = Value::Map(vec![
            (text("agent"), text("tinker")),
            (text("for"), text("ana")),
            (text("role"), text("agent")),
        ]);
        assert_eq!(caller.claims, claims);
        let (name, acts_for) = (person("tinker"), person("ana"));
        assert_eq!(caller.agent(), Some(crate::Agent { name, acts_for }));
        let as_others = (caller.person(), caller.role(), caller.service());
        assert_eq!(as_others, (None, None, None));
        assert_eq!(
            (set.person(&key), agent("tinker", "ana").person()),
            (None, None)
        );

        // What it is paired as never changes.
        for other in [
            agent("tinker", "bo"),
            agent("other", "ana"),
            PairedAs::device(Role::App, Some(person("ana"))),
            PairedAs::Service(person("tinker")),
        ] {
            let e = set.insert_as(key, Scope::all(), other).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        }
        let e = set.insert_for(key, Scope::all(), Some(person("ana")));
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::InvalidInput);
        assert!(!set.relays(&key, Some("https://page.example")));
        assert!(set.relays(&key, None));

        // The file keeps it, with its scope and with none.
        let line = format!("{key} pub-build @ana @agent:tinker\n");
        assert_eq!(std::fs::read_to_string(&path).unwrap(), line);
        set.rescope(key, Scope::none()).unwrap();
        let read = PeerSet::open(&path).unwrap();
        assert_eq!(read.paired_as(&key), Some(agent("tinker", "ana")));
        assert_eq!(read.scope(&key), Some(Scope::none()));
        read.rescope(key, scope).unwrap();

        // It is served when ana's devices are, and nothing the household
        // says of her is said of it.
        let household = Household::open(dir.join("household")).unwrap();
        let given = |words: [&str; 1]| Given::from_words(1, words).unwrap();
        household.set(given(["ana=owner"])).unwrap();
        let set = PeerSet::open(&path).unwrap().with_household(household);
        assert_eq!(ask_for(&set, key, "pub-build").unwrap().claims, claims);
        assert!(set.allows(&key, "pub-build", "make"));
        let held = Household::open(dir.join("household")).unwrap();
        let set = PeerSet::open(&path).unwrap().with_household(held.clone());
        assert!(ask_for(&set, key, "pub-build").is_err(), "held");
        assert!(!set.allows(&key, "pub-build", "make"));
        // A copy that leaves ana out, and does not say she was removed.
        held.set(Given::from_words(2, ["bo=owner"]).unwrap())
            .unwrap();
        let e = ask_for(&set, key, "pub-build").unwrap_err();
        assert!(e.0.contains("not in the household"), "{e}");
        assert!(!set.allows(&key, "pub-build", "make") && !set.relays(&key, None));
        held.set(Given::from_words(3, ["ana=minor"]).unwrap())
            .unwrap();
        assert_eq!(ask_for(&set, key, "pub-build").unwrap().claims, claims);
        held.set(Given::from_words(4, ["ana=removed"]).unwrap())
            .unwrap();
        let e = ask_for(&set, key, "pub-build").unwrap_err();
        assert!(e.0.contains("removed"), "{e}");
        assert!(!set.allows(&key, "pub-build", "make") && !set.relays(&key, None));
        let other = NodeKey::generate().public();
        let e = set.insert_as(other, Scope::all(), agent("tinker", "ana"));
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::PermissionDenied);

        for bad in [
            "@agent:tinker",
            "@ana @agent:Tinker",
            "@ana @agent:tinker @agent:other",
            "@ana @agent:tinker @role:app",
            "@ana @agent:tinker @service:setup",
            "@ana @agent:tinker @origin:https://setup.example",
        ] {
            std::fs::write(&path, format!("{key} {bad}\n")).unwrap();
            let e = PeerSet::open(&path).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Claims that say anything beside an agent's own are no agent's.
    #[test]
    fn a_caller_is_an_agent_only_by_whole_claims() {
        let text = |s: &str| Value::Text(s.into());
        let whole = [("agent", "tinker"), ("for", "ana"), ("role", "agent")];
        let caller = |claims: &[(&str, &str)]| Caller {
            origin: Origin::InProcess,
            claims: Value::Map(claims.iter().map(|(k, v)| (text(k), text(v))).collect()),
        };
        assert!(caller(&whole).agent().is_some());
        for bad in [
            &whole[..2],
            &whole[1..],
            &[whole[0], whole[2]],
            &[whole[0], whole[1], ("role", "app")],
            &[&whole[..], &[("person", "ana")]].concat(),
            &[&whole[..], &[("service", "setup")]].concat(),
            &[&whole[..], &[("for", "bo")]].concat(),
            &[whole[0], ("for", "Ana"), whole[2]],
        ] {
            assert_eq!(caller(bad).agent(), None, "{bad:?}");
        }
    }

    /// Claims name a person only as one `person` entry holding a name that
    /// is a person's.
    #[test]
    fn a_caller_is_someone_only_by_one_well_formed_name() {
        let caller = |claims| Caller {
            origin: Origin::InProcess,
            claims,
        };
        let text = |s: &str| Value::Text(s.into());
        let one = Value::Map(vec![(text("person"), text("ana"))]);
        assert_eq!(caller(one).person(), Some(Person::new("ana").unwrap()));
        for claims in [
            Value::Null,
            text("ana"),
            Value::Map(vec![(text("person"), text("Ana"))]),
            Value::Map(vec![(text("person"), Value::Integer(1.into()))]),
            Value::Map(vec![
                (text("person"), text("ana")),
                (text("person"), text("bo")),
            ]),
        ] {
            assert_eq!(caller(claims.clone()).person(), None, "{claims:?}");
        }
    }

    /// A role is one well-formed device role; a service is one well-formed
    /// name with the role `service` and no person, whatever else is there.
    #[test]
    fn a_caller_has_a_role_or_is_a_service_only_as_the_claims_say_exactly() {
        let caller = |claims: Vec<(Value, Value)>| Caller {
            origin: Origin::InProcess,
            claims: Value::Map(claims),
        };
        let text = |s: &str| Value::Text(s.into());
        let kv = |k: &str, v: Value| (text(k), v);

        assert_eq!(
            caller(vec![kv("role", text("setup"))]).role(),
            Some(Role::Setup)
        );
        for claims in [
            vec![],
            vec![kv("role", text("owner"))],
            vec![kv("role", text("service"))],
            vec![kv("role", text("App"))],
            vec![kv("role", Value::Integer(1.into()))],
            vec![kv("role", text("app")), kv("role", text("app"))],
        ] {
            assert_eq!(caller(claims.clone()).role(), None, "{claims:?}");
        }
        let null = Caller {
            origin: Origin::InProcess,
            claims: Value::Null,
        };
        assert_eq!((null.role(), null.service()), (None, None));

        let setup = || vec![kv("service", text("setup")), kv("role", text("service"))];
        assert_eq!(
            caller(setup()).service(),
            Some(Person::new("setup").unwrap())
        );
        let with = |extra: (Value, Value)| [setup(), vec![extra]].concat();
        for claims in [
            with(kv("person", text("ana"))),
            with(kv("person", text("Ana"))),
            with(kv("person", Value::Null)),
            with(kv("service", text("setup"))),
            with(kv("role", text("service"))),
            vec![kv("service", text("setup"))],
            vec![kv("service", text("setup")), kv("role", text("app"))],
            vec![kv("service", text("Setup")), kv("role", text("service"))],
            vec![kv("service", Value::Null), kv("role", text("service"))],
        ] {
            assert_eq!(caller(claims.clone()).service(), None, "{claims:?}");
        }
    }

    #[test]
    fn narrower_or_equal_compares_what_scopes_allow() {
        let all = Scope::all();
        let app = Scope::only(["pub"]).unwrap();
        let get = Scope::only(["pub/get"]).unwrap();
        let other = Scope::only(["chat"]).unwrap();
        assert!(narrower_or_equal(&get, &app));
        assert!(narrower_or_equal(&app, &all));
        assert!(!narrower_or_equal(&app, &get));
        assert!(!narrower_or_equal(&all, &app));
        assert!(!narrower_or_equal(&get, &other) && !narrower_or_equal(&other, &get));
    }
}
