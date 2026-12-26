//! ICS-23 commitment proofs (`core/23-commitment`): Merkle paths with the
//! counterparty prefix and chained `MerkleProof` verification.

use celestia_proto::ibc::core::commitment::v1::{MerklePath, MerklePrefix, MerkleProof};
use ics23::commitment_proof::Proof;
use sdk::{Result, SdkError};

use crate::errors::commitment as errs;
use crate::ics23go::{self, Fail, calculate_existence};

/// A Go panic raised inside ics23 (a returned error never reaches here).
fn go_panic(f: Fail) -> SdkError {
    match f {
        Fail::Panic(log) | Fail::Err(log) => sdk::error::go_panic(log),
    }
}

/// `GetSDKSpecs`: IAVL then Tendermint.
#[must_use]
pub fn sdk_specs() -> Vec<ics23::ProofSpec> {
    vec![ics23::iavl_spec(), ics23::tendermint_spec()]
}

/// `ApplyPrefix`: `[prefix, path...]`.
pub fn apply_prefix(prefix: Option<&MerklePrefix>, path: &[String]) -> Result<MerklePath> {
    let p = prefix.map(|p| p.key_prefix.as_slice()).unwrap_or_default();
    if p.is_empty() {
        return Err(errs::invalid_prefix("prefix can't be empty"));
    }
    // `string(prefix.Bytes())`: the bytes as they are (Go form).
    let mut key_path = vec![gostr::from_go_bytes(p).into_owned()];
    key_path.extend(path.iter().cloned());
    Ok(MerklePath { key_path })
}

/// Decodes a proof (`cdc.Unmarshal(proof, &merkleProof)`).
pub fn decode_proof(proof: &[u8]) -> Result<MerkleProof> {
    crate::gogo_decode::<MerkleProof>(proof).map_err(|_| {
        errs::invalid_proof("failed to unmarshal proof into ICS 23 commitment merkle proof")
    })
}

/// ics23 (Go) `CommitmentProof.Calculate()`.
fn calculate(p: &ics23::CommitmentProof) -> core::result::Result<Vec<u8>, String> {
    match &p.proof {
        Some(Proof::Exist(ex)) => calculate_existence(ex, None),
        Some(Proof::Nonexist(non)) => {
            if let Some(l) = &non.left {
                calculate_existence(l, None)
            } else if let Some(r) = &non.right {
                calculate_existence(r, None)
            } else {
                Err("nonexistence proof has empty Left and Right proof".into())
            }
        }
        _ => Err("unrecognized proof type".into()),
    }
}

fn validate_args(proof: &MerkleProof, specs: &[ics23::ProofSpec], root: &[u8]) -> Result<()> {
    if proof.proofs.is_empty() {
        return Err(errs::invalid_merkle_proof("proof cannot be empty"));
    }
    if root.is_empty() {
        return Err(errs::invalid_merkle_proof("root cannot be empty"));
    }
    if specs.len() != proof.proofs.len() {
        return Err(errs::invalid_merkle_proof(format!(
            "length of specs: {} not equal to length of proof: {}",
            specs.len(),
            proof.proofs.len()
        )));
    }
    Ok(())
}

/// `%s` of a `MerklePath` value (its `String` has a pointer receiver):
/// `{[a b]}`.
fn path_text(keys: &MerklePath) -> String {
    format!("{{[{}]}}", keys.key_path.join(" "))
}

/// `%T` of a `CommitmentProof.Proof` (the oneof wrapper type).
fn proof_type(p: Option<&Proof>) -> &'static str {
    match p {
        Some(Proof::Exist(_)) => "*ics23.CommitmentProof_Exist",
        Some(Proof::Nonexist(_)) => "*ics23.CommitmentProof_Nonexist",
        Some(Proof::Batch(_)) => "*ics23.CommitmentProof_Batch",
        Some(Proof::Compressed(_)) => "*ics23.CommitmentProof_Compressed",
        None => "<nil>",
    }
}

fn verify_chained_membership(
    root: &[u8],
    specs: &[ics23::ProofSpec],
    proofs: &[ics23::CommitmentProof],
    keys: &MerklePath,
    value: Vec<u8>,
    index: usize,
) -> Result<()> {
    let mut value = value;
    let mut subroot = value.clone();
    for i in index..proofs.len() {
        match &proofs[i].proof {
            Some(Proof::Exist(_)) => {
                subroot = calculate(&proofs[i]).map_err(|e| {
                    errs::invalid_proof(format!(
                        "could not calculate proof root at index {i}, merkle tree may be empty. {e}"
                    ))
                })?;
                let key = keys
                    .key_path
                    .get(keys.key_path.len().wrapping_sub(1 + i))
                    .ok_or_else(|| errs::invalid_proof("could not retrieve key bytes"))?;
                if !ics23go::verify_membership(
                    &specs[i],
                    &subroot,
                    &proofs[i],
                    &gostr::to_go_bytes(key),
                    &value,
                )
                .map_err(go_panic)?
                {
                    return Err(errs::invalid_proof(format!(
                        "chained membership proof failed to verify membership of value: {} in subroot {} at index {i}. Please ensure the path and value are both correct.",
                        hex::encode_upper(&value),
                        hex::encode_upper(&subroot)
                    )));
                }
                value.clone_from(&subroot);
            }
            Some(Proof::Nonexist(_)) => {
                return Err(errs::invalid_proof(format!(
                    "chained membership proof contains nonexistence proof at index {i}. If this is unexpected, please ensure that proof was queried from a height that contained the value in store and was queried with the correct key. The key used: {}",
                    path_text(keys)
                )));
            }
            other => {
                return Err(errs::invalid_proof(format!(
                    "expected proof type: *ics23.CommitmentProof_Exist, got: {}",
                    proof_type(other.as_ref())
                )));
            }
        }
    }
    if root != subroot.as_slice() {
        return Err(errs::invalid_proof(format!(
            "proof did not commit to expected root: {}, got: {}. Please ensure proof was submitted with correct proofHeight and to the correct chain.",
            hex::encode_upper(root),
            hex::encode_upper(&subroot)
        )));
    }
    Ok(())
}

/// `MerkleProof.VerifyMembership`.
pub fn verify_membership(
    proof: &MerkleProof,
    specs: &[ics23::ProofSpec],
    root: &[u8],
    path: &MerklePath,
    value: &[u8],
) -> Result<()> {
    validate_args(proof, specs, root)?;
    if path.key_path.len() != specs.len() {
        return Err(errs::invalid_proof(format!(
            "path length {} not same as proof {}",
            path.key_path.len(),
            specs.len()
        )));
    }
    if value.is_empty() {
        return Err(errs::invalid_proof("empty value in membership proof"));
    }
    verify_chained_membership(root, specs, &proof.proofs, path, value.to_vec(), 0)
}

/// `MerkleProof.VerifyNonMembership`. `raw` is the encoded proof `proof`
/// was decoded from: Go reads the backing arrays of its `InnerOp`s.
pub fn verify_non_membership(
    proof: &MerkleProof,
    specs: &[ics23::ProofSpec],
    root: &[u8],
    path: &MerklePath,
    raw: &[u8],
) -> Result<()> {
    validate_args(proof, specs, root)?;
    if path.key_path.len() != specs.len() {
        return Err(errs::invalid_proof(format!(
            "path length {} not same as proof {}",
            path.key_path.len(),
            specs.len()
        )));
    }
    match &proof.proofs[0].proof {
        Some(Proof::Nonexist(_)) => {
            let subroot = calculate(&proof.proofs[0]).map_err(|e| {
                errs::invalid_proof(format!(
                    "could not calculate root for proof index 0, merkle tree is likely empty. {e}"
                ))
            })?;
            let key = path
                .key_path
                .last()
                .ok_or_else(|| errs::invalid_proof("could not retrieve key bytes"))?;
            if !ics23go::verify_non_membership(
                &specs[0],
                &subroot,
                &proof.proofs[0],
                &gostr::to_go_bytes(key),
                &ics23go::nonexist_backing(raw),
            )
            .map_err(go_panic)?
            {
                return Err(errs::invalid_proof(format!(
                    "could not verify absence of key {key}. Please ensure that the path is correct."
                )));
            }
            verify_chained_membership(root, specs, &proof.proofs, path, subroot, 1)
        }
        Some(Proof::Exist(_)) => Err(errs::invalid_proof(
            "got ExistenceProof in VerifyNonMembership. If this is unexpected, please ensure that proof was queried with the correct key.",
        )),
        other => Err(errs::invalid_proof(format!(
            "expected proof type: *ics23.CommitmentProof_Exist, got: {}",
            proof_type(other.as_ref())
        ))),
    }
}

/// Converts an error to the unregistered kind (for callers that wrap a
/// non-ibc error).
#[must_use]
pub fn unregistered(e: &SdkError) -> SdkError {
    crate::errors::unregistered(e.log.clone())
}

#[cfg(test)]
mod tests {
    use super::*;
    use ics23::{
        CommitmentProof, ExistenceProof, HostFunctionsManager, HostFunctionsProvider, InnerOp,
        InnerSpec, LeafOp, NonExistenceProof, ProofSpec,
    };

    fn sha(b: &[u8]) -> Vec<u8> {
        HostFunctionsManager::sha2_256(b).to_vec()
    }

    fn leaf_op() -> LeafOp {
        LeafOp {
            hash: 1,
            prehash_key: 0,
            prehash_value: 0,
            length: 0,
            prefix: vec![0],
        }
    }

    fn leaf_hash(key: &str) -> Vec<u8> {
        sha(&[&[0u8][..], key.as_bytes(), b"v"].concat())
    }

    /// SHA-256 leaves (`0 || key || value`) and inner nodes.
    fn spec(order: Vec<i32>, child_size: i32, min: i32, max: i32) -> ProofSpec {
        ProofSpec {
            leaf_spec: Some(leaf_op()),
            inner_spec: Some(InnerSpec {
                child_order: order,
                child_size,
                min_prefix_length: min,
                max_prefix_length: max,
                empty_child: vec![],
                hash: 1,
            }),
            max_depth: 0,
            min_depth: 0,
            prehash_key_before_comparison: false,
        }
    }

    fn inner(prefix: Vec<u8>, suffix: Vec<u8>) -> InnerOp {
        InnerOp {
            hash: 1,
            prefix,
            suffix,
        }
    }

    fn exist(key: &str, path: Vec<InnerOp>) -> ExistenceProof {
        ExistenceProof {
            key: key.as_bytes().to_vec(),
            value: b"v".to_vec(),
            leaf: Some(leaf_op()),
            path,
        }
    }

    fn root_of(ex: &ExistenceProof) -> Vec<u8> {
        ex.path.iter().fold(leaf_hash("k"), |child, op| {
            sha(&[op.prefix.as_slice(), &child, &op.suffix].concat())
        })
    }

    fn one(p: Proof) -> MerkleProof {
        MerkleProof {
            proofs: vec![CommitmentProof { proof: Some(p) }],
        }
    }

    fn key_path(key: &str) -> MerklePath {
        MerklePath {
            key_path: vec![key.to_owned()],
        }
    }

    /// Membership of `k` through `depth` inner nodes of a binary
    /// `[0, 1]` tree with 32-byte children.
    fn membership(s: &ProofSpec, depth: usize) -> Result<()> {
        let path = (0..depth).map(|_| inner(vec![1], vec![0; 32])).collect();
        let ex = exist("k", path);
        let root = root_of(&ex);
        verify_membership(
            &one(Proof::Exist(ex)),
            std::slice::from_ref(s),
            &root,
            &key_path("k"),
            b"v",
        )
    }

    /// Go: `MaxDepth == 0` means 128, checked even with `MinDepth == 0`.
    #[test]
    fn membership_max_depth_zero_means_128() {
        let s = spec(vec![0, 1], 32, 1, 1);
        assert!(membership(&s, 128).is_ok());
        let e = membership(&s, 129).unwrap_err();
        let want = errs::invalid_proof("");
        assert_eq!((e.codespace, e.code), (want.codespace, want.code));
    }

    /// Go: `MinDepth = 1, MaxDepth = 0` allows up to 128 inner nodes.
    #[test]
    fn membership_min_depth_one_max_depth_zero_accepts() {
        let mut s = spec(vec![0, 1], 32, 1, 1);
        s.min_depth = 1;
        membership(&s, 2).unwrap();
        s.min_depth = -1;
        membership(&s, 2).unwrap();
        s.min_depth = 3;
        assert!(membership(&s, 2).is_err());
    }

    /// Go adds `MaxPrefixLength` in 64-bit `int`: no overflow, accepted.
    #[test]
    fn membership_max_prefix_length_i32_max_accepts() {
        membership(&spec(vec![0, 1], 32, 1, i32::MAX), 2).unwrap();
    }

    /// Go: an empty `ChildOrder` gives `maxLeftChildBytes = -ChildSize`, so
    /// every inner node is "too long" (an error, not a panic).
    #[test]
    fn membership_empty_child_order_rejects() {
        assert!(membership(&spec(vec![], 32, 1, 1), 2).is_err());
    }

    /// Go compares `len(prefix)` with a negative `MinPrefixLength` as `int`.
    #[test]
    fn membership_negative_min_prefix_length_accepts() {
        membership(&spec(vec![0, 1], 32, -1, 1), 2).unwrap();
    }

    fn non_membership(s: &ProofSpec, np: NonExistenceProof, root: &[u8]) -> Result<()> {
        use prost::Message;
        let proof = one(Proof::Nonexist(np));
        sdk::error::recover(|| {
            verify_non_membership(
                &proof,
                std::slice::from_ref(s),
                root,
                &key_path("b"),
                &proof.encode_to_vec(),
            )
        })
    }

    /// Go places branch `b` at `ChildOrder` position `getPosition(b)`:
    /// with `[1, 0]` branch 0 is the right-hand child.
    #[test]
    fn non_membership_child_order_1_0_neighbors_accept() {
        let s = spec(vec![1, 0], 32, 1, 1);
        let (l, r) = (leaf_hash("a"), leaf_hash("c"));
        let root = sha(&[&[1u8][..], &r, &l].concat());
        let np = NonExistenceProof {
            key: b"b".to_vec(),
            left: Some(exist("a", vec![inner([&[1u8][..], &r].concat(), vec![])])),
            right: Some(exist("c", vec![inner(vec![1], l)])),
        };
        non_membership(&s, np, &root).unwrap();
    }

    /// Go `isLeftStep` panics when a node's padding fits no branch.
    #[test]
    fn non_membership_padding_mismatch_is_go_panic() {
        let s = spec(vec![0, 1], 32, 1, 1);
        let (l, r) = (leaf_hash("a"), leaf_hash("c"));
        let root = sha(&[&[1u8][..], &l, &r, &[0u8; 32]].concat());
        let np = NonExistenceProof {
            key: b"b".to_vec(),
            left: Some(exist(
                "a",
                vec![inner(vec![1], [r.as_slice(), &[0u8; 32]].concat())],
            )),
            right: Some(exist(
                "c",
                vec![inner([&[1u8][..], &l].concat(), vec![0; 32])],
            )),
        };
        let e = non_membership(&s, np, &root).unwrap_err();
        assert!(e.is_panic(), "{e:?}");
    }

    /// Go `getPosition` panics: branch 0 is not in `ChildOrder`.
    #[test]
    fn non_membership_branch_not_in_order_is_go_panic() {
        let s = spec(vec![1, 2], 32, 1, 1);
        let np = NonExistenceProof {
            key: b"b".to_vec(),
            left: None,
            right: Some(exist("c", vec![])),
        };
        let e = non_membership(&s, np, &leaf_hash("c")).unwrap_err();
        assert!(e.is_panic(), "{e:?}");
    }

    /// Go `IsRightMost` with an empty `ChildOrder`: `getPosition(-1)` panics.
    #[test]
    fn non_membership_empty_order_right_most_is_go_panic() {
        let s = spec(vec![], 32, 1, 1);
        let np = NonExistenceProof {
            key: b"b".to_vec(),
            left: Some(exist("a", vec![])),
            right: None,
        };
        let e = non_membership(&s, np, &leaf_hash("a")).unwrap_err();
        assert!(e.is_panic(), "{e:?}");
    }

    /// Go dereferences a nil `InnerSpec` in `IsLeftMost`.
    #[test]
    fn non_membership_nil_inner_spec_is_go_panic() {
        let mut s = spec(vec![0, 1], 32, 1, 1);
        s.inner_spec = None;
        let np = NonExistenceProof {
            key: b"b".to_vec(),
            left: None,
            right: Some(exist("c", vec![])),
        };
        let e = non_membership(&s, np, &leaf_hash("c")).unwrap_err();
        assert!(e.is_panic(), "{e:?}");
    }

    /// Go `leftBranchesAreEmpty` slices `Prefix` up to its capacity: a
    /// decoded 1-byte prefix has capacity 8 and zero bytes past its length.
    #[test]
    fn non_membership_left_branches_read_within_capacity() {
        let mut s = spec(vec![1, 0], 1, 1, 1);
        if let Some(i) = s.inner_spec.as_mut() {
            i.empty_child = vec![0];
        }
        let r = leaf_hash("c");
        let root = sha(&[&[1u8][..], &r, &[7]].concat());
        let np = NonExistenceProof {
            key: b"b".to_vec(),
            left: None,
            right: Some(exist("c", vec![inner(vec![1], vec![7])])),
        };
        non_membership(&s, np, &root).unwrap();
    }

    /// Go decodes a repeated `prefix` field with `append(m.Prefix[:0], …)`:
    /// `[1, 9]` then `[1]` leaves `[1]` with `9` in the backing array, and
    /// `leftBranchesAreEmpty` reads it, so the right proof is not left-most.
    #[test]
    fn non_membership_reads_the_go_backing_array_of_a_repeated_prefix() {
        let varint = [&[0x78][..], &[0xff; 9], &[0x7f]].concat();
        // Tag `(2 << 3) | 2` with a bit that gogoproto's `int32` drops.
        let long_tag = [0x92, 0x80, 0x80, 0x80, 0x80, 0x01, 0x02, 1, 9];
        let short_tag = [0x12, 0x02, 1, 9];
        repeated_prefix_is_not_left_most(&short_tag, &[]);
        repeated_prefix_is_not_left_most(&short_tag, &varint);
        repeated_prefix_is_not_left_most(&short_tag, &[0x7b, 0x7c]);
        repeated_prefix_is_not_left_most(&long_tag, &[]);
    }

    /// `first_prefix` is the encoded first `prefix` field; `unknown` is an
    /// unknown field in the same `InnerOp`.
    fn repeated_prefix_is_not_left_most(first_prefix: &[u8], unknown: &[u8]) {
        use prost::Message;
        use prost::encoding::bytes::encode as field;
        let mut s = spec(vec![1, 0], 1, 1, 1);
        if let Some(i) = s.inner_spec.as_mut() {
            i.empty_child = vec![0];
        }
        let r = leaf_hash("c");
        let root = sha(&[&[1u8][..], &r, &[7]].concat());
        let mut op = [first_prefix, unknown].concat();
        inner(vec![1], vec![7]).encode(&mut op).unwrap();
        let mut ex = exist("c", vec![]).encode_to_vec();
        field(4, &op, &mut ex);
        let mut np = Vec::new();
        field(1, &b"b".to_vec(), &mut np);
        field(3, &ex, &mut np);
        let mut cp = Vec::new();
        field(2, &np, &mut cp);
        let mut raw = Vec::new();
        field(1, &cp, &mut raw);
        let proof = decode_proof(&raw).unwrap();
        let e = verify_non_membership(
            &proof,
            std::slice::from_ref(&s),
            &root,
            &key_path("b"),
            &raw,
        )
        .unwrap_err();
        assert!(e.log.contains("could not verify absence of key b"), "{e:?}");
    }

    /// Past the capacity Go panics (slice bounds out of range).
    #[test]
    fn non_membership_left_branches_past_capacity_is_go_panic() {
        let mut s = spec(vec![1, 0], 8, 8, 8);
        if let Some(i) = s.inner_spec.as_mut() {
            i.empty_child = vec![0; 8];
        }
        let r = leaf_hash("c");
        let prefix = vec![1, 0, 0, 0, 0, 0, 0, 0];
        let root = sha(&[prefix.as_slice(), &r, &[7; 8]].concat());
        let np = NonExistenceProof {
            key: b"b".to_vec(),
            left: None,
            right: Some(exist("c", vec![inner(prefix, vec![7; 8])])),
        };
        let e = non_membership(&s, np, &root).unwrap_err();
        assert!(e.is_panic(), "{e:?}");
    }
}
