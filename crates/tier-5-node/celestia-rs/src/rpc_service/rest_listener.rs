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
    /// Deadline for request headers (also for an idle keep-alive connection
    /// to start its next request) and for the request body. Like Go's
    /// `ReadTimeout`, it does not limit the handler (zero disables it).
    pub read: Duration,
    /// Deadline for building a response, and for any single socket write
    /// that makes no progress (zero disables it).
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
    serve_router(listener, api_server::rest_router(app), limits).await
}

async fn serve_router(
    listener: tokio::net::TcpListener,
    router: axum::Router,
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
    let router = router.layer(axum::middleware::from_fn_with_state(limits, limit_request));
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
            // HTTP/1 only, like Go's REST server: hyper's header timeout covers
            // HTTP/1 alone, and an idle h2c connection would hold its slot.
            let mut builder = Builder::new(TokioExecutor::new()).http1_only();
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout((!limits.read.is_zero()).then_some(limits.read));
            let io = TokioIo::new(RestSocket {
                stream,
                write_timeout: limits.write,
                writing: None,
            });
            if let Err(error) = builder.serve_connection(io, service).await {
                tracing::debug!(%addr, %error, "REST connection closed");
            }
        });
    }
}

/// Bounds blocked writes to a client that stops reading. Reads are not
/// timed here: hyper keeps a read pending while the handler runs (to see
/// the client go away), so a socket read timer would cut off slow handlers.
/// The header timeout and `limit_request` bound the request instead.
struct RestSocket {
    stream: TcpStream,
    write_timeout: Duration,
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
        Pin::new(&mut self.stream).poll_read(cx, buf)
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

    async fn spawn_server(limits: RestLimits) -> anyhow::Result<std::net::SocketAddr> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let router = axum::Router::new().fallback(|| async {
            tokio::time::sleep(Duration::from_millis(600)).await;
            "done"
        });
        tokio::spawn(serve_router(listener, router, limits));
        Ok(addr)
    }

    async fn exchange(addr: std::net::SocketAddr, request: &[u8]) -> anyhow::Result<Vec<u8>> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut stream = TcpStream::connect(addr).await?;
        stream.write_all(request).await?;
        let mut response = Vec::new();
        let _ =
            tokio::time::timeout(Duration::from_secs(5), stream.read_to_end(&mut response)).await;
        Ok(response)
    }

    /// The read timeout bounds reading the request, like Go's
    /// `http.Server.ReadTimeout`; it must not cut off a slow handler.
    #[tokio::test]
    async fn read_timeout_does_not_cut_off_a_slow_handler() -> anyhow::Result<()> {
        let addr = spawn_server(RestLimits {
            read: Duration::from_millis(200),
            ..RestLimits::default()
        })
        .await?;
        let response = exchange(
            addr,
            b"GET / HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n",
        )
        .await?;
        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 200"), "{response:?}");
        assert!(response.ends_with("done"), "{response:?}");
        Ok(())
    }

    /// Go's REST server speaks HTTP/1 only. An h2c connection would escape
    /// the HTTP/1 header timeout and could hold a connection slot forever.
    #[tokio::test]
    async fn h2c_prior_knowledge_is_refused() -> anyhow::Result<()> {
        let addr = spawn_server(RestLimits::default()).await?;
        let mut preface = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n".to_vec();
        // An empty SETTINGS frame.
        preface.extend_from_slice(&[0, 0, 0, 4, 0, 0, 0, 0, 0]);
        let response = exchange(addr, &preface).await?;
        // An HTTP/2 server answers with its own SETTINGS frame (type 4).
        assert!(
            !(response.len() >= 9 && response[3] == 4),
            "server spoke HTTP/2: {response:?}"
        );
        Ok(())
    }
}
