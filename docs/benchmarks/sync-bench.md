# Block sync benchmark

`sync_bench` measures how fast a node block-syncs a fixed window of real
mainnet blocks over p2p. It runs the same path as `celestia-rs start`
during block sync:

- TCP and SecretConnection.
- The block sync pool and reactor.
- Look-ahead verification (part set, `VerifyCommit`, data root).
- The block writer.
- Execution, commit and pruning.

[`replay_bench`](block-execution-2026-11.md) times execution only. Use
`sync_bench` when a cost may sit outside execution: block download, peer
choice, verification or block saving.

## What it runs

`crates/tier-5-node/celestia-rs/examples/sync_bench.rs` runs both sides in
one process:

- **Synced node.** A copy of a stopped node home at height `H`. It is
  opened as `start` opens it (app, block and state stores, evidence pool,
  handshake). It gets a p2p switch with the node's block sync, evidence
  and state sync reactors, and syncs blocks `H+1` to `H+N`.
- **Sources.** Each source is a separate switch on `127.0.0.1`, with its
  own tokio runtime. Each one serves a second home whose block store holds
  `H+1` to `H+N+1`.
  - The first source has no send limit and flushes every 1 ms. This is
    what the `conformance/blockstore-rpc` archive peer does.
  - `--slow-sources K` adds K more sources for the same store. Each is
    limited to `--slow-rate-mib` MiB/s (default 12). They stand in for
    remote public peers: on the live genesis sync, the remote archives
    averaged 8 to 13 MB/s each.
- **Running peers instead.** `--peer ID@HOST:PORT` (repeatable) syncs from
  peers that are already running, instead of the in-process sources. The
  run then syncs one block past the window, so block sync checks the last
  block's app hash against the next header; that block is not timed.

The run fails unless every app hash matches:

- Block sync checks each block's app hash against the next header.
- The bench checks the last state against the source's header `H+N+1`.

It prints `responses_digest`, the chained SHA-256 of every FinalizeBlock
response, the same digest that `replay_bench` prints. Two builds that
compute the same results print the same digest.

## Output

| Line | Meaning |
| --- | --- |
| `ms_per_block` | Wall time from the first applied block to the last, per block. Startup (connection, the pool's 3 s peer wait) is in `startup_secs`. |
| `phases` | That wall time split into the executor thread's sync phases, in ms per block (see below). |
| `peer <name>` | MiB received from each source and its share. |
| `apply step`, `commit step` | `ApplyVerifiedBlock` and multistore commit steps, as in `replay_bench`. |
| `block_mib_per_block` | Mean block size of the window. |
| `app_hash_mismatches`, `responses_digest` | Correctness checks. |

The `phases` fields:

- `wait`: the executor waits for the pool to hold the next two blocks
  (download).
- `block_id`, `verify_commit`, `validate`, `verify_data`: the executor's
  share of verification. Work that the look-ahead thread did is in
  `lookahead`, beside the executor.
- `save`: handing the block to the block writer, plus waiting for it to
  finish. The writer's own time is in `save_async`, beside the executor.
- `apply`: FinalizeBlock, commit and state saving, without the save wait.

## Inputs

`scripts/sync-bench/prepare.sh <snapshot-dir> <H> <N> <out-dir>` makes
both homes:

1. It restores the mainnet snapshot at `H` with `celestia-rs follow`. The
   snapshot is verified against the signed header `H+1`.
2. It copies the restored home and follows it through `H+N+1` from the
   archive RPCs. Each block is executed, checked against the next signed
   header and kept.

The snapshots are the Rust snapshots under
`gs://fibreda-celestia-rs-genesis/rs-snapshots/<H>/`, in Go's layout
(`<H>/<format>/<chunk>`). Copy one to `<snapshot-dir>/<H>/`. Fetching 2,000
blocks from the polkachu archive took about 5 minutes at 2.85M (0.2 MiB
blocks) and 13 minutes at 4.15M (3.8 MiB blocks).

The prepared homes of the standard windows are in the bucket, so a
rerun can skip `prepare.sh`:
`gs://fibreda-celestia-rs-genesis/sync-perf/sync-bench/w<H>/{base,source}.tar.zst`
(unpack each into `<window-dir>/`).

The standard windows have N = 2,000:

| Window | Snapshot | Mean block | Note |
| --- | --- | --- | --- |
| 2,850,001–2,852,000 | `rs-snapshots/2850000` | 0.2 MiB | Before the slowdown (the live sync ran 16–19 ms/block here). |
| 4,150,001–4,152,000 | `rs-snapshots/4150000` | 3.8 MiB | The slowest stretch of the live sync (40–63 ms/block). |

## Run

```sh
cargo build --release --locked -p celestia-rs --example sync_bench
B=target/release/examples/sync_bench
W=/data/w4150000            # prepare.sh output
$B --home $W/base --source-home $W/source --blocks 2000 [--slow-sources 3]
```

`scripts/sync-bench/ab.sh <window-dir> <rounds> <out-dir> a=<bin> b=<bin>
-- <options>` runs builds in alternating rounds on the same inputs. It
drops the page cache before each run, checks that every run has the same
digest, and prints the mean and standard deviation per build.

Use the same machine for every arm of a comparison, with nothing else
running. The numbers in this file come from a `c4-standard-16-lssd`
(16 vCPU, two local NVMe disks in RAID 0, as on the live genesis sync).
Each run copies the base home, so the IAVL node cache starts cold, as it
does after a restart.

## Results (December 2026)

These runs use `c4-standard-16-lssd` and `main` at `ad2f67b3`. Each figure
is the mean of 3 alternating rounds.

| Window | Sources | ms/block | Waiting for blocks | Fast source's share |
| --- | --- | ---: | ---: | ---: |
| 2,850,001–2,852,000 | 1 fast | 19.6 | 0.5 | 100% |
| 2,850,001–2,852,000 | 1 fast + 3 slow | 19.6 | 0.5 | 0.6% |
| 4,150,001–4,152,000 | 1 fast | 41.8 | 0.4 | 100% |
| 4,150,001–4,152,000 | 1 fast + 3 slow | 74.1 | 35 | 31% |

At 4.15M the blocks are 19 times larger than at 2.85M (3.8 vs 0.2 MiB), with
fewer transactions. Execution alone (`apply`) goes from 20 to 29 ms. Most
of that increase is fsync latency of the small state writes while the
block writer saves 3.8 MiB per block. The executor also waits for the block
writer (`save`, 8 ms) and for the look-ahead data-root check (`block_id`,
4 ms). With slow peers present, the pool's peer choice sends most requests
to them: the fast source then serves under a third of the bytes, and the
node waits 35 ms per block for downloads.

## Limits

- Sources on the same machine use CPU that a remote peer would not. The
  sources' runtime has 4 worker threads.
- Slow sources model bandwidth only, not latency or loss.
- With `--min-retain-blocks 0` (the default here), blocks are not pruned.
  Pass a retention below N (for example `--min-retain-blocks 500`; the
  bench does not raise it to 3,000 as `start` does) to time pruning too.
- The block store's long-term compaction load is not reproduced in 2,000
  blocks: on the live node its RocksDB wrote 11 TB in compaction for 2.1
  TB ingested. Use the soak below.
- The synced node has no consensus, mempool or RPC services running beside
  block sync.

## Block store soak

`crates/tier-5-node/celestia-rs/examples/blockstore_soak.rs` reproduces
that load without the rest of the node. It opens a block store as
`celestia-rs start` does and saves synthetic blocks of `--mib` MiB of
incompressible data at consecutive heights: block, parts and seen commit,
then tx info. After every block it prunes below `height - --retain`. It
reports the bytes the process wrote to disk per byte saved (write
amplification) and the database size.

```sh
cargo build --release --locked -p celestia-rs --example blockstore_soak
target/release/examples/blockstore_soak --dir /data/soak --blocks 20000 \
  --mib 3.8 --retain 3000 --report-every 4000
```

20,000 blocks of 3.8 MiB with 3,000 kept, on `c3-standard-8-lssd` (one
local NVMe disk). The variants are block store RocksDB settings:

| Block store | Write amplification | Blocks/s | Database size |
| --- | ---: | ---: | ---: |
| Default (until December 2026) | 6.49 | 14.9 | 11.6 GiB |
| Direct I/O for flush and compaction | 6.01 | 11.9 | up to 45 GiB |
| Blob files with blob GC | 4.23 | 21.1 | 15.6 GiB |
| Blob files with blob GC, direct I/O | 2.87 | 28.7 | 18.9 GiB |
| Blob files, no blob GC | 2.06 | 36.2 | 11.35 GiB |
| Blob files, no blob GC, direct I/O | 2.06 | 38.0 | 11.35 GiB |

A write amplification of 2 is the write-ahead log plus the blob file. The
logs are in the benchmark bucket at
`sync-perf/sync-bench/soak-logs-20261202.txt`.
