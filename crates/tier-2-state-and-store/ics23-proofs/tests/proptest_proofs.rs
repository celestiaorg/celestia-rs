//! Property tests for ICS-23 proofs of IAVL trees.
//!
//! The proofs come from the local `iavl` crate and are verified by the
//! `ics23` crate, which shares no code with it. A `BTreeMap` model says
//! which keys exist and which keys share a gap.

#![allow(
    clippy::expect_used,
    clippy::panic,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap or panic is a test failure"
)]

use std::collections::BTreeMap;

use iavl::Tree;
use ics23_proofs::{
    CommitmentOp, CommitmentProof, CommitmentProofKind, Error, Hash, PROOF_OP_IAVL_COMMITMENT,
    ProofOp, ProofOps, ProofSpec,
};
use proptest::prelude::*;
use prost::Message;

type Model = BTreeMap<Vec<u8>, Vec<u8>>;
/// The keys to remove and the pairs to set in one version.
type Changes = (Vec<Vec<u8>>, Vec<(Vec<u8>, Vec<u8>)>);

/// Keys from a small space, so that removes hit and probes fall both on
/// keys and in gaps.
fn key() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(0u8..6, 1..=3)
}

/// ICS-23 has no proof for an empty value, so values are not empty.
fn value() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 1..6)
}

/// One version: removes, then sets.
fn version() -> impl Strategy<Value = Changes> {
    (
        proptest::collection::vec(key(), 0..4),
        proptest::collection::vec((key(), value()), 0..12),
    )
}

/// A committed tree with at least one key, its model and its root.
fn tree() -> impl Strategy<Value = (Tree, Model, Hash)> {
    (proptest::collection::vec(version(), 1..4), (key(), value())).prop_map(
        |(versions, (last_key, last_value))| {
            let mut tree = Tree::new();
            let mut model = Model::new();
            let mut root = [0u8; 32];
            let count = versions.len();
            for (i, (removes, sets)) in versions.into_iter().enumerate() {
                for k in removes {
                    tree.remove(&k).expect("remove");
                    model.remove(&k);
                }
                for (k, v) in sets {
                    tree.set(k.clone(), v.clone()).expect("set");
                    model.insert(k, v);
                }
                if i + 1 == count {
                    tree.set(last_key.clone(), last_value.clone()).expect("set");
                    model.insert(last_key.clone(), last_value.clone());
                }
                root = tree.save_version().expect("commit").root_hash;
            }
            (tree, model, root)
        },
    )
}

fn iavl_proof(tree: &Tree, key: &[u8]) -> iavl::Proof {
    tree.get_with_proof(key)
        .expect("proof")
        .expect("a tree with keys proves every key")
}

fn proof(tree: &Tree, key: &[u8]) -> CommitmentProof {
    CommitmentProof::from_iavl_proof(&iavl_proof(tree, key)).expect("wrap proof")
}

/// The keys next to `key` in the model: the gap `key` is in.
fn neighbors<'a>(model: &'a Model, key: &[u8]) -> (Option<&'a Vec<u8>>, Option<&'a Vec<u8>>) {
    (
        model.range(..key.to_vec()).next_back().map(|(k, _)| k),
        model.range(key.to_vec()..).next().map(|(k, _)| k),
    )
}

fn flip(mut root: Hash) -> Hash {
    root[0] ^= 1;
    root
}

fn raw(proof: &CommitmentProof) -> ics23::CommitmentProof {
    ics23::CommitmentProof::decode(proof.as_proto_bytes()).expect("decode raw proof")
}

fn wrap(raw: &ics23::CommitmentProof) -> CommitmentProof {
    CommitmentProof::from_proto_bytes(raw.encode_to_vec()).expect("wrap raw proof")
}

fn batch_of(proofs: &[CommitmentProof]) -> ics23::CommitmentProof {
    let entries = proofs
        .iter()
        .map(|proof| {
            let proof = match raw(proof).proof.expect("proof variant") {
                ics23::commitment_proof::Proof::Exist(p) => ics23::batch_entry::Proof::Exist(p),
                ics23::commitment_proof::Proof::Nonexist(p) => {
                    ics23::batch_entry::Proof::Nonexist(p)
                }
                _ => panic!("unexpected proof kind"),
            };
            ics23::BatchEntry { proof: Some(proof) }
        })
        .collect();
    ics23::CommitmentProof {
        proof: Some(ics23::commitment_proof::Proof::Batch(ics23::BatchProof {
            entries,
        })),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(64))]

    /// Every key of the tree has an existence proof and every other key a
    /// non-existence proof. The `ics23` verifier accepts each one against
    /// the tree's root, calculates that root from the proof alone, and the
    /// commitment op runs to that root.
    #[test]
    fn iavl_proofs_verify_under_ics23(
        (tree, model, root) in tree(),
        probes in proptest::collection::vec(key(), 1..6),
    ) {
        for k in model.keys().chain(&probes) {
            let iavl_proof = iavl_proof(&tree, k);
            let proof = CommitmentProof::from_iavl_proof(&iavl_proof).unwrap();
            let op = CommitmentOp::from_iavl_proof(&iavl_proof).unwrap();
            prop_assert_eq!(proof.key(), k.as_slice());
            prop_assert_eq!(proof.calculate_root(ProofSpec::Iavl), Ok(root));
            prop_assert_eq!(op.key(), k.as_slice());
            prop_assert_eq!(op.spec(), ProofSpec::Iavl);
            prop_assert_eq!(op.field_type(), PROOF_OP_IAVL_COMMITMENT);

            if let Some(v) = model.get(k) {
                prop_assert_eq!(proof.kind(), CommitmentProofKind::Existence);
                prop_assert_eq!(proof.value(), Some(v.as_slice()));
                prop_assert_eq!(proof.verify_membership(ProofSpec::Iavl, root, k, v), Ok(()));
                prop_assert_eq!(op.run(&[v]), Ok(vec![root]));
                prop_assert!(op.run(&[]).is_err());
            } else {
                prop_assert_eq!(proof.kind(), CommitmentProofKind::NonExistence);
                prop_assert_eq!(proof.value(), None);
                prop_assert_eq!(proof.verify_non_membership(ProofSpec::Iavl, root, k), Ok(()));
                prop_assert_eq!(op.run(&[]), Ok(vec![root]));
                prop_assert!(op.run(&[b"value"]).is_err());
            }
            prop_assert!(op.run(&[b"one", b"two"]).is_err());
        }
    }

    /// An existence proof verifies for exactly its key, its value and its
    /// root, and never as a non-existence proof. The `ics23` verifier and
    /// the `iavl` verifier give the same answer for every combination.
    #[test]
    fn existence_proofs_are_sound(
        (tree, model, root) in tree(),
        pick in any::<prop::sample::Index>(),
        other_key in key(),
        other_value in value(),
    ) {
        let (k, v) = model.iter().nth(pick.index(model.len())).unwrap();
        let iavl_proof = iavl_proof(&tree, k);
        let proof = CommitmentProof::from_iavl_proof(&iavl_proof).unwrap();

        for key in [k, &other_key] {
            for value in [v, &other_value] {
                for root_candidate in [root, flip(root)] {
                    let expected = key == k && value == v && root_candidate == root;
                    let ics23 = proof.verify_membership(ProofSpec::Iavl, root_candidate, key, value);
                    let iavl = Tree::verify_membership(root_candidate, &iavl_proof, key, value);
                    prop_assert_eq!(ics23.is_ok(), expected);
                    prop_assert_eq!(iavl.is_ok(), expected);
                }
            }
            prop_assert!(proof.verify_non_membership(ProofSpec::Iavl, root, key).is_err());
        }
        // A spec with another leaf format rejects the proof. (The simple
        // Merkle spec has the IAVL leaf format, so it accepts the proof of
        // a one-leaf tree.)
        prop_assert!(proof.verify_membership(ProofSpec::Smt, root, k, v).is_err());
    }

    /// A non-existence proof verifies for exactly the keys in the same gap
    /// between two neighbouring keys of the tree, against its root only,
    /// and never as an existence proof.
    #[test]
    fn non_existence_proofs_are_sound(
        (tree, model, root) in tree(),
        absent in key(),
        others in proptest::collection::vec(key(), 1..8),
    ) {
        // Make the key absent: no key of the model is longer than three.
        let mut absent = absent;
        while model.contains_key(&absent) {
            absent.push(0);
        }
        let proof = proof(&tree, &absent);
        prop_assert_eq!(proof.verify_non_membership(ProofSpec::Iavl, root, &absent), Ok(()));
        prop_assert!(proof.verify_non_membership(ProofSpec::Iavl, flip(root), &absent).is_err());
        prop_assert!(proof.verify_membership(ProofSpec::Iavl, root, &absent, b"v").is_err());

        let gap = neighbors(&model, &absent);
        for other in model.keys().take(3).chain(&others) {
            let same_gap = !model.contains_key(other) && neighbors(&model, other) == gap;
            prop_assert_eq!(
                proof.verify_non_membership(ProofSpec::Iavl, root, other).is_ok(),
                same_gap,
                "key {:?} with a proof for {:?}", other, &absent
            );
        }

        // The neighbours are bound to the root: a changed, dropped or
        // swapped neighbour is rejected.
        let ics23::commitment_proof::Proof::Nonexist(original) = raw(&proof).proof.unwrap() else {
            panic!("expected a non-existence proof");
        };
        let rejected = |changed: ics23::NonExistenceProof| {
            let changed = wrap(&ics23::CommitmentProof {
                proof: Some(ics23::commitment_proof::Proof::Nonexist(changed)),
            });
            changed.verify_non_membership(ProofSpec::Iavl, root, &absent).is_err()
        };
        prop_assert_eq!(original.left.as_ref().map(|p| &p.key), gap.0);
        prop_assert_eq!(original.right.as_ref().map(|p| &p.key), gap.1);
        for side in [true, false] {
            let pick = |p: &mut ics23::NonExistenceProof| if side { p.left.take() } else { p.right.take() };
            let put = |p: &mut ics23::NonExistenceProof, e| if side { p.left = Some(e) } else { p.right = Some(e) };
            let mut dropped = original.clone();
            let Some(neighbor) = pick(&mut dropped) else { continue };
            if original.left.is_some() && original.right.is_some() {
                // Without one neighbour the proof claims the end of the tree.
                prop_assert!(rejected(dropped.clone()));
            }
            let mut value_changed = neighbor.clone();
            value_changed.value.push(0);
            let mut changed = dropped.clone();
            put(&mut changed, value_changed);
            if original.left.is_some() && original.right.is_some() {
                // The two neighbours no longer give the same root.
                let wrapped = wrap(&ics23::CommitmentProof {
                    proof: Some(ics23::commitment_proof::Proof::Nonexist(changed.clone())),
                });
                prop_assert_eq!(
                    wrapped.calculate_root(ProofSpec::Iavl),
                    Err(Error::InvalidProof("non-existence neighbor roots mismatch"))
                );
            }
            prop_assert!(rejected(changed));

            let mut key_changed = neighbor.clone();
            key_changed.key.push(0);
            let mut changed = dropped.clone();
            put(&mut changed, key_changed);
            prop_assert!(rejected(changed));
        }
        if original.left.is_some() && original.right.is_some() {
            let mut swapped = original.clone();
            core::mem::swap(&mut swapped.left, &mut swapped.right);
            prop_assert!(rejected(swapped));
        }
    }

    /// No single changed bit of an encoded existence proof gives a proof
    /// that still verifies: it does not decode, or it does not verify.
    #[test]
    fn a_changed_bit_breaks_an_existence_proof(
        (tree, model, root) in tree(),
        pick in any::<prop::sample::Index>(),
        byte in any::<prop::sample::Index>(),
        bit in 0u8..8,
    ) {
        let (k, v) = model.iter().nth(pick.index(model.len())).unwrap();
        let proof = proof(&tree, k);
        let mut bytes = proof.as_proto_bytes().to_vec();
        let at = byte.index(bytes.len());
        bytes[at] ^= 1 << bit;
        if let Ok(changed) = CommitmentProof::from_proto_bytes(bytes) {
            prop_assert!(
                changed.verify_membership(ProofSpec::Iavl, root, k, v).is_err(),
                "bit {bit} of byte {at} does not matter"
            );
        }
    }

    /// ICS-23 cannot prove a key with an empty value (a leaf op needs a
    /// value, as in Go), although the IAVL verifier accepts the proof. A
    /// non-existence proof that has such a key as a neighbour fails too.
    #[test]
    fn empty_values_have_no_ics23_proof((tree, model, _) in tree(), k in key()) {
        let mut tree = tree;
        let mut model = model;
        tree.set(k.clone(), Vec::new()).unwrap();
        model.insert(k.clone(), Vec::new());
        let root = tree.save_version().unwrap().root_hash;

        let iavl_proof = iavl_proof(&tree, &k);
        prop_assert_eq!(Tree::verify_membership(root, &iavl_proof, &k, b""), Ok(()));
        let proof = CommitmentProof::from_iavl_proof(&iavl_proof).unwrap();
        prop_assert_eq!(proof.kind(), CommitmentProofKind::Existence);
        prop_assert!(proof.verify_membership(ProofSpec::Iavl, root, &k, b"").is_err());
        prop_assert!(proof.calculate_root(ProofSpec::Iavl).is_err());

        // The key right after `k` is absent when the model has no such key.
        let mut next = k.clone();
        next.push(0);
        if !model.contains_key(&next) {
            let proof = self::proof(&tree, &next);
            prop_assert!(proof.verify_non_membership(ProofSpec::Iavl, root, &next).is_err());
        }
    }

    /// A batch of proofs of one tree, plain or compressed, calculates the
    /// tree's root and verifies each of its keys. A batch that mixes two
    /// roots has no root.
    #[test]
    fn batch_proofs_verify_each_entry(
        (tree, model, root) in tree(),
        probes in proptest::collection::vec(key(), 1..4),
        (other_tree, other_model, other_root) in tree(),
    ) {
        let keys: Vec<&Vec<u8>> = model.keys().take(4).chain(&probes).collect();
        let proofs: Vec<CommitmentProof> = keys.iter().map(|k| proof(&tree, k)).collect();
        let batch_raw = batch_of(&proofs);
        let compressed_raw = ics23::compress(&batch_raw).expect("compress");
        prop_assert_eq!(&ics23::decompress(&compressed_raw).expect("decompress"), &batch_raw);

        for (batch, kind) in [
            (wrap(&batch_raw), CommitmentProofKind::Batch),
            (wrap(&compressed_raw), CommitmentProofKind::Compressed),
        ] {
            prop_assert_eq!(batch.kind(), kind);
            prop_assert_eq!(batch.calculate_root(ProofSpec::Iavl), Ok(root));
            for k in &keys {
                if let Some(v) = model.get(*k) {
                    prop_assert_eq!(batch.verify_membership(ProofSpec::Iavl, root, k, v), Ok(()));
                    prop_assert!(batch.verify_non_membership(ProofSpec::Iavl, root, k).is_err());
                    prop_assert!(batch.verify_membership(ProofSpec::Iavl, flip(root), k, v).is_err());
                } else {
                    prop_assert_eq!(batch.verify_non_membership(ProofSpec::Iavl, root, k), Ok(()));
                    prop_assert!(batch.verify_membership(ProofSpec::Iavl, root, k, b"v").is_err());
                    prop_assert!(batch.verify_non_membership(ProofSpec::Iavl, flip(root), k).is_err());
                }
            }
        }

        if other_root != root {
            let mut mixed = proofs;
            mixed.push(proof(&other_tree, other_model.keys().next().unwrap()));
            prop_assert_eq!(
                wrap(&batch_of(&mixed)).calculate_root(ProofSpec::Iavl),
                Err(Error::InvalidProof("batch proof roots mismatch"))
            );
        }
    }

    /// A commitment op round-trips through its `ProofOp`, and `ProofOps`
    /// has the wire format of CometBFT's `tendermint.crypto.ProofOps`.
    #[test]
    fn proof_ops_round_trip_and_match_cometbft(
        (tree, model, root) in tree(),
        probe in key(),
        extra in proptest::collection::vec(
            ("[a-z:0-9]{0,12}", proptest::collection::vec(any::<u8>(), 0..8), proptest::collection::vec(any::<u8>(), 0..24)),
            0..3,
        ),
    ) {
        let mut ops = Vec::new();
        for k in model.keys().take(2).chain([&probe]) {
            let op = CommitmentOp::from_iavl_proof(&iavl_proof(&tree, k)).unwrap();
            let proof_op = op.to_proof_op();
            let decoded = CommitmentOp::from_proof_op(proof_op.clone()).unwrap();
            prop_assert_eq!(decoded.to_proof_op(), proof_op.clone());
            prop_assert_eq!(decoded.key(), k.as_slice());
            prop_assert_eq!(decoded.proof().as_proto_bytes(), op.proof().as_proto_bytes());
            prop_assert_eq!(decoded.proof().calculate_root(decoded.spec()), Ok(root));
            ops.push(proof_op);
        }
        for (field_type, key, data) in extra {
            ops.push(ProofOp { field_type, key, data });
        }

        let ours = ProofOps { ops };
        let bytes = ours.encode_to_vec();
        let theirs = celestia_core_proto::tendermint::crypto::ProofOps::decode(bytes.as_slice()).unwrap();
        prop_assert_eq!(theirs.ops.len(), ours.ops.len());
        for (a, b) in ours.ops.iter().zip(&theirs.ops) {
            prop_assert_eq!(&a.field_type, &b.r#type);
            prop_assert_eq!(&a.key, &b.key);
            prop_assert_eq!(&a.data, &b.data);
        }
        prop_assert_eq!(theirs.encode_to_vec(), bytes.clone());
        prop_assert_eq!(ProofOps::decode(bytes.as_slice()).unwrap(), ours);
    }
}
