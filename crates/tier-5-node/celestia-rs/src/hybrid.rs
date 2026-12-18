//! `celestia-rs hybrid-sync`: genesis sync from verified changesets
//! (celestia-app ADR 034, "Hybrid path").
//!
//! Instead of executing every block from genesis, the node writes the store
//! changes a recording full node saved for each block, and accepts a
//! height only when the resulting app hash equals the app hash of the
//! verified header `h+1`. Block sync then continues from the target height
//! with full execution.
//!
//! 1. [`headers`]: verify the header chain down from one trusted header
//!    and write `expected.tsv`, the trusted app hash after each height
//!    (the format of celestia-app's `fshdr`, so either tool's output works).
//! 2. [`apply`]: replay a changeset bundle into the home's application
//!    database, every height checked against `expected.tsv`.
//! 3. [`bootstrap`]: write the CometBFT state and seen commit at the
//!    application's height from light-client-verified data, as state sync
//!    does after restoring a snapshot. `celestia-rs start` then block
//!    syncs from the next height.
//!
//! Trust: the operator trusts one root (a light-client trust height and
//! hash inside the trusting period, or a header hash from sources they
//! trust) and this binary. The changeset bundle, its host and the RPC
//! servers are not trusted: every app hash is checked against a header the
//! hash chain authenticates. The transitions below the target height are
//! not executed locally, so an execution bug shared by more than 2/3 of
//! the validators would not be caught.

use std::fs::File;
use std::io::{BufReader, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use anyhow::{Context as _, anyhow, bail};
use changeset::applier::{Applier, Options as ApplierOptions};
use changeset::expected::{self, Row};
use ctypes::Header;
use light::RpcClient;
use statesync::{Bootstrapper as _, StateProvider as _};

/// RPC request timeout.
const RPC_TIMEOUT: Duration = Duration::from_secs(30);
/// Headers per `/blockchain` call (the server's maximum).
const PAGE: i64 = 20;

// ---- headers ------------------------------------------------------------------

/// The trusted header `headers` walks down from.
#[derive(Debug, Clone)]
pub struct Anchor {
    /// Header height.
    pub height: i64,
    /// Header hash: a light-client trust root (as state sync takes it) or
    /// a hash from sources the operator trusts. It is the only trusted
    /// input.
    pub hash: Vec<u8>,
}

/// `hybrid-sync headers` options.
#[derive(Debug, Clone)]
pub struct HeadersOptions {
    /// Chain ID the headers must carry.
    pub chain_id: String,
    /// RPC servers (headers are fetched round robin; none is trusted).
    pub rpc: Vec<String>,
    /// Trusted header the walk starts from (height > `to`).
    pub anchor: Anchor,
    /// First row: the state after height `from` (>= 1).
    pub from: i64,
    /// Last row: the state after height `to`.
    pub to: i64,
    /// Output file (`.zst`: zstd compressed).
    pub out: PathBuf,
    /// Heights verified and buffered per temporary file.
    pub window: i64,
    /// Concurrent RPC requests.
    pub parallel: usize,
}

/// Checks that `headers` (descending heights, starting at the anchor
/// height) form the hash chain under `anchor_hash`, and returns the rows
/// they yield in ascending order: header `h+1` gives row `h`.
///
/// The first header must hash to `anchor_hash`; each lower header must
/// hash to `last_block_id.hash` of the header above it. Also returns the
/// hash the header below the last one must have (the next window's
/// anchor).
pub fn verify_down(
    chain_id: &str,
    anchor_hash: &[u8],
    headers: &[Header],
) -> anyhow::Result<(Vec<Row>, Vec<u8>)> {
    let mut want = anchor_hash.to_vec();
    let mut rows = Vec::with_capacity(headers.len());
    let mut prev_height: Option<i64> = None;
    for h in headers {
        if let Some(p) = prev_height
            && p.checked_sub(1) != Some(h.height)
        {
            bail!(
                "header {} follows header {p}: heights must descend by one",
                h.height
            );
        }
        if h.chain_id != chain_id {
            bail!(
                "header {} is for chain {:?}, not {chain_id:?}",
                h.height,
                h.chain_id
            );
        }
        let got = h
            .hash()
            .ok_or_else(|| anyhow!("header {} has no hash (empty validators hash)", h.height))?;
        if got != want {
            bail!(
                "header {} hashes to {}, but the verified chain says {}",
                h.height,
                hex::encode_upper(&got),
                hex::encode_upper(&want)
            );
        }
        rows.push(Row {
            height: h.height.saturating_sub(1),
            app_hash: h.app_hash.clone(),
            next_header_hash: got,
            last_results_hash: h.last_results_hash.clone(),
            validators_hash: h.validators_hash.clone(),
            next_validators_hash: h.next_validators_hash.clone(),
            app_version: h.version.app,
        });
        want.clone_from(&h.last_block_id.hash);
        prev_height = Some(h.height);
    }
    rows.reverse();
    Ok((rows, want))
}

/// `/blockchain?minHeight=lo&maxHeight=hi`: the headers, descending.
fn fetch_headers(c: &RpcClient, lo: i64, hi: i64) -> anyhow::Result<Vec<Header>> {
    let r = c
        .get_json(&format!("/blockchain?minHeight={lo}&maxHeight={hi}"))
        .map_err(|e| anyhow!("{}: /blockchain {lo}..{hi}: {e}", c.remote()))?;
    let metas = r["block_metas"]
        .as_array()
        .ok_or_else(|| anyhow!("{}: /blockchain {lo}..{hi}: no block_metas", c.remote()))?;
    let mut out = metas
        .iter()
        .map(|m| light::http::header_from_json(&m["header"]))
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow!("{}: /blockchain {lo}..{hi}: {e}", c.remote()))?;
    out.sort_by_key(|h| std::cmp::Reverse(h.height));
    let want: Vec<i64> = (lo..=hi).rev().collect();
    if out.iter().map(|h| h.height).collect::<Vec<_>>() != want {
        bail!("{}: /blockchain {lo}..{hi}: missing headers", c.remote());
    }
    Ok(out)
}

/// Headers `lo..=hi`, descending, fetched in parallel pages.
fn fetch_range(
    clients: &[RpcClient],
    lo: i64,
    hi: i64,
    parallel: usize,
) -> anyhow::Result<Vec<Header>> {
    let pages: Vec<(i64, i64)> = {
        let mut v = Vec::new();
        let mut top = hi;
        while top >= lo {
            let bottom = (top - PAGE + 1).max(lo);
            v.push((bottom, top));
            top = bottom - 1;
        }
        v
    };
    let next = std::sync::atomic::AtomicUsize::new(0);
    let results: Vec<std::sync::Mutex<Option<anyhow::Result<Vec<Header>>>>> =
        pages.iter().map(|_| std::sync::Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..parallel.max(1).min(pages.len()) {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                    let Some(&(a, b)) = pages.get(i) else { break };
                    let mut res = Err(anyhow!("no RPC server"));
                    // Try each server once, starting at a rotating one.
                    for k in 0..clients.len() {
                        res = fetch_headers(&clients[(i + k) % clients.len()], a, b);
                        if res.is_ok() {
                            break;
                        }
                    }
                    *results[i]
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(res);
                }
            });
        }
    });
    let mut out = Vec::with_capacity(usize::try_from(hi - lo + 1).unwrap_or(0));
    for r in results {
        let r = r
            .into_inner()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .ok_or_else(|| anyhow!("page not fetched"))?;
        out.extend(r?);
    }
    Ok(out)
}

/// The light client needs a primary and a witness; a lone server
/// witnesses itself (state sync's rule).
fn witnesses(rpc: &[String]) -> Vec<String> {
    let mut s = rpc.to_vec();
    if s.len() == 1 {
        s.push(s[0].clone());
    }
    s
}

/// The `expected.tsv` writer: plain or zstd, finished explicitly so a
/// failed final write is reported.
enum Out {
    Plain(BufWriter<File>),
    Zstd(zstd::stream::write::Encoder<'static, BufWriter<File>>),
}

impl Out {
    fn create(path: &Path) -> anyhow::Result<Self> {
        let f = File::create(path).with_context(|| format!("create {}", path.display()))?;
        if path.extension().is_some_and(|e| e == "zst") {
            Ok(Self::Zstd(zstd::stream::write::Encoder::new(
                BufWriter::new(f),
                3,
            )?))
        } else {
            Ok(Self::Plain(BufWriter::with_capacity(1 << 20, f)))
        }
    }

    fn writer(&mut self) -> &mut dyn Write {
        match self {
            Self::Plain(w) => w,
            Self::Zstd(w) => w,
        }
    }

    /// Writes the zstd trailer, flushes and syncs the file.
    fn finish(self) -> anyhow::Result<()> {
        let w = match self {
            Self::Plain(w) => w,
            Self::Zstd(w) => w.finish()?,
        };
        w.into_inner()
            .map_err(std::io::IntoInnerError::into_error)?
            .sync_all()?;
        Ok(())
    }
}

/// `hybrid-sync headers`: walks the hash chain down from the anchor and
/// writes `expected.tsv` rows `from..=to`.
pub fn headers(opts: &HeadersOptions) -> anyhow::Result<()> {
    if opts.from < 1 || opts.to < opts.from {
        bail!("need 1 <= from ({}) <= to ({})", opts.from, opts.to);
    }
    if opts.rpc.is_empty() {
        bail!("need at least one --rpc server");
    }
    let (anchor_height, anchor_hash) = (opts.anchor.height, opts.anchor.hash.clone());
    if anchor_hash.len() != 32 {
        bail!(
            "the anchor hash must be 32 bytes, got {}",
            anchor_hash.len()
        );
    }
    if anchor_height <= opts.to {
        bail!(
            "the anchor height {anchor_height} must be above --to {}",
            opts.to
        );
    }
    let clients: Vec<RpcClient> = opts
        .rpc
        .iter()
        .map(|r| RpcClient::new(r, RPC_TIMEOUT))
        .collect();
    // Windows are verified top down and written bottom up: rows go to one
    // file per window first.
    let tmp = PathBuf::from(format!("{}.parts", opts.out.display()));
    if tmp.exists() {
        std::fs::remove_dir_all(&tmp).with_context(|| format!("remove {}", tmp.display()))?;
    }
    std::fs::create_dir_all(&tmp).with_context(|| format!("create {}", tmp.display()))?;
    let started = Instant::now();
    let window = opts.window.max(PAGE);
    let mut want = anchor_hash;
    let mut top = anchor_height;
    let mut parts = Vec::new();
    // Header from+1 yields row from.
    let lowest = opts.from + 1;
    while top >= lowest {
        let bottom = (top - window + 1).max(lowest);
        let hs = fetch_range(&clients, bottom, top, opts.parallel)?;
        let (rows, next) = verify_down(&opts.chain_id, &want, &hs)?;
        want = next;
        let rows: Vec<&Row> = rows.iter().filter(|r| r.height <= opts.to).collect();
        if !rows.is_empty() {
            let p = tmp.join(format!("{bottom:012}"));
            let mut w = BufWriter::new(File::create(&p)?);
            for r in rows {
                writeln!(w, "{}", r.to_line())?;
            }
            w.flush()?;
            parts.push(p);
        }
        tracing::info!(
            verified_down_to = bottom,
            secs = started.elapsed().as_secs(),
            "header chain verified"
        );
        top = bottom - 1;
    }
    let mut out = Out::create(&opts.out)?;
    let root = format!(
        "anchor={anchor_height}:{}",
        hex::encode_upper(&opts.anchor.hash)
    );
    writeln!(
        out.writer(),
        "{}",
        expected::header_line("verify", &opts.chain_id, &root)
    )?;
    for p in parts.iter().rev() {
        let mut r = BufReader::new(File::open(p)?);
        std::io::copy(&mut r, out.writer())?;
    }
    out.finish()?;
    std::fs::remove_dir_all(&tmp).with_context(|| format!("remove {}", tmp.display()))?;
    tracing::info!(
        out = %opts.out.display(),
        from = opts.from,
        to = opts.to,
        secs = started.elapsed().as_secs(),
        "wrote expected.tsv"
    );
    Ok(())
}

// ---- apply ----------------------------------------------------------------------

/// `hybrid-sync apply` options.
#[derive(Debug, Clone)]
pub struct ApplyOptions {
    /// Node home.
    pub home: PathBuf,
    /// Changeset bundle directory.
    pub changesets: PathBuf,
    /// `expected.tsv` verified for the home's chain.
    pub expected: PathBuf,
    /// Last height to apply (0: as far as both files go).
    pub to: i64,
    /// Prune old versions after every this many heights (0: never).
    pub prune_interval: u64,
    /// Accept heights without a trusted hash (synthetic input only).
    pub allow_unverified: bool,
    /// Progress log interval in heights.
    pub progress: i64,
}

/// What `apply` did.
#[derive(Debug, Clone, Copy)]
pub struct ApplySummary {
    /// The application database's height after the run.
    pub height: i64,
    /// Counters of the run.
    pub stats: changeset::applier::Stats,
}

const STOP: &str = "hybrid-sync: stop";

/// `hybrid-sync apply`: replays the bundle into the home's application
/// database from its latest height, checking every height against
/// `expected.tsv`. It stops cleanly before the first height without a
/// trusted row. A failed height is not written.
#[expect(
    clippy::too_many_lines,
    reason = "one ordered replay: open stores, check each height against expected.tsv, then write"
)]
pub fn apply(opts: &ApplyOptions, app: &app::AppOptions) -> anyhow::Result<ApplySummary> {
    let genesis = crate::node::load_genesis(&opts.home)?;
    let (_, ss) = crate::node::open_stores(&opts.home)?;
    if ss
        .load()
        .map_err(|e| anyhow!("state store: {e}"))?
        .is_some()
    {
        bail!(
            "the home's CometBFT state store is not empty: hybrid-sync applies only to a home that has not started"
        );
    }
    drop(ss);
    let mut expected = expected::Reader::open(&opts.expected, &genesis.chain_id)
        .with_context(|| format!("{}", opts.expected.display()))?;
    let db = kvdb::open_backend(&opts.home.join("data"), app::STATE_DB_NAME, &app.db)
        .map_err(|e| anyhow!("open the application database: {e}"))?;
    let store_options = multistore::StoreOptions {
        pruning: multistore::PruningOptions {
            keep_recent: 0,
            keep_every: 0,
            interval: opts.prune_interval,
        },
        background_pruning: true,
        ..app.store
    };
    let mut a = Applier::open(
        db,
        store_options,
        ApplierOptions {
            allow_unverified: opts.allow_unverified,
        },
    )?;
    if opts.allow_unverified {
        tracing::warn!(
            "--allow-unverified: heights without a trusted app hash are checked against the recorded hash only; the result is NOT verified"
        );
    }
    // A failed earlier run never writes an unverified height, but check
    // the starting point before building on it.
    let latest = a.latest();
    if let Some(have) = a.latest_app_hash()? {
        match expected.app_hash(latest)? {
            Some(want) if want == have => {}
            Some(want) => bail!(
                "the application database's latest height {latest} has app hash {}, but the verified header says {}",
                hex::encode_upper(&have),
                hex::encode_upper(&want)
            ),
            None if opts.allow_unverified => {}
            None => bail!(
                "expected.tsv has no row for the application database's latest height {latest}; run hybrid-sync headers from {latest}"
            ),
        }
    }
    if opts.to > 0 && latest >= opts.to {
        tracing::info!(height = latest, "the application database is already there");
        return Ok(ApplySummary {
            height: latest,
            stats: a.stats(),
        });
    }
    tracing::info!(
        from = latest + 1,
        to = opts.to,
        chain_id = %genesis.chain_id,
        changesets = %opts.changesets.display(),
        "applying changesets"
    );
    let started = Instant::now();
    let mut last_log = (Instant::now(), 0u64);
    let mut stopped_for = None;
    let res = changeset::stream(
        &opts.changesets,
        if latest == 0 { 0 } else { latest + 1 },
        |b| {
            if opts.to > 0 && b.height > opts.to {
                return Err(STOP.into());
            }
            let want = expected.app_hash(b.height)?;
            if want.is_none() && !opts.allow_unverified {
                stopped_for = Some(b.height);
                return Err(STOP.into());
            }
            if let Some(u) = &b.upgrade {
                tracing::info!(height = b.height, added = ?u.added, deleted = ?u.deleted, "store upgrade");
            }
            a.apply(&b, want.as_deref())?;
            if opts.progress > 0 && b.height % opts.progress == 0 {
                let s = a.stats();
                #[expect(
                    clippy::cast_precision_loss,
                    reason = "applied count only feeds a logged rate, f64 precision is enough"
                )]
                let rate = (s.applied - last_log.1) as f64 / last_log.0.elapsed().as_secs_f64();
                tracing::info!(
                    height = b.height,
                    applied = s.applied,
                    blocks_per_sec = format!("{rate:.0}"),
                    "changesets applied"
                );
                last_log = (Instant::now(), s.applied);
            }
            Ok(())
        },
    );
    match res {
        Ok(()) => {}
        Err(changeset::StreamError::Callback(e)) if e.to_string() == STOP => {}
        Err(e) => {
            let height = a.latest();
            drop(a.into_store());
            return Err(anyhow!("{e}")).context(format!(
                "stopped: the application database is at verified height {height}"
            ));
        }
    }
    let height = a.latest();
    let stats = a.stats();
    a.into_store()?;
    tracing::info!(
        height,
        applied = stats.applied,
        verified = stats.verified,
        recorded_only = stats.recorded_only,
        ops = stats.ops,
        secs = started.elapsed().as_secs(),
        ops_secs = stats.ops_time.as_secs(),
        hash_secs = stats.hash_time.as_secs(),
        commit_secs = stats.commit_time.as_secs(),
        "done"
    );
    check_reached(height, opts.to, stopped_for)?;
    Ok(ApplySummary { height, stats })
}

/// Fails when `apply` stopped below its target `to` (0: no target): the
/// bundle ended early (or its last frame was cut short), or `expected.tsv`
/// had no row for `stopped_for`. The database keeps every verified height.
fn check_reached(height: i64, to: i64, stopped_for: Option<i64>) -> anyhow::Result<()> {
    if to == 0 || height >= to {
        return Ok(());
    }
    match stopped_for {
        Some(h) => bail!(
            "stopped at verified height {height}, below --to {to}: expected.tsv has no row for height {h}"
        ),
        None => bail!(
            "stopped at verified height {height}, below --to {to}: the changeset bundle ends at {height}"
        ),
    }
}

// ---- bootstrap ------------------------------------------------------------------

/// How `bootstrap` trusts the header at the application's height.
#[derive(Debug, Clone)]
pub enum BootstrapTrust {
    /// A light-client trust root inside the trusting period (state sync's
    /// `[statesync]` options). The light client verifies the target height
    /// from it, backwards one header at a time when it is lower, so use a
    /// trust root near the target.
    LightClient {
        /// Trusted height.
        height: i64,
        /// Trusted header hash.
        hash: Vec<u8>,
        /// Trusting period (ns).
        period: i64,
    },
    /// The `expected.tsv` that `apply` checked against. Its authenticated
    /// header at H+2 anchors backward verification of all bootstrap headers.
    Expected(PathBuf),
}

/// `hybrid-sync bootstrap` options.
#[derive(Debug, Clone)]
pub struct BootstrapOptions {
    /// Node home.
    pub home: PathBuf,
    /// RPC servers for the light client (primary first; none is trusted).
    pub rpc: Vec<String>,
    /// The trust root.
    pub trust: BootstrapTrust,
}

/// Pin the newest header required by bootstrap, H+2, using row H+1.
fn expected_trust(
    path: &Path,
    chain_id: &str,
    height: i64,
    app_hash: &[u8],
) -> anyhow::Result<light::TrustOptions> {
    let mut r =
        expected::Reader::open(path, chain_id).with_context(|| format!("{}", path.display()))?;
    let want = r.app_hash(height)?.ok_or_else(|| {
        anyhow!("expected.tsv has no row {height}: it does not cover the application's height")
    })?;
    if want != app_hash {
        bail!(
            "the application's app hash at {height} is {}, but expected.tsv says {}",
            hex::encode_upper(app_hash),
            hex::encode_upper(&want)
        );
    }
    let anchor = height.checked_add(2).context("bootstrap height overflow")?;
    let row = r.row(anchor - 1)?.ok_or_else(|| {
        anyhow!(
            "expected.tsv must cover state after height {} to authenticate bootstrap header {anchor}",
            anchor - 1
        )
    })?;
    let hash = row.next_header_hash.clone();
    tracing::info!(
        height = anchor,
        hash = %hex::encode_upper(&hash),
        "trust root from expected.tsv"
    );
    Ok(light::TrustOptions {
        // The light client requires a positive period. All bootstrap
        // requests are for the pinned height or earlier.
        period: 1,
        height: anchor,
        hash,
    })
}

/// `hybrid-sync bootstrap`: checks the application's height and app hash
/// against light-client-verified data and writes the CometBFT state and
/// seen commit at that height (state sync's bootstrap). Returns the height.
pub fn bootstrap(opts: &BootstrapOptions, app_opts: app::AppOptions) -> anyhow::Result<i64> {
    let genesis = crate::node::load_genesis(&opts.home)?;
    let (bs, ss) = crate::node::open_stores(&opts.home)?;
    if ss
        .load()
        .map_err(|e| anyhow!("state store: {e}"))?
        .is_some()
        || bs.height() != 0
    {
        bail!("the home's CometBFT state store and block store must be empty");
    }
    let mut app_opts = app_opts;
    app_opts.chain_id = Some(genesis.chain_id.clone());
    app_opts.genesis_app_version = Some(genesis.consensus_params.version.app);
    app_opts.node.home = Some(opts.home.clone());
    let info = {
        let a = app::App::open_with(&opts.home, app_opts)
            .map_err(|e| anyhow!("open app state: {}", e.log))?;
        a.info()
    };
    let height = info.last_block_height;
    if height <= 0 {
        bail!("the application database is empty: run hybrid-sync apply first");
    }
    let trust = match &opts.trust {
        BootstrapTrust::LightClient {
            height,
            hash,
            period,
        } => light::TrustOptions {
            period: *period,
            height: *height,
            hash: hash.clone(),
        },
        BootstrapTrust::Expected(path) => {
            expected_trust(path, &genesis.chain_id, height, &info.last_block_app_hash)?
        }
    };
    let genesis_state = ss
        .load_from_db_or_genesis(&genesis)
        .map_err(|e| anyhow!("genesis state: {e}"))?;
    let sp = statesync::LightClientStateProvider::new(
        &genesis.chain_id,
        genesis_state.version,
        genesis_state.initial_height,
        &witnesses(&opts.rpc),
        &trust,
    )
    .map_err(|e| anyhow!("light client: {e}"))?;
    let h = u64::try_from(height)?;
    let app_hash = sp
        .app_hash(h)
        .map_err(|e| anyhow!("app hash at {h}: {e}"))?;
    let state = sp.state(h).map_err(|e| anyhow!("state at {h}: {e}"))?;
    let commit = sp.commit(h).map_err(|e| anyhow!("commit at {h}: {e}"))?;
    if matches!(&opts.trust, BootstrapTrust::Expected(_)) {
        sp.verify_commit_link(&commit)
            .map_err(|e| anyhow!("commit at {h}: {e}"))?;
    }
    if info.last_block_app_hash != app_hash {
        bail!(
            "the application's app hash at {height} is {}, but the verified header {} says {}",
            hex::encode_upper(&info.last_block_app_hash),
            height + 1,
            hex::encode_upper(&app_hash)
        );
    }
    if info.app_version != state.consensus_params.version.app {
        bail!(
            "app version mismatch at {height}: the application has {}, the verified state {}",
            info.app_version,
            state.consensus_params.version.app
        );
    }
    statesync::NodeStores {
        state_store: ss,
        block_store: bs,
    }
    .bootstrap(&state, &commit)
    .map_err(|e| anyhow!("{e}"))?;
    tracing::info!(
        height,
        app_hash = %hex::encode_upper(&app_hash),
        app_version = info.app_version,
        "bootstrapped the CometBFT state; `celestia-rs start` block syncs from the next height"
    );
    Ok(height)
}

/// Splits a comma-separated server list.
#[must_use]
pub fn split_servers(s: &[String]) -> Vec<String> {
    s.iter()
        .flat_map(|x| x.split(','))
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(str::to_owned)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A chain of `n` headers (heights 1..=n) linked by hash.
    fn chain(n: i64) -> Vec<Header> {
        let mut out: Vec<Header> = Vec::new();
        for h in 1..=n {
            let mut hd = Header {
                chain_id: "test".to_owned(),
                height: h,
                validators_hash: vec![1; 32],
                next_validators_hash: vec![1; 32],
                app_hash: vec![u8::try_from(h).unwrap_or(0); 32],
                ..Header::default()
            };
            hd.version.app = 3;
            if let Some(prev) = out.last() {
                hd.last_block_id.hash = prev.hash().unwrap_or_default();
            }
            out.push(hd);
        }
        out
    }

    fn top_hash(c: &[Header]) -> Vec<u8> {
        c.last().and_then(Header::hash).unwrap_or_default()
    }

    #[test]
    fn apply_fails_short_of_its_target() {
        assert!(check_reached(100, 100, None).is_ok());
        assert!(check_reached(100, 0, None).is_ok());
        let err = check_reached(90, 100, None).expect_err("bundle ended");
        assert!(err.to_string().contains("ends at 90"), "{err}");
        let err = check_reached(90, 100, Some(91)).expect_err("no row");
        assert!(err.to_string().contains("no row for height 91"), "{err}");
    }

    #[test]
    fn verifies_the_chain_and_yields_ascending_rows() {
        let c = chain(10);
        let anchor = top_hash(&c);
        let desc: Vec<Header> = c[4..].iter().rev().cloned().collect(); // 10..=5
        let (rows, next) = verify_down("test", &anchor, &desc).expect("verify");
        assert_eq!(rows.first().map(|r| r.height), Some(4));
        assert_eq!(rows.last().map(|r| r.height), Some(9));
        // row h holds header h+1's app hash and hash
        assert_eq!(rows[0].app_hash, vec![5; 32]);
        assert_eq!(Some(rows[0].next_header_hash.clone()), c[4].hash());
        assert_eq!(rows[0].app_version, 3);
        // the next window's anchor is header 4's hash
        assert_eq!(Some(next.clone()), c[3].hash());
        let lower: Vec<Header> = c[..4].iter().rev().cloned().collect();
        assert!(verify_down("test", &next, &lower).is_ok());
    }

    #[test]
    fn refuses_a_forged_app_hash() {
        let c = chain(6);
        let anchor = top_hash(&c);
        let mut desc: Vec<Header> = c.iter().rev().cloned().collect();
        desc[2].app_hash = vec![0xEE; 32]; // header 4
        let err = verify_down("test", &anchor, &desc).expect_err("forged");
        assert!(err.to_string().contains("header 4"), "{err}");
    }

    #[test]
    fn refuses_a_wrong_anchor_chain_id_or_gap() {
        let c = chain(6);
        let desc: Vec<Header> = c.iter().rev().cloned().collect();
        assert!(verify_down("test", &[0; 32], &desc).is_err());
        assert!(verify_down("other", &top_hash(&c), &desc).is_err());
        let mut gap = desc.clone();
        gap.remove(2);
        assert!(verify_down("test", &top_hash(&c), &gap).is_err());
    }
}
