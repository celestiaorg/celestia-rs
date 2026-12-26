//! ABCI `Query` (`baseapp.BaseApp.Query`): gRPC routes over committed
//! heights, `/store/<name>/{key,subspace}` with ICS-23 proofs, `/app/...`,
//! `/p2p/...` and `/custom/...`, with Go's height semantics and errors.
//!
//! A query has two phases. The first runs under the app lock and is short:
//! it routes the request, checks the height and takes a read-only view of
//! the committed version together with a pin that keeps pruning away from
//! it ([`App::prepare_query`], [`App::prepare_grpc_query`]). The second
//! runs the handler on that view without the lock. The node service's
//! `Config` and `Simulate` need the live app. Simulation branches pending
//! check state under a gas budget and refuses to queue behind a busy app.

use celestia_proto::celestia_core_proto::abci::{RequestQuery, ResponseQuery};
use celestia_proto::celestia_core_proto::tendermint::crypto::{ProofOp, ProofOps};
use grpc_query::QueryError;
use sdk::error::sdk as errs;
use sdk::{Context, ExecMode, Header, MultiStore, SdkError};

use crate::{AbciApp, App};

/// `baseapp.QueryPathBroadcastTx`.
pub const QUERY_PATH_BROADCAST_TX: &str = "/cosmos.tx.v1beta1.Service/BroadcastTx";

/// celestia-app's `appconsts.AppName` (`app.Name()`).
pub const APP_NAME: &str = "celestia-app";

/// `sdkerrors.QueryResult(err)`.
#[must_use]
pub fn query_result(e: &SdkError) -> ResponseQuery {
    ResponseQuery {
        code: e.code,
        codespace: e.codespace.to_owned(),
        log: e.log.clone(),
        ..ResponseQuery::default()
    }
}

/// A query context: a read-only branch of a committed height.
#[derive(Debug)]
pub struct QueryState {
    /// The multistore view.
    pub ms: MultiStore,
    /// Header of the query context (check-state header at `height`).
    pub header: Header,
}

impl QueryState {
    /// A `Context` over the view (`isCheckTx = true`).
    pub fn context(&mut self) -> Context<'_> {
        Context::new(&mut self.ms, self.header.clone(), ExecMode::Check)
    }
}

#[cfg(test)]
thread_local! {
    /// Called on this thread where a query starts its work (tests hold a
    /// query there to observe the app lock).
    static EXECUTION_HOOK: std::cell::RefCell<Option<Box<dyn Fn()>>> =
        const { std::cell::RefCell::new(None) };
}

/// Marks the point where a query starts the work that reads state.
#[inline]
fn at_execution() {
    #[cfg(test)]
    EXECUTION_HOOK.with(|hook| {
        if let Some(f) = hook.borrow().as_ref() {
            f();
        }
    });
}

/// Failure of a gRPC query (gRPC server path).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrpcQueryError {
    /// No handler is registered for the path.
    Unimplemented(String),
    /// The path's service is not registered at the current app version
    /// (celestia-app v9.0.8 has no fibre / valaddr / `cosmos.reflection.v1`
    /// services): Go's `unknown service`.
    UnknownService(String),
    /// `CreateQueryContext` failed (a registered SDK error).
    Context(SdkError),
    /// The handler failed.
    Handler(QueryError),
    /// A handler failed after its query context established response metadata.
    HandlerAtHeight {
        /// The error returned by the handler.
        error: QueryError,
        /// The committed query context height.
        height: i64,
    },
}

/// Whether the query service of `path` is absent at `app_version`:
/// celestia-app v9.0.8 registers no fibre / valaddr query services and no
/// `cosmos.reflection.v1` service (ADR 0004).
fn absent_at(app_version: u64, path: &str) -> bool {
    !sdk::version::Release::executing(app_version).has_fibre()
        && (path.starts_with("/celestia.fibre.v1.")
            || path.starts_with("/celestia.valaddr.v1.")
            || path.starts_with("/cosmos.reflection.v1."))
}

/// A module gRPC query prepared under the app lock by
/// [`App::detached_grpc_query`], run later without it.
pub struct DetachedGrpcQuery {
    state: QueryState,
    version: u64,
    handler: DetachedHandler,
    /// Keeps the view's version from being pruned while it is read.
    _pin: multistore::VersionPin,
}

/// A handler that reads only its query context.
#[derive(Clone, Copy)]
enum DetachedHandler {
    /// A module service of the gRPC query router.
    Module(&'static grpc_query::Handler),
    /// An app-level service that does not use the app.
    State(crate::query_services::StateHandler),
}

impl DetachedHandler {
    fn call(self, state: &mut QueryState, data: &[u8]) -> grpc_query::QResult<Vec<u8>> {
        at_execution();
        match self {
            Self::Module(handler) => {
                let mut ctx = state.context();
                handler(&mut ctx, data)
            }
            Self::State(handler) => handler(state, data),
        }
    }
}

/// Where the handler of a gRPC route runs.
enum GrpcRoute {
    /// Under the app lock: the handler needs the app.
    App(crate::query_services::AppHandler),
    /// On a detached view.
    Detached(DetachedHandler),
}

/// The handler of `path` at `app_version`, with the errors of Go's gRPC
/// query router.
fn grpc_route(app_version: u64, path: &str) -> Result<GrpcRoute, GrpcQueryError> {
    use crate::query_services::AppRoute;
    if absent_at(app_version, path) {
        let svc = path
            .trim_start_matches('/')
            .split('/')
            .next()
            .unwrap_or_default();
        return Err(GrpcQueryError::UnknownService(svc.to_owned()));
    }
    match crate::query_services::route(path) {
        Some(AppRoute::App(handler)) => Ok(GrpcRoute::App(handler)),
        Some(AppRoute::State(handler)) => Ok(GrpcRoute::Detached(DetachedHandler::State(handler))),
        None => grpc_query::router()
            .route(path)
            .map(|handler| GrpcRoute::Detached(DetachedHandler::Module(handler)))
            .ok_or_else(|| GrpcQueryError::Unimplemented(path.to_owned())),
    }
}

/// A gRPC query after its phase under the app lock
/// ([`App::prepare_grpc_query`]).
#[derive(Debug)]
pub enum PreparedGrpcQuery {
    /// Answered under the lock.
    Ready(Result<(Vec<u8>, i64), GrpcQueryError>),
    /// The handler still has to run; it does not need the lock.
    Detached(Box<DetachedGrpcQuery>),
}

impl PreparedGrpcQuery {
    /// The response; runs the handler of a detached query on `data`.
    pub fn finish(self, data: &[u8]) -> Result<(Vec<u8>, i64), GrpcQueryError> {
        match self {
            Self::Ready(result) => result,
            Self::Detached(query) => query.run(data),
        }
    }
}

/// An ABCI `Query` after its phase under the app lock
/// ([`App::prepare_query`]).
#[derive(Debug)]
pub enum PreparedQuery {
    /// Answered under the lock (`None` is Go's nil response).
    Ready(Option<ResponseQuery>),
    /// The handler still has to run; it does not need the lock.
    Detached(Box<DetachedQuery>),
}

impl PreparedQuery {
    /// The response; runs the handler of a detached query on `data` (the
    /// request's data).
    #[must_use]
    pub fn finish(self, data: &[u8]) -> Option<ResponseQuery> {
        match self {
            Self::Ready(response) => response,
            Self::Detached(query) => Some(query.run(data)),
        }
    }
}

/// An ABCI `Query` prepared under the app lock by [`App::prepare_query`],
/// run later without it.
pub struct DetachedQuery {
    version: u64,
    /// The height of the response.
    height: i64,
    work: Work,
    /// Keeps the version the query reads from being pruned meanwhile.
    _pin: Option<multistore::VersionPin>,
}

/// What a detached ABCI query runs.
enum Work {
    /// A gRPC route (`handleQueryGRPC`).
    Grpc {
        state: Box<QueryState>,
        handler: DetachedHandler,
    },
    /// `/store/<name>/{key,subspace}`.
    Store(StoreQuery),
    /// `/custom/<route>/<args...>`.
    Custom { route: String, args: Vec<String> },
}

impl std::fmt::Debug for DetachedQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DetachedQuery")
            .field("height", &self.height)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl DetachedQuery {
    /// Runs the query on `data` (the request's data); sets the thread's
    /// app version (the keepers read it) first.
    #[must_use]
    pub fn run(self, data: &[u8]) -> ResponseQuery {
        sdk::version::set_app_version(self.version);
        let height = self.height;
        match self.work {
            Work::Grpc { mut state, handler } => match handler.call(&mut state, data) {
                Ok(value) => ResponseQuery {
                    height,
                    value,
                    ..ResponseQuery::default()
                },
                // A recovered panic is reported by `BaseApp.Query`'s
                // deferred handler, without a height.
                Err(e) if e.is_panic() => query_result(&e.to_sdk()),
                Err(e) => ResponseQuery {
                    height,
                    ..query_result(&e.to_sdk())
                },
            },
            Work::Store(query) => {
                at_execution();
                match query.run(data) {
                    Ok(mut resp) => {
                        resp.height = height;
                        resp
                    }
                    Err(e) => query_result(&e),
                }
            }
            Work::Custom { route, args } => {
                at_execution();
                let args: Vec<&str> = args.iter().map(String::as_str).collect();
                match crate::query_services::custom(self.version, &route, &args, data) {
                    Ok(value) => ResponseQuery {
                        height,
                        value,
                        ..ResponseQuery::default()
                    },
                    Err(e) => ResponseQuery {
                        height,
                        ..query_result(&e)
                    },
                }
            }
        }
    }
}

/// `rootmulti.Store.Query` on one IAVL store, with the tree views it reads
/// taken under the app lock.
struct StoreQuery {
    store_name: String,
    subpath: String,
    height: i64,
    prove: bool,
    /// The store's tree (`GetStoreByName`).
    tree: Result<StoreTree, SdkError>,
}

/// The committed data a store query reads.
enum StoreTree {
    /// `/key`.
    Key {
        /// The tree at the query height; `None` when the store has no
        /// such version.
        view: Option<Result<iavl::ImmutableTree, SdkError>>,
        /// The commit info of the query height (for the store proof).
        info: Option<Result<multistore::CommitInfo, SdkError>>,
    },
    /// `/subspace`: the store's latest version.
    Subspace(Result<iavl::ImmutableTree, SdkError>),
    /// Any other subpath.
    Other,
}

impl StoreQuery {
    /// `rootmulti.Store.Query` after the store lookup.
    fn run(&self, data: &[u8]) -> Result<ResponseQuery, SdkError> {
        let res = self.iavl_query(data);
        if !self.prove || self.subpath != "/key" {
            return res;
        }
        // With a proof requested Go ignores the store's error and fails on
        // the missing proof instead.
        let mut res = res.unwrap_or_default();
        let Some(ops) = res.proof_ops.as_mut().filter(|o| !o.ops.is_empty()) else {
            return Err(store_errs::invalid_request(
                "proof is unexpectedly empty; ensure height has not been pruned",
            ));
        };
        let info = match &self.tree {
            Ok(StoreTree::Key {
                info: Some(info), ..
            }) => info.as_ref().map_err(Clone::clone)?,
            _ => return Err(store_errs::logic("no commit info")),
        };
        let op = info
            .proof_op(&self.store_name)
            .map_err(|e| store_errs::logic(e.to_string()))?;
        ops.ops.push(ProofOp {
            r#type: op.field_type,
            key: op.key,
            data: op.data,
        });
        Ok(res)
    }

    /// `iavl.Store.Query`.
    fn iavl_query(&self, data: &[u8]) -> Result<ResponseQuery, SdkError> {
        if data.is_empty() {
            return Err(store_errs::tx_decode("query cannot be zero length"));
        }
        let logic = |e: &dyn std::fmt::Display| store_errs::logic(e.to_string());
        let tree = self.tree.as_ref().map_err(Clone::clone)?;
        let mut res = ResponseQuery {
            height: self.height,
            ..ResponseQuery::default()
        };
        match tree {
            StoreTree::Key { view, .. } => {
                res.key = data.to_vec();
                let Some(view) = view else {
                    res.log = "version does not exist".into();
                    return Ok(res);
                };
                let view = view.as_ref().map_err(Clone::clone)?;
                res.value = view.get(data).map_err(|e| logic(&e))?.unwrap_or_default();
                if self.prove {
                    let proof = view
                        .get_with_proof(data)
                        .map_err(|e| logic(&e))?
                        .ok_or_else(|| store_errs::logic("no proof"))?;
                    let ops = proof
                        .ops()
                        .iter()
                        .map(|op| ProofOp {
                            r#type: ics23_proofs::PROOF_OP_IAVL_COMMITMENT.into(),
                            key: op.key().to_vec(),
                            data: op.data().to_vec(),
                        })
                        .collect();
                    res.proof_ops = Some(ProofOps { ops });
                }
            }
            StoreTree::Subspace(committed) => {
                res.key = data.to_vec();
                let end = sdk::context::prefix_end(data);
                let committed = committed.as_ref().map_err(Clone::clone)?;
                let mut pairs = Vec::new();
                for e in committed.iter(Some(data), end.as_deref()) {
                    let e = e.map_err(|e| logic(&e))?;
                    let mut pair = Vec::new();
                    encode_bytes_field(&mut pair, 1, &e.key);
                    encode_bytes_field(&mut pair, 2, &e.value);
                    encode_bytes_field(&mut pairs, 1, &pair);
                }
                res.value = pairs;
            }
            StoreTree::Other => {
                return Err(store_errs::unknown_request(format!(
                    "unexpected query path: {}",
                    self.subpath
                )));
            }
        }
        Ok(res)
    }
}

impl std::fmt::Debug for DetachedGrpcQuery {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DetachedGrpcQuery")
            .field("height", &self.state.header.height)
            .field("version", &self.version)
            .finish_non_exhaustive()
    }
}

impl DetachedGrpcQuery {
    /// The height the query reads.
    #[must_use]
    pub fn height(&self) -> i64 {
        self.state.header.height
    }

    /// Runs the handler on the view; sets the thread's app version (the
    /// keepers read it) first.
    pub fn run(mut self, data: &[u8]) -> Result<(Vec<u8>, i64), GrpcQueryError> {
        sdk::version::set_app_version(self.version);
        let h = self.state.header.height;
        self.handler
            .call(&mut self.state, data)
            .map(|v| (v, h))
            .map_err(|error| GrpcQueryError::handler_at_height(error, h))
    }
}

impl GrpcQueryError {
    /// Keeps the height only after a decoded request reaches its handler.
    pub(crate) fn handler_at_height(error: QueryError, height: i64) -> Self {
        if matches!(error, QueryError::Decode(_)) {
            Self::Handler(error)
        } else {
            Self::HandlerAtHeight { error, height }
        }
    }

    /// The header established by a successfully created query context.
    #[must_use]
    pub fn response_height(&self) -> Option<i64> {
        match self {
            Self::HandlerAtHeight { height, .. } => Some(*height),
            _ => None,
        }
    }
    /// The gRPC status (code, message) Go's gRPC server would return.
    #[must_use]
    pub fn grpc_status(&self) -> (grpc_query::Code, String) {
        match self {
            Self::Unimplemented(path) => (
                grpc_query::Code::Unimplemented,
                format!("unknown method {path}"),
            ),
            Self::UnknownService(svc) => (
                grpc_query::Code::Unimplemented,
                format!("unknown service {svc}"),
            ),
            Self::Context(e) => QueryError::Sdk(e.clone()).grpc_status(),
            Self::Handler(QueryError::Decode(message)) => (
                grpc_query::Code::Internal,
                format!("grpc: error unmarshalling request: {message}"),
            ),
            Self::Handler(e) | Self::HandlerAtHeight { error: e, .. } => e.grpc_status(),
        }
    }
}

impl App {
    /// Replaces the pruning policy of the committed stores (e.g. keep every
    /// height of an in-memory app for historical queries).
    pub fn set_pruning(&mut self, pruning: multistore::PruningOptions) {
        self.ms.root_mut().set_pruning(pruning);
    }

    /// The latest committed height (`LastBlockHeight`).
    #[must_use]
    pub fn last_block_height(&self) -> i64 {
        self.last_height
    }

    /// `CreateQueryContext(height, prove)`.
    pub fn create_query_context(&self, height: i64, prove: bool) -> Result<QueryState, SdkError> {
        if let Some(e) = self.v046_unsupported("queries") {
            return Err(e);
        }
        if height < 0 {
            return Err(errs::invalid_request(
                "cannot query with height < 0; please provide a valid height",
            ));
        }
        let last = self.ms.version();
        if last == 0 {
            return Err(errs::invalid_height(format!(
                "{APP_NAME} is not ready; please wait for first block"
            )));
        }
        if height > last {
            return Err(errs::invalid_height(
                "cannot query with height in the future; please provide a valid height",
            ));
        }
        let height = if height == 0 { last } else { height };
        if height <= 1 && prove {
            return Err(errs::invalid_request(
                "cannot query with proof when height <= 1; please provide a valid height",
            ));
        }
        let ms = self.ms.view_at(height).map_err(|_| {
            errs::invalid_request(format!(
                "failed to load state at height {height}; version mismatch on immutable IAVL tree; version does not exist. Version has either been pruned, or is for a future block height (latest height: {last})"
            ))
        })?;
        let mut header = self.check_header.clone();
        header.height = height;
        if height != last
            && let Some(ts) = self
                .ms
                .root()
                .get_commit_info(height)
                .ok()
                .and_then(|ci| ci.timestamp)
        {
            header.time = protobuf_wkt::Timestamp {
                seconds: ts.seconds,
                nanos: ts.nanos,
            };
        }
        Ok(QueryState { ms, header })
    }

    /// Runs the gRPC query `path` at `height` (0 = latest) and returns the
    /// response bytes and the height used (the gRPC server path, which
    /// never proves). Callers that share the app behind a lock use
    /// [`Self::prepare_grpc_query`] and finish without the lock.
    pub fn grpc_query(
        &mut self,
        path: &str,
        data: &[u8],
        height: i64,
    ) -> Result<(Vec<u8>, i64), GrpcQueryError> {
        self.prepare_grpc_query(path, data, height).finish(data)
    }

    /// The part of [`Self::grpc_query`] that needs the app: the route, the
    /// query context and a pin on its version. A handler that needs the
    /// app itself runs here; any other is returned to run on its detached
    /// view ([`PreparedGrpcQuery::finish`]).
    pub fn prepare_grpc_query(
        &mut self,
        path: &str,
        data: &[u8],
        height: i64,
    ) -> PreparedGrpcQuery {
        let version = self.execution_version();
        sdk::version::set_app_version(version);
        let route = match grpc_route(version, path) {
            Ok(route) => route,
            Err(e) => return PreparedGrpcQuery::Ready(Err(e)),
        };
        let mut state = match self.create_query_context(height, false) {
            Ok(state) => state,
            Err(e) => return PreparedGrpcQuery::Ready(Err(GrpcQueryError::Context(e))),
        };
        match route {
            GrpcRoute::App(handler) => {
                let h = state.header.height;
                at_execution();
                PreparedGrpcQuery::Ready(
                    handler(self, &mut state, data)
                        .map(|v| (v, h))
                        .map_err(|error| GrpcQueryError::handler_at_height(error, h)),
                )
            }
            GrpcRoute::Detached(handler) => {
                PreparedGrpcQuery::Detached(Box::new(self.detach_grpc(state, version, handler)))
            }
        }
    }

    fn detach_grpc(
        &self,
        state: QueryState,
        version: u64,
        handler: DetachedHandler,
    ) -> DetachedGrpcQuery {
        let pin = self.ms.root().pin_version(state.header.height);
        DetachedGrpcQuery {
            state,
            version,
            handler,
            _pin: pin,
        }
    }

    /// Prepares the gRPC query `path` at the latest height so it can
    /// run without the app lock: the app-version check, the query context
    /// and a pin on its version are taken here (under the lock), and
    /// [`DetachedGrpcQuery::run`] executes the handler later on a detached
    /// read-only view, so a long handler never delays block execution.
    /// Errors and results are those of [`Self::grpc_query`]. The handlers
    /// that need the app itself (`Simulate`, the node service's `Config`)
    /// are not detachable and report [`GrpcQueryError::Unimplemented`].
    pub fn detached_grpc_query(&self, path: &str) -> Result<DetachedGrpcQuery, GrpcQueryError> {
        let version = self.execution_version();
        let GrpcRoute::Detached(handler) = grpc_route(version, path)? else {
            return Err(GrpcQueryError::Unimplemented(path.to_owned()));
        };
        let state = self
            .create_query_context(0, false)
            .map_err(GrpcQueryError::Context)?;
        Ok(self.detach_grpc(state, version, handler))
    }

    /// A concrete query response for in-process consumers. An absent Go Query
    /// response is an explicit error here; transport adapters must use
    /// [`Self::query_response`] to preserve the empty envelope.
    pub fn query(&mut self, req: &RequestQuery) -> ResponseQuery {
        present(self.query_response(req))
    }

    /// `Query`, including Go's nil response for an unknown P2P filter type.
    /// This is distinct from a present, successful default `ResponseQuery`.
    /// Callers that share the app behind a lock use [`query_response`],
    /// which runs the handler without the lock.
    pub fn query_response(&mut self, req: &RequestQuery) -> Option<ResponseQuery> {
        self.prepare_query(req).finish(&req.data)
    }

    /// The part of `Query` that needs the app: routing, the height checks,
    /// and the read-only view of the committed version the handler reads
    /// (with a pin that keeps it from being pruned). A handler that needs
    /// the app itself (`Simulate`, the node service's `Config`) runs here;
    /// any other is returned to run without the lock
    /// ([`PreparedQuery::finish`]).
    pub fn prepare_query(&mut self, req: &RequestQuery) -> PreparedQuery {
        let path = split_path(&req.path);
        if path.first() == Some(&"p2p") {
            return PreparedQuery::Ready(handle_query_p2p(&path));
        }
        match self.prepare_query_present(&path, req) {
            Ok(query) => PreparedQuery::Detached(Box::new(query)),
            Err(response) => PreparedQuery::Ready(Some(*response)),
        }
    }

    /// A detached query, or the response when the query ends under the
    /// lock.
    fn prepare_query_present(
        &mut self,
        path: &[&str],
        req: &RequestQuery,
    ) -> Result<DetachedQuery, Box<ResponseQuery>> {
        let done = |response: ResponseQuery| Box::new(response);
        if let Some(e) = self.v046_unsupported("queries") {
            return Err(done(query_result(&e)));
        }
        let version = self.execution_version();
        sdk::version::set_app_version(version);
        let height = if req.height == 0 {
            self.last_height
        } else {
            req.height
        };
        if req.path == QUERY_PATH_BROADCAST_TX {
            return Err(done(query_result(&errs::invalid_request(
                "can't route a broadcast tx message",
            ))));
        }
        if let Ok(route) = grpc_route(version, &req.path) {
            return self.prepare_query_grpc(route, req, height, version);
        }
        if path.is_empty() {
            return Err(done(query_result(&errs::unknown_request(
                "no query path provided",
            ))));
        }
        match path[0] {
            "app" => Err(done(self.handle_query_app(path, req, height))),
            "store" => self.prepare_query_store(path, req, height, version),
            "custom" => self.prepare_query_custom(path, req, height, version),
            _ => Err(done(query_result(&errs::unknown_request(
                "unknown query path",
            )))),
        }
    }

    /// `handleQueryGRPC`.
    fn prepare_query_grpc(
        &mut self,
        route: GrpcRoute,
        req: &RequestQuery,
        height: i64,
        version: u64,
    ) -> Result<DetachedQuery, Box<ResponseQuery>> {
        let mut state = self
            .create_query_context(height, req.prove)
            .map_err(|e| Box::new(query_result(&e)))?;
        match route {
            GrpcRoute::App(handler) => {
                at_execution();
                Err(Box::new(match handler(self, &mut state, &req.data) {
                    Ok(value) => ResponseQuery {
                        height,
                        value,
                        ..ResponseQuery::default()
                    },
                    // A recovered panic is reported by `BaseApp.Query`'s
                    // deferred handler, without a height.
                    Err(e) if e.is_panic() => query_result(&e.to_sdk()),
                    Err(e) => ResponseQuery {
                        height,
                        ..query_result(&e.to_sdk())
                    },
                }))
            }
            GrpcRoute::Detached(handler) => Ok(DetachedQuery {
                version,
                height,
                _pin: Some(self.ms.root().pin_version(state.header.height)),
                work: Work::Grpc {
                    state: Box::new(state),
                    handler,
                },
            }),
        }
    }

    fn handle_query_app(
        &mut self,
        path: &[&str],
        req: &RequestQuery,
        height: i64,
    ) -> ResponseQuery {
        if path.len() >= 2 {
            match path[1] {
                "simulate" => {
                    // `oversizedSimulateQueryResponse`: App.Query answers
                    // before BaseApp.Query, so the error is not wrapped.
                    if let Err(e) = crate::query_services::check_simulate_tx_size(&req.data) {
                        return query_result(&e);
                    }
                    at_execution();
                    return match crate::query_services::simulate_json(self, &req.data) {
                        Ok(value) => ResponseQuery {
                            codespace: "sdk".into(),
                            height,
                            value,
                            ..ResponseQuery::default()
                        },
                        Err(e) => query_result(&e.wrap("failed to simulate tx")),
                    };
                }
                "version" => {
                    return ResponseQuery {
                        codespace: "sdk".into(),
                        height,
                        value: crate::COMPATIBILITY_VERSION.as_bytes().to_vec(),
                        ..ResponseQuery::default()
                    };
                }
                _ => {
                    return query_result(&errs::unknown_request(format!(
                        "unknown query: [{}]",
                        path.join(" ")
                    )));
                }
            }
        }
        query_result(&errs::unknown_request(
            "expected second parameter to be either 'simulate' or 'version', neither was present",
        ))
    }

    /// `/store/...`: the checks and the store lookup of
    /// `rootmulti.Store.Query`; the tree is read without the lock.
    fn prepare_query_store(
        &self,
        path: &[&str],
        req: &RequestQuery,
        height: i64,
        version: u64,
    ) -> Result<DetachedQuery, Box<ResponseQuery>> {
        let fail = |e: &SdkError| Box::new(query_result(e));
        let sub = format!("/{}", path[1..].join("/"));
        if height <= 1 && req.prove {
            return Err(fail(&errs::invalid_request(
                "cannot query with proof when height <= 1; please provide a valid height",
            )));
        }
        if sdk::version::is_v12(version)
            && !self.node.enable_subspace_queries
            && sub.ends_with("/subspace")
        {
            return Err(fail(&errs::unknown_request(
                "subspace queries are disabled; set enable-subspace-queries in app.toml",
            )));
        }
        let Some(rest) = sub.strip_prefix('/') else {
            return Err(fail(&store_errs::unknown_request(format!(
                "invalid path: {sub}"
            ))));
        };
        let (store_name, subpath) = match rest.split_once('/') {
            Some((s, sub)) => (s, format!("/{sub}")),
            None => (rest, String::new()),
        };
        match self.ms.kind(store_name) {
            Err(_) => {
                return Err(fail(&store_errs::unknown_request(format!(
                    "no such store: {store_name}"
                ))));
            }
            Ok(sdk::Kind::Transient) => {
                return Err(fail(&store_errs::unknown_request(format!(
                    "store {store_name} (type *transient.Store) doesn't support queries"
                ))));
            }
            Ok(sdk::Kind::Memory) => {
                return Err(fail(&store_errs::unknown_request(format!(
                    "store {store_name} (type *mem.Store) doesn't support queries"
                ))));
            }
            Ok(sdk::Kind::Iavl) => {}
        }
        let logic = |e: &dyn std::fmt::Display| store_errs::logic(e.to_string());
        let root = self.ms.root();
        let mut pinned = None;
        let tree = root
            .get_store(store_name)
            .map_err(|e| logic(&e))
            .map(|store| {
                let tree = store.tree();
                match subpath.as_str() {
                    "/key" => {
                        let exists = tree.version_exists(height);
                        pinned = exists.then_some(height);
                        StoreTree::Key {
                            view: exists.then(|| tree.get_immutable(height).map_err(|e| logic(&e))),
                            info: (exists && req.prove)
                                .then(|| root.get_commit_info(height).map_err(|e| logic(&e))),
                        }
                    }
                    "/subspace" => {
                        pinned = Some(tree.version());
                        StoreTree::Subspace(
                            tree.get_immutable(tree.version()).map_err(|e| logic(&e)),
                        )
                    }
                    _ => StoreTree::Other,
                }
            });
        Ok(DetachedQuery {
            version,
            height,
            _pin: pinned.map(|v| root.pin_version(v)),
            work: Work::Store(StoreQuery {
                store_name: store_name.to_owned(),
                subpath,
                height,
                prove: req.prove,
                tree,
            }),
        })
    }

    /// `/custom/...`: the route and height checks; the proof is computed
    /// from the request's data alone, without the lock.
    fn prepare_query_custom(
        &self,
        path: &[&str],
        req: &RequestQuery,
        height: i64,
        version: u64,
    ) -> Result<DetachedQuery, Box<ResponseQuery>> {
        let fail = |e: &SdkError| Box::new(query_result(e));
        if path.len() < 2 || path[1].is_empty() {
            return Err(fail(&errs::unknown_request(
                "no route for custom query specified",
            )));
        }
        if !crate::query_services::has_custom_route(path[1]) {
            return Err(fail(&errs::unknown_request(format!(
                "no custom querier found for route {}",
                path[1]
            ))));
        }
        self.create_query_context(height, req.prove)
            .map_err(|e| fail(&e))?;
        Ok(DetachedQuery {
            version,
            height,
            _pin: None,
            work: Work::Custom {
                route: path[1].to_owned(),
                args: path[2..].iter().map(|&a| a.to_owned()).collect(),
            },
        })
    }
}

/// An absent Go Query response as an explicit error.
pub(crate) fn present(response: Option<ResponseQuery>) -> ResponseQuery {
    response.unwrap_or_else(|| query_result(&errs::unknown_request("empty ABCI Query response")))
}

fn handle_query_p2p(path: &[&str]) -> Option<ResponseQuery> {
    if path.len() < 4 {
        return Some(query_result(&errs::unknown_request(
            "path should be p2p filter <addr|id> <parameter>",
        )));
    }
    if path[1] != "filter" {
        return Some(query_result(&errs::unknown_request(
            "expected second parameter to be 'filter'",
        )));
    }
    // Go leaves resp nil when neither filter branch is selected. Valid filters
    // have no configured callback and return a present successful response.
    matches!(path[2], "addr" | "id").then(ResponseQuery::default)
}

/// `cosmossdk.io/store/types` errors (codespace `store`).
mod store_errs {
    use sdk::SdkError;

    fn err(code: u32, desc: &str, msg: impl AsRef<str>) -> SdkError {
        SdkError::new("store", code, format!("{}: {desc}", msg.as_ref()))
    }

    pub fn tx_decode(msg: impl AsRef<str>) -> SdkError {
        err(3, "tx parse error", msg)
    }

    pub fn unknown_request(msg: impl AsRef<str>) -> SdkError {
        err(4, "unknown request", msg)
    }

    pub fn logic(msg: impl AsRef<str>) -> SdkError {
        err(5, "internal logic error", msg)
    }

    pub fn invalid_request(msg: impl AsRef<str>) -> SdkError {
        err(7, "invalid request", msg)
    }
}

/// `SplitABCIQueryPath`.
#[must_use]
pub fn split_path(path: &str) -> Vec<&str> {
    query_path_parts(path).collect()
}

/// Iterates the same segments when only a route prefix is needed.
pub(super) fn query_path_parts(path: &str) -> impl Iterator<Item = &str> {
    let mut parts = path.split('/').peekable();
    parts.next_if_eq(&"");
    parts
}

fn encode_bytes_field(out: &mut Vec<u8>, field: u32, bytes: &[u8]) {
    prost::encoding::encode_key(field, prost::encoding::WireType::LengthDelimited, out);
    prost::encoding::encode_varint(bytes.len() as u64, out);
    out.extend_from_slice(bytes);
}

/// The app lock was poisoned by a panic on another thread.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AppLockPoisoned;

// Simulation needs live, pending check state. Never queue simulations
// behind consensus or another simulation on the shared app mutex.
fn query_lock<'a>(
    app: &'a std::sync::Mutex<App>,
    path: &str,
) -> Result<Option<std::sync::MutexGuard<'a, App>>, AppLockPoisoned> {
    let mut parts = query_path_parts(path);
    if path == "/cosmos.tx.v1beta1.Service/Simulate"
        || (parts.next() == Some("app") && parts.next() == Some("simulate"))
    {
        return match app.try_lock() {
            Ok(guard) => Ok(Some(guard)),
            Err(std::sync::TryLockError::WouldBlock) => Ok(None),
            Err(std::sync::TryLockError::Poisoned(_)) => Err(AppLockPoisoned),
        };
    }
    app.lock().map(Some).map_err(|_| AppLockPoisoned)
}

/// ABCI `Query` on a shared app, including Go's nil response
/// ([`App::query_response`]): the lock is held only to prepare the query;
/// the handler runs without it.
pub fn query_response(
    app: &std::sync::Mutex<App>,
    req: &RequestQuery,
) -> Result<Option<ResponseQuery>, AppLockPoisoned> {
    let Some(mut app) = query_lock(app, &req.path)? else {
        return Ok(Some(query_result(&errs::invalid_request(
            "simulation busy",
        ))));
    };
    let prepared = app.prepare_query(req);
    drop(app);
    Ok(prepared.finish(&req.data))
}

/// ABCI `Query` on a shared app with a concrete response ([`App::query`]);
/// locks like [`query_response`].
pub fn query(
    app: &std::sync::Mutex<App>,
    req: &RequestQuery,
) -> Result<ResponseQuery, AppLockPoisoned> {
    query_response(app, req).map(present)
}

impl AbciApp {
    /// Runs `f` on the app under the ABCI lock (the gRPC and REST servers
    /// share the app with the ABCI connections). `None` if the lock is
    /// poisoned.
    pub fn with_app<R>(&self, f: impl FnOnce(&mut App) -> R) -> Option<R> {
        self.inner.lock().ok().map(|mut app| f(&mut app))
    }

    /// A gRPC query (the gRPC server path): celestia-core-backed services
    /// outside the lock; every other service takes it to prepare the query
    /// and runs its handler without it (see [`App::prepare_grpc_query`]).
    pub fn grpc_query(
        &self,
        path: &str,
        data: &[u8],
        height: i64,
    ) -> Result<(Vec<u8>, i64), GrpcQueryError> {
        if path.starts_with(grpc_query::reflection_extra::V2ALPHA1) {
            let chain_id = self
                .with_app(|a| a.chain_id().to_owned())
                .unwrap_or_default();
            if let Some(r) = grpc_query::reflection_extra::v2alpha1(path, data, &chain_id) {
                // No `x-cosmos-block-height`: Go serves it outside the router.
                return r.map(|b| (b, -1)).map_err(GrpcQueryError::Handler);
            }
        }
        if let Some(r) = crate::node_services::grpc_query(self, path, data, height) {
            return r;
        }
        let status = |code, msg: &str| {
            GrpcQueryError::Handler(grpc_query::QueryError::Status(code, msg.to_owned()))
        };
        let mut app = query_lock(&self.inner, path)
            .map_err(|_| status(grpc_query::Code::Internal, "app lock poisoned"))?
            .ok_or_else(|| status(grpc_query::Code::ResourceExhausted, "simulation busy"))?;
        let prepared = app.prepare_grpc_query(path, data, height);
        drop(app);
        prepared.finish(data)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subspace_queries_require_opt_in_from_v12() {
        let mut app = App::new();
        app.ms
            .set("bank", b"prefix1".to_vec(), b"value".to_vec())
            .expect("set key");
        app.ms.flush().expect("flush");
        app.last_height = app.ms.commit().expect("commit").version;
        let request = RequestQuery {
            path: "/store/bank/subspace".into(),
            data: b"prefix".to_vec(),
            ..Default::default()
        };
        app.execution_version = Some(11);
        let legacy = app.query(&request);
        assert_eq!(legacy.code, 0);
        assert!(!legacy.value.is_empty());

        app.execution_version = Some(12);
        assert_eq!(
            app.query(&request),
            query_result(&errs::unknown_request(
                "subspace queries are disabled; set enable-subspace-queries in app.toml"
            ))
        );
        let key = app.query(&RequestQuery {
            path: "/store/bank/key".into(),
            data: b"prefix1".to_vec(),
            ..Default::default()
        });
        assert_eq!(key.value, b"value");
        app.node.enable_subspace_queries = true;
        assert_eq!(app.query(&request), legacy);
    }

    /// A detached query pins its version only while it lives: pruning
    /// passes the version once the query is dropped, also when the thread
    /// holding it panics.
    #[test]
    fn detached_query_pins_its_version_until_dropped() {
        let mut app = App::new();
        app.execution_version = Some(11);
        app.set_pruning(multistore::PruningOptions::latest_only());
        let commit = |app: &mut App, i: u8| {
            app.ms.set("bank", vec![i], vec![i]).expect("set key");
            app.ms.flush().expect("flush");
            app.last_height = app.ms.commit().expect("commit").version;
        };
        let bank = "/cosmos.bank.v1beta1.Query/Params";
        for (i, panics) in [(1u8, false), (10, true)] {
            commit(&mut app, i);
            let v = app.last_height;
            let q = app.detached_grpc_query(bank).expect("prepare");
            assert_eq!(q.height(), v);
            commit(&mut app, i + 1);
            commit(&mut app, i + 2);
            assert!(
                app.ms.root().available_versions().contains(&v),
                "pinned version {v} pruned"
            );
            if panics {
                let t = std::thread::spawn(move || {
                    let _q = q;
                    panic!("handler panicked");
                });
                assert!(t.join().is_err());
            } else {
                q.run(&[]).expect("query");
            }
            commit(&mut app, i + 3);
            assert!(
                !app.ms.root().available_versions().contains(&v),
                "version {v} kept after its query was dropped (panic: {panics})"
            );
        }
    }

    /// Holds a query where it starts its work and reports whether the app
    /// lock is free there; a block is committed meanwhile when it is.
    fn lock_free_during<R: Send + 'static>(
        app: &std::sync::Arc<AbciApp>,
        run: impl FnOnce(&AbciApp) -> R + Send + 'static,
    ) -> (bool, R) {
        use std::sync::mpsc::sync_channel;
        use std::time::Duration;
        let (entered_tx, entered_rx) = sync_channel::<()>(1);
        let (release_tx, release_rx) = sync_channel::<()>(1);
        let worker = {
            let app = std::sync::Arc::clone(app);
            std::thread::spawn(move || {
                EXECUTION_HOOK.with(|hook| {
                    *hook.borrow_mut() = Some(Box::new(move || {
                        entered_tx.send(()).expect("test is waiting");
                        let _ = release_rx.recv_timeout(Duration::from_secs(60));
                    }));
                });
                run(&app)
            })
        };
        entered_rx
            .recv_timeout(Duration::from_secs(60))
            .expect("the query reaches its handler");
        let shared = app.shared();
        let free = match shared.try_lock() {
            Ok(mut a) => {
                // Block execution proceeds while the query is held.
                commit_key(&mut a, b"later");
                true
            }
            Err(_) => false,
        };
        release_tx.send(()).expect("query is held");
        (free, worker.join().expect("query thread"))
    }

    fn commit_key(app: &mut App, key: &[u8]) {
        app.ms
            .set("bank", key.to_vec(), b"value".to_vec())
            .expect("set key");
        app.ms.flush().expect("flush");
        app.last_height = app.ms.commit().expect("commit").version;
    }

    fn abci(app: &AbciApp, req: RequestQuery) -> ResponseQuery {
        use abci_server::Application as _;
        use celestia_proto::celestia_core_proto::abci::{request, response};
        match app.handle(request::Value::Query(req)) {
            response::Value::Query(r) => r,
            other => panic!("unexpected response {other:?}"),
        }
    }

    /// Read queries run their handler on a detached view: the app lock is
    /// free while they execute, blocks commit meanwhile, and the answer is
    /// the one of the height the query started at (also when that height
    /// is pruned for everything else).
    #[test]
    fn queries_execute_without_the_app_lock() {
        let mut app = App::new();
        app.execution_version = Some(11);
        app.set_pruning(multistore::PruningOptions::latest_only());
        commit_key(&mut app, b"prefix1");
        commit_key(&mut app, b"prefix2");
        let app = std::sync::Arc::new(AbciApp::new(app));
        let bank = "/cosmos.bank.v1beta1.Query/Params";
        let query = |path: &str, data: &[u8], prove: bool| RequestQuery {
            path: path.into(),
            data: data.to_vec(),
            height: 0,
            prove,
        };
        let requests = [
            query(bank, &[], false),
            query("/store/bank/key", b"prefix1", true),
            query("/store/bank/key", b"prefix1", false),
            query("/store/bank/subspace", b"prefix", false),
            query("/custom/txInclusionProof/0", b"not a block", false),
            query("/cosmos.tx.v1beta1.Service/TxEncode", &[], false),
            query("/cosmos.base.node.v1beta1.Service/Status", &[], false),
        ];
        for req in requests {
            let path = req.path.clone();
            let expected = abci(&app, req.clone());
            let (free, held) = lock_free_during(&app, move |app| abci(app, req));
            assert!(free, "ABCI query {path} ran under the app lock");
            assert_eq!(held, expected, "{path}");
            assert_ne!(
                expected.height,
                app.with_app(|a| a.last_block_height()).expect("lock"),
                "a block was committed while {path} was held"
            );
        }
        // The gRPC server path (app gRPC and REST).
        for path in [bank, "/cosmos.tx.v1beta1.Service/TxEncode"] {
            let expected = app.grpc_query(path, &[], 0).map_err(|e| e.grpc_status());
            let (free, held) = lock_free_during(&app, move |app| {
                app.grpc_query(path, &[], 0).map_err(|e| e.grpc_status())
            });
            assert!(free, "gRPC query {path} ran under the app lock");
            assert_eq!(held, expected, "{path}");
        }
        // The shared-lock entry point of the node's RPC server.
        let req = query(bank, &[], false);
        let expected = abci(&app, req.clone());
        let (free, held) = lock_free_during(&app, move |app| {
            query_response(&app.shared(), &req).expect("lock")
        });
        assert!(free, "RPC abci_query ran under the app lock");
        assert_eq!(held, Some(expected));
    }

    /// Simulation rejects a tx larger than MaxTxSize before it decodes it,
    /// with the error CheckTx gives (celestia-app PROTOCO-4182 patch).
    #[test]
    fn simulate_rejects_txs_larger_than_max_tx_size() {
        use prost::Message as _;
        let max = crate::proposal::MAX_TX_SIZE;
        let mut app = App::new();
        app.execution_version = Some(11);
        commit_key(&mut app, b"prefix1");
        let oversized = vec![0u8; max + 1];
        let expected = format!(
            "tx size {} bytes is larger than the application's configured MaxTxSize of {max} bytes: transaction size exceeds maximum allowed limit",
            max + 1
        );

        let resp = app.query(&RequestQuery {
            path: "/app/simulate".into(),
            data: oversized.clone(),
            ..Default::default()
        });
        assert_eq!(resp.code, 11_142);
        assert_eq!(resp.codespace, "app");
        assert_eq!(resp.log, expected);

        let req = celestia_proto::cosmos::tx::v1beta1::SimulateRequest {
            tx_bytes: oversized,
            ..Default::default()
        };
        let path = "/cosmos.tx.v1beta1.Service/Simulate";
        let err = app.grpc_query(path, &req.encode_to_vec(), 0).unwrap_err();
        let message = format!("{err:?}");
        assert!(
            message.contains(&format!("{expected} with gas used: '0'")),
            "{message}"
        );
    }

    /// TxDecodeAmino rejects a tx that nests amino values too deeply or is
    /// larger than MaxTxSize before it decodes it, with the errors Go gives
    /// (celestia-app PROTOCO-4131 patch). A tx with nested MsgExec that the
    /// chain accepts still decodes.
    #[test]
    fn tx_decode_amino_rejects_deep_and_large_txs() {
        use prost::Message as _;
        // The amino bytes of a MsgSend, with its type prefix, from Go.
        const MSG_SEND_HEX: &str = "a8a3619a0a2f63656c65737469613171717171717171717171717171717171717171717171717171717171717171717a6633306173122f63656c65737469613171717171717171717171717171717171717171717171717171717171717171717a6633306173";
        const MSG_EXEC_PREFIX: [u8; 4] = [0x3e, 0xc4, 0xb7, 0x4a];
        const STD_TX_PREFIX: [u8; 4] = [0x28, 0x28, 0x16, 0xa9];
        fn length_delimited(field_tag: u8, value: &[u8]) -> Vec<u8> {
            let mut out = vec![field_tag];
            prost::encoding::encode_varint(value.len() as u64, &mut out);
            out.extend_from_slice(value);
            out
        }
        let std_tx = |execs: usize| -> Vec<u8> {
            let mut msg = hex::decode(MSG_SEND_HEX).unwrap();
            for _ in 0..execs {
                let mut exec = MSG_EXEC_PREFIX.to_vec();
                exec.extend(length_delimited(0x12, &msg));
                msg = exec;
            }
            let mut tx = STD_TX_PREFIX.to_vec();
            tx.extend(length_delimited(0x0a, &msg));
            tx
        };
        let mut app = App::new();
        app.execution_version = Some(11);
        commit_key(&mut app, b"prefix1");
        let mut query = |amino_binary: Vec<u8>| {
            let req = celestia_proto::cosmos::tx::v1beta1::TxDecodeAminoRequest { amino_binary };
            app.query(&RequestQuery {
                path: "/cosmos.tx.v1beta1.Service/TxDecodeAmino".into(),
                data: req.encode_to_vec(),
                ..Default::default()
            })
        };

        let resp = query(std_tx(2000));
        // Go's query router turns a handler error without a gRPC code into
        // ErrUnknownRequest.
        assert_eq!(resp.code, 6, "{}", resp.log);
        assert_eq!(resp.codespace, "sdk");
        assert_eq!(
            resp.log,
            "amino nesting depth exceeds 16: invalid request: unknown request"
        );

        let max = crate::proposal::MAX_TX_SIZE;
        let resp = query(vec![0u8; max + 1]);
        assert_eq!(resp.code, 6, "{}", resp.log);
        assert_eq!(resp.codespace, "sdk");
        assert_eq!(
            resp.log,
            format!(
                "tx size {} bytes is larger than the application's configured MaxTxSize of {max} bytes: transaction size exceeds maximum allowed limit: unknown request",
                max + 1
            )
        );

        // The protobuf decoder rejects Any values nested deeper than 10, so 9
        // MsgExec is the deepest nesting a valid tx can have.
        for execs in [0, 1, 9] {
            let resp = query(std_tx(execs));
            assert_eq!(resp.code, 0, "{}", resp.log);
            let out =
                celestia_proto::cosmos::tx::v1beta1::TxDecodeAminoResponse::decode(&resp.value[..])
                    .unwrap();
            assert_eq!(out.amino_json.matches("cosmos-sdk/MsgExec").count(), execs);
        }
    }

    /// Both query transports reject a simulation while the check state is busy.
    #[test]
    fn simulation_does_not_queue() {
        let app = AbciApp::new(App::new());
        let _busy = app.inner.lock().unwrap();
        let grpc = "/cosmos.tx.v1beta1.Service/Simulate";
        for path in ["/app/simulate", "app/simulate", grpc] {
            let req = RequestQuery {
                path: path.into(),
                ..Default::default()
            };
            let rsp = query(&app.inner, &req).unwrap();
            assert!(rsp.log.contains("simulation busy"));
        }
        assert!(matches!(
            app.grpc_query(grpc, &[], 0),
            Err(GrpcQueryError::Handler(grpc_query::QueryError::Status(
                grpc_query::Code::ResourceExhausted,
                _
            )))
        ));
    }

    /// Simulate reads and branches the check state, which only exists on
    /// the app: it keeps the lock.
    #[test]
    fn simulate_keeps_the_app_lock() {
        let mut app = App::new();
        app.execution_version = Some(11);
        commit_key(&mut app, b"prefix1");
        let app = std::sync::Arc::new(AbciApp::new(app));
        let path = "/cosmos.tx.v1beta1.Service/Simulate";
        let data = [0x12, 0x01, 0x00];
        let (free, _) = lock_free_during(&app, move |app| app.grpc_query(path, &data, 0));
        assert!(!free);
    }

    #[test]
    fn detached_grpc_query_matches_the_locked_path() {
        let mut app = App::new();
        let fibre = "/celestia.fibre.v1.Query/Params";
        let bank = "/cosmos.bank.v1beta1.Query/Params";
        // No committed block yet: the same context error.
        app.execution_version = Some(11);
        assert_eq!(
            app.detached_grpc_query(bank).map(|_| ()).unwrap_err(),
            app.grpc_query(bank, &[], 0).unwrap_err()
        );
        app.ms
            .set("bank", b"k".to_vec(), b"v".to_vec())
            .expect("set key");
        app.ms.flush().expect("flush");
        app.last_height = app.ms.commit().expect("commit").version;
        for path in [fibre, bank] {
            let detached = app
                .detached_grpc_query(path)
                .and_then(|q| q.run(&[]))
                .map_err(|e| e.grpc_status());
            let locked = app.grpc_query(path, &[], 0).map_err(|e| e.grpc_status());
            assert_eq!(detached, locked, "{path}");
        }
        // Before the Fibre module exists: Go's `unknown service`.
        app.execution_version = Some(9);
        assert_eq!(
            app.detached_grpc_query(fibre).map(|_| ()).unwrap_err(),
            GrpcQueryError::UnknownService("celestia.fibre.v1.Query".into())
        );
        // Handlers that need the app itself are not detachable.
        app.execution_version = Some(11);
        assert!(matches!(
            app.detached_grpc_query("/cosmos.tx.v1beta1.Service/Simulate"),
            Err(GrpcQueryError::Unimplemented(_))
        ));
    }
}
