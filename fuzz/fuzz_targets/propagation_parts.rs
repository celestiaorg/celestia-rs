//! Block propagation: the recovery parts that peers send for a proposal,
//! and the erasure decoding of the block from any half of them.
//!
//! A proposal block of one to five 64 KiB parts is built once per shape,
//! with its parity parts and its compact block (the part hashes that the
//! proposer signs). The input then scripts what peers send for it: honest
//! parts, parts with changed bytes, parts under another index, parts of
//! another length, in any order, and when to try to decode. The harness
//! follows the reactor's `handle_recovery_part` and `try_decode`.
//!
//! A shape byte of 128 or more selects a large proposal instead, of 129
//! to 200 parts (8 to 13 MB). Above 256 parts in total the erasure code is
//! not the GF(2^8) code but leopard over GF(2^16) (`reed-solomon-simd`),
//! so these shapes run that encoder and decoder. For them an index has
//! two bytes, and an operation can add a run of honest parts (a start, a
//! step and a count), so that an input of a few bytes chooses which
//! parts the node has when it decodes.
//!
//! Input: `[shape, operations...]`, each operation `[op, arguments...]`.
//!
//! Checked beyond "does not panic":
//! - a part that is not the proposal's part of that index is never added;
//! - with half of the parts, decoding succeeds and gives the proposal's
//!   bytes and exactly its original and parity parts;
//! - the proofs that the compact block derives verify every part.
#![no_main]

use std::sync::OnceLock;

use ctypes::proto::propagation as pp;
use ctypes::{BLOCK_PART_SIZE_BYTES, BlockId, PartSet, Proposal, Time};
use libfuzzer_sys::fuzz_target;
use propagation::types::{CombinedPartSet, CompactBlock, RecoveryPart};

const MAX_PARTS: usize = 5;
const LAST_LENGTHS: [usize; 4] = [1, 777, 65_535, 65_536];
const MAX_OPS: usize = 48;
/// Original parts and last part length of the large shapes.
const LARGE: [(usize, usize); 4] = [(129, 65_536), (129, 777), (160, 65_535), (200, 1)];

struct Honest {
    data: Vec<u8>,
    /// Original parts, then parity parts.
    parts: Vec<Vec<u8>>,
    compact_block: pp::CompactBlock,
}

fn build(originals: usize, last_len: usize) -> Honest {
    let size = BLOCK_PART_SIZE_BYTES as usize;
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64 ^ (originals * 131 + last_len) as u64;
    let data: Vec<u8> = (0..(originals - 1) * size + last_len)
        .map(|_| {
            seed ^= seed << 13;
            seed ^= seed >> 7;
            seed ^= seed << 17;
            seed.to_le_bytes()[2]
        })
        .collect();
    let original = PartSet::from_data(&data, BLOCK_PART_SIZE_BYTES).expect("part set");
    let (parity, encoded_last_len) =
        propagation::erasure::encode(&original, BLOCK_PART_SIZE_BYTES).expect("encode");
    assert_eq!(encoded_last_len, last_len);
    let mut parts = Vec::new();
    let mut parts_hashes = Vec::new();
    for set in [&original, &parity] {
        for i in 0..originals {
            let part = set.get_part(i).expect("a complete part set");
            parts_hashes.push(part.proof.leaf_hash.clone());
            parts.push(part.bytes);
        }
    }
    let proposal = Proposal {
        msg_type: ctypes::vote::PROPOSAL_TYPE,
        height: 7,
        round: 0,
        pol_round: -1,
        block_id: BlockId {
            hash: vec![7; 32],
            part_set_header: original.header(),
        },
        timestamp: Time::from_unix(1_700_000_000, 0),
        signature: vec![1; 64],
    };
    let compact_block = pp::CompactBlock {
        bp_hash: parity.hash().to_vec(),
        blobs: Vec::new(),
        signature: vec![2; 64],
        proposal: Some(proposal.to_proto()),
        last_length: u32::try_from(last_len).expect("at most a part"),
        parts_hashes,
    };
    Honest {
        data,
        parts,
        compact_block,
    }
}

fn honest(shape: u8) -> &'static Honest {
    const SHAPES: usize = MAX_PARTS * LAST_LENGTHS.len();
    static BUILT: [OnceLock<Honest>; SHAPES] = [const { OnceLock::new() }; SHAPES];
    static BUILT_LARGE: [OnceLock<Honest>; LARGE.len()] = [const { OnceLock::new() }; LARGE.len()];
    if shape >= 128 {
        let (originals, last_len) = LARGE[usize::from(shape) % LARGE.len()];
        return BUILT_LARGE[usize::from(shape) % LARGE.len()]
            .get_or_init(|| build(originals, last_len));
    }
    let shape = usize::from(shape) % SHAPES;
    BUILT[shape].get_or_init(|| {
        build(
            shape / LAST_LENGTHS.len() + 1,
            LAST_LENGTHS[shape % LAST_LENGTHS.len()],
        )
    })
}

fn run(data: &[u8]) -> Option<()> {
    let (&shape, mut script) = data.split_first()?;
    let honest = honest(shape);
    let total = honest.parts.len();
    let originals = total / 2;
    let large = shape >= 128;
    let mut byte = || {
        let (&first, rest) = script.split_first()?;
        script = rest;
        Some(first)
    };

    // What the reactor does with a compact block it accepted.
    let compact_block = CompactBlock::from_proto(&honest.compact_block).expect("compact block");
    let proofs = compact_block.proofs().expect("proofs of the part hashes");
    assert_eq!(proofs.len(), total);
    let header = &compact_block.proposal.block_id.part_set_header;
    for (i, proof) in proofs.iter().enumerate() {
        let root = if i < originals {
            &header.hash
        } else {
            &compact_block.bp_hash
        };
        proof
            .verify(Some(root.as_slice()), &honest.parts[i])
            .expect("the derived proof verifies the honest part");
    }
    let mut block = CombinedPartSet::from_compact_block(&compact_block);
    let mut decoded = false;

    for _ in 0..MAX_OPS {
        let op = byte()?;
        if op % 8 == 7 {
            // `try_decode`.
            if !block.can_decode() || decoded {
                continue;
            }
            block.decode().expect("half of the proposal's parts decode");
            decoded = true;
            assert!(block.is_complete());
            assert_eq!(block.original().get_bytes(), Some(honest.data.as_slice()));
            for (i, bytes) in honest.parts.iter().enumerate() {
                let index = u32::try_from(i).expect("few parts");
                let part = block.get_part(index).expect("a decoded part");
                assert_eq!(&part.bytes, bytes, "decoded part {i} differs");
            }
            continue;
        }
        let mut index = usize::from(byte()?);
        if large {
            index = index << 8 | usize::from(byte()?);
        }
        if large && op % 8 < 2 {
            // A run of honest parts.
            let step = 1 + usize::from(op >> 3);
            let count = usize::from(byte()?);
            for i in 0..count {
                let at = (index + i * step) % total;
                if block.has_part(at) || block.is_complete() {
                    continue;
                }
                let at32 = u32::try_from(at).expect("few parts");
                let part = RecoveryPart {
                    height: compact_block.proposal.height,
                    round: compact_block.proposal.round,
                    index: at32,
                    data: honest.parts[at].clone(),
                    proof: None,
                };
                let proof = compact_block
                    .get_proof(at32)
                    .expect("a proof for each part");
                assert_eq!(
                    block.add_part(&part, proof).ok(),
                    Some(true),
                    "the proposal's part {at} was not added"
                );
            }
            continue;
        }
        let index = index % (total + 1);
        let mut bytes = honest.parts.get(index).cloned().unwrap_or_default();
        match op % 8 {
            // The honest part.
            0 | 1 | 2 => {}
            // One byte changed.
            3 => {
                let offset = usize::from(byte()?) << 8 | usize::from(byte()?);
                let len = bytes.len().max(1);
                if let Some(b) = bytes.get_mut(offset % len) {
                    *b ^= byte()?.max(1);
                }
            }
            // The part of another index.
            4 => bytes = honest.parts[usize::from(byte()?) % total].clone(),
            // Another length.
            5 => bytes.truncate(usize::from(byte()?) << 8 | usize::from(byte()?)),
            _ => bytes.extend_from_slice(&[byte()?; 3]),
        }
        let index32 = u32::try_from(index).expect("few parts");
        let part = RecoveryPart {
            height: compact_block.proposal.height,
            round: compact_block.proposal.round,
            index: index32,
            data: bytes,
            proof: None,
        };
        // `handle_recovery_part`.
        if block.has_part(index) || block.is_complete() {
            continue;
        }
        let Some(proof) = compact_block.get_proof(index32) else {
            continue;
        };
        if let Ok(true) = block.add_part(&part, proof) {
            assert_eq!(
                Some(&part.data),
                honest.parts.get(index),
                "added a part that is not the proposal's part {index}"
            );
        }
    }
    Some(())
}

fuzz_target!(|data: &[u8]| {
    let _ = run(data);
});
