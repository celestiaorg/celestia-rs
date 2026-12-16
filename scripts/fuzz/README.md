# scripts/fuzz: run the cargo-fuzz targets

The targets are in `fuzz/` (list, inputs and assertions: `docs/security.md`,
"Crash-only fuzzing"). They run in two ways:

- **Each night, briefly.** The `cargo-fuzz` job of
  `.github/workflows/nightly.yml` calls `run-all.sh`: one build of all
  targets, then 60 s for each target. It shows that each target builds and
  that its seeds and kept corpus still pass. It costs few runner minutes.
- **On demand, for hours, on a cloud VM** (`cloud.sh`). This is where the
  targets find new code and new defects. Do it about each week and before
  a release.

## run-all.sh

```sh
scripts/fuzz/run-all.sh                         # all targets, 60 s each
scripts/fuzz/run-all.sh --seconds 600 --only "square nmt"
```

It builds with all features of `fuzz/Cargo.toml` (`--no-build` skips that),
runs `--jobs` targets at a time (default: the number of cores) and writes,
for each target, `fuzz.log`, `exit-code`, `metrics.json`, `metrics.md` and
`artifacts/` (crash inputs) below `--out` (default `fuzz/fuzz-out`), and
`summary.md` for all targets. New inputs go to `--corpus`
(default `fuzz/corpus-cache`). It exits with status 1 if a target crashes,
fails an assertion, times out, runs out of memory or does not complete.

## cloud.sh: a long run on Google Cloud

It uses `scripts/vmexec` (no SSH; needs `gcloud`, `gsutil`, `jq`, `git` and
access to project `fibreda`). One VM runs all targets at the same time.

```sh
C=scripts/fuzz/cloud.sh
VM=rootulp-<first 8 characters of the session id>-fuzz-$(date -u +%Y%m%d)
$C estimate --minutes 180      # prints the plan and the cost; makes nothing
$C start $VM --minutes 180     # makes the VM, checks out HEAD, starts the run
$C status $VM                  # running or finished; crash inputs so far
$C collect $VM                 # after the run: corpora to the bucket, results to fuzz/cloud-results/$VM
$C delete $VM                  # deletes the VM and its transfer files, prints the VM hours
```

- The VM name must be `<owner>-<session prefix>-fuzz-<YYYYMMDD>`, so that
  the team can see who owns it. The VM deletes itself after the fuzz time
  plus 90 minutes, also if nobody calls `delete`. Call `delete` all the
  same: it also removes the transfer files in the bucket.
- `start` checks out the local `HEAD` (commits that are not pushed go as a
  bundle; changes that are not committed do not go). If a step of `start`
  fails, it deletes the VM again.
- Cost: an n2-standard-32 VM is about 1.55 USD for each hour. The run of
  2026-12-08 (39 targets, 170 minutes each) took 3.1 VM hours, about
  5 USD. `estimate` prints the number for other values.
- Corpora: `collect` makes the corpus of each target minimal
  (`-merge=1`) and saves it as
  `gs://fibreda-celestia-rs-genesis/fuzz-corpus/<target>.tgz`. The next
  `start` gets it from there, so each long run continues from the last
  one. The nightly job does not read the bucket (it would need cloud
  credentials in GitHub Actions); it keeps its own small cache.

### Read the results

`fuzz/cloud-results/$VM/fuzz-out/summary.md` has one row for each target:
result, executions, edges, features, peak RSS, corpus files. `FAILED`
means a crash, a failed assertion, a timeout, an out-of-memory stop or a
run that did not complete; the reason is at the end of
`fuzz-out/<target>/fuzz.log`, and the input is in
`fuzz-out/<target>/artifacts/` (`crash-*`, `timeout-*`, `oom-*`; a
`crash-*.min` file is a smaller input for the same crash). Reproduce it
with the feature of the target (`docs/security.md` has the table):

```sh
cd fuzz && cargo +nightly fuzz run --sanitizer none --features <feature> <target> <input file>
```

Edges and features are counts for one target and one build. They show if
a target still finds new code; they are not a coverage percentage.

### A finding

1. Make the input as small as you can, and check that it is not in
   "Reviewed reports that are not vulnerabilities" of `docs/security.md`.
2. Decide if the node or the harness is wrong. For a harness assertion
   that fails on correct node behaviour, correct the harness and add the
   input as a seed.
3. For a defect of the node: a pull request with the input as a failing
   regression test first, then the fix, then a row in the findings table
   of `docs/security.md`. Add the input to `fuzz/corpus/<target>/`.

### Prompt for a Claude session

```text
Do a long cargo-fuzz run of celestia-rs on Google Cloud and handle what it finds.
Read scripts/fuzz/README.md first. Use scripts/fuzz/cloud.sh: estimate, then
start a VM named rootulp-<first 8 characters of your session id>-fuzz-<today's
date as YYYYMMDD> for 180 minutes per target, check status about each hour,
then collect and delete. Confirm with `gcloud compute instances list
--filter='name~^rootulp'` that your VM is gone. Spend at most 10 USD.
For each FAILED target: reproduce it locally, make the input small, check
docs/security.md's reviewed non-vulnerabilities, then open one pull request
per defect with the input as a failing regression test first and the fix
second (a harness defect: correct the harness and add the input as a seed).
Follow AGENTS.md. At the end, report per target: executions, edges, features,
and which targets still found new code in the second half of the run; add
the run to the "Runs" tables of docs/security.md in a docs pull request.
```

## consensus-cloud.sh: the F1.7 consensus volume run

MILESTONES.md F1.7 needs each consensus op (`c_*`, the ops of the nightly
`consensus` job in `crates/fuzz-diff/nightly.sh`) clean for 10^8 inputs
against celestia-core v0.42.8, the core release of celestia-app v11.0.0
(ADR 0012), on the frozen candidate. The nightly job gives each op about
1.5 million inputs. `consensus-cloud.sh` gets the full volume in at most
12 hours of wall-clock time (ADR 0013) on cloud VMs. It uses
`scripts/vmexec` like `cloud.sh`.

```sh
C=scripts/fuzz/consensus-cloud.sh
RUN=rootulp-<first 8 characters of the session id>-cfuzz-$(date -u +%Y%m%d)
SHA=<full commit id of the frozen candidate>
$C plan                                   # shards, hours, cost; makes nothing
$C start $RUN --commit $SHA               # 2 VMs: $RUN with cfuzz0 / cfuzz1 in place of cfuzz
$C status $RUN                            # shards done on each VM
$C collect $RUN --commit $SHA             # receipts to fuzz/cloud-results/$RUN/aggregate.{json,md}
$C delete $RUN                            # deletes the VMs and their transfer files
```

- **What runs.** Each op gets `--shards-per-op` (16) shards. A shard is one
  `fuzz-diff --app-version 11 --ops <op> --iters ceil(N/16) --seed <B+g>`
  process with its own Go oracle (`conformance/fuzzoracle/v11`), so the
  shards of an op add up to `--inputs` N (10^8) and no two shards share a
  seed. Shard g runs on VM g mod `--vms`; each VM runs `--jobs` (16)
  shards at a time, the longest first.
- **Exact source.** `start` checks out `--commit` (a full commit id) in a
  temporary worktree and ships it; each VM refuses to run if its checkout is
  another commit. Each VM builds `fuzz-diff` (`--locked`) and the oracle
  with the Go toolchain that the oracle's `go.mod` pins.
- **12 hours.** The VMs delete themselves after `--hours` (12, the most
  allowed). Shards stop at a deadline 45 minutes before that (`fuzz-diff
  --max-secs`); a shard that has not started by then is `skipped`. Each VM
  then uploads its results to
  `gs://fibreda-celestia-rs-genesis/consensus-fuzz/$RUN/<vm>.tgz`, so
  `collect` works also after the VMs are gone. `plan` and `start` refuse a
  layout whose estimate does not fit 12 hours less 90 minutes for setup and
  upload.
- **Receipts.** `scripts/quality/consensus_receipt.py vm` writes each
  VM's `receipt.json`: the commit and whether the tree was clean, the
  oracle's size, SHA-256 and protobuf-go seed (`oracle_provenance.py`), its
  Go toolchain and celestia-core release (`go version -m`), and per shard
  the op, seed, input target, inputs, Go accepts, mismatches (with their
  signatures) and status (`ok`, `mismatch`, `timeout`, `crash`,
  `skipped`, `missing`). `fuzz-diff --max-secs` stops a shard only between
  batches, so a shard whose input hangs is killed with its Go oracle 30
  seconds before the deadline (`timeout`); the other shards keep their
  receipts. `collect` runs `consensus_receipt.py aggregate`: it sums the
  shards per op and writes `aggregate.json` and `aggregate.md`. An op
  reaches its target with N inputs or more, zero mismatches and zero
  crashed or timed-out shards. The run qualifies (exit status 0) only if every op
  reaches it, all VMs ran the same clean commit and the same oracle binary,
  and the oracle is built on celestia-core v0.42.8. A seed or shard that
  appears twice is an error (exit status 2), so a receipt cannot count
  twice. `scripts/quality/fuzz_stats.py` and
  `crates/fuzz-diff/saturation-report.py` read libFuzzer and `deliver`
  output, not `fuzz-diff`'s `done:` line, so the receipt has its own parser.
- **A mismatch.** The input is in
  `fuzz/cloud-results/$RUN/<vm>/shards/<op>-<k>/findings/`. Handle it as
  in "A finding" above; consensus findings go to `tests/regressions.jsonl`
  and the findings table of `docs/security.md`.

### Sizing

`fuzz_consensus_cost` in `lib.sh` has the measured cost of one input of
each op when one shard runs alone (2026-12-16, commit `4abc8eb`, a 4-vCPU
cloud sandbox, 15 s per op): from 30 us (`c_params`) to 525 us
(`c_commit`) and 791 us (`c_groth16`), 2,884 us for all 19 ops. One shard
keeps about 2 vCPUs busy: on 4 vCPUs, 2 shards at a time each ran at 60%
of the speed of one shard alone, and 4 shards gave no more inputs in
total. So `--jobs` is half the VM's vCPUs, and the plan takes `--speed 60`.

10^8 inputs of every op are 10^8 x 2,884 us / 0.6 = 134 shard hours. The
plan is the list-scheduling bound of the busiest VM: its work / jobs +
(1 - 1/jobs) x its longest shard (a `c_groth16` shard of 6.25 million
inputs: 2.3 hours). The default, 2 n2-standard-32 VMs with 16 shards each,
gives 6.2 hours of fuzzing, at most 37 USD (2 VMs for 12 hours; about
25 USD if the VMs are deleted after `collect`). One n2-standard-64 VM with
`--vms 1 --jobs 32` gives 6.3 hours. The nightly `consensus` job on
GitHub's runners did 12,690 inputs per second for the 19-op mix (79 us per
input, run 106), about 1.9 times faster than the table: on such VMs the
run ends in about 3.5 hours. If `status` shows slower shards, start again
with more `--vms`.

### Prompt for a Claude session

```text
Do the F1.7 consensus volume run of celestia-rs on Google Cloud for the
frozen candidate <full commit id>. Read scripts/fuzz/README.md first. Use
scripts/fuzz/consensus-cloud.sh: plan, then start with --commit <id> and the
run name rootulp-<first 8 characters of your session id>-cfuzz-<today's date
as YYYYMMDD>, check status about each hour, then collect and delete. Confirm
with `gcloud compute instances list --filter='name~^rootulp'` that the VMs
are gone. Report fuzz/cloud-results/<run>/aggregate.md. For a mismatch or a
crash, follow "A finding" and open one pull request per defect.
```

## Tests

`bash scripts/fuzz/test.sh` tests the helpers of `lib.sh`, `run-all.sh`
with fake target binaries, `cloud.sh` and `consensus-cloud.sh` with fake
cloud tools, and `consensus-vm-run.sh` with a fake `fuzz-diff`.
`python3 -m unittest scripts/quality/test_consensus_receipt.py` tests the
receipts. They need no cargo and no cloud access; `ci.yml` runs both.
