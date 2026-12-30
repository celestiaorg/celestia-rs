# Reliability and maintainability evidence

The primary objective is a validator that agrees with Celestia's Go implementation,
preserves signing safety across failures, and keeps up with mainnet. No coverage
percentage, fuzz duration, or maintainability score proves the absence of bugs.
Stopping on an app-hash mismatch, corrupt signing state, or possible double signing
is a safety mechanism. Do not remove these stops to improve uptime.

## Measures worth tracking

| Measure | Decision and interpretation | Where it is measured |
|---|---|---|
| Go/Rust execution and app-hash mismatches | Hard failure for consensus paths. Retain input, reference version, seed, and both outcomes. Zero mismatches only describes the tested inputs. | `fuzz-exec`, nightly `fuzz-diff`, recorded conformance tests; `docs/fuzz-coverage.md` |
| Signing and recovery invariants | Hard failure. No signature before durable state; refuse conflicting votes/proposals after restart; refuse missing/corrupt state. Test failed writes as well as successful restarts. | `privval` tests, consensus WAL tests, mixed-validator and double-sign devnets |
| Uncovered lines, regions, and functions by crate/file | Worth tracking to locate gaps. Prefer tests of adversarial inputs and failure/recovery behavior. A workspace average can hide an untested signer; function/region counts are not branch coverage. | Nightly `coverage`: JSON, Markdown and annotated HTML artifacts |
| Critical-file uncovered-line budgets | Worth gating after measuring a reproducible baseline. Counts cannot be improved merely by adding covered boilerplate. Any budget increase needs a reason in the PR; decreases should accompany meaningful tests. | PR `coverage-critical` and nightly `coverage`; `scripts/quality/coverage-budgets.json` |
| Fuzz completion, executions, edges/features, throughput, peak RSS, corpus size | Worth tracking per target and build. Fail on crashes, timeout/OOM exits, or incomplete evidence. Use plateauing exploration to improve seeds and generators; do not optimize raw executions or corpus size as a product goal. | The nightly `cargo-fuzz` job (a short run of each of the 39 targets): `metrics.json` and log for each target, `summary.md`, toolchain; long runs on demand (`docs/fuzz-coverage.md`) |
| Protocol/scenario coverage | More useful than the number of fuzz targets. Track successful/rejected messages, authority execution, app versions, upgrades and adversarial consensus sequences. Distinguish unreachable messages from harness gaps. | `docs/fuzz-coverage.md`, `crates/fuzz-diff/coverage-table.py`, `saturation-report.py` |
| Deterministic simulation findings | Hard failure for safety, double signing and node errors; liveness after every fault healed. Retain the seed, the fault plan, the shrunk plan and the event tail. A clean sweep only describes the generated plans. | `cargo test -p dst`, nightly `dst` sweep; `docs/dst.md` |
| Lint violations and dependency advisories | Existing strict Clippy and RustSec gates are useful maintainability/security controls. Fix causes; document justified exceptions. Do not replace well-tested dependencies merely to reduce a count. | PR `clippy` / `deny`, nightly `advisories`, `docs/security.md` |
| Height/signing lag, signed share, app-hash agreement, restart/recovery time and resource use | Closest operational evidence for validator reliability. Interpret against network conditions, catch-up, version and hardware. Track unplanned incidents separately from required safety stops. | Existing operator monitoring and soak reports; `packaging/macos/monitoring/README.md` |

Do **not** gate on a composite maintainability index, raw test count, lines of code,
or a universal function-length/complexity limit. These can reward splitting a
Go-compatible state transition into harder-to-audit pieces. Use complexity,
churn, duplication and dependency cycles as review prompts when a concrete change
is difficult to understand. A useful refactor reduces review effort while preserving
the conformance oracle; a lower score alone is insufficient justification.

## Coverage contract

The nightly test selection is `--workspace --all-features --locked`. The report
includes handwritten `src/` files in workspace tiers 0–5, excluding the two
generated protobuf crates (`celestia-proto`, `celestia-core-proto`), `src/gen/`,
separate `tests/`, `tests.rs`, `*_tests.rs`, and `testing.rs` files. Tooling,
integration harnesses and dependencies are outside the denominator, but their
tests still execute. LLVM includes inline test modules in other source files;
do not interpret these figures as an exact production-only percentage. The frame
codec's tests are separate so its budget covers implementation code only.

Reports retain covered and total counts, not just rounded percentages. A missing
crate is **not measured**, not 0% or 100%. The full nightly report fails if any
handwritten tier crate has no measured lines. Missing critical-file coverage,
test failures, and reporting failures also fail the job. Stable instrumentation
does not measure branches here; zero branch counters are not evidence of coverage.

`coverage-critical` runs only the `abci-server`, `privval`, `p2p`, `nodestore` and
`consensus` tests on PRs. Its report
may also contain partially covered dependencies; compare those only with the same
suite. JSON records the suite, revision and dirty-worktree status, and artifacts
include `rustc -Vv`. Compare like toolchains, features, platform, exclusions and
test selection. A toolchain change may require a reviewed budget recalibration.

Budgets are **1 uncovered line in the frame codec** and **12 in the signer**
(`privval/src/lib.rs`: 435 of 447 executable lines covered, Rust 1.100.1). These
are regression ceilings from measurement, not acceptable long-term targets. The
signer tests exercise failed atomic writes, fail-closed loading of corrupt key
and state files, and refusals after a restart; they reduced its uncovered lines
from 89 to 12. The lines that stay uncovered include decode errors for sign
bytes that the signer itself has just encoded, and the fallback for a state path
without a parent directory. The tests do not simulate every storage failure or
prove power-loss durability.

The socket signer client (`privval/src/remote.rs`) has a budget of **12 uncovered
lines** (528 of 540 executable lines covered, same toolchain). Its tests are in
`remote_tests.rs`, so the budget covers implementation code only. They run fake
signers that answer wrongly, late or not at all, and they reduced the uncovered
lines from 119 to 12. What stays uncovered is logging arguments, failures to
start the worker thread or its runtime, and shutdown races. The fake signers do
not replace tests against real signers: `conformance/remote-signers/` runs a
validator with tmkms (softsign and YubiHSM), Celestia's tmkms, a Horcrux
threshold cluster and cosmos/kms, daily and on pull requests that change the
signer client.

Eight more files have budgets. Each is a regression ceiling: the count of the
fast gate on the revision that added it (Rust 1.100.1, three runs with the same
result). The nightly workspace run executes more tests, so its counts are the
same or lower.

| File | Budget | Covered / total | An untested path here can |
|---|---:|---:|---|
| `p2p/src/secret_connection.rs` | 5 | 315 / 320 | accept a peer that did not prove its key, or a changed frame |
| `p2p/src/transport.rs` | 19 | 172 / 191 | accept a peer under another node's ID, or hold a connection slot |
| `p2p/src/key.rs` | 4 | 248 / 252 | change the node ID, or leave the node key readable |
| `nodestore/src/handshake.rs` | 39 | 227 / 266 | start a node whose app and stores disagree |
| `nodestore/src/genesis.rs` | 5 | 245 / 250 | start a node from a genesis file with a wrong chain ID, validator or param |
| `nodestore/src/execution.rs` | 107 | 621 / 728 | accept an invalid block, or move the state after a failed block |
| `consensus/src/wal.rs` | 51 | 640 / 691 | lose or misread what the node signed before a crash |
| `consensus/src/types.rs` | 16 | 277 / 293 | pass an invalid peer message to the state machine |

Only `key.rs` and `genesis.rs` have an inline test module in their count; the
tests of the other six files are in separate files. Files whose counts depend on timing
(`p2p/src/mconnection.rs`: 11 or 12 between runs; the gossip routines in
`consensus/src/reactor.rs`) have no budget. The larger numbers are not targets:
most of what stays uncovered in `execution.rs` and `wal.rs` is store and file
error branches that need fault injection below the store.

Reproduce the fast gate (Rust with `llvm-tools`, Python 3.11+):

```sh
cargo install cargo-llvm-cov --version 0.9.1 --locked
mkdir -p target/quality
cargo llvm-cov --locked -p abci-server -p privval -p p2p -p nodestore -p consensus \
  --json --output-path target/quality/llvm.json
python3 scripts/quality/coverage.py target/quality/llvm.json \
  --policy scripts/quality/coverage-budgets.json --out target/quality \
  --suite 'cargo llvm-cov --locked -p abci-server -p privval -p p2p -p nodestore -p consensus'
```

For the full report, use `cargo llvm-cov --workspace --all-features --locked`,
keeping the JSON output arguments, and pass the matching `--suite` plus
`--require-all` to the reporter. That flag fails on a crate without measured
lines, unless its source defines no function (`math` only re-exports).
`cargo llvm-cov report --html --output-dir target/quality/html` produces the
annotated source without rerunning tests.

## Fuzz evidence and cost

The repository has a limited number of GitHub runner minutes, so the nightly
workflow spends few of them on fuzzing. The nightly `cargo-fuzz` job is a smoke
run: one job builds all 39 targets one time (all features in one build) and then
runs each target for 60 seconds (`scripts/fuzz/run-all.sh`), as many at a time as
the runner has cores, with a 2 GiB RSS limit and a 30-second per-input timeout.
It shows that each target still builds, replays its seeds and its kept corpus
without a failure, and fuzzes for a short time. A crash, a failed assertion, a
timeout, an out-of-memory stop or a run that does not complete fails the job. On
a 4-core machine the script took 16 minutes (6 minutes of build with a warm
dependency cache, 10 minutes of fuzzing); the job limit is 90 minutes. Before
2026-12-08 the workflow had one job of 600 seconds for each target: about 590
runner-minutes for each night with 39 targets. A manual run of the workflow can
set `fuzz_seconds` for a longer run.

Long runs are not a nightly task. They are done on demand on a cloud VM, where
all targets run in parallel for hours: `scripts/fuzz/cloud.sh` (about 5 USD for
39 targets at 180 minutes each; suggested each week and before a release). The
commands, the reading of the results and a prompt for a Claude session are in
`scripts/fuzz/README.md`; `docs/fuzz-coverage.md` ("Long runs") has the policy.

The workspace coverage job is capped at 90 minutes; the additional PR coverage
job at 20 minutes. There is no paid coverage service or new live-mainnet CI
dependency.

Checked-in seeds are always supplied. Newly discovered inputs go to a separate
cached corpus (one cache for all targets); successful runs save it under a new
immutable cache key. Cache eviction can reset discovery, so the committed
regression seeds remain the minimum reproducible corpus. All runs upload the
log and the metrics of each target and available crash inputs for 30 days;
failures do not overwrite the successful corpus cache.
The compiler and cargo-fuzz versions accompany each report. A missing final
libFuzzer summary cannot become a successful zero-findings run.

The fuzz release profile explicitly enables overflow checks, matching the shipped
node, including direct release builds. Cargo-fuzz also enables these by default.
Existing targets still use `--sanitizer none`: they exercise Rust panic,
resource and harness assertions, **not AddressSanitizer memory-safety coverage**.
The ABCI target also checks accepted lengths against prost's independent varint
decoder; a crash-only harness would miss silently truncated length prefixes.

Edge and feature counts are comparable only for the same target/instrumentation;
they are not percentages, cannot be added across targets, and do not measure how
much of the entire consensus state machine was fuzzed. Stateful Go differentials,
recorded mainnet replay, cross-architecture determinism, and chaos/restart tests
remain necessary alongside these byte-oriented targets.

## Exact-source qualification

`scripts/quality/qualify.py` records committed source, worktree status,
platform/toolchains and hashes of explicitly supplied executables before and
after one check. For every supplied executable it also records the exact
binary-seeded FNV value and `proto:` separator selected by protobuf-go's
`internal/detrand`. That text is normally diagnostic, but a governance proposal
can persist a dynamic-message decoding error in `failed_reason`; a binary hash
alone does not make this otherwise hidden consensus input reviewable. Tracked
files marked `assume-unchanged` or `skip-worktree`
can hide modified contents from Git status. Qualification rejects those root
index flags, even if their files currently match HEAD, and records index flags
in source evidence so flags added during a check invalidate its result. It does
not clear those flags or modify source on the caller's behalf. Status checks also
disable fsmonitor so a stale hook/cache cannot report modified files as clean.
Use a full checkout without these flags for qualification; sparse checkouts may
be rejected.

A passed wrapper result covers that one command on that exact source. It does
not replace the scenario, coverage, volume, compiler, replay or elapsed-window
gates in MILESTONES.md. External scripts and binaries used by a check must be
supplied as hashed inputs as well.

`scripts/quality/oracle_provenance.py` writes the same digest, size and
protobuf-go seed classification for workflow-built Go oracles. `fuzz-exec`
includes that receipt in both its shared binary artifact and every completed
findings artifact. Cross-platform determinism artifacts retain the receipt from
each platform alongside the traces; trace comparison requires the same trace
set and bytes but does not require platform-specific oracle executables to be
identical. A source version or Go compiler label is insufficient to transfer
results between byte-different builds; the workflow receipt is diagnostic and
does not replace an exact-source qualification receipt.

The `determinism` workflow accepts an optional `candidate_ref` dispatch input
to test a candidate while the workflow itself comes from the current branch:

```sh
gh workflow run determinism.yml --ref main \
  -f candidate_ref=<full-candidate-commit> -f blocks=120
```

Prefer a full commit SHA. The checked-out candidate must contain the
qualification wrapper and determinism harness. Both platforms retain clean
source receipts and executable hashes for their release and dist matrices.
The final comparison requires the same source revision/tree across all four
receipts, unchanged inputs, matching qualification logs, distinct platforms,
and the complete six-scenario trace set. It rejects matching traces from
different candidates or incomplete artifacts. The `determinism-comparison`
artifact records the resolved source and trace digests; separate oracle
provenance and platform receipts accompany the trace artifacts. A successful
bounded matrix does not complete the other F1 gates or the live observation.

## Reviewing progress

GitHub job summaries give the current results; download `workspace-coverage`,
`critical-coverage` or `cargo-fuzz` artifacts to compare revisions. JSON
uses `schema_version: 1`. Thirty-day retention supports short-term comparisons;
archive artifacts alongside a release for longer history. This PR does not create
a permanent metrics database or claim a live-mainnet reliability baseline.

Prioritize uncovered consensus, signing, persistence and untrusted-input paths.
Pair each incident/fuzz finding with a minimized regression and, where possible,
a Go compatibility assertion. Expand critical budgets after establishing stable
measurements; never raise coverage by suppressing errors or excluding difficult
production code. Track flakiness as failed/rerun outcomes rather than rerunning
until green. Passing checks provide evidence for review, not a release certificate.
