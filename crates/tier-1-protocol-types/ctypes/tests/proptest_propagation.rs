//! Property tests for two helpers of block propagation: Merkle proofs
//! over leaf hashes and the sign bytes of a raw-bytes message.
//!
//! The proofs are compared with the proofs that the `merkle` crate makes
//! from the leaves, and with a root computed here. The sign bytes are
//! compared with bytes encoded by hand.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use ctypes::canonical::{RAW_BYTES_SIGN_BYTES_PREFIX, raw_bytes_message_sign_bytes};
use ctypes::merkle_proof::{leaf_hash, proofs_from_byte_slices, proofs_from_leaf_hashes};
use proptest::prelude::*;

fn uvarint(mut n: usize) -> Vec<u8> {
    let mut out = Vec::new();
    while n >= 0x80 {
        out.push(u8::try_from(n & 0x7f).unwrap() | 0x80);
        n >>= 7;
    }
    out.push(u8::try_from(n).unwrap());
    out
}

fn bytes_field(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = vec![tag << 3 | 2];
    out.extend(uvarint(value.len()));
    out.extend_from_slice(value);
    out
}

/// The RFC 6962 root over hashes of leaves: the left part has the largest
/// power of two below the number of leaves.
fn root_of(hashes: &[Vec<u8>]) -> Vec<u8> {
    match hashes.len() {
        0 => hash::sha256(b"").to_vec(),
        1 => hashes[0].clone(),
        n => {
            let mut left = 1;
            while left * 2 < n {
                left *= 2;
            }
            let mut inner = vec![1u8];
            inner.extend(root_of(&hashes[..left]));
            inner.extend(root_of(&hashes[left..]));
            hash::sha256(&inner).to_vec()
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(192))]

    /// The tree over the hashes of leaves is the tree over the leaves:
    /// the same root and the same proof for each leaf, and each proof
    /// verifies its own leaf only. For any 32-byte values in place of the
    /// hashes, the root is the RFC 6962 root and each proof computes it.
    #[test]
    fn proofs_over_leaf_hashes_are_the_proofs_over_the_leaves(
        leaves in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 0..20), 0..40),
        values in proptest::collection::vec(proptest::collection::vec(any::<u8>(), 32), 0..40),
        other in proptest::collection::vec(any::<u8>(), 21),
    ) {
        let hashes: Vec<Vec<u8>> = leaves.iter().map(|leaf| leaf_hash(leaf)).collect();
        let (root, proofs) = proofs_from_leaf_hashes(&hashes);
        let (leaf_root, leaf_proofs) = proofs_from_byte_slices(&leaves);
        prop_assert_eq!(&root, &leaf_root);
        prop_assert_eq!(&proofs, &leaf_proofs);
        prop_assert_eq!(&root, &root_of(&hashes));
        prop_assert_eq!(proofs.len(), leaves.len());
        let distinct = leaves.iter().collect::<std::collections::BTreeSet<_>>().len() == leaves.len();
        for (index, (proof, leaf)) in proofs.iter().zip(&leaves).enumerate() {
            prop_assert_eq!(usize::try_from(proof.index).unwrap(), index);
            prop_assert_eq!(usize::try_from(proof.total).unwrap(), leaves.len());
            prop_assert!(proof.verify(Some(&root), leaf).is_ok());
            prop_assert!(proof.verify(Some(&root), &other).is_err());
            prop_assert!(proof.verify(Some(&other), leaf).is_err());
            prop_assert!(proof.verify(None, leaf).is_err());
            // The proof of one position does not verify at another
            // (equal leaves can give equal sub-trees, so they are left
            // out).
            if distinct && leaves.len() > 1 {
                let mut moved = proof.clone();
                moved.index = (proof.index + 1) % proof.total;
                prop_assert_ne!(moved.compute_root_hash().ok(), Some(root.clone()));
            }
        }

        let (root, proofs) = proofs_from_leaf_hashes(&values);
        prop_assert_eq!(&root, &root_of(&values));
        for (proof, value) in proofs.iter().zip(&values) {
            prop_assert_eq!(&proof.leaf_hash, value);
            prop_assert_eq!(proof.compute_root_hash().unwrap(), root.clone());
        }
    }

    /// The sign bytes of a raw-bytes message are the domain prefix, then
    /// the length-delimited request with the chain ID, the bytes and the
    /// unique ID. An empty part is an error. A byte moved from one part
    /// to the next gives other sign bytes.
    #[test]
    fn raw_bytes_sign_bytes_are_the_prefix_and_the_request(
        chain_id in "[a-z0-9-]{0,12}",
        unique_id in "[a-zA-Z0-9:/]{0,12}",
        raw in prop_oneof![
            1 => Just(Vec::new()),
            9 => proptest::collection::vec(any::<u8>(), 1..300),
        ],
    ) {
        let result = raw_bytes_message_sign_bytes(&chain_id, &unique_id, &raw);
        if chain_id.is_empty() || unique_id.is_empty() || raw.is_empty() {
            prop_assert!(result.is_err());
            return Ok(());
        }
        let request = [
            bytes_field(1, chain_id.as_bytes()),
            bytes_field(2, &raw),
            bytes_field(3, unique_id.as_bytes()),
        ]
        .concat();
        let mut expected = b"COMET::RAW_BYTES::SIGN".to_vec();
        prop_assert_eq!(RAW_BYTES_SIGN_BYTES_PREFIX.as_bytes(), &expected[..]);
        expected.extend(uvarint(request.len()));
        expected.extend(request);
        let sign_bytes = result.unwrap();
        prop_assert_eq!(&sign_bytes, &expected);

        if chain_id.len() > 1 {
            // The last character of the chain ID goes to the front of
            // the bytes.
            let (shorter, moved) = chain_id.split_at(chain_id.len() - 1);
            let longer = [moved.as_bytes(), &raw[..]].concat();
            prop_assert_ne!(raw_bytes_message_sign_bytes(shorter, &unique_id, &longer).unwrap(), sign_bytes);
        }
    }
}
