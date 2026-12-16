//! Which block parts from the propagation reactor reach the WAL.
//!
//! Go (`syncData`) queues the parts the propagator holds as internal,
//! WAL-synced messages only when the height, round or step changes; parts
//! that arrive after the proposal go to `peerMsgQueue` with an empty peer
//! ID, which `only_internal_wal` keeps out of the WAL. A proposer and a
//! non-validating observer run the real [`ConsensusState`]; the observer's
//! propagator already holds the proposer's parts.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::sync::{Arc, Mutex};

use consensus::wal::{TimedWalMessage, WalError, WalMessage};
use consensus::{ConsensusConfig, ConsensusMessage, ConsensusState, MemWal, RoundStep, Wal};
use ctypes::proto::abci;
use ctypes::{PartSet, PartSetHeader, Proposal, PubKey, Time};
use kvdb::MemBackend;
use nodestore::genesis::GenesisValidator;
use nodestore::{
    AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, StateStore,
};
use privval::FilePv;
use propagation::{Propagator, TxMetaData};

const START: i64 = 1_800_000_000;

/// An application that accepts every block.
#[derive(Default)]
struct App {
    height: i64,
}

fn timeouts() -> abci::TimeoutInfo {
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

struct AcceptAll;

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

struct TestClock(Arc<Mutex<Time>>);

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
struct RecordingWal {
    inner: MemWal,
    written: Arc<Mutex<Vec<(TimedWalMessage, bool)>>>,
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
struct HeldParts {
    proposed: Mutex<Option<(Proposal, PartSet)>>,
    held: Mutex<Option<(Proposal, PartSet)>>,
    /// Every `add_commitment` call: (height, round, part-set header).
    commitments: Mutex<Vec<(i64, i32, PartSetHeader)>>,
    /// Every `add_block` (false) and `add_proposed_block` (true) call:
    /// (height, round, part-set header, proposed).
    added: Mutex<Vec<(i64, i32, PartSetHeader, bool)>>,
}

impl HeldParts {
    fn add(&self, height: i64, round: i32, parts: &PartSet, proposed: bool) {
        assert!(parts.is_complete());
        self.added
            .lock()
            .unwrap()
            .push((height, round, parts.header(), proposed));
    }
}

impl Propagator for HeldParts {
    fn get_proposal(&self, height: i64, round: i32) -> Option<(Proposal, PartSet)> {
        self.held
            .lock()
            .unwrap()
            .clone()
            .filter(|(p, _)| p.height == height && p.round == round)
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

const SEED: [u8; 32] = [7; 32];

fn genesis() -> GenesisDoc {
    let pk = crypto::ed25519::private_key_from_seed(&SEED);
    let mut g = GenesisDoc {
        genesis_time: Time::from_unix(START, 0),
        chain_id: "parts-chain".into(),
        initial_height: 1,
        consensus_params: ctypes::ConsensusParams::default_params(),
        validators: vec![GenesisValidator {
            address: Vec::new(),
            pub_key: PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(&pk).unwrap()),
            power: 10,
            name: "v0".into(),
        }],
        app_hash: Vec::new(),
        app_state: b"{}".to_vec(),
    };
    g.validate_and_complete(Time::ZERO).unwrap();
    g
}

struct Node {
    cs: ConsensusState,
    /// The WAL's bytes, which a restart reads again.
    disk: consensus::wal::MemWalDisk,
    clock: Arc<Mutex<Time>>,
    wal: Arc<Mutex<Vec<(TimedWalMessage, bool)>>>,
    propagator: Arc<HeldParts>,
}

fn boot(validator: bool, only_internal_wal: bool, txs: &[Vec<u8>]) -> Node {
    boot_on(
        validator.then(file_pv),
        only_internal_wal,
        txs,
        Arc::new(Mutex::new(Vec::new())),
    )
}

/// The validator's key.
fn file_pv() -> Box<dyn privval::PrivValidator> {
    let key =
        privval::FilePvKey::from_priv_key(crypto::ed25519::private_key_from_seed(&SEED)).unwrap();
    Box::new(FilePv::new(key, None, None))
}

/// The validator's key, which signs no votes (the validator proposes, and
/// the height does not commit), and signs proposals only if the bool is
/// set. A remote signer, for example, refuses to sign a proposal for the
/// same height and round again after a restart.
struct NoVotes(Box<dyn privval::PrivValidator>, bool);

impl privval::PrivValidator for NoVotes {
    fn pub_key(&self) -> privval::Result<PubKey> {
        self.0.pub_key()
    }
    fn sign_vote(&mut self, _: &str, _: &mut ctypes::proto::types::Vote) -> privval::Result<()> {
        Err(privval::Error("no votes in this test".into()))
    }
    fn sign_proposal(
        &mut self,
        chain_id: &str,
        proposal: &mut ctypes::proto::types::Proposal,
    ) -> privval::Result<()> {
        if !self.1 {
            return Err(privval::Error("already signed".into()));
        }
        self.0.sign_proposal(chain_id, proposal)
    }
    fn sign_raw_bytes(
        &self,
        chain_id: &str,
        unique_id: &str,
        raw_bytes: &[u8],
    ) -> privval::Result<Vec<u8>> {
        self.0.sign_raw_bytes(chain_id, unique_id, raw_bytes)
    }
}

/// [`boot`] with the WAL on `disk` and the key `pv`: a node restarted at
/// height 1 (the stores are empty until a block is committed).
fn boot_on(
    pv: Option<Box<dyn privval::PrivValidator>>,
    only_internal_wal: bool,
    txs: &[Vec<u8>],
    disk: consensus::wal::MemWalDisk,
) -> Node {
    let genesis = genesis();
    let bs = BlockStore::new(Arc::new(MemBackend::new())).unwrap();
    let ss = StateStore::new(Arc::new(MemBackend::new()));
    let state = ss.load_from_db_or_genesis(&genesis).unwrap();
    let pool = Arc::new(mempool::TxPool::new(
        mempool::MempoolConfig::celestia_app(),
        Arc::new(AcceptAll),
        0,
    ));
    for tx in txs {
        pool.check_tx(tx, mempool::TxInfo::default()).unwrap();
    }
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(App::default()),
        pool,
        Box::new(MemEvidencePool::new(ss.clone(), bs.clone())),
    );
    let now = Time::from_unix(START, 0);
    let state = Handshaker::new(ss, state, bs, &genesis, now)
        .handshake(&mut exec)
        .unwrap();
    let written = Arc::new(Mutex::new(Vec::new()));
    let wal = RecordingWal {
        inner: MemWal::open(disk.clone(), now).unwrap(),
        written: written.clone(),
    };
    let clock = Arc::new(Mutex::new(now));
    let config = ConsensusConfig {
        only_internal_wal,
        ..ConsensusConfig::default()
    };
    let mut cs = ConsensusState::new(
        config,
        state,
        exec,
        Box::new(wal) as Box<dyn Wal>,
        Box::new(TestClock(clock.clone())),
        pv,
    )
    .unwrap();
    let propagator = Arc::new(HeldParts::default());
    cs.set_propagator(propagator.clone());
    cs.start().unwrap();
    Node {
        cs,
        disk,
        clock,
        wal: written,
        propagator,
    }
}

impl Node {
    /// Fires timeouts until `done` holds.
    fn tick_until(&mut self, done: impl Fn(&ConsensusState) -> bool) {
        for _ in 0..20 {
            if done(&self.cs) {
                return;
            }
            let t = self.cs.next_timeout().expect("a timeout is scheduled");
            *self.clock.lock().unwrap() = t;
            self.cs.tick();
            assert_eq!(self.cs.failure(), None);
        }
        panic!("condition not reached: {:?}", self.cs.round_state().step);
    }

    /// The block parts written to the WAL: (buffered as peer messages,
    /// synced as internal messages).
    fn wal_block_parts(&self) -> (usize, usize) {
        let written = self.wal.lock().unwrap();
        let parts = |synced: bool| {
            written
                .iter()
                .filter(|(r, s)| {
                    *s == synced
                        && matches!(
                            r.msg,
                            WalMessage::MsgInfo {
                                msg: ConsensusMessage::BlockPart { .. },
                                ..
                            }
                        )
                })
                .count()
        };
        (parts(false), parts(true))
    }
}

/// The proposal and parts of height 1, round 0, from a proposer whose
/// block has more than one part.
fn proposed_block() -> (Proposal, PartSet) {
    // Three ~30 KiB txs: a block of several 64 KiB parts.
    let txs: Vec<Vec<u8>> = (0..3u8).map(|i| vec![i; 30_000]).collect();
    let mut proposer = boot(true, true, &txs);
    let propagator = proposer.propagator.clone();
    proposer.tick_until(|_| propagator.proposed.lock().unwrap().is_some());
    let block = propagator.proposed.lock().unwrap().clone().unwrap();
    assert_eq!((block.0.height, block.0.round), (1, 0));
    assert!(block.1.total() > 1, "parts: {}", block.1.total());
    block
}

/// An observer in round 0's propose step.
fn observer(only_internal_wal: bool) -> Node {
    let mut obs = boot(false, only_internal_wal, &[]);
    obs.tick_until(|cs| cs.round_state().step == RoundStep::Propose);
    obs
}

fn has_block(cs: &ConsensusState) -> bool {
    cs.round_state().proposal_block.is_some()
}

#[test]
fn parts_held_when_the_proposal_arrives_are_not_written_to_the_wal() {
    let (proposal, parts) = proposed_block();
    let mut obs = observer(true);
    *obs.propagator.held.lock().unwrap() = Some((proposal.clone(), parts));
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal), "");
    // The block completes on the proposal, without a timeout.
    assert!(has_block(&obs.cs));
    assert_eq!(obs.cs.round_state().step, RoundStep::Prevote);
    assert_eq!(obs.wal_block_parts(), (0, 0));
}

#[test]
fn parts_held_when_the_proposal_arrives_are_peer_messages_without_only_internal_wal() {
    let (proposal, parts) = proposed_block();
    let total = parts.total() as usize;
    let mut obs = observer(false);
    *obs.propagator.held.lock().unwrap() = Some((proposal.clone(), parts));
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal), "");
    assert!(has_block(&obs.cs));
    assert_eq!(obs.cs.round_state().step, RoundStep::Prevote);
    assert_eq!(obs.wal_block_parts(), (total, 0));
}

#[test]
fn parts_held_on_a_step_change_are_written_to_the_wal() {
    let (proposal, parts) = proposed_block();
    let total = parts.total() as usize;
    let mut obs = observer(true);
    // The proposal arrives before any part.
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal.clone()), "");
    assert!(!has_block(&obs.cs));
    // The parts arrive at the propagator; the propose timeout moves the
    // observer to prevote, and `syncData` hands them over as internal
    // messages (WAL-synced), as Go does on a step change.
    *obs.propagator.held.lock().unwrap() = Some((proposal, parts));
    obs.tick_until(has_block);
    assert_eq!(obs.wal_block_parts(), (0, total));
}

/// The proposer's precommit for its height-1 block.
fn proposer_precommit() -> (Proposal, PartSet, ctypes::Vote) {
    let txs: Vec<Vec<u8>> = (0..3u8).map(|i| vec![i; 30_000]).collect();
    let mut proposer = boot(true, true, &txs);
    proposer.tick_until(|cs| cs.round_state().height == 2);
    let (proposal, parts) = proposer
        .propagator
        .proposed
        .lock()
        .unwrap()
        .clone()
        .unwrap();
    let vote = proposer
        .wal
        .lock()
        .unwrap()
        .iter()
        .find_map(|(r, _)| match &r.msg {
            WalMessage::MsgInfo {
                msg: ConsensusMessage::Vote(v),
                ..
            } if v.vote_type == ctypes::vote::PRECOMMIT_TYPE => Some(v.clone()),
            _ => None,
        })
        .expect("the proposer precommitted");
    (proposal, parts, vote)
}

/// A node that recovered a proposal and some of its parts from its WAL
/// (killed mid-block, #1024) has a propagator that knows nothing of them.
/// When +2/3 precommit the block, consensus asks the propagator to fetch
/// it; otherwise the missing parts are never requested and the node stays
/// in the commit step for good.
#[test]
fn commit_for_a_partly_received_proposal_fetches_the_block() {
    let (proposal, parts, precommit) = proposer_precommit();
    assert!(parts.total() > 1);
    let mut obs = observer(true);
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal.clone()), "peer");
    obs.cs.receive_peer(
        ConsensusMessage::BlockPart {
            height: 1,
            round: 0,
            part: parts.get_part(0).unwrap(),
        },
        "peer",
    );
    assert!(!has_block(&obs.cs));
    obs.cs
        .receive_peer(ConsensusMessage::Vote(precommit), "peer");
    assert_eq!(obs.cs.failure(), None);
    assert_eq!(obs.cs.round_state().step, RoundStep::Commit);
    assert_eq!(
        *obs.propagator.commitments.lock().unwrap(),
        vec![(1, 0, parts.header())]
    );
}

/// When the propagator already holds the proposal, the commit is still
/// registered once (celestia-core v0.43 `enterCommit`: "Always register
/// the commit"). The propagator leaves an entry that is complete or
/// already marked for catch-up as it is (propagation's
/// `a_commit_for_a_complete_proposal_changes_nothing`).
#[test]
fn commit_for_a_proposal_the_propagator_holds_is_registered_once() {
    let (proposal, parts, precommit) = proposer_precommit();
    let mut obs = observer(true);
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal.clone()), "peer");
    *obs.propagator.held.lock().unwrap() = Some((proposal, parts.clone()));
    obs.cs
        .receive_peer(ConsensusMessage::Vote(precommit), "peer");
    assert_eq!(obs.cs.failure(), None);
    assert_eq!(
        *obs.propagator.commitments.lock().unwrap(),
        vec![(1, 0, parts.header())]
    );
}

/// A precommit at the largest height is checked against the previous
/// height without overflowing, and is rejected as for another height.
#[test]
fn vote_at_the_largest_height_does_not_overflow() {
    let mut obs = observer(true);
    let vote = ctypes::Vote {
        vote_type: ctypes::vote::PRECOMMIT_TYPE,
        height: i64::MAX,
        ..ctypes::Vote::default()
    };
    obs.cs.receive_peer(ConsensusMessage::Vote(vote), "peer");
    assert_eq!(obs.cs.failure(), None);
    assert_eq!(obs.cs.round_state().height, 1);
}

/// The validator's precommit for `proposal`'s block.
fn precommit(proposal: &Proposal) -> ctypes::Vote {
    vote(
        ctypes::vote::PRECOMMIT_TYPE,
        proposal.height,
        proposal.round,
        proposal.block_id.clone(),
    )
}

/// The validator's vote of `vote_type` at `height` and `round` for
/// `block_id` (the zero ID is a nil vote).
fn vote(vote_type: i32, height: i64, round: i32, block_id: ctypes::BlockId) -> ctypes::Vote {
    let key = crypto::ed25519::private_key_from_seed(&SEED);
    let address =
        PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(&key).unwrap()).address();
    let mut vote = ctypes::Vote {
        vote_type,
        height,
        round,
        block_id,
        timestamp: Time::from_unix(START + 1, 0),
        validator_address: address,
        validator_index: 0,
        ..ctypes::Vote::default()
    };
    let bytes = ctypes::canonical::vote_sign_bytes(&genesis().chain_id, &vote.to_proto()).unwrap();
    vote.signature = crypto::ed25519::sign(&key, &bytes).unwrap().to_vec();
    vote
}

/// #1025: a validator killed after it got the proposal, but before it got
/// all the parts, has the proposal (and so the part-set header) again
/// after its WAL replay, while its propagator holds nothing for it. When
/// the commit comes, consensus must hand it to the propagator, which then
/// fetches the parts (celestia-core v0.43 `enterCommit`: "Always register
/// the commit"). Before, it did so only for a part-set header it did not
/// know, and the node waited for parts that nothing asked for.
#[test]
fn a_commit_for_a_proposal_without_its_parts_is_given_to_the_propagator() {
    let (proposal, parts) = proposed_block();
    let mut obs = observer(true);
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal.clone()), "");
    assert!(!has_block(&obs.cs));
    assert!(obs.propagator.commitments.lock().unwrap().is_empty());
    obs.cs
        .receive_peer(ConsensusMessage::Vote(precommit(&proposal)), "peer");
    assert_eq!(obs.cs.failure(), None);
    assert_eq!(obs.cs.round_state().step, RoundStep::Commit);
    assert!(!has_block(&obs.cs));
    assert_eq!(
        *obs.propagator.commitments.lock().unwrap(),
        vec![(1, 0, parts.header())]
    );
}

/// An observer in round 1 of height 1 that has the commit of `proposal`
/// (round 0) and none of its parts: the validator precommitted nil in
/// round 1, then the round 0 precommit for the block came in.
fn committed_in_an_earlier_round(proposal: &Proposal) -> Node {
    let mut obs = observer(true);
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal.clone()), "");
    obs.cs.receive_peer(
        ConsensusMessage::Vote(vote(
            ctypes::vote::PRECOMMIT_TYPE,
            1,
            1,
            ctypes::BlockId::default(),
        )),
        "peer",
    );
    assert_eq!(obs.cs.round_state().round, 1);
    obs.cs
        .receive_peer(ConsensusMessage::Vote(precommit(proposal)), "peer");
    assert_eq!(obs.cs.failure(), None);
    let rs = obs.cs.round_state();
    assert_eq!(
        (rs.round, rs.step, rs.commit_round),
        (1, RoundStep::Commit, 0)
    );
    assert!(!has_block(&obs.cs));
    obs
}

/// Item 3 of #1027 (celestia-core v0.43 `syncData`, `forCommit`): the
/// commit is for round 0 while the node is in round 1. The parts that the
/// propagator gets for the commit round reach consensus, which commits.
/// Before, only parts of the current round were handed over.
#[test]
fn parts_of_an_earlier_commit_round_reach_consensus() {
    let (proposal, parts) = proposed_block();
    let mut obs = committed_in_an_earlier_round(&proposal);
    for i in 0..parts.total() as usize {
        obs.cs
            .receive_propagated_part(1, 0, parts.get_part(i).unwrap());
    }
    assert_eq!(obs.cs.failure(), None);
    assert_eq!(obs.cs.round_state().height, 2);
}

/// Item 3 of #1027 (the `newHeightOrRoundChan` case of `syncData`): parts
/// the propagator already holds for the commit round are handed over when
/// the node enters the commit step.
#[test]
fn parts_held_for_an_earlier_commit_round_reach_consensus_on_the_commit() {
    let (proposal, parts) = proposed_block();
    let mut obs = observer(true);
    *obs.propagator.held.lock().unwrap() = Some((proposal.clone(), parts));
    obs.cs.receive_peer(
        ConsensusMessage::Vote(vote(
            ctypes::vote::PRECOMMIT_TYPE,
            1,
            1,
            ctypes::BlockId::default(),
        )),
        "peer",
    );
    assert_eq!(obs.cs.round_state().round, 1);
    obs.cs
        .receive_peer(ConsensusMessage::Vote(precommit(&proposal)), "peer");
    assert_eq!(obs.cs.failure(), None);
    assert_eq!(obs.cs.round_state().height, 2);
}

/// Unchanged path: parts of a round that is neither the current round
/// nor the commit round are still dropped.
#[test]
fn parts_of_another_round_do_not_reach_consensus() {
    let (proposal, parts) = proposed_block();
    let mut obs = observer(true);
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal.clone()), "");
    for i in 0..parts.total() as usize {
        obs.cs
            .receive_propagated_part(1, 1, parts.get_part(i).unwrap());
    }
    assert!(!has_block(&obs.cs));
    for i in 0..parts.total() as usize {
        obs.cs
            .receive_propagated_part(1, 0, parts.get_part(i).unwrap());
    }
    assert!(has_block(&obs.cs));
}

/// Item 4 of #1027 (celestia-core v0.43 `enterNewRound`,
/// `enterPrecommit`, `enterPrecommitWait`): the commit step is final for
/// the height. +2/3 votes for a later round do not move a node out of the
/// commit step while it waits for the parts of the committed block.
#[test]
fn votes_for_a_later_round_do_not_leave_the_commit_step() {
    let (proposal, parts) = proposed_block();
    let mut obs = committed_in_an_earlier_round(&proposal);
    let nil = ctypes::BlockId::default();
    // +2/3 prevotes for nil in round 2: enterNewRound, enterPrecommit.
    obs.cs.receive_peer(
        ConsensusMessage::Vote(vote(ctypes::vote::PREVOTE_TYPE, 1, 2, nil.clone())),
        "peer",
    );
    // +2/3 precommits for nil in round 3: enterNewRound, enterPrecommitWait.
    obs.cs.receive_peer(
        ConsensusMessage::Vote(vote(ctypes::vote::PRECOMMIT_TYPE, 1, 3, nil)),
        "peer",
    );
    assert_eq!(obs.cs.failure(), None);
    let rs = obs.cs.round_state();
    assert_eq!(
        (rs.round, rs.step, rs.commit_round),
        (1, RoundStep::Commit, 0)
    );
    // The block still commits once its parts are there.
    for i in 0..parts.total() as usize {
        obs.cs
            .receive_propagated_part(1, 0, parts.get_part(i).unwrap());
    }
    assert_eq!(obs.cs.failure(), None);
    assert_eq!(obs.cs.round_state().height, 2);
}

/// +2/3 prevotes for `proposal`'s block.
fn polka(proposal: &Proposal) -> ConsensusMessage {
    ConsensusMessage::Vote(vote(
        ctypes::vote::PREVOTE_TYPE,
        proposal.height,
        proposal.round,
        proposal.block_id.clone(),
    ))
}

/// Item 5 of #1027 (celestia-core v0.43 `fetchUnknownBlock`): after a
/// restart the WAL replay gives consensus a peer's proposal without its
/// parts, and the propagator holds nothing for it. A polka for that block
/// asks the propagator to fetch it. Before, nothing asked for it until
/// the commit.
#[test]
fn a_polka_for_a_proposal_without_its_parts_fetches_the_block() {
    let (proposal, parts) = proposed_block();
    let mut obs = observer(true);
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal.clone()), "");
    obs.cs.receive_peer(polka(&proposal), "peer");
    assert_eq!(obs.cs.failure(), None);
    assert_eq!(obs.cs.round_state().valid_round, -1);
    assert_eq!(
        *obs.propagator.commitments.lock().unwrap(),
        vec![(1, 0, parts.header())]
    );
}

/// Item 5 of #1027: the precommit step (after the prevote wait) also
/// fetches a block with a polka that is held without its parts.
#[test]
fn a_polka_in_the_prevote_step_for_a_proposal_without_its_parts_fetches_the_block() {
    let (proposal, parts) = proposed_block();
    let mut obs = observer(true);
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal.clone()), "");
    obs.tick_until(|cs| cs.round_state().step == RoundStep::Prevote);
    obs.cs.receive_peer(polka(&proposal), "peer");
    assert_eq!(obs.cs.round_state().step, RoundStep::PrevoteWait);
    obs.tick_until(|cs| cs.round_state().step == RoundStep::Precommit);
    let asked = obs.propagator.commitments.lock().unwrap().clone();
    assert!(!asked.is_empty());
    assert!(
        asked.iter().all(|c| *c == (1, 0, parts.header())),
        "{asked:?}"
    );
}

/// Item 5 of #1027, unchanged path: when the propagator already holds an
/// entry for the block, it fetches the block itself, and the polka asks
/// for nothing (marking the entry for catch-up would skip the precommit
/// delay).
#[test]
fn a_polka_for_a_block_the_propagator_holds_fetches_nothing() {
    let (proposal, parts) = proposed_block();
    let mut obs = observer(true);
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal.clone()), "");
    *obs.propagator.held.lock().unwrap() = Some((
        proposal.clone(),
        PartSet::from_header(&parts.header(), ctypes::BLOCK_PART_SIZE_BYTES),
    ));
    obs.cs.receive_peer(polka(&proposal), "peer");
    assert_eq!(obs.cs.failure(), None);
    assert!(obs.propagator.commitments.lock().unwrap().is_empty());
}

/// Item 6 of #1027 (celestia-core v0.43 `OnStart`, `shareBlock`): a node
/// that restarts with a locked and valid block gives the block to the
/// propagator, which starts empty, so peers that want it are served.
#[test]
fn a_restarted_node_shares_its_locked_and_valid_block() {
    let (proposal, parts) = proposed_block();
    // Peer messages are written to the WAL.
    let mut obs = observer(false);
    obs.cs
        .receive_peer(ConsensusMessage::Proposal(proposal.clone()), "");
    for i in 0..parts.total() as usize {
        obs.cs.receive_peer(
            ConsensusMessage::BlockPart {
                height: 1,
                round: 0,
                part: parts.get_part(i).unwrap(),
            },
            "peer",
        );
    }
    obs.cs.receive_peer(polka(&proposal), "peer");
    let rs = obs.cs.round_state();
    assert_eq!((rs.locked_round, rs.valid_round), (0, 0));
    // The live node shares nothing: the propagator gave it the block.
    assert!(obs.propagator.added.lock().unwrap().is_empty());

    let restarted = boot_on(None, false, &[], obs.disk.clone());
    let rs = restarted.cs.round_state();
    assert_eq!((rs.locked_round, rs.valid_round), (0, 0));
    let added = restarted.propagator.added.lock().unwrap().clone();
    assert!(!added.is_empty());
    assert!(
        added.iter().all(|a| *a == (1, 0, parts.header(), false)),
        "{added:?}"
    );
}

/// Item 6 of #1027 (celestia-core v0.43 `reseedPropagator`): a proposer
/// that restarts gets its own proposal back from the WAL, while its
/// propagator starts empty. It gives the propagator the signed proposal
/// again, so peers can get it.
#[test]
fn a_restarted_proposer_gives_its_proposal_to_the_propagator() {
    let txs: Vec<Vec<u8>> = (0..3u8).map(|i| vec![i; 30_000]).collect();
    let no_votes = |proposals| {
        Some(Box::new(NoVotes(file_pv(), proposals)) as Box<dyn privval::PrivValidator>)
    };
    let disk: consensus::wal::MemWalDisk = Arc::new(Mutex::new(Vec::new()));
    let mut proposer = boot_on(no_votes(true), true, &txs, disk.clone());
    let propagator = proposer.propagator.clone();
    proposer.tick_until(|_| propagator.proposed.lock().unwrap().is_some());
    let (proposal, parts) = propagator.proposed.lock().unwrap().clone().unwrap();
    assert_eq!(proposer.cs.round_state().height, 1);

    let restarted = boot_on(no_votes(false), true, &txs, disk);
    assert_eq!(restarted.cs.round_state().proposal, Some(proposal.clone()));
    let again = restarted.propagator.proposed.lock().unwrap().clone();
    let (p, ps) = again.expect("the proposal is given to the propagator again");
    assert_eq!(p, proposal);
    assert_eq!(ps.header(), parts.header());
}

/// Item 6 of #1027 (celestia-core v0.43 `shareReplayedBlocks`): a
/// proposer that restarts in round 1 gets its round 0 proposal back from
/// the WAL too. It gives that block to the propagator as its own proposal,
/// for peers locked on it.
#[test]
fn a_restarted_proposer_shares_its_proposal_of_an_earlier_round() {
    let txs: Vec<Vec<u8>> = (0..3u8).map(|i| vec![i; 30_000]).collect();
    let no_votes = |proposals| {
        Some(Box::new(NoVotes(file_pv(), proposals)) as Box<dyn privval::PrivValidator>)
    };
    let disk: consensus::wal::MemWalDisk = Arc::new(Mutex::new(Vec::new()));
    // Peer messages are written to the WAL.
    let mut proposer = boot_on(no_votes(true), false, &txs, disk.clone());
    let propagator = proposer.propagator.clone();
    proposer.tick_until(|_| propagator.proposed.lock().unwrap().is_some());
    let (first, first_parts) = propagator.proposed.lock().unwrap().take().unwrap();
    // +2/3 precommits for nil in round 0 move the proposer to round 1,
    // where it proposes again.
    proposer.cs.receive_peer(
        ConsensusMessage::Vote(vote(
            ctypes::vote::PRECOMMIT_TYPE,
            1,
            0,
            ctypes::BlockId::default(),
        )),
        "peer",
    );
    proposer.tick_until(|_| propagator.proposed.lock().unwrap().is_some());
    let (second, _) = propagator.proposed.lock().unwrap().clone().unwrap();
    assert_eq!((first.round, second.round), (0, 1));

    let restarted = boot_on(no_votes(false), false, &txs, disk);
    assert_eq!(restarted.cs.round_state().round, 1);
    let added = restarted.propagator.added.lock().unwrap().clone();
    assert!(
        added.contains(&(1, 0, first_parts.header(), true)),
        "{added:?}"
    );
}
