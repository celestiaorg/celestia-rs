Machine: Linux x86_64, Intel(R) Xeon(R) CPU @ 2.60GHz, 32 CPUs, 31.3 GiB RAM

### A. App-only replay (509 heights, 381520 txs, 37 blocks over 2 MiB, max block 21.2 MiB)

Rust/Go ratio: < 1 means Rust is faster / smaller.

| metric | Go celestia-appd | celestia-rs | Rust/Go |
|---|---|---|---|
| FinalizeBlock+Commit, all blocks p50 | 674.9 ms | 211.5 ms | 0.31x |
| FinalizeBlock+Commit, all blocks p99 | 10552.8 ms | 1235.0 ms | 0.12x |
| FinalizeBlock+Commit, light blocks p50 | 674.3 ms | 210.7 ms | 0.31x |
| FinalizeBlock+Commit, light blocks p99 | 10552.8 ms | 1233.7 ms | 0.12x |
| FinalizeBlock+Commit, heavy blocks p50 | 701.8 ms | 214.8 ms | 0.31x |
| FinalizeBlock+Commit, heavy blocks p99 | 848.7 ms | 1307.1 ms | 1.54x |
| FinalizeBlock p50 | 575.7 ms | 146.6 ms | 0.25x |
| FinalizeBlock p99 | 750.8 ms | 1148.8 ms | 1.53x |
| Commit p50 | 93.0 ms | 65.4 ms | 0.70x |
| Commit p99 | 9845.1 ms | 687.0 ms | 0.07x |
| PrepareProposal, max-size squares p50 | 326.0 ms | 246.5 ms | 0.76x |
| PrepareProposal, max-size squares p99 | 406.1 ms | 318.3 ms | 0.78x |
| ProcessProposal, max-size squares p50 | 313.3 ms | 146.1 ms | 0.47x |
| ProcessProposal, max-size squares p99 | 402.3 ms | 210.7 ms | 0.52x |
| PrepareProposal, light blocks p50 | 234.2 ms | 50.2 ms | 0.21x |
| PrepareProposal, light blocks p99 | 278.5 ms | 57.9 ms | 0.21x |
| ProcessProposal, light blocks p50 | 209.0 ms | 48.4 ms | 0.23x |
| ProcessProposal, light blocks p99 | 246.2 ms | 51.4 ms | 0.21x |
| execution throughput | 0.81 blocks/s (610 tx/s) | 3.46 blocks/s (2592 tx/s) | 0.24x |
| CheckTx (new) throughput (381520 txs) | 2550 tx/s | 5940 tx/s | 0.43x |
| CheckTx (recheck) throughput (470733 txs) | 6737 tx/s | 9573 tx/s | 0.70x |
| app RSS at end (peak) | 2593 MB (4318) | 2955 MB (3491) | 1.14x |
| app state on disk at end | 456 MB | 732 MB | 1.61x |
| app hash mismatches vs recording | 0 / 509 | 0 / 509 | |
