# v11 patch release and v12 consensus gates

The final [celestia-app v11.0.0](https://github.com/celestiaorg/celestia-app/releases/tag/v11.0.0)
and the earlier tags `v11.0.0-corto` and `v11.0.0-mocha` resolve to
[`58be8ae90d00518800df5506b3a1e988f009c1c6`](https://github.com/celestiaorg/celestia-app/tree/58be8ae90d00518800df5506b3a1e988f009c1c6).
They are the v10 release line with the v11 emergency changes, rather than the
former v11 mainline rule set. This is the release assignment recorded by
[#385](https://github.com/celestiaorg/celestia-rs/issues/385#issuecomment-6930990079).

## Activation boundaries

`sdk::version::MAINLINE_RULES_FROM` is **12**. The SDK `is_v12` helper and
context-aware callers retain the executing-release override: an executing
binary can differ from the committed consensus version during an upgrade.

| Behavior | v11 patch | From v12 |
| --- | --- | --- |
| Seven unsupported ante messages (Go #8600) | Historical handler behavior | Rejected before the normal decorators |
| Blob params absent from module store (Go #8601) | Legacy subspace fallback | No legacy fallback |
| Gov failure reason (Go #8602) | Historical error text | Codespace and code |
| Signal version checks (Go #8599) | Header version, including historical zero-header behavior | Consensus app version; clear non-increasing reached upgrades |
| Strict transaction encoding (Rust #377, Go #8611 / SDK #214, `v0.53.8`) | Historical decoder | Strict decoder, once celestia-app #8611 merges |
| Packet-forward memos and error acknowledgements (Rust #387, Go #8683) | Historical middleware and error text | Celestia middleware fork `v8.2.1-celestia`, with its fixed error acknowledgement |
| Block message limits | 600 SDK messages | 300 SDK messages, 64 ZK proof messages, 2,048 ISM signatures |
| Additional SDK message gas | None | 20,000 for each message after the first |
| ISM signature recovery gas | None | 36,000 for each recovered key; the gas limit must cover each signature carried |
| Multisig ISM validators | No limit | At most 100, at creation and at verification |
| Packet-forward limits (Go #9019) | None | Timeout up to 24 hours and up to 10 retries |
| In-process account sequence (Go #8443, #8449) | Read the signer’s check-state sequence | After the first commit, return the greater of the committed sequence and one past the highest pending sequence. Simulation accounts for pending transactions on its discarded branch. |

The reference tag's ante chain, blob keeper, signal keeper, encoding config,
and absence of the mainline PFM/gov wrappers establish these exclusions.
Propagation limits and PrepareProposal panic recovery have no state-machine
activation gate and are unaffected.

## Actual v11 behavior

The tag includes Go #8618 (`app/frozen/frozen.go`) and #8621
(`app/upgrades.go`). The **v11 executable** activates frozen-account rules when the committed
consensus version reaches 11. Go removed these hooks from the v12 executable.
Only the exact chain IDs `celestia`, `mocha-5`, and `corto-1` have lists.

The three address files and recovery addresses are copied from that exact
commit. Their byte hashes and unique counts (41,963 / 3 / 3) are pinned in SDK
tests. The mainnet recovery address retains the tagged source's value; no
untagged address correction is inferred. Changing a list or destination needs
a separately versioned consensus rule.

Bank restrictions run after debiting and before crediting, matching the SDK
send-restriction boundary, including multisend and account-to-module routes.
Listed senders may pay only their chain's recovery address or fee collector.
Transaction caches retain normal rollback semantics on a rejected send.

The ante decorator runs after NestedMsg and before FibreLegacyEscrow. It caps
listed signers' fees at 1,000,000 utia; rejects listed fee granters; allows only
send, undelegate, reward withdrawal, and setting the recovery withdraw address;
checks nested authz signers; and rejects Fibre promises from listed escrows.
Reward withdrawals inspect the pre-transaction withdraw address, including
inside authz. The Fibre validation query also rejects promises that cannot
settle, using the version read from consensus state.

The `v11` handler runs module migrations, then sets Corto's unbonding duration
to 600 seconds. It leaves other chains and existing unbonding queue entries
unchanged. It does not reset fibre accounts, rewrite grants or fee allowances,
change withdraw addresses, or add stores. Those operations are not in the tag.

The runtime recognizes a completed v11 upgrade or an explicit v11 genesis.
A signalled consensus version alone leaves a restored v10 node on v10.
`celestia-rs start` and `celestia-rs follow` switch to the v11 release in
the same process: after the block that commits consensus version 11, when
the committed plan `v11` is due at the next height, the node records v11 as
the executing release and runs the upgrade block with the v11 handler. It
does not halt, and RPC stays up. The switch also happens when a node opens
its home at that height, so a node stopped at any point around the upgrade
restarts into the same state. `celestia-rs abci` keeps Go's behaviour: the
v10 execution halts at the upgrade block with `UPGRADE "v11" NEEDED` and
writes `upgrade-info.json`; on restart the runtime authenticates that file
against the committed next-height plan before recording the executing
release. A binary without the target release halts in every mode.

The in-process switch needs the signal: it compares the committed consensus
version with the plan. A governance plan `v11` without a signal leaves the
consensus version at 10, so `start` and `follow` also halt at the upgrade
block, with `plan v11 found without a signalled app version; restart the
node to run the bundled v11 release` after the `UPGRADE "v11" NEEDED`
error. A restart of the same binary authenticates the `upgrade-info.json`
it wrote and continues with v11. Mainnet upgrades from v4 are signalled.
Historical v9-to-v10 replay remains supported. New genesis defaults and the
existing v10 qualification target are unchanged.

## SDK inclusion-proof queries after the testnet tags

For executing releases 11 and later, the SDK's Tendermint `ABCIQuery`
service follows the v11.x backport at `1336489d9fed94210d06d4710404617efe0d8c57`.
It returns `PermissionDenied` for the two custom inclusion-proof routes.
Clients can use CometBFT's `tx`, `tx_search` and `prove_shares_v2` RPCs.
The Corto and Mocha binaries at `58be8ae9` predate this endpoint change.
Rust uses the executing release to select this service policy, including for
historical queries issued to a v11 node.

## Verification scope

`conformance/v11-frozen` generates decisions using the original tagged Go
decorator. Rust compares its error codes across versions, chain IDs, fees,
fee grants, authz messages and withdrawal destinations. This isolated oracle
does not measure store gas or prove whole-chain v11 app-hash equivalence.
Bank integration tests cover ordinary, module and multisend routes. Upgrade
tests cover Corto-only migration, unchanged version maps, authenticated
activation and persistence across restart. The synthetic chain's app and
block-sync tests cross the v11 upgrade in one process with Go's app hashes,
from state-sync-restored homes too, and restart into the same state after a
stop before or after the switch. The ABCI-mode test still halts where the
recorded Go v10 binary has no `v11` handler, and a plan this binary has no
release for halts in every mode.

### Known gap: v12 execution

The v12 rules are checked against Go only partly. The one Go reference is
the
[`v12-main-upgrade`](../conformance/fixtures/devnet/upgrade/v12-main-upgrade/README.md)
capture: Go v11.0.0 runs heights 1 to 5 and signals v12, and the untagged
celestia-app v12.x commit
[`15040cb9`](https://github.com/celestiaorg/celestia-app/tree/15040cb9577273cecd6fd8d05fc6b7cad78db932)
runs heights 6 and 7. `devnet-conformance` `v12_upgrade` requires every
app hash and the full FinalizeBlock responses from height 6 in three
modes: continuously, after a reopen before the upgrade block, and in
ABCI mode, where the v11 release halts at height 6 with
`UPGRADE "v12" NEEDED`, writes `upgrade-info.json`, and the reopened
node authenticates it and runs v12. A one-off run in
[`replay-43ba527`](evidence/replay-43ba527/README.md) extended an earlier
capture (celestia-app `bb3a9e52d`) to 1,000 empty v12 blocks.

- No celestia-app v12 release tag or release candidate exists yet
  for Mocha or mainnet (checked 2026-12-26). The v12 rules are pinned to
  the development commit `15040cb9`. When a tag appears, re-run the capture and the
  replay against it; each network's v12 release needs its own check.
- The chain covers the upgrade block and one more. There are no v12
  probe transactions like the v4 to v9 fixtures have, and no synthetic
  segment after v11.
- There is no Mocha data.

`celestia-rs start` and `celestia-rs follow` switch to the v12 rules
in-process when a chain signals v12, as they do for every earlier app
version. This is the owner's decision (2026-11-27): no extra opt-in gate.
`celestia-rs abci` halts for the binary swap, like Go. A rule that differs
from the network shows as an app-hash mismatch, which stops the node.

These tests provide implementation evidence, not a new release qualification
or permission to alter a live validator. The project milestones still require
candidate-bound replay and observation evidence.
