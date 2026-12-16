# Current-release RPC evidence

This directory is the evidence ledger for [#181](https://github.com/celestiaorg/celestia-rs/issues/181)
and its provider compatibility issues. It separates source declarations, historical
regression fixtures, and admitted current-release comparisons. **A green inventory
check does not establish provider readiness.**

## Target oracle

The target oracle for new captures is celestia-app v11.0.0 at
`58be8ae90d00518800df5506b3a1e988f009c1c6`, celestia-core v0.42.8 at
`aa1b5ebeec1b9b0c1392ea2b625ad8874ce4db21` and Cosmos SDK v0.52.12
([ADR 0012](../../docs/adr/0012-app-v11-0.md)). It runs app version 11, and its
API identity (ABCI `Info.version`) is `11.0.0`. `conformance/devnet/build-bins.sh`
builds it with Go 1.26.10, the toolchain of `conformance/fuzzoracle/v11/go.mod`.

`policy.json` `oracle` defines the target once. `oracle.py` reads it. The capture
scripts take the target from `oracle.py shell` and check builds and mainnet
observations with `oracle.py check-builds`, `check-app-build` and
`check-observation`; they do not repeat a version literal
(`tests/test_oracle_target.py` enforces this). To move to a later release,
change `policy.json` `oracle` and move the old identity to `historical_oracles`.

The retained evidence is **historical**. Every package in `scope-audit.json`
and the bounded baseline in [READINESS.md](READINESS.md) were captured against
celestia-app v10.5.0 at `6013e758d5dceb75827ad191c8d739d7c43cfa04`, celestia-core
v0.42.3 and Cosmos SDK v0.52.12, with Go 1.26.9 (the official multiplexer used
Go 1.26.6). `policy.json` `historical_oracles` keeps that identity, and
`scope-audit.json` and `readiness.json` name it in their `oracle` field. Their
verifiers still check the v10.5.0 receipts. Nothing is relabelled.
`readiness.py`, `scope_audit.py` and `coverage.py` say that the baseline is
historical until the packages are regenerated on the target.

When a capture script moved to the target, its original bytes stay in
`v10.5.0/sources/<repository path>`. The historical receipts bound those bytes,
so their hashes still verify. `oracle.historical_source()` resolves such a path.

### v11.0.0 RPC-visible changes

`policy.json` `oracle.target_deltas` lists the ADR 0012 changes that the suite
can see, and names the Rust source that implements each one. `coverage.py`
checks that each source still contains the implementation.

| Delta | Endpoint | Expectation |
| --- | --- | --- |
| App version 11 | `abci_info`, `status` | Identity: 11 on the oracle and on Rust |
| API identity `11.0.0` | `abci_info`, `GetNodeInfo` | Identity; core stays v0.42.8, build identity stays separate |
| Inclusion-proof querier bounds | `/custom/txInclusionProof`, `/custom/shareInclusionProof` (ABCI, Comet `abci_query`) | Go v11.0.0 capture; the module-closure request set sends the out-of-range, malformed and oversized cases |
| `TxStatusBatch` 20-id limit | `/celestia.core.v1.tx.Tx/TxStatusBatch` | Go v11.0.0 capture; the Comet-backed request set sends 21 ids |
| Custom inclusion-proof routes on Cosmos `ABCIQuery` | `/cosmos.base.tendermint.v1beta1.Service/ABCIQuery` | Known mismatch: Rust answers `PermissionDenied` (later v11.x commit `1336489d`); Go v11.0.0 serves them. Never normalize it to a match |

Recheck an active mainnet node before each fresh isolated capture. Record the
actual compiler; do not substitute the `go` language version from `go.mod` for
the binary's toolchain.

## Offline inventory and CI

From the repository root:

```sh
python3 -m unittest discover -s conformance/mainnet-rpc/tests -v
python3 conformance/mainnet-rpc/coverage.py --json /tmp/rpc-coverage.json
python3 conformance/mainnet-rpc/coverage.py --run-current
```

These commands perform no fresh network capture. The CI `rpc-evidence` job
validates the ledger and runs the exact regression selectors registered by
admitted current-release manifests. It rejects a selector that selects zero
tests. With no admitted manifests it explicitly reports zero current-release
regressions, not a parity pass. Existing workspace tests retain their separate
regression role.

`policy.json` identifies every remaining behavior area and issue, and lists
comparison policies, known mismatches and exclusions separately. The JSON
inventory enumerates:

- Comet URI, JSON-RPC and WebSocket declarations from `rpc/src/env.rs`, including
  the optional unsafe routes; subscriptions are WebSocket-only.
- Core gRPC handler paths from `rpc/src/grpc.rs`.
- Cosmos unary descriptor candidates from generated `services.rs` and REST
  binding candidates after the gateway's exclusion list.
- Both streaming reflection versions on both listener types as required
  registration checks, even when the unary method table cannot represent them.

A descriptor candidate is **not** proof that Go or the production RS listener
registers the service. A registration check may establish that a version or
service is intentionally absent; an unknown-service error is evidence to capture,
not permission to expose the service. For each endpoint, `unassessed_behaviors`
means the behavior's applicability and coverage still need review. It does not
assert every behavior applies to every endpoint. Case counts never imply branch
completeness.

The committed RPC v10.4.0 and query v9/v10.4 corpora remain regression-only.
The inventory records their original metadata and hashes and identifies missing
capture provenance instead of filling it with today's dependency versions.
`evidence-reviews.json` audits the merged v10.5 packages for #182 and #184-#188.
It hashes their available build receipts, inputs, capture sources, Go responses,
state receipts and exact regression source/selectors. The review validator also
requires every missing admission artifact to remain explicit. These records are
`not-admitted`: they appear in `reviewed_not_admitted` in the JSON report and do
not add cases or selectors to `current_evidence`.

The review found no package that satisfies the complete admission contract:

- #182 has pinned Go reflection transcripts and runtime replay, but no committed
  RS binary, matched-state receipt or RS response capture. Its two narrow
  normalizations and the upstream Go crash diagnostic remain explicit.
- #184 deliberately compares consensus field sets and scalar types while
  excluding asynchronous values; its own capture scope disclaims matched state.
- #185 reconstructs and checks the Go state before a live Rust Simulate test,
  but does not commit the Rust state/binary/responses and intentionally removes
  Go source frames from diagnostic text.
- #186 compares live Rust responses with committed Go URI, JSON-RPC, WebSocket
  and ABCI fixtures, but has no committed Rust capture or matched state. Its
  embedded release observation is not a complete raw status/ABCI observation.
- #187's partial BroadcastTx regressions use Rust fixtures and a local core
  stand-in, without a pinned Go capture or paired state.
- #188 has a strong Go four-transport populated-staking capture and committed
  Go state, but no Rust matched-state or response capture. Its proof and broader
  query gaps remain recorded by that fixture.

This audit does not infer missing identities from release tags, convert a live
test result into a committed response artifact, or turn schema/diagnostic checks
into exact comparisons. A later capture can replace a blocker with an admitted
manifest only by committing the corresponding evidence.

The later `live-tx-closure` package does replace the #187 blockers above. It
commits a paired real-listener Go/Rust capture, matched state, exact build and
source receipts, lifecycle cleanup evidence and an offline fail-closed verifier.
The older review row remains as the audit of the earlier partial package rather
than being rewritten as evidence it never contained.

The later `module-closure` package supplements #188 with all ten populated module
workloads, committed paired Rust responses, historical/error cases and identical
Go/Rust proof bytes with independent validity outcomes. `persistence/CLOSURE.md`
adds the four persistent profiles, reconnects, state sync and official-release
multiplexer history. The final candidate also has a fresh all-API soak. See
[the bounded completion record](READINESS.md) for the #181 acceptance mapping and
its retained operational conditions.

## Current behavior checklist and scoped CI gate

`scope-audit.json` separately indexes the merged evidence available at its exact
`audited_main` revision. The strict paired-response admission contract above is
unchanged. A scoped package is a record of what the capture and its
tests establish; it does not add an exact case or satisfy every branch of its
tracking issue. `scope_audit.py` requires the complete package/transport/selector
set and every issue #182–#192, including explicit remaining gaps for issues with
no merged current-release campaign.

| Issue | Current capture/test scope | Comparison limit |
| --- | --- | --- |
| #182 | Port-specific reflection streams and descriptors | Narrow ordering/whitespace normalization; upstream crash diagnostic excluded |
| #183 | #203 custom unary/streaming limits plus six actual Go/Rust quota, cancellation, slow-reader, compression, keepalive/setup-deadline and resource campaigns | Bounded local transport evidence with explicit unsupported settings and metadata/compression/keepalive deviations; unbounded load, two-hour SDK keepalive and physical-socket reuse excluded |
| #184 | Production identity and consensus schema | Build identity intentionally differs; asynchronous values unconstrained |
| #185 | Fourteen Simulate error/success/height cases | Go diagnostic source-frame deviation; paired runtime artifacts unrecorded |
| #186 | Public empty-envelope errors and reusable connections | Exact runtime replay with incomplete paired capture provenance |
| #187 | Paired 28-case live submission matrix and four lifecycle campaigns across Comet, core gRPC, Cosmos gRPC and REST, with representative bank, staking and BlobTx messages | Narrow wire/metadata normalizations, an explicit legacy nil/empty CheckTx allocation normalization, and one exact malformed-parser message difference; bounded local campaign excludes unbounded load and exhaustive message families |
| #188 | Ten fresh populated campaigns: 150,991 paired socket comparisons, 686 matched heights and 640 identical proof results | Narrow list/source-frame policies; 24 shared verifier rejections; exhaustive input/history enumeration excluded |
| #189 | Four persistent profiles, gRPC/REST error metadata, reconnects, two-way state sync and official current-release multiplexer history | Validator-first restart, shared simultaneous-start stall, retained blocks/responses, active-schema history and one empty-event-list allocation remain explicit |
| #190 | Focused actual-Go lifecycle capture composed with a 310-second five-node mixed soak and three Rust production regressions | Bounded local evidence with documented header/order/resource normalizations; TLS/proxy/external clients and exact matched-state payload parity excluded |
| #191 | REST height/POST plus Comet/proxy/TLS/framing packages | Acceptance covered with explicit native parser/TLS deviations and local-oracle/provider exclusions |
| #192 | Original soak plus final signed candidate: 312 seconds, 112 height advances, 960 provider operations | Explicit disabled scenarios and finite cutoff accounting; no exact paired response parity |

Run the scope gate independently:

```sh
python3 conformance/mainnet-rpc/scope_audit.py --verify
python3 conformance/mainnet-rpc/coverage.py --verify-scoped --json /tmp/rpc-coverage.json
```

The `rpc-evidence` CI job now runs the registered offline current-release
regressions for limits, WebSocket lifecycle, live transactions and their paired closure, populated staking and governance,
REST height/POST, Comet HTTP and the merged bounded provider soak. Their primary receipts are
hash-bound: they are frozen evidence. Documentation, verifiers and Rust sources are bound
by path only, because ordinary pull requests edit them; a Rust source must still
exist and define the named test function. The audit text (baseline, deviations,
provenance limits and remaining gaps) is checked for structure and is not
pinned by a hash. It runs no fresh network capture. The ordinary workspace test job
also executes the named Rust socket/production/proof regressions; the audit binds
their exact source files and function names without creating a second Rust
workspace build. A passing offline verifier confirms its stated captured
contract and provenance, not untested provider equivalence.

The scope audit records normalizations, demonstrated differences, exclusions and
missing provenance separately. In particular, the older query corpus still
contains its historical Simulate skip and stale gas-zero rationale. That retained
skip is not evidence of a current Simulate mismatch: the merged fresh14-case
contract is recorded separately. No source code or historical answer is silently
changed to erase this distinction.

## Fresh oracle selection and capture

Oracle selection is a separate, explicit read-only network operation:

```sh
python3 conformance/mainnet-rpc/observe-mainnet.py \
  --endpoint https://rpc.celestia.pops.one \
  --out /tmp/mainnet-observation.json
```

This records the raw `/status` and `/abci_info` bodies with hashes and time,
checks chain ID `celestia`, and refuses a version or app version different from
the target oracle. It does
not submit transactions or establish provider parity. If the active version
changes, review the release commit, dependencies, compiler, capture tooling and
policy before selecting a new oracle. Keep old evidence under its original
identity; do not relabel it. The capture must follow the observation within 24
hours; longer campaigns need a fresh observation before a new capture batch.

Run oracle and candidate nodes only in isolated local devnets. Use the same
genesis and workload, confirm chain ID, committed height and app hash, and record
requests and responses through real listeners. Capture statuses, stable headers,
metadata, frames and terminal errors as well as response bodies. Record failures
without inventing empty successful responses. Do not use public mainnet as the
transaction, malformed-input or resource-pressure test target.

Add a manifest to `policy.json`'s `current_evidence` list only after the
regression exists. Each manifest uses the following fields:

```json
{
  "oracle": {
    "celestia_app": "v11.0.0",
    "celestia_app_commit": "58be8ae90d00518800df5506b3a1e988f009c1c6",
    "celestia_core": "v0.42.8",
    "celestia_core_commit": "aa1b5ebeec1b9b0c1392ea2b625ad8874ce4db21",
    "cosmos_sdk": "v0.52.12",
    "cosmos_sdk_commit": "2dd23a60cf34c3ab90c8a4f15a7f35d9b2ac69b4",
    "compiler": "go1.26.10",
    "build_tags": []
  },
  "binary_sha256": {"go": "<SHA-256>", "rs": "<SHA-256>"},
  "inputs": {
    "genesis": {"path": "<repo-relative file>", "sha256": "<SHA-256>"},
    "workload": {"path": "<repo-relative file>", "sha256": "<SHA-256>"},
    "capture_source": {"path": "<repo-relative file>", "sha256": "<SHA-256>"},
    "mainnet_observation": {"path": "<repo-relative file>", "sha256": "<SHA-256>"}
  },
  "matched_state": {
    "go": {"chain_id": "<local chain>", "height": 20, "app_hash": "<64 hex digits>"},
    "rs": {"chain_id": "<same chain>", "height": 20, "app_hash": "<same hash>"}
  },
  "capture_command": "<reproducible isolated capture command>",
  "captured_at": "<ISO 8601 time with timezone>",
  "cases": [{
    "transport": "comet-uri",
    "endpoint": "status",
    "behavior": "runtime-identity",
    "comparison": "exact",
    "outcome": "exact",
    "request": {"path": "<request artifact>", "sha256": "<SHA-256>"},
    "go_response": {"path": "<complete Go response artifact>", "sha256": "<SHA-256>"},
    "rs_response": {"path": "<complete RS response artifact>", "sha256": "<SHA-256>"},
    "test": {"package": "rpc", "target": "<integration test>", "filter": "<exact test name>", "source": "<test source file>"}
  }]
}
```

The placeholders above are documentation, not valid evidence. Paths must resolve
to committed repository files; binary hashes record build identities without
committing binaries. Commit the capture source, public inputs and responses,
never private validator keys or local node databases. The capture command/source
must preserve all source and build flags needed to reproduce those binaries.
For non-exact cases use outcome `normalized`, `mismatch`, or `excluded`, record a
specific `reason`, and select a documented comparison policy. New semantic
normalizations need their own narrow policy and linked issue. Exact comparisons
may record mismatches; they must not be relabelled normalized successes.

## Regenerate the packages on a frozen candidate

Run this on the exact frozen candidate commit, on a host with Go, Cargo and
free loopback ports. All writes go to isolated local devnets. No step needs more
than 12 hours of wall-clock time: each capture is bounded by a fixed block
count, request inventory or run time (`SOAK_SECS`), and independent captures
run in parallel with distinct `DEVNET_PORT_OFFSET` values.

1. Build the target oracle and the candidate, and select the oracle. A capture
   must start within 24 hours of its observation; take a new one for each batch.

   ```sh
   eval "$(python3 conformance/mainnet-rpc/oracle.py shell)"   # v11.0.0 / v0.42.8
   export DEVNET_BIN=$PWD/target/devnet-bin-v11
   conformance/devnet/build-bins.sh                             # Go 1.26.10
   python3 conformance/mainnet-rpc/oracle.py check-builds "$DEVNET_BIN"
   cargo build --locked --release -p celestia-rs
   python3 conformance/mainnet-rpc/observe-mainnet.py \
     --endpoint https://rpc.celestia.pops.one --out "$PWD/target/mainnet-observation.json"
   export MAINNET_OBSERVATION=$PWD/target/mainnet-observation.json
   ```

2. Run the captures. These scripts take the target from `oracle.py` and refuse
   any other build or observation (`oracle.py check-capture` checks a new
   capture's observation and builds; without arguments each package's
   `verify.py` checks only its retained historical package). Fixture scenarios use the `v110-` prefix, so
   the `v105-` evidence stays in place.

   | Package | Command |
   | --- | --- |
   | runtime-identity (#184) | `python3 conformance/node-metadata/record.py --rpc <loopback Comet RPC> --binary "$DEVNET_BIN/celestia-appd" --genesis <genesis> --output <new file>` |
   | grpc-limits (#183) | `ORACLE_BIN=$DEVNET_BIN/celestia-appd OUT=<empty dir> conformance/grpc-limits/record.sh` |
   | grpc-lifecycle (#183) | `ORACLE_BIN=$DEVNET_BIN/celestia-appd CORE_BIN=$DEVNET_BIN/cometbft RS_BIN=... RS_BUILD_RECEIPT=... OUT=<empty dir> conformance/grpc-lifecycle/record.sh` (see its README) |
   | simulation (#185) | `APPD=$DEVNET_BIN/celestia-appd conformance/mainnet-rpc/simulation/record.sh <empty dir>` |
   | empty-query (#186) | `conformance/mainnet-rpc/empty-query/record.sh <empty dir>` (a Go-only v11.0.0 capture is in `v11.0.0/`) |
   | live-transactions (#187) | `conformance/mainnet-rpc/live-tx/record.sh` |
   | populated-staking, populated-governance (#188) | `conformance/mainnet-rpc/populated-staking/record.sh`, `conformance/mainnet-rpc/populated-governance/record.sh` |
   | populated-authz (#188) | `bash conformance/mainnet-rpc/populated-authz/record.sh` |
   | module-closure (#188) | `POPULATED_REQUESTS_BIN=... DEVNET_PORT_OFFSET=<per workload> conformance/mainnet-rpc/module-closure/record.sh <workload>` for each of the ten workloads in `module-closure/campaigns.json` |
   | persistent-provider-closure (#189) | `RS_BIN=target/release/celestia-rs RPC_PERSISTENCE_OUT=<new dir> bash conformance/devnet/rpc-persistence-closure.sh` |
   | provider-soak (#192) | `conformance/devnet/soak.sh` with `SOAK_PROVIDER_APIS=1 SOAK_SECS=300` and the other settings in the retained soak README |

   The recorders below use `target-node.sh` (one isolated loopback validator
   of the target, then the same state without CometBFT) and bind the new
   package to the target with `oracle.py write-receipt` (`receipt.json`:
   target identity, observation, build receipts, every artifact hash and a
   copy of each capture source). Their verifiers have a target mode that runs
   `oracle.py check-package` and then checks the package semantics; it never
   compares with the retained v10.5.0 package. Each run takes a few minutes.
   Set `ORACLE_BIN=$DEVNET_BIN/celestia-appd`, `MAINNET_OBSERVATION` and
   `OUT=<empty dir>`:

   | Package | Recorder | Target verifier |
   | --- | --- | --- |
   | rest-heights (#191) | `rest-boundaries/record.sh` | `rest-boundaries/verify.py --target <dir>` |
   | rest-post (#191) | `rest-post-boundaries/record.sh` | `rest-post-boundaries/verify.py --target <dir>` |
   | comet-http (#191) | `comet-http-boundaries/record.sh` | `comet-http-boundaries/verify_target.py <dir>` |
   | proxy-tls-framing (#191) | `proxy-tls-framing/record.sh` | `proxy-tls-framing/verify_target.py <dir>` |
   | websocket-lifecycle (#190) | `conformance/websocket-lifecycle/record.sh` | `conformance/websocket-lifecycle/verify.py --target <dir>` |
   | runtime-identity (#184) | `conformance/node-metadata/record.sh` (two loopback validators, for a peer) | `conformance/node-metadata/verify.py --target <dir>` |
   | grpc-reflection (#183) | `conformance/grpc-reflection/record.sh` | `conformance/grpc-reflection/verify.py --target <dir>` |

   `conformance/mainnet-rpc/live-tx/record.sh` (#187) also binds its new
   fixture, `conformance/fixtures/devnet/<label>-live-tx`, with a
   `receipt.json` and checks it with `live-tx/verify.py --target <dir>`. It
   needs only `MAINNET_OBSERVATION` and builds its own binaries.

   Go-only captures of these seven packages and of the simulation package are
   in `v11.0.0/` (see its README); the live-tx capture is
   `conformance/fixtures/devnet/v110-live-tx`. Two more pieces are target-aware but need
   a frozen Rust candidate and a longer run:
   `conformance/devnet/historical-multiplexer.sh` (the previous app version to
   the target under the official target multiplexer; check it with
   `conformance/devnet/verify-historical-multiplexer.py`) and the
   `live-tx-closure` verifier, which reads the oracle from the capture's
   receipts and fails closed until a reviewed semantic digest exists for the
   target release.

3. Commit each new package under a `v11.0.0/` (or `v110-`) path, register it in
   `scope_audit.py` `CONTRACTS` and `PACKAGE_ORACLES` (the oracle each package
   was captured against; `scope_audit.py` rejects a declared `oracle` that a
   package or its receipt does not match) and `scope-audit.json` with
   `"oracle": "v11.0.0"`, and set `readiness.json` `oracle` to `v11.0.0` only when every package is on
   the target. Keep the v10.5.0 packages as historical evidence. Then run the
   offline gates; each finishes in minutes:

   ```sh
   python3 -m unittest discover -s conformance/mainnet-rpc/tests -v
   python3 conformance/mainnet-rpc/readiness.py
   python3 conformance/mainnet-rpc/scope_audit.py --verify
   python3 conformance/mainnet-rpc/coverage.py --run-current --verify-scoped
   ```

   `readiness.py` reports `target_complete` only when the baseline oracle is the
   target.

## Provider readiness review

The bounded #181 investigation is complete under the evidence and conditions in
[READINESS.md](READINESS.md). This does not change the strict ledger claim below.

The ledger always reports readiness as not established. A maintainer must assess
complete behavior coverage and accepted deviations before changing that claim.
The review requires:

- Current oracle identity, reproducible input/capture provenance and actual Go/RS
  listener registration on every transport.
- Success/error contracts over populated state, including historical/proof and
  pagination branches, with committed-root and matched-height verification.
- Transaction admission/inclusion/failure, subscription lifecycle, default/custom
  operator limits, cancellation, bounded allocation and capacity recovery.
- Persistent restart/pruning/index/catch-up cases and narrow, explicit dynamic
  field and build-identity policies.
- Full relevant regression validation and a bounded all-API mixed-node soak with
  classified client failures, hashes, progress, resources and excluded scenarios.
- Each issue #182–#192 satisfied by reviewable evidence, and a distinction between
  local changes, merged code and released behavior.

Until then, green samples, source declarations and ledger validation remain
scoped evidence, not a promise of universal provider equivalence.
