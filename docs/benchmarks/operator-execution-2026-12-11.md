# Block execution and proposal latency, 2026-12-11

This report compares how fast Go celestia-app and celestia-rs execute
blocks and handle proposals on validator-class hardware. Both replay the
same recorded chain on the same idle machine. It is the first run of the
`execution` campaign of the [operator comparison protocol](operator-sync.md).

**Result.** celestia-rs executed the recorded chain **4.2 times as fast**
(2,592 against 610 transactions per second). Its median FinalizeBlock plus
Commit took 212 ms against 675 ms, and its median ProcessProposal on
max-size squares took 146 ms against 313 ms. Both implementations matched
every recorded app hash. This is one run.

## Implementations and environment

| | Go | celestia-rs |
| --- | --- | --- |
| Source | celestia-app `v11.0.0` (`58be8ae90d00518800df5506b3a1e988f009c1c6`), celestia-core `v0.42.8` | `main` at `eca8e8783e46edf9cf9b3ce4de97937c94b85ab1` |
| Toolchain | go1.26.10 | rustc 1.100.1 |

- One VM: `n2-highcpu-32` (32 vCPUs, 31.3 GiB of RAM, Intel Ice Lake with
  GFNI, SHA-NI, AVX-512 and VAES), four local NVMe SSDs in RAID 0, kernel
  `7.0.0-1021-gcp`, `us-central1-a`. This is the CPU and memory of the
  [recommended validator hardware](https://docs.celestia.org/operate/getting-started/hardware-requirements/).
- Nothing else ran on the VM. The two applications ran one after the other.
- [Provisioning run](https://github.com/celestiaorg/celestia-rs/actions/runs/48881520605),
  [collection run](https://github.com/celestiaorg/celestia-rs/actions/runs/48896309553).
  The VM was deleted after collection.

## Method

The VM builds both applications, records a chain with
[`conformance/bench/gen-chain.sh`](../../conformance/bench/gen-chain.sh)
and replays it with [`conformance/bench/run.sh`](../../conformance/bench/run.sh)
phase A (app only, `BENCH_PHASES=A`). This is the method of the
[replay benchmarks](replay-and-node-benchmarks.md), on Linux instead of the
Mac Mini.

- **Workload:** 509 heights and 381,520 transactions. 37 blocks are over
  2 MiB, and the largest is 21.2 MiB.
- **Correctness:** each application's app hash at every height is compared
  with the recording. The run is valid only with 0 mismatches on both sides.

## Results

Rust/Go below 1 means celestia-rs is faster or smaller.

| Metric | Go | celestia-rs | Rust/Go |
| --- | ---: | ---: | ---: |
| Execution throughput | 610 tx/s (0.81 blocks/s) | 2,592 tx/s (3.46 blocks/s) | 0.24 (4.2x faster) |
| FinalizeBlock + Commit, p50 | 674.9 ms | 211.5 ms | 0.31 |
| FinalizeBlock + Commit, p99 | 10,552.8 ms | 1,235.0 ms | 0.12 |
| FinalizeBlock + Commit, heavy blocks, p99 | 848.7 ms | 1,307.1 ms | 1.54 |
| FinalizeBlock, p50 | 575.7 ms | 146.6 ms | 0.25 |
| FinalizeBlock, p99 | 750.8 ms | 1,148.8 ms | 1.53 |
| Commit, p50 | 93.0 ms | 65.4 ms | 0.70 |
| Commit, p99 | 9,845.1 ms | 687.0 ms | 0.07 |
| PrepareProposal, max-size squares, p50 / p99 | 326.0 / 406.1 ms | 246.5 / 318.3 ms | 0.76 / 0.78 |
| ProcessProposal, max-size squares, p50 / p99 | 313.3 / 402.3 ms | 146.1 / 210.7 ms | 0.47 / 0.52 |
| PrepareProposal, light blocks, p50 / p99 | 234.2 / 278.5 ms | 50.2 / 57.9 ms | 0.21 / 0.21 |
| ProcessProposal, light blocks, p50 / p99 | 209.0 / 246.2 ms | 48.4 / 51.4 ms | 0.23 / 0.21 |
| CheckTx, new transactions | 2,550 tx/s | 5,940 tx/s | 0.43 |
| CheckTx, recheck | 6,737 tx/s | 9,573 tx/s | 0.70 |
| App RSS at end (peak) | 2,593 MB (4,318) | 2,955 MB (3,491) | 1.14 (0.81) |
| App state on disk at end | 456 MB | 732 MB | 1.61 |
| App hash mismatches vs the recording | 0 / 509 | 0 / 509 | |

## Where celestia-rs is behind

- **Slowest heavy blocks.** FinalizeBlock p99 on blocks over 2 MiB is 1.5
  times Go's. The median heavy block is 3.3 times faster than Go, so the
  cost is in a few blocks.
- **App state on disk.** 732 MB against 456 MB. The
  [2026-12-02 mainnet disk comparison](operator-disk-2026-12-02.md) found the
  opposite, a 41% smaller application database after compaction, so this
  replay likely ends with uncompacted data. Not yet checked.
- **Memory at the end.** RSS at the end is 14% higher than Go's, though the
  peak is 19% lower.

These are follow-ups for the Rust implementation, not results to quote.

## Limits

- One run on one VM. The replay benchmarks on the Mac Mini found run-to-run
  differences of a few percent; a second run would bound this one.
- The workload is a recorded devnet chain built to stress execution, not
  mainnet blocks. Its transaction mix and block sizes differ from mainnet's.
- The Go p99 of FinalizeBlock + Commit is dominated by a few long commits
  (Commit p99 9.8 s).

## Raw data

[`operator-execution-2026-12-11/`](operator-execution-2026-12-11/) holds the
generated results table and the VM summary, with host details and the
per-implementation statistics.
