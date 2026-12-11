//! Property tests for the gogoproto-compatible decoding of the
//! celestia-core messages (`prost-gostr`, `prost-gostr-std`).
//!
//! The wire bytes are written by hand here, field by field, so the tests
//! do not depend on the encoder they check. The rules are those of the
//! Go code gogoproto generates: any bytes in a `string`, unknown fields
//! skipped by their wire type, varints of up to ten bytes whose bits past
//! 64 are dropped, and a `Timestamp` field that is replaced at each
//! occurrence and validated.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use celestia_core_proto::tendermint::abci::{Event, EventAttribute};
use celestia_core_proto::tendermint::types::{BlockId, PartSetHeader, Vote};
use celestia_core_proto::{block_data_hash_present, gogo_decode};
use proptest::prelude::*;
use prost::Message as _;

fn uvarint(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while n >= 0x80 {
        out.push(u8::try_from(n % 0x80).unwrap() | 0x80);
        n /= 0x80;
    }
    out.push(u8::try_from(n).unwrap());
    out
}

fn key(field: u32, wire_type: u8) -> Vec<u8> {
    uvarint(u64::from(field) << 3 | u64::from(wire_type))
}

/// A varint field; nothing for zero (proto3).
fn varint_field(field: u32, value: u64) -> Vec<u8> {
    if value == 0 {
        return Vec::new();
    }
    [key(field, 0), uvarint(value)].concat()
}

/// A length-delimited field, written also when empty.
fn delimited(field: u32, value: &[u8]) -> Vec<u8> {
    [key(field, 2), uvarint(value.len() as u64), value.to_vec()].concat()
}

/// A bytes or string field; nothing when empty (proto3).
fn bytes_field(field: u32, value: &[u8]) -> Vec<u8> {
    if value.is_empty() {
        return Vec::new();
    }
    delimited(field, value)
}

/// A signed value as protobuf writes an `int32` / `int64`: sign-extended
/// to 64 bits.
#[allow(clippy::cast_sign_loss)]
fn signed(value: i64) -> u64 {
    value as u64
}

fn timestamp_bytes(seconds: i64, nanos: i32) -> Vec<u8> {
    [
        varint_field(1, signed(seconds)),
        varint_field(2, signed(i64::from(nanos))),
    ]
    .concat()
}

/// The fields of a vote on the wire, in field order, one entry per field.
fn vote_fields(v: &Vote) -> Vec<Vec<u8>> {
    let mut fields = vec![
        varint_field(1, signed(i64::from(v.r#type))),
        varint_field(2, signed(v.height)),
        varint_field(3, signed(i64::from(v.round))),
    ];
    if let Some(id) = &v.block_id {
        let parts = id.part_set_header.as_ref().map_or(Vec::new(), |parts| {
            delimited(
                2,
                &[
                    varint_field(1, u64::from(parts.total)),
                    bytes_field(2, &parts.hash),
                ]
                .concat(),
            )
        });
        fields.push(delimited(4, &[bytes_field(1, &id.hash), parts].concat()));
    }
    if let Some(time) = &v.timestamp {
        fields.push(delimited(5, &timestamp_bytes(time.seconds, time.nanos)));
    }
    fields.extend([
        bytes_field(6, &v.validator_address),
        varint_field(7, signed(i64::from(v.validator_index))),
        bytes_field(8, &v.signature),
        bytes_field(9, &v.extension),
        bytes_field(10, &v.extension_signature),
    ]);
    fields
}

fn small_bytes() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 0..24)
}

/// Seconds and nanoseconds of a time gogoproto accepts (years 1 to 9999).
fn valid_time() -> impl Strategy<Value = (i64, i32)> {
    (
        prop_oneof![
            Just(-62_135_596_800i64),
            Just(253_402_300_799i64),
            -62_135_596_800i64..253_402_300_800
        ],
        prop_oneof![Just(0i32), Just(999_999_999i32), 0i32..1_000_000_000],
    )
}

fn vote() -> impl Strategy<Value = Vote> {
    let block_id = proptest::option::of(
        (
            small_bytes(),
            proptest::option::of((any::<u32>(), small_bytes())),
        )
            .prop_map(|(hash, parts)| BlockId {
                hash,
                part_set_header: parts.map(|(total, hash)| PartSetHeader { total, hash }),
            }),
    );
    (
        (
            0i32..40,
            any::<i64>(),
            any::<i32>(),
            block_id,
            proptest::option::of(valid_time()),
        ),
        (
            small_bytes(),
            any::<i32>(),
            small_bytes(),
            small_bytes(),
            small_bytes(),
        ),
    )
        .prop_map(
            |(
                (r#type, height, round, block_id, time),
                (validator_address, validator_index, signature, extension, extension_signature),
            )| Vote {
                r#type,
                height,
                round,
                block_id,
                timestamp: time.map(|(seconds, nanos)| protobuf_wkt::Timestamp { seconds, nanos }),
                validator_address,
                validator_index,
                signature,
                extension,
                extension_signature,
            },
        )
}

/// An unknown field as gogoproto can skip it: a varint, a fixed value, a
/// length-delimited value, or a group of such fields. A group ends at any
/// end-group key, whatever its field number.
fn unknown_field(depth: u32) -> BoxedStrategy<Vec<u8>> {
    // Field numbers no message here uses.
    let number = || prop_oneof![50u32..200, Just(0x1fff_ffffu32), 100_000u32..200_000];
    let scalar = prop_oneof![
        (number(), any::<u64>()).prop_map(|(n, v)| [key(n, 0), uvarint(v)].concat()),
        (number(), any::<[u8; 8]>()).prop_map(|(n, v)| [key(n, 1), v.to_vec()].concat()),
        (number(), any::<[u8; 4]>()).prop_map(|(n, v)| [key(n, 5), v.to_vec()].concat()),
        (number(), small_bytes()).prop_map(|(n, v)| delimited(n, &v)),
    ];
    if depth == 0 {
        return scalar.boxed();
    }
    prop_oneof![
        3 => scalar,
        1 => (number(), proptest::collection::vec(unknown_field(depth - 1), 0..3), 0u32..300).prop_map(
            |(n, inner, end)| [key(n, 3), inner.concat(), key(end, 4)].concat()
        ),
    ]
    .boxed()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// A vote encodes to its fields in field order, zero values left out,
    /// and those bytes decode to the vote again, with the plain decoder
    /// and with `gogo_decode`.
    #[test]
    fn a_vote_is_its_fields_in_order(vote in vote()) {
        let wire = vote_fields(&vote).concat();
        prop_assert_eq!(&vote.encode_to_vec(), &wire);
        prop_assert_eq!(vote.encoded_len(), wire.len());
        prop_assert_eq!(&Vote::decode(wire.as_slice()).unwrap(), &vote);
        prop_assert_eq!(&gogo_decode::<Vote>(&wire).unwrap(), &vote);
    }

    /// A `string` field holds any bytes: they decode to the Go form of
    /// the bytes and encode to the same bytes again, in a field, in a
    /// repeated message and next to other fields.
    #[test]
    fn strings_keep_any_bytes(
        kind in small_bytes(),
        attributes in proptest::collection::vec((small_bytes(), small_bytes(), any::<bool>()), 0..4),
    ) {
        let mut wire = bytes_field(1, &kind);
        for (key, value, index) in &attributes {
            let attribute = [bytes_field(1, key), bytes_field(2, value), varint_field(3, u64::from(*index))].concat();
            wire.extend(delimited(2, &attribute));
        }
        let expected = Event {
            r#type: gostr::from_go_bytes(&kind).into_owned(),
            attributes: attributes
                .iter()
                .map(|(key, value, index)| EventAttribute {
                    key: gostr::from_go_bytes(key).into_owned(),
                    value: gostr::from_go_bytes(value).into_owned(),
                    index: *index,
                })
                .collect(),
        };
        for decoded in [Event::decode(wire.as_slice()).unwrap(), gogo_decode::<Event>(&wire).unwrap()] {
            prop_assert_eq!(&decoded, &expected);
            prop_assert_eq!(&decoded.encode_to_vec(), &wire);
            prop_assert_eq!(decoded.encoded_len(), wire.len());
        }
    }

    /// Unknown fields do not change what a vote decodes to: varints, fixed
    /// values, length-delimited values and groups (also nested, closed by
    /// an end-group key of any number), before, between and after the
    /// fields of the vote. An end-group key outside a group, a field
    /// number of zero, a wire type of 6 or 7 (also inside a group) and a
    /// cut field are errors.
    #[test]
    fn unknown_fields_are_skipped_as_gogoproto_skips_them(
        vote in vote(),
        unknown in proptest::collection::vec((any::<prop::sample::Index>(), unknown_field(2)), 0..5),
        bad in (any::<prop::sample::Index>(), 0u8..7, 1u32..200),
    ) {
        let mut fields = vote_fields(&vote);
        for (at, field) in &unknown {
            fields.insert(at.index(fields.len() + 1), field.clone());
        }
        let wire = fields.concat();
        prop_assert_eq!(&gogo_decode::<Vote>(&wire).unwrap(), &vote);

        let malformed = match bad.1 {
            0 => key(bad.2, 4),
            1 => [key(0, 0), vec![1]].concat(),
            2 => [key(bad.2 + 50, 6), vec![0; 8]].concat(),
            3 => [key(bad.2 + 50, 7), vec![0; 8]].concat(),
            // A wire type of 6 or 7 inside a group.
            4 => [key(bad.2 + 50, 3), key(1, 6), vec![0; 8], key(bad.2 + 50, 4)].concat(),
            5 => [key(bad.2 + 50, 3), key(1, 7), vec![0; 8], key(bad.2 + 50, 4)].concat(),
            // A group that never ends.
            _ => [key(bad.2 + 50, 3), key(1, 0), vec![1]].concat(),
        };
        // The last kind is cut short only at the end of the message.
        let at = if bad.1 == 6 { fields.len() } else { bad.0.index(fields.len() + 1) };
        // The plain decoder refuses an end-group key of an unknown field
        // too.
        let end_group = key(bad.2 + 50, 4);
        prop_assert!(Vote::decode([wire.clone(), end_group.clone()].concat().as_slice()).is_err());
        prop_assert!(Vote::decode([end_group, wire].concat().as_slice()).is_err());
        fields.insert(at, malformed);
        prop_assert!(gogo_decode::<Vote>(&fields.concat()).is_err());
    }

    /// A varint may have up to ten bytes: groups it does not need, and
    /// bits past 64 in the tenth byte, are dropped. An `int32` field takes
    /// the low 32 bits. Eleven bytes are an error. Keys and lengths are
    /// read the same way.
    #[test]
    fn varints_are_read_as_gogoproto_reads_them(
        height in any::<i64>(),
        wide_round in any::<u64>(),
        address in small_bytes(),
        padding in 0usize..10,
        spare_bits in 0u8..0x80,
    ) {
        // A varint of exactly ten bytes for `value`: padded with zero
        // groups, with any spare bits in the tenth byte above bit 63.
        let ten_bytes = |value: u64| {
            let mut bytes = uvarint(value);
            while bytes.len() < 10 {
                *bytes.last_mut().unwrap() |= 0x80;
                bytes.push(0);
            }
            bytes[9] |= spare_bits & 0x7e;
            bytes
        };
        let padded = |value: u64| {
            let mut bytes = uvarint(value);
            for _ in 0..padding.min(10 - bytes.len()) {
                *bytes.last_mut().unwrap() |= 0x80;
                bytes.push(0);
            }
            bytes
        };
        let wire = [
            padded(2 << 3),
            ten_bytes(signed(height)),
            key(3, 0),
            padded(wide_round),
            padded(6 << 3 | 2),
            padded(address.len() as u64),
            address.clone(),
        ]
        .concat();
        #[allow(clippy::cast_possible_truncation, clippy::cast_possible_wrap)]
        let expected = Vote {
            height,
            round: wide_round as u32 as i32,
            validator_address: address,
            ..Vote::default()
        };
        prop_assert_eq!(&gogo_decode::<Vote>(&wire).unwrap(), &expected);

        let mut eleven = ten_bytes(signed(height));
        eleven[9] |= 0x80;
        eleven.push(0);
        prop_assert!(gogo_decode::<Vote>(&[key(2, 0), eleven].concat()).is_err());
        // A length past the end of the message.
        let long = [key(6, 2), uvarint(expected.validator_address.len() as u64 + 1), expected.validator_address.clone()].concat();
        prop_assert!(gogo_decode::<Vote>(&long).is_err());
    }

    /// Each occurrence of a `Timestamp` field replaces the one before it
    /// whole, also inside the plain decoder, and each one is validated: a
    /// time before year 1, from year 10000 on, or with nanoseconds outside
    /// a second does not decode.
    #[test]
    fn a_timestamp_occurrence_replaces_the_field_and_is_validated(
        first in valid_time(),
        second in valid_time(),
        height in any::<i64>(),
        invalid in prop_oneof![
            (i64::MIN..-62_135_596_800, 0i32..1_000_000_000),
            (253_402_300_800i64..=i64::MAX, 0i32..1_000_000_000),
            (0i64..1000, prop_oneof![i32::MIN..0, 1_000_000_000i32..=i32::MAX]),
            Just((253_402_300_800i64, 0i32)),
            Just((-62_135_596_801i64, 0i32)),
            Just((0i64, 1_000_000_000i32)),
            Just((0i64, -1i32)),
        ],
    ) {
        let time = |(seconds, nanos): (i64, i32)| delimited(5, &timestamp_bytes(seconds, nanos));
        let wire = [time(first), varint_field(2, signed(height)), time(second)].concat();
        let expected = Vote {
            height,
            timestamp: Some(protobuf_wkt::Timestamp { seconds: second.0, nanos: second.1 }),
            ..Vote::default()
        };
        prop_assert_eq!(&gogo_decode::<Vote>(&wire).unwrap(), &expected);
        prop_assert_eq!(&Vote::decode(wire.as_slice()).unwrap(), &expected);

        for wire in [time(invalid), [time(first), time(invalid)].concat(), [time(invalid), time(second)].concat()] {
            prop_assert!(gogo_decode::<Vote>(&wire).is_err());
            prop_assert!(Vote::decode(wire.as_slice()).is_err());
        }
    }

    /// `block_data_hash_present` says whether a block's `Data` (field 2)
    /// sets its `hash` (field 6) in any occurrence, to any bytes.
    #[test]
    fn data_hash_presence_is_any_occurrence_of_the_field(
        occurrences in proptest::collection::vec(
            (proptest::option::of(small_bytes()), small_bytes(), any::<bool>()),
            0..4,
        ),
        header in small_bytes(),
    ) {
        // Field 1 of a block is its header: here a header with a chain ID.
        let mut wire = delimited(1, &bytes_field(2, &header));
        for (hash, tx, hash_first) in &occurrences {
            let hash_field = hash.as_ref().map_or(Vec::new(), |hash| delimited(6, hash));
            let txs = bytes_field(1, tx);
            let data = if *hash_first { [hash_field, txs].concat() } else { [txs, hash_field].concat() };
            wire.extend(delimited(2, &data));
        }
        let expected = occurrences.iter().any(|(hash, _, _)| hash.is_some());
        prop_assert_eq!(block_data_hash_present(&wire), expected);
    }
}
