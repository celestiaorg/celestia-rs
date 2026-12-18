//! Property tests for Go's `%q` in the error of a signed header.
//!
//! The reference is a table of pieces of text with the form that Go's
//! `strconv.Quote` writes for each (taken from Go 1.24).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use ctypes::block_id::BlockId;
use ctypes::commit::{BLOCK_ID_FLAG_COMMIT, Commit, CommitSig};
use ctypes::header::{Consensus, Header};
use ctypes::light::SignedHeader;
use ctypes::part_set::PartSetHeader;
use ctypes::time::Time;
use proptest::prelude::*;

/// Pieces of a Go string (as bytes) and what `strconv.Quote` writes for
/// them.
const PIECES: &[(&[u8], &str)] = &[
    (b"a", "a"),
    (b"celestia-1", "celestia-1"),
    (b" ", " "),
    (b"\"", "\\\""),
    (b"\\", "\\\\"),
    (b"\n", "\\n"),
    (b"\t", "\\t"),
    (b"\x00", "\\x00"),
    (b"\x7f", "\\x7f"),
    // Printable text is written as it is.
    ("\u{e9}\u{2603}".as_bytes(), "\u{e9}\u{2603}"),
    ("\u{fffd}".as_bytes(), "\u{fffd}"),
    // Spaces other than U+0020 and control characters.
    ("\u{a0}".as_bytes(), "\\u00a0"),
    ("\u{85}".as_bytes(), "\\u0085"),
    ("\u{2028}".as_bytes(), "\\u2028"),
    // Format characters: soft hyphen, zero width space, byte order mark,
    // language tag.
    ("\u{ad}".as_bytes(), "\\u00ad"),
    ("\u{200b}".as_bytes(), "\\u200b"),
    ("\u{feff}".as_bytes(), "\\ufeff"),
    ("\u{e0001}".as_bytes(), "\\U000e0001"),
    // Private use and not assigned.
    ("\u{e000}".as_bytes(), "\\ue000"),
    ("\u{378}".as_bytes(), "\\u0378"),
    // A byte that is not UTF-8.
    (b"\xff", "\\xff"),
];

/// A Go string of at most `max` bytes (in the Go form of `gostr`) and its
/// quoted form.
fn text(max: usize) -> impl Strategy<Value = (String, String)> {
    proptest::collection::vec(proptest::sample::select(PIECES), 0..8).prop_map(move |pieces| {
        let mut bytes = Vec::new();
        let mut quoted = String::from("\"");
        for (piece, escaped) in pieces {
            if bytes.len() + piece.len() > max {
                break;
            }
            bytes.extend_from_slice(piece);
            quoted.push_str(escaped);
        }
        quoted.push('"');
        (gostr::from_go_bytes(&bytes).into_owned(), quoted)
    })
}

fn signed_header(chain_id: &str) -> SignedHeader {
    let header = Header {
        version: Consensus { block: 11, app: 0 },
        chain_id: chain_id.to_owned(),
        height: 5,
        time: Time::from_unix(1_700_000_000, 0),
        validators_hash: vec![1; 32],
        proposer_address: vec![2; 20],
        ..Header::default()
    };
    let commit = Commit {
        height: 5,
        round: 0,
        block_id: BlockId {
            hash: header.hash().unwrap(),
            part_set_header: PartSetHeader {
                total: 1,
                hash: vec![3; 32],
            },
        },
        signatures: vec![CommitSig {
            block_id_flag: BLOCK_ID_FLAG_COMMIT,
            validator_address: vec![4; 20],
            timestamp: Time::from_unix(1_700_000_001, 0),
            signature: vec![5; 64],
        }],
    };
    SignedHeader {
        header: Some(header),
        commit: Some(commit),
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// A signed header of another chain is refused with both chain IDs
    /// written as Go's `%q` writes them: text that Go cannot print
    /// (control and format characters, spaces other than U+0020, private
    /// use and not assigned code points, bytes that are not UTF-8) is
    /// escaped.
    #[test]
    fn the_error_for_another_chain_quotes_both_chain_ids_as_go(
        (header_chain, header_quoted) in text(50),
        (chain, quoted) in text(200),
    ) {
        let signed = signed_header(&header_chain);
        let result = signed.validate_basic(&chain);
        if header_chain == chain {
            prop_assert!(result.is_ok(), "{:?}", result);
        } else {
            prop_assert_eq!(
                result.unwrap_err().to_string(),
                format!("header belongs to another chain {header_quoted}, not {quoted}")
            );
        }
        prop_assert_eq!(ctypes::gofmt::quote(&chain), quoted);
    }
}
