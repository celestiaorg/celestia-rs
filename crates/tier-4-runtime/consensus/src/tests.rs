//! Unit tests ported from Go `types/vote_set_test.go`,
//! `consensus/types/height_vote_set_test.go`, `consensus/wal_test.go` and
//! `consensus/ticker` semantics.

use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE};
use ctypes::{BlockId, PartSetHeader, PubKey, Time, Validator, ValidatorSet, Vote};

use crate::height_vote_set::HeightVoteSet;
use crate::ticker::TimeoutTicker;
use crate::types::{ConsensusMessage, RoundStep, TimeoutInfo};
use crate::vote_set::{BitArray, VoteError, VoteSet};
use crate::wal::{MemWal, TimedWalMessage, Wal, WalError, WalMessage, crc32c, decode_all, encode};

const CHAIN: &str = "test_chain_id";

struct Keys(Vec<crypto::ed25519::PrivateKeyBytes>);

fn val_set(n: u8, power: i64) -> (ValidatorSet, Keys) {
    let keys: Vec<_> = (0..n)
        .map(|i| crypto::ed25519::private_key_from_seed(&[i + 1; 32]))
        .collect();
    let vals: Vec<Validator> = keys
        .iter()
        .map(|k| {
            Validator::new(
                PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(k).unwrap()),
                power,
            )
        })
        .collect();
    let vs = ValidatorSet::new(&vals).unwrap();
    // Keys in validator-set order.
    let ordered = vs
        .validators
        .iter()
        .map(|v| {
            *keys
                .iter()
                .find(|k| {
                    crypto::ed25519::address(
                        &crypto::ed25519::public_key_from_private_key(k).unwrap(),
                    )
                    .as_slice()
                        == v.address.as_slice()
                })
                .unwrap()
        })
        .collect();
    (vs, Keys(ordered))
}

fn block_id(hash: &[u8]) -> BlockId {
    if hash.is_empty() {
        return BlockId::default();
    }
    BlockId {
        hash: hash.to_vec(),
        part_set_header: PartSetHeader {
            total: 1,
            hash: hash::sha256(hash).to_vec(),
        },
    }
}

fn signed_vote(
    vs: &ValidatorSet,
    keys: &Keys,
    idx: usize,
    t: i32,
    h: i64,
    r: i32,
    hash: &[u8],
) -> Vote {
    let mut v = Vote {
        vote_type: t,
        height: h,
        round: r,
        block_id: block_id(hash),
        timestamp: Time::from_unix(1_700_000_000, 0),
        validator_address: vs.validators[idx].address.clone(),
        validator_index: i32::try_from(idx).unwrap(),
        ..Vote::default()
    };
    let sb = ctypes::canonical::vote_sign_bytes(CHAIN, &v.to_proto()).unwrap();
    v.signature = crypto::ed25519::sign(&keys.0[idx], &sb).unwrap().to_vec();
    v
}

#[test]
fn vote_set_add_vote_good_and_bad() {
    let (vs, keys) = val_set(10, 1);
    let mut set = VoteSet::new(CHAIN, 1, 0, PREVOTE_TYPE, vs.clone());
    assert!(set.get_by_index(0).is_none());
    assert!(!set.has_two_thirds_any());
    let v = signed_vote(&vs, &keys, 0, PREVOTE_TYPE, 1, 0, &[]);
    assert_eq!(set.add_vote(&v), Ok(true));
    assert!(set.get_by_index(0).is_some());
    assert!(set.bit_array().get(0));
    // Duplicate.
    assert_eq!(set.add_vote(&v), Ok(false));
    // Wrong height / round / type.
    for bad in [
        signed_vote(&vs, &keys, 1, PREVOTE_TYPE, 2, 0, &[]),
        signed_vote(&vs, &keys, 1, PREVOTE_TYPE, 1, 1, &[]),
        signed_vote(&vs, &keys, 1, PRECOMMIT_TYPE, 1, 0, &[]),
    ] {
        assert!(matches!(
            set.add_vote(&bad),
            Err((false, VoteError::UnexpectedStep(_)))
        ));
    }
    // Bad signature.
    let mut bad = signed_vote(&vs, &keys, 2, PREVOTE_TYPE, 1, 0, &[]);
    bad.signature[0] ^= 1;
    assert!(matches!(
        set.add_vote(&bad),
        Err((false, VoteError::InvalidSignature(_)))
    ));
    // Index / address mismatch.
    let mut bad = signed_vote(&vs, &keys, 2, PREVOTE_TYPE, 1, 0, &[]);
    bad.validator_index = 3;
    assert!(matches!(
        set.add_vote(&bad),
        Err((false, VoteError::InvalidValidatorAddress(_)))
    ));
    bad.validator_index = 99;
    assert!(matches!(
        set.add_vote(&bad),
        Err((false, VoteError::InvalidValidatorIndex(_)))
    ));
}

#[test]
fn vote_set_strings_like_go() {
    // `VoteSet.VoteStrings` / `BitArrayString` as /consensus_state lists
    // them in `height_vote_set` (Go: `BA{4:x_x_} 2/4 = 0.50`, `nil-Vote`).
    let (vs, keys) = val_set(4, 1);
    let mut set = VoteSet::new(CHAIN, 7, 1, PREVOTE_TYPE, vs.clone());
    assert_eq!(set.bit_array_string(), "BA{4:____} 0/4 = 0.00");
    for idx in [0, 2] {
        let v = signed_vote(
            &vs,
            &keys,
            idx,
            PREVOTE_TYPE,
            7,
            1,
            b"some-block-hash-0000000000000000",
        );
        assert_eq!(set.add_vote(&v), Ok(true));
    }
    assert_eq!(set.bit_array_string(), "BA{4:x_x_} 2/4 = 0.50");
    let s = set.vote_strings();
    assert_eq!(s.len(), 4);
    assert_eq!(s[1], "nil-Vote");
    assert_eq!(s[3], "nil-Vote");
    let v = set.get_by_index(2).unwrap();
    assert_eq!(
        s[2],
        format!(
            "Vote{{2:{} 7/01/SIGNED_MSG_TYPE_PREVOTE(Prevote) {} {} 000000000000 @ 2023-11-14T22:13:20Z}}",
            ctypes::gofmt::fingerprint_hex(&v.validator_address),
            ctypes::gofmt::fingerprint_hex(&v.block_id.hash),
            ctypes::gofmt::fingerprint_hex(&v.signature),
        )
    );
}

#[test]
fn vote_set_two_thirds_majority() {
    let (vs, keys) = val_set(10, 1);
    let mut set = VoteSet::new(CHAIN, 1, 0, PREVOTE_TYPE, vs.clone());
    for i in 0..6 {
        set.add_vote(&signed_vote(&vs, &keys, i, PREVOTE_TYPE, 1, 0, &[]))
            .unwrap();
    }
    assert!(!set.has_two_thirds_majority());
    set.add_vote(&signed_vote(
        &vs,
        &keys,
        6,
        PREVOTE_TYPE,
        1,
        0,
        b"some-block-hash-0000000000000000",
    ))
    .unwrap();
    assert!(!set.has_two_thirds_majority());
    assert!(set.has_two_thirds_any());
    set.add_vote(&signed_vote(&vs, &keys, 7, PREVOTE_TYPE, 1, 0, &[]))
        .unwrap();
    assert_eq!(set.two_thirds_majority(), Some(BlockId::default()));
}

/// `TestVoteSet_Conflicts`.
#[test]
fn vote_set_conflicts() {
    let (vs, keys) = val_set(4, 1);
    let mut set = VoteSet::new(CHAIN, 1, 0, PREVOTE_TYPE, vs.clone());
    let h1 = [1u8; 32];
    let h2 = [2u8; 32];
    assert_eq!(
        set.add_vote(&signed_vote(&vs, &keys, 0, PREVOTE_TYPE, 1, 0, &[])),
        Ok(true)
    );
    // val0 votes again for blockHash1: conflict, not added.
    let r = set.add_vote(&signed_vote(&vs, &keys, 0, PREVOTE_TYPE, 1, 0, &h1));
    assert!(matches!(r, Err((false, VoteError::Conflicting { .. }))));
    // Start tracking blockHash1.
    set.set_peer_maj23("peerA", block_id(&h1)).unwrap();
    let r = set.add_vote(&signed_vote(&vs, &keys, 0, PREVOTE_TYPE, 1, 0, &h1));
    assert!(matches!(r, Err((true, VoteError::Conflicting { .. }))));
    assert!(set.set_peer_maj23("peerA", block_id(&h2)).is_err());
    let r = set.add_vote(&signed_vote(&vs, &keys, 0, PREVOTE_TYPE, 1, 0, &h2));
    assert!(matches!(r, Err((false, VoteError::Conflicting { .. }))));
    assert_eq!(
        set.add_vote(&signed_vote(&vs, &keys, 1, PREVOTE_TYPE, 1, 0, &h1)),
        Ok(true)
    );
    assert!(!set.has_two_thirds_majority());
    assert!(!set.has_two_thirds_any());
    assert_eq!(
        set.add_vote(&signed_vote(&vs, &keys, 2, PREVOTE_TYPE, 1, 0, &h2)),
        Ok(true)
    );
    assert!(!set.has_two_thirds_majority());
    assert!(set.has_two_thirds_any());
    set.set_peer_maj23("peerB", block_id(&h1)).unwrap();
    let r = set.add_vote(&signed_vote(&vs, &keys, 2, PREVOTE_TYPE, 1, 0, &h1));
    assert!(matches!(r, Err((true, VoteError::Conflicting { .. }))));
    assert!(set.has_two_thirds_majority());
    assert_eq!(set.two_thirds_majority().unwrap().hash, h1.to_vec());
    assert!(set.has_two_thirds_any());
}

#[test]
fn vote_set_make_commit_and_back() {
    let (vs, keys) = val_set(10, 1);
    let mut set = VoteSet::new(CHAIN, 1, 0, PRECOMMIT_TYPE, vs.clone());
    let h = [7u8; 32];
    for i in 0..6 {
        set.add_vote(&signed_vote(&vs, &keys, i, PRECOMMIT_TYPE, 1, 0, &h))
            .unwrap();
    }
    assert!(
        set.make_extended_commit(&ctypes::params::AbciParams::default())
            .is_err()
    );
    set.add_vote(&signed_vote(
        &vs,
        &keys,
        6,
        PRECOMMIT_TYPE,
        1,
        0,
        &[9u8; 32],
    ))
    .unwrap();
    set.add_vote(&signed_vote(&vs, &keys, 7, PRECOMMIT_TYPE, 1, 0, &h))
        .unwrap();
    set.add_vote(&signed_vote(&vs, &keys, 8, PRECOMMIT_TYPE, 1, 0, &[]))
        .unwrap();
    let ec = set
        .make_extended_commit(&ctypes::params::AbciParams::default())
        .unwrap();
    let c = ec.to_commit();
    assert_eq!(c.signatures.len(), 10);
    // Vote for another block -> absent; nil vote kept; missing -> absent.
    assert_eq!(c.signatures[6].block_id_flag, ctypes::BLOCK_ID_FLAG_ABSENT);
    assert_eq!(c.signatures[8].block_id_flag, ctypes::BLOCK_ID_FLAG_NIL);
    assert_eq!(c.signatures[9].block_id_flag, ctypes::BLOCK_ID_FLAG_ABSENT);
    ctypes::verify_commit(CHAIN, &vs, &block_id(&h), 1, &c).unwrap();
    let back = VoteSet::from_commit(CHAIN, &c, vs).unwrap();
    assert_eq!(back.two_thirds_majority(), Some(block_id(&h)));
}

/// `TestPeerCatchupRounds`.
#[test]
fn peer_catchup_rounds() {
    let (vs, keys) = val_set(10, 1);
    let mut hvs = HeightVoteSet::new(CHAIN, 1, vs.clone(), false);
    let v999 = signed_vote(&vs, &keys, 0, PREVOTE_TYPE, 1, 999, &[]);
    assert_eq!(hvs.add_vote(&v999, "peer1"), Ok(true));
    let v1000 = signed_vote(&vs, &keys, 0, PREVOTE_TYPE, 1, 1000, &[]);
    assert_eq!(hvs.add_vote(&v1000, "peer1"), Ok(true));
    let v1001 = signed_vote(&vs, &keys, 0, PREVOTE_TYPE, 1, 1001, &[]);
    assert_eq!(
        hvs.add_vote(&v1001, "peer1"),
        Err((false, VoteError::UnwantedRound))
    );
    assert_eq!(hvs.add_vote(&v1001, "peer2"), Ok(true));
}

#[test]
fn pol_info_finds_latest_polka() {
    let (vs, keys) = val_set(4, 1);
    let mut hvs = HeightVoteSet::new(CHAIN, 1, vs.clone(), false);
    hvs.set_round(3);
    assert_eq!(hvs.pol_info().0, -1);
    for i in 0..3 {
        hvs.add_vote(
            &signed_vote(&vs, &keys, i, PREVOTE_TYPE, 1, 1, &[5; 32]),
            "p",
        )
        .unwrap();
    }
    assert_eq!(hvs.pol_info(), (1, block_id(&[5; 32])));
    for i in 0..3 {
        hvs.add_vote(&signed_vote(&vs, &keys, i, PREVOTE_TYPE, 1, 2, &[]), "p")
            .unwrap();
    }
    assert_eq!(hvs.pol_info(), (2, BlockId::default()));
}

#[test]
fn bit_array_proto_round_trip() {
    let mut b = BitArray::new(70);
    b.set(0, true);
    b.set(64, true);
    b.set(69, true);
    let p = b.to_proto();
    assert_eq!(p.bits, 70);
    assert_eq!(p.elems, vec![1, 1 | (1 << 5)]);
    assert_eq!(BitArray::from_proto(&p), b);
    assert_eq!(b.true_indices(), vec![0, 64, 69]);
}

#[test]
fn crc32c_known_values() {
    // RFC 3720 test vectors.
    assert_eq!(crc32c(b""), 0);
    assert_eq!(crc32c(&[0u8; 32]), 0x8A91_36AA);
    assert_eq!(crc32c(b"123456789"), 0xE306_9283);
}

fn sample_messages() -> Vec<TimedWalMessage> {
    let (vs, keys) = val_set(4, 1);
    let t = |s: i64| Time::from_unix(1_700_000_000 + s, 7);
    let vote = signed_vote(&vs, &keys, 1, PREVOTE_TYPE, 1, 0, &[3; 32]);
    vec![
        TimedWalMessage {
            time: t(0),
            msg: WalMessage::EndHeight(0),
        },
        TimedWalMessage {
            time: t(1),
            msg: WalMessage::RoundState {
                height: 1,
                round: 0,
                step: RoundStep::Propose.as_str().into(),
            },
        },
        TimedWalMessage {
            time: t(2),
            msg: WalMessage::MsgInfo {
                msg: ConsensusMessage::Vote(vote),
                peer_id: String::new(),
            },
        },
        TimedWalMessage {
            time: t(3),
            msg: WalMessage::Timeout(TimeoutInfo {
                duration: 3_000_000_000,
                height: 1,
                round: 0,
                step: RoundStep::Propose,
            }),
        },
        TimedWalMessage {
            time: t(4),
            msg: WalMessage::EndHeight(1),
        },
        TimedWalMessage {
            time: t(5),
            msg: WalMessage::MsgInfo {
                msg: ConsensusMessage::Vote(signed_vote(&vs, &keys, 2, PRECOMMIT_TYPE, 2, 0, &[])),
                peer_id: "peer".into(),
            },
        },
    ]
}

/// `TestWALEncoderDecoder` / `TestWALSearchForEndHeight`.
#[test]
fn wal_encode_decode_and_search() {
    let msgs = sample_messages();
    let mut bz = Vec::new();
    for m in &msgs {
        bz.extend(encode(m).unwrap());
    }
    let (back, n, err) = decode_all(&bz);
    assert_eq!(back, msgs);
    assert_eq!(n, bz.len());
    assert!(err.is_none());

    let disk = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut wal = MemWal::open(disk.clone(), Time::ZERO).unwrap();
    for m in &msgs[1..] {
        wal.write(m).unwrap();
    }
    let after1 = wal.search_for_end_height(1).unwrap().unwrap();
    assert_eq!(after1, msgs[5..].to_vec());
    assert!(wal.search_for_end_height(2).unwrap().is_none());
}

/// Unsynced writes are lost on a crash; synced ones survive.
#[test]
fn wal_crash_loses_only_unsynced() {
    let msgs = sample_messages();
    let disk = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let mut wal = MemWal::open(disk.clone(), Time::ZERO).unwrap();
        wal.write_sync(&msgs[2]).unwrap();
        wal.write(&msgs[3]).unwrap();
    }
    let mut wal = MemWal::open(disk, Time::ZERO).unwrap();
    let after0 = wal.search_for_end_height(0).unwrap().unwrap();
    assert_eq!(after0, vec![msgs[2].clone()]);
}

/// `TestWALTruncate`-like: a torn tail is corruption; repair keeps the
/// decodable prefix.
#[test]
fn wal_corruption_and_repair() {
    let msgs = sample_messages();
    let disk = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let mut wal = MemWal::open(disk.clone(), Time::ZERO).unwrap();
    for m in &msgs[1..] {
        wal.write_sync(m).unwrap();
    }
    {
        let mut d = disk.lock().unwrap();
        let n = d.len();
        d.truncate(n - 3);
    }
    assert!(matches!(
        wal.search_for_end_height(1),
        Err(WalError::Corruption(_))
    ));
    wal.repair().unwrap();
    assert_eq!(wal.search_for_end_height(1).unwrap().unwrap(), vec![]);
    // A flipped bit is a checksum failure.
    let mut bz = encode(&msgs[0]).unwrap();
    let last = bz.len() - 1;
    bz[last] ^= 1;
    assert!(matches!(decode_all(&bz).2, Some(WalError::Corruption(_))));
}

#[test]
fn file_wal_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("cs.wal").join("wal");
    let msgs = sample_messages();
    {
        let mut wal = crate::wal::FileWal::open(&path, Time::ZERO).unwrap();
        for m in &msgs[1..] {
            wal.write(m).unwrap();
        }
        wal.flush_and_sync().unwrap();
    }
    let mut wal = crate::wal::FileWal::open(&path, Time::ZERO).unwrap();
    assert_eq!(
        wal.search_for_end_height(1).unwrap().unwrap(),
        msgs[5..].to_vec()
    );
    // Rotation keeps every height (Go's autofile group).
    wal.write_sync(&TimedWalMessage {
        time: Time::ZERO,
        msg: WalMessage::EndHeight(2),
    })
    .unwrap();
    wal.rotate_file().unwrap();
    assert_eq!(
        wal.search_for_end_height(1).unwrap().unwrap(),
        [
            &msgs[5..],
            &[TimedWalMessage {
                time: Time::ZERO,
                msg: WalMessage::EndHeight(2),
            }]
        ]
        .concat()
    );
    assert_eq!(wal.search_for_end_height(2).unwrap().unwrap(), vec![]);
    assert!(path.with_extension("000").exists());
}

#[test]
fn ticker_ignores_older_timeouts() {
    let mut t = TimeoutTicker::default();
    let now = Time::from_unix(100, 0);
    let ti = |h, r, s, d| TimeoutInfo {
        duration: d,
        height: h,
        round: r,
        step: s,
    };
    t.schedule(ti(1, 0, RoundStep::Propose, 1_000), now);
    // Older step at the same round: ignored.
    t.schedule(ti(1, 0, RoundStep::NewRound, 5), now);
    assert_eq!(t.deadline(), Some(Time::from_unix(100, 1_000)));
    // Newer step replaces.
    t.schedule(ti(1, 0, RoundStep::PrevoteWait, 2_000), now);
    assert!(t.poll(Time::from_unix(100, 1_999)).is_none());
    assert_eq!(
        t.poll(Time::from_unix(100, 2_000)).unwrap().step,
        RoundStep::PrevoteWait
    );
    assert!(t.poll(Time::from_unix(200, 0)).is_none());
    // Lower height after firing: still ignored.
    t.schedule(ti(0, 5, RoundStep::Commit, 0), now);
    assert!(t.deadline().is_none());
}

#[test]
fn system_clock_wait_ends_at_stop() {
    use crate::ticker::{Clock, SystemClock, system_now};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    let soon = nodestore::state::add_duration(system_now(), 1_000_000);
    assert!(SystemClock::default().sleep_until(soon));

    let stop = Arc::new(AtomicBool::new(false));
    let mut clock = SystemClock::with_stop(stop.clone());
    stop.store(true, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let far = nodestore::state::add_duration(system_now(), 10_000_000_000);
    assert!(!clock.sleep_until(far));
    assert!(started.elapsed() < std::time::Duration::from_secs(1));
}

#[test]
fn consensus_message_wire_round_trip() {
    let (vs, keys) = val_set(4, 1);
    let msgs = vec![
        ConsensusMessage::NewRoundStep {
            height: 5,
            round: 2,
            step: RoundStep::Prevote,
            seconds_since_start_time: 3,
            last_commit_round: 0,
        },
        ConsensusMessage::Vote(signed_vote(&vs, &keys, 3, PRECOMMIT_TYPE, 9, 1, &[4; 32])),
        ConsensusMessage::HasVote {
            height: 9,
            round: 1,
            vote_type: PRECOMMIT_TYPE,
            index: 3,
        },
        ConsensusMessage::VoteSetBits {
            height: 9,
            round: 1,
            vote_type: PREVOTE_TYPE,
            block_id: block_id(&[4; 32]),
            votes: BitArray(vec![true, false, true]),
        },
    ];
    for m in msgs {
        assert_eq!(ConsensusMessage::decode(&m.encode()).unwrap(), m);
    }
}

// ---------------------------------------------------------------------
// Reactor messages from peers

fn valid_block_id() -> BlockId {
    block_id(b"some-block-hash-0000000000000000")
}

fn first_part() -> ctypes::Part {
    let block = ctypes::Block::make(
        1,
        ctypes::Data::default(),
        Some(ctypes::Commit::default()),
        Vec::new(),
    );
    let parts = block.make_part_set(ctypes::BLOCK_PART_SIZE_BYTES).unwrap();
    parts.get_part(0).unwrap()
}

/// Every reactor message a peer can send that `ValidateBasic` must refuse,
/// with Go's reason. The reactor disconnects the sender on any of them.
#[test]
fn invalid_reactor_messages_are_refused_like_go() {
    use ctypes::commit::MAX_VOTES_COUNT;
    use ctypes::part_set::MAX_BLOCK_PARTS_COUNT;
    let bid = valid_block_id();
    let mut bad_id = bid.clone();
    bad_id.hash.pop();
    let header = |total: u32| PartSetHeader {
        total,
        hash: hash::sha256(b"parts").to_vec(),
    };
    let step = |height, round, last_commit_round| ConsensusMessage::NewRoundStep {
        height,
        round,
        step: RoundStep::Prevote,
        seconds_since_start_time: 1,
        last_commit_round,
    };
    let valid_block = |height, round, total: u32, bits: usize| ConsensusMessage::NewValidBlock {
        height,
        round,
        block_part_set_header: header(total),
        block_parts: BitArray::new(bits),
        is_commit: false,
    };
    let pol = |height, proposal_pol_round, bits: usize| ConsensusMessage::ProposalPol {
        height,
        proposal_pol_round,
        proposal_pol: BitArray::new(bits),
    };
    let has_vote = |height, round, vote_type, index| ConsensusMessage::HasVote {
        height,
        round,
        vote_type,
        index,
    };
    let maj23 = |height, round, vote_type, block_id: &BlockId| ConsensusMessage::VoteSetMaj23 {
        height,
        round,
        vote_type,
        block_id: block_id.clone(),
    };
    let bits =
        |height, vote_type, block_id: &BlockId, votes: usize| ConsensusMessage::VoteSetBits {
            height,
            round: 0,
            vote_type,
            block_id: block_id.clone(),
            votes: BitArray::new(votes),
        };
    let part = |height, round| ConsensusMessage::BlockPart {
        height,
        round,
        part: first_part(),
    };
    let too_many_parts = MAX_BLOCK_PARTS_COUNT + 1;

    let good = [
        step(0, 0, -1),
        step(i64::MAX, i32::MAX, i32::MAX),
        valid_block(1, 0, 3, 3),
        valid_block(1, 0, MAX_BLOCK_PARTS_COUNT, MAX_BLOCK_PARTS_COUNT as usize),
        pol(1, 0, 1),
        pol(1, 0, MAX_VOTES_COUNT),
        has_vote(1, 0, PREVOTE_TYPE, 0),
        has_vote(1, 0, PRECOMMIT_TYPE, i32::MAX),
        maj23(1, 0, PRECOMMIT_TYPE, &bid),
        maj23(1, 0, PREVOTE_TYPE, &BlockId::default()),
        bits(1, PREVOTE_TYPE, &bid, 0),
        bits(1, PRECOMMIT_TYPE, &bid, MAX_VOTES_COUNT),
        part(1, 0),
    ];
    for (i, msg) in good.into_iter().enumerate() {
        assert_eq!(msg.validate_basic(), Ok(()), "valid message {i}");
        // What is valid survives the wire unchanged.
        assert!(
            ConsensusMessage::decode(&msg.encode()) == Ok(msg),
            "valid message {i} changed on the wire"
        );
    }

    let bad: Vec<(ConsensusMessage, String)> = vec![
        (step(-1, 0, 0), "negative Height".into()),
        (step(1, -1, 0), "negative Round".into()),
        (
            step(1, 0, -2),
            "invalid LastCommitRound (cannot be < -1)".into(),
        ),
        (valid_block(-1, 0, 3, 3), "negative Height".into()),
        (valid_block(1, -1, 3, 3), "negative Round".into()),
        (valid_block(1, 0, 3, 0), "empty blockParts".into()),
        (
            valid_block(1, 0, 3, 4),
            "blockParts bit array size 4 not equal to BlockPartSetHeader.Total 3".into(),
        ),
        (
            valid_block(1, 0, too_many_parts, too_many_parts as usize),
            // The header's own limit is checked first.
            format!(
                "wrong BlockPartSetHeader: total {too_many_parts} exceeds MaxBlockPartsCount {MAX_BLOCK_PARTS_COUNT}"
            ),
        ),
        (part(-1, 0), "negative Height".into()),
        (part(1, -1), "negative Round".into()),
        (pol(-1, 0, 1), "negative Height".into()),
        (pol(1, -1, 1), "negative ProposalPOLRound".into()),
        (pol(1, 0, 0), "empty ProposalPOL bit array".into()),
        (
            pol(1, 0, MAX_VOTES_COUNT + 1),
            format!(
                "proposalPOL bit array is too big: {}, max: {MAX_VOTES_COUNT}",
                MAX_VOTES_COUNT + 1
            ),
        ),
        (has_vote(-1, 0, PREVOTE_TYPE, 0), "negative Height".into()),
        (has_vote(1, -1, PREVOTE_TYPE, 0), "negative Round".into()),
        (has_vote(1, 0, 0, 0), "invalid Type".into()),
        (
            has_vote(1, 0, ctypes::vote::PROPOSAL_TYPE, 0),
            "invalid Type".into(),
        ),
        (has_vote(1, 0, PREVOTE_TYPE, -1), "negative Index".into()),
        (maj23(-1, 0, PREVOTE_TYPE, &bid), "negative Height".into()),
        (maj23(1, -1, PREVOTE_TYPE, &bid), "negative Round".into()),
        (maj23(1, 0, 3, &bid), "invalid Type".into()),
        (bits(-1, PREVOTE_TYPE, &bid, 1), "negative Height".into()),
        (bits(1, 0, &bid, 1), "invalid Type".into()),
        (
            bits(1, PREVOTE_TYPE, &bid, MAX_VOTES_COUNT + 1),
            format!(
                "votes bit array is too big: {}, max: {MAX_VOTES_COUNT}",
                MAX_VOTES_COUNT + 1
            ),
        ),
    ];
    for (i, (msg, want)) in bad.into_iter().enumerate() {
        assert_eq!(msg.validate_basic(), Err(want), "invalid message {i}");
    }
    // A block ID or part set header of the wrong shape.
    for msg in [
        maj23(1, 0, PREVOTE_TYPE, &bad_id),
        bits(1, PREVOTE_TYPE, &bad_id, 1),
    ] {
        let error = msg.validate_basic().unwrap_err();
        assert!(error.starts_with("wrong BlockID: "), "{error}");
    }
    let mut short_hash = valid_block(1, 0, 3, 3);
    if let ConsensusMessage::NewValidBlock {
        block_part_set_header,
        ..
    } = &mut short_hash
    {
        block_part_set_header.hash.pop();
    }
    let error = short_hash.validate_basic().unwrap_err();
    assert!(error.starts_with("wrong BlockPartSetHeader: "), "{error}");
    // A vote is checked with the vote's own rules.
    let (vs, keys) = val_set(1, 1);
    let mut vote = signed_vote(&vs, &keys, 0, PREVOTE_TYPE, 1, 0, &[]);
    assert_eq!(
        ConsensusMessage::Vote(vote.clone()).validate_basic(),
        Ok(())
    );
    vote.validator_index = -1;
    assert!(ConsensusMessage::Vote(vote).validate_basic().is_err());
}

/// Bytes from a peer that are not a reactor message, or that carry a
/// bit array whose size does not match its contents, do not decode.
#[test]
fn undecodable_reactor_messages_are_refused() {
    use ctypes::proto::consensus as pbc;
    use ctypes::proto::libs::bits as pbbits;
    use pbc::message::Sum;
    use prost::Message as _;
    let decode =
        |sum: Sum| ConsensusMessage::decode(&pbc::Message { sum: Some(sum) }.encode_to_vec());
    let lying_bits = |bits: i64, elems: usize| pbbits::BitArray {
        bits,
        elems: vec![0; elems],
    };

    assert_eq!(ConsensusMessage::decode(&[]), Err("nil message".into()));
    for step in [0, 9, u32::MAX] {
        assert_eq!(
            decode(Sum::NewRoundStep(pbc::NewRoundStep {
                height: 1,
                round: 0,
                step,
                seconds_since_start_time: 0,
                last_commit_round: -1,
            })),
            Err("invalid Step".into()),
            "{step}"
        );
    }
    assert_eq!(
        decode(Sum::Proposal(pbc::Proposal { proposal: None })),
        Err("nil proposal".into())
    );
    assert_eq!(
        decode(Sum::BlockPart(pbc::BlockPart {
            height: 1,
            round: 0,
            part: None,
        })),
        Err("nil part".into())
    );
    assert_eq!(
        decode(Sum::Vote(pbc::Vote { vote: None })),
        Err("nil vote".into())
    );

    // A bit array that claims more (or fewer, or a negative number of) bits
    // than it carries cannot make the node allocate or index by the claim.
    for (bits, elems, reason) in [
        (
            65,
            1,
            "mismatch between specified number of bits 65, and number of elements 1, expected 2 elements",
        ),
        (
            i64::MAX,
            1,
            "mismatch between specified number of bits 9223372036854775807, and number of elements 1, expected 144115188075855872 elements",
        ),
        (
            0,
            1,
            "mismatch between specified number of bits 0, and number of elements 1, expected 0 elements",
        ),
        (-1, 0, "negative bits"),
    ] {
        assert_eq!(
            decode(Sum::NewValidBlock(pbc::NewValidBlock {
                height: 1,
                round: 0,
                block_part_set_header: None,
                block_parts: Some(lying_bits(bits, elems)),
                is_commit: false,
            })),
            Err(format!("validating BlockParts: {reason}"))
        );
        assert_eq!(
            decode(Sum::ProposalPol(pbc::ProposalPol {
                height: 1,
                proposal_pol_round: 0,
                proposal_pol: Some(lying_bits(bits, elems)),
            })),
            Err(format!("validating ProposalPOL: {reason}"))
        );
        assert_eq!(
            decode(Sum::VoteSetBits(pbc::VoteSetBits {
                height: 1,
                round: 0,
                r#type: PREVOTE_TYPE,
                block_id: None,
                votes: Some(lying_bits(bits, elems)),
            })),
            Err(format!("validating Votes: {reason}"))
        );
    }

    // Garbage and truncated messages.
    assert!(ConsensusMessage::decode(&[0xff, 0xff, 0xff]).is_err());
    let wire = ConsensusMessage::HasVote {
        height: 5,
        round: 1,
        vote_type: PREVOTE_TYPE,
        index: 3,
    }
    .encode();
    assert!(ConsensusMessage::decode(&wire[..wire.len() - 1]).is_err());
}

// ---------------------------------------------------------------------
// Vote sets: votes that must not be counted

fn signed_extended_precommit(
    vs: &ValidatorSet,
    keys: &Keys,
    idx: usize,
    hash: &[u8],
    extension: &[u8],
) -> Vote {
    let mut v = signed_vote(vs, keys, idx, PRECOMMIT_TYPE, 1, 0, hash);
    v.extension = extension.to_vec();
    let sb = ctypes::canonical::vote_extension_sign_bytes(CHAIN, &v.to_proto());
    v.extension_signature = crypto::ed25519::sign(&keys.0[idx], &sb).unwrap().to_vec();
    v
}

/// A vote that fails a check is not counted, whatever the check is, and
/// the error says which one failed.
#[test]
fn votes_that_fail_a_check_are_not_counted() {
    let (vs, keys) = val_set(4, 1);
    let h = [1u8; 32];
    let mut set = VoteSet::new(CHAIN, 1, 0, PRECOMMIT_TYPE, vs.clone());
    let good = signed_vote(&vs, &keys, 0, PRECOMMIT_TYPE, 1, 0, &h);
    assert_eq!(set.add_vote(&good), Ok(true));

    let mut negative = signed_vote(&vs, &keys, 1, PRECOMMIT_TYPE, 1, 0, &h);
    negative.validator_index = -1;
    assert_eq!(
        set.add_vote(&negative),
        Err((
            false,
            VoteError::InvalidValidatorIndex("index < 0: invalid validator index".into())
        ))
    );
    let mut no_address = signed_vote(&vs, &keys, 1, PRECOMMIT_TYPE, 1, 0, &h);
    no_address.validator_address.clear();
    assert_eq!(
        set.add_vote(&no_address),
        Err((
            false,
            VoteError::InvalidValidatorAddress("empty address: invalid validator address".into())
        ))
    );
    let mut beyond = signed_vote(&vs, &keys, 1, PRECOMMIT_TYPE, 1, 0, &h);
    beyond.validator_index = 4;
    assert_eq!(
        set.add_vote(&beyond),
        Err((
            false,
            VoteError::InvalidValidatorIndex(
                "cannot find validator 4 in valSet of size 4: invalid validator index".into()
            )
        ))
    );

    // The same vote of a validator with another signature. Ed25519 is
    // deterministic, so this is not a second honest vote.
    let mut resigned = good.clone();
    resigned.signature[0] ^= 1;
    assert!(matches!(
        set.add_vote(&resigned),
        Err((false, VoteError::NonDeterministicSignature(_)))
    ));
    assert_eq!(set.get_by_index(0), Some(&good));

    // Extension data in a set that does not use extensions.
    let with_extension = signed_extended_precommit(&vs, &keys, 1, &h, b"ext");
    assert_eq!(
        set.add_vote(&with_extension),
        Err((
            false,
            VoteError::Other(
                "unexpected vote extension data present in vote; ext_len 3, sig_len 64".into()
            )
        ))
    );
    let mut only_data = signed_vote(&vs, &keys, 1, PRECOMMIT_TYPE, 1, 0, &h);
    only_data.extension = b"ext".to_vec();
    assert!(matches!(
        set.add_vote(&only_data),
        Err((false, VoteError::Other(_)))
    ));

    // Nothing but the first vote was counted.
    assert_eq!(set.sum(), 1);
    assert_eq!(set.bit_array().0, [true, false, false, false]);
    assert_eq!(set.list().len(), 1);
    assert!(set.get_by_index(1).is_none());
    assert_eq!(set.get_by_address(&vs.validators[0].address), Some(&good));
}

/// With vote extensions enabled, a non-nil precommit counts only with a
/// valid extension signature.
#[test]
fn extended_vote_set_requires_a_valid_extension_signature() {
    let (vs, keys) = val_set(4, 1);
    let h = [1u8; 32];
    let mut set = VoteSet::new_extended(CHAIN, 1, 0, PRECOMMIT_TYPE, vs.clone());

    // No extension signature.
    let bare = signed_vote(&vs, &keys, 0, PRECOMMIT_TYPE, 1, 0, &h);
    assert!(matches!(
        set.add_vote(&bare),
        Err((false, VoteError::InvalidSignature(_)))
    ));
    // An extension signature over another extension.
    let mut swapped = signed_extended_precommit(&vs, &keys, 0, &h, b"signed");
    swapped.extension = b"other".to_vec();
    assert!(matches!(
        set.add_vote(&swapped),
        Err((false, VoteError::InvalidSignature(_)))
    ));
    // An extension signature of another validator.
    let mut foreign = signed_extended_precommit(&vs, &keys, 0, &h, b"ext");
    foreign.extension_signature =
        signed_extended_precommit(&vs, &keys, 1, &h, b"ext").extension_signature;
    assert!(matches!(
        set.add_vote(&foreign),
        Err((false, VoteError::InvalidSignature(_)))
    ));
    assert_eq!(set.sum(), 0);

    for i in 0..3 {
        let vote = signed_extended_precommit(&vs, &keys, i, &h, b"ext");
        assert_eq!(set.add_vote(&vote), Ok(true));
    }
    assert_eq!(set.two_thirds_majority(), Some(block_id(&h)));
    // The extended commit keeps the extensions, and a vote set rebuilt
    // from it checks them again.
    let enabled = ctypes::params::AbciParams {
        vote_extensions_enable_height: 1,
    };
    let ec = set.make_extended_commit(&enabled).unwrap();
    assert_eq!(ec.extended_signatures[0].extension, b"ext");
    let back = VoteSet::from_extended_commit(CHAIN, &ec, vs.clone()).unwrap();
    assert_eq!(back.two_thirds_majority(), Some(block_id(&h)));
    let mut tampered = ec.clone();
    tampered.extended_signatures[1].extension = b"changed".to_vec();
    let error = VoteSet::from_extended_commit(CHAIN, &tampered, vs.clone()).unwrap_err();
    assert!(
        error.starts_with("failed to reconstruct vote set from extended commit: "),
        "{error}"
    );
    // A precommit set without a majority, or a prevote set, makes no commit.
    let mut prevotes = VoteSet::new(CHAIN, 1, 0, PREVOTE_TYPE, vs.clone());
    for i in 0..3 {
        prevotes
            .add_vote(&signed_vote(&vs, &keys, i, PREVOTE_TYPE, 1, 0, &h))
            .unwrap();
    }
    assert_eq!(
        prevotes.make_extended_commit(&enabled).unwrap_err(),
        "Cannot MakeExtendCommit() unless VoteSet.Type is PrecommitType"
    );
    let empty = VoteSet::new_extended(CHAIN, 1, 0, PRECOMMIT_TYPE, vs);
    assert_eq!(
        empty.make_extended_commit(&enabled).unwrap_err(),
        "Cannot MakeExtendCommit() unless a blockhash has +2/3"
    );
}

/// A stored commit with a signature that does not verify cannot become a
/// vote set: the node must not start a height from a commit it cannot
/// check.
#[test]
fn a_commit_with_a_bad_signature_does_not_become_a_vote_set() {
    let (vs, keys) = val_set(4, 1);
    let h = [7u8; 32];
    let mut set = VoteSet::new(CHAIN, 1, 0, PRECOMMIT_TYPE, vs.clone());
    for i in 0..4 {
        set.add_vote(&signed_vote(&vs, &keys, i, PRECOMMIT_TYPE, 1, 0, &h))
            .unwrap();
    }
    let commit = set
        .make_extended_commit(&ctypes::params::AbciParams::default())
        .unwrap()
        .to_commit();
    VoteSet::from_commit(CHAIN, &commit, vs.clone()).unwrap();

    let mut bad_signature = commit.clone();
    bad_signature.signatures[2].signature[0] ^= 1;
    let error = VoteSet::from_commit(CHAIN, &bad_signature, vs.clone()).unwrap_err();
    assert!(
        error.starts_with("failed to reconstruct vote set from commit: failed to verify vote"),
        "{error}"
    );
    // A commit for another chain ID does not verify either.
    assert!(VoteSet::from_commit("other-chain", &commit, vs.clone()).is_err());
    // A signature from a validator the set does not have.
    let (fewer, _) = val_set(3, 1);
    assert!(VoteSet::from_commit(CHAIN, &commit, fewer).is_err());
}

/// A peer may claim a +2/3 majority for one block per vote set. A second,
/// different claim is an error (the reactor disconnects the peer) and
/// does not replace the first.
#[test]
fn a_peer_cannot_claim_two_majorities_in_one_vote_set() {
    let (vs, keys) = val_set(4, 1);
    let (a, b) = ([1u8; 32], [2u8; 32]);
    let mut set = VoteSet::new(CHAIN, 1, 0, PREVOTE_TYPE, vs.clone());
    set.set_peer_maj23("peer", block_id(&a)).unwrap();
    set.set_peer_maj23("peer", block_id(&a)).unwrap();
    let error = set.set_peer_maj23("peer", block_id(&b)).unwrap_err();
    assert!(
        error.starts_with("setPeerMaj23: Received conflicting blockID from peer peer. Got "),
        "{error}"
    );
    assert_eq!(set.peer_maj23s().len(), 1);
    assert_eq!(set.peer_maj23s()["peer"], block_id(&a));
    // The claim alone counts no vote and makes no majority.
    assert_eq!(set.sum(), 0);
    assert!(!set.has_two_thirds_any());
    assert_eq!(set.two_thirds_majority(), None);
    // Votes for the claimed block are tracked per block; a block nobody
    // claimed or voted for has no array.
    set.add_vote(&signed_vote(&vs, &keys, 2, PREVOTE_TYPE, 1, 0, &a))
        .unwrap();
    assert_eq!(
        set.bit_array_by_block_id(&block_id(&a)).unwrap().0,
        [false, false, true, false]
    );
    assert!(set.bit_array_by_block_id(&block_id(&b)).is_none());
    assert_eq!(set.all_votes().len(), 1);
}

/// A majority claim allocates no per-validator vote slots: they come with
/// the first verified vote for the claimed block, and hold a pointer each
/// (Go's `[]*Vote`).
#[test]
fn majority_claims_allocate_no_vote_slots() {
    let n = 100usize;
    let (vs, keys) = val_set(100, 1);
    let word = std::mem::size_of::<usize>();
    let mut set = VoteSet::new(CHAIN, 1, 0, PREVOTE_TYPE, vs.clone());
    assert_eq!(set.vote_slot_bytes(), n * word);
    for peer in 0..50u8 {
        set.set_peer_maj23(&format!("peer{peer}"), block_id(&[peer + 1; 32]))
            .unwrap();
    }
    assert_eq!(set.peer_maj23s().len(), 50);
    assert_eq!(set.vote_slot_bytes(), n * word);
    // Every claimed block still has its (empty) bit array.
    for peer in 0..50u8 {
        let bits = set
            .bit_array_by_block_id(&block_id(&[peer + 1; 32]))
            .unwrap();
        assert_eq!(bits.0, vec![false; n]);
    }
    // The first vote for a claimed block allocates that block's slots only.
    let a = [1u8; 32];
    assert_eq!(
        set.add_vote(&signed_vote(&vs, &keys, 3, PREVOTE_TYPE, 1, 0, &a)),
        Ok(true)
    );
    assert_eq!(set.vote_slot_bytes(), 2 * n * word);
    assert!(set.bit_array_by_block_id(&block_id(&a)).unwrap().get(3));
    // A conflicting vote for another claimed block is kept for that block
    // (the claim asks for it) and reported.
    let b = [2u8; 32];
    let conflicting = signed_vote(&vs, &keys, 3, PREVOTE_TYPE, 1, 0, &b);
    assert!(matches!(
        set.add_vote(&conflicting),
        Err((true, VoteError::Conflicting { .. }))
    ));
    assert_eq!(set.vote_slot_bytes(), 3 * n * word);
    assert!(set.bit_array_by_block_id(&block_id(&b)).unwrap().get(3));
    assert_eq!(set.add_vote(&conflicting), Ok(false));
    assert_eq!(set.all_votes().len(), 2);
    assert_eq!(set.get_by_index(3).unwrap().block_id, block_id(&a));
    assert_eq!(set.sum(), 1);
}

/// A copy of a height vote set shares the vote sets with the original.
/// A change to the original leaves the copy as it was and unshares only
/// the vote set that changed.
#[test]
fn a_copied_height_vote_set_shares_its_vote_sets() {
    let (vs, keys) = val_set(4, 1);
    let mut hvs = HeightVoteSet::new(CHAIN, 1, vs.clone(), false);
    hvs.set_round(1);
    let copy = hvs.clone();
    for round in [0, 1] {
        assert!(std::ptr::eq(
            hvs.prevotes(round).unwrap(),
            copy.prevotes(round).unwrap()
        ));
        assert!(std::ptr::eq(
            hvs.precommits(round).unwrap(),
            copy.precommits(round).unwrap()
        ));
    }
    // One validator set for all vote sets of the height.
    assert!(std::ptr::eq(
        hvs.prevotes(0).unwrap().validators(),
        hvs.precommits(1).unwrap().validators()
    ));
    let vote = signed_vote(&vs, &keys, 0, PREVOTE_TYPE, 1, 0, &[7; 32]);
    assert_eq!(hvs.add_vote(&vote, "peer"), Ok(true));
    hvs.set_peer_maj23(1, PRECOMMIT_TYPE, "peer", block_id(&[7; 32]))
        .unwrap();
    assert_eq!(hvs.prevotes(0).unwrap().list(), vec![vote]);
    assert_eq!(hvs.precommits(1).unwrap().peer_maj23s().len(), 1);
    assert!(copy.prevotes(0).unwrap().list().is_empty());
    assert!(copy.precommits(1).unwrap().peer_maj23s().is_empty());
    assert!(!std::ptr::eq(
        hvs.prevotes(0).unwrap(),
        copy.prevotes(0).unwrap()
    ));
    assert!(!std::ptr::eq(
        hvs.precommits(1).unwrap(),
        copy.precommits(1).unwrap()
    ));
    assert!(std::ptr::eq(
        hvs.precommits(0).unwrap(),
        copy.precommits(0).unwrap()
    ));
    assert!(std::ptr::eq(
        hvs.prevotes(1).unwrap(),
        copy.prevotes(1).unwrap()
    ));
    // A copy of a vote set shares the votes.
    let set = hvs.prevotes(0).unwrap();
    let set_copy = set.clone();
    assert!(std::ptr::eq(
        set.get_by_index(0).unwrap(),
        set_copy.get_by_index(0).unwrap()
    ));
}

/// A peer's round-step message must name a height the chain can have, with
/// a last-commit round that fits it (`NewRoundStepMessage.ValidateHeight`).
#[test]
fn round_step_heights_from_peers_are_checked_against_the_initial_height() {
    use crate::reactor::validate_height;
    let initial = 10;
    assert_eq!(validate_height(10, -1, initial), Ok(()));
    assert_eq!(validate_height(11, 0, initial), Ok(()));
    assert_eq!(validate_height(i64::MAX, i32::MAX, initial), Ok(()));
    for height in [9, 0, -1, i64::MIN] {
        assert_eq!(
            validate_height(height, -1, initial),
            Err(format!(
                "invalid Height {height} (lower than initial height 10)"
            ))
        );
    }
    for last_commit_round in [0, 1, -2] {
        assert_eq!(
            validate_height(10, last_commit_round, initial),
            Err(format!(
                "invalid LastCommitRound {last_commit_round} (must be -1 for initial height 10)"
            ))
        );
    }
    for last_commit_round in [-1, -2, i32::MIN] {
        assert_eq!(
            validate_height(11, last_commit_round, initial),
            Err("LastCommitRound can only be negative for initial height 10".into())
        );
    }
}
