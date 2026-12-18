//! ML-DSA-65 consensus keys: proto encoding, address, validator-set
//! hashing, vote/commit signature verification and the size limits that
//! signatures of 3,309 bytes need. Expected values marked "Go" come from
//! CometBFT v0.40.0 (`crypto/mldsa65`, `types`).

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code: a failed unwrap or panic is a test failure"
)]

use ctypes::commit::{
    BLOCK_ID_FLAG_COMMIT, Commit, CommitSig, MAX_COMMIT_SIG_BYTES, MAX_SIGNATURE_SIZE,
};
use ctypes::params::ConsensusParams;
#[cfg(feature = "mldsa65-consensus")]
use ctypes::params::is_valid_pubkey_type;
use ctypes::part_set::PartSetHeader;
use ctypes::proto::crypto::{PublicKey, public_key::Sum};
use ctypes::pubkey::{MLDSA65_KEY_TYPE, MLDSA65_PUB_KEY_SIZE, MLDSA65_SIGNATURE_SIZE, PubKey};
use ctypes::time::Time;
#[cfg(feature = "mldsa65-consensus")]
use ctypes::validation::verify_commit;
use ctypes::validator::Validator;
use ctypes::validator_set::ValidatorSet;
use ctypes::vote::{PRECOMMIT_TYPE, Vote};
use ctypes::{BlockId, gogo_decode};
use prost::Message;

/// `sha256("celestia mldsa65 validator")`, the seed of the
/// `vote-sign-bytes` case in `conformance/fixtures/crypto/mldsa65.json`.
fn seed() -> [u8; 32] {
    hash::sha256(b"celestia mldsa65 validator")
}

fn mldsa_key() -> PubKey {
    PubKey::new_mldsa65(crypto::mldsa65::public_key_from_seed(&seed()))
}

#[test]
fn key_type_and_sizes_match_cometbft() {
    assert_eq!(MLDSA65_KEY_TYPE, "ml_dsa_65");
    assert_eq!(MLDSA65_PUB_KEY_SIZE, 1952);
    assert_eq!(MLDSA65_SIGNATURE_SIZE, 3309);
    let pk = mldsa_key();
    assert_eq!(pk.key_type(), "ml_dsa_65");
    assert_eq!(pk.bytes().len(), 1952);
    assert!(!pk.supports_batch_verifier());
}

#[cfg(feature = "mldsa65-consensus")]
#[test]
fn proto_uses_field_4_and_round_trips() {
    let pk = mldsa_key();
    let proto = pk.to_proto();
    let bz = proto.encode_to_vec();
    // Field 4, wire type 2 (0x22), length 1952 as a varint (0xa0 0x0f).
    assert_eq!(&bz[..3], &[0x22, 0xa0, 0x0f]);
    assert_eq!(bz.len(), 3 + 1952);
    let decoded = gogo_decode::<PublicKey>(&bz).unwrap();
    assert_eq!(PubKey::from_proto(&decoded).unwrap(), pk);
}

#[test]
fn from_proto_rejects_wrong_size() {
    for n in [0usize, 32, 1951, 1953] {
        let err = PubKey::from_proto(&PublicKey {
            sum: Some(Sum::Mldsa65(vec![1; n])),
        })
        .unwrap_err();
        assert_eq!(
            err.to_string(),
            format!("invalid size for PubKeyMlDsa65. Got {n}, expected 1952")
        );
    }
}

#[test]
fn address_and_string_match_go() {
    let pk = mldsa_key();
    // Go: mldsa65.GenPrivKeyFromSeed(seed).PubKey().Address().
    assert_eq!(
        hex::encode(pk.address()),
        "3ab2c60831a283bb32c4516b7869143c71d430be"
    );
    assert!(
        pk.to_string()
            .starts_with("PubKeyMlDsa65{299D03DAA3CED4065278A77D6E")
    );
}

#[test]
fn verify_signature() {
    let pk = mldsa_key();
    let sig = crypto::mldsa65::sign(&seed(), b"vote sign bytes").unwrap();
    assert!(pk.verify_signature(b"vote sign bytes", &sig));
    assert!(!pk.verify_signature(b"vote sign bytez", &sig));
    assert!(!pk.verify_signature(b"vote sign bytes", &sig[..3308]));
    assert!(!pk.verify_signature(b"vote sign bytes", &[0; 64]));
}

#[test]
fn validator_set_hash_matches_go() {
    let ed = crypto::ed25519::public_key_from_private_key(
        &crypto::ed25519::private_key_from_secret(b"celestia-ed25519"),
    )
    .unwrap();
    let vals = ValidatorSet::new(&[
        Validator::new(mldsa_key(), 10),
        Validator::new(PubKey::Ed25519(ed), 7),
    ])
    .unwrap();
    vals.validate_basic().unwrap();
    // Go: types.NewValidatorSet([mldsa65 key (power 10), ed25519 key
    // GenPrivKeyFromSecret("celestia-ed25519") (power 7)]).Hash().
    assert_eq!(
        hex::encode(vals.hash()),
        "d318d9d700abd8fd25dca878135c2dc7bb8e46620b17af9e2dc9c2f212e2f928"
    );
}

#[cfg(feature = "mldsa65-consensus")]
#[test]
fn max_signature_size_covers_mldsa65() {
    assert_eq!(MAX_SIGNATURE_SIZE, 3309);
}

/// Commit sizing with `mldsa65-consensus`, pinned against Go
/// celestia-core#3891 (`d9db963`, `types.MaxCommitBytes`,
/// `types.MaxDataBytes`, `types.MaxDataBytesNoEvidence`): `MaxCommitSigBytes`
/// = 3,355 and a 3-byte per-signature overhead, so `MaxCommitBytes(n)` =
/// 91 + 3,358n.
#[cfg(feature = "mldsa65-consensus")]
#[test]
fn commit_sizing_matches_celestia_core_3891() {
    use ctypes::block::{max_data_bytes, max_data_bytes_no_evidence};
    use ctypes::commit::max_commit_bytes;
    assert_eq!(MAX_COMMIT_SIG_BYTES, 3355);
    for (n, want) in [(0, 91), (1, 3449), (100, 335_891), (10_000, 33_580_091)] {
        assert_eq!(max_commit_bytes(n), want, "MaxCommitBytes({n})");
    }
    for (max_bytes, evidence, n, want) in [
        (22_020_096, 0, 100, 21_683_571),
        (22_020_096, 1_048_576, 100, 20_634_995),
        (8_388_608, 0, 100, 8_052_083),
        (125_829_120, 0, 10_000, 92_248_395),
        (336_525, 0, 100, 0),
        (11_825, 0, 1, 7742),
    ] {
        assert_eq!(max_data_bytes(max_bytes, evidence, n).unwrap(), want);
        if evidence == 0 {
            assert_eq!(max_data_bytes_no_evidence(max_bytes, n).unwrap(), want);
        }
    }
    assert_eq!(
        max_data_bytes(336_524, 0, 100).unwrap_err().to_string(),
        "Negative MaxDataBytes. Block.MaxBytes=336524 is too small to accommodate header&lastCommit&evidence=336525"
    );
    assert_eq!(
        max_data_bytes_no_evidence(336_524, 100)
            .unwrap_err()
            .to_string(),
        "Negative MaxDataBytesNoEvidence. Block.MaxBytes=336524 is too small to accommodate header&lastCommit&evidence=336525"
    );
}

/// Without the feature, commit sizing stays celestia-core v0.42's:
/// `MaxCommitSigBytes` = 109 and a 2-byte overhead (91 + 111n).
#[cfg(not(feature = "mldsa65-consensus"))]
#[test]
fn commit_sizing_matches_celestia_core_v042() {
    use ctypes::block::max_data_bytes;
    use ctypes::commit::max_commit_bytes;
    assert_eq!(MAX_COMMIT_SIG_BYTES, 109);
    assert_eq!(max_commit_bytes(100), 11_191);
    assert_eq!(max_data_bytes(22_020_096, 0, 100).unwrap(), 22_008_271);
}

#[cfg(feature = "mldsa65-consensus")]
#[test]
fn consensus_params_accept_mldsa65_pubkey_type() {
    let mut params = ConsensusParams::default_params();
    params.validator.pub_key_types = vec!["ed25519".into(), "ml_dsa_65".into()];
    params.validate_basic().unwrap();
    assert!(is_valid_pubkey_type(&params.validator, "ml_dsa_65"));
    params.validator.pub_key_types = vec!["ml_dsa_44".into()];
    assert!(params.validate_basic().is_err());
}

fn block_id() -> BlockId {
    BlockId {
        hash: vec![7; 32],
        part_set_header: PartSetHeader {
            total: 1,
            hash: vec![9; 32],
        },
    }
}

fn signed_vote(validator_address: Vec<u8>) -> Vote {
    let mut vote = Vote {
        vote_type: PRECOMMIT_TYPE,
        height: 5,
        round: 0,
        block_id: block_id(),
        timestamp: Time::from_unix(1_700_000_000, 0),
        validator_address,
        validator_index: 0,
        ..Vote::default()
    };
    let sb = ctypes::canonical::vote_sign_bytes("chain", &vote.to_proto()).unwrap();
    vote.signature = crypto::mldsa65::sign(&seed(), &sb).unwrap().to_vec();
    vote
}

#[cfg(feature = "mldsa65-consensus")]
#[test]
fn vote_with_mldsa65_signature_validates_and_verifies() {
    let pk = mldsa_key();
    let mut vote = signed_vote(pk.address());
    assert_eq!(vote.signature.len(), 3309);
    vote.validate_basic().unwrap();
    vote.verify("chain", &pk).unwrap();

    vote.signature.push(0);
    let err = vote.validate_basic().unwrap_err();
    assert_eq!(err.to_string(), "signature is too big (max: 3309)");
}

#[cfg(feature = "mldsa65-consensus")]
#[test]
fn commit_signed_by_mldsa65_validators_verifies() {
    let pk = mldsa_key();
    let vals = ValidatorSet::new(&[Validator::new(pk.clone(), 10)]).unwrap();
    let vote = signed_vote(pk.address());
    let commit = Commit {
        height: 5,
        round: 0,
        block_id: block_id(),
        signatures: vec![CommitSig {
            block_id_flag: BLOCK_ID_FLAG_COMMIT,
            validator_address: pk.address(),
            timestamp: vote.timestamp,
            signature: vote.signature.clone(),
        }],
    };
    commit.validate_basic().unwrap();
    verify_commit("chain", &vals, &block_id(), 5, &commit).unwrap();

    let mut bad = commit.clone();
    bad.signatures[0].signature[10] ^= 1;
    assert!(verify_commit("chain", &vals, &block_id(), 5, &bad).is_err());

    let mut too_big = commit;
    too_big.signatures[0].signature.push(0);
    assert!(too_big.validate_basic().is_err());
}

/// celestia-core p2p receive limits (`consensus/reactor.go` and
/// `consensus/propagation/reactor.go` `maxMsgSize`, `evidence/reactor.go`).
const CONSENSUS_MAX_MSG_SIZE: usize = 512 * 1024;
const EVIDENCE_MAX_MSG_SIZE: usize = 1_048_576;

#[test]
fn mldsa65_vote_fits_consensus_message_limit() {
    let vote = signed_vote(mldsa_key().address());
    let n = vote.to_proto().encode_to_vec().len();
    assert!(n > MLDSA65_SIGNATURE_SIZE, "vote is {n} bytes");
    assert!(n < 4 * 1024, "vote is {n} bytes");
    assert!(n < CONSENSUS_MAX_MSG_SIZE);
}

#[test]
fn mldsa65_light_client_attack_evidence_budget() {
    // A light client attack carries a validator set and a commit. With 100
    // validators (about Celestia's set) that all use ML-DSA-65 it still fits
    // the evidence reactor's 1 MiB message limit.
    let n_vals = 100;
    let pk = mldsa_key();
    let vals: Vec<Validator> = (0..n_vals)
        .map(|i| {
            let mut k = crypto::mldsa65::public_key_from_seed(&seed());
            k[0] = u8::try_from(i).unwrap();
            Validator::new(PubKey::new_mldsa65(k), 10)
        })
        .collect();
    let set = ValidatorSet::new(&vals).unwrap();
    let vote = signed_vote(pk.address());
    let commit = Commit {
        height: 5,
        round: 0,
        block_id: block_id(),
        signatures: set
            .validators
            .iter()
            .map(|v| CommitSig {
                block_id_flag: BLOCK_ID_FLAG_COMMIT,
                validator_address: v.address.clone(),
                timestamp: vote.timestamp,
                signature: vote.signature.clone(),
            })
            .collect(),
    };
    let set_bytes = set.to_proto().unwrap().encode_to_vec().len();
    let commit_bytes = commit.to_proto().encode_to_vec().len();
    // Header, byzantine validator list and framing stay well under 64 KiB.
    let total = set_bytes + commit_bytes + 64 * 1024;
    assert!(total < EVIDENCE_MAX_MSG_SIZE, "{total} bytes");
}

/// `[ed25519 (field 1)][field 4]`: celestia-core v0.42 has no field 4, so
/// gogoproto skips it and reads the ed25519 key.
fn ed25519_then_field4() -> Vec<u8> {
    let mut raw = vec![0x0a, 0x20];
    raw.extend([5u8; 32]);
    raw.extend([0x22, 0x02, 0xaa, 0xbb]);
    raw
}

/// The default build follows live celestia-core v0.42, which has no
/// ML-DSA-65: field 4 is an unknown field and `MaxSignatureSize` is 64.
#[cfg(not(feature = "mldsa65-consensus"))]
mod celestia_core_v042 {
    use super::*;

    #[test]
    fn field4_after_ed25519_is_skipped_as_unknown() {
        let pk = gogo_decode::<PublicKey>(&ed25519_then_field4()).unwrap();
        assert_eq!(PubKey::from_proto(&pk).unwrap(), PubKey::Ed25519([5; 32]));
        // Re-encoding drops the unknown field, as Go's `Marshal` does.
        assert_eq!(pk.encode_to_vec(), ed25519_then_field4()[..34].to_vec());
    }

    #[test]
    fn field4_only_reads_as_a_key_with_no_known_field() {
        let mut raw = vec![0x22, 0xa0, 0x0f];
        raw.extend(crypto::mldsa65::public_key_from_seed(&seed()));
        let pk = gogo_decode::<PublicKey>(&raw).unwrap();
        assert_eq!(
            PubKey::from_proto(&pk).unwrap_err().to_string(),
            "fromproto: key type <nil> is not supported"
        );
    }

    #[test]
    fn max_signature_size_is_64() {
        assert_eq!(MAX_SIGNATURE_SIZE, 64);
    }

    #[test]
    fn nil_commit_sig_over_64_bytes_is_rejected() {
        let cs = CommitSig {
            block_id_flag: ctypes::commit::BLOCK_ID_FLAG_NIL,
            validator_address: vec![1; 20],
            timestamp: Time::from_unix(1_700_000_000, 0),
            signature: vec![0; 100],
        };
        assert_eq!(
            cs.validate_basic().unwrap_err().to_string(),
            "signature is too big (max: 64)"
        );
    }

    #[test]
    fn mldsa65_vote_signature_is_too_big() {
        let vote = signed_vote(mldsa_key().address());
        assert_eq!(
            vote.validate_basic().unwrap_err().to_string(),
            "signature is too big (max: 64)"
        );
    }

    #[test]
    fn consensus_params_reject_mldsa65_pubkey_type() {
        let mut params = ConsensusParams::default_params();
        params.validator.pub_key_types = vec!["ml_dsa_65".into()];
        assert_eq!(
            params.validate_basic().unwrap_err().to_string(),
            "params.Validator.PubKeyTypes[0], ml_dsa_65, is an unknown pubkey type"
        );
    }
}

/// With `mldsa65-consensus` (CometBFT v0.40), field 4 is a known oneof
/// field: like gogoproto, the last oneof field wins.
#[cfg(feature = "mldsa65-consensus")]
#[test]
fn field4_after_ed25519_replaces_it() {
    let pk = gogo_decode::<PublicKey>(&ed25519_then_field4()).unwrap();
    assert_eq!(pk.sum, Some(Sum::Mldsa65(vec![0xaa, 0xbb])));
}
