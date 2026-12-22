//! Runs what serves an `open` stream, and ends the stream the way that went:
//! cleanly if it succeeded, with an error if it failed.

use std::fmt;
use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::node::lock;
use crate::service::OpenHandler;
use crate::stream::{Duplex, RecvHalf, SendHalf, STREAM_FAILED};
use crate::BoxFuture;

/// An [`OpenHandler`] that runs `handler`, and tells the other end if it
/// fails, so that a stream cut short there does not read as a whole one.
/// [`Methods::duplex`](crate::Methods::duplex) runs its handlers this way; a
/// [`Service`](crate::Service) of your own returns this from
/// [`accept_open`](crate::Service::accept_open).
///
/// When `handler` returns an error, panics, or is dropped before it is done,
/// the halves it was given end with [`STREAM_FAILED`], unless they had ended
/// by then: the other end's reads and writes fail. When it returns `Ok`, they
/// end cleanly. A half that `handler` drops while it goes on ends cleanly at
/// once.
///
/// ```
/// use kuri_link::{open_handler, OpenHandler};
///
/// fn send_file(mut file: tokio::io::Empty) -> OpenHandler {
///     open_handler(move |mut io| async move {
///         // A disk that fails here resets the stream.
///         tokio::io::copy(&mut file, &mut io.send).await.map(drop)
///     })
/// }
/// ```
pub fn open_handler<F, Fut, E>(handler: F) -> OpenHandler
where
    F: FnOnce(Duplex) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: fmt::Display + Send + 'static,
{
    watched(handler, |e| {
        tracing::debug!(error = %e, "an open stream ended with an error");
    })
}

/// [`open_handler`], with what to do with the error.
pub(crate) fn watched<F, Fut, E>(handler: F, failed: impl FnOnce(E) + Send + 'static) -> OpenHandler
where
    F: FnOnce(Duplex) -> Fut + Send + 'static,
    Fut: Future<Output = Result<(), E>> + Send + 'static,
    E: Send + 'static,
{
    Box::new(move |io| {
        let verdict = Arc::new(Verdict::default());
        let io = Duplex {
            send: Given::new(io.send, &verdict),
            recv: Given::new(io.recv, &verdict),
        };
        // `handler` itself runs within the first poll, so that a half it
        // drops before its first await is judged like any other.
        let run = Box::pin(async move { handler(io).await });
        let run = Watched {
            verdict,
            run,
            done: false,
        };
        Box::pin(async move {
            if let Err(e) = run.await {
                failed(e);
            }
        })
    })
}

/// How a handler goes, as far as is known, for the halves it was given.
///
/// A handler that fails drops its halves before it returns its error. So a
/// half dropped while the handler is being polled waits until that poll is
/// over, and ends then.
#[derive(Default)]
struct Verdict(Mutex<Stand>);

#[derive(Default)]
enum Stand {
    /// Nothing went wrong. It may be over, or go on later.
    #[default]
    Well,
    /// It is being polled, and dropped these meanwhile.
    Polled(Vec<Box<dyn Half>>),
    Failed,
}

impl Verdict {
    fn dropped(&self, mut half: Box<dyn Half>) {
        let mut stand = lock(&self.0);
        match &mut *stand {
            Stand::Polled(held) => held.push(half),
            Stand::Well => {
                drop(stand);
                drop(half);
            }
            Stand::Failed => {
                drop(stand);
                half.fail();
            }
        }
    }

    /// Moves on to `stand`, and ends the halves held until now by it.
    fn becomes(&self, stand: Stand) {
        let failed = matches!(stand, Stand::Failed);
        let before = std::mem::replace(&mut *lock(&self.0), stand);
        if let (Stand::Polled(mut held), true) = (before, failed) {
            held.iter_mut().for_each(|half| half.fail());
        }
    }
}

/// A half that a handler was given, once it let go of it. Dropped, it ends
/// cleanly.
trait Half: Send {
    fn fail(&mut self);
}

impl Half for Box<dyn SendHalf> {
    fn fail(&mut self) {
        self.reset(STREAM_FAILED);
    }
}

impl Half for Box<dyn RecvHalf> {
    fn fail(&mut self) {
        self.stop(STREAM_FAILED);
    }
}

/// A half as a handler has it: dropping it leaves its end to the verdict.
struct Given<H: Half + 'static> {
    /// `None` only once dropped.
    half: Option<H>,
    verdict: Arc<Verdict>,
}

impl<H: Half + 'static> Given<H> {
    fn new(half: H, verdict: &Arc<Verdict>) -> Box<Given<H>> {
        Box::new(Given {
            half: Some(half),
            verdict: verdict.clone(),
        })
    }

    fn half(&mut self) -> &mut H {
        self.half.as_mut().expect("held until it is dropped")
    }
}

impl<H: Half + 'static> Drop for Given<H> {
    fn drop(&mut self) {
        if let Some(half) = self.half.take() {
            self.verdict.dropped(Box::new(half));
        }
    }
}

impl AsyncWrite for Given<Box<dyn SendHalf>> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        Pin::new(self.half()).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.half()).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(self.half()).poll_shutdown(cx)
    }
}

impl SendHalf for Given<Box<dyn SendHalf>> {
    fn reset(&mut self, code: u32) {
        self.half().reset(code);
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        self.half().poll_closed(cx)
    }
}

impl AsyncRead for Given<Box<dyn RecvHalf>> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(self.half()).poll_read(cx, buf)
    }
}

impl RecvHalf for Given<Box<dyn RecvHalf>> {
    fn stop(&mut self, code: u32) {
        self.half().stop(code);
    }
}

/// A handler's future, which tells its [`Verdict`] how it goes.
struct Watched<E> {
    verdict: Arc<Verdict>,
    run: BoxFuture<'static, Result<(), E>>,
    done: bool,
}

impl<E> Future for Watched<E> {
    type Output = Result<(), E>;

    fn poll(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        self.verdict.becomes(Stand::Polled(Vec::new()));
        let polled = self.run.as_mut().poll(cx);
        self.done = polled.is_ready();
        self.verdict.becomes(match &polled {
            Poll::Ready(Err(_)) => Stand::Failed,
            _ => Stand::Well,
        });
        polled
    }
}

impl<E> Drop for Watched<E> {
    /// Cancelled, or unwinding from a panic: the halves that went, and those
    /// that go with `run` right after this, end with an error.
    fn drop(&mut self) {
        if !self.done {
            self.verdict.becomes(Stand::Failed);
        }
    }
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;
    use crate::stream::{StreamError, STREAM_DROPPED};

    /// What the caller of a stream sees once `handler` ran on it: what it
    /// reads, and what a write that comes after gives.
    async fn seen(handler: OpenHandler) -> (Result<Vec<u8>, StreamError>, StreamError) {
        let (mut ours, theirs) = Duplex::pipe(64);
        // A handler that panics ends its own task only.
        let _ = tokio::spawn(handler(theirs)).await;
        let mut read = Vec::new();
        let read = match ours.recv.read_to_end(&mut read).await {
            Ok(_) => Ok(read),
            Err(e) => Err(StreamError::of(&e).expect("the other end's doing")),
        };
        let wrote = ours.send.write_all(b"more").await.unwrap_err();
        (
            read,
            StreamError::of(&wrote).expect("the other end's doing"),
        )
    }

    fn failed() -> (Result<Vec<u8>, StreamError>, StreamError) {
        (
            Err(StreamError::Reset(STREAM_FAILED)),
            StreamError::Stopped(STREAM_FAILED),
        )
    }

    fn ended(read: &[u8]) -> (Result<Vec<u8>, StreamError>, StreamError) {
        (Ok(read.to_vec()), StreamError::Stopped(STREAM_DROPPED))
    }

    #[tokio::test]
    async fn a_handler_that_succeeds_ends_its_stream_cleanly() {
        let whole = open_handler(|mut io| async move { io.send.write_all(b"whole").await });
        assert_eq!(seen(whole).await, ended(b"whole"));
    }

    #[tokio::test]
    async fn a_handler_that_fails_resets_its_stream() {
        let part = open_handler(|mut io| async move {
            io.send.write_all(b"part").await.unwrap();
            Err::<(), _>("the disk failed")
        });
        assert_eq!(seen(part).await, failed());

        // Before its first await, and with the halves apart.
        let at_once = open_handler(|io| {
            let Duplex { send, recv } = io;
            drop(recv);
            drop(send);
            async { Err::<(), _>("no such file") }
        });
        assert_eq!(seen(at_once).await, failed());
    }

    #[tokio::test]
    async fn a_handler_that_panics_resets_its_stream() {
        let part = open_handler(|mut io| async move {
            io.send.write_all(b"part").await?;
            if io.send.flush().await.is_ok() {
                panic!("a handler's own fault");
            }
            Ok::<_, io::Error>(())
        });
        assert_eq!(seen(part).await, failed());
    }

    #[tokio::test]
    async fn a_handler_dropped_partway_resets_its_stream() {
        let part = open_handler(|mut io| async move {
            io.send.write_all(b"part").await?;
            std::future::pending::<io::Result<()>>().await
        });
        let (mut ours, theirs) = Duplex::pipe(64);
        let running = tokio::spawn(part(theirs));
        ours.recv.read_exact(&mut [0; 4]).await.unwrap();
        running.abort();
        let e = ours.recv.read_u8().await.unwrap_err();
        assert_eq!(StreamError::of(&e), Some(StreamError::Reset(STREAM_FAILED)));
    }

    /// A half that ended before the handler failed stays as it ended.
    #[tokio::test]
    async fn what_a_handler_finished_before_it_failed_stays_whole() {
        let after = open_handler(|mut io| async move {
            io.send.write_all(b"whole").await?;
            io.send.shutdown().await?;
            Err::<(), _>(io::Error::other("the log is full"))
        });
        let (read, wrote) = seen(after).await;
        assert_eq!(read, Ok(b"whole".to_vec()));
        assert_eq!(wrote, StreamError::Stopped(STREAM_FAILED));

        // Dropping it and going on says that there is no more to send.
        let dropped = open_handler(|io| async move {
            let Duplex { mut send, recv } = io;
            send.write_all(b"whole").await?;
            drop(send);
            tokio::task::yield_now().await;
            drop(recv);
            Err::<(), _>(io::Error::other("the log is full"))
        });
        let (read, wrote) = seen(dropped).await;
        assert_eq!(read, Ok(b"whole".to_vec()));
        assert_eq!(wrote, StreamError::Stopped(STREAM_FAILED));
    }

    /// A half that outlives the handler, in a task of its own, ends by how the
    /// handler went.
    #[tokio::test]
    async fn a_half_that_outlives_its_handler_ends_as_the_handler_did() {
        for fails in [false, true] {
            let (go, wait) = tokio::sync::oneshot::channel::<()>();
            let handler = open_handler(move |io| async move {
                tokio::spawn(async move {
                    let mut io = io;
                    io.send.write_all(b"late").await.unwrap();
                    let _ = wait.await;
                });
                tokio::task::yield_now().await;
                if fails {
                    return Err("the rest did not come");
                }
                Ok(())
            });
            let (mut ours, theirs) = Duplex::pipe(64);
            tokio::spawn(handler(theirs)).await.unwrap();
            ours.recv.read_exact(&mut [0; 4]).await.unwrap();
            drop(go);
            let end = ours.recv.read(&mut [0; 4]).await;
            match fails {
                false => assert_eq!(end.unwrap(), 0),
                true => assert_eq!(
                    StreamError::of(&end.unwrap_err()),
                    Some(StreamError::Reset(STREAM_FAILED))
                ),
            }
        }
    }
}
