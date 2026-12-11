# Operator sync comparison

The Go reference is [celestia-app v11.0.0](https://github.com/celestiaorg/celestia-app/releases/tag/v11.0.0), commit `58be8ae90d00518800df5506b3a1e988f009c1c6`. Record the Rust commit and both executable checksums. The [2026-11-25 runs](operator-sync-2026-11-25.md) are the first v11 cloud measurements. The [2026-11-26 runs](operator-sync-2026-11-26.md) validate the old-snapshot fix and compare the DA stacks over an equal retained range and matching client reads. The [October Mac Mini measurements](replay-and-node-benchmarks.md#results-mac-mini-m4-2026-10-20-b1-reference) remain a separate v10.4.0 series.

## What to time

Run non-validating consensus full nodes with DA bridge services disabled on both sides. Use the same chain ID, verified genesis digest, peer set, pruning and transaction indexing policy. Include any historical binaries and upgrade restarts needed for genesis replay. Verify that archive peers actually serve height 1 through the target and that each implementation supports those historical versions. A missing interval or unsupported upgrade is a recorded failure.

| Starting point | Start the timer | Finish |
| --- | --- | --- |
| State sync | First process launch with empty data, identical trust inputs, snapshot height and providers | First verified tip |
| Genesis prefix | First process launch with verified mainnet genesis installed and empty data | Execution of a fixed height H, verified against the app hash in signed header H+1 |

Provision identical dedicated Linux VMs and empty data disks in the same zone. Start the pair together. Record the machine and disk types, vCPU count, RAM, disk capacity, OS, network, software and configuration. Keep providers outside the measured VMs. Record actual snapshot height, restore completion and first post-restore commit separately. Discard a paired comparison if different snapshots were restored.

Poll local and independent reference RPCs every five seconds. Record monotonic elapsed time, local height, reference height and catching-up state. Count a node as at tip when catching_up is false and it is within one block of the reference on two consecutive polls with advancing local heights. Verify the chain ID and local block ID against the reference at the common height. Use the first qualifying poll as finish time after confirmation. Also record time to a common fixed checkpoint for pairs whose live tips differ. Timeouts, divergent hashes and interrupted runs get the last verified height and reason. Do not extrapolate a finish time.

## Mainnet prefix and optimization trials

Start with H = 10, the height covered by the retained v1 conformance window. On 2026-11-24 a local preflight with the v0.1.0-rc.9 Linux release and the canonical mainnet genesis (SHA-256 `9727aac9bbfb021ce7fc695a92f901986421283a891b89e0af97bc9fad187793`) stopped at InitChain with `gov genesis params are nil`. The genesis has separate deposit, voting and tally parameters. No block executed. On 2026-11-25 the node learned to read the genesis app version 1 and to store these gov parameters as cosmos-sdk v0.46 does. InitChain now stops later, at IBC: `invalid ibc channel genesis state parameters: upgrade timeout timestamp invalid: 0: upgrade timeout is invalid`. Later on 2026-11-25 the node gained an app version 1 state machine (a cosmos-sdk v0.46 driver with the v1 store set). The [historical replay test](../../conformance/README.md#historical-mainnet-replay) then executed heights 1 to 10 from this genesis and matched every app hash. A transaction that reaches a v1 behavior that is not ported yet stops the node with an error naming the height and the transaction.

Require historical initialization and matching commitments before timing this prefix. Extend H only after a successful run; hold H and inputs constant across optimization trials. Time initialization and subsequent block execution separately. Profile baseline CPU, storage I/O and peer wait time before changing the implementation. Compare the baseline and candidate on fresh volumes with identical verification enabled and report repeated durations and hash checks. A later checkpoint is a separate series with its own start height.

For cloud trials, preprice both machines, disks, IPs and network charges together. Bound runtime and traffic, use disposable auto-deleted disks, and include cleanup headroom within the $10 ceiling for each comparison. A billing alert alone cannot enforce that ceiling.

## Resources and reporting

- Place the node and its child processes in a dedicated cgroup v2 service. Report peak cgroup memory (includes charged file cache), sampled process-tree RSS with its sampling interval, and steady-state memory after 30 minutes at tip. Preserve the cgroup peak before stopping the service, including across any upgrade restarts.
- Use an empty, dedicated data filesystem. Report allocated bytes for the whole node home, block store, application state and snapshots. Sample filesystem used bytes during sync for a high-water mark. Report the initial baseline and retained height range. For an equal-height comparison, use a matched checkpoint run stopped gracefully at the same height and take the disk measurements after shutdown.
- Record elapsed times, peak RAM, steady-state RAM, peak disk and final allocated bytes in original units for each implementation and trial. Keep raw timestamped measurements, configuration, peer IDs and the verification receipt. Run three cold pairs if the budget allows, publishing each pair and the median. Label a single pair as one observation. Record failed attempts alongside completed runs.
- Benchmark the integrated DA bridge separately against the Go consensus-plus-bridge stack, with matching DA retention and client workload. Consensus-only measurements do not quantify the resource cost of serving DA.

## Running the campaigns

[`operator-benchmark.yml`](../../.github/workflows/operator-benchmark.yml) runs these comparisons without SSH. Dispatch it from `main`. `provision` creates every pair in one call: two identical `n2-standard-8` VMs with an empty 200 GB `pd-balanced` data disk each, in `us-central1-a` (the execution and recovery campaigns below use `n2-highcpu-32` with local NVMe SSDs). Each VM deletes itself at its maximum run duration. Each VM runs [`scripts/bench/vm.sh`](../../scripts/bench/vm.sh) from its startup script. It builds its executable outside the timed interval: celestia-rs from `rust_commit` with `--features da-light`, or celestia-app `v11.0.0` with `make build` (multiplexer). Then it starts one node as a transient systemd service in `benchnode.slice` and polls it. Both sides get the same genesis, seeds, peers, trust inputs, pruning (`custom`, 100 versions, interval 10, 3000 retained blocks), snapshots off and no transaction index. The VMs use Standard Tier networking and cap egress at 4 Mbit/s.

| Campaign | Dispatch inputs | VM lifetime | Worst-case price |
| --- | --- | --- | --- |
| Genesis prefix | `action=provision campaign=genesis-prefix height=10` and, if needed, archive `peers` | 3 h | $3.51 |
| State sync | `action=provision campaign=state-sync pairs=1` (up to 3 concurrent cold pairs) | 4 h | $4.68 per pair |
| DA bridge | `action=provision campaign=bridge pairs=1` | 3 h | $3.51 per pair |
| Block execution | `action=provision campaign=execution` | 4 h | $5.92 (one `n2-highcpu-32`, 4 local SSDs) |
| Recovery | `action=provision campaign=recovery pairs=1` | 5 h | $14.80 per pair (`n2-highcpu-32`, 4 local SSDs) |

| Block range | `bash scripts/bench/cloud.sh provision` (local dispatcher, below) | 4 h | $11.84 per pair (`n2-highcpu-32`, 4 local SSDs) |

`rust_commit` defaults to the dispatching commit. Extend `height` only after a successful run. The workflow's header comment has the price arithmetic. Every dispatch prints the upper-bound price (every VM at list price for its whole lifetime) in the job summary, and `preflight` and `provision` refuse when it exceeds `max_usd` (default 25). The job summary prints the run ID and the deletion time.

Genesis prefix polls every second until the local height reaches H. It waits for H+1, then compares the local header H+1 app hash with the reference RPC and runs `packaging/check-apphash.sh`. CometBFT serves RPC only after its ABCI handshake, so `rpc_up_s` includes InitChain on Go. `first_height_s` and `target_s` bound block execution at poll resolution. State sync polls every five seconds until the tip rule above holds. It then checks the chain ID and block ID at the local height and stays at tip for 30 minutes. A stopped service, no height change (30 minutes for genesis prefix, 60 for state sync) or the deadline ends the run with the last height and a reason.

Both bridge-campaign VMs first sync consensus with DA disabled and verify the tip against mainnet. celestia-rs then restarts with its integrated bridge. The Go VM starts celestia-node `v0.36.0` (commit `d5dfb21a0885622828e30e8e2daf50e5d1bb72b2`) in the consensus service’s cgroup slice. On a fresh index Rust starts at the oldest locally retained consensus block. The runner sets Go’s `[Header.Syncer].SyncFromHeight` to its local consensus base before starting the bridge. Both bridges keep their normal time-based DA retention.

Provisioning fixes the same future mainnet height H for every VM, about 90 minutes ahead using the previous 100 block timestamps. Each bridge must report its expected tail and a local head of exactly H at entry and H+600 at exit. At both boundaries Go must also report a contiguous sampled chain through the local head with zero failed heights. The client reads share (0,0) at the tail, H, and every 20 blocks through H+600. It records the 32 heights and returned shares in `da-reads.tsv`. A valid pair has matching snapshots, verified tips, the same observed DA bounds and matching SHA-256 receipts. Missing the scheduled block, losing the tail, and failed reads disqualify a run. Uncontrolled public peer traffic can still differ.

`da-memory.tsv` measures the 600-block window independently of the initial state sync. It records cgroup current bytes, process-tree RSS in KiB, cumulative CPU microseconds, anonymous and file bytes, and filesystem usage at both endpoints and approximately every five seconds. The pre-DA snapshot-to-tip memory figures are in `sync_peak_B` and `sync_tip_rss_KiB`. Use the maximum of those samples for window memory and subtract endpoint CPU counters for window CPU time. `slice_peak` covers the full process lifetime, including both Rust services across the restart. Compare DA-client figures only for pairs with a `valid` bridge verdict.

The block-range campaign is the consensus-only equal-height comparison. Provisioning fixes a future height H (`--lead-min`, default 60 minutes ahead) and a block count N (`--blocks`, default 1000) for every VM. Each node state-syncs and verifies its tip as above, and must be at tip before H; a node that is not is a failure (`missed_range_start`). Both sides set `halt-height = H+N+1` (celestia-rs also gets `--halt-height`), so each stops before executing H+N+1. From the first poll at or above H to the first at or above H+N, polls run every 5 s (1 s within three blocks of either boundary) and `range-memory.tsv` samples cgroup memory, process-tree RSS, CPU and filesystem use. The runner then waits up to 3 minutes for the halt, records the last committed height from `/abci_info`, stops the service and measures `du` and filesystem use after shutdown. A node that does not halt is stopped anyway with its actual height. The summary `range` object holds the window statistics, retained heights and end state; `host` records the machine, CPU flags and data disk layout. A pair is `valid` only with matching snapshots, the same schedule and the same final committed height; otherwise the verdict names the gap, for example `discard:different_final_heights:rs=…,go=…,diff=…`.

The disk campaign (`cloud.sh provision --campaign disk`) is the equal-height disk comparison by component. Both nodes of a pair start at the same second, `--start-lead-min` (default 45) after provisioning, so the build time does not decide which node starts first. Each node stops at three checkpoints:

| Checkpoint | Height | How the node stops |
| --- | --- | --- |
| a | The restored snapshot height | `halt-height` is the trust height, which is below every usable snapshot. The first block after the restore halts the node. |
| b | H + `--b-blocks` (default 1000) | `halt-height` is one above it. H is the scheduled height, `--lead-min` ahead. |
| c | H + `--blocks` (default 10000) | The same. |

At each stop the runner records `du -sB1` and `du -sB1 --apparent-size` of the node home, of each entry of the home and of each entry of `data/`. It records each version directory of the multiplexer `bin` directory and whether `bin` is inside the node home. After checkpoint c it runs a full manual compaction of every database directory and measures again. The compaction program is built on the VM from the storage library of the node (`kvdb` with RocksDB for celestia-rs, Pebble for Go), because neither node has a command that compacts its application database. Every 5 minutes `disk-samples.tsv` gets the allocated bytes of the same entries and the filesystem use.

Both implementations exit at a halt height. The runner therefore verifies a checkpoint at height X after the next start (the last one after a start without a halt height): the local block ID of X and the app hash in the local header X+1 must equal those of a reference RPC. A node commits X+1 only after it compared that app hash with its own state after X. In the same step the runner records the retained block range from `/status` and finds the oldest application-state version that answers `abci_query` by bisection.

`--arms` selects the configurations of each pair, with one VM for each node: `custom` (the pruning above), `default` (each implementation's own `pruning` and `min-retain-blocks`; snapshots stay off) and `nofastnode` (Go only: `custom` with `iavl-disable-fastnode = true`). `collect` prints one verdict for each checkpoint, for example `pair p1 custom: a=valid b=valid c=discard:different_heights:rs=…,go=…`. A checkpoint is valid when both nodes started within 10 s of each other (for a node whose state sync was retried, the start of the attempt that reached checkpoint a; `attempt_starts` lists every attempt), both verified it and both stopped at the same height. The nodes must also have restored the same snapshot, unless both block stores were already pruned past both snapshots. [`scripts/bench/disk_report.py`](../../scripts/bench/disk_report.py) turns one or more `collect` directories into tables by component with medians.

[`scripts/bench/cloud.sh`](../../scripts/bench/cloud.sh) creates the same VMs with local `gcloud` credentials: `provision` (prints an upper-bound price and refuses above `--max-usd`, default $40), `status`, `collect` and `delete`, each with `--dry-run`. It defaults to `n2-highcpu-32` (Ice Lake or newer) with 4 local NVMe SSDs striped as RAID 0; `--data-disk-gb` and `--data-disk-type` select a persistent disk instead. Resources carry `owner=claude-blog-bench` and `bench-run=<run-id>` labels, and `status` and `delete` match only both. [`scripts/bench/report.py`](../../scripts/bench/report.py) turns a `collect` directory into a table of time to tip, range peak memory and node home size per valid pair, with medians.

### Block execution campaign

`campaign=execution` runs the [B1](replay-and-node-benchmarks.md) app-only replay (phase A) unattended on one idle `n2-highcpu-32` VM (Ice Lake or newer) with four local NVMe SSDs striped as RAID 0. No mainnet node runs. The VM builds the Go tooling of the 2026-11-25 B1 run at v11.0.0 (`APP_VERSION=v11.0.0 CORE_VERSION=v0.42.8 GOTOOLCHAIN=go1.26.10 conformance/devnet/build-bins.sh`) and, from `rust_commit`, `abci-recorder`, `bench_load`, `abci_bench` and `celestia-rs` with default features. It then runs `gen-chain.sh` with its defaults and `BENCH_PHASES=A run.sh` on the data disk, so both apps replay the same recording one after the other. The VM is named `bench-execution-<run>-p1-both`; `pairs` sets the number of such VMs.

The summary's `execution` object holds both apps' FinalizeBlock+Commit, PrepareProposal and ProcessProposal (max-size squares and light blocks) p50 and p99, execution blocks/s and tx/s, CheckTx tx/s, app RSS at the end (and peak), app state on disk and app-hash mismatches against the recording. It also holds the recorded chain's `meta.json`, both Go build recipes (module, source commit, compiler), the SHA-256 of each executable, the time of each step and `run.sh`'s `results.md`. `host` records the CPU model, the full CPU flag list, vCPUs, RAM and the data disk layout. The status is `done-ok` only when both apps compared every app hash with 0 mismatches. `collect` prints `pair p1: valid` (or, for example, `discard:app_hash_mismatches:rs=0,go=2`) and adds `results.md` to the job summary. Results are collectable about 1.5 hours after provisioning.

### Recovery campaign

`campaign=recovery` compares a cold state sync and a catch-up after downtime on pairs of identical `n2-highcpu-32` VMs with four local NVMe SSDs, one running the Go multiplexer build of the other campaigns and one celestia-rs. Both get the configuration above. Provisioning fixes, for every VM, a trust height 50 blocks below the tip (as the disk campaign, so that only the newest snapshots are usable) and a schedule from the time the last 100 blocks took (`bench_recovery_schedule` in [`lib.sh`](../../scripts/bench/lib.sh)):

| Phase | What happens | Recorded |
| --- | --- | --- |
| 1. Cold state sync | Both nodes start in the same second, 45 minutes after provisioning. | Time to the first verified tip (tip rule and block ID check above), snapshot height, discovery (start to "Offering snapshot") and restore ("Offering snapshot" to "Snapshot restored"), peak cgroup memory and CPU time of the unit, peak process RSS. |
| 2. At tip | Both follow the chain to H, the height expected two hours after provisioning, with `halt-height` H+1: each commits H and refuses H+1. A node not at tip before H fails (`not_at_tip_before_halt`). | Last committed height (from `/abci_info`, or one below the logged halt height when the process exited) and the halt time. |
| 3. Downtime | Both stay stopped until the restart time, one hour after the expected time of H (about 1,200 blocks at 3 s). A node that halts after it fails (`halted_after_restart_time`). | |
| 4. Catch-up | Both restart in the same second on the same home, with state sync and the halt height off. | Time to the first verified tip, blocks per second from H to that tip, peak cgroup memory, peak RSS and CPU time of the new unit, and the block ID and next-header app hash at the check height (halfway through the downtime) against the reference RPC. |

The VM publishes each phase as it completes (guest attribute `recovery`). `collect` prints one verdict for each phase, for example `pair p1: sync=valid at_tip=valid downtime=valid catchup=valid`. A phase is `discard:<reason>` when the start times differ by more than 10 s (`start_skew`), a tip or the app hash check is not verified, the snapshots differ (sync only), a node did not commit exactly H, or a node halted late or restarted early. `at_tip` and the later phases count only after a valid earlier phase. A different snapshot does not invalidate the catch-up. [`scripts/bench/recovery_report.py`](../../scripts/bench/recovery_report.py) turns a `collect` directory into a table for each phase, one row per valid pair and the medians; `collect` adds it to the job summary. Results are collectable about 3.5 hours after provisioning. The VMs delete themselves after 5 hours.

### Dispatch, collect and delete

```bash
# preflight (permissions and price), then provision; note the run ID of the provision dispatch
gh workflow run operator-benchmark.yml --ref main -f action=preflight -f campaign=recovery -f pairs=1
gh workflow run operator-benchmark.yml --ref main -f action=provision -f campaign=execution
gh workflow run operator-benchmark.yml --ref main -f action=provision -f campaign=recovery -f pairs=1
# after the results are collectable, and before the VMs delete themselves
gh workflow run operator-benchmark.yml --ref main -f action=collect -f campaign=recovery -f pairs=1 -f run_id=<run>
gh workflow run operator-benchmark.yml --ref main -f action=delete -f campaign=recovery -f pairs=1 -f run_id=<run>
```

With the default `max_usd` of 25, one execution run and one recovery pair cost at most $20.72, and the same again for one retry of each stays below $50. Two or three recovery pairs need a higher `max_usd`.

### Results

Each VM stops its node, preserving the cgroup peak first, and publishes guest attributes under `bench/`: `status`, `summary` (JSON) and `raw-0`… (compressed polls, logs, configuration and `du` per data directory). Dispatch `action=collect` with the same `campaign`, `pairs` and `run_id` before the deletion time. Its job summary shows each VM's status; if one does not read `done-…` yet, dispatch it again later. The artifact `operator-bench-<campaign>-<run_id>` keeps the results for 90 days and lists pair validity. A pair that restored different snapshots is `discard:different_snapshots`. Then dispatch `action=delete` to stop charges early. Record each run, including failures, in a dated `docs/benchmarks/operator-sync-<date>.md` with its run ID and artifact. Do not add it to this protocol.
