//! celestia-core v0.43.2 `requestLimits` and `trimAndSendWants`
//! (`consensus/propagation/have_wants.go`): the budget for the parts a
//! node asks its peers for while a block arrives.
//!
//! A node can't tell which peers will really send the parts they
//! announce. So no peer is asked for more than a share of what the node
//! still needs, and the total leaves room for [`SILENT_PEERS_TOLERATED`]
//! peers that never answer. Without the budget a node asks every peer
//! for parts and gets far more than it needs.

use ctypes::BitArray;

/// `silentPeersTolerated`: how many peers can take requests and never
/// answer before the node has to wait for the retry.
pub const SILENT_PEERS_TOLERATED: usize = 2;

/// `requestLimits`: how many parts one peer can be asked for, and how
/// many in total. `missing` is the number of parts the node still needs,
/// `total_parts` the size of the block with parity.
///
/// Example with a 62 part block where 21 are still needed: one peer gets
/// at most 21 / 2 rounded up = 11 parts, and the total is at most
/// 21 + 2 * 11 = 43. If two peers take 11 each and send nothing, 21 are
/// left for the others.
#[must_use]
pub fn request_limits(missing: usize, total_parts: usize) -> (usize, usize) {
    // Big enough that SILENT_PEERS_TOLERATED honest peers cover the need.
    let wanted_slice = missing.div_ceil(SILENT_PEERS_TOLERATED);
    // Only half of the block is needed, the other half is spare. A part
    // asked of a silent peer can't be asked of anyone else, so the silent
    // peers together must not hold more than the spare half.
    let safe_slice = (total_parts / 2) / SILENT_PEERS_TOLERATED;
    // A tiny block gives 0 here, but someone must still be asked.
    let max_per_peer = wanted_slice.min(safe_slice).max(1);
    (
        max_per_peer,
        missing + SILENT_PEERS_TOLERATED * max_per_peer,
    )
}

/// What [`trim_wants`] leaves of a want.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Trimmed {
    /// The parts to ask the peer for now.
    pub send: BitArray,
    /// The parts not asked for only because the peer already has its full
    /// share: ask it for them once its parts arrive.
    pub ask_later: Vec<usize>,
}

/// `trimAndSendWants` without the sending: trims `wants` to the budget.
///
/// `have` is what the node holds, `missing` the parts it still needs
/// (`countRemainingParts`). `peer_requests` is the request bitmap of each
/// peer for this height and round, and `this_peer` the index of the peer
/// being asked in it, if it has one. Bitmaps of another size are skipped.
pub(crate) fn trim_wants(
    wants: &BitArray,
    have: &BitArray,
    total_parts: usize,
    missing: usize,
    peer_requests: &[&BitArray],
    this_peer: Option<usize>,
    req_limit: usize,
) -> Trimmed {
    let size = have.size();
    let mut send = BitArray::new(wants.size());
    let mut ask_later = Vec::new();
    if missing == 0 {
        return Trimmed { send, ask_later };
    }
    let (max_per_peer, budget) = request_limits(missing, total_parts);
    let same_size = |r: &&BitArray| r.size() == size;

    // `requestedParts`.
    let mut requested = BitArray::new(size);
    for r in peer_requests.iter().copied().filter(same_size) {
        requested = requested.or(r);
    }
    // `inFlightRequests`: parts asked for and still waited on, at most
    // `max_per_peer` per peer. A silent peer keeps the bigger share it got
    // earlier; counting all of it would use up the whole budget. A part
    // asked of two peers (small blocks) counts once.
    let mut counted = BitArray::new(size);
    let mut in_flight = 0;
    for r in peer_requests.iter().copied().filter(same_size) {
        let waiting_on = r.sub(have);
        in_flight += waiting_on.sub(&counted).count().min(max_per_peer);
        counted = counted.or(&waiting_on);
    }
    let mut budget = budget.saturating_sub(in_flight);
    // `outstandingRequests`: what this peer was asked for and not sent.
    let mut asked_from_peer = this_peer
        .and_then(|i| peer_requests.get(i))
        .filter(|r| r.size() == size)
        .map_or(0, |r| r.sub(have).count());

    for index in wants.true_indices() {
        // The part may have arrived meanwhile.
        if have.get(index) {
            continue;
        }
        if requested.get(index) {
            // Asking a second peer for the same part (small blocks) is
            // free, up to `ReqLimit` peers.
            let requesters = peer_requests
                .iter()
                .filter(|r| r.size() == size && r.get(index))
                .count();
            if requesters < req_limit {
                send.set(index, true);
            }
            continue;
        }
        // The peer has its full share for now.
        if asked_from_peer >= max_per_peer {
            ask_later.push(index);
            continue;
        }
        if budget == 0 {
            continue;
        }
        budget -= 1;
        asked_from_peer += 1;
        send.set(index, true);
    }
    Trimmed { send, ask_later }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bits(size: usize, set: impl IntoIterator<Item = usize>) -> BitArray {
        let mut b = BitArray::new(size);
        for i in set {
            b.set(i, true);
        }
        b
    }

    fn remaining(total: usize, have: usize) -> usize {
        usize::try_from(crate::count_remaining_parts(total, have)).unwrap()
    }

    /// `TestRequestLimits`.
    #[test]
    fn request_limits_match_go() {
        for (name, missing, total, max_per_peer, budget) in [
            ("most of the block rebuilt from the mempool", 3, 46, 2, 7),
            ("some parts held", 21, 62, 11, 43),
            ("no parts held, even count", 30, 60, 15, 60),
            // 31 / 2 rounded up is 16, but two silent peers would then hold
            // 32 parts and leave only 30 for the others.
            ("no parts held, odd count", 31, 62, 15, 61),
            ("one part block", 1, 2, 1, 3),
        ] {
            assert_eq!(
                request_limits(missing, total),
                (max_per_peer, budget),
                "{name}"
            );
        }
    }

    /// A block big enough that `ReqLimit` is 1, as in Go's
    /// `receiverWithCompactBlock`.
    const TOTAL: usize = 64;
    const ORIGINALS: usize = TOTAL / 2;

    /// Asks the peers in turn, as Go's goroutines take turns on
    /// `requestMtx`, and records what each one was asked for.
    fn ask(have: &BitArray, peers: &mut [BitArray], who: usize, wants: &BitArray) -> Trimmed {
        let missing = remaining(TOTAL, have.count());
        let views: Vec<&BitArray> = peers.iter().collect();
        let t = trim_wants(wants, have, TOTAL, missing, &views, Some(who), 1);
        peers[who] = peers[who].or(&t.send);
        t
    }

    /// `TestSendWantsWithinBudget`: peers share one budget, no part is
    /// asked twice, and no peer gets more than its share.
    #[test]
    fn peers_asked_together_share_one_budget() {
        let held = 10;
        let have = bits(TOTAL, 0..held);
        let missing = remaining(TOTAL, held);
        let (max_per_peer, budget) = request_limits(missing, TOTAL);
        let mut peers = vec![BitArray::new(TOTAL); 5];
        assert!(peers.len() * max_per_peer > budget);
        assert!(budget < TOTAL - held);
        for who in 0..peers.len() {
            ask(&have, &mut peers, who, &bits(TOTAL, 0..TOTAL));
        }
        let mut distinct = BitArray::new(TOTAL);
        for p in &peers {
            assert!(p.count() <= max_per_peer);
            assert!(p.sub(&have) == *p, "asked for a held part");
            distinct = distinct.or(p);
        }
        assert_eq!(distinct.count(), budget);
        assert_eq!(peers.iter().map(BitArray::count).sum::<usize>(), budget);
    }

    /// `TestSendWantsSkipsHeldParts`: parts that arrived after the wants
    /// were picked are not asked for and use no budget.
    #[test]
    fn parts_that_arrived_meanwhile_are_not_asked_for() {
        let held = 10;
        let wants = bits(TOTAL, 0..TOTAL);
        let have = bits(TOTAL, 0..held);
        let mut peers = vec![BitArray::new(TOTAL)];
        let t = ask(&have, &mut peers, 0, &wants);
        let missing = remaining(TOTAL, held);
        let (max_per_peer, _) = request_limits(missing, TOTAL);
        assert!((0..held).all(|i| !t.send.get(i)));
        assert_eq!(t.send.count(), max_per_peer);
        assert_eq!(t.ask_later.len(), TOTAL - held - max_per_peer);
        assert!(t.ask_later.iter().all(|&i| i >= held && !t.send.get(i)));
    }

    /// `TestSilentPeersLeaveEnoughBudget`: peers asked first that never
    /// send anything can't use up the budget; the others are still asked
    /// for every part the node needs.
    #[test]
    fn silent_peers_leave_enough_budget() {
        for held in [10, 0] {
            let have = bits(TOTAL, 0..held);
            let missing = remaining(TOTAL, held);
            let mut peers = vec![BitArray::new(TOTAL); 5];
            for who in 0..peers.len() {
                ask(&have, &mut peers, who, &bits(TOTAL, 0..TOTAL));
            }
            let honest: usize = peers[SILENT_PEERS_TOLERATED..]
                .iter()
                .map(BitArray::count)
                .sum();
            assert!(
                honest >= missing,
                "held {held}: honest asked {honest} of {missing}"
            );
        }
    }

    /// `TestHonestPeerServesTheRestAfterSilentPeers`: one honest peer
    /// still gives the node every part it needs, a share at a time, while
    /// two silent peers sit on their parity requests.
    #[test]
    fn an_honest_peer_serves_the_rest_after_silent_peers() {
        let held = 10;
        let mut have = bits(TOTAL, 0..held);
        let mut peers = vec![BitArray::new(TOTAL); 3];
        for who in 0..SILENT_PEERS_TOLERATED {
            ask(&have, &mut peers, who, &bits(TOTAL, ORIGINALS..TOTAL));
        }
        let honest = SILENT_PEERS_TOLERATED;
        for turn in 0..ORIGINALS {
            if have.count() >= ORIGINALS {
                break;
            }
            ask(&have, &mut peers, honest, &bits(TOTAL, 0..ORIGINALS));
            let waiting_on = peers[honest].sub(&have);
            assert!(!waiting_on.is_empty(), "nothing asked on turn {turn}");
            have = have.or(&waiting_on);
        }
        assert!(have.count() >= ORIGINALS);
    }

    /// A block too small for a share: one part is still asked for.
    #[test]
    fn a_one_part_block_is_still_asked_for() {
        let have = BitArray::new(2);
        let t = trim_wants(&bits(2, 0..2), &have, 2, 1, &[], None, 17);
        assert_eq!(t.send, bits(2, [0]));
        assert_eq!(t.ask_later, vec![1]);
    }

    /// Nothing is asked for once the node has what it needs.
    #[test]
    fn nothing_is_asked_for_when_nothing_is_missing() {
        let have = bits(TOTAL, 0..ORIGINALS);
        let t = trim_wants(&bits(TOTAL, 0..TOTAL), &have, TOTAL, 0, &[], None, 1);
        assert!(t.send.is_empty());
        assert!(t.ask_later.is_empty());
    }
}
