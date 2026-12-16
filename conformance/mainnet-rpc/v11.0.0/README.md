# Go v11.0.0 captures

## empty-query

A fresh capture of the #186 empty-query package against the target oracle
(celestia-app v11.0.0 at `58be8ae9`, celestia-core v0.42.8, Go 1.26.10, ledger
build from `conformance/devnet/build-bins.sh`). It was taken on 2026-12-16 with
`conformance/mainnet-rpc/empty-query/record.sh` at commit `f5586abc` of the
retargeting pull request, right after a mainnet `abci_info` that reported
`11.0.0` / app version 11. `sources/` keeps the exact capture sources that
`empty-query-meta.json` hashes.

The Go answers are byte-identical to the retained v10.5.0 answers except for
the dynamic `Date` and `X-Server-Time` headers, which the package already
excludes (`tests/test_empty_query_v11.py`). So the Rust regression that compares
Rust with the v10.5.0 answers also holds for v11.0.0. This capture is
Go-only: it does not name a frozen Rust candidate, and it is not yet a
registered `scope-audit.json` package.

## Target-recorder packages

These Go-only packages were captured on 2026-12-16 with the target-aware
recorders, against the same ledger build of the target oracle and right after
a mainnet observation of `11.0.0` / app version 11. Each directory has a
`receipt.json` from `oracle.py write-receipt` that binds the target identity,
the observation, the build receipt, every artifact hash and a copy of each
capture source under `sources/`.

| Directory | Recorder | Check | Go answers compared with v10.5.0 |
| --- | --- | --- | --- |
| `rest-heights/` | `rest-boundaries/record.sh` | `rest-boundaries/verify.py --target` | all 42 cases equal, apart from dynamic headers |
| `rest-post/` | `rest-post-boundaries/record.sh` | `rest-post-boundaries/verify.py --target` | all 82 cases equal, apart from dynamic headers |
| `comet-http/` | `comet-http-boundaries/record.sh` | `comet-http-boundaries/verify_target.py` | all 43 cases equal |
| `proxy-tls-framing/` | `proxy-tls-framing/record.sh` | `proxy-tls-framing/verify_target.py` | all 50 cases equal |
| `websocket-lifecycle/` | `conformance/websocket-lifecycle/record.sh` | `conformance/websocket-lifecycle/verify.py --target` | same lifecycle invariants |
| `node-metadata/` | `conformance/node-metadata/record.sh` | `conformance/node-metadata/verify.py --target` | same field sets; identity `11.0.0` / app version 11 |
| `grpc-reflection/` | `conformance/grpc-reflection/record.sh` | `conformance/grpc-reflection/verify.py --target` | same services, files and errors; two more limit sessions |

`grpc-reflection/app-limits.json.gz` has 14 sessions where v10.5.0 has 12:
two more extension enumerations also end with the send-limit error.

`conformance/fixtures/devnet/v110-live-tx` is the same kind of package for
live-transactions (#187): `live-tx/record.sh` wrote it with a `receipt.json`,
and `live-tx/verify.py --target` checks it. All 17 cases have the same
results as the retained `v105-live-tx`. The broadcasts started at height 13,
not 10.

`rest-post/` replays the public empty-devnet ABCI recording, so its chain state
keeps the app version of that recording (10); the software that answers is the
target release, and `go-state.json` records `11.0.0`.

## simulation

`simulation/` is a fresh run of `simulation/record.sh` (#185) on the target
oracle: 14 Simulate statuses over Cosmos gRPC after the same public empty-devnet
replay. `metadata.json` binds the inputs and outputs; `sources/` keeps the
exact capture sources it hashes. The 14 Go answers equal the retained v10.5.0
answers.

The Rust tests that read these captures are
`api-server` `target_go_rest_height_boundaries`, `rpc` `http_boundaries`
`target_*`, `rpc` `empty_query` and `devnet-conformance` `simulation_errors`
`target_*`, `querycorpus::net` `real_app_empty_query_matches_target_go_abci_frames`,
`celestia-rs` `runtime_metadata` (both fixtures) and
`target_live_transactions_match_rust_production_transports`, and
`grpc-reflection` `transport` `*_target_*`.
None of these packages names a frozen Rust candidate, and none is a registered
`scope-audit.json` package yet.
