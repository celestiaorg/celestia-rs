//! `celestia-rs start`: a single-process node running the Rust consensus
//! engine on top of the in-process Rust state machine (ADR 0003), and
//! `celestia-rs export-blocks` for the Go verifier.
//!
//! Home layout (compatible with `celestia-appd init` / `collect-gentxs`):
//!
//! | path | content |
//! |---|---|
//! | `config/genesis.json` | genesis (SDK `AppGenesis` or CometBFT `GenesisDoc`) |
//! | `config/priv_validator_key.json` | validator key (Go format) |
//! | `data/priv_validator_state.json` | last-sign state (Go format) |
//! | `data/application.rocksdb/` | app state (ADR 0002; `.redb` files with the redb backend) |
//! | `data/blockstore.rocksdb/`, `data/state.rocksdb/` | block / state stores |
//! | `data/cs.wal/wal`, `wal.000`, ... | consensus WAL (Go format; head + rotated files, 10 MB each, 1 GB in all) |
//! | `data/tx-inbox/*.tx` | raw txs submitted to the CAT mempool via CheckTx (until RPC exists) |
//!
//! Shutdown (SIGINT / SIGTERM through [`crate::ops::Shutdown`]) stops
//! consensus between steps, so the WAL, the privval state and the stores
//! are consistent; `halt-height` / `halt-time` (app.toml) stop the node
//! like Go's `checkHalt`, and a due upgrade without a handler stops
//! consensus with `data/upgrade-info.json` written (cosmovisor's trigger)
//! while RPC keeps serving, exactly like a Go node.

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use anyhow::{Context as _, anyhow};
use consensus::{ConsensusConfig, ConsensusState, Event, FileWal, SystemClock};
use ctypes::proto::abci;
use kvdb::{DbOptions, KvBackend};
use nodestore::{AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, StateStore};
use privval::{FilePv, PrivValidator, RemotePv};
use prost::Message as _;

/// App options of the embedded node (`celestia-rs start` and
/// `celestia-rs follow`, which execute blocks in-process): each bundled
/// release is activated at its upgrade height instead of halting for a
/// binary swap (ADR 0004). `celestia-rs abci` keeps Go's halt.
pub fn activate_bundled_releases(options: &mut app::AppOptions) {
    options.node.activate_bundled_upgrades = true;
}

/// The Rust app behind [`AppConn`].
pub struct AppAdapter(pub Arc<Mutex<app::App>>);

fn app_err(e: &sdk::SdkError) -> nodestore::Error {
    nodestore::Error::new(e.log.clone())
}

impl AppAdapter {
    fn app(&self) -> std::sync::MutexGuard<'_, app::App> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }
}

/// The mempool connection to the same app (CheckTx runs on its check
/// state; `QuerySequence` for the CAT mempool).
struct MempoolApp(Arc<Mutex<app::App>>);

impl mempool::AppConnMempool for MempoolApp {
    fn cache_check_tx_errors(&self) -> bool {
        true
    }

    fn check_tx(&self, req: abci::RequestCheckTx) -> Result<abci::ResponseCheckTx, String> {
        let mut app = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        app.check_tx(&req)
    }

    fn query_sequence(&self, signer: &[u8]) -> Result<u64, String> {
        let mut app = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Ok(app.query_sequence(signer).sequence)
    }
}

impl AppConn for AppAdapter {
    fn info(&mut self) -> nodestore::Result<abci::ResponseInfo> {
        Ok(self.app().info())
    }
    fn init_chain(
        &mut self,
        req: abci::RequestInitChain,
    ) -> nodestore::Result<abci::ResponseInitChain> {
        self.app().init_chain(req).map_err(|e| app_err(&e))
    }
    fn prepare_proposal(
        &mut self,
        req: abci::RequestPrepareProposal,
    ) -> nodestore::Result<abci::ResponsePrepareProposal> {
        self.app().prepare_proposal(&req).map_err(|e| app_err(&e))
    }
    fn process_proposal(
        &mut self,
        req: abci::RequestProcessProposal,
    ) -> nodestore::Result<abci::ResponseProcessProposal> {
        self.app().process_proposal(&req).map_err(|e| app_err(&e))
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> nodestore::Result<abci::ResponseFinalizeBlock> {
        self.app().finalize_block(req).map_err(|e| app_err(&e))
    }
    fn commit(&mut self) -> nodestore::Result<abci::ResponseCommit> {
        self.app().commit().map_err(|e| app_err(&e))
    }
}

/// Submits the raw tx files in `<home>/data/tx-inbox` (name order) to the
/// mempool through CheckTx and removes them (a local stand-in for RPC
/// `broadcast_tx` until the RPC server exists).
fn feed_inbox(dir: &Path, pool: &mempool::TxPool) {
    let mut files: Vec<PathBuf> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.filter_map(Result::ok)
                .map(|e| e.path())
                .filter(|p| p.extension().is_some_and(|x| x == "tx"))
                .collect()
        })
        .unwrap_or_default();
    files.sort();
    for p in files {
        let Ok(bz) = std::fs::read(&p) else { continue };
        let _ = std::fs::remove_file(&p);
        let info = mempool::TxInfo {
            from_broadcast: true,
            ..mempool::TxInfo::default()
        };
        match pool.check_tx(&bz, info) {
            Ok(r) => tracing::info!(
                file = %p.display(),
                code = r.code,
                log = %r.log,
                "CheckTx"
            ),
            Err(e) => tracing::warn!(file = %p.display(), err = %e, "mempool rejected tx"),
        }
    }
}

/// Prometheus endpoint options.
#[derive(Debug, Clone)]
pub struct MetricsOptions {
    /// Listen address (`:26660`, `127.0.0.1:26660`).
    pub laddr: String,
    /// Metric namespace (`cometbft`).
    pub namespace: String,
}

/// Parse a bridge listener supplied as a TCP socket or a libp2p multiaddress.
#[cfg(feature = "bridge-p2p")]
pub fn parse_bridge_listener(value: &str) -> anyhow::Result<libp2p::Multiaddr> {
    if let Ok(addr) = value.parse::<std::net::SocketAddr>() {
        return Ok(bridge_tcp_address(addr));
    }
    Ok(value.parse()?)
}

#[cfg(feature = "bridge-p2p")]
fn bridge_tcp_address(addr: std::net::SocketAddr) -> libp2p::Multiaddr {
    libp2p::Multiaddr::from(addr.ip()).with(libp2p::multiaddr::Protocol::Tcp(addr.port()))
}

/// Options of `celestia-rs start`.
#[derive(Debug, Clone)]
pub struct StartOptions {
    /// Experimental libp2p bridge listener.
    #[cfg(feature = "bridge-p2p")]
    pub bridge_p2p_listen: Option<std::net::SocketAddr>,
    /// Explicit DA listener multiaddresses, in addition to the optional TCP socket.
    #[cfg(feature = "bridge-p2p")]
    pub bridge_listeners: Vec<libp2p::Multiaddr>,
    /// Operator bootstrap overrides for the opt-in DA network.
    #[cfg(feature = "bridge-p2p")]
    pub bridge_bootstrap: Vec<libp2p::Multiaddr>,
    /// DA addresses reachable behind an operator's NAT.
    #[cfg(feature = "bridge-p2p")]
    pub bridge_announce: Vec<libp2p::Multiaddr>,
    /// Exact listener addresses to omit from DA advertisements.
    #[cfg(feature = "bridge-p2p")]
    pub bridge_no_announce: Vec<libp2p::Multiaddr>,
    /// Explicit listener for the experimental read-only DA bridge.
    #[cfg(feature = "bridge")]
    pub bridge_rpc_listen: Option<std::net::SocketAddr>,
    /// Preserve verified DA data older than the normal retention window.
    #[cfg(feature = "bridge")]
    pub bridge_archival: bool,
    /// DA retention in hours when archival mode is disabled.
    #[cfg(feature = "bridge")]
    pub bridge_retention_hours: Option<u64>,
    /// Keyring account explicitly assigned to DA blob submission.
    #[cfg(feature = "bridge")]
    pub bridge_signer: Option<String>,
    /// Additional local keyring accounts explicitly authorized for DA writes.
    #[cfg(feature = "bridge")]
    pub bridge_additional_signers: Vec<String>,
    /// Node home.
    pub home: PathBuf,
    /// Stop after committing this height (0 = run forever); unlike Go's
    /// `halt-height` ([`app::NodeOptions::halt_height`]) the block at this
    /// height is committed.
    pub stop_height: i64,
    /// Consensus config overrides.
    pub config: ConsensusConfig,
    /// `[mempool]` CAT pool and reactor settings.
    pub mempool: mempool::MempoolConfig,
    /// P2P (None: no networking, a lone validator).
    pub p2p: Option<crate::net::P2pOptions>,
    /// CometBFT `priv_validator_laddr`. Empty uses the local file signer.
    pub priv_validator_laddr: String,
    /// SecretConnection public keys a TCP remote signer may use. Empty
    /// allows any key that serves the validator's consensus key, as in Go.
    pub priv_validator_signer_keys: Vec<[u8; 32]>,
    /// `block_sync`: catch up from peers before consensus (Go default).
    pub block_sync: bool,
    /// `[storage] discard_abci_responses`: retain only the last response.
    pub discard_abci_responses: bool,
    /// `[statesync]` (fresh nodes only).
    pub state_sync: Option<crate::sync::StateSyncOptions>,
    /// App state options (pruning, caches, snapshots, block retention,
    /// halt height / time).
    pub app: app::AppOptions,
    /// `minimum-gas-prices` (utia) for CheckTx.
    pub min_gas_price: Option<math::LegacyDec>,
    /// Prometheus endpoint.
    pub metrics: Option<MetricsOptions>,
    /// The embedded Fibre server (`[fibre]`, `--fibre`); `None` is off.
    /// Validated by [`crate::fibre::options`].
    pub fibre: Option<fibre_server::ServerConfig>,
    /// Shutdown requests (signals, tests).
    pub shutdown: crate::ops::Shutdown,
}

impl StartOptions {
    /// A node without networking.
    #[must_use]
    pub fn new(home: PathBuf, stop_height: i64, config: ConsensusConfig) -> Self {
        Self {
            home,
            stop_height,
            #[cfg(feature = "bridge")]
            bridge_rpc_listen: None,
            #[cfg(feature = "bridge")]
            bridge_archival: false,
            #[cfg(feature = "bridge")]
            bridge_retention_hours: None,
            #[cfg(feature = "bridge")]
            bridge_signer: None,
            #[cfg(feature = "bridge")]
            bridge_additional_signers: Vec::new(),
            #[cfg(feature = "bridge-p2p")]
            bridge_p2p_listen: None,
            #[cfg(feature = "bridge-p2p")]
            bridge_listeners: Vec::new(),
            #[cfg(feature = "bridge-p2p")]
            bridge_bootstrap: Vec::new(),
            #[cfg(feature = "bridge-p2p")]
            bridge_announce: Vec::new(),
            #[cfg(feature = "bridge-p2p")]
            bridge_no_announce: Vec::new(),
            config,
            mempool: mempool::MempoolConfig::celestia_app(),
            p2p: None,
            priv_validator_laddr: String::new(),
            priv_validator_signer_keys: Vec::new(),
            block_sync: true,
            discard_abci_responses: false,
            state_sync: None,
            app: app::AppOptions::default(),
            min_gas_price: None,
            metrics: None,
            fibre: None,
            shutdown: crate::ops::Shutdown::new(),
        }
    }

    /// The WAL head file, `data/cs.wal/wal` (Go's default `wal_file`);
    /// rotated files sit next to it as `wal.000`, `wal.001`, ...
    #[must_use]
    pub fn wal_file(&self) -> PathBuf {
        self.home.join("data").join("cs.wal").join("wal")
    }
}

/// Testing only: overrides of the WAL group's head (default 10 MB) and total
/// (default 1 GB) size limits, in bytes, so a devnet rotates within
/// minutes. Go has no such settings; production nodes must not set them.
pub const WAL_HEAD_SIZE_LIMIT_ENV: &str = "CELESTIA_RS_TEST_WAL_HEAD_SIZE_LIMIT";
/// See [`WAL_HEAD_SIZE_LIMIT_ENV`].
pub const WAL_TOTAL_SIZE_LIMIT_ENV: &str = "CELESTIA_RS_TEST_WAL_TOTAL_SIZE_LIMIT";
/// Testing only: the group check interval in milliseconds (default 5000).
pub const WAL_CHECK_INTERVAL_MS_ENV: &str = "CELESTIA_RS_TEST_WAL_CHECK_INTERVAL_MS";

/// Go's WAL group options, with the testing overrides applied.
fn wal_options() -> anyhow::Result<consensus::GroupOptions> {
    let mut o = consensus::GroupOptions::default();
    for (var, field) in [
        (WAL_HEAD_SIZE_LIMIT_ENV, &mut o.head_size_limit),
        (WAL_TOTAL_SIZE_LIMIT_ENV, &mut o.total_size_limit),
    ] {
        if let Ok(v) = std::env::var(var) {
            *field = v
                .parse()
                .with_context(|| format!("{var}={v}: not a byte count"))?;
            tracing::warn!(
                var,
                bytes = *field,
                "testing override of the WAL group size limit"
            );
        }
    }
    if let Ok(v) = std::env::var(WAL_CHECK_INTERVAL_MS_ENV) {
        let ms: u64 = v
            .parse()
            .with_context(|| format!("{WAL_CHECK_INTERVAL_MS_ENV}={v}: not milliseconds"))?;
        tracing::warn!(ms, "testing override of the WAL group check interval");
        o.group_check_duration = std::time::Duration::from_millis(ms.max(1));
    }
    Ok(o)
}

/// Whether consensus messages are gossiped over P2P (the consensus and
/// block propagation reactors are wired), so every node hands over from
/// block sync to consensus once caught up, as in Go.
pub const CONSENSUS_GOSSIP: bool = true;

/// Opens node database `name` in `data` on the default backend (ADR 0002)
/// with a 64 MiB cache: block and state store reads are mostly recent.
pub(crate) fn open_db(data: &Path, name: &str) -> anyhow::Result<Arc<dyn KvBackend>> {
    let options = DbOptions {
        cache_size: 64 << 20,
        ..DbOptions::default()
    };
    let db = kvdb::open_backend(data, name, &options)
        .map_err(|e| anyhow!("open {name} in {}: {e}", data.display()))?;
    crate::memstats::register_db(name, &db);
    Ok(db)
}

/// Keeps this node's databases open until their write buffers are flushed
/// on exit. A process-wide guard could hold another node's database lock
/// past that node's shutdown.
#[derive(Default)]
struct FlushDatabasesOnExit(Vec<Arc<dyn KvBackend>>);

impl FlushDatabasesOnExit {
    fn open(&mut self, data: &Path, name: &str) -> anyhow::Result<Arc<dyn KvBackend>> {
        let db = open_db(data, name)?;
        self.0.push(db.clone());
        Ok(db)
    }
}

impl Drop for FlushDatabasesOnExit {
    fn drop(&mut self) {
        for db in &self.0 {
            if let Err(e) = db.flush() {
                tracing::warn!(error = %e, "flushing a database at shutdown");
            }
        }
    }
}

/// Loads the genesis document of a home directory.
pub fn load_genesis(home: &Path) -> anyhow::Result<GenesisDoc> {
    let path = home.join("config").join("genesis.json");
    let bz = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    GenesisDoc::from_json(&bz, consensus::ticker::system_now())
        .map_err(|e| anyhow!("genesis {}: {e}", path.display()))
}

/// Include the local genesis identity when bootstrapping an app outside the full node.
pub fn apply_local_genesis(home: &Path, opts: &mut app::AppOptions) -> anyhow::Result<()> {
    if home.join("config/genesis.json").try_exists()? {
        let genesis = load_genesis(home)?;
        if opts
            .chain_id
            .as_ref()
            .is_some_and(|id| *id != genesis.chain_id)
        {
            anyhow::bail!("local genesis is for a different chain");
        }
        opts.chain_id = Some(genesis.chain_id);
        opts.genesis_app_version = Some(genesis.consensus_params.version.app);
    }
    Ok(())
}

/// Opens the block and state stores of a home directory.
pub fn open_stores(home: &Path) -> anyhow::Result<(BlockStore, StateStore)> {
    open_stores_with(home, open_db)
}

fn open_stores_with(
    home: &Path,
    mut open: impl FnMut(&Path, &str) -> anyhow::Result<Arc<dyn KvBackend>>,
) -> anyhow::Result<(BlockStore, StateStore)> {
    let data = home.join("data");
    let bs =
        BlockStore::new(open(&data, "blockstore")?).map_err(|e| anyhow!("block store: {e}"))?;
    let ss = StateStore::new(open(&data, "state")?);
    Ok((bs, ss))
}

/// The consensus signer, and (with Fibre enabled) a separate raw-bytes
/// signer for the Fibre server over the same key.
type Signers = (
    Box<dyn PrivValidator>,
    Option<Arc<crate::fibre::NodeSigner>>,
);

fn validator_signer(opts: &StartOptions, chain_id: &str) -> anyhow::Result<Signers> {
    if !opts.priv_validator_laddr.is_empty() {
        let signer = RemotePv::listen_allowing(
            &opts.priv_validator_laddr,
            chain_id,
            crate::net::node_key(&opts.home)?,
            opts.priv_validator_signer_keys.clone(),
        )
        .with_context(|| format!("priv_validator_laddr {}", opts.priv_validator_laddr))?;
        let fibre = opts
            .fibre
            .as_ref()
            .map(|_| Arc::new(crate::fibre::NodeSigner::Remote(signer.raw_bytes_signer())));
        return Ok((Box::new(signer), fibre));
    }
    let key_path = opts.home.join("config/priv_validator_key.json");
    let state_path = opts.home.join("data/priv_validator_state.json");
    // Init creates the pristine signing state. Losing it does not make an
    // existing key safe to sign.
    let pv = FilePv::load(&key_path, &state_path)
        .map_err(|e| anyhow!("privval: {e}; refusing to reset signing state"))?;
    let fibre = match &opts.fibre {
        Some(_) => Some(Arc::new(crate::fibre::NodeSigner::from_key_file(
            &key_path,
        )?)),
        None => None,
    };
    Ok((Box::new(pv), fibre))
}

/// How long [`start`] waits for the node's tokio tasks (RPC servers, P2P
/// connections, metrics) to finish after the node stopped.
const RUNTIME_SHUTDOWN: std::time::Duration = std::time::Duration::from_secs(30);

/// `celestia-rs start`. Returns only after every tokio task the node started
/// has finished and the app and its databases are dropped, so the process
/// can exit without a thread still using RocksDB (#787).
pub fn start(opts: &StartOptions) -> anyhow::Result<()> {
    // The node's own runtime: shutting it down below drops every task that
    // holds the app or a store (`Rpc`, the P2P switch, metrics). Tasks on a
    // caller's runtime would outlive this function.
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let res = {
        let _guard = rt.enter();
        run_node(opts)
    };
    rt.shutdown_timeout(RUNTIME_SHUTDOWN);
    res
}

#[expect(
    clippy::too_many_lines,
    reason = "node startup is one ordered sequence like Go's NewNode and OnStart"
)]
fn run_node(opts: &StartOptions) -> anyhow::Result<()> {
    crate::version::register_build_info();
    let home = &opts.home;
    let genesis = load_genesis(home)?;
    // Like Go's node: wait for the genesis time.
    let now = consensus::ticker::system_now();
    if genesis.genesis_time > now {
        let wait = nodestore::state::sub_times(genesis.genesis_time, now);
        tracing::info!(seconds = wait / 1_000_000_000, "waiting for genesis time");
        if opts.shutdown.sleep(std::time::Duration::from_nanos(
            u64::try_from(wait).unwrap_or(0),
        )) {
            return Ok(());
        }
    }
    let mut app_opts = opts.app.clone();
    app_opts.chain_id = Some(genesis.chain_id.clone());
    app_opts.genesis_app_version = Some(genesis.consensus_params.version.app);
    app_opts.node.home = Some(home.clone());
    let mut app =
        app::App::open_with(home, app_opts).map_err(|e| anyhow!("open app state: {}", e.log))?;
    app.set_node_min_gas_price(opts.min_gas_price.clone());
    let mut flush_on_exit = FlushDatabasesOnExit::default();
    if let Some(db) = app.multistore().root().backend() {
        crate::memstats::register_db("application", db);
        flush_on_exit.0.push(db.clone());
    }
    {
        let nc = app.multistore().root().node_cache().clone();
        #[expect(
            clippy::cast_precision_loss,
            reason = "node cache size is a metrics gauge, f64 precision is enough"
        )]
        crate::memstats::register_gauge("iavl_node_cache_nodes", move || nc.stats().len as f64);
    }
    let (bs, mut ss) = open_stores_with(home, |data, name| flush_on_exit.open(data, name))?;
    ss.discard_abci_responses = opts.discard_abci_responses;
    let state = ss
        .load_from_db_or_genesis(&genesis)
        .map_err(|e| anyhow!("load state: {e}"))?;
    let inbox = home.join("data").join("tx-inbox");
    std::fs::create_dir_all(&inbox)?;
    let app = Arc::new(Mutex::new(app));
    let pool = Arc::new(
        mempool::TxPool::new(
            opts.mempool.clone(),
            Arc::new(MempoolApp(app.clone())),
            state.last_block_height,
        )
        .with_pre_check(nodestore::execution::tx_pre_check(&state))
        .with_post_check(nodestore::execution::tx_post_check(&state)),
    );
    // The pool owns the app connection. A weak reference lets the app read
    // signer sequences without keeping the node alive after shutdown.
    let pending_pool = Arc::downgrade(&pool);
    app.lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .set_pending_sequencer(move |signer| {
            pending_pool.upgrade()?.highest_pending_sequence(signer)
        });
    let evidence_db = flush_on_exit.open(&home.join("data"), "evidence")?;
    let evpool = crate::sync::evidence_pool_with_db(evidence_db, &ss, &bs, &state)?;
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(AppAdapter(app.clone())),
        pool.clone(),
        evpool.executor_handle(),
    );
    let (pv, fibre_signer) = validator_signer(opts, &genesis.chain_id)?;
    let pub_key = pv.pub_key().context("get validator public key")?;
    let local_addr = pub_key.address();
    // RPC (ADR 0003 `rpc`): JSON-RPC/WebSocket, celestia-core gRPC, the
    // app's gRPC (+BlockAPI) and REST servers, indexers and the event bus.
    let mut rpc = crate::rpc_service::Rpc::new(crate::rpc_service::RpcInputs {
        home,
        genesis: &genesis,
        block_store: bs.clone(),
        state_store: ss.clone(),
        app: app.clone(),
        mempool: pool.clone(),
        evidence: evpool.clone(),
        pub_key,
        app_version: state.consensus_params.version.app,
    })?;
    exec.set_event_sink(rpc.publisher.clone());
    #[cfg(feature = "bridge-p2p")]
    let bridge_listeners: Vec<_> = opts
        .bridge_p2p_listen
        .into_iter()
        .map(bridge_tcp_address)
        .chain(opts.bridge_listeners.iter().cloned())
        .collect();
    #[cfg(feature = "bridge")]
    let bridge_index = {
        let enabled = opts.bridge_rpc_listen.is_some();
        #[cfg(feature = "bridge-p2p")]
        let enabled = enabled || !bridge_listeners.is_empty();
        enabled
            .then(|| {
                crate::bridge::index::Indexer::start(
                    home,
                    &genesis.chain_id,
                    bs.clone(),
                    ss.clone(),
                    opts.bridge_archival,
                    opts.bridge_retention_hours,
                )
            })
            .transpose()?
    };
    #[cfg(feature = "bridge")]
    if let Some(index) = &bridge_index {
        exec.set_prune_limit(index.prune_limit());
    }
    rpc.spawn()?;
    // Go: a fresh node with state sync enabled skips the handshake; the
    // state comes from the snapshot.
    let state_sync_mode = opts.state_sync.is_some() && state.last_block_height == 0;
    if opts.state_sync.is_some() && !state_sync_mode {
        tracing::info!("found local state with non-zero height, skipping state sync");
    }
    let mut state = if state_sync_mode {
        state
    } else {
        let mut hs = Handshaker::new(
            ss.clone(),
            state,
            bs.clone(),
            &genesis,
            consensus::ticker::system_now(),
        );
        let state = hs
            .handshake(&mut exec)
            .map_err(|e| anyhow!("handshake: {e}"))?;
        tracing::info!(
            height = state.last_block_height,
            app_hash = %hex::encode_upper(&state.app_hash),
            replayed = hs.n_blocks(),
            "handshake complete"
        );
        exec.load_block_limits()
            .map_err(|e| anyhow!("Info for the block limits: {e}"))?;
        state
    };
    if opts.stop_height > 0 && state.last_block_height >= opts.stop_height {
        tracing::info!(height = state.last_block_height, "stop height reached");
        return Ok(());
    }
    let metrics = match &opts.metrics {
        Some(m) => Some(start_metrics(m, &genesis.chain_id, &pool)?),
        None => None,
    };
    // The embedded Fibre server: its own thread and runtime, supervised;
    // stopped (drained) on shutdown and when this function returns.
    let _fibre = match (&opts.fibre, fibre_signer) {
        (Some(cfg), Some(signer)) => {
            let state = Arc::new(crate::fibre::NodeChainState::new(
                &genesis.chain_id,
                app.clone(),
                bs.clone(),
                ss.clone(),
                rpc.env.clone(),
            ));
            let validator = sdk::address::to_bech32(sdk::address::VALCONS_PREFIX, &local_addr);
            let fatal: crate::fibre::FatalCheck = {
                let signer = Arc::clone(&signer);
                Arc::new(move || signer.disabled())
            };
            optional_fibre(crate::fibre::Supervisor::start(
                cfg.clone(),
                state,
                signer,
                validator,
                fatal,
            ))
            .inspect(|fibre| {
                if let Some(m) = &metrics {
                    let slot = fibre.metrics();
                    m.append_section(move |labels| {
                        slot.lock()
                            .unwrap_or_else(std::sync::PoisonError::into_inner)
                            .as_ref()
                            .map(|s| s.render(labels))
                            .unwrap_or_default()
                    });
                }
                let stop = fibre.stop_token();
                opts.shutdown.on_trigger(move || stop.cancel());
            })
        }
        _ => None,
    };
    #[cfg(feature = "bridge-p2p")]
    let bridge_peer = bridge_index
        .as_ref()
        .filter(|_| !bridge_listeners.is_empty())
        .map(|index| {
            crate::bridge::peer::start(
                bridge_listeners,
                home,
                &genesis.chain_id,
                crate::bridge::peer::Serving::new(index.store.clone(), metrics.clone()),
                &opts.bridge_bootstrap,
                opts.bridge_announce.clone(),
                opts.bridge_no_announce.clone(),
            )
        })
        .transpose()?;
    #[cfg(feature = "bridge")]
    let _bridge = opts
        .bridge_rpc_listen
        .zip(bridge_index.as_ref())
        .map(|(addr, index)| {
            let names = opts
                .bridge_signer
                .iter()
                .chain(&opts.bridge_additional_signers);
            let wallet = crate::bridge::submit::Accounts::open(names, |name| {
                let wallet = crate::bridge::submit::Wallet::open(
                    home,
                    name,
                    &rpc.settings.rpc.laddr,
                    app::AbciApp::from_shared(app.clone()),
                    &genesis.chain_id,
                    ss.clone(),
                )?;
                Ok((wallet.address(), wallet))
            })?;
            crate::bridge::Server::start(
                addr,
                home,
                index.store.clone(),
                app::AbciApp::from_shared(app.clone()),
                #[cfg(feature = "da-fibre")]
                (&rpc.settings.app_grpc, &genesis.chain_id),
                #[cfg(feature = "bridge-p2p")]
                bridge_peer.as_ref().map(|(_, control)| control.clone()),
                wallet,
            )
        })
        .transpose()?;
    // The consensus state machine and its reactors exist from the start
    // (Go's `NewState` + `NewReactor`); block sync executes blocks through
    // the same block executor and then hands over (`SwitchToConsensus`).
    let wal_file = opts.wal_file();
    let wal = FileWal::open_with(&wal_file, consensus::ticker::system_now(), wal_options()?)
        .map_err(|e| anyhow!("wal {}: {e}", wal_file.display()))?;
    // Set at shutdown: ends a delayed precommit wait without signing.
    let cs_stopping = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut cs = ConsensusState::new(
        opts.config.clone(),
        state.clone(),
        exec,
        Box::new(wal),
        Box::new(SystemClock::with_stop(cs_stopping.clone())),
        Some(pv),
    )
    .map_err(|e| anyhow!("consensus: {e}"))?;
    let only_validator_is_us =
        state.validators.size() == 1 && state.validators.has_address(&local_addr);
    let wait_sync =
        opts.p2p.is_some() && (state_sync_mode || (opts.block_sync && !only_validator_is_us));
    let self_id = crate::net::node_key(home)?.id();
    let creactors = consensus_reactors(&mut cs, &bs, &pool, wait_sync, self_id);
    let _ = rpc.shared.consensus.set(creactors.reactor.clone());
    let _ = rpc.shared.propagation.set(creactors.propagation.clone());
    let net = match &opts.p2p {
        None => None,
        Some(p2p_opts) => Some(start_network(
            home,
            &genesis.chain_id,
            p2p_opts,
            &state,
            &bs,
            &ss,
            &evpool,
            &app,
            &pool,
            &local_addr,
            &creactors,
            !state_sync_mode && opts.block_sync && !only_validator_is_us,
        )?),
    };
    if let Some((sw, _)) = &net {
        let _ = rpc.shared.switch.set(sw.clone());
        if let Some(m) = &metrics {
            let sw = sw.clone();
            #[expect(
                clippy::cast_precision_loss,
                reason = "peer count is a metrics gauge, f64 precision is enough"
            )]
            m.probe("p2p_peers", move || sw.peers().len() as f64);
        }
    }
    {
        // Shutdown: stop consensus between steps (Go `OnStop`).
        let stop = creactors.stop.clone();
        opts.shutdown.on_trigger(move || {
            cs_stopping.store(true, std::sync::atomic::Ordering::SeqCst);
            let _ = stop.send(consensus::service::Input::Stop);
        });
    }
    let result = (|| {
        let mut state_synced = false;
        let mut blocks_synced = 0;
        if let (true, Some((_, reactors)), Some(ss_opts)) =
            (state_sync_mode, &net, &opts.state_sync)
        {
            let Some(synced) = crate::sync::state_sync(
                &reactors.statesync,
                ss_opts,
                &state,
                &ss,
                &bs,
                &opts.shutdown,
            )?
            else {
                return Ok(None);
            };
            state = synced;
            state_synced = true;
            // The app had no state to answer from before the snapshot. Block
            // sync can hand over to consensus without applying a block.
            if let Err(e) = cs.block_exec.load_block_limits() {
                tracing::error!(error = %e, "failed to set the mempool block limits after state sync");
            }
        }
        if let Some((_, reactors)) = &net
            && ((opts.block_sync && !only_validator_is_us) || state_synced)
        {
            let is_validator = state.validators.has_address(&local_addr);
            let out = crate::sync::block_sync(
                &reactors.blocksync,
                state.clone(),
                &mut cs.block_exec,
                state_synced,
                CONSENSUS_GOSSIP || is_validator,
                opts.stop_height,
                &opts.shutdown,
            )?;
            state = out.state;
            blocks_synced = out.blocks_synced;
            tracing::info!(
                height = state.last_block_height,
                blocks_synced = out.blocks_synced,
                reason = ?out.reason,
                "block sync finished"
            );
            if out.reason == blocksync::SwitchToConsensus::Stopped {
                return Ok(None);
            }
        }
        Ok::<Option<bool>, anyhow::Error>(Some(state_synced || blocks_synced > 0))
    })();
    let stop = |net: &Option<(p2p::Switch, crate::sync::SyncReactors)>| {
        if let Some((sw, _)) = net {
            sw.stop();
        }
    };
    let skip_wal = match result {
        Ok(None) => {
            tracing::info!(height = state.last_block_height, "sync stopped");
            stop(&net);
            return Ok(());
        }
        Ok(Some(synced)) => synced,
        Err(e) => {
            stop(&net);
            return planned_stop(&format!("{e:#}"), &opts.shutdown);
        }
    };
    if opts.shutdown.is_triggered() {
        stop(&net);
        return Ok(());
    }
    let started = if wait_sync {
        // `SwitchToConsensus`.
        cs.switch_to_consensus(state, skip_wal).map(|()| {
            creactors.reactor.set_wait_sync(false);
            propagation::Propagator::start_processing(&*creactors.propagation);
            creactors
                .reactor
                .set_snapshot(consensus::service::snapshot_of(&cs));
            creactors.reactor.broadcast_current_round_step();
        })
    } else {
        cs.start()
    };
    if let Err(e) = started {
        stop(&net);
        return Err(anyhow!("consensus start: {e}"));
    }
    rpc.shared.update_round_state(cs.round_state());
    let local = (!local_addr.is_empty()).then(|| local_addr.clone());
    let res = run(
        &mut cs,
        &creactors,
        &pool,
        &inbox,
        opts.stop_height,
        &rpc,
        metrics.clone(),
        local,
        &bs,
    );
    stop(&net);
    match res {
        Ok(()) => Ok(()),
        Err(e) => planned_stop(&format!("{e:#}"), &opts.shutdown),
    }
}

/// Go stops consensus on a FinalizeBlock error ("CONSENSUS FAILURE"). Two
/// such errors are planned: `halt-height` / `halt-time` (the node exits
/// cleanly here) and a due upgrade without a handler (`x/upgrade` wrote
/// `data/upgrade-info.json`; like Go the process stays up with RPC
/// serving until it is stopped, so cosmovisor or the operator can swap the
/// binary). Anything else is an error.
fn planned_stop(err: &str, shutdown: &crate::ops::Shutdown) -> anyhow::Result<()> {
    if err.contains(app::HALT_ERROR_PREFIX) {
        tracing::info!(reason = err, "halting node per configuration");
        return Ok(());
    }
    if app::is_upgrade_needed(err) {
        tracing::error!(
            reason = err,
            "consensus halted for a software upgrade (data/upgrade-info.json written); \
             RPC keeps serving — stop the node and start the upgraded binary"
        );
        shutdown.wait();
        return Ok(());
    }
    Err(anyhow!("{err}"))
}

/// Starts the Prometheus endpoint (`[instrumentation]`).
fn start_metrics(
    m: &MetricsOptions,
    chain_id: &str,
    pool: &Arc<mempool::TxPool>,
) -> anyhow::Result<Arc<crate::metrics::Metrics>> {
    let metrics = crate::metrics::Metrics::new(&m.namespace, chain_id);
    crate::memstats::register_probes(&metrics);
    {
        let pool1 = pool.clone();
        #[expect(
            clippy::cast_precision_loss,
            reason = "mempool size is a metrics gauge, f64 precision is enough"
        )]
        metrics.probe("mempool_size", move || pool1.size() as f64);
        let pool2 = pool.clone();
        #[expect(
            clippy::cast_precision_loss,
            reason = "mempool byte size is a metrics gauge, f64 precision is enough"
        )]
        metrics.probe("mempool_size_bytes", move || pool2.size_bytes() as f64);
    }
    let laddr = if m.laddr.starts_with(':') {
        format!("0.0.0.0{}", m.laddr)
    } else {
        m.laddr.clone()
    };
    let addr = crate::rpc_service::socket_addr(&laddr)?;
    let rt = tokio::runtime::Handle::try_current()
        .map_err(|_| anyhow!("metrics need a tokio runtime"))?;
    let _g = rt.enter();
    let listener = std::net::TcpListener::bind(addr)
        .with_context(|| format!("bind prometheus_listen_addr {addr}"))?;
    listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(listener)?;
    tracing::info!(%addr, "Prometheus metrics listening");
    crate::metrics::serve(listener, metrics.clone());
    Ok(metrics)
}

/// What the metrics need about a committed block.
fn block_report(
    bs: &BlockStore,
    state: &nodestore::State,
    height: i64,
    round: i32,
    local: Option<&[u8]>,
) -> Option<crate::metrics::BlockReport> {
    let block = bs.load_block(height).ok()??;
    let vals = &state.last_validators;
    let mut missing = (0usize, 0i64);
    let mut signed = None;
    if let Some(c) = &block.last_commit {
        for (i, sig) in c.signatures.iter().enumerate() {
            let absent = sig.block_id_flag == ctypes::commit::BLOCK_ID_FLAG_ABSENT;
            if let Some(v) = vals.validators.get(i) {
                if absent {
                    missing.0 += 1;
                    missing.1 += v.voting_power;
                }
                if local.is_some_and(|a| a == v.address.as_slice()) {
                    signed = Some(!absent);
                }
            }
        }
    }
    let own = local.and_then(|a| {
        let (_, v) = vals.get_by_address(a)?;
        Some((hex::encode_upper(a), v.voting_power, signed.unwrap_or(true)))
    });
    Some(crate::metrics::BlockReport {
        height,
        round,
        time_ns: i64::try_from(block.header.time.unix_nanos()).unwrap_or(0),
        num_txs: block.data.txs.len(),
        size_bytes: block.to_proto().map_or(0, |p| p.encode_to_vec().len()),
        validators: (vals.size(), vals.total_voting_power()),
        missing,
        byzantine: (block.evidence.evidence.len(), 0),
        own,
    })
}

/// The consensus and block propagation reactors around a state machine.
pub(crate) struct ConsensusReactors {
    reactor: Arc<consensus::reactor::Reactor>,
    propagation: Arc<propagation::Reactor>,
    inputs: std::sync::mpsc::Receiver<consensus::service::Input>,
    /// Sender for [`consensus::service::Input::Stop`] (shutdown).
    stop: std::sync::mpsc::Sender<consensus::service::Input>,
}

/// Creates the consensus reactor and the propagation reactor (`RECOVERY`)
/// for `cs` and connects them to its input channel. Propagation processes
/// right away unless the node first syncs (Go: `StartProcessing` on
/// `SwitchToConsensus`).
fn consensus_reactors(
    cs: &mut ConsensusState,
    bs: &BlockStore,
    pool: &Arc<mempool::TxPool>,
    wait_sync: bool,
    self_id: p2p::NodeId,
) -> ConsensusReactors {
    let prop = propagation::Reactor::new(
        self_id,
        propagation::Config {
            store: bs.clone(),
            mempool: pool.clone(),
            chain_id: cs.state().chain_id.clone(),
            block_max_bytes: cs.state().consensus_params.block.max_bytes,
        },
    );
    if !wait_sync {
        propagation::Propagator::start_processing(&*prop);
    }
    cs.set_propagator(prop.clone());
    #[expect(
        clippy::disallowed_methods,
        reason = "the consensus input queue is unbounded, as `consensus::service` takes a `Sender`; bounding it needs Go's separate internal queue (docs/style.md)"
    )]
    let (tx, rx) = std::sync::mpsc::channel::<consensus::service::Input>();
    let reactor = consensus::reactor::Reactor::new(
        consensus::reactor::ReactorConfig {
            gossip_data_enabled: cs.gossip_data_enabled,
            ..consensus::reactor::ReactorConfig::default()
        },
        bs.clone(),
        consensus::service::snapshot_of(cs),
        wait_sync,
    );
    reactor.set_inputs(tx.clone());
    let stop = tx.clone();
    prop.set_output(Arc::new(move |o| {
        let _ = tx.send(consensus::service::Input::Propagation(o));
    }));
    ConsensusReactors {
        reactor,
        propagation: prop,
        inputs: rx,
        stop,
    }
}

/// Creates and starts the P2P switch with the mempool, block sync,
/// evidence and state sync reactors (`createSwitch` + reactor setup).
#[expect(
    clippy::too_many_arguments,
    reason = "mirrors Go's createSwitch: one argument per store or option the reactors need"
)]
fn start_network(
    home: &Path,
    chain_id: &str,
    p2p_opts: &crate::net::P2pOptions,
    state: &nodestore::State,
    bs: &BlockStore,
    ss: &StateStore,
    evpool: &evidence::Pool,
    app: &Arc<Mutex<app::App>>,
    pool: &Arc<mempool::TxPool>,
    local_addr: &[u8],
    consensus: &ConsensusReactors,
    block_sync_first: bool,
) -> anyhow::Result<(p2p::Switch, crate::sync::SyncReactors)> {
    let sw = crate::net::new_switch(home, chain_id, p2p_opts, state.consensus_params.version.app)?;
    sw.add_reactor(consensus.reactor.clone())
        .map_err(|e| anyhow!("{e}"))?;
    sw.add_reactor(consensus.propagation.clone())
        .map_err(|e| anyhow!("{e}"))?;
    let cfg = pool.config();
    let mreactor = mempool::cat::Reactor::new(
        pool.clone(),
        mempool::cat::ReactorOptions {
            listen_only: !cfg.broadcast,
            max_tx_size: i64::try_from(cfg.max_tx_bytes).unwrap_or(i64::MAX),
            max_gossip_delay: cfg.max_gossip_delay,
            max_persistent_sticky_peers: cfg.max_persistent_sticky_peers,
            ..mempool::cat::ReactorOptions::default()
        },
    )
    .map_err(|e| anyhow!("mempool reactor: {e}"))?;
    sw.add_reactor(mempool::cat::P2pReactor::new(mreactor))
        .map_err(|e| anyhow!("{e}"))?;
    let reactors = crate::sync::add_sync_reactors(
        &sw,
        home,
        state,
        bs,
        ss,
        evpool,
        app,
        Some(local_addr.to_vec()),
    )?;
    if block_sync_first {
        // The first dials then go to peers known to hold our next blocks.
        reactors.blocksync.announce_wanted_height();
    }
    crate::net::start_switch(&tokio::runtime::Handle::current(), &sw)?;
    Ok((sw, reactors))
}

/// The node loop: the consensus thread (`consensus::service::run`) with
/// the reactors, the local tx inbox fed from a helper thread; stops at the
/// halt height or on a consensus failure.
#[expect(
    clippy::too_many_arguments,
    reason = "the node loop needs the consensus state, reactors, stores and stop conditions"
)]
fn run(
    cs: &mut ConsensusState,
    reactors: &ConsensusReactors,
    pool: &Arc<mempool::TxPool>,
    inbox: &Path,
    stop_height: i64,
    rpc: &crate::rpc_service::Rpc,
    metrics: Option<Arc<crate::metrics::Metrics>>,
    local: Option<Vec<u8>>,
    bs: &BlockStore,
) -> anyhow::Result<()> {
    let done = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let feeder = {
        let (pool, inbox, done) = (pool.clone(), inbox.to_path_buf(), done.clone());
        std::thread::spawn(move || {
            while !done.load(std::sync::atomic::Ordering::SeqCst) {
                // The app's check state only has genesis state after the
                // first commit (as in the SDK), so txs wait for block 1.
                if pool.height() > 0 {
                    feed_inbox(&inbox, &pool);
                }
                std::thread::sleep(std::time::Duration::from_millis(100));
            }
        })
    };
    // Owned: the callback also runs before the delayed-precommit wait.
    let (sink, bs) = (rpc.consensus_sink(), bs.clone());
    let res = consensus::service::run(cs, &reactors.reactor, &reactors.inputs, move |cs, ev| {
        sink.consensus_event(ev, cs.round_state());
        if let Event::NewBlock {
            height,
            block_id,
            app_hash,
        } = ev
        {
            tracing::info!(
                height,
                hash = %hex::encode_upper(&block_id.hash),
                app_hash = %hex::encode_upper(app_hash),
                "committed block"
            );
            if let Some(m) = &metrics {
                let round = cs.round_state().commit_round;
                if let Some(r) = block_report(&bs, cs.state(), *height, round, local.as_deref()) {
                    m.block(&r);
                }
            }
            if stop_height > 0 && *height >= stop_height {
                tracing::info!(height, "stop height reached");
                return consensus::service::Flow::Stop;
            }
        }
        consensus::service::Flow::Continue
    });
    done.store(true, std::sync::atomic::Ordering::SeqCst);
    let _ = feeder.join();
    res.map_err(|e| anyhow!(e))
}

/// `celestia-rs export-blocks`: blocks, commits, validator sets, params and
/// FinalizeBlock responses of the store as JSON (hex protobufs) for
/// `conformance/consensusvectors/verify`.
pub fn export_blocks(home: &Path, out: &Path) -> anyhow::Result<()> {
    let genesis = load_genesis(home)?;
    let (bs, ss) = open_stores(home)?;
    let state = ss
        .load()
        .map_err(|e| anyhow!("{e}"))?
        .ok_or_else(|| anyhow!("no state in {}", home.display()))?;
    let mut blocks = Vec::new();
    for h in bs.base()..=bs.height() {
        let e = |x: nodestore::Error| anyhow!("height {h}: {x}");
        let meta = bs
            .load_block_meta(h)
            .map_err(e)?
            .ok_or_else(|| anyhow!("missing meta {h}"))?;
        let block = bs
            .load_block(h)
            .map_err(e)?
            .ok_or_else(|| anyhow!("missing block {h}"))?;
        let seen = bs
            .load_seen_commit(h)
            .map_err(e)?
            .map(|c| hex::encode(c.to_proto().encode_to_vec()));
        let vals = ss.load_validators(h).map_err(e)?;
        let next_vals = ss.load_validators(h + 1).map_err(e)?;
        let params = ss.load_consensus_params(h).map_err(e)?;
        let resp = ss.load_finalize_block_response(h).map_err(e)?;
        blocks.push(serde_json::json!({
            "height": h,
            "block": hex::encode(block.to_proto().map_err(|x| anyhow!("{x}"))?.encode_to_vec()),
            "block_id_hash": hex::encode(&meta.block_id.hash),
            "parts_total": meta.block_id.part_set_header.total,
            "parts_hash": hex::encode(&meta.block_id.part_set_header.hash),
            "seen_commit": seen,
            "vals": hex::encode(vals.to_proto().map_err(|x| anyhow!("{x}"))?.encode_to_vec()),
            "next_vals": hex::encode(next_vals.to_proto().map_err(|x| anyhow!("{x}"))?.encode_to_vec()),
            "params": hex::encode(params.to_proto().encode_to_vec()),
            "finalize_response": resp.map(|r| hex::encode(r.encode_to_vec())),
        }));
    }
    let doc = serde_json::json!({
        "chain_id": genesis.chain_id,
        "initial_height": genesis.initial_height,
        "last_height": state.last_block_height,
        "last_app_hash": hex::encode(&state.app_hash),
        "last_results_hash": hex::encode(&state.last_results_hash),
        "blocks": blocks,
    });
    std::fs::write(out, serde_json::to_vec_pretty(&doc)?)?;
    tracing::info!(n = bs.height() - bs.base() + 1, out = %out.display(), "exported blocks");
    Ok(())
}

/// Fibre is optional: a supervisor that cannot start (no thread or runtime,
/// e.g. under a thread limit) is logged and the node runs without it.
fn optional_fibre<T>(started: anyhow::Result<T>) -> Option<T> {
    match started {
        Ok(s) => Some(s),
        Err(e) => {
            tracing::error!(error = %format!("{e:#}"), "fibre server not started; consensus is not affected");
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_fibre_supervisor_that_cannot_start_does_not_stop_the_node() {
        let failed: anyhow::Result<u8> = Err(anyhow!(
            "start the fibre runtime: Resource temporarily unavailable"
        ));
        assert_eq!(optional_fibre(failed), None);
        assert_eq!(optional_fibre(Ok(7u8)), Some(7));
    }
}
