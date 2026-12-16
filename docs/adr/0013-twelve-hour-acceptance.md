# ADR 0013 — Twelve-hour limit on elapsed-time criteria

**Status:** Accepted (owner direction, 2026-12-16 America/Los_Angeles).
Supersedes the 24-hour C1.1 window of ADR 0011. ADR 0008's scope and
evidence rules remain in effect, and so do ADR 0011's other decisions and
qualification roles.

## Context

ADR 0011 cut the mainnet observation window from three days to 24 hours.
The owner now caps every qualification criterion that needs elapsed time at
**12 hours**. No gate may need a test that runs for more than 12 hours of
wall-clock time.

The Mac's Mainnet validator has run celestia-rs since 2026-10-19 with no
app-hash disagreement in the
[track record](../validator-track-record-2026-11-25.md). The
[segmented mainnet replay](../evidence/mainnet-genesis-replay-2026-11-29/README.md)
executed every height from genesis to 16,301,725. That record is on earlier
commits, so it stays supporting evidence, as ADR 0011 says.

## Decision

| Criterion | ADR 0011 | This ADR |
|---|---|---|
| C1.1 mainnet node on the candidate | 24 hours at the tip | **12 hours** at the tip on the frozen candidate, every app hash and tx result matching |
| F1.8 (c) live mainnet record | Continuous from M13 until M14 starts | The C1.1 window: **12 hours** at the tip on the frozen candidate |
| C1.2 / F1.2 clean nightly run | One complete clean nightly run | Unchanged. Its jobs run in parallel with 2-hour budgets, so one nightly `fuzz-exec` run ends in less than 5 hours |
| F1.8 (a), (b) whole-era replays | Every height of the era | Unchanged in coverage. Run them in parallel segments joined at checkpoints, so that each campaign ends within 12 hours |

Volume, coverage and input-count criteria do not change: F1.2's 1,000,000
finalized transactions, F1.7's per-operation volume, F1.3's coverage, F1.6's
mainnet-shaped state and F1.8's height coverage. Reach them with parallel
jobs or VMs instead of a longer run.

`scripts/quality/observe_validator.py` now runs for 13 hours by default:
the 12-hour window and one hour of margin around its edges.

## Out of scope

- The M13 Mocha validator soak passed its 24-hour test on 2026-10-17. It is
  complete and is not rerun.
- Release-channel soak times (`docs/releasing.md`: 24 hours in `corto`,
  then 24 hours in `mocha`) control automatic updates for operators. They
  are not a qualification criterion, so this ADR does not change them.

## Consequences

A shorter window gives less evidence about faults that need a long time to
appear: slow memory growth, pruning and compaction cycles, snapshot
intervals and rare peer behaviour. The month-long Mainnet record on earlier
commits and the nightly and daily CI jobs stay the main evidence for those
faults. A finding in the 12-hour window still needs a fix, a pinned
regression and a new window on a new candidate.
