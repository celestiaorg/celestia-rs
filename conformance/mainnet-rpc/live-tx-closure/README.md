# Paired live-transaction closure campaign

This directory contains the fail-closed harness and offline verifier for the
final current-release transaction-submission campaign. The campaign runs only
on an isolated loopback network with one tagged Celestia App v10.5.0 validator
and one reviewed `celestia-rs` validator. Both validators share the same chain,
committed state and proposal boundaries, while P2P mempool broadcast is
disabled so the harness can submit identical bytes to both local mempools.

The reviewed public capture is
`v10.5.0/2026-10-31-d2e72cb/`. It binds candidate
`d2e72cbb676814746226224a27ea038fbbd8fcf2`, the read-only active-mainnet
observation that selected v10.5.0, both binary identities and the complete
sanitized campaign output. Verify it offline with:

```sh
python3 conformance/mainnet-rpc/live-tx-closure/verify.py \
  conformance/mainnet-rpc/live-tx-closure/v10.5.0/2026-10-31-d2e72cb
```

The Rust lockfile hash describes that recorded build, so later dependency
updates do not invalidate the capture. If the working lockfile differs, the
verifier reads `Cargo.lock` from the recorded source commit in local Git history.
That candidate predates a squash merge; fetch it once before offline verification
with `git fetch --no-tags origin d2e72cbb676814746226224a27ea038fbbd8fcf2`.
Missing history or a mismatched historical hash fails verification. This evidence
describes the recorded candidate; current dependency updates still run CI.

The verifier takes the release from the capture's Go build receipt. It must be
the target oracle or a historical oracle of `policy.json` (`oracle.py`), and
every identity check (observation, module, commits, ledger tag, Go toolchain,
genesis) uses that oracle. The retained capture is a v10.5.0 capture; its
capture-time `verify.py` is kept under `conformance/mainnet-rpc/v10.5.0/sources`
so its source receipt still verifies. A new capture of the target fails
closed until its semantic digest is reviewed and added to
`REVIEWED_SEMANTIC_DIGESTS` in `verify.py`.

The frozen inventory has 28 cases. It includes Cosmos gRPC and REST, core gRPC,
Comet JSON-RPC/URI/WebSocket async, sync and commit forms, exact rejection and
success behavior, mempool saturation and recovery, client disconnect and gRPC
cancellation, server timeout and slot reclamation, a terminal malformed
protobuf case, a proxy-observed original BlobTx envelope, and a successful
staking delegation. The verifier rejects missing, extra, renamed or reordered
cases.

`harness.py` supplies the capture-side security and integrity primitives:

- strict JSON parsing with duplicate-key and non-finite-number rejection;
- loopback-only endpoint and listener validation;
- exact case inventory and request-byte equality checks;
- proposal-boundary admission-window validation;
- stable HTTP, WebSocket and gRPC metadata projection;
- continuous disk-floor monitoring with process-group termination;
- exact normal/timeout configuration-delta validation; and
- symlink-safe manifest finalization.

`driver.py` executes one frozen case at a time with a receipt-bound local
`provider-client` binary. Two workers rendezvous before an event releases both
submissions; the output preserves the release/invocation/completion monotonic
times, exact request and result hashes, and the driver/client executable
hashes. The transport client has dedicated paths for an unmodified invalid
REST body, an empty Cosmos gRPC request, a direct malformed core protobuf
request, complete-write disconnect and cancellation, and a raw WebSocket
handshake with a fixed key. It does not accept a scenario command.

`blob_proxy.py` is a one-shot loopback server. It accepts only one non-batch
JSON-RPC `broadcast_tx_sync` request with integer id 0, canonically parses its
BlobTx protobuf, records the raw request and envelope with exclusive file
creation, and returns a synthetic response without forwarding the broadcast.
The final artifact also binds the frozen CLI argv/source, decoded inner tx,
namespace, data, share version, signer field and the exact envelope submitted
to both nodes. Inclusion records preserve both identities: `tx_hash` is the
submitted BlobTx envelope, while `indexed_tx_hash` is the unwrapped inner SDK
transaction used by celestia-app's transaction index. Ordinary transactions
have the same submitted and indexed hash. The pre-submission absence check uses
the indexed inner hash.

`campaign.py` is the receipt-bound outer controller. It validates every binary,
source, seed and configuration hash; owns the normal, timeout and restored node
generations; invokes the fixed paired driver; performs lifecycle retries and
indexed state queries; runs the one-shot BlobTx proxy and exact Go CLI; and
writes only the public artifacts named by `verify.py`. It refuses an existing
output directory. Node homes, databases, keyrings, mnemonics, validator or node
keys, environment dumps and raw logs are never admissible evidence.
Before starting, it proves that both home genesis files equal the public
genesis and that each validator key's public identity matches its named genesis
validator. The evidence preserves every complete parsed config and rejects any
normal/timeout/restored delta except the declared commit timeout.
The optional private-validator signer gRPC address is explicitly empty in both
node configs, so it cannot add an unreviewed listener to the transport matrix.
Go owns three permanent EventBus clients before accepting public requests: the
enabled transaction `IndexerService` uses one client ID for its block and
transaction subscriptions, core gRPC uses another for new-height fanout, and
the application SDK gRPC multiplexer registers its own new-height `BlockAPI`
client on the same EventBus. Rust does not charge corresponding internal
services to this public quota. Accordingly, `max_subscription_clients` is four
for Go and one for Rust, while `max_subscriptions_per_client` remains one on
both. This gives each node one external subscription slot, preserving
saturation/reclamation coverage without making every Go `BroadcastTxCommit`
fail before it can subscribe.

`verify.py` verifies a single explicitly named capture root. It never discovers
or selects a convenient capture. It checks exact file inventory and hashes,
current-release provenance, topology and sanitized configuration, the 28-case
matrix, paired pre-state and request identity, admission timing, response
equivalence, inclusion and final-state equality, cancellation/timeout cleanup,
BlobTx proxy provenance, process identity and resource cadence, and continuous
free-space samples. Parsed HTTP and WebSocket JSON is compared strictly while
the original wire remains hash-bound. The verifier validates a unique decimal
`content-length` when present before omitting it, merges and binds gRPC status
and message metadata across initial and trailing metadata, and lowercases only
WebSocket `connection` and `upgrade` token values. For a verified nonzero
nested CheckTx retry, it treats `data: null` and `data: ""` as the same absent
byte string; successful CheckTx data remains exact. The only allowed response
difference is the fully spelled out terminal malformed-protobuf status and
message outcome. HTTP `Date` and the Go-only `x-server-time` value are the only
excluded header values.

The older signed `v105-live-tx` regression fixture contains two successful
CheckTx responses whose empty Go `[]byte` was still nil at JSON encoding and
therefore appears as `data: null`. The fresh paired capture from the same exact
Go app/core source commits contains successful responses with a non-nil empty
slice and therefore `data: ""`. ABCI protobuf preserves only the empty byte
string, not that Go allocation detail. Rust canonically emits the empty base64
string to match the fresh active-release capture. Its legacy replay test keeps
the old fixture bytes unchanged, asserts that the historical field is null,
and normalizes only those two known successful CheckTx fields. This legacy
cross-capture normalization is separate from the fresh paired verifier, where
successful CheckTx data remains exact.

The older differential RPC corpora expose the same erased allocation detail on
rejected direct `/check_tx` responses. Their replay canonicalizes only a
nonzero CheckTx result whose `data` is explicitly null to the empty base64
string. Successful results, nonempty data, every other field and every other
route remain exact.

The lifecycle artifact is event based. It records every capacity,
disconnect, cancellation and timeout phase with monotonic time, transaction
hash, local mempool size, status height and the complete transport response
when a response exists. The verifier freezes the allowed transition sequence,
links retries and inclusions to their original hashes, requires a distinct
probe and follow-up for the dedicated capacity lifecycle, and checks that all events occur inside the
receipt-bound node sampling interval. Listener PIDs, process samples and
binary hashes must identify the same two processes within each generation.
The controller compares the complete owned listener inventory, including P2P,
with the loopback-only configured endpoints and rejects any extra, missing or
non-loopback listener.

The node evidence is generation aware. `normal`, `timeout`, and `restored`
each have distinct Go/Rust PID start ticks, listener snapshots, resource
samples and bounded monotonic intervals. The timeout config differs only in
`timeout_broadcast_tx_commit`; the restored config must equal the normal
config byte-for-byte at the structured level. Cases and lifecycle events name
their generation. Timeout intervals are derived from four consecutive raw
common-block observations rather than accepted as free duration integers.
Before the restored-generation follow-up, the controller requires a fresh
common block beyond those timeout-generation blocks, proving the restarted
application and consensus handshake has advanced rather than merely opened
its listeners.
Exact-height state reads retry only the bounded, exact SDK future-height error
that can occur while REST visibility catches up with an already visible Comet
block; every other HTTP failure remains immediate.

Lifecycle retry, capacity probe and follow-up calls carry receipts bound to
the reviewed outer campaign and transport-client hashes. Their raw Comet or
core-gRPC CheckTx result is decoded into the asserted success, mempool-full,
duplicate or sequence/capacity outcome. Capacity B and every successful
follow-up have paired indexed inclusion/result/post-state records that advance
the state consumed by the next main case.

The server-timeout lifecycle does not submit a second capacity probe. Its
admission record already proves the timed-out transaction occupies the only
effective slot. A transaction that passes application CheckTx and is then
rejected by the mempool post-check can advance the application's volatile
CheckTx sequence cache, which would contaminate the later restored-generation
follow-up. The dedicated capacity lifecycle covers rejection and recovery
without mixing that side effect into timeout cleanup.

Admission records distinguish a hash observed in the mempool from the narrow
race where it is already indexed at an exact later height. The latter must
be observed within the active timeout-derived 5.6-second healthy consensus
freshness bound and is cross-bound to the later exact inclusion and post-state
height. The adjacent status sample may already be later than that exact indexed
height because the two RPC reads are not atomic. Mempool presence and rejection
absence remain bounded to one second; rejections prove both mempool and index
absence.

The mempool recovery case records configured `mempool.size = 0` separately
from its effective one-transaction CAT boundary: Go and Rust both check the
current count with strict `numTxs > size` before insertion. It also records the
400 MiB `max_txs_bytes` floor used by both nodes, so
the byte limit cannot be silently clamped into a different capacity boundary.

Each main response embeds the complete canonical driver document and its hash,
then cross-binds every projected response and chronology field to that document.
Disconnect, cancellation and server timeout deliberately have no client-side
CheckTx body; their inclusion records label CheckTx as admission-only instead
of inventing gas, events or log fields. All other successful calls retain the
concrete broadcast response. After the terminal malformed request, the
controller waits for a later common block and freshly queries paired state and
mempools. The live app hash is bound to that later block; balance, sequence and
delegation are bound to the last indexed transaction state, proving restored-
generation liveness and account continuity without equating roots from
different heights.
Common-block freshness is derived from the exact active-release ABCI timeout
inventory captured in the read-only mainnet observation. The maximum age is
the delayed-precommit wait plus commit wait plus one round-zero proposal
window (5.6 seconds for 10.5.0); changing or extending that reviewed timeout
inventory fails closed instead of silently widening the window.
Each case waits for a common height committed after the query begins. Its
release budget is the active commit wait plus delayed-precommit wait (2.6
seconds for 10.5.0), measured from paired block observation, and preserves one
second for the already enforced admission observation. The recorded remainder
must exactly match those monotonic timestamps.

`capture.py` accepts only the local `campaign.py` source with its exact SHA-256
and fixed Python entry point. The campaign remains unexecuted until its exact
static tree receives independent runtime approval and fresh build receipts bind
the final source hashes. Cleanup requires every live process-group member to
exit after bounded TERM/KILL; unreapable zombie records are ignored because
they are already dead and cannot retain a listener or other runtime resource.

No fixture is committed until a fresh read-only mainnet observation selects
the active 10.5.0 release, both binaries are built and receipt-bound, all 28
cases complete on real transports, every verifier mutation fails for the
intended reason, and an independent reviewer approves the exact artifacts.
The prior live-transaction fixture remains a regression input; it is not
promoted into paired closure evidence, and its reconstructed BlobTx wrapper is
not described as captured bytes.

