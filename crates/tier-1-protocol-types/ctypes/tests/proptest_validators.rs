//! Property tests for the validator set.
//!
//! Proposer selection is compared with a simulation of the weighted
//! round-robin written here, the validators hash with a Merkle root over
//! hand-encoded `SimpleValidator` messages, and change sets with a map
//! from address to voting power.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

use std::collections::BTreeMap;

use ctypes::Error;
use ctypes::pubkey::PubKey;
use ctypes::validator::Validator;
use ctypes::validator_set::{MAX_TOTAL_VOTING_POWER, ValidatorSet};
use proptest::prelude::*;

fn validator(seed: u8, power: i64) -> Validator {
    let private = crypto::ed25519::private_key_from_seed(&[seed; 32]);
    let public = crypto::ed25519::public_key_from_private_key(&private).unwrap();
    Validator::new(PubKey::Ed25519(public), power)
}

/// Validators with distinct keys.
fn members(max_power: i64) -> impl Strategy<Value = Vec<(u8, i64)>> {
    proptest::collection::btree_map(1u8..60, 1..=max_power, 1..9)
        .prop_map(|m| m.into_iter().collect())
}

fn set_of(members: &[(u8, i64)]) -> ValidatorSet {
    let list: Vec<Validator> = members
        .iter()
        .map(|(seed, power)| validator(*seed, *power))
        .collect();
    ValidatorSet::new(&list).unwrap()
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

/// `SimpleValidator{pub_key: PublicKey{ed25519}, voting_power}` on the
/// wire: field 1 a message with the key in its field 1, field 2 a varint.
fn simple_validator_bytes(v: &Validator) -> Vec<u8> {
    let key = v.pub_key.bytes();
    let mut public_key = vec![0x0a];
    public_key.extend(uvarint(key.len() as u64));
    public_key.extend_from_slice(key);
    let mut out = vec![0x0a];
    out.extend(uvarint(public_key.len() as u64));
    out.extend(public_key);
    out.push(0x10);
    out.extend(uvarint(u64::try_from(v.voting_power).unwrap()));
    out
}

/// What the set must look like for the powers in `model` (by address).
/// The span of the priorities is at most twice the total power: true
/// after a change set (which rescales), not after a round.
fn check_window(set: &ValidatorSet) -> Result<(), TestCaseError> {
    let max = set
        .validators
        .iter()
        .map(|v| v.proposer_priority)
        .max()
        .unwrap();
    let min = set
        .validators
        .iter()
        .map(|v| v.proposer_priority)
        .min()
        .unwrap();
    let window = 2 * i128::from(set.total_voting_power());
    prop_assert!(
        i128::from(max) - i128::from(min) <= window,
        "{} to {} of {}",
        min,
        max,
        window
    );
    Ok(())
}

fn check_shape(set: &ValidatorSet, model: &BTreeMap<Vec<u8>, i64>) -> Result<(), TestCaseError> {
    let mut expected: Vec<(Vec<u8>, i64)> = model.iter().map(|(a, p)| (a.clone(), *p)).collect();
    // Voting power, largest first; then address.
    expected.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));
    let got: Vec<(Vec<u8>, i64)> = set
        .validators
        .iter()
        .map(|v| (v.address.clone(), v.voting_power))
        .collect();
    prop_assert_eq!(got, expected);
    let total: i64 = model.values().sum();
    prop_assert_eq!(set.total_voting_power(), total);
    prop_assert_eq!(set.size(), model.len());
    let leaves: Vec<Vec<u8>> = set.validators.iter().map(simple_validator_bytes).collect();
    prop_assert_eq!(set.hash(), merkle::root_from_byte_slices(&leaves).to_vec());
    // Priorities are centred: the sum is the remainder of the division by
    // the count.
    let sum: i128 = set
        .validators
        .iter()
        .map(|v| i128::from(v.proposer_priority))
        .sum();
    prop_assert!(
        (0..i128::try_from(model.len()).unwrap()).contains(&sum),
        "priority sum {}",
        sum
    );
    for (index, v) in set.validators.iter().enumerate() {
        let found = set.get_by_address(&v.address).unwrap();
        prop_assert_eq!(found.0, i32::try_from(index).unwrap());
        prop_assert_eq!(&found.1, v);
        prop_assert!(set.has_address(&v.address));
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(128))]

    /// A new set holds its validators by voting power (largest first,
    /// then address), with the sum as total power and the Merkle root of
    /// the `SimpleValidator` encodings as hash. Its proposer is a member.
    /// The hash does not depend on the order the validators were given in
    /// or on the priorities, and changes with any power.
    #[test]
    fn a_new_set_is_sorted_and_hashes_keys_and_powers(
        members in members(1000),
        rounds in 1i32..20,
        change in any::<prop::sample::Index>(),
    ) {
        let set = set_of(&members);
        let model: BTreeMap<Vec<u8>, i64> =
            members.iter().map(|(seed, power)| (validator(*seed, *power).address, *power)).collect();
        check_shape(&set, &model)?;
        let proposer = set.proposer().unwrap();
        prop_assert!(set.has_address(&proposer.address));
        prop_assert!(set.validate_basic().is_ok());

        let mut reversed = members.clone();
        reversed.reverse();
        prop_assert_eq!(set_of(&reversed).hash(), set.hash());
        let later = set.copy_increment_proposer_priority(rounds).unwrap();
        prop_assert_eq!(later.hash(), set.hash());
        check_shape(&later, &model)?;

        let mut other = members.clone();
        let at = change.index(other.len());
        other[at].1 += 1;
        prop_assert_ne!(set_of(&other).hash(), set.hash());
    }

    /// The proposer of each round is the one a weighted round-robin
    /// gives: every validator gains its voting power, the one with the
    /// most priority (the lowest address on a tie) proposes and loses the
    /// total power. From a new set, in any run of rounds as long as the
    /// total power, each validator proposes exactly as often as its power.
    /// One call for several rounds is the same as that many calls.
    #[test]
    fn proposers_follow_the_weighted_round_robin(
        members in members(9),
        split in any::<prop::sample::Index>(),
        offset in 0i64..12,
    ) {
        let set = set_of(&members);
        let total: i64 = members.iter().map(|(_, power)| power).sum();
        // The simulation: all priorities start equal.
        let mut priorities: BTreeMap<Vec<u8>, (i64, i64)> = members
            .iter()
            .map(|(seed, power)| (validator(*seed, *power).address, (*power, 0)))
            .collect();
        let rounds = usize::try_from(offset + 2 * total).unwrap();
        let mut expected = Vec::new();
        for _ in 0..rounds {
            for (power, priority) in priorities.values_mut() {
                *priority += *power;
            }
            // The first of the largest: addresses are in ascending order.
            let most = priorities.values().map(|(_, priority)| *priority).max().unwrap();
            let proposer = priorities.iter().find(|(_, (_, priority))| *priority == most).unwrap().0.clone();
            priorities.get_mut(&proposer).unwrap().1 -= total;
            expected.push(proposer);
        }
        // `new` has run the first round.
        let mut walking = set.copy();
        let mut got = vec![walking.proposer().unwrap().address.clone()];
        for _ in 1..rounds {
            walking.increment_proposer_priority(1).unwrap();
            got.push(walking.proposer().unwrap().address.clone());
            prop_assert_eq!(walking.peek_proposer().unwrap().address, walking.proposer().unwrap().address.clone());
        }
        prop_assert_eq!(&got, &expected);

        let window = &got[usize::try_from(offset).unwrap()..][..usize::try_from(total).unwrap()];
        for (seed, power) in &members {
            let address = validator(*seed, *power).address;
            let count = window.iter().filter(|proposer| **proposer == address).count();
            prop_assert_eq!(count, usize::try_from(*power).unwrap());
        }

        // Several rounds in one call, and in two calls.
        let steps = rounds - 1;
        if steps > 0 {
            let at_once = set.copy_increment_proposer_priority(i32::try_from(steps).unwrap()).unwrap();
            prop_assert_eq!(&at_once.validators, &walking.validators);
            prop_assert_eq!(at_once.proposer(), walking.proposer());
            let first = 1 + split.index(steps);
            if first < steps {
                let mut two = set.copy_increment_proposer_priority(i32::try_from(first).unwrap()).unwrap();
                two.increment_proposer_priority(i32::try_from(steps - first).unwrap()).unwrap();
                prop_assert_eq!(&two.validators, &walking.validators);
            }
        }
        prop_assert!(set.copy_increment_proposer_priority(0).is_err());
        prop_assert!(set.copy_increment_proposer_priority(-1).is_err());
    }

    /// A change set updates powers, adds validators and (with power 0)
    /// removes them, all or nothing. It is refused, and the set left as it
    /// was, when it names a validator twice, has a negative power, removes
    /// a validator that is not in the set, removes every validator, or
    /// takes the total power past the maximum.
    #[test]
    fn change_sets_apply_all_or_nothing(
        members in members(1000),
        // For each member: nothing, a new power, or (0) its removal.
        member_changes in proptest::collection::vec(
            proptest::option::weighted(0.4, prop_oneof![3 => 1i64..1000, 2 => Just(0i64)]),
            9,
        ),
        added in proptest::collection::btree_map(60u8..90, 1i64..1000, 0..3),
        // Mostly none: a change that breaks one rule.
        flaw in prop_oneof![
            6 => Just(None),
            1 => (0u8..6, any::<prop::sample::Index>()).prop_map(Some),
        ],
    ) {
        let mut set = set_of(&members);
        let model: BTreeMap<Vec<u8>, i64> =
            members.iter().map(|(seed, power)| (validator(*seed, *power).address, *power)).collect();
        let mut changes: Vec<(u8, i64)> = members
            .iter()
            .zip(&member_changes)
            .filter_map(|((seed, _), change)| change.map(|power| (*seed, power)))
            .collect();
        changes.extend(added.iter().map(|(seed, power)| (*seed, *power)));
        match flaw {
            // The same validator twice.
            Some((0, pick)) if !changes.is_empty() => {
                let again = changes[pick.index(changes.len())];
                changes.push((again.0, again.1 + 1));
            }
            Some((1, _)) => changes.push((95, -1)),
            // A removal of a validator that is not in the set.
            Some((2, _)) => changes.push((96, 0)),
            Some((3, _)) => changes.push((97, MAX_TOTAL_VOTING_POWER + 1)),
            // Powers that are allowed one by one and too much together.
            Some((4, _)) => changes.push((98, MAX_TOTAL_VOTING_POWER)),
            Some((5, _)) => changes = members.iter().map(|(seed, _)| (*seed, 0)).collect(),
            _ => {}
        }
        let list: Vec<Validator> = changes.iter().map(|(seed, power)| validator(*seed, *power)).collect();

        // The rules, on the model.
        let mut next = model.clone();
        let mut valid = true;
        let mut named = std::collections::BTreeSet::new();
        for v in &list {
            valid &= named.insert(v.address.clone());
            valid &= (0..=MAX_TOTAL_VOTING_POWER).contains(&v.voting_power);
            if v.voting_power == 0 {
                valid &= next.remove(&v.address).is_some();
            } else {
                next.insert(v.address.clone(), v.voting_power);
            }
        }
        let total: i128 = next.values().map(|power| i128::from(*power)).sum();
        let too_much = total > i128::from(MAX_TOTAL_VOTING_POWER);
        let only_too_much = valid && too_much;
        valid &= !too_much;
        valid &= !next.is_empty() || list.is_empty();

        let before = set.clone();
        let result = set.update_with_change_set(&list);
        prop_assert_eq!(result.is_ok(), valid, "{:?}: {:?}", changes, result);
        if valid {
            check_shape(&set, &next)?;
            check_window(&set)?;
            // A validator that stays keeps its priority order; the set
            // still rotates.
            set.increment_proposer_priority(1).unwrap();
            check_shape(&set, &next)?;
            prop_assert!(set.has_address(&set.proposer().unwrap().address));
        } else {
            prop_assert_eq!(&set, &before);
            if only_too_much {
                prop_assert_eq!(result, Err(Error::TotalVotingPowerOverflow));
            }
        }
    }

    /// A round on any priorities: the priorities are first divided so
    /// that they span at most twice the total power, then shifted by their
    /// average (rounded down), and then the round-robin step runs.
    #[test]
    fn a_round_rescales_and_centres_any_priorities(
        members in members(50),
        priorities in proptest::collection::vec(
            prop_oneof![-1000i64..1000, -1_000_000_000_000i64..1_000_000_000_000],
            9,
        ),
        rounds in 1i32..4,
    ) {
        let mut list: Vec<Validator> = members.iter().map(|(seed, power)| validator(*seed, *power)).collect();
        for (v, priority) in list.iter_mut().zip(&priorities) {
            v.proposer_priority = *priority;
        }
        let mut set = ValidatorSet::from_existing_validators(list.clone()).unwrap();
        let total: i64 = members.iter().map(|(_, power)| power).sum();

        // The model, by address.
        let mut model: BTreeMap<Vec<u8>, (i64, i64)> =
            list.iter().map(|v| (v.address.clone(), (v.voting_power, v.proposer_priority))).collect();
        let max = model.values().map(|(_, p)| *p).max().unwrap();
        let min = model.values().map(|(_, p)| *p).min().unwrap();
        let (span, window) = (max - min, 2 * total);
        if span > window {
            // Go's integer division: toward zero.
            let ratio = (span + window - 1) / window;
            for (_, priority) in model.values_mut() {
                *priority /= ratio;
            }
        }
        let sum: i64 = model.values().map(|(_, p)| *p).sum();
        let average = sum.div_euclid(i64::try_from(model.len()).unwrap());
        for (_, priority) in model.values_mut() {
            *priority -= average;
        }
        let mut proposer = Vec::new();
        for _ in 0..rounds {
            for (power, priority) in model.values_mut() {
                *priority += *power;
            }
            let most = model.values().map(|(_, p)| *p).max().unwrap();
            proposer = model.iter().find(|(_, (_, p))| *p == most).unwrap().0.clone();
            model.get_mut(&proposer).unwrap().1 -= total;
        }

        set.increment_proposer_priority(rounds).unwrap();
        let got: BTreeMap<Vec<u8>, (i64, i64)> =
            set.validators.iter().map(|v| (v.address.clone(), (v.voting_power, v.proposer_priority))).collect();
        prop_assert_eq!(got, model);
        prop_assert_eq!(&set.proposer().unwrap().address, &proposer);
    }

    /// A set survives its protobuf form: the validators, their priorities
    /// and the proposer.
    #[test]
    fn a_set_round_trips_through_protobuf(members in members(1000), rounds in 1i32..30) {
        let set = set_of(&members).copy_increment_proposer_priority(rounds).unwrap();
        let back = ValidatorSet::from_proto(&set.to_proto().unwrap()).unwrap();
        prop_assert_eq!(&back.validators, &set.validators);
        prop_assert_eq!(back.proposer(), set.proposer());
        prop_assert_eq!(back.total_voting_power(), set.total_voting_power());
        prop_assert_eq!(back.hash(), set.hash());
        prop_assert_eq!(back.proposer_priority_hash(), set.proposer_priority_hash());
        // The next rounds are the same.
        let (a, b) = (
            set.copy_increment_proposer_priority(3).unwrap(),
            back.copy_increment_proposer_priority(3).unwrap(),
        );
        prop_assert_eq!(&a.validators, &b.validators);
    }
}
