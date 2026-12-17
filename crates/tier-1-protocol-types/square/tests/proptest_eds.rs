//! Property tests for the extended data square and the data availability
//! header.
//!
//! Row and column roots are compared with a namespaced Merkle tree written
//! in this file. Erasure coding is checked through its defining property:
//! any half of an extended row or column gives back the whole.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use proptest::prelude::*;
use shares::{NAMESPACE_SIZE, Namespace, PARITY_SHARES_NAMESPACE, SHARE_SIZE, Share};
use square::{
    DAH_ROOT_SIZE, DataAvailabilityHeader, ErasureCodec, Error, ExtendedDataSquare, LeoRsCodec,
    extend_shares, import_extended_data_square, new_data_availability_header,
};

/// An original data square of width 1, 2, 4 or 8: random shares in
/// namespace order (the order every square has, and the trees need).
fn ods() -> impl Strategy<Value = Vec<Share>> {
    (0u32..4)
        .prop_flat_map(|log| {
            let count = 1usize << (2 * log);
            proptest::collection::vec((0u8..6, any::<[u8; 16]>(), any::<u8>()), count)
        })
        .prop_map(|mut cells| {
            cells.sort_by_key(|(namespace, _, _)| *namespace);
            cells
                .into_iter()
                .map(|(namespace, head, fill)| {
                    let namespace = Namespace::new_v0(&[namespace + 1, 0]).expect("namespace");
                    let mut raw = namespace.as_bytes().to_vec();
                    raw.extend(head);
                    raw.resize(SHARE_SIZE, fill);
                    Share::from_slice(&raw).expect("share")
                })
                .collect()
        })
}

// --- Reference: namespaced Merkle tree over 29-byte namespaces --------------

#[derive(Debug, Clone)]
struct NmtNode {
    min: Vec<u8>,
    max: Vec<u8>,
    digest: [u8; 32],
}

impl NmtNode {
    fn to_bytes(&self) -> Vec<u8> {
        [self.min.as_slice(), self.max.as_slice(), &self.digest].concat()
    }
}

/// The root of one row or column of an extended square. `original` says
/// which cells are original data: those keep their own namespace, all
/// others are in the parity namespace.
fn axis_root(cells: &[Vec<u8>], original: impl Fn(usize) -> bool) -> Vec<u8> {
    let parity = PARITY_SHARES_NAMESPACE.as_bytes().to_vec();
    let mut level: Vec<NmtNode> = cells
        .iter()
        .enumerate()
        .map(|(i, cell)| {
            let namespace = if original(i) {
                cell[..NAMESPACE_SIZE].to_vec()
            } else {
                parity.clone()
            };
            let preimage = [&[0u8][..], &namespace, cell].concat();
            NmtNode {
                min: namespace.clone(),
                max: namespace,
                digest: hash::sha256(&preimage),
            }
        })
        .collect();
    // The width is a power of two, so the tree is perfect: pair up levels.
    while level.len() > 1 {
        level = level
            .chunks(2)
            .map(|pair| {
                let (left, right) = (&pair[0], &pair[1]);
                let preimage = [&[1u8][..], &left.to_bytes(), &right.to_bytes()].concat();
                NmtNode {
                    min: left.min.clone(),
                    // The parity namespace on the right is ignored.
                    max: if right.min == parity {
                        left.max.clone()
                    } else {
                        right.max.clone()
                    },
                    digest: hash::sha256(&preimage),
                }
            })
            .collect();
    }
    level[0].to_bytes()
}

fn encode(data: &[Vec<u8>]) -> Vec<Vec<u8>> {
    LeoRsCodec::new().encode(data).expect("encode")
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(32))]

    /// The extended square keeps the original shares in its first
    /// quadrant, and every row and every column is a codeword: its second
    /// half is the encoding of its first half. (So the fourth quadrant is
    /// the same whether it is extended from rows or from columns.)
    #[test]
    fn every_row_and_column_is_a_codeword(shares in ods()) {
        let eds = extend_shares(&shares).unwrap();
        let k = eds.original_width();
        prop_assert_eq!(k * k, shares.len());
        prop_assert_eq!(eds.width(), 2 * k);

        let original: Vec<Vec<u8>> = shares.iter().map(|share| share.as_bytes().to_vec()).collect();
        prop_assert_eq!(&eds.flattened_ods(), &original);
        for (i, share) in original.iter().enumerate() {
            prop_assert_eq!(eds.share(i / k, i % k).unwrap(), share.as_slice());
        }

        for i in 0..eds.width() {
            let row = eds.row(i).unwrap();
            prop_assert_eq!(row[k..].to_vec(), encode(&row[..k]), "row {}", i);
            let column = eds.column(i).unwrap();
            prop_assert_eq!(column[k..].to_vec(), encode(&column[..k]), "column {}", i);
            for (j, cell) in row.iter().enumerate() {
                prop_assert_eq!(eds.share(i, j).unwrap(), cell.as_slice());
                prop_assert_eq!(eds.share(j, i).unwrap(), column[j].as_slice());
            }
        }

        // The flat form is the rows in order, and imports back.
        let flat = eds.flattened();
        let rows: Vec<Vec<u8>> = (0..eds.width()).flat_map(|i| eds.row(i).unwrap()).collect();
        prop_assert_eq!(&flat, &rows);
        prop_assert_eq!(&import_extended_data_square(flat, &LeoRsCodec::new()).unwrap(), &eds);

        let width = eds.width();
        prop_assert!(eds.row(width).is_err());
        prop_assert!(eds.column(width).is_err());
        prop_assert!(eds.share(0, width).is_err());
        prop_assert!(eds.share(width, 0).is_err());
    }

    /// Any `k` of the `2k` shards of a codeword give back all of them.
    /// Fewer than `k` do not. Both field sizes of the codec are covered:
    /// up to 256 shards in total, and more.
    #[test]
    fn any_half_of_the_shards_reconstructs_the_rest(
        (data, keep) in (0u32..10).prop_flat_map(|log| {
            let k = 1usize << log;
            (
                proptest::collection::vec(proptest::collection::vec(any::<u8>(), 64), k),
                // A random order of the 2k positions: the first k are kept.
                Just((0..2 * k).collect::<Vec<usize>>()).prop_shuffle(),
            )
        }),
        missing_more in any::<bool>(),
    ) {
        let codec = LeoRsCodec::new();
        let k = data.len();
        let parity = codec.encode(&data).unwrap();
        prop_assert_eq!(parity.len(), k);
        let all: Vec<Vec<u8>> = data.iter().chain(&parity).cloned().collect();

        let kept = if missing_more { k - 1 } else { k };
        let mut shards: Vec<Option<Vec<u8>>> = vec![None; 2 * k];
        for &position in &keep[..kept] {
            shards[position] = Some(all[position].clone());
        }
        let result = codec.decode(&mut shards);
        if missing_more {
            prop_assert!(result.is_err(), "decoded from {} of {} shards", kept, 2 * k);
        } else {
            prop_assert_eq!(&result.unwrap(), &all);
            let filled: Vec<Vec<u8>> = shards.into_iter().map(Option::unwrap).collect();
            prop_assert_eq!(&filled, &all);
        }
    }

    /// The row and column roots are the namespaced Merkle roots of the
    /// rows and columns, where original shares keep their namespace and
    /// all other shares are in the parity namespace. The header's hash is
    /// the Merkle root of the row roots followed by the column roots.
    #[test]
    fn roots_match_reference_tree(shares in ods()) {
        let eds = extend_shares(&shares).unwrap();
        let k = eds.original_width();
        let row_roots = eds.row_roots().unwrap();
        let column_roots = eds.column_roots().unwrap();
        for i in 0..eds.width() {
            let row = eds.row(i).unwrap();
            prop_assert_eq!(row_roots[i].to_vec(), axis_root(&row, |j| i < k && j < k), "row {}", i);
            let column = eds.column(i).unwrap();
            prop_assert_eq!(column_roots[i].to_vec(), axis_root(&column, |j| i < k && j < k), "column {}", i);
        }
        // The combined computation gives the same roots.
        prop_assert_eq!(&eds.row_and_column_roots().unwrap(), &(row_roots.clone(), column_roots.clone()));
        let all: Vec<[u8; DAH_ROOT_SIZE]> = row_roots.iter().chain(&column_roots).copied().collect();
        prop_assert_eq!(&eds.roots().unwrap(), &all);

        let dah = new_data_availability_header(&eds).unwrap();
        prop_assert_eq!(&dah.row_roots, &row_roots);
        prop_assert_eq!(&dah.column_roots, &column_roots);
        let leaves: Vec<Vec<u8>> = all.iter().map(|root| root.to_vec()).collect();
        prop_assert_eq!(dah.hash(), merkle::root_from_byte_slices(&leaves));
        prop_assert!(!dah.is_zero());

        // The header round-trips through protobuf.
        let bytes = dah.to_proto_bytes().unwrap();
        prop_assert_eq!(&DataAvailabilityHeader::from_proto_bytes(&bytes).unwrap(), &dah);

        // The rows that can hold a namespace are the original rows that
        // have a share of it or lie between two such rows' namespaces.
        for share in [&shares[0], &shares[shares.len() - 1], &shares[shares.len() / 2]] {
            let namespace = share.namespace().unwrap();
            let expected: Vec<usize> = (0..k)
                .filter(|row| {
                    let first = shares[row * k].namespace().unwrap();
                    let last = shares[row * k + k - 1].namespace().unwrap();
                    first <= namespace && namespace <= last
                })
                .collect();
            prop_assert_eq!(&dah.rows_with_namespace(namespace).unwrap(), &expected);
        }
        // Parity rows hold only the parity namespace.
        let parity_rows: Vec<usize> = (k..2 * k).collect();
        prop_assert_eq!(&dah.rows_with_namespace(PARITY_SHARES_NAMESPACE).unwrap(), &parity_rows);
    }

    /// A changed original share changes its row root, its column root and
    /// the data root, and no other row or column root of the original
    /// quadrant.
    #[test]
    fn a_changed_share_changes_its_roots(
        shares in ods(),
        pick in any::<prop::sample::Index>(),
        byte in NAMESPACE_SIZE..SHARE_SIZE,
    ) {
        let at = pick.index(shares.len());
        let mut raw = *shares[at].as_bytes();
        raw[byte] ^= 1;
        let mut changed = shares.clone();
        changed[at] = Share::from_bytes(raw).unwrap();

        let before = new_data_availability_header(&extend_shares(&shares).unwrap()).unwrap();
        let after = new_data_availability_header(&extend_shares(&changed).unwrap()).unwrap();
        prop_assert_ne!(before.hash(), after.hash());
        prop_assert!(!before.equals(&after));
        let k = before.row_roots.len() / 2;
        for i in 0..k {
            prop_assert_eq!(before.row_roots[i] != after.row_roots[i], i == at / k, "row {}", i);
            prop_assert_eq!(before.column_roots[i] != after.column_roots[i], i == at % k, "column {}", i);
        }
        // The parity rows and columns depend on every original share of
        // their column or row group, so all of them change.
        for i in k..2 * k {
            prop_assert_ne!(before.row_roots[i], after.row_roots[i]);
            prop_assert_ne!(before.column_roots[i], after.column_roots[i]);
        }
    }

    /// A header is valid exactly when it has the same number of row and
    /// column roots, and that number is a power of two from 2 to 1024.
    /// Decoding also needs every root to be 90 bytes.
    #[test]
    fn header_validation(
        rows in prop_oneof![Just(2usize), Just(4), Just(8), Just(1024), Just(2048), 0usize..12],
        same in any::<bool>(),
        columns in 0usize..12,
        short in proptest::option::of((any::<prop::sample::Index>(), 0usize..100)),
    ) {
        let columns = if same { rows } else { columns };
        let valid = rows == columns && rows.is_power_of_two() && (2..=1024).contains(&rows);
        let root = [7u8; DAH_ROOT_SIZE];
        let result = DataAvailabilityHeader::new(vec![root; rows], vec![root; columns]);
        prop_assert_eq!(result.is_ok(), valid, "{} rows, {} columns", rows, columns);

        let unchecked = DataAvailabilityHeader {
            row_roots: vec![root; rows],
            column_roots: vec![root; columns],
        };
        prop_assert_eq!(unchecked.validate_basic().is_ok(), valid);
        prop_assert_eq!(unchecked.to_proto_bytes().is_ok(), valid);
        prop_assert_eq!(unchecked.is_zero(), rows == 0 || columns == 0);

        // The wire format: repeated bytes fields 1 and 2.
        let mut wire_rows = vec![root.to_vec(); rows];
        let wire_columns = vec![root.to_vec(); columns];
        let mut all_full = true;
        if let Some((at, len)) = short
            && rows > 0
        {
            let at = at.index(rows);
            wire_rows[at] = vec![7u8; len];
            all_full = len == DAH_ROOT_SIZE;
        }
        let mut wire = Vec::new();
        for (tag, roots) in [(0x0au8, &wire_rows), (0x12u8, &wire_columns)] {
            for root in roots {
                wire.push(tag);
                wire.push(u8::try_from(root.len()).unwrap());
                wire.extend_from_slice(root);
            }
        }
        let decoded = DataAvailabilityHeader::from_proto_bytes(&wire);
        prop_assert_eq!(decoded.is_ok(), valid && all_full);
        if let Ok(decoded) = decoded {
            prop_assert_eq!(&decoded, &unchecked);
            prop_assert_eq!(decoded.to_proto_bytes().unwrap(), wire);
        }
    }

    /// Only a square with a power-of-two width extends, and an import
    /// needs a square number of equal-sized shards with an even width.
    #[test]
    fn extension_and_import_validate_the_shape(
        count in 0usize..70,
        shard_len in prop_oneof![Just(64usize), Just(128), 1usize..130],
    ) {
        let share = shares::tail_padding_shares(1).remove(0);
        let result = extend_shares(&vec![share; count]);
        let square = count > 0 && count.is_power_of_two() && count.trailing_zeros() % 2 == 0;
        prop_assert_eq!(result.is_ok(), square, "{} shares", count);

        let shards = vec![vec![1u8; shard_len]; count];
        let width = (0..=count).find(|w| w * w >= count).unwrap();
        let valid = count > 0
            && width * width == count
            && width % 2 == 0
            && (width / 2).is_power_of_two()
            && shard_len % 64 == 0;
        let imported = ExtendedDataSquare::import(shards, &LeoRsCodec::new());
        prop_assert_eq!(imported.is_ok(), valid, "{} shards of {} bytes", count, shard_len);
        if let Ok(eds) = imported {
            prop_assert_eq!((eds.width(), eds.original_width()), (width, width / 2));
        }
        if count > 1 {
            let mut uneven = vec![vec![1u8; 64]; count];
            uneven[count - 1].push(0);
            let rejected = ExtendedDataSquare::import(uneven, &LeoRsCodec::new());
            let is_codec_error = matches!(rejected, Err(Error::ErasureCodec { .. }));
            prop_assert!(is_codec_error);
        }
    }
}
