# Go changeset fixtures

Written by the Go encoder of the changeset recorder
(`celestiaorg/cosmos-sdk`, `store/changeset/format.go`, branch
`claude/awesome-brahmagupta-sip7sa-v050-changeset-applier-rollback`,
`AppendBlock` and `WriteFrame`). Three blocks:

1. height 1, cosmos-sdk v0.46 store: a manifest with IAVL, memory and
   transient stores, initial version 1, ops in two stores, an app hash and
   store infos;
2. height 2: a store upgrade (added `blob`, deleted `bank`) and a delete op;
3. height 3: `FlagStoreV1 | FlagUpgradeAtLoad`, an upgrade with a rename,
   no ops and no app hash.

`cs-000000000001.bin.zst` is the same file compressed with
`klauspost/compress/zstd`. `truncated.bin` drops the last 3 bytes, as a
writer that crashed mid-frame leaves it.
