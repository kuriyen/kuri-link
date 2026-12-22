//! Statements: a device's long-term key, its *identity*, says that another
//! key, its *transport key*, speaks for it for a while.
//!
//! A web page cannot connect as an identity whose bytes its browser keeps to
//! itself (see [`Signer`]). It connects as a key made for the moment, and says
//! who it is by one of two statements. Each is the identity's Ed25519
//! signature over fixed-length fields after a string that says what it is.
//! Keys are their 32 bytes; times are seconds since 1970 in UTC, 8 bytes,
//! big-endian:
//!
//! ```text
//! speak  "kuri-link/speak/v1\0" ‖ to ‖ identity ‖ transport ‖ from ‖ until ‖ challenge (32 bytes)
//! carry  "kuri-link/carry/v1\0" ‖ to ‖ identity ‖ transport ‖ from ‖ until
//! ```
//!
//! `to` is the key of the node it is shown to, a gateway or a back end that
//! serves directly. What travels is the identity, the times and the signature;
//! whoever checks it puts in its own key, the transport key the handshake
//! proved and the challenge, so a statement made for anything else does not
//! verify.
//!
//! *Speak* is said on a connection, and makes the connection's requests the
//! identity's (see [`crate::speak`]). Its challenge did not exist before the
//! connection did, or before the node made it, so none can be signed ahead:
//! code that ran in a page for a moment carries off no statement for later.
//! *Carry* is shown to a relay, which has nothing of the kind to sign over
//! yet. It gets the transport key carried, and opens nothing by itself.

use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::addr::PeerId;
use crate::rt::{Instant, SystemTime};
use crate::signer::{SignError, Signer};

const SPEAK_DOMAIN: &[u8] = b"kuri-link/speak/v1\0";
const CARRY_DOMAIN: &[u8] = b"kuri-link/carry/v1\0";

/// The longest a statement said on a connection holds, which is how long a
/// thief's connection outlives the page whose key signed for it. Saying
/// another costs one small request and is done at half of this, which leaves
/// time for a page in the background, whose timers a browser may run only
/// once a minute.
pub(crate) const SPEAKS: Duration = Duration::from_secs(10 * 60);

/// The longest a statement shown to a relay holds. A relay asks only when a
/// device connects to it, and a node cannot show another without a new
/// transport key, so this covers the losses of a relay connection in a page
/// left open for a day.
pub(crate) const CARRIES: Duration = Duration::from_secs(24 * 60 * 60);

/// How many seconds ahead of the clock it is checked by a statement may
/// start: device clocks differ.
const AHEAD: u64 = 60;

/// The first byte of a statement shown to a relay.
const TOKEN_VERSION: u8 = 1;

/// Between which times a statement holds, in seconds since 1970 (UTC).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Window {
    pub(crate) from: u64,
    pub(crate) until: u64,
}

impl Window {
    pub(crate) fn starting(from: u64, lasts: Duration) -> Window {
        Window {
            from,
            until: from.saturating_add(lasts.as_secs()),
        }
    }
}

/// What a signature covers after its domain string, but for a challenge.
fn message(
    domain: &[u8],
    to: &PeerId,
    identity: &PeerId,
    transport: &PeerId,
    window: Window,
) -> Vec<u8> {
    let mut message = Vec::with_capacity(domain.len() + 3 * 32 + 2 * 8 + 32);
    message.extend_from_slice(domain);
    message.extend_from_slice(to.as_bytes());
    message.extend_from_slice(identity.as_bytes());
    message.extend_from_slice(transport.as_bytes());
    message.extend_from_slice(&window.from.to_be_bytes());
    message.extend_from_slice(&window.until.to_be_bytes());
    message
}

fn speak_message(
    to: &PeerId,
    identity: &PeerId,
    transport: &PeerId,
    window: Window,
    challenge: &[u8; 32],
) -> Vec<u8> {
    let mut message = message(SPEAK_DOMAIN, to, identity, transport, window);
    message.extend_from_slice(challenge);
    message
}

/// A statement as a front end says it on a connection. Named keys, as
/// everywhere on the wire, so a later version can add some.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct Spoken {
    key: serde_bytes::ByteBuf,
    from: u64,
    until: u64,
    sig: serde_bytes::ByteBuf,
}

impl Spoken {
    /// `signer` says that `transport` speaks for it to `to`.
    pub(crate) async fn sign(
        signer: &dyn Signer,
        to: &PeerId,
        transport: &PeerId,
        window: Window,
        challenge: &[u8; 32],
    ) -> Result<Spoken, SignError> {
        let identity = signer.id();
        let message = speak_message(to, &identity, transport, window, challenge);
        let sig = signer.sign(&message).await?;
        Ok(Spoken {
            key: serde_bytes::ByteBuf::from(identity.as_bytes().to_vec()),
            from: window.from,
            until: window.until,
            sig: serde_bytes::ByteBuf::from(sig.to_vec()),
        })
    }
}

/// The token that gets `transport` carried by the relay of `to` as `signer`'s:
/// the version, the identity, the two times and the signature, in base64url.
pub(crate) async fn relay_token(
    signer: &dyn Signer,
    to: &PeerId,
    transport: &PeerId,
    window: Window,
) -> Result<String, SignError> {
    let identity = signer.id();
    let message = message(CARRY_DOMAIN, to, &identity, transport, window);
    let sig = signer.sign(&message).await?;
    let mut token = vec![TOKEN_VERSION];
    token.extend_from_slice(identity.as_bytes());
    token.extend_from_slice(&window.from.to_be_bytes());
    token.extend_from_slice(&window.until.to_be_bytes());
    token.extend_from_slice(&sig);
    Ok(data_encoding::BASE64URL_NOPAD.encode(&token))
}

/// Takes the statements made for one node, a gateway or a back end that serves
/// directly, and refuses all others.
///
/// The node checks by itself what is said on its connections. This is for the
/// relay beside it. A web page whose key its browser keeps connects as a
/// transport key that nothing is paired with, and shows the relay a statement
/// as its token. A relay that carries only paired keys then asks
/// [`Statements::carried`] about it.
#[derive(Debug, Clone)]
pub struct Statements {
    to: PeerId,
    started: Instant,
}

impl Statements {
    /// Takes the statements made for the node whose key is `to`, for a time
    /// from now on: one that starts earlier is refused, so what was signed
    /// before a restart is not good after it.
    pub fn new(to: PeerId) -> Statements {
        Statements {
            to,
            started: Instant::now(),
        }
    }

    /// Whom `transport`, the key that the relay's own handshake proved, speaks
    /// for by the token it connected with. `paired` says whether the relay
    /// carries that identity: [`PeerSet::relays`](crate::PeerSet::relays)
    /// knows, for a browser on the connection's origin.
    ///
    /// When it is refused, give the relay's client the error's text as the
    /// reason. A device whose clock is wrong reads this node's time from it
    /// and signs again, and one that was unpaired says so.
    pub fn carried(
        &self,
        transport: &PeerId,
        token: &str,
        paired: impl FnOnce(&PeerId) -> bool,
    ) -> Result<PeerId, NotTaken> {
        let token = data_encoding::BASE64URL_NOPAD
            .decode(token.as_bytes())
            .map_err(|_| NotTaken::Malformed)?;
        let token: &[u8; 1 + 32 + 8 + 8 + 64] = token
            .as_slice()
            .try_into()
            .map_err(|_| NotTaken::Malformed)?;
        let (version, rest) = token.split_at(1);
        let (identity, rest) = rest.split_at(32);
        let (from, rest) = rest.split_at(8);
        let (until, sig) = rest.split_at(8);
        if version != [TOKEN_VERSION] {
            return Err(NotTaken::Malformed);
        }
        let identity = key(identity)?;
        let window = Window {
            from: u64::from_be_bytes(from.try_into().expect("8 bytes")),
            until: u64::from_be_bytes(until.try_into().expect("8 bytes")),
        };
        let message = message(CARRY_DOMAIN, &self.to, &identity, transport, window);
        verified(&identity, &message, sig)?;
        self.holds(window, (Instant::now(), SystemTime::now()), CARRIES)?;
        paired(&identity)
            .then_some(identity)
            .ok_or(NotTaken::NotPaired)
    }

    /// Whom `transport` speaks for by `spoken`, said over `challenge`, which
    /// was made at `made`; and for how long from then on.
    ///
    /// The times are checked against `made` and not against when the statement
    /// arrives, so that one kept back until later gains nothing.
    pub(crate) fn spoken(
        &self,
        transport: &PeerId,
        spoken: &Spoken,
        challenge: &[u8; 32],
        made: (Instant, SystemTime),
    ) -> Result<(PeerId, Duration), NotTaken> {
        let identity = key(&spoken.key)?;
        let window = Window {
            from: spoken.from,
            until: spoken.until,
        };
        let message = speak_message(&self.to, &identity, transport, window, challenge);
        verified(&identity, &message, &spoken.sig)?;
        self.holds(window, made, SPEAKS)?;
        let lasts = Duration::from_secs(window.until - unix(made.1));
        Ok((identity, lasts))
    }

    /// The clock rules, by this node's clock as it was at `at`.
    fn holds(
        &self,
        window: Window,
        at: (Instant, SystemTime),
        most: Duration,
    ) -> Result<(), NotTaken> {
        let now = unix(at.1);
        // Counted back by how long the node has run, not read off the clock
        // when it started: that clock may have been set right since, and would
        // then make every statement look older than the node.
        let running = at.0.saturating_duration_since(self.started);
        let started = now.saturating_sub(running.as_secs());
        if window.until <= window.from {
            return Err(NotTaken::Malformed);
        }
        if window.until - window.from > most.as_secs() {
            return Err(NotTaken::TooLong {
                most: most.as_secs(),
            });
        }
        let ahead = window.from > now.saturating_add(AHEAD);
        let ended = window.until <= now;
        let before_the_node = window.from < started;
        if ahead || ended || before_the_node {
            return Err(NotTaken::Clock { now });
        }
        Ok(())
    }
}

/// `wall` as a statement writes it.
pub(crate) fn unix(wall: SystemTime) -> u64 {
    wall.duration_since(SystemTime::UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn key(bytes: &[u8]) -> Result<PeerId, NotTaken> {
    <&[u8; 32]>::try_from(bytes)
        .ok()
        .and_then(|bytes| PeerId::from_bytes(bytes).ok())
        .ok_or(NotTaken::Malformed)
}

fn verified(identity: &PeerId, message: &[u8], sig: &[u8]) -> Result<(), NotTaken> {
    let sig = <&[u8; 64]>::try_from(sig).map_err(|_| NotTaken::Malformed)?;
    identity
        .verify(message, sig)
        .then_some(())
        .ok_or(NotTaken::NotSigned)
}

/// Why a statement is not taken. More cases may come, so a `match` on it needs
/// a wildcard arm.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum NotTaken {
    #[error("the statement does not read")]
    Malformed,
    /// The key it names did not sign it, or signed something else: a statement
    /// for another node, for another transport key or for another connection.
    #[error("the statement is not signed by the key it names for this node and connection")]
    NotSigned,
    #[error("the statement holds for more than {most} seconds")]
    TooLong { most: u64 },
    /// It has ended, starts later, or starts before this node did, by this
    /// node's clock, which says `now` in seconds since 1970. The device signs
    /// again by that time.
    #[error("clock {now}: the statement does not hold at that time")]
    Clock { now: u64 },
    #[error("the connection already speaks for another key")]
    SpeaksForAnother,
    /// The key it speaks for is none that the relay carries: it was never
    /// paired, or has been unpaired since.
    #[error("not paired: the key that this device speaks for")]
    NotPaired,
}

/// What a device makes of the text its relay refused it with. A relay of
/// another release may word the rest of it otherwise.
impl NotTaken {
    /// The time by the clock of the node that refused, if that is why.
    pub(crate) fn clock_in(text: &str) -> Option<u64> {
        let (now, _) = text.strip_prefix("clock ")?.split_once(':')?;
        now.parse().ok()
    }

    /// Whether the device is not paired.
    pub(crate) fn is_unpaired(text: &str) -> bool {
        text.starts_with("not paired:")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::addr::NodeKey;

    fn node(byte: u8) -> NodeKey {
        NodeKey::from_bytes(&[byte; 32])
    }

    fn now() -> (Instant, SystemTime) {
        (Instant::now(), SystemTime::now())
    }

    /// Statements for `to`, a node that started `ago` seconds ago.
    fn started(to: &NodeKey, ago: u64) -> Statements {
        Statements {
            to: to.public(),
            started: Instant::now()
                .checked_sub(Duration::from_secs(ago))
                .expect("this machine has been up for as long"),
        }
    }

    fn lasting(from: u64, seconds: u64) -> Window {
        Window::starting(from, Duration::from_secs(seconds))
    }

    /// The bytes both ends agree on, pinned: a device of one release shows
    /// them to a gateway of another.
    #[tokio::test]
    async fn a_statements_bytes_never_change() {
        let (to, identity, transport) = (node(1), node(2), node(3).public());
        let window = Window {
            from: 0x0102,
            until: 0x0304,
        };
        let mut covered = b"kuri-link/carry/v1\0".to_vec();
        covered.extend_from_slice(to.public().as_bytes());
        covered.extend_from_slice(identity.public().as_bytes());
        covered.extend_from_slice(transport.as_bytes());
        covered.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 2]);
        covered.extend_from_slice(&[0, 0, 0, 0, 0, 0, 3, 4]);
        let mut token = vec![1];
        token.extend_from_slice(identity.public().as_bytes());
        token.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 2]);
        token.extend_from_slice(&[0, 0, 0, 0, 0, 0, 3, 4]);
        token.extend_from_slice(&identity.sign(&covered));
        assert_eq!(
            relay_token(&identity, &to.public(), &transport, window)
                .await
                .unwrap(),
            data_encoding::BASE64URL_NOPAD.encode(&token)
        );

        let mut covered = b"kuri-link/speak/v1\0".to_vec();
        covered.extend_from_slice(to.public().as_bytes());
        covered.extend_from_slice(identity.public().as_bytes());
        covered.extend_from_slice(transport.as_bytes());
        covered.extend_from_slice(&[0, 0, 0, 0, 0, 0, 1, 2]);
        covered.extend_from_slice(&[0, 0, 0, 0, 0, 0, 3, 4]);
        covered.extend_from_slice(&[9; 32]);
        let spoken = Spoken::sign(&identity, &to.public(), &transport, window, &[9; 32])
            .await
            .unwrap();
        assert_eq!(spoken.key.as_slice(), identity.public().as_bytes());
        assert_eq!((spoken.from, spoken.until), (0x0102, 0x0304));
        assert_eq!(spoken.sig.as_slice(), identity.sign(&covered));
    }

    #[tokio::test]
    async fn a_relay_token_is_good_for_its_own_gateway_and_transport_key_only() {
        let (gateway, page, transport) = (node(1), node(2), node(3).public());
        let takes = started(&gateway, 100);
        let window = lasting(unix(now().1), 60);
        let token = relay_token(&page, &gateway.public(), &transport, window)
            .await
            .unwrap();
        let any = |_: &PeerId| true;
        assert_eq!(takes.carried(&transport, &token, any), Ok(page.public()));
        assert_eq!(
            takes.carried(&transport, &token, |identity| *identity != page.public()),
            Err(NotTaken::NotPaired),
            "the identity is asked about, and not the key that connected"
        );

        assert_eq!(
            takes.carried(&node(4).public(), &token, any),
            Err(NotTaken::NotSigned),
            "another transport key showed it"
        );
        assert_eq!(
            started(&node(5), 100).carried(&transport, &token, any),
            Err(NotTaken::NotSigned),
            "it was made for another gateway"
        );

        // Whatever is changed in it, the signature no longer fits.
        let bytes = data_encoding::BASE64URL_NOPAD
            .decode(token.as_bytes())
            .unwrap();
        for at in [40, 48, 60] {
            let mut changed = bytes.clone();
            changed[at] ^= 1;
            let changed = data_encoding::BASE64URL_NOPAD.encode(&changed);
            assert_eq!(
                takes.carried(&transport, &changed, any),
                Err(NotTaken::NotSigned),
                "byte {at}"
            );
        }
        let mut another = bytes.clone();
        another[1..33].copy_from_slice(node(6).public().as_bytes());
        let another = data_encoding::BASE64URL_NOPAD.encode(&another);
        assert_eq!(
            takes.carried(&transport, &another, any),
            Err(NotTaken::NotSigned),
            "it names an identity that did not sign it"
        );

        let mut newer = bytes.clone();
        newer[0] = 2;
        let newer = data_encoding::BASE64URL_NOPAD.encode(&newer);
        for not_one in ["", "secret", &token[1..], &newer] {
            assert_eq!(
                takes.carried(&transport, not_one, any),
                Err(NotTaken::Malformed),
                "{not_one:?}"
            );
        }
    }

    /// A signature made for a relay admits nothing on a connection, nor one
    /// made for pairing anywhere else: each says what it is for.
    #[tokio::test]
    async fn what_is_signed_for_one_purpose_is_refused_for_another() {
        let (gateway, page, transport) = (node(1), node(2), node(3).public());
        let takes = started(&gateway, 100);
        let made = now();
        let window = lasting(unix(made.1), 60);
        let as_spoken = |sig: [u8; 64]| Spoken {
            key: serde_bytes::ByteBuf::from(page.public().as_bytes().to_vec()),
            from: window.from,
            until: window.until,
            sig: serde_bytes::ByteBuf::from(sig.to_vec()),
        };
        let fields = |domain: &[u8]| {
            let mut covered = message(
                domain,
                &gateway.public(),
                &page.public(),
                &transport,
                window,
            );
            covered.extend_from_slice(&[7; 32]);
            covered
        };
        let good = as_spoken(page.sign(&fields(SPEAK_DOMAIN)));
        assert!(takes.spoken(&transport, &good, &[7; 32], made).is_ok());
        for domain in [CARRY_DOMAIN, b"kuri-link/speak/v2\0", b""] {
            let other = as_spoken(page.sign(&fields(domain)));
            assert_eq!(
                takes.spoken(&transport, &other, &[7; 32], made),
                Err(NotTaken::NotSigned)
            );
        }

        let fields = message(
            SPEAK_DOMAIN,
            &gateway.public(),
            &page.public(),
            &transport,
            window,
        );
        let mut token = vec![TOKEN_VERSION];
        token.extend_from_slice(page.public().as_bytes());
        token.extend_from_slice(&window.from.to_be_bytes());
        token.extend_from_slice(&window.until.to_be_bytes());
        token.extend_from_slice(&page.sign(&fields));
        let token = data_encoding::BASE64URL_NOPAD.encode(&token);
        assert_eq!(
            takes.carried(&transport, &token, |_| true),
            Err(NotTaken::NotSigned)
        );
    }

    #[tokio::test]
    async fn a_statement_is_said_over_its_own_challenge() {
        let (gateway, page, transport) = (node(1), node(2), node(3).public());
        let takes = started(&gateway, 100);
        let made = now();
        let window = lasting(unix(made.1), 60);
        let spoken = Spoken::sign(&page, &gateway.public(), &transport, window, &[7; 32])
            .await
            .unwrap();
        let (identity, lasts) = takes
            .spoken(&transport, &spoken, &[7; 32], made)
            .expect("taken");
        assert_eq!(identity, page.public());
        assert_eq!(lasts, Duration::from_secs(60));
        assert_eq!(
            takes.spoken(&transport, &spoken, &[8; 32], made),
            Err(NotTaken::NotSigned),
            "another connection's"
        );
        assert_eq!(
            takes.spoken(&node(4).public(), &spoken, &[7; 32], made),
            Err(NotTaken::NotSigned),
            "another transport key's"
        );
        assert_eq!(
            started(&node(5), 100).spoken(&transport, &spoken, &[7; 32], made),
            Err(NotTaken::NotSigned),
            "another node's"
        );
    }

    #[test]
    fn a_statement_holds_from_its_start_to_its_end_and_no_longer_than_it_may() {
        let takes = started(&node(1), 1000);
        let at = now();
        let clock = unix(at.1);
        let most = Duration::from_secs(600);
        let holds = |from: u64, until: u64| takes.holds(Window { from, until }, at, most);
        let wrong_clock = Err(NotTaken::Clock { now: clock });

        assert_eq!(holds(clock, clock + 600), Ok(()));
        assert_eq!(holds(clock - 599, clock + 1), Ok(()), "its last second");
        assert_eq!(holds(clock - 600, clock), wrong_clock, "ended");
        assert_eq!(holds(clock - 700, clock - 100), wrong_clock, "long ended");
        assert_eq!(holds(clock + 60, clock + 120), Ok(()), "a clock ahead");
        assert_eq!(holds(clock + 61, clock + 120), wrong_clock, "not yet");
        assert_eq!(
            holds(clock, clock + 601),
            Err(NotTaken::TooLong { most: 600 })
        );
        assert_eq!(
            holds(clock - 300, clock + 301),
            Err(NotTaken::TooLong { most: 600 }),
            "however little of it is left"
        );
        assert_eq!(holds(clock, clock), Err(NotTaken::Malformed));
        assert_eq!(holds(clock + 5, clock + 4), Err(NotTaken::Malformed));
    }

    #[test]
    fn a_statement_from_before_the_node_started_is_refused() {
        let at = now();
        let clock = unix(at.1);
        let most = Duration::from_secs(600);
        let takes = started(&node(1), 50);
        assert_eq!(takes.holds(lasting(clock - 49, 600), at, most), Ok(()));
        assert_eq!(
            takes.holds(lasting(clock - 52, 600), at, most),
            Err(NotTaken::Clock { now: clock })
        );
    }

    /// A relay's refusal is one line of text to the device.
    #[test]
    fn a_device_reads_from_a_refusal_what_it_can_do_about_it() {
        let refusal = NotTaken::Clock { now: 1_766_361_600 }.to_string();
        assert_eq!(NotTaken::clock_in(&refusal), Some(1_766_361_600));
        let unpaired = NotTaken::NotPaired.to_string();
        assert!(NotTaken::is_unpaired(&unpaired));
        for text in [
            "not authorized",
            "clock",
            "clock : it does not hold",
            "clock soon: it does not hold",
            &NotTaken::NotSigned.to_string(),
            &unpaired,
        ] {
            assert_eq!(NotTaken::clock_in(text), None, "{text:?}");
        }
        for text in ["not authorized", &refusal, &NotTaken::Malformed.to_string()] {
            assert!(!NotTaken::is_unpaired(text), "{text:?}");
        }
    }
}
