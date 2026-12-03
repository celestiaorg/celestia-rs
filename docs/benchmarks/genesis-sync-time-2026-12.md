# Sync from genesis: total time, December 2026

This report estimates how long one celestia-rs node takes to sync Celestia
mainnet from genesis to the tip, in two ways:

- **Block sync** (`celestia-rs start` on an empty home) executes every
  block. It is measured to block 10,320,385; the rest is projected.
- **Hybrid sync** (`celestia-rs hybrid-sync`, celestia-app ADR 034) writes
  each block's recorded store changes instead of executing it, and checks
  every app hash against a verified header chain. It is projected from a
  20,000-height run.

Update this file with the measured totals when a run reaches the tip.

The correctness of every height does not depend on these runs. The
[segmented mainnet replay](../evidence/mainnet-genesis-replay-2026-11-29/README.md)
executed every block from genesis through 16,301,725 in parallel segments
and joined the segments at signed checkpoints.

## Estimates

| | Block sync from genesis | Hybrid sync from genesis |
| --- | --- | --- |
| What runs | Every block executed over P2P | Recorded store changes applied, app hash checked per height |
| Measured so far | Genesis to 10,320,385 in 60.5 hours | Heights 1 to 20,000 in 327 s |
| Projected total to the tip (about 16.45 million) | About 3.5 to 4 days | About 2 days |
| Projected total for a new run on `main` at `8cf3d518` | About 3 to 3.5 days | Same |

**Block sync.** At 04:22 UTC on Dec 3 the run was at 10,320,385 after
60.5 hours. About 6.1 million blocks remain. After the node restarted on
the faster build (see [Setup](#setup)) it averaged 60 blocks/s, with
windows from 50 to 90. At 50 to 80 blocks/s the rest takes 21 to 34 hours,
so the total is about 82 to 95 hours. Blocks from 15,560,000 to the tip
are small (0.07 to 0.10 MB), so the stretch past the archive peer's last
block is not expected to be slow.

About 11 of the 60.5 hours went to two stretches of large blocks that the
earlier build fetched mostly from slow remote peers: 3,850,000 to 4,900,000
(blocks up to 6.5 MiB) and 8,970,000 to 9,510,000 (8.2 MB blocks, about
4 blocks/s for 7 hours). The current build fetches them from the fastest
peer and saves them faster; at 4,150,000 the
[block sync benchmark](sync-bench.md) went from 74.1 to about 26 ms per
block. A new run on the current build is therefore expected to finish
about half a day sooner than this one.

**Hybrid sync.** The applier ran at 76 to 102 blocks/s after the genesis
block (RocksDB; 65% of the time in commit), and `hybrid-sync headers`
verified 20,000 headers in 35 s. At about 90 blocks/s, 16.2 million
heights take about 50 hours; the header chain, about 8 hours at the same
rate, can be fetched ahead of the apply step. Block sync then runs from
the target height to the tip. This projection has limits:

- No real bundle run has crossed an upgrade yet (the first is v2 at
  2,371,495), so later heights may apply at a different rate.
- No changeset bundle is published yet; the prototype bundle covers
  genesis to about 16.16 million (95 GiB).
- Commit dominates the apply time, so deferred persistence (as in Go)
  could shorten it.

Hybrid sync trusts one header and the binary, not the bundle. It does not
execute the blocks below the target height, so unlike block sync it would
not find an execution bug that more than 2/3 of the validators share. See
the [operator guide](../operator-guide.md#hybrid-sync-from-genesis-verified-changesets).

## Setup

- Build: `main` at `af98de24` until block 9,544,973. On Dec 3 at
  00:49 UTC the node restarted on the same home with `main` at
  `8cf3d518`, which adds the block sync and block store changes of
  #827, #834, #835, #836 and #837. Before the restart the in-zone archive
  peer had sent 52 GB at 0.4 MB/s on average; after it, it sent nearly all
  block bytes, and the rate went from about 56 to 84-90 blocks/s.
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
  with public RPC at every 1,000th height after that. No height has
  failed.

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
| 5,000,000 | 34.5 | 27 |
| 6,000,000 | 37.9 | 82 |
| 7,000,000 | 41.4 | 79 |
| 8,000,000 | 45.6 | 65 |
| 9,000,000 | 52.0 | 43 |
| 10,000,000 | 59.0 | 40 |

The node crossed the v2 (2,371,495), v3 (2,993,220), v4 (6,680,340) and v5
(6,748,822) upgrades without stopping. From 8,970,000 to 9,510,000 it ran
at about 4 blocks/s (8.2 MB blocks from remote peers); the restart on the
faster build came at 9,544,973.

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

## Why large blocks were slow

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
