//! The consensus lock across a restart (#1028): ports of celestia-core
//! v0.43.2 `consensus/replay_lock_test.go`.
//!
//! A validator that precommits a block locks on it. celestia-core v0.43
//! writes a `LockInfo` WAL record after each precommit that locks, relocks
//! or unlocks, and WAL replay restores the lock from the last record of the
//! height. Without it, a validator restarted after it locked comes back
//! unlocked and may prevote another block in a later round.
//!
//! The fixture is a 4-validator height 1. Our node is neither the round 0
//! nor the round 1 proposer, so with `only_internal_wal` its WAL never holds
//! the locked block's bytes: the lock comes back by ID only.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

mod common;

use std::sync::{Arc, Mutex};

use common::{AcceptAll, App, HeldParts, RecordingWal, START, TestClock};
use consensus::wal::{MemWalDisk, TimedWalMessage, WalMessage};
use consensus::{ConsensusConfig, ConsensusMessage, ConsensusState, MemWal, RoundStep, Wal};
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE};
use ctypes::{BlockId, PartSet, PartSetHeader, Proposal, PubKey, Time, ValidatorSet};
use kvdb::MemBackend;
use nodestore::genesis::GenesisValidator;
use nodestore::{BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, StateStore};
use privval::{FilePv, PrivValidator};

fn seed(i: usize) -> [u8; 32] {
    [u8::try_from(i).unwrap() + 1; 32]
}

fn pub_key(i: usize) -> PubKey {
    PubKey::Ed25519(
        crypto::ed25519::public_key_from_private_key(&crypto::ed25519::private_key_from_seed(
            &seed(i),
        ))
        .unwrap(),
    )
}

fn genesis() -> GenesisDoc {
    let mut g = GenesisDoc {
        genesis_time: Time::from_unix(START, 0),
        chain_id: "lock-chain".into(),
        initial_height: 1,
        consensus_params: ctypes::ConsensusParams::default_params(),
        validators: (0..4)
            .map(|i| GenesisValidator {
                address: Vec::new(),
                pub_key: pub_key(i),
                power: 10,
                name: format!("v{i}"),
            })
            .collect(),
        app_hash: Vec::new(),
        app_state: b"{}".to_vec(),
    };
    g.validate_and_complete(Time::ZERO).unwrap();
    g
}

fn validators() -> ValidatorSet {
    let ss = StateStore::new(Arc::new(MemBackend::new()));
    ss.load_from_db_or_genesis(&genesis()).unwrap().validators
}

/// The key index of the proposer of height 1, `round`.
fn proposer(round: i32) -> usize {
    let mut vals = validators();
    if round > 0 {
        vals = vals.copy_increment_proposer_priority(round).unwrap();
    }
    let addr = vals.get_proposer().unwrap().address;
    (0..4).find(|&i| pub_key(i).address() == addr).unwrap()
}

/// A key that keeps its last-sign state across restarts, as `FilePV`'s
/// state file does.
#[derive(Clone)]
struct SharedPv(Arc<Mutex<FilePv>>);

impl SharedPv {
    fn new(i: usize) -> Self {
        let key =
            privval::FilePvKey::from_priv_key(crypto::ed25519::private_key_from_seed(&seed(i)))
                .unwrap();
        Self(Arc::new(Mutex::new(FilePv::new(key, None, None))))
    }
}

impl PrivValidator for SharedPv {
    fn pub_key(&self) -> privval::Result<PubKey> {
        self.0.lock().unwrap().pub_key()
    }
    fn sign_vote(
        &mut self,
        chain_id: &str,
        vote: &mut ctypes::proto::types::Vote,
    ) -> privval::Result<()> {
        self.0.lock().unwrap().sign_vote(chain_id, vote)
    }
    fn sign_proposal(
        &mut self,
        chain_id: &str,
        proposal: &mut ctypes::proto::types::Proposal,
    ) -> privval::Result<()> {
        self.0.lock().unwrap().sign_proposal(chain_id, proposal)
    }
    fn sign_raw_bytes(
        &self,
        chain_id: &str,
        unique_id: &str,
        raw_bytes: &[u8],
    ) -> privval::Result<Vec<u8>> {
        self.0
            .lock()
            .unwrap()
            .sign_raw_bytes(chain_id, unique_id, raw_bytes)
    }
}

struct Node {
    cs: ConsensusState,
    /// Our validator address.
    addr: Vec<u8>,
    clock: Arc<Mutex<Time>>,
    wal: Arc<Mutex<Vec<(TimedWalMessage, bool)>>>,
    propagator: Arc<HeldParts>,
}

/// A node with key `i` (a validator) and its WAL on `disk`, started at
/// height 1 as a restart would: the stores are empty until a block is
/// committed, so only the WAL and the key's sign state carry over.
fn boot(pv: SharedPv, disk: MemWalDisk, only_internal_wal: bool) -> Node {
    boot_with(pv, disk, only_internal_wal, &[])
}

/// [`boot`] with `txs` in the mempool.
fn boot_with(pv: SharedPv, disk: MemWalDisk, only_internal_wal: bool, txs: &[Vec<u8>]) -> Node {
    boot_at(pv, disk, only_internal_wal, txs, genesis())
}

/// [`boot_with`] on the chain of `genesis`.
fn boot_at(
    pv: SharedPv,
    disk: MemWalDisk,
    only_internal_wal: bool,
    txs: &[Vec<u8>],
    genesis: GenesisDoc,
) -> Node {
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
    let addr = pv.pub_key().unwrap().address();
    let written = Arc::new(Mutex::new(Vec::new()));
    let wal = RecordingWal {
        inner: MemWal::open(disk, now).unwrap(),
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
        Some(Box::new(pv)),
    )
    .unwrap();
    let propagator = Arc::new(HeldParts::default());
    cs.set_propagator(propagator.clone());
    cs.start().unwrap();
    assert_eq!(cs.failure(), None);
    Node {
        cs,
        addr,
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

    fn deliver(&mut self, msg: ConsensusMessage) {
        self.cs.receive_peer(msg, "peer");
        assert_eq!(self.cs.failure(), None);
    }

    /// A proposal whose parts the propagator holds: the block completes.
    fn propose(&mut self, (proposal, parts): &(Proposal, PartSet)) {
        *self.propagator.held.lock().unwrap() = Some((proposal.clone(), parts.clone()));
        self.deliver(ConsensusMessage::Proposal(proposal.clone()));
    }

    /// `signAddVotes` from every validator but `except`.
    fn votes(&mut self, except: usize, vote_type: i32, round: i32, block_id: &BlockId) {
        for i in (0..4).filter(|&i| i != except) {
            self.deliver(ConsensusMessage::Vote(vote(
                i,
                vote_type,
                round,
                block_id.clone(),
            )));
        }
    }

    /// Our vote of `vote_type` at `round`.
    fn our_vote(&self, vote_type: i32, round: i32) -> Option<BlockId> {
        let votes = &self.cs.round_state().votes;
        let set = if vote_type == PREVOTE_TYPE {
            votes.prevotes(round)
        } else {
            votes.precommits(round)
        }?;
        set.get_by_address(&self.addr).map(|v| v.block_id.clone())
    }

    fn lock_records(&self) -> Vec<(TimedWalMessage, bool)> {
        self.wal
            .lock()
            .unwrap()
            .iter()
            .filter(|(r, _)| matches!(r.msg, WalMessage::LockInfo(_)))
            .cloned()
            .collect()
    }
}

/// Validator `i`'s vote at height 1.
fn vote(i: usize, vote_type: i32, round: i32, block_id: BlockId) -> ctypes::Vote {
    let address = pub_key(i).address();
    let (index, _) = validators().get_by_address(&address).unwrap();
    let mut vote = ctypes::Vote {
        vote_type,
        height: 1,
        round,
        block_id,
        timestamp: Time::from_unix(START + 1, 0),
        validator_address: address,
        validator_index: index,
        ..ctypes::Vote::default()
    };
    let bytes = ctypes::canonical::vote_sign_bytes(&genesis().chain_id, &vote.to_proto()).unwrap();
    let key = crypto::ed25519::private_key_from_seed(&seed(i));
    vote.signature = crypto::ed25519::sign(&key, &bytes).unwrap().to_vec();
    vote
}

/// Our node's key: neither the round 0 nor the round 1 proposer.
fn ours() -> usize {
    (0..4)
        .find(|&i| i != proposer(0) && i != proposer(1))
        .unwrap()
}

fn block_id((proposal, _): &(Proposal, PartSet)) -> BlockId {
    proposal.block_id.clone()
}

/// The round 0 proposer's block X.
fn block_x() -> (Proposal, PartSet) {
    block_x_with(&[])
}

/// The round 0 proposer's block X, with `txs` in its mempool.
fn block_x_with(txs: &[Vec<u8>]) -> (Proposal, PartSet) {
    let mut p0 = boot_with(
        SharedPv::new(proposer(0)),
        Arc::new(Mutex::new(Vec::new())),
        true,
        txs,
    );
    let propagator = p0.propagator.clone();
    p0.tick_until(|_| propagator.proposed.lock().unwrap().is_some());
    let x = propagator.proposed.lock().unwrap().clone().unwrap();
    assert_eq!((x.0.height, x.0.round), (1, 0));
    x
}

/// The round 1 proposer's fresh block Y (no POL), after round 0 ends with
/// nil precommits.
fn block_y() -> (Proposal, PartSet) {
    let p1i = proposer(1);
    let mut p1 = boot(SharedPv::new(p1i), Arc::new(Mutex::new(Vec::new())), true);
    p1.tick_until(|cs| cs.round_state().step == RoundStep::Propose);
    p1.votes(p1i, PRECOMMIT_TYPE, 0, &BlockId::default());
    let propagator = p1.propagator.clone();
    p1.tick_until(|_| propagator.proposed.lock().unwrap().is_some());
    let y = propagator.proposed.lock().unwrap().clone().unwrap();
    assert_eq!((y.0.height, y.0.round, y.0.pol_round), (1, 1, -1));
    y
}

struct Fixture {
    /// Our key index.
    me: usize,
    pv: SharedPv,
    disk: MemWalDisk,
    only_internal_wal: bool,
    x: (Proposal, PartSet),
}

impl Fixture {
    fn new(only_internal_wal: bool) -> Self {
        Self::new_as(ours(), only_internal_wal)
    }

    /// The fixture with our node on key `me`.
    fn new_as(me: usize, only_internal_wal: bool) -> Self {
        Self {
            me,
            pv: SharedPv::new(me),
            disk: Arc::new(Mutex::new(Vec::new())),
            only_internal_wal,
            x: block_x(),
        }
    }

    /// Our node, started (or restarted) on the fixture's WAL and key.
    fn node(&self) -> Node {
        boot(self.pv.clone(), self.disk.clone(), self.only_internal_wal)
    }

    /// `lockOnX`: drives a started node to prevote X and receive a polka for
    /// it, which makes it lock and precommit X at 1/0.
    fn lock_on_x(&self, n: &mut Node) {
        n.tick_until(|cs| cs.round_state().step == RoundStep::Propose);
        n.propose(&self.x);
        assert_eq!(n.our_vote(PREVOTE_TYPE, 0), Some(block_id(&self.x)));
        n.votes(ours(), PREVOTE_TYPE, 0, &block_id(&self.x));
        assert_eq!(n.our_vote(PRECOMMIT_TYPE, 0), Some(block_id(&self.x)));
        assert_eq!(n.cs.round_state().locked_round, 0);
    }

    /// `lockAndStop`: a fresh node locks on X at 1/0 and stops.
    fn lock_and_stop(&self) {
        let mut n = self.node();
        self.lock_on_x(&mut n);
    }

    /// `moveToRound1`: the other validators precommit nil at round 0.
    fn move_to_round_1(n: &mut Node) {
        n.votes(ours(), PRECOMMIT_TYPE, 0, &BlockId::default());
        n.tick_until(|cs| cs.round_state().round == 1);
        assert_eq!(n.cs.round_state().step, RoundStep::Propose);
    }
}

/// `TestLockSurvivesRestart`: a node locked on X at round 0 restarts; in
/// round 1 a fresh block Y is proposed with no POL. The node must still
/// prevote X.
#[test]
fn the_lock_survives_a_restart() {
    for only_internal_wal in [true, false] {
        let f = Fixture::new(only_internal_wal);
        f.lock_and_stop();

        let mut n = f.node();
        let rs = n.cs.round_state();
        assert_eq!(rs.locked_round, 0, "lock lost across the restart");
        assert_eq!(rs.locked_block_id, block_id(&f.x));
        if only_internal_wal {
            assert!(
                rs.locked_block.is_none(),
                "a peer's block is not in the internal WAL"
            );
        }

        Fixture::move_to_round_1(&mut n);
        let y = block_y();
        assert_ne!(block_id(&y), block_id(&f.x));
        n.propose(&y);
        assert_eq!(
            n.our_vote(PREVOTE_TYPE, 1),
            Some(block_id(&f.x)),
            "must prevote the locked block, not the fresh proposal (only_internal_wal {only_internal_wal})"
        );
    }
}

/// `TestLockByIDReleasedByLaterPolka`: a restored lock is released by a
/// polka for another block at a later round.
#[test]
fn a_restored_lock_is_released_by_a_later_polka() {
    let f = Fixture::new(true);
    f.lock_and_stop();

    let mut n = f.node();
    Fixture::move_to_round_1(&mut n);
    let y = block_y();
    n.propose(&y);
    assert_eq!(n.our_vote(PREVOTE_TYPE, 1), Some(block_id(&f.x)));

    n.votes(ours(), PREVOTE_TYPE, 1, &block_id(&y));
    assert_eq!(n.our_vote(PRECOMMIT_TYPE, 1), Some(block_id(&y)));
    let rs = n.cs.round_state();
    assert_eq!(rs.locked_round, 1);
    assert_eq!(rs.locked_block_id, block_id(&y));
}

/// `TestUnlockSurvivesRestart`: a later nil polka releases a lock held by
/// ID only, and the release survives a restart.
#[test]
fn an_unlock_survives_a_restart() {
    let f = Fixture::new(true);
    f.lock_and_stop();

    let mut n = f.node();
    Fixture::move_to_round_1(&mut n);
    n.votes(ours(), PREVOTE_TYPE, 1, &BlockId::default());
    let y = block_y();
    n.propose(&y);
    assert_eq!(
        n.our_vote(PREVOTE_TYPE, 1),
        Some(block_id(&y)),
        "the nil polka must release the lock before we prevote"
    );
    assert_eq!(n.our_vote(PRECOMMIT_TYPE, 1), Some(BlockId::default()));
    drop(n);

    let n = f.node();
    assert_eq!(
        n.cs.round_state().locked_round,
        -1,
        "unlock lost across the restart"
    );
}

/// `TestRelockSurvivesRestart`: a relock at a later round survives a
/// restart: a stale locked round would let an older polka for another
/// block release it.
#[test]
fn a_relock_survives_a_restart() {
    let f = Fixture::new(true);
    let mut n = f.node();
    f.lock_on_x(&mut n);
    Fixture::move_to_round_1(&mut n);
    n.votes(ours(), PREVOTE_TYPE, 1, &block_id(&f.x));
    n.votes(ours(), PRECOMMIT_TYPE, 1, &BlockId::default());
    assert_eq!(n.our_vote(PRECOMMIT_TYPE, 1), Some(block_id(&f.x)));
    assert_eq!(n.cs.round_state().locked_round, 1);
    drop(n);

    let n = f.node();
    assert_eq!(
        n.cs.round_state().locked_round,
        1,
        "relock lost across the restart"
    );
}

/// A polka for a block nobody proposed: one part, random hashes.
fn unknown_block() -> BlockId {
    BlockId {
        hash: vec![0x5a; 32],
        part_set_header: PartSetHeader {
            total: 1,
            hash: vec![0xa5; 32],
        },
    }
}

/// `TestPrecommitUnlockSurvivesRestart`: a polka seen only in
/// `enterPrecommit` (a round skip) for nil or for a block we do not have
/// releases the lock there; the release survives a restart.
#[test]
fn a_precommit_unlock_survives_a_restart() {
    for polka in [BlockId::default(), unknown_block()] {
        let f = Fixture::new(true);
        f.lock_and_stop();

        let mut n = f.node();
        assert_eq!(n.cs.round_state().locked_round, 0);
        n.votes(ours(), PREVOTE_TYPE, 2, &polka);
        n.votes(ours(), PRECOMMIT_TYPE, 2, &BlockId::default());
        assert_eq!(n.our_vote(PRECOMMIT_TYPE, 2), Some(BlockId::default()));
        assert_eq!(n.cs.round_state().locked_round, -1, "{polka:?}");
        drop(n);

        let n = f.node();
        assert_eq!(
            n.cs.round_state().locked_round,
            -1,
            "unlock lost across the restart ({polka:?})"
        );
    }
}

/// `TestStalePolkaKeepsRestoredLock`: a peer-driven round skip is not
/// written to the WAL, so replay resumes below the lock round; a polka of
/// that older round must neither release nor lower the lock.
#[test]
fn a_stale_polka_keeps_the_restored_lock() {
    let y = block_y();
    for stale in [BlockId::default(), block_id(&y), unknown_block()] {
        let f = Fixture::new(true);
        let mut n = f.node();
        n.tick_until(|cs| cs.round_state().step == RoundStep::Prevote);
        assert_eq!(n.our_vote(PREVOTE_TYPE, 0), Some(BlockId::default()));
        // A polka for Y at round 1 makes the node skip to round 1.
        n.votes(ours(), PREVOTE_TYPE, 1, &block_id(&y));
        assert_eq!(n.cs.round_state().round, 1);
        n.propose(&y);
        assert_eq!(n.our_vote(PRECOMMIT_TYPE, 1), Some(block_id(&y)));
        drop(n);

        let mut n = f.node();
        let rs = n.cs.round_state();
        assert_eq!(rs.round, 0, "replay should resume below the lock round");
        assert_eq!(rs.locked_round, 1);

        n.votes(ours(), PREVOTE_TYPE, 0, &stale);
        // A polka for a block without a complete proposal waits out the
        // prevote timeout (Go's test waits with `require.Eventually`).
        n.tick_until(|cs| cs.round_state().step == RoundStep::Precommit);
        let rs = n.cs.round_state();
        // No precommit at round 0: the key signed at round 1 already and
        // refuses the lower round, as Go's does.
        assert_eq!(rs.round, 0);
        assert_eq!(
            rs.locked_round, 1,
            "lock moved by a stale polka ({stale:?})"
        );
        assert_eq!(rs.locked_block_id, block_id(&y));
        drop(n);

        let n = f.node();
        let rs = n.cs.round_state();
        assert_eq!(
            rs.locked_round, 1,
            "lock record moved by a stale polka ({stale:?})"
        );
        assert_eq!(rs.locked_block_id, block_id(&y));
    }
}

/// `writeLockInfo`: the record is buffered right after the precommit is
/// signed and reaches disk with the precommit's synced write, so after a
/// crash either both are on disk or neither is.
#[test]
fn the_lock_record_rides_the_precommit_sync() {
    let f = Fixture::new(true);
    let mut n = f.node();
    f.lock_on_x(&mut n);
    let written = n.wal.lock().unwrap().clone();
    let lock = written
        .iter()
        .position(|(r, _)| matches!(r.msg, WalMessage::LockInfo(_)))
        .expect("a lock record");
    assert!(!written[lock].1, "the lock record is buffered");
    let WalMessage::LockInfo(li) = &written[lock].0.msg else {
        unreachable!()
    };
    assert_eq!((li.height, li.round), (1, 0));
    assert_eq!(li.block_id, block_id(&f.x));
    // Height 1's block time is the genesis time.
    assert_eq!(li.block_time, Time::from_unix(START, 0));
    // The first synced write after it (the buffered round-step record may
    // come between, as in Go) is our precommit.
    let (next, _) = written[lock + 1..]
        .iter()
        .find(|(_, synced)| *synced)
        .expect("a synced write after the lock record");
    assert!(
        matches!(&next.msg, WalMessage::MsgInfo { msg: ConsensusMessage::Vote(v), peer_id }
            if peer_id.is_empty() && v.vote_type == PRECOMMIT_TYPE && v.block_id == block_id(&f.x)),
        "{next:?}"
    );
}

/// `TestReplayDoesNotRewriteLockRecords`: replay re-derives the lock from
/// the WAL; writing it again would append stale records that the next
/// replay reads back.
#[test]
fn replay_does_not_write_lock_records() {
    let f = Fixture::new(true);
    f.lock_and_stop();
    let n = f.node();
    assert_eq!(n.cs.round_state().locked_round, 0);
    assert_eq!(n.lock_records(), Vec::new());
}

/// `TestReplayWALWithoutLockRecords`: a WAL written before this change has
/// no lock records; it replays as before, without a lock.
#[test]
fn a_wal_without_lock_records_replays_as_before() {
    let f = Fixture::new(true);
    f.lock_and_stop();
    {
        let mut disk = f.disk.lock().unwrap();
        let (msgs, n, err) = consensus::wal::decode_all(&disk);
        assert_eq!((n, err), (disk.len(), None));
        let kept: Vec<_> = msgs
            .into_iter()
            .filter(|m| !matches!(m.msg, WalMessage::LockInfo(_)))
            .collect();
        let mut bytes = Vec::new();
        for m in &kept {
            bytes.extend(consensus::wal::encode(m).unwrap());
        }
        assert!(bytes.len() < disk.len(), "the WAL had a lock record");
        *disk = bytes;
    }
    let mut n = f.node();
    assert_eq!(n.cs.round_state().locked_round, -1);
    // Unlocked, the node prevotes a fresh proposal in round 1.
    Fixture::move_to_round_1(&mut n);
    let y = block_y();
    n.propose(&y);
    assert_eq!(n.our_vote(PREVOTE_TYPE, 1), Some(block_id(&y)));
}

/// `handleCompleteProposal` / `TestLockByIDFinalizesWhenBytesArrive`: a lock
/// restored by ID gets its bytes back when the matching proposal completes,
/// and the valid block follows. A relock then signs with the block, which a
/// precommit needs when vote extensions are on.
#[test]
fn a_lock_restored_by_id_gets_its_bytes_when_the_proposal_completes() {
    let f = Fixture::new(true);
    f.lock_and_stop();

    let mut n = f.node();
    assert!(n.cs.round_state().locked_block.is_none());
    // The WAL gave back X's proposal (an accepted peer proposal); its
    // parts arrive, but the propagator does not hold the complete block,
    // so the completed proposal fills the lock.
    assert_eq!(n.cs.round_state().proposal.as_ref(), Some(&f.x.0));
    deliver_parts(&mut n, 0, &f.x.1);
    let rs = n.cs.round_state();
    assert_eq!(rs.locked_round, 0);
    assert_eq!(
        rs.locked_block_parts.as_ref().map(PartSet::header),
        Some(f.x.1.header()),
        "the lock's bytes are back"
    );
    assert!(rs.locked_block.is_some());
    assert_eq!(rs.valid_round, 0);
    assert!(rs.valid_block.is_some());
}

// ---------------------------------------------------------------------
// #1028 PR 3: refetch of a lock restored by ID, its fill from the
// propagator, and the peer proposals `only_internal_wal` still writes.
// Ports of celestia-core v0.43.2 `consensus/replay_refetch_test.go`.

/// Gives the node `parts` of `round` as the propagator would, one part at a
/// time.
fn deliver_parts(n: &mut Node, round: i32, parts: &PartSet) {
    for i in 0..parts.total() {
        n.cs.receive_propagated_part(1, round, parts.get_part(i as usize).unwrap());
        assert_eq!(n.cs.failure(), None);
    }
}

/// The peer proposals written to the WAL: (proposal, synced).
fn peer_proposals(n: &Node) -> Vec<(Proposal, bool)> {
    n.wal
        .lock()
        .unwrap()
        .iter()
        .filter_map(|(r, synced)| match &r.msg {
            WalMessage::MsgInfo {
                msg: ConsensusMessage::Proposal(p),
                peer_id,
            } if !peer_id.is_empty() => Some((p.clone(), *synced)),
            _ => None,
        })
        .collect()
}

/// Validator `i`'s proposal at height 1, `round`, for `block_id`.
fn signed_proposal(i: usize, round: i32, pol_round: i32, block_id: BlockId) -> Proposal {
    let mut p = Proposal::new(1, round, pol_round, block_id, Time::from_unix(START, 0));
    let mut pp = p.to_proto();
    SharedPv::new(i)
        .sign_proposal(&genesis().chain_id, &mut pp)
        .unwrap();
    p.signature = pp.signature;
    p
}

/// `nextOwnProposal`: rounds end with nil precommits until our node (key
/// `me`) proposes; returns its proposal.
fn next_own_proposal(n: &mut Node, me: usize) -> Proposal {
    let proposed = n.propagator.clone();
    for _ in 0..5 {
        if let Some((p, _)) = proposed.proposed.lock().unwrap().clone() {
            return p;
        }
        let r = n.cs.round_state().round;
        n.votes(me, PRECOMMIT_TYPE, r, &BlockId::default());
        n.tick_until(|cs| {
            cs.round_state().round > r || proposed.proposed.lock().unwrap().is_some()
        });
    }
    panic!("our node did not propose");
}

fn shared(n: &Node, round: i32, psh: &PartSetHeader) -> bool {
    n.propagator
        .added
        .lock()
        .unwrap()
        .iter()
        .any(|(h, r, p, _)| (*h, *r) == (1, round) && p == psh)
}

/// `TestWALPeerMsg` / `TestWALWritesOnlyAcceptedProposal`: with
/// `only_internal_wal`, a peer's proposal is written to the WAL (buffered)
/// once consensus accepts it, so a restarted node can accept its block's
/// parts again. A proposal it rejects, and any other peer message, is not
/// written.
#[test]
fn only_an_accepted_peer_proposal_is_written_to_the_wal() {
    let f = Fixture::new(true);
    let mut n = f.node();
    n.tick_until(|cs| cs.round_state().step == RoundStep::Propose);
    for i in 0..5 {
        let mut bad = f.x.0.clone();
        bad.signature[i] ^= 1;
        n.deliver(ConsensusMessage::Proposal(bad));
    }
    assert!(n.cs.round_state().proposal.is_none());
    n.deliver(ConsensusMessage::Proposal(f.x.0.clone()));
    // Already set: not written again.
    n.deliver(ConsensusMessage::Proposal(f.x.0.clone()));
    // Not a proposal: not written.
    n.deliver(ConsensusMessage::Vote(vote(
        proposer(0),
        PREVOTE_TYPE,
        0,
        block_id(&f.x),
    )));
    assert_eq!(peer_proposals(&n), vec![(f.x.0.clone(), false)]);
    let peer_records = n
        .wal
        .lock()
        .unwrap()
        .iter()
        .filter(
            |(r, _)| matches!(&r.msg, WalMessage::MsgInfo { peer_id, .. } if !peer_id.is_empty()),
        )
        .count();
    assert_eq!(peer_records, 1);
}

/// Without `only_internal_wal` every peer message is written before it is
/// handled, as before: the accepted proposal is not written twice.
#[test]
fn without_only_internal_wal_a_peer_proposal_is_written_once() {
    let f = Fixture::new(false);
    let mut n = f.node();
    n.tick_until(|cs| cs.round_state().step == RoundStep::Propose);
    n.deliver(ConsensusMessage::Proposal(f.x.0.clone()));
    assert_eq!(peer_proposals(&n), vec![(f.x.0.clone(), false)]);
}

/// The restarted node has the peer's proposal again, from the WAL. A WAL
/// written before this change has no peer proposals and replays as before:
/// the lock comes back, the proposal does not.
#[test]
fn a_restarted_node_has_the_accepted_peer_proposal_again() {
    let f = Fixture::new(true);
    f.lock_and_stop();
    let n = f.node();
    assert_eq!(n.cs.round_state().proposal.as_ref(), Some(&f.x.0));
    drop(n);

    {
        let mut disk = f.disk.lock().unwrap();
        let (msgs, _, err) = consensus::wal::decode_all(&disk);
        assert_eq!(err, None);
        let mut bytes = Vec::new();
        let mut dropped = 0;
        for m in &msgs {
            if matches!(&m.msg, WalMessage::MsgInfo { peer_id, .. } if !peer_id.is_empty()) {
                dropped += 1;
                continue;
            }
            bytes.extend(consensus::wal::encode(m).unwrap());
        }
        assert_eq!(dropped, 1, "the WAL had the peer proposal");
        *disk = bytes;
    }
    let n = f.node();
    let rs = n.cs.round_state();
    assert_eq!(rs.locked_round, 0);
    assert!(rs.proposal.is_none());
}

/// `TestRestoredLockRefetchedOnce`: a node restores its lock by ID and
/// asks the propagator for the block once, for the final lock: after a
/// relock at round 1 only that round, after an unlock nothing.
#[test]
fn a_restored_lock_is_refetched_once() {
    for relock in [true, false] {
        let f = Fixture::new(true);
        let mut n = f.node();
        f.lock_on_x(&mut n);
        Fixture::move_to_round_1(&mut n);
        if relock {
            let p = signed_proposal(proposer(1), 1, 0, block_id(&f.x));
            n.propose(&(p, f.x.1.clone()));
            n.votes(ours(), PREVOTE_TYPE, 1, &block_id(&f.x));
        } else {
            n.votes(ours(), PREVOTE_TYPE, 1, &BlockId::default());
            n.tick_until(|cs| cs.round_state().step == RoundStep::Precommit);
        }
        assert!(n.our_vote(PRECOMMIT_TYPE, 1).is_some());
        assert_eq!(n.cs.round_state().locked_round >= 0, relock);
        drop(n);

        let n = f.node();
        let rs = n.cs.round_state();
        let refetches = n.propagator.commitments.lock().unwrap().clone();
        if relock {
            assert_eq!(rs.locked_round, 1);
            assert!(rs.locked_block.is_none());
            assert_eq!(refetches, vec![(1, 1, f.x.1.header())]);
        } else {
            assert_eq!(rs.locked_round, -1);
            assert_eq!(refetches, Vec::new());
        }
    }
}

/// `TestRestartedLockRefetchesAndReproposes`: a restarted node asks for its
/// locked block, takes it when its parts arrive, shares it, and proposes it
/// again with its lock round as POL.
#[test]
fn a_restarted_lock_is_refetched_and_proposed_again() {
    let f = Fixture::new(true);
    f.lock_and_stop();

    let mut n = f.node();
    assert!(
        n.propagator
            .commitments
            .lock()
            .unwrap()
            .contains(&(1, 0, f.x.1.header()))
    );
    assert!(n.cs.round_state().locked_block.is_none());

    *n.propagator.held.lock().unwrap() = Some(f.x.clone());
    deliver_parts(&mut n, 0, &f.x.1);
    let rs = n.cs.round_state();
    assert_eq!(
        rs.locked_block_parts.as_ref().map(PartSet::header),
        Some(f.x.1.header())
    );
    assert_eq!(rs.valid_round, 0);
    assert!(shared(&n, 0, &f.x.1.header()));

    let p = next_own_proposal(&mut n, f.me);
    assert_eq!((p.block_id, p.pol_round), (block_id(&f.x), 0));
}

/// `TestRestartedLockFilledInLaterRound`: a node locked by ID whose
/// lock-round parts arrive only after it left that round fills the lock
/// and proposes it with its lock round as POL. A block the propagator
/// completed without passing its parts on is taken when the node proposes.
#[test]
fn a_restored_lock_is_filled_in_a_later_round() {
    for send in [true, false] {
        let f = Fixture::new(true);
        f.lock_and_stop();
        let mut n = f.node();
        Fixture::move_to_round_1(&mut n);
        let rs = n.cs.round_state();
        assert_eq!((rs.round, rs.locked_round), (1, 0));
        assert!(rs.locked_block.is_none());

        *n.propagator.held.lock().unwrap() = Some(f.x.clone());
        if send {
            deliver_parts(&mut n, 0, &f.x.1);
            assert_eq!(
                n.cs.round_state()
                    .locked_block_parts
                    .as_ref()
                    .map(PartSet::header),
                Some(f.x.1.header()),
                "the lock-round parts fill the lock"
            );
        }

        let p = next_own_proposal(&mut n, f.me);
        assert_eq!(
            (p.block_id, p.pol_round),
            (block_id(&f.x), 0),
            "send {send}"
        );
        let rs = n.cs.round_state();
        assert!(rs.locked_block.is_some());
        assert_eq!(rs.valid_round, 0);
        assert!(shared(&n, 0, &f.x.1.header()));
    }
}

/// `TestFillLockFromPropagatorChecksBlockID`: a lock held by ID takes the
/// propagator's lock-round block only if it is the locked block.
#[test]
fn a_restored_lock_is_not_filled_with_another_block() {
    let f = Fixture::new(true);
    f.lock_and_stop();
    let y = block_y();
    let mut n = f.node();
    Fixture::move_to_round_1(&mut n);
    // Round 0 at the propagator holds Y's parts, not X's.
    let mut at_round_0 = f.x.0.clone();
    at_round_0.block_id = block_id(&y);
    *n.propagator.held.lock().unwrap() = Some((at_round_0, y.1.clone()));
    deliver_parts(&mut n, 0, &y.1);
    let rs = n.cs.round_state();
    assert_eq!(rs.locked_round, 0);
    assert!(rs.locked_block.is_none());
    assert_eq!(rs.locked_block_id, block_id(&f.x));
}

/// `TestRestartedProposerReproposesLock`: a proposer locked on its own block
/// has the block back from its WAL and proposes it again.
#[test]
fn a_restarted_proposer_proposes_its_lock_again() {
    let me = proposer(0);
    let f = Fixture::new_as(me, true);
    let mut n = f.node();
    let proposed = n.propagator.clone();
    n.tick_until(|_| proposed.proposed.lock().unwrap().is_some());
    let own = proposed.proposed.lock().unwrap().clone().unwrap();
    n.votes(me, PREVOTE_TYPE, 0, &own.0.block_id);
    assert_eq!(n.cs.round_state().locked_round, 0);
    drop(n);

    let mut n = f.node();
    let rs = n.cs.round_state();
    assert_eq!(
        rs.locked_block_parts.as_ref().map(PartSet::header),
        Some(own.1.header())
    );
    assert_eq!(rs.valid_round, 0);
    // The restart gives the replayed round 0 proposal back to the
    // propagator (`reseedPropagator`); the next one is a new proposal.
    let reseeded = n.propagator.proposed.lock().unwrap().take().unwrap();
    assert_eq!(
        (reseeded.0.round, &reseeded.0.block_id),
        (0, &own.0.block_id)
    );
    let p = next_own_proposal(&mut n, me);
    assert!(p.round > 0);
    assert_eq!((p.block_id, p.pol_round), (own.0.block_id, 0));
}

/// Coordinator check on PR 3: the peer proposal replayed from the WAL is
/// the peer's. The restarted node neither signs it, nor sends it as its
/// own, nor gives it to the propagator as a proposal of its own. A
/// `LockInfo` for a later round that follows it in the WAL decides the
/// lock.
#[test]
fn a_replayed_peer_proposal_is_not_ours_and_leaves_the_later_lock() {
    let f = Fixture::new(true);
    let mut n = f.node();
    f.lock_on_x(&mut n);
    Fixture::move_to_round_1(&mut n);
    let y = block_y();
    n.propose(&y);
    // A polka for Y at round 1 releases X and locks Y.
    n.votes(ours(), PREVOTE_TYPE, 1, &block_id(&y));
    assert_eq!(n.our_vote(PRECOMMIT_TYPE, 1), Some(block_id(&y)));
    let written: Vec<_> = peer_proposals(&n).into_iter().map(|(p, _)| p).collect();
    assert_eq!(written, vec![f.x.0.clone(), y.0.clone()]);
    drop(n);

    let mut n = f.node();
    let rs = n.cs.round_state();
    assert_eq!(rs.round, 1);
    assert_eq!(rs.proposal.as_ref(), Some(&y.0));
    assert_eq!((rs.locked_round, &rs.locked_block_id), (1, &block_id(&y)));
    assert!(
        n.propagator.proposed.lock().unwrap().is_none(),
        "no proposal of ours was given to the propagator"
    );
    assert!(
        !n.propagator.added.lock().unwrap().iter().any(|a| a.3),
        "no block was given as our proposed block"
    );
    let sent_proposal = n.cs.take_events().into_iter().any(|e| {
        matches!(
            e,
            consensus::Event::Broadcast(ConsensusMessage::Proposal(_))
        )
    });
    assert!(!sent_proposal, "the replayed proposal was not sent as ours");
    // Nothing of the replay is written to the WAL again.
    assert_eq!(peer_proposals(&n), Vec::new());
    assert_eq!(n.lock_records(), Vec::new());
}

/// `TestFillLockFromPropagatorChecksBlockID`, "same hash, other tx bytes":
/// a block with the locked block's header (so its hash) but other
/// transactions has another part-set header, and does not fill the lock.
#[test]
fn a_restored_lock_is_not_filled_with_a_block_of_the_same_hash_and_other_txs() {
    let f = Fixture::new(true);
    f.lock_and_stop();
    let mut twin = ctypes::Block::decode(f.x.1.get_bytes().unwrap()).unwrap();
    let hash = twin.header.hash().unwrap();
    twin.data.txs.push(ctypes::Tx(b"forged".to_vec()));
    assert_eq!(twin.header.hash().unwrap(), hash, "same header, same hash");
    let twin_parts = twin
        .make_part_set(ctypes::part_set::BLOCK_PART_SIZE_BYTES)
        .unwrap();
    assert_ne!(twin_parts.header(), f.x.1.header());

    let mut n = f.node();
    Fixture::move_to_round_1(&mut n);
    *n.propagator.held.lock().unwrap() = Some((f.x.0.clone(), twin_parts.clone()));
    deliver_parts(&mut n, 0, &twin_parts);
    let rs = n.cs.round_state();
    assert!(rs.locked_block.is_none());
    assert_eq!(rs.locked_block_id, block_id(&f.x));
}

/// `TestRestartedLockFilledInLaterRound`, "in_replay" and
/// "round_1_proposal_complete": the replay ends in round 1 (round 0 ended
/// on a precommit timeout, which is in the WAL), or round 1 has a complete
/// proposal of another block. The lock-round parts still fill the lock,
/// and the node proposes it again.
#[test]
fn a_restored_lock_is_filled_after_a_replay_into_a_later_round() {
    for round_1_proposal in [false, true] {
        let f = Fixture::new(true);
        let mut n = f.node();
        f.lock_on_x(&mut n);
        // Two nil precommits and ours: round 1 starts on the precommit
        // timeout.
        let others: Vec<usize> = (0..4).filter(|&i| i != ours()).collect();
        for &i in &others[..2] {
            n.deliver(ConsensusMessage::Vote(vote(
                i,
                PRECOMMIT_TYPE,
                0,
                BlockId::default(),
            )));
        }
        n.tick_until(|cs| cs.round_state().round == 1);
        drop(n);

        let mut n = f.node();
        let rs = n.cs.round_state();
        assert_eq!((rs.round, rs.locked_round), (1, 0), "replayed into round 1");
        assert!(rs.locked_block.is_none());
        if round_1_proposal {
            let y = block_y();
            n.propose(&y);
            assert!(
                n.cs.round_state()
                    .proposal_block_parts
                    .as_ref()
                    .is_some_and(PartSet::is_complete)
            );
        }
        *n.propagator.held.lock().unwrap() = Some(f.x.clone());
        deliver_parts(&mut n, 0, &f.x.1);
        assert_eq!(
            n.cs.round_state()
                .locked_block_parts
                .as_ref()
                .map(PartSet::header),
            Some(f.x.1.header()),
            "round 1 proposal {round_1_proposal}"
        );
        let p = next_own_proposal(&mut n, f.me);
        assert_eq!((p.block_id, p.pol_round), (block_id(&f.x), 0));
    }
}

/// `TestRestartedProposerKeepsRelockRound`: a proposer that relocks its own
/// block at a later round restarts with the valid block at the relock
/// round, and uses it as POL when it proposes again.
#[test]
fn a_restarted_proposer_keeps_its_relock_round() {
    let me = proposer(0);
    let f = Fixture::new_as(me, true);
    let mut n = f.node();
    let proposed = n.propagator.clone();
    n.tick_until(|_| proposed.proposed.lock().unwrap().is_some());
    let own = proposed.proposed.lock().unwrap().clone().unwrap();
    let id = own.0.block_id.clone();
    n.votes(me, PREVOTE_TYPE, 0, &id);
    let others: Vec<usize> = (0..4).filter(|&i| i != me).collect();
    for &i in &others[..2] {
        n.deliver(ConsensusMessage::Vote(vote(
            i,
            PRECOMMIT_TYPE,
            0,
            BlockId::default(),
        )));
    }
    n.tick_until(|cs| cs.round_state().round == 1);
    let p1 = signed_proposal(proposer(1), 1, 0, id.clone());
    n.propose(&(p1, own.1.clone()));
    n.votes(me, PREVOTE_TYPE, 1, &id);
    let rs = n.cs.round_state();
    assert_eq!((rs.locked_round, rs.valid_round), (1, 1));
    drop(n);

    let mut n = f.node();
    let rs = n.cs.round_state();
    assert_eq!((rs.round, rs.locked_round, rs.valid_round), (1, 1, 1));
    // Drop the re-seed of the replayed round 0 proposal.
    n.propagator.proposed.lock().unwrap().take();
    let p = next_own_proposal(&mut n, me);
    assert_eq!((p.block_id, p.pol_round), (id, 1));
}

/// Codex review on #1059: while the lock-round block arrives part by part,
/// the fill does not copy the propagator's incomplete part set for each
/// part (`get_proposal` copies the whole set under the propagator's lock).
#[test]
fn an_incomplete_lock_round_block_is_not_copied_for_each_part() {
    // Six ~30 KiB txs: a block of several 64 KiB parts.
    let txs: Vec<Vec<u8>> = (0..6u8).map(|i| vec![i; 30_000]).collect();
    let f = Fixture {
        x: block_x_with(&txs),
        ..Fixture::new(true)
    };
    assert!(f.x.1.total() > 2, "parts: {}", f.x.1.total());
    f.lock_and_stop();
    let mut n = f.node();
    Fixture::move_to_round_1(&mut n);
    // The propagator holds X's round 0 part set with one part missing.
    let mut partial =
        PartSet::from_header(&f.x.1.header(), ctypes::part_set::BLOCK_PART_SIZE_BYTES);
    for i in 1..f.x.1.total() {
        partial
            .add_part(&f.x.1.get_part(i as usize).unwrap())
            .unwrap();
    }
    assert!(!partial.is_complete());
    *n.propagator.held.lock().unwrap() = Some((f.x.0.clone(), partial));
    n.propagator
        .get_proposal_calls
        .store(0, std::sync::atomic::Ordering::Relaxed);
    for i in 1..f.x.1.total() {
        n.cs.receive_propagated_part(1, 0, f.x.1.get_part(i as usize).unwrap());
    }
    assert!(n.cs.round_state().locked_block.is_none());
    assert_eq!(
        n.propagator
            .get_proposal_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        0,
        "no copy of an incomplete part set"
    );
    // Complete: copied once, and the lock is filled.
    *n.propagator.held.lock().unwrap() = Some(f.x.clone());
    n.cs.receive_propagated_part(1, 0, f.x.1.get_part(0).unwrap());
    assert!(n.cs.round_state().locked_block.is_some());
    assert_eq!(
        n.propagator
            .get_proposal_calls
            .load(std::sync::atomic::Ordering::Relaxed),
        1
    );
}

// ---------------------------------------------------------------------
// `useHeldBlock` (celestia-core v0.43.2): a polka or commit for a block the
// node holds as its locked or valid block takes that block, as if its parts
// had arrived, instead of fetching it. Ports of `replay_refetch_test.go`.

/// Fires due timeouts until height 2 or `limit` ticks.
fn tick_to_height_2(n: &mut Node) {
    for _ in 0..10 {
        if n.cs.round_state().height == 2 {
            return;
        }
        let Some(t) = n.cs.next_timeout() else {
            return;
        };
        *n.clock.lock().unwrap() = t;
        n.cs.tick();
        assert_eq!(n.cs.failure(), None);
    }
}

fn fetched(n: &Node, round: i32, psh: &PartSetHeader) -> bool {
    n.propagator
        .commitments
        .lock()
        .unwrap()
        .iter()
        .any(|(h, r, p)| (*h, *r) == (1, round) && p == psh)
}

/// Locked on X at round 0, X still held after a nil polka at round 1
/// released the lock: X is the valid block.
fn unlocked_holding_x(f: &Fixture) -> Node {
    let mut n = f.node();
    f.lock_on_x(&mut n);
    Fixture::move_to_round_1(&mut n);
    n.votes(ours(), PREVOTE_TYPE, 1, &BlockId::default());
    n.tick_until(|cs| cs.round_state().locked_round == -1);
    let rs = n.cs.round_state();
    assert_eq!(rs.valid_round, 0);
    assert_eq!(
        rs.valid_block_parts.as_ref().map(PartSet::header),
        Some(f.x.1.header())
    );
    n
}

/// The first round after round 1 whose proposer is not us.
fn later_round_not_ours() -> i32 {
    let mut r = 2;
    while proposer(r) == ours() {
        r += 1;
    }
    r
}

/// `TestPolkaOnHeldBlockPrevotesAtOnce`: round 1's proposal is X (POL 0),
/// whose parts never arrive, and we hold X as our locked block. The polka
/// for X makes X the proposal block, and we prevote at once, not on the
/// propose timeout.
#[test]
fn a_polka_on_a_held_block_prevotes_at_once() {
    let f = Fixture::new(true);
    let mut n = f.node();
    f.lock_on_x(&mut n);
    Fixture::move_to_round_1(&mut n);
    let p = signed_proposal(proposer(1), 1, 0, block_id(&f.x));
    n.deliver(ConsensusMessage::Proposal(p));
    assert!(n.cs.round_state().proposal.is_some());
    n.votes(ours(), PREVOTE_TYPE, 1, &block_id(&f.x));
    assert_eq!(
        n.our_vote(PREVOTE_TYPE, 1),
        Some(block_id(&f.x)),
        "prevoted X without waiting for the propose timeout"
    );
    assert!(!fetched(&n, 1, &f.x.1.header()), "X was not fetched");
}

/// `TestValidBlockUsedAfterUnlock`: after a nil polka released the lock on X,
/// X's polka and commit at a later round (no proposal, no parts sent) take
/// X from the valid block: the node precommits X on the polka and commits.
#[test]
fn a_valid_block_is_used_after_an_unlock() {
    for polka in [true, false] {
        let f = Fixture::new(true);
        let mut n = unlocked_holding_x(&f);
        let r = later_round_not_ours();
        if polka {
            n.votes(ours(), PREVOTE_TYPE, r, &block_id(&f.x));
        }
        n.votes(ours(), PRECOMMIT_TYPE, r, &block_id(&f.x));
        tick_to_height_2(&mut n);
        assert_eq!(n.cs.round_state().height, 2, "committed X (polka {polka})");
        assert!(!fetched(&n, r, &f.x.1.header()), "X was not fetched");
    }
}

/// `TestLockedBlockSharedWithPropagator`: a restarted proposer locked on its
/// own X shares X for round 0. On a polka for X at round 1, where Y is
/// proposed, it takes X as its valid block, shares it for round 1 without
/// fetching it, and precommits X.
#[test]
fn a_held_locked_block_is_shared_for_its_polka_round() {
    let me = proposer(0);
    let f = Fixture::new_as(me, true);
    let mut n = f.node();
    let proposed = n.propagator.clone();
    n.tick_until(|_| proposed.proposed.lock().unwrap().is_some());
    let own = proposed.proposed.lock().unwrap().clone().unwrap();
    let id = own.0.block_id.clone();
    let psh = id.part_set_header.clone();
    n.votes(me, PREVOTE_TYPE, 0, &id);
    drop(n);

    let mut n = f.node();
    assert!(shared(&n, 0, &psh));
    n.votes(me, PRECOMMIT_TYPE, 0, &BlockId::default());
    n.tick_until(|cs| cs.round_state().round == 1);
    let y = block_y();
    n.propose(&y);
    n.votes(me, PREVOTE_TYPE, 1, &id);
    let rs = n.cs.round_state();
    assert!(shared(&n, 1, &psh), "X shared for round 1");
    assert!(!fetched(&n, 1, &psh), "X not fetched for round 1");
    assert_eq!(rs.valid_round, 1);
    assert_eq!(
        rs.valid_block_parts.as_ref().map(PartSet::header),
        Some(psh)
    );
    assert_eq!(n.our_vote(PRECOMMIT_TYPE, 1), Some(id));
}

/// A commit at round 1 for our locked X, while Y is round 1's proposal,
/// commits X from the locked block without fetching it.
#[test]
fn a_commit_for_the_locked_block_uses_it() {
    let f = Fixture::new(true);
    let mut n = f.node();
    f.lock_on_x(&mut n);
    Fixture::move_to_round_1(&mut n);
    let y = block_y();
    n.propose(&y);
    n.votes(ours(), PRECOMMIT_TYPE, 1, &block_id(&f.x));
    tick_to_height_2(&mut n);
    assert_eq!(n.cs.round_state().height, 2);
    assert!(!fetched(&n, 1, &f.x.1.header()));
}

/// A held block is used only for its own block ID: a polka and a commit for
/// an ID with X's part-set header but another hash do not take the valid
/// block X. The node fetches that block, does not precommit X, and does not
/// commit.
#[test]
fn a_held_block_is_not_used_for_another_hash() {
    let f = Fixture::new(true);
    let mut n = unlocked_holding_x(&f);
    let other = BlockId {
        hash: vec![0x77; 32],
        part_set_header: f.x.1.header(),
    };
    let r = later_round_not_ours();
    n.votes(ours(), PREVOTE_TYPE, r, &other);
    n.votes(ours(), PRECOMMIT_TYPE, r, &other);
    tick_to_height_2(&mut n);
    let rs = n.cs.round_state();
    assert_eq!(rs.height, 1, "nothing committed");
    assert!(rs.proposal_block.is_none(), "X is not the proposal block");
    assert_eq!(rs.valid_round, 0, "the valid block is still X at round 0");
    assert!(
        fetched(&n, r, &other.part_set_header),
        "the block was fetched"
    );
    assert_ne!(n.our_vote(PRECOMMIT_TYPE, r), Some(block_id(&f.x)));
    assert_ne!(n.our_vote(PRECOMMIT_TYPE, r), Some(other));
}

// ---------------------------------------------------------------------
// The canonical proposal encoding rule (celestia-core v0.43): from app
// version 12 a node does not vote for a proposal block whose parts are not
// the block's canonical encoding. Ports of `consensus/state_test.go`.

/// A node with key `i` on a chain at `app_version`.
fn boot_at_version(i: usize, app_version: u64) -> Node {
    let mut genesis = genesis();
    genesis.consensus_params.version.app = app_version;
    let disk = Arc::new(Mutex::new(Vec::new()));
    boot_at(SharedPv::new(i), disk, true, &[], genesis)
}

/// Our node at `app_version`, in the propose step of round 0.
fn proposing_at_version(app_version: u64) -> Node {
    let mut n = boot_at_version(ours(), app_version);
    n.tick_until(|cs| cs.round_state().step == RoundStep::Propose);
    n
}

/// The round 0 proposer's block at `app_version`.
fn block_at_version(app_version: u64) -> (Proposal, PartSet) {
    let mut p0 = boot_at_version(proposer(0), app_version);
    let propagator = p0.propagator.clone();
    p0.tick_until(|_| propagator.proposed.lock().unwrap().is_some());
    propagator.proposed.lock().unwrap().clone().unwrap()
}

/// How a test encodes a block.
#[derive(Clone, Copy, Debug)]
enum Encoding {
    Canonical,
    /// Field 100, varint, value 1 after the block.
    TrailingUnknownField,
    /// The tag of field 1 (the header) as two bytes.
    NonMinimalTag,
}

/// The block of `x` proposed at `round` in `encoding`: the same block hash,
/// and another part-set header unless the encoding is canonical.
fn encoded(x: &(Proposal, PartSet), round: i32, encoding: Encoding) -> (Proposal, PartSet) {
    let canonical = x.1.get_bytes().unwrap();
    let bytes = match encoding {
        Encoding::Canonical => canonical.to_vec(),
        Encoding::TrailingUnknownField => [canonical, &[0xa0, 0x06, 0x01]].concat(),
        Encoding::NonMinimalTag => {
            assert_eq!(canonical[0], 0x0a);
            [&[0x8a, 0x00], &canonical[1..]].concat()
        }
    };
    let parts = PartSet::from_data(&bytes, ctypes::BLOCK_PART_SIZE_BYTES).unwrap();
    let id = BlockId {
        hash: x.0.block_id.hash.clone(),
        part_set_header: parts.header(),
    };
    (signed_proposal(proposer(round), round, -1, id), parts)
}

const NON_CANONICAL: [Encoding; 2] = [Encoding::TrailingUnknownField, Encoding::NonMinimalTag];

/// `TestCanonicalProposalEncodingRuleIsGatedOnAppVersion`,
/// `TestStateDoesNotLockNonCanonicalProposalBlock`,
/// `TestStateCommitsNonCanonicalProposalBlockBelowGate`: from app version 12
/// a node prevotes and precommits nil for a non-canonical block, and does
/// not lock on it or record it as the valid block. Below, it votes for it.
/// Either way it finalizes the block once +2/3 precommit it.
#[test]
fn a_non_canonical_block_gets_no_vote_from_app_version_12() {
    for app_version in [1, 11, 12, 13] {
        let x = block_at_version(app_version);
        for encoding in NON_CANONICAL {
            let rule = app_version >= 12;
            let name = format!("app version {app_version}, {encoding:?}");
            let p = encoded(&x, 0, encoding);
            let id = block_id(&p);
            assert_ne!(id, block_id(&x), "{name}");
            let voted = if rule { BlockId::default() } else { id.clone() };

            let mut n = proposing_at_version(app_version);
            n.propose(&p);
            assert_eq!(n.cs.round_state().proposal_block_non_canonical, rule);
            assert_eq!(n.our_vote(PREVOTE_TYPE, 0), Some(voted.clone()), "{name}");
            n.votes(ours(), PREVOTE_TYPE, 0, &id);
            assert_eq!(n.our_vote(PRECOMMIT_TYPE, 0), Some(voted), "{name}");
            let rs = n.cs.round_state();
            let round = if rule { -1 } else { 0 };
            assert_eq!((rs.locked_round, rs.valid_round), (round, round), "{name}");
            assert_eq!(rs.valid_block.is_none(), rule, "{name}");
            assert!(rs.proposal_block.is_some(), "{name}: kept for a commit");

            n.votes(ours(), PRECOMMIT_TYPE, 0, &id);
            tick_to_height_2(&mut n);
            assert_eq!(n.cs.round_state().height, 2, "{name}: finalized");
            assert!(!n.cs.round_state().proposal_block_non_canonical);
        }
    }
}

/// A canonically encoded block is voted for under the rule.
#[test]
fn a_canonical_block_is_voted_for_at_app_version_12() {
    let p = encoded(&block_at_version(12), 0, Encoding::Canonical);
    let mut n = proposing_at_version(12);
    n.propose(&p);
    assert!(!n.cs.round_state().proposal_block_non_canonical);
    assert_eq!(n.our_vote(PREVOTE_TYPE, 0), Some(block_id(&p)));
    n.votes(ours(), PREVOTE_TYPE, 0, &block_id(&p));
    assert_eq!(n.our_vote(PRECOMMIT_TYPE, 0), Some(block_id(&p)));
    assert_eq!(n.cs.round_state().valid_round, 0);
}

/// `TestNonCanonicalProposalBlockIsNotValidBlock` (`handleCompleteProposal`):
/// the block completes after its polka.
#[test]
fn a_non_canonical_block_completed_after_its_polka_is_not_the_valid_block() {
    let x = block_at_version(12);
    for encoding in NON_CANONICAL {
        let p = encoded(&x, 0, encoding);
        let mut n = proposing_at_version(12);
        n.votes(ours(), PREVOTE_TYPE, 0, &block_id(&p));
        n.deliver(ConsensusMessage::Proposal(p.0.clone()));
        deliver_parts(&mut n, 0, &p.1);
        let rs = n.cs.round_state();
        assert!(rs.proposal_block_non_canonical);
        assert_eq!((rs.locked_round, rs.valid_round), (-1, -1));
        assert_eq!(n.our_vote(PREVOTE_TYPE, 0), Some(BlockId::default()));
        assert_eq!(n.our_vote(PRECOMMIT_TYPE, 0), Some(BlockId::default()));
    }
}

/// `TestNonCanonicalProposalBlockIsFinalizedWhenCommitted`: the block
/// completes at the commit step, where no more votes are cast.
#[test]
fn a_non_canonical_block_completed_after_its_commit_is_finalized() {
    let p = encoded(&block_at_version(12), 0, Encoding::TrailingUnknownField);
    let mut n = proposing_at_version(12);
    n.votes(ours(), PRECOMMIT_TYPE, 0, &block_id(&p));
    assert_eq!(n.cs.round_state().step, RoundStep::Commit);
    deliver_parts(&mut n, 0, &p.1);
    tick_to_height_2(&mut n);
    assert_eq!(n.cs.round_state().height, 2);
}

/// `TestPolkaForValidBlockLocksItOverNonCanonicalProposalBlock`: a polka for
/// the valid block makes it the proposal block instead of a non-canonical
/// one, and the node precommits it.
#[test]
fn a_polka_for_the_valid_block_replaces_a_non_canonical_proposal() {
    let x = block_at_version(12);
    let mut n = proposing_at_version(12);
    n.propose(&x);
    n.votes(ours(), PREVOTE_TYPE, 0, &block_id(&x));
    Fixture::move_to_round_1(&mut n);
    // A nil polka at round 1 releases the lock; x stays the valid block.
    n.votes(ours(), PREVOTE_TYPE, 1, &BlockId::default());
    n.tick_until(|cs| cs.round_state().locked_round == -1);

    let r = later_round_not_ours();
    n.votes(ours(), PRECOMMIT_TYPE, r - 1, &BlockId::default());
    n.tick_until(|cs| {
        let rs = cs.round_state();
        rs.round == r && rs.step == RoundStep::Propose
    });
    n.propose(&encoded(&x, r, Encoding::TrailingUnknownField));
    assert!(n.cs.round_state().proposal_block_non_canonical);
    assert_eq!(n.our_vote(PREVOTE_TYPE, r), Some(BlockId::default()));

    n.votes(ours(), PREVOTE_TYPE, r, &block_id(&x));
    let rs = n.cs.round_state();
    assert!(!rs.proposal_block_non_canonical);
    assert_eq!((rs.locked_round, rs.valid_round), (r, r));
    assert_eq!(n.our_vote(PRECOMMIT_TYPE, r), Some(block_id(&x)));
}
