# Historical builder source

`build-bins.sh` is the exact builder bound by the 2026-10-31 v10.5.0 live
transaction and populated staking captures. Its SHA-256 is
`031981d6ca5911c603e96305472cabab9384a455ec257ba0a58beedfababab39`.
It was recovered unchanged from the parent of commit `e34841b`, which added
version-specific Go toolchain selection to the active builder.

The offline capture integrity checks verify this retained source against the
original receipt hash. The original metadata, binary provenance and captured
responses remain unchanged. All other source bindings still use their declared
repository paths. New builds use `conformance/devnet/build-bins.sh`; this file
exists only to retain historical capture provenance.

## Retargeted capture sources

The current-release tooling moved to the target oracle of `oracle.py`
(celestia-app v11.0.0, ADR 0012). The files below `sources/conformance/` are
the exact bytes of those capture scripts, at their repository-relative paths,
as the v10.5.0 receipts bound them. `oracle.historical_source()` resolves a
bound path to this copy, so the original receipt hashes still verify. Do not
edit them; new captures use the active scripts.

`sources/conformance/devnet/devnet.sh` is the devnet source that the REST
POST capture's replay lineage binds (`rest-post-boundaries/v10.5.0/provenance.json`).
The retargeting changed the active script without a retained copy, so
`rest-post-boundaries/verify.py` failed; the copy here is the file from the
parent of commit `d49fb9e`, and its hash equals the bound hash.
