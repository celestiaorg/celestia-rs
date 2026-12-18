//! Helpers shared by the light client tests: a set of three validators
//! and light blocks that they sign.
#![allow(
    dead_code,
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test helpers: not every test file uses every helper, and failures panic"
)]

use ctypes::light::SignedHeader;
use ctypes::{
    BLOCK_ID_FLAG_COMMIT, BlockId, Commit, CommitSig, ConsensusParams, Header, LightBlock,
    PartSetHeader, PubKey, Time, Validator, ValidatorSet, Vote,
};

/// Block time of height 0.
pub const T0: i64 = 1_800_000_000;

type Key = crypto::ed25519::PrivateKeyBytes;

pub fn keys(first_seed: u8) -> Vec<Key> {
    (first_seed..first_seed + 3)
        .map(|i| crypto::ed25519::private_key_from_seed(&[i; 32]))
        .collect()
}

pub fn pub_key(k: &Key) -> PubKey {
    PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(k).unwrap())
}

pub fn validators(first_seed: u8) -> ValidatorSet {
    let vals: Vec<Validator> = keys(first_seed)
        .iter()
        .map(|k| Validator::new(pub_key(k), 10))
        .collect();
    ValidatorSet::new(&vals).unwrap()
}

/// The light block of `height` on chain `chain_id` with block time
/// `seconds`, signed by all validators. `fork` changes the app hash, so
/// two blocks of one height with different `fork` values are a fork that
/// the validators signed.
pub fn light_block_on(chain_id: &str, height: i64, seconds: i64, fork: u8) -> LightBlock {
    light_block_with(chain_id, height, seconds, |header| {
        header.app_hash[0] += fork;
    })
}

/// As [`light_block_on`] with fork 0, but `edit` changes the header
/// before the validators sign it.
pub fn light_block_with(
    chain_id: &str,
    height: i64,
    seconds: i64,
    edit: impl Fn(&mut Header),
) -> LightBlock {
    let vals = validators(1);
    let mark = u8::try_from(height).unwrap();
    let mut header = Header {
        version: ctypes::Consensus {
            block: ctypes::header::BLOCK_PROTOCOL,
            app: 10,
        },
        chain_id: chain_id.into(),
        height,
        time: Time::from_unix(seconds, 123_456_789),
        last_block_id: BlockId {
            hash: vec![mark; 32],
            part_set_header: PartSetHeader {
                total: 3,
                hash: vec![mark + 1; 32],
            },
        },
        last_commit_hash: vec![mark + 2; 32],
        data_hash: vec![mark + 3; 32],
        validators_hash: vals.hash(),
        next_validators_hash: vals.hash(),
        consensus_hash: ConsensusParams::default_params().hash(),
        app_hash: vec![0xa0 + mark; 32],
        last_results_hash: vec![0x50 + mark; 32],
        evidence_hash: vec![0; 32],
        proposer_address: vals.validators[0].address.clone(),
    };
    edit(&mut header);
    let block_id = BlockId {
        hash: header.hash().unwrap(),
        part_set_header: PartSetHeader {
            total: 1,
            hash: vec![mark; 32],
        },
    };
    let signatures = vals
        .validators
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let key = keys(1)
                .into_iter()
                .find(|k| pub_key(k).address() == v.address)
                .unwrap();
            let vote = Vote {
                vote_type: ctypes::vote::PRECOMMIT_TYPE,
                height,
                round: 1,
                block_id: block_id.clone(),
                timestamp: Time::from_unix(seconds + 1, 5),
                validator_address: v.address.clone(),
                validator_index: i32::try_from(i).unwrap(),
                ..Default::default()
            };
            let bytes = ctypes::canonical::vote_sign_bytes(chain_id, &vote.to_proto()).unwrap();
            CommitSig {
                block_id_flag: BLOCK_ID_FLAG_COMMIT,
                validator_address: v.address.clone(),
                timestamp: vote.timestamp,
                signature: crypto::ed25519::sign(&key, &bytes).unwrap().to_vec(),
            }
        })
        .collect();
    LightBlock {
        signed_header: Some(SignedHeader {
            header: Some(header),
            commit: Some(Commit {
                height,
                round: 1,
                block_id,
                signatures,
            }),
        }),
        validator_set: Some(vals),
    }
}
