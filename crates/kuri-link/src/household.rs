//! A gateway's copy of its home's household: who lives there, who among
//! them is under age and who is an owner, said in the claims of every
//! request a person's device makes.
//!
//! The household itself is kept elsewhere, by whatever sets the home up
//! ("setup"), which brings the copy up to date by number
//! ([`Household::set`]). Until setup first does, the copy is made by hand,
//! one pairing at a time ([`Household::add_by_hand`]): whoever types a
//! pairing says whose the device is and whether they are an adult or an
//! owner. Once setup has given a household, it alone says, and hand
//! additions are refused.
//!
//! **What is not said is refused.** Every request from a device says all
//! three, `household`, `minor` and `owner`, and what the copy does not hold
//! reads as the narrowest: not in the household, under age, not an owner.
//!
//! **Held after a start.** A copy that setup gave is kept on disk with its
//! number. When the gateway starts again, it serves no device at all until
//! setup has given the copy again ([`Household::held`]): a change setup was
//! told is done is never undone by a restart, and a device setup removed
//! never outruns its removal. Services name no person and are served at
//! once, so setup itself is never shut out. A copy made by hand is not held.
//!
//! **A name once used is never given again.** Setup's copy lists the names
//! of persons removed, and [`Household::refuses`] says so for each, so a
//! new device can never inherit what an old person left. Nor is a removed
//! person's own device served, though setup has yet to unpair it.

use std::collections::{BTreeMap, BTreeSet};
use std::fmt;
use std::io;
use std::path::PathBuf;
use std::str::FromStr;
use std::sync::{Arc, RwLock, RwLockReadGuard, RwLockWriteGuard};

use ciborium::Value;
use tokio::sync::watch;

use crate::peers::{write_atomically, Person};

/// What setup says of a name removed from the household.
const REMOVED: &str = "removed";

/// Why nothing more is given to `person`'s devices once they are removed.
fn gone(person: &Person) -> String {
    format!("{person} was removed from the household, and a name is never given again")
}

/// A person in the household.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
///
/// One of [`Member::MINOR`], [`Member::ADULT`] and [`Member::OWNER`]: an
/// owner is always an adult, so there is no fourth.
pub struct Member {
    minor: bool,
    owner: bool,
}

impl Member {
    /// Under age. A person is a minor until said otherwise.
    pub fn minor(self) -> bool {
        self.minor
    }

    /// An owner, who is always an adult.
    pub fn owner(self) -> bool {
        self.owner
    }

    /// A minor, not an owner: what a person is when nothing else is said.
    pub const MINOR: Member = Member {
        minor: true,
        owner: false,
    };
    /// An adult who is not an owner.
    pub const ADULT: Member = Member {
        minor: false,
        owner: false,
    };
    /// An owner, an adult.
    pub const OWNER: Member = Member {
        minor: false,
        owner: true,
    };

    fn word(self) -> &'static str {
        match self {
            Member::OWNER => "owner",
            Member::ADULT => "adult",
            _ => "minor",
        }
    }
}

impl FromStr for Member {
    type Err = HouseholdError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "minor" => Ok(Member::MINOR),
            "adult" => Ok(Member::ADULT),
            "owner" => Ok(Member::OWNER),
            _ => Err(HouseholdError(format!(
                "{s:?} is not minor, adult or owner"
            ))),
        }
    }
}

/// Where the copy came from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    /// Made by hand, one pairing at a time: setup has never given one.
    Hand,
    /// Given by setup, as its household stood at this number.
    Setup(u64),
}

/// A household line or word that does not read, or a change the copy
/// refuses.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct HouseholdError(String);

impl From<HouseholdError> for io::Error {
    fn from(e: HouseholdError) -> io::Error {
        io::Error::new(io::ErrorKind::InvalidInput, e.0)
    }
}

/// What setup gives: its household at a number.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Given {
    pub number: u64,
    pub members: BTreeMap<Person, Member>,
    /// The names of persons once in the household and removed since.
    pub removed: BTreeSet<Person>,
}

impl Given {
    /// Reads setup's words: `NAME=minor`, `NAME=adult` or `NAME=owner` for
    /// each person, and `NAME=removed` for each name removed. The number is
    /// given apart.
    pub fn from_words<'a>(
        number: u64,
        words: impl IntoIterator<Item = &'a str>,
    ) -> Result<Given, HouseholdError> {
        let mut given = Given {
            number,
            ..Given::default()
        };
        for word in words {
            let Some((person, what)) = word.split_once('=') else {
                return Err(HouseholdError(format!(
                    "{word:?} is not NAME=minor|adult|owner|removed"
                )));
            };
            let person = Person::new(person).map_err(|e| HouseholdError(e.to_string()))?;
            let twice = if what == REMOVED {
                !given.removed.insert(person.clone())
            } else {
                given
                    .members
                    .insert(person.clone(), what.parse()?)
                    .is_some()
            };
            if twice {
                return Err(HouseholdError(format!("{person} is said twice")));
            }
        }
        given.check()?;
        Ok(given)
    }

    /// Refuses a name both in the household and removed.
    fn check(&self) -> Result<(), HouseholdError> {
        match self.members.keys().find(|p| self.removed.contains(*p)) {
            Some(both) => Err(HouseholdError(format!(
                "{both} is both in the household and removed"
            ))),
            None => Ok(()),
        }
    }

    /// The words [`Given::from_words`] reads.
    pub fn words(&self) -> Vec<String> {
        self.members
            .iter()
            .map(|(person, member)| format!("{person}={}", member.word()))
            .chain(
                self.removed
                    .iter()
                    .map(|person| format!("{person}={REMOVED}")),
            )
            .collect()
    }
}

/// A gateway's copy of the household. Cheap to clone: clones share one copy.
///
/// Kept in a file if opened on one, written through before each change
/// returns, as a peers file is: the file replaced at once, mode 0600.
#[derive(Clone, Default)]
pub struct Household {
    inner: Arc<RwLock<State>>,
    /// Tells of each change.
    changes: Arc<watch::Sender<()>>,
}

#[derive(Default)]
struct State {
    file: Option<PathBuf>,
    source: Option<u64>,
    members: BTreeMap<Person, Member>,
    removed: BTreeSet<Person>,
    /// Setup has not given the copy since the gateway started.
    held: bool,
}

impl Household {
    /// An empty copy made by hand, kept only in memory.
    pub fn new() -> Household {
        Household::default()
    }

    /// The copy kept in the file at `path`, read now if the file exists.
    /// A copy setup gave is held until setup gives it again.
    pub fn open(path: impl Into<PathBuf>) -> io::Result<Household> {
        let path = path.into();
        let mut state = match std::fs::read_to_string(&path) {
            Ok(text) => {
                parse(&text).map_err(|e| io::Error::new(io::ErrorKind::InvalidData, e.0))?
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => State::default(),
            Err(e) => return Err(e),
        };
        state.held = state.source.is_some();
        state.file = Some(path);
        Ok(Household {
            inner: Arc::new(RwLock::new(state)),
            ..Household::default()
        })
    }

    /// Where the copy came from.
    pub fn source(&self) -> Source {
        self.read().source.map_or(Source::Hand, Source::Setup)
    }

    /// Whether the gateway serves no device until setup gives the copy
    /// again, as after a start with a copy setup gave.
    pub fn held(&self) -> bool {
        self.read().held
    }

    /// The person `person`, if the household holds them.
    pub fn member(&self, person: &Person) -> Option<Member> {
        self.read().members.get(person).copied()
    }

    /// The persons in the household.
    pub fn members(&self) -> BTreeMap<Person, Member> {
        self.read().members.clone()
    }

    /// Whether `person` was in the household and has been removed. A
    /// [`PeerSet`](crate::PeerSet) refuses their devices at once, before
    /// setup has unpaired them.
    pub fn removed(&self, person: &Person) -> bool {
        self.read().removed.contains(person)
    }

    /// Why a device may not be paired for `person` now, if it may not: a
    /// name once used and removed is never given again, and while devices
    /// are held the copy may not yet know of a removal.
    pub fn refuses(&self, person: &Person) -> Option<String> {
        let state = self.read();
        if state.removed.contains(person) {
            Some(gone(person))
        } else if state.held {
            Some(format!(
                "no device is paired for {person} until setup has brought the household up to date"
            ))
        } else {
            None
        }
    }

    /// Why a device already paired for `person` may not be given another
    /// scope now, if it may not: they were removed. While devices are held
    /// it may be. That pairs none and serves none, and it lets setup narrow
    /// a device before the household it gives has the device served again.
    pub(crate) fn refuses_rescope(&self, person: &Person) -> Option<String> {
        self.removed(person).then(|| gone(person))
    }

    /// Brings the copy to `given`, from setup, and serves devices again if
    /// they were held. Returns `false` if the copy already said it.
    ///
    /// Refused with [`io::ErrorKind::InvalidInput`], changing nothing: a
    /// number older than the copy's, which a late message from setup could
    /// carry; the copy's own number saying something else; a name both in
    /// the household and removed; a name the copy had removed, back in the
    /// household or no longer said to be removed.
    pub fn set(&self, given: Given) -> io::Result<bool> {
        given.check()?;
        let mut state = self.write();
        if let Some(number) = state.source {
            if given.number < number {
                return Err(invalid(format!(
                    "the household is at {number}, past {}",
                    given.number
                )));
            }
            if given.number == number
                && (given.members != state.members || given.removed != state.removed)
            {
                return Err(invalid(format!("the household at {number} says otherwise")));
            }
            if let Some(back) = given.members.keys().find(|p| state.removed.contains(*p)) {
                return Err(invalid(format!(
                    "{back} was removed, and a name is never given again"
                )));
            }
            if let Some(kept) = state.removed.iter().find(|p| !given.removed.contains(*p)) {
                return Err(invalid(format!(
                    "{kept} was removed, and the household must go on saying so"
                )));
            }
        }
        let same = state.source == Some(given.number);
        if same {
            state.held = false;
            self.changes.send_replace(());
            return Ok(false);
        }
        let old = (
            state.source,
            std::mem::replace(&mut state.members, given.members),
            std::mem::replace(&mut state.removed, given.removed),
        );
        state.source = Some(given.number);
        if let Err(e) = state.persist() {
            // Not written, so not taken: the copy stays as the file has it,
            // and still held if it was.
            (state.source, state.members, state.removed) = old;
            return Err(e);
        }
        state.held = false;
        self.changes.send_replace(());
        Ok(true)
    }

    /// Adds `person` by hand, as `member`, or says them anew. Refused with
    /// [`io::ErrorKind::InvalidInput`] once setup has given a household,
    /// which alone says from then on.
    pub fn add_by_hand(&self, person: Person, member: Member) -> io::Result<()> {
        let mut state = self.write();
        if let Some(number) = state.source {
            return Err(invalid(format!(
                "setup gave the household (at {number}); only setup changes it"
            )));
        }
        let old = state.members.insert(person.clone(), member);
        if let Err(e) = state.persist() {
            match old {
                Some(old) => state.members.insert(person, old),
                None => state.members.remove(&person),
            };
            return Err(e);
        }
        self.changes.send_replace(());
        Ok(())
    }

    /// Sees each change to the copy.
    pub(crate) fn watch(&self) -> watch::Receiver<()> {
        self.changes.subscribe()
    }

    /// The household's claims for a device that is `person`'s, or no one's:
    /// `household`, `minor` and `owner`, all three, the narrowest for what
    /// the copy does not hold. `None` while devices are held.
    pub fn claims(&self, person: Option<&Person>) -> Option<Vec<(Value, Value)>> {
        let state = self.read();
        if state.held {
            return None;
        }
        let member = person.and_then(|p| state.members.get(p));
        let text = |s: &str| Value::Text(s.into());
        let (household, Member { minor, owner }) = match member {
            Some(member) => (true, *member),
            None => (false, Member::MINOR),
        };
        Some(vec![
            (text("household"), Value::Bool(household)),
            (text("minor"), Value::Bool(minor)),
            (text("owner"), Value::Bool(owner)),
        ])
    }

    fn read(&self) -> RwLockReadGuard<'_, State> {
        self.inner.read().unwrap_or_else(|p| p.into_inner())
    }

    fn write(&self) -> RwLockWriteGuard<'_, State> {
        self.inner.write().unwrap_or_else(|p| p.into_inner())
    }
}

impl fmt::Debug for Household {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let state = self.read();
        f.debug_struct("Household")
            .field("source", &state.source)
            .field("members", &state.members.len())
            .field("held", &state.held)
            .finish()
    }
}

fn invalid(why: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, why)
}

impl State {
    fn persist(&mut self) -> io::Result<()> {
        let Some(path) = &self.file else {
            return Ok(());
        };
        let mut text = String::from("# kuri-link household copy\n");
        match self.source {
            Some(number) => text.push_str(&format!("setup {number}\n")),
            None => text.push_str("hand\n"),
        }
        for (person, member) in &self.members {
            text.push_str(&format!("{person}={}\n", member.word()));
        }
        for person in &self.removed {
            text.push_str(&format!("{person}={REMOVED}\n"));
        }
        write_atomically(path, text.as_bytes())
    }
}

/// A household file: `hand` or `setup NUMBER` first, then a line for each
/// word of [`Given::from_words`].
fn parse(text: &str) -> Result<State, HouseholdError> {
    let mut lines = text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'));
    let source = match lines
        .next()
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
    {
        Some(words) if words == ["hand"] => None,
        Some(words) if words.len() == 2 && words[0] == "setup" => Some(
            words[1]
                .parse::<u64>()
                .map_err(|_| HouseholdError(format!("{:?} is not a number", words[1])))?,
        ),
        _ => {
            return Err(HouseholdError(
                "a household file starts with `hand` or `setup NUMBER`".into(),
            ))
        }
    };
    let given = Given::from_words(source.unwrap_or(0), lines)?;
    if source.is_none() && !given.removed.is_empty() {
        return Err(HouseholdError(
            "a household made by hand removes no one".into(),
        ));
    }
    Ok(State {
        file: None,
        source,
        members: given.members,
        removed: given.removed,
        held: false,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn p(name: &str) -> Person {
        Person::new(name).unwrap()
    }

    fn given(number: u64, words: &[&str]) -> Given {
        Given::from_words(number, words.iter().copied()).unwrap()
    }

    fn claims(h: &Household, person: Option<&str>) -> Option<(bool, bool, bool)> {
        let person = person.map(p);
        h.claims(person.as_ref()).map(|claims| {
            let get = |key: &str| {
                claims
                    .iter()
                    .find_map(|(k, v)| match (k, v) {
                        (Value::Text(k), Value::Bool(b)) if k == key => Some(*b),
                        _ => None,
                    })
                    .unwrap()
            };
            (get("household"), get("minor"), get("owner"))
        })
    }

    #[test]
    fn what_the_copy_does_not_hold_is_the_narrowest() {
        let h = Household::new();
        assert_eq!(h.source(), Source::Hand);
        assert_eq!(claims(&h, Some("ana")), Some((false, true, false)));
        assert_eq!(claims(&h, None), Some((false, true, false)));
        h.add_by_hand(p("ana"), Member::OWNER).unwrap();
        h.add_by_hand(p("cy"), Member::ADULT).unwrap();
        assert_eq!(claims(&h, Some("ana")), Some((true, false, true)));
        assert_eq!(claims(&h, Some("cy")), Some((true, false, false)));
        assert_eq!(claims(&h, Some("bo")), Some((false, true, false)));
    }

    #[test]
    fn once_setup_gives_a_household_it_alone_says() {
        let h = Household::new();
        h.add_by_hand(p("ana"), Member::ADULT).unwrap();
        assert!(h.set(given(3, &["ana=owner", "bo=minor"])).unwrap());
        assert_eq!(h.source(), Source::Setup(3));
        let e = h.add_by_hand(p("cy"), Member::ADULT).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(claims(&h, Some("cy")), Some((false, true, false)));
        assert_eq!(claims(&h, Some("bo")), Some((true, true, false)));
    }

    #[test]
    fn setup_moves_the_copy_forward_only() {
        let h = Household::new();
        h.set(given(5, &["ana=owner"])).unwrap();
        assert!(!h.set(given(5, &["ana=owner"])).unwrap(), "the same again");
        for stale in [
            given(4, &["ana=owner"]),
            given(5, &["ana=owner", "bo=minor"]),
        ] {
            let e = h.set(stale).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        }
        h.set(given(6, &["ana=owner", "bo=removed"])).unwrap();
        assert!(h.refuses(&p("bo")).is_some());
        assert!(h.refuses(&p("ana")).is_none());
        let back = h.set(given(7, &["ana=owner", "bo=minor"])).unwrap_err();
        assert_eq!(back.kind(), io::ErrorKind::InvalidInput);
        // Nor can a later copy forget that bo was removed.
        let forgot = h.set(given(7, &["ana=owner"])).unwrap_err();
        assert_eq!(forgot.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(h.source(), Source::Setup(6));
        assert!(h.refuses(&p("bo")).is_some());
        h.set(given(7, &["ana=owner", "bo=removed", "cy=removed"]))
            .unwrap();
    }

    #[test]
    fn an_owner_is_an_adult() {
        for (member, word) in [
            (Member::MINOR, "minor"),
            (Member::ADULT, "adult"),
            (Member::OWNER, "owner"),
        ] {
            assert_eq!(word.parse::<Member>().unwrap(), member);
            assert_eq!(member.word(), word);
            assert!(!(member.minor() && member.owner()));
        }
    }

    #[test]
    fn a_given_made_by_hand_is_checked_as_words_are() {
        let h = Household::new();
        let mut g = Given {
            number: 1,
            ..Given::default()
        };
        g.members.insert(p("ana"), Member::OWNER);
        g.removed.insert(p("ana"));
        let e = h.set(g).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::InvalidInput);
        assert_eq!(h.source(), Source::Hand);
    }

    #[test]
    fn words_say_each_person_once() {
        assert!(Given::from_words(1, ["ana=owner", "ana=minor"]).is_err());
        assert!(Given::from_words(1, ["bo=removed", "bo=removed"]).is_err());
        assert!(Given::from_words(1, ["bo=minor", "bo=removed"]).is_err());
        assert!(Given::from_words(1, ["Ana=owner"]).is_err());
        assert!(Given::from_words(1, ["ana=boss"]).is_err());
        assert!(Given::from_words(1, ["ana"]).is_err());
        let g = given(2, &["bo=minor", "ana=owner", "dan=removed", "cy=adult"]);
        assert_eq!(
            g.words(),
            ["ana=owner", "bo=minor", "cy=adult", "dan=removed"]
        );
    }

    #[test]
    fn setups_copy_is_kept_and_held_after_a_start() {
        let dir = std::env::temp_dir().join(format!("kuri-link-household-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("household");
        {
            let h = Household::open(&path).unwrap();
            assert!(!h.held(), "a copy made by hand is not held");
            h.add_by_hand(p("ana"), Member::OWNER).unwrap();
        }
        let h = Household::open(&path).unwrap();
        assert!(!h.held());
        assert_eq!(h.member(&p("ana")), Some(Member::OWNER));
        h.set(given(9, &["ana=owner", "bo=minor", "dan=removed"]))
            .unwrap();
        drop(h);

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }

        let h = Household::open(&path).unwrap();
        assert_eq!(h.source(), Source::Setup(9));
        assert!(h.held());
        assert_eq!(claims(&h, Some("ana")), None, "held: no device is served");
        assert_eq!(claims(&h, None), None, "nor a device for no one");
        assert!(
            h.refuses(&p("bo")).is_some(),
            "held: no device is paired for anyone, as setup may have removed them"
        );
        // A copy refused leaves the devices held.
        assert!(h.set(given(8, &["ana=owner"])).is_err());
        assert!(h.held());
        // Setup gives it again: served from then on.
        assert!(!h
            .set(given(9, &["ana=owner", "bo=minor", "dan=removed"]))
            .unwrap());
        assert!(!h.held());
        assert_eq!(claims(&h, Some("bo")), Some((true, true, false)));
        assert!(h.refuses(&p("bo")).is_none());
        assert!(h.refuses(&p("dan")).is_some());
        drop(h);

        // Or gives a later one.
        let h = Household::open(&path).unwrap();
        assert!(h.held());
        assert!(h.set(given(10, &["ana=owner", "dan=removed"])).unwrap());
        assert!(!h.held());
        assert_eq!(claims(&h, Some("bo")), Some((false, true, false)));
        drop(h);

        // A copy that cannot be written is not taken, and devices stay held.
        let h = Household::open(&path).unwrap();
        std::fs::remove_file(&path).unwrap();
        std::fs::remove_dir(&dir).unwrap();
        assert!(h.set(given(11, &["ana=adult", "dan=removed"])).is_err());
        assert!(h.held());
        assert_eq!(h.source(), Source::Setup(10));
        assert_eq!(h.member(&p("ana")), Some(Member::OWNER));
        std::fs::create_dir_all(&dir).unwrap();

        for bad in [
            "",
            "setup\n",
            "setup x\n",
            "hand\ndan=removed\n",
            "hand\nana=boss\n",
            "who\n",
        ] {
            std::fs::write(&path, bad).unwrap();
            let e = Household::open(&path).unwrap_err();
            assert_eq!(e.kind(), io::ErrorKind::InvalidData, "{bad:?}");
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
