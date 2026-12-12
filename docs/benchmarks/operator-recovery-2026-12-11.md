# State sync and catch-up after downtime, 2026-12-11

This report compares how fast Go celestia-app and celestia-rs reach the
mainnet tip from an empty home, and how fast they catch up after an hour
offline. It is the first run of the `recovery` campaign of the
[operator comparison protocol](operator-sync.md).

**Result.** After 60 minutes down, celestia-rs caught up 1,286 blocks
**1.75 times as fast** as Go (44.5 against 25.4 blocks per second) with half
of its peak memory. From an empty home, with both nodes started in the same
second, celestia-rs reached a verified tip in 27.8 minutes against 30.2: it
restored the snapshot in 1.7 minutes against 14.1, but spent 25.4 minutes
finding one against 15.3. This is one pair.

## Implementations and environment

| | Go | celestia-rs |
| --- | --- | --- |
| Source | celestia-app `v11.x` at `474efba06c1b08899ed8b7153ca4e302c17b0ad5` (multiplexer, tagged `v11.0.1-corto`), go1.26.11 | `main` at `eca8e8783e46edf9cf9b3ce4de97937c94b85ab1`, rustc 1.100.1 |
| Executable SHA-256 | `b3da436121f4209b9f094ca5c8e08c97a0b18a75dcc0f86eaec2d451506400e9` | `4d25b76968b41e71ecbb4c8e5b41c528e5c6415699642a9556f93e687afe208e` |

- One VM for each node: `n2-highcpu-32` (32 vCPUs, 31.3 GiB of RAM, Intel
  Ice Lake with GFNI, SHA-NI, AVX-512 and VAES), four local NVMe SSDs in
  RAID 0, kernel `7.0.0-1021-gcp`, `us-central1-a`.
- Consensus only: no DA bridge, no transaction index, state-sync snapshots
  off, pruning `custom` (100 versions, interval 10, 3,000 retained blocks),
  egress limited to 4 Mbit/s. Non-validating full nodes.
- [Provisioning run](https://github.com/celestiaorg/celestia-rs/actions/runs/48881550517),
  [collection run](https://github.com/celestiaorg/celestia-rs/actions/runs/48912168335).
  Both VMs were deleted after collection.

## Method

The `recovery` campaign fixes a schedule at provisioning time and runs four
phases on both nodes:

1. **Cold state sync.** Both nodes start in the same second (22:25:39 UTC)
   with empty homes and the same trust inputs, and state-sync to the tip.
2. **At tip.** Both follow the chain and halt after height 16,720,720.
3. **Downtime.** Both stay stopped until 00:40:39 UTC, 60 minutes after the
   scheduled halt.
4. **Catch-up.** Both restart in the same second on the same home, with
   state sync off, and block-sync to the tip.

The tip rule and the block-ID check against an independent RPC are those of
the [operator comparison protocol](operator-sync.md). After catch-up the
runner also compares the block ID of height 16,721,353 and the app hash in
the next header with the reference RPC.

## Verdicts

| Pair | Cold sync | At tip | Downtime | Catch-up |
| --- | --- | --- | --- | --- |
| p1 | valid (both restored snapshot 16,719,000) | valid (both halted after 16,720,720) | valid | valid (app hash at 16,721,353 matched the reference on both) |

## Results

### Cold state sync, same-second start

| Metric | Go | celestia-rs | celestia-rs / Go |
| --- | ---: | ---: | ---: |
| Time to verified tip | 30.2 min | 27.8 min | 0.92 |
| Snapshot discovery | 15.3 min | 25.4 min | 1.66 |
| Snapshot restore | 14.1 min | 1.7 min | 0.12 |
| Peak cgroup memory | 12.43 GiB | 7.63 GiB | 0.61 |
| Peak process RSS | 8.56 GiB | 3.51 GiB | 0.41 |
| CPU time | 19.4 min | 2.7 min | 0.14 |

### Catch-up after 60 minutes down, same-second restart

| Metric | Go | celestia-rs | celestia-rs / Go |
| --- | ---: | ---: | ---: |
| Blocks caught up | 1,292 | 1,286 | |
| Time to verified tip | 50.9 s | 28.9 s | 0.57 |
| Catch-up speed | 25.4 blocks/s | 44.5 blocks/s | 1.75x faster |
| Peak cgroup memory | 3.75 GiB | 1.89 GiB | 0.50 |
| Peak process RSS | 3.23 GiB | 1.04 GiB | 0.32 |
| CPU time | 1.7 min | 0.8 min | 0.46 |

## Snapshot discovery is still the slow part

celestia-rs restored its snapshot 8 times as fast as Go, as in the
[2026-11-26 block-range runs](operator-block-range-2026-11-26.md), but found
it 10 minutes later. The nodes started in the same second, so the earlier
explanation (the Go node always started first) does not cover this run. The
build includes the snapshot-provider redial of #714. Discovery is the next
thing to profile before time to tip is quoted.

## Limits

- One pair. The figures are one observation each, not medians.
- Live public peers: peer slots and snapshot offers differ from run to run.
- The catch-up window is about 1,300 small current-era blocks. Longer
  downtime or larger blocks were not measured.

## Raw data

[`operator-recovery-2026-12-11/`](operator-recovery-2026-12-11/) holds the
generated report, the pair verdicts and, for each node, the phase results
(`*-recovery.json`) and the VM summary (`*-summary.json`).
