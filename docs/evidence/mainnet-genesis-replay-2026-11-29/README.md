# Mainnet replay from genesis, November 29, 2026

The historical audit covers every mainnet block from genesis through height
16,301,725. A separate RPC follower overlaps the last 4,437 heights and
executed through height 16,341,668. At 12:54 UTC it had verified block
16,341,569 while three public RPCs reported 16,341,571. [summary.json](summary.json) records its last
checked height, the sampled network tip, the executable identities and the
SHA-256 digests of the frozen evidence.

## How the executions join

The first run executed the canonical genesis and blocks 1–120,000. Native
P2P execution independently checked this prefix. The next 56 segments used
Go application checkpoints. At each boundary after block H, the verifier
compared the block ID, the post-execution app hash and the transaction
results root to the signed header at H+1. Separate P2P and RPC runs supplied
coverage for gaps in individual worker logs.

The logs span multiple builds. Some workers recorded the checkout without
measuring the executable. Some recorded successful verification of H+1
without printing the local app hash at H. The audit measured 43 of 56 terminal executables. At 34 boundaries the
terminal log printed the local app hash.
The two final executions also produced snapshots at height 16,300,000 with
identical hashes for all 69 chunks.

## Check a boundary

[checkpoints.json](checkpoints.json) contains 57 segment boundaries and 22
internal checkpoints. An independent check retrieved the successor commit
and validator set from P-OPS and Numia at each height. Celestia Core
v0.42.8 verified the signatures and more than two thirds of the voting power
at all 79 heights. To inspect the public fields for the last boundary, run

```sh
curl -fsS 'https://rpc.celestia.pops.one/commit?height=16301726' |
  jq '.result.signed_header | {
    height: .header.height, block_id: .commit.block_id.hash,
    previous_block_id: .header.last_block_id.hash, app_hash: .header.app_hash,
    last_results_hash: .header.last_results_hash
  }'
```

## Current build and native P2P

Commit `469dbb545cb74ba891fc0d857286040dbf271c3d` replayed all eight
historical upgrade windows. All 11,689 height records and 49,685 transaction
results matched the earlier candidate. In a separate run, the same executable
resumed a recent database at height 16,327,755, downloaded 13,202 blocks over
P2P and committed 11 live consensus blocks. Every block ID and app hash
matched the independent RPC follower through height 16,340,968.

The single-node test starts with an empty home and retains its own state from
genesis. Its ledger recorded every block through height 2,125,000 on
November 29. All voting power signed the matching successor header at
2,125,001. Its end-to-end catch-up is tracked in [issue #774](https://github.com/celestiaorg/celestia-rs/issues/774).
For commands and archive-peer requirements, see the
[operator guide](../../operator-guide.md#block-sync-mainnet-from-genesis-p2p).
