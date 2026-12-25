//! Ports of `blocksync/pool_test.go` on a simulated clock.

use std::sync::Arc;
use std::sync::mpsc::{Receiver, sync_channel};

use super::*;

fn block(h: i64) -> Block {
    let mut b = Block::default();
    b.header.height = h;
    b
}

struct Harness {
    pool: BlockPool,
    reqs: Receiver<BlockRequest>,
    errs: Receiver<PeerError>,
    now: Instant,
}

impl Harness {
    fn new(start: i64) -> Self {
        let (rt, reqs) = sync_channel(QUEUED_REQUESTS_MAX);
        let (et, errs) = sync_channel(QUEUED_ERRORS_MAX);
        let now = Instant::now();
        let pool = BlockPool::new(start, rt, et, now);
        pool.start(now);
        Self {
            pool,
            reqs,
            errs,
            now,
        }
    }

    fn advance(&mut self, d: Duration) {
        self.now += d;
        self.pool.tick(self.now);
    }

    fn requests(&self) -> Vec<BlockRequest> {
        self.reqs.try_iter().collect()
    }

    fn errors(&self) -> Vec<PeerError> {
        self.errs.try_iter().collect()
    }
}

#[test]
fn block_pool_basic() {
    // TestBlockPoolBasic: 10 honest peers serve every request; the pool
    // advances from 42 past 300.
    let start = 42;
    let mut h = Harness::new(start);
    let peers: Vec<(String, i64, i64)> = (0..10)
        .map(|i| (format!("peer{i}"), start, 900 + i64::from(i) * 10))
        .collect();
    for (id, base, height) in &peers {
        h.pool.set_peer_range(id, *base, *height, h.now);
    }
    let mut asked = HashSet::new();
    for _ in 0..20_000 {
        h.advance(REQUEST_INTERVAL);
        for r in h.requests() {
            assert!(
                asked.insert(r.height),
                "height {} requested twice",
                r.height
            );
            let (_, base, height) = peers.iter().find(|p| p.0 == r.peer_id).unwrap();
            assert!(r.height >= *base);
            assert!(r.height <= *height);
            h.pool
                .add_block(&r.peer_id, block(r.height), None, 1000, h.now)
                .unwrap();
        }
        assert!(h.errors().is_empty());
        if h.pool.has_two_blocks() {
            let (first, second, _) = h.pool.peek_two_blocks();
            assert_eq!(first.unwrap().header.height, h.pool.height());
            assert_eq!(second.unwrap().header.height, h.pool.height() + 1);
            h.pool.pop_request();
        }
        if h.pool.height() > 300 {
            break;
        }
    }
    assert!(h.pool.height() > 300, "stuck at {}", h.pool.height());
    // at most 40 requesters are outstanding
    let (_, _, n) = h.pool.get_status();
    assert!(n <= DEFAULT_MAX_REQUESTERS);
}

#[test]
fn no_requests_before_peer_conn_wait() {
    let mut h = Harness::new(1);
    h.pool.set_peer_range("a", 1, 100, h.now);
    h.advance(Duration::from_secs(2));
    assert!(h.requests().is_empty());
    h.advance(Duration::from_secs(1));
    assert_eq!(h.requests().len(), 1);
}

#[test]
fn block_pool_timeout() {
    // TestBlockPoolTimeout: peers never answer -> every one of them times
    // out (peerTimeout) and is reported.
    let start = 42;
    let mut h = Harness::new(start);
    for i in 0..10 {
        h.pool
            .set_peer_range(&format!("p{i}"), start, 1000 + i, h.now);
    }
    let mut timed_out = HashSet::new();
    for _ in 0..200 {
        h.advance(Duration::from_secs(1));
        let _ = h.requests();
        for e in h.errors() {
            // Go's test also treats every error as a timeout: either no
            // block within peerTimeout or a receive rate below minimum.
            assert!(
                e.err == "peer did not send us anything"
                    || e.err == "peer is not sending us data fast enough",
                "{}",
                e.err
            );
            timed_out.insert(e.peer_id);
        }
        if timed_out.len() == 10 {
            break;
        }
    }
    assert_eq!(timed_out.len(), 10);
}

#[test]
fn retry_moves_request_to_another_peer() {
    // a requester whose peer does not answer within the retry timeout asks
    // a different peer (ignoring the previous one)
    let mut h = Harness::new(1);
    h.pool.set_peer_range("a", 1, 1, h.now);
    h.pool.set_peer_range("b", 1, 1, h.now);
    h.advance(PEER_CONN_WAIT);
    let first = h.requests();
    assert_eq!(first.len(), 1);
    h.advance(Duration::from_secs(29));
    assert!(h.requests().is_empty());
    h.advance(Duration::from_secs(1));
    let second = h.requests();
    assert_eq!(second.len(), 1);
    assert_ne!(second[0].peer_id, first[0].peer_id);
    // the block from the first peer is still accepted (it was asked)
    h.pool
        .add_block(&first[0].peer_id, block(1), None, 10, h.now)
        .unwrap();
    // The slower peer still owns one slot until it sends its reply.
    h.pool.pop_request();
    let slow = &second[0].peer_id;
    assert_eq!(h.pool.lock().peers[slow].pending.len(), 1);
    assert!(h.pool.add_block(slow, block(1), None, 10, h.now).is_err());
    assert!(h.pool.lock().peers[slow].pending.is_empty());
    assert!(h.pool.lock().peers[slow].timeout_at.is_none());
}

#[test]
fn no_block_response_redoes_request() {
    let mut h = Harness::new(1);
    h.pool.set_peer_range("a", 1, 5, h.now);
    h.pool.set_peer_range("b", 1, 5, h.now);
    h.advance(PEER_CONN_WAIT);
    let r = h.requests().remove(0);
    assert_eq!(r.height, 1);
    h.pool.redo_request_from(1, &r.peer_id);
    h.advance(REQUEST_INTERVAL);
    let again: Vec<_> = h.requests().into_iter().filter(|x| x.height == 1).collect();
    assert_eq!(again.len(), 1);
    assert_ne!(again[0].peer_id, r.peer_id);
}

/// A dropped response can be retried with the only serving peer, without
/// charging the same request or its eventual response twice.
#[test]
fn retry_with_one_serving_peer() {
    let mut h = Harness::new(1);
    h.pool.set_peer_range("archive", 1, 1, h.now);
    h.pool.set_peer_range("pruned", 2, 2, h.now);
    h.advance(PEER_CONN_WAIT);
    let request = h.requests();
    assert_eq!(request.len(), 1);
    assert_eq!(request[0].peer_id, "archive");
    let deadline = h.pool.lock().peers["archive"].timeout_at;
    let (_, retry) = h.pool.params();
    h.advance(retry);
    assert_eq!(h.requests(), request);
    assert_eq!(h.pool.lock().peers["archive"].timeout_at, deadline);
    assert_eq!(h.pool.lock().peers["archive"].pending.len(), 1);
    for accepted in [true, false] {
        let got = h
            .pool
            .add_block("archive", block(1), None, 10, h.now)
            .unwrap();
        assert_eq!(got, accepted);
        assert!(h.pool.lock().peers["archive"].pending.is_empty());
        assert_eq!(h.pool.get_status().1, 0);
    }
    h.advance(retry);
    assert!(h.requests().is_empty());
}

/// A late retransmission cannot complete a different height after the
/// original requester has been popped.
#[test]
fn late_retry_preserves_the_next_height_and_its_deadline() {
    let mut h = Harness::new(1);
    h.pool.set_peer_range("archive", 1, 2, h.now);
    h.advance(PEER_CONN_WAIT);
    assert_eq!(h.requests()[0].height, 1);
    let (_, retry) = h.pool.params();
    h.advance(retry);
    let requests = h.requests();
    assert_eq!(requests.len(), 2);
    assert_eq!(requests[0].height, 1);
    assert_eq!(requests[1].height, 2);
    assert_eq!(
        h.pool.add_block("archive", block(1), None, 10, h.now),
        Ok(true)
    );
    h.pool.pop_request();
    let deadline = h.now + PEER_TIMEOUT;
    h.advance(REQUEST_INTERVAL);
    let duplicate = h.pool.add_block("archive", block(1), None, 10, h.now);
    assert!(duplicate.unwrap_err().contains("already committed"));
    let g = h.pool.lock();
    let peer = &g.peers["archive"];
    assert_eq!(peer.pending, HashSet::from([2]));
    assert_eq!(peer.timeout_at, Some(deadline));
    assert_eq!(g.num_pending, 1);
}

/// Rotating back to the original peer shares its existing request. Each
/// peer completes once and only the winning reply fills the pool slot.
#[test]
fn rotating_retries_charge_each_peer_once() {
    let mut h = Harness::new(1);
    h.pool.set_peer_range("a", 1, 1, h.now);
    h.pool.set_peer_range("b", 1, 1, h.now);
    h.advance(PEER_CONN_WAIT);
    let first = h.requests();
    let (_, retry) = h.pool.params();
    h.advance(retry);
    let second = h.requests();
    assert_ne!(first[0].peer_id, second[0].peer_id);
    h.advance(retry);
    assert_eq!(h.requests(), first);
    let a = &first[0].peer_id;
    let b = &second[0].peer_id;
    assert_eq!(h.pool.lock().peers[a].pending.len(), 1);
    for (peer, accepted) in [(a, true), (a, false), (b, false), (b, false)] {
        assert_eq!(
            h.pool.add_block(peer, block(1), None, 10, h.now),
            Ok(accepted)
        );
        let g = h.pool.lock();
        assert!(g.peers[peer].pending.is_empty());
        assert!(g.peers[peer].timeout_at.is_none());
        assert_eq!(g.num_pending, 0);
    }
}

#[test]
fn unrequested_block_reports_peer() {
    // TestAddBlockDoesNotDeadlockOnSendError: a block from a peer that was
    // not asked is an error that disconnects the peer.
    let mut h = Harness::new(1);
    h.pool.set_peer_range("a", 1, 5, h.now);
    h.advance(PEER_CONN_WAIT);
    let _ = h.requests();
    let e = h
        .pool
        .add_block(
            "b",
            block(1),
            Some(ExtendedCommit {
                height: 1,
                ..Default::default()
            }),
            123,
            h.now,
        )
        .unwrap_err();
    assert!(e.contains("not b"), "{e}");
    assert_eq!(h.errors().len(), 1);
    assert_eq!(h.pool.height(), 1);
    // height mismatch between block and extended commit
    let e = h
        .pool
        .add_block(
            "a",
            block(1),
            Some(ExtendedCommit {
                height: 2,
                ..Default::default()
            }),
            1,
            h.now,
        )
        .unwrap_err();
    assert_eq!(e, "block height 1 != extCommit height 2");
    // a block far ahead of the pool
    let e = h
        .pool
        .add_block("a", block(99), None, 1, h.now)
        .unwrap_err();
    assert!(e.starts_with("peer sent us block #99 we didn't expect"));
}

#[test]
fn remove_peer() {
    // TestBlockPoolRemovePeer
    let h = Harness::new(1);
    for i in 1..=10 {
        h.pool.set_peer_range(&i.to_string(), 0, i, h.now);
    }
    assert_eq!(h.pool.max_peer_height(), 10);
    h.pool.remove_peer("Superman");
    h.pool.remove_peer("10");
    assert_eq!(h.pool.max_peer_height(), 9);
    for i in 1..=10 {
        h.pool.remove_peer(&i.to_string());
    }
    assert_eq!(h.pool.max_peer_height(), 0);
}

#[test]
fn malicious_node_lowering_height_is_banned() {
    // TestBlockPoolMaliciousNode (the reporting part): a peer that reports a
    // lower height than before is removed and banned.
    let h = Harness::new(1);
    h.pool.set_peer_range("m", 1, 100, h.now);
    h.pool.set_peer_range("m", 1, 50, h.now);
    assert!(h.pool.is_peer_banned("m", h.now));
    assert_eq!(h.pool.max_peer_height(), 0);
    // banned peers are ignored for 60 s
    h.pool.set_peer_range("m", 1, 200, h.now);
    assert_eq!(h.pool.num_peers(), 0);
    let later = h.now + BAN_DURATION;
    assert!(!h.pool.is_peer_banned("m", later));
    h.pool.set_peer_range("m", 1, 200, later);
    assert_eq!(h.pool.max_peer_height(), 200);
}

#[test]
fn bad_block_bans_sender_and_redoes() {
    // RemovePeerAndRedoAllPeerRequests
    let mut h = Harness::new(1);
    h.pool.set_peer_range("a", 1, 3, h.now);
    h.pool.set_peer_range("b", 1, 3, h.now);
    h.advance(PEER_CONN_WAIT);
    for _ in 0..5 {
        h.advance(REQUEST_INTERVAL);
    }
    let reqs = h.requests();
    let r1 = reqs.iter().find(|r| r.height == 1).unwrap().clone();
    h.pool
        .add_block(&r1.peer_id, block(1), None, 10, h.now)
        .unwrap();
    let bad = h.pool.remove_peer_and_redo_all_peer_requests(1, h.now);
    assert_eq!(bad, r1.peer_id);
    assert!(h.pool.is_peer_banned(&bad, h.now));
    h.advance(REQUEST_INTERVAL);
    let again: Vec<_> = h.requests().into_iter().filter(|r| r.height == 1).collect();
    assert_eq!(again.len(), 1);
    assert_ne!(again[0].peer_id, bad);
    // a late block from the banned peer is ignored silently
    assert!(h.pool.add_block(&bad, block(1), None, 1, h.now).is_ok());
}

#[test]
fn unreachable_base() {
    // TestBlockPoolMaliciousNodeUnreachableBase
    let honest = 20;
    let h = Harness::new(honest);
    h.pool.set_peer_range("honest1", 1, honest, h.now);
    h.pool.set_peer_range("honest2", 1, honest, h.now);
    h.pool
        .set_peer_range("poison", 1 << 60, (1 << 60) + 100, h.now);
    assert_eq!(h.pool.max_peer_height(), honest);
    assert!(h.pool.is_caught_up(h.now));
    h.pool.remove_peer("poison");
    assert_eq!(h.pool.max_peer_height(), honest);
    assert!(h.pool.is_caught_up(h.now));
}

#[test]
fn recalculate_params() {
    // TestRecalculateParams
    const MIB: usize = 1024 * 1024;
    let cases = [
        (1024, 5, 10),
        (MIB, 7, 10),
        (2 * MIB, 10, 10),
        (4 * MIB, 15, 9),
        (8 * MIB, 26, 7),
        (12 * MIB, 37, 6),
        (16 * MIB, 48, 4),
        (20 * MIB, 60, 2),
        (32 * MIB, 60, 2),
    ];
    for (size, secs, limit) in cases {
        let (rt, _r) = sync_channel(1);
        let (et, _e) = sync_channel(1);
        let pool = BlockPool::new(1, rt, et, Instant::now());
        {
            let mut g = pool.lock();
            g.last_received_blocks = BlockStats::new(1);
        }
        pool.record_block_size(size);
        assert_eq!(
            pool.params(),
            (limit, Duration::from_secs(secs)),
            "size {size}"
        );
    }
    let (rt, _r) = sync_channel(1);
    let (et, _e) = sync_channel(1);
    let pool = BlockPool::new(1, rt, et, Instant::now());
    assert_eq!(pool.params(), (5, Duration::from_secs(30)));
}

#[test]
fn bans_peer_with_base_greater_than_height() {
    let h = Harness::new(1);
    h.pool.set_peer_range("bad", 500, 100, h.now);
    assert!(h.pool.is_peer_banned("bad", h.now));
    assert_eq!(h.pool.max_peer_height(), 0);
}

#[test]
fn max_peer_height_refreshes_on_pop_request() {
    let h = Harness::new(10);
    h.pool.set_peer_range("A", 1, 20, h.now);
    h.pool.set_peer_range("B", 15, 100, h.now);
    assert_eq!(h.pool.max_peer_height(), 20);
    for height in 10..15 {
        h.pool.lock().requesters.insert(height, Requester::new());
        h.pool.pop_request();
    }
    assert_eq!(h.pool.max_peer_height(), 100);
}

#[test]
fn is_caught_up_all_peers_pruned_ahead() {
    let h = Harness::new(100);
    h.pool.set_peer_range("pruned1", 150, 300, h.now);
    h.pool.set_peer_range("pruned2", 110, 250, h.now);
    assert_eq!(h.pool.max_peer_height(), 0);
    assert!(!h.pool.is_caught_up(h.now + Duration::from_secs(10)));
}

#[test]
fn is_caught_up_fresh_network() {
    let h = Harness::new(1000);
    h.pool.set_peer_range("peer1", 0, 0, h.now);
    h.pool.set_peer_range("peer2", 0, 0, h.now);
    assert_eq!(h.pool.max_peer_height(), 0);
    assert!(h.pool.is_caught_up(h.now));
    // no peers: never caught up
    let h = Harness::new(1);
    assert!(!h.pool.is_caught_up(h.now + Duration::from_secs(10)));
}

#[test]
fn slow_peer_is_dropped() {
    // removeTimedoutPeers: with 40 requesters out, a peer delivering below
    // minRecvRate is reported and removed.
    let mut h = Harness::new(1);
    h.pool.set_peer_range("slow", 1, 10_000, h.now);
    h.advance(PEER_CONN_WAIT);
    for _ in 0..100 {
        h.advance(REQUEST_INTERVAL);
    }
    let reqs = h.requests();
    assert!(reqs.len() >= 5, "{}", reqs.len());
    // deliver tiny blocks slowly (still pending requests left)
    for r in reqs.iter().take(3) {
        h.advance(Duration::from_secs(2));
        h.pool
            .add_block("slow", block(r.height), None, 100, h.now)
            .unwrap();
    }
    let mut dropped = false;
    for _ in 0..12_000 {
        h.advance(Duration::from_millis(10));
        if h.errors()
            .iter()
            .any(|e| e.err == "peer is not sending us data fast enough")
        {
            dropped = true;
            break;
        }
    }
    assert!(dropped);
    assert_eq!(h.pool.num_peers(), 0);
}

#[test]
fn interpolate_clamps() {
    assert_eq!(interpolate(false, 0, 10, 20, 1, 5), 1);
    assert_eq!(interpolate(false, 100, 10, 20, 1, 5), 5);
    assert_eq!(interpolate(true, 0, 10, 20, 1, 5), 5);
}

#[test]
fn peer_coverage_counts_serving_peers_and_lists_pruned_ones() {
    // The pool is at 1000. An archive peer and a peer whose base is just
    // at the pool height can serve it; peers pruned past it cannot; a peer
    // that is behind us is neither.
    let h = Harness::new(1000);
    h.pool.set_peer_range("archive", 1, 9000, h.now);
    h.pool.set_peer_range("edge", 1000, 9000, h.now);
    h.pool.set_peer_range("pruned-b", 8000, 9000, h.now);
    h.pool.set_peer_range("pruned-a", 1001, 9000, h.now);
    h.pool.set_peer_range("behind", 1, 500, h.now);

    let c = h.pool.peer_coverage();
    assert_eq!(c.serving, 2);
    assert_eq!(
        c.pruned,
        vec![
            PeerRange {
                id: "pruned-a".into(),
                base: 1001,
                height: 9000
            },
            PeerRange {
                id: "pruned-b".into(),
                base: 8000,
                height: 9000
            },
        ]
    );

    // Once the pool passes a peer's base the peer serves.
    h.pool.set_height(1001);
    let c = h.pool.peer_coverage();
    assert_eq!(c.serving, 3);
    assert_eq!(c.pruned.len(), 1);
}

/// Ticks until the pool asked for every height up to `upto`, answering
/// each request with a block from the asked peer.
fn serve_blocks(h: &mut Harness, upto: i64) {
    h.advance(PEER_CONN_WAIT);
    let mut served = HashSet::new();
    for _ in 0..1_000 {
        h.advance(REQUEST_INTERVAL);
        for r in h.requests() {
            if r.height <= upto {
                h.pool
                    .add_block(&r.peer_id, block(r.height), None, 1000, h.now)
                    .unwrap();
                served.insert(r.height);
            }
        }
        if (h.pool.height()..=upto).all(|x| served.contains(&x)) {
            return;
        }
    }
    panic!("heights up to {upto} were not requested");
}

#[test]
fn peek_shared_hands_out_the_stored_blocks_without_copying() {
    let mut h = Harness::new(1);
    h.pool.set_peer_range("a", 1, 10, h.now);
    serve_blocks(&mut h, 3);
    let w = h.pool.peek_shared();
    let (first, second, third) = (w.first.unwrap(), w.second.unwrap(), w.third.unwrap());
    assert_eq!(
        (
            first.header.height,
            second.header.height,
            third.header.height
        ),
        (1, 2, 3)
    );
    assert!(w.ext_commit.is_none());
    // the same allocation every time: nothing is copied
    let again = h.pool.peek_shared();
    assert!(Arc::ptr_eq(&first, &again.first.unwrap()));
    assert!(Arc::ptr_eq(&second, &again.second.unwrap()));
    assert!(Arc::ptr_eq(&third, &again.third.unwrap()));
    // `PeekTwoBlocks` still returns the same blocks
    let (f, s, _) = h.pool.peek_two_blocks();
    assert_eq!(
        (f.unwrap(), s.unwrap()),
        ((*first).clone(), (*second).clone())
    );
}

#[test]
fn a_redone_block_is_a_different_shared_block() {
    // The identity of a peeked block is what cached verification results
    // are bound to: a block that was dropped and received again (even with
    // the same bytes) must not be mistaken for the one verified before.
    let mut h = Harness::new(1);
    h.pool.set_peer_range("a", 1, 10, h.now);
    serve_blocks(&mut h, 3);
    let before = h.pool.peek_shared();
    h.pool.set_peer_range("b", 1, 10, h.now);
    h.pool.remove_peer("a");
    h.advance(REQUEST_INTERVAL);
    assert!(h.pool.peek_shared().second.is_none());
    for _ in 0..100 {
        h.advance(REQUEST_INTERVAL);
        for r in h.requests() {
            assert_eq!(r.peer_id, "b");
            if r.height <= 3 {
                h.pool
                    .add_block("b", block(r.height), None, 1000, h.now)
                    .unwrap();
            }
        }
    }
    let after = h.pool.peek_shared();
    let (old, new) = (before.second.unwrap(), after.second.unwrap());
    assert_eq!(*old, *new);
    assert!(!Arc::ptr_eq(&old, &new));
}

#[test]
fn peek_shared_copies_the_extended_commit_only_with_both_blocks() {
    // The executor peeks on every retry while it waits for the successor;
    // an extended commit can be most of a block response, so it must not
    // be copied until the pair it belongs to can be processed.
    let mut h = Harness::new(1);
    h.pool.set_peer_range("a", 1, 10, h.now);
    h.advance(PEER_CONN_WAIT);
    let ext = |height| ExtendedCommit {
        height,
        ..ExtendedCommit::default()
    };
    let mut second_from = None;
    for _ in 0..100 {
        h.advance(REQUEST_INTERVAL);
        for r in h.requests() {
            match r.height {
                1 => assert_eq!(
                    h.pool
                        .add_block(&r.peer_id, block(1), Some(ext(1)), 1000, h.now),
                    Ok(true)
                ),
                2 => second_from = Some(r.peer_id),
                _ => {}
            }
        }
    }
    let alone = h.pool.peek_shared();
    assert!(alone.first.is_some());
    assert!(alone.second.is_none());
    assert!(alone.ext_commit.is_none());

    let peer = second_from.expect("height 2 requested");
    h.pool
        .add_block(&peer, block(2), None, 1000, h.now)
        .unwrap();
    assert_eq!(h.pool.peek_shared().ext_commit, Some(ext(1)));
}

#[test]
fn add_block_reports_whether_the_block_was_stored() {
    let mut h = Harness::new(1);
    h.pool.set_peer_range("a", 1, 10, h.now);
    h.advance(PEER_CONN_WAIT);
    h.advance(REQUEST_INTERVAL);
    let r = h.requests().into_iter().find(|r| r.height == 1).unwrap();
    assert_eq!(
        h.pool.add_block(&r.peer_id, block(1), None, 1000, h.now),
        Ok(true)
    );
    // The same peer answers again: accepted, but nothing new is stored.
    assert_eq!(
        h.pool.add_block(&r.peer_id, block(1), None, 1000, h.now),
        Ok(false)
    );
}

/// A simulated peer that sends its requested blocks one after another at
/// `rate` bytes/s, after a one-way `latency`.
struct SimPeer {
    id: &'static str,
    rate: f64,
    latency: Duration,
    /// Requested heights in arrival order.
    queue: std::collections::VecDeque<i64>,
    /// When the block at the head of the queue has been sent.
    busy_until: Option<Instant>,
    served: u64,
}

/// Syncs `blocks` blocks of `size` bytes from `peers` with an executor
/// that takes `exec` per block; returns the simulated time taken and the
/// blocks each peer served.
fn simulate_sync(
    peers: &mut [SimPeer],
    blocks: i64,
    size: usize,
    exec: Duration,
) -> (Duration, Vec<(&'static str, u64)>) {
    let start = 1;
    let mut h = Harness::new(start);
    for p in peers.iter() {
        h.pool.set_peer_range(p.id, 1, 1_000_000, h.now);
    }
    let t0 = h.now;
    let mut exec_until = h.now;
    #[expect(
        clippy::cast_precision_loss,
        reason = "test code: simulated block sizes are small enough for f64"
    )]
    let send_time = |p: &SimPeer| Duration::from_secs_f64(size as f64 / p.rate);
    while h.pool.height() < start + blocks {
        h.advance(REQUEST_INTERVAL);
        for r in h.requests() {
            let p = peers.iter_mut().find(|p| p.id == r.peer_id).unwrap();
            p.queue.push_back(r.height);
        }
        for p in peers.iter_mut() {
            loop {
                let Some(&height) = p.queue.front() else {
                    p.busy_until = None;
                    break;
                };
                let first = h.now + p.latency + send_time(p);
                let done = *p.busy_until.get_or_insert(first);
                if done > h.now {
                    break;
                }
                p.queue.pop_front();
                p.served += 1;
                p.busy_until = Some(done + send_time(p));
                let _ = h.pool.add_block(p.id, block(height), None, size, h.now);
            }
        }
        if h.now >= exec_until && h.pool.has_two_blocks() {
            h.pool.pop_request();
            exec_until = h.now + exec;
        }
    }
    (h.now - t0, peers.iter().map(|p| (p.id, p.served)).collect())
}

fn sim_peer(id: &'static str, mib_per_s: f64, latency_ms: u64) -> SimPeer {
    SimPeer {
        id,
        rate: mib_per_s * 1_048_576.0,
        latency: Duration::from_millis(latency_ms),
        queue: std::collections::VecDeque::new(),
        busy_until: None,
        served: 0,
    }
}

#[test]
fn a_fast_peer_serves_most_blocks_beside_slow_ones() {
    // One in-zone archive (200 MiB/s, 0.5 ms away) and three remote
    // archives (12 MiB/s, 50 ms away), 4 MiB blocks, 25 ms of execution
    // per block: the fast peer alone could keep the executor busy.
    let mut peers = [
        sim_peer("slow1", 12.0, 50),
        sim_peer("slow2", 12.0, 50),
        sim_peer("slow3", 12.0, 50),
        sim_peer("fast", 200.0, 0),
    ];
    let (took, served) = simulate_sync(&mut peers, 2000, 4 << 20, Duration::from_millis(25));
    let fast = served.iter().find(|s| s.0 == "fast").unwrap().1;
    let total: u64 = served.iter().map(|s| s.1).sum();
    assert!(
        fast * 10 >= total * 8,
        "the fast peer served {fast} of {total} blocks: {served:?}"
    );
    // Execution-bound: within 25% of 2000 x 25 ms.
    assert!(
        took < Duration::from_millis(2000 * 25 * 5 / 4),
        "took {took:?}"
    );
}

/// The request and error queues are bounded (docs/style.md, "Bound every
/// loop and queue"). The pool's ticker thread both fills and drains them,
/// so a full queue drops the item instead of blocking that thread: a
/// dropped request is sent again when its requester times out.
#[test]
fn full_queues_drop_instead_of_blocking() {
    let (rt, reqs) = std::sync::mpsc::sync_channel(1);
    let (et, errs) = std::sync::mpsc::sync_channel(1);
    let now = Instant::now();
    let pool = BlockPool::new(1, rt, et, now);
    pool.start(now);

    pool.send_request(1, "a".to_owned());
    pool.send_request(2, "a".to_owned());
    pool.send_error("first", "a".to_owned());
    pool.send_error("second", "a".to_owned());

    assert_eq!(reqs.try_iter().count(), 1);
    assert_eq!(errs.try_iter().count(), 1);
}

/// The queue limits are Go's (`maxTotalRequesters`, `maxPeerErrBuffer`)
/// and hold every request one tick can make.
#[test]
fn queue_limits_hold_one_tick() {
    const _: () = assert!(QUEUED_REQUESTS_MAX >= DEFAULT_MAX_REQUESTERS);
    const _: () = assert!(QUEUED_ERRORS_MAX > 0);
}
