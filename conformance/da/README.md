# Go client against a Rust bridge

Build the operator binary with `cargo build -p celestia-rs --features bridge`.
Start a private single-validator network using a fresh home:

```sh
target/debug/celestia-rs start --network local --home /tmp/da-local --bridge-rpc-listen 127.0.0.1:32658
```

Run the probe from a checkout of celestia-node at v0.36.0 (or v0.36.0-mocha).
Set `PROBE` to the absolute path of `read_bridge.go` in this directory.
After the first commit:

```sh
export DA_TEST_READ_TOKEN=$(celestia-rs da-auth read --home /tmp/da-local)
go run "$PROBE" http://127.0.0.1:32658
```

The probe uses the release's JSON-RPC client. It validates the extended
header with the Go implementation, retrieves the same header by height,
and reads the first share. This exercises the DA HTTP listener on the
same process that commits the block. Peer-to-peer exchange has its own
interoperability test requirement in issue #455.

For a blob round trip, submit a paid v0 blob to that devnet and record
the height returned by the CLI:

```sh
celestia-rs tx blob pay-for-blob 726f6c6c7570 68656c6c6f2d6461 \
  --home /tmp/da-local --chain-id celestia-rs-local --from validator \
  --keyring-backend test --fees 50000utia --node tcp://127.0.0.1:26657 --wait
go run "$PROBE" http://127.0.0.1:32658 "$HEIGHT" 726f6c6c7570 68656c6c6f2d6461
```

The client recomputes the blob commitment, verifies the namespace rows against
the signed header, and compares the data and share index returned by
`blob.Get` and `blob.GetAll`.

To accept paid submissions, start the bridge with an additional
`--bridge-signer <account>`. This selects a funded account from the node's
configured keyring. A client with a write token can spend that account's funds
on blob submissions. The usual read token can query its address. For a private
devnet, the submission probe sends both v0 and signer-bearing v1 blobs and
verifies their commitment proofs at the returned height.

For SHREX and go-header, build with `--features bridge-p2p` and add
`--bridge-p2p-listen 127.0.0.1:32121` to the Rust start command. Use the
public peer ID in the DA listener log to construct the multiaddress. From
the pinned celestia-node checkout, run the peer probe against the block
containing the paid blob:

```sh
go run "$PROBE_DIR/peer/read_peer.go" celestia-rs-local \
  "/ip4/127.0.0.1/tcp/32121/p2p/$PEER_ID" "$HEIGHT" 726f6c6c7570 68656c6c6f2d6461
```

The Go peer exchanges a signed header, reconstructs the EDS, verifies a
range, verifies half rows and samples in all four quadrants, and retrieves
the submitted bytes with a namespace inclusion proof.

Run `go run /absolute/path/to/conformance/da/historical/roots.go` from the pinned
celestia-app v11.0.0 checkout to regenerate the historical data roots used by
`go_historical_bridge_controls`. The signed blobs span the first-share capacity
boundary where the square builders used in app versions 5 and 6 diverge.

An enabled bridge listener opens a verified DA index in `data/da-bridge`. The
index follows committed consensus heights in order, verifies the block's own
commit, validator set and data root, and atomically saves its extended header
and cursor. The bridge reconstructs squares from the consensus blockstore while
blocks are present there. It copies the transaction data before consensus prunes
a block that the bridge still needs. `header.LocalHead` reports the indexed
height. Use `--bridge-archival` on a fresh DA index to retain every indexed
height. The default retention window is seven days plus one hour and can be
shortened with `--bridge-retention-hours` or `[da-bridge].retention-hours` in
`app.toml`. Restarting an archival index in pruning mode permits removal of
expired data. A pruned index needs a fresh resync to become archival.
An index first opened on a pruned consensus store starts at its retained base.

Each `--bridge-p2p-listen` selects a DA listener. A socket such as
`127.0.0.1:32121` selects TCP. Add `/ip4/127.0.0.1/udp/32121/quic-v1`
with a second flag to listen on QUIC v1 as well. Mainnet and Mocha 5 use the bootstrap addresses from the pinned Go DA
releases. Private networks have an empty default bootstrap list. Repeat
`--bridge-bootstrap <multiaddress>/p2p/<peer-id>` to supply an explicit list.
For a node behind NAT, repeat `--bridge-announce <multiaddress>` with its
reachable addresses. Both Identify and the DA admin API also report active listeners.
Repeat `--bridge-no-announce` to replace the release’s default exclusions with exact listener multiaddresses.

The opt-in P2P bridge publishes signed non-empty EDS announcements on the release's FloodSub topic `<chain>/eds-sub/v0.2.0`. This stream runs independently of header GossipSub. The peer fixture subscribes with the released Go SHREX library before paying for its blob, checks the publisher identity, then fetches the signed header to verify the announced height and data hash. The Rust publisher signs locally verified commitments once their headers are readable. A separate pair of Go hosts verifies relay through Rust, including the original author signature. The relay validates signatures, network topic and notification shape, deduplicates messages, and preserves the original publisher.

### Released RPC surface

The Mainnet and Mocha-5 matrix regenerates `inventory/release.tsv` from each pinned Go checkout. Each row records the client method, required permission, call or subscription, ordered OpenRPC parameter names and Go function signature. Run `go run /path/to/conformance/da/inventory/reference.go -openrpc` in that checkout to export the full upstream document with JSON schemas and examples. The inventory describes the Go API. Passing mixed-node probes establish Rust behavior for the individual roles.

## Light nodes

celestia-rs no longer ships a stand-alone DA light node. To run a Rust light
node, use [Lumina](https://github.com/celestiaorg/lumina). The bridge fixtures
in this directory read from the Rust bridge with stock Go light and bridge
clients.

## Fibre

The bridge runs a Fibre client that discovers providers through the node's
own application gRPC listener. Build with `--features da-fibre`, enable app
gRPC and supply `--bridge-rpc-listen` at startup. The bridge admits one Fibre
download at a time. Run `conformance/da/fibre/test-bridge-download.sh` with
the binary and pinned Go checkout to start a private Rust chain, register a
Go FSP, deposit escrow, upload through the Go service and read the same bytes
through the Rust bridge.

Run `conformance/da/fibre/test-go-provider.sh /path/to/pinned/celestia-node`
to exercise the reference Fibre provider on loopback. The release suite
starts a private Go validator, registers the FSP on chain and uses the
node-side Fibre service to deposit escrow, submit and retrieve blobs, and
withdraw. The harness adapts the release test's in-memory store factory
to the v11 context argument using a Go test overlay.

With a configured `--bridge-signer` and a write token, the bridge also accepts
`fibre.Upload` and `fibre.Submit`. Both encode the supplied bytes, distribute
rows to the providers and return the signed payment promise and provider
signatures. Upload starts settlement in the background. Submit waits for a
successful commitment and includes its height and transaction hash. The wallet
holds the account sequence until settlement completes. The fixture uses the
Go service to recover each Rust upload and checks the exact escrow debit.

The private Go provider workflow publishes a JSON control for each release pin.
Set `DA_FIBRE_CONTROL` to an output file when running `fibre/test-go-provider.sh` to capture one locally. Each control includes the original payload, versioned blob ID, one provider row and its Merkle siblings, the RLC vector, the signed payment promise, and the validator set at the payment height. It also includes the signed transaction whose SHA-256 matches the receipt at the committed height. Binary values use base64 except the blob ID and transaction hash, which use hex.

## Validator load qualification

On Linux, run `conformance/da/test-read-bridge.sh BINARY GO_NODE --validator-load`
to compare a private Rust validator's idle and serving intervals on the same
home. Set `DA_VALIDATOR_SECONDS` to choose the duration of each interval
(default 30 seconds). During the serving interval two independent clients
continuously recover the same paid blob and verify its proofs over RPC and
SHREX. A pinned Go client verifies every validator signature and adjacent
header across each interval. The command prints height ranges, proof suite
counts, CPU seconds and the longest observed interval between commits. The
DA interoperability workflow accepts `validator_seconds` for both release pins.

### Private non-validating bridge qualification

Run `conformance/da/qualification/test-go-bridge.sh RUST_BINARY GO_APP_TREE GO_NODE_TREE` on an isolated host using a Rust build with `--no-default-features --features bridge-p2p`. The fixture checks the Go revisions before startup. A fresh Rust consensus peer receives the Go genesis, syncs from the sole validator, and serves paid data over authenticated RPC and SHREX with zero voting power.

On Linux the fixture also prints a JSON receipt for concurrent verified reads of the same paid data through both bridges. It records consensus height before and after the workload, completed read suites per bridge, maximum sampled lag, process CPU time during the workload, process lifetime peak RSS, and final allocated home sizes. Go runs a validator and a separate bridge process. Rust runs a non-validating consensus peer and its bridge in one process. These short private runs exercise progress under reads. Hardware, build profiles and process roles affect the resource figures.

Set `DA_QUALIFICATION_SECONDS` to extend the paired read workload beyond the ten-second smoke test. Its receipt includes the longest observed interval between changes in the validator's committed height. The fixture then closes the observer's sole consensus connection while both nodes run, waits for the validator to advance at least three blocks, restores the connection, checks the recovered block hash, and repeats the paid SHREX read from the same Rust peer.

Pass `--provider-loss` to the bridge Fibre fixture to stop the minority provider before the first download. The fixture derives each validator's shard assignment at the payment height and checks that the surviving provider holds an incomplete set of original rows. Both the released Go client and the Rust bridge must reconstruct the paid blob, then settle another upload while the minority provider is offline.
