# Vendored protobuf sources

Exact `.proto` sources for the versions celestia-app v10.4.0 pins, compiled
into prost bindings by `cargo xtask gen-proto` (pure-Rust `protox`, no
`protoc` needed). Generated code is committed under
`crates/tier-1-protocol-types/{celestia-core-proto,celestia-proto}/src/gen`.

| Dir | Source |
|---|---|
| `celestia-core/` | `celestiaorg/celestia-core` v0.42.3 |
| `cosmos-sdk/` | `celestiaorg/cosmos-sdk` v0.52.12 (minus orm/nft/group/app/autocli/reflection, depinject `module.proto`s, and its `tendermint/` copies — celestia-core's are authoritative) |
| `ibc-go/` | `celestiaorg/ibc-go/v8` v8.7.2 |
| `celestia-app/` | `celestiaorg/celestia-app/v10` v10.4.0 |
| `hyperlane-cosmos/` | `celestiaorg/hyperlane-cosmos` v1.3.0 |
| `packet-forward-middleware/` | `cosmos/ibc-apps/middleware/packet-forward-middleware/v8` v8.2.0 |
| `third_party/` | gogoproto, cosmos_proto, google/api, and `cosmos/ics23` proofs.proto reconstructed from the Go descriptor (mapped to the `ics23` crate) |

Local edits are marked `celestia-rs:` in the source:

- `cosmos/staking/v1beta1/authz.proto`: oneof `validators` → `policy`
  (prost name collision with the nested `Validators` message).

- `tendermint/consensus/wal.proto`: `LockInfo` and `WALMessage` field 5,
  `lock_info`, from celestia-core v0.43.2 (the consensus lock kept across a
  restart, #1028).

- Core ABCI and state `TimeoutInfo` include field 9, `dynamic_timeout_commit`, from celestia-core v0.43.0-rc1.

- `tendermint/abci/types.proto`: `BlockLimits`, `TxUsage`, `ResponseCheckTx`
  field 18, and field 7 of `ResponseInfo` and `ResponseFinalizeBlock`, from
  celestia-core v0.43.3. `ResponseCheckTx` fields 19 (`cosigners`) and 20
  (`execution_group`) are not included.

- `tendermint/crypto/keys.proto`: `PublicKey` field 4, `mldsa65` (ML-DSA-65
  consensus keys), from CometBFT v0.40 / v0.38.26. celestia-core does not have
  it yet. `cargo xtask gen-proto` leaves it out of the app-side schemas
  (`wire_table.rs`, `services.rs`; `CORE_ONLY_FIELDS`), so the tx decoder still
  rejects it as an unknown field, as celestia-app v10 does. In
  celestia-core-proto it is decoded only with the `mldsa65-consensus` feature;
  by default prost skips it as an unknown field, as celestia-core v0.42 does.
