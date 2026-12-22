//! How a stream ends, cleanly or with an error, as either end sees it: the
//! same with the back end in this process, on a peer and behind a gateway.

mod common;

use std::io;

use common::{device_of, node, soon, Home};
use kuri_link::{
    Allowlist, AppError, Client, Duplex, Methods, RecvHalf, SendHalf, StreamError, Value,
    STREAM_DROPPED, STREAM_FAILED,
};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::sync::mpsc;

/// How one end saw the other end its half.
type Seen<T> = Result<T, StreamError>;

fn cause(e: io::Error) -> StreamError {
    StreamError::of(&e).unwrap_or_else(|| panic!("not the other end's doing: {e:?}"))
}

/// Everything that comes until the other end is done, one way or the other.
async fn read(recv: &mut Box<dyn RecvHalf>) -> Seen<String> {
    let mut read = Vec::new();
    let seen = recv.read_to_end(&mut read).await.map_err(cause);
    // However it ended, it stays ended that way.
    let again = recv.read(&mut [0; 8]).await.map_err(cause);
    assert_eq!(again, seen.map(|_| 0));
    seen.map(|_| String::from_utf8(read).unwrap())
}

/// Writes until the other end stops reading.
async fn write(send: &mut Box<dyn SendHalf>) -> StreamError {
    loop {
        if let Err(e) = send.write_all(&[0; 1000]).await {
            return cause(e);
        }
    }
}

/// `give` writes and then ends as its argument says. `take` reads, and `pour`
/// writes, until the caller ends the stream, and tell `seen` how it did.
/// `follow` tells it too, with nothing to write. `refuse` stops reading with
/// its argument.
fn files(seen: mpsc::UnboundedSender<Seen<String>>) -> Methods {
    let (poured, followed) = (seen.clone(), seen.clone());
    Methods::new()
        .duplex("give", |_caller, how, mut io| async move {
            io.send
                .write_all(b"part")
                .await
                .map_err(|e| AppError::Failed(e.to_string()))?;
            match how {
                Value::Integer(code) => io.reset(u32::try_from(code).unwrap()),
                Value::Text(how) if how == "fail" => {
                    return Err(AppError::Failed("the disk failed".into()));
                }
                Value::Text(how) if how == "panic" => panic!("the handler's own fault"),
                _ => {}
            }
            Ok(())
        })
        .duplex("take", move |_caller, _args, mut io| {
            let seen = seen.clone();
            async move {
                let _ = seen.send(read(&mut io.recv).await);
                Ok(())
            }
        })
        .duplex("pour", move |_caller, _args, mut io| {
            let seen = poured.clone();
            async move {
                let _ = seen.send(Err(write(&mut io.send).await));
                Ok(())
            }
        })
        .duplex("follow", move |_caller, _args, mut io| {
            let seen = followed.clone();
            async move {
                assert_eq!(read(&mut io.recv).await, Ok("".into()));
                let _ = seen.send(Err(cause(io.send.closed().await)));
                Ok(())
            }
        })
        .duplex("refuse", |_caller, code, mut io| async move {
            let code = code.as_integer().unwrap();
            io.recv.stop(u32::try_from(code).unwrap());
            // Until the caller is done too.
            io.send.shutdown().await.unwrap();
            std::future::pending().await
        })
}

fn text(how: &str) -> Value {
    Value::Text(how.into())
}

/// The assertions every transport must satisfy.
async fn exercise(client: &Client, seen: &mut mpsc::UnboundedReceiver<Seen<String>>) {
    let open = |method: &'static str, args: Value| async move {
        soon("opening", client.open(method, args)).await.unwrap()
    };
    let gives = |how: Value| async move {
        let mut io = open("give", how).await;
        soon("reading", read(&mut io.recv)).await
    };
    // A handler that succeeds, fails or panics, or ends the stream with a
    // code of its own.
    assert_eq!(gives(text("end")).await, Ok("part".into()));
    let failed = Err(StreamError::Reset(STREAM_FAILED));
    assert_eq!(gives(text("fail")).await, failed);
    assert_eq!(gives(text("panic")).await, failed);
    assert_eq!(
        gives(Value::Integer(17.into())).await,
        Err(StreamError::Reset(17))
    );

    // One that stops reading.
    let mut io = open("refuse", Value::Integer(18.into())).await;
    let stopped = soon("writing", write(&mut io.send)).await;
    assert_eq!(stopped, StreamError::Stopped(18));

    // A caller that sends everything, and one that gives up partway.
    let mut io = open("take", Value::Null).await;
    io.send.write_all(b"whole").await.unwrap();
    io.send.shutdown().await.unwrap();
    // Over by now, so this says nothing more.
    io.send.reset(19);
    assert_eq!(soon("taken", seen.recv()).await, Some(Ok("whole".into())));
    let mut io = open("take", Value::Null).await;
    io.send.write_all(b"part").await.unwrap();
    io.send.reset(19);
    let reset = Some(Err(StreamError::Reset(19)));
    assert_eq!(soon("taken", seen.recv()).await, reset);

    // One that wants no more, with a code and without.
    let mut io = open("pour", Value::Null).await;
    io.recv.read_exact(&mut [0; 1000]).await.unwrap();
    io.recv.stop(20);
    let stopped = Some(Err(StreamError::Stopped(20)));
    assert_eq!(soon("poured", seen.recv()).await, stopped);
    let Duplex { send, mut recv } = open("pour", Value::Null).await;
    recv.read_exact(&mut [0; 1000]).await.unwrap();
    drop(recv);
    let stopped = Some(Err(StreamError::Stopped(STREAM_DROPPED)));
    assert_eq!(soon("poured", seen.recv()).await, stopped);
    drop(send);

    // One that asked for news, and leaves before there are any.
    let mut io = open("follow", Value::Null).await;
    io.send.shutdown().await.unwrap();
    drop(io);
    let stopped = Some(Err(StreamError::Stopped(STREAM_DROPPED)));
    assert_eq!(soon("followed", seen.recv()).await, stopped);

    // Both at once.
    let mut io = open("pour", Value::Null).await;
    io.reset(21);
    let stopped = Some(Err(StreamError::Stopped(21)));
    assert_eq!(soon("poured", seen.recv()).await, stopped);
    assert!(seen.try_recv().is_err());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_in_process_ends_as_either_end_says() {
    let (tell, mut seen) = mpsc::unbounded_channel();
    exercise(&Client::in_process(files(tell)), &mut seen).await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_to_a_peer_ends_as_either_end_says() {
    let (tell, mut seen) = mpsc::unbounded_channel();
    let phone = node().bind().await.unwrap();
    let store = node()
        .serve("files", files(tell))
        .authorizer(Allowlist::new([phone.id()]))
        .bind()
        .await
        .unwrap();
    let client = phone.connect(store.bound_addr(), "files").await.unwrap();
    exercise(&client, &mut seen).await;
    phone.shutdown().await;
    store.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_stream_through_a_gateway_ends_as_either_end_says() {
    let (tell, mut seen) = mpsc::unbounded_channel();
    let home = Home::new().await;
    let store = home.back_end("files", files(tell)).await;
    let phone = home.device(device_of("ana")).await;
    let client = home.client(&phone, "files").await;
    exercise(&client, &mut seen).await;
    phone.shutdown().await;
    store.shutdown().await;
    home.node.shutdown().await;
}
