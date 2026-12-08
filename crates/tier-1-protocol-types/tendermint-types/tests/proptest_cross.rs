//! Property tests that compare this crate with `ctypes`, the port of
//! celestia-core's `types` package that the node uses. The two crates
//! share no code for these functions (other protobuf bindings, another
//! time library), so each one is a reference for the other.

#![allow(clippy::expect_used, clippy::unwrap_used)]

use proptest::prelude::*;
use tendermint_types::canonical::canonical_time;
use tendermint_types::proto::google::Timestamp;
use tendermint_types::{
    BlockId, BlockIdFlag, Commit, CommitSig, ConsensusVersion, Header, PartSetHeader, Proposal,
    PublicKey, SignedMsgType, Validator, ValidatorSet, Vote,
};

fn hash32() -> impl Strategy<Value = [u8; 32]> {
    any::<[u8; 32]>()
}

/// Seconds and nanoseconds of a time from year 1 to 9999.
fn time() -> impl Strategy<Value = (i64, i32)> {
    (
        prop_oneof![
            1_600_000_000i64..1_900_000_000,
            -62_135_596_800i64..253_402_300_800,
            Just(-62_135_596_800i64),
            Just(253_402_300_799i64),
            Just(0i64),
            951_782_400i64..951_955_200,
        ],
        prop_oneof![
            Just(0i32),
            0i32..1_000_000_000,
            (0i32..1000).prop_map(|ms| ms * 1_000_000),
            Just(999_999_999i32)
        ],
    )
}

/// Go's zero `time.Time` (year 1) as seconds and nanoseconds.
const GO_ZERO_TIME: (i64, i32) = (-62_135_596_800, 0);

fn timestamp((seconds, nanos): (i64, i32)) -> Timestamp {
    Timestamp { seconds, nanos }
}

/// A complete block ID, or the nil one.
fn block_id() -> impl Strategy<Value = BlockId> {
    prop_oneof![
        4 => (hash32(), 1u32..100, hash32()).prop_map(|(hash, total, parts)| BlockId {
            hash: Some(hash),
            part_set_header: PartSetHeader { total, hash: Some(parts) },
        }),
        1 => Just(BlockId::default()),
    ]
}

fn other_block_id(id: &BlockId) -> ctypes::BlockId {
    ctypes::BlockId {
        hash: id.hash.map_or_else(Vec::new, |hash| hash.to_vec()),
        part_set_header: ctypes::part_set::PartSetHeader {
            total: id.part_set_header.total,
            hash: id
                .part_set_header
                .hash
                .map_or_else(Vec::new, |hash| hash.to_vec()),
        },
    }
}

fn other_time((seconds, nanos): (i64, i32)) -> ctypes::time::Time {
    ctypes::time::Time::from_unix(seconds, nanos)
}

fn bytes_of(hash: Option<[u8; 32]>) -> Vec<u8> {
    hash.map_or_else(Vec::new, |hash| hash.to_vec())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    /// Both crates give the same header hash for the same fields.
    #[test]
    fn header_hashes_agree(
        (block, app, chain_id, height, time) in (0u64..20, 0u64..20, "[a-z0-9-]{0,20}", prop_oneof![Just(0i64), 1i64..1_000_000, Just(i64::MAX)], time()),
        last_block_id in block_id(),
        hashes in proptest::collection::vec(proptest::option::weighted(0.8, hash32()), 6),
        validators_hash in hash32(),
        app_hash in proptest::collection::vec(any::<u8>(), 0..40),
        proposer_address in any::<[u8; 20]>(),
    ) {
        let header = Header {
            version: ConsensusVersion { block, app },
            chain_id: chain_id.clone(),
            height,
            time: timestamp(time),
            last_block_id: last_block_id.clone(),
            last_commit_hash: hashes[0],
            data_hash: hashes[1],
            validators_hash: Some(validators_hash),
            next_validators_hash: hashes[2],
            consensus_hash: hashes[3],
            app_hash: app_hash.clone(),
            last_results_hash: hashes[4],
            evidence_hash: hashes[5],
            proposer_address,
        };
        let other = ctypes::Header {
            version: ctypes::Consensus { block, app },
            chain_id,
            height,
            time: other_time(time),
            last_block_id: other_block_id(&last_block_id),
            last_commit_hash: bytes_of(hashes[0]),
            data_hash: bytes_of(hashes[1]),
            validators_hash: validators_hash.to_vec(),
            next_validators_hash: bytes_of(hashes[2]),
            consensus_hash: bytes_of(hashes[3]),
            app_hash,
            last_results_hash: bytes_of(hashes[4]),
            evidence_hash: bytes_of(hashes[5]),
            proposer_address: proposer_address.to_vec(),
        };
        prop_assert_eq!(header.hash().map(|hash| hash.to_vec()), other.hash());
        let without = Header { validators_hash: None, ..header };
        prop_assert_eq!(without.hash(), None);
    }

    /// Both crates give the same sign bytes for a vote, its extension and
    /// a proposal, and the same protobuf bytes for both messages. A message
    /// without a time has Go's zero time.
    #[test]
    fn sign_bytes_agree(
        (precommit, height, round, pol_round) in (any::<bool>(), 0i64..=i64::MAX, 0i32..=i32::MAX, -1i32..100),
        block_id in block_id(),
        time in proptest::option::weighted(0.8, time()),
        chain_id in "[a-zA-Z0-9-]{0,30}",
        extension in proptest::collection::vec(any::<u8>(), 0..40),
    ) {
        let vote = Vote {
            ty: if precommit { SignedMsgType::Precommit } else { SignedMsgType::Prevote },
            height,
            round,
            block_id: block_id.clone(),
            timestamp: time.map(timestamp),
            validator_address: [3; 20],
            validator_index: 1,
            signature: vec![1; 64],
            extension: extension.clone(),
            extension_signature: Vec::new(),
        };
        let other = ctypes::Vote {
            vote_type: if precommit { ctypes::vote::PRECOMMIT_TYPE } else { ctypes::vote::PREVOTE_TYPE },
            height,
            round,
            block_id: other_block_id(&block_id),
            timestamp: other_time(time.unwrap_or(GO_ZERO_TIME)),
            validator_address: vec![3; 20],
            validator_index: 1,
            signature: vec![1; 64],
            extension,
            extension_signature: Vec::new(),
        }
        .to_proto();
        prop_assert_eq!(vote.sign_bytes(&chain_id).unwrap(), ctypes::canonical::vote_sign_bytes(&chain_id, &other).unwrap());
        prop_assert_eq!(prost::Message::encode_to_vec(&vote.to_proto()), prost::Message::encode_to_vec(&other));
        prop_assert_eq!(
            vote.extension_sign_bytes(&chain_id).unwrap(),
            ctypes::canonical::vote_extension_sign_bytes(&chain_id, &other)
        );

        let proposal = Proposal {
            height,
            round,
            pol_round,
            block_id: block_id.clone(),
            timestamp: time.map(timestamp),
            signature: vec![2; 64],
        };
        let other = ctypes::proto::types::Proposal {
            r#type: ctypes::vote::PROPOSAL_TYPE,
            height,
            round,
            pol_round,
            block_id: Some(other_block_id(&block_id).to_proto()),
            timestamp: Some(other_time(time.unwrap_or(GO_ZERO_TIME)).to_proto()),
            signature: vec![2; 64],
        };
        prop_assert_eq!(prost::Message::encode_to_vec(&proposal.to_proto()), prost::Message::encode_to_vec(&other));
        prop_assert_eq!(
            proposal.sign_bytes(&chain_id).unwrap(),
            ctypes::canonical::proposal_sign_bytes(&chain_id, &other).unwrap()
        );
    }

    /// Both crates write the same canonical time string.
    #[test]
    fn canonical_time_strings_agree(time in time()) {
        prop_assert_eq!(canonical_time(&timestamp(time)).unwrap(), other_time(time).canonical_string());
    }

    /// Both crates give the same validator-set hash and the same commit
    /// hash. An absent signature has Go's zero time in the commit hash.
    #[test]
    fn validator_set_and_commit_hashes_agree(
        members in proptest::collection::btree_map(1u8..60, prop_oneof![1i64..4, 1i64..1000], 1..8),
        block_id in block_id(),
        sigs in proptest::collection::vec((0u8..3, time(), proptest::collection::vec(any::<u8>(), 1..65)), 1..6),
        (height, round) in (1i64..1000, 0i32..10),
    ) {
        let key = |seed: u8| {
            let private = crypto::ed25519::private_key_from_seed(&[seed; 32]);
            crypto::ed25519::public_key_from_private_key(&private).unwrap()
        };
        let validators: Vec<Validator> = members.iter().map(|(seed, power)| Validator::new(PublicKey::Ed25519(key(*seed)), *power)).collect();
        let set = ValidatorSet::new(validators).unwrap();
        let others: Vec<ctypes::Validator> = members
            .iter()
            .map(|(seed, power)| ctypes::Validator::new(ctypes::PubKey::Ed25519(key(*seed)), *power))
            .collect();
        let other_set = ctypes::ValidatorSet::new(&others).unwrap();
        prop_assert_eq!(set.hash().unwrap().to_vec(), other_set.hash());
        prop_assert_eq!(set.total_voting_power().unwrap(), other_set.total_voting_power());
        let order: Vec<Vec<u8>> = set.validators.iter().map(|v| v.address.to_vec()).collect();
        let other_order: Vec<Vec<u8>> = other_set.validators.iter().map(|v| v.address.clone()).collect();
        prop_assert_eq!(order, other_order);

        let mut signatures = Vec::new();
        let mut other_signatures = Vec::new();
        for (index, (kind, time, signature)) in sigs.iter().enumerate() {
            let address = [u8::try_from(index).unwrap() + 1; 20];
            if *kind == 0 {
                signatures.push(CommitSig::absent());
                other_signatures.push(ctypes::CommitSig::absent());
            } else {
                signatures.push(CommitSig {
                    block_id_flag: if *kind == 1 { BlockIdFlag::Commit } else { BlockIdFlag::Nil },
                    validator_address: Some(address),
                    timestamp: Some(timestamp(*time)),
                    signature: signature.clone(),
                });
                other_signatures.push(ctypes::CommitSig {
                    block_id_flag: if *kind == 1 { ctypes::commit::BLOCK_ID_FLAG_COMMIT } else { ctypes::commit::BLOCK_ID_FLAG_NIL },
                    validator_address: address.to_vec(),
                    timestamp: other_time(*time),
                    signature: signature.clone(),
                });
            }
        }
        let commit = Commit { height, round, block_id: block_id.clone(), signatures };
        let other = ctypes::Commit { height, round, block_id: other_block_id(&block_id), signatures: other_signatures };
        prop_assert_eq!(commit.hash().to_vec(), other.hash());
    }
}
