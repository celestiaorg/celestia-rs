# Operator disk usage by component, 2026-12-02

This report compares the disk use of a Go celestia-app node and a celestia-rs
node on Celestia mainnet, and explains the difference by component. It
replaces the single `du` total of the
[2026-11-26 block-range runs](operator-block-range-2026-11-26.md), which
reported 62% to 64% less disk for celestia-rs.

**Result.** 3,000 blocks after a state-sync restore, with identical pruning,
the celestia-rs node home used **2,198 MiB** and the Go node home used
**3,676 MiB**: **40% less** (ratio 0.60). With each implementation's default
settings, which now mean the same thing, it was 37% less (0.63). Each figure
comes from one pair of nodes.

The 62% to 64% of the earlier runs was too high. In those runs the Go node
home held 1,002 MiB of extracted binaries that the node never runs, and
celestia-rs wrote almost every block part to its consensus WAL. Both are now
fixed (see [What changed since the earlier runs](#what-changed-since-the-earlier-runs)).

## Implementations and environment

| | Go | celestia-rs |
| --- | --- | --- |
| Source | celestia-app `v11.x` at `474efba06c1b08899ed8b7153ca4e302c17b0ad5` (tagged `v11.0.1-corto`; no mainnet `v11.0.1` tag exists yet) | `main` at `df2fecb08a1d85a6cab04d67c8dd50f7a68b599a` |
| Build | `make build` (multiplexer), go1.26.11 | `cargo build --release --locked -p celestia-rs --features da-light`, rustc 1.100.1 |
| Executable SHA-256 | `5bbdccdb27cc1aa3375988d9be49f79bdaeff3b39c4fd2c774aa2b30330024df` | `6ed503ff44b924be64ad781aace79c5bccc1117fa724514528fff39f33855b08` |
| Storage engine | PebbleDB | RocksDB |

- One VM for each node: `n2-highcpu-32` (32 vCPUs, 31.3 GiB of RAM, Intel
  Ice Lake with GFNI, SHA-NI, AVX-512 and VAES), four local NVMe SSDs in
  RAID 0 (1.58 TB), kernel `7.0.0-1018-gcp`, `us-central1-a`. This is the
  CPU and memory of the
  [recommended validator hardware](https://docs.celestia.org/operate/getting-started/hardware-requirements/).
  Note that 32 vCPUs are 16 physical cores, and the page asks for 32 cores.
- Consensus only: no DA bridge, no transaction index, state-sync snapshots
  off, egress limited to 4 Mbit/s. Non-validating full nodes; no validator
  keys.
- Both nodes of a pair started in the same second.

### Arms

| Arm | `pruning` | `pruning-keep-recent` | `pruning-interval` | `min-retain-blocks` | Fast-node index (Go) |
| --- | --- | --- | --- | --- | --- |
| `custom` | `custom` | 100 | 10 | 3000 | on (default) |
| `default` | `default` (keep 362,880, interval 10 on both) | | | 3000 (both defaults) | on (default) |

## Method

The runs use the `disk` campaign of [`scripts/bench/cloud.sh`](../../scripts/bench/cloud.sh)
and [`scripts/bench/vm.sh`](../../scripts/bench/vm.sh), described in the
[operator comparison protocol](operator-sync.md). Each node stops gracefully
at three common heights:

| Checkpoint | Height |
| --- | --- |
| a | The restored snapshot height: the node halts on the first block after the restore. |
| b | Scheduled height H + 1,000 |
| c | H + 3,000. Block pruning (3,000 retained blocks) and app-state pruning are both active. |

At each stop the runner records `du -sB1` and `du -sB1 --apparent-size` of the
node home and of each entry of the home and of `data/`. After checkpoint c it
compacts every database offline with the node's own storage library and
measures again. Every checkpoint is verified against a reference RPC: the
block ID of the checkpoint height and the app hash in the next header.

To repeat a run:

```bash
bash scripts/bench/cloud.sh provision --campaign disk --arms custom,default --blocks 3000 --b-blocks 1000 --lead-min 75 --start-lead-min 55 --max-hours 6 --max-usd 40
```

```bash
python3 scripts/bench/disk_report.py <collect output directory>
```

A run with one pair and both arms has an upper-bound price of $35.53 and takes
about five hours.

## Attempts

| Run | Arm | Verdict | Note |
| --- | --- | --- | --- |
| `20261202004155` | `custom` | a, b, c valid | Both nodes restored snapshot 16,417,500. |
| `20261201223716` | `default` | c valid; a and b discarded | The nodes restored different snapshots (Go 16,414,500, celestia-rs 16,415,000). By c both block stores were pruned past both snapshots. |
| `20261201223716` | `custom` | failed | The Go VM failed to download the mainnet genesis (`connection reset by peer`). The pair was deleted and run again as `20261202004155`. The harness now retries its downloads. |
| `20261130170848` | `default`, 3 pairs | superseded | Celestia-app v11.0.0 and celestia-rs `25a8f9d`, before the changes below. |
| `20261130170801` | `custom`, `nofastnode`, 3 pairs | cancelled at b | Stopped to change both implementations. |
| `20261130150117`, `20261130054121` | smoke runs | not used | Harness validation. The first found three harness bugs; the second ended before its results were collected. |

The approximate cost of all attempts, from VM-hours at list price, is $70.

## Results

### Node home by checkpoint (MiB, allocated)

| Arm | Checkpoint | Go | celestia-rs | celestia-rs / Go |
| --- | --- | ---: | ---: | ---: |
| `custom` | a (restore) | 3,650.0 | 2,121.5 | 0.58 |
| `custom` | b (+1,000) | 3,500.5 | 1,976.0 | 0.56 |
| `custom` | c (+3,000) | 3,675.6 | 2,198.0 | **0.60** |
| `custom` | c after compaction | 3,396.3 | 1,697.1 | 0.50 |
| `default` | c (+3,000) | 4,304.7 | 2,693.0 | 0.63 |
| `default` | c after compaction | 4,077.2 | 2,236.1 | 0.55 |

### Components at checkpoint c, `custom` (MiB, allocated)

| Component | Go | celestia-rs | Difference (Go − rs) | After compaction: Go | After compaction: celestia-rs |
| --- | ---: | ---: | ---: | ---: | ---: |
| Application DB (`application.db` / `application.rocksdb`) | 2,605.7 | 1,740.6 | 865.1 | 2,432.3 | 1,429.2 |
| Restored state-sync snapshot (`data/snapshots`) | 651.6 | 0.0 | 651.6 | 651.6 | 0.0 |
| Block store | 298.8 | 256.7 | 42.1 | 210.6 | 181.4 |
| State DB | 33.6 | 114.7 | −81.1 | 15.9 | 0.4 |
| Consensus WAL (`cs.wal`) | 0.9 | 1.0 | −0.1 | 0.9 | 1.0 |
| Evidence DB | 0.0 | 0.2 | −0.2 | 0.0 | 0.2 |
| Configuration (`config/`, mostly the 84 MiB genesis) | 85.1 | 84.6 | 0.5 | 85.1 | 84.6 |
| Embedded binaries (`bin`) | 0.0 | — | 0.0 | 0.0 | — |
| **Node home** | **3,675.6** | **2,198.0** | **1,477.6** | **3,396.3** | **1,697.1** |

Apparent sizes are within 0.3% of the allocated sizes for every node home.

### Retained ranges at checkpoint c

| Arm | Node | Blocks | App-state versions |
| --- | --- | --- | --- |
| `custom` | Go | 16,418,815 to 16,421,815 | 16,421,720 to 16,421,816 |
| `custom` | celestia-rs | 16,418,815 to 16,421,815 | 16,421,730 to 16,421,819 |
| `default` | Go | 16,416,189 to 16,419,189 | 16,414,500 to 16,419,190 |
| `default` | celestia-rs | 16,416,189 to 16,419,189 | 16,415,000 to 16,419,190 |

Both nodes retained the same blocks. In the `custom` arm both kept about 100
app-state versions. In the `default` arm both kept every version since their
restore, as the 362,880-version default allows.

### Executable size

| | Go `celestia-appd` (multiplexer) | celestia-rs | celestia-rs / Go |
| --- | ---: | ---: | ---: |
| As built | 563,385,336 B (537 MiB) | 109,410,680 B (104 MiB) | 0.19 |
| Stripped | 504,244,344 B (481 MiB) | 80,754,560 B (77 MiB) | 0.16 |

The Go multiplexer executable embeds the compressed v3 to v10 binaries. On a
node at app version 11 it no longer extracts them (see below), so they cost
disk space only in the executable. celestia-rs compiles every app version
into its one executable.

## Where the difference comes from

At checkpoint c in the `custom` arm the Go node home is 1,478 MiB larger:

1. **Application database: 865 MiB (59% of the gap).** Both nodes hold the
   same app-state versions. Three things make the Go database larger:
   - Go IAVL keeps a fast-node index by default: a second copy of every
     latest leaf value. celestia-rs has no such index. This run did not
     measure the index separately.
   - celestia-rs stores inner IAVL nodes without one 32-byte hash and two
     child height and size fields
     ([application-state comparison](replay-and-node-benchmarks.md#application-state-disk-comparison)).
   - RocksDB compresses with LZ4 and Zstd at the bottom level.

   Compaction does not close this gap: after compaction the ratio is 0.59.
2. **Restored state-sync snapshot: 652 MiB (44%).** Go keeps the snapshot it
   restored from in `data/snapshots/<height>`, so that it can serve the
   snapshot to peers or restore it again. With `snapshot-interval = 0` it never
   prunes it. celestia-rs deletes its restore files. A change to prune this
   snapshot was considered and not made.
3. **Block store: 42 MiB.** Both keep the same 3,000 blocks. The difference
   becomes 29 MiB after compaction.
4. **State DB: −81 MiB.** celestia-rs had 115 MiB in `state.rocksdb` that
   compaction reduced to 0.4 MiB: deleted entries that RocksDB had not yet
   compacted. This is compaction timing, not retained data.

The consensus WAL, evidence DB and configuration are the same size on both
nodes.

In the `default` arm the gap at c is 1,612 MiB. The application databases
are 3,207 and 2,234 MiB, because both nodes kept every version since their
restore: 4,691 on Go and 4,191 on celestia-rs, which restored a snapshot 500
heights later. The snapshot difference is the same 652 MiB.

## What changed since the earlier runs

| Change | Effect on the Go or celestia-rs node home |
| --- | --- |
| celestia-app multiplexer extracts embedded binaries only when it runs them, and removes extracted binaries below the current app version ([celestiaorg/celestia-app#8860](https://github.com/celestiaorg/celestia-app/pull/8860), backported to `v11.x` in [#8861](https://github.com/celestiaorg/celestia-app/pull/8861)) | Go: `bin` went from 1,002 MiB to 0. At checkpoint a, `bin` holds 99 MiB: one binary extracted before the restore, removed at the next start. |
| celestia-rs no longer writes propagated block parts to its consensus WAL ([celestiaorg/celestia-rs#819](https://github.com/celestiaorg/celestia-rs/pull/819)) | celestia-rs: `cs.wal` after 3,000 blocks went from 71–92 MiB to 1 MiB. |
| celestia-rs `pruning = "default"` keeps 362,880 versions every 10 heights, as Go does ([celestiaorg/celestia-rs#821](https://github.com/celestiaorg/celestia-rs/pull/821)) | The `default` arms are now comparable. Before, celestia-rs kept 100 versions and Go kept every version. |

The earlier runs also counted the Go multiplexer binaries in the node home.
They were extracted under `--home`, not under `$HOME`.

## Limits

- One pair for each arm. The figures are one observation each, not medians.
- The window is 3,000 blocks after a state-sync restore. Block pruning is at
  its steady state; app-state retention under `default` (362,880 versions,
  about 13 days) is not. Under `default` both application databases keep
  growing past these figures. This report does not estimate how much.
- In the `default` arm the nodes restored different snapshots, so only
  checkpoint c is compared.
- The Go executable is built from a pre-release tag (`v11.0.1-corto`) of the
  same commit as `v11.x`. Mainnet `v11.0.0` extracts all embedded binaries,
  about 1 GiB more under `--home`.
- Disk use depends on compaction timing. The compacted rows remove that
  effect; the compaction programs use each node's own storage library
  (`kvdb` for RocksDB, Pebble for Go) because neither node has a compaction
  command for its application database.
- The fast-node index was not measured separately. The `nofastnode` arm of
  the cancelled run `20261130170801` is not reported, because it ran before the
  changes above.

## Raw data

[`operator-disk-2026-12-02/`](operator-disk-2026-12-02/) holds, for each node,
the checkpoint `du` tables, the compacted measurements, the verification
results, retained ranges, executable sizes and host details, plus the pair
verdicts. Node logs and 5-minute samples were collected from guest attributes
and are not kept.
