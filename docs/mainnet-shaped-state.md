# Mainnet-shaped state for the differential harnesses

Status: first slice (MILESTONES F1.6). This note records the design choice,
what the generated state contains, and its limits.

## Problem

`deliver` and `pp` (`crates/fuzz-diff`) drive the Go `celestia-appd` and the
Rust app over ABCI from a recorded devnet `InitChain`: one validator, a few
accounts, no IBC history. Mainnet has about 100 bonded and 200 jailed
validators, hundreds of thousands of delegations, tens of thousands of
unbonding delegations, hundreds of IBC clients and channels, vesting
accounts and slashed validators with fractional delegator shares. Code that
iterates or slashes this state never runs in the harnesses.

## Options

1. **A real Mainnet snapshot in both apps.** celestia-app v10.6.0 and v11.0.0
   have `in-place-testnet` (Cosmos SDK `InPlaceTestnetCreator`). It needs a
   synced Go node, and it is not the fork the exit criterion needs: it
   deletes every validator, the power index and the last-validator set, and
   adds one new validator. The delegations, unbonding entries, distribution
   records and signing infos of the deleted validators stay as orphans, so
   the result is not Mainnet-shaped and not a state the Go app reaches
   through normal execution. Also, the harnesses drive the apps through
   ABCI, where no consensus signature is checked: a vote is only an address
   and a power. Key replacement is therefore not needed. The harness can
   vote with Mainnet's own validator addresses, and it only needs funded
   accounts that it can sign transactions for.
2. **A synthetic, seeded genesis with Mainnet's counts.** Both apps load the
   same `InitChain` app state, generated from a seed. This works with the
   pinned Go binaries without a Mainnet node, and with every harness option
   (IBC mock, Hyperlane, governance, upgrade).

The first slice uses option 2. Option 1, done right, is the later step:
restore one Go state-sync snapshot of Mainnet into the Go app and (through
the existing Rust snapshot restore) into the Rust app. Then apply one
deterministic rewrite in both apps that funds the harness accounts. Equal
app hashes after the rewrite prove that both apps hold the same state.
After that, the harness votes with Mainnet's real validator addresses.

## What the generator does

`FUZZ_MAINNET=<scale>` (a number in (0, 1]) turns the mode on for
`deliver-diff.sh` and `pp-diff.sh`. `crates/fuzz-diff/src/mainnet.rs`
rewrites the app state of the recorded `InitChain` before either app sees
it:

- **Counts.** `crates/fuzz-diff/fixtures/mainnet-shape.json` holds Mainnet's
  counts at height 16,850,191 (2026-12-16): 302 validators (95 bonded,
  203 jailed), 310,592 delegations, 17,394 unbonding delegations,
  73 redelegations, 1,710,966 accounts, 183 IBC clients, 124 connections,
  711 channels, 7 governance proposals and 18 supply denominations. It also
  has one row per validator: tokens and its delegation, unbonding and
  redelegation counts. Public RPC `abci_query` calls with `count_total`
  supplied these numbers. The file has no addresses or keys.
- **Scale.** Accounts, delegations, unbonding delegations and vesting
  accounts are multiplied by the scale. Validators (with their real token
  amounts), redelegations, IBC objects and proposals always use Mainnet's
  counts.
- **Validators.** All validators enter genesis as unbonded, with the jailed
  flag from the row. The staking module then bonds the non-jailed validators
  with power in `InitChain`, as it does for `gentx` validators. This runs the
  distribution and slashing hooks in both apps. The devnet `gentx`
  validators become ordinary genesis validators, because the staking and
  genutil modules cannot both return validator updates. The request's
  validator list is cleared: the apps choose the set, and the Go app skips
  its request-versus-genesis check. About 15% of validators have a past
  slash: tokens are below shares, and delegator shares have 18-digit
  fractions.
- **Other state.** Unbonding entries (one to three for each record) and
  redelegations complete across one 21-day unbonding period. Because the
  harness moves block time forward in jumps of up to 15 days, entries mature
  during a run. The generator also adds: signing infos for jailed validators
  (10% tombstoned), IBC Tendermint clients (about one third within their
  trusting period), connections, transfer channels (85% open) with send,
  receive and ack sequences, in-flight commitments, acknowledgements and
  receipts, channel capabilities, 17 IBC voucher denominations, escrowed
  `utia`, continuous, delayed and periodic vesting accounts, 7 finished
  proposals, and a community pool with a fractional remainder. The bank
  supply is the sum of all balances, and the staking pools hold the sum of
  their tokens.
- **Seed.** The run seed is the generator seed, so each shard has a
  different state, and the same seed gives the same bytes.
- **Votes.** In `deliver`, the generated blocks' commits list every bonded
  genesis validator, not only the validators of the recording. Mainnet
  validators are sometimes absent and can receive evidence, as validators
  that fuzz transactions create can.

## Limits

- Distribution starts fresh: no outstanding rewards, accumulated commission
  or historical reward periods older than genesis. Only the community pool
  and the slashed exchange rates carry "years of rounding".
- Unbonding entries have creation height 0. A slash for a later infraction
  therefore does not reduce them. Unbonding validators (4 on Mainnet) are
  generated as jailed and unbonded.
- The number of vesting accounts was not counted (500 is an estimate), and
  vesting accounts do not delegate.
- IBC clients and channels have no real counterparty. Their roots and
  hashes are random, so no proof against them verifies. The harness's IBC
  mock still opens its own clients and channels next to them.
- Proposals are finished text proposals. No live deposits or votes remain,
  as on Mainnet today.
- Parameters are the devnet recording's, with the harness's usual overrides
  (for example a 600 s unbonding time for new unbondings).
- The devnet `gentx` is applied by hand: the generator debits the signer's
  self-delegation and fee, credits the fee collector, and sets the signer's
  sequence and public key. The recorded signer transactions then still
  succeed.
- At scale 1, the `InitChain` app state is about 0.6 GB, below the 2 GB ABCI
  frame limit of the pinned celestia-core. Both apps together then need
  more than 15 GB of memory (a 4-core, 15 GB machine ran out). Scale 0.25
  peaks at about 7 GB. Use a machine with at least 32 GB for scale 1, and
  raise `GOMEMLIMIT` (the diff scripts default to 1500 MiB).

## Measured runs

On one 4-core, 15 GB machine (2026-12-16), with the pinned Go binaries:

| Run | Scale | Blocks | Time | Mismatches |
| --- | --- | --- | --- | --- |
| `deliver empty`, IBC mock | 0.01 | 300 | 18 s | 0 |
| `deliver v9-empty`, IBC mock, governance | 0.05 | 300 | 54 s | 0 |
| `pp empty`, 40 mutations a height | 0.01 | 840 proposals | 5 s | 0 |
| `pp v9-empty`, 40 mutations a height | 0.05 | 840 proposals | 21 s | 0 |
| `deliver empty`, 3 parallel shards, IBC mock | 0.1 | 3 × 3,400 | 4–10 min each | 0 |
| `deliver v9-upgrade`, 3 runs, Hyperlane, IBC mock | 0.1 | 3 × 240 | about 95 s each | 0 |

- At scale 0.1 (57 MB app state, 303 validators, 31,104 delegations,
  171,399 accounts), `InitChain` and the replay take about 45 s. One shard
  alone runs at about 0.08 s a block; three shards on four cores run at
  about 0.165 s a block each.
- At scale 0.25 (136 MB) the setup takes about 85 s and a block about
  0.13 s.
- In each upgrade run, Go switched binaries from app version 9 to 10
  (at heights 43, 50 and 57) and every app hash after the switch was equal.
  `DELIVER_UPGRADE_SWITCH_REQUIRE=1` makes a run without the switch fail.

## The F1.6 exit within 12 hours

The exit asks for 10,000 generated blocks from mainnet-shaped state, and for
the v9 → v10 upgrade on that state with every store root equal (the app hash
is the root of all store roots). ADR 0013 limits each criterion to 12 hours
of wall-clock time. Each shard is an independent `deliver` run with its own
seed, and so its own generated state:

- **10,000 blocks.** At scale 0.1, three shards of 3,400 blocks each
  finished in at most 10 minutes on the machine above (10,200 blocks,
  0 mismatches). At scale 1, use a 32 GB (or larger) machine and 4 shards
  of 2,500 blocks. Even if a block is ten times slower than at scale 0.1
  (1.65 s), each shard takes about 70 minutes.
- **Upgrade.** Run `deliver v9-upgrade` with `FUZZ_MAINNET`,
  `DELIVER_UPGRADE_SWITCH_REQUIRE=1` and different `DELIVER_UPGRADE`
  heights. Each run takes minutes.
- **Nightly.** The `mainnet-<k>of<n>` job in `crates/fuzz-diff/nightly.sh`
  rotates through `deliver` and `pp` on `empty` and `v9-empty`, and the
  upgrade run, at `MAINNET_SCALE` (default 0.05).

For the exit, run these on the frozen release candidate. These runs use
synthetic state. The real Mainnet snapshot (option 1 above) is the next
step.
