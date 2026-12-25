//! The block sync reactor (`blocksync/reactor.go`).
//!
//! Serving: `StatusRequest` / `BlockRequest` are answered from the
//! [`BlockStore`] (with the extended commit when vote extensions are
//! enabled at that height). Syncing: [`Reactor::run_sync`] is Go's
//! `poolRoutine` — a helper thread ticks the [`BlockPool`] every 2 ms,
//! sends its block requests, disconnects peers it reports and broadcasts a
//! `StatusRequest` every 10 s, while the calling thread verifies and
//! executes blocks in order and checks every second whether to switch to
//! consensus.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, sync_channel};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use celestia_core_proto::tendermint::blocksync as bcproto;
use ctypes::{Block, ExtendedCommit, Time};
use nodestore::{BlockExecutor, BlockStore, State, StateStore};
use p2p::{ChannelDescriptor, Envelope, Peer, WeakSwitch};

use crate::lookahead::{self, Lookahead};
use crate::msgs::{self, BLOCKSYNC_CHANNEL, MAX_MSG_SIZE, validate_block_sync_bytes, validate_msg};
use crate::pool::{BlockPool, BlockRequest, PeerError, REQUEST_INTERVAL};
use crate::saver::{self, Saver, Seen};
use crate::wake::Wake;

/// `trySyncIntervalMS`: the longest the executor waits for a block before
/// it looks at the pool (and its stop conditions) again.
pub const TRY_SYNC_INTERVAL: Duration = Duration::from_millis(10);
/// `statusUpdateIntervalSeconds`.
pub const STATUS_UPDATE_INTERVAL: Duration = Duration::from_secs(10);
/// `switchToConsensusIntervalSeconds`.
pub const SWITCH_TO_CONSENSUS_INTERVAL: Duration = Duration::from_secs(1);
/// `ReactorIncomingMessageQueueSize`.
pub const REACTOR_INCOMING_MESSAGE_QUEUE_SIZE: usize = 100;
// Keep several ordinary blocks in flight, but bound the queue even when
// all requests are for large blocks. An empty queue accepts a larger block.
const BLOCK_SEND_QUEUE_BYTES: usize = 32 * 1024 * 1024;

/// While fewer peers than this can serve the pool height, peers that
/// pruned it are replaced (not in Go).
pub const SERVING_PEERS_MIN: usize = 4;
/// At most this many peers are replaced per status interval, so the node
/// keeps most of its connections (and its view of the chain height) while
/// it looks for peers that have the blocks.
pub const EVICTIONS_PER_ROUND_MAX: usize = 3;

/// What the reactor needs from the p2p layer (implemented for the
/// [`p2p::Switch`]; tests plug in an in-memory network).
pub trait Network: Send + Sync {
    /// `peer.TrySend` on the block sync channel.
    fn try_send(&self, peer: &str, msg: Vec<u8>) -> bool;
    /// Let the live connection admit a reply before loading the block.
    /// In-memory networks have no connection queue.
    fn try_reply(
        &self,
        peer: &str,
        _height: i64,
        build: &dyn Fn(usize) -> Option<Vec<u8>>,
    ) -> bool {
        build(usize::MAX).is_some_and(|msg| self.try_send(peer, msg))
    }
    /// `Switch.Broadcast` on the block sync channel.
    fn broadcast(&self, msg: Vec<u8>);
    /// `Switch.StopPeerForError`.
    fn stop_peer_for_error(&self, peer: &str, reason: &str);
    /// Disconnects a peer that is of no use to block sync so that another
    /// one takes its connection slot. Returns whether the peer was dropped;
    /// the network may keep it (persistent, unconditional or inbound).
    fn evict_peer(&self, _peer: &str, _reason: &str) -> bool {
        false
    }
    /// Records the blocks a peer said it holds (its `StatusResponse`), so
    /// that peer discovery knows which addresses hold old blocks, also
    /// after a restart.
    fn peer_range(&self, _peer: &str, _base: i64, _height: i64) {}
    /// Tells peer discovery the lowest height block sync needs (0 once it
    /// needs none): it then dials peers that hold it first and skips those
    /// that pruned it.
    fn want_height(&self, _height: i64) {}
    /// Tells peer discovery whether block sync lacks peers that hold the
    /// blocks it needs (fewer than [`SERVING_PEERS_MIN`]), so that it
    /// looks for peers faster; `false` once block sync stops.
    fn discovery_starved(&self, _starved: bool) {}
}

impl Network for WeakSwitch {
    fn try_reply(&self, peer: &str, height: i64, build: &dyn Fn(usize) -> Option<Vec<u8>>) -> bool {
        let Some(sw) = self.upgrade() else {
            return false;
        };
        sw.peers()
            .into_iter()
            .find(|p| p.id().to_string() == peer)
            .is_some_and(|p| p.try_reply(BLOCKSYNC_CHANNEL, &height.to_be_bytes(), build))
    }

    fn try_send(&self, peer: &str, msg: Vec<u8>) -> bool {
        let Some(sw) = self.upgrade() else {
            return false;
        };
        sw.peers()
            .into_iter()
            .find(|p| p.id().to_string() == peer)
            .is_some_and(|p| p.try_send(BLOCKSYNC_CHANNEL, msg))
    }

    fn broadcast(&self, msg: Vec<u8>) {
        // `Switch::broadcast` spawns on the async runtime; the sync threads
        // here are plain threads, so queue to every peer directly.
        if let Some(sw) = self.upgrade() {
            for p in sw.peers() {
                let _ = p.try_send(BLOCKSYNC_CHANNEL, msg.clone());
            }
        }
    }

    fn stop_peer_for_error(&self, peer: &str, reason: &str) {
        let Some(sw) = self.upgrade() else { return };
        if let Some(p) = sw.peers().into_iter().find(|p| p.id().to_string() == peer) {
            sw.stop_peer_for_error(&p, reason);
        }
    }

    fn evict_peer(&self, peer: &str, reason: &str) -> bool {
        let Some(sw) = self.upgrade() else {
            return false;
        };
        sw.peers()
            .into_iter()
            .find(|p| p.id().to_string() == peer)
            // No ban: the address book keeps the peer's range, and PEX
            // dials it again once block sync reaches its base.
            .is_some_and(|p| sw.evict_peer(&p, reason, Duration::ZERO))
    }

    fn peer_range(&self, peer: &str, base: i64, height: i64) {
        if let (Some(book), Ok(id)) = (
            self.upgrade().and_then(|sw| sw.addr_book()),
            peer.parse::<p2p::NodeId>(),
        ) {
            book.set_block_range(&id, base, height);
        }
    }

    fn want_height(&self, height: i64) {
        if let Some(book) = self.upgrade().and_then(|sw| sw.addr_book()) {
            book.set_wanted_height(height);
        }
    }

    fn discovery_starved(&self, starved: bool) {
        if let Some(sw) = self.upgrade() {
            sw.set_discovery_starved(starved);
        }
    }
}

/// Checks the data of a synced block whose `BlockID` already carries a
/// verified +2/3 commit from the trusted validator set.
///
/// `Some(result)` replaces `ProcessProposal` for that block; `None` defers
/// to `ProcessProposal`. The node uses this for app versions whose
/// `ProcessProposal` rules this binary does not run (historical versions):
/// it rebuilds the data square from the block's txs and compares it with
/// the committed data root.
///
/// The check must depend on the block alone. Block sync may run it on
/// another thread ahead of the state checks of that block, also before
/// the block's commit is verified, and uses the result only when every
/// check before it has passed. A peer can thus make a node run one check
/// for a block with a bad commit, after which the peer is banned.
///
/// This is by design, not a missing authentication step: the check is
/// pure and bounded by the block size limit, and running it beside commit
/// verification keeps block sync's look-ahead parallel. Serializing it
/// after the commit check was rejected (celestiaorg/celestia-rs#844).
pub trait CommittedDataCheck: Send + Sync + std::fmt::Debug {
    /// The data check of `block`, or `None` to ask the app.
    fn check(&self, block: &Block) -> Option<Result<(), String>>;
}

/// Reactor options (`ReactorOption`s and node config).
#[derive(Debug, Clone)]
pub struct ReactorOptions {
    /// `ReactorVerifyData`: ask the app (`ProcessProposal`) about every
    /// synced block (default true).
    pub verify_data: bool,
    /// With `verify_data`: a check that can replace `ProcessProposal` for
    /// committed blocks (see [`CommittedDataCheck`]). `None`: always ask
    /// the app.
    pub committed_data_check: Option<Arc<dyn CommittedDataCheck>>,
    /// Our validator address (`NewReactorWithAddr`): a node holding 1/3+
    /// of the power switches to consensus without waiting.
    pub local_addr: Option<Vec<u8>>,
    /// How often to check whether to switch to consensus.
    pub switch_to_consensus_interval: Duration,
    /// Do the work on the next block that needs no application state
    /// (part set, `BlockID`, `VerifyCommit`, committed data check) on a
    /// second thread while the current block executes, and save a
    /// verified block on a writer thread while its FinalizeBlock runs
    /// (default true). The checks and their outcomes are the same either
    /// way, and so are the states a crash can leave on disk.
    pub pipeline: bool,
}

impl Default for ReactorOptions {
    fn default() -> Self {
        Self {
            verify_data: true,
            committed_data_check: None,
            local_addr: None,
            switch_to_consensus_interval: SWITCH_TO_CONSENSUS_INTERVAL,
            pipeline: true,
        }
    }
}

/// Where block sync spent its time, summed over the applied blocks
/// (for throughput reports; execution is `apply`). The phase times are
/// those of the executor thread: work the look-ahead stage did for a block
/// is in `lookahead` instead of its phase.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SyncTimings {
    /// Blocks applied.
    pub blocks: u64,
    /// Part set + block hash (the `BlockID`).
    pub block_id: Duration,
    /// `VerifyCommit` of the successor's `LastCommit` (and the extended
    /// commit).
    pub verify_commit: Duration,
    /// `ValidateBlock` (header checks, evidence).
    pub validate: Duration,
    /// The data check (committed data root or `ProcessProposal`).
    pub verify_data: Duration,
    /// Saving the block, its parts and commit.
    pub save: Duration,
    /// `ApplyVerifiedBlock`: FinalizeBlock, Commit, state save.
    pub apply: Duration,
    /// Blocks whose part set and `BlockID` the look-ahead stage computed.
    pub prepared: u64,
    /// Blocks whose `VerifyCommit` result came from the look-ahead stage.
    pub commits_ahead: u64,
    /// Time the look-ahead stage spent on those blocks, beside the
    /// executor (not part of [`Self::total`]).
    pub lookahead: Duration,
    /// Time the block writer thread spent saving blocks beside their
    /// execution (not part of [`Self::total`]; `save` is then the hand-off
    /// and the executor's wait for the save).
    pub save_async: Duration,
}

impl SyncTimings {
    /// The time of all phases on the executor thread.
    #[must_use]
    pub fn total(&self) -> Duration {
        self.block_id
            + self.verify_commit
            + self.validate
            + self.verify_data
            + self.save
            + self.apply
    }

    /// The phase times added since `earlier` (an earlier snapshot).
    #[must_use]
    pub fn since(&self, earlier: &Self) -> Self {
        Self {
            blocks: self.blocks.saturating_sub(earlier.blocks),
            block_id: self.block_id.saturating_sub(earlier.block_id),
            verify_commit: self.verify_commit.saturating_sub(earlier.verify_commit),
            validate: self.validate.saturating_sub(earlier.validate),
            verify_data: self.verify_data.saturating_sub(earlier.verify_data),
            save: self.save.saturating_sub(earlier.save),
            apply: self.apply.saturating_sub(earlier.apply),
            prepared: self.prepared.saturating_sub(earlier.prepared),
            commits_ahead: self.commits_ahead.saturating_sub(earlier.commits_ahead),
            lookahead: self.lookahead.saturating_sub(earlier.lookahead),
            save_async: self.save_async.saturating_sub(earlier.save_async),
        }
    }

    fn per_block_ms(&self, d: Duration) -> f64 {
        #[expect(
            clippy::cast_precision_loss,
            reason = "block counts are far below 2^52, so f64 holds them exactly"
        )]
        let n = self.blocks.max(1) as f64;
        d.as_secs_f64() * 1e3 / n
    }
}

/// Why [`Reactor::run_sync`] returned.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SwitchToConsensus {
    /// Caught up (or we block the chain): consensus should take over.
    CaughtUp,
    /// The caller's stop condition fired (halt height, shutdown).
    Stopped,
}

/// The result of a block sync run.
#[derive(Debug)]
pub struct SyncOutcome {
    /// The state after the last synced block.
    pub state: State,
    /// Blocks synced in this run.
    pub blocks_synced: u64,
    /// Why the run ended.
    pub reason: SwitchToConsensus,
    /// Go's `skipWAL` argument of `SwitchToConsensus`.
    pub skip_wal: bool,
}

/// The block sync reactor.
pub struct Reactor {
    store: BlockStore,
    state_store: StateStore,
    pool: Arc<BlockPool>,
    requests_rx: Mutex<Option<Receiver<BlockRequest>>>,
    errors_rx: Mutex<Option<Receiver<PeerError>>>,
    net: Mutex<Option<Arc<dyn Network>>>,
    opts: ReactorOptions,
    syncing: AtomicBool,
    quit: AtomicBool,
    timings: Mutex<SyncTimings>,
    /// Notified when the pool stored a block.
    block_arrived: Wake,
    /// The look-ahead verification slot (served while a sync runs with
    /// `opts.pipeline`).
    lookahead: Lookahead,
    /// The block writer (served while a sync runs with `opts.pipeline`).
    saver: Saver,
}

impl std::fmt::Debug for Reactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BlockSyncReactor")
    }
}

/// Stops the look-ahead verifier and the block writer when dropped.
struct StopStages<'a>(&'a Reactor);

impl Drop for StopStages<'_> {
    fn drop(&mut self) {
        self.0.lookahead.stop();
        self.0.saver.close();
    }
}

fn now_time() -> Time {
    let d = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap_or_default();
    Time::from_unix(
        i64::try_from(d.as_secs()).unwrap_or(i64::MAX),
        i32::try_from(d.subsec_nanos()).unwrap_or(0),
    )
}

impl Reactor {
    /// Starts requests after the stored block height or the snapshot height
    /// for a bootstrapped store. A fresh chain starts at its initial height.
    pub fn new(
        state: &State,
        store: BlockStore,
        state_store: StateStore,
        offline_state_sync_height: i64,
        opts: ReactorOptions,
    ) -> Result<Self, String> {
        let mut store_height = store.height();
        if store_height == 0 {
            store_height = offline_state_sync_height;
        }
        // Snapshot bootstrap saves the seen commit at H before downloading
        // any blocks. A restart in that interval must request H+1.
        let height = state.last_block_height;
        if store_height == 0
            && height > 0
            && store.base() == 0
            && let Some(commit) = store.load_seen_commit(height).map_err(|e| e.to_string())?
            && store
                .load_block_meta(height)
                .map_err(|e| e.to_string())?
                .is_none()
        {
            ctypes::verify_commit(
                &state.chain_id,
                &state.last_validators,
                &state.last_block_id,
                height,
                &commit,
            )
            .map_err(|e| format!("invalid snapshot commit at height {height}: {e}"))?;
            store_height = height;
        }
        if height != store_height {
            return Err(format!(
                "state ({}) and store ({store_height}) height mismatch, stores were left in an inconsistent state",
                state.last_block_height
            ));
        }
        let mut start_height = store_height + 1;
        if start_height == 1 {
            start_height = state.initial_height;
        }
        let (rt, rr) = sync_channel(crate::pool::QUEUED_REQUESTS_MAX);
        let (et, er) = sync_channel(crate::pool::QUEUED_ERRORS_MAX);
        Ok(Self {
            store,
            state_store,
            pool: Arc::new(BlockPool::new(start_height, rt, et, Instant::now())),
            requests_rx: Mutex::new(Some(rr)),
            errors_rx: Mutex::new(Some(er)),
            net: Mutex::new(None),
            opts,
            syncing: AtomicBool::new(false),
            quit: AtomicBool::new(false),
            timings: Mutex::new(SyncTimings::default()),
            block_arrived: Wake::default(),
            lookahead: Lookahead::default(),
            saver: Saver::default(),
        })
    }

    /// Plugs in a network (instead of the switch from `set_switch`).
    pub fn set_network(&self, net: Arc<dyn Network>) {
        if let Ok(mut g) = self.net.lock() {
            *g = Some(net);
        }
    }

    fn net(&self) -> Option<Arc<dyn Network>> {
        self.net.lock().ok().and_then(|g| g.clone())
    }

    /// The block pool.
    #[must_use]
    pub fn pool(&self) -> &Arc<BlockPool> {
        &self.pool
    }

    /// Time spent per block sync phase so far.
    #[must_use]
    pub fn timings(&self) -> SyncTimings {
        self.timings.lock().map(|t| *t).unwrap_or_default()
    }

    /// Whether the pipeline stages hold no block and their threads are not
    /// serving (true outside [`Self::run_sync`]).
    #[doc(hidden)]
    #[must_use]
    pub fn pipeline_is_idle(&self) -> bool {
        self.lookahead.is_idle() && !self.saver.is_open()
    }

    /// Whether [`Self::run_sync`] is running.
    #[must_use]
    pub fn is_syncing(&self) -> bool {
        self.syncing.load(Ordering::SeqCst)
    }

    /// Stops a running sync (`OnStop`).
    pub fn stop(&self) {
        self.quit.store(true, Ordering::SeqCst);
        self.pool.stop();
        self.block_arrived.notify();
    }

    fn status_response(&self) -> Vec<u8> {
        msgs::status_response(self.store.base(), self.store.height())
    }

    /// `AddPeer`: sends our status; the peer joins the pool once it answers
    /// with its own.
    pub fn add_peer_id(&self, peer: &str) {
        if let Some(net) = self.net() {
            net.try_send(peer, self.status_response());
        }
    }

    /// `respondToPeer`: the block (with its extended commit when vote
    /// extensions are enabled) or `NoBlockResponse`.
    pub fn respond_to_peer(&self, height: i64, peer: &str) -> bool {
        let Some(net) = self.net() else { return false };
        net.try_reply(peer, height, &|room| self.block_reply(height, peer, room))
    }

    fn block_reply(&self, height: i64, peer: &str, room: usize) -> Option<Vec<u8>> {
        // For a nonempty queue, check the encoded size before fetching all
        // parts. Admission charges the exact wire size including the commit.
        if room < MAX_MSG_SIZE
            && let Ok(Some(meta)) = self.store.load_block_meta(height)
            && usize::try_from(meta.block_size).unwrap_or(usize::MAX) > room
        {
            return None;
        }
        let Ok(Some(block)) = self.store.load_block(height) else {
            tracing::info!(src = peer, height, "Peer asking for a block we don't have");
            return Some(msgs::no_block_response(height));
        };
        let state = match self.state_store.load() {
            Ok(Some(s)) => s,
            Ok(None) => {
                tracing::error!("loading state: no state");
                return None;
            }
            Err(e) => {
                tracing::error!(err = %e, "loading state");
                return None;
            }
        };
        let mut ext_commit = None;
        if state
            .consensus_params
            .abci
            .vote_extensions_enabled(height)
            .unwrap_or(false)
        {
            if let Ok(Some(ec)) = self.store.load_block_extended_commit(height) {
                ext_commit = Some(ec.to_proto());
            } else {
                tracing::error!(height, "found block in store with no extended commit");
                return None;
            }
        }
        let bl = match block.to_proto() {
            Ok(b) => b,
            Err(e) => {
                tracing::error!(err = %e, "could not convert msg to protobuf");
                return None;
            }
        };
        Some(msgs::encode(bcproto::message::Sum::BlockResponse(
            bcproto::BlockResponse {
                block: Some(bl),
                ext_commit,
            },
        )))
    }

    /// `Receive` for a raw message from `peer`. `Err` means the peer must
    /// be disconnected.
    pub fn receive_bytes(&self, peer: &str, bytes: &[u8]) -> Result<(), String> {
        use bcproto::message::Sum;
        validate_block_sync_bytes(bytes).map_err(|e| e.to_string())?;
        let msg = celestia_core_proto::gogo_decode::<bcproto::Message>(bytes)
            .map_err(|e| e.to_string())?;
        if let Err(e) = validate_msg(&msg) {
            tracing::error!(peer, err = %e, "Peer sent us invalid msg");
            return Err(e.to_string());
        }
        match msg.sum {
            Some(Sum::BlockRequest(m)) => {
                self.respond_to_peer(m.height, peer);
            }
            Some(Sum::BlockResponse(m)) => {
                let size = m.block.as_ref().map_or(0, prost::Message::encoded_len);
                let Some(pb) = m.block.as_ref() else {
                    tracing::error!(peer, "Peer sent us invalid block");
                    return Err("nil block".into());
                };
                let block = Block::from_proto(pb).map_err(|e| {
                    tracing::error!(peer, err = %e, "Peer sent us invalid block");
                    e.to_string()
                })?;
                let ext = match &m.ext_commit {
                    None => None,
                    Some(ec) => Some(ExtendedCommit::from_proto(ec).map_err(|e| {
                        tracing::error!(peer, err = %e, "failed to convert extended commit from proto");
                        e.to_string()
                    })?),
                };
                match self.pool.add_block(peer, block, ext, size, Instant::now()) {
                    Ok(true) => self.block_arrived.notify(),
                    // A duplicate or ignored response gives the executor
                    // nothing new to try.
                    Ok(false) => {}
                    Err(e) => tracing::error!(peer, err = %e, "failed to add block"),
                }
            }
            Some(Sum::StatusRequest(_)) => {
                if let Some(net) = self.net() {
                    net.try_send(peer, self.status_response());
                }
            }
            Some(Sum::StatusResponse(m)) => {
                if let Some(net) = self.net() {
                    net.peer_range(peer, m.base, m.height);
                }
                self.pool
                    .set_peer_range(peer, m.base, m.height, Instant::now());
            }
            Some(Sum::NoBlockResponse(m)) => {
                tracing::trace!(
                    peer,
                    height = m.height,
                    "Peer does not have requested block"
                );
                self.pool.redo_request_from(m.height, peer);
            }
            None => {}
        }
        Ok(())
    }

    /// `localNodeBlocksTheChain`.
    fn local_node_blocks_the_chain(&self, state: &State) -> bool {
        let Some(addr) = &self.opts.local_addr else {
            return false;
        };
        let Some((_, val)) = state.validators.get_by_address(addr) else {
            return false;
        };
        val.voting_power >= state.validators.total_voting_power() / 3
    }

    /// `poolRoutine`: block sync from `state` until caught up (or `stop`
    /// returns true). `exec` executes the synced blocks; `state_synced` is
    /// set when the node just state-synced (`SwitchToBlockSync`).
    ///
    /// With `switch_to_consensus == false` the node never hands over and
    /// keeps following the chain by block sync (a node without a consensus
    /// reactor); Go has no such mode (it stops when no consensus reactor
    /// is registered).
    pub fn run_sync(
        &self,
        state: State,
        exec: &mut BlockExecutor,
        state_synced: bool,
        switch_to_consensus: bool,
        stop: &mut dyn FnMut(&State) -> bool,
    ) -> Result<SyncOutcome, String> {
        let requests = self
            .requests_rx
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .ok_or("block sync already ran")?;
        let errors = self
            .errors_rx
            .lock()
            .ok()
            .and_then(|mut g| g.take())
            .ok_or("block sync already ran")?;
        let start_height = if state.last_block_height == 0 {
            state.initial_height
        } else {
            state.last_block_height + 1
        };
        self.pool.set_height(start_height);
        if let Some(net) = self.net() {
            net.want_height(start_height);
            net.discovery_starved(self.pool.peer_coverage().serving < SERVING_PEERS_MIN);
        }
        self.pool.start(Instant::now());
        self.syncing.store(true, Ordering::SeqCst);
        let ticker_done = Arc::new(AtomicBool::new(false));
        let ticker = {
            let pool = Arc::clone(&self.pool);
            let net = self.net();
            let done = Arc::clone(&ticker_done);
            std::thread::Builder::new()
                .name("blocksync-pool".into())
                .spawn(move || pool_ticker(&pool, net.as_deref(), &requests, &errors, &done))
                .map_err(|e| e.to_string())?
        };
        // The look-ahead verifier and the block writer live for this run.
        let res = std::thread::scope(|scope| {
            // Stops them when the loop returns, and also when it panics:
            // the scope would wait for the threads forever otherwise.
            let _stages = StopStages(self);
            if self.opts.pipeline {
                // Both are opened here, not by their threads: the loop may
                // be done (and the stages stopped) before a thread first
                // runs.
                self.lookahead.open();
                std::thread::Builder::new()
                    .name("blocksync-ahead".into())
                    .spawn_scoped(scope, || self.lookahead.run())
                    .map_err(|e| e.to_string())?;
                let jobs = self.saver.open();
                std::thread::Builder::new()
                    .name("blocksync-save".into())
                    .spawn_scoped(scope, move || saver::run(&self.store, &jobs))
                    .map_err(|e| e.to_string())?;
            }
            self.sync_loop(state, exec, state_synced, switch_to_consensus, stop)
        });
        self.pool.stop();
        ticker_done.store(true, Ordering::SeqCst);
        let _ = ticker.join();
        if let Some(net) = self.net() {
            net.want_height(0);
            net.discovery_starved(false);
        }
        self.syncing.store(false, Ordering::SeqCst);
        res
    }

    fn sync_loop(
        &self,
        mut state: State,
        exec: &mut BlockExecutor,
        state_synced: bool,
        switch_to_consensus: bool,
        stop: &mut dyn FnMut(&State) -> bool,
    ) -> Result<SyncOutcome, String> {
        let chain_id = state.chain_id.clone();
        let mut blocks_synced: u64 = 0;
        let mut last_hundred = Instant::now();
        let mut last_rate = 0.0f64;
        // Throughput report of the last hundred blocks: the phase times
        // since the previous report, and the time spent waiting for the
        // pool to hold the next two blocks.
        let mut reported = self.timings();
        let mut waited = Duration::ZERO;
        let initial_commit_has_extensions = state.last_block_height > 0
            && matches!(
                self.store
                    .load_block_extended_commit(state.last_block_height),
                Ok(Some(_))
            );
        let mut next_switch_check = Instant::now() + self.opts.switch_to_consensus_interval;
        let outcome = |state: State, blocks_synced: u64, reason| SyncOutcome {
            state,
            blocks_synced,
            reason,
            skip_wal: blocks_synced > 0 || state_synced,
        };
        loop {
            if self.quit.load(Ordering::SeqCst) || stop(&state) {
                return Ok(outcome(state, blocks_synced, SwitchToConsensus::Stopped));
            }
            let now = Instant::now();
            if switch_to_consensus && now >= next_switch_check {
                next_switch_check = now + self.opts.switch_to_consensus_interval;
                let (height, ..) = self.pool.get_status();
                let missing_extension = !(state.last_block_height == 0
                    || !state
                        .consensus_params
                        .abci
                        .vote_extensions_enabled(state.last_block_height)
                        .unwrap_or(false)
                    || blocks_synced > 0
                    || initial_commit_has_extensions);
                if missing_extension {
                    tracing::info!(
                        height,
                        last_block_height = state.last_block_height,
                        initial_height = state.initial_height,
                        max_peer_height = self.pool.max_peer_height(),
                        "no extended commit yet"
                    );
                } else if self.pool.is_caught_up(now) || self.local_node_blocks_the_chain(&state) {
                    tracing::info!(height, "Time to switch to consensus reactor!");
                    return Ok(outcome(state, blocks_synced, SwitchToConsensus::CaughtUp));
                }
            }
            // Read before looking at the pool: a block stored after this
            // point ends the wait below at once.
            let arrivals = self.block_arrived.seq();
            if self.try_sync_one(&mut state, exec, &chain_id, blocks_synced)? {
                blocks_synced += 1;
                if blocks_synced.is_multiple_of(100) {
                    let secs = last_hundred.elapsed().as_secs_f64().max(1e-9);
                    last_rate = 0.9 * last_rate + 0.1 * (100.0 / secs);
                    let t = self.timings();
                    let w = t.since(&reported);
                    let (height, pending, requesters) = self.pool.get_status();
                    tracing::info!(
                        height,
                        max_peer_height = self.pool.max_peer_height(),
                        blocks_per_s = last_rate,
                        block_id_ms = t.per_block_ms(t.block_id),
                        verify_commit_ms = t.per_block_ms(t.verify_commit),
                        validate_ms = t.per_block_ms(t.validate),
                        verify_data_ms = t.per_block_ms(t.verify_data),
                        save_ms = t.per_block_ms(t.save),
                        apply_ms = t.per_block_ms(t.apply),
                        window_s = secs,
                        window_wait_ms = w.per_block_ms(waited),
                        window_block_id_ms = w.per_block_ms(w.block_id),
                        window_verify_commit_ms = w.per_block_ms(w.verify_commit),
                        window_validate_ms = w.per_block_ms(w.validate),
                        window_verify_data_ms = w.per_block_ms(w.verify_data),
                        window_save_ms = w.per_block_ms(w.save),
                        window_apply_ms = w.per_block_ms(w.apply),
                        window_lookahead_ms = w.per_block_ms(w.lookahead),
                        window_save_async_ms = w.per_block_ms(w.save_async),
                        window_prepared = w.prepared,
                        window_commits_ahead = w.commits_ahead,
                        pending,
                        requesters,
                        peers = self.pool.num_peers(),
                        serving_peers = self.pool.peer_coverage().serving,
                        "Block Sync Rate"
                    );
                    reported = t;
                    waited = Duration::ZERO;
                    last_hundred = Instant::now();
                }
            } else {
                let idle = Instant::now();
                self.block_arrived.wait(arrivals, TRY_SYNC_INTERVAL);
                waited += idle.elapsed();
            }
        }
    }

    /// One iteration of the `didProcessCh` branch: verify, save and execute
    /// the block at the pool height if it and its successor are present.
    /// Returns whether a block was applied.
    pub fn try_sync_one(
        &self,
        state: &mut State,
        exec: &mut BlockExecutor,
        chain_id: &str,
        blocks_synced: u64,
    ) -> Result<bool, String> {
        let peeked = self.pool.peek_shared();
        let (Some(first), Some(second)) = (peeked.first, peeked.second) else {
            return Ok(false);
        };
        let ext_commit = peeked.ext_commit;
        if state.last_block_height > 0 && state.last_block_height + 1 != first.header.height {
            return Err(format!(
                "peeked first block has unexpected height; expected {}, got {}",
                state.last_block_height + 1,
                first.header.height
            ));
        }
        if first.header.height.checked_add(1) != Some(second.header.height) {
            return Err(format!(
                "heights of first and second block are not consecutive; expected {}, got {}",
                state.last_block_height, first.header.height
            ));
        }
        let mut t = SyncTimings::default();
        let mut mark = Instant::now();
        let mut lap = |d: &mut Duration| {
            let now = Instant::now();
            *d += now - mark;
            mark = now;
        };
        // What the look-ahead stage computed for exactly this block (taken
        // before the slot is given the next block).
        let ahead = self.lookahead.take(&first);
        // While this block is verified and executed, the look-ahead stage
        // prepares its successor: after this block the state's validators
        // are its `next_validators`.
        if self.opts.pipeline {
            self.lookahead
                .offer(&second, peeked.third.as_ref(), || lookahead::Job {
                    first: Arc::clone(&second),
                    second: peeked.third.clone(),
                    chain_id: chain_id.to_owned(),
                    vals: state.next_validators.clone(),
                    data_check: self
                        .opts
                        .committed_data_check
                        .clone()
                        .filter(|_| self.opts.verify_data),
                });
        }
        // The pool keeps its block (a peer may have to be asked again); a
        // copy is validated, saved and executed. What the look-ahead stage
        // computed for exactly this block is used below at the point where
        // it is computed otherwise.
        let (mut first, parts, id, ahead_commit, ahead_data) = if let Some(p) = ahead {
            t.prepared = 1;
            t.lookahead = p.spent;
            (p.block, p.parts, p.id, p.commit, p.data)
        } else {
            let mut block = (*first).clone();
            let (parts, id) = lookahead::part_set_and_id(&mut block);
            (block, parts, id, None, None)
        };
        let height = first.header.height;
        let (first_parts, first_id) = match (parts, id) {
            (Ok(parts), Some(id)) => (parts, id),
            (Err(e), _) => return Err(format!("failed to make part set at height {height}: {e}")),
            (Ok(_), None) => return Err(format!("no block ID at height {height}")),
        };
        let second_commit = second.last_commit.clone().unwrap_or_default();
        lap(&mut t.block_id);
        let ahead_commit = ahead_commit.and_then(|c| c.result_for(&second, &state.validators));
        t.commits_ahead = u64::from(ahead_commit.is_some());
        let mut err: Option<String> = ahead_commit
            .unwrap_or_else(|| {
                ctypes::verify_commit(
                    chain_id,
                    &state.validators,
                    &first_id,
                    height,
                    &second_commit,
                )
                .map_err(|e| e.to_string())
            })
            .err();
        lap(&mut t.verify_commit);
        if err.is_none() {
            let r = if blocks_synced == 0 {
                exec.validate_block(state, &mut first, now_time())
            } else {
                exec.validate_block_skip_last_commit(state, &mut first, now_time())
            };
            err = r.err().map(|e| e.to_string());
        }
        lap(&mut t.validate);
        let committed_check = if err.is_none() && self.opts.verify_data {
            match ahead_data {
                Some(verdict) => verdict.0,
                None => self
                    .opts
                    .committed_data_check
                    .as_ref()
                    .and_then(|c| c.check(&first)),
            }
        } else {
            None
        };
        if let Some(Err(e)) = &committed_check {
            err = Some(format!(
                "committed data of syncing block ({}) at height {height} is invalid: {e}",
                hex::encode_upper(&first_id.hash)
            ));
        }
        if err.is_none() && self.opts.verify_data && committed_check.is_none() {
            let (valid, perr) = match exec.process_proposal(&mut first, state) {
                Ok(v) => (v, None),
                Err(e) => (false, Some(e.to_string())),
            };
            if !valid {
                err = Some(format!(
                    "application has rejected syncing block ({}) at height {height}, {}",
                    hex::encode_upper(&first_id.hash),
                    perr.unwrap_or_else(|| "%!w(<nil>)".into())
                ));
            }
        }
        lap(&mut t.verify_data);
        let present_ext = ext_commit.is_some();
        let ext_enabled = state
            .consensus_params
            .abci
            .vote_extensions_enabled(height)
            .map_err(|e| e.to_string())?;
        if present_ext != ext_enabled {
            err = Some(format!(
                "non-nil extended commit must be received iff vote extensions are enabled for its height (height {height}, non-nil extended commit {present_ext}, extensions enabled {ext_enabled})"
            ));
        }
        if err.is_none()
            && ext_enabled
            && let Some(ec) = &ext_commit
        {
            err = ec.ensure_extensions(true).err().map(|e| e.to_string());
            if err.is_none() {
                err = ctypes::verify_commit(
                    chain_id,
                    &state.validators,
                    &first_id,
                    height,
                    &ec.to_commit(),
                )
                .err()
                .map(|e| e.to_string());
            }
        }
        // The extended commit check is signature verification too.
        lap(&mut t.verify_commit);
        if let Some(e) = err {
            tracing::error!(err = %e, height, "Error in validation");
            let now = Instant::now();
            let reason = format!("reactor validation error: {e}");
            let peer1 = self
                .pool
                .remove_peer_and_redo_all_peer_requests(height, now);
            let net = self.net();
            if let Some(net) = &net
                && !peer1.is_empty()
            {
                net.stop_peer_for_error(&peer1, &reason);
            }
            let peer2 = self
                .pool
                .remove_peer_and_redo_all_peer_requests(height.saturating_add(1), now);
            if let Some(net) = &net
                && !peer2.is_empty()
                && peer2 != peer1
            {
                net.stop_peer_for_error(&peer2, &reason);
            }
            return Ok(false);
        }
        self.pool.pop_request();
        let seen = if ext_enabled {
            match ext_commit {
                Some(ec) => Seen::Extended(ec),
                None => {
                    return Err(format!(
                        "failed to save block {height}: missing extended commit"
                    ));
                }
            }
        } else {
            Seen::Commit(second_commit)
        };
        let apply_err = |e: nodestore::Error| {
            format!(
                "Failed to process committed block ({height}:{}): {e}",
                hex::encode_upper(&first_id.hash)
            )
        };
        // With a block writer the save runs beside FinalizeBlock of this
        // block, and the executor waits for it before anything of this
        // height is persisted (see `saver`). Otherwise: save, then apply.
        let pending = if self.saver.is_open() {
            self.saver
                .submit(saver::Job {
                    block: first.clone(),
                    parts: first_parts,
                    seen,
                })
                .map_err(|job| (job.parts, job.seen))
        } else {
            Err((first_parts, seen))
        };
        match pending {
            Ok(pending) => {
                lap(&mut t.save);
                let mut pending = Some(pending);
                let mut joined = None;
                let mut waited = Duration::ZERO;
                let applied = exec.apply_verified_block_with(
                    state,
                    first_id.clone(),
                    &mut first,
                    &mut || {
                        let start = Instant::now();
                        let outcome = pending.take().map(saver::Pending::wait);
                        waited = start.elapsed();
                        let ok = matches!(outcome, Some((Ok(()), _)));
                        joined = outcome;
                        if ok {
                            Ok(())
                        } else {
                            Err(nodestore::Error::new("the block was not saved"))
                        }
                    },
                );
                // not reached when the execution failed before the hook
                let (saved, spent) = match (joined, pending) {
                    (Some(outcome), _) => outcome,
                    (None, Some(p)) => p.wait(),
                    (None, None) => (Err("the block writer stopped".to_owned()), Duration::ZERO),
                };
                // As on the serial path, a failed save is the error. Unlike
                // there, FinalizeBlock of this height has already run on
                // the app and is not committed. The node exits on this
                // error; `run_sync` must not be tried again on the same
                // app instance.
                saved.map_err(|e| format!("failed to save block {height}: {e}"))?;
                *state = applied.map_err(apply_err)?;
                lap(&mut t.apply);
                t.apply = t.apply.saturating_sub(waited);
                t.save += waited;
                t.save_async = spent;
            }
            Err((parts, seen)) => {
                saver::save(&self.store, &mut first, &parts, &seen)
                    .map_err(|e| format!("failed to save block {height}: {e}"))?;
                lap(&mut t.save);
                *state = exec
                    .apply_verified_block(state, first_id.clone(), &mut first)
                    .map_err(apply_err)?;
                lap(&mut t.apply);
            }
        }
        if let Ok(mut all) = self.timings.lock() {
            all.blocks += 1;
            all.block_id += t.block_id;
            all.verify_commit += t.verify_commit;
            all.validate += t.validate;
            all.verify_data += t.verify_data;
            all.save += t.save;
            all.apply += t.apply;
            all.prepared += t.prepared;
            all.commits_ahead += t.commits_ahead;
            all.lookahead += t.lookahead;
            all.save_async += t.save_async;
        }
        Ok(true)
    }

    /// Tells peer discovery the first height this reactor will sync (see
    /// [`Network::want_height`]). For a node about to block-sync: called
    /// before the switch starts, its first dials prefer the peers that it
    /// found holding these blocks in earlier runs. [`Self::run_sync`] does
    /// this too, and clears it when it returns.
    pub fn announce_wanted_height(&self) {
        if let Some(net) = self.net() {
            net.want_height(self.pool.height());
        }
    }

    /// `BroadcastStatusRequest`.
    pub fn broadcast_status_request(&self) {
        if let Some(net) = self.net() {
            net.broadcast(msgs::status_request());
        }
    }
}

/// Replaces peers that cannot serve the pool height while too few peers
/// can, and tells peer discovery whether too few can; returns how many
/// were dropped.
///
/// A node far behind the chain mostly meets peers that pruned the blocks it
/// needs. They hold the outbound slots forever (PEX only dials while a slot
/// is free), so the node is left with whatever few archive peers it found
/// first. Dropping some of them every status interval makes PEX walk the
/// address book until enough peers have the blocks.
fn evict_pruned_peers(pool: &BlockPool, net: &dyn Network) -> usize {
    let coverage = pool.peer_coverage();
    net.discovery_starved(coverage.serving < SERVING_PEERS_MIN);
    if coverage.serving >= SERVING_PEERS_MIN {
        return 0;
    }
    let pool_height = pool.height();
    let mut evicted = 0;
    for p in coverage.pruned {
        if evicted == EVICTIONS_PER_ROUND_MAX {
            break;
        }
        if !net.evict_peer(&p.id, "peer pruned the blocks block sync needs") {
            continue;
        }
        tracing::info!(
            peer = %p.id,
            base = p.base,
            height = p.height,
            pool_height,
            serving = coverage.serving,
            "Replacing peer that pruned the blocks we need"
        );
        pool.remove_peer(&p.id);
        evicted += 1;
    }
    evicted
}

/// The request / error / status goroutine plus the pool's routines.
fn pool_ticker(
    pool: &BlockPool,
    net: Option<&dyn Network>,
    requests: &Receiver<BlockRequest>,
    errors: &Receiver<PeerError>,
    done: &AtomicBool,
) {
    let mut next_status = Instant::now() + STATUS_UPDATE_INTERVAL;
    while !done.load(Ordering::SeqCst) {
        let now = Instant::now();
        pool.tick(now);
        for r in requests.try_iter() {
            let queued = net.is_some_and(|n| n.try_send(&r.peer_id, msgs::block_request(r.height)));
            if !queued {
                tracing::debug!(peer = %r.peer_id, height = r.height, "Send queue is full, drop block request");
            }
        }
        for e in errors.try_iter() {
            if let Some(n) = net {
                n.stop_peer_for_error(&e.peer_id, &e.to_string());
            }
        }
        if now >= next_status {
            next_status = now + STATUS_UPDATE_INTERVAL;
            if let Some(n) = net {
                n.want_height(pool.height());
                evict_pruned_peers(pool, n);
                n.broadcast(msgs::status_request());
            }
        }
        std::thread::sleep(REQUEST_INTERVAL);
    }
}

impl p2p::Reactor for Reactor {
    fn name(&self) -> String {
        "BLOCKSYNC".into()
    }

    fn channels(&self) -> Vec<ChannelDescriptor> {
        vec![ChannelDescriptor {
            send_queue_capacity: 1000,
            send_queue_capacity_bytes: BLOCK_SEND_QUEUE_BYTES,
            recv_buffer_capacity: 50 * 4096,
            recv_message_capacity: MAX_MSG_SIZE,
            ..ChannelDescriptor::new(BLOCKSYNC_CHANNEL, 30)
        }]
    }

    fn set_switch(&self, switch: WeakSwitch) {
        self.set_network(Arc::new(switch));
    }

    fn on_stop(&self) {
        self.stop();
    }

    fn add_peer(&self, peer: &Arc<Peer>) {
        self.add_peer_id(&peer.id().to_string());
    }

    fn remove_peer(&self, peer: &Arc<Peer>, _reason: &str) {
        self.pool.remove_peer(&peer.id().to_string());
    }

    fn receive(&self, envelope: Envelope) -> Result<(), String> {
        self.receive_bytes(&envelope.src.id().to_string(), &envelope.message)
    }

    fn queue_size(&self) -> usize {
        REACTOR_INCOMING_MESSAGE_QUEUE_SIZE
    }
}

#[cfg(test)]
mod eviction_tests {
    use std::sync::mpsc::sync_channel;

    use super::*;

    /// Records evictions; refuses the peers in `keep` (as the switch does
    /// for persistent, unconditional and inbound peers).
    #[derive(Default)]
    struct FakeNet {
        keep: Vec<&'static str>,
        evicted: Mutex<Vec<String>>,
    }

    impl Network for FakeNet {
        fn try_send(&self, _: &str, _: Vec<u8>) -> bool {
            true
        }
        fn broadcast(&self, _: Vec<u8>) {}
        fn stop_peer_for_error(&self, _: &str, _: &str) {}
        fn evict_peer(&self, peer: &str, _: &str) -> bool {
            if self.keep.contains(&peer) {
                return false;
            }
            self.evicted.lock().expect("evicted").push(peer.to_owned());
            true
        }
    }

    fn pool_at(height: i64) -> BlockPool {
        let (rt, _) = sync_channel(1);
        let (et, _) = sync_channel(1);
        BlockPool::new(height, rt, et, Instant::now())
    }

    #[test]
    fn evicts_pruned_peers_while_too_few_peers_can_serve() {
        // The situation measured on mainnet at height 3.2M: one peer has
        // the blocks we need, the other outbound slots are held by peers
        // pruned past our height.
        let pool = pool_at(1000);
        let now = Instant::now();
        pool.set_peer_range("archive", 1, 9000, now);
        pool.set_peer_range("persistent", 8000, 9000, now);
        for id in ["p1", "p2", "p3", "p4", "p5"] {
            pool.set_peer_range(id, 8000, 9000, now);
        }
        let net = FakeNet {
            keep: vec!["persistent"],
            ..FakeNet::default()
        };

        // A refused peer does not use up the round's budget.
        assert_eq!(evict_pruned_peers(&pool, &net), EVICTIONS_PER_ROUND_MAX);
        let evicted = net.evicted.lock().expect("evicted").clone();
        assert_eq!(evicted, ["p1", "p2", "p3"]);
        assert_eq!(pool.num_peers(), 7 - EVICTIONS_PER_ROUND_MAX);

        // The next round takes the rest; the refused peer and the serving
        // peer stay.
        assert_eq!(evict_pruned_peers(&pool, &net), 2);
        assert_eq!(evict_pruned_peers(&pool, &net), 0);
        assert_eq!(pool.num_peers(), 2);
        assert_eq!(pool.peer_coverage().serving, 1);
    }

    #[test]
    fn keeps_pruned_peers_when_enough_peers_can_serve() {
        let pool = pool_at(1000);
        let now = Instant::now();
        for i in 0..SERVING_PEERS_MIN {
            pool.set_peer_range(&format!("archive{i}"), 1, 9000, now);
        }
        pool.set_peer_range("pruned", 8000, 9000, now);
        let net = FakeNet::default();
        assert_eq!(evict_pruned_peers(&pool, &net), 0);
        assert!(net.evicted.lock().expect("evicted").is_empty());
        assert_eq!(pool.num_peers(), SERVING_PEERS_MIN + 1);
    }
}

#[cfg(test)]
mod timing_tests {
    use super::*;

    #[test]
    fn timings_since_an_earlier_snapshot() {
        let ms = Duration::from_millis;
        let earlier = SyncTimings {
            blocks: 100,
            apply: ms(500),
            save: ms(50),
            ..SyncTimings::default()
        };
        let now = SyncTimings {
            blocks: 200,
            apply: ms(1_700),
            save: ms(80),
            ..SyncTimings::default()
        };
        let w = now.since(&earlier);
        assert_eq!((w.blocks, w.apply, w.save), (100, ms(1_200), ms(30)));
        assert!((w.per_block_ms(w.apply) - 12.0).abs() < 1e-9);
        assert!((w.per_block_ms(ms(250)) - 2.5).abs() < 1e-9);
    }
}
