//! Property tests for the merkle crate.
//!
//! Roots and proof shapes are compared with a bottom-up reference written
//! here from RFC 6962 (the crate recurses top-down on a split point).

#![expect(
    clippy::expect_used,
    reason = "test code: a failed expect is a test failure"
)]

use std::collections::BTreeSet;

use merkle::{
    Error, Hash, MAX_AUNTS, Proof, empty_hash, inner_hash, leaf_hash, proofs_from_byte_slices,
    root_from_byte_slices,
};
use proptest::prelude::*;

fn items(min: usize, max: usize) -> impl Strategy<Value = Vec<Vec<u8>>> {
    proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..24), min..max)
}

fn sha256_with_prefix(prefix: u8, parts: &[&[u8]]) -> Hash {
    let mut preimage = vec![prefix];
    for part in parts {
        preimage.extend_from_slice(part);
    }
    hash::sha256(&preimage)
}

/// The RFC 6962 root, built bottom-up with a stack of perfect subtrees.
fn reference_root(items: &[Vec<u8>]) -> Hash {
    let mut stack: Vec<(Hash, usize)> = Vec::new();
    for item in items {
        stack.push((sha256_with_prefix(0, &[item]), 1));
        while stack.len() >= 2 && stack[stack.len() - 1].1 == stack[stack.len() - 2].1 {
            let (right, size) = stack.pop().expect("right");
            let (left, _) = stack.pop().expect("left");
            stack.push((sha256_with_prefix(1, &[&left, &right]), size * 2));
        }
    }
    let Some((mut root, _)) = stack.pop() else {
        return hash::sha256(&[]);
    };
    while let Some((left, _)) = stack.pop() {
        root = sha256_with_prefix(1, &[&left, &root]);
    }
    root
}

/// The number of aunts of leaf `index` in a tree of `total` leaves: the
/// depth of the leaf. The left subtree of a tree holds the largest power of
/// two that is smaller than its size.
fn reference_depth(mut index: u64, mut total: u64) -> usize {
    let mut depth = 0;
    while total > 1 {
        // The largest power of two below `total`.
        let mut left = 1u64;
        while left <= (total - 1) / 2 {
            left *= 2;
        }
        if index < left {
            total = left;
        } else {
            index -= left;
            total -= left;
        }
        depth += 1;
    }
    depth
}

fn flip(mut hash: Hash) -> Hash {
    hash[31] ^= 0x80;
    hash
}

proptest! {
    #[test]
    fn generated_proofs_verify(items in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..128), 0..64)) {
        let (root, proofs) = proofs_from_byte_slices(&items);
        prop_assert_eq!(root, root_from_byte_slices(&items));
        prop_assert_eq!(proofs.len(), items.len());

        for (index, proof) in proofs.iter().enumerate() {
            prop_assert_eq!(usize::try_from(proof.index).expect("index fits usize"), index);
            prop_assert!(proof.verify(&root, &items[index]).is_ok());
        }
    }

    /// The root is the RFC 6962 root: leaves hashed with prefix 0, inner
    /// nodes with prefix 1, the empty tree as the hash of nothing.
    #[test]
    fn root_matches_reference(items in items(0, 70)) {
        prop_assert_eq!(root_from_byte_slices(&items), reference_root(&items));
        prop_assert_eq!(proofs_from_byte_slices(&items).0, reference_root(&items));
        if let [left, right] = items.as_slice() {
            prop_assert_eq!(
                reference_root(&items),
                inner_hash(&leaf_hash(left), &leaf_hash(right))
            );
        }
        if items.is_empty() {
            prop_assert_eq!(reference_root(&items), empty_hash());
        }
    }

    /// Each generated proof has the leaf's hash, the tree size, and one
    /// aunt per level between the leaf and the root. The proof alone gives
    /// the root.
    #[test]
    fn proof_shape_matches_reference(items in items(1, 70)) {
        let (root, proofs) = proofs_from_byte_slices(&items);
        let total = u64::try_from(items.len()).expect("fits");
        for (index, proof) in proofs.iter().enumerate() {
            prop_assert_eq!(proof.total, total);
            prop_assert_eq!(proof.leaf_hash, leaf_hash(&items[index]));
            prop_assert_eq!(proof.aunts.len(), reference_depth(proof.index, total));
            prop_assert_eq!(proof.compute_root_hash(), Ok(root));
            prop_assert_eq!(proof.validate_basic(), Ok(()));
            prop_assert_eq!(
                &Proof::new(proof.total, proof.index, proof.leaf_hash, proof.aunts.clone()),
                &Ok(proof.clone())
            );
        }
    }

    /// A proof verifies for nothing but its leaf at its index under its
    /// root: a changed leaf, root, aunt, aunt count or (for distinct
    /// leaves) index is rejected.
    #[test]
    fn proofs_are_sound(
        items in items(1, 70),
        pick in any::<prop::sample::Index>(),
        other in any::<prop::sample::Index>(),
        junk in any::<[u8; 32]>(),
    ) {
        let (root, proofs) = proofs_from_byte_slices(&items);
        let index = pick.index(items.len());
        let proof = &proofs[index];
        let leaf = &items[index];
        prop_assert_eq!(proof.verify(&root, leaf), Ok(()));

        let mut other_leaf = leaf.clone();
        other_leaf.push(0);
        prop_assert_eq!(proof.verify(&root, &other_leaf), Err(Error::LeafHashMismatch));
        prop_assert_eq!(proof.verify(&flip(root), leaf), Err(Error::RootMismatch));

        // The leaf hash in the proof is bound to the leaf and to the root.
        let mut changed = proof.clone();
        changed.leaf_hash = flip(changed.leaf_hash);
        prop_assert_eq!(changed.verify(&root, leaf), Err(Error::LeafHashMismatch));
        prop_assert_ne!(changed.compute_root_hash(), Ok(root));

        for i in 0..proof.aunts.len() {
            let mut changed = proof.clone();
            changed.aunts[i] = flip(changed.aunts[i]);
            prop_assert_eq!(changed.verify(&root, leaf), Err(Error::RootMismatch));
        }

        let mut longer = proof.clone();
        longer.aunts.push(junk);
        prop_assert!(longer.verify(&root, leaf).is_err());
        let mut longer = proof.clone();
        longer.aunts.insert(0, junk);
        prop_assert!(longer.verify(&root, leaf).is_err());
        if !proof.aunts.is_empty() {
            let mut shorter = proof.clone();
            shorter.aunts.pop();
            prop_assert!(shorter.verify(&root, leaf).is_err());
            let mut shorter = proof.clone();
            shorter.aunts.remove(0);
            prop_assert!(shorter.verify(&root, leaf).is_err());
        }

        // Equal leaves can stand in for each other, so only distinct leaves
        // pin the index.
        let distinct = items.iter().collect::<BTreeSet<_>>().len() == items.len();
        let other = other.index(items.len());
        if distinct && other != index {
            let mut moved = proof.clone();
            moved.index = u64::try_from(other).expect("fits");
            prop_assert!(moved.verify(&root, leaf).is_err());
            // The proof of one leaf does not verify another leaf.
            prop_assert_eq!(proofs[other].verify(&root, leaf), Err(Error::LeafHashMismatch));
        }
    }

    /// For any tree size up to `u64::MAX`, `validate_basic` accepts exactly
    /// a positive total, an index below it and at most `MAX_AUNTS` aunts.
    /// The root is then computable exactly when the aunt count is the depth
    /// of the leaf.
    #[test]
    fn proof_validation_matches_reference(
        (total, index) in prop_oneof![0u64..70, any::<u64>()].prop_flat_map(|total| {
            // Around the bound `index < total`, and anywhere.
            let index = prop_oneof![
                Just(total),
                Just(total.saturating_sub(1)),
                0u64..70,
                any::<u64>(),
            ];
            (Just(total), index)
        }),
        exact in any::<bool>(),
        aunt_count in prop_oneof![0usize..8, MAX_AUNTS - 1..MAX_AUNTS + 3],
        leaf in any::<[u8; 32]>(),
    ) {
        let depth = if total > 0 && index < total { reference_depth(index, total) } else { 0 };
        let aunt_count = if exact { depth } else { aunt_count };
        let aunts = vec![leaf; aunt_count];
        let result = Proof::new(total, index, leaf, aunts.clone());
        let expected = if total == 0 {
            Err(Error::InvalidTotal)
        } else if index >= total {
            Err(Error::InvalidIndex)
        } else if aunt_count > MAX_AUNTS {
            Err(Error::TooManyAunts { max: MAX_AUNTS, actual: aunt_count })
        } else {
            Ok(())
        };
        prop_assert_eq!(result.as_ref().map(|_| ()).map_err(Clone::clone), expected.clone());

        // The fields are public, so a proof can skip `Proof::new`.
        let unchecked = Proof { total, index, leaf_hash: leaf, aunts };
        prop_assert_eq!(unchecked.validate_basic(), expected.clone());
        match unchecked.compute_root_hash() {
            Ok(_) => {
                prop_assert_eq!(expected, Ok(()));
                prop_assert_eq!(aunt_count, depth);
            }
            Err(Error::UnexpectedAuntCount) => {
                prop_assert_eq!(expected, Ok(()));
                prop_assert_ne!(aunt_count, depth);
            }
            Err(err) => prop_assert_eq!(Err(err), expected),
        }
    }
}
