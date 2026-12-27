# celestia-rs operator guide

`celestia-rs` is a single binary that runs a Celestia consensus node
(validator or full node): the Rust state machine (celestia-app v10.4.0
parity), Rust consensus, P2P, CAT mempool, block / state sync, CometBFT
RPC, the app's gRPC + REST servers, and the operator CLI (`init`, `keys`,
`genesis`, `tx`, `query`, `config`, `rollback`, `export`, `migrate`). It
uses the same home directory layout and file formats as Go `celestia-appd`,
so an operator can switch between the two binaries.

The same executable can serve DA from its consensus blockstore through an
integrated bridge. To run a light node, use
[Lumina](https://github.com/celestiaorg/lumina). See the [node architecture](../README.md#architecture).

This guide targets a machine with **8 CPU cores, 16 GB RAM and a 500 GB
NVMe SSD** ([target hardware](hardware.md)). The examples use macOS; Linux
works the same way (systemd instead of launchd).

> **Running a Mocha validator on a Mac: section 11. Mainnet: section 12.**
>
> Status: following a public network over HTTPS RPC (`follow`, section 10)
> is verified against Mocha and mainnet. On Mocha, `start` over P2P (state
> sync from Go peers, block sync, consensus with outbound-only peering) is
> verified on the reference Mac (2026-10-15, section 11.5); mainnet and
> Arabica P2P have only been exercised on local devnets. Everything else
> below is covered by `crates/tier-5-node/celestia-rs/tests/` and
> `conformance/devnet/operator.sh` (Rust validator + Go full node).

For a dated view of the actual Mac configuration and running validators,
see the [2026-11-05 live-node investigation](live-validator-evidence-2026-11-05.md).
Both networks were at tip with fresh app-hash comparisons passing; the
latest 72 hours did not establish an uninterrupted three-day mainnet run.
The ports, builds and process states in that report are observations, not
defaults or a claim that the current machine still has the same setup.

## 1. Build or download

**Install** (tagged releases) with the installer from the README:

```sh
curl --proto '=https' --tlsv1.2 -sSf https://raw.githubusercontent.com/celestiaorg/celestia-rs/main/scripts/install.sh | sh
```

It puts the binary at `~/.celestia-rs/bin/celestia-rs` (the path section 8
uses) and adds that directory to `PATH`. Re-run it to update, or pass
`sh -s -- --version <tag>` to pin or roll back. It verifies the archive's
SHA-256, keeps the binary it replaces as `celestia-rs.prev`, and swaps the
new one in with a rename, so a running node keeps its binary until you
restart it. `sh -s -- --help` lists the options.

If the [GitHub CLI](https://cli.github.com) is installed and logged in, the
installer also verifies the build provenance: the release workflow built
the archive from a commit on `main` that passed CI. A failed check stops the
install. Without `gh`, the installer checks only the SHA-256 and says so. To
refuse anything that is not verified, pass `sh -s -- --require-provenance`;
releases from before builds were attested then do not install.

**Download** by hand instead. Each archive has a `.sha256` next to it and
the release carries `SHA256SUMS`:

```sh
V=v0.1.0                 # the tag to install
T=aarch64-apple-darwin   # or x86_64-unknown-linux-gnu, aarch64-unknown-linux-gnu
curl -fLO https://github.com/celestiaorg/celestia-rs/releases/download/$V/celestia-rs-$V-$T.tar.gz
curl -fLO https://github.com/celestiaorg/celestia-rs/releases/download/$V/celestia-rs-$V-$T.tar.gz.sha256
shasum -a 256 -c celestia-rs-$V-$T.tar.gz.sha256
tar -xzf celestia-rs-$V-$T.tar.gz
sudo install -m 755 celestia-rs-$V-$T/celestia-rs /usr/local/bin/celestia-rs
celestia-rs version --long
```

The archive also holds `packaging/` (launchd plist, systemd unit,
`check-apphash.sh`). The macOS binary is ad-hoc signed by the linker
(required on Apple silicon); `gh` and `curl` do not set the quarantine
attribute, so Gatekeeper does not interfere (after a browser download:
`xattr -d com.apple.quarantine celestia-rs`).

**Build from source:**

```sh
# Rust via rustup (rust-toolchain.toml pins the stable channel) and a
# C/C++ toolchain + libclang for RocksDB: `xcode-select --install` on
# macOS; `build-essential clang` on Debian/Ubuntu.
git clone https://github.com/celestiaorg/celestia-rs && cd celestia-rs
git checkout <tag or commit>
cargo build --profile dist --locked -p celestia-rs
sudo install -m 755 target/dist/celestia-rs /usr/local/bin/celestia-rs
celestia-rs version --long
```

Profiles (`Cargo.toml`): `release` is what the tests, benchmarks and the
followers run (`panic = "unwind"`, `overflow-checks = true`: the semantics
every test checks); `dist` is `release` plus fat LTO and one codegen unit,
for the binaries you deploy (the release workflow builds with it).
`cargo build --release -p celestia-rs` (`target/release/celestia-rs`) is
fine too and builds faster. The first build compiles RocksDB from source
(a clean `dist` build took 4 minutes on the Mac Mini M4, 2026-10-15). Only
`curl` is needed at runtime (genesis download, HTTPS RPC).

Targets: `aarch64-apple-darwin` (Apple silicon; CI builds and
smoke-tests it on `macos-14`), `x86_64-unknown-linux-gnu`,
`aarch64-unknown-linux-gnu`. mimalloc is the allocator by default; on
Linux it also serves RocksDB's C++ allocations. `celestia-rs version
--long` prints the allocator of a binary. To build with jemalloc instead,
add `--no-default-features --features rocksdb,jemalloc`
(`docs/benchmarks/memory.md`).

## 2. Open-files limit

RocksDB keeps up to 512 SST files open per database, plus P2P and RPC
sockets. macOS defaults to 256 open files per process; the node warns at
start-up when the limit is below 4096:

```sh
ulimit -n 65536   # in the shell that starts the node
```

Under launchd set `SoftResourceLimits` / `HardResourceLimits` →
`NumberOfFiles` (the plist in section 8 does).

## 3. Quick starts

```sh
# A single-validator devnet in one command (home ~/.celestia-rs by default):
celestia-rs start --network local --home ~/.celestia-rs/local

# A Mocha full node: initializes the home on first start (chain ID, seeds,
# peers), downloads and verifies the genesis, then block-syncs.
celestia-rs start --network mocha --home ~/.celestia-rs/mocha
```

### Experimental DA bridge on a private network

Release binaries include the DA peer and authenticated JSON-RPC service
starting with v0.1.0-rc.8. For a source build, use
`cargo build --locked --release -p celestia-rs --features bridge-p2p`.
Use `target/release/celestia-rs` in place of `celestia-rs` below if you built
from source. Either DA listener enables the bridge in the consensus process.
A private canary can exercise both on loopback. Set `DA_HOME` to a fresh
directory before starting. The examples assume the selected ports are
available on the host.

```sh
celestia-rs start --network local --home "$DA_HOME" \
  --bridge-rpc-listen 127.0.0.1:32658 --bridge-p2p-listen 127.0.0.1:32121
```

For a managed validator, add the listeners to its `config/app.toml` and
restart the service. The corresponding CLI options override these settings.
Remove the section and restart to disable both listeners.

```toml
[da-bridge]
rpc-listen = "127.0.0.1:32658"
p2p-listen = ["127.0.0.1:32121"]
# retention-hours = 1
```

To accept QUIC v1 peers on that host, also pass `--bridge-p2p-listen /ip4/127.0.0.1/udp/32121/quic-v1`. Expose the selected UDP port to the peers that should reach it. For WebSocket peers, supply a separate TCP listener ending in `/ws` or `/tls/ws`. For TLS, set `CELESTIA_TLS_PATH` to a directory containing the PEM certificate chain in `cert.pem` and its private key in `key.pem`.

For WebRTC direct, add the optional Cargo feature `da-webrtc` and a listener such as `--bridge-p2p-listen /ip4/0.0.0.0/udp/32124/webrtc-direct`. Use a separate UDP port from QUIC. The node adds its DTLS certificate hash to the advertised address and stores the certificate beside its DA peer key. Configure a WebRTC listener when dialing a WebRTC-only peer so the transport has a local UDP socket.

For native and browser WebTransport, build with Rust 1.95 or later and the optional `da-webtransport` feature. Use a separate UDP port, for example `--bridge-p2p-listen /ip4/0.0.0.0/udp/32126/quic-v1/webtransport`. Copy the full address from `p2p.Info`, including both certificate hashes. Keep the DA key directory across restarts so clients can continue using their saved addresses during certificate rotation.

Private IPv4 DA listeners can request port mappings from the local router using IGD or NAT-PMP. Use `--bridge-announce` and `--bridge-no-announce` to control advertised addresses.

The bridge creates its own DA peer identity. In a second shell, set the
same `DA_HOME`, mint a read token and wait for height 3 to be indexed.
Compare its DA commit hash with the consensus block ID at that height.

```sh
token=$(celestia-rs da-auth read --home "$DA_HOME")
curl -fsS http://127.0.0.1:32658 -H "Authorization: Bearer $token" \
  -d '{"jsonrpc":"2.0","id":1,"method":"header.GetByHeight","params":[3]}' \
  | jq -er '.result.commit.block_id.hash'
curl -fsS 'http://127.0.0.1:26657/block?height=3' | jq -er '.result.block_id.hash'
unset token
```

For a mixed-network trial, track advancing consensus and DA heights and
verify a new paid blob through a separate Go light process. Keep the
consensus-only executable built from the same revision and with the same
database backend. To disable DA, stop the process, remove the bridge flags
from the service and remove any DA listeners from `config/app.toml`. Restart
with the same Rust home. The consensus-only binary can also resume that home.
Confirm that both DA sockets close, the
previous block ID is still available and new consensus blocks commit.
Preserve the validator signing state across every binary change.

The private acceptance run exercises this sequence on both supported
database backends. [Go conformance probe](../conformance/da/README.md) ·
[Rollout and rollback test](../conformance/da/test-bridge-rollback.sh)

#### Bridge retention

The bridge index in `data/da-bridge/index-v2.redb` stores verified extended
headers. The bridge reconstructs squares from the local consensus blockstore
while their blocks are present. Before consensus prunes a block the bridge
still needs, a background worker saves its transaction data so the bridge can
reconstruct the same square. Consensus pruning can wait for that write.

The default retention window is 169 hours of block time. Set
`retention-hours` under `[da-bridge]` in `app.toml` or pass
`--bridge-retention-hours` to control it. When the DA window fits inside the
consensus blockstore window, the bridge can serve that range from the
blockstore and header index. An index opened on a pruned consensus store
starts at the earliest retained block. Use `--bridge-archival` with a fresh
index to retain all indexed data. Query `header.Tail` and `header.LocalHead`
for the available range, and compare the head with consensus to measure
indexing lag.

The first start with an older `index.redb` imports the retained headers and any required squares whose blocks are already gone. It leaves the legacy file available for rollback. After verifying the new index, remove the legacy file when it is no longer needed to reclaim its space. Redb reuses pages freed by normal pruning, so the allocated size can reflect a past peak.

### Light nodes

celestia-rs no longer includes a stand-alone DA light node. The
`celestia-rs da-light` command was removed. To verify headers and sample
shares from a light node, run [Lumina](https://github.com/celestiaorg/lumina).
A Lumina node can use a celestia-rs bridge as a DA peer.

### DA wallet and Fibre

A bridge selects a local signing account with `--bridge-signer`. Mint a write token for signing clients with
`celestia-rs da-auth write --home <home>`. Fibre downloads and payment
promises require a source build with `--features da-fibre` and registered
storage providers on the chain.

Repeat `--bridge-signer` to authorize additional DA accounts. The first account supplies `state.AccountAddress` and signs requests with default transaction options. Go clients can select another authorized account using `WithKeyName` or `WithSignerAddress`. A supplied address takes precedence over the key name. A write token can spend funds from every account listed for that service. Keep unrelated operator accounts outside the list.

### Mocha 5 non-validating bridge canary

Use a fresh non-validator home on a separate host. Record the release
commit, executable SHA-256, Cargo features, storage backend and genesis
digest alongside the Go reference versions. Start with
`--network mocha`, a loopback DA RPC listener, and a DA TCP listener
reachable by the designated Go light peer. Keep the signer option unset.
Record the DA peer ID from the startup log and supply its address and
the same trusted Mocha block hash to the Go light client. Configure that
client to use the canary as its sole DA provider and confirm the serving
peer ID for each proof check.

After consensus catches up, compare a recent paid height and its successor
with an independent Mocha Go node. Check the block ID, app hash, data root
and namespace inclusion proof, and reconstruct the original blob bytes.
Repeat with concurrent RPC and peer reads. Record elapsed time, successful
reads, commit gaps, CPU time, peak RSS and head lag for each process.
Measure allocated bytes under the Rust and Go homes at the start and end
of the same interval. Record their earliest retrievable heights and any
pruning configuration with the disk-growth figures.

Restart the Rust process with its original home and repeat the verified
reads. Record the last verified height before restart and the first new
verified height afterward. Exercise the rollback procedure above if a
hash or proof differs or the bridge stops following the Go reference.
Keep separate receipts for Mocha and Mainnet. A Mainnet non-validator
rollout follows review of the Mocha receipt. Validator co-location also
requires its own private load receipt with signed commits throughout the
serving interval. [DA rollout tracker](https://github.com/celestiaorg/celestia-rs/issues/458)

`--network` knows these chains (from celestia-app v10.4.0):

| network | chain ID | genesis SHA-256 | seeds / peers |
|---|---|---|---|
| `mainnet` | `celestia` | `9727aac9…7793` | 3 seeds + 4 peers (checked live 2026-11-27; see §12) |
| `mocha` | `mocha-5` | `82db3ac5…5d33` | 2 seeds + 1 peer (`scripts/mocha.sh`) |
| `arabica` | `arabica-11` | not pinned upstream (chain ID checked) | none built in: pass `--p2p.seeds` |
| `local` | `celestia-rs-local` | generated | — |

Genesis files are fetched from the `celestiaorg/networks` repository and
rejected unless their SHA-256 (and chain ID) match. `celestia-rs
download-genesis --network mocha` retries the download for an existing
home.

Configuration precedence: built-in defaults (Go's `init` templates) <
`config.toml` / `app.toml` < environment (`CELESTIA_RS_HOME`,
`CELESTIA_RS_NETWORK`, `CELESTIA_RS_LOG_LEVEL`) < command-line flags.

## 4. Setting up a validator from scratch

Every command mirrors `celestia-appd`:

```sh
H=~/.celestia-rs/mocha
celestia-rs init my-validator --network mocha --home $H
celestia-rs keys add operator --keyring-backend file --home $H     # prints the mnemonic once
celestia-rs keys show operator -a --bech val --home $H --keyring-backend file

# … fund the operator account, wait for the node to catch up, then:
celestia-rs tx staking delegate <celestiavaloper…> 1000000utia --from operator \
  --keyring-backend file --home $H --fees 2000utia --wait
```

Then create the validator from a JSON file in Go's format (the consensus
public key from `celestia-rs comet show-validator --home $H`):

```sh
cat > validator.json <<JSON
{"pubkey": <output of comet show-validator>, "amount": "1000000utia",
 "moniker": "my-validator", "commission-rate": "0.1", "commission-max-rate": "0.2",
 "commission-max-change-rate": "0.01", "min-self-delegation": "1"}
JSON
celestia-rs tx staking create-validator validator.json --from operator \
  --keyring-backend file --home $H --gas auto --gas-adjustment 1.3 --gas-prices 0.004utia --wait
```

`tx staking edit-validator` (`--new-moniker`, `--identity`, `--website`,
`--security-contact`, `--details`, `--commission-rate`,
`--min-self-delegation`), `unbond` and `redelegate` work like Go's.

Keyrings: `test` (unencrypted, `<home>/keyring-test`) and `file`
(passphrase-encrypted, `<home>/keyring-file`, passphrase read from stdin
like Go — or `CELESTIA_RS_KEYRING_PASSPHRASE` for automation) are
byte-compatible with Go. The `os` backend (macOS Keychain) is not
supported: use `celestia-appd keys export` / `celestia-rs keys import` to
move a key.

For a new network, the genesis ceremony is the same as with Go:

```sh
celestia-rs genesis add-genesis-account operator 1000000000utia --home $H --keyring-backend test
celestia-rs genesis gentx operator 5000000000utia --home $H --keyring-backend test --ip <public-ip>
celestia-rs genesis collect-gentxs --home $H
celestia-rs genesis validate --home $H      # runs InitChain in memory
```

Gentx files are byte-identical to Go's for the same key and inputs.
If `genesis.json` lists `validators`, they must be the validators the
gentxs create (same public keys and powers, in any order). Otherwise
`InitChain` fails, as in Go, with `genesisValidators[N] !=
req.Validators[N]` or `len(RequestInitChain.Validators) !=
len(GenesisValidators)`, and `genesis validate` reports the same error.

### Fibre server

From app version 10, validators serve Fibre: clients upload blob shards
to each validator, which checks the payment promise against the chain,
stores its shard and signs the promise. `celestia-rs start` runs a port
of celestia-app v11's Fibre server in the same process, so no separate
Go `fibre` binary is needed. It is off by default.

Enable it in `config/config.toml` (the section is not in the Go
template; add it by hand or with `config set`):

```toml
[fibre]
enable = true
server_listen_address = "0.0.0.0:7980"
```

```sh
celestia-rs config set config fibre.enable true      # creates [fibre]
celestia-rs start --fibre                            # or enable for one run
celestia-rs start --fibre-listen-address 0.0.0.0:7980   # implies --fibre
```

Precedence is defaults < `config.toml` < environment
(`CELESTIA_RS_FIBRE=true|false`, `CELESTIA_RS_FIBRE_LISTEN_ADDRESS`) <
flags. `--fibre=false` turns it off for one run. Unknown keys in `[fibre]`
stop the node at start, so a typo cannot silently drop a setting; so do
invalid values and `storage_backend = "object"`.

Before you start, check:

- The chain runs app version 10 or later (the `x/fibre` and `x/valaddr`
  modules do not exist before).
- The Fibre port (default 7980) is reachable from the internet.
- The validator is bonded. The storage budget comes from its stake; a
  validator outside the active set gets no budget and no traffic.

#### Settings

All keys go in `[fibre]` of `config.toml`; names follow Go's
`server_config.toml`.

| key | default | meaning |
|---|---|---|
| `enable` | `false` | Run the server. |
| `server_listen_address` | `0.0.0.0:7980` | TCP `host:port` (`:7980` = all interfaces). |
| `store_path` | `<home>/data/fibre` | Shard store directory (relative paths are under the home). |
| `storage_backend` | `local` | Only `local`; `object` is refused. |
| `min_upload_size` | `262144` | Local minimum padded upload size in bytes (1 to 128 MiB). Smaller uploads are rejected. Coordinate with other validators and clients. |
| `max_connections` | `16` | Concurrent gRPC connections. |
| `max_concurrent_streams` | `13` | Concurrent streams per connection. |
| `max_inflight_upload_bytes` | `2147483648` (2 GiB) | Memory all in-flight uploads may hold together (not in Go). At least twice the maximum message size (about 265 MiB). |
| `upload_verify_workers` | CPU count | Concurrent shard verifications. |
| `unlimited_budget` | `false` | Turn the storage limiter off (emergency switch). |
| `[fibre.health] check_interval` | `10s` | How often the readiness checks run. |
| `[fibre.health] probe_timeout` | `3s` | Deadline of each check. |
| `[fibre.health] max_block_age` | `2m` | Oldest acceptable latest block before `chain_stalled`. |

Changes take effect at the next start.

#### Storage and memory

Put `store_path` on its own disk or volume when you can, so that shard
growth cannot fill the disk of the consensus databases (and the reverse).
The server warns when the free space is below its storage budget. Shards
are pruned when their payment promise expires.

Each in-flight upload can hold a full gRPC message of up to about
132 MiB, plus its decoded copy, before the server has checked anything
about it, so peers alone decide how much memory uploads take. Go bounds
this only by `max_connections × max_concurrent_streams × 132 MiB` (about
27 GiB with the defaults, which in the Go setup could only kill the
separate `fibre` process). Inside the node it would kill consensus too, so
the embedded server adds a process-wide budget, `max_inflight_upload_bytes`
(default 2 GiB). An upload reserves twice the length its gRPC frame
declares before its body is read and keeps the reservation until its
handler is done. One IP can normally use half the connections and half
the upload budget. The per-IP allowance accommodates at least two connections
and one maximum-size message, subject to both global limits. Further
connections from the IP wait for a slot, up to four for each slot, and the
server closes any beyond that. The server
allows 15 seconds of initial grace, then requires 1 MiB/s on average and
closes an upload that stays idle for 15 seconds.
An upload that does not fit is refused at once with
`ResourceExhausted` (`fibre server upload memory limit reached`), counted
as `fibre_server_upload_shard_rejected_total{reason="inflight_memory"}`;
the client retries or uses the other validators. Downloads and health
checks are not counted against it. The start log prints the effective
bound (`worst_case_upload_memory_mib`), and
`fibre_server_upload_memory_reserved_bytes` shows the current use.

The default suits the 16 GB reference machine, where the node itself
budgets up to 8 GB steady and 12 GB at peak: no tuning is needed, and
the connection caps can stay at Go's defaults (16 connections × 13
streams), so downloads keep free slots while uploads run. On a larger
host raise the budget, for example:

```toml
[fibre]
max_inflight_upload_bytes = 8589934592   # 8 GiB on a 32 GiB host
```

#### Registration

Clients only dial hosts registered on chain in `x/valaddr`. Start the
server first, then register its public `host:port` (an IP or DNS name)
with the validator's operator account:

```sh
celestia-rs tx valaddr set-host 203.0.113.7:7980 --from operator \
  --keyring-backend file --home $H --fees 2000utia --wait
celestia-rs query valaddr provider $(celestia-rs comet show-address --home $H)
celestia-rs query valaddr providers
```

`celestia-appd tx valaddr set-host` works the same. Re-register only when
the address changes. The registration is removed when the validator leaves
the set for good; register again after coming back.

#### Health and logs

The server speaks the standard gRPC health service on its own port, over
TLS with a self-signed certificate endorsed by the consensus key (no CA,
nothing to renew by hand):

```sh
grpc_health_probe -addr=127.0.0.1:7980 -tls -tls-no-verify                          # readiness
grpc_health_probe -addr=127.0.0.1:7980 -tls -tls-no-verify -service=fibre-liveness   # liveness
```

Readiness (`""` or `celestia.fibre.v1.Fibre`) is SERVING once every check
passes. Downloads of stored shards keep working while it is not ready.

| check | reason codes | what to do |
|---|---|---|
| `app` | `app_unreachable`, `app_syncing`, `chain_stalled`, `chain_id_mismatch` | Wait for sync; check the node log and `max_block_age`. |
| `fibre_module` | `fibre_module_unavailable`, `app_unreachable` | The chain is below app version 10: wait for the upgrade. |
| `signer` | `signer_unreachable`, `signer_key_changed` | With a remote signer, check that it is connected to `priv_validator_laddr`. |
| `validator` | `validator_not_active`, `app_unreachable` | Bond the validator. |
| `registration` | `provider_not_registered`, `provider_host_invalid`, `app_unreachable` | Run `tx valaddr set-host`. |
| `store` | `store_failed` | Check free disk space and permissions of `store_path`. |

The log has one line at start (`fibre server started` with the listen
address, store path and validator consensus address), one line per check
transition (`health check failed check=… reason=…`) and one line at stop.
The server cannot check from the inside that the registered address is
reachable: probe it from another machine.

#### Metrics

With `[instrumentation] prometheus = true`, the node's endpoint also
exports the server's series, with the `chain_id` label and Go's names
(no namespace prefix): `fibre_server_upload_shard_{in_flight,total,
duration_seconds,bytes_total,rejected_total,last_success_timestamp_seconds,
occupancy_bytes,budget_bytes}`, `fibre_server_download_shard_{in_flight,
total,duration_seconds,bytes_total}`,
`fibre_server_store_{put,get}_duration_seconds`,
`fibre_server_sign_duration_seconds`,
`fibre_server_prune_{entries_total,freed_bytes_total,duration_seconds}`,
`fibre_server_budget_recompute_failures_total`,
`fibre_server_connections_{active,accepted_total}`,
`fibre_server_tls_handshake_failures_total`,
`fibre_server_upload_memory_reserved_bytes`,
`fibre_server_health_check_passing{check=…}`, `fibre_server_ready` and
`fibre_server_live`. `*_total` RPC counters carry `grpc_code`.

#### Failures and shutdown

A Fibre problem never stops consensus. If the server cannot start (port
in use, chain below app version 10, store error) the node logs
`fibre server failed to start` with the reason and retries with backoff
(1 s doubling to 60 s). If the listener fails later, the server is
restarted. On SIGINT / SIGTERM readiness turns NOT_SERVING first,
in-flight requests drain for up to 10 s, then the store is closed
(`fibre server stopped`).

#### Troubleshooting

- **No uploads arrive.** Check readiness: the log names the failing
  check. Then `query valaddr provider` (register if `found` is false),
  check that the registered `host:port` reaches the server through your
  firewall from outside, and that the validator is bonded.
- **Warning `derived storage budget is 0`.** The validator has no stake in
  the active set yet. The server runs without a limit and re-derives the
  budget every minute.
- **Clients report TLS identity failures.** The server's certificate is
  endorsed by the key it signs with. With a remote signer, make sure it
  holds the validator's consensus key, then restart the node.
- **Uploads fail with `payment promise verification failed`.** The text
  after it is the app's answer, as a Go server would report it. Causes
  are on the client side (underfunded escrow, stale promise height, wrong
  chain).

#### Differences from the Go `fibre` binary

- Configuration is `[fibre]` in the node's `config.toml`, not
  `~/.celestia-fibre/config/server_config.toml`; there are no
  `app_grpc_address` or `signer_*` settings (state and signing are in
  process; those keys are refused).
- No object storage: `storage_backend = "local"` only.
- Uploads share a memory budget (`max_inflight_upload_bytes`, 2 GiB);
  Go has none and refuses nothing for memory.
- No OTLP traces or metrics, pprof or Pyroscope: metrics go to the node's
  Prometheus endpoint; logs follow the node's `log_level` / `log_format`.
- Shutdown waits at most 10 s for in-flight requests (Go waits until a
  second signal).
- A listener failure restarts the server instead of exiting the process.
- The TLS certificate is valid for 365 days. Go needs a restart within a
  year; the embedded server restarts itself every 360 days to renew it.
- The in-memory payment-promise cache of a Go app node is not modelled
  (as in the node's `ValidatePaymentPromise` query).

## 5. Migrating a Go `celestia-appd` validator

The home layout is the same, so migration means pointing `celestia-rs` at
the Go home (or a copy of it):

| file | used by celestia-rs |
|---|---|
| `config/config.toml`, `config/app.toml`, `config/client.toml` | yes (Go keys; unknown keys ignored) |
| `config/genesis.json`, `config/node_key.json` | yes (same formats) |
| `config/priv_validator_key.json` | yes |
| `data/priv_validator_state.json` | **yes — the double-sign guard** |
| `keyring-file/`, `keyring-test/` | yes |
| `data/application.db`, `blockstore.db`, `state.db`, `cs.wal` (Go LevelDB/PebbleDB) | **no** — celestia-rs uses its own RocksDB stores |

Because the databases differ, the Rust node starts from an empty state:
state-sync it (`[statesync]` in config.toml, as for a fresh Go node) or
block-sync from genesis. `celestia-rs migrate` prepares the home:

```sh
celestia-rs migrate --home <home> --dry-run     # print the plan, change nothing
celestia-rs migrate --home <home> --go-node-stopped --statesync-rpc <rpc1>,<rpc2>
```

It does steps 2 to 4 of the procedure below, and nothing more:

1. Stop the Go node and **make sure it stays stopped** (disable the
   systemd unit / launchd job, remove it from cosmovisor). The command
   cannot prove this, so it requires `--go-node-stopped`. It also refuses
   while the config.toml RPC or P2P port is in use.
2. Back up `config/` and `data/priv_validator_state.json` (the command
   copies them to `<home>/migrate-backup-<UTC time>/`).
3. Move the Go data away (`mv data data.go` and keep only
   `data/priv_validator_state.json`: `mkdir data && cp data.go/priv_validator_state.json data/`).
   The command checks that the copy is byte-identical. If
   `config/priv_validator_key.json` exists but the state file does not, it
   stops, unless `--not-a-validator` says that the key never signs.
4. Enable state sync in config.toml (`enable = true`, `rpc_servers`,
   `trust_height`, `trust_hash`) or rely on block sync. With
   `--statesync-rpc`, the command sets these four keys: the trust height is
   the tip minus 2000, and every server must report the genesis chain ID
   and the same header hash. Comments and other keys stay. Without the
   flag, config.toml does not change.
5. `celestia-rs start --home <home>`. The command never starts the node.

Key files and keyrings stay in place. `migrate` refuses a home without Go
databases in `data/`, a second run changes nothing, and if a step fails it
prints how to restore the Go layout. Stop both nodes first. For a local
validator, compare the signing state files in `data/` and `data.go/` by
height, round and step. Copy the newest `priv_validator_state.json` intact
into `data.go/`. Move `data/` to an unused backup path, rename `data.go/`
to `data/`, and restore the saved configuration before starting Go.

### Switch an existing Mocha node

```sh
H=~/.celestia-app
sudo systemctl disable --now celestia-appd   # or the launchd job; `ps` must not show it
celestia-rs migrate --home $H --dry-run
celestia-rs migrate --home $H --go-node-stopped \
  --statesync-rpc https://rpc-mocha.pops.one:443
celestia-rs start --home $H                  # under systemd/launchd: section 8
celestia-rs status --home $H                 # synced when catching_up is false
```

For a validator, read the rules below first and consider
`double_sign_check_height` (section 8) for the first start.

### priv_validator_state.json safety rules (avoid double signing)

`data/priv_validator_state.json` records the last height / round / step
the validator signed. Both binaries refuse to sign anything at or below it
(except an identical re-sign), which is what makes a migration safe:

- **Never run two nodes with the same `priv_validator_key.json`** — not
  even briefly, not one Go and one Rust. Stop and disable the old process
  first; check with `ps` that it is gone.
- **Always carry over the latest `priv_validator_state.json`** from the
  node that signed last. Never delete it, never replace it with an older
  copy or with the `{"height": "0", …}` file `init` writes. If in doubt,
  wait until the network is a few blocks past the last height the old node
  signed (its `priv_validator_state.json` `height`) before starting the
  new one.
- Do not use `celestia-appd comet unsafe-reset-all` on a validator home:
  it resets the sign state. `celestia-rs rollback` keeps it.
- `celestia-rs` writes and fsyncs the sign state before a signature leaves
  the process, in the same format as Go, so switching back to Go later is
  safe under the same rules.

### Using tmkms or Horcrux

Horcrux v3.3.3-celestia and Celestia's tmkms v0.14.0-celestia support
compact-block signing and vote extensions. Stock tmkms v0.15.0 supports
compact-block signing on chains with vote extensions disabled. Its wire
format drops extension signatures from signed vote responses.
[Horcrux release](https://github.com/celestiaorg/horcrux/releases/tag/v3.3.3-celestia) ·
[Celestia tmkms release](https://github.com/celestiaorg/tmkms/releases/tag/v0.14.0-celestia) ·
[Stock tmkms release tag](https://github.com/iqlusioninc/tmkms/tree/v0.15.0)

Set the top-level `priv_validator_laddr` in the node's `config/config.toml`.

```toml
priv_validator_laddr = "tcp://127.0.0.1:26659"
```

The signer dials this listener. For tmkms, set `[[validator]] addr` to
`tcp://<node-id>@127.0.0.1:26659` and use the genesis chain ID as
`chain_id`. Get the TCP identity with `celestia-rs comet show-node-id`.
Set `protocol_version = "v0.38"` on the validator entry for stock tmkms
v0.15.0 or `protocol_version = "v0.34"` for v0.14.0-celestia. On chains
with vote extensions enabled, set `sign_extensions = true` in the matching
tmkms `[[chain]]` entry.
For Horcrux, set the `chainNodes` entry's `privValAddr` to
`tcp://127.0.0.1:26659` (or use `--node tcp://127.0.0.1:26659` when
initializing the Horcrux config).

To keep the consensus key in a YubiHSM 2, build stock tmkms v0.15.0 with
`--features yubihsm` and use a `[[providers.yubihsm]]` entry instead of
`[[providers.softsign]]`. Use `adapter = { type = "usb" }` for a device on
the signer host, or `adapter = { type = "http", addr = "tcp://127.0.0.1:12345" }`
for Yubico's `yubihsm-connector`:

```toml
[[providers.yubihsm]]
adapter = { type = "usb" }
auth = { key = 1, password_file = "/path/to/password" }
keys = [{ chain_ids = ["celestia"], key = 1, type = "consensus" }]
```

cosmos/kms v0.1.0 cannot sign for a Celestia validator yet: it has no
`SignRawBytes`, so the validator cannot sign its compact blocks and never
proposes. It still votes, but it misses its proposer turns. Use
celestiaorg/kms v0.1.1-celestia instead: it is cosmos/kms with
`SignRawBytes` added, and its configuration is the same.

Keep the TCP listener on a private interface reachable by the signer.
For tmkms on the same Unix host, both sides can instead use
`unix:///absolute/path/signer.sock` in a directory with restricted
access. Start the signer and then run `celestia-rs start`. The node
waits up to ten seconds for the signer's public key. After a disconnect
the listener accepts the signer again and checks that its validator key
matches the key received at startup. Check the active consensus key in
the node's RPC `/status` response under `validator_info`.

If the signer disconnects while the node waits for a signature, the node
waits for the signer to come back, as Go does: up to 50 tries 100 ms apart,
each waiting up to 3 s for a new connection. A quick signer restart then
delays the signature but does not lose it.

An error that the signer answers is not retried, as in Go. When a Horcrux
raft leader stops, the other cosigners can answer with an error until they
elect a new leader (about 1 s). The validator then logs `failed signing
vote`, misses that vote and signs the next one. Run `horcrux elect` to move
the leadership away before you stop the leader. On a chain with one
validator (a devnet), a missed vote stops the chain until you restart the
node.

`conformance/remote-signers/` tests these signers end to end against
celestia-rs (tmkms with softsign and YubiHSM, Celestia's tmkms with vote
extensions, a 2-of-3 Horcrux cluster, cosmos/kms and celestiaorg/kms).
Its README has the compatibility table.

As in Go, the listener does not check the signer's SecretConnection key:
any signer that serves the validator's consensus key may reconnect.
A signer that is not the validator's cannot forge signatures, because the
node checks every signature against that consensus key. To also restrict
which TCP signers may connect, pass `--priv-validator-signer-keys` with a
comma-separated list of the signers' hex SecretConnection public keys.
Do not set it for Horcrux: Horcrux makes a new SecretConnection key every
time it starts, and each HA instance has its own key.

With `priv_validator_laddr` set, the external signer holds the consensus
key and signing state. When migrating a validator, stop the previous
signing setup and preserve its latest signing state using the signer's
migration procedure before starting the new setup.

## 6. Ports

| port | what | config |
|---|---|---|
| 26656 | P2P | `config.toml [p2p] laddr` |
| 26657 | CometBFT RPC (JSON-RPC, URI, WebSocket) | `[rpc] laddr` |
| 26659 | Remote validator signer (example port) | `priv_validator_laddr` |
| 9098 | celestia-core gRPC (BlockAPI, BlobstreamAPI) | `[rpc] grpc_laddr` |
| 9090 | app gRPC (+ BlockAPI) | `app.toml [grpc] address` (`enable = true`) |
| 1317 | REST API | `app.toml [api] address` (`enable = true`) |
| 26660 | Prometheus metrics | `[instrumentation] prometheus = true`, `prometheus_listen_addr` |
| 7980 | Fibre server (gRPC over TLS, health) | `[fibre] enable = true`, `server_listen_address` ([Fibre server](#fibre-server)) |

Only 26656 needs to be reachable from the internet (and 7980 on a
validator that serves Fibre); keep the others on localhost or behind a
firewall.

Both gRPC listeners apply `[rpc] grpc_max_open_connections` independently.
Each defaults to 900 connections. A value of zero disables that listener's
connection cap. A stalled gRPC block stream has 30 seconds to make progress.
The transaction and block indexers stop scanning after 10 seconds.

Simulation needs the live check state. If the app is busy the server
returns `simulation busy` and clients should retry with backoff. Gas for
a simulation is capped at the smaller of 100 million and the positive
block gas limit. Without a positive block limit the cap is 100 million.
These limits apply to queries only.

## 7. Pruning and disk

| setting | default | notes |
|---|---|---|
| `app.toml pruning` | `default` | as in Go: `default` keeps the last 362,880 app-state versions and prunes every 10 heights, `everything` keeps 2 and prunes every 10, `nothing` keeps all; `custom` takes `pruning-keep-recent` and `pruning-interval` (unlike Go, intervals below 10 are accepted; 0 is refused) |
| `app.toml min-retain-blocks` | 3000 | blocks below `height - min-retain-blocks` (and below the state-sync snapshot window) are pruned from the block store via `ResponseCommit.retain_height`; values 1–2999 are raised to 3000 like celestia-app; 0 keeps all blocks |
| `app.toml state-sync.snapshot-interval` | 1500 | 0 disables snapshots; snapshots are written in the background (§11.13) |
| `app.toml iavl-cache-size` | 4000000 | decoded IAVL nodes (about 510 B each: about 2.0 GB when full); celestia-app's 781250 is the low-memory setting. Homes from an older `init` or from `migrate` keep 781250 until edited; the node logs a hint at startup |
| flags | `--pruning`, `--pruning-keep-recent`, `--pruning-interval`, `--min-retain-blocks`, `--db-cache-mib` (512) | override app.toml |
| `--value-cache-size` | 200000 | latest values of state keys cached below gas metering (about 300 B each), so repeated reads skip the IAVL tree walk; 0 turns it off. `--value-cache-verify` checks every hit against the tree and stops on a difference |

The same `app.toml` gives the same retention on celestia-rs and on Go
celestia-app, so benchmarks of the two compare like with like. The
350 GB/year budget of `docs/hardware.md` was set for the minimal
app-state profile below, not for `default`; the disk use of `default`
on celestia-rs has not been measured yet.

**Minimal app-state profile.** On a small disk (the 512 GB Mac mini of
`docs/hardware.md`), keep only the last 100 app-state versions and prune
after every commit (what `default` meant before, ADR 0002):

```toml
# app.toml
pruning = "custom"
pruning-keep-recent = "100"
pruning-interval = "1"
```

or start with `--pruning custom --pruning-keep-recent 100
--pruning-interval 1`. `pruning-interval = "10"` (Go's smallest) also
works. A state query at a height needs that height's version, so this
profile answers state queries for the last 100 heights only. The node
prunes on a background thread, so the deletes of a prune do not run
inside the commit. Use this profile for a sync from genesis: with
`default`, block execution is about 2x slower near height 750,000 (see
[Block sync mainnet from genesis](#block-sync-mainnet-from-genesis-p2p),
issue #1082).

**Consensus WAL.** `data/cs.wal/` holds the consensus write-ahead log in
Go's format and layout: the head file `wal` is rotated into `wal.000`,
`wal.001`, ... once it reaches 10 MB (checked every 5 s), and the oldest
rotated files are deleted while the directory holds more than 1 GB, so
it never needs manual pruning (Go has no setting for these limits and
neither does celestia-rs). Every vote and proposal the node signs is
written and fsynced to the head before it is sent; everything else is
fsynced every 2 s. On start the node replays the records after the last
`#ENDHEIGHT` marker, searching the files newest to oldest. A WAL from
builds before rotation (a lone `data/cs.wal/wal`) is read as is: it
becomes `wal.000` at the first rotation.

A validator keeps its consensus lock across a restart, as celestia-core
v0.43 does. After each precommit that locks on a block, relocks or
unlocks, it writes a `LockInfo` record (the height, round, block ID and
block time), which reaches disk with the precommit. On replay the last
`LockInfo` record of the height restores the lock, so a validator restarted
after it precommitted a block prevotes that block again in later rounds
instead of a new proposal. A WAL written by an older build has no such
records and replays as before, without a lock. Go v0.43 nodes write the same
records in the same format.

A lock restored this way may come back without the block itself, when the
block came from a peer. The node then asks its peers for the locked block
once at start, and takes it when its parts arrive, even after it moved on to
a later round. With the block back, it can propose it again. With
`only_internal_wal = true` (the default), the WAL also holds the one
proposal of each round that the node accepted from a peer, so that a
restarted node accepts the block's parts again. These are ordinary
`MsgInfo` records, the same type a node with `only_internal_wal = false`
writes for every peer message, so every build reads them, older builds
included.

A record of a type the running build does not know (one a newer build
added) is skipped on replay, with a warning. Builds before this rule
treat such a record as corruption: they cut the WAL of the current
height at that record and replay none of the records after it. If you
move a validator back to such a build, stop it at a height boundary,
right after a block is committed and before it votes on the next
height.

**Disk latency, not disk throughput, limits catch-up.** Every block
ends with about five synced RocksDB WAL writes: 2 to the state DB, 1.7
to the application DB and 1 to the block store, measured with `strace`.
On a network block device each flush costs a fixed round trip,
whatever IOPS or throughput is provisioned. On a cloud VM, prefer a local
NVMe SSD for a node that has to catch up. Measured on Google Cloud in
November 2026 with `replay_bench` over mainnet blocks 558,371–560,000
(state restored from a Go snapshot at 558,370), default settings:

| data disk | fsync (fio 4k, avg) | ms/block | finalize / commit / rest ms | blocks/s |
|---|---|---|---|---|
| pd-balanced 200 GB, c3-standard-8 | 1.30 ms | 63–66 | 33 / 9–11 / 18–19 | 15.2 |
| pd-ssd 500 GB, c3-standard-8 | 1.31 ms | 63–64 | 33 / 9–10 / 18 | 15.2 |
| local NVMe SSD, n2-standard-8 | 0.29 ms | 66–71 | 46 / 8–9 / 7–11 | 14.4 |
| any disk, writes not synced (bench only) | – | 42 (c3), 61 (n2) | 32 / 5 / 2 (c3) | 23 (c3) |

The "rest" column is almost entirely synced writes queued behind
RocksDB compaction (no write stalls were recorded). Provisioning a
faster network disk does not shorten it. Local NVMe cuts it from about
18 ms to 5–10 ms per block; the n2 row is slower overall only because
of its older CPU (finalize 46 ms vs 33 ms on c3). Builds:
replay_bench from commits dedf4c4 and ece8241 (bench-only changes on
top of `main` 145cc06).

## 8. Running as a service

### macOS: launchd

`packaging/macos/org.celestia.celestia-rs.plist` is a LaunchDaemon (it
runs from boot without a login session, as your user): `KeepAlive`
restarts the node after a crash or a non-zero exit but not after a clean
stop (SIGTERM, `halt-height`), `ThrottleInterval` waits 30 s between
restarts, `ExitTimeOut` gives SIGTERM 120 s before SIGKILL, the
open-files limit is raised to 4096, and logs go to
`~/Library/Logs/celestia-rs.log`.

```sh
NODE_HOME=$HOME/.celestia-rs/mocha
sed -e "s|__USER__|$(id -un)|g" -e "s|__NODE_HOME__|$NODE_HOME|g" \
  packaging/macos/org.celestia.celestia-rs.plist \
  | sudo tee /Library/LaunchDaemons/org.celestia.celestia-rs.plist >/dev/null
sudo chown root:wheel /Library/LaunchDaemons/org.celestia.celestia-rs.plist
sudo chmod 644 /Library/LaunchDaemons/org.celestia.celestia-rs.plist
plutil -lint /Library/LaunchDaemons/org.celestia.celestia-rs.plist

sudo launchctl bootstrap system /Library/LaunchDaemons/org.celestia.celestia-rs.plist  # start now and at every boot
sudo launchctl print system/org.celestia.celestia-rs | grep -E 'state|pid|last exit'
tail -f ~/Library/Logs/celestia-rs.log
sudo launchctl bootout system/org.celestia.celestia-rs       # stop (SIGTERM, clean shutdown)
sudo launchctl kickstart -k system/org.celestia.celestia-rs  # restart
sudo launchctl disable system/org.celestia.celestia-rs       # never start at boot (undo: enable)
```

launchd opens the log in append mode, so it can be trimmed while the node
runs: `cp ~/Library/Logs/celestia-rs.log{,.1} && : > ~/Library/Logs/celestia-rs.log`.

A Mac used as a validator must not sleep and should come back after a
power cut:

```sh
sudo pmset -a sleep 0 disksleep 0 powernap 0 autorestart 1 womp 1
pmset -g | grep -E ' sleep|autorestart'
```

With this setting, FileVault off (`fdesetup status`; with FileVault on, the
Mac waits at the unlock screen after a power cut) and the LaunchDaemons
installed, the nodes and the watchdog start at boot without a login.

Turn off automatic installation of macOS updates (System Settings ->
General -> Software Update -> Automatic Updates) so the machine never
reboots unannounced; reboot deliberately with the node stopped. Keep "Set
time and date automatically" on: consensus uses wall-clock timestamps
(`sntp time.apple.com` prints the offset).

#### Restarts and upgrades without a password (optional)

So that upgrades and restarts need no password (for an operator script
or an agent on the Mac), keep the LaunchDaemon but run a binary you own
and allow exactly the four `launchctl` commands for this job
(`packaging/macos/celestia-rs.sudoers`; one-time `sudo`):

```sh
mkdir -p ~/.celestia-rs/bin && install -m 755 target/dist/celestia-rs ~/.celestia-rs/bin/celestia-rs
(
set -eu
stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
sed -e "s|__USER__|$(id -un)|g" -e "s|__NODE_HOME__|$NODE_HOME|g" \
    -e "s|<string>/usr/local/bin/celestia-rs</string>|<string>$HOME/.celestia-rs/bin/celestia-rs</string>|" \
  packaging/macos/org.celestia.celestia-rs.plist > "$stage/org.celestia.celestia-rs.plist"
sudo install -m 644 -o root -g wheel "$stage/org.celestia.celestia-rs.plist" /Library/LaunchDaemons/org.celestia.celestia-rs.plist
sed "s|__USER__|$(id -un)|g" packaging/macos/celestia-rs.sudoers > "$stage/celestia-rs.sudoers"
sudo visudo -cf "$stage/celestia-rs.sudoers" && \
  sudo install -m 440 -o root -g wheel "$stage/celestia-rs.sudoers" /etc/sudoers.d/celestia-rs
)
sudo ln -sf ~/.celestia-rs/bin/celestia-rs /usr/local/bin/celestia-rs   # the CLI = the node's binary
```

Afterwards an upgrade is `install -m 755 <new> ~/.celestia-rs/bin/celestia-rs`
followed by `sudo -n launchctl bootout …` / `sudo -n launchctl bootstrap …`
(no prompt). The daemon already runs as your user, so a user-owned binary
adds no privilege; it does let anything running as you restart the node.
Verified on the Mocha validator 2026-10-16.

#### Following releases automatically (optional)

`packaging/macos/celestia-rs-auto-update.sh` deploys to each node the
release its network's channel names (`mocha`, `mainnet`; see "Automatic
releases and release channels" in [releasing.md](releasing.md)), once every
CI check on its commit is green. The tag must point to a commit on `main`
with a successful `ci.yml` push run and a matching `ci-ok` check. It fetches the exact release tag,
resolves its commit and builds that source with locked dependencies in
`~/.celestia-rs/src`. The binary must report both the release version and
commit before it is swapped in for the Mocha node first. It
restarts the node and waits until the node is caught up and advancing,
matches the network's app hash, and (if bonded) signs at least 15 of the
20 commits after it is back in consensus (the heights it missed while
restarting and block-syncing do not count). It then soaks Mocha for 15 minutes and does the same for
the mainnet node (`org.celestia.celestia-rs-mainnet`, binary
`~/.celestia-rs/bin/celestia-rs-mainnet`). On any failure it restores
`<binary>.prev`, restarts, records the commit in
`~/.celestia-rs/auto-update/bad-commits` and stops, so the later node never
gets it. `packaging/macos/org.celestia.celestia-rs-auto-update.plist` runs
it hourly; its header has the install steps, and the sudoers file above
must include the labels it restarts. `celestia-rs-auto-update.sh check`
health-checks every node without changing anything; `DRY_RUN=1` builds but
deploys nothing. Each deploy restarts each node once (a few missed blocks
on a validator), and a validator then runs code no one reviewed on that
machine before it signed with it: weigh that before enabling it on a
mainnet validator.

Normal operation follows the release/fix loop: retain monitoring and Go
comparison evidence with each deployed version, fix discovered problems,
publish a new release and let the next hourly pass roll it out. Routine
updates do not wait for a multi-day qualification window. Evidence from
different versions remains attributed to those versions; it does not become
an uninterrupted observation of one candidate.

For a separately owner-authorized exact-candidate observation, put a Unix expiry
time in `~/.celestia-rs/auto-update/qualification-hold-until`. Default
hourly deployment passes exit before fetching or replacing binaries
until that time; `watchdog` and read-only `check` passes still run.
An invalid deadline also stops deployment, while an expired deadline
automatically resumes it. Record the loaded executable identity and
the hold deadline with the observation receipts; a candidate change
or interruption starts a new qualifying interval. This hold does not
replace the operator's halt response or independent monitoring.

#### Restarting a node that fell behind (optional)

After a network outage, a node that kept running catches up through
consensus gossip. This is only a little faster than the chain, so a
3-hour outage can leave it hours behind for most of a day, and a
validator gets jailed. A restart starts with block sync, which catches
up in about a minute (verified on both nodes 2026-10-20).
`celestia-rs-auto-update.sh watchdog` does this restart for you. It
restarts a node with `kickstart -k` when the node is more than 50 blocks
behind its reference RPC on 3 passes in a row, and it restarts each node
at most once every 30 minutes (`WATCHDOG_MAX_LAG`, `WATCHDOG_STRIKES`,
`WATCHDOG_COOLDOWN`). It leaves alone a node that is down, is already
block-syncing, or is being deployed (auto-update lock). It also does
nothing while the reference RPC cannot be reached.
`packaging/macos/org.celestia.celestia-rs-watchdog.plist` runs it every
minute, and its header has the install steps. It logs to
`~/Library/Logs/celestia-rs-watchdog.log` only when a node is behind or
jailed.

The watchdog also unjails a validator, but only for a node that has a
file `~/.celestia-rs/unjail/<name>` (`mocha`, `mainnet`). The file holds
the keyring passphrase of the `operator` key, and the watchdog types it at
the passphrase prompt. Leave the file empty for an empty passphrase or a
`test` keyring. When the node is in sync with its reference RPC, its
validator is jailed, the jail period is over and it is not tombstoned, the
watchdog sends `tx slashing unjail --from operator --wait`. It sends at
most one tx per node every 10 minutes (`UNJAIL_COOLDOWN`), and it writes
the tx output to `~/.celestia-rs/auto-update/watchdog/<name>.unjail.log`.
A passphrase in the file lets anyone who can read it move the operator's
funds, so keep it mode 600 and leave it out of backups:

```sh
mkdir -m 700 -p ~/.celestia-rs/unjail
(umask 077; : > ~/.celestia-rs/unjail/mocha)   # empty passphrase or test keyring
# a passphrase; run in a terminal (without one, read gets nothing):
(umask 077; read -rsp 'passphrase: ' p && printf '%s' "$p" > ~/.celestia-rs/unjail/mainnet)
celestia-rs-auto-update.sh watchdog   # no "cannot read key" line: the passphrase works
```

Without the file, unjail by hand after the restart (§11.9).

### Linux: systemd

`packaging/linux/celestia-rs.service`: user `celestia`, home
`/var/lib/celestia-rs/mocha`, `Restart=on-failure` (a clean exit is not
restarted), `TimeoutStopSec=120`, `LimitNOFILE=65536`, and it may only
write below its home.

```sh
sudo useradd --system --create-home --home-dir /var/lib/celestia-rs celestia
sudo -u celestia celestia-rs init <moniker> --network mocha --home /var/lib/celestia-rs/mocha
sudo cp packaging/linux/celestia-rs.service /etc/systemd/system/
sudo systemctl daemon-reload && sudo systemctl enable --now celestia-rs
journalctl -u celestia-rs -f
sudo systemctl stop celestia-rs    # SIGTERM, clean shutdown
```

To follow your network's release channel automatically, install
`packaging/linux/celestia-rs-auto-update.{sh,service,timer}` (steps in the
`.service` file) and set `CHANNEL` to `mocha` or `mainnet`. Once a day it
installs the channel's release, restarts the node, and rolls back if the
node does not catch up ([releasing.md](releasing.md)).

### Shutdown, the sign state and backups

**SIGTERM / SIGINT** (`launchctl bootout`, `systemctl stop`, Ctrl-C) stop
consensus between steps, flush the consensus WAL (`data/cs.wal`), the
sign state and the stores, log `node stopped` and exit 0. A second signal
exits at once (exit 130); use it only if the first has not finished after
a couple of minutes. The sign state is written before every signature, so
even a SIGKILL or a power cut cannot make the node double sign when it
restarts.

**The double-sign guard** is `data/priv_validator_state.json` (Go's
format): height, round and step of the last signature and its sign bytes.
It is written and fsynced before a vote or proposal leaves the process,
and the signer refuses anything that goes backwards (`height regression`,
`round regression`, `step regression`) or different data at the same
height/round/step (`conflicting data`). Never delete it and never replace
it with an older copy (rules in §5). In addition, `config.toml
[consensus] double_sign_check_height = N` (Go's option, default 0) makes
the node refuse to start (`consensus start: found signature from the same
key`) when the validator's key signed one of the last `N` committed
blocks: set it to e.g. 20 for the first start after moving a validator,
then back to 0 (otherwise every restart has to wait `N` blocks).

**Backups.** What identifies a validator:

| file | what | backup |
|---|---|---|
| `config/priv_validator_key.json` | consensus (block-signing) key | once, offline (encrypted USB stick, password manager); never present on two running machines |
| `data/priv_validator_state.json` | last signed height/round/step | do **not** restore old copies; copy it from the *stopped* node only when moving the validator |
| `keyring-file/` | operator account key (staking, unjail, signal) | the mnemonic, written down offline |
| `config/node_key.json` | P2P identity | optional (a new one only changes the node ID) |

```sh
# Back up the consensus key (the node may be running):
cp ~/.celestia-rs/mocha/config/priv_validator_key.json /Volumes/<usb>/mocha-priv_validator_key.json

# Restore / move to another machine:
#  1. stop the old node and make sure it cannot come back
#     (launchctl disable / systemctl disable, remove its key);
#  2. copy priv_validator_key.json and the old node's current
#     data/priv_validator_state.json into the new home (same paths);
#  3. start the new node. If the old state file is lost, set
#     double_sign_check_height = 20 and start only once the chain is well
#     past the last height the old node signed.
```

## 9. Day-to-day operations

- **Logs:** `--log_level info|debug|error|none` or Go's module form
  (`consensus:debug,*:error`), `--log_format plain|json`; defaults come
  from config.toml (`log_level`, `log_format`). `RUST_LOG` overrides both.
- **Shutdown:** SIGINT / SIGTERM stop consensus between steps, flush the
  WAL and the stores, and exit 0; a second signal exits immediately.
- **Halting for an upgrade:** `--halt-height N` (or `app.toml
  halt-height`) stops the node cleanly *before* executing block N, exactly
  like Go; `--halt-time` (Unix seconds) likewise.
- **Signalled upgrades:** this binary bundles every release up to v12.
  `celestia-rs start` and `celestia-rs follow` switch to the next bundled
  release in the same process at the upgrade height, so the v10 to v11
  upgrade (and v11 to v12 on a chain that signals it, such as Mocha)
  needs no restart and RPC stays up. No celestia-app v12 release exists
  yet: the v12 rules are matched only against the pre-release commit
  `15040cb9` on a short test chain (see
  [the v12 gap](v11-patch-release.md#known-gap-v12-execution)); an
  app-hash mismatch after a v12 upgrade stops the node. The node switches
  once the block before the upgrade commits the new consensus version
  with the plan due at the next height. When the chain reaches an upgrade this
  binary has no release for, the node stops consensus at the upgrade
  height with `UPGRADE "vN" NEEDED at height: H`, writes
  `data/upgrade-info.json` (cosmovisor's trigger, Go's format) and keeps
  RPC up, like a Go node. Stop it and start the upgraded binary.
  `celestia-rs abci` (external celestia-core, cosmovisor) always halts
  at the upgrade height like Go; restarted, the same binary
  authenticates `data/upgrade-info.json` against the committed plan and
  runs the new release. A governance plan for a bundled release that no
  signal accompanied (the consensus app version did not change) also
  halts `start` and `follow`, with `plan vN found without a signalled app
  version; restart the node to run the bundled vN release`. Restart the
  same binary: it authenticates `data/upgrade-info.json` and continues.
  Celestia's upgrades from v4 are signalled, so this is not expected.
- **Rollback:** `celestia-rs rollback [--height H] [--hard] [--force]`
  checks the retained block, consensus and app histories, then rolls all
  three back to H. Without `--height`, it rolls back one executed height;
  an unexecuted final block must be handled with an explicit height. Blocks
  above H+1 are deleted and the next start re-executes block H+1. `--hard`
  deletes that block too and is limited to one height. Rollbacks deeper than
  100 heights require `--force`. The command preserves the private-validator
  sign state and can resume after an interrupted state-save or block-delete
  step.
- **Export:** `celestia-rs export [--height H] [--output-document f]`
  writes the app state as a genesis file, identical to `celestia-appd
  export` at the same height.
- **Config:** `celestia-rs config view|get|set config|app|client <key>
  [value]` edits the TOML files in place (comments kept).
- **Status:** `celestia-rs status`, `celestia-rs query block`, the RPC on
  26657, and Prometheus metrics with celestia-core's names
  (`cometbft_consensus_height`, `cometbft_consensus_rounds`,
  `cometbft_consensus_block_interval_seconds`,
  `cometbft_consensus_missing_validators`,
  `cometbft_consensus_validator_missed_blocks`, `cometbft_p2p_peers`,
  `cometbft_mempool_size`, …, labelled `chain_id`), so Go dashboards and
  alerts work unchanged. For a provisioned dashboard, see the
  [Linux Compose setup](../packaging/linux/monitoring/README.md) or the
  [macOS dashboard and alerts](../packaging/macos/monitoring/README.md).
- **Reporting a problem:** `celestia-rs debug-bundle` writes
  `celestia-rs-debug-<UTC time>.tar.gz` in the working directory (or
  `--output <file>`) and prints its path. Attach it to a
  [bug report](https://github.com/celestiaorg/celestia-rs/issues/new?template=bug_report.yml).
  Run it while the node is up, with the same `--home`: it holds the build
  version, OS, CPU, memory and disk, the open-files limit (on Linux,
  also the running node's own), the sizes under `config/` and `data/`,
  a genesis summary (chain ID, SHA-256), `config.toml`, `app.toml` and
  `client.toml` (values of keys named like token, secret, password or
  mnemonic, and `user:pass@` in URLs, are replaced by `<redacted>`),
  `priv_validator_state.json`, the node's `status`, `net_info`,
  `num_unconfirmed_txs`, `abci_info` and `dump_consensus_state`, the
  Prometheus metrics, and the tails of the logs: the `celestia-rs`
  systemd journal on Linux (`--journal-unit` for another unit, `""` for
  none), `~/Library/Logs/celestia-rs.log` on macOS, each `--log-file
  <file>`, and the RocksDB `LOG` files. Each log tail is at most 16 MiB
  (`--max-log-bytes`). A part that cannot be read (for example, a stopped
  node) is listed in `manifest.json` under `errors`, and the bundle is
  still written. It never reads `priv_validator_key.json`, `node_key.json`
  or the keyrings. It does hold your peer addresses, IP addresses and
  moniker: review it before you post it publicly. `--no-rpc` leaves out
  the node queries.
- **Transactions:** `celestia-rs tx bank send`, `tx staking
  delegate|unbond|redelegate|create-validator|edit-validator`, `tx blob
  pay-for-blob`, `tx signal signal|try-upgrade`, `tx slashing unjail`
  (sign mode direct; `--fees` or `--gas-prices` (fee = ceil(price x gas),
  default 0.004 utia/gas); `--gas auto` simulates on the node and applies
  `--gas-adjustment`; `--note`/`--memo`; `--wait` polls `tx_status`). Any
  other message: `celestia-rs tx <module> <msg> --json '<proto3 JSON
  fields>'` (or `--json @file`), e.g. `tx distribution
  withdraw-delegator-reward --json
  '{"delegator_address":"...","validator_address":"..."}'`. Each command's
  `--generate-only` output is identical to `celestia-appd`'s
  (`conformance/devnet/workloads/cli.sh`); with a `celestia1…` address as
  `--from` it never opens the keyring (no passphrase, no terminal needed),
  as Go.

### Submitting transactions: use a synced node

A node that lags behind the chain — just restarted, recovering from a
partition, or still block-/state-syncing — runs `CheckTx` against its own
stale state. It can accept a tx (`code 0`) whose account sequence the chain
has already consumed, or hand a client a stale sequence from its `auth
account` query. Such a tx is never included: once the node catches up, the
mempool recheck evicts it (sequence mismatch) and nothing is reported to the
submitter. celestia-appd behaves identically; this is not a celestia-rs
divergence (the soak harness attributes these losses to Go and Rust nodes
alike, `conformance/devnet/soak`).

To avoid it, submit through a node that is in sync:

- Check `celestia-rs status --node <rpc>`: `sync_info.catching_up` must be
  `false` and `sync_info.latest_block_time` within a few block times of the
  wall clock (or its `latest_block_height` level with a reference node /
  explorer). The same fields are in the RPC `/status`; Prometheus
  `cometbft_consensus_height` against a peer's gives an alert.
- Query the account sequence from the same synced node you broadcast to.

To detect a lost tx, poll celestia-core `tx_status` (`--wait` does this):
`PENDING` that never turns `COMMITTED`, then `EVICTED` (dropped on recheck)
or `UNKNOWN` (dropped without trace, e.g. node restarted). Re-query the
account sequence from a synced node and re-sign; a tx re-broadcast with the
old sequence fails `CheckTx` with code 32 (`account sequence mismatch,
expected N, got M`).

## 10. Following a network over RPC (`follow`)

`celestia-rs follow` tracks a public network through celestia-core
JSON-RPC (HTTP or HTTPS, e.g. a provider's `https://rpc…` endpoint)
instead of P2P, and checks block by block that the Rust state machine
computes what the network committed. It is the tool for verifying
parity against a live chain, and the way to run a full node where P2P
ports are not reachable.

```sh
# First start: restore a Go state-sync snapshot (a Go node's
# data/snapshots/<height>/3/<chunk>), then follow.
celestia-rs follow --home ~/.celestia-rs/mocha-follow --chain-id mocha-5 \
  --rpc https://rpc.celestia-mocha.com,https://celestia-testnet-rpc.polkachu.com \
  --snapshot /path/to/data/snapshots --trust-hash "$SNAPSHOT_HEADER_HASH"

# Later starts resume from the home (no --snapshot needed).
celestia-rs follow --home ~/.celestia-rs/mocha-follow --chain-id mocha-5 \
  --rpc https://rpc.celestia-mocha.com,https://celestia-testnet-rpc.polkachu.com
```

A fresh home can instead start from an independently obtained genesis file at
`<home>/config/genesis.json`, with `--snapshot` omitted. This runs InitChain,
checks the first header against genesis-derived state and validators, and
verifies its commit before executing it. The follower does not create or load
a consensus signing key. The app currently requires initial height 1; other
initial heights fail explicitly. Snapshot bootstrap and later resumes retain
their existing behavior.

For historical Mocha v9 replay, use a separate home and archive RPCs that retain
height 1. Verify the genesis against the network's published SHA-256 (the
Mocha pin is also in `networks.rs`). Historical headers may be older than the
default 336-hour trusting period; choose an explicit period covering the replay
interval when the genesis is your independently trusted root. For example:

```sh
# Place the verified Mocha-5 genesis in $REPLAY_HOME/config/genesis.json first.
celestia-rs follow --home "$REPLAY_HOME" --chain-id mocha-5 \
  --rpc https://rpc.celestia-mocha.com,https://celestia-testnet-rpc.polkachu.com \
  --stop-at-height 1000 --trust-period-hours 10000
```

A bounded replay also authenticates and compares header `H+1` before reporting
completion through height `H`. It may fetch `H+2` to obtain that header's commit.
A successful short run does not establish coverage of the rest of the era or
an upgrade boundary.

Optional [per-height receipts](follow-receipts.md) retain the consensus app and
transaction-result commitments after each following header is authenticated.
Use a new `--receipts` file and the binary's full `--receipt-candidate` identity;
the offline audit checks explicit height coverage and terminal completion.

Per height `h` the follower

1. fetches `/block` (many heights ahead in parallel, `--prefetch`, default
   24; block `h+1` carries the canonical commit of `h`), from the first
   server that has it;
2. compares header `h` with the state its own execution of `h-1`
   produced: `app_hash`, `last_results_hash` (tx codes, data, gas),
   `validators_hash` / `next_validators_hash` (validator updates),
   `consensus_hash` (param updates) and the app version;
3. verifies header `h` with the light client against the previous
   trusted header (`light::verify_adjacent`) and checks that the block id
   (header hash and part set, so every tx) is the one 2/3+ of the
   validator set signed; then runs `ValidateBlock` and the app's
   `ProcessProposal` (`--no-verify-data` skips the latter);
4. executes the block through the same block executor as `start`
   (FinalizeBlock with the txs, misbehavior and DecidedLastCommit, then
   Commit).

Every `--witness-interval` heights (default 100) the header hash is
compared with the other servers that still have that height.

**First start.** The snapshot is verified like state sync: the light
client takes an independently verified header hash at the snapshot height
(`--trust-hash`) and requires a witness on a different host that still
serves that height. `OfferSnapshot` carries the app hash of header
`height+1`, and the restored app hash and app version must match. Polkachu's pruned Mocha tarballs
(`snapshots.polkachu.com/testnet-snapshots/celestia/`) contain such a
snapshot under `data/snapshots/`; only that directory is needed
(about 170 MB for mocha-5).

**Divergence.** The first mismatch stops the follower with a non-zero
exit and writes `<home>/follow-diagnostics/<height>/`: `summary.json`
(the mismatching header fields, a per-tx comparison of code / gas / data
with the network's, and every store's root hash from the network — read
from ICS-23 proofs of `abci_query` at that height — next to ours),
`our_block_results.json`, `network_block_results.json` and `block.json`.
A rejected `ProcessProposal` writes the same bundle.

**Disk.** The follower keeps `--keep-blocks` blocks (default 1000; Go's
3000 floor does not apply since it serves no peers), `--pruning-keep-recent`
app versions (default 100) and takes no snapshots.

**Header-only mode.** `--light-only` verifies headers without executing
blocks (for a network whose app version this binary cannot execute yet):
sequential light-client verification from the independently verified
`--trust-height` and `--trust-hash` to `--stop-at-height`, then a skipping
jump to the tip. Supply the primary RPC and a witness on a different host.

```sh
celestia-rs follow --light-only --chain-id celestia \
  --rpc https://rpc.celestia.pops.one,https://celestia-rpc.publicnode.com \
  --trust-height "$TRUST_HEIGHT" --trust-hash "$TRUST_HASH"
```

HTTPS goes through the system `curl` (TLS, `HTTPS_PROXY` and CA settings
from the environment), as do `--node https://…` for `tx` / `query`.

### Block sync mainnet from genesis (P2P)

`follow` replays history over RPC. To replay it over P2P like a Go node,
start a fresh home without state sync: the node runs InitChain from the
canonical genesis (app version 1, executed by the Cosmos SDK v0.46
legacy driver) and block-syncs every height from peers. The
[mainnet replay evidence](evidence/mainnet-genesis-replay-2026-11-29/README.md)
records the historical coverage and live consensus tests.

```sh
H=~/.celestia-rs/mainnet-genesis
celestia-rs init genesis-sync --network mainnet --home "$H"
celestia-rs start --home "$H"
```

At least one connected peer must retain the next block. Few public
mainnet peers keep old blocks. While fewer than four connected peers hold
the next block, the node replaces the peers that pruned it, keeps up to 64
dials in flight, and asks each new peer for addresses. If no block
arrives for several minutes, pass
`--p2p.persistent_peers "$ARCHIVE_PEERS"` to `start`, with
`ARCHIVE_PEERS` set to a comma-separated list of archive peers in
`id@host:port` format. To resume, run `start` again with the same home.
For a bounded check, add `--stop-at-height 120000`. Header 120,000 commits
the application's result for block 119,999.

The address book (`config/addrbook.json`) records the block range that
each peer reports. While the node block-syncs, it dials the peers that
hold its next block first. It does not dial peers that pruned that block
until it reaches their base, so near the tip the pruned peers serve
again. A restart thus goes back to the archive peers that the node found
before. On 2026-12-01 a restarted home got its first block in 6 s with
this record, and in 86 s without it. Keep `addrbook.json` when you
restart a node that is still catching up.

On a VM, `scripts/mainnet-genesis-blocksync.sh [stop-height]` initializes
the home on its first run and uses its configured peers. Set `ARCHIVE_PEERS`
to override its persistent peers. To retain every block for other nodes,
set `KEEP_ALL_BLOCKS=1` on the first run and provision archival storage.

If your P2P peers prune early blocks, you can execute mainnet from genesis
over public archive RPCs. Initialize an empty home once.
`init --network mainnet` downloads the genesis and checks its pinned SHA-256.

```sh
H=~/.celestia-rs/mainnet-genesis-rpc
celestia-rs init genesis-sync --network mainnet --home "$H" >/dev/null
celestia-rs follow --home "$H" --chain-id celestia \
  --rpc https://rpc.celestia.pops.one,https://public-celestia-rpc.numia.xyz \
  --trust-period-hours 200000
```

The long trust period covers the age of the historical headers. The pinned
genesis supplies the initial validator set. For a bounded run, add
`--stop-at-height 1000`. The follower executes block 1,000 and checks its
result against signed header 1,001. Run the same `follow` command without
the stop height to resume from the saved state and continue to the live tip.

To start from a later height instead, restore a Go state-sync snapshot and
follow the network from there. `celestia-rs follow --snapshot <dir>`
restores `<dir>/<height>/<format>/<chunk>` (Go's snapshot layout):
format 2 for the cosmos-sdk v0.46 states of app versions 1 to 3 (heights
below 6,680,340), format 3 after. The restored app hash must equal header
`<height>+1`'s; the light client supplies the validators, consensus
params and commit at the snapshot height; then each block executes and
must match the next signed header. On a VM:

```sh
RPC=https://<archive-rpc>[,<witness-rpc>] TRUST_HASH=<header hash at H> \
  scripts/mainnet-snapshot-follow.sh <snapshot-dir> <H> [stop-height]
```

The RPC servers must still hold height `H`. Supply an independently verified
`TRUST_HASH`. The wrapper uses the normal 336-hour trusting period. Set
`TRUST_PERIOD_HOURS` explicitly for archival runs where you can still trust
the historical validator set to authenticate successor headers.
With a height, `follow` verifies the light-client data at `H` (validator
sets, consensus params, commit, header `H+1`'s app hash) before it reads
the snapshot. Run the script with an empty snapshot directory to check
the RPC servers and the trust hash ahead of time: it logs
`light-client data at the snapshot height verified` and then stops at the
missing snapshot.

`follow --snapshot-interval N` (`SNAPSHOT_INTERVAL=N` in the script)
writes a state-sync snapshot to `<home>/data/snapshots` every `N`
executed heights: format 2 at app versions 1 to 3, as Go cosmos-sdk v0.46
does, and format 3 after. A run that ends at its stop height waits for
the last snapshot. Each one restores with `--snapshot`, so a long replay
can resume from its checkpoints. To check a snapshot against Go's
snapshot of the same height:

```sh
celestia-rs compare-snapshots --height <H> --format 2 <rust-snapshot-dir> <go-snapshot-dir>
```

It decodes both item streams (the chunk files `<dir>/<H>/<format>/0..n`)
and fails at the first item that differs, naming its store and IAVL node.
Expect equal items in the same order, and different chunk bytes: Go and
celestia-rs use different zlib encoders, so the compressed chunks differ
even when the state is the same.

- **Archive peers.** Block sync asks a peer only for heights inside the
  `[base, height]` range it reports. Most public peers prune old blocks,
  so the node needs at least one persistent peer whose block store starts
  at height 1. Without one, block sync waits at the first height that no
  peer serves. Peers seen serving mainnet from height 1 (November 2026;
  public addresses, availability not guaranteed):
  `e0c570997f9c4ecc3b1c4c0f5fbb2681031e5353@157.180.10.38:40656`,
  `217bd0e9fb6ed289a44c5ad7d95ee62becaccb1c@169.155.169.214:26656`,
  `fb779c787dda02b66c061ce030f77682494cc4c8@65.21.231.168:11656`.
  Many public peers are at their inbound limit and close the connection
  right after the handshake; a persistent peer that does so is redialed
  after a growing delay (1 s doubling to 5 min, reset by a connection that
  lasts a minute).
- **Verification.** Each block `H` is applied only after the `LastCommit`
  of `H+1` is checked as +2/3 of the validator set the node computed,
  and after the header (app hash, results hash, validator and params
  hashes, app version) matches the node's own state. Reaching height `H`
  therefore means every app hash through `H-1` matched; the first
  divergence stops the node with `wrong Block.Header.AppHash` (or the
  field that differs).
- **Historical app versions.** For blocks of app versions 1 to 8 this
  binary does not run that version's ProcessProposal rules. Block sync
  instead checks that the block's txs rebuild the committed data root.
  Blocks of v9 and later go through ProcessProposal as in consensus.
- **Upgrades.** App version switches (heights 2,371,495, 2,993,220,
  6,680,340, 6,748,822, 8,662,013, 10,960,600, 11,771,699, 15,116,659)
  come from FinalizeBlock and need no operator action, as long as the
  binary executes every version along the way.
- **Restarts.** Stopping and starting again resumes from the last
  committed height (the handshake replays a block committed by the app
  but not yet recorded in the consensus state).
- **Progress.** Every 100 blocks the log line `Block Sync Rate` shows
  `blocks_per_s` and the mean time per block of each phase
  (`block_id_ms`, `verify_commit_ms`, `validate_ms`, `verify_data_ms`,
  `save_ms`, `apply_ms`; `apply` is execution). These are times of the
  executing thread. A second thread verifies the next block while the
  current one executes: `window_lookahead_ms` is its time per block, and
  `window_prepared` and `window_commits_ahead` count the blocks of the
  last hundred whose part set and commit check came from it. A third
  thread saves the block while it executes (`window_save_async_ms`;
  `save_ms` is then the time the executing thread waited for it).
  `synced block` lines show each height and app hash.
- **Disk.** With the defaults (`min-retain-blocks = 3000`, `pruning =
  default`) disk stays bounded while catching up; use the minimal
  app-state profile of §7 on a small disk. Set
  `min-retain-blocks = 0` only for a node meant to serve history.
- **App-state pruning.** For a sync from genesis, set the minimal
  app-state profile of §7 (`pruning = "custom"`,
  `pruning-keep-recent = "100"`, `pruning-interval = "1"`). With
  `pruning = "default"` the node keeps 362,880 versions, and execution
  becomes slower as they accumulate: on the same VM and archive peer,
  `apply_ms` was 47–55 ms near height 750,000 with `default` and
  20–24 ms near 880,000 with the minimal profile (issue #1082). The
  setting does not change state: replays of mainnet blocks 2–50,001 with
  both settings gave the same app hashes and the same `responses_digest`.
  The node then answers state queries for the last 100 heights only;
  state-sync snapshots are still taken, because a snapshot keeps its
  version until it is written. After the switch to consensus you can go
  back to `default`.
- **Speed.** Execution is most of the time. Bigger caches and less
  frequent pruning make catch-up about 30% faster without changing
  state (mainnet blocks 1–1000: 236 → 165 ms per block on 4 vCPUs). They
  cost memory: the node cache below adds about 2.0 GB over the default
  and `--db-cache-mib 4096` about 3.5 GiB (both fill within minutes), so
  the node uses about 10-11 GiB, above the 8 GB steady-state budget of
  [hardware.md](hardware.md). Use them only while catching up, on a
  machine with 16 GB, and return to the defaults afterwards:

  ```toml
  # app.toml
  pruning = "custom"
  pruning-keep-recent = "100"
  pruning-interval = "100"
  iavl-cache-size = 8000000   # decoded IAVL nodes, about 510 B each
  ```

  and start with `--db-cache-mib 4096` (RocksDB block cache). To measure
  other settings, `crates/tier-5-node/celestia-rs/examples/replay_bench.rs`
  (flags in its header) replays cached mainnet blocks through the block
  executor and checks every app hash.

### Hybrid sync from genesis (verified changesets)

> **Experimental.** This is celestia-app's hybrid path
> ([ADR 034](https://github.com/celestiaorg/celestia-app/blob/main/docs/architecture/adr-034-fast-genesis-sync.md)).
> No changeset bundle is published yet.

Instead of executing every block, the node writes the store changes that a
recording full node saved for each block (a *changeset bundle*). It accepts
a height only when the resulting app hash equals the app hash of the next
header, and that header is authenticated by a hash chain from one header
you trust. Then CometBFT is bootstrapped at the target height and block
sync continues with full execution.

What you trust: one header (a light-client trust height and hash inside
the trusting period, or a header hash from sources you trust) and the
`celestia-rs` binary. You do not trust the bundle, its host or the RPC
servers. The node does not execute the transitions below the target
height, so it would not find an execution bug that more than 2/3 of the
validators share. The node keeps no blocks below the target height.

```sh
H=~/.celestia-rs/mainnet-hybrid
celestia-rs init hybrid --network mainnet --home "$H"
TO=16000000   # target height

# 1. Verify the header chain down from a header you trust (for example
#    your state sync trust root) and write the trusted app hashes.
#    Headers come from archive RPC servers in pages of 20.
celestia-rs hybrid-sync headers --home "$H" --rpc "$RPC_A,$RPC_B" \
  --trust-height "$TRUST_HEIGHT" --trust-hash "$TRUST_HASH" \
  --to "$((TO + 1))" --out "$H/expected.tsv.zst"

# 2. Replay the bundle. Every height must match expected.tsv; a height
#    that does not match is not written. Run it again to resume.
celestia-rs hybrid-sync apply --home "$H" --changesets /srv/changesets \
  --expected "$H/expected.tsv.zst" --to "$TO"

# 3. Write the CometBFT state at TO. The light client pins header TO+2
#    from expected.tsv and verifies the earlier headers by hash.
#    Then block sync from TO+1.
celestia-rs hybrid-sync bootstrap --home "$H" --rpc "$RPC_A,$RPC_B" \
  --expected "$H/expected.tsv.zst"
celestia-rs start --home "$H"
```

- `expected.tsv` uses the format of celestia-app's `fshdr`, so a file that
  `fshdr verify` or `fshdr forward` wrote works too. Make it yourself:
  never download one.
- The bundle is a directory of `cs-<height>[-<n>].bin[.zst]` files, as
  `CELESTIA_CHANGESET_OUT` writes them. Directories that overlap are
  fine; a missing height stops the run.
- `apply` stops cleanly at the first height without a row in
  `expected.tsv`. A mismatch prints `APP HASH MISMATCH` with the stores
  that differ; the database stays at the last verified height.
- `bootstrap` needs empty CometBFT stores. It refuses an application
  whose app hash or app version differs from the verified state. Instead
  of `--expected` it also takes a light-client trust root
  (`--trust-height`, `--trust-hash`, or config.toml `[statesync]`); then
  the light client walks back one header at a time from the trust height,
  so pick one near `TO`.

## 11. Running a Mocha validator on a Mac (M13)

Exact steps for an Apple silicon Mac (macOS)
to run a `mocha-5` validator. Mocha runs app version 10 (celestia-app
v10.4.0-mocha). Every command below was checked against this binary's
`--help`; the ones marked *(verified)* were also run against Mocha's
public RPC from the development container, which cannot reach P2P ports
(`OPEN_QUESTIONS.md` #1); the P2P steps were first run on the Mac on
2026-10-15 (11.5, route A).

Mocha's parameters (queried 2026-10-15; re-check with the commands in
11.8): `min_commission_rate` **0.20**, `max_validators` 100 (87 bonded,
so any bonded validator is in the active set), unbonding 14 days,
`signed_blocks_window` 10,000 with `min_signed_per_window` 0.001 (jailed
after missing 9,990 of the last 10,000 blocks), `downtime_jail_duration`
60 s, no downtime slash, 2% double-sign slash plus tombstoning.

```sh
# Used throughout:
export NODE_HOME=$HOME/.celestia-rs/mocha
export RPC=https://rpc.celestia-mocha.com                # archival public RPC
export RPC2=https://celestia-testnet-rpc.polkachu.com     # second provider
```

### 11.1 Prepare the Mac

```sh
xcode-select --install                 # C/C++ toolchain, only to build from source
brew install jq lz4                    # jq: the checks below; lz4: route B
sudo pmset -a sleep 0 disksleep 0 powernap 0 autorestart 1 womp 1
ulimit -n 4096                         # in every shell that runs the node by hand
```

Install the binary (§1: release download or `cargo build --profile dist
--locked -p celestia-rs`), then `celestia-rs version --long`.

Network: allow inbound TCP **26656** (the only port that must be public).
On the router, forward 26656 to the Mac; in the macOS firewall allow the
binary: `sudo /usr/libexec/ApplicationFirewall/socketfilterfw --add
/usr/local/bin/celestia-rs && sudo /usr/libexec/ApplicationFirewall/socketfilterfw
--unblockapp /usr/local/bin/celestia-rs`. Without inbound connections the
node still works through its outbound peers, but more peers make
proposals and votes arrive sooner. Outbound-only was enough on Mocha
(2026-10-15): with 11 persistent peers the node reached 13 peers within
two minutes and followed consensus. If macOS asks to "allow incoming
connections", Deny only blocks inbound 26656; the local RPC and
Prometheus are unaffected.

### 11.2 Initialize the home *(verified)*

```sh
celestia-rs init "<your-moniker>" --network mocha --home $NODE_HOME > /dev/null
```

Like Go's `init`, it prints the whole genesis (~78 MB) to stdout, hence
`> /dev/null`; errors still go to the terminal.

This writes `config/{config,app,client}.toml` (chain ID `mocha-5`, the
built-in seeds and persistent peer), a new consensus key
`config/priv_validator_key.json`, `data/priv_validator_state.json`
(height 0), `config/node_key.json`, and downloads the 56 MB genesis,
rejected unless its SHA-256 is `82db3ac5…5d33`.

Then:

```sh
H=$NODE_HOME
celestia-rs config set config instrumentation.prometheus true --home $H
celestia-rs config set config instrumentation.prometheus_listen_addr "127.0.0.1:26660" --home $H
celestia-rs config set config p2p.external_address "<public-ip>:26656" --home $H   # if 26656 is forwarded
celestia-rs config set client node "tcp://127.0.0.1:26657" --home $H
celestia-rs config set client keyring-backend file --home $H
celestia-rs config view config --home $H | grep -E '^(seeds|persistent_peers|laddr|external_address|prometheus)'
```

`init` already set `client.toml` `chain-id = "mocha-5"`; RPC stays on
`127.0.0.1:26657` and P2P listens on `0.0.0.0:26656`.

More peers if the built-in ones are slow (live peers of a public node;
without inbound connections only these and PEX keep the node connected,
so it is worth checking that each accepts a TCP connection, e.g.
`nc -z -G 3 <ip> <port>`, and keeping the built-in itrocket peer in the
list):

```sh
PEERS=$(curl -s $RPC2/net_info | jq -r '[.result.peers[] | select(.remote_ip | test(":") | not)
  | "\(.node_info.id)@\(.remote_ip):\(.node_info.listen_addr | split(":") | last)"][:10] | join(",")')
celestia-rs config set config p2p.persistent_peers "$PEERS" --home $H
```

**Back up `config/priv_validator_key.json` now** (§8, "Backups").

### 11.3 Operator key

Created on the Mac, never copied elsewhere. The `file` keyring encrypts
it with a passphrase (asked on the terminal; `CELESTIA_RS_KEYRING_PASSPHRASE`
for scripts):

```sh
celestia-rs keys add operator --keyring-backend file --home $H
# -> prints the address and the 24-word mnemonic ONCE: write it down offline.
celestia-rs keys show operator -a --keyring-backend file --home $H              # celestia1… (asks the passphrase)
celestia-rs keys show operator -a --bech val --keyring-backend file --home $H   # celestiavaloper1…
```

### 11.4 Testnet TIA

Fund the `celestia1…` address from the Mocha faucet: the web faucet at
<https://mocha.celenium.io/faucet>, or the `#mocha-faucet` channel of the
Celestia Discord (`$request celestia1…`). You need the self-delegation
(1 TIA is enough to be in the active set today) plus ~1 TIA for fees.

```sh
celestia-rs query bank balances <celestia1…> --node $RPC        # (verified)
```

### 11.5 Bootstrap the state

A fresh node can block-sync Mocha from genesis, but that replays 1.7M+
blocks. Two faster routes; try A first.

**Route A — state sync from Mocha.** The node requests snapshot offers from
P2P peers and the configured state-sync RPC servers in parallel. A server
that exposes `/snapshots` and `/snapshot_chunk` can supply the restore even
when its P2P slots are full. The node verifies the application hash against
the light client, restores the app state and block-syncs the rest.

Automatic state sync uses `trust_height` as the minimum snapshot height.
If peers only advertise older snapshots, the node keeps requesting offers.
To restore a particular historical snapshot, choose a trusted header at
or before its height within the configured trust period.

```sh
LATEST=$(curl -s $RPC/block | jq -r .result.block.header.height)
TRUST_HEIGHT=$((LATEST - 3000))
TRUST_HASH=$(curl -s "$RPC/block?height=$TRUST_HEIGHT" | jq -r .result.block_id.hash)
curl -s "$RPC2/block?height=$TRUST_HEIGHT" | jq -r .result.block_id.hash   # must print the same hash
celestia-rs config set config statesync.enable true --home $H
celestia-rs config set config statesync.rpc_servers "$RPC:443,$RPC2:443" --home $H
celestia-rs config set config statesync.trust_height $TRUST_HEIGHT --home $H
celestia-rs config set config statesync.trust_hash $TRUST_HASH --home $H
ulimit -n 4096 && celestia-rs start --home $H 2>&1 | tee ~/mocha-first-start.log
```

Expect `Discovering snapshots`, `Offering snapshot`, `Applied snapshot
chunk`, `Snapshot restored`, then block sync. State sync over P2P is at
parity with Go on local devnets (`conformance/devnet/statesync-rust.sh`)
and worked against Mocha's peers on the first try (2026-10-15, Mac Mini
M4, outbound-only, 11 persistent peers): first peer after 0.8 s, Go
format-3 snapshots discovered after 3 s, the 1,716,000 snapshot (18
chunks) offered when the 15 s discovery window closed and restored with
its app hash verified in 7 s, then 221 blocks block-synced (~80 blocks/s)
and consensus 47 s after start. If no snapshot is found or
restored within ~15 minutes, stop the node (Ctrl-C), remove the partial
state (`rm -rf $H/data/*.rocksdb $H/data/cs.wal $H/data/evidence*` —
keep `data/priv_validator_state.json`), set `statesync.enable false` and
use route B.

**Route B — Polkachu snapshot + `follow`, then P2P.** The route the
HTTPS follower uses (§10): restore the Go SDK snapshot inside Polkachu's
pruned Mocha tarball, catch up over HTTPS with full verification, then
switch to P2P. `follow` and `start` share the stores of a home, so the
validator home itself is bootstrapped:

```sh
# Current file name: https://polkachu.com/testnets/celestia/snapshots
URL=https://snapshots.polkachu.com/testnet-snapshots/celestia/celestia_<height>.tar.lz4
mkdir -p ~/polkachu && curl -L "$URL" | lz4 -dc - | tar -x -C ~/polkachu data/snapshots
ls ~/polkachu/data/snapshots          # <height>/3/<chunks>, ~170 MB
SNAP=$(ls ~/polkachu/data/snapshots | grep -E '^[0-9]+$' | sort -n | tail -1)
celestia-rs follow --home $H --chain-id mocha-5 --rpc $RPC,$RPC2 \
  --snapshot ~/polkachu/data/snapshots \
  --snapshot-height "$SNAP" --trust-hash "$SNAPSHOT_HEADER_HASH"
```

`follow` restores the snapshot (the app hash must equal the network's),
then executes every block to the tip, comparing app hash, results and
validator sets per height (stops with a diagnostic bundle on any
difference). When it logs heights near the tip (`celestia-rs status
--node $RPC` for the tip), stop it with Ctrl-C and start the node; block
sync over P2P fetches the remaining blocks.

As of 2026-10-15 the snapshot inside Polkachu's tarball
(`celestia_1702915.tar.lz4`) is still at height **1,624,500**, so
`follow` executes ~90k heights to reach the tip (7-14 blocks/s on a
loaded 4-core cloud VM; expect an hour or two on the M4). The light
client only trusts a header younger than the trusting period
(`--trust-period-hours`, default 336 = Mocha's 14-day unbonding period):
once that snapshot is older than 14 days, route B needs a newer snapshot.
Verified from the development container: `init --network mocha`, the
streamed extraction, `follow --snapshot` (restored app hash equal to the
network's), then `start` on the same home (handshake at the follow
height, RPC up, `check-apphash.sh` OK, block sync started; P2P peers are
unreachable there).

```sh
rm -rf ~/polkachu
ulimit -n 4096 && celestia-rs start --home $H 2>&1 | tee ~/mocha-first-start.log
```

### 11.6 Start as a full node and catch up

Whichever route: the first start runs in the foreground. Once it is
caught up, stop it (Ctrl-C) and run it under launchd (§8):

```sh
celestia-rs status --home $H | jq .sync_info.catching_up      # false when caught up
celestia-rs status --home $H | jq -r .sync_info.latest_block_height
celestia-rs status --node $RPC | jq -r .sync_info.latest_block_height
curl -s localhost:26657/net_info | jq .result.n_peers
```

`catching_up` turns `false` when block sync hands over to consensus; the
node then logs `committed block` every ~6 s.

### 11.7 Verify it is synced and the app hashes match

```sh
packaging/check-apphash.sh http://127.0.0.1:26657 $RPC     # OK height=… app_hash=…
```

It compares the app hash our node computed for its latest height H
(`/abci_info`) with the one the network committed in header H+1 (block
sync and consensus already reject a block whose app hash differs, so a
mismatch means the node has stopped advancing). Independently, the light
client can verify the network's headers from the Mac:

```sh
celestia-rs follow --light-only --chain-id mocha-5 --rpc "$RPC,$RPC2" \
  --trust-height "$TRUST_HEIGHT" --trust-hash "$TRUST_HASH"
```

### 11.8 Create the validator

Only when 11.7 is OK and the account is funded:

```sh
celestia-rs comet show-validator --home $H         # {"@type":"/cosmos.crypto.ed25519.PubKey","key":"…"}
cat > ~/validator.json <<JSON
{
  "pubkey": $(celestia-rs comet show-validator --home $H),
  "amount": "1000000utia",
  "moniker": "<your-moniker>",
  "identity": "",
  "website": "",
  "security": "",
  "details": "celestia-rs (Rust) validator",
  "commission-rate": "0.20",
  "commission-max-rate": "0.30",
  "commission-max-change-rate": "0.01",
  "min-self-delegation": "1000000"
}
JSON
# Inspect first (nothing signed or broadcast). With the operator's address
# as --from, --generate-only never opens the keyring, so no passphrase is
# asked and it works without a terminal (as Go); a key name (`--from
# operator`) opens the file keyring and asks the passphrase, also as Go:
OPERATOR=$(celestia-rs keys show operator -a --keyring-backend file --home $H)   # asks the passphrase once
celestia-rs tx staking create-validator ~/validator.json --from $OPERATOR \
  --keyring-backend file --home $H --chain-id mocha-5 --generate-only | jq .
# Sign and broadcast through the local synced node:
celestia-rs tx staking create-validator ~/validator.json --from operator \
  --keyring-backend file --home $H --chain-id mocha-5 \
  --gas auto --gas-adjustment 1.3 --gas-prices 0.004utia --wait
```

`--gas auto` simulates with the key's public key, so `--generate-only
--gas auto` with an address `--from` fails with `.info: key not found`
(as Go); give `--gas <n>` there, or use the key name.

Commission: Mocha (and mainnet) enforce `min_commission_rate` 0.20, so
0.20 is the lowest accepted rate; `commission-max-rate` can never change
later and `commission-max-change-rate` bounds daily changes.
`min-self-delegation` is in utia (1 TIA here): if the self-delegation
drops below it the validator is jailed. Check the result:

```sh
VALOPER=$(celestia-rs keys show operator -a --bech val --keyring-backend file --home $H)
celestia-rs query staking validator $VALOPER --node $RPC | jq '.validator | {status, jailed, tokens}'   # (verified)
celestia-rs query staking params --node $RPC     # (verified)
```

`status` becomes `BOND_STATUS_BONDED` at the end of the block that
included the tx (height H); the node signs from height H+2 (the
validator-set update delay). Signed votes are logged at `debug` only
(like Go), so check the commits instead: the `last_commit` of block N+1
lists our consensus address with `block_id_flag` 2 (COMMIT) when we
signed N. Verified on Mocha 2026-10-15: tx at 1,720,896, first
signature at 1,720,898, then every block.

```sh
CONS=$(jq -r .address $H/config/priv_validator_key.json)   # the address field only
curl -s localhost:26657/block | jq --arg a "$CONS" \
  '.result.block.last_commit.signatures[] | select(.validator_address==$a) | .block_id_flag'   # 2
```

### 11.9 Monitoring

- **Grafana dashboards and alerts:** `packaging/macos/monitoring/install.sh`
  sets up Prometheus, Grafana and node_exporter for the Mocha and mainnet
  nodes on the Mac. It adds a dashboard and alert rules for every check
  below, and serves Grafana on the tailnet with `tailscale serve`
  ([`packaging/macos/monitoring/README.md`](../packaging/macos/monitoring/README.md)).
- **Prometheus** (`instrumentation.prometheus = true`, port 26660):
  `curl -s localhost:26660/metrics | grep -E 'consensus_height|missed_blocks|p2p_peers'`.
  Alert on: `cometbft_consensus_height` not increasing for 1 minute;
  `cometbft_consensus_validator_missed_blocks` (per-validator counter,
  present after the first miss) or a stale
  `cometbft_consensus_validator_last_signed_height`, both labelled
  `validator_address` = our consensus address in hex (`jq -r .address
  $H/config/priv_validator_key.json`); `cometbft_p2p_peers` < 3.
- **Missed blocks from the chain** (the slashing window counter):

  ```sh
  VALCONS=$(celestia-rs comet show-address --home $H)
  celestia-rs query slashing signing-info $VALCONS --home $H | jq .val_signing_info   # (verified)
  celestia-rs query slashing params --node $RPC | jq .params                         # (verified)
  ```

  `missed_blocks_counter` over the last `signed_blocks_window` (10,000).
  `jailed_until` is only the earliest block time at which unjail is
  allowed: a validator stays jailed past it until an unjail tx. Whether it
  is jailed is staking's flag:
  `celestia-rs query staking validator $VALOPER --home $H | jq .validator.jailed`.
- **App hash:** run `packaging/check-apphash.sh` every few minutes (cron
  or launchd `StartInterval`); exit code 1 is a parity bug — stop the
  validator and keep `~/Library/Logs/celestia-rs.log`.
- **Disk/memory:** `du -sh $H/data`, `ps -o rss= -p $(pgrep -x celestia-rs)`
  (budgets in `docs/hardware.md`).

**Jailed** (downtime): fix the cause (node down, clock, peers), wait until
it is caught up (11.6) and `downtime_jail_duration` (60 s on Mocha) has
passed, then:

```sh
celestia-rs tx slashing unjail --from operator \
  --keyring-backend file --home $H --chain-id mocha-5 \
  --gas auto --gas-adjustment 1.3 --gas-prices 0.004utia --wait
celestia-rs query staking validator $VALOPER --node $RPC | jq .validator.jailed   # false
```

A validator jailed for double signing is tombstoned and can never be
unjailed: create a new validator with a new consensus key.

### 11.10 Safe shutdown and binary upgrade

```sh
sudo launchctl bootout system/org.celestia.celestia-rs     # SIGTERM; waits for the clean exit
grep -E 'node stopped|shutting down' ~/Library/Logs/celestia-rs.log | tail -2
pgrep -x celestia-rs || echo stopped
sudo install -m 755 ./celestia-rs /usr/local/bin/celestia-rs   # the new binary
celestia-rs version --long
sudo launchctl bootstrap system /Library/LaunchDaemons/org.celestia.celestia-rs.plist
tail -f ~/Library/Logs/celestia-rs.log     # handshake, then committed blocks
```

Keep the previous binary (`cp /usr/local/bin/celestia-rs ~/celestia-rs.prev`
before installing) to roll back the same way. A stop costs a few missed
blocks, far from the jail threshold. Never start a second copy of the
node "to test" with the same `priv_validator_key.json`.

#### Saving the consensus WAL for forensics

After a missed block, a refused signature or any consensus surprise, save
the WAL before it rotates away (it keeps about 1 GB, which is hours of
history on Mocha, less under load):

```sh
H=~/.celestia-rs/mocha
tar -C $H/data -czf ~/cs.wal-$(date -u +%Y%m%dT%H%M%SZ).tgz cs.wal   # safe while running
grep -E 'Searching for height|Found|Catchup by replaying' ~/Library/Logs/celestia-rs.log | tail
```

Copying while the node runs is safe (the files are only appended to,
renamed and deleted; at worst the last record of the copied head is cut
short). The files are in Go's format: Go's `wal2json` (celestia-core
`scripts/wal2json`) reads them one file at a time, oldest (lowest
number) first, the head `wal` last. Never edit or delete files in `cs.wal/` on a
running node; on a stopped node a damaged head is repaired on start
(`wal.CORRUPTED` keeps the original, as Go).

### 11.11 Double-sign guard refusal

Log lines `failed signing vote … height regression` / `round regression` /
`step regression` / `conflicting data`, or the start-up error `consensus
start: found signature from the same key`, mean the node refused to sign
because the key already signed at this or a later position. The node does
**not** sign until the chain moves past it. Do this:

1. **Stop and check for a second signer.** Is another node (an old Mac
   setup, a Go `celestia-appd`, a test copy) running with this
   `priv_validator_key.json`? Stop and disable it first. Two signers is
   the one way to get slashed 2% and tombstoned.
2. If no other signer exists, the state file is simply ahead of the
   node's chain state (e.g. after `celestia-rs rollback`, or a restore of
   `data/` from an older copy while keeping the newer state file): start
   the node again and let it catch up; it resumes signing once the chain
   height passes the `height` in `data/priv_validator_state.json`.
3. **Never** delete or edit `priv_validator_state.json` to make the error
   go away, and never run `unsafe-reset-all`-style resets on a validator
   home.
4. For `found signature from the same key` (only with
   `double_sign_check_height` > 0): wait `N` blocks with the node stopped
   after making sure of step 1, then start it again.

One `failed signing vote … conflicting data` right after a restart, at the
height the old process was stopped in, with signing resuming a few blocks
later, was a known bug in builds before the fix for it (2026-10-15): the
old process signed its delayed precommit after SIGTERM (Go aborts that
wait on shutdown), so the restarted node's nil precommit at that height
conflicted. The guard refused correctly; it cost 3 missed blocks on Mocha
at height 1,721,185. Builds with the fix stop without signing: a SIGTERM
timed 0.37 s into the precommit wait at height 1,722,751 left the sign
state at the prevote, the node stopped in 66 ms, and after the restart
there was no refusal and only that one height was missed.

A second restart bug had the same symptom (Mocha heights 1,838,650 and
2,179,423, both auto-update restarts): a SIGTERM that came after the
precommit reached the WAL but before the block committed. The restarted
node replayed its prevote and precommit, then +2/3 precommits from peers
arrived before the block, and it asked the privval for a nil precommit
at the same height and round. The guard refused it, and the signed
precommit was still gossiped. Builds with the fix (2026-10-31) do not
sign a vote of a type the round already holds from this node.

One known cause remains that is not a second signer: a validator whose `data/`
was deleted, except `priv_validator_state.json`, and that state-synced
within seconds of its stop. It has no WAL, so it does not know its last
votes, and it can enter consensus at or just before the height it last
signed. If +2/3 precommits from peers arrive there before the block, it
asks the privval for a nil precommit, and the guard refuses with
`conflicting data`. `step regression` and `height regression` have the
same cause. The guard is correct, and signing resumes when the chain
passes the `height` in `priv_validator_state.json`. In a local devnet, 51
such restarts gave 4 `conflicting data` refusals and no double-sign
evidence. To prevent the refusals, and the `DoubleSignGuardRefused` alert,
wait about a minute between the stop and the state sync. After any other
restart, check every refusal with step 1.

### 11.12 Network upgrades (`halt-height`, `upgrade-info.json`)

Celestia upgrades the app version by validator signalling (no governance
proposal): when a celestia-rs release supports app version N+1,
validators signal, anyone tallies, and the upgrade happens at the height
`try-upgrade` scheduled.

```sh
celestia-rs tx signal signal 11 --from operator --keyring-backend file --home $H \
  --chain-id mocha-5 --gas auto --gas-adjustment 1.3 --gas-prices 0.004utia --wait
celestia-rs tx signal try-upgrade --from operator --keyring-backend file --home $H \
  --chain-id mocha-5 --gas auto --gas-adjustment 1.3 --gas-prices 0.004utia --wait   # once 5/6 signalled
```

celestia-rs is a single binary for every app version it supports (v9 and
v10 today; the v9→v10 switch happens inside `Commit` exactly like Go's
multiplexer), so the normal path is to install the release that supports
the new version **before** the upgrade height (11.10); the node then
crosses the upgrade without stopping. If the running binary has no
handler for the new version, it stops consensus at the upgrade height,
logs `UPGRADE "vN" NEEDED at height: H`, writes `data/upgrade-info.json`
(Go/cosmovisor format, `{"name":"vN","height":H,…}`) and keeps RPC up:
install the new binary and restart (11.10); it resumes at `H`.

Governance can also schedule the canonical `v10` software-upgrade plan while
the chain still reports app version 9. In that case the v9 execution path
halts at `H`; restart the supporting release on the same home and it
authenticates `data/upgrade-info.json` against the identical committed plan
at exactly `H` before mounting the v10 stores and retrying the block. Do not
edit or copy an upgrade-info file between homes. The SDK handler does not
raise the consensus app version on this route, so `Info.app_version` may
remain 9 even though the node correctly executes v10 semantics; the
node-local activation record and the committed v10 stores preserve that
choice across later restarts and state sync.

`--unsafe-skip-upgrades H[,H…]` is the Go-compatible operator override for
clearing a due governance upgrade plan without running its handler. Use it only
for a height the network has explicitly agreed to skip. It is a start-time
option rather than an `app.toml` setting, so supply it again after every restart
before `H`. The node logs `UPGRADE "name" SKIPPED at H: info`, clears the plan,
does not mark it applied, and continues with the same app version. The flag is
also available on `abci` and on the executing `follow` mode; `follow
--light-only` rejects it because no application blocks are executed.

`halt-height` stops the node cleanly before executing a given block, for
a coordinated halt announced by the Mocha operators:

```sh
celestia-rs config set app halt-height <H> --home $H   # takes effect at the next start
sudo launchctl kickstart -k system/org.celestia.celestia-rs
# … the node exits 0 before block <H> (launchd does not restart a clean exit)
celestia-rs config set app halt-height 0 --home $H
# install the new binary, then bootstrap the job again (11.10)
```

### 11.13 State-sync snapshots and missed blocks

Builds before 2026-10-16 wrote the state-sync snapshot inside Commit: on
Mocha at height 1,722,000 (`snapshot-interval` 1500) consensus stopped for
~10 s between `finalizing commit` and `committed block`, the validator
missed heights 1,722,001–1,722,003 and RSS rose from ~0.7 to 1.9 GB.
**On those builds set `snapshot-interval = 0`** (`celestia-rs config set
app state-sync.snapshot-interval 0 --home $H`, then restart).

Current builds write the snapshot on a background thread like Go's
`SnapshotIfApplicable`: Commit returns at once, the snapshot height is kept
from pruning until the snapshot is done, a second snapshot is skipped while
one runs, and a failure is only logged (`failed to create state
snapshot`). Look for `creating state snapshot` / `completed state
snapshot` in the log. A stop during a snapshot abandons it; its partial
directory is removed and never offered to peers. After upgrading, the
interval can go back to 1500.

## 12. Mainnet validator (M14)

Check the app version in a recent committed Mainnet (`celestia`) block
before using version-specific instructions. The v9 execution and v9→v10
upgrade results in ADR 0004 and
`docs/milestones-completed.md` S3 describe historical compatibility.

The procedure is section 11 with:

- `export NODE_HOME=$HOME/.celestia-rs/mainnet`, `--network mainnet` (3
  built-in seeds and 4 persistent peers, tested 2026-11-27), `--chain-id celestia`, RPCs
  `https://rpc.celestia.pops.one` and `https://celestia-rpc.polkachu.com`.
- Real TIA (no faucet). Parameters (2026-10-15): `min_commission_rate`
  0.20, `max_validators` 100 with 96 bonded — the active set is nearly
  full, so the stake needed to enter it is whatever the 100th validator
  has at that time:
  `curl -s "https://celestia-rest.publicnode.com/cosmos/staking/v1beta1/validators?status=BOND_STATUS_BONDED&pagination.limit=200" | jq '[.validators[].tokens | tonumber] | sort | .[0]'`
  (utia; `query staking validators` returns too much for public RPCs).
- Public mainnet seeds die often: on 2026-10-18 all 13 seeds in
  celestia-app's `scripts/mainnet.sh` were dead or unusable. If the log
  shows `Couldn't connect to any seeds` or state sync finds no snapshots,
  take live peers from a public RPC's `/net_info` and set them as
  `persistent_peers` in `$NODE_HOME/config/config.toml`, then restart:
  `curl -s https://rpc.celestia.pops.one/net_info | jq -r '.result.peers[] | "\(.node_info.id)@\(.remote_ip):\(.node_info.listen_addr | split(":") | last)"' | head -12 | paste -sd, -`
  (12 such peers were enough for state sync from height 15,086,000).
  The node dials the seeds only while its address book has nothing else to
  dial, as celestia-core does, so dead `persistent_peers` keep it from
  ever trying them. Remove dead ones rather than adding seeds, and also
  clear them from the address book, which keeps every dialed persistent
  peer: stop the node and delete `config/addrbook.json` (or remove their
  entries) before you restart. On
  2026-11-27 a fresh node (rs-follow-1) found no stable peer from the
  built-in list or from seven archive peers. It state-synced in about 3
  minutes after it got a populated address book (`config/addrbook.json`
  copied from a running node, 2,998 addresses) and that node's 10
  connected peers as `persistent_peers`. To check a candidate list before
  you use it, run `conformance/p2pprobe`. It does the P2P handshake and
  prints each peer's block range; base 1 means the peer serves every block
  from genesis:
  `cd conformance/p2pprobe && go build -o p2pprobe . && ROUNDS=2 ./p2pprobe < peers.txt`
  (one `id@host:port` per line; needs outbound TCP to the peers' P2P
  ports).
  The built-in mainnet list comes from the official lists
  (`https://raw.githubusercontent.com/celestiaorg/networks/master/celestia/seeds.txt`
  and `peers.txt`) and the cosmos chain-registry. On 2026-11-27, a fresh
  home with state sync on got a snapshot offer in 25 s with it. The three
  seeds alone gave no lasting peer that day, so keep live persistent peers
  configured. Public seeds are often full: a node at its inbound limit
  closes the connection right after the handshake, before it sends any
  addresses (a packet capture of `seed.celestia.pops.one` that day showed
  this; it is an RPC full node with full inbound slots). A seeds-only
  bootstrap works only when a seed has a free slot: on 2026-11-27 a fresh
  node with only the three built-in seeds found peers in 2 of 6 attempts
  over 25 minutes, each time through the one seed that accepted it. The
  node retries the seeds on its own, but the built-in persistent peers (or
  a populated address book) are what make a fresh node reliable. To
  refresh them:
  `curl -sL https://raw.githubusercontent.com/celestiaorg/networks/master/celestia/peers.txt | paste -sd, -`.
- Route B with Polkachu's mainnet snapshot
  (`snapshots.polkachu.com/snapshots/celestia/`, ~640 MB snapshot inside).
- A separate machine or home from Mocha, its own consensus key and
  operator key. A hardware-backed or offline operator key
  (`--generate-only` + offline signing works) is the safer choice. For
  the canary the owner accepted (2026-10-20) a `file` keyring on the Mac
  with its passphrase in `~/.celestia-rs/unjail/mainnet`, so that the
  watchdog can unjail (§8); revisit before the stake grows past canary
  size.
- Slashing (queried 2026-10-19): `signed_blocks_window` 10,000,
  `min_signed_per_window` 0.001, `downtime_jail_duration` 60 s, no
  downtime slash, 2% double-sign slash plus tombstoning.
- The v9 → v10 upgrade (celestia-app v10.4.0) is scheduled at height
  **15,116,658** (`curl -s https://celestia-rest.publicnode.com/signal/v1/upgrade`;
  ~2026-10-20 03:40 UTC). Bring the M13 full node to the tip before it.
- M14 is a small-stake canary (stake near the active-set minimum). It
  starts only after the M13 soak and mainnet full-node run and the C1
  canary gate (`MILESTONES.md`); more stake waits for F1.

### 12.1 App-hash halt response

An `AppHashMismatch` alert (`check-apphash.sh` prints `MISMATCH`), or a
node that stops at one height while the network moves on, means the Rust
execution of some block differs from Go's. The node rejects every block
after it (its app hash is in the next header), so it is not at risk of
signing a fork. It cannot sign either, and it is jailed for downtime
after missing 9,990 of 10,000 blocks (about 16 hours on mainnet, with no
slash). This is a consensus finding to fix, not an outage to clear. Do
this, in order:

1. **Pause the automation.** The watchdog restarts a node that is
   behind, and the auto-updater deploys new commits. Neither must touch
   the node until the finding is understood:

   ```sh
   sudo launchctl bootout system/org.celestia.celestia-rs-watchdog
   sudo launchctl bootout system/org.celestia.celestia-rs-auto-update
   ```

2. **Stop the node** (SIGTERM, a clean shutdown):
   `sudo launchctl bootout system/org.celestia.celestia-rs-mainnet`.
3. **Keep the evidence.** Copy, do not move, the state that produced the
   mismatch, before the WAL rotates and before pruning removes the
   height:

   ```sh
   H=<mismatched height>; D=~/apphash-incident-$H; mkdir -p $D
   cp -a $NODE_HOME/data $NODE_HOME/config $D/
   cp ~/Library/Logs/celestia-rs-mainnet.log $D/
   ~/.celestia-rs/bin/celestia-rs-mainnet version --long >$D/version.txt
   packaging/check-apphash.sh http://127.0.0.1:26757 https://rpc.celestia.pops.one >$D/check-apphash.txt 2>&1
   ```

   The copy holds a consensus key: keep it on the Mac, mode 700, and
   never start a node from it.
4. **Do not reset anything.** Never delete or edit
   `data/priv_validator_state.json`, never run a rollback or an
   `unsafe-reset-all`-style reset, and never restore `data/` from the
   copy into the home (§11.11). The sign state must stay where the node
   left it.
5. **Find the split.** Reproduce the height with `celestia-rs follow`
   (§10) from a snapshot before it, compare every tx result and store root
   with Go, then fix the code and pin the input as a regression test
   (`crates/fuzz-diff/tests/regressions.jsonl` or a unit test). Record the
   finding in `docs/security.md`.
6. **Restart on the fixed build only.** Install the fixed binary
   (§11.10), bootstrap the node, and wait until `check-apphash.sh` is OK
   at the tip. Only then unjail and bootstrap the watchdog and
   auto-updater again (the watchdog unjails by itself while
   `~/.celestia-rs/unjail/mainnet` exists). The old build, if started
   instead, stops at the same height again.
