//! The stateless ABCI queries `custom/txInclusionProof/<index>` and
//! `custom/shareInclusionProof/<begin>/<end>`. Any RPC client can call
//! them with a block of its choice in the request data; the node builds
//! the square of that block and proves a share range.
//!
//! Input: a protobuf [`Case`]: the transactions of the block, two
//! numbers, and optionally raw path elements. Field 1 is the same as in
//! the `square` target, so its seeds work here.
//!
//! Checked beyond "does not panic":
//! - a proof is the same when it is asked for again;
//! - the row proof is consistent: one row root and one Merkle proof for
//!   each row of the range, the proofs are for these row roots and lead
//!   to one data root, and their indexes are the rows of the range;
//! - the shares of the proof are whole shares of one namespace, the
//!   namespace the proof names, and the NMT proofs cover as many shares
//!   as the proof holds;
//! - the two queries agree: the share range that the transaction query
//!   proved, asked for through the share query, gives the same bytes
//!   (the two queries build the square with different code);
//! - a share proof for `[begin, end)` holds `end - begin` shares.
#![no_main]

use app::inclusion_proof::{query_share_inclusion_proof, query_tx_inclusion_proof};
use celestia_proto::celestia::core::v1::proof::ShareProof;
use celestia_proto::celestia_core_proto::tendermint::types::{Block, Data};
use libfuzzer_sys::fuzz_target;
use prost::Message as _;

const SHARE_SIZE: usize = 512;
const NAMESPACE_SIZE: usize = 29;

#[derive(Clone, PartialEq, prost::Message)]
struct Case {
    #[prost(bytes = "vec", repeated, tag = "1")]
    txs: Vec<Vec<u8>>,
    /// The transaction index, and the first share.
    #[prost(uint32, tag = "2")]
    a: u32,
    /// The number of shares.
    #[prost(uint32, tag = "3")]
    b: u32,
    /// Path elements as a client writes them.
    #[prost(string, repeated, tag = "4")]
    path: Vec<String>,
    /// Run the queries as celestia-app v11 does (they check the share
    /// range and the block encoding first); else as v10.
    #[prost(bool, tag = "5")]
    v11: bool,
}

/// Checks a proof; returns the share range it proves.
fn check(bytes: &[u8]) -> (usize, usize) {
    let proof = ShareProof::decode(bytes).expect("the response is a ShareProof");
    assert!(!proof.data.is_empty(), "a proof of no shares");
    assert_eq!(proof.namespace_id.len(), NAMESPACE_SIZE - 1);
    let version = u8::try_from(proof.namespace_version).expect("a namespace version");
    for share in &proof.data {
        assert_eq!(share.len(), SHARE_SIZE);
        assert_eq!(share[0], version, "a share of another namespace");
        assert_eq!(share[1..NAMESPACE_SIZE], proof.namespace_id[..]);
    }

    let rows = proof.row_proof.as_ref().expect("a row proof");
    let count = (rows.end_row - rows.start_row) as usize + 1;
    assert!(rows.start_row <= rows.end_row);
    assert_eq!(rows.row_roots.len(), count);
    assert_eq!(rows.proofs.len(), count);
    assert_eq!(proof.share_proofs.len(), count);
    // The proof names no data root (Go leaves it empty too): every row
    // root must lead to one and the same root.
    let mut root: Option<[u8; 32]> = None;
    for (i, (row_root, p)) in rows.row_roots.iter().zip(&rows.proofs).enumerate() {
        assert_eq!(p.index, i64::from(rows.start_row) + i as i64);
        let merkle = merkle::Proof::new(
            u64::try_from(p.total).expect("total"),
            u64::try_from(p.index).expect("index"),
            p.leaf_hash.as_slice().try_into().expect("a leaf hash"),
            p.aunts
                .iter()
                .map(|a| a.as_slice().try_into().expect("an aunt"))
                .collect(),
        )
        .expect("a well-formed Merkle proof");
        let computed = merkle.compute_root_hash().expect("a root");
        merkle
            .verify(&computed, row_root)
            .expect("the proof is for this row root");
        assert_eq!(*root.get_or_insert(computed), computed, "two data roots");
    }

    // The square width: the row roots and the column roots are the leaves
    // of the data root, two for each row of the extended square.
    let width = usize::try_from(rows.proofs[0].total).expect("total") / 4;
    assert!(width.is_power_of_two());
    let mut shares = 0usize;
    for (i, nmt) in proof.share_proofs.iter().enumerate() {
        let (start, end) = (
            usize::try_from(nmt.start).expect("start"),
            usize::try_from(nmt.end).expect("end"),
        );
        assert!(start < end, "range {start}..{end} in {width}");
        assert!(end <= width, "range {start}..{end} in {width}");
        // Rows in the middle of the range are whole rows.
        assert!(i == 0 || start == 0);
        assert!(i + 1 == count || end == width);
        shares += end - start;
    }
    assert_eq!(
        shares,
        proof.data.len(),
        "the NMT proofs cover other shares"
    );
    let start = rows.start_row as usize * width
        + usize::try_from(proof.share_proofs[0].start).expect("start");
    (start, start + shares)
}

fuzz_target!(|data: &[u8]| {
    let Ok(case) = Case::decode(data) else {
        return;
    };
    let block = Block {
        data: Some(Data {
            txs: case.txs.clone(),
            ..Data::default()
        }),
        ..Block::default()
    }
    .encode_to_vec();
    let release = if case.v11 { 11 } else { 10 };

    if !case.path.is_empty() {
        let path: Vec<&str> = case.path.iter().map(String::as_str).collect();
        let _ = query_tx_inclusion_proof(&path, &block, release);
        let _ = query_share_inclusion_proof(&path, &block, release);
        let _ = query_share_inclusion_proof(&path, data, release);
    }

    // The proof of one transaction.
    let index = case.a.to_string();
    let by_tx = query_tx_inclusion_proof(&[&index], &block, release);
    if let Ok(proof) = &by_tx {
        assert_eq!(
            Ok(proof),
            query_tx_inclusion_proof(&[&index], &block, release).as_ref()
        );
        let (start, end) = check(proof);
        let by_range =
            query_share_inclusion_proof(&[&start.to_string(), &end.to_string()], &block, release);
        assert_eq!(
            by_range.as_ref().ok(),
            Some(proof),
            "the share query disagrees for shares {start}..{end}"
        );
    }

    // The proof of a share range.
    let begin = case.a % 4096;
    let end = begin + 1 + case.b % 64;
    if let Ok(proof) =
        query_share_inclusion_proof(&[&begin.to_string(), &end.to_string()], &block, release)
    {
        let (start, stop) = check(&proof);
        assert_eq!((start, stop), (begin as usize, end as usize));
    }
});
