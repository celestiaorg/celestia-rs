# blockstore-rpc

A read-only CometBFT JSON-RPC server over a stopped node's `blockstore.db`
and `state.db`, with no application. It is meant as a block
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

## Block sync peer

With `-p2p-laddr` the same process is also a p2p peer that serves block
sync, so a node syncing from genesis (celestia-rs or Go) can take every
stored height from it:

    ./blockstore-rpc -dir /data/bs -laddr tcp://127.0.0.1:26657 \
        -p2p-laddr tcp://0.0.0.0:26656 -node-key /data/p2p/node_key.json

It logs `block sync peer: <node id>@<address>`. The peer answers
StatusRequest with the stored base and height and BlockRequest with the
stored block, and requests nothing. It has no PEX, no mempool and no
consensus. It advertises the block propagation and CAT mempool channels,
because Go and celestia-rs nodes refuse a peer without them, and drops what
arrives there. It reads the next 32 heights ahead of each request, removes
the per-connection rate limit and flushes every 1 ms. Keep the listener
inside a private network: it verifies nothing about its peers.

On the syncing node, in `config.toml` `[p2p]`:

    persistent_peers = "<node id>@<host>:26656"
    pex = false
    addr_book_strict = false       # the peer has a private address
    flush_throttle_timeout = "1ms" # the default 100 ms delays every request

On 2026-11-30 a probe on a c3-standard-8 in the same zone drained mainnet
blocks from the 6 TB pd-balanced archive (n2-standard-8, cold cache) at
238 MB/s (302 blocks/s) around height 3,400,000 with 10 requests pending
and at 228 MB/s with 2 pending: the disk limit of that machine type.
Without the read-ahead and with the 100 ms flush, 2 pending requests gave
14 blocks/s. A celestia-rs node (71c492c1) with this peer alone synced
heights 1–22,000, 3,300,002–3,306,000 and 8,200,002–8,206,000 at 18 to 35
blocks/s, limited by execution: its block IDs and app hashes matched public
RPC at all 33 sampled heights, and `window_wait_ms` was 0 in every rate
window but the first of each run.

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
