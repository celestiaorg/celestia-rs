//! Data availability header value helpers.

use encoding::protobuf::Message;

use crate::erasure::{ExtendedDataSquare, extend_shares};
use crate::square::empty_square;
use crate::v4::SQUARE_SIZE_UPPER_BOUND;
use crate::{Error, Result};

const MIN_EXTENDED_SQUARE_WIDTH: usize = shares::MIN_SQUARE_SIZE * 2;
/// celestia-app `pkg/da`: `appconsts.SquareSizeUpperBound * 2` (v10: 1024).
/// It used to be derived from the 128x128 default max square, so every
/// 256x256 square (v10 `gov_max_square_size`) failed: the Rust proposer
/// produced blocks without a data root and ProcessProposal rejected Go's
/// 256x256 blocks, halting a mixed network (soak, 2026-10-14).
const MAX_EXTENDED_SQUARE_WIDTH: usize = SQUARE_SIZE_UPPER_BOUND * 2;

/// Size in bytes of a DAH hash.
pub const DAH_HASH_SIZE: usize = crate::commitment::COMMITMENT_HASH_SIZE;

/// Size in bytes of a Celestia DAH row or column root.
pub const DAH_ROOT_SIZE: usize = (2 * shares::NAMESPACE_SIZE) + DAH_HASH_SIZE;

/// Celestia data availability header row and column roots.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataAvailabilityHeader {
    /// NMT roots for each EDS row.
    pub row_roots: Vec<[u8; DAH_ROOT_SIZE]>,
    /// NMT roots for each EDS column.
    pub column_roots: Vec<[u8; DAH_ROOT_SIZE]>,
}

impl DataAvailabilityHeader {
    /// Construct and validate a data availability header.
    pub fn new(
        row_roots: Vec<[u8; DAH_ROOT_SIZE]>,
        column_roots: Vec<[u8; DAH_ROOT_SIZE]>,
    ) -> Result<Self> {
        let dah = Self {
            row_roots,
            column_roots,
        };
        dah.validate_basic()?;
        Ok(dah)
    }

    /// Decode a protobuf data availability header.
    pub fn from_proto_bytes(bytes: &[u8]) -> Result<Self> {
        let proto = DataAvailabilityHeaderProto::decode(bytes)
            .map_err(|error| Error::Decode(error.to_string()))?;
        let row_roots = decode_roots(proto.row_roots)?;
        let column_roots = decode_roots(proto.column_roots)?;
        Self::new(row_roots, column_roots)
    }

    /// Encode this header to protobuf bytes.
    pub fn to_proto_bytes(&self) -> Result<Vec<u8>> {
        self.validate_basic()?;
        let proto = DataAvailabilityHeaderProto {
            row_roots: self.row_roots.iter().map(|root| root.to_vec()).collect(),
            column_roots: self.column_roots.iter().map(|root| root.to_vec()).collect(),
        };
        let mut out = Vec::with_capacity(proto.encoded_len());
        proto
            .encode(&mut out)
            .map_err(|error| Error::Encode(error.to_string()))?;
        Ok(out)
    }

    /// Validate stateless DAH shape.
    pub fn validate_basic(&self) -> Result<()> {
        let rows = self.row_roots.len();
        let columns = self.column_roots.len();
        validate_root_count(rows)?;
        validate_root_count(columns)?;
        if rows != columns {
            return Err(Error::DataAvailabilityAxisMismatch { rows, columns });
        }
        if !rows.is_power_of_two() {
            return Err(Error::InvalidDataAvailabilityRootCount { actual: rows });
        }
        Ok(())
    }

    /// Candidate rows for a SHWAP namespace-data request, in EDS order.
    /// A namespace between the inclusive bounds can still require an absence proof.
    pub fn rows_with_namespace(&self, namespace: shares::Namespace) -> Result<Vec<usize>> {
        use shares::{NAMESPACE_SIZE, Namespace};

        let mut rows = Vec::new();
        for (index, root) in self.row_roots.iter().enumerate() {
            let min = Namespace::from_slice(&root[..NAMESPACE_SIZE])?;
            let max = Namespace::from_slice(&root[NAMESPACE_SIZE..2 * NAMESPACE_SIZE])?;
            if (min..=max).contains(&namespace) {
                rows.push(index);
            }
        }
        Ok(rows)
    }

    /// Compute the simple Merkle root over row roots followed by column roots.
    #[must_use]
    pub fn hash(&self) -> [u8; DAH_HASH_SIZE] {
        let roots: Vec<Vec<u8>> = self
            .row_roots
            .iter()
            .chain(&self.column_roots)
            .map(|root| root.to_vec())
            .collect();
        merkle::root_from_byte_slices(&roots)
    }

    /// Return true when either root axis is empty.
    #[must_use]
    pub fn is_zero(&self) -> bool {
        self.row_roots.is_empty() || self.column_roots.is_empty()
    }

    /// Return true when two DAH hashes are equal.
    #[must_use]
    pub fn equals(&self, other: &Self) -> bool {
        self.hash() == other.hash()
    }
}

/// Decode a protobuf data availability header.
pub fn data_availability_header_from_proto(bytes: &[u8]) -> Result<DataAvailabilityHeader> {
    DataAvailabilityHeader::from_proto_bytes(bytes)
}

/// Construct a data availability header from an extended data square.
pub fn new_data_availability_header(eds: &ExtendedDataSquare) -> Result<DataAvailabilityHeader> {
    let (rows, columns) = eds.row_and_column_roots()?;
    DataAvailabilityHeader::new(rows, columns)
}

/// Return the minimum valid data availability header.
#[expect(
    clippy::panic,
    reason = "the empty square always extends; Go's MinDataAvailabilityHeader panics too"
)]
#[must_use]
pub fn min_data_availability_header() -> DataAvailabilityHeader {
    match min_data_availability_header_result() {
        Ok(dah) => dah,
        Err(error) => panic!("minimum data availability header construction failed: {error}"),
    }
}

fn min_data_availability_header_result() -> Result<DataAvailabilityHeader> {
    let square = empty_square();
    let eds = extend_shares(square.as_shares())?;
    new_data_availability_header(&eds)
}

fn decode_roots(roots: Vec<Vec<u8>>) -> Result<Vec<[u8; DAH_ROOT_SIZE]>> {
    roots
        .into_iter()
        .map(|root| {
            let actual = root.len();
            root.try_into()
                .map_err(|_| Error::InvalidDataAvailabilityRootLength {
                    actual,
                    expected: DAH_ROOT_SIZE,
                })
        })
        .collect()
}

fn validate_root_count(actual: usize) -> Result<()> {
    if !(MIN_EXTENDED_SQUARE_WIDTH..=MAX_EXTENDED_SQUARE_WIDTH).contains(&actual) {
        return Err(Error::InvalidDataAvailabilityRootCount { actual });
    }
    Ok(())
}

#[derive(Clone, PartialEq, Message)]
struct DataAvailabilityHeaderProto {
    #[prost(bytes = "vec", repeated, tag = "1")]
    row_roots: Vec<Vec<u8>>,
    #[prost(bytes = "vec", repeated, tag = "2")]
    column_roots: Vec<Vec<u8>>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // Cases from celestia-node v0.36.0 share/root_test.go.
    #[test]
    fn rows_with_namespace_matches_go() -> Result<()> {
        use shares::{NAMESPACE_SIZE, NAMESPACE_VERSION_ZERO_ID_SIZE, Namespace};

        let ns = |value| Namespace::new_v0(&[value; NAMESPACE_VERSION_ZERO_ID_SIZE]);
        let row = |lo, hi| -> Result<_> {
            let mut root = [0; DAH_ROOT_SIZE];
            root[..NAMESPACE_SIZE].copy_from_slice(ns(lo)?.as_bytes());
            root[NAMESPACE_SIZE..2 * NAMESPACE_SIZE].copy_from_slice(ns(hi)?.as_bytes());
            Ok(root)
        };
        let mut header = DataAvailabilityHeader {
            row_roots: vec![row(1, 2)?, row(2, 4)?, row(5, 5)?],
            column_roots: vec![],
        };
        for (query, expected) in [
            (0, vec![]),
            (2, vec![0, 1]),
            (3, vec![1]),
            (4, vec![1]),
            (5, vec![2]),
            (6, vec![]),
        ] {
            assert_eq!(header.rows_with_namespace(ns(query)?)?, expected);
        }
        // Even after matching an earlier row, an invalid upper bound fails the lookup.
        header.row_roots[2][NAMESPACE_SIZE] = 7;
        assert!(header.rows_with_namespace(ns(2)?).is_err());
        header.row_roots.clear();
        assert!(header.rows_with_namespace(ns(1)?)?.is_empty());
        Ok(())
    }

    fn roots(n: usize) -> Vec<[u8; DAH_ROOT_SIZE]> {
        vec![[0; DAH_ROOT_SIZE]; n]
    }

    #[test]
    fn root_counts_follow_the_v10_square_size_upper_bound() {
        assert!(DataAvailabilityHeader::new(roots(1), roots(1)).is_err());
        assert!(DataAvailabilityHeader::new(roots(2), roots(2)).is_ok());
        // 128x128 (the default max) up to 512x512 (SquareSizeUpperBound,
        // reachable through gov_max_square_size) are valid.
        for w in [256, 512, 1024] {
            assert!(
                DataAvailabilityHeader::new(roots(w), roots(w)).is_ok(),
                "{w}"
            );
        }
        assert!(DataAvailabilityHeader::new(roots(2048), roots(2048)).is_err());
    }

    #[test]
    fn root_count_must_be_a_power_of_two() {
        let result = DataAvailabilityHeader::new(roots(3), roots(3));
        assert_eq!(
            result,
            Err(Error::InvalidDataAvailabilityRootCount { actual: 3 })
        );
    }

    /// Regression (soak): a 256x256 square extends to a 512-wide EDS whose
    /// DAH must be constructible.
    #[test]
    fn dah_of_a_256_square() {
        let square = crate::Square::from_shares_unchecked(shares::tail_padding_shares(256 * 256));
        let eds = extend_shares(square.as_shares()).expect("extend");
        assert_eq!(eds.width(), 512);
        let dah = new_data_availability_header(&eds).expect("dah");
        assert_eq!(dah.row_roots.len(), 512);
        assert_eq!(dah.column_roots.len(), 512);
    }
}
