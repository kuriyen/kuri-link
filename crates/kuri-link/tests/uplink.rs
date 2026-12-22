//! A node behind a gateway that also calls others: the connection it serves
//! on gives up soon when the gateway falls silent, and those it calls on do
//! not.

mod common;

use std::sync::{Arc, OnceLock};
use std::time::Duration;

use common::{device_of, node, registered, soon, Home, Machine};
use kuri_link::{
    Allowlist, AppError, Client, Duplex, Methods, PairedAs, Person, Registration, Value,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// How long a peer is frozen: past the 4 seconds after which a back end gives
/// its gateway up, and short of the 30 after which QUIC gives anyone up.
const FROZEN: Duration = Duration::from_secs(7);

/// `echo`, a stream that sends back each byte as it comes.
fn echo() -> Methods {
    Methods::new().duplex("echo", |_caller, _args, mut io| async move {
        tokio::io::copy(&mut io.recv, &mut io.send)
            .await
            .map_err(|e| AppError::Failed(e.to_string()))?;
        Ok(())
    })
}

/// Sends `said` on an `echo` stream and waits until it comes back.
async fn said(io: &mut Duplex, said: &[u8]) -> std::io::Result<()> {
    io.send.write_all(said).await?;
    let mut back = vec![0; said.len()];
    io.recv.read_exact(&mut back).await?;
    assert_eq!(back, said);
    Ok(())
}

/// A back end calls a peer of its own, which freezes for longer than the back
/// end would wait for its gateway. The connection stands, and the stream on it
/// goes on.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_behind_a_gateway_waits_for_a_silent_peer_as_any_node_does() {
    let home = Home::new().await;
    let facade = home.back_end("facade", echo()).await;
    let far = Machine::new();
    let admits = Allowlist::new([facade.id()]);
    let depot = far
        .run(async move {
            let depot = node().serve("depot", echo()).authorizer(admits);
            depot.bind().await.expect("the peer binds")
        })
        .await;

    let client = facade.connect(depot.bound_addr(), "depot").await.unwrap();
    let mut io = client.open("echo", Value::Null).await.unwrap();
    said(&mut io, b"before").await.unwrap();
    far.freeze(FROZEN).await;
    soon("the stream goes on", said(&mut io, b"after"))
        .await
        .expect("the connection stood while the peer was silent");

    facade.shutdown().await;
    home.node.shutdown().await;
}

/// The gateway freezes, closing nothing. Its back end stops waiting for it
/// within seconds, and registers again once it is back.
#[tokio::test(flavor = "multi_thread")]
async fn a_back_end_notices_within_seconds_that_its_gateway_fell_silent() {
    let machine = Machine::new();
    let home = Arc::new(machine.run(Home::new()).await);
    let camera = home.back_end("camera", echo()).await;

    let mut registration = camera.registration().unwrap();
    let frozen = tokio::time::Instant::now();
    let (noticed, ()) = tokio::join!(
        async {
            soon(
                "the back end notices",
                registration.wait_for(|r| *r != Registration::Registered),
            )
            .await
            .unwrap();
            frozen.elapsed()
        },
        machine.freeze(Duration::from_secs(12)),
    );
    // Within 4 seconds of silence and the second to the next keep-alive; the
    // rest is for a busy machine. QUIC's own 30 seconds would not do.
    assert!(
        noticed < Duration::from_secs(10),
        "the back end noticed {noticed:?} after its gateway froze"
    );
    registered(&camera).await;

    camera.shutdown().await;
}

/// One node both serves behind the gateway and calls through it, as a
/// service's client: no second node with the same key. What it calls stands
/// when the gateway is silent for longer than the node waits to register
/// again.
#[tokio::test(flavor = "multi_thread")]
async fn a_back_end_calls_through_its_gateway_on_the_node_it_serves_on() {
    let machine = Machine::new();
    // The gateway serves `clock` itself, so that nothing but the gateway is
    // between the caller and what it calls.
    let home = machine
        .run(Home::with(Default::default(), |node| {
            node.serve("clock", echo())
        }))
        .await;
    let library = home
        .back_end(
            "library",
            Methods::new().typed("who", |caller, (): ()| async move {
                Ok(caller.service().map(|name| name.to_string()))
            }),
        )
        .await;

    // `facade` answers `ask` with what the library says of it.
    let through: Arc<OnceLock<Client>> = Arc::default();
    let asks = through.clone();
    let facade = home
        .back_end(
            "facade",
            Methods::new().typed("ask", move |_caller, (): ()| {
                let library = asks.get().cloned().expect("connected");
                async move {
                    library
                        .call_typed::<_, Option<String>>("who", &())
                        .await
                        .map_err(|e| AppError::Failed(e.to_string()))
                }
            }),
        )
        .await;
    let service = PairedAs::Service(Person::new("facade").unwrap());
    home.pair(&facade, service).await;
    let client = home.client(&facade, "library").await;
    assert!(through.set(client).is_ok());

    let phone = home.device(device_of("ana")).await;
    let facades = home.client(&phone, "facade").await;
    let who: Option<String> = facades.call_typed("ask", &()).await.unwrap();
    assert_eq!(who.as_deref(), Some("facade"));

    // The gateway freezes: the registration is lost and made again, and the
    // stream the same node opened through the gateway goes on.
    let clock = home.client(&facade, "clock").await;
    let mut io = clock.open("echo", Value::Null).await.unwrap();
    said(&mut io, b"before").await.unwrap();
    let mut registration = facade.registration().unwrap();
    let (lost, ()) = tokio::join!(
        soon(
            "the registration is lost",
            registration.wait_for(|r| *r != Registration::Registered),
        ),
        machine.freeze(FROZEN),
    );
    drop(lost.unwrap());
    soon("the stream goes on", said(&mut io, b"after"))
        .await
        .expect("the connection it calls on stood");
    registered(&facade).await;
    registered(&library).await;
    let who: Option<String> = facades.call_typed("ask", &()).await.unwrap();
    assert_eq!(who.as_deref(), Some("facade"));

    phone.shutdown().await;
    facade.shutdown().await;
    library.shutdown().await;
    home.node.shutdown().await;
}
