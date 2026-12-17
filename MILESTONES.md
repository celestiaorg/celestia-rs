# celestia-rs Milestones

This roadmap tracks remaining work and the evidence for each open milestone.
Completed milestones (M0–M4, D1, R1, S1–S3, V9, M9–M12, B1) and their
progress notes are archived in
[`docs/milestones-completed.md`](docs/milestones-completed.md). Direction
and scope decisions: [`docs/adr/0001-project-direction-2026-10.md`](docs/adr/0001-project-direction-2026-10.md).
Observation windows: [`ADR 0013`](docs/adr/0013-twelve-hour-acceptance.md)
(owner, 2026-12-16: no criterion needs more than 12 hours of elapsed time;
12 hours for the mainnet window; one clean nightly run, ADR 0011).
Blockers needing the owner: [`OPEN_QUESTIONS.md`](OPEN_QUESTIONS.md).

**End state:** evidence sufficient to recommend Rust for Celestia mainnet's
non-archival RPC nodes, full consensus nodes and validators. The Mac Mini M4
(16 GB / 512 GB) remains a deployment target. Archival RPC, HSMs and remote
signers are later goals; an external security audit is optional
([ADR 0008](docs/adr/0008-mainnet-recommendation.md)). F1 still requires
independent code review and evidence tied to an exact release candidate.

**Go oracles for the v10 and historical qualification campaigns:** celestia-app **v10.6.0**, celestia-core **v0.42.8**,
and historical app version 9 at celestia-app **v9.0.8** (ADR 0004).
ADR 0010 supersedes the v10.5.0 target for new qualification; retained
v10.5.0 evidence remains historical.

**Qualification status at v0.1.0.** The release includes consensus and both
experimental DA roles. The v11 patch behavior and v12 activation boundaries
are documented separately from the v10 qualification oracle. The latest
operator comparisons use celestia-app v11.0.0. [Release](https://github.com/celestiaorg/celestia-rs/releases/tag/v0.1.0) · [Version gates](docs/v11-patch-release.md) · [Mainnet benchmarks](docs/benchmarks/operator-sync-2026-11-26.md)

C1.1 still needs a continuous 12-hour record on the qualifying candidate (ADR 0013).
Three reference RPCs corroborated local block and app hashes at all 45 heights
excluded from the November audit. Local transaction-result commitments for
those heights are missing from the retained evidence. C1.5 has
alert-delivery evidence (2026-11-10) and needs a recheck on the candidate;
F1 and Q1 remain open. The non-archival RPC suite
has completed its bounded baseline against v10.5.0. It now targets
celestia-app v11.0.0 (ADR 0012; #1037), and target-aware recorders and
verifiers exist for every package (#1044, #1048). Go-only v11.0.0 captures
equal the v10.5.0 answers. Each package must still be regenerated on the
frozen candidate, in less than 12 hours each. F1.8 still needs exact-candidate replay
receipts for the required Mainnet and Mocha eras. [Replay coverage](https://github.com/celestiaorg/celestia-rs/issues/302) · [Validator recheck](docs/validator-track-record-2026-11-25.md) · [RPC readiness](conformance/mainnet-rpc/readiness.json)

## Remaining milestones

In order. M14 is a **small-stake canary**: it was to start when M13
**and** C1 had passed (owner, 2026-10-19); the canary was bonded early,
on 2026-10-19, with C1 still open (see M14). F1 stays the gate for any Rust
validator with more than canary stake (owner, 2026-10-16: local-file key
signing is accepted; the consensus-split risk at meaningful stake is not,
until F1's exit criteria are met).

| #   | Status      | Milestone | Acceptance test |
|-----|-------------|-----------|-----------------|
| M13 | in progress | Mocha validator soak (passed), then a mainnet full node on the Mac (running as M14's node) | 24 h signing on Mocha with no app-hash mismatch, no double-sign refusal, missed blocks < 1%; then a P2P mainnet full node on the Mac at the tip with matching app hashes, through mainnet's v9 → v10 upgrade |
| C1  | in progress | **Canary qualification** | Every item of C1.1–C1.5 below met on the release commit |
| M14 | in progress | Mainnet validator (small-stake canary; bonded before C1 passed) | Signs mainnet blocks with stake near the active-set minimum; no double-signs; no evidence; every app hash matching Go |
| F1  | in progress | **Consensus-split assurance** (gate for more than canary stake): differential fuzzing and replay against Go until a split is not credibly left | Every exit criterion of F1.1–F1.12 below met, on one commit, with no consensus finding open |
| Q1  | pending | **General mainnet recommendation** for the scoped node roles (ADR 0008) | F1 closed on an exact RC; non-archival RPC/REST/gRPC interoperability, mixed Go/Rust fault/recovery tests and supported-platform checks pass on that RC, with retained artifacts and no unresolved release blocker |

Mainnet's v9 → v10 upgrade (celestia-app v10.4.0 at activation)
ran at height **15,116,658** on 2026-10-20 (~03:40 UTC); mainnet reports
app version 10 (`abci_info`, height 15,117,413). The Mac was offline at
the time (power outage, see M14), so it did not execute the upgrade live.

## M13 — Mocha validator soak, mainnet full node

*Live evidence (2026-11-05):* [Mac validator investigation](docs/live-validator-evidence-2026-11-05.md)
records both nodes bonded, unjailed and at the public tip on release commit
`b459a6e`. Fresh app-hash checks passed. This does not close the remaining
mainnet gate or replace the accepted historical Mocha soak: the latest
72 hours contain 28 starts per node, and the seven-day Mocha history
contains the Oct 31 guard refusal documented in operator guide §11.11.
The November observation attempt is recorded in [#299](https://github.com/celestiaorg/celestia-rs/issues/299).

The Mocha validator soak passed on 2026-10-17. The mainnet node on the
Mac now runs as the M14 validator; what remains is its full-node record
through the v10 upgrade (C1.1). On the Mac Mini M4, route A (P2P state sync from Mocha's Go
peers) restored snapshot 1,716,000 and reached consensus 47 s after
start, outbound-only with 13 peers. Validator `celestia-rs validator`
bonded at 1,720,896, signing from 1,720,898, under launchd since
1,721,185. Runbook: `docs/operator-guide.md` §11.

The 24 h acceptance soak ran from 2026-10-16 02:30 UTC to 2026-10-17
02:31 UTC (heights 1,724,885–1,755,047): all 289 five-minute app-hash
checks matched, no double-sign-guard refusal, 69 of 30,162 blocks missed
(0.23%), never jailed or catching up, 6–11 outbound peers, RSS <= 2.1 GB,
data <= 1.5 GB, background state-sync snapshots on. Misses were absent
precommits in commits the next proposer closed early; inbound 26656
would reduce them.

Incidents so far, each fixed with a test: a delayed precommit on SIGTERM
(one `conflicting data` refusal, 3 missed blocks); a state-sync snapshot
written inside Commit (heights 1,722,001–1,722,003 missed, RSS 1.9 GB;
now on a background thread, OPEN_QUESTIONS #7).

Remaining:

- [ ] Mainnet full-node qualification on the Mac over P2P. The M14
  validator's node was at the tip with `check-apphash.sh` OK on Nov 5;
  C1.1's continuous 12-hour record and F1.8's complete parity coverage
  remain open. Historically it was at the tip from 15,104,013 (signing)
  to 15,115,857, then went offline before the v10 upgrade height
  (15,116,658). The Nov 5 spot checks do not reconstruct the Mac's
  execution of that upgrade boundary; the retained cloud replay below
  provides separate evidence for F1.5's real-world half.
  *HTTPS follow across the upgrade (2026-10-20, cloud x86_64, release
  build):* `celestia-rs follow` from the Go SDK snapshot at 15,105,000
  inside Polkachu's `celestia_15123013` tarball (restored app hash equal
  to mainnet's) executed 15,105,001 → 15,137,961 (32,961 heights,
  151,765 txs) with every app hash, tx result and validator set matching
  mainnet, through the v9 → v10 switch at 15,116,658 (the `fibre` and
  `valaddr` stores added at 15,116,659) and ~21,300 heights at v10.

## C1 — Canary gate (M14 entry)

### Why a smaller gate for the canary

Decided by the owner on 2026-10-19. One validator with stake near the
active-set minimum cannot fork or halt mainnet (on 2026-10-19: 97 of 100
slots bonded, smallest bonded validator ~12 TIA, ~463.8M TIA bonded;
see F1's "Why this gates" below). On a split it votes nil or stops at the
mismatched height while Go validators carry on; its proposals (a turn
every few months at that stake) still pass Go's ProcessProposal and
execution. What remains is the operator's own risk: downtime jailing
(mainnet `slash_fraction_downtime` 0, jailed after missing 9,990 of
10,000 blocks, 60 s) and double-signing (2% slash plus tombstoning,
guarded by `privval`'s fsync-before-sign state). So the canary needs
evidence that the binary it runs is at parity today and that new
splits are caught in CI, not F1's saturation. An app-hash halt of the
canary is a finding to fix, not an incident.

### Items

Every item must pass on the commit the canary runs.

- [ ] **C1.1 Mainnet full node through the v10 upgrade.** M13's mainnet
  full node (release build) at the tip across height 15,116,658 and then
  at least **3 days** at v10, with every `check-apphash.sh` check and every
  tx result matching. Partial F1.8 (c) and F1.5.
  *2026-10-20:* the Mac was offline across the upgrade height (M14), so
  this is the catch-up through it, not a live crossing; the 3 days at v10
  count from when it is back at the tip.
  The upgrade height itself is covered by the HTTPS follow in M13
  (15,105,001 → 15,137,961, every height matching); C1.1 still needs the
  Mac's P2P node at the tip for 3 days.
  *2026-11-05:* [live investigation](docs/live-validator-evidence-2026-11-05.md)
  confirms current tip/parity but not an uninterrupted three-day record:
  28 mainnet starts in the latest 72h, RPC gaps and six sampled catch-up
  periods. Periodic app-hash checks do not establish every-height or
  transaction-result parity. C1.1 remains open;
  [#299](https://github.com/celestiaorg/celestia-rs/issues/299) tracks the
  candidate soak and [#298](https://github.com/celestiaorg/celestia-rs/issues/298)
  tracks parity receipts and transaction-result evidence.
  *2026-11-20:* the [completed pooled collector audit](docs/validator-observation-audit-2026-11-20.md)
  retains a full 72-hour attempt on `46acbcb`: local health samples pass,
  but reference/sample gaps and failed comparison attempts at 45 mainnet
  heights prevent qualification. A separately authorized new interval is needed.
  *2026-12-11 (ADR 0011):* the window is now **24 hours** at the tip on the
  frozen candidate; the month-long record on earlier commits is supporting
  evidence only.
  *2026-12-16 (ADR 0013):* the window is now **12 hours** at the tip on the
  frozen candidate. No qualification criterion needs more than 12 hours of
  elapsed time. `observe_validator.py` runs for 13 hours by default.

- [ ] **C1.2 Execution differentials nightly.** F1.1: nightly jobs run
  `json_*`, `exec`, `pp` and `deliver` (with `DELIVER_IBC`, `DELIVER_HL`,
  `DELIVER_WIRE`, and `DELIVER_UPGRADE` on `v9-upgrade`) against Go
  the current Go target (v10.6.0) and historical v9.0.8, rotating
  scenarios with a new seed per night. A mismatch fails the job. Exit requires **one complete clean nightly run**
  on the qualifying release candidate (ADR 0011; was three nights under ADR 0009).
  *Running since 2026-10-19:* `.github/workflows/fuzz-exec.yml` (01:17 UTC)
  drives `crates/fuzz-diff/nightly.sh` over 12 jobs: pinned `deliver`
  regressions (`deliver-regressions.txt`), `json_*` at both versions,
  `exec` (mode per round), `pp`, six `deliver` shards and two
  `DELIVER_UPGRADE` shards, each looping new seeds and flag sets
  (`IBC`, `HL`, `WIRE`, `SWEEP`, `RECHECK`, `SIM`, `GOVPASS`) for 2 h. Its
  first local smoke found findings 75-77 (fixed); the 3-night count starts
  at the first clean night.

- [x] **C1.3 Determinism of the signing binary.** F1.9: `deliver` and `pp`
  clean on the Mac (or a `macos-14` runner) with the `dist` profile; the
  same seeds byte-identical under `RAYON_NUM_THREADS=1` and the default,
  with the signature cache on and off, and in `release` vs `dist`; a
  recorded replay gives the same app hashes on x86_64 and aarch64.
  *In CI since 2026-10-19:* `.github/workflows/determinism.yml` (daily, Linux
  x86_64 and `macos-14` aarch64): `crates/fuzz-diff/determinism.sh` runs six
  `deliver` cases (v10, v9, the upgrade) with `DELIVER_TRACE`, a digest of
  every Rust ABCI response per height, which must be byte-identical with
  `CELESTIA_RS_SQUARE_THREADS=1` (the code has no rayon; this is its thread
  knob), `CELESTIA_RS_SIG_CACHE=off`, `release` vs `dist` and across the two
  targets; `pp` clean with `dist` on both. Done when that job is green on
  the release commit. *First green run:* 2026-10-19 on `0a1cb01` (both
  targets, every case and configuration, traces identical across release /
  dist and x86_64 / aarch64).
  *On the Mac Mini M4 itself (2026-10-20, `fb42fd2`):* `determinism.sh`
  with `release` and `dist` (36 `deliver` runs, 0 mismatches, every
  configuration byte-identical), release and dist traces identical, and
  identical to CI's Linux x86_64 and `macos-14` traces of the same commit
  (determinism run 39504225928, green); `pp-diff.sh` with `dist` on
  `blob`, `ibc`, `v9-blob` clean (4,220 mutated proposals). The whole suite
  took under 3 minutes on the M4. Rerun on the commit the canary runs.

- [x] **C1.4 Fresh `deliver` campaign on the release commit.** At least
  one run of every devnet scenario at both app versions, plus
  `DELIVER_UPGRADE` over at least 10 seeds, with `DELIVER_IBC`,
  `DELIVER_HL`, `DELIVER_WIRE`, `DELIVER_SWEEP` and `DELIVER_RECHECK`;
  no mismatch. A finding is fixed, pinned and the campaign rerun.
  *Fresh installed-candidate campaign (2026-11-12):*
  [46acbcb evidence](docs/delivery-campaign-46acbcb-2026-11-12.md) retains all
  86 run outcomes, zero skips and zero consensus mismatches: 25,218 generated
  blocks and 126,358 finalized transactions, including twelve upgrade seeds.
  Two v10 upgrade cases stopped at the expected future-v11 signal; the other
  84 completed all 300 requested blocks. The exact-source wrapper passed with
  unchanged binaries and inputs. Remaining qualification gates stay open.
  *Tooling ready:* run `fuzz-exec` by hand with `campaign: true` on the
  release commit (8 jobs: every scenario with all those flags, again with
  `DELIVER_GOVPASS`, and the upgrade over 12 seeds).
  *First clean campaign 2026-10-20* on `e161b8c` (main, not a release;
  fuzz-exec run 39477569911): 68 runs (every scenario at 300 blocks, seeds
  12 / 13, and the upgrade over seeds 1202-1212), 0 mismatches. Rerun on
  the commit the canary runs.
  *v10.5.0 campaign 2026-10-23*, candidate `95ecd86` (PR #94): all
  68 runs passed, no skipped runs or consensus mismatches, 19,815 generated
  blocks and 75,174 finalized txs. Each campaign scenario ran at seeds
  105 / 106, with the full wire/gas-sweep/recheck flags and a GOVPASS pass;
  twelve v9 → v10.5 upgrade runs used seeds 10501–10512 with IBC,
  hyperlane, wire mutations, gas sweep and recheck enabled. The two v10
  `upgrade` cases stopped at the expected v11 signal after 10 / 5 blocks;
  the other 66 runs completed all 300 requested blocks. Both Go binaries
  used Go 1.26.9, Rust used release / 1.99.1 on Linux x86_64. This is
  candidate evidence, not a claim about the installed canary commit or
  the separate nightly, soak and determinism gates.
  *Pinned-oracle local rerun 2026-10-21* on `62c98f6` (also not a release):
  all 68 scheduled cases completed with individual exit code 0 and no
  consensus mismatches (every v10 / v9 scenario in both flag sets, plus
  12 v9 -> v10 upgrade seeds). The run produced 19,819 generated blocks
  and 42,848 finalized txs. Its final wrapper footer was not written
  because `nightly.sh` was edited after the process started; the retained
  manifest was checked independently (68 `RUN` entries, 68 matching exit
  files, no missing case). This is useful parity evidence but does not
  replace the required rerun on the canary release commit.

- [ ] **C1.5 Operations.** A new mainnet consensus key and home, never
  copied (no second process may ever hold it); operator key offline or
  hardware-backed; stake near the active-set minimum (raising it is an F1
  decision); Mocha and mainnet in separate homes with distinct ports and
  keys, or Mocha paused if the Mac's 16 GB is tight; alerts on halt,
  missed blocks, double-sign-guard refusals and app-hash mismatch
  (`check-apphash.sh`); a written response for an app-hash halt (stop,
  keep `data/` and the WAL for the finding, do not reset the sign state,
  unjail only on a fixed build).
  *Status (2026-10-20, on the Mac):* separate homes, ports and keys for
  Mocha and mainnet (RSS 0.6 GB and 1.3 GB, so Mocha keeps running); 1 TIA
  self-bond; alerts by email (Grafana, `packaging/macos/monitoring`) on
  node down, stalled height, catching up, missed blocks, jail risk, jailed,
  app-hash mismatch and, since 2026-10-20, double-sign-guard refusals
  (`DoubleSignGuardRefused`, counted from the node's log); the app-hash
  halt response is `docs/operator-guide.md` §12.1. Operator key: the owner
  accepted (2026-10-20) a hot `file` keyring on the Mac, its passphrase on
  disk for the watchdog's unjail, for canary stake only
  (OPEN_QUESTIONS #9). The November 5 attestation below records the
  consensus key's custody.
  *2026-11-05:* [live investigation](docs/live-validator-evidence-2026-11-05.md)
  confirms separate homes, ports and public consensus identities, active
  watchdog/monitoring timers and alert evaluation. Email delivery remains
  unproven ([#300](https://github.com/celestiaorg/celestia-rs/issues/300));
  forwarding to Grafana's local notifier is not a delivery receipt.
  The installed collector still infers jail status from `jailed_until`
  and lacks the repository's staking-aware correction
  ([#297](https://github.com/celestiaorg/celestia-rs/issues/297)). Current
  direct staking queries show both validators unjailed. Key provenance,
  exclusivity and current custody were not audited
  ([#301](https://github.com/celestiaorg/celestia-rs/issues/301)). C1.5 stays open.
  *2026-11-05 owner attestation:* The
  [dated custody record](docs/c1.5-owner-attestation-2026-11-05.md)
  states the mainnet consensus key was created on this Mac, never copied
  or restored elsewhere, and has no other current signer. The owner
  reaffirmed the hot operator keyring for canary stake only and approved
  the observed 56.303623 TIA as canary-scale. These are owner statements,
  not an independent secret audit. C1.5 remains open for alert-delivery
  evidence in [#300](https://github.com/celestiaorg/celestia-rs/issues/300).
  *2026-11-10:* the [alert-delivery test](docs/alert-delivery-test-2026-11-10.md)
  fired the production `AppHashMismatch` rule; the recipient confirmed both
  the firing and the resolved email (#300 closed). The staking-aware
  collector and `ValidatorJailedUnknown` rule were installed on 2026-11-06
  ([monitoring evidence](docs/monitoring-drift-evidence-2026-11-06.md),
  #297 closed).
  *2026-12-16:* every C1.5 item has evidence. What stays: when the frozen
  candidate is installed on the Mac for the 12-hour window, refresh the
  launchd plists and monitoring files from that commit and re-check that
  alerts evaluate. Then C1.5 passes on the candidate.

## F1 — Consensus-split assurance (gate for more than canary stake)

### Why this gates meaningful stake

A split is any input on which the Rust node and Go celestia-app /
celestia-core reach a different decision: a different app hash,
`LastResultsHash` (tx code, data, gas wanted / used), validator or
consensus-parameter update, or a different accept / reject of a tx
(CheckTx), proposal (ProcessProposal), block, vote or evidence. Logs,
events and error texts are not hashed and do not split the chain (they
are at parity anyway, `docs/security.md`).

What a split costs depends on the stake running Rust. One Rust validator
with a small share of stake cannot fork mainnet: on a split it stops at
the mismatched height (or votes nil on blocks Go accepts) and is jailed for
downtime while Go validators carry on (the M14 canary, gated by C1).
Rust stake at or above 1/3 halts the chain on a split, above 2/3 it
could commit a block Go rejects. F1 is sized for the second case ("would
we let a large share of mainnet stake run this?"), not only for the
first.

### Historical fuzzing baseline (2026-10-16)

Harnesses (details: `docs/security.md`, "Fuzzing"):

| Harness | What it compares with Go v10.4.0 / v9.0.8 | Runs | Findings |
|---|---|---|---|
| `fuzz-diff` `tx`, `blobtx`, `iw`, `fibre` | tx decoding, signers, BlobTx / IndexWrapper / PayForFibre parsing | nightly (900 s per version) | 1, 4, 5 |
| `fuzz-diff` `eds` | square construction + data root | nightly (600 s per version) | 2, 3 |
| `fuzz-diff` `amino_*` | legacy amino tx codec (queries only) | nightly (300 s, v10) | 7, 8 |
| `fuzz-diff` `json_*` | every JSON decode reachable from consensus | **manual only** | 28–34 |
| `fuzz-diff exec` (Simulate: ante + handlers, no signatures, no commit) | code, gas, data, events of mutated / nil / synthesized messages | **manual only**, ~26 000 txs | 12–23 |
| `fuzz-diff pp` | ProcessProposal of mutated proposals | **manual only**, 6 scenarios, ~5 300 proposals | none |
| `fuzz-diff deliver` (signed, finalized, app hash) | CheckTx, Prepare / ProcessProposal, every tx result, app hash | **manual only**, one pass: 23 scenarios × 300 blocks, ~9 000 finalized txs | **36–45** (all ten from the first pass) |
| cargo-fuzz (39 targets) | crashes and harness assertions (p2p, ABCI, RPC, REST gateway, light client, decoders, JSON, square, blob transactions, erasure codecs, NMT, IAVL and ICS-23 proofs, share and bridge proofs, snapshot restore, state sync queues, IBC proofs, messages and solo machine, evidence and its pool, Hyperlane and ZK ISM, Fibre uploads, the remote signer, the address book, and the block sync, mempool, block propagation and consensus reactors with hostile peers) | nightly (60 s each, one job); long runs on demand | 6, 9, 10, 127–130 |
| Devnet replays, mixed Go + Rust soaks, `follow` on Mocha / mainnet | recorded and real blocks | CI / manual | 11, 26, 27, 35 + the four S3 bugs |

At that baseline, `deliver` found ten splits in its first pass and the
execution harnesses ran only by hand. Findings 24 and 25 (address length,
secp256k1 `r`/`s` reduction) came from code review. This table is historical;
it does not describe the current scheduling or implemented harness paths.

**Current state (2026-10-28):** `.github/workflows/fuzz-exec.yml` schedules
`json_*`, consensus `c_*`, `exec`, `pp`, generated `deliver` and upgrade
shards against pinned Go v10.5.0 / v9.0.8. `DELIVER_IBC` has a mock
counterparty with signed headers and real ICS-23 proofs; signed Hyperlane
message-ID and Merkle-root multisig delivery modes are implemented.
`deliver` switches Go binaries across the v9 → v10.5 upgrade. The campaign,
coverage and determinism evidence below records progress on earlier
candidates. Production qualification still requires all exit criteria on
one exact candidate, including volume, coverage, mainnet-shaped state,
independent review and one clean nightly run (ADR 0011). Green CI or a
running canary does not establish that qualification.

### Remaining work and exit criteria

Every item must pass on the same commit. "Clean" means no mismatch in any
compared field. A finding resets the clock of the harness that found it:
fix it, pin it in `crates/fuzz-diff/tests/regressions.jsonl` (or a unit
test), then start that harness's count again.

- [ ] **F1.1 Every differential harness in CI.** The execution workflow
  and `crates/fuzz-diff/nightly.sh` implement the nightly `json_*`, `exec`
  (default, `nil`, `synth`, `json`), `pp` and `deliver` rotation across both
  app versions, with source metadata and finding artifacts; a mismatch
  fails the job. The workflow also runs consensus-type differentials and
  generated upgrade shards. Exit: all four execution harnesses run every
  night on the qualifying candidate, both pinned Go versions and every
  applicable devnet scenario are covered by the rotation, and a mismatch
  fails the job. C1.2 / F1.2 retain the separate clean-night requirement (ADR 0011).

- [ ] **F1.2 Saturate `deliver`.** Exit: after the last fix, at least
  **1 000 000 finalized txs** across every scenario at both
  app versions with no mismatch, **and** no new consensus finding from
  any harness in **one complete clean nightly run** on the candidate
  (owner, 2026-12-11; ADR 0011, replacing ADR 0009's three runs). The finalized-tx requirement still applies separately.
  *Evidence tooling (2026-10-21):* nightly artifacts now retain clean
  outputs, exit codes, source revision / worktree state and finalized-tx
  counts (`DELIVER_STATS`); `crates/fuzz-diff/saturation-report.py`
  groups them by revision, excludes failed / incomplete / dirty-source
  runs and deduplicates repeated seed / scenario / configuration runs.
  The pinned-oracle `62c98f6` campaign contributes 42,681 finalized txs
  across 66 complete 300-block runs. Two additional recorded-upgrade
  scenarios intentionally stopped at the upgrade signal (167 finalized
  txs) and are excluded from the volume count as incomplete block runs.
  The volume and 3-night requirements remain open.
  *Exact-candidate volume follow-up (2026-11-03):* clean candidate
  `2278be4e9e8aeb43a4bafb94ce37ce105184a498` completed 164 unique runs
  across every scheduled v9 and v10 scenario, including the three signed
  Hyperlane modes and recorded upgrades. The qualified saturation report
  counts 1,065,635 finalized transactions with zero consensus mismatches;
  four deliberately short recorded-upgrade runs are excluded for incomplete
  block counts. The [receipt](docs/evidence/qualification-2278be4.json)
  pins the source tree, compiler and binary identities, qualification logs
  and report hashes. This reaches the finalized-transaction count on that
  candidate. Scenario/branch coverage and three consecutive scheduled
  nights remain open, and the result does not transfer to later commits.

  *Installed-candidate volume (2026-11-12):* the
  [46acbcb report](docs/delivery-volume-46acbcb-2026-11-12.md) counts
  **1,620,567 finalized transactions across 825 complete clean runs**, with
  zero consensus mismatches, combining the full campaign and a two-hour
  rotation against Go v10.6.0/v9.0.8. The report excludes 29 deliberately
  short block runs and retains 16 budget skips, log-only differences and
  incomplete-script observations separately. This reaches the numerical
  volume threshold for the installed candidate. Coverage and three
  consecutive clean nights remain open; later revisions need fresh evidence.

- [ ] **F1.3 Measure coverage of consensus code.** The recorded-message
  inventory (`fuzz-diff coverage`) and instrumented campaigns below do
  not yet establish complete per-error and branch coverage. Qualifying
  `deliver` / `exec` / `pp` runs under `cargo llvm-cov` must report line
  and branch coverage of tier-3 modules, `x-ante`, the tx decoder,
  PrepareProposal / ProcessProposal and the multistore. Exit: a
  committed report (`docs/fuzz-coverage.md`) in which every registered
  `sdk.Msg` type has been executed by Go **successfully** and with each of
  its error codes in `deliver`, and every uncovered branch of a message
  handler or ante decorator is listed with the reason it cannot be reached
  (or a harness change that reaches it).
  *Progress (2026-10-19):* `crates/fuzz-diff/coverage.sh` (instrumented
  run of every harness, 176 runs clean) and `coverage-table.py`; report in
  `docs/fuzz-coverage.md`: 76.6% of tier-3 module lines, 83% of `x-ante`,
  80% of the tx decoder, 89% of `proposal.rs`; the per-message table, the
  types never executed with reasons, and what is open.
  *Fresh run (2026-10-21, `033bc74`):* all 179 scheduled coverage cases
  executed with zero differential mismatches. Five starts first collided
  with an ephemeral local port and were rerun clean below that range; the
  merged profile reports 76.8% of tier-3 module lines, 82.8% of `x-ante`,
  80.4% of the tx decoder and 89.4% of `proposal.rs`. The regenerated
  message report contains 267 entries, 274 passed-proposal payload
  executions across 17 types and 28 message types never executed
  successfully. Stable Rust still reports no branch data, so the branch
  and per-error coverage exit criteria remain open.
  *Harness follow-up (2026-10-21):* `DELIVER_GOVPASS` now submits a valid
  `MsgSetSendEnabled` that keeps `utia` enabled and grants a fuzz account
  circuit permission for an unused message URL (so it cannot interrupt
  later traffic). Targeted 150-block v10 and v9 runs executed the bank
  handler three times each and the circuit handler one / two times,
  finalized 5,010 txs and had zero mismatches. This closes two
  successful-handler gaps in the next full profile.
  *Attribution (2026-10-21):* successful `MsgSubmitProposal` no longer
  counts its payload as successfully executed. `GOV_EXECUTED` attributes
  Go's `proposal_passed` events to the submitted message types; the
  recorded corpus has the same accounting (`proposal_executed`). A fresh
  v10 `gov` run (seed 20261021, `GOVPASS`, `IBC`, 150 generated blocks,
  2,718 finalized txs) matched Go, including the new execution counts.
  A local Go 1.27 build produced CheckTx / PrepareProposal amino
  signature discrepancies, also with the signature cache off: a direct
  JSON probe confirms it emits literal U+FFFD where Go 1.26.9 and Rust
  emit `\ufffd` for invalid UTF-8. This is not evidence against the
  pinned Go oracle. Rerunning the affected v9 `gov` seed with Go 1.26.9
  matched every compared field (150 blocks, 2,614 finalized txs); two
  isolated amino sign-byte cases are pinned in `tests/regressions.jsonl`.
  C1.4 records subsequent pinned-compiler campaign results. The coverage
  baseline still needs a full rerun with the new accounting.
  *ICA host-parameter follow-up (2026-11-04):* governance-pass campaigns now
  query the current ICA host parameters, submit them through
  `MsgUpdateParams`, and fail closed if the proposal payload never executes.
  Targeted 60-block pinned v10 / v9 runs executed the handler 18 / 19 times,
  finalized 1,625 / 1,604 successful message deliveries and reported zero
  differential mismatches. This closes one reachable gap in the next full
  profile; it does not retroactively reclassify the other 22 entries or close
  F1.3's per-error and branch requirements.
  *Message-gap audit (2026-11-04):* exact pinned-app source review classifies
  all 23 never-success entries in the bounded branch profile: two are nested
  data, 13 have no registered service, seven cannot return code 0 through the
  apps' enabled routes, and ICA host parameter update is the sole reachable
  success gap. `docs/message-gap-audit-2026-11-04.md` records the per-type
  reasons. A fresh full profile must still observe the ICA host success, and
  per-error and uncovered-branch review remain open.
  *All-abstain tally follow-up (2026-11-04):* an opt-in governance campaign
  delegates voting power, casts abstain votes from every delegated fuzz
  account, and fails closed unless a rejected proposal's committed final
  tally has nonzero abstain power and zero yes, no and veto power. Targeted
  60-block pinned v10 / v9 runs finalized 1,133 / 1,025 transactions,
  attributed 10 / 8 all-abstain rejections and reported zero differential
  mismatches. The coverage profile and full nightly campaign now include this
  case at both app versions. This targets the previously uncovered
  `non_abstain.is_zero()` tally branch; the next instrumented profile must
  measure it, and the remaining branch and per-error requirements stay open.
  *StakeAuthorization follow-up (2026-11-04):* separate exact signed fixtures
  use the real v10 and v9 `authz-feegrant` genesis validators to exercise
  delegate allow-list and deny-list matches, partial and exact max-token
  consumption, over-limit preservation, grant deletion and an unlimited grant.
  The pinned 21-block runs each finalized 37 transactions (33 code zero),
  matched the four required authorization errors and reported zero differential
  mismatches. Adding only those two runs to the sealed 183-case instrumented
  profile increased covered `x/authz/src/authorization.rs` branch arms from
  39/106 to 45/106. The scheduled full profile still needs to rerun on the
  merged candidate. Separate signed v10/v9 staking-lifecycle fixtures now
  exercise undelegation, redelegation and cancel-unbonding authorizations,
  including destination-policy selection, failed-budget preservation, exact
  budget exhaustion and grant deletion. Focused 18-block runs finalized all
  16 required transactions at each version with zero differential or log
  mismatches. Their focused branch profile covers 25/106 arms in
  `x/authz/src/authorization.rs`, including six arms that were uncovered in
  the sealed 45/106 baseline. The exact merged-candidate profile passed all
  196 cases and measured the resulting union at 51/106 arms. Other per-error
  paths and the remaining uncovered-branch review stay open.
  *TransferAuthorization follow-up (2026-11-04):* exact signed v10/v9 IBC
  fixtures run only after the mock driver establishes `transfer/channel-0`.
  They cover grant-validation rejections, receiver and memo policies, finite and
  unbounded budgets, exact deletion versus multi-allocation update, and grant
  rollback after a transfer handler failure. Each pinned run finalized all 28
  required outcomes with zero consensus mismatches. A fail-closed postcondition
  requires exactly seven new packet sequences and the exact final grant after
  two failed missing-channel transfers. The focused profile covers 46/106
  `x/authz/src/authorization.rs` arms, including 40 TransferAuthorization arms
  that were uncovered in the exact 51/106 merged baseline. The next merged
  full profile must measure the union; this does not complete F1.3 or
  establish mainnet readiness.
  *Direct-aux signing follow-up (2026-11-04):* controlled signed v10/v9
  runtime fixtures pair the implicit-fee-payer `SIGN_MODE_DIRECT_AUX`
  rejection with a successful direct-aux sender whose fee is paid by a
  separate direct signer. Both pinned two-block runs checked the exact
  `sdk/4` rejection, proposal filtering, successful execution, signer
  sequences and sender/payer/recipient balances, with zero differential or
  log mismatches. The scheduled profile now includes both cases. This covers
  these two reachable direct-aux cases; the next instrumented profile must
  measure their branch contribution, and the wider F1.3 requirements remain
  open.
  *Malformed multisig signing follow-up (2026-11-04):* controlled v10/v9
  fixtures exercise a single key paired with multisig data, a 2-of-3 key with
  too few set bits, and nested multisig data paired with a single child key.
  They require exact CheckTx and forced FinalizeBlock codes, logs and gas,
  normal proposal rejection, and complete fee/balance/sequence rollback. This
  is bounded application differential evidence; the merged profile must still
  measure the branch contribution, and the wider F1.3 gates remain open.
  *Zero-threshold multisig follow-up (2026-11-04):* controlled v10/v9 fixtures
  exercise a wire-decoded `LegacyAminoPubKey` whose threshold is zero. Two
  unsigned sends require exact CheckTx, proposal and FinalizeBlock success,
  exact fees/transfers/sequences, and persistence of the same account key
  across the second commit. This is bounded application differential evidence;
  the merged profile must still measure the branch contribution, and the wider
  F1.3 gates remain open.
  *P-256 signing follow-up (2026-11-04):* controlled v10/v9 fixtures use a
  fresh secp256r1 account for two low-S signed sends and require exact key
  persistence, then require a mathematically valid high-S twin to reject with
  exact proposal, controlled forced-Finalize rejection and rollback results.
  The exact merged 206-case profile passed every case at both pins with zero
  consensus mismatches. It increased the handwritten-tier total from
  5414/13474 to 5424/13474 branch arms, `x/ante/src/pubkey.rs` from 5/14 to
  6/14, and `x/ante/src/signing.rs` from 48/72 to 55/72. This is bounded
  application differential and branch evidence; the wider F1.3 gates remain
  open.
  *P-256 rejection-boundary follow-up (2026-11-04):* controlled seven-block
  v10/v9 fixtures now submit short, zero-scalar, wrong-sign-doc and high-S
  signatures at sequence zero from a fresh secp256r1 account. Every rejection
  requires exact CheckTx code, log and gas, proposal exclusion and rejection,
  controlled forced-Finalize output, and unchanged fees, balances, sequence
  and absent public key. Two subsequent low-S sends must recover at sequences
  zero and one with exact gas, transfers and public-key persistence. Both
  pinned runs completed all six cases with zero differential or log
  mismatches. Invalid P-256 key encodings are rejected during full-app
  transaction decoding before the verifier's key-parse fallback, so this
  runtime fixture does not claim that unreachable branch. This remains bounded
  application differential evidence; the merged profile must still measure
  branch contribution, and the wider F1.3 gates remain open.
  *Upgrade-plan persistence follow-up (2026-11-04):* controlled v10/v9
  fixtures pass one proposal that resets the genesis software-upgrade and
  cancel-upgrade circuit breakers, then four separate proposals that schedule
  plan A, overwrite it with plan B, cancel it, and cancel again without a
  current plan. Each pinned 120-block run requires the exact submit, deposit,
  vote and passed-proposal counts; exact current-plan state after every
  proposal; zero applied heights for both plans; unchanged app version; and a
  final signed bank transfer with exact balances and sequence. The focused
  runs completed all five proposals and the recovery transfer with zero
  differential or log mismatches. The exact merged 212-case profile passed
  every case and increased `x/upgrade/src/lib.rs` from 29/54 to 31/54 branch
  arms. This is bounded application differential and branch evidence; it does
  not satisfy the clean-night, mainnet-soak or production-readiness gates.
  *Upgrade-plan rejection follow-up (2026-11-05):* the same controlled mode
  now passes five additional separately tracked proposals whose software
  upgrade payloads must fail execution for nonzero deprecated time, non-null
  upgraded client state, empty name, nonpositive height and past height. Every
  case requires its exact stored payload, consecutive proposal ID, submit /
  deposit / vote counts, failed event log, queried failed reason and status,
  matching final tally, absent current plan, zero applied heights and unchanged
  app version. Final 240-block v10.5.0 and v9.0.8 runs completed all five
  rejected executions plus the existing lifecycle and signed recovery with
  zero differential or log mismatches. Invalid authority is rejected during
  governance proposal admission and therefore cannot cover the upgrade
  handler's authority branch. The completed-name branch needs a genuine
  applied-upgrade marker and remains for mainnet-shaped or post-upgrade state.
  The exact merged 212-case branch profile passed every case and increased
  `x/upgrade/src/lib.rs` from 31/54 to 35/54 branch arms. The wider F1.3 and
  production-qualification gates remain open.
  *Missing upgrade-handler halt follow-up (2026-11-05):* controlled v10/v9
  fixtures now pass a circuit-reset proposal and a separate unknown-name plan
  due at the last requested block. Credit requires the exact normalized Go and
  Rust upgrade-needed errors, identical canonical `upgrade-info.json` bytes,
  the exact plan still committed, both circuit breakers still reset, no applied
  height, and matching `Info` app hash and height H-1 after the failed
  FinalizeBlock. Both focused runs passed two proposals, stopped before Commit
  H, and recorded zero differential or log mismatches. This covers the
  cosmovisor/operator stop boundary in the application harness; it does not
  count as a clean night, mainnet soak, or general readiness evidence.
  *Unsafe upgrade-skip follow-up (2026-11-05):* `NodeOptions` and the production
  `start`, `abci` and executing `follow` paths now carry Go-compatible
  `--unsafe-skip-upgrades` heights into the actual upgrade PreBlock state;
  persistent reopen and in-memory ABCI use the same setter. Controlled v10/v9
  fixtures pass the reset and unknown-handler plan proposals, put a signed send
  in due block H, and require successful Finalize/Commit, exact equal nonempty
  H app hashes, cleared current plan, zero applied height, unchanged app
  version, reset breakers, committed send state and no `upgrade-info.json`.
  Both focused 80-block runs completed with zero differential/log mismatches.
  This is bounded operator/configuration parity and branch evidence, not a
  clean night, volume run, mainnet soak, or readiness recommendation.
  *Public-key rejection follow-up (2026-11-04):* controlled v10/v9 fixtures
  use fresh funded accounts with no stored key. Malformed-length secp256k1 and
  Ed25519 signer keys must recover with exact `undefined/111222` CheckTx
  outcomes, remain in PrepareProposal, and be rejected by ProcessProposal;
  successful sequence-zero secp256k1 sends then prove check-state recovery and
  exact key persistence. Two valid Ed25519 attempts provide an ordering and
  rollback control: they require exact `sdk/8` outcomes, proposal exclusion,
  ProcessProposal rejection, and controlled forced-Finalize rollback. Both
  malformed-key panics stay behind ProcessProposal rejection because bypassing
  that consensus boundary terminates the Go ABCI connection rather than
  returning a transaction result. Exact committed balances, sequences,
  recipient transfers, and stored keys are required after every block. This
  remains bounded application differential evidence until the merged profile
  measures its branch contribution; it does not complete F1.3 or establish
  mainnet readiness.
  *Evidence submission follow-up (2026-11-04):* exact signed fixtures require
  the `evidence/5` rejection for an equivocation stored by the v10 `evidence`
  scenario replay and the recovered nil-router panic (`undefined/111222`)
  for a new, basic-valid equivocation at both pinned app versions. The focused
  v10 / v9 probes finalized 19 / 18 transactions with zero differential
  mismatches. Adding only those two instrumented runs to the sealed 185-case
  profile increased covered `x/evidence/src/lib.rs` branch arms from 21/46 to
  29/46. These are the reachable terminal outcomes with Celestia App's nil
  evidence router; they do not turn the app-impossible handler into a
  successful-path target or complete the remaining per-error/branch review.
  *Evidence validation follow-up (2026-11-04):* a second exact signed fixture
  requires `evidence/3` for omitted evidence and each
  of the four `Equivocation.ValidateBasic` boundaries at both pinned app
  versions. Focused seven-block v10 / v9 probes each finalized 22 transactions
  (17 code zero) with zero differential mismatches. Wrong type URLs, including
  an empty type URL, fail interface unpacking before handler execution. Adding
  only these two instrumented runs to the sealed 187-case profile increased
  covered `x/evidence/src/lib.rs` branch arms from 29/46 to 33/46. Other
  evidence begin-block/genesis branches and the wider F1.3 review remain open.
  The same review found that Rust formatted a non-positive equivocation time as
  RFC3339 while Go uses `time.Time.String()`. A passed `MsgSubmitEvidence`
  proposal persists this handler error in `failed_reason`, producing an app-hash
  split on the pre-fix code. The formatter now matches Go, with exact signed
  eight-block proposal lifecycles at v9.0.8 and v10.5.0 each reaching one
  matched failed proposal and zero differential or log mismatches. This closes
  that reproduced path only; the remaining F1.3 and qualification gates stay
  open.
  *Begin-block evidence follow-up (2026-11-04):* controlled v9.0.8 and v10.5.0
  runs now require stale duplicate-vote evidence to exceed patched one-block
  and one-second limits; a separate v10.5.0 run requires the Celestia fork's
  removed-validator ignore path. The gate verifies the staking and slashing
  preconditions, matching successful finalization and commit, and unchanged
  evidence, jail, bond and tombstone state before granting exact boundary
  credit. All three focused probes finalized their controlled blocks with
  zero differential or log mismatches. These synthetic branch probes are not
  mainnet-shaped evidence. The exact merged `bd692f8` candidate then passed all
  192 scheduled profile cases with zero consensus mismatches; the added probes
  increased covered `x/evidence/src/lib.rs` branch arms from 33/46 to 34/46.
  The other 12 evidence arms, the wider uncovered-branch review and the
  mainnet-shaped qualification gates remain open.
  *Historical-stake slashing follow-up (2026-11-04):* exact signed v9.0.8
  and v10.5.0 fixtures now create a second bonded validator, delegate to the
  recorded source validator, then create a direct unbonding delegation, a
  redelegation and a downstream destination unbonding before injecting one
  fresh duplicate vote. Credit requires all five setup transactions, the
  recorded infraction validator set, eligible creation heights and nonzero
  burns, followed by matching finalization and commit plus exact direct,
  downstream, destination-share, source-token and staking-pool changes,
  evidence storage, jail, permanent jail end and tombstone. The supply check
  includes the exact same-block provision calculated from the committed
  minter. Both focused eight-block probes finalized 22 transactions with zero
  differential or log mismatches. The two focused instrumented runs increased
  covered `x/staking/src/slash.rs` branch arms from 15/60 in the sealed merged
  profile to 32/60. These are synthetic application `BeginBlock` lifecycles;
  they do not cover Comet evidence-pool admission or signatures, mainnet-shaped
  state, the remaining slash arms, volume or observation-window gates.
  *Evidence genesis follow-up (2026-11-04):* pinned v9.0.8 and v10.5.0 JSON
  differential probes cover empty and null genesis, nested `Any` Unicode,
  scalar-null defaults, invalid later entries, duplicates and wrong interface
  types. Two deterministic 10,022-input mutation runs reported zero mismatches
  in decode acceptance and successful packed bytes, hashes, validation text
  and duplicate ordering. Rust now validates the complete genesis list before
  writing, preserves Go's null/default behavior, emits the raw duplicate hash,
  and converts JSON strings exactly once across nested `Any` values and
  ordinary maps. Unit tests also prove that a later validation error leaves no
  evidence writes. Rejected-input panic identity and error text are deliberately
  outside this oracle, and these bounded probes do not establish InitGenesis
  cache rollback, mainnet-shaped replay or production readiness.
  *Governance parameter rejection follow-up (2026-11-05):* exact signed
  v10.5.0 and historical v9.0.8 fixtures submit 29 single-field invalid
  `MsgUpdateParams` payloads, deposit and cast yes votes from every delegated
  fuzz account, then require every passed-tally execution to fail with its
  exact deterministic validation reason. The gate checks stored payloads,
  proposal phases and indexes, terminal events and tallies, unchanged
  parameters, removed queue/deposit/vote records, exact refunds, fees,
  sequences and module balance, plus a signed recovery commit. The nonpositive
  non-null maximum deposit period case is excluded because Go embeds a
  process-dependent pointer address in its error text. Both focused six-block
  probes completed all 29 cases with zero consensus or log mismatches. These
  bounded synthetic lifecycles are included in the exact merged profile below
  and do not complete F1.3, F1.12, volume, mainnet-shaped state,
  observation-window or production-readiness gates.
  *Governance message-server follow-up (2026-11-05):* focused pinned v10.5.0
  and historical v9.0.8 fixtures cover the invalid-`authors` metadata fallback,
  nil legacy content panic, weighted-vote overflow and both legacy text length
  limits. The metadata control carries two ordered valid `MsgUpdateParams`
  payloads: the first sets `proposal_cancel_dest` to the valid proposer address
  and the second restores the exact baseline parameters. It passes with a
  yes-only tally and binds both exact payloads, two handler executions, advisory
  metadata, phase indexes, cleanup, refund and recovery accounting. Rejected transactions
  bind successful CheckTx, exact codes and deterministic logs; the nil-content
  panic binds its stable code and marker because Go's recovered log includes a
  process-specific stack. Both six-block probes completed all five cases with
  zero consensus mismatches and the expected one nil-panic log-only difference.
  An empty v1 proposal is rejected by Celestia App's ante
  `ParamFilterDecorator` (`sdk/18`) before the message server, and an
  unregistered legacy content type is rejected
  by interface decoding before the legacy handler, so neither can honestly
  credit those handler arms in a full-app run. The exact merged `e1a4677`
  profile passed all 229 scheduled cases with zero consensus mismatches and
  measured `x/gov/src/msgs.rs` at 103/110 branch arms. The valid nonempty
  cancellation destination now has both outcomes; the remaining seven arms
  are the documented ante/interface/prevalidation or unstable-text
  exclusions. This closes merged-profile accounting for these bounded cases,
  not F1.3, F1.12, volume, mainnet-shaped state, observation-window or
  production-readiness gates.
  *SendAuthorization coverage-schedule follow-up (2026-11-06):* the existing
  exact signed v10/v9 regression already runs nightly, but was absent from the
  instrumented profile. The coverage schedule now includes both 28-block
  fixtures, which bind budget exhaustion, allow-list precedence, repeated
  inner messages, grant replacement and transaction rollback. Fresh focused
  runs each finalized all 44 scripted transactions (35 code zero) with zero
  consensus or log mismatches. Adding their profiles to the sealed `e1a4677`
  baseline increased global handwritten coverage from 5615/13522 to
  5617/13522 and `x/authz/src/authorization.rs` from 92/106 to 93/106. The
  merged schedule still requires a fresh full profile; the remaining authz
  arms and wider F1.3 gates stay open.
  *Grant-validation follow-up (2026-11-06):* four exact signed `MsgGrant`
  regressions now require both pinned app versions to reject a nonpositive
  SendAuthorization spend limit, a duplicate SendAuthorization allow list, a
  negative StakeAuthorization maximum and an unspecified StakeAuthorization
  type with their exact codespaces, codes and stable log markers. Both
  five-block focused runs finalized all four expected failures with zero
  consensus or log mismatches. A raw LLVM coordinate comparison against the
  sealed `529066c` profile found four previously uncovered true arms in
  `x/authz/src/authorization.rs` (lines 152, 158, 167 and 174). The focused
  profile is not a merged-profile union; the scheduled full qualification
  must measure the resulting totals, and the wider F1.3 gates stay open.
  *Branch and outcome review (2026-12-15):* `crates/fuzz-diff/branch-review.py`
  gives every uncovered handler and ante branch arm in `x/*` a reason from
  `branch-review.tsv`, and `msg-review.py` lists every outcome (success and
  each error code) of the 128 registered message types in `msg-review.tsv`.
  On the branch profile of `88092335` (267 runs, zero mismatches against
  v9.0.8, v10.6.0 and v11.0.0; 6,229 / 18,115 LLVM branch arms), both
  `--check` runs pass: 1,930 regions and 1,367 outcomes reviewed, none
  pending. 743 branch rows and 459 outcome rows are harness gaps that name
  the generator change that reaches them, so the exit stays open. Report:
  `docs/fuzz-coverage.md`, "Branch and per-message outcome review".

  *Gap closing (2026-12-16):* five fixture sets now pin more handler and
  ante outcomes against Go v10.6.0 and v11.0.0, with zero consensus
  mismatches: `circuit-breaker-boundaries` and `handler-boundaries` (#1039);
  `governed-boundaries`, which reaches errors that only a passed proposal
  can return, slashed and jailed validators, v1beta1 content checks and
  recovered panics (#1045); `power-boundaries` and `hyperlane-boundaries`,
  which reach staking/30, authz `MsgExec` errors, vesting
  `MsgSetWithdrawAddress`, signal/3, 12 Hyperlane rows, fibre escrow and
  signature errors, and the PFB / PayForFibre circuit trips (#1049); and
  the IBC fixtures in F1.4 (#1040, #1047, #1052, #1056, #1057). Log-only
  differences were fixed (`docs/security.md` findings 134, 135, 137, 138
  and 139). On `main` after #1057, 250 outcome rows (237 IBC, 13 non-IBC)
  and 343 branch rows (73 IBC) are still `harness-gap`. The 13 non-IBC rows are 8 zkISM proof errors (they need
  real SP1 / Groth16 proofs), PayForFibre sdk/18 and 111222 (Go's
  ProcessProposal rejects the block first) and 3 nested
  `MsgExecLegacyContent` codes (the harness cannot yet attribute them).
  Rows were removed by reading the code, so the next `COVERAGE_BRANCH=1`
  profile on the frozen candidate must re-run both `--check` commands.

- [ ] **F1.4 IBC with valid proofs and signed Hyperlane.** `DELIVER_IBC`
  already drives a mock counterparty (`crates/fuzz-diff/src/ibcmock.rs`)
  whose harness-held ed25519 validator signs headers committing to IAVL
  stores. Real ICS-23 proofs reach client, connection and channel setup,
  packet receive / acknowledgement / timeout, PFM and ICA host paths,
  misbehaviour, client upgrades and channel upgrades / closes. It also
  mutates proofs and packets; these paths are no longer restricted to
  recorded fixtures or decode-only operations. See `docs/security.md`,
  "Fuzzing", for the implemented sequence and its limits.
  `DELIVER_HL_ISM=message-id|merkle-root` uses harness-held 2-of-3
  validators and requires successful incoming collateral and synthetic
  transfers, with explicit counts. PR #113's pinned v10.5.0 / v9.0.8
  campaigns on `65e08e3` completed 400 generated blocks, 966 finalized
  txs and 65 successful signed incoming transfers without a consensus
  mismatch. PR #122 made ordinary signed upgrade campaigns fail unless both
  kinds succeed before the v9 → v10 switch and records counts by app version. Its exact
  pinned Merkle-root regression completed 100 blocks / 616 finalized txs
  with v9 collateral 1 / synthetic 1 and v10 collateral 1. An exact-main
  message-ID run on `374bb62` completed 300 blocks / 1,078 finalized txs
  with v9 collateral 1 / synthetic 1 and v10 collateral 3 / synthetic 3.
  Both runs had zero consensus mismatches or splits. These are bounded
  candidate results, not saturation.
  *Channel-upgrade follow-up (2026-10-29, PRs #140 and #141):* after a real
  ICA host-channel upgrade opens, the mock now executes permissionless
  acknowledgement / receipt pruning before starting another upgrade. Pinned
  v9 and v10 300-block regressions reached five and six successful pruning
  calls with zero mismatches. Celestia enables the ICA host without the
  controller, so a successful `MsgChannelUpgradeAck` handshake is not
  reachable: valid `FLUSHING` counterparty proofs reach the host callback,
  which aborts the upgrade and returns code 0 with `FAILURE`. The regressions
  attribute two v9 and three v10 executions only when that response and the
  exact pending channel / sequence callback error occur in the same result.
  This is negative-path coverage, not successful-handshake credit.
  *Packet-forward follow-up (2026-10-29, PRs #147–#150):* separate opt-in
  contracts now require the exact forwarded packet and delayed original
  acknowledgement for downstream success and error, one exact timeout and
  configured retry before downstream success, and the recorded retry's
  timeout followed by PFM v8.2.0's exact max-retries error acknowledgement.
  Each path passed pinned v9 and v10 300-block differentials with every
  required event exactly once and zero mismatches. The error and exhaustion
  contracts execute PFM's refundable unwind path; differential state equality
  covers its effects, without a separate balance assertion. These are bounded
  regressions, not volume or three-night qualification evidence.
  *PFM metadata-error follow-up (2026-11-04):* a separate signed-counterparty
  contract relays exact packets for a typed `receiver` parse error, a
  U+10FFFF channel identifier validation error, and a `forward:null` transfer
  control. Credit requires the official pinned-Go acknowledgement bytes in the
  exact code-0 result, no forwarded packet, the committed acknowledgement hash
  and unordered-channel receipt, zero error-case voucher balances, and the
  exact control voucher balance. Dropped relayer transactions are re-proved
  and retried without changing packet identity. Pinned v9.0.8 and v10.5.0
  300-block seed-8083 differentials each credited all three cases exactly once
  with zero consensus mismatches or splits. These are bounded regressions, not
  exact-current volume, clean-night or mainnet-soak evidence.
  *ICA encoding follow-up (2026-10-29):* an opt-in contract executes an exact
  successful host packet under proto3, upgrades that real ICA channel to
  proto3json, then requires the exact second packet's success acknowledgement.
  Credit is tied to each full packet and its code-0 acknowledgement; scheduled
  packets and channel-upgrade events alone do not count. The existing pinned
  v10/v9 regressions are now part of the instrumented candidate profile rather
  than nightly-only checks. Fresh 300-block focused runs finalized 642 / 539
  transactions (301 / 242 code zero), credited both exact acknowledgements
  once per version and had zero consensus mismatches. The exact full profile
  increased global handwritten coverage from 5621/13522 to 5624/13522 through
  one arm each in SDK coins, feegrant allowance and the Tendermint light
  client, while `x/ibc/src/upgrade.rs` remained 88/160. Its primary
  contribution is fail-closed lifecycle evidence on each future candidate,
  not new channel-upgrade semantic coverage, volume, observation-window or
  readiness evidence.
  *ICA order-transition follow-up (2026-11-06):* an opt-in signed-counterparty
  contract first requires an exact successful packet on the Unordered ICA
  channel, upgrades it to Ordered and requires the exact next packet, then
  upgrades back to Unordered and requires a third exact packet. Dropped relays
  retain and re-prove the same packet sequence; upgrade credit binds the exact
  channel, upgrade sequence and emitted ordering. Pinned v10.5.0 and v9.0.8
  300-block seed-8083 differentials delivered 583 / 521 transactions (250 /
  236 code zero), credited the baseline, both transitions and both
  post-transition acknowledgements exactly once, and had zero consensus
  mismatches. Focused branch instrumentation newly reaches four previously
  uncovered arms in `x/ibc/src/upgrade.rs` at the two sequence-rewrite
  conditions. This is bounded synthetic lifecycle evidence, not complete IBC
  coverage, volume, observation-window, mainnet-soak or readiness evidence.
  *ICA upgrade-timeout boundary follow-up (2026-11-06):* a second opt-in
  timeout contract advances the proved counterparty channel monotonically
  from OPEN to FLUSHING at the unchanged upgrade sequence. It first proves
  that channel at the stored timeout timestamp minus one nanosecond and
  requires the exact `channel/39` rejection plus byte-identical local
  channel, upgrade, counterparty-upgrade, error-receipt and client-prefix
  state. Only then does it prove the same FLUSHING channel at the exact
  timeout, require successful restoration and deletion, the code-34 receipt
  and committed client update, and finish with an exact ICA recovery
  acknowledgement and raw receipt/acknowledgement commitment. Pinned
  v10.5.0 and historical v9.0.8 120-block seed-18092 differentials finalized
  65 / 63 transactions (43 / 38 code zero), credited all four controlled
  transactions and five lifecycle gates exactly once, and had zero consensus
  mismatches. Focused instrumentation reaches both outcomes of the timeout
  boundary at `x/ibc/src/upgrade.rs:1139` and the FLUSHING arm at line 1150.
  This is bounded synthetic boundary and cleanup evidence, not complete IBC
  coverage, volume, observation-window, mainnet-soak or readiness evidence.
  *Expired-client follow-up (2026-10-29):* an opt-in contract creates a
  dedicated one-second Tendermint client while it is active, binds its ID to
  the exact client type and consensus height, then submits a valid signed
  update after expiration. Credit requires that exact client ID, `client/29`
  and `Expired` status in the finalized rejection. Pinned v9 and v10
  300-block differentials delivered 481 and 707 transactions, observed the
  exact rejection once in each run and had zero mismatches or splits. This is
  bounded negative-path coverage, not volume or three-night qualification.
  *Frozen-client follow-up (2026-10-29):* an opt-in contract submits two
  conflicting signed headers to the dedicated second Tendermint client and
  waits for that exact client's `client_misbehaviour` event. It then builds a
  fresh signed update from the retained trusted height and requires the exact
  client ID, `client/29` and `Frozen` status in the finalized rejection. Core
  checks the Frozen status before verifying the header, so this proves the
  status gate and does not claim successful header verification. Pinned v9
  and v10 300-block differentials delivered 546 / 639 transactions (223 / 314
  code 0), confirmed the freeze and attributed the rejection exactly once in
  each run, with zero mismatches or splits. This is bounded negative-path
  coverage, not volume or three-night qualification.
  *ICA application-error follow-up (2026-10-29):* an opt-in contract relays a
  dedicated proto3 ICA host packet whose bank send exceeds the funded
  interchain account balance. Credit requires the full exact packet and
  ibc-go's canonical `ABCI code: 5` error acknowledgement in a code-0 outer
  delivery, together with the same result's converted
  `ibccallbackerror-ics27_packet` event identifying the host channel and
  insufficient-funds cause. The packet payload and canonical acknowledgement
  are exact; the callback module, host channel, failure status and error cause
  are matched rather than accepting an arbitrary ICA error. Pinned v9 and v10
  300-block differentials delivered 556 / 669 transactions (246 / 324 code
  0), attributed this lifecycle exactly once in each run and had zero
  mismatches or splits. This is bounded negative-path coverage, not volume or
  three-night qualification.
  Remaining work is to establish complete coverage and qualifying volume
  across ICS-20 denoms / amounts / receivers, other acknowledgement forms and
  ICA error classes, mutated headers, broader misbehaviour and other frozen
  client operations, and signed Hyperlane verification paths. The exact PFM,
  ICA, expired-client and frozen-client lifecycles above still need the same
  exact-candidate saturation as the rest of this harness. Exit: F1.2's
  exact-candidate volume and three-night criteria for this harness too, plus
  F1.3's coverage accounting.

  *Proof-content and client campaigns (2026-12-16):* #1040 relays 127 fixed
  cases at app versions 9, 10 and 11 with zero mismatches: wrong-content
  membership and non-membership proofs, wrong proof heights, malformed
  acknowledgements, ICS-20 and PFM edge packets, and ICA host errors.
  #1047 adds `DELIVER_IBC_CLIENT_MUTATIONS_REQUIRE=1`, 142 fixed relays
  that must each finalize with their required outcome: 07-tendermint
  headers changed in one field (one, three and mixed-key validators), trust
  level and trusting period, misbehaviour, client create / update / upgrade
  / recover / params and `MsgIBCSoftwareUpgrade` errors (app version 11
  only), solo machine creates, headers and misbehaviour, and connection and
  channel handshakes in the wrong state or with unsupported versions. Runs
  at v9.0.8, v10.6.0 and v10 → v11.0.0 (360 blocks, seeds 8086 and 9123)
  had zero mismatches; two log-only differences were fixed (finding 137).
  A profile of these runs removed 114 branch rows.

  *IBC rounds 3 and 4 (2026-12-16):* #1052 adds 17 cases and requires a
  matching CheckTx rejection for every dropped case. #1056 adds 52 chained
  flows: delayed connections, transfer acknowledgements and timeouts, ICA
  host open / close / reopen with bad packets, and channel upgrades of the
  ICA host channel (try / confirm / cancel). #1057 adds 71 cases over 17
  crafted ICS-23 proof specs and the `ibc-governed-boundaries` script
  fixture: every `MsgRecoverClient` error and three recoveries, allowed
  clients, and 09-localhost channels. The campaign now has 282 cases and
  runs 480 blocks; v9.0.8, v10.6.0 and v10 → v11.0.0 had zero mismatches.
  Log-only differences were fixed (findings 138 and 139). Remaining IBC
  gaps: upgrade init / ack / timeout (they need an authority-started
  upgrade on this chain), ICA host parameters changed through governance,
  transfer-relay and packet-forward rows, the leafless-spec
  `key_for_comparison` arm, and most of the 237 IBC outcome rows. Rows were
  removed from partial profiles, so the frozen-candidate `coverage.sh` run
  must re-run both `--check` commands.

- [ ] **F1.5 The v9 → v10 upgrade.** `deliver` supports `v9-upgrade` and
  `v9-upgrade-boundary`, switching the pinned Go binary after the upgrade
  commit while Rust continues in one process. `DELIVER_UPGRADE` builds
  generated state before signalling and continues after the switch. The
  C1.4 v10.5.0 campaign records twelve clean upgrade seeds; this is progress
  toward the required 50 runs, not completion on a new candidate.
  *Signed devnet follow-up (2026-11-03):* clean exact candidate
  `5641e7d3837630e5899ba9d7e81ec372883d3cbd` completed 50 different seeds
  (25 message-ID and 25 Merkle-root ISM), each with 240 generated blocks,
  one actual Go v9.0.8 → v10.5.0 binary switch and successful finalized v10
  traffic. Both signed v9 incoming transfer paths succeeded before every
  switch. Totals: 12,000 blocks, 42,790 finalized transactions, 21,363 code 0,
  zero consensus mismatches; 1,073 text-only differences remain separately
  retained. Both signed v10 paths were observed in 44/50 runs, not every run.
  The [receipt](docs/evidence/signed-upgrade-5641e7d.json) pins source,
  compilers, input/receipt hashes, flags and local raw-artifact locations;
  independent review recomputed all run markers and totals. This supplies
  bounded devnet evidence on that candidate. Mainnet-shaped rehearsal,
  coverage, saturation and observation-window requirements remain open;
  the evidence does not automatically transfer to later commits.
  A later clean candidate,
  `2278be4e9e8aeb43a4bafb94ce37ce105184a498`, repeated the same 50 signed
  upgrades after its 1,065,635-transaction volume campaign: 25 runs per ISM,
  12,000 generated blocks, 42,790 finalized transactions, 21,363 code 0 and
  zero consensus mismatches. Qualification verified unchanged source and
  input hashes, no hidden root index entries, and clean status with fsmonitor
  disabled. The [combined receipt](docs/evidence/qualification-2278be4.json)
  retains those checks. This remains bounded devnet evidence; the
  mainnet-shaped upgrade rehearsal and other F1 gates remain open.
  *Retargeted 2026-12-16 (ADR 0012):* the upgrade that the candidate must
  pass is now v10.6.0 → v11.0.0 (`v11-upgrade`), as Mainnet ran it at
  16,375,762. The v9.0.8 → v10 upgrade stays a historical regression.
  Exit: `deliver` across the upgrade (Go v10.6.0 → v11.0.0, Rust in one
  process; was v9.0.8 → v10.5.0), with fuzzed state built before it (pending unbondings and
  redelegations, open proposals, grants, allowances, vesting, IBC
  channels, hyperlane routes) and fuzzed txs after it, clean over at least
  50 upgrade runs with different seeds; and F1.6's mainnet-state rehearsal
  of the same upgrade.
  *Persistent replay (2026-10-28, PR #108):* both recorded upgrade
  scenarios reopen the real App at H−1, H and H+1 on RocksDB and redb
  (12 cases), retaining Go app-hash / tx-result parity, app version and
  store mount / commit timing. This tests orderly database reopen.
  *Real-App node recovery (2026-10-28):* `upgrade_handshake` uses a new
  `v9-upgrade-replay` fixture with 40 full Go blocks, seen commits and
  matching ABCI responses (v9.0.8 → v10.5.0, core v0.42.3, Go 1.26.9).
  On RocksDB and redb at H−1 / H / H+1, it reopens all databases after
  either saving the block or committing the real App before consensus
  state is saved (12 cases). Seen commits verify against the current
  validators; reconstructed requests are passed unchanged and compared
  with Go. Recovery must match uninterrupted state and continue through
  the remaining blocks, including post-upgrade bank and reward txs.
  Call counts distinguish real-App replay from stored-response recovery.
  This is controlled close/reopen with synced writes.
  *SIGKILL replay (2026-10-29, PR #123):* the same RocksDB / redb matrix
  now also runs in child processes killed at H−1 / H / H+1, either after
  the authenticated block-store write or after the real App commit returns
  but before consensus state is saved (12 cases). The parent reopens all
  databases, requires one-block recovery, matches the uninterrupted state,
  App info and Go-authenticated consensus results, then executes every
  remaining authentic block. This tests process death after completed
  synced writes; interruption during a write and power-loss durability
  remain outside this evidence.
  *Persisted validator and parameter history (2026-10-29, PRs #131 and
  #132):* the same authenticated matrix now includes the fixture's sole
  validator update at H7, its pending H8 set and active H9 set as recovery
  checkpoints, in addition to the H12 upgrade boundary. Both backends and
  both controlled-close / SIGKILL modes compare
  `LastHeightValidatorsChanged` and complete historical validator sets
  through H+2 with an uninterrupted reference before continuing through
  the upgrade. Every historical consensus-parameter record is loaded
  through recovered H+1 and final H+1 and compared with the frozen genesis
  and complete Go response bytes; the stored app version is 9 through H12
  and 10 from H13.
  The fixture emits complete parameters on every block, so this does not
  test sparse `last_height_changed` backpointer reconstruction. A separate
  pinned celestia-core v0.40.9 / v0.42.3 StateStore regression covers full
  and sparse parameter records, close/reopen, pruning that retains a live
  anchor and explicit missing-anchor failure on RocksDB and redb. That
  synthetic store regression does not establish real-App sparse-update
  recovery or close F1.
  *Lagging and pruned App reopen (2026-10-29, PRs #133 and #134):* with
  node/block/state stores at H20 and only the App rolled back to the
  post-upgrade H13 state, both backends replay exactly H14–H20 through the
  real App, compare every reconstructed `FinalizeBlock` request and
  consensus result with the frozen Go fixture, retain the H20 consensus
  state/history and then execute H21–H40. A separate
  `min-retain-blocks = 5` case reaches block base 15 at H20, reopens with a
  zero-block handshake and continues to H40 / base 35. It requires old
  block bodies, parameters and per-height results to be gone. Unexpired
  evidence headers/commits and retained parameters/results match the frozen
  Go data; validator history matches the uninterrupted Rust reference.
  These are orderly rollback/reopen and pruning paths on the devnet
  fixture. They do not cover a crash during rollback/pruning,
  expired-evidence pruning, cross-upgrade App rollback or power loss.
  *Restored App checkpoint replay (2026-10-29, PR #137):* closed Rust App
  databases produced by replaying authenticated Go blocks through H11
  (app v9) and H12 (app v10) are paired with separately persisted node,
  block and state stores at H20. Both backends require exactly nine real
  block replays for H12–H20 and eight for H13–H20. Every reconstructed
  `FinalizeBlock` request and consensus result matches the frozen Go fixture; H20 state
  and history remain equal to the uninterrupted reference before authentic
  execution continues through H40. This covers orderly checkpoint
  pairing and reopen across the upgrade. The donor databases are not Go
  database or snapshot imports, and this does not establish cross-upgrade
  rollback-command parity, crash recovery or power-loss durability.
  *Snapshot boundary (2026-10-28):* on the same fixture (H=12), pinned Go
  v9.0.8 exports H, but v10.5.0 cannot export H after opening the upgraded
  database (`fibre` has no version at H). A fresh Go v10 receiver accepts
  the v9-produced H snapshot, then aborts restoration (`valaddr` version
  0 versus H). The v10 H+1 export/restore control succeeds with the
  recorded app hash. Frozen Go snapshots pin matching Rust outcomes on
  both backends, including successful H+1 reopen and replay through the
  remaining transactions. This is a shared exact-height limitation, not
  evidence for a permissive restore change or completion of snapshot /
  mainnet-state qualification. Reproduction: `conformance/devnet/README.md`.
  *Governance/cosmovisor restart (2026-11-05):* a controlled persistent
  v9 run passes governance to schedule the canonical `v10` plan, halts both
  pinned v9 apps at the exact due height with byte-identical
  `upgrade-info.json`, then restarts the same homes under pinned v10.5.0 and
  Rust v10 execution. The identical block retry, upgrade marker, complete
  module-version map, fibre/valaddr stores, Commit app hash, Info app version
  9, second process restart and signed recovery all match with zero
  differential or log differences. Rust authenticates the disk plan against
  the identical committed next-height plan before persisting node-local
  execution identity outside the app hash. Regressions also cover post-upgrade
  export behavior and authenticated U−1 snapshot restore/store loading. This
  is one fixed devnet-shaped 82-block case, not the required 50-seed upgrade
  volume, mainnet-shaped state, three clean nights, three-day mainnet soak or
  a production-readiness recommendation.
  *Real-world half (2026-10-20):* mainnet's own upgrade at 15,116,658
  executed by `follow` with every app hash and tx result matching (M13).

- [ ] **F1.6 Mainnet-shaped state.** The harnesses start from devnet
  genesis (a handful of validators, 12 fuzz accounts). Mainnet has 100
  validators, large delegation and unbonding sets, years of distribution
  rounding, many IBC clients and channels, vesting accounts and its own
  parameters. Exit: `deliver` and `pp` run from a mainnet snapshot
  restored into both apps (validator keys replaced the same way in both,
  like a testnet fork), clean over at least 10 000 generated blocks; and
  the v10 → v11 upgrade (ADR 0012) executed on that state with every
  store's root hash equal. Run the blocks in parallel shards so that the
  campaign ends within 12 hours (ADR 0013).

  *Progress (2026-12-16, #1042):* `FUZZ_MAINNET=<scale>` gives `deliver`
  and `pp` a seeded genesis with Mainnet's shape at height 16,850,191 (302
  validators, 310,592 delegations, 17,394 unbonding delegations, 1.71 M
  accounts, 183 IBC clients, 711 channels), and a nightly
  `mainnet-<k>of<n>` job runs it. 10,200 generated blocks at scale 0.1 in
  three shards and three v9 → v10 upgrade runs had zero mismatches. This
  work found and fixed an x/ibc genesis parity bug. #1046 adds Go's
  `InitChain` validator check (sort by public key, Go's error texts, sorted
  response) to the v0.50 path, and `deliver` checks it against Go on every
  run (`GENESIS_VALIDATORS`; genesis only, `docs/security.md` finding 136).
  Design and 12-hour plan: `docs/mainnet-shaped-state.md`. Open: a real
  snapshot restore, distribution history, a scale-1 run on a VM with at
  least 32 GB, and the 10,000-block and v10 → v11 exit runs on the frozen
  candidate. Owner decision: does the exit accept synthetic Mainnet-shaped
  state in place of a restored snapshot?

- [ ] **F1.7 Consensus-layer differential.** The consensus oracle ops
  listed below already compare celestia-core behavior under mutation and
  run in the nightly execution workflow. Qualification still needs the
  required input volume after each op's last fix. Required scope against
  pinned celestia-core v0.42.8 (celestia-app v11.0.0, ADR 0012; was
  v0.42.3 / v0.40.9):
  `ValidateBlock` and header validation, `LastCommit` / commit
  verification, vote and proposal signature checks, duplicate-vote and
  light-client-attack evidence verification, validator updates from
  `FinalizeBlock` (key types, powers, overflow), consensus-param updates,
  block part sets and the propagation (compact block / RECOVERY) decoding.
  Plus a signature-verification differential for ed25519 (celestia-core's
  verification rules), secp256k1 (finding 25 was found by reading) and
  secp256r1, and mutated-proof differentials for ICS-23, NMT and SP1
  Groth16 verification (both must reject the same invalid proofs). Exit:
  each op clean for at least 10⁸ inputs after its last fix, on the frozen
  candidate against core v0.42.8, shown by a qualified
  `scripts/fuzz/consensus-cloud.sh collect` receipt (at most 12 hours,
  ADR 0013).

  *Progress (2026-10-19):* `conformance/fuzzoracle/v10/consensus.go` and
  `crates/fuzz-diff/src/consensus.rs` add seventeen ops (`c_vote`,
  `c_proposal`, `c_header`, `c_block`, `c_commit` with full / light /
  light-all-signatures / trusting verification, `c_valset` with updates
  and proposer priorities, `c_valupd`, `c_params` with `ValidateUpdate`,
  `c_evidence` with duplicate-vote verification, `c_partset`, `c_ed25519`,
  `c_secp256k1`, and `c_prop` for the propagation messages: compact
  block sign bytes, proofs and re-encoding, have / want parts, and
  `c_secp256r1` against cosmos-sdk's account keys, and `c_ics23`:
  ibc-go `MerkleProof` decoding and (non-)membership verification, and
  `c_groth16`: x/zkism's SP1 verifying-key checks and gnark Groth16
  verification, and `c_vblock`: `validateBlock` against a state built from
  consecutive real blocks),
  seeded
  from the ctypes and propagation fixtures; the nightly
  `fuzz-exec` runs them as the `consensus` job (2 h per night). They found
  security.md findings 79-86 and 88-90 (protobuf decoding: stdtime / stdduration,
  unknown groups, varints and keys, repeated fields, oneofs, the
  `Data.hash` scan; the header's chain id), all fixed; the 5 031 inputs
  that differed before the fixes agree, 215 of them pinned in
  `tests/regressions.jsonl`. NMT proof verification has no caller in the
  node (the data root is compared by `pp`).
  *Bounded current-target campaigns (2026-10-29):* clean exact-source runs
  on `56faa0e` and `2319850` completed 200,120 inputs across eleven ops and
  52,417 inputs across the other six, respectively, with zero mismatches
  (the latter had 34,390 Go-accepted inputs). Together these exercise all
  seventeen v0.42.3 ops but remain far below the 10⁸ inputs per op exit
  criterion.
  *Bounded historical-target campaign (2026-10-29):* `4409219` implements
  the same seventeen operations against app v9.0.8 / celestia-core v0.40.9,
  including its SP1 v5 fixtures, and schedules both core versions in the
  nightly consensus job. A clean exact-source run completed 200,059 inputs
  with zero mismatches. Its immutable pre-fix run on `0d289b8` found one
  `c_prop` `WantParts` mismatch family (three occurrences): v0.40.9 accepts
  a missing-part count that the two later v0.42.3 bounds reject. Exact Go
  regressions now preserve that version difference, protobuf encoded-size
  allocation, error order and signed overflow; production propagation is
  unchanged. A final v0.42.3 guard run completed 50,043 inputs over all
  seventeen operations with zero mismatches. These are bounded capability
  checks, not F1.7 qualification: both versions remain far below 10⁸ inputs
  per operation, and the exact-candidate, coverage and three-night gates are
  still open.
  *Fresh current-tree guard (2026-10-29):* both pinned Go oracles were rebuilt
  from tree `b963791a` and each version ran all seventeen operations for
  250,020 inputs. The v0.40.9 oracle accepted 172,059 inputs and v0.42.3
  accepted 172,347; neither campaign found a mismatch. The qualification
  manifests name pre-squash commit `fb5318e`; merged main `3ddeca2` has the
  identical tree. This is one seed per version, averages about 14,700 inputs
  per operation and provides no 10⁸-input or three-night qualification credit.
  *Positive compact-block proof seed (2026-10-29):* a base-seed outcome audit
  found that `c_prop`'s only compact block used unrelated original and parity
  roots, so `Proofs` reached only its incorrect-root error. The propagation
  vector generator now derives both roots from its four deterministic leaf
  hashes, and a reachability test requires a successful four-proof result at
  both app versions. Exact-source pinned v0.40.9 and v0.42.3 campaigns each
  completed 200,069 `c_prop` inputs, of which Go accepted 137,065, with zero
  mismatches. This closes only deterministic positive-seed reachability;
  aggregate acceptance does not establish branch coverage, and the 10⁸-input,
  exact-candidate and three-night gates remain open.
  *Seed-outcome accounting (2026-10-29):* consensus campaigns now emit a
  machine-readable `CONSENSUS_GO_SEED_OUTCOMES` record for the complete
  unmutated Go seed replay before mutation. It counts inputs and oracle errors
  per operation and classifies every returned field as success, error, false,
  panic, skip or data. Initial pinned v0.40.9 and v0.42.3 reports covered all
  seventeen operations with no seed-level oracle errors and confirmed the new
  `c_prop` proof result as data. This distinguishes deterministic seed
  reachability from the aggregate oracle-accept count; it does not establish
  mutation branch coverage or close any volume or nightly gate.
  *Negative part-set seeds (2026-10-29):* `c_partset` now deterministically
  rejects a decodable header with a 31-byte Merkle root, reaches an incomplete
  valid header-only set, keeps a duplicate valid part from being added twice,
  and rejects a structurally valid part whose retained proof no longer
  authenticates its modified bytes. Exact-source pinned v0.40.9 and v0.42.3
  campaigns each completed 200,020 inputs with 136,428 Go accepts and zero
  mismatches. Their seed reports agreed on all 84 inputs, including one header
  error, two incomplete results, one proof error and one duplicate-part result.
  This records negative-seed reachability only; the 10⁸-input, exact-candidate,
  coverage and three-night gates remain open.
  *Invalid ICS-23 proof seeds (2026-10-29):* `c_ics23` now keeps a valid
  membership proof while changing its claimed value, and keeps a valid
  non-membership proof while changing its commitment root. Pinned v0.40.9
  and v0.42.3 campaigns each completed 200,106 inputs with zero mismatches.
  Their seed reports agreed on all 42 inputs, including exactly one rejected
  membership check and one rejected non-membership check. This records
  deterministic verification-rejection reachability only; malformed-proof
  coverage, the 10⁸-input, exact-candidate and three-night gates remain open.
  *Invalid block-transition seeds (2026-10-29):* `c_vblock` now keeps a real
  block decodable while changing the state's chain ID, and keeps a real state
  decodable while moving its block one height ahead. The bounded pinned
  v0.40.9 and v0.42.3 campaigns completed 118,578 and 119,602 inputs,
  respectively, with zero mismatches. Both seed reports agreed on 48 valid
  transitions and the two intended validation errors. This records
  deterministic state/block mismatch reachability only; other validation
  branches and the 10⁸-input, exact-candidate and three-night gates remain
  open.
  *State/header mismatch matrix (2026-10-29):* `c_vblock` now extends its
  first real transition with isolated version, last-block ID, app hash,
  consensus hash, last-results hash, current/next validator hash and future
  wall-clock mismatches. Pinned v0.40.9 and v0.42.3 seed replays agree on all
  58 decodable state/block pairs: 48 valid transitions and ten intended
  validation errors including the earlier chain-ID and height cases. This
  records deterministic comparison-branch reachability only; commit,
  proposer, median-time, evidence and the broader qualification gates remain
  open.
  *Block-time consistency matrix (2026-10-29):* `c_vblock` now extends its
  first successful real transition with two further isolated cases after
  authentic LastCommit and proposer validation: a state whose last block time
  equals the candidate block time, and a header one second later than the
  LastCommit-derived median time. Pinned v0.40.9 and v0.42.3 campaigns each
  completed 100,028 inputs with 70,796 Go accepts and zero mismatches. Their
  seed reports agreed on all 60 decodable pairs: 48 valid transitions and 12
  intended validation errors, including exactly one monotonic-time and one
  median-time rejection. This records deterministic time-check reachability
  and a bounded mutation campaign only; proposer/evidence branches and the
  10⁸-input, exact-candidate, coverage and three-night gates remain open.
  *Proposer membership rejection (2026-10-29):* `c_vblock` now keeps the
  first real transition's state, LastCommit, hashes, time and 20-byte address
  shape while changing only the proposer address to one asserted absent from
  the active validator set. Both pinned cores complete block/state conversion
  and authentic LastCommit verification before returning the exact
  `block.Header.ProposerAddress ... is not a validator` rejection. Pinned
  v0.40.9 and v0.42.3 campaigns each completed 100,029 inputs with 70,746 Go
  accepts and zero mismatches. Their seed reports agreed on all 61 decodable
  pairs: 48 valid transitions and 13 intended validation errors. This records
  deterministic proposer-membership reachability and a bounded mutation
  campaign only; evidence branches and the 10⁸-input, exact-candidate,
  coverage and three-night gates remain open.
  *Initial-height block rules (2026-10-29):* `c_vblock` now pairs the first
  recorded Go block with a height-zero state reconstructed from that block's
  version, hashes, validators, parameters and genesis time. The original
  transition succeeds. Its twin adds one structurally valid absent
  `CommitSig`, updates the header's LastCommit hash and reaches the exact
  `initial block can't have LastCommit signatures` rejection. Pinned v0.40.9
  and v0.42.3 campaigns each completed 100,031 inputs with 70,642 Go accepts
  and zero mismatches. Their seed reports agreed on all 63 decodable pairs:
  49 successful transitions and 14 intended validation errors. This records
  deterministic initial-height reachability and a bounded mutation campaign
  only; other initial-height/evidence branches and the 10⁸-input,
  exact-candidate, coverage and three-night gates remain open.
  *Initial-height genesis time (2026-10-29):* `c_vblock` now twins the
  successful initial transition by changing only the reconstructed state's
  genesis time by one second. The authentic first block and wall clock remain
  byte-identical, and both pinned cores reach the exact genesis-time equality
  rejection after proposer validation. This is reconstructed-state validation
  only; it does not independently replay `InitChain`, and the 10⁸-input,
  exact-candidate, coverage and three-night gates remain open.
  *Evidence byte-limit boundary (2026-10-29):* `c_vblock` now attaches one
  structurally valid frozen duplicate-vote item to a successful real block,
  recomputes the current header's evidence hash and compares otherwise
  identical states whose evidence limits are the encoded evidence-list size
  `S` and `S-1`. The `S` case succeeds and the `S-1` case reaches the exact
  evidence-overflow rejection after the authentic LastCommit, proposer and
  time checks. This is synthetic pure-`validateBlock` boundary coverage: the
  frozen evidence belongs to its fixture chain, and the later evidence-pool
  admissibility check is outside `c_vblock`. Full-block evidence acceptance,
  the 10⁸-input, exact-candidate, coverage and three-night gates remain open.
  *LastCommit authentication path (2026-10-29):* `c_vblock` now twins the
  first successful noninitial real transition by changing one byte of its sole
  commit signature and recomputing the header's LastCommit hash. The state,
  wall clock and all other block bytes stay fixed. The twin remains
  structurally valid, then reaches the exact `wrong signature (#0)` rejection
  while authenticating the previous block's commit. This is deterministic
  single-signature integration coverage only; batch verification and the
  10⁸-input, exact-candidate, coverage and three-night gates remain open.
  *Invalid Groth16 proof seeds (2026-10-29):* each versioned positive SP1
  fixture now has a twin whose proof body changes after its four-byte
  verifier-key hash prefix, while its valid verifying key and public inputs
  remain fixed. The bounded pinned v0.40.9 and v0.42.3
  campaigns completed 29,576 and 29,064 inputs, respectively, with zero
  mismatches. Both seed reports agreed on two successful and two rejected
  proof checks for the executing app version, while the other version's four
  key checks still reject. This records deterministic proof-rejection
  reachability only; other mutations and the 10⁸-input, exact-candidate and
  three-night gates remain open.
  *Invalid propagation seeds (2026-10-29):* `c_prop` now derives an empty
  `HaveParts` and a zero-missing-count `WantParts` from its valid fixtures.
  Pinned v0.40.9 and v0.42.3 campaigns each completed 200,071 inputs with
  zero mismatches. Their seed reports agreed on five successful conversions
  and the two exact semantic conversion errors. This records deterministic
  `from_proto` rejection reachability only; other propagation validation
  branches and the 10⁸-input, exact-candidate and three-night gates remain
  open.
  *Validator-change rejection matrix (2026-10-29):* `c_valset` derives valid
  recorded validator sets into duplicate update, negative and excessive
  individual power, absent removal, total-power overflow and empty-set change
  sets. Pinned v0.40.9 and v0.42.3 seed replays each decode all 1,806 inputs
  and report exactly those six rejections while retaining 1,800 successful
  updates. On every rejection, both oracles and Rust also compare a fingerprint
  of the serialized validator set, total voting power and key-type homogeneity
  before and after the failed update; it remains unchanged. A sensitivity
  regression confirms that changing proposer priority changes the fingerprint
  even though the consensus hash does not. This records rejection-branch
  reachability plus serialized validator state and observed-cache preservation;
  other private fields, validator-update branches and the 10⁸-input,
  exact-candidate and three-night gates remain open.
  *Validator-update conversion rejection (2026-10-29):* `c_valupd` now derives
  one power-zero update without a public key. Both pinned cores allow it through
  `validateValidatorUpdates`' deletion shortcut, then reject it during the
  following `PB2TM.ValidatorUpdates` conversion. Pinned v0.40.9 and v0.42.3
  campaigns each completed 200,109 inputs with 139,232 Go accepts and zero
  mismatches. Their seed reports agreed on 301 inputs, including 151 successful
  validations and exactly one conversion rejection while retaining 300
  successful conversions. This records the conversion-rejection boundary only;
  the 10⁸-input, exact-candidate, coverage and three-night gates remain open.
  *Cross-chain commit replay rejection (2026-10-29):* `c_commit` now twins one
  recorded commit for which full, light, light-all-signatures and both trusting
  verifiers succeed. The twin preserves the validator sets, block ID, height,
  commit bytes and trust level while changing only the supplied chain ID. Both
  pinned cores keep conversion and `ValidateBasic` successful, then reject the
  unchanged signatures in all five verifiers with the exact `wrong signature
  (#0)` result. Pinned v0.40.9 and v0.42.3 campaigns each completed 100,101
  inputs with 69,113 Go accepts and zero mismatches. Their seed reports agreed
  on all 901 inputs with no oracle errors. This records deterministic signature
  domain separation and a bounded mutation campaign only; other commit branches
  and the 10⁸-input, exact-candidate, coverage and three-night gates remain
  open.
  *Cross-chain vote replay rejection (2026-10-29):* `c_vote` now twins one
  recorded vote for which the vote, combined vote-and-extension and extension
  signature verifiers all succeed. The twin preserves the public key and vote
  bytes while changing only the supplied chain ID; all three verifiers then
  reject it. Pinned v0.40.9 and v0.42.3 campaigns each completed 100,061
  inputs with 68,605 Go accepts and zero mismatches. Their seed reports agreed
  on all 1,501 inputs with no oracle errors, including 590 successful vote,
  538 successful combined and 816 successful extension-verifier method
  outcomes. The extension total includes inapplicable early returns for
  prevotes and nil precommits; the derived non-nil precommit twin itself
  reaches and fails all three signature checks. This records deterministic
  vote signature domain separation and a bounded mutation campaign only;
  other vote branches and the 10⁸-input, exact-candidate, coverage and
  three-night gates remain open.
  *Cross-chain proposal replay rejection (2026-10-29):* `c_proposal` now twins
  one recorded proposal whose conversion, basic validation and signature
  verification succeed. The twin preserves the public key and signed proposal
  bytes while changing only the supplied chain ID. Both pinned cores keep
  conversion and basic validation successful, then reject the unchanged
  signature. Pinned v0.40.9 and v0.42.3 campaigns each completed 100,113
  inputs with 68,572 Go accepts and zero mismatches. Their seed reports agreed
  on all 401 inputs with no oracle errors, including 155 successful and 36
  rejected signature checks. This records deterministic proposal signature
  domain separation and a bounded mutation campaign only; other proposal
  branches and the 10⁸-input, exact-candidate, coverage and three-night gates
  remain open.

  *Volume driver (2026-12-16, #1038):* `scripts/fuzz/consensus-cloud.sh`
  runs every `c_*` op in seeded shards per op on cloud VMs, from one exact
  commit, within a 12-hour VM life. Each VM writes a receipt (commit,
  oracle hash, Go and core versions, and inputs, mismatches, crashes,
  timeouts and seeds per shard). `consensus_receipt.py aggregate` qualifies
  only if every op reaches the target with zero mismatches, crashes and
  timeouts, on one clean commit and one core v0.42.8 oracle. The default
  plan is 2 n2-standard-32 VMs with 16 shards per op, about 6.2 hours for
  10⁸ inputs per op. The run on the frozen candidate is open.

- [ ] **F1.8 Replay all real traffic available.** `follow` matched ~20 200
  mainnet heights (14,894,001 → 14,914,200) and ~86 600 Mocha heights.
  Exit, all with every app hash and tx result matching: (a) mainnet's
  whole app-version-9 era, from the v9 activation height to the tip (needs
  a v9 snapshot near activation, or a Go-produced one); (b) Mocha's v9 era
  and its v9 → v10 upgrade at 1,082,620 (carried over from V9); (c) the
  mainnet full node at the tip, release build, for the 12-hour C1.1
  window on the frozen candidate (ADR 0013; was "continuously from M13
  until M14 starts"). Run (a) and (b) in parallel segments joined at
  checkpoints, so that each campaign ends within 12 hours.
  *2026-10-20:* `follow` matched mainnet 15,105,001 → 15,137,961 (32,961
  heights, the last ~11,600 of the v9 era and ~21,300 at v10).
  *2026-11-05:* [live investigation](docs/live-validator-evidence-2026-11-05.md)
  adds dated current-tip, signing and periodic app-hash evidence, not a
  whole-era replay or an every-height/tx-result comparison. Historical
  continuity is not established. The
  [replay inventory](docs/replay-coverage-inventory.md) lists documented
  inclusive ranges, provenance and missing receipts. F1.8 stays open;
  coverage is tracked in
  [#302](https://github.com/celestiaorg/celestia-rs/issues/302), with parity
  receipts in [#298](https://github.com/celestiaorg/celestia-rs/issues/298)
  and the live observation window in [#299](https://github.com/celestiaorg/celestia-rs/issues/299).

- [x] **F1.9 Determinism of the Rust binary.** C1.3 records Linux x86_64
  and macOS aarch64 determinism runs on earlier candidates. The validator's
  `dist` build uses parallel erasure coding, a signature cache and
  background snapshots; qualification needs fresh evidence on its exact
  candidate.
  Exit: `deliver` and `pp` clean on the Mac (or a `macos-14` runner) with
  the `dist` profile; the same seeds give byte-identical results under
  `RAYON_NUM_THREADS=1` and the default, with the signature cache on and
  off, and in `release` vs `dist`; a recorded replay gives the same app
  hashes on x86_64 and aarch64.

  *Fresh Mac candidate evidence (2026-11-12):*
  [candidate 46acbcb](docs/determinism-46acbcb-2026-11-12.md) passed all
  36 release/dist configuration runs on the Mac Mini, with identical traces
  across profiles, square-thread settings and signature-cache settings, plus
  4,220 dist ProcessProposal comparisons with zero consensus mismatches.
  Go/Rust log-only differences remain recorded separately. Exact-candidate
  [run 43138710653](https://github.com/celestiaorg/celestia-rs/actions/runs/43138710653)
  passed on Linux x86_64 and macOS arm64: all six traces matched byte-for-byte
  across platforms and profiles, and also matched both physical Mac profiles.
  Platform receipts and Go oracle provenance are retained with the candidate
  evidence. This closes C1.3/F1.9 for `46acbcb`; other qualification gates and
  future source revisions still require their own evidence.

- [ ] **F1.10 Pin the exact mainnet binaries.** New parity work targets
  v11.0.0 and historical v10.6.0 and v9.0.8 (ADR 0012). Mainnet may ship a
  later v11.x (and v10 or v9 patch releases are possible). Exit: before M14 starts, and before every
  mainnet upgrade the Rust validator will run through, the fuzz oracles,
  devnet fixtures and parity target are re-pinned to the exact tagged
  versions mainnet runs, the Go diff between versions is ported, and
  F1.1–F1.9 rerun on them.
  *Checked 2026-10-19 (mainnet at 15,109,660, upgrade at 15,116,658):*
  mainnet nodes report celestia-app 9.0.8; the newest releases on the Go
  module proxy are celestia-app v10.4.0 and v9.0.8 and celestia-core
  v0.42.3, the versions pinned here. Recheck before the upgrade height
  and before M14.
  *Rechecked 2026-10-20 after the upgrade (mainnet at 15,137,125):*
  public RPCs report celestia-app 10.4.0 (one `10.4.0-mocha`), app
  version 10; no later v10 or v9 release. celestia-core v0.42.4 was
  tagged today: it only adds `rollback --height` / `--force` (multi-height
  rollback with a 100-height depth guard; no consensus change) and no
  celestia-app release uses it yet, so the pin stays v0.42.3. Port the
  command when a celestia-app release picks it up.
  *Retargeted 2026-10-23:* owner requests v10.5.0 for Mainnet and Mocha.
  Read-only `abci_info` reports `10.5.0` on Mainnet (15,221,231) and
  `10.5.0-mocha` on Mocha (1,951,411). The two release tags have identical
  source trees. Active v10 Go modules, devnet builds, CI binary caches and
  CLI parity metadata now pin v10.5.0 / hyperlane-cosmos v1.3.1; core stays
  v0.42.3, as in that release's go.mod. Proposal rollback and blob filtering
  are ported, as are iterative Hyperlane routing and its query gas cap.
  Go-generated regression vectors cover proposal filtering/rollback and
  110 routing result/gas cases. See
  [`docs/adr/0007-app-v10-5.md`](docs/adr/0007-app-v10-5.md).
  Historical v10.4.0 fixture provenance is retained; the soak,
  determinism and saturation gates still require evidence on this target.
  *Retargeted 2026-11-07:* ADR 0010 advances the active differential and
  qualification oracle closure to celestia-app v10.6.0, hyperlane-cosmos v1.3.3,
  celestia-core v0.42.8 and Go 1.26.10. Sampled public RPC endpoints reported
  v10.4.0, v10.5.0 and v10.6.0, which establishes rollout heterogeneity but
  not a uniform network version. The exact tagged source and pinned oracle
  define new qualification. Stored v10.5.0 evidence and its byte-bound live
  devnet generators remain historical. The Rust compatibility strings now
  identify v10.6.0 / v0.42.8 after the
  audited behavior deltas were ported. This identity update does not make
  historical v10.5.0 evidence current or close the exact-candidate campaign,
  replay, determinism, volume or observation-window gates.

  *Read-only recheck (2026-11-12, 05:45 UTC):* the
  [retained live metadata and source comparison](docs/pooled-observation-audit-2026-11-12.md)
  records mainnet `10.6.0` and Mocha `10.6.0-mocha`, app version 10,
  with matching local/reference app hashes at each sampled height. Both
  release tags identify the same upstream commit, so the suffix alone
  requires no additional source port. This does not establish uniform
  rollout, reference executable hashes/build recipes, or completion of
  the remaining exact-candidate gates.

  *Retargeted 2026-12-11:* read-only `abci_info` on two public Mainnet RPCs
  reports celestia-app `11.0.0`, app version 11; `/status` reports
  `0.38.17`, celestia-core v0.42.8's Comet version. [ADR
  0012](docs/adr/0012-app-v11-0.md) makes v11.0.0 (`58be8ae9`, Go 1.26.10,
  core v0.42.8, hyperlane-cosmos v1.3.3; the same module closure as v10.6.0)
  the current oracle and keeps v10.6.0 and v9.0.8 as historical oracles. The
  remaining Go diff (inclusion-proof querier and `TxStatusBatch` request
  bounds) is ported. `fuzzoracle/v11`, the CI binaries and the nightly
  rotation now cover app version 11, including the `v11-upgrade` deliver
  scenario that crosses v10.6.0 to v11.0.0. The API identity is `11.0.0`.
  F1.1 to F1.9 still need a rerun on the frozen candidate against v11.0.0.

- [ ] **F1.11 Known Go nondeterminism decided.** *Policy recorded and
  mainnet reachability checked (`docs/security.md`, open Go items); the
  upstream report is drafted in `docs/upstream/gogoproto-jsonpb-oneof.md`
  and waits for the owner to file it.* Go's `jsonpb` decodes two
  members of one oneof in map order (random), so such a proto3json ICA
  message decodes differently among Go nodes (`docs/security.md`, open).
  Exit: report it upstream, and record the policy in `docs/security.md`
  (Rust's choice is deterministic; on a Go-vs-Go split the Rust validator
  follows whichever side 2/3 commits only if its own execution matches,
  else it halts).

- [x] **F1.12 Independent review.** Fuzzing cannot reach everything (valid
  zk proofs, rare state, code paths no harness constructs). Exit: a
  review, by someone who did not write the port, of the consensus-critical
  Rust code against the Go sources it ports (ante chain, square /
  proposal code, msg handlers of every module, IBC core, the upgrade
  handler), with findings fixed or recorded in `docs/security.md`.
  *Closed (2026-12-11):* under ADR 0011, isolated agents reviewed all 12
  areas of the scope against celestia-app v11.0.0 and its pinned
  dependencies. The [F1.12 ledger](docs/reviews/2026-12-11-f1-12-review.md)
  records the sources, areas and exclusions. The 11 confirmed findings
  (distribution, gov, staking, address, IBC proof verification and chain IDs,
  transfer and packet-forward acks) are fixed with tests and listed in
  `docs/security.md`. Differences that cannot be reached are recorded.
  Later consensus changes need their own review evidence.
  *Partial source review (2026-11-03):* the
  [bounded review ledger](docs/reviews/2026-11-03-source-review.md) records
  selected feegrant, staking and consensus/local-signing inspections by a
  separate agent, including exact source hashes, inspected test sources and
  exclusions. No additional concrete discrepancy was established within those
  scopes. This is partial source review, not completion of F1.12 or additional
  runtime crash qualification.
  *Never-bonded unjail follow-up (2026-11-05):* a controlled differential
  lifecycle constrains staking to one active validator, creates a lower-power
  validator that remains unbonded and has no slashing signing record, drops
  its self-delegation below the minimum so staking jails it, restores the
  missing stake, and executes signed `MsgUnjail`. Exact v10.5.0 and historical
  v9.0.8 probes each completed the four controlled transactions with matching
  transaction results and app hashes, zero consensus or log mismatches, and
  exact committed validator status, jail flag, tokens, self-delegation shares,
  bonded/not-bonded pool balances and signer balance after every transition.
  The post-unjail gate requires the signing record to remain absent, covering
  the source-reviewed optional-signing-info path. These five-block synthetic
  probes do not complete F1.12 or satisfy volume, mainnet-shaped state,
  observation-window or production-readiness gates.
  *Validator-removal reward follow-up (2026-11-05):* a controlled
  differential fixture keeps a second validator outside the active set, sets
  a distinct commission withdraw account, deposits 11utia of rewards and
  fully self-undelegates it. It requires the removal hook to pay the integral
  commission, move both decimal remainders into the community pool, retain the
  integral delegator reward under the upstream user-outstanding record and
  delete every validator-scoped distribution record. Exact module-account
  conservation and a signed recovery transaction prevent a logged-and-ignored
  hook error from passing. This bounded synthetic path does not complete F1.12
  or any volume, mainnet-shaped state, observation-window or readiness gate.
  *Zero-penalty double-sign follow-up (2026-11-05):* a controlled differential
  fixture installs the governance-reachable zero double-sign slash fraction,
  injects fresh duplicate-vote evidence for a positive-power bonded validator
  and requires the evidence to persist while the validator is jailed and
  tombstoned. Exact state gates require zero burned stake, unchanged validator
  tokens and shares, the expected bonded-to-unbonding pool transfer, no
  distribution slash record or period increment, and a subsequent signed
  recovery commit. The paired v10.5.0 and historical v9.0.8 synthetic probes
  do not test Comet evidence-pool admission and do not complete F1.12, volume,
  mainnet-shaped state, observation-window or production-readiness gates.
  *Unbonded last-share redelegation follow-up (2026-11-05):* a controlled
  differential fixture creates an out-of-set validator whose self-delegation
  owns every share, then redelegates the full amount to the bonded validator.
  Both supported oracle lines remove the source tentatively and credit the
  destination before the source reread returns `validator does not exist`.
  Exact raw-key, pool, fee, sequence and recovery gates require the failed
  message's staking, distribution, queue and index writes to roll back. This
  bounded synthetic path does not complete F1.3, F1.12, volume, mainnet-shaped
  state, observation-window or production-readiness gates.

### Carried over from completed milestones

Not consensus-relevant unless noted; tracked so nothing is lost.

- [x] ProcessProposal blob-tx cache (S2; behavior-neutral, performance):
  bounded successful-CheckTx memoization for exact wire bytes/app version;
  [design and bounded cache-on/off evidence](docs/blob-tx-cache.md).
- [ ] Validator-local fibre promise cache (M11; query surface only).
  *Go build info in `GetNodeInfo` done 2026-10-20:* the node's version,
  commit, build profile and toolchain, checked over gRPC by
  `conformance/devnet/rpc-cli.sh` (now in the nightly `devnet-interop`
  matrix), which also covers the fix that gives `start`'s RPC-backed app
  gRPC services their RPC client.
- [x] State-sync snapshots of a v9 chain produced by Rust (V9; Go peers
  restoring from a Rust snapshot at app version 9). *Done 2026-10-20:*
  `APP_V9=1 conformance/devnet/statesync-rust.sh` (nightly
  `devnet-interop`): on a v9.0.8 chain the Rust node restores Go's
  snapshot, snapshots the restored state and a Go v9.0.8 node whose only
  peer is the Rust node restores it. `APP_V9=1
  conformance/devnet/statesync-traffic.sh`: Go v9.0.8 restores a snapshot
  from `celestia-rs start`'s background snapshotter, then hits the same
  inter-block-cache panic as with Go's own snapshot (the Go bug in that
  script's header; Go v10.4.0 behaves the same).
- [ ] Following Mocha from genesis over HTTPS (V9; part of F1.8 (b)).

## M14 — Mainnet validator (small-stake canary)

Was to start when M13 and C1 had passed; more than canary stake waits for F1.

*Status (2026-10-20):* bonded early, on 2026-10-19, before C1 passed.
Validator `celestia-rs`
(`celestiavaloper16v6qxgj2w996jt49tngf9fkvxw6j7u0uh6d9ec`), 1 TIA
self-bond (the smallest in the active set, 98 of 100 slots bonded),
signing from height 15,104,013. It signed to 15,115,857 without being
jailed. Then a power outage cut the Mac's network (the Mac itself stayed
up) from 2026-10-20 ~03:08 to 06:18 UTC, before the v10 upgrade. Both
nodes then caught up through consensus gossip, barely faster than the
chain, and both validators were jailed around 11:05 UTC; they were
restarted and unjailed by hand. Since then the watchdog (operator guide
§8) restarts a node that falls behind and unjails its validator.
Every C1 item still has to pass on the commit the canary
runs.
Runbook: `docs/operator-guide.md` §12
(real TIA above the 100th bonded validator's stake, a separate home and
consensus key, route B bootstrap, the same binary through the v9 → v10
upgrade). Local `priv_validator_key.json` signing with the double-sign
guard is accepted (owner, 2026-10-16); remote signers stay out of scope.
