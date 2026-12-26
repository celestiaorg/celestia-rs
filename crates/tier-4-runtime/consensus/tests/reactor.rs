//! The consensus reactor against a hostile peer, over loopback TCP between
//! two switches. The node under test runs the real reactor; the peer is a
//! reactor on the same channels that sends what a test tells it to.
//!
//! The reactor is the first code that sees a peer's consensus messages:
//! it must disconnect a peer that sends a message that does not decode or
//! fails its checks, pass proposals and votes to the state machine only
//! when the node is not syncing, and never pass a message on the wrong
//! channel.
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::sync::mpsc::{Receiver, TryRecvError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use consensus::height_vote_set::HeightVoteSet;
use consensus::reactor::{
    DATA_CHANNEL, Reactor, ReactorConfig, STATE_CHANNEL, Snapshot, VOTE_CHANNEL,
    VOTE_SET_BITS_CHANNEL, validate_height,
};
use consensus::service::Input;
use consensus::{ConsensusMessage, RoundState, RoundStep, VoteSet};
use ctypes::part_set::PartSetHeader;
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE};
use ctypes::{BlockId, Proposal, PubKey, Time, ValidatorSet, Vote};
use kvdb::MemBackend;
use nodestore::genesis::GenesisValidator;
use nodestore::{BlockStore, GenesisDoc};
use p2p::{
    ChannelDescriptor, Envelope, MConnConfig, NodeId, NodeInfo, NodeKey, ProtocolVersion, Switch,
    SwitchConfig,
};

const CHAIN_ID: &str = "reactor-chain";
/// The node under test is at this height, round 0.
const HEIGHT: i64 = 5;
const INITIAL_HEIGHT: i64 = 3;
const VALIDATORS: usize = 4;

/// The hostile peer: records what it gets on the consensus channels.
#[derive(Default)]
struct Hostile {
    got: Mutex<Vec<(u8, Vec<u8>)>>,
}

impl p2p::Reactor for Hostile {
    fn name(&self) -> String {
        "HOSTILE".into()
    }
    fn channels(&self) -> Vec<ChannelDescriptor> {
        [
            STATE_CHANNEL,
            DATA_CHANNEL,
            VOTE_CHANNEL,
            VOTE_SET_BITS_CHANNEL,
        ]
        .into_iter()
        .map(|ch| ChannelDescriptor {
            send_queue_capacity: 100,
            ..ChannelDescriptor::new(ch, 5)
        })
        .collect()
    }
    fn receive(&self, env: Envelope) -> Result<(), String> {
        self.got.lock().unwrap().push((env.channel_id, env.message));
        Ok(())
    }
}

fn switch(seed: u8) -> Switch {
    let key = NodeKey::from_seed(&[seed; 32]);
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: CHAIN_ID.into(),
        version: "0.38.17".into(),
        moniker: format!("node{seed}"),
        ..NodeInfo::default()
    };
    let cfg = SwitchConfig {
        listen_address: Some("tcp://127.0.0.1:0".into()),
        allow_duplicate_ip: true,
        mconn: MConnConfig {
            flush_throttle: Duration::from_millis(5),
            ..MConnConfig::default()
        },
        ..SwitchConfig::default()
    };
    Switch::new(cfg, key, info).unwrap()
}

fn seed(i: usize) -> [u8; 32] {
    [u8::try_from(i).unwrap() + 1; 32]
}

fn validators() -> ValidatorSet {
    let mut genesis = GenesisDoc {
        genesis_time: Time::from_unix(1_700_000_000, 0),
        chain_id: CHAIN_ID.into(),
        initial_height: INITIAL_HEIGHT,
        consensus_params: ctypes::ConsensusParams::default_params(),
        validators: (0..VALIDATORS)
            .map(|i| {
                let pk = crypto::ed25519::private_key_from_seed(&seed(i));
                GenesisValidator {
                    address: Vec::new(),
                    pub_key: PubKey::Ed25519(
                        crypto::ed25519::public_key_from_private_key(&pk).unwrap(),
                    ),
                    power: 10,
                    name: format!("v{i}"),
                }
            })
            .collect(),
        app_hash: Vec::new(),
        app_state: b"{}".to_vec(),
    };
    genesis.validate_and_complete(Time::ZERO).unwrap();
    nodestore::state::make_genesis_state(&genesis)
        .unwrap()
        .validators
}

/// A vote for `block_id()` at round 0, signed by the validator of key `i`.
fn signed_vote(i: usize, height: i64, vote_type: i32) -> Vote {
    let key = crypto::ed25519::private_key_from_seed(&seed(i));
    let address =
        PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(&key).unwrap()).address();
    let (index, _) = validators().get_by_address(&address).unwrap();
    let mut vote = Vote {
        vote_type,
        height,
        round: 0,
        block_id: block_id(),
        timestamp: Time::from_unix(1_700_000_200, 0),
        validator_address: address,
        validator_index: index,
        ..Default::default()
    };
    let bytes = ctypes::canonical::vote_sign_bytes(CHAIN_ID, &vote.to_proto()).unwrap();
    vote.signature = crypto::ed25519::sign(&key, &bytes).unwrap().to_vec();
    vote
}

fn round_state() -> RoundState {
    let validators = validators();
    RoundState {
        height: HEIGHT,
        round: 0,
        step: RoundStep::Propose,
        start_time: Time::from_unix(1_700_000_100, 0),
        commit_time: Time::ZERO,
        validators: validators.clone(),
        proposal: None,
        proposal_block: None,
        proposal_block_parts: None,
        proposal_block_non_canonical: false,
        locked_round: -1,
        locked_block_id: ctypes::BlockId::default(),
        locked_block_time: ctypes::Time::ZERO,
        locked_block: None,
        locked_block_parts: None,
        valid_round: -1,
        valid_block: None,
        valid_block_parts: None,
        votes: HeightVoteSet::new(CHAIN_ID, HEIGHT, validators.clone(), false),
        commit_round: -1,
        last_commit: None,
        last_validators: validators,
        triggered_timeout_precommit: false,
    }
}

/// The node under test and one connected hostile peer.
struct Pair {
    node: Switch,
    reactor: Arc<Reactor>,
    /// What the reactor passed to the state machine.
    inputs: Receiver<Input>,
    peer_switch: Switch,
    hostile: Arc<Hostile>,
    /// The node, as the hostile peer sees it.
    to_node: Arc<p2p::Peer>,
}

async fn wait_for(mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("condition not reached");
}

async fn pair(wait_sync: bool) -> Pair {
    // The gossip routines stay quiet.
    pair_with(wait_sync, Duration::from_secs(3600), empty_store()).await
}

fn empty_store() -> BlockStore {
    BlockStore::new(Arc::new(MemBackend::new())).unwrap()
}

fn snapshot(rs: RoundState) -> Snapshot {
    Snapshot {
        rs,
        initial_height: INITIAL_HEIGHT,
        abci: ctypes::ConsensusParams::default_params().abci,
    }
}

async fn pair_with(wait_sync: bool, gossip_sleep: Duration, block_store: BlockStore) -> Pair {
    let config = ReactorConfig {
        gossip_data_enabled: true,
        peer_gossip_sleep: gossip_sleep,
        peer_query_maj23_sleep: gossip_sleep,
        ..ReactorConfig::default()
    };
    pair_with_config(wait_sync, config, block_store).await
}

async fn pair_with_config(wait_sync: bool, config: ReactorConfig, block_store: BlockStore) -> Pair {
    let node = switch(1);
    let reactor = Reactor::new(config, block_store, snapshot(round_state()), wait_sync);
    #[expect(
        clippy::disallowed_methods,
        reason = "the consensus input channel is unbounded, as `consensus::service` takes a `Sender`; `PeerQueue` bounds the peer inputs in it to Go's `msgQueueSize`"
    )]
    let (tx, inputs) = std::sync::mpsc::channel();
    reactor.set_inputs(tx);
    node.add_reactor(reactor.clone()).unwrap();
    node.start().await.unwrap();

    let peer_switch = switch(2);
    let hostile = Arc::new(Hostile::default());
    peer_switch.add_reactor(hostile.clone()).unwrap();
    peer_switch.start().await.unwrap();
    peer_switch
        .dial_peer_with_address(&node.net_address().unwrap())
        .await
        .unwrap();
    let peer_id = peer_switch.node_id();
    wait_for(|| reactor.peer_state(&peer_id).is_some() && node.peers().len() == 1).await;
    let to_node = peer_switch.get_peer(&node.node_id()).unwrap();
    Pair {
        node,
        reactor,
        inputs,
        peer_switch,
        hostile,
        to_node,
    }
}

impl Pair {
    fn peer_id(&self) -> NodeId {
        self.peer_switch.node_id()
    }

    async fn send(&self, ch: u8, msg: &ConsensusMessage) {
        assert!(self.to_node.send(ch, msg.encode()).await);
    }

    /// A marker message: once the node shows its effect, everything sent
    /// before it on any channel was handled or dropped.
    async fn settle(&self, round: i32) {
        self.send(STATE_CHANNEL, &new_round_step(HEIGHT, round, 0))
            .await;
        let id = self.peer_id();
        wait_for(|| {
            self.reactor
                .peer_state(&id)
                .is_some_and(|ps| ps.round_state().round == round)
        })
        .await;
        // Channels are served in turn: give the other channels a moment.
        tokio::time::sleep(Duration::from_millis(150)).await;
    }

    async fn wait_disconnected(&self) {
        let id = self.peer_id();
        wait_for(|| self.node.peers().is_empty() && self.reactor.peer_state(&id).is_none()).await;
    }

    fn no_input(&self) {
        match self.inputs.try_recv() {
            Err(TryRecvError::Empty) => {}
            other => panic!("the state machine got {other:?}"),
        }
    }

    /// The messages the peer got on `ch`, without the round step
    /// announcements.
    fn received(&self, ch: u8) -> Vec<ConsensusMessage> {
        self.hostile
            .got
            .lock()
            .unwrap()
            .iter()
            .filter(|(c, _)| *c == ch)
            .map(|(_, bytes)| ConsensusMessage::decode(bytes).unwrap())
            .filter(|m| !matches!(m, ConsensusMessage::NewRoundStep { .. }))
            .collect()
    }

    fn received_votes(&self) -> Vec<Vote> {
        self.received(VOTE_CHANNEL)
            .into_iter()
            .map(|m| match m {
                ConsensusMessage::Vote(v) => v,
                other => panic!("{other:?}"),
            })
            .collect()
    }

    fn stop(&self) {
        self.node.stop();
        self.peer_switch.stop();
    }
}

fn new_round_step(height: i64, round: i32, last_commit_round: i32) -> ConsensusMessage {
    ConsensusMessage::NewRoundStep {
        height,
        round,
        step: RoundStep::Prevote,
        seconds_since_start_time: 1,
        last_commit_round,
    }
}

fn block_id() -> BlockId {
    BlockId {
        hash: vec![7; 32],
        part_set_header: PartSetHeader {
            total: 1,
            hash: vec![8; 32],
        },
    }
}

fn vote(height: i64, vote_type: i32, index: i32) -> Vote {
    Vote {
        vote_type,
        height,
        round: 0,
        block_id: block_id(),
        timestamp: Time::from_unix(1_700_000_200, 0),
        validator_address: vec![u8::try_from(index).unwrap(); 20],
        validator_index: index,
        signature: vec![1; 64],
        ..Default::default()
    }
}

fn proposal() -> Proposal {
    let mut p = Proposal::new(HEIGHT, 0, -1, block_id(), Time::from_unix(1_700_000_200, 0));
    p.signature = vec![1; 64];
    p
}

#[test]
fn validate_height_follows_the_initial_height() {
    validate_height(3, -1, 3).unwrap();
    validate_height(4, 0, 3).unwrap();
    validate_height(9, 2, 3).unwrap();
    assert_eq!(
        validate_height(2, 0, 3).unwrap_err(),
        "invalid Height 2 (lower than initial height 3)"
    );
    assert_eq!(
        validate_height(3, 0, 3).unwrap_err(),
        "invalid LastCommitRound 0 (must be -1 for initial height 3)"
    );
    assert_eq!(
        validate_height(4, -1, 3).unwrap_err(),
        "LastCommitRound can only be negative for initial height 3"
    );
}

/// A new peer is told where the node is, and the node tracks where the
/// peer says it is.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_peer_gets_our_round_step_and_its_own_is_tracked() {
    let p = pair(false).await;
    wait_for(|| !p.hostile.got.lock().unwrap().is_empty()).await;
    let (ch, bytes) = p.hostile.got.lock().unwrap()[0].clone();
    assert_eq!(ch, STATE_CHANNEL);
    match ConsensusMessage::decode(&bytes).unwrap() {
        ConsensusMessage::NewRoundStep {
            height,
            round,
            step,
            last_commit_round,
            ..
        } => assert_eq!(
            (height, round, step, last_commit_round),
            (HEIGHT, 0, RoundStep::Propose, -1)
        ),
        other => panic!("{other:?}"),
    }

    p.send(STATE_CHANNEL, &new_round_step(HEIGHT + 2, 3, 1))
        .await;
    let id = p.peer_id();
    wait_for(|| p.reactor.peer_state(&id).unwrap().round_state().height == HEIGHT + 2).await;
    let prs = p.reactor.peer_state(&id).unwrap().round_state();
    assert_eq!(
        (prs.round, prs.step, prs.last_commit_round),
        (3, RoundStep::Prevote, 1)
    );
    assert_eq!(p.reactor.peer_round_states().len(), 1);
    p.no_input();

    // When the peer goes, its state goes.
    p.peer_switch.stop();
    p.wait_disconnected().await;
    assert!(p.reactor.peer_round_states().is_empty());
    p.stop();
}

/// A syncing node does not announce a round step: it has none yet.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_syncing_node_does_not_announce_its_round_step() {
    let p = pair(true).await;
    p.settle(1).await;
    assert!(p.hostile.got.lock().unwrap().is_empty());
    p.stop();
}

/// Each of these messages is a reason to disconnect the peer. Nothing of
/// them reaches the state machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_messages_disconnect_the_peer() {
    let mut bad_vote = vote(HEIGHT, PREVOTE_TYPE, 1);
    bad_vote.validator_address = vec![1; 19];
    let mut unsigned_proposal = proposal();
    unsigned_proposal.signature.clear();
    let cases: Vec<(&str, u8, Vec<u8>)> = vec![
        ("bytes that do not decode", STATE_CHANNEL, vec![0xff; 8]),
        ("an empty message", VOTE_CHANNEL, Vec::new()),
        (
            "a height below the initial height",
            STATE_CHANNEL,
            new_round_step(INITIAL_HEIGHT - 1, 0, 0).encode(),
        ),
        (
            "a last commit round at the initial height",
            STATE_CHANNEL,
            new_round_step(INITIAL_HEIGHT, 0, 0).encode(),
        ),
        (
            "no last commit round after the initial height",
            STATE_CHANNEL,
            new_round_step(HEIGHT, 0, -1).encode(),
        ),
        (
            "a negative round",
            STATE_CHANNEL,
            new_round_step(HEIGHT, -1, 0).encode(),
        ),
        (
            "a vote with a short validator address",
            VOTE_CHANNEL,
            ConsensusMessage::Vote(bad_vote).encode(),
        ),
        (
            "a proposal without a signature",
            DATA_CHANNEL,
            ConsensusMessage::Proposal(unsigned_proposal).encode(),
        ),
        (
            "a vote type that is not prevote or precommit",
            STATE_CHANNEL,
            ConsensusMessage::HasVote {
                height: HEIGHT,
                round: 0,
                vote_type: 32,
                index: 0,
            }
            .encode(),
        ),
    ];
    for (name, ch, bytes) in cases {
        let p = pair(false).await;
        assert!(p.to_node.send(ch, bytes).await, "{name}");
        tokio::time::timeout(Duration::from_secs(5), p.wait_disconnected())
            .await
            .unwrap_or_else(|_| panic!("still connected after {name}"));
        p.no_input();
        p.stop();
    }
}

/// While the node syncs, proposals, block parts and votes of peers are
/// dropped. After the sync they go to the state machine with the sender.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proposals_and_votes_reach_the_state_machine_only_after_sync() {
    let p = pair(true).await;
    let id = p.peer_id();
    let prevote = vote(HEIGHT, PREVOTE_TYPE, 2);
    p.send(VOTE_CHANNEL, &ConsensusMessage::Vote(prevote.clone()))
        .await;
    p.send(DATA_CHANNEL, &ConsensusMessage::Proposal(proposal()))
        .await;
    p.settle(0).await;
    p.no_input();
    let prs = p.reactor.peer_state(&id).unwrap().round_state();
    assert!(!prs.proposal);
    assert!(prs.prevotes.is_empty());
    assert_eq!(p.node.peers().len(), 1);

    p.reactor.set_wait_sync(false);
    p.send(VOTE_CHANNEL, &ConsensusMessage::Vote(prevote.clone()))
        .await;
    match p.inputs.recv_timeout(Duration::from_secs(5)).unwrap() {
        Input::Peer {
            msg: ConsensusMessage::Vote(v),
            peer,
            ..
        } => {
            assert_eq!(v, prevote);
            assert_eq!(peer, id.to_string());
        }
        other => panic!("{other:?}"),
    }
    // The node now knows that the peer has this vote and will not send
    // it back.
    let prs = p.reactor.peer_state(&id).unwrap().round_state();
    assert_eq!(prs.prevotes.true_indices(), vec![2]);
    assert!(prs.precommits.is_empty());

    p.send(DATA_CHANNEL, &ConsensusMessage::Proposal(proposal()))
        .await;
    match p.inputs.recv_timeout(Duration::from_secs(5)).unwrap() {
        Input::Peer {
            msg: ConsensusMessage::Proposal(got),
            peer,
            ..
        } => {
            assert_eq!(got, proposal());
            assert_eq!(peer, id.to_string());
        }
        other => panic!("{other:?}"),
    }
    let prs = p.reactor.peer_state(&id).unwrap().round_state();
    assert!(prs.proposal);
    assert_eq!(
        prs.proposal_block_part_set_header,
        block_id().part_set_header
    );
    p.no_input();
    p.stop();
}

/// Go blocks a peer's receive routine while `msgQueueSize` peer messages
/// wait for the state machine (`peerMsgQueue`), so a flood of votes cannot
/// grow the queue. With room for 2, 2 of 4 votes wait; each of the others
/// passes only when the state machine takes a message, and the peer stays
/// connected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_messages_wait_while_the_state_machine_queue_is_full() {
    let config = ReactorConfig {
        gossip_data_enabled: true,
        peer_gossip_sleep: Duration::from_secs(3600),
        peer_query_maj23_sleep: Duration::from_secs(3600),
        msg_queue_size: 2,
    };
    let p = pair_with_config(false, config, empty_store()).await;
    for index in 0..4 {
        let prevote = vote(HEIGHT, PREVOTE_TYPE, index);
        p.send(VOTE_CHANNEL, &ConsensusMessage::Vote(prevote)).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    let waiting: Vec<Input> = p.inputs.try_iter().collect();
    assert_eq!(waiting.len(), 2);
    tokio::time::sleep(Duration::from_millis(200)).await;
    p.no_input();

    drop(waiting);
    for _ in 0..2 {
        drop(p.inputs.recv_timeout(Duration::from_secs(5)).unwrap());
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    p.no_input();
    assert_eq!(p.node.peers().len(), 1);
    p.stop();
}

/// While the node syncs, the state machine takes no input, so majority
/// claims are dropped: more of them than the queue has room for do not hold
/// up the peer's later messages. After the sync they go to the state machine.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn majority_claims_do_not_wait_for_the_state_machine_while_syncing() {
    let config = ReactorConfig {
        gossip_data_enabled: true,
        peer_gossip_sleep: Duration::from_secs(3600),
        peer_query_maj23_sleep: Duration::from_secs(3600),
        msg_queue_size: 2,
    };
    let p = pair_with_config(true, config, empty_store()).await;
    let claim = ConsensusMessage::VoteSetMaj23 {
        height: HEIGHT,
        round: 0,
        vote_type: PRECOMMIT_TYPE,
        block_id: block_id(),
    };
    for _ in 0..4 {
        p.send(STATE_CHANNEL, &claim).await;
    }
    p.settle(1).await;
    p.no_input();
    assert_eq!(p.node.peers().len(), 1);

    p.reactor.set_wait_sync(false);
    p.send(STATE_CHANNEL, &claim).await;
    let input = p.inputs.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(matches!(input, Input::PeerMaj23 { .. }), "{input:?}");
    p.stop();
}

/// A claim of a +2/3 majority goes to the state machine only for the
/// node's own height. A message type on a channel it does not belong to
/// is dropped: a vote on the state channel is not a vote.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn majority_claims_and_misplaced_messages() {
    let p = pair(false).await;
    let id = p.peer_id();
    let claim = |height| ConsensusMessage::VoteSetMaj23 {
        height,
        round: 0,
        vote_type: PRECOMMIT_TYPE,
        block_id: block_id(),
    };
    p.send(STATE_CHANNEL, &claim(HEIGHT + 1)).await;
    p.send(STATE_CHANNEL, &claim(HEIGHT - 1)).await;
    p.send(
        STATE_CHANNEL,
        &ConsensusMessage::Vote(vote(HEIGHT, PREVOTE_TYPE, 1)),
    )
    .await;
    p.send(VOTE_CHANNEL, &claim(HEIGHT)).await;
    p.send(
        VOTE_SET_BITS_CHANNEL,
        &ConsensusMessage::Vote(vote(HEIGHT, PREVOTE_TYPE, 1)),
    )
    .await;
    p.settle(1).await;
    p.no_input();
    assert_eq!(p.node.peers().len(), 1);

    p.send(STATE_CHANNEL, &claim(HEIGHT)).await;
    match p.inputs.recv_timeout(Duration::from_secs(5)).unwrap() {
        Input::PeerMaj23 {
            height,
            round,
            vote_type,
            peer,
            block_id: claimed,
            ..
        } => {
            assert_eq!((height, round, vote_type), (HEIGHT, 0, PRECOMMIT_TYPE));
            assert_eq!(peer, id);
            assert_eq!(claimed, block_id());
        }
        other => panic!("{other:?}"),
    }
    p.no_input();
    p.stop();
}

fn sorted(mut votes: Vec<Vote>) -> Vec<Vote> {
    votes.sort_by_key(|v| v.validator_index);
    votes
}

/// The node sends a peer at its height and round the votes the peer does
/// not have: each vote once, and not a vote the peer said it has. With
/// +2/3 prevotes for a block it also tells the peer which block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn votes_the_peer_lacks_are_gossiped_once() {
    let p = pair_with(false, Duration::from_millis(20), empty_store()).await;
    let id = p.peer_id();
    let prevotes: Vec<Vote> = (0..3)
        .map(|i| signed_vote(i, HEIGHT, PREVOTE_TYPE))
        .collect();

    // The peer is at our height and round and has the first prevote. As
    // in Go, a `HasVote` counts only after the gossip routine has made
    // the peer's vote bit arrays for this height.
    p.send(STATE_CHANNEL, &new_round_step(HEIGHT, 0, 0)).await;
    wait_for(|| {
        p.reactor
            .peer_state(&id)
            .unwrap()
            .round_state()
            .prevotes
            .size()
            == VALIDATORS
    })
    .await;
    p.send(
        STATE_CHANNEL,
        &ConsensusMessage::HasVote {
            height: HEIGHT,
            round: 0,
            vote_type: PREVOTE_TYPE,
            index: prevotes[0].validator_index,
        },
    )
    .await;
    wait_for(|| {
        p.reactor
            .peer_state(&id)
            .unwrap()
            .round_state()
            .prevotes
            .count()
            == 1
    })
    .await;
    assert!(p.received_votes().is_empty());

    // Now the node gets three prevotes.
    let mut rs = round_state();
    for v in &prevotes {
        assert!(rs.votes.add_vote(v, "").unwrap());
    }
    p.reactor.set_snapshot(snapshot(rs));
    wait_for(|| p.received_votes().len() >= 2).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(
        sorted(p.received_votes()),
        sorted(prevotes[1..].to_vec()),
        "each missing vote once, and not the one the peer has"
    );
    let prs = p.reactor.peer_state(&id).unwrap().round_state();
    assert_eq!(prs.prevotes.count(), 3);

    // The claim of the majority, for the peer to answer with its votes.
    let claims = p.received(STATE_CHANNEL);
    assert!(!claims.is_empty());
    for c in claims {
        match c {
            ConsensusMessage::VoteSetMaj23 {
                height,
                round,
                vote_type,
                block_id: claimed,
            } => {
                assert_eq!((height, round, vote_type), (HEIGHT, 0, PREVOTE_TYPE));
                assert_eq!(claimed, block_id());
            }
            other => panic!("{other:?}"),
        }
    }
    p.no_input();
    p.stop();
}

/// A peer one height behind gets the precommits of the last commit, so
/// it can commit that block. A peer at an unknown height gets nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_one_height_behind_gets_the_last_commit() {
    let p = pair_with(false, Duration::from_millis(20), empty_store()).await;
    let precommits: Vec<Vote> = (0..VALIDATORS)
        .map(|i| signed_vote(i, HEIGHT - 1, PRECOMMIT_TYPE))
        .collect();
    let mut last_commit = VoteSet::new(CHAIN_ID, HEIGHT - 1, 0, PRECOMMIT_TYPE, validators());
    for v in &precommits {
        assert!(last_commit.add_vote(v).unwrap());
    }
    let mut rs = round_state();
    rs.last_commit = Some(last_commit);
    p.reactor.set_snapshot(snapshot(rs));

    // The peer has not said where it is.
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(p.received_votes().is_empty());

    p.send(STATE_CHANNEL, &new_round_step(HEIGHT - 1, 0, 0))
        .await;
    wait_for(|| p.received_votes().len() >= VALIDATORS).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sorted(p.received_votes()), sorted(precommits));
    p.no_input();
    p.stop();
}

/// What the state machine tells the reactor to send arrives at the peer
/// as that message, on the right channel.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn state_machine_announcements_reach_the_peer() {
    let p = pair(true).await;
    let id = p.peer_id();
    let header = block_id().part_set_header;
    let mut parts = consensus::BitArray::new(1);
    parts.set(0, true);
    let mut bits = consensus::BitArray::new(VALIDATORS);
    bits.set(2, true);

    // A broadcast goes only to the peers the switch has finished adding,
    // and `pair` returns before that. The switch hands the node a peer's
    // messages only after it has finished, so wait for one.
    p.settle(0).await;

    p.reactor.broadcast_has_vote(HEIGHT, 0, PRECOMMIT_TYPE, 3);
    p.reactor
        .broadcast_new_valid_block(HEIGHT, 1, &header, &parts, true);
    p.reactor.broadcast_current_round_step();
    p.reactor
        .send_vote_set_bits(&id, HEIGHT, 0, PREVOTE_TYPE, block_id(), bits.clone());
    wait_for(|| p.hostile.got.lock().unwrap().len() == 4).await;

    let got: Vec<(u8, ConsensusMessage)> = p
        .hostile
        .got
        .lock()
        .unwrap()
        .iter()
        .map(|(ch, bytes)| (*ch, ConsensusMessage::decode(bytes).unwrap()))
        .collect();
    let on = |ch: u8| -> Vec<&ConsensusMessage> {
        got.iter()
            .filter(|(c, _)| *c == ch)
            .map(|(_, m)| m)
            .collect()
    };
    // Broadcasts are sent by one task each, so their order is free.
    let state = on(STATE_CHANNEL);
    assert_eq!(state.len(), 3);
    assert!(state.contains(&&ConsensusMessage::HasVote {
        height: HEIGHT,
        round: 0,
        vote_type: PRECOMMIT_TYPE,
        index: 3
    }));
    assert!(state.contains(&&ConsensusMessage::NewValidBlock {
        height: HEIGHT,
        round: 1,
        block_part_set_header: header,
        block_parts: parts,
        is_commit: true
    }));
    assert!(state.iter().any(|m| matches!(
        m,
        ConsensusMessage::NewRoundStep {
            height: HEIGHT,
            round: 0,
            step: RoundStep::Propose,
            last_commit_round: -1,
            ..
        }
    )));
    assert_eq!(
        on(VOTE_SET_BITS_CHANNEL),
        vec![&ConsensusMessage::VoteSetBits {
            height: HEIGHT,
            round: 0,
            vote_type: PREVOTE_TYPE,
            block_id: block_id(),
            votes: bits
        }]
    );

    // The state machine found the peer's message invalid.
    p.reactor.stop_peer_for_error(&id, "invalid vote signature");
    p.wait_disconnected().await;
    // A send to a peer that is gone reports failure.
    assert!(
        !p.reactor
            .try_send_to(&id, STATE_CHANNEL, &new_round_step(HEIGHT, 0, 0))
    );
    p.stop();
}

/// A block store with blocks 3 and 4. Block 4 carries the commit of
/// block 3, signed by all validators.
fn store_with_the_commit_of_height_three(precommits: &[Vote]) -> BlockStore {
    let store = empty_store();
    let commit = ctypes::Commit {
        height: INITIAL_HEIGHT,
        round: 0,
        block_id: block_id(),
        signatures: sorted(precommits.to_vec())
            .into_iter()
            .map(|v| ctypes::CommitSig {
                block_id_flag: ctypes::BLOCK_ID_FLAG_COMMIT,
                validator_address: v.validator_address,
                timestamp: v.timestamp,
                signature: v.signature,
            })
            .collect(),
    };
    for (height, last_commit) in [
        (INITIAL_HEIGHT, ctypes::Commit::default()),
        (INITIAL_HEIGHT + 1, commit),
    ] {
        let mut block = ctypes::Block::make(
            height,
            ctypes::Data::default(),
            Some(last_commit),
            Vec::new(),
        );
        block.header.version.block = ctypes::header::BLOCK_PROTOCOL;
        block.header.chain_id = CHAIN_ID.into();
        block.header.proposer_address = vec![1; 20];
        let parts = block.make_part_set(ctypes::BLOCK_PART_SIZE_BYTES).unwrap();
        let seen = ctypes::Commit {
            height,
            ..ctypes::Commit::default()
        };
        store.save_block(&mut block, &parts, &seen).unwrap();
    }
    store
}

/// A peer two heights behind gets the commit of its height from the
/// block store: each precommit once, and the claim of the majority. This
/// is how a validator that fell behind catches up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_far_behind_gets_the_stored_commit_of_its_height() {
    let precommits: Vec<Vote> = (0..VALIDATORS)
        .map(|i| signed_vote(i, INITIAL_HEIGHT, PRECOMMIT_TYPE))
        .collect();
    let store = store_with_the_commit_of_height_three(&precommits);
    let p = pair_with(false, Duration::from_millis(20), store).await;

    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(p.received_votes().is_empty());

    p.send(STATE_CHANNEL, &new_round_step(INITIAL_HEIGHT, 0, -1))
        .await;
    wait_for(|| p.received_votes().len() >= VALIDATORS).await;
    wait_for(|| !p.received(STATE_CHANNEL).is_empty()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(sorted(p.received_votes()), sorted(precommits));
    for claim in p.received(STATE_CHANNEL) {
        assert_eq!(
            claim,
            ConsensusMessage::VoteSetMaj23 {
                height: INITIAL_HEIGHT,
                round: 0,
                vote_type: PRECOMMIT_TYPE,
                block_id: block_id(),
            }
        );
    }
    p.no_input();
    p.stop();
}
