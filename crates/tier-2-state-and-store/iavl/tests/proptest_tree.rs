//! Property tests for the IAVL tree.
//!
//! The tree is compared with a `BTreeMap` model over random sequences of
//! sets, removes, commits, rollbacks, cold reopens and prunes. The root
//! hash and the tree shape are checked with code that is independent of the
//! crate: the export stream is folded with the Go IAVL v1 hash rules and the
//! AVL invariants written here.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::type_complexity,
    clippy::cast_possible_wrap,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "test code: failures panic, and the model casts small test sizes the way Go IAVL does"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use iavl::kvdb::{KvBackend, MemBackend, WriteBatch};
use iavl::{CommitInfo, ExportNode, Hash, Importer, NodeCache, NodeDb, Tree, Version};
use proptest::prelude::*;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Debug, Clone)]
enum Op {
    Set(Vec<u8>, Vec<u8>),
    Remove(Vec<u8>),
    Commit,
    /// Discard the uncommitted changes.
    Rollback,
    /// Reopen the storage-backed tree from its backend with an empty cache.
    Reopen,
}

/// Keys from a small space, so that sets replace, removes hit and the tree
/// rebalances often.
fn key() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(0u8..6, 1..=3)
}

fn value() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..6)
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (key(), value()).prop_map(|(k, v)| Op::Set(k, v)),
        4 => key().prop_map(Op::Remove),
        3 => Just(Op::Commit),
        1 => Just(Op::Rollback),
        1 => Just(Op::Reopen),
    ]
}

fn ops(max: usize) -> impl Strategy<Value = Vec<Op>> {
    proptest::collection::vec(op(), 0..max)
}

/// One end of an iteration range.
#[derive(Debug, Clone)]
enum Bound {
    Unbounded,
    /// A key of the tree: the edge where `[start, end)` is easy to get wrong.
    Present(prop::sample::Index),
    /// Any key, also the empty one and ones the tree never held.
    Any(Vec<u8>),
}

impl Bound {
    fn resolve(&self, model: &Model) -> Option<Vec<u8>> {
        match self {
            Self::Unbounded => None,
            Self::Present(_) if model.is_empty() => None,
            Self::Present(index) => model.keys().nth(index.index(model.len())).cloned(),
            Self::Any(key) => Some(key.clone()),
        }
    }
}

fn bound() -> impl Strategy<Value = Bound> {
    prop_oneof![
        1 => Just(Bound::Unbounded),
        3 => any::<prop::sample::Index>().prop_map(Bound::Present),
        2 => proptest::collection::vec(0u8..6, 0..=3).prop_map(Bound::Any),
    ]
}

/// A store over `backend` with a cache so small that nodes are evicted and
/// decoded again all the time.
fn cold(backend: &Arc<dyn KvBackend>) -> Arc<NodeDb> {
    NodeDb::new(Arc::clone(backend), Vec::new(), NodeCache::new(2))
}

fn entries(iter: iavl::Iter) -> Vec<(Vec<u8>, Vec<u8>)> {
    iter.map(|e| {
        let e = e.expect("iterator entry");
        (e.key, e.value)
    })
    .collect()
}

fn model_entries(model: &Model) -> Vec<(Vec<u8>, Vec<u8>)> {
    model.iter().map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// The half-open range `[start, end)` of the model. An inverted range is
/// empty.
fn model_range(model: &Model, start: Option<&[u8]>, end: Option<&[u8]>) -> Vec<(Vec<u8>, Vec<u8>)> {
    model
        .iter()
        .filter(|(k, _)| start.is_none_or(|s| k.as_slice() >= s))
        .filter(|(k, _)| end.is_none_or(|e| k.as_slice() < e))
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect()
}

/// The storage-backed tree, the in-memory tree and the model, driven in
/// lockstep.
struct Harness {
    backend: Arc<dyn KvBackend>,
    disk: Tree,
    mem: Tree,
    /// Uncommitted state.
    working: Model,
    /// Every committed version: its commit result and content.
    committed: BTreeMap<Version, (CommitInfo, Model)>,
}

impl Harness {
    fn new() -> Self {
        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let disk = Tree::open(cold(&backend)).expect("open");
        Self {
            backend,
            disk,
            mem: Tree::new(),
            working: Model::new(),
            committed: BTreeMap::new(),
        }
    }

    fn last_committed(&self) -> Model {
        self.committed
            .values()
            .next_back()
            .map(|(_, model)| model.clone())
            .unwrap_or_default()
    }

    fn apply(&mut self, op: &Op) -> Result<(), TestCaseError> {
        match op {
            Op::Set(k, v) => {
                let expected = self.working.insert(k.clone(), v.clone());
                prop_assert_eq!(&self.disk.set(k.clone(), v.clone()).unwrap(), &expected);
                prop_assert_eq!(&self.mem.set(k.clone(), v.clone()).unwrap(), &expected);
            }
            Op::Remove(k) => {
                let expected = self.working.remove(k);
                prop_assert_eq!(&self.disk.remove(k).unwrap(), &expected);
                prop_assert_eq!(&self.mem.remove(k).unwrap(), &expected);
            }
            Op::Commit => {
                let disk = self.disk.save_version().unwrap();
                let mem = self.mem.save_version().unwrap();
                prop_assert_eq!(&disk, &mem);
                prop_assert_eq!(disk.size, self.working.len());
                prop_assert_eq!(
                    disk.version,
                    self.committed.keys().next_back().map_or(1, |v| v + 1)
                );
                self.committed
                    .insert(disk.version, (disk, self.working.clone()));
            }
            Op::Rollback => {
                self.disk.rollback();
                self.mem.rollback();
                self.working = self.last_committed();
            }
            Op::Reopen => {
                // Uncommitted changes do not survive a reopen.
                self.disk = Tree::open(cold(&self.backend)).unwrap();
                self.mem.rollback();
                self.working = self.last_committed();
            }
        }
        prop_assert_eq!(self.disk.root_hash(), self.mem.root_hash());
        prop_assert_eq!(self.disk.len(), self.working.len());
        prop_assert_eq!(self.mem.len(), self.working.len());
        prop_assert_eq!(self.disk.is_empty(), self.working.is_empty());
        Ok(())
    }

    fn run(ops: &[Op]) -> Result<Self, TestCaseError> {
        let mut harness = Self::new();
        for op in ops {
            harness.apply(op)?;
        }
        Ok(harness)
    }
}

// --- Independent reference for hashes and shape (Go IAVL v1) ---------------

fn put_uvarint(out: &mut Vec<u8>, mut x: u64) {
    while x >= 0x80 {
        out.push((x as u8) | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}

/// Go `binary.PutVarint`: zig-zag, then unsigned varint.
fn put_varint(out: &mut Vec<u8>, x: i64) {
    put_uvarint(out, ((x << 1) ^ (x >> 63)) as u64);
}

fn put_bytes(out: &mut Vec<u8>, bytes: &[u8]) {
    put_uvarint(out, bytes.len() as u64);
    out.extend_from_slice(bytes);
}

/// A subtree rebuilt from the export stream.
#[derive(Debug, Clone)]
struct Sub {
    hash: Hash,
    height: i8,
    size: i64,
    min_key: Vec<u8>,
    max_key: Vec<u8>,
}

/// Folds a post-order export stream into its root, checking the IAVL shape
/// rules on the way. Returns `None` for an empty stream.
fn fold_export(nodes: &[ExportNode], tree_version: Version) -> Result<Option<Sub>, TestCaseError> {
    let mut stack: Vec<Sub> = Vec::new();
    for node in nodes {
        prop_assert!(node.version >= 1 && node.version <= tree_version);
        if node.height == 0 {
            let mut pre = Vec::new();
            put_varint(&mut pre, 0);
            put_varint(&mut pre, 1);
            put_varint(&mut pre, node.version);
            put_bytes(&mut pre, &node.key);
            put_bytes(&mut pre, &hash::sha256(&node.value));
            stack.push(Sub {
                hash: hash::sha256(&pre),
                height: 0,
                size: 1,
                min_key: node.key.clone(),
                max_key: node.key.clone(),
            });
            continue;
        }
        prop_assert!(node.value.is_empty(), "inner nodes carry no value");
        let right = stack.pop().expect("inner node has a right child");
        let left = stack.pop().expect("inner node has a left child");
        // AVL: the height is exact and the children differ by at most one.
        prop_assert_eq!(node.height, left.height.max(right.height) + 1);
        prop_assert!((left.height - right.height).abs() <= 1, "unbalanced");
        // IAVL: the separator key is the smallest key of the right subtree,
        // and every key on the left is smaller.
        prop_assert_eq!(&node.key, &right.min_key);
        prop_assert!(left.max_key < right.min_key);
        let size = left.size + right.size;
        let mut pre = Vec::new();
        put_varint(&mut pre, i64::from(node.height));
        put_varint(&mut pre, size);
        put_varint(&mut pre, node.version);
        put_bytes(&mut pre, &left.hash);
        put_bytes(&mut pre, &right.hash);
        stack.push(Sub {
            hash: hash::sha256(&pre),
            height: node.height,
            size,
            min_key: left.min_key,
            max_key: right.max_key,
        });
    }
    prop_assert!(stack.len() <= 1, "export stream leaves more than one root");
    Ok(stack.pop())
}

fn export(tree: &Tree, version: Version) -> Vec<ExportNode> {
    tree.export(version)
        .expect("export")
        .map(|node| node.expect("export node"))
        .collect()
}

fn write(backend: &Arc<dyn KvBackend>, batch: WriteBatch) {
    backend.write(batch).expect("write batch");
}

fn dump(backend: &Arc<dyn KvBackend>) -> Vec<(Vec<u8>, Vec<u8>)> {
    backend
        .prefix_range(&[], false)
        .expect("range")
        .map(|kv| kv.expect("entry"))
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Storage-backed and in-memory trees agree with a `BTreeMap` on every
    /// return value, on the content and commit result of every version, and
    /// with each other on every root hash, across commits, rollbacks and
    /// cold reopens.
    #[test]
    fn tree_matches_btreemap_model(ops in ops(120)) {
        let harness = Harness::run(&ops)?;

        let expected = model_entries(&harness.working);
        prop_assert_eq!(&entries(harness.disk.iter(None, None)), &expected);
        prop_assert_eq!(&entries(harness.mem.iter(None, None)), &expected);
        for (k, v) in &harness.working {
            prop_assert_eq!(harness.disk.get(k).unwrap(), Some(v.clone()));
            prop_assert_eq!(harness.mem.get(k).unwrap(), Some(v.clone()));
        }

        let versions: Vec<Version> = harness.committed.keys().copied().collect();
        prop_assert_eq!(&harness.disk.available_versions(), &versions);
        prop_assert_eq!(&harness.mem.available_versions(), &versions);
        for (version, (info, model)) in &harness.committed {
            for tree in [&harness.disk, &harness.mem] {
                let snap = tree.get_immutable(*version).unwrap();
                prop_assert_eq!(snap.version(), *version);
                prop_assert_eq!(snap.root_hash(), info.root_hash);
                prop_assert_eq!(snap.len(), model.len());
                prop_assert_eq!(&entries(snap.iter(None, None)), &model_entries(model));
            }
        }
    }

    /// Forward and reverse iteration over any `[start, end)` range, also an
    /// inverted or absent-key one, returns the model's range, on the working
    /// tree (with uncommitted changes) and on a committed version.
    #[test]
    fn range_iteration_matches_model(
        ops in ops(80),
        start in bound(),
        end in bound(),
    ) {
        let harness = Harness::run(&ops)?;
        let (start, end) = (start.resolve(&harness.working), end.resolve(&harness.working));
        let (start, end) = (start.as_deref(), end.as_deref());

        let expected = model_range(&harness.working, start, end);
        let mut reversed = expected.clone();
        reversed.reverse();
        for tree in [&harness.disk, &harness.mem] {
            prop_assert_eq!(&entries(tree.iter(start, end)), &expected);
            prop_assert_eq!(&entries(tree.reverse_iter(start, end)), &reversed);
        }

        if let Some((version, (_, model))) = harness.committed.iter().next() {
            let expected = model_range(model, start, end);
            let mut reversed = expected.clone();
            reversed.reverse();
            let snap = harness.disk.get_immutable(*version).unwrap();
            prop_assert_eq!(&entries(snap.iter(start, end)), &expected);
            prop_assert_eq!(&entries(snap.reverse_iter(start, end)), &reversed);
        }
    }

    /// Every committed version exports a post-order stream that is a
    /// balanced AVL tree with IAVL separator keys, has the model's leaves,
    /// and hashes to the committed root hash under the Go IAVL v1 rules
    /// (computed here, without the crate's hashing code).
    #[test]
    fn export_is_a_balanced_tree_that_hashes_to_the_root(ops in ops(120)) {
        let harness = Harness::run(&ops)?;
        for (version, (info, model)) in &harness.committed {
            let nodes = export(&harness.disk, *version);
            prop_assert_eq!(&nodes, &export(&harness.mem, *version));

            let leaves: Vec<(Vec<u8>, Vec<u8>)> = nodes
                .iter()
                .filter(|n| n.height == 0)
                .map(|n| (n.key.clone(), n.value.clone()))
                .collect();
            prop_assert_eq!(&leaves, &model_entries(model));

            match fold_export(&nodes, *version)? {
                None => {
                    prop_assert!(model.is_empty());
                    prop_assert_eq!(info.root_hash, hash::sha256(&[]));
                }
                Some(root) => {
                    prop_assert_eq!(root.hash, info.root_hash);
                    prop_assert_eq!(root.size, model.len() as i64);
                }
            }
        }
    }

    /// Importing the export of any version, into storage or into memory,
    /// gives the same root hash and content, and the imported tree then
    /// commits in lockstep with the original.
    #[test]
    fn export_import_round_trips(ops in ops(80), more in ops(30)) {
        let mut harness = Harness::run(&ops)?;
        // Import needs a committed version; work on the latest one.
        harness.apply(&Op::Commit)?;
        let version = harness.disk.version();
        let nodes = export(&harness.disk, version);

        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let mut importer = Importer::new(Some(cold(&backend)), version).unwrap();
        for node in nodes.iter().cloned() {
            importer.add(node).unwrap();
        }
        let mut batch = WriteBatch::new();
        let imported = importer.commit(&mut batch).unwrap();
        write(&backend, batch);
        prop_assert_eq!(imported.root_hash(), harness.disk.root_hash());
        // Read it back from storage, not from the importer's memory.
        let mut imported = Tree::open(cold(&backend)).unwrap();

        let mut importer = Importer::new(None, version).unwrap();
        for node in nodes {
            importer.add(node).unwrap();
        }
        let mut in_memory = importer.commit(&mut WriteBatch::new()).unwrap();

        for tree in [&imported, &in_memory] {
            prop_assert_eq!(tree.version(), version);
            prop_assert_eq!(tree.root_hash(), harness.disk.root_hash());
            prop_assert_eq!(
                &entries(tree.iter(None, None)),
                &model_entries(&harness.working)
            );
        }

        for op in more.iter().chain([&Op::Commit]) {
            harness.apply(op)?;
            match op {
                Op::Set(k, v) => {
                    imported.set(k.clone(), v.clone()).unwrap();
                    in_memory.set(k.clone(), v.clone()).unwrap();
                }
                Op::Remove(k) => {
                    imported.remove(k).unwrap();
                    in_memory.remove(k).unwrap();
                }
                Op::Commit => {
                    let expected = &harness.committed[&harness.disk.version()].0;
                    prop_assert_eq!(&imported.save_version().unwrap(), expected);
                    prop_assert_eq!(&in_memory.save_version().unwrap(), expected);
                }
                Op::Rollback | Op::Reopen => {
                    imported.rollback();
                    in_memory.rollback();
                }
            }
        }
    }

    /// Pruning any subset of versions leaves exactly the kept versions (and
    /// the latest), each with its exact content and root hash, also after a
    /// cold reopen. Later commits are the same as on a tree that was never
    /// pruned. Pruning down to one version leaves no node or orphan record
    /// that this version does not use.
    #[test]
    fn pruning_keeps_retained_versions_exact(
        ops in ops(120),
        keep_mask in any::<u64>(),
        more in ops(30),
    ) {
        let mut harness = Harness::run(&ops)?;
        harness.apply(&Op::Commit)?;
        let latest = harness.disk.version();
        let keep = |v: Version| keep_mask >> (v % 64) & 1 == 1;

        let mut pruned = Tree::open(cold(&harness.backend)).unwrap();
        let mut batch = WriteBatch::new();
        let deleted = pruned.prune(keep, &mut batch).unwrap();
        write(&harness.backend, batch);

        let expected: Vec<Version> = harness
            .committed
            .keys()
            .copied()
            .filter(|v| *v == latest || keep(*v))
            .collect();
        let expected_deleted: Vec<Version> = harness
            .committed
            .keys()
            .copied()
            .filter(|v| !expected.contains(v))
            .collect();
        prop_assert_eq!(&deleted, &expected_deleted);

        let reopened = Tree::open(cold(&harness.backend)).unwrap();
        for tree in [&pruned, &reopened] {
            prop_assert_eq!(&tree.available_versions(), &expected);
            for (version, (info, model)) in &harness.committed {
                if !expected.contains(version) {
                    prop_assert!(tree.get_immutable(*version).is_err());
                    continue;
                }
                let snap = tree.get_immutable(*version).unwrap();
                prop_assert_eq!(snap.root_hash(), info.root_hash);
                prop_assert_eq!(&entries(snap.iter(None, None)), &model_entries(model));
            }
        }

        // The in-memory tree was never pruned: it is the reference for the
        // commits that follow.
        let mut pruned = reopened;
        for op in more.iter().chain([&Op::Commit]) {
            match op {
                Op::Set(k, v) => {
                    pruned.set(k.clone(), v.clone()).unwrap();
                    harness.mem.set(k.clone(), v.clone()).unwrap();
                }
                Op::Remove(k) => {
                    pruned.remove(k).unwrap();
                    harness.mem.remove(k).unwrap();
                }
                Op::Commit => {
                    prop_assert_eq!(
                        pruned.save_version().unwrap(),
                        harness.mem.save_version().unwrap()
                    );
                }
                Op::Rollback | Op::Reopen => {
                    pruned.rollback();
                    harness.mem.rollback();
                }
            }
        }

        let mut batch = WriteBatch::new();
        pruned.prune(|_| false, &mut batch).unwrap();
        write(&harness.backend, batch);
        let ndb = pruned.node_db().unwrap();
        prop_assert_eq!(ndb.node_count().unwrap(), (pruned.len() * 2).saturating_sub(1));
        prop_assert_eq!(ndb.orphan_count().unwrap(), 0);
        prop_assert_eq!(
            &entries(Tree::open(cold(&harness.backend)).unwrap().iter(None, None)),
            &entries(harness.mem.iter(None, None))
        );
    }

    /// `rollback_to` a committed version restores the storage to the exact
    /// bytes it had when that version was the latest, and the tree then
    /// commits the same results again for the same operations.
    #[test]
    fn rollback_to_restores_storage_exactly(
        ops in ops(100),
        target in any::<prop::sample::Index>(),
    ) {
        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let mut tree = Tree::open(cold(&backend)).unwrap();
        // The storage and the remaining operations at each committed
        // version; version zero is the empty store.
        let mut checkpoints = vec![(0, dump(&backend), 0usize)];
        let mut infos = Vec::new();
        for (i, op) in ops.iter().enumerate() {
            match op {
                Op::Set(k, v) => {
                    tree.set(k.clone(), v.clone()).unwrap();
                }
                Op::Remove(k) => {
                    tree.remove(k).unwrap();
                }
                Op::Commit => {
                    let info = tree.save_version().unwrap();
                    checkpoints.push((info.version, dump(&backend), i + 1));
                    infos.push(info);
                }
                Op::Rollback | Op::Reopen => tree.rollback(),
            }
        }

        let (version, storage, resume) = &checkpoints[target.index(checkpoints.len())];
        let mut batch = WriteBatch::new();
        tree.rollback_to(*version, &mut batch).unwrap();
        write(&backend, batch);
        prop_assert_eq!(&dump(&backend), storage);
        prop_assert_eq!(tree.version(), *version);

        let mut replayed = Vec::new();
        for op in &ops[*resume..] {
            match op {
                Op::Set(k, v) => {
                    tree.set(k.clone(), v.clone()).unwrap();
                }
                Op::Remove(k) => {
                    tree.remove(k).unwrap();
                }
                Op::Commit => replayed.push(tree.save_version().unwrap()),
                Op::Rollback | Op::Reopen => tree.rollback(),
            }
        }
        let first = usize::try_from(*version).unwrap();
        prop_assert_eq!(&replayed[..], &infos[first..]);
        prop_assert_eq!(&dump(&backend), &checkpoints.last().unwrap().1);
    }

    /// Every key of a committed version has a membership proof that
    /// verifies against that version's root and against nothing else: not
    /// another key, another value or another root. Every absent key has a
    /// non-membership proof with the same properties. Neither kind verifies
    /// as the other.
    #[test]
    fn proofs_are_complete_and_sound(ops in ops(80), probes in proptest::collection::vec(key(), 1..8)) {
        let mut harness = Harness::run(&ops)?;
        harness.apply(&Op::Commit)?;
        let other_root = {
            let mut bytes = [0u8; 32];
            bytes[0] = 1;
            bytes
        };
        for (version, (info, model)) in &harness.committed {
            let snap = harness.disk.get_immutable(*version).unwrap();
            let root = info.root_hash;
            let present = model.keys().take(4).cloned();
            for k in present.chain(probes.iter().cloned()) {
                let Some(proof) = snap.get_with_proof(&k).unwrap() else {
                    // Nothing can be proven about an empty tree.
                    prop_assert!(model.is_empty());
                    continue;
                };
                prop_assert_eq!(proof.key(), k.as_slice());
                let mut other_key = k.clone();
                other_key.push(0);
                if let Some(v) = model.get(&k) {
                    prop_assert_eq!(proof.value(), Some(v.as_slice()));
                    Tree::verify_membership(root, &proof, &k, v).unwrap();
                    let mut other_value = v.clone();
                    other_value.push(0);
                    prop_assert!(Tree::verify_membership(root, &proof, &k, &other_value).is_err());
                    prop_assert!(Tree::verify_membership(root, &proof, &other_key, v).is_err());
                    prop_assert!(Tree::verify_membership(other_root, &proof, &k, v).is_err());
                    prop_assert!(Tree::verify_non_membership(root, &proof, &k).is_err());
                } else {
                    prop_assert!(!proof.is_membership());
                    Tree::verify_non_membership(root, &proof, &k).unwrap();
                    prop_assert!(Tree::verify_non_membership(root, &proof, &other_key).is_err());
                    prop_assert!(Tree::verify_non_membership(other_root, &proof, &k).is_err());
                    prop_assert!(Tree::verify_membership(root, &proof, &k, b"").is_err());
                }
                // A proof made at one version does not verify against a
                // different root of another version.
                for (other, _) in harness.committed.values() {
                    if other.root_hash == root {
                        continue;
                    }
                    let verified = model.get(&k).map_or_else(
                        || Tree::verify_non_membership(other.root_hash, &proof, &k),
                        |v| Tree::verify_membership(other.root_hash, &proof, &k, v),
                    );
                    prop_assert!(verified.is_err());
                }
            }
        }
    }
}
