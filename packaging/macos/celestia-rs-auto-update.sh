#!/usr/bin/env bash
# Deploys to each of this Mac's nodes the release its network's channel
# recommends (docs/releasing.md, "Release channels"), one node at a time,
# canary first (docs/operator-guide.md §8).
#
#   celestia-rs-auto-update.sh            # one pass; run hourly by launchd
#   DRY_RUN=1 celestia-rs-auto-update.sh  # build, but deploy nothing
#   celestia-rs-auto-update.sh check      # health-check every node, change nothing
#   celestia-rs-auto-update.sh watchdog   # restart a node stuck behind, unjail
#                                         # a jailed validator; run every minute
#
# One pass, for each release the nodes' channels name (a node's channel is
# its name: mocha, mainnet; CHANNEL_<name> overrides it):
#   1. Fetch the release tag and main into $SRC. Require a commit on main
#      with successful push CI. Skip the release if its nodes already run
#      it, the commit failed a deploy before, or its checks are incomplete.
#   2. Build it (`cargo build --release --locked --features bridge-p2p`) and check that the
#      binary reports that commit.
#   3. For each node in NODES order (Mocha first): keep the running binary
#      as <bin>.prev, swap the new one in atomically, restart the
#      LaunchDaemon, and wait until the node is caught up, has advanced
#      MIN_BLOCKS heights, matches the network's app hash and (for a
#      bonded validator) signs at least MIN_SIGNED of the SIGN_WINDOW
#      commits after it is back in consensus. On any failure: restore <bin>.prev, restart,
#      record the commit in $STATE/bad-commits and stop, so later nodes
#      never get it.
#   4. Between nodes, keep checking the canary for SOAK_SECS.
#
# Restarts use `sudo -n launchctl kickstart -k`, allowed without a
# password by packaging/macos/celestia-rs.sudoers. Exit 0 when nothing
# needed doing or the deploy succeeded, 1 when a deploy was rolled back,
# 2 when the pass could not run.
set -euo pipefail

CELESTIA_RS_DIR=${CELESTIA_RS_DIR:-$HOME/.celestia-rs}
SRC=${SRC:-$CELESTIA_RS_DIR/src}
BIN=${BIN:-$CELESTIA_RS_DIR/bin}
STATE=${STATE:-$CELESTIA_RS_DIR/auto-update}
REPO=${REPO:-celestiaorg/celestia-rs}
CHANNELS_URL=${CHANNELS_URL:-https://raw.githubusercontent.com/$REPO/release-channels/channels}
SOAK_SECS=${SOAK_SECS:-900}
MIN_BLOCKS=${MIN_BLOCKS:-20}
SIGN_WINDOW=${SIGN_WINDOW:-20}
MIN_SIGNED=${MIN_SIGNED:-15}
HEALTH_TIMEOUT=${HEALTH_TIMEOUT:-900}
HEALTH_POLL=${HEALTH_POLL:-5}
BUILD_JOBS=${BUILD_JOBS:-5}
DRY_RUN=${DRY_RUN:-0}
# watchdog: restart a node more than WATCHDOG_MAX_LAG blocks behind its
# reference RPC on WATCHDOG_STRIKES passes in a row, at most once per
# WATCHDOG_COOLDOWN seconds. A deploy lock older than WATCHDOG_LOCK_STALE
# seconds is from a killed pass and is ignored.
WATCHDOG_MAX_LAG=${WATCHDOG_MAX_LAG:-50}
WATCHDOG_STRIKES=${WATCHDOG_STRIKES:-3}
WATCHDOG_COOLDOWN=${WATCHDOG_COOLDOWN:-1800}
WATCHDOG_LOCK_STALE=${WATCHDOG_LOCK_STALE:-10800}
# watchdog: unjail the validator of a node in sync with its reference RPC
# when $UNJAIL_DIR/<name> exists. That file (mode 600) holds the keyring
# passphrase of UNJAIL_KEY; it is empty for an empty passphrase or a `test`
# keyring. At most one
# unjail tx per node per UNJAIL_COOLDOWN seconds.
UNJAIL_DIR=${UNJAIL_DIR:-$CELESTIA_RS_DIR/unjail}
UNJAIL_KEY=${UNJAIL_KEY:-operator}
UNJAIL_COOLDOWN=${UNJAIL_COOLDOWN:-600}

# name|launchd label|binary|local RPC|reference RPC
NODES=(
  "mocha|org.celestia.celestia-rs|$BIN/celestia-rs|http://127.0.0.1:26657|https://rpc.celestia-mocha.com"
  "mainnet|org.celestia.celestia-rs-mainnet|$BIN/celestia-rs-mainnet|http://127.0.0.1:26757|https://rpc.celestia.pops.one"
)

HERE=$(cd "$(dirname "$0")" && pwd)
# Next to this script when installed, packaging/ in the repo.
if [[ -z ${CHECK_APPHASH:-} ]]; then
  CHECK_APPHASH=$HERE/check-apphash.sh
  [[ -x $CHECK_APPHASH ]] || CHECK_APPHASH=$HERE/../check-apphash.sh
fi

log() { echo "$(date -u +%FT%TZ) $*"; }
die() { log "ERROR: $*"; exit 2; }

mkdir -p "$STATE"
HOLD=$STATE/qualification-hold-until
# During an authorized exact-candidate observation, pause deployments
# until the recorded Unix deadline. Watchdog and read-only `check` passes
# still run. A malformed hold fails closed; an expired hold auto-resumes.
if [[ -z ${1:-} && -f $HOLD ]]; then
  read -r hold_until <"$HOLD" || hold_until=
  # Bash arithmetic wraps values outside its signed integer range. Limit
  # Unix deadlines to ten digits so an overflowing value cannot bypass a
  # fail-closed hold (ten digits remains sufficient through 2286 UTC).
  [[ $hold_until =~ ^[0-9]{1,10}$ ]] || die "invalid qualification hold deadline"
  if (($(date +%s) < hold_until)); then
    log "qualification hold: deployments paused until $hold_until"
    exit 0
  fi
fi
touch "$STATE/bad-commits"
LOCK=$STATE/lock
# The watchdog only reads the lock, so a deploy never finds it held.
if [[ ${1:-} != watchdog ]]; then
  mkdir "$LOCK" 2>/dev/null || die "another pass holds $LOCK"
  trap 'rmdir "$LOCK"' EXIT
fi

binary_commit() { "$1" version --long 2>/dev/null | awk '/^commit:/ {print $2}'; }
binary_version() { "$1" version 2>/dev/null; }

rpc() { curl -fsS -m 10 "$1$2"; }
height() { rpc "$1" /status | jq -r '.result.sync_info.latest_block_height'; }

# Healthy: caught up, advancing, same app hash as the network and, if
# bonded, signing.
healthy() {
  local local_rpc=$1 ref=$2 start=$3 deadline=$((SECONDS + HEALTH_TIMEOUT)) st h from addr power signed
  while ((SECONDS < deadline)); do
    if st=$(rpc "$local_rpc" /status 2>/dev/null) &&
      [[ $(jq -r '.result.sync_info.catching_up' <<<"$st") == false ]] &&
      (($(jq -r '.result.sync_info.latest_block_height' <<<"$st") >= start + MIN_BLOCKS)); then
      break
    fi
    sleep "$HEALTH_POLL"
  done
  ((SECONDS < deadline)) || { log "not caught up and advancing after ${HEALTH_TIMEOUT}s"; return 1; }
  "$CHECK_APPHASH" "$local_rpc" "$ref" || return 1

  addr=$(jq -r '.result.validator_info.address' <<<"$st")
  power=$(jq -r '.result.validator_info.voting_power' <<<"$st")
  ((power > 0)) || return 0
  # Count only commits made after the node is back in consensus. A restart
  # misses the heights the node was down for and then block-synced (with
  # Mocha's ~3 s blocks and launchd's 30 s ThrottleInterval, ~12), which
  # says nothing about the new binary.
  from=$(jq -r '.result.sync_info.latest_block_height' <<<"$st")
  deadline=$((SECONDS + HEALTH_TIMEOUT))
  while h=$(height "$local_rpc" 2>/dev/null) || h=0; ((h < from + SIGN_WINDOW)); do
    ((SECONDS < deadline)) || { log "not advancing $SIGN_WINDOW heights after ${HEALTH_TIMEOUT}s"; return 1; }
    sleep "$HEALTH_POLL"
  done
  h=$((from + SIGN_WINDOW))
  signed=0
  for ((i = h - SIGN_WINDOW + 1; i <= h; i++)); do
    rpc "$local_rpc" "/commit?height=$i" |
      jq -e --arg a "$addr" 'any(.result.signed_header.commit.signatures[]; .validator_address == $a)' \
        >/dev/null && signed=$((signed + 1))
  done
  log "signed $signed of $SIGN_WINDOW commits from height $((from + 1))"
  ((signed >= MIN_SIGNED))
}

restart() { sudo -n /bin/launchctl kickstart -k "system/$1"; }

# Swap a binary atomically (a running process keeps its old inode).
swap_in() { cp "$1" "$2.new" && mv -f "$2.new" "$2"; }

# Runs a command with the keyring passphrase $1 on stdin, as typed at the
# prompt: a `file` keyring reads it (it may be empty), a `test` keyring
# never asks. (A set but empty CELESTIA_RS_KEYRING_PASSPHRASE would lock a
# `test` keyring.)
with_passphrase() {
  local pass=$1
  shift
  printf '%s\n' "$pass" | env -u CELESTIA_RS_KEYRING_PASSPHRASE "$@"
}

# Unjails the validator of node <name> (binary <bin>, home
# $CELESTIA_RS_DIR/<name>) if it is jailed and its jail period is over.
# The caller has checked that the node is in sync, so it signs again at
# once.
unjail() {
  local name=$1 bin=$2 home=$CELESTIA_RS_DIR/$1 sf=$STATE/watchdog/$1 pass valoper valcons info until now last
  [[ -f $UNJAIL_DIR/$name ]] || return 0
  pass=$(cat "$UNJAIL_DIR/$name")
  if [[ ! -s $sf.valoper ]]; then
    with_passphrase "$pass" "$bin" keys show "$UNJAIL_KEY" --bech val -a --home "$home" \
      >"$sf.valoper" 2>/dev/null || { rm -f "$sf.valoper"; log "$name: cannot read key $UNJAIL_KEY"; return 0; }
  fi
  valoper=$(cat "$sf.valoper")
  [[ $("$bin" query staking validator "$valoper" --home "$home" 2>/dev/null | jq -r '.validator.jailed') == true ]] ||
    return 0
  valcons=$("$bin" comet show-address --home "$home" 2>/dev/null) || return 0
  info=$("$bin" query slashing signing-info "$valcons" --home "$home" 2>/dev/null) || return 0
  if [[ $(jq -r '.val_signing_info.tombstoned' <<<"$info") == true ]]; then
    log "$name: tombstoned; it can never be unjailed"
    return 0
  fi
  # ISO 8601 UTC times compare as strings, to the second.
  until=$(jq -r '.val_signing_info.jailed_until' <<<"$info")
  [[ ${until:0:19} > $(date -u +%FT%T) ]] && return 0
  now=$(date +%s)
  last=$(cat "$sf.last-unjail" 2>/dev/null || echo 0)
  ((now - last >= UNJAIL_COOLDOWN)) || return 0
  echo "$now" >"$sf.last-unjail"
  log "$name: $valoper is jailed; sending unjail"
  if with_passphrase "$pass" "$bin" tx slashing unjail --from "$UNJAIL_KEY" --home "$home" \
    --wait --yes >>"$sf.unjail.log" 2>&1; then
    log "$name: unjailed"
  else
    log "$name: unjail failed (see $sf.unjail.log); next try after ${UNJAIL_COOLDOWN}s"
  fi
}

# After a network outage a running node catches up through consensus
# gossip, barely faster than the chain, so a few hours offline leave it
# hours behind and a validator jailed. A restart begins with block sync,
# which catches up in about a minute.
watchdog() {
  local n name label bin local_rpc ref sf st h rh lag strikes now last
  if [[ -d $LOCK ]] && (($(date +%s) - $(stat -f %m "$LOCK") < WATCHDOG_LOCK_STALE)); then
    return 0 # a deploy is restarting the nodes itself
  fi
  mkdir -p "$STATE/watchdog"
  for n in "${NODES[@]}"; do
    IFS='|' read -r name label bin local_rpc ref <<<"$n"
    sf=$STATE/watchdog/$name
    # A node that is down, or block-syncing already, is not ours to restart.
    st=$(rpc "$local_rpc" /status 2>/dev/null) || { rm -f "$sf.strikes"; continue; }
    h=$(jq -r '.result.sync_info.latest_block_height' <<<"$st")
    if [[ ! $h =~ ^[0-9]+$ || $(jq -r '.result.sync_info.catching_up' <<<"$st") == true ]]; then
      rm -f "$sf.strikes"
      continue
    fi
    rh=$(height "$ref" 2>/dev/null) || continue
    [[ $rh =~ ^[0-9]+$ ]] || continue
    lag=$((rh - h))
    if ((lag <= WATCHDOG_MAX_LAG)); then
      rm -f "$sf.strikes"
      unjail "$name" "$bin"
      continue
    fi
    strikes=$(($(cat "$sf.strikes" 2>/dev/null || echo 0) + 1))
    echo "$strikes" >"$sf.strikes"
    log "$name: $lag blocks behind $ref at height $h (strike $strikes of $WATCHDOG_STRIKES)"
    ((strikes >= WATCHDOG_STRIKES)) || continue
    now=$(date +%s)
    last=$(cat "$sf.last-restart" 2>/dev/null || echo 0)
    if ((now - last < WATCHDOG_COOLDOWN)); then
      log "$name: restarted $((now - last))s ago; next restart after ${WATCHDOG_COOLDOWN}s"
      continue
    fi
    log "$name: restarting $label to block-sync"
    restart "$label" || log "$name: restart of $label failed"
    echo "$now" >"$sf.last-restart"
    rm -f "$sf.strikes"
  done
}

if [[ ${1:-} == watchdog ]]; then
  watchdog
  exit 0
fi

if [[ ${1:-} == check ]]; then
  rc=0
  for n in "${NODES[@]}"; do
    IFS='|' read -r name _ bin local_rpc ref <<<"$n"
    h=$(height "$local_rpc") || { log "$name: not answering on $local_rpc"; rc=1; continue; }
    if healthy "$local_rpc" "$ref" "$((h - MIN_BLOCKS))"; then
      log "$name: healthy on $(binary_commit "$bin" | cut -c1-7) at height $h"
    else
      log "$name: UNHEALTHY"; rc=1
    fi
  done
  exit "$rc"
fi

# --- 1. what is there to deploy ---------------------------------------

# Each node's release, from its channel.
TAGS=()
for n in "${NODES[@]}"; do
  IFS='|' read -r name _ _ _ _ <<<"$n"
  var=CHANNEL_$name
  channel=${!var:-$name}
  [[ $channel =~ ^[a-z0-9-]+$ ]] || die "invalid channel for $name: $channel"
  tag=$(curl -fsS --connect-timeout 10 --max-time 30 "$CHANNELS_URL/$channel" | head -n 1 | tr -d '\r') ||
    die "cannot read channel $channel"
  [[ $tag =~ ^v[0-9]+\.[0-9]+\.[0-9]+(-[0-9A-Za-z.-]+)?$ ]] || die "channel $channel names an invalid release tag: $tag"
  TAGS+=("$tag")
done

# Require the ci-ok job from the successful ci.yml push on this commit.
# Match the check suite too, since other workflows can use the same job name.
# Reject truncated responses instead of ignoring checks on subsequent pages.
green_ci() {
  local sha=$1 api="https://api.github.com/repos/$REPO" runs suites
  runs=$(curl -fsS --connect-timeout 10 --max-time 30 \
    "$api/actions/workflows/ci.yml/runs?branch=main&event=push&head_sha=$sha&status=success&per_page=100") ||
    die "cannot query main CI for ${sha:0:7}"
  suites=$(jq -ce --arg sha "$sha" '
    select((.workflow_runs | type) == "array" and .total_count == (.workflow_runs | length)) |
    [.workflow_runs[] | select(.event == "push" and .head_branch == "main" and
      .head_sha == $sha and .status == "completed" and .conclusion == "success") |
      .check_suite_id | numbers]' <<<"$runs") || die "incomplete main CI results for ${sha:0:7}"
  runs=$(curl -fsS --connect-timeout 10 --max-time 30 "$api/commits/$sha/check-runs?per_page=100") ||
    die "cannot query checks for ${sha:0:7}"
  jq -e '(.check_runs | type) == "array" and .total_count == (.check_runs | length)' \
    <<<"$runs" >/dev/null || die "incomplete check results for ${sha:0:7}"
  jq -e --arg sha "$sha" --argjson suites "$suites" '
    all(.check_runs[]; .status == "completed" and (.conclusion | IN("success", "skipped", "neutral"))) and
    any(.check_runs[]; .name == "ci-ok" and .app.slug == "github-actions" and
      .head_sha == $sha and .conclusion == "success" and
      (.check_suite.id as $id | $suites | index($id) != null))' <<<"$runs" >/dev/null
}

# deploy TAG: steps 1-3 for the nodes whose channel names TAG. Returns 0
# when there is nothing to do or the deploy succeeded; exits 1 after a
# rollback, so no later release or node is touched.
deploy() {
local TAG=$1 SHA NEW stale=() targets=() i n name label bin local_rpc ref canary start
for i in "${!NODES[@]}"; do
  [[ ${TAGS[$i]} == "$TAG" ]] && targets+=("${NODES[$i]}")
done
[[ -d $SRC/.git ]] || git clone --quiet --no-checkout "https://github.com/$REPO.git" "$SRC"
git -C "$SRC" fetch --quiet --no-tags origin '+refs/heads/main:refs/remotes/origin/main' \
  "+refs/tags/$TAG:refs/celestia-rs/candidate" || die "cannot fetch main and $TAG"
SHA=$(git -C "$SRC" rev-parse --verify 'refs/celestia-rs/candidate^{commit}') || die "cannot resolve $TAG"
git -C "$SRC" merge-base --is-ancestor "$SHA" refs/remotes/origin/main ||
  die "$TAG is not a verified ancestor of main"

for n in "${targets[@]}"; do
  IFS='|' read -r name _ bin _ _ <<<"$n"
  [[ $(binary_commit "$bin") == "$SHA" && $(binary_version "$bin") == "${TAG#v}" ]] || stale+=("$name")
done
if ((${#stale[@]} == 0)); then
  log "up to date: $TAG (${SHA:0:7}) on its nodes"
  return 0
fi
if grep -qx "$SHA" "$STATE/bad-commits"; then
  log "skip ${SHA:0:7}: a deploy of it was rolled back before"
  return 0
fi

if ! green_ci "$SHA"; then
  log "skip ${SHA:0:7}: missing successful main push CI or some checks pending or failed"
  return 0
fi
log "deploy $TAG (${SHA:0:7}) to: ${stale[*]}"

# --- 2. build -----------------------------------------------------------

git -C "$SRC" checkout --quiet --detach "$SHA"
log "building"
# A daily release (v0.1.7 on a 0.1.0 crate) reports its version only when
# the build is told it (build.rs); a human release's tag is the crate
# version.
crate_version=$(sed -n 's/^version = "\(.*\)"$/\1/p' "$SRC/crates/tier-5-node/celestia-rs/Cargo.toml" | head -n 1)
release_version=""
[[ ${TAG#v} != "$crate_version" ]] && release_version=${TAG#v}
(cd "$SRC" && CELESTIA_RS_RELEASE_VERSION=$release_version nice -n 10 cargo build --quiet --release --locked -j "$BUILD_JOBS" -p celestia-rs --features bridge-p2p) ||
  die "build of ${SHA:0:7} failed"
NEW=$SRC/target/release/celestia-rs
[[ $(binary_commit "$NEW") == "$SHA" ]] || die "built binary does not report ${SHA:0:7}"
[[ $(binary_version "$NEW") == "${TAG#v}" ]] || die "built binary does not report release $TAG"

if [[ $DRY_RUN == 1 ]]; then
  log "DRY_RUN: built $TAG (${SHA:0:7}); would deploy to ${stale[*]}"
  return 0
fi

# --- 3. deploy ----------------------------------------------------------

canary=""
for n in "${targets[@]}"; do
  IFS='|' read -r name label bin local_rpc ref <<<"$n"
  [[ $(binary_commit "$bin") == "$SHA" && $(binary_version "$bin") == "${TAG#v}" ]] && continue

  # Soak the canary before touching the next node.
  if [[ -n $canary ]]; then
    IFS='|' read -r cname _ _ crpc cref <<<"$canary"
    log "soaking $cname for ${SOAK_SECS}s"
    end=$((SECONDS + SOAK_SECS))
    while ((SECONDS < end)); do
      sleep 60
      "$CHECK_APPHASH" "$crpc" "$cref" >/dev/null || {
        echo "$SHA" >>"$STATE/bad-commits"
        die "$cname app hash diverged during soak; ${SHA:0:7} marked bad, $name untouched"
      }
    done
  fi

  start=$(height "$local_rpc") || die "$name is not answering on $local_rpc; not deploying"
  log "$name: $(binary_commit "$bin" | cut -c1-7) -> ${SHA:0:7} at height $start"
  cp -p "$bin" "$bin.prev"
  swap_in "$NEW" "$bin"
  restart "$label"

  if healthy "$local_rpc" "$ref" "$start"; then
    log "$name: healthy on ${SHA:0:7}"
    canary=$n
    continue
  fi

  log "$name: unhealthy on ${SHA:0:7}; rolling back"
  echo "$SHA" >>"$STATE/bad-commits"
  swap_in "$bin.prev" "$bin"
  restart "$label"
  if healthy "$local_rpc" "$ref" "$(height "$local_rpc" 2>/dev/null || echo 0)"; then
    log "$name: rolled back to $(binary_commit "$bin" | cut -c1-7), healthy"
  else
    log "$name: STILL UNHEALTHY after rollback; needs a human"
  fi
  exit 1
done
log "done: $TAG (${SHA:0:7}) on ${stale[*]}"
}

# Each distinct release once, in NODES order (Mocha's first).
done_tags=" "
for tag in "${TAGS[@]}"; do
  [[ $done_tags == *" $tag "* ]] && continue
  done_tags+="$tag "
  deploy "$tag"
done
