# Changelog

## Unreleased

### Fixed

- A passed proposal that writes a second IBC channel-upgrade error receipt
  now stores the same `failed_reason` as Go at app versions 4, 5 and 12. The
  text named the ibc-go release of app versions 6 to 11, so the node got
  another app hash.

- `install.sh` with a logged-in `gh`, and the macOS auto-updater, refused a
  release whose commit has more than 100 checks, such as v0.8.1. They now ask
  GitHub for the `ci-ok` check only.

- State sync at app versions 1 to 3 stopped when a peer offered a snapshot
  with malformed metadata. The node now rejects that offer and tries the
  next snapshot, as Go does.

- A transaction with `MsgModuleQuerySafe` used other gas than in Go for three
  queries. `VerifyMembership` now charges the proof, and then all gas that
  the transaction used so far a second time, as ibc-go v8 does. The bank
  `SendEnabled` query reads each named denom with `Has` before `Get`. The
  staking `ValidatorDelegations` query reads the migration cursor for each
  delegation.

- An interchain account packet with a message that has no signer option,
  such as `/hyperlane.warp.v1.MsgSetTokenResponse`, now fails with code 1 in
  its acknowledgement, as in Go. It had code 7.

- A transaction that sets a threshold key 9 levels deep, or one with 99
  members, on its account now fails with code 111222, as in Go. Go cannot
  read such an account again: the limits for a stored account are one
  level and one member lower than those for a transaction. Before, the
  transaction succeeded, so the node got another app hash. This applies
  from app version 4.

- A `ClientUpdateProposal` with a client identifier that has other
  characters than letters, digits, `_` and `-` in its client type, such as
  `a.b-1`, now fails with the code and gas of ibc-go v8. Before, it failed
  later with another code.

- The error for a decimal with more than 18 decimal places has the text of
  Go. The text is state when it is the reason that a governance proposal
  failed, so the app hash was different.

- `MsgSubmitProposal` with a message that has no type URL now fails before
  the governance parameters are read, as in Go. An interchain account
  packet can hold such a message, and the gas was different.

- An interchain account packet with a `MsgExec` whose inner message has no
  type URL now fails with code 18 in its acknowledgement, and one with a gov
  v1beta1 `MsgSubmitProposal` whose content has no type URL with code 5, as
  in Go. They had codes 1 and 6, so the app hash was different.

- A governance proposal in a genesis file is now stored with the bytes of
  Go. Go packs each message of the proposal with gogoproto, which writes
  an empty field that cannot be null, such as the `params` of
  `MsgUpdateParams`, and writes a decimal such as a commission rate as an
  integer with 18 decimal places. Before, the app hash was different from
  height 1.

- A passed governance proposal with a message that has no handler now
  fails with the reason of Go, a recovered nil pointer panic. A proposal
  with a `MsgExec` of a message that has no signer option fails with the
  full error text of Go. Only a proposal from a genesis file can hold such
  messages. The reason is state, so the app hash was different.

- A genesis file with an account whose threshold key is 9 levels deep, or
  has 99 members, is now refused, as in Go. The limits of Go for a stored
  account now also apply where `SetAccount`, `RemoveAccount` and the walk
  over all accounts read one. No transaction can store such an account, so
  no result of a transaction changes.

- The IBC `VerifyMembership` query now refuses a client identifier that is
  not in the format of ibc-go v8, such as `07.tendermint-0`, before it
  charges gas, as in Go. Before, the query went on and failed later, so a
  `MsgModuleQuerySafe` with such a query could use other gas than in Go.

- The mempool recheck now keeps a transaction that sends a solo machine
  header to a Tendermint client, as Go does at app versions 10 and 11.
  Before, the recheck removed it with code 111222.

- The hash of an IBC Tendermint header now covers the bytes of its chain
  ID when they are not valid UTF-8, as in Go. Before, the hash was
  different, so a `MsgUpdateClient` or `MsgSubmitMisbehaviour` with such a
  header failed with another code than in Go.

- `export` now writes the iteration keys of an IBC Tendermint client as
  they are in the store, as Go does. Before, each byte of the height that
  is not text (for example a height of 128 or more) became `U+FFFD`, so the
  exported genesis had other keys than the store.

## v0.8.1 (2026-12-26)

### Added

- Deterministic simulation testing (`crates/dst`, `docs/dst.md`): seeded
  fault plans run validator clusters on simulated time and network, with
  seed sweeps, exact replay, a determinism check and shrinking of failing
  plans. A nightly job sweeps new seeds. Its first sweep found a liveness
  stall after restarts, now reproduced by a test.

- The remote-signer end-to-end tests run a validator with celestiaorg/kms
  v0.1.1-celestia, cosmos/kms with `SignRawBytes` added. It proposes
  blocks, signs compact blocks and survives a signer restart. Use it for a
  Celestia validator instead of cosmos/kms v0.1.0, which cannot propose.

- `sdk::address::set_prefixes` sets a process's bech32 prefixes, for
  programs that run another chain with the module crates. The default is
  still `celestia`.

- `celestia_proto::extension::register` adds the messages of another chain,
  from its compiled `.proto` files. Transactions with them are decoded,
  their signers found and their amino JSON sign bytes made as for
  Celestia's messages. The amino JSON encoder also supports `inline_json`,
  which CosmWasm messages use. Nothing changes if no messages are
  registered.

### Changed

- From app version 12, CheckTx reports what a transaction uses of the
  per-block limits, and Info and FinalizeBlock report the limits, as
  celestia-app v12 does. The mempool passes over transactions that do not
  fit the limits when it chooses transactions for a proposal, so they no
  longer take the place of transactions that fit (PROTOCO-4303).

- From app version 12, transactions and blocks follow celestia-app v12's
  message limits and gas (PROTOCO-4304). A block, and so a transaction,
  holds at most 300 SDK messages (600 before), 64 ZK proof messages and
  2,048 ISM signatures. Each additional SDK message costs 20,000 gas, and
  each signature that a multisig ISM recovers costs 36,000. A transaction
  whose gas limit does not cover its ISM signatures is rejected.

- From app version 12, a multisig ISM has at most 100 validators, as in
  celestia-app v12 (PROTOCO-4305). A larger ISM cannot be created, and
  one that is already stored no longer verifies messages.

- The p2p secret connection computes its X25519 secret and Merlin
  transcript with `crypto::x25519` and `crypto::merlin` instead of
  `x25519-dalek` 2 and `merlin` 3. The default node build no longer
  contains curve25519-dalek 4.1.3 (RUSTSEC-2026-0620). The handshake bytes
  are unchanged: the new code matches Go and the old crates on RFC 7748,
  Wycheproof and Go vectors, property tests and differential fuzzing.

- While a block arrives, a node asks each peer for at most a share of the
  parts it still needs, and asks for at most the missing parts plus two
  shares in total (#1027 item 14), as celestia-core v0.43.2 does
  (`requestLimits`, `trimAndSendWants`). Parts held back only because a
  peer has its share go back in that peer's queue in part order, and the
  node asks for them when the peer's parts arrive. The retry still asks for
  every missing part at its usual 2.5 s interval. Before, a node asked one
  peer for up to its concurrency limit and every peer for the same parts.

- A catch-up request for the block a node has just committed is served from
  its block store at once (#1027 item 9), as celestia-core v0.43.2 does.
  Before, the request waited until the node moved to the next height or
  the peer asked again.

- A peer's propagation data channel send queue holds at most 80 MiB
  (#1027 item 16), as in celestia-core v0.43.2. Before, the queue was
  bounded only by its message count (20,000 messages), so a peer that
  stopped reading could make the node hold far more. The p2p layer gets a
  per-channel byte limit (`send_queue_capacity_bytes`); an empty queue
  still takes one message over the limit.

- `MsgCreateClient` for a solo machine compares the public key value of the
  client state and the consensus state as ibc-go does: an empty value and a
  missing value are different.

- After a node commits a block, the propagation reactor fills its
  incomplete copies of that block from the block store and answers the
  requests peers left waiting on them (#1027 item 8), as celestia-core
  v0.43.2 does. Before, such a request was answered only when the peer
  asked again.

- When a polka or a commit is for a block the node already holds as its
  locked or valid block, consensus uses that block at once, as if its parts
  had arrived, and gives it to the propagator for the round
  (celestia-core v0.43.2 `useHeldBlock`). Before, the node fetched the block
  from peers again and waited. The block must match the vote's block ID
  (hash and part-set header).

- A validator restarted with a lock but without the locked block asks its
  peers for the block once, takes it when its parts arrive (also in a later
  round), and can propose it again (#1028), as celestia-core v0.43.2 does.
  With `only_internal_wal`, the consensus WAL now also holds the one
  proposal per round that the node accepted from a peer, so a restarted
  node accepts that block's parts again. These are ordinary peer-message
  records, which every build reads.

- Module queries decode their request as gogoproto does. The error text of a
  request that does not decode is Go's.

- A validator keeps its consensus lock across a restart (#1028), as
  celestia-core v0.43.2 does. The consensus WAL gets a new record type,
  `LockInfo`, written after each precommit that locks, relocks or unlocks,
  and replay restores the lock from it. Before, a validator restarted after
  it precommitted a block came back unlocked and could prevote another
  block in a later round. Builds before the one that skips unknown WAL
  records cut the WAL of the current height at the first `LockInfo`
  record: move back to them only at a height boundary (operator guide,
  "Consensus WAL").

- On replay, a consensus WAL record of a type this build does not know (one
  a newer build added) is skipped with a warning. Before, it was treated as
  corruption: the WAL of the current height was cut at that record. This
  lets a later release add record types (#1028) and still be moved back to
  this one. Builds before this one still cut the WAL at such a record: move
  back to them only at a height boundary (operator guide, "Consensus WAL").

- With a remote signer, a vote, proposal or compact-block signature waits
  for a signer that disconnects and comes back, as Go does (up to 50 tries
  100 ms apart, each waiting up to 3 s for the signer). Before, a signer
  restart or a Horcrux leader change at the wrong moment lost the
  signature, and stopped a single-validator chain for good. A signer
  answer that does not decode now fails with "remote signer sent an
  invalid response" and is not retried.
- From app version 12, a validator votes for a proposal block only if its
  parts are the block's canonical encoding, as celestia-core v0.43 does.
  For another encoding of a block it prevotes and precommits nil, and it
  does not lock on the block or propose it again. It still finalizes the
  block if +2/3 of the voting power precommits it. Below app version 12
  nothing changes.
- End-to-end tests run a validator with tmkms v0.15.0 (softsign and
  YubiHSM 2), tmkms v0.14.0-celestia, a 2-of-3 Horcrux v3.3.3-celestia
  cluster and cosmos/kms v0.1.0 (`conformance/remote-signers/`). cosmos/kms
  cannot propose on Celestia: it has no `SignRawBytes` for compact blocks.

- Block execution keeps the latest value of recently used state keys in a
  cache below gas metering, so a repeated read does not walk its IAVL tree
  (about 5% faster block execution at mainnet height 16.6M, same results).
  `celestia-rs start --value-cache-size` sets its size (default 200000
  entries, at most about 60 MB; 0 turns it off), and
  `--value-cache-verify` checks every hit against the tree.

### Removed

- The stand-alone DA light node (`celestia-rs da-light`) is removed. Run
  [Lumina](https://github.com/celestiaorg/lumina) for a Rust light node. The
  `da-light` command now exits with an error that points to Lumina. The
  `da-light` Cargo feature is kept as an alias for `bridge-p2p`, so existing
  `--features da-light` builds still compile.

### Fixed

- IBC non-membership proofs split their wire fields with the same rules as
  the proof decoder and gogoproto, so the check of the proof's neighbours
  gives the same result as in Go for every encoding that decodes.

- Bank balances that were last written before cosmos-sdk v0.46, as a whole
  `Coin`, are read as in Go. Celestia has none, but older chains do.

- Block propagation gets a block from its original parts when the parity
  parts of the compact block do not decode to it, as celestia-core
  v0.42.11 does. After a failed decode the node drops the parity parts,
  takes no more of them for that proposal, and requests the missing
  original parts. Before, the node kept the parity parts, requested
  nothing more, and did not get the block.

- While a node runs block sync or state sync, its consensus reactor drops
  the `VoteSetMaj23` messages of peers, as it already does for proposals,
  block parts and votes. Peers repeat these messages, so none is lost for
  consensus.

## v0.1.0 (2026-11-27)

### Added

- `celestia-rs debug-bundle` writes a `.tar.gz` of diagnostics to attach
  to a bug report: build and host data, the config with secrets redacted,
  the sign state, the node's RPC state and metrics, and log tails. It never
  includes private keys. See the operator guide's "Reporting a problem".
- `main` is released automatically once a day, from its newest commit that
  passed `ci`, with a plain semver version picked from the conventional
  commit titles since the last release (before 1.0: a breaking change bumps
  the minor version, anything else the patch; no more release candidates)
  and notes grouped by type. PR titles must be conventional commits. Release
  channels
  (`corto`, `mocha`, `mainnet`) move forward on their own as releases soak
  on the network before them. `install.sh --channel <name>` installs a
  channel's release, a new Linux systemd timer follows a channel daily, and
  the Mac auto-updater now follows each node's channel instead of the
  newest release. See "Automatic releases and release channels" in
  `docs/releasing.md`.
- Validators can run the Fibre data availability server inside
  `celestia-rs start` (a port of celestia-app v11's server), so no separate
  Go `fibre` process is needed. It is off by default: enable it with
  `[fibre] enable = true` in `config.toml` or `--fibre` /
  `--fibre-listen-address`. It reports on the gRPC health service and the
  node's Prometheus endpoint, and a Fibre failure never stops consensus.
  `tx valaddr set-host` and `query valaddr provider|providers` register and
  check the provider host. See the operator guide's "Fibre server" section.
- Validators can use compatible Horcrux or tmkms remote signers through
  `priv_validator_laddr`, including Celestia compact-block signing.
- `celestia-rs start --v2-upgrade-height` (and `abci`) sets the v1 to v2
  upgrade height of a chain other than celestia, mocha or arabica, as
  celestia-app's flag does. Without it such a chain never leaves app
  version 1. Give it again after a restart.
- `celestia-rs migrate` prepares a stopped Go `celestia-appd` home for
  celestia-rs. It backs up the config, moves the Go databases to `data.go/`,
  keeps `priv_validator_state.json` and can fill in `[statesync]`.

### Changed

- The node uses mimalloc instead of jemalloc as its memory allocator
  (RocksDB too). Mainnet blocks at heights 558k-658k execute about 6%
  faster; peak memory is about 3-6% higher. `celestia-rs version --long` prints the
  allocator. jemalloc stays available: build with `--no-default-features
  --features rocksdb,jemalloc` (or `rocksdb,memstats` for the heap
  profiler).
- Block execution is about 11% faster at mainnet heights near 560k: a
  walk down the state tree follows the child each node last loaded
  instead of looking every node up in the shared node cache (98% fewer
  lookups). The cache still decides what stays in memory. A cached node
  is now also checked against the hash its parent expects.
- The IAVL node cache defaults to 4,000,000 nodes (was celestia-app's
  781,250 for `start` and 1,000,000 for `follow` and `abci`). At mainnet
  heights near 560k this executes blocks about 6% faster; the cache can
  use about 2.0 GB when full. `init` writes the new value to
  `app.toml`. Homes made before, or migrated from Go, keep
  `iavl-cache-size = 781250` until you edit it, and the node logs a hint
  at startup. 781,250 remains a good setting for machines short of memory.
- Block execution is about 15% faster at mainnet heights near 560k: the
  application database now uses 128 MiB memtables and no longer compacts
  files early because of deletions, which cut background compaction
  writes by about two thirds. Disk use is unchanged; peak memory is up to
  about 200 MiB higher.
- The released node has 13 fewer third-party crates. Block-part erasure
  coding up to 256 shards now uses in-house code that gives the same
  bytes, and the command line no longer colors its help and error text.

### Fixed

- State sync looks for a snapshot more steadily. While it knows no
  snapshot, each 15 s discovery round also redials the persistent peers
  that are not connected. Before, after about three minutes a full peer
  was tried once in many minutes, and a slot that opened was missed.

## v0.1.0-rc.9 (2026-11-23)

### Changed

- The bridge reconstructs recent DA squares from the validator blockstore.
  It retains transaction data only when consensus is about to prune a block
  that remains inside the DA retention window.
- Operators can shorten the 169-hour default DA window with
  `da-bridge.retention-hours` or `--bridge-retention-hours`.

## v0.1.0-rc.8 (2026-11-22)

### Added

- Release builds include the opt-in DA bridge and standalone DA light node.
- Operators can configure DA bridge listeners in the validator's `app.toml`.

### Fixed

- At app version 12, Fibre escrow deposits and withdrawal requests use the
  canonical signer address for account lookups, stored records and events.
- Release archives report the `dist` build profile in `version --long`.

## v0.1.0-rc.7 (2026-11-20)

### Changed

- macOS auto-update follows the newest published release, including release
  candidates, instead of deploying unreleased commits from main. It verifies
  the tagged commit and release version before the existing Mocha-first
  rollout, health checks and rollback.

## v0.1.0-rc.6 (2026-11-20)

### Changed

- Implement the Celestia app v11 emergency restrictions on Celestia mainnet,
  Mocha, and Corto. Frozen accounts follow Go's recovery transfer, fee,
  fee-grant, authorization, reward withdrawal, and Fibre rules.
- Compare the v11 upgrade boundary against tagged Go ABCI responses,
  including the embedded node's uninterrupted transition and restart replay.
- Prepare version-gated v12 behavior while retaining the v11 execution
  rules at the v11 upgrade boundary.
- Runtime metadata now declares celestia-app v10.6.0 and celestia-core
  v0.42.8 as the explicit compatibility targets.

### Fixed

- Activate the bundled v11 handler at the committed upgrade height without
  restarting the embedded node.
- Validator signing fails if the parent directory of its signing-state file
  cannot be opened or synced. Directory metadata is synced before returning
  a signature, with a final full file sync on macOS after the rename.

## v0.1.0-rc.5 (2026-10-26)

### Fixed

- IBC Tendermint client errors retain Go's trusted heights, validator-set and
  hash details, elapsed/trusting-period values, concrete client-state types and
  upgrade proof paths. These details can be persisted as a governance
  proposal's `failed_reason`, so matching them prevents an app-hash split.
- IBC channel handshake errors include the negotiated connection version and
  the actual version list using Go's gogoproto text formatting.
- IBC channel-upgrade timeout follows ibc-go's local/counterparty connection
  operand check, and upgrade/packet errors preserve Go's value formatting,
  commitment arrays and ordered-timeout sequence details.
- IBC packet and acknowledgement JSON normalizes decoded strings to their
  lossless Go representation; packet-forward receiver derivation hashes the
  original bytes, and ICA host metadata gives protobuf JSON field names
  precedence over snake-case aliases like gogoproto jsonpb.

## v0.1.0-rc.4 (2026-10-25)

### Fixed

- Staking, slashing and distribution parameter updates preserve omitted
  LegacyDec fields through validation, rejecting nil values in Go's order
  instead of accepting them as explicit zero; unsupported validator key-type
  errors also use Go's slice formatting.

## v0.1.0-rc.3 (2026-10-25)

### Fixed

- Node startup and repeated initialization refuse incomplete validator
  key/signing-state pairs instead of silently resetting signing history.
- State sync preserves its mounted stores after a rejected snapshot offer
  and reconciles v9/v10 stores when replacing an abandoned restore.
- Historical v9 Hyperlane VerifyDryRun queries retain their original gas
  limit behavior; the v10.5.0 cap applies to current-version queries.
- v9/v10 fee overflow, signed-gas and priority behavior now matches Go at
  integer boundaries covered by generated ante vectors.
- `NewCoins`, circuit address codecs, valaddr byte lengths, IBC delay
  errors, transaction decoding and blob rejection details match the
  pinned Go implementation at newly covered boundaries.
- RustCrypto elliptic-curve dependencies are upgraded past
  RUSTSEC-2026-0387.
- Redelegating the last shares away from an unbonded validator fails
  with `validator does not exist` like Go (`Unbond` removes the validator
  and `getBeginInfo` returns its lookup error); Rust completed it
  (app-hash split, `docs/security.md` 99). #74
- ICS-20 `MsgTransfer` receiver and memo limits count Go bytes (an invalid
  UTF-8 byte is one), so `CheckTx` fails the same way as Go
  (`docs/security.md` 100). #78
- Hyperlane's `Coins.Validate` prints a non-positive first coin whole
  (`coin -1utia amount is not positive`) like Go, so a failed gov
  proposal stores Go's `failed_reason` (app-hash split,
  `docs/security.md` 101). #79
- A `StakeAuthorization` of an unknown type panics with Go's text and its
  `cosmossdk.io/errors` frame (`... with types.AuthorizationType: unknown
  authorization type [celestiaorg/cosmos-sdk@v0.52.12/x/staking/types/authz.go:193]`),
  so a failed gov proposal stores Go's `failed_reason` (app-hash split,
  `docs/security.md` 102). #80
- IBC JSON (ICS-20 packet data, acknowledgements) writes `\b` and `\f`
  as Go 1.22+'s `encoding/json` does, not `\u0008` / `\u000c`: a
  transfer whose strings contain either byte stores the packet commitment
  Go stores (app-hash split, `docs/security.md` 103). #81
- authz spend limits are subtracted as Go's `Coins.safeAdd` does: an
  unsorted stored limit panics (`Coins (self) must be sorted`) and equal
  denoms are summed, so a `MsgExec` through such a grant fails like Go
  (app-hash split, `docs/security.md` 104). #85
- Gov `MsgUpdateParams` fails with Go's `Params.ValidateBasic` texts
  (`voting period must be positive: 0s`, `quorom cannot be negative: ...`),
  so a passed proposal whose params are invalid stores the same
  `failed_reason` as Go (app-hash split, `docs/security.md` 97). #71
- IBC connection version negotiation errors (`ConnOpenTry`'s `PickVersion`,
  `ConnOpenAck`'s unsupported selected version) print the versions in
  gogoproto's text form like Go, so a failed gov proposal stores Go's
  `failed_reason` (app-hash split, `docs/security.md` 98). #72
- `celestia-rs start` points the app's RPC-backed gRPC services
  (`cosmos.base.tendermint.v1beta1.Service`, `GetTx`, `GetTxsEvent`,
  `BroadcastTx`, `TxStatus`, gas estimation) at its own RPC listener, like
  Go's in-process client; they failed with `no RPC client is defined in
  offline mode`.
- `GetNodeInfo` reports the node binary's version (it reported the `app`
  crate's `0.0.1`), git commit, build profile and Rust toolchain.

## v0.1.0-rc.2 (2026-10-19)

### Added

- Release process without manual tags (`docs/releasing.md`): the `prepare
  release` workflow opens a PR made by `cargo xtask bump-version <version>`
  (the binary crate's version, Cargo.lock and the CHANGELOG section);
  merging it makes `release.yml` tag the commit, build, check that each
  binary reports the version, and publish with the CHANGELOG section as
  notes. A hand-pushed tag that doesn't match the crate version fails.

- One-line installer, `scripts/install.sh` (README "Install"): installs or
  updates the latest release to `~/.celestia-rs/bin` and adds it to `PATH`
  (sh, bash, zsh, fish), verifying the archive's SHA-256; `--version`,
  `--prerelease`, `--no-modify-path`, `--uninstall`. Tested against a mock
  GitHub by `scripts/test-install.sh`, and against the real releases on
  macOS and Linux by `.github/workflows/install.yml`.

- `TxDecodeAmino` / `TxEncodeAmino` at app version 9 use celestia-app
  v9.0.8's amino type graph (hyperlane-cosmos v1.1.0 names), dumped by
  `conformance/aminoschema` built with `-tags v9`.

- Release readiness for the Mac Mini validator: `[profile.release]`
  (`panic = "unwind"`, `overflow-checks = true`) and `[profile.dist]` (fat
  LTO, one codegen unit); a `macos-14` CI job (release build, CLI smoke,
  core unit tests, a devnet-conformance replay); a `v*`-tag release
  workflow (aarch64-apple-darwin, x86_64 / aarch64 Linux, SHA-256); a
  launchd plist, a systemd unit and `check-apphash.sh` under `packaging/`;
  the Mocha (M13) and mainnet (M14) validator runbooks in
  `docs/operator-guide.md` §11-12.
- `query slashing signing-info <valcons>`, `query slashing signing-infos`
  (all validators' signing infos, first page as Go's default) and
  `query slashing params`; `start` honors `config.toml [consensus]
  double_sign_check_height` (Go's start-up double-sign check). #47
- `tx slashing unjail` (the signer's validator, as Go).
- `--features memstats` (jemalloc heap gauges and heap profiler) and always-on
  `memstats_*` Prometheus gauges (RocksDB cache / data bytes per database,
  IAVL node cache length, threads, open files).
- `SOAK_PROFILE=memory` soak (no chaos, per-node memory samples,
  `soak/memreport.py`) and the B1 benchmark harness `conformance/bench/`
  (heavy-chain generator, app-only ABCI replay of Go vs Rust, block sync,
  startup and state sync); reports in `docs/benchmarks/`.
- Added M2 replay-state acceptance-loader support for
  `replay-state.json.zst` so large DB-backed fixtures can be committed
  compressed while retaining the JSON schema.
- Made fixturegen write zstd-compressed JSON when an output path ends in
  `.zst`.
- Added SDK-compatible `x/auth` module accounts for the fee collector and
  staking pools, preserving interface wrappers across sequence updates and
  matching Go account/index bytes.
- Added `MsgDelegate` execution across staking and bank stores with exact SDK
  share arithmetic, validator power-index updates, module-pool transfers,
  events, and Go-generated conformance vectors.
- Started the M4 `x/staking` keeper with SDK v0.50-compatible validator and
  delegation primary storage, reverse indexes, and Go-generated state vectors.
- Added SDK-compatible `MsgSend` and single-input `MsgMultiSend` routing to
  `bank`, including atomic output aggregation and Go-matched transfer events.
- Added the first M4 `x/bank` checkpoint with exact SDK v0.50 balance, reverse
  denomination index, and supply encodings; 256-bit transfers and mint/burn
  accounting; ante fee deduction; and Go-generated conformance vectors.
- Started M4 with a Cosmos SDK v0.50-compatible `x/auth` base-account keeper:
  exact account collection and global account-number encodings, CRUD and
  allocation behavior, ordered iteration, ante account-trait integration, and
  Go-generated conformance vectors.
- Added canonical `SIGN_MODE_LEGACY_AMINO_JSON` sign-byte generation for the
  staking delegate and distribution reward message shapes in the M3 mainnet
  corpus. The full, non-ignored acceptance test now matches Go gas, events,
  signatures, sequences, and fee movement for all 1,062 transactions.
- Added per-case persistent and transient KV operation traces to the M3
  mainnet ante corpus. The Rust runner prices those measured operations with
  the app-v6 Cosmos SDK gas schedules and now matches the complete Go outcome
  for all 1,057 direct-sign transactions; only five legacy Amino JSON cases
  remain before the full acceptance test can be enabled.
- Added optional KV gas-isolation profiles to the Go `antereplay` oracle so M3
  can measure persistent and transient keeper operation counts and byte totals
  independently. The first mainnet case's 44,018 storage gas now decomposes
  exactly into the SDK gas schedule instead of being treated as an opaque
  fixture delta.
- Added Cosmos SDK-compatible ordered ante events for fee transfers, fee payer,
  account sequence, and signature indexing. A non-ignored M3 integration test
  now byte-matches those events for all 1,057 direct-sign transactions in the
  committed mainnet corpus and identifies the five remaining legacy Amino JSON
  cases explicitly.
- Wired `fixturegen ante-mainnet-tx-corpus` to compute real Go ante outcomes by
  invoking the `antereplay` binary (`--ante-replay-bin`) as a subprocess: the
  replay boundary now runs as a single batch (reusing one in-memory app across
  all cases), maps the results into each case's `expected` envelope, and derives
  the stable `error` code from the ABCI code. Replaces the pending-replay stub.
  Verified end-to-end against a mainnet archive.
- Added the `antereplay` command: a JSON stdin/stdout CLI that reads a batch of
  transaction-validation cases, replays each through the celestia-app v6 ante
  handler, and writes the outcome envelopes (ok, code, codespace, gas, events,
  signer sequences, balances). This is the subprocess boundary `fixturegen`
  invokes to produce the corpus `expected` outcomes.
- Added the `antereplay` per-case replay engine (`Replayer` / `ReplayCase`):
  reuses one in-memory app across cases via isolated cache-branched contexts and
  builds each run context from the case's chain ID, block height, run mode, and
  minimum gas prices, then injects the case state and replays. A tx that fails
  to decode is reported as a Cosmos SDK tx-decode rejection. Verified that a
  `celestia`-chain-id signed tx is accepted, an insufficient min gas price is
  rejected, and malformed bytes report ABCI code 2.
- Added `antereplay` full envelope capture (`Replay`): on a successful ante run
  it records ante gas, ABCI events, post-run signer sequences, and post-run
  fee-payer balances; on failure it records the ABCI code and codespace. Also
  established the two context requirements for faithful replay — the run context
  must carry the signing chain ID (`WithChainID`) and a positive block height
  (`WithBlockHeight`), since at height 0 the ante verifies against account
  number 0.
- Added `antereplay` ante execution: `NewAnteHandler` builds the celestia-app
  v6 ante decorator chain from the app keepers (mirroring `app.New`), `DecodeTx`
  decodes corpus `TxRaw` bytes, and `RunAnte` runs a decoded tx and captures the
  `Outcome` (ok, ABCI code, codespace, gas wanted/used).
- Added `antereplay` snapshot state injection (`InjectState`): sets the per-case
  account snapshot (address, number, sequence, public key) and funds spendable
  fee balances into the in-memory celestia-app keepers so the ante handler
  observes the pre-ante on-chain state. `NewCorpusApp` is now genesis-initialized.
- Added the `conformance/antereplay` Go module scaffold: an isolated module
  (separate from `fixturegen` so celestia-app's cosmos-sdk fork replaces do not
  leak into the other generators) that builds an in-memory celestia-app v6
  instance to serve as the M3 mainnet-tx-corpus Go ante replay oracle, with a
  smoke test and a `1.25` CI build job.
- Made `fixturegen ante-mainnet-tx-corpus` unwrap Celestia `BlobTx`
  (PayForBlobs) wrappers to their inner Cosmos SDK `TxRaw` before decoding, so
  real mainnet blocks (which are dominated by blob transactions) can be
  sampled. The recorded `tx_hash` remains the on-chain hash of the wire bytes.
- Added an RPC `abci_query` state-hydration path to
  `fixturegen ante-mainnet-tx-corpus`: when `--db-dir` is omitted, pre-block
  account and fee-balance state is loaded from the CometBFT RPC endpoint via
  `/store/{acc,bank}/key` queries instead of a local application DB, so the
  corpus can be generated against a Celestia archive node. Verified live
  against a mainnet archive at an app-v6 height.
- Added `ante::Error::abci_code` and `ante::Error::codespace` so each ante
  rejection exposes the Cosmos SDK v0.50 ABCI `(code, codespace)` pair the M3
  mainnet corpus runner needs to compare Rust rejections against Go results.
- Wired the M3 mainnet-tx-corpus runner to compare the Go ABCI `code` and
  `codespace` for rejected transactions against the Rust ante error, replacing
  the previous "uncompared Go ABCI fields" guard; the free-form Go `log` plus
  rejected-tx gas/events/signer fields remain explicitly uncompared.
- Added `ante::Error::stable_code`, the canonical snake_case `expected.error`
  identifier the M3 corpus records per rejection, and switched the
  `m3-integration` runner to it so the runner and Go generator share one
  spelling per variant.
- Added `ante` API tests for previously-untested rejection surfaces: a fee
  payer with no spendable balance, deliver-mode account writer failures, and a
  non-secp256k1 signer public key.
- Added the M3 transaction-and-ante milestone index plus the first `ante`
  crate spec, defining the transaction validation, signature, gas, fee, and
  account-state trait boundary for the next implementation section.
- Started the Tier-3 `ante` crate with the public ante skeleton, gas-meter
  behavior, stateless `TxRaw` validation, and focused API tests.
- Expanded `ante` API coverage for signed deliver-mode execution, sequence
  increments, public-key persistence, sequence mismatches, and invalid
  signatures.
- Added `ante` fee-path coverage for explicit fee payers, minimum gas-price
  checks, insufficient fees, and insufficient funds without sequence mutation.
- Added the first Go-generated `ante` conformance fixture for stateless
  transaction validation and registered it with `xtask refresh-fixtures`.
- Added Go-generated `ante` SIGN_MODE_DIRECT signature/account-state
  conformance fixtures covering signer extraction, sequence drift, stored
  public-key mismatches, invalid public keys, and bad signatures.
- Added Go-generated `ante` fee conformance fixtures for minimum gas prices,
  implicit and explicit fee payers, insufficient fees, insufficient funds, and
  fee balance deductions.
- Added Go-generated `ante` gas conformance fixtures for tx-size gas,
  signature-verification gas, simulate mode, and out-of-gas failures.
- Added Go-generated `ante` malformed transaction fixtures for protobuf,
  signer-info, public-key, sign-mode, and fee validation error mapping.
- Added the `m3-integration` acceptance scaffold with the ignored
  `mainnet_tx_validation_matches_go` entry point for the pending mainnet
  transaction corpus.
- Added the M3 mainnet transaction corpus fixture contract for the pending
  `ante-mainnet-tx-corpus` generator and acceptance runner.
- Added compressed `.json.zst` fixture-loader support for the pending M3
  mainnet transaction corpus.
- Added metadata sidecar validation for the pending M3 mainnet transaction
  corpus fixture.
- Added the `ante-mainnet-tx-corpus` fixturegen command scaffold with
  deterministic mainnet transaction sampling and metadata construction.
- Expanded the pending `ante-mainnet-tx-corpus` fixturegen scaffold to decode
  sampled `TxRaw` bytes into signer, fee, and signature metadata.
- Added SDK-auth/bank hydration-key planning for sampled mainnet ante
  transactions, including explicit and implicit fee-payer balance lookups.
- Added DB-backed pre-block account and fee-balance hydration for the pending
  M3 mainnet ante transaction corpus generator.
- Added deterministic M3 mainnet ante corpus case assembly from sampled
  transactions and hydrated account/balance state, with Go ante replay isolated
  behind an explicit adapter boundary.
- Wired the pending M3 mainnet ante corpus generator to write the assembled
  corpus and metadata sidecar once a replay adapter supplies expected Go ante
  outcomes.
- Expanded the ignored M3 mainnet transaction acceptance runner to deserialize
  the documented corpus schema, hydrate account and fee snapshots, execute the
  Rust ante handler by run mode, and compare every currently exposed ante
  outcome field.
- Added non-ignored M3 acceptance-runner smoke coverage using the existing
  Go-generated `ante` gas fixture as a one-case synthetic corpus.
- Added non-ignored M3 acceptance-runner rejection smoke coverage using the
  existing Go-generated `ante` fee fixture as a one-case synthetic corpus.
- Added non-ignored M3 acceptance-runner guard coverage for unsupported Go
  ABCI result fields and rejected-transaction details that Rust does not yet
  compare.
- Added `cargo xtask repo-health` to codify the local fmt, clippy, test,
  fixturegen, and fixture-inventory gates before moving between milestone
  sections.
- Added a DB-backed `fixturegen replay-state` utility plus the M2 replay-state
  fixture hardening spec for replacing the synthetic M2 acceptance window with
  real mainnet state diffs.
- Added a compressed, DB-backed M2 mainnet replay shard for the empty `signal`
  and `zkism` stores at heights `11350567..=11350568`, including source
  metadata.
- Added the Tier-0 `encoding` crate with protobuf, varint, hex, base64, and
  Celestia bech32 helpers plus Go-generated conformance fixtures.
- Added the Tier-0 `crypto` crate spec and updated the M1 index after the
  `encoding` merge.
- Added the Tier-0 `merkle` crate spec so both post-`encoding` parallel crates
  are ready for implementation.
- Added the Tier-0 `merkle` crate with CometBFT-compatible simple Merkle roots,
  inclusion proofs, malformed proof checks, and Go-generated conformance
  fixtures.
- Added the Tier-0 `crypto` crate with CometBFT Ed25519, Cosmos SDK
  secp256k1, and `blst` BLS12-381 helpers plus Go-generated conformance
  fixtures.
- Added the Tier-1 `tendermint-types` crate spec for CometBFT headers,
  commits, validator sets, votes, proposals, canonical sign bytes, and
  fixture requirements.
- Started the Tier-1 `tendermint-types` crate with domain types, protobuf
  conversion, header hashing, canonical sign-byte helpers, and CometBFT
  header conformance fixtures.
- Expanded the Tier-1 `tendermint-types` crate with validator, commit,
  canonical sign-byte, malformed protobuf conformance fixtures, stricter
  validation, and coverage above the M1 threshold.
- Added the Tier-1 `cosmos-types` crate spec for Cosmos SDK transaction raw
  bytes, direct sign docs, auth info, coins, public-key `Any`, and Celestia
  address helpers.
- Started the Tier-1 `cosmos-types` crate with Celestia address helpers, coins,
  protobuf `Any`, secp256k1 public-key packing, Cosmos SDK transaction domain
  types, raw transaction hashing, direct sign bytes, and focused API coverage.
- Added Go-generated `cosmos-types` conformance fixtures for Celestia
  addresses, coins, public keys, direct sign docs, raw transaction hashes, and
  malformed Cosmos SDK protobuf/domain cases.
- Added the Tier-1 `abci-types` crate spec for CometBFT ABCI++ request/response
  envelopes, vote extensions, validator updates, events, tx execution results,
  and snapshot protocol types.
- Started the Tier-1 `abci-types` crate with CometBFT v0.38 ABCI++ protobuf
  re-exports, request/response envelope wrappers, event/tx-result/snapshot
  domain types, validator updates, misbehavior descriptors, commit info, vote
  extensions, and focused API coverage.
- Added Go-generated `abci-types` conformance fixtures for ABCI++ request and
  response envelopes, vote extensions, events, tx execution results, snapshots,
  validator updates, and malformed protobuf/domain cases.
- Added the Tier-1 `nmt` crate spec for Celestia namespaced Merkle tree roots,
  namespace proofs, subroot path calculation, and Go conformance fixtures.
- Started the Tier-1 `nmt` crate with fixed namespace IDs, namespaced hashing,
  ordered tree roots, namespace inclusion/absence proof verification, subroot
  path calculation, and focused API coverage.
- Added Go-generated `nmt` conformance fixtures for primitive hashes, ordered
  tree roots, namespace/range proofs, subroot paths, and malformed domain
  cases.
- Added the Tier-1 `shares` crate spec for Celestia namespaces, fixed-size
  shares, compact transaction shares, sparse blob shares, padding, parsing, and
  Go conformance fixtures.
- Started the Tier-1 `shares` crate with 29-byte namespaces, info/reserved
  bytes, fixed-size share layout, compact and sparse splitting/parsing helpers,
  padding constructors, index-wrapper encoding, and focused API coverage.
- Added Go-generated `shares` conformance fixtures for namespaces,
  info/reserved bytes, builders, compact transactions, sparse blobs, padding,
  and malformed share cases.
- Added the Tier-1 `square` crate spec for original data square layout,
  wrapped PFB placement, blob commitment rules, erasure extension, DAH roots,
  and Go conformance fixtures.
- Started the Tier-1 `square` crate with blob transaction wrapper encoding,
  inclusion-rule math, square sizing, `write_square` layout, and focused API
  coverage.
- Expanded the Tier-1 `square` crate with builder/export mechanics, wrapped
  PFB index assignment, transaction/blob share ranges, and square
  deconstruction helpers.
- Added `square` blob share commitment helpers with 29-byte namespace NMT
  roots and Merkle mountain range sizing.
- Added the `square` data availability header value type with protobuf
  conversion, root-count validation, and DAH hash calculation.
- Added `square` Leopard erasure coding, extended data-square import/export,
  row/column root calculation, and DAH construction from EDS roots.
- Added initial Go-generated `square` conformance fixtures for power-of-two
  sizing helpers and blob inclusion-rule placement.
- Added Go-generated `square` conformance fixtures for blob transaction
  wrappers and blob share commitments.
- Added Go-generated `square` conformance fixtures for builder/export behavior,
  ordered construction errors, share ranges, and wrapped PFB indexes.
- Added Go-generated `square` conformance fixtures for direct square layout,
  empty squares, wrapped PFB extraction, and malformed square sizes.
- Added Go-generated `square` conformance fixtures for transaction and blob
  share ranges, including non-PFB and out-of-range errors.
- Added Go-generated `square` conformance fixtures for square deconstruction,
  blob transaction reconstruction, and PFB decoder error handling.
- Added Go-generated `square` conformance fixtures for Leopard erasure
  extension, DAH roots/hashes/protobuf, and malformed square inputs.
- Added signer-aware share version 1 support for `shares` sparse blobs and
  `square` blob transaction wrappers.
- Added a cached mainnet block DAH fixture for height 10126899 and the
  `m1-integration` acceptance scaffold.
- Made the `square-mainnet-blocks` fixture generator consume every embedded
  `mainnet_block_*.json` testdata file and aligned fixturegen CI with Go
  1.24.11.
- Added a `square-fetch-mainnet-blocks` fixturegen utility to cache CometBFT
  RPC block responses for future mainnet corpus expansion.
- Expanded `square-mainnet-blocks` to 100 cached mainnet app-v6 blocks and
  marked M1 complete.
- Added the M2 state-and-storage spec index and the first M2 `iavl` crate spec.
- Started the Tier-2 `iavl` crate with an in-memory mutation API, version
  commits, deterministic root hashing, range iterators, and placeholder proof
  material.
- Added Go-generated `iavl` conformance fixtures for roots, iterators,
  ICS-23 proof bytes, and malformed API cases, then aligned Rust IAVL root
  hashing and versioned AVL tree shape with Go for committed root/iterator
  fixtures.
- Replaced placeholder `iavl` proof operations with fixture-backed ICS-23
  membership and non-membership proof bytes plus root verification.
- Expanded `iavl` malformed coverage for invalid proof verification inputs,
  proof operation payload mismatches, and impossible private node shapes.
- Added the M2 `kvstore` crate spec for IAVL-backed KV access, cache branches,
  prefix stores, gas accounting, and conformance fixtures.
- Started the Tier-2 `kvstore` crate with an IAVL-backed store, write-back
  cache, prefix-scoped view, gas-metered access, SDK byte helpers, and focused
  API coverage above the M2 threshold.
- Added Go-generated `kvstore` conformance fixtures for basic IAVL-backed
  operations, cache write-back, prefix stores, gas accounting, and malformed
  API cases.
- Added the M2 `ics23-proofs` crate spec for SDK proof-op wrapping,
  membership / non-membership verification, simple commitment proofs, and
  conformance fixtures.
- Started the Tier-2 `ics23-proofs` crate with SDK proof-op wrappers, IAVL
  membership / non-membership verification, batch and compressed proof root
  calculation, CometBFT `ProofOp` protobuf compatibility, and focused coverage
  above the M2 threshold.
- Added Go-generated `ics23-proofs` conformance fixtures for IAVL commitment
  ops, simple Merkle store-root proofs, CometBFT `ProofOp` / `ProofOps`
  encoding, and malformed proof-op cases.
- Added the M2 `multistore` crate spec for Cosmos SDK commit info protobufs,
  deterministic multi-store app hashes, store-root proof ops, and cache
  multi-store behavior.
- Started the Tier-2 `multistore` crate with in-memory store mounting,
  commit-info protobuf encoding, deterministic app-hash composition,
  store-root proof ops, commit history, and clone-backed cache multi-store
  write-back.
- Added Go-generated `multistore` conformance fixtures for app-hash commits,
  cache multi-store write-back, store-root plus IAVL proof-op chaining, and
  malformed multi-store cases.
- Added the `m2-integration` acceptance scaffold with a Go-generated
  mainnet-height state-diff fixture that verifies Rust multi-store app hashes
  against Go SDK roots.

### Changed

- The consensus WAL rotates like Go's (`libs/autofile.Group`) instead of
  dropping old heights: `data/cs.wal/wal` is rotated into `wal.000`,
  `wal.001`, ... at 10 MB, the oldest files are deleted above 1 GB in
  all, buffered records are fsynced every 2 s (votes and proposals the
  node signs are still fsynced before they are sent), and start-up replay
  searches the files newest to oldest with Go's corrupted-record handling
  and head repair. Go and Rust read each other's WAL groups with the same
  results (`conformance/consensusvectors/wal`). An existing head-only WAL
  is used as is; no migration. OPEN_QUESTIONS #6.
- `celestia-rs` uses jemalloc as its global allocator by default (feature
  `jemalloc`): on glibc malloc a 4.5 h memory soak showed RSS at 4.9x the
  live heap and rising, with jemalloc ~1.3x and flat
  (`docs/benchmarks/memory.md`).
- Made replay-state fixture metadata derive the Go runtime, Go module
  versions, and full regeneration command from the generator inputs.
- Made `fixturegen ante-mainnet-tx-corpus` drop replay-rejected committed-tx
  cases: because every sampled tx was accepted on-chain, a replay rejection
  means the replay could not reproduce Go's outcome (e.g. an unhydrated feegrant
  allowance or a same-block sequence bump), so those cases are dropped with a
  log rather than emitted as `ok=false`. Added `--min-accepted-cases` to fail
  the run when too few accepted cases survive.
- Updated the M2 integration acceptance loader to prefer the pending
  DB-backed replay-state fixture while retaining the synthetic state-diff
  fixture as fallback.
- Trimmed redundant derived ODS share dumps from the 100-block
  `square-mainnet-blocks` fixture so the generated corpus stays below
  repository single-file warning thresholds while preserving DAH root coverage.

### Fixed

- The 07-tendermint `client state height < proof height` error prints the
  heights as Go's `%d` does (`{1 20}`), so a failed gov proposal stores
  the same `failed_reason` as Go (app-hash split on the v9 -> v10 upgrade
  path, `docs/security.md` 91). #59
- `version --long` prints the git `commit:` (`-dirty` for a modified
  work tree; `CELESTIA_RS_GIT_COMMIT` for builds outside a checkout,
  else `unknown`) and the `build_profile:`, and no longer prints the bare
  version line first (Go prints only the long form). #45
- `config set` reports an unknown key as `key "…" not found` instead of
  `"…" is a table, not a value`, and suggests the fully qualified key
  when the name exists in a section (`did you mean
  state-sync.snapshot-interval?`). #46
- The conformance and benchmark scripts edit files with `sed -i.bak` (and
  remove the backup) instead of GNU-only `sed -i`, so they run with BSD
  sed on macOS. #48
- `tx … --generate-only --from <celestia1…>` no longer opens the keyring
  (Go's `GetFromFields`): a `file` keyring asks no passphrase and works
  without a TTY. `--gas auto` with an address `--from` fails like Go
  (`.info: key not found`). OPEN_QUESTIONS #5.
- Populated the standalone Go ante replay context's transaction bytes so
  celestia-app charges its production transaction-size gas in generated corpus
  outcomes.
- Hydrated RPC-backed ante corpus cases from each transaction's own pre-block
  state instead of a single corpus-wide snapshot, with a post-block account
  fallback for accounts created earlier in the same block.
- Retried transient CometBFT RPC failures in fixture generation, honoring
  `Retry-After` for rate limits and using bounded backoff for archive-node
  `429`, `502`, `503`, and `504` responses.
- Isolated `antereplay` captured ante events from state injection: `ReplayCase`
  now resets the event manager after injecting account/balance state, so bank
  minting events emitted while funding balances no longer leak into the
  captured ante events. Found by replaying a real mainnet PayForBlobs tx, which
  the oracle correctly accepted but whose events were polluted by the injection.
- Propagated custom initial versions into IAVL, KV store, and multistore child
  commits so high-height roots are hashed with the intended first commit
  version instead of version one.
- Fixed the DB-backed replay-state fixture generator to mount app stores from
  the root DB's per-store prefixes and use the current mainnet app-v6 store
  names by default, including empty-store mount planning across the full
  requested height range.
- Hardened the DB-backed replay-state fixture generator to filter app hashes to
  mounted stores and reject non-empty pre-start bootstraps that cannot preserve
  historical IAVL node versions from key/value diffs alone.
- Fixed cross-block/same-block sequence drift in the `ante-mainnet-tx-corpus`
  hydrated state: each signer account's sequence is now set to the
  transaction's own declared signer sequence (its correct pre-ante value for a
  committed tx) instead of the single start-1 snapshot sequence, while keeping
  the hydrated account number and public key. Against a mainnet archive this
  cut replay rejections across five blocks from 18 to 1 (the remaining drop is
  an unhydrated feegrant tx).
- Deferred `ante` Deliver-mode public-key and sequence writes until after fee
  validation so insufficient-fee and insufficient-funds failures leave account
  state unchanged.
- Made `ante` reject transactions with no fee field when any configured
  minimum gas price is nonzero.
