//! A validator cluster under deterministic simulation.
//!
//! Every node runs the real [`ConsensusState`] with the real block
//! executor, block and state stores, mempool, a file-backed privval and an
//! in-memory WAL whose unsynced writes are lost on a crash. The
//! application is a small deterministic state machine (a hash chain over
//! the block's transactions). A [`Scheduler`] drives message delivery,
//! timers and gossip ticks on simulated time; a [`ClusterPlan`] injects
//! the faults: message loss, duplication and delay, partitions, crashes
//! and restarts from durable state, per-node clock skew and equivocating
//! (byzantine) validators.
//!
//! Invariants, checked as the run goes (it stops at the first violation):
//!
//! - **safety**: all nodes commit the same block id and reach the same app
//!   hash at every height;
//! - **no double signing**: no honest validator signs two different
//!   blocks for one (height, round, type), across restarts;
//! - **no consensus failure**: no node's state machine stops on an error;
//! - **liveness**: once every fault has healed, every node reaches the
//!   target height within `liveness_window_ms`.
//!
//! A panic anywhere in the node is reported by the runner as a violation.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use consensus::{
    ConsensusConfig, ConsensusMessage, ConsensusState, Event, Gossip, MemWal, Network,
};
use ctypes::proto::abci;
use ctypes::vote::PREVOTE_TYPE;
use ctypes::{BlockId, PubKey, Time, Vote};
use kvdb::{KvBackend, MemBackend};
use nodestore::genesis::GenesisValidator;
use nodestore::{
    AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, StateStore,
};
use privval::FilePv;
use serde::{Deserialize, Serialize};

use crate::net::{NetConfig, Partition};
use crate::rng::SimRng;
use crate::runner::{Run, Simulation, Violation};
use crate::sched::Scheduler;
use crate::trace::Trace;

/// Unix time the simulated chain starts at.
const START_S: i64 = 1_800_000_000;
const START_NS: i128 = START_S as i128 * 1_000_000_000;
const MS: i128 = 1_000_000;
const GOSSIP_TICK_NS: i128 = 300 * MS;

/// A node goes down at `at_ms` and restarts from its durable state
/// `down_ms` later.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Crash {
    /// The node.
    pub node: usize,
    /// When it crashes, in simulated milliseconds since the start.
    pub at_ms: u64,
    /// How long it stays down.
    pub down_ms: u64,
}

/// Deliberate bugs, to check that the invariant checks and the shrinker
/// work on the real system. Generated plans never contain one.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum Sabotage {
    /// The node's application computes a different app hash at `height`.
    AppHashFork {
        /// The node.
        node: usize,
        /// The height.
        height: i64,
    },
}

/// The faults of one cluster run.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClusterPlan {
    /// Validators (equal power), one per node.
    pub validators: usize,
    /// Every node must commit this height.
    pub target_height: i64,
    /// Link behaviour.
    pub net: NetConfig,
    /// Timed partitions.
    pub partitions: Vec<Partition>,
    /// Crashes and restarts.
    pub crashes: Vec<Crash>,
    /// Per-node clock offset (empty: none).
    pub skew_ms: Vec<i64>,
    /// Validators that follow every prevote with a conflicting one.
    pub byzantine: Vec<usize>,
    /// First height with vote extensions (0: disabled).
    pub vote_extensions_height: i64,
    /// Every partition and crash is over by then.
    pub heal_ms: u64,
    /// After `heal_ms`, how long the nodes get to reach the target.
    pub liveness_window_ms: u64,
    /// A deliberate bug (tests of the harness only).
    pub sabotage: Option<Sabotage>,
}

impl ClusterPlan {
    /// No faults: `validators` nodes on a fast reliable network.
    #[must_use]
    pub fn quiet(validators: usize, target_height: i64) -> Self {
        Self {
            validators,
            target_height,
            net: NetConfig::default(),
            partitions: Vec::new(),
            crashes: Vec::new(),
            skew_ms: Vec::new(),
            byzantine: Vec::new(),
            vote_extensions_height: 0,
            heal_ms: 0,
            liveness_window_ms: 120_000,
            sabotage: None,
        }
    }

    /// A rough size of the plan, which shrinking strictly reduces.
    #[must_use]
    pub fn weight(&self) -> u64 {
        let span = |a: u64, b: u64| 1 + b.saturating_sub(a) / 100;
        let mut w = 0;
        w += u64::try_from(self.target_height).unwrap_or(0);
        w += self.net.drop_per_mille + self.net.dup_per_mille;
        w += self.net.max_delay_ms.saturating_sub(self.net.min_delay_ms) / 10;
        w += self
            .partitions
            .iter()
            .map(|p| 10 + span(p.start_ms, p.end_ms))
            .sum::<u64>();
        w += self
            .crashes
            .iter()
            .map(|c| 10 + c.down_ms / 100)
            .sum::<u64>();
        w += self
            .skew_ms
            .iter()
            .map(|s| 1 + s.unsigned_abs() / 10)
            .sum::<u64>();
        w += 10 * self.byzantine.len() as u64;
        w += u64::from(self.vote_extensions_height > 0);
        w
    }
}

/// The cluster simulation and the space its fault plans are drawn from.
#[derive(Debug, Clone)]
pub struct ClusterSim {
    /// Fewest validators in a generated plan.
    pub min_validators: usize,
    /// Most validators in a generated plan.
    pub max_validators: usize,
    /// Highest target height.
    pub max_target_height: i64,
    /// Latest time faults may last until.
    pub max_heal_ms: u64,
    /// Events kept in full in a run's report (`DST_TRACE_TAIL`, or 40).
    pub trace_tail: usize,
}

impl Default for ClusterSim {
    fn default() -> Self {
        Self {
            min_validators: 1,
            max_validators: 7,
            max_target_height: 8,
            max_heal_ms: 20_000,
            trace_tail: trace_tail(),
        }
    }
}

fn idx(r: &mut SimRng, n: usize) -> usize {
    usize::try_from(r.below(n as u64)).unwrap_or(0)
}

impl Simulation for ClusterSim {
    type Plan = ClusterPlan;

    fn name(&self) -> &'static str {
        "cluster"
    }

    fn plan(&self, seed: u64) -> ClusterPlan {
        let mut rng = SimRng::new(seed).fork(0x706c_616e); // "plan"
        let n = usize::try_from(rng.range(self.min_validators as u64, self.max_validators as u64))
            .unwrap_or(1);
        let max_target = u64::try_from(self.max_target_height).unwrap_or(2).max(2);
        let mut plan = ClusterPlan::quiet(n, i64::try_from(rng.range(2, max_target)).unwrap_or(2));
        plan.heal_ms = rng.range(self.max_heal_ms / 4, self.max_heal_ms);
        plan.net = NetConfig {
            drop_per_mille: if rng.chance(500) { rng.below(250) } else { 0 },
            dup_per_mille: if rng.chance(300) { rng.below(200) } else { 0 },
            min_delay_ms: 1,
            max_delay_ms: *rng.pick(&[5, 50, 300, 1_500]),
        };
        if n > 1 && rng.chance(500) {
            for _ in 0..rng.range(1, 2) {
                let start = rng.below(plan.heal_ms);
                let end = rng.range(start + 1, plan.heal_ms);
                let mut group: Vec<usize> = (0..n).filter(|_| rng.chance(400)).collect();
                if group.is_empty() || group.len() == n {
                    group = vec![idx(&mut rng, n)];
                }
                plan.partitions.push(Partition {
                    start_ms: start,
                    end_ms: end,
                    groups: vec![group],
                });
            }
        }
        if rng.chance(600) {
            for _ in 0..rng.range(1, 4) {
                let at = rng.below(plan.heal_ms);
                let down = rng.range(1, plan.heal_ms - at);
                plan.crashes.push(Crash {
                    node: idx(&mut rng, n),
                    at_ms: at,
                    down_ms: down,
                });
            }
        }
        if rng.chance(400) {
            plan.skew_ms = (0..n)
                .map(|_| i64::try_from(rng.below(1_001)).unwrap_or(0) - 500)
                .collect();
        }
        let max_faulty = (n - 1) / 3;
        if max_faulty > 0 && rng.chance(300) {
            let mut byz: Vec<usize> = (0..n).collect();
            while byz.len() > max_faulty {
                byz.remove(idx(&mut rng, byz.len()));
            }
            plan.byzantine = byz;
        }
        if rng.chance(300) {
            plan.vote_extensions_height = i64::try_from(rng.range(1, 3)).unwrap_or(1);
        }
        plan
    }

    fn run(&self, seed: u64, plan: &ClusterPlan) -> Run {
        Cluster::new(seed, plan.clone(), self.trace_tail).run()
    }

    fn shrink(&self, p: &ClusterPlan) -> Vec<ClusterPlan> {
        let mut out = Vec::new();
        let mut with = |f: &dyn Fn(&mut ClusterPlan)| {
            let mut c = p.clone();
            f(&mut c);
            if c.weight() < p.weight() {
                out.push(c);
            }
        };
        // Whole fault classes first, then single faults, then milder ones.
        with(&|c| c.crashes.clear());
        with(&|c| c.partitions.clear());
        with(&|c| c.byzantine.clear());
        with(&|c| c.skew_ms.clear());
        with(&|c| c.net.drop_per_mille = 0);
        with(&|c| c.net.dup_per_mille = 0);
        with(&|c| c.net.max_delay_ms = c.net.min_delay_ms);
        with(&|c| c.vote_extensions_height = 0);
        for i in 0..p.crashes.len() {
            with(&|c| {
                c.crashes.remove(i);
            });
            with(&|c| c.crashes[i].down_ms /= 2);
        }
        for i in 0..p.partitions.len() {
            with(&|c| {
                c.partitions.remove(i);
            });
            with(&|c| {
                let q = &mut c.partitions[i];
                q.end_ms = q.start_ms + (q.end_ms - q.start_ms) / 2;
            });
        }
        for i in 0..p.byzantine.len() {
            with(&|c| {
                c.byzantine.remove(i);
            });
        }
        for i in 0..p.skew_ms.len() {
            with(&|c| c.skew_ms[i] /= 2);
        }
        with(&|c| c.net.drop_per_mille /= 2);
        with(&|c| c.net.dup_per_mille /= 2);
        with(&|c| c.net.max_delay_ms = c.net.min_delay_ms.max(c.net.max_delay_ms / 2));
        with(&|c| c.target_height = (c.target_height / 2).max(2));
        with(&|c| c.target_height -= 1);
        out
    }
}

// ----------------------------------------------------------------------
// The application.

#[derive(Debug, Default, Clone)]
struct AppDisk {
    height: i64,
    hash: Vec<u8>,
}

struct SimApp {
    disk: Arc<Mutex<AppDisk>>,
    pending: Option<AppDisk>,
    fork_at: Option<i64>,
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
        dynamic_timeout_commit: d(0, 800_000_000),
    }
}

fn locked<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

impl AppConn for SimApp {
    fn info(&mut self) -> nodestore::Result<abci::ResponseInfo> {
        let d = locked(&self.disk).clone();
        Ok(abci::ResponseInfo {
            last_block_height: d.height,
            last_block_app_hash: d.hash,
            app_version: 1,
            timeout_info: Some(timeouts()),
            ..Default::default()
        })
    }

    fn init_chain(
        &mut self,
        _: abci::RequestInitChain,
    ) -> nodestore::Result<abci::ResponseInitChain> {
        let h = hash::sha256(b"dst-genesis").to_vec();
        locked(&self.disk).hash.clone_from(&h);
        Ok(abci::ResponseInitChain {
            app_hash: h,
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
        req: abci::RequestProcessProposal,
    ) -> nodestore::Result<abci::ResponseProcessProposal> {
        use abci::response_process_proposal::ProposalStatus;
        let txs: Vec<ctypes::Tx> = req.txs.iter().cloned().map(ctypes::Tx).collect();
        let ok = req.data_root_hash == ctypes::txs_hash(&txs);
        Ok(abci::ResponseProcessProposal {
            status: if ok {
                ProposalStatus::Accept
            } else {
                ProposalStatus::Reject
            }
            .into(),
        })
    }

    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> nodestore::Result<abci::ResponseFinalizeBlock> {
        let prev = locked(&self.disk).clone();
        if req.height != prev.height + 1 {
            return Err(nodestore::Error::new(format!(
                "finalize height {} after committed height {}",
                req.height, prev.height
            )));
        }
        let mut buf = prev.hash.clone();
        buf.extend_from_slice(&req.height.to_be_bytes());
        for t in &req.txs {
            buf.extend_from_slice(t);
        }
        for m in &req.misbehavior {
            buf.extend_from_slice(&m.height.to_be_bytes());
        }
        if self.fork_at == Some(req.height) {
            buf.extend_from_slice(b"sabotage");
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
                    data: t.clone(),
                    gas_used: i64::try_from(t.len()).unwrap_or(0),
                    ..Default::default()
                })
                .collect(),
            app_hash: hash,
            timeout_info: Some(timeouts()),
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
        use abci::response_verify_vote_extension::VerifyStatus;
        let ok = req.vote_extension == format!("ext-{}", req.height).into_bytes();
        Ok(abci::ResponseVerifyVoteExtension {
            status: if ok {
                VerifyStatus::Accept
            } else {
                VerifyStatus::Reject
            }
            .into(),
        })
    }

    fn commit(&mut self) -> nodestore::Result<abci::ResponseCommit> {
        if let Some(p) = self.pending.take() {
            *locked(&self.disk) = p;
        }
        Ok(abci::ResponseCommit::default())
    }
}

/// CheckTx of the mempool connection: accepts everything.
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

// ----------------------------------------------------------------------
// Clock.

/// A node's clock: the global simulated time plus the node's skew. A wait
/// inside the state machine (the delayed precommit) moves the node's own
/// time forward without moving the global one.
struct SimClock {
    global: Arc<Mutex<Time>>,
    skew_ns: i128,
    busy: Time,
}

fn time_at(ns: i128) -> Time {
    Time::from_unix(
        i64::try_from(ns.div_euclid(1_000_000_000)).unwrap_or(i64::MAX),
        i32::try_from(ns.rem_euclid(1_000_000_000)).unwrap_or(0),
    )
}

impl consensus::Clock for SimClock {
    fn now(&self) -> Time {
        let g = time_at(locked(&self.global).unix_nanos() + self.skew_ns);
        if self.busy > g { self.busy } else { g }
    }
    fn sleep_until(&mut self, t: Time) -> bool {
        if t > self.busy {
            self.busy = t;
        }
        true
    }
}

// ----------------------------------------------------------------------
// Nodes.

/// What survives a crash.
struct Disks {
    block_db: Arc<dyn KvBackend>,
    state_db: Arc<dyn KvBackend>,
    app: Arc<Mutex<AppDisk>>,
    wal: Arc<Mutex<Vec<u8>>>,
    _pv_dir: tempfile::TempDir,
    key_path: PathBuf,
    state_path: PathBuf,
}

struct Running {
    cs: ConsensusState,
    pool: Arc<mempool::TxPool>,
    gossip: Gossip,
    timer: Option<Time>,
}

struct Node {
    disks: Disks,
    running: Option<Running>,
    seed: [u8; 32],
    skew_ns: i128,
    /// Boots so far; events of an earlier boot are dropped.
    boots: u64,
    /// Crashes whose down time has not ended.
    down: usize,
}

fn key_seed(i: usize) -> [u8; 32] {
    let mut s = [0u8; 32];
    s[..8].copy_from_slice(&(i as u64 + 1).to_be_bytes());
    s[8..12].copy_from_slice(b"dst!");
    s
}

fn pub_key(seed: &[u8; 32]) -> anyhow::Result<PubKey> {
    let pk = crypto::ed25519::private_key_from_seed(seed);
    Ok(PubKey::Ed25519(
        crypto::ed25519::public_key_from_private_key(&pk).map_err(|e| anyhow::anyhow!("{e:?}"))?,
    ))
}

enum Ev {
    Deliver {
        to: usize,
        from: usize,
        bytes: Vec<u8>,
    },
    /// A timeout of the node's boot with this number.
    Timer(usize, u64),
    /// A gossip tick of the node's boot with this number.
    GossipTick(usize, u64),
    Crash(usize),
    Restart(usize),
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

fn describe(m: &ConsensusMessage) -> String {
    match m {
        ConsensusMessage::NewRoundStep {
            height,
            round,
            step,
            ..
        } => {
            format!("step {height}/{round}/{step:?}")
        }
        ConsensusMessage::Proposal(p) => format!("proposal {}/{}", p.height, p.round),
        ConsensusMessage::BlockPart {
            height,
            round,
            part,
        } => {
            format!("part {height}/{round}#{}", part.index)
        }
        ConsensusMessage::Vote(v) => format!(
            "vote {}/{} t{} v{} {}",
            v.height,
            v.round,
            v.vote_type,
            v.validator_index,
            hex::encode(v.block_id.hash.get(..4).unwrap_or_default())
        ),
        other => format!("{:?}", std::mem::discriminant(other)),
    }
}

/// (validator address, height, round, signed message type).
type SignKey = (Vec<u8>, i64, i32, i32);

struct Cluster {
    plan: ClusterPlan,
    nodes: Vec<Node>,
    genesis: GenesisDoc,
    global: Arc<Mutex<Time>>,
    sched: Scheduler<Ev>,
    net_rng: SimRng,
    trace: Trace,
    signed: BTreeMap<SignKey, BTreeSet<Vec<u8>>>,
    commits: BTreeMap<i64, (BlockId, Vec<u8>, usize)>,
    max_round: i32,
    restarts: usize,
}

fn fail<T>(kind: &str, msg: impl Into<String>) -> Result<T, Violation> {
    Err(Violation::new(kind, msg))
}

fn setup<T, E: std::fmt::Display>(r: Result<T, E>, what: &str) -> Result<T, Violation> {
    r.map_err(|e| Violation::new("setup", format!("{what}: {e}")))
}

impl Cluster {
    fn new(seed: u64, plan: ClusterPlan, tail: usize) -> Self {
        let root = SimRng::new(seed);
        Self {
            nodes: Vec::new(),
            genesis: GenesisDoc {
                genesis_time: Time::from_unix(START_S, 0),
                chain_id: "dst-chain".into(),
                initial_height: 1,
                consensus_params: ctypes::ConsensusParams::default_params(),
                validators: Vec::new(),
                app_hash: Vec::new(),
                app_state: b"{}".to_vec(),
            },
            global: Arc::new(Mutex::new(time_at(START_NS))),
            sched: Scheduler::new(START_NS),
            net_rng: root.fork(0x006e_6574), // "net"
            trace: Trace::new(tail),
            signed: BTreeMap::new(),
            commits: BTreeMap::new(),
            max_round: 0,
            restarts: 0,
            plan,
        }
    }

    fn run(mut self) -> Run {
        let result = self.drive();
        Run::new(self.trace, result)
    }

    fn init(&mut self) -> Result<(), Violation> {
        let n = self.plan.validators;
        if n == 0 {
            return fail("setup", "no validators");
        }
        for i in 0..n {
            self.genesis.validators.push(GenesisValidator {
                address: Vec::new(),
                pub_key: setup(pub_key(&key_seed(i)), "key")?,
                power: 10,
                name: format!("v{i}"),
            });
        }
        self.genesis
            .consensus_params
            .abci
            .vote_extensions_enable_height = self.plan.vote_extensions_height;
        setup(self.genesis.validate_and_complete(Time::ZERO), "genesis")?;
        for i in 0..n {
            let dir = setup(tempfile::tempdir(), "tempdir")?;
            let key_path = dir.path().join("priv_validator_key.json");
            let state_path = dir.path().join("priv_validator_state.json");
            let key = setup(
                privval::FilePvKey::from_priv_key(crypto::ed25519::private_key_from_seed(
                    &key_seed(i),
                )),
                "privval key",
            )?;
            setup(
                FilePv::new(key, Some(key_path.clone()), Some(state_path.clone())).save(),
                "privval save",
            )?;
            let skew_ms = self.plan.skew_ms.get(i).copied().unwrap_or(0);
            self.nodes.push(Node {
                disks: Disks {
                    block_db: Arc::new(MemBackend::new()),
                    state_db: Arc::new(MemBackend::new()),
                    app: Arc::new(Mutex::new(AppDisk::default())),
                    wal: Arc::new(Mutex::new(Vec::new())),
                    _pv_dir: dir,
                    key_path,
                    state_path,
                },
                running: None,
                seed: key_seed(i),
                skew_ns: i128::from(skew_ms) * MS,
                boots: 0,
                down: 0,
            });
        }
        Ok(())
    }

    fn drive(&mut self) -> Result<String, Violation> {
        self.init()?;
        for i in 0..self.plan.validators {
            self.boot(i)?;
        }
        for c in self.plan.crashes.clone() {
            if c.node >= self.nodes.len() {
                continue;
            }
            self.sched
                .at(START_NS + i128::from(c.at_ms) * MS, Ev::Crash(c.node));
            self.sched.at(
                START_NS + i128::from(c.at_ms + c.down_ms) * MS,
                Ev::Restart(c.node),
            );
        }
        let deadline = START_NS + i128::from(self.plan.heal_ms + self.plan.liveness_window_ms) * MS;
        let heal = START_NS + i128::from(self.plan.heal_ms) * MS;
        while let Some((at, ev)) = self.sched.pop() {
            if at > deadline {
                break;
            }
            *locked(&self.global) = time_at(at);
            self.step(at, ev)?;
            if at >= heal && self.heights().iter().all(|h| *h >= self.plan.target_height) {
                return Ok(self.summary());
            }
        }
        fail(
            "liveness",
            format!(
                "heights {:?} < target {} {} ms after every fault healed; round states {}",
                self.heights(),
                self.plan.target_height,
                self.plan.liveness_window_ms,
                self.round_states()
            ),
        )
    }

    fn heights(&self) -> Vec<i64> {
        self.nodes
            .iter()
            .map(|n| {
                n.running
                    .as_ref()
                    .map_or(-1, |r| r.cs.state().last_block_height)
            })
            .collect()
    }

    /// Each node's height/round/step and next timeout, for a stuck run.
    fn round_states(&self) -> String {
        let mut out = Vec::new();
        for (i, n) in self.nodes.iter().enumerate() {
            out.push(match &n.running {
                None => format!("n{i} down"),
                Some(r) => {
                    let rs = r.cs.round_state();
                    let timeout = r.cs.next_timeout().map_or_else(
                        || "none".to_owned(),
                        |t| format!("{}ms", (t.unix_nanos() - self.sched.now()) / MS),
                    );
                    format!(
                        "n{i} {}/{}/{:?} timeout {timeout}",
                        rs.height, rs.round, rs.step
                    )
                }
            });
        }
        out.join(", ")
    }

    fn summary(&self) -> String {
        format!(
            "heights {:?}, max round {}, restarts {}, {} events",
            self.heights(),
            self.max_round,
            self.restarts,
            self.trace.events()
        )
    }

    fn step(&mut self, at: i128, ev: Ev) -> Result<(), Violation> {
        match ev {
            Ev::Deliver { to, from, bytes } => {
                let Some(run) = self.nodes[to].running.as_mut() else {
                    return Ok(());
                };
                let msg = ConsensusMessage::decode(&bytes)
                    .map_err(|e| Violation::new("codec", format!("{e:?}")))?;
                self.trace
                    .record(at, format_args!("{from}->{to} {}", describe(&msg)));
                run.gossip.receive(&mut run.cs, &format!("n{from}"), msg);
                self.after(to)?;
            }
            Ev::Timer(i, boot) => {
                if boot != self.nodes[i].boots {
                    return Ok(());
                }
                let Some(run) = self.nodes[i].running.as_mut() else {
                    return Ok(());
                };
                run.timer = None;
                self.trace.record(at, format_args!("timer n{i}"));
                run.cs.tick();
                self.after(i)?;
            }
            Ev::GossipTick(i, boot) => {
                if boot != self.nodes[i].boots {
                    return Ok(());
                }
                let peers = self.peers_of(i);
                let Some(run) = self.nodes[i].running.as_mut() else {
                    return Ok(());
                };
                let mut net = SimNet {
                    peers,
                    out: Vec::new(),
                };
                self.trace.record(at, format_args!("gossip n{i}"));
                run.gossip.tick(&run.cs, &mut net);
                let send_at = run.cs.clock_now().unix_nanos() - self.nodes[i].skew_ns;
                self.dispatch(i, send_at, net.out);
                self.sched.after(GOSSIP_TICK_NS, Ev::GossipTick(i, boot));
            }
            Ev::Crash(i) => {
                self.trace.record(at, format_args!("crash n{i}"));
                self.nodes[i].down += 1;
                self.nodes[i].running = None;
            }
            Ev::Restart(i) => {
                // Overlapping crashes: up again when the last one ends.
                self.nodes[i].down = self.nodes[i].down.saturating_sub(1);
                if self.nodes[i].down == 0 && self.nodes[i].running.is_none() {
                    self.trace.record(at, format_args!("restart n{i}"));
                    self.restarts += 1;
                    self.boot(i)?;
                }
            }
        }
        Ok(())
    }

    fn peers_of(&self, i: usize) -> Vec<String> {
        (0..self.nodes.len())
            .filter(|j| *j != i)
            .map(|j| format!("n{j}"))
            .collect()
    }

    fn boot(&mut self, i: usize) -> Result<(), Violation> {
        self.nodes[i].boots += 1;
        let node = &self.nodes[i];
        let bs = setup(BlockStore::new(node.disks.block_db.clone()), "block store")?;
        let ss = StateStore::new(node.disks.state_db.clone());
        let state = setup(ss.load_from_db_or_genesis(&self.genesis), "state")?;
        let app = SimApp {
            disk: node.disks.app.clone(),
            pending: None,
            fork_at: match self.plan.sabotage {
                Some(Sabotage::AppHashFork { node, height }) if node == i => Some(height),
                _ => None,
            },
        };
        let height = locked(&node.disks.app).height;
        let pool = Arc::new(mempool::TxPool::new(
            mempool::MempoolConfig::celestia_app(),
            Arc::new(AcceptAll),
            height,
        ));
        let mut exec = BlockExecutor::new(
            ss.clone(),
            bs.clone(),
            Box::new(app),
            pool.clone(),
            Box::new(MemEvidencePool::new(ss.clone(), bs.clone())),
        );
        let now = *locked(&self.global);
        let mut hs = Handshaker::new(ss, state, bs, &self.genesis, now);
        let state = hs
            .handshake(&mut exec)
            .map_err(|e| Violation::new("recovery", format!("n{i} handshake: {e}")))?;
        let wal = MemWal::open(node.disks.wal.clone(), now)
            .map_err(|e| Violation::new("recovery", format!("n{i} WAL open: {e:?}")))?;
        let pv = setup(
            FilePv::load(&node.disks.key_path, &node.disks.state_path),
            "privval load",
        )?;
        let clock = SimClock {
            global: self.global.clone(),
            skew_ns: node.skew_ns,
            busy: Time::ZERO,
        };
        let mut cs = ConsensusState::new(
            ConsensusConfig::default(),
            state,
            exec,
            Box::new(wal),
            Box::new(clock),
            Some(Box::new(pv)),
        )
        .map_err(|e| Violation::new("recovery", format!("n{i} new: {e}")))?;
        cs.start()
            .map_err(|e| Violation::new("recovery", format!("n{i} start: {e}")))?;
        self.nodes[i].running = Some(Running {
            cs,
            pool,
            gossip: Gossip::new(),
            timer: None,
        });
        self.after(i)?;
        self.sched
            .after(50 * MS, Ev::GossipTick(i, self.nodes[i].boots));
        Ok(())
    }

    /// Handles what node `i` produced: checks invariants, broadcasts its
    /// messages and schedules its next timeout.
    fn after(&mut self, i: usize) -> Result<(), Violation> {
        let skew = self.nodes[i].skew_ns;
        let peers = self.peers_of(i);
        let Some(run) = self.nodes[i].running.as_mut() else {
            return Ok(());
        };
        if let Some(f) = run.cs.failure() {
            return fail("consensus-failure", format!("n{i}: {f}"));
        }
        let events = run.cs.take_events();
        for ev in &events {
            if let Event::NewBlock { height, .. } = ev {
                // Each node submits a transaction per height it commits.
                let _ = run.pool.check_tx(
                    format!("tx-n{i}-{height}").as_bytes(),
                    mempool::TxInfo::default(),
                );
            }
        }
        let send_at = run.cs.clock_now().unix_nanos() - skew;
        let mut net = SimNet {
            peers,
            out: Vec::new(),
        };
        run.gossip.on_events(&events, &mut net);
        let deadline = run.cs.next_timeout();
        let new_timer = deadline.is_some() && deadline != run.timer;
        if new_timer {
            run.timer = deadline;
        }
        self.max_round = self.max_round.max(run.cs.round_state().round);
        self.check_events(i, &events)?;
        for m in self.equivocate(i, &events)? {
            for p in &net.peers {
                net.out.push((p.clone(), m.clone()));
            }
        }
        if let Some(d) = deadline.filter(|_| new_timer) {
            self.sched
                .at(d.unix_nanos() - skew, Ev::Timer(i, self.nodes[i].boots));
        }
        self.dispatch(i, send_at, net.out);
        Ok(())
    }

    fn check_events(&mut self, i: usize, events: &[Event]) -> Result<(), Violation> {
        let honest = !self.plan.byzantine.contains(&i);
        let now = self.sched.now();
        for ev in events {
            match ev {
                Event::Broadcast(ConsensusMessage::Vote(v)) if honest => {
                    self.signed
                        .entry((v.validator_address.clone(), v.height, v.round, v.vote_type))
                        .or_default()
                        .insert(v.block_id.key());
                }
                Event::Broadcast(ConsensusMessage::Proposal(p)) if honest => {
                    let addr = setup(pub_key(&self.nodes[i].seed), "key")?.address();
                    self.signed
                        .entry((addr, p.height, p.round, ctypes::vote::PROPOSAL_TYPE))
                        .or_default()
                        .insert(p.block_id.key());
                }
                Event::NewRoundStep {
                    height,
                    round,
                    step,
                    ..
                } => {
                    self.trace
                        .record(now, format_args!("n{i} enters {height}/{round}/{step:?}"));
                }
                Event::NewBlock {
                    height,
                    block_id,
                    app_hash,
                } => {
                    self.trace.record(
                        now,
                        format_args!(
                            "n{i} commit {height} {} app {}",
                            hex::encode(block_id.hash.get(..4).unwrap_or_default()),
                            hex::encode(app_hash.get(..4).unwrap_or_default())
                        ),
                    );
                    match self.commits.get(height) {
                        None => {
                            self.commits
                                .insert(*height, (block_id.clone(), app_hash.clone(), i));
                        }
                        Some((b, _, j)) if b != block_id => {
                            return fail(
                                "safety",
                                format!(
                                    "n{i} and n{j} committed different blocks at height {height}"
                                ),
                            );
                        }
                        Some((_, a, j)) if a != app_hash => {
                            return fail(
                                "safety",
                                format!(
                                    "n{i} and n{j} reached different app hashes at height {height}: {} / {}",
                                    hex::encode(app_hash),
                                    hex::encode(a)
                                ),
                            );
                        }
                        Some(_) => {}
                    }
                }
                _ => {}
            }
        }
        for ((addr, h, r, t), ids) in &self.signed {
            if ids.len() > 1 {
                return fail(
                    "double-sign",
                    format!(
                        "validator {} signed {} different blocks at {h}/{r} type {t}",
                        hex::encode_upper(addr),
                        ids.len()
                    ),
                );
            }
        }
        Ok(())
    }

    /// A byzantine node follows every own prevote with a conflicting one,
    /// signed with its key directly (bypassing the privval's checks).
    fn equivocate(&self, i: usize, events: &[Event]) -> Result<Vec<ConsensusMessage>, Violation> {
        if !self.plan.byzantine.contains(&i) {
            return Ok(Vec::new());
        }
        let pk = crypto::ed25519::private_key_from_seed(&self.nodes[i].seed);
        let mut out = Vec::new();
        for ev in events {
            let Event::Broadcast(ConsensusMessage::Vote(v)) = ev else {
                continue;
            };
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
            let sb = setup(
                ctypes::canonical::vote_sign_bytes(&self.genesis.chain_id, &v2.to_proto()),
                "sign bytes",
            )?;
            v2.signature = setup(crypto::ed25519::sign(&pk, &sb), "sign")?.to_vec();
            out.push(ConsensusMessage::Vote(v2));
        }
        Ok(out)
    }

    fn dispatch(&mut self, from: usize, at: i128, out: Vec<(String, ConsensusMessage)>) {
        let t_ms = u64::try_from((at - START_NS).max(0) / MS).unwrap_or(0);
        for (peer, msg) in out {
            let Some(to) = peer.strip_prefix('n').and_then(|s| s.parse::<usize>().ok()) else {
                continue;
            };
            let delays =
                self.plan
                    .net
                    .route(&self.plan.partitions, from, to, t_ms, &mut self.net_rng);
            if delays.is_empty() {
                continue;
            }
            let bytes = msg.encode();
            for d in delays {
                self.sched.at(
                    at + d,
                    Ev::Deliver {
                        to,
                        from,
                        bytes: bytes.clone(),
                    },
                );
            }
        }
    }
}

/// Events kept in full for a failure report: `DST_TRACE_TAIL`, or 40.
fn trace_tail() -> usize {
    std::env::var("DST_TRACE_TAIL")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(40)
}
