//! Resource limits for the node's configured REST listener.

use std::future::Future as _;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::Body;
use axum::extract::State;
use axum::http::{Request, Response, StatusCode};
use axum::middleware::Next;
use axum::response::IntoResponse as _;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

// The shared REST router can decode at most this many bytes.
const ROUTER_BODY_LIMIT: usize = 64 << 20;

/// Limits for the REST API listener.
#[derive(Clone, Copy, Debug)]
pub struct RestLimits {
    /// Maximum open connections (zero disables the limit).
    pub connections: usize,
    /// Deadline for request headers and bodies (zero disables it).
    pub read: Duration,
    /// Deadline for a response and for blocked socket writes (zero disables it).
    pub write: Duration,
    /// Maximum request body in bytes.
    pub body_bytes: usize,
}

impl Default for RestLimits {
    fn default() -> Self {
        Self {
            connections: 1000,
            read: Duration::from_secs(10),
            write: Duration::ZERO,
            body_bytes: 1_000_000,
        }
    }
}

fn rest_error(status: StatusCode) -> Response<Body> {
    (status, status.canonical_reason().unwrap_or_default()).into_response()
}

async fn limit_request(
    State(limits): State<RestLimits>,
    req: Request<Body>,
    next: Next,
) -> Response<Body> {
    let (parts, body) = req.into_parts();
    let read = axum::body::to_bytes(body, limits.body_bytes.min(ROUTER_BODY_LIMIT));
    let body = if limits.read.is_zero() {
        read.await
    } else {
        match tokio::time::timeout(limits.read, read).await {
            Ok(body) => body,
            Err(_) => return rest_error(StatusCode::REQUEST_TIMEOUT),
        }
    };
    let Ok(body) = body else {
        return rest_error(StatusCode::PAYLOAD_TOO_LARGE);
    };
    let response = next.run(Request::from_parts(parts, Body::from(body)));
    if limits.write.is_zero() {
        response.await
    } else {
        tokio::time::timeout(limits.write, response)
            .await
            .unwrap_or_else(|_| rest_error(StatusCode::GATEWAY_TIMEOUT))
    }
}

/// Serves REST on a listener with the limits configured for the node.
pub(super) async fn serve(
    listener: tokio::net::TcpListener,
    app: Arc<app::AbciApp>,
    limits: RestLimits,
) -> io::Result<()> {
    use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
    use hyper_util::server::conn::auto::Builder;
    use hyper_util::service::TowerToHyperService;
    use tokio::sync::Semaphore;

    let slots = (limits.connections > 0).then(|| {
        Arc::new(Semaphore::new(
            limits.connections.min(Semaphore::MAX_PERMITS),
        ))
    });
    let router = api_server::rest_router(app)
        .layer(axum::middleware::from_fn_with_state(limits, limit_request));
    loop {
        let permit = if let Some(slots) = &slots {
            Some(
                Arc::clone(slots)
                    .acquire_owned()
                    .await
                    .map_err(io::Error::other)?,
            )
        } else {
            None
        };
        let (stream, addr) = listener.accept().await?;
        let service = TowerToHyperService::new(router.clone());
        tokio::spawn(async move {
            let _permit = permit;
            let mut builder = Builder::new(TokioExecutor::new());
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout((!limits.read.is_zero()).then_some(limits.read));
            let io = TokioIo::new(RestSocket {
                stream,
                read_timeout: limits.read,
                write_timeout: limits.write,
                reading: None,
                writing: None,
            });
            if let Err(error) = builder.serve_connection(io, service).await {
                tracing::debug!(%addr, %error, "REST connection closed");
            }
        });
    }
}

struct RestSocket {
    stream: TcpStream,
    read_timeout: Duration,
    write_timeout: Duration,
    reading: Option<Pin<Box<tokio::time::Sleep>>>,
    writing: Option<Pin<Box<tokio::time::Sleep>>>,
}

fn poll_with_idle_timeout<T>(
    cx: &mut Context<'_>,
    result: Poll<io::Result<T>>,
    blocked: &mut Option<Pin<Box<tokio::time::Sleep>>>,
    timeout: Duration,
) -> Poll<io::Result<T>> {
    if result.is_ready() {
        *blocked = None;
    } else if !timeout.is_zero() {
        let timer = blocked.get_or_insert_with(|| Box::pin(tokio::time::sleep(timeout)));
        if timer.as_mut().poll(cx).is_ready() {
            return Poll::Ready(Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "REST socket timed out",
            )));
        }
    }
    result
}

impl AsyncRead for RestSocket {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_read(cx, buf);
        let timeout = self.read_timeout;
        poll_with_idle_timeout(cx, result, &mut self.reading, timeout)
    }
}

impl AsyncWrite for RestSocket {
    fn poll_write(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let result = Pin::new(&mut self.stream).poll_write(cx, buf);
        let timeout = self.write_timeout;
        poll_with_idle_timeout(cx, result, &mut self.writing, timeout)
    }

    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let result = Pin::new(&mut self.stream).poll_flush(cx);
        let timeout = self.write_timeout;
        poll_with_idle_timeout(cx, result, &mut self.writing, timeout)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tower::ServiceExt as _;

    #[tokio::test]
    async fn request_middleware_enforces_the_configured_body_limit() -> anyhow::Result<()> {
        let limits = RestLimits {
            body_bytes: 8,
            ..RestLimits::default()
        };
        let router = axum::Router::new()
            .fallback(|| async { StatusCode::OK })
            .layer(axum::middleware::from_fn_with_state(limits, limit_request));

        for (body, expected) in [
            ("12345678", StatusCode::OK),
            ("123456789", StatusCode::PAYLOAD_TOO_LARGE),
        ] {
            let request = Request::builder().method("POST").body(Body::from(body))?;
            assert_eq!(router.clone().oneshot(request).await?.status(), expected);
        }
        Ok(())
    }
}
