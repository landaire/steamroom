//! Tells a slow message from a silent peer. `Transport::recv` returns only
//! whole messages, and a large one on a slow line takes longer than a call
//! waits.

use std::pin::Pin;
use std::sync::Arc;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering;
use std::task::Context;
use std::task::Poll;
use tokio::io::AsyncRead;
use tokio::io::AsyncWrite;
use tokio::io::ReadBuf;
use tokio::time::Instant;

#[derive(Default)]
pub(super) struct Progress {
    /// Bytes arrived since the last look.
    arrived: AtomicBool,
    last: Mutex<Option<Instant>>,
}

impl Progress {
    /// Read one message with `recv`, noting when parts of it arrive. A
    /// message that is there at once is no progress: a peer that keeps
    /// sending small ones still has to answer calls in time.
    pub(super) async fn watch<T>(&self, recv: impl Future<Output = T>) -> T {
        let mut recv = std::pin::pin!(recv);
        std::future::poll_fn(|cx| {
            let poll = recv.as_mut().poll(cx);
            let arrived = self.arrived.swap(false, Ordering::Relaxed);
            if arrived && poll.is_pending() {
                *self.last.lock().expect("no code panics under this lock") = Some(Instant::now());
            }
            poll
        })
        .await
    }

    pub(super) fn last(&self) -> Option<Instant> {
        *self.last.lock().expect("no code panics under this lock")
    }
}

/// A stream that reports arriving bytes to its [`Progress`].
pub(super) struct Watched<S> {
    stream: S,
    progress: Arc<Progress>,
}

impl<S> Watched<S> {
    pub(super) fn new(stream: S) -> (Self, Arc<Progress>) {
        let progress = Arc::new(Progress::default());
        let watched = Self {
            stream,
            progress: Arc::clone(&progress),
        };
        (watched, progress)
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for Watched<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        let before = buf.filled().len();
        let poll = Pin::new(&mut self.stream).poll_read(cx, buf);
        if buf.filled().len() > before {
            self.progress.arrived.store(true, Ordering::Relaxed);
        }
        poll
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for Watched<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<std::io::Result<usize>> {
        Pin::new(&mut self.stream).poll_write(cx, buf)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<std::io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}
