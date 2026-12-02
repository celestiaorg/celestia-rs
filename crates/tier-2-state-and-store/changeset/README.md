# changeset

Hybrid genesis sync for `celestia-rs`: reads celestia-app changeset bundles
and replays them into a `multistore`, checking every height's app hash
against a trusted one (celestia-app ADR 034, "Hybrid path: verified
changesets").

- `format`: the Go recorder's `CSET1` file format (`celestiaorg/cosmos-sdk`
  `store/changeset/format.go`): crc32c frames, optional zstd.
- `stream`: height-ordered iteration over a bundle directory.
- `expected`: `expected.tsv`, the trusted app hash per height (celestia-app
  `fshdr` format).
- `applier`: replays blocks with the cosmos-sdk v0.46 and v0.50 store-set
  rules and writes a height only after its app hash matched.

## Depends On

- `multistore`

## Consumers

- `celestia-rs hybrid-sync`

## Conformance

`tests/fixtures/go/` holds files the Go encoder wrote (see its README).
`tests/mainnet.rs` replays a real bundle and checks every height against
an `expected.tsv` (ignored by default; needs the bundle on disk).
