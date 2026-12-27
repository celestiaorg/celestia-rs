//! Cosmos SDK ICS-23 proof operation primitives.
//!
//! See `docs/specs/m2/ics23-proofs.md` for the API contract.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod error;

use cosmos_sdk_proofs as shared;
pub use cosmos_sdk_proofs::{
    CommitmentProofKind, PROOF_OP_IAVL_COMMITMENT, PROOF_OP_SIMPLE_MERKLE_COMMITMENT,
    PROOF_OP_SMT_COMMITMENT, ProofOp, ProofOps, ProofSpec,
};
pub use error::{Error, Result};
pub use iavl::Hash;

/// The SDK proof with conversions for the local IAVL tree and error type.
#[derive(Clone)]
pub struct CommitmentProof(shared::CommitmentProof);

impl CommitmentProof {
    /// Decode ICS-23 `CommitmentProof` protobuf bytes.
    pub fn from_proto_bytes(bytes: Vec<u8>) -> Result<Self> {
        Ok(Self(shared::CommitmentProof::from_proto_bytes(bytes)?))
    }

    /// Wrap proof bytes from the local IAVL crate.
    pub fn from_iavl_proof(proof: &iavl::Proof) -> Result<Self> {
        let [op] = proof.ops() else {
            return Err(Error::InvalidProof(
                "expected exactly one IAVL proof operation",
            ));
        };
        Self::from_proto_bytes(op.data().to_vec())
    }

    /// Return the original protobuf bytes for this proof.
    #[must_use]
    pub fn as_proto_bytes(&self) -> &[u8] {
        self.0.as_proto_bytes()
    }

    /// Return the high-level proof kind.
    #[must_use]
    pub fn kind(&self) -> CommitmentProofKind {
        self.0.kind()
    }

    /// Return the key this proof speaks about, when the proof kind has one.
    #[must_use]
    pub fn key(&self) -> &[u8] {
        self.0.key()
    }

    /// Return the proven value for membership proofs.
    #[must_use]
    pub fn value(&self) -> Option<&[u8]> {
        self.0.value()
    }

    /// Calculate the root represented by this proof.
    pub fn calculate_root(&self, spec: ProofSpec) -> Result<Hash> {
        self.0.calculate_root(spec).map_err(Error::from)
    }

    /// Verify membership against an expected root, key, and value.
    pub fn verify_membership(
        &self,
        spec: ProofSpec,
        root: Hash,
        key: &[u8],
        value: &[u8],
    ) -> Result<()> {
        self.0
            .verify_membership(spec, root, key, value)
            .map_err(Error::from)
    }

    /// Verify non-membership against an expected root and key.
    pub fn verify_non_membership(&self, spec: ProofSpec, root: Hash, key: &[u8]) -> Result<()> {
        self.0
            .verify_non_membership(spec, root, key)
            .map_err(Error::from)
    }
}

/// Opaque Cosmos SDK commitment proof operation.
#[derive(Clone)]
pub struct CommitmentOp {
    spec: ProofSpec,
    key: Vec<u8>,
    proof: CommitmentProof,
}

impl CommitmentOp {
    /// Create an IAVL commitment operation.
    #[must_use]
    pub fn new_iavl(key: Vec<u8>, proof: CommitmentProof) -> Self {
        Self {
            spec: ProofSpec::Iavl,
            key,
            proof,
        }
    }

    /// Create a simple Merkle commitment operation.
    #[must_use]
    pub fn new_simple_merkle(key: Vec<u8>, proof: CommitmentProof) -> Self {
        Self {
            spec: ProofSpec::Tendermint,
            key,
            proof,
        }
    }

    /// Create an SMT commitment operation.
    #[must_use]
    pub fn new_smt(key: Vec<u8>, proof: CommitmentProof) -> Self {
        Self {
            spec: ProofSpec::Smt,
            key,
            proof,
        }
    }

    /// Decode a commitment operation from a `CometBFT` proof op.
    pub fn from_proof_op(op: ProofOp) -> Result<Self> {
        let spec = shared::proof_op_spec(&op.field_type)?;
        if op.key.is_empty() {
            return Err(Error::EmptyKey);
        }
        let proof = CommitmentProof::from_proto_bytes(op.data)?;
        Ok(Self {
            spec,
            key: op.key,
            proof,
        })
    }

    /// Wrap proof bytes from the local IAVL crate as an SDK commitment op.
    pub fn from_iavl_proof(proof: &iavl::Proof) -> Result<Self> {
        let [op] = proof.ops() else {
            return Err(Error::InvalidProof(
                "expected exactly one IAVL proof operation",
            ));
        };
        if op.key().is_empty() {
            return Err(Error::EmptyKey);
        }
        Ok(Self::new_iavl(
            op.key().to_vec(),
            CommitmentProof::from_iavl_proof(proof)?,
        ))
    }

    /// Return the SDK proof operation type.
    #[must_use]
    pub fn field_type(&self) -> &'static str {
        shared::proof_op_type(self.spec)
    }

    /// Return the ICS-23 proof spec for this operation type.
    #[must_use]
    pub fn spec(&self) -> ProofSpec {
        self.spec
    }

    /// Return operation key bytes.
    #[must_use]
    pub fn key(&self) -> &[u8] {
        &self.key
    }

    /// Return the wrapped commitment proof.
    #[must_use]
    pub fn proof(&self) -> &CommitmentProof {
        &self.proof
    }

    /// Encode this operation as a `CometBFT` proof op.
    #[must_use]
    pub fn to_proof_op(&self) -> ProofOp {
        ProofOp {
            field_type: self.field_type().to_owned(),
            key: self.key.clone(),
            data: self.proof.as_proto_bytes().to_vec(),
        }
    }

    /// Run the operation and return the calculated root.
    pub fn run(&self, args: &[&[u8]]) -> Result<Vec<Hash>> {
        let root = self.proof.0.run(self.spec, &self.key, args)?;
        Ok(vec![root])
    }
}
