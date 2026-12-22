//! Speaking for another key on a connection.
//!
//! A connection's requests come from the key its handshake proved. A node
//! whose long-term key only signs (see [`Signer`]) connects as a transport key
//! that nothing is paired with, so the first thing it does on a connection is
//! to say whom it speaks for. It opens [`SPEAK_METHOD`] with a statement (see
//! [`crate::statement`]) as the arguments, and waits for the answer:
//!
//! ```text
//! device → Header{op: open, method: "kuri-link.speak", args: {key, from, until, sig}}
//! node   → Reply{ok: {for: seconds}}            the requests are `key`'s, for that long
//!        | Reply{ok: {challenge, now}}          sign again, over this and by this clock
//!            device → {key, from, until, sig}, and the node answers as above
//!        | Reply{err}
//! ```
//!
//! The first statement is over a challenge that both ends draw from the
//! connection's own TLS session (an exporter, RFC 8446, section 7.5), so it
//! costs one round trip. To go on, the device opens the method again with no
//! arguments, on the same connection and beside its other streams, and signs
//! the challenge it is given. Once a statement ends with no other said, the
//! node closes the connection.
//!
//! From the first statement on, everything a node decides about a request it
//! decides about the identity: its authorizer is asked about that key for each
//! one, and again while one is under way, as if the handshake had proved it. A
//! connection never changes whom it speaks for, and never goes back to speaking
//! for its transport key.

use std::collections::HashMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ciborium::Value;
use iroh::endpoint::{Connection, RecvStream, SendStream, VarInt, WeakConnectionHandle};
use serde::{Deserialize, Serialize};

use crate::addr::PeerId;
use crate::node::{lock, now, refuse, since};
use crate::rt::{Instant, SystemTime};
use crate::signer::{SignError, Signer};
use crate::statement::{relay_token, unix, NotTaken, Spoken, Statements, Window, CARRIES};
use crate::wire::{read_frame, write_frame, Fault, FaultCode, Header, Op, Reply, WireError};

/// The method a device opens to say whom its connection speaks for, on every
/// application a node serves. Reserved (see
/// [`RESERVED_PREFIX`](crate::RESERVED_PREFIX)): a [`Service`](crate::Service)
/// never sees a request for it.
///
/// An [`Authorizer`](crate::Authorizer) is not asked about it, as it is not
/// about a handshake: it says only who is calling. Each request after it is
/// asked about, with the key the connection speaks for as its
/// [`AuthRequest::peer`](crate::AuthRequest::peer).
pub const SPEAK_METHOD: &str = "kuri-link.speak";

/// The code a node closes a connection with once the statement it spoke by has
/// ended.
const ENDED: u32 = 8;

/// The label the first challenge is drawn from the TLS session with. Labels
/// that start so are for private use (RFC 5705, section 4).
const EXPORTER: &[u8] = b"EXPERIMENTAL kuri-link speak v1";

/// How long a node waits for the statement it asked for, and how long that may
/// be in bytes: anyone may be about to say one.
const ANSWER: Duration = Duration::from_secs(30);
const MAX_SPOKEN: usize = 1024;

/// The challenge of a connection's first statement: 32 bytes that both ends,
/// and no one else, know once their handshake is done, and no one before.
fn first_challenge(conn: &Connection) -> Result<[u8; 32], WireError> {
    let mut challenge = [0; 32];
    conn.export_keying_material(&mut challenge, EXPORTER, b"")
        .map_err(|e| WireError::Stream(format!("the connection's keys: {e:?}")))?;
    Ok(challenge)
}

/// What a node answers a statement with. Named keys, so a later version can
/// add some.
#[derive(Default, Serialize, Deserialize)]
struct Answer {
    /// It is taken, and holds for so many seconds from now.
    #[serde(rename = "for", default, skip_serializing_if = "Option::is_none")]
    seconds: Option<u64>,
    /// None was said, or one by a clock too far from the node's: sign this,
    /// by this clock.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    challenge: Option<serde_bytes::ByteBuf>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    now: Option<u64>,
}

async fn answer(send: &mut SendStream, answer: &Answer, max: usize) -> Result<(), WireError> {
    let answer = Value::serialized(answer).map_err(|e| WireError::Encode(e.to_string()))?;
    write_frame(send, &Reply::Ok(answer), max).await
}

/// Whom the requests on one connection come from: the key its handshake
/// proved, until that key says that it speaks for another.
pub(crate) struct Speaker {
    statements: Statements,
    transport: PeerId,
    /// When the connection was made, and with it its first challenge.
    made: (Instant, SystemTime),
    speaks: Mutex<Option<Speaks>>,
}

/// The statement a connection speaks by.
struct Speaks {
    identity: PeerId,
    since: (Instant, SystemTime),
    lasts: Duration,
}

impl Speaks {
    /// How much is left of it. On both clocks, as the monotonic one stops
    /// while some machines sleep.
    fn left(&self) -> Duration {
        self.lasts.saturating_sub(since(self.since, now()))
    }
}

impl Speaker {
    /// For a connection just made by `transport` to the node that takes
    /// `statements`.
    pub(crate) fn new(statements: Statements, transport: PeerId) -> Arc<Speaker> {
        Arc::new(Speaker {
            statements,
            transport,
            made: now(),
            speaks: Mutex::new(None),
        })
    }

    /// The key a request that arrives now on `conn`, this connection, comes
    /// from. `None` once the statement it would come by has ended: then the
    /// connection is closed, and the device, whose request did not run, makes
    /// another.
    pub(crate) fn peer(&self, conn: &Connection) -> Option<PeerId> {
        match &*lock(&self.speaks) {
            None => Some(self.transport),
            Some(speaks) if speaks.left().is_zero() => {
                close(conn);
                None
            }
            Some(speaks) => Some(speaks.identity),
        }
    }

    /// Serves [`SPEAK_METHOD`] on `conn`, this connection.
    pub(crate) async fn hear(
        self: &Arc<Self>,
        conn: &Connection,
        args: Value,
        mut send: SendStream,
        mut recv: RecvStream,
        max: usize,
    ) -> Result<(), WireError> {
        let first = match args {
            Value::Null => None,
            args => match args.deserialized::<Spoken>() {
                Ok(spoken) => {
                    let challenge = first_challenge(conn)?;
                    Some(self.take(conn, &spoken, &challenge, self.made))
                }
                Err(_) => Some(Err(NotTaken::Malformed)),
            },
        };
        let taken = match first {
            // By a clock that is wrong, this node's or the device's: only
            // signed by this node's does it say how long from now it holds.
            None | Some(Err(NotTaken::Clock { .. })) => {
                let (challenge, made) = (random(), now());
                let ask = Answer {
                    challenge: Some(serde_bytes::ByteBuf::from(challenge.to_vec())),
                    now: Some(unix(made.1)),
                    ..Answer::default()
                };
                answer(&mut send, &ask, max).await?;
                let spoken = read_frame::<Spoken>(&mut recv, MAX_SPOKEN);
                let spoken = n0_future::time::timeout(ANSWER, spoken)
                    .await
                    .map_err(|_| WireError::Stream("no statement came".into()))??;
                self.take(conn, &spoken, &challenge, made)
            }
            Some(taken) => taken,
        };
        match taken {
            Ok(left) => {
                let taken = Answer {
                    seconds: Some(left.as_secs()),
                    ..Answer::default()
                };
                answer(&mut send, &taken, max).await?;
                send.finish().map_err(|e| WireError::Stream(e.to_string()))
            }
            Err(why) => {
                tracing::debug!(
                    transport = %self.transport.fmt_short(), %why, "a statement was not taken"
                );
                let fault = Fault::new(FaultCode::BadRequest, why.to_string());
                refuse(&mut send, fault, max).await
            }
        }
    }

    /// Speaks by `spoken` from now on, if it is good, and returns for how long.
    fn take(
        self: &Arc<Self>,
        conn: &Connection,
        spoken: &Spoken,
        challenge: &[u8; 32],
        made: (Instant, SystemTime),
    ) -> Result<Duration, NotTaken> {
        let taken = self
            .statements
            .spoken(&self.transport, spoken, challenge, made)?;
        let (identity, lasts) = taken;
        let speaks = Speaks {
            identity,
            since: made,
            lasts,
        };
        let left = speaks.left();
        if left.is_zero() {
            // Kept back until it had ended.
            return Err(NotTaken::Clock { now: unix(now().1) });
        }
        let first = {
            let mut speaking = lock(&self.speaks);
            match &*speaking {
                Some(before) if before.identity != identity => {
                    return Err(NotTaken::SpeaksForAnother);
                }
                // One said after this one was taken before it.
                Some(before) if before.left() >= left => return Ok(before.left()),
                before => {
                    let first = before.is_none();
                    *speaking = Some(speaks);
                    first
                }
            }
        };
        if first {
            tracing::debug!(
                transport = %self.transport.fmt_short(),
                identity = %identity.fmt_short(),
                "a connection speaks for another key"
            );
            n0_future::task::spawn(self.clone().end(conn.weak_handle()));
        }
        Ok(left)
    }

    /// Closes the connection, and with it the streams open on it, once the
    /// statement it speaks by ends with no other said since.
    async fn end(self: Arc<Self>, conn: WeakConnectionHandle) {
        let closed = conn.closed();
        tokio::pin!(closed);
        loop {
            let left = lock(&self.speaks).as_ref().map(Speaks::left);
            let left = left.unwrap_or_default();
            if left.is_zero() {
                if let Some(conn) = conn.upgrade() {
                    close(&conn);
                }
                return;
            }
            tokio::select! {
                _ = n0_future::time::sleep(left) => {}
                _ = &mut closed => return,
            }
        }
    }
}

fn close(conn: &Connection) {
    conn.close(
        VarInt::from_u32(ENDED),
        b"the statement it spoke by has ended",
    );
}

fn random() -> [u8; 32] {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).expect("the operating system's random source failed");
    bytes
}

/// Why a device could not say whom it speaks for.
#[derive(Debug)]
pub(crate) enum Unsaid {
    Signing(SignError),
    Refused(Fault),
    Wire(WireError),
}

impl From<WireError> for Unsaid {
    fn from(e: WireError) -> Unsaid {
        Unsaid::Wire(e)
    }
}

impl From<SignError> for Unsaid {
    fn from(e: SignError) -> Unsaid {
        Unsaid::Signing(e)
    }
}

/// What a device says its statements with, whatever the connection.
pub(crate) struct Voice {
    signer: Arc<dyn Signer>,
    /// How long each statement said on a connection holds.
    lasts: Duration,
    /// How many seconds each node's clock is ahead of this device's, of the
    /// nodes that said what theirs shows.
    ahead: Mutex<HashMap<PeerId, i64>>,
}

impl Voice {
    pub(crate) fn new(signer: Arc<dyn Signer>, lasts: Duration) -> Voice {
        Voice {
            signer,
            lasts,
            ahead: Mutex::default(),
        }
    }

    pub(crate) fn signer(&self) -> &Arc<dyn Signer> {
        &self.signer
    }

    /// The time by the clock of the node `to`, as far as it is known.
    fn clock(&self, to: &PeerId) -> u64 {
        let ahead = lock(&self.ahead).get(to).copied().unwrap_or_default();
        unix(SystemTime::now()).saturating_add_signed(ahead)
    }

    /// Goes by the clock of the node `to` from now on, which shows `now`.
    pub(crate) fn set_clock(&self, to: &PeerId, now: u64) {
        let ahead = i128::from(now) - i128::from(unix(SystemTime::now()));
        lock(&self.ahead).insert(*to, i64::try_from(ahead).unwrap_or_default());
    }

    /// The token that gets `transport` carried by the relay of the node `to`.
    pub(crate) async fn relay_token(
        &self,
        to: &PeerId,
        transport: &PeerId,
    ) -> Result<String, SignError> {
        let window = Window::starting(self.clock(to), CARRIES);
        relay_token(&*self.signer, to, transport, window).await
    }

    async fn sign(
        &self,
        to: &PeerId,
        transport: &PeerId,
        challenge: &[u8; 32],
    ) -> Result<Spoken, SignError> {
        let window = Window::starting(self.clock(to), self.lasts);
        Spoken::sign(&*self.signer, to, transport, window, challenge).await
    }

    /// Says on `conn`, made as `transport`, whom it speaks for: as the first
    /// thing on it, or to go on. Returns how long that holds.
    pub(crate) async fn speak(
        &self,
        conn: &Connection,
        transport: &PeerId,
        first: bool,
        max: usize,
    ) -> Result<Duration, Unsaid> {
        let to = PeerId::from_iroh(conn.remote_id());
        let args = if first {
            let spoken = self.sign(&to, transport, &first_challenge(conn)?).await?;
            Value::serialized(&spoken).map_err(|e| WireError::Encode(e.to_string()))?
        } else {
            Value::Null
        };
        let (mut send, mut recv) = conn
            .open_bi()
            .await
            .map_err(|e| WireError::Stream(e.to_string()))?;
        let header = Header::new(Op::Open, SPEAK_METHOD, args, None);
        write_frame(&mut send, &header, max).await?;
        let mut answer = heard(&mut recv, max).await?;
        if let (Some(challenge), Some(now)) = (&answer.challenge, answer.now) {
            let challenge = <&[u8; 32]>::try_from(challenge.as_slice())
                .map_err(|_| WireError::Decode("a challenge is 32 bytes".into()))?;
            self.set_clock(&to, now);
            let spoken = self.sign(&to, transport, challenge).await?;
            write_frame(&mut send, &spoken, max).await?;
            answer = heard(&mut recv, max).await?;
        }
        let seconds = answer
            .seconds
            .ok_or_else(|| WireError::Decode("the answer to a statement does not read".into()))?;
        Ok(Duration::from_secs(seconds).min(self.lasts))
    }

    /// Goes on speaking on `conn`, made as `transport`, until the connection
    /// ends: when half of what is left of the last statement is over, says
    /// another. Never keeps the connection open itself.
    pub(crate) async fn go_on(
        &self,
        conn: WeakConnectionHandle,
        transport: PeerId,
        left: Duration,
        max: usize,
    ) {
        let closed = conn.closed();
        tokio::pin!(closed);
        let mut until = Instant::now() + left;
        loop {
            // Once nothing is left the node closes the connection, and the
            // next request makes another.
            let half = until.saturating_duration_since(Instant::now()) / 2;
            if half.is_zero() {
                closed.await;
                return;
            }
            tokio::select! {
                _ = n0_future::time::sleep(half) => {}
                _ = &mut closed => return,
            }
            let Some(open) = conn.upgrade() else {
                return;
            };
            let saying = self.speak(&open, &transport, false, max);
            match n0_future::time::timeout(half / 2, saying).await {
                Ok(Ok(left)) => until = Instant::now() + left,
                Ok(Err(why)) => {
                    tracing::debug!(?why, "a connection's next statement was not taken");
                }
                Err(_) => tracing::debug!("a connection's next statement went unanswered"),
            }
        }
    }
}

async fn heard(recv: &mut RecvStream, max: usize) -> Result<Answer, Unsaid> {
    match read_frame::<Reply>(recv, max).await? {
        Reply::Ok(answer) => answer
            .deserialized()
            .map_err(|e| WireError::Decode(e.to_string()).into()),
        Reply::Err(fault) => Err(Unsaid::Refused(fault)),
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, SocketAddr};

    use iroh::endpoint::{presets, ConnectionError};
    use iroh::Endpoint;
    use tokio::io::AsyncWriteExt;

    use super::*;
    use crate::statement::SPEAKS;
    use crate::wire::DEFAULT_MAX_FRAME as MAX;
    use crate::{
        AppError, Gateway, Methods, Node, NodeKey, PairedAs, Pairing, PeerSet, Person, Relays,
        Role, Scope, GATEWAY_APP, PAIR_APP,
    };

    const APP: &str = "echo";
    const PATIENCE: Duration = Duration::from_secs(30);

    fn loopback() -> SocketAddr {
        SocketAddr::from((Ipv4Addr::LOCALHOST, 0))
    }

    /// `whoami`, the caller's key and claims; and `ticks`, a byte ten times a
    /// second for as long as the caller listens.
    fn methods() -> Methods {
        Methods::new()
            .unary("whoami", |caller, _args| async move {
                let key = caller.peer().map(|peer| Value::Text(peer.to_string()));
                Ok(Value::Array(vec![
                    key.unwrap_or(Value::Null),
                    caller.claims,
                ]))
            })
            .duplex("ticks", |_caller, _args, mut io| async move {
                loop {
                    let sent = io.send.write_all(b".").await;
                    sent.map_err(|e| AppError::Failed(e.to_string()))?;
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
            })
    }

    /// A back end that serves the devices in `paired`, and pairs others.
    async fn back_end(paired: &PeerSet) -> Node {
        Node::builder()
            .relays(Relays::None)
            .bind_addr(loopback())
            .pairing(Pairing::new(paired.clone()))
            .serve(APP, methods())
            .bind()
            .await
            .expect("binds")
    }

    fn as_anas_page() -> PairedAs {
        PairedAs::device(Role::Page, Some(Person::new("ana").unwrap()))
    }

    /// A set in which `page` is a page of Ana's, for the two methods above.
    fn anas(page: &NodeKey) -> PeerSet {
        let peers = PeerSet::new();
        let scope = Scope::only([format!("{APP}/whoami"), format!("{APP}/ticks")]).unwrap();
        peers
            .insert_as(page.public(), scope, as_anas_page())
            .unwrap();
        peers
    }

    /// A device's endpoint, with a key made for it.
    async fn endpoint() -> Endpoint {
        Endpoint::builder(presets::Minimal)
            .relay_mode(iroh::RelayMode::Disabled)
            .clear_ip_transports()
            .bind_addr(loopback())
            .unwrap()
            .bind()
            .await
            .expect("binds")
    }

    fn key_of(endpoint: &Endpoint) -> PeerId {
        PeerId::from_iroh(endpoint.id())
    }

    async fn dial(endpoint: &Endpoint, node: &Node, app: &str) -> Connection {
        endpoint
            .connect(node.bound_addr().to_iroh(), &crate::alpn(app))
            .await
            .expect("connects")
    }

    /// Opens a stream for `method` and sends `args`.
    async fn open(
        conn: &Connection,
        op: Op,
        method: &str,
        args: Value,
    ) -> Result<(SendStream, RecvStream), WireError> {
        let opened = conn.open_bi().await;
        let (mut send, recv) = opened.map_err(|e| WireError::Stream(e.to_string()))?;
        write_frame(&mut send, &Header::new(op, method, args, None), MAX).await?;
        Ok((send, recv))
    }

    async fn whoami(conn: &Connection) -> Result<Value, Fault> {
        let (_send, mut recv) = open(conn, Op::Call, "whoami", Value::Null).await.unwrap();
        match read_frame(&mut recv, MAX).await.expect("an answer") {
            Reply::Ok(me) => Ok(me),
            Reply::Err(fault) => Err(fault),
        }
    }

    fn unpaired(answer: Result<Value, Fault>) -> bool {
        matches!(answer, Err(fault) if fault.code == FaultCode::Denied)
    }

    /// What `whoami` says to `page`, which is Ana's.
    fn anas_page(page: &NodeKey) -> Value {
        Value::Array(vec![
            Value::Text(page.public().to_string()),
            as_anas_page().claims(),
        ])
    }

    /// Says `spoken` first on `conn`, and returns how it was answered.
    async fn say(conn: &Connection, spoken: &Spoken) -> Result<Answer, Fault> {
        let args = Value::serialized(spoken).unwrap();
        let (_send, mut recv) = open(conn, Op::Open, SPEAK_METHOD, args).await.unwrap();
        answer_to(heard(&mut recv, MAX).await)
    }

    fn answer_to(heard: Result<Answer, Unsaid>) -> Result<Answer, Fault> {
        match heard {
            Ok(answer) => Ok(answer),
            Err(Unsaid::Refused(fault)) => Err(fault),
            Err(other) => panic!("no answer: {other:?}"),
        }
    }

    /// Names one key and signs with another.
    struct Forger(PeerId, NodeKey);

    impl Signer for Forger {
        fn id(&self) -> PeerId {
            self.0
        }

        fn sign<'a>(
            &'a self,
            message: &'a [u8],
        ) -> crate::BoxFuture<'a, Result<[u8; 64], SignError>> {
            Signer::sign(&self.1, message)
        }
    }

    /// A statement for ten minutes from now.
    async fn signed(
        signer: &dyn Signer,
        to: PeerId,
        transport: PeerId,
        challenge: &[u8; 32],
    ) -> Spoken {
        let window = Window::starting(unix(SystemTime::now()), SPEAKS);
        Spoken::sign(signer, &to, &transport, window, challenge)
            .await
            .unwrap()
    }

    fn voice(page: &NodeKey, lasts: Duration) -> Voice {
        Voice::new(Arc::new(page.clone()), lasts)
    }

    /// Says on `conn`, made on `device`, that it speaks for `page`.
    async fn speak(
        page: &NodeKey,
        lasts: Duration,
        device: &Endpoint,
        conn: &Connection,
    ) -> Result<Duration, Unsaid> {
        let voice = voice(page, lasts);
        voice.speak(conn, &key_of(device), true, MAX).await
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_statement_makes_the_requests_on_its_connection_the_identitys() {
        let page = NodeKey::generate();
        let node = back_end(&anas(&page)).await;
        let device = endpoint().await;
        let conn = dial(&device, &node, APP).await;
        assert!(
            unpaired(whoami(&conn).await),
            "the transport key is no one's"
        );

        let left = speak(&page, SPEAKS, &device, &conn).await.expect("taken");
        assert!(left > SPEAKS - Duration::from_secs(20), "{left:?}");
        assert_eq!(whoami(&conn).await.unwrap(), anas_page(&page));
        let (_send, mut recv) = open(&conn, Op::Call, "other", Value::Null).await.unwrap();
        assert!(
            matches!(
                read_frame(&mut recv, MAX).await.unwrap(),
                Reply::Err(fault) if fault.code == FaultCode::Denied
            ),
            "within the scope it was paired with"
        );

        // Only on that connection.
        let another = dial(&device, &node, APP).await;
        assert!(unpaired(whoami(&another).await));

        device.close().await;
        node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_statement_for_anything_else_admits_nothing() {
        let page = NodeKey::generate();
        let node = back_end(&anas(&page)).await;
        let device = endpoint().await;
        let transport = key_of(&device);

        let elsewhere = NodeKey::generate().public();
        let other_key = NodeKey::generate().public();
        let earlier = dial(&device, &node, APP).await;
        let conn = dial(&device, &node, APP).await;
        let here = first_challenge(&conn).unwrap();
        let there = first_challenge(&earlier).unwrap();
        assert_ne!(here, there, "no two connections have the same");

        let forger = Forger(page.public(), NodeKey::generate());
        for (what, spoken) in [
            (
                "for another back end",
                signed(&page, elsewhere, transport, &here).await,
            ),
            (
                "for another transport key",
                signed(&page, node.id(), other_key, &here).await,
            ),
            (
                "for another connection",
                signed(&page, node.id(), transport, &there).await,
            ),
            (
                "signed by another key",
                signed(&forger, node.id(), transport, &here).await,
            ),
        ] {
            let fault = say(&conn, &spoken).await.err().expect(what);
            assert_eq!(fault.code, FaultCode::BadRequest, "{what}: {fault}");
            assert!(unpaired(whoami(&conn).await), "{what}");
        }
        // The one it was made for takes it.
        let spoken = signed(&page, node.id(), transport, &there).await;
        assert!(say(&earlier, &spoken).await.is_ok());
        assert_eq!(whoami(&earlier).await.unwrap(), anas_page(&page));

        device.close().await;
        node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn an_unpaired_identity_is_refused_at_its_next_request() {
        let page = NodeKey::generate();
        let paired = anas(&page);
        let node = back_end(&paired).await;
        let device = endpoint().await;
        let conn = dial(&device, &node, APP).await;
        let voice = voice(&page, SPEAKS);
        voice
            .speak(&conn, &key_of(&device), true, MAX)
            .await
            .expect("taken");
        assert_eq!(whoami(&conn).await.unwrap(), anas_page(&page));

        paired.remove(&page.public()).unwrap();
        assert!(unpaired(whoami(&conn).await), "on the same connection");
        // What its key goes on signing changes nothing.
        let _ = voice.speak(&conn, &key_of(&device), false, MAX).await;
        assert!(unpaired(whoami(&conn).await));

        device.close().await;
        node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_and_its_streams_end_with_its_statement() {
        let page = NodeKey::generate();
        let node = back_end(&anas(&page)).await;
        let device = endpoint().await;
        let conn = dial(&device, &node, APP).await;
        let began = Instant::now();
        speak(&page, Duration::from_secs(3), &device, &conn)
            .await
            .expect("taken");
        let (_send, mut ticks) = open(&conn, Op::Open, "ticks", Value::Null).await.unwrap();
        assert!(matches!(
            read_frame(&mut ticks, MAX).await,
            Ok(Reply::Ok(_))
        ));
        let ended = tokio::time::timeout(PATIENCE, async {
            let mut byte = [0; 1];
            while ticks.read_exact(&mut byte).await.is_ok() {}
        });
        ended.await.expect("the stream is cut");
        // Whole seconds are signed, so up to one less than three.
        assert!(began.elapsed() >= Duration::from_secs(2), "not before");
        let ConnectionError::ApplicationClosed(closed) = conn.closed().await else {
            panic!("closed for another reason");
        };
        assert_eq!(closed.error_code, VarInt::from_u32(ENDED));

        device.close().await;
        node.shutdown().await;
    }

    /// The end of a statement refuses requests by itself, however late the
    /// connection is closed for it.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_request_is_the_identitys_once_its_statement_has_ended() {
        let page = NodeKey::generate();
        let node = back_end(&anas(&page)).await;
        let device = endpoint().await;
        let conn = dial(&device, &node, APP).await;
        let speaker = Speaker::new(Statements::new(node.id()), key_of(&device));
        let speaks = |lasts| Speaks {
            identity: page.public(),
            since: now(),
            lasts,
        };
        *lock(&speaker.speaks) = Some(speaks(PATIENCE));
        assert_eq!(speaker.peer(&conn), Some(page.public()));
        *lock(&speaker.speaks) = Some(speaks(Duration::ZERO));
        assert_eq!(speaker.peer(&conn), None);
        assert!(conn.close_reason().is_some(), "and closes the connection");

        // By the wall clock too, as the other stops while some machines sleep.
        let mut slept = speaks(PATIENCE);
        slept.since.1 -= PATIENCE;
        assert!(slept.left().is_zero());

        device.close().await;
        node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn to_go_on_a_device_signs_what_the_node_asks_then() {
        let page = NodeKey::generate();
        let node = back_end(&anas(&page)).await;
        let device = endpoint().await;
        let transport = key_of(&device);
        let conn = dial(&device, &node, APP).await;
        let ask = || async {
            let opened = open(&conn, Op::Open, SPEAK_METHOD, Value::Null).await;
            let (send, mut recv) = opened.unwrap();
            let asked = heard(&mut recv, MAX).await.expect("asks");
            let challenge = asked.challenge.expect("a challenge");
            let challenge: [u8; 32] = challenge.as_slice().try_into().unwrap();
            (send, recv, challenge)
        };

        // Not the connection's own again, which was there to sign all along,
        // nor what another was asked for.
        let (_, _, before) = ask().await;
        for challenge in [first_challenge(&conn).unwrap(), before] {
            let (mut send, mut recv, asked) = ask().await;
            assert_ne!(asked, challenge);
            let spoken = signed(&page, node.id(), transport, &challenge).await;
            write_frame(&mut send, &spoken, MAX).await.unwrap();
            let fault = answer_to(heard(&mut recv, MAX).await).err().unwrap();
            assert_eq!(fault.code, FaultCode::BadRequest);
            assert!(unpaired(whoami(&conn).await));
        }

        // Kept back, it gains nothing: neither one that ends meanwhile, nor one
        // that starts too far ahead of when it was asked for.
        for (ahead, lasts) in [(0, 2), (62, 60)] {
            let (mut send, mut recv, asked) = ask().await;
            let from = unix(SystemTime::now()) + ahead;
            let window = Window::starting(from, Duration::from_secs(lasts));
            let spoken = Spoken::sign(&page, &node.id(), &transport, window, &asked).await;
            tokio::time::sleep(Duration::from_secs(4)).await;
            write_frame(&mut send, &spoken.unwrap(), MAX).await.unwrap();
            assert!(answer_to(heard(&mut recv, MAX).await).is_err());
            assert!(unpaired(whoami(&conn).await));
        }

        let (mut send, mut recv, asked) = ask().await;
        let spoken = signed(&page, node.id(), transport, &asked).await;
        write_frame(&mut send, &spoken, MAX).await.unwrap();
        assert!(answer_to(heard(&mut recv, MAX).await).is_ok());
        assert_eq!(whoami(&conn).await.unwrap(), anas_page(&page));

        device.close().await;
        node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_connection_never_speaks_for_a_second_key() {
        let (page, other) = (NodeKey::generate(), NodeKey::generate());
        let paired = anas(&page);
        paired.insert(other.public()).unwrap();
        let node = back_end(&paired).await;
        let device = endpoint().await;
        let conn = dial(&device, &node, APP).await;
        speak(&page, SPEAKS, &device, &conn).await.expect("taken");
        let other = voice(&other, SPEAKS);
        for first in [true, false] {
            assert!(matches!(
                other.speak(&conn, &key_of(&device), first, MAX).await,
                Err(Unsaid::Refused(fault)) if fault.code == FaultCode::BadRequest
            ));
        }
        assert_eq!(whoami(&conn).await.unwrap(), anas_page(&page));

        device.close().await;
        node.shutdown().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_device_whose_clock_is_wrong_signs_by_the_nodes() {
        const DAY: u64 = 24 * 60 * 60;
        let page = NodeKey::generate();
        let node = back_end(&anas(&page)).await;
        let device = endpoint().await;
        let clock = unix(SystemTime::now());
        for wrong in [clock - DAY, clock + DAY, 0] {
            let voice = voice(&page, SPEAKS);
            voice.set_clock(&node.id(), wrong);
            let conn = dial(&device, &node, APP).await;
            let left = voice
                .speak(&conn, &key_of(&device), true, MAX)
                .await
                .expect("taken at the second try");
            assert!(left > SPEAKS - Duration::from_secs(20), "{left:?}");
            assert!(voice.clock(&node.id()).abs_diff(clock) < 60);
            assert_eq!(whoami(&conn).await.unwrap(), anas_page(&page));
        }
        device.close().await;
        node.shutdown().await;
    }

    /// Where a key pairs or registers itself, it does so by its own handshake.
    #[tokio::test(flavor = "multi_thread")]
    async fn no_key_speaks_for_another_at_a_door() {
        let page = NodeKey::generate();
        let back_ends = PeerSet::new();
        back_ends.insert(page.public()).unwrap();
        let gateway = Node::builder()
            .relays(Relays::None)
            .bind_addr(loopback())
            .pairing(Pairing::new(anas(&page)))
            .gateway(Gateway::new(back_ends))
            .bind()
            .await
            .expect("binds");
        let device = endpoint().await;
        for door in [PAIR_APP, GATEWAY_APP] {
            let conn = dial(&device, &gateway, door).await;
            let said = speak(&page, SPEAKS, &device, &conn).await;
            assert!(matches!(said, Err(Unsaid::Refused(_))), "{door}: {said:?}");
        }
        device.close().await;
        gateway.shutdown().await;
    }
}
