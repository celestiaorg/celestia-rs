//! gRPC query services of celestia-app v10 (`baseapp.GRPCQueryRouter`).
//!
//! Every module query service Go registers through
//! `module.Manager.RegisterServices` is a set of handlers keyed by the full
//! gRPC method path (`/cosmos.bank.v1beta1.Query/Balance`). A handler takes
//! the protobuf request bytes and a query [`Context`] (a read-only branch of
//! a committed height, see `app::query`) and returns the protobuf response
//! bytes or a [`QueryError`] that keeps the Go error's shape, so both the
//! ABCI query path and the gRPC server can render it exactly like Go.

#![expect(
    clippy::similar_names,
    reason = "Go's field names are kept, such as granter and grantee"
)]

pub mod error;
pub mod pagination;

mod auth;
mod authz;
mod bank;
mod celestia;
mod circuit_evidence;
mod distribution;
mod feegrant;
mod gov;
mod hyperlane;
mod ibc;
mod reflection;
pub mod reflection_extra;
mod reflection_table;
mod sdk_misc;
mod slashing;
mod staking;
pub mod util;

use std::collections::BTreeMap;
use std::sync::OnceLock;

use prost::{Message, Name};
use sdk::Context;

pub use error::{Code, QResult, QueryError};

/// A query handler over protobuf bytes.
pub type Handler = Box<dyn Fn(&mut Context<'_>, &[u8]) -> QResult<Vec<u8>> + Send + Sync>;

/// Handlers by full gRPC method path.
#[derive(Default)]
pub struct Router {
    routes: BTreeMap<&'static str, Handler>,
}

impl core::fmt::Debug for Router {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Router")
            .field("routes", &self.routes.keys().collect::<Vec<_>>())
            .finish()
    }
}

impl Router {
    /// Registers a handler over raw request / response bytes.
    pub fn add_raw(&mut self, path: &'static str, h: Handler) {
        self.routes.insert(path, h);
    }

    /// Registers a typed handler (`Unmarshal` → handler → `Marshal`).
    pub fn add<Req, Resp>(
        &mut self,
        path: &'static str,
        f: fn(&mut Context<'_>, Req) -> QResult<Resp>,
    ) where
        Req: Message + Name + Default + 'static,
        Resp: Message + 'static,
    {
        self.routes.insert(
            path,
            Box::new(move |ctx, data| {
                let req = decode_request::<Req>(data)?;
                Ok(f(ctx, req)?.encode_to_vec())
            }),
        );
    }

    /// The handler of `path` (`GRPCQueryRouter.Route`).
    #[must_use]
    pub fn route(&self, path: &str) -> Option<&Handler> {
        self.routes.get(path)
    }

    /// Whether any method of `service` (full name, no slashes) is
    /// registered.
    #[must_use]
    pub fn has_service(&self, service: &str) -> bool {
        let prefix = format!("/{service}/");
        self.routes.keys().any(|k| k.starts_with(&prefix))
    }

    /// All registered method paths.
    pub fn paths(&self) -> impl Iterator<Item = &'static str> + '_ {
        self.routes.keys().copied()
    }
}

/// A request decode failure as gogoproto's `Unmarshal` reports it (truncated
/// input is `io.ErrUnexpectedEOF`); other malformed input keeps prost's
/// description.
#[must_use]
pub fn decode_error(e: &prost::DecodeError) -> QueryError {
    let s = e.to_string();
    if s.contains("buffer underflow") || s.contains("invalid varint") {
        return QueryError::Decode("unexpected EOF".into());
    }
    QueryError::Decode(s)
}

/// A request's `Unmarshal`: prost decodes the struct that gogoproto's
/// generated `Unmarshal` (txdecode's port) gives, and a failure is the error
/// it returns, with Go's text: a gov proposal's ICA `MsgModuleQuerySafe`
/// stores it as `failed_reason` (#902). prost alone decodes only a type the
/// port does not know.
pub fn decode_request<Req: Message + Name + Default>(data: &[u8]) -> Result<Req, QueryError> {
    let decode = |bytes: &[u8]| Req::decode(bytes).map_err(|e| decode_error(&e));
    match txdecode::gogo_unmarshal(&Req::full_name(), data) {
        Ok(canonical) => decode(&canonical),
        Err(go) if go.starts_with("failed to retrieve the message of type") => decode(data),
        Err(go) => Err(QueryError::Decode(go)),
    }
}

/// The module query router (every service `RegisterServices` registers).
pub fn router() -> &'static Router {
    static ROUTER: OnceLock<Router> = OnceLock::new();
    ROUTER.get_or_init(|| {
        let mut r = Router::default();
        auth::register(&mut r);
        authz::register(&mut r);
        bank::register(&mut r);
        celestia::register(&mut r);
        circuit_evidence::register(&mut r);
        distribution::register(&mut r);
        feegrant::register(&mut r);
        gov::register(&mut r);
        hyperlane::register(&mut r);
        ibc::register(&mut r);
        reflection::register(&mut r);
        reflection_extra::register(&mut r);
        sdk_misc::register(&mut r);
        slashing::register(&mut r);
        staking::register(&mut r);
        r
    })
}

#[cfg(test)]
mod decode_tests {
    use super::*;

    /// gogoproto's generated `Unmarshal` error text, not prost's: a passed
    /// proposal's ICA `MsgModuleQuerySafe` stores it as `failed_reason`
    /// (fuzz-exec `ibc-upgrades` seed 96073, #902).
    #[test]
    fn request_decode_errors_are_gogoproto_s() {
        let hex = "2a5b178d66ef7014967feb5743ca13ec5fb8f567ca38277caef6151fe00f8b621653f12ec1d8f3d1ddd2\
             6c32e54043a8fc1873c33362955743602373701ee301a882d96a5d26daab64a700b85e6f650856caad1e\
             b29777008a06a274768ab9f3d9a67921";
        let data: Vec<u8> = (0..hex.len())
            .step_by(2)
            .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).unwrap())
            .collect();
        assert_eq!(data.len(), 100);
        let err =
            decode_request::<celestia_proto::cosmos::bank::v1beta1::QueryBalanceRequest>(&data)
                .unwrap_err();
        assert_eq!(err.to_string(), "unexpected EOF");
    }

    /// gogoproto keeps the low 64 bits of a 10-byte varint, in unknown and
    /// known fields, where prost fails.
    #[test]
    fn requests_decode_as_gogoproto_does() {
        use celestia_proto::cosmos::bank::v1beta1::{QueryAllBalancesRequest, QueryParamsRequest};
        const VARINT_MAX: [u8; 10] = [0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x7f];

        let unknown = [&[0x08][..], &VARINT_MAX].concat();
        decode_request::<QueryParamsRequest>(&unknown).unwrap();

        // PageRequest.limit (3) in QueryAllBalancesRequest.pagination (2).
        let known = [&[0x12, 0x0b, 0x18][..], &VARINT_MAX].concat();
        let request = decode_request::<QueryAllBalancesRequest>(&known).unwrap();
        assert_eq!(request.pagination.unwrap().limit, u64::MAX);
    }
}
