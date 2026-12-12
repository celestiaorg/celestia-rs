# celestia-rs benchmarks

## Mainnet operator benchmarks

These runs compare celestia-rs with Go celestia-app v11 on paired cloud VMs. The DA bridge runs also use Go celestia-node v0.36.0.

| Report | What it measures |
| --- | --- |
| [Block execution and proposal latency, December 11](operator-execution-2026-12-11.md) | FinalizeBlock and Commit, PrepareProposal and ProcessProposal on the same recorded chain, on one 32-vCPU VM. |
| [State sync and catch-up after downtime, December 11](operator-recovery-2026-12-11.md) | Time to a verified tip from an empty home, then catch-up speed after 60 minutes offline, both with a same-second start. |
| [Disk usage by component, December 2](operator-disk-2026-12-02.md) | Node-home disk use at three common heights, by component, with identical and with default pruning, plus executable sizes. |
| [State sync and DA bridge, November 26](operator-sync-2026-11-26.md) | Time to a verified tip, plus memory, CPU, and disk with both bridges serving the same reads. |
| [1,000-block consensus runs, November 26](operator-block-range-2026-11-26.md) | Snapshot discovery and restore, peak memory, and final node-home size on 32-vCPU VMs. |
| [First operator sync runs, November 25](operator-sync-2026-11-25.md) | Earlier sync and DA pairs, including failed attempts and the reasons they were excluded. |
| [Operator comparison protocol](operator-sync.md) | How to reproduce paired runs and verify the results. |

See the [summary charts](https://celestiaorg.github.io/celestia-rs/#benchmarks) and [hardware requirements](../hardware.md) for operator-facing results.

## Block sync from genesis

- [Total time, December 2026](genesis-sync-time-2026-12.md) measures one node block-syncing mainnet from genesis to the tip over P2P (about 4 days) and estimates hybrid sync (verified changesets) at about 2 days.

- [Block sync benchmark](sync-bench.md) syncs a fixed window of mainnet blocks over p2p through the whole sync path (download, verification, block saving, execution), with reproduction commands.

## Replay, storage, and memory

- [Replay and full-node benchmarks](replay-and-node-benchmarks.md) covers the Mac Mini M4 comparisons, Linux reruns, application-state disk usage, and proposal pipeline tuning. It includes [reproduction commands](replay-and-node-benchmarks.md#reproduce-mac-mini-or-any-machine).
- [Memory and allocator benchmarks](memory.md) covers long-running memory soaks, RSS charts, and the mimalloc comparison.
- [Block execution speed, November 2026](block-execution-2026-11.md) records the execution-speed changes at mainnet height ~560k: what merged, what was measured and dropped, the method, and open follow-ups.
- [Block execution speed, December 2026](block-execution-2026-12.md) does the same at mainnet height 16.6M, with a ranked list of where the time goes now.
- [Profiling runbook](profiling-runbook.md) gives the exact steps to profile one replay window from a restored checkpoint home.
