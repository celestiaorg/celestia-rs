//! The namespaced Merkle tree crate (`nmt`): tree construction, namespace
//! and range proofs, proof verification, subroot paths. The first byte
//! picks the mode.
//!
//! - 0 mod 3: the rest describes a tree (up to 32 leaves in namespace
//!   order) and a namespace to ask for. The target proves the namespace,
//!   verifies the proof, then changes one thing.
//! - 1 mod 3: a proof, a namespace, leaves and a root from the input.
//! - 2 mod 3: numbers for `subroot_paths`.
//!
//! Checked beyond "does not panic":
//! - the proof the tree gives for a namespace verifies with the leaves of
//!   that namespace, and its kind is right: inclusion when there are
//!   leaves, empty outside the root's range, absence inside it;
//! - it does not verify with a leaf left out, a changed leaf, a changed
//!   proof node, another root, or (for an absence or empty proof) for a
//!   namespace that has leaves;
//! - a range proof inside one namespace verifies;
//! - the subtree root of the whole tree is the root.
#![no_main]

use libfuzzer_sys::fuzz_target;
use nmt::{
    NAMESPACE_SIZE, NODE_SIZE, Namespace, NamespacedHash, NamespacedMerkleTree, Proof, ProofKind,
    TreeOptions, hash_leaf, subroot_paths,
};

fn namespace(tag: u8) -> Namespace {
    let mut bytes = [0u8; NAMESPACE_SIZE];
    // 255 is the maximum namespace, which parity shares use.
    if tag == 255 {
        bytes = [0xff; NAMESPACE_SIZE];
    } else {
        bytes[NAMESPACE_SIZE - 1] = tag;
    }
    Namespace::new(bytes)
}

fn generated(data: &[u8]) {
    let [options, count, ask, change, pick, rest @ ..] = data else {
        return;
    };
    let mut tags: Vec<u8> = rest
        .iter()
        .take(usize::from(count % 33))
        .map(|t| if options & 2 == 0 { t / 8 * 8 } else { *t })
        .collect();
    tags.sort_unstable();
    let mut tree = NamespacedMerkleTree::with_options(TreeOptions {
        ignore_max_namespace: options & 1 == 1,
    });
    for (i, tag) in tags.iter().enumerate() {
        let mut leaf = namespace(*tag).as_bytes().to_vec();
        leaf.extend_from_slice(&[i as u8, *tag, 0x5a]);
        tree.push(leaf).expect("leaves in namespace order");
    }
    let root = tree.root().expect("root");
    assert_eq!(tree.len(), tags.len());
    if tree.len().is_power_of_two() {
        assert_eq!(tree.subtree_root(0, tree.len()).expect("subtree"), root);
    }

    // A namespace of the tree, or any other one.
    let asked = if options & 4 == 0 && !tags.is_empty() {
        namespace(tags[usize::from(*ask) % tags.len()])
    } else {
        namespace(*ask)
    };
    // With `ignore_max_namespace`, the root's range leaves out the
    // maximum namespace (parity shares): the tree gives an empty proof
    // for it, as the Go library does.
    let outside = tags.is_empty() || asked < root.min_namespace || root.max_namespace < asked;
    let leaves = if outside { Vec::new() } else { tree.get(asked) };
    let proof = tree.prove_namespace(asked).expect("proof");
    let kind = if outside {
        ProofKind::Empty
    } else if leaves.is_empty() {
        ProofKind::Absence
    } else {
        ProofKind::Inclusion
    };
    assert_eq!(proof.kind(), kind);
    assert_eq!(
        proof.verify_namespace(asked, &leaves, &root),
        Ok(true),
        "the tree's own proof does not verify"
    );
    if kind == ProofKind::Inclusion {
        assert_eq!(proof.end - proof.start, leaves.len());
        let range = tree
            .prove_range(proof.start, proof.end)
            .expect("range proof");
        let hashes: Vec<NamespacedHash> = leaves
            .iter()
            .map(|leaf| hash_leaf(leaf).expect("leaf hash"))
            .collect();
        assert_eq!(
            range.verify_leaf_hashes(asked, &hashes, &root, false),
            Ok(true)
        );
    }

    // One change. The result must not be "verified".
    let mut wrong_proof = proof.clone();
    let mut wrong_leaves = leaves.clone();
    let mut wrong_root = root;
    let mut wrong_asked = asked;
    match change % 6 {
        0 if !leaves.is_empty() => {
            wrong_leaves.remove(usize::from(*pick) % leaves.len());
        }
        1 if !leaves.is_empty() => {
            let leaf = &mut wrong_leaves[usize::from(*pick) % leaves.len()];
            let last = leaf.len() - 1;
            leaf[last] ^= 1 << (pick % 8);
        }
        2 if !proof.nodes.is_empty() => {
            let node = &mut wrong_proof.nodes[usize::from(*pick) % proof.nodes.len()];
            node.digest[usize::from(*pick) % 32] ^= 1;
        }
        // (An empty proof says nothing of the digest.)
        3 if kind != ProofKind::Empty => {
            wrong_root.digest[usize::from(*pick) % 32] ^= 1 << (pick % 8)
        }
        // A proof that says "nothing here", for a namespace with leaves.
        4 if leaves.is_empty() && !tags.is_empty() => {
            wrong_asked = namespace(tags[usize::from(*pick) % tags.len()]);
            // (The maximum namespace can be outside the root's range.)
            if wrong_asked < root.min_namespace || root.max_namespace < wrong_asked {
                return;
            }
        }
        5 if !leaves.is_empty() => wrong_proof = Proof::empty(options & 1 == 1),
        _ => return,
    }
    if change % 6 == 5 {
        wrong_leaves.clear();
    }
    assert_ne!(
        wrong_proof.verify_namespace(wrong_asked, &wrong_leaves, &wrong_root),
        Ok(true),
        "a changed proof verifies (change {})",
        change % 6
    );
}

fn node(bytes: &[u8]) -> Option<NamespacedHash> {
    NamespacedHash::from_bytes(bytes.get(..NODE_SIZE)?).ok()
}

fn raw(data: &[u8]) {
    let [flags, start, end, nodes, leaves, rest @ ..] = data else {
        return;
    };
    let wide = |b: u8| {
        if flags & 8 == 0 {
            usize::from(b)
        } else {
            usize::MAX - usize::from(b)
        }
    };
    let mut rest = rest;
    let mut take = |n: usize| {
        let (head, tail) = rest.split_at(n.min(rest.len()));
        rest = tail;
        head
    };
    let Ok(asked) = Namespace::from_slice(take(NAMESPACE_SIZE)) else {
        return;
    };
    let Some(root) = node(take(NODE_SIZE)) else {
        return;
    };
    let proof = Proof {
        start: usize::from(*start),
        end: if flags & 16 == 0 {
            usize::from(*end)
        } else {
            wide(*end)
        },
        nodes: (0..nodes % 9)
            .filter_map(|_| node(take(NODE_SIZE)))
            .collect(),
        leaf_hash: (flags & 1 == 1).then(|| node(take(NODE_SIZE))).flatten(),
        is_max_namespace_ignored: flags & 2 == 2,
    };
    let leaves: Vec<Vec<u8>> = (0..leaves % 5)
        .map(|_| take(NAMESPACE_SIZE + 2).to_vec())
        .collect();
    let _ = proof.validate_basic();
    let _ = proof.kind();
    let _ = proof.nodes_as_bytes();
    let verified = proof.verify_namespace(asked, &leaves, &root);
    let hashes: Vec<NamespacedHash> = leaves.iter().filter_map(|l| hash_leaf(l).ok()).collect();
    let _ = proof.verify_leaf_hashes(asked, &hashes, &root, flags & 4 == 4);
    if verified == Ok(true) && proof.kind() == ProofKind::Inclusion {
        // What verified is about these leaves: another leaf does not.
        let mut other = leaves.clone();
        if let Some(byte) = other.last_mut().and_then(|l| l.last_mut()) {
            *byte ^= 1;
            assert_ne!(proof.verify_namespace(asked, &other, &root), Ok(true));
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((mode, rest)) = data.split_first() else {
        return;
    };
    match mode % 3 {
        0 => generated(rest),
        1 => raw(rest),
        _ => {
            if let [a, b, c, d, e, f, ..] = rest {
                let _ = subroot_paths(
                    usize::from(u16::from_le_bytes([*a, *b])),
                    usize::from(u16::from_le_bytes([*c, *d])),
                    usize::from(u16::from_le_bytes([*e, *f])),
                );
            }
        }
    }
});
