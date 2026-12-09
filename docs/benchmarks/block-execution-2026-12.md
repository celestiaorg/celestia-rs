# Block execution speed at mainnet height 16.6M (December 2026)

This record covers the block-execution performance work of 2026-12-08. It lists what merged, what was measured and dropped (with the numbers, so the ideas are not tried again blind), how the runs were made, and what is still open. The November record is [block-execution-2026-11.md](block-execution-2026-11.md).

All runs replay mainnet blocks through the node's block executor (`crates/tier-5-node/celestia-rs/examples/replay_bench.rs`). Every run had 0 app-hash mismatches, and the arms of a comparison had the same `responses_digest`.

## Method

- **Machine:** `c4-standard-16-lssd` (16 vCPU, 60 GB RAM, local NVMe), with nothing else running.
- **Windows:** prepared homes in the benchmark bucket, `sync-perf/sync-bench/w<H>/{base,source}.tar.zst` (see [sync-bench.md](sync-bench.md)).

  | Window | Blocks | Txs per block | Note |
  |---|---:|---:|---|
  | 16,600,001–16,610,800 | 10,800 | 4.3 | The current era (v0.50 driver). The main window of this record. New: `w16600000` (made from the `rs-snapshots/16600000` snapshot). |
  | 2,850,001–2,852,000 | 2,000 | 6.6 | App version 2, legacy driver. Many disk reads from a cold cache. |
  | 4,150,001–4,152,000 | 2,000 | 4.8 | 3.8 MiB blocks. |

- **Command:** each run copies the home, drops the page cache and replays:

  ```sh
  replay_bench --home <window>/base --blocks-home <window>/source --blocks <N> --save-blocks true --per-block-csv blocks.csv
  ```

- **Order:** arms alternate (A B A B …), three to five runs per arm.
- **Noise:** `main` on the 16.6M window gave 11.37–11.72 ms/block over 12 runs on one day (±1.5%). A difference inside that spread is not a gain.
- **Cold start:** the first 2,000–3,000 blocks after a home is opened are slower (see "Findings"). For the 16.6M window the tables give the whole window and, where it matters, the blocks after the first 3,000 ("steady").
- **Profiles:** `perf record -F 499 --call-graph fp` with a frame-pointer build ([profiling-runbook.md](profiling-runbook.md)).

## Merged

Milliseconds per block on the 16.6M window, median of 5 runs (range):

| PR | Change | Before | After | Change |
|---|---|---:|---:|---:|
| #914 | Ed25519 commit signatures (block commits, IBC client updates) are checked in batches | 12.7 (12.5–12.8) ¹ | 12.5 (12.3–12.5) ¹ | −1.6%; −3.2% on the 2.85M window; process CPU time −13% |
| #931 | Validator record and operator address decode memo | 11.60 (11.54–11.68) | 10.99 (10.79–11.33) | −5.3%; −2.7% on the 2.85M window |
| #938 | Latest-value cache below gas metering, on by default (200,000 entries) | 10.99 (10.79–11.33) | 10.42 (10.22–10.51) | −5.2%; no change on the 2.85M window |
| #949 | The pruning batch is written in key order | 10.23 (10.21–10.45) ² | 10.16 (10.14–10.17) ² | −0.7% (inside the spread); process CPU time −5.3% (256.7 → 243.1 s); the `iavl-prune` thread from 4.2% to 0.14% of the process's CPU samples. With 4 CPUs: no change in ms/block (10.66 against 10.65, 3 runs) |

¹ Measured on the first 3,000 blocks of the window, before it was extended.
² Four runs, with #931 and #938.

**Start against end.** `main` at the start of the day (`dc2a157`) against `main` with #914, #931 and #938 (`0404afa`), 16.6M window, 10,800 blocks, five alternating runs each:

| | Start | End | Change |
|---|---:|---:|---:|
| ms/block, whole window | 11.95 (11.81–12.12) | 10.35 (10.18–10.51) | −13.4% |
| ms/block, after the first 3,000 blocks | 11.56 (11.43–11.70) | 10.03 (9.87–10.10) | −13.2% |
| Median block (p50), after the first 3,000 blocks | 10.07 | 8.53 | −15.3% |
| FinalizeBlock, ms/block | 5.63 | 4.34 | −22.9% |
| Commit, ms/block | 2.71 | 2.72 | none |

The other windows, three alternating runs each, and the 16.6M window with the process limited to 4 CPUs (`taskset -c 0-3`):

| Window | Start | End | Change |
|---|---:|---:|---:|
| 2.85M (2,000 blocks) | 19.94 (19.59–20.10) | 17.87 (17.83–18.58) | −10.4% |
| 4.15M (2,000 blocks) | 35.23 (34.62–36.09) | 33.49 (33.37–34.73) | −4.9% (the ranges almost touch) |
| 16.6M, 4 CPUs | 13.04 (12.84–13.17) | 10.74 (10.72–10.79) | −17.6% |

At 4.15M, 20 of the 33 ms are block validation (the data root of a 3.8 MiB block), which this work did not change.

The commit (2.7 ms) and the three small saves (1.3 ms) did not change. They are now 4.0 of the 10.0 ms of a steady block, and they are fsync and RocksDB write time: see "Open follow-ups".

#953 added no speed: it lets the differential runs against Go (`crates/fuzz-diff`) use a storage-backed store with the latest-value cache in verify mode (`FUZZ_RUST_STORE=backend`, odd seeds of the nightly run). With it, 23 delivery runs, 3,900 mutated proposals and 800 simulated txs against `celestia-appd` v10.6.0 had 0 mismatches. Replays with `--value-cache-verify true` on the three windows found no stale entry.

#931 and #938 are the work of earlier sessions (branches `claude/validator-decode-memo` and `claude/value-cache`). They were dropped in November because they gave little at height 559k, where blocks have many txs. At 16.6M a block has about 4 txs, so the fixed work per block (every validator's records in `begin_block` and `end_block`) is most of FinalizeBlock.

## Profile at 16.6M (`main` before #931, 10,800 blocks)

- **Run:** 11.6 ms/block (p50 9.7, p90 14.8); FinalizeBlock 5.7 ms, commit 2.8 ms.
- **Threads (all samples):** executor 39.4%, `rocksdb:low` 30.3%, `sig-check` 16.0%, `iavl-prune` 9.5%, `rocksdb:high` 4.5%.
- **Executor, inclusive shares:**

  | Part | Share | Detail |
  |---|---:|---|
  | FinalizeBlock | 57.2% | `begin_block` 25.7%, flush into the IAVL trees 12.6%, ante 6.6%, `end_block` 5.5%, working hash 3.7%, messages 1.6% |
  | `begin_block` | 25.7% | distribution 12.0%, slashing 7.2%, staking (historical info) 5.8% |
  | Commit | 24.0% | IAVL persist 12.3%, RocksDB write 14.7% (write-ahead log 5.6%, memtable insert 6.2%) |
  | State reads (`Context::get`) | 12.6% | IAVL tree walk 11.2% (now served by the value cache) |
  | `get_validator` | 9.8% | `Validator::decode` 6.7% (now served by the memo) |

- **Executor, largest self-time items:** `Remembered::get` 6.3%, SHA-256 5.8%, `Mutator::set` 4.6%, `_mi_page_malloc` 3.9%, RocksDB CRC32C 3.7%, node-cache `put` 3.1%.

## Where the time goes now

`main` with #914, #931 and #938, 16.6M window, 10.0 ms per steady block. Wall time by step:

| Rank | Step | ms/block | Share |
|---:|---|---:|---:|
| 1 | FinalizeBlock | 4.34 | 43% |
| 2 | Commit of the application: write to RocksDB 1.5 (write-ahead log, fsync, memtable inserts), IAVL persist 1.25 (node hashing and encoding) | 2.72 | 27% |
| 3 | Block validation before execution (commit signatures, data root) | 1.6 | 16% |
| 4 | The three small saves, each with an fsync: FinalizeBlock response 0.49, state 0.44, tx info 0.37 | 1.3 | 13% |

CPU profile of the same build (share of the executor thread's samples, inclusive; the executor is 35.5% of the process's samples, `rocksdb:low` 30.7%, `sig-check` 16.3%, `iavl-prune` 12.7% before #949, `rocksdb:high` 4.6%):

| Rank | Part | Share | Detail |
|---:|---|---:|---|
| 1 | Commit | 27.1% | RocksDB write 16.3% (memtable inserts 6.7%, write-ahead log 6.4%), IAVL persist 12.5% |
| 2 | `begin_block` | 17.4% | distribution `allocate_tokens` 7.6% (six store reads and writes per validator), staking historical info 4.9% (the old record is decoded only to be deleted: 1.8%) |
| 3 | Flush of the block's writes into the IAVL trees | 15.3% | `Mutator::set` 11.8% (5.4% self time), node loads from RocksDB 5.1% |
| 4 | Ante handlers | 7.2% | |
| 5 | SHA-256 (IAVL node hashes) | 6.4% | self time |
| 6 | State reads (`Context::get`) | 6.4% | was 12.6% before #938 |
| 7 | Allocator (`mimalloc` malloc and free) | about 9% | self time, all callers |
| 8 | Working hash | 4.3% | |
| 9 | IAVL node cache `put` | 4.2% | 3.5% self time |
| 10 | RocksDB CRC32C (software) | 4.0% | self time |

## Measured and dropped

| Idea | Result | Why it was dropped |
|---|---|---|
| Save the tx info (block store) and the FinalizeBlock response (state store) at the same time | −1.1% steady (11.14 → 11.02, 4 runs), inside the spread | The step it shortens ("rest": tx info, response, state) went from 1.30 to 1.17 ms. On local NVMe an fsync is about 0.3 ms, so there is little to overlap. On a network disk (below) it changed nothing either (16.74 → 16.60 ms/block). |
| Also save the state while the app commits | −2.0% steady on local NVMe (11.14 → 10.92, 4 runs); **−4.6% on a network disk** (16.74 → 15.97 ms/block, 3 runs, ranges 16.50–16.81 and 15.59–16.09) | "rest" went from 1.30 to 0.99 ms (2.80 to 2.08 on the network disk). It changes what a failed commit leaves behind: the state store can be one block ahead of the app (the handshake then replays the block on the app). Two tests pin the present behaviour (`apply_block_failures_leave_the_saved_state_at_the_previous_block` and blocksync's `home_restarts_after_a_crash_between_block_save_and_app_commit`), so this is a decision for the maintainers, not a silent change. See "Open follow-ups". |
| Partitioned index and filter blocks for the application database | −0.5% steady (4 runs); −2.4% to −4% on the first 3,000 blocks | Inside the spread once the window is long. The effect is real after a restart (FinalizeBlock −0.44 ms on the first 3,000 blocks: the first read of each new SST file loads a 1–2 MiB filter block). |
| Direct I/O for flush and compaction of the application database | −7% on the first 3,000 blocks of 16.6M, **+4%** (slower) on the 2.85M window | Compaction output no longer goes through the page cache, so reads of new files go to the disk: FinalizeBlock 10.3 → 12.8 ms at 2.85M. |
| RocksDB `SingleDelete` for pruned IAVL nodes and orphan records | −7% on the first 3,000 blocks of 16.6M; no change on the 2.85M window; not measured on the long window | See "Findings". Its gain was mostly fewer write stalls during the cold start. A broken single-delete contract (a key deleted twice) is a compaction error in RocksDB 10 (`enforce_single_del_contracts`), and `rust-rocksdb` 0.24 has no safe call for it. |
| Larger application memtable (512 MiB) | −4% on the first 3,000 blocks | The window then holds no flush at all. Not a steady-state result. |
| Build the RocksDB write batch in one buffer instead of one FFI call per entry | not built | `rocksdb_writebatch_put` is 2.3% of the executor at 2.85M. It needs the batch's wire format written by hand. |
| Read the slashing parameters once per block instead of twice per validator | not built | The decode is 0.7% of the executor; the reads are now cache hits. |
| Hash each dirty IAVL node once per commit (`claude/executor-speed`, with the memo kept in version snapshots) | −0.7% (10.94 → 10.86, 3 runs, ranges 10.92–11.05 and 10.85–11.06), inside the spread | The commit got 0.29 ms shorter (2.73 → 2.44) but FinalizeBlock got 0.07 ms longer. Measured on `main` with #931, before #938. |
| Write the commit batch in key order too (as #949 does for the pruning batch) | +0.8% slower (10.30 → 10.38, 4 runs, ranges 10.10–10.35 and 10.29–10.49) | The RocksDB write of the commit went from 1.44 to 1.55 ms. The commit batch is already close to key order (stores in name order, nodes by nonce, orphan records sorted), so the sort only costs time. |
| SSE4.2 and PCLMULQDQ target features, so that RocksDB uses its hardware CRC32C | −0.9% (11.49 → 11.39, 4 runs), inside the spread | RocksDB's log then says "Fast CRC32 supported". The commit got a little faster and FinalizeBlock a little slower (5.57 → 5.65 ms). Not worth a higher CPU baseline for every x86-64 build. |

## Findings

- **The cold start is slow, and it is not the steady state.** For the first 2,000–3,000 blocks after a home is opened, each RocksDB write-ahead log is a new file that grows. An fsync of a growing file commits the file system journal, and with ext4's ordered mode that commit waits for the dirty pages of compaction output. On the 16.6M window this gave about 100 blocks of 100–400 ms among the first 3,000 (mean 12.6 ms/block against a median of 9.7). After the first memtable flushes, the logs are recycled files and the stalls stop: later blocks have a mean of 11.2 and a median of 9.6. A 2,000- or 3,000-block window from a fresh copy therefore measures mostly the cold start. Several I/O ideas above looked 4–11% better on such a window and were inside the noise on the long one.
- **Pruning doubles the writes of the application database.** At 16.6M a block writes about 1,600 IAVL nodes and 1,600 orphan records, and pruning later deletes the same number of each: about 6,500 entries per block, 425 KB of keys and values for 43 KiB of new node data. Three quarters of what a memtable flush writes are tombstones. The 128 MiB memtable fills every 250 blocks, and `rocksdb:low` (compaction) uses 30% of the process's CPU time. This does not slow the executor much in the steady state, but it is most of the disk writes.
- **RocksDB's CRC32C runs in software.** RocksDB 10 no longer detects SSE4.2 at run time on x86: it uses the fast CRC32C only when it is compiled with `-msse4.2 -mpclmul`, which `librocksdb-sys` passes only when the Rust target features include them. The default `x86_64-unknown-linux-gnu` target does not. The write-ahead log's CRC32C is 3.2% of the executor's CPU time, but building with those features did not make the replay measurably faster (see the table above).

## Open follow-ups

- **Orphan records as one value per version, or `SingleDelete` for pruning:** both cut the tombstones described above. The first changes the on-disk format; the second needs a proof that no key is deleted twice, and a safe binding.
- **Network disks:** with the home on a Hyperdisk Balanced volume instead of local NVMe, the 16.6M window takes 16.7 ms/block instead of 11.5 (`main` before #931): the commit is 4.2 ms instead of 2.7, and the three small saves 2.8 ms instead of 1.3. A block has five fsynced writes (block, tx info, response, app commit, state). Saving the state while the app commits removed one of them from the executor's path (−4.6%, table above), at the price of a new crash state. A variant that keeps the present failure behaviour: write the state without an fsync and sync the state store before the next block is saved (the response write of the next block already makes it durable; only the block store must not get ahead of it). Not built.
- **The next profile:** `begin_block` after #931 and #938 (distribution's `DecCoins` decodes, the historical-info record that is decoded only to be deleted), and the write path (IAVL persist, memtable inserts), which is now the largest part of a block.
