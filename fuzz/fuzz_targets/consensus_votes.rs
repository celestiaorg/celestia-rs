//! The consensus vote sets under hostile peers and Byzantine validators.
//!
//! A height's votes (`HeightVoteSet`, one `VoteSet` per round and type) are
//! fed from a script: votes of real validators for any of three blocks or
//! nil (so validators may equivocate), votes with a bad signature, a wrong
//! chain, a wrong address or two timestamps, votes decoded from raw bytes,
//! peers' +2/3 claims, round changes.
//!
//! Input: `[validator set, operations...]`, each operation
//! `[op, arguments...]` (see [`run`]).
//!
//! Checked beyond "does not panic":
//! - a vote whose signature does not verify is never added;
//! - a set reports a +2/3 majority for a block only if validators with
//!   more than 2/3 of the power really signed that block in that round
//!   and type, and +2/3 of any votes only with that much power voting;
//! - every vote a set holds verifies, and the sum is the power of its
//!   voters;
//! - the commit made from a precommit majority passes `verify_commit`.
#![no_main]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::OnceLock;

use consensus::height_vote_set::HeightVoteSet;
use consensus::vote_set::VoteSet;
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE};
use ctypes::{BlockId, PartSetHeader, PubKey, Time, Validator, ValidatorSet, Vote};
use libfuzzer_sys::fuzz_target;
use prost::Message as _;

const CHAIN_ID: &str = "fuzz-votes";
const HEIGHT: i64 = 5;
const ROUNDS: u8 = 4;
const PEERS: [&str; 3] = ["peer-a", "peer-b", "peer-c"];
const MAX_OPS: usize = 96;
/// Voting powers of the validator sets a case can pick.
const POWERS: [&[i64]; 4] = [
    &[10, 10, 10, 10],
    &[1, 2, 3, 4, 5],
    &[100, 1, 1, 1, 1, 1, 1],
    &[7],
];

struct Keys {
    vals: ValidatorSet,
    /// The private key of the validator at each index of `vals`.
    private: Vec<crypto::ed25519::PrivateKeyBytes>,
}

fn keys(set: usize) -> &'static Keys {
    static SETS: [OnceLock<Keys>; POWERS.len()] = [const { OnceLock::new() }; POWERS.len()];
    SETS[set].get_or_init(|| {
        let mut by_address = BTreeMap::new();
        let mut list = Vec::new();
        for (i, power) in POWERS[set].iter().enumerate() {
            let seed = [u8::try_from(i + 1 + set * 16).expect("small"); 32];
            let private = crypto::ed25519::private_key_from_seed(&seed);
            let public = crypto::ed25519::public_key_from_private_key(&private).expect("key");
            let validator = Validator::new(PubKey::Ed25519(public), *power);
            by_address.insert(validator.address.clone(), private);
            list.push(validator);
        }
        let vals = ValidatorSet::new(&list).expect("validator set");
        let private = vals
            .validators
            .iter()
            .map(|v| by_address[&v.address])
            .collect();
        Keys { vals, private }
    })
}

fn block(choice: u8) -> BlockId {
    match choice % 4 {
        0 => BlockId::default(),
        n => BlockId {
            hash: vec![n; 32],
            part_set_header: PartSetHeader {
                total: 1,
                hash: vec![n + 100; 32],
            },
        },
    }
}

fn vote_type(choice: u8) -> i32 {
    if choice & 1 == 0 {
        PREVOTE_TYPE
    } else {
        PRECOMMIT_TYPE
    }
}

/// Who signed what: `(round, type, block key)` to validator indices.
type Signed = BTreeMap<(i32, i32, Vec<u8>), BTreeSet<usize>>;

/// `deep`: also verify every signature and the commit (once per case).
fn check_set(set: &VoteSet, keys: &Keys, signed: &Signed, deep: bool) {
    let total = keys.vals.total_voting_power();
    let power_of = |voters: &BTreeSet<usize>| -> i64 {
        voters
            .iter()
            .map(|i| keys.vals.validators[*i].voting_power)
            .sum()
    };
    let mut voters = BTreeSet::new();
    for (i, validator) in keys.vals.validators.iter().enumerate() {
        let index = i32::try_from(i).expect("few validators");
        if let Some(vote) = set.get_by_index(index) {
            if deep {
                vote.verify(CHAIN_ID, &validator.pub_key)
                    .expect("a vote in the set verifies");
            }
            assert_eq!((vote.round, vote.vote_type), (set.round(), set.vote_type()));
            voters.insert(i);
        }
    }
    assert_eq!(set.sum(), power_of(&voters), "sum is not the voters' power");
    assert_eq!(set.has_two_thirds_any(), set.sum() * 3 > total * 2);
    assert_eq!(set.has_all(), set.sum() == total);
    if let Some(id) = set.two_thirds_majority() {
        let key = (set.round(), set.vote_type(), id.key());
        let power = signed.get(&key).map_or(0, power_of);
        assert!(
            power * 3 > total * 2,
            "+2/3 majority reported with {power} of {total} signed"
        );
        // A nil majority ends the round; a block majority makes a commit.
        if deep && set.vote_type() == PRECOMMIT_TYPE && !id.is_zero() {
            let commit = set
                .make_extended_commit(&ctypes::params::AbciParams::default())
                .expect("a precommit majority makes a commit")
                .to_commit();
            ctypes::verify_commit(CHAIN_ID, &keys.vals, &id, HEIGHT, &commit)
                .expect("the commit of a precommit majority verifies");
        }
    }
}

fn check_all(votes: &HeightVoteSet, keys: &Keys, signed: &Signed, deep: bool) {
    for round in votes.rounds() {
        for set in [votes.prevotes(round), votes.precommits(round)]
            .into_iter()
            .flatten()
        {
            check_set(set, keys, signed, deep);
        }
    }
}

struct Script<'a>(&'a [u8]);

impl<'a> Script<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (&first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }
    fn take(&mut self, len: usize) -> &'a [u8] {
        let (bytes, rest) = self.0.split_at(len.min(self.0.len()));
        self.0 = rest;
        bytes
    }
}

fn run(data: &[u8]) -> Option<()> {
    let (&set, script) = data.split_first()?;
    let mut script = Script(script);
    let keys = keys(usize::from(set) % POWERS.len());
    let mut votes = HeightVoteSet::new(CHAIN_ID, HEIGHT, keys.vals.clone(), false);
    let mut signed = Signed::new();

    for _ in 0..MAX_OPS {
        let Some(()) = step(&mut script, keys, &mut votes, &mut signed) else {
            break;
        };
        check_all(&votes, keys, &signed, false);
        let _ = votes.pol_info();
    }
    check_all(&votes, keys, &signed, true);
    Some(())
}

/// One operation; `None` when the script ends.
fn step(
    script: &mut Script<'_>,
    keys: &'static Keys,
    votes: &mut HeightVoteSet,
    signed: &mut Signed,
) -> Option<()> {
    let count = keys.private.len();
    {
        let op = script.byte()?;
        match op % 8 {
            // A vote, signed by its validator unless a flaw is asked for.
            0..=4 => {
                let index = usize::from(script.byte()?) % count;
                let round = i32::from(script.byte()? % ROUNDS);
                let kind = vote_type(script.byte()?);
                let block_id = block(script.byte()?);
                let flaw = script.byte()?;
                let peer = PEERS[usize::from(flaw >> 6) % PEERS.len()];
                let validator = &keys.vals.validators[index];
                let mut vote = Vote {
                    vote_type: kind,
                    height: HEIGHT,
                    round,
                    block_id,
                    // Two timestamps: the same vote with two signatures.
                    timestamp: Time::from_unix(1_700_000_000 + i64::from(flaw & 1), 0),
                    validator_address: validator.address.clone(),
                    validator_index: i32::try_from(index).expect("few validators"),
                    ..Default::default()
                };
                let chain_id = if flaw & 0x0e == 0x02 {
                    "other-chain"
                } else {
                    CHAIN_ID
                };
                let bytes = ctypes::canonical::vote_sign_bytes(chain_id, &vote.to_proto())
                    .expect("sign bytes");
                vote.signature = crypto::ed25519::sign(&keys.private[index], &bytes)
                    .expect("sign")
                    .to_vec();
                let mut valid = chain_id == CHAIN_ID;
                match flaw & 0x0e {
                    // A flipped signature bit.
                    0x04 => {
                        vote.signature[usize::from(flaw >> 4) % 64] ^= 1;
                        valid = false;
                    }
                    // The address and key of another validator.
                    0x06 if count > 1 => {
                        vote.validator_index =
                            i32::try_from((index + 1) % count).expect("few validators");
                        valid = false;
                    }
                    // A changed height.
                    0x08 => {
                        vote.height += 1;
                        valid = false;
                    }
                    _ => {}
                }
                let added = match votes.add_vote(&vote, peer) {
                    Ok(added) | Err((added, _)) => added,
                };
                assert!(valid || !added, "added a vote that does not verify");
                if valid {
                    signed
                        .entry((round, kind, vote.block_id.key()))
                        .or_default()
                        .insert(index);
                }
            }
            // A vote decoded from the peer's bytes.
            5 => {
                let len = usize::from(script.byte()?);
                let bytes = script.take(len);
                if let Ok(proto) = ctypes::proto::types::Vote::decode(bytes)
                    && let Ok(vote) = Vote::from_proto(&proto)
                {
                    // Not signed by a validator key (the harness holds
                    // them): it cannot count.
                    let before: Vec<i64> = votes
                        .rounds()
                        .iter()
                        .flat_map(|r| [votes.prevotes(*r), votes.precommits(*r)])
                        .flatten()
                        .map(VoteSet::sum)
                        .collect();
                    let _ = votes.add_vote(&vote, PEERS[0]);
                    let after: Vec<i64> = votes
                        .rounds()
                        .iter()
                        .flat_map(|r| [votes.prevotes(*r), votes.precommits(*r)])
                        .flatten()
                        .map(VoteSet::sum)
                        .collect();
                    assert!(
                        after.iter().sum::<i64>() == before.iter().sum::<i64>(),
                        "a vote without a validator's signature was counted"
                    );
                }
            }
            // A peer claims a +2/3 majority.
            6 => {
                let peer = PEERS[usize::from(script.byte()?) % PEERS.len()];
                let round = i32::from(script.byte()? % ROUNDS);
                let kind = vote_type(script.byte()?);
                let _ = votes.set_peer_maj23(round, kind, peer, block(script.byte()?));
            }
            // The node moves to a round.
            _ => votes.set_round(i32::from(script.byte()? % ROUNDS)),
        }
    }
    Some(())
}

fuzz_target!(|data: &[u8]| {
    let _ = run(data);
});
