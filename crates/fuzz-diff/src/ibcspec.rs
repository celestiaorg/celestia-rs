//! Proof specs other than the SDK ones, and proofs crafted for them, for
//! the light-client catalogue ([`crate::ibcclient`]).
//!
//! A 07-tendermint client verifies the counterparty's store with the proof
//! specs of its client state. The mock counterparty ([`crate::ibcmock`])
//! has an IAVL store, so its proofs fit only the SDK specs. Here a
//! dedicated client of a synthetic chain gets one of the [`Spec`]s below as
//! its first proof spec (the second stays the Tendermint spec of the
//! multistore). Each proof it verifies is crafted for that spec: the
//! store-level `CommitmentProof` (with any leaf and inner ops), then an
//! existence proof of key `ibc` whose value is the store root. The update
//! header sent with the proof carries the root of that second proof as its
//! app hash, so each proof height commits to exactly one crafted proof.
//!
//! A non-existence proof needs no store either: Go calculates the subroot
//! from the proof's own neighbour (`merkle.go` `VerifyNonMembership`), so
//! a neighbour path reaches the spec's padding and empty-child checks
//! (`ics23` `IsLeftMost`, `IsRightMost`, `IsLeftNeighbor`) for any spec.

use celestia_proto::ibc::core::commitment::v1::MerkleProof;
use ics23::commitment_proof::Proof;
use ics23::{
    CommitmentProof, ExistenceProof, HostFunctionsManager, InnerOp, InnerSpec, LeafOp,
    NonExistenceProof, ProofSpec,
};
use prost::Message as _;

const NO_HASH: i32 = 0;
const SHA256: i32 = 1;
const SHA512: i32 = 2;
const NO_PREFIX: i32 = 0;

/// The first proof spec of a dedicated client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Spec {
    /// The SDK specs (IAVL, Tendermint).
    Sdk,
    /// The Tendermint spec with a 32-byte zero empty child and keys
    /// prehashed before comparison (a no-op hash).
    Main,
    /// The Tendermint spec with `min_depth` 1.
    MinDepth1,
    /// The Tendermint spec with `max_depth` 1.
    MaxDepth1,
    /// The Tendermint spec with inner `child_size` 20.
    InnerCs20,
    /// The Tendermint spec with inner `child_size` 0.
    InnerCs0,
    /// The IAVL spec with inner hash SHA-512.
    IavlInnerSha512,
    /// The IAVL spec with inner `child_size` 32.
    IavlCs32,
    /// The IAVL spec with inner `max_prefix_length` 13.
    IavlMax13,
    /// The IAVL spec with leaf hash SHA-512.
    IavlLeafSha512,
    /// The IAVL spec with leaf `prehash_key` SHA-256.
    IavlLeafPrehashKey,
    /// The IAVL spec with leaf `prehash_value` NO_HASH.
    IavlLeafPrehashValue,
    /// The IAVL spec with leaf length NO_PREFIX.
    IavlLeafNoLength,
    /// The Tendermint spec without a leaf spec.
    NoLeaf,
    /// The Tendermint spec without an inner spec (its leaf spec is the
    /// IAVL one).
    NoInner,
    /// The Tendermint spec with child order `[1, 0]` and
    /// `max_prefix_length` 40.
    Order10,
    /// The Tendermint spec with no child order and `max_prefix_length` 100.
    NoOrder,
}

fn with_inner(mut spec: ProofSpec, edit: impl FnOnce(&mut InnerSpec)) -> ProofSpec {
    if let Some(inner) = spec.inner_spec.as_mut() {
        edit(inner);
    }
    spec
}

fn with_leaf(mut spec: ProofSpec, edit: impl FnOnce(&mut LeafOp)) -> ProofSpec {
    if let Some(leaf) = spec.leaf_spec.as_mut() {
        edit(leaf);
    }
    spec
}

impl Spec {
    /// The first proof spec.
    #[must_use]
    pub fn proof_spec(self) -> ProofSpec {
        let tm = ics23::tendermint_spec;
        let iavl = ics23::iavl_spec;
        match self {
            Self::Sdk => iavl(),
            Self::Main => ProofSpec {
                prehash_key_before_comparison: true,
                ..with_inner(tm(), |i| i.empty_child = vec![0; 32])
            },
            Self::MinDepth1 => ProofSpec {
                min_depth: 1,
                ..tm()
            },
            Self::MaxDepth1 => ProofSpec {
                max_depth: 1,
                ..tm()
            },
            Self::InnerCs20 => with_inner(tm(), |i| i.child_size = 20),
            Self::InnerCs0 => with_inner(tm(), |i| i.child_size = 0),
            Self::IavlInnerSha512 => with_inner(iavl(), |i| i.hash = SHA512),
            Self::IavlCs32 => with_inner(iavl(), |i| i.child_size = 32),
            Self::IavlMax13 => with_inner(iavl(), |i| i.max_prefix_length = 13),
            Self::IavlLeafSha512 => with_leaf(iavl(), |l| l.hash = SHA512),
            Self::IavlLeafPrehashKey => with_leaf(iavl(), |l| l.prehash_key = SHA256),
            Self::IavlLeafPrehashValue => with_leaf(iavl(), |l| l.prehash_value = NO_HASH),
            Self::IavlLeafNoLength => with_leaf(iavl(), |l| l.length = NO_PREFIX),
            Self::NoLeaf => ProofSpec {
                leaf_spec: None,
                ..tm()
            },
            Self::NoInner => ProofSpec {
                inner_spec: None,
                ..tm()
            },
            Self::Order10 => with_inner(tm(), |i| {
                i.child_order = vec![1, 0];
                i.max_prefix_length = 40;
            }),
            Self::NoOrder => with_inner(tm(), |i| {
                i.child_order = Vec::new();
                i.max_prefix_length = 100;
            }),
        }
    }

    /// The client state's proof specs: this spec, then the Tendermint one.
    #[must_use]
    pub fn specs(self) -> Vec<ProofSpec> {
        match self {
            Self::Sdk => x_ibc::commitment::sdk_specs(),
            _ => vec![self.proof_spec(), ics23::tendermint_spec()],
        }
    }

    /// The leaf op of a proof for this spec (the Tendermint one if it has
    /// none).
    fn leaf(self) -> LeafOp {
        self.proof_spec()
            .leaf_spec
            .unwrap_or_else(|| ics23::tendermint_spec().leaf_spec.unwrap_or_default())
    }

    /// An inner op that passes this spec's inner check (as far as its
    /// spec allows): the hash of the spec, a prefix of its minimum length
    /// (at least one byte) and one child of suffix.
    fn inner(self) -> InnerOp {
        let inner = self
            .proof_spec()
            .inner_spec
            .unwrap_or_else(|| ics23::tendermint_spec().inner_spec.unwrap_or_default());
        let plen = usize::try_from(inner.min_prefix_length.max(1)).unwrap_or(1);
        let cs = usize::try_from(inner.child_size.max(0)).unwrap_or(0);
        InnerOp {
            hash: inner.hash,
            prefix: vec![1; plen],
            suffix: vec![2; cs],
        }
    }
}

/// `ExistenceProof.Calculate()` (no spec).
#[must_use]
pub fn root(p: &ExistenceProof) -> Vec<u8> {
    ics23::calculate_existence_root::<HostFunctionsManager>(p).unwrap_or_default()
}

/// An existence proof of `key` and `value` for `spec` with `depth` inner
/// ops.
#[must_use]
pub fn exist(spec: Spec, key: &[u8], value: &[u8], depth: usize) -> ExistenceProof {
    ExistenceProof {
        key: key.to_vec(),
        value: value.to_vec(),
        leaf: Some(spec.leaf()),
        path: vec![spec.inner(); depth],
    }
}

/// The encoded `MerkleProof` of a store-level proof `p0` (under the
/// prefix `ibc`) and the app hash it proves against.
#[must_use]
pub fn chained(p0: CommitmentProof) -> (Vec<u8>, Vec<u8>) {
    let subroot = match &p0.proof {
        Some(Proof::Exist(e)) => root(e),
        Some(Proof::Nonexist(n)) => n
            .left
            .as_ref()
            .or(n.right.as_ref())
            .map(root)
            .unwrap_or_default(),
        _ => Vec::new(),
    };
    let p1 = ExistenceProof {
        key: b"ibc".to_vec(),
        value: subroot,
        leaf: ics23::tendermint_spec().leaf_spec,
        path: Vec::new(),
    };
    let app = root(&p1);
    let proof = MerkleProof {
        proofs: vec![
            p0,
            CommitmentProof {
                proof: Some(Proof::Exist(p1)),
            },
        ],
    };
    (proof.encode_to_vec(), app)
}

/// A membership `MerkleProof` of `key` = `value` and its app hash.
#[must_use]
pub fn membership(spec: Spec, key: &str, value: &[u8], depth: usize) -> (Vec<u8>, Vec<u8>) {
    chained(CommitmentProof {
        proof: Some(Proof::Exist(exist(spec, key.as_bytes(), value, depth))),
    })
}

/// The one inner op of a neighbour's path (`ics23` padding terms for the
/// Tendermint spec: a left child has a one-byte prefix and the sibling as
/// suffix, a right child the sibling after the prefix byte).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Step {
    /// No inner op: the neighbour is the root.
    Flat,
    /// A left child; its sibling is 32 bytes of this value.
    Left(u8),
    /// A right child; its sibling is 32 bytes of this value.
    Right(u8),
    /// A five-byte prefix and no suffix: the padding of no branch.
    Weird,
    /// A 33-byte prefix and a 32-byte suffix: under child order `[1, 0]`
    /// branch 1, whose left branch is read past the prefix's capacity.
    PastCap,
    /// A one-byte prefix and a 32-byte suffix: under child order `[1, 0]`
    /// branch 1, with fewer prefix bytes than its left branches.
    ShortPrefix,
    /// A 33-byte prefix and no suffix: under child order `[1, 0]` branch
    /// 0, whose suffix is shorter than its right branches.
    Branch0,
}

impl Step {
    fn ops(self) -> Vec<InnerOp> {
        let op = |prefix: Vec<u8>, suffix: Vec<u8>| InnerOp {
            hash: SHA256,
            prefix,
            suffix,
        };
        let long = [vec![1], vec![7; 32]].concat();
        match self {
            Self::Flat => Vec::new(),
            Self::Left(b) => vec![op(vec![1], vec![b; 32])],
            Self::Right(b) => vec![op([vec![1], vec![b; 32]].concat(), Vec::new())],
            Self::Weird => vec![op(vec![1, 2, 3, 4, 5], Vec::new())],
            Self::PastCap => vec![op(long, vec![9; 32])],
            Self::ShortPrefix => vec![op(vec![1], vec![9; 32])],
            Self::Branch0 => vec![op(long, Vec::new())],
        }
    }
}

/// A non-existence proof of a key between [`LEFT`] and [`RIGHT`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nx {
    /// Only the right neighbour ([`RIGHT`]), with this path.
    RightOnly(Step),
    /// Only the left neighbour ([`LEFT`]), with this path.
    LeftOnly(Step),
    /// Both neighbours, the two leaves of one inner node.
    TwoLeaf,
}

/// The left neighbour's key (below every receipt key).
pub const LEFT: &[u8] = b"afuzz";
/// The right neighbour's key (above every receipt key).
pub const RIGHT: &[u8] = b"zzfuzz";

/// A non-membership `MerkleProof` of `key` for `spec` and its app hash.
#[must_use]
pub fn non_membership(spec: Spec, key: &str, nx: Nx) -> (Vec<u8>, Vec<u8>) {
    let neighbour = |k: &[u8], path: Vec<InnerOp>| ExistenceProof {
        key: k.to_vec(),
        value: b"v".to_vec(),
        leaf: Some(spec.leaf()),
        path,
    };
    let (left, right) = match nx {
        Nx::RightOnly(s) => (None, Some(neighbour(RIGHT, s.ops()))),
        Nx::LeftOnly(s) => (Some(neighbour(LEFT, s.ops())), None),
        Nx::TwoLeaf => {
            let lh = root(&neighbour(LEFT, Vec::new()));
            let rh = root(&neighbour(RIGHT, Vec::new()));
            let op = |prefix: Vec<u8>, suffix: Vec<u8>| InnerOp {
                hash: SHA256,
                prefix,
                suffix,
            };
            (
                Some(neighbour(LEFT, vec![op(vec![1], rh)])),
                Some(neighbour(
                    RIGHT,
                    vec![op([vec![1], lh].concat(), Vec::new())],
                )),
            )
        }
    };
    chained(CommitmentProof {
        proof: Some(Proof::Nonexist(NonExistenceProof {
            key: key.as_bytes().to_vec(),
            left,
            right,
        })),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use celestia_proto::ibc::core::commitment::v1::MerklePath;

    fn path(key: &str) -> MerklePath {
        MerklePath {
            key_path: vec!["ibc".into(), key.into()],
        }
    }

    fn verify_member(spec: Spec, depth: usize) -> Result<(), String> {
        let (proof, app) = membership(spec, "connections/connection-0", b"end", depth);
        let decoded = x_ibc::commitment::decode_proof(&proof).map_err(|e| e.log)?;
        x_ibc::commitment::verify_membership(
            &decoded,
            &spec.specs(),
            &app,
            &path("connections/connection-0"),
            b"end",
        )
        .map_err(|e| e.log)
    }

    fn verify_absent(spec: Spec, nx: Nx) -> Result<(), String> {
        let key = "receipts/ports/transfer/channels/channel-900/sequences/1";
        let (proof, app) = non_membership(spec, key, nx);
        let decoded = x_ibc::commitment::decode_proof(&proof).map_err(|e| e.log)?;
        x_ibc::commitment::verify_non_membership(&decoded, &spec.specs(), &app, &path(key), &proof)
            .map_err(|e| e.log)
    }

    /// Each membership case proves (or is rejected) as the catalogue
    /// requires of Go.
    #[test]
    fn crafted_membership_proofs_verify_as_required() {
        use Spec as S;
        for (spec, depth, ok) in [
            (S::Main, 0, true),
            (S::MinDepth1, 0, false),
            (S::MinDepth1, 1, true),
            (S::MaxDepth1, 2, false),
            (S::MaxDepth1, 1, true),
            (S::InnerCs20, 1, true),
            (S::InnerCs0, 1, false),
            (S::IavlInnerSha512, 0, true),
            (S::IavlInnerSha512, 1, false),
            (S::IavlCs32, 0, true),
            (S::IavlMax13, 0, true),
            (S::IavlLeafSha512, 0, true),
            (S::IavlLeafPrehashKey, 0, true),
            (S::IavlLeafPrehashValue, 0, true),
            (S::IavlLeafNoLength, 0, true),
            (S::NoLeaf, 0, false),
            (S::NoInner, 0, true),
            (S::NoInner, 1, false),
            (S::Order10, 0, true),
            (S::NoOrder, 0, true),
        ] {
            let r = verify_member(spec, depth);
            assert_eq!(r.is_ok(), ok, "{spec:?} depth {depth}: {r:?}");
        }
    }

    /// Each non-membership case proves (or is rejected) as the catalogue
    /// requires of Go.
    #[test]
    fn crafted_non_membership_proofs_verify_as_required() {
        use Nx::{LeftOnly as L, RightOnly as R};
        use Step as St;
        for (spec, nx, ok) in [
            (Spec::Main, R(St::Left(0xaa)), true),
            (Spec::Main, R(St::Right(0)), true),
            (Spec::Main, R(St::Right(0xaa)), false),
            (Spec::Main, R(St::Weird), false),
            (Spec::Main, L(St::Right(0xaa)), true),
            (Spec::Main, L(St::Left(0)), true),
            (Spec::Main, L(St::Left(0xaa)), false),
            (Spec::Main, L(St::Weird), false),
            (Spec::Main, Nx::TwoLeaf, true),
            (Spec::Order10, R(St::PastCap), false),
            (Spec::Order10, R(St::ShortPrefix), false),
            (Spec::Order10, L(St::Branch0), false),
            (Spec::Order10, Nx::TwoLeaf, false),
            (Spec::NoOrder, R(St::Flat), false),
            (Spec::NoOrder, L(St::Flat), false),
            (Spec::NoInner, R(St::Flat), false),
        ] {
            let r = verify_absent(spec, nx);
            assert_eq!(r.is_ok(), ok, "{spec:?} {nx:?}: {r:?}");
        }
    }

    /// The panicking cases are Go panics (recovered), not plain errors.
    #[test]
    fn spec_shape_failures_are_go_panics() {
        let key = "receipts/ports/transfer/channels/channel-900/sequences/1";
        for (spec, nx, text) in [
            (
                Spec::Order10,
                Nx::RightOnly(Step::PastCap),
                "slice bounds out of range",
            ),
            (
                Spec::NoOrder,
                Nx::RightOnly(Step::Flat),
                "invalid branch: 0",
            ),
            (
                Spec::NoOrder,
                Nx::LeftOnly(Step::Flat),
                "invalid branch: -1",
            ),
            (Spec::NoInner, Nx::RightOnly(Step::Flat), "nil pointer"),
        ] {
            let (proof, app) = non_membership(spec, key, nx);
            let decoded = x_ibc::commitment::decode_proof(&proof).unwrap();
            let e = x_ibc::commitment::verify_non_membership(
                &decoded,
                &spec.specs(),
                &app,
                &path(key),
                &proof,
            )
            .unwrap_err();
            assert!(
                e.is_panic() && e.log.contains(text),
                "{spec:?} {nx:?}: {e:?}"
            );
        }
    }
}
