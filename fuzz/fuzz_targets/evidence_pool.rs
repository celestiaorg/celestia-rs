//! The evidence pool and the evidence reactor with hostile peers. A node
//! with a signed six-block chain and four validators gets duplicate-vote
//! evidence from three peers and in proposed blocks, while blocks commit
//! and time passes (evidence expires after three blocks and three
//! seconds here).
//!
//! The evidence is made from real validator keys: valid, or wrong in one
//! way (a bad signature, a wrong power, equal block IDs, different rounds
//! or vote types, a wrong time, a key outside the validator set, a
//! height the node does not have, another chain). Peers also send raw
//! bytes.
//!
//! Input: a list of operations, `[op, a, b, c]` each (see [`run`]).
//!
//! Checked beyond "does not panic":
//! - evidence that is wrong in one way never verifies; valid evidence
//!   verifies unless it is too old;
//! - a peer message is accepted or refused as a model says: the pool
//!   skips known evidence and stops at the first invalid one;
//! - the pool holds only evidence that verified, each one time; its size
//!   is the number of pending items; a size limit is kept;
//! - committed evidence is not pending, is not taken again from a peer,
//!   and is refused in a later block; a block with one evidence two
//!   times is refused;
//! - the reactor sends a peer only evidence that verified, that decodes,
//!   and that is below the peer's height and not too old for it.
#![no_main]

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use ctypes::proto::abci;
use ctypes::proto::types as pb;
use ctypes::{
    BLOCK_ID_FLAG_COMMIT, BlockId, Commit, CommitSig, DuplicateVoteEvidence, Evidence,
    PartSetHeader, PubKey, Time, Vote,
};
use evidence::pool::Pool;
use evidence::reactor::{GossipPeer, Reactor, evidence_list_from_proto, evidence_list_to_proto};
use evidence::verify::verify;
use kvdb::MemBackend;
use libfuzzer_sys::fuzz_target;
use nodestore::genesis::GenesisValidator;
use nodestore::{
    AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, State, StateStore,
};
use prost::Message as _;

const CHAIN: i64 = 6;
const VALIDATORS: u8 = 4;
const PEERS: [&str; 3] = ["peer-a", "peer-b", "peer-c"];
const OPS_MAX: usize = 48;
/// Evidence parameters of the test chain.
const MAX_AGE_BLOCKS: i64 = 3;
const MAX_AGE_NANOS: i64 = 3_000_000_000;

/// The app of blocksync's own tests: the app hash chains the heights and
/// the txs.
#[derive(Debug, Default)]
struct TestApp {
    height: i64,
    hash: Vec<u8>,
    pending: Option<(i64, Vec<u8>)>,
}

impl AppConn for TestApp {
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

struct Key {
    private: crypto::ed25519::PrivateKeyBytes,
    public: PubKey,
}

fn key(i: u8) -> Key {
    let private = crypto::ed25519::private_key_from_seed(&[i + 1; 32]);
    let public = crypto::ed25519::public_key_from_private_key(&private).expect("key");
    Key {
        private,
        public: PubKey::Ed25519(public),
    }
}

fn genesis() -> GenesisDoc {
    let mut doc = GenesisDoc {
        genesis_time: Time::from_unix(1_700_000_000, 0),
        chain_id: "fuzz-chain".into(),
        initial_height: 1,
        consensus_params: {
            let mut params = ctypes::ConsensusParams::default_params();
            params.evidence.max_age_num_blocks = MAX_AGE_BLOCKS;
            params.evidence.max_age_duration = MAX_AGE_NANOS;
            params
        },
        validators: (0..VALIDATORS)
            .map(|i| GenesisValidator {
                address: Vec::new(),
                pub_key: key(i).public,
                power: 10,
                name: String::new(),
            })
            .collect(),
        app_hash: Vec::new(),
        app_state: b"{}".to_vec(),
    };
    doc.validate_and_complete(Time::ZERO).expect("genesis");
    doc
}

struct Node {
    exec: BlockExecutor,
    state: State,
    blocks: BlockStore,
    states: StateStore,
    mempool: Arc<mempool::TxPool>,
}

fn open_node(doc: &GenesisDoc) -> Node {
    let blocks = BlockStore::new(Arc::new(MemBackend::new())).expect("block store");
    let states = StateStore::new(Arc::new(MemBackend::new()));
    let state = states.load_from_db_or_genesis(doc).expect("state");
    let mempool = Arc::new(mempool::TxPool::new(
        mempool::MempoolConfig::celestia_app(),
        Arc::new(AcceptAll),
        0,
    ));
    let mut exec = BlockExecutor::new(
        states.clone(),
        blocks.clone(),
        Box::new(TestApp::default()),
        mempool.clone(),
        Box::new(MemEvidencePool::new(states.clone(), blocks.clone())),
    );
    let mut handshaker = Handshaker::new(
        states.clone(),
        state,
        blocks.clone(),
        doc,
        Time::from_unix(1_900_000_000, 0),
    );
    let state = handshaker.handshake(&mut exec).expect("handshake");
    Node {
        exec,
        state,
        blocks,
        states,
        mempool,
    }
}

fn sign_commit(state: &State, keys: &[Key], id: &BlockId, height: i64, time: Time) -> Commit {
    let signatures = state
        .validators
        .validators
        .iter()
        .enumerate()
        .map(|(i, validator)| {
            let key = keys
                .iter()
                .find(|k| k.public.address() == validator.address)
                .expect("a genesis validator");
            let index = i32::try_from(i).expect("few validators");
            let vote = Vote {
                vote_type: ctypes::vote::PRECOMMIT_TYPE,
                height,
                round: 0,
                block_id: id.clone(),
                timestamp: Time::from_unix(time.seconds + 1 + i64::from(index), 0),
                validator_address: validator.address.clone(),
                validator_index: index,
                ..Default::default()
            };
            let bytes = ctypes::canonical::vote_sign_bytes(&state.chain_id, &vote.to_proto())
                .expect("sign bytes");
            CommitSig {
                block_id_flag: BLOCK_ID_FLAG_COMMIT,
                validator_address: validator.address.clone(),
                timestamp: vote.timestamp,
                signature: crypto::ed25519::sign(&key.private, &bytes)
                    .expect("sign")
                    .to_vec(),
            }
        })
        .collect();
    Commit {
        height,
        round: 0,
        block_id: id.clone(),
        signatures,
    }
}

impl Node {
    fn produce(&mut self, keys: &[Key]) {
        let height = self.state.last_block_height + 1;
        self.mempool
            .check_tx(
                format!("tx-{height}").as_bytes(),
                mempool::TxInfo::default(),
            )
            .expect("check tx");
        let proposer = self
            .state
            .validators
            .get_proposer()
            .expect("proposer")
            .address;
        let last_commit = if self.state.last_block_height == 0 {
            ctypes::ExtendedCommit::default()
        } else {
            self.blocks
                .load_seen_commit(self.state.last_block_height)
                .expect("load")
                .expect("seen commit")
                .wrapped_extended_commit()
        };
        let state = self.state.clone();
        let (mut block, parts) = self
            .exec
            .create_proposal_block(height, &state, &last_commit, proposer)
            .expect("proposal block");
        let id = nodestore::execution::block_id_of(&mut block, &parts);
        let commit = sign_commit(&state, keys, &id, height, block.header.time);
        self.blocks
            .save_block(&mut block, &parts, &commit)
            .expect("save");
        self.state = self
            .exec
            .apply_verified_block(&state, id, &mut block)
            .expect("apply");
    }
}

/// The honest chain, shared by all runs: the pool only reads these stores.
struct Chain {
    blocks: BlockStore,
    states: StateStore,
    /// The state after the last block.
    state: State,
}

fn chain() -> &'static Mutex<Chain> {
    static CHAIN_DATA: OnceLock<Mutex<Chain>> = OnceLock::new();
    CHAIN_DATA.get_or_init(|| {
        let genesis = genesis();
        let keys: Vec<Key> = (0..VALIDATORS).map(key).collect();
        let mut node = open_node(&genesis);
        for _ in 0..CHAIN {
            node.produce(&keys);
        }
        Mutex::new(Chain {
            blocks: node.blocks.clone(),
            states: node.states.clone(),
            state: node.state.clone(),
        })
    })
}

/// A peer of the reactor: records what it is sent.
struct TestPeer {
    id: &'static str,
    height: Mutex<Option<i64>>,
    sent: Mutex<Vec<(Option<i64>, Vec<u8>)>>,
    full: Mutex<bool>,
}

impl GossipPeer for TestPeer {
    fn id(&self) -> String {
        self.id.into()
    }
    fn is_running(&self) -> bool {
        true
    }
    fn consensus_height(&self) -> Option<i64> {
        *self.height.lock().expect("height")
    }
    fn send(&self, msg: Vec<u8>) -> bool {
        if *self.full.lock().expect("full") {
            return false;
        }
        let height = self.consensus_height();
        self.sent.lock().expect("sent").push((height, msg));
        true
    }
}

/// Duplicate-vote evidence of validator `a % 4` at height `b`, wrong as
/// `variant` says (0: valid). Returns it with "must not verify".
fn make(chain: &Chain, a: u8, b: u8, variant: u8) -> Option<(Evidence, bool)> {
    let variant = variant % 11;
    let mut height = 1 + i64::from(b % 8) % CHAIN;
    let vals = chain.states.load_validators(height).ok()?;
    let meta = chain.blocks.load_block_meta(height).ok()??;
    let signer = if variant == 8 {
        key(VALIDATORS + 1)
    } else {
        key(a % VALIDATORS)
    };
    let address = signer.public.address();
    let index = vals
        .get_by_address(&address)
        .map_or(0, |(i, _)| i32::try_from(i).unwrap_or(0));
    let chain_id = if variant == 10 {
        "other-chain"
    } else {
        chain.state.chain_id.as_str()
    };
    if variant == 9 {
        height = CHAIN + 3;
    }
    let vote = |block: BlockId, round: i32, kind: i32, corrupt: bool| {
        let mut v = Vote {
            vote_type: kind,
            height,
            round,
            block_id: block,
            timestamp: Time::from_unix(meta.header.time.seconds + i64::from(a), 0),
            validator_address: address.clone(),
            validator_index: index,
            ..Default::default()
        };
        let bytes =
            ctypes::canonical::vote_sign_bytes(chain_id, &v.to_proto()).expect("sign bytes");
        v.signature = crypto::ed25519::sign(&signer.private, &bytes)
            .expect("sign")
            .to_vec();
        if corrupt {
            v.signature[usize::from(a) % 64] ^= 1 << (b % 8);
        }
        v
    };
    let other = BlockId {
        hash: vec![a | 1; 32],
        part_set_header: PartSetHeader {
            total: 1,
            hash: vec![b; 32],
        },
    };
    let round = i32::from(a >> 6);
    let kind = if a & 4 == 0 {
        ctypes::vote::PREVOTE_TYPE
    } else {
        ctypes::vote::PRECOMMIT_TYPE
    };
    let first = vote(meta.block_id.clone(), round, kind, false);
    let second = match variant {
        4 => vote(meta.block_id.clone(), round, kind, false),
        5 => vote(other, round + 1, kind, false),
        6 => vote(other, round, kind ^ 3, false),
        _ => vote(other, round, kind, variant == 1),
    };
    // `DuplicateVoteEvidence::new` needs the validator; evidence of a
    // stranger takes the values of validator 0.
    let lookup = if variant == 8 {
        let mut known = first.clone();
        known.validator_address = key(0).public.address();
        known
    } else {
        first.clone()
    };
    let mut ev = DuplicateVoteEvidence::new(lookup, second, meta.header.time, &vals).ok()?;
    if variant == 8 {
        // Put the stranger's vote back in the place `new` gave it.
        if ev
            .vote_a
            .as_ref()
            .is_some_and(|v| v.block_id == first.block_id)
        {
            ev.vote_a = Some(first);
        } else {
            ev.vote_b = Some(first);
        }
    }
    match variant {
        2 => ev.validator_power += 1,
        3 => ev.total_voting_power += 1,
        7 => ev.timestamp = Time::from_unix(ev.timestamp.seconds + 1, 0),
        _ => {}
    }
    Some((Evidence::DuplicateVote(ev), variant != 0))
}

struct Model {
    pool: Pool,
    state: State,
    /// Hashes of evidence that verified at some time.
    verified: BTreeSet<Vec<u8>>,
    committed: Vec<Evidence>,
}

impl Model {
    /// Runs `verify` as the pool will, and checks it against what the
    /// generator knows.
    fn verifies(&mut self, chain: &Chain, ev: &Evidence, wrong: bool) -> bool {
        let result = verify(&self.state, ev, &chain.blocks, &chain.states);
        match &result {
            Ok(()) => {
                assert!(!wrong, "wrong evidence verified");
                self.verified.insert(ev.hash());
            }
            Err(e) => assert!(wrong || e.contains("too old"), "valid evidence: {e}"),
        }
        result.is_ok()
    }

    fn check(&self) {
        let (pending, _) = self.pool.pending_evidence(-1);
        assert_eq!(self.pool.size() as usize, pending.len(), "size is wrong");
        let mut hashes = BTreeSet::new();
        for ev in &pending {
            let hash = ev.hash();
            assert!(
                self.verified.contains(&hash),
                "unverified evidence is pending"
            );
            assert!(self.pool.is_pending(ev));
            assert!(!self.pool.is_committed(ev), "pending and committed");
            assert!(hashes.insert(hash), "evidence is pending two times");
        }
        for ev in &self.committed {
            assert!(self.pool.is_committed(ev), "committed evidence was lost");
            assert!(!self.pool.is_pending(ev), "committed evidence is pending");
        }
    }
}

fn run(data: &[u8]) {
    let chain = chain()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let pool = Pool::with_state(
        Arc::new(MemBackend::new()),
        chain.states.clone(),
        chain.blocks.clone(),
        chain.state.clone(),
    )
    .expect("pool");
    let reactor = Reactor::new(pool.clone());
    let peers: Vec<Arc<TestPeer>> = PEERS
        .iter()
        .map(|id| {
            Arc::new(TestPeer {
                id,
                height: Mutex::new(None),
                sent: Mutex::new(Vec::new()),
                full: Mutex::new(false),
            })
        })
        .collect();
    let mut model = Model {
        pool,
        state: chain.state.clone(),
        verified: BTreeSet::new(),
        committed: Vec::new(),
    };
    let mut now = Instant::now();
    let mut buffered = false;

    for op in data.chunks_exact(4).take(OPS_MAX) {
        let [kind, a, b, c] = [op[0], op[1], op[2], op[3]];
        match kind % 9 {
            // A peer sends one or two pieces of evidence.
            0 | 1 => {
                let mut list = Vec::new();
                let mut expect_ok = true;
                let picks = [(a, b, c), (b, a, c >> 4)];
                for (x, y, variant) in &picks[..1 + usize::from(kind % 9)] {
                    let Some((ev, wrong)) = make(&chain, *x, *y, *variant) else {
                        continue;
                    };
                    let known = model.pool.is_pending(&ev)
                        || model.pool.is_committed(&ev)
                        || list.contains(&ev);
                    if expect_ok && !known {
                        expect_ok = model.verifies(&chain, &ev, wrong);
                    }
                    list.push(ev);
                }
                let Ok(proto) = evidence_list_to_proto(&list) else {
                    continue;
                };
                let got = reactor.receive_bytes(PEERS[usize::from(c % 3)], &proto.encode_to_vec());
                assert_eq!(got.is_ok(), expect_ok, "peer evidence: {got:?}");
                if expect_ok {
                    for ev in &list {
                        assert!(model.pool.is_pending(ev) || model.pool.is_committed(ev));
                    }
                }
            }
            // A peer sends bytes.
            2 => {
                let start = usize::from(a) % data.len();
                let end = (start + usize::from(b)).min(data.len());
                let bytes = &data[start..end];
                // Whatever decodes is evidence the generator did not make:
                // note what verifies, so the pool may hold it.
                if let Ok(list) = ctypes::gogo_decode::<pb::EvidenceList>(bytes)
                    && let Ok(list) = evidence_list_from_proto(&list)
                {
                    for ev in &list {
                        if verify(&model.state, ev, &chain.blocks, &chain.states).is_ok() {
                            model.verified.insert(ev.hash());
                        }
                    }
                }
                let _ = reactor.receive_bytes(PEERS[usize::from(c % 3)], bytes);
            }
            // A proposed block carries evidence.
            3 => {
                let mut list = Vec::new();
                let mut expect_ok = true;
                for (x, y, variant) in [(a, b, c & 15), (b, a, c >> 4), (a, b, c & 15)]
                    .into_iter()
                    .take(1 + usize::from(a % 3))
                {
                    let Some((ev, wrong)) = make(&chain, x, y, variant) else {
                        continue;
                    };
                    if expect_ok {
                        if !model.pool.is_pending(&ev) {
                            expect_ok =
                                !model.pool.is_committed(&ev) && model.verifies(&chain, &ev, wrong);
                        }
                        expect_ok = expect_ok && !list.contains(&ev);
                    }
                    list.push(ev);
                }
                let got = model.pool.check_evidence(&list);
                assert_eq!(got.is_ok(), expect_ok, "block evidence: {got:?}");
            }
            // A block commits, with some pending evidence in it.
            4 | 5 => {
                let (pending, _) = model.pool.pending_evidence(-1);
                let take = if kind % 9 == 4 {
                    0
                } else {
                    (1 + usize::from(a % 2)).min(pending.len())
                };
                let committed: Vec<Evidence> = pending.into_iter().take(take).collect();
                model.state.last_block_height += 1 + i64::from(b % 3);
                model.state.last_block_time =
                    Time::from_unix(model.state.last_block_time.seconds + i64::from(c % 4), 0);
                model.pool.update(&model.state, &committed);
                for ev in &committed {
                    assert!(model.pool.is_committed(ev));
                    assert!(model.pool.add_evidence(ev.clone()).is_ok());
                    assert!(!model.pool.is_pending(ev), "committed evidence came back");
                    assert!(
                        model.pool.check_evidence(std::slice::from_ref(ev)).is_err(),
                        "a block may carry committed evidence"
                    );
                }
                model.committed.extend(committed);
                if buffered {
                    // Consensus reports votes it has checked; the pool makes
                    // evidence of them without a new check.
                    for ev in model.pool.pending_evidence(-1).0 {
                        model.verified.insert(ev.hash());
                    }
                    buffered = false;
                }
            }
            // Consensus reports two conflicting votes it has seen.
            6 => {
                if let Some((Evidence::DuplicateVote(ev), false)) = make(&chain, a, b, 0)
                    && let (Some(x), Some(y)) = (ev.vote_a, ev.vote_b)
                {
                    model.pool.report_conflicting_votes(x, y);
                    buffered = true;
                }
            }
            // A size limit for the evidence of a new block.
            7 => {
                let max = i64::from(a) * i64::from(b);
                let (list, size) = model.pool.pending_evidence(max);
                assert!(size <= max, "{size} bytes of evidence for a limit of {max}");
                assert!(list.iter().all(|ev| model.pool.is_pending(ev)));
                assert_eq!(list.is_empty(), size == 0);
            }
            // The reactor's gossip routines.
            _ => {
                let peer = &peers[usize::from(a % 3)];
                match b % 5 {
                    0 => reactor.add_gossip_peer(peer.clone()),
                    1 => reactor.remove_gossip_peer(peer.id),
                    2 => *peer.height.lock().expect("height") = Some(i64::from(c % 16)),
                    3 => *peer.full.lock().expect("full") = c & 1 == 1,
                    _ => now += Duration::from_millis(u64::from(c) * 50),
                }
                reactor.gossip_step(now);
            }
        }
        model.check();
    }

    for peer in &peers {
        for (height, msg) in peer.sent.lock().expect("sent").iter() {
            let list = ctypes::gogo_decode::<pb::EvidenceList>(msg).expect("sent list decodes");
            let list = evidence_list_from_proto(&list).expect("sent evidence decodes");
            assert_eq!(list.len(), 1);
            let ev = &list[0];
            assert!(
                model.verified.contains(&ev.hash()),
                "sent unverified evidence"
            );
            let height = height.expect("no evidence for a peer without a height");
            assert!(
                ev.height() < height,
                "evidence of height {} sent to a peer at height {height}",
                ev.height()
            );
            assert!(
                height - ev.height() <= MAX_AGE_BLOCKS,
                "evidence of height {} sent to a peer at height {height}",
                ev.height()
            );
        }
    }
}

fuzz_target!(|data: &[u8]| run(data));
