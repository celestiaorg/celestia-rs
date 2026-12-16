# ADR 0011 — One-day acceptance window and qualification roles

**Status:** Accepted (owner direction, 2026-12-11 America/Los_Angeles).
Supersedes the observation windows of ADR 0009. ADR 0008's scope and
evidence rules remain in effect, and so does ADR 0009's pull request workflow.
[ADR 0013](0013-twelve-hour-acceptance.md) replaces the 24-hour C1.1 window
with 12 hours.

## Context

The owner's Mac mini has run celestia-rs on Mainnet and Mocha for more than
a month (validator `celestia-rs` since 2026-10-19). The
[track record](../validator-track-record-2026-11-25.md) and the
[observation audits](../observation-window-audit-2026-11-10.md) contain no
app-hash disagreement. Those builds came from many source commits, so ADR
0008 counts them as history, not as candidate evidence.

## Decision

The owner replaces the three-day and three-night windows:

| Criterion | ADR 0009 | This ADR |
|---|---|---|
| C1.1 mainnet node on the candidate | Three consecutive days | **24 hours** at the tip on the frozen candidate, every app hash and tx result matching |
| C1.2 execution differentials | Three consecutive clean nights | **One** complete clean nightly run on the candidate |
| F1.2 no new consensus finding | Three consecutive clean nightly runs after the last fix | **One** complete clean nightly run on the candidate after the last fix |

The month-long Mainnet record on earlier commits is supporting evidence for
C1.1 and C1.5. It does not replace the 24-hour run on the candidate.

All other acceptance requirements stay. These include the exact candidate
commit, the finalized-transaction and per-operation input counts (F1.2's
1,000,000 finalized txs, F1.7's volume), coverage (F1.3), mainnet-shaped
state (F1.6), replay (F1.8) and re-pinning to the Go versions that Mainnet
runs (F1.10). On 2026-12-11 Mainnet ran celestia-app v11.0.0 and
celestia-core v0.38.17, so the candidate qualifies against v11.0.0. A
mismatch still requires a fix and a pinned regression. The fix restarts
the clean count of the affected harness on a new candidate.

## Qualification roles

- **Candidate.** Close the gaps that need code changes first. Then freeze
  one commit on a qualification branch and run every gate on it once.
- **F1.12 independent review.** The owner accepts a review by isolated
  agents that did not write the port. They review the full F1.12 scope
  against the pinned Go sources, and their findings are fixed or recorded
  in `docs/security.md`.
- **Live deployment.** The owner authorizes Claude to install the frozen
  candidate on the Mac's Mainnet node and validator for the 24-hour window.
  Never run two processes with the same signing key.
- **F1.11 upstream report.** The Cosmos disclosure policy requires private
  reports for core components. The owner files the gogoproto `jsonpb`
  report through the Cosmos Immunefi program, not as a public issue.
