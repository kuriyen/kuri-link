//! What a request that is under way becomes when its caller may no longer have
//! it, or claims something else by now: with the back end behind a gateway,
//! and with a node that serves devices itself.

mod common;

use std::collections::HashSet;
use std::future::Future;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use common::{device_of, node, soon, Home, Machine};
use kuri_link::{
    AppError, AuthRequest, Authorizer, BoxFuture, CallError, Caller, Client, Denied, Duplex, Fault,
    FaultCode, Given, Household, Methods, Node, NodeBuilder, NodeKey, PairedAs, PeerId, PeerSet,
    Role, Scope, StreamError, Value, STREAM_CLAIMS_CHANGED, STREAM_DENIED,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::{broadcast, mpsc, watch, Notify};

const CHAT: &str = "chat";

/// Where the chat runs.
#[derive(Clone, Copy, Debug)]
enum At {
    ABackEnd,
    /// The node that the devices pair with serves it itself.
    TheirNode,
}

const EVERYWHERE: [At; 2] = [At::ABackEnd, At::TheirNode];

/// A home with a chat, which says how each of its streams ended.
struct Chat {
    home: Home,
    said: broadcast::Sender<String>,
    left: mpsc::UnboundedReceiver<(String, StreamError)>,
    back_end: Option<Node>,
}

impl Chat {
    async fn new(at: At, devices: PeerSet) -> Chat {
        Chat::with(at, devices, |node| node).await
    }

    /// The chat in a home whose devices are `devices`, on a gateway built as
    /// `with` makes it.
    async fn with(at: At, devices: PeerSet, with: impl FnOnce(NodeBuilder) -> NodeBuilder) -> Chat {
        let (said, _) = broadcast::channel(1000);
        let (tell, left) = mpsc::unbounded_channel();
        let methods = follow(said.clone(), tell);
        let (home, back_end) = match at {
            At::ABackEnd => {
                let home = Home::with(devices, with).await;
                let back_end = home.back_end(CHAT, methods).await;
                (home, Some(back_end))
            }
            At::TheirNode => {
                let home = Home::with(devices, |node| with(node).serve(CHAT, methods)).await;
                (home, None)
            }
        };
        Chat {
            home,
            said,
            left,
            back_end,
        }
    }

    fn devices(&self) -> &PeerSet {
        self.home.phones.peers()
    }

    fn say(&self, what: &str) {
        self.said.send(what.into()).expect("someone follows");
    }

    /// `name`'s device, following the chat.
    async fn follower(&self, name: &str) -> Follower {
        let node = self.home.device(device_of(name)).await;
        let client = self.home.client(&node, CHAT).await;
        let mut io = soon("opening", client.open("follow", Value::Null))
            .await
            .unwrap();
        let seen_as = hears(&mut io).await.unwrap();
        Follower {
            node,
            client,
            io,
            seen_as,
        }
    }

    /// Whose stream ended next, and how, as its method saw it.
    async fn left(&mut self) -> (String, StreamError) {
        soon("leaving", self.left.recv()).await.unwrap()
    }

    async fn close(self, followers: impl IntoIterator<Item = Follower>) {
        for follower in followers {
            follower.node.shutdown().await;
        }
        if let Some(back_end) = self.back_end {
            back_end.shutdown().await;
        }
        self.home.node.shutdown().await;
    }
}

/// `follow` says whom it takes its caller for, then sends what is said until
/// its stream ends, and tells `left` whose it was and how it ended.
fn follow(
    said: broadcast::Sender<String>,
    left: mpsc::UnboundedSender<(String, StreamError)>,
) -> Methods {
    Methods::new().duplex("follow", move |caller, _args, mut io| {
        let (mut said, left) = (said.subscribe(), left.clone());
        async move {
            let mut line = Some(seen_as(&caller));
            let why = loop {
                if let Some(line) = line.take() {
                    if let Err(e) = io.send.write_all(format!("{line}\n").as_bytes()).await {
                        break e;
                    }
                }
                tokio::select! {
                    next = said.recv() => line = Some(next.expect("the test keeps up")),
                    e = io.send.closed() => break e,
                }
            };
            let why = StreamError::of(&why).expect("the caller's doing, or the node's");
            // Reading tells the same.
            let read = io
                .recv
                .read(&mut [0; 8])
                .await
                .map_err(|e| StreamError::of(&e));
            if let (Err(read), true) = (read, why.code() != 0) {
                assert_eq!(read, Some(StreamError::Reset(why.code())));
            }
            let who = caller.person().expect("a person's device");
            let _ = left.send((who.to_string(), why));
            Ok(())
        }
    })
}

/// Whose device `caller` is, in what role, and whether of a minor.
fn seen_as(caller: &Caller) -> String {
    let minor = match &caller.claims {
        Value::Map(entries) => entries
            .iter()
            .find(|(key, _)| *key == Value::Text("minor".into()))
            .and_then(|(_, minor)| minor.as_bool()),
        _ => None,
    };
    let (person, role) = (caller.person().unwrap(), caller.role().unwrap());
    match minor {
        Some(true) => format!("{person}, {role}, a minor"),
        _ => format!("{person}, {role}"),
    }
}

/// A device with an open stream.
struct Follower {
    node: Node,
    client: Client,
    io: Duplex,
    /// Whom the chat took it for.
    seen_as: String,
}

impl Follower {
    async fn hears(&mut self) -> Result<String, StreamError> {
        hears(&mut self.io).await
    }
}

/// The next line, or how the other end ended the stream.
async fn hears(io: &mut Duplex) -> Result<String, StreamError> {
    let mut line = Vec::new();
    loop {
        match soon("hearing", io.recv.read_u8()).await {
            Ok(b'\n') => return Ok(String::from_utf8(line).unwrap()),
            Ok(byte) => line.push(byte),
            Err(e) => return Err(StreamError::of(&e).unwrap_or_else(|| panic!("{e:?}"))),
        }
    }
}

const DENIED: StreamError = StreamError::Reset(STREAM_DENIED);

/// How a method that writes sees the same end.
fn stopped(name: &str, code: u32) -> (String, StreamError) {
    (name.to_owned(), StreamError::Stopped(code))
}

/// The refusal of a request.
fn refusal<T: std::fmt::Debug>(result: Result<T, CallError>) -> Fault {
    match result {
        Err(CallError::Fault(fault)) => fault,
        other => panic!("not refused: {other:?}"),
    }
}

/// Ana and bo follow the chat, `change` ends bo's right to it, and ana's
/// stream goes on. Returns what refuses bo from then on.
async fn bo_loses_it(chat: &mut Chat, change: impl FnOnce(&Chat, PeerId)) -> String {
    let mut ana = chat.follower("ana").await;
    let mut bo = chat.follower("bo").await;
    chat.say("to both");
    assert_eq!(ana.hears().await, Ok("to both".into()));
    assert_eq!(bo.hears().await, Ok("to both".into()));

    change(chat, bo.node.id());
    assert_eq!(bo.hears().await, Err(DENIED));
    assert_eq!(chat.left().await, stopped("bo", STREAM_DENIED));
    chat.say("to ana");
    assert_eq!(ana.hears().await, Ok("to ana".into()));
    // It stays ended for whoever reads or writes again.
    assert_eq!(bo.hears().await, Err(DENIED));
    // Each direction ends by itself, so that writing fails may come later.
    soon("stopping", bo.io.send.closed()).await;
    let e = bo.io.send.write_all(b"still here").await.unwrap_err();
    assert_eq!(
        StreamError::of(&e),
        Some(StreamError::Stopped(STREAM_DENIED))
    );

    let opened = soon("refusing", bo.client.open("follow", Value::Null)).await;
    let fault = refusal(opened);
    assert_eq!(fault.code, FaultCode::Denied);
    ana.node.shutdown().await;
    bo.node.shutdown().await;
    fault.message
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_that_is_unpaired_loses_its_open_streams() {
    for at in EVERYWHERE {
        let mut chat = Chat::new(at, PeerSet::new()).await;
        let why = bo_loses_it(&mut chat, |chat, bo| {
            chat.devices().remove(&bo).unwrap();
        })
        .await;
        assert!(why.contains("not paired"), "{at:?}: {why}");
        chat.close([]).await;
    }
}

/// Setup's household, at `number`.
fn given(number: u64, words: &[&str]) -> Given {
    Given::from_words(number, words.iter().copied()).unwrap()
}

/// A home's devices, with the household they are claimed by.
fn with_household(words: &[&str]) -> (PeerSet, Household) {
    let household = Household::new();
    household.set(given(1, words)).unwrap();
    (PeerSet::new().with_household(household.clone()), household)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_person_who_leaves_the_household_loses_their_open_streams() {
    for at in EVERYWHERE {
        let (devices, household) = with_household(&["ana=adult", "bo=adult"]);
        let mut chat = Chat::new(at, devices).await;
        let why = bo_loses_it(&mut chat, |_, _| {
            household
                .set(given(2, &["ana=adult", "bo=removed"]))
                .unwrap();
        })
        .await;
        assert!(why.contains("removed from the household"), "{at:?}: {why}");
        chat.close([]).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_device_loses_the_open_streams_of_an_application_taken_from_it() {
    for at in EVERYWHERE {
        let mut chat = Chat::new(at, PeerSet::new()).await;
        let why = bo_loses_it(&mut chat, |chat, bo| {
            let without = Scope::only(["files"]).unwrap();
            chat.devices().rescope(bo, without).unwrap();
        })
        .await;
        assert!(why.contains(CHAT), "{at:?}: {why}");
        chat.close([]).await;
    }
}

/// A stream goes by what its caller claimed when it began. So one whose
/// caller claims something else by now ends, and is opened again.
#[tokio::test(flavor = "multi_thread")]
async fn a_stream_whose_callers_claims_change_ends_to_be_opened_again() {
    let changed = StreamError::Reset(STREAM_CLAIMS_CHANGED);
    for at in EVERYWHERE {
        let (devices, household) = with_household(&["ana=adult", "bo=minor"]);
        let mut chat = Chat::new(at, devices).await;
        let mut ana = chat.follower("ana").await;
        let mut bo = chat.follower("bo").await;
        assert_eq!(bo.seen_as, "bo, app, a minor");

        household.set(given(2, &["ana=adult", "bo=adult"])).unwrap();
        assert_eq!(bo.hears().await, Err(changed));
        assert_eq!(chat.left().await, stopped("bo", STREAM_CLAIMS_CHANGED));
        let follow = bo.client.open("follow", Value::Null);
        bo.io = soon("opening", follow).await.unwrap();
        assert_eq!(bo.hears().await, Ok("bo, app".into()));

        // The same device paired anew, for another role.
        let id = bo.node.id();
        chat.devices().remove(&id).unwrap();
        let page = PairedAs::device(Role::Page, Some("bo".parse().unwrap()));
        chat.devices().insert_as(id, Scope::all(), page).unwrap();
        // It may be asked about between the two.
        let ended = bo.hears().await;
        assert!(ended == Err(changed) || ended == Err(DENIED), "{ended:?}");
        assert_eq!(chat.left().await.0, "bo");
        let follow = bo.client.open("follow", Value::Null);
        bo.io = soon("opening", follow).await.unwrap();
        assert_eq!(bo.hears().await, Ok("bo, page".into()));

        chat.say("to both");
        assert_eq!(ana.hears().await, Ok("to both".into()));
        assert_eq!(bo.hears().await, Ok("to both".into()));
        chat.close([ana, bo]).await;
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_that_is_still_allowed_notices_no_change() {
    for at in EVERYWHERE {
        let (devices, household) = with_household(&["ana=adult", "bo=adult"]);
        let mut chat = Chat::new(at, devices).await;
        let mut ana = chat.follower("ana").await;
        let id = ana.node.id();
        for number in 2..22 {
            // Others come and go, a neighbour grows up and down, and ana's
            // own device may use less, and more again.
            let other = NodeKey::generate().public();
            chat.devices().insert(other).unwrap();
            chat.devices().remove(&other).unwrap();
            let bo = if number % 2 == 0 {
                "bo=minor"
            } else {
                "bo=adult"
            };
            household.set(given(number, &["ana=adult", bo])).unwrap();
            let less = Scope::only(["chat/follow"]).unwrap();
            chat.devices().rescope(id, less).unwrap();
            chat.devices().rescope(id, Scope::all()).unwrap();
            let line = format!("after change {number}");
            chat.say(&line);
            assert_eq!(ana.hears().await, Ok(line), "{at:?}");
        }
        assert!(chat.left.try_recv().is_err());
        chat.close([ana]).await;
    }
}

/// What a method sent may be on its way for a while after the method is done,
/// to a device on a slow network. It is not delivered to one that lost the
/// right to it meanwhile.
#[tokio::test(flavor = "multi_thread")]
async fn what_has_not_arrived_when_a_device_is_unpaired_never_does() {
    const ALBUM: usize = 1_000_000;
    for at in EVERYWHERE {
        let (go, sent) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let album = {
            let (go, sent) = (go.clone(), sent.clone());
            Methods::new().duplex("album", move |_caller, _args, mut io| {
                let (go, sent) = (go.clone(), sent.clone());
                async move {
                    let fail = |e: std::io::Error| AppError::Failed(e.to_string());
                    go.notified().await;
                    io.send.write_all(&vec![7; ALBUM]).await.map_err(fail)?;
                    io.send.shutdown().await.map_err(fail)?;
                    drop(io);
                    sent.notify_one();
                    Ok(())
                }
            })
        };
        let (home, back_end) = match at {
            At::ABackEnd => {
                let home = Home::new().await;
                let back_end = home.back_end("photos", album).await;
                (home, Some(back_end))
            }
            At::TheirNode => {
                let with = |node: NodeBuilder| node.serve("photos", album);
                (Home::with(PeerSet::new(), with).await, None)
            }
        };
        let laptop = Machine::new();
        let bo = laptop.run(async { node().bind().await.unwrap() }).await;
        home.pair(&bo, device_of("bo")).await;
        let client = home.client(&bo, "photos").await;
        let mut io = soon("opening", client.open("album", Value::Null))
            .await
            .unwrap();

        // Bo's laptop takes nothing in while the album is sent and bo unpaired.
        let asleep = laptop.asleep().await;
        go.notify_one();
        soon("sending", sent.notified()).await;
        // Through a gateway, it has to get there too, and the device's end of
        // the unpairing takes a moment.
        tokio::time::sleep(Duration::from_millis(500)).await;
        home.phones.peers().remove(&bo.id()).unwrap();
        tokio::time::sleep(Duration::from_millis(500)).await;
        drop(asleep);
        let mut read = Vec::new();
        let ended = soon("reading", io.recv.read_to_end(&mut read)).await;
        let e = ended.expect_err("the album arrived");
        assert_eq!(StreamError::of(&e), Some(DENIED), "{at:?}");

        bo.shutdown().await;
        if let Some(back_end) = back_end {
            back_end.shutdown().await;
        }
        home.node.shutdown().await;
    }
}

/// `answer` answers once it is told to, and says so before and after.
struct Slow {
    began: Notify,
    go: Notify,
    done: Notify,
}

impl Slow {
    fn new() -> Arc<Slow> {
        Arc::new(Slow {
            began: Notify::new(),
            go: Notify::new(),
            done: Notify::new(),
        })
    }

    fn methods(self: &Arc<Slow>) -> Methods {
        let slow = self.clone();
        Methods::new().unary("answer", move |_caller, _args| {
            let slow = slow.clone();
            async move {
                slow.began.notify_one();
                slow.go.notified().await;
                slow.done.notify_one();
                Ok(Value::Text("the answer".into()))
            }
        })
    }

    /// What `client` gets, when `meanwhile` happens while the method runs.
    async fn asked(
        &self,
        client: &Client,
        meanwhile: impl Future<Output = ()>,
    ) -> Result<Value, CallError> {
        let call = client.call("answer", Value::Null);
        let meanwhile = async {
            soon("calling", self.began.notified()).await;
            meanwhile.await;
        };
        soon("answering", async { tokio::join!(call, meanwhile) })
            .await
            .0
    }
}

/// Unpairing one's own device is itself a call, and should be answered. One
/// that takes longer than that would tell the device what came later.
#[tokio::test(flavor = "multi_thread")]
async fn a_call_under_way_has_five_seconds_once_its_device_is_unpaired() {
    let answer = Value::Text("the answer".into());
    for at in EVERYWHERE {
        let slow = Slow::new();
        let (devices, household) = with_household(&["bo=minor"]);
        let (home, back_end) = match at {
            At::ABackEnd => {
                let home = Home::with(devices, |node| node).await;
                let back_end = home.back_end("slow", slow.methods()).await;
                (home, Some(back_end))
            }
            At::TheirNode => {
                let with = |node: NodeBuilder| node.serve("slow", slow.methods());
                (Home::with(devices, with).await, None)
            }
        };
        let bo = home.device(device_of("bo")).await;
        let client = home.client(&bo, "slow").await;

        // Other claims are for the next call.
        let grows_up = async {
            household.set(given(2, &["bo=adult"])).unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            slow.go.notify_one();
        };
        assert_eq!(slow.asked(&client, grows_up).await.unwrap(), answer);
        slow.done.notified().await;

        let unpaired = async {
            home.phones.peers().remove(&bo.id()).unwrap();
            tokio::time::sleep(Duration::from_millis(500)).await;
            slow.go.notify_one();
        };
        assert_eq!(slow.asked(&client, unpaired).await.unwrap(), answer);
        slow.done.notified().await;

        home.pair(&bo, device_of("bo")).await;
        let begun = Instant::now();
        let unpaired = async {
            home.phones.peers().remove(&bo.id()).unwrap();
        };
        let fault = refusal(slow.asked(&client, unpaired).await);
        assert_eq!(fault.code, FaultCode::Denied, "{at:?}: {fault}");
        assert!(fault.message.contains("not paired"), "{fault}");
        assert!(begun.elapsed() > Duration::from_secs(5), "{at:?}");
        // Whatever the method was doing, it does to the end.
        slow.go.notify_one();
        soon("finishing", slow.done.notified()).await;

        bo.shutdown().await;
        if let Some(back_end) = back_end {
            back_end.shutdown().await;
        }
        home.node.shutdown().await;
    }
}

/// An answer that is on its way by then gets no more time than one that is
/// not.
#[tokio::test(flavor = "multi_thread")]
async fn an_answer_that_takes_longer_to_arrive_is_not_delivered() {
    const ALBUM: usize = 1_000_000;
    for at in EVERYWHERE {
        let (asked, go) = (Arc::new(Notify::new()), Arc::new(Notify::new()));
        let album = {
            let (asked, go) = (asked.clone(), go.clone());
            Methods::new().unary("album", move |_caller, _args| {
                let (asked, go) = (asked.clone(), go.clone());
                async move {
                    asked.notify_one();
                    go.notified().await;
                    Ok(Value::Bytes(vec![7; ALBUM]))
                }
            })
        };
        let (home, back_end) = match at {
            At::ABackEnd => {
                let home = Home::new().await;
                let back_end = home.back_end("photos", album).await;
                (home, Some(back_end))
            }
            At::TheirNode => {
                let with = |node: NodeBuilder| node.serve("photos", album);
                (Home::with(PeerSet::new(), with).await, None)
            }
        };
        let laptop = Machine::new();
        let bo = laptop.run(async { node().bind().await.unwrap() }).await;
        home.pair(&bo, device_of("bo")).await;
        let client = home.client(&bo, "photos").await;
        let answer = client.call("album", Value::Null);
        let unpaired = async {
            soon("calling", asked.notified()).await;
            let asleep = laptop.asleep().await;
            go.notify_one();
            home.phones.peers().remove(&bo.id()).unwrap();
            tokio::time::sleep(Duration::from_secs(6)).await;
            drop(asleep);
        };
        let (answer, ()) = soon("answering", async { tokio::join!(answer, unpaired) }).await;
        assert!(answer.is_err(), "{at:?}: the album arrived");

        bo.shutdown().await;
        if let Some(back_end) = back_end {
            back_end.shutdown().await;
        }
        home.node.shutdown().await;
    }
}

/// Admits the paired devices, and counts how often it is asked.
struct Counting {
    devices: PeerSet,
    asked: Arc<AtomicUsize>,
}

impl Authorizer for Counting {
    fn authorize<'a>(&'a self, req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>> {
        self.asked.fetch_add(1, Ordering::Relaxed);
        self.devices.authorize(req)
    }

    fn changes(&self) -> Vec<watch::Receiver<()>> {
        self.devices.changes()
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn many_changes_cost_many_streams_few_questions() {
    const STREAMS: usize = 60;
    const CHANGES: usize = 300;
    let (devices, asked) = (PeerSet::new(), Arc::new(AtomicUsize::new(0)));
    let counting = Counting {
        devices: devices.clone(),
        asked: asked.clone(),
    };
    let chat = Chat::with(At::ABackEnd, devices, |node| node.authorizer(counting)).await;
    let mut ana = chat.follower("ana").await;
    let mut streams = Vec::new();
    for _ in 1..STREAMS {
        let mut io = ana.client.open("follow", Value::Null).await.unwrap();
        hears(&mut io).await.unwrap();
        streams.push(io);
    }

    asked.store(0, Ordering::Relaxed);
    let begun = Instant::now();
    for _ in 0..CHANGES {
        let other = NodeKey::generate().public();
        chat.devices().insert(other).unwrap();
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    // Each is asked about for the last one too.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let (asked, took) = (asked.load(Ordering::Relaxed), begun.elapsed());
    let most = STREAMS * (took.as_millis() as usize / 100 + 2);
    assert!(asked >= STREAMS, "{asked} questions about {STREAMS}");
    assert!(asked <= most, "{asked} questions in {took:?}, over {most}");

    chat.say("still here");
    assert_eq!(ana.hears().await, Ok("still here".into()));
    for io in &mut streams {
        assert_eq!(hears(io).await, Ok("still here".into()));
    }
    chat.close([ana]).await;
}

/// An application's own say: it admits everyone but those it sent out, and
/// tells when that changes, or does not.
#[derive(Clone)]
struct Door {
    out: Arc<Mutex<HashSet<PeerId>>>,
    changes: Option<watch::Sender<()>>,
}

impl Door {
    fn new(tells: bool) -> Door {
        Door {
            out: Arc::default(),
            changes: tells.then(|| watch::Sender::new(())),
        }
    }

    fn send_out(&self, peer: PeerId) {
        self.out.lock().unwrap().insert(peer);
        if let Some(changes) = &self.changes {
            changes.send_replace(());
        }
    }
}

impl Authorizer for Door {
    fn authorize<'a>(&'a self, req: AuthRequest<'a>) -> BoxFuture<'a, Result<Caller, Denied>> {
        let out = self.out.lock().unwrap().contains(&req.peer);
        Box::pin(async move {
            if out {
                return Err(Denied("sent out of the chat".into()));
            }
            Ok(Caller {
                origin: kuri_link::Origin::Peer(req.peer),
                claims: Value::Map(vec![
                    (Value::Text("person".into()), Value::Text("guest".into())),
                    (Value::Text("role".into()), Value::Text("app".into())),
                ]),
            })
        })
    }

    fn changes(&self) -> Vec<watch::Receiver<()>> {
        self.changes
            .iter()
            .map(|sender| sender.subscribe())
            .collect()
    }
}

/// A back end that decides for itself as well is asked for itself: its
/// gateway, which still admits the device, ends nothing.
#[tokio::test(flavor = "multi_thread")]
async fn a_back_end_ends_the_streams_its_own_authorizer_takes_back() {
    let (said, _) = broadcast::channel(10);
    let (tell, mut left) = mpsc::unbounded_channel();
    let home = Home::new().await;
    let door = Door::new(true);
    let served = node()
        .serve(CHAT, follow(said.clone(), tell))
        .authorizer(door.clone());
    let back_end = home.join(served).await;
    let mut streams = Vec::new();
    for name in ["ana", "bo"] {
        let device = home.device(device_of(name)).await;
        let client = home.client(&device, CHAT).await;
        let mut io = client.open("follow", Value::Null).await.unwrap();
        assert_eq!(hears(&mut io).await, Ok("guest, app".into()));
        streams.push((device, io));
    }
    let (mut bo, mut ana) = (streams.pop().unwrap(), streams.pop().unwrap());

    door.send_out(bo.0.id());
    assert_eq!(hears(&mut bo.1).await, Err(DENIED));
    let ended = soon("leaving", left.recv()).await.unwrap();
    assert_eq!(ended, stopped("guest", STREAM_DENIED));
    said.send("to ana".into()).unwrap();
    assert_eq!(hears(&mut ana.1).await, Ok("to ana".into()));

    ana.0.shutdown().await;
    bo.0.shutdown().await;
    back_end.shutdown().await;
    home.node.shutdown().await;
}

/// An application's own authorizer is asked again when the paired devices
/// change, though it does not tell that it goes by them.
#[tokio::test(flavor = "multi_thread")]
async fn an_authorizer_that_tells_of_nothing_is_asked_when_the_devices_change() {
    for at in EVERYWHERE {
        let door = Door::new(false);
        let mut chat = Chat::with(at, PeerSet::new(), |node| node.authorizer(door.clone())).await;
        let mut bo = chat.follower("bo").await;
        door.send_out(bo.node.id());
        chat.devices().remove(&bo.node.id()).unwrap();
        assert_eq!(bo.hears().await, Err(DENIED), "{at:?}");
        assert_eq!(chat.left().await, stopped("guest", STREAM_DENIED));
        chat.close([bo]).await;
    }
}
