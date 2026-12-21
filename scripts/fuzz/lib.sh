#!/usr/bin/env bash
# Helpers for scripts/fuzz (sourced). Pure functions: no cargo, no network.

# fuzz_features MANIFEST: the names of all features of fuzz/Cargo.toml but
# `default`, comma-separated: one build with them compiles every target.
fuzz_features() {
  awk '
    /^\[features\]/ { on = 1; next }
    /^\[/ { on = 0 }
    on && /^[A-Za-z0-9_-]+[ \t]*=/ { sub(/[ \t]*=.*/, ""); if ($0 != "default") print }
  ' "$1" | paste -sd, -
}

# fuzz_targets MANIFEST: the `name` of each `[[bin]]`, one per line, sorted.
fuzz_targets() {
  awk '
    /^\[\[bin\]\]/ { on = 1; next }
    /^\[/ { on = 0 }
    on && /^name[ \t]*=/ { gsub(/^name[ \t]*=[ \t]*"|"[ \t]*$/, ""); print }
  ' "$1" | sort
}

# fuzz_valid_seconds N: a whole number of seconds from 1 to 86400.
fuzz_valid_seconds() {
  [[ $1 =~ ^[1-9][0-9]{0,4}$ ]] && (($1 <= 86400))
}

# fuzz_valid_vm_name NAME: <owner>-<session prefix>-fuzz-<YYYYMMDD>, at most
# 63 characters (the rule for cloud VMs of this project, so that a VM shows
# who owns it and if it is still needed).
fuzz_valid_vm_name() {
  ((${#1} <= 63)) && [[ $1 =~ ^[a-z][a-z0-9]*-[a-z0-9]+-fuzz-20[0-9]{6}$ ]]
}

# fuzz_vm_hours MINUTES: hours after which the VM deletes itself: the fuzz
# time plus 90 minutes for the build, the collection and a margin, rounded up.
fuzz_vm_hours() {
  echo $((($1 + 90 + 59) / 60))
}

# fuzz_hourly_usd MACHINE_TYPE: on-demand price for one hour in us-central1
# (December 2026), or nothing for a type that is not in the table.
fuzz_hourly_usd() {
  case $1 in
    n2-standard-16) echo 0.78 ;;
    n2-standard-32) echo 1.55 ;;
    n2-standard-48) echo 2.33 ;;
    n2-standard-64) echo 3.11 ;;
    *) ;;
  esac
}

# fuzz_cost_usd MACHINE_TYPE MINUTES: the price of MINUTES of that VM, with
# two decimals, or "unknown".
fuzz_cost_usd() {
  local rate
  rate=$(fuzz_hourly_usd "$1")
  if [[ -z $rate ]]; then echo unknown; else awk -v r="$rate" -v m="$2" 'BEGIN { printf "%.2f\n", r * m / 60 }'; fi
}

# --- consensus volume run (MILESTONES.md F1.7, consensus-cloud.sh) -----------

# fuzz_consensus_ops NIGHTLY_SH: the `c_*` ops of the nightly `consensus`
# job, comma-separated: the volume run checks exactly the ops nightly runs.
fuzz_consensus_ops() {
  sed -n 's/^ *OPS=\(c_[a-z0-9_,]*\)$/\1/p' "$1" | head -n 1
}

# fuzz_core_for_app APP_VERSION: the celestia-core release that
# conformance/fuzzoracle/v<APP_VERSION> pins (ADR 0012).
fuzz_core_for_app() {
  case $1 in
    11 | 10) echo v0.42.8 ;;
    9) echo v0.40.9 ;;
    *) return 1 ;;
  esac
}

# fuzz_valid_cfuzz_name NAME: <owner>-<session prefix>-cfuzz-<YYYYMMDD>; VM
# K of the run is named with fuzz_cfuzz_vm_name, which must stay at most 63
# characters for up to 99 VMs.
fuzz_valid_cfuzz_name() {
  ((${#1} <= 61)) && [[ $1 =~ ^[a-z][a-z0-9]*-[a-z0-9]+-cfuzz-20[0-9]{6}$ ]]
}

# fuzz_cfuzz_vm_name NAME K: <owner>-<session prefix>-cfuzz<K>-<YYYYMMDD>.
fuzz_cfuzz_vm_name() {
  echo "${1/-cfuzz-/-cfuzz$2-}"
}

# fuzz_consensus_shards OPS SHARDS_PER_OP INPUTS SEED VMS VM_INDEX|all:
# one line `op shard seed iters` per shard. Each op has SHARDS_PER_OP
# shards of ceil(INPUTS / SHARDS_PER_OP) inputs, so their sum reaches
# INPUTS. Shard g (counted over all ops) has seed SEED + g and runs on VM
# g mod VMS.
fuzz_consensus_shards() {
  local ops=$1 per=$2 inputs=$3 seed=$4 vms=$5 index=$6
  tr , '\n' <<<"$ops" | awk -v per="$per" -v n="$inputs" -v seed="$seed" -v vms="$vms" -v want="$index" '
    BEGIN { iters = int((n + per - 1) / per) }
    NF { for (k = 0; k < per; k++) { g = op * per + k
         if (want == "all" || g % vms == want) printf "%s %d %d %d\n", $1, k, seed + g, iters }
         op++ }'
}

# fuzz_consensus_cost OP: microseconds per input of one `fuzz-diff --ops OP`
# process at app version 11 when it runs alone. Measured on 2026-12-16 at
# 4abc8eb (a 4-vCPU cloud sandbox, 15 s per op, start-up included). The
# nightly `consensus` job on GitHub's runners is about 1.9 times faster
# (79 us per input for the 19-op mix against 152 us here). An op that is not
# in the table counts as the slowest one.
fuzz_consensus_cost() {
  case $1 in
    c_vote) echo 90 ;; c_proposal) echo 50 ;; c_header) echo 37 ;; c_block) echo 123 ;;
    c_commit) echo 525 ;; c_valset) echo 69 ;; c_valupd) echo 47 ;; c_params) echo 30 ;;
    c_evidence) echo 94 ;; c_partset) echo 77 ;; c_ed25519) echo 55 ;;
    c_ed25519_batch) echo 139 ;; c_ed25519_std) echo 56 ;; c_secp256k1) echo 97 ;;
    c_prop) echo 31 ;; c_secp256r1) echo 151 ;; c_ics23) echo 50 ;; c_groth16) echo 791 ;;
    c_vblock) echo 320 ;;
    # Measured on 2026-12-18 the same way (c_ed25519 measured 53 there).
    c_x25519) echo 84 ;; c_merlin) echo 40 ;;
    *) echo 791 ;;
  esac
}

# fuzz_consensus_hours OPS SHARDS_PER_OP INPUTS VMS JOBS SPEED: hours of
# fuzzing (setup not included) when each VM runs JOBS shards at a time and a
# shard runs at SPEED percent of fuzz_consensus_cost. It is the bound for
# list scheduling on the busiest VM: its work / JOBS + (1 - 1/JOBS) x its
# longest shard. Two decimals.
fuzz_consensus_hours() {
  local ops=$1 per=$2 inputs=$3 vms=$4 jobs=$5 speed=$6 op costs=''
  for op in ${ops//,/ }; do costs+="$op=$(fuzz_consensus_cost "$op") "; done
  fuzz_consensus_shards "$ops" "$per" "$inputs" 0 "$vms" all |
    awk -v costs="$costs" -v vms="$vms" -v jobs="$jobs" -v speed="$speed" '
      BEGIN { n = split(costs, c, " "); for (i = 1; i <= n; i++) { split(c[i], kv, "="); cost[kv[1]] = kv[2] } }
      { vm = (NR - 1) % vms; t = $4 * cost[$1] / 1e6 * 100 / speed
        work[vm] += t; if (t > longest[vm]) longest[vm] = t }
      END { for (vm in work) { h = (work[vm] / jobs + (1 - 1 / jobs) * longest[vm]) / 3600; if (h > max) max = h }
            printf "%.2f\n", max }'
}
