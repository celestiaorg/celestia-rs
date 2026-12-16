# Go v11.0.0 empty-query capture

A fresh capture of the #186 empty-query package against the target oracle
(celestia-app v11.0.0 at `58be8ae9`, celestia-core v0.42.8, Go 1.26.10, ledger
build from `conformance/devnet/build-bins.sh`). It was taken on 2026-12-16 with
`conformance/mainnet-rpc/empty-query/record.sh` at commit `f5586abc` of the
retargeting pull request, right after a mainnet `abci_info` that reported
`11.0.0` / app version 11. `sources/` keeps the exact capture sources that
`empty-query-meta.json` hashes.

The Go answers are byte-identical to the retained v10.5.0 answers except for
the dynamic `Date` and `X-Server-Time` headers, which the package already
excludes (`tests/test_empty_query_v11.py`). So the Rust regression that compares
Rust with the v10.5.0 answers also holds for v11.0.0. This capture is
Go-only: it does not name a frozen Rust candidate, and it is not yet a
registered `scope-audit.json` package.
