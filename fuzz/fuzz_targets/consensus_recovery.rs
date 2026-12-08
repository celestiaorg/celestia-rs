//! Crash recovery of a validator: the write-ahead log, the block and state
//! stores, the app and the signer after a crash, with a damaged WAL tail.
//!
//! One validator with 70 % of the voting power runs the real
//! `ConsensusState` and commits blocks on a simulated clock. The input
//! decides when it crashes (unsynced WAL writes are lost), how the WAL
//! bytes on disk are damaged before the restart (cut, bit flips, garbage,
//! zeroed ranges), and what happens between crashes. The signer's
//! last-sign state survives, as its file does.
//!
//! Input: a list of operations, `[op, arguments...]` each (see
//! [`run`]).
//!
//! Checked beyond "does not panic":
//! - across all restarts, the node signs at most one block per height,
//!   round and type (no double signing);
//! - a restart on an undamaged WAL always succeeds, and the node then
//!   commits a new block when only timeouts follow;
//! - a height is never committed with two different blocks, and every
//!   commit the node stores passes `verify_commit`;
//! - no restart ends in a consensus failure: a damaged WAL is repaired or
//!   the start is refused with an error.
#![no_main]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use consensus::{ConsensusConfig, ConsensusMessage, ConsensusState, Event, MemWal};
use ctypes::proto::abci;
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE, PROPOSAL_TYPE};
use ctypes::{BlockId, PubKey, Time, ValidatorSet, Vote};
use kvdb::{KvBackend, MemBackend};
use libfuzzer_sys::fuzz_target;
use nodestore::genesis::GenesisValidator;
use nodestore::{
    AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, StateStore,
};
use privval::{FilePv, PrivValidator};

const CHAIN_ID: &str = "fuzz-recovery";
const START: i64 = 1_800_000_000;
/// The node, then the scripted validators.
const POWERS: [i64; 4] = [7, 1, 1, 1];
const MAX_OPS: usize = 40;
const MAX_CRASHES: usize = 3;
/// Timeouts the node may need to commit one more block.
const LIVENESS_TICKS: usize = 200;

/// The app's committed state: it survives a crash.
type AppDisk = Arc<Mutex<(i64, Vec<u8>)>>;

#[derive(Debug)]
struct App {
    disk: AppDisk,
    pending: Option<(i64, Vec<u8>)>,
}

impl AppConn for App {
    fn info(&mut self) -> nodestore::Result<abci::ResponseInfo> {
        let (height, hash) = self.disk.lock().expect("lock").clone();
        Ok(abci::ResponseInfo {
            last_block_height: height,
            last_block_app_hash: hash,
            app_version: 1,
            ..Default::default()
        })
    }
    fn init_chain(
        &mut self,
        _: abci::RequestInitChain,
    ) -> nodestore::Result<abci::ResponseInitChain> {
        let hash = hash::sha256(b"genesis").to_vec();
        self.disk.lock().expect("lock").1.clone_from(&hash);
        Ok(abci::ResponseInitChain {
            app_hash: hash,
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
        req: abci::RequestProcessProposal,
    ) -> nodestore::Result<abci::ResponseProcessProposal> {
        let txs: Vec<ctypes::Tx> = req.txs.iter().cloned().map(ctypes::Tx).collect();
        let status = if req.data_root_hash == ctypes::txs_hash(&txs) {
            abci::response_process_proposal::ProposalStatus::Accept
        } else {
            abci::response_process_proposal::ProposalStatus::Reject
        };
        Ok(abci::ResponseProcessProposal {
            status: status.into(),
        })
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> nodestore::Result<abci::ResponseFinalizeBlock> {
        let (height, hash) = self.disk.lock().expect("lock").clone();
        assert_eq!(req.height, height + 1, "block executed out of order");
        let mut buf = hash;
        buf.extend_from_slice(&req.height.to_be_bytes());
        for tx in &req.txs {
            buf.extend_from_slice(tx);
        }
        let app_hash = hash::sha256(&buf).to_vec();
        self.pending = Some((req.height, app_hash.clone()));
        Ok(abci::ResponseFinalizeBlock {
            tx_results: vec![abci::ExecTxResult::default(); req.txs.len()],
            app_hash,
            ..Default::default()
        })
    }
    fn commit(&mut self) -> nodestore::Result<abci::ResponseCommit> {
        if let Some(pending) = self.pending.take() {
            *self.disk.lock().expect("lock") = pending;
        }
        Ok(abci::ResponseCommit::default())
    }
}

struct AcceptAll;

impl mempool::AppConnMempool for AcceptAll {
    fn check_tx(&self, _: abci::RequestCheckTx) -> Result<abci::ResponseCheckTx, String> {
        Ok(abci::ResponseCheckTx {
            gas_wanted: 1,
            ..Default::default()
        })
    }
    fn query_sequence(&self, _: &[u8]) -> Result<u64, String> {
        Ok(0)
    }
}

/// The simulated clock: the script moves `global`; a wait inside
/// consensus (the delayed precommit) moves this node's own time.
struct SimClock {
    global: Arc<Mutex<Time>>,
    busy: Time,
}

impl consensus::Clock for SimClock {
    fn now(&self) -> Time {
        let global = *self.global.lock().expect("lock");
        if self.busy > global {
            self.busy
        } else {
            global
        }
    }
    fn sleep_until(&mut self, t: Time) -> bool {
        if t > self.busy {
            self.busy = t;
        }
        true
    }
}

fn private_key(i: usize) -> crypto::ed25519::PrivateKeyBytes {
    crypto::ed25519::private_key_from_seed(&[u8::try_from(i).expect("small") + 21; 32])
}

fn public_key(i: usize) -> PubKey {
    PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(&private_key(i)).expect("key"))
}

fn genesis() -> GenesisDoc {
    let mut doc = GenesisDoc {
        genesis_time: Time::from_unix(START, 0),
        chain_id: CHAIN_ID.into(),
        initial_height: 1,
        consensus_params: ctypes::ConsensusParams::default_params(),
        validators: POWERS
            .iter()
            .enumerate()
            .map(|(i, power)| GenesisValidator {
                address: Vec::new(),
                pub_key: public_key(i),
                power: *power,
                name: format!("v{i}"),
            })
            .collect(),
        app_hash: Vec::new(),
        app_state: b"{}".to_vec(),
    };
    doc.validate_and_complete(Time::ZERO).expect("genesis");
    doc
}

struct Script<'a>(&'a [u8]);

impl Script<'_> {
    fn byte(&mut self) -> Option<u8> {
        let (&first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }
}

/// The signer, with its last-sign state kept across restarts (the state
/// file of a real signer).
struct DurableSigner(Arc<Mutex<FilePv>>);

impl PrivValidator for DurableSigner {
    fn pub_key(&self) -> privval::Result<PubKey> {
        self.0.lock().expect("lock").pub_key()
    }
    fn sign_vote(
        &mut self,
        chain_id: &str,
        vote: &mut ctypes::proto::types::Vote,
    ) -> privval::Result<()> {
        self.0.lock().expect("lock").sign_vote(chain_id, vote)
    }
    fn sign_proposal(
        &mut self,
        chain_id: &str,
        proposal: &mut ctypes::proto::types::Proposal,
    ) -> privval::Result<()> {
        self.0
            .lock()
            .expect("lock")
            .sign_proposal(chain_id, proposal)
    }
}

/// What survives a crash.
struct Disks {
    genesis: GenesisDoc,
    blocks: Arc<dyn KvBackend>,
    states: Arc<dyn KvBackend>,
    app: AppDisk,
    wal: Arc<Mutex<Vec<u8>>>,
    signer: Arc<Mutex<FilePv>>,
    global: Arc<Mutex<Time>>,
}

struct Running {
    cs: ConsensusState,
    mempool: Arc<mempool::TxPool>,
}

impl Disks {
    fn new() -> Self {
        let key = privval::FilePvKey::from_priv_key(private_key(0)).expect("key");
        Self {
            genesis: genesis(),
            blocks: Arc::new(MemBackend::new()),
            states: Arc::new(MemBackend::new()),
            app: AppDisk::default(),
            wal: Arc::new(Mutex::new(Vec::new())),
            // No files: the sign state lives in this value.
            signer: Arc::new(Mutex::new(FilePv::new(key, None, None))),
            global: Arc::new(Mutex::new(Time::from_unix(START, 0))),
        }
    }

    /// Starts the node from what is on disk. `Err`: the node refuses to
    /// start.
    fn boot(&self) -> Result<Running, String> {
        let blocks = BlockStore::new(self.blocks.clone()).expect("block store");
        let states = StateStore::new(self.states.clone());
        let state = states
            .load_from_db_or_genesis(&self.genesis)
            .expect("state");
        let height = self.app.lock().expect("lock").0;
        let mempool = Arc::new(mempool::TxPool::new(
            mempool::MempoolConfig::celestia_app(),
            Arc::new(AcceptAll),
            height,
        ));
        let app = App {
            disk: self.app.clone(),
            pending: None,
        };
        let mut exec = BlockExecutor::new(
            states.clone(),
            blocks.clone(),
            Box::new(app),
            mempool.clone(),
            Box::new(MemEvidencePool::new(states.clone(), blocks.clone())),
        );
        let now = *self.global.lock().expect("lock");
        // The stores and the app are intact: the handshake must work.
        let state = Handshaker::new(states, state, blocks, &self.genesis, now)
            .handshake(&mut exec)
            .expect("handshake");
        let clock = SimClock {
            global: self.global.clone(),
            busy: Time::ZERO,
        };
        let wal = MemWal::open(self.wal.clone(), now).map_err(|e| e.to_string())?;
        let mut cs = ConsensusState::new(
            ConsensusConfig::default(),
            state,
            exec,
            Box::new(wal),
            Box::new(clock),
            Some(Box::new(DurableSigner(self.signer.clone()))),
        )?;
        cs.start()?;
        Ok(Running { cs, mempool })
    }

    /// Damages the WAL bytes on disk. Returns whether they changed.
    fn damage(&self, kind: u8, a: u8, b: u8) -> bool {
        let mut wal = self.wal.lock().expect("lock");
        let before = wal.clone();
        let len = wal.len();
        let wide = usize::from(a) | usize::from(b) << 8;
        match kind % 5 {
            // A torn tail.
            0 => wal.truncate(len.saturating_sub(usize::from(a) % 64 + 1)),
            // A flipped bit near the end.
            1 if len > 0 => {
                let at = len - 1 - wide % len.min(512);
                wal[at] ^= 1 << (b % 8);
            }
            // Bytes that are not a record after the last record.
            2 => wal.extend(std::iter::repeat_n(b, usize::from(a) % 48 + 1)),
            // Only a prefix is left.
            3 => wal.truncate(wide % (len + 1)),
            // A zeroed range.
            4 if len > 0 => {
                let at = wide % len;
                let end = (at + 8).min(len);
                wal[at..end].fill(0);
            }
            _ => {}
        }
        *wal != before
    }
}

/// What the node did, over all boots.
#[derive(Default)]
struct Record {
    /// `(height, round, type)` to the block keys the node signed.
    signed: BTreeMap<(i64, i32, i32), BTreeSet<Vec<u8>>>,
    commits: BTreeMap<i64, BlockId>,
    proposal: Option<BlockId>,
}

impl Record {
    fn after(&mut self, running: &mut Running, validators: &ValidatorSet) {
        if let Some(failure) = running.cs.failure() {
            panic!("consensus failure: {failure}");
        }
        for event in running.cs.take_events() {
            match event {
                Event::Broadcast(ConsensusMessage::Vote(vote)) => {
                    let blocks = self
                        .signed
                        .entry((vote.height, vote.round, vote.vote_type))
                        .or_default();
                    blocks.insert(vote.block_id.key());
                    assert_eq!(blocks.len(), 1, "DOUBLE SIGN: two votes: {vote}");
                }
                Event::Broadcast(ConsensusMessage::Proposal(proposal)) => {
                    let blocks = self
                        .signed
                        .entry((proposal.height, proposal.round, PROPOSAL_TYPE))
                        .or_default();
                    blocks.insert(proposal.block_id.key());
                    assert_eq!(blocks.len(), 1, "DOUBLE SIGN: two proposals");
                    self.proposal = Some(proposal.block_id);
                }
                Event::NewBlock {
                    height, block_id, ..
                } => {
                    if let Some(known) = self.commits.get(&height) {
                        assert_eq!(known, &block_id, "two blocks committed at {height}");
                    } else {
                        let last = self.commits.keys().next_back().copied().unwrap_or(0);
                        assert_eq!(height, last + 1, "heights out of order");
                        self.commits.insert(height, block_id.clone());
                    }
                    let commit = running
                        .cs
                        .block_store()
                        .load_seen_commit(height)
                        .expect("load")
                        .expect("a committed block has a seen commit");
                    ctypes::verify_commit(CHAIN_ID, validators, &block_id, height, &commit)
                        .expect("the stored commit verifies");
                }
                _ => {}
            }
        }
    }
}

fn tick(disks: &Disks, running: &mut Running) {
    if let Some(at) = running.cs.next_timeout() {
        let mut global = disks.global.lock().expect("lock");
        if at > *global {
            *global = at;
        }
    }
    running.cs.tick();
}

fn run(data: &[u8]) -> Option<()> {
    let disks = Disks::new();
    let mut record = Record::default();
    let mut running = disks.boot().expect("the first start");
    let validators = running.cs.state().validators.clone();
    record.after(&mut running, &validators);
    let mut damaged = false;
    let mut crashes = 0;

    let mut script = Script(data);
    for _ in 0..MAX_OPS {
        let Some(op) = script.byte() else { break };
        match op % 8 {
            0..=3 => tick(&disks, &mut running),
            // A transaction arrives.
            4 => {
                let _ = running
                    .mempool
                    .check_tx(&[b't', b'x', op], mempool::TxInfo::default());
                running.cs.txs_available();
            }
            // A vote of another validator (a peer record in the WAL).
            5 => {
                let flaw = script.byte()?;
                let who = 1 + usize::from(flaw) % 3;
                let state = running.cs.round_state();
                let address = public_key(who).address();
                let index = validators
                    .validators
                    .iter()
                    .position(|v| v.address == address)
                    .expect("a genesis validator");
                let mut vote = Vote {
                    vote_type: if flaw & 4 == 0 {
                        PREVOTE_TYPE
                    } else {
                        PRECOMMIT_TYPE
                    },
                    height: state.height,
                    round: state.round,
                    block_id: if flaw & 8 == 0 {
                        BlockId::default()
                    } else {
                        record.proposal.clone().unwrap_or_default()
                    },
                    timestamp: running.cs.clock_now(),
                    validator_address: address,
                    validator_index: i32::try_from(index).expect("few validators"),
                    ..Default::default()
                };
                let bytes = ctypes::canonical::vote_sign_bytes(CHAIN_ID, &vote.to_proto())
                    .expect("sign bytes");
                vote.signature = crypto::ed25519::sign(&private_key(who), &bytes)
                    .expect("sign")
                    .to_vec();
                running
                    .cs
                    .receive_peer(ConsensusMessage::Vote(vote), "peer");
            }
            // A crash, with or without damage to the WAL, then a restart.
            _ => {
                if crashes == MAX_CRASHES {
                    continue;
                }
                crashes += 1;
                let (kind, a, b) = (script.byte()?, script.byte()?, script.byte()?);
                // Writes that were not synced are lost with the process.
                drop(running);
                if op % 8 == 6 {
                    damaged |= disks.damage(kind, a, b);
                }
                running = match disks.boot() {
                    Ok(running) => running,
                    Err(e) => {
                        assert!(damaged, "the node refused to start on an intact WAL: {e}");
                        return None;
                    }
                };
            }
        }
        record.after(&mut running, &validators);
    }
    if damaged {
        // The signer may refuse to sign again what a lost WAL record
        // covered; other validators would then move the round on.
        return None;
    }
    let before = record.commits.len();
    for _ in 0..LIVENESS_TICKS {
        if record.commits.len() > before {
            return Some(());
        }
        tick(&disks, &mut running);
        record.after(&mut running, &validators);
    }
    panic!(
        "no new block after {before} in {LIVENESS_TICKS} timeouts (round {})",
        running.cs.round_state().round
    );
}

fuzz_target!(|data: &[u8]| {
    let _ = run(data);
});
