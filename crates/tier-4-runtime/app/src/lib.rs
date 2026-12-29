//! celestia-app v10 state machine.
//!
//! [`App`] mirrors `baseapp.BaseApp` + `app.App`: it owns the multistore,
//! drives InitChain → (FinalizeBlock → Commit)* and dispatches modules in
//! Go's exact order lists ([`modules`]). [`AbciApp`] adapts it to the ABCI
//! socket server.

mod blob_cache;
pub mod check_tx;
pub mod comet;
pub mod export;
pub mod fibre_tx;
pub mod genutil;
mod handoff;
pub mod hyperlane;
pub mod ibc;
pub mod inclusion_proof;
pub mod legacy;
pub mod modules;
pub mod msg_count;
pub mod node_services;
mod pending_sequence;
pub mod proposal;
pub mod query;
pub use multistore::PruningOptions;
pub mod query_services;
pub mod router;
pub mod stores;
pub mod tokenfilter;
pub mod tx;
pub mod txpipe;
pub mod upgrades;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use abci_server::Application;
use celestia_proto::celestia_core_proto::abci::{
    self, ResponseCommit, ResponseException, ResponseFinalizeBlock, ResponseInfo,
    ResponseInitChain, TimeoutInfo, request, response,
};
use celestia_proto::celestia_core_proto::tendermint::types::{ConsensusParams, VersionParams};
use multistore::kvdb::{self, DbOptions, KvBackend};
use protobuf_wkt::Duration;
use sdk::version::Release;
use sdk::{Context, ExecMode, Header, MultiStore, Result, SdkError};

/// `baseapp.InitialAppVersion` is 0; celestia genesis files carry the app
/// version explicitly in consensus params.
pub const INITIAL_APP_VERSION: u64 = 0;

/// The Rust application identity (distinct from the Go compatibility target).
pub const APPLICATION_NAME: &str = "celestia-rs";

/// The celestia-app release targeted by this build's application API.
///
/// Reported by ABCI `Info.version` and `/app/version` for client feature
/// negotiation. This is neither the Rust software version nor a claim that
/// every provider API has been qualified; see `docs/rpc-version-identity.md`.
pub const COMPATIBILITY_VERSION: &str = "11.0.0";

/// The application.
#[derive(Debug)]
pub struct App {
    ms: MultiStore,
    chain_id: String,
    initial_height: i64,
    /// Header of the block being finalized; `Some` between InitChain (or
    /// FinalizeBlock) and Commit.
    finalize_header: Option<Header>,
    last_commit_hash: Vec<u8>,
    last_height: i64,
    /// Celestia-app release whose compiled semantics this process executes.
    /// Usually this follows the committed app version; a governance upgrade
    /// can activate v10 while the committed consensus value remains 9.
    execution_version: Option<u64>,
    /// Go `UpgradeStoreLoader` height read from an authenticated v10 plan.
    upgrade_store_height: Option<i64>,
    /// Node-local `x/upgrade` keeper state.
    upgrade: x_upgrade::NodeState,
    /// State-sync snapshots (storage-backed apps only).
    snapshots: Option<snapshots::Manager>,
    /// The stores the active restore takes from the authenticated snapshot
    /// stream: those added by the v10 executable while consensus app version
    /// 9 is retained, and those the v8 store loader adds at the first v8
    /// block (a v6.4.x snapshot at the handoff height has none).
    snapshot_optional_stores: Vec<&'static str>,
    /// The cosmos-sdk v0.46 release whose stores the active restore of a
    /// format 2 snapshot (app versions 1 to 3) imports.
    snapshot_v046: Option<&'static Release>,
    /// Header of the check state (`setState(execModeCheck, ...)` at
    /// InitChain and Commit).
    check_header: Header,
    pending_sequencer: Option<pending_sequence::PendingSequenceSource>,
    /// The block being finalized changed the app version: its `Commit` is
    /// where the multiplexer switches to the next binary, a fresh process
    /// (`BaseApp.Init`: check state with an empty header).
    switch_on_commit: bool,
    /// Node-local `minimum-gas-prices` (utia) for CheckTx; `None` (the v10
    /// default `""`) means `appconsts.DefaultMinGasPrice`.
    node_min_gas_price: Option<math::LegacyDec>,
    /// Node-local block retention, halt and upgrade-info settings.
    node: NodeOptions,
    /// The square of this node's last PrepareProposal and its data root,
    /// reused by ProcessProposal of the same square.
    proposed: proposal::ProposedSquare,
    /// Pure blob proofs admitted only by successful New CheckTx.
    blob_tx_cache: blob_cache::BlobTxCache,
    /// Request txs the last PrepareProposal dropped because they panicked
    /// (`App::last_prepare_panic_drops`).
    prepare_panic_drops: Vec<Vec<u8>>,
    /// The cosmos-sdk v0.46 driver of a v0.46 state (app versions 1 to 3;
    /// [`legacy`]); `None` on a v0.50 state.
    legacy: Option<legacy::AppDriver>,
    /// The modules a v0.46 driver runs (app version 1's).
    legacy_modules: fn() -> legacy::AppModules,
    /// celestia-app's `--v2-upgrade-height`; `None`: the chain's default
    /// ([`legacy::upgrade::default_upgrade_height_v2`]).
    v2_upgrade_height: Option<i64>,
    /// Whether the block being finalized is the v4 hand-off ([`handoff`]).
    v4_handoff_block: bool,
}

/// Node-local settings that do not affect consensus state. Most come from
/// `app.toml`; unsafe upgrade skips are start-time options only.
#[derive(Debug, Clone, Default)]
pub struct NodeOptions {
    /// Allow ABCI store prefix queries on app versions that require an opt-in.
    pub enable_subspace_queries: bool,
    /// Activate bundled releases from the committed plan in the embedded node.
    pub activate_bundled_upgrades: bool,
    /// `min-retain-blocks`: `ResponseCommit.retain_height` keeps at least
    /// this many blocks (0 = no block pruning).
    pub min_retain_blocks: u64,
    /// `halt-height`: FinalizeBlock of this height (and above) fails with
    /// Go's "halt per configuration" error.
    pub halt_height: u64,
    /// `halt-time` (Unix seconds): same for blocks at or after this time.
    pub halt_time: u64,
    /// Go `--unsafe-skip-upgrades`: planned upgrade heights this node skips.
    /// This must be supplied again when the node restarts before the height.
    pub unsafe_skip_upgrades: Vec<i64>,
    /// Node home: `x/upgrade` writes `data/upgrade-info.json` there when an
    /// upgrade without a handler is due (cosmovisor's trigger).
    pub home: Option<PathBuf>,
    /// celestia-app `--v2-upgrade-height`: the v1 to v2 upgrade height of a
    /// cosmos-sdk v0.46 chain, in place of the chain's default (only
    /// celestia, mocha and arabica have one). Like the Go flag, it must be
    /// given again after a restart.
    pub v2_upgrade_height: Option<i64>,
}

/// Go's `checkHalt` error prefix.
pub const HALT_ERROR_PREFIX: &str = "halt per configuration";

/// Whether a FinalizeBlock error is the planned stop of an upgrade
/// without a handler in this binary (`UPGRADE "x" NEEDED at height: …`).
#[must_use]
pub fn is_upgrade_needed(log: &str) -> bool {
    log.contains("UPGRADE \"") && log.contains("NEEDED at height")
}

/// `Keeper.DumpUpgradeInfoToDisk`: `<home>/data/upgrade-info.json` with
/// Go's `encoding/json` of the plan (`name`, `time`, `height`, `info`).
pub fn dump_upgrade_info(
    home: &Path,
    height: i64,
    plan: &celestia_proto::cosmos::upgrade::v1beta1::Plan,
) -> std::io::Result<()> {
    let dir = home.join("data");
    std::fs::create_dir_all(&dir)?;
    let mut v = serde_json::Map::new();
    if !plan.name.is_empty() {
        v.insert("name".into(), serde_json::Value::String(plan.name.clone()));
    }
    v.insert(
        "time".into(),
        serde_json::Value::String("0001-01-01T00:00:00Z".into()),
    );
    if height != 0 {
        v.insert("height".into(), serde_json::Value::from(height));
    }
    if !plan.info.is_empty() {
        v.insert("info".into(), serde_json::Value::String(plan.info.clone()));
    }
    // Go marshals struct fields in declaration order.
    let order = ["name", "time", "height", "info"];
    let body = order
        .iter()
        .filter_map(|k| {
            v.get(*k)
                .map(|x| format!("{}:{x}", serde_json::Value::String((*k).to_owned())))
        })
        .collect::<Vec<_>>()
        .join(",");
    std::fs::write(dir.join("upgrade-info.json"), format!("{{{body}}}"))
}

/// A PreBlocker error at `height`. For a due upgrade without a handler in
/// the executing release (`UPGRADE "x" NEEDED`) it writes
/// `data/upgrade-info.json` and logs the halt.
fn upgrade_halt(
    node: &NodeOptions,
    ctx: &mut Context<'_>,
    mut e: SdkError,
    height: i64,
    execution_version: u64,
) -> SdkError {
    if !is_upgrade_needed(&e.log) {
        return e;
    }
    let plan = x_upgrade::get_upgrade_plan(ctx).ok().flatten();
    if let (Some(home), Some(plan)) = (&node.home, &plan)
        && let Err(io) = dump_upgrade_info(home, height, plan)
    {
        return sdk::error::sdk::logic(format!("unable to write upgrade info to filesystem: {io}"));
    }
    // The embedded node activates a bundled release at the commit before
    // its upgrade, once the signal has raised the consensus version. A
    // governance plan alone leaves it on the old release: the restart
    // authenticates the upgrade info written above.
    if node.activate_bundled_upgrades
        && let Some(plan) = &plan
        && bundled_release(&plan.name).is_some_and(|target| target > execution_version)
    {
        e.log = format!(
            "{}; plan {} found without a signalled app version; restart the node to run the bundled {} release",
            e.log, plan.name, plan.name
        );
    }
    tracing::error!("{}", e.log);
    e
}

/// The app version of the bundled release that executes upgrade plan
/// `name` (the releases a node can record as its executing release).
fn bundled_release(name: &str) -> Option<u64> {
    match name {
        "v10" => Some(upgrades::APP_VERSION),
        "v11" => Some(upgrades::V11_APP_VERSION),
        "v12" => Some(upgrades::V12_APP_VERSION),
        _ => None,
    }
}

/// Metadata key of the chain ID in the state database.
const CHAIN_ID_KEY: &[u8] = b"chain_id";
/// Node-local activation of v10 semantics after a governance/cosmovisor
/// switch. Multistore metadata is persisted beside, but excluded from, the
/// application hash.
const EXECUTION_VERSION_KEY: &[u8] = b"celestia_rs_execution_version";

/// Options of a storage-backed [`App`] ([`App::open_with`]).
#[derive(Debug, Clone, Default)]
pub struct AppOptions {
    /// Multistore pruning and node-cache size.
    pub store: multistore::StoreOptions,
    /// Database backend, cache size and durability.
    pub db: DbOptions,
    /// Snapshot interval / retention (`interval == 0` disables snapshots).
    pub snapshots: snapshots::SnapshotOptions,
    /// Chain ID to use when the database does not know it yet (a node
    /// bootstrapped by state sync never sees InitChain).
    pub chain_id: Option<String>,
    /// App version in the trusted local genesis for `chain_id`. A node
    /// bootstrapped by state sync has no InitChain execution marker.
    pub genesis_app_version: Option<u64>,
    /// Node-local settings (block retention, halt, upgrade info).
    pub node: NodeOptions,
}

/// Directory holding the state database of a node home directory.
#[must_use]
pub fn data_dir(home: &Path) -> PathBuf {
    home.join("data")
}

/// Name of the application state database inside [`data_dir`].
pub const STATE_DB_NAME: &str = "application";

/// State database of a node home directory for `backend`
/// (`<home>/data/application.rocksdb/` or `<home>/data/application.redb`).
#[must_use]
pub fn state_db_path(home: &Path, backend: kvdb::BackendKind) -> PathBuf {
    backend.db_path(&data_dir(home), STATE_DB_NAME)
}

/// Snapshot directory of a node home directory.
#[must_use]
pub fn snapshot_dir(home: &Path) -> PathBuf {
    home.join("data").join("snapshots")
}

/// Whether `release` adds the stores it lists but has not committed through
/// its upgrade store loader at the first block it executes: celestia-app
/// v8.0.8 (`UpgradeStoreLoader(H+1, Added: zkism)`). The v10 loader is
/// [`App::mount_upgrade_stores`]'s own path; v4.1.0 to v6.4.x add none.
const fn adds_release_stores_on_upgrade(release: &Release) -> bool {
    release.app_version == 8
}

fn store_err(e: impl std::fmt::Display) -> SdkError {
    sdk::error::sdk::logic(format!("store: {e}"))
}

impl Default for App {
    fn default() -> Self {
        Self::new()
    }
}

fn dur(seconds: i64, nanos: i32) -> Option<Duration> {
    Some(Duration { seconds, nanos })
}

/// `app.TimeoutInfo()` with default config values.
#[must_use]
pub fn timeout_info() -> TimeoutInfo {
    timeout_info_at(upgrades::APP_VERSION)
}

fn timeout_info_at(version: u64) -> TimeoutInfo {
    // celestia-app v4.1.0 and v5.0.12 set only TimeoutPropose (3.5 s) and
    // TimeoutCommit (4.2 s) (`pkg/appconsts`).
    if matches!(Release::executing(version).app_version, 4 | 5) {
        return TimeoutInfo {
            timeout_propose: dur(3, 500_000_000),
            timeout_commit: dur(4, 200_000_000),
            ..TimeoutInfo::default()
        };
    }
    // celestia-app v6.4.x to v8.0.8 (`pkg/appconsts`).
    if matches!(Release::executing(version).app_version, 6..=8) {
        return TimeoutInfo {
            timeout_propose: dur(8, 500_000_000),
            timeout_propose_delta: dur(0, 500_000_000),
            timeout_prevote: dur(3, 0),
            timeout_prevote_delta: dur(0, 500_000_000),
            timeout_precommit: dur(3, 0),
            timeout_precommit_delta: dur(0, 500_000_000),
            timeout_commit: dur(0, 1_000_000),
            delayed_precommit_timeout: dur(5, 850_000_000),
            ..TimeoutInfo::default()
        };
    }
    let v12 = sdk::version::is_v12(version);
    TimeoutInfo {
        timeout_propose: dur(3, 0),
        timeout_propose_delta: dur(0, 500_000_000),
        timeout_prevote: dur(2, 0),
        timeout_prevote_delta: dur(0, 500_000_000),
        timeout_precommit: dur(if v12 { 2 } else { 3 }, 0),
        timeout_precommit_delta: dur(0, 500_000_000),
        timeout_commit: dur(0, if v12 { 100_000_000 } else { 500_000_000 }),
        delayed_precommit_timeout: if v12 { dur(0, 0) } else { dur(2, 100_000_000) },
        dynamic_timeout_commit: v12.then_some(Duration {
            seconds: 0,
            nanos: 800_000_000,
        }),
    }
}

/// An ABCI snapshot read handle with no borrow of the app.
#[derive(Debug)]
pub struct SnapshotReader {
    snapshots: Option<snapshots::Reader>,
}

impl SnapshotReader {
    /// `ListSnapshots`.
    #[must_use]
    pub fn list_snapshots(&self) -> abci::ResponseListSnapshots {
        let snapshots = self
            .snapshots
            .as_ref()
            .and_then(|m| m.list().ok())
            .unwrap_or_default()
            .into_iter()
            .map(|s| abci::Snapshot {
                metadata: s.metadata_bytes(),
                height: s.height,
                format: s.format,
                chunks: s.chunks,
                hash: s.hash,
            })
            .collect();
        abci::ResponseListSnapshots { snapshots }
    }

    /// `LoadSnapshotChunk`.
    #[must_use]
    pub fn load_snapshot_chunk(
        &self,
        req: &abci::RequestLoadSnapshotChunk,
    ) -> abci::ResponseLoadSnapshotChunk {
        let chunk = self
            .snapshots
            .as_ref()
            .and_then(|m| {
                m.load_chunk(req.height, req.format, req.chunk)
                    .ok()
                    .flatten()
            })
            .unwrap_or_default();
        abci::ResponseLoadSnapshotChunk { chunk }
    }
}

impl App {
    /// Creates an app with all v10 stores mounted.
    ///
    /// # Panics
    /// Never: store names are static and unique.
    #[must_use]
    pub fn new() -> Self {
        let mut ms = MultiStore::new();
        for (name, kind) in stores::all() {
            #[expect(
                clippy::expect_used,
                reason = "the static store list has unique names, so mounting cannot fail"
            )]
            ms.mount(name, kind).expect("static store list is valid");
        }
        Self::from_multistore(ms)
    }

    fn from_multistore(ms: MultiStore) -> Self {
        modules::install_staking_hooks();
        Self {
            ms,
            chain_id: String::new(),
            initial_height: 1,
            finalize_header: None,
            last_commit_hash: sdk_empty_hash(),
            last_height: 0,
            execution_version: None,
            upgrade_store_height: None,
            upgrade: x_upgrade::NodeState::default(),
            snapshots: None,
            snapshot_optional_stores: Vec::new(),
            snapshot_v046: None,
            check_header: Header::default(),
            pending_sequencer: None,
            switch_on_commit: false,
            node_min_gas_price: None,
            node: NodeOptions::default(),
            proposed: proposal::ProposedSquare::default(),
            blob_tx_cache: blob_cache::BlobTxCache::default(),
            prepare_panic_drops: Vec::new(),
            legacy: None,
            legacy_modules: legacy::v1_modules,
            v2_upgrade_height: None,
            v4_handoff_block: false,
        }
    }

    /// Sets the v1 to v2 upgrade height of a cosmos-sdk v0.46 state (the
    /// first app version 2 block), as celestia-app's `--v2-upgrade-height`
    /// does, in place of the chain's default. Like the Go flag, a node
    /// must set it again after a restart.
    pub fn set_v2_upgrade_height(&mut self, height: i64) {
        self.v2_upgrade_height = Some(height);
        if let Some(d) = &mut self.legacy {
            d.set_upgrade_height_v2(height);
        }
    }

    /// Sets the node-local options (`AppOptions::node`).
    pub fn set_node_options(&mut self, node: NodeOptions) {
        self.upgrade
            .skip_heights
            .clone_from(&node.unsafe_skip_upgrades);
        if let Some(h) = node.v2_upgrade_height {
            self.set_v2_upgrade_height(h);
        }
        self.node = node;
    }

    /// Go `CommitMultiStore().RollbackToVersion(height)` (`rollback`): the
    /// committed state at `height` becomes the latest.
    pub fn rollback_to(&mut self, height: i64) -> Result<()> {
        self.ms
            .root_mut()
            .rollback_to_version(height)
            .map_err(store_err)?;
        self.finalize_header = None;
        self.load_committed_state()?;
        self.reset_legacy_driver();
        self.check_header = self.init_check_header();
        Ok(())
    }

    /// `BaseApp.GetBlockRetentionHeight(commitHeight)`.
    #[must_use]
    pub fn block_retention_height(&self, commit_height: i64) -> i64 {
        let min_retain = i64::try_from(self.node.min_retain_blocks).unwrap_or(i64::MAX);
        if min_retain == 0 {
            return 0;
        }
        let min_non_zero = |x: i64, y: i64| match (x, y) {
            (0, y) => y,
            (x, 0) => x,
            (x, y) => x.min(y),
        };
        let mut retention = 0;
        if let Some(m) = &self.snapshots {
            let o = m.options();
            let snapshot_heights =
                i64::try_from(o.interval.saturating_mul(u64::from(o.keep_recent)))
                    .unwrap_or(i64::MAX);
            if snapshot_heights > 0 {
                retention = min_non_zero(retention, commit_height - snapshot_heights);
            }
        }
        retention = min_non_zero(retention, commit_height - min_retain);
        retention.max(0)
    }

    /// Sets the node's minimum gas price (utia) used by CheckTx.
    pub fn set_node_min_gas_price(&mut self, price: Option<math::LegacyDec>) {
        self.node_min_gas_price = price;
    }

    /// The node's configured minimum gas price (utia), if any.
    #[must_use]
    pub fn node_min_gas_price(&self) -> Option<&math::LegacyDec> {
        self.node_min_gas_price.as_ref()
    }

    /// Opens (or creates) the persistent state of node home `home`
    /// ([`state_db_path`]) with default options and resumes
    /// from the last committed height.
    pub fn open(home: impl AsRef<Path>) -> Result<Self> {
        Self::open_with(home, AppOptions::default())
    }

    /// [`Self::open`] with explicit options.
    pub fn open_with(home: impl AsRef<Path>, options: AppOptions) -> Result<Self> {
        let home = home.as_ref();
        let db =
            kvdb::open_backend(&data_dir(home), STATE_DB_NAME, &options.db).map_err(store_err)?;
        let mut app = Self::open_backend(db, &options)?;
        app.snapshots = Some(
            snapshots::Manager::new(snapshot_dir(home), options.snapshots).map_err(store_err)?,
        );
        Ok(app)
    }

    /// Opens an app over an arbitrary storage backend (tests).
    pub fn open_backend(db: Arc<dyn KvBackend>, options: &AppOptions) -> Result<Self> {
        let mut ms = MultiStore::open(db, options.store);
        // A cosmos-sdk v0.46 state (app versions 1 to 3) mounts its
        // release's stores, as its latest commit info lists them.
        let v046 = ms
            .root()
            .stored_latest_commit_info()
            .map_err(store_err)?
            .as_ref()
            .and_then(legacy::release_of);
        if let Some(release) = v046 {
            stores::mount_release(&mut ms, release).map_err(store_err)?;
        } else {
            for (name, kind) in stores::all() {
                ms.mount(name, kind).map_err(store_err)?;
            }
        }
        ms.load_latest_version().map_err(store_err)?;
        // A state committed at app version 9 has no fibre / valaddr stores
        // (they are added by the v10 upgrade, ADR 0004).
        let missing: Vec<&'static str> = ms
            .root()
            .last_commit_info()
            .filter(|_| v046.is_none())
            .map(|info| {
                stores::ADDED_IN_V10
                    .iter()
                    .copied()
                    .filter(|s| info.store_info(s).is_none())
                    .collect()
            })
            .unwrap_or_default();
        for name in missing {
            ms.unmount_iavl(name).map_err(store_err)?;
        }
        let mut app = Self::from_multistore(ms);
        app.load_committed_state()?;
        if v046.is_none() {
            app.unmount_stores_absent_from_release()?;
        }
        if v046.is_some() {
            let mut driver = app.new_legacy_driver();
            if app.last_height > 0 {
                driver.init_memory_stores(&mut app.ms)?;
            }
            app.legacy = Some(driver);
        } else if app.last_height > 0 && legacy::executes(app.app_version()) {
            // Releases before the v0.46 driver ran app version 1 as app
            // version 9 on the v0.50 stores; app version 1 now selects the
            // v0.46 release's modules and handlers, so such a state would
            // continue under different rules.
            return Err(sdk::error::sdk::not_supported(format!(
                "a cosmos-sdk v0.50 store set at app version {}: app version 1 runs only on a cosmos-sdk v0.46 state; this database was written by a release that ran it as app version 9, sync it again from genesis",
                app.app_version()
            )));
        }
        if app.chain_id.is_empty()
            && let Some(chain_id) = &options.chain_id
        {
            app.chain_id.clone_from(chain_id);
            app.ms
                .root_mut()
                .set_metadata(CHAIN_ID_KEY, chain_id.clone().into_bytes());
        }
        // Stage the trusted genesis identity before a fresh state sync.
        // Snapshot import commits staged local metadata atomically with the
        // restored state. A signal in a snapshot cannot select a new binary.
        if options.genesis_app_version == Some(upgrades::V12_APP_VERSION)
            && options.chain_id.as_ref() == Some(&app.chain_id)
            && (app.last_height == 0 || sdk::version::is_v12(app.app_version()))
            && app
                .ms
                .root()
                .get_metadata(EXECUTION_VERSION_KEY)
                .map_err(store_err)?
                .is_none()
        {
            app.ms.root_mut().set_metadata(
                EXECUTION_VERSION_KEY,
                upgrades::V12_APP_VERSION.to_be_bytes().to_vec(),
            );
        }
        app.set_node_options(options.node.clone());
        if app.legacy.is_some() {
            // No x/upgrade release switch exists below app version 4.
            app.check_header = app.init_check_header();
            return Ok(app);
        }
        app.restore_execution_version()?;
        app.check_header = app.init_check_header();
        app.mount_upgrade_stores()?;
        Ok(app)
    }

    /// Refreshes height, app hash and chain ID from the committed store.
    /// Unmounts each IAVL store that the last commit info does not list
    /// and that the release executing the committed app version does not
    /// have (e.g. `zkism` on an app version 4 state). A store the release
    /// has but the commit info lacks stays mounted for its upgrade's
    /// store loader.
    fn unmount_stores_absent_from_release(&mut self) -> Result<()> {
        let Some(info) = self.ms.root().last_commit_info().cloned() else {
            return Ok(());
        };
        let release = Release::executing(self.app_version());
        // celestia-app v8.0.8 adds the stores it lists but has not
        // committed at the next height ([`Self::mount_upgrade_stores`]).
        let loads_added = adds_release_stores_on_upgrade(release);
        let absent: Vec<&'static str> = stores::IAVL_STORES
            .iter()
            .copied()
            .filter(|s| info.store_info(s).is_none() && (loads_added || !release.has_store(s)))
            .filter(|s| self.ms.is_mounted(s))
            .collect();
        for name in absent {
            self.ms.unmount_iavl(name).map_err(store_err)?;
        }
        Ok(())
    }

    fn load_committed_state(&mut self) -> Result<()> {
        let id = self.ms.root().last_commit_id().map_err(store_err)?;
        self.last_height = id.version;
        self.last_commit_hash = if id.version == 0 {
            sdk_empty_hash()
        } else {
            id.hash.to_vec()
        };
        if let Some(chain_id) = self
            .ms
            .root()
            .get_metadata(CHAIN_ID_KEY)
            .map_err(store_err)?
        {
            self.chain_id = String::from_utf8_lossy(&chain_id).into_owned();
        }
        self.ms.reset_check();
        Ok(())
    }

    fn restore_execution_version(&mut self) -> Result<()> {
        self.configure_execution_version()?;
        self.activate_bundled_upgrade_if_due()?;
        Ok(())
    }

    /// Switch only when the committed version and the due plan agree.
    fn activate_bundled_upgrade_if_due(&mut self) -> Result<bool> {
        let next_height = self.last_height.saturating_add(1);
        if !self.node.activate_bundled_upgrades
            || self.node.unsafe_skip_upgrades.contains(&next_height)
        {
            return Ok(false);
        }
        let target = self.app_version();
        let execution = self.execution_version();
        let plan_name = match (execution, target) {
            (upgrades::APP_VERSION, upgrades::V11_APP_VERSION) => "v11",
            (upgrades::APP_VERSION | upgrades::V11_APP_VERSION, upgrades::V12_APP_VERSION) => "v12",
            _ => return Ok(false),
        };
        let header = self.init_check_header();
        let mut ctx = Context::new(&mut self.ms, header, ExecMode::Check);
        let due = x_upgrade::get_upgrade_plan(&mut ctx)?
            .is_some_and(|plan| plan.name == plan_name && plan.height == next_height);
        if due {
            self.execution_version = Some(target);
            // Stage the release with the upgrade block's next store commit.
            self.ms
                .root_mut()
                .set_metadata(EXECUTION_VERSION_KEY, target.to_be_bytes().to_vec());
            tracing::info!(
                height = next_height,
                version = target,
                "activating bundled upgrade handler"
            );
        }
        Ok(due)
    }

    /// Selects the executable release and authenticates Go's v10 store
    /// loader input. The disk file alone is not a durable binary identity:
    /// its plan must be the exact plan committed for the next height before
    /// v10 activation is recorded in node-local multistore metadata.
    fn configure_execution_version(&mut self) -> Result<()> {
        let recorded = self
            .ms
            .root()
            .get_metadata(EXECUTION_VERSION_KEY)
            .map_err(store_err)?;
        if let Some(bytes) = recorded {
            let bytes: [u8; 8] = bytes.try_into().map_err(|_| {
                sdk::error::sdk::logic("invalid node-local execution version metadata")
            })?;
            let version = u64::from_be_bytes(bytes);
            if !matches!(
                version,
                upgrades::APP_VERSION | upgrades::V11_APP_VERSION | upgrades::V12_APP_VERSION
            ) {
                return Err(sdk::error::sdk::logic(format!(
                    "unsupported node-local execution version {version}"
                )));
            }
            self.execution_version = Some(version);
        } else if self.ms.root().last_commit_info().is_some_and(|info| {
            stores::ADDED_IN_V10
                .iter()
                .all(|name| info.store_info(name).is_some())
        }) {
            // These stores establish v10 at minimum. A signal can advance
            // consensus params before the v11 executable has been activated.
            let committed_version = self.app_version();
            let header = self.init_check_header();
            let mut ctx = Context::new(&mut self.ms, header, ExecMode::Check);
            let completed_v12 = x_upgrade::get_done_height(&mut ctx, "v12")? > 0;
            if committed_version == upgrades::V12_APP_VERSION
                && !completed_v12
                && !x_upgrade::get_upgrade_plan(&mut ctx)?.is_some_and(|plan| {
                    plan.name == "v12" && plan.height == self.last_height.saturating_add(1)
                })
            {
                return Err(sdk::error::sdk::logic(
                    "cannot determine the v12 executable from consensus parameters alone; supply the chain's genesis",
                ));
            }
            self.execution_version = Some(if completed_v12 {
                upgrades::V12_APP_VERSION
            } else if x_upgrade::get_done_height(&mut ctx, "v11")? > 0 {
                upgrades::V11_APP_VERSION
            } else {
                upgrades::APP_VERSION
            });
        }

        let Some(home) = self.node.home.as_deref() else {
            return Ok(());
        };
        let path = home.join("data/upgrade-info.json");
        let bytes = match std::fs::read(&path) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(()),
            Err(e) => {
                return Err(sdk::error::sdk::logic(format!(
                    "unable to read upgrade info from filesystem: {e}"
                )));
            }
        };
        let disk: celestia_proto::cosmos::upgrade::v1beta1::Plan = serde_json::from_slice(&bytes)
            .map_err(|e| {
            sdk::error::sdk::logic(format!("unable to decode upgrade info: {e}"))
        })?;
        let Some(target) = bundled_release(&disk.name) else {
            return Ok(());
        };

        let next_height = self.last_height.saturating_add(1);
        let header = self.init_check_header();
        let mut ctx = Context::new(&mut self.ms, header, ExecMode::Check);
        let committed = x_upgrade::get_upgrade_plan(&mut ctx)?;
        drop(ctx);
        let exact_next = disk.height == next_height && committed.as_ref() == Some(&disk);
        if exact_next {
            if self.execution_version.unwrap_or(self.app_version()) < target {
                self.execution_version = Some(target);
                self.ms
                    .root_mut()
                    .set_metadata(EXECUTION_VERSION_KEY, target.to_be_bytes().to_vec());
            }
            if target == 10 && !self.node.unsafe_skip_upgrades.contains(&disk.height) {
                self.upgrade_store_height = Some(disk.height);
            }
        } else if self.execution_version.unwrap_or(self.app_version()) < target {
            return Err(sdk::error::sdk::logic(format!(
                "{} upgrade info does not match the committed plan at next height {next_height}",
                disk.name
            )));
        }
        Ok(())
    }

    /// SDK v0.53.5 seeds check state from the last commit. Earlier releases
    /// start at height zero with Go's zero time (security.md 70).
    fn init_check_header(&self) -> Header {
        let mut header = Header {
            chain_id: self.chain_id.clone(),
            time: protobuf_wkt::Timestamp {
                seconds: -62_135_596_800,
                nanos: 0,
            },
            ..Header::default()
        };
        if sdk::version::is_v12(self.execution_version()) {
            header.height = self.last_height;
            if let Some(time) = self
                .ms
                .root()
                .last_commit_info()
                .and_then(|ci| ci.timestamp.as_ref())
            {
                header.time = protobuf_wkt::Timestamp {
                    seconds: time.seconds,
                    nanos: time.nanos,
                };
            }
        }
        header
    }

    /// The snapshot manager of a storage-backed app.
    #[must_use]
    pub fn snapshot_manager(&self) -> Option<&snapshots::Manager> {
        self.snapshots.as_ref()
    }

    /// Mutable access to the snapshot manager (tests).
    pub fn snapshot_manager_mut(&mut self) -> Option<&mut snapshots::Manager> {
        self.snapshots.as_mut()
    }

    /// Chain ID (from InitChain, the database or [`AppOptions::chain_id`]).
    #[must_use]
    pub fn chain_id(&self) -> &str {
        &self.chain_id
    }

    /// Read access to the multistore (tests, diagnostics).
    #[must_use]
    pub fn multistore(&self) -> &MultiStore {
        &self.ms
    }

    /// `Info`.
    #[must_use]
    pub fn info(&self) -> ResponseInfo {
        ResponseInfo {
            block_limits: msg_count::block_limits(self.execution_version()),
            data: APPLICATION_NAME.into(),
            version: COMPATIBILITY_VERSION.into(),
            app_version: self.app_version(),
            last_block_height: self.last_height,
            last_block_app_hash: self.last_commit_hash.clone(),
            timeout_info: Some(if self.legacy.is_some() {
                legacy::timeouts(self.app_version())
            } else {
                timeout_info_at(self.app_version())
            }),
        }
    }

    fn app_version(&self) -> u64 {
        if self.last_height == 0 {
            // Between a v0.46 InitChain and the first commit, the driver
            // holds the genesis app version.
            return match self.legacy.as_ref().map(legacy::Driver::app_version) {
                Some(v) if v != 0 => v,
                _ => INITIAL_APP_VERSION,
            };
        }
        // A cosmos-sdk v0.46 state (app versions 1 to 3) has no x/consensus
        // store; its version lives in the params subspace `baseapp`.
        if !self.ms.is_mounted(x_consensus::STORE_KEY) {
            return legacy::app_version(&self.ms);
        }
        let mut ms_view = self
            .ms
            .root()
            .get_store(x_consensus::STORE_KEY)
            .ok()
            .and_then(|s| s.get(x_consensus::PARAMS_KEY).ok().flatten());
        ms_view
            .take()
            .and_then(|b| <ConsensusParams as prost::Message>::decode(b.as_slice()).ok())
            .and_then(|cp| cp.version)
            .map_or(INITIAL_APP_VERSION, |v| v.app)
    }

    /// The celestia-app release whose compiled behavior handles this ABCI
    /// call. This is distinct from [`Self::app_version`] after a governance
    /// upgrade because the SDK upgrade handler does not update Version.App.
    fn execution_version(&self) -> u64 {
        self.execution_version.unwrap_or_else(|| self.app_version())
    }

    /// `InitChain`.
    pub fn init_chain(&mut self, req: abci::RequestInitChain) -> Result<ResponseInitChain> {
        if req.initial_height > 1 {
            return Err(sdk::error::sdk::not_supported("initial_height > 1"));
        }
        let genesis_app_version = req
            .consensus_params
            .as_ref()
            .and_then(|cp| cp.version.as_ref())
            .map_or(INITIAL_APP_VERSION, |v| v.app);
        // App versions 1 to 3 are cosmos-sdk v0.46 releases: only the
        // legacy driver may run them (app version 1).
        if legacy::is_v046(genesis_app_version) || self.legacy.is_some() {
            return self.legacy_init_chain(&req, genesis_app_version);
        }
        self.chain_id.clone_from(&req.chain_id);
        self.ms
            .root_mut()
            .set_metadata(CHAIN_ID_KEY, req.chain_id.clone().into_bytes());
        self.initial_height = req.initial_height.max(1);
        let header = Header {
            chain_id: req.chain_id.clone(),
            height: 0,
            time: req.time.unwrap_or_default(),
            ..Header::default()
        };
        self.check_header = header.clone();
        if sdk::version::is_v12(genesis_app_version) {
            // BaseApp.InitChain sets the CheckTx height from the request
            // while InitGenesis itself still sees height zero.
            self.check_header.height = req.initial_height;
        }
        sdk::version::set_app_version(genesis_app_version);
        // Only the executing release's stores: celestia-app v9.0.8 has no
        // fibre / valaddr stores (ADR 0004), v4.1.0 no zkism either.
        let release = Release::executing(genesis_app_version);
        for name in stores::IAVL_STORES {
            if !release.has_store(name) && self.ms.is_mounted(name) {
                self.ms.unmount_iavl(name).map_err(store_err)?;
            }
        }
        let mut ctx = Context::new(&mut self.ms, header.clone(), ExecMode::Finalize);

        if let Some(mut cp) = req.consensus_params.clone() {
            if cp.version.as_ref().is_none_or(|v| v.app == 0) {
                cp.version = Some(VersionParams {
                    app: INITIAL_APP_VERSION,
                });
            }
            x_consensus::set_params(&mut ctx, &cp)?;
            ctx.consensus_params = cp;
        }

        // InitChainer.
        let genesis: serde_json::Value = serde_json::from_slice(&req.app_state_bytes)
            .map_err(|e| sdk::error::sdk::json_unmarshal(e.to_string()))?;
        let app_state = &genesis;
        if let Some(versions) = upgrades::release_version_map(release.app_version) {
            x_upgrade::set_module_version_map(&mut ctx, versions)?;
        } else {
            x_upgrade::set_module_version_map(
                &mut ctx,
                modules::version_map(genesis_app_version)
                    .filter(|(m, _)| stores::exists_at(m, genesis_app_version)),
            )?;
        }
        let mut validators = Vec::new();
        for module in modules::INIT_GENESIS {
            if !stores::exists_at(module, genesis_app_version)
                || (*module == "capability" && !release.has_capability_module())
                || (*module == "interchainaccounts" && !release.has_ica_host_module())
            {
                continue;
            }
            let updates = modules::init_genesis(&mut ctx, module, &app_state[*module])?;
            if !updates.is_empty() {
                if !validators.is_empty() {
                    return Err(sdk::error::sdk::logic(
                        "validator InitGenesis updates already set by a previous module",
                    ));
                }
                validators = updates;
            }
        }
        drop(ctx);
        // `BaseApp.InitChain` after the InitChainer.
        legacy::check_genesis_validators(&req.validators, &mut validators)?;

        // An explicit v11 or v12 genesis selects its release without an upgrade plan.
        // Persist its release with the first commit so reopens retain it.
        if matches!(
            genesis_app_version,
            upgrades::V11_APP_VERSION | upgrades::V12_APP_VERSION
        ) {
            self.execution_version = Some(genesis_app_version);
            self.ms.root_mut().set_metadata(
                EXECUTION_VERSION_KEY,
                genesis_app_version.to_be_bytes().to_vec(),
            );
        }
        self.finalize_header = Some(Header {
            height: self.initial_height,
            ..header
        });
        Ok(ResponseInitChain {
            consensus_params: None,
            validators,
            app_hash: self.last_commit_hash.clone(),
            timeout_info: Some(timeout_info_at(genesis_app_version)),
        })
    }

    /// `FinalizeBlock` (no optimistic execution).
    pub fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> Result<ResponseFinalizeBlock> {
        self.check_halt(&req)?;
        if self.legacy.is_some() && !self.start_v4_handoff(req.height)? {
            return self.legacy_finalize_block(&req);
        }
        let header = Header {
            chain_id: self.chain_id.clone(),
            height: req.height,
            time: req.time.unwrap_or_default(),
            proposer_address: req.proposer_address.clone(),
            hash: req.hash.clone(),
            app_hash: self.last_commit_hash.clone(),
            next_validators_hash: req.next_validators_hash.clone(),
        };
        let mut ctx = Context::new(&mut self.ms, header.clone(), ExecMode::Finalize);
        ctx.consensus_params = x_consensus::get_params(&mut ctx)?.unwrap_or_default();
        let (consensus_app_version, execution_version) =
            handoff::block_versions(&ctx, &mut self.execution_version, self.v4_handoff_block);
        ctx.vote_infos = req
            .decided_last_commit
            .as_ref()
            .map(|c| c.votes.clone())
            .unwrap_or_default();
        ctx.misbehavior.clone_from(&req.misbehavior);

        let mut params_changed = false;
        for module in modules::PRE_BLOCKERS {
            match handoff::pre_block(&mut ctx, module, execution_version, &mut self.upgrade) {
                Ok(changed) => params_changed |= changed,
                Err(e) => {
                    return Err(upgrade_halt(
                        &self.node,
                        &mut ctx,
                        e,
                        req.height,
                        execution_version,
                    ));
                }
            }
        }
        if params_changed {
            ctx.consensus_params = x_consensus::get_params(&mut ctx)?.unwrap_or_default();
        }
        // PreBlocker events are reported as emitted (own event manager, not
        // marked for indexing); BeginBlock / EndBlock events get Go's `mode`
        // attribute (`baseapp.beginBlock` / `endBlock`).
        let mut events = ctx.events.take();
        for e in &mut events {
            for a in &mut e.attributes {
                a.index = false;
            }
        }
        let app_version = execution_version;
        for module in modules::BEGIN_BLOCKERS {
            if stores::exists_at(module, app_version) {
                modules::begin_block(&mut ctx, module)?;
            }
        }
        let mut begin = ctx.events.take();
        with_mode(&mut begin, "BeginBlock");
        events.extend(begin);

        // cosmos-sdk v0.52.8 (celestia-app v9) delivers each tx in turn;
        // v0.52.12 (v10) runs every ante handler before any message.
        let tx_results = if Release::executing(app_version).sdk_before_v0_52_12() {
            execute_txs_sequential(&mut ctx, &req.txs)
        } else {
            execute_txs_phased(&mut ctx, &req.txs)
        };

        let mut validator_updates = Vec::new();
        for module in modules::END_BLOCKERS {
            if !stores::exists_at(module, app_version) {
                continue;
            }
            let updates = modules::end_block(&mut ctx, module)?;
            if !updates.is_empty() {
                validator_updates = updates;
            }
        }
        modules::app_end_block(&mut ctx)?;
        let mut end = ctx.events.take();
        with_mode(&mut end, "EndBlock");
        events.extend(end);
        let cp = x_consensus::get_params(&mut ctx)?;
        drop(ctx);
        self.switch_on_commit = cp
            .as_ref()
            .and_then(|c| c.version.as_ref())
            .is_some_and(|v| v.app != consensus_app_version);

        self.ms.flush()?;
        let app_hash = self.ms.working_hash()?.to_vec();
        self.finalize_header = Some(header);
        Ok(ResponseFinalizeBlock {
            block_limits: msg_count::block_limits(execution_version),
            events,
            tx_results,
            validator_updates,
            consensus_param_updates: cp,
            app_hash,
            timeout_info: Some(timeout_info_at(execution_version)),
        })
    }

    /// `Commit`.
    pub fn commit(&mut self) -> Result<ResponseCommit> {
        if self.legacy.is_some() {
            return self.legacy_commit();
        }
        let header = self
            .finalize_header
            .take()
            .ok_or_else(|| sdk::error::sdk::logic("commit without finalized block"))?;
        // The height's proposals are decided: free the cached square.
        self.proposed = proposal::ProposedSquare::default();
        // InitChain writes are flushed with the first block; flushing again
        // here is a no-op for already-flushed state.
        self.ms.flush()?;
        self.ms
            .root_mut()
            .set_commit_timestamp(multistore_timestamp(&header.time));
        let id = self.ms.commit()?;
        // setState(execModeCheck): mempool validation restarts from the new state.
        self.ms.reset_check();
        self.last_commit_hash = id.hash.to_vec();
        self.last_height = id.version;
        self.check_header = header;
        self.v4_handoff_block = false;
        let consensus_version_changed = std::mem::take(&mut self.switch_on_commit);
        let release_changed = self.activate_bundled_upgrade_if_due()?;
        if consensus_version_changed || release_changed {
            // The multiplexer stops this binary after the commit and opens
            // the next app version (ADR 0004). Rebuild the check header
            // as that executable would on startup.
            self.check_header = self.init_check_header();
            // The next binary also starts with empty memory stores: until
            // its first BeginBlock (`x/capability` `InitMemStore`) CheckTx
            // finds no capability (IBC packet txs fail with `capability
            // not found`), so comet's recheck drops them.
            self.ms.clear_memory_stores();
        }
        self.mount_upgrade_stores()?;
        self.snapshot_if_applicable();
        Ok(ResponseCommit {
            retain_height: self.block_retention_height(id.version),
        })
    }

    /// The v10 store loader (`UpgradeStoreLoader(H+1, Added: fibre,
    /// valaddr)`). The signal path follows the committed app version; a
    /// governance/cosmovisor restart uses the authenticated disk plan's exact
    /// height while consensus Version.App may remain 9.
    fn mount_upgrade_stores(&mut self) -> Result<()> {
        let consensus_version = self.app_version();
        let next_height = self.last_height.saturating_add(1);
        // celestia-app v8.0.8's store loader (`UpgradeStoreLoader(H+1,
        // Added: zkism)`) mounts each store it lists and has not committed
        // at the next height.
        let release = Release::executing(consensus_version);
        if adds_release_stores_on_upgrade(release) {
            for name in release.stores {
                if !self.ms.is_mounted(name) {
                    tracing::info!(store = name, height = next_height, "adding store");
                    self.ms
                        .mount_iavl_at(name, next_height)
                        .map_err(store_err)?;
                }
            }
            return Ok(());
        }
        let signal_switch = !Release::executing(consensus_version).before_v10()
            && consensus_version != INITIAL_APP_VERSION;
        let governance_switch = self.upgrade_store_height == Some(next_height);
        if !signal_switch && !governance_switch {
            return Ok(());
        }
        for name in stores::ADDED_IN_V10 {
            if !self.ms.is_mounted(name) {
                tracing::info!(store = name, height = self.last_height + 1, "adding store");
                self.ms
                    .mount_iavl_at(name, self.last_height + 1)
                    .map_err(store_err)?;
            }
        }
        Ok(())
    }

    /// Go `checkHalt`.
    fn check_halt(&self, req: &abci::RequestFinalizeBlock) -> Result<()> {
        let NodeOptions {
            halt_height,
            halt_time,
            ..
        } = self.node;
        let height_hit = halt_height > 0 && u64::try_from(req.height).unwrap_or(0) >= halt_height;
        let time_hit = halt_time > 0
            && req
                .time
                .as_ref()
                .is_some_and(|t| t.seconds >= i64::try_from(halt_time).unwrap_or(i64::MAX));
        if height_hit || time_hit {
            return Err(sdk::error::sdk::logic(format!(
                "{HALT_ERROR_PREFIX} height {halt_height} time {halt_time}"
            )));
        }
        Ok(())
    }

    /// `SnapshotIfApplicable` (cosmos-sdk `baseapp/abci.go` Commit →
    /// `store/snapshots/manager.go`): the snapshot is written on its own
    /// thread from a pinned view of the committed height, so Commit returns
    /// at once; a failure is logged and never halts the chain.
    fn snapshot_if_applicable(&mut self) {
        let Some(manager) = &mut self.snapshots else {
            return;
        };
        let Ok(height) = u64::try_from(self.last_height) else {
            return;
        };
        if !manager.should_snapshot(height) {
            return;
        }
        if let Err(e) = manager.snapshot_in_background(self.ms.root(), height) {
            tracing::error!(height, error = %e, "failed to create state snapshot");
        }
    }

    /// Waits for the background snapshot, if any (tests, tools).
    pub fn wait_for_snapshot(&mut self) {
        if let Some(manager) = &mut self.snapshots {
            let _ = manager.wait_for_snapshot();
        }
    }

    /// Waits for the background snapshot, then takes the snapshot of the
    /// last committed height if that is a snapshot height without one
    /// (its commit found the previous snapshot still being written, Go
    /// `Manager.Create`'s conflict) and waits for it too. A replay that
    /// stops at a height calls this before it exits, so its last
    /// checkpoint exists.
    pub fn finish_snapshots(&mut self) {
        let format = if self.is_sdk_v046_state() {
            snapshots::FORMAT_V046
        } else {
            snapshots::CURRENT_FORMAT
        };
        let Some(manager) = &mut self.snapshots else {
            return;
        };
        let _ = manager.wait_for_snapshot();
        let Ok(height) = u64::try_from(self.last_height) else {
            return;
        };
        if !manager.should_snapshot(height)
            || manager
                .list()
                .is_ok_and(|l| l.iter().any(|s| s.height == height))
        {
            return;
        }
        match manager.snapshot_in_background_with_format(self.ms.root(), height, format) {
            Ok(()) => {
                let _ = manager.wait_for_snapshot();
            }
            Err(e) => tracing::error!(height, error = %e, "failed to create state snapshot"),
        }
    }

    /// Capture the snapshot directory under the app lock. Callers can
    /// then release the lock before listing snapshots or reading chunks.
    #[must_use]
    pub fn snapshot_reader(&self) -> SnapshotReader {
        SnapshotReader {
            snapshots: self.snapshots.as_ref().map(snapshots::Manager::reader),
        }
    }

    /// `ListSnapshots`.
    #[must_use]
    pub fn list_snapshots(&self) -> abci::ResponseListSnapshots {
        self.snapshot_reader().list_snapshots()
    }

    /// `LoadSnapshotChunk`.
    #[must_use]
    pub fn load_snapshot_chunk(
        &self,
        req: &abci::RequestLoadSnapshotChunk,
    ) -> abci::ResponseLoadSnapshotChunk {
        self.snapshot_reader().load_snapshot_chunk(req)
    }

    /// `OfferSnapshot`.
    pub fn offer_snapshot(
        &mut self,
        req: abci::RequestOfferSnapshot,
    ) -> abci::ResponseOfferSnapshot {
        use abci::response_offer_snapshot::Result as R;
        let format_v046 = req
            .snapshot
            .as_ref()
            .is_some_and(|s| s.format == snapshots::FORMAT_V046);
        let req = if format_v046 && req.app_version == handoff::V4 {
            // The last cosmos-sdk v0.46 block (mainnet 6,680,339) commits
            // consensus app version 4 on the app version 3 state; the v4
            // store loader adds its stores only at the next height. Restore
            // that release's state (also when it replaces an unfinished
            // restore); its first block hands off to v0.50.
            abci::RequestOfferSnapshot {
                app_version: handoff::V4 - 1,
                ..req
            }
        } else {
            req
        };
        if legacy::is_v046(req.app_version) || self.legacy.is_some() || self.snapshot_v046.is_some()
        {
            return self.legacy_offer_snapshot(req);
        }
        if format_v046 {
            // cosmos-sdk v0.50 snapshots are format 3 only. Reject only this
            // snapshot: format 2 is valid at v0.46 heights and at the v4
            // hand-off height offered in the same state sync.
            return abci::ResponseOfferSnapshot {
                result: R::Reject as i32,
            };
        }
        let result = match (&mut self.snapshots, req.snapshot) {
            (None, _) => R::Abort,
            (Some(_), None) => R::Reject,
            (Some(manager), Some(s)) => {
                match snapshots::Snapshot::from_abci(
                    s.height,
                    s.format,
                    s.chunks,
                    s.hash,
                    &s.metadata,
                )
                .and_then(|snapshot| manager.begin_restore(snapshot))
                {
                    Ok(()) => {
                        let release = Release::executing(req.app_version);
                        let v10_stores = release.has_fibre();
                        // A snapshot of the last v9 block offered at app
                        // version 10 lacks the v10 stores; pinned Go v10
                        // aborts that restore too (devnet-conformance
                        // `go_upgrade_snapshot_restore_boundary`).
                        let mut optional: Vec<&'static str> = Vec::new();
                        if !v10_stores {
                            optional.extend(stores::ADDED_IN_V10);
                        }
                        // Stores of the v8 store loader (`zkism`); app
                        // versions 4 to 6 have none.
                        let v8_stores = stores::ADDED_IN_V8
                            .iter()
                            .map(|name| (*name, release.has_store(name)));
                        if adds_release_stores_on_upgrade(release) {
                            optional.extend(stores::ADDED_IN_V8);
                        }
                        self.snapshot_optional_stores = optional;
                        // Only accepted offers select stores. A later offer
                        // may replace an abandoned restore of another version.
                        if self.last_height == 0 {
                            let selection = stores::ADDED_IN_V10
                                .iter()
                                .map(|name| (*name, v10_stores))
                                .chain(v8_stores);
                            for (name, wanted) in selection {
                                let mounted = self.ms.is_mounted(name);
                                let result = if !wanted && mounted {
                                    self.ms.unmount_iavl(name)
                                } else if wanted && !mounted {
                                    self.ms.mount(name, sdk::Kind::Iavl)
                                } else {
                                    Ok(())
                                };
                                if let Err(e) = result {
                                    self.snapshot_optional_stores.clear();
                                    if let Err(cleanup) = manager.abort_restore() {
                                        tracing::error!(error = %cleanup, "failed to abort snapshot restore");
                                    }
                                    tracing::error!(store = name, error = %e, "failed to select snapshot stores");
                                    return abci::ResponseOfferSnapshot {
                                        result: R::Abort as i32,
                                    };
                                }
                            }
                        }
                        R::Accept
                    }
                    Err(snapshots::Error::UnknownFormat(_)) => R::RejectFormat,
                    Err(snapshots::Error::InvalidMetadata(e)) => {
                        tracing::error!(error = %e, "rejecting invalid snapshot");
                        R::Reject
                    }
                    Err(e) => {
                        tracing::error!(error = %e, "failed to restore snapshot");
                        R::Abort
                    }
                }
            }
        };
        abci::ResponseOfferSnapshot {
            result: result as i32,
        }
    }

    /// `ApplySnapshotChunk`. After the last chunk the app resumes from the
    /// restored height.
    pub fn apply_snapshot_chunk(
        &mut self,
        req: abci::RequestApplySnapshotChunk,
    ) -> abci::ResponseApplySnapshotChunk {
        use abci::response_apply_snapshot_chunk::Result as R;
        let abort = || abci::ResponseApplySnapshotChunk {
            result: R::Abort as i32,
            ..Default::default()
        };
        let Some(manager) = &mut self.snapshots else {
            return abort();
        };
        if self.snapshot_v046.is_some() {
            return self.legacy_apply_snapshot_chunk(req);
        }
        let optional = self.snapshot_optional_stores.clone();
        match manager.restore_chunk_with_optional_iavl(self.ms.root_mut(), &req.chunk, &optional) {
            Ok(done) => {
                if let Some(id) = done {
                    self.snapshot_optional_stores.clear();
                    // Optional stores the snapshot did not carry were
                    // unmounted from the root store.
                    self.ms.forget_unmounted_iavl();
                    tracing::info!(height = id.version, "restored state-sync snapshot");
                    if let Err(e) = self.load_committed_state() {
                        tracing::error!(error = %e, "failed to load restored state");
                        return abort();
                    }
                    if let Err(e) = self.restore_execution_version() {
                        tracing::error!(error = %e, "failed to select restored execution version");
                        return abort();
                    }
                    self.check_header = self.init_check_header();
                    if let Err(e) = self.mount_upgrade_stores() {
                        tracing::error!(error = %e, "failed to mount restored upgrade stores");
                        return abort();
                    }
                }
                abci::ResponseApplySnapshotChunk {
                    result: R::Accept as i32,
                    ..Default::default()
                }
            }
            Err(snapshots::Error::ChunkHashMismatch(_)) => abci::ResponseApplySnapshotChunk {
                result: R::Retry as i32,
                refetch_chunks: vec![req.index],
                reject_senders: vec![req.sender],
            },
            Err(e) => {
                self.snapshot_optional_stores.clear();
                if let Err(cleanup) = manager.abort_restore() {
                    tracing::error!(error = %cleanup, "failed to abort snapshot restore");
                }
                tracing::error!(error = %e, "failed to restore snapshot");
                abort()
            }
        }
    }
}

/// `executeTxsPhased`: every tx's ante handler first, then every surviving
/// tx's messages. Ante writes persist even when the messages fail.
/// Appends the `mode` attribute (indexed) to every event.
fn with_mode(events: &mut [abci::Event], mode: &str) {
    for e in events {
        e.attributes.push(abci::EventAttribute {
            key: "mode".into(),
            value: mode.into(),
            index: true,
        });
    }
}

/// `BaseApp.extractSigners`: the bech32 addresses of the signer infos'
/// public keys (nil on any error).
fn extract_signers(decode: tx::DecodeFn, tx_bytes: &[u8]) -> Vec<String> {
    if !sdk::version::release(0).sets_tx_result_signers() {
        return Vec::new();
    }
    let Ok(tx) = decode(tx_bytes) else {
        return Vec::new();
    };
    let Ok(sigs) = x_ante::txview::signatures_v2(&tx) else {
        return Vec::new();
    };
    let mut out = Vec::with_capacity(sigs.len());
    for s in sigs {
        let Some(pk) = s.pub_key else {
            return Vec::new();
        };
        match pk.address() {
            Ok(a) => out.push(x_ante::txview::bytes_to_bech32(&a)),
            Err(_) => return Vec::new(),
        }
    }
    out
}

fn execute_txs_phased(ctx: &mut Context<'_>, txs: &[Vec<u8>]) -> Vec<abci::ExecTxResult> {
    let mut results: Vec<Option<abci::ExecTxResult>> = vec![None; txs.len()];
    let mut prepared: Vec<Option<tx::Prepared>> = Vec::with_capacity(txs.len());
    for (i, raw) in txs.iter().enumerate() {
        if txpipe::decode_tx(raw).is_err() {
            // comet expects a result for every tx, even undecodable ones.
            results[i] = Some(tx::error_result(
                &sdk::error::sdk::tx_decode(""),
                0,
                0,
                Vec::new(),
            ));
            prepared.push(None);
            continue;
        }
        let (p, res) = tx::run_ante(ctx, raw, txpipe::decode_tx, txpipe::ante, false);
        match res {
            Ok(()) => prepared.push(Some(p)),
            Err(e) => {
                let mut r = tx::exec_result(&p, Err(e));
                r.signers = extract_signers(txpipe::decode_tx, raw);
                results[i] = Some(r);
                prepared.push(None);
            }
        }
    }
    for (i, p) in prepared.iter_mut().enumerate() {
        if let Some(p) = p {
            let res = tx::run_msgs(ctx, p, true);
            let mut r = tx::exec_result(p, res);
            r.signers = extract_signers(txpipe::decode_tx, &p.tx_bytes);
            results[i] = Some(r);
        }
    }
    // Go runs every tx on its own copy of the finalize-block context, so
    // the end blockers see the block context's infinite gas meter and no
    // tx bytes. Without this reset they inherited the last tx's meter: a
    // passed gov proposal executed in EndBlock after a nearly exhausted
    // tx failed with "out of gas" and halted the Rust nodes (soak).
    ctx.gas = kvstore::GasMeter::infinite();
    ctx.tx_bytes.clear();
    results.into_iter().map(Option::unwrap_or_default).collect()
}

// Charge the capped amount even on failure. The recovered SDK error
// reports the original transaction meter, including any overrun.
fn charge_block_gas(
    block: &mut kvstore::BlockGas,
    gas: &kvstore::GasMeter,
    gas_wanted: u64,
) -> Result<()> {
    if block.consume(gas.consumed_to_limit()) {
        return Ok(());
    }
    Err(sdk::error::sdk::out_of_gas(format!(
        "out of gas in location: block gas meter; gasWanted: {gas_wanted}, gasUsed: {}",
        gas.consumed()
    )))
}

/// cosmos-sdk v0.52.8 (celestia-app v9) `FinalizeBlock`: `deliverTx` per
/// tx (`runTx`: ante, then messages), with the block gas meter of a finite
/// `block.max_gas` (`getBlockGasMeter`; `-1`/`0` means infinite).
fn execute_txs_sequential(ctx: &mut Context<'_>, txs: &[Vec<u8>]) -> Vec<abci::ExecTxResult> {
    let max_gas = ctx
        .consensus_params
        .block
        .as_ref()
        .map_or(-1, |b| b.max_gas);
    let mut block_gas = kvstore::BlockGas::new(max_gas);
    let mut results = Vec::with_capacity(txs.len());
    for raw in txs {
        if txpipe::decode_tx_v9(raw).is_err() {
            results.push(tx::error_result(
                &sdk::error::sdk::tx_decode(""),
                0,
                0,
                Vec::new(),
            ));
            continue;
        }
        let signers = extract_signers(txpipe::decode_tx_v9, raw);
        // `runTx`: "only run the tx if there is block gas remaining".
        if block_gas.is_out_of_gas() {
            let mut r = tx::error_result(
                &sdk::error::sdk::out_of_gas("no block gas left to run tx"),
                0,
                0,
                Vec::new(),
            );
            r.signers = signers;
            results.push(r);
            continue;
        }
        let (mut p, res) = tx::run_ante(ctx, raw, txpipe::decode_tx_v9, txpipe::ante, false);
        let mut r = if let Err(e) = res {
            let e = charge_block_gas(&mut block_gas, &p.gas, p.gas_wanted)
                .err()
                .unwrap_or(e);
            // A failed ante handler returns no events.
            tx::error_result(
                &e,
                as_i64(p.gas_wanted),
                as_i64(p.gas.consumed()),
                Vec::new(),
            )
        } else {
            let gas_wanted = p.gas_wanted;
            // Gate a successful message branch before writing it. If the
            // messages failed, the gate was skipped and we charge here.
            let mut charged = false;
            let mut res = tx::run_msgs_gated(ctx, &mut p, true, |gas| {
                charged = true;
                charge_block_gas(&mut block_gas, gas, gas_wanted)
            });
            if !charged {
                res = charge_block_gas(&mut block_gas, &p.gas, gas_wanted).and(res);
            }
            tx::exec_result(&p, res)
        };
        r.signers = signers;
        results.push(r);
    }
    ctx.gas = kvstore::GasMeter::infinite();
    ctx.tx_bytes.clear();
    results
}

#[expect(
    clippy::cast_possible_wrap,
    reason = "Go reports gas as int64(uint64), which wraps the same way"
)]
const fn as_i64(v: u64) -> i64 {
    v as i64
}

fn multistore_timestamp(t: &protobuf_wkt::Timestamp) -> prost_types::Timestamp {
    prost_types::Timestamp {
        seconds: t.seconds,
        nanos: t.nanos,
    }
}

fn sdk_empty_hash() -> Vec<u8> {
    // sha256 of the empty commit info (version 0).
    vec![
        0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9,
        0x24, 0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52,
        0xb8, 0x55,
    ]
}

/// Thread-safe ABCI adapter.
#[derive(Debug, Default)]
pub struct AbciApp {
    inner: Arc<Mutex<App>>,
}

impl AbciApp {
    /// Wraps an app.
    #[must_use]
    pub fn new(app: App) -> Self {
        Self {
            inner: Arc::new(Mutex::new(app)),
        }
    }

    /// Wraps an app shared with other in-process users (the consensus
    /// node's block executor and mempool connections).
    #[must_use]
    pub fn from_shared(app: Arc<Mutex<App>>) -> Self {
        Self { inner: app }
    }

    /// The shared app.
    #[must_use]
    pub fn shared(&self) -> Arc<Mutex<App>> {
        Arc::clone(&self.inner)
    }
}

fn exception(e: &SdkError) -> response::Value {
    response::Value::Exception(ResponseException {
        error: e.log.clone(),
    })
}

#[cfg(feature = "bridge")]
impl AbciApp {
    /// Resolve a utia balance and verify the two store proofs against the next header's app hash.
    pub fn verified_balance(
        &self,
        address: &[u8],
        height: i64,
        app_hash: &[u8],
    ) -> std::result::Result<String, String> {
        if height < 1 {
            return Err("no prior committed state".into());
        }
        let key = utia_balance_key(address);
        let response = query::query(
            &self.inner,
            &abci::RequestQuery {
                path: "/store/bank/key".into(),
                data: key.clone(),
                height,
                prove: true,
            },
        )
        .map_err(|_| "poisoned app lock")?;
        verify_bank_balance_response(&key, height, app_hash, response)
    }
}

/// Construct the bank store key used in a proved utia balance request.
#[cfg(feature = "bridge")]
#[must_use]
pub fn utia_balance_key(address: &[u8]) -> Vec<u8> {
    x_bank::balance_key(address, "utia")
}

/// Authenticate a bank value or its absence against the sampled successor header.
#[cfg(feature = "bridge")]
pub fn verify_bank_balance_response(
    key: &[u8],
    height: i64,
    app_hash: &[u8],
    response: abci::ResponseQuery,
) -> std::result::Result<String, String> {
    use ics23_proofs::{
        CommitmentOp, PROOF_OP_IAVL_COMMITMENT, PROOF_OP_SIMPLE_MERKLE_COMMITMENT, ProofOp,
    };
    if response.code != 0 || response.height != height {
        return Err(format!("bank query failed at {height}: {}", response.log));
    }
    let ops = response.proof_ops.ok_or("missing bank proof")?.ops;
    if ops.len() != 2 {
        return Err("expected bank and multistore proofs".into());
    }
    let mut value = response.value.clone();
    for (op, (kind, expected_key)) in ops.into_iter().zip([
        (PROOF_OP_IAVL_COMMITMENT, key),
        (PROOF_OP_SIMPLE_MERKLE_COMMITMENT, b"bank".as_slice()),
    ]) {
        if op.key != expected_key || op.r#type != kind {
            return Err("unexpected bank proof path".into());
        }
        let commitment = CommitmentOp::from_proof_op(ProofOp {
            field_type: op.r#type,
            key: op.key,
            data: op.data,
        })
        .map_err(|e| e.to_string())?;
        let args = [value.as_slice()];
        let roots = commitment
            .run(if value.is_empty() { &[] } else { &args })
            .map_err(|e| e.to_string())?;
        let [root] = roots.as_slice() else {
            return Err("invalid bank proof root".into());
        };
        value = root.to_vec();
    }
    if value != app_hash {
        return Err("bank proof does not match header app hash".into());
    }
    if response.value.is_empty() {
        return Ok("0".into());
    }
    if !response.value.iter().all(u8::is_ascii_digit) {
        return Err("invalid utia balance".into());
    }
    String::from_utf8(response.value).map_err(|e| e.to_string())
}

impl Application for AbciApp {
    fn handle_envelope(&self, request: request::Value) -> Option<response::Value> {
        let request::Value::Query(req) = request else {
            return Some(self.handle(request));
        };
        if let Some(resp) = node_services::abci_query(self, &req) {
            return Some(response::Value::Query(resp));
        }
        // The lock is held only to prepare the query (see `query`).
        match query::query_response(&self.inner, &req) {
            Ok(response) => response.map(response::Value::Query),
            Err(_) => Some(response::Value::Exception(ResponseException {
                error: "poisoned".into(),
            })),
        }
    }

    fn handle(&self, request: request::Value) -> response::Value {
        // celestia-core-backed queries run outside the lock (see
        // `node_services`).
        if let request::Value::Query(r) = &request
            && let Some(resp) = node_services::abci_query(self, r)
        {
            return response::Value::Query(resp);
        }
        // Any other query holds the lock only while it is prepared.
        if let request::Value::Query(r) = &request {
            return match query::query(&self.inner, r) {
                Ok(response) => response::Value::Query(response),
                Err(_) => response::Value::Exception(ResponseException {
                    error: "poisoned".into(),
                }),
            };
        }
        let Ok(mut app) = self.inner.lock() else {
            return response::Value::Exception(ResponseException {
                error: "poisoned".into(),
            });
        };
        match request {
            request::Value::Echo(e) => {
                response::Value::Echo(abci::ResponseEcho { message: e.message })
            }
            request::Value::Info(_) => response::Value::Info(app.info()),
            request::Value::InitChain(r) => app
                .init_chain(r)
                .map_or_else(|e| exception(&e), response::Value::InitChain),
            request::Value::FinalizeBlock(r) => app
                .finalize_block(r)
                .map_or_else(|e| exception(&e), response::Value::FinalizeBlock),
            request::Value::Commit(_) => app
                .commit()
                .map_or_else(|e| exception(&e), response::Value::Commit),
            request::Value::PrepareProposal(r) => app
                .prepare_proposal(&r)
                .map_or_else(|e| exception(&e), response::Value::PrepareProposal),
            request::Value::ProcessProposal(r) => app
                .process_proposal(&r)
                .map_or_else(|e| exception(&e), response::Value::ProcessProposal),
            request::Value::CheckTx(r) => app.check_tx(&r).map_or_else(
                |error| response::Value::Exception(ResponseException { error }),
                response::Value::CheckTx,
            ),
            request::Value::Query(r) => response::Value::Query(app.query(&r)),
            request::Value::QuerySequence(r) => {
                response::Value::QuerySequence(app.query_sequence(&r.signer))
            }
            request::Value::ListSnapshots(_) => {
                response::Value::ListSnapshots(app.list_snapshots())
            }
            request::Value::LoadSnapshotChunk(r) => {
                response::Value::LoadSnapshotChunk(app.load_snapshot_chunk(&r))
            }
            request::Value::OfferSnapshot(r) => {
                response::Value::OfferSnapshot(app.offer_snapshot(r))
            }
            request::Value::ApplySnapshotChunk(r) => {
                response::Value::ApplySnapshotChunk(app.apply_snapshot_chunk(r))
            }
            other => response::Value::Exception(ResponseException {
                error: format!("unsupported request {other:?}"),
            }),
        }
    }
}

#[cfg(test)]
mod finalize_gas_tests {
    use super::*;
    use celestia_proto::Any;
    use celestia_proto::cosmos::auth::v1beta1::{BaseAccount, Params as AuthParams};
    use celestia_proto::cosmos::bank::v1beta1::MsgSend;
    use celestia_proto::cosmos::base::v1beta1::Coin as PbCoin;
    use celestia_proto::cosmos::tx::v1beta1::{
        AuthInfo, Fee, ModeInfo, SignDoc, SignerInfo, TxBody, TxRaw, mode_info,
    };
    use prost::Message as _;

    /// DIRECT-signed MsgSend messages from a funded account on chain "test",
    /// sequence 0.
    fn signed_sends(ctx: &mut Context<'_>, count: usize, gas_limit: u64) -> Vec<u8> {
        signed_msgs(ctx, gas_limit, |from| {
            let send = Any::pack(&MsgSend {
                from_address: from.into(),
                to_address: x_auth::bech32(&[7; 20]).unwrap_or_default(),
                amount: vec![PbCoin {
                    denom: "utia".into(),
                    amount: "10".into(),
                }],
            });
            vec![send; count]
        })
    }

    /// The messages that `build` returns for the address of a funded account,
    /// DIRECT-signed by it on chain "test", sequence 0.
    fn signed_msgs(
        ctx: &mut Context<'_>,
        gas_limit: u64,
        build: impl FnOnce(&str) -> Vec<Any>,
    ) -> Vec<u8> {
        let sk = crypto::secp256k1::secret_key_from_secret(b"end-block-gas");
        let pk = crypto::secp256k1::public_key_from_secret_key(&sk).unwrap_or([0; 33]);
        let addr = crypto::secp256k1::address(&pk).to_vec();
        let ok = |r: Result<()>| assert!(r.is_ok(), "failed to initialize signed send fixture");
        ok(x_auth::set_params(
            ctx,
            &AuthParams {
                max_memo_characters: 256,
                tx_sig_limit: 7,
                tx_size_cost_per_byte: 10,
                sig_verify_cost_ed25519: 590,
                sig_verify_cost_secp256k1: 1000,
            },
        ));
        ok(x_auth::get_module_account(ctx, x_auth::FEE_COLLECTOR).map(|_| ()));
        let account_number = x_auth::next_account_number(ctx).unwrap_or_default();
        ok(x_auth::set_account(
            ctx,
            &x_auth::Account::Base(BaseAccount {
                address: x_auth::bech32(&addr).unwrap_or_default(),
                pub_key: None,
                account_number,
                sequence: 0,
            }),
        ));
        ok(x_bank::set_params(
            ctx,
            celestia_proto::cosmos::bank::v1beta1::Params {
                default_send_enabled: true,
                ..Default::default()
            },
        ));
        ok(x_bank::set_balance(
            ctx,
            &addr,
            &sdk::coins::Coin::new("utia", 1_000_000),
        ));
        ok(ctx.set(
            "minfee",
            b"params".to_vec(),
            celestia_proto::celestia::minfee::v1::Params {
                network_min_gas_price: "1000000000000".into(),
            }
            .encode_to_vec(),
        ));
        let body = TxBody {
            messages: build(&x_auth::bech32(&addr).unwrap_or_default()),
            ..Default::default()
        };
        let mut key = vec![0x0a, 33];
        key.extend_from_slice(&pk);
        let auth = AuthInfo {
            signer_infos: vec![SignerInfo {
                public_key: Some(Any {
                    type_url: "/cosmos.crypto.secp256k1.PubKey".into(),
                    value: key,
                }),
                mode_info: Some(ModeInfo {
                    sum: Some(mode_info::Sum::Single(mode_info::Single { mode: 1 })),
                }),
                sequence: 0,
            }],
            fee: Some(Fee {
                amount: vec![PbCoin {
                    denom: "utia".into(),
                    amount: "2000".into(),
                }],
                gas_limit,
                ..Default::default()
            }),
            ..Default::default()
        };
        let (body_bytes, auth_info_bytes) = (body.encode_to_vec(), auth.encode_to_vec());
        let doc = SignDoc {
            body_bytes: body_bytes.clone(),
            auth_info_bytes: auth_info_bytes.clone(),
            chain_id: "test".into(),
            account_number,
        };
        let sig = crypto::secp256k1::sign(&sk, &doc.encode_to_vec()).unwrap_or([0; 64]);
        TxRaw {
            body_bytes,
            auth_info_bytes,
            signatures: vec![sig.to_vec()],
        }
        .encode_to_vec()
    }

    /// The first ante failure costs one unit, filling a one-unit block.
    /// Its own gas error survives. The second transaction cannot start.
    #[test]
    fn failed_ante_fills_the_block_at_the_transaction_cap() {
        let mut app = App::new();
        let header = Header {
            chain_id: "test".into(),
            height: 5,
            ..Default::default()
        };
        let mut ctx = Context::new(&mut app.ms, header, ExecMode::Finalize);
        ctx.consensus_params.block.get_or_insert_default().max_gas = 1;
        let tx = signed_sends(&mut ctx, 1, 1);
        let results = execute_txs_sequential(&mut ctx, &[tx.clone(), tx]);
        assert_eq!(results.len(), 2);
        assert_eq!(results[0].code, 11, "{}", results[0].log);
        assert!(results[0].gas_used > 1);
        assert!(!results[0].log.contains("block gas meter"));
        assert_eq!(results[1].code, 11);
        assert!(results[1].log.contains("no block gas left to run tx"));
        assert_eq!(results[1].gas_used, 0);
    }

    /// A failed transaction can exhaust both meters. Go puts its full
    /// usage in the error log while charging the transaction limit.
    #[test]
    fn block_overrun_charges_the_cap_but_reports_actual_usage() {
        let mut block = kvstore::BlockGas::new(10);
        assert!(block.consume(6));
        let mut gas = kvstore::GasMeter::new(5);
        assert!(gas.consume(7, "send").is_err());
        let error = charge_block_gas(&mut block, &gas, 5).unwrap_err();
        assert_eq!(block.consumed(), 11);
        assert_eq!(error.code, 11);
        assert!(
            error
                .log
                .contains("block gas meter; gasWanted: 5, gasUsed: 7")
        );
    }

    /// Regression (soak, 2026-10-14): after the tx phase the block context
    /// must hold an infinite gas meter again, not the last tx's limited one.
    /// EndBlock work (here: executing a passed gov proposal) ran out of gas
    /// on Rust nodes only and halted them.
    /// cosmos-sdk v1.29.4-sdk-v0.50.14 (celestia-app v4.1.0) never sets
    /// `ExecTxResult.Signers`; v1.31.0-sdk-v0.50.14 (v5.0.12) on do.
    #[test]
    fn tx_result_signers_follow_the_release() {
        let mut app = App::new();
        let header = Header {
            chain_id: "test".into(),
            height: 5,
            ..Default::default()
        };
        let mut ctx = Context::new(&mut app.ms, header, ExecMode::Finalize);
        let tx = signed_sends(&mut ctx, 1, 100_000);
        let prev = sdk::version::app_version();
        for (version, set) in [(4, false), (5, true), (10, true)] {
            sdk::version::set_app_version(version);
            let signers = extract_signers(txpipe::decode_tx, &tx);
            assert_eq!(signers.len(), usize::from(set), "v{version}");
        }
        sdk::version::set_app_version(prev);
    }

    #[test]
    fn end_block_context_gets_an_infinite_gas_meter() {
        let mut app = App::new();
        let header = Header {
            chain_id: "test".into(),
            height: 5,
            ..Default::default()
        };
        let mut ctx = Context::new(&mut app.ms, header, ExecMode::Finalize);
        let tx = signed_sends(&mut ctx, 1, 100_000);
        let results = execute_txs_phased(&mut ctx, std::slice::from_ref(&tx));
        assert_eq!(results.len(), 1);
        assert_eq!(results[0].code, 0, "{}", results[0].log);
        assert_eq!(results[0].gas_wanted, 100_000);
        assert_eq!(
            ctx.gas.limit(),
            None,
            "block context meter must be infinite"
        );
        assert_eq!(ctx.gas.consumed(), 0);
        assert!(ctx.tx_bytes.is_empty());
    }

    /// Info reports the limits of the running release. After a governance
    /// upgrade to v12, `Version.App` in the state can still be older.
    #[test]
    fn info_reports_the_block_limits_of_the_running_release() {
        let mut app = App::new();
        app.execution_version = Some(12);
        assert!(app.app_version() < 12);
        assert_eq!(app.info().block_limits, msg_count::block_limits(12));
        app.execution_version = Some(11);
        assert_eq!(app.info().block_limits, None);
    }

    /// Usage goes to the mempool from v12, for txs that the limits count,
    /// on the first check only (Go `CheckTx`).
    #[test]
    fn check_tx_reports_usage_from_v12() {
        let usage = |version, r#type: abci::CheckTxType| {
            let mut app = App::new();
            app.execution_version = Some(version);
            let header = Header {
                chain_id: "test".into(),
                height: 5,
                ..Default::default()
            };
            app.check_header = header.clone();
            let mut ctx = Context::new(&mut app.ms, header, ExecMode::Check);
            ctx.consensus_params.version = Some(VersionParams { app: version });
            let tx = signed_sends(&mut ctx, 2, 200_000);
            x_blob::set_params(
                &mut ctx,
                &celestia_proto::celestia::blob::v1::Params {
                    gas_per_blob_byte: 8,
                    gov_max_square_size: 128,
                },
            )
            .unwrap();
            drop(ctx);
            let response = app
                .check_tx(&abci::RequestCheckTx {
                    tx,
                    r#type: r#type.into(),
                })
                .unwrap();
            assert_eq!(response.code, 0, "{}", response.log);
            response.usage
        };
        assert_eq!(usage(11, abci::CheckTxType::New), None);
        assert_eq!(
            usage(12, abci::CheckTxType::New),
            Some(abci::TxUsage {
                sdk_gas: 200_000,
                sdk_messages: 2,
                zk_proof_messages: 0,
                ism_signatures: 0,
            })
        );
        assert_eq!(
            usage(12, abci::CheckTxType::Recheck),
            Some(abci::TxUsage::default())
        );
    }

    /// The ante chain rejects a multisig ISM of 101 validators at v12 only.
    #[test]
    fn finalize_limits_multisig_ism_validators_from_v12() {
        use celestia_proto::hyperlane::core::interchain_security::v1::MsgCreateMessageIdMultisigIsm;
        for (app_version, validator_count, expected) in [
            (11, 101, ("", 0)),
            (12, 100, ("", 0)),
            (12, 101, ("sdk", 18)),
        ] {
            let mut app = App::new();
            let header = Header {
                chain_id: "test".into(),
                height: 5,
                ..Default::default()
            };
            let mut ctx = Context::new(&mut app.ms, header, ExecMode::Finalize);
            ctx.consensus_params.version = Some(VersionParams { app: app_version });
            let tx = signed_msgs(&mut ctx, 1_000_000, |creator| {
                vec![Any::pack(&MsgCreateMessageIdMultisigIsm {
                    creator: creator.into(),
                    validators: (0..validator_count)
                        .map(|i| format!("0x{i:040x}"))
                        .collect(),
                    threshold: 1,
                })]
            });
            let result = execute_txs_phased(&mut ctx, &[tx]).remove(0);
            assert_eq!(
                (result.codespace.as_str(), result.code),
                expected,
                "v{app_version}: {}",
                result.log
            );
        }
    }

    #[test]
    fn finalize_charges_for_additional_sdk_messages_from_v12() {
        let gas_used = |app_version, message_count| {
            let mut app = App::new();
            let header = Header {
                chain_id: "test".into(),
                height: 5,
                ..Default::default()
            };
            let mut ctx = Context::new(&mut app.ms, header, ExecMode::Finalize);
            ctx.consensus_params.version = Some(VersionParams { app: app_version });
            let tx = signed_sends(&mut ctx, message_count, 200_000);
            let result = execute_txs_phased(&mut ctx, &[tx]).remove(0);
            assert_eq!(result.code, 0, "{}", result.log);
            result.gas_used
        };
        assert_eq!(gas_used(12, 1), gas_used(11, 1));
        assert_eq!(gas_used(12, 2), gas_used(11, 2) + 20_000);
    }
}

#[cfg(test)]
mod abci_dispatch_tests {
    use super::*;

    /// ADR 0012: the application API targets celestia-app v11.0.0, the
    /// release Mainnet runs.
    #[test]
    fn the_api_targets_the_release_mainnet_runs() {
        assert_eq!(COMPATIBILITY_VERSION, "11.0.0");
    }

    /// `NodeOptions::v2_upgrade_height` sets the v1 to v2 upgrade height;
    /// leaving it unset keeps the one already set.
    #[test]
    fn node_options_set_the_v2_upgrade_height() {
        let mut app = App::new();
        app.set_node_options(NodeOptions {
            v2_upgrade_height: Some(1200),
            ..NodeOptions::default()
        });
        assert_eq!(app.v2_upgrade_height, Some(1200));
        app.set_node_options(NodeOptions::default());
        assert_eq!(app.v2_upgrade_height, Some(1200));
    }

    /// Guards against the dispatch arms being dropped in a merge: every
    /// request celestia-core sends during normal block production must be
    /// answered with its own response type, never an exception.
    #[test]
    fn proposal_requests_are_dispatched() {
        let app = AbciApp::new(App::new());
        let r = app.handle(request::Value::PrepareProposal(
            abci::RequestPrepareProposal {
                height: 1,
                ..Default::default()
            },
        ));
        assert!(matches!(r, response::Value::PrepareProposal(_)), "{r:?}");
        let r = app.handle(request::Value::ProcessProposal(
            abci::RequestProcessProposal {
                height: 1,
                ..Default::default()
            },
        ));
        assert!(matches!(r, response::Value::ProcessProposal(_)), "{r:?}");
        // A non-canonical BlobTx (type id + unknown field): rejected with a
        // CheckTx response (app/11147), not an exception.
        let r = app.handle(request::Value::CheckTx(abci::RequestCheckTx {
            tx: b"\x1a\x04BLOB\x78\x01".to_vec(),
            ..Default::default()
        }));
        assert!(matches!(r, response::Value::CheckTx(_)), "{r:?}");
        let r = app.handle(request::Value::Query(abci::RequestQuery::default()));
        assert!(matches!(r, response::Value::Query(_)), "{r:?}");
    }
}

#[cfg(test)]
mod node_options_tests {
    use super::*;

    fn commit_v9_plan(home: &Path, plan: &celestia_proto::cosmos::upgrade::v1beta1::Plan) {
        let mut app = App::open_with(home, AppOptions::default()).expect("open app");
        for name in stores::ADDED_IN_V10 {
            app.ms.unmount_iavl(name).expect("unmount v10 store");
        }
        let header = Header {
            height: 1,
            ..Header::default()
        };
        let mut ctx = Context::new(&mut app.ms, header, ExecMode::Finalize);
        x_consensus::set_params(
            &mut ctx,
            &ConsensusParams {
                version: Some(VersionParams { app: 9 }),
                ..Default::default()
            },
        )
        .expect("set v9 consensus version");
        x_upgrade::schedule_upgrade(&mut ctx, plan).expect("schedule plan");
        drop(ctx);
        app.ms.flush().expect("flush v9 plan");
        app.ms.commit().expect("commit v9 plan");
    }

    fn v10_options(home: &Path) -> AppOptions {
        AppOptions {
            node: NodeOptions {
                home: Some(home.to_owned()),
                ..Default::default()
            },
            ..Default::default()
        }
    }

    #[test]
    fn authenticated_governance_upgrade_activates_and_persists_v10_execution() {
        let home = tempfile::tempdir().expect("temporary app home");
        let plan = celestia_proto::cosmos::upgrade::v1beta1::Plan {
            name: "v10".into(),
            height: 2,
            info: "governance upgrade".into(),
            ..Default::default()
        };
        commit_v9_plan(home.path(), &plan);
        dump_upgrade_info(home.path(), plan.height, &plan).expect("write upgrade info");

        let mut activated =
            App::open_with(home.path(), v10_options(home.path())).expect("activate v10");
        assert_eq!(activated.execution_version(), upgrades::APP_VERSION);
        assert_eq!(activated.info().app_version, 9);
        for name in stores::ADDED_IN_V10 {
            assert!(activated.ms.is_mounted(name), "{name} must be mounted");
        }
        assert_eq!(
            activated
                .ms
                .root()
                .get_metadata(EXECUTION_VERSION_KEY)
                .expect("read execution metadata"),
            Some(upgrades::APP_VERSION.to_be_bytes().to_vec())
        );

        let mut ctx = Context::new(
            &mut activated.ms,
            Header {
                height: 2,
                ..Default::default()
            },
            ExecMode::Finalize,
        );
        x_upgrade::clear_upgrade_plan(&mut ctx).expect("clear applied plan");
        drop(ctx);
        activated.ms.flush().expect("flush cleared plan");
        activated.ms.commit().expect("persist activation");
        drop(activated);
        std::fs::remove_file(home.path().join("data/upgrade-info.json"))
            .expect("remove consumed upgrade info");

        let reopened = App::open_with(home.path(), v10_options(home.path()))
            .expect("reopen activated app without plan");
        assert_eq!(reopened.execution_version(), upgrades::APP_VERSION);
        assert_eq!(reopened.info().app_version, 9);
        for name in stores::ADDED_IN_V10 {
            assert!(reopened.ms.is_mounted(name), "{name} must survive restart");
        }
    }

    /// A governance-only `v11` plan (consensus version still 10): the
    /// bundled release is not activated at the commit before, so the v10
    /// execution halts at the upgrade block with an explicit message. A
    /// restart authenticates the upgrade info it wrote and runs v11.
    #[test]
    fn governance_only_bundled_plan_halts_with_a_restart_message() {
        let home = tempfile::tempdir().unwrap();
        let plan = celestia_proto::cosmos::upgrade::v1beta1::Plan {
            name: "v11".into(),
            height: 2,
            ..Default::default()
        };
        let mut app = App::open_with(home.path(), AppOptions::default()).unwrap();
        let mut ctx = Context::new(
            &mut app.ms,
            Header {
                height: 1,
                ..Default::default()
            },
            ExecMode::Finalize,
        );
        x_consensus::set_params(
            &mut ctx,
            &ConsensusParams {
                version: Some(VersionParams { app: 10 }),
                ..Default::default()
            },
        )
        .unwrap();
        x_upgrade::schedule_upgrade(&mut ctx, &plan).unwrap();
        drop(ctx);
        app.ms.flush().unwrap();
        app.ms.commit().unwrap();
        drop(app);
        let embedded = || {
            let mut options = v10_options(home.path());
            options.node.activate_bundled_upgrades = true;
            options
        };
        let mut app = App::open_with(home.path(), embedded()).unwrap();
        assert_eq!(app.execution_version(), 10);
        let err = app
            .finalize_block(abci::RequestFinalizeBlock {
                height: 2,
                ..Default::default()
            })
            .unwrap_err();
        assert!(is_upgrade_needed(&err.log), "{}", err.log);
        assert!(
            err.log.ends_with(
                "plan v11 found without a signalled app version; restart the node to run the bundled v11 release"
            ),
            "{}",
            err.log
        );
        assert!(home.path().join("data/upgrade-info.json").exists());
        drop(app);
        let app = App::open_with(home.path(), embedded()).unwrap();
        assert_eq!(app.execution_version(), 11);
        assert_eq!(app.info().last_block_height, 1);
    }

    #[test]
    fn authenticated_v11_patch_upgrade_persists_its_execution_version() {
        let home = tempfile::tempdir().unwrap();
        let plan = celestia_proto::cosmos::upgrade::v1beta1::Plan {
            name: "v11".into(),
            height: 2,
            ..Default::default()
        };
        let mut app = App::open_with(home.path(), AppOptions::default()).unwrap();
        let mut ctx = Context::new(
            &mut app.ms,
            Header {
                height: 1,
                ..Default::default()
            },
            ExecMode::Finalize,
        );
        x_consensus::set_params(
            &mut ctx,
            &ConsensusParams {
                version: Some(VersionParams { app: 11 }),
                ..Default::default()
            },
        )
        .unwrap();
        x_upgrade::schedule_upgrade(&mut ctx, &plan).unwrap();
        drop(ctx);
        app.ms.flush().unwrap();
        app.ms.commit().unwrap();
        drop(app);
        let pending = App::open_with(home.path(), v10_options(home.path())).unwrap();
        assert_eq!(pending.info().app_version, 11);
        assert_eq!(pending.execution_version(), 10);
        drop(pending);
        dump_upgrade_info(home.path(), 2, &plan).unwrap();
        let mut app = App::open_with(home.path(), v10_options(home.path())).unwrap();
        assert_eq!(app.execution_version(), 11);
        assert!(app.upgrade_store_height.is_none(), "v11 adds no stores");
        let mut ctx = Context::new(&mut app.ms, Header::default(), ExecMode::Finalize);
        x_upgrade::clear_upgrade_plan(&mut ctx).unwrap();
        drop(ctx);
        app.ms.flush().unwrap();
        app.ms.commit().unwrap();
        drop(app);
        std::fs::remove_file(home.path().join("data/upgrade-info.json")).unwrap();
        let app = App::open_with(home.path(), v10_options(home.path())).unwrap();
        assert_eq!(app.execution_version(), 11);
    }

    #[test]
    fn completed_v11_plan_identifies_release_without_local_metadata() {
        let home = tempfile::tempdir().unwrap();
        let mut app = App::open_with(home.path(), AppOptions::default()).unwrap();
        let mut ctx = Context::new(
            &mut app.ms,
            Header {
                height: 1,
                ..Header::default()
            },
            ExecMode::Finalize,
        );
        x_upgrade::set_module_version_map(&mut ctx, modules::VERSION_MAP.iter().copied()).unwrap();
        let plan = celestia_proto::cosmos::upgrade::v1beta1::Plan {
            name: "v11".into(),
            height: 1,
            ..Default::default()
        };
        x_upgrade::apply_upgrade(&mut ctx, &upgrades::Handlers::at(11), &plan).unwrap();
        drop(ctx);
        app.ms.flush().unwrap();
        app.ms.commit().unwrap();
        drop(app);
        let app = App::open_with(home.path(), AppOptions::default()).unwrap();
        assert_eq!(app.execution_version(), 11);
    }

    #[test]
    fn governance_upgrade_info_must_match_the_committed_next_plan() {
        let home = tempfile::tempdir().expect("temporary app home");
        let plan = celestia_proto::cosmos::upgrade::v1beta1::Plan {
            name: "v10".into(),
            height: 2,
            ..Default::default()
        };
        commit_v9_plan(home.path(), &plan);
        dump_upgrade_info(home.path(), 3, &plan).expect("write mismatched upgrade info");

        let Err(err) = App::open_with(home.path(), v10_options(home.path())) else {
            panic!("mismatched upgrade info must fail closed");
        };
        assert!(
            err.log
                .contains("v10 upgrade info does not match the committed plan at next height 2"),
            "{}",
            err.log
        );
    }

    /// The main (v0.50) app never runs a genesis at app versions 1 to 3:
    /// app version 1 goes to the cosmos-sdk v0.46 driver on the v1 store
    /// set, app versions 2 and 3 fail with a not-supported error (they no
    /// longer run as v9 on a v0.50 store set).
    #[test]
    fn main_app_does_not_run_sdk_v046_app_versions() {
        let genesis: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../conformance/fixtures/devnet/empty/genesis.json"
        ))
        .unwrap();
        for version in 1..=3 {
            let home = tempfile::tempdir().unwrap();
            let mut app = App::open(home.path()).unwrap();
            let res = app.init_chain(abci::RequestInitChain {
                chain_id: genesis["chain_id"].as_str().unwrap().into(),
                consensus_params: Some(ConsensusParams {
                    version: Some(VersionParams { app: version }),
                    ..Default::default()
                }),
                app_state_bytes: serde_json::to_vec(&genesis["app_state"]).unwrap(),
                ..Default::default()
            });
            let e = res.unwrap_err();
            if version == 1 {
                // The v1 InitChainer ran on the v1 store set and rejected
                // this v0.50 genesis; the v0.50 stores are mounted again.
                assert!(!app.is_sdk_v046_state(), "v1");
                assert!(!app.ms.is_mounted("qgb"), "v1");
            } else {
                assert!(e.log.contains("not supported"), "v{version}: {}", e.log);
            }
            assert!(app.ms.is_mounted(x_consensus::STORE_KEY), "v{version}");
        }
    }

    /// A genesis at app version 4 (5) commits celestia-app v4.1.0's
    /// (v5.0.12's) store set (no `zkism`) and its module version map (no
    /// interchain accounts or forwarding; `capability` only in v5).
    #[test]
    fn v4_genesis_commits_the_v4_store_set_and_version_map() {
        let genesis: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../conformance/fixtures/devnet/empty/genesis.json"
        ))
        .unwrap();
        // celestia-app v5.0.12's module manager adds the capability module,
        // v6.4.x's the interchain accounts module.
        for version in [4, 5, 6] {
            let home = tempfile::tempdir().unwrap();
            let mut app = App::open(home.path()).unwrap();
            app.init_chain(abci::RequestInitChain {
                chain_id: genesis["chain_id"].as_str().unwrap().into(),
                consensus_params: Some(ConsensusParams {
                    version: Some(VersionParams { app: version }),
                    ..Default::default()
                }),
                app_state_bytes: serde_json::to_vec(&genesis["app_state"]).unwrap(),
                ..Default::default()
            })
            .unwrap();
            app.finalize_block(abci::RequestFinalizeBlock {
                height: 1,
                time: Some(protobuf_wkt::Timestamp {
                    seconds: 1_700_000_000,
                    nanos: 0,
                }),
                ..Default::default()
            })
            .unwrap();
            app.commit().unwrap();
            let mut committed: Vec<String> = app
                .ms
                .root()
                .last_commit_info()
                .unwrap()
                .store_infos
                .iter()
                .map(|s| s.name.clone())
                .collect();
            committed.sort();
            let mut want: Vec<String> = Release::for_app_version(version)
                .unwrap()
                .stores
                .iter()
                .map(|s| (*s).to_owned())
                .collect();
            want.sort();
            assert_eq!(committed, want, "v{version}");
            let versions: Vec<(String, u64)> = app
                .ms
                .range(x_upgrade::STORE_KEY, Some(&[0x02]), Some(&[0x03]), false)
                .unwrap()
                .into_iter()
                .map(|(k, v)| {
                    (
                        String::from_utf8(k[1..].to_vec()).unwrap(),
                        u64::from_be_bytes(v[..].try_into().unwrap()),
                    )
                })
                .collect();
            let mut want: Vec<(String, u64)> = upgrades::v4::VERSION_MAP
                .iter()
                .map(|(n, v)| ((*n).to_owned(), *v))
                .collect();
            if version >= 5 {
                want.push(("capability".to_owned(), 1));
            }
            if version >= 6 {
                want.push(("interchainaccounts".to_owned(), 3));
            }
            want.sort();
            assert_eq!(versions, want, "v{version}");
            // celestia-app v4.1.0 and v5.0.12 have no ICA module: the
            // genesis's `interchainaccounts` section writes nothing.
            let icahost = app
                .ms
                .range(x_icahost::STORE_KEY, None, None, false)
                .unwrap();
            assert_eq!(icahost.is_empty(), version < 6, "v{version}");
        }
    }

    #[test]
    fn explicit_genesis_restores_release_and_check_header() {
        let genesis: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../conformance/fixtures/devnet/empty/genesis.json"
        ))
        .unwrap();
        let time = protobuf_wkt::Timestamp {
            seconds: 1_700_000_000,
            nanos: 123,
        };
        for version in [11, 12] {
            let home = tempfile::tempdir().unwrap();
            let mut app = App::open(home.path()).unwrap();
            app.init_chain(abci::RequestInitChain {
                chain_id: genesis["chain_id"].as_str().unwrap().into(),
                time: Some(protobuf_wkt::Timestamp {
                    seconds: time.seconds - 1,
                    nanos: 0,
                }),
                consensus_params: Some(ConsensusParams {
                    version: Some(VersionParams { app: version }),
                    ..Default::default()
                }),
                app_state_bytes: serde_json::to_vec(&genesis["app_state"]).unwrap(),
                ..Default::default()
            })
            .unwrap();
            app.finalize_block(abci::RequestFinalizeBlock {
                height: 1,
                time: Some(time),
                ..Default::default()
            })
            .unwrap();
            app.commit().unwrap();
            let info = app.info();
            drop(app);
            let reopened = App::open(home.path()).unwrap();
            assert_eq!(reopened.info(), info);
            assert_eq!(reopened.execution_version(), version);
            assert_eq!(
                reopened.check_header.chain_id,
                genesis["chain_id"].as_str().unwrap()
            );
            if version == 12 {
                assert_eq!(reopened.check_header.height, info.last_block_height);
                assert_eq!(reopened.check_header.time, time);
            } else {
                assert_eq!(reopened.check_header.height, 0);
                assert_eq!(reopened.check_header.time.seconds, -62_135_596_800);
            }
        }
    }

    /// A snapshot read does not borrow the app or require the consensus lock.
    #[test]
    fn detached_snapshot_reads_published_files() {
        let home = tempfile::tempdir().unwrap();
        let mut source = App::open(home.path()).unwrap();
        source.ms.flush().unwrap();
        source.ms.commit().unwrap();
        let manager = source.snapshot_manager().unwrap();
        let snapshot = manager.create(source.ms.root(), 1).unwrap();
        let expected = manager
            .load_chunk(snapshot.height, snapshot.format, 0)
            .unwrap()
            .unwrap();
        let reader = source.snapshot_reader();
        drop(source);
        assert_eq!(reader.list_snapshots().snapshots.len(), 1);
        let chunk = reader.load_snapshot_chunk(&abci::RequestLoadSnapshotChunk {
            height: snapshot.height,
            format: snapshot.format,
            chunk: 0,
        });
        assert_eq!(chunk.chunk, expected);
    }

    #[test]
    fn v12_snapshot_uses_local_genesis_and_preserves_release_on_restart() {
        let source_home = tempfile::tempdir().unwrap();
        let mut source = App::open(source_home.path()).unwrap();
        let mut ctx = Context::new(&mut source.ms, Header::default(), ExecMode::Finalize);
        x_consensus::set_params(
            &mut ctx,
            &ConsensusParams {
                version: Some(VersionParams { app: 12 }),
                ..Default::default()
            },
        )
        .unwrap();
        drop(ctx);
        source.ms.flush().unwrap();
        source.ms.commit().unwrap();
        let manager = source.snapshot_manager().unwrap();
        let snapshot = manager.create(source.ms.root(), 1).unwrap();
        for genesis_version in [Some(12), None] {
            let home = tempfile::tempdir().unwrap();
            let mut dest = App::open_with(
                home.path(),
                AppOptions {
                    chain_id: Some("v12-test".into()),
                    genesis_app_version: genesis_version,
                    ..Default::default()
                },
            )
            .unwrap();
            let offer = dest.offer_snapshot(abci::RequestOfferSnapshot {
                snapshot: Some(abci::Snapshot {
                    height: snapshot.height,
                    format: snapshot.format,
                    chunks: snapshot.chunks,
                    hash: snapshot.hash.clone(),
                    metadata: snapshot.metadata_bytes(),
                }),
                app_version: 12,
                ..Default::default()
            });
            assert_eq!(
                offer.result,
                abci::response_offer_snapshot::Result::Accept as i32
            );
            for index in 0..snapshot.chunks {
                let chunk = manager
                    .load_chunk(snapshot.height, snapshot.format, index)
                    .unwrap()
                    .unwrap();
                let reply = dest.apply_snapshot_chunk(abci::RequestApplySnapshotChunk {
                    index,
                    chunk,
                    ..Default::default()
                });
                let result = if genesis_version.is_none() && index + 1 == snapshot.chunks {
                    abci::response_apply_snapshot_chunk::Result::Abort
                } else {
                    abci::response_apply_snapshot_chunk::Result::Accept
                };
                assert_eq!(reply.result, result as i32);
            }
            if genesis_version.is_some() {
                assert_eq!(dest.execution_version(), 12);
                assert_eq!(dest.check_header.height, 1);
                drop(dest);
                assert_eq!(App::open(home.path()).unwrap().execution_version(), 12);
            }
        }
    }

    #[test]
    fn pending_v12_signal_does_not_select_v12_execution_on_reopen() {
        let home = tempfile::tempdir().unwrap();
        let mut app = App::open(home.path()).unwrap();
        let mut ctx = Context::new(&mut app.ms, Header::default(), ExecMode::Finalize);
        x_consensus::set_params(
            &mut ctx,
            &ConsensusParams {
                version: Some(VersionParams { app: 12 }),
                ..Default::default()
            },
        )
        .unwrap();
        x_upgrade::schedule_upgrade(
            &mut ctx,
            &celestia_proto::cosmos::upgrade::v1beta1::Plan {
                name: "v12".into(),
                height: 2,
                ..Default::default()
            },
        )
        .unwrap();
        drop(ctx);
        app.ms.flush().unwrap();
        app.ms.commit().unwrap();
        drop(app);
        let reopened = App::open(home.path()).unwrap();
        assert_eq!(reopened.app_version(), 12);
        assert_eq!(reopened.execution_version(), 10);
    }

    #[test]
    fn unsupported_execution_metadata_fails_closed() {
        let home = tempfile::tempdir().expect("temporary app home");
        let mut app = App::open_with(home.path(), AppOptions::default()).expect("open app");
        app.ms
            .root_mut()
            .set_metadata(EXECUTION_VERSION_KEY, 13u64.to_be_bytes().to_vec());
        app.ms.commit().expect("commit invalid metadata fixture");
        drop(app);
        let Err(err) = App::open_with(home.path(), AppOptions::default()) else {
            panic!("unsupported execution metadata must fail closed");
        };
        assert_eq!(
            err.log,
            "unsupported node-local execution version 13: internal logic error"
        );
    }

    #[test]
    fn pre_upgrade_snapshot_restore_runs_authenticated_store_loader() {
        let source_home = tempfile::tempdir().expect("source app home");
        let plan = celestia_proto::cosmos::upgrade::v1beta1::Plan {
            name: "v10".into(),
            height: 2,
            info: "snapshot boundary".into(),
            ..Default::default()
        };
        commit_v9_plan(source_home.path(), &plan);
        let source =
            App::open_with(source_home.path(), AppOptions::default()).expect("open source");
        let snapshot_dir = tempfile::tempdir().expect("source snapshots");
        let source_manager =
            snapshots::Manager::new(snapshot_dir.path(), snapshots::SnapshotOptions::default())
                .expect("source snapshot manager");
        let snapshot = source_manager
            .create(source.ms.root(), 1)
            .expect("create U-1 snapshot");

        let destination_home = tempfile::tempdir().expect("destination app home");
        let mut destination = App::open_with(
            destination_home.path(),
            v10_options(destination_home.path()),
        )
        .expect("open empty destination");
        dump_upgrade_info(destination_home.path(), plan.height, &plan)
            .expect("write matching upgrade info");
        let offer = destination.offer_snapshot(abci::RequestOfferSnapshot {
            snapshot: Some(abci::Snapshot {
                height: snapshot.height,
                format: snapshot.format,
                chunks: snapshot.chunks,
                hash: snapshot.hash.clone(),
                metadata: snapshot.metadata_bytes(),
            }),
            app_hash: Vec::new(),
            app_version: 9,
        });
        assert_eq!(
            offer.result,
            abci::response_offer_snapshot::Result::Accept as i32
        );
        for index in 0..snapshot.chunks {
            let chunk = source_manager
                .load_chunk(snapshot.height, snapshot.format, index)
                .expect("load snapshot chunk")
                .expect("snapshot chunk exists");
            let applied = destination.apply_snapshot_chunk(abci::RequestApplySnapshotChunk {
                index,
                chunk,
                sender: String::new(),
            });
            assert_eq!(
                applied.result,
                abci::response_apply_snapshot_chunk::Result::Accept as i32
            );
        }
        assert_eq!(destination.last_height, 1);
        assert_eq!(destination.execution_version(), upgrades::APP_VERSION);
        assert_eq!(destination.info().app_version, 9);
        for name in stores::ADDED_IN_V10 {
            assert!(destination.ms.is_mounted(name), "{name} must be mounted");
        }
    }

    /// A snapshot that a celestia-app v4.1.0 to v6.4.x node writes has no
    /// `zkism` store, including v6.4.x's at the v6 -> v8 handoff height,
    /// whose consensus app version is already 8. Its restore selects the
    /// store set of the release: no `zkism` for 4 to 6, and for 8 the store
    /// loader adds it at the next height.
    #[test]
    fn pre_v8_snapshots_restore_without_zkism() {
        for app_version in [6, 8] {
            let source_home = tempfile::tempdir().expect("source app home");
            let mut source =
                App::open_with(source_home.path(), AppOptions::default()).expect("open source");
            for name in stores::ADDED_IN_V10.iter().chain(&["zkism"]) {
                source.ms.unmount_iavl(name).expect("unmount store");
            }
            let header = Header {
                height: 1,
                ..Header::default()
            };
            let mut ctx = Context::new(&mut source.ms, header, ExecMode::Finalize);
            x_consensus::set_params(
                &mut ctx,
                &ConsensusParams {
                    version: Some(VersionParams { app: app_version }),
                    ..Default::default()
                },
            )
            .expect("set consensus version");
            drop(ctx);
            source.ms.flush().expect("flush");
            source.ms.commit().expect("commit");
            let snapshot_dir = tempfile::tempdir().expect("source snapshots");
            let manager =
                snapshots::Manager::new(snapshot_dir.path(), snapshots::SnapshotOptions::default())
                    .expect("source snapshot manager");
            let snapshot = manager
                .create(source.ms.root(), 1)
                .expect("create snapshot");

            let destination_home = tempfile::tempdir().expect("destination app home");
            let mut destination = App::open_with(
                destination_home.path(),
                v10_options(destination_home.path()),
            )
            .expect("open empty destination");
            let offer = destination.offer_snapshot(abci::RequestOfferSnapshot {
                snapshot: Some(abci::Snapshot {
                    height: snapshot.height,
                    format: snapshot.format,
                    chunks: snapshot.chunks,
                    hash: snapshot.hash.clone(),
                    metadata: snapshot.metadata_bytes(),
                }),
                app_hash: Vec::new(),
                app_version,
            });
            assert_eq!(
                offer.result,
                abci::response_offer_snapshot::Result::Accept as i32,
                "v{app_version}"
            );
            for index in 0..snapshot.chunks {
                let chunk = manager
                    .load_chunk(snapshot.height, snapshot.format, index)
                    .expect("load snapshot chunk")
                    .expect("snapshot chunk exists");
                let applied = destination.apply_snapshot_chunk(abci::RequestApplySnapshotChunk {
                    index,
                    chunk,
                    sender: String::new(),
                });
                assert_eq!(
                    applied.result,
                    abci::response_apply_snapshot_chunk::Result::Accept as i32,
                    "v{app_version}"
                );
            }
            assert_eq!(destination.last_height, 1, "v{app_version}");
            assert_eq!(destination.info().app_version, app_version);
            assert_eq!(
                destination.ms.is_mounted("zkism"),
                app_version == 8,
                "v{app_version}"
            );
        }
    }

    #[test]
    fn v050_app_versions_reject_format_2_snapshots_alone() {
        // celestia-app v4 and later restore format 3 only; format 2 at app
        // version 4 is the v3 state of the hand-off height. Only the offered
        // snapshot is rejected: format 2 stays valid at other heights of the
        // same state sync (RejectFormat would drop them all).
        for app_version in [5, 6, 8, 9, 10] {
            let home = tempfile::tempdir().expect("app home");
            let mut app = App::open_with(home.path(), AppOptions::default()).expect("open app");
            let chunk_hash = hash::sha256(b"chunk").to_vec();
            let snapshot = snapshots::Snapshot {
                height: 1,
                format: snapshots::FORMAT_V046,
                chunks: 1,
                hash: chunk_hash.clone(),
                chunk_hashes: vec![chunk_hash],
            };
            let offered = app.offer_snapshot(abci::RequestOfferSnapshot {
                snapshot: Some(abci::Snapshot {
                    height: snapshot.height,
                    format: snapshot.format,
                    chunks: snapshot.chunks,
                    hash: snapshot.hash.clone(),
                    metadata: snapshot.metadata_bytes(),
                }),
                app_version,
                ..Default::default()
            });
            assert_eq!(
                offered.result,
                abci::response_offer_snapshot::Result::Reject as i32,
                "app version {app_version}"
            );
        }
    }

    /// A second format 2 offer at app version 4 replaces an unfinished
    /// hand-off restore (Go restarts state sync with another snapshot).
    #[test]
    fn handoff_snapshot_offer_replaces_an_unfinished_restore() {
        let home = tempfile::tempdir().expect("app home");
        let mut app = App::open_with(home.path(), AppOptions::default()).expect("open app");
        for height in [1, 2] {
            let chunk_hash = hash::sha256(b"chunk").to_vec();
            let snapshot = snapshots::Snapshot {
                height,
                format: snapshots::FORMAT_V046,
                chunks: 1,
                hash: chunk_hash.clone(),
                chunk_hashes: vec![chunk_hash],
            };
            let offered = app.offer_snapshot(abci::RequestOfferSnapshot {
                snapshot: Some(abci::Snapshot {
                    height: snapshot.height,
                    format: snapshot.format,
                    chunks: snapshot.chunks,
                    hash: snapshot.hash.clone(),
                    metadata: snapshot.metadata_bytes(),
                }),
                app_version: 4,
                ..Default::default()
            });
            assert_eq!(
                offered.result,
                abci::response_offer_snapshot::Result::Accept as i32,
                "offer at {height}"
            );
        }
    }

    #[test]
    fn terminal_snapshot_error_abandons_restore() {
        let home = tempfile::tempdir().expect("destination app home");
        let mut app = App::open_with(home.path(), AppOptions::default()).expect("open app");
        let chunk = b"authenticated chunk".to_vec();
        let chunk_hash = hash::sha256(&chunk).to_vec();
        let snapshot = snapshots::Snapshot {
            height: 1,
            format: snapshots::CURRENT_FORMAT,
            chunks: 1,
            hash: chunk_hash.clone(),
            chunk_hashes: vec![chunk_hash],
        };
        let offered = app.offer_snapshot(abci::RequestOfferSnapshot {
            snapshot: Some(abci::Snapshot {
                height: snapshot.height,
                format: snapshot.format,
                chunks: snapshot.chunks,
                hash: snapshot.hash.clone(),
                metadata: snapshot.metadata_bytes(),
            }),
            app_version: 9,
            ..Default::default()
        });
        assert_eq!(
            offered.result,
            abci::response_offer_snapshot::Result::Accept as i32
        );

        let restore_dir = snapshot_dir(home.path()).join("restore");
        std::fs::remove_dir_all(&restore_dir).expect("induce terminal restore I/O error");
        let applied = app.apply_snapshot_chunk(abci::RequestApplySnapshotChunk {
            chunk,
            ..Default::default()
        });
        assert_eq!(
            applied.result,
            abci::response_apply_snapshot_chunk::Result::Abort as i32
        );
        assert!(!app.snapshots.as_ref().expect("manager").restoring());
        assert!(!restore_dir.exists());
    }

    #[test]
    fn persistent_reopen_applies_upgrade_skip_to_pre_block() {
        let home = tempfile::tempdir().expect("temporary app home");
        let mut app = App::open_with(home.path(), AppOptions::default()).expect("open app");
        let plan = celestia_proto::cosmos::upgrade::v1beta1::Plan {
            name: "unknown-v11".into(),
            height: 2,
            info: "operator override".into(),
            ..Default::default()
        };
        {
            let header = Header {
                height: 1,
                ..Header::default()
            };
            let mut ctx = Context::new(&mut app.ms, header, ExecMode::Finalize);
            x_upgrade::schedule_upgrade(&mut ctx, &plan).expect("schedule plan");
        }
        app.ms.flush().expect("flush scheduled plan");
        app.ms.commit().expect("commit scheduled plan");
        drop(app);

        let options = AppOptions {
            node: NodeOptions {
                unsafe_skip_upgrades: vec![2],
                ..Default::default()
            },
            ..Default::default()
        };
        let mut reopened = App::open_with(home.path(), options).expect("reopen app");
        let execution_version = reopened.execution_version();
        let header = Header {
            height: 2,
            ..Header::default()
        };
        let mut ctx = Context::new(&mut reopened.ms, header, ExecMode::Finalize);
        assert!(
            !modules::pre_block(
                &mut ctx,
                "upgrade",
                execution_version,
                &mut reopened.upgrade,
            )
            .expect("skip due plan")
        );
        assert_eq!(
            x_upgrade::get_upgrade_plan(&mut ctx).expect("query current plan"),
            None
        );
        assert_eq!(
            x_upgrade::get_done_height(&mut ctx, "unknown-v11").expect("query applied plan"),
            0
        );
    }
}

/// `BaseApp.InitChain` (cosmos-sdk v0.52.12, as celestia-app v11.0.0 pins
/// it): when the request lists validators, InitGenesis must return the
/// same set, compared after sorting each list by public key.
#[cfg(test)]
mod init_chain_validator_tests {
    use super::*;
    use abci::ValidatorUpdate;
    use celestia_proto::celestia_core_proto::tendermint::crypto::{PublicKey, public_key::Sum};
    use legacy::check_genesis_validators;

    pub(super) fn genesis_request(
        app_version: u64,
        validators: Vec<ValidatorUpdate>,
    ) -> abci::RequestInitChain {
        let genesis: serde_json::Value = serde_json::from_str(include_str!(
            "../../../../conformance/fixtures/devnet/empty/genesis.json"
        ))
        .expect("devnet genesis");
        abci::RequestInitChain {
            chain_id: genesis["chain_id"].as_str().expect("chain id").into(),
            consensus_params: Some(ConsensusParams {
                version: Some(VersionParams { app: app_version }),
                ..Default::default()
            }),
            validators,
            app_state_bytes: serde_json::to_vec(&genesis["app_state"]).expect("app state"),
            ..Default::default()
        }
    }

    fn init(app_version: u64, validators: Vec<ValidatorUpdate>) -> Result<ResponseInitChain> {
        App::new().init_chain(genesis_request(app_version, validators))
    }

    fn ed25519(key: u8, power: i64) -> ValidatorUpdate {
        ValidatorUpdate {
            pub_key: Some(PublicKey {
                sum: Some(Sum::Ed25519(vec![key; 32])),
            }),
            power,
        }
    }

    /// The validator the devnet genesis's gentx creates.
    fn genesis_validators(app_version: u64) -> Vec<ValidatorUpdate> {
        let vals = init(app_version, Vec::new())
            .expect("InitChain without request validators")
            .validators;
        assert_eq!(vals.len(), 1);
        vals
    }

    /// The app versions the main (v0.50) app runs a genesis at.
    const VERSIONS: [u64; 3] = [4, 10, 11];

    #[test]
    fn matching_request_validators_are_accepted() {
        for v in VERSIONS {
            let vals = genesis_validators(v);
            let res = init(v, vals.clone()).expect("matching validators");
            assert_eq!(res.validators, vals, "v{v}");
        }
    }

    #[test]
    fn a_different_power_fails_like_go() {
        for v in VERSIONS {
            let mut vals = genesis_validators(v);
            vals[0].power += 1;
            let e = init(v, vals).unwrap_err();
            assert_eq!(e.log, "genesisValidators[0] != req.Validators[0] ", "v{v}");
            assert_eq!((e.codespace, e.code), ("undefined", 1), "v{v}");
        }
    }

    #[test]
    fn a_different_public_key_fails_like_go() {
        for v in VERSIONS {
            let power = genesis_validators(v)[0].power;
            let e = init(v, vec![ed25519(7, power)]).unwrap_err();
            assert_eq!(e.log, "genesisValidators[0] != req.Validators[0] ", "v{v}");
        }
    }

    #[test]
    fn a_different_length_fails_like_go() {
        for v in VERSIONS {
            let mut vals = genesis_validators(v);
            vals.push(ed25519(7, 1));
            let e = init(v, vals).unwrap_err();
            assert_eq!(
                e.log, "len(RequestInitChain.Validators) != len(GenesisValidators) (2 != 1)",
                "v{v}"
            );
        }
    }

    /// Go's `ValidatorUpdates` order: public keys without a key type
    /// first, then ed25519 before secp256k1, then the key bytes; a missing
    /// public key equals an empty one (gogoproto's non-nullable field).
    #[test]
    fn validators_sort_and_compare_as_go_does() {
        let secp = |k: u8| ValidatorUpdate {
            pub_key: Some(PublicKey {
                sum: Some(Sum::Secp256k1(vec![k; 33])),
            }),
            power: 1,
        };
        let none = ValidatorUpdate {
            pub_key: None,
            power: 1,
        };
        let empty = ValidatorUpdate {
            pub_key: Some(PublicKey { sum: None }),
            power: 1,
        };
        let mut returned = vec![secp(1), ed25519(9, 1), empty.clone(), ed25519(2, 1)];
        check_genesis_validators(
            &[ed25519(2, 1), secp(1), none, ed25519(9, 1)],
            &mut returned,
        )
        .expect("same set");
        assert_eq!(
            returned,
            vec![empty, ed25519(2, 1), ed25519(9, 1), secp(1)],
            "InitChain returns the validators sorted, as Go sorts them in place"
        );
        let mut returned = vec![ed25519(1, 1), ed25519(2, 1)];
        let e =
            check_genesis_validators(&[ed25519(1, 1), ed25519(2, 2)], &mut returned).unwrap_err();
        assert_eq!(e.log, "genesisValidators[1] != req.Validators[1] ");
        let mut returned = vec![ed25519(1, 1)];
        check_genesis_validators(&[], &mut returned).expect("no request validators");
    }

    /// Without request validators, InitChain returns InitGenesis's list as
    /// it is (no sort).
    #[test]
    fn empty_request_validators_skip_the_check() {
        let mut returned = vec![ed25519(2, 1), ed25519(1, 1)];
        check_genesis_validators(&[], &mut returned).expect("no check");
        assert_eq!(returned, vec![ed25519(2, 1), ed25519(1, 1)]);
    }
}
