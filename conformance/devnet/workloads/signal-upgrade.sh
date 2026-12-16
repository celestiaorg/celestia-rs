#!/usr/bin/env bash
# Signalled upgrade to app version UPGRADE_TO, as mainnet upgrades: bank sends
# and a delegation under the running version, MsgSignalVersion UPGRADE_TO and
# MsgTryUpgrade, then transactions under the new version. Run with
# CHAIN_ID=test (signal upgrade delay of 3 blocks). The CLI on PATH must be
# the release of the running version. historical-multiplexer.sh sets
# UPGRADE_TO from the target oracle (conformance/mainnet-rpc/oracle.py).
set -euo pipefail
. "$(dirname "$0")/lib.sh"
UPGRADE_TO=${UPGRADE_TO:?set UPGRADE_TO to the app version to upgrade to}

VAL0=$(addr val0)
USER0=$(addr user0)

app_version() { curl -s "$RPC/abci_info" | json 'd["result"]["response"].get("app_version","0")'; }

tx val0 bank send "$VAL0" "$USER0" 1000utia
tx user0 bank send "$USER0" "$VAL0" 10utia
tx val0 staking delegate "$(valoper val0)" 1000000utia
echo "app version before: $(app_version)"

tx val0 signal signal "$UPGRADE_TO"
tx val0 signal try-upgrade
until [ "$(app_version)" = "$UPGRADE_TO" ]; do sleep 1; done
echo "app version $UPGRADE_TO at height $(height)"
wait_blocks 2

# Under the new version. The CLI of the previous release still signs these.
tx val0 bank send "$VAL0" "$USER0" 2000utia
tx user0 bank send "$USER0" "$VAL0" 20utia
tx val0 distribution withdraw-rewards "$(valoper val0)" --commission
echo "workload done"
