# Fuzzing coverage of the consensus code (F1.3)

A [2026-11-03 branch-instrumented profile](fuzz-coverage-2026-11-03.md)
records a complete bounded run on exact candidate `5a22054`. The historical
line and message tables below remain separately dated baselines.

*Fresh run 2026-10-21 on `033bc74` (the later `dcdb5b9` changes only this
evidence text).* Reproduce with

    DEVNET_BIN=$PWD/target/devnet-bin crates/fuzz-diff/coverage.sh <out> 150
    target/release/fuzz-diff coverage > rec.tsv
    crates/fuzz-diff/coverage-table.py <out> rec.tsv

`coverage.sh` builds `fuzz-diff` with `cargo llvm-cov` (in `target/cov`)
and runs, at both app versions: `deliver` on every devnet scenario (150
generated blocks, `DELIVER_IBC`, `WIRE`, `SWEEP`, `RECHECK`, `HL` where it
applies), again with `DELIVER_GOVPASS` and `DELIVER_SIM`, `exec` in its
four modes, `pp`, four `DELIVER_UPGRADE` seeds of the v9 → v10 upgrade and
the recorded upgrade. The current scenario set produced 179 scheduled
runs. Five `exec` starts initially collided with an ephemeral local port;
all five were rerun with ports below the ephemeral range and matched Go.
Every executed differential completed with zero mismatches. The merged
profile, per-run logs and regenerated message table are retained under
`target/coverage-033bc74-go126-net/` in the evidence workspace.

Branch coverage needs llvm-cov's `-Z coverage-options=branch` (nightly
only); the figures below are line coverage on stable.

The differential coverage driver now supports an opt-in branch run:

```sh
# Install cargo-llvm-cov 0.9.1 and llvm-tools for the selected nightly first.
COVERAGE_BRANCH=1 COVERAGE_TOOLCHAIN=nightly-2026-11-02 \
  DEVNET_BIN=$PWD/target/devnet-bin \
  crates/fuzz-diff/coverage.sh target/coverage-branches-new 150
```

The output directory must be new; reruns cannot overwrite or mix older
inventories with a different mode. The default remains stable line/region
coverage. Branch mode requires an explicit toolchain, stops if instrumentation
setup fails, and fails if LLVM reports no measured handwritten branch arms.
Every mode retains `rustc.txt`, `cargo-llvm-cov.txt`, the exported build
environment, source status and raw `llvm.json`, alongside the existing logs,
LCOV and summary. Record pinned Go binary checksums/build receipts and use
the exact-candidate qualification wrapper when collecting qualifying evidence.

`branches.json` keeps LLVM's per-file summary counters and an inventory of
exported regions with uncovered true/false arms, source coordinates and
`review: pending`. LLVM can export regions from uninstantiated functions
and multiple instantiations which it does not count the same way in its
summary. The report retains both denominators separately and preserves each
raw region; it does not deduplicate by location or derive LLVM summary
coverage from the inventory. Inline tests remain included by LLVM. These
counters describe LLVM-instrumented branch arms, not every semantic path.

This enables measurement; it does not close F1.3. The linked 2026-11-03
profile supplies a fresh full differential measurement for its exact candidate;
per-handler/per-error accounting and reasons for uncovered arms remain open. The bounded SDK unit probe used to validate the export
format is not a full differential campaign or production qualification.

The full per-message table below remains the original 2026-10-19 baseline.
Its nested `go_ok` / `nested_ok` counts for **proposal payloads** reflect
successful submission, not execution. They must not establish handler
coverage. The harness now excludes those payloads from transaction
success counts and reports `GOV_EXECUTED` only after Go's
`proposal_passed` event; `fuzz-diff coverage` adds the corresponding
`proposal_executed` column for recorded traffic. Regenerate both inputs
before comparing the new `coverage-table.py` output with this baseline.
The regenerated 2026-10-21 table has 267 entries, 28 message types never
executed successfully, and 274 passed-proposal payload executions across
17 types. It is retained with the merged profile; the remaining types are
not yet all covered, so F1.3 remains open.

After this profile, the governance driver gained a valid
`MsgSetSendEnabled` case that leaves `utia` enabled and a circuit
authorization for an unused message URL. Targeted 150-block v10 and v9
runs executed the bank handler three times each and the circuit handler
one and two times, respectively, with zero mismatches. The next full
profile should therefore remove both from the never-successful list.

## Line coverage by scope

| scope | lines | line cover | branches | branch cover |
|---|---:|---:|---:|---:|
| tier-3 modules (x/*) | 30803 | 76.8% | 0 | 0.0% |
| x-ante | 3090 | 82.8% | 0 | 0.0% |
| txdecode | 2264 | 80.4% | 0 | 0.0% |
| app (incl. Prepare/ProcessProposal) | 5215 | 47.2% | 0 | 0.0% |
| app/src/proposal.rs | 632 | 89.4% | 0 | 0.0% |
| square + shares | 2888 | 49.0% | 0 | 0.0% |
| multistore + iavl + kvstore | 3058 | 44.4% | 0 | 0.0% |
| sdk | 1613 | 80.5% | 0 | 0.0% |

Least-covered handler files (x/*, >= 80 lines):
- `tier-3-app-modules/x/hyperlane/src/testing.rs`: 0% of 81 lines
- `tier-3-app-modules/x/ibc/src/export.rs`: 0% of 187 lines
- `tier-3-app-modules/x/distribution/src/genesis.rs`: 16% of 193 lines
- `tier-3-app-modules/x/zkism/src/lib.rs`: 35% of 137 lines
- `tier-3-app-modules/x/ibc/src/gojson.rs`: 36% of 113 lines
- `tier-3-app-modules/x/packetforward/src/memo.rs`: 44% of 252 lines
- `tier-3-app-modules/x/hyperlane/src/genesis.rs`: 48% of 80 lines
- `tier-3-app-modules/x/staking/src/slash.rs`: 49% of 182 lines
- `tier-3-app-modules/x/authz/src/authorization.rs`: 50% of 426 lines
- `tier-3-app-modules/x/staking/src/genesis.rs`: 52% of 155 lines
- `tier-3-app-modules/x/icahost/src/lib.rs`: 55% of 162 lines
- `tier-3-app-modules/x/gov/src/lib.rs`: 55% of 159 lines
- `tier-3-app-modules/x/ibc/src/router.rs`: 57% of 81 lines
- `tier-3-app-modules/x/circuit/src/lib.rs`: 57% of 197 lines
- `tier-3-app-modules/x/evidence/src/lib.rs`: 58% of 188 lines
- `tier-3-app-modules/x/hyperlane/src/ism.rs`: 63% of 765 lines
- `tier-3-app-modules/x/ibc/src/client.rs`: 63% of 747 lines
- `tier-3-app-modules/x/ante/src/pubkey.rs`: 65% of 155 lines
- `tier-3-app-modules/x/valaddr/src/lib.rs`: 65% of 237 lines
- `tier-3-app-modules/x/ibc/src/upgrade.rs`: 65% of 1136 lines
- `tier-3-app-modules/x/ibc/src/commitment.rs`: 66% of 253 lines
- `tier-3-app-modules/x/icahost/src/host.rs`: 68% of 852 lines
- `tier-3-app-modules/x/packetforward/src/middleware.rs`: 68% of 537 lines
- `tier-3-app-modules/x/gov/src/abci.rs`: 68% of 130 lines
- `tier-3-app-modules/x/capability/src/lib.rs`: 69% of 342 lines

The node-side crates (`ctypes`, `p2p`, `nodestore`, `mempool`,
`propagation`, `evidence`, `celestia-core-proto`) read 0% here: `deliver`
drives the app over ABCI only. They are covered by the F1.7 consensus
differential (`c_*` ops, which run in-process and are not instrumented in
this run) and by the devnet interop suites.

Several low files are not on the block-execution path: `genesis.rs` /
`export.rs` (InitChain import and `export`), `x/hyperlane/src/testing.rs`
and the gRPC query server. On the execution path the gaps worth closing
next are `x/zkism/src/lib.rs` (35%: state-transition proofs other than the
two fixtures), `x/packetforward/src/memo.rs` (44%: memo shapes),
`x/authz/src/authorization.rs` (50%: authorization kinds other than
generic / send), `x/staking/src/slash.rs` (49%: double-sign slashing of
redelegations and unbondings), `x/circuit` (57%) and `x/evidence` (58%).

## Messages

Per `sdk.Msg` type URL (`>`: nested in `MsgExec` or a proposal): txs of
the generated blocks Go executed (`delivered`), of which with code 0, how
many Go's `CheckTx` rejected, the error codes Go returned, and the
recorded scenario txs (replayed by `deliver`) with code 0 / another code.
For nested authority messages the `delivered` / code columns are those of
the submitting tx; whether the proposal's messages then ran is counted per
proposal (`GOV proposal_passed`), not per type.

The historical table below and `CODE` records attribute transaction failures
to the first message, including ante failures and failures in later messages.
They do not establish per-handler error coverage. New delivery outputs include
`ERROR_ACCOUNTING sdk-message-index-v1`, `HANDLER_ERROR` and
`UNATTRIBUTED_ERROR`. The handler counter uses only the outer SDK
`failed to execute message; message index: N: ` prefix and indexes the decoded
top-level transaction messages. An inner authz error cannot change that index.
This identifies the top-level handler returning the error, not the failing
nested handler or a governance message executed later.

`coverage-table.py` keeps the first-message transaction column separate from
SDK-indexed handler errors and reports how many delivery outputs have the new
accounting. Older outputs are explicitly unmeasured. Unattributed failures
include ante errors, decoding failures, recovered panics and unrecognized log
forms; they must not all be labeled ante failures. These counters do not close
F1.3: error reachability, uncovered branches and panic paths still need evidence.

| message | delivered | Go code 0 | CheckTx rejected | Go errors (codespace/code: txs) | recorded ok / fail | recorded nested ok / fail |
|---|---:|---:|---:|---|---|---|
| `/celestia.blob.v1.MsgPayForBlobs` | 834 | 802 | 3129 | sdk/11: 22, sdk/13: 10 | 45 / 0 | 0 / 0 |
| `/celestia.blob.v1.MsgUpdateBlobParams` | 12 | 0 | 48 | sdk/4: 9 | 0 / 0 | 22 / 4 |
| `/celestia.fibre.v1.MsgDepositToEscrow` | 172 | 72 | 231 | sdk/10: 27, sdk/11: 51, sdk/5: 21 | 5 / 0 | 0 / 0 |
| `/celestia.fibre.v1.MsgPayForFibre` | 0 | 0 | 185 |  | 4 / 0 | 0 / 0 |
| `/celestia.fibre.v1.MsgPaymentPromiseTimeout` | 11 | 0 | 74 | channel/18: 1, sdk/18: 6, sdk/6: 1 | 2 / 2 | 0 / 0 |
| `/celestia.fibre.v1.MsgRequestWithdrawal` | 47 | 3 | 96 | sdk/10: 14, sdk/38: 22, sdk/5: 3, undefined/111222: 2 | 3 / 1 | 0 / 0 |
| `/celestia.fibre.v1.MsgUpdateFibreParams` | 0 | 0 | 10 |  | 0 / 0 | 1 / 1 |
| `/celestia.forwarding.v1.MsgForward` | 70 | 0 | 152 | channel/16: 1, forwarding/3: 16, sdk/9: 1, undefined/1: 45 | 5 / 8 | 0 / 0 |
| `/celestia.minfee.v1.MsgUpdateMinfeeParams` | 9 | 0 | 69 | sdk/4: 8 | 0 / 0 | 0 / 0 |
| `/celestia.signal.v1.MsgSignalVersion` | 232 | 158 | 323 | host/2: 1, sdk/11: 53, signal/2: 11, staking/3: 7, undefined/1: 1 | 4 / 0 | 0 / 0 |
| `/celestia.signal.v1.MsgTryUpgrade` | 265 | 180 | 347 | sdk/11: 68, signal/2: 14 | 4 / 1 | 0 / 0 |
| `/celestia.valaddr.v1.MsgSetFibreProviderInfo` | 11 | 0 | 168 | valaddr/1: 7, valaddr/2: 2 | 2 / 1 | 0 / 0 |
| `/celestia.zkism.v1.MsgCreateInterchainSecurityModule` | 22 | 2 | 93 | zkism/3: 4, zkism/7: 9, zkism/9: 5 | 2 / 0 | 0 / 0 |
| `/celestia.zkism.v1.MsgSubmitMessages` | 31 | 0 | 137 | sdk/18: 15, sdk/29: 3, zkism/10: 7, zkism/5: 4 | 2 / 4 | 0 / 0 |
| `/celestia.zkism.v1.MsgUpdateInterchainSecurityModule` | 34 | 0 | 153 | sdk/18: 11, sdk/29: 1, zkism/5: 5, zkism/7: 9 | 2 / 6 | 0 / 0 |
| `/cosmos.auth.v1beta1.MsgUpdateParams` | 11 | 0 | 65 | sdk/11: 1, undefined/1: 8 | 0 / 0 | 0 / 0 |
| `/cosmos.authz.v1beta1.MsgExec` | 763 | 0 | 2350 | authz/2: 548, authz/9: 5, channel/16: 1, channel/18: 20, channel/35: 1, channel/5: 1, client/12: 1, commitment/2: 9, connection/11: 8, connection/9: 2, distribution/7: 1, gov/13: 1, gov/18: 1, gov/9: 1, host/2: 30, ibc/14: 19, ibc/5: 7, interchainaccounts/6: 1, ism/2: 1, sdk/11: 1, sdk/18: 6, sdk/35: 9, sdk/9: 1, slashing/5: 1, undefined/1: 77, zkism/5: 2, zkism/7: 2 | 15 / 9 | 0 / 0 |
| `/cosmos.authz.v1beta1.MsgGrant` | 356 | 49 | 611 | authz/3: 18, authz/4: 1, authz/7: 1, channel/35: 1, gov/3: 3, gov/9: 1, sdk/11: 21, sdk/29: 39, sdk/7: 7, undefined/1: 1, undefined/111222: 3 | 22 / 1 | 0 / 0 |
| `/cosmos.authz.v1beta1.MsgPruneExpiredGrants` | 7 | 4 | 83 | distribution/7: 2, gov/3: 1 | 2 / 0 | 0 / 0 |
| `/cosmos.authz.v1beta1.MsgRevoke` | 92 | 0 | 450 | authz/2: 46, authz/7: 1, ibc/14: 1, sdk/18: 11, sdk/7: 10 | 2 / 4 | 0 / 0 |
| `/cosmos.bank.v1beta1.Input` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/cosmos.bank.v1beta1.MsgMultiSend` | 63 | 3 | 374 | bank/3: 4, bank/4: 5, bank/9: 5, sdk/10: 6, sdk/4: 19, sdk/7: 5, undefined/111222: 2 | 6 / 0 | 0 / 0 |
| `/cosmos.bank.v1beta1.MsgSend` | 482 | 203 | 1353 | gov/23: 1, gov/3: 1, gov/9: 1, host/2: 2, sdk/10: 32, sdk/11: 145, sdk/4: 7, sdk/5: 21, sdk/7: 23, slashing/5: 1, staking/3: 1, undefined/1: 1, undefined/111222: 3, zkism/5: 1 | 57 / 7 | 9 / 10 |
| `/cosmos.bank.v1beta1.MsgSetSendEnabled` | 16 | 0 | 46 | gov/13: 15 | 0 / 0 | 2 / 0 |
| `/cosmos.bank.v1beta1.MsgUpdateParams` | 10 | 0 | 69 | gov/13: 6 | 0 / 0 | 0 / 0 |
| `/cosmos.circuit.v1.MsgAuthorizeCircuitBreaker` | 21 | 0 | 66 | sdk/4: 16 | 0 / 0 | 0 / 0 |
| `/cosmos.circuit.v1.MsgResetCircuitBreaker` | 15 | 1 | 51 | undefined/1: 12, zkism/5: 1 | 0 / 0 | 1 / 0 |
| `/cosmos.circuit.v1.MsgTripCircuitBreaker` | 5 | 1 | 77 | sdk/4: 3 | 0 / 0 | 0 / 0 |
| `/cosmos.consensus.v1.MsgUpdateParams` | 7 | 0 | 38 | gov/13: 5 | 0 / 0 | 3 / 0 |
| `/cosmos.crisis.v1beta1.MsgUpdateParams` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/cosmos.crisis.v1beta1.MsgVerifyInvariant` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/cosmos.distribution.v1beta1.MsgCommunityPoolSpend` | 10 | 0 | 39 | gov/13: 8, ibc/14: 1 | 0 / 0 | 0 / 0 |
| `/cosmos.distribution.v1beta1.MsgDepositValidatorRewardsPool` | 19 | 3 | 51 | sdk/10: 3, sdk/11: 10, staking/3: 1, undefined/111222: 2 | 0 / 0 | 0 / 0 |
| `/cosmos.distribution.v1beta1.MsgFundCommunityPool` | 166 | 53 | 488 | channel/18: 2, gov/7: 1, gov/9: 2, sdk/10: 10, sdk/11: 73, sdk/5: 1, sdk/7: 1, undefined/1: 1, undefined/111222: 2 | 3 / 0 | 0 / 0 |
| `/cosmos.distribution.v1beta1.MsgSetWithdrawAddress` | 124 | 53 | 540 | client/13: 1, sdk/11: 12, sdk/18: 3, sdk/38: 1, sdk/4: 14, sdk/7: 12 | 3 / 2 | 0 / 0 |
| `/cosmos.distribution.v1beta1.MsgUpdateParams` | 10 | 0 | 62 | gov/13: 8 | 0 / 0 | 0 / 0 |
| `/cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward` | 237 | 59 | 680 | distribution/5: 20, gov/3: 1, gov/9: 1, ibc/14: 1, sdk/10: 1, sdk/11: 95, sdk/7: 19, staking/3: 3, undefined/1: 1 | 17 / 0 | 0 / 0 |
| `/cosmos.distribution.v1beta1.MsgWithdrawValidatorCommission` | 64 | 4 | 467 | distribution/7: 43, sdk/18: 1, staking/19: 1 | 4 / 0 | 0 / 0 |
| `/cosmos.evidence.v1beta1.MsgSubmitEvidence` | 4 | 0 | 40 | commitment/2: 1, evidence/3: 3 | 0 / 0 | 0 / 0 |
| `/cosmos.feegrant.v1beta1.MsgGrantAllowance` | 144 | 68 | 429 | channel/18: 1, gov/3: 1, gov/7: 2, ism/2: 1, sdk/10: 8, sdk/11: 3, sdk/18: 27, sdk/7: 3, sdk/9: 1, undefined/1: 10, undefined/111222: 5 | 15 / 2 | 0 / 0 |
| `/cosmos.feegrant.v1beta1.MsgPruneAllowances` | 21 | 15 | 124 | ibc/2: 1, sdk/11: 3, staking/3: 1 | 2 / 0 | 0 / 0 |
| `/cosmos.feegrant.v1beta1.MsgRevokeAllowance` | 80 | 0 | 398 | ibc/1: 2, sdk/35: 3, sdk/38: 45, sdk/7: 1, sdk/9: 1, undefined/1: 5 | 4 / 0 | 0 / 0 |
| `/cosmos.gov.v1.MsgCancelProposal` | 49 | 0 | 236 | gov/18: 13, gov/20: 1, gov/21: 2, undefined/1: 27 | 2 / 2 | 0 / 0 |
| `/cosmos.gov.v1.MsgDeposit` | 1406 | 102 | 354 | commitment/2: 1, gov/16: 40, gov/3: 1048, host/2: 1, sdk/10: 9, undefined/1: 185, undefined/111222: 4, zkism/5: 1 | 2 / 2 | 0 / 0 |
| `/cosmos.gov.v1.MsgExecLegacyContent` | 8 | 0 | 61 | gov/13: 7 | 0 / 0 | 0 / 2 |
| `/cosmos.gov.v1.MsgSubmitProposal` | 491 | 125 | 1089 | channel/13: 1, channel/18: 1, client/12: 1, connection/11: 1, gov/10: 2, gov/12: 29, gov/13: 14, gov/16: 4, gov/23: 3, gov/5: 8, gov/7: 1, gov/9: 40, sdk/10: 9, sdk/11: 172, sdk/18: 20, staking/3: 1, undefined/1: 13, undefined/111222: 4, zkism/9: 1 | 52 / 9 | 0 / 1 |
| `/cosmos.gov.v1.MsgUpdateParams` | 4 | 0 | 16 | gov/13: 4 | 0 / 0 | 2 / 0 |
| `/cosmos.gov.v1.MsgVote` | 15096 | 1843 | 1316 | channel/18: 1, gov/3: 13128, gov/7: 26, host/2: 1, ibc/6: 1, sdk/11: 53, sdk/6: 1, undefined/1: 1, valaddr/1: 1 | 46 / 2 | 2 / 0 |
| `/cosmos.gov.v1.MsgVoteWeighted` | 65 | 1 | 266 | gov/3: 22, gov/7: 26, sdk/18: 2 | 4 / 2 | 0 / 0 |
| `/cosmos.gov.v1beta1.MsgDeposit` | 37 | 0 | 222 | gov/3: 10, sdk/10: 6, undefined/1: 10 | 0 / 0 | 0 / 0 |
| `/cosmos.gov.v1beta1.MsgSubmitProposal` | 64 | 0 | 246 | gov/23: 2, gov/5: 10, gov/9: 35, sdk/10: 3, sdk/18: 2, undefined/111222: 3 | 0 / 4 | 0 / 0 |
| `/cosmos.gov.v1beta1.MsgVote` | 62 | 4 | 266 | gov/3: 40, gov/7: 8, host/2: 1, ibc/14: 1 | 0 / 0 | 0 / 0 |
| `/cosmos.gov.v1beta1.MsgVoteWeighted` | 52 | 1 | 223 | gov/3: 22, gov/7: 21, host/2: 1, sdk/18: 1 | 0 / 0 | 0 / 0 |
| `/cosmos.mint.v1beta1.MsgUpdateParams` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/cosmos.slashing.v1beta1.MsgUnjail` | 66 | 0 | 457 | channel/18: 1, connection/11: 1, host/2: 1, slashing/4: 3, slashing/5: 3, staking/3: 41 | 1 / 4 | 0 / 0 |
| `/cosmos.slashing.v1beta1.MsgUpdateParams` | 6 | 0 | 35 | gov/13: 4 | 0 / 0 | 0 / 0 |
| `/cosmos.staking.v1beta1.MsgBeginRedelegate` | 155 | 17 | 453 | commitment/2: 2, sdk/11: 48, sdk/18: 15, sdk/7: 11, staking/19: 15, staking/29: 21, staking/3: 2, undefined/1: 3 | 5 / 1 | 0 / 0 |
| `/cosmos.staking.v1beta1.MsgCancelUnbondingDelegation` | 102 | 0 | 439 | channel/18: 1, channel/35: 1, host/2: 1, ibc/14: 2, sdk/18: 21, sdk/7: 10, staking/3: 4, staking/7: 8, undefined/1: 40 | 4 / 0 | 0 / 0 |
| `/cosmos.staking.v1beta1.MsgCreateValidator` | 156 | 40 | 397 | client/7: 1, commitment/2: 1, ibc/8: 1, sdk/11: 3, sdk/18: 11, sdk/7: 1, staking/10: 1, staking/11: 1, staking/14: 1, staking/39: 1, staking/4: 57, staking/5: 9, undefined/1: 2, undefined/111222: 11, zkism/7: 1 | 6 / 0 | 0 / 0 |
| `/cosmos.staking.v1beta1.MsgDelegate` | 6440 | 1346 | 1461 | channel/35: 1, channel/5: 1, commitment/2: 1, host/2: 1, ibc/14: 1, sdk/11: 4947, sdk/18: 31, sdk/4: 1, sdk/5: 39, sdk/7: 15, sdk/8: 1, staking/3: 5, undefined/1: 1, zkism/7: 1 | 20 / 0 | 4 / 0 |
| `/cosmos.staking.v1beta1.MsgEditValidator` | 60 | 1 | 221 | sdk/18: 14, staking/3: 36 | 10 / 2 | 2 / 0 |
| `/cosmos.staking.v1beta1.MsgUndelegate` | 275 | 62 | 549 | authz/2: 1, ibc/14: 1, sdk/10: 3, sdk/11: 94, sdk/18: 11, sdk/7: 9, staking/19: 44, staking/29: 1, staking/3: 6, undefined/1: 2, undefined/111222: 1 | 9 / 1 | 0 / 0 |
| `/cosmos.staking.v1beta1.MsgUpdateParams` | 4 | 0 | 31 | gov/13: 3, ibc/14: 1 | 0 / 0 | 1 / 0 |
| `/cosmos.upgrade.v1beta1.MsgCancelUpgrade` | 0 | 0 | 79 |  | 0 / 0 | 1 / 0 |
| `/cosmos.upgrade.v1beta1.MsgSoftwareUpgrade` | 0 | 0 | 64 |  | 0 / 0 | 13 / 0 |
| `/cosmos.vesting.v1beta1.MsgCreatePeriodicVestingAccount` | 65 | 0 | 216 | ibc/14: 1, sdk/18: 52 | 0 / 2 | 0 / 0 |
| `/cosmos.vesting.v1beta1.MsgCreatePermanentLockedAccount` | 54 | 0 | 223 | sdk/18: 45 | 0 / 2 | 0 / 0 |
| `/cosmos.vesting.v1beta1.MsgCreateVestingAccount` | 91 | 20 | 294 | authz/2: 1, gov/3: 1, sdk/10: 7, sdk/11: 2, sdk/18: 32, sdk/4: 1, sdk/7: 9, undefined/111222: 2 | 5 / 2 | 0 / 0 |
| `/hyperlane.core.interchain_security.v1.MsgAnnounceValidator` | 18 | 1 | 132 | connection/11: 1, ism/3: 7, ism/4: 7 | 0 / 0 | 0 / 0 |
| `/hyperlane.core.interchain_security.v1.MsgCreateMerkleRootMultisigIsm` | 13 | 3 | 115 | ism/2: 7, sdk/10: 1, sdk/6: 1 | 0 / 0 | 0 / 0 |
| `/hyperlane.core.interchain_security.v1.MsgCreateMessageIdMultisigIsm` | 27 | 3 | 130 | authz/7: 1, ism/2: 12, sdk/11: 5 | 0 / 0 | 0 / 0 |
| `/hyperlane.core.interchain_security.v1.MsgCreateNoopIsm` | 84 | 44 | 397 | sdk/11: 35, sdk/18: 2, sdk/6: 1 | 4 / 0 | 0 / 0 |
| `/hyperlane.core.interchain_security.v1.MsgCreateRoutingIsm` | 30 | 18 | 206 | host/2: 1, ism/7: 4, sdk/11: 1, sdk/18: 1 | 0 / 0 | 0 / 0 |
| `/hyperlane.core.interchain_security.v1.MsgRemoveRoutingIsmDomain` | 23 | 14 | 140 | host/2: 1, ism/6: 3, ism/7: 1, ism/9: 3 | 0 / 0 | 0 / 0 |
| `/hyperlane.core.interchain_security.v1.MsgSetRoutingIsmDomain` | 34 | 11 | 144 | ism/6: 6, ism/7: 14, sdk/11: 1 | 0 / 0 | 0 / 0 |
| `/hyperlane.core.interchain_security.v1.MsgUpdateRoutingIsmOwner` | 39 | 18 | 150 | channel/5: 1, ibc/14: 1, ism/10: 9, ism/6: 3, ism/7: 4 | 0 / 0 | 0 / 0 |
| `/hyperlane.core.post_dispatch.v1.MsgClaim` | 190 | 40 | 428 | commitment/2: 1, sdk/11: 7, undefined/1: 135 | 2 / 0 | 0 / 0 |
| `/hyperlane.core.post_dispatch.v1.MsgCreateIgp` | 64 | 31 | 323 | gov/3: 1, ibc/2: 1, sdk/11: 18, sdk/18: 1, undefined/1: 6 | 4 / 0 | 0 / 0 |
| `/hyperlane.core.post_dispatch.v1.MsgCreateMerkleTreeHook` | 40 | 23 | 115 | post_dispatch/1: 9, sdk/11: 5, undefined/1: 2 | 4 / 0 | 0 / 0 |
| `/hyperlane.core.post_dispatch.v1.MsgCreateNoopHook` | 22 | 18 | 90 | sdk/11: 1 | 4 / 0 | 0 / 0 |
| `/hyperlane.core.post_dispatch.v1.MsgPayForGas` | 74 | 58 | 91 | sdk/11: 2, undefined/1: 8, undefined/111222: 3 | 0 / 0 | 0 / 0 |
| `/hyperlane.core.post_dispatch.v1.MsgSetDestinationGasConfig` | 71 | 42 | 322 | sdk/11: 2, undefined/1: 23 | 4 / 0 | 0 / 0 |
| `/hyperlane.core.post_dispatch.v1.MsgSetIgpOwner` | 56 | 26 | 223 | post_dispatch/5: 11, undefined/1: 16 | 0 / 0 | 0 / 0 |
| `/hyperlane.core.v1.MsgCreateMailbox` | 50 | 29 | 231 | distribution/7: 1, sdk/11: 1, undefined/1: 12 | 6 / 2 | 0 / 0 |
| `/hyperlane.core.v1.MsgProcessMessage` | 165 | 88 | 175 | undefined/1: 75 | 2 / 4 | 0 / 0 |
| `/hyperlane.core.v1.MsgSetMailbox` | 93 | 33 | 360 | sdk/11: 5, undefined/1: 49 | 4 / 2 | 0 / 0 |
| `/hyperlane.warp.v1.MsgCreateCollateralToken` | 35 | 22 | 137 | host/2: 1, sdk/18: 1, undefined/1: 6 | 6 / 0 | 0 / 0 |
| `/hyperlane.warp.v1.MsgCreateNativeSyntheticToken` | 6 | 0 | 31 | undefined/1: 4 | 0 / 0 | 0 / 0 |
| `/hyperlane.warp.v1.MsgCreateSyntheticToken` | 69 | 58 | 113 | undefined/1: 10 | 0 / 0 | 0 / 0 |
| `/hyperlane.warp.v1.MsgEnrollRemoteRouter` | 143 | 102 | 286 | sdk/11: 3, undefined/1: 28 | 6 / 0 | 0 / 0 |
| `/hyperlane.warp.v1.MsgRemoteTransfer` | 151 | 100 | 104 | gov/13: 1, gov/7: 1, sdk/11: 5, sdk/5: 18, undefined/1: 21 | 2 / 0 | 0 / 0 |
| `/hyperlane.warp.v1.MsgSetToken` | 28 | 9 | 111 | undefined/1: 18 | 0 / 0 | 0 / 0 |
| `/hyperlane.warp.v1.MsgUnrollRemoteRouter` | 41 | 0 | 119 | undefined/1: 37 | 0 / 0 | 0 / 0 |
| `/ibc.applications.fee.v1.MsgPayPacketFee` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/ibc.applications.fee.v1.MsgPayPacketFeeAsync` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/ibc.applications.fee.v1.MsgRegisterCounterpartyPayee` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/ibc.applications.fee.v1.MsgRegisterPayee` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/ibc.applications.fee.v1.PacketFee` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/ibc.applications.interchain_accounts.controller.v1.MsgRegisterInterchainAccount` | 17 | 0 | 85 | host/2: 3, sdk/6: 12 | 0 / 0 | 0 / 0 |
| `/ibc.applications.interchain_accounts.controller.v1.MsgSendTx` | 13 | 0 | 78 | host/2: 5, interchainaccounts/6: 3, sdk/6: 3 | 0 / 0 | 0 / 0 |
| `/ibc.applications.interchain_accounts.controller.v1.MsgUpdateParams` | 9 | 0 | 102 | sdk/6: 8 | 0 / 0 | 0 / 0 |
| `/ibc.applications.interchain_accounts.host.v1.MsgModuleQuerySafe` | 13 | 0 | 72 | ibc/14: 1, ibc/8: 9 | 1 / 2 | 0 / 0 |
| `/ibc.applications.interchain_accounts.host.v1.MsgUpdateParams` | 13 | 0 | 64 | ibc/2: 12 | 0 / 0 | 0 / 0 |
| `/ibc.applications.transfer.v1.MsgTransfer` | 365 | 271 | 392 | channel/13: 2, channel/3: 16, channel/40: 13, channel/5: 7, client/29: 1, distribution/7: 1, gov/7: 1, host/2: 8, ibc/6: 6, sdk/10: 1, sdk/11: 22, sdk/35: 1, sdk/5: 1 | 16 / 1 | 0 / 0 |
| `/ibc.applications.transfer.v1.MsgUpdateParams` | 19 | 0 | 52 | ibc/2: 16 | 0 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgAcknowledgement` | 145 | 117 | 205 | capability/7: 6, channel/13: 9, channel/16: 3, commitment/2: 6, host/2: 2 | 14 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelCloseConfirm` | 89 | 74 | 81 | capability/7: 2, channel/18: 5, ibc/9: 1 | 1 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelCloseInit` | 16 | 0 | 78 | capability/7: 4, channel/18: 4, host/2: 1, ibc/8: 3 | 0 / 1 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelOpenAck` | 205 | 140 | 184 | capability/7: 1, channel/18: 2, channel/5: 2, host/2: 4 | 5 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelOpenConfirm` | 84 | 47 | 95 | capability/7: 2, channel/18: 4, commitment/2: 2, host/2: 6, sdk/18: 1 | 3 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelOpenInit` | 204 | 155 | 167 | channel/5: 3, channel/6: 1, channel/7: 1, host/2: 2, sdk/11: 40, sdk/32: 1 | 5 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelOpenTry` | 69 | 47 | 96 | channel/18: 2, channel/5: 2, host/2: 3 | 3 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelUpgradeAck` | 16 | 0 | 89 | channel/18: 3, channel/6: 2, commitment/2: 3, host/2: 4 | 0 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelUpgradeCancel` | 22 | 14 | 70 | channel/18: 4, channel/3: 1, host/2: 3 | 1 / 0 | 1 / 0 |
| `/ibc.core.channel.v1.MsgChannelUpgradeConfirm` | 95 | 79 | 109 | channel/18: 4, channel/5: 2, host/2: 4 | 2 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelUpgradeInit` | 16 | 0 | 89 | channel/15: 2, channel/18: 5, channel/6: 2, host/2: 4 | 0 / 0 | 2 / 0 |
| `/ibc.core.channel.v1.MsgChannelUpgradeOpen` | 33 | 21 | 88 | channel/18: 6, commitment/2: 3, host/2: 3 | 1 / 1 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelUpgradeTimeout` | 23 | 16 | 85 | channel/5: 1, commitment/2: 2, host/2: 3 | 1 / 1 | 0 / 0 |
| `/ibc.core.channel.v1.MsgChannelUpgradeTry` | 131 | 118 | 114 | channel/18: 3, channel/28: 1, channel/29: 1, host/2: 3 | 5 / 3 | 0 / 0 |
| `/ibc.core.channel.v1.MsgPruneAcknowledgements` | 9 | 0 | 75 | channel/18: 3, channel/41: 1, host/2: 4 | 0 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgRecvPacket` | 1945 | 866 | 2167 | capability/7: 8, channel/13: 14, channel/40: 1, commitment/2: 5, host/2: 9 | 72 / 8 | 0 / 0 |
| `/ibc.core.channel.v1.MsgTimeout` | 96 | 46 | 182 | capability/7: 1, channel/13: 2, commitment/2: 4, host/2: 6, ibc/1: 1 | 7 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgTimeoutOnClose` | 91 | 74 | 100 | channel/13: 2, commitment/2: 2, host/2: 2, ibc/1: 1 | 1 / 0 | 0 / 0 |
| `/ibc.core.channel.v1.MsgUpdateParams` | 16 | 0 | 76 | channel/35: 8, ibc/2: 3 | 0 / 0 | 0 / 0 |
| `/ibc.core.client.v1.MsgCreateClient` | 290 | 162 | 351 | client/29: 2, ibc/14: 9, sdk/11: 113, sdk/7: 1 | 11 / 0 | 0 / 0 |
| `/ibc.core.client.v1.MsgIBCSoftwareUpgrade` | 0 | 0 | 78 |  | 0 / 1 | 2 / 0 |
| `/ibc.core.client.v1.MsgRecoverClient` | 14 | 0 | 69 | host/2: 12 | 0 / 0 | 1 / 0 |
| `/ibc.core.client.v1.MsgSubmitMisbehaviour` | 18 | 12 | 74 | ibc/14: 4 | 0 / 0 | 0 / 0 |
| `/ibc.core.client.v1.MsgUpdateClient` | 2180 | 1457 | 1829 | 06-solomachine/2: 1, channel/13: 51, channel/39: 24, channel/40: 313, channel/5: 68, client/12: 5, client/4: 3, client/7: 17, commitment/2: 52, connection/11: 1, connection/6: 32, host/2: 4, ibc/14: 17, interchainaccounts/10: 11, sdk/11: 30, undefined/1: 28, undefined/111222: 49 | 159 / 10 | 0 / 0 |
| `/ibc.core.client.v1.MsgUpdateParams` | 16 | 0 | 74 | ibc/2: 14, undefined/1: 1 | 0 / 0 | 0 / 0 |
| `/ibc.core.client.v1.MsgUpgradeClient` | 45 | 30 | 113 | ibc/14: 12 | 0 / 0 | 0 / 0 |
| `/ibc.core.connection.v1.MsgConnectionOpenAck` | 109 | 52 | 195 | connection/11: 3, connection/3: 1, connection/6: 9, host/2: 2, ibc/9: 1, sdk/18: 1 | 6 / 0 | 0 / 0 |
| `/ibc.core.connection.v1.MsgConnectionOpenConfirm` | 13 | 0 | 87 | commitment/2: 3, connection/11: 6, connection/6: 2 | 3 / 0 | 0 / 0 |
| `/ibc.core.connection.v1.MsgConnectionOpenInit` | 95 | 54 | 178 | client/29: 2, client/4: 1, connection/7: 8, connection/9: 1, host/2: 2, sdk/11: 25, undefined/1: 1 | 6 / 0 | 0 / 0 |
| `/ibc.core.connection.v1.MsgConnectionOpenTry` | 10 | 0 | 90 | channel/5: 1, connection/11: 3, host/2: 3, ibc/9: 2 | 3 / 0 | 0 / 0 |
| `/ibc.core.connection.v1.MsgUpdateParams` | 9 | 0 | 67 | ibc/2: 6 | 0 / 0 | 0 / 0 |
| `/ibc.lightclients.wasm.v1.MsgMigrateContract` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/ibc.lightclients.wasm.v1.MsgRemoveChecksum` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `/ibc.lightclients.wasm.v1.MsgStoreCode` | 0 | 0 | 0 |  | 0 / 0 | 0 / 0 |
| `<undecodable>` | 0 | 0 | 14340 |  | 0 / 0 | 0 / 0 |
| `>/celestia.blob.v1.MsgPayForBlobs` | 0 | 0 | 133 |  | 0 / 0 | 0 / 0 |
| `>/celestia.blob.v1.MsgUpdateBlobParams` | 84 | 20 | 205 |  | 0 / 0 | 0 / 0 |
| `>/celestia.fibre.v1.MsgDepositToEscrow` | 0 | 0 | 61 |  | 0 / 0 | 0 / 0 |
| `>/celestia.fibre.v1.MsgPayForFibre` | 0 | 0 | 35 |  | 0 / 0 | 0 / 0 |
| `>/celestia.fibre.v1.MsgPaymentPromiseTimeout` | 0 | 0 | 21 |  | 0 / 0 | 0 / 0 |
| `>/celestia.fibre.v1.MsgRequestWithdrawal` | 0 | 0 | 17 |  | 0 / 0 | 0 / 0 |
| `>/celestia.fibre.v1.MsgUpdateFibreParams` | 10 | 2 | 24 |  | 0 / 0 | 0 / 0 |
| `>/celestia.forwarding.v1.MsgForward` | 22 | 0 | 25 |  | 0 / 0 | 0 / 0 |
| `>/celestia.minfee.v1.MsgUpdateMinfeeParams` | 3 | 0 | 14 |  | 0 / 0 | 0 / 0 |
| `>/celestia.signal.v1.MsgSignalVersion` | 6 | 0 | 10 |  | 0 / 0 | 0 / 0 |
| `>/celestia.signal.v1.MsgTryUpgrade` | 25 | 0 | 15 |  | 0 / 0 | 0 / 0 |
| `>/celestia.valaddr.v1.MsgSetFibreProviderInfo` | 1 | 0 | 12 |  | 0 / 0 | 0 / 0 |
| `>/celestia.zkism.v1.MsgCreateInterchainSecurityModule` | 4 | 0 | 10 |  | 0 / 0 | 0 / 0 |
| `>/celestia.zkism.v1.MsgSubmitMessages` | 2 | 0 | 7 |  | 0 / 0 | 0 / 0 |
| `>/celestia.zkism.v1.MsgUpdateInterchainSecurityModule` | 12 | 0 | 17 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.auth.v1beta1.MsgUpdateParams` | 13 | 1 | 13 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.authz.v1beta1.MsgExec` | 0 | 0 | 54 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.authz.v1beta1.MsgGrant` | 24 | 0 | 63 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.authz.v1beta1.MsgPruneExpiredGrants` | 6 | 0 | 9 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.authz.v1beta1.MsgRevoke` | 16 | 0 | 53 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.bank.v1beta1.MsgMultiSend` | 22 | 0 | 48 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.bank.v1beta1.MsgSend` | 88 | 0 | 228 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.bank.v1beta1.MsgSetSendEnabled` | 14 | 7 | 33 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.bank.v1beta1.MsgUpdateParams` | 2 | 2 | 19 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.circuit.v1.MsgAuthorizeCircuitBreaker` | 14 | 1 | 13 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.circuit.v1.MsgResetCircuitBreaker` | 4 | 0 | 16 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.circuit.v1.MsgTripCircuitBreaker` | 4 | 0 | 16 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.consensus.v1.MsgUpdateParams` | 71 | 15 | 157 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.distribution.v1beta1.MsgCommunityPoolSpend` | 6 | 1 | 18 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.distribution.v1beta1.MsgDepositValidatorRewardsPool` | 4 | 0 | 11 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.distribution.v1beta1.MsgFundCommunityPool` | 29 | 0 | 69 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.distribution.v1beta1.MsgSetWithdrawAddress` | 20 | 0 | 75 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.distribution.v1beta1.MsgUpdateParams` | 4 | 0 | 8 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.distribution.v1beta1.MsgWithdrawDelegatorReward` | 41 | 1 | 87 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.distribution.v1beta1.MsgWithdrawValidatorCommission` | 22 | 0 | 57 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.evidence.v1beta1.MsgSubmitEvidence` | 3 | 1 | 14 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.feegrant.v1beta1.MsgGrantAllowance` | 16 | 0 | 60 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.feegrant.v1beta1.MsgPruneAllowances` | 3 | 0 | 7 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.feegrant.v1beta1.MsgRevokeAllowance` | 20 | 0 | 38 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1.MsgCancelProposal` | 11 | 0 | 38 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1.MsgDeposit` | 19 | 0 | 55 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1.MsgExecLegacyContent` | 63 | 0 | 147 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1.MsgSubmitProposal` | 33 | 0 | 216 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1.MsgUpdateParams` | 8 | 1 | 14 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1.MsgVote` | 49 | 0 | 141 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1.MsgVoteWeighted` | 22 | 0 | 44 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1beta1.MsgDeposit` | 9 | 0 | 40 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1beta1.MsgSubmitProposal` | 8 | 0 | 34 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1beta1.MsgVote` | 2 | 0 | 37 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.gov.v1beta1.MsgVoteWeighted` | 16 | 0 | 17 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.slashing.v1beta1.MsgUnjail` | 13 | 0 | 62 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.slashing.v1beta1.MsgUpdateParams` | 2 | 0 | 10 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.staking.v1beta1.MsgBeginRedelegate` | 30 | 0 | 59 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.staking.v1beta1.MsgCancelUnbondingDelegation` | 19 | 0 | 63 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.staking.v1beta1.MsgCreateValidator` | 13 | 0 | 62 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.staking.v1beta1.MsgDelegate` | 47 | 0 | 148 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.staking.v1beta1.MsgEditValidator` | 19 | 0 | 50 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.staking.v1beta1.MsgUndelegate` | 30 | 1 | 93 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.staking.v1beta1.MsgUpdateParams` | 53 | 23 | 168 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.upgrade.v1beta1.MsgCancelUpgrade` | 5 | 0 | 9 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.upgrade.v1beta1.MsgSoftwareUpgrade` | 14 | 4 | 52 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.vesting.v1beta1.MsgCreatePeriodicVestingAccount` | 12 | 2 | 32 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.vesting.v1beta1.MsgCreatePermanentLockedAccount` | 21 | 0 | 43 |  | 0 / 0 | 0 / 0 |
| `>/cosmos.vesting.v1beta1.MsgCreateVestingAccount` | 13 | 0 | 45 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.interchain_security.v1.MsgAnnounceValidator` | 13 | 0 | 22 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.interchain_security.v1.MsgCreateMerkleRootMultisigIsm` | 8 | 1 | 16 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.interchain_security.v1.MsgCreateMessageIdMultisigIsm` | 27 | 2 | 23 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.interchain_security.v1.MsgCreateNoopIsm` | 19 | 3 | 28 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.interchain_security.v1.MsgCreateRoutingIsm` | 12 | 0 | 29 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.interchain_security.v1.MsgRemoveRoutingIsmDomain` | 6 | 0 | 16 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.interchain_security.v1.MsgSetRoutingIsmDomain` | 6 | 0 | 12 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.interchain_security.v1.MsgUpdateRoutingIsmOwner` | 6 | 1 | 21 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.post_dispatch.v1.MsgClaim` | 13 | 0 | 34 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.post_dispatch.v1.MsgCreateIgp` | 4 | 0 | 28 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.post_dispatch.v1.MsgCreateMerkleTreeHook` | 7 | 0 | 26 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.post_dispatch.v1.MsgCreateNoopHook` | 7 | 0 | 25 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.post_dispatch.v1.MsgPayForGas` | 6 | 4 | 10 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.post_dispatch.v1.MsgSetDestinationGasConfig` | 7 | 0 | 21 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.post_dispatch.v1.MsgSetIgpOwner` | 3 | 0 | 13 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.v1.MsgCreateMailbox` | 6 | 0 | 22 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.v1.MsgProcessMessage` | 8 | 0 | 32 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.core.v1.MsgSetMailbox` | 7 | 0 | 24 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.warp.v1.MsgCreateCollateralToken` | 33 | 1 | 23 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.warp.v1.MsgCreateNativeSyntheticToken` | 61 | 36 | 28 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.warp.v1.MsgCreateSyntheticToken` | 4 | 0 | 8 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.warp.v1.MsgEnrollRemoteRouter` | 11 | 0 | 15 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.warp.v1.MsgRemoteTransfer` | 3 | 0 | 11 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.warp.v1.MsgSetToken` | 7 | 0 | 18 |  | 0 / 0 | 0 / 0 |
| `>/hyperlane.warp.v1.MsgUnrollRemoteRouter` | 5 | 0 | 16 |  | 0 / 0 | 0 / 0 |
| `>/ibc.applications.interchain_accounts.controller.v1.MsgRegisterInterchainAccount` | 2 | 0 | 13 |  | 0 / 0 | 0 / 0 |
| `>/ibc.applications.interchain_accounts.controller.v1.MsgSendTx` | 2 | 0 | 22 |  | 0 / 0 | 0 / 0 |
| `>/ibc.applications.interchain_accounts.controller.v1.MsgUpdateParams` | 2 | 0 | 10 |  | 0 / 0 | 0 / 0 |
| `>/ibc.applications.interchain_accounts.host.v1.MsgModuleQuerySafe` | 2 | 0 | 15 |  | 0 / 0 | 0 / 0 |
| `>/ibc.applications.interchain_accounts.host.v1.MsgUpdateParams` | 4 | 0 | 9 |  | 0 / 0 | 0 / 0 |
| `>/ibc.applications.transfer.v1.MsgTransfer` | 12 | 0 | 44 |  | 0 / 0 | 0 / 0 |
| `>/ibc.applications.transfer.v1.MsgUpdateParams` | 4 | 2 | 10 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgAcknowledgement` | 6 | 0 | 22 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelCloseConfirm` | 6 | 0 | 16 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelCloseInit` | 4 | 0 | 17 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelOpenAck` | 4 | 0 | 19 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelOpenConfirm` | 4 | 0 | 11 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelOpenInit` | 3 | 0 | 6 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelOpenTry` | 4 | 0 | 19 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelUpgradeAck` | 8 | 0 | 17 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelUpgradeCancel` | 2 | 0 | 24 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelUpgradeConfirm` | 4 | 0 | 11 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelUpgradeInit` | 1 | 0 | 22 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelUpgradeOpen` | 4 | 0 | 10 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelUpgradeTimeout` | 7 | 0 | 11 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgChannelUpgradeTry` | 4 | 1 | 20 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgPruneAcknowledgements` | 10 | 0 | 15 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgRecvPacket` | 14 | 0 | 51 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgTimeout` | 7 | 0 | 20 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgTimeoutOnClose` | 4 | 0 | 17 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.channel.v1.MsgUpdateParams` | 5 | 0 | 16 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.client.v1.MsgCreateClient` | 4 | 0 | 19 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.client.v1.MsgIBCSoftwareUpgrade` | 12 | 3 | 15 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.client.v1.MsgRecoverClient` | 0 | 0 | 16 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.client.v1.MsgSubmitMisbehaviour` | 7 | 0 | 11 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.client.v1.MsgUpdateClient` | 22 | 0 | 65 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.client.v1.MsgUpdateParams` | 3 | 0 | 12 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.client.v1.MsgUpgradeClient` | 6 | 0 | 8 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.connection.v1.MsgConnectionOpenAck` | 3 | 0 | 18 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.connection.v1.MsgConnectionOpenConfirm` | 5 | 0 | 23 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.connection.v1.MsgConnectionOpenInit` | 3 | 0 | 18 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.connection.v1.MsgConnectionOpenTry` | 6 | 0 | 22 |  | 0 / 0 | 0 / 0 |
| `>/ibc.core.connection.v1.MsgUpdateParams` | 7 | 0 | 17 |  | 0 / 0 | 0 / 0 |

267 entries; 30 message types never executed successfully
(neither at top level nor nested):
- `/celestia.minfee.v1.MsgUpdateMinfeeParams`
- `/cosmos.bank.v1beta1.Input`
- `/cosmos.crisis.v1beta1.MsgUpdateParams`
- `/cosmos.crisis.v1beta1.MsgVerifyInvariant`
- `/cosmos.distribution.v1beta1.MsgUpdateParams`
- `/cosmos.gov.v1.MsgExecLegacyContent`
- `/cosmos.gov.v1beta1.MsgDeposit`
- `/cosmos.gov.v1beta1.MsgSubmitProposal`
- `/cosmos.mint.v1beta1.MsgUpdateParams`
- `/cosmos.slashing.v1beta1.MsgUpdateParams`
- `/cosmos.vesting.v1beta1.MsgCreatePermanentLockedAccount`
- `/hyperlane.warp.v1.MsgUnrollRemoteRouter`
- `/ibc.applications.fee.v1.MsgPayPacketFee`
- `/ibc.applications.fee.v1.MsgPayPacketFeeAsync`
- `/ibc.applications.fee.v1.MsgRegisterCounterpartyPayee`
- `/ibc.applications.fee.v1.MsgRegisterPayee`
- `/ibc.applications.fee.v1.PacketFee`
- `/ibc.applications.interchain_accounts.controller.v1.MsgRegisterInterchainAccount`
- `/ibc.applications.interchain_accounts.controller.v1.MsgSendTx`
- `/ibc.applications.interchain_accounts.controller.v1.MsgUpdateParams`
- `/ibc.applications.interchain_accounts.host.v1.MsgUpdateParams`
- `/ibc.core.channel.v1.MsgChannelCloseInit`
- `/ibc.core.channel.v1.MsgChannelUpgradeAck`
- `/ibc.core.channel.v1.MsgPruneAcknowledgements`
- `/ibc.core.channel.v1.MsgUpdateParams`
- `/ibc.core.client.v1.MsgUpdateParams`
- `/ibc.core.connection.v1.MsgUpdateParams`
- `/ibc.lightclients.wasm.v1.MsgMigrateContract`
- `/ibc.lightclients.wasm.v1.MsgRemoveChecksum`
- `/ibc.lightclients.wasm.v1.MsgStoreCode`

### Types never executed successfully, by reason

* **Not wired into celestia-app** (registered for decoding only; Go
  rejects every such tx): `ibc.applications.fee.v1.*` (no fee middleware),
  `ibc.applications.interchain_accounts.controller.v1.*` (host only),
  `ibc.lightclients.wasm.v1.*` (no 08-wasm), `cosmos.crisis.v1beta1.*`,
  `cosmos.mint.v1beta1.MsgUpdateParams` (celestia's own mint), and the
  non-`Msg` entries `cosmos.bank.v1beta1.Input` and
  `ibc.applications.fee.v1.PacketFee`.
* **Authority messages**, executed only by a passed proposal: the
  `MsgUpdateParams` of minfee, distribution, slashing, ICA host, IBC
  client / connection / channel. `ab21011` makes GOVPASS propose each one
  with the current parameters every 4 blocks (25 proposals pass in 150
  blocks of `gov`, clean against Go at both versions). Per-type
  attribution is now implemented by `GOV_EXECUTED` / `proposal_executed`;
  this baseline predates it and needs a full rerun.
* **Disabled in Celestia's Go code** (every such tx fails in Go at both
  app versions, so no harness can execute it successfully):
  `cosmos.vesting.v1beta1.MsgCreatePermanentLockedAccount` (and
  `MsgCreatePeriodicVestingAccount`): celestiaorg/cosmos-sdk v0.52.8 and
  v0.52.12 return `ErrInvalidRequest` ("... accounts are not supported",
  sdk/18) from `x/auth/vesting/msg_server.go`.
  `cosmos.gov.v1beta1.MsgSubmitProposal` and
  `cosmos.gov.v1.MsgExecLegacyContent`: celestia-app v9.0.8 and v10.4.0
  call `SetLegacyRouter(govv1beta1.NewRouter())` with no routes, so the
  submission fails `ErrNoProposalHandlerExists` (gov/9) for any content.
  The legacy `MsgDeposit` handler remains reachable on v1 proposals.
  GOVPASS runs requesting that type now pair v1 and v1beta1 deposits against
  the same active proposals, and the pinned v9.0.8 and v10.5.0 40-block regressions require
  at least one successful legacy deposit. They completed 13 and 11
  successful legacy deposits respectively with zero consensus mismatches.
  The table above predates that change and still needs a full regeneration.
* **Production-disabled IBC paths:** `MsgChannelCloseInit` cannot succeed
  through either route registered by celestia-app. Both the transfer and ICA
  host callbacks unconditionally reject a local close; counterparty-initiated
  `MsgChannelCloseConfirm` remains reachable. With
  `DELIVER_IBC_CLOSE_INIT_FAILURE_REQUIRE`, the mock requires the exact
  transfer callback rejection on an open channel, then reuses and closes that
  channel through the counterparty path to prove the failed callback left it
  usable.
  `DELIVER_GOV_REQUIRE=/ibc.core.client.v1.MsgRecoverClient` waits for an
  exactly attributed misbehaviour event on the mock's second Tendermint
  client, then passes a recovery proposal using the compatible, newer active
  main client. The requirement receives credit only when the proposal payload
  executes, the matching block-scope recovery event is observed, and the
  recovered subject accepts a subsequent signed client update.
* **Harness gaps** (reachable on mainnet, to add):
  Successful `MsgChannelUpgradeAck` is not a
  reachable handler path in celestia-app: it enables the ICA host but not
  the controller, and the host rejects controller-side init / ack. A code-0
  Ack with a failure response and error receipt does not establish a
  successful handshake. The mock now supplies valid Ack proofs after Try and
  requires the decoded code-0 FAILURE response plus the matching ICA host
  callback error event, exercising that abort and error-receipt path without
  granting handshake-success credit. It also
  executes `MsgPruneAcknowledgements`
  after a completed host-channel upgrade; pinned v9 and v10 300-block
  regressions reached five and six successful executions with zero
  mismatches. With `DELIVER_IBC_CONNECTION_CONFIRM`, a separate
  counterparty-initiated connection supplies signed IAVL proofs for successful
  `MsgConnectionOpenTry` and `MsgConnectionOpenConfirm`. The flow is opt-in, so
  established fixed-seed IBC schedules remain unchanged when it is disabled.
  The table above predates these changes and needs regeneration.
  `hyperlane.warp.v1.MsgUnrollRemoteRouter` now mostly targets a router
  enrolled on a token the signer owns (first Go success in a local
  `hyperlane` run, seed 4243, after this report).

## cargo-fuzz targets outside the differential fuzzer (2026-12-08)

The differential fuzzer above compares transaction execution with Go. The
cargo-fuzz targets in `fuzz/` cover untrusted input that it does not
reach: peer messages, proofs, client requests and files. On 2026-12-08
the number of targets went from 10 to 39 (the list, the inputs and
the assertions of each target are in `docs/security.md`, "Crash-only
fuzzing"; the measured runs are in its "Runs (2026-12-08)" table).

A low figure in the table does not always mean a shallow target. Several
files hold stateless checks and store-bound handlers together; the
targets reach the stateless part only. Example: `x/hyperlane/src/ism.rs`
is at 30%, and every function of its signature and metadata checks is at
100%; the other 70% are the keeper's handlers.

How the numbers below were measured: each target ran for 15 to 40 minutes
on one core with the checked-in seeds (`--sanitizer none`, the nightly
flags). The corpus of that run then went through
`cargo +nightly fuzz coverage --sanitizer none`, and `llvm-cov report`
gave the line coverage of the files that the target is for. The figures
are for one corpus of one run: they show which code a target reaches, not
how well the code is tested. Targets that run work on other threads
(`propagation_reactor`, `consensus_reactor`, `privval_signer`) give
slightly different figures from run to run.

| target | files (under `crates/`) | lines | line cover |
|---|---|---:|---:|
| `leopard` | `leopard/src/{lib,kernel}.rs` | 614 | 94.6% |
| `gojson` | `gojson/src/lib.rs` | 527 | 98.5% |
| `nmt` | `nmt/src/*.rs` | 768 | 86.7% |
| `iavl_proofs` | `ics23-proofs/src/lib.rs` | 222 | 83.8% |
| `iavl_proofs` | `iavl/src/{lib,mutate}.rs` | 1 155 | 63.9% |
| `snapshot_restore` | `snapshots/src/lib.rs` | 904 | 35.8% |
| `blob_tx` | `x/blob/src/lib.rs`, `txdecode/src/wrappers.rs`, `square/src/commitment.rs` | 771 | 62.5% |
| `ibc_proof` | `x/ibc/src/commitment.rs`, `ics23` 0.12 (`api`, `verify`, `ops`, `host_functions`) | 900 | 81.9% |
| `ibc_msgs` | `x/ibc/src/gojson.rs`, `x/ibc/src/lightclients/light.rs`, `x/packetforward/src/memo.rs` | 1 145 | 80.7% |
| `ibc_msgs` | `x/ibc/src/msgs.rs`, `x/ibc/src/lightclients/tendermint.rs`, `x/transfer/src/relay.rs`, `x/icahost/src/host.rs` | 4 250 | 15.7% |
| `ibc_solomachine` | `x/ibc/src/lightclients/solomachine.rs` | 350 | 92.6% |
| `hyperlane_zk` | `x/hyperlane/src/{ism,util}.rs`, `x/zkism/src/{groth16,msgs}.rs` | 1 702 | 48.9% |
| `evidence` | `ctypes/src/evidence.rs`, `evidence/src/verify.rs` | 620 | 85.6% |
| `evidence_pool` | `evidence/src/{pool,reactor}.rs` | 595 | 67.4% |
| `light_verify` | `light/src/{client,detector,verifier,store,provider}.rs`, `ctypes/src/{light,validation}.rs` | 1 824 | 74.8% |
| `blocksync_peers` | `blocksync/src/{pool,reactor,msgs}.rs` | 1 593 | 54.4% |
| `propagation_parts` | `propagation/src/{erasure,gf8,types}.rs` | 862 | 44.2% |
| `propagation_reactor` | `propagation/src/*.rs` | 2 390 | 75.3% |
| `consensus_votes` | `consensus/src/{vote_set,height_vote_set}.rs` | 548 | 62.0% |
| `consensus_peers` | `consensus/src/{state,vote_set,height_vote_set,types}.rs` | 2 460 | 62.9% |
| `consensus_recovery` | `consensus/src/{state,wal}.rs` | 2 310 | 57.4% |
| `consensus_reactor` | `consensus/src/{reactor,peer_state}.rs` | 1 033 | 85.0% |
| `privval_signer` | `privval/src/remote.rs` | 478 | 85.8% |
| `mempool_cat` | `mempool/src/cat/*.rs` | 2 107 | 63.6% |
| `statesync_queue` | `statesync/src/{chunks,snapshots}.rs` | 426 | 67.6% |
| `pex_addrbook` | `p2p/src/pex/{addrbook,gotime}.rs` | 768 | 73.7% |
| `rest_gateway` | `api-server/src/rest.rs` | 387 | 87.9% |
| `rest_gateway` | `grpc-query/src/*.rs` | 5 086 | 50.4% |
| `fibre_inputs` | `fibre-server/src/{tlsid,codec}.rs` | 803 | 79.6% |
| `share_proof_queries` | `app/src/inclusion_proof.rs` | 640 | 47.2% |
| `bridge_proofs` | `app/src/inclusion_proof.rs` | 640 | 52.7% |
| `fibre_upload` | `fibre-server/src/{service,server,verify}.rs` | 1 132 | 65.9% |
| `fibre_upload` | `fibre-server/src/store.rs`, `fibre-server/src/store/*.rs` | 1 000 | 46.4% |

What the coverage runs changed. The first runs showed 0% to 2% for four
files that take peer or relayer input and had only decode-level targets.
A target was then written for each:

| file | lines | before | after | target |
|---|---:|---:|---:|---|
| `propagation/src/reactor.rs` | 1 310 | 0.0% | 71.8% | `propagation_reactor` |
| `consensus/src/reactor.rs` | 700 | 0.0% | 80.6% | `consensus_reactor` |
| `consensus/src/peer_state.rs` | 333 | 0.0% | 94.3% | `consensus_reactor` |
| `evidence/src/pool.rs` | 393 | 0.0% | 73.8% | `evidence_pool` |
| `x/ibc/src/lightclients/solomachine.rs` | 350 | 2.0% | 92.6% | `ibc_solomachine` |

Code with untrusted input that these targets do not reach, with the
reason:

- `statesync/src/{syncer,reactor,stateprovider}.rs` (991 lines, 0%). The
  syncer runs chunk fetchers on threads with sleeps of 100 ms and real
  timeouts, so one run takes more than 100 ms; a target needs a clock
  that the harness can move. The reactor only passes messages to the
  syncer or the app.
- `p2p/src/pex/reactor.rs` (437 lines, 2.5%) and the reactors'
  `stop_peer_for_error` paths need a running switch. `pex_addrbook`
  follows the `PexAddrs` path by hand.
- `consensus/src/gossip.rs`, `consensus/src/service.rs` (239 lines) and
  the consensus thread that joins reactor and state machine: the two
  halves have targets (`consensus_reactor`, `consensus_peers`), the join
  has none.
- `blocksync/src/reactor.rs` (786 lines, 33%): `blocksync_peers` reaches
  the code that takes peer input (`receive_bytes` 82%, `respond_to_peer`
  72%, `try_sync_one` 61%). Not reached: `run_sync` and `sync_loop`, the
  timed loop that calls them, the switch adapter, and
  `blocksync/src/lookahead.rs` (15%).
- `mempool_cat`: the time limits of the pool and of the seen-transaction
  tracker read the system clock, which the target does not move. (The
  request timeouts use the runtime's clock; the target moves that one
  since #952, which took the line cover from 60.0% to 63.6%.)
- `fibre-server/src/transport.rs` (423 lines, 9%): `fibre_upload` calls
  the upload and download handlers of a real server, not its gRPC and
  TLS transport. The store's maintenance code (pruning by time) is not
  reached either, because the target's clock does not move.
- Stateful message handlers (`x/ibc/src/{channel,connection,upgrade}.rs`,
  `x/warp`, `x/hyperlane/src/{core,post_dispatch}.rs`, ...): the
  differential fuzzer above executes them against Go; the cargo-fuzz
  targets stop at stateless validation.
- `snapshots/src/lib.rs` at 36%: the rest is snapshot creation, which
  takes no untrusted input.
- gRPC framing is tonic's; `rest_gateway` and `rpc_request` start after
  it.
- The erasure codec of block propagation for large blocks
  (`propagation/src/erasure.rs` uses `reed-solomon-simd` above 256
  shards, that is from 129 original parts): `propagation_parts` reaches
  it since #965, with proposals of 129 to 200 parts (`erasure.rs` 60.9%
  to 76.2%; in `reed-solomon-simd` the AVX2 engine 96% and the decoder
  82%). Not reached: its SSSE3 and non-SIMD engines, which need a CPU
  without AVX2. `propagation_reactor` makes at most three parts.
  `leopard` is for this repository's own codec, not this one.
- `nmt` (8-byte namespaces) has no user in the node. The node's 29-byte
  NMT code is in `app::inclusion_proof` and `square`
  (`share_proof_queries`, `bridge_proofs`, `square`).

Longest run. All 39 targets ran for 170 minutes each on 2026-12-08 with
no failure (`docs/security.md`, "Run of all targets"). After that time
`rest_gateway` still found much new code (17% of its edges in the second
half of its executions), and six more targets found 3% to 8%. Seven
targets were flat.

Nightly cost and long runs. Until 2026-12-08 each target was one job of
the `cargo-fuzz` matrix in `.github/workflows/nightly.yml`: 600 s of
fuzzing plus the build, 14 to 16 minutes for each job, so about 590
runner-minutes for each night with 39 targets. The repository has a
limited number of runner minutes, so the nightly job is now a smoke run
of every target: one build of all targets, then 60 s for each target
(`scripts/fuzz/run-all.sh`; 16 minutes in total on a 4-core machine with
a warm dependency cache). It keeps the targets building and replays the
seeds and the kept corpus each night. It does not explore much: the
table of the 170-minute run in `docs/security.md` shows that many
targets still find new code after hours.

Long runs. The exploration is done on demand, not each night: about
each week and before a release, and after a change to a target. One
cloud VM runs all targets at the same time for some hours:

```sh
VM=rootulp-<first 8 characters of the session id>-fuzz-$(date -u +%Y%m%d)
scripts/fuzz/cloud.sh estimate --minutes 180
scripts/fuzz/cloud.sh start $VM --minutes 180
scripts/fuzz/cloud.sh status $VM
scripts/fuzz/cloud.sh collect $VM
scripts/fuzz/cloud.sh delete $VM
```

`scripts/fuzz/README.md` explains each step, how to read the results,
what to do with a finding, and has a prompt to give a Claude session for
the whole task. Expected cost: about 5 USD for 39 targets at 170 to 180
minutes each on one n2-standard-32 VM (measured on 2026-12-08: 3.1 VM
hours). `collect` saves the corpus of each target, made minimal, in the
project bucket (`fuzz-corpus/<target>.tgz`), and the next long run
starts from it. The nightly job keeps its own small cache and does not
read the bucket.

Throughput limits. Six targets run a real validator, reactor or signer
and execute fewer than 1 000 inputs per second, because the instrumented
ed25519 code signs and verifies in every run: `consensus_peers` (22/s),
`consensus_recovery` (26/s), `privval_signer` (80/s), `evidence_pool`
(93/s), `pex_addrbook` (190 to 630/s), `propagation_reactor` (250/s). The nightly run of 60 s gives them 1 300 to 38 000 executions. Their
inputs are short scripts, so one execution does much work, but they need
long runs more than the byte-level targets do.

## Branch and per-message outcome review (2026-12-15)

*Profile of `88092335` (#1001 head after merging main at `cbca8db4`).*
All 267 scheduled runs of `coverage.sh` in branch mode completed with zero
differential mismatches against celestia-app v9.0.8, v10.6.0 (with
celestia-core v0.42.8) and v11.0.0. LLVM measured 6,229 of 18,115
handwritten branch arms. Over `x/*`, line coverage is 72.8% of 35,584
lines and branch coverage 62.5% (3,892 of 6,226 arms); `x/ante` alone is
65.9% (655 of 994 arms).

The v10 oracle must be the pinned v10.6.0 release. `build-bins.sh` still
builds v10.5.0 by default, and against it 15 runs report PrepareProposal and
CheckTx mismatches that come from the older release, not from Rust:

```sh
APP_VERSION=v10.6.0 CORE_VERSION=v0.42.8 conformance/devnet/build-bins.sh
APP_VERSION=v9.0.8 APPD_ONLY=1 DEVNET_BIN=target/devnet-bin/v9 conformance/devnet/build-bins.sh
APP_VERSION=v11.0.0 APPD_ONLY=1 DEVNET_BIN=target/devnet-bin/v11 conformance/devnet/build-bins.sh
COVERAGE_BRANCH=1 COVERAGE_TOOLCHAIN=nightly-2026-11-02 DEVNET_BIN=$PWD/target/devnet-bin \
  crates/fuzz-diff/coverage.sh <out>
git archive HEAD crates | tar -x -C <src>
crates/fuzz-diff/branch-review.py <out>/branches.json --source <src> \
  --ledger crates/fuzz-diff/branch-review.tsv --out <out>/reviewed.json --check
target/release/fuzz-diff coverage > <out>/rec.tsv
crates/fuzz-diff/msg-review.py <out> --ledger crates/fuzz-diff/msg-review.tsv \
  --recorded <out>/rec.tsv --out <out>/msg-review.md --check
```

The full profile takes about one hour on one Mac.

### Uncovered branch arms

`branch-review.py` keys each uncovered handler or ante region in `x/*` to a
row of `crates/fuzz-diff/branch-review.tsv` by file, function and condition
text, so a row survives line moves. `--check` fails on a region without a
row and reports rows that match nothing. On this profile all 1,930
uncovered regions have a reason and none is pending:

| Class | Regions |
|---|---:|
| harness-gap | 743 |
| validated-earlier | 273 |
| outside-scope | 222 |
| mainnet-state | 219 |
| go-disabled | 174 |
| defensive | 116 |
| state-invariant | 113 |
| instantiation | 70 |

The class definitions are in `branch-review.py`. Every `harness-gap` row
names the generator change that reaches it. 113 regions are new since the
previous review, 88 of them in the Go-ordered ICS-23 verifier
(`x/ibc/src/ics23go.rs`). 38 rows of the previous review no longer match
an uncovered region and are removed: their code was replaced or is now
covered.

### Outcomes of every registered message type

`msg-review.py` lists, for each of the 128 registered `sdk.Msg` types, the
success outcome and every error code its handler can return, and checks
them against `crates/fuzz-diff/msg-review.tsv` and the profile. The
registered types come from the `fuzz-diff coverage` table, so a type that
no campaign sends still needs rows; a success in the recorded corpus counts
as observed. Each delivery output must account for every failed transaction
with a handler or unattributed error. An outcome that was observed may not
be classed as a gap, and an observed outcome must have a row. On this
profile `--check` reports no problems for the 1,367 outcomes:

| Class | Outcomes |
|---|---:|
| observed | 419 |
| harness-gap | 459 |
| state-invariant | 197 |
| observed-ante | 115 |
| validated-earlier | 109 |
| defensive | 57 |
| go-disabled | 11 |

### Harness gaps

Most of the reachable-but-unexecuted work is in IBC: 294 of the 743
branch rows and 291 of the 459 outcome rows. The main generator changes
named there are:

- proofs that are valid in shape but wrong in content (mutated leaf and
  inner ops, proof specs other than the IAVL and Tendermint specs, one-sided
  and non-adjacent non-existence proofs);
- solo machine and Tendermint client messages with each `ValidateBasic` and
  verification failure;
- channel and connection handshakes in each wrong state, and
  acknowledgements with `null` results.

Outside IBC the larger groups are staking (validator and delegation edge
states), the ICA host, zkISM proofs, Hyperlane, transfer denominations with
non-ASCII runes, packet-forward memos and v1beta1 governance content
(`SoftwareUpgradeProposal`, `ParameterChangeProposal`).

## Non-IBC circuit-breaker and handler outcomes (2026-12-16)

Four scripted fixtures, generated by
`crates/fuzz-diff/src/deliver/script_fixtures.rs`, send the non-IBC
transactions that the review above classed `harness-gap`. A unit test
checks that each committed `.script` and `.expected.json` file matches its
generator (`FUZZ_DIFF_BLESS_FIXTURES=1` rewrites them). Each expected file
pins the codespace, code and log of every scripted transaction, so a run
fails if Go or Rust stops reaching the outcome.

| Fixture | Scenario | App version | What it reaches |
|---|---|---:|---|
| `circuit-breaker-boundaries` | `gov` | 10 | A passed proposal makes account 1 a circuit super admin. The admin's authorize errors (nil permissions, wrong prefix, empty payload), an unauthorized reset, and direct `MsgSoftwareUpgrade` and `MsgCancelUpgrade` with the wrong authority. Then the admin trips 44 non-IBC types in four blocks, and in each block other accounts send one tripped type each: the router fails it with `circuit breaker disables execution of this message` (undefined/1). |
| `circuit-breaker-boundaries-v11` | `upgrade` (v10.6.0 to v11.0.0) | 11 | The same blocks at app version 11, where genesis disables no type. |
| `handler-boundaries` | `authz-feegrant` | 10 | Handler errors of gov v1 and v1beta1 (summary length, deposit denom and balance, vote metadata, nested signer, empty amounts that panic), bank `MsgMultiSend`, staking (`MsgCreateValidator` and `MsgEditValidator` bounds, the redelegation and unbonding entry limits, `MsgCancelUnbondingDelegation` with no entry), distribution pools, feegrant and vesting checks, fibre withdrawals and provider info, and zkISM updates on a missing ISM. |
| `handler-boundaries-v11` | `upgrade` (v10.6.0 to v11.0.0) | 11 | The same transactions at app version 11. |

All four runs report zero mismatches against celestia-app v10.6.0 (with
celestia-core v0.42.8) and v11.0.0. The only differences are in the log
text of recovered panics (code 111222), which carries a Go stack trace;
the differential ignores that text by design. No Go/Rust split was found.
`coverage.sh` runs all four fixtures, and `deliver-regressions.txt` runs
the two app-version-10 fixtures nightly.

The review ledgers change as follows:

- `msg-review.tsv`: 84 non-IBC outcomes move from `harness-gap` to
  `observed` (78) or `observed-ante` (6 recovered panics, which carry no
  message index). The counts are now observed 497, observed-ante 121 and
  harness-gap 375, of which 291 are IBC.
- `branch-review.tsv`: 9 `harness-gap` rows are removed because both arms
  now run: the circuit `Some(perms)` and super-admin checks, the fibre
  duplicate withdrawal, the gov summary length, the redelegation and
  unbonding entry limits, `MsgCreateValidator`'s minimum self-delegation,
  and the upgrade authority checks. 702 `harness-gap` rows remain.

The region counts in the tables above are from the 2026-12-15 profile; the
next branch profile recounts them.

The 84 non-IBC outcomes still classed `harness-gap` are mostly:

- the undefined/1 circuit outcome of `MsgPayForBlobs`, `MsgPayForFibre`
  and zkISM `MsgCreateInterchainSecurityModule`, which need the tripped
  type in a blob transaction, a fibre payment with validator signatures, or
  a valid Groth16 proof;
- zkISM proof errors (wrong prefix, failed pairing, state root and merkle
  tree mismatches), which need generated SP1 proofs;
- errors that only a passed proposal reaches: bank, consensus,
  distribution and gov parameter updates, `MsgCommunityPoolSpend`, v1beta1
  legacy content (`ParameterChangeProposal`, upgrade and IBC client
  proposals) and send-disabled denoms (bank/5);
- staking and slashing states: validators with zero tokens, `MsgUnjail`
  below the minimum self-delegation, commission increases after 24 hours;
- recovered panics from omitted or non-utia amounts in authz, feegrant,
  fibre, Hyperlane and `MsgEditValidator`, and blocked-module grantees;
- Hyperlane routing ISM, warp collateral and hook errors, and signal
  `MsgTryUpgrade` (signal/3).

## IBC proof-content campaign (2026-12-16)

`DELIVER_IBC_PROOF_MUTATIONS_REQUIRE=1` (with `DELIVER_IBC=1`) runs a fixed
catalogue of 127 relays (`crates/fuzz-diff/src/ibcproof.rs`) on the mock
counterparty and fails the run unless each one finalizes with the required
outcome:

- `MsgRecvPacket` and `MsgAcknowledgement` with membership proofs that are
  valid in shape but wrong in content: each leaf-op and inner-op field of
  the IAVL and Tendermint specs, varint and prefix edge cases, one or three
  proofs instead of two, a proof height above the client height or without
  a consensus state;
- `MsgTimeout` with non-membership proofs that drop a neighbour, change a
  neighbour value, use non-adjacent or wrong neighbours, or repeat an
  inner-op `prefix` field (gogoproto backing arrays), and valid wire
  variants that must still succeed;
- ICS-20 packet data with bad JSON, amounts, receivers and denoms
  (non-ASCII, traced, invalid base), and 27 packet-forward memo shapes;
- ICS-27 host packets with bad packet-data JSON, empty or non-`Msg` type
  URLs, messages outside the allow list and other signers;
- acknowledgements that are `null`, empty, not JSON, or carry both or
  neither of `result` and `error`;
- `MsgTransfer` with malformed `ibc/` denoms, a long memo and receiver,
  and an unbounded amount.

`coverage.sh` runs it at app versions 9, 10 and 11
(`ibc-proof-mutations-*`), and `deliver-regressions.txt` pins the v9 and
v10 runs. All three runs (300 blocks, seed 8085) finished with zero
mismatches against v9.0.8, v10.6.0 and v11.0.0. They found two log-only
differences, now fixed (`docs/security.md` finding 134).

A branch-instrumented profile of only these three runs covers both arms of
98 regions classed `harness-gap` on the 2026-12-15 profile: 36 in
`ics23go.rs`, 22 in `transfer/src/relay.rs`, 22 in `packetforward/src/memo.rs`,
11 in the ICA host, 3 in `commitment.rs`, 2 in `channel.rs`, 2 in
`go_upper.rs` and 1 in `staking/src/types.rs`. Their rows are removed.
`new_coin`'s check now has two conditions; the negative-amount one is
`validated-earlier`. 11 outcome rows are now `observed` (for example
`MsgRecvPacket`, `MsgAcknowledgement` and `MsgTimeout` with `client/7`,
`commitment/4` and `ibc/9`), and two `MsgExec` inner codes have new rows.
Merged with the non-IBC fixtures above, the ledgers now hold 603 branch
rows and 366 outcome rows classed `harness-gap`; 299 and 282 of them are
IBC. The largest IBC groups left
are the Tendermint light client (`tendermint.rs` 44, `light.rs` 42), proof
specs other than the SDK ones (`ics23go.rs` 42), the ICA host (29), client
and upgrade messages (`client.rs` 24, `upgrade.rs` 23), channel handshakes
in wrong states (`channel.rs` 23) and the solo machine (19).

## Governed, slashed and legacy-content outcomes (2026-12-16)

`crates/fuzz-diff/src/deliver/governed_fixtures.rs` generates two more
scripted fixtures, `governed-boundaries` (`gov` scenario, app version 10)
and `governed-boundaries-v11` (`upgrade` scenario, app version 11). They
run with `DELIVER_GOVPASS=1`, `DELIVER_SCRIPT_AT=4`, `DELIVER_TIME_JUMP_AT=5`
and `DELIVER_TIME_JUMP_SECONDS=90000`:

1. Account 0 submits 14 proposals with one message each, and four
   validators and two delegations are created.
2. The block time jumps 25 hours. Every account votes yes on every
   scripted proposal (`voteall`), so all of them end in this block.
3. The later blocks send the transactions that the executed proposals, the
   time jump and a jail make reachable.
4. A `doublesign` script line reports duplicate-vote misbehavior of one
   validator. A proposal set the double-sign fraction to 1, so the
   validator keeps its delegator shares but has no tokens.

Go reports a failed proposal message only as text in the `proposal_log`
event attribute (`passed, but msg N (<type URL>) failed on execution:
<error>`). The script expectation of a `MsgSubmitProposal` can now name the
message, codespace and code that the proposal must give when it executes.
The run fails if the proposal does not end, or if Go's text does not end
with the registered description of that code. `fuzz-diff` prints each
checked outcome as `GOV_HANDLER_OUTCOME`, and `msg-review.py` counts it
as an observed handler outcome.

What the fixtures reach:

- through a passed proposal: `MsgSetSendEnabled` with a duplicate denom,
  distribution `MsgUpdateParams` with a proposer reward,
  `MsgCommunityPoolSpend` (more than the pool, no amount, wrong prefix,
  blocked and empty recipients), consensus `MsgUpdateParams` that changes
  `block.max_gas`, `MsgUpdateBlobParams` with `gas_per_blob_byte` 0 and
  `MsgSoftwareUpgrade` at a past height;
- after the executed proposals: bank/5 for `MsgSend`, `MsgMultiSend` and
  `MsgCreateVestingAccount` of a send-disabled denom, distribution/8 for
  `MsgSetWithdrawAddress`, and v1beta1 `MsgSubmitProposal` below the new
  minimum initial deposit (gov/16);
- after the time jump: `MsgCancelProposal` of an ended proposal (gov/20)
  and a commission increase above the maximum change rate (staking/15);
- `MsgUnjail` below the minimum self-delegation (slashing/7) and with no
  self-delegation (staking/19);
- on the slashed validator: staking/34 for `MsgDelegate`,
  `MsgBeginRedelegate` and `MsgCancelUnbondingDelegation`, and staking/22
  for `MsgUndelegate` and `MsgBeginRedelegate`;
- v1beta1 content: `ParameterChangeProposal` checks (params/4 to 7),
  `CommunityPoolSpendProposal` (gov/6), each `Plan.ValidateBasic` check
  (sdk/18) and valid contents that the empty legacy router fails (gov/9);
- transactions that `CheckTx` rejects but `ProcessProposal` accepts:
  recovered panics (an omitted deposit amount, a nil fee allowance, a
  `StakeAuthorization` with an unknown type, evidence that reaches the nil
  evidence router, an empty `min_self_delegation` in `MsgEditValidator`, a
  fibre withdrawal in another denom) and `MsgForward` with an empty forward
  address (sdk/9);
- authz and feegrant grants to blocked module accounts that have no
  account yet (sdk/4), and `MsgUpdateFibreParams` sent directly (sdk/4).

Both runs report zero mismatches against celestia-app v10.6.0 and
v11.0.0. The six log-only differences in each run are the Go stack traces
of recovered panics, as for `handler-boundaries`. The fixtures found two
log-only differences, now fixed (`docs/security.md` finding 135): the tx
decoder named the `sdk.Msg` interface `*types.Msg`, and v1beta1
`MsgSubmitProposal` named an invalid content by its type URL instead of
its `ProposalType()`. `coverage.sh` runs both fixtures, and
`deliver-regressions.txt` runs the app-version-10 fixture nightly.

The review ledgers change as follows:

- `msg-review.tsv`: 44 non-IBC outcomes leave `harness-gap`. 33 are now
  `observed` and 7 `observed-ante` (recovered panics and `ValidateBasic`
  failures carry no message index). 4 are `validated-earlier`: the bank and
  consensus parameter filters and the nested-message decorator are ante
  decorators, and `ProcessProposal` runs the same ante, so a transaction
  that fails them never reaches `FinalizeBlock`. The counts are now
  observed 541, observed-ante 128, validated-earlier 113 and harness-gap
  322, of which 40 are non-IBC.
- `branch-review.tsv`: 26 `harness-gap` rows are removed. Code reading
  shows that the fixtures run the missing arm and the campaigns already ran
  the other one: the bank send-enabled checks, the blob gas check, the
  distribution pool, withdraw-address and blocked-recipient checks, the
  authz and feegrant blocked grantees, the gov cancel, initial-deposit,
  legacy-content, parameter-change and plan checks, the fibre authority
  check, and the zero-token and maximum-rate checks of staking. A
  branch-instrumented profile was not run for this change; the next one
  recounts the regions. 577 `harness-gap` rows remain.

The 40 non-IBC outcomes still classed `harness-gap` are:

- zkISM proof errors (8) and its circuit outcome, which need real SP1 or
  Groth16 proofs;
- the circuit outcome of `MsgPayForBlobs` and `MsgPayForFibre`, and fibre
  outcomes that need a non-utia escrow, a malformed validator signature
  after the quorum or a signer key of the wrong length;
- Hyperlane routing ISM, warp collateral, hook and panic outcomes (12),
  which need a mailbox, ISM and token set up by script;
- `MsgBeginRedelegate` staking/30, which needs a second slash with a
  fraction below 1;
- authz `MsgExec` with an expired but unpruned grant, an unrouted inner
  message or an inner panic; `MsgSetWithdrawAddress` from a vesting
  account; nested `MsgExecLegacyContent` codes; IBC client content in
  v1beta1 proposals; and signal `MsgTryUpgrade` (signal/3).

## Power, Hyperlane and fibre outcomes (2026-12-16)

Two more generators add scripted fixtures, each for the `gov` scenario
(app version 10) and the `upgrade` scenario (app version 11). Script blocks
start right after the bootstrap block (`DELIVER_SCRIPT_AT=1`).

`crates/fuzz-diff/src/deliver/power_fixtures.rs` (`power-boundaries`,
with `DELIVER_GOVPASS=1`, `DELIVER_TIME_JUMP_AT=2` and
`DELIVER_TIME_JUMP_SECONDS=90000`):

1. Every fuzz account redelegates its bootstrap stake to a validator that
   a fuzz account operates, so that validator holds more than 5/6 of the
   power. Its consensus key is a real Ed25519 key that the harness holds.
2. A proposal sets the double-sign slash fraction to 0.3 and makes a fuzz
   account a circuit super admin.
3. One account receives 209 authz grants that all expire before the next
   block. The time jump makes `BeginBlock` prune 200 of them, so `MsgExec`
   with the latest grant fails with authz/6.
4. A script signer `fresh0` (a key with no genesis account) gets a delayed
   vesting account, then fails `MsgSetWithdrawAddress` (sdk/18).
5. The fuzz validator signals version 0. `FinalizeBlock` never sets the
   header's app version, so the quorum is not above version 0 (signal/3).
6. The fuzz validator certifies a payment promise, which `MsgPayForFibre`
   pays. Then the admin trips `MsgPayForFibre` ahead of a second promise
   (undefined/1).
7. Duplicate-vote evidence slashes a small validator by 0.3. One utia
   redelegated from it unbonds to zero tokens (staking/30).
8. `MsgExec` of an unrouted ICA controller message (sdk/6), an inner
   `MsgSend` with duplicate coins (111222), and v1beta1 IBC client contents
   that fail their own checks (client/27, client/28, host/2).

`crates/fuzz-diff/src/deliver/hyperlane_fixtures.rs`
(`hyperlane-boundaries`) creates ISMs, hooks, an IGP, six mailboxes and
seven tokens. Hyperlane ids are deterministic and the recorded scenarios
hold no Hyperlane objects, so the script names them in advance. It reaches
the ISM type mismatches and a routing ISM without a route (ism/1, ism/6,
ism/8), a collateral receive above the collateral (warp/1), a synthetic
mint to a blocked module account (sdk/4), the synthetic supply overflow
and the nil-amount panics (111222), and missing hooks (hyperlane/2,
hyperlane/3, post_dispatch/3). The minted synthetic token then funds fibre
escrows in a non-utia denom: `Coin.Add` and `IsGTE` panic (111222), and a
payment promise with a 32-byte signer key fails `ValidateBasic` (sdk/8).

The circuit-breaker fixture has a fifth trip batch for zkISM creation and
`MsgPayForBlobs`. A scripted `MsgPayForBlobs` now goes out as a blob tx
that carries zero-byte blobs of its blob sizes. The circuit runs take 13
blocks.

All six runs report zero mismatches against celestia-app v10.6.0 and
v11.0.0. The only log-only differences are the Go stack traces of
recovered panics. No new divergence was found, so `docs/security.md` has
no new row. `coverage.sh` runs the fixtures, and `deliver-regressions.txt`
runs the app-version-10 fixtures nightly.

The review ledgers change as follows:

- `msg-review.tsv`: 27 non-IBC outcomes leave `harness-gap`: 19 are now
  `observed` and 8 `observed-ante` (recovered panics and `ValidateBasic`
  failures carry no message index). The counts are now observed 560,
  observed-ante 136, validated-earlier 113 and harness-gap 295, of which
  13 are non-IBC.
- `branch-review.tsv`: 8 `harness-gap` rows are removed. Code reading
  shows that the fixtures run the missing arm and the campaigns already ran
  the other one: the authz expired-grant and unrouted-message checks, the
  zero-token redelegation, the Hyperlane missing-hook checks and their
  empty error log, the routing-ISM type check and the collateral check. A
  branch-instrumented profile was not run for this change. 569
  `harness-gap` rows remain.

The 13 non-IBC outcomes still classed `harness-gap` are:

- zkISM proof errors (8), which need real SP1 or Groth16 proofs;
- `MsgPayForFibre` sdk/18 and 111222. Go's `ProcessProposal` runs
  `ValidateBasic` and applies the block's `MsgPayForFibre` transactions in
  order, so a malformed or repeated certificate rejects the block (the
  fixture tried both). The handler errors need the proposal and the
  delivery to see different escrow state;
- `MsgExecLegacyContent` gov/9, sdk/9 and 111222. The enclosing
  `MsgSubmitProposal` outcomes are observed, but the harness attributes
  the submit-time run of the nested message to `MsgSubmitProposal`.

## IBC light-client and handshake campaign (2026-12-16)

`DELIVER_IBC_CLIENT_MUTATIONS_REQUIRE=1` (with `DELIVER_IBC=1`) runs a fixed
catalogue of 142 relays (`crates/fuzz-diff/src/ibcclient.rs`) after the
proof-content campaign and fails the run unless each one finalizes with the
required outcome. Each 07-tendermint case creates its own client of a
synthetic chain (any chain ID, revision, validator set and trusting
period); only signatures matter to the light client, so these chains need
no store:

- `MsgUpdateClient` with a header changed in one field of the header, the
  commit or a validator, signed by one, three (batch verification) or
  mixed ed25519 and secp256k1 validators: bad and missing signatures,
  double votes, too little trusted or new power, other chain IDs and
  revisions, expired trusted states, headers between two stored
  consensus states that freeze the client;
- misbehaviour (as `MsgUpdateClient` and `MsgSubmitMisbehaviour`) that
  freezes a client, and each check of its basic validation;
- `MsgUpgradeClient` of frozen or unsuitable clients, `MsgCreateClient`
  with bad trust levels, heights and type pairs, and client
  `MsgUpdateParams`, `MsgRecoverClient` and `MsgIBCSoftwareUpgrade` from
  the relayer (the circuit breaker of app versions 9 and 10 rejects
  `MsgIBCSoftwareUpgrade` in CheckTx, so those six cases run at app
  version 11 only);
- solo machine creates with bad consensus states, headers with empty or
  wrong-type signature data and a valid one, and misbehaviour that fails
  each basic check;
- `MsgConnectionOpenInit`, `Try` and `Ack` with unsupported versions or
  identifiers, and channel `Init`, `Try` and `Ack` over connections in the
  wrong state, without the ordering feature, or on a frozen client.

The deliver loop holds its random time jumps (up to 15 days) until the
campaign has sent its last case, so its clients do not expire between two
cases. `coverage.sh` runs it at app versions 9, 10 and 11
(`ibc-client-mutations-*`), and `deliver-regressions.txt` pins the v9 and
v10 runs. All three runs (360 blocks, seed 8086; also seed 9123) finished
with zero mismatches against v9.0.8, v10.6.0 and v11.0.0. They found two
log-only differences, now fixed (`docs/security.md` finding 137).

A branch-instrumented profile of only these three runs covers both arms of
114 regions classed `harness-gap`: 38 in `light.rs`, 31 in `tendermint.rs`,
14 in `client.rs`, 12 in the solo machine, 9 in `msgs.rs`, 5 in
`connection.rs` and 5 in `channel.rs`. Their rows are removed. 19 outcome
rows are now `observed` (for example `MsgUpdateClient` with
`07-tendermint/5`, `07-tendermint/14` and `06-solomachine/2`,
`MsgUpgradeClient` with `client/25` and `ibc/9`, and `MsgChannelOpenInit`
with `connection/9` and `client/29`). Merged with the governed,
power, Hyperlane and fibre fixtures above, the ledgers now hold 455 branch
rows and 276 outcome rows classed `harness-gap`; 185 and 263 of them are IBC.
The largest IBC groups left are proof specs other than the SDK ones
(`ics23go.rs` 42), the ICA host (27), channel upgrades (`upgrade.rs` 23),
packet and upgrade states in `channel.rs` (18), and light-client rows that
need a delayed connection, a recovery proposal or a governance change of
the allowed clients (`tendermint.rs` 13, `client.rs` 10).

## IBC host metadata and solo machine proofs (2026-12-16)

The client campaign above now has 159 cases. The 17 new ones are:

- eight `MsgChannelOpenTry` on the ICA host port. Each proves a
  counterparty `INIT` channel whose version metadata has one bad field:
  the encoding, the tx type, the version, the address (not alphanumeric,
  or 129 characters), the controller or host connection, or no address
  key;
- a solo machine `MsgConnectionOpenInit`, then `MsgConnectionOpenAck`
  with an empty and with a wrong proof signature;
- a solo machine header signed by a multisig key, and misbehaviour whose
  two signatures are for different paths;
- headers whose commit block ID is zero or has only a part-set hash, and
  an adjacent update from an expired trusted state;
- a solo machine create with a multisig key whose sub-key has an empty
  type URL. Go's tx decoder cannot unpack that sub-key, so `CheckTx`
  fails ("unable to resolve type URL : tx parse error") and no block
  carries the tx. The case (`Dropped`) passes only when Go's `CheckTx`
  of this exact tx fails with that text; any other omission is retried.

The three runs (v9.0.8, v10.6.0 and v10.6.0 to v11.0.0; 360 blocks, seed
8086) finished with zero mismatches and no new log-only differences.

A branch-instrumented profile of these runs covers both arms of 13 IBC
regions classed `harness-gap` (8 in the ICA host, 3 in the solo machine,
2 in `light.rs`). Their rows are removed. Seven rows move to a reason
with a source reference, because no transaction can reach them:

- `has_empty_sub_key` (2): Go's tx decoder rejects the transaction, as
  above;
- `light.rs` `commit_sig_string` with a year below zero, and the
  proposer, address and key checks in `tendermint.rs`
  `validator_set_text` and `validator_text`: the decoder rejects these
  values first;
- `tendermint.rs` `get_next_consensus_state` with a key equal to the
  height's own key: it is called only when no consensus state exists at
  that height.

Seven outcome rows are now `observed`: `MsgChannelOpenTry` with
`connection/8` and `interchainaccounts/2`, `/12`, `/13` and `/18`, and
`MsgConnectionOpenAck` with `06-solomachine/5` and `/6`. The ledgers now
hold 435 branch rows and 269 outcome rows classed `harness-gap`; 165 and
256 of them are IBC. The largest IBC groups left are proof specs other
than the SDK ones (`ics23go.rs` 42), channel upgrades (`upgrade.rs` 23),
packet and upgrade states in `channel.rs` (18), the rest of the ICA host
(reopen, governance changes of the host parameters), and light-client rows
that need a delayed connection, a recovery proposal or a governance change
of the allowed clients.

## IBC delayed connections, packets, ICS-27 reopen and channel upgrades (2026-12-16)

The client campaign above now has 211 cases. The 52 new ones are flows:
each step uses the IDs (connection, channel, packet sequence) that the
results of earlier steps created on the chain under test.

- A connection with a 160 s delay period, and a transfer channel on it.
  `MsgRecvPacket` proves the packet at a height the client never stored
  ("processed time not found"), then before the delay time and before the
  delay blocks have passed, and at the end after both.
- A transfer channel that sends a packet and gets acknowledgements with
  an unknown JSON field, a non-null `response` key, a null `result`, other
  data and another port, then times out packets (`MsgTimeout` and
  `MsgTimeoutOnClose`) with a wrong port, wrong data and the right packet.
- Two ICA host channels from a JSON and a proto3 controller port: open,
  a second try while the channel is active, packets with a message that is
  not an SDK `Msg`, a null element, invalid UTF-8, an out-of-order and a
  redundant sequence, close, and a reopen try on the closed channel.
- An upgrade of the proto3 ICA host channel to proto3json encoding:
  `MsgChannelUpgradeTry` with identical fields, an unknown connection and
  a wrong counterparty hop; `MsgChannelUpgradeConfirm` with another
  version, ordering or timeout and in the wrong state; and
  `MsgChannelUpgradeCancel` with an empty proof, a stale and a later
  error receipt, and a valid one. Celestia has no upgrade route for the
  transfer module, so only ICA host channels can be upgraded.

During the campaign the block time advances by 5 s per block, and by 200
s once, before the step that must find the delay time passed but the
delay blocks not passed.

The three runs (v9.0.8, v10.6.0 and v10.6.0 to v11.0.0; 360 blocks, seed
8086) finished with zero mismatches. One new log-only difference was
found and fixed: the acknowledgement decoder now names the JSON kind of a
non-null `response` key as Go does (`docs/security.md` row 138).

A branch-instrumented profile from a clean `target/cov` covers both arms
of 31 IBC regions classed `harness-gap`: 10 in `channel.rs`, 5 in
`tendermint.rs` (`get_processed_time` and `verify_delay_period_passed`),
13 in `upgrade.rs`, one in `msgs.rs` and two in the ICA host. Their rows
are removed. Two rows move to a reason:

- the ICA host `on_recv_packet` `e.code == 111_222` row is a second
  copy of the generic function that no campaign calls; the live copy
  covers both arms (`instantiation`);
- `get_processed_height` with no stored value: processed time and height
  are written and deleted together, and the delay check reads the height
  only after it found the time (`state-invariant`).

Eight outcome rows are now `observed`: `MsgRecvPacket` with
`07-tendermint/8`, `/10` and `channel/21`, `MsgTimeoutOnClose` with
`channel/13`, `MsgChannelUpgradeTry` with `channel/31` and
`connection/3`, and `MsgChannelUpgradeCancel` with `channel/29` and
`commitment/2`. The ledgers now hold 402 branch rows and 262 outcome rows
classed `harness-gap`; 132 and 249 of them are IBC. In the scope of this
section, the rows left are: upgrade acknowledgement, init and timeout
paths, which need this chain to start the upgrade (an authority-only
message); the ICA host parameters, which need a governance proposal;
`channel.rs` paths for `FLUSHING` acknowledgements, pruning and
`MsgUpdateParams`; and ICA host packets whose messages fail to decode as
an SDK `Msg` or whose signer check fails.

## IBC proof specs, client recovery and allowed clients (2026-12-16)

The client campaign above now has 282 cases and runs 480 blocks. The 71
new ones are:

- clients of synthetic chains whose first proof spec is not an SDK spec
  (`crates/fuzz-diff/src/ibcspec.rs`): other depth limits, child sizes,
  hash and length ops, no leaf or no inner spec, child order `[1, 0]` or
  none, and a 32-byte empty child with prehashed key comparison. Each
  proof is crafted for its spec and sent after a `MsgUpdateClient` whose
  header carries the proof's root as app hash, so no counterparty store is
  needed. `MsgConnectionOpenTry` proves memberships of each depth; four
  clients open a transfer channel (`ConnOpenAck`, `ChanOpenAck`), send
  packets and time them out with one-sided, two-sided and malformed
  non-existence proofs. Go panics for four of them (slice past the
  capacity, `invalid branch` 0 and -1, nil inner spec), and the Rust
  mirror must panic with the same text;
- an update signed by an ed25519 validator with more power than a
  secp256k1 one, whose short signature the batch check meets first.

The proof campaign has one more prefix repeat (3 bytes, then 10), which
grows a small backing array within twice its capacity.

A new script fixture, `ibc-governed-boundaries`
(`crates/fuzz-diff/src/deliver/ibc_governed_fixtures.rs`), runs on the
`v9-gov`, `gov` and `upgrade` scenarios with `DELIVER_GOVPASS=1` and two
time jumps (a year, then a day). Its first block creates tendermint clients
of synthetic chains with 1970 consensus states and a 95-year trusting
period, one client that expires between the jumps, and solo machines, and
freezes three of them with valid misbehaviour. Proposals of
`MsgRecoverClient` then reach every recovery error (`client/3`, `/4`,
`/10`, `/12`, `/23`, `/24`, `/26`, `/27`, `/29`) and three recoveries
(frozen and expired tendermint subjects, a frozen solo machine). A client
`MsgUpdateParams` proposal allows `*`: a channel handshake and two packets
run over `connection-localhost` with the sentinel proof, another proof, a
wrong proven value, a received and an unreceived packet. A second proposal
allows only `07-tendermint`, so a solo machine create fails. The script
also sends `MsgConnectionOpenInit` and `Try` with client `09-localhost`.
The script expectations pin each code and Go's proposal log.

All six runs (client campaign and fixture at v9.0.8, v10.6.0 and v10.6.0 to
v11.0.0) finished with zero mismatches. One log-only difference was found
and fixed: the text of a slice panic in `ics23go.rs` (`docs/security.md`
finding 139).

A branch-instrumented profile of the new runs covers both arms of 52
regions classed `harness-gap`: 35 in `ics23go.rs`, 9 in `client.rs`, 3 in
`tendermint.rs`, 2 in `solomachine.rs`, and one each in `connection.rs`,
`light.rs` and `msgs.rs`. Their rows are removed. Six rows move to a
reason with a source reference, because no transaction can reach them (a
new row for `slice_bounds` cites the same reasons):

- `go_slice` with `from < 0` or `to < from`, and `left_branches_are_empty`
  / `right_branches_are_empty` with no branch on that side: the neighbour
  checks before them exclude these values (ics23 `ops.go:165`,
  `proof.go:285,299`);
- `non_existence_verify` with both neighbours missing: the subroot
  calculation rejects it first (ics23 `proof.go:176`);
- the 09-localhost path length check: every path has two keys
  (`merkle.go:98`);
- `is_left_neighbor` with equal top prefixes and other suffixes: it needs
  a hash collision.

12 outcome rows are now `observed` or `observed-ante`: nine
`MsgRecoverClient` codes, `MsgCreateClient` with `client/10`, and
`MsgConnectionOpenInit` and `Try` with `client/10`. With the section
above, the ledgers now hold 343 branch rows and 250 outcome rows classed
`harness-gap`; 73 and 237 of them are IBC. The largest IBC groups left
are the ICA host (18), channel upgrades (`upgrade.rs` 10), `channel.rs`
(8) and the transfer relay (8). One `ics23go.rs` row is left:
`key_for_comparison` without a leaf spec needs a channel opened under a
spec with a leaf, then a client upgrade to a spec without one.

## Status against the F1.3 exit

Not met yet. Every registered message type has a reviewed outcome list, and
every uncovered branch arm of a message handler or ante decorator has a
reason or names the harness change that reaches it (section above). The
exit also needs every type executed successfully and with each of its error
codes, so the 250 outcomes (237 of them IBC) and 343 branch rows classed
`harness-gap` remain open work.
