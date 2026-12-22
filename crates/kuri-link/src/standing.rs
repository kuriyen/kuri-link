//! Whether a request's caller may still have what it was let in for: asked
//! again at each change, for as long as the request is under way.

use std::sync::Arc;
use std::time::Duration;

use iroh::endpoint::{RecvStream, SendStream, VarInt};
use n0_future::time::{sleep, sleep_until, Instant};
use n0_future::{FuturesUnordered, StreamExt};
use tokio::sync::watch;

use crate::addr::PeerId;
use crate::hooks::{AuthRequest, Authorizer, Caller, Denied};
use crate::node::refuse;
use crate::pairing::Pairing;
use crate::peers::PeerSet;
use crate::places::{Place, Places};
use crate::stream::{STREAM_CLAIMS_CHANGED, STREAM_DENIED};
use crate::wire::{Fault, FaultCode, Header, Op, WireError};
use crate::BoxFuture;

/// The least time between two questions about one request. The first change is
/// asked about at once, and a run of changes costs each request no more than
/// ten questions a second.
const ASK_GAP: Duration = Duration::from_millis(100);

/// How long a call may still be answered once its caller may no longer make
/// it. A person who unpairs their own device, or takes a service from
/// themselves, does so with a call, which should not fail for having worked.
const CALL_GRACE: Duration = Duration::from_secs(5);

/// A request whose caller was let in, on its way to what answers it.
pub(crate) struct Request {
    pub(crate) caller: Caller,
    pub(crate) header: Header,
    pub(crate) send: SendStream,
    pub(crate) recv: RecvStream,
    /// The largest frame to send.
    pub(crate) max: usize,
    pub(crate) standing: Standing,
    /// An `open` stream's among those its connection runs at once.
    pub(crate) place: Option<Place>,
}

impl Request {
    /// Waits until the request may run: an `open` stream takes one of
    /// `places`, and a call needs none. Returns `false` if it is over before
    /// that, because its caller left, or may no longer have it.
    pub(crate) async fn placed(&mut self, places: &Places) -> Result<bool, WireError> {
        if self.header.op == Op::Call {
            return Ok(true);
        }
        let lost = tokio::select! {
            biased;
            lost = self.standing.lost() => lost,
            place = places.take() => {
                self.place = Some(place);
                return Ok(true);
            }
            _ = self.send.stopped() => return Ok(false),
        };
        lost.end(&mut self.send, &mut self.recv, false, self.max)
            .await?;
        Ok(false)
    }
}

/// Asks again about a request that was let in, whenever the answer may have
/// changed.
pub(crate) struct Standing {
    /// `None` when whoever passed the request on asks: a gateway, for a back
    /// end with no authorizer of its own.
    asks: Option<Asks>,
}

struct Asks {
    authorizer: Arc<dyn Authorizer>,
    changes: Vec<watch::Receiver<()>>,
    /// A change was seen, and not asked about yet.
    due: bool,
    /// Until when a call that is refused by now may still be answered.
    grace: Option<Instant>,
    peer: PeerId,
    app: String,
    method: String,
    credential: Option<Vec<u8>>,
    op: Op,
    /// Whom the authorizer let in.
    caller: Caller,
}

/// Why a request ends before it is done.
#[derive(Debug)]
pub(crate) enum Lost {
    /// Its caller may no longer have it.
    Denied(Denied),
    /// Its caller may have it, and claims something else by now.
    ClaimsChanged,
}

impl Standing {
    /// Asks `authorizer` about `request`, and says whom it lets in.
    pub(crate) async fn ask(
        authorizer: &Arc<dyn Authorizer>,
        request: AuthRequest<'_>,
        op: Op,
    ) -> Result<(Caller, Standing), Denied> {
        // Seen up to here, so that a change meanwhile is asked about again.
        let mut changes = authorizer.changes();
        changes
            .iter_mut()
            .for_each(|change| change.mark_unchanged());
        let caller = authorizer.authorize(request).await?;
        let asks = Asks {
            authorizer: authorizer.clone(),
            changes,
            due: false,
            grace: None,
            peer: request.peer,
            app: request.app.to_owned(),
            method: request.method.to_owned(),
            credential: request.credential.map(<[u8]>::to_vec),
            op,
            caller: caller.clone(),
        };
        Ok((caller, Standing { asks: Some(asks) }))
    }

    /// A request that whoever passed it on answers for.
    pub(crate) fn vouched() -> Standing {
        Standing { asks: None }
    }

    /// Finishes when the request has to end, and not before.
    ///
    /// An `open` stream ends at the first answer that is another than the one
    /// it was let in with. A call is one answer, given to whoever asked, so
    /// only a refusal ends it, after [`CALL_GRACE`].
    ///
    /// Dropped before it finishes, it can be called again and misses nothing.
    pub(crate) async fn lost(&mut self) -> Lost {
        let Some(asks) = &mut self.asks else {
            return std::future::pending().await;
        };
        loop {
            if !asks.due {
                next(&mut asks.changes).await;
                asks.due = true;
            }
            match (asks.again().await, asks.op) {
                (None, _) | (Some(Lost::ClaimsChanged), Op::Call) => {}
                (Some(lost), Op::Open) => return lost,
                (Some(Lost::Denied(_)), Op::Call) => {
                    let until = asks
                        .grace
                        .get_or_insert_with(|| Instant::now() + CALL_GRACE);
                    sleep_until(*until).await;
                    if let Some(lost @ Lost::Denied(_)) = asks.again().await {
                        return lost;
                    }
                    asks.grace = None;
                }
            }
            asks.due = false;
            sleep(ASK_GAP).await;
        }
    }
}

impl Asks {
    /// Why the request has to end, if the authorizer says something else than
    /// when it let the request in.
    async fn again(&mut self) -> Option<Lost> {
        self.changes
            .iter_mut()
            .for_each(|change| change.mark_unchanged());
        let request = AuthRequest {
            peer: self.peer,
            app: &self.app,
            method: &self.method,
            credential: self.credential.as_deref(),
        };
        match self.authorizer.authorize(request).await {
            Err(denied) => Some(Lost::Denied(denied)),
            Ok(caller) if caller != self.caller => Some(Lost::ClaimsChanged),
            Ok(_) => None,
        }
    }
}

/// Waits for the next change that any of `changes` tells of.
async fn next(changes: &mut [watch::Receiver<()>]) {
    let mut waits: FuturesUnordered<_> = changes.iter_mut().map(|c| c.changed()).collect();
    loop {
        match waits.next().await {
            Some(Ok(())) => return,
            // What told of it is gone, and tells no more.
            Some(Err(_)) => {}
            None => std::future::pending().await,
        }
    }
}

impl Lost {
    /// The code that ends the stream on both sides.
    pub(crate) fn code(&self) -> u32 {
        match self {
            Lost::Denied(_) => STREAM_DENIED,
            Lost::ClaimsChanged => STREAM_CLAIMS_CHANGED,
        }
    }

    /// Ends the request at its caller: with a refusal that says why, if it is
    /// one and nothing was `answered` yet, and otherwise by a reset.
    pub(crate) async fn end(
        self,
        send: &mut SendStream,
        recv: &mut RecvStream,
        answered: bool,
        max: usize,
    ) -> Result<(), WireError> {
        let code = VarInt::from_u32(self.code());
        // Both fail only when the caller has gone.
        let _ = recv.stop(code);
        match self {
            Lost::Denied(Denied(why)) if !answered => {
                refuse(send, Fault::new(FaultCode::Denied, why), max).await
            }
            _ => {
                let _ = send.reset(code);
                Ok(())
            }
        }
    }
}

/// The authorizer of a door where devices or back ends pair: asked once about
/// each request. A ticket is spent when it is presented, so asking again would
/// refuse whom it let in.
pub(crate) struct AskedOnce(pub(crate) Pairing);

impl Authorizer for AskedOnce {
    fn authorize<'a>(&'a self, req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>> {
        self.0.authorize(req)
    }
}

/// An application's own authorizer on a node that devices pair with. It may
/// well go by which devices are paired, and not tell of it.
pub(crate) struct WithPaired {
    pub(crate) own: Arc<dyn Authorizer>,
    pub(crate) paired: PeerSet,
}

impl Authorizer for WithPaired {
    fn authorize<'a>(&'a self, req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>> {
        self.own.authorize(req)
    }

    fn changes(&self) -> Vec<watch::Receiver<()>> {
        let mut changes = self.own.changes();
        changes.extend(self.paired.changes());
        changes
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use ciborium::Value;
    use tokio::sync::Semaphore;
    use tokio::time::timeout;

    use super::*;
    use crate::hooks::Origin;
    use crate::pairing::{PAIR_APP, PAIR_METHOD};
    use crate::{NodeKey, PeerAddr};

    /// Refuses once told to, and takes its time: each answer waits for a
    /// permit.
    struct Slow {
        refuses: AtomicBool,
        answers: Semaphore,
        changes: watch::Sender<()>,
    }

    impl Slow {
        fn new() -> Arc<Slow> {
            Arc::new(Slow {
                refuses: AtomicBool::new(false),
                answers: Semaphore::new(1),
                changes: watch::Sender::new(()),
            })
        }

        fn refuse(&self) {
            self.refuses.store(true, Ordering::Relaxed);
            self.changes.send_replace(());
        }
    }

    impl Authorizer for Arc<Slow> {
        fn authorize<'a>(&'a self, req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>> {
            Box::pin(async move {
                self.answers.acquire().await.unwrap().forget();
                if self.refuses.load(Ordering::Relaxed) {
                    return Err(Denied("no more".into()));
                }
                Ok(Caller {
                    origin: Origin::Peer(req.peer),
                    claims: Value::Null,
                })
            })
        }

        fn changes(&self) -> Vec<watch::Receiver<()>> {
            vec![self.changes.subscribe()]
        }
    }

    async fn let_in(authorizer: &Arc<Slow>, op: Op) -> Standing {
        let authorizer: Arc<dyn Authorizer> = Arc::new(authorizer.clone());
        let request = AuthRequest {
            peer: NodeKey::generate().public(),
            app: "chat",
            method: "follow",
            credential: None,
        };
        Standing::ask(&authorizer, request, op).await.unwrap().1
    }

    /// A request goes through stages, and each waits for this anew.
    #[tokio::test]
    async fn a_change_seen_and_not_asked_about_yet_is_not_forgotten() {
        let slow = Slow::new();
        let mut standing = let_in(&slow, Op::Open).await;
        slow.refuse();
        let moment = Duration::from_millis(50);
        assert!(timeout(moment, standing.lost()).await.is_err());
        slow.answers.add_permits(1);
        let lost = timeout(Duration::from_secs(10), standing.lost()).await;
        assert!(matches!(lost, Ok(Lost::Denied(_))), "{lost:?}");
    }

    #[tokio::test]
    async fn a_calls_five_seconds_do_not_start_over() {
        let slow = Slow::new();
        let mut standing = let_in(&slow, Op::Call).await;
        slow.answers.add_permits(100);
        let refused = Instant::now();
        slow.refuse();
        let stage = Duration::from_secs(3);
        assert!(timeout(stage, standing.lost()).await.is_err());
        let lost = timeout(Duration::from_secs(30), standing.lost()).await;
        assert!(matches!(lost, Ok(Lost::Denied(_))), "{lost:?}");
        let took = refused.elapsed();
        assert!(took >= CALL_GRACE, "{took:?}");
        assert!(took < stage + CALL_GRACE, "{took:?}");
    }

    /// Asked again, a door refuses the very device it is letting in.
    #[tokio::test]
    async fn a_door_is_not_asked_again() {
        let pairing = Pairing::new(PeerSet::new());
        let ticket = pairing.issue(
            PeerAddr::new(NodeKey::generate().public()),
            Duration::from_secs(60),
        );
        let request = AuthRequest {
            peer: NodeKey::generate().public(),
            app: PAIR_APP,
            method: PAIR_METHOD,
            credential: Some(ticket.token.as_bytes()),
        };
        let door = AskedOnce(pairing.clone());
        door.authorize(request).await.unwrap();
        door.authorize(request).await.unwrap_err();
        assert!(door.changes().is_empty());
        assert!(!pairing.changes().is_empty());
    }
}
