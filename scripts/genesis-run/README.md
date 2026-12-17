# Sync Celestia mainnet from genesis (one build, one home)

These scripts run one celestia-rs node that block-syncs Celestia mainnet
from height 1 over P2P, follows the tip, and records evidence that each
height matched the network. Every VM and disk the scripts use carries
`owner=claude-genesis`. The scripts never delete anything. Peer addresses
and node IDs travel only through instance metadata and the run's bucket.

| File | Runs on | What it does |
| --- | --- | --- |
| `run.sh` | your machine (gcloud) | `plan` prints the commands and the price, `provision` creates the two VMs, `status` shows progress |
| `vm-startup.sh` | both VMs | fetches celestia-rs at the pinned commit and runs `peer.sh` or `node.sh` from that commit |
| `peer.sh` | archive peer VM | serves stored blocks from the archive disk (read-only) |
| `node.sh` | node VM | builds celestia-rs, makes a fresh home, starts block sync, the watcher and the 5-minute samples |
| `watcher.py` | node VM | compares every height with a reference and fails closed |
| `sample.sh` | node VM, every 5 min | appends to `heights.tsv`, uploads progress, hourly uploads the checks |
| `report.py` | node VM or a copy of the run directory | judges the run against the pass criteria |

## The two VMs

**Archive peer** (`genesis-peer-<run>`, `n2-standard-8`): the existing
archive disk is attached with `--disk name=<disk>,device-name=archive,mode=ro`.
`run.sh provision` attaches it only if it carries `owner=claude-genesis` and is
not attached elsewhere. The peer needs:

- `blockstore-rpc` from `conformance/blockstore-rpc` at the pinned commit,
  built with Go `BENCH_GOLANG` (`scripts/bench/lib.sh`, checksum checked).
- The directory on the disk that holds `blockstore.db` and `state.db`
  (Pebble). `peer.sh` finds it by search (depth 5), or reads it from the
  `genesis-archive-dir` metadata key. The disk is mounted `ro,noload`.
- Its p2p node key on the boot disk (`/var/lib/genesis-run/p2p`).
- It serves block sync on port 26656 and RPC on 26657, inside the VPC only
  (the default internal firewall rule). It writes `peer.txt`
  (`id@ip:26656`) and `archive-rpc.txt` to the run's bucket.

If `blockstore-rpc` cannot open the read-only Pebble store (it opens it
read-only, but a lock file needs a writable directory on some versions),
attach a snapshot copy of the disk in read-write mode instead. The
original disk then stays untouched.

**Node** (`genesis-node-<run>`, `c4-standard-16-lssd`: 16 vCPU, 60 GB RAM,
two local NVMe SSDs striped as RAID 0): an empty home, `celestia-rs init
genesis-sync --network mainnet`, and `celestia-rs start` with the archive peer
as a persistent peer. These settings change:

- state-sync snapshots off;
- `min-retain-blocks = 20000`, so the watcher reads each height before it is pruned;
- `p2p.addr_book_strict = false` and `p2p.flush_throttle_timeout = 1ms`, for the archive peer.

The node is never restarted automatically. If it exits, the run stops there.
Local SSD data does not survive a VM stop, so a stop ends the run: the next
boot writes `ALERT`.

The Dec 2026 benchmark ([genesis-sync-time-2026-12.md](../../docs/benchmarks/genesis-sync-time-2026-12.md))
took 100 hours to the tip on this machine type with an in-zone archive peer,
and expected about 3.5 days on `main`. Then the node follows the tip for 24 hours.

## Checks

- **The node itself.** Before it executes block H+1, block sync checks that
  the app hash and last results hash in header H+1 equal the state the node
  computed for H, and stops at the first difference.
- **`watcher.py`, every height.** It compares the node's block ID, app hash
  and last results hash with the archive peer's RPC for the heights the
  archive stores, and with the public RPC above them. An equal block ID
  means an equal header.
- **Spot checks.** Every 1,000th height, each upgrade height and its
  neighbours, and the double-sign evidence heights are also compared with
  the public RPC.
- **Executed state.** Each pass also samples the node's executed state
  (`/abci_info`) against the next header.
- **Fail closed.** A height counts only after a comparison. If a source does
  not answer or does not have the height, the height goes to `gaps.tsv` and
  stays open in `state.json` until a retry compares it.

## Run

```sh
# 1. Read list prices for the zone, then plan (creates nothing):
scripts/genesis-run/run.sh plan --run-id g1 --commit <40-hex main commit> \
  --archive-disk archive-peer-1-data --node-usd-hour <c4-standard-16-lssd> \
  --peer-usd-hour <n2-standard-8>
# 2. Create the peer, then the node (same flags; --dry-run prints only):
scripts/genesis-run/run.sh provision ...same flags...
# 3. Progress:
scripts/genesis-run/run.sh status --run-id g1
# 4. At the end, on the node VM:
python3 /opt/genesis-run/src/scripts/genesis-run/report.py /data/run
```

`run.sh` refuses a plan above `--max-usd-day` (default $400) or `--max-usd`
in total (default $300). The VMs stop by themselves after `--days`
(default 7), and nothing is deleted.

Progress in `gs://…/claude-genesis-<run>/`, every 5 minutes:

- `heights.tsv`: epoch, height, catching_up, peers, public tip;
- `summary.json`: next height to check, open gaps, mismatches;
- `starts.tsv` and `build.txt`.

Every hour, `run/` gets the `checks-NN.tsv` chunks, `gaps.tsv`, `exec.tsv`
and a node log tail. `ALERT` appears on a mismatch, when the node is not
running, or after lost local data.

## Pass

`report.py` exits 0 only if every one of these holds:

| Criterion | Meaning |
| --- | --- |
| coverage | every height 1..T has an ok comparison and every spot height an ok public comparison (T = last sampled height); no open gap |
| no-mismatch | no `MISMATCH` in the checks or the exec samples, no `ALERT` |
| switch | the node log shows `block sync finished` and `Time to switch to consensus reactor!` |
| no-rollback | the sampled height never goes down, and no start was for a rollback |
| one-build | every start used the same commit |
| follow-24h | after the switch, 24 h of samples at most 10 min apart, at least 90% with a public tip, each lag at most 3 blocks |
| upgrades | the node passed every mainnet upgrade height (v2 to v11) |
