//! The propagation reactor (`reactor.go`, `commitment.go`,
//! `commitment_state.go`, `have_wants.go`, `catchup.go`).
//!
//! Go spreads the reactor over goroutines (a request routine per peer, the
//! retry ticker) guarded by several mutexes; here all mutable state sits
//! behind one mutex and the per-peer request routine runs inline whenever
//! its triggers fire (new haves queued, a requested part arrived, request
//! counts reset), with the same request selection. Every send is a
//! non-blocking `TrySend`, as in Go.

use std::collections::{BTreeMap, HashMap};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use ctypes::merkle_proof::HASH_SIZE;
use ctypes::{
    BLOCK_PART_SIZE_BYTES, BitArray, Part, PartSet, PartSetHeader, Proof, Proposal, PubKey,
};
use nodestore::BlockStore;
use p2p::{ChannelDescriptor, Envelope, NodeId, Peer, WeakSwitch};
use prost::Message as _;
use rand::seq::SliceRandom as _;

use crate::budget::TokenBucket;
use crate::peer_state::{PeerState, Request};
use crate::types::{
    CombinedPartSet, CompactBlock, HaveParts, Message, PartMetaData, RecoveryPart, UnmarshalledTx,
    WantParts, txs_to_parts,
};
use crate::uncovered_parts::{advertised_original_parts, uncovered_parts};
use crate::{
    COMPACT_BLOCK_UID, DATA_CHANNEL, EditorHandle, Mempool, NoOpEditor, Output, OutputSink,
    PEER_STATE_EDITOR_KEY, Propagator, TxMetaData, WANT_CHANNEL, concurrent_request_limit,
    count_remaining_parts, erasure, req_limit,
};

/// `maxMsgSize`.
pub const MAX_MSG_SIZE: usize = 512 * 1024;
/// `ReactorIncomingMessageQueueSize`.
pub const REACTOR_INCOMING_MESSAGE_QUEUE_SIZE: usize = 20_000;
/// `RetryTime`: the catch-up retry period.
pub const RETRY_TIME: Duration = Duration::from_millis(2500);
/// `RequestTimeout` (celestia-core v0.43): how long requests to a peer
/// stay outstanding before a retry asks that peer again (3.75 s).
pub const REQUEST_TIMEOUT: Duration = Duration::from_millis(2 * 2500 - 2500 / 2);
/// `StoredPartsPerSecond`: how many block parts per second the node loads
/// from the block store to serve catch-up wants, across all peers.
pub const STORED_PARTS_PER_SECOND: f64 = 2000.0;

/// `propagation.Config`.
#[derive(Clone)]
pub struct Config {
    /// Block store (catch-up parts are served from it).
    pub store: BlockStore,
    /// Mempool (parts are recovered from known txs).
    pub mempool: Arc<dyn Mempool>,
    /// Chain ID.
    pub chain_id: String,
    /// `ConsensusParams.Block.MaxBytes` at start; consensus updates it
    /// through [`Propagator::set_block_max_bytes`].
    pub block_max_bytes: i64,
}

impl std::fmt::Debug for Config {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Config")
            .field("chain_id", &self.chain_id)
            .field("block_max_bytes", &self.block_max_bytes)
            .finish_non_exhaustive()
    }
}

/// `proposalData`.
#[derive(Debug, Clone)]
struct ProposalData {
    compact_block: Arc<CompactBlock>,
    block: CombinedPartSet,
    max_requests: BitArray,
    catchup: bool,
    /// Whether this proposal has already been handed to consensus.
    forwarded: bool,
}

/// Why a part from a peer is accepted ([`State::admit_part`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Admitted {
    /// This node asked the peer for it, or it is this node's own.
    Requested,
    /// The peer sent the compact block and pushed the part.
    Pushed,
}

#[derive(Default)]
struct RecoveredParts {
    parts: Vec<Part>,
    haves: Option<(HaveParts, usize)>,
}

/// All mutable state: the `ProposalCache`, the current proposer and the
/// peer states.
struct State {
    proposals: BTreeMap<i64, BTreeMap<i32, ProposalData>>,
    height: i64,
    round: i32,
    current_proposer: Option<PubKey>,
    current_proposal_parts_count: i64,
    /// `ConsensusParams.Block.MaxBytes` for the current height.
    block_max_bytes: i64,
    peers: HashMap<NodeId, PeerState>,
    retry_deadline: Instant,
}

/// The propagation reactor (`Reactor`, p2p name `Recovery`).
pub struct Reactor {
    self_id: NodeId,
    config: Config,
    state: Mutex<State>,
    started: AtomicBool,
    switch: Mutex<WeakSwitch>,
    sink: Mutex<Option<OutputSink>>,
    retry_notify: tokio::sync::Notify,
    stopped: AtomicBool,
    /// Peers to disconnect once the state lock is released (the switch
    /// calls back into `remove_peer`).
    deferred_stops: Mutex<Vec<(Arc<Peer>, String)>>,
    /// `storedPartsBudget`: limits the block parts loaded from the block
    /// store per second to serve catch-up wants, across all peers.
    stored_parts_budget: Mutex<TokenBucket>,
    me: Weak<Self>,
    /// Whether the serve-committed thread runs (at most one).
    serving: AtomicBool,
    /// The latest committed height waiting for that thread.
    serve_pending: Mutex<Option<i64>>,
}

impl std::fmt::Debug for Reactor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("propagation::Reactor")
            .field("self", &self.self_id)
            .finish_non_exhaustive()
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn wrap(m: &Message) -> Vec<u8> {
    m.encode()
}

/// `chunkIndexes`.
fn chunk_indexes(total: usize, chunk: usize) -> Vec<(usize, usize)> {
    let mut out = Vec::new();
    let mut start = 0;
    while start < total {
        out.push((start, (start + chunk).min(total)));
        start += chunk;
    }
    out
}

/// `chunkParts`.
#[must_use]
pub fn chunk_parts(p: &BitArray, peer_count: usize, redundancy: usize) -> Vec<BitArray> {
    let size = p.size();
    let peer_count = peer_count.max(1);
    let mut chunk = size / peer_count;
    if !size.is_multiple_of(peer_count) || chunk == 0 {
        chunk += 1;
    }
    let mut parts = vec![BitArray::new(size); peer_count];
    if size == 0 {
        return parts;
    }
    let chunks = chunk_indexes(size, chunk);
    let mut cursor = 0;
    for part in &mut parts {
        for _ in 0..redundancy {
            let (s, e) = chunks[cursor];
            for i in s..e {
                part.set(i, true);
            }
            cursor += 1;
            if cursor >= chunks.len() {
                cursor = 0;
            }
        }
    }
    parts
}

/// `sameProposalIdentity`.
fn same_proposal_identity(existing: &ProposalData, cb: &CompactBlock) -> bool {
    if existing.block.original().header() != cb.proposal.block_id.part_set_header {
        return false;
    }
    if !existing.compact_block.proposal.block_id.is_zero() {
        return existing.compact_block.proposal.block_id == cb.proposal.block_id;
    }
    true
}

/// `cachedLocked`: the cached proposal of a height and the round it is
/// cached at. A round below -1 selects the latest cached round.
fn cached_at(
    proposals: &BTreeMap<i64, BTreeMap<i32, ProposalData>>,
    height: i64,
    round: i32,
) -> Option<(&ProposalData, i32)> {
    let props = proposals.get(&height)?;
    let mut r = round;
    if round < -1 {
        r = props.keys().copied().max()?.max(0);
    }
    props.get(&r).map(|pd| (pd, r))
}

impl State {
    /// `relevant`.
    fn relevant(&self, height: i64, round: i32) -> bool {
        height >= self.height && round >= self.round
    }

    fn cached(&self, height: i64, round: i32) -> Option<&ProposalData> {
        self.proposals.get(&height)?.get(&round)
    }

    fn cached_mut(&mut self, height: i64, round: i32) -> Option<&mut ProposalData> {
        self.proposals.get_mut(&height)?.get_mut(&round)
    }

    /// `getCachedStateAndRound`: the round at which the proposal of a
    /// height and round is cached (round `< -1` means the latest round).
    /// It never reads the block store: wants for a committed block that
    /// is not cached are served by `handle_stored_wants`.
    fn cached_round(&self, height: i64, round: i32, catchup: bool) -> Option<i32> {
        if !catchup && !self.relevant(height, round) {
            return None;
        }
        cached_at(&self.proposals, height, round).map(|(_, r)| r)
    }

    /// `AddProposal`.
    fn add_proposal(&mut self, cb: &Arc<CompactBlock>) -> bool {
        let (h, r) = (cb.proposal.height, cb.proposal.round);
        if !self.relevant(h, r) {
            return false;
        }
        let rounds = self.proposals.entry(h).or_default();
        if rounds.contains_key(&r) {
            return false;
        }
        self.height = h;
        self.round = r;
        let block = CombinedPartSet::from_compact_block(cb);
        let total = block.total();
        rounds.insert(
            r,
            ProposalData {
                compact_block: cb.clone(),
                max_requests: BitArray::new(total as usize),
                block,
                catchup: false,
                forwarded: false,
            },
        );
        self.current_proposal_parts_count = i64::from(total);
        true
    }

    /// `conflictsWith`.
    fn conflicts_with(&self, cb: &CompactBlock) -> bool {
        self.cached(cb.proposal.height, cb.proposal.round)
            .is_some_and(|e| !same_proposal_identity(e, cb))
    }

    /// `claimForward`: claim the matching proposal for one-time forwarding
    /// to consensus.
    fn claim_forward(&mut self, cb: &CompactBlock) -> bool {
        let Some(existing) = self.cached_mut(cb.proposal.height, cb.proposal.round) else {
            return false;
        };
        if existing.forwarded || !same_proposal_identity(existing, cb) {
            return false;
        }
        existing.forwarded = true;
        true
    }

    /// `countRequests`.
    fn count_requests(&self, height: i64, round: i32, part: usize) -> Vec<NodeId> {
        self.peers
            .values()
            .filter(|p| p.requests(height, round).is_some_and(|r| r.get(part)))
            .map(|p| p.peer.id())
            .collect()
    }

    /// `unfinishedHeights`: (height, round) of the latest round of every
    /// uncommitted height that is incomplete or marked catch-up, and of
    /// every earlier round of it that is incomplete and marked catch-up.
    fn unfinished_heights(&self, committed: i64) -> Vec<(i64, i32)> {
        let mut out = Vec::new();
        for (h, rounds) in &self.proposals {
            if *h <= committed {
                continue;
            }
            let Some((latest, pd)) = rounds.iter().max_by_key(|(r, _)| **r) else {
                continue;
            };
            if pd.catchup || !pd.block.is_complete() {
                out.push((*h, *latest));
            }
            // celestia-core v0.43: a commit can be for an older round than
            // the newest proposal the node holds.
            for (r, pd) in rounds {
                if r != latest && pd.catchup && !pd.block.is_complete() {
                    out.push((*h, *r));
                }
            }
        }
        out
    }

    /// `admitPart`: how a part from `peer` may be processed: this node
    /// asked for it, or the peer sent the compact block and may push it.
    /// `None` drops the part. The peer stays connected, because an honest
    /// proposer can end up here when its compact block arrives late.
    fn admit_part(&mut self, peer: NodeId, part: &RecoveryPart) -> Option<Admitted> {
        let Some(p) = self.peers.get_mut(&peer) else {
            // Our own part.
            return Some(Admitted::Requested);
        };
        if p.requested(part.height, part.round, part.index) {
            return Some(Admitted::Requested);
        }
        p.consume_push_allowance(part.height, part.round, part.index)
            .then_some(Admitted::Pushed)
    }

    /// `ResetRequestCounts`.
    fn reset_request_counts(&mut self) {
        for p in self.peers.values_mut() {
            p.concurrent_reqs = 0;
        }
    }

    /// `broadcastHaves`.
    fn broadcast_haves(&mut self, haves: &HaveParts, from: NodeId, part_set_size: usize) {
        let bz = wrap(&Message::HaveParts(haves.clone()));
        let hb = haves.bit_array(part_set_size);
        for peer in self.peers.values_mut() {
            if peer.peer.id() == from {
                continue;
            }
            if !peer.peer.try_send(DATA_CHANNEL, bz.clone()) {
                tracing::debug!(peer = %peer.peer.id(), "failed to send haves to peer");
                continue;
            }
            peer.add_haves(haves.height, haves.round, &hb);
            for h in hb.true_indices() {
                peer.consensus_peer_state
                    .set_has_proposal_block_part(haves.height, haves.round, h);
            }
        }
    }
}

impl Reactor {
    /// `NewReactor`.
    #[must_use]
    pub fn new(self_id: NodeId, config: Config) -> Arc<Self> {
        let h = config.store.height();
        Arc::new_cyclic(|me| Self {
            self_id,
            state: Mutex::new(State {
                proposals: BTreeMap::new(),
                height: h,
                round: 0,
                current_proposer: None,
                current_proposal_parts_count: 0,
                block_max_bytes: config.block_max_bytes,
                peers: HashMap::new(),
                retry_deadline: Instant::now() + RETRY_TIME,
            }),
            config,
            started: AtomicBool::new(false),
            switch: Mutex::new(WeakSwitch::default()),
            sink: Mutex::new(None),
            retry_notify: tokio::sync::Notify::new(),
            stopped: AtomicBool::new(false),
            serving: AtomicBool::new(false),
            serve_pending: Mutex::new(None),
            deferred_stops: Mutex::new(Vec::new()),
            stored_parts_budget: Mutex::new(TokenBucket::new(
                STORED_PARTS_PER_SECOND,
                f64::from(ctypes::part_set::MAX_BLOCK_PARTS_COUNT),
            )),
            me: me.clone(),
        })
    }

    /// Installs the consensus sink (Go's part / proposal channels).
    pub fn set_output(&self, sink: OutputSink) {
        *lock(&self.sink) = Some(sink);
    }

    fn emit(&self, out: Output) {
        if let Some(s) = lock(&self.sink).clone() {
            s(out);
        }
    }

    /// `goServeCommitted`: runs [`Self::serve_committed`] off the
    /// consensus thread, which calls `prune`, because it reads the block
    /// store. At most one serve thread runs. A height pruned while it runs
    /// waits in `serve_pending`, which keeps only the latest one: an earlier
    /// waiting height's entries are pruned by then. Not once the reactor
    /// stopped.
    fn serve_committed_async(&self, height: i64) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        *lock(&self.serve_pending) = Some(height);
        if self.serving.swap(true, Ordering::SeqCst) {
            return;
        }
        let Some(me) = self.me.upgrade() else {
            self.serving.store(false, Ordering::SeqCst);
            return;
        };
        let spawned = std::thread::Builder::new()
            .name("propagation-serve-committed".into())
            .spawn(move || {
                loop {
                    let next = lock(&me.serve_pending).take();
                    if let Some(h) = next {
                        me.serve_committed(h);
                        continue;
                    }
                    me.serving.store(false, Ordering::SeqCst);
                    // A height set after the take above, while `serving`
                    // was still true, is ours to serve.
                    if lock(&me.serve_pending).is_none() || me.serving.swap(true, Ordering::SeqCst)
                    {
                        return;
                    }
                }
            });
        if spawned.is_err() {
            self.serving.store(false, Ordering::SeqCst);
            tracing::error!("failed to spawn propagation serve-committed");
        }
    }

    /// `serveCommitted` (celestia-core v0.43.2): fills the incomplete
    /// entries of the committed block from the block store and answers the
    /// wants peers parked on them. Without it, a node that got the block
    /// some other way (block sync, or a commit for a block it held in part)
    /// answers those wants only when the peer asks again. Entries for
    /// another block at that height are left alone.
    fn serve_committed(&self, height: i64) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let Ok(Some(meta)) = self.config.store.load_block_meta(height) else {
            return;
        };
        let psh = meta.block_id.part_set_header;
        let rounds: Vec<i32> = lock(&self.state)
            .proposals
            .get(&height)
            .map(|rounds| {
                rounds
                    .iter()
                    .filter(|(_, pd)| {
                        !pd.block.is_complete() && pd.block.original().header() == psh
                    })
                    .map(|(r, _)| *r)
                    .collect()
            })
            .unwrap_or_default();
        if rounds.is_empty() || self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let parts = match self.config.store.load_part_set(height) {
            Ok(Some((parts, _))) => parts,
            Ok(None) => return,
            Err(e) => {
                tracing::error!(height, err = %e, "failed to load committed parts");
                return;
            }
        };
        for round in rounds {
            self.add_complete_block(height, round, &parts, false);
        }
    }

    fn retry_wants_async(&self) {
        let Some(me) = self.me.upgrade() else {
            return;
        };
        if std::thread::Builder::new()
            .name("propagation-retry-wants".into())
            .spawn(move || {
                if !me.stopped.load(Ordering::SeqCst) {
                    me.retry_wants();
                }
            })
            .is_err()
        {
            tracing::error!("failed to spawn propagation retry");
        }
    }

    /// Our node ID.
    #[must_use]
    pub fn self_id(&self) -> NodeId {
        self.self_id
    }

    /// Whether `StartProcessing` was called.
    #[must_use]
    pub fn is_started(&self) -> bool {
        self.started.load(Ordering::SeqCst)
    }

    fn reset_retry(st: &mut State, notify: &tokio::sync::Notify) {
        st.retry_deadline = Instant::now() + RETRY_TIME;
        notify.notify_one();
    }

    /// `StopPeerForError`, deferred until the state lock is released.
    fn stop_peer_for_error(&self, peer: &Arc<Peer>, reason: &str) {
        lock(&self.deferred_stops).push((peer.clone(), reason.to_owned()));
    }

    fn run_deferred_stops(&self) {
        let stops = std::mem::take(&mut *lock(&self.deferred_stops));
        if stops.is_empty() {
            return;
        }
        if let Some(sw) = lock(&self.switch).upgrade() {
            for (p, reason) in stops {
                sw.stop_peer_for_error(&p, &reason);
            }
        }
    }

    // ------------------------------------------------------------------
    // Compact blocks (commitment.go)

    /// `handleCompactBlock`.
    fn handle_compact_block(&self, cb: Arc<CompactBlock>, peer: NodeId, proposer: bool) {
        let mut st = lock(&self.state);
        if proposer {
            self.process_validated_compact_block(&mut st, cb, peer, proposer);
            return;
        }
        if let Err(e) = self.validate_compact_block(&st, &cb) {
            if cb.proposal.height >= st.height
                && let Some(p) = st.peers.get_mut(&peer)
                && p.store_unverified_proposal(cb.clone())
            {
                tracing::debug!(
                    height = cb.proposal.height,
                    round = cb.proposal.round,
                    current_height = st.height,
                    err = %e,
                    peer = %peer,
                    "cached compact block that failed validation"
                );
            }
            return;
        }
        self.process_validated_compact_block(&mut st, cb, peer, proposer);
    }

    /// `processValidatedCompactBlock`.
    fn process_validated_compact_block(
        &self,
        st: &mut State,
        cb: Arc<CompactBlock>,
        peer: NodeId,
        proposer: bool,
    ) {
        if let Err(e) = cb.proofs() {
            tracing::error!(err = %e, "received invalid compact block");
            if let Some(p) = st.peers.get(&peer).map(|p| p.peer.clone()) {
                self.stop_peer_for_error(&p, &e);
            }
            return;
        }
        let added = st.add_proposal(&cb);
        if !added && st.conflicts_with(&cb) {
            tracing::info!(
                height = cb.proposal.height,
                round = cb.proposal.round,
                peer = %peer,
                "rejecting compact block conflicting with existing proposal identity"
            );
            return;
        }
        if !proposer {
            if st.claim_forward(&cb) {
                self.emit(Output::Proposal {
                    proposal: cb.proposal.clone(),
                    from: peer.to_string(),
                });
            }
            if let Some(p) = st.peers.get(&peer) {
                p.consensus_peer_state.set_has_proposal(&cb.proposal);
            }
        }
        // The peer that sent the compact block may push the parts no
        // mempool can rebuild.
        if let Some(p) = st.peers.get_mut(&peer) {
            p.grant_push_allowance(&cb);
        }
        // The proposer sends the compact block itself, followed by the
        // parts it pushes (`propose_block`).
        if !added || proposer {
            return;
        }
        let recovered = self.recover_parts_from_mempool(st, &cb);
        let mut delivered = true;
        for part in recovered.parts {
            if self.stopped.load(Ordering::SeqCst) {
                delivered = false;
                break;
            }
            self.emit(Output::Part {
                height: cb.proposal.height,
                round: cb.proposal.round,
                part,
            });
        }
        if delivered && let Some((haves, total)) = recovered.haves {
            st.broadcast_haves(&haves, self.self_id, total);
        }
        Self::broadcast_compact_block(st, &cb, peer);
    }

    /// `recoverPartsFromMempool`.
    fn recover_parts_from_mempool(&self, st: &mut State, cb: &CompactBlock) -> RecoveredParts {
        let mut found = Vec::new();
        for md in &cb.blobs {
            let Ok(key) = <[u8; 32]>::try_from(md.hash.as_slice()) else {
                tracing::error!("failed to decode tx key");
                continue;
            };
            let Some(tx) = self.config.mempool.get_tx_by_key(&key) else {
                continue;
            };
            let wrapped = ctypes::proto::mempool::Txs { txs: vec![tx] }.encode_to_vec();
            found.push(UnmarshalledTx {
                meta: md.clone(),
                tx_bytes: wrapped,
            });
        }
        if found.is_empty() {
            return RecoveredParts::default();
        }
        let (h, r) = (cb.proposal.height, cb.proposal.round);
        let parts = match txs_to_parts(
            &mut found,
            cb.proposal.block_id.part_set_header.total,
            BLOCK_PART_SIZE_BYTES,
            cb.last_len,
        ) {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(err = %e, "invalid compact block");
                return RecoveredParts::default();
            }
        };
        let proofs = match cb.proofs() {
            Ok(p) => p,
            Err(e) => {
                tracing::error!(err = %e, "failed to get proofs from compact block");
                return RecoveredParts::default();
            }
        };
        let Some(pd) = st.relevant(h, r).then(|| st.cached_mut(h, r)).flatten() else {
            tracing::error!(
                height = h,
                round = r,
                "unexpected nil partset while attempting to reuse transactions from the mempool"
            );
            return RecoveredParts::default();
        };
        let mut haves = HaveParts {
            height: h,
            round: r,
            parts: Vec::new(),
        };
        let mut recovered = Vec::new();
        for mut p in parts {
            if pd.block.has_part(p.index as usize) {
                continue;
            }
            let Some(proof) = proofs.get(p.index as usize) else {
                continue;
            };
            p.proof = proof.clone();
            match pd.block.add_original_part(&p) {
                Ok(true) => {}
                Ok(false) => {
                    tracing::error!(part = p.index, "failed to add locally recovered part");
                    continue;
                }
                Err(e) => {
                    tracing::error!(err = %e, "failed to add locally recovered part");
                    continue;
                }
            }
            haves.parts.push(PartMetaData {
                index: p.index,
                hash: p.proof.leaf_hash.clone(),
            });
            recovered.push(p);
        }
        let total = pd.block.total() as usize;
        tracing::debug!(
            height = h,
            round = r,
            n = recovered.len(),
            "recovered parts from the mempool"
        );
        let haves = (!haves.parts.is_empty()).then_some((haves, total));
        RecoveredParts {
            parts: recovered,
            haves,
        }
    }

    /// `broadcastCompactBlock`.
    fn broadcast_compact_block(st: &State, cb: &CompactBlock, from: NodeId) {
        let bz = wrap(&Message::CompactBlock(Box::new(cb.clone())));
        for peer in st.peers.values() {
            if peer.peer.id() == from {
                continue;
            }
            if !peer.peer.try_send(DATA_CHANNEL, bz.clone()) {
                tracing::debug!(peer = %peer.peer.id(), "failed to send proposal to peer");
            }
        }
    }

    /// `validateCompactBlock`.
    fn validate_compact_block(&self, st: &State, cb: &CompactBlock) -> Result<(), String> {
        let proposer = st.current_proposer.as_ref().ok_or("nil proposer key")?;
        let p = &cb.proposal;
        if p.height != st.height || p.round != st.round {
            return Err(format!(
                "proposal height {} round {} does not match state height {} round {}",
                p.height, p.round, st.height, st.round
            ));
        }
        if cb.last_len > BLOCK_PART_SIZE_BYTES {
            return Err(format!(
                "invalid last length {} > {BLOCK_PART_SIZE_BYTES}",
                cb.last_len
            ));
        }
        if p.pol_round < -1 || (p.pol_round >= 0 && p.pol_round >= p.round) {
            return Err(format!(
                "error invalid proposal POL round: {} {}",
                p.pol_round, p.round
            ));
        }
        let sb = p
            .sign_bytes(&self.config.chain_id)
            .map_err(|e| e.to_string())?;
        if !proposer.verify_signature(&sb, &p.signature) {
            return Err("error invalid proposal signature".into());
        }
        let mut max_bytes = st.block_max_bytes;
        if max_bytes == -1 {
            max_bytes = ctypes::part_set::MAX_BLOCK_SIZE_BYTES;
        }
        let max_parts = (max_bytes - 1) / i64::from(BLOCK_PART_SIZE_BYTES) + 1;
        if i64::from(p.block_id.part_set_header.total) > max_parts {
            return Err(format!(
                "proposal block has too many parts: {} > {max_parts}",
                p.block_id.part_set_header.total
            ));
        }
        let raw = ctypes::canonical::raw_bytes_message_sign_bytes(
            &self.config.chain_id,
            COMPACT_BLOCK_UID,
            &cb.sign_bytes(),
        )
        .map_err(|e| e.to_string())?;
        if proposer.verify_signature(&raw, &cb.signature) {
            return Ok(());
        }
        Err(format!(
            "invalid signature over the compact block: height {} round {}",
            p.height, p.round
        ))
    }

    // ------------------------------------------------------------------
    // Haves and wants (have_wants.go)

    /// `handleHaves`.
    fn handle_haves(&self, peer: NodeId, haves: &HaveParts) {
        if !self.is_started() {
            return;
        }
        let (height, round) = (haves.height, haves.round);
        let mut st = lock(&self.state);
        if !st.peers.contains_key(&peer) {
            return;
        }
        if st.cached_round(height, round, false).is_none() {
            tracing::debug!(%peer, height, round, "received have part for unknown proposal");
            return;
        }
        let Some(pd) = st.cached(height, round) else {
            return;
        };
        if pd.compact_block.parts_hashes.is_empty() {
            return;
        }
        if let Err(e) = haves.validate_part_hashes(&pd.compact_block.parts_hashes) {
            tracing::error!(height, round, err = %e, "received invalid have part");
            return;
        }
        let total = pd.block.total() as usize;
        let complete = pd.block.original().is_complete();
        let mut hc = haves.bit_array(total).sub(pd.block.bit_array());
        let full_reqs = pd.max_requests.clone();
        let Some(p) = st.peers.get_mut(&peer) else {
            return;
        };
        let _ = p.initialize(height, round, total);
        if let Some(bm) = p.haves_mut(height, round) {
            for pmd in &haves.parts {
                bm.set(pmd.index as usize, true);
            }
        }
        for pmd in &haves.parts {
            p.consensus_peer_state
                .set_has_proposal_block_part(height, round, pmd.index as usize);
        }
        if complete || hc.is_empty() {
            return;
        }
        hc = hc.sub(&full_reqs);
        if hc.is_empty() {
            return;
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Go's uint32(index) truncates the same way; part indexes are below the part total, a uint32"
        )]
        for index in hc.true_indices() {
            p.push_have(Request {
                height,
                round,
                index: index as u32,
            });
        }
        Self::process_requests(&mut st, peer);
    }

    /// The request routine (`requestFromPeer`, `CanRequest` case): turns
    /// queued haves into one `WantParts` within the concurrency limit.
    fn process_requests(st: &mut State, peer: NodeId) {
        let npeers = st.peers.len();
        #[expect(
            clippy::cast_sign_loss,
            clippy::cast_possible_truncation,
            reason = "copies Go's int(...) conversion of the part count, which is not negative"
        )]
        let limit = concurrent_request_limit(npeers, st.current_proposal_parts_count as usize);
        let Some(ps) = st.peers.get(&peer) else {
            return;
        };
        let can_send = limit - ps.concurrent_reqs;
        if can_send <= 0 || ps.received_haves.is_empty() {
            return;
        }
        #[expect(clippy::cast_possible_wrap, reason = "a queue length fits in i64")]
        let mut i = can_send.min(ps.received_haves.len() as i64);
        let mut wants: Option<WantParts> = None;
        let mut cur: Option<(i64, i32)> = None;
        while i > 0 {
            let Some(have) = st
                .peers
                .get_mut(&peer)
                .and_then(|p| p.received_haves.pop_front())
            else {
                break;
            };
            if wants
                .as_ref()
                .is_some_and(|w| have.height != w.height || have.round != w.round)
            {
                wants = None;
                cur = None;
            }
            if !st.relevant(have.height, have.round) {
                continue;
            }
            if cur.is_none() {
                if st.cached(have.height, have.round).is_none() {
                    tracing::error!(
                        height = have.height,
                        round = have.round,
                        "couldn't find proposal when filtering requests"
                    );
                    break;
                }
                cur = Some((have.height, have.round));
            }
            let Some(pd) = st.cached(have.height, have.round) else {
                break;
            };
            let total = pd.block.total() as usize;
            if count_remaining_parts(total, pd.block.bit_array().count()) == 0 {
                continue;
            }
            let idx = have.index as usize;
            if pd.block.bit_array().get(idx) {
                continue;
            }
            // Don't request a parity part that would be dropped on
            // arrival.
            if !pd.block.takes_part(idx) {
                continue;
            }
            if pd.max_requests.get(idx) {
                continue;
            }
            let reqs = st.count_requests(have.height, have.round, idx);
            if reqs.len() >= req_limit(total) {
                if let Some(pd) = st.cached_mut(have.height, have.round) {
                    pd.max_requests.set(idx, true);
                }
                continue;
            }
            wants
                .get_or_insert_with(|| WantParts {
                    parts: BitArray::new(total),
                    height: have.height,
                    round: have.round,
                    prove: false,
                    missing_parts_count: 0,
                })
                .parts
                .set(idx, true);
            i -= 1;
        }
        let Some(mut wants) = wants else {
            return;
        };
        let Some(pd) = st.cached(wants.height, wants.round) else {
            return;
        };
        let missing =
            count_remaining_parts(pd.block.total() as usize, pd.block.bit_array().count());
        if missing == 0 {
            return;
        }
        wants.missing_parts_count = missing;
        let ask_later = match Self::send_wants_within_budget(st, peer, &mut wants) {
            Ok(later) => later,
            Err(e) => {
                tracing::error!(err = %e, "error sending wants");
                return;
            }
        };
        // The peer still has these parts: ask it once it sent some of what
        // it was asked for. Go's request routine then waits for a part from
        // the peer (`waitingForParts`) but still handles new haves
        // (`RequestsReady`). Here new haves and parts both call this
        // function, so nothing waits: the peer's share holds the line.
        if let Some(p) = st.peers.get_mut(&peer) {
            p.requeue_haves(wants.height, wants.round, &ask_later);
        }
    }

    /// `sendWantsWithinBudget` / `trimAndSendWants` (celestia-core
    /// v0.43.2): drops the wants over the request budget and sends the
    /// rest. Returns the parts this peer can be asked for later, once it
    /// sent some of the parts it was asked for. The caller holds the
    /// state lock, so peers take turns on the budget as Go's `requestMtx`
    /// makes them.
    fn send_wants_within_budget(
        st: &mut State,
        peer: NodeId,
        wants: &mut WantParts,
    ) -> Result<Vec<usize>, String> {
        let Some(pd) = st.cached(wants.height, wants.round) else {
            return Ok(Vec::new());
        };
        let have = pd.block.bit_array().clone();
        let total = pd.block.total() as usize;
        let missing = usize::try_from(count_remaining_parts(total, have.count())).unwrap_or(0);
        if missing == 0 {
            return Ok(Vec::new());
        }
        wants.missing_parts_count = i32::try_from(missing).unwrap_or(i32::MAX);
        let mut ids: Vec<NodeId> = Vec::with_capacity(st.peers.len());
        let mut views: Vec<&BitArray> = Vec::with_capacity(st.peers.len());
        for (id, p) in &st.peers {
            if let Some(r) = p.requests(wants.height, wants.round) {
                ids.push(*id);
                views.push(r);
            }
        }
        let this_peer = ids.iter().position(|id| *id == peer);
        let trimmed = crate::request_budget::trim_wants(
            &wants.parts,
            &have,
            total,
            missing,
            &views,
            this_peer,
            req_limit(total),
        );
        wants.parts = trimmed.send;
        if !wants.parts.is_empty() {
            Self::send_wants_then_broadcast_haves(st, peer, wants)?;
        }
        Ok(trimmed.ask_later)
    }

    /// `sendWantsThenBroadcastHaves`.
    fn send_wants_then_broadcast_haves(
        st: &mut State,
        peer: NodeId,
        wants: &WantParts,
    ) -> Result<(), String> {
        let have = Self::convert_want_to_have(st, wants)?;
        Self::send_want(st, peer, wants);
        st.broadcast_haves(&have, peer, wants.parts.size());
        Ok(())
    }

    /// `convertWantToHave`.
    fn convert_want_to_have(st: &State, want: &WantParts) -> Result<HaveParts, String> {
        let cb = st
            .cached_round(want.height, want.round, false)
            .and_then(|r| st.cached(want.height, r))
            .map(|pd| pd.compact_block.clone())
            .ok_or_else(|| {
                format!(
                    "couldn't find proposal height {} round {}",
                    want.height, want.round
                )
            })?;
        let mut have = HaveParts {
            height: want.height,
            round: want.round,
            parts: Vec::new(),
        };
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Go's uint32(index) truncates the same way; part indexes are below the part total, a uint32"
        )]
        for index in want.parts.true_indices() {
            let Some(h) = cb.parts_hashes.get(index) else {
                tracing::error!(index, "couldn't find part hash");
                continue;
            };
            have.parts.push(PartMetaData {
                index: index as u32,
                hash: h.clone(),
            });
        }
        Ok(have)
    }

    /// `sendWant`.
    fn send_want(st: &mut State, peer: NodeId, want: &WantParts) {
        let Some(ps) = st.peers.get_mut(&peer) else {
            return;
        };
        let msg = wrap(&Message::WantParts(want.clone()));
        if !ps.request_parts(want.height, want.round, &want.parts, WANT_CHANNEL, msg) {
            tracing::error!(%peer, height = want.height, round = want.round, "failed to send part state");
            return;
        }
        #[expect(clippy::cast_possible_wrap, reason = "a bit count fits in i64")]
        let count = want.parts.count() as i64;
        ps.concurrent_reqs += count;
    }

    /// `handleWants`: sends the peer the wanted parts that this node has
    /// and keeps the other wants to serve them later.
    fn handle_wants(&self, peer: NodeId, wants: &WantParts) {
        if !self.is_started() {
            return;
        }
        let (height, round) = (wants.height, wants.round);
        let mut guard = lock(&self.state);
        let st = &mut *guard;
        // celestia-core v0.43: below the working height, or, for a catch-up
        // want, in the block store (the height just committed, before the
        // working height moves past it).
        let committed = height < st.height || (wants.prove && height <= self.config.store.height());
        // `prove` is a proxy for a catch-up want.
        let relevant = wants.prove || st.relevant(height, round);
        let Some(p) = st.peers.get_mut(&peer) else {
            return;
        };
        let mut cached = relevant
            .then(|| cached_at(&st.proposals, height, round))
            .flatten();
        // At a committed height, only a complete copy of the committed
        // block beats the store: a want parked on any other entry may
        // never be answered.
        if wants.prove
            && committed
            && let Some((pd, _)) = cached
            && let Ok(Some(meta)) = self.config.store.load_block_meta(height)
            && !(pd.block.is_complete()
                && pd.block.original().header() == meta.block_id.part_set_header)
        {
            cached = None;
        }
        let Some((pd, cached_round)) = cached else {
            if wants.prove && committed {
                // The block store is read without the state lock.
                let to = p.peer.clone();
                drop(guard);
                self.handle_stored_wants(&to, wants);
                return;
            }
            tracing::debug!(%peer, height, round, "received part state request for unknown proposal");
            return;
        };
        let parts = &pd.block;
        if wants.parts.size() != parts.total() as usize {
            tracing::error!(
                %peer,
                height,
                round,
                expected = parts.total(),
                received = wants.parts.size(),
                "received want part with invalid parts size"
            );
            return;
        }
        let can_send = parts.bit_array().and(&wants.parts);
        // Skip the parts this peer was already sent `MAX_SERVES_PER_PART`
        // times.
        let block_hash = parts.original().header().hash;
        let to_send = p.unserved_parts(height, cached_round, &block_hash, &can_send);

        // Only keep per-peer request state for a proposal cached at
        // exactly this height and round, which pruning bounds. If the peer
        // state caps refuse the counter, serve the want without it.
        let mut untracked_remaining = i64::from(wants.missing_parts_count);
        let tracked = st
            .proposals
            .get(&height)
            .is_some_and(|rounds| rounds.contains_key(&round))
            && p.set_remaining_requests(height, round, untracked_remaining);
        let mut sent = Vec::new();
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Go's uint32(index) truncates the same way; part indexes are below the part total, a uint32"
        )]
        for idx in to_send.true_indices() {
            let remaining = if tracked {
                p.remaining_requests(height, round)
            } else {
                untracked_remaining
            };
            if remaining <= 0 {
                break;
            }
            let Some(part) = parts.get_part(idx as u32) else {
                continue;
            };
            let rp = RecoveryPart {
                height,
                round,
                index: idx as u32,
                data: part.bytes,
                proof: wants.prove.then_some(part.proof),
            };
            // The peer's send queue is full, so stop.
            if !p
                .peer
                .try_send(DATA_CHANNEL, wrap(&Message::RecoveryPart(rp)))
            {
                tracing::debug!(%peer, height, round, part = idx, "failed to send part");
                break;
            }
            sent.push(idx);
            if tracked {
                p.decrease_remaining_requests(height, round, 1);
            } else {
                untracked_remaining -= 1;
            }
        }
        p.record_served_parts(height, cached_round, &block_hash, &sent);
        let still_missing = wants.parts.sub(&can_send);
        if tracked && !still_missing.is_empty() {
            p.add_wants(height, round, &still_missing);
        }
    }

    /// `handleStoredWants`: serves a catch-up want for a committed height
    /// that is not cached. It loads from the block store only the parts it
    /// sends, stops at the first failed send, and takes each part load
    /// from a budget that all peers share. This bounds the work that small
    /// want messages can cause. It keeps no state for the peer and runs
    /// without the state lock.
    fn handle_stored_wants(&self, peer: &Arc<Peer>, wants: &WantParts) {
        let (height, round) = (wants.height, wants.round);
        let store = &self.config.store;
        let Ok(Some(meta)) = store.load_block_meta(height) else {
            tracing::debug!(peer = %peer.id(), height, "received catchup want for unknown height");
            return;
        };
        // The block store keeps only the original parts. A want covers the
        // original and parity parts, so its size is twice the original
        // total.
        let total = meta.block_id.part_set_header.total as usize;
        if wants.parts.size() != total * 2 {
            tracing::error!(
                peer = %peer.id(),
                height,
                round,
                expected = total * 2,
                received = wants.parts.size(),
                "received want part with invalid parts size"
            );
            return;
        }
        // The peer chooses the round, so its remaining requests are
        // counted here and not in its `PeerState`, which pruning would not
        // bound.
        let mut remaining = wants.missing_parts_count;
        for idx in wants.parts.true_indices() {
            // Indices are ascending, so the rest are parity parts.
            if idx >= total || remaining <= 0 {
                break;
            }
            if !lock(&self.stored_parts_budget).allow() {
                tracing::debug!(peer = %peer.id(), height, "stored parts budget exhausted");
                break;
            }
            let Ok(Some(part)) = store.load_block_part(height, idx) else {
                tracing::error!(height, part = idx, "stored block part not found");
                return;
            };
            let rp = RecoveryPart {
                height,
                round,
                index: part.index,
                data: part.bytes,
                proof: Some(part.proof),
            };
            if !peer.try_send(DATA_CHANNEL, wrap(&Message::RecoveryPart(rp))) {
                tracing::debug!(peer = %peer.id(), height, part = idx, "failed to send stored part");
                break;
            }
            remaining -= 1;
        }
    }

    /// `handleRecoveryPart`.
    fn handle_recovery_part(&self, peer: NodeId, part: &RecoveryPart) {
        if !self.is_started() {
            return;
        }
        let (height, round) = (part.height, part.round);
        let mut st = lock(&self.state);
        if !st.peers.contains_key(&peer) && peer != self.self_id {
            return;
        }
        // celestia-core v0.43: proven parts answer catch-up wants, which
        // may be for a round the node has left. Only an incomplete cached
        // entry can take a part, so the store is never read here.
        if st
            .cached_round(height, round, part.proof.is_some())
            .is_none()
        {
            tracing::debug!(%peer, height, round, "received part for unknown proposal");
            return;
        }
        let Some(pd) = st.cached_mut(height, round) else {
            return;
        };
        if pd.block.has_part(part.index as usize) || pd.block.is_complete() {
            return;
        }
        // A set without parity, like one that fell back to originals,
        // takes no parity parts.
        if !pd.block.takes_part(part.index as usize) {
            return;
        }
        // Checked after the drops above, so that a dropped part does not
        // use up the peer's push allowance.
        let Some(admitted) = st.admit_part(peer, part) else {
            tracing::debug!(%peer, height, round, part = part.index, "dropping unrequested part");
            return;
        };
        let Some(pd) = st.cached_mut(height, round) else {
            return;
        };
        let proof = match pd.compact_block.get_proof(part.index) {
            Some(p) => p,
            None => match &part.proof {
                Some(p) if p.leaf_hash.len() == HASH_SIZE => p.clone(),
                Some(_) => return,
                None => {
                    tracing::error!(%peer, height, round, part = part.index, "proof not found");
                    return;
                }
            },
        };
        let added = match pd.block.add_part(part, proof.clone()) {
            Ok(a) => a,
            Err(e) => {
                tracing::error!(%peer, height, round, part = part.index, err = %e, "failed to add part to part set");
                return;
            }
        };
        let original_total = pd.block.original().total();
        let total = pd.block.total() as usize;
        let relevant = st.relevant(height, round);
        if let Some(p) = st.peers.get_mut(&peer)
            && relevant
        {
            p.decrease_concurrent_reqs(1);
        }
        if !added {
            Self::process_requests(&mut st, peer);
            return;
        }
        // Tell the other peers about a pushed part, so they can ask for
        // it. For a requested part, the want already did
        // (`send_wants_then_broadcast_haves`).
        if admitted == Admitted::Pushed {
            let haves = HaveParts {
                height,
                round,
                parts: vec![PartMetaData {
                    index: part.index,
                    hash: proof.leaf_hash.clone(),
                }],
            };
            st.broadcast_haves(&haves, peer, total);
        }
        if part.index < original_total {
            self.emit(Output::Part {
                height,
                round,
                part: Part {
                    index: part.index,
                    bytes: part.data.clone(),
                    proof: proof.clone(),
                },
            });
        }
        Self::clear_wants(&mut st, part, &proof);
        self.try_decode(&mut st, height, round, peer);
        Self::process_requests(&mut st, peer);
    }

    /// The decode branch of `handleRecoveryPart`.
    fn try_decode(&self, st: &mut State, height: i64, round: i32, from: NodeId) {
        let Some(pd) = st.cached_mut(height, round) else {
            return;
        };
        if !pd.block.can_decode() || pd.block.is_decoding {
            return;
        }
        let had = pd.block.original().bit_array();
        if let Err(e) = pd.block.decode() {
            tracing::error!(
                height,
                round,
                err = %e,
                "failed to decode parts, falling back to the original parts"
            );
            // The parity data or the last part length that the proposer
            // signed is wrong, so the parity parts are useless. Without
            // this, the parity parts keep counting as progress and the
            // missing originals are never requested.
            pd.block.fall_back_to_originals();
            // A decode that fails on the parity root has already rebuilt
            // the original parts, checked against the part-set header.
            let rebuilt: Vec<Part> = (0..pd.block.original().total())
                .filter(|i| !had.get(*i as usize).copied().unwrap_or(false))
                .filter_map(|i| pd.block.get_part(i))
                .collect();
            for part in rebuilt {
                self.emit(Output::Part {
                    height,
                    round,
                    part,
                });
            }
            return;
        }
        let total = pd.block.total();
        let original_total = pd.block.original().total();
        let mut haves = HaveParts {
            height,
            round,
            parts: Vec::new(),
        };
        let mut decoded = Vec::new();
        let mut all = Vec::new();
        for i in 0..total {
            let Some(p) = pd.block.get_part(i) else {
                tracing::error!(height, round, part = i, "failed to get decoded part");
                continue;
            };
            if i < original_total && !had.get(i as usize).copied().unwrap_or(false) {
                decoded.push(p.clone());
            }
            haves.parts.push(PartMetaData {
                index: i,
                hash: p.proof.leaf_hash.clone(),
            });
            all.push(p);
        }
        tracing::debug!(height, round, n = decoded.len(), "decoded block");
        for p in decoded {
            self.emit(Output::Part {
                height,
                round,
                part: p,
            });
        }
        st.broadcast_haves(&haves, from, total as usize);
        for p in all {
            let rp = RecoveryPart {
                height,
                round,
                index: p.index,
                data: p.bytes,
                proof: None,
            };
            Self::clear_wants(st, &rp, &p.proof);
        }
    }

    /// `clearWants`: serves parts that peers asked for earlier.
    fn clear_wants(st: &mut State, part: &RecoveryPart, proof: &Proof) {
        let msg = RecoveryPart {
            height: part.height,
            round: part.round,
            index: part.index,
            data: part.data.clone(),
            proof: Some(proof.clone()),
        };
        let bz = wrap(&Message::RecoveryPart(msg));
        for peer in st.peers.values_mut() {
            if !peer.wants_part(part.height, part.round, part.index) {
                continue;
            }
            if peer.remaining_requests(part.height, part.round) <= 0 {
                continue;
            }
            if !peer.peer.try_send(DATA_CHANNEL, bz.clone()) {
                tracing::error!(peer = %peer.peer.id(), part = part.index, "failed to send part");
                continue;
            }
            if peer
                .set_have(part.height, part.round, part.index as usize)
                .is_err()
            {
                continue;
            }
            if peer
                .set_want(part.height, part.round, part.index as usize, false)
                .is_err()
            {
                continue;
            }
            peer.decrease_remaining_requests(part.height, part.round, 1);
        }
    }

    // ------------------------------------------------------------------
    // Catch-up (catchup.go)

    /// `retryWants`: re-requests (with proofs) the missing original parts
    /// of every unfinished height.
    pub fn retry_wants(&self) {
        if !self.is_started() {
            return;
        }
        let committed = self.config.store.height();
        let mut st = lock(&self.state);
        let data = st.unfinished_heights(committed);
        let mut peer_ids: Vec<NodeId> = st.peers.keys().copied().collect();
        for (height, round) in data {
            let Some(pd) = st.cached(height, round) else {
                continue;
            };
            if pd.block.is_complete() {
                continue;
            }
            let mut missing = pd.block.missing_original();
            if missing.is_empty() {
                tracing::error!(height, round, "no missing parts yet block is incomplete");
                continue;
            }
            let total = pd.block.total() as usize;
            let have_count = pd.block.bit_array().count();
            peer_ids.shuffle(&mut rand::rng());
            for id in &peer_ids {
                let Some(peer) = st.peers.get_mut(id) else {
                    continue;
                };
                if peer.consensus_peer_state.get_height() < height.saturating_sub(1) {
                    tracing::debug!("retryWants: skipping peer");
                    continue;
                }
                // A peer may drop a request (a full send queue, or a
                // request without proofs for a height it has committed
                // since, #986). Old requests expire, so the parts are
                // asked of this peer again.
                peer.expire_requests(height, round, REQUEST_TIMEOUT);
                let mut mc = missing.clone();
                if let Some(reqs) = peer.requests(height, round) {
                    mc = mc.sub(reqs);
                }
                if mc.is_empty() {
                    continue;
                }
                let missing_count = count_remaining_parts(total, have_count);
                if missing_count == 0 {
                    continue;
                }
                let want = WantParts {
                    parts: mc.clone(),
                    height,
                    round,
                    prove: true,
                    missing_parts_count: missing_count,
                };
                let msg = wrap(&Message::WantParts(want));
                if !peer.request_parts(height, round, &mc, WANT_CHANNEL, msg) {
                    tracing::error!(peer = %id, height, round, "failed to send want part");
                    continue;
                }
                tracing::debug!(peer = %id, height, round, parts = %mc, "catchup request");
                // The count includes this peer's request, hence `>`.
                for idx in mc.true_indices() {
                    if st.count_requests(height, round, idx).len() > req_limit(total) {
                        missing.set(idx, false);
                    }
                }
            }
        }
    }

    /// `applyCachedProposalIfAvailable`.
    fn apply_cached_proposal_if_available(&self) {
        let mut st = lock(&self.state);
        let (h, r) = (st.height, st.round);
        if st.cached(h, r).is_some() {
            return;
        }
        let ids: Vec<NodeId> = st.peers.keys().copied().collect();
        for id in ids {
            let Some(cb) = st.peers.get(&id).and_then(|p| p.unverified_proposal(h)) else {
                continue;
            };
            if cb.proposal.round != r {
                continue;
            }
            if let Err(e) = self.validate_compact_block(&st, &cb) {
                tracing::debug!(height = h, round = r, peer = %id, err = %e, "cached proposal failed validation");
                continue;
            }
            tracing::info!(height = h, round = r, peer = %id, "applying cached proposal from catchup");
            if self.handle_cached_compact_block(&mut st, &cb) {
                self.grant_push_to_cached_senders(&mut st, &cb);
                if let Some(p) = st.peers.get_mut(&id) {
                    p.delete_unverified_proposal(h);
                }
                drop(st);
                return;
            }
        }
    }

    /// `grantPushToCachedSenders`: lets every peer whose own cached compact
    /// block is valid and matches the applied one push its parts. Cached
    /// entries are unverified, so a matching block ID is not enough.
    fn grant_push_to_cached_senders(&self, st: &mut State, applied: &Arc<CompactBlock>) {
        let ids: Vec<NodeId> = st.peers.keys().copied().collect();
        for id in ids {
            let Some(cached) = st
                .peers
                .get(&id)
                .and_then(|p| p.unverified_proposal(applied.proposal.height))
            else {
                continue;
            };
            if cached.proposal.round != applied.proposal.round
                || cached.proposal.block_id != applied.proposal.block_id
            {
                continue;
            }
            if !Arc::ptr_eq(&cached, applied) {
                if self.validate_compact_block(st, &cached).is_err() {
                    continue;
                }
                // The signature does not cover the part hashes.
                if cached.proofs().is_err() {
                    continue;
                }
            }
            if let Some(p) = st.peers.get_mut(&id) {
                p.grant_push_allowance(applied);
            }
        }
    }

    /// `handleCachedCompactBlock`.
    fn handle_cached_compact_block(&self, st: &mut State, cb: &Arc<CompactBlock>) -> bool {
        if let Err(e) = cb.proofs() {
            tracing::error!(err = %e, "cached compact block has invalid proofs");
            return false;
        }
        if !st.add_proposal(cb) {
            tracing::debug!(
                height = cb.proposal.height,
                round = cb.proposal.round,
                "cached proposal already exists"
            );
        }
        let forward = match st.cached_mut(cb.proposal.height, cb.proposal.round) {
            Some(pd) if same_proposal_identity(pd, cb) => {
                pd.catchup = true;
                let forward = !pd.forwarded;
                pd.forwarded = true;
                forward
            }
            Some(_) => {
                tracing::error!(
                    height = cb.proposal.height,
                    round = cb.proposal.round,
                    "cached compact block conflicts with existing proposal, rejecting"
                );
                return false;
            }
            None => return false,
        };
        Self::reset_retry(st, &self.retry_notify);
        let Some(me) = self.me.upgrade() else {
            if forward
                && let Some(pd) = st.cached_mut(cb.proposal.height, cb.proposal.round)
                && same_proposal_identity(pd, cb)
            {
                pd.forwarded = false;
            }
            return false;
        };
        let deliver_cb = cb.clone();
        if std::thread::Builder::new()
            .name("propagation-cached-delivery".into())
            .spawn(move || me.deliver_cached_compact_block(deliver_cb, forward))
            .is_err()
        {
            if forward
                && let Some(pd) = st.cached_mut(cb.proposal.height, cb.proposal.round)
                && same_proposal_identity(pd, cb)
            {
                pd.forwarded = false;
            }
            tracing::error!("failed to spawn cached compact block delivery");
            return false;
        }
        true
    }

    /// `deliverCachedCompactBlock`: forward a cached proposal, recover its
    /// parts and request the remainder outside the consensus receive routine.
    /// An arbitrary output callback already in progress cannot be cancelled;
    /// the production sink is an unbounded channel send.
    fn deliver_cached_compact_block(&self, cb: Arc<CompactBlock>, forward: bool) {
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        if forward {
            self.emit(Output::Proposal {
                proposal: cb.proposal.clone(),
                from: self.self_id.to_string(),
            });
        }
        if self.stopped.load(Ordering::SeqCst) {
            return;
        }
        let recovered = {
            let mut st = lock(&self.state);
            self.recover_parts_from_mempool(&mut st, &cb)
        };
        for part in recovered.parts {
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            self.emit(Output::Part {
                height: cb.proposal.height,
                round: cb.proposal.round,
                part,
            });
        }
        if let Some((haves, total)) = recovered.haves {
            let mut st = lock(&self.state);
            let current = st
                .relevant(cb.proposal.height, cb.proposal.round)
                .then(|| st.cached(cb.proposal.height, cb.proposal.round))
                .flatten()
                .is_some_and(|pd| same_proposal_identity(pd, &cb));
            if current {
                st.broadcast_haves(&haves, self.self_id, total);
            }
        }
        if !self.stopped.load(Ordering::SeqCst) {
            self.retry_wants();
        }
    }

    /// The retry ticker (`ticker.C` → `retryWants`).
    async fn retry_routine(self: Arc<Self>) {
        loop {
            if self.stopped.load(Ordering::SeqCst) {
                return;
            }
            let deadline = lock(&self.state).retry_deadline;
            let now = Instant::now();
            if now >= deadline {
                lock(&self.state).retry_deadline = now + RETRY_TIME;
                self.retry_wants();
                continue;
            }
            tokio::select! {
                () = tokio::time::sleep(deadline - now) => {}
                () = self.retry_notify.notified() => {}
            }
        }
    }

    /// Peer IDs known to the reactor (tests / diagnostics).
    #[must_use]
    pub fn peer_ids(&self) -> Vec<NodeId> {
        lock(&self.state).peers.keys().copied().collect()
    }

    /// `IsLegacyPropagation`.
    #[must_use]
    pub fn is_legacy_propagation(ni: &p2p::NodeInfo) -> bool {
        !ni.channels
            .iter()
            .any(|&c| c == DATA_CHANNEL || c == WANT_CHANNEL)
    }
}

impl Propagator for Reactor {
    fn get_proposal(&self, height: i64, round: i32) -> Option<(Proposal, PartSet)> {
        let st = lock(&self.state);
        let r = st.cached_round(height, round, true)?;
        st.cached(height, r).map(|pd| {
            (
                pd.compact_block.proposal.clone(),
                pd.block.original().clone(),
            )
        })
    }

    fn has_complete_block(&self, height: i64, round: i32, psh: &PartSetHeader) -> bool {
        let st = lock(&self.state);
        st.cached_round(height, round, true)
            .and_then(|r| st.cached(height, r))
            .is_some_and(|pd| {
                let parts = pd.block.original();
                parts.is_complete() && parts.has_header(psh)
            })
    }

    fn propose_block(
        &self,
        proposal: &Proposal,
        parts: &PartSet,
        txs: Vec<TxMetaData>,
        signer: &dyn privval::PrivValidator,
    ) -> Result<(), String> {
        let (parity, last_len) = erasure::encode(parts, BLOCK_PART_SIZE_BYTES).map_err(|e| {
            tracing::error!(err = %e, "failed to encode block");
            e
        })?;
        let mut hashes = Vec::with_capacity((parts.total() + parity.total()) as usize);
        let mut proofs = Vec::with_capacity(hashes.capacity());
        for ps in [parts, &parity] {
            for i in 0..ps.total() as usize {
                let p = ps.get_part(i).ok_or("missing part")?;
                hashes.push(p.proof.leaf_hash.clone());
                proofs.push(p.proof);
            }
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "last_len is the length of one part, at most BLOCK_PART_SIZE_BYTES"
        )]
        let mut cb = CompactBlock {
            proposal: proposal.clone(),
            last_len: last_len as u32,
            bp_hash: parity.hash().to_vec(),
            blobs: txs,
            parts_hashes: hashes,
            ..CompactBlock::default()
        };
        cb.set_proof_cache(proofs);
        cb.signature = signer
            .sign_raw_bytes(&self.config.chain_id, COMPACT_BLOCK_UID, &cb.sign_bytes())
            .map_err(|e| {
                tracing::error!(err = %e, height = proposal.height, round = proposal.round, "failed to sign compact block");
                e.to_string()
            })?;
        let cb = Arc::new(cb);
        self.handle_compact_block(cb.clone(), self.self_id, true);

        let mut st = lock(&self.state);
        let (h, r) = (proposal.height, proposal.round);
        let Some(pd) = st.relevant(h, r).then(|| st.cached_mut(h, r)).flatten() else {
            return Err(format!(
                "failed to get all state for this node's proposal {h}/{r}"
            ));
        };
        pd.block.set_proposal_data(parts.clone(), parity.clone());
        let total = pd.block.total() as usize;
        // The parts no mempool can rebuild (header, evidence, last commit).
        let uncovered =
            uncovered_parts(&cb.blobs, parts.total(), BLOCK_PART_SIZE_BYTES, cb.last_len);
        let pushed: Vec<(u32, Vec<u8>)> = uncovered
            .iter()
            .flatten()
            .filter_map(|i| parts.get_part(*i as usize))
            .map(|part| {
                let msg = Message::RecoveryPart(RecoveryPart {
                    height: h,
                    round: r,
                    index: part.index,
                    data: part.bytes,
                    proof: Some(part.proof),
                });
                (part.index, wrap(&msg))
            })
            .collect();
        let initial: Vec<PartMetaData> =
            advertised_original_parts(uncovered.as_deref(), parts.total())
                .into_iter()
                .filter_map(|i| parts.get_part(i as usize))
                .map(|part| PartMetaData {
                    index: part.index,
                    hash: part.proof.leaf_hash,
                })
                .collect();
        let cb_msg = wrap(&Message::CompactBlock(Box::new((*cb).clone())));
        let parity_bits = BitArray::from_fn(parity.total() as usize, |i| parity.has_part(i));
        let ids: Vec<NodeId> = st.peers.keys().copied().collect();
        let chunks = chunk_parts(&parity_bits, ids.len(), 1);
        for (index, id) in ids.iter().enumerate() {
            let Some(peer) = st.peers.get_mut(id) else {
                continue;
            };
            // The compact block goes first: it is what lets the peer accept
            // the pushed parts.
            if !peer.peer.try_send(DATA_CHANNEL, cb_msg.clone()) {
                tracing::debug!(peer = %id, "failed to send proposal to peer");
                continue;
            }
            // The pushed parts go before the haves, so the peer holds them
            // when it reads the haves and does not ask for them.
            for (part, msg) in &pushed {
                if !peer.peer.try_send(DATA_CHANNEL, msg.clone()) {
                    tracing::error!(peer = %id, height = h, round = r, part, "failed to push part");
                }
            }
            let mut meta = initial.clone();
            #[expect(
                clippy::cast_possible_truncation,
                reason = "Go's uint32(index) truncates the same way; part indexes are below the part total, a uint32"
            )]
            for pi in chunks[index].true_indices() {
                if let Some(p) = parity.get_part(pi) {
                    meta.push(PartMetaData {
                        index: parity.total() + pi as u32,
                        hash: p.proof.leaf_hash,
                    });
                }
            }
            let have = HaveParts {
                height: h,
                round: r,
                parts: meta,
            };
            if !peer
                .peer
                .try_send(DATA_CHANNEL, wrap(&Message::HaveParts(have.clone())))
            {
                tracing::error!(peer = %id, height = h, round = r, "failed to send have part");
                continue;
            }
            let _ = peer.initialize(h, r, total);
            for part in &have.parts {
                if peer.set_have(h, r, part.index as usize).is_err() {
                    continue;
                }
                peer.consensus_peer_state
                    .set_has_proposal_block_part(h, r, part.index as usize);
            }
        }
        Ok(())
    }

    fn add_commitment(&self, height: i64, round: i32, psh: &PartSetHeader) {
        tracing::info!(height, round, psh = %psh, "adding commitment");
        {
            let mut st = lock(&self.state);
            if let Some(existing) = st.cached_mut(height, round) {
                if existing.block.original().header() == *psh {
                    // celestia-core v0.43: a proposal held only in part
                    // may be committed after the node moved on (or was
                    // restored by a WAL replay, #1025): mark it for
                    // catch-up and ask for the missing parts now.
                    if !existing.catchup && !existing.block.is_complete() {
                        existing.catchup = true;
                        drop(st);
                        self.retry_wants_async();
                    }
                    return;
                }
                tracing::error!(height, round, "replacing existing proposal with new one");
                for p in st.peers.values_mut() {
                    p.delete_round(height, round);
                }
            }
            let combined = CombinedPartSet::from_original(
                PartSet::from_header(psh, BLOCK_PART_SIZE_BYTES),
                true,
            );
            let cb = CompactBlock {
                proposal: Proposal {
                    height,
                    round,
                    ..Proposal::default()
                },
                ..CompactBlock::default()
            };
            st.proposals.entry(height).or_default().insert(
                round,
                ProposalData {
                    compact_block: Arc::new(cb),
                    catchup: true,
                    forwarded: false,
                    block: combined,
                    max_requests: BitArray::new(psh.total as usize * 2),
                },
            );
            st.height = height;
            st.round = 0;
            Self::reset_retry(&mut st, &self.retry_notify);
        }
        self.retry_wants_async();
    }

    fn add_block(&self, height: i64, round: i32, parts: &PartSet) {
        self.add_complete_block(height, round, parts, true);
    }

    fn add_proposed_block(&self, height: i64, round: i32, parts: &PartSet) {
        self.add_complete_block(height, round, parts, false);
    }

    fn prune(&self, committed_height: i64) {
        let mut st = lock(&self.state);
        for p in st.peers.values_mut() {
            p.prune(committed_height);
        }
        st.proposals.retain(|h, _| *h >= committed_height);
        st.height = committed_height;
        st.reset_request_counts();
        Self::reset_retry(&mut st, &self.retry_notify);
        let ids: Vec<NodeId> = st.peers.keys().copied().collect();
        for id in ids {
            Self::process_requests(&mut st, id);
        }
        // Only a height with an incomplete entry has wants to serve: the
        // usual commit, and block sync's many heights per second, start
        // nothing and read nothing from the store.
        let incomplete = st
            .proposals
            .get(&committed_height)
            .is_some_and(|rounds| rounds.values().any(|pd| !pd.block.is_complete()));
        drop(st);
        if incomplete {
            self.serve_committed_async(committed_height);
        }
    }

    fn set_block_max_bytes(&self, max_bytes: i64) {
        lock(&self.state).block_max_bytes = max_bytes;
    }

    fn set_consensus_state(&self, height: i64, round: i32, proposer: &PubKey) {
        {
            let mut st = lock(&self.state);
            st.current_proposer = Some(proposer.clone());
            let committed = self.config.store.height();
            let prev = st.height;
            st.round = round;
            st.height = height;
            if height > prev
                && height == committed + 1
                && let Some(props) = st.proposals.get_mut(&height)
            {
                for pd in props.values_mut() {
                    pd.catchup = true;
                }
            }
            st.reset_request_counts();
            let ids: Vec<NodeId> = st.peers.keys().copied().collect();
            for id in ids {
                Self::process_requests(&mut st, id);
            }
        }
        self.apply_cached_proposal_if_available();
    }

    fn start_processing(&self) {
        self.started.store(true, Ordering::SeqCst);
        self.retry_wants();
    }

    fn is_catching_up(&self) -> bool {
        let committed = self.config.store.height();
        !lock(&self.state).unfinished_heights(committed).is_empty()
    }
}

impl p2p::Reactor for Reactor {
    fn name(&self) -> String {
        "Recovery".into()
    }

    fn channels(&self) -> Vec<ChannelDescriptor> {
        vec![
            ChannelDescriptor {
                id: WANT_CHANNEL,
                priority: 145,
                send_queue_capacity: 20_000,
                recv_message_capacity: MAX_MSG_SIZE,
                ..ChannelDescriptor::new(WANT_CHANNEL, 145)
            }
            .fill_defaults(),
            ChannelDescriptor {
                id: DATA_CHANNEL,
                priority: 140,
                send_queue_capacity: 20_000,
                send_queue_capacity_bytes: crate::DATA_CHANNEL_SEND_QUEUE_BYTES,
                recv_message_capacity: MAX_MSG_SIZE,
                ..ChannelDescriptor::new(DATA_CHANNEL, 140)
            }
            .fill_defaults(),
        ]
    }

    fn set_switch(&self, switch: WeakSwitch) {
        *lock(&self.switch) = switch;
    }

    fn on_start(self: Arc<Self>) -> Result<(), String> {
        tokio::spawn(self.clone().retry_routine());
        Ok(())
    }

    fn on_stop(&self) {
        self.stopped.store(true, Ordering::SeqCst);
        self.retry_notify.notify_one();
    }

    fn init_peer(&self, peer: &Arc<Peer>) -> Result<(), String> {
        if peer.id() == self.self_id {
            return Err("cannot connect to self".into());
        }
        if Self::is_legacy_propagation(peer.node_info()) {
            return Err("peer is only using legacy propagation".into());
        }
        if lock(&self.state).peers.contains_key(&peer.id()) {
            return Err("peer already exists".into());
        }
        Ok(())
    }

    fn add_peer(&self, peer: &Arc<Peer>) {
        let editor: Arc<dyn crate::PeerStateEditor> = if let Some(h) = peer
            .get(PEER_STATE_EDITOR_KEY)
            .and_then(|d| d.downcast::<EditorHandle>().ok())
        {
            h.0.clone()
        } else {
            tracing::error!(peer = %peer.id(), "failed to load consensus peer state");
            Arc::new(NoOpEditor)
        };
        let mut st = lock(&self.state);
        st.peers
            .insert(peer.id(), PeerState::new(peer.clone(), editor));
        let (h, r) = (st.height, st.round);
        let Some(pd) = st.cached(h, r) else {
            return;
        };
        if pd.compact_block.parts_hashes.is_empty() {
            return;
        }
        let bz = wrap(&Message::CompactBlock(Box::new(
            (*pd.compact_block).clone(),
        )));
        if !peer.try_send(DATA_CHANNEL, bz) {
            tracing::debug!(peer = %peer.id(), "failed to send proposal to peer");
        }
    }

    fn remove_peer(&self, peer: &Arc<Peer>, _reason: &str) {
        lock(&self.state).peers.remove(&peer.id());
    }

    fn receive(&self, e: Envelope) -> Result<(), String> {
        let msg = Message::decode(&e.message).map_err(|err| {
            tracing::error!(src = %e.src.id(), ch = e.channel_id, err = %err, "Error decoding message");
            err
        })?;
        let from = e.src.id();
        match (e.channel_id, msg) {
            (DATA_CHANNEL, Message::CompactBlock(cb)) => {
                self.handle_compact_block(Arc::new(*cb), from, false);
            }
            (DATA_CHANNEL, Message::HaveParts(h)) => self.handle_haves(from, &h),
            (DATA_CHANNEL, Message::RecoveryPart(p)) => self.handle_recovery_part(from, &p),
            (WANT_CHANNEL, Message::WantParts(w)) => self.handle_wants(from, &w),
            (ch, m) => {
                tracing::error!(ch, msg = ?std::mem::discriminant(&m), "Unknown message type");
            }
        }
        self.run_deferred_stops();
        Ok(())
    }

    fn queue_size(&self) -> usize {
        REACTOR_INCOMING_MESSAGE_QUEUE_SIZE
    }
}

/// Test hook: the reactor's view of a part set (cached proposals only).
impl Reactor {
    /// The combined part-set bit array of a cached proposal.
    #[must_use]
    pub fn cached_parts(&self, height: i64, round: i32) -> Option<BitArray> {
        lock(&self.state)
            .cached(height, round)
            .map(|pd| pd.block.bit_array().clone())
    }

    /// `addBlock`: stores a complete block consensus holds for (height,
    /// round) and answers the wants peers parked on an incomplete entry.
    /// With `replace`, an entry for another block is replaced. A complete
    /// entry is kept. An incomplete entry for the same block keeps its
    /// compact block and flags.
    fn add_complete_block(&self, height: i64, round: i32, parts: &PartSet, replace: bool) {
        if !parts.is_complete() {
            return;
        }
        let psh = parts.header();
        let mut entry = ProposalData {
            compact_block: Arc::new(CompactBlock {
                proposal: Proposal {
                    height,
                    round,
                    ..Proposal::default()
                },
                ..CompactBlock::default()
            }),
            block: CombinedPartSet::from_original(parts.clone(), true),
            max_requests: BitArray::new(psh.total as usize * 2),
            catchup: false,
            forwarded: false,
        };
        let mut st = lock(&self.state);
        match st.cached(height, round) {
            None => {}
            Some(existing) if existing.block.original().header() != psh => {
                if !replace {
                    return;
                }
                for p in st.peers.values_mut() {
                    p.delete_round(height, round);
                }
            }
            Some(existing) if existing.block.is_complete() => return,
            Some(existing) => {
                entry.compact_block = existing.compact_block.clone();
                entry.catchup = existing.catchup;
                entry.forwarded = existing.forwarded;
            }
        }
        st.proposals.entry(height).or_default().insert(round, entry);
        for i in 0..parts.total() {
            let Some(part) = parts.get_part(i as usize) else {
                continue;
            };
            let rp = RecoveryPart {
                height,
                round,
                index: part.index,
                data: part.bytes,
                proof: None,
            };
            Self::clear_wants(&mut st, &rp, &part.proof);
        }
    }

    /// Test hook: lets `peer` answer with this part of a cached proposal,
    /// as if it was asked for the part and the request then expired.
    /// `false` when the proposal is not cached or the peer is unknown.
    #[doc(hidden)]
    pub fn expect_part(&self, peer: &NodeId, height: i64, round: i32, index: u32) -> bool {
        let mut st = lock(&self.state);
        let Some(total) = st.cached(height, round).map(|pd| pd.block.total()) else {
            return false;
        };
        st.peers
            .get_mut(peer)
            .is_some_and(|p| p.expect_part(height, round, total as usize, index))
    }

    /// Whether a cached proposal is marked for catch-up.
    #[must_use]
    pub fn cached_is_catchup(&self, height: i64, round: i32) -> Option<bool> {
        lock(&self.state).cached(height, round).map(|pd| pd.catchup)
    }

    /// Replaces the budget for block parts loaded from the block store
    /// (`storedPartsBudget`): `burst` parts at once, refilled at `rate`
    /// parts per second.
    pub fn set_stored_parts_budget(&self, rate: f64, burst: f64) {
        *lock(&self.stored_parts_budget) = TokenBucket::new(rate, burst);
    }

    /// How many (height, round) entries the reactor keeps for a peer.
    #[must_use]
    pub fn tracked_rounds(&self, peer: &NodeId) -> Option<usize> {
        lock(&self.state)
            .peers
            .get(peer)
            .map(PeerState::tracked_rounds)
    }

    /// Weak self (for spawned tasks).
    #[must_use]
    pub fn weak(&self) -> Weak<Self> {
        self.me.clone()
    }
}

#[cfg(test)]
mod forwarding_tests {
    use std::sync::mpsc::sync_channel;
    use std::time::{Duration, Instant};

    use kvdb::MemBackend;
    use serde_json::Value;

    use super::*;

    #[derive(Debug)]
    struct EmptyMempool;

    impl Mempool for EmptyMempool {
        fn get_tx_by_key(&self, _: &[u8; 32]) -> Option<Vec<u8>> {
            None
        }
    }

    #[derive(Debug)]
    struct FixtureMempool(Vec<u8>);

    impl Mempool for FixtureMempool {
        fn get_tx_by_key(&self, _: &[u8; 32]) -> Option<Vec<u8>> {
            Some(self.0.clone())
        }
    }

    fn fixture_compact_block() -> Arc<CompactBlock> {
        let path = concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../../conformance/fixtures/consensus/propagation.json"
        );
        let doc: Value = serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap();
        let encoded = doc["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|msg| msg["name"] == "compact_block")
            .unwrap()["hex"]
            .as_str()
            .unwrap();
        let Message::CompactBlock(cb) = Message::decode(&hex::decode(encoded).unwrap()).unwrap()
        else {
            panic!("fixture is not a compact block")
        };
        Arc::new(*cb)
    }

    fn reactor_with_mempool(mempool: Arc<dyn Mempool>) -> Arc<Reactor> {
        Reactor::new(
            NodeId([1; 20]),
            Config {
                store: BlockStore::new(Arc::new(MemBackend::new())).unwrap(),
                mempool,
                chain_id: "test-chain".into(),
                block_max_bytes: -1,
            },
        )
    }

    fn reactor() -> Arc<Reactor> {
        reactor_with_mempool(Arc::new(EmptyMempool))
    }

    fn recoverable_compact_block(tx: &[u8]) -> Arc<CompactBlock> {
        let wrapped = ctypes::proto::mempool::Txs {
            txs: vec![tx.to_vec()],
        }
        .encode_to_vec();
        let original = PartSet::from_data(&wrapped, BLOCK_PART_SIZE_BYTES).unwrap();
        let (parity, last_len) = erasure::encode(&original, BLOCK_PART_SIZE_BYTES).unwrap();
        let mut parts_hashes = Vec::new();
        for part_set in [&original, &parity] {
            for index in 0..part_set.total() as usize {
                parts_hashes.push(part_set.get_part(index).unwrap().proof.leaf_hash);
            }
        }
        let mut cb = CompactBlock {
            bp_hash: parity.hash().to_vec(),
            blobs: vec![TxMetaData {
                hash: vec![3; 32],
                start: 0,
                end: u32::try_from(wrapped.len()).unwrap(),
            }],
            last_len: u32::try_from(last_len).unwrap(),
            parts_hashes,
            ..CompactBlock::default()
        };
        cb.proposal.height = 1;
        cb.proposal.block_id.hash = vec![4; 32];
        cb.proposal.block_id.part_set_header = original.header();
        Arc::new(cb)
    }

    /// The parts-count check follows `Block.MaxBytes` updates without
    /// restarting the reactor (a governance change raises the limit).
    #[test]
    fn compact_block_size_check_follows_block_max_bytes_updates() {
        let key = crypto::ed25519::private_key_from_seed(&[9; 32]);
        let proposer = PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(&key).unwrap());
        let mut cb = (*recoverable_compact_block(&vec![7; 200_000])).clone();
        assert!(cb.proposal.block_id.part_set_header.total > 1);
        cb.proposal.pol_round = -1;
        let chain_id = "test-chain";
        cb.proposal.signature =
            crypto::ed25519::sign(&key, &cb.proposal.sign_bytes(chain_id).unwrap())
                .unwrap()
                .to_vec();
        let raw = ctypes::canonical::raw_bytes_message_sign_bytes(
            chain_id,
            COMPACT_BLOCK_UID,
            &cb.sign_bytes(),
        )
        .unwrap();
        cb.signature = crypto::ed25519::sign(&key, &raw).unwrap().to_vec();

        let reactor = reactor();
        reactor.set_consensus_state(cb.proposal.height, cb.proposal.round, &proposer);

        // A one-part limit is below the compact block's size.
        reactor.set_block_max_bytes(i64::from(BLOCK_PART_SIZE_BYTES));
        let err = reactor
            .validate_compact_block(&lock(&reactor.state), &cb)
            .unwrap_err();
        assert!(err.contains("too many parts"), "{err}");

        reactor.set_block_max_bytes(ctypes::part_set::MAX_BLOCK_SIZE_BYTES);
        reactor
            .validate_compact_block(&lock(&reactor.state), &cb)
            .unwrap();
    }

    #[test]
    fn validated_compact_block_is_forwarded_once() {
        for precommit in [false, true] {
            let reactor = reactor();
            let cb = fixture_compact_block();
            if precommit {
                reactor.add_commitment(
                    cb.proposal.height,
                    cb.proposal.round,
                    &cb.proposal.block_id.part_set_header,
                );
            }
            let outputs = Arc::new(Mutex::new(Vec::new()));
            let captured = outputs.clone();
            reactor.set_output(Arc::new(move |output| lock(&captured).push(output)));
            let mut state = lock(&reactor.state);
            for _ in 0..10 {
                reactor.process_validated_compact_block(
                    &mut state,
                    cb.clone(),
                    NodeId([2; 20]),
                    false,
                );
            }
            drop(state);
            let outputs = lock(&outputs);
            assert_eq!(outputs.len(), 1, "precommit={precommit}");
            assert!(matches!(outputs[0], Output::Proposal { .. }));
        }
    }

    #[test]
    fn cached_compact_block_forwards_once_without_blocking() {
        let reactor = reactor();
        let cb = fixture_compact_block();
        let (send, receive) = sync_channel(0);
        reactor.set_output(Arc::new(move |output| send.send(output).unwrap()));

        let mut state = lock(&reactor.state);
        let start = Instant::now();
        for _ in 0..10 {
            assert!(reactor.handle_cached_compact_block(&mut state, &cb));
        }
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "cached delivery blocked the consensus receive routine"
        );
        drop(state);

        let output = receive.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(matches!(output, Output::Proposal { .. }));
        assert!(receive.recv_timeout(Duration::from_millis(200)).is_err());
    }

    #[test]
    fn cached_recovered_part_does_not_block_consensus_receive() {
        let tx = vec![7; 100];
        let reactor = reactor_with_mempool(Arc::new(FixtureMempool(tx.clone())));
        let cb = recoverable_compact_block(&tx);
        reactor.add_commitment(
            cb.proposal.height,
            cb.proposal.round,
            &cb.proposal.block_id.part_set_header,
        );

        // Each output may come once per delivery; the test makes two.
        let (proposal_send, proposal_receive) = sync_channel(4);
        let (part_started_send, part_started_receive) = sync_channel(4);
        let (part_send, part_receive) = sync_channel(0);
        reactor.set_output(Arc::new(move |output| match output {
            Output::Proposal { .. } => proposal_send.send(()).unwrap(),
            Output::Part { .. } => {
                part_started_send.send(()).unwrap();
                part_send.send(()).unwrap();
            }
        }));

        let mut state = lock(&reactor.state);
        let start = Instant::now();
        assert!(reactor.handle_cached_compact_block(&mut state, &cb));
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "cached delivery blocked the consensus receive routine"
        );
        drop(state);

        proposal_receive
            .recv_timeout(Duration::from_secs(2))
            .unwrap();
        part_started_receive
            .recv_timeout(Duration::from_secs(2))
            .unwrap();

        let start = Instant::now();
        let mut state = lock(&reactor.state);
        assert!(reactor.handle_cached_compact_block(&mut state, &cb));
        assert!(
            start.elapsed() < Duration::from_millis(500),
            "blocked recovered part stalled a duplicate receive"
        );
        drop(state);
        part_receive.recv_timeout(Duration::from_secs(2)).unwrap();
    }
}
