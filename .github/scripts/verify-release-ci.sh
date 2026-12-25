#!/usr/bin/env bash
# Require the newest push run of this exact workflow on the release commit.
# A passing build, PR check or merge queue run cannot substitute for it.
set -euo pipefail
sha=$1
[[ $sha =~ ^[0-9a-f]{40}$ ]]
run=$(gh api "repos/$GITHUB_REPOSITORY/actions/workflows/ci.yml/runs?branch=main&event=push&head_sha=$sha&per_page=1" \
  --jq '.workflow_runs[0] | select(.conclusion == "success") | .head_sha')
if [[ $run != "$sha" ]]; then
  echo "::error::Missing successful CI push run for $sha on main"
  exit 1
fi
