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
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;

use app::AbciApp;
use app::query::GrpcQueryError;
use axum::body::Body;
use axum::extract::State;
use axum::http::{HeaderMap, HeaderValue, Request, Response, StatusCode};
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

#[expect(
    clippy::result_large_err,
    reason = "tonic requires Status as the transport error"
)]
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

    #[expect(
        clippy::result_large_err,
        reason = "the blocking task returns tonic's required Status"
    )]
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

async fn rest_handler(State(app): State<Arc<AbciApp>>, req: Request<Body>) -> Response<Body> {
    let method = req.method().as_str().to_owned();
    let path = req.uri().path().to_owned();
    let query = req.uri().query().unwrap_or_default().to_owned();
    let height = rest_height_header(req.headers());
    let body = axum::body::to_bytes(req.into_body(), 64 << 20)
        .await
        .unwrap_or_default();
    let out = tokio::task::spawn_blocking(move || {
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
    })
    .await
    .unwrap_or_else(|e| rest::DetailedReply {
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
    axum::Router::new().fallback(rest_handler).with_state(app)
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

/// How long a client may take to send its request headers, like the node's
/// REST listener default.
pub const HEADER_READ_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);

/// Serves `router` over HTTP/1, with upgrades, and closes a connection whose
/// request headers take longer than `header_read_timeout`. `axum::serve`
/// sets no hyper timer, so its connections have no header deadline.
pub async fn serve_http1(
    listener: tokio::net::TcpListener,
    router: axum::Router,
    header_read_timeout: std::time::Duration,
) -> std::io::Result<()> {
    use hyper_util::rt::{TokioExecutor, TokioIo, TokioTimer};
    use hyper_util::server::conn::auto::Builder;
    use hyper_util::service::TowerToHyperService;
    loop {
        let (stream, addr) = match listener.accept().await {
            Ok(accepted) => accepted,
            Err(error) => {
                // Like `axum::serve`: a failed accept, such as running out
                // of file descriptors, pauses the loop instead of ending it.
                tracing::debug!(%error, "accept failed");
                tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                continue;
            }
        };
        let service = TowerToHyperService::new(router.clone());
        tokio::spawn(async move {
            let mut builder = Builder::new(TokioExecutor::new()).http1_only();
            builder
                .http1()
                .timer(TokioTimer::new())
                .header_read_timeout(Some(header_read_timeout));
            let io = TokioIo::new(stream);
            if let Err(error) = builder.serve_connection_with_upgrades(io, service).await {
                tracing::debug!(%addr, %error, "HTTP connection closed");
            }
        });
    }
}

/// Serves the REST API on a bound listener.
pub async fn serve_rest_on(
    listener: tokio::net::TcpListener,
    app: Arc<AbciApp>,
) -> std::io::Result<()> {
    serve_http1(listener, rest_router(app), HEADER_READ_TIMEOUT).await
}

/// Serves the REST API on `addr`.
pub async fn serve_rest(addr: SocketAddr, app: Arc<AbciApp>) -> std::io::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr).await?;
    tracing::info!(%addr, "REST API listening");
    serve_rest_on(listener, app).await
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Sends the start of a request and no more, then returns how long the
    /// server took to close the connection, or `None` after `wait`.
    async fn time_to_close(
        addr: SocketAddr,
        wait: std::time::Duration,
    ) -> std::io::Result<Option<std::time::Duration>> {
        use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
        let mut stream = tokio::net::TcpStream::connect(addr).await?;
        stream.write_all(b"GET / HTTP/1.1\r\nHost: x\r\n").await?;
        let start = std::time::Instant::now();
        let mut rest = Vec::new();
        let read = tokio::time::timeout(wait, stream.read_to_end(&mut rest)).await;
        Ok(read.is_ok().then(|| start.elapsed()))
    }

    /// The REST API closes a connection whose request headers do not arrive
    /// within `HEADER_READ_TIMEOUT`, so idle clients cannot hold sockets.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn rest_api_closes_a_connection_with_slow_headers() -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let app = Arc::new(AbciApp::new(app::App::new()));
        tokio::spawn(serve_rest_on(listener, app));
        let wait = HEADER_READ_TIMEOUT + std::time::Duration::from_secs(5);
        let closed = time_to_close(addr, wait).await?;
        assert!(closed.is_some(), "connection still open after {wait:?}");
        Ok(())
    }

    /// `serve_http1` applies the header timeout it is given.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn serve_http1_applies_its_header_timeout() -> std::io::Result<()> {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let addr = listener.local_addr()?;
        let router = axum::Router::new().fallback(|| async { "ok" });
        let timeout = std::time::Duration::from_millis(300);
        tokio::spawn(serve_http1(listener, router, timeout));
        let closed = time_to_close(addr, std::time::Duration::from_secs(5)).await?;
        let elapsed = closed.unwrap_or(std::time::Duration::MAX);
        assert!(
            elapsed >= std::time::Duration::from_millis(200),
            "{elapsed:?}"
        );
        assert!(elapsed < std::time::Duration::from_secs(3), "{elapsed:?}");
        Ok(())
    }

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
