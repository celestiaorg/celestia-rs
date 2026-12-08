//! Property tests for the signers of a message and the check Go makes
//! before it reads them.
//!
//! A `MsgPayForBlobs` is written field by field from pieces that
//! protobuf-go can or cannot parse; the check must pass exactly when every
//! piece can be parsed.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use celestia_proto::Any;
use celestia_proto::cosmos::bank::v1beta1::{Input, MsgMultiSend, MsgSend};
use celestia_proto::cosmos::base::v1beta1::Coin;
use celestia_proto::signers::{Signer, get_signers_go, unpack_check};
use proptest::prelude::*;
use prost::Message as _;

const PAY_FOR_BLOBS: &str = "/celestia.blob.v1.MsgPayForBlobs";

fn uvarint(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while n >= 0x80 {
        out.push(u8::try_from(n % 0x80).unwrap() | 0x80);
        n /= 0x80;
    }
    out.push(u8::try_from(n).unwrap());
    out
}

fn key(field: u64, wire_type: u8) -> Vec<u8> {
    uvarint(field << 3 | u64::from(wire_type))
}

fn delimited(field: u64, value: &[u8]) -> Vec<u8> {
    [key(field, 2), uvarint(value.len() as u64), value.to_vec()].concat()
}

/// A varint with zero groups added, up to `len` bytes.
fn padded(value: u64, len: usize) -> Vec<u8> {
    let mut bytes = uvarint(value);
    while bytes.len() < len {
        *bytes.last_mut().unwrap() |= 0x80;
        bytes.push(0);
    }
    bytes
}

/// One part of a message: its bytes, whether protobuf-go parses it, and
/// the signer it sets (if it is a valid signer field).
#[derive(Debug, Clone)]
struct Piece {
    bytes: Vec<u8>,
    valid: bool,
    signer: Option<String>,
    /// A key past 32 bits: protobuf-go skips it inside a group, `prost`
    /// (which reads the signers) cannot. The callers of the app re-pack a
    /// message before they read its signers, which drops unknown fields.
    wide_key: bool,
}

fn piece(bytes: Vec<u8>, valid: bool) -> Piece {
    Piece {
        bytes,
        valid,
        signer: None,
        wide_key: false,
    }
}

fn small_bytes() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..12)
}

/// A field number no message uses, inside the range of protobuf.
fn unknown_number() -> impl Strategy<Value = u64> {
    prop_oneof![20u64..200, Just((1u64 << 29) - 1), 1000u64..(1 << 29)]
}

/// Fields protobuf-go skips: any wire type with a well-formed value.
fn skipped_field() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        (unknown_number(), any::<u64>(), 0usize..=10).prop_map(|(n, v, len)| [
            key(n, 0),
            padded(v, len)
        ]
        .concat()),
        (unknown_number(), any::<[u8; 8]>()).prop_map(|(n, v)| [key(n, 1), v.to_vec()].concat()),
        (unknown_number(), any::<[u8; 4]>()).prop_map(|(n, v)| [key(n, 5), v.to_vec()].concat()),
        (unknown_number(), small_bytes()).prop_map(|(n, v)| delimited(n, &v)),
    ]
}

fn pieces() -> impl Strategy<Value = Vec<Piece>> {
    let good = prop_oneof![
        // The signer: text.
        "[a-z0-9é]{0,12}".prop_map(|signer| Piece {
            bytes: delimited(1, signer.as_bytes()),
            valid: true,
            signer: Some(signer),
            wide_key: false,
        }),
        // Namespaces and share commitments: any bytes.
        (prop_oneof![Just(2u64), Just(4u64)], small_bytes())
            .prop_map(|(n, v)| piece(delimited(n, &v), true)),
        // Blob sizes and share versions: packed varints, or one varint.
        (
            prop_oneof![Just(3u64), Just(8u64)],
            proptest::collection::vec((any::<u32>(), 0usize..=10), 0..4)
        )
            .prop_map(|(n, values)| {
                let payload: Vec<u8> = values
                    .iter()
                    .flat_map(|(v, len)| padded(u64::from(*v), *len))
                    .collect();
                piece(delimited(n, &payload), true)
            }),
        (prop_oneof![Just(3u64), Just(8u64)], any::<u32>())
            .prop_map(|(n, v)| piece([key(n, 0), uvarint(u64::from(v))].concat(), true)),
        // Unknown fields, also in a group that ends with its own number.
        // Inside a group field numbers go up to 2^31 - 1.
        skipped_field().prop_map(|bytes| piece(bytes, true)),
        (
            unknown_number(),
            proptest::collection::vec(skipped_field(), 0..3),
            prop_oneof![Just(None), ((1u64 << 29)..(1 << 31)).prop_map(Some)]
        )
            .prop_map(|(n, inner, large)| {
                let wide_key = large.is_some();
                let large = large.map_or(Vec::new(), |number| [key(number, 0), vec![1]].concat());
                Piece {
                    wide_key,
                    ..piece([key(n, 3), inner.concat(), large, key(n, 4)].concat(), true)
                }
            }),
    ];
    let bad = prop_oneof![
        // A signer that is not UTF-8.
        small_bytes().prop_map(|mut v| {
            v.push(0xff);
            piece(delimited(1, &v), false)
        }),
        // A varint with bits past 64, or of eleven bytes.
        (unknown_number(), 2u8..0x80).prop_map(|(n, last)| {
            let mut varint = padded(1, 10);
            varint[9] = last;
            piece([key(n, 0), varint].concat(), false)
        }),
        unknown_number().prop_map(|n| piece([key(n, 0), vec![0x80; 10], vec![0]].concat(), false)),
        // The same inside packed blob sizes, and a packed value cut short.
        (2u8..0x80).prop_map(|last| {
            let mut varint = padded(1, 10);
            varint[9] = last;
            piece(delimited(3, &varint), false)
        }),
        Just(piece(delimited(8, &[0x05, 0x80]), false)),
        // Field numbers of zero and from 2^29 on.
        Just(piece([key(0, 0), vec![1]].concat(), false)),
        ((1u64 << 29)..(1 << 32)).prop_map(|n| piece([key(n, 0), vec![1]].concat(), false)),
        // A group that ends with another number, an end without a start,
        // and the wire types that do not exist.
        (unknown_number(), 1u64..10)
            .prop_map(|(n, other)| piece([key(n, 3), key(n + other, 4)].concat(), false)),
        unknown_number().prop_map(|n| piece(key(n, 4), false)),
        (unknown_number(), 6u8..8)
            .prop_map(|(n, wire_type)| piece([key(n, wire_type), vec![0; 8]].concat(), false)),
    ];
    (
        proptest::collection::vec(good, 0..6),
        proptest::option::weighted(0.4, (bad, any::<prop::sample::Index>())),
    )
        .prop_map(|(mut pieces, bad)| {
            if let Some((bad, at)) = bad {
                pieces.insert(at.index(pieces.len() + 1), bad);
            }
            pieces
        })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(512))]

    /// The check before `GetSigners` passes exactly when protobuf-go can
    /// parse the bytes: text in the string fields, varints of at most ten
    /// bytes without bits past 64 (also in packed fields), field numbers
    /// from 1 to 2^29 - 1, and groups that end with their own number. The
    /// signer is then the last signer field.
    #[test]
    fn the_signers_check_passes_what_protobuf_go_parses(pieces in pieces()) {
        let bytes: Vec<u8> = pieces.iter().flat_map(|piece| piece.bytes.clone()).collect();
        let valid = pieces.iter().all(|piece| piece.valid);
        let result = unpack_check(PAY_FOR_BLOBS, &bytes);
        prop_assert_eq!(result.is_ok(), valid, "{:?}: {:?}", pieces, result);
        let signers = get_signers_go(PAY_FOR_BLOBS, &bytes).expect("a known message");
        if valid && pieces.iter().any(|piece| piece.wide_key) {
            // The check passed. What `prost` does with the wide key is
            // not a rule of this crate: the callers re-pack first.
        } else if valid {
            let signer = pieces.iter().rev().find_map(|piece| piece.signer.clone()).unwrap_or_default();
            prop_assert_eq!(signers, Ok(vec![Signer::Str(signer)]));
        } else {
            let message = signers.unwrap_err();
            let expected = "cannot unmarshal msg /celestia.blob.v1.MsgPayForBlobs: ";
            prop_assert!(message.starts_with(expected), "{}", message);
            let utf8 = pieces.iter().any(|piece| !piece.valid && piece.bytes[0] == 0x0a);
            prop_assert_eq!(message.ends_with("celestia.blob.v1.MsgPayForBlobs.signer contains invalid UTF-8"), utf8);
        }
    }

    /// A type that is not registered passes the check whatever its bytes,
    /// and has no signers.
    #[test]
    fn unknown_types_pass_the_check_and_have_no_signers(
        bytes in proptest::collection::vec(any::<u8>(), 0..40),
        name in "[a-z]{1,8}\\.[A-Z][a-z]{1,8}",
    ) {
        let url = format!("/{name}");
        prop_assert!(unpack_check(&url, &bytes).is_ok());
        prop_assert!(get_signers_go(&url, &bytes).is_none());
    }

    /// The signer of a bank send is its sender, and the signers of a
    /// multi-send are its inputs in order.
    #[test]
    fn bank_messages_are_signed_by_their_senders(
        from in "[a-z0-9]{0,20}",
        to in "[a-z0-9]{0,20}",
        coins in proptest::collection::vec(("[a-z]{3,6}", "[0-9]{1,8}"), 0..3),
        inputs in proptest::collection::vec("[a-z0-9]{0,20}", 0..4),
    ) {
        let amount: Vec<Coin> = coins.iter().map(|(denom, amount)| Coin { denom: denom.clone(), amount: amount.clone() }).collect();
        let send = MsgSend { from_address: from.clone(), to_address: to.clone(), amount: amount.clone() };
        prop_assert_eq!(
            get_signers_go("/cosmos.bank.v1beta1.MsgSend", &send.encode_to_vec()),
            Some(Ok(vec![Signer::Str(from)]))
        );
        let multi = MsgMultiSend {
            inputs: inputs.iter().map(|address| Input { address: address.clone(), coins: amount.clone() }).collect(),
            outputs: Vec::new(),
        };
        let expected: Vec<Signer> = inputs.iter().cloned().map(Signer::Str).collect();
        prop_assert_eq!(
            get_signers_go("/cosmos.bank.v1beta1.MsgMultiSend", &multi.encode_to_vec()),
            Some(Ok(expected))
        );

        // An `Any` gives back the message it packed, for its own type only.
        let any = Any::pack(&send);
        prop_assert_eq!(&any.type_url, "/cosmos.bank.v1beta1.MsgSend");
        prop_assert_eq!(any.unpack::<MsgSend>(), Some(Ok(send)));
        prop_assert!(any.unpack::<MsgMultiSend>().is_none());
        let back = Any::decode(any.encode_to_vec().as_slice()).unwrap();
        prop_assert_eq!(back, any);
    }
}
