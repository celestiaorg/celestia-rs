//! Property tests for votes, proposals, block metadata and the Go text
//! forms.
//!
//! `validate_basic` of a vote and of a proposal is compared with a
//! predicate written here from the rule in celestia-core, votes are signed
//! here over the sign bytes, and a duration string is read back by a
//! parser written here.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use ctypes::Error;
use ctypes::block::{Block, Data};
use ctypes::block_id::BlockId;
use ctypes::block_meta::BlockMeta;
use ctypes::canonical::{vote_extension_sign_bytes, vote_sign_bytes};
use ctypes::commit::{BLOCK_ID_FLAG_COMMIT, Commit, CommitSig, MAX_SIGNATURE_SIZE};
use ctypes::gofmt::{duration_string, fingerprint, fingerprint_hex, hex_upper};
use ctypes::header::{Consensus, Header};
use ctypes::part_set::PartSetHeader;
use ctypes::proposal::Proposal;
use ctypes::pubkey::PubKey;
use ctypes::time::Time;
use ctypes::tx::Tx;
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE, PROPOSAL_TYPE, Vote, is_vote_type_valid};
use proptest::prelude::*;

const CHAIN_ID: &str = "messages-test";

/// Signature lengths that pass `MaxSignatureSize` (64, or 3,309 with
/// `mldsa65-consensus`) and lengths that do not.
const SIGNATURE_OK: &[usize] = &[1, MAX_SIGNATURE_SIZE];
const SIGNATURE_BAD: &[usize] = &[0, MAX_SIGNATURE_SIZE + 1];

fn bytes(len: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), len)
}

/// Bytes of one of the given lengths.
fn bytes_of(lens: &'static [usize]) -> impl Strategy<Value = Vec<u8>> {
    proptest::sample::select(lens).prop_flat_map(bytes)
}

fn time() -> impl Strategy<Value = Time> {
    (1_600_000_000i64..1_900_000_000, 0i32..1_000_000_000)
        .prop_map(|(seconds, nanos)| Time::from_unix(seconds, nanos))
}

fn complete_block_id() -> impl Strategy<Value = BlockId> {
    (bytes(32), 1u32..100, bytes(32)).prop_map(|(hash, total, parts)| BlockId {
        hash,
        part_set_header: PartSetHeader { total, hash: parts },
    })
}

/// Block IDs of each kind: complete, zero, valid but not complete, and not
/// valid.
fn any_block_id() -> impl Strategy<Value = BlockId> {
    prop_oneof![
        5 => complete_block_id(),
        3 => Just(BlockId::default()),
        2 => (bytes_of(&[0, 31, 32, 33]), 0u32..3, bytes_of(&[0, 31, 32])).prop_map(
            |(hash, total, parts)| BlockId {
                hash,
                part_set_header: PartSetHeader { total, hash: parts },
            }
        ),
    ]
}

fn hash_is_valid(hash: &[u8]) -> bool {
    hash.is_empty() || hash.len() == 32
}

fn block_id_is_valid(id: &BlockId) -> bool {
    hash_is_valid(&id.hash) && hash_is_valid(&id.part_set_header.hash)
}

fn block_id_is_zero(id: &BlockId) -> bool {
    id.hash.is_empty() && id.part_set_header.total == 0 && id.part_set_header.hash.is_empty()
}

fn block_id_is_complete(id: &BlockId) -> bool {
    id.hash.len() == 32 && id.part_set_header.total > 0 && id.part_set_header.hash.len() == 32
}

/// Mostly the usual value, sometimes one from the edges.
fn mostly<T: Clone + core::fmt::Debug + 'static>(
    usual: impl Strategy<Value = T> + 'static,
    edges: &'static [T],
) -> impl Strategy<Value = T> {
    prop_oneof![8 => usual.boxed(), 1 => proptest::sample::select(edges).boxed()]
}

/// Votes with one or more fields at the edge of a rule.
fn any_vote() -> impl Strategy<Value = Vote> {
    (
        (
            mostly(
                proptest::sample::select(&[PREVOTE_TYPE, PRECOMMIT_TYPE][..]),
                &[0, 3, 32, -1],
            ),
            mostly(1i64..1000, &[0, -1, i64::MAX]),
            mostly(0i32..5, &[-1, i32::MAX]),
            any_block_id(),
            time(),
        ),
        (
            prop_oneof![8 => bytes(20), 1 => bytes_of(&[0, 19, 21])],
            mostly(0i32..100, &[-1, i32::MAX]),
            prop_oneof![8 => bytes_of(SIGNATURE_OK), 1 => bytes_of(SIGNATURE_BAD)],
            prop_oneof![3 => Just(Vec::new()), 1 => bytes_of(&[1, 40])],
            prop_oneof![3 => Just(Vec::new()), 2 => bytes_of(SIGNATURE_OK), 1 => bytes(MAX_SIGNATURE_SIZE + 1)],
        ),
    )
        .prop_map(
            |(
                (vote_type, height, round, block_id, timestamp),
                (validator_address, validator_index, signature, extension, extension_signature),
            )| Vote {
                vote_type,
                height,
                round,
                block_id,
                timestamp,
                validator_address,
                validator_index,
                signature,
                extension,
                extension_signature,
            },
        )
}

/// The rule of `Vote.ValidateBasic`.
fn vote_is_valid(vote: &Vote) -> bool {
    let for_block = vote.vote_type == PRECOMMIT_TYPE && !block_id_is_zero(&vote.block_id);
    (vote.vote_type == PREVOTE_TYPE || vote.vote_type == PRECOMMIT_TYPE)
        && vote.height > 0
        && vote.round >= 0
        && block_id_is_valid(&vote.block_id)
        && (block_id_is_zero(&vote.block_id) || block_id_is_complete(&vote.block_id))
        && vote.validator_address.len() == 20
        && vote.validator_index >= 0
        && (1..=MAX_SIGNATURE_SIZE).contains(&vote.signature.len())
        && if for_block {
            vote.extension_signature.len() <= MAX_SIGNATURE_SIZE
                && (vote.extension.is_empty() || !vote.extension_signature.is_empty())
        } else {
            vote.extension.is_empty() && vote.extension_signature.is_empty()
        }
}

fn key(seed: u8) -> PubKey {
    let private = crypto::ed25519::private_key_from_seed(&[seed; 32]);
    PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(&private).unwrap())
}

fn sign(seed: u8, message: &[u8]) -> Vec<u8> {
    let private = crypto::ed25519::private_key_from_seed(&[seed; 32]);
    crypto::ed25519::sign(&private, message).unwrap().to_vec()
}

/// Reads a Go duration string back to nanoseconds: an optional sign, then
/// `0s`, or one number with `ns`, `µs` or `ms`, or hours, minutes and
/// seconds. Fractions must not end in a zero.
fn parse_duration(text: &str) -> Option<i128> {
    let (negative, text) = match text.strip_prefix('-') {
        Some(rest) => (true, rest),
        None => (false, text),
    };
    let number = |text: &str, unit: i128| -> Option<i128> {
        let (whole, fraction) = match text.split_once('.') {
            Some((whole, fraction)) => (whole, fraction),
            None => (text, ""),
        };
        if whole.is_empty()
            || (whole.len() > 1 && whole.starts_with('0'))
            || !whole.bytes().all(|b| b.is_ascii_digit())
            || !fraction.bytes().all(|b| b.is_ascii_digit())
            || fraction.ends_with('0')
            || (text.contains('.') && fraction.is_empty())
        {
            return None;
        }
        let mut value = whole.parse::<i128>().ok()? * unit;
        let mut scale = unit;
        for digit in fraction.bytes() {
            if scale % 10 != 0 {
                return None;
            }
            scale /= 10;
            value += i128::from(digit - b'0') * scale;
        }
        Some(value)
    };
    let value = if let Some(rest) = text.strip_suffix("ns") {
        let value = number(rest, 1)?;
        (1..1_000).contains(&value).then_some(value)?
    } else if let Some(rest) = text.strip_suffix("\u{b5}s") {
        let value = number(rest, 1_000)?;
        (1_000..1_000_000).contains(&value).then_some(value)?
    } else if let Some(rest) = text.strip_suffix("ms") {
        let value = number(rest, 1_000_000)?;
        (1_000_000..1_000_000_000)
            .contains(&value)
            .then_some(value)?
    } else if text == "0s" {
        0
    } else {
        let rest = text.strip_suffix('s')?;
        let (hours, rest) = match rest.split_once('h') {
            Some((hours, rest)) => (Some(number(hours, 1)?), rest),
            None => (None, rest),
        };
        let (minutes, seconds) = match rest.split_once('m') {
            Some((minutes, rest)) => (Some(number(minutes, 1)?), rest),
            None => (None, rest),
        };
        let seconds = number(seconds, 1_000_000_000)?;
        // The larger units are written from the first that is not zero.
        if seconds >= 60_000_000_000
            || minutes.is_some_and(|m| m >= 60)
            || (hours.is_some() && minutes.is_none())
            || hours == Some(0)
            || (hours.is_none() && minutes == Some(0))
            || (minutes.is_none() && seconds < 1_000_000_000)
        {
            return None;
        }
        (hours.unwrap_or(0) * 60 + minutes.unwrap_or(0)) * 60_000_000_000 + seconds
    };
    Some(if negative { -value } else { value })
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// A vote is valid when it is a prevote or a precommit at a height
    /// above 0 and a round of 0 or more, for nil or for a complete block
    /// ID, from an address of 20 bytes at an index of 0 or more, with a
    /// signature of 1 to `MaxSignatureSize` bytes. Only a precommit for a
    /// block may have an extension, and then an extension needs its
    /// signature (of at most `MaxSignatureSize` bytes). Such a precommit without an extension signature
    /// does not pass `ensure_extension`. The conversion from protobuf
    /// checks only the lengths of the block ID.
    #[test]
    fn a_vote_is_valid_by_the_rules_of_celestia_core(vote in any_vote()) {
        prop_assert_eq!(vote.validate_basic().is_ok(), vote_is_valid(&vote), "{:?}", vote);
        prop_assert_eq!(
            is_vote_type_valid(vote.vote_type),
            vote.vote_type == 1 || vote.vote_type == 2
        );
        let for_block = vote.vote_type == PRECOMMIT_TYPE && !block_id_is_zero(&vote.block_id);
        let ensured = vote.ensure_extension();
        if for_block && vote.extension_signature.is_empty() {
            prop_assert_eq!(ensured, Err(Error::VoteExtensionAbsent));
        } else {
            prop_assert!(ensured.is_ok());
        }

        let proto = vote.to_proto();
        prop_assert_eq!(Vote::from_proto_unvalidated(&proto).unwrap(), vote.clone());
        let read = Vote::from_proto(&proto);
        prop_assert_eq!(read.is_ok(), block_id_is_valid(&vote.block_id));
        if let Ok(read) = read {
            prop_assert_eq!(read, vote);
        }
    }

    /// A proposal is valid when its type is the proposal type, its height
    /// and round are not negative, its POL round is -1 or more, its block
    /// ID is complete and its signature has 1 to `MaxSignatureSize` bytes. The conversion
    /// from protobuf accepts exactly the valid ones.
    #[test]
    fn a_proposal_is_valid_only_for_a_complete_block(
        msg_type in mostly(Just(PROPOSAL_TYPE), &[0, 1, 2, 33]),
        height in prop_oneof![4 => 1i64..1000, 2 => Just(0i64), 1 => Just(-1i64), 1 => Just(i64::MAX)],
        round in mostly(0i32..5, &[-1, i32::MAX]),
        pol_round in mostly(-1i32..5, &[-2, i32::MIN, i32::MAX]),
        block_id in any_block_id(),
        timestamp in time(),
        signature in prop_oneof![8 => bytes_of(SIGNATURE_OK), 1 => bytes_of(SIGNATURE_BAD)],
    ) {
        let made = Proposal::new(height, round, pol_round, block_id.clone(), timestamp);
        prop_assert_eq!(made.msg_type, PROPOSAL_TYPE);
        prop_assert!(made.signature.is_empty());
        prop_assert!(made.validate_basic().is_err());
        let proposal = Proposal { msg_type, signature, ..made };
        let valid = msg_type == 32
            && height >= 0
            && round >= 0
            && pol_round >= -1
            && block_id_is_valid(&block_id)
            && block_id_is_complete(&block_id)
            && (1..=MAX_SIGNATURE_SIZE).contains(&proposal.signature.len());
        prop_assert_eq!(proposal.validate_basic().is_ok(), valid, "{:?}", proposal);
        let proto = proposal.to_proto();
        prop_assert_eq!(Proposal::from_proto_unvalidated(&proto).unwrap(), proposal.clone());
        let read = Proposal::from_proto(&proto);
        prop_assert_eq!(read.is_ok(), valid);
        if let Ok(read) = read {
            prop_assert_eq!(read, proposal);
        }
    }

    /// A vote verifies under the key that signed its sign bytes for the
    /// chain. Another key is refused for its address, and another chain
    /// or a changed field for the signature. A precommit for a block also
    /// needs a signature of the same key over the extension sign bytes
    /// when the extension is verified; a prevote and a vote for nil need
    /// none.
    #[test]
    fn a_vote_verifies_only_under_its_key_and_chain(
        seed in 1u8..60,
        other_seed in 60u8..120,
        vote_type in proptest::sample::select(&[PREVOTE_TYPE, PRECOMMIT_TYPE][..]),
        block_id in prop_oneof![3 => complete_block_id(), 1 => Just(BlockId::default())],
        height in 1i64..1000,
        round in 0i32..5,
        timestamp in time(),
        extension in bytes_of(&[0, 12]),
        extension_state in 0u8..4,
        change in 0u8..4,
    ) {
        let public = key(seed);
        let mut vote = Vote {
            vote_type,
            height,
            round,
            block_id,
            timestamp,
            validator_address: public.address(),
            validator_index: 3,
            signature: Vec::new(),
            extension,
            extension_signature: Vec::new(),
        };
        vote.signature = sign(seed, &vote_sign_bytes(CHAIN_ID, &vote.to_proto()).unwrap());
        let extension_bytes = vote_extension_sign_bytes(CHAIN_ID, &vote.to_proto());
        // The extension signature: good, absent, of another key, or over
        // the sign bytes of another chain.
        vote.extension_signature = match extension_state {
            0 => sign(seed, &extension_bytes),
            1 => Vec::new(),
            2 => sign(other_seed, &extension_bytes),
            _ => sign(seed, &vote_extension_sign_bytes("another-chain", &vote.to_proto())),
        };
        let for_block = vote_type == PRECOMMIT_TYPE && !vote.block_id.is_zero();

        prop_assert!(vote.verify(CHAIN_ID, &public).is_ok());
        prop_assert_eq!(vote.verify("another-chain", &public), Err(Error::VoteInvalidSignature));
        prop_assert_eq!(
            vote.verify(CHAIN_ID, &key(other_seed)),
            Err(Error::VoteInvalidValidatorAddress)
        );
        let mut changed = vote.clone();
        match change {
            0 => changed.height += 1,
            1 => changed.round += 1,
            2 => changed.vote_type ^= 3,
            _ => changed.timestamp = Time::from_unix(1, 0),
        }
        prop_assert_eq!(changed.verify(CHAIN_ID, &public), Err(Error::VoteInvalidSignature));
        // The index is not signed.
        let moved = Vote { validator_index: 4, ..vote.clone() };
        prop_assert!(moved.verify(CHAIN_ID, &public).is_ok());

        let extension_ok = !for_block || extension_state == 0;
        prop_assert_eq!(vote.verify_vote_and_extension(CHAIN_ID, &public).is_ok(), extension_ok);
        prop_assert_eq!(vote.verify_extension(CHAIN_ID, &public).is_ok(), extension_ok);
        if for_block && extension_state >= 2 {
            prop_assert_eq!(
                vote.verify_vote_and_extension(CHAIN_ID, &public),
                Err(Error::VoteInvalidSignature)
            );
        }
        // The vote signature is checked first.
        prop_assert!(vote.verify_vote_and_extension("another-chain", &public).is_err());
    }

    /// A duration is written as Go writes it and reads back to the same
    /// number of nanoseconds: `ns`, `µs` and `ms` below one second, then
    /// seconds with minutes and hours from the first unit that is not
    /// zero, a fraction without zeros at its end, and a sign.
    #[test]
    fn a_duration_string_reads_back(
        duration in prop_oneof![
            any::<i64>(),
            // The ends of each unit, with and without a sign.
            (
                proptest::sample::select(&[
                    0i64, 1, 999, 1_000, 999_999, 1_000_000, 999_999_999, 1_000_000_000,
                    59_999_999_999, 60_000_000_000, 3_599_999_999_999, 3_600_000_000_000,
                    i64::MAX,
                ][..]),
                any::<bool>(),
            )
                .prop_map(|(value, negative)| if negative { -value } else { value }),
            Just(i64::MIN),
            -2_000i64..2_000,
            -2_000_000i64..2_000_000,
            -2_000_000_000i64..2_000_000_000,
            (-200_000i64..200_000, proptest::sample::select(&[1_000i64, 1_000_000, 1_000_000_000, 60_000_000_000][..]))
                .prop_map(|(count, unit)| count * unit),
            (-200_000i64..200_000, -1i64..2).prop_map(|(seconds, nanos)| seconds * 1_000_000_000 + nanos),
        ],
    ) {
        let text = duration_string(duration);
        prop_assert_eq!(parse_duration(&text), Some(i128::from(duration)), "{}", text);
    }

    /// The metadata of a block has the block's hash with the given part
    /// set header, its encoded size, its header and its number of
    /// transactions. It is valid, and it reads back from protobuf. With
    /// the hash of another block it is refused; the trusted conversion
    /// does not look at the hash.
    #[test]
    fn block_metadata_names_its_block(
        txs in proptest::collection::vec(bytes_of(&[1, 30]), 0..5),
        height in 2i64..1000,
        timestamp in time(),
        parts in (1u32..100, bytes(32)),
        hashes in (bytes(32), bytes(20), bytes(20), bytes(32)),
    ) {
        let commit = Commit {
            height: height - 1,
            round: 0,
            block_id: BlockId {
                hash: hashes.3.clone(),
                part_set_header: PartSetHeader { total: 1, hash: hashes.3.clone() },
            },
            signatures: vec![CommitSig {
                block_id_flag: BLOCK_ID_FLAG_COMMIT,
                validator_address: hashes.2,
                timestamp,
                signature: vec![7; 64],
            }],
        };
        let count = txs.len();
        let data = Data::new(txs.into_iter().map(Tx).collect(), 4, None);
        let mut block = Block::make(height, data, Some(commit), Vec::new());
        block.header = Header {
            version: Consensus { block: 11, app: 9 },
            chain_id: CHAIN_ID.to_owned(),
            time: timestamp,
            validators_hash: hashes.0,
            proposer_address: hashes.1,
            ..block.header
        };
        prop_assert!(block.validate_basic().is_ok());
        let part_set_header = PartSetHeader { total: parts.0, hash: parts.1 };
        let meta = BlockMeta::new(&mut block, part_set_header.clone());
        prop_assert_eq!(&meta.block_id.hash, &block.header.hash().unwrap());
        prop_assert_eq!(&meta.block_id.part_set_header, &part_set_header);
        prop_assert_eq!(usize::try_from(meta.block_size).unwrap(), block.size());
        prop_assert_eq!(&meta.header, &block.header);
        prop_assert_eq!(usize::try_from(meta.num_txs).unwrap(), count);
        prop_assert!(meta.validate_basic().is_ok());
        prop_assert_eq!(&BlockMeta::from_proto(&meta.to_proto()).unwrap(), &meta);

        let mut other = meta.clone();
        other.header.height += 1;
        prop_assert!(other.validate_basic().is_err());
        prop_assert!(BlockMeta::from_proto(&other.to_proto()).is_err());
        prop_assert_eq!(&BlockMeta::from_trusted_proto(&other.to_proto()).unwrap(), &other);
        let mut short = meta;
        short.block_id.part_set_header.hash.pop();
        prop_assert!(short.validate_basic().is_err());
        prop_assert!(BlockMeta::from_trusted_proto(&short.to_proto()).is_err());
    }

    /// Bytes are written as two upper-case hexadecimal digits each. A
    /// fingerprint is the first six bytes, with zeros where the input is
    /// shorter.
    #[test]
    fn hex_and_fingerprints_follow_the_bytes(data in proptest::collection::vec(any::<u8>(), 0..40)) {
        let text = hex_upper(&data);
        prop_assert_eq!(text.len(), data.len() * 2);
        prop_assert!(text.bytes().all(|b| b.is_ascii_digit() || (b'A'..=b'F').contains(&b)));
        for (index, byte) in data.iter().enumerate() {
            prop_assert_eq!(u8::from_str_radix(&text[index * 2..index * 2 + 2], 16).unwrap(), *byte);
        }
        let print = fingerprint(&data);
        for (index, byte) in print.iter().enumerate() {
            prop_assert_eq!(*byte, data.get(index).copied().unwrap_or(0));
        }
        prop_assert_eq!(fingerprint_hex(&data), hex_upper(&print));
    }
}
