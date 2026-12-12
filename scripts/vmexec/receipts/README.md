# F1.8 receipt replay on Compute Engine

`receipt-seg.sh` replays one segment of Mainnet or Mocha with
`celestia-rs follow --receipts` and uploads each receipt ledger to
`gs://fibreda-celestia-rs-genesis/<GCS_PREFIX>/<chain>-<start>/`. It runs as a
`vmexec job --restart --boot` on a `--gcs` VM (see `../README.md`), so a
crash, an RPC error or a VM restart resumes the same home with a new ledger.
A run that ends `failed` (an app hash or result mismatch) stops the segment
for good and leaves `status.json` at `failed`.

The segment plan and the trust hashes come from the stopped Mac replay in
PR #1002. Mainnet segments start from the Go checkpoints in
`go-snapshots/<H>/3/`. Mocha starts from genesis.

```sh
V=scripts/vmexec/vmexec
C=<full candidate commit>   # the commit the binary is built from
$V create NAME --purpose f18-replay --machine-type n2-standard-16 --data-gb 400 --keep-data --hours 96 --gcs
$V ship NAME                # with C checked out locally
$V build NAME
$V push NAME scripts/vmexec/receipts/receipt-seg.sh /usr/local/bin/receipt-seg.sh
$V job NAME start seg-12000000 --restart --boot \
  --status-cmd 'grep "follow exited\|follow celestia" log | tail -1' -- \
  env CANDIDATE=$C TRUST_HASH=C6DC0346... bash /usr/local/bin/receipt-seg.sh celestia 12000000 12500000
```

Check progress without the VM: `gcloud storage cat gs://…/<GCS_PREFIX>/*/status.json`.
Join the ledgers with `scripts/quality/follow_receipt_join.py`.

Tests: `bash scripts/vmexec/receipts/test.sh` (offline, fake binary and bucket).
