# Block sync from genesis: total time, December 2026

This report estimates how long one celestia-rs node takes to block-sync
Celestia mainnet from genesis to the tip over P2P. The first 4.5 million
blocks were measured; the rest is projected. Update this file with the
measured total when a run reaches the tip.

The correctness of every height does not depend on this run. The
[segmented mainnet replay](../evidence/mainnet-genesis-replay-2026-11-29/README.md)
executed every block from genesis through 16,301,725 in parallel segments
and joined the segments at signed checkpoints.

## Estimate

| | |
| --- | --- |
| Measured | Genesis to block 4,500,000 in 29.4 hours |
| Remaining at 4,617,613 (Dec 1, 22:35 UTC) | About 11.8 million blocks to the tip at 16,414,645 |
| Projected total | About 4 to 7 days, most likely 5 to 6 days |

The low end assumes the remaining blocks cost about 20 ms each, as blocks
2,000,000 to 3,000,000 did. The high end assumes they stay at the 37 to
44 ms measured from 3,850,000 to 4,600,000. The cost follows block size,
not transaction count; see [Why blocks got slower](#why-blocks-got-slower).

## Setup

- Build: `main` at `af98de24`, release build, one executable for the whole
  run.
- VM: Google Cloud `c4-standard-16-lssd` (16 vCPU, 60 GB RAM) in
  `us-central1-a`. The node home is on two local NVMe disks in RAID 0.
- Home: empty at start. `celestia-rs init` with the mainnet genesis, then
  `celestia-rs start`. No state sync, no restored snapshot.
- Peers: the default mainnet seeds plus one archive peer in the same zone.
  The archive peer is a `blockstore-rpc` server
  (`conformance/blockstore-rpc`) with `-p2p-laddr`, serving a read-only
  archive of blocks 1 to 15,559,644. Without an archive peer, discovery
  found mostly pruned peers. A run on the same build without one fell to
  about 8 blocks/s at 3.2 million.
- Caches: defaults until block 1,950,425. The node then restarted on the
  same executable and home with `iavl-cache-size = 32000000` in `app.toml`
  and `--db-cache-mib 8192`. A warm replay benchmark at block 750,000 showed
  this to be about 4% faster.
- Checks: a watcher compared every block ID and post-execution app hash
  with the ledger of a separate genesis node through block 4,150,000, and
  with public RPC at every 1,000th height. No height has failed.

## Progress

Hours since the start (Nov 30, 15:49 UTC):

| Block | Hours | Blocks/s in the preceding interval |
| ---: | ---: | ---: |
| 250,000 | 0.8 | 83 |
| 500,000 | 2.3 | 46 |
| 750,000 | 4.0 | 41 |
| 1,000,000 | 5.7 | 42 |
| 1,500,000 | 9.3 | 39 |
| 2,000,000 | 12.3 | 46 |
| 2,500,000 | 15.1 | 50 |
| 3,000,000 | 17.6 | 56 |
| 3,500,000 | 20.3 | 51 |
| 4,000,000 | 24.1 | 37 |
| 4,500,000 | 29.4 | 26 |

The node crossed the v2 upgrade at 2,371,495 and the v3 upgrade at
2,993,220 without stopping.

Average wall time per block, by 250,000-block window, against the mean
transaction count from public RPC samples:

| Window start | Txs per block | ms per block |
| ---: | ---: | ---: |
| 350,000 | 22.4 | 26.3 |
| 1,100,000 | 7.8 | 26.5 |
| 2,100,000 | 5.1 | 19.4 |
| 2,850,000 | 5.9 | 16.5 |
| 3,350,000 | 3.9 | 23.1 |
| 3,850,000 | 4.4 | 31.5 |
| 4,100,000 | 4.4 | 43.7 |
| 4,350,000 | 4.1 | 37.2 |

## Why blocks got slower

From 3,850,000 the time per block roughly doubled while transactions per
block fell. The [block sync benchmark](sync-bench.md) found two causes:

- **Blocks got larger.** The mean block grew from 0.2 MiB at 2,850,000 to
  3.8 MiB at 4,150,000 and 6.5 MiB at 4,400,000. Waiting for blocks,
  look-ahead verification, block saving and execution all grow with block
  bytes.
- **Block sync asked slow peers for most blocks.** The node received 14 GB
  from the in-zone archive peer and 590 to 930 GB from each of three remote
  peers. The pool ranked peers by a transfer rate that reads zero for a
  peer that answers in less than a second, so the fast archive peer ranked
  last. With one fast and three slow sources, the benchmark took 74.1 ms per
  block at 4,150,000, against 41.8 ms with the fast source only.

An earlier version of this report read the progress log's wait column as
proof that peers were not the limit. That was wrong.

The [replay benchmark](block-execution-2026-11.md) reported 17 ms per block
at 8.2 million on a smaller VM. Blocks there are smaller, so the projection
may move toward the low end.

## Reproduce

```sh
H=/data/home
celestia-rs init genesis-sync --network mainnet --home "$H"
celestia-rs start --home "$H" --db-cache-mib 8192 \
  --p2p.persistent_peers "$ARCHIVE_PEERS"
```

Set `ARCHIVE_PEERS` to one or more archive peers in `id@host:port` form. See
the [operator guide](../operator-guide.md#block-sync-mainnet-from-genesis-p2p)
for details. To report progress, sample `/status` every few minutes and
record `latest_block_height`.
