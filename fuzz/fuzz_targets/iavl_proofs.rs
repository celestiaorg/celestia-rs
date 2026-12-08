//! IAVL proofs as the node gives them to IBC relayers and light clients
//! (`iavl::Tree::get_with_proof`, the `ics23-proofs` wrappers), checked
//! with the tree's own verifier and with the `ics23` crate, the verifier a
//! counterparty chain runs. The first byte picks the mode.
//!
//! - even: the rest builds a tree (sets and removes over a small key
//!   space, with saved versions) and asks for one key. The target takes
//!   the proof, verifies it, then changes one thing.
//! - odd: a `CommitmentProof` or a `ProofOp` from the input.
//!
//! Checked beyond "does not panic":
//! - the tree holds what a map holds;
//! - a key in the tree gets a membership proof, another key a
//!   non-membership proof; both verify with the tree's verifier, with
//!   `ics23` and as a `CommitmentOp`, and give the tree's root;
//! - the proof does not verify for another value, another key or another
//!   root, a membership proof is no non-membership proof, and a
//!   non-membership proof does not verify for a key of the tree;
//! - a proof operation survives its protobuf form;
//! - a proof from the input that verifies gives the root it verified
//!   for.
#![no_main]

use std::collections::BTreeMap;

use iavl::Tree;
use ics23_proofs::{CommitmentOp, CommitmentProof, ProofOp, ProofSpec};
use libfuzzer_sys::fuzz_target;
use prost::Message as _;

fn key(k: u8) -> Vec<u8> {
    let mut key = vec![b'k', k % 24];
    key.extend(std::iter::repeat_n(k, usize::from(k >> 6)));
    key
}

fn generated(data: &[u8]) {
    let [ask, change, pick, script @ ..] = data else {
        return;
    };
    let mut tree = Tree::new();
    let mut model: BTreeMap<Vec<u8>, Vec<u8>> = BTreeMap::new();
    for (i, op) in script.chunks_exact(3).take(64).enumerate() {
        let [kind, k, v] = [op[0], op[1], op[2]];
        if kind % 4 == 3 {
            let removed = tree.remove(&key(k)).expect("remove");
            assert_eq!(removed, model.remove(&key(k)));
        } else {
            let value = vec![v; 1 + usize::from(kind >> 4)];
            let old = tree.set(key(k), value.clone()).expect("set");
            assert_eq!(old, model.insert(key(k), value));
        }
        if i % 8 == 7 {
            tree.save_version().expect("save version");
        }
    }
    tree.save_version().expect("save version");
    assert_eq!(tree.len(), model.len());
    let root = tree.root_hash();
    let asked = key(*ask);
    assert_eq!(tree.get(&asked).expect("get"), model.get(&asked).cloned());

    let Some(proof) = tree.get_with_proof(&asked).expect("proof") else {
        assert!(model.is_empty(), "no proof from a tree with keys");
        return;
    };
    let wrapped = CommitmentProof::from_iavl_proof(&proof).expect("an ICS-23 proof");
    let op = CommitmentOp::from_iavl_proof(&proof).expect("a proof operation");
    assert_eq!(wrapped.calculate_root(ProofSpec::Iavl).expect("root"), root);
    // The protobuf form of the operation.
    let wire = op.to_proof_op().encode_to_vec();
    let again = CommitmentOp::from_proof_op(ProofOp::decode(wire.as_slice()).expect("decode"))
        .expect("a proof operation");
    assert_eq!(again.to_proof_op(), op.to_proof_op());

    let mut other_root = root;
    other_root[usize::from(*pick) % 32] ^= 1 << (pick % 8);
    let other_key = key(pick.wrapping_add(1 + ask % 23));
    if let Some(value) = model.get(&asked) {
        assert!(proof.is_membership());
        Tree::verify_membership(root, &proof, &asked, value).expect("the tree's verifier");
        wrapped
            .verify_membership(ProofSpec::Iavl, root, &asked, value)
            .expect("the ics23 verifier");
        assert_eq!(again.run(&[value.as_slice()]), Ok(vec![root]));

        let mut other_value = value.clone();
        other_value.push(*pick);
        let (tree_says, ics23_says) = match change % 4 {
            0 => (
                Tree::verify_membership(root, &proof, &asked, &other_value).is_ok(),
                wrapped
                    .verify_membership(ProofSpec::Iavl, root, &asked, &other_value)
                    .is_ok(),
            ),
            1 if other_key != asked => (
                Tree::verify_membership(root, &proof, &other_key, value).is_ok(),
                wrapped
                    .verify_membership(ProofSpec::Iavl, root, &other_key, value)
                    .is_ok(),
            ),
            2 => (
                Tree::verify_membership(other_root, &proof, &asked, value).is_ok(),
                wrapped
                    .verify_membership(ProofSpec::Iavl, other_root, &asked, value)
                    .is_ok(),
            ),
            3 => (
                Tree::verify_non_membership(root, &proof, &asked).is_ok(),
                wrapped
                    .verify_non_membership(ProofSpec::Iavl, root, &asked)
                    .is_ok()
                    || again.run(&[]).is_ok(),
            ),
            _ => return,
        };
        assert!(
            !tree_says,
            "the tree verified a changed claim ({})",
            change % 4
        );
        assert!(
            !ics23_says,
            "ics23 verified a changed claim ({})",
            change % 4
        );
    } else {
        assert!(!proof.is_membership());
        Tree::verify_non_membership(root, &proof, &asked).expect("the tree's verifier");
        wrapped
            .verify_non_membership(ProofSpec::Iavl, root, &asked)
            .expect("the ics23 verifier");
        assert_eq!(again.run(&[]), Ok(vec![root]));

        let present = model.keys().nth(usize::from(*pick) % model.len().max(1));
        let (tree_says, ics23_says) = match (change % 3, present) {
            (0, _) => (
                Tree::verify_membership(root, &proof, &asked, &[*pick]).is_ok(),
                wrapped
                    .verify_membership(ProofSpec::Iavl, root, &asked, &[*pick])
                    .is_ok()
                    || again.run(&[&[*pick]]).is_ok(),
            ),
            // "Not in the tree", for a key that is in the tree.
            (1, Some(present)) => (
                Tree::verify_non_membership(root, &proof, present).is_ok(),
                wrapped
                    .verify_non_membership(ProofSpec::Iavl, root, present)
                    .is_ok(),
            ),
            (2, _) => (
                Tree::verify_non_membership(other_root, &proof, &asked).is_ok(),
                wrapped
                    .verify_non_membership(ProofSpec::Iavl, other_root, &asked)
                    .is_ok(),
            ),
            _ => return,
        };
        assert!(
            !tree_says,
            "the tree verified a changed claim ({})",
            change % 3
        );
        assert!(
            !ics23_says,
            "ics23 verified a changed claim ({})",
            change % 3
        );
    }
}

fn raw(data: &[u8]) {
    let [flags, key_len, value_len, rest @ ..] = data else {
        return;
    };
    let spec = [ProofSpec::Iavl, ProofSpec::Tendermint, ProofSpec::Smt][usize::from(flags % 3)];
    let (key, rest) = rest.split_at(usize::from(*key_len).min(rest.len()));
    let (value, rest) = rest.split_at(usize::from(*value_len).min(rest.len()));
    if flags & 0x80 == 0 {
        let Ok(proof) = CommitmentProof::from_proto_bytes(rest.to_vec()) else {
            return;
        };
        assert_eq!(proof.as_proto_bytes(), rest);
        let _ = (proof.kind(), proof.key(), proof.value());
        let Ok(root) = proof.calculate_root(spec) else {
            return;
        };
        let mut other_root = root;
        other_root[0] ^= 1;
        if proof.verify_membership(spec, root, key, value).is_ok() {
            assert!(
                proof
                    .verify_membership(spec, other_root, key, value)
                    .is_err()
            );
        }
        if proof.verify_non_membership(spec, root, key).is_ok() {
            assert!(proof.verify_non_membership(spec, other_root, key).is_err());
            assert!(
                proof.verify_membership(spec, root, key, value).is_err(),
                "a key is in the tree and not in the tree"
            );
        }
    } else if let Ok(op) = ProofOp::decode(rest)
        && let Ok(op) = CommitmentOp::from_proof_op(op)
    {
        let _ = (op.field_type(), op.key(), op.spec());
        let root = op.proof().calculate_root(op.spec());
        for args in [&[][..], &[value][..], &[key, value][..]] {
            if let Ok(roots) = op.run(args) {
                assert_eq!(Ok(roots[0]), root);
            }
        }
        let wire = op.to_proof_op();
        let again = CommitmentOp::from_proof_op(wire.clone()).expect("the same operation");
        assert_eq!(again.to_proof_op(), wire);
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((mode, rest)) = data.split_first() else {
        return;
    };
    if mode & 1 == 0 {
        generated(rest);
    } else {
        raw(rest);
    }
});
