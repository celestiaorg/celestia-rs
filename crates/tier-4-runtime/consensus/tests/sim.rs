//! Deterministic simulation of multi-validator consensus.
//!
//! Every node runs the real [`ConsensusState`] with a real block executor,
//! stores, file-backed privval and an in-memory WAL whose unsynced writes
//! are lost on a crash. A discrete-event scheduler drives a simulated
//! network (random delays, drops, partitions) and simulated clocks; nodes
//! crash and restart from their durable state (block/state stores, app
//! commits, WAL, privval state). After each run the harness checks:
//!
//! - **safety**: no two nodes commit different blocks at a height (block
//!   ids and app hashes agree across all block stores);
//! - **liveness**: every correct node reaches the target height;
//! - **no double signing**: every vote / proposal an honest validator ever
//!   broadcast (across restarts) is unique per (height, round, type);
//! - with a byzantine double-signer: duplicate-vote evidence is committed.

#![expect(
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "test code: failures panic; each simulation keeps its whole scenario together"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use consensus::wal::{TimedWalMessage, WalError, WalMessage, decode_all};
use consensus::{
    ConsensusConfig, ConsensusMessage, ConsensusState, Event, Gossip, MemWal, Network, Wal,
};
use ctypes::proto::abci;
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE};
use ctypes::{BlockId, PubKey, Time, Vote};
use kvdb::{KvBackend, MemBackend};
use nodestore::genesis::GenesisValidator;
use nodestore::{
    AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, State, StateStore,
};
use privval::FilePv;

// ----------------------------------------------------------------------
// Deterministic RNG (xorshift64*).

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        let mut x = self.0;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.0 = x;
        x.wrapping_mul(0x2545_F491_4F6C_DD1D)
    }
    fn below(&mut self, n: u64) -> u64 {
        self.next() % n.max(1)
    }
    fn chance(&mut self, p_per_mille: u64) -> bool {
        self.below(1000) < p_per_mille
    }
}

// ----------------------------------------------------------------------
// Simulated application.

#[derive(Debug, Default, Clone)]
struct AppDisk {
    height: i64,
    hash: Vec<u8>,
}

struct SimApp {
    disk: Arc<Mutex<AppDisk>>,
    pending: Option<AppDisk>,
    val_updates: Vec<(i64, Vec<abci::ValidatorUpdate>)>,
    v12_after_commit: Option<i64>,
}

impl SimApp {
    fn timeouts(&self, height: i64) -> abci::TimeoutInfo {
        let v12 = self
            .v12_after_commit
            .is_some_and(|activation| height >= activation);
        app_timeouts(v12)
    }
}

fn app_timeouts(v12: bool) -> abci::TimeoutInfo {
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
        timeout_precommit: d(if v12 { 2 } else { 3 }, 0),
        timeout_precommit_delta: d(0, 500_000_000),
        timeout_commit: d(0, if v12 { 100_000_000 } else { 500_000_000 }),
        delayed_precommit_timeout: if v12 { d(0, 0) } else { d(2, 100_000_000) },
        dynamic_timeout_commit: if v12 { d(0, 800_000_000) } else { None },
    }
}

impl AppConn for SimApp {
    fn info(&mut self) -> nodestore::Result<abci::ResponseInfo> {
        let d = self.disk.lock().unwrap().clone();
        Ok(abci::ResponseInfo {
            last_block_height: d.height,
            last_block_app_hash: d.hash,
            app_version: 1,
            timeout_info: Some(self.timeouts(d.height)),
            ..Default::default()
        })
    }
    fn init_chain(
        &mut self,
        _: abci::RequestInitChain,
    ) -> nodestore::Result<abci::ResponseInitChain> {
        let h = hash::sha256(b"sim-genesis").to_vec();
        self.disk.lock().unwrap().hash.clone_from(&h);
        Ok(abci::ResponseInitChain {
            app_hash: h,
            timeout_info: Some(self.timeouts(0)),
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
        let ok = req.data_root_hash == ctypes::txs_hash(&txs);
        Ok(abci::ResponseProcessProposal {
            status: if ok {
                abci::response_process_proposal::ProposalStatus::Accept
            } else {
                abci::response_process_proposal::ProposalStatus::Reject
            }
            .into(),
        })
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> nodestore::Result<abci::ResponseFinalizeBlock> {
        let prev = self.disk.lock().unwrap().clone();
        assert_eq!(req.height, prev.height + 1);
        let mut buf = prev.hash.clone();
        buf.extend_from_slice(&req.height.to_be_bytes());
        for t in &req.txs {
            buf.extend_from_slice(t);
        }
        for m in &req.misbehavior {
            buf.extend_from_slice(&m.height.to_be_bytes());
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
                    code: u32::from(t.len() % 2 == 0),
                    data: t.clone(),
                    gas_used: i64::try_from(t.len()).unwrap(),
                    ..Default::default()
                })
                .collect(),
            validator_updates: self
                .val_updates
                .iter()
                .find(|(h, _)| *h == req.height)
                .map(|(_, u)| u.clone())
                .unwrap_or_default(),
            app_hash: hash,
            timeout_info: Some(self.timeouts(req.height)),
            ..Default::default()
        })
    }
    fn extend_vote(
        &mut self,
        req: abci::RequestExtendVote,
    ) -> nodestore::Result<abci::ResponseExtendVote> {
        Ok(abci::ResponseExtendVote {
            vote_extension: format!("ext-{}", req.height).into_bytes(),
        })
    }
    fn verify_vote_extension(
        &mut self,
        req: abci::RequestVerifyVoteExtension,
    ) -> nodestore::Result<abci::ResponseVerifyVoteExtension> {
        let ok = req.vote_extension == format!("ext-{}", req.height).into_bytes();
        Ok(abci::ResponseVerifyVoteExtension {
            status: if ok {
                abci::response_verify_vote_extension::VerifyStatus::Accept
            } else {
                abci::response_verify_vote_extension::VerifyStatus::Reject
            }
            .into(),
        })
    }
    fn commit(&mut self) -> nodestore::Result<abci::ResponseCommit> {
        if let Some(p) = self.pending.take() {
            *self.disk.lock().unwrap() = p;
        }
        Ok(abci::ResponseCommit::default())
    }
}

/// CheckTx of the mempool connection: accepts everything.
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

// ----------------------------------------------------------------------
// Clock.

struct SimClock {
    global: Arc<Mutex<Time>>,
    busy: Time,
    /// The node is stopping: waits are cut short (`<-cs.Quit()`).
    interrupt: bool,
}

impl consensus::Clock for SimClock {
    fn now(&self) -> Time {
        let g = *self.global.lock().unwrap();
        if self.busy > g { self.busy } else { g }
    }
    fn sleep_until(&mut self, t: Time) -> bool {
        if self.interrupt {
            return false;
        }
        if t > self.busy {
            self.busy = t;
        }
        true
    }
}

// ----------------------------------------------------------------------
// Nodes.

struct Disks {
    block_db: Arc<dyn KvBackend>,
    state_db: Arc<dyn KvBackend>,
    app: Arc<Mutex<AppDisk>>,
    wal: Arc<Mutex<Vec<u8>>>,
    _pv_dir: tempfile::TempDir,
    key_path: std::path::PathBuf,
    state_path: std::path::PathBuf,
    /// Signing errors from this node's privval after WAL replay, across
    /// restarts.
    refusals: Arc<Mutex<usize>>,
}

/// A privval that counts the signatures [`FilePv`] refuses once `live`
/// (set when `start`, and with it the WAL replay, has returned).
struct CountingPv {
    inner: FilePv,
    refusals: Arc<Mutex<usize>>,
    live: Arc<std::sync::atomic::AtomicBool>,
    /// The fault log of this boot's [`FaultyWal`], if it has one.
    wal_log: Option<Arc<Mutex<WalFaultLog>>>,
    /// A height whose precommit the signer refuses, on this boot only.
    refuse_precommit_at: Option<i64>,
}

impl CountingPv {
    fn count<T>(&self, r: privval::Result<T>) -> privval::Result<T> {
        if r.is_err() && self.live.load(std::sync::atomic::Ordering::Relaxed) {
            *self.refusals.lock().unwrap() += 1;
        }
        r
    }
}

impl privval::PrivValidator for CountingPv {
    fn pub_key(&self) -> privval::Result<PubKey> {
        self.inner.pub_key()
    }
    fn sign_vote(
        &mut self,
        chain_id: &str,
        vote: &mut ctypes::proto::types::Vote,
    ) -> privval::Result<()> {
        if let Some(log) = &self.wal_log {
            let mut log = log.lock().unwrap();
            if log.unflushed {
                log.votes_signed_while_unflushed += 1;
            }
        }
        if vote.r#type == ctypes::vote::PRECOMMIT_TYPE
            && Some(vote.height) == self.refuse_precommit_at
        {
            // As Horcrux answers when its raft leader has just stopped.
            return self.count(Err(privval::Error(
                "remote signer error 0: rpc error: code = Unavailable".into(),
            )));
        }
        let r = self.inner.sign_vote(chain_id, vote);
        self.count(r)
    }
    fn sign_proposal(
        &mut self,
        chain_id: &str,
        proposal: &mut ctypes::proto::types::Proposal,
    ) -> privval::Result<()> {
        let r = self.inner.sign_proposal(chain_id, proposal);
        self.count(r)
    }
}

/// What a node's WAL does wrong during one boot.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalFault {
    /// `WriteSync` of `#ENDHEIGHT h` fails, and every write after it (the
    /// disk is gone).
    EndHeight(i64),
    /// `WriteSync` of the node's own precommit at this height fails, and
    /// every write after it.
    OwnPrecommit(i64),
    /// `FlushAndSync` fails while the node is at this height; `WriteSync`
    /// of own messages still works.
    FlushAt(i64),
    /// Every search that finds its `#ENDHEIGHT` reports corruption after
    /// it, and repair does not help (damage outside the head file).
    Unrepairable,
}

#[derive(Default)]
struct WalFaultLog {
    /// The first record whose `WriteSync` failed.
    failed_write: Option<WalMessage>,
    flush_failures: usize,
    /// The last `FlushAndSync` failed and nothing was synced since.
    unflushed: bool,
    votes_signed_while_unflushed: usize,
}

/// A [`MemWal`] with an injected [`WalFault`].
struct FaultyWal {
    inner: MemWal,
    fault: WalFault,
    /// The height of the last round-state record.
    height: i64,
    dead: bool,
    log: Arc<Mutex<WalFaultLog>>,
}

fn injected() -> WalError {
    WalError::Io("injected WAL failure".into())
}

impl Wal for FaultyWal {
    fn write(&mut self, m: &TimedWalMessage) -> Result<(), WalError> {
        if let WalMessage::RoundState { height, .. } = &m.msg {
            self.height = *height;
        }
        if self.dead {
            return Err(injected());
        }
        self.inner.write(m)
    }

    fn write_sync(&mut self, m: &TimedWalMessage) -> Result<(), WalError> {
        let hit = match (&self.fault, &m.msg) {
            (WalFault::EndHeight(h), WalMessage::EndHeight(got)) => h == got,
            (
                WalFault::OwnPrecommit(h),
                WalMessage::MsgInfo {
                    msg: ConsensusMessage::Vote(v),
                    peer_id,
                },
            ) => peer_id.is_empty() && v.vote_type == PRECOMMIT_TYPE && v.height == *h,
            _ => false,
        };
        if hit || self.dead {
            self.dead = true;
            self.log
                .lock()
                .unwrap()
                .failed_write
                .get_or_insert_with(|| m.msg.clone());
            return Err(injected());
        }
        self.inner.write_sync(m)?;
        self.log.lock().unwrap().unflushed = false;
        Ok(())
    }

    fn flush_and_sync(&mut self) -> Result<(), WalError> {
        let mut log = self.log.lock().unwrap();
        if self.dead || self.fault == WalFault::FlushAt(self.height) {
            log.flush_failures += 1;
            log.unflushed = true;
            return Err(injected());
        }
        self.inner.flush_and_sync()?;
        log.unflushed = false;
        Ok(())
    }

    fn search_for_end_height(
        &mut self,
        height: i64,
    ) -> Result<Option<Vec<TimedWalMessage>>, WalError> {
        match self.inner.search_for_end_height(height)? {
            Some(_) if self.fault == WalFault::Unrepairable => Err(WalError::Corruption(
                "injected damage after the marker".into(),
            )),
            found => Ok(found),
        }
    }

    fn repair(&mut self) -> Result<(), WalError> {
        self.inner.repair()
    }
}

/// Damage to the tail of a crashed node's WAL.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum WalDamage {
    /// The last record lost its last three bytes (a torn write).
    TornTail,
    /// One bit of the last record flipped.
    BitFlip,
    /// Bytes that are not a record follow the last record.
    Garbage,
}

struct Running {
    cs: ConsensusState,
    pool: Arc<mempool::TxPool>,
    gossip: Gossip,
    timer: Option<Time>,
    /// This boot's clock cuts waits short (a stop arrived).
    interrupted: bool,
}

struct Node {
    name: String,
    disks: Disks,
    running: Option<Running>,
    seed: [u8; 32],
    /// The next boot gets a stop request during its first precommit wait.
    stop_next_boot: bool,
    /// Boots so far.
    boots: usize,
}

fn seed_for(i: usize) -> [u8; 32] {
    [u8::try_from(i).unwrap() + 11; 32]
}

fn pub_key(seed: &[u8; 32]) -> PubKey {
    let pk = crypto::ed25519::private_key_from_seed(seed);
    PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(&pk).unwrap())
}

#[derive(Clone)]
enum Ev {
    Deliver {
        to: usize,
        from: usize,
        bytes: Vec<u8>,
    },
    Timer(usize),
    GossipTick(usize),
    Crash(usize),
    Restart(usize),
}

#[derive(Clone, Default)]
struct Scenario {
    n: usize,
    seed: u64,
    /// Simulated seconds.
    duration_s: i64,
    target_height: i64,
    drop_per_mille: u64,
    max_delay_ms: u64,
    /// (start s, end s, partition groups by node index).
    partitions: Vec<(i64, i64, Vec<Vec<usize>>)>,
    /// (node, crash at s, down for s).
    crashes: Vec<(usize, i64, i64)>,
    /// A validator that double-signs prevotes.
    byzantine: Option<usize>,
    /// Validator updates the app returns: (height, node, new power).
    val_updates: Vec<(i64, usize, i64)>,
    /// First height with vote extensions (0 = disabled).
    vote_extensions_height: i64,
    /// Commit that advertises v12 pacing for the following height.
    v12_after_commit: Option<i64>,
    /// A node whose first boot is asked to stop while it waits in the
    /// delayed precommit (SIGTERM mid-height); `crashes` restarts it.
    stop_in_precommit_wait: Option<usize>,
    /// (node, height, down for s): the node crashes right after its
    /// non-nil precommit at `height` reaches its WAL, before the block
    /// commits (SIGTERM between precommit and commit), and restarts.
    crash_after_precommit: Option<(usize, i64, i64)>,
    /// With `crash_after_precommit`: the crash also damages the tail of
    /// the node's WAL, unless the tail is an `#ENDHEIGHT` record.
    wal_damage: Option<WalDamage>,
    /// (node, boot number from 0, fault, down for s): that boot of the node
    /// runs on a [`FaultyWal`]. A consensus failure or a failed start takes
    /// the node down; it restarts with a healthy WAL after `down` seconds
    /// (never, if 0).
    wal_fault: Option<(usize, usize, WalFault, i64)>,
    /// `double_sign_check_height` of every node (0 = off). A node whose
    /// start this check refuses stays down.
    double_sign_check_height: i64,
    /// (node, height): on the node's first boot, its signer answers the
    /// precommits at `height` with an error.
    refuse_precommit: Option<(usize, i64)>,
}

#[derive(Default)]
struct Outcome {
    heights: Vec<i64>,
    evidence_blocks: usize,
    conflicts_reported: usize,
    max_round: i32,
    /// Own/timeout WAL records replayed across restarts.
    replayed: usize,
    restarts: usize,
    /// Txs committed (reaped from the proposers' TxPools).
    txs: usize,
    /// Commit signatures carrying a verified vote extension.
    extended_sigs: usize,
    /// Precommits signed by a node after its stop was requested.
    precommits_while_stopping: usize,
    /// Votes or proposals an honest node's privval refused to sign after
    /// its WAL replay (the node logs these; replay refusals are silent).
    sign_refusals: usize,
    /// Consensus failures of the node with a `wal_fault`, each with the
    /// node's state height and block store height at that time.
    failures: Vec<(String, i64, i64)>,
    /// Whether the own vote whose WAL write failed reached the node's vote
    /// sets anyway. The reactor gossips votes from these sets, so a vote
    /// that is not in them never leaves the node.
    failed_vote_in_vote_set: bool,
    /// Errors of `ConsensusState::start` on a boot with a `wal_fault` or
    /// with `double_sign_check_height`.
    start_errors: Vec<String>,
    /// The height each refused start was at.
    refused_at: Vec<i64>,
    /// The fault log of the boot with a `wal_fault`.
    wal_log: Option<Arc<Mutex<WalFaultLog>>>,
    /// `wal_damage` was applied (the WAL tail was not an `#ENDHEIGHT`).
    wal_damaged: bool,
    /// Each node's durable WAL bytes at the end of the run.
    wals: Vec<Vec<u8>>,
    /// Every (validator address, height, round, type) an honest node signed
    /// and broadcast.
    signed_keys: Vec<SignKey>,
}

struct Sim {
    sc: Scenario,
    nodes: Vec<Node>,
    genesis: GenesisDoc,
    global: Arc<Mutex<Time>>,
    queue: BTreeMap<(i128, u64), Ev>,
    seq: u64,
    rng: Rng,
    /// (validator, height, round, type) -> block ids signed.
    signed: BTreeMap<SignKey, BTreeSet<Vec<u8>>>,
    commits: BTreeMap<i64, BlockId>,
    outcome: Outcome,
}

const START: i64 = 1_800_000_000;

/// (validator address, height, round, signed message type).
type SignKey = (Vec<u8>, i64, i32, i32);

fn t_at(ns: i128) -> Time {
    Time::from_unix(
        i64::try_from(ns.div_euclid(1_000_000_000)).unwrap(),
        i32::try_from(ns.rem_euclid(1_000_000_000)).unwrap(),
    )
}

struct SimNet {
    peers: Vec<String>,
    out: Vec<(String, ConsensusMessage)>,
}

impl Network for SimNet {
    fn peers(&self) -> Vec<String> {
        self.peers.clone()
    }
    fn send(&mut self, peer: &str, msg: ConsensusMessage) {
        self.out.push((peer.to_owned(), msg));
    }
}

impl Sim {
    fn new(sc: Scenario) -> Self {
        let mut genesis = GenesisDoc {
            genesis_time: Time::from_unix(START, 0),
            chain_id: "sim-chain".into(),
            initial_height: 1,
            consensus_params: ctypes::ConsensusParams::default_params(),
            validators: (0..sc.n)
                .map(|i| GenesisValidator {
                    address: Vec::new(),
                    pub_key: pub_key(&seed_for(i)),
                    power: 10,
                    name: format!("v{i}"),
                })
                .collect(),
            app_hash: Vec::new(),
            app_state: b"{}".to_vec(),
        };
        genesis.consensus_params.abci.vote_extensions_enable_height = sc.vote_extensions_height;
        genesis.validate_and_complete(Time::ZERO).unwrap();
        let mut nodes = Vec::new();
        for i in 0..sc.n {
            let dir = tempfile::tempdir().unwrap();
            let key_path = dir.path().join("priv_validator_key.json");
            let state_path = dir.path().join("priv_validator_state.json");
            let key = privval::FilePvKey::from_priv_key(crypto::ed25519::private_key_from_seed(
                &seed_for(i),
            ))
            .unwrap();
            FilePv::new(key, Some(key_path.clone()), Some(state_path.clone()))
                .save()
                .unwrap();
            nodes.push(Node {
                name: format!("n{i}"),
                disks: Disks {
                    block_db: Arc::new(MemBackend::new()),
                    state_db: Arc::new(MemBackend::new()),
                    app: Arc::new(Mutex::new(AppDisk::default())),
                    wal: Arc::new(Mutex::new(Vec::new())),
                    _pv_dir: dir,
                    key_path,
                    state_path,
                    refusals: Arc::new(Mutex::new(0)),
                },
                running: None,
                seed: seed_for(i),
                stop_next_boot: sc.stop_in_precommit_wait == Some(i),
                boots: 0,
            });
        }
        let rng = Rng(sc.seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1);
        Self {
            sc,
            nodes,
            genesis,
            global: Arc::new(Mutex::new(Time::from_unix(START, 0))),
            queue: BTreeMap::new(),
            seq: 0,
            rng,
            signed: BTreeMap::new(),
            commits: BTreeMap::new(),
            outcome: Outcome::default(),
        }
    }

    fn now_ns(&self) -> i128 {
        self.global.lock().unwrap().unix_nanos()
    }

    fn push(&mut self, at: i128, ev: Ev) {
        self.seq += 1;
        self.queue.insert((at, self.seq), ev);
    }

    fn boot(&mut self, i: usize) {
        let node = &self.nodes[i];
        let bs = BlockStore::new(node.disks.block_db.clone()).unwrap();
        let ss = StateStore::new(node.disks.state_db.clone());
        let state = ss.load_from_db_or_genesis(&self.genesis).unwrap();
        let val_updates = self
            .sc
            .val_updates
            .iter()
            .map(|(h, n, p)| {
                (
                    *h,
                    vec![abci::ValidatorUpdate {
                        pub_key: Some(pub_key(&seed_for(*n)).to_proto()),
                        power: *p,
                    }],
                )
            })
            .collect();
        let app = SimApp {
            disk: node.disks.app.clone(),
            pending: None,
            val_updates,
            v12_after_commit: self.sc.v12_after_commit,
        };
        let height = node.disks.app.lock().unwrap().height;
        let pool = Arc::new(mempool::TxPool::new(
            mempool::MempoolConfig::celestia_app(),
            Arc::new(AcceptAll),
            height,
        ));
        let name = node.name.clone();
        let mut exec = BlockExecutor::new(
            ss.clone(),
            bs.clone(),
            Box::new(app),
            pool.clone(),
            Box::new(MemEvidencePool::new(ss.clone(), bs.clone())),
        );
        let now = *self.global.lock().unwrap();
        let mut hs = Handshaker::new(ss, state, bs, &self.genesis, now);
        let state = hs.handshake(&mut exec).unwrap();
        let wal = MemWal::open(node.disks.wal.clone(), now).unwrap();
        let fault = self
            .sc
            .wal_fault
            .filter(|(n, boot, _, _)| *n == i && *boot == node.boots)
            .map(|(_, _, fault, _)| fault);
        let wal_log = fault.map(|_| Arc::new(Mutex::new(WalFaultLog::default())));
        let wal: Box<dyn Wal> = match (fault, &wal_log) {
            (Some(fault), Some(log)) => Box::new(FaultyWal {
                inner: wal,
                fault,
                height: 0,
                dead: false,
                log: log.clone(),
            }),
            _ => Box::new(wal),
        };
        let live = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let pv = CountingPv {
            inner: FilePv::load(&node.disks.key_path, &node.disks.state_path).unwrap(),
            refusals: node.disks.refusals.clone(),
            live: live.clone(),
            wal_log: wal_log.clone(),
            refuse_precommit_at: self
                .sc
                .refuse_precommit
                .filter(|(n, _)| *n == i && node.boots == 0)
                .map(|(_, height)| height),
        };
        let interrupted = std::mem::take(&mut self.nodes[i].stop_next_boot);
        let clock = SimClock {
            global: self.global.clone(),
            busy: Time::ZERO,
            interrupt: interrupted,
        };
        let mut cs = ConsensusState::new(
            ConsensusConfig {
                double_sign_check_height: self.sc.double_sign_check_height,
                ..ConsensusConfig::default()
            },
            state,
            exec,
            wal,
            Box::new(clock),
            Some(Box::new(pv)),
        )
        .unwrap();
        // Each node submits a tx per height it reaches to its own pool.
        let _ = pool.check_tx(
            format!("tx-{name}-{height}").as_bytes(),
            mempool::TxInfo::default(),
        );
        self.nodes[i].boots += 1;
        if wal_log.is_some() || self.sc.double_sign_check_height > 0 {
            if wal_log.is_some() {
                self.outcome.wal_log.clone_from(&wal_log);
            }
            if let Err(e) = cs.start() {
                // The node does not come up; it restarts later, if at all.
                self.outcome.start_errors.push(e);
                self.outcome.refused_at.push(cs.round_state().height);
                if wal_log.is_some() {
                    self.restart_after_wal_fault(i);
                }
                return;
            }
        } else {
            cs.start().unwrap();
        }
        live.store(true, std::sync::atomic::Ordering::Relaxed);
        self.outcome.replayed += cs.replayed_messages;
        self.nodes[i].running = Some(Running {
            cs,
            pool,
            gossip: Gossip::new(),
            timer: None,
            interrupted,
        });
        self.after(i);
        let at = self.now_ns() + 50_000_000;
        self.push(at, Ev::GossipTick(i));
    }

    /// Schedules the restart of the node whose `wal_fault` boot ended.
    fn restart_after_wal_fault(&mut self, i: usize) {
        if let Some((_, _, _, down)) = self.sc.wal_fault
            && down > 0
        {
            let at = self.now_ns() + i128::from(down) * 1_000_000_000;
            self.push(at, Ev::Restart(i));
        }
    }

    fn partitioned(&self, a: usize, b: usize, at_s: i64) -> bool {
        self.sc.partitions.iter().any(|(s, e, groups)| {
            let t = at_s;
            t >= *s
                && t < *e
                && groups
                    .iter()
                    .any(|g| g.contains(&a) != g.contains(&b) && (g.contains(&a) || g.contains(&b)))
        })
    }

    fn record_events(&mut self, i: usize, events: &[Event]) {
        let honest = self.sc.byzantine != Some(i);
        let stopping = self.nodes[i]
            .running
            .as_ref()
            .is_some_and(|r| r.interrupted);
        for ev in events {
            if stopping
                && let Event::Broadcast(ConsensusMessage::Vote(v)) = ev
                && v.vote_type == PRECOMMIT_TYPE
            {
                self.outcome.precommits_while_stopping += 1;
            }
            match ev {
                Event::Broadcast(ConsensusMessage::Vote(v)) if honest => {
                    self.signed
                        .entry((v.validator_address.clone(), v.height, v.round, v.vote_type))
                        .or_default()
                        .insert(v.block_id.key());
                }
                Event::Broadcast(ConsensusMessage::Proposal(p)) if honest => {
                    let addr = pub_key(&self.nodes[i].seed).address();
                    self.signed
                        .entry((addr, p.height, p.round, ctypes::vote::PROPOSAL_TYPE))
                        .or_default()
                        .insert(p.block_id.key());
                }
                Event::NewBlock {
                    height, block_id, ..
                } => {
                    if let Some(prev) = self.commits.get(height) {
                        assert_eq!(
                            prev, block_id,
                            "SAFETY VIOLATION: two different blocks committed at height {height}"
                        );
                    } else {
                        self.commits.insert(*height, block_id.clone());
                    }
                }
                Event::ConflictingVotes { .. } => self.outcome.conflicts_reported += 1,
                _ => {}
            }
        }
    }

    /// Byzantine behavior: every own prevote is followed by a conflicting
    /// prevote signed directly with the key (bypassing privval).
    fn equivocate(&self, i: usize, events: &[Event]) -> Vec<ConsensusMessage> {
        if self.sc.byzantine != Some(i) {
            return Vec::new();
        }
        let pk = crypto::ed25519::private_key_from_seed(&self.nodes[i].seed);
        let mut out = Vec::new();
        for ev in events {
            if let Event::Broadcast(ConsensusMessage::Vote(v)) = ev {
                if v.vote_type != PREVOTE_TYPE {
                    continue;
                }
                let mut v2: Vote = v.clone();
                v2.block_id = if v.block_id.is_zero() {
                    BlockId {
                        hash: vec![0xEE; 32],
                        part_set_header: ctypes::PartSetHeader {
                            total: 1,
                            hash: vec![0xEF; 32],
                        },
                    }
                } else {
                    BlockId::default()
                };
                let sb = ctypes::canonical::vote_sign_bytes(&self.genesis.chain_id, &v2.to_proto())
                    .unwrap();
                v2.signature = crypto::ed25519::sign(&pk, &sb).unwrap().to_vec();
                out.push(ConsensusMessage::Vote(v2));
            }
        }
        out
    }

    fn after(&mut self, i: usize) {
        let Some(run) = self.nodes[i].running.as_mut() else {
            return;
        };
        let failure = run.cs.failure().map(str::to_owned);
        let expected_failure = self
            .sc
            .wal_fault
            .is_some_and(|(n, boot, _, _)| n == i && boot + 1 == self.nodes[i].boots);
        let run = self.nodes[i].running.as_mut().unwrap();
        if let Some(f) = &failure
            && !expected_failure
        {
            panic!("node {i} consensus failure: {f}");
        }
        let events = run.cs.take_events();
        for ev in &events {
            if let Event::NewBlock { height, .. } = ev {
                let _ = run.pool.check_tx(
                    format!("tx-n{i}-{height}").as_bytes(),
                    mempool::TxInfo::default(),
                );
            }
        }
        let send_at = run.cs.clock_now().unix_nanos();
        let mut net = SimNet {
            peers: (0..self.sc.n)
                .filter(|j| *j != i)
                .map(|j| format!("n{j}"))
                .collect(),
            out: Vec::new(),
        };
        run.gossip.on_events(&events, &mut net);
        let deadline = run.cs.next_timeout();
        let schedule_timer = deadline.is_some() && deadline != run.timer;
        if schedule_timer {
            run.timer = deadline;
        }
        let height = run.cs.round_state().height;
        let round = run.cs.round_state().round;
        self.outcome.max_round = self.outcome.max_round.max(round);
        let _ = height;
        self.record_events(i, &events);
        if let Some(f) = failure {
            // The consensus failure stops the node: nothing more is sent.
            let run = self.nodes[i].running.take().unwrap();
            let store_height = BlockStore::new(self.nodes[i].disks.block_db.clone())
                .unwrap()
                .height();
            self.outcome
                .failures
                .push((f, run.cs.state().last_block_height, store_height));
            let failed = self
                .outcome
                .wal_log
                .as_ref()
                .and_then(|log| log.lock().unwrap().failed_write.clone());
            if let Some(WalMessage::MsgInfo {
                msg: ConsensusMessage::Vote(failed),
                ..
            }) = failed
            {
                let votes = &run.cs.round_state().votes;
                let set = if failed.vote_type == PRECOMMIT_TYPE {
                    votes.precommits(failed.round)
                } else {
                    votes.prevotes(failed.round)
                };
                self.outcome.failed_vote_in_vote_set |= run.cs.round_state().height
                    == failed.height
                    && set.is_some_and(|s| s.get_by_address(&failed.validator_address).is_some());
            }
            drop(run);
            self.restart_after_wal_fault(i);
            return;
        }
        if let Some((node, h, down)) = self.sc.crash_after_precommit
            && node == i
            && events.iter().any(|ev| {
                matches!(ev, Event::Broadcast(ConsensusMessage::Vote(v))
                    if v.vote_type == PRECOMMIT_TYPE && v.height == h && !v.block_id.is_zero())
            })
        {
            // The precommit is in the WAL (written with fsync before it
            // is handled); nothing after it reaches the network.
            self.sc.crash_after_precommit = None;
            self.nodes[i].running = None;
            if let Some(damage) = self.sc.wal_damage {
                let mut disk = self.nodes[i].disks.wal.lock().unwrap();
                let (records, _, err) = decode_all(&disk);
                assert!(err.is_none(), "the WAL was clean before the crash");
                let tail_is_marker = matches!(
                    records.last().map(|m| &m.msg),
                    Some(WalMessage::EndHeight(_))
                );
                if !tail_is_marker {
                    let len = disk.len();
                    match damage {
                        WalDamage::TornTail => disk.truncate(len - 3),
                        WalDamage::BitFlip => disk[len - 1] ^= 1,
                        WalDamage::Garbage => disk.extend_from_slice(&[0xff; 12]),
                    }
                    self.outcome.wal_damaged = true;
                }
            }
            let at = self.now_ns() + i128::from(down) * 1_000_000_000;
            self.push(at, Ev::Restart(i));
            return;
        }
        for m in self.equivocate(i, &events) {
            for p in net.peers.clone() {
                net.out.push((p, m.clone()));
            }
        }
        if schedule_timer {
            self.push(deadline.unwrap().unix_nanos(), Ev::Timer(i));
        }
        self.dispatch(i, send_at, net.out);
    }

    fn dispatch(&mut self, from: usize, at: i128, out: Vec<(String, ConsensusMessage)>) {
        for (peer, msg) in out {
            let to: usize = peer[1..].parse().unwrap();
            let at_s = i64::try_from(at / 1_000_000_000).unwrap() - START;
            if self.partitioned(from, to, at_s) || self.rng.chance(self.sc.drop_per_mille) {
                continue;
            }
            let delay = i128::from(1 + self.rng.below(self.sc.max_delay_ms.max(1))) * 1_000_000;
            self.push(
                at + delay,
                Ev::Deliver {
                    to,
                    from,
                    bytes: msg.encode(),
                },
            );
        }
    }

    fn run(mut self) -> Outcome {
        for i in 0..self.sc.n {
            self.boot(i);
        }
        for (node, at, down) in self.sc.crashes.clone() {
            self.push(i128::from(START + at) * 1_000_000_000, Ev::Crash(node));
            self.push(
                i128::from(START + at + down) * 1_000_000_000,
                Ev::Restart(node),
            );
        }
        let end = i128::from(START + self.sc.duration_s) * 1_000_000_000;
        while let Some(((at, _), ev)) = self.queue.pop_first() {
            if at > end {
                break;
            }
            *self.global.lock().unwrap() = t_at(at);
            match ev {
                Ev::Deliver { to, from, bytes } => {
                    let Some(run) = self.nodes[to].running.as_mut() else {
                        continue;
                    };
                    let msg = ConsensusMessage::decode(&bytes).unwrap();
                    run.gossip.receive(&mut run.cs, &format!("n{from}"), msg);
                    self.after(to);
                }
                Ev::Timer(i) => {
                    let Some(run) = self.nodes[i].running.as_mut() else {
                        continue;
                    };
                    run.timer = None;
                    run.cs.tick();
                    self.after(i);
                }
                Ev::GossipTick(i) => {
                    let Some(run) = self.nodes[i].running.as_mut() else {
                        continue;
                    };
                    let mut net = SimNet {
                        peers: (0..self.sc.n)
                            .filter(|j| *j != i)
                            .map(|j| format!("n{j}"))
                            .collect(),
                        out: Vec::new(),
                    };
                    run.gossip.tick(&run.cs, &mut net);
                    let send_at = run.cs.clock_now().unix_nanos();
                    self.dispatch(i, send_at, net.out);
                    self.push(at + 300_000_000, Ev::GossipTick(i));
                }
                Ev::Crash(i) => {
                    self.nodes[i].running = None;
                }
                Ev::Restart(i) => {
                    self.outcome.restarts += 1;
                    self.boot(i);
                }
            }
            let done = self.nodes.iter().all(|n| {
                n.running
                    .as_ref()
                    .is_some_and(|r| r.cs.state().last_block_height >= self.sc.target_height)
            });
            if done && self.queue.keys().next().is_some_and(|(t, _)| *t > at) {
                break;
            }
        }
        self.check()
    }

    fn check(mut self) -> Outcome {
        // No double signing by honest validators.
        for ((addr, h, r, t), ids) in &self.signed {
            assert_eq!(
                ids.len(),
                1,
                "DOUBLE SIGN: validator {} signed {} different blocks at {h}/{r} type {t}",
                hex::encode_upper(addr),
                ids.len()
            );
        }
        // Safety across block stores.
        let stores: Vec<BlockStore> = self
            .nodes
            .iter()
            .map(|n| BlockStore::new(n.disks.block_db.clone()).unwrap())
            .collect();
        let max_h = stores.iter().map(BlockStore::height).max().unwrap_or(0);
        for h in 1..=max_h {
            let metas: Vec<_> = stores
                .iter()
                .filter_map(|s| s.load_block_meta(h).unwrap())
                .collect();
            for m in &metas {
                assert_eq!(m.block_id, metas[0].block_id, "SAFETY: height {h} differs");
                assert_eq!(m.header.app_hash, metas[0].header.app_hash);
            }
            if let Some(b) = stores[0].load_block(h).unwrap() {
                if !b.evidence.evidence.is_empty() {
                    self.outcome.evidence_blocks += 1;
                }
                self.outcome.txs += b.data.txs.len();
            }
            for s in &stores {
                if let Some(ec) = s.load_block_extended_commit(h).unwrap() {
                    for e in &ec.extended_signatures {
                        if e.commit_sig.block_id_flag == ctypes::BLOCK_ID_FLAG_COMMIT {
                            assert_eq!(e.extension, format!("ext-{h}").into_bytes());
                            assert!(!e.extension_signature.is_empty());
                            self.outcome.extended_sigs += 1;
                        }
                    }
                }
            }
        }
        self.outcome.heights = self
            .nodes
            .iter()
            .map(|n| {
                StateStore::new(n.disks.state_db.clone())
                    .load()
                    .unwrap()
                    .map_or(0, |s| s.last_block_height)
            })
            .collect();
        let _ = &mut self.commits;
        self.outcome.wals = self
            .nodes
            .iter()
            .map(|n| n.disks.wal.lock().unwrap().clone())
            .collect();
        self.outcome.signed_keys = self.signed.keys().cloned().collect();
        self.outcome.sign_refusals = self
            .nodes
            .iter()
            .enumerate()
            .filter(|(i, _)| self.sc.byzantine != Some(*i))
            .map(|(_, n)| *n.disks.refusals.lock().unwrap())
            .sum();
        self.outcome
    }
}

fn assert_live(o: &Outcome, target: i64, correct: &[usize]) {
    for &i in correct {
        assert!(
            o.heights[i] >= target,
            "LIVENESS: node {i} at height {} < {target} (heights {:?})",
            o.heights[i],
            o.heights
        );
    }
}

#[test]
fn four_validators_reliable_network() {
    let sc = Scenario {
        n: 4,
        seed: 1,
        duration_s: 120,
        target_height: 15,
        max_delay_ms: 30,
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_live(&o, 15, &[0, 1, 2, 3]);
    // A healthy network decides every height in round 0.
    assert_eq!(o.max_round, 0);
    // Proposers reap their TxPools; committed txs leave every pool.
    assert!(o.txs >= 10, "only {} txs committed", o.txs);
}

#[test]
fn four_validators_switch_to_v12_pacing() {
    let outcome = Sim::new(Scenario {
        n: 4,
        seed: 1,
        duration_s: 24,
        target_height: 14,
        max_delay_ms: 30,
        v12_after_commit: Some(4),
        ..Scenario::default()
    })
    .run();
    assert_live(&outcome, 14, &[0, 1, 2, 3]);
    assert_eq!(outcome.sign_refusals, 0);
}

#[test]
fn lossy_network_with_delays() {
    for seed in [2, 3, 4] {
        let sc = Scenario {
            n: 4,
            seed,
            duration_s: 300,
            target_height: 10,
            drop_per_mille: 150,
            max_delay_ms: 800,
            ..Scenario::default()
        };
        let o = Sim::new(sc).run();
        assert_live(&o, 10, &[0, 1, 2, 3]);
    }
}

#[test]
fn partition_heals() {
    // {0,1} | {2,3}: no quorum on either side; progress resumes after.
    let sc = Scenario {
        n: 4,
        seed: 5,
        duration_s: 300,
        target_height: 12,
        max_delay_ms: 50,
        partitions: vec![(10, 60, vec![vec![0, 1], vec![2, 3]])],
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    // Without +2/3 of anything nobody times out of the prevote step, so
    // the halves wait in round 0 and decide once the partition heals.
    assert_live(&o, 12, &[0, 1, 2, 3]);
}

#[test]
fn minority_partitioned_catches_up() {
    // Node 3 is cut off; {0,1,2} keep a quorum and node 3 catches up later.
    let sc = Scenario {
        n: 4,
        seed: 6,
        duration_s: 300,
        target_height: 20,
        max_delay_ms: 50,
        partitions: vec![(5, 50, vec![vec![3]])],
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_live(&o, 20, &[0, 1, 2, 3]);
    // Heights proposed by the isolated node need a second round.
    assert!(
        o.max_round > 0,
        "expected round changes while the proposer was cut off"
    );
}

#[test]
fn crash_restart_from_wal() {
    // Each validator crashes once (one at a time); restarts replay the
    // handshake and the WAL and never double-sign.
    let sc = Scenario {
        n: 4,
        seed: 7,
        duration_s: 400,
        target_height: 25,
        drop_per_mille: 50,
        max_delay_ms: 200,
        crashes: vec![(0, 7, 6), (1, 23, 9), (2, 41, 3), (3, 55, 20), (0, 80, 1)],
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_live(&o, 25, &[0, 1, 2, 3]);
    assert_eq!(o.restarts, 5);
    assert!(o.replayed > 0, "restarts should replay WAL records");
}

#[test]
fn crashes_at_many_points() {
    // Crash a node at sub-second offsets to hit different steps.
    for (seed, at) in [(8u64, 3i64), (9, 4), (10, 5), (11, 6), (12, 9)] {
        let sc = Scenario {
            n: 4,
            seed,
            duration_s: 200,
            target_height: 10,
            max_delay_ms: 100,
            crashes: vec![
                (usize::try_from(seed % 4).unwrap(), at, 2),
                (usize::try_from((seed + 1) % 4).unwrap(), at + 10, 1),
            ],
            ..Scenario::default()
        };
        let o = Sim::new(sc).run();
        assert_live(&o, 10, &[0, 1, 2, 3]);
    }
}

#[test]
fn double_signer_produces_evidence() {
    let sc = Scenario {
        n: 4,
        seed: 13,
        duration_s: 200,
        target_height: 12,
        max_delay_ms: 40,
        byzantine: Some(3),
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_live(&o, 12, &[0, 1, 2]);
    assert!(
        o.conflicts_reported > 0,
        "conflicting votes were not detected"
    );
    assert!(
        o.evidence_blocks > 0,
        "no duplicate-vote evidence was committed"
    );
}

#[test]
fn validator_set_changes() {
    // Node 0's power goes to 0 at height 4 (removed from height 6); the
    // remaining three keep committing.
    let sc = Scenario {
        n: 4,
        seed: 14,
        duration_s: 200,
        target_height: 14,
        max_delay_ms: 40,
        val_updates: vec![(4, 0, 0), (8, 1, 25)],
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_live(&o, 14, &[0, 1, 2, 3]);
}

#[test]
fn stop_during_delayed_precommit_does_not_sign() {
    // SIGTERM while the validator waits in the delayed precommit: like Go
    // (`case <-cs.Quit(): return` in `enterPrecommit`) it must not sign
    // the precommit on its way out. A precommit signed after the stop
    // makes the restarted node's vote at that height `conflicting data`
    // (seen on Mocha, height 1,721,185).
    let sc = Scenario {
        n: 1,
        seed: 16,
        duration_s: 60,
        target_height: 5,
        crashes: vec![(0, 4, 1)],
        stop_in_precommit_wait: Some(0),
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_eq!(o.precommits_while_stopping, 0);
    assert_eq!(o.restarts, 1);
    assert_live(&o, 5, &[0]);
}

#[test]
fn crash_between_precommit_and_commit_does_not_refuse() {
    // SIGTERM after the validator's precommit reached the WAL but before
    // the block committed (Mocha heights 1,838,650 and 2,179,423). The
    // restart replays the prevote and precommit, then +2/3 precommits from
    // peers arrive before the block: entering precommit again must not
    // ask the privval for a second (nil) precommit, which it refuses as
    // `conflicting data` and the DoubleSignGuardRefused alert reports.
    for seed in 30..38u64 {
        let sc = Scenario {
            n: 4,
            seed,
            duration_s: 120,
            target_height: 8,
            max_delay_ms: 40,
            crash_after_precommit: Some((0, 4, 1)),
            ..Scenario::default()
        };
        let o = Sim::new(sc).run();
        assert_eq!(o.restarts, 1, "seed {seed}");
        assert_live(&o, 8, &[0, 1, 2, 3]);
        assert_eq!(o.sign_refusals, 0, "seed {seed}: privval refused to sign");
    }
}

#[test]
fn single_validator() {
    let sc = Scenario {
        n: 1,
        seed: 15,
        duration_s: 60,
        target_height: 10,
        crashes: vec![(0, 9, 1)],
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_live(&o, 10, &[0]);
}

/// A signer that answers a vote request with an error (Horcrux does while
/// its raft leader is gone, #1126) costs a validator that one vote: the
/// others commit the height, and it signs again at the next one.
#[test]
fn a_vote_the_signer_refused_does_not_stop_later_votes() {
    let sc = Scenario {
        n: 4,
        seed: 1,
        duration_s: 120,
        target_height: 8,
        max_delay_ms: 30,
        refuse_precommit: Some((0, 4)),
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_live(&o, 8, &[0, 1, 2, 3]);
    assert_eq!(o.sign_refusals, 1);
    let address = pub_key(&seed_for(0)).address().clone();
    let precommitted = |height: i64| {
        o.signed_keys
            .iter()
            .any(|k| k.0 == address && k.1 == height && k.3 == ctypes::vote::PRECOMMIT_TYPE)
    };
    assert!(precommitted(3));
    assert!(!precommitted(4));
    assert!(precommitted(5));
}

/// The same error stops a chain with one validator, as in Go: neither
/// asks for the vote again, and a round ends only with +2/3 of the
/// precommits. A restart asks again and the chain goes on.
#[test]
fn a_lone_validator_needs_a_restart_after_a_refused_precommit() {
    let sc = Scenario {
        n: 1,
        seed: 1,
        duration_s: 60,
        target_height: 8,
        refuse_precommit: Some((0, 4)),
        ..Scenario::default()
    };
    let o = Sim::new(sc.clone()).run();
    assert_eq!(o.heights, vec![3]);
    assert_eq!(o.sign_refusals, 1);
    let o = Sim::new(Scenario {
        crashes: vec![(0, 40, 1)],
        ..sc
    })
    .run();
    assert_live(&o, 8, &[0]);
}

#[test]
fn vote_extensions_with_crashes() {
    // Extensions from height 3: precommits carry app extensions, blocks are
    // stored with extended commits and restarts rebuild the last commit
    // from them.
    let sc = Scenario {
        n: 4,
        seed: 16,
        duration_s: 300,
        target_height: 14,
        max_delay_ms: 100,
        drop_per_mille: 30,
        vote_extensions_height: 3,
        crashes: vec![(1, 12, 4), (2, 25, 2)],
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_live(&o, 14, &[0, 1, 2, 3]);
    assert!(o.extended_sigs > 0, "no extended commit signatures stored");
}

/// Random fault schedules: drops, delays, a partition and several crashes
/// per run, with and without vote extensions.
#[test]
fn randomized_faults() {
    for seed in 100..108u64 {
        let mut r = Rng(seed * 7919 + 1);
        let n = 4;
        let mut crashes = Vec::new();
        let mut t = 3;
        for _ in 0..=r.below(4) {
            t += i64::try_from(2 + r.below(15)).unwrap();
            crashes.push((
                usize::try_from(r.below(n)).unwrap(),
                t,
                i64::try_from(1 + r.below(10)).unwrap(),
            ));
            t += 12;
        }
        let ps = i64::try_from(5 + r.below(30)).unwrap();
        let part = vec![(
            ps,
            ps + i64::try_from(5 + r.below(20)).unwrap(),
            vec![vec![usize::try_from(r.below(n)).unwrap()]],
        )];
        let sc = Scenario {
            n: 4,
            seed,
            duration_s: 500,
            target_height: 15,
            drop_per_mille: r.below(200),
            max_delay_ms: 10 + r.below(1500),
            partitions: part,
            crashes,
            vote_extensions_height: if seed % 2 == 0 { 2 } else { 0 },
            ..Scenario::default()
        };
        let o = Sim::new(sc).run();
        assert_live(&o, 15, &[0, 1, 2, 3]);
    }
}

/// Whether every record of a node's durable WAL decodes.
fn wal_is_clean(wal: &[u8]) -> bool {
    let (_, good, err) = decode_all(wal);
    err.is_none() && good == wal.len()
}

#[test]
fn wal_damaged_at_a_crash_is_repaired_before_replay() {
    // The validator crashes right after its precommit reached the WAL, and
    // the crash damages the WAL tail. The restart must repair the WAL
    // (truncate it at the first bad record), replay what is left, and go on
    // without a double sign. An unrepaired WAL would keep the bad bytes
    // in front of every later record.
    for damage in [WalDamage::TornTail, WalDamage::BitFlip, WalDamage::Garbage] {
        let mut damaged = 0;
        for seed in 30..36u64 {
            let sc = Scenario {
                n: 4,
                seed,
                duration_s: 120,
                target_height: 8,
                max_delay_ms: 40,
                crash_after_precommit: Some((0, 4, 1)),
                wal_damage: Some(damage),
                ..Scenario::default()
            };
            let o = Sim::new(sc).run();
            assert_eq!(o.restarts, 1, "{damage:?} seed {seed}");
            assert_live(&o, 8, &[0, 1, 2, 3]);
            if o.wal_damaged {
                damaged += 1;
                assert!(
                    wal_is_clean(&o.wals[0]),
                    "{damage:?} seed {seed}: the damage is still in the WAL"
                );
                assert!(o.replayed > 0, "{damage:?} seed {seed}");
            }
        }
        assert!(damaged >= 3, "{damage:?}: only {damaged} runs were damaged");
    }
}

#[test]
fn failed_end_height_write_stops_the_node_and_the_restart_recovers() {
    // The block is in the block store, but `#ENDHEIGHT` cannot be written.
    // The node must stop before it applies the block. After a restart with
    // a working disk the handshake applies the stored block, the WAL has no
    // marker for it, and the node carries on with the others.
    let sc = Scenario {
        n: 4,
        seed: 41,
        duration_s: 200,
        target_height: 10,
        max_delay_ms: 40,
        wal_fault: Some((0, 0, WalFault::EndHeight(3), 5)),
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_eq!(o.failures.len(), 1, "{:?}", o.failures);
    let (failure, state_height, store_height) = &o.failures[0];
    assert_eq!(
        failure,
        "failed to write EndHeight 3 msg to consensus WAL due to injected WAL failure; \
         check your file system and restart the node"
    );
    assert_eq!((*state_height, *store_height), (2, 3));
    assert_eq!(o.restarts, 1);
    assert!(o.start_errors.is_empty(), "{:?}", o.start_errors);
    assert_live(&o, 10, &[0, 1, 2, 3]);
    // The failed boot wrote no marker for height 3; the restart did not
    // need one.
    let (records, _, _) = decode_all(&o.wals[0]);
    assert!(!records.iter().any(|m| m.msg == WalMessage::EndHeight(3)));
    assert!(records.iter().any(|m| m.msg == WalMessage::EndHeight(4)));
}

#[test]
fn failed_wal_write_of_an_own_vote_stops_the_node_before_the_vote_is_counted() {
    // An own vote is written to the WAL (with fsync) before it is handled.
    // If that write fails the node must stop before the vote reaches its
    // vote sets, which is where the reactor takes the votes it gossips.
    let sc = Scenario {
        n: 4,
        seed: 42,
        duration_s: 200,
        target_height: 10,
        max_delay_ms: 40,
        wal_fault: Some((0, 0, WalFault::OwnPrecommit(3), 5)),
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_eq!(o.failures.len(), 1, "{:?}", o.failures);
    let (failure, state_height, _) = &o.failures[0];
    assert!(failure.starts_with("failed to write "), "{failure}");
    assert!(
        failure.ends_with(
            " msg to consensus WAL due to injected WAL failure; \
             check your file system and restart the node"
        ),
        "{failure}"
    );
    assert_eq!(*state_height, 2);
    assert!(!o.failed_vote_in_vote_set);
    let log = o.wal_log.as_ref().unwrap().lock().unwrap();
    assert!(matches!(
        &log.failed_write,
        Some(WalMessage::MsgInfo {
            msg: ConsensusMessage::Vote(v),
            ..
        }) if v.vote_type == PRECOMMIT_TYPE && v.height == 3
    ));
    drop(log);
    // The restarted node has the precommit in its privval state but not in
    // its WAL. It rejoins without a double sign (checked by the harness).
    assert_eq!(o.restarts, 1);
    assert_live(&o, 10, &[0, 1, 2, 3]);
}

#[test]
fn no_vote_is_signed_while_the_wal_cannot_be_flushed() {
    // `signVote` flushes the WAL first. While the flush fails, the node
    // signs no prevote and no precommit; the others commit without it and
    // it signs again once the flush works.
    let sc = Scenario {
        n: 4,
        seed: 43,
        duration_s: 200,
        target_height: 10,
        max_delay_ms: 40,
        wal_fault: Some((0, 0, WalFault::FlushAt(3), 0)),
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert!(o.failures.is_empty(), "{:?}", o.failures);
    assert_eq!(o.restarts, 0);
    let log = o.wal_log.as_ref().unwrap().lock().unwrap();
    assert!(log.flush_failures > 0);
    assert_eq!(log.votes_signed_while_unflushed, 0);
    drop(log);
    let address = pub_key(&seed_for(0)).address();
    let votes_at = |height: i64| {
        o.signed_keys
            .iter()
            .filter(|(addr, h, _, t)| {
                *addr == address && *h == height && [PREVOTE_TYPE, PRECOMMIT_TYPE].contains(t)
            })
            .count()
    };
    assert_eq!(votes_at(3), 0);
    assert!(votes_at(2) >= 2);
    assert!(votes_at(4) >= 2);
    assert_live(&o, 10, &[0, 1, 2, 3]);
}

#[test]
fn start_refuses_a_wal_that_repair_cannot_fix() {
    // Corruption after the replay marker that is still there after one
    // repair: the node must refuse to start instead of running without its
    // replay. The other validators go on.
    let sc = Scenario {
        n: 4,
        seed: 44,
        duration_s: 120,
        target_height: 8,
        max_delay_ms: 40,
        crashes: vec![(0, 6, 2)],
        wal_fault: Some((0, 1, WalFault::Unrepairable, 0)),
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_eq!(
        o.start_errors,
        ["DataCorruptionError[injected damage after the marker]"]
    );
    assert_eq!(o.restarts, 1);
    assert!(o.failures.is_empty());
    assert_live(&o, 8, &[1, 2, 3]);
    assert!(o.heights[0] < 8, "{:?}", o.heights);
}

#[test]
fn double_sign_check_refuses_a_restart_after_recent_own_signatures() {
    // `double_sign_check_height`: a validator that signed one of the last
    // blocks must not rejoin at once, because another instance with the
    // same key may be running. The restart is refused and signs nothing.
    let sc = Scenario {
        n: 4,
        seed: 45,
        duration_s: 120,
        target_height: 10,
        max_delay_ms: 40,
        crashes: vec![(0, 8, 2)],
        double_sign_check_height: 3,
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_eq!(o.start_errors, ["found signature from the same key"]);
    assert_eq!(o.restarts, 1);
    assert_live(&o, 10, &[1, 2, 3]);
    // The refused node is still where its crash left it: it signed
    // nothing at or after the height it was refused at.
    let refused_at = o.refused_at[0];
    assert!(refused_at > 1, "{refused_at}");
    assert!(o.heights[0] < refused_at, "{:?}", o.heights);
    let address = pub_key(&seed_for(0)).address();
    assert!(
        o.signed_keys
            .iter()
            .any(|(addr, h, _, _)| *addr == address && *h == refused_at - 1)
    );
    assert!(
        !o.signed_keys
            .iter()
            .any(|(addr, h, _, _)| *addr == address && *h > refused_at)
    );
}

#[test]
fn double_sign_check_allows_a_restart_without_recent_own_signatures() {
    // Node 0 leaves the validator set (power 0 at height 4, out from
    // height 6). When it restarts later, the last blocks carry no
    // signature of its key, so the check lets it start. At the first
    // start (height 1) there is nothing to check.
    let sc = Scenario {
        n: 4,
        seed: 46,
        duration_s: 300,
        target_height: 16,
        max_delay_ms: 40,
        val_updates: vec![(4, 0, 0)],
        crashes: vec![(0, 40, 2)],
        double_sign_check_height: 2,
        ..Scenario::default()
    };
    let o = Sim::new(sc).run();
    assert_eq!(o.start_errors, Vec::<String>::new());
    assert_eq!(o.restarts, 1);
    assert_live(&o, 16, &[0, 1, 2, 3]);
}

// ----------------------------------------------------------------------
// The consensus thread (`service::run`) on one validator.

/// A clock that starts at the genesis time and runs faster than real
/// time, so the round timeouts of a few seconds pass in milliseconds.
struct WarpClock {
    started: std::time::Instant,
}

const WARP: i128 = 40;

impl consensus::Clock for WarpClock {
    fn now(&self) -> Time {
        let elapsed = i128::try_from(self.started.elapsed().as_nanos()).unwrap();
        t_at(i128::from(START) * 1_000_000_000 + elapsed * WARP)
    }
    fn sleep_until(&mut self, t: Time) -> bool {
        let wait = nodestore::state::sub_times(t, self.now());
        if wait > 0 {
            let real = u64::try_from(i128::from(wait) / WARP).unwrap();
            std::thread::sleep(std::time::Duration::from_nanos(real));
        }
        true
    }
}

/// One validator on a warped clock, started, with its reactor (no
/// switch: there are no peers) and its fault log if `fault` is set.
struct Service {
    cs: ConsensusState,
    reactor: Arc<consensus::reactor::Reactor>,
    wal_log: Arc<Mutex<WalFaultLog>>,
    /// The disks (taken to boot the node again).
    sim: Option<Sim>,
}

fn service(fault: Option<WalFault>) -> Service {
    let sim = Sim::new(Scenario {
        n: 1,
        seed: 3,
        ..Scenario::default()
    });
    service_on(sim, fault, None)
}

/// The validator of `sim` on its disks. With `waiting_at`, the state
/// machine is built at that (older) state and not started, and the
/// reactor waits for sync: a node that block sync is still feeding.
fn service_on(sim: Sim, fault: Option<WalFault>, waiting_at: Option<State>) -> Service {
    let clock = Box::new(WarpClock {
        started: std::time::Instant::now(),
    });
    service_on_clock(sim, fault, waiting_at, clock)
}

/// [`service_on`] with its own clock.
fn service_on_clock(
    sim: Sim,
    fault: Option<WalFault>,
    waiting_at: Option<State>,
    clock: Box<dyn consensus::Clock>,
) -> Service {
    let node = &sim.nodes[0];
    let bs = BlockStore::new(node.disks.block_db.clone()).unwrap();
    let ss = StateStore::new(node.disks.state_db.clone());
    let state = ss.load_from_db_or_genesis(&sim.genesis).unwrap();
    let pool = Arc::new(mempool::TxPool::new(
        mempool::MempoolConfig::celestia_app(),
        Arc::new(AcceptAll),
        node.disks.app.lock().unwrap().height,
    ));
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(SimApp {
            disk: node.disks.app.clone(),
            pending: None,
            val_updates: Vec::new(),
            v12_after_commit: None,
        }),
        pool,
        Box::new(MemEvidencePool::new(ss.clone(), bs.clone())),
    );
    let now = t_at(i128::from(START) * 1_000_000_000);
    let mut hs = Handshaker::new(ss, state, bs.clone(), &sim.genesis, now);
    let state = hs.handshake(&mut exec).unwrap();
    let wal_log = Arc::new(Mutex::new(WalFaultLog::default()));
    let wal = MemWal::open(node.disks.wal.clone(), now).unwrap();
    let wal: Box<dyn Wal> = match fault {
        Some(fault) => Box::new(FaultyWal {
            inner: wal,
            fault,
            height: 0,
            dead: false,
            log: wal_log.clone(),
        }),
        None => Box::new(wal),
    };
    let pv = FilePv::load(&node.disks.key_path, &node.disks.state_path).unwrap();
    let waiting = waiting_at.is_some();
    let mut cs = ConsensusState::new(
        ConsensusConfig::default(),
        waiting_at.unwrap_or(state),
        exec,
        wal,
        clock,
        Some(Box::new(pv)),
    )
    .unwrap();
    if !waiting {
        cs.start().unwrap();
    }
    let reactor = consensus::reactor::Reactor::new(
        consensus::reactor::ReactorConfig::default(),
        bs,
        consensus::service::snapshot_of(&cs),
        waiting,
    );
    Service {
        cs,
        reactor,
        wal_log,
        sim: Some(sim),
    }
}

type Inputs = (
    std::sync::mpsc::Sender<consensus::service::Input>,
    std::sync::mpsc::Receiver<consensus::service::Input>,
);

/// A consensus input queue.
#[expect(
    clippy::disallowed_methods,
    reason = "the consensus input queue is unbounded, as `consensus::service` takes a `Sender`; bounding it needs Go's separate internal queue (docs/style.md)"
)]
fn input_queue() -> Inputs {
    std::sync::mpsc::channel()
}

/// Runs the consensus thread until `stop_at` is committed (or the thread
/// ends by itself). Returns its result and the heights it committed.
///
/// A thread that does not end is told to stop after 20 s, so a
/// regression fails an assertion and does not hang the test run.
fn run_service(s: &mut Service, inputs: &Inputs, stop_at: i64) -> (Result<(), String>, Vec<i64>) {
    run_service_with(s, Some(&inputs.0), &inputs.1, stop_at)
}

fn run_service_with(
    s: &mut Service,
    watchdog_tx: Option<&std::sync::mpsc::Sender<consensus::service::Input>>,
    inputs: &std::sync::mpsc::Receiver<consensus::service::Input>,
    stop_at: i64,
) -> (Result<(), String>, Vec<i64>) {
    use consensus::service::{Flow, Input};
    use std::sync::atomic::{AtomicBool, Ordering};
    let done = Arc::new(AtomicBool::new(false));
    let watchdog = watchdog_tx.cloned().map(|tx| {
        let done = done.clone();
        std::thread::spawn(move || {
            for _ in 0..400 {
                if done.load(Ordering::SeqCst) {
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(50));
            }
            let _ = tx.send(Input::Stop);
        })
    });
    let committed = Arc::new(Mutex::new(Vec::new()));
    let heights = committed.clone();
    let result = consensus::service::run(&mut s.cs, &s.reactor, inputs, move |_, ev| {
        if let Event::NewBlock { height, .. } = ev {
            let mut heights = heights.lock().unwrap();
            heights.push(*height);
            // The second bound ends a thread that ignored a stop request.
            if *height >= stop_at || heights.len() >= 30 {
                return Flow::Stop;
            }
        }
        Flow::Continue
    });
    done.store(true, Ordering::SeqCst);
    if let Some(w) = watchdog {
        w.join().unwrap();
    }
    let committed = committed.lock().unwrap().clone();
    (result, committed)
}

/// The consensus thread commits blocks without any input, keeps the
/// reactor's view of the round state current, and ends without an error
/// when it is told to stop.
#[test]
fn consensus_thread_commits_blocks_and_stops_on_request() {
    use consensus::service::Input;
    let mut s = service(None);
    let inputs: Inputs = input_queue();
    let tx = inputs.0.clone();
    s.reactor.set_inputs(tx.clone());

    let (result, committed) = run_service(&mut s, &inputs, 3);
    result.unwrap();
    assert_eq!(committed, vec![1, 2, 3]);
    assert_eq!(s.cs.state().last_block_height, 3);
    // The reactor gossips from this snapshot: it must not lag behind.
    let snapshot = s.reactor.snapshot();
    assert_eq!(snapshot.rs.height, s.cs.round_state().height);
    assert_eq!(snapshot.rs.height, 4);
    assert_eq!(snapshot.initial_height, 1);

    // A stop request ends the thread before it commits another block.
    tx.send(Input::Stop).unwrap();
    let (result, committed) = run_service(&mut s, &inputs, i64::MAX);
    result.unwrap();
    assert_eq!(committed, Vec::<i64>::new());

    // `TxsAvailable` is an input like any other, and the thread goes on.
    tx.send(Input::TxsAvailable).unwrap();
    let (result, committed) = run_service(&mut s, &inputs, 5);
    result.unwrap();
    assert_eq!(committed, vec![4, 5]);

    // When every sender is gone (the node shuts down), the thread ends.
    let (other, _unused) = input_queue();
    s.reactor.set_inputs(other);
    drop(tx);
    let (last_sender, inputs) = inputs;
    drop(last_sender);
    let (result, committed) = run_service_with(&mut s, None, &inputs, i64::MAX);
    result.unwrap();
    assert_eq!(committed, Vec::<i64>::new());
}

/// A WAL write that fails is a consensus failure: the thread ends with
/// that error and does not commit the block. The node must not go on
/// with a WAL it cannot write.
#[test]
fn consensus_thread_ends_with_the_consensus_failure() {
    let mut s = service(Some(WalFault::OwnPrecommit(2)));
    let inputs: Inputs = input_queue();
    s.reactor.set_inputs(inputs.0.clone());
    let (result, committed) = run_service(&mut s, &inputs, 5);
    let err = result.unwrap_err();
    assert!(
        err.starts_with("CONSENSUS FAILURE: failed to write "),
        "{err}"
    );
    assert!(err.contains("injected WAL failure"), "{err}");
    assert_eq!(committed, vec![1]);
    assert_eq!(s.cs.state().last_block_height, 1);
    assert!(matches!(
        &s.wal_log.lock().unwrap().failed_write,
        Some(WalMessage::MsgInfo {
            msg: ConsensusMessage::Vote(v),
            ..
        }) if v.vote_type == PRECOMMIT_TYPE && v.height == 2
    ));
}

/// A peer's claim of a +2/3 majority for a round that this height cannot
/// have is refused by the state machine. The thread goes on.
#[test]
fn consensus_thread_survives_a_bad_majority_claim() {
    use consensus::service::Input;
    let mut s = service(None);
    let inputs: Inputs = input_queue();
    let tx = inputs.0.clone();
    s.reactor.set_inputs(tx.clone());
    let peer = p2p::NodeKey::from_seed(&[9; 32]).id();
    let claim = |height: i64, vote_type: i32| Input::PeerMaj23 {
        height,
        round: 0,
        vote_type,
        peer,
        slot: consensus::peer_queue::QueueSlot::detached(),
        block_id: BlockId {
            hash: vec![1; 32],
            part_set_header: ctypes::PartSetHeader {
                total: 1,
                hash: vec![2; 32],
            },
        },
    };
    tx.send(claim(1, PREVOTE_TYPE)).unwrap();
    tx.send(claim(1, 99)).unwrap();
    tx.send(claim(77, PRECOMMIT_TYPE)).unwrap();
    let (result, committed) = run_service(&mut s, &inputs, 2);
    result.unwrap();
    assert_eq!(committed, vec![1, 2]);
}

/// The round state the consensus thread publishes to the reactor shares
/// the vote sets of the state machine: publishing does not copy them.
#[test]
fn the_reactor_snapshot_shares_the_vote_sets() {
    let s = service(None);
    let rs = s.cs.round_state();
    let snapshot = consensus::service::snapshot_of(&s.cs);
    assert_eq!(snapshot.rs.height, rs.height);
    let rounds = rs.votes.rounds();
    assert!(!rounds.is_empty());
    assert_eq!(snapshot.rs.votes.rounds(), rounds);
    for round in rounds {
        assert!(std::ptr::eq(
            rs.votes.prevotes(round).unwrap(),
            snapshot.rs.votes.prevotes(round).unwrap()
        ));
        assert!(std::ptr::eq(
            rs.votes.precommits(round).unwrap(),
            snapshot.rs.votes.precommits(round).unwrap()
        ));
    }
}

/// A chain of three blocks made by the validator, and its state after
/// block 1 and after block 3. The validator is stopped; `Sim` has its
/// disks.
fn three_blocks() -> (Sim, State, State) {
    let mut s = service(None);
    let inputs: Inputs = input_queue();
    let (result, _) = run_service(&mut s, &inputs, 1);
    result.unwrap();
    let after_one = s.cs.state().clone();
    let (result, _) = run_service(&mut s, &inputs, 3);
    result.unwrap();
    let after_three = s.cs.state().clone();
    assert_eq!(
        (after_one.last_block_height, after_three.last_block_height),
        (1, 3)
    );
    let sim = s.sim.take().unwrap();
    drop(s);
    (sim, after_one, after_three)
}

/// The hand-over from block sync: the state machine was built at an old
/// state and waits. `SwitchToConsensus` brings the synced state; the
/// node rebuilds the last commit from the block store, leaves the
/// waiting mode and goes on with the next height.
#[test]
fn switch_to_consensus_continues_from_the_synced_state() {
    use consensus::service::Input;
    let (sim, after_one, after_three) = three_blocks();
    let mut s = service_on(sim, None, Some(after_one));
    assert!(s.reactor.wait_sync());
    let inputs: Inputs = input_queue();
    let tx = inputs.0.clone();
    s.reactor.set_inputs(tx.clone());
    tx.send(Input::SwitchToConsensus {
        state: Box::new(after_three),
        skip_wal: true,
    })
    .unwrap();
    let (result, committed) = run_service(&mut s, &inputs, 5);
    result.unwrap();
    assert_eq!(committed, vec![4, 5]);
    assert!(!s.reactor.wait_sync());
    assert_eq!(s.reactor.snapshot().rs.height, 6);
    assert_eq!(s.cs.state().last_block_height, 5);
}

/// If the commit of the last synced block is not in the block store, the
/// node cannot prove that block to its peers. The hand-over fails: the
/// thread ends, the node stays in the waiting mode, and it signs nothing
/// for the next height.
#[test]
fn switch_to_consensus_refuses_a_synced_state_without_its_commit() {
    use consensus::service::Input;
    let (sim, after_one, after_three) = three_blocks();
    let mut batch = kvdb::WriteBatch::new();
    batch.delete(b"SC:3".to_vec());
    sim.nodes[0].disks.block_db.write(batch).unwrap();
    let (key_path, state_path) = (
        sim.nodes[0].disks.key_path.clone(),
        sim.nodes[0].disks.state_path.clone(),
    );

    let mut s = service_on(sim, None, Some(after_one));
    let inputs: Inputs = input_queue();
    let tx = inputs.0.clone();
    s.reactor.set_inputs(tx.clone());
    tx.send(Input::SwitchToConsensus {
        state: Box::new(after_three),
        skip_wal: true,
    })
    .unwrap();
    let (result, committed) = run_service(&mut s, &inputs, 5);
    result.unwrap();
    assert_eq!(committed, Vec::<i64>::new());
    assert!(s.reactor.wait_sync());
    let signed = FilePv::load(&key_path, &state_path)
        .unwrap()
        .last_sign_state;
    assert_eq!(signed.height, 3, "nothing signed after the synced height");
}

/// At the start of each delayed-precommit wait: the height of the
/// reactor's snapshot, whether that snapshot already holds the polka of its
/// round, and whether `on_event` has seen the node's prevote at that height.
type WaitRecord = (i64, bool, bool);

/// A clock that runs 4 times faster than real time (slow enough that the
/// delayed precommit is still ahead when the polka forms, unlike
/// [`WarpClock`]) and records a [`WaitRecord`] whenever consensus starts
/// the delayed-precommit wait.
struct PublishProbe {
    started: std::time::Instant,
    reactor: Arc<Mutex<Option<Arc<consensus::reactor::Reactor>>>>,
    prevotes_seen: Arc<Mutex<BTreeSet<i64>>>,
    at_wait: Arc<Mutex<Vec<WaitRecord>>>,
}

impl consensus::Clock for PublishProbe {
    fn now(&self) -> Time {
        let elapsed = i128::try_from(self.started.elapsed().as_nanos()).unwrap();
        t_at(i128::from(START) * 1_000_000_000 + elapsed * 4)
    }
    fn sleep_until(&mut self, t: Time) -> bool {
        if let Some(r) = self.reactor.lock().unwrap().clone() {
            let snap = r.snapshot();
            let rs = &snap.rs;
            let polka = rs
                .votes
                .prevotes(rs.round)
                .and_then(consensus::vote_set::VoteSet::two_thirds_majority)
                .is_some();
            let seen = self.prevotes_seen.lock().unwrap().contains(&rs.height);
            self.at_wait.lock().unwrap().push((rs.height, polka, seen));
        }
        let wait = nodestore::state::sub_times(t, self.now());
        if wait > 0 {
            std::thread::sleep(std::time::Duration::from_nanos(
                u64::try_from(wait / 4).unwrap(),
            ));
        }
        true
    }
}

/// #1035: consensus waits for the delayed precommit after the polka, as Go
/// does, but it must first publish what it did: the votes go to the
/// reactor (its snapshot, which the vote gossip reads, and `HasVote`) and
/// to `on_event` (the RPC's round state and `Vote` events). Go fires
/// `EventVote` in `addVote` and calls `unlockAll` before the timer. Before,
/// both waited until the end of the delay.
#[test]
fn the_polka_is_published_before_the_delayed_precommit_wait() {
    use consensus::service::{Flow, Input};
    let sim = Sim::new(Scenario {
        n: 1,
        seed: 3,
        ..Scenario::default()
    });
    let reactor_slot = Arc::new(Mutex::new(None));
    let prevotes_seen = Arc::new(Mutex::new(BTreeSet::new()));
    let at_wait = Arc::new(Mutex::new(Vec::new()));
    let clock = Box::new(PublishProbe {
        started: std::time::Instant::now(),
        reactor: reactor_slot.clone(),
        prevotes_seen: prevotes_seen.clone(),
        at_wait: at_wait.clone(),
    });
    let mut s = service_on_clock(sim, None, None, clock);
    *reactor_slot.lock().unwrap() = Some(s.reactor.clone());
    let inputs: Inputs = input_queue();
    s.reactor.set_inputs(inputs.0.clone());
    let watchdog = {
        let tx = inputs.0.clone();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_secs(20));
            let _ = tx.send(Input::Stop);
        })
    };
    let seen = prevotes_seen.clone();
    // Every prevote event, by height: the hook publishes the events it
    // gets once, and the loop does not publish them again.
    let prevote_events = Arc::new(Mutex::new(BTreeMap::<i64, usize>::new()));
    let counts = prevote_events.clone();
    let result = consensus::service::run(&mut s.cs, &s.reactor, &inputs.1, move |cs, ev| {
        // The hook gets the state read-only, in the step it waits in.
        let _: &ConsensusState = cs;
        match ev {
            Event::Vote(v) if v.vote_type == PREVOTE_TYPE => {
                seen.lock().unwrap().insert(v.height);
                *counts.lock().unwrap().entry(v.height).or_default() += 1;
            }
            Event::NewBlock { height, .. } if *height >= 3 => return Flow::Stop,
            _ => {}
        }
        Flow::Continue
    });
    result.unwrap();
    drop(watchdog);
    let at_wait = at_wait.lock().unwrap().clone();
    assert!(at_wait.len() >= 3, "{at_wait:?}");
    let prevote_events = prevote_events.lock().unwrap().clone();
    for (height, count) in &prevote_events {
        assert_eq!(
            *count, 1,
            "height {height}: prevote events {prevote_events:?}"
        );
    }
    for (height, polka, seen) in &at_wait {
        assert!(
            *polka,
            "height {height}: the reactor's snapshot has no polka at the wait: {at_wait:?}"
        );
        assert!(
            *seen,
            "height {height}: on_event has not seen the prevote at the wait: {at_wait:?}"
        );
    }
}
