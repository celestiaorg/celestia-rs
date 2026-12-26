//! Store, execution and handshake tests (ports of the Go `store_test.go`,
//! `state/execution_test.go`, `state/store_test.go` and the
//! `consensus/replay_test.go` handshake matrix) with a deterministic
//! in-memory application.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use ctypes::proto::abci;
use ctypes::{
    BLOCK_ID_FLAG_COMMIT, BlockId, Commit, CommitSig, ExtendedCommit, PubKey, Time, Vote,
};
use kvdb::{BackendKind, DbOptions, MemBackend, WriteBatch};
use prost::Message as _;
use serde::Deserialize;

use super::*;
use crate::genesis::GenesisValidator;

/// The committed part of the test app (survives "crashes").
#[derive(Debug, Default, Clone)]
pub(crate) struct AppDisk {
    pub height: i64,
    pub hash: Vec<u8>,
}

/// Deterministic app: app hash = sha256(prev || height || txs); scripted
/// validator / param updates.
#[derive(Debug)]
pub(crate) struct TestApp {
    pub disk: Arc<Mutex<AppDisk>>,
    pending: Option<AppDisk>,
    /// height -> validator updates returned by FinalizeBlock.
    pub val_updates: Vec<(i64, Vec<abci::ValidatorUpdate>)>,
    /// height -> consensus param updates.
    pub param_updates: Vec<(i64, ctypes::proto::types::ConsensusParams)>,
    /// Calls of FinalizeBlock (for replay assertions).
    pub finalized: Arc<Mutex<Vec<i64>>>,
    /// Time FinalizeBlock and Commit take (timing tests).
    pub finalize_delay: std::time::Duration,
    pub commit_delay: std::time::Duration,
    /// `min-retain-blocks`: Commit asks to keep this many blocks (0: all).
    pub retain_blocks: i64,
    /// The per-block limits that Info and FinalizeBlock report.
    pub block_limits: Option<abci::BlockLimits>,
}

impl TestApp {
    pub(crate) fn new(disk: Arc<Mutex<AppDisk>>) -> Self {
        Self {
            disk,
            pending: None,
            val_updates: Vec::new(),
            param_updates: Vec::new(),
            finalized: Arc::new(Mutex::new(Vec::new())),
            finalize_delay: std::time::Duration::ZERO,
            commit_delay: std::time::Duration::ZERO,
            retain_blocks: 0,
            block_limits: None,
        }
    }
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
        timeout_precommit: d(3, 0),
        timeout_precommit_delta: d(0, 500_000_000),
        timeout_commit: d(0, 500_000_000),
        delayed_precommit_timeout: d(2, 100_000_000),
        dynamic_timeout_commit: None,
    }
}

impl AppConn for TestApp {
    fn info(&mut self) -> Result<abci::ResponseInfo> {
        let d = self.disk.lock().unwrap().clone();
        Ok(abci::ResponseInfo {
            last_block_height: d.height,
            last_block_app_hash: d.hash,
            app_version: 1,
            block_limits: self.block_limits,
            ..Default::default()
        })
    }
    fn init_chain(&mut self, _: abci::RequestInitChain) -> Result<abci::ResponseInitChain> {
        let h = hash::sha256(b"genesis").to_vec();
        self.disk.lock().unwrap().hash.clone_from(&h);
        Ok(abci::ResponseInitChain {
            app_hash: h,
            timeout_info: Some(timeouts()),
            ..Default::default()
        })
    }
    fn prepare_proposal(
        &mut self,
        req: abci::RequestPrepareProposal,
    ) -> Result<abci::ResponsePrepareProposal> {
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
    ) -> Result<abci::ResponseProcessProposal> {
        Ok(abci::ResponseProcessProposal {
            status: abci::response_process_proposal::ProposalStatus::Accept.into(),
        })
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> Result<abci::ResponseFinalizeBlock> {
        std::thread::sleep(self.finalize_delay);
        let prev = self.disk.lock().unwrap().clone();
        assert_eq!(req.height, prev.height + 1, "app asked to skip a height");
        self.finalized.lock().unwrap().push(req.height);
        let mut buf = prev.hash.clone();
        buf.extend_from_slice(&req.height.to_be_bytes());
        for t in &req.txs {
            buf.extend_from_slice(t);
        }
        let hash = hash::sha256(&buf).to_vec();
        self.pending = Some(AppDisk {
            height: req.height,
            hash: hash.clone(),
        });
        Ok(abci::ResponseFinalizeBlock {
            tx_results: req
                .txs
                .iter()
                .map(|t| abci::ExecTxResult {
                    code: 0,
                    data: t.clone(),
                    gas_used: 7,
                    ..Default::default()
                })
                .collect(),
            validator_updates: self
                .val_updates
                .iter()
                .find(|(h, _)| *h == req.height)
                .map(|(_, u)| u.clone())
                .unwrap_or_default(),
            consensus_param_updates: self
                .param_updates
                .iter()
                .find(|(h, _)| *h == req.height)
                .map(|(_, u)| u.clone()),
            app_hash: hash,
            timeout_info: Some(timeouts()),
            block_limits: self.block_limits,
            ..Default::default()
        })
    }
    fn commit(&mut self) -> Result<abci::ResponseCommit> {
        std::thread::sleep(self.commit_delay);
        if let Some(p) = self.pending.take() {
            *self.disk.lock().unwrap() = p;
        }
        let height = self.disk.lock().unwrap().height;
        Ok(abci::ResponseCommit {
            retain_height: if self.retain_blocks > 0 {
                (height - self.retain_blocks).max(0)
            } else {
                0
            },
        })
    }
}

/// kvstore-like CheckTx for the mempool connection: accepts everything.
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

pub(crate) struct Key {
    priv_key: crypto::ed25519::PrivateKeyBytes,
    pub pub_key: PubKey,
}

pub(crate) fn key(i: u8) -> Key {
    let pk = crypto::ed25519::private_key_from_seed(&[i; 32]);
    let pubk = crypto::ed25519::public_key_from_private_key(&pk).unwrap();
    Key {
        priv_key: pk,
        pub_key: PubKey::Ed25519(pubk),
    }
}

pub(crate) fn genesis(n: u8) -> GenesisDoc {
    let mut g = GenesisDoc {
        genesis_time: Time::from_unix(1_700_000_000, 0),
        chain_id: "test-chain".into(),
        initial_height: 1,
        consensus_params: ctypes::ConsensusParams::default_params(),
        validators: (0..n)
            .map(|i| GenesisValidator {
                address: Vec::new(),
                pub_key: key(i).pub_key,
                power: 10,
                name: String::new(),
            })
            .collect(),
        app_hash: Vec::new(),
        app_state: b"{}".to_vec(),
    };
    g.validate_and_complete(Time::ZERO).unwrap();
    g
}

pub(crate) struct Node {
    pub exec: BlockExecutor,
    pub state: State,
    pub keys: Vec<Key>,
    pub pool: Arc<mempool::TxPool>,
    pub genesis_doc: GenesisDoc,
}

fn sign_commit(state: &State, keys: &[Key], block_id: &BlockId, height: i64, t: Time) -> Commit {
    let mut sigs = Vec::new();
    for (i, v) in state.validators.validators.iter().enumerate() {
        let k = keys
            .iter()
            .find(|k| k.pub_key.address() == v.address)
            .unwrap();
        let vote = Vote {
            vote_type: ctypes::vote::PRECOMMIT_TYPE,
            height,
            round: 0,
            block_id: block_id.clone(),
            timestamp: Time::from_unix(t.seconds + 1 + i64::try_from(i).unwrap(), 0),
            validator_address: v.address.clone(),
            validator_index: i32::try_from(i).unwrap(),
            ..Default::default()
        };
        let sb = ctypes::canonical::vote_sign_bytes(&state.chain_id, &vote.to_proto()).unwrap();
        let sig = crypto::ed25519::sign(&k.priv_key, &sb).unwrap();
        sigs.push(CommitSig {
            block_id_flag: BLOCK_ID_FLAG_COMMIT,
            validator_address: v.address.clone(),
            timestamp: vote.timestamp,
            signature: sig.to_vec(),
        });
    }
    Commit {
        height,
        round: 0,
        block_id: block_id.clone(),
        signatures: sigs,
    }
}

pub(crate) fn open_node(
    bdb: Arc<dyn kvdb::KvBackend>,
    sdb: Arc<dyn kvdb::KvBackend>,
    app: TestApp,
    n: u8,
) -> Node {
    let genesis_doc = genesis(n);
    let bs = BlockStore::new(bdb).unwrap();
    let ss = StateStore::new(sdb);
    let state = ss.load_from_db_or_genesis(&genesis_doc).unwrap();
    let pool: Arc<mempool::TxPool> = Arc::new(mempool::TxPool::new(
        mempool::MempoolConfig::celestia_app(),
        Arc::new(AcceptAll),
        state.last_block_height,
    ));
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(app),
        pool.clone(),
        Box::new(MemEvidencePool::new(ss.clone(), bs.clone())),
    );
    let mut hs = Handshaker::new(
        ss,
        state,
        bs,
        &genesis_doc,
        Time::from_unix(1_900_000_000, 0),
    );
    let state = hs.handshake(&mut exec).unwrap();
    Node {
        exec,
        state,
        keys: (0..n).map(key).collect(),
        pool,
        genesis_doc,
    }
}

/// How far `produce` gets before "crashing".
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Stop {
    Complete,
    /// Block saved, nothing executed.
    AfterSaveBlock,
    /// FinalizeBlock + Commit on the app, state not saved.
    AfterAppCommit,
}

impl Node {
    fn last_ext_commit(&self) -> ExtendedCommit {
        let h = self.state.last_block_height;
        if h == 0 {
            return ExtendedCommit::default();
        }
        self.exec
            .block_store
            .load_seen_commit(h)
            .unwrap()
            .unwrap()
            .wrapped_extended_commit()
    }

    pub(crate) fn produce(&mut self, stop: Stop) {
        let height = self.state.last_block_height + 1;
        self.pool
            .check_tx(
                format!("tx-{height}").as_bytes(),
                mempool::TxInfo::default(),
            )
            .unwrap();
        let proposer = self.state.validators.get_proposer().unwrap().address;
        let lec = self.last_ext_commit();
        let state = self.state.clone();
        let (mut block, parts) = self
            .exec
            .create_proposal_block(height, &state, &lec, proposer)
            .unwrap();
        let now = Time::from_unix(1_900_000_000, 0);
        self.exec.validate_block(&state, &mut block, now).unwrap();
        assert!(self.exec.process_proposal(&mut block, &state).unwrap());
        let bid = execution::block_id_of(&mut block, &parts);
        let seen = sign_commit(&state, &self.keys, &bid, height, block.header.time);
        self.exec
            .block_store
            .save_block(&mut block, &parts, &seen)
            .unwrap();
        match stop {
            Stop::AfterSaveBlock => return,
            Stop::AfterAppCommit => {
                // Run the app part of ApplyBlock only (response saved,
                // app committed, state not saved).
                let last_vals = self.exec.state_store.load_validators(height - 1).ok();
                let ci = match last_vals {
                    Some(v) if height > 1 => {
                        execution::build_last_commit_info(&block, &v, 1).unwrap()
                    }
                    _ => abci::CommitInfo::default(),
                };
                let req = execution::finalize_request(&mut block, ci);
                let resp = self.exec.app().finalize_block(req).unwrap();
                self.exec
                    .state_store
                    .save_finalize_block_response(height, &resp)
                    .unwrap();
                self.exec.app().commit().unwrap();
                return;
            }
            Stop::Complete => {}
        }
        self.state = self
            .exec
            .apply_verified_block(&state, bid, &mut block)
            .unwrap();
    }
}

fn mem() -> Arc<dyn kvdb::KvBackend> {
    Arc::new(MemBackend::new())
}

#[test]
fn finalize_block_response_retention_survives_store_reopen() {
    let retained_db = mem();
    let retained = StateStore::new(Arc::clone(&retained_db));
    let first = abci::ResponseFinalizeBlock {
        app_hash: vec![1; 32],
        ..Default::default()
    };
    let second = abci::ResponseFinalizeBlock {
        app_hash: vec![2; 32],
        ..Default::default()
    };
    retained.save_finalize_block_response(1, &first).unwrap();
    retained.save_finalize_block_response(2, &second).unwrap();
    let reopened = StateStore::new(retained_db);
    assert_eq!(
        reopened.load_finalize_block_response(1).unwrap(),
        Some(first)
    );
    assert_eq!(
        reopened.load_finalize_block_response(2).unwrap(),
        Some(second.clone())
    );

    let discarded_db = mem();
    let mut discarded = StateStore::new(Arc::clone(&discarded_db));
    discarded.discard_abci_responses = true;
    discarded
        .save_finalize_block_response(1, &abci::ResponseFinalizeBlock::default())
        .unwrap();
    discarded.save_finalize_block_response(2, &second).unwrap();
    let reopened = StateStore::new(discarded_db);
    assert_eq!(reopened.load_finalize_block_response(1).unwrap(), None);
    assert_eq!(
        reopened.load_finalize_block_response(2).unwrap(),
        Some(second)
    );
}

#[test]
fn apply_hook_runs_after_finalize_block_and_before_the_block_is_persisted() {
    // Block sync joins its concurrent block save in this hook: nothing of
    // the block (FinalizeBlock response, app Commit, state) may be
    // persisted before it returned.
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let app = TestApp::new(disk.clone());
    let finalized = app.finalized.clone();
    let mut node = open_node(mem(), mem(), app, 4);
    node.produce(Stop::Complete);
    node.produce(Stop::AfterSaveBlock);
    let state = node.state.clone();
    let bs = node.exec.block_store.clone();
    let ss = node.exec.state_store.clone();
    let mut block = bs.load_block(2).unwrap().unwrap();
    let bid = bs.load_block_meta(2).unwrap().unwrap().block_id;

    // a failing hook: the app executed the block, nothing was persisted
    let err = node
        .exec
        .apply_verified_block_with(&state, bid.clone(), &mut block, &mut || {
            Err(crate::Error::new("save failed"))
        })
        .unwrap_err();
    assert!(err.to_string().contains("save failed"), "{err}");
    assert_eq!(*finalized.lock().unwrap(), vec![1, 2]);
    assert_eq!(disk.lock().unwrap().height, 1);
    assert_eq!(ss.load().unwrap().unwrap().last_block_height, 1);
    assert!(ss.load_finalize_block_response(2).unwrap().is_none());

    // a passing hook sees the same, then the block is committed
    let mut calls = 0;
    let new_state = node
        .exec
        .apply_verified_block_with(&state, bid, &mut block, &mut || {
            calls += 1;
            assert_eq!(*finalized.lock().unwrap(), vec![1, 2, 2]);
            assert_eq!(disk.lock().unwrap().height, 1);
            assert_eq!(ss.load().unwrap().unwrap().last_block_height, 1);
            assert!(ss.load_finalize_block_response(2).unwrap().is_none());
            Ok(())
        })
        .unwrap();
    assert_eq!(calls, 1);
    assert_eq!(new_state.last_block_height, 2);
    assert_eq!(disk.lock().unwrap().height, 2);
    assert_eq!(ss.load().unwrap().unwrap().last_block_height, 2);
    assert!(ss.load_finalize_block_response(2).unwrap().is_some());
}

#[test]
fn produce_and_validate_chain() {
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut node = open_node(mem(), mem(), TestApp::new(disk.clone()), 4);
    assert_eq!(node.state.validators.size(), 4);
    assert_eq!(node.state.timeouts.commit, 500_000_000);
    for _ in 0..10 {
        node.produce(Stop::Complete);
    }
    let bs = &node.exec.block_store;
    assert_eq!((bs.base(), bs.height()), (1, 10));
    for h in 2..=10 {
        let prev = bs.load_block(h - 1).unwrap().unwrap();
        let mut b = bs.load_block(h).unwrap().unwrap();
        let meta = bs.load_block_meta(h - 1).unwrap().unwrap();
        assert_eq!(b.header.last_block_id, meta.block_id);
        // LastResultsHash of h = results hash of h-1's FinalizeBlock.
        let resp = node
            .exec
            .state_store
            .load_finalize_block_response(h - 1)
            .unwrap()
            .unwrap();
        assert_eq!(
            b.header.last_results_hash,
            ctypes::results_hash(&resp.tx_results)
        );
        assert_eq!(b.header.app_hash, resp.app_hash);
        assert_eq!(prev.data.txs.len(), 1);
        // The stored commit for h-1 verifies against the validators.
        let vals = node.exec.state_store.load_validators(h - 1).unwrap();
        ctypes::verify_commit(
            "test-chain",
            &vals,
            &meta.block_id,
            h - 1,
            b.last_commit.as_ref().unwrap(),
        )
        .unwrap();
        assert!(b.hash().is_some());
    }
    assert_eq!(disk.lock().unwrap().height, 10);
    // Every reaped tx was committed and removed by the locked Update.
    assert_eq!(node.pool.size(), 0);
    assert_eq!(node.pool.height(), 10);
    assert_eq!(node.state.app_hash, disk.lock().unwrap().hash);
}

/// The step timings of `apply_verified_block` count every applied block,
/// charge the app's FinalizeBlock and Commit to their own steps, and add up
/// to no more than the wall time of the calls.
#[test]
fn apply_timings_cover_every_step() {
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut app = TestApp::new(disk);
    app.finalize_delay = std::time::Duration::from_millis(15);
    app.commit_delay = std::time::Duration::from_millis(5);
    let mut node = open_node(mem(), mem(), app, 1);
    assert_eq!(
        node.exec.apply_timings(),
        execution::ApplyTimings::default()
    );
    let started = std::time::Instant::now();
    for _ in 0..3 {
        node.produce(Stop::Complete);
    }
    let wall = started.elapsed();
    let t = node.exec.apply_timings();
    assert_eq!(t.blocks, 3);
    assert!(t.finalize >= std::time::Duration::from_millis(45), "{t:?}");
    assert!(t.commit >= std::time::Duration::from_millis(15), "{t:?}");
    assert!(t.commit < t.finalize, "{t:?}");
    let steps = t.steps();
    assert_eq!(steps.len(), 11);
    let sum: std::time::Duration = steps.iter().map(|(_, d)| *d).sum();
    assert!(sum <= wall, "steps {sum:?} exceed wall {wall:?}");
    assert!(t.total >= sum, "{t:?}");
    assert!(t.total <= wall, "{t:?}");
}

#[test]
fn validator_updates_apply_two_heights_later() {
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut app = TestApp::new(disk);
    // At height 3 a new validator (key 9) joins with power 5.
    app.val_updates.push((
        3,
        vec![abci::ValidatorUpdate {
            pub_key: Some(key(9).pub_key.to_proto()),
            power: 5,
        }],
    ));
    app.param_updates.push((
        4,
        ctypes::proto::types::ConsensusParams {
            block: Some(ctypes::proto::types::BlockParams {
                max_bytes: 2_000_000,
                max_gas: -1,
            }),
            ..Default::default()
        },
    ));
    let mut node = open_node(mem(), mem(), app, 2);
    node.keys.push(key(9));
    for _ in 0..6 {
        node.produce(Stop::Complete);
    }
    let ss = &node.exec.state_store;
    assert_eq!(ss.load_validators(3).unwrap().size(), 2);
    assert_eq!(ss.load_validators(4).unwrap().size(), 2);
    assert_eq!(ss.load_validators(5).unwrap().size(), 3);
    assert_eq!(
        ss.load_consensus_params(4).unwrap().block.max_bytes,
        22_020_096
    );
    assert_eq!(
        ss.load_consensus_params(5).unwrap().block.max_bytes,
        2_000_000
    );
    let b5 = node.exec.block_store.load_block(5).unwrap().unwrap();
    assert_eq!(
        b5.header.validators_hash,
        ss.load_validators(5).unwrap().hash()
    );
}

#[derive(Debug, Deserialize, PartialEq, Eq)]
struct SparseParamsRecord {
    height: i64,
    last_height_changed: i64,
    full: bool,
}

#[derive(Debug, Deserialize)]
struct SparseParamsFixture {
    core_version: String,
    resolved: BTreeMap<String, String>,
    records: Vec<SparseParamsRecord>,
    pruned_records: Vec<SparseParamsRecord>,
    post_prune_resolved: BTreeMap<String, String>,
    removed_heights: Vec<i64>,
    pruned_count: Option<u64>,
    missing_anchor_error: String,
}

fn sparse_params_fixture(contents: &str) -> SparseParamsFixture {
    serde_json::from_str(contents).unwrap()
}

fn params_record(db: &Arc<dyn kvdb::KvBackend>, height: i64) -> SparseParamsRecord {
    let key = format!("consensusParamsKey:{height}");
    let bytes = db.get(key.as_bytes()).unwrap().unwrap();
    let info: ctypes::proto::state::ConsensusParamsInfo = ctypes::gogo_decode(&bytes).unwrap();
    let full = info
        .consensus_params
        .as_ref()
        .is_some_and(|p| *p != ctypes::proto::types::ConsensusParams::default());
    SparseParamsRecord {
        height,
        last_height_changed: info.last_height_changed,
        full,
    }
}

fn assert_resolved_params(store: &StateStore, fixture: &SparseParamsFixture, heights: &[i64]) {
    for &height in heights {
        let got = store
            .load_consensus_params(height)
            .unwrap()
            .to_proto()
            .encode_to_vec();
        assert_eq!(
            hex::encode(got),
            fixture.resolved[&height.to_string()],
            "{} height {height}",
            fixture.core_version
        );
    }
}

#[test]
fn sparse_consensus_params_survive_reopen_and_pruning() {
    let v9 = sparse_params_fixture(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../conformance/fixtures/nodestore/sparse-consensus-params-v9.json"
    )));
    let v10 = sparse_params_fixture(include_str!(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../conformance/fixtures/nodestore/sparse-consensus-params-v10.json"
    )));
    assert_eq!(v9.resolved, v10.resolved);
    assert_eq!(v9.records, v10.records);
    assert_eq!(v9.pruned_records, v10.pruned_records);
    assert_eq!(v9.post_prune_resolved, v10.post_prune_resolved);
    for height in [4, 5] {
        let height = height.to_string();
        assert_eq!(v10.post_prune_resolved[&height], v10.resolved[&height]);
    }
    assert_eq!(v9.removed_heights, v10.removed_heights);
    assert_eq!(v9.pruned_count, None);
    assert_eq!(v10.pruned_count, Some(3));
    assert_eq!(v9.missing_anchor_error, v10.missing_anchor_error);

    let decode_params = |height: i64| {
        let bytes = hex::decode(&v10.resolved[&height.to_string()]).unwrap();
        let proto: ctypes::proto::types::ConsensusParams = ctypes::gogo_decode(&bytes).unwrap();
        ctypes::ConsensusParams::from_proto(&proto).unwrap()
    };
    let a = decode_params(1);
    let b = decode_params(3);
    for &backend in BackendKind::ALL {
        let home = tempfile::tempdir().unwrap();
        let options = DbOptions {
            backend,
            cache_size: 8 << 20,
            sync_writes: true,
        };
        let db = kvdb::open_backend(home.path(), "state", &options).unwrap();
        let store = StateStore::new(db.clone());
        let mut state = crate::state::make_genesis_state(&genesis(1)).unwrap();
        for (last_height, change_height, params) in
            [(0, 1, &a), (1, 1, &a), (2, 3, &b), (3, 3, &b), (4, 3, &b)]
        {
            state.last_block_height = last_height;
            state.last_height_consensus_params_changed = change_height;
            state.consensus_params.clone_from(params);
            store.save(&state).unwrap();
        }
        drop(store);
        drop(db);

        let db = kvdb::open_backend(home.path(), "state", &options).unwrap();
        let store = StateStore::new(db.clone());
        assert_resolved_params(&store, &v10, &[1, 2, 3, 4, 5]);
        let records: Vec<_> = (1..=5).map(|h| params_record(&db, h)).collect();
        assert_eq!(records, v10.records, "{backend}");
        assert_eq!(
            store.prune_states(1, 4, 4).unwrap(),
            v10.pruned_count.unwrap(),
            "{backend}"
        );
        drop(store);
        drop(db);

        let db = kvdb::open_backend(home.path(), "state", &options).unwrap();
        let store = StateStore::new(db.clone());
        assert_resolved_params(&store, &v10, &[4, 5]);
        for &height in &v10.removed_heights {
            let key = format!("consensusParamsKey:{height}");
            assert!(
                db.get(key.as_bytes()).unwrap().is_none(),
                "{backend} h={height}"
            );
            assert!(
                store.load_consensus_params(height).is_err(),
                "{backend} h={height}"
            );
        }
        let records: Vec<_> = (3..=5).map(|h| params_record(&db, h)).collect();
        assert_eq!(records, v10.pruned_records, "{backend}");
        let mut batch = WriteBatch::new();
        batch.delete(b"consensusParamsKey:3".to_vec());
        db.write(batch).unwrap();
        let error = store.load_consensus_params(4).unwrap_err().to_string();
        assert!(error.contains("height 3"), "{backend}: {error}");
        assert!(error.contains("height 4"), "{backend}: {error}");
    }
}

#[test]
fn validators_checkpointing_and_proposer_priorities() {
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut node = open_node(mem(), mem(), TestApp::new(disk), 3);
    for _ in 0..5 {
        node.produce(Stop::Complete);
    }
    // Stored sets equal the state's evolution (priorities included).
    let mut expect = node.exec.state_store.load_validators(1).unwrap();
    for h in 2..=6 {
        expect.increment_proposer_priority(1).unwrap();
        let got = node.exec.state_store.load_validators(h).unwrap();
        assert_eq!(got.hash(), expect.hash());
        assert_eq!(
            got.proposer_priority_hash(),
            expect.proposer_priority_hash(),
            "h={h}"
        );
    }
}

#[test]
fn prune_blocks_and_states() {
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut node = open_node(mem(), mem(), TestApp::new(disk), 1);
    for _ in 0..12 {
        node.produce(Stop::Complete);
    }
    let mut st = node.state.clone();
    // Make every height expired for evidence purposes.
    st.consensus_params.evidence.max_age_num_blocks = 1;
    st.consensus_params.evidence.max_age_duration = 1;
    st.last_block_time = Time::from_unix(2_000_000_000, 0);
    let (pruned, ev_point) = node.exec.block_store.prune_blocks(8, &st).unwrap();
    assert_eq!((pruned, ev_point), (7, 8));
    assert_eq!(node.exec.block_store.base(), 8);
    assert!(node.exec.block_store.load_block(7).unwrap().is_none());
    assert!(node.exec.block_store.load_block_meta(7).unwrap().is_none());
    assert!(node.exec.block_store.load_block(8).unwrap().is_some());
    let p = node.exec.state_store.prune_states(1, 8, 8).unwrap();
    assert_eq!(p, 7);
    assert!(node.exec.state_store.load_validators(8).is_ok());
    assert!(node.exec.state_store.load_consensus_params(8).is_ok());
    // Evidence window keeps headers.
    let st2 = node.state.clone();
    let (_, ev_point) = node.exec.block_store.prune_blocks(10, &st2).unwrap();
    assert_eq!(ev_point, 8);
    assert!(node.exec.block_store.load_block_meta(8).unwrap().is_some());
    assert!(node.exec.block_store.load_block(8).unwrap().is_none());
}

fn pruning_app(disk: &Arc<Mutex<AppDisk>>) -> TestApp {
    let mut app = TestApp::new(disk.clone());
    app.retain_blocks = 2;
    app
}

fn dump(db: &dyn kvdb::KvBackend) -> Vec<(Vec<u8>, Vec<u8>)> {
    db.range(None, None, false)
        .unwrap()
        .collect::<std::result::Result<Vec<_>, _>>()
        .unwrap()
}

/// Pruning at the app's retain height costs no fsync of its own: every
/// block still makes two durable writes per store (block and tx info;
/// response and state), and the pruning batches are deferred.
#[test]
fn pruning_writes_are_deferred() {
    let (bdb, sdb) = (
        Arc::new(kvdb::PowerLossBackend::new()),
        Arc::new(kvdb::PowerLossBackend::new()),
    );
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut node = open_node(bdb.clone(), sdb.clone(), pruning_app(&disk), 1);
    for _ in 0..5 {
        node.produce(Stop::Complete);
    }
    let before = (
        bdb.synced_writes(),
        bdb.deferred_writes(),
        sdb.synced_writes(),
        sdb.deferred_writes(),
    );
    node.produce(Stop::Complete);
    assert_eq!(node.exec.block_store.base(), 4);
    assert_eq!(
        (
            bdb.synced_writes() - before.0,
            bdb.deferred_writes() - before.1,
            sdb.synced_writes() - before.2,
            sdb.deferred_writes() - before.3,
        ),
        (2, 1, 2, 1)
    );
}

/// Losing power after a block was applied loses at most that block's
/// pruning. The node restarts from a consistent state with the older base,
/// and the next block's pruning leaves exactly the databases of a node
/// that never crashed.
#[test]
fn power_loss_after_pruning_restarts_and_prunes_again() {
    let run = |crash_after: Option<usize>| {
        let (mut bdb, mut sdb) = (
            Arc::new(kvdb::PowerLossBackend::new()),
            Arc::new(kvdb::PowerLossBackend::new()),
        );
        let disk = Arc::new(Mutex::new(AppDisk::default()));
        let mut node = open_node(bdb.clone(), sdb.clone(), pruning_app(&disk), 1);
        for i in 0..8 {
            if crash_after == Some(i) {
                let live_base = node.exec.block_store.base();
                drop(node);
                bdb = Arc::new(kvdb::PowerLossBackend::reopen(&bdb.crash()).unwrap());
                sdb = Arc::new(kvdb::PowerLossBackend::reopen(&sdb.crash()).unwrap());
                node = open_node(bdb.clone(), sdb.clone(), pruning_app(&disk), 1);
                assert_eq!(node.state.last_block_height, 6);
                assert_eq!(node.exec.block_store.height(), 6);
                // The last pruning was not durable yet.
                assert_eq!((live_base, node.exec.block_store.base()), (4, 3));
                assert!(node.exec.block_store.load_block(3).unwrap().is_some());
            }
            node.produce(Stop::Complete);
        }
        assert_eq!(node.exec.block_store.base(), 6);
        (dump(bdb.as_ref()), dump(sdb.as_ref()))
    };
    let clean = run(None);
    let crashed = run(Some(6));
    assert_eq!(crashed.0, clean.0, "block store");
    assert_eq!(crashed.1, clean.1, "state store");
}

#[test]
fn block_store_contiguity_and_hash_lookup() {
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut node = open_node(mem(), mem(), TestApp::new(disk), 1);
    node.produce(Stop::Complete);
    node.produce(Stop::Complete);
    let bs = node.exec.block_store.clone();
    let mut b2 = bs.load_block(2).unwrap().unwrap();
    let h = b2.hash().unwrap();
    assert_eq!(bs.load_block_by_hash(&h).unwrap().unwrap().header.height, 2);
    let (ps, _) = bs.load_part_set(2).unwrap().unwrap();
    // Saving a non-contiguous block fails.
    let seen = bs.load_seen_commit(2).unwrap().unwrap();
    assert!(bs.save_block(&mut b2, &ps, &seen).is_err());
    // Reopening the store keeps base/height.
    let bs2 = BlockStore::new(node.exec.block_store.db()).unwrap();
    assert_eq!((bs2.base(), bs2.height()), (1, 2));
    bs.delete_latest_block().unwrap();
    assert_eq!(bs.height(), 1);
}

/// Crash at each point of block application, then restart: the handshake
/// must bring app, block store and state store back in sync (the Go
/// `TestHandshakeReplay*` matrix).
#[test]
fn handshake_replay_matrix() {
    for (stop, app_reset) in [
        (Stop::Complete, false),       // S == T, A == S
        (Stop::Complete, true),        // S == T, A == 0 < S: replay all on the app
        (Stop::AfterSaveBlock, false), // S == T+1, A == T: real app replays S
        (Stop::AfterSaveBlock, true),  // S == T+1, A < T: replay range + last
        (Stop::AfterAppCommit, false), // S == T+1, A == S: mock app
    ] {
        let (bdb, sdb) = (mem(), mem());
        let disk = Arc::new(Mutex::new(AppDisk::default()));
        let mut node = open_node(bdb.clone(), sdb.clone(), TestApp::new(disk.clone()), 2);
        for _ in 0..5 {
            node.produce(Stop::Complete);
        }
        node.produce(stop);
        let want_hash = {
            // Reference chain run without crashes.
            let rd = Arc::new(Mutex::new(AppDisk::default()));
            let mut r = open_node(mem(), mem(), TestApp::new(rd.clone()), 2);
            for _ in 0..6 {
                r.produce(Stop::Complete);
            }
            rd.lock().unwrap().hash.clone()
        };
        drop(node);
        if app_reset {
            *disk.lock().unwrap() = AppDisk::default();
        }
        let app = TestApp::new(disk.clone());
        let finalized = app.finalized.clone();
        let node = open_node(bdb, sdb, app, 2);
        assert_eq!(
            node.state.last_block_height, 6,
            "{stop:?} reset={app_reset}"
        );
        assert_eq!(disk.lock().unwrap().height, 6, "{stop:?} reset={app_reset}");
        assert_eq!(node.state.app_hash, want_hash, "{stop:?} reset={app_reset}");
        let f = finalized.lock().unwrap().clone();
        let expect: Vec<i64> = match (stop, app_reset) {
            (Stop::Complete | Stop::AfterAppCommit, false) => vec![],
            (Stop::AfterSaveBlock, false) => vec![6],
            _ => (1..=6).collect(),
        };
        assert_eq!(f, expect, "{stop:?} reset={app_reset}");
    }
}

#[test]
fn handshake_rejects_app_ahead_of_store() {
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let node = open_node(mem(), mem(), TestApp::new(disk.clone()), 1);
    let (ss, bs, genesis_doc) = (
        node.exec.state_store.clone(),
        node.exec.block_store.clone(),
        node.genesis_doc.clone(),
    );
    disk.lock().unwrap().height = 5;
    disk.lock().unwrap().hash = vec![1; 32];
    let state = ss.load().unwrap().unwrap();
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(TestApp::new(disk)),
        Arc::new(NopMempool),
        Box::new(EmptyEvidencePool),
    );
    // Store is empty: the app hash must match the state's (Go panics).
    let mut hs = Handshaker::new(ss, state, bs, &genesis_doc, Time::ZERO);
    assert!(hs.handshake(&mut exec).is_err());
}

#[test]
fn state_proto_round_trip() {
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut node = open_node(mem(), mem(), TestApp::new(disk), 3);
    node.produce(Stop::Complete);
    node.produce(Stop::Complete);
    let p = node.state.to_proto().unwrap();
    let back = State::from_proto(&p).unwrap();
    assert_eq!(back.bytes().unwrap(), node.state.bytes().unwrap());
    assert_eq!(back.validators.hash(), node.state.validators.hash());
}

#[test]
fn invalid_blocks_are_rejected() {
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut node = open_node(mem(), mem(), TestApp::new(disk), 2);
    node.produce(Stop::Complete);
    let state = node.state.clone();
    let lec = node
        .exec
        .block_store
        .load_seen_commit(1)
        .unwrap()
        .unwrap()
        .wrapped_extended_commit();
    let proposer = state.validators.peek_proposer().unwrap().address;
    let (block, _) = node
        .exec
        .create_proposal_block(2, &state, &lec, proposer)
        .unwrap();
    let now = Time::from_unix(1_900_000_000, 0);
    let mut ok = block.clone();
    validate_block_ok(&state, &mut ok, now);
    let cases: Vec<(&str, Mutation)> = vec![
        ("app hash", Box::new(|b| b.header.app_hash = vec![1; 32])),
        (
            "results",
            Box::new(|b| b.header.last_results_hash = vec![1; 32]),
        ),
        ("chain id", Box::new(|b| b.header.chain_id = "other".into())),
        ("height", Box::new(|b| b.header.height = 3)),
        (
            "time",
            Box::new(|b| b.header.time = Time::from_unix(1_700_000_000, 5)),
        ),
        (
            "proposer",
            Box::new(|b| b.header.proposer_address = vec![9; 20]),
        ),
        ("vals", Box::new(|b| b.header.validators_hash = vec![9; 32])),
        (
            "commit sig",
            Box::new(|b| {
                if let Some(c) = b.last_commit.as_mut() {
                    c.signatures[0].signature[0] ^= 1;
                    c.signatures[1].signature[0] ^= 1;
                }
            }),
        ),
    ];
    for (name, mutate) in cases {
        let mut b = block.clone();
        mutate(&mut b);
        let mut fresh = ctypes::Block::new(
            b.header.clone(),
            b.data.clone(),
            b.evidence.clone(),
            b.last_commit.clone(),
        );
        assert!(
            execution::validate_block(&state, &mut fresh, now).is_err(),
            "{name} accepted"
        );
    }
}

type Mutation = Box<dyn Fn(&mut ctypes::Block)>;

fn validate_block_ok(state: &State, b: &mut ctypes::Block, now: Time) {
    execution::validate_block(state, b, now).unwrap();
}

/// A backend that counts reads of block parts.
#[derive(Debug)]
struct CountsPartReads {
    inner: MemBackend,
    part_reads: std::sync::atomic::AtomicUsize,
}

impl kvdb::KvBackend for CountsPartReads {
    fn get(&self, key: &[u8]) -> kvdb::Result<Option<Vec<u8>>> {
        if key.starts_with(b"P:") {
            self.part_reads
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        }
        self.inner.get(key)
    }
    fn range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        reverse: bool,
    ) -> kvdb::Result<kvdb::KvIter> {
        self.inner.range(start, end, reverse)
    }
    fn write(&self, batch: WriteBatch) -> kvdb::Result<()> {
        self.inner.write(batch)
    }
    fn sync(&self) -> kvdb::Result<()> {
        self.inner.sync()
    }
}

/// Saves block `h` with `txs` and its tx info, as block execution does.
fn save_with_tx_info(bs: &BlockStore, h: i64, txs: &[&[u8]]) {
    let data = ctypes::Data {
        txs: txs.iter().map(|t| ctypes::Tx(t.to_vec())).collect(),
        ..ctypes::Data::default()
    };
    // a well-formed commit, so the stored block decodes again
    let last_commit = if h > 1 {
        Commit {
            height: h - 1,
            block_id: ctypes::BlockId {
                hash: vec![1; 32],
                part_set_header: ctypes::PartSetHeader {
                    total: 1,
                    hash: vec![1; 32],
                },
            },
            signatures: vec![ctypes::CommitSig::absent()],
            ..Commit::default()
        }
    } else {
        Commit::default()
    };
    let mut block = ctypes::Block::make(h, data, Some(last_commit), Vec::new());
    block.header.version.block = ctypes::header::BLOCK_PROTOCOL;
    block.header.chain_id = "c".into();
    block.header.proposer_address = vec![1; 20];
    let parts = block.make_part_set(ctypes::BLOCK_PART_SIZE_BYTES).unwrap();
    let seen = Commit {
        height: h,
        ..Commit::default()
    };
    bs.save_block(&mut block, &parts, &seen).unwrap();
    let results = vec![abci::ExecTxResult::default(); txs.len()];
    bs.save_tx_info(&block, &results).unwrap();
}

#[test]
fn pruning_deletes_tx_info_without_reading_the_blocks() {
    let db = Arc::new(CountsPartReads {
        inner: MemBackend::new(),
        part_reads: std::sync::atomic::AtomicUsize::new(0),
    });
    let bs = BlockStore::new(db.clone()).unwrap();
    let txs: Vec<Vec<u8>> = (0..6u8).map(|i| vec![i; 100_000]).collect();
    for h in 1..=6 {
        let i = usize::try_from(h - 1).unwrap();
        save_with_tx_info(&bs, h, &[&txs[i], b"small"]);
    }
    let hash = |t: &[u8]| ctypes::Tx(t.to_vec()).hash();
    assert!(bs.load_tx_info(&hash(&txs[0])).unwrap().is_some());
    let mut st = crate::state::make_genesis_state(&genesis(1)).unwrap();
    st.last_block_height = 6;
    db.part_reads.store(0, std::sync::atomic::Ordering::SeqCst);
    let (pruned, _) = bs.prune_blocks(4, &st).unwrap();
    assert_eq!(pruned, 3);
    assert_eq!(
        db.part_reads.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "pruning read block parts"
    );
    for (i, tx) in txs.iter().enumerate() {
        let kept = bs.load_tx_info(&hash(tx)).unwrap().is_some();
        assert_eq!(kept, i >= 3, "tx info of block {}", i + 1);
    }
    // "small" is in every block: its info (last written by block 6) is
    // deleted with block 1, as Go does
    assert!(bs.load_tx_info(&hash(b"small")).unwrap().is_none());
    // nothing of the pruned heights is left but what pruning keeps
    let left: Vec<String> = dump(&db.inner)
        .into_iter()
        .map(|(k, _)| String::from_utf8_lossy(&k).into_owned())
        .filter(|k| matches!(k.split(':').nth(1), Some("1" | "2" | "3")))
        .collect();
    assert!(
        left.iter()
            .all(|k| k.starts_with("H:") || k.starts_with("C:")),
        "{left:?}"
    );
}

#[test]
fn pruning_blocks_saved_without_a_tx_hash_list_reads_them() {
    // A store written before the tx hash list existed: pruning falls back
    // to the block's txs.
    let db = Arc::new(MemBackend::new());
    let bs = BlockStore::new(db.clone()).unwrap();
    for h in 1..=3 {
        save_with_tx_info(&bs, h, &[format!("tx{h}").as_bytes()]);
    }
    let lists: Vec<Vec<u8>> = dump(&*db)
        .into_iter()
        .map(|(k, _)| k)
        .filter(|k| k.starts_with(b"TXS:"))
        .collect();
    assert_eq!(lists.len(), 3);
    let mut b = WriteBatch::new();
    for k in lists {
        b.delete(k);
    }
    kvdb::KvBackend::write(&*db, b).unwrap();
    let mut st = crate::state::make_genesis_state(&genesis(1)).unwrap();
    st.last_block_height = 3;
    bs.prune_blocks(3, &st).unwrap();
    for h in 1..=2 {
        let hash = ctypes::Tx(format!("tx{h}").into_bytes()).hash();
        assert!(bs.load_tx_info(&hash).unwrap().is_none(), "block {h}");
    }
    let hash = ctypes::Tx(b"tx3".to_vec()).hash();
    assert!(bs.load_tx_info(&hash).unwrap().is_some());
}

// ---------------------------------------------------------------------
// Handshake safety stops

/// An app whose `Info` or `FinalizeBlock` answers can be made wrong.
struct FaultyApp {
    inner: TestApp,
    /// `Info` reports this height instead of the real one.
    info_height: Option<i64>,
    /// `FinalizeBlock` returns a different app hash from this height on.
    wrong_hash_from: Option<i64>,
}

impl AppConn for FaultyApp {
    fn info(&mut self) -> Result<abci::ResponseInfo> {
        let mut info = self.inner.info()?;
        if let Some(h) = self.info_height {
            info.last_block_height = h;
        }
        Ok(info)
    }
    fn init_chain(&mut self, req: abci::RequestInitChain) -> Result<abci::ResponseInitChain> {
        self.inner.init_chain(req)
    }
    fn prepare_proposal(
        &mut self,
        req: abci::RequestPrepareProposal,
    ) -> Result<abci::ResponsePrepareProposal> {
        self.inner.prepare_proposal(req)
    }
    fn process_proposal(
        &mut self,
        req: abci::RequestProcessProposal,
    ) -> Result<abci::ResponseProcessProposal> {
        self.inner.process_proposal(req)
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> Result<abci::ResponseFinalizeBlock> {
        let height = req.height;
        let mut resp = self.inner.finalize_block(req)?;
        if self.wrong_hash_from.is_some_and(|from| height >= from) {
            resp.app_hash[0] ^= 0xff;
        }
        Ok(resp)
    }
    fn commit(&mut self) -> Result<abci::ResponseCommit> {
        self.inner.commit()
    }
}

/// A chain of `blocks` blocks: its block db, state db and app disk.
fn chain(blocks: usize) -> (Arc<dyn kvdb::KvBackend>, Arc<dyn kvdb::KvBackend>, AppDisk) {
    let (bdb, sdb) = (mem(), mem());
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut node = open_node(bdb.clone(), sdb.clone(), TestApp::new(disk.clone()), 2);
    for _ in 0..blocks {
        node.produce(Stop::Complete);
    }
    let disk = disk.lock().unwrap().clone();
    (bdb, sdb, disk)
}

/// The handshake of a restart on these stores with this app: its result,
/// the heights `FinalizeBlock` ran for, and the app disk afterwards.
fn restart(
    bdb: &Arc<dyn kvdb::KvBackend>,
    sdb: &Arc<dyn kvdb::KvBackend>,
    disk: AppDisk,
    faults: (Option<i64>, Option<i64>),
) -> (Result<State>, Vec<i64>, AppDisk) {
    let genesis_doc = genesis(2);
    let bs = BlockStore::new(bdb.clone()).unwrap();
    let ss = StateStore::new(sdb.clone());
    let state = ss.load_from_db_or_genesis(&genesis_doc).unwrap();
    let disk = Arc::new(Mutex::new(disk));
    let inner = TestApp::new(disk.clone());
    let finalized = inner.finalized.clone();
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(FaultyApp {
            inner,
            info_height: faults.0,
            wrong_hash_from: faults.1,
        }),
        Arc::new(NopMempool),
        Box::new(EmptyEvidencePool),
    );
    let mut hs = Handshaker::new(
        ss,
        state,
        bs,
        &genesis_doc,
        Time::from_unix(1_900_000_000, 0),
    );
    let result = hs.handshake(&mut exec);
    let finalized = finalized.lock().unwrap().clone();
    let disk = disk.lock().unwrap().clone();
    (result, finalized, disk)
}

fn saved_state(sdb: &Arc<dyn kvdb::KvBackend>) -> State {
    StateStore::new(sdb.clone()).load().unwrap().unwrap()
}

/// The app's hash must equal the state's after the handshake. If the app
/// data was changed or reset behind the node's back, the node refuses to
/// start, runs no block, and leaves its state as it was.
#[test]
fn handshake_stops_when_the_app_hash_differs_from_the_state() {
    let (bdb, sdb, disk) = chain(5);
    let before = saved_state(&sdb);
    let mut tampered = disk.clone();
    tampered.hash[0] ^= 0xff;
    let (result, finalized, _) = restart(&bdb, &sdb, tampered.clone(), (None, None));
    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "state.AppHash does not match AppHash after replay. Got {}, expected {}. \
             Did you reset CometBFT without resetting your application's data?",
            hex::encode_upper(&tampered.hash),
            hex::encode_upper(&before.app_hash)
        )
    );
    assert_eq!(finalized, Vec::<i64>::new());
    assert_eq!(saved_state(&sdb), before);

    // The block store was lost, the state and the app were not.
    let (result, finalized, _) = restart(&mem(), &sdb, AppDisk::default(), (None, None));
    let error = result.unwrap_err().to_string();
    assert!(
        error.starts_with("state.AppHash does not match AppHash after replay. Got "),
        "{error}"
    );
    assert_eq!(finalized, Vec::<i64>::new());
    assert_eq!(saved_state(&sdb), before);

    // Sanity: the untouched node restarts.
    let (result, finalized, _) = restart(&bdb, &sdb, disk, (None, None));
    assert_eq!(result.unwrap(), before);
    assert_eq!(finalized, Vec::<i64>::new());
}

/// A replay on the app that gives another app hash than the stored blocks
/// stops at the first block whose header disagrees. The node does not go
/// on with an app that computes a different chain.
#[test]
fn handshake_stops_when_the_replay_gives_another_app_hash() {
    let (bdb, sdb, _) = chain(5);
    let before = saved_state(&sdb);
    let header_app_hash = |h: i64| {
        BlockStore::new(bdb.clone())
            .unwrap()
            .load_block_meta(h)
            .unwrap()
            .unwrap()
            .header
            .app_hash
    };

    // The app diverges at height 3: block 4's header shows it.
    let (result, finalized, disk) = restart(&bdb, &sdb, AppDisk::default(), (None, Some(3)));
    let mut diverged = header_app_hash(4);
    diverged[0] ^= 0xff;
    assert_eq!(
        result.unwrap_err().to_string(),
        format!(
            "block.AppHash does not match AppHash after replay. Got {}, expected {}",
            hex::encode_upper(&diverged),
            hex::encode_upper(header_app_hash(4))
        )
    );
    assert_eq!(finalized, vec![1, 2, 3]);
    assert_eq!(disk.height, 3);
    assert_eq!(saved_state(&sdb), before);

    // The app diverges at the last height: the state's app hash shows it.
    let (result, finalized, _) = restart(&bdb, &sdb, AppDisk::default(), (None, Some(5)));
    let error = result.unwrap_err().to_string();
    assert!(
        error.starts_with("state.AppHash does not match AppHash after replay. Got "),
        "{error}"
    );
    assert!(
        error.contains(&format!(
            ", expected {}. ",
            hex::encode_upper(&before.app_hash)
        )),
        "{error}"
    );
    assert_eq!(finalized, vec![1, 2, 3, 4, 5]);
    assert_eq!(saved_state(&sdb), before);
}

/// Height combinations of app, block store and state that no crash can
/// produce are refused with Go's messages, before any block runs.
#[test]
fn handshake_refuses_height_combinations_that_no_crash_can_produce() {
    let (bdb5, sdb5, disk5) = chain(5);
    let (bdb3, sdb3, disk3) = chain(3);

    // The app reports a negative height.
    let (result, finalized, _) = restart(&bdb5, &sdb5, disk5.clone(), (Some(-1), None));
    assert_eq!(
        result.unwrap_err().to_string(),
        "got a negative last block height (-1) from the app"
    );
    assert_eq!(finalized, Vec::<i64>::new());

    // The app is ahead of the block store.
    let (result, finalized, _) = restart(&bdb5, &sdb5, disk5.clone(), (Some(9), None));
    assert_eq!(
        result.unwrap_err().to_string(),
        "app block height (9) is higher than core (5)"
    );
    assert_eq!(finalized, Vec::<i64>::new());

    // The state is ahead of the block store.
    let (result, finalized, _) = restart(&bdb3, &sdb5, disk3.clone(), (None, None));
    assert_eq!(
        result.unwrap_err().to_string(),
        "StateBlockHeight (5) > StoreBlockHeight (3)"
    );
    assert_eq!(finalized, Vec::<i64>::new());

    // The block store is more than one block ahead of the state.
    let (result, finalized, _) = restart(&bdb5, &sdb3, disk3.clone(), (None, None));
    assert_eq!(
        result.unwrap_err().to_string(),
        "StoreBlockHeight (5) > StateBlockHeight + 1 (4)"
    );
    assert_eq!(finalized, Vec::<i64>::new());

    for sdb in [&sdb5, &sdb3] {
        let state = saved_state(sdb);
        assert_eq!(
            state.last_block_height,
            if Arc::ptr_eq(sdb, &sdb5) { 5 } else { 3 }
        );
    }
    assert_eq!(saved_state(&sdb5).app_hash, disk5.hash);
    assert_eq!(saved_state(&sdb3).app_hash, disk3.hash);
}

/// An app that is further behind than the pruned block store can replay
/// cannot catch up; the node says so instead of replaying from a gap.
#[test]
fn handshake_refuses_an_app_below_the_pruned_block_store() {
    let (bdb, sdb, disk) = chain(12);
    let mut state = saved_state(&sdb);
    state.consensus_params.evidence.max_age_num_blocks = 1;
    state.consensus_params.evidence.max_age_duration = 1;
    state.last_block_time = Time::from_unix(2_000_000_000, 0);
    let store = BlockStore::new(bdb.clone()).unwrap();
    store.prune_blocks(8, &state).unwrap();
    assert_eq!(store.base(), 8);
    let before = saved_state(&sdb);

    for app_height in [3, 6] {
        let behind = AppDisk {
            height: app_height,
            hash: vec![1; 32],
        };
        let (result, finalized, _) = restart(&bdb, &sdb, behind, (None, None));
        assert_eq!(
            result.unwrap_err().to_string(),
            format!("app block height ({app_height}) is too far below the block store base (8)")
        );
        assert_eq!(finalized, Vec::<i64>::new());
    }
    // A reset app (height 0): InitChain runs, then the same refusal.
    let (result, finalized, _) = restart(&bdb, &sdb, AppDisk::default(), (None, None));
    assert_eq!(
        result.unwrap_err().to_string(),
        "app block height (0) is too far below the block store base (8)"
    );
    assert_eq!(finalized, Vec::<i64>::new());
    assert_eq!(saved_state(&sdb), before);

    // One block below the base is enough: block 8 can be replayed. The app
    // hash at height 7 is the one block 8's header carries.
    let at_seven = AppDisk {
        height: 7,
        hash: store.load_block_meta(8).unwrap().unwrap().header.app_hash,
    };
    let (result, finalized, after) = restart(&bdb, &sdb, at_seven, (None, None));
    assert_eq!(result.unwrap(), before);
    assert_eq!(finalized, vec![8, 9, 10, 11, 12]);
    assert_eq!(after.hash, disk.hash);
}

/// An app that answers `InitChain` with its own validators and params.
struct GenesisApp {
    inner: TestApp,
    validators: Vec<abci::ValidatorUpdate>,
    params: Option<ctypes::proto::types::ConsensusParams>,
}

impl AppConn for GenesisApp {
    fn info(&mut self) -> Result<abci::ResponseInfo> {
        self.inner.info()
    }
    fn init_chain(&mut self, req: abci::RequestInitChain) -> Result<abci::ResponseInitChain> {
        let mut resp = self.inner.init_chain(req)?;
        resp.validators.clone_from(&self.validators);
        resp.consensus_params.clone_from(&self.params);
        Ok(resp)
    }
    fn prepare_proposal(
        &mut self,
        req: abci::RequestPrepareProposal,
    ) -> Result<abci::ResponsePrepareProposal> {
        self.inner.prepare_proposal(req)
    }
    fn process_proposal(
        &mut self,
        req: abci::RequestProcessProposal,
    ) -> Result<abci::ResponseProcessProposal> {
        self.inner.process_proposal(req)
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> Result<abci::ResponseFinalizeBlock> {
        self.inner.finalize_block(req)
    }
    fn commit(&mut self) -> Result<abci::ResponseCommit> {
        self.inner.commit()
    }
}

fn genesis_handshake(
    genesis_validators: u8,
    validators: Vec<abci::ValidatorUpdate>,
    params: Option<ctypes::proto::types::ConsensusParams>,
) -> (Result<State>, StateStore) {
    let genesis_doc = genesis(genesis_validators);
    let bs = BlockStore::new(mem()).unwrap();
    let ss = StateStore::new(mem());
    let state = ss.load_from_db_or_genesis(&genesis_doc).unwrap();
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(GenesisApp {
            inner: TestApp::new(Arc::new(Mutex::new(AppDisk::default()))),
            validators,
            params,
        }),
        Arc::new(NopMempool),
        Box::new(EmptyEvidencePool),
    );
    let mut hs = Handshaker::new(ss.clone(), state, bs, &genesis_doc, Time::ZERO);
    (hs.handshake(&mut exec), ss)
}

/// At genesis the validator set and the consensus params that the app
/// returns from `InitChain` replace those of the genesis file, and the
/// state is saved with them. Every node must start height 1 from the same
/// set, or the first block's hashes differ.
#[test]
fn init_chain_validators_and_params_seed_the_genesis_state() {
    let update = |i: u8, power: i64| abci::ValidatorUpdate {
        pub_key: Some(key(i).pub_key.to_proto()),
        power,
    };
    let params = ctypes::proto::types::ConsensusParams {
        block: Some(ctypes::proto::types::BlockParams {
            max_bytes: 123_456,
            max_gas: 789,
        }),
        version: Some(ctypes::proto::types::VersionParams { app: 7 }),
        ..Default::default()
    };
    let (state, store) = genesis_handshake(2, vec![update(5, 3), update(6, 4)], Some(params));
    let state = state.unwrap();
    let want = ctypes::ValidatorSet::new(&[
        ctypes::Validator::new(key(5).pub_key, 3),
        ctypes::Validator::new(key(6).pub_key, 4),
    ])
    .unwrap();
    assert_eq!(state.validators.hash(), want.hash());
    assert_eq!(state.validators.total_voting_power(), 7);
    // The next set is the same set after one proposer rotation.
    let next = want.copy_increment_proposer_priority(1).unwrap();
    assert_eq!(state.next_validators.validators, next.validators);
    assert_eq!(state.consensus_params.block.max_bytes, 123_456);
    assert_eq!(state.consensus_params.block.max_gas, 789);
    assert_eq!(state.consensus_params.version.app, 7);
    assert_eq!(state.version.app, 7);
    assert_eq!(state.app_hash, hash::sha256(b"genesis").to_vec());
    assert_eq!(state.last_block_height, 0);
    // The seeded state is what a restart loads.
    assert_eq!(store.load().unwrap().unwrap(), state);

    // Without an answer from the app the genesis file's validators stay.
    let (state, _) = genesis_handshake(2, Vec::new(), None);
    let state = state.unwrap();
    assert_eq!(state.validators.validators.len(), 2);
    assert_eq!(state.validators.total_voting_power(), 20);
    assert_eq!(
        state.consensus_params,
        ctypes::ConsensusParams::default_params()
    );

    // An update the app sends without a key is an error, not a skipped entry.
    let broken = abci::ValidatorUpdate {
        pub_key: None,
        power: 1,
    };
    let (state, store) = genesis_handshake(2, vec![update(5, 3), broken], None);
    assert_eq!(
        state.unwrap_err().to_string(),
        "validator update without pub key"
    );
    assert!(store.load().unwrap().is_none());
}

// ---------------------------------------------------------------------
// Block store: damaged records and refused saves

fn put_raw(db: &Arc<dyn kvdb::KvBackend>, key: &str, value: Option<&[u8]>) {
    let mut batch = WriteBatch::new();
    match value {
        Some(v) => batch.put(key.as_bytes().to_vec(), v.to_vec()),
        None => batch.delete(key.as_bytes().to_vec()),
    }
    db.write(batch).unwrap();
}

/// A damaged record in the block store is an error that names the record
/// kind, and a missing part means the block is absent. The node never
/// panics on such a store and other heights still load.
#[test]
fn damaged_block_store_records_are_errors_and_other_heights_still_load() {
    let (bdb, _sdb, _disk) = chain(5);
    let bs = BlockStore::new(bdb.clone()).unwrap();
    let original = |key: &str| bdb.get(key.as_bytes()).unwrap().unwrap();
    let junk: &[u8] = &[0xff, 0xff, 0xff];
    let mut block3 = bs.load_block(3).unwrap().unwrap();
    let hash3 = block3.hash().unwrap();
    let message = |r: Result<()>| r.unwrap_err().to_string();

    // Block meta.
    let saved = original("H:3");
    put_raw(&bdb, "H:3", Some(junk));
    for error in [
        message(bs.load_block_meta(3).map(|_| ())),
        message(bs.load_block(3).map(|_| ())),
        message(bs.load_part_set(3).map(|_| ())),
        message(bs.load_block_by_hash(&hash3).map(|_| ())),
    ] {
        assert!(
            error.starts_with("block meta: data has been corrupted: "),
            "{error}"
        );
    }
    put_raw(&bdb, "H:3", Some(&saved));

    // A block part: damaged, then missing.
    let saved = original("P:3:0");
    put_raw(&bdb, "P:3:0", Some(junk));
    for error in [
        message(bs.load_block_part(3, 0).map(|_| ())),
        message(bs.load_block(3).map(|_| ())),
        message(bs.load_part_set(3).map(|_| ())),
    ] {
        assert!(
            error.starts_with("block part: data has been corrupted: "),
            "{error}"
        );
    }
    put_raw(&bdb, "P:3:0", None);
    assert!(bs.load_block_part(3, 0).unwrap().is_none());
    assert!(bs.load_block(3).unwrap().is_none());
    assert!(bs.load_part_set(3).unwrap().is_none());
    // A part of another block does not fit this block's part set header.
    put_raw(&bdb, "P:3:0", Some(&original("P:4:0")));
    assert!(bs.load_part_set(3).is_err());
    put_raw(&bdb, "P:3:0", Some(&saved));

    // The commits.
    for (key, kind) in [("C:3", "block"), ("SC:3", "seen")] {
        let saved = original(key);
        put_raw(&bdb, key, Some(junk));
        let result = if kind == "block" {
            bs.load_block_commit(3)
        } else {
            bs.load_seen_commit(3)
        };
        let error = message(result.map(|_| ()));
        assert!(
            error.starts_with("commit: data has been corrupted: "),
            "{error}"
        );
        put_raw(&bdb, key, Some(&saved));
    }

    // The height index by hash.
    let hash_key = format!("BH:{}", hex::encode(&hash3));
    let saved = original(&hash_key);
    put_raw(&bdb, &hash_key, Some(b"three"));
    let error = message(bs.load_block_meta_by_hash(&hash3).map(|_| ()));
    assert!(
        error.starts_with("failed to extract height from "),
        "{error}"
    );
    assert!(bs.load_block_by_hash(&hash3).is_err());
    put_raw(&bdb, &hash_key, Some(&saved));
    assert!(bs.load_block_by_hash(&[9; 32]).unwrap().is_none());

    // The store's own base/height record: the store does not open.
    let saved = original("blockStore");
    put_raw(&bdb, "blockStore", Some(junk));
    let error = BlockStore::new(bdb.clone()).unwrap_err().to_string();
    assert!(
        error.starts_with("block store state: data has been corrupted: "),
        "{error}"
    );
    put_raw(&bdb, "blockStore", Some(&saved));

    // Everything is back and every height loads.
    let bs = BlockStore::new(bdb).unwrap();
    assert_eq!((bs.base(), bs.height(), bs.size()), (1, 5, 5));
    assert!(!bs.is_empty());
    for h in 1..=5 {
        assert_eq!(bs.load_block(h).unwrap().unwrap().header.height, h);
        assert!(bs.load_part_set(h).unwrap().is_some());
    }
    assert_eq!(bs.load_base_meta().unwrap().unwrap().header.height, 1);
    assert_eq!(bs.load_block(3).unwrap().unwrap().hash(), Some(hash3));
    assert!(bs.load_block(6).unwrap().is_none());
}

/// A replay that needs a block the store has lost stops with the height,
/// after the blocks before it and before any later block.
#[test]
fn handshake_stops_at_a_block_that_is_missing_from_the_store() {
    let (bdb, sdb, _disk) = chain(5);
    let before = saved_state(&sdb);
    put_raw(&bdb, "H:3", None);
    let (result, finalized, disk) = restart(&bdb, &sdb, AppDisk::default(), (None, None));
    assert_eq!(
        result.unwrap_err().to_string(),
        "block 3 missing from the block store"
    );
    assert_eq!(finalized, vec![1, 2]);
    assert_eq!(disk.height, 2);
    assert_eq!(saved_state(&sdb), before);
}

/// A save that would break the store's invariants is refused and writes
/// nothing: a block that is not the next height, an incomplete part set,
/// and a seen commit of another height.
#[test]
fn block_store_refuses_saves_that_break_its_invariants() {
    let (bdb, _sdb, _disk) = chain(3);
    let bs = BlockStore::new(bdb.clone()).unwrap();
    let mut block3 = bs.load_block(3).unwrap().unwrap();
    let (parts3, meta3) = bs.load_part_set(3).unwrap().unwrap();
    let seen3 = bs.load_seen_commit(3).unwrap().unwrap();
    let seen2 = bs.load_seen_commit(2).unwrap().unwrap();

    // Height 3 again while the store is at 3.
    let before = dump(bdb.as_ref());
    assert_eq!(
        bs.save_block(&mut block3, &parts3, &seen3)
            .unwrap_err()
            .to_string(),
        "BlockStore can only save contiguous blocks. Wanted 4, got 3"
    );
    assert_eq!(dump(bdb.as_ref()), before);

    // Back to height 2: block 3 is the next block again.
    bs.delete_latest_block().unwrap();
    assert_eq!(bs.height(), 2);
    assert!(bs.load_block(3).unwrap().is_none());
    let before = dump(bdb.as_ref());
    let incomplete = ctypes::PartSet::from_header(
        &meta3.block_id.part_set_header,
        ctypes::BLOCK_PART_SIZE_BYTES,
    );
    assert_eq!(
        bs.save_block(&mut block3, &incomplete, &seen3)
            .unwrap_err()
            .to_string(),
        "BlockStore can only save complete block part sets"
    );
    assert_eq!(
        bs.save_block(&mut block3, &parts3, &seen2)
            .unwrap_err()
            .to_string(),
        "BlockStore cannot save seen commit of a different height (block: 3, commit: 2)"
    );
    assert_eq!(dump(bdb.as_ref()), before);
    assert_eq!(bs.height(), 2);
    assert!(bs.load_block(3).unwrap().is_none());

    // The valid save works, and a reopened store sees it.
    bs.save_block(&mut block3, &parts3, &seen3).unwrap();
    let reopened = BlockStore::new(bdb).unwrap();
    assert_eq!((reopened.base(), reopened.height()), (1, 3));
    assert_eq!(
        reopened.load_block(3).unwrap().unwrap().hash(),
        block3.hash()
    );
    assert_eq!(reopened.load_seen_commit(3).unwrap().unwrap(), seen3);
}

/// A two-validator chain with one block: the node, block 1 with the
/// genesis state it is valid against, and block 2 with its state.
fn blocks_one_and_two() -> (Node, (State, ctypes::Block), (State, ctypes::Block)) {
    let disk = Arc::new(Mutex::new(AppDisk::default()));
    let mut node = open_node(mem(), mem(), TestApp::new(disk), 2);
    let genesis_state = node.state.clone();
    let proposer = genesis_state.validators.peek_proposer().unwrap().address;
    let (one, _) = node
        .exec
        .create_proposal_block(1, &genesis_state, &ExtendedCommit::default(), proposer)
        .unwrap();
    node.produce(Stop::Complete);
    let state = node.state.clone();
    let lec = node.last_ext_commit();
    let proposer = state.validators.peek_proposer().unwrap().address;
    let (two, _) = node
        .exec
        .create_proposal_block(2, &state, &lec, proposer)
        .unwrap();
    (node, (genesis_state, one), (state, two))
}

/// The block after `change`, with no cached hashes.
fn changed(block: &ctypes::Block, change: impl FnOnce(&mut ctypes::Block)) -> ctypes::Block {
    let mut b = block.clone();
    change(&mut b);
    ctypes::Block::new(b.header, b.data, b.evidence, b.last_commit)
}

const NOW: Time = Time {
    seconds: 1_900_000_000,
    nanos: 0,
};

/// The error `validate_block` gives for the block after `change`.
fn rejection(
    state: &State,
    block: &ctypes::Block,
    change: impl FnOnce(&mut ctypes::Block),
) -> String {
    execution::validate_block(state, &mut changed(block, change), NOW)
        .unwrap_err()
        .to_string()
}

/// `validateBlock` (Go `state/validation.go`): every header field that
/// the state fixes is checked, and the error names the field. A block
/// that differs from the state in one field only is refused for that
/// field.
#[test]
fn validate_block_names_the_header_field_that_differs_from_the_state() {
    let (_node, (genesis_state, one), (state, two)) = blocks_one_and_two();
    execution::validate_block(&genesis_state, &mut one.clone(), NOW).unwrap();
    execution::validate_block(&state, &mut two.clone(), NOW).unwrap();

    let cases: Vec<(&str, Mutation)> = vec![
        (
            "wrong Block.Header.Version",
            Box::new(|b| b.header.version.app += 1),
        ),
        (
            "wrong Block.Header.ChainID. Expected test-chain, got other",
            Box::new(|b| b.header.chain_id = "other".into()),
        ),
        (
            "wrong Block.Header.Height. Expected 2, got 3",
            Box::new(|b| b.header.height = 3),
        ),
        (
            "wrong Block.Header.LastBlockID",
            Box::new(|b| b.header.last_block_id.hash = vec![7; 32]),
        ),
        (
            "wrong Block.Header.AppHash",
            Box::new(|b| b.header.app_hash = vec![1; 32]),
        ),
        (
            "wrong Block.Header.ConsensusHash",
            Box::new(|b| b.header.consensus_hash = vec![1; 32]),
        ),
        (
            "wrong Block.Header.LastResultsHash",
            Box::new(|b| b.header.last_results_hash = vec![1; 32]),
        ),
        (
            "wrong Block.Header.ValidatorsHash",
            Box::new(|b| b.header.validators_hash = vec![9; 32]),
        ),
        (
            "wrong Block.Header.NextValidatorsHash",
            Box::new(|b| b.header.next_validators_hash = vec![9; 32]),
        ),
        (
            "is not a validator",
            Box::new(|b| b.header.proposer_address = vec![9; 20]),
        ),
    ];
    for (want, change) in cases {
        let err = rejection(&state, &two, change);
        assert!(err.contains(want), "want {want:?}, got {err:?}");
    }

    // The app hash error shows both hashes, so an operator can see which
    // side diverged.
    let err = rejection(&state, &two, |b| b.header.app_hash = vec![0xab; 32]);
    assert_eq!(
        err,
        format!(
            "wrong Block.Header.AppHash.  Expected {}, got {}",
            hex::encode_upper(&state.app_hash),
            "AB".repeat(32)
        )
    );

    // Block 2 against the genesis state, and a state that claims a later
    // initial height.
    let err = execution::validate_block(&genesis_state, &mut two.clone(), NOW)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("wrong Block.Header.Height. Expected 2 for initial block, got 1"),
        "{err}"
    );
    let mut late = state.clone();
    late.initial_height = 5;
    let err = execution::validate_block(&late, &mut two.clone(), NOW)
        .unwrap_err()
        .to_string();
    assert!(
        err.contains("block height 2 lower than initial height 5"),
        "{err}"
    );
}

/// The last commit of a block must carry more than 2/3 of the previous
/// validators' power for the previous block ID. The first block must
/// carry no signatures at all.
#[test]
fn validate_block_checks_the_last_commit() {
    let (mut node, (genesis_state, one), (state, two)) = blocks_one_and_two();

    // One of two equal validators is absent: 1/2 is not more than 2/3.
    let half = |b: &mut ctypes::Block| {
        let c = b.last_commit.as_mut().unwrap();
        c.signatures[1] = CommitSig::absent();
        b.header.last_commit_hash = c.hash();
    };
    let err = rejection(&state, &two, half);
    assert!(err.contains("insufficient voting power"), "{err}");

    // A commit for another block ID.
    let err = rejection(&state, &two, |b| {
        let c = b.last_commit.as_mut().unwrap();
        c.block_id.hash = vec![3; 32];
        b.header.last_commit_hash = c.hash();
    });
    assert!(err.contains("invalid commit -- wrong block ID"), "{err}");

    // Block sync verified the commit already and may skip that check
    // here. Every other rule still applies.
    let mut unsigned = changed(&two, half);
    node.exec
        .validate_block_skip_last_commit(&state, &mut unsigned, NOW)
        .unwrap();
    let err = node
        .exec
        .validate_block(&state, &mut unsigned, NOW)
        .unwrap_err()
        .to_string();
    assert!(err.contains("insufficient voting power"), "{err}");
    let mut wrong_app_hash = changed(&two, |b| {
        half(b);
        b.header.app_hash = vec![1; 32];
    });
    let err = node
        .exec
        .validate_block_skip_last_commit(&state, &mut wrong_app_hash, NOW)
        .unwrap_err()
        .to_string();
    assert!(err.contains("wrong Block.Header.AppHash"), "{err}");

    // The first block.
    let signature = two.last_commit.as_ref().unwrap().signatures[0].clone();
    let err = rejection(&genesis_state, &one, |b| {
        let c = b.last_commit.get_or_insert_with(Commit::default);
        c.signatures.push(signature);
        b.header.last_commit_hash = c.hash();
    });
    assert!(
        err.contains("initial block can't have LastCommit signatures"),
        "{err}"
    );
}

/// Block time rules: the first block has the genesis time, a later block
/// has the weighted median time of its last commit, time moves forward,
/// and a block from the future is refused.
#[test]
fn validate_block_checks_the_block_time() {
    let (_node, (genesis_state, one), (state, two)) = blocks_one_and_two();

    let err = rejection(&genesis_state, &one, |b| b.header.time.seconds += 1);
    assert!(err.contains("is not equal to genesis time"), "{err}");

    let last = state.last_block_time;
    let err = rejection(&state, &two, |b| b.header.time = last);
    assert!(err.contains("not greater than last block time"), "{err}");

    let median =
        state::median_time(two.last_commit.as_ref().unwrap(), &state.last_validators).unwrap();
    assert_eq!(two.header.time, median);
    for shift in [-1, 1] {
        let err = rejection(&state, &two, |b| b.header.time.nanos += shift);
        assert!(err.contains("invalid block time. Expected"), "{err}");
    }

    // The local clock is behind the block by the tolerance or more.
    let tolerance = execution::MAX_BLOCK_TIME_TOLERANCE / 1_000_000_000;
    let at = |seconds: i64| Time {
        seconds,
        nanos: two.header.time.nanos,
    };
    let behind = at(two.header.time.seconds - tolerance);
    let err = execution::validate_block(&state, &mut two.clone(), behind)
        .unwrap_err()
        .to_string();
    assert!(err.contains("is too far in the future"), "{err}");
    let just_inside = at(two.header.time.seconds - tolerance + 1);
    execution::validate_block(&state, &mut two.clone(), just_inside).unwrap();
}

/// The `ExtendVote` requests an app saw: `(hash, height)`.
type ExtendRequests = Arc<Mutex<Vec<(Vec<u8>, i64)>>>;

/// An app whose answers a test scripts.
#[derive(Debug)]
struct ScriptedApp {
    inner: TestApp,
    /// Changes the `FinalizeBlock` response.
    tweak: Option<fn(&mut abci::ResponseFinalizeBlock)>,
    fail_commit: bool,
    proposal_status: i32,
    verify_status: i32,
    /// The `ExtendVote` requests seen: `(hash, height)`.
    extend_requests: ExtendRequests,
}

impl AppConn for ScriptedApp {
    fn info(&mut self) -> Result<abci::ResponseInfo> {
        self.inner.info()
    }
    fn init_chain(&mut self, req: abci::RequestInitChain) -> Result<abci::ResponseInitChain> {
        self.inner.init_chain(req)
    }
    fn prepare_proposal(
        &mut self,
        req: abci::RequestPrepareProposal,
    ) -> Result<abci::ResponsePrepareProposal> {
        self.inner.prepare_proposal(req)
    }
    fn process_proposal(
        &mut self,
        _: abci::RequestProcessProposal,
    ) -> Result<abci::ResponseProcessProposal> {
        Ok(abci::ResponseProcessProposal {
            status: self.proposal_status,
        })
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> Result<abci::ResponseFinalizeBlock> {
        let mut resp = self.inner.finalize_block(req)?;
        if let Some(tweak) = self.tweak {
            tweak(&mut resp);
        }
        Ok(resp)
    }
    fn commit(&mut self) -> Result<abci::ResponseCommit> {
        if self.fail_commit {
            return Err(Error::new("app is gone"));
        }
        self.inner.commit()
    }
    fn extend_vote(&mut self, req: abci::RequestExtendVote) -> Result<abci::ResponseExtendVote> {
        self.extend_requests
            .lock()
            .unwrap()
            .push((req.hash, req.height));
        Ok(abci::ResponseExtendVote {
            vote_extension: b"extension".to_vec(),
        })
    }
    fn verify_vote_extension(
        &mut self,
        _: abci::RequestVerifyVoteExtension,
    ) -> Result<abci::ResponseVerifyVoteExtension> {
        Ok(abci::ResponseVerifyVoteExtension {
            status: self.verify_status,
        })
    }
}

/// What a scripted restart on a one-block chain gives.
struct Scripted {
    exec: BlockExecutor,
    state: State,
    sdb: Arc<dyn kvdb::KvBackend>,
    disk: Arc<Mutex<AppDisk>>,
    extend_requests: ExtendRequests,
    /// Block 2 and its ID.
    block: ctypes::Block,
    block_id: BlockId,
}

fn scripted(
    tweak: Option<fn(&mut abci::ResponseFinalizeBlock)>,
    fail_commit: bool,
    statuses: (i32, i32),
) -> Scripted {
    let (bdb, sdb, disk) = chain(1);
    let genesis_doc = genesis(2);
    let bs = BlockStore::new(bdb).unwrap();
    let ss = StateStore::new(sdb.clone());
    let state = ss.load_from_db_or_genesis(&genesis_doc).unwrap();
    let disk = Arc::new(Mutex::new(disk));
    let extend_requests = Arc::new(Mutex::new(Vec::new()));
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(ScriptedApp {
            inner: TestApp::new(disk.clone()),
            tweak,
            fail_commit,
            proposal_status: statuses.0,
            verify_status: statuses.1,
            extend_requests: extend_requests.clone(),
        }),
        Arc::new(NopMempool),
        Box::new(EmptyEvidencePool),
    );
    let mut hs = Handshaker::new(ss, state, bs.clone(), &genesis_doc, NOW);
    let state = hs.handshake(&mut exec).unwrap();
    assert_eq!(state.last_block_height, 1);
    let lec = bs
        .load_seen_commit(1)
        .unwrap()
        .unwrap()
        .wrapped_extended_commit();
    let proposer = state.validators.peek_proposer().unwrap().address;
    let (mut block, parts) = exec
        .create_proposal_block(2, &state, &lec, proposer)
        .unwrap();
    let block_id = execution::block_id_of(&mut block, &parts);
    Scripted {
        exec,
        state,
        sdb,
        disk,
        extend_requests,
        block,
        block_id,
    }
}

/// `ApplyBlock` stops on a `FinalizeBlock` response that the node cannot
/// use, or on a failed `Commit`. The node's state is not advanced, so a
/// restart replays the block. For a bad response the app is not told to
/// commit.
#[test]
fn apply_block_failures_leave_the_saved_state_at_the_previous_block() {
    type Tweak = fn(&mut abci::ResponseFinalizeBlock);
    let extra_result: Tweak = |r| r.tx_results.push(abci::ExecTxResult::default());
    let negative_power: Tweak = |r| {
        r.validator_updates.push(abci::ValidatorUpdate {
            pub_key: Some(key(0).pub_key.to_proto()),
            power: -1,
        });
    };
    let missing_key: Tweak = |r| {
        r.validator_updates.push(abci::ValidatorUpdate {
            pub_key: None,
            power: 5,
        });
    };
    let remove_stranger: Tweak = |r| {
        r.validator_updates.push(abci::ValidatorUpdate {
            pub_key: Some(key(9).pub_key.to_proto()),
            power: 0,
        });
    };
    let remove_everyone: Tweak = |r| {
        for i in 0..2 {
            r.validator_updates.push(abci::ValidatorUpdate {
                pub_key: Some(key(i).pub_key.to_proto()),
                power: 0,
            });
        }
    };
    let cases: Vec<(Option<Tweak>, bool, &str)> = vec![
        (
            Some(extra_result),
            false,
            "expected tx results length to match size of transactions in block. Expected 0, got 1",
        ),
        (
            Some(negative_power),
            false,
            "error in validator updates: voting power can't be negative",
        ),
        (
            Some(missing_key),
            false,
            "error in validator updates: fromproto: key type <nil> is not supported",
        ),
        (
            Some(remove_stranger),
            false,
            "commit failed for application",
        ),
        (
            Some(remove_everyone),
            false,
            "commit failed for application",
        ),
        (None, true, "commit failed for application: app is gone"),
    ];
    for (tweak, fail_commit, want) in cases {
        let mut s = scripted(tweak, fail_commit, (1, 1));
        let before = saved_state(&s.sdb);
        let err = s
            .exec
            .apply_verified_block(&s.state, s.block_id.clone(), &mut s.block)
            .unwrap_err()
            .to_string();
        assert!(err.contains(want), "want {want:?}, got {err:?}");
        assert_eq!(saved_state(&s.sdb), before, "{want}");
        assert_eq!(saved_state(&s.sdb).last_block_height, 1, "{want}");
        assert_eq!(s.disk.lock().unwrap().height, 1, "app committed: {want}");
    }

    // The same block with a healthy app.
    let mut s = scripted(None, false, (1, 1));
    let new_state = s
        .exec
        .apply_verified_block(&s.state, s.block_id.clone(), &mut s.block)
        .unwrap();
    assert_eq!(new_state.last_block_height, 2);
    let saved = saved_state(&s.sdb);
    assert_eq!(
        (
            saved.last_block_height,
            &saved.last_block_id,
            &saved.app_hash
        ),
        (2, &s.block_id, &new_state.app_hash)
    );
    assert_eq!(s.disk.lock().unwrap().height, 2);
}

/// Only `ACCEPT` and `REJECT` are answers. Any other status from the app
/// is an error for `ProcessProposal` and `VerifyVoteExtension`, never a
/// silent accept.
#[test]
fn unknown_app_statuses_are_errors() {
    let mut s = scripted(None, false, (1, 1));
    assert!(s.exec.process_proposal(&mut s.block, &s.state).unwrap());
    s.exec.verify_vote_extension(&Vote::default()).unwrap();

    let mut s = scripted(None, false, (2, 2));
    assert!(!s.exec.process_proposal(&mut s.block, &s.state).unwrap());
    let err = s
        .exec
        .verify_vote_extension(&Vote::default())
        .unwrap_err()
        .to_string();
    assert_eq!(err, "invalid vote extension");

    for status in [0, 3, -1] {
        let mut s = scripted(None, false, (status, status));
        let err = s
            .exec
            .process_proposal(&mut s.block, &s.state)
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!("ProcessProposal responded with status {status}")
        );
        let err = s
            .exec
            .verify_vote_extension(&Vote::default())
            .unwrap_err()
            .to_string();
        assert_eq!(
            err,
            format!("VerifyVoteExtension responded with status {status}")
        );
    }
}

/// `ExtendVote` is for the block the vote names. For another block the
/// app is not asked.
#[test]
fn extend_vote_refuses_a_vote_for_another_block() {
    let mut s = scripted(None, false, (1, 1));
    let mut vote = Vote {
        vote_type: ctypes::vote::PRECOMMIT_TYPE,
        height: 2,
        block_id: s.block_id.clone(),
        ..Default::default()
    };
    vote.block_id.hash[0] ^= 1;
    let err = s
        .exec
        .extend_vote(&vote, &mut s.block, &s.state)
        .unwrap_err()
        .to_string();
    assert_eq!(
        err,
        "vote's hash does not match the block it is referring to"
    );
    assert!(s.extend_requests.lock().unwrap().is_empty());

    vote.block_id = s.block_id.clone();
    let ext = s.exec.extend_vote(&vote, &mut s.block, &s.state).unwrap();
    assert_eq!(ext, b"extension");
    assert_eq!(
        *s.extend_requests.lock().unwrap(),
        vec![(s.block_id.hash.clone(), 2)]
    );
}

/// `Bootstrap` (state sync) on an empty store saves the state and the
/// three validator sets and the params that the next block needs, and
/// nothing for earlier heights.
#[test]
fn bootstrap_saves_what_the_next_block_needs() {
    let (_bdb, sdb, _disk) = chain(3);
    let mut state = saved_state(&sdb);
    assert_eq!(state.last_block_height, 3);

    // As in Go, the params are saved only if the state says they changed
    // at the bootstrap height. The state provider sets that height; a
    // state that does not have it gives a store without loadable params.
    let ss = StateStore::new(mem());
    ss.bootstrap(&state).unwrap();
    assert_eq!(
        ss.load_consensus_params(4).unwrap_err().to_string(),
        "couldn't find consensus params at height 1 as last changed from height 4"
    );
    state.last_height_consensus_params_changed = 4;

    let fresh = mem();
    let ss = StateStore::new(fresh.clone());
    assert!(ss.load().unwrap().is_none());
    ss.bootstrap(&state).unwrap();

    let loaded = saved_state(&fresh);
    assert_eq!(
        (
            loaded.last_block_height,
            &loaded.last_block_id,
            &loaded.app_hash
        ),
        (3, &state.last_block_id, &state.app_hash)
    );
    for (height, want) in [
        (3, &state.last_validators),
        (4, &state.validators),
        (5, &state.next_validators),
    ] {
        assert_eq!(
            ss.load_validators(height).unwrap().validators,
            want.validators,
            "height {height}"
        );
    }
    assert_eq!(ss.load_consensus_params(4).unwrap(), state.consensus_params);
    for height in [2, 6] {
        assert_eq!(
            ss.load_validators(height).unwrap_err().to_string(),
            format!("could not find validator set for height #{height}")
        );
    }
}

/// The handshake uses the last `FinalizeBlock` response when the app
/// committed a block that the state did not. The store gives it for that
/// one height only.
#[test]
fn last_finalize_block_response_is_for_one_height_only() {
    let empty = StateStore::new(mem());
    assert_eq!(
        empty
            .load_last_finalize_block_response(1)
            .unwrap_err()
            .to_string(),
        "no last ABCI response has been persisted"
    );

    let (_bdb, sdb, disk) = chain(2);
    let ss = StateStore::new(sdb.clone());
    let resp = ss.load_last_finalize_block_response(2).unwrap();
    assert_eq!(resp.app_hash, disk.hash);
    assert_eq!(resp.app_hash, saved_state(&sdb).app_hash);
    for height in [1, 3] {
        assert_eq!(
            ss.load_last_finalize_block_response(height)
                .unwrap_err()
                .to_string(),
            format!("expected height {height} but last stored abci responses was at height 2")
        );
    }
}

/// `PruneStates` refuses ranges that make no sense or that end at a
/// height the store has no records for. A refused call deletes nothing.
#[test]
fn prune_states_refuses_bad_ranges_and_deletes_nothing() {
    let (_bdb, sdb, _disk) = chain(4);
    let ss = StateStore::new(sdb.clone());
    let before = dump(sdb.as_ref());
    let cases = [
        (
            (0, 3),
            "from height 0 and to height 3 must be greater than 0",
        ),
        (
            (2, 0),
            "from height 2 and to height 0 must be greater than 0",
        ),
        (
            (-1, 3),
            "from height -1 and to height 3 must be greater than 0",
        ),
        ((3, 3), "from height 3 must be lower than to height 3"),
        ((4, 2), "from height 4 must be lower than to height 2"),
        ((1, 99), "validators at height 99 not found"),
    ];
    for ((from, to), want) in cases {
        assert_eq!(ss.prune_states(from, to, to).unwrap_err().to_string(), want);
        assert_eq!(dump(sdb.as_ref()), before, "{want}");
    }

    // A valid range: the records below `to` go, the ones from `to` stay.
    assert!(ss.prune_states(1, 3, 3).unwrap() > 0);
    assert_ne!(dump(sdb.as_ref()), before);
    for height in [3, 4, 5] {
        ss.load_validators(height).unwrap();
    }
    ss.load_consensus_params(4).unwrap();
}

/// The commit info sent to the app names each validator of the previous
/// height with its vote. A commit that does not line up with that
/// validator set is an error, not a shifted list: the app pays rewards
/// and slashes downtime from it.
#[test]
fn commit_info_must_line_up_with_the_validator_set() {
    let (_node, _, (state, two)) = blocks_one_and_two();
    let vals = &state.last_validators;
    let flag = |f: u8| i32::from(f);

    let info = execution::build_last_commit_info(&two, vals, 1).unwrap();
    assert_eq!(info.round, 0);
    let got: Vec<(Vec<u8>, i64, i32)> = info
        .votes
        .iter()
        .map(|v| {
            let val = v.validator.as_ref().unwrap();
            (val.address.clone(), val.power, v.block_id_flag)
        })
        .collect();
    let want: Vec<(Vec<u8>, i64, i32)> = vals
        .validators
        .iter()
        .map(|v| {
            (
                v.address.clone(),
                v.voting_power,
                flag(BLOCK_ID_FLAG_COMMIT),
            )
        })
        .collect();
    assert_eq!(got, want);

    // The first block has no last commit to report.
    assert_eq!(
        execution::build_last_commit_info(&two, vals, 2).unwrap(),
        abci::CommitInfo::default()
    );
    let mut none = two.clone();
    none.last_commit = None;
    assert_eq!(
        execution::build_last_commit_info(&none, vals, 1)
            .unwrap_err()
            .to_string(),
        "nil LastCommit"
    );
    let mut short = two.clone();
    short.last_commit.as_mut().unwrap().signatures.pop();
    assert_eq!(
        execution::build_last_commit_info(&short, vals, 1)
            .unwrap_err()
            .to_string(),
        "commit size (1) doesn't match validator set length (2) at height 2"
    );

    // The extended form, for PrepareProposal.
    let abci_params = state.consensus_params.abci;
    let ec = two.last_commit.as_ref().unwrap().wrapped_extended_commit();
    let build = |ec: &ExtendedCommit, initial: i64, params: &ctypes::params::AbciParams| {
        execution::build_extended_commit_info(ec, vals, initial, params).map_err(|e| e.to_string())
    };
    let info = build(&ec, 1, &abci_params).unwrap();
    assert_eq!(info.votes.len(), 2);
    for (vote, val) in info.votes.iter().zip(&vals.validators) {
        assert_eq!(vote.validator.as_ref().unwrap().address, val.address);
        assert_eq!(vote.block_id_flag, flag(BLOCK_ID_FLAG_COMMIT));
        assert!(vote.vote_extension.is_empty());
        assert!(vote.extension_signature.is_empty());
    }
    assert_eq!(
        build(&ec, 2, &abci_params).unwrap(),
        abci::ExtendedCommitInfo::default()
    );

    let mut short = ec.clone();
    short.extended_signatures.pop();
    assert_eq!(
        build(&short, 1, &abci_params).unwrap_err(),
        "extended commit size (1) does not match validator set length (2) at height 1"
    );
    let mut swapped = ec.clone();
    swapped.extended_signatures.swap(0, 1);
    assert_eq!(
        build(&swapped, 1, &abci_params).unwrap_err(),
        "validator address of extended commit signature in position 0 does not match the corresponding validator's at height 1"
    );
    // An absent signature has no address to compare.
    let mut absent = ec.clone();
    absent.extended_signatures[0] = ctypes::ExtendedCommitSig::absent();
    let info = build(&absent, 1, &abci_params).unwrap();
    assert_eq!(
        info.votes[0].validator.as_ref().unwrap().address,
        vals.validators[0].address
    );
    assert_ne!(info.votes[0].block_id_flag, flag(BLOCK_ID_FLAG_COMMIT));

    // Vote extension data must be there exactly when extensions are on.
    let mut extra = ec.clone();
    extra.extended_signatures[0].extension = b"extension".to_vec();
    let err = build(&extra, 1, &abci_params).unwrap_err();
    assert!(
        err.starts_with("commit at height 1 has problems with vote extension data; err "),
        "{err}"
    );
    let mut enabled = abci_params;
    enabled.vote_extensions_enable_height = 1;
    let err = build(&ec, 1, &enabled).unwrap_err();
    assert!(
        err.starts_with("commit at height 1 has problems with vote extension data; err "),
        "{err}"
    );
}

/// The app's per-block limits reach the mempool from Info (at startup and
/// after state sync) and from every FinalizeBlock.
#[test]
fn the_apps_block_limits_reach_the_mempool() {
    let limits = abci::BlockLimits {
        max_sdk_gas: 1,
        max_sdk_messages: 2,
        max_zk_proof_messages: 3,
        max_ism_signatures: 4,
    };
    let unlimited = abci::BlockLimits::default();
    let open = |block_limits| {
        let mut app = TestApp::new(Arc::new(Mutex::new(AppDisk::default())));
        app.block_limits = block_limits;
        open_node(mem(), mem(), app, 4)
    };

    let mut node = open(Some(limits));
    assert_eq!(node.pool.block_limits(), unlimited);
    node.exec.load_block_limits().unwrap();
    assert_eq!(node.pool.block_limits(), limits);
    node.pool.set_block_limits(unlimited);
    node.produce(Stop::Complete);
    assert_eq!(node.pool.block_limits(), limits);

    // An app version without limits clears them.
    let mut node = open(None);
    node.pool.set_block_limits(limits);
    node.produce(Stop::Complete);
    assert_eq!(node.pool.block_limits(), unlimited);
}
