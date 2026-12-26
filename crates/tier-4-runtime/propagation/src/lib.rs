//! Port of celestia-core v0.42.8 `consensus/propagation` (ADR 0003): the
//! `RECOVERY` reactor that distributes proposals as signed compact blocks
//! plus erasure-coded parts.
//!
//! - The proposer erasure-codes its block part set (2x, [`erasure`]),
//!   signs a [`types::CompactBlock`] (proposal, parity root, every part's
//!   leaf hash, tx locations) and gives each peer a share of the parity
//!   parts to announce (`HaveParts`). It also pushes the parts that hold
//!   bytes no mempool has ([`uncovered_parts`]); any other part that a node
//!   did not ask for is dropped.
//! - Peers verify the compact block against the round's proposer, forward
//!   it, recover the parts whose txs are already in their mempool, request
//!   (`WantParts`) announced parts within a per-peer concurrency limit,
//!   relay `RecoveryPart`s to peers that want them, and decode the block as
//!   soon as any half of the original + parity parts arrived.
//! - Catch-up: when consensus learns of a commit / polka for a block it does
//!   not have ([`Propagator::add_commitment`]), the original parts are
//!   requested with proofs from peers, which serve them from the block
//!   store; compact blocks for future heights are cached per peer and
//!   replayed once consensus reaches that height and round.
//!
//! Consensus talks to the reactor through [`Propagator`] and receives
//! proposals and original parts through the [`Output`] sink.

#![forbid(unsafe_code)]
#![expect(
    clippy::too_many_lines,
    reason = "ported Go functions keep Go's structure and length"
)]

use std::sync::Arc;

use ctypes::{Part, PartSet, PartSetHeader, Proposal, PubKey};

pub mod budget;
pub mod erasure;
mod gf8;
pub mod peer_state;
pub mod reactor;
pub mod request_budget;
pub mod types;
pub mod uncovered_parts;

pub use reactor::{Config, Reactor};
pub use request_budget::{SILENT_PEERS_TOLERATED, request_limits};
pub use types::{CompactBlock, TxMetaData};
pub use uncovered_parts::{PUSHED_PARTS_MAX, uncovered_parts};

/// `DataChannel`: compact blocks, haves and recovery parts.
pub const DATA_CHANNEL: u8 = 0x50;
/// `WantChannel`: wants.
pub const WANT_CHANNEL: u8 = 0x51;

/// `DataChannelSendQueueBytes` (celestia-core v0.43.2): the most one peer's
/// data channel send queue holds, even if the peer stops reading. Past it,
/// sends are refused: the peer asks for parts again, but compact blocks and
/// haves are not sent again, so the limit has to stay above what a reading
/// peer queues. It fits two 32 MiB blocks (the celestia-app maximum; raise
/// both together): a peer needs half of a block's parts, 32.2 MiB with
/// proofs, and wants two blocks when a failed round is followed by a new
/// block. The rest is room for retried parts, compact blocks and haves.
pub const DATA_CHANNEL_SEND_QUEUE_BYTES: usize = 80 * 1024 * 1024;
/// `CompactBlockUID`: the unique id of compact block raw-bytes signatures.
pub const COMPACT_BLOCK_UID: &str = "compactBlock";
/// Peer data key under which the consensus reactor stores its
/// [`PeerStateEditor`] (Go keeps it under `types.PeerStateKey` and type
/// asserts).
pub const PEER_STATE_EDITOR_KEY: &str = "ConsensusReactor.peerStateEditor";

/// `PeerStateEditor`: the consensus reactor's per-peer state as the
/// propagation reactor updates it.
pub trait PeerStateEditor: Send + Sync {
    /// `SetHasProposal`.
    fn set_has_proposal(&self, proposal: &Proposal);
    /// `SetHasProposalBlockPart`.
    fn set_has_proposal_block_part(&self, height: i64, round: i32, index: usize);
    /// `GetHeight`.
    fn get_height(&self) -> i64;
}

/// The value stored under [`PEER_STATE_EDITOR_KEY`].
pub struct EditorHandle(pub Arc<dyn PeerStateEditor>);

/// `noOpPSE`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpEditor;

impl PeerStateEditor for NoOpEditor {
    fn set_has_proposal(&self, _: &Proposal) {}
    fn set_has_proposal_block_part(&self, _: i64, _: i32, _: usize) {}
    fn get_height(&self) -> i64 {
        1
    }
}

/// What the reactor hands to consensus (Go's `proposalChan` / `partChan`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Output {
    /// A verified proposal (`ProposalAndSrc`); `from` is empty or our own
    /// ID for cached proposals.
    Proposal {
        /// The proposal.
        proposal: Proposal,
        /// Sender.
        from: String,
    },
    /// An original block part (`types.PartInfo`).
    Part {
        /// Height.
        height: i64,
        /// Round.
        round: i32,
        /// The part (with proof).
        part: Part,
    },
}

/// The sink consensus receives [`Output`]s through.
pub type OutputSink = Arc<dyn Fn(Output) + Send + Sync>;

/// `Propagator`: what consensus calls.
pub trait Propagator: Send + Sync {
    /// `GetProposal`: the proposal and original parts held for a height and
    /// round (cached, or loaded from the block store for past heights).
    fn get_proposal(&self, height: i64, round: i32) -> Option<(Proposal, PartSet)>;
    /// Whether the parts held for a height and round are complete and are
    /// `psh`'s. Unlike [`Self::get_proposal`], it copies nothing, so a
    /// caller can ask on every part while a block arrives.
    fn has_complete_block(&self, height: i64, round: i32, psh: &PartSetHeader) -> bool {
        self.get_proposal(height, round)
            .is_some_and(|(_, parts)| parts.is_complete() && parts.has_header(psh))
    }
    /// `ProposeBlock`: encodes, signs (with `signer.sign_raw_bytes`) and
    /// distributes our own proposal.
    fn propose_block(
        &self,
        proposal: &Proposal,
        parts: &PartSet,
        txs: Vec<TxMetaData>,
        signer: &dyn privval::PrivValidator,
    ) -> Result<(), String>;
    /// `AddCommitment`: start fetching the block with this part-set header.
    fn add_commitment(&self, height: i64, round: i32, psh: &PartSetHeader);
    /// `AddBlock`: a complete block consensus holds for (height, round),
    /// with a polka or commit there, so peers' wants for it are served. It
    /// replaces an entry for another block, whose proposal lost that round.
    fn add_block(&self, height: i64, round: i32, parts: &PartSet);
    /// `AddProposedBlock`: [`Propagator::add_block`] for this node's own
    /// proposal. It has no polka or commit, so it never replaces an entry
    /// for another block.
    fn add_proposed_block(&self, height: i64, round: i32, parts: &PartSet);
    /// `Prune`: forget everything below a committed height.
    fn prune(&self, committed_height: i64);
    /// `SetConsensusState`: the height, round and proposer compact blocks
    /// are verified against.
    fn set_consensus_state(&self, height: i64, round: i32, proposer: &PubKey);
    /// `SetBlockMaxBytes`: the `ConsensusParams.Block.MaxBytes` that applies
    /// to the height consensus is entering (it can change through
    /// governance).
    fn set_block_max_bytes(&self, max_bytes: i64);
    /// `StartProcessing`.
    fn start_processing(&self);
    /// `IsCatchingUp`: unfinished heights remain.
    fn is_catching_up(&self) -> bool;
}

/// `NoOpPropagator`.
#[derive(Debug, Default, Clone, Copy)]
pub struct NoOpPropagator;

impl Propagator for NoOpPropagator {
    fn get_proposal(&self, _: i64, _: i32) -> Option<(Proposal, PartSet)> {
        None
    }
    fn propose_block(
        &self,
        _: &Proposal,
        _: &PartSet,
        _: Vec<TxMetaData>,
        _: &dyn privval::PrivValidator,
    ) -> Result<(), String> {
        Ok(())
    }
    fn add_commitment(&self, _: i64, _: i32, _: &PartSetHeader) {}
    fn add_block(&self, _: i64, _: i32, _: &PartSet) {}
    fn add_proposed_block(&self, _: i64, _: i32, _: &PartSet) {}
    fn prune(&self, _: i64) {}
    fn set_consensus_state(&self, _: i64, _: i32, _: &PubKey) {}
    fn set_block_max_bytes(&self, _: i64) {}
    fn start_processing(&self) {}
    fn is_catching_up(&self) -> bool {
        false
    }
}

/// `propagation.Mempool`: transaction lookup by key.
pub trait Mempool: Send + Sync {
    /// `GetTxByKey`.
    fn get_tx_by_key(&self, key: &[u8; 32]) -> Option<Vec<u8>>;
}

impl Mempool for mempool::TxPool {
    fn get_tx_by_key(&self, key: &[u8; 32]) -> Option<Vec<u8>> {
        mempool::TxPool::get_tx_by_key(self, key).map(|t| t.tx().to_vec())
    }
}

/// `ConcurrentRequestLimit`.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    reason = "copies Go's float64(n) and int(math.Ceil(...)) conversions in ConcurrentRequestLimit"
)]
pub fn concurrent_request_limit(peers_count: usize, parts_count: usize) -> i64 {
    if peers_count == 0 || parts_count == 0 {
        return 1;
    }
    let faulty_val_count = (peers_count as f64 * 0.33).ceil();
    let faulty_part_count = parts_count as f64 / 2.0;
    (faulty_part_count / faulty_val_count).ceil() as i64
}

/// `ReqLimit`.
#[must_use]
#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "copies Go's float64(n) and int(math.Ceil(...)) conversions in ReqLimit; the \
              result is at least 1"
)]
pub fn req_limit(parts_count: usize) -> usize {
    if parts_count == 0 {
        return 1;
    }
    (34.0 / parts_count as f64).max(1.0).ceil() as usize
}

/// `countRemainingParts`.
#[must_use]
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_possible_wrap,
    reason = "copies Go's int32(...) conversion in countRemainingParts"
)]
pub fn count_remaining_parts(total_parts: usize, existing_parts: usize) -> i32 {
    (total_parts / 2).saturating_sub(existing_parts) as i32
}

#[cfg(test)]
mod tests;
