//! Block sync with hostile peers. A fresh node syncs a signed chain of
//! [`CHAIN`] blocks (four validators, built once) from three peers whose
//! messages the input scripts: honest blocks, blocks mixed from several
//! heights, blocks with flipped bytes, raw bytes, status and no-block
//! responses, in any order, with pool ticks and sync steps between them.
//!
//! This runs what a block-sync peer reaches after message decoding:
//! `Reactor::receive_bytes`, the block pool, `Block::from_proto`, part set
//! and block ID, `verify_commit` with the next block's commit,
//! `validate_block`, the save and the execution.
//!
//! Input: a list of operations, `[op, arguments...]` each (see [`run`]).
//!
//! Checked beyond "does not panic":
//! - a sync step never returns an error (the node would stop: block sync
//!   ends the run on it);
//! - every block the node applies is the honest block of that height (same
//!   block ID, same app hash), whatever the peers sent.
#![no_main]

use std::sync::{Arc, Mutex, OnceLock, Weak};
use std::time::{Duration, Instant};

use blocksync::reactor::Network;
use blocksync::{Reactor, ReactorOptions};
use celestia_core_proto::tendermint::blocksync as bcproto;
use ctypes::proto::abci;
use ctypes::{BLOCK_ID_FLAG_COMMIT, BlockId, Commit, CommitSig, PubKey, Time, Vote};
use kvdb::MemBackend;
use libfuzzer_sys::fuzz_target;
use nodestore::genesis::GenesisValidator;
use nodestore::{
    AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, State, StateStore,
};
use prost::Message as _;

/// Blocks of the honest chain. The last one cannot be applied: its commit
/// is in the block after it.
const CHAIN: i64 = 6;
const VALIDATORS: u8 = 4;
const PEERS: [&str; 3] = ["peer-a", "peer-b", "peer-c"];
const MAX_OPS: usize = 64;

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
        consensus_params: ctypes::ConsensusParams::default_params(),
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

/// The honest chain: what an honest peer answers for each height.
struct Honest {
    genesis: GenesisDoc,
    /// `BlockResponse` of height `i + 1`.
    responses: Vec<bcproto::BlockResponse>,
    ids: Vec<BlockId>,
    app_hashes: Vec<Vec<u8>>,
}

fn honest() -> &'static Honest {
    static CHAIN_DATA: OnceLock<Honest> = OnceLock::new();
    CHAIN_DATA.get_or_init(|| {
        let genesis = genesis();
        let keys: Vec<Key> = (0..VALIDATORS).map(key).collect();
        let mut node = open_node(&genesis);
        for _ in 0..CHAIN {
            node.produce(&keys);
        }
        let mut honest = Honest {
            genesis,
            responses: Vec::new(),
            ids: Vec::new(),
            app_hashes: Vec::new(),
        };
        for height in 1..=CHAIN {
            let block = node
                .blocks
                .load_block(height)
                .expect("load")
                .expect("block");
            let meta = node
                .blocks
                .load_block_meta(height)
                .expect("load")
                .expect("meta");
            let result = node
                .states
                .load_finalize_block_response(height)
                .expect("load")
                .expect("result");
            honest.responses.push(bcproto::BlockResponse {
                block: Some(block.to_proto().expect("block proto")),
                ext_commit: None,
            });
            honest.ids.push(meta.block_id);
            honest.app_hashes.push(result.app_hash);
        }
        honest
    })
}

/// Records what the reactor sends and removes the peers it disconnects.
#[derive(Default)]
struct Net {
    /// Weak: the reactor owns this network.
    reactor: Mutex<Weak<Reactor>>,
}

impl Network for Net {
    fn try_send(&self, _: &str, _: Vec<u8>) -> bool {
        true
    }
    fn broadcast(&self, _: Vec<u8>) {}
    fn stop_peer_for_error(&self, peer: &str, _: &str) {
        let reactor = self.reactor.lock().expect("lock").upgrade();
        if let Some(reactor) = reactor {
            reactor.pool().remove_peer(peer);
        }
    }
    fn peer_range(&self, _: &str, _: i64, _: i64) {}
    fn want_height(&self, _: i64) {}
    fn discovery_starved(&self, _: bool) {}
}

fn message(sum: bcproto::message::Sum) -> Vec<u8> {
    bcproto::Message { sum: Some(sum) }.encode_to_vec()
}

fn response(block: bcproto::BlockResponse) -> Vec<u8> {
    message(bcproto::message::Sum::BlockResponse(block))
}

struct Script<'a>(&'a [u8]);

impl Script<'_> {
    fn byte(&mut self) -> Option<u8> {
        let (&first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }
    fn peer(&mut self) -> Option<&'static str> {
        Some(PEERS[usize::from(self.byte()?) % PEERS.len()])
    }
    /// An index into the honest chain.
    fn height(&mut self) -> Option<usize> {
        Some(usize::from(self.byte()?) % honest().responses.len())
    }
}

fn run(data: &[u8]) -> Option<()> {
    let chain = honest();
    let mut node = open_node(&chain.genesis);
    let options = ReactorOptions {
        // One thread: the look-ahead and the writer threads change no check.
        pipeline: false,
        ..ReactorOptions::default()
    };
    let reactor = Arc::new(
        Reactor::new(
            &node.state,
            node.blocks.clone(),
            node.states.clone(),
            0,
            options,
        )
        .expect("reactor"),
    );
    let net = Arc::new(Net::default());
    *net.reactor.lock().expect("lock") = Arc::downgrade(&reactor);
    reactor.set_network(net);
    let pool = Arc::clone(reactor.pool());
    pool.set_height(1);
    let start = Instant::now();
    pool.start(start);
    // The pool waits `PEER_CONN_WAIT` before it asks for blocks.
    let mut clock = start + blocksync::pool::PEER_CONN_WAIT;
    let mut state = node.state.clone();
    let chain_id = state.chain_id.clone();
    let mut synced = 0u64;

    let mut script = Script(data);
    for _ in 0..MAX_OPS {
        let op = script.byte()?;
        match op % 8 {
            // A peer reports its range.
            0 => {
                let peer = script.peer()?;
                let base = i64::from(script.byte()? % 4);
                let height = i64::from(script.byte()? % 12);
                let status = bcproto::StatusResponse { height, base };
                let _ = reactor.receive_bytes(
                    peer,
                    &message(bcproto::message::Sum::StatusResponse(status)),
                );
            }
            // Time passes: the pool makes and retries requests.
            1 => {
                clock += Duration::from_millis(u64::from(script.byte()?) * 20);
                pool.tick(clock);
            }
            // The honest block.
            2 => {
                let peer = script.peer()?;
                let height = script.height()?;
                let _ = reactor.receive_bytes(peer, &response(chain.responses[height].clone()));
            }
            // A block mixed from two honest blocks.
            3 => {
                let peer = script.peer()?;
                let mut mixed = chain.responses[script.height()?].clone();
                let other = chain.responses[script.height()?].block.clone()?;
                let block = mixed.block.as_mut()?;
                match script.byte()? % 4 {
                    0 => block.header = other.header,
                    1 => block.data = other.data,
                    2 => block.evidence = other.evidence,
                    _ => block.last_commit = other.last_commit,
                }
                let _ = reactor.receive_bytes(peer, &response(mixed));
            }
            // An honest block with one byte changed.
            4 => {
                let peer = script.peer()?;
                let mut bytes = response(chain.responses[script.height()?].clone());
                let offset = usize::from(script.byte()?) << 8 | usize::from(script.byte()?);
                let len = bytes.len();
                bytes[offset % len] ^= script.byte()?.max(1);
                let _ = reactor.receive_bytes(peer, &bytes);
            }
            // Any bytes.
            5 => {
                let peer = script.peer()?;
                let len = usize::from(script.byte()?).min(script.0.len());
                let (bytes, rest) = script.0.split_at(len);
                script.0 = rest;
                let _ = reactor.receive_bytes(peer, bytes);
            }
            // A peer says it does not have a block.
            6 => {
                let peer = script.peer()?;
                let height = i64::from(script.byte()? % 12);
                let no_block = bcproto::NoBlockResponse { height };
                let _ = reactor.receive_bytes(
                    peer,
                    &message(bcproto::message::Sum::NoBlockResponse(no_block)),
                );
            }
            // One step of the sync loop.
            _ => {
                let before = state.last_block_height;
                let applied = reactor
                    .try_sync_one(&mut state, &mut node.exec, &chain_id, synced)
                    .expect("block sync stops the node on this error");
                if applied {
                    synced += 1;
                    assert_eq!(state.last_block_height, before + 1);
                    let index = usize::try_from(before).expect("height");
                    let meta = node
                        .blocks
                        .load_block_meta(before + 1)
                        .expect("load")
                        .expect("an applied block is stored");
                    assert_eq!(meta.block_id, chain.ids[index], "applied another block");
                    assert_eq!(state.app_hash, chain.app_hashes[index]);
                } else {
                    assert_eq!(state.last_block_height, before);
                }
            }
        }
    }
    Some(())
}

fuzz_target!(|data: &[u8]| {
    let _ = run(data);
});
