//! Property tests for the namespaced Merkle tree.
//!
//! Roots are compared with a bottom-up reference written here from the NMT
//! hash rules. Proofs are checked for completeness (every proof the tree
//! makes verifies) and soundness (a changed proof, leaf, namespace or root
//! does not verify).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use nmt::{
    Error, MAX_NAMESPACE, NODE_SIZE, Namespace, NamespacedHash, NamespacedMerkleTree, Proof,
    ProofKind, TreeOptions, empty_root, hash_leaf, hash_node, subroot_paths,
};
use proptest::prelude::*;

/// A namespace from a small ordered set. The set has gaps (for absence
/// proofs) and ends with the maximum namespace, which the hasher can ignore.
fn namespace() -> impl Strategy<Value = Namespace> {
    prop_oneof![
        6 => (0u8..12).prop_map(|b| Namespace::new([0, 0, 0, 0, 0, 0, 0, b * 2 + 1])),
        1 => Just(Namespace::new([0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xfe])),
        2 => Just(MAX_NAMESPACE),
    ]
}

fn leaf() -> impl Strategy<Value = Vec<u8>> {
    (namespace(), proptest::collection::vec(any::<u8>(), 0..12)).prop_map(|(ns, payload)| {
        let mut leaf = ns.into_bytes().to_vec();
        leaf.extend(payload);
        leaf
    })
}

/// Leaves in namespace order (the order of equal namespaces is kept).
fn leaves(min: usize, max: usize) -> impl Strategy<Value = Vec<Vec<u8>>> {
    proptest::collection::vec(leaf(), min..max).prop_map(|mut leaves| {
        leaves.sort_by_key(|leaf| leaf_namespace(leaf));
        leaves
    })
}

fn options() -> impl Strategy<Value = TreeOptions> {
    any::<bool>().prop_map(|ignore_max_namespace| TreeOptions {
        ignore_max_namespace,
    })
}

fn leaf_namespace(leaf: &[u8]) -> Namespace {
    Namespace::from_slice(&leaf[..8]).expect("leaf has a namespace")
}

fn tree(leaves: &[Vec<u8>], options: TreeOptions) -> NamespacedMerkleTree {
    let mut tree = NamespacedMerkleTree::with_options(options);
    tree.extend(leaves.iter().cloned()).expect("ordered leaves");
    tree
}

// --- Reference hashing, written from the NMT specification -----------------

fn ref_leaf(leaf: &[u8]) -> NamespacedHash {
    let mut preimage = vec![0u8];
    preimage.extend_from_slice(leaf);
    let ns = leaf_namespace(leaf);
    NamespacedHash::new(ns, ns, hash::sha256(&preimage))
}

fn ref_node(left: &NamespacedHash, right: &NamespacedHash, ignore_max: bool) -> NamespacedHash {
    let mut preimage = vec![1u8];
    for child in [left, right] {
        preimage.extend_from_slice(child.min_namespace.as_bytes());
        preimage.extend_from_slice(child.max_namespace.as_bytes());
        preimage.extend_from_slice(&child.digest);
    }
    let max = if ignore_max && right.min_namespace == MAX_NAMESPACE {
        left.max_namespace
    } else {
        right.max_namespace
    };
    NamespacedHash::new(left.min_namespace, max, hash::sha256(&preimage))
}

/// The RFC 6962 root, built bottom-up with a stack of perfect subtrees (the
/// crate recurses top-down on a split point).
fn ref_root(leaves: &[Vec<u8>], ignore_max: bool) -> NamespacedHash {
    let mut stack: Vec<(NamespacedHash, usize)> = Vec::new();
    for leaf in leaves {
        stack.push((ref_leaf(leaf), 1));
        while stack.len() >= 2 && stack[stack.len() - 1].1 == stack[stack.len() - 2].1 {
            let (right, size) = stack.pop().expect("right");
            let (left, _) = stack.pop().expect("left");
            stack.push((ref_node(&left, &right, ignore_max), size * 2));
        }
    }
    let Some((mut root, _)) = stack.pop() else {
        return NamespacedHash::new(
            Namespace::new([0; 8]),
            Namespace::new([0; 8]),
            hash::sha256(&[]),
        );
    };
    while let Some((left, _)) = stack.pop() {
        root = ref_node(&left, &root, ignore_max);
    }
    root
}

/// The index range of the leaves of `ns`.
fn namespace_range(leaves: &[Vec<u8>], ns: Namespace) -> Option<(usize, usize)> {
    let start = leaves.iter().position(|leaf| leaf_namespace(leaf) == ns)?;
    let end = leaves.iter().rposition(|leaf| leaf_namespace(leaf) == ns)? + 1;
    Some((start, end))
}

fn flip(mut hash: NamespacedHash) -> NamespacedHash {
    hash.digest[0] ^= 1;
    hash
}

/// True when the proof verifies. An error is a rejection.
fn accepts(result: nmt::Result<bool>) -> bool {
    result.unwrap_or(false)
}

/// The leaf span `(offset, width)` of the subtree a path leads to.
fn span_of(path: &[bool], square_size: usize) -> (usize, usize) {
    let mut offset = 0;
    let mut width = square_size;
    for right in path {
        width /= 2;
        if *right {
            offset += width;
        }
    }
    (offset, width)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// The root is the RFC 6962 root under the NMT hash rules. Its range is
    /// the first leaf's namespace up to the last leaf's namespace, where
    /// the "ignore max" option skips the maximum namespace unless all
    /// leaves have it.
    #[test]
    fn root_matches_reference(leaves in leaves(0, 40), options in options()) {
        let tree = tree(&leaves, options);
        let root = tree.root().unwrap();
        prop_assert_eq!(root, ref_root(&leaves, options.ignore_max_namespace));
        prop_assert_eq!(tree.len(), leaves.len());

        if leaves.is_empty() {
            prop_assert_eq!(root, empty_root());
        } else {
            let namespaces: Vec<Namespace> = leaves.iter().map(|l| leaf_namespace(l)).collect();
            prop_assert_eq!(root.min_namespace, namespaces[0]);
            let last = *namespaces.last().unwrap();
            let expected_max = if options.ignore_max_namespace {
                namespaces
                    .iter()
                    .rev()
                    .copied()
                    .find(|ns| *ns != MAX_NAMESPACE)
                    .unwrap_or(last)
            } else {
                last
            };
            prop_assert_eq!(root.max_namespace, expected_max);
            prop_assert_eq!(tree.min_namespace().unwrap(), root.min_namespace);
            prop_assert_eq!(tree.max_namespace().unwrap(), root.max_namespace);
        }

        // `get` returns exactly the leaves of a namespace, in order.
        for leaf in leaves.first().into_iter().chain(leaves.last()) {
            let ns = leaf_namespace(leaf);
            let expected: Vec<Vec<u8>> = leaves
                .iter()
                .filter(|l| leaf_namespace(l) == ns)
                .cloned()
                .collect();
            prop_assert_eq!(tree.get(ns), expected);
        }
    }

    /// `subtree_root` accepts exactly the ranges that are one aligned
    /// subtree (a power-of-two width at a multiple of that width), and then
    /// returns the reference root of those leaves.
    #[test]
    fn subtree_root_matches_reference(
        leaves in leaves(1, 40),
        options in options(),
        a in any::<prop::sample::Index>(),
        b in any::<prop::sample::Index>(),
    ) {
        let tree = tree(&leaves, options);
        let (a, b) = (a.index(leaves.len() + 1), b.index(leaves.len() + 1));
        let (start, end) = (a.min(b), a.max(b));
        let len = end - start;
        let aligned = len > 0 && len.is_power_of_two() && start % len == 0;
        match tree.subtree_root(start, end) {
            Ok(root) => {
                prop_assert!(aligned, "accepted [{start}, {end})");
                prop_assert_eq!(
                    root,
                    ref_root(&leaves[start..end], options.ignore_max_namespace)
                );
            }
            Err(err) => {
                prop_assert!(!aligned, "rejected [{start}, {end})");
                prop_assert_eq!(err, Error::InvalidRange);
            }
        }
    }

    /// A push is accepted exactly when the namespace does not decrease. A
    /// rejected push leaves the tree unchanged.
    #[test]
    fn push_enforces_namespace_order(
        unordered in proptest::collection::vec(leaf(), 0..20),
        short in proptest::collection::vec(any::<u8>(), 0..8),
    ) {
        let mut tree = NamespacedMerkleTree::new();
        let mut accepted: Vec<Vec<u8>> = Vec::new();
        for leaf in unordered {
            let in_order = accepted
                .last()
                .is_none_or(|last| leaf_namespace(last) <= leaf_namespace(&leaf));
            let before = tree.clone();
            match tree.push(leaf.clone()) {
                Ok(()) => {
                    prop_assert!(in_order);
                    accepted.push(leaf);
                }
                Err(err) => {
                    prop_assert!(!in_order);
                    prop_assert_eq!(err, Error::UnorderedLeaves);
                    prop_assert_eq!(&tree, &before);
                }
            }
        }
        prop_assert_eq!(tree.leaves(), accepted.as_slice());
        prop_assert_eq!(tree.root().unwrap(), ref_root(&accepted, true));

        // A leaf shorter than a namespace is never accepted.
        let before = tree.clone();
        prop_assert!(tree.push(short).is_err());
        prop_assert_eq!(&tree, &before);
        tree.reset();
        prop_assert_eq!(tree.root().unwrap(), empty_root());
    }

    /// `hash_leaf` and `hash_node` follow the NMT rules. `hash_node` rejects
    /// children that are out of namespace order or have an inverted range.
    #[test]
    fn hashes_match_reference(
        left in leaves(1, 6),
        right in leaves(1, 6),
        options in options(),
    ) {
        for leaf in left.iter().chain(&right) {
            prop_assert_eq!(hash_leaf(leaf).unwrap(), ref_leaf(leaf));
        }
        let ignore = options.ignore_max_namespace;
        let (l, r) = (ref_root(&left, ignore), ref_root(&right, ignore));
        match hash_node(&l, &r, options) {
            Ok(node) => {
                prop_assert!(l.max_namespace <= r.min_namespace);
                prop_assert_eq!(node, ref_node(&l, &r, ignore));
            }
            Err(err) => {
                prop_assert!(r.min_namespace < l.max_namespace);
                prop_assert_eq!(err, Error::UnorderedSiblings);
            }
        }
        if l.min_namespace != l.max_namespace {
            let inverted = NamespacedHash::new(l.max_namespace, l.min_namespace, l.digest);
            prop_assert_eq!(
                hash_node(&inverted, &r, options),
                Err(Error::InvalidNodeNamespaceOrder)
            );
        }
    }

    /// A namespaced hash round-trips through its 48 bytes. Bytes decode
    /// exactly when the length is 48 and the range is not inverted, and
    /// then encode to the same bytes.
    #[test]
    fn namespaced_hash_round_trips(len in prop_oneof![4 => Just(NODE_SIZE), 1 => 40usize..56],
        bytes in proptest::collection::vec(any::<u8>(), 56), zero_prefix in any::<bool>()) {
        let mut bytes = bytes[..len].to_vec();
        if zero_prefix {
            // Make min <= max likely.
            bytes[..8].fill(0);
        }
        match NamespacedHash::from_bytes(&bytes) {
            Ok(hash) => {
                prop_assert_eq!(bytes.len(), NODE_SIZE);
                prop_assert!(hash.min_namespace <= hash.max_namespace);
                prop_assert_eq!(hash.to_bytes().to_vec(), bytes.clone());
                prop_assert_eq!(hash.min_namespace.as_bytes().as_slice(), &bytes[..8]);
                prop_assert_eq!(hash.max_namespace.as_bytes().as_slice(), &bytes[8..16]);
                prop_assert_eq!(hash.digest.as_slice(), &bytes[16..]);
            }
            Err(Error::InvalidNodeLength { actual, expected }) => {
                prop_assert_eq!(actual, bytes.len());
                prop_assert_eq!(expected, NODE_SIZE);
                prop_assert_ne!(bytes.len(), NODE_SIZE);
            }
            Err(err) => {
                prop_assert_eq!(err, Error::InvalidNodeNamespaceOrder);
                prop_assert!(bytes[..8] > bytes[8..16]);
            }
        }
    }

    /// For any namespace the tree makes the right kind of proof, and the
    /// proof verifies with exactly the leaves of that namespace: an
    /// inclusion proof when leaves exist, an absence proof when the
    /// namespace is inside the root's range without leaves, an empty proof
    /// outside the root's range.
    #[test]
    fn namespace_proofs_are_complete(
        leaves in leaves(0, 40),
        options in options(),
        probe in namespace(),
        gap in 0u8..13,
    ) {
        let tree = tree(&leaves, options);
        let root = tree.root().unwrap();
        // Even last bytes are never used by leaves: they fall in the gaps.
        let gap = Namespace::new([0, 0, 0, 0, 0, 0, 0, gap * 2]);
        for ns in [probe, gap] {
            let proof = tree.prove_namespace(ns).unwrap();
            let matching = tree.get(ns);
            let outside = leaves.is_empty() || ns < root.min_namespace || root.max_namespace < ns;
            let expected = if outside {
                ProofKind::Empty
            } else if matching.is_empty() {
                ProofKind::Absence
            } else {
                ProofKind::Inclusion
            };
            prop_assert_eq!(proof.kind(), expected);
            prop_assert_eq!(proof.is_max_namespace_ignored, options.ignore_max_namespace);
            proof.validate_basic().unwrap();

            match expected {
                ProofKind::Empty => {
                    prop_assert_eq!(proof.verify_namespace(ns, &[], &root), Ok(true));
                }
                ProofKind::Absence => {
                    prop_assert_eq!(proof.verify_namespace(ns, &[], &root), Ok(true));
                    // The witness is the first leaf after the namespace.
                    let index = leaves.iter().position(|l| leaf_namespace(l) > ns).unwrap();
                    prop_assert_eq!((proof.start, proof.end), (index, index + 1));
                    prop_assert_eq!(proof.leaf_hash, Some(ref_leaf(&leaves[index])));
                }
                ProofKind::Inclusion => {
                    prop_assert_eq!(proof.verify_namespace(ns, &matching, &root), Ok(true));
                    prop_assert_eq!(Some((proof.start, proof.end)), namespace_range(&leaves, ns));
                }
            }
            // A proof has at most two nodes per tree level.
            let levels = usize::BITS - leaves.len().leading_zeros();
            prop_assert!(proof.nodes.len() <= 2 * levels as usize);
        }
    }

    /// A namespace proof verifies for nothing else: not with a leaf
    /// missing, added or changed, not for another namespace, not against
    /// another root, and not after a change to one of its nodes.
    ///
    /// The leaf indexes are not checked: as in Go, a proof does not carry the
    /// tree size, so in an unbalanced tree the same nodes can verify at a
    /// shifted index.
    #[test]
    fn namespace_proofs_are_sound(
        leaves in leaves(1, 40),
        options in options(),
        pick in any::<prop::sample::Index>(),
        node_pick in any::<prop::sample::Index>(),
        gap in 0u8..13,
    ) {
        let tree = tree(&leaves, options);
        let root = tree.root().unwrap();
        let present = leaf_namespace(&leaves[pick.index(leaves.len())]);
        let gap = Namespace::new([0, 0, 0, 0, 0, 0, 0, gap * 2]);

        for ns in [present, gap] {
            let proof = tree.prove_namespace(ns).unwrap();
            // With "ignore max", leaves of the maximum namespace can be
            // outside the root's range: the proof is then empty.
            let matching = if proof.kind() == ProofKind::Empty {
                Vec::new()
            } else {
                tree.get(ns)
            };
            prop_assert!(accepts(proof.verify_namespace(ns, &matching, &root)));

            if proof.kind() == ProofKind::Empty {
                // An empty proof never comes with leaves, and it says
                // nothing about a namespace inside the root's range.
                prop_assert!(!accepts(proof.verify_namespace(ns, &leaves[..1], &root)));
                for inside in [root.min_namespace, root.max_namespace] {
                    prop_assert!(!accepts(proof.verify_namespace(inside, &[], &root)));
                }
                continue;
            }

            // Another root.
            prop_assert!(!accepts(proof.verify_namespace(ns, &matching, &flip(root))));
            if leaves.len() > 1 {
                let other = ref_root(&leaves[1..], options.ignore_max_namespace);
                if other != root {
                    prop_assert!(!accepts(proof.verify_namespace(ns, &matching, &other)));
                }
            }

            // Leaves hidden, added or changed.
            if !matching.is_empty() {
                prop_assert!(!accepts(proof.verify_namespace(ns, &matching[1..], &root)));
                prop_assert!(!accepts(proof.verify_namespace(ns, &matching[..matching.len() - 1], &root)));
                let mut changed = matching.clone();
                changed[0].push(0);
                prop_assert!(!accepts(proof.verify_namespace(ns, &changed, &root)));
            }
            let mut extra = matching.clone();
            extra.push(ns.into_bytes().to_vec());
            prop_assert!(!accepts(proof.verify_namespace(ns, &extra, &root)));

            // Another namespace: the one of some other leaf, and a gap.
            for other in [leaf_namespace(&leaves[0]), leaf_namespace(leaves.last().unwrap()), gap] {
                if other != ns {
                    prop_assert!(!accepts(proof.verify_namespace(other, &matching, &root)));
                    prop_assert!(!accepts(proof.verify_namespace(other, &tree.get(other), &root)));
                }
            }

            // One changed, removed or added proof node.
            if !proof.nodes.is_empty() {
                let i = node_pick.index(proof.nodes.len());
                let mut changed = proof.clone();
                changed.nodes[i] = flip(changed.nodes[i]);
                prop_assert!(!accepts(changed.verify_namespace(ns, &matching, &root)));
                let mut removed = proof.clone();
                removed.nodes.remove(i);
                prop_assert!(!accepts(removed.verify_namespace(ns, &matching, &root)));
            }
            let mut added = proof.clone();
            added.nodes.push(root);
            prop_assert!(!accepts(added.verify_namespace(ns, &matching, &root)));

            // The witness of an absence proof changed.
            if let Some(leaf_hash) = proof.leaf_hash {
                let mut changed = proof.clone();
                changed.leaf_hash = Some(flip(leaf_hash));
                prop_assert!(!accepts(changed.verify_namespace(ns, &[], &root)));
            }
        }
    }

    /// A range proof for leaves of one namespace verifies from the leaf
    /// hashes. With the completeness check it verifies exactly when the
    /// range is the whole namespace. It does not verify with a changed
    /// leaf hash, proof node or root.
    #[test]
    fn range_proofs_are_complete_and_sound(
        leaves in leaves(1, 40),
        options in options(),
        pick in any::<prop::sample::Index>(),
        a in any::<prop::sample::Index>(),
        b in any::<prop::sample::Index>(),
    ) {
        let tree = tree(&leaves, options);
        let root = tree.root().unwrap();
        let ns = leaf_namespace(&leaves[pick.index(leaves.len())]);
        let (ns_start, ns_end) = namespace_range(&leaves, ns).unwrap();
        let width = ns_end - ns_start;
        let (a, b) = (a.index(width), b.index(width));
        let (start, end) = (ns_start + a.min(b), ns_start + a.max(b) + 1);

        let proof = tree.prove_range(start, end).unwrap();
        prop_assert_eq!(proof.kind(), ProofKind::Inclusion);
        prop_assert_eq!((proof.start, proof.end), (start, end));
        let hashes: Vec<NamespacedHash> = leaves[start..end].iter().map(|l| ref_leaf(l)).collect();
        prop_assert_eq!(proof.verify_leaf_hashes(ns, &hashes, &root, false), Ok(true));

        let whole = (start, end) == (ns_start, ns_end);
        // With "ignore max", a parent hides a right child that starts at the
        // maximum namespace, so nothing can show that a range is complete
        // on that side.
        let result = proof.verify_leaf_hashes(ns, &hashes, &root, true);
        if whole {
            prop_assert_eq!(result, Ok(true));
        } else if !(options.ignore_max_namespace && ns == MAX_NAMESPACE) {
            prop_assert_eq!(result, Err(Error::FailedCompletenessCheck));
        }

        // Soundness.
        prop_assert!(!accepts(proof.verify_leaf_hashes(ns, &hashes, &flip(root), false)));
        let mut changed = hashes.clone();
        changed[0] = flip(changed[0]);
        prop_assert!(!accepts(proof.verify_leaf_hashes(ns, &changed, &root, false)));
        prop_assert!(!accepts(proof.verify_leaf_hashes(ns, &hashes[1..], &root, false)));
        // The leaf hashes must belong to the namespace that is asked for.
        let other = Namespace::new([0, 0, 0, 0, 0, 0, 0, 2]);
        prop_assert_eq!(
            proof.verify_leaf_hashes(other, &hashes, &root, false),
            Err(Error::InvalidProof)
        );
        for i in 0..proof.nodes.len() {
            let mut changed = proof.clone();
            changed.nodes[i] = flip(changed.nodes[i]);
            prop_assert!(!accepts(changed.verify_leaf_hashes(ns, &hashes, &root, false)));
        }

        // Out-of-range requests are refused.
        prop_assert_eq!(tree.prove_range(start, leaves.len() + 1), Err(Error::InvalidRange));
        prop_assert_eq!(tree.prove_range(end, start), Err(Error::InvalidRange));
        prop_assert_eq!(tree.prove_range(start, start), Err(Error::InvalidRange));
    }

    /// The proof constructors accept exactly the shapes `validate_basic`
    /// accepts: a non-empty forward range with well-formed nodes, or the
    /// empty proof.
    #[test]
    fn proof_shape_validation(
        start in 0usize..6,
        end in 0usize..6,
        nodes in proptest::collection::vec((namespace(), namespace(), any::<[u8; 32]>()), 0..4),
        with_leaf in any::<bool>(),
    ) {
        let nodes: Vec<NamespacedHash> = nodes
            .into_iter()
            .map(|(min, max, digest)| NamespacedHash::new(min, max, digest))
            .collect();
        let well_formed = nodes.iter().all(|n| n.min_namespace <= n.max_namespace);
        let leaf_hash = ref_leaf(&[0, 0, 0, 0, 0, 0, 0, 9]);
        let result = if with_leaf {
            Proof::absence(start, end, nodes.clone(), leaf_hash, true)
        } else {
            Proof::inclusion(start, end, nodes.clone(), true)
        };
        let expected = if start == end {
            if start == 0 && nodes.is_empty() && !with_leaf {
                Ok(())
            } else {
                Err(Error::InvalidProof)
            }
        } else if start > end {
            Err(Error::InvalidRange)
        } else if well_formed {
            Ok(())
        } else {
            Err(Error::InvalidNodeNamespaceOrder)
        };
        prop_assert_eq!(result.as_ref().map(|_| ()).map_err(Clone::clone), expected);
        if let Ok(proof) = result {
            prop_assert_eq!(proof.nodes_as_bytes().len(), nodes.len());
            for (bytes, node) in proof.nodes_as_bytes().iter().zip(&nodes) {
                prop_assert_eq!(NamespacedHash::from_bytes(bytes), Ok(*node));
            }
        }
    }

    /// For a share range inside one row, the subroot paths are aligned
    /// subtrees that cover exactly that range without overlap.
    #[test]
    fn subroot_paths_cover_the_range_in_one_row(
        log in 1u32..7,
        row in any::<prop::sample::Index>(),
        a in any::<prop::sample::Index>(),
        b in any::<prop::sample::Index>(),
    ) {
        let square_size = 1usize << log;
        let row = row.index(square_size);
        let (a, b) = (a.index(square_size), b.index(square_size));
        let (first, last) = (a.min(b), a.max(b));
        let rows = subroot_paths(square_size, row * square_size + first, last - first + 1).unwrap();
        prop_assert_eq!(rows.len(), 1);
        // Go lists the single shares at the odd ends first, so sort.
        let mut spans: Vec<(usize, usize)> = rows[0]
            .iter()
            .map(|path| span_of(&path.path, square_size))
            .collect();
        spans.sort_unstable();
        let mut next = first;
        for (path, (offset, width)) in rows[0].iter().zip(spans) {
            prop_assert_eq!(path.row, row);
            prop_assert_eq!(offset, next, "paths {:?}", &rows[0]);
            next = offset + width;
        }
        prop_assert_eq!(next, last + 1);
    }
}
