//! Ports of `evidence/pool_test.go` and `evidence/reactor_test.go` on
//! in-memory stores.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::many_single_char_names,
    reason = "test code ported from Go: failures panic and Go's short names are kept"
)]

use std::sync::{Arc, Mutex};

use ctypes::{BlockId, Commit, PartSetHeader, PubKey, Validator, ValidatorSet, Vote};
use kvdb::MemBackend;

use super::*;
use crate::reactor::{GossipPeer, Reactor};

const CHAIN: &str = "evidence-test";

struct Key {
    priv_key: crypto::ed25519::PrivateKeyBytes,
    pub_key: PubKey,
}

fn key(i: u8) -> Key {
    let pk = crypto::ed25519::private_key_from_seed(&[i + 7; 32]);
    let pubk = crypto::ed25519::public_key_from_private_key(&pk).unwrap();
    Key {
        priv_key: pk,
        pub_key: PubKey::Ed25519(pubk),
    }
}

fn t(h: i64) -> Time {
    Time::from_unix(1_700_000_000 + h * 60, 0)
}

fn vals() -> ValidatorSet {
    ValidatorSet::new(&[
        Validator::new(key(0).pub_key, 10),
        Validator::new(key(1).pub_key, 10),
    ])
    .unwrap()
}

fn state_at(h: i64, vs: &ValidatorSet) -> State {
    let mut st = nodestore::state::make_genesis_state(&nodestore::GenesisDoc {
        genesis_time: t(0),
        chain_id: CHAIN.into(),
        initial_height: 1,
        consensus_params: ctypes::ConsensusParams::default_params(),
        validators: Vec::new(),
        app_hash: Vec::new(),
        app_state: Vec::new(),
    })
    .unwrap();
    st.last_block_height = h;
    st.last_block_time = t(h);
    st.validators = vs.clone();
    st.next_validators = vs.clone();
    st.last_validators = vs.clone();
    st
}

struct Env {
    ss: StateStore,
    bs: BlockStore,
    db: Arc<dyn KvBackend>,
}

/// Stores with blocks 1..=n (block time t(h)) and validators.
fn env(n: i64) -> Env {
    let ss = StateStore::new(Arc::new(MemBackend::new()));
    let bs = BlockStore::new(Arc::new(MemBackend::new())).unwrap();
    let vs = vals();
    for h in 1..=n {
        ss.bootstrap(&state_at(h, &vs)).unwrap();
        let mut b = ctypes::Block::make(
            h,
            ctypes::Data::default(),
            Some(Commit::default()),
            Vec::new(),
        );
        b.header.time = t(h);
        b.header.chain_id = CHAIN.into();
        b.header.proposer_address = vals().validators[0].address.clone();
        b.header.validators_hash = vals().hash();
        b.header.next_validators_hash = vals().hash();
        let parts = b.make_part_set(ctypes::BLOCK_PART_SIZE_BYTES).unwrap();
        bs.save_block(
            &mut b,
            &parts,
            &Commit {
                height: h,
                ..Commit::default()
            },
        )
        .unwrap();
    }
    ss.save(&state_at(n, &vs)).unwrap();
    assert!(bs.load_block_meta(1).unwrap().is_some());
    Env {
        ss,
        bs,
        db: Arc::new(MemBackend::new()),
    }
}

fn pool(e: &Env) -> Pool {
    Pool::new(Arc::clone(&e.db), e.ss.clone(), e.bs.clone()).unwrap()
}

fn vote(k: &Key, idx: i32, height: i64, block: &[u8]) -> Vote {
    let mut v = Vote {
        vote_type: ctypes::vote::PREVOTE_TYPE,
        height,
        round: 0,
        block_id: BlockId {
            hash: hash::sha256(block).to_vec(),
            part_set_header: PartSetHeader {
                total: 1,
                hash: hash::sha256(b"parts").to_vec(),
            },
        },
        timestamp: t(height),
        validator_address: k.pub_key.address(),
        validator_index: idx,
        ..Vote::default()
    };
    let sb = ctypes::canonical::vote_sign_bytes(CHAIN, &v.to_proto()).unwrap();
    v.signature = crypto::ed25519::sign(&k.priv_key, &sb).unwrap().to_vec();
    v
}

fn dve(height: i64) -> Evidence {
    let k = key(0);
    let idx = vals().get_by_address(&k.pub_key.address()).unwrap().0;
    Evidence::DuplicateVote(
        DuplicateVoteEvidence::new(
            vote(&k, idx, height, b"a"),
            vote(&k, idx, height, b"b"),
            t(height),
            &vals(),
        )
        .unwrap(),
    )
}

#[test]
fn evidence_pool_basic() {
    // TestEvidencePoolBasic
    let e = env(10);
    let p = pool(&e);
    assert_eq!(p.pending_evidence(-1), (Vec::new(), 0));
    let ev = dve(5);
    p.add_evidence(ev.clone()).unwrap();
    assert_eq!(p.size(), 1);
    let (evs, size) = p.pending_evidence(-1);
    assert_eq!(evs, vec![ev.clone()]);
    let enc = ev.to_proto().unwrap().encoded_len();
    assert_eq!(
        size,
        i64::try_from(1 + prost::encoding::encoded_len_varint(enc as u64) + enc).unwrap()
    );
    // max bytes too small
    assert_eq!(p.pending_evidence(size - 1).0.len(), 0);
    // adding it again is a no-op
    p.add_evidence(ev.clone()).unwrap();
    assert_eq!(p.size(), 1);
    assert_eq!(p.next_after(None).unwrap().1, ev);
    // committed in block 11
    p.update(&state_at(11, &vals()), std::slice::from_ref(&ev));
    assert_eq!(p.size(), 0);
    assert!(p.is_committed(&ev));
    assert!(!p.is_pending(&ev));
    assert!(p.next_after(None).is_none());
    // committed evidence is silently ignored by AddEvidence, refused by CheckEvidence
    p.add_evidence(ev.clone()).unwrap();
    assert_eq!(p.size(), 0);
    assert!(
        p.check_evidence(&[ev])
            .unwrap_err()
            .contains("evidence was already committed")
    );
}

#[test]
fn key_layout_matches_go() {
    let ev = dve(5);
    let k = key_pending(&ev);
    assert_eq!(k[0], 0x01);
    let suffix = std::str::from_utf8(&k[1..]).unwrap();
    assert_eq!(&suffix[..17], "0000000000000005/");
    assert_eq!(suffix[17..], hex::encode_upper(ev.hash()));
    assert_eq!(key_committed(&ev)[0], 0x00);
    assert_eq!(encode_int64_value(5), vec![0x08, 0x05]);
}

#[test]
fn add_expired_evidence() {
    // TestAddExpiredEvidence: expired only when both the block age and
    // the time age exceed the params.
    let e = env(10);
    let p = pool(&e);
    let mut st = state_at(10, &vals());
    st.consensus_params.evidence.max_age_num_blocks = 3;
    st.consensus_params.evidence.max_age_duration = 5 * 60 * 1_000_000_000;
    // re-seat the pool on these params
    let p2 = Pool::with_state(Arc::new(MemBackend::new()), e.ss.clone(), e.bs.clone(), st).unwrap();
    // height 7: 3 blocks old (not > 3) -> fine
    p2.add_evidence(dve(7)).unwrap();
    // height 6: 4 blocks old, 4 minutes old (not > 5) -> fine
    p2.add_evidence(dve(6)).unwrap();
    // height 4: 6 blocks and 6 minutes -> expired
    let err = p2.add_evidence(dve(4)).unwrap_err();
    assert!(
        matches!(&err, AddError::Invalid(s) if s.contains("is too old")),
        "{err}"
    );
    // unknown height
    let err = p2.add_evidence(dve(20)).unwrap_err();
    assert!(
        matches!(&err, AddError::Invalid(s) if s.contains("don't have header #20")),
        "{err}"
    );
    drop(p);
}

#[test]
fn report_conflicting_votes() {
    // TestReportConflictingVotes: votes become evidence at the next Update
    // with the block time and validator set of their height.
    let e = env(10);
    let p = pool(&e);
    let k = key(1);
    let idx = vals().get_by_address(&k.pub_key.address()).unwrap().0;
    let (a, b) = (vote(&k, idx, 11, b"x"), vote(&k, idx, 11, b"y"));
    p.report_conflicting_votes(a.clone(), b.clone());
    assert_eq!(p.size(), 0);
    let mut st = state_at(11, &vals());
    st.last_block_time = t(11);
    p.update(&st, &[]);
    assert_eq!(p.size(), 1);
    let (evs, _) = p.pending_evidence(-1);
    let Evidence::DuplicateVote(d) = &evs[0] else {
        panic!()
    };
    assert_eq!(d.timestamp, t(11));
    assert_eq!(d.total_voting_power, 20);
    assert_eq!(d.validator_power, 10);
    // the same votes again are not duplicated; votes from an older height
    // use the stored block time
    p.report_conflicting_votes(b, a);
    let (a5, b5) = (vote(&k, idx, 5, b"x"), vote(&k, idx, 5, b"y"));
    p.report_conflicting_votes(a5, b5);
    // votes from the future are dropped
    p.report_conflicting_votes(vote(&k, idx, 50, b"x"), vote(&k, idx, 50, b"y"));
    p.update(&state_at(12, &vals()), &[]);
    assert_eq!(p.size(), 2);
    let (evs, _) = p.pending_evidence(-1);
    assert_eq!(evs[0].height(), 5, "pending evidence is listed by height");
    assert_eq!(evs[0].time(), t(5));
    // an Update with a lower height is ignored (Go panics)
    p.update(&state_at(12, &vals()), &[]);
    assert_eq!(p.state().last_block_height, 12);
}

#[test]
fn expired_pending_evidence_is_pruned() {
    // TestEvidencePoolUpdate: pending evidence expires.
    let e = env(10);
    let p = pool(&e);
    p.add_evidence(dve(2)).unwrap();
    p.add_evidence(dve(9)).unwrap();
    let mut st = state_at(11, &vals());
    p.update(&st, &[]);
    assert_eq!(p.size(), 2);
    let params = st.consensus_params.evidence;
    // the pool prunes once past the expiry point it computed (height
    // ev + maxAge + 1, time ev + maxAge + 1s), strictly
    st.last_block_height = 2 + params.max_age_num_blocks + 1;
    st.last_block_time =
        nodestore::state::add_duration(t(2), params.max_age_duration + 2_000_000_000);
    p.update(&st, &[]);
    assert_eq!(p.size(), 2);
    st.last_block_height += 1;
    p.update(&st, &[]);
    assert_eq!(p.size(), 1);
    assert_eq!(p.pending_evidence(-1).0[0].height(), 9);
    assert_eq!(p.next_after(None).unwrap().1.height(), 9);
}

#[test]
fn recover_pending_evidence() {
    // TestRecoverPendingEvidence: pending evidence survives a restart,
    // expired evidence is dropped on startup.
    let e = env(10);
    let p = pool(&e);
    p.add_evidence(dve(3)).unwrap();
    p.add_evidence(dve(8)).unwrap();
    drop(p);
    let p = pool(&e);
    assert_eq!(p.size(), 2);
    assert_eq!(p.next_after(None).unwrap().1.height(), 3);
    drop(p);
    let mut st = state_at(10, &vals());
    st.consensus_params.evidence.max_age_num_blocks = 5;
    st.consensus_params.evidence.max_age_duration = 6 * 60 * 1_000_000_000;
    let p = Pool::with_state(Arc::clone(&e.db), e.ss.clone(), e.bs.clone(), st).unwrap();
    assert_eq!(p.size(), 1);
    assert_eq!(p.pending_evidence(-1).0[0].height(), 8);
}

#[test]
fn check_evidence_rules() {
    // TestVerifyPendingEvidencePasses / TestVerifyDuplicatedEvidenceFails
    let e = env(10);
    let p = pool(&e);
    let ev = dve(4);
    p.add_evidence(ev.clone()).unwrap();
    p.check_evidence(std::slice::from_ref(&ev)).unwrap();
    assert!(
        p.check_evidence(&[ev.clone(), ev.clone()])
            .unwrap_err()
            .contains("duplicate evidence")
    );
    // not yet pending: verified and added
    let ev2 = dve(6);
    p.check_evidence(std::slice::from_ref(&ev2)).unwrap();
    assert!(p.is_pending(&ev2));
    // invalid evidence (bad signature) is rejected with the verify error
    let Evidence::DuplicateVote(mut d) = dve(7) else {
        panic!()
    };
    d.vote_b.as_mut().unwrap().signature[0] ^= 1;
    assert_eq!(
        p.check_evidence(&[Evidence::DuplicateVote(d)]).unwrap_err(),
        "verifying VoteB: invalid signature"
    );
}

struct FakePeer {
    id: String,
    height: Mutex<Option<i64>>,
    sent: Mutex<Vec<Vec<u8>>>,
}

impl GossipPeer for FakePeer {
    fn id(&self) -> String {
        self.id.clone()
    }
    fn is_running(&self) -> bool {
        true
    }
    fn consensus_height(&self) -> Option<i64> {
        *self.height.lock().unwrap()
    }
    fn send(&self, msg: Vec<u8>) -> bool {
        self.sent.lock().unwrap().push(msg);
        true
    }
}

#[test]
fn stopped_gossip_releases_its_pool_before_returning() {
    use p2p::Reactor as _;

    let reactor = Arc::new(Reactor::new(pool(&env(1))));
    for _ in 0..2 {
        reactor.clone().on_start().unwrap();
        reactor.on_stop();
        assert_eq!(Arc::strong_count(&reactor), 1);
    }
}

#[test]
fn reactor_gossips_to_ready_peers() {
    // TestReactorBroadcastEvidence / TestReactorSelectiveBroadcast
    let e = env(10);
    let p = pool(&e);
    let r = Reactor::new(p.clone());
    let peer = Arc::new(FakePeer {
        id: "a".into(),
        height: Mutex::new(None),
        sent: Mutex::new(Vec::new()),
    });
    r.add_gossip_peer(peer.clone());
    let ev1 = dve(5);
    let ev2 = dve(7);
    p.add_evidence(ev1.clone()).unwrap();
    p.add_evidence(ev2.clone()).unwrap();
    let now = std::time::Instant::now();
    // no consensus state yet: nothing sent
    r.gossip_step(now);
    assert!(peer.sent.lock().unwrap().is_empty());
    // peer at height 6: only evidence below its height (after the 10 s
    // rescan, as in Go)
    *peer.height.lock().unwrap() = Some(6);
    r.gossip_step(now + crate::reactor::BROADCAST_EVIDENCE_INTERVAL);
    r.gossip_step(now + crate::reactor::BROADCAST_EVIDENCE_INTERVAL * 2);
    let sent: Vec<Evidence> = peer
        .sent
        .lock()
        .unwrap()
        .iter()
        .flat_map(|m| {
            crate::reactor::evidence_list_from_proto(
                &pb::EvidenceList::decode(m.as_slice()).unwrap(),
            )
            .unwrap()
        })
        .collect();
    assert!(sent.contains(&ev1));
    assert!(!sent.contains(&ev2));
    // a second node receives it
    let e2 = env(10);
    let p2 = pool(&e2);
    let r2 = Reactor::new(p2.clone());
    let msg = peer.sent.lock().unwrap()[0].clone();
    r2.receive_bytes("a", &msg).unwrap();
    assert!(p2.is_pending(&ev1));
    // invalid evidence disconnects the sender
    let Evidence::DuplicateVote(mut d) = dve(8) else {
        panic!()
    };
    d.total_voting_power = 1;
    let bad = crate::reactor::evidence_list_to_proto(&[Evidence::DuplicateVote(d)]).unwrap();
    assert!(
        r2.receive_bytes("a", &bad.encode_to_vec())
            .unwrap_err()
            .starts_with("Invalid evidence: ")
    );
    // undecodable lists too
    assert!(r2.receive_bytes("a", &[0x0a, 0x02, 0x0a, 0x00]).is_err());
}

#[test]
fn reactor_does_not_gossip_committed_or_old_evidence() {
    // TestReactorsGossipNoCommittedEvidence
    let e = env(10);
    let p = pool(&e);
    let r = Reactor::new(p.clone());
    let ev = dve(5);
    p.add_evidence(ev.clone()).unwrap();
    p.update(&state_at(11, &vals()), &[ev]);
    let peer = Arc::new(FakePeer {
        id: "a".into(),
        height: Mutex::new(Some(100_000_000)),
        sent: Mutex::new(Vec::new()),
    });
    r.add_gossip_peer(peer.clone());
    // pending but too old for the peer
    p.add_evidence(dve(6)).unwrap();
    r.gossip_step(std::time::Instant::now());
    assert!(peer.sent.lock().unwrap().is_empty());
}

/// Heights at the edge of `i64` neither panic the age checks nor make old
/// evidence look new.
#[test]
fn extreme_heights_do_not_overflow_the_age_checks() {
    let e = env(10);
    let p = pool(&e);
    let r = Reactor::new(p.clone());
    let peer = FakePeer {
        id: "a".into(),
        height: Mutex::new(Some(i64::MAX)),
        sent: Mutex::new(Vec::new()),
    };
    assert_eq!(r.prepare_evidence_message(&peer, &dve(-5)), None);
    let g = p.lock();
    assert!(g.is_expired(i64::MIN, t(-10_000)));
    assert!(!g.is_expired(i64::MAX, t(10)));
}

// ---------------------------------------------------------------------
// Failure behaviour

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// A database whose reads, range scans and writes can be made to fail.
#[derive(Debug, Default)]
struct FaultyDb {
    inner: MemBackend,
    fail_get: AtomicBool,
    fail_range: AtomicBool,
    fail_write: AtomicBool,
}

impl KvBackend for FaultyDb {
    fn get(&self, key: &[u8]) -> kvdb::Result<Option<Vec<u8>>> {
        if self.fail_get.load(Ordering::SeqCst) {
            return Err(kvdb::Error::new("injected read failure"));
        }
        self.inner.get(key)
    }
    fn range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        reverse: bool,
    ) -> kvdb::Result<kvdb::KvIter> {
        if self.fail_range.load(Ordering::SeqCst) {
            return Err(kvdb::Error::new("injected scan failure"));
        }
        self.inner.range(start, end, reverse)
    }
    fn write(&self, batch: WriteBatch) -> kvdb::Result<()> {
        if self.fail_write.load(Ordering::SeqCst) {
            return Err(kvdb::Error::new("injected write failure"));
        }
        self.inner.write(batch)
    }
    fn sync(&self) -> kvdb::Result<()> {
        self.inner.sync()
    }
}

fn faulty_pool(e: &Env) -> (Pool, Arc<FaultyDb>) {
    let db = Arc::new(FaultyDb::default());
    let pool = Pool::new(db.clone(), e.ss.clone(), e.bs.clone()).unwrap();
    (pool, db)
}

fn duplicate_vote(ev: Evidence) -> DuplicateVoteEvidence {
    let Evidence::DuplicateVote(d) = ev else {
        panic!("not duplicate vote evidence")
    };
    d
}

/// Evidence that cannot be written to the database is reported as a
/// storage error (the sender is not punished), is not counted, and is not
/// offered to the gossip routine.
#[test]
fn evidence_that_cannot_be_persisted_is_not_pending_or_gossiped() {
    let e = env(10);
    let (p, db) = faulty_pool(&e);
    let ev = dve(5);
    db.fail_write.store(true, Ordering::SeqCst);
    let error = p.add_evidence(ev.clone()).unwrap_err();
    assert_eq!(
        error,
        AddError::Other(
            "can't add evidence to pending list: can't persist evidence: kvdb: injected write failure"
                .into()
        )
    );
    assert_eq!(
        error.to_string(),
        "can't add evidence to pending list: can't persist evidence: kvdb: injected write failure"
    );
    assert_eq!(p.size(), 0);
    assert!(!p.is_pending(&ev));
    assert_eq!(p.next_after(None), None);
    assert_eq!(p.pending_evidence(-1), (Vec::new(), 0));

    // The reactor keeps the peer: a local storage error is not its fault.
    let reactor = Reactor::new(p.clone());
    let msg = crate::reactor::evidence_list_to_proto(std::slice::from_ref(&ev))
        .unwrap()
        .encode_to_vec();
    reactor.receive_bytes("peer", &msg).unwrap();
    assert_eq!(p.size(), 0);

    // Conflicting votes from consensus are dropped the same way.
    let k = key(1);
    let idx = vals().get_by_address(&k.pub_key.address()).unwrap().0;
    p.report_conflicting_votes(vote(&k, idx, 11, b"x"), vote(&k, idx, 11, b"y"));
    p.update(&state_at(11, &vals()), &[]);
    assert_eq!(p.size(), 0);
    assert_eq!(p.next_after(None), None);

    // Once the database works again the same evidence is accepted.
    db.fail_write.store(false, Ordering::SeqCst);
    reactor.receive_bytes("peer", &msg).unwrap();
    assert_eq!(p.size(), 1);
    assert_eq!(p.next_after(None).unwrap().1, ev);
}

/// Every way duplicate-vote evidence from a peer can be wrong gives
/// `Invalid` (the sender is disconnected) with Go's reason, and nothing is
/// stored or gossiped.
#[test]
fn invalid_duplicate_vote_evidence_is_refused_with_the_reason_and_not_stored() {
    let e = env(10);
    let p = pool(&e);
    let k0 = key(0);
    let k1 = key(1);
    let outsider = key(9);
    let idx0 = vals().get_by_address(&k0.pub_key.address()).unwrap().0;
    let idx1 = vals().get_by_address(&k1.pub_key.address()).unwrap().0;
    let good = || duplicate_vote(dve(5));
    let with = |change: &dyn Fn(&mut DuplicateVoteEvidence)| {
        let mut d = good();
        change(&mut d);
        Evidence::DuplicateVote(d)
    };
    let cases: Vec<(Evidence, String)> = vec![
        (
            with(&|d| d.timestamp = t(6)),
            "evidence has a different time to the block it is associated with (".into(),
        ),
        (
            with(&|d| {
                d.vote_a = Some(vote(&outsider, 0, 5, b"a"));
                d.vote_b = Some(vote(&outsider, 0, 5, b"b"));
            }),
            format!(
                "address {} was not a validator at height 5",
                hex::encode_upper(outsider.pub_key.address())
            ),
        ),
        (
            with(&|d| d.vote_b.as_mut().unwrap().round = 1),
            "h/r/s does not match: 5/0/SIGNED_MSG_TYPE_PREVOTE vs 5/1/SIGNED_MSG_TYPE_PREVOTE"
                .into(),
        ),
        (
            with(&|d| d.vote_b = Some(vote(&k1, idx1, 5, b"b"))),
            format!(
                "validator addresses do not match: {} vs {}",
                hex::encode_upper(k0.pub_key.address()),
                hex::encode_upper(k1.pub_key.address())
            ),
        ),
        (
            with(&|d| d.vote_b.clone_from(&d.vote_a)),
            "block IDs are the same (".into(),
        ),
        (
            with(&|d| d.validator_power = 11),
            "validator power from evidence and our validator set does not match (11 != 10)".into(),
        ),
        (
            with(&|d| d.total_voting_power = 21),
            "total voting power from the evidence and our validator set does not match (21 != 20)"
                .into(),
        ),
        (
            with(&|d| d.vote_a.as_mut().unwrap().signature[0] ^= 1),
            "verifying VoteA: invalid signature".into(),
        ),
        (
            // A valid signature, but of another validator's key.
            with(&|d| {
                let forged = vote(&k1, idx0, 5, b"b");
                d.vote_b.as_mut().unwrap().signature = forged.signature;
            }),
            "verifying VoteB: invalid signature".into(),
        ),
    ];
    for (ev, reason) in cases {
        let error = p
            .add_evidence(ev.clone())
            .expect_err(&format!("accepted: {reason}"));
        let AddError::Invalid(message) = &error else {
            panic!("{reason}: {error:?}");
        };
        assert!(
            message.starts_with(&format!("Invalid evidence: {reason}")),
            "{message} (want {reason})"
        );
        assert!(message.contains(". Evidence: "), "{message}");
        assert_eq!(p.size(), 0, "{reason}");
        assert!(!p.is_pending(&ev), "{reason}");
        assert_eq!(p.next_after(None), None, "{reason}");
        // A block that carries it is refused with the same reason.
        let in_block = p.check_evidence(std::slice::from_ref(&ev)).unwrap_err();
        assert!(in_block.starts_with(&reason), "{in_block} (want {reason})");
        assert!(!p.is_pending(&ev), "{reason}");
    }
}

/// Conflicting votes that cannot become evidence are dropped one pair at a
/// time; the rest of the buffer is still processed.
#[test]
fn unusable_conflicting_votes_are_dropped_without_blocking_the_rest() {
    let e = env(10);
    let p = pool(&e);
    let k = key(1);
    let idx = vals().get_by_address(&k.pub_key.address()).unwrap().0;
    let outsider = key(9);
    // Not a validator: no evidence can be formed.
    p.report_conflicting_votes(vote(&outsider, 0, 11, b"x"), vote(&outsider, 0, 11, b"y"));
    // A height above the new state.
    p.report_conflicting_votes(vote(&k, idx, 12, b"x"), vote(&k, idx, 12, b"y"));
    // An old height the stores have no block for.
    p.report_conflicting_votes(vote(&k, idx, 0, b"x"), vote(&k, idx, 0, b"y"));
    // A usable pair, last. Its height is in the stores.
    p.report_conflicting_votes(vote(&k, idx, 10, b"x"), vote(&k, idx, 10, b"y"));
    p.update(&state_at(11, &vals()), &[]);
    assert_eq!(p.size(), 1);
    let (seq, ev) = p.next_after(None).unwrap();
    assert_eq!(ev.height(), 10);
    assert_eq!(p.next_after(Some(seq)), None);

    // The dropped pairs are gone: a later update does not bring them back.
    p.update(&state_at(12, &vals()), &[]);
    assert_eq!(p.size(), 1);

    // Votes for evidence that a block already committed are not re-added.
    // Height 9 is in the stores, so only the "committed" check can stop it.
    p.report_conflicting_votes(vote(&k, idx, 9, b"x"), vote(&k, idx, 9, b"y"));
    p.update(&state_at(13, &vals()), &[]);
    assert_eq!(p.size(), 2);
    let old = p
        .pending_evidence(-1)
        .0
        .into_iter()
        .find(|ev| ev.height() == 9)
        .unwrap();
    p.update(&state_at(14, &vals()), std::slice::from_ref(&old));
    assert_eq!(p.size(), 1);
    assert!(p.is_committed(&old));
    p.report_conflicting_votes(vote(&k, idx, 9, b"x"), vote(&k, idx, 9, b"y"));
    // The same votes for evidence that is still pending are not added twice.
    p.report_conflicting_votes(vote(&k, idx, 10, b"x"), vote(&k, idx, 10, b"y"));
    p.update(&state_at(15, &vals()), &[]);
    assert_eq!(p.size(), 1);
    assert!(!p.is_pending(&old));
    assert_eq!(p.next_after(None).unwrap().1, ev);
    assert_eq!(p.next_after(Some(seq)), None);
}

/// An update that does not move the height forward changes nothing: no
/// evidence is marked committed and the reported votes are kept for the
/// next real update (Go panics here).
#[test]
fn update_with_a_stale_height_changes_nothing() {
    let e = env(10);
    let p = pool(&e);
    let ev = dve(5);
    p.add_evidence(ev.clone()).unwrap();
    let k = key(1);
    let idx = vals().get_by_address(&k.pub_key.address()).unwrap().0;
    p.report_conflicting_votes(vote(&k, idx, 10, b"x"), vote(&k, idx, 10, b"y"));
    for stale in [10, 9] {
        p.update(&state_at(stale, &vals()), std::slice::from_ref(&ev));
        assert_eq!(p.state().last_block_height, 10);
        assert!(p.is_pending(&ev));
        assert!(!p.is_committed(&ev));
        assert_eq!(p.size(), 1);
    }
    p.update(&state_at(11, &vals()), &[]);
    assert_eq!(p.size(), 2);
    assert_eq!(p.state().last_block_height, 11);
}

/// A scan failure or an undecodable entry gives an empty proposal list at
/// run time and a failed start, never a panic and never a partial list.
#[test]
fn unreadable_pending_evidence_is_an_empty_list_and_a_failed_start() {
    let e = env(10);
    let (p, db) = faulty_pool(&e);
    p.add_evidence(dve(5)).unwrap();
    p.add_evidence(dve(7)).unwrap();
    assert_eq!(p.pending_evidence(-1).0.len(), 2);

    db.fail_range.store(true, Ordering::SeqCst);
    assert_eq!(p.pending_evidence(-1), (Vec::new(), 0));
    let error = Pool::new(db.clone(), e.ss.clone(), e.bs.clone()).unwrap_err();
    assert_eq!(error, "database error: kvdb: injected scan failure");
    db.fail_range.store(false, Ordering::SeqCst);

    // An entry under a pending key that is not evidence.
    let mut batch = WriteBatch::new();
    let mut junk_key = vec![BASE_KEY_PENDING];
    junk_key.extend_from_slice(b"0000000000000006/JUNK");
    batch.put(junk_key, vec![0xff, 0xff]);
    db.inner.write(batch).unwrap();
    assert_eq!(p.pending_evidence(-1), (Vec::new(), 0));
    assert!(Pool::new(db.clone(), e.ss.clone(), e.bs.clone()).is_err());
    // The readable entries were not deleted by the failed start.
    assert!(p.is_pending(&dve(5)));
    assert!(p.is_pending(&dve(7)));
}

/// The size limit of a proposal never splits an evidence: the list holds
/// the oldest evidence that fits, and reports its exact encoded size.
#[test]
fn pending_evidence_respects_the_byte_limit_oldest_first() {
    let e = env(10);
    let p = pool(&e);
    for h in [8, 3, 6] {
        p.add_evidence(dve(h)).unwrap();
    }
    let (all, total) = p.pending_evidence(-1);
    assert_eq!(
        all.iter().map(Evidence::height).collect::<Vec<_>>(),
        [3, 6, 8]
    );
    let (one, one_size) = p.pending_evidence(total / 3);
    assert_eq!(one.len(), 1);
    assert_eq!(one[0].height(), 3);
    let (two, two_size) = p.pending_evidence(total - 1);
    assert_eq!(two.iter().map(Evidence::height).collect::<Vec<_>>(), [3, 6]);
    assert!(one_size < two_size);
    assert!(two_size < total);
    assert_eq!(p.pending_evidence(two_size).0.len(), 2);
    assert_eq!(p.pending_evidence(0), (Vec::new(), 0));
    // The gossip list keeps insertion order instead.
    assert_eq!(p.next_after(None).unwrap().1.height(), 8);
}

/// The handle the block executor uses reaches the same pool and reports
/// invalid block evidence as an error.
#[test]
fn executor_handle_shares_the_pool() {
    let e = env(10);
    let p = pool(&e);
    let mut handle = p.executor_handle();
    let state = state_at(10, &vals());
    let ev = dve(5);
    handle
        .check_evidence(&state, std::slice::from_ref(&ev))
        .unwrap();
    assert!(p.is_pending(&ev));
    assert_eq!(handle.pending_evidence(-1).0, vec![ev.clone()]);
    let mut bad = duplicate_vote(dve(6));
    bad.total_voting_power = 1;
    let error = handle
        .check_evidence(&state, &[Evidence::DuplicateVote(bad)])
        .unwrap_err();
    assert!(
        error
            .to_string()
            .starts_with("total voting power from the evidence and our validator set"),
        "{error}"
    );
    let k = key(1);
    let idx = vals().get_by_address(&k.pub_key.address()).unwrap().0;
    handle.report_conflicting_votes(vote(&k, idx, 11, b"x"), vote(&k, idx, 11, b"y"));
    handle.update(&state_at(11, &vals()), std::slice::from_ref(&ev));
    assert!(p.is_committed(&ev));
    assert_eq!(p.size(), 1);
    assert_eq!(p.store_height(), 10);
    assert_eq!(p.block_source().height(), 10);
}

/// A gossip peer whose state the test controls.
struct ScriptedPeer {
    running: AtomicBool,
    accept: AtomicBool,
    height: Mutex<Option<i64>>,
    sends: AtomicUsize,
    sent: Mutex<Vec<Evidence>>,
}

impl ScriptedPeer {
    fn at(height: i64) -> Arc<Self> {
        Arc::new(Self {
            running: AtomicBool::new(true),
            accept: AtomicBool::new(true),
            height: Mutex::new(Some(height)),
            sends: AtomicUsize::new(0),
            sent: Mutex::new(Vec::new()),
        })
    }
    fn sent_heights(&self) -> Vec<i64> {
        self.sent
            .lock()
            .unwrap()
            .iter()
            .map(Evidence::height)
            .collect()
    }
}

impl GossipPeer for ScriptedPeer {
    fn id(&self) -> String {
        "scripted".into()
    }
    fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }
    fn consensus_height(&self) -> Option<i64> {
        *self.height.lock().unwrap()
    }
    fn send(&self, msg: Vec<u8>) -> bool {
        self.sends.fetch_add(1, Ordering::SeqCst);
        if !self.accept.load(Ordering::SeqCst) {
            return false;
        }
        let list = pb::EvidenceList::decode(msg.as_slice()).unwrap();
        self.sent
            .lock()
            .unwrap()
            .extend(crate::reactor::evidence_list_from_proto(&list).unwrap());
        true
    }
}

/// A send the peer does not accept is retried after 100 ms, not before,
/// and the cursor does not skip the evidence. New evidence is sent as
/// soon as it is added; a stopped or removed peer gets nothing more.
#[test]
fn gossip_retries_failed_sends_and_stops_for_gone_peers() {
    use crate::reactor::{BROADCAST_EVIDENCE_INTERVAL, PEER_RETRY_MESSAGE_INTERVAL};
    let e = env(10);
    let p = pool(&e);
    let r = Reactor::new(p.clone());
    let peer = ScriptedPeer::at(10);
    r.add_gossip_peer(peer.clone());
    p.add_evidence(dve(5)).unwrap();
    let start = std::time::Instant::now();

    peer.accept.store(false, Ordering::SeqCst);
    r.gossip_step(start);
    assert_eq!(peer.sends.load(Ordering::SeqCst), 1);
    // Before the retry interval: no second attempt.
    r.gossip_step(start + PEER_RETRY_MESSAGE_INTERVAL / 2);
    assert_eq!(peer.sends.load(Ordering::SeqCst), 1);
    peer.accept.store(true, Ordering::SeqCst);
    let retry = start + PEER_RETRY_MESSAGE_INTERVAL;
    r.gossip_step(retry);
    assert_eq!(peer.sent_heights(), [5]);
    // Sent once: no repeat until the 10 s rescan.
    r.gossip_step(retry + PEER_RETRY_MESSAGE_INTERVAL);
    assert_eq!(peer.sent_heights(), [5]);

    // New evidence goes out at once, without waiting for the rescan.
    p.add_evidence(dve(7)).unwrap();
    r.gossip_step(retry + PEER_RETRY_MESSAGE_INTERVAL * 2);
    assert_eq!(peer.sent_heights(), [5, 7]);
    // Evidence at or above the peer's height waits until the peer is past it.
    p.add_evidence(dve(10)).unwrap();
    r.gossip_step(retry + PEER_RETRY_MESSAGE_INTERVAL * 3);
    assert_eq!(peer.sent_heights(), [5, 7]);

    // The rescan starts again from the front.
    *peer.height.lock().unwrap() = Some(11);
    let rescan = retry + BROADCAST_EVIDENCE_INTERVAL * 2;
    r.gossip_step(rescan);
    r.gossip_step(rescan);
    assert_eq!(peer.sent_heights(), [5, 7, 5, 7, 10]);

    // A stopped peer is dropped; a removed peer is not served either.
    let sends = peer.sends.load(Ordering::SeqCst);
    peer.running.store(false, Ordering::SeqCst);
    r.gossip_step(rescan + BROADCAST_EVIDENCE_INTERVAL * 2);
    peer.running.store(true, Ordering::SeqCst);
    r.gossip_step(rescan + BROADCAST_EVIDENCE_INTERVAL * 4);
    assert_eq!(peer.sends.load(Ordering::SeqCst), sends);
    r.add_gossip_peer(peer.clone());
    r.remove_gossip_peer("scripted");
    r.gossip_step(rescan + BROADCAST_EVIDENCE_INTERVAL * 6);
    assert_eq!(peer.sends.load(Ordering::SeqCst), sends);
}

/// One bad evidence in a list from a peer is an error for the whole
/// message (the peer is disconnected). Evidence that fails the stateless
/// checks stops the message before anything is added.
#[test]
fn reactor_refuses_lists_with_bad_evidence() {
    let e = env(10);
    let p = pool(&e);
    let r = Reactor::new(p.clone());
    let good = dve(5);
    let mut wrong_power = duplicate_vote(dve(6));
    wrong_power.total_voting_power = 1;
    let list = crate::reactor::evidence_list_to_proto(&[
        good.clone(),
        Evidence::DuplicateVote(wrong_power),
        dve(7),
    ])
    .unwrap();
    let error = r.receive_bytes("peer", &list.encode_to_vec()).unwrap_err();
    assert!(
        error.starts_with(
            "Invalid evidence: total voting power from the evidence and our validator set"
        ),
        "{error}"
    );
    // Evidence before the bad one was verified and kept; nothing after it.
    assert!(p.is_pending(&good));
    assert!(!p.is_pending(&dve(7)));
    assert_eq!(p.size(), 1);

    // Stateless validation: a duplicate vote without its second vote.
    let p = pool(&env(10));
    let r = Reactor::new(p.clone());
    let mut list = crate::reactor::evidence_list_to_proto(&[dve(5), dve(6)]).unwrap();
    let Some(pb::evidence::Sum::DuplicateVoteEvidence(second)) = list.evidence[1].sum.as_mut()
    else {
        panic!("not duplicate vote evidence")
    };
    second.vote_b = None;
    let error = r.receive_bytes("peer", &list.encode_to_vec()).unwrap_err();
    assert!(!error.is_empty());
    assert_eq!(p.size(), 0);
    assert!(!p.is_pending(&dve(5)));
    // Votes in the wrong order (Go sorts them by block ID).
    let mut swapped = duplicate_vote(dve(5));
    std::mem::swap(&mut swapped.vote_a, &mut swapped.vote_b);
    let list = pb::EvidenceList {
        evidence: vec![pb::Evidence {
            sum: Some(pb::evidence::Sum::DuplicateVoteEvidence(swapped.to_proto())),
        }],
    };
    assert!(r.receive_bytes("peer", &list.encode_to_vec()).is_err());
    assert_eq!(p.size(), 0);
    // An empty list is fine and adds nothing.
    r.receive_bytes("peer", &[]).unwrap();
    assert_eq!(p.size(), 0);
}
