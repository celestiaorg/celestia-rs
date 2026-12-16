# WebSocket lifecycle evidence

This recorder targets an isolated loopback Celestia node and writes one JSON
capture of the WebSocket lifecycle. It refuses non-loopback RPC and pprof
endpoints. The checked-in capture was made with:

- celestia-app `v10.5.0`, source commit
  `6013e758d5dceb75827ad191c8d739d7c43cfa04`
- celestia-core `v0.42.3` and Cosmos SDK `v0.52.12`
- the tagged and version-stamped oracle binary built by
  `conformance/devnet/build-app-oracle.sh`
- binary SHA-256
  `eba70d65dde2f6082606e5e4c946a2c41736435e409bb8c69398ca5665847b38`
- Go `1.26.9`

Immediately before collection, GitHub's latest release API and the remote tag
both resolved `v10.5.0` to the baseline commit. The command receipt is frozen
in `testdata/release.json`.

`testdata/manifest.json` SHA-256 binds both CORS captures, the raw mainnet
`status` and `abci_info` observations, release/build receipts, generated
oracle genesis and enabled/disabled configs, and every recorder/verifier
source. Run `python3 verify.py` to check the hashes, capture-time ordering,
mainnet chain/core/app/height agreement, quota invariants, and cleanup bounds.

The issue baseline recorded Go `1.26.6`. The release source and all relevant
module versions are identical; the builder patch version is retained in the
capture instead of being normalized away.

The evidence node used a three-client/five-subscription limit, 100-entry
subscription and socket queues, `experimental_close_on_slow_client = true`,
and CORS origin `https://allowed.example`.

## New captures on the target oracle

`record.sh` captures both CORS modes from the target oracle of
`conformance/mainnet-rpc/oracle.py` into a new package. It does not rewrite
`testdata/`. The recorder, `main.go`, `verify.py` and this README moved to the
target after the v10.5.0 capture; the manifest binds their capture-time bytes,
which are kept under `conformance/mainnet-rpc/v10.5.0/sources/`.

```sh
ORACLE_BIN=$DEVNET_BIN/celestia-appd MAINNET_OBSERVATION=<fresh observation> \
  OUT=<new empty dir> ./record.sh
python3 verify.py --target <dir>
```

`verify.py --target` checks the target identity, the observation window and
every hash (`oracle.py check-package`), then the same lifecycle invariants as
the retained capture. `conformance/mainnet-rpc/v11.0.0/websocket-lifecycle/` is
a Go-only capture made this way. It does not name a Rust candidate, and the #190
closure review still uses the v10.5.0 capture.

For an already-running equivalent node, the full recorder invocation is:

```sh
go run . \
  -app <celestia-app release> -app-commit <commit> -core <celestia-core release> \
  -sdk <Cosmos SDK release> -go <Go toolchain> \
  -rpc http://127.0.0.1:28657 \
  -pprof http://127.0.0.1:8060 \
  -clients 3 \
  -large-frame-bytes 16777216 \
  -appd /path/to/celestia-appd \
  -home /path/to/oracle-home \
  -chain-id ws190-1 \
  -node tcp://127.0.0.1:28657 \
  -out <dir>/go.json
```

The capture preserves full event payloads and their observed frame order.
Validation treats block heights and transaction hashes as values from this
run: reconnect behavior is checked relationally (the first resubscribed
height is after the disconnected interval). `Tx` and `NewBlock` are delivered
by independent subscription goroutines, so both must appear at the
transaction height while their relative frame order may interleave. The exact
observed order remains in the fixture. The Go
server's nominal 27-second ping and 30-second read deadline are accepted in
26–29 and 29–33 second windows. Goroutine cleanup is bounded relative to the
pre-test baseline, since the absolute runtime count depends on the node.

Successful upgrades deliberately omit `Access-Control-Allow-Origin` and
`Vary`, whether CORS is disabled or enabled and whether the Origin is allowed
or denied. The active-subscription probes show that Origin does not shorten
the connection lifetime. This follows the release transport's permissive
WebSocket `CheckOrigin`; HTTP preflight policy does not wrap successful
upgrades. The smaller `go-v10.5.0-cors-disabled.json` fixture was recorded
after restarting the same isolated node with `cors_allowed_origins = []` and
passing `-upgrades-only`.

The node's `max_body_bytes` was reduced to 1,000,000 for the large-frame
phase. The probe is a 16 MiB message, not a one-byte boundary probe. It is
rejected by closing the socket, without retaining the payload or returning a
JSON-RPC envelope.

The outbound-pressure phase sends large `genesis` responses without reading,
waits beyond the ten-second Go write deadline, checks that the connection is
closed, and then opens a healthy connection. The oversized-frame phase sends
a 16 MiB message against the 1,000,000-byte limit. Quota phases disconnect
clients and wait for cleanup before checking reclaimed capacity and pprof
goroutine bounds. The configured client quota is global and includes CometBFT's
internal event-bus clients, so the capture records the number of external
clients admitted instead of assuming all configured slots are externally
available.

## Mixed-node completion evidence

The focused capture above is composed with the bounded mixed-node provider
soak in
`conformance/mainnet-rpc/provider-soak/v10.5.0/2026-10-31-809bfca`.
That run lasted 310 seconds and 111 observed height advances while two Go
validators, two Rust validators and one Rust full node processed 408
transactions. It completed 55 `comet-ws-subscribe` and 55
`comet-ws-slow-reconnect` operations: exactly 11 of each on every node, with
no provider error, stall or hash mismatch.

The soak recorded 29 OS samples for every node at ten-second intervals. The
samples bind RSS, thread and file-descriptor counts, plus Go goroutines and
heap metrics. Observed per-node maxima were 540 MiB RSS, 21 threads, 71 file
descriptors and 150 Go goroutines; aggregate RSS peaked at 1,955 MiB. These
are bounds from one local run. They do not predict unbounded duration or
production load.

`closure-review.json` maps the six #190 acceptance criteria to the focused
lifecycle and mixed-node artifacts. `verify-closure.py` first runs both
underlying fail-closed verifiers, then checks the exact evidence hashes,
operation distribution, active upgrade metadata, concurrent broadcast count,
candidate identity and resource summaries. The focused manifest and evidence
tree use exact file inventories; missing, extra or symlinked files and symlinked
path components are rejected. Run it with:

```sh
python3 conformance/websocket-lifecycle/verify-closure.py
```

The Rust socket regression
`websocket_origins_match_go_and_deliver_events` repeats the focused Go
upgrade matrix against the production router: CORS enabled and disabled,
each with empty, allowed and denied Origin. All six connections must return
101 without `Access-Control-Allow-Origin` or `Vary`, accept a subscription,
deliver a published transaction event at the asserted height, and release
their subscription capacity after close.

The mixed-node run excludes TLS, reverse proxies, external provider SDKs and
browser implementations. Subscription quota and full outbound-pressure
saturation were covered by the focused lifecycle capture rather than repeated
in the soak. Exact matched-state Go/Rust event-payload equivalence is not
claimed. The `Connection: upgrade` token is compared without ASCII case,
because Go emitted `Upgrade` and Rust emitted `upgrade`; both exact values are
retained. `Sec-WebSocket-Accept`, `Date` and `X-Server-Time` remain in the raw
events but are excluded from stable header comparison because they depend on
the request nonce or wall clock. Event ordering and timing are normalized only
as documented above.
