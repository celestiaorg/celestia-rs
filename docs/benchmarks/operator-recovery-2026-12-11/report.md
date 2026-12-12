# Recovery comparison: results

Machine `n2-highcpu-32`, 32 vCPUs, 31.3 GiB RAM, CPU Intel(R) Xeon(R) CPU @ 2.60GHz (gfni, sha_ni, avx512f, vaes), data disk `nvme-raid0:4`.
Schedule: halt height 16720720, app hash check at 16721353, downtime 60 min (go of the first pair).

- p1: sync=valid at_tip=valid downtime=valid catchup=valid

## Cold state sync (same-second start)

| Metric | Pair | Go | celestia-rs | celestia-rs / Go |
| --- | --- | ---: | ---: | ---: |
| Time to verified tip (min) | p1 | 30.2 | 27.8 | 0.92 |
| Time to verified tip (min) | median | 30.2 | 27.8 | 0.92 |
| Snapshot discovery (min) | p1 | 15.3 | 25.4 | 1.66 |
| Snapshot discovery (min) | median | 15.3 | 25.4 | 1.66 |
| Snapshot restore (min) | p1 | 14.1 | 1.7 | 0.12 |
| Snapshot restore (min) | median | 14.1 | 1.7 | 0.12 |
| Peak cgroup memory (GiB) | p1 | 12.43 | 7.63 | 0.61 |
| Peak cgroup memory (GiB) | median | 12.43 | 7.63 | 0.61 |
| Peak process RSS (GiB) | p1 | 8.56 | 3.51 | 0.41 |
| Peak process RSS (GiB) | median | 8.56 | 3.51 | 0.41 |
| CPU time (min) | p1 | 19.4 | 2.7 | 0.14 |
| CPU time (min) | median | 19.4 | 2.7 | 0.14 |

## Catch-up after downtime (same-second restart)

| Metric | Pair | Go | celestia-rs | celestia-rs / Go |
| --- | --- | ---: | ---: | ---: |
| Time to verified tip (min) | p1 | 0.8 | 0.5 | 0.57 |
| Time to verified tip (min) | median | 0.8 | 0.5 | 0.57 |
| Catch-up speed (blocks/s) | p1 | 25.4 | 44.5 | 1.75 |
| Catch-up speed (blocks/s) | median | 25.4 | 44.5 | 1.75 |
| Peak cgroup memory (GiB) | p1 | 3.75 | 1.89 | 0.50 |
| Peak cgroup memory (GiB) | median | 3.75 | 1.89 | 0.50 |
| Peak process RSS (GiB) | p1 | 3.23 | 1.04 | 0.32 |
| Peak process RSS (GiB) | median | 3.23 | 1.04 | 0.32 |
| CPU time (min) | p1 | 1.7 | 0.8 | 0.46 |
| CPU time (min) | median | 1.7 | 0.8 | 0.46 |

p1: caught up 1286 blocks (celestia-rs) and 1292 (Go) from height 16720720; app hash at 16721353 matched the reference on both.

Times run from the common start (or restart) second to the first poll that meets the tip rule (5 s polls). Memory and CPU are those of the phase's own systemd unit; RSS is sampled at each poll.
