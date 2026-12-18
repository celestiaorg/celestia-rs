//! The public REST gateway (gRPC-gateway routes of every module's query
//! service): an HTTP request from any client is matched to a route, its
//! path variables, query string and JSON body become the protobuf request,
//! and the protobuf response becomes JSON.
//!
//! Input: a protobuf [`Case`]: the HTTP request, and what the query
//! backend answers. The backend is either the case's response bytes, a
//! gRPC error, or the real module query handler over an empty state (so
//! the request the gateway built is decoded and validated by the handler
//! it is meant for).
//!
//! Checked beyond "does not panic":
//! - the gateway calls the backend at most once, with a gRPC method path;
//! - the reply is a JSON value that serializes, with an HTTP status.
#![no_main]

use api_server::rest::{self, Request};
use grpc_query::Code;
use libfuzzer_sys::fuzz_target;
use prost::Message as _;
use sdk::{Context, ExecMode, Header, MultiStore};

#[derive(Clone, PartialEq, prost::Message)]
struct Case {
    /// `GET`, `POST`, ...
    #[prost(string, tag = "1")]
    method: String,
    /// Path and query string, as on the request line.
    #[prost(string, tag = "2")]
    url: String,
    /// `x-cosmos-block-height` (empty: no header).
    #[prost(string, tag = "3")]
    height: String,
    #[prost(bytes = "vec", tag = "4")]
    body: Vec<u8>,
    /// The backend's protobuf response.
    #[prost(bytes = "vec", tag = "5")]
    response: Vec<u8>,
    /// 0: answer `response`. 1: ask the module's query handler (empty
    /// state). Other: fail with this gRPC code.
    #[prost(uint32, tag = "6")]
    backend: u32,
}

fn code(n: u32) -> Code {
    match n % 6 {
        0 => Code::Unknown,
        1 => Code::InvalidArgument,
        2 => Code::NotFound,
        3 => Code::AlreadyExists,
        4 => Code::PermissionDenied,
        _ => Code::FailedPrecondition,
    }
}

fuzz_target!(|data: &[u8]| {
    let Ok(case) = Case::decode(data) else {
        return;
    };
    let (path, query) = case.url.split_once('?').unwrap_or((&case.url, ""));
    let request = Request {
        method: &case.method,
        path,
        query,
        height: (!case.height.is_empty()).then_some(case.height.as_str()),
        body: &case.body,
    };
    let mut calls = 0;
    let reply = rest::handle(&request, &mut |method, bytes, height| {
        calls += 1;
        let handler = grpc_query::router().route(method);
        // Node services (tx status, broadcast) are not module queries.
        assert!(method.starts_with('/'));
        assert!(method.matches('/').count() == 2);
        match (case.backend, handler) {
            (0, _) | (1, None) => Ok((case.response.clone(), height.max(1))),
            (1, Some(handler)) => {
                let mut store = MultiStore::new();
                let mut ctx = Context::new(&mut store, Header::default(), ExecMode::Check);
                handler(&mut ctx, bytes)
                    .map(|response| (response, height.max(1)))
                    .map_err(|e| (Code::InvalidArgument, format!("{e:?}")))
            }
            (n, _) => Err((
                code(n),
                String::from_utf8_lossy(&case.response).into_owned(),
            )),
        }
    });
    assert!(calls <= 1, "the gateway called the backend {calls} times");
    assert!(
        (200..600).contains(&reply.status),
        "status {}",
        reply.status
    );
    serde_json::to_string(&reply.body).expect("the reply is JSON");
});
