//! `celestia-rs`: the celestia-rs node and its operator CLI.
//!
//! Commands mirror Go `celestia-appd` on the same home layout so an
//! operator can switch binaries (`docs/operator-guide.md`):
//!
//! | command | Go equivalent |
//! |---|---|
//! | `init`, `download-genesis` | `celestia-appd init`, `download-genesis` |
//! | `start [--network mainnet\|mocha\|arabica\|local]` | `celestia-appd start` (Rust consensus, P2P, mempool, RPC) |
//! | `follow --rpc <url>[,<url>…]` | — (follow a network over RPC, checking every app hash) |
//! | `keys add\|import\|import-hex\|export\|list\|show\|delete` | `celestia-appd keys …` (`test` / `file` keyrings) |
//! | `genesis add-genesis-account\|gentx\|collect-gentxs\|validate` | `celestia-appd genesis …` |
//! | `tx bank send`, `tx staking delegate`, `tx blob pay-for-blob`, `tx signal …`, `tx slashing unjail` | `celestia-appd tx …` |
//! | `query bank\|auth\|staking\|tx\|block …`, `status` | `celestia-appd query …`, `status` |
//! | `config view\|get\|set` | `celestia-appd config …` (confix) |
//! | `rollback [--height N] [--hard] [--force]`, `export` | `celestia-appd rollback`, `export` |
//! | `comet show-node-id\|show-validator\|show-address` | `celestia-appd comet …` |
//! | `debug-bundle [--output <file>] [--log-file <file>]` | — (an archive of diagnostics for a bug report) |
//!
//! `abci` serves the state machine to Go celestia-core over the ABCI
//! socket; `export-blocks` dumps the block store for the Go verifier.

use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context as _, anyhow, bail};
use celestia_rs::config::{ConfigFiles, File};
use celestia_rs::{client, config, genesis, init, keys, networks, node, ops, util};
use clap::{Args, Parser, Subcommand};

/// mimalloc (default feature `mimalloc`; its `malloc` also serves
/// RocksDB's C++ allocations). With feature `jemalloc` too (e.g.
/// `--features memstats` or `--all-features`), jemalloc is used instead:
/// nothing then refers to mimalloc, so it is not linked at all (do not add
/// a `use mimalloc as _`: it would link both, and both define `malloc`).
#[cfg(all(feature = "mimalloc", not(feature = "jemalloc")))]
#[global_allocator]
static GLOBAL: mimalloc::MiMalloc = mimalloc::MiMalloc;

// With both features, mimalloc is a dependency nothing uses.

/// jemalloc (feature `jemalloc`, which wins over `mimalloc`; with
/// `memstats` also its statistics and heap profiler, see
/// `celestia_rs::memstats`).
#[cfg(feature = "jemalloc")]
#[global_allocator]
static GLOBAL: tikv_jemallocator::Jemalloc = tikv_jemallocator::Jemalloc;

#[derive(Parser, Debug)]
#[command(name = "celestia-rs", version = celestia_rs::version::SOFTWARE_VERSION, about = "Rust Celestia consensus node")]
struct Cli {
    /// Node home directory.
    #[arg(long, global = true, env = "CELESTIA_RS_HOME")]
    home: Option<PathBuf>,
    /// Log level (`info`, `debug`, `error`, `none`, or
    /// `module:level,*:level`); default: config.toml `log_level`.
    #[arg(
        long = "log_level",
        alias = "log-level",
        global = true,
        env = "CELESTIA_RS_LOG_LEVEL"
    )]
    log_level: Option<String>,
    /// Log format (`plain`, `json`); default: config.toml `log_format`.
    #[arg(long = "log_format", alias = "log-format", global = true)]
    log_format: Option<String>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand, Debug)]
enum Cmd {
    /// Initialize a node home (config, genesis, node and validator keys).
    Init {
        /// Node moniker.
        moniker: String,
        /// Chain ID (random `test-chain-…` when omitted).
        #[arg(long = "chain-id", default_value = "")]
        chain_id: String,
        /// Built-in network: mainnet, mocha, arabica, local.
        #[arg(long, env = "CELESTIA_RS_NETWORK")]
        network: Option<String>,
        /// Overwrite an existing genesis.json.
        #[arg(long, short = 'o')]
        overwrite: bool,
        /// Derive the validator key from a BIP-39 mnemonic read from stdin.
        #[arg(long)]
        recover: bool,
        /// Do not download the network genesis.
        #[arg(long)]
        no_download: bool,
    },
    /// Download and verify the genesis of a built-in network.
    DownloadGenesis {
        /// Network (mainnet, mocha, arabica) or chain ID.
        #[arg(long, default_value = "mainnet")]
        network: String,
    },
    /// Run a node: Rust consensus, P2P, mempool and RPC on top of the
    /// in-process state machine.
    Start(Box<StartArgs>),
    /// Removed: the stand-alone DA light node. Use Lumina instead.
    #[command(hide = true)]
    DaLight {
        #[arg(trailing_var_arg = true, allow_hyphen_values = true, hide = true)]
        args: Vec<String>,
    },
    /// Create a token for the DA JSON-RPC listener using this node home.
    #[cfg(feature = "bridge")]
    DaAuth {
        #[arg(value_parser=["public","read","write","admin"])]
        level: String,
        /// Lifetime in seconds, or zero for an unexpiring token.
        #[arg(long, default_value_t = 0)]
        ttl_seconds: u64,
    },
    /// Follow a network over celestia-core RPC (HTTP/HTTPS) instead of
    /// P2P: verify every block with the light client, execute it and stop
    /// at the first app hash / results / validator set divergence.
    Follow(Box<FollowArgs>),
    /// Dump the block store (blocks, commits, validator sets, params,
    /// FinalizeBlock responses) as JSON for the Go verifier.
    ExportBlocks {
        /// Output file.
        #[arg(long)]
        out: PathBuf,
    },
    /// Compare two state-sync snapshots (`<dir>/<height>/<format>/<chunk>`,
    /// Go's layout) item by item; exits non-zero at the first difference.
    /// Snapshots of the same state from Go and celestia-rs hold equal
    /// items in the same order, but their zlib chunk bytes differ.
    CompareSnapshots {
        /// Snapshot height.
        #[arg(long)]
        height: u64,
        /// Snapshot format (2: cosmos-sdk v0.46, app versions 1 to 3;
        /// 3: from app version 4).
        #[arg(long, default_value_t = snapshots::CURRENT_FORMAT)]
        format: u32,
        /// First snapshot directory.
        a: PathBuf,
        /// Second snapshot directory.
        b: PathBuf,
    },
    /// Serve the state machine to celestia-core over ABCI (socket).
    Abci(Box<AbciArgs>),
    /// Manage keys (test / file keyrings, Go-compatible).
    #[command(subcommand)]
    Keys(KeysCmd),
    /// Genesis file helpers.
    #[command(subcommand)]
    Genesis(GenesisCmd),
    /// Sign and broadcast transactions.
    Tx(TxArgs),
    /// Query the node (ABCI / gRPC services, blocks, txs).
    #[command(alias = "q")]
    Query {
        /// `<module> <command> [args]`, e.g. `bank balances <addr>`.
        args: Vec<String>,
        /// Node RPC address.
        #[arg(long, default_value = "")]
        node: String,
        /// Query height (0 = latest).
        #[arg(long, default_value_t = 0)]
        height: i64,
        /// Output format (json only).
        #[arg(long, short = 'o', default_value = "json")]
        output: String,
    },
    /// Show the node status (`/status`).
    Status {
        /// Node RPC address.
        #[arg(long, default_value = "")]
        node: String,
    },
    /// Collect version, host, config (secrets redacted), node state and
    /// logs into a `.tar.gz` to attach to a bug report. Private keys are
    /// never included.
    DebugBundle {
        /// Archive path (default: `celestia-rs-debug-<UTC time>.tar.gz`
        /// in the working directory).
        #[arg(long, short = 'o')]
        output: Option<PathBuf>,
        /// Node RPC address (default: client.toml `node`).
        #[arg(long, default_value = "")]
        node: String,
        /// Do not query the running node (RPC and metrics).
        #[arg(long)]
        no_rpc: bool,
        /// A log file to include the tail of (repeatable). Default on
        /// macOS: `~/Library/Logs/celestia-rs.log` when it exists.
        #[arg(long = "log-file")]
        log_files: Vec<PathBuf>,
        /// systemd unit whose journal to include on Linux (empty: none).
        #[arg(long, default_value = "celestia-rs")]
        journal_unit: String,
        /// Size limit of each log tail, in bytes.
        #[arg(long, default_value_t = celestia_rs::debug_bundle::DEFAULT_MAX_LOG_BYTES)]
        max_log_bytes: u64,
    },
    /// View or change config.toml / app.toml / client.toml.
    #[command(subcommand)]
    Config(ConfigCmd),
    /// Print the version.
    Version {
        /// Also print the Go parity targets.
        #[arg(long)]
        long: bool,
    },
    /// Roll back the consensus and app state to a retained height.
    Rollback {
        /// Height to roll back to (0 = current executed height - 1).
        #[arg(long, default_value_t = 0)]
        height: i64,
        /// Also delete the last block from the block store.
        #[arg(long)]
        hard: bool,
        /// Allow rolling back more than 100 heights.
        #[arg(long)]
        force: bool,
    },
    /// Prepare a stopped Go `celestia-appd` home for celestia-rs: back up
    /// config/ and the sign state, move the Go databases to data.go/ and
    /// start a fresh data/ with the same priv_validator_state.json.
    Migrate(celestia_rs::migrate::MigrateOptions),
    /// Export the app state as a genesis file.
    Export {
        /// Height to export (default: latest).
        #[arg(long, default_value_t = -1)]
        height: i64,
        /// Output file (default: stdout).
        #[arg(long = "output-document")]
        output_document: Option<PathBuf>,
    },
    /// CometBFT helpers.
    #[command(subcommand, alias = "tendermint")]
    Comet(CometCmd),
    /// Genesis sync from verified changesets (celestia-app ADR 034):
    /// verify headers, replay a changeset bundle into the application
    /// database, then bootstrap CometBFT at its height.
    #[command(subcommand)]
    HybridSync(HybridCmd),
}

#[derive(Subcommand, Debug)]
enum HybridCmd {
    /// Verify the header chain down from one trusted header and write
    /// expected.tsv (the trusted app hash after each height).
    Headers {
        /// RPC servers to read headers from (comma-separated or repeated;
        /// none is trusted).
        #[arg(long, required = true)]
        rpc: Vec<String>,
        /// First row: the state after this height.
        #[arg(long, default_value_t = 1)]
        from: i64,
        /// Last row: the state after this height.
        #[arg(long)]
        to: i64,
        /// Output file (`.zst` is compressed).
        #[arg(long)]
        out: PathBuf,
        /// Height of the trusted header the walk starts from (above
        /// `--to`; e.g. your state sync trust height).
        #[arg(long)]
        trust_height: i64,
        /// Hash of that header (hex), from sources you trust. It is the
        /// only trusted input.
        #[arg(long)]
        trust_hash: String,
        /// Heights verified per temporary file.
        #[arg(long, default_value_t = 100_000)]
        window: i64,
        /// Concurrent RPC requests.
        #[arg(long, default_value_t = 16)]
        parallel: usize,
    },
    /// Replay a changeset bundle into the application database, checking
    /// every height's app hash against expected.tsv. Resumes from the
    /// database's height.
    Apply {
        /// Changeset bundle directory (`cs-<height>.bin[.zst]` files).
        #[arg(long)]
        changesets: PathBuf,
        /// expected.tsv verified for this home's chain (`hybrid-sync
        /// headers` or celestia-app's `fshdr`). Produce it yourself; never
        /// download one.
        #[arg(long)]
        expected: PathBuf,
        /// Last height to apply (0: as far as the bundle and expected.tsv go).
        #[arg(long, default_value_t = 0)]
        to: i64,
        /// Delete old versions after every this many heights (0: keep all).
        #[arg(long, default_value_t = 1000)]
        prune_interval: u64,
        /// Log progress every this many heights.
        #[arg(long, default_value_t = 10_000)]
        progress: i64,
        /// DANGEROUS: apply heights without a trusted app hash, checked
        /// against the recorded hash only (synthetic input). The result is
        /// not verified.
        #[arg(long)]
        allow_unverified: bool,
    },
    /// Write the CometBFT state and seen commit at the application's
    /// height from light-client-verified data, as state sync does.
    /// `celestia-rs start` then block syncs from the next height.
    Bootstrap {
        /// RPC servers for the light client (default: config.toml
        /// `statesync.rpc_servers`; none is trusted).
        #[arg(long)]
        rpc: Vec<String>,
        /// Take the trust root at the application's height from the
        /// expected.tsv that `apply` used (no trusting period applies).
        #[arg(long, conflicts_with_all = ["trust_height", "trust_hash"])]
        expected: Option<PathBuf>,
        /// Light client trusted height (default: config.toml
        /// `statesync.trust_height`).
        #[arg(long)]
        trust_height: Option<i64>,
        /// Light client trusted header hash, hex (default: config.toml
        /// `statesync.trust_hash`).
        #[arg(long)]
        trust_hash: Option<String>,
        /// Trusting period in hours (default: config.toml
        /// `statesync.trust_period`).
        #[arg(long)]
        trust_period_hours: Option<i64>,
    },
}

#[derive(Args, Debug)]
#[allow(
    clippy::struct_excessive_bools,
    reason = "independent start switches; allow, not expect: the count depends on features"
)]
struct StartArgs {
    /// DA listener. Repeat for TCP sockets or libp2p TCP, WebSocket and QUIC v1 multiaddresses.
    #[cfg(feature = "bridge-p2p")]
    #[arg(long, value_parser = node::parse_bridge_listener)]
    bridge_p2p_listen: Vec<libp2p::Multiaddr>,
    /// Bootstrap DA peers. Repeat to replace the network's published bootstrap list.
    #[cfg(feature = "bridge-p2p")]
    #[arg(long, requires = "bridge_p2p_listen")]
    bridge_bootstrap: Vec<libp2p::Multiaddr>,
    /// Reachable DA addresses to advertise (for example, a NAT-mapped TCP port).
    #[cfg(feature = "bridge-p2p")]
    #[arg(long, requires = "bridge_p2p_listen")]
    bridge_announce: Vec<libp2p::Multiaddr>,
    /// Listener addresses to omit from DA advertisements. Repeat for each exact multiaddress.
    #[cfg(feature = "bridge-p2p")]
    #[arg(long, requires = "bridge_p2p_listen")]
    bridge_no_announce: Vec<libp2p::Multiaddr>,
    /// Serve experimental DA JSON-RPC on this loopback address.
    #[cfg(feature = "bridge")]
    #[arg(long)]
    bridge_rpc_listen: Option<std::net::SocketAddr>,
    /// Retain all indexed DA headers and original data squares when a bridge listener is enabled.
    #[cfg(feature = "bridge")]
    #[arg(long)]
    bridge_archival: bool,
    /// Hours of DA data to retain (default 169; overrides app.toml).
    #[cfg(feature = "bridge")]
    #[arg(long, conflicts_with = "bridge_archival", value_parser = clap::value_parser!(u64).range(1..))]
    bridge_retention_hours: Option<u64>,
    /// Authorize a DA signing account. Repeat for additional accounts; the first is the default.
    #[cfg(feature = "bridge")]
    #[arg(long, requires = "bridge_rpc_listen")]
    bridge_signer: Vec<String>,
    /// Built-in network (mainnet, mocha, arabica, local): initializes the
    /// home on first start and checks the genesis.
    #[arg(long, env = "CELESTIA_RS_NETWORK")]
    network: Option<String>,
    /// Go `halt-height`: stop before executing this block (0 = never;
    /// default: app.toml).
    #[arg(long = "halt-height")]
    halt_height: Option<u64>,
    /// Go `halt-time` (Unix seconds; default: app.toml).
    #[arg(long = "halt-time")]
    halt_time: Option<u64>,
    /// Go `--unsafe-skip-upgrades`: comma-separated upgrade heights to skip.
    /// Supply the flag again after a restart before the configured height.
    #[arg(
        long = "unsafe-skip-upgrades",
        value_delimiter = ',',
        allow_hyphen_values = true
    )]
    unsafe_skip_upgrades: Vec<i64>,
    /// Stop after committing this height (testing; 0 = run forever).
    #[arg(long = "stop-at-height", default_value_t = 0)]
    stop_at_height: i64,
    /// Fallback `timeout_commit` in ms when the app sets none.
    #[arg(long, default_value_t = 1000)]
    timeout_commit_ms: i64,
    /// P2P listen address (`host:port`; default: config.toml `[p2p] laddr`).
    #[arg(long = "p2p.laddr", alias = "p2p-laddr")]
    p2p_laddr: Option<String>,
    /// Comma-separated `ID@host:port` persistent peers.
    #[arg(long = "p2p.persistent_peers", alias = "persistent-peers")]
    persistent_peers: Option<String>,
    /// Comma-separated `ID@host:port` seeds.
    #[arg(long = "p2p.seeds")]
    seeds: Option<String>,
    /// Address advertised to peers (`host:port`).
    #[arg(long = "p2p.external-address", alias = "p2p-external-address")]
    p2p_external_address: Option<String>,
    /// Allow several peers from one IP (local networks).
    #[arg(long)]
    allow_duplicate_ip: bool,
    /// Node moniker (default: config.toml).
    #[arg(long)]
    moniker: Option<String>,
    /// Disable block sync.
    #[arg(long)]
    no_block_sync: bool,
    /// Comma-separated hex SecretConnection public keys that a TCP remote
    /// signer must use (default: any key serving the consensus key, as in
    /// Go). Do not set it for Horcrux, which makes a new key on every start.
    #[arg(long)]
    priv_validator_signer_keys: Option<String>,
    /// State sync RPC servers (enables state sync on a fresh node;
    /// default: config.toml `[statesync]`).
    #[arg(long, default_value = "")]
    statesync_rpc_servers: String,
    /// State sync trusted height.
    #[arg(long, default_value_t = 0)]
    statesync_trust_height: i64,
    /// State sync trusted header hash (hex).
    #[arg(long, default_value = "")]
    statesync_trust_hash: String,
    /// State sync trusting period in hours.
    #[arg(long, default_value_t = 168)]
    statesync_trust_period_hours: i64,
    /// State sync snapshot discovery time in seconds.
    #[arg(long, default_value_t = 15)]
    statesync_discovery_secs: u64,
    /// Pruning strategy (default, everything, nothing, custom; default:
    /// app.toml).
    #[arg(long)]
    pruning: Option<String>,
    /// Versions kept with `custom` pruning.
    #[arg(long = "pruning-keep-recent")]
    pruning_keep_recent: Option<u64>,
    /// Prune interval with `custom` pruning.
    #[arg(long = "pruning-interval")]
    pruning_interval: Option<u64>,
    /// Minimum block height offset kept in the block store (0 = keep
    /// all; default: app.toml, raised to 3000 like Go).
    #[arg(long = "min-retain-blocks")]
    min_retain_blocks: Option<u64>,
    /// `minimum-gas-prices` (default: app.toml).
    #[arg(long = "minimum-gas-prices")]
    minimum_gas_prices: Option<String>,
    /// State database cache in MiB.
    #[arg(long, default_value_t = 512)]
    db_cache_mib: usize,
    /// celestia-app `--v2-upgrade-height`: the v1 to v2 upgrade height of
    /// a chain without a built-in one (celestia, mocha and arabica have
    /// theirs). Give it again after a restart, as with Go.
    #[arg(long = "v2-upgrade-height")]
    v2_upgrade_height: Option<i64>,
    /// Latest values cached across the IAVL stores, below gas metering
    /// (0 = off).
    #[arg(long = "value-cache-size", default_value_t = multistore::DEFAULT_VALUE_CACHE_SIZE)]
    value_cache_size: usize,
    /// Read every value-cache hit from the tree too and abort on a
    /// difference (also `CELESTIA_VALUE_CACHE_VERIFY=1`).
    #[arg(long = "value-cache-verify")]
    value_cache_verify: bool,
    /// Prometheus listen address (enables metrics; default: config.toml
    /// `[instrumentation]`).
    #[arg(long = "prometheus-listen-addr")]
    prometheus_listen_addr: Option<String>,
    /// Run the embedded Fibre server (`--fibre=false` turns it off;
    /// default: config.toml `[fibre] enable`, off).
    #[arg(
        long,
        env = "CELESTIA_RS_FIBRE",
        num_args = 0..=1,
        require_equals = true,
        default_missing_value = "true",
        value_parser = clap::builder::BoolishValueParser::new()
    )]
    fibre: Option<bool>,
    /// Fibre gRPC listen address, `host:port` (enables the Fibre server;
    /// default: config.toml `[fibre] server_listen_address`, `0.0.0.0:7980`).
    #[arg(
        long = "fibre-listen-address",
        env = "CELESTIA_RS_FIBRE_LISTEN_ADDRESS"
    )]
    fibre_listen_address: Option<String>,
}

#[derive(Args, Debug)]
struct FollowArgs {
    /// Comma-separated RPC servers (`https://host`, `http://host:port`);
    /// the first is the primary, the others are fallbacks and witnesses.
    #[arg(long, value_delimiter = ',', required = true)]
    rpc: Vec<String>,
    /// Expected chain ID.
    #[arg(long = "chain-id")]
    chain_id: Option<String>,
    /// First start: directory holding a Go SDK state-sync snapshot
    /// (`<height>/<format>/<chunk>`, a Go node's `data/snapshots`: format 3,
    /// or format 2 for app versions 1 to 3). If omitted, initialize from
    /// the independently supplied `config/genesis.json`.
    #[arg(long)]
    snapshot: Option<PathBuf>,
    /// New JSONL receipt file; records each executed height after the following
    /// header authenticates its app/results commitments.
    #[arg(long, requires = "receipt_candidate", conflicts_with = "light_only")]
    receipts: Option<PathBuf>,
    /// Full lowercase source commit claimed for receipt identity; bind it to
    /// this executable with a separate clean-source build receipt.
    #[arg(long, requires = "receipts")]
    receipt_candidate: Option<String>,
    /// Snapshot height to restore (default: the highest in `--snapshot`).
    #[arg(long)]
    snapshot_height: Option<u64>,
    /// Independently verified header hash (hex), required for snapshot
    /// bootstrap and `--light-only`.
    #[arg(long, default_value = "")]
    trust_hash: String,
    /// Verify headers only, without executing blocks (light client,
    /// sequential from `--trust-height` to `--stop-at-height` or the tip).
    #[arg(long)]
    light_only: bool,
    /// Trusted height, required with `--light-only`.
    #[arg(long, default_value_t = 0)]
    trust_height: i64,
    /// Light client trusting period in hours.
    #[arg(long, default_value_t = 336)]
    trust_period_hours: i64,
    /// Stop after this height (0 = follow forever). Execution mode also checks
    /// its final results against the next signed header.
    #[arg(long = "stop-at-height", default_value_t = 0)]
    stop_at_height: i64,
    /// Heights fetched ahead in parallel.
    #[arg(long, default_value_t = 24)]
    prefetch: usize,
    /// Skip `ProcessProposal` (block data checks) on every block.
    #[arg(long)]
    no_verify_data: bool,
    /// Compare headers with the witness servers every N heights (0 = never).
    #[arg(long, default_value_t = 100)]
    witness_interval: i64,
    /// Blocks kept in the block store (`min-retain-blocks`; 0 = all).
    #[arg(long, default_value_t = 1000)]
    keep_blocks: u64,
    /// App state versions kept (pruning-keep-recent).
    #[arg(long, default_value_t = 100)]
    pruning_keep_recent: u64,
    /// State database cache in MiB.
    #[arg(long, default_value_t = 512)]
    db_cache_mib: usize,
    /// Write a state-sync snapshot to `<home>/data/snapshots` every N
    /// executed heights (0 = never): format 2 at app versions 1 to 3,
    /// format 3 from app version 4, restorable with `--snapshot`.
    #[arg(long, default_value_t = 0)]
    snapshot_interval: u64,
    /// Snapshots kept (0 = all).
    #[arg(long, default_value_t = 2)]
    snapshot_keep_recent: u32,
    /// Upgrade heights to skip while executing followed blocks.
    #[arg(
        long = "unsafe-skip-upgrades",
        value_delimiter = ',',
        allow_hyphen_values = true
    )]
    unsafe_skip_upgrades: Vec<i64>,
}

#[derive(Args, Debug)]
struct AbciArgs {
    /// Listen address.
    #[arg(long, default_value = "127.0.0.1:26658")]
    addr: String,
    /// Keep state in memory (ignore `--home`).
    #[arg(long)]
    in_memory: bool,
    /// Chain ID for a node bootstrapped by state sync.
    #[arg(long)]
    chain_id: Option<String>,
    /// Versions kept below the latest (pruning-keep-recent).
    #[arg(long, default_value_t = 100)]
    pruning_keep_recent: u64,
    /// Also keep every version divisible by this (0 = none).
    #[arg(long, default_value_t = 0)]
    pruning_keep_every: u64,
    /// Prune every N commits (0 = never prune, archive).
    #[arg(long, default_value_t = 1)]
    pruning_interval: u64,
    /// Decoded IAVL nodes kept in the node cache (about 510 B each).
    #[arg(long, default_value_t = multistore::DEFAULT_NODE_CACHE_SIZE)]
    node_cache_size: usize,
    /// State database backend (`rocksdb` or `redb`).
    #[arg(long, default_value_t = multistore::kvdb::BackendKind::default())]
    db_backend: multistore::kvdb::BackendKind,
    /// State database cache in MiB.
    #[arg(long, default_value_t = 512)]
    db_cache_mib: usize,
    /// Take a state-sync snapshot every N heights (0 = disabled).
    #[arg(long, default_value_t = 0)]
    snapshot_interval: u64,
    /// Number of snapshots kept.
    #[arg(long, default_value_t = 2)]
    snapshot_keep_recent: u32,
    /// Node minimum gas prices for CheckTx (empty: 0.004utia).
    #[arg(long, default_value = "")]
    minimum_gas_prices: String,
    /// `min-retain-blocks` (ResponseCommit.retain_height; 0 = keep all).
    #[arg(long, default_value_t = 0)]
    min_retain_blocks: u64,
    /// Go `halt-height`.
    #[arg(long, default_value_t = 0)]
    halt_height: u64,
    /// celestia-app `--v2-upgrade-height` (see `start`).
    #[arg(long = "v2-upgrade-height")]
    v2_upgrade_height: Option<i64>,
    /// Go `--unsafe-skip-upgrades`: comma-separated upgrade heights to skip.
    #[arg(
        long = "unsafe-skip-upgrades",
        value_delimiter = ',',
        allow_hyphen_values = true
    )]
    unsafe_skip_upgrades: Vec<i64>,
    /// gRPC query server address; empty disables.
    #[arg(long, default_value = "127.0.0.1:9090")]
    grpc_address: String,
    /// REST API address; empty disables.
    #[arg(long, default_value = "127.0.0.1:1317")]
    api_address: String,
    /// celestia-core RPC address for node-backed query services.
    #[arg(long, default_value = "tcp://127.0.0.1:26657")]
    rpc_address: String,
}

#[derive(Args, Debug, Clone)]
struct KeyringArgs {
    /// Keyring backend (test, file; default: client.toml, else test).
    #[arg(long = "keyring-backend")]
    keyring_backend: Option<String>,
    /// Directory holding the keyring (default: the home).
    #[arg(long = "keyring-dir")]
    keyring_dir: Option<PathBuf>,
    /// Output format (text, json).
    #[arg(long, short = 'o', default_value = "text")]
    output: String,
}

#[derive(Subcommand, Debug)]
enum KeysCmd {
    /// Create a key (new mnemonic, `--recover`, or `--pubkey`).
    Add {
        /// Key name.
        name: String,
        /// Read the mnemonic from stdin.
        #[arg(long)]
        recover: bool,
        /// HD account.
        #[arg(long, default_value_t = 0)]
        account: u32,
        /// HD index.
        #[arg(long, default_value_t = 0)]
        index: u32,
        /// Full HD path.
        #[arg(long = "hd-path")]
        hd_path: Option<String>,
        /// Store only this public key (JSON or base64).
        #[arg(long)]
        pubkey: Option<String>,
        /// Do not print the mnemonic.
        #[arg(long = "no-backup")]
        no_backup: bool,
        #[command(flatten)]
        kr: KeyringArgs,
    },
    /// Import an ASCII-armored private key (passphrase from stdin).
    Import {
        /// Key name.
        name: String,
        /// Armor file.
        keyfile: PathBuf,
        #[command(flatten)]
        kr: KeyringArgs,
    },
    /// Import a hex secp256k1 private key.
    ImportHex {
        /// Key name.
        name: String,
        /// Hex private key.
        hex: String,
        #[command(flatten)]
        kr: KeyringArgs,
    },
    /// Export a private key (armored; passphrase from stdin).
    Export {
        /// Key name.
        name: String,
        /// Print the raw hex key instead (needs `--unsafe`).
        #[arg(long = "unarmored-hex")]
        unarmored_hex: bool,
        /// Confirm an unsafe export.
        #[arg(long = "unsafe")]
        unsafe_export: bool,
        #[command(flatten)]
        kr: KeyringArgs,
    },
    /// List keys.
    List {
        /// Names only.
        #[arg(long = "list-names", short = 'n')]
        names: bool,
        #[command(flatten)]
        kr: KeyringArgs,
    },
    /// Show a key.
    Show {
        /// Key name or address.
        name: String,
        /// Address only.
        #[arg(long, short = 'a')]
        address: bool,
        /// Public key only.
        #[arg(long, short = 'p')]
        pubkey: bool,
        /// Bech32 prefix (acc, val, cons).
        #[arg(long, default_value = "acc")]
        bech: String,
        #[command(flatten)]
        kr: KeyringArgs,
    },
    /// Delete a key.
    Delete {
        /// Key name.
        name: String,
        /// Skip the confirmation.
        #[arg(long, short = 'y')]
        yes: bool,
        #[command(flatten)]
        kr: KeyringArgs,
    },
}

#[derive(Subcommand, Debug)]
#[expect(
    clippy::large_enum_variant,
    reason = "clap parses the command once, so the size of the largest variant does not matter"
)]
enum GenesisCmd {
    /// Add an account and its balance to genesis.json.
    #[command(alias = "add-account")]
    AddGenesisAccount {
        /// Address or key name.
        address: String,
        /// Coins, e.g. `1000utia`.
        coins: String,
        /// Add the coins to an existing account.
        #[arg(long)]
        append: bool,
        #[command(flatten)]
        kr: KeyringArgs,
    },
    /// Create a genesis transaction (MsgCreateValidator).
    Gentx {
        /// Key name.
        key: String,
        /// Self-delegation, e.g. `5000000000utia`.
        amount: String,
        /// Chain ID (default: genesis).
        #[arg(long = "chain-id", default_value = "")]
        chain_id: String,
        /// Moniker (default: config.toml).
        #[arg(long, default_value = "")]
        moniker: String,
        /// Commission rate.
        #[arg(long = "commission-rate", default_value = "")]
        commission_rate: String,
        /// Maximum commission rate.
        #[arg(long = "commission-max-rate", default_value = "")]
        commission_max_rate: String,
        /// Maximum daily commission change.
        #[arg(long = "commission-max-change-rate", default_value = "")]
        commission_max_change_rate: String,
        /// Minimum self delegation.
        #[arg(long = "min-self-delegation", default_value = "")]
        min_self_delegation: String,
        /// Public P2P IP for the memo.
        #[arg(long, default_value = "")]
        ip: String,
        /// Public P2P port for the memo.
        #[arg(long = "p2p-port", default_value_t = 26656)]
        p2p_port: u16,
        /// Fees.
        #[arg(long, default_value = "")]
        fees: String,
        /// Gas limit.
        #[arg(long, default_value_t = 200_000)]
        gas: u64,
        /// Output file.
        #[arg(long = "output-document")]
        output_document: Option<PathBuf>,
        #[command(flatten)]
        kr: KeyringArgs,
    },
    /// Collect genesis transactions into genesis.json.
    CollectGentxs {
        /// Directory of gentx files.
        #[arg(long = "gentx-dir")]
        gentx_dir: Option<PathBuf>,
    },
    /// Validate a genesis file (runs InitChain in memory).
    Validate {
        /// Genesis file (default: the home's).
        file: Option<PathBuf>,
    },
}

#[derive(Args, Debug)]
struct TxArgs {
    #[command(subcommand)]
    cmd: TxCmd,
    #[command(flatten)]
    flags: TxFlagArgs,
}

/// Go's `flags.AddTxFlagsToCmd` (the subset the Rust client supports).
#[derive(Args, Debug, Clone, Default)]
struct TxFlagArgs {
    /// Key name or address of the signer.
    #[arg(long, global = true, default_value = "")]
    from: String,
    /// Chain ID.
    #[arg(long = "chain-id", global = true, default_value = "")]
    chain_id: String,
    /// Node RPC address.
    #[arg(long, global = true, default_value = "")]
    node: String,
    /// Fees, e.g. `2000utia`.
    #[arg(long, global = true, default_value = "")]
    fees: String,
    /// Gas prices, e.g. `0.004utia` (fee = ceil(price * gas)).
    #[arg(long = "gas-prices", global = true, default_value = "")]
    gas_prices: String,
    /// Gas limit, or `auto` to simulate (default 200000; PFBs: estimated).
    #[arg(long, global = true, default_value = "")]
    gas: String,
    /// Factor applied to the simulated gas with `--gas auto`.
    #[arg(long = "gas-adjustment", global = true)]
    gas_adjustment: Option<f64>,
    /// Memo (Go: `--note`).
    #[arg(long, alias = "note", global = true, default_value = "")]
    memo: String,
    /// Fee granter.
    #[arg(long = "fee-granter", global = true, default_value = "")]
    fee_granter: String,
    /// Fee payer.
    #[arg(long = "fee-payer", global = true, default_value = "")]
    fee_payer: String,
    /// Broadcast mode (sync, async).
    #[arg(
        long = "broadcast-mode",
        short = 'b',
        global = true,
        default_value = ""
    )]
    broadcast_mode: String,
    /// Print the unsigned tx instead of broadcasting.
    #[arg(long = "generate-only", global = true)]
    generate_only: bool,
    /// Account number (offline signing).
    #[arg(long = "account-number", global = true)]
    account_number: Option<u64>,
    /// Sequence (offline signing).
    #[arg(long, global = true)]
    sequence: Option<u64>,
    /// Wait until the tx is committed.
    #[arg(long, global = true)]
    wait: bool,
    /// Skip confirmation (accepted for Go compatibility; never prompts).
    #[arg(long, short = 'y', global = true)]
    yes: bool,
    /// Keyring backend.
    #[arg(long = "keyring-backend", global = true)]
    keyring_backend: Option<String>,
    /// Keyring directory.
    #[arg(long = "keyring-dir", global = true)]
    keyring_dir: Option<PathBuf>,
    /// Output format (json).
    #[arg(long, short = 'o', global = true, default_value = "json")]
    output: String,
    /// Timeout height.
    #[arg(long = "timeout-height", global = true, default_value_t = 0)]
    timeout_height: u64,
}

impl TxFlagArgs {
    /// `self` with the flags set in `later` (given after an external
    /// subcommand) taking precedence.
    fn merge(self, later: Self) -> Self {
        let s = |a: String, b: String| if b.is_empty() { a } else { b };
        Self {
            from: s(self.from, later.from),
            chain_id: s(self.chain_id, later.chain_id),
            node: s(self.node, later.node),
            fees: s(self.fees, later.fees),
            gas_prices: s(self.gas_prices, later.gas_prices),
            gas: s(self.gas, later.gas),
            gas_adjustment: later.gas_adjustment.or(self.gas_adjustment),
            memo: s(self.memo, later.memo),
            fee_granter: s(self.fee_granter, later.fee_granter),
            fee_payer: s(self.fee_payer, later.fee_payer),
            broadcast_mode: s(self.broadcast_mode, later.broadcast_mode),
            generate_only: self.generate_only || later.generate_only,
            account_number: later.account_number.or(self.account_number),
            sequence: later.sequence.or(self.sequence),
            wait: self.wait || later.wait,
            yes: self.yes || later.yes,
            keyring_backend: later.keyring_backend.or(self.keyring_backend),
            keyring_dir: later.keyring_dir.or(self.keyring_dir),
            output: if later.output == "json" {
                self.output
            } else {
                later.output
            },
            timeout_height: if later.timeout_height == 0 {
                self.timeout_height
            } else {
                later.timeout_height
            },
        }
    }
}

/// `tx <module> <msg> --json <JSON | @file>`: any registered message.
#[derive(Parser, Debug)]
#[command(no_binary_name = true)]
struct GenericTxArgs {
    /// Message name (`multi-send`, `MsgMultiSend`).
    msg: String,
    /// The message's proto3 JSON fields (or `@path` to a file).
    #[arg(long)]
    json: String,
    /// Home directory (when given after the message name).
    #[arg(long)]
    home: Option<PathBuf>,
    #[command(flatten)]
    flags: TxFlagArgs,
}

#[derive(Subcommand, Debug)]
enum TxCmd {
    /// Bank transactions.
    #[command(subcommand)]
    Bank(BankTx),
    /// Staking transactions.
    #[command(subcommand)]
    Staking(StakingTx),
    /// Blob transactions.
    #[command(subcommand)]
    Blob(BlobTx),
    /// Version signalling.
    #[command(subcommand)]
    Signal(SignalTx),
    /// Slashing transactions.
    #[command(subcommand)]
    Slashing(SlashingTx),
    /// Fibre provider registry (`x/valaddr`).
    #[command(subcommand)]
    Valaddr(ValaddrTx),
    /// Any registered message: `tx <module> <msg> --json '<fields>'`.
    #[command(external_subcommand)]
    Generic(Vec<String>),
}

#[derive(Subcommand, Debug)]
enum BankTx {
    /// Send coins: `send <from> <to> <amount>`.
    Send {
        /// Sender key or address.
        from: String,
        /// Recipient address.
        to: String,
        /// Amount, e.g. `1000utia`.
        amount: String,
    },
    /// Any other bank message: `<msg> --json '<fields>'`.
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Subcommand, Debug)]
enum StakingTx {
    /// Delegate to a validator.
    Delegate {
        /// Validator operator address.
        validator: String,
        /// Amount.
        amount: String,
    },
    /// Unbond from a validator: `unbond <validator> <amount>`.
    Unbond {
        /// Validator operator address.
        validator: String,
        /// Amount.
        amount: String,
    },
    /// Redelegate: `redelegate <src-validator> <dst-validator> <amount>`.
    Redelegate {
        /// Source validator operator address.
        src: String,
        /// Destination validator operator address.
        dst: String,
        /// Amount.
        amount: String,
    },
    /// Create a validator from a JSON file (Go's `validator.json` format).
    CreateValidator {
        /// Path to the validator JSON.
        path: PathBuf,
    },
    /// Edit the signer's validator.
    EditValidator {
        /// New moniker.
        #[arg(long = "new-moniker", default_value = "[do-not-modify]")]
        new_moniker: String,
        /// Identity.
        #[arg(long, default_value = "[do-not-modify]")]
        identity: String,
        /// Website.
        #[arg(long, default_value = "[do-not-modify]")]
        website: String,
        /// Security contact.
        #[arg(long = "security-contact", default_value = "[do-not-modify]")]
        security_contact: String,
        /// Details.
        #[arg(long, default_value = "[do-not-modify]")]
        details: String,
        /// New commission rate.
        #[arg(long = "commission-rate", default_value = "")]
        commission_rate: String,
        /// New minimum self delegation.
        #[arg(long = "min-self-delegation", default_value = "")]
        min_self_delegation: String,
    },
    /// Any other staking message: `<msg> --json '<fields>'`.
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Subcommand, Debug)]
enum BlobTx {
    /// Pay for a blob: `pay-for-blob <namespace-id hex> <blob hex>`.
    PayForBlob {
        /// Namespace ID (hex, up to 10 bytes).
        namespace: String,
        /// Blob data (hex).
        blob: String,
    },
}

#[derive(Subcommand, Debug)]
enum SlashingTx {
    /// Unjail the signer's validator.
    Unjail {
        /// The `MsgUnjail` fields instead (`{"validator_addr":"…"}`).
        #[arg(long)]
        json: Option<String>,
    },
    /// Any other slashing message: `<msg> --json '<fields>'`.
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Subcommand, Debug)]
enum ValaddrTx {
    /// Register the Fibre provider host of the signer's validator:
    /// `set-host <host:port> --from <validator-account-key>`.
    SetHost {
        /// Publicly reachable `host:port` of the Fibre server.
        host: String,
    },
    /// Any other valaddr message: `<msg> --json '<fields>'`.
    #[command(external_subcommand)]
    Other(Vec<String>),
}

#[derive(Subcommand, Debug)]
enum SignalTx {
    /// Signal readiness for an app version (validators).
    Signal {
        /// App version.
        version: u64,
    },
    /// Tally the signals and schedule the upgrade.
    TryUpgrade,
}

#[derive(Subcommand, Debug)]
enum ConfigCmd {
    /// Print a config file.
    View {
        /// config, app or client.
        file: String,
    },
    /// Print one value (`p2p.seeds`, `minimum-gas-prices`, …).
    Get {
        /// config, app or client.
        file: String,
        /// Dotted key.
        key: String,
    },
    /// Set one value in place (comments kept).
    Set {
        /// config, app or client.
        file: String,
        /// Dotted key.
        key: String,
        /// New value.
        value: String,
    },
}

#[derive(Subcommand, Debug)]
#[expect(
    clippy::enum_variant_names,
    reason = "variant names give the show-node-id style subcommand names that Go uses"
)]
enum CometCmd {
    /// Print the P2P node ID.
    ShowNodeId,
    /// Print the validator consensus public key.
    ShowValidator,
    /// Print the validator consensus address.
    ShowAddress,
}

fn main() -> anyhow::Result<()> {
    let cli = Cli::parse();
    celestia_rs::version::register_build_info();
    let home = cli.home.clone().unwrap_or_else(util::default_home);
    let files = ConfigFiles::load(&home).ok();
    let level = cli.log_level.clone().unwrap_or_else(|| {
        files
            .as_ref()
            .map(|f| f.string(File::Config, "log_level"))
            .unwrap_or_default()
    });
    let format = cli.log_format.clone().unwrap_or_else(|| {
        files
            .as_ref()
            .map(|f| f.string(File::Config, "log_format"))
            .unwrap_or_default()
    });
    #[cfg(feature = "bridge")]
    let da_rpc = match &cli.command {
        Cmd::Start(args) => {
            args.bridge_rpc_listen.is_some()
                || files
                    .as_ref()
                    .is_some_and(|files| files.value(File::App, "da-bridge.rpc-listen").is_some())
        }
        _ => false,
    };
    #[cfg(feature = "bridge")]
    if da_rpc {
        ops::da_logging::init(&level, &format)?;
    } else {
        ops::init_logging(&level, &format);
    }
    #[cfg(not(feature = "bridge"))]
    ops::init_logging(&level, &format);
    let rt = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()?;
    let res = rt.block_on(async move { dispatch(cli, home).await });
    ops::debug_open_databases();
    rt.shutdown_timeout(std::time::Duration::from_secs(2));
    ops::close_databases_at_exit();
    res
}

#[expect(
    clippy::too_many_lines,
    reason = "one match arm per top-level command, a flat dispatch table"
)]
async fn dispatch(cli: Cli, home: PathBuf) -> anyhow::Result<()> {
    match cli.command {
        Cmd::Init {
            moniker,
            chain_id,
            network,
            overwrite,
            recover,
            no_download,
        } => {
            let network = network.as_deref().map(networks::by_name).transpose()?;
            let recover_mnemonic = if recover {
                Some(util::prompt_password("Enter your bip39 mnemonic")?)
            } else {
                None
            };
            let info = tokio::task::spawn_blocking({
                let home = home.clone();
                move || {
                    init::init(&init::InitOptions {
                        home,
                        moniker,
                        chain_id,
                        network,
                        overwrite,
                        recover_mnemonic,
                        download_genesis: !no_download,
                    })
                }
            })
            .await??;
            init::print_info(&home, &info)
        }
        Cmd::DownloadGenesis { network } => {
            let net = networks::by_name(&network)?;
            let dest = home.join("config").join("genesis.json");
            std::fs::create_dir_all(home.join("config"))?;
            util::out(format!(
                "Downloading genesis file for {} to {}",
                net.chain_id,
                dest.display()
            ));
            tokio::task::spawn_blocking(move || networks::download_genesis(&net, &dest)).await??;
            util::out(format!(
                "Downloaded and verified the genesis file for {}",
                net.chain_id
            ));
            Ok(())
        }
        Cmd::DaLight { .. } => bail!(
            "the stand-alone DA light node was removed from celestia-rs; \
             run Lumina instead: https://github.com/celestiaorg/lumina"
        ),
        #[cfg(feature = "bridge")]
        Cmd::DaAuth { level, ttl_seconds } => {
            util::out(celestia_rs::operator_token(&home, &level, ttl_seconds)?);
            Ok(())
        }
        Cmd::Start(args) => start(&home, *args).await,
        Cmd::Follow(args) => follow(&home, *args).await,
        Cmd::ExportBlocks { out } => node::export_blocks(&home, &out),
        Cmd::CompareSnapshots {
            height,
            format,
            a,
            b,
        } => {
            let c = snapshots::compare_dirs(&a, &b, height, format)?;
            util::out(format!(
                "snapshot {height} format {format}: chunks {} and {}, chunk bytes identical: {}",
                c.chunks.0, c.chunks.1, c.chunk_bytes_identical
            ));
            match c.first_difference {
                None => {
                    util::out(format!("{} items equal, in the same order", c.items));
                    Ok(())
                }
                Some(d) => bail!("first difference: {d}"),
            }
        }
        Cmd::Abci(args) => abci(&home, cli.home.is_some(), *args).await,
        Cmd::Keys(cmd) => keys_cmd(&home, cmd),
        Cmd::Genesis(cmd) => genesis_cmd(&home, cmd),
        Cmd::Tx(args) => tokio::task::spawn_blocking(move || tx_cmd(&home, args)).await?,
        Cmd::Query {
            args, node, height, ..
        } => {
            tokio::task::spawn_blocking(move || {
                client::query_cmd(&home, &node, height, &args).map(|_| ())
            })
            .await?
        }
        Cmd::Status { node } => {
            tokio::task::spawn_blocking(move || client::status(&home, &node).map(|_| ())).await?
        }
        Cmd::DebugBundle {
            output,
            node,
            no_rpc,
            mut log_files,
            journal_unit,
            max_log_bytes,
        } => {
            if log_files.is_empty() && cfg!(target_os = "macos") {
                // The launchd job's StandardOutPath (packaging/macos).
                if let Some(h) = std::env::var_os("HOME") {
                    let log = PathBuf::from(h).join("Library/Logs/celestia-rs.log");
                    if log.is_file() {
                        log_files.push(log);
                    }
                }
            }
            let opts = celestia_rs::debug_bundle::Options {
                home,
                output,
                node,
                rpc: !no_rpc,
                log_files,
                journal_unit: Some(journal_unit).filter(|u| !u.is_empty()),
                max_log_bytes,
            };
            let path =
                tokio::task::spawn_blocking(move || celestia_rs::debug_bundle::create(&opts))
                    .await??;
            util::err(format!(
                "Wrote {}. {}",
                path.display(),
                celestia_rs::debug_bundle::NOTICE
            ));
            util::out(path.display().to_string());
            Ok(())
        }
        Cmd::Config(cmd) => match cmd {
            ConfigCmd::View { file } => {
                util::out(config::view(&home, File::parse(&file)?)?);
                Ok(())
            }
            ConfigCmd::Get { file, key } => {
                util::out(config::get(&home, File::parse(&file)?, &key)?);
                Ok(())
            }
            ConfigCmd::Set { file, key, value } => {
                config::set(&home, File::parse(&file)?, &key, &value)
            }
        },
        Cmd::Version { long } => {
            if long {
                util::out(format!(
                    "name: celestia-rs\nversion: {}\ncommit: {}\nbuild_profile: {}\ntoolchain: {}\nallocator: {}\napp_version: {}\ncompatibility_target: celestia-app v{}, celestia-core v{}",
                    celestia_rs::version::SOFTWARE_VERSION,
                    env!("CELESTIA_RS_GIT_COMMIT"),
                    env!("CELESTIA_RS_BUILD_PROFILE"),
                    env!("CELESTIA_RS_TOOLCHAIN"),
                    celestia_rs::version::ALLOCATOR,
                    app::upgrades::APP_VERSION,
                    app::COMPATIBILITY_VERSION,
                    celestia_rs::version::CORE_COMPATIBILITY_VERSION
                ));
            } else {
                util::out(celestia_rs::version::SOFTWARE_VERSION);
            }
            Ok(())
        }
        Cmd::Rollback {
            height,
            hard,
            force,
        } => {
            let (height, hash) = celestia_rs::rollback::rollback_to_height(
                &home,
                height,
                hard,
                force,
                app_options(&home, None)?,
            )?;
            let subject = if hard {
                "both state and block"
            } else {
                "state"
            };
            util::out(format!(
                "Rolled back {subject} to height {height} and hash {}",
                hex::encode_upper(hash)
            ));
            Ok(())
        }
        Cmd::Migrate(mut opts) => {
            if cli.home.is_none() {
                bail!("migrate needs --home <the Go celestia-appd home>");
            }
            opts.home = home;
            let text = tokio::task::spawn_blocking(move || {
                celestia_rs::migrate::migrate(&opts, &celestia_rs::migrate::RpcTrust)
            })
            .await??;
            util::out(text);
            Ok(())
        }
        Cmd::Export {
            height,
            output_document,
        } => {
            let doc = celestia_rs::export::export(&home, height, app_options(&home, None)?)?;
            let s = util::json_indent(&doc, "  ");
            match output_document {
                Some(p) => {
                    std::fs::write(&p, format!("{s}\n"))?;
                    util::err(format!("exported genesis to {}", p.display()));
                }
                None => util::out(s),
            }
            Ok(())
        }
        Cmd::Comet(cmd) => comet_cmd(&home, cmd),
        Cmd::HybridSync(cmd) => hybrid_cmd(&home, cmd),
    }
}

#[expect(
    clippy::too_many_lines,
    reason = "one match arm per hybrid-sync subcommand, a flat dispatch table"
)]
fn hybrid_cmd(home: &Path, cmd: HybridCmd) -> anyhow::Result<()> {
    use celestia_rs::hybrid;
    let hex_arg = |name: &str, s: &str| ::hex::decode(s.trim()).map_err(|e| anyhow!("{name}: {e}"));
    match cmd {
        HybridCmd::Headers {
            rpc,
            from,
            to,
            out,
            trust_height,
            trust_hash,
            window,
            parallel,
        } => {
            let chain_id = celestia_rs::node::load_genesis(home)?.chain_id;
            let anchor = hybrid::Anchor {
                height: trust_height,
                hash: hex_arg("--trust-hash", &trust_hash)?,
            };
            hybrid::headers(&hybrid::HeadersOptions {
                chain_id,
                rpc: hybrid::split_servers(&rpc),
                anchor,
                from,
                to,
                out,
                window,
                parallel,
            })
        }
        HybridCmd::Apply {
            changesets,
            expected,
            to,
            prune_interval,
            progress,
            allow_unverified,
        } => {
            let s = hybrid::apply(
                &hybrid::ApplyOptions {
                    home: home.to_path_buf(),
                    changesets,
                    expected,
                    to,
                    prune_interval,
                    allow_unverified,
                    progress,
                },
                &app_options(home, None)?,
            )?;
            util::out(format!(
                "application database at height {}: applied {} heights, verified against trusted headers: {}, recorded hash only: {}",
                s.height, s.stats.applied, s.stats.verified, s.stats.recorded_only
            ));
            Ok(())
        }
        HybridCmd::Bootstrap {
            rpc,
            expected,
            trust_height,
            trust_hash,
            trust_period_hours,
        } => {
            let files = ConfigFiles::load(home)?;
            let mut servers = hybrid::split_servers(&rpc);
            if servers.is_empty() {
                servers = files.list(File::Config, "statesync.rpc_servers");
            }
            if servers.is_empty() {
                bail!("need --rpc or config.toml statesync.rpc_servers");
            }
            let trust = if let Some(path) = expected {
                hybrid::BootstrapTrust::Expected(path)
            } else {
                let height = trust_height
                    .unwrap_or_else(|| files.int(File::Config, "statesync.trust_height"));
                let hash = trust_hash
                    .unwrap_or_else(|| files.string(File::Config, "statesync.trust_hash"));
                if height <= 0 || hash.is_empty() {
                    bail!(
                        "need --expected, or --trust-height and --trust-hash (or config.toml [statesync])"
                    );
                }
                let period = match trust_period_hours {
                    Some(h) => h * 3600 * 1_000_000_000,
                    None => {
                        i64::try_from(files.duration_ms(File::Config, "statesync.trust_period"))
                            .unwrap_or(i64::MAX / 1_000_000)
                            * 1_000_000
                    }
                };
                hybrid::BootstrapTrust::LightClient {
                    height,
                    hash: hex_arg("--trust-hash", &hash)?,
                    period,
                }
            };
            let height = hybrid::bootstrap(
                &hybrid::BootstrapOptions {
                    home: home.to_path_buf(),
                    rpc: servers,
                    trust,
                },
                app_options(home, None)?,
            )?;
            util::out(format!(
                "bootstrapped CometBFT at height {height}; start the node to block sync from {}",
                height + 1
            ));
            Ok(())
        }
    }
}

/// App options from app.toml (+ start flags).
fn app_options(home: &Path, args: Option<&StartArgs>) -> anyhow::Result<app::AppOptions> {
    let files = ConfigFiles::load(home)?;
    let mut opts = app::AppOptions::default();
    let mut pruning = config::pruning_options(&files)?;
    if let Some(a) = args {
        if a.pruning.is_some() || a.pruning_keep_recent.is_some() || a.pruning_interval.is_some() {
            let strategy = a.pruning.clone().unwrap_or_else(|| "custom".into());
            pruning = match strategy.as_str() {
                "custom" => multistore::PruningOptions {
                    keep_recent: a.pruning_keep_recent.unwrap_or(pruning.keep_recent),
                    keep_every: 0,
                    interval: a.pruning_interval.unwrap_or(pruning.interval).max(1),
                },
                other => config::pruning_preset(other)
                    .ok_or_else(|| anyhow!("unknown pruning strategy {other:?}"))?,
            };
        }
        opts.db.cache_size = a.db_cache_mib << 20;
        opts.store.value_cache_size = a.value_cache_size;
        opts.store.value_cache_verify |= a.value_cache_verify;
    }
    opts.store.value_cache_verify |=
        std::env::var_os("CELESTIA_VALUE_CACHE_VERIFY").is_some_and(|v| v == "1");
    opts.store.pruning = pruning;
    // Prune storage off the block execution thread (same deletions, same
    // retained versions; a crash before a prune lands leaves a superset).
    opts.store.background_pruning = true;
    if let Ok(n) = usize::try_from(files.int(File::App, "iavl-cache-size"))
        && n > 0
    {
        opts.store.node_cache_size = n;
    }
    if opts.store.node_cache_size < multistore::DEFAULT_NODE_CACHE_SIZE {
        // Homes made before the larger default (or migrated from Go) keep
        // celestia-app's 781250 until the operator edits app.toml.
        tracing::info!(
            configured = opts.store.node_cache_size,
            suggested = multistore::DEFAULT_NODE_CACHE_SIZE,
            "app.toml iavl-cache-size is below the default; a larger node cache executes \
             blocks faster if the memory is available (docs/hardware.md)"
        );
    }
    opts.snapshots = snapshots::SnapshotOptions {
        interval: u64::try_from(files.int(File::App, "state-sync.snapshot-interval")).unwrap_or(0),
        keep_recent: u32::try_from(files.int(File::App, "state-sync.snapshot-keep-recent"))
            .unwrap_or(2),
    };
    let mut min_retain = args
        .and_then(|a| a.min_retain_blocks)
        .unwrap_or_else(|| u64::try_from(files.int(File::App, "min-retain-blocks")).unwrap_or(0));
    // celestia-app `overrideMinRetainBlocks`.
    if min_retain > 0 && min_retain < 3000 {
        tracing::info!(
            configured = min_retain,
            minimum = 3000,
            "Overriding min-retain-blocks to minimum"
        );
        min_retain = 3000;
    }
    opts.node = app::NodeOptions {
        activate_bundled_upgrades: false,
        enable_subspace_queries: files.bool(File::App, "enable-subspace-queries"),
        min_retain_blocks: min_retain,
        halt_height: args
            .and_then(|a| a.halt_height)
            .unwrap_or_else(|| u64::try_from(files.int(File::App, "halt-height")).unwrap_or(0)),
        halt_time: args
            .and_then(|a| a.halt_time)
            .unwrap_or_else(|| u64::try_from(files.int(File::App, "halt-time")).unwrap_or(0)),
        unsafe_skip_upgrades: args
            .map(|a| a.unsafe_skip_upgrades.clone())
            .unwrap_or_default(),
        v2_upgrade_height: args.and_then(|a| a.v2_upgrade_height),
        home: Some(home.to_path_buf()),
    };
    if args.is_some() {
        node::activate_bundled_releases(&mut opts);
    }
    Ok(opts)
}

fn strip_tcp(s: &str) -> String {
    s.trim().trim_start_matches("tcp://").to_owned()
}

/// `start --network`: first-start initialization and genesis checks.
fn prepare_network(home: &Path, name: &str) -> anyhow::Result<()> {
    let net = networks::by_name(name)?;
    let genesis_path = home.join("config").join("genesis.json");
    if net.name == "local" {
        if !genesis_path.exists() {
            celestia_rs::local::setup(home)?;
        }
        return Ok(());
    }
    if !genesis_path.exists() {
        util::err(format!(
            "initializing {} for {} ({})",
            home.display(),
            net.name,
            net.chain_id
        ));
        let info = init::init(&init::InitOptions {
            home: home.to_path_buf(),
            moniker: "celestia-rs".into(),
            chain_id: String::new(),
            network: Some(net),
            overwrite: false,
            recover_mnemonic: None,
            download_genesis: true,
        })?;
        if let Some(n) = info.genesis_note {
            util::err(n);
        }
    }
    let bz = std::fs::read(&genesis_path)?;
    if let Err(e) = networks::verify_genesis(&net, &bz) {
        util::err(format!("{e:#}; downloading the {} genesis", net.name));
        networks::download_genesis(&net, &genesis_path).with_context(|| {
            format!(
                "the genesis in {} is not the {} genesis",
                genesis_path.display(),
                net.name
            )
        })?;
    }
    Ok(())
}

/// App options of the follower: snapshots only when asked (resumable
/// checkpoints of a replay); blocks below `height - keep_blocks` are
/// pruned (the follower does not serve the network, so Go's 3000 floor is
/// moot).
fn follow_app_options(a: &FollowArgs) -> app::AppOptions {
    let mut app = app::AppOptions::default();
    app.store.pruning = multistore::PruningOptions {
        keep_recent: a.pruning_keep_recent,
        keep_every: 0,
        interval: 1,
    };
    app.db.cache_size = a.db_cache_mib << 20;
    app.snapshots = snapshots::SnapshotOptions {
        interval: a.snapshot_interval,
        keep_recent: a.snapshot_keep_recent,
    };
    app.node.min_retain_blocks = a.keep_blocks;
    node::activate_bundled_releases(&mut app);
    app.node
        .unsafe_skip_upgrades
        .clone_from(&a.unsafe_skip_upgrades);
    app
}

async fn follow(home: &Path, a: FollowArgs) -> anyhow::Result<()> {
    anyhow::ensure!(
        !a.light_only || a.unsafe_skip_upgrades.is_empty(),
        "--unsafe-skip-upgrades requires block execution; remove --light-only"
    );
    let app = follow_app_options(&a);
    let trust_hash = if a.trust_hash.is_empty() {
        None
    } else {
        Some(hex::decode(&a.trust_hash).context("--trust-hash")?)
    };
    let shutdown = ops::Shutdown::new();
    ops::install_signal_handlers(&shutdown);
    let trust_period = a.trust_period_hours * 3600 * 1_000_000_000;
    if a.light_only {
        return tokio::task::spawn_blocking(move || {
            celestia_rs::follow::light_only(
                &a.rpc,
                a.chain_id.as_deref(),
                a.trust_height,
                trust_hash,
                trust_period,
                a.stop_at_height,
                &shutdown,
            )
            .map(|_| ())
        })
        .await?;
    }
    let receipts = match (a.receipts, a.receipt_candidate) {
        (Some(path), Some(candidate_commit)) => Some(celestia_rs::follow::FollowReceiptOptions {
            path,
            candidate_commit,
        }),
        (None, None) => None,
        _ => anyhow::bail!("--receipts and --receipt-candidate must be supplied together"),
    };
    let opts = celestia_rs::follow::FollowOptions {
        home: home.to_path_buf(),
        rpc: a.rpc,
        chain_id: a.chain_id,
        snapshot: a.snapshot,
        snapshot_height: a.snapshot_height,
        trust_hash,
        trust_period,
        stop_height: a.stop_at_height,
        prefetch: a.prefetch,
        verify_data: !a.no_verify_data,
        witness_interval: a.witness_interval,
        app,
        shutdown,
    };
    tokio::task::spawn_blocking(move || {
        match receipts {
            Some(receipts) => celestia_rs::follow::follow_with_receipts(&opts, &receipts),
            None => celestia_rs::follow::follow(&opts),
        }
        .map(|_| ())
    })
    .await?
}

#[expect(
    clippy::too_many_lines,
    reason = "maps every start flag onto the node options in one place"
)]
async fn start(home: &Path, a: StartArgs) -> anyhow::Result<()> {
    if let Some(n) = &a.network {
        let (home, n) = (home.to_path_buf(), n.clone());
        tokio::task::spawn_blocking(move || prepare_network(&home, &n)).await??;
    }
    ops::check_open_files();
    let files = ConfigFiles::load(home)?;
    let configured = files.has_config_toml();
    let cfg = |k: &str| files.string(File::Config, k);
    let list = |flag: &Option<String>, key: &str| -> Vec<String> {
        match flag {
            Some(f) => config::split_list(f),
            None if configured => files.list(File::Config, key),
            None => Vec::new(),
        }
    };
    let mut opts = node::StartOptions::new(
        home.to_path_buf(),
        a.stop_at_height,
        consensus::ConsensusConfig {
            timeout_commit: a.timeout_commit_ms * 1_000_000,
            // Go's `[consensus] double_sign_check_height`: refuse to start
            // when our key signed one of the last N committed blocks.
            double_sign_check_height: if configured {
                files.int(File::Config, "consensus.double_sign_check_height")
            } else {
                0
            },
            ..consensus::ConsensusConfig::default()
        },
    );
    #[cfg(feature = "bridge")]
    {
        opts.bridge_rpc_listen = match a.bridge_rpc_listen {
            Some(addr) => Some(addr),
            None => files
                .value(File::App, "da-bridge.rpc-listen")
                .map(|value| {
                    value
                        .as_str()
                        .context("da-bridge.rpc-listen must be a socket address string")?
                        .parse()
                        .context("invalid da-bridge.rpc-listen")
                })
                .transpose()?,
        };
        opts.bridge_archival = a.bridge_archival;
        if !a.bridge_archival {
            opts.bridge_retention_hours = match a.bridge_retention_hours {
                Some(hours) => Some(hours),
                None => files
                    .value(File::App, "da-bridge.retention-hours")
                    .map(|value| {
                        value
                            .as_integer()
                            .and_then(|hours| u64::try_from(hours).ok())
                            .filter(|hours| *hours > 0)
                            .context("da-bridge.retention-hours must be a positive integer")
                    })
                    .transpose()?,
            };
        }
        let mut signers = a.bridge_signer.iter().cloned();
        opts.bridge_signer = signers.next();
        opts.bridge_additional_signers = signers.collect();
    }
    #[cfg(feature = "bridge-p2p")]
    {
        opts.bridge_listeners = if a.bridge_p2p_listen.is_empty() {
            files
                .value(File::App, "da-bridge.p2p-listen")
                .map(|value| {
                    value
                        .as_array()
                        .context("da-bridge.p2p-listen must be an array of addresses")?
                        .iter()
                        .map(|addr| {
                            node::parse_bridge_listener(
                                addr.as_str().context("DA listener must be a string")?,
                            )
                            .context("invalid da-bridge.p2p-listen")
                        })
                        .collect::<anyhow::Result<Vec<_>>>()
                })
                .transpose()?
                .unwrap_or_default()
        } else {
            a.bridge_p2p_listen.clone()
        };
        opts.bridge_bootstrap.clone_from(&a.bridge_bootstrap);
        opts.bridge_announce.clone_from(&a.bridge_announce);
        opts.bridge_no_announce.clone_from(&a.bridge_no_announce);
    }
    opts.mempool = config::mempool_options(&files)?;
    opts.fibre = celestia_rs::fibre::options(
        &files,
        &celestia_rs::fibre::FibreFlags {
            enable: a.fibre,
            listen_address: a.fibre_listen_address.clone(),
        },
    )?;
    opts.priv_validator_laddr = cfg("priv_validator_laddr");
    opts.priv_validator_signer_keys = signer_keys(a.priv_validator_signer_keys.as_deref())?;
    opts.block_sync = !a.no_block_sync;
    opts.discard_abci_responses = files.bool(File::Config, "storage.discard_abci_responses");
    let laddr = match &a.p2p_laddr {
        Some(l) => strip_tcp(l),
        None if configured => strip_tcp(&cfg("p2p.laddr")),
        None => String::new(),
    };
    if !laddr.is_empty() {
        let ext = a
            .p2p_external_address
            .clone()
            .unwrap_or_else(|| strip_tcp(&cfg("p2p.external_address")));
        opts.p2p = Some(celestia_rs::net::P2pOptions {
            laddr,
            persistent_peers: list(&a.persistent_peers, "p2p.persistent_peers"),
            seeds: list(&a.seeds, "p2p.seeds"),
            external_address: (!ext.is_empty()).then_some(ext),
            moniker: a.moniker.clone().unwrap_or_else(|| {
                let m = cfg("moniker");
                if m.is_empty() {
                    "celestia-rs".into()
                } else {
                    m
                }
            }),
            allow_duplicate_ip: a.allow_duplicate_ip
                || (configured && files.bool(File::Config, "p2p.allow_duplicate_ip")),
            pex: configured && files.bool(File::Config, "p2p.pex"),
            seed_mode: configured && files.bool(File::Config, "p2p.seed_mode"),
            addr_book_strict: files.bool(File::Config, "p2p.addr_book_strict"),
            max_inbound: usize::try_from(files.int(File::Config, "p2p.max_num_inbound_peers"))
                .unwrap_or(0),
            max_outbound: usize::try_from(files.int(File::Config, "p2p.max_num_outbound_peers"))
                .unwrap_or(0),
            unconditional_peer_ids: files.list(File::Config, "p2p.unconditional_peer_ids"),
            private_peer_ids: files.list(File::Config, "p2p.private_peer_ids"),
            send_rate: files.int(File::Config, "p2p.send_rate"),
            recv_rate: files.int(File::Config, "p2p.recv_rate"),
        });
    }
    let mut rpc_servers = config::split_list(&a.statesync_rpc_servers);
    let (mut trust_height, mut trust_hash, mut trust_period_ms, mut discovery_ms) = (
        a.statesync_trust_height,
        a.statesync_trust_hash.clone(),
        u64::try_from(a.statesync_trust_period_hours).unwrap_or(168) * 3_600_000,
        a.statesync_discovery_secs * 1000,
    );
    if rpc_servers.is_empty() && configured && files.bool(File::Config, "statesync.enable") {
        rpc_servers = files.list(File::Config, "statesync.rpc_servers");
        trust_height = files.int(File::Config, "statesync.trust_height");
        trust_hash = cfg("statesync.trust_hash");
        trust_period_ms = files.duration_ms(File::Config, "statesync.trust_period");
        discovery_ms = files.duration_ms(File::Config, "statesync.discovery_time");
    }
    if !rpc_servers.is_empty() {
        opts.state_sync = Some(celestia_rs::sync::StateSyncOptions {
            rpc_servers,
            trust_height,
            trust_hash: ::hex::decode(&trust_hash)
                .map_err(|e| anyhow!("statesync trust hash: {e}"))?,
            trust_period: i64::try_from(trust_period_ms).unwrap_or(i64::MAX) * 1_000_000,
            discovery_time: std::time::Duration::from_millis(discovery_ms),
        });
    }
    opts.app = app_options(home, Some(&a))?;
    let mgp = a
        .minimum_gas_prices
        .clone()
        .unwrap_or_else(|| files.string(File::App, "minimum-gas-prices"));
    opts.min_gas_price = utia_min_gas_price(&mgp)?;
    let prom = match &a.prometheus_listen_addr {
        Some(l) => Some(l.clone()),
        None if configured && files.bool(File::Config, "instrumentation.prometheus") => {
            Some(cfg("instrumentation.prometheus_listen_addr"))
        }
        None => None,
    };
    opts.metrics = prom.map(|laddr| node::MetricsOptions {
        laddr,
        namespace: cfg("instrumentation.namespace"),
    });
    ops::install_signal_handlers(&opts.shutdown);
    tracing::info!(
        home = %home.display(),
        pruning = ?opts.app.store.pruning,
        min_retain_blocks = opts.app.node.min_retain_blocks,
        discard_abci_responses = opts.discard_abci_responses,
        halt_height = opts.app.node.halt_height,
        halt_time = opts.app.node.halt_time,
        unsafe_skip_upgrades = ?opts.app.node.unsafe_skip_upgrades,
        "starting node"
    );
    let res = tokio::task::spawn_blocking(move || node::start(&opts)).await?;
    if res.is_ok() {
        tracing::info!("node stopped");
    }
    res
}

async fn abci(home: &Path, home_given: bool, a: AbciArgs) -> anyhow::Result<()> {
    app::comet::set_rpc_address((!a.rpc_address.is_empty()).then_some(a.rpc_address.clone()));
    let node_options = app::NodeOptions {
        activate_bundled_upgrades: false,
        enable_subspace_queries: home_given
            && ConfigFiles::load(home)?.bool(File::App, "enable-subspace-queries"),
        min_retain_blocks: a.min_retain_blocks,
        halt_height: a.halt_height,
        halt_time: 0,
        unsafe_skip_upgrades: a.unsafe_skip_upgrades.clone(),
        home: (!a.in_memory && home_given).then(|| home.to_path_buf()),
        v2_upgrade_height: a.v2_upgrade_height,
    };
    let mut app = if !home_given || a.in_memory {
        let mut app = app::App::new();
        app.set_node_options(node_options);
        app
    } else {
        let mut options = app::AppOptions {
            chain_id: a.chain_id.clone(),
            ..app::AppOptions::default()
        };
        options.store.pruning = multistore::PruningOptions {
            keep_recent: a.pruning_keep_recent,
            keep_every: a.pruning_keep_every,
            interval: a.pruning_interval,
        };
        options.store.node_cache_size = a.node_cache_size;
        options.db.backend = a.db_backend;
        options.db.cache_size = a.db_cache_mib << 20;
        options.snapshots = snapshots::SnapshotOptions {
            interval: a.snapshot_interval,
            keep_recent: a.snapshot_keep_recent,
        };
        node::apply_local_genesis(home, &mut options)?;
        options.node = node_options;
        let app = app::App::open_with(home, options)
            .map_err(|e| anyhow!("open {}: {}", home.display(), e.log))?;
        let info = app.info();
        tracing::info!(
            home = %home.display(),
            height = info.last_block_height,
            app_hash = %hex::encode_upper(&info.last_block_app_hash),
            "loaded persistent state"
        );
        app
    };
    app.set_node_min_gas_price(utia_min_gas_price(&a.minimum_gas_prices)?);
    let state_db = app.multistore().root().backend().cloned();
    let listener = tokio::net::TcpListener::bind(&a.addr).await?;
    let app = Arc::new(app::AbciApp::new(app));
    if !a.grpc_address.is_empty() {
        let addr: std::net::SocketAddr = a.grpc_address.parse()?;
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            if let Err(e) = api_server::serve_grpc(addr, app).await {
                tracing::error!(error = %e, "gRPC server failed");
            }
        });
    }
    if !a.api_address.is_empty() {
        let addr: std::net::SocketAddr = a.api_address.parse()?;
        let app = Arc::clone(&app);
        tokio::spawn(async move {
            if let Err(e) = api_server::serve_rest(addr, app).await {
                tracing::error!(error = %e, "REST API failed");
            }
        });
    }
    // On SIGTERM / SIGINT write the memtables out before exiting, so the
    // next start does not replay the WAL.
    let shutdown = async {
        #[cfg(unix)]
        if let Ok(mut term) =
            tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
        {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                _ = term.recv() => {}
            }
            return;
        }
        let _ = tokio::signal::ctrl_c().await;
    };
    tokio::select! {
        res = abci_server::serve(listener, app) => res,
        () = shutdown => {
            tracing::info!("shutting down (flushing state)");
            if let Some(db) = state_db {
                db.flush().map_err(|e| anyhow!("flush state: {e}"))?;
            }
            Ok(())
        }
    }
}

fn keyring_for(home: &Path, kr: &KeyringArgs) -> anyhow::Result<keyring::Keyring> {
    let backend = keys::backend(home, kr.keyring_backend.as_deref())?;
    Ok(keys::open(home, kr.keyring_dir.as_deref(), backend))
}

fn keys_cmd(home: &Path, cmd: KeysCmd) -> anyhow::Result<()> {
    match cmd {
        KeysCmd::Add {
            name,
            recover,
            account,
            index,
            hd_path,
            pubkey,
            no_backup,
            kr,
        } => keys::add(
            &mut keyring_for(home, &kr)?,
            &keys::AddOptions {
                name,
                recover,
                account,
                index,
                hd_path,
                pubkey,
                no_backup,
                output: kr.output,
            },
        ),
        KeysCmd::Import { name, keyfile, kr } => {
            keys::import(&mut keyring_for(home, &kr)?, &name, &keyfile)
        }
        KeysCmd::ImportHex { name, hex, kr } => {
            keys::import_hex(&mut keyring_for(home, &kr)?, &name, &hex)
        }
        KeysCmd::Export {
            name,
            unarmored_hex,
            unsafe_export,
            kr,
        } => {
            if unarmored_hex && !unsafe_export {
                bail!("--unarmored-hex requires --unsafe");
            }
            keys::export(&mut keyring_for(home, &kr)?, &name, unarmored_hex)
        }
        KeysCmd::List { names, kr } => keys::list(&mut keyring_for(home, &kr)?, &kr.output, names),
        KeysCmd::Show {
            name,
            address,
            pubkey,
            bech,
            kr,
        } => keys::show(
            &mut keyring_for(home, &kr)?,
            &name,
            &keys::ShowOptions {
                address,
                pubkey,
                bech,
                output: kr.output,
            },
        ),
        KeysCmd::Delete { name, yes, kr } => keys::delete(&mut keyring_for(home, &kr)?, &name, yes),
    }
}

fn genesis_cmd(home: &Path, cmd: GenesisCmd) -> anyhow::Result<()> {
    let gfile = home.join("config").join("genesis.json");
    match cmd {
        GenesisCmd::AddGenesisAccount {
            address,
            coins,
            append,
            kr,
        } => {
            let addr = if address.starts_with(keys::ACC_PREFIX) {
                address
            } else {
                let mut k = keyring_for(home, &kr)?;
                keys::find(&mut k, &address)?.bech32(keys::ACC_PREFIX)
            };
            genesis::add_genesis_account(&gfile, &addr, &coins, append)
        }
        GenesisCmd::Gentx {
            key,
            amount,
            chain_id,
            moniker,
            commission_rate,
            commission_max_rate,
            commission_max_change_rate,
            min_self_delegation,
            ip,
            p2p_port,
            fees,
            gas,
            output_document,
            kr,
        } => {
            let mut k = keyring_for(home, &kr)?;
            let key = keys::find(&mut k, &key)?;
            let out = genesis::gentx(
                &genesis::GentxOptions {
                    home: home.to_path_buf(),
                    amount,
                    chain_id,
                    moniker,
                    commission_rate,
                    commission_max_rate,
                    commission_max_change_rate,
                    min_self_delegation,
                    details: Default::default(),
                    ip,
                    p2p_port,
                    fee: celestia_rs::txs::FeeOptions {
                        fees,
                        gas,
                        ..Default::default()
                    },
                    output_document,
                },
                &key,
            )?;
            util::err(format!(
                "Genesis transaction written to \"{}\"",
                out.display()
            ));
            Ok(())
        }
        GenesisCmd::CollectGentxs { gentx_dir } => {
            let peers = genesis::collect_gentxs(home, gentx_dir.as_deref())?;
            let g = genesis::read(&gfile)?;
            let info = serde_json::json!({
                "moniker": ConfigFiles::load(home)?.string(File::Config, "moniker"),
                "chain_id": g["chain_id"],
                "node_id": celestia_rs::net::node_key(home)?.id().to_string(),
                "gentxs_dir": gentx_dir.unwrap_or_else(|| home.join("config").join("gentx")),
                "persistent_peers": peers,
            });
            util::err(util::json_indent(&info, " "));
            Ok(())
        }
        GenesisCmd::Validate { file } => {
            let path = file.unwrap_or(gfile);
            let n = genesis::validate(&path)?;
            if n == 0 {
                util::err("note: the genesis has no validators yet (no gentxs collected)");
            }
            util::out(format!(
                "File at {} is a valid genesis file",
                path.display()
            ));
            Ok(())
        }
    }
}

fn tx_flags(a: TxFlagArgs) -> anyhow::Result<client::TxFlags> {
    let (gas, gas_auto) = match a.gas.trim() {
        "" => (0, false),
        "auto" => (0, true),
        g => (
            g.parse::<u64>()
                .map_err(|_| anyhow!("gas must be either integer or \"auto\""))?,
            false,
        ),
    };
    Ok(client::TxFlags {
        from: a.from,
        chain_id: a.chain_id,
        node: a.node,
        keyring_backend: a.keyring_backend,
        keyring_dir: a.keyring_dir,
        fee: celestia_rs::txs::FeeOptions {
            fees: a.fees,
            gas_prices: a.gas_prices,
            gas,
            gas_auto,
            gas_adjustment: a.gas_adjustment,
            granter: a.fee_granter,
            payer: a.fee_payer,
        },
        memo: a.memo,
        broadcast_mode: a.broadcast_mode,
        generate_only: a.generate_only,
        account_number: a.account_number,
        sequence: a.sequence,
        wait: a.wait,
        timeout_height: a.timeout_height,
    })
}

#[expect(
    clippy::too_many_lines,
    reason = "one match arm per tx subcommand, a flat dispatch table"
)]
fn tx_cmd(home: &Path, a: TxArgs) -> anyhow::Result<()> {
    let need_from = |f: &client::TxFlags| -> anyhow::Result<()> {
        if f.from.is_empty() {
            bail!("--from is required");
        }
        Ok(())
    };
    let generic = match &a.cmd {
        TxCmd::Generic(args) => Some(args.clone()),
        TxCmd::Bank(BankTx::Other(args)) => Some(
            std::iter::once("bank".to_owned())
                .chain(args.iter().cloned())
                .collect(),
        ),
        TxCmd::Staking(StakingTx::Other(args)) => Some(
            std::iter::once("staking".to_owned())
                .chain(args.iter().cloned())
                .collect(),
        ),
        TxCmd::Slashing(SlashingTx::Other(args)) => Some(
            std::iter::once("slashing".to_owned())
                .chain(args.iter().cloned())
                .collect(),
        ),
        TxCmd::Valaddr(ValaddrTx::Other(args)) => Some(
            std::iter::once("valaddr".to_owned())
                .chain(args.iter().cloned())
                .collect(),
        ),
        _ => None,
    };
    if let Some(args) = generic {
        let [module, rest @ ..] = args.as_slice() else {
            bail!("usage: tx <module> <msg> --json <fields>");
        };
        let g = GenericTxArgs::try_parse_from(rest).map_err(|e| anyhow!("{e}"))?;
        let f = tx_flags(a.flags.merge(g.flags))?;
        need_from(&f)?;
        let home = g.home.as_deref().unwrap_or(home);
        client::generic_json(home, &f, module, &g.msg, &g.json)?;
        return Ok(());
    }
    let mut f = tx_flags(a.flags)?;
    match a.cmd {
        TxCmd::Bank(BankTx::Send { from, to, amount }) => {
            f.from = from;
            client::bank_send(home, &f, &to, &amount)?;
        }
        TxCmd::Staking(StakingTx::Delegate { validator, amount }) => {
            need_from(&f)?;
            client::staking_delegate(home, &f, &validator, &amount)?;
        }
        TxCmd::Staking(StakingTx::Unbond { validator, amount }) => {
            need_from(&f)?;
            client::staking_unbond(home, &f, &validator, &amount)?;
        }
        TxCmd::Staking(StakingTx::Redelegate { src, dst, amount }) => {
            need_from(&f)?;
            client::staking_redelegate(home, &f, &src, &dst, &amount)?;
        }
        TxCmd::Staking(StakingTx::CreateValidator { path }) => {
            need_from(&f)?;
            client::staking_create_validator(home, &f, &path)?;
        }
        TxCmd::Staking(StakingTx::EditValidator {
            new_moniker,
            identity,
            website,
            security_contact,
            details,
            commission_rate,
            min_self_delegation,
        }) => {
            need_from(&f)?;
            client::staking_edit_validator(
                home,
                &f,
                &client::EditValidator {
                    description: [new_moniker, identity, website, security_contact, details],
                    commission_rate,
                    min_self_delegation,
                },
            )?;
        }
        TxCmd::Blob(BlobTx::PayForBlob { namespace, blob }) => {
            need_from(&f)?;
            client::pay_for_blob(home, &f, &namespace, &blob)?;
        }
        TxCmd::Signal(SignalTx::Signal { version }) => {
            need_from(&f)?;
            client::signal_version(home, &f, version)?;
        }
        TxCmd::Signal(SignalTx::TryUpgrade) => {
            need_from(&f)?;
            client::try_upgrade(home, &f)?;
        }
        TxCmd::Slashing(SlashingTx::Unjail { json }) => {
            need_from(&f)?;
            match json {
                Some(j) => client::generic_json(home, &f, "slashing", "unjail", &j)?,
                None => client::slashing_unjail(home, &f)?,
            };
        }
        TxCmd::Valaddr(ValaddrTx::SetHost { host }) => {
            need_from(&f)?;
            client::valaddr_set_host(home, &f, &host)?;
        }
        TxCmd::Generic(_)
        | TxCmd::Bank(BankTx::Other(_))
        | TxCmd::Staking(StakingTx::Other(_))
        | TxCmd::Slashing(SlashingTx::Other(_))
        | TxCmd::Valaddr(ValaddrTx::Other(_)) => {
            unreachable!("handled above")
        }
    }
    Ok(())
}

fn comet_cmd(home: &Path, cmd: CometCmd) -> anyhow::Result<()> {
    let pv_key = || -> anyhow::Result<privval::FilePvKey> {
        let p = home.join("config").join("priv_validator_key.json");
        privval::FilePvKey::from_json(
            &std::fs::read(&p).with_context(|| format!("read {}", p.display()))?,
        )
        .map_err(|e| anyhow!("{e}"))
    };
    match cmd {
        CometCmd::ShowNodeId => {
            util::out(celestia_rs::net::node_key(home)?.id().to_string());
        }
        CometCmd::ShowValidator => {
            use base64::Engine as _;
            let k = pv_key()?;
            util::out(format!(
                "{{\"@type\":\"/cosmos.crypto.ed25519.PubKey\",\"key\":\"{}\"}}",
                base64::engine::general_purpose::STANDARD.encode(k.pub_key)
            ));
        }
        CometCmd::ShowAddress => {
            let k = pv_key()?;
            util::out(
                encoding::bech32::encode(keys::CONS_PREFIX, &k.address)
                    .map_err(|e| anyhow!("{e}"))?,
            );
        }
    }
    Ok(())
}

/// `ctx.MinGasPrices().AmountOf("utia")` for a `DecCoins` config string;
/// `None` when unset.
fn utia_min_gas_price(s: &str) -> anyhow::Result<Option<math::LegacyDec>> {
    let s = s.trim();
    if s.is_empty() {
        return Ok(None);
    }
    let mut amount = "0"
        .parse::<math::LegacyDec>()
        .map_err(|e| anyhow!("{e:?}"))?;
    for coin in s.split(',') {
        let coin = coin.trim();
        let split = coin
            .find(|c: char| c.is_ascii_alphabetic())
            .ok_or_else(|| anyhow!("invalid decimal coin {coin}"))?;
        if &coin[split..] == "utia" {
            amount = coin[..split]
                .parse()
                .map_err(|e| anyhow!("invalid decimal coin {coin}: {e:?}"))?;
        }
    }
    Ok(Some(amount))
}

/// Parses `--priv-validator-signer-keys`: comma-separated 32-byte hex keys.
fn signer_keys(flag: Option<&str>) -> anyhow::Result<Vec<[u8; 32]>> {
    flag.unwrap_or_default()
        .split(',')
        .map(str::trim)
        .filter(|k| !k.is_empty())
        .map(|k| {
            hex::decode(k)
                .ok()
                .and_then(|b| <[u8; 32]>::try_from(b).ok())
                .ok_or_else(|| {
                    anyhow::anyhow!("--priv-validator-signer-keys: {k:?} is not a 32-byte hex key")
                })
        })
        .collect()
}

#[cfg(test)]
mod cli_tests {
    use super::*;

    #[test]
    fn signer_keys_parse_hex_lists() {
        assert!(signer_keys(None).unwrap().is_empty());
        let a = "11".repeat(32);
        let b = "22".repeat(32);
        assert_eq!(
            signer_keys(Some(&format!("{a}, {b}"))).unwrap(),
            vec![[0x11; 32], [0x22; 32]]
        );
        assert!(signer_keys(Some("abcd")).is_err());
    }

    #[test]
    fn bridge_listener_requires_build_and_runtime_opt_in() {
        let explicit = Cli::try_parse_from([
            "celestia-rs",
            "start",
            "--bridge-rpc-listen",
            "127.0.0.1:32658",
        ]);
        assert_eq!(explicit.is_ok(), cfg!(feature = "bridge"));
        #[cfg(feature = "bridge")]
        {
            let cli = Cli::try_parse_from(["celestia-rs", "start"]).unwrap();
            assert!(matches!(cli.command, Cmd::Start(args) if args.bridge_rpc_listen.is_none()));
        }
    }

    fn fibre_flags(args: &[&str]) -> (Option<bool>, Option<String>) {
        let cli = Cli::try_parse_from(["celestia-rs", "start"].iter().chain(args)).unwrap();
        let Cmd::Start(a) = cli.command else {
            panic!("not start")
        };
        (a.fibre, a.fibre_listen_address)
    }

    #[test]
    fn fibre_flags_override_the_file() {
        // The environment variables are unset in tests (clap reads them
        // when the flags are absent).
        assert_eq!(fibre_flags(&[]), (None, None));
        assert_eq!(fibre_flags(&["--fibre"]), (Some(true), None));
        assert_eq!(fibre_flags(&["--fibre=false"]), (Some(false), None));
        assert_eq!(
            fibre_flags(&["--fibre-listen-address", "127.0.0.1:7981"]),
            (None, Some("127.0.0.1:7981".into()))
        );
        // `--fibre` takes no separate value: the next word stays a flag.
        assert_eq!(
            fibre_flags(&["--fibre", "--fibre-listen-address", ":1"]),
            (Some(true), Some(":1".into()))
        );
        assert!(Cli::try_parse_from(["celestia-rs", "start", "--fibre=maybe"]).is_err());
    }

    #[test]
    fn valaddr_set_host_parses() {
        let cli = Cli::try_parse_from([
            "celestia-rs",
            "tx",
            "valaddr",
            "set-host",
            "203.0.113.7:7980",
            "--from",
            "validator",
        ])
        .unwrap();
        let Cmd::Tx(t) = cli.command else {
            panic!("not tx")
        };
        assert!(
            matches!(t.cmd, TxCmd::Valaddr(ValaddrTx::SetHost { ref host }) if host == "203.0.113.7:7980")
        );
        assert_eq!(t.flags.from, "validator");
    }

    #[test]
    fn migrate_flags() {
        let args = "celestia-rs migrate --go-node-stopped --statesync-rpc https://a:443,https://b";
        let cli = Cli::try_parse_from(args.split(' ')).unwrap();
        let Cmd::Migrate(o) = cli.command else {
            panic!("not migrate");
        };
        assert!(o.go_node_stopped);
        assert!(!o.dry_run);
        assert!(!o.not_a_validator);
        assert_eq!(o.statesync_rpc, ["https://a:443", "https://b"]);
    }

    #[test]
    fn follow_snapshot_flags() {
        let parse = |args: &str| {
            let cli = Cli::try_parse_from(args.split(' ')).unwrap();
            let Cmd::Follow(a) = cli.command else {
                panic!("not follow");
            };
            follow_app_options(&a).snapshots
        };
        let off = parse("celestia-rs follow --rpc http://a");
        assert_eq!((off.interval, off.keep_recent), (0, 2));
        let on = parse(
            "celestia-rs follow --rpc http://a --snapshot-interval 10000 --snapshot-keep-recent 0",
        );
        assert_eq!((on.interval, on.keep_recent), (10_000, 0));
    }

    /// `follow` executes every block in-process like `start`, so it also
    /// switches to a bundled release at its upgrade instead of halting;
    /// `abci` leaves the switch to cosmovisor.
    #[test]
    fn follow_and_start_activate_bundled_releases() {
        let Cmd::Follow(a) = Cli::try_parse_from(["celestia-rs", "follow", "--rpc", "http://a"])
            .expect("parse CLI")
            .command
        else {
            panic!("not follow");
        };
        assert!(follow_app_options(&a).node.activate_bundled_upgrades);
        let home = tempfile::tempdir().expect("tempdir");
        let Cmd::Start(a) = Cli::try_parse_from(["celestia-rs", "start"])
            .expect("parse CLI")
            .command
        else {
            panic!("not start");
        };
        let opts = app_options(home.path(), Some(&a)).expect("app options");
        assert!(opts.node.activate_bundled_upgrades);
    }

    fn skip_heights(args: &[&str]) -> Vec<i64> {
        let cli = Cli::try_parse_from(args).expect("parse CLI");
        match cli.command {
            Cmd::Start(args) => args.unsafe_skip_upgrades,
            Cmd::Abci(args) => args.unsafe_skip_upgrades,
            Cmd::Follow(args) => args.unsafe_skip_upgrades,
            other => panic!("unexpected command: {other:?}"),
        }
    }

    /// celestia-app's `--v2-upgrade-height` reaches the app (start and
    /// abci); without it the chain's default applies (None).
    #[test]
    fn v2_upgrade_height_reaches_the_app_options() {
        let home = tempfile::tempdir().expect("tempdir");
        let start = |args: &[&str]| {
            let Cmd::Start(a) = Cli::try_parse_from(args).expect("parse CLI").command else {
                panic!("not start");
            };
            app_options(home.path(), Some(&a)).expect("app options")
        };
        let opts = start(&["celestia-rs", "start", "--v2-upgrade-height", "1200"]);
        assert_eq!(opts.node.v2_upgrade_height, Some(1200));
        let opts = start(&["celestia-rs", "start"]);
        assert_eq!(opts.node.v2_upgrade_height, None);
        let Cmd::Abci(a) = Cli::try_parse_from([
            "celestia-rs",
            "abci",
            "--in-memory",
            "--v2-upgrade-height",
            "77",
        ])
        .expect("parse CLI")
        .command
        else {
            panic!("not abci");
        };
        assert_eq!(a.v2_upgrade_height, Some(77));
    }

    #[test]
    fn unsafe_skip_upgrades_accepts_go_compatible_lists() {
        assert_eq!(
            skip_heights(&[
                "celestia-rs",
                "start",
                "--unsafe-skip-upgrades",
                "9,12",
                "--unsafe-skip-upgrades",
                "-7,9",
                "--halt-height",
                "44",
            ]),
            [9, 12, -7, 9]
        );
        assert_eq!(
            skip_heights(&[
                "celestia-rs",
                "abci",
                "--in-memory",
                "--unsafe-skip-upgrades",
                "20,21",
            ]),
            [20, 21]
        );
        assert_eq!(
            skip_heights(&[
                "celestia-rs",
                "follow",
                "--rpc",
                "http://127.0.0.1:26657",
                "--unsafe-skip-upgrades",
                "30",
                "--unsafe-skip-upgrades",
                "31",
            ]),
            [30, 31]
        );
    }
}
