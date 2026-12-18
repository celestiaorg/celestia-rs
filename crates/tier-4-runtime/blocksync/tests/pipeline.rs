//! The block sync pipeline (look-ahead verification off the executor
//! thread) against the serial path (`ReactorOptions::pipeline == false`):
//! both must store the same blocks and states, reject the same blocks with
//! the same errors, and never save a block that failed a check.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::type_complexity,
    clippy::items_after_statements,
    reason = "test code: failures panic; shared harness types and local helpers keep tests together"
)]

use std::collections::{BTreeSet, HashMap};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, RwLock};
use std::time::{Duration, Instant};

use blocksync::reactor::Network;
use blocksync::{CommittedDataCheck, Reactor, ReactorOptions, SwitchToConsensus};
use celestia_core_proto::tendermint::blocksync as bc;
use ctypes::proto::abci;
use ctypes::{BLOCK_ID_FLAG_COMMIT, Commit, CommitSig, PubKey, Time, Validator, Vote};
use kvdb::{KvBackend, MemBackend};
use nodestore::genesis::GenesisValidator;
use nodestore::{
    AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, State, StateStore,
};
use prost::Message as _;

/// What the test app does besides hashing the txs into its app hash.
#[derive(Debug, Clone, Default)]
struct AppCfg {
    /// `(height, key index, power)`: validator updates of `FinalizeBlock`.
    val_updates: Vec<(i64, u8, i64)>,
    /// `PrepareProposal` at this height returns a data root that does not
    /// commit to the txs (a block only the data check can reject).
    bad_root_height: Option<i64>,
    /// `FinalizeBlock` takes this long (so the look-ahead stage gets to
    /// run beside it).
    finalize_delay: Duration,
    /// `FinalizeBlock` of one height waits here until the test lets go.
    gate: Option<Arc<Gate>>,
    /// `FinalizeBlock` of this height panics.
    panic_finalize_at: Option<i64>,
    /// Records whether each block save ran beside its `FinalizeBlock`.
    probe: Option<Arc<Probe>>,
    /// The save of this block fails (a crash before it reached the disk).
    fail_block_save_at: Option<i64>,
    /// The save of this block panics in the block database.
    panic_block_save_at: Option<i64>,
    /// `Commit` of this height fails (a crash after the block was saved
    /// and executed, before the app committed).
    fail_commit_at: Option<i64>,
    /// The state database fails once the app committed this height (a
    /// crash between the app's `Commit` and the state save).
    fail_state_save_at: Option<i64>,
}

/// Holds `FinalizeBlock` of `height` until [`Gate::open`].
#[derive(Debug)]
struct Gate {
    height: i64,
    /// (entered, open)
    state: Mutex<(bool, bool)>,
    changed: std::sync::Condvar,
}

impl Gate {
    fn new(height: i64) -> Arc<Self> {
        Arc::new(Self {
            height,
            state: Mutex::new((false, false)),
            changed: std::sync::Condvar::new(),
        })
    }

    fn wait(&self, done: impl Fn(&(bool, bool)) -> bool) {
        let g = self.state.lock().unwrap();
        let (_g, res) = self
            .changed
            .wait_timeout_while(g, Duration::from_secs(30), |s| !done(s))
            .unwrap();
        assert!(!res.timed_out(), "gate at height {} timed out", self.height);
    }

    /// Called by the app.
    fn pass(&self) {
        self.state.lock().unwrap().0 = true;
        self.changed.notify_all();
        self.wait(|s| s.1);
    }

    fn wait_entered(&self) {
        self.wait(|s| s.0);
    }

    fn open(&self) {
        self.state.lock().unwrap().1 = true;
        self.changed.notify_all();
    }
}

/// What the block database and the app saw of each other.
#[derive(Debug, Default)]
struct Probe {
    /// The height `FinalizeBlock` was last entered for.
    finalizing: Mutex<i64>,
    entered: std::sync::Condvar,
    /// Block saves that started before / only with their `FinalizeBlock`.
    serial: AtomicUsize,
    overlapped: AtomicUsize,
}

/// A database of a [`Home`] with the faults and probes of `cfg`.
#[derive(Debug)]
struct HookedDb {
    inner: MemBackend,
    cfg: AppCfg,
    app: Arc<Mutex<AppDisk>>,
    blocks: bool,
}

/// The height of the block a block store batch saves.
fn saved_block(batch: &kvdb::WriteBatch) -> Option<i64> {
    batch.ops().iter().find_map(|op| match op {
        kvdb::Op::Put(k, _) => std::str::from_utf8(k)
            .ok()?
            .strip_prefix("H:")?
            .parse()
            .ok(),
        kvdb::Op::Delete(_) => None,
    })
}

impl KvBackend for HookedDb {
    fn get(&self, key: &[u8]) -> kvdb::Result<Option<Vec<u8>>> {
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
    fn write(&self, batch: kvdb::WriteBatch) -> kvdb::Result<()> {
        if !self.blocks {
            let app_height = self.app.lock().unwrap().height;
            if self.cfg.fail_state_save_at.is_some_and(|h| app_height >= h) {
                return Err(kvdb::Error::new("crash before the state save"));
            }
        } else if let Some(height) = saved_block(&batch) {
            assert_ne!(
                self.cfg.panic_block_save_at,
                Some(height),
                "the block database panicked"
            );
            if self.cfg.fail_block_save_at == Some(height) {
                return Err(kvdb::Error::new("crash before the block save"));
            }
            if let Some(probe) = &self.cfg.probe {
                // Wait for FinalizeBlock of this block: it only comes
                // while the save is pending if the two run concurrently.
                let g = probe.finalizing.lock().unwrap();
                let (g, res) = probe
                    .entered
                    .wait_timeout_while(g, Duration::from_millis(300), |h| *h < height)
                    .unwrap();
                drop(g);
                if res.timed_out() {
                    probe.serial.fetch_add(1, Ordering::SeqCst);
                } else {
                    probe.overlapped.fetch_add(1, Ordering::SeqCst);
                    // a save slower than the execution beside it
                    std::thread::sleep(Duration::from_millis(15));
                }
            }
        }
        self.inner.write(batch)
    }
    fn sync(&self) -> kvdb::Result<()> {
        self.inner.sync()
    }
}

/// The part of the app that survives a restart.
#[derive(Debug, Default)]
struct AppDisk {
    height: i64,
    hash: Vec<u8>,
}

#[derive(Debug)]
struct TestApp {
    cfg: AppCfg,
    disk: Arc<Mutex<AppDisk>>,
    /// The block database (to check the block store invariant).
    blocks: MemBackend,
    pending: Option<(i64, Vec<u8>)>,
}

impl AppConn for TestApp {
    fn info(&mut self) -> nodestore::Result<abci::ResponseInfo> {
        let d = self.disk.lock().unwrap();
        Ok(abci::ResponseInfo {
            last_block_height: d.height,
            last_block_app_hash: d.hash.clone(),
            app_version: 1,
            ..Default::default()
        })
    }
    fn init_chain(
        &mut self,
        _: abci::RequestInitChain,
    ) -> nodestore::Result<abci::ResponseInitChain> {
        let hash = hash::sha256(b"genesis").to_vec();
        self.disk.lock().unwrap().hash.clone_from(&hash);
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
        let mut root = ctypes::txs_hash(&txs);
        if self.cfg.bad_root_height == Some(req.height) {
            root[0] ^= 1;
        }
        Ok(abci::ResponsePrepareProposal {
            data_root_hash: root,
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
        let (height, hash) = {
            let d = self.disk.lock().unwrap();
            (d.height, d.hash.clone())
        };
        assert_eq!(req.height, height + 1);
        assert_ne!(
            self.cfg.panic_finalize_at,
            Some(req.height),
            "FinalizeBlock panicked"
        );
        if let Some(gate) = self.cfg.gate.as_ref().filter(|g| g.height == req.height) {
            gate.pass();
        }
        if let Some(probe) = &self.cfg.probe {
            *probe.finalizing.lock().unwrap() = req.height;
            probe.entered.notify_all();
        }
        std::thread::sleep(self.cfg.finalize_delay);
        let mut buf = hash;
        buf.extend_from_slice(&req.height.to_be_bytes());
        for t in &req.txs {
            buf.extend_from_slice(t);
        }
        let h = hash::sha256(&buf).to_vec();
        self.pending = Some((req.height, h.clone()));
        let updates: Vec<Validator> = self
            .cfg
            .val_updates
            .iter()
            .filter(|(at, ..)| *at == req.height)
            .map(|(_, k, power)| Validator::new(key(*k).pub_key, *power))
            .collect();
        Ok(abci::ResponseFinalizeBlock {
            tx_results: req
                .txs
                .iter()
                .map(|_| abci::ExecTxResult::default())
                .collect(),
            app_hash: h,
            validator_updates: updates
                .iter()
                .map(|v| abci::ValidatorUpdate {
                    pub_key: Some(v.pub_key.to_proto()),
                    power: v.voting_power,
                })
                .collect(),
            ..Default::default()
        })
    }
    fn commit(&mut self) -> nodestore::Result<abci::ResponseCommit> {
        if let Some((h, hash)) = self.pending.take() {
            // What the handshake needs after a crash: the app is never
            // ahead of the block store.
            assert!(
                self.blocks
                    .get(format!("H:{h}").as_bytes())
                    .unwrap()
                    .is_some(),
                "the app commits block {h} before it is in the block store"
            );
            if self.cfg.fail_commit_at == Some(h) {
                return Err(nodestore::Error::new("crash before the app commit"));
            }
            let mut d = self.disk.lock().unwrap();
            d.height = h;
            d.hash = hash;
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
    priv_key: crypto::ed25519::PrivateKeyBytes,
    pub_key: PubKey,
}

fn key(i: u8) -> Key {
    let pk = crypto::ed25519::private_key_from_seed(&[i + 1; 32]);
    let pubk = crypto::ed25519::public_key_from_private_key(&pk).unwrap();
    Key {
        priv_key: pk,
        pub_key: PubKey::Ed25519(pubk),
    }
}

/// Genesis with validators `key(0..4)`; `key(4)` and `key(5)` can join.
fn genesis() -> GenesisDoc {
    let mut g = GenesisDoc {
        genesis_time: Time::from_unix(1_700_000_000, 0),
        chain_id: "pipeline-chain".into(),
        initial_height: 1,
        consensus_params: ctypes::ConsensusParams::default_params(),
        validators: (0..4)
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

/// The databases and app state of a node: what is left after a crash.
#[derive(Debug, Clone, Default)]
struct Home {
    blocks: MemBackend,
    states: MemBackend,
    app: Arc<Mutex<AppDisk>>,
}

fn dump(db: &MemBackend) -> Vec<(Vec<u8>, Vec<u8>)> {
    db.range(None, None, false)
        .unwrap()
        .map(Result::unwrap)
        .collect()
}

struct Node {
    home: Home,
    exec: BlockExecutor,
    state: State,
    bs: BlockStore,
    ss: StateStore,
    pool: Arc<mempool::TxPool>,
}

/// Opens (or reopens) a node on `home` and runs the ABCI handshake.
fn open_node(g: &GenesisDoc, home: &Home, cfg: &AppCfg) -> Node {
    let db = |inner: &MemBackend, blocks: bool| {
        Arc::new(HookedDb {
            inner: inner.clone(),
            cfg: cfg.clone(),
            app: Arc::clone(&home.app),
            blocks,
        })
    };
    let bs = BlockStore::new(db(&home.blocks, true)).unwrap();
    let ss = StateStore::new(db(&home.states, false));
    let state = ss.load_from_db_or_genesis(g).unwrap();
    let pool = Arc::new(mempool::TxPool::new(
        mempool::MempoolConfig::celestia_app(),
        Arc::new(AcceptAll),
        0,
    ));
    let app = TestApp {
        cfg: cfg.clone(),
        disk: Arc::clone(&home.app),
        blocks: home.blocks.clone(),
        pending: None,
    };
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(app),
        pool.clone(),
        Box::new(MemEvidencePool::new(ss.clone(), bs.clone())),
    );
    let mut hs = Handshaker::new(
        ss.clone(),
        state,
        bs.clone(),
        g,
        Time::from_unix(1_900_000_000, 0),
    );
    let state = hs.handshake(&mut exec).unwrap();
    Node {
        home: home.clone(),
        exec,
        state,
        bs,
        ss,
        pool,
    }
}

fn sign_commit(state: &State, keys: &[Key], bid: &ctypes::BlockId, height: i64, t: Time) -> Commit {
    let signatures = state
        .validators
        .validators
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let k = keys
                .iter()
                .find(|k| k.pub_key.address() == v.address)
                .unwrap();
            let vote = Vote {
                vote_type: ctypes::vote::PRECOMMIT_TYPE,
                height,
                round: 0,
                block_id: bid.clone(),
                timestamp: Time::from_unix(t.seconds + 1 + i64::try_from(i).unwrap(), 0),
                validator_address: v.address.clone(),
                validator_index: i32::try_from(i).unwrap(),
                ..Default::default()
            };
            let sb = ctypes::canonical::vote_sign_bytes(&state.chain_id, &vote.to_proto()).unwrap();
            CommitSig {
                block_id_flag: BLOCK_ID_FLAG_COMMIT,
                validator_address: v.address.clone(),
                timestamp: vote.timestamp,
                signature: crypto::ed25519::sign(&k.priv_key, &sb).unwrap().to_vec(),
            }
        })
        .collect();
    Commit {
        height,
        round: 0,
        block_id: bid.clone(),
        signatures,
    }
}

impl Node {
    fn produce(&mut self, keys: &[Key]) {
        let height = self.state.last_block_height + 1;
        for i in 0..3 {
            self.pool
                .check_tx(
                    format!("tx-{height}-{i}").as_bytes(),
                    mempool::TxInfo::default(),
                )
                .unwrap();
        }
        let proposer = self.state.validators.get_proposer().unwrap().address;
        let lec = if self.state.last_block_height == 0 {
            ctypes::ExtendedCommit::default()
        } else {
            self.bs
                .load_seen_commit(self.state.last_block_height)
                .unwrap()
                .unwrap()
                .wrapped_extended_commit()
        };
        let state = self.state.clone();
        let (mut block, parts) = self
            .exec
            .create_proposal_block(height, &state, &lec, proposer)
            .unwrap();
        let bid = nodestore::execution::block_id_of(&mut block, &parts);
        let commit = sign_commit(&state, keys, &bid, height, block.header.time);
        self.bs.save_block(&mut block, &parts, &commit).unwrap();
        self.state = self
            .exec
            .apply_verified_block(&state, bid, &mut block)
            .unwrap();
    }
}

/// The stores of a node that serves its chain (shareable across threads).
#[derive(Debug, Clone)]
struct Served {
    state: State,
    bs: BlockStore,
    ss: StateStore,
}

/// A chain of `n_blocks` produced by a node running `cfg`.
fn chain(n_blocks: i64, cfg: &AppCfg) -> (GenesisDoc, Served) {
    let g = genesis();
    let keys: Vec<Key> = (0..6).map(key).collect();
    let mut node = open_node(&g, &Home::default(), cfg);
    for _ in 0..n_blocks {
        node.produce(&keys);
    }
    let served = Served {
        state: node.state.clone(),
        bs: node.bs.clone(),
        ss: node.ss.clone(),
    };
    (g, served)
}

/// In-memory network: delivers messages synchronously to the target
/// reactor; records disconnects.
#[derive(Default)]
struct Net {
    reactors: RwLock<HashMap<String, Arc<Reactor>>>,
    stopped: Mutex<Vec<(String, String)>>,
    /// `(sender, height)` of every block response, in order.
    served: Mutex<Vec<(String, i64)>>,
    /// Rewrites messages in transit.
    tamper: Mutex<Option<Box<dyn Fn(Vec<u8>) -> Vec<u8> + Send>>>,
}

struct Endpoint {
    me: String,
    net: Arc<Net>,
}

impl Network for Endpoint {
    fn try_send(&self, peer: &str, msg: Vec<u8>) -> bool {
        if self
            .net
            .stopped
            .lock()
            .unwrap()
            .iter()
            .any(|(p, _)| p == peer || p == &self.me)
        {
            return false;
        }
        if let Ok(bc::Message {
            sum: Some(bc::message::Sum::BlockResponse(br)),
        }) = bc::Message::decode(msg.as_slice())
        {
            let height = br.block.and_then(|b| b.header).map_or(0, |h| h.height);
            self.net
                .served
                .lock()
                .unwrap()
                .push((self.me.clone(), height));
        }
        let msg = match &*self.net.tamper.lock().unwrap() {
            Some(f) => f(msg),
            None => msg,
        };
        let Some(r) = self.net.reactors.read().unwrap().get(peer).cloned() else {
            return false;
        };
        if let Err(e) = r.receive_bytes(&self.me, &msg) {
            self.net.stopped.lock().unwrap().push((self.me.clone(), e));
        }
        true
    }
    fn broadcast(&self, msg: Vec<u8>) {
        let peers: Vec<String> = self.net.reactors.read().unwrap().keys().cloned().collect();
        for p in peers {
            if p != self.me {
                self.try_send(&p, msg.clone());
            }
        }
    }
    fn stop_peer_for_error(&self, peer: &str, reason: &str) {
        self.net
            .stopped
            .lock()
            .unwrap()
            .push((peer.to_owned(), reason.to_owned()));
        if let Some(r) = self.net.reactors.read().unwrap().get(&self.me) {
            r.pool().remove_peer(peer);
        }
    }
}

fn reactor(
    state: &State,
    bs: &BlockStore,
    ss: &StateStore,
    name: &str,
    net: &Arc<Net>,
    opts: ReactorOptions,
) -> Arc<Reactor> {
    let r = Arc::new(Reactor::new(state, bs.clone(), ss.clone(), 0, opts).unwrap());
    r.set_network(Arc::new(Endpoint {
        me: name.into(),
        net: Arc::clone(net),
    }));
    net.reactors
        .write()
        .unwrap()
        .insert(name.into(), Arc::clone(&r));
    r
}

/// The data check of the tests: the txs must hash to the header's data
/// root. Records every height it was asked about.
#[derive(Debug, Default)]
struct RootCheck {
    seen: Mutex<Vec<i64>>,
}

impl CommittedDataCheck for RootCheck {
    fn check(&self, block: &ctypes::Block) -> Option<Result<(), String>> {
        self.seen.lock().unwrap().push(block.header.height);
        if ctypes::txs_hash(&block.data.txs) == block.header.data_hash {
            Some(Ok(()))
        } else {
            Some(Err("data root mismatch".into()))
        }
    }
}

/// Everything a sync left behind.
#[derive(Debug, PartialEq, Eq)]
struct Synced {
    height: i64,
    app_hash: Vec<u8>,
    app_height: i64,
    blocks_db: Vec<(Vec<u8>, Vec<u8>)>,
    states_db: Vec<(Vec<u8>, Vec<u8>)>,
    /// The distinct reasons peers were stopped for.
    stop_reasons: BTreeSet<String>,
}

struct Run {
    synced: Synced,
    reason: SwitchToConsensus,
    stopped: Vec<(String, String)>,
    checked: Vec<i64>,
    timings: blocksync::SyncTimings,
    client: Node,
}

/// Block-syncs a fresh node from `peers` serving `server`'s chain, for at
/// most `secs` seconds.
fn sync_from(
    g: &GenesisDoc,
    server: &Served,
    app: &AppCfg,
    peers: &[&str],
    pipeline: bool,
    tamper: Option<Box<dyn Fn(Vec<u8>) -> Vec<u8> + Send>>,
    secs: u64,
) -> Run {
    let home = Home::default();
    sync_home(
        g,
        server,
        &home,
        app,
        peers,
        pipeline,
        tamper,
        secs,
        to_tip(server),
        None,
    )
    .unwrap()
}

/// Something a test does to the client's reactor and network while the
/// sync runs.
type During<'a> = Option<&'a (dyn Fn(&Reactor, &Net) + Sync)>;

/// How a test sync ends.
#[derive(Debug, Clone, Copy)]
enum End {
    /// The reactor switches to consensus (`IsCaughtUp`). That happens once
    /// the pool height reaches the highest peer height minus one, that is
    /// as soon as the block before the last verifiable one is applied, and
    /// it is checked once a second: the last block is applied or not
    /// depending on where that check falls. Go's `IsCaughtUp` hands over at
    /// the same point.
    CaughtUp,
    /// No switch to consensus: the sync stops once this height is applied
    /// (or at the deadline), so the end height does not depend on timing.
    At(i64),
}

/// The last height a node can sync from `server`: the next block's commit
/// verifies it.
fn to_tip(server: &Served) -> End {
    End::At(server.bs.height() - 1)
}

/// As [`sync_from`] for a node on `home`; the error when block sync
/// failed.
#[allow(
    clippy::too_many_arguments,
    reason = "test helper: one argument per part of the node run it starts, as sync_from takes"
)]
fn sync_home(
    g: &GenesisDoc,
    server: &Served,
    home: &Home,
    app: &AppCfg,
    peers: &[&str],
    pipeline: bool,
    tamper: Option<Box<dyn Fn(Vec<u8>) -> Vec<u8> + Send>>,
    secs: u64,
    end: End,
    during: During<'_>,
) -> Result<Run, String> {
    // the same app as the chain's, taking a while to execute a block
    let cfg = AppCfg {
        finalize_delay: Duration::from_millis(2),
        ..app.clone()
    };
    let mut client = open_node(g, home, &cfg);
    let net = Arc::new(Net::default());
    *net.tamper.lock().unwrap() = tamper;
    for p in peers {
        reactor(
            &server.state,
            &server.bs,
            &server.ss,
            p,
            &net,
            ReactorOptions::default(),
        );
    }
    let check = Arc::new(RootCheck::default());
    let rc = reactor(
        &client.state,
        &client.bs,
        &client.ss,
        "client",
        &net,
        ReactorOptions {
            pipeline,
            committed_data_check: Some(Arc::clone(&check) as Arc<dyn CommittedDataCheck>),
            ..ReactorOptions::default()
        },
    );
    for p in peers {
        let rp = net.reactors.read().unwrap().get(*p).cloned().unwrap();
        rp.add_peer_id("client");
        rc.add_peer_id(p);
    }
    let deadline = Instant::now() + Duration::from_secs(secs);
    let state = client.state.clone();
    let out = std::thread::scope(|scope| {
        if let Some(during) = during {
            let (rc, net) = (&rc, &net);
            scope.spawn(move || during(rc, net));
        }
        let switch_to_consensus = matches!(end, End::CaughtUp);
        rc.run_sync(
            state,
            &mut client.exec,
            false,
            switch_to_consensus,
            &mut |s| {
                Instant::now() > deadline || matches!(end, End::At(h) if s.last_block_height >= h)
            },
        )
    })?;
    assert!(rc.pipeline_is_idle(), "a stage holds work after the sync");
    let stopped = net.stopped.lock().unwrap().clone();
    let app = client.home.app.lock().unwrap();
    let synced = Synced {
        height: out.state.last_block_height,
        app_hash: out.state.app_hash.clone(),
        app_height: app.height,
        blocks_db: dump(&client.home.blocks),
        states_db: dump(&client.home.states),
        stop_reasons: stopped.iter().map(|(_, r)| r.clone()).collect(),
    };
    drop(app);
    assert_eq!(client.bs.height(), synced.height);
    let saved = client.ss.load().unwrap().unwrap();
    assert_eq!(saved.last_block_height, out.state.last_block_height);
    assert_eq!(saved.last_block_id, out.state.last_block_id);
    assert_eq!(saved.app_hash, out.state.app_hash);
    assert_eq!(saved.validators.hash(), out.state.validators.hash());
    let checked = check.seen.lock().unwrap().clone();
    Ok(Run {
        synced,
        reason: out.reason,
        stopped,
        checked,
        timings: rc.timings(),
        client,
    })
}

/// Runs `f` on its own thread; a hang fails the test instead of the suite.
fn within<T: Send + 'static>(
    secs: u64,
    f: impl FnOnce() -> T + Send + 'static,
) -> std::thread::Result<T> {
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let _ = tx.send(std::panic::catch_unwind(std::panic::AssertUnwindSafe(f)));
    });
    rx.recv_timeout(Duration::from_secs(secs))
        .expect("block sync hangs")
}

/// Runs the same sync on the serial path and on the pipeline.
fn both(run: impl Fn(bool) -> Run + Sync) -> (Run, Run) {
    std::thread::scope(|s| {
        let serial = s.spawn(|| run(false));
        let piped = s.spawn(|| run(true));
        (serial.join().unwrap(), piped.join().unwrap())
    })
}

/// A validator joins (key 4 at height 5), one changes power (key 0 at
/// height 9) and one leaves (key 1 at height 13).
fn changing_validators() -> AppCfg {
    AppCfg {
        val_updates: vec![(5, 4, 10), (9, 0, 25), (13, 1, 0)],
        ..AppCfg::default()
    }
}

#[test]
fn pipeline_stores_the_same_blocks_and_states_as_the_serial_path() {
    let app = changing_validators();
    let (g, server) = chain(40, &app);
    // the validator set really changed along the chain
    let sets: BTreeSet<Vec<u8>> = (1..=40)
        .map(|h| server.ss.load_validators(h).unwrap().hash())
        .collect();
    assert!(sets.len() >= 4, "{} validator sets", sets.len());

    let (serial, piped) =
        both(|pipeline| sync_from(&g, &server, &app, &["s1", "s2"], pipeline, None, 60));
    for run in [&serial, &piped] {
        assert_eq!(run.reason, SwitchToConsensus::Stopped);
        assert_eq!(run.synced.height, 39);
        assert_eq!(run.synced.app_height, 39);
        assert!(run.stopped.is_empty(), "{:?}", run.stopped);
        // every block was data-checked exactly once (the look-ahead stage
        // may check a block while the executor checks the one before)
        let mut checked = run.checked.clone();
        checked.sort_unstable();
        assert_eq!(checked, (1..=39).collect::<Vec<_>>());
        for h in 1..=39 {
            assert_eq!(
                run.client.bs.load_block(h).unwrap(),
                server.bs.load_block(h).unwrap(),
                "block {h}"
            );
            assert_eq!(
                run.client.ss.load_validators(h).unwrap(),
                server.ss.load_validators(h).unwrap(),
                "validators {h}"
            );
        }
        assert_eq!(
            run.synced.app_hash,
            server.bs.load_block(40).unwrap().unwrap().header.app_hash
        );
    }
    assert_eq!(serial.synced, piped.synced);
    // the serial path does everything on the executor thread; the pipeline
    // prepared blocks ahead of it
    assert_eq!(serial.timings.prepared, 0);
    assert_eq!(serial.timings.lookahead, Duration::ZERO);
    assert!(piped.timings.prepared > 0, "{:?}", piped.timings);
    assert!(piped.timings.lookahead > Duration::ZERO);
    // including commits verified ahead with the next validator set
    assert!(piped.timings.commits_ahead > 0, "{:?}", piped.timings);
    assert_eq!(serial.timings.commits_ahead, 0);
    assert_eq!(piped.timings.blocks, 39);
}

type BlockEdit = fn(&mut celestia_core_proto::tendermint::types::Block);
type Tamper = Option<Box<dyn Fn(Vec<u8>) -> Vec<u8> + Send>>;

/// Rewrites `BlockResponse`s in transit, whoever sends them: for each
/// `(height, n)` of `plan` the `n`th response (from 0) for that height.
/// Also returns the number of responses seen per height.
fn tamper(plan: Vec<(i64, usize)>, edit: BlockEdit) -> (Arc<Mutex<HashMap<i64, usize>>>, Tamper) {
    let seen = Arc::new(Mutex::new(HashMap::new()));
    let counts = Arc::clone(&seen);
    let f = move |msg: Vec<u8>| {
        let mut m = bc::Message::decode(msg.as_slice()).unwrap();
        let Some(bc::message::Sum::BlockResponse(br)) = &mut m.sum else {
            return msg;
        };
        let Some(b) = br.block.as_mut() else {
            return msg;
        };
        let height = b.header.as_ref().map_or(0, |h| h.height);
        let n = {
            let mut counts = counts.lock().unwrap();
            let n = counts.entry(height).or_insert(0usize);
            *n += 1;
            *n - 1
        };
        if !plan.contains(&(height, n)) {
            return msg;
        }
        edit(b);
        m.encode_to_vec()
    };
    (seen, Some(Box::new(f)))
}

/// Other txs: the header (and so the block hash) is unchanged, but the
/// parts are not the ones the commit signed.
fn flip_tx(b: &mut celestia_core_proto::tendermint::types::Block) {
    let tx = b.data.as_mut().unwrap().txs.first_mut().unwrap();
    tx[0] ^= 1;
}

const PEERS: [&str; 5] = ["p1", "p2", "p3", "p4", "p5"];

/// A block tampered in transit at a height the look-ahead stage sees
/// before the executor: both paths must stop peers for the same error,
/// take the block from another peer and end with the same stores.
fn tampered_in_transit(edit: BlockEdit, tampered_height: i64, expect: &str) {
    let app = changing_validators();
    let (g, server) = chain(30, &app);
    let (serial, piped) = both(|pipeline| {
        let (seen, tamper) = tamper(vec![(tampered_height, 0)], edit);
        let run = sync_from(&g, &server, &app, &PEERS, pipeline, tamper, 60);
        assert!(
            seen.lock().unwrap()[&tampered_height] >= 2,
            "tampered block not redone"
        );
        run
    });
    for run in [&serial, &piped] {
        assert_eq!(run.reason, SwitchToConsensus::Stopped);
        assert_eq!(run.synced.height, 29);
        assert!(!run.stopped.is_empty());
        for (peer, reason) in &run.stopped {
            assert!(
                reason.starts_with("reactor validation error: "),
                "{peer}: {reason}"
            );
            assert!(reason.contains(expect), "{peer}: {reason}");
        }
        for h in 1..=29 {
            assert_eq!(
                run.client.bs.load_block(h).unwrap(),
                server.bs.load_block(h).unwrap(),
                "block {h}"
            );
        }
    }
    assert_eq!(serial.synced, piped.synced);
}

#[test]
fn block_with_a_bad_part_set_is_rejected_like_on_the_serial_path() {
    tampered_in_transit(flip_tx, 12, "wrong block ID");
}

#[test]
fn block_replaced_after_look_ahead_is_verified_again() {
    // Block 12 arrives intact and the look-ahead stage verifies it while
    // block 11 is checked. Block 11 was tampered with, so the peers of 11
    // and 12 are removed and both blocks are asked for again; this time
    // block 12 is the tampered one. A result remembered for height 12
    // would accept it: it must be rejected for its own error, exactly as
    // on the serial path.
    let app = changing_validators();
    let (g, server) = chain(30, &app);
    let (serial, piped) = both(|pipeline| {
        let (seen, tamper) = tamper(vec![(11, 0), (12, 1)], flip_tx);
        let run = sync_from(&g, &server, &app, &PEERS, pipeline, tamper, 60);
        let seen = seen.lock().unwrap();
        assert!(seen[&11] >= 2, "{seen:?}");
        assert!(seen[&12] >= 3, "{seen:?}");
        run
    });
    for run in [&serial, &piped] {
        assert_eq!(run.reason, SwitchToConsensus::Stopped);
        assert_eq!(run.synced.height, 29);
        // one error for the tampered block 11, another for block 12
        assert_eq!(run.synced.stop_reasons.len(), 2, "{:?}", run.stopped);
        for h in 1..=29 {
            assert_eq!(
                run.client.bs.load_block(h).unwrap(),
                server.bs.load_block(h).unwrap(),
                "block {h}"
            );
        }
    }
    assert_eq!(serial.synced, piped.synced);
}

#[test]
fn block_with_a_bad_commit_is_rejected_like_on_the_serial_path() {
    // block 13 carries the commit of block 12
    tampered_in_transit(flip_commit_signature, 13, "wrong signature");
}

/// A commit with a wrong signature, in a block that is otherwise
/// well-formed (so that it reaches the pool).
fn flip_commit_signature(b: &mut celestia_core_proto::tendermint::types::Block) {
    let lc = b.last_commit.as_mut().unwrap();
    lc.signatures.first_mut().unwrap().signature[0] ^= 1;
    let hash = Commit::from_proto(lc).unwrap().hash();
    b.header.as_mut().unwrap().last_commit_hash = hash;
}

#[test]
fn commit_verified_ahead_is_not_used_for_a_replaced_successor() {
    // While block 10 executes, the look-ahead stage verifies block 11 with
    // the commit in block 12. Then the peer that sent block 12 goes away
    // and block 12 comes again from another peer, now with a bad commit;
    // block 11 stays. The result verified with the first block 12 must
    // not stand in for the commit that would be saved with block 11.
    let app = changing_validators();
    let (g, server) = chain(30, &app);
    for pipeline in [false, true] {
        let gate = Gate::new(10);
        let cfg = AppCfg {
            gate: Some(Arc::clone(&gate)),
            ..app.clone()
        };
        let (seen, tamper) = tamper(vec![(12, 1)], flip_commit_signature);
        let during = |rc: &Reactor, net: &Net| {
            gate.wait_entered();
            // time for the look-ahead stage to finish block 11
            std::thread::sleep(Duration::from_millis(300));
            let sender = |h: i64| {
                let log = net.served.lock().unwrap();
                log.iter().rev().find(|(_, x)| *x == h).unwrap().0.clone()
            };
            let (of_11, of_12) = (sender(11), sender(12));
            assert_ne!(of_11, of_12, "one peer sent both blocks");
            rc.pool().remove_peer(&of_12);
            let again = Instant::now() + Duration::from_secs(20);
            while seen.lock().unwrap().get(&12).copied().unwrap_or(0) < 2 {
                assert!(Instant::now() < again, "block 12 was not sent again");
                std::thread::sleep(Duration::from_millis(5));
            }
            gate.open();
        };
        let home = Home::default();
        let run = sync_home(
            &g,
            &server,
            &home,
            &cfg,
            &PEERS,
            pipeline,
            tamper,
            60,
            End::CaughtUp,
            Some(&during),
        )
        .unwrap();
        // This test keeps the switch to consensus (`End::CaughtUp`): it
        // hands over after block 28 or block 29 (see `End::CaughtUp`).
        assert_eq!(run.reason, SwitchToConsensus::CaughtUp);
        assert!(
            (28..=29).contains(&run.synced.height),
            "pipeline {pipeline}: synced to {}",
            run.synced.height
        );
        assert!(
            run.stopped
                .iter()
                .any(|(_, r)| r.contains("wrong signature")),
            "pipeline {pipeline}: {:?}",
            run.stopped
        );
        for h in 1..=run.synced.height {
            assert_eq!(
                run.client.bs.load_block(h).unwrap(),
                server.bs.load_block(h).unwrap(),
                "block {h}"
            );
            assert_eq!(
                run.client.bs.load_seen_commit(h).unwrap(),
                server.bs.load_seen_commit(h).unwrap(),
                "seen commit {h}"
            );
        }
    }
}

#[test]
fn run_sync_returns_when_it_is_stopped_before_its_threads_started() {
    let (g, _) = chain(3, &AppCfg::default());
    for pipeline in [true, false] {
        for _ in 0..40 {
            let g = g.clone();
            let height = within(20, move || {
                let mut client = open_node(&g, &Home::default(), &AppCfg::default());
                let net = Arc::new(Net::default());
                let rc = reactor(
                    &client.state,
                    &client.bs,
                    &client.ss,
                    "client",
                    &net,
                    ReactorOptions {
                        pipeline,
                        ..ReactorOptions::default()
                    },
                );
                let state = client.state.clone();
                let out = rc
                    .run_sync(state, &mut client.exec, false, true, &mut |_| true)
                    .unwrap();
                assert_eq!(out.reason, SwitchToConsensus::Stopped);
                assert!(rc.pipeline_is_idle());
                out.state.last_block_height
            })
            .unwrap();
            assert_eq!(height, 0);
        }
    }
}

#[test]
fn panic_in_finalize_block_ends_the_sync_and_its_threads() {
    // The panic leaves `run_sync` as a panic (as without the pipeline);
    // the stages must not keep it from unwinding.
    let app = changing_validators();
    let (g, server) = chain(20, &app);
    for pipeline in [false, true] {
        let cfg = AppCfg {
            panic_finalize_at: Some(8),
            ..app.clone()
        };
        let (g, server) = (g.clone(), server.clone());
        let home = Home::default();
        let left = home.clone();
        let res = within(60, move || {
            sync_home(
                &g,
                &server,
                &home,
                &cfg,
                &["s1", "s2"],
                pipeline,
                None,
                60,
                to_tip(&server),
                None,
            )
            .map(|_| ())
        });
        let panic = res.expect_err("the panic must reach the caller");
        let msg = panic.downcast_ref::<String>().cloned().unwrap_or_default();
        assert!(msg.contains("FinalizeBlock panicked"), "{msg}");
        // nothing of block 8 but (at most) the block itself was persisted
        assert_eq!(left.app.lock().unwrap().height, 7);
        let ss = StateStore::new(Arc::new(left.states.clone()));
        assert_eq!(ss.load().unwrap().unwrap().last_block_height, 7);
    }
}

#[test]
fn block_with_a_bad_data_root_is_rejected_and_never_saved() {
    // Block 12 is validly committed but its data root does not match its
    // txs: every peer serves it, only the data check can reject it.
    let app = AppCfg {
        bad_root_height: Some(12),
        ..changing_validators()
    };
    let (g, server) = chain(30, &app);
    let (serial, piped) =
        both(|pipeline| sync_from(&g, &server, &app, &["s1", "s2", "s3"], pipeline, None, 6));
    for run in [&serial, &piped] {
        assert_eq!(run.reason, SwitchToConsensus::Stopped);
        assert_eq!(run.synced.height, 11);
        assert_eq!(run.synced.app_height, 11);
        assert_eq!(run.client.bs.height(), 11);
        assert!(run.client.bs.load_block_meta(12).unwrap().is_none());
        assert!(run.client.bs.load_block_part(12, 0).unwrap().is_none());
        assert!(!run.stopped.is_empty());
        let block12 = hex::encode_upper(
            server
                .bs
                .load_block_meta(12)
                .unwrap()
                .unwrap()
                .block_id
                .hash,
        );
        for (peer, reason) in &run.stopped {
            assert_eq!(
                reason,
                &format!(
                    "reactor validation error: committed data of syncing block ({block12}) at height 12 is invalid: data root mismatch"
                ),
                "{peer}"
            );
        }
    }
    assert_eq!(serial.synced, piped.synced);
    // The serial path data-checks nothing after the rejected block; the
    // look-ahead stage is at most one block ahead of the executor, and
    // only on a block whose commit verified.
    assert!(
        serial.checked.iter().all(|h| *h <= 12),
        "{:?}",
        serial.checked
    );
    assert!(
        piped.checked.iter().all(|h| *h <= 13),
        "{:?}",
        piped.checked
    );
}

#[test]
fn block_is_saved_while_it_executes_and_before_the_app_commits_it() {
    // The block database holds every block save until FinalizeBlock of
    // that block was entered (or 300 ms passed), then takes longer than
    // the execution. The app asserts in every Commit that its block is in
    // the block store.
    let app = changing_validators();
    let (g, server) = chain(12, &app);
    let run = |pipeline: bool| {
        let probe = Arc::new(Probe::default());
        let cfg = AppCfg {
            probe: Some(Arc::clone(&probe)),
            ..app.clone()
        };
        let run = sync_from(&g, &server, &cfg, &["s1", "s2"], pipeline, None, 60);
        assert_eq!(run.synced.height, 11);
        (
            run.synced,
            probe.overlapped.load(Ordering::SeqCst),
            probe.serial.load(Ordering::SeqCst),
            run.timings,
        )
    };
    let (serial, piped) = std::thread::scope(|s| {
        let a = s.spawn(|| run(false));
        let b = s.spawn(|| run(true));
        (a.join().unwrap(), b.join().unwrap())
    });
    // serial path: every block is saved before its execution starts
    assert_eq!((serial.1, serial.2), (0, 11));
    assert_eq!(serial.3.save_async, Duration::ZERO);
    // pipeline: every save ran beside FinalizeBlock of its block
    assert_eq!((piped.1, piped.2), (11, 0));
    assert!(piped.3.save_async >= Duration::from_millis(11 * 15));
    assert_eq!(serial.0, piped.0);
}

/// Block sync dies at block 7 with `fault`; the node is then opened again
/// on what the crash left and must sync on to the same result as a node
/// that never crashed.
fn restarts_after(fault: &AppCfg, expect_err: &str, left: (i64, i64, i64)) {
    let app = changing_validators();
    let (g, server) = chain(20, &app);
    let clean = sync_from(&g, &server, &app, &["s1", "s2"], false, None, 60);
    assert_eq!(clean.synced.height, 19);
    for pipeline in [false, true] {
        let home = Home::default();
        let cfg = AppCfg {
            val_updates: app.val_updates.clone(),
            ..fault.clone()
        };
        let err = sync_home(
            &g,
            &server,
            &home,
            &cfg,
            &["s1", "s2"],
            pipeline,
            None,
            60,
            to_tip(&server),
            None,
        )
        .err()
        .expect("block sync must fail");
        assert!(err.contains(expect_err), "{err}");
        // (block store, state, app) heights after the crash
        let after = {
            let bs = BlockStore::new(Arc::new(home.blocks.clone())).unwrap();
            let ss = StateStore::new(Arc::new(home.states.clone()));
            (
                bs.height(),
                ss.load().unwrap().unwrap().last_block_height,
                home.app.lock().unwrap().height,
            )
        };
        assert_eq!(after, left, "pipeline {pipeline}");
        // restart: handshake, then block sync to the end
        let run = sync_home(
            &g,
            &server,
            &home,
            &app,
            &["s1", "s2"],
            pipeline,
            None,
            60,
            to_tip(&server),
            None,
        )
        .unwrap();
        assert_eq!(run.reason, SwitchToConsensus::Stopped);
        assert!(run.stopped.is_empty(), "{:?}", run.stopped);
        assert_eq!(run.synced, clean.synced, "pipeline {pipeline}");
    }
}

#[test]
fn home_restarts_after_a_crash_while_the_block_is_saved_and_executed() {
    // the save of block 7 never reached the disk; its execution had begun
    restarts_after(
        &AppCfg {
            fail_block_save_at: Some(7),
            ..AppCfg::default()
        },
        "failed to save block 7: ",
        (6, 6, 6),
    );
}

#[test]
fn home_restarts_after_a_crash_between_block_save_and_app_commit() {
    restarts_after(
        &AppCfg {
            fail_commit_at: Some(7),
            ..AppCfg::default()
        },
        "crash before the app commit",
        (7, 6, 6),
    );
}

#[test]
fn home_restarts_after_a_crash_between_app_commit_and_state_save() {
    restarts_after(
        &AppCfg {
            fail_state_save_at: Some(7),
            ..AppCfg::default()
        },
        "crash before the state save",
        (7, 6, 7),
    );
}

#[test]
fn panic_in_the_block_writer_is_the_error_of_the_block() {
    // The save of block 8 panics on the writer thread while FinalizeBlock
    // of block 8 runs: block sync returns the save error, its threads end
    // and nothing of block 8 is persisted.
    let app = changing_validators();
    let (g, server) = chain(20, &app);
    let cfg = AppCfg {
        panic_block_save_at: Some(8),
        ..app.clone()
    };
    let home = Home::default();
    let left = home.clone();
    let err = within(60, move || {
        sync_home(
            &g,
            &server,
            &home,
            &cfg,
            &["s1", "s2"],
            true,
            None,
            60,
            to_tip(&server),
            None,
        )
        .map(|_| ())
    })
    .expect("the writer's panic must not leave run_sync as a panic")
    .expect_err("block sync must fail");
    assert_eq!(err, "failed to save block 8: the block save panicked");
    assert_eq!(left.app.lock().unwrap().height, 7);
    let ss = StateStore::new(Arc::new(left.states.clone()));
    assert_eq!(ss.load().unwrap().unwrap().last_block_height, 7);
    assert!(ss.load_finalize_block_response(8).unwrap().is_none());
    let bs = BlockStore::new(Arc::new(left.blocks.clone())).unwrap();
    assert_eq!(bs.height(), 7);
}
