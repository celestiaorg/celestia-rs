# Sync from genesis: total time, December 2026

This report records how long one celestia-rs node took to sync Celestia
mainnet from genesis to the tip, and estimates the hybrid path:

- **Block sync** (`celestia-rs start` on an empty home) executes every
  block. A run reached the tip and switched to consensus on Dec 4, 2026.
- **Hybrid sync** (`celestia-rs hybrid-sync`, celestia-app ADR 034) writes
  each block's recorded store changes instead of executing it, and checks
  every app hash against a verified header chain. It is projected from a
  20,000-height run.

The correctness of every height does not depend on these runs. The
[segmented mainnet replay](../evidence/mainnet-genesis-replay-2026-11-29/README.md)
executed every block from genesis through 16,301,725 in parallel segments
and joined the segments at signed checkpoints.

## Results

| | Block sync from genesis | Hybrid sync from genesis |
| --- | --- | --- |
| What runs | Every block executed over P2P | Recorded store changes applied, app hash checked per height |
| Measured | Genesis to the tip (16,502,539) in 100.1 hours, 96.8 hours without a 3.3-hour stop | Heights 1 to 20,000 in 327 s |
| Total to the tip | **About 4 days** (measured) | About 2 days (projected) |
| Expected for a new run on `main` | About 3.5 days | Same |

**Block sync.** The node started on Nov 30 at 15:49 UTC with an empty home.
On Dec 4 at 19:52:51 UTC block sync reached height 16,502,539 and the node
switched to consensus. It then committed live blocks: at 16,502,568 its
block hash and the app hash in the next header matched public RPC
(`C1DB64B8…` and `6A0E4C9C…`).

The total includes two kinds of time that a new run on current `main`
should not spend:

- **Slow peer choice on large blocks (about 11 hours).** From 3,850,000 to
  4,900,000 (blocks up to 6.5 MiB) and 8,970,000 to 9,510,000 (8.2 MB
  blocks, about 4 blocks/s for 7 hours), the first build fetched most
  blocks from slow remote peers. The node switched to a faster build at
  9,544,973; see [Setup](#setup).
- **A stop for a full disk (3.3 hours).** The build with blob files (#836)
  never deleted a blob file, because commits kept in the evidence window
  pinned every file. The 737 GB disk filled at about 12,227,000 on Dec 3
  at 16:12 UTC. A one-off compaction with blob GC freed 503 GB, and the
  node continued at 19:30 UTC on a build with the fix (#883).

Past the in-zone archive peer's last block (15,559,644) the node fetched
from public peers without slowing down: 46 blocks/s, no wait, 8 to 15
serving peers. Blocks there are 0.07 to 0.10 MB.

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
  block bytes, and the rate went from about 56 to 84-90 blocks/s. On
  Dec 3 at 19:30 UTC, after the disk-full stop at 12,227,617, the node
  continued on `87c05aad`, which adds the blob-file fix (#883).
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
- App-state pruning: `pruning = "default"`. On `af98de24`, before #821,
  `default` kept the last 100 versions and pruned after every commit.
  The later builds include #821, so from block 9,544,973 the node kept
  up to 362,880 versions, as in Go. A run with `default` from genesis
  executes blocks about 2x slower near height 750,000 (issue #1082). To
  repeat these numbers, set the minimal profile, as in
  [Reproduce](#reproduce).
- Checks: a watcher compared every block ID and post-execution app hash
  with the ledger of a separate genesis node through block 4,150,000, and
  with public RPC at every 1,000th height after that. No height failed.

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
| 11,000,000 | 64.1 | 55 |
| 12,000,000 | 69.8 | 49 |
| 13,000,000 | 79.6 | 43, without the 3.3-hour stop |
| 14,000,000 | 85.4 | 48 |
| 15,000,000 | 91.3 | 47 |
| 16,000,000 | 97.3 | 47 |
| 16,502,539 (tip) | 100.1 | 49 |

The node crossed the v2 (2,371,495), v3 (2,993,220), v4 (6,680,340), v5
(6,748,822), v8 (10,960,600) and v9 (11,771,699) upgrades without
stopping. From 8,970,000 to 9,510,000 it ran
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
  --pruning custom --pruning-keep-recent 100 --pruning-interval 1 \
  --p2p.persistent_peers "$ARCHIVE_PEERS"
```

Without the three pruning flags the node uses `pruning = "default"`
(362,880 versions). Two runs in December 2026 on the same VM type and
archive peer show the difference:

| `pruning` | heights | `apply_ms` | blocks/s |
| --- | --- | --- | --- |
| `default` (362,880 versions, interval 10) | 733,000–753,000 | 47–55 | about 28 at 1.44 million |
| custom, keep 100, interval 1 | 876,000–889,000 | 20–24 | 43–46 |

The run with keep 100 reached height 889,298 in 5.05 hours, the same
pace as the run above on `af98de24`. In a replay of mainnet blocks
2–50,001 (`replay_bench --pruning-keep-recent`), keep 362,880 took
27.3 ms per block and keep 100 took 21.2 ms. Both gave the same app hashes and `responses_digest`, so
the setting does not change state.

Set `ARCHIVE_PEERS` to one or more archive peers in `id@host:port` form. See
the [operator guide](../operator-guide.md#block-sync-mainnet-from-genesis-p2p)
for details. To report progress, sample `/status` every few minutes and
record `latest_block_height`.
