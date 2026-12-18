//! Property tests for the commit multistore.
//!
//! The commit hash (the app hash) is compared with the simple-map Merkle
//! root written here from the Cosmos SDK rules. Store proofs are verified
//! with the `ics23` verifier. The store itself runs in memory and on a
//! backend in lockstep, against a `BTreeMap` model.

#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use ics23_proofs::{CommitmentOp, PROOF_OP_SIMPLE_MERKLE_COMMITMENT};
use multistore::kvdb::{KvBackend, MemBackend};
use multistore::{
    CommitId, CommitInfo, Error, Hash, PruningOptions, Store, StoreInfo, StoreKind, StoreOptions,
    Version, commit_info_hash,
};
use proptest::prelude::*;
use prost::Message as _;

type Model = BTreeMap<String, BTreeMap<Vec<u8>, Vec<u8>>>;

const STORES: [&str; 3] = ["acc", "bank", "staking"];

fn store_name() -> impl Strategy<Value = String> {
    prop_oneof![
        "[a-z]{1,6}",
        proptest::sample::select(vec!["acc", "bank", "ibc", "transfer", "a", "ab", "b"])
            .prop_map(str::to_owned),
    ]
}

/// Store infos with distinct names: committed stores and memory stores
/// (no commit ID).
fn store_infos() -> impl Strategy<Value = Vec<StoreInfo>> {
    proptest::collection::btree_map(
        store_name(),
        proptest::option::weighted(0.85, (1i64..1000, any::<[u8; 32]>())),
        0..9,
    )
    .prop_map(|stores| {
        stores
            .into_iter()
            .map(|(name, commit)| StoreInfo {
                name,
                commit_id: commit.map(|(version, hash)| CommitId { version, hash }),
            })
            .collect()
    })
    .prop_shuffle()
}

fn uvarint(mut n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while n >= 0x80 {
        out.push(u8::try_from(n % 0x80).unwrap() + 0x80);
        n /= 0x80;
    }
    out.push(u8::try_from(n).unwrap());
    out
}

/// The SDK's `CommitInfo.Hash`: the Merkle root of the stores sorted by
/// name, each leaf the length-prefixed name and the length-prefixed
/// SHA-256 of the store's hash.
fn reference_hash(infos: &[StoreInfo]) -> Hash {
    let mut sorted: Vec<&StoreInfo> = infos.iter().collect();
    sorted.sort_by(|a, b| a.name.cmp(&b.name));
    if sorted.is_empty() {
        return hash::sha256(&[]);
    }
    let leaves: Vec<Vec<u8>> = sorted
        .iter()
        .map(|info| {
            let store_hash: &[u8] = info.commit_id.as_ref().map_or(&[], |id| &id.hash);
            let value = hash::sha256(store_hash);
            [
                uvarint(info.name.len()),
                info.name.as_bytes().to_vec(),
                uvarint(value.len()),
                value.to_vec(),
            ]
            .concat()
        })
        .collect();
    merkle::root_from_byte_slices(&leaves)
}

#[derive(Debug, Clone)]
enum Op {
    Set(usize, Vec<u8>, Vec<u8>),
    Delete(usize, Vec<u8>),
    Commit,
    /// Writes made in a cache multistore, then written or discarded.
    Cache(Vec<(usize, Vec<u8>, Option<Vec<u8>>)>, bool),
    /// Roll back to one of the committed versions.
    Rollback(prop::sample::Index),
}

fn key() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(0u8..5, 1..=2)
}

fn value() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 1..5)
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (0usize..3, key(), value()).prop_map(|(s, k, v)| Op::Set(s, k, v)),
        3 => (0usize..3, key()).prop_map(|(s, k)| Op::Delete(s, k)),
        4 => Just(Op::Commit),
        2 => (
            proptest::collection::vec((0usize..3, key(), proptest::option::of(value())), 0..5),
            any::<bool>()
        )
            .prop_map(|(writes, write)| Op::Cache(writes, write)),
        1 => any::<prop::sample::Index>().prop_map(Op::Rollback),
    ]
}

fn new_stores(backend: &Arc<dyn KvBackend>, pruning: PruningOptions) -> (Store, Store) {
    let mut memory = Store::new();
    memory.set_pruning(pruning);
    let mut disk = Store::open(
        Arc::clone(backend),
        StoreOptions {
            pruning,
            node_cache_size: 64,
            background_pruning: false,
            ..StoreOptions::default()
        },
    );
    for store in [&mut memory, &mut disk] {
        for name in STORES {
            store.mount_store(name, StoreKind::Iavl).unwrap();
        }
        store.load_latest_version().unwrap();
    }
    (memory, disk)
}

fn reopen(backend: &Arc<dyn KvBackend>, pruning: PruningOptions) -> Store {
    let mut store = Store::open(
        Arc::clone(backend),
        StoreOptions {
            pruning,
            node_cache_size: 8,
            background_pruning: false,
            ..StoreOptions::default()
        },
    );
    for name in STORES {
        store.mount_store(name, StoreKind::Iavl).unwrap();
    }
    store.load_latest_version().unwrap();
    store
}

/// The versions that have a commit info record (`s/<version>`) in the
/// backend.
fn stored_commit_infos(backend: &Arc<dyn KvBackend>) -> Vec<Version> {
    let mut versions: Vec<Version> = backend
        .prefix_range(b"s/", false)
        .expect("range")
        .filter_map(|item| {
            let (key, _) = item.expect("entry");
            std::str::from_utf8(&key[2..]).ok()?.parse().ok()
        })
        .collect();
    versions.sort_unstable();
    versions
}

fn content(store: &Store) -> Model {
    STORES
        .iter()
        .map(|name| {
            let entries = store
                .get_store(name)
                .unwrap()
                .iter(None, None)
                .unwrap()
                .map(|entry| (entry.key, entry.value))
                .collect();
            ((*name).to_owned(), entries)
        })
        .collect()
}

fn empty_model() -> Model {
    STORES
        .iter()
        .map(|name| ((*name).to_owned(), BTreeMap::new()))
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// The commit hash is the SDK's simple-map Merkle root of the store
    /// hashes. It does not depend on the order the stores are given in,
    /// and it changes when any store's hash or name changes.
    #[test]
    fn commit_hash_matches_reference(infos in store_infos(), flip in any::<prop::sample::Index>()) {
        let expected = reference_hash(&infos);
        prop_assert_eq!(commit_info_hash(&infos), Ok(expected));
        let mut reversed = infos.clone();
        reversed.reverse();
        prop_assert_eq!(commit_info_hash(&reversed), Ok(expected));

        if !infos.is_empty() {
            let at = flip.index(infos.len());
            let mut changed = infos.clone();
            match &mut changed[at].commit_id {
                Some(id) => id.hash[0] ^= 1,
                None => changed[at].commit_id = Some(CommitId { version: 1, hash: [0; 32] }),
            }
            prop_assert_ne!(commit_info_hash(&changed), Ok(expected));
            let mut renamed = infos.clone();
            renamed[at].name.push('~');
            prop_assert_ne!(commit_info_hash(&renamed), Ok(expected));

            // A name twice, or an empty name, is refused.
            let mut duplicated = infos.clone();
            duplicated.push(infos[at].clone());
            prop_assert_eq!(
                commit_info_hash(&duplicated),
                Err(Error::DuplicateStoreName(infos[at].name.clone()))
            );
            let mut unnamed = infos.clone();
            unnamed[at].name.clear();
            prop_assert_eq!(commit_info_hash(&unnamed), Err(Error::EmptyStoreName));
        }
    }

    /// A commit info round-trips through its protobuf bytes, which have
    /// the layout of the SDK's `CommitInfo`: version, the store infos
    /// sorted by name, and a timestamp. Its commit ID is its version and
    /// its hash.
    #[test]
    fn commit_info_round_trips(
        version in 1i64..1_000_000,
        infos in store_infos(),
        timestamp in proptest::option::of((0i64..2_000_000_000, 0i32..1_000_000_000)),
    ) {
        // A committed store has a commit ID; memory stores are not stored.
        let committed: Vec<StoreInfo> = infos.iter().filter(|info| info.commit_id.is_some()).cloned().collect();
        let mut info = CommitInfo::new(version, committed.clone()).unwrap();
        if let Some((seconds, nanos)) = timestamp {
            info.timestamp = Some(prost_types::Timestamp { seconds, nanos });
        }
        let names: Vec<&str> = info.store_infos.iter().map(|i| i.name.as_str()).collect();
        let mut sorted = names.clone();
        sorted.sort_unstable();
        prop_assert_eq!(&names, &sorted);
        prop_assert_eq!(info.hash(), Ok(reference_hash(&committed)));
        prop_assert_eq!(info.commit_id(), Ok(CommitId { version, hash: reference_hash(&committed) }));

        let bytes = info.to_proto_bytes().unwrap();
        prop_assert_eq!(&CommitInfo::from_proto_bytes(&bytes).unwrap(), &info);

        // The wire layout, field by field.
        let raw = RawCommitInfo::decode(bytes.as_slice()).unwrap();
        prop_assert_eq!(raw.version, version);
        prop_assert_eq!(raw.timestamp, info.timestamp);
        prop_assert_eq!(raw.store_infos.len(), info.store_infos.len());
        for (raw_info, store_info) in raw.store_infos.iter().zip(&info.store_infos) {
            let id = store_info.commit_id.unwrap();
            prop_assert_eq!(&raw_info.name, &store_info.name);
            let raw_id = raw_info.commit_id.as_ref().unwrap();
            prop_assert_eq!((raw_id.version, raw_id.hash.as_slice()), (id.version, id.hash.as_slice()));
        }
        prop_assert_eq!(raw.encode_to_vec(), bytes);

        prop_assert_eq!(CommitInfo::new(0, committed.clone()).err(), Some(Error::InvalidVersion { version: 0 }));
        for name in &names {
            prop_assert_eq!(info.store_info(name).map(|i| i.name.as_str()), Some(*name));
        }
        prop_assert!(info.store_info("no such store").is_none());
    }

    /// Each store of a commit has a proof that the `ics23` verifier
    /// accepts: the store's name and hash lead to the commit hash. The
    /// proof is for that store and that hash only.
    #[test]
    fn store_proofs_verify_under_ics23(infos in store_infos(), version in 1i64..1000) {
        let committed: Vec<StoreInfo> = infos.into_iter().filter(|info| info.commit_id.is_some()).collect();
        let info = CommitInfo::new(version, committed).unwrap();
        let root = info.hash().unwrap();
        for store_info in &info.store_infos {
            let proof_op = info.proof_op(&store_info.name).unwrap();
            prop_assert_eq!(&proof_op.field_type, PROOF_OP_SIMPLE_MERKLE_COMMITMENT);
            prop_assert_eq!(proof_op.key.as_slice(), store_info.name.as_bytes());
            let op = CommitmentOp::from_proof_op(proof_op).unwrap();
            let store_hash = store_info.commit_id.unwrap().hash;
            prop_assert_eq!(op.run(&[&store_hash]), Ok(vec![root]));

            let mut other_hash = store_hash;
            other_hash[31] ^= 1;
            prop_assert!(op.run(&[&other_hash]).is_err());
            prop_assert!(op.run(&[]).is_err());
            // The proof of one store does not prove another store's hash.
            for other in &info.store_infos {
                let hash = other.commit_id.unwrap().hash;
                if hash != store_hash {
                    prop_assert!(op.run(&[&hash]).is_err());
                }
            }
        }
        prop_assert_eq!(
            info.proof_op("no such store").err(),
            Some(Error::UnknownStore("no such store".to_owned()))
        );
    }

    /// The in-memory multistore and the backend multistore give the same
    /// commit IDs for the same operations, and both hold what the model
    /// holds: now, at every committed version, and after a reopen from the
    /// backend. A discarded cache changes nothing; a written cache is the
    /// same as direct writes. A rollback returns to the commit ID and the
    /// content of that version.
    #[test]
    fn multistore_matches_model(ops in proptest::collection::vec(op(), 0..40)) {
        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let (mut memory, mut disk) = new_stores(&backend, PruningOptions::nothing());
        let mut model = empty_model();
        let mut committed: BTreeMap<Version, (CommitId, Model)> = BTreeMap::new();

        for op in &ops {
            match op {
                Op::Set(s, k, v) => {
                    for store in [&mut memory, &mut disk] {
                        store.get_store_mut(STORES[*s]).unwrap().set(k.clone(), v.clone()).unwrap();
                    }
                    model.get_mut(STORES[*s]).unwrap().insert(k.clone(), v.clone());
                }
                Op::Delete(s, k) => {
                    for store in [&mut memory, &mut disk] {
                        store.get_store_mut(STORES[*s]).unwrap().delete(k).unwrap();
                    }
                    model.get_mut(STORES[*s]).unwrap().remove(k);
                }
                Op::Commit => {
                    let working = memory.working_hash().unwrap();
                    prop_assert_eq!(disk.working_hash().unwrap(), working);
                    let id = memory.commit().unwrap();
                    prop_assert_eq!(disk.commit().unwrap(), id);
                    let version = committed.keys().next_back().map_or(1, |v| v + 1);
                    prop_assert_eq!(id.version, version);
                    // The commit hash is the reference hash of the stores'
                    // root hashes.
                    let infos: Vec<StoreInfo> = STORES
                        .iter()
                        .map(|name| StoreInfo {
                            name: (*name).to_owned(),
                            commit_id: Some(CommitId {
                                version,
                                hash: memory.get_store(name).unwrap().root_hash(),
                            }),
                        })
                        .collect();
                    prop_assert_eq!(id.hash, reference_hash(&infos));
                    prop_assert_eq!(memory.last_commit_id(), Ok(id));
                    prop_assert_eq!(memory.version(), version);
                    committed.insert(version, (id, model.clone()));
                }
                Op::Cache(writes, write) => {
                    let before = content(&memory);
                    for store in [&mut memory, &mut disk] {
                        let mut cache = store.cache_multi_store();
                        for (s, k, v) in writes {
                            let kv = cache.get_store_mut(STORES[*s]).unwrap();
                            match v {
                                Some(v) => drop(kv.set(k.clone(), v.clone()).unwrap()),
                                None => drop(kv.delete(k).unwrap()),
                            }
                        }
                        // The parent does not see the cache.
                        prop_assert_eq!(&content(store), &before);
                        if *write {
                            cache.write(store).unwrap();
                        } else {
                            cache.discard();
                        }
                    }
                    if *write {
                        for (s, k, v) in writes {
                            let kv = model.get_mut(STORES[*s]).unwrap();
                            match v {
                                Some(v) => drop(kv.insert(k.clone(), v.clone())),
                                None => drop(kv.remove(k)),
                            }
                        }
                    }
                }
                Op::Rollback(pick) => {
                    if committed.is_empty() {
                        continue;
                    }
                    let version = *committed.keys().nth(pick.index(committed.len())).unwrap();
                    let (id, snapshot) = committed[&version].clone();
                    prop_assert_eq!(memory.rollback_to_version(version), Ok(id));
                    prop_assert_eq!(disk.rollback_to_version(version), Ok(id));
                    committed.retain(|v, _| *v <= version);
                    model = snapshot;
                }
            }
            prop_assert_eq!(&content(&memory), &model);
            prop_assert_eq!(&content(&disk), &model);
        }

        let versions: Vec<Version> = committed.keys().copied().collect();
        // A rollback leaves no record of the versions it removed.
        prop_assert_eq!(&stored_commit_infos(&backend), &versions);
        let reopened = reopen(&backend, PruningOptions::nothing());
        for store in [&memory, &disk, &reopened] {
            prop_assert_eq!(&store.available_versions(), &versions);
            prop_assert_eq!(store.version(), versions.last().copied().unwrap_or(0));
            for (version, (id, snapshot)) in &committed {
                let view = store.view_at(*version).unwrap();
                prop_assert_eq!(&content(&view), snapshot);
                prop_assert_eq!(view.last_commit_id(), Ok(*id));
                prop_assert_eq!(store.get_commit_info(*version).unwrap().commit_id(), Ok(*id));
            }
        }
        // The reopened store has the committed content, not the
        // uncommitted writes.
        let last = committed.values().next_back().map_or_else(empty_model, |(_, snapshot)| snapshot.clone());
        prop_assert_eq!(&content(&reopened), &last);
        prop_assert_eq!(
            reopened.last_commit_id().unwrap(),
            committed.values().next_back().map_or_else(CommitId::zero, |(id, _)| *id)
        );
    }

    /// A value in a store is proven up to the commit hash by two proofs in
    /// a row: the IAVL proof to the store's root hash, then the store's
    /// proof to the commit hash.
    #[test]
    fn value_proofs_chain_to_the_commit_hash(
        writes in proptest::collection::vec((0usize..3, key(), value()), 1..20),
        probe in key(),
    ) {
        let mut store = Store::new();
        for name in STORES {
            store.mount_store(name, StoreKind::Iavl).unwrap();
        }
        for (s, k, v) in &writes {
            store.get_store_mut(STORES[*s]).unwrap().set(k.clone(), v.clone()).unwrap();
        }
        let id = store.commit().unwrap();
        let info = store.last_commit_info().unwrap().clone();
        let (s, k, _) = &writes[0];
        let kv = store.get_store(STORES[*s]).unwrap();

        for key in [k, &probe] {
            let Some(proof) = kv.tree().get_with_proof(key).unwrap() else { continue };
            let value_op = CommitmentOp::from_iavl_proof(&proof).unwrap();
            let args: Vec<&[u8]> = proof.value().into_iter().collect();
            let store_root = value_op.run(&args).unwrap();
            prop_assert_eq!(store_root.clone(), vec![kv.root_hash()]);
            let store_op = CommitmentOp::from_proof_op(info.proof_op(STORES[*s]).unwrap()).unwrap();
            prop_assert_eq!(store_op.run(&[&store_root[0]]), Ok(vec![id.hash]));
        }
    }

    /// Pruning keeps the latest version, the `keep_recent` versions before
    /// it, every multiple of `keep_every`, and pinned versions. It runs at
    /// each multiple of `interval`, and never when `interval` is zero.
    #[test]
    fn pruning_keeps_what_the_options_say(
        keep_recent in 0u64..6,
        keep_every in prop_oneof![Just(0u64), 2u64..5],
        interval in 0u64..4,
        commits in 1i64..24,
        pin in proptest::option::of(1i64..12),
    ) {
        let pruning = PruningOptions { keep_recent, keep_every, interval };
        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let (mut memory, mut disk) = new_stores(&backend, pruning);
        let mut kept: BTreeSet<Version> = BTreeSet::new();
        let mut pins = Vec::new();
        for version in 1..=commits {
            for store in [&mut memory, &mut disk] {
                let value = version.to_be_bytes().to_vec();
                store.get_store_mut("bank").unwrap().set(b"height".to_vec(), value).unwrap();
            }
            if pin == Some(version) {
                // A reader holds this version from now on.
                pins.push(memory.pin_version(version));
                pins.push(disk.pin_version(version));
            }
            memory.commit().unwrap();
            disk.commit().unwrap();
            kept.insert(version);
            // The model: prune when the version is a multiple of the
            // interval.
            if interval > 0 && u64::try_from(version).unwrap() % interval == 0 {
                let recent = Version::try_from(keep_recent).unwrap();
                let every = Version::try_from(keep_every).unwrap();
                kept.retain(|v| {
                    *v >= version - recent
                        || (every > 0 && v % every == 0)
                        || (pin == Some(*v) && pin <= Some(version))
                });
            }
            let expected: Vec<Version> = kept.iter().copied().collect();
            prop_assert_eq!(&memory.available_versions(), &expected, "after version {}", version);
            prop_assert_eq!(&disk.available_versions(), &expected, "after version {}", version);
            for v in 1..=version {
                prop_assert_eq!(pruning.retains(v, version), {
                    let recent = Version::try_from(keep_recent).unwrap();
                    let every = Version::try_from(keep_every).unwrap();
                    interval == 0 || v >= version - recent || (every > 0 && v % every == 0)
                });
            }
        }
        // Pruned versions leave no commit info record behind.
        disk.wait_for_pruning().unwrap();
        let expected: Vec<Version> = kept.iter().copied().collect();
        prop_assert_eq!(&stored_commit_infos(&backend), &expected);
        // A kept version still reads; a pruned one does not; and the
        // backend agrees after a reopen.
        let reopened = reopen(&backend, pruning);
        for version in 1..=commits {
            for store in [&memory, &disk, &reopened] {
                match store.view_at(version) {
                    Ok(view) => {
                        prop_assert!(kept.contains(&version));
                        prop_assert_eq!(
                            view.get_store("bank").unwrap().get(b"height"),
                            Ok(Some(version.to_be_bytes().to_vec()))
                        );
                    }
                    Err(_) => prop_assert!(!kept.contains(&version), "version {} is gone", version),
                }
            }
        }
        drop(pins);
    }

    /// The export of a version restores, in memory and on a backend, to a
    /// multistore with the same commit ID and content, which then commits
    /// in lockstep with the original.
    #[test]
    fn export_restores_to_the_same_commit(
        writes in proptest::collection::vec((0usize..3, key(), value()), 0..30),
        commits in 1usize..4,
        more in proptest::collection::vec((0usize..3, key(), value()), 0..8),
    ) {
        let mut source = Store::new();
        source.set_pruning(PruningOptions::nothing());
        for name in STORES {
            source.mount_store(name, StoreKind::Iavl).unwrap();
        }
        let mut id = CommitId::zero();
        for chunk in writes.chunks(writes.len().div_ceil(commits).max(1)).chain([&[][..]]).take(commits) {
            for (s, k, v) in chunk {
                source.get_store_mut(STORES[*s]).unwrap().set(k.clone(), v.clone()).unwrap();
            }
            id = source.commit().unwrap();
        }

        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let (mut memory, mut disk) = new_stores(&backend, PruningOptions::nothing());
        for target in [&mut memory, &mut disk] {
            let mut restorer = target.restore(id.version).unwrap();
            for (name, exporter) in source.export(id.version).unwrap() {
                restorer.start_store(&name).unwrap();
                for node in exporter {
                    restorer.add_node(node.unwrap()).unwrap();
                }
            }
            prop_assert_eq!(restorer.finish(), Ok(id));
            prop_assert_eq!(&content(target), &content(&source));
            prop_assert_eq!(target.version(), id.version);
        }
        prop_assert_eq!(reopen(&backend, PruningOptions::nothing()).last_commit_id(), Ok(id));

        for (s, k, v) in &more {
            for store in [&mut source, &mut memory, &mut disk] {
                store.get_store_mut(STORES[*s]).unwrap().set(k.clone(), v.clone()).unwrap();
            }
        }
        let next = source.commit().unwrap();
        prop_assert_eq!(memory.commit(), Ok(next));
        prop_assert_eq!(disk.commit(), Ok(next));
    }
}

/// The protobuf shape of the SDK's `store.v1beta1.CommitInfo`.
#[derive(Clone, PartialEq, prost::Message)]
struct RawCommitInfo {
    #[prost(int64, tag = "1")]
    version: i64,
    #[prost(message, repeated, tag = "2")]
    store_infos: Vec<RawStoreInfo>,
    #[prost(message, optional, tag = "3")]
    timestamp: Option<prost_types::Timestamp>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct RawStoreInfo {
    #[prost(string, tag = "1")]
    name: String,
    #[prost(message, optional, tag = "2")]
    commit_id: Option<RawCommitId>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct RawCommitId {
    #[prost(int64, tag = "1")]
    version: i64,
    #[prost(bytes = "vec", tag = "2")]
    hash: Vec<u8>,
}
