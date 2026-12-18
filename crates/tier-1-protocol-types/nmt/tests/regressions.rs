//! Inputs that the `nmt` fuzz target found.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use nmt::{Error, MIN_NAMESPACE, NamespacedMerkleTree, Proof};

/// An empty proof (`start == end`) with no leaf hashes: Go's
/// `VerifyLeafHashes` returns `ErrInvalidRange` for `start >= end`. This
/// call panicked (a subtraction overflow in the root computation).
#[test]
fn verify_leaf_hashes_refuses_an_empty_range() {
    let root = NamespacedMerkleTree::new().root().unwrap();
    for ignore_max_namespace in [false, true] {
        for verify_completeness in [false, true] {
            let proof = Proof::empty(ignore_max_namespace);
            assert_eq!(
                proof.verify_leaf_hashes(MIN_NAMESPACE, &[], &root, verify_completeness),
                Err(Error::InvalidRange)
            );
        }
    }
}

/// The tree's own proofs still verify through the same call.
#[test]
fn verify_leaf_hashes_accepts_a_range_of_one_leaf() {
    let mut tree = NamespacedMerkleTree::new();
    let mut leaf = MIN_NAMESPACE.as_bytes().to_vec();
    leaf.push(7);
    tree.push(leaf.clone()).unwrap();
    let root = tree.root().unwrap();
    let proof = tree.prove_range(0, 1).unwrap();
    let hash = nmt::hash_leaf(&leaf).unwrap();
    assert_eq!(
        proof.verify_leaf_hashes(MIN_NAMESPACE, &[hash], &root, true),
        Ok(true)
    );
}
