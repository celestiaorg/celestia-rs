//! The proofs of the data availability bridge (`app::inclusion_proof`,
//! feature `bridge`): samples, rows and namespace data that the node
//! takes from other nodes and checks against the roots of a header it
//! trusts, and the proofs it makes for them.
//!
//! Input: `[size, row, column, change, pick, namespace, tags...]`, then
//! bytes for proof nodes. The target makes a square of 1, 4, 16 or 64
//! shares in namespace order, extends it, and takes its roots.
//!
//! Checked beyond "does not panic":
//! - the proof the node makes for a cell verifies as a sample; the row
//!   verifies as a row; the rows it gives for a namespace (with shares or
//!   with a proof of absence) verify, and the share range verifies as a
//!   range;
//! - a sample does not verify with a changed share, a changed proof
//!   node, another column, another row, or as a column proof;
//! - a row does not verify with a changed cell or under another row
//!   root;
//! - namespace data does not verify with a share left out, a changed
//!   share, or for another namespace;
//! - proof nodes from the input never verify a share that is not in the
//!   square.
#![no_main]

use app::inclusion_proof::{
    NamespaceRow, namespace_rows, row_range_proof, verify_namespace_row, verify_range_row,
    verify_row, verify_sample,
};
use celestia_proto::celestia::core::v1::proof::NmtProof;
use libfuzzer_sys::fuzz_target;
use shares::{Namespace, SHARE_SIZE, Share};

fn namespace(tag: u8) -> Namespace {
    Namespace::new_v0(&[1, tag]).expect("a user namespace")
}

fn share(tag: u8, seed: u64) -> Option<Share> {
    let mut bytes = [0u8; SHARE_SIZE];
    let ns = namespace(tag);
    bytes[..ns.as_bytes().len()].copy_from_slice(ns.as_bytes());
    let mut state = seed | 1;
    for byte in &mut bytes[ns.as_bytes().len() + 5..] {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *byte = state.to_le_bytes()[3];
    }
    // A first share of a sequence, share version 0.
    bytes[ns.as_bytes().len()] = 1;
    bytes[ns.as_bytes().len() + 4] = 200;
    Share::from_bytes(bytes).ok()
}

fuzz_target!(|data: &[u8]| {
    let [size, row, column, change, pick, asked, rest @ ..] = data else {
        return;
    };
    let k = 1usize << (size % 4);
    let width = 2 * k;
    // Shares in namespace order, as in a block.
    let mut tags: Vec<u8> = (0..k * k)
        .map(|i| rest.get(i).copied().unwrap_or(7) / 16 * 16)
        .collect();
    tags.sort_unstable();
    let Some(ods) = tags
        .iter()
        .enumerate()
        .map(|(i, tag)| share(*tag, (i as u64 + 1) * 0x9e37_79b9))
        .collect::<Option<Vec<Share>>>()
    else {
        return;
    };
    let eds = square::extend_shares(&ods).expect("extended square");
    let dah = square::new_data_availability_header(&eds).expect("roots");
    let (row, col) = (usize::from(*row) % width, usize::from(*column) % width);
    let cells = eds.row(row).expect("row");

    // One sample.
    let proof = row_range_proof(&eds, &dah, row, col, col + 1).expect("a proof for one cell");
    verify_sample(&dah, row, col, false, &cells[col], &proof.nodes).expect("the sample verifies");
    verify_row(&dah, row, &cells).expect("the row verifies");

    let bit = 1u8 << (pick % 8);
    let at = usize::from(*pick);
    let mut wrong_share = cells[col].clone();
    wrong_share[40 + at] ^= bit;
    let mut wrong_nodes = proof.nodes.clone();
    let node = at % wrong_nodes.len();
    let byte = at % wrong_nodes[node].len();
    wrong_nodes[node][byte] ^= bit;
    // A square of one share has that share in all four cells: a proof
    // for one cell is then also right for another cell.
    let change = if k == 1 && matches!(change % 8, 2 | 3 | 4 | 6) {
        0
    } else {
        change % 8
    };
    let refused = match change {
        0 => verify_sample(&dah, row, col, false, &wrong_share, &proof.nodes).is_err(),
        1 => verify_sample(&dah, row, col, false, &cells[col], &wrong_nodes).is_err(),
        2 => verify_sample(&dah, row, col ^ 1, false, &cells[col], &proof.nodes).is_err(),
        3 => verify_sample(&dah, row ^ 1, col, false, &cells[col], &proof.nodes).is_err(),
        4 => verify_sample(&dah, row, col, true, &cells[col], &proof.nodes).is_err(),
        5 => {
            let mut wrong_cells = cells.clone();
            wrong_cells[col] = wrong_share.clone();
            verify_row(&dah, row, &wrong_cells).is_err()
        }
        6 => verify_row(&dah, row ^ 1, &cells).is_err(),
        _ => {
            // Proof nodes from the input, for a share that is not there.
            let nodes: Vec<Vec<u8>> = rest
                .chunks(90)
                .take(proof.nodes.len())
                .map(<[u8]>::to_vec)
                .collect();
            verify_sample(&dah, row, col, false, &wrong_share, &nodes).is_err()
        }
    };
    assert!(refused, "a changed sample or row verifies ({change})");

    // The data of one namespace: of the square, or between its namespaces.
    let ns = if asked & 1 == 0 {
        namespace(tags[usize::from(*asked) % tags.len()])
    } else {
        namespace(asked | 1)
    };
    let rows = namespace_rows(&eds, &dah, ns).expect("namespace rows");
    let indexes = dah.rows_with_namespace(ns).expect("row indexes");
    assert_eq!(rows.len(), indexes.len());
    for (data_row, index) in rows.iter().zip(&indexes) {
        let root = &dah.row_roots[*index];
        verify_namespace_row(data_row, ns, width, root).expect("namespace data verifies");
        let present = tags.contains(&(ns.as_bytes()[28]));
        assert_eq!(
            data_row.shares.is_empty(),
            !present || data_row.proof.leaf_hash.len() > 0
        );
        for cell in &data_row.shares {
            assert!(cell.starts_with(ns.as_bytes()));
        }
        if !data_row.shares.is_empty() {
            // Another namespace does not get these shares. (A proof of
            // absence holds for every namespace in the same gap.)
            let other = namespace(ns.as_bytes()[28] ^ 0x80);
            assert!(verify_namespace_row(data_row, other, width, root).is_err());
            let (start, end) = (
                usize::try_from(data_row.proof.start).expect("start"),
                usize::try_from(data_row.proof.end).expect("end"),
            );
            let range = verify_range_row(
                data_row.shares.clone(),
                Some(data_row.proof.clone()),
                start..end,
                width,
                root,
                ns,
            )
            .expect("the share range verifies");
            assert_eq!(range.shares, data_row.shares);

            let mut fewer = NamespaceRow {
                shares: data_row.shares.clone(),
                proof: data_row.proof.clone(),
            };
            fewer.shares.pop();
            assert!(
                verify_namespace_row(&fewer, ns, width, root).is_err(),
                "namespace data verifies with a share left out"
            );
            let mut changed = NamespaceRow {
                shares: data_row.shares.clone(),
                proof: data_row.proof.clone(),
            };
            let cell = at % changed.shares.len();
            changed.shares[cell][40 + at] ^= bit;
            assert!(
                verify_namespace_row(&changed, ns, width, root).is_err(),
                "namespace data verifies with a changed share"
            );
            // "Nothing here" from the input, for a namespace with shares.
            let absent = NamespaceRow {
                shares: Vec::new(),
                proof: NmtProof {
                    start: data_row.proof.start,
                    end: data_row.proof.start + 1,
                    nodes: rest.chunks(90).take(8).map(<[u8]>::to_vec).collect(),
                    leaf_hash: rest.get(..90).unwrap_or_default().to_vec(),
                },
            };
            assert!(verify_namespace_row(&absent, ns, width, root).is_err());
        }
    }
});
