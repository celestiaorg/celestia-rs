//! The consensus state machine with Byzantine peers. One honest validator
//! with 70 % of the voting power runs the real `ConsensusState` (block
//! executor, stores, WAL, in-memory privval). The other three validators
//! (10 % each, so below one third together) are scripted by the input:
//! votes for any round and block, proposals, block parts (the node's own
//! parts replayed or changed, or made up), raw consensus messages, +2/3
//! claims, between timeouts of a simulated clock.
//!
//! Input: a list of operations, `[op, arguments...]` each (see
//! [`Node::step`]).
//!
//! Checked beyond "does not panic":
//! - no peer message causes a consensus failure (the node would stop);
//! - the node signs at most one block per height, round and type;
//! - heights are committed in order, and every commit the node stores
//!   passes `verify_commit` for the block it reports;
//! - the node still commits a new block when only timeouts follow the
//!   script: fewer than one third of the power cannot stop it.
#![no_main]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use consensus::{ConsensusConfig, ConsensusMessage, ConsensusState, Event, MemWal};
use ctypes::proto::abci;
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE, PROPOSAL_TYPE};
use ctypes::{BlockId, Part, PartSetHeader, Proposal, PubKey, Time, ValidatorSet, Vote};
use kvdb::MemBackend;
use libfuzzer_sys::fuzz_target;
use nodestore::genesis::GenesisValidator;
use nodestore::{
    AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, StateStore,
};

const CHAIN_ID: &str = "fuzz-consensus";
const START: i64 = 1_800_000_000;
/// The node, then the scripted validators.
const POWERS: [i64; 4] = [7, 1, 1, 1];
const MAX_OPS: usize = 48;
/// Timeouts the node may need to commit one more block.
const LIVENESS_TICKS: usize = 200;

#[derive(Debug, Default)]
struct App {
    height: i64,
    hash: Vec<u8>,
    pending: Option<(i64, Vec<u8>)>,
}

impl AppConn for App {
    fn info(&mut self) -> nodestore::Result<abci::ResponseInfo> {
        Ok(abci::ResponseInfo {
            last_block_height: self.height,
            last_block_app_hash: self.hash.clone(),
            app_version: 1,
            ..Default::default()
        })
    }
    fn init_chain(
        &mut self,
        _: abci::RequestInitChain,
    ) -> nodestore::Result<abci::ResponseInitChain> {
        self.hash = hash::sha256(b"genesis").to_vec();
        Ok(abci::ResponseInitChain {
            app_hash: self.hash.clone(),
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
        assert_eq!(req.height, self.height + 1, "block executed out of order");
        let mut buf = self.hash.clone();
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
        if let Some((height, hash)) = self.pending.take() {
            self.height = height;
            self.hash = hash;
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

impl<'a> Script<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (&first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }
    fn take(&mut self, len: usize) -> &'a [u8] {
        let (bytes, rest) = self.0.split_at(len.min(self.0.len()));
        self.0 = rest;
        bytes
    }
}

struct Node {
    cs: ConsensusState,
    mempool: Arc<mempool::TxPool>,
    global: Arc<Mutex<Time>>,
    validators: ValidatorSet,
    /// What the node signed: `(height, round, type)` to block keys.
    signed: BTreeMap<(i64, i32, i32), BTreeSet<Vec<u8>>>,
    /// The node's latest proposal and its block parts.
    proposal: Option<Proposal>,
    parts: Vec<(i64, i32, Part)>,
    committed: i64,
}

impl Node {
    fn new() -> Self {
        let doc = genesis();
        let blocks = BlockStore::new(Arc::new(MemBackend::new())).expect("block store");
        let states = StateStore::new(Arc::new(MemBackend::new()));
        let state = states.load_from_db_or_genesis(&doc).expect("state");
        let mempool = Arc::new(mempool::TxPool::new(
            mempool::MempoolConfig::celestia_app(),
            Arc::new(AcceptAll),
            0,
        ));
        let mut exec = BlockExecutor::new(
            states.clone(),
            blocks.clone(),
            Box::new(App::default()),
            mempool.clone(),
            Box::new(MemEvidencePool::new(states.clone(), blocks.clone())),
        );
        let now = Time::from_unix(START, 0);
        let state = Handshaker::new(states, state, blocks, &doc, now)
            .handshake(&mut exec)
            .expect("handshake");
        let validators = state.validators.clone();
        let global = Arc::new(Mutex::new(now));
        let clock = SimClock {
            global: global.clone(),
            busy: Time::ZERO,
        };
        let key = privval::FilePvKey::from_priv_key(private_key(0)).expect("key");
        // No files: the sign state lives in memory.
        let signer = privval::FilePv::new(key, None, None);
        let wal = MemWal::open(Arc::new(Mutex::new(Vec::new())), now).expect("wal");
        let mut cs = ConsensusState::new(
            ConsensusConfig::default(),
            state,
            exec,
            Box::new(wal),
            Box::new(clock),
            Some(Box::new(signer)),
        )
        .expect("consensus state");
        cs.start().expect("start");
        let mut node = Self {
            cs,
            mempool,
            global,
            validators,
            signed: BTreeMap::new(),
            proposal: None,
            parts: Vec::new(),
            committed: 0,
        };
        node.after();
        node
    }

    /// The index of scripted validator `who` (1 to 3) in the set.
    fn index_of(&self, who: usize) -> i32 {
        let address = public_key(who).address();
        let index = self
            .validators
            .validators
            .iter()
            .position(|v| v.address == address)
            .expect("a genesis validator");
        i32::try_from(index).expect("few validators")
    }

    fn block_choice(&self, choice: u8) -> BlockId {
        match choice % 4 {
            0 => BlockId::default(),
            // The node's own proposal.
            1 | 2 => self
                .proposal
                .as_ref()
                .map(|p| p.block_id.clone())
                .unwrap_or_default(),
            _ => BlockId {
                hash: vec![0xee; 32],
                part_set_header: PartSetHeader {
                    total: 1,
                    hash: vec![0xef; 32],
                },
            },
        }
    }

    /// The height and round a scripted message is for: the node's, or near.
    fn target(&self, near: u8) -> (i64, i32) {
        let state = self.cs.round_state();
        let height = match near & 0x0c {
            0x04 => state.height + 1,
            0x08 => state.height - 1,
            _ => state.height,
        };
        let round = (state.round + i32::from(near & 3) - 1).max(0);
        (height, round)
    }

    fn tick(&mut self) {
        if let Some(at) = self.cs.next_timeout() {
            let mut global = self.global.lock().expect("lock");
            if at > *global {
                *global = at;
            }
        }
        self.cs.tick();
        self.after();
    }

    /// One operation; `None` when the script ends.
    fn step(&mut self, script: &mut Script<'_>) -> Option<()> {
        let op = script.byte()?;
        match op % 8 {
            // The next timeout fires.
            0 | 1 => self.tick(),
            // A vote of a scripted validator.
            2 | 3 => {
                let who = 1 + usize::from(script.byte()?) % 3;
                let (height, round) = self.target(script.byte()?);
                let flaw = script.byte()?;
                let mut vote = Vote {
                    vote_type: if flaw & 1 == 0 {
                        PREVOTE_TYPE
                    } else {
                        PRECOMMIT_TYPE
                    },
                    height,
                    round,
                    block_id: self.block_choice(flaw >> 1),
                    timestamp: self.cs.clock_now(),
                    validator_address: public_key(who).address(),
                    validator_index: self.index_of(who),
                    ..Default::default()
                };
                let bytes = ctypes::canonical::vote_sign_bytes(CHAIN_ID, &vote.to_proto())
                    .expect("sign bytes");
                vote.signature = crypto::ed25519::sign(&private_key(who), &bytes)
                    .expect("sign")
                    .to_vec();
                match flaw >> 5 {
                    1 => vote.signature[3] ^= 1,
                    2 => vote.validator_index = self.index_of(0),
                    _ => {}
                }
                self.cs.receive_peer(ConsensusMessage::Vote(vote), "peer");
            }
            // A proposal of a scripted validator.
            4 => {
                let who = 1 + usize::from(script.byte()?) % 3;
                let (height, round) = self.target(script.byte()?);
                let flaw = script.byte()?;
                let mut proposal = Proposal {
                    msg_type: PROPOSAL_TYPE,
                    height,
                    round,
                    pol_round: i32::from(flaw & 3) - 1,
                    block_id: self.block_choice(1 + (flaw >> 2)),
                    timestamp: self.cs.clock_now(),
                    signature: Vec::new(),
                };
                let bytes = ctypes::canonical::proposal_sign_bytes(CHAIN_ID, &proposal.to_proto())
                    .expect("sign bytes");
                proposal.signature = crypto::ed25519::sign(&private_key(who), &bytes)
                    .expect("sign")
                    .to_vec();
                if flaw >> 6 == 1 {
                    proposal.signature[5] ^= 1;
                }
                self.cs
                    .receive_peer(ConsensusMessage::Proposal(proposal), "peer");
            }
            // A block part: one of the node's own, replayed or changed.
            5 => {
                let pick = usize::from(script.byte()?);
                let near = script.byte()?;
                let flaw = script.byte()?;
                let (mut height, mut round, mut part) =
                    self.parts.get(pick % self.parts.len().max(1)).cloned()?;
                if near & 0x10 != 0 {
                    (height, round) = self.target(near);
                }
                match flaw & 3 {
                    1 => {
                        let at = usize::from(flaw) % part.bytes.len().max(1);
                        if let Some(b) = part.bytes.get_mut(at) {
                            *b ^= 1;
                        }
                    }
                    2 => part.index = part.index.wrapping_add(1),
                    _ => {}
                }
                self.cs.receive_peer(
                    ConsensusMessage::BlockPart {
                        height,
                        round,
                        part,
                    },
                    "peer",
                );
            }
            // Any consensus message from the peer's bytes.
            6 => {
                let len = usize::from(script.byte()?);
                if let Ok(message) = ConsensusMessage::decode(script.take(len))
                    && message.validate_basic().is_ok()
                {
                    self.cs.receive_peer(message, "peer");
                }
            }
            // A +2/3 claim, or a transaction arrives.
            _ => {
                let choice = script.byte()?;
                if choice & 1 == 0 {
                    let (height, round) = self.target(choice >> 1);
                    let kind = if choice & 0x20 == 0 {
                        PREVOTE_TYPE
                    } else {
                        PRECOMMIT_TYPE
                    };
                    let block_id = self.block_choice(choice >> 6);
                    let _ = self
                        .cs
                        .set_peer_maj23(height, round, kind, "peer", &block_id);
                } else {
                    let _ = self
                        .mempool
                        .check_tx(&[b't', b'x', choice], mempool::TxInfo::default());
                    self.cs.txs_available();
                }
            }
        }
        self.after();
        Some(())
    }

    /// Checks what the node did since the last call.
    fn after(&mut self) {
        if let Some(failure) = self.cs.failure() {
            panic!("consensus failure: {failure}");
        }
        for event in self.cs.take_events() {
            match event {
                Event::Broadcast(ConsensusMessage::Vote(vote)) => {
                    let blocks = self
                        .signed
                        .entry((vote.height, vote.round, vote.vote_type))
                        .or_default();
                    blocks.insert(vote.block_id.key());
                    assert_eq!(blocks.len(), 1, "the node signed two votes: {vote}");
                }
                Event::Broadcast(ConsensusMessage::Proposal(proposal)) => {
                    let blocks = self
                        .signed
                        .entry((proposal.height, proposal.round, PROPOSAL_TYPE))
                        .or_default();
                    blocks.insert(proposal.block_id.key());
                    assert_eq!(blocks.len(), 1, "the node signed two proposals");
                    self.proposal = Some(proposal);
                    self.parts.clear();
                }
                Event::Broadcast(ConsensusMessage::BlockPart {
                    height,
                    round,
                    part,
                }) => {
                    if self.parts.len() < 4 {
                        self.parts.push((height, round, part));
                    }
                }
                Event::NewBlock {
                    height, block_id, ..
                } => {
                    assert_eq!(height, self.committed + 1, "heights out of order");
                    self.committed = height;
                    let commit = self
                        .cs
                        .block_store()
                        .load_seen_commit(height)
                        .expect("load")
                        .expect("a committed block has a seen commit");
                    ctypes::verify_commit(CHAIN_ID, &self.validators, &block_id, height, &commit)
                        .expect("the stored commit verifies");
                }
                _ => {}
            }
        }
    }
}

fn run(data: &[u8]) {
    let mut node = Node::new();
    let mut script = Script(data);
    for _ in 0..MAX_OPS {
        if node.step(&mut script).is_none() {
            break;
        }
    }
    // Only timeouts from here: the node holds +2/3 and must go on.
    let before = node.committed;
    for _ in 0..LIVENESS_TICKS {
        if node.committed > before {
            return;
        }
        node.tick();
    }
    panic!(
        "no block after height {before} in {LIVENESS_TICKS} timeouts (round {})",
        node.cs.round_state().round
    );
}

fuzz_target!(|data: &[u8]| run(data));
