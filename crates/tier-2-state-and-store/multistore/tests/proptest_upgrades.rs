//! Property tests for store upgrades of the commit multistore.
//!
//! A store is added at a height, removed, or mounted as a memory store,
//! and the commit hash is compared with the simple-map Merkle root written
//! here and with stand-alone IAVL trees. The store runs in memory and on a
//! backend in lockstep, against a `BTreeMap` model.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use multistore::kvdb::{KvBackend, MemBackend};
use multistore::{
    CommitId, Error, Hash, PruningOptions, Store, StoreInfo, StoreKind, StoreOptions, Version,
};
use proptest::prelude::*;

type Entries = BTreeMap<Vec<u8>, Vec<u8>>;
type Model = BTreeMap<String, Entries>;

const BASE: [&str; 2] = ["acc", "bank"];
/// The store that an upgrade adds. Its name sorts between the base
/// stores' names.
const ADDED: &str = "auth";

fn uvarint(mut n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while n >= 0x80 {
        out.push(u8::try_from(n & 0x7f).unwrap() | 0x80);
        n >>= 7;
    }
    out.push(u8::try_from(n).unwrap());
    out
}

/// The SDK's `CommitInfo.Hash`: the Merkle root of the stores sorted by
/// name, each leaf the length-prefixed name and the length-prefixed
/// SHA-256 of the store's hash (of no bytes for a memory store).
fn reference_hash(infos: &[(String, Option<Hash>)]) -> Hash {
    let mut sorted: Vec<&(String, Option<Hash>)> = infos.iter().collect();
    sorted.sort();
    let leaves: Vec<Vec<u8>> = sorted
        .iter()
        .map(|(name, root)| {
            let value = hash::sha256(root.as_ref().map_or(&[][..], |root| &root[..]));
            [
                uvarint(name.len()),
                name.as_bytes().to_vec(),
                uvarint(value.len()),
                value.to_vec(),
            ]
            .concat()
        })
        .collect();
    merkle::root_from_byte_slices(&leaves)
}

/// One block: writes (store index, key, value or delete) and a commit.
type Block = Vec<(usize, Vec<u8>, Option<Vec<u8>>)>;

fn block() -> impl Strategy<Value = Block> {
    proptest::collection::vec(
        (
            0usize..3,
            proptest::collection::vec(0u8..4, 1..=2),
            proptest::option::weighted(0.8, proptest::collection::vec(any::<u8>(), 1..4)),
        ),
        0..6,
    )
}

fn blocks(count: std::ops::Range<usize>) -> impl Strategy<Value = Vec<Block>> {
    proptest::collection::vec(block(), count)
}

fn open(backend: &Arc<dyn KvBackend>) -> Store {
    Store::open(
        Arc::clone(backend),
        StoreOptions {
            pruning: PruningOptions::nothing(),
            node_cache_size: 16,
            background_pruning: false,
            ..StoreOptions::default()
        },
    )
}

/// A store in memory and one on a backend, with the base stores.
fn new_pair(backend: &Arc<dyn KvBackend>) -> [Store; 2] {
    let mut pair = [Store::new(), open(backend)];
    pair[0].set_pruning(PruningOptions::nothing());
    for store in &mut pair {
        for name in BASE {
            store.mount_store(name, StoreKind::Iavl).unwrap();
        }
        store.load_latest_version().unwrap();
    }
    pair
}

/// Applies the writes of a block to the stores in `names` (a write to an
/// index past the end goes to the last store) and commits.
fn run_block(
    pair: &mut [Store],
    model: &mut Model,
    names: &[&str],
    block: &Block,
) -> Result<CommitId, TestCaseError> {
    for (index, key, value) in block {
        let name = names[(*index).min(names.len() - 1)];
        for store in pair.iter_mut() {
            let kv = store.get_store_mut(name).unwrap();
            match value {
                Some(value) => kv.set(key.clone(), value.clone()).unwrap(),
                None => kv.delete(key).unwrap(),
            };
        }
        let entries = model.entry(name.to_owned()).or_default();
        match value {
            Some(value) => entries.insert(key.clone(), value.clone()),
            None => entries.remove(key),
        };
    }
    let id = pair[0].commit().unwrap();
    for store in pair.iter_mut().skip(1) {
        prop_assert_eq!(store.commit().unwrap(), id);
    }
    Ok(id)
}

fn entries(store: &Store, name: &str) -> Entries {
    store
        .get_store(name)
        .unwrap()
        .iter(None, None)
        .unwrap()
        .map(|entry| (entry.key, entry.value))
        .collect()
}

/// The root hash of a stand-alone IAVL tree that gets the given writes,
/// in order, in one commit at `version`.
fn tree_hash<'a>(
    writes: impl IntoIterator<Item = (&'a Vec<u8>, Option<&'a Vec<u8>>)>,
    version: Version,
) -> Hash {
    let mut tree = iavl::Tree::with_initial_version(version).unwrap();
    for (key, value) in writes {
        match value {
            Some(value) => tree.set(key.clone(), value.clone()).unwrap(),
            None => tree.remove(key).unwrap(),
        };
    }
    tree.save_version().unwrap().root_hash
}

/// Checks the last commit of `store`: its commit info lists exactly
/// `names` at the commit version, and the commit hash is the reference
/// hash of the stores' roots.
fn check_commit(store: &Store, id: &CommitId, names: &[&str]) -> Result<(), TestCaseError> {
    let info = store.get_commit_info(id.version).unwrap();
    let listed: Vec<&str> = info
        .store_infos
        .iter()
        .map(|info| info.name.as_str())
        .collect();
    let mut expected: Vec<&str> = names.to_vec();
    expected.sort_unstable();
    prop_assert_eq!(listed, expected);
    let mut roots = Vec::new();
    for info in &info.store_infos {
        let commit = info.commit_id.as_ref().unwrap();
        prop_assert_eq!(commit.version, id.version);
        prop_assert_eq!(
            commit.hash,
            store.get_store(&info.name).unwrap().root_hash()
        );
        roots.push((info.name.clone(), Some(commit.hash)));
    }
    prop_assert_eq!(id.hash, reference_hash(&roots));
    prop_assert_eq!(store.last_commit_id(), Ok(*id));
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// A store that an upgrade adds at a height has its first version at
    /// that height. From then on the commit info lists it and the commit
    /// hash covers it. A view of an earlier height has the store empty
    /// and names it as absent; a view of a later height has what the
    /// store held then. Mounting the store when the node starts again
    /// before the upgrade block gives the same commits, and the store
    /// cannot be left out once a commit lists it.
    #[test]
    fn a_store_added_by_an_upgrade_starts_at_the_upgrade_height(
        before in blocks(1..4),
        after in blocks(1..4),
    ) {
        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let mut pair = new_pair(&backend);
        let mut model = Model::new();
        let mut history: BTreeMap<Version, Model> = BTreeMap::new();
        for block in &before {
            let id = run_block(&mut pair, &mut model, &BASE, block)?;
            check_commit(&pair[0], &id, &BASE)?;
            history.insert(id.version, model.clone());
        }
        let upgrade = Version::try_from(before.len()).unwrap() + 1;

        // The same node, started again with the new store mounted before
        // the upgrade block.
        let twin_backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let mut twin = new_pair(&twin_backend);
        let mut twin_model = Model::new();
        for block in &before {
            run_block(&mut twin, &mut twin_model, &BASE, block)?;
        }
        drop(twin);
        let mut restarted = open(&twin_backend);
        for name in BASE {
            restarted.mount_store(name, StoreKind::Iavl).unwrap();
        }
        restarted.mount_store(ADDED, StoreKind::Iavl).unwrap();
        prop_assert_eq!(restarted.load_latest_version().unwrap().version, upgrade - 1);

        for store in &mut pair {
            store.mount_store_at(ADDED, StoreKind::Iavl, upgrade).unwrap();
            prop_assert_eq!(
                store.mount_store_at(ADDED, StoreKind::Iavl, upgrade),
                Err(Error::DuplicateStoreName(ADDED.to_owned()))
            );
        }
        let names = [BASE[0], BASE[1], ADDED];
        let mut first = true;
        for block in &after {
            let id = run_block(&mut pair, &mut model, &names, block)?;
            for store in &pair {
                check_commit(store, &id, &names)?;
            }
            let mut restarted_pair = [restarted];
            let twin_id = run_block(&mut restarted_pair, &mut twin_model, &names, block)?;
            prop_assert_eq!(&twin_id, &id);
            [restarted] = restarted_pair;
            if first {
                // The first commit of the new store is a tree of its own
                // at the upgrade height, with the writes of the block.
                prop_assert_eq!(id.version, upgrade);
                let writes = block
                    .iter()
                    .filter(|(index, _, _)| *index >= 2)
                    .map(|(_, key, value)| (key, value.as_ref()));
                prop_assert_eq!(
                    pair[0].get_store(ADDED).unwrap().root_hash(),
                    tree_hash(writes, upgrade)
                );
                first = false;
            }
            history.insert(id.version, model.clone());
        }

        for store in &pair {
            for (version, then) in &history {
                let view = store.view_at(*version).unwrap();
                for name in names {
                    let expected = then.get(name).cloned().unwrap_or_default();
                    prop_assert_eq!(entries(&view, name), expected, "{} at {}", name, version);
                }
                let absent = store.absent_at(*version).unwrap();
                if *version < upgrade {
                    prop_assert_eq!(absent, vec![ADDED.to_owned()]);
                    prop_assert!(store.get_commit_info(*version).unwrap().store_info(ADDED).is_none());
                } else {
                    prop_assert!(absent.is_empty());
                }
            }
            let last = *history.keys().next_back().unwrap();
            prop_assert_eq!(store.view_at(last + 1).err(), Some(Error::VersionNotFound { version: last + 1 }));
            prop_assert_eq!(store.absent_at(last + 1).err(), Some(Error::VersionNotFound { version: last + 1 }));
        }

        // The node starts again with all three stores, but not without
        // the new one.
        let id = pair[0].last_commit_id().unwrap();
        drop(pair);
        let mut reopened = open(&backend);
        for name in names {
            reopened.mount_store(name, StoreKind::Iavl).unwrap();
        }
        prop_assert_eq!(reopened.load_latest_version(), Ok(id));
        for name in names {
            prop_assert_eq!(entries(&reopened, name), model.get(name).cloned().unwrap_or_default());
        }
        let mut without = open(&backend);
        for name in BASE {
            without.mount_store(name, StoreKind::Iavl).unwrap();
        }
        prop_assert_eq!(without.load_latest_version(), Err(Error::UnknownStore(ADDED.to_owned())));
    }

    /// A removed store leaves the commit set: later commit infos do not
    /// list it and the commit hash does not cover it. The commit infos of
    /// earlier heights keep it. The node starts again without the store,
    /// and not with it. A store that is not mounted cannot be removed.
    #[test]
    fn a_removed_store_leaves_the_commit_set(
        before in blocks(1..4),
        after in blocks(1..4),
    ) {
        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let mut pair = new_pair(&backend);
        for store in &mut pair {
            store.mount_store(ADDED, StoreKind::Iavl).unwrap();
        }
        let all = [BASE[0], BASE[1], ADDED];
        let mut model = Model::new();
        let mut last_before = None;
        for block in &before {
            let id = run_block(&mut pair, &mut model, &all, block)?;
            check_commit(&pair[1], &id, &all)?;
            last_before = Some(id);
        }
        let last_before = last_before.unwrap();
        for store in &mut pair {
            prop_assert_eq!(store.remove_store("gov"), Err(Error::UnknownStore("gov".to_owned())));
            store.remove_store(ADDED).unwrap();
            prop_assert_eq!(store.remove_store(ADDED), Err(Error::UnknownStore(ADDED.to_owned())));
            prop_assert!(!store.has_store(ADDED));
            prop_assert!(store.get_store(ADDED).is_err());
            // Nothing changes before the next commit.
            prop_assert_eq!(store.last_commit_id(), Ok(last_before));
        }
        model.remove(ADDED);
        let mut id = last_before;
        for block in &after {
            id = run_block(&mut pair, &mut model, &BASE, block)?;
            for store in &pair {
                check_commit(store, &id, &BASE)?;
            }
        }
        for store in &pair {
            let info = store.get_commit_info(last_before.version).unwrap();
            prop_assert!(info.store_info(ADDED).is_some());
            prop_assert_eq!(info.commit_id(), Ok(last_before));
        }

        drop(pair);
        let mut reopened = open(&backend);
        for name in BASE {
            reopened.mount_store(name, StoreKind::Iavl).unwrap();
        }
        prop_assert_eq!(reopened.load_latest_version(), Ok(id));
        for name in BASE {
            prop_assert_eq!(entries(&reopened, name), model.get(name).cloned().unwrap_or_default());
        }
        let mut with = open(&backend);
        for name in all {
            with.mount_store(name, StoreKind::Iavl).unwrap();
        }
        prop_assert!(matches!(with.load_latest_version(), Err(Error::Corrupted(_))));
    }

    /// A memory store is listed in each commit info without a commit ID
    /// and goes into the commit hash as an empty root. It holds no data.
    /// It can be unmounted at any time; an IAVL store can be unmounted
    /// only before its first commit.
    #[test]
    fn a_memory_store_is_committed_as_an_empty_root(
        blocks in blocks(1..4),
        name in proptest::sample::select(&["aaa", "auth", "capability", "zzz"][..]),
    ) {
        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let mut pair = new_pair(&backend);
        let mut plain = new_pair(&(Arc::new(MemBackend::new()) as Arc<dyn KvBackend>));
        for store in &mut pair {
            store.mount_store(name, StoreKind::Memory).unwrap();
            prop_assert_eq!(
                store.mount_store(name, StoreKind::Iavl),
                Err(Error::DuplicateStoreName(name.to_owned()))
            );
            prop_assert!(store.has_store(name));
            prop_assert!(store.get_store(name).is_err());
        }
        let mut model = Model::new();
        let mut plain_model = Model::new();
        let mut id = CommitId::zero();
        for block in &blocks {
            id = run_block(&mut pair, &mut model, &BASE, block)?;
            let plain_id = run_block(&mut plain, &mut plain_model, &BASE, block)?;
            // The memory store changes the commit hash.
            prop_assert_ne!(&plain_id.hash, &id.hash);
            for store in &pair {
                let info = store.get_commit_info(id.version).unwrap();
                prop_assert_eq!(info.store_infos.len(), 3);
                prop_assert_eq!(
                    info.store_info(name),
                    Some(&StoreInfo { name: name.to_owned(), commit_id: None })
                );
                let roots: Vec<(String, Option<Hash>)> = info
                    .store_infos
                    .iter()
                    .map(|info| (info.name.clone(), info.commit_id.as_ref().map(|id| id.hash)))
                    .collect();
                prop_assert_eq!(id.hash, reference_hash(&roots));
                for base in BASE {
                    prop_assert_eq!(
                        info.store_info(base).unwrap().commit_id.as_ref().unwrap().hash,
                        store.get_store(base).unwrap().root_hash()
                    );
                }
            }
        }

        // The node starts again only with the memory store mounted.
        let mut without = open(&backend);
        for base in BASE {
            without.mount_store(base, StoreKind::Iavl).unwrap();
        }
        prop_assert_eq!(without.load_latest_version(), Err(Error::UnknownStore(name.to_owned())));
        let mut reopened = open(&backend);
        for base in BASE {
            reopened.mount_store(base, StoreKind::Iavl).unwrap();
        }
        reopened.mount_store(name, StoreKind::Memory).unwrap();
        prop_assert_eq!(reopened.load_latest_version(), Ok(id));

        for store in &mut pair {
            // An IAVL store with a commit stays.
            prop_assert!(matches!(store.unmount_store(BASE[0]), Err(Error::Corrupted(_))));
            prop_assert_eq!(store.unmount_store("gov"), Err(Error::UnknownStore("gov".to_owned())));
            store.mount_store("gov", StoreKind::Iavl).unwrap();
            store.unmount_store("gov").unwrap();
            prop_assert!(!store.has_store("gov"));
            store.unmount_store(name).unwrap();
            prop_assert!(!store.has_store(name));
        }
        // Without the memory store the next commit is the commit of the
        // plain stores.
        let next = run_block(&mut pair, &mut model, &BASE, &Vec::new())?;
        let plain_next = run_block(&mut plain, &mut plain_model, &BASE, &Vec::new())?;
        prop_assert_eq!(next, plain_next);
    }

    /// The commit timestamp goes into the commit info of the next commit
    /// only, and not into the commit hash.
    #[test]
    fn the_commit_timestamp_is_recorded_and_not_hashed(
        blocks in blocks(2..4),
        seconds in 1i64..2_000_000_000,
        nanos in 0i32..1_000_000_000,
    ) {
        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let mut pair = new_pair(&backend);
        let mut plain = new_pair(&(Arc::new(MemBackend::new()) as Arc<dyn KvBackend>));
        let mut model = Model::new();
        let mut plain_model = Model::new();
        let timestamp = prost_types::Timestamp { seconds, nanos };
        for store in &mut pair {
            store.set_commit_timestamp(timestamp);
        }
        let mut ids = Vec::new();
        for block in &blocks {
            let id = run_block(&mut pair, &mut model, &BASE, block)?;
            prop_assert_eq!(&run_block(&mut plain, &mut plain_model, &BASE, block)?, &id);
            ids.push(id);
        }
        for store in pair.iter().chain(&plain) {
            let zero = store.get_commit_info(ids[1].version).unwrap().timestamp;
            prop_assert_ne!(zero, Some(timestamp));
            prop_assert_eq!(plain[0].get_commit_info(ids[0].version).unwrap().timestamp, zero);
        }
        for store in &pair {
            prop_assert_eq!(store.get_commit_info(ids[0].version).unwrap().timestamp, Some(timestamp));
        }
    }

    /// A store that cosmos-sdk v0.46 adds at a height (iavl v0.19) hashes
    /// the nodes of its first commit with version 1; a store added the
    /// usual way hashes them with the upgrade height. The first version
    /// of both is the upgrade height.
    #[test]
    fn a_v019_store_hashes_its_first_nodes_at_version_one(
        before in blocks(1..4),
        writes in proptest::collection::btree_map(
            proptest::collection::vec(0u8..4, 1..=2),
            proptest::collection::vec(any::<u8>(), 1..4),
            1..5,
        ),
    ) {
        let mut old = new_pair(&(Arc::new(MemBackend::new()) as Arc<dyn KvBackend>));
        let mut new = new_pair(&(Arc::new(MemBackend::new()) as Arc<dyn KvBackend>));
        let mut model = Model::new();
        let mut new_model = Model::new();
        for block in &before {
            run_block(&mut old, &mut model, &BASE, block)?;
            run_block(&mut new, &mut new_model, &BASE, block)?;
        }
        let upgrade = Version::try_from(before.len()).unwrap() + 1;
        for store in &mut old {
            store.mount_iavl_store_at_v019(ADDED, upgrade).unwrap();
        }
        for store in &mut new {
            store.mount_store_at(ADDED, StoreKind::Iavl, upgrade).unwrap();
        }
        let names = [BASE[0], BASE[1], ADDED];
        let block: Block = writes
            .iter()
            .map(|(key, value)| (2, key.clone(), Some(value.clone())))
            .collect();
        let old_id = run_block(&mut old, &mut model, &names, &block)?;
        let new_id = run_block(&mut new, &mut new_model, &names, &block)?;
        prop_assert_eq!(old_id.version, upgrade);
        prop_assert_eq!(new_id.version, upgrade);
        for store in &old {
            check_commit(store, &old_id, &names)?;
            prop_assert_eq!(store.get_store(ADDED).unwrap().root_hash(), tree_hash(writes.iter().map(|(key, value)| (key, Some(value))), 1));
            prop_assert_eq!(store.get_store(ADDED).unwrap().tree().available_versions(), vec![upgrade]);
        }
        for store in &new {
            prop_assert_eq!(store.get_store(ADDED).unwrap().root_hash(), tree_hash(writes.iter().map(|(key, value)| (key, Some(value))), upgrade));
        }
        // The two hashes differ when the upgrade is not at height 1; an
        // upgrade is never at height 1 here.
        prop_assert_ne!(&old_id.hash, &new_id.hash);

        // The store goes on from the upgrade height as other stores do.
        // A block that writes each key again makes each node of the tree
        // again, so the root is the root of a tree made at that height.
        let rewritten: Entries = writes
            .iter()
            .map(|(key, value)| (key.clone(), [value.as_slice(), &[1]].concat()))
            .collect();
        let next: Block = rewritten
            .iter()
            .map(|(key, value)| (2, key.clone(), Some(value.clone())))
            .collect();
        let next_id = run_block(&mut old, &mut model, &names, &next)?;
        prop_assert_eq!(next_id.version, upgrade + 1);
        for store in &old {
            check_commit(store, &next_id, &names)?;
            prop_assert_eq!(
                store.get_store(ADDED).unwrap().root_hash(),
                tree_hash(rewritten.iter().map(|(key, value)| (key, Some(value))), upgrade + 1)
            );
            prop_assert_eq!(entries(store, ADDED), model.get(ADDED).cloned().unwrap_or_default());
            let view = store.view_at(upgrade).unwrap();
            prop_assert_eq!(entries(&view, ADDED), writes.clone());
            prop_assert_eq!(store.absent_at(upgrade - 1).unwrap(), vec![ADDED.to_owned()]);
        }
    }
}
