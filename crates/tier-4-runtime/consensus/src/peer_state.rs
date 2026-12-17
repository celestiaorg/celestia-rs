//! `PeerRoundState` (`consensus/types/peer_round_state.go`) and the
//! reactor's `PeerState` (`consensus/reactor.go`): what we know about a
//! peer's consensus progress, used to pick votes and parts to send.

use std::sync::{Arc, Mutex};

use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE};
use ctypes::{ExtendedCommit, PartSetHeader, Proposal, Time, Vote};

use crate::types::RoundStep;
use crate::vote_set::{BitArray, VoteSet};

/// `PeerRoundState`. Go's nil bit arrays are empty [`BitArray`]s.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PeerRoundState {
    /// Height the peer is at.
    pub height: i64,
    /// Round the peer is at (-1 if unknown).
    pub round: i32,
    /// Step the peer is at.
    pub step: RoundStep,
    /// Estimated start of round 0 at this height.
    pub start_time: Time,
    /// Whether the peer has the proposal for this round.
    pub proposal: bool,
    /// Part set header of the proposal block.
    pub proposal_block_part_set_header: PartSetHeader,
    /// Parts of the proposal block the peer has.
    pub proposal_block_parts: BitArray,
    /// Proposal's POL round (-1 if none).
    pub proposal_pol_round: i32,
    /// Prevotes the peer has for the POL round (nil until
    /// `ProposalPOLMessage`).
    pub proposal_pol: BitArray,
    /// Prevotes the peer has for this round.
    pub prevotes: BitArray,
    /// Precommits the peer has for this round.
    pub precommits: BitArray,
    /// Round of the commit for the previous height (-1 if none).
    pub last_commit_round: i32,
    /// Precommits of the previous height the peer has.
    pub last_commit: BitArray,
    /// Round we believe a +2/3 commit exists for (-1 if none).
    pub catchup_commit_round: i32,
    /// Precommits of that round the peer has.
    pub catchup_commit: BitArray,
}

impl Default for PeerRoundState {
    /// `NewPeerState`'s initial round state.
    fn default() -> Self {
        Self {
            height: 0,
            round: -1,
            step: RoundStep::NewHeight,
            start_time: Time::ZERO,
            proposal: false,
            proposal_block_part_set_header: PartSetHeader::default(),
            proposal_block_parts: BitArray::default(),
            proposal_pol_round: -1,
            proposal_pol: BitArray::default(),
            prevotes: BitArray::default(),
            precommits: BitArray::default(),
            last_commit_round: -1,
            last_commit: BitArray::default(),
            catchup_commit_round: -1,
            catchup_commit: BitArray::default(),
        }
    }
}

/// `types.VoteSetReader`: a vote set or a (wrapped) extended commit.
pub trait VoteSetReader {
    /// `GetHeight`.
    fn height(&self) -> i64;
    /// `GetRound`.
    fn round(&self) -> i32;
    /// `Type`.
    fn vote_type(&self) -> i32;
    /// `Size`.
    fn size(&self) -> usize;
    /// `BitArray`.
    fn bit_array(&self) -> BitArray;
    /// `GetByIndex`.
    fn get_by_index(&self, idx: i32) -> Option<Vote>;
    /// `IsCommit`.
    fn is_commit(&self) -> bool;
}

impl VoteSetReader for VoteSet {
    fn height(&self) -> i64 {
        VoteSet::height(self)
    }
    fn round(&self) -> i32 {
        VoteSet::round(self)
    }
    fn vote_type(&self) -> i32 {
        VoteSet::vote_type(self)
    }
    fn size(&self) -> usize {
        VoteSet::size(self)
    }
    fn bit_array(&self) -> BitArray {
        VoteSet::bit_array(self)
    }
    fn get_by_index(&self, idx: i32) -> Option<Vote> {
        VoteSet::get_by_index(self, idx).cloned()
    }
    fn is_commit(&self) -> bool {
        VoteSet::is_commit(self)
    }
}

impl VoteSetReader for ExtendedCommit {
    fn height(&self) -> i64 {
        self.height
    }
    fn round(&self) -> i32 {
        self.round
    }
    fn vote_type(&self) -> i32 {
        PRECOMMIT_TYPE
    }
    fn size(&self) -> usize {
        ExtendedCommit::size(self)
    }
    fn bit_array(&self) -> BitArray {
        BitArray(ExtendedCommit::bit_array(self))
    }
    fn get_by_index(&self, idx: i32) -> Option<Vote> {
        self.get_extended_vote(idx).ok()
    }
    fn is_commit(&self) -> bool {
        ExtendedCommit::is_commit(self)
    }
}

/// Peer statistics (`peerStateStats`).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PeerStats {
    /// Useful votes received.
    pub votes: usize,
    /// Useful block parts received.
    pub block_parts: usize,
}

/// `PeerState`: a peer's round state behind a mutex.
#[derive(Debug, Default)]
pub struct PeerState {
    prs: Mutex<(PeerRoundState, PeerStats)>,
}

/// `IsVoteTypeValid`.
fn is_vote_type_valid(t: i32) -> bool {
    t == PREVOTE_TYPE || t == PRECOMMIT_TYPE
}

impl PeerRoundState {
    /// `getVoteBitArray`: the array tracking the peer's votes of a kind
    /// (`None` where Go returns nil).
    pub fn vote_bit_array_mut(
        &mut self,
        height: i64,
        round: i32,
        vote_type: i32,
    ) -> Option<&mut BitArray> {
        if !is_vote_type_valid(vote_type) {
            return None;
        }
        let ba = if self.height == height {
            if self.round == round {
                if vote_type == PREVOTE_TYPE {
                    &mut self.prevotes
                } else {
                    &mut self.precommits
                }
            } else if self.catchup_commit_round == round {
                if vote_type == PREVOTE_TYPE {
                    return None;
                }
                &mut self.catchup_commit
            } else if self.proposal_pol_round == round {
                if vote_type == PRECOMMIT_TYPE {
                    return None;
                }
                &mut self.proposal_pol
            } else {
                return None;
            }
        } else if height.checked_add(1) == Some(self.height) {
            if self.last_commit_round == round && vote_type == PRECOMMIT_TYPE {
                &mut self.last_commit
            } else {
                return None;
            }
        } else {
            return None;
        };
        (!ba.is_nil()).then_some(ba)
    }

    /// `ensureCatchupCommitRound`.
    fn ensure_catchup_commit_round(&mut self, height: i64, round: i32, num_validators: usize) {
        if self.height != height || self.catchup_commit_round == round {
            return;
        }
        self.catchup_commit_round = round;
        self.catchup_commit = if round == self.round {
            self.precommits.clone()
        } else {
            BitArray::new(num_validators)
        };
    }

    /// `ensureVoteBitArrays`.
    fn ensure_vote_bit_arrays(&mut self, height: i64, n: usize) {
        if self.height == height {
            for ba in [
                &mut self.prevotes,
                &mut self.precommits,
                &mut self.catchup_commit,
                &mut self.proposal_pol,
            ] {
                if ba.is_nil() {
                    *ba = BitArray::new(n);
                }
            }
        } else if height.checked_add(1) == Some(self.height) && self.last_commit.is_nil() {
            self.last_commit = BitArray::new(n);
        }
    }

    /// `setHasVote`.
    fn set_has_vote(&mut self, height: i64, round: i32, vote_type: i32, index: i32) {
        if let Some(ba) = self.vote_bit_array_mut(height, round, vote_type) {
            ba.set(usize::try_from(index).unwrap_or(usize::MAX), true);
        }
    }
}

/// Fields of `NewRoundStepMessage`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NewRoundStep {
    /// Height.
    pub height: i64,
    /// Round.
    pub round: i32,
    /// Step.
    pub step: RoundStep,
    /// Seconds since the round started.
    pub seconds_since_start_time: i64,
    /// Round of the last commit.
    pub last_commit_round: i32,
}

impl PeerState {
    /// `NewPeerState`.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, (PeerRoundState, PeerStats)> {
        self.prs
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    /// `GetRoundState`: a copy.
    #[must_use]
    pub fn round_state(&self) -> PeerRoundState {
        self.lock().0.clone()
    }

    /// The round state and the statistics under one lock
    /// (`PeerState.MarshalJSON`).
    #[must_use]
    pub fn round_state_and_stats(&self) -> (PeerRoundState, PeerStats) {
        let g = self.lock();
        (g.0.clone(), g.1)
    }

    /// `GetHeight`.
    #[must_use]
    pub fn height(&self) -> i64 {
        self.lock().0.height
    }

    /// Statistics.
    #[must_use]
    pub fn stats(&self) -> PeerStats {
        self.lock().1
    }

    /// `SetHasProposal`.
    pub fn set_has_proposal(&self, proposal: &Proposal) {
        let mut g = self.lock();
        let prs = &mut g.0;
        if prs.height != proposal.height || prs.round != proposal.round || prs.proposal {
            return;
        }
        prs.proposal = true;
        if !prs.proposal_block_parts.is_nil() {
            return;
        }
        let psh = &proposal.block_id.part_set_header;
        prs.proposal_block_part_set_header = psh.clone();
        prs.proposal_block_parts = BitArray::new(psh.total as usize);
        prs.proposal_pol_round = proposal.pol_round;
        prs.proposal_pol = BitArray::default();
    }

    /// `InitProposalBlockParts`.
    pub fn init_proposal_block_parts(&self, psh: &PartSetHeader) {
        let mut g = self.lock();
        let prs = &mut g.0;
        if !prs.proposal_block_parts.is_nil() {
            return;
        }
        prs.proposal_block_part_set_header = psh.clone();
        prs.proposal_block_parts = BitArray::new(psh.total as usize);
    }

    /// `SetHasProposalBlockPart`.
    pub fn set_has_proposal_block_part(&self, height: i64, round: i32, index: usize) {
        let mut g = self.lock();
        let prs = &mut g.0;
        if prs.height != height || prs.round != round {
            return;
        }
        prs.proposal_block_parts.set(index, true);
    }

    /// `PickVoteToSend`: a vote of `votes` the peer does not have.
    pub fn pick_vote_to_send(&self, votes: &dyn VoteSetReader) -> Option<Vote> {
        let mut g = self.lock();
        let prs = &mut g.0;
        let size = votes.size();
        if size == 0 {
            return None;
        }
        let (height, round, vt) = (votes.height(), votes.round(), votes.vote_type());
        if votes.is_commit() {
            prs.ensure_catchup_commit_round(height, round, size);
        }
        prs.ensure_vote_bit_arrays(height, size);
        let ps_votes = prs.vote_bit_array_mut(height, round, vt)?;
        let index = votes
            .bit_array()
            .sub(ps_votes)
            .pick_random(|n| rand::random_range(0..n))?;
        votes.get_by_index(i32::try_from(index).ok()?)
    }

    /// `EnsureVoteBitArrays`.
    pub fn ensure_vote_bit_arrays(&self, height: i64, num_validators: usize) {
        self.lock().0.ensure_vote_bit_arrays(height, num_validators);
    }

    /// `RecordVote`.
    pub fn record_vote(&self) -> usize {
        let mut g = self.lock();
        g.1.votes += 1;
        g.1.votes
    }

    /// `RecordBlockPart`.
    pub fn record_block_part(&self) -> usize {
        let mut g = self.lock();
        g.1.block_parts += 1;
        g.1.block_parts
    }

    /// `SetHasVote`.
    pub fn set_has_vote(&self, vote: &Vote) {
        self.lock().0.set_has_vote(
            vote.height,
            vote.round,
            vote.vote_type,
            vote.validator_index,
        );
    }

    /// `ApplyNewRoundStepMessage`.
    pub fn apply_new_round_step(&self, msg: &NewRoundStep, now: Time) {
        let mut g = self.lock();
        let prs = &mut g.0;
        if crate::types::compare_hrs(
            msg.height, msg.round, msg.step, prs.height, prs.round, prs.step,
        )
        .is_le()
        {
            return;
        }
        let ps_height = prs.height;
        let ps_round = prs.round;
        let ps_catchup_commit_round = prs.catchup_commit_round;
        let ps_catchup_commit = prs.catchup_commit.clone();
        let last_precommits = prs.precommits.clone();
        prs.height = msg.height;
        prs.round = msg.round;
        prs.step = msg.step;
        prs.start_time = nodestore::state::add_duration(
            now,
            msg.seconds_since_start_time
                .saturating_mul(1_000_000_000)
                .saturating_neg(),
        );
        if ps_height != msg.height || ps_round != msg.round {
            prs.proposal = false;
            prs.proposal_block_part_set_header = PartSetHeader::default();
            prs.proposal_block_parts = BitArray::default();
            prs.proposal_pol_round = -1;
            prs.proposal_pol = BitArray::default();
            prs.prevotes = BitArray::default();
            prs.precommits = BitArray::default();
        }
        if ps_height == msg.height && ps_round != msg.round && msg.round == ps_catchup_commit_round
        {
            prs.precommits = ps_catchup_commit;
        }
        if ps_height != msg.height {
            if ps_height.checked_add(1) == Some(msg.height) && ps_round == msg.last_commit_round {
                prs.last_commit_round = msg.last_commit_round;
                prs.last_commit = last_precommits;
            } else {
                prs.last_commit_round = msg.last_commit_round;
                prs.last_commit = BitArray::default();
            }
            prs.catchup_commit_round = -1;
            prs.catchup_commit = BitArray::default();
        }
    }

    /// `ApplyNewValidBlockMessage`.
    pub fn apply_new_valid_block(
        &self,
        height: i64,
        round: i32,
        psh: &PartSetHeader,
        parts: &BitArray,
        is_commit: bool,
    ) {
        let mut g = self.lock();
        let prs = &mut g.0;
        if prs.height != height || (prs.round != round && !is_commit) {
            return;
        }
        prs.proposal_block_part_set_header = psh.clone();
        prs.proposal_block_parts = parts.clone();
    }

    /// `ApplyProposalPOLMessage`.
    pub fn apply_proposal_pol(&self, height: i64, pol_round: i32, pol: &BitArray) {
        let mut g = self.lock();
        let prs = &mut g.0;
        if prs.height != height || prs.proposal_pol_round != pol_round {
            return;
        }
        prs.proposal_pol = pol.clone();
    }

    /// `ApplyHasVoteMessage`.
    pub fn apply_has_vote(&self, height: i64, round: i32, vote_type: i32, index: i32) {
        let mut g = self.lock();
        if g.0.height != height {
            return;
        }
        g.0.set_has_vote(height, round, vote_type, index);
    }

    /// `ApplyVoteSetBitsMessage`: `our_votes` is `None` when the message
    /// is not for our height (the peer's claim then overwrites ours).
    pub fn apply_vote_set_bits(
        &self,
        height: i64,
        round: i32,
        vote_type: i32,
        votes: &BitArray,
        our_votes: Option<&BitArray>,
    ) {
        let mut g = self.lock();
        let Some(ba) = g.0.vote_bit_array_mut(height, round, vote_type) else {
            return;
        };
        match our_votes {
            None => ba.update(votes),
            Some(ours) => {
                let other = ba.sub(ours);
                let has = other.or(votes);
                ba.update(&has);
            }
        }
    }
}

impl mempool::cat::PeerState for PeerState {
    fn get_height(&self) -> i64 {
        self.height()
    }
}

impl propagation::PeerStateEditor for PeerState {
    fn set_has_proposal(&self, proposal: &Proposal) {
        PeerState::set_has_proposal(self, proposal);
    }
    fn set_has_proposal_block_part(&self, height: i64, round: i32, index: usize) {
        PeerState::set_has_proposal_block_part(self, height, round, index);
    }
    fn get_height(&self) -> i64 {
        self.height()
    }
}

/// Stores a peer state on a `p2p::Peer` for the mempool
/// (`types.PeerStateKey`) and the propagation reactor.
pub fn attach(peer: &p2p::Peer, ps: &Arc<PeerState>) {
    peer.set(
        mempool::cat::PEER_STATE_KEY,
        Arc::new(mempool::cat::PeerStateHandle(ps.clone())),
    );
    peer.set(
        propagation::PEER_STATE_EDITOR_KEY,
        Arc::new(propagation::EditorHandle(ps.clone())),
    );
}

#[cfg(test)]
mod tests {
    use super::*;

    fn nrs(h: i64, r: i32, s: RoundStep, lcr: i32) -> NewRoundStep {
        NewRoundStep {
            height: h,
            round: r,
            step: s,
            seconds_since_start_time: 0,
            last_commit_round: lcr,
        }
    }

    #[test]
    fn new_round_step_shifts_precommits_to_last_commit() {
        let ps = PeerState::new();
        ps.apply_new_round_step(&nrs(5, 0, RoundStep::Prevote, 0), Time::ZERO);
        ps.ensure_vote_bit_arrays(5, 4);
        ps.apply_has_vote(5, 0, PRECOMMIT_TYPE, 2);
        // A duplicate or older step is ignored.
        ps.apply_new_round_step(&nrs(5, 0, RoundStep::Propose, 0), Time::ZERO);
        assert_eq!(ps.round_state().step, RoundStep::Prevote);
        ps.apply_new_round_step(&nrs(6, 0, RoundStep::NewHeight, 0), Time::ZERO);
        let prs = ps.round_state();
        assert_eq!(prs.last_commit_round, 0);
        assert!(prs.last_commit.get(2));
        assert!(prs.prevotes.is_nil());
        // A height jump drops the last commit.
        ps.apply_new_round_step(&nrs(9, 0, RoundStep::NewHeight, 1), Time::ZERO);
        assert!(ps.round_state().last_commit.is_nil());
    }

    #[test]
    fn vote_set_bits_merge() {
        let ps = PeerState::new();
        ps.apply_new_round_step(&nrs(3, 1, RoundStep::Prevote, 0), Time::ZERO);
        ps.ensure_vote_bit_arrays(3, 3);
        ps.apply_has_vote(3, 1, PREVOTE_TYPE, 0);
        let theirs = BitArray(vec![false, true, false]);
        let ours = BitArray(vec![true, true, true]);
        ps.apply_vote_set_bits(3, 1, PREVOTE_TYPE, &theirs, Some(&ours));
        assert_eq!(ps.round_state().prevotes.0, vec![false, true, false]);
        ps.apply_vote_set_bits(3, 1, PREVOTE_TYPE, &BitArray(vec![true, false, true]), None);
        assert_eq!(ps.round_state().prevotes.0, vec![true, false, true]);
    }

    fn at(height: i64, round: i32, validators: usize) -> PeerState {
        let ps = PeerState::new();
        ps.apply_new_round_step(&nrs(height, round, RoundStep::Prevote, 0), Time::ZERO);
        ps.ensure_vote_bit_arrays(height, validators);
        ps
    }

    fn proposal(height: i64, round: i32, total: u32, pol_round: i32) -> Proposal {
        Proposal {
            height,
            round,
            pol_round,
            block_id: ctypes::BlockId {
                hash: vec![1; 32],
                part_set_header: PartSetHeader {
                    total,
                    hash: vec![2; 32],
                },
            },
            ..Proposal::default()
        }
    }

    /// What a peer claims to have must never index outside the arrays that
    /// track it, grow them, or mark votes of another height, round or type.
    #[test]
    fn has_vote_claims_outside_the_tracked_arrays_are_ignored() {
        let ps = at(5, 1, 4);
        let before = ps.round_state();
        for (height, round, vote_type, index) in [
            (5, 1, PREVOTE_TYPE, 4),
            (5, 1, PREVOTE_TYPE, i32::MAX),
            (5, 1, PREVOTE_TYPE, -1),
            (5, 1, PRECOMMIT_TYPE, i32::MIN),
            // Another height, an untracked round, a type that is not a vote.
            (4, 1, PREVOTE_TYPE, 0),
            (6, 1, PREVOTE_TYPE, 0),
            (5, 0, PREVOTE_TYPE, 0),
            (5, 2, PRECOMMIT_TYPE, 0),
            (5, 1, 0, 0),
            (5, 1, 32, 0),
        ] {
            ps.apply_has_vote(height, round, vote_type, index);
            assert_eq!(
                ps.round_state(),
                before,
                "{height}/{round}/{vote_type}/{index}"
            );
        }
        // A claim inside the arrays is recorded, in the array of its type only.
        ps.apply_has_vote(5, 1, PRECOMMIT_TYPE, 3);
        let prs = ps.round_state();
        assert_eq!(prs.precommits.0, [false, false, false, true]);
        assert_eq!(prs.prevotes.0, [false; 4]);
        // The precommits of the last height are tracked through `last_commit`.
        ps.apply_new_round_step(&nrs(6, 0, RoundStep::NewHeight, 1), Time::ZERO);
        ps.apply_has_vote(6, 0, PRECOMMIT_TYPE, 0);
        ps.set_has_vote(&Vote {
            vote_type: PRECOMMIT_TYPE,
            height: 5,
            round: 1,
            validator_index: 1,
            ..Vote::default()
        });
        let prs = ps.round_state();
        assert_eq!(prs.last_commit.0, [false, true, false, true]);
        assert!(prs.precommits.is_nil());
    }

    /// A peer's vote bit array of another size than ours is cut to our
    /// size: the peer cannot grow the array or clear what we know it has.
    #[test]
    fn vote_set_bits_of_another_size_keep_our_size() {
        let ps = at(3, 0, 3);
        ps.apply_has_vote(3, 0, PREVOTE_TYPE, 2);
        let ours = BitArray(vec![true, false, false]);
        // Longer than the validator set: the extra bits are dropped.
        let mut long = vec![false; 64];
        long[1] = true;
        long[63] = true;
        ps.apply_vote_set_bits(3, 0, PREVOTE_TYPE, &BitArray(long), Some(&ours));
        // Bit 2 is kept: we do not have that vote, so the peer's claim to
        // it cannot be taken back by a bit array about our votes.
        assert_eq!(ps.round_state().prevotes.0, [false, true, true]);
        // Shorter: the bits it does not cover stay.
        ps.apply_vote_set_bits(3, 0, PREVOTE_TYPE, &BitArray(vec![true]), None);
        assert_eq!(ps.round_state().prevotes.0, [true, true, true]);
        ps.apply_vote_set_bits(3, 0, PREVOTE_TYPE, &BitArray(vec![false]), None);
        assert_eq!(ps.round_state().prevotes.0, [false, true, true]);
        // An empty (nil) array, another height and an invalid type change nothing.
        let before = ps.round_state();
        ps.apply_vote_set_bits(3, 0, PREVOTE_TYPE, &BitArray::default(), None);
        ps.apply_vote_set_bits(4, 0, PREVOTE_TYPE, &BitArray(vec![true; 3]), None);
        ps.apply_vote_set_bits(3, 0, 7, &BitArray(vec![true; 3]), None);
        assert_eq!(ps.round_state(), before);
    }

    /// Block part claims are recorded only for the current height and
    /// round and only inside the part set the proposal announced.
    #[test]
    fn block_part_claims_follow_the_proposal() {
        let ps = at(7, 2, 4);
        // No proposal yet: nothing to mark.
        ps.set_has_proposal_block_part(7, 2, 0);
        assert!(ps.round_state().proposal_block_parts.is_nil());
        // A proposal of another height or round is not this peer's proposal.
        ps.set_has_proposal(&proposal(8, 2, 3, -1));
        ps.set_has_proposal(&proposal(7, 1, 3, -1));
        assert!(!ps.round_state().proposal);
        ps.set_has_proposal(&proposal(7, 2, 3, 1));
        let prs = ps.round_state();
        assert!(prs.proposal);
        assert_eq!(prs.proposal_block_part_set_header.total, 3);
        assert_eq!(prs.proposal_block_parts.0, [false; 3]);
        assert_eq!(prs.proposal_pol_round, 1);
        // A second proposal for the round does not replace the first.
        ps.set_has_proposal(&proposal(7, 2, 9, -1));
        assert_eq!(ps.round_state().proposal_block_part_set_header.total, 3);
        ps.init_proposal_block_parts(&PartSetHeader {
            total: 9,
            hash: vec![3; 32],
        });
        assert_eq!(ps.round_state().proposal_block_parts.size(), 3);

        ps.set_has_proposal_block_part(7, 2, 1);
        ps.set_has_proposal_block_part(7, 2, 3);
        ps.set_has_proposal_block_part(7, 2, usize::MAX);
        ps.set_has_proposal_block_part(7, 1, 0);
        ps.set_has_proposal_block_part(6, 2, 0);
        assert_eq!(
            ps.round_state().proposal_block_parts.0,
            [false, true, false]
        );

        // The proof-of-lock bits apply only to the announced POL round.
        ps.apply_proposal_pol(7, 0, &BitArray(vec![true; 4]));
        ps.apply_proposal_pol(8, 1, &BitArray(vec![true; 4]));
        assert!(ps.round_state().proposal_pol.is_nil());
        ps.apply_proposal_pol(7, 1, &BitArray(vec![true, false, true, false]));
        assert_eq!(ps.round_state().proposal_pol.0, [true, false, true, false]);

        // A valid-block message replaces the parts for this round, or for
        // any round of the height when it is a commit.
        let parts = BitArray(vec![true, true]);
        let header = PartSetHeader {
            total: 2,
            hash: vec![4; 32],
        };
        ps.apply_new_valid_block(6, 2, &header, &parts, true);
        ps.apply_new_valid_block(7, 3, &header, &parts, false);
        assert_eq!(ps.round_state().proposal_block_parts.size(), 3);
        ps.apply_new_valid_block(7, 3, &header, &parts, true);
        let prs = ps.round_state();
        assert_eq!(prs.proposal_block_part_set_header, header);
        assert_eq!(prs.proposal_block_parts, parts);
    }

    /// A vote is offered to a peer only if the peer does not have it, and
    /// only from a set the peer's state can track.
    #[test]
    fn pick_vote_to_send_offers_only_votes_the_peer_lacks() {
        let keys: Vec<_> = (1..=4u8)
            .map(|i| crypto::ed25519::private_key_from_seed(&[i; 32]))
            .collect();
        let vals: Vec<ctypes::Validator> = keys
            .iter()
            .map(|k| {
                ctypes::Validator::new(
                    ctypes::PubKey::Ed25519(
                        crypto::ed25519::public_key_from_private_key(k).unwrap(),
                    ),
                    1,
                )
            })
            .collect();
        let vs = ctypes::ValidatorSet::new(&vals).unwrap();
        let mut set = VoteSet::new("chain", 5, 0, PREVOTE_TYPE, vs.clone());
        for (index, validator) in vs.validators.iter().enumerate().take(3) {
            let key = keys
                .iter()
                .find(|k| {
                    crypto::ed25519::address(
                        &crypto::ed25519::public_key_from_private_key(k).unwrap(),
                    )
                    .as_slice()
                        == validator.address.as_slice()
                })
                .unwrap();
            let mut vote = Vote {
                vote_type: PREVOTE_TYPE,
                height: 5,
                round: 0,
                timestamp: Time::from_unix(1_700_000_000, 0),
                validator_address: validator.address.clone(),
                validator_index: i32::try_from(index).unwrap(),
                ..Vote::default()
            };
            let sign_bytes = ctypes::canonical::vote_sign_bytes("chain", &vote.to_proto()).unwrap();
            vote.signature = crypto::ed25519::sign(key, &sign_bytes).unwrap().to_vec();
            assert_eq!(set.add_vote(&vote), Ok(true));
        }

        // A peer at another height cannot use these votes.
        let elsewhere = at(9, 0, 4);
        assert_eq!(elsewhere.pick_vote_to_send(&set), None);
        // A peer at the height, in another round: this round is not tracked.
        let other_round = at(5, 3, 4);
        assert_eq!(other_round.pick_vote_to_send(&set), None);

        // A peer in the round gets each vote it lacks exactly once.
        let ps = PeerState::new();
        ps.apply_new_round_step(&nrs(5, 0, RoundStep::Prevote, 0), Time::ZERO);
        ps.apply_has_vote(5, 0, PREVOTE_TYPE, 1);
        let mut offered = Vec::new();
        while let Some(vote) = ps.pick_vote_to_send(&set) {
            assert!(!offered.contains(&vote.validator_index));
            offered.push(vote.validator_index);
            ps.set_has_vote(&vote);
            assert!(offered.len() <= 3);
        }
        // Index 1 was reported by the peer before its arrays existed, so it
        // is offered too; index 3 never voted.
        offered.sort_unstable();
        assert_eq!(offered, [0, 1, 2]);
        assert_eq!(ps.round_state().prevotes.0, [true, true, true, false]);
        assert_eq!(ps.pick_vote_to_send(&set), None);

        // An empty vote set offers nothing.
        let empty = VoteSet::new("chain", 5, 0, PREVOTE_TYPE, ctypes::ValidatorSet::default());
        assert_eq!(ps.pick_vote_to_send(&empty), None);
    }

    /// A round change within a height resets what the peer has for the
    /// round. A step message cannot move the peer backwards, and an extreme
    /// "seconds since start" does not overflow the start time.
    #[test]
    fn new_round_step_resets_the_round_and_never_goes_back() {
        let ps = at(5, 0, 4);
        ps.set_has_proposal(&proposal(5, 0, 3, -1));
        ps.apply_has_vote(5, 0, PREVOTE_TYPE, 1);
        ps.apply_has_vote(5, 0, PRECOMMIT_TYPE, 2);
        // Older height, older round, older step: ignored.
        let before = ps.round_state();
        for old in [
            nrs(4, 9, RoundStep::Commit, 0),
            nrs(5, 0, RoundStep::Propose, 0),
            nrs(5, 0, RoundStep::Prevote, 0),
        ] {
            ps.apply_new_round_step(&old, Time::from_unix(99, 0));
            assert_eq!(ps.round_state(), before);
        }
        // A later step in the same round keeps the round's data.
        ps.apply_new_round_step(&nrs(5, 0, RoundStep::Precommit, 0), Time::ZERO);
        let prs = ps.round_state();
        assert!(prs.proposal);
        assert_eq!(prs.prevotes.0, [false, true, false, false]);
        // A new round drops it.
        let extreme = NewRoundStep {
            seconds_since_start_time: i64::MAX,
            ..nrs(5, 1, RoundStep::Propose, 0)
        };
        ps.apply_new_round_step(&extreme, Time::from_unix(1_700_000_000, 0));
        let prs = ps.round_state();
        assert_eq!(
            (prs.height, prs.round, prs.step),
            (5, 1, RoundStep::Propose)
        );
        assert!(!prs.proposal);
        assert!(prs.proposal_block_parts.is_nil());
        assert!(prs.prevotes.is_nil());
        assert!(prs.precommits.is_nil());
        assert_eq!(prs.proposal_pol_round, -1);
        assert!(prs.start_time < Time::from_unix(1_700_000_000, 0));
        // The stats count what the reactor records.
        assert_eq!((ps.record_vote(), ps.record_vote()), (1, 2));
        assert_eq!(ps.record_block_part(), 1);
        assert_eq!(
            ps.stats(),
            PeerStats {
                votes: 2,
                block_parts: 1
            }
        );
        assert_eq!(ps.height(), 5);
        assert_eq!(ps.round_state_and_stats(), (ps.round_state(), ps.stats()));
    }
    /// Heights and times a peer sends at the edge of `i64` neither panic
    /// nor match a height they do not name (Go wraps; it never matches).
    #[test]
    fn extreme_peer_values_do_not_overflow() {
        let ps = at(5, 0, 4);
        let neg = NewRoundStep {
            seconds_since_start_time: -9_223_372_037,
            ..nrs(5, 1, RoundStep::Propose, 0)
        };
        ps.apply_new_round_step(&neg, Time::from_unix(1_700_000_000, 0));
        assert_eq!(ps.round_state().round, 1);

        // A vote one height past the largest is not the "last commit".
        let vote = Vote {
            vote_type: PRECOMMIT_TYPE,
            height: i64::MAX,
            ..Vote::default()
        };
        ps.set_has_vote(&vote);
        ps.apply_vote_set_bits(i64::MAX, 0, PRECOMMIT_TYPE, &BitArray(vec![true; 4]), None);
        ps.ensure_vote_bit_arrays(i64::MAX, 4);

        // The peer at the largest height, then a new height after it.
        ps.apply_new_round_step(&nrs(i64::MAX, 0, RoundStep::Prevote, 0), Time::ZERO);
        ps.set_has_vote(&vote);
        assert_eq!(ps.height(), i64::MAX);
        assert!(ps.round_state().last_commit.is_nil());
    }
}
