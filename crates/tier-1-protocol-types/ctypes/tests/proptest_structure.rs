//! Property tests for the structure rules of commits, blocks and signed
//! headers.
//!
//! Each `validate_basic` is compared with a predicate written here from
//! the rule in celestia-core, commit signatures are encoded by hand for
//! the commit hash, and votes are compared with the votes a commit gives
//! back.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use ctypes::block::{Block, Data, max_data_bytes, max_data_bytes_no_evidence};
use ctypes::block_id::BlockId;
use ctypes::commit::{
    BLOCK_ID_FLAG_ABSENT, BLOCK_ID_FLAG_COMMIT, BLOCK_ID_FLAG_NIL, Commit, CommitSig,
    ExtendedCommit, ExtendedCommitSig, max_commit_bytes,
};
use ctypes::header::{Consensus, Header};
use ctypes::light::{LightBlock, SignedHeader};
use ctypes::merkle_proof::hash_from_byte_slices;
use ctypes::part_set::PartSetHeader;
use ctypes::time::Time;
use ctypes::tx::Tx;
use ctypes::vote::{PRECOMMIT_TYPE, Vote};
use ctypes::{PubKey, Validator, ValidatorSet};
use proptest::prelude::*;
use prost::Message as _;

const CHAIN_ID: &str = "structure-test";

/// `MaxSignatureSize`: 64, or 3,309 with `mldsa65-consensus`.
const MAX_SIG: usize = ctypes::commit::MAX_SIGNATURE_SIZE;
/// Signature lengths that pass `MaxSignatureSize` and lengths that do not.
const SIGNATURE_OK: &[usize] = &[1, MAX_SIG];
const SIGNATURE_BAD: &[usize] = &[0, MAX_SIG + 1];
/// Bytes per commit signature in `MaxCommitBytes`: 109 + 2 in celestia-core
/// v0.42, 3,355 + 3 in celestia-core#3891 (`mldsa65-consensus`).
const COMMIT_SIG_BYTES: i64 = if ctypes::pubkey::MLDSA65_CONSENSUS {
    3358
} else {
    111
};

fn bytes(len: usize) -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(any::<u8>(), len)
}

/// Bytes of one of the given lengths.
fn bytes_of(lens: &'static [usize]) -> impl Strategy<Value = Vec<u8>> {
    proptest::sample::select(lens).prop_flat_map(bytes)
}

fn time() -> impl Strategy<Value = Time> {
    prop_oneof![
        1 => Just(Time::ZERO),
        3 => (1_600_000_000i64..1_900_000_000, 0i32..1_000_000_000)
            .prop_map(|(seconds, nanos)| Time::from_unix(seconds, nanos)),
    ]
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
        4 => complete_block_id(),
        1 => Just(BlockId::default()),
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

/// Commit signatures of each flag, with fields at the edges of the rules.
fn any_commit_sig() -> impl Strategy<Value = CommitSig> {
    (
        proptest::sample::select(&[0u8, 1, 1, 2, 2, 2, 3, 3, 4, 255][..]),
        prop_oneof![1 => bytes_of(&[0, 19, 21]), 3 => bytes(20)],
        time(),
        prop_oneof![1 => bytes_of(SIGNATURE_BAD), 3 => bytes_of(&[1, 63, MAX_SIG])],
    )
        .prop_map(
            |(block_id_flag, validator_address, timestamp, signature)| CommitSig {
                block_id_flag,
                validator_address,
                timestamp,
                signature,
            },
        )
}

/// A commit signature that is valid.
fn valid_commit_sig() -> impl Strategy<Value = CommitSig> {
    prop_oneof![
        1 => Just(CommitSig::absent()),
        4 => (
            proptest::sample::select(&[BLOCK_ID_FLAG_COMMIT, BLOCK_ID_FLAG_NIL][..]),
            bytes(20),
            time(),
            bytes_of(SIGNATURE_OK),
        )
            .prop_map(|(block_id_flag, validator_address, timestamp, signature)| CommitSig {
                block_id_flag,
                validator_address,
                timestamp,
                signature,
            }),
    ]
}

/// The rule of `CommitSig.ValidateBasic`.
fn commit_sig_is_valid(sig: &CommitSig) -> bool {
    match sig.block_id_flag {
        1 => {
            sig.validator_address.is_empty()
                && sig.timestamp == Time::ZERO
                && sig.signature.is_empty()
        }
        2 | 3 => sig.validator_address.len() == 20 && (1..=MAX_SIG).contains(&sig.signature.len()),
        _ => false,
    }
}

/// The rule of `Commit.ValidateBasic`.
fn commit_is_valid(commit: &Commit) -> bool {
    if commit.height < 0 || commit.round < 0 {
        return false;
    }
    commit.height == 0
        || (!block_id_is_zero(&commit.block_id)
            && block_id_is_valid(&commit.block_id)
            && !commit.signatures.is_empty()
            && commit.signatures.iter().all(commit_sig_is_valid))
}

fn uvarint(mut n: u64) -> Vec<u8> {
    let mut out = Vec::new();
    while n >= 0x80 {
        out.push(u8::try_from(n & 0x7f).unwrap() | 0x80);
        n >>= 7;
    }
    out.push(u8::try_from(n).unwrap());
    out
}

fn bytes_field(tag: u8, value: &[u8]) -> Vec<u8> {
    let mut out = vec![tag << 3 | 2];
    out.extend(uvarint(u64::try_from(value.len()).unwrap()));
    out.extend_from_slice(value);
    out
}

/// A commit signature as protobuf: the flag, the address, the timestamp
/// (always written) and the signature.
fn commit_sig_bytes(sig: &CommitSig) -> Vec<u8> {
    let mut out = Vec::new();
    if sig.block_id_flag != 0 {
        out.push(1 << 3);
        out.extend(uvarint(u64::from(sig.block_id_flag)));
    }
    if !sig.validator_address.is_empty() {
        out.extend(bytes_field(2, &sig.validator_address));
    }
    let proto = sig.timestamp.to_proto();
    let mut timestamp = Vec::new();
    if proto.seconds != 0 {
        timestamp.push(1 << 3);
        timestamp.extend(uvarint(u64::from_ne_bytes(proto.seconds.to_ne_bytes())));
    }
    if proto.nanos != 0 {
        timestamp.push(2 << 3);
        timestamp.extend(uvarint(u64::try_from(proto.nanos).unwrap()));
    }
    out.extend(bytes_field(3, &timestamp));
    if !sig.signature.is_empty() {
        out.extend(bytes_field(4, &sig.signature));
    }
    out
}

/// What one validator did in a round.
#[derive(Debug, Clone)]
enum Cast {
    Absent,
    Nil,
    Block,
}

/// A cast with the address, the time, the signature, the extension and the
/// extension signature of the vote.
type CastVote = (Cast, Vec<u8>, Time, Vec<u8>, Vec<u8>, Vec<u8>);

fn casts() -> impl Strategy<Value = Vec<CastVote>> {
    proptest::collection::vec(
        (
            prop_oneof![1 => Just(Cast::Absent), 1 => Just(Cast::Nil), 2 => Just(Cast::Block)],
            bytes(20),
            time(),
            bytes_of(&[1, 64]),
            bytes_of(&[0, 5]),
            bytes_of(&[0, 64]),
        ),
        1..8,
    )
}

fn validator(seed: u8, power: i64) -> Validator {
    let private = crypto::ed25519::private_key_from_seed(&[seed; 32]);
    let public = crypto::ed25519::public_key_from_private_key(&private).unwrap();
    Validator::new(PubKey::Ed25519(public), power)
}

fn validator_set(seeds: &[u8]) -> ValidatorSet {
    let list: Vec<Validator> = seeds.iter().map(|seed| validator(*seed, 10)).collect();
    ValidatorSet::new(&list).unwrap()
}

/// A header that passes `ValidateBasic`.
fn valid_header() -> impl Strategy<Value = Header> {
    let maybe_hash = || prop_oneof![3 => bytes(32), 1 => Just(Vec::new())];
    (
        (
            0u64..5,
            // Height 1 has a last commit at height 0.
            prop_oneof![1 => Just(1i64), 6 => 2i64..1_000_000],
            time(),
            any_block_id().prop_filter("valid", block_id_is_valid),
        ),
        (
            bytes(32),
            maybe_hash(),
            maybe_hash(),
            maybe_hash(),
            maybe_hash(),
        ),
        bytes(20),
    )
        .prop_map(
            |(
                (app, height, time, last_block_id),
                (
                    validators_hash,
                    next_validators_hash,
                    consensus_hash,
                    app_hash,
                    last_results_hash,
                ),
                proposer_address,
            )| Header {
                version: Consensus { block: 11, app },
                chain_id: CHAIN_ID.to_owned(),
                height,
                time,
                last_block_id,
                last_commit_hash: Vec::new(),
                data_hash: Vec::new(),
                validators_hash,
                next_validators_hash,
                consensus_hash,
                app_hash,
                last_results_hash,
                evidence_hash: Vec::new(),
                proposer_address,
            },
        )
}

/// A valid commit for `block_id` at `height`.
fn commit_for(height: i64, block_id: BlockId, signatures: Vec<CommitSig>) -> Commit {
    Commit {
        height,
        round: 0,
        block_id,
        signatures,
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(192))]

    /// A commit signature is valid by the rule of its flag: an absent one
    /// has no address, no time and no signature; one for a block or for
    /// nil has an address of 20 bytes and a signature of 1 to
    /// `MaxSignatureSize` bytes;
    /// no other flag is valid. The validating conversion from protobuf
    /// accepts exactly the valid ones and gives the same value back. The
    /// block ID of a signature is the block ID of the commit only for the
    /// block flag.
    #[test]
    fn a_commit_signature_is_valid_by_the_rule_of_its_flag(
        sig in any_commit_sig(),
        commit_id in complete_block_id(),
    ) {
        let valid = commit_sig_is_valid(&sig);
        prop_assert_eq!(sig.validate_basic().is_ok(), valid, "{:?}", sig);
        let proto = sig.to_proto();
        prop_assert_eq!(CommitSig::from_proto_unvalidated(&proto).unwrap(), sig.clone());
        let read = CommitSig::from_proto(&proto);
        prop_assert_eq!(read.is_ok(), valid);
        if let Ok(read) = read {
            prop_assert_eq!(read, sig.clone());
        }
        let block_id = sig.block_id(&commit_id);
        match sig.block_id_flag {
            BLOCK_ID_FLAG_COMMIT => prop_assert_eq!(block_id.unwrap(), commit_id),
            BLOCK_ID_FLAG_ABSENT | BLOCK_ID_FLAG_NIL => {
                prop_assert_eq!(block_id.unwrap(), BlockId::default());
            }
            _ => prop_assert!(block_id.is_err()),
        }
    }

    /// An extended signature must first be a valid commit signature. For a
    /// block it may then carry any extension with a signature of up to
    /// `MaxSignatureSize` bytes; for nil or absent, an extension needs an extension
    /// signature. With extensions on, a block signature must have an
    /// extension signature and no other signature may have an extension or
    /// its signature; with extensions off, nothing may have either.
    #[test]
    fn an_extended_signature_adds_the_extension_rules(
        commit_sig in prop_oneof![3 => valid_commit_sig(), 1 => any_commit_sig()],
        extension in bytes_of(&[0, 1, 40]),
        extension_signature in bytes_of(&[0, 1, MAX_SIG, MAX_SIG + 1]),
    ) {
        let sig = ExtendedCommitSig { commit_sig, extension, extension_signature };
        let for_block = sig.commit_sig.block_id_flag == BLOCK_ID_FLAG_COMMIT;
        let valid = commit_sig_is_valid(&sig.commit_sig)
            && if for_block {
                sig.extension_signature.len() <= MAX_SIG
            } else {
                sig.extension.is_empty() || !sig.extension_signature.is_empty()
            };
        prop_assert_eq!(sig.validate_basic().is_ok(), valid, "{:?}", sig);
        let read = ExtendedCommitSig::from_proto(&sig.to_proto());
        prop_assert_eq!(read.is_ok(), valid);
        if let Ok(read) = read {
            prop_assert_eq!(read, sig.clone());
        }

        let on = if for_block {
            !sig.extension_signature.is_empty()
        } else {
            sig.extension.is_empty() && sig.extension_signature.is_empty()
        };
        prop_assert_eq!(sig.ensure_extension(true).is_ok(), on, "{:?}", sig);
        let off = sig.extension.is_empty() && sig.extension_signature.is_empty();
        prop_assert_eq!(sig.ensure_extension(false).is_ok(), off, "{:?}", sig);
        let whole = ExtendedCommit {
            height: 1,
            round: 0,
            block_id: BlockId::default(),
            extended_signatures: vec![ExtendedCommitSig::absent(), sig],
        };
        prop_assert_eq!(whole.ensure_extensions(true).is_ok(), on);
        prop_assert_eq!(whole.ensure_extensions(false).is_ok(), off);
    }

    /// A commit is valid when its height and round are not negative and,
    /// above height 0, it names a valid block that is not nil and all its
    /// signatures (one or more) are valid. At height 0 nothing else is
    /// checked. The conversion from protobuf also checks the block ID and
    /// each signature at height 0.
    #[test]
    fn a_commit_is_valid_when_each_part_is(
        height in prop_oneof![Just(-1i64), Just(0i64), 1i64..1000],
        round in prop_oneof![1 => Just(-1i32), 5 => 0i32..5],
        block_id in any_block_id(),
        signatures in proptest::collection::vec(
            prop_oneof![6 => valid_commit_sig(), 1 => any_commit_sig()],
            0..5,
        ),
    ) {
        let commit = Commit { height, round, block_id, signatures };
        let valid = commit_is_valid(&commit);
        prop_assert_eq!(commit.validate_basic().is_ok(), valid, "{:?}", commit);
        prop_assert_eq!(commit.size(), commit.signatures.len());

        let proto = commit.to_proto();
        prop_assert_eq!(Commit::from_proto_unvalidated(&proto).unwrap(), commit.clone());
        let read = Commit::from_proto(&proto);
        let parts_valid = block_id_is_valid(&commit.block_id)
            && commit.signatures.iter().all(commit_sig_is_valid);
        prop_assert_eq!(read.is_ok(), valid && parts_valid, "{:?}", commit);
        if let Ok(read) = read {
            prop_assert_eq!(read, commit.clone());
        }

        // The extended form has the same rule, without the check of the
        // block ID's lengths.
        let extended = commit.wrapped_extended_commit();
        let extended_valid = height >= 0
            && round >= 0
            && (height == 0
                || (!block_id_is_zero(&commit.block_id)
                    && !commit.signatures.is_empty()
                    && commit.signatures.iter().all(commit_sig_is_valid)));
        prop_assert_eq!(extended.validate_basic().is_ok(), extended_valid, "{:?}", extended);
        prop_assert_eq!(extended.to_commit(), commit);
    }

    /// The precommits of a round make a commit, and the commit gives the
    /// same votes back: a vote for a complete block ID becomes a block
    /// signature, a vote for nil a nil signature, and a validator that did
    /// not vote an absent one. The extended commit also keeps the
    /// extensions. A vote for a block ID that is neither nil nor complete
    /// has no commit signature, and an index outside the commit has no
    /// vote.
    #[test]
    fn a_commit_gives_back_the_votes_it_was_made_from(
        casts in casts(),
        block_id in complete_block_id(),
        height in 1i64..1000,
        round in 0i32..5,
        partial in any_block_id(),
    ) {
        let mut votes = Vec::new();
        let mut signatures = Vec::new();
        let mut extended_signatures = Vec::new();
        for (index, (cast, address, timestamp, signature, extension, extension_signature)) in
            casts.iter().enumerate()
        {
            let index = i32::try_from(index).unwrap();
            let vote = match cast {
                Cast::Absent => {
                    signatures.push(CommitSig::absent());
                    extended_signatures.push(ExtendedCommitSig::absent());
                    Vote {
                        vote_type: PRECOMMIT_TYPE,
                        height,
                        round,
                        validator_index: index,
                        ..Vote::default()
                    }
                }
                Cast::Nil | Cast::Block => {
                    let vote = Vote {
                        vote_type: PRECOMMIT_TYPE,
                        height,
                        round,
                        block_id: if matches!(cast, Cast::Block) {
                            block_id.clone()
                        } else {
                            BlockId::default()
                        },
                        timestamp: *timestamp,
                        validator_address: address.clone(),
                        validator_index: index,
                        signature: signature.clone(),
                        extension: extension.clone(),
                        extension_signature: extension_signature.clone(),
                    };
                    let sig = vote.commit_sig().unwrap();
                    let flag = if matches!(cast, Cast::Block) {
                        BLOCK_ID_FLAG_COMMIT
                    } else {
                        BLOCK_ID_FLAG_NIL
                    };
                    prop_assert_eq!(sig.block_id_flag, flag);
                    prop_assert!(commit_sig_is_valid(&sig));
                    signatures.push(sig);
                    extended_signatures.push(vote.extended_commit_sig().unwrap());
                    vote
                }
            };
            votes.push(vote);
        }
        let commit = Commit { height, round, block_id: block_id.clone(), signatures };
        let extended = ExtendedCommit { height, round, block_id, extended_signatures };
        prop_assert!(commit.validate_basic().is_ok());
        prop_assert_eq!(extended.to_commit(), commit.clone());
        prop_assert!(extended.is_commit());
        let voted: Vec<bool> = casts.iter().map(|cast| !matches!(cast.0, Cast::Absent)).collect();
        prop_assert_eq!(extended.bit_array(), voted);
        for (index, vote) in votes.iter().enumerate() {
            let index = i32::try_from(index).unwrap();
            prop_assert_eq!(&extended.get_extended_vote(index).unwrap(), vote);
            let plain = Vote {
                extension: Vec::new(),
                extension_signature: Vec::new(),
                ..vote.clone()
            };
            prop_assert_eq!(commit.get_vote(index).unwrap(), plain);
        }
        let end = i32::try_from(votes.len()).unwrap();
        prop_assert!(commit.get_vote(end).is_err());
        prop_assert!(commit.get_vote(-1).is_err());
        prop_assert!(extended.get_extended_vote(end).is_err());
        prop_assert!(extended.get_extended_vote(-1).is_err());

        // A vote for another kind of block ID.
        let vote = Vote { block_id: partial.clone(), ..votes[0].clone() };
        let convertible = block_id_is_complete(&partial) || block_id_is_zero(&partial);
        prop_assert_eq!(vote.commit_sig().is_ok(), convertible, "{:?}", partial);
        prop_assert_eq!(vote.extended_commit_sig().is_ok(), convertible);
    }

    /// The commit hash is the Merkle root of the signatures as protobuf,
    /// in order. It does not cover the height, the round or the block ID,
    /// and it changes when a field of one signature changes.
    #[test]
    fn the_commit_hash_is_the_root_of_the_signatures(
        signatures in proptest::collection::vec(any_commit_sig(), 0..6),
        other in (any::<i64>(), any::<i32>(), any_block_id()),
        pick in any::<proptest::sample::Index>(),
        field in 0u8..4,
    ) {
        let commit = commit_for(7, BlockId::default(), signatures.clone());
        let leaves: Vec<Vec<u8>> = signatures.iter().map(commit_sig_bytes).collect();
        prop_assert_eq!(commit.hash(), hash_from_byte_slices(&leaves));
        let moved = Commit { height: other.0, round: other.1, block_id: other.2, signatures: signatures.clone() };
        prop_assert_eq!(moved.hash(), commit.hash());

        if !signatures.is_empty() {
            let at = pick.index(signatures.len());
            let mut changed = commit.clone();
            let sig = &mut changed.signatures[at];
            match field {
                0 => sig.block_id_flag ^= 1,
                1 => sig.validator_address.push(0),
                2 => sig.timestamp = Time::from_unix(sig.timestamp.to_proto().seconds + 1, 0),
                _ => sig.signature.push(0),
            }
            prop_assert_ne!(changed.hash(), commit.hash());
        }
    }

    /// A made block has the hashes of its parts in its header and is
    /// valid; its hash is the hash of the header. A header with another
    /// last commit hash, data hash or evidence hash is refused, and so is
    /// a block without a last commit, which also has no hash. A valid
    /// block decodes from its bytes to the same block.
    #[test]
    fn a_block_is_valid_only_with_the_hashes_of_its_parts(
        header in valid_header(),
        txs in proptest::collection::vec(bytes_of(&[1, 30]), 0..4),
        square_size in 0u64..64,
        data_root in prop_oneof![Just(None), bytes(32).prop_map(Some)],
        last_id in complete_block_id(),
        signatures in proptest::collection::vec(valid_commit_sig(), 1..4),
        wrong in bytes(32),
        which in 0u8..3,
    ) {
        let txs: Vec<Tx> = txs.into_iter().map(Tx).collect();
        let commit = commit_for(header.height - 1, last_id, signatures);
        let data = Data::new(txs.clone(), square_size, data_root.clone());
        let mut block = Block::make(header.height, data, Some(commit.clone()), Vec::new());
        prop_assert_eq!(block.header.version.block, 11);
        prop_assert_eq!(&block.header.last_commit_hash, &commit.hash());
        let data_hash = data_root.unwrap_or_else(|| ctypes::txs_hash(&txs));
        prop_assert_eq!(&block.header.data_hash, &data_hash);
        // The root of no evidence is the hash of no bytes.
        prop_assert_eq!(&block.header.evidence_hash, &hash::sha256(b"").to_vec());
        // `MakeBlock` leaves the other fields of the header to the caller.
        let made = block.header.clone();
        block.header = Header {
            last_commit_hash: made.last_commit_hash,
            data_hash: made.data_hash,
            evidence_hash: made.evidence_hash,
            ..header
        };
        prop_assert!(block.validate_basic().is_ok(), "{:?}", block.validate_basic());
        let block_hash = block.hash().unwrap();
        prop_assert_eq!(Some(block_hash.clone()), block.header.hash());
        prop_assert!(block.hashes_to(&block_hash));
        prop_assert!(!block.hashes_to(&wrong));
        prop_assert!(!block.hashes_to(&[]));

        let encoded = block.to_proto().unwrap().encode_to_vec();
        prop_assert_eq!(block.size(), encoded.len());
        let decoded = Block::decode(&encoded).unwrap();
        prop_assert_eq!(decoded.to_proto().unwrap().encode_to_vec(), encoded);
        prop_assert_eq!(&decoded.header, &block.header);
        prop_assert_eq!(&decoded.last_commit, &block.last_commit);

        let mut bad = Block::new(
            block.header.clone(),
            block.data.clone(),
            block.evidence.clone(),
            block.last_commit.clone(),
        );
        let field = match which {
            0 => {
                bad.header.last_commit_hash = wrong;
                "wrong Header.LastCommitHash"
            }
            1 => {
                bad.header.data_hash = wrong;
                "wrong Header.DataHash"
            }
            _ => {
                bad.header.evidence_hash = wrong;
                "wrong Header.EvidenceHash"
            }
        };
        let error = bad.validate_basic().unwrap_err().to_string();
        prop_assert!(error.starts_with(field), "{}", error);
        prop_assert!(Block::decode(&bad.to_proto().unwrap().encode_to_vec()).is_err());

        // The last commit itself must be valid, also when its hash is the
        // one in the header. A commit at height 0 (the last commit of the
        // block at height 1) is the exception: its signatures are not
        // checked.
        let mut unsigned = commit;
        unsigned.signatures[0] = CommitSig { block_id_flag: BLOCK_ID_FLAG_COMMIT, ..CommitSig::absent() };
        let mut bad = Block::new(block.header.clone(), block.data.clone(), block.evidence.clone(), None);
        bad.header.last_commit_hash = unsigned.hash();
        bad.last_commit = Some(unsigned);
        let result = bad.validate_basic();
        if block.header.height == 1 {
            prop_assert!(result.is_ok(), "{:?}", result);
        } else {
            let error = result.unwrap_err().to_string();
            prop_assert!(error.starts_with("wrong LastCommit: "), "{}", error);
        }

        let mut orphan = Block::new(block.header.clone(), block.data.clone(), block.evidence.clone(), None);
        prop_assert_eq!(orphan.validate_basic().unwrap_err().to_string(), "nil LastCommit");
        prop_assert_eq!(orphan.hash(), None);
        prop_assert!(!orphan.hashes_to(&block_hash));
    }

    /// The room for transactions is the block limit less 11 bytes of
    /// framing, 623 bytes of header, a commit of 91 bytes plus
    /// `COMMIT_SIG_BYTES` for each validator, and the evidence. A limit that leaves less than
    /// zero bytes is an error; one that leaves zero bytes is not.
    #[test]
    fn the_data_limit_leaves_room_for_header_commit_and_evidence(
        max_bytes in prop_oneof![0i64..20_000, 0i64..200_000_000],
        evidence_bytes in prop_oneof![Just(0i64), 0i64..20_000],
        validators in 0usize..150,
        near in proptest::option::of(-1i64..2),
    ) {
        let count = i64::try_from(validators).unwrap();
        let commit = 91 + COMMIT_SIG_BYTES * count;
        // Some limits are at the edge: one byte short, exact, one over.
        let max_bytes = near.map_or(max_bytes, |room| 11 + 623 + commit + evidence_bytes + room);
        prop_assert_eq!(max_commit_bytes(validators), commit);
        let room = max_bytes - 11 - 623 - commit - evidence_bytes;
        let result = max_data_bytes(max_bytes, evidence_bytes, validators);
        if room >= 0 {
            prop_assert_eq!(result.unwrap(), room);
        } else {
            prop_assert!(result.is_err());
        }
        let no_evidence = max_data_bytes_no_evidence(max_bytes, validators);
        if room + evidence_bytes >= 0 {
            prop_assert_eq!(no_evidence.unwrap(), room + evidence_bytes);
        } else {
            prop_assert!(no_evidence.is_err());
        }
    }

    /// A signed header is valid for a chain when the header is of that
    /// chain and the commit is for the same height and for the hash of
    /// the header. A light block also needs the validator set that the
    /// header names. Both read back from protobuf.
    #[test]
    fn a_signed_header_needs_the_commit_of_its_header(
        header in valid_header(),
        seeds in proptest::collection::btree_set(any::<u8>(), 1..5),
        other_seed in any::<u8>(),
        parts in (1u32..100, bytes(32)),
        signatures in proptest::collection::vec(valid_commit_sig(), 1..4),
        wrong in bytes(32),
    ) {
        let seeds: Vec<u8> = seeds.into_iter().collect();
        let validators = validator_set(&seeds);
        let header = Header { validators_hash: validators.hash(), ..header };
        let block_id = BlockId {
            hash: header.hash().unwrap(),
            part_set_header: PartSetHeader { total: parts.0, hash: parts.1 },
        };
        let commit = commit_for(header.height, block_id, signatures);
        let signed = SignedHeader { header: Some(header.clone()), commit: Some(commit.clone()) };
        prop_assert!(signed.validate_basic(CHAIN_ID).is_ok(), "{:?}", signed.validate_basic(CHAIN_ID));
        prop_assert!(!signed.is_empty());
        prop_assert_eq!(&SignedHeader::from_proto(&signed.to_proto()).unwrap(), &signed);

        prop_assert!(signed.validate_basic("another-chain").is_err());
        let with = |header: Option<Header>, commit: Option<Commit>| SignedHeader { header, commit };
        prop_assert!(with(None, Some(commit.clone())).validate_basic(CHAIN_ID).is_err());
        prop_assert!(with(Some(header.clone()), None).validate_basic(CHAIN_ID).is_err());
        prop_assert!(with(None, None).is_empty());
        prop_assert!(!with(None, Some(commit.clone())).is_empty());
        prop_assert!(!with(Some(header.clone()), None).is_empty());
        let higher = Commit { height: commit.height + 1, ..commit.clone() };
        prop_assert!(with(Some(header.clone()), Some(higher)).validate_basic(CHAIN_ID).is_err());
        let mut elsewhere = commit.clone();
        elsewhere.block_id.hash = wrong.clone();
        prop_assert!(with(Some(header.clone()), Some(elsewhere)).validate_basic(CHAIN_ID).is_err());
        // The commit is for the whole header: a changed field is found.
        let changed = Header { app_hash: wrong, ..header.clone() };
        prop_assert!(with(Some(changed), Some(commit.clone())).validate_basic(CHAIN_ID).is_err());
        let invalid = Commit { round: -1, ..commit };
        prop_assert!(with(Some(header.clone()), Some(invalid)).validate_basic(CHAIN_ID).is_err());

        let light = LightBlock {
            signed_header: Some(signed.clone()),
            validator_set: Some(validators.clone()),
        };
        prop_assert!(light.validate_basic(CHAIN_ID).is_ok());
        prop_assert_eq!(light.header(), Some(&header));
        let read = LightBlock::from_proto(&light.to_proto().unwrap()).unwrap();
        prop_assert!(read.validate_basic(CHAIN_ID).is_ok());
        prop_assert_eq!(read.signed_header.as_ref(), Some(&signed));
        prop_assert_eq!(read.validator_set.as_ref().map(ValidatorSet::hash), Some(validators.hash()));
        prop_assert!(light.validate_basic("another-chain").is_err());

        let mut others = seeds.clone();
        if !others.contains(&other_seed) {
            others.push(other_seed);
            let light = LightBlock {
                signed_header: Some(signed.clone()),
                validator_set: Some(validator_set(&others)),
            };
            prop_assert!(light.validate_basic(CHAIN_ID).is_err());
        }
        let only = |signed_header, validator_set| LightBlock { signed_header, validator_set };
        prop_assert!(only(None, Some(validators)).validate_basic(CHAIN_ID).is_err());
        prop_assert!(only(Some(signed), None).validate_basic(CHAIN_ID).is_err());
    }
}
