# Deterministic simulation testing

The `dst` crate (`crates/dst`) runs real celestia-rs components on simulated
time and a simulated network. A seed controls every random choice, so the
same seed always gives the same run. When a seed finds a bug, the seed (or
the plan it generated) replays the bug exactly, on any machine.

## What it runs

The `cluster` simulation starts 1 to 7 validators. Each node runs the real
`ConsensusState`, block executor, block and state stores, mempool, a
file-backed privval, and an in-memory WAL. A crash loses the WAL writes that
were not synced. The application is a small deterministic hash chain over
the block's transactions.

A discrete-event scheduler delivers messages, fires consensus timeouts and
runs gossip ticks. The seed generates a **fault plan**:

| Fault | Plan field |
| --- | --- |
| Message loss, duplication, delay (which also reorders) | `net` |
| Timed network partitions | `partitions` |
| Crash, then restart from durable state | `crashes` |
| Clock skew per node (up to ±500 ms) | `skew_ms` |
| Equivocating validators (at most f), which double-sign prevotes | `byzantine` |
| Vote extensions from a height | `vote_extensions_height` |

Every partition and crash ends by `heal_ms`.

## Invariants

The run stops at the first violation:

| Kind | Check |
| --- | --- |
| `safety` | All nodes commit the same block id and app hash at each height. |
| `double-sign` | No honest validator signs two different blocks for one (height, round, type), across restarts. |
| `consensus-failure` | No node's state machine stops on an error. |
| `recovery` | Each restart (handshake, WAL open, start) succeeds. |
| `liveness` | After `heal_ms`, every node reaches the target height within `liveness_window_ms` (120 s). |
| `panic` | Nothing in the node panics. |

The runner also checks **determinism**: it runs a seed twice and compares
a digest of every event. A difference means state outside the seed (a wall
clock, an unseeded RNG, `HashMap` order, a global) reached the run, so its
failures would not replay.

## Use it

Each pull request runs `cargo test -p dst`: unit tests of the framework, a
3-seed sweep, a determinism check, and a planted bug that the checks must
find and the shrinker must minimise.

Sweep more seeds (a release build runs about 5 seeds per second):

```bash
cargo run --release -p dst -- sweep cluster --seeds 0..10000 --max-failures 5 --findings findings
```

A failure prints its seed, its plan, the last events and the commands to
replay and shrink it:

```bash
cargo run --release -p dst -- replay cluster --seed 1755
```

```bash
cargo run --release -p dst -- shrink cluster --seed 1755
```

`shrink` removes and weakens faults while the run still fails with the same
kind of violation, and prints a minimal plan. Replay a plan from JSON or a
file:

```bash
cargo run --release -p dst -- replay cluster --seed 1755 --plan @crates/dst/findings/cluster-1755-prevote-wait-stall.json
```

`DST_TRACE_TAIL=5000` keeps more events in the report. The trace has every
delivered message, timeout, crash, restart, step change and commit.

The nightly workflow sweeps seeds for 30 minutes from a new start seed each
night and uploads the findings.

## Add a simulation

Implement `dst::runner::Simulation` for the system:

- `plan(seed)`: generate a fault plan from a `SimRng` seeded by `seed`;
- `run(seed, plan)`: run the system on a `Scheduler`, check invariants as it
  goes, and record events in a `Trace`;
- `shrink(plan)`: return smaller plans (each with a smaller `weight`).

Then add it to `dispatch` in `crates/dst/src/main.rs`. Keep `run` a pure
function of `(seed, plan)`: take all randomness from `SimRng` and all time
from the scheduler. `runner::check_determinism` verifies this.

## Findings

| Seed | Kind | Status |
| --- | --- | --- |
| 1755, 2439 | `liveness` | Open. Pinned by `known_bug_prevote_wait_stall_after_restart_reproduces`. |

**Prevote-wait stall after a restart.** All three validators crash around
one height. On restart, validator 1 replays its own prevote from the WAL,
but not the proposal's block parts (`only_internal_wal` writes no peer
parts), so it waits in Propose. The last missing prevote arrives in that
step. That gives +2/3 prevotes for anything, but `addVote` enters
PrevoteWait only at step Prevote or later. When the parts arrive, the node
enters Prevote. Its vote is already in the vote set, so no vote is added and
no timeout is scheduled. The other validators wait in Precommit for its
precommit. No node has a timeout, so the chain halts. celestia-core v0.42.3
has the same `enterPrevote` and `addVote` logic.

## Relation to `consensus/tests/sim.rs`

`crates/tier-4-runtime/consensus/tests/sim.rs` has hand-written consensus
scenarios with targeted WAL faults (failed writes, torn tails, refused
starts). The `dst` crate generates fault plans from seeds, sweeps them, and
shrinks the failures. The two use the same components and the same
application model.
