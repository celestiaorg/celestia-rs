# ADR 0001 — Project direction (2026-10-14)

**Status:** Accepted. Supersedes the conflicting parts of
[`../specs/2026-05-14-celestia-rs-design.md`](../specs/2026-05-14-celestia-rs-design.md).
The observation windows and PR workflow below are superseded by
[`ADR 0009`](0009-three-night-acceptance.md) (2026-10-28).
The default pruning in the Storage row is superseded on 2026-11-30 (see
that row).

## Context

The top-level design was written in May 2026 against celestia-app v6. Upstream
has since shipped v7–v10 (v10.4.0 tagged 2026-10-01; it bumps celestia-core to
v0.42 and the celestia cosmos-sdk fork to v0.52.x, and adds `x/fibre`,
`x/valaddr`, `x/zkism`, `x/forwarding`). The owner re-stated the end goal and
answered a round of scoping questions; this ADR records the answers.

## End state

A Celestia **mainnet validator written in Rust** (state machine, consensus,
P2P, mempool, RPC), wire- and consensus-compatible with the Go
celestia-app/celestia-core validators, runnable on a **Mac Mini M4 (16 GB RAM,
512 GB SSD)**. Benchmarks against the Go implementation follow after mainnet
validation works.

## Decisions

| Topic | Decision |
|---|---|
| Consensus path | Rust app first, running behind Go celestia-core over ABCI++; then replace consensus, P2P and mempool with Rust. Go consensus is a stepping stone only. |
| Dependencies | Depend normally on common Rust crates, including protocol crates (`tendermint-proto`/`tendermint-rs`, `ibc-proto`/`ibc-rs`, `cosmos-sdk-proto`, `ics23`, …). Fork/vendor only when a crate diverges from Go behavior. **Celestia-specific logic lives in this repo**: NMT, rsmt2d, shares/square, blob, PrepareProposal/ProcessProposal, celestia modules. |
| History | Implement the **current mainnet app version** (and future upgrades). Bootstrap from state sync / trusted height. Genesis replay of v1…vN is a stretch goal, not required. |
| Go parity target | Whatever mainnet runs; bump the pinned Go versions on upgrades and port changes as discrete work items. |
| Strategy | **Early vertical slice.** Wire ABCI + app skeleton early, replay real blocks, let the first divergent app hash pick the next module/detail to port. |
| Differential oracle | A local Go `celestia-appd` devnet (built from module-proxy sources) produces blocks, app hashes and state exports; the Rust app must reproduce them byte-for-byte. Public mainnet RPC data is added when network policy allows. |
| Rollout | local mixed Rust+Go devnet → Arabica/Mocha full node → Mocha validator → mainnet full node → mainnet validator. |
| Signing | CometBFT-compatible local `priv_validator_key.json` / `priv_validator_state.json` with persistent double-sign guard. Remote signers are out of scope for now. |
| Storage | Validator-minimal pruning by default (512 GB SSD budget). No archival mode required. **Superseded 2026-11-30:** `pruning = "default"` means what it means in Go (keep the last 362,880 app-state versions, prune every 10 heights), so one `app.toml` gives the same behavior on celestia-rs and Go and benchmarks compare like with like. The validator-minimal policy stays available as `pruning = "custom"`, `pruning-keep-recent = "100"`, `pruning-interval = "1"` (operator guide §7). |
| Process | Go-generated fixtures and differential tests are **mandatory for consensus-critical code**. Short spec per milestone (no per-crate spec ceremony); coverage is a target, not a hard gate. |
| Overnight scope (2026-10-15) | If the network allows, go as far as a **Mocha validator** (local key, faucet funds, testnet tokens only; no mainnet keys). On a usage-limit hit, pause and auto-resume at the reset. When blocked on the network, work on performance tuning, release-build hardening (macOS aarch64, packaging, service files) and fuzzing of consensus-critical code. |
| M13/M14 (2026-10-16) | M13 passes after **24 hours** of clean Mocha validation (shortened from 72 hours the same day by the owner: a longer soak adds little signal) (no app-hash mismatch, no double-sign-guard refusal, missed blocks < 1%). The mainnet full node on the Mac waits until M13 passes (the cloud HTTPS follower covers mainnet execution meanwhile). Mainnet validation (M14) is decided later. Cloud work during the soak: remaining parity gaps, performance, long-run soak/chaos; Mac benchmarks (B1) after the soak. |
| Mainnet gate (2026-10-16) | Local-file consensus key signing is accepted for mainnet. The consensus-split risk is not: M14 starts only after F1 (consensus-split assurance, `MILESTONES.md`) meets every exit criterion. **Superseded 2026-10-19** by the next row for the first validator. |
| Mainnet canary (2026-10-19; acceptance window amended 2026-10-28) | M14 is a small-stake canary (stake near the active-set minimum): it starts after M13 and C1 (mainnet full node through the v10 upgrade and three days at v10, execution differentials nightly and clean for three consecutive nights, determinism of the Mac `dist` build, a fresh `deliver` campaign, operations). A small-stake Rust validator cannot fork or halt mainnet; F1 stays the gate for more than canary stake. |
| Workflow (amended 2026-10-28) | Open focused completed PRs ready for review, enable auto-merge, and let required CI control merging; do not push directly to `main` or bypass checks. Progress lives in `MILESTONES.md` + commit log; blockers go to `OPEN_QUESTIONS.md` and work continues on unblocked items using Go behavior as the default answer. |

## Consequences

- The "vendor tendermint-rs / ibc-rs / lumina" guidance in the May design is
  replaced by normal dependencies (lumina is Celestia-specific, so its
  functionality stays implemented in-repo, as it already is).
- Fixture generation moves from v6.4.10 to the current release line; existing
  v6 fixtures stay valid where the behavior is unchanged and are regenerated
  where it is not.
- The milestone table is re-ordered around the vertical slice (see
  `MILESTONES.md`).
