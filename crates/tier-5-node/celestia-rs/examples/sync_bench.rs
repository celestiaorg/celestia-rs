//! Block sync benchmark: a node block-syncs a fixed window of real mainnet
//! blocks over p2p, through the whole sync path of `celestia-rs start`
//! (TCP and SecretConnection, the block sync pool and reactor, look-ahead
//! verification, the block writer, execution, commit and pruning), and
//! reports ms per block with the time of every phase.
//!
//! [`replay_bench`](replay_bench.rs) times execution alone. This one adds
//! what a syncing node does around it, so a cost outside execution (block
//! download, verification, saving) shows up here.
//!
//! ```sh
//! cargo run --release -p celestia-rs --example sync_bench -- \
//!   --home BASE --source-home SOURCE --blocks 2000 \
//!   [--slow-sources 0 --slow-rate-mib 12] [--iavl-cache 4000000] \
//!   [--db-cache-mib 512] [--min-retain-blocks 0] [--port 26700] \
//!   [--peer ID@HOST:PORT] [--in-place false] [--report-every 500]
//! ```
//!
//! - `--home BASE`: a stopped node home whose state and block store are at
//!   height `H`. It is copied next to itself first (unless `--in-place
//!   true`), and the copy syncs `--blocks N` blocks, `H+1..=H+N`.
//! - `--source-home SOURCE`: a stopped node home whose block store holds
//!   `H+1..=H+N+1`. It is served in this process by a block sync reactor
//!   behind its own p2p switch on `127.0.0.1:--port`, with no send limit
//!   and a 1 ms flush (like the `conformance/blockstore-rpc` archive peer).
//!   `--slow-sources K` adds K more servers of the same store, each limited
//!   to `--slow-rate-mib` MiB/s, like remote public peers.
//! - `--peer ID@HOST:PORT` (repeatable) syncs from running peers instead.
//!
//! `scripts/sync-bench/prepare.sh` makes BASE and SOURCE from a snapshot;
//! `docs/benchmarks/sync-bench.md` has the method.
//!
//! The run must end with `app_hash_mismatches: 0`: block sync checks each
//! block's app hash against the next header, and the last state against
//! the source's header `H+N+1`. `responses_digest` chains the SHA-256 of
//! every FinalizeBlock response (as `replay_bench` does), so two builds
//! that compute the same results print the same digest.
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "benchmark output on stdout and stderr is the point of this example"
)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail, ensure};
use blocksync::SyncTimings;
use celestia_rs::{net, node, sync};
use nodestore::{BlockExecutor, BlockStore, Handshaker, State, StateStore};
use p2p::{
    ChannelDescriptor, Envelope, MConnConfig, NodeInfo, NodeInfoOther, NodeKey, ProtocolVersion,
    Switch, SwitchConfig,
};
use prost::Message as _;

/// mimalloc (default feature `mimalloc`), as in `replay_bench`.
#[cfg(all(feature = "mimalloc", not(feature = "jemalloc")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// jemalloc (feature `jemalloc`, which wins over `mimalloc`).
#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

/// A block that makes no progress for this long ends the run: a block
/// that fails validation bans its peer, and with one source the pool then
/// waits forever.
const STALL: Duration = Duration::from_secs(120);

struct Args {
    home: PathBuf,
    source_home: Option<PathBuf>,
    peers: Vec<String>,
    blocks: i64,
    slow_sources: usize,
    slow_rate_mib: i64,
    port: u16,
    iavl_cache: usize,
    db_cache_mib: usize,
    min_retain_blocks: u64,
    in_place: bool,
    report_every: i64,
}

fn args() -> anyhow::Result<Args> {
    let mut a = Args {
        home: PathBuf::new(),
        source_home: None,
        peers: Vec::new(),
        blocks: 2000,
        slow_sources: 0,
        slow_rate_mib: 12,
        port: 26700,
        // `celestia-rs start` on a home from `init`.
        iavl_cache: multistore::DEFAULT_NODE_CACHE_SIZE,
        db_cache_mib: 512,
        min_retain_blocks: 0,
        in_place: false,
        report_every: 500,
    };
    let mut it = std::env::args().skip(1);
    while let Some(k) = it.next() {
        let v = it.next().with_context(|| format!("{k} needs a value"))?;
        match k.as_str() {
            "--home" => a.home = v.into(),
            "--source-home" => a.source_home = Some(v.into()),
            "--peer" => a.peers.push(v),
            "--blocks" => a.blocks = v.parse()?,
            "--slow-sources" => a.slow_sources = v.parse()?,
            "--slow-rate-mib" => a.slow_rate_mib = v.parse()?,
            "--port" => a.port = v.parse()?,
            "--iavl-cache" => a.iavl_cache = v.parse()?,
            "--db-cache-mib" => a.db_cache_mib = v.parse()?,
            "--min-retain-blocks" => a.min_retain_blocks = v.parse()?,
            "--in-place" => a.in_place = v.parse()?,
            "--report-every" => a.report_every = v.parse()?,
            _ => bail!("unknown argument {k}"),
        }
    }
    ensure!(!a.home.as_os_str().is_empty(), "--home is required");
    ensure!(a.blocks > 0, "--blocks must be positive");
    ensure!(
        a.source_home.is_some() == a.peers.is_empty(),
        "give either --source-home or --peer"
    );
    ensure!(
        a.slow_sources == 0 || a.source_home.is_some(),
        "--slow-sources needs --source-home"
    );
    Ok(a)
}

/// Advertises the block propagation and CAT mempool channels, which a
/// node requires of its peers (`celestia_peer_filter`), and drops what
/// arrives on them.
struct Stub;

impl p2p::Reactor for Stub {
    fn name(&self) -> String {
        "STUB".into()
    }
    fn channels(&self) -> Vec<ChannelDescriptor> {
        [0x50, 0x31, 0x32]
            .into_iter()
            .map(|id| ChannelDescriptor::new(id, 1))
            .collect()
    }
    fn receive(&self, _: Envelope) -> Result<(), String> {
        Ok(())
    }
}

/// The in-process block sources: switches serving one block store.
struct Sources {
    switches: Vec<Switch>,
    store: BlockStore,
    peers: Vec<String>,
}

impl Sources {
    /// Serves `home`'s block store on `127.0.0.1:port` (no send limit)
    /// and on the next `slow` ports (`slow_rate` bytes/s each).
    fn start(
        rt: &tokio::runtime::Runtime,
        home: &Path,
        port: u16,
        slow: usize,
        slow_rate: i64,
    ) -> anyhow::Result<Self> {
        let (bs, ss) = node::open_stores(home)?;
        let state = ss
            .load()
            .map_err(|e| anyhow!("source state: {e}"))?
            .context("the source home has no state")?;
        let mut switches = Vec::new();
        let mut peers = Vec::new();
        for i in 0..=slow {
            let port = port + u16::try_from(i)?;
            let (name, rate) = if i == 0 {
                ("source-fast".to_owned(), 0)
            } else {
                (format!("source-slow-{i}"), slow_rate)
            };
            let sw = serve(rt, &state, &bs, &ss, &name, port, rate)?;
            peers.push(format!("{}@127.0.0.1:{port}", sw.node_id()));
            switches.push(sw);
        }
        Ok(Self {
            switches,
            store: bs,
            peers,
        })
    }

    fn stop(&self) {
        for sw in &self.switches {
            sw.stop();
        }
    }
}

/// One block sync server: a switch with a block sync reactor over `bs`.
fn serve(
    rt: &tokio::runtime::Runtime,
    state: &State,
    bs: &BlockStore,
    ss: &StateStore,
    moniker: &str,
    port: u16,
    send_rate: i64,
) -> anyhow::Result<Switch> {
    let reactor = blocksync::Reactor::new(
        state,
        bs.clone(),
        ss.clone(),
        0,
        blocksync::ReactorOptions::default(),
    )
    .map_err(|e| anyhow!("source reactor: {e}"))?;
    let laddr = format!("tcp://127.0.0.1:{port}");
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: p2p::node_info::P2P_PROTOCOL,
            block: p2p::node_info::BLOCK_PROTOCOL,
            app: state.consensus_params.version.app,
        },
        network: state.chain_id.clone(),
        version: celestia_rs::version::node_version(),
        moniker: moniker.to_owned(),
        listen_addr: laddr.clone(),
        other: NodeInfoOther {
            tx_index: "off".into(),
            rpc_address: String::new(),
        },
        ..NodeInfo::default()
    };
    let cfg = SwitchConfig {
        listen_address: Some(laddr),
        allow_duplicate_ip: true,
        mconn: MConnConfig {
            send_rate,
            recv_rate: 0,
            flush_throttle: Duration::from_millis(1),
            ..MConnConfig::default()
        },
        ..SwitchConfig::default()
    };
    let sw = Switch::new(cfg, NodeKey::generate(), info).map_err(|e| anyhow!("{e}"))?;
    sw.add_reactor(Arc::new(reactor))
        .map_err(|e| anyhow!("{e}"))?;
    sw.add_reactor(Arc::new(Stub)).map_err(|e| anyhow!("{e}"))?;
    rt.block_on(sw.start()).map_err(|e| anyhow!("{e}"))?;
    Ok(sw)
}

/// The synced node: what `celestia-rs start` opens before block sync.
struct Sink {
    app: Arc<Mutex<app::App>>,
    exec: BlockExecutor,
    state: State,
    switch: Switch,
    reactor: Arc<blocksync::Reactor>,
    state_store: StateStore,
    block_store: BlockStore,
}

fn open_sink(
    rt: &tokio::runtime::Runtime,
    home: &Path,
    a: &Args,
    peers: Vec<String>,
) -> anyhow::Result<Sink> {
    let genesis = node::load_genesis(home)?;
    let mut opts = app::AppOptions {
        chain_id: Some(genesis.chain_id.clone()),
        genesis_app_version: Some(genesis.consensus_params.version.app),
        ..app::AppOptions::default()
    };
    opts.node.home = Some(home.to_path_buf());
    opts.node.min_retain_blocks = a.min_retain_blocks;
    opts.store.node_cache_size = a.iavl_cache;
    opts.db.cache_size = a.db_cache_mib << 20;
    let app = app::App::open_with(home, opts).map_err(|e| anyhow!("open app: {}", e.log))?;
    let (bs, mut ss) = node::open_stores(home)?;
    // config.toml `storage.discard_abci_responses` (template: true).
    ss.discard_abci_responses = true;
    let state = ss.load_from_db_or_genesis(&genesis)?;
    let evpool = sync::open_evidence_pool(home, &ss, &bs, &state)?;
    let app = Arc::new(Mutex::new(app));
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(node::AppAdapter(app.clone())),
        Arc::new(nodestore::NopMempool),
        evpool.executor_handle(),
    );
    let state = Handshaker::new(
        ss.clone(),
        state,
        bs.clone(),
        &genesis,
        consensus::ticker::system_now(),
    )
    .handshake(&mut exec)
    .map_err(|e| anyhow!("handshake: {e}"))?;
    let p2p = net::P2pOptions {
        laddr: format!("127.0.0.1:{}", a.port.saturating_sub(1)),
        persistent_peers: peers,
        moniker: "sync-bench".into(),
        allow_duplicate_ip: true,
        ..net::P2pOptions::default()
    };
    let sw = net::new_switch(
        home,
        &genesis.chain_id,
        &p2p,
        state.consensus_params.version.app,
    )?;
    let reactors = sync::add_sync_reactors(&sw, home, &state, &bs, &ss, &evpool, &app, None)?;
    net::start_switch(rt.handle(), &sw)?;
    Ok(Sink {
        app,
        exec,
        state,
        switch: sw,
        reactor: reactors.blocksync,
        state_store: ss,
        block_store: bs,
    })
}

/// What the run measured, filled in as blocks are applied.
#[derive(Default)]
struct Progress {
    first_at: Option<Instant>,
    last_at: Option<Instant>,
    /// Sync phase times when the first block was applied.
    first_timings: SyncTimings,
    blocks: i64,
    txs: usize,
    bytes: i64,
    digest: [u8; 32],
    error: Option<String>,
}

/// Sync phase times per block over `t.blocks` blocks of `wall`.
#[expect(
    clippy::cast_precision_loss,
    reason = "example code: timings are only printed"
)]
fn phases(t: &SyncTimings, wall: Duration) -> String {
    let n = t.blocks.max(1) as f64;
    let ms = |d: Duration| d.as_secs_f64() * 1e3 / n;
    format!(
        "wall {:.2}, wait {:.2}, block_id {:.2}, verify_commit {:.2}, validate {:.2}, \
         verify_data {:.2}, save {:.2}, apply {:.2}; beside: lookahead {:.2}, save_async {:.2} \
         (ms/block)",
        ms(wall),
        ms(wall.saturating_sub(t.total())),
        ms(t.block_id),
        ms(t.verify_commit),
        ms(t.validate),
        ms(t.verify_data),
        ms(t.save),
        ms(t.apply),
        ms(t.lookahead),
        ms(t.save_async),
    )
}

fn copy_dir(from: &Path, to: &Path) -> anyhow::Result<()> {
    let status = std::process::Command::new("cp")
        .arg("-a")
        .arg(from)
        .arg(to)
        .status()?;
    ensure!(
        status.success(),
        "cp -a {} {}",
        from.display(),
        to.display()
    );
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    reason = "example code: timings are only printed"
)]
fn print_apply_steps(apply: &nodestore::ApplyTimings, commit: &multistore::CommitTimings) {
    let per = |d: Duration, n: u64| d.as_secs_f64() * 1e3 / n.max(1) as f64;
    println!(
        "apply total: {:.3} ms/block",
        per(apply.total, apply.blocks)
    );
    for (name, d) in apply.steps() {
        println!("apply step {name}: {:.3} ms/block", per(d, apply.blocks));
    }
    for (name, d) in [
        ("persist", commit.persist),
        ("write", commit.write),
        ("prune", commit.prune),
    ] {
        println!("commit step {name}: {:.3} ms/block", per(d, commit.commits));
    }
}

#[expect(
    clippy::too_many_lines,
    clippy::cast_precision_loss,
    reason = "example code: main keeps the sync run and its report together"
)]
fn main() -> anyhow::Result<()> {
    let a = args()?;
    if let Ok(level) = std::env::var("SYNC_BENCH_LOG") {
        celestia_rs::ops::init_logging(&level, "plain");
    }
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    // The sources get their own runtime, as a peer would be another
    // process: they do not take the synced node's worker threads.
    let source_rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(4)
        .thread_name("source")
        .enable_all()
        .build()?;
    // Holds the copied home until the run ends.
    let tmp;
    let home = if a.in_place {
        a.home.clone()
    } else {
        tmp = tempfile::tempdir_in(a.home.parent().unwrap_or(Path::new(".")))?;
        let home = tmp.path().join("home");
        let t = Instant::now();
        copy_dir(&a.home, &home)?;
        println!("copy_home_secs: {:.1}", t.elapsed().as_secs_f64());
        home
    };
    let sources = a
        .source_home
        .as_deref()
        .map(|h| Sources::start(&source_rt, h, a.port, a.slow_sources, a.slow_rate_mib << 20))
        .transpose()?;
    let peers = sources
        .as_ref()
        .map_or_else(|| a.peers.clone(), |s| s.peers.clone());
    let Sink {
        app,
        mut exec,
        state,
        switch,
        reactor,
        state_store,
        block_store,
    } = open_sink(&rt, &home, &a, peers)?;
    let first = state.last_block_height + 1;
    let last = state.last_block_height + a.blocks;
    // With in-process sources the bench checks the app hash after `last`
    // against the source's header `last + 1`. With `--peer` there is no
    // such header, so it syncs one more block: block sync checks that
    // block's header app hash against our state after `last`. The extra
    // block is not timed or counted.
    let target = if sources.is_some() { last } else { last + 1 };
    if let Some(s) = &sources {
        ensure!(
            s.store.height() > last,
            "the source holds blocks up to {}, the run needs {}",
            s.store.height(),
            last + 1
        );
    }
    println!("first_height: {first}");
    println!(
        "config: iavl_cache {} nodes, db_cache {} MiB, min_retain_blocks {}, \
         sources: {} (1 unlimited + {} at {} MiB/s)",
        a.iavl_cache,
        a.db_cache_mib,
        a.min_retain_blocks,
        if sources.is_some() {
            "in-process"
        } else {
            "--peer"
        },
        a.slow_sources,
        a.slow_rate_mib,
    );

    let started = Instant::now();
    let mut p = Progress::default();
    let mut height = state.last_block_height;
    let mut progress_at = Instant::now();
    let mut window = (Instant::now(), SyncTimings::default());
    let mut stop = |s: &State| {
        let now = Instant::now();
        if s.last_block_height != height && s.last_block_height > last {
            // The extra `--peer` block: its header checked block `last`.
            height = s.last_block_height;
        } else if s.last_block_height != height {
            // The loop asks after every applied block: one block per call.
            height = s.last_block_height;
            progress_at = now;
            if p.first_at.is_none() {
                p.first_at = Some(now);
                p.first_timings = reactor.timings();
                window = (now, p.first_timings);
            }
            p.last_at = Some(now);
            p.blocks += 1;
            match (
                state_store.load_last_finalize_block_response(height),
                block_store.load_block_meta(height),
            ) {
                (Ok(resp), Ok(Some(meta))) => {
                    let mut buf = p.digest.to_vec();
                    buf.extend_from_slice(&resp.encode_to_vec());
                    p.digest = hash::sha256(&buf);
                    p.txs += usize::try_from(meta.num_txs).unwrap_or(0);
                    p.bytes += meta.block_size;
                }
                (Err(e), _) => p.error = Some(format!("response {height}: {e}")),
                (_, Err(e)) => p.error = Some(format!("block meta {height}: {e}")),
                (_, Ok(None)) => p.error = Some(format!("no block meta at {height}")),
            }
            if a.report_every > 0 && p.blocks % a.report_every == 0 {
                let t = reactor.timings();
                eprintln!(
                    "height {height}: {}",
                    phases(&t.since(&window.1), now - window.0)
                );
                window = (now, t);
            }
        } else if now - progress_at > STALL {
            p.error = Some(format!(
                "no block applied for {STALL:?} after height {height}"
            ));
        }
        p.error.is_some() || s.last_block_height >= target
    };
    let out = reactor
        .run_sync(state, &mut exec, false, false, &mut stop)
        .map_err(|e| anyhow!("block sync: {e}"));
    let wall = started.elapsed();
    let recv: Vec<(String, u64)> = switch
        .peers()
        .iter()
        .map(|peer| {
            (
                peer.node_info().moniker.clone(),
                peer.status().recv_monitor.bytes,
            )
        })
        .collect();
    switch.stop();
    if let Some(s) = &sources {
        s.stop();
    }
    if let Some(e) = p.error {
        bail!("{e}");
    }
    let out = out?;
    let state = out.state;
    ensure!(
        state.last_block_height == target,
        "stopped at {}, wanted {target}",
        state.last_block_height
    );
    if let Some(s) = &sources {
        let next = s
            .store
            .load_block_meta(last + 1)
            .map_err(|e| anyhow!("{e}"))?
            .context("source has no next header")?;
        ensure!(
            state.app_hash == next.header.app_hash,
            "app hash after block {last}: ours {}, network {}",
            hex::encode_upper(&state.app_hash),
            hex::encode_upper(&next.header.app_hash)
        );
    }

    let (first_at, last_at) = (
        p.first_at.context("no block applied")?,
        p.last_at.context("no block applied")?,
    );
    let steady = last_at - first_at;
    let all = reactor.timings();
    let after_first = all.since(&p.first_timings);
    let n = p.blocks as f64;
    println!("blocks: {}", p.blocks);
    println!("txs: {}", p.txs);
    println!(
        "block_mib_per_block: {:.3}",
        p.bytes as f64 / n / 1_048_576.0
    );
    println!("wall_secs: {:.1}", wall.as_secs_f64());
    println!("startup_secs: {:.1}", (first_at - started).as_secs_f64());
    // Blocks 2..=N: from the first applied block to the last.
    println!(
        "ms_per_block: {:.2}",
        steady.as_secs_f64() * 1e3 / (n - 1.0).max(1.0)
    );
    println!(
        "blocks_per_s: {:.2}",
        (n - 1.0).max(1.0) / steady.as_secs_f64().max(1e-9)
    );
    println!("phases: {}", phases(&after_first, steady));
    println!(
        "lookahead: {} of {} blocks prepared ahead, {} commits verified ahead",
        all.prepared, all.blocks, all.commits_ahead
    );
    let total: u64 = recv.iter().map(|(_, b)| b).sum();
    for (name, bytes) in &recv {
        println!(
            "peer {name}: received {:.1} MiB ({:.1}%)",
            *bytes as f64 / 1_048_576.0,
            100.0 * *bytes as f64 / total.max(1) as f64
        );
    }
    let commit = app
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .multistore()
        .root()
        .commit_timings();
    print_apply_steps(&exec.apply_timings(), &commit);
    println!("app_hash_mismatches: 0");
    println!("responses_digest: {}", hex::encode(p.digest));
    Ok(())
}
