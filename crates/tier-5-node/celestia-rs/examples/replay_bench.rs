//! Replay benchmark: executes cached Celestia mainnet blocks through the
//! node's block executor (the same path block sync uses after its checks)
//! and reports ms per block. Every app hash must match the network's (the
//! next header's `app_hash`), so an optimization that changes state fails
//! the run.
//!
//! The blocks and genesis come from the cache of the gated
//! `blocksync_mainnet_genesis` test (`CELESTIA_MAINNET_CACHE`, default
//! `target/tmp/mainnet-cache`; run that test once with
//! `CELESTIA_BLOCKSYNC_HEIGHT=<n>` to fill it).
//!
//! ```sh
//! cargo run --release -p celestia-rs --example replay_bench -- \
//!   [--blocks 1000] [--base target/tmp/replay-base] [--cache DIR] \
//!   [--iavl-cache 4000000] [--db-cache-mib 512] [--pruning-interval 1] \
//!   [--pruning-keep-recent 100] \
//!   [--value-cache 200000 [--value-cache-verify true]] \
//!   [--discard-abci-responses true] [--blocks-jsonl a.jsonl.gz,b.jsonl] \
//!   [--background-pruning true] [--prune-in-place false] \
//!   [--home DIR [--in-place true]] [--blocks-home DIR] [--save-blocks false] \
//!   [--min-retain-blocks 0] [--per-block-csv blocks.csv]
//! ```
//!
//! `--base` holds a home after InitChain (created on first use), so later
//! runs copy it and skip the genesis import. Profile with
//! `perf record -g -- target/release/examples/replay_bench ...`.
//!
//! Large state: `--home` starts from an existing node home at any height
//! `H` (for example a node stopped with `start --halt-height H+1`) and
//! replays `--blocks` blocks from `H + 1`. The home is copied first (next
//! to it), unless `--in-place true`, which advances it and makes the run
//! unrepeatable; in place, `--save-blocks true` is required (the block
//! store advances with the state) and nothing is pruned (the home may be
//! an archive) unless `--prune-in-place true`. Blocks come from `--blocks-jsonl`, then from the block
//! store of `--blocks-home` (a stopped node home past `H + blocks`), then
//! from the `.pb` cache. `--save-blocks true` also stores each block with
//! its seen commit (the next block's last commit) before executing it, as
//! block sync does; this makes the home usable as a `--blocks-home`.
//!
//! `--min-retain-blocks N` is app.toml `min-retain-blocks`: with `N > 0`
//! (and `--save-blocks true`) every block also prunes the block and state
//! stores below `height - N`, as a pruned node does. The run ends with the
//! time per step of applying a block (`apply step`, `commit step`).
//!
//! `--per-block-csv FILE` writes one row per block ([`BlockRow::HEADER`]):
//! its size and tx count next to its time and node-cache work, to see
//! which blocks (and so which workloads) are slow.
#![expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "benchmark output on stdout and stderr is the point of this example"
)]

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail, ensure};
use celestia_rs::{node, sync};
use ctypes::proto::abci;
use ctypes::{BLOCK_PART_SIZE_BYTES, Block, BlockId};
use nodestore::{BlockExecutor, Handshaker, State};
use prost::Message as _;

/// mimalloc (default feature `mimalloc`; its `malloc` also serves
/// RocksDB's C++ allocations). With feature `jemalloc` too (e.g.
/// `--features memstats` or `--all-features`), jemalloc is used instead:
/// nothing then refers to mimalloc, so it is not linked at all (do not add
/// a `use mimalloc as _`: it would link both, and both define `malloc`).
#[cfg(all(feature = "mimalloc", not(feature = "jemalloc")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

/// jemalloc (feature `jemalloc`, which wins over `mimalloc`; with
/// `memstats` also its statistics and heap profiler, see
/// `celestia_rs::memstats`).
#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[expect(
    clippy::struct_excessive_bools,
    reason = "independent command-line switches"
)]
struct Args {
    blocks: i64,
    base: PathBuf,
    cache: PathBuf,
    iavl_cache: usize,
    value_cache: usize,
    value_cache_verify: bool,
    db_cache_mib: usize,
    pruning_interval: u64,
    pruning_keep_recent: Option<u64>,
    discard_abci_responses: bool,
    blocks_jsonl: Vec<PathBuf>,
    background_pruning: bool,
    home: Option<PathBuf>,
    in_place: bool,
    prune_in_place: bool,
    blocks_home: Option<PathBuf>,
    save_blocks: bool,
    min_retain_blocks: u64,
    per_block_csv: Option<PathBuf>,
}

fn args() -> anyhow::Result<Args> {
    parse(std::env::args().skip(1))
}

fn parse(mut it: impl Iterator<Item = String>) -> anyhow::Result<Args> {
    let target = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../../target/tmp");
    let mut a = Args {
        blocks: 1000,
        base: target.join("replay-base"),
        cache: std::env::var_os("CELESTIA_MAINNET_CACHE")
            .map_or_else(|| target.join("mainnet-cache"), PathBuf::from),
        // What `celestia-rs start` runs on a home from `init`: app.toml
        // `iavl-cache-size` (template 4,000,000) and `--db-cache-mib`. A
        // node with another app.toml value (a home made before that
        // default or migrated from Go: 781,250) needs `--iavl-cache`.
        iavl_cache: multistore::DEFAULT_NODE_CACHE_SIZE,
        // `celestia-rs start --value-cache-size`.
        value_cache: multistore::DEFAULT_VALUE_CACHE_SIZE,
        value_cache_verify: false,
        db_cache_mib: 512,
        pruning_interval: 1,
        // The app's (100). app.toml `pruning = "default"` is Go's 362,880.
        pruning_keep_recent: None,
        // config.toml `storage.discard_abci_responses` (template: true).
        discard_abci_responses: true,
        blocks_jsonl: Vec::new(),
        // `celestia-rs start` prunes in the background.
        background_pruning: true,
        home: None,
        in_place: false,
        prune_in_place: false,
        blocks_home: None,
        save_blocks: false,
        // app.toml `min-retain-blocks` (template: 0, no block pruning).
        min_retain_blocks: 0,
        per_block_csv: None,
    };
    while let Some(k) = it.next() {
        let v = it.next().with_context(|| format!("{k} needs a value"))?;
        match k.as_str() {
            "--blocks" => a.blocks = v.parse()?,
            "--base" => a.base = v.into(),
            "--cache" => a.cache = v.into(),
            "--iavl-cache" => a.iavl_cache = v.parse()?,
            "--value-cache" => a.value_cache = v.parse()?,
            "--value-cache-verify" => a.value_cache_verify = v.parse()?,
            "--db-cache-mib" => a.db_cache_mib = v.parse()?,
            "--pruning-interval" => a.pruning_interval = v.parse()?,
            "--pruning-keep-recent" => a.pruning_keep_recent = Some(v.parse()?),
            "--discard-abci-responses" => a.discard_abci_responses = v.parse()?,
            "--background-pruning" => a.background_pruning = v.parse()?,
            "--blocks-jsonl" => a.blocks_jsonl.extend(v.split(',').map(PathBuf::from)),
            "--home" => a.home = Some(v.into()),
            "--in-place" => a.in_place = v.parse()?,
            "--prune-in-place" => a.prune_in_place = v.parse()?,
            "--blocks-home" => a.blocks_home = Some(v.into()),
            "--save-blocks" => a.save_blocks = v.parse()?,
            "--min-retain-blocks" => a.min_retain_blocks = v.parse()?,
            "--per-block-csv" => a.per_block_csv = Some(v.into()),
            _ => bail!("unknown argument {k}"),
        }
    }
    check_pruning(a.min_retain_blocks, a.save_blocks)?;
    Ok(a)
}

/// Block pruning needs the replayed blocks in the block store: without
/// them every prune fails (and is only logged), so the prune step would
/// time the failure.
fn check_pruning(min_retain_blocks: u64, save_blocks: bool) -> anyhow::Result<()> {
    if min_retain_blocks > 0 && !save_blocks {
        bail!("--min-retain-blocks {min_retain_blocks} needs --save-blocks true");
    }
    Ok(())
}

/// Blocks from `--blocks-jsonl` files (RPC `/block` results, one
/// `{"height", "result"}` object per line, gzipped or not: the format of
/// `conformance/fixtures/mainnet/blocks.jsonl.gz` and of the Go
/// `v1-oracle -blocks` input), then the block store of `--blocks-home`,
/// then the `.pb` cache.
struct Blocks {
    cache: PathBuf,
    json: std::collections::HashMap<i64, Block>,
    store: Option<nodestore::BlockStore>,
}

impl Blocks {
    fn load(cache: PathBuf, files: &[PathBuf], home: Option<&Path>) -> anyhow::Result<Self> {
        use std::io::{BufRead as _, BufReader, Read};
        let mut json = std::collections::HashMap::new();
        for file in files {
            let raw =
                std::fs::File::open(file).with_context(|| format!("open {}", file.display()))?;
            let reader: Box<dyn Read> = if file.extension().is_some_and(|e| e == "gz") {
                Box::new(flate2::read::GzDecoder::new(raw))
            } else {
                Box::new(raw)
            };
            for line in BufReader::new(reader).lines() {
                let row: serde_json::Value = serde_json::from_str(&line?)?;
                let height = row["height"].as_i64().context("row without height")?;
                let block = light::http::block_from_json(&row["result"]["block"])
                    .map_err(|e| anyhow!("block {height} in {}: {e}", file.display()))?;
                json.insert(height, block);
            }
        }
        let store = home
            .map(|h| node::open_stores(h).map(|(bs, _)| bs))
            .transpose()
            .context("open --blocks-home")?;
        Ok(Self { cache, json, store })
    }

    fn get(&self, height: i64) -> anyhow::Result<Block> {
        if let Some(b) = self.json.get(&height) {
            return Ok(b.clone());
        }
        if let Some(store) = &self.store
            && let Some(b) = store
                .load_block(height)
                .map_err(|e| anyhow!("--blocks-home block {height}: {e}"))?
        {
            return Ok(b);
        }
        cached_block(&self.cache, height)
    }
}

fn cached_block(cache: &Path, height: i64) -> anyhow::Result<Block> {
    let path = cache.join("blocks").join(format!("{height}.pb"));
    let bytes = std::fs::read(&path).with_context(|| format!("read {}", path.display()))?;
    Ok(Block::from_proto(&ctypes::proto::types::Block::decode(
        bytes.as_slice(),
    )?)?)
}

/// Time spent in the app's `FinalizeBlock` and `Commit`.
#[derive(Debug, Default, Clone, Copy)]
struct AbciTime {
    finalize: Duration,
    commit: Duration,
}

/// [`node::AppAdapter`] timing `FinalizeBlock` and `Commit`.
struct Timed {
    inner: node::AppAdapter,
    time: Arc<Mutex<AbciTime>>,
}

impl Timed {
    fn add(&self, t: Instant, f: impl FnOnce(&mut AbciTime) -> &mut Duration) {
        let mut time = self
            .time
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        *f(&mut time) += t.elapsed();
    }
}

impl nodestore::AppConn for Timed {
    fn info(&mut self) -> nodestore::Result<abci::ResponseInfo> {
        self.inner.info()
    }
    fn init_chain(
        &mut self,
        req: abci::RequestInitChain,
    ) -> nodestore::Result<abci::ResponseInitChain> {
        self.inner.init_chain(req)
    }
    fn prepare_proposal(
        &mut self,
        req: abci::RequestPrepareProposal,
    ) -> nodestore::Result<abci::ResponsePrepareProposal> {
        self.inner.prepare_proposal(req)
    }
    fn process_proposal(
        &mut self,
        req: abci::RequestProcessProposal,
    ) -> nodestore::Result<abci::ResponseProcessProposal> {
        self.inner.process_proposal(req)
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> nodestore::Result<abci::ResponseFinalizeBlock> {
        let t = Instant::now();
        let r = self.inner.finalize_block(req);
        self.add(t, |a| &mut a.finalize);
        r
    }
    fn commit(&mut self) -> nodestore::Result<abci::ResponseCommit> {
        let t = Instant::now();
        let r = self.inner.commit();
        self.add(t, |a| &mut a.commit);
        r
    }
}

/// Counters read between blocks.
struct Probes {
    abci: Arc<Mutex<AbciTime>>,
    /// The multi-store's commit step timings.
    commit: Box<dyn Fn() -> multistore::CommitTimings>,
    /// IAVL node cache: hits, misses, disk reads, disk bytes, reads made
    /// to resolve a child reference, and of those, records later decoded.
    nodes: Box<dyn Fn() -> [u64; 6]>,
    /// Evicted nodes kept allocated by remembered child links, and their
    /// bytes (end-of-run diagnostics; scans the cache).
    remembered_dead: Box<dyn Fn() -> (usize, usize)>,
    /// IAVL node cache: cached nodes and capacity.
    cache_len: Box<dyn Fn() -> (usize, usize)>,
    /// Latest-value cache: hits and misses (`None`: off).
    values: Box<dyn Fn() -> Option<(u64, u64)>>,
}

impl Probes {
    /// The end-of-run lines the probes feed: apply and commit steps, cache.
    fn print_end(&self, apply: &nodestore::ApplyTimings) {
        print_apply_steps(apply, &(self.commit)());
        self.print_cache();
    }

    /// How full the node cache is: with the process's peak RSS this gives
    /// the memory per cached node.
    fn print_cache(&self) {
        let (len, capacity) = (self.cache_len)();
        println!("node cache: {len} of {capacity} nodes");
        if let Some((hits, misses)) = (self.values)() {
            #[expect(
                clippy::cast_precision_loss,
                reason = "example code: cache hit rates are only printed"
            )]
            let rate = 100.0 * hits as f64 / (hits + misses).max(1) as f64;
            println!("value cache: {hits} hits, {misses} misses ({rate:.1}% hits)");
        }
        let (dead, dead_bytes) = (self.remembered_dead)();
        println!(
            "remembered children: {dead} evicted nodes still allocated ({} KiB)",
            dead_bytes / 1024
        );
    }

    fn sample(&self) -> Sample {
        Sample {
            abci: *self
                .abci
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            nodes: (self.nodes)(),
        }
    }
}

#[derive(Debug, Default, Clone, Copy)]
struct Sample {
    abci: AbciTime,
    nodes: [u64; 6],
}

impl Sample {
    /// What happened between `earlier` and `self`, per block over `n`.
    #[expect(
        clippy::cast_precision_loss,
        reason = "example code: counts and timings are only printed"
    )]
    fn report(&self, earlier: &Self, n: usize) -> String {
        let n = n.max(1) as f64;
        let d = |i: usize| self.nodes[i].saturating_sub(earlier.nodes[i]) as f64;
        let ms = |a: Duration, b: Duration| a.saturating_sub(b).as_secs_f64() * 1e3 / n;
        let lookups = d(0) + d(1);
        format!(
            "finalize {:.1} ms, commit {:.1} ms; node cache hit {:.1}% of {:.0}/block, \
             disk reads {:.0}/block (for child refs {:.0}, later traversed {:.0}), \
             {:.0} KiB/block",
            ms(self.abci.finalize, earlier.abci.finalize),
            ms(self.abci.commit, earlier.abci.commit),
            if lookups > 0.0 {
                100.0 * d(0) / lookups
            } else {
                0.0
            },
            lookups / n,
            d(2) / n,
            d(4) / n,
            d(5) / n,
            d(3) / 1024.0 / n,
        )
    }
}

/// Opens the node at `home` as `celestia-rs start` does (app, stores,
/// evidence pool, handshake: InitChain on a fresh home).
fn open(home: &Path, a: &Args) -> anyhow::Result<(BlockExecutor, State, Probes)> {
    let genesis = node::load_genesis(home)?;
    let mut opts = app::AppOptions {
        chain_id: Some(genesis.chain_id.clone()),
        genesis_app_version: Some(genesis.consensus_params.version.app),
        ..app::AppOptions::default()
    };
    opts.node.home = Some(home.to_path_buf());
    opts.node.min_retain_blocks = a.min_retain_blocks;
    opts.store.node_cache_size = a.iavl_cache;
    opts.store.value_cache_size = a.value_cache;
    opts.store.value_cache_verify = a.value_cache_verify;
    opts.db.cache_size = a.db_cache_mib << 20;
    opts.store.pruning = pruning(a, opts.store.pruning);
    opts.store.background_pruning = a.background_pruning;
    let app = app::App::open_with(home, opts).map_err(|e| anyhow!("open app: {}", e.log))?;
    let (bs, mut ss) = node::open_stores(home)?;
    ss.discard_abci_responses = a.discard_abci_responses;
    let state = ss.load_from_db_or_genesis(&genesis)?;
    let evpool = sync::open_evidence_pool(home, &ss, &bs, &state)?;
    let cache = Arc::clone(app.multistore().root().node_cache());
    let values = app.multistore().root().value_cache().cloned();
    let app = Arc::new(Mutex::new(app));
    let probes = Probes {
        commit: {
            let app = Arc::clone(&app);
            Box::new(move || {
                app.lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .multistore()
                    .root()
                    .commit_timings()
            })
        },
        abci: Arc::default(),
        values: Box::new(move || values.as_ref().map(|v| v.stats())),
        remembered_dead: {
            let cache = Arc::clone(&cache);
            Box::new(move || cache.remembered_dead_nodes())
        },
        cache_len: {
            let cache = Arc::clone(&cache);
            Box::new(move || {
                let s = cache.stats();
                (s.len, s.capacity)
            })
        },
        nodes: Box::new(move || {
            let s = cache.stats();
            [
                s.hits,
                s.misses,
                s.disk_reads,
                s.disk_bytes,
                s.ref_reads,
                s.ref_decodes,
            ]
        }),
    };
    let mut exec = BlockExecutor::new(
        ss.clone(),
        bs.clone(),
        Box::new(Timed {
            inner: node::AppAdapter(app),
            time: Arc::clone(&probes.abci),
        }),
        Arc::new(nodestore::NopMempool),
        evpool.executor_handle(),
    );
    let state = Handshaker::new(ss, state, bs, &genesis, consensus::ticker::system_now())
        .handshake(&mut exec)
        .map_err(|e| anyhow!("handshake: {e}"))?;
    Ok((exec, state, probes))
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

fn percentile(sorted: &[Duration], p: f64) -> f64 {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        clippy::cast_precision_loss,
        reason = "example code: the percentile index is within the sample count"
    )]
    let i = ((sorted.len() as f64 - 1.0) * p).round() as usize;
    sorted.get(i).map_or(0.0, |d| d.as_secs_f64() * 1e3)
}

/// A copy of the `--base` home after InitChain (created on first use).
fn base_copy(a: &Args) -> anyhow::Result<tempfile::TempDir> {
    if !a.base.join("config/genesis.json").exists() {
        let genesis = a.cache.join("genesis.json");
        celestia_rs::networks::verify_genesis(
            &celestia_rs::networks::MAINNET,
            &std::fs::read(&genesis).with_context(|| format!("read {}", genesis.display()))?,
        )?;
        std::fs::create_dir_all(a.base.join("config"))?;
        std::fs::create_dir_all(a.base.join("data"))?;
        std::fs::copy(&genesis, a.base.join("config/genesis.json"))?;
        let t = Instant::now();
        drop(open(&a.base, a)?);
        println!("init_chain_secs: {:.1}", t.elapsed().as_secs_f64());
    }
    let tmp = tempfile::tempdir_in(a.base.parent().unwrap_or(Path::new(".")))?;
    copy_dir(&a.base, &tmp.path().join("home"))?;
    Ok(tmp)
}

/// The run's totals; `app_hash_mismatches: 0` (a mismatch stops the run).
fn summary(times: &[Duration], txs: usize, total: Duration, digest: &[u8]) {
    let mut sorted = times.to_vec();
    sorted.sort();
    #[expect(
        clippy::cast_precision_loss,
        reason = "example code: timings are only printed"
    )]
    let n = times.len() as f64;
    println!("blocks: {}", times.len());
    println!("txs: {txs}");
    println!(
        "exec_ms_per_block: {:.1}",
        times.iter().sum::<Duration>().as_secs_f64() * 1e3 / n
    );
    println!("p50_ms: {:.1}", percentile(&sorted, 0.5));
    println!("p90_ms: {:.1}", percentile(&sorted, 0.9));
    println!("max_ms: {:.1}", percentile(&sorted, 1.0));
    println!("wall_secs: {:.1}", total.as_secs_f64());
    println!("app_hash_mismatches: 0");
    println!("responses_digest: {}", hex::encode(digest));
}

/// Per-phase profile of FinalizeBlock over `blocks` blocks
/// (`CELESTIA_PHASE_PROFILE=1`).
#[expect(
    clippy::cast_precision_loss,
    reason = "example code: timings are only printed"
)]
fn print_phases(blocks: usize) {
    let n = blocks.max(1) as f64;
    for (name, t) in sdk::profile::take() {
        println!(
            "phase {name}: {:.2} ms/block, {:.1} per block, reads {:.0}/block, node lookups {:.0}/block",
            t.time.as_secs_f64() * 1e3 / n,
            t.count as f64 / n,
            t.reads as f64 / n,
            t.lookups as f64 / n,
        );
    }
}

/// Where the time of applying a block goes: every step of
/// `apply_verified_block`, and the multi-store's part of Commit.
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

/// One block's measurements: a row of `--per-block-csv`, and what the
/// slowest-blocks report splits.
struct BlockRow {
    height: i64,
    txs: usize,
    /// Size of the block's parts (header, data with blobs, last commit).
    block_bytes: i64,
    total: Duration,
    /// Part set, validation and (with `--save-blocks`) block saving.
    checked: Duration,
    finalize: Duration,
    commit: Duration,
    /// Node cache lookups and disk reads during the block.
    lookups: u64,
    disk_reads: u64,
}

/// `--per-block-csv`: one [`BlockRow`] per block, when asked for.
struct PerBlockCsv(Option<std::io::BufWriter<std::fs::File>>);

impl PerBlockCsv {
    fn open(path: Option<&Path>) -> anyhow::Result<Self> {
        use std::io::Write as _;
        let Some(path) = path else {
            return Ok(Self(None));
        };
        let file =
            std::fs::File::create(path).with_context(|| format!("create {}", path.display()))?;
        let mut w = std::io::BufWriter::new(file);
        writeln!(w, "{}", BlockRow::HEADER)?;
        Ok(Self(Some(w)))
    }

    fn write(&mut self, row: &BlockRow) -> anyhow::Result<()> {
        use std::io::Write as _;
        if let Some(w) = self.0.as_mut() {
            writeln!(w, "{}", row.csv())?;
        }
        Ok(())
    }

    fn finish(self) -> anyhow::Result<()> {
        use std::io::Write as _;
        if let Some(mut w) = self.0 {
            w.flush()?;
        }
        Ok(())
    }
}

impl BlockRow {
    /// The ABCI times and node-cache work between two samples; the other
    /// fields are left zero for the caller.
    fn between(before: &Sample, after: &Sample) -> Self {
        let d = |i: usize| after.nodes[i].saturating_sub(before.nodes[i]);
        Self {
            height: 0,
            txs: 0,
            block_bytes: 0,
            total: Duration::ZERO,
            checked: Duration::ZERO,
            finalize: after.abci.finalize.saturating_sub(before.abci.finalize),
            commit: after.abci.commit.saturating_sub(before.abci.commit),
            lookups: d(0) + d(1),
            disk_reads: d(2),
        }
    }

    const HEADER: &str = "height,txs,block_bytes,total_ms,validate_ms,finalize_ms,commit_ms,\
                          rest_ms,node_lookups,disk_reads";

    /// The rest of applying the block: state and response saving.
    fn rest(&self) -> Duration {
        self.total
            .saturating_sub(self.checked + self.finalize + self.commit)
    }

    fn csv(&self) -> String {
        let ms = |d: Duration| d.as_secs_f64() * 1e3;
        let rest = self.rest();
        format!(
            "{},{},{},{:.3},{:.3},{:.3},{:.3},{:.3},{},{}",
            self.height,
            self.txs,
            self.block_bytes,
            ms(self.total),
            ms(self.checked),
            ms(self.finalize),
            ms(self.commit),
            ms(rest),
            self.lookups,
            self.disk_reads,
        )
    }
}

/// The ten slowest blocks, split into validation (with block saving),
/// FinalizeBlock, Commit and the rest of applying the block (state and
/// response saving), to find what causes the tail.
fn print_slowest(slow: &mut [BlockRow]) {
    slow.sort_by_key(|s| std::cmp::Reverse(s.total));
    let ms = |d: Duration| d.as_secs_f64() * 1e3;
    for s in slow.iter().take(10) {
        let rest = s.rest();
        println!(
            "slow block {}: {:.1} ms (validate {:.1}, finalize {:.1}, commit {:.1}, \
             rest {:.1}), {} txs",
            s.height,
            ms(s.total),
            ms(s.checked),
            ms(s.finalize),
            ms(s.commit),
            ms(rest),
            s.txs,
        );
    }
}

/// Adds block `h`'s FinalizeBlock response to the running `digest` and
/// checks the app hash against the next block's header.
fn check_block(
    exec: &BlockExecutor,
    state: &State,
    next: &Block,
    h: i64,
    digest: &[u8; 32],
) -> anyhow::Result<[u8; 32]> {
    let resp = exec
        .state_store
        .load_last_finalize_block_response(h)
        .map_err(|e| anyhow!("response {h}: {e}"))?;
    let mut buf = digest.to_vec();
    buf.extend_from_slice(&resp.encode_to_vec());
    ensure!(
        state.app_hash == next.header.app_hash,
        "app hash after block {h}: ours {}, network {}",
        hex::encode_upper(&state.app_hash),
        hex::encode_upper(&next.header.app_hash)
    );
    Ok(hash::sha256(&buf))
}

/// The pruning the run uses, from `default` (the app's). In place it
/// keeps every version unless `--prune-in-place true`: never delete
/// versions of a home we do not own a copy of (it may be an archive or a
/// custom-pruned node).
fn pruning(a: &Args, default: multistore::PruningOptions) -> multistore::PruningOptions {
    if a.in_place && !a.prune_in_place {
        multistore::PruningOptions::nothing()
    } else {
        multistore::PruningOptions {
            interval: a.pruning_interval,
            keep_recent: a.pruning_keep_recent.unwrap_or(default.keep_recent),
            ..default
        }
    }
}

/// Every result names the cache and pruning settings it measured, so a run
/// with other settings than the node it is compared with shows.
fn print_config(a: &Args) {
    let p = pruning(a, app::AppOptions::default().store.pruning);
    let pruning = if p.interval == 0 {
        "NOTHING (every version kept)".to_owned()
    } else {
        format!(
            "keep_recent {} keep_every {} interval {}, background {}",
            p.keep_recent, p.keep_every, p.interval, a.background_pruning
        )
    };
    println!(
        "config: iavl_cache {} nodes, value_cache {} entries, db_cache {} MiB, \
         pruning {pruning}, discard_abci_responses {}, min_retain_blocks {}",
        a.iavl_cache, a.value_cache, a.db_cache_mib, a.discard_abci_responses, a.min_retain_blocks,
    );
    let allocator = if cfg!(feature = "jemalloc") {
        "jemalloc"
    } else if cfg!(feature = "mimalloc") {
        "mimalloc"
    } else {
        "system"
    };
    let env: Vec<String> = std::env::vars()
        .filter(|(k, _)| k == "MALLOC_CONF" || k.starts_with("MIMALLOC_"))
        .map(|(k, v)| format!("{k}={v}"))
        .collect();
    println!("allocator: {allocator} [{}]", env.join(" "));
}

fn main() -> anyhow::Result<()> {
    let a = args()?;
    ensure!(
        !a.in_place || (a.home.is_some() && a.save_blocks),
        "--in-place true needs --home and --save-blocks true (the block store must \
         advance with the state, or the home no longer starts)"
    );
    // Holds the copied home until the run ends.
    let tmp;
    let home = if let Some(src) = &a.home {
        if a.in_place {
            src.clone()
        } else {
            tmp = tempfile::tempdir_in(src.parent().unwrap_or(Path::new(".")))?;
            let home = tmp.path().join("home");
            let t = Instant::now();
            copy_dir(src, &home)?;
            println!("copy_home_secs: {:.1}", t.elapsed().as_secs_f64());
            home
        }
    } else {
        tmp = base_copy(&a)?;
        tmp.path().join("home")
    };
    let (mut exec, mut state, probes) = open(&home, &a)?;
    let first = state.last_block_height + 1;
    if a.home.is_none() {
        ensure!(first == 1, "base home is past genesis");
    }
    println!("first_height: {first}");
    print_config(&a);

    let blocks = Blocks::load(a.cache.clone(), &a.blocks_jsonl, a.blocks_home.as_deref())?;
    let mut next = blocks.get(first)?;
    let mut times = Vec::new();
    let mut txs = 0usize;
    let mut slow = Vec::new();
    // Chained SHA-256 of every FinalizeBlock response (tx results with gas
    // and events, block events, updates): equal digests mean identical
    // results. Gas and codes are also checked against the network through
    // each next header's last_results_hash in validate_block.
    let mut digest = [0u8; 32];
    let started = Instant::now();
    let first_sample = probes.sample();
    let mut window = first_sample;
    let mut csv = PerBlockCsv::open(a.per_block_csv.as_deref())?;
    for h in first..first + a.blocks {
        let mut block = next;
        next = blocks.get(h + 1)?;
        txs += block.data.txs.len();
        let before_sample = probes.sample();
        let t = Instant::now();
        let parts = block.make_part_set(BLOCK_PART_SIZE_BYTES)?;
        let id = BlockId {
            hash: block.hash().unwrap_or_default(),
            part_set_header: parts.header(),
        };
        ensure!(id == next.header.last_block_id, "block id at {h}");
        exec.validate_block(&state, &mut block, consensus::ticker::system_now())
            .map_err(|e| anyhow!("validate {h}: {e}"))?;
        if a.save_blocks {
            let commit = next
                .last_commit
                .as_ref()
                .context("next block without last commit")?;
            exec.block_store
                .save_block(&mut block, &parts, commit)
                .map_err(|e| anyhow!("save block {h}: {e}"))?;
        }
        let checked = t.elapsed();
        state = exec
            .apply_verified_block(&state, id, &mut block)
            .map_err(|e| anyhow!("execute {h}: {e}"))?;
        times.push(t.elapsed());
        let after_sample = probes.sample();
        let row = BlockRow {
            height: h,
            txs: block.data.txs.len(),
            block_bytes: parts.byte_size(),
            total: times.last().copied().unwrap_or_default(),
            checked,
            ..BlockRow::between(&before_sample, &after_sample)
        };
        csv.write(&row)?;
        slow.push(row);
        digest = check_block(&exec, &state, &next, h, &digest)?;
        if times.len() % 100 == 0 {
            let w = &times[times.len() - 100..];
            let ms = w.iter().sum::<Duration>().as_secs_f64() * 10.0;
            let now = probes.sample();
            eprintln!(
                "height {h}: {ms:.1} ms/block over the last 100 ({})",
                now.report(&window, 100)
            );
            window = now;
        }
    }
    csv.finish()?;
    summary(&times, txs, started.elapsed(), &digest);
    print_slowest(&mut slow);
    print_phases(times.len());
    probes.print_end(&exec.apply_timings());
    println!(
        "per_block: {}",
        probes.sample().report(&first_sample, times.len())
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parsed(argv: &[&str]) -> Args {
        parse(argv.iter().map(|s| (*s).to_owned())).unwrap()
    }

    /// The node reads app.toml `pruning = "default"` as Go's 362,880
    /// versions; the benchmark's default is the app's (100). The flag lets
    /// a run measure what the node runs.
    #[test]
    fn keep_recent_comes_from_the_flag_or_the_default() {
        let default = multistore::PruningOptions::validator();
        assert_eq!(
            pruning(&parsed(&[]), default).keep_recent,
            default.keep_recent
        );
        let p = pruning(&parsed(&["--pruning-keep-recent", "362880"]), default);
        assert_eq!((p.keep_recent, p.interval), (362_880, 1));
    }

    #[test]
    fn block_pruning_needs_saved_blocks() {
        assert!(check_pruning(0, false).is_ok());
        assert!(check_pruning(300, true).is_ok());
        let err = check_pruning(300, false).unwrap_err().to_string();
        assert!(err.contains("--save-blocks true"), "{err}");
    }

    #[test]
    fn per_block_rows_match_the_header() {
        let row = BlockRow {
            height: 2_400_001,
            txs: 7,
            block_bytes: 1_234_567,
            total: Duration::from_micros(45_250),
            checked: Duration::from_micros(3_000),
            finalize: Duration::from_micros(30_000),
            commit: Duration::from_micros(5_500),
            lookups: 812,
            disk_reads: 377,
        };
        let header = BlockRow::HEADER.split(',').count();
        let line = row.csv();
        assert_eq!(line.split(',').count(), header);
        assert_eq!(
            line,
            "2400001,7,1234567,45.250,3.000,30.000,5.500,6.750,812,377"
        );
    }
}
