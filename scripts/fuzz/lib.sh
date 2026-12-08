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
