# v12 upgrade replay against celestia-app v12.x

The official [v11.0.0 release](https://github.com/celestiaorg/celestia-app/tree/58be8ae90d00518800df5506b3a1e988f009c1c6) runs heights 1–5 on a deterministic test chain. A signed transaction signals v12 and tallies the single validator's vote. At height 5 the app commits the plan for height 6. [Upstream v12.x with celestia-app#9031, at 15040cb9](https://github.com/celestiaorg/celestia-app/tree/15040cb9577273cecd6fd8d05fc6b7cad78db932) opens the same application database and executes heights 6–7. The fixture seeds legacy Fibre balances and withdrawals to exercise canonical signer merging and refunds.

Rust compares every app hash and the full available FinalizeBlock responses after the transition. It executes the same fixture continuously and after reopening before the upgrade block. This verifies the pinned v12.x revision on the test chain. v12 is still in development, so parity must be rechecked against the release intended for each network.

| Height | App hash |
| --- | --- |
| 5 | `8de9facfbeb603a693401d2562d67a895630edec0d5aac11f197d23ed13c161c` |
| 6 | `64e4c7232dd9b1c136ebef833ca065cb40c7e4d099ac394a51973548e95092c7` |
| 7 | `e647542374cc0e7e91858a880f58888d5bbfa23e0be564af1a957c199af033f0` |

`abci.rec` SHA-256 is `31d49cd20af02a23ef788e9b160ece53bd3d25986e33c1a9eb9efdf184926ed8`.

To reproduce, place `capture_test.go` in the `app` directory of each pinned Go checkout, and in the v12 checkout change its `celestia-app/v11` imports to `celestia-app/v12`. Set `CELESTIA_V12_CAPTURE` to the same empty absolute directory for both commands. In the v11 checkout, then in the v12 checkout, run `go test ./app -run '^TestCaptureV12Boundary$' -count=1`. Compare the output recording with the committed fixture. Each checkout's `go.mod` pins its toolchain. Run the Rust comparison with `cargo test --locked -p devnet-conformance --test v12_upgrade`.

The recording also holds `block_limits` (field 7 of `ResponseFinalizeBlock`, new in celestia-core v0.43). celestia-rs does not have that field, so the comparison does not cover it.
