//! Property tests for the views of a committed version.
//!
//! `at_version` and `snapshot_at` give read-only trees of an earlier
//! version. They are compared with a `BTreeMap` model of each version and
//! with the commit results, for a tree in memory and one on a backend.

#![expect(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use std::collections::BTreeMap;
use std::sync::Arc;

use iavl::kvdb::{KvBackend, MemBackend};
use iavl::{Error, Hash, NodeCache, NodeDb, Tree, Version};
use proptest::prelude::*;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;

#[derive(Debug, Clone)]
enum Op {
    Set(Vec<u8>, Vec<u8>),
    Remove(Vec<u8>),
    Commit,
    Rollback,
}

fn key() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(0u8..5, 1..=2)
}

fn op() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (key(), proptest::collection::vec(any::<u8>(), 0..4)).prop_map(|(k, v)| Op::Set(k, v)),
        4 => key().prop_map(Op::Remove),
        4 => Just(Op::Commit),
        1 => Just(Op::Rollback),
    ]
}

fn entries(tree: &Tree) -> Model {
    tree.iter(None, None)
        .map(|entry| {
            let entry = entry.expect("entry");
            (entry.key, entry.value)
        })
        .collect()
}

/// Checks that `view` is version `version` with the content `model` and
/// the root `root`, and that it knows exactly the versions in `known`.
fn check_view(
    view: &Tree,
    version: Version,
    model: &Model,
    root: Hash,
    known: &[Version],
    probe: &[u8],
) -> Result<(), TestCaseError> {
    prop_assert_eq!(view.version(), version);
    prop_assert_eq!(view.root_hash(), root);
    prop_assert!(!view.is_dirty());
    prop_assert_eq!(view.len(), model.len());
    prop_assert_eq!(view.is_empty(), model.is_empty());
    prop_assert_eq!(&entries(view), model);
    prop_assert_eq!(view.get(probe).unwrap(), model.get(probe).cloned());
    prop_assert_eq!(view.available_versions(), known.to_vec());
    // A proof from the view verifies under the root of its version.
    let proof = view.get_with_proof(probe).unwrap();
    match (model.get(probe), proof) {
        (Some(value), Some(proof)) => {
            prop_assert!(Tree::verify_membership(root, &proof, probe, value).is_ok());
        }
        (None, Some(proof)) => {
            prop_assert!(Tree::verify_non_membership(root, &proof, probe).is_ok());
        }
        (_, None) => prop_assert!(model.is_empty()),
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// A view of a committed version has the content, the size and the
    /// root hash of that version, whatever was written after it. A view
    /// made with `at_version` knows the versions up to its own; one made
    /// with `snapshot_at` knows only its own. A version that was never
    /// committed has no view. The tree is dirty from a write to the next
    /// commit or rollback, and a remove of a missing key is not a write.
    #[test]
    fn a_view_of_a_version_shows_that_version(
        ops in proptest::collection::vec(op(), 0..40),
        probe in key(),
    ) {
        let backend: Arc<dyn KvBackend> = Arc::new(MemBackend::new());
        let disk = Tree::open(NodeDb::new(Arc::clone(&backend), Vec::new(), NodeCache::new(2))).unwrap();
        let mut trees = [Tree::new(), disk];
        let mut working = Model::new();
        let mut committed: BTreeMap<Version, (Model, Hash)> = BTreeMap::new();
        let mut dirty = false;
        for op in &ops {
            match op {
                Op::Set(key, value) => {
                    for tree in &mut trees {
                        tree.set(key.clone(), value.clone()).unwrap();
                    }
                    working.insert(key.clone(), value.clone());
                    dirty = true;
                }
                Op::Remove(key) => {
                    for tree in &mut trees {
                        tree.remove(key).unwrap();
                    }
                    dirty |= working.remove(key).is_some();
                }
                Op::Commit => {
                    let info = trees[0].save_version().unwrap();
                    prop_assert_eq!(trees[1].save_version().unwrap().root_hash, info.root_hash);
                    prop_assert_eq!(info.version, Version::try_from(committed.len()).unwrap() + 1);
                    committed.insert(info.version, (working.clone(), info.root_hash));
                    dirty = false;
                }
                Op::Rollback => {
                    for tree in &mut trees {
                        tree.rollback();
                    }
                    working = committed
                        .values()
                        .next_back()
                        .map(|(model, _)| model.clone())
                        .unwrap_or_default();
                    dirty = false;
                }
            }
            for tree in &trees {
                prop_assert_eq!(tree.is_dirty(), dirty, "{:?}", op);
            }
        }

        let versions: Vec<Version> = committed.keys().copied().collect();
        let last = versions.last().copied().unwrap_or(0);
        for tree in &trees {
            prop_assert_eq!(tree.available_versions(), versions.clone());
            for (version, (model, root)) in &committed {
                prop_assert!(tree.version_exists(*version));
                let upto: Vec<Version> = versions.iter().copied().filter(|v| v <= version).collect();
                check_view(&tree.at_version(*version).unwrap(), *version, model, *root, &upto, &probe)?;
                check_view(&tree.snapshot_at(*version).unwrap(), *version, model, *root, &[*version], &probe)?;
            }
            for missing in [0, last + 1, -1] {
                prop_assert!(!tree.version_exists(missing));
                prop_assert_eq!(tree.at_version(missing).err(), Some(Error::VersionNotFound { version: missing }));
                prop_assert_eq!(tree.snapshot_at(missing).err(), Some(Error::VersionNotFound { version: missing }));
            }
            // The views did not change the tree.
            prop_assert_eq!(&entries(tree), &working);
            prop_assert_eq!(tree.version(), last);
        }
    }
}
