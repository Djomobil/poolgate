//! The clock of one connection: how long a client may take to send a request head, and
//! how long a kept-alive connection may sit idle. Neither runs while a request is being
//! served, its body read or its answer streamed: those have bounds of their own.
//!
//! The head clock starts when the connection opens, and again with the first byte read
//! after an answer is over. The idle clock starts when an answer is over. When one runs
//! out, the next read fails and hyper closes the connection.

use std::io;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::Duration;

use axum::body::Body;
use hyper::body::{Body as HttpBody, Frame, SizeHint};
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::time::{Instant, Sleep};

use crate::state::lock;

struct Clock {
    /// Requests whose answer is not over yet.
    active: usize,
    /// When the head being awaited started: the connection's opening or its first byte.
    head_since: Option<Instant>,
    /// When the last answer ended.
    idle_since: Instant,
    /// The read waiting for its deadline, woken when that deadline changes.
    reader: Option<Waker>,
}

/// The state shared by a connection's socket and the requests served on it.
pub(crate) struct ConnClock {
    head: Duration,
    idle: Duration,
    clock: Mutex<Clock>,
}

impl ConnClock {
    /// A clock for a connection opened now.
    pub(crate) fn new(head: Duration, idle: Duration) -> Arc<Self> {
        let now = Instant::now();
        Arc::new(Self {
            head,
            idle,
            clock: Mutex::new(Clock { active: 0, head_since: Some(now), idle_since: now, reader: None }),
        })
    }

    /// A request's head has been read: the clocks stop until its answer is over.
    pub(crate) fn begin(self: &Arc<Self>) -> Active {
        let mut c = lock(&self.clock);
        c.active += 1;
        c.head_since = None;
        Active { clock: Some(self.clone()) }
    }

    fn end(&self) {
        let mut c = lock(&self.clock);
        c.active = c.active.saturating_sub(1);
        if c.active == 0 {
            c.idle_since = Instant::now();
            if let Some(w) = c.reader.take() {
                w.wake();
            }
        }
    }

    fn bytes_read(&self) {
        let mut c = lock(&self.clock);
        if c.active == 0 && c.head_since.is_none() {
            c.head_since = Some(Instant::now());
        }
    }

    /// When a read waiting now must give up, `None` while a request is served. The waker
    /// is kept to be woken when a request ends.
    fn deadline(&self, waker: &Waker) -> Option<Instant> {
        let mut c = lock(&self.clock);
        match &c.reader {
            Some(w) if w.will_wake(waker) => {}
            _ => c.reader = Some(waker.clone()),
        }
        if c.active > 0 {
            return None;
        }
        Some(match c.head_since {
            Some(at) => at + self.head,
            None => c.idle_since + self.idle,
        })
    }
}

/// A request being served; its end restarts the connection's clocks.
pub(crate) struct Active {
    clock: Option<Arc<ConnClock>>,
}

impl Active {
    fn finish(&mut self) {
        if let Some(c) = self.clock.take() {
            c.end();
        }
    }
}

impl Drop for Active {
    fn drop(&mut self) {
        self.finish();
    }
}

/// A socket whose reads fail once the connection's clock runs out.
pub(crate) struct TimedIo<T> {
    io: T,
    clock: Arc<ConnClock>,
    sleep: Pin<Box<Sleep>>,
}

impl<T> TimedIo<T> {
    pub(crate) fn new(io: T, clock: Arc<ConnClock>) -> Self {
        Self { io, clock, sleep: Box::pin(tokio::time::sleep(Duration::ZERO)) }
    }
}

fn timed_out() -> io::Error {
    io::Error::new(io::ErrorKind::TimedOut, "the client sent no request in time")
}

impl<T: AsyncRead + Unpin> AsyncRead for TimedIo<T> {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let this = &mut *self;
        let before = buf.filled().len();
        match Pin::new(&mut this.io).poll_read(cx, buf) {
            Poll::Ready(Ok(())) => {
                if buf.filled().len() > before {
                    this.clock.bytes_read();
                }
                Poll::Ready(Ok(()))
            }
            Poll::Ready(Err(e)) => Poll::Ready(Err(e)),
            Poll::Pending => {
                let Some(deadline) = this.clock.deadline(cx.waker()) else {
                    return Poll::Pending;
                };
                if deadline <= Instant::now() {
                    return Poll::Ready(Err(timed_out()));
                }
                if this.sleep.deadline() != deadline {
                    this.sleep.as_mut().reset(deadline);
                }
                match this.sleep.as_mut().poll(cx) {
                    Poll::Ready(()) => Poll::Ready(Err(timed_out())),
                    Poll::Pending => Poll::Pending,
                }
            }
        }
    }
}

impl<T: AsyncWrite + Unpin> AsyncWrite for TimedIo<T> {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.io).poll_shutdown(cx)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.io).poll_write_vectored(cx, bufs)
    }

    fn is_write_vectored(&self) -> bool {
        self.io.is_write_vectored()
    }
}

/// An answer body that ends its request when it is over or dropped.
pub(crate) struct TrackedBody {
    inner: Body,
    active: Active,
}

impl TrackedBody {
    pub(crate) fn wrap(inner: Body, active: Active) -> Body {
        Body::new(Self { inner, active })
    }
}

impl HttpBody for TrackedBody {
    type Data = bytes::Bytes;
    type Error = axum::Error;

    fn poll_frame(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
    ) -> Poll<Option<Result<Frame<Self::Data>, Self::Error>>> {
        let this = &mut *self;
        let polled = Pin::new(&mut this.inner).poll_frame(cx);
        if matches!(polled, Poll::Ready(None) | Poll::Ready(Some(Err(_)))) {
            this.active.finish();
        }
        polled
    }

    fn is_end_stream(&self) -> bool {
        self.inner.is_end_stream()
    }

    fn size_hint(&self) -> SizeHint {
        self.inner.size_hint()
    }
}
