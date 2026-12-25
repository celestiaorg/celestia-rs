//! Write deadlines shared by the HTTP and gRPC listeners.

use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::response::Response;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::{Notify, watch};
use tokio::time::Sleep;

/// Only start a deadline when a write actually blocks. Long-lived connections
/// can remain idle between responses without running a timer.
pub(crate) struct WriteTimeout<S> {
    inner: S,
    timeout: Duration,
    deadline: Option<Pin<Box<Sleep>>>,
}

impl<S> WriteTimeout<S> {
    pub(crate) fn new(inner: S, timeout: Duration) -> Self {
        Self {
            inner,
            timeout,
            deadline: None,
        }
    }

    fn check<T>(
        &mut self,
        cx: &mut Context<'_>,
        result: Poll<io::Result<T>>,
    ) -> Poll<io::Result<T>> {
        if result.is_ready() {
            self.deadline = None;
            return result;
        }
        let timer = self
            .deadline
            .get_or_insert_with(|| Box::pin(tokio::time::sleep(self.timeout)));
        if timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::ErrorKind::TimedOut.into()));
        }
        Poll::Pending
    }
}

impl<S: AsyncRead + Unpin> AsyncRead for WriteTimeout<S> {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        Pin::new(&mut self.inner).poll_read(cx, buf)
    }
}

impl<S: AsyncWrite + Unpin> AsyncWrite for WriteTimeout<S> {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write(cx, buf);
        self.check(cx, result)
    }

    // Preserve Hyper's vectored queue. Flattening the response into a new
    // buffer would drop the permit on the original frame before writing it.
    fn is_write_vectored(&self) -> bool {
        self.inner.is_write_vectored()
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        bufs: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.inner).poll_write_vectored(cx, bufs);
        self.check(cx, result)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_flush(cx);
        self.check(cx, result)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.inner).poll_shutdown(cx);
        self.check(cx, result)
    }
}

// A zero HTTP/2 flow-control window can prevent the transport from ever
// attempting a socket write. Watch each admitted response until its bytes
// are released, resetting the deadline as each gRPC part is requested.
pub(crate) fn monitor(app: axum::Router, timeout: Duration) -> (axum::Router, Arc<Notify>) {
    let expired = Arc::new(Notify::new());
    let signal = Arc::clone(&expired);
    let routes = app.layer(axum::middleware::map_response(
        move |mut response: Response| {
            let signal = Arc::clone(&signal);
            async move {
                if let Some(mut rx) = response.extensions_mut().remove::<watch::Receiver<()>>() {
                    tokio::spawn(async move {
                        loop {
                            match tokio::time::timeout(timeout, rx.changed()).await {
                                Ok(Ok(())) => (),
                                Ok(Err(_)) => break,
                                Err(_) => {
                                    signal.notify_one();
                                    break;
                                }
                            }
                        }
                    });
                }
                response
            }
        },
    ));
    (routes, expired)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::AsyncWriteExt as _;

    // A pending write needs a wakeup even when no new socket events arrive.
    #[tokio::test]
    async fn stalled_write_times_out() {
        let (writer, _reader) = tokio::io::duplex(1);
        let mut writer = WriteTimeout::new(writer, Duration::from_millis(10));
        let result = tokio::time::timeout(Duration::from_secs(1), writer.write_all(&[1, 2]))
            .await
            .unwrap();
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::TimedOut);
    }
}
