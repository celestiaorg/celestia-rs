//! Go vectors (`conformance/consensusvectors/propagation`, celestia-core
//! v0.42.3 + klauspost/reedsolomon v1.14.2) and unit tests.

#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use ctypes::{BLOCK_PART_SIZE_BYTES, BitArray, PartSet, Proof};
use prost::Message as _;
use serde_json::Value;

use crate::erasure;
use crate::reactor::chunk_parts;
use crate::types::{
    CombinedPartSet, CompactBlock, Message, RecoveryPart, TxMetaData, UnmarshalledTx, txs_to_parts,
};

fn fixture() -> Value {
    let p = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../../conformance/fixtures/consensus/propagation.json"
    );
    serde_json::from_slice(&std::fs::read(p).unwrap()).unwrap()
}

fn data(seed: &str, n: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(n + 32);
    let mut h = hash::sha256(seed.as_bytes());
    while out.len() < n {
        out.extend_from_slice(&h);
        h = hash::sha256(&h);
    }
    out.truncate(n);
    out
}

fn s(v: &Value) -> &str {
    v.as_str().unwrap()
}

#[test]
fn erasure_matches_klauspost() {
    let doc = fixture();
    for c in doc["erasure"].as_array().unwrap() {
        let seed = s(&c["seed"]);
        let n = c["len"].as_u64().unwrap() as usize;
        let ops = PartSet::from_data(&data(seed, n), BLOCK_PART_SIZE_BYTES).unwrap();
        assert_eq!(
            u64::from(ops.total()),
            c["total"].as_u64().unwrap(),
            "{seed}"
        );
        assert_eq!(hex::encode(ops.hash()), s(&c["parts_hash"]), "{seed}");
        let (eps, last_len) = erasure::encode(&ops, BLOCK_PART_SIZE_BYTES).unwrap();
        assert_eq!(last_len as u64, c["last_len"].as_u64().unwrap(), "{seed}");
        assert_eq!(hex::encode(eps.hash()), s(&c["parity_root"]), "{seed}");
        for (i, want) in c["parity_sha256"].as_array().unwrap().iter().enumerate() {
            let got = hex::encode(hash::sha256(eps.get_part_bytes(i).unwrap()));
            assert_eq!(got, s(want), "{seed} parity {i}");
        }
        if let Some(leaves) = c["leaf_hashes"].as_array() {
            let total = ops.total() as usize;
            for (i, want) in leaves.iter().enumerate() {
                let p = if i < total {
                    ops.get_part(i)
                } else {
                    eps.get_part(i - total)
                };
                assert_eq!(hex::encode(p.unwrap().proof.leaf_hash), s(want));
            }
        }
        // Decode from the even original parts and the last parity parts.
        let total = ops.total() as usize;
        let mut o2 = PartSet::from_header(&ops.header(), BLOCK_PART_SIZE_BYTES);
        let mut e2 = PartSet::from_header(&eps.header(), BLOCK_PART_SIZE_BYTES);
        let mut have = 0;
        for i in (0..total).step_by(2) {
            o2.add_part(&ops.get_part(i).unwrap()).unwrap();
            have += 1;
        }
        for i in (0..total).rev() {
            if have >= total {
                break;
            }
            e2.add_part(&eps.get_part(i).unwrap()).unwrap();
            have += 1;
        }
        erasure::decode(&mut o2, &mut e2, last_len).unwrap();
        assert!(o2.is_complete(), "{seed}");
        assert!(e2.is_complete(), "{seed}");
        assert_eq!(hex::encode(o2.hash()), s(&c["decoded_root"]));
        assert_eq!(o2.get_bytes(), ops.get_bytes(), "{seed}");
    }
}

#[test]
fn compact_block_sign_bytes_and_signature() {
    let doc = fixture();
    let msgs = doc["messages"].as_array().unwrap();
    let cb_hex = msgs.iter().find(|m| m["name"] == "compact_block").unwrap();
    let Message::CompactBlock(cb) =
        Message::decode(&hex::decode(s(&cb_hex["hex"])).unwrap()).unwrap()
    else {
        panic!("not a compact block")
    };
    assert_eq!(hex::encode(cb.sign_bytes()), s(&doc["compact_block_sign"]));
    let raw = ctypes::canonical::raw_bytes_message_sign_bytes(
        "rs-chain",
        "compactBlock",
        &cb.sign_bytes(),
    )
    .unwrap();
    assert_eq!(hex::encode(&raw), s(&doc["compact_block_raw"]));
    let pk = crypto::ed25519::private_key_from_secret(s(&doc["privkey_secret"]).as_bytes());
    let pv = privval::FilePvKey::from_priv_key(pk).unwrap();
    assert_eq!(hex::encode(pv.pub_key), s(&doc["pubkey"]));
    let file_pv = privval::FilePv::new(pv, None, None);
    let sig = privval::PrivValidator::sign_raw_bytes(
        &file_pv,
        "rs-chain",
        "compactBlock",
        &cb.sign_bytes(),
    )
    .unwrap();
    assert_eq!(hex::encode(&sig), s(&doc["compact_block_sig"]));
    assert_eq!(cb.signature, sig);
}

#[test]
fn messages_roundtrip() {
    let doc = fixture();
    for m in doc["messages"].as_array().unwrap() {
        let bz = hex::decode(s(&m["hex"])).unwrap();
        let msg = Message::decode(&bz).unwrap();
        assert_eq!(hex::encode(msg.encode()), s(&m["hex"]), "{}", m["name"]);
    }
}

#[test]
fn proofs_from_leaf_hashes_match_go() {
    let doc = fixture();
    let leaves: Vec<Vec<u8>> = (0..5).map(|i| data(&format!("l{i}"), 32)).collect();
    let (root, proofs) = ctypes::merkle_proof::proofs_from_leaf_hashes(&leaves);
    assert_eq!(hex::encode(root), s(&doc["leaf_root"]));
    for (p, want) in proofs.iter().zip(doc["leaf_proofs"].as_array().unwrap()) {
        assert_eq!(hex::encode(p.to_proto().encode_to_vec()), s(want));
    }
}

#[test]
fn txs_to_parts_matches_go() {
    let doc = fixture();
    let blob = data("ttp", 65536 + 5000);
    let mk = |st: u32, en: u32| UnmarshalledTx {
        meta: TxMetaData {
            hash: data("x", 32),
            start: st,
            end: en,
        },
        tx_bytes: blob[st as usize..en as usize].to_vec(),
    };
    let mut txs = vec![mk(40000, 65536 + 5000), mk(0, 40000)];
    let parts = txs_to_parts(&mut txs, 2, BLOCK_PART_SIZE_BYTES, 5000).unwrap();
    let want = doc["txs_to_parts"].as_array().unwrap();
    assert_eq!(parts.len(), want.len());
    for (p, w) in parts.iter().zip(want) {
        assert_eq!(u64::from(p.index), w["index"].as_u64().unwrap());
        assert_eq!(p.bytes.len() as u64, w["len"].as_u64().unwrap());
        assert_eq!(hex::encode(hash::sha256(&p.bytes)), s(&w["sha256"]));
    }
    let mut one = vec![mk(40000, 65536 + 5000)];
    let idx: Vec<u64> = txs_to_parts(&mut one, 2, BLOCK_PART_SIZE_BYTES, 5000)
        .unwrap()
        .iter()
        .map(|p| u64::from(p.index))
        .collect();
    let want: Vec<u64> = doc["txs_to_parts_one_tx"]
        .as_array()
        .unwrap()
        .iter()
        .map(|v| v.as_u64().unwrap())
        .collect();
    assert_eq!(idx, want);
    let w = ctypes::proto::mempool::Txs {
        txs: vec![data("t", 100)],
    };
    assert_eq!(hex::encode(w.encode_to_vec()), s(&doc["mempool_txs_wrap"]));
}

#[test]
fn compact_block_proofs_check_roots() {
    let ops = PartSet::from_data(&data("cb", 3 * 65536 + 10), BLOCK_PART_SIZE_BYTES).unwrap();
    let (eps, last_len) = erasure::encode(&ops, BLOCK_PART_SIZE_BYTES).unwrap();
    let mut hashes = Vec::new();
    for ps in [&ops, &eps] {
        for i in 0..ps.total() as usize {
            hashes.push(ps.get_part(i).unwrap().proof.leaf_hash);
        }
    }
    let mut cb = CompactBlock {
        bp_hash: eps.hash().to_vec(),
        last_len: last_len as u32,
        parts_hashes: hashes,
        ..CompactBlock::default()
    };
    cb.proposal.block_id.part_set_header = ops.header();
    let proofs = cb.proofs().unwrap();
    assert_eq!(proofs.len(), 8);
    let p3: &Proof = &proofs[3];
    assert_eq!(*p3, ops.get_part(3).unwrap().proof);
    assert_eq!(proofs[5], eps.get_part(1).unwrap().proof);
    cb.bp_hash = vec![0; 32];
    let cb2 = CompactBlock {
        proposal: cb.proposal.clone(),
        bp_hash: vec![0; 32],
        parts_hashes: cb.parts_hashes.clone(),
        ..CompactBlock::default()
    };
    assert!(cb2.proofs().is_err());
}

#[test]
fn chunk_parts_like_go() {
    let mut p = BitArray::new(10);
    p.fill();
    let c = chunk_parts(&p, 3, 1);
    assert_eq!(c[0].true_indices(), vec![0, 1, 2, 3]);
    assert_eq!(c[1].true_indices(), vec![4, 5, 6, 7]);
    assert_eq!(c[2].true_indices(), vec![8, 9]);
    let c = chunk_parts(&p, 0, 1);
    assert_eq!(c[0].true_indices().len(), 10);
    assert_eq!(crate::concurrent_request_limit(3, 8), 4);
    assert_eq!(crate::req_limit(4), 9);
    assert_eq!(crate::req_limit(100), 1);
    assert_eq!(crate::count_remaining_parts(8, 3), 1);
    assert_eq!(crate::count_remaining_parts(8, 5), 0);
}

#[test]
fn request_timeout_is_go_s() {
    // celestia-core v0.43: RequestTimeout = 2*RetryTime - RetryTime/2.
    use crate::reactor::{REQUEST_TIMEOUT, RETRY_TIME};
    assert_eq!(
        Some(REQUEST_TIMEOUT),
        (RETRY_TIME * 2).checked_sub(RETRY_TIME / 2)
    );
}

/// Parity parts that are not the erasure code of the original parts make
/// the decode fail. After the fall back, the parity parts are gone, no
/// parity part is taken, and every missing original part counts as
/// missing (celestia-core v0.42.11 `FallBackToOriginals`, `TakesPart`).
#[test]
fn failed_decode_falls_back_to_originals() {
    let n = 4usize;
    let len = (n - 1) * BLOCK_PART_SIZE_BYTES as usize + 1000;
    let original = PartSet::from_data(&data("block", len), BLOCK_PART_SIZE_BYTES).unwrap();
    let other = PartSet::from_data(&data("other", len), BLOCK_PART_SIZE_BYTES).unwrap();
    let (_, last_len) = erasure::encode(&original, BLOCK_PART_SIZE_BYTES).unwrap();
    let (wrong_parity, _) = erasure::encode(&other, BLOCK_PART_SIZE_BYTES).unwrap();
    let mut cb = CompactBlock {
        bp_hash: wrong_parity.hash().to_vec(),
        last_len: u32::try_from(last_len).unwrap(),
        ..CompactBlock::default()
    };
    cb.proposal.block_id.part_set_header = original.header();

    let mut set = CombinedPartSet::from_compact_block(&cb);
    let add = |set: &mut CombinedPartSet, index: usize| {
        let part = if index < n {
            original.get_part(index).unwrap()
        } else {
            wrong_parity.get_part(index - n).unwrap()
        };
        let rp = RecoveryPart {
            height: 0,
            round: 0,
            index: u32::try_from(index).unwrap(),
            data: part.bytes,
            proof: None,
        };
        set.add_part(&rp, part.proof)
    };
    for index in [0, 4, 5, 7] {
        assert!(add(&mut set, index).unwrap());
    }
    assert!(set.can_decode());
    assert!(set.decode().is_err());

    set.fall_back_to_originals();
    assert_eq!(set.bit_array().true_indices(), vec![0]);
    assert_eq!(set.parity().count(), 0);
    assert_eq!(set.parity().total(), 0);
    assert_eq!(set.total(), 8);
    assert_eq!(
        crate::count_remaining_parts(set.total() as usize, set.bit_array().count()),
        3
    );
    assert!(!set.can_decode());
    assert!(set.takes_part(3));
    assert!(!set.takes_part(4));

    assert!(!add(&mut set, 6).unwrap(), "a parity part is not added");
    for index in 1..n {
        assert!(add(&mut set, index).unwrap());
    }
    assert!(set.is_complete());
}

/// A set without parity, like the one of a commitment, takes only
/// original parts (celestia-core v0.42.11 `TakesPart`, `AddPart`).
#[test]
fn a_set_without_parity_takes_only_original_parts() {
    let n = 4usize;
    let len = (n - 1) * BLOCK_PART_SIZE_BYTES as usize + 1000;
    let original = PartSet::from_data(&data("block", len), BLOCK_PART_SIZE_BYTES).unwrap();
    let (parity, _) = erasure::encode(&original, BLOCK_PART_SIZE_BYTES).unwrap();
    let mut set = CombinedPartSet::from_original(
        PartSet::from_header(&original.header(), BLOCK_PART_SIZE_BYTES),
        true,
    );
    assert!(set.takes_part(n - 1));
    assert!(!set.takes_part(n));
    let part = parity.get_part(0).unwrap();
    let rp = RecoveryPart {
        height: 0,
        round: 0,
        index: u32::try_from(n).unwrap(),
        data: part.bytes,
        proof: None,
    };
    assert_eq!(set.add_part(&rp, part.proof), Ok(false));
    assert!(set.bit_array().true_indices().is_empty());
}
