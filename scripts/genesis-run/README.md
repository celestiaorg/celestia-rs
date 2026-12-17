# Sync Celestia mainnet from genesis (one build, one home)

These scripts run one celestia-rs node that block-syncs Celestia mainnet
from height 1 over P2P, follows the tip, and records evidence that each
height matched the network. Every VM and disk the scripts use carries
`owner=claude-genesis`. The scripts never delete anything. Peer addresses
and node IDs travel only through instance metadata and the run's bucket.

| File | Runs on | What it does |
| --- | --- | --- |
| `run.sh` | your machine (gcloud) | `plan` prints the commands and the price, `provision` creates the peer, waits for its address in the bucket, then creates the node; `status` shows progress |
| `vm-startup.sh` | both VMs | fetches celestia-rs at the pinned commit and runs `peer.sh` or `node.sh` from that commit; uploads `startup-<role>.log`, and `ALERT-startup-<role>` on a failure |
| `overlay-guard.sh` | archive peer VM | stops the archive service if the overlay upper dir passes 20 GiB |
| `peer.sh` | archive peer VM | serves stored blocks from the archive disk (read-only) |
| `node.sh` | node VM | builds celestia-rs, makes a fresh home, starts block sync, the watcher and the 5-minute samples |
| `watcher.py` | node VM | compares every height with a reference and fails closed |
| `sample.sh` | node VM, every 5 min | appends to `heights.tsv` and `sys.tsv`, uploads progress, hourly uploads the checks |
| `sysstat.py` | node VM, every 5 min | one row of CPU, iowait, memory, disk, network and block sync figures |
| `diag.sh` | both VMs | runs listed read-only commands on request from the bucket |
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

Pebble opens its `LOCK` file read-write even in read-only mode, so
`blockstore-rpc` reads the archive through an overlay at `/archive-overlay`:
the read-only disk is the lower dir, and writes land in an upper dir on the
boot disk (`/var/lib/genesis-run/overlay`). The disk itself is never written
and never remounted read-write. `blockstore-rpc` opens Pebble with
`ReadOnly`, so it does not compact or write a WAL; `overlay-guard.sh` still
stops the service and writes `ALERT-overlay` if the upper dir passes 20 GiB.
The service restarts at most 5 times in 10 minutes. If it does not report
its node ID, `peer.sh` fails, and `vm-startup.sh` uploads
`ALERT-startup-peer`, `startup-peer.log` and `archive-tail.log`.

**Node** (`genesis-node-<run>`, `c4-standard-16-lssd`: 16 vCPU, 60 GB RAM,
two local NVMe SSDs striped as RAID 0, created with
`--discard-local-ssds-at-termination-timestamp=true`, which these machines
require): an empty home, `celestia-rs init
genesis-sync --network mainnet` (it writes the mainnet seeds and persistent
peers), and `celestia-rs start`. `node.sh` adds the archive peer to the
configured `p2p.persistent_peers`; it does not use the
`--p2p.persistent_peers` flag, because the flag replaces the configured list.
These settings change:

- state-sync snapshots off;
- `min-retain-blocks = 30000`, so the watcher captures each height before it
  is pruned. The watcher captures about 5,000 heights/s from the local RPC;
  sync averaged 46 blocks/s. The worst case disk cost is 30,000 blocks of
  8.2 MB (heights 8.97M to 9.51M), about 246 GB of the ~750 GB local SSD;
  typical blocks of 0.1 to 1 MB cost 3 to 30 GB;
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
- **`watcher.py`, every height.** First it captures each height from the
  node's local RPC into `node.db`, so pruning cannot remove a height that a
  slow reference has not answered for. Then it compares the captured block
  ID, app hash and last results hash with the archive peer's RPC for the
  heights the archive stores, and with the public RPC above them, 8 windows
  of 20 heights at a time. An equal block ID means an equal header. If
  capture falls behind the node by more than half of `min-retain-blocks`,
  it writes `ALERT`.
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
# 2. Create the peer, wait for peer.txt in the bucket (--peer-wait-min,
#    default 60), then create the node (same flags; --dry-run prints only).
#    It refuses a run ID whose bucket already exists. If the peer fails,
#    the node is not created; read startup-peer.log in the bucket.
scripts/genesis-run/run.sh provision ...same flags...
# 3. Progress:
scripts/genesis-run/run.sh status --run-id g1
# 4. At the end, on the node VM:
python3 /opt/genesis-run/src/scripts/genesis-run/report.py /data/run
```

`run.sh` refuses a plan above `--max-usd-day` (default $400) or `--max-usd`
in total (default $450). The VMs stop by themselves after `--days`
(default 10: about 100 h to the tip in December, then 24 h at the tip, with
room for a slower build or setting), and nothing is deleted.
`--max-run-duration` cannot be changed on a running VM.

Progress in `gs://…/claude-genesis-<run>/`, every 5 minutes:

- `heights.tsv`: epoch, height, catching_up, peers, public tip;
- `sys.tsv` (with a header): CPU user, system and iowait %, load, memory,
  disk and network MB/s, data disk and database sizes, and the fields of the
  node's last `Block Sync Rate` line. `window_wait_ms` is the time per block
  spent waiting for peers; `window_apply_ms` is execution and commit;
- `summary.json`: captured and compared heights, capture lag, open gaps, mismatches;
- `node.db`: the captured node hashes (kept on the VM; the check files hold the same hashes);
- `starts.tsv` and `build.txt`.

Every hour, `run/` gets the `checks-NN.tsv` chunks, `gaps.tsv`, `exec.tsv`, `switch.log` (the switch lines)
and a node log tail. `ALERT` appears on a mismatch, when the node is not
running, when watcher capture lags by more than half of the retain window,
or after lost local data.

## Diagnostics without ssh

`diag.sh` runs on both VMs. Every minute it reads
`diag/<role>/request` in the run's bucket. Each line names one entry of a
fixed list, and any other line is refused. No argument or path from the
request reaches a shell. The output goes to `diag/<role>/out-<version>.txt`,
once per version of the request. No entry restarts a service or writes to
the node home or the archive disk.

```sh
printf 'status\nrates\ndu\n' | gcloud storage cp - gs://…/claude-genesis-<run>/diag/node/request
gcloud storage cat 'gs://…/claude-genesis-<run>/diag/node/out-*.txt'
```

- node: `status`, `net_info`, `rates` (the last 100 `Block Sync Rate`
  lines), `node-log`, `watcher-log`, `du`, `config`, `journal`;
- peer: `status`, `archive-log`, `du` (the overlay upper dir), `journal`;
- both: `uptime`, `df`, `free`, `top`, `vmstat`, `diskstats`, `ss`.

## Pass

`report.py` exits 0 only if every one of these holds:

| Criterion | Meaning |
| --- | --- |
| coverage | every height 1..T has an ok comparison and every spot height an ok public comparison (T = last sampled height); no open gap |
| no-mismatch | no `MISMATCH` in the checks or the exec samples, no `ALERT` |
| switch | the node log (or `switch.log`, its copy in the bucket) shows `block sync finished` with `reason=CaughtUp`, and `Time to switch to consensus reactor!` |
| no-rollback | the sampled height never goes down, and no start was for a rollback |
| one-build | every start used the same commit |
| follow-24h | after the switch, 24 h of samples at most 10 min apart, at least 90% with a public tip, each lag at most 3 blocks |
| upgrades | the node passed every mainnet upgrade height (v2 to v11) |
