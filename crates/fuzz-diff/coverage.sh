#!/usr/bin/env bash
# Line and region coverage of the Rust state machine under the execution
# differentials (MILESTONES.md F1.3): builds fuzz-diff instrumented
# (cargo-llvm-cov), runs `deliver` over every scenario at both app versions
# (with the IBC / hyperlane drivers, GOVPASS and the v9 -> v10 upgrade),
# `exec` in every mode and `pp`, then writes an lcov file and a per-file
# summary.
#
# usage: DEVNET_BIN=<dir> crates/fuzz-diff/coverage.sh <out-dir> [blocks]
# DEVNET_BIN holds celestia-appd (v10.6.0), v9/celestia-appd (v9.0.8) and
# v11/celestia-appd (v11.0.0).
#
# Needs cargo-llvm-cov (`cargo install cargo-llvm-cov --locked`) and the
# llvm-tools component. For LLVM branch counters, select an explicit nightly:
# COVERAGE_BRANCH=1 COVERAGE_TOOLCHAIN=nightly-2026-11-02 ...
set -uo pipefail
OUT_ARG=${1:?fresh out dir}
mkdir -p "$(dirname -- "$OUT_ARG")" || exit 1
# Never mix a previous branch inventory with new metadata or a failed rerun.
mkdir -- "$OUT_ARG" || { echo "coverage requires a fresh output directory" >&2; exit 1; }
OUT=$(cd "$OUT_ARG" && pwd) || exit 1
BLOCKS=${2:-150}
ROOT=$(cd "$(dirname "$0")/../.." && pwd)
BIN=$(cd "${DEVNET_BIN:?DEVNET_BIN}" && pwd)
cd "$ROOT"
CARGO=(cargo)
RUSTC=(rustc)
if [ -n "${COVERAGE_TOOLCHAIN:-}" ]; then
  CARGO+=("+$COVERAGE_TOOLCHAIN")
  RUSTC+=("+$COVERAGE_TOOLCHAIN")
fi
BRANCH_FLAGS=()
case ${COVERAGE_BRANCH:-0} in
  0) ;;
  1)
    [ -n "${COVERAGE_TOOLCHAIN:-}" ] || { echo "branch coverage requires explicit COVERAGE_TOOLCHAIN" >&2; exit 1; }
    BRANCH_FLAGS=(--branch)
    ;;
  *) echo "COVERAGE_BRANCH must be 0 or 1" >&2; exit 1 ;;
esac
printf '%s\n' "branch=${COVERAGE_BRANCH:-0}" "toolchain=${COVERAGE_TOOLCHAIN:-active}" >"$OUT/coverage-mode.txt"
"${RUSTC[@]}" -Vv >"$OUT/rustc.txt" || exit 1
"${CARGO[@]}" llvm-cov --version >"$OUT/cargo-llvm-cov.txt" || exit 1
# Keep the local ABCI / oracle listeners below Linux's default ephemeral
# range. Otherwise an unrelated outgoing connection can intermittently
# occupy a fixed harness port between sequential cases.
export DEVNET_PORT_OFFSET=${DEVNET_PORT_OFFSET:--10000}
# Its own target directory: a build in target/ while this runs would
# replace instrumented libraries.
export CARGO_TARGET_DIR=${CARGO_TARGET_DIR:-$ROOT/target/cov}
# Capture setup failure before sourcing: process substitution can hide it.
"${CARGO[@]}" llvm-cov show-env --export-prefix --release ${BRANCH_FLAGS[@]+"${BRANCH_FLAGS[@]}"} >"$OUT/coverage-env.sh" || exit 1
# shellcheck disable=SC1090
source "$OUT/coverage-env.sh" || exit 1
"${CARGO[@]}" llvm-cov clean --workspace || exit 1
"${CARGO[@]}" build --locked --release -p fuzz-diff || exit 1
FUZZ_DIFF=$CARGO_TARGET_DIR/release/fuzz-diff
[ -x "$FUZZ_DIFF" ] || { echo "no instrumented fuzz-diff at $FUZZ_DIFF" >&2; exit 1; }
export FUZZ_DIFF
V10=$BIN/celestia-appd
V9=$BIN/v9/celestia-appd
V11=$BIN/v11/celestia-appd
LOG=$OUT/runs.txt
: >"$LOG"
git rev-parse HEAD >"$OUT/revision.txt"
git diff --binary HEAD >"$OUT/worktree.patch"
git status --porcelain --untracked-files=all --ignore-submodules=none >"$OUT/worktree.status"
if command -v go >/dev/null 2>&1; then
  go version -m "$V11" "$V10" "$V9" >"$OUT/go-build-info.txt" 2>&1
else
  echo "go command unavailable; compiler provenance not captured" >"$OUT/go-build-info.txt"
fi
FAILED=0
run() { # <name> <env...> -- <cmd...>
  local name=$1
  shift
  # Bash 3.2 treats empty arrays as unset under nounset; expand only when set.
  local envs=()
  while [ "$1" != "--" ]; do envs+=("$1"); shift; done
  shift
  env ${envs[@]+"${envs[@]}"} "$@" >"$OUT/$name.out" 2>"$OUT/$name.err"
  local rc=$?
  [ "$rc" -eq 0 ] || FAILED=1
  echo "$name rc=$rc $(tail -n 1 "$OUT/$name.err")" | tee -a "$LOG"
}
for scen in gov staking staking-lifecycle hyperlane authz-feegrant fibre vesting zkism-forwarding \
  ibc ibc-edge ibc-upgrades utf8 blob consensus evidence empty \
  v9-gov v9-staking v9-hyperlane v9-authz-feegrant v9-vesting v9-zkism-forwarding v9-ibc v9-utf8 v9-blob v9-exec; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  hl=()
  case $scen in *hyperlane* | *zkism*) hl=(DELIVER_HL=1) ;; esac
  run "deliver-$scen" GO_APPD="$A" DELIVER_IBC=1 DELIVER_WIRE=1 DELIVER_SWEEP=1 DELIVER_RECHECK=1 ${hl[@]+"${hl[@]}"} -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" "$BLOCKS" 8 1
  run "govpass-$scen" GO_APPD="$A" DELIVER_IBC=1 DELIVER_GOVPASS=1 DELIVER_SIM=1 \
    DELIVER_GOV_REQUIRE=/ibc.applications.interchain_accounts.host.v1.MsgUpdateParams \
    DELIVER_TYPE_REQUIRE=/cosmos.gov.v1beta1.MsgDeposit ${hl[@]+"${hl[@]}"} -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" "$BLOCKS" 8 2
  case $scen in ibc-edge | ibc-upgrades) ;; *)
    for mode in strings nil synth json; do
      run "exec-$mode-$scen" GO_APPD="$A" EXEC_MODE=$mode -- crates/fuzz-diff/exec-diff.sh "$scen" 10 3
    done
    ;;
  esac
  run "pp-$scen" GO_APPD="$A" -- crates/fuzz-diff/pp-diff.sh "$scen" 20 4
done
# App version 11 (celestia-app v11.0.0, ADR 0012): Go switches from v10.6.0
# to v11.0.0 after the recorded upgrade's signalled commit, and every
# generated block runs at app version 11 (nightly.sh `v11-upgrade`).
run "deliver-v11-upgrade" GO_APPD="$V10" GO_APPD_NEXT="$V11" DELIVER_IBC=1 DELIVER_WIRE=1 \
  DELIVER_SWEEP=1 DELIVER_RECHECK=1 -- crates/fuzz-diff/deliver-diff.sh upgrade "$BLOCKS" 8 1
run "govpass-v11-upgrade" GO_APPD="$V10" GO_APPD_NEXT="$V11" DELIVER_IBC=1 DELIVER_GOVPASS=1 \
  DELIVER_SIM=1 DELIVER_GOV_REQUIRE=/ibc.applications.interchain_accounts.host.v1.MsgUpdateParams -- \
  crates/fuzz-diff/deliver-diff.sh upgrade "$BLOCKS" 8 2
for scen in hyperlane v9-hyperlane; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "hyperlane-registry-$scen" GO_APPD="$A" DELIVER_HL=1 DELIVER_HL_ISM=merkle-root \
    DELIVER_HL_REGISTRY_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" "$BLOCKS" 8 6
done
# The connection-confirm handshake leg and a governance MsgRecoverClient.
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "ibc-connection-confirm-$scen" GO_APPD="$A" DELIVER_IBC=1 DELIVER_IBC_CONNECTION_CONFIRM=1 \
    DELIVER_TYPE_REQUIRE=/ibc.core.connection.v1.MsgConnectionOpenConfirm -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 300 8 8083
  run "ibc-recover-client-$scen" GO_APPD="$A" DELIVER_IBC=1 DELIVER_GOVPASS=1 \
    DELIVER_GOV_REQUIRE=/ibc.core.client.v1.MsgRecoverClient -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 300 8 8083
done
# Signed-ISM rejections (missing / duplicate / reversed signatures and the
# other hyperlane::Rejection cases), as nightly.sh runs them.
for scen in hyperlane v9-hyperlane; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  for ism in message-id merkle-root; do
    run "hyperlane-reject-$ism-$scen" GO_APPD="$A" DELIVER_IBC=1 DELIVER_HL=1 DELIVER_HL_ISM=$ism \
      DELIVER_HL_REJECT=1 -- crates/fuzz-diff/deliver-diff.sh "$scen" "$BLOCKS" 8 7
  done
done
for scen in hyperlane v9-hyperlane; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "hyperlane-recovery-id-$scen" GO_APPD="$A" DELIVER_HL=1 DELIVER_HL_ISM=message-id \
    DELIVER_HL_RECOVERY_ID_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 20 0 29
done
for scen in gov v9-gov; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "gov-abstain-$scen" GO_APPD="$A" DELIVER_GOVPASS=1 DELIVER_GOV_ABSTAIN_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" "$BLOCKS" 8 5
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "feegrant-prune-$scen" GO_APPD="$A" \
    DELIVER_TIME_JUMP_AT=3 DELIVER_TIME_JUMP_SECONDS=31536000 \
    DELIVER_SCRIPT=crates/fuzz-diff/fixtures/feegrant-prune.script \
    DELIVER_SCRIPT_REQUIRE=crates/fuzz-diff/fixtures/feegrant-prune.expected.json -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 4 0 17386
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "send-authz-$scen" GO_APPD="$A" \
    DELIVER_SCRIPT=crates/fuzz-diff/fixtures/authz-boundaries.script \
    DELIVER_SCRIPT_REQUIRE=crates/fuzz-diff/fixtures/authz-boundaries.expected.json -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 28 1 17362
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "ica-module-query-safe-$scen" GO_APPD="$A" \
    DELIVER_SCRIPT=crates/fuzz-diff/fixtures/ica-module-query-safe.script \
    DELIVER_SCRIPT_REQUIRE=crates/fuzz-diff/fixtures/ica-module-query-safe.expected.json -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 4 0 17390
done
# Every registered message type tripped by governance: nested messages and
# proposal payloads of those types reach the router's circuit check.
for scen in gov v9-gov; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "circuit-trip-all-$scen" GO_APPD="$A" DELIVER_GOVPASS=1 DELIVER_CIRCUIT_TRIP_ALL=1 \
    DELIVER_GOV_REQUIRE=/cosmos.circuit.v1.MsgTripCircuitBreaker -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 80 8 41
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "authz-grant-validation-$scen" GO_APPD="$A" \
    DELIVER_SCRIPT=crates/fuzz-diff/fixtures/authz-grant-validation.script \
    DELIVER_SCRIPT_REQUIRE=crates/fuzz-diff/fixtures/authz-grant-validation.expected.json -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 5 1 9173
done
# Non-IBC circuit-breaker, handler and governed error outcomes
# (script_fixtures.rs, governed_fixtures.rs),
# at app version 10 and, through the upgrade scenario, at app version 11.
F=crates/fuzz-diff/fixtures
for v in v10 v11; do
  case $v in
    v10) C=(GO_APPD="$V10"); CS=gov; HS=authz-feegrant; SUF= ;;
    v11) C=(GO_APPD="$V10" GO_APPD_NEXT="$V11"); CS=upgrade; HS=upgrade; SUF=-v11 ;;
  esac
  run "circuit-breaker-boundaries-$v" "${C[@]}" DELIVER_GOVPASS=1 DELIVER_SCRIPT_AT=4 \
    DELIVER_TIME_JUMP_AT=5 DELIVER_TIME_JUMP_SECONDS=3600 \
    DELIVER_SCRIPT="$F/circuit-breaker-boundaries$SUF.script" \
    DELIVER_SCRIPT_REQUIRE="$F/circuit-breaker-boundaries$SUF.expected.json" -- \
    crates/fuzz-diff/deliver-diff.sh "$CS" 13 0 17392
  run "handler-boundaries-$v" "${C[@]}" \
    DELIVER_SCRIPT="$F/handler-boundaries$SUF.script" \
    DELIVER_SCRIPT_REQUIRE="$F/handler-boundaries$SUF.expected.json" -- \
    crates/fuzz-diff/deliver-diff.sh "$HS" 12 0 17391
  # Proposal-only errors, send-disabled denoms, slashed validators, legacy
  # content and recovered panics (governed_fixtures.rs).
  run "governed-boundaries-$v" "${C[@]}" DELIVER_GOVPASS=1 DELIVER_SCRIPT_AT=4 \
    DELIVER_TIME_JUMP_AT=5 DELIVER_TIME_JUMP_SECONDS=90000 \
    DELIVER_SCRIPT="$F/governed-boundaries$SUF.script" \
    DELIVER_SCRIPT_REQUIRE="$F/governed-boundaries$SUF.expected.json" -- \
    crates/fuzz-diff/deliver-diff.sh "$CS" 12 0 17393
  # Voting power held by a fuzz validator, a partial double-sign slash,
  # expired grants left after BeginBlock's pruning and a scripted vesting
  # account (power_fixtures.rs).
  run "power-boundaries-$v" "${C[@]}" DELIVER_GOVPASS=1 DELIVER_SCRIPT_AT=1 \
    DELIVER_TIME_JUMP_AT=2 DELIVER_TIME_JUMP_SECONDS=90000 \
    DELIVER_SCRIPT="$F/power-boundaries$SUF.script" \
    DELIVER_SCRIPT_REQUIRE="$F/power-boundaries$SUF.expected.json" -- \
    crates/fuzz-diff/deliver-diff.sh "$CS" 12 0 17393
  # A scripted Hyperlane mailbox, ISM, hook and token layout, and fibre
  # escrows in its synthetic denom (hyperlane_fixtures.rs).
  run "hyperlane-boundaries-$v" "${C[@]}" DELIVER_SCRIPT_AT=1 \
    DELIVER_SCRIPT="$F/hyperlane-boundaries$SUF.script" \
    DELIVER_SCRIPT_REQUIRE="$F/hyperlane-boundaries$SUF.expected.json" -- \
    crates/fuzz-diff/deliver-diff.sh "$CS" 12 0 17393
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in
    v9-*) A=$V9; SCRIPT=crates/fuzz-diff/fixtures/stake-authz-boundaries-v9.script ;;
    *) A=$V10; SCRIPT=crates/fuzz-diff/fixtures/stake-authz-boundaries.script ;;
  esac
  run "stake-authz-$scen" GO_APPD="$A" \
    DELIVER_SCRIPT="$SCRIPT" \
    DELIVER_SCRIPT_REQUIRE=crates/fuzz-diff/fixtures/stake-authz-boundaries.expected.json -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 21 1 17362
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "unbonded-redelegation-rollback-$scen" GO_APPD="$A" \
    DELIVER_UNBONDED_REDELEGATION_ROLLBACK_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 4 0 17381
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "gov-params-rejections-$scen" GO_APPD="$A" \
    DELIVER_GOV_PARAMS_REJECTION_REQUIRE=1 DELIVER_TIME_JUMP_AT=4 \
    DELIVER_TIME_JUMP_SECONDS=3600 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 6 0 17382
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "gov-handler-rejections-$scen" GO_APPD="$A" \
    DELIVER_GOV_HANDLER_REJECTION_REQUIRE=1 DELIVER_TIME_JUMP_AT=4 \
    DELIVER_TIME_JUMP_SECONDS=3600 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 6 0 17383
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "validator-removal-rewards-$scen" GO_APPD="$A" \
    DELIVER_VALIDATOR_REMOVAL_REWARDS_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 5 0 17379
done
for scen in staking-lifecycle v9-staking; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "create-validator-pubkey-types-$scen" GO_APPD="$A" \
    DELIVER_SCRIPT=crates/fuzz-diff/fixtures/create-validator-pubkey-types.script \
    DELIVER_SCRIPT_REQUIRE=crates/fuzz-diff/fixtures/create-validator-pubkey-types.expected.json -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 7 0 17367
done
for scen in staking-lifecycle v9-staking; do
  case $scen in
    v9-*) A=$V9; SCRIPT=crates/fuzz-diff/fixtures/stake-authz-operations-v9.script ;;
    *) A=$V10; SCRIPT=crates/fuzz-diff/fixtures/stake-authz-operations.script ;;
  esac
  run "stake-authz-operations-$scen" GO_APPD="$A" \
    DELIVER_SCRIPT="$SCRIPT" \
    DELIVER_SCRIPT_REQUIRE=crates/fuzz-diff/fixtures/stake-authz-operations.expected.json -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 18 0 17367
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "direct-aux-$scen" GO_APPD="$A" DELIVER_DIRECT_AUX_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 2 0 17369
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "malformed-multisig-$scen" GO_APPD="$A" \
    DELIVER_MALFORMED_MULTISIG_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 4 0 17370
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "zero-threshold-multisig-$scen" GO_APPD="$A" \
    DELIVER_ZERO_THRESHOLD_MULTISIG_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 3 0 17371
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "p256-$scen" GO_APPD="$A" DELIVER_P256_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 7 0 17372
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "pubkey-rejection-$scen" GO_APPD="$A" \
    DELIVER_PUBKEY_REJECTION_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 7 0 17373
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "upgrade-plan-$scen" GO_APPD="$A" \
    DELIVER_UPGRADE_PLAN_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 240 0 17374
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "upgrade-halt-$scen" GO_APPD="$A" \
    DELIVER_UPGRADE_HALT_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 80 0 17375
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "upgrade-skip-$scen" GO_APPD="$A" \
    DELIVER_UPGRADE_SKIP_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 80 0 17376
done
run "upgrade-restart-v9-authz-feegrant" GO_APPD="$V9" GO_APPD_NEXT="$V10" \
  DELIVER_UPGRADE_RESTART_REQUIRE=1 -- \
  crates/fuzz-diff/deliver-diff.sh v9-authz-feegrant 82 0 17377
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "pfm-metadata-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_IBC_PFM_METADATA_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" "$BLOCKS" 8 8083
done
# Proof-content mutations (crates/fuzz-diff/src/ibcproof.rs) at app versions
# 9, 10 and 11: every catalogue case must finalize as required.
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "ibc-proof-mutations-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_IBC_PROOF_MUTATIONS_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 300 0 8085
done
run "ibc-proof-mutations-v11-upgrade" GO_APPD="$V10" GO_APPD_NEXT="$V11" DELIVER_IBC=1 \
  DELIVER_IBC_PROOF_MUTATIONS_REQUIRE=1 -- crates/fuzz-diff/deliver-diff.sh upgrade 300 0 8085
# Light-client, client-message, solo machine and handshake cases
# (crates/fuzz-diff/src/ibcclient.rs) at app versions 9, 10 and 11.
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "ibc-client-mutations-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_IBC_CLIENT_MUTATIONS_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 480 0 8086
done
run "ibc-client-mutations-v11-upgrade" GO_APPD="$V10" GO_APPD_NEXT="$V11" DELIVER_IBC=1 \
  DELIVER_IBC_CLIENT_MUTATIONS_REQUIRE=1 -- crates/fuzz-diff/deliver-diff.sh upgrade 480 0 8086
# Client recovery and allowed-client proposals, then a localhost channel
# handshake and packets (ibc_governed_fixtures.rs) at app versions 9, 10
# and 11.
for scen in v9-gov gov upgrade; do
  case $scen in
    v9-*) C=(GO_APPD="$V9") ;;
    gov) C=(GO_APPD="$V10") ;;
    *) C=(GO_APPD="$V10" GO_APPD_NEXT="$V11") ;;
  esac
  run "ibc-governed-boundaries-$scen" "${C[@]}" DELIVER_GOVPASS=1 DELIVER_SCRIPT_AT=4 \
    DELIVER_TIME_JUMP_AT=5,7 DELIVER_TIME_JUMP_SECONDS=31536000,90000 \
    DELIVER_SCRIPT=crates/fuzz-diff/fixtures/ibc-governed-boundaries.script \
    DELIVER_SCRIPT_REQUIRE=crates/fuzz-diff/fixtures/ibc-governed-boundaries.expected.json -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 12 0 17394
done
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "upgrade-try-fast-forward-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_IBC_UPGRADE_TRY_FAST_FORWARD_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 120 0 18094
done
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "upgrade-open-flushcomplete-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_IBC_UPGRADE_OPEN_FLUSHCOMPLETE_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 120 0 18095
done
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "upgrade-timeout-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_IBC_UPGRADE_TIMEOUT_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 120 0 18091
done
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "upgrade-timeout-boundary-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_IBC_UPGRADE_TIMEOUT_BOUNDARY_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 120 0 18092
done
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "upgrade-confirm-timeout-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_IBC_UPGRADE_CONFIRM_TIMEOUT_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 120 0 18093
done
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "ica-encodings-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_IBC_ICA_ENCODINGS_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 300 8 8083
done
for scen in ibc v9-ibc; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "ica-order-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_IBC_ICA_ORDER_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 300 8 8083
done
for scen in ibc v9-ibc; do
  case $scen in
    v9-*) A=$V9; SCRIPT=crates/fuzz-diff/fixtures/transfer-authz-boundaries-v9.script ;;
    *) A=$V10; SCRIPT=crates/fuzz-diff/fixtures/transfer-authz-boundaries.script ;;
  esac
  run "transfer-authz-$scen" GO_APPD="$A" DELIVER_IBC=1 \
    DELIVER_SCRIPT="$SCRIPT" DELIVER_SCRIPT_AT=60 \
    DELIVER_SCRIPT_REQUIRE=crates/fuzz-diff/fixtures/transfer-authz-boundaries.expected.json \
    DELIVER_TRANSFER_AUTHZ_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 88 0 17368
done
for scen in evidence v9-authz-feegrant; do
  case $scen in
    v9-*)
      A=$V9
      SCRIPT=crates/fuzz-diff/fixtures/evidence-submit-boundaries-v9.script
      EXPECT=crates/fuzz-diff/fixtures/evidence-submit-boundaries-v9.expected.json
      N=2
      ;;
    *)
      A=$V10
      SCRIPT=crates/fuzz-diff/fixtures/evidence-submit-boundaries.script
      EXPECT=crates/fuzz-diff/fixtures/evidence-submit-boundaries.expected.json
      N=3
      ;;
  esac
  run "evidence-submit-$scen" GO_APPD="$A" \
    DELIVER_SCRIPT="$SCRIPT" DELIVER_SCRIPT_REQUIRE="$EXPECT" -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" "$N" 1 17362
done
for scen in evidence v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "evidence-validation-$scen" GO_APPD="$A" \
    DELIVER_SCRIPT=crates/fuzz-diff/fixtures/evidence-validation-boundaries.script \
    DELIVER_SCRIPT_REQUIRE=crates/fuzz-diff/fixtures/evidence-validation-boundaries.expected.json -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 7 1 17363
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "evidence-stale-$scen" GO_APPD="$A" DELIVER_EVIDENCE_REQUIRE=stale -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 4 0 17364
done
run "evidence-removed-validator-authz-feegrant" GO_APPD="$V10" \
  DELIVER_EVIDENCE_REQUIRE=removed-validator -- \
  crates/fuzz-diff/deliver-diff.sh authz-feegrant 1 0 17365
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "never-bonded-unjail-$scen" GO_APPD="$A" \
    DELIVER_NEVER_BONDED_UNJAIL_REQUIRE=1 -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 5 0 17378
done
for scen in staking-lifecycle v9-staking; do
  case $scen in
    v9-*)
      A=$V9
      SCRIPT=crates/fuzz-diff/fixtures/stake-slash-lifecycle-v9.script
      EXPECT=crates/fuzz-diff/fixtures/stake-slash-lifecycle-v9.expected.json
      ;;
    *)
      A=$V10
      SCRIPT=crates/fuzz-diff/fixtures/stake-slash-lifecycle.script
      EXPECT=crates/fuzz-diff/fixtures/stake-slash-lifecycle.expected.json
      ;;
  esac
  run "evidence-stake-lifecycle-$scen" GO_APPD="$A" \
    DELIVER_EVIDENCE_REQUIRE=stake-lifecycle DELIVER_SCRIPT="$SCRIPT" \
    DELIVER_SCRIPT_REQUIRE="$EXPECT" -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 8 0 17366
done
for scen in authz-feegrant v9-authz-feegrant; do
  case $scen in v9-*) A=$V9 ;; *) A=$V10 ;; esac
  run "zero-double-sign-slash-$scen" GO_APPD="$A" \
    DELIVER_EVIDENCE_REQUIRE=zero-double-sign-slash -- \
    crates/fuzz-diff/deliver-diff.sh "$scen" 3 0 17380
done
for s in 1 2 3 4; do
  run "upgrade-$s" GO_APPD="$V9" GO_APPD_NEXT="$V10" DELIVER_UPGRADE=$((10 + s * 5)) DELIVER_IBC=1 DELIVER_HL=1 \
    DELIVER_WIRE=1 DELIVER_SWEEP=1 DELIVER_RECHECK=1 -- crates/fuzz-diff/deliver-diff.sh v9-upgrade "$BLOCKS" 6 "$s"
done
run "deliver-upgrade" GO_APPD="$V10" DELIVER_REPLAY_STOP=signal DELIVER_IBC=1 -- \
  crates/fuzz-diff/deliver-diff.sh upgrade "$BLOCKS" 8 1
"${CARGO[@]}" llvm-cov report --release --lcov --output-path "$OUT/lcov.info" || exit 1
"${CARGO[@]}" llvm-cov report --release --summary-only >"$OUT/summary.txt" || exit 1
"${CARGO[@]}" llvm-cov report --release --json --output-path "$OUT/llvm.json" || exit 1
if [ "${COVERAGE_BRANCH:-0}" = 1 ]; then
  python3 crates/fuzz-diff/branch-report.py "$OUT/llvm.json" --out "$OUT/branches.json" || exit 1
fi
echo "wrote $OUT/lcov.info and $OUT/summary.txt"
exit "$FAILED"
