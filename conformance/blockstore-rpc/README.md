# blockstore-rpc

A read-only CometBFT JSON-RPC server over a stopped node's `blockstore.db`
and `state.db`, with no application and no p2p. It is meant as a block
source for replay segments inside our network, so that replays do not depend
on public archive RPCs.

On 2026-11-28 the server read mainnet heights 1–15,559,644 from the
2026-11-03 QubeLabs archive. All 45 sampled RPC results matched the public
P-OPS archive, including validator pages and blocks containing double-sign
evidence. The SHA-256 of the verifier’s complete output was
`0288afed0b1ddbc2710cb55ef908d0ad055db7b2949d3afc722403387b179a17`.
Run the same check when provisioning another archive.

## What it serves

celestia-core's `inspect` routes (`/block`, `/block_by_hash`, `/commit`,
`/header`, `/header_by_hash`, `/validators`, `/consensus_params`,
`/blockchain`, `/block_results`; the tx and block search routes use a null
indexer) plus a minimal `/status`. `/status` reports the stored range: the
latest and earliest heights and hashes come from the block store, and a
client sees heights above it as not yet available.

## Build and run

It builds against celestia-core v0.42.8, the fork used by celestia-app v10,
whose block store reads both key layouts.

    cd conformance/blockstore-rpc
    go build -o blockstore-rpc .
    ./blockstore-rpc -dir /data/bs -backend pebbledb -chain-id celestia -laddr tcp://127.0.0.1:26657

`-dir` holds `blockstore.db` and `state.db`. The mainnet archive uses Pebble.
Both databases must already exist. The server opens them in read-only mode.

## Check before use

Run the verifier with the candidate server and an independent public archive:

    python3 verify.py http://127.0.0.1:26657 https://rpc.celestia.pops.one

It compares canonical JSON bytes for the entire result of `/block`,
`/commit`, `/validators` (every page), and `/consensus_params`. It checks
the chain ID, height and app version, and requires evidence at 8,218,923
and 9,217,879. A successful run prints one SHA-256 digest per request and
exits with status zero.

## Use with replay segments

Check `/status` for the archive’s last block height. For a segment that
crosses that height, give `follow --rpc` a current primary first, a second
independent current RPC next, and the verified archive last. For example,
with the archive listening on the same host:

    --rpc https://rpc.celestia.pops.one,https://public-celestia-rpc.numia.xyz,http://127.0.0.1:26657

The follower reads the tip from the first RPC. It distributes block
requests across all listed RPCs and tries the others if one lacks a height.
