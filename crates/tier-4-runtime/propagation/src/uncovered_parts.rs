//! celestia-core `consensus/propagation/uncovered_parts.go`: the block
//! parts that hold bytes no mempool has (header, evidence, last commit).
//! The proposer pushes them to its peers right after the compact block, so
//! a peer that holds every transaction needs no request to complete the
//! block.

use crate::TxMetaData;

/// `maxPushedParts`: how many parts the proposer pushes to a peer, and how
/// many unrequested parts are accepted from a peer that sent the compact
/// block: 1 for the header, 2 for the evidence and the last commit (good
/// for about 900 validators). When more are needed, nothing is pushed and
/// the peers ask for them.
pub const PUSHED_PARTS_MAX: usize = 3;

/// `uncoveredParts`: the indexes of the original parts that hold bytes
/// outside the transactions. `None` (Go's `nil`) when there are more than
/// [`PUSHED_PARTS_MAX`] of them, or when the transactions are not one
/// continuous range.
#[must_use]
pub fn uncovered_parts(
    txs: &[TxMetaData],
    parts_total: u32,
    part_size_bytes: u32,
    last_part_size_bytes: u32,
) -> Option<Vec<u32>> {
    if !txs_are_back_to_back(txs) {
        return None;
    }
    let (txs_start, txs_end) = txs_byte_range(txs);
    let mut uncovered = Vec::with_capacity(PUSHED_PARTS_MAX);
    for index in 0..parts_total {
        let part_start = u64::from(index) * u64::from(part_size_bytes);
        // The last part is usually shorter than a full part.
        let is_last = index == parts_total - 1;
        let size_bytes = if is_last && last_part_size_bytes > 0 {
            last_part_size_bytes
        } else {
            part_size_bytes
        };
        let part_end = part_start + u64::from(size_bytes);
        if txs_start <= part_start && part_end <= txs_end {
            continue;
        }
        if uncovered.len() == PUSHED_PARTS_MAX {
            return None;
        }
        uncovered.push(index);
    }
    Some(uncovered)
}

/// `advertisedOriginalParts`: the original parts the proposer lists in its
/// haves: the pushed parts, or the first and last part when nothing is
/// pushed.
#[must_use]
pub(crate) fn advertised_original_parts(pushed: Option<&[u32]>, parts_total: u32) -> Vec<u32> {
    match pushed {
        Some(pushed) => pushed.to_vec(),
        None if parts_total <= 1 => vec![0],
        None => vec![0, parts_total - 1],
    }
}

/// `txsAreBackToBack`: whether every transaction starts where the previous
/// one ends.
fn txs_are_back_to_back(txs: &[TxMetaData]) -> bool {
    txs.windows(2).all(|pair| pair[1].start == pair[0].end)
}

/// `txsByteRange`: where the back-to-back transactions start and end in
/// the block.
fn txs_byte_range(txs: &[TxMetaData]) -> (u64, u64) {
    match (txs.first(), txs.last()) {
        (Some(first), Some(last)) => (u64::from(first.start), u64::from(last.end)),
        _ => (0, 0),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PART_SIZE: u32 = 100;

    fn txs(ranges: &[(u32, u32)]) -> Vec<TxMetaData> {
        ranges
            .iter()
            .map(|(start, end)| TxMetaData {
                hash: Vec::new(),
                start: *start,
                end: *end,
            })
            .collect()
    }

    /// One case: name, tx ranges, parts, last part size, result.
    type Case<'a> = (&'a str, &'a [(u32, u32)], u32, u32, Option<&'a [u32]>);

    /// `TestUncoveredParts`, and an empty part set.
    #[test]
    fn uncovered_parts_match_go() {
        let cases: [Case<'_>; 11] = [
            ("header only", &[], 1, 40, Some(&[0])),
            ("empty block", &[], 2, 100, Some(&[0, 1])),
            (
                "header and last commit straddling a boundary",
                &[(10, 190)],
                3,
                50,
                Some(&[0, 1, 2]),
            ),
            (
                "several transactions back to back",
                &[(50, 180), (180, 320)],
                4,
                50,
                Some(&[0, 3]),
            ),
            ("gap", &[(0, 100), (250, 400)], 4, 100, None),
            ("out of order", &[(180, 320), (50, 180)], 4, 50, None),
            ("short last part covered", &[(0, 140)], 2, 40, Some(&[])),
            ("exactly the cap", &[], 3, 100, Some(&[0, 1, 2])),
            ("above the cap", &[], 4, 100, None),
            ("no parts", &[], 0, 0, Some(&[])),
            ("no last length", &[(0, 150)], 2, 0, Some(&[1])),
        ];
        for (name, ranges, total, last_len, want) in cases {
            let got = uncovered_parts(&txs(ranges), total, PART_SIZE, last_len);
            assert_eq!(got.as_deref(), want, "{name}");
        }
    }

    /// The haves list the pushed parts, also when there are none, and the
    /// first and last part only when nothing can be pushed.
    #[test]
    fn the_first_and_last_part_are_advertised_when_nothing_is_pushed() {
        assert_eq!(advertised_original_parts(Some(&[0, 3]), 9), vec![0, 3]);
        assert!(advertised_original_parts(Some(&[]), 9).is_empty());
        assert_eq!(advertised_original_parts(None, 9), vec![0, 8]);
        assert_eq!(advertised_original_parts(None, 1), vec![0]);
    }
}
