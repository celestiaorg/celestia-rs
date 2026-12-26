#!/usr/bin/env bash
# verify-release-ci.sh SHA [MINUTES]
#
# Require the newest push run of this exact workflow on the release commit.
# A passing build, PR check or merge queue run cannot substitute for it.
# Waits up to MINUTES (default 0) for a run that has not finished.
set -euo pipefail
sha=$1
minutes=${2:-0}
[[ $sha =~ ^[0-9a-f]{40}$ ]]
[[ $minutes =~ ^[0-9]+$ ]]
for ((left = minutes; ; left--)); do
  run=$(gh api "repos/$GITHUB_REPOSITORY/actions/workflows/ci.yml/runs?branch=main&event=push&head_sha=$sha&per_page=1" \
    --jq '.workflow_runs[0] // empty | "\(.head_sha) \(.status) \(.conclusion // "")"')
  [[ $run != "$sha completed success" ]] || exit 0
  # A finished run does not change by waiting, a pending one does.
  if [[ $run == *" completed "* ]] || ((left == 0)); then
    echo "::error::Missing successful CI push run for $sha on main (${run:-no run})"
    exit 1
  fi
  echo "waiting for CI on $sha (${run:-no run yet}, $left min left)"
  sleep 60
done
