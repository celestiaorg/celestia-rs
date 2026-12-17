//! Test infrastructure shared by the consensus integration tests: an
//! application that accepts every block, a settable clock, a WAL that
//! records each write, and a propagator that serves held parts.

#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers: not every test file uses every helper, and failures panic"
)]

use std::sync::{Arc, Mutex};

use consensus::wal::{TimedWalMessage, WalError};
use consensus::{MemWal, Wal};
use ctypes::proto::abci;
use ctypes::{PartSet, PartSetHeader, Proposal, PubKey, Time};
use nodestore::AppConn;
use propagation::{Propagator, TxMetaData};

pub const START: i64 = 1_800_000_000;

/// An application that accepts every block.
#[derive(Default)]
pub struct App {
    pub height: i64,
}

pub fn timeouts() -> abci::TimeoutInfo {
    let d = |s, n| {
        Some(protobuf_wkt::Duration {
            seconds: s,
            nanos: n,
        })
    };
    abci::TimeoutInfo {
        timeout_propose: d(3, 0),
        timeout_propose_delta: d(0, 500_000_000),
        timeout_prevote: d(2, 0),
        timeout_prevote_delta: d(0, 500_000_000),
        timeout_precommit: d(2, 0),
        timeout_precommit_delta: d(0, 500_000_000),
        timeout_commit: d(0, 100_000_000),
        delayed_precommit_timeout: d(0, 0),
        dynamic_timeout_commit: None,
    }
}

impl AppConn for App {
    fn info(&mut self) -> nodestore::Result<abci::ResponseInfo> {
        Ok(abci::ResponseInfo {
            last_block_height: self.height,
            app_version: 1,
            timeout_info: Some(timeouts()),
            ..Default::default()
        })
    }
    fn init_chain(
        &mut self,
        _: abci::RequestInitChain,
    ) -> nodestore::Result<abci::ResponseInitChain> {
        Ok(abci::ResponseInitChain {
            app_hash: hash::sha256(b"genesis").to_vec(),
            timeout_info: Some(timeouts()),
            ..Default::default()
        })
    }
    fn prepare_proposal(
        &mut self,
        req: abci::RequestPrepareProposal,
    ) -> nodestore::Result<abci::ResponsePrepareProposal> {
        let txs: Vec<ctypes::Tx> = req.txs.iter().cloned().map(ctypes::Tx).collect();
        Ok(abci::ResponsePrepareProposal {
            data_root_hash: ctypes::txs_hash(&txs),
            square_size: 1,
            txs: req.txs,
        })
    }
    fn process_proposal(
        &mut self,
        _: abci::RequestProcessProposal,
    ) -> nodestore::Result<abci::ResponseProcessProposal> {
        Ok(abci::ResponseProcessProposal {
            status: abci::response_process_proposal::ProposalStatus::Accept.into(),
        })
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> nodestore::Result<abci::ResponseFinalizeBlock> {
        self.height = req.height;
        Ok(abci::ResponseFinalizeBlock {
            tx_results: vec![abci::ExecTxResult::default(); req.txs.len()],
            app_hash: hash::sha256(&req.height.to_be_bytes()).to_vec(),
            timeout_info: Some(timeouts()),
            ..Default::default()
        })
    }
    fn extend_vote(
        &mut self,
        _: abci::RequestExtendVote,
    ) -> nodestore::Result<abci::ResponseExtendVote> {
        Ok(abci::ResponseExtendVote::default())
    }
    fn verify_vote_extension(
        &mut self,
        _: abci::RequestVerifyVoteExtension,
    ) -> nodestore::Result<abci::ResponseVerifyVoteExtension> {
        Ok(abci::ResponseVerifyVoteExtension {
            status: abci::response_verify_vote_extension::VerifyStatus::Accept.into(),
        })
    }
    fn commit(&mut self) -> nodestore::Result<abci::ResponseCommit> {
        Ok(abci::ResponseCommit::default())
    }
}

pub struct AcceptAll;

impl mempool::AppConnMempool for AcceptAll {
    fn check_tx(
        &self,
        _: abci::RequestCheckTx,
    ) -> std::result::Result<abci::ResponseCheckTx, String> {
        Ok(abci::ResponseCheckTx {
            gas_wanted: 1,
            ..Default::default()
        })
    }
    fn query_sequence(&self, _: &[u8]) -> std::result::Result<u64, String> {
        Ok(0)
    }
}

pub struct TestClock(pub Arc<Mutex<Time>>);

impl consensus::Clock for TestClock {
    fn now(&self) -> Time {
        *self.0.lock().unwrap()
    }
    fn sleep_until(&mut self, t: Time) -> bool {
        let mut now = self.0.lock().unwrap();
        if t > *now {
            *now = t;
        }
        true
    }
}

/// A WAL that records every message written, and whether it was synced.
pub struct RecordingWal {
    pub inner: MemWal,
    pub written: Arc<Mutex<Vec<(TimedWalMessage, bool)>>>,
}

impl Wal for RecordingWal {
    fn write(&mut self, m: &TimedWalMessage) -> Result<(), WalError> {
        self.written.lock().unwrap().push((m.clone(), false));
        // Kept on the disk at once, so a restart reads every record.
        self.inner.write_sync(m)
    }
    fn write_sync(&mut self, m: &TimedWalMessage) -> Result<(), WalError> {
        self.written.lock().unwrap().push((m.clone(), true));
        self.inner.write_sync(m)
    }
    fn flush_and_sync(&mut self) -> Result<(), WalError> {
        self.inner.flush_and_sync()
    }
    fn search_for_end_height(
        &mut self,
        height: i64,
    ) -> Result<Option<Vec<TimedWalMessage>>, WalError> {
        self.inner.search_for_end_height(height)
    }
    fn repair(&mut self) -> Result<(), WalError> {
        self.inner.repair()
    }
}

/// A propagator that records the block it is asked to propose and serves
/// the parts of `held` it has been given.
#[derive(Default)]
pub struct HeldParts {
    pub proposed: Mutex<Option<(Proposal, PartSet)>>,
    pub held: Mutex<Option<(Proposal, PartSet)>>,
    /// Every `add_commitment` call: (height, round, part-set header).
    pub commitments: Mutex<Vec<(i64, i32, PartSetHeader)>>,
    /// Every `add_block` (false) and `add_proposed_block` (true) call:
    /// (height, round, part-set header, proposed).
    pub added: Mutex<Vec<(i64, i32, PartSetHeader, bool)>>,
    /// `get_proposal` calls, each of which copies a part set.
    pub get_proposal_calls: std::sync::atomic::AtomicUsize,
}

impl HeldParts {
    pub fn add(&self, height: i64, round: i32, parts: &PartSet, proposed: bool) {
        assert!(parts.is_complete());
        self.added
            .lock()
            .unwrap()
            .push((height, round, parts.header(), proposed));
    }
}

impl Propagator for HeldParts {
    fn get_proposal(&self, height: i64, round: i32) -> Option<(Proposal, PartSet)> {
        self.get_proposal_calls
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        self.held
            .lock()
            .unwrap()
            .clone()
            .filter(|(p, _)| p.height == height && p.round == round)
    }
    fn has_complete_block(&self, height: i64, round: i32, psh: &PartSetHeader) -> bool {
        // Not counted: it copies nothing.
        self.held
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(p, parts)| {
                (p.height, p.round) == (height, round)
                    && parts.is_complete()
                    && parts.has_header(psh)
            })
    }
    fn propose_block(
        &self,
        proposal: &Proposal,
        parts: &PartSet,
        _: Vec<TxMetaData>,
        _: &dyn privval::PrivValidator,
    ) -> Result<(), String> {
        *self.proposed.lock().unwrap() = Some((proposal.clone(), parts.clone()));
        Ok(())
    }
    fn add_commitment(&self, height: i64, round: i32, psh: &PartSetHeader) {
        self.commitments
            .lock()
            .unwrap()
            .push((height, round, psh.clone()));
    }
    fn add_block(&self, height: i64, round: i32, parts: &PartSet) {
        self.add(height, round, parts, false);
    }
    fn add_proposed_block(&self, height: i64, round: i32, parts: &PartSet) {
        self.add(height, round, parts, true);
    }
    fn prune(&self, _: i64) {}
    fn set_consensus_state(&self, _: i64, _: i32, _: &PubKey) {}
    fn set_block_max_bytes(&self, _: i64) {}
    fn start_processing(&self) {}
    fn is_catching_up(&self) -> bool {
        false
    }
}
