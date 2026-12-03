//! The application's gRPC query server (Go default `localhost:9090`) and
//! REST API (grpc-gateway, Go default `localhost:1317`).
//!
//! Both are thin transports over [`app::App::grpc_query`]: the gRPC server
//! accepts every method of the generated method table
//! (`celestia_proto::services`) through one raw-bytes codec, so handlers,
//! errors and height semantics are shared with the ABCI `Query` path. The
//! REST routes are derived from the methods' `google.api.http` bindings
//! ([`rest`]); no route is written by hand.

pub mod jsonpb;
pub mod rest;

/// Per-message gRPC request and response limits.
pub use grpc_transport::Limits as GrpcLimits;

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;

use app::AbciApp;
use app::query::GrpcQueryError;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
use axum::response::IntoResponse as _;
use bytes::{Buf, BufMut};
use tonic::codec::{Codec, DecodeBuf, Decoder, EncodeBuf, Encoder};
use tonic::{Code, Status};

/// `grpctypes.GRPCBlockHeightHeader`.
pub const BLOCK_HEIGHT_HEADER: &str = "x-cosmos-block-height";

/// A codec passing protobuf message bytes through unchanged.
#[derive(Debug, Clone, Copy, Default)]
pub struct RawCodec;

/// Raw bytes encoder/decoder.
#[derive(Debug, Clone, Copy, Default)]
pub struct RawCoder;

impl Encoder for RawCoder {
    type Item = Vec<u8>;
    type Error = Status;

    fn encode(&mut self, item: Vec<u8>, dst: &mut EncodeBuf<'_>) -> Result<(), Status> {
        dst.put_slice(&item);
        Ok(())
    }
}

impl Decoder for RawCoder {
    type Item = Vec<u8>;
    type Error = Status;

    fn decode(&mut self, src: &mut DecodeBuf<'_>) -> Result<Option<Vec<u8>>, Status> {
        let mut out = vec![0u8; src.remaining()];
        src.copy_to_slice(&mut out);
        Ok(Some(out))
    }
}

impl Codec for RawCodec {
    type Encode = Vec<u8>;
    type Decode = Vec<u8>;
    type Encoder = RawCoder;
    type Decoder = RawCoder;

    fn encoder(&mut self) -> RawCoder {
        RawCoder
    }

    fn decoder(&mut self) -> RawCoder {
        RawCoder
    }
}

fn code_of(c: grpc_query::Code) -> Code {
    Code::from_i32(c as i32)
}

/// Parses the `x-cosmos-block-height` value as the Go interceptor does.
pub fn parse_height(v: Option<&str>) -> Result<i64, (grpc_query::Code, String)> {
    let Some(v) = v else {
        return Ok(0);
    };
    let h: i64 = v.parse().map_err(|e: std::num::ParseIntError| {
        grpc_query::QueryError::Sdk(sdk_invalid_request(&format!(
            "Baseapp.RegisterGRPCServer: invalid height header \"{BLOCK_HEIGHT_HEADER}\": strconv.ParseInt: parsing \"{v}\": {}",
            go_parse_int_reason(&e)
        )))
        .grpc_status()
    })?;
    if h < 0 {
        return Err(grpc_query::QueryError::Sdk(sdk_invalid_request(
            "cannot query with height < 0; please provide a valid height",
        ))
        .grpc_status());
    }
    Ok(h)
}

fn go_parse_int_reason(e: &std::num::ParseIntError) -> &'static str {
    match e.kind() {
        std::num::IntErrorKind::PosOverflow | std::num::IntErrorKind::NegOverflow => {
            "value out of range"
        }
        _ => "invalid syntax",
    }
}

fn sdk_invalid_request(msg: &str) -> sdk::SdkError {
    sdk::error::sdk::invalid_request(msg)
}

/// Runs a gRPC query on the app (blocking; call from a blocking task).
pub fn grpc_call(
    app: &AbciApp,
    path: &str,
    data: &[u8],
    height: i64,
) -> Result<(Vec<u8>, i64), (grpc_query::Code, String)> {
    app.grpc_query(path, data, height)
        .map_err(|e| grpc_error_status(path, e))
}

/// Services Go's gRPC server registers that are answered outside the
/// module query router here (or not ported): an unknown method of these is
/// "unknown method", any other service is "unknown service".
const GO_ONLY_SERVICES: &[&str] = &[
    "cosmos.tx.v1beta1.Service",
    "cosmos.base.node.v1beta1.Service",
    "cosmos.base.tendermint.v1beta1.Service",
    "cosmos.base.reflection.v1beta1.ReflectionService",
    "cosmos.base.reflection.v2alpha1.ReflectionService",
    "cosmos.reflection.v1.ReflectionService",
    "celestia.core.v1.gas_estimation.GasEstimator",
    "celestia.core.v1.tx.Tx",
];

/// The status the REST gateway returns for a failed query on `path`: a
/// service absent at the app version has no gateway route either (Go's
/// `Not Implemented`), anything else as [`grpc_error_status`].
#[must_use]
pub fn rest_error_status(path: &str, e: GrpcQueryError) -> (grpc_query::Code, String) {
    match e {
        GrpcQueryError::UnknownService(_) => {
            (grpc_query::Code::Unimplemented, "Not Implemented".into())
        }
        other => grpc_error_status(path, other),
    }
}

/// The gRPC status Go's server returns for a failed query on `path`.
#[must_use]
pub fn grpc_error_status(path: &str, e: GrpcQueryError) -> (grpc_query::Code, String) {
    match e {
        GrpcQueryError::Unimplemented(_) => {
            let (svc, method) = path
                .trim_start_matches('/')
                .split_once('/')
                .unwrap_or((path, ""));
            let known = grpc_query::router().has_service(svc) || GO_ONLY_SERVICES.contains(&svc);
            let msg = if known {
                format!("unknown method {method} for service {svc}")
            } else {
                format!("unknown service {svc}")
            };
            (grpc_query::Code::Unimplemented, msg)
        }
        other => other.grpc_status(),
    }
}

#[allow(clippy::result_large_err)] // tonic requires Status as the transport error.
fn grpc_call_status(
    app: &AbciApp,
    path: &str,
    data: &[u8],
    height: i64,
) -> Result<(Vec<u8>, i64), Status> {
    app.grpc_query(path, data, height).map_err(|error| {
        let response_height = error.response_height();
        let (code, message) = grpc_error_status(path, error);
        let mut status = Status::new(code_of(code), message);
        if let Some(Ok(value)) = response_height.map(|h| h.to_string().parse()) {
            status.metadata_mut().insert(BLOCK_HEIGHT_HEADER, value);
        }
        status
    })
}

struct Unary {
    app: Arc<AbciApp>,
    path: String,
}

type BoxFut<T> = Pin<Box<dyn Future<Output = T> + Send>>;

impl tonic::server::UnaryService<Vec<u8>> for Unary {
    type Response = Vec<u8>;
    type Future = BoxFut<Result<tonic::Response<Vec<u8>>, Status>>;

    #[allow(clippy::result_large_err)] // The blocking task returns tonic's required Status.
    fn call(&mut self, request: tonic::Request<Vec<u8>>) -> Self::Future {
        let app = Arc::clone(&self.app);
        let path = self.path.clone();
        Box::pin(async move {
            let height = request
                .metadata()
                .get(BLOCK_HEIGHT_HEADER)
                .and_then(|v| v.to_str().ok().map(str::to_owned));
            let height =
                parse_height(height.as_deref()).map_err(|(c, m)| Status::new(code_of(c), m))?;
            let data = request.into_inner();
            let res =
                tokio::task::spawn_blocking(move || grpc_call_status(&app, &path, &data, height))
                    .await
                    .map_err(|e| Status::internal(e.to_string()))?;
            let (bytes, h) = res?;
            let mut resp = tonic::Response::new(bytes);
            // A negative height: a service outside the query router (no header).
            if let Some(Ok(v)) = (h >= 0).then(|| h.to_string().parse()) {
                resp.metadata_mut().insert(BLOCK_HEIGHT_HEADER, v);
            }
            Ok(resp)
        })
    }
}

async fn grpc_handler(
    State((app, limits)): State<(Arc<AbciApp>, GrpcLimits)>,
    req: Request<Body>,
) -> Response<Body> {
    let path = req.uri().path().to_owned();
    // grpc-go dispatches before reading a message. An unknown method must not
    // turn into a size error (or wait indefinitely for a request body).
    if celestia_proto::services::method(&path).is_none() {
        let (code, message) = grpc_error_status(&path, GrpcQueryError::Unimplemented(path.clone()));
        return Status::new(code_of(code), message)
            .into_http()
            .map(Body::new);
    }
    let mut grpc = limits.grpc();
    grpc_transport::query_error_trailers(
        grpc_transport::response(grpc.unary(Unary { app, path }, req).await),
        BLOCK_HEIGHT_HEADER,
    )
}

/// The gRPC router: every path is a unary query method.
pub fn grpc_router(app: Arc<AbciApp>) -> axum::Router {
    grpc_router_with_limits(app, GrpcLimits::sdk())
}

/// The app gRPC router with operator-configured per-message limits.
pub fn grpc_router_with_limits(app: Arc<AbciApp>, limits: GrpcLimits) -> axum::Router {
    grpc_reflection::router_with_limits(grpc_reflection::Profile::App, limits)
        .merge(
            axum::Router::new()
                .fallback(grpc_handler)
                .with_state((app, limits)),
        )
        .layer(axum::middleware::from_fn(protobuf_content_type))
}

// grpc-go echoes the explicit protobuf subtype, including errors and reflection.
// Tonic otherwise always emits application/grpc even for grpc+proto requests.
async fn protobuf_content_type(
    request: Request<Body>,
    next: axum::middleware::Next,
) -> Response<Body> {
    let explicit_proto = request
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .is_some_and(|value| {
            value
                .as_bytes()
                .eq_ignore_ascii_case(b"application/grpc+proto")
        });
    let mut response = next.run(request).await;
    if explicit_proto {
        response.headers_mut().insert(
            axum::http::header::CONTENT_TYPE,
            HeaderValue::from_static("application/grpc+proto"),
        );
    }
    response
}

/// The bytes of a REST response body. Strings are Go forms (`gostr`): Go's
/// gateway (gogoproto `jsonpb`) writes each invalid UTF-8 byte as `\ufffd`.
#[must_use]
pub fn body_bytes(body: &serde_json::Value) -> Vec<u8> {
    gostr::json_bytes(&body.to_string()).into_owned()
}

/// The exact stable bytes grpc-gateway writes for a REST reply.
#[must_use]
pub fn reply_body_bytes(reply: &rest::DetailedReply) -> Vec<u8> {
    let json = if reply.error {
        let code = reply.reply.body.get("code").cloned().unwrap_or_default();
        let message = reply.reply.body.get("message").cloned().unwrap_or_default();
        let details = reply.reply.body.get("details").cloned().unwrap_or_default();
        format!("{{\"code\":{code}, \"message\":{message}, \"details\":{details}}}")
    } else if let Some(message) = reply.response_type {
        jsonpb::descriptor_json(&reply.reply.body, message)
    } else {
        reply.reply.body.to_string()
    };
    gostr::json_bytes(&json).into_owned()
}

fn rest_height_header(headers: &HeaderMap) -> Option<String> {
    let heights = headers.get_all(BLOCK_HEIGHT_HEADER);
    let mut heights = heights.iter();
    match (heights.next(), heights.next()) {
        (Some(value), None) => value.to_str().ok().map(str::to_owned),
        // grpc-gateway ignores a repeated block-height header.
        _ => None,
    }
}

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

async fn rest_handler(
    State((app, limits)): State<(Arc<AbciApp>, RestLimits)>,
    req: Request<Body>,
) -> Response<Body> {
    let method = req.method().as_str().to_owned();
    let path = req.uri().path().to_owned();
    let query = req.uri().query().unwrap_or_default().to_owned();
    let height = rest_height_header(req.headers());
    let read = axum::body::to_bytes(req.into_body(), limits.body_bytes);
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
    let query_job = tokio::task::spawn_blocking(move || {
        rest::handle_with_metadata(
            &rest::Request {
                method: &method,
                path: &path,
                query: &query,
                height: height.as_deref(),
                body: &body,
            },
            &mut |p, d, h| {
                app.grpc_query(p, d, h).map_err(|e| {
                    let height = e.response_height();
                    let (code, message) = rest_error_status(p, e);
                    (code, message, height)
                })
            },
        )
    });
    let out = if limits.write.is_zero() {
        query_job.await
    } else {
        match tokio::time::timeout(limits.write, query_job).await {
            Ok(result) => result,
            Err(_) => return rest_error(StatusCode::GATEWAY_TIMEOUT),
        }
    };
    let out = out.unwrap_or_else(|e| rest::DetailedReply {
        reply: rest::Reply {
            status: 500,
            body: serde_json::json!({"code": 13, "message": e.to_string(), "details": []}),
        },
        metadata: rest::ResponseMetadata::default(),
        response_type: None,
        error: true,
    });
    let body = reply_body_bytes(&out);
    let mut resp = Response::new(Body::from(body));
    *resp.status_mut() = StatusCode::from_u16(out.reply.status).unwrap_or(StatusCode::OK);
    resp.headers_mut().insert(
        axum::http::header::CONTENT_TYPE,
        HeaderValue::from_static("application/json"),
    );
    if out.metadata.content_type {
        resp.headers_mut().insert(
            "grpc-metadata-content-type",
            HeaderValue::from_static("application/grpc+cosmos-sdk-grpc-codec"),
        );
    }
    if let Some(height) = out.metadata.height
        && let Ok(value) = height.to_string().parse()
    {
        resp.headers_mut()
            .insert("grpc-metadata-x-cosmos-block-height", value);
    }
    resp
}

/// The REST router (grpc-gateway routes derived from the descriptors).
pub fn rest_router(app: Arc<AbciApp>) -> axum::Router {
    rest_router_with_limits(app, RestLimits::default())
}

fn rest_router_with_limits(app: Arc<AbciApp>, limits: RestLimits) -> axum::Router {
    axum::Router::new()
        .fallback(rest_handler)
        .with_state((app, limits))
}

/// Serves the gRPC query server on `addr` (h2c).
pub async fn serve_grpc(addr: SocketAddr, app: Arc<AbciApp>) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "gRPC query server listening");
    serve_grpc_on(listener, app).await
}

/// Serves the gRPC query server on a bound listener.
pub async fn serve_grpc_on(
    listener: tokio::net::TcpListener,
    app: Arc<AbciApp>,
) -> std::io::Result<()> {
    axum::serve(listener, grpc_router(app)).await
}

/// Serves the REST API on a bound listener.
pub async fn serve_rest_on(
    listener: tokio::net::TcpListener,
    app: Arc<AbciApp>,
) -> std::io::Result<()> {
    serve_rest_on_with_limits(listener, app, RestLimits::default()).await
}

/// Serves REST on a listener with the limits configured for the node.
pub async fn serve_rest_on_with_limits(
    listener: tokio::net::TcpListener,
    app: Arc<AbciApp>,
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
    let router = rest_router_with_limits(app, limits);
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

/// Serves the REST API on `addr`.
pub async fn serve_rest(addr: SocketAddr, app: Arc<AbciApp>) -> io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "REST API listening");
    serve_rest_on(listener, app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rest_repeated_height_is_ignored() {
        let mut headers = HeaderMap::new();
        assert_eq!(rest_height_header(&headers), None);
        headers.append(BLOCK_HEIGHT_HEADER, HeaderValue::from_static("1"));
        assert_eq!(rest_height_header(&headers).as_deref(), Some("1"));
        headers.append(BLOCK_HEIGHT_HEADER, HeaderValue::from_static("2"));
        assert_eq!(rest_height_header(&headers), None);
    }
}
