//! `state.BlockExecutor` (`state/execution.go`) and block validation
//! (`state/validation.go`), calling the application in process through
//! [`AppConn`].

use ctypes::proto::abci;
use ctypes::proto::abci::response_process_proposal::ProposalStatus;
use ctypes::proto::abci::response_verify_vote_extension::VerifyStatus;
use ctypes::{
    BLOCK_ID_FLAG_ABSENT, Block, BlockId, Data, ExtendedCommit, PartSet, Time, Tx, ValidatorSet,
    Vote, block::max_data_bytes,
};

use crate::block_store::BlockStore;
use crate::evidence::EvidencePool;
use crate::state::{
    State, add_duration, median_time, update_state, validate_validator_updates,
    validator_updates_from_abci,
};
use crate::state_store::StateStore;
use crate::{Error, Result, ctypes_err};
use std::time::{Duration, Instant};

/// A committed block as handed to [`BlockEventSink::fire_events`] (the
/// arguments of Go's `fireEvents`).
#[derive(Debug)]
pub struct FiredBlock<'a> {
    /// The block.
    pub block: &'a Block,
    /// Its id.
    pub block_id: &'a BlockId,
    /// The FinalizeBlock response.
    pub response: &'a abci::ResponseFinalizeBlock,
    /// Validator updates (CometBFT types).
    pub validator_updates: &'a [ctypes::Validator],
    /// `state.Validators` of the state after the block (Go passes the
    /// updated state's set to `EventDataSignedBlock`).
    pub validators: &'a ValidatorSet,
    /// The commit the block was applied with (its seen commit), if stored.
    pub seen_commit: Option<ctypes::Commit>,
}

/// Receives the events of every applied block (Go's `BlockEventPublisher`
/// passed to `fireEvents`, after the state is saved).
pub trait BlockEventSink: Send + Sync {
    /// `fireEvents`.
    fn fire_events(&self, fired: &FiredBlock<'_>);
}

/// `maxBlockTimeTolerance`: a block may not be this far ahead of the local
/// clock (Go `time.Duration` nanoseconds).
pub const MAX_BLOCK_TIME_TOLERANCE: i64 = 60 * 1_000_000_000;

/// The ABCI consensus connection (plus Info), called in process.
pub trait AppConn: Send {
    /// `Info`.
    fn info(&mut self) -> Result<abci::ResponseInfo>;
    /// `InitChain`.
    fn init_chain(&mut self, req: abci::RequestInitChain) -> Result<abci::ResponseInitChain>;
    /// `PrepareProposal`.
    fn prepare_proposal(
        &mut self,
        req: abci::RequestPrepareProposal,
    ) -> Result<abci::ResponsePrepareProposal>;
    /// `ProcessProposal`.
    fn process_proposal(
        &mut self,
        req: abci::RequestProcessProposal,
    ) -> Result<abci::ResponseProcessProposal>;
    /// `FinalizeBlock`.
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> Result<abci::ResponseFinalizeBlock>;
    /// `Commit`.
    fn commit(&mut self) -> Result<abci::ResponseCommit>;
    /// `ExtendVote` (default: no extension, like the SDK's default handler).
    fn extend_vote(&mut self, _req: abci::RequestExtendVote) -> Result<abci::ResponseExtendVote> {
        Ok(abci::ResponseExtendVote::default())
    }
    /// `VerifyVoteExtension` (default: accept).
    fn verify_vote_extension(
        &mut self,
        _req: abci::RequestVerifyVoteExtension,
    ) -> Result<abci::ResponseVerifyVoteExtension> {
        Ok(abci::ResponseVerifyVoteExtension {
            status: abci::response_verify_vote_extension::VerifyStatus::Accept.into(),
        })
    }
}

pub use mempool::{CachedTx, Mempool, MempoolLock};

/// `TxPreCheck(state)`: txs must fit an evidence-free block.
#[must_use]
pub fn tx_pre_check(state: &State) -> mempool::PreCheckFunc {
    let max = ctypes::block::max_data_bytes_no_evidence(
        state.consensus_params.block.max_bytes,
        state.validators.size(),
    )
    .unwrap_or(i64::MAX);
    mempool::pre_check_max_bytes(max)
}

/// `TxPostCheck(state)`: gas wanted within `Block.MaxGas`.
#[must_use]
pub fn tx_post_check(state: &State) -> mempool::PostCheckFunc {
    mempool::post_check_max_gas(state.consensus_params.block.max_gas)
}

/// `emptyMempool` (handshake replay, tests): never has transactions.
#[derive(Debug, Default, Clone, Copy)]
pub struct NopMempool;

struct NopLock;

impl MempoolLock for NopLock {
    fn flush_app_conn(&mut self) -> Result<(), mempool::MempoolError> {
        Ok(())
    }
    fn update(
        &mut self,
        _: i64,
        _: &[CachedTx],
        _: &[abci::ExecTxResult],
        _: Option<mempool::PreCheckFunc>,
        _: Option<mempool::PostCheckFunc>,
    ) -> Result<(), mempool::MempoolError> {
        Ok(())
    }
}

impl Mempool for NopMempool {
    fn check_tx(
        &self,
        _: &[u8],
        _: mempool::TxInfo,
    ) -> Result<abci::ResponseCheckTx, mempool::MempoolError> {
        Ok(abci::ResponseCheckTx::default())
    }
    fn remove_tx_by_key(&self, _: &mempool::TxKey) -> Result<(), mempool::MempoolError> {
        Ok(())
    }
    fn reap_max_bytes_max_gas(&self, _: i64, _: i64) -> Vec<CachedTx> {
        Vec::new()
    }
    fn reap_max_txs(&self, _: i64) -> Vec<CachedTx> {
        Vec::new()
    }
    fn lock(&self) -> Box<dyn MempoolLock + '_> {
        Box::new(NopLock)
    }
    fn flush(&self) {}
    fn enable_txs_available(&self) {}
    fn txs_available(&self) -> Option<std::sync::Arc<tokio::sync::Notify>> {
        None
    }
    fn size(&self) -> usize {
        0
    }
    fn size_bytes(&self) -> i64 {
        0
    }
    fn get_tx_by_key(&self, _: &mempool::TxKey) -> Option<CachedTx> {
        None
    }
    fn was_recently_evicted(&self, _: &mempool::TxKey) -> bool {
        false
    }
    fn was_recently_rejected(&self, _: &mempool::TxKey) -> (bool, u32, String) {
        (false, 0, String::new())
    }
}

/// `BlockExecutor`.
pub struct BlockExecutor {
    /// State store.
    pub state_store: StateStore,
    /// Block store.
    pub block_store: BlockStore,
    app: Box<dyn AppConn>,
    mempool: std::sync::Arc<dyn Mempool>,
    evpool: Box<dyn EvidencePool>,
    /// Number of states pruned so far.
    pub pruned_states: u64,
    event_sink: Option<std::sync::Arc<dyn BlockEventSink>>,
    prune_limit: Option<Box<dyn Fn(i64) -> i64 + Send + Sync>>,
    timings: ApplyTimings,
}

/// Wall time of each step of [`BlockExecutor::apply_verified_block`],
/// summed over the blocks applied by one executor (benchmarks and sync
/// diagnostics: which step of applying a block the time goes to).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ApplyTimings {
    /// Blocks applied.
    pub blocks: u64,
    /// The whole call.
    pub total: Duration,
    /// Loading the last validators and building the commit info and the
    /// FinalizeBlock request.
    pub prepare: Duration,
    /// The app's FinalizeBlock.
    pub finalize: Duration,
    /// The caller's hook between FinalizeBlock and the first write (block
    /// sync waits there for its concurrent block save).
    pub after_finalize: Duration,
    /// Block store: per-tx execution info.
    pub save_tx_info: Duration,
    /// State store: the FinalizeBlock response.
    pub save_response: Duration,
    /// Validator updates and the next state.
    pub update_state: Duration,
    /// The app's Commit with the mempool flush and update.
    pub commit: Duration,
    /// Evidence pool update.
    pub evidence: Duration,
    /// State store: the new state.
    pub save_state: Duration,
    /// Block and state pruning at the app's retain height.
    pub prune: Duration,
    /// The event sink (event bus, indexers).
    pub events: Duration,
}

impl ApplyTimings {
    /// The steps in the order they run, with their names.
    #[must_use]
    pub fn steps(&self) -> [(&'static str, Duration); 11] {
        [
            ("prepare", self.prepare),
            ("finalize", self.finalize),
            ("after_finalize", self.after_finalize),
            ("save_tx_info", self.save_tx_info),
            ("save_response", self.save_response),
            ("update_state", self.update_state),
            ("commit", self.commit),
            ("evidence", self.evidence),
            ("save_state", self.save_state),
            ("prune", self.prune),
            ("events", self.events),
        ]
    }
}

/// Adds the time since `*since` to `step` and restarts the clock.
fn lap(since: &mut Instant, step: &mut Duration) {
    let now = Instant::now();
    *step += now.duration_since(*since);
    *since = now;
}

impl std::fmt::Debug for BlockExecutor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BlockExecutor").finish_non_exhaustive()
    }
}

/// Strips celestia `BlobTx` wrappers (FinalizeBlock sees the inner tx).
fn finalize_txs(block: &Block) -> Vec<Vec<u8>> {
    block
        .data
        .txs
        .iter()
        .map(|tx| match ctypes::tx::unmarshal_blob_tx(&tx.0) {
            Some(b) => b.tx,
            None => tx.0.clone(),
        })
        .collect()
}

fn evidence_abci(block: &Block) -> Vec<abci::Misbehavior> {
    ctypes::evidence::evidence_list_to_abci(&block.evidence.evidence)
}

/// `BuildLastCommitInfo`.
pub fn build_last_commit_info(
    block: &Block,
    last_vals: &ValidatorSet,
    initial_height: i64,
) -> Result<abci::CommitInfo> {
    if block.header.height == initial_height {
        return Ok(abci::CommitInfo::default());
    }
    let lc = block
        .last_commit
        .as_ref()
        .ok_or_else(|| Error::new("nil LastCommit"))?;
    if lc.signatures.len() != last_vals.validators.len() {
        return Err(Error::new(format!(
            "commit size ({}) doesn't match validator set length ({}) at height {}",
            lc.signatures.len(),
            last_vals.validators.len(),
            block.header.height
        )));
    }
    let votes = last_vals
        .validators
        .iter()
        .zip(&lc.signatures)
        .map(|(v, cs)| abci::VoteInfo {
            validator: Some(abci::Validator {
                address: v.address.clone(),
                power: v.voting_power,
            }),
            block_id_flag: i32::from(cs.block_id_flag),
        })
        .collect();
    Ok(abci::CommitInfo {
        round: lc.round,
        votes,
    })
}

/// `BuildExtendedCommitInfo`.
pub fn build_extended_commit_info(
    ec: &ExtendedCommit,
    vals: &ValidatorSet,
    initial_height: i64,
    abci_params: &ctypes::params::AbciParams,
) -> Result<abci::ExtendedCommitInfo> {
    if ec.height < initial_height {
        return Ok(abci::ExtendedCommitInfo::default());
    }
    if ec.extended_signatures.len() != vals.validators.len() {
        return Err(Error::new(format!(
            "extended commit size ({}) does not match validator set length ({}) at height {}",
            ec.extended_signatures.len(),
            vals.validators.len(),
            ec.height
        )));
    }
    let ext_enabled = abci_params
        .vote_extensions_enabled(ec.height)
        .map_err(ctypes_err)?;
    let mut votes = Vec::with_capacity(vals.validators.len());
    for (i, v) in vals.validators.iter().enumerate() {
        let ecs = &ec.extended_signatures[i];
        if ecs.commit_sig.block_id_flag != BLOCK_ID_FLAG_ABSENT
            && ecs.commit_sig.validator_address != v.address
        {
            return Err(Error::new(format!(
                "validator address of extended commit signature in position {i} does not match the corresponding validator's at height {}",
                ec.height
            )));
        }
        ecs.ensure_extension(ext_enabled).map_err(|e| {
            Error::new(format!(
                "commit at height {} has problems with vote extension data; err {e}",
                ec.height
            ))
        })?;
        votes.push(abci::ExtendedVoteInfo {
            validator: Some(abci::Validator {
                address: v.address.clone(),
                power: v.voting_power,
            }),
            vote_extension: ecs.extension.clone(),
            extension_signature: ecs.extension_signature.clone(),
            block_id_flag: i32::from(ecs.commit_sig.block_id_flag),
        });
    }
    Ok(abci::ExtendedCommitInfo {
        round: ec.round,
        votes,
    })
}

/// `validateBlock`: the block against the state (`now` is the local clock).
pub fn validate_block(state: &State, block: &mut Block, now: Time) -> Result<()> {
    validate_block_opts(state, block, now, false)
}

fn validate_block_opts(
    state: &State,
    block: &mut Block,
    now: Time,
    skip_last_commit: bool,
) -> Result<()> {
    block.validate_basic().map_err(ctypes_err)?;
    let h = &block.header;
    if h.version != state.version {
        return Err(Error::new(format!(
            "wrong Block.Header.Version. Expected {:?}, got {:?}",
            state.version, h.version
        )));
    }
    if h.chain_id != state.chain_id {
        return Err(Error::new(format!(
            "wrong Block.Header.ChainID. Expected {}, got {}",
            state.chain_id, h.chain_id
        )));
    }
    if state.last_block_height == 0 && h.height != state.initial_height {
        return Err(Error::new(format!(
            "wrong Block.Header.Height. Expected {} for initial block, got {}",
            h.height, state.initial_height
        )));
    }
    // Go's int64 arithmetic wraps.
    if state.last_block_height > 0 && h.height != state.last_block_height.wrapping_add(1) {
        return Err(Error::new(format!(
            "wrong Block.Header.Height. Expected {}, got {}",
            state.last_block_height.wrapping_add(1),
            h.height
        )));
    }
    if !h.last_block_id.equals(&state.last_block_id) {
        return Err(Error::new(format!(
            "wrong Block.Header.LastBlockID.  Expected {}, got {}",
            state.last_block_id, h.last_block_id
        )));
    }
    if h.app_hash != state.app_hash {
        return Err(Error::new(format!(
            "wrong Block.Header.AppHash.  Expected {}, got {}",
            hex::encode_upper(&state.app_hash),
            hex::encode_upper(&h.app_hash)
        )));
    }
    let ch = state.consensus_params.hash();
    if h.consensus_hash != ch {
        return Err(Error::new(format!(
            "wrong Block.Header.ConsensusHash.  Expected {}, got {}",
            hex::encode_upper(&ch),
            hex::encode_upper(&h.consensus_hash)
        )));
    }
    if h.last_results_hash != state.last_results_hash {
        return Err(Error::new(format!(
            "wrong Block.Header.LastResultsHash.  Expected {}, got {}",
            hex::encode_upper(&state.last_results_hash),
            hex::encode_upper(&h.last_results_hash)
        )));
    }
    if h.validators_hash != state.validators.hash() {
        return Err(Error::new(format!(
            "wrong Block.Header.ValidatorsHash.  Expected {}, got {}",
            hex::encode_upper(state.validators.hash()),
            hex::encode_upper(&h.validators_hash)
        )));
    }
    if h.next_validators_hash != state.next_validators.hash() {
        return Err(Error::new(format!(
            "wrong Block.Header.NextValidatorsHash.  Expected {}, got {}",
            hex::encode_upper(state.next_validators.hash()),
            hex::encode_upper(&h.next_validators_hash)
        )));
    }
    let lc = block.last_commit.clone().unwrap_or_default();
    if block.header.height == state.initial_height {
        if !lc.signatures.is_empty() {
            return Err(Error::new("initial block can't have LastCommit signatures"));
        }
    } else if !skip_last_commit {
        ctypes::verify_commit(
            &state.chain_id,
            &state.last_validators,
            &state.last_block_id,
            block.header.height.wrapping_sub(1),
            &lc,
        )
        .map_err(ctypes_err)?;
    }
    let h = &block.header;
    if h.proposer_address.len() != ctypes::header::ADDRESS_SIZE {
        return Err(Error::new(format!(
            "expected ProposerAddress size {}, got {}",
            ctypes::header::ADDRESS_SIZE,
            h.proposer_address.len()
        )));
    }
    if !state.validators.has_address(&h.proposer_address) {
        return Err(Error::new(format!(
            "block.Header.ProposerAddress {} is not a validator",
            hex::encode_upper(&h.proposer_address)
        )));
    }
    if h.time >= add_duration(now, MAX_BLOCK_TIME_TOLERANCE) {
        return Err(Error::new(format!(
            "block time {} is too far in the future (wall clock {})",
            h.time.go_string(),
            now.go_string()
        )));
    }
    match h.height.cmp(&state.initial_height) {
        std::cmp::Ordering::Greater => {
            if h.time <= state.last_block_time {
                return Err(Error::new(format!(
                    "block time {} not greater than last block time {}",
                    h.time.go_string(),
                    state.last_block_time.go_string()
                )));
            }
            let median = median_time(&lc, &state.last_validators).map_err(|e| {
                Error::new(format!(
                    "error validating block while calculating median time: {e}"
                ))
            })?;
            if h.time != median {
                return Err(Error::new(format!(
                    "invalid block time. Expected {}, got {}",
                    median.go_string(),
                    h.time.go_string()
                )));
            }
        }
        std::cmp::Ordering::Equal => {
            if h.time != state.last_block_time {
                return Err(Error::new(format!(
                    "block time {} is not equal to genesis time {}",
                    h.time.go_string(),
                    state.last_block_time.go_string()
                )));
            }
        }
        std::cmp::Ordering::Less => {
            return Err(Error::new(format!(
                "block height {} lower than initial height {}",
                h.height, state.initial_height
            )));
        }
    }
    let max = state.consensus_params.evidence.max_bytes;
    let got = block.evidence.byte_size();
    if got > max {
        return Err(Error::new(ctypes::evidence::evidence_overflow_message(
            max, got,
        )));
    }
    Ok(())
}

/// `ExecCommitBlock`: FinalizeBlock + Commit without touching the state
/// (handshake replay). Returns the app hash.
pub fn exec_commit_block(
    app: &mut dyn AppConn,
    block: &mut Block,
    state_store: &StateStore,
    initial_height: i64,
) -> Result<Vec<u8>> {
    let commit_info = if block.header.height == initial_height {
        abci::CommitInfo::default()
    } else {
        let last_vals = state_store.load_validators(block.header.height - 1)?;
        build_last_commit_info(block, &last_vals, initial_height)?
    };
    let resp = app.finalize_block(finalize_request(block, commit_info))?;
    if block.data.txs.len() != resp.tx_results.len() {
        return Err(Error::new(format!(
            "expected tx results length to match size of transactions in block. Expected {}, got {}",
            block.data.txs.len(),
            resp.tx_results.len()
        )));
    }
    app.commit()?;
    Ok(resp.app_hash)
}

/// The `RequestFinalizeBlock` for a block (blob txs unwrapped).
pub fn finalize_request(
    block: &mut Block,
    commit_info: abci::CommitInfo,
) -> abci::RequestFinalizeBlock {
    abci::RequestFinalizeBlock {
        txs: finalize_txs(block),
        decided_last_commit: Some(commit_info),
        misbehavior: evidence_abci(block),
        hash: block.hash().unwrap_or_default(),
        height: block.header.height,
        time: Some(block.header.time.to_proto()),
        next_validators_hash: block.header.next_validators_hash.clone(),
        proposer_address: block.header.proposer_address.clone(),
        header: Some(block.header.to_proto()),
    }
}

impl BlockExecutor {
    /// `NewBlockExecutor`.
    #[must_use]
    pub fn new(
        state_store: StateStore,
        block_store: BlockStore,
        app: Box<dyn AppConn>,
        mempool: std::sync::Arc<dyn Mempool>,
        evpool: Box<dyn EvidencePool>,
    ) -> Self {
        Self {
            state_store,
            block_store,
            app,
            mempool,
            evpool,
            pruned_states: 0,
            event_sink: None,
            prune_limit: None,
            timings: ApplyTimings::default(),
        }
    }

    /// `SetEventBus`: where applied blocks' events go (RPC event bus,
    /// indexers).
    pub fn set_event_sink(&mut self, sink: std::sync::Arc<dyn BlockEventSink>) {
        self.event_sink = Some(sink);
    }

    /// Limit consensus pruning while an asynchronous consumer retains block data.
    pub fn set_prune_limit(&mut self, limit: impl Fn(i64) -> i64 + Send + Sync + 'static) {
        self.prune_limit = Some(Box::new(limit));
    }

    /// Step timings of every block applied so far.
    #[must_use]
    pub fn apply_timings(&self) -> ApplyTimings {
        self.timings
    }

    /// The application connection.
    pub fn app(&mut self) -> &mut dyn AppConn {
        self.app.as_mut()
    }

    /// `setMempoolBlockLimits` (`node/setup.go`): asks the app for its
    /// per-block limits, so that the first reap after a start or a state
    /// sync applies them. Later, every FinalizeBlock refreshes them.
    pub fn load_block_limits(&mut self) -> Result<()> {
        let limits = self.app.info()?.block_limits;
        self.mempool.set_block_limits(limits.unwrap_or_default());
        Ok(())
    }

    /// The mempool.
    #[must_use]
    pub fn mempool(&self) -> &std::sync::Arc<dyn Mempool> {
        &self.mempool
    }

    /// The evidence pool.
    pub fn evpool(&mut self) -> &mut dyn EvidencePool {
        self.evpool.as_mut()
    }

    /// `CreateProposalBlock`: reaps the mempool and evidence, asks the app
    /// (`PrepareProposal`) for the block data (txs, square size, data root).
    pub fn create_proposal_block(
        &mut self,
        height: i64,
        state: &State,
        last_ext_commit: &ExtendedCommit,
        proposer_addr: Vec<u8>,
    ) -> Result<(Block, PartSet)> {
        let mut max_bytes = state.consensus_params.block.max_bytes;
        let empty_max_bytes = max_bytes == -1;
        if empty_max_bytes {
            max_bytes = ctypes::part_set::MAX_BLOCK_SIZE_BYTES;
        }
        let max_gas = state.consensus_params.block.max_gas;
        let (evidence, ev_size) = self
            .evpool
            .pending_evidence(state.consensus_params.evidence.max_bytes);
        let max_data_bytes =
            max_data_bytes(max_bytes, ev_size, state.validators.size()).map_err(ctypes_err)?;
        let max_reap_bytes = if empty_max_bytes {
            -1
        } else {
            max_data_bytes + max_data_bytes / 4
        };
        let txs: Vec<Vec<u8>> = self
            .mempool
            .reap_max_bytes_max_gas(max_reap_bytes, max_gas)
            .iter()
            .map(|t| t.tx().to_vec())
            .collect();
        let commit = last_ext_commit.to_commit();
        let block = state.make_block_without_partset(
            height,
            Data::new(txs.into_iter().map(Tx).collect(), 0, None),
            commit.clone(),
            evidence.clone(),
            proposer_addr.clone(),
        )?;
        let local_last_commit = if last_ext_commit.height < state.initial_height {
            abci::ExtendedCommitInfo::default()
        } else {
            let vals = self.state_store.load_validators(last_ext_commit.height)?;
            build_extended_commit_info(
                last_ext_commit,
                &vals,
                state.initial_height,
                &state.consensus_params.abci,
            )?
        };
        let req = abci::RequestPrepareProposal {
            max_tx_bytes: max_data_bytes,
            txs: block.data.txs.iter().map(|t| t.0.clone()).collect(),
            local_last_commit: Some(local_last_commit),
            misbehavior: evidence_abci(&block),
            height: block.header.height,
            time: Some(block.header.time.to_proto()),
            next_validators_hash: block.header.next_validators_hash.clone(),
            proposer_address: block.header.proposer_address.clone(),
        };
        let rpp = self.app.prepare_proposal(req)?;
        let txs: Vec<Tx> = rpp.txs.into_iter().map(Tx).collect();
        ctypes::tx::validate_txs(&txs, max_data_bytes).map_err(ctypes_err)?;
        let data = Data::new(txs, rpp.square_size, Some(rpp.data_root_hash));
        state.make_block(height, data, commit, evidence, proposer_addr)
    }

    /// `ProcessProposal`: whether the app accepts the block.
    pub fn process_proposal(&mut self, block: &mut Block, state: &State) -> Result<bool> {
        let commit_info = if block.header.height == state.initial_height {
            abci::CommitInfo::default()
        } else {
            let last_vals = self.state_store.load_validators(block.header.height - 1)?;
            build_last_commit_info(block, &last_vals, state.initial_height)?
        };
        let req = abci::RequestProcessProposal {
            txs: block.data.txs.iter().map(|t| t.0.clone()).collect(),
            proposed_last_commit: Some(commit_info),
            misbehavior: evidence_abci(block),
            hash: block.header.hash().unwrap_or_default(),
            height: block.header.height,
            time: Some(block.header.time.to_proto()),
            next_validators_hash: block.header.next_validators_hash.clone(),
            proposer_address: block.header.proposer_address.clone(),
            square_size: block.data.square_size,
            data_root_hash: block.data.hash(),
            header: Some(block.header.to_proto()),
        };
        let resp = self.app.process_proposal(req)?;
        match ProposalStatus::try_from(resp.status) {
            Ok(ProposalStatus::Accept) => Ok(true),
            Ok(ProposalStatus::Reject) => Ok(false),
            _ => Err(Error::new(format!(
                "ProcessProposal responded with status {}",
                resp.status
            ))),
        }
    }

    /// `ValidateBlock`: state checks plus evidence.
    pub fn validate_block(&mut self, state: &State, block: &mut Block, now: Time) -> Result<()> {
        validate_block(state, block, now)?;
        self.evpool.check_evidence(state, &block.evidence.evidence)
    }

    /// `ValidateBlockSkipLastCommit`: as [`Self::validate_block`] without
    /// verifying `LastCommit` (block sync already verified it as the
    /// previous block's successor commit).
    pub fn validate_block_skip_last_commit(
        &mut self,
        state: &State,
        block: &mut Block,
        now: Time,
    ) -> Result<()> {
        validate_block_opts(state, block, now, true)?;
        self.evpool.check_evidence(state, &block.evidence.evidence)
    }

    /// The state store.
    #[must_use]
    pub fn state_store(&self) -> &StateStore {
        &self.state_store
    }

    /// The block store.
    #[must_use]
    pub fn block_store(&self) -> &BlockStore {
        &self.block_store
    }

    /// `ApplyBlock`: validates, then executes.
    pub fn apply_block(
        &mut self,
        state: &State,
        block_id: BlockId,
        block: &mut Block,
        now: Time,
    ) -> Result<State> {
        validate_block(state, block, now).map_err(|e| Error::new(format!("invalid block: {e}")))?;
        self.apply_verified_block(state, block_id, block)
    }

    /// `ApplyVerifiedBlock`: FinalizeBlock, save the response, update the
    /// state (validator updates take effect two heights later, param
    /// updates one height later), Commit, save the state, prune.
    pub fn apply_verified_block(
        &mut self,
        state: &State,
        block_id: BlockId,
        block: &mut Block,
    ) -> Result<State> {
        self.apply_verified_block_with(state, block_id, block, &mut || Ok(()))
    }

    /// [`Self::apply_verified_block`] with a hook that runs once, after
    /// FinalizeBlock returned and before anything of this block is
    /// persisted (tx info, the FinalizeBlock response, the app's Commit,
    /// the state). An error from the hook ends the call there.
    ///
    /// Block sync saves the block while FinalizeBlock runs and waits for
    /// that save in the hook, so the block is in the block store before
    /// the app or the state can be at its height, which is what the
    /// handshake needs after a crash (app <= store, state <= store <=
    /// state + 1).
    pub fn apply_verified_block_with(
        &mut self,
        state: &State,
        block_id: BlockId,
        block: &mut Block,
        after_finalize: &mut dyn FnMut() -> Result<()>,
    ) -> Result<State> {
        let started = Instant::now();
        let mut t = self.timings;
        let mut at = started;
        let commit_info = if block.header.height == state.initial_height {
            abci::CommitInfo::default()
        } else {
            let last_vals = self.state_store.load_validators(block.header.height - 1)?;
            build_last_commit_info(block, &last_vals, state.initial_height)?
        };
        let req = finalize_request(block, commit_info);
        lap(&mut at, &mut t.prepare);
        let resp = self.app.finalize_block(req)?;
        lap(&mut at, &mut t.finalize);
        after_finalize()?;
        lap(&mut at, &mut t.after_finalize);
        if block.data.txs.len() != resp.tx_results.len() {
            return Err(Error::new(format!(
                "expected tx results length to match size of transactions in block. Expected {}, got {}",
                block.data.txs.len(),
                resp.tx_results.len()
            )));
        }
        // Saved before the state for crash recovery, as in Go.
        self.block_store.save_tx_info(block, &resp.tx_results)?;
        lap(&mut at, &mut t.save_tx_info);
        self.state_store
            .save_finalize_block_response(block.header.height, &resp)?;
        lap(&mut at, &mut t.save_response);
        validate_validator_updates(&resp.validator_updates, &state.consensus_params.validator)
            .map_err(|e| Error::new(format!("error in validator updates: {e}")))?;
        let validator_updates = validator_updates_from_abci(&resp.validator_updates)?;
        let mut new_state = update_state(
            state,
            block_id.clone(),
            &block.header,
            &resp,
            &validator_updates,
        )
        .map_err(|e| Error::new(format!("commit failed for application: {e}")))?;
        lap(&mut at, &mut t.update_state);
        let retain_height = self.commit(&new_state, block, &resp)?;
        lap(&mut at, &mut t.commit);
        self.evpool.update(&new_state, &block.evidence.evidence);
        lap(&mut at, &mut t.evidence);
        new_state.app_hash.clone_from(&resp.app_hash);
        self.state_store.save(&new_state)?;
        lap(&mut at, &mut t.save_state);
        if retain_height > 0
            && let Err(e) = self.prune_blocks(retain_height, &new_state)
        {
            tracing::error!(retain_height, error = %e, "failed to prune blocks");
        }
        lap(&mut at, &mut t.prune);
        // Events are fired after everything else.
        if let Some(sink) = &self.event_sink {
            let seen_commit = self
                .block_store
                .load_seen_commit(block.header.height)
                .ok()
                .flatten();
            sink.fire_events(&FiredBlock {
                block,
                block_id: &block_id,
                response: &resp,
                validator_updates: &validator_updates,
                validators: &new_state.validators,
                seen_commit,
            });
        }
        lap(&mut at, &mut t.events);
        t.blocks += 1;
        t.total += at.duration_since(started);
        self.timings = t;
        Ok(new_state)
    }

    /// `Commit`: with the mempool locked (no CheckTx in between), flush
    /// its app connection, Commit the app, then `Update` the mempool
    /// (remove the block's txs, recheck the rest against the new state).
    /// Returns the app's retain height.
    fn commit(
        &mut self,
        state: &State,
        block: &Block,
        resp: &abci::ResponseFinalizeBlock,
    ) -> Result<i64> {
        let mempool = self.mempool.clone();
        let mut guard = mempool.lock();
        guard
            .flush_app_conn()
            .map_err(|e| Error::new(format!("client error during mempool.FlushAppConn: {e}")))?;
        let res = self
            .app
            .commit()
            .map_err(|e| Error::new(format!("commit failed for application: {e}")))?;
        let txs: Vec<CachedTx> = block
            .data
            .txs
            .iter()
            .map(|t| CachedTx::new(t.0.clone()))
            .collect();
        guard
            .update(
                block.header.height,
                &txs,
                &resp.tx_results,
                Some(tx_pre_check(state)),
                Some(tx_post_check(state)),
            )
            .map_err(|e| Error::new(format!("mempool update: {e}")))?;
        // Still locked, so that the next reap applies them.
        mempool.set_block_limits(resp.block_limits.unwrap_or_default());
        drop(guard);
        Ok(res.retain_height)
    }

    fn prune_blocks(&mut self, retain_height: i64, state: &State) -> Result<u64> {
        let retain_height = self.prune_limit.as_ref().map_or(retain_height, |limit| {
            retain_height.min(limit(retain_height))
        });
        let base = self.block_store.base();
        if retain_height <= base {
            return Ok(0);
        }
        let (pruned, evidence_point) = self.block_store.prune_blocks(retain_height, state)?;
        let p = self
            .state_store
            .prune_states(base, retain_height, evidence_point)?;
        self.pruned_states += p;
        Ok(pruned)
    }

    /// `ExtendVote`.
    pub fn extend_vote(
        &mut self,
        vote: &Vote,
        block: &mut Block,
        state: &State,
    ) -> Result<Vec<u8>> {
        if !block.hashes_to(&vote.block_id.hash) {
            return Err(Error::new(
                "vote's hash does not match the block it is referring to",
            ));
        }
        let commit_info = if block.header.height == state.initial_height {
            abci::CommitInfo::default()
        } else {
            let last_vals = self.state_store.load_validators(block.header.height - 1)?;
            build_last_commit_info(block, &last_vals, state.initial_height)?
        };
        let req = abci::RequestExtendVote {
            hash: vote.block_id.hash.clone(),
            height: vote.height,
            time: Some(block.header.time.to_proto()),
            txs: block.data.txs.iter().map(|t| t.0.clone()).collect(),
            proposed_last_commit: Some(commit_info),
            misbehavior: evidence_abci(block),
            next_validators_hash: block.header.next_validators_hash.clone(),
            proposer_address: block.header.proposer_address.clone(),
        };
        Ok(self.app.extend_vote(req)?.vote_extension)
    }

    /// `VerifyVoteExtension`.
    pub fn verify_vote_extension(&mut self, vote: &Vote) -> Result<()> {
        let req = abci::RequestVerifyVoteExtension {
            hash: vote.block_id.hash.clone(),
            validator_address: vote.validator_address.clone(),
            height: vote.height,
            vote_extension: vote.extension.clone(),
        };
        let resp = self.app.verify_vote_extension(req)?;
        match VerifyStatus::try_from(resp.status) {
            Ok(VerifyStatus::Accept) => Ok(()),
            Ok(VerifyStatus::Reject) => Err(Error::new("invalid vote extension")),
            _ => Err(Error::new(format!(
                "VerifyVoteExtension responded with status {}",
                resp.status
            ))),
        }
    }
}

/// The block id of a block and its part set.
pub fn block_id_of(block: &mut Block, parts: &PartSet) -> BlockId {
    BlockId {
        hash: block.hash().unwrap_or_default(),
        part_set_header: parts.header(),
    }
}
