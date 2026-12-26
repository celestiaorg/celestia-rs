//! The minimum pace at which a DA peer must receive a reply.

use std::io::{Error, ErrorKind, Result};
use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use futures::AsyncWrite;
use tokio::time::{Instant, Sleep};

/// The largest square is about 128 MiB, so one deadline for every reply
/// would cut off honest peers with a slow link. As for Fibre uploads, allow
/// a short pause and require 1 MiB/s on average after that grace.
const GRACE: Duration = super::TIMEOUT;
const BYTES_PER_SECOND: u64 = 1 << 20;

/// Fails writes and the final close with `TimedOut` once the peer has
/// received nothing for [`GRACE`] or is slower than [`BYTES_PER_SECOND`].
pub(super) struct Paced<W> {
    stream: W,
    start: Instant,
    timer: Pin<Box<Sleep>>,
    sent_bytes: u64,
}

impl<W: AsyncWrite + Unpin> Paced<W> {
    pub(super) fn new(stream: W) -> Self {
        let start = Instant::now();
        Self {
            stream,
            start,
            timer: Box::pin(tokio::time::sleep_until(start + GRACE)),
            sent_bytes: 0,
        }
    }

    fn check(&mut self, cx: &mut Context<'_>) -> Result<()> {
        if self.timer.as_mut().poll(cx).is_ready() {
            return Err(Error::new(ErrorKind::TimedOut, "the peer reads too slowly"));
        }
        Ok(())
    }
}

impl<W: AsyncWrite + Unpin> AsyncWrite for Paced<W> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<Result<usize>> {
        self.check(cx)?;
        let written = ready!(Pin::new(&mut self.stream).poll_write(cx, buf))?;
        if written > 0 {
            self.sent_bytes = self.sent_bytes.saturating_add(written as u64);
            let earned = Duration::from_secs(self.sent_bytes / BYTES_PER_SECOND);
            let deadline = (self.start + GRACE + earned).min(Instant::now() + GRACE);
            self.timer.as_mut().reset(deadline);
        }
        Poll::Ready(Ok(written))
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.stream).poll_flush(cx)
    }

    fn poll_close(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Result<()>> {
        self.check(cx)?;
        Pin::new(&mut self.stream).poll_close(cx)
    }
}
