//! `consensus/propagation/peer_state.go`: per-peer haves, wants and
//! requests by height and round, outstanding request accounting and the
//! cache of compact blocks that could not be verified yet.

use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::Arc;
use std::time::{Duration, Instant};

use ctypes::{BLOCK_PART_SIZE_BYTES, BitArray};

use crate::PeerStateEditor;
use crate::types::CompactBlock;
use crate::uncovered_parts::uncovered_parts;

/// `MaxUnverifiedProposals`.
pub const MAX_UNVERIFIED_PROPOSALS: usize = 24;
/// Capacity of the received-haves queue (`receivedHaves`).
pub const RECEIVED_HAVES_CAPACITY: usize = 20_000;

/// `MaxPeerStateHeights`: caps the heights a [`PeerState`] tracks. A full
/// one keeps its lowest heights and refuses higher ones.
pub const MAX_PEER_STATE_HEIGHTS: usize = 16;
/// `MaxPeerStateRoundsPerHeight`: caps the rounds a [`PeerState`] tracks
/// per height. A full height evicts its lowest round to admit a new one.
pub const MAX_PEER_STATE_ROUNDS_PER_HEIGHT: usize = 32;
/// `MaxServesPerPart`: how many times one part of a cached proposal is
/// sent to one peer. Above one so that honest retries still work.
pub const MAX_SERVES_PER_PART: u8 = 3;

/// `request`: an announced part to maybe request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Request {
    /// Height.
    pub height: i64,
    /// Round.
    pub round: i32,
    /// Combined part index.
    pub index: u32,
}

/// `partState`.
#[derive(Debug, Clone)]
pub struct PartState {
    /// Parts the peer has.
    pub haves: BitArray,
    /// Parts the peer wants from us.
    pub wants: BitArray,
    /// Parts we requested from the peer.
    pub requests: BitArray,
    /// When requests were last added (`requestedAt`).
    pub requested_at: Option<Instant>,
    /// Every part we have asked this peer for (`everRequested`). Unlike
    /// `requests` it is never cleared, so a reply that arrives after its
    /// request expired still counts as requested.
    ever_requested: BitArray,
    /// The parts the peer may still send unrequested (`pushAllowance`):
    /// granted once, when the peer sends the compact block. At most
    /// [`crate::PUSHED_PARTS_MAX`].
    push_allowance: Vec<u32>,
    push_granted: bool,
}

impl PartState {
    fn new(size: usize) -> Self {
        Self {
            haves: BitArray::new(size),
            wants: BitArray::new(size),
            requests: BitArray::new(size),
            requested_at: None,
            ever_requested: BitArray::new(size),
            push_allowance: Vec::new(),
            push_granted: false,
        }
    }
}

/// `admitLowest`: whether `key` may be stored in `m`, which holds at most
/// `limit` keys. A full map keeps its lowest keys: the highest key is
/// evicted to make room for a lower one, and a key above all present ones
/// is refused.
fn admit_lowest<V>(m: &mut HashMap<i64, V>, key: i64, limit: usize) -> bool {
    if m.contains_key(&key) || m.len() < limit {
        return true;
    }
    let highest = m.keys().copied().fold(key, i64::max);
    if highest == key {
        return false;
    }
    m.remove(&highest);
    true
}

/// `admitEvictLowest`: makes room for `key` in `m`, which holds at most
/// `limit` keys, by evicting the lowest key when `m` is full and `key` is
/// not present.
///
/// Rounds are never refused: after a long stall the node must still
/// request parts for the current round, which is the highest, and for an
/// older round that delayed precommits commit. The highest round is never
/// the lowest of a full height, so it is never evicted.
fn admit_evict_lowest<V>(m: &mut HashMap<i32, V>, key: i32, limit: usize) {
    if m.contains_key(&key) || m.len() < limit {
        return;
    }
    if let Some(lowest) = m.keys().copied().min() {
        m.remove(&lowest);
    }
}

/// `servedParts`: how many times each part of one block was sent to one
/// peer.
#[derive(Debug, Clone)]
struct ServedParts {
    /// The part-set hash of the block the counts belong to.
    block_hash: Vec<u8>,
    /// `counts[i]` is how many times part `i` was sent to the peer.
    counts: Vec<u8>,
}

/// The served-part counts of one peer by height and round
/// (`PeerState.servedParts`). Entries are pruned on commit.
#[derive(Debug, Default)]
struct ServedByRound(HashMap<i64, HashMap<i32, ServedParts>>);

impl ServedByRound {
    /// `UnservedParts`.
    fn unserved(
        &mut self,
        height: i64,
        round: i32,
        block_hash: &[u8],
        wanted: &BitArray,
    ) -> BitArray {
        let rounds = self.0.entry(height).or_default();
        // `servedPartsForBlock`: new counts, all zero, when there are none
        // yet or the existing ones are for another block.
        let current = rounds
            .get(&round)
            .is_some_and(|s| s.block_hash == block_hash && s.counts.len() == wanted.size());
        if !current {
            rounds.insert(
                round,
                ServedParts {
                    block_hash: block_hash.to_vec(),
                    counts: vec![0; wanted.size()],
                },
            );
        }
        let mut unserved = wanted.clone();
        if let Some(served) = rounds.get(&round) {
            for index in wanted.true_indices() {
                if served.counts[index] >= MAX_SERVES_PER_PART {
                    unserved.set(index, false);
                }
            }
        }
        unserved
    }

    /// `RecordServedParts`.
    fn record(&mut self, height: i64, round: i32, block_hash: &[u8], indices: &[usize]) {
        let Some(served) = self.0.get_mut(&height).and_then(|h| h.get_mut(&round)) else {
            return;
        };
        if served.block_hash != block_hash {
            return;
        }
        for index in indices {
            // Stop counting at the limit so the counter can't overflow.
            if let Some(c) = served.counts.get_mut(*index)
                && *c < MAX_SERVES_PER_PART
            {
                *c += 1;
            }
        }
    }
}

/// `PeerState`.
pub struct PeerState {
    /// The peer.
    pub peer: Arc<p2p::Peer>,
    state: HashMap<i64, HashMap<i32, PartState>>,
    /// `concurrentReqs`.
    pub concurrent_reqs: i64,
    /// `receivedHaves`.
    pub received_haves: VecDeque<Request>,
    remaining_requests: HashMap<i64, HashMap<i32, i64>>,
    served_parts: ServedByRound,
    /// `consensusPeerState`.
    pub consensus_peer_state: Arc<dyn PeerStateEditor>,
    unverified_proposals: HashMap<i64, Arc<CompactBlock>>,
}

impl std::fmt::Debug for PeerState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PeerState")
            .field("peer", &self.peer.id())
            .field("concurrent_reqs", &self.concurrent_reqs)
            .finish_non_exhaustive()
    }
}

impl PeerState {
    /// `newPeerState`.
    #[must_use]
    pub fn new(peer: Arc<p2p::Peer>, editor: Arc<dyn PeerStateEditor>) -> Self {
        Self {
            peer,
            state: HashMap::new(),
            concurrent_reqs: 0,
            received_haves: VecDeque::new(),
            remaining_requests: HashMap::new(),
            served_parts: ServedByRound::default(),
            consensus_peer_state: editor,
            unverified_proposals: HashMap::new(),
        }
    }

    /// `Initialize`: the state of a height and round, created when it is
    /// not there. `None` when the cap on tracked heights refuses it.
    pub fn initialize(&mut self, height: i64, round: i32, size: usize) -> Option<&mut PartState> {
        if !admit_lowest(&mut self.state, height, MAX_PEER_STATE_HEIGHTS) {
            return None;
        }
        let rounds = self.state.entry(height).or_default();
        admit_evict_lowest(rounds, round, MAX_PEER_STATE_ROUNDS_PER_HEIGHT);
        Some(rounds.entry(round).or_insert_with(|| PartState::new(size)))
    }

    /// How many (height, round) entries are kept for the peer (tests /
    /// diagnostics).
    #[must_use]
    pub fn tracked_rounds(&self) -> usize {
        let mut keys: HashSet<(i64, i32)> = HashSet::new();
        for (h, rounds) in &self.state {
            keys.extend(rounds.keys().map(|r| (*h, *r)));
        }
        for (h, rounds) in &self.remaining_requests {
            keys.extend(rounds.keys().map(|r| (*h, *r)));
        }
        for (h, rounds) in &self.served_parts.0 {
            keys.extend(rounds.keys().map(|r| (*h, *r)));
        }
        keys.len()
    }

    /// `DecreaseRemainingRequests`.
    pub fn decrease_remaining_requests(&mut self, height: i64, round: i32, sub: i64) {
        let Some(h) = self.remaining_requests.get_mut(&height) else {
            return;
        };
        let r = h.entry(round).or_insert(0);
        if *r == 0 {
            return;
        }
        *r = (*r - sub).max(0);
    }

    /// `SetRemainingRequests`: `false`, storing nothing, when the cap on
    /// tracked heights refuses it.
    pub fn set_remaining_requests(&mut self, height: i64, round: i32, count: i64) -> bool {
        if !admit_lowest(&mut self.remaining_requests, height, MAX_PEER_STATE_HEIGHTS) {
            return false;
        }
        let rounds = self.remaining_requests.entry(height).or_default();
        admit_evict_lowest(rounds, round, MAX_PEER_STATE_ROUNDS_PER_HEIGHT);
        rounds.insert(round, count);
        true
    }

    /// `UnservedParts`: the wanted parts that were sent to the peer fewer
    /// than [`MAX_SERVES_PER_PART`] times. Counts for another block at this
    /// height and round are dropped.
    pub fn unserved_parts(
        &mut self,
        height: i64,
        round: i32,
        block_hash: &[u8],
        wanted: &BitArray,
    ) -> BitArray {
        self.served_parts
            .unserved(height, round, block_hash, wanted)
    }

    /// `RecordServedParts`: counts one send of each given part to the
    /// peer. Does nothing when another block is now tracked at this height
    /// and round.
    pub fn record_served_parts(
        &mut self,
        height: i64,
        round: i32,
        block_hash: &[u8],
        indices: &[usize],
    ) {
        self.served_parts.record(height, round, block_hash, indices);
    }

    /// `GetRemainingRequests`.
    #[must_use]
    pub fn remaining_requests(&self, height: i64, round: i32) -> i64 {
        self.remaining_requests
            .get(&height)
            .and_then(|h| h.get(&round))
            .copied()
            .unwrap_or(0)
    }

    /// `DecreaseConcurrentReqs`.
    pub fn decrease_concurrent_reqs(&mut self, sub: i64) {
        if self.concurrent_reqs == 0 {
            return;
        }
        self.concurrent_reqs = (self.concurrent_reqs - sub).max(0);
    }

    /// `AddHaves`.
    pub fn add_haves(&mut self, height: i64, round: i32, haves: &BitArray) {
        if let Some(s) = self.initialize(height, round, haves.size()) {
            s.haves.add(haves);
        }
    }

    /// `AddWants`.
    pub fn add_wants(&mut self, height: i64, round: i32, wants: &BitArray) {
        if let Some(s) = self.initialize(height, round, wants.size()) {
            s.wants.add(wants);
        }
    }

    /// `AddRequests`.
    pub fn add_requests(&mut self, height: i64, round: i32, requests: &BitArray) {
        if requests.is_nil() {
            tracing::error!("peer state requests is nil or empty");
            return;
        }
        if let Some(s) = self.initialize(height, round, requests.size()) {
            s.requests.add(requests);
            s.requested_at = Some(Instant::now());
            s.ever_requested.add(requests);
        }
    }

    /// `RequestParts`: sends the want `msg` on `channel` and records its
    /// parts as requested. A part that arrives without a recorded request
    /// is dropped, so nothing is sent (`false`) when the caps refuse the
    /// state. Go records first and undoes that when the send fails; here
    /// the caller's lock keeps the reply waiting until this returns.
    pub fn request_parts(
        &mut self,
        height: i64,
        round: i32,
        parts: &BitArray,
        channel: u8,
        msg: Vec<u8>,
    ) -> bool {
        if parts.is_nil() {
            tracing::error!("peer state requests is nil or empty");
            return false;
        }
        if self.initialize(height, round, parts.size()).is_none() {
            return false;
        }
        if !self.peer.try_send(channel, msg) {
            return false;
        }
        self.add_requests(height, round, parts);
        true
    }

    /// Test hook, see [`crate::Reactor::expect_part`].
    pub(crate) fn expect_part(&mut self, height: i64, round: i32, size: usize, index: u32) -> bool {
        let Some(s) = self.initialize(height, round, size) else {
            return false;
        };
        s.ever_requested.set(index as usize, true);
        true
    }

    /// `Requested`: whether the part was ever requested from the peer,
    /// also when that request has expired.
    #[must_use]
    pub fn requested(&self, height: i64, round: i32, index: u32) -> bool {
        self.part_state(height, round)
            .is_some_and(|s| s.ever_requested.get(index as usize))
    }

    /// `GrantPushAllowance`: lets the peer that sent `cb` push the parts no
    /// mempool can rebuild. Only the first grant counts, so sending the
    /// compact block again does not refill it.
    pub fn grant_push_allowance(&mut self, cb: &CompactBlock) {
        let total = cb.proposal.block_id.part_set_header.total;
        let (height, round) = (cb.proposal.height, cb.proposal.round);
        let Some(s) = self.initialize(height, round, total as usize * 2) else {
            return;
        };
        if s.push_granted {
            return;
        }
        s.push_granted = true;
        s.push_allowance = uncovered_parts(&cb.blobs, total, BLOCK_PART_SIZE_BYTES, cb.last_len)
            .unwrap_or_default();
    }

    /// `ConsumePushAllowance`: whether the peer may push this part
    /// unrequested. Each part can be pushed once.
    pub fn consume_push_allowance(&mut self, height: i64, round: i32, index: u32) -> bool {
        let Some(s) = self.part_state_mut(height, round) else {
            return false;
        };
        let Some(at) = s.push_allowance.iter().position(|i| *i == index) else {
            return false;
        };
        s.push_allowance.remove(at);
        true
    }

    /// `ExpireRequests` (celestia-core v0.43): forgets the requests made
    /// to the peer at `height`/`round` once the last ones are `timeout`
    /// old, so they can be sent to this peer again. A peer can drop a
    /// request: a full send queue, or a request without proofs for a
    /// height it has committed since (#986).
    pub fn expire_requests(&mut self, height: i64, round: i32, timeout: Duration) {
        let Some(s) = self.part_state_mut(height, round) else {
            return;
        };
        if s.requests.is_empty() {
            return;
        }
        if s.requested_at.is_none_or(|t| t.elapsed() >= timeout) {
            s.requests = BitArray::new(s.requests.size());
        }
    }

    fn part_state_mut(&mut self, height: i64, round: i32) -> Option<&mut PartState> {
        self.state.get_mut(&height)?.get_mut(&round)
    }

    fn part_state(&self, height: i64, round: i32) -> Option<&PartState> {
        self.state.get(&height)?.get(&round)
    }

    /// `SetHave` (error when the height/round is not initialized).
    pub fn set_have(&mut self, height: i64, round: i32, part: usize) -> Result<(), String> {
        let s = self
            .part_state_mut(height, round)
            .ok_or("peer state: height or round not found")?;
        s.haves.set(part, true);
        Ok(())
    }

    /// `SetWant`.
    pub fn set_want(
        &mut self,
        height: i64,
        round: i32,
        part: usize,
        wants: bool,
    ) -> Result<(), String> {
        let s = self
            .part_state_mut(height, round)
            .ok_or("peer state: height or round not found")?;
        s.wants.set(part, wants);
        Ok(())
    }

    /// `GetHaves`.
    pub fn haves_mut(&mut self, height: i64, round: i32) -> Option<&mut BitArray> {
        self.part_state_mut(height, round).map(|s| &mut s.haves)
    }

    /// `GetWants`.
    #[must_use]
    pub fn wants(&self, height: i64, round: i32) -> Option<&BitArray> {
        self.part_state(height, round).map(|s| &s.wants)
    }

    /// `GetRequests`.
    #[must_use]
    pub fn requests(&self, height: i64, round: i32) -> Option<&BitArray> {
        self.part_state(height, round).map(|s| &s.requests)
    }

    /// `WantsPart`.
    #[must_use]
    pub fn wants_part(&self, height: i64, round: i32, part: u32) -> bool {
        self.wants(height, round)
            .is_some_and(|w| w.get(part as usize))
    }

    /// `DeleteRound`.
    pub fn delete_round(&mut self, height: i64, round: i32) {
        if let Some(h) = self.state.get_mut(&height) {
            h.remove(&round);
        }
        if let Some(h) = self.remaining_requests.get_mut(&height) {
            h.remove(&round);
        }
        if let Some(h) = self.served_parts.0.get_mut(&height) {
            h.remove(&round);
        }
    }

    /// `prune`: drops heights below `prune_past_height` (unverified compact
    /// blocks up to and including it).
    pub fn prune(&mut self, prune_past_height: i64) {
        self.state.retain(|h, _| *h >= prune_past_height);
        self.remaining_requests
            .retain(|h, _| *h >= prune_past_height);
        self.served_parts.0.retain(|h, _| *h >= prune_past_height);
        self.unverified_proposals
            .retain(|h, _| *h > prune_past_height);
    }

    /// `StoreUnverifiedProposal`: keeps the lowest heights when full.
    pub fn store_unverified_proposal(&mut self, cb: Arc<CompactBlock>) -> bool {
        let height = cb.proposal.height;
        if self.unverified_proposals.contains_key(&height)
            || self.unverified_proposals.len() < MAX_UNVERIFIED_PROPOSALS
        {
            self.unverified_proposals.insert(height, cb);
            return true;
        }
        let max = self
            .unverified_proposals
            .keys()
            .copied()
            .max()
            .unwrap_or(-1);
        if height < max {
            self.unverified_proposals.remove(&max);
            self.unverified_proposals.insert(height, cb);
            return true;
        }
        false
    }

    /// `GetUnverifiedProposal`.
    #[must_use]
    pub fn unverified_proposal(&self, height: i64) -> Option<Arc<CompactBlock>> {
        self.unverified_proposals.get(&height).cloned()
    }

    /// `DeleteUnverifiedProposal`.
    pub fn delete_unverified_proposal(&mut self, height: i64) {
        self.unverified_proposals.remove(&height);
    }

    /// `MaxUnverifiedProposalHeight`.
    #[must_use]
    pub fn max_unverified_proposal_height(&self) -> i64 {
        self.unverified_proposals.keys().copied().max().unwrap_or(0)
    }

    /// Queues an announced part (`receivedHaves <- request`, dropped when
    /// full).
    pub fn push_have(&mut self, r: Request) {
        if self.received_haves.len() < RECEIVED_HAVES_CAPACITY {
            self.received_haves.push_back(r);
        }
    }

    /// `requeueHaves`: puts haves back in the queue, so the parts can be
    /// asked of this peer later.
    ///
    /// The whole queue goes back in part order. Otherwise these haves
    /// would go behind the parity parts, and the node would ask for parity
    /// before the original parts it still needs, then have to rebuild the
    /// originals, which is slow for big blocks. What does not fit is
    /// dropped; the retry asks for it.
    pub fn requeue_haves(&mut self, height: i64, round: i32, indexes: &[usize]) {
        requeue(&mut self.received_haves, height, round, indexes);
    }
}

/// The queue logic of [`PeerState::requeue_haves`].
fn requeue(queue: &mut VecDeque<Request>, height: i64, round: i32, indexes: &[usize]) {
    if indexes.is_empty() {
        return;
    }
    let mut haves: Vec<Request> = indexes
        .iter()
        .filter_map(|&i| u32::try_from(i).ok())
        .map(|index| Request {
            height,
            round,
            index,
        })
        .collect();
    haves.extend(queue.drain(..));
    haves.sort_by_key(|r| (r.height, r.round, r.index));
    haves.truncate(RECEIVED_HAVES_CAPACITY);
    *queue = haves.into();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn keys<K: Copy + Ord, V>(m: &HashMap<K, V>) -> Vec<K> {
        let mut k: Vec<K> = m.keys().copied().collect();
        k.sort_unstable();
        k
    }

    /// `TestRequeueHavesKeepsPartOrder`: haves put back go in front of
    /// the higher parts already waiting, so original parts are asked for
    /// before parity parts.
    #[test]
    fn requeued_haves_keep_part_order() {
        let mut q: VecDeque<Request> = VecDeque::new();
        for index in [40, 41] {
            q.push_back(Request {
                height: 10,
                round: 0,
                index,
            });
        }
        requeue(&mut q, 10, 0, &[5, 6]);
        let order: Vec<u32> = q.iter().map(|r| r.index).collect();
        assert_eq!(order, vec![5, 6, 40, 41]);
    }

    #[test]
    fn a_full_height_map_keeps_its_lowest_heights() {
        let mut m: HashMap<i64, u8> = HashMap::new();
        for h in [10, 20, 30] {
            assert!(admit_lowest(&mut m, h, 3));
            m.insert(h, 0);
        }
        // A height that is there is always admitted.
        assert!(admit_lowest(&mut m, 30, 3));
        // A height above all others is refused, and nothing is evicted.
        assert!(!admit_lowest(&mut m, 31, 3));
        assert_eq!(keys(&m), vec![10, 20, 30]);
        // A lower height evicts the highest one.
        assert!(admit_lowest(&mut m, 15, 3));
        m.insert(15, 0);
        assert_eq!(keys(&m), vec![10, 15, 20]);
    }

    #[test]
    fn a_full_round_map_evicts_its_lowest_round() {
        let mut m: HashMap<i32, u8> = HashMap::new();
        for r in [1, 2, 3] {
            admit_evict_lowest(&mut m, r, 3);
            m.insert(r, 0);
        }
        // A round that is there evicts nothing.
        admit_evict_lowest(&mut m, 1, 3);
        assert_eq!(keys(&m), vec![1, 2, 3]);
        // A new round evicts the lowest one, also when it is lower itself.
        admit_evict_lowest(&mut m, 9, 3);
        m.insert(9, 0);
        assert_eq!(keys(&m), vec![2, 3, 9]);
        admit_evict_lowest(&mut m, 0, 3);
        m.insert(0, 0);
        assert_eq!(keys(&m), vec![0, 3, 9]);
    }

    fn bits(size: usize, set: &[usize]) -> BitArray {
        let mut b = BitArray::new(size);
        for i in set {
            b.set(*i, true);
        }
        b
    }

    #[test]
    fn a_part_is_unserved_until_it_was_sent_the_maximum_number_of_times() {
        let mut served = ServedByRound::default();
        let wanted = bits(4, &[0, 2]);
        for _ in 0..MAX_SERVES_PER_PART {
            assert_eq!(served.unserved(5, 0, b"block", &wanted), wanted);
            served.record(5, 0, b"block", &[2]);
        }
        assert_eq!(served.unserved(5, 0, b"block", &wanted), bits(4, &[0]));
        // The counter stops at the limit, and an index outside the block
        // is skipped.
        served.record(5, 0, b"block", &[2, 2, 2, 4]);
        assert_eq!(served.unserved(5, 0, b"block", &wanted), bits(4, &[0]));
        // Other rounds and heights have their own counts.
        assert_eq!(served.unserved(5, 1, b"block", &wanted), wanted);
        assert_eq!(served.unserved(6, 0, b"block", &wanted), wanted);
    }

    #[test]
    fn counts_for_another_block_are_dropped() {
        let mut served = ServedByRound::default();
        let wanted = bits(4, &[1]);
        for _ in 0..MAX_SERVES_PER_PART {
            served.unserved(5, 0, b"one", &wanted);
            served.record(5, 0, b"one", &[1]);
        }
        assert!(served.unserved(5, 0, b"one", &wanted).is_empty());
        // A send recorded for a block that is not the tracked one, or for
        // a round without counts, changes nothing.
        served.record(5, 0, b"two", &[1]);
        served.record(5, 3, b"one", &[1]);
        served.record(9, 0, b"one", &[1]);
        assert!(served.unserved(5, 0, b"one", &wanted).is_empty());
        // Another block at this height and round starts from zero, and so
        // does the same hash with another number of parts.
        assert_eq!(served.unserved(5, 0, b"two", &wanted), wanted);
        for _ in 0..MAX_SERVES_PER_PART {
            served.record(5, 0, b"two", &[1]);
        }
        assert!(served.unserved(5, 0, b"two", &wanted).is_empty());
        let longer = bits(6, &[1]);
        assert_eq!(served.unserved(5, 0, b"two", &longer), longer);
    }
}
