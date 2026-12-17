//! Property tests for commit verification.
//!
//! A commit is built for a random validator set: each validator signs for
//! the block, signs nil, is absent, or has a signature that does not
//! verify. The outcome of each `verify_commit*` function is compared with
//! a tally written here from the rules of CometBFT's `types/validation.go`.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use ctypes::Error;
use ctypes::block_id::BlockId;
use ctypes::commit::{
    BLOCK_ID_FLAG_ABSENT, BLOCK_ID_FLAG_COMMIT, BLOCK_ID_FLAG_NIL, Commit, CommitSig,
};
use ctypes::part_set::PartSetHeader;
use ctypes::pubkey::PubKey;
use ctypes::time::Time;
use ctypes::validation::{
    Fraction, verify_commit, verify_commit_light, verify_commit_light_all_signatures,
    verify_commit_light_trusting, verify_commit_light_trusting_all_signatures,
};
use ctypes::validator::Validator;
use ctypes::validator_set::ValidatorSet;
use proptest::prelude::*;

const CHAIN_ID: &str = "test-chain";
const HEIGHT: i64 = 7;

/// What one validator did in the commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Sig {
    /// Signed for the block.
    Commit,
    /// Signed for the block; the signature does not verify.
    BadCommit,
    /// Signed nil.
    Nil,
    /// Signed nil; the signature does not verify.
    BadNil,
    Absent,
}

fn sig() -> impl Strategy<Value = Sig> {
    prop_oneof![
        8 => Just(Sig::Commit),
        1 => Just(Sig::BadCommit),
        2 => Just(Sig::Nil),
        1 => Just(Sig::BadNil),
        2 => Just(Sig::Absent),
    ]
}

/// Validators as (key seed, voting power, what it did), with distinct
/// seeds. Powers are small, so that sums meet the thresholds exactly. A
/// seed of 128 or more is a secp256k1 key: a set with both key types is
/// verified one signature at a time, a set of Ed25519 keys as a batch.
fn members() -> impl Strategy<Value = Vec<(u8, i64, Sig)>> {
    prop_oneof![
        4 => members_of(1u8..40),
        1 => members_of(prop_oneof![1u8..40, 129u8..168]),
        1 => members_of(129u8..168),
    ]
}

fn members_of(seed: impl Strategy<Value = u8>) -> impl Strategy<Value = Vec<(u8, i64, Sig)>> {
    proptest::collection::btree_map(seed, (1i64..8, sig()), 1..8).prop_map(|m| {
        m.into_iter()
            .map(|(seed, (power, sig))| (seed, power, sig))
            .collect()
    })
}

fn validator(seed: u8, power: i64) -> Validator {
    if seed >= 128 {
        let public = crypto::secp256k1::public_key_from_secret_key(&[seed; 32]).unwrap();
        return Validator::new(PubKey::Secp256k1(public), power);
    }
    let private = crypto::ed25519::private_key_from_seed(&[seed; 32]);
    let public = crypto::ed25519::public_key_from_private_key(&private).unwrap();
    Validator::new(PubKey::Ed25519(public), power)
}

fn sign(seed: u8, message: &[u8]) -> Vec<u8> {
    if seed >= 128 {
        return crypto::secp256k1::sign(&[seed; 32], message)
            .unwrap()
            .to_vec();
    }
    let private = crypto::ed25519::private_key_from_seed(&[seed; 32]);
    crypto::ed25519::sign(&private, message).unwrap().to_vec()
}

fn block_id(byte: u8) -> BlockId {
    BlockId {
        hash: vec![byte; 32],
        part_set_header: PartSetHeader {
            total: 1,
            hash: vec![byte ^ 0xff; 32],
        },
    }
}

type Check = fn(&str, &ValidatorSet, &BlockId, i64, &Commit) -> ctypes::Result<()>;

struct Case {
    set: ValidatorSet,
    commit: Commit,
    /// In validator-set order: power and what the validator did.
    entries: Vec<(i64, Sig)>,
}

/// The validator set and its commit, in the order of the set.
fn build(members: &[(u8, i64, Sig)]) -> Case {
    let list: Vec<Validator> = members
        .iter()
        .map(|(seed, power, _)| validator(*seed, *power))
        .collect();
    let set = ValidatorSet::new(&list).unwrap();
    let by_address = |address: &[u8]| {
        members
            .iter()
            .find(|(seed, power, _)| validator(*seed, *power).address == address)
            .copied()
            .unwrap()
    };
    let mut commit = Commit {
        height: HEIGHT,
        round: 1,
        block_id: block_id(3),
        signatures: Vec::new(),
    };
    let mut entries = Vec::new();
    for (index, member) in set.validators.iter().enumerate() {
        let (_, power, sig) = by_address(&member.address);
        entries.push((power, sig));
        commit.signatures.push(match sig {
            Sig::Absent => CommitSig::absent(),
            Sig::Commit | Sig::BadCommit | Sig::Nil | Sig::BadNil => CommitSig {
                block_id_flag: if matches!(sig, Sig::Commit | Sig::BadCommit) {
                    BLOCK_ID_FLAG_COMMIT
                } else {
                    BLOCK_ID_FLAG_NIL
                },
                validator_address: member.address.clone(),
                timestamp: Time::from_unix(1_700_000_000 + i64::try_from(index).unwrap(), 0),
                signature: vec![0; 64],
            },
        });
    }
    for index in 0..set.validators.len() {
        let (seed, _, sig) = by_address(&set.validators[index].address);
        if sig == Sig::Absent {
            continue;
        }
        let sign_bytes = commit
            .vote_sign_bytes(CHAIN_ID, i32::try_from(index).unwrap())
            .unwrap();
        let mut signature = sign(seed, &sign_bytes);
        if matches!(sig, Sig::BadCommit | Sig::BadNil) {
            signature[index % 64] ^= 1;
        }
        commit.signatures[index].signature = signature;
    }
    Case {
        set,
        commit,
        entries,
    }
}

/// The light rule over entries `(power, sig)` in commit order: only
/// signatures for the block count and are checked; without
/// `all_signatures` the check stops at the first one that takes the tally
/// past `needed`.
fn light_accepts(entries: &[(i64, Sig)], needed: i64, all_signatures: bool) -> bool {
    let mut tally = 0;
    for (power, sig) in entries {
        match sig {
            Sig::Commit => tally += power,
            Sig::BadCommit => return false,
            Sig::Nil | Sig::BadNil | Sig::Absent => continue,
        }
        if !all_signatures && tally > needed {
            return true;
        }
    }
    tally > needed
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    /// `verify_commit` accepts exactly a commit in which every signature
    /// that is present verifies (also the ones for nil) and the validators
    /// that signed for the block hold more than 2/3 of the voting power.
    /// With valid signatures and too little power, the error is
    /// `NotEnoughVotingPowerSigned` with the tally and the threshold.
    #[test]
    fn verify_commit_needs_more_than_two_thirds_and_every_signature(members in members()) {
        let case = build(&members);
        let total: i64 = case.entries.iter().map(|(power, _)| power).sum();
        prop_assert_eq!(case.set.total_voting_power(), total);
        let needed = total * 2 / 3;
        let signed: i64 = case
            .entries
            .iter()
            .filter(|(_, sig)| matches!(sig, Sig::Commit | Sig::BadCommit))
            .map(|(power, _)| power)
            .sum();
        let all_valid = case.entries.iter().all(|(_, sig)| !matches!(sig, Sig::BadCommit | Sig::BadNil));
        let result = verify_commit(CHAIN_ID, &case.set, &case.commit.block_id, HEIGHT, &case.commit);
        prop_assert_eq!(result.is_ok(), all_valid && signed > needed, "{:?}: {:?}", case.entries, result);
        // More than 2/3, in whole numbers.
        prop_assert_eq!(signed > needed, 3 * signed > 2 * total);
        if signed <= needed {
            let expected = Error::NotEnoughVotingPowerSigned { got: signed, needed };
            // A batch (two or more Ed25519 keys) is tallied before it is
            // verified; otherwise a bad signature is found first.
            let batch = members.len() > 1 && members.iter().all(|(seed, _, _)| *seed < 128);
            if all_valid || batch {
                prop_assert_eq!(result, Err(expected));
            }
        }
    }

    /// The light checks look only at signatures for the block, in commit
    /// order. `verify_commit_light` stops at the signature that takes the
    /// tally past 2/3, so a bad signature after it is not seen; the
    /// all-signatures form checks every one. Signatures for nil are never
    /// checked.
    #[test]
    fn light_verification_counts_block_signatures_in_order(members in members()) {
        let case = build(&members);
        let total: i64 = case.entries.iter().map(|(power, _)| power).sum();
        let needed = total * 2 / 3;
        let id = &case.commit.block_id;
        let light = verify_commit_light(CHAIN_ID, &case.set, id, HEIGHT, &case.commit);
        prop_assert_eq!(light.is_ok(), light_accepts(&case.entries, needed, false), "{:?}: {:?}", case.entries, light);
        let all = verify_commit_light_all_signatures(CHAIN_ID, &case.set, id, HEIGHT, &case.commit);
        prop_assert_eq!(all.is_ok(), light_accepts(&case.entries, needed, true), "{:?}: {:?}", case.entries, all);
        // The full check implies the light checks.
        if verify_commit(CHAIN_ID, &case.set, id, HEIGHT, &case.commit).is_ok() {
            prop_assert!(light.is_ok() && all.is_ok());
        }
        if all.is_ok() {
            prop_assert!(light.is_ok());
        }
    }

    /// A commit is for one chain, one height, one block and one validator
    /// set: the same commit does not verify for another chain ID, height
    /// or block ID, with a signature list of another length, or with two
    /// signatures in each other's place (where the check reads them).
    #[test]
    fn a_commit_verifies_only_for_what_was_signed(
        members in members(),
        swap in any::<prop::sample::Index>(),
    ) {
        // Everybody signs for the block.
        let members: Vec<(u8, i64, Sig)> = members.into_iter().map(|(seed, power, _)| (seed, power, Sig::Commit)).collect();
        let case = build(&members);
        let (set, commit, id) = (&case.set, &case.commit, &case.commit.block_id);
        let checks: [Check; 3] = [verify_commit, verify_commit_light, verify_commit_light_all_signatures];
        for (number, check) in checks.into_iter().enumerate() {
            prop_assert!(check(CHAIN_ID, set, id, HEIGHT, commit).is_ok());
            prop_assert!(check("test-chaim", set, id, HEIGHT, commit).is_err());
            prop_assert_eq!(
                check(CHAIN_ID, set, id, HEIGHT + 1, commit),
                Err(Error::InvalidCommitHeight { expected: HEIGHT + 1, actual: HEIGHT })
            );
            prop_assert!(check(CHAIN_ID, set, &block_id(4), HEIGHT, commit).is_err());

            let mut longer = commit.clone();
            longer.signatures.push(CommitSig::absent());
            prop_assert_eq!(
                check(CHAIN_ID, set, id, HEIGHT, &longer),
                Err(Error::InvalidCommitSignatures { expected: set.size(), actual: set.size() + 1 })
            );
            let mut shorter = commit.clone();
            shorter.signatures.pop();
            prop_assert!(check(CHAIN_ID, set, id, HEIGHT, &shorter).is_err());

            // Another round or timestamp than the signed one.
            let mut other_round = commit.clone();
            other_round.round += 1;
            prop_assert!(check(CHAIN_ID, set, id, HEIGHT, &other_round).is_err());
            let mut other_time = commit.clone();
            other_time.signatures[0].timestamp = Time::from_unix(1_600_000_000, 0);
            prop_assert!(check(CHAIN_ID, set, id, HEIGHT, &other_time).is_err());

            // The address of a signature is not signed, but it must be
            // the address of the validator at that index.
            let at = swap.index(commit.signatures.len());
            let mut other_address = commit.signatures.clone();
            other_address[at].validator_address[0] ^= 1;
            let other_address = Commit { signatures: other_address, ..commit.clone() };
            if number != 1 || at == 0 {
                let result = check(CHAIN_ID, set, id, HEIGHT, &other_address);
                let message = result.unwrap_err().to_string();
                prop_assert!(message.starts_with("validator address mismatch at index"), "{}", message);
            }

            if commit.signatures.len() > 1 {
                let first = swap.index(commit.signatures.len() - 1);
                let mut swapped = commit.clone();
                swapped.signatures.swap(first, first + 1);
                // The plain light check may stop before it reads them.
                if number != 1 || first == 0 {
                    prop_assert!(check(CHAIN_ID, set, id, HEIGHT, &swapped).is_err());
                }
            }
        }
    }

    /// The trusting check looks validators up by address in a trusted set
    /// that may differ from the set that made the commit: signatures of
    /// validators that are not trusted are skipped, and the trusted
    /// validators that signed for the block must hold more than the trust
    /// level of the trusted power. The order and the stop rule are those
    /// of the light check.
    #[test]
    fn trusting_verification_tallies_the_trusted_validators(
        members in members(),
        trusted in proptest::collection::vec(proptest::option::weighted(0.7, 1i64..8), 8),
        strangers in proptest::collection::vec((100u8..120, 1i64..8), 0..3),
        level in prop_oneof![Just((1u64, 3u64)), Just((2, 3)), Just((1, 2)), Just((1, 1)), Just((0, 1)), (0u64..5, 1u64..5)],
    ) {
        let case = build(&members);
        // The trusted set: some of the signers, with other powers, and
        // validators that are not in the commit.
        let mut trusted_list = Vec::new();
        for ((seed, _, _), power) in members.iter().zip(&trusted) {
            if let Some(power) = power {
                trusted_list.push(validator(*seed, *power));
            }
        }
        let mut seen = std::collections::BTreeSet::new();
        for (seed, power) in &strangers {
            if seen.insert(*seed) {
                trusted_list.push(validator(*seed, *power));
            }
        }
        if trusted_list.is_empty() {
            return Ok(());
        }
        let trusted_set = ValidatorSet::new(&trusted_list).unwrap();
        let total = trusted_set.total_voting_power();
        let needed = total * i64::try_from(level.0).unwrap() / i64::try_from(level.1).unwrap();
        // The commit's entries with the trusted powers; untrusted signers
        // are skipped like absent ones.
        let entries: Vec<(i64, Sig)> = case
            .set
            .validators
            .iter()
            .zip(&case.entries)
            .map(|(member, (_, sig))| match trusted_set.get_by_address(&member.address) {
                Some((_, trusted)) => (trusted.voting_power, *sig),
                None => (0, Sig::Absent),
            })
            .collect();
        let fraction = Fraction { numerator: level.0, denominator: level.1 };
        let result = verify_commit_light_trusting(CHAIN_ID, &trusted_set, &case.commit, fraction);
        prop_assert_eq!(result.is_ok(), light_accepts(&entries, needed, false), "{:?} of {}: {:?}", entries, total, result);
        let result = verify_commit_light_trusting_all_signatures(CHAIN_ID, &trusted_set, &case.commit, fraction);
        prop_assert_eq!(result.is_ok(), light_accepts(&entries, needed, true), "{:?} of {}: {:?}", entries, total, result);

        // A trust level with a zero denominator, or one that overflows the
        // needed power, is an error.
        let zero = Fraction { numerator: 1, denominator: 0 };
        prop_assert!(verify_commit_light_trusting(CHAIN_ID, &trusted_set, &case.commit, zero).is_err());
        let huge = Fraction { numerator: u64::try_from(i64::MAX).unwrap(), denominator: 1 };
        if total > 1 {
            prop_assert!(verify_commit_light_trusting(CHAIN_ID, &trusted_set, &case.commit, huge).is_err());
        }
    }

    /// The same validator twice in a commit is a double vote for the
    /// trusting check, whatever the two entries say.
    #[test]
    fn trusting_verification_refuses_a_double_vote(
        members in members(),
        pick in any::<prop::sample::Index>(),
    ) {
        let members: Vec<(u8, i64, Sig)> = members.into_iter().map(|(seed, power, _)| (seed, power, Sig::Commit)).collect();
        // A double vote needs two validators.
        if members.len() < 2 {
            return Ok(());
        }
        let case = build(&members);
        let from = pick.index(case.commit.signatures.len() - 1);
        let mut doubled = case.commit.clone();
        doubled.signatures[from + 1] = doubled.signatures[from].clone();
        // Full trust level: every signature is read.
        let all = Fraction { numerator: 1, denominator: 1 };
        let result = verify_commit_light_trusting(CHAIN_ID, &case.set, &doubled, all);
        let message = result.unwrap_err().to_string();
        prop_assert!(message.starts_with("double vote from "), "{}", message);
    }
}

/// A flag that is none of the three known ones is refused.
#[test]
fn unknown_block_id_flag_is_refused() {
    let case = build(&[
        (1, 5, Sig::Commit),
        (2, 5, Sig::Commit),
        (3, 5, Sig::Commit),
    ]);
    assert!(
        verify_commit(
            CHAIN_ID,
            &case.set,
            &case.commit.block_id,
            HEIGHT,
            &case.commit
        )
        .is_ok()
    );
    for flag in [0u8, 4, 255] {
        assert!(
            ![
                BLOCK_ID_FLAG_ABSENT,
                BLOCK_ID_FLAG_COMMIT,
                BLOCK_ID_FLAG_NIL
            ]
            .contains(&flag)
        );
        let mut commit = case.commit.clone();
        commit.signatures[0].block_id_flag = flag;
        assert!(verify_commit(CHAIN_ID, &case.set, &commit.block_id, HEIGHT, &commit).is_err());
        assert!(commit.validate_basic().is_err());
    }
}
