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
/// applications or methods, and may belong to a [`Person`]. In the file a
/// peer's line is its key, followed by its scope's rules when it has any,
/// and by `@` and its person's name when it has one.
///
/// As an [`Authorizer`] it admits exactly its members, each to its scope,
/// re-checked on every request: a peer removed while connected is refused
/// from its next request.
#[derive(Clone)]
pub struct PeerSet {
    inner: Arc<RwLock<Inner>>,
    /// Counts the changes, for code that must act as soon as a peer leaves,
    /// such as a gateway whose back end is unpaired.
    changes: Arc<watch::Sender<u64>>,
}

impl Default for PeerSet {
    fn default() -> Self {
        PeerSet {
            inner: Arc::default(),
            changes: Arc::new(watch::Sender::new(0)),
        }
    }
}

#[derive(Default)]
struct Inner {
    peers: BTreeMap<PeerId, Scope>,
    /// Whose each peer is, for the peers that belong to someone.
    persons: BTreeMap<PeerId, Person>,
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

    /// Only what `rules` name, each `app` or `app/method`. At least one rule.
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

    /// The rules, in a stable order; empty for everything.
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
    /// `all apps`, or `only` and the rules separated by spaces, which no
    /// list of rules can be mistaken for.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match &self.rules {
            None => f.write_str("all apps"),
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
        let (peers, persons) = match std::fs::read_to_string(&path) {
            Ok(text) => parse(&text)?,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Default::default(),
            Err(e) => return Err(e),
        };
        Ok(PeerSet {
            inner: Arc::new(RwLock::new(Inner {
                peers,
                persons,
                file: Some(path),
                stale: false,
            })),
            ..PeerSet::default()
        })
    }

    pub fn contains(&self, peer: &PeerId) -> bool {
        self.read().peers.contains_key(peer)
    }

    /// The scope `peer` is admitted within, if it is admitted.
    pub fn scope(&self, peer: &PeerId) -> Option<Scope> {
        self.read().peers.get(peer).cloned()
    }

    /// Whose `peer` is, if it is admitted and belongs to someone.
    pub fn person(&self, peer: &PeerId) -> Option<Person> {
        let inner = self.read();
        inner
            .peers
            .contains_key(peer)
            .then(|| inner.persons.get(peer).cloned())
            .flatten()
    }

    /// Whether `peer` is admitted, to `method` of `app`.
    pub fn allows(&self, peer: &PeerId, app: &str, method: &str) -> bool {
        self.read()
            .peers
            .get(peer)
            .is_some_and(|scope| scope.allows(app, method))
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
        if let Err(e) = inner.persist() {
            inner.peers.remove(&peer);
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

    /// As [`PeerSet::insert_scoped`], and makes `peer` `person`'s. With no
    /// `person`, a peer already admitted stays whose it was, and a new one
    /// belongs to no one. Returns `false` if nothing changed.
    ///
    /// If the file cannot be written, the scope is kept as
    /// [`PeerSet::insert_scoped`] keeps it, and the person goes back to whom
    /// it was.
    pub fn insert_for(
        &self,
        peer: PeerId,
        scope: Scope,
        person: Option<Person>,
    ) -> io::Result<bool> {
        let mut inner = self.write();
        let old_person = inner.persons.get(&peer).cloned();
        let new_person = person.or_else(|| old_person.clone());
        let old = inner.peers.insert(peer, scope.clone());
        if old.as_ref() == Some(&scope) && new_person == old_person {
            inner.retry()?;
            return Ok(false);
        }
        inner.set_person(peer, new_person);
        if let Err(e) = inner.persist() {
            inner.set_person(peer, old_person);
            match old {
                Some(old) if narrower_or_equal(&scope, &old) => {
                    self.changed();
                }
                Some(old) if narrower_or_equal(&old, &scope) => {
                    inner.peers.insert(peer, old);
                }
                _ => {
                    inner.peers.remove(&peer);
                    inner.persons.remove(&peer);
                    self.changed();
                }
            }
            return Err(e);
        }
        self.changed();
        Ok(true)
    }

    /// Stops admitting `peer`, at once. Returns `false` if it was not
    /// admitted.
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
        inner.persons.remove(peer);
        self.changed();
        inner.persist()?;
        Ok(true)
    }

    /// Sees each change to the set.
    pub(crate) fn changes(&self) -> watch::Receiver<u64> {
        self.changes.subscribe()
    }

    fn changed(&self) {
        self.changes.send_modify(|count| *count += 1);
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
                Some(scope) if scope.allows(req.app, req.method) => {
                    Ok(inner.persons.get(&req.peer).cloned())
                }
                Some(_) => Err(out_of_scope(&req)),
            }
        };
        Box::pin(async move {
            verdict.map(|person| Caller {
                origin: Origin::Peer(req.peer),
                claims: person.map_or(Value::Null, |person| person_claims(&person)),
            })
        })
    }
}

/// The claims a request from `person`'s peer carries.
pub(crate) fn person_claims(person: &Person) -> Value {
    Value::Map(vec![(
        Value::Text("person".into()),
        Value::Text(person.as_str().into()),
    )])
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
    fn set_person(&mut self, peer: PeerId, person: Option<Person>) {
        match person {
            Some(person) => self.persons.insert(peer, person),
            None => self.persons.remove(&peer),
        };
    }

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
            if let Some(person) = self.persons.get(peer) {
                text.push(' ');
                text.push(PERSON_MARK);
                text.push_str(person.as_str());
            }
            text.push('\n');
        }
        write_atomically(path, text.as_bytes())
    }
}

type Parsed = (BTreeMap<PeerId, Scope>, BTreeMap<PeerId, Person>);

/// A peers file: each line a key, its rules, and at most one `@NAME`, which
/// may stand anywhere after the key (a node from before persons keeps it as
/// a rule and writes rules back sorted, `@` first).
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
            let (named, rules): (Vec<&str>, Vec<&str>) =
                words.partition(|word| word.starts_with(PERSON_MARK));
            let person = match named.as_slice() {
                [] => None,
                [name] => Some(
                    Person::new(&name[PERSON_MARK.len_utf8()..])
                        .map_err(|e| invalid(format!("peer {key}: {e}")))?,
                ),
                _ => return Err(invalid(format!("peer {key}: more than one person"))),
            };
            let scope = if rules.is_empty() {
                Scope::all()
            } else {
                Scope::only(rules).map_err(|e| invalid(format!("peer {key}: {e}")))?
            };
            Ok((peer, scope, person))
        })
        .collect::<io::Result<Vec<_>>>()?;
    let mut peers = BTreeMap::new();
    let mut persons = BTreeMap::new();
    for (peer, scope, person) in entries {
        // Two lines for one key would leave its scope to their order.
        if peers.insert(peer, scope).is_some() {
            return Err(invalid(format!("peer {peer} is listed twice")));
        }
        if let Some(person) = person {
            persons.insert(peer, person);
        }
    }
    Ok((peers, persons))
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
        // Any change writes the whole file, each person last on its line.
        set.remove(&d).unwrap();
        let text = std::fs::read_to_string(&path).unwrap();
        assert!(text.contains(&format!("{a} pub/get @ana\n")), "{text}");
        assert!(
            text.contains(&format!("{b} pub/get pub/put @bo\n")),
            "{text}"
        );
        assert!(text.contains(&format!("{c} @cy\n")), "{text}");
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
        let theirs = ask(a);
        assert_eq!(theirs.person(), Some(Person::new("ana").unwrap()));
        assert_eq!(theirs.claims, person_claims(&Person::new("ana").unwrap()));
        assert_eq!(ask(b).claims, Value::Null);
        assert_eq!(ask(b).person(), None);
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
