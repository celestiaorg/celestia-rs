//! Property tests for part sets, sign bytes, the header hash and the
//! canonical time string.
//!
//! The part-set root and the header hash are compared with Merkle roots
//! over leaves encoded by hand, sign bytes are decoded again with `prost`,
//! and the time string is parsed back with a calendar written here.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use ctypes::block_id::BlockId;
use ctypes::canonical::{proposal_sign_bytes, vote_extension_sign_bytes, vote_sign_bytes};
use ctypes::header::{Consensus, Header};
use ctypes::part_set::{Part, PartSet, PartSetHeader};
use ctypes::proto::types as pb;
use ctypes::time::{GO_ZERO_UNIX_SECONDS, MAX_VALID_UNIX_SECONDS, Time};
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE, PROPOSAL_TYPE, Vote};
use proptest::prelude::*;
use prost::Message as _;

fn hash32() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), 32)
}

fn time() -> impl Strategy<Value = Time> {
    (
        prop_oneof![
            1_600_000_000i64..1_900_000_000,
            GO_ZERO_UNIX_SECONDS..MAX_VALID_UNIX_SECONDS,
            Just(GO_ZERO_UNIX_SECONDS),
            Just(MAX_VALID_UNIX_SECONDS - 1),
            Just(0i64),
            -86_400i64..86_400,
            // 29 February and 1 March 2000, 1900-02-28 to 03-01, and
            // 29 February 2400: the ends of the leap year cycles.
            951_782_400i64..951_955_200,
            -2_203_977_600i64..-2_203_804_800,
            13_574_563_200i64..13_574_649_600,
        ],
        prop_oneof![
            Just(0i32),
            0i32..1_000_000_000,
            (0i32..1000).prop_map(|ms| ms * 1_000_000),
            Just(999_999_999i32),
        ],
    )
        .prop_map(|(seconds, nanos)| Time::from_unix(seconds, nanos))
}

/// A complete block ID, or the zero one (a vote for nil).
fn block_id() -> impl Strategy<Value = BlockId> {
    prop_oneof![
        4 => (hash32(), 1u32..100, hash32()).prop_map(|(hash, total, parts)| BlockId {
            hash,
            part_set_header: PartSetHeader { total, hash: parts },
        }),
        1 => Just(BlockId::default()),
    ]
}

fn uvarint(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while n >= 0x80 {
        out.push(u8::try_from(n % 0x80).unwrap() | 0x80);
        n /= 0x80;
    }
    out.push(u8::try_from(n).unwrap());
    out
}

/// A protobuf varint field; nothing for zero (proto3).
fn varint_field(tag: u8, value: u64) -> Vec<u8> {
    if value == 0 {
        return Vec::new();
    }
    [vec![tag << 3], uvarint(value)].concat()
}

/// A protobuf bytes field; nothing when empty.
fn bytes_field(tag: u8, value: &[u8]) -> Vec<u8> {
    if value.is_empty() {
        return Vec::new();
    }
    message_field(tag, value)
}

/// A length-delimited field that is written also when it is empty.
fn message_field(tag: u8, value: &[u8]) -> Vec<u8> {
    [
        vec![(tag << 3) | 2],
        uvarint(value.len() as u64),
        value.to_vec(),
    ]
    .concat()
}

/// A signed 64-bit value as protobuf writes it: two's complement.
#[allow(
    clippy::cast_sign_loss,
    reason = "protobuf writes a negative int64 as its two's-complement u64 bit pattern"
)]
fn unsigned(value: i64) -> u64 {
    value as u64
}

/// The 14 leaves of the header hash, as CometBFT's `Header.Hash` encodes
/// them: two messages written in full, and wrapper messages (field 1)
/// that are empty for a zero value.
fn header_leaves(h: &Header) -> Vec<Vec<u8>> {
    let time = h.time.to_proto();
    let last = &h.last_block_id;
    let part_set_header = [
        varint_field(1, u64::from(last.part_set_header.total)),
        bytes_field(2, &last.part_set_header.hash),
    ]
    .concat();
    vec![
        [
            varint_field(1, h.version.block),
            varint_field(2, h.version.app),
        ]
        .concat(),
        bytes_field(1, h.chain_id.as_bytes()),
        varint_field(1, unsigned(h.height)),
        [
            varint_field(1, unsigned(time.seconds)),
            varint_field(2, unsigned(i64::from(time.nanos))),
        ]
        .concat(),
        [
            bytes_field(1, &last.hash),
            message_field(2, &part_set_header),
        ]
        .concat(),
        bytes_field(1, &h.last_commit_hash),
        bytes_field(1, &h.data_hash),
        bytes_field(1, &h.validators_hash),
        bytes_field(1, &h.next_validators_hash),
        bytes_field(1, &h.consensus_hash),
        bytes_field(1, &h.app_hash),
        bytes_field(1, &h.last_results_hash),
        bytes_field(1, &h.evidence_hash),
        bytes_field(1, &h.proposer_address),
    ]
}

fn header() -> impl Strategy<Value = Header> {
    let maybe_hash = || prop_oneof![4 => hash32(), 1 => Just(Vec::new())];
    (
        (
            0u64..20,
            0u64..20,
            "[a-z0-9-]{0,20}",
            prop_oneof![Just(0i64), 1i64..1_000_000, Just(i64::MAX), Just(-1i64)],
            time(),
        ),
        (
            block_id(),
            maybe_hash(),
            maybe_hash(),
            hash32(),
            maybe_hash(),
        ),
        (
            maybe_hash(),
            maybe_hash(),
            maybe_hash(),
            maybe_hash(),
            proptest::collection::vec(any::<u8>(), 20),
        ),
    )
        .prop_map(
            |(
                (block, app, chain_id, height, time),
                (last_block_id, last_commit_hash, data_hash, validators_hash, next_validators_hash),
                (consensus_hash, app_hash, last_results_hash, evidence_hash, proposer_address),
            )| Header {
                version: Consensus { block, app },
                chain_id,
                height,
                time,
                last_block_id,
                last_commit_hash,
                data_hash,
                validators_hash,
                next_validators_hash,
                consensus_hash,
                app_hash,
                last_results_hash,
                evidence_hash,
                proposer_address,
            },
        )
}

/// Days since 1970-01-01 of a date of the proleptic Gregorian calendar.
fn days_from_civil(year: i64, month: i64, day: i64) -> i64 {
    let leap = |y: i64| (y % 4 == 0 && y % 100 != 0) || y % 400 == 0;
    let month_days = [31, 28, 31, 30, 31, 30, 31, 31, 30, 31, 30, 31];
    // Whole years since year 1, then months, then days; 719162 days lie
    // between 0001-01-01 and 1970-01-01.
    let y = year - 1;
    let mut days = y * 365 + y / 4 - y / 100 + y / 400;
    for m in 1..month {
        days += month_days[usize::try_from(m - 1).unwrap()];
        if m == 2 && leap(year) {
            days += 1;
        }
    }
    days + day - 1 - 719_162
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// Data cut into parts: the number of parts is the data length over
    /// the part size, rounded up; the header hash is the Merkle root of
    /// the parts; every part proves itself against that hash. A set made
    /// from the header takes the parts in any order, refuses a part whose
    /// bytes or index were changed, ignores a part it has, and is complete
    /// exactly when it has all of them. Then it holds the data again.
    #[test]
    fn parts_carry_the_data_and_prove_themselves(
        data in proptest::collection::vec(any::<u8>(), 1..1500),
        part_size in 1u32..300,
        order in any::<u64>(),
        damage in (any::<prop::sample::Index>(), any::<prop::sample::Index>(), 1u8..=255),
    ) {
        let whole = PartSet::from_data(&data, part_size).unwrap();
        let chunks: Vec<&[u8]> = data.chunks(part_size as usize).collect();
        prop_assert_eq!(whole.total() as usize, chunks.len());
        prop_assert_eq!(whole.total() as usize, data.len().div_ceil(part_size as usize));
        prop_assert_eq!(whole.hash().to_vec(), merkle::root_from_byte_slices(&chunks).to_vec());
        prop_assert!(whole.is_complete());
        prop_assert_eq!(whole.get_bytes().unwrap(), data.as_slice());
        prop_assert_eq!(whole.byte_size(), i64::try_from(data.len()).unwrap());
        let header = whole.header();
        prop_assert!(whole.has_header(&header));

        let parts: Vec<Part> = (0..chunks.len()).map(|i| whole.get_part(i).unwrap()).collect();
        for (index, part) in parts.iter().enumerate() {
            prop_assert_eq!(part.bytes.as_slice(), chunks[index]);
            prop_assert!(part.proof.verify(Some(whole.hash()), &part.bytes).is_ok());
            prop_assert_eq!(part.proof.compute_root_hash().unwrap(), whole.hash().to_vec());
        }

        // A permutation of the parts from `order`.
        let mut indexes: Vec<usize> = (0..parts.len()).collect();
        let mut state = order | 1;
        for i in (1..indexes.len()).rev() {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            indexes.swap(i, usize::try_from(state % (i as u64 + 1)).unwrap());
        }
        let mut receiving = PartSet::from_header(&header, part_size);
        prop_assert!(receiving.get_bytes().is_none());
        let victim = damage.0.index(parts.len());
        for (count, index) in indexes.iter().enumerate() {
            prop_assert!(!receiving.is_complete());
            prop_assert_eq!(receiving.count() as usize, count);
            prop_assert!(!receiving.has_part(*index));
            if *index == victim {
                // Changed bytes: the proof fails.
                let mut changed = parts[*index].clone();
                let at = damage.1.index(changed.bytes.len());
                changed.bytes[at] ^= damage.2;
                prop_assert!(receiving.add_part(&changed).is_err());
                // The bytes of this part under the index of another.
                if parts.len() > 1 {
                    let mut moved = parts[*index].clone();
                    moved.index = u32::try_from((*index + 1) % parts.len()).unwrap();
                    prop_assert!(receiving.add_part(&moved).is_err());
                    let mut moved = parts[*index].clone();
                    moved.index = u32::try_from((*index + 1) % parts.len()).unwrap();
                    moved.proof.index = i64::from(moved.index);
                    if !receiving.has_part(moved.index as usize) {
                        prop_assert!(receiving.add_part(&moved).is_err());
                    }
                }
                prop_assert!(!receiving.has_part(*index));
                prop_assert_eq!(receiving.count() as usize, count);
            }
            prop_assert_eq!(receiving.add_part(&parts[*index]), Ok(true));
            prop_assert_eq!(receiving.add_part(&parts[*index]), Ok(false));
            prop_assert_eq!(receiving.add_part_without_proof(&parts[*index]), Ok(false));
            prop_assert_eq!(receiving.count() as usize, count + 1);
            prop_assert!(receiving.has_part(*index));
        }
        prop_assert!(receiving.is_complete());
        prop_assert_eq!(receiving.get_bytes().unwrap(), data.as_slice());
        prop_assert_eq!(receiving.byte_size(), i64::try_from(data.len()).unwrap());
        prop_assert!(receiving.bit_array().iter().all(|bit| *bit));

        // A set for another root takes none of the parts.
        let mut other_root = header.clone();
        other_root.hash[0] ^= 1;
        let mut other = PartSet::from_header(&other_root, part_size);
        prop_assert!(other.add_part(&parts[victim]).is_err());
    }

    /// The sign bytes of a vote are the length-prefixed canonical vote:
    /// they decode to the type, height, round, block ID (none for nil),
    /// time and chain ID that were signed, and to nothing else. The
    /// validator, its index, the signature and the extension are not in
    /// them. The extension sign bytes hold the extension, height, round
    /// and chain ID.
    #[test]
    fn vote_sign_bytes_hold_exactly_the_canonical_fields(
        (vote_type, height, round) in (prop_oneof![Just(PREVOTE_TYPE), Just(PRECOMMIT_TYPE)], 0i64..=i64::MAX, 0i32..=i32::MAX),
        block_id in block_id(),
        timestamp in time(),
        chain_id in "[a-zA-Z0-9-]{0,30}",
        other in (proptest::collection::vec(any::<u8>(), 20), any::<i32>(), proptest::collection::vec(any::<u8>(), 0..70), proptest::collection::vec(any::<u8>(), 0..40)),
    ) {
        let vote = Vote {
            vote_type,
            height,
            round,
            block_id: block_id.clone(),
            timestamp,
            validator_address: vec![1; 20],
            validator_index: 3,
            signature: vec![2; 64],
            extension: other.3.clone(),
            extension_signature: Vec::new(),
        };
        let bytes = vote_sign_bytes(&chain_id, &vote.to_proto()).unwrap();
        let canonical = pb::CanonicalVote::decode_length_delimited(bytes.as_slice()).unwrap();
        prop_assert_eq!(canonical.r#type, vote_type);
        prop_assert_eq!(canonical.height, height);
        prop_assert_eq!(canonical.round, i64::from(round));
        prop_assert_eq!(&canonical.chain_id, &chain_id);
        prop_assert_eq!(canonical.timestamp, Some(timestamp.to_proto()));
        match &canonical.block_id {
            None => prop_assert!(block_id.is_zero()),
            Some(id) => {
                prop_assert_eq!(&id.hash, &block_id.hash);
                let parts = id.part_set_header.clone().unwrap();
                prop_assert_eq!((parts.total, parts.hash), (block_id.part_set_header.total, block_id.part_set_header.hash.clone()));
            }
        }
        // Nothing follows the message.
        let canonical_len = canonical.encoded_len();
        prop_assert_eq!(bytes.len(), canonical_len + prost::length_delimiter_len(canonical_len));

        let unsigned_fields = Vote {
            validator_address: other.0,
            validator_index: other.1,
            signature: other.2,
            extension: Vec::new(),
            ..vote.clone()
        };
        prop_assert_eq!(&vote_sign_bytes(&chain_id, &unsigned_fields.to_proto()).unwrap(), &bytes);

        let extension = vote_extension_sign_bytes(&chain_id, &vote.to_proto());
        let canonical = pb::CanonicalVoteExtension::decode_length_delimited(extension.as_slice()).unwrap();
        prop_assert_eq!(
            (canonical.extension, canonical.height, canonical.round, canonical.chain_id),
            (other.3, height, i64::from(round), chain_id)
        );
    }

    /// The sign bytes of a proposal decode to the proposal type, height,
    /// round, POL round, block ID, time and chain ID. A proposal and a
    /// vote never have the same sign bytes.
    #[test]
    fn proposal_sign_bytes_hold_exactly_the_canonical_fields(
        (height, round, pol_round) in (0i64..=i64::MAX, 0i32..=i32::MAX, -1i32..100),
        block_id in block_id(),
        timestamp in time(),
        chain_id in "[a-zA-Z0-9-]{0,30}",
    ) {
        let proposal = pb::Proposal {
            r#type: PROPOSAL_TYPE,
            height,
            round,
            pol_round,
            block_id: Some(block_id.to_proto()),
            timestamp: Some(timestamp.to_proto()),
            signature: vec![7; 64],
        };
        let bytes = proposal_sign_bytes(&chain_id, &proposal).unwrap();
        let canonical = pb::CanonicalProposal::decode_length_delimited(bytes.as_slice()).unwrap();
        prop_assert_eq!(canonical.r#type, PROPOSAL_TYPE);
        prop_assert_eq!((canonical.height, canonical.round, canonical.pol_round), (height, i64::from(round), i64::from(pol_round)));
        prop_assert_eq!(canonical.block_id.is_none(), block_id.is_zero());
        prop_assert_eq!(canonical.timestamp, Some(timestamp.to_proto()));
        prop_assert_eq!(&canonical.chain_id, &chain_id);
        let without_signature = pb::Proposal { signature: Vec::new(), ..proposal };
        prop_assert_eq!(&proposal_sign_bytes(&chain_id, &without_signature).unwrap(), &bytes);

        for vote_type in [PREVOTE_TYPE, PRECOMMIT_TYPE] {
            let vote = Vote { vote_type, height, round, block_id: block_id.clone(), timestamp, ..Vote::default() };
            prop_assert_ne!(&vote_sign_bytes(&chain_id, &vote.to_proto()).unwrap(), &bytes);
        }
    }

    /// The header hash is the Merkle root of its 14 fields in order, each
    /// encoded as CometBFT does (an empty leaf for a zero value). A header
    /// without a validators hash has no hash. The hash changes with every
    /// field, and survives the protobuf form of the header.
    #[test]
    fn the_header_hash_covers_every_field(
        header in header(),
        field in 0usize..14,
    ) {
        let leaves = header_leaves(&header);
        prop_assert_eq!(header.hash(), Some(merkle::root_from_byte_slices(&leaves).to_vec()));
        let back = Header::from_proto_unvalidated(&header.to_proto()).unwrap();
        prop_assert_eq!(&back, &header);

        let mut changed = header.clone();
        let flip = |bytes: &mut Vec<u8>| {
            if bytes.is_empty() {
                bytes.push(1);
            } else {
                bytes[0] ^= 1;
            }
        };
        match field {
            0 => changed.version.block += 1,
            1 => changed.chain_id.push('x'),
            2 => changed.height = changed.height.wrapping_add(1),
            3 => changed.time = Time::from_unix(changed.time.to_proto().seconds, (changed.time.to_proto().nanos + 1) % 1_000_000_000),
            4 => flip(&mut changed.last_block_id.hash),
            5 => flip(&mut changed.last_commit_hash),
            6 => flip(&mut changed.data_hash),
            7 => changed.validators_hash[0] ^= 1,
            8 => flip(&mut changed.next_validators_hash),
            9 => flip(&mut changed.consensus_hash),
            10 => flip(&mut changed.app_hash),
            11 => flip(&mut changed.last_results_hash),
            12 => flip(&mut changed.evidence_hash),
            _ => flip(&mut changed.proposer_address),
        }
        prop_assert_ne!(changed.hash(), header.hash(), "field {}", field);

        let mut no_validators = header;
        no_validators.validators_hash.clear();
        prop_assert_eq!(no_validators.hash(), None);
    }

    /// The canonical time string is RFC 3339 in UTC with the nanoseconds
    /// without trailing zeros: it reads back to the same second and
    /// nanosecond, for every time the protobuf form allows. The protobuf
    /// form refuses a time before year 1, from year 10000 on, or with
    /// nanoseconds outside a second.
    #[test]
    fn the_canonical_time_string_reads_back(
        time in time(),
        outside in prop_oneof![
            (i64::MIN..GO_ZERO_UNIX_SECONDS, 0i32..1_000_000_000),
            (MAX_VALID_UNIX_SECONDS..=i64::MAX, 0i32..1_000_000_000),
            (0i64..1_000_000, prop_oneof![i32::MIN..0, 1_000_000_000i32..=i32::MAX]),
            // The first values outside.
            Just((MAX_VALID_UNIX_SECONDS, 0)),
            Just((GO_ZERO_UNIX_SECONDS - 1, 999_999_999)),
            Just((0, 1_000_000_000)),
            Just((0, -1)),
        ],
    ) {
        let proto = time.to_proto();
        prop_assert_eq!(Time::from_proto(Some(&proto)).unwrap(), time);
        let text = time.canonical_string();
        prop_assert!(text.is_ascii() && text.ends_with('Z'));
        let (date, clock) = text.trim_end_matches('Z').split_once('T').unwrap();
        let date: Vec<i64> = date.split('-').map(|part| part.parse().unwrap()).collect();
        prop_assert_eq!(date.len(), 3);
        let (clock, fraction) = clock.split_once('.').unwrap_or((clock, ""));
        let clock: Vec<i64> = clock.split(':').map(|part| part.parse().unwrap()).collect();
        prop_assert_eq!(clock.len(), 3);
        prop_assert!((1..=12).contains(&date[1]) && (1..=31).contains(&date[2]));
        prop_assert!(clock[0] < 24 && clock[1] < 60 && clock[2] < 60);
        let seconds = days_from_civil(date[0], date[1], date[2]) * 86_400 + clock[0] * 3600 + clock[1] * 60 + clock[2];
        prop_assert_eq!(seconds, proto.seconds, "{}", text);
        // The fraction: no trailing zero, and none at all for a whole
        // second.
        prop_assert!(!fraction.ends_with('0'));
        prop_assert_eq!(fraction.is_empty(), proto.nanos == 0);
        prop_assert_eq!(text.contains('.'), proto.nanos != 0);
        let padded = format!("{fraction:0<9}");
        prop_assert_eq!(padded.parse::<i32>().unwrap(), proto.nanos);
        prop_assert_eq!(time.go_string(), format!("{} +0000 UTC", text.trim_end_matches('Z').replace('T', " ")));
        prop_assert_eq!(time.unix_nanos(), i128::from(proto.seconds) * 1_000_000_000 + i128::from(proto.nanos));
        prop_assert_eq!(time.is_zero(), proto.seconds == GO_ZERO_UNIX_SECONDS && proto.nanos == 0);

        let bad = protobuf_wkt::Timestamp { seconds: outside.0, nanos: outside.1 };
        prop_assert!(Time::from_proto(Some(&bad)).is_err());
        prop_assert_eq!(Time::from_proto(None).unwrap(), Time::ZERO);
    }
}
