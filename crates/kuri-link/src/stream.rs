//! The two halves of an `open` stream, over QUIC or in memory, and how each
//! ends: cleanly, or with an error that the other end reads as one.

use std::fmt;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex, OnceLock};
use std::task::{ready, Context, Poll, Waker};

use iroh::endpoint::{ReadError, RecvStream, SendStream, StoppedError, VarInt, WriteError};
use tokio::io::{AsyncRead, AsyncWrite, DuplexStream, ReadBuf, ReadHalf, WriteHalf};
use tokio::sync::watch;

use crate::node::lock;
use crate::BoxFuture;

/// The code a reading half stops with when it is dropped before the end of
/// the stream: no reason given.
///
/// Codes 0 to 15 are Kuri Link's own: the ones here, and what later versions
/// add. An application that gives codes meanings of its own takes them from
/// 16 on.
pub const STREAM_DROPPED: u32 = 0;

/// The code a stream ends with when what was serving it failed, or panicked:
/// see [`open_handler`](crate::open_handler).
pub const STREAM_FAILED: u32 = 1;

/// The code a gateway ends a stream with when it lost the connection to the
/// other end.
pub const STREAM_BROKEN: u32 = 2;

/// The code a stream ends with, on both sides, once its caller may no longer
/// have it: the device was unpaired, its person left the household, or the
/// application was taken from it. The next request is refused, and says why.
pub const STREAM_DENIED: u32 = 3;

/// The code a stream ends with, on both sides, when what its caller claims
/// changed, such as whether its person is a minor. The caller may have it, and
/// only has to open it again: the method then gets the claims as they are.
pub const STREAM_CLAIMS_CHANGED: u32 = 4;

/// What `code` says, if it is one of Kuri Link's own.
fn reason(code: u32) -> Option<&'static str> {
    match code {
        STREAM_FAILED => Some("what served it failed"),
        STREAM_BROKEN => Some("the connection to the other end was lost"),
        STREAM_DENIED => Some("its caller may no longer have it"),
        STREAM_CLAIMS_CHANGED => Some("what its caller claims has changed; open it again"),
        _ => None,
    }
}

/// Both directions of an `open` stream, after the server accepted it.
///
/// The same type whether the back end is a peer (a QUIC stream) or linked
/// into this process (an in-memory pipe). Each direction ends on its own, in
/// one of two ways, and the other end can tell which:
///
/// - *cleanly*: shutting `send` down is end-of-stream for the other end's
///   `recv`, after everything that was sent;
/// - *with an error*: [`SendHalf::reset`] makes the other end's reads fail,
///   and [`RecvHalf::stop`] its writes. [`StreamError::of`] finds the code in
///   the failure.
///
/// Dropping `send` ends it cleanly too, unless a panic drops it. So a side
/// that gives up partway has to say so with [`Duplex::reset`], or the other
/// end takes what it got for the whole. A method served with
/// [`Methods::duplex`](crate::Methods::duplex) only has to return an error.
pub struct Duplex {
    pub send: Box<dyn SendHalf>,
    pub recv: Box<dyn RecvHalf>,
}

/// The writing half of a [`Duplex`].
pub trait SendHalf: AsyncWrite + Send + Unpin {
    /// Ends this half with an error: the other end's reads fail with
    /// [`StreamError::Reset`] and `code` instead of coming to an end. What was
    /// written before may be lost on the way, also when the other end was
    /// about to read it.
    ///
    /// Does nothing once this half was shut down, or ended in another way, so
    /// a guard may call it whatever happened. Codes of your own start at 16:
    /// see [`STREAM_DROPPED`].
    fn reset(&mut self, code: u32);

    /// Ready once a write would fail because the other end reads no more,
    /// with that failure. `closed()` waits for it.
    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<io::Error>;
}

impl dyn SendHalf {
    /// Waits until the other end reads no more, because it stopped or is
    /// gone, and returns what a write fails with from then on.
    ///
    /// Writing tells the same, but only when there is something to write. What
    /// sends news as they come waits for this too, or it goes on waiting for
    /// news long after the caller has left:
    ///
    /// ```
    /// # use kuri_link::Duplex;
    /// # use tokio::io::AsyncWriteExt;
    /// # use tokio::sync::mpsc::Receiver;
    /// async fn follow(mut io: Duplex, mut news: Receiver<Vec<u8>>) -> std::io::Result<()> {
    ///     loop {
    ///         let item = tokio::select! {
    ///             item = news.recv() => item,
    ///             _ = io.send.closed() => None,
    ///         };
    ///         match item {
    ///             Some(item) => io.send.write_all(&item).await?,
    ///             None => return Ok(()),
    ///         }
    ///     }
    /// }
    /// ```
    pub async fn closed(&mut self) -> io::Error {
        poll_fn(|cx| self.poll_closed(cx)).await
    }
}

/// The reading half of a [`Duplex`].
///
/// A read that finds nothing more means that the other end shut its half
/// down; a stream that was cut short fails instead, however often it is read.
pub trait RecvHalf: AsyncRead + Send + Unpin {
    /// Stops reading before the end: the other end's writes fail with
    /// [`StreamError::Stopped`] and `code`. Dropping this half before the end
    /// does the same, with [`STREAM_DROPPED`].
    ///
    /// Does nothing once the stream came to its end. Codes of your own start
    /// at 16: see [`STREAM_DROPPED`].
    fn stop(&mut self, code: u32);
}

impl Duplex {
    /// An in-memory stream: what one end writes the other reads, with up to
    /// `buffer` bytes on the way in each direction. It ends as a stream to a
    /// peer does, so what serves or uses a stream can be tested with it.
    ///
    /// # Panics
    ///
    /// If `buffer` is 0, which would let nothing through.
    pub fn pipe(buffer: usize) -> (Duplex, Duplex) {
        let (a_send, b_recv) = one_way(buffer);
        let (b_send, a_recv) = one_way(buffer);
        (
            Duplex {
                send: Box::new(a_send),
                recv: Box::new(a_recv),
            },
            Duplex {
                send: Box::new(b_send),
                recv: Box::new(b_recv),
            },
        )
    }

    /// A stream to a peer.
    pub(crate) fn quic(send: SendStream, recv: RecvStream) -> Duplex {
        Duplex::over_quic(send, recv, None)
    }

    /// A stream to a peer that has reset it with `code` already.
    pub(crate) fn quic_reset(send: SendStream, recv: RecvStream, code: u32) -> Duplex {
        Duplex::over_quic(send, recv, Some(Received::Reset(code)))
    }

    fn over_quic(send: SendStream, recv: RecvStream, over: Option<Received>) -> Duplex {
        Duplex {
            send: Box::new(QuicSend::new(send)),
            recv: Box::new(QuicRecv { stream: recv, over }),
        }
    }

    /// A stream to a peer for a handler to have, and what ends it under the
    /// handler.
    pub(crate) fn lend(send: SendStream, recv: RecvStream) -> (Duplex, Lent) {
        let send = Arc::new(Mutex::new(Slot {
            half: QuicSend::new(send),
            waiting: None,
        }));
        let recv = Arc::new(Mutex::new(Slot {
            half: QuicRecv {
                stream: recv,
                over: None,
            },
            waiting: None,
        }));
        let (held, holds) = watch::channel(());
        let io = Duplex {
            send: Box::new(Borrowed {
                slot: send.clone(),
                _holds: holds.clone(),
            }),
            recv: Box::new(Borrowed {
                slot: recv.clone(),
                _holds: holds,
            }),
        };
        (io, Lent { send, recv, held })
    }

    /// Ends both directions with an error: resets `send` and stops `recv`,
    /// with `code`. Codes of your own start at 16: see [`STREAM_DROPPED`].
    pub fn reset(&mut self, code: u32) {
        self.send.reset(code);
        self.recv.stop(code);
    }
}

impl fmt::Debug for Duplex {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Duplex")
    }
}

/// Why the other end of a stream ended it early: what a failed read or write
/// on a [`Duplex`] carries, found with [`StreamError::of`]. More cases may
/// come, so a `match` on it needs a wildcard arm.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum StreamError {
    /// A read failed because the other end reset what it was sending: what
    /// was read is not the whole of it.
    Reset(u32),
    /// A write failed because the other end stopped reading.
    Stopped(u32),
}

impl StreamError {
    /// The stream error in `e`, if the other end is why a read or a write
    /// failed. `None` for any other failure, such as a lost connection.
    pub fn of(e: &io::Error) -> Option<StreamError> {
        e.get_ref()?.downcast_ref().copied()
    }

    /// The code the other end gave. Codes 0 to 15 are Kuri Link's own; see
    /// [`STREAM_DROPPED`].
    pub fn code(&self) -> u32 {
        match self {
            StreamError::Reset(code) | StreamError::Stopped(code) => *code,
        }
    }
}

impl fmt::Display for StreamError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            StreamError::Reset(_) => "the other end reset the stream",
            StreamError::Stopped(_) => "the other end stopped reading the stream",
        })?;
        match reason(self.code()) {
            Some(reason) => write!(f, " (code {}: {reason})", self.code()),
            None => write!(f, " (code {})", self.code()),
        }
    }
}

impl std::error::Error for StreamError {}

impl From<StreamError> for io::Error {
    fn from(e: StreamError) -> io::Error {
        io::Error::new(io::ErrorKind::ConnectionReset, e)
    }
}

/// `code` as Kuri Link gives codes. A larger one is not from a Kuri Link peer.
pub(crate) fn code_of(code: VarInt) -> u32 {
    code.into_inner().try_into().unwrap_or(u32::MAX)
}

// ---- How a half ended ----

/// How a writing half ended.
#[derive(Clone, Copy)]
enum Sent {
    /// Shut down here.
    Finished,
    /// Reset here.
    Reset,
    /// The other end stopped reading.
    Stopped(u32),
}

impl Sent {
    /// What writing to the half gives from then on.
    fn write(self) -> io::Error {
        match self {
            Sent::Finished => closed("this half of the stream was shut down"),
            Sent::Reset => closed("this half of the stream was reset"),
            Sent::Stopped(code) => StreamError::Stopped(code).into(),
        }
    }

    /// What shutting it down gives. A reader that stopped wants no more, so
    /// there is nothing wrong with sending it no more.
    fn shutdown(self) -> io::Result<()> {
        match self {
            Sent::Finished | Sent::Stopped(_) => Ok(()),
            Sent::Reset => Err(self.write()),
        }
    }
}

/// How a reading half ended.
#[derive(Clone, Copy)]
enum Received {
    /// The other end shut its half down, and everything was read.
    End,
    /// The other end reset it.
    Reset(u32),
    /// Stopped here.
    Stopped,
}

impl Received {
    /// What reading from the half gives from then on.
    fn read(self) -> io::Result<()> {
        match self {
            Received::End => Ok(()),
            Received::Reset(code) => Err(StreamError::Reset(code).into()),
            Received::Stopped => Err(closed("this half of the stream was stopped")),
        }
    }
}

fn closed(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::NotConnected, what)
}

// ---- Over QUIC ----

struct QuicSend {
    stream: SendStream,
    over: Option<Sent>,
    /// Waits for the other end to stop reading, while anyone wants to know.
    stopped: Option<BoxFuture<'static, Result<Option<VarInt>, StoppedError>>>,
}

impl QuicSend {
    fn new(stream: SendStream) -> QuicSend {
        QuicSend {
            stream,
            over: None,
            stopped: None,
        }
    }

    /// Takes note that the other end stopped reading. Answering that with a
    /// reset frees the stream on both ends now, instead of when this half is
    /// dropped.
    fn stopped(&mut self, code: VarInt) -> io::Error {
        let _ = self.stream.reset(code);
        let over = Sent::Stopped(code_of(code));
        self.over = Some(over);
        over.write()
    }
}

impl AsyncWrite for QuicSend {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        if let Some(over) = self.over {
            return Poll::Ready(Err(over.write()));
        }
        let written = ready!(Pin::new(&mut self.stream).poll_write(cx, buf));
        Poll::Ready(written.map_err(|e| match e {
            WriteError::Stopped(code) => self.stopped(code),
            e => e.into(),
        }))
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        // Nothing is held back for a flush to send.
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(match self.over {
            Some(over) => over.shutdown(),
            None => {
                self.over = Some(Sent::Finished);
                self.stream.finish().map_err(io::Error::from)
            }
        })
    }
}

impl SendHalf for QuicSend {
    fn reset(&mut self, code: u32) {
        if self.over.is_none() {
            self.over = Some(Sent::Reset);
            // Fails only when the stream has ended already.
            let _ = self.stream.reset(VarInt::from_u32(code));
        }
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        if let Some(over) = self.over {
            return Poll::Ready(over.write());
        }
        let stopped = self
            .stopped
            .get_or_insert_with(|| Box::pin(self.stream.stopped()));
        let stopped = ready!(stopped.as_mut().poll(cx));
        self.stopped = None;
        Poll::Ready(match stopped {
            Ok(Some(code)) => self.stopped(code),
            // Everything was delivered: only once this half was shut down,
            // which is answered above.
            Ok(None) => Sent::Finished.write(),
            Err(e) => e.into(),
        })
    }
}

impl Drop for QuicSend {
    fn drop(&mut self) {
        // Otherwise the stream finishes by itself when it is dropped.
        if std::thread::panicking() {
            self.reset(STREAM_FAILED);
        }
    }
}

struct QuicRecv {
    stream: RecvStream,
    over: Option<Received>,
}

impl AsyncRead for QuicRecv {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if let Some(over) = self.over {
            return Poll::Ready(over.read());
        }
        if buf.remaining() == 0 {
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        let read = ready!(AsyncRead::poll_read(Pin::new(&mut self.stream), cx, buf));
        let over = match read {
            Ok(()) if buf.filled().len() > before => return Poll::Ready(Ok(())),
            Ok(()) => Received::End,
            Err(e) => match e.get_ref().and_then(|e| e.downcast_ref()) {
                Some(ReadError::Reset(code)) => Received::Reset(code_of(*code)),
                _ => return Poll::Ready(Err(e)),
            },
        };
        // A stream that was read to its end, or to its reset, reads as empty
        // from then on. That would turn a reset into a clean end for whoever
        // reads once more.
        self.over = Some(over);
        Poll::Ready(over.read())
    }
}

impl RecvHalf for QuicRecv {
    fn stop(&mut self, code: u32) {
        if self.over.is_none() {
            self.over = Some(Received::Stopped);
            // Fails only when the stream has ended already.
            let _ = self.stream.stop(VarInt::from_u32(code));
        }
    }
}

// ---- Over QUIC, and lent to a handler ----

/// What stays with this node of a stream that a handler has. The halves can be
/// anywhere by then, waited on by tasks that know of nothing else.
pub(crate) struct Lent {
    send: Arc<Mutex<Slot<QuicSend>>>,
    recv: Arc<Mutex<Slot<QuicRecv>>>,
    /// Closed once both halves were dropped.
    held: watch::Sender<()>,
}

impl Lent {
    /// Finishes when the stream is over: both halves were dropped, and what
    /// was sent has arrived, or the other end is gone.
    pub(crate) async fn over(&self) {
        self.held.closed().await;
        let delivered = {
            let send = &lock(&self.send).half;
            matches!(send.over, Some(Sent::Finished)).then(|| send.stream.stopped())
        };
        if let Some(delivered) = delivered {
            let _ = delivered.await;
        }
    }

    /// Ends the stream on both sides with `code`, wherever the halves are,
    /// and drops what was sent and has not arrived. To the handler it is as
    /// if the other end had ended it.
    pub(crate) fn cut(&self, code: u32) {
        cut(&self.send, code);
        cut(&self.recv, code);
    }
}

fn cut<H: QuicHalf>(slot: &Mutex<Slot<H>>, code: u32) {
    let mut slot = lock(slot);
    slot.half.cut(code);
    let waiting = slot.waiting.take();
    drop(slot);
    if let Some(waker) = waiting {
        waker.wake();
    }
}

struct Slot<H> {
    half: H,
    /// Who waits for the half. QUIC wakes no one for what this end does to a
    /// stream itself.
    waiting: Option<Waker>,
}

trait QuicHalf: Send + Unpin {
    /// Ends the half because its holder dropped it.
    fn let_go(&mut self);

    /// Ends it with `code`, as the other end does.
    fn cut(&mut self, code: u32);
}

impl QuicHalf for QuicSend {
    fn let_go(&mut self) {
        if std::thread::panicking() {
            self.reset(STREAM_FAILED);
        } else if self.over.is_none() {
            self.over = Some(Sent::Finished);
            // Fails only when the stream has ended already.
            let _ = self.stream.finish();
        }
    }

    fn cut(&mut self, code: u32) {
        // Also one that was shut down: what it sent may still be on the way.
        let _ = self.stream.reset(VarInt::from_u32(code));
        self.over.get_or_insert(Sent::Stopped(code));
    }
}

impl QuicHalf for QuicRecv {
    fn let_go(&mut self) {
        self.stop(STREAM_DROPPED);
    }

    fn cut(&mut self, code: u32) {
        self.stop(code);
        if let Some(Received::Stopped) = self.over {
            self.over = Some(Received::Reset(code));
        }
    }
}

/// A half of a stream as a handler has it.
struct Borrowed<H: QuicHalf> {
    slot: Arc<Mutex<Slot<H>>>,
    /// Dropped with the half.
    _holds: watch::Receiver<()>,
}

impl<H: QuicHalf> Borrowed<H> {
    fn poll<T>(
        &self,
        cx: &mut Context<'_>,
        poll: impl FnOnce(Pin<&mut H>, &mut Context<'_>) -> Poll<T>,
    ) -> Poll<T> {
        let mut slot = lock(&self.slot);
        let polled = poll(Pin::new(&mut slot.half), cx);
        slot.waiting = polled.is_pending().then(|| cx.waker().clone());
        polled
    }
}

impl<H: QuicHalf> Drop for Borrowed<H> {
    fn drop(&mut self) {
        lock(&self.slot).half.let_go();
    }
}

impl AsyncWrite for Borrowed<QuicSend> {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        self.poll(cx, |half, cx| half.poll_write(cx, buf))
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll(cx, |half, cx| half.poll_flush(cx))
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.poll(cx, |half, cx| half.poll_shutdown(cx))
    }
}

impl SendHalf for Borrowed<QuicSend> {
    fn reset(&mut self, code: u32) {
        lock(&self.slot).half.reset(code);
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        self.poll(cx, |half, cx| half.get_mut().poll_closed(cx))
    }
}

impl AsyncRead for Borrowed<QuicRecv> {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.poll(cx, |half, cx| half.poll_read(cx, buf))
    }
}

impl RecvHalf for Borrowed<QuicRecv> {
    fn stop(&mut self, code: u32) {
        lock(&self.slot).half.stop(code);
    }
}

// ---- In memory ----

/// One direction of an in-memory stream: a pipe, and the codes it cannot
/// carry.
fn one_way(buffer: usize) -> (PipeSend, PipeRecv) {
    assert!(buffer > 0, "a pipe without a buffer lets nothing through");
    let (send, recv) = tokio::io::duplex(buffer);
    let codes = Arc::new(Codes::default());
    (
        PipeSend {
            pipe: Ok(send),
            codes: codes.clone(),
        },
        PipeRecv {
            pipe: Ok(recv),
            codes,
        },
    )
}

/// The code either end cut one direction short with. An end sets its code
/// before it lets go of the pipe, which wakes the other: whoever finds the
/// pipe closed finds the code too.
#[derive(Default)]
struct Codes {
    reset: OnceLock<u32>,
    stop: OnceLock<u32>,
    /// Who waits for `stop` without writing, which the pipe does not wake.
    closing: Mutex<Option<Waker>>,
}

struct PipeSend {
    /// The pipe, or how this half ended.
    pipe: Result<DuplexStream, Sent>,
    codes: Arc<Codes>,
}

impl PipeSend {
    /// What a write fails with, if the other end stopped reading.
    fn stopped(&mut self) -> Option<io::Error> {
        let over = Sent::Stopped(*self.codes.stop.get()?);
        self.pipe = Err(over);
        Some(over.write())
    }
}

impl AsyncWrite for PipeSend {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let written = match &mut self.pipe {
            Ok(pipe) => ready!(Pin::new(pipe).poll_write(cx, buf)),
            Err(over) => return Poll::Ready(Err(over.write())),
        };
        Poll::Ready(match self.stopped() {
            Some(e) => Err(e),
            None => written,
        })
    }

    fn poll_flush(self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, _cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        if let Err(over) = self.pipe {
            return Poll::Ready(over.shutdown());
        }
        self.pipe = Err(Sent::Finished);
        Poll::Ready(Ok(()))
    }
}

impl SendHalf for PipeSend {
    fn reset(&mut self, code: u32) {
        if self.pipe.is_ok() {
            let _ = self.codes.reset.set(code);
            self.pipe = Err(Sent::Reset);
        }
    }

    fn poll_closed(&mut self, cx: &mut Context<'_>) -> Poll<io::Error> {
        if let Err(over) = self.pipe {
            return Poll::Ready(over.write());
        }
        // Before looking, so that a stop between the two wakes it.
        *lock(&self.codes.closing) = Some(cx.waker().clone());
        match self.stopped() {
            Some(e) => Poll::Ready(e),
            None => Poll::Pending,
        }
    }
}

impl Drop for PipeSend {
    fn drop(&mut self) {
        if std::thread::panicking() {
            self.reset(STREAM_FAILED);
        }
    }
}

struct PipeRecv {
    /// The pipe, or how this half ended.
    pipe: Result<DuplexStream, Received>,
    codes: Arc<Codes>,
}

impl AsyncRead for PipeRecv {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let before = buf.filled().len();
        match &mut self.pipe {
            Err(over) => return Poll::Ready(over.read()),
            Ok(_) if buf.remaining() == 0 => return Poll::Ready(Ok(())),
            Ok(pipe) => ready!(Pin::new(pipe).poll_read(cx, buf))?,
        }
        let over = match self.codes.reset.get() {
            // As over QUIC, a reset overtakes what was not read yet.
            Some(code) => Received::Reset(*code),
            None if buf.filled().len() > before => return Poll::Ready(Ok(())),
            None => Received::End,
        };
        buf.set_filled(before);
        self.pipe = Err(over);
        Poll::Ready(over.read())
    }
}

impl RecvHalf for PipeRecv {
    fn stop(&mut self, code: u32) {
        if self.pipe.is_ok() {
            let _ = self.codes.stop.set(code);
            self.pipe = Err(Received::Stopped);
            if let Some(waker) = lock(&self.codes.closing).take() {
                waker.wake();
            }
        }
    }
}

impl Drop for PipeRecv {
    fn drop(&mut self) {
        self.stop(STREAM_DROPPED);
    }
}

// ---- Streams an application makes itself ----

// Code from before halves could be reset makes a `Duplex` of tokio's, mostly
// to test a service with. tokio has no way to pass an error to the other end,
// which takes whatever ends them for a clean end; `Duplex::pipe` has one.

impl<T: AsyncWrite + Send> SendHalf for WriteHalf<T> {
    /// Does nothing: the other end cannot be told.
    fn reset(&mut self, _code: u32) {}

    /// Never ready: only a write finds out.
    fn poll_closed(&mut self, _cx: &mut Context<'_>) -> Poll<io::Error> {
        Poll::Pending
    }
}

impl<T: AsyncRead + Send> RecvHalf for ReadHalf<T> {
    /// Does nothing: the other end cannot be told.
    fn stop(&mut self, _code: u32) {}
}

impl SendHalf for Box<dyn AsyncWrite + Send + Unpin> {
    /// Does nothing: the other end cannot be told.
    fn reset(&mut self, _code: u32) {}

    /// Never ready: only a write finds out.
    fn poll_closed(&mut self, _cx: &mut Context<'_>) -> Poll<io::Error> {
        Poll::Pending
    }
}

impl RecvHalf for Box<dyn AsyncRead + Send + Unpin> {
    /// Does nothing: the other end cannot be told.
    fn stop(&mut self, _code: u32) {}
}

#[cfg(test)]
mod tests {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    use super::*;

    fn cause(e: io::Error) -> StreamError {
        StreamError::of(&e).expect("the other end's doing")
    }

    /// Whoever waits hears that the other end has gone, and how.
    #[tokio::test]
    async fn an_end_that_waits_in_memory_hears_of_the_other() {
        // For something to read.
        let (mut ours, mut theirs) = Duplex::pipe(4);
        let (read, ()) = tokio::join!(ours.recv.read_u8(), async {
            tokio::task::yield_now().await;
            theirs.send.reset(17);
        });
        assert_eq!(cause(read.unwrap_err()), StreamError::Reset(17));

        // For room to write.
        let (mut ours, mut theirs) = Duplex::pipe(4);
        let (written, ()) = tokio::join!(ours.send.write_all(b"too long"), async {
            tokio::task::yield_now().await;
            theirs.recv.stop(18);
        });
        assert_eq!(cause(written.unwrap_err()), StreamError::Stopped(18));
        // It wants no more, so sending it no more is no failure.
        ours.send.shutdown().await.unwrap();
    }

    #[tokio::test]
    async fn a_half_that_this_end_ended_is_not_the_other_ends_doing() {
        let (mut ours, _theirs) = Duplex::pipe(4);
        ours.reset(17);
        let read = ours.recv.read(&mut [0; 4]).await.unwrap_err();
        let written = ours.send.write(b"more").await.unwrap_err();
        let ended = ours.send.shutdown().await.unwrap_err();
        for e in [read, written, ended] {
            assert_eq!(StreamError::of(&e), None, "{e}");
        }
        let (mut ours, _theirs) = Duplex::pipe(4);
        ours.send.shutdown().await.unwrap();
        ours.send.shutdown().await.unwrap();
        let written = ours.send.write(b"more").await.unwrap_err();
        assert_eq!(StreamError::of(&written), None, "{written}");
    }

    #[test]
    fn a_stream_error_says_why() {
        let e = io::Error::from(StreamError::Reset(STREAM_FAILED));
        assert_eq!(
            e.to_string(),
            "the other end reset the stream (code 1: what served it failed)"
        );
        assert_eq!(e.kind(), io::ErrorKind::ConnectionReset);
        assert_eq!(
            StreamError::Stopped(17).to_string(),
            "the other end stopped reading the stream (code 17)"
        );
    }

    /// As applications did before halves could be reset.
    #[tokio::test]
    async fn a_stream_can_be_made_of_tokios_halves() {
        let (ours, theirs) = tokio::io::duplex(64);
        let (recv, send) = tokio::io::split(theirs);
        let mut io = Duplex {
            send: Box::new(send),
            recv: Box::new(recv),
        };
        let boxed: (
            Box<dyn AsyncRead + Send + Unpin>,
            Box<dyn AsyncWrite + Send + Unpin>,
        ) = {
            let (recv, send) = tokio::io::split(ours);
            (Box::new(recv), Box::new(send))
        };
        let mut other = Duplex {
            send: Box::new(boxed.1),
            recv: Box::new(boxed.0),
        };
        io.send.write_all(b"hi").await.unwrap();
        let mut read = [0; 2];
        other.recv.read_exact(&mut read).await.unwrap();
        assert_eq!(&read, b"hi");
    }
}
