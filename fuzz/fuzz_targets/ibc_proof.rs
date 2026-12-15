//! IBC ICS-23 proof verification (`core/23-commitment`). A relayer picks
//! the proof bytes of every packet, acknowledgement, timeout and handshake
//! message, and also the proof specs (they are part of the client state
//! that `MsgCreateClient` stores). Verification runs inside transaction
//! execution, so a panic here stops block processing.
//!
//! Input: `[mode, body...]`.
//!
//! - `mode` even: `body` is a protobuf [`Hostile`] message: proof bytes,
//!   proof specs, root, path and value as an attacker sends them.
//! - `mode` odd: `body` describes a store (`[probe key, entries...]`). The
//!   harness commits it, takes the two-level proof (IAVL store, then the
//!   multistore) for the probe key and verifies it.
//!
//! Checked beyond "does not panic":
//! - a proof this node generates verifies (membership for a stored key,
//!   non-membership for an absent one), also after an encode / decode;
//! - the same proof does not verify for another value, another key or the
//!   opposite claim;
//! - no hostile proof verifies both a value and the same value with one
//!   bit changed, and none verifies membership and non-membership.
#![no_main]

use celestia_proto::ibc::core::commitment::v1::{MerklePath, MerkleProof};
use libfuzzer_sys::fuzz_target;
use multistore::{Store, StoreKind};
use prost::Message as _;
use x_ibc::commitment::{decode_proof, sdk_specs, verify_membership, verify_non_membership};

/// Everything a relayer controls in one proof check.
#[derive(Clone, PartialEq, prost::Message)]
struct Hostile {
    /// `MerkleProof` bytes (for example `MsgRecvPacket.proof_commitment`).
    #[prost(bytes = "vec", tag = "1")]
    proof: Vec<u8>,
    /// Proof specs of the client state.
    #[prost(message, repeated, tag = "2")]
    specs: Vec<ics23::ProofSpec>,
    /// Consensus state root.
    #[prost(bytes = "vec", tag = "3")]
    root: Vec<u8>,
    /// Merkle path (Go strings: any bytes).
    #[prost(bytes = "vec", repeated, tag = "4")]
    path: Vec<Vec<u8>>,
    /// Value (empty: also try non-membership only).
    #[prost(bytes = "vec", tag = "5")]
    value: Vec<u8>,
    /// One byte per spec: 0 IAVL, 1 Tendermint, 2 SMT, other: the next of
    /// `specs`. Empty: `specs` as they are.
    #[prost(bytes = "vec", tag = "6")]
    spec_kinds: Vec<u8>,
}

fn path(keys: &[Vec<u8>]) -> MerklePath {
    MerklePath {
        key_path: keys
            .iter()
            .map(|k| gostr::from_go_bytes(k).into_owned())
            .collect(),
    }
}

fn hostile(body: &[u8]) {
    let Ok(input) = Hostile::decode(body) else {
        return;
    };
    let Ok(proof) = decode_proof(&input.proof) else {
        return;
    };
    let mut own = input.specs.into_iter();
    let specs: Vec<ics23::ProofSpec> = if input.spec_kinds.is_empty() {
        own.collect()
    } else {
        input
            .spec_kinds
            .iter()
            .filter_map(|kind| match kind {
                0 => Some(ics23::iavl_spec()),
                1 => Some(ics23::tendermint_spec()),
                2 => Some(ics23::smt_spec()),
                _ => own.next(),
            })
            .collect()
    };
    let path = path(&input.path);
    let member = verify_membership(&proof, &specs, &input.root, &path, &input.value).is_ok();
    let absent = verify_non_membership(&proof, &specs, &input.root, &path, &input.proof).is_ok();
    assert!(!(member && absent), "proof verifies presence and absence");
    if member {
        let mut other = input.value.clone();
        *other.last_mut().expect("membership needs a value") ^= 1;
        assert!(
            verify_membership(&proof, &specs, &input.root, &path, &other).is_err(),
            "proof verifies two values"
        );
    }
}

/// `[len, bytes...]` with a length of 1 to `max`.
fn take<'a>(rest: &mut &'a [u8], max: usize) -> Option<&'a [u8]> {
    let (&n, tail) = rest.split_first()?;
    let n = usize::from(n) % max + 1;
    if tail.len() < n {
        return None;
    }
    let (head, tail) = tail.split_at(n);
    *rest = tail;
    Some(head)
}

const STORE: &str = "ibc";

fn generated(mut body: &[u8]) -> Option<()> {
    let probe = take(&mut body, 12)?.to_vec();
    let mut store = Store::new();
    for name in ["bank", STORE, "transfer"] {
        store.mount_store(name, StoreKind::Iavl).ok()?;
    }
    let mut stored = None;
    for _ in 0..64 {
        let Some(key) = take(&mut body, 12) else {
            break;
        };
        let Some(value) = take(&mut body, 24) else {
            break;
        };
        if key == probe {
            stored = Some(value.to_vec());
        }
        let kv = store.get_store_mut(STORE).expect("mounted");
        kv.set(key.to_vec(), value.to_vec()).expect("set");
    }
    let root = store.commit().expect("commit").hash;
    let tree = store.get_store(STORE).expect("mounted").tree();
    // An empty tree has no proof.
    let iavl_proof = tree.get_with_proof(&probe).expect("proof")?;
    let [op] = iavl_proof.ops() else {
        panic!("one IAVL proof op expected");
    };
    let store_op = store
        .last_commit_info()
        .expect("committed")
        .proof_op(STORE)
        .expect("store proof");
    let proof = MerkleProof {
        proofs: vec![
            ics23::CommitmentProof::decode(op.data()).expect("own IAVL proof"),
            ics23::CommitmentProof::decode(store_op.data.as_slice()).expect("own store proof"),
        ],
    };
    // As a relayer submits it.
    let raw = proof.encode_to_vec();
    let decoded = decode_proof(&raw).expect("own proof decodes");
    assert_eq!(decoded, proof);
    let specs = sdk_specs();
    let keys = path(&[STORE.as_bytes().to_vec(), probe.clone()]);
    let mut other_key = probe.clone();
    other_key[0] ^= 1;
    let other_keys = path(&[STORE.as_bytes().to_vec(), other_key]);

    if let Some(value) = stored {
        verify_membership(&proof, &specs, root.as_slice(), &keys, &value)
            .expect("own membership proof verifies");
        let mut other = value.clone();
        other[0] ^= 1;
        assert!(verify_membership(&proof, &specs, root.as_slice(), &keys, &other).is_err());
        assert!(verify_membership(&proof, &specs, root.as_slice(), &other_keys, &value).is_err());
        assert!(verify_non_membership(&proof, &specs, root.as_slice(), &keys, &raw).is_err());
        let mut other_root = root.to_vec();
        other_root[0] ^= 1;
        assert!(verify_membership(&proof, &specs, &other_root, &keys, &value).is_err());
    } else {
        verify_non_membership(&proof, &specs, root.as_slice(), &keys, &raw)
            .expect("own non-membership proof verifies");
        assert!(verify_membership(&proof, &specs, root.as_slice(), &keys, b"v").is_err());
    }
    Some(())
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, body)) = data.split_first() else {
        return;
    };
    if mode & 1 == 0 {
        hostile(body);
    } else {
        let _ = generated(body);
    }
});
