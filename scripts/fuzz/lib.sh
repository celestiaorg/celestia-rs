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
