# Remote signer end-to-end tests

`run.sh` runs one celestia-rs validator with `priv_validator_laddr` set and
a real external signer that holds the consensus key. The node has no local
key. It is the only validator, so every block needs a proposal, a
compact-block signature (`SignRawBytes`), a prevote and a precommit from the
signer. Each scenario checks that:

- the chain reaches height 5, and `/status` reports the signer's key;
- the chain stops while the signer is down, and goes on with the same key
  after the signer starts again (the node waits for a restarting signer as
  Go does, see below);
- the node logs no signer protocol error.

```bash
conformance/remote-signers/build.sh            # pinned signers, target/remote-signers-bin
cargo build -p celestia-rs
conformance/remote-signers/run.sh tmkms-softsign
```

`.github/workflows/remote-signers.yml` runs every scenario on pull requests
that change the signer client and once a day.

## Compatibility

| Scenario | Signer | Key custody | Transport | Vote extensions | Result |
|---|---|---|---|---|---|
| `tmkms-softsign` | tmkms v0.15.0 (iqlusion), `protocol_version = "v0.38"` | softsign file | TCP | off | supported |
| `tmkms-yubihsm` | tmkms v0.15.0 (iqlusion), `yubihsm` provider | YubiHSM 2 (MockHSM behind the yubihsm-connector HTTP API) | TCP | off | supported |
| `tmkms-celestia` | tmkms v0.14.0-celestia, `protocol_version = "v0.34"` | softsign file | Unix socket | on (`sign_extensions = true`) | supported |
| `horcrux` | Horcrux v3.3.3-celestia, 2-of-3 threshold | key shards | TCP | on | supported; one follower cosigner is stopped and restarted during the run |
| `cosmos-kms` | cosmos/kms v0.1.0 | file | TCP | off | **cannot propose** |
| `celestia-kms` | celestiaorg/kms v0.1.1-celestia | file | TCP | off | supported |

Stock tmkms v0.15.0 drops vote-extension signatures from its signed vote
responses, so use it only with vote extensions off (as on Celestia today), or
use the Celestia build.

**cosmos/kms** serves public keys, votes and proposals, but it has no
`SignRawBytes`. It answers that request with an empty message. A Celestia
proposer must sign its compact block with the consensus key, so a validator
behind cosmos/kms never proposes a block. In a network with other
validators, it still votes and misses only its own proposer turns, but it
loses those block rewards and every one of its turns costs the network a
round. The `cosmos-kms` scenario checks that the node takes the key and
reports `failed to sign compact block` without crashing. It fails, as a
reminder to turn it into a full scenario, once cosmos/kms adds
`SignRawBytes` and blocks are produced. Go celestia-core has the same
limitation. Its README also says `algorithm` defaults to `ed25519`, but
v0.1.0 needs it set in each `keys` entry.

**celestiaorg/kms** is a minimal fork of cosmos/kms that adds
`SignRawBytes` ([cosmos/kms#105](https://github.com/cosmos/kms/pull/105)
proposes it upstream). The `celestia-kms` scenario runs the full test with
it, and also checks that kms logged `signed raw bytes` for the compact
blocks. Use it, not cosmos/kms, for a Celestia validator until cosmos/kms
releases `SignRawBytes`.

**YubiHSM 2**: the test uses the `yubihsm` crate's MockHSM (`mockhsm/`) in
place of a device. tmkms talks to it with the same HTTP protocol it uses
with Yubico's `yubihsm-connector`. The consensus key is only in the HSM,
imported as asymmetric key 1 with the factory default auth key. A real
device behind `yubihsm-connector` (`adapter = { type = "http" }`) or on USB
(`adapter = { type = "usb" }`) uses the same tmkms code past the transport.
Ledger and Fortanix DSM providers of tmkms are not tested here.

## Signer restarts

celestia-core wraps the socket signer client in `RetrySignerClient`: a
request that fails for lack of a signer connection is tried up to 50 times,
100 ms apart, and each try waits up to 3 s for the signer to connect again.
celestia-rs does the same for votes, proposals and compact blocks. A
signer restart then delays a signature instead of losing it. Errors that
the signer reports (a double-sign refusal, say) and malformed answers are
not retried.

A Horcrux raft leader that stops can cost a signature. Until the other
cosigners elect a new leader (about 1 s), a cosigner that forwards a request
to the old one answers with an error (`rpc error: code = Unavailable`). The
validator then misses that vote, or its proposal, and signs the next one.
A chain with one validator does not get that far: without its own precommit
the round never ends, so the chain stops until the node restarts, as with
Go celestia-core. The `horcrux` scenario has one validator, so it stops a
follower, not the leader, and kills all cosigners at once for the signer
restart.

Fibre's raw-bytes requests do not wait for a disconnected signer, so they
never hold up consensus.
