//! The consensus reactor with hostile peers: the per-peer state that the
//! node keeps from what peers say (`NewRoundStep`, `NewValidBlock`,
//! `HasVote`, `ProposalPOL`, `VoteSetBits`, votes, proposals, block
//! parts), and the vote gossip and +2/3 query routines that read it. The
//! reactor gets the messages through `Reactor::receive` from three real
//! `p2p::Peer`s on loopback TCP (made once; what the reactor sends them
//! is read and dropped).
//!
//! The state machine is not run here (see `consensus_peers`). The
//! reactor reads a snapshot of it: one of four that a real validator
//! made once (a new height, a round with a proposal, a round with votes
//! of three validators, the next height with a last commit). What the
//! reactor would give the state machine is collected.
//!
//! Input: `[legacy, snapshot, operations...]`, `[op, a, b, c]` each (see
//! [`run`]).
//!
//! Checked beyond "does not panic" (bit array sizes and indexes from
//! peers are the classic faults here):
//! - the vote bit arrays the node keeps for a peer have the size of the
//!   validator set or are empty, and the block part bit array has the
//!   size of the part set header the peer gave;
//! - a peer message that fails `ValidateBasic`, or that the reactor
//!   refuses, changes nothing and gives the state machine nothing;
//! - votes, proposals and block parts reach the state machine unchanged
//!   and only while the node is not syncing; a +2/3 claim only for the
//!   node's height.
#![no_main]

use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use consensus::peer_state::NewRoundStep;
use consensus::reactor::{
    DATA_CHANNEL, Reactor, ReactorConfig, STATE_CHANNEL, Snapshot, VOTE_CHANNEL,
    VOTE_SET_BITS_CHANNEL,
};
use consensus::service::{Input, snapshot_of};
use consensus::{ConsensusConfig, ConsensusMessage, ConsensusState, MemWal, RoundStep};
use ctypes::proto::abci;
use ctypes::vote::{PRECOMMIT_TYPE, PREVOTE_TYPE, PROPOSAL_TYPE};
use ctypes::{BitArray, BlockId, Part, PartSetHeader, Proposal, PubKey, Time, Vote};
use kvdb::MemBackend;
use libfuzzer_sys::fuzz_target;
use nodestore::genesis::GenesisValidator;
use nodestore::{
    AppConn, BlockExecutor, BlockStore, GenesisDoc, Handshaker, MemEvidencePool, StateStore,
};
use p2p::{
    ChannelDescriptor, Envelope, MConnConfig, NetAddress, NodeInfo, NodeInfoOther, NodeKey, Peer,
    ProtocolVersion, Reactor as _, Transport, TransportConfig,
};

const CHAIN_ID: &str = "fuzz-consensus";
const START: i64 = 1_800_000_000;
/// The node, then three more validators.
const POWERS: [i64; 4] = [7, 1, 1, 1];
const PEERS: usize = 3;
const MAX_OPS: usize = 64;
const CHANNELS: [u8; 4] = [
    STATE_CHANNEL,
    DATA_CHANNEL,
    VOTE_CHANNEL,
    VOTE_SET_BITS_CHANNEL,
];

#[derive(Debug, Default)]
struct App {
    height: i64,
    hash: Vec<u8>,
    pending: Option<(i64, Vec<u8>)>,
}

impl AppConn for App {
    fn info(&mut self) -> nodestore::Result<abci::ResponseInfo> {
        Ok(abci::ResponseInfo {
            last_block_height: self.height,
            last_block_app_hash: self.hash.clone(),
            app_version: 1,
            ..Default::default()
        })
    }
    fn init_chain(
        &mut self,
        _: abci::RequestInitChain,
    ) -> nodestore::Result<abci::ResponseInitChain> {
        self.hash = hash::sha256(b"genesis").to_vec();
        Ok(abci::ResponseInitChain {
            app_hash: self.hash.clone(),
            ..Default::default()
        })
    }
    fn prepare_proposal(
        &mut self,
        req: abci::RequestPrepareProposal,
    ) -> nodestore::Result<abci::ResponsePrepareProposal> {
        let txs: Vec<ctypes::Tx> = req.txs.iter().cloned().map(ctypes::Tx).collect();
        Ok(abci::ResponsePrepareProposal {
            data_root_hash: ctypes::txs_hash(&txs),
            square_size: 1,
            txs: req.txs,
        })
    }
    fn process_proposal(
        &mut self,
        req: abci::RequestProcessProposal,
    ) -> nodestore::Result<abci::ResponseProcessProposal> {
        let txs: Vec<ctypes::Tx> = req.txs.iter().cloned().map(ctypes::Tx).collect();
        let status = if req.data_root_hash == ctypes::txs_hash(&txs) {
            abci::response_process_proposal::ProposalStatus::Accept
        } else {
            abci::response_process_proposal::ProposalStatus::Reject
        };
        Ok(abci::ResponseProcessProposal {
            status: status.into(),
        })
    }
    fn finalize_block(
        &mut self,
        req: abci::RequestFinalizeBlock,
    ) -> nodestore::Result<abci::ResponseFinalizeBlock> {
        assert_eq!(req.height, self.height + 1, "block executed out of order");
        let mut buf = self.hash.clone();
        buf.extend_from_slice(&req.height.to_be_bytes());
        for tx in &req.txs {
            buf.extend_from_slice(tx);
        }
        let app_hash = hash::sha256(&buf).to_vec();
        self.pending = Some((req.height, app_hash.clone()));
        Ok(abci::ResponseFinalizeBlock {
            tx_results: vec![abci::ExecTxResult::default(); req.txs.len()],
            app_hash,
            ..Default::default()
        })
    }
    fn commit(&mut self) -> nodestore::Result<abci::ResponseCommit> {
        if let Some((height, hash)) = self.pending.take() {
            self.height = height;
            self.hash = hash;
        }
        Ok(abci::ResponseCommit::default())
    }
}

struct AcceptAll;

impl mempool::AppConnMempool for AcceptAll {
    fn check_tx(&self, _: abci::RequestCheckTx) -> Result<abci::ResponseCheckTx, String> {
        Ok(abci::ResponseCheckTx {
            gas_wanted: 1,
            ..Default::default()
        })
    }
    fn query_sequence(&self, _: &[u8]) -> Result<u64, String> {
        Ok(0)
    }
}

/// The simulated clock: the script moves `global`; a wait inside
/// consensus (the delayed precommit) moves this node's own time.
struct SimClock {
    global: Arc<Mutex<Time>>,
    busy: Time,
}

impl consensus::Clock for SimClock {
    fn now(&self) -> Time {
        let global = *self.global.lock().expect("lock");
        if self.busy > global {
            self.busy
        } else {
            global
        }
    }
    fn sleep_until(&mut self, t: Time) -> bool {
        if t > self.busy {
            self.busy = t;
        }
        true
    }
}

fn private_key(i: usize) -> crypto::ed25519::PrivateKeyBytes {
    crypto::ed25519::private_key_from_seed(&[u8::try_from(i).expect("small") + 21; 32])
}

fn public_key(i: usize) -> PubKey {
    PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(&private_key(i)).expect("key"))
}

fn genesis() -> GenesisDoc {
    let mut doc = GenesisDoc {
        genesis_time: Time::from_unix(START, 0),
        chain_id: CHAIN_ID.into(),
        initial_height: 1,
        consensus_params: ctypes::ConsensusParams::default_params(),
        validators: POWERS
            .iter()
            .enumerate()
            .map(|(i, power)| GenesisValidator {
                address: Vec::new(),
                pub_key: public_key(i),
                power: *power,
                name: format!("v{i}"),
            })
            .collect(),
        app_hash: Vec::new(),
        app_state: b"{}".to_vec(),
    };
    doc.validate_and_complete(Time::ZERO).expect("genesis");
    doc
}

/// What a real validator made once: snapshots of its round state, its
/// block store, and its own proposal and block parts.
struct Setup {
    snapshots: Vec<Snapshot>,
    blocks: BlockStore,
    proposal: Option<Proposal>,
    parts: Vec<(i64, i32, Part)>,
}

fn setup() -> &'static Setup {
    static SETUP: OnceLock<Setup> = OnceLock::new();
    SETUP.get_or_init(|| {
        let doc = genesis();
        let blocks = BlockStore::new(Arc::new(MemBackend::new())).expect("block store");
        let states = StateStore::new(Arc::new(MemBackend::new()));
        let state = states.load_from_db_or_genesis(&doc).expect("state");
        let mempool = Arc::new(mempool::TxPool::new(
            mempool::MempoolConfig::celestia_app(),
            Arc::new(AcceptAll),
            0,
        ));
        let mut exec = BlockExecutor::new(
            states.clone(),
            blocks.clone(),
            Box::new(App::default()),
            mempool,
            Box::new(MemEvidencePool::new(states.clone(), blocks.clone())),
        );
        let now = Time::from_unix(START, 0);
        let state = Handshaker::new(states, state, blocks.clone(), &doc, now)
            .handshake(&mut exec)
            .expect("handshake");
        let validators = state.validators.clone();
        let global = Arc::new(Mutex::new(now));
        let clock = SimClock {
            global: global.clone(),
            busy: Time::ZERO,
        };
        let key = privval::FilePvKey::from_priv_key(private_key(0)).expect("key");
        let signer = privval::FilePv::new(key, None, None);
        let wal = MemWal::open(Arc::new(Mutex::new(Vec::new())), now).expect("wal");
        let mut cs = ConsensusState::new(
            ConsensusConfig::default(),
            state,
            exec,
            Box::new(wal),
            Box::new(clock),
            Some(Box::new(signer)),
        )
        .expect("consensus state");
        cs.start().expect("start");

        let mut setup = Setup {
            snapshots: vec![snapshot_of(&cs)],
            blocks,
            proposal: None,
            parts: Vec::new(),
        };
        let tick = |cs: &mut ConsensusState, setup: &mut Setup| {
            if let Some(at) = cs.next_timeout() {
                let mut global = global.lock().expect("lock");
                if at > *global {
                    *global = at;
                }
            }
            cs.tick();
            for event in cs.take_events() {
                match event {
                    consensus::Event::Broadcast(ConsensusMessage::Proposal(p)) => {
                        setup.proposal = Some(p);
                    }
                    consensus::Event::Broadcast(ConsensusMessage::BlockPart {
                        height,
                        round,
                        part,
                    }) => setup.parts.push((height, round, part)),
                    _ => {}
                }
            }
        };
        // A round with the node's proposal and prevote.
        for _ in 0..100 {
            if cs.round_state().step >= RoundStep::Prevote {
                break;
            }
            tick(&mut cs, &mut setup);
        }
        setup.snapshots.push(snapshot_of(&cs));
        // Prevotes of two more validators for that block.
        let block_id = setup
            .proposal
            .as_ref()
            .map(|p| p.block_id.clone())
            .unwrap_or_default();
        for who in [1, 2] {
            let address = public_key(who).address();
            let index = validators
                .validators
                .iter()
                .position(|v| v.address == address)
                .expect("a genesis validator");
            let rs = cs.round_state();
            let mut vote = Vote {
                vote_type: PREVOTE_TYPE,
                height: rs.height,
                round: rs.round,
                block_id: block_id.clone(),
                timestamp: cs.clock_now(),
                validator_address: address,
                validator_index: i32::try_from(index).expect("few validators"),
                ..Default::default()
            };
            let bytes =
                ctypes::canonical::vote_sign_bytes(CHAIN_ID, &vote.to_proto()).expect("sign bytes");
            vote.signature = crypto::ed25519::sign(&private_key(who), &bytes)
                .expect("sign")
                .to_vec();
            cs.receive_peer(ConsensusMessage::Vote(vote), "peer");
        }
        setup.snapshots.push(snapshot_of(&cs));
        // The next height, with a last commit.
        for _ in 0..400 {
            if cs.round_state().height >= 2 && cs.round_state().step >= RoundStep::Propose {
                break;
            }
            tick(&mut cs, &mut setup);
        }
        assert!(cs.failure().is_none());
        setup.snapshots.push(snapshot_of(&cs));
        setup
    })
}

/// Real peers on loopback TCP. They live for the whole process.
struct Network {
    runtime: tokio::runtime::Runtime,
    peers: Vec<Arc<Peer>>,
    _remotes: Vec<Arc<Peer>>,
}

fn node_info(key: &NodeKey) -> NodeInfo {
    NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        id: key.id().to_string(),
        listen_addr: "127.0.0.1:26656".into(),
        network: CHAIN_ID.into(),
        version: "1.0.0".into(),
        channels: CHANNELS.to_vec(),
        moniker: "fuzz".into(),
        other: NodeInfoOther {
            tx_index: "off".into(),
            rpc_address: String::new(),
        },
    }
}

fn network() -> &'static Network {
    static NETWORK: OnceLock<Network> = OnceLock::new();
    NETWORK.get_or_init(|| {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .build()
            .expect("runtime");
        let self_key = NodeKey::from_seed(&[100; 32]);
        let descs: Vec<ChannelDescriptor> = CHANNELS
            .iter()
            .map(|id| {
                ChannelDescriptor {
                    recv_message_capacity: consensus::reactor::MAX_MSG_SIZE,
                    ..ChannelDescriptor::new(*id, 100)
                }
                .fill_defaults()
            })
            .collect();
        // No rate limit: the remote side only drops what it reads.
        let config = MConnConfig {
            send_rate: 1 << 40,
            recv_rate: 1 << 40,
            ..MConnConfig::default()
        };
        let (peers, remotes) = runtime.block_on(async {
            let local = Transport::new(
                NodeKey::from_seed(&[100; 32]),
                node_info(&self_key),
                TransportConfig {
                    allow_duplicate_ip: true,
                    ..TransportConfig::default()
                },
            );
            let (mut peers, mut remotes) = (Vec::new(), Vec::new());
            for i in 0..PEERS {
                let key = NodeKey::from_seed(&[i as u8 + 1; 32]);
                let remote = Transport::new(
                    NodeKey::from_seed(&[i as u8 + 1; 32]),
                    node_info(&key),
                    TransportConfig::default(),
                );
                let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                    .await
                    .expect("bind");
                let address =
                    NetAddress::from_socket(self_key.id(), listener.local_addr().expect("address"));
                let (inbound, outbound) = tokio::join!(
                    async {
                        let (stream, _) = listener.accept().await.expect("accept");
                        local.accept(stream).await.expect("inbound handshake")
                    },
                    async { remote.dial(&address).await.expect("outbound handshake") }
                );
                for (conn, list) in [(inbound, &mut peers), (outbound, &mut remotes)] {
                    let (peer, mut received) =
                        Peer::start(conn, false, &descs, config.clone()).expect("peer");
                    tokio::spawn(async move { while received.recv().await.is_some() {} });
                    list.push(peer);
                }
            }
            (peers, remotes)
        });
        Network {
            runtime,
            peers,
            _remotes: remotes,
        }
    })
}

const STEPS: [RoundStep; 8] = [
    RoundStep::NewHeight,
    RoundStep::NewRound,
    RoundStep::Propose,
    RoundStep::Prevote,
    RoundStep::PrevoteWait,
    RoundStep::Precommit,
    RoundStep::PrecommitWait,
    RoundStep::Commit,
];

fn other_block(tag: u8) -> BlockId {
    BlockId {
        hash: vec![tag; 32],
        part_set_header: PartSetHeader {
            total: 1 + u32::from(tag % 5),
            hash: vec![tag ^ 0xff; 32],
        },
    }
}

fn run(data: &[u8]) {
    let [legacy, first, script @ ..] = data else {
        return;
    };
    let (setup, net) = (setup(), network());
    let validators = POWERS.len();
    let mut wait_sync = legacy & 2 == 2;
    let mut snapshot = usize::from(*first) % setup.snapshots.len();
    let reactor = Reactor::new(
        ReactorConfig {
            peer_gossip_sleep: Duration::from_millis(1),
            peer_query_maj23_sleep: Duration::from_millis(1),
            gossip_data_enabled: legacy & 1 == 1,
            ..ReactorConfig::default()
        },
        setup.blocks.clone(),
        setup.snapshots[snapshot].clone(),
        wait_sync,
    );
    let (inputs, received) = std::sync::mpsc::channel();
    reactor.set_inputs(inputs);
    {
        let _runtime = net.runtime.enter();
        reactor.clone().on_start().expect("start");
    }
    for peer in &net.peers {
        reactor.init_peer(peer).expect("init peer");
        reactor.add_peer(peer);
    }
    let mut connected = [true; PEERS];
    let mut pauses = 0;
    let own_block = setup
        .proposal
        .as_ref()
        .map(|p| p.block_id.clone())
        .unwrap_or_default();

    for op in script.chunks_exact(4).take(MAX_OPS) {
        let [kind, a, b, c] = [op[0], op[1], op[2], op[3]];
        let from = usize::from(kind >> 4) % PEERS;
        let peer = &net.peers[from];
        let ours = setup.snapshots[snapshot].rs.height;
        let height = match a & 3 {
            0 => ours,
            1 => ours + 1,
            2 => (ours - 1).max(0),
            _ => i64::from(a) * 1000 - 1,
        };
        let round = i32::from(b % 4);
        let vote_type = match b >> 6 {
            0 | 1 => PREVOTE_TYPE,
            2 => PRECOMMIT_TYPE,
            _ => PROPOSAL_TYPE,
        };
        let block = if c & 1 == 0 {
            own_block.clone()
        } else {
            other_block(c)
        };
        let bits = |size: usize| BitArray::from_fn(size, |i| (c >> (i % 8)) & 1 == 1);
        // A message of a peer, with the channel it comes on.
        let message = match kind % 10 {
            0 => Some((
                STATE_CHANNEL,
                ConsensusMessage::NewRoundStep {
                    height,
                    round,
                    step: STEPS[usize::from(c % 8)],
                    seconds_since_start_time: i64::from(c) - 2,
                    last_commit_round: i32::from(a >> 4) - 2,
                },
            )),
            1 => {
                let total = 1 + u32::from(c % 6);
                Some((
                    STATE_CHANNEL,
                    ConsensusMessage::NewValidBlock {
                        height,
                        round,
                        block_part_set_header: PartSetHeader {
                            total,
                            hash: vec![c; 32],
                        },
                        block_parts: bits(total as usize + usize::from(a >> 7)),
                        is_commit: a & 0x40 != 0,
                    },
                ))
            }
            2 => Some((
                STATE_CHANNEL,
                ConsensusMessage::HasVote {
                    height,
                    round,
                    vote_type,
                    index: i32::from(c) - 2,
                },
            )),
            3 => Some((
                STATE_CHANNEL,
                ConsensusMessage::VoteSetMaj23 {
                    height,
                    round,
                    vote_type,
                    block_id: block.clone(),
                },
            )),
            4 => Some((
                DATA_CHANNEL,
                match c % 3 {
                    0 => ConsensusMessage::Proposal(match (&setup.proposal, a & 4) {
                        (Some(p), 0) => p.clone(),
                        _ => Proposal {
                            msg_type: PROPOSAL_TYPE,
                            height,
                            round,
                            pol_round: i32::from(c >> 4) - 1,
                            block_id: other_block(c),
                            timestamp: Time::from_unix(START, 0),
                            signature: vec![c; 64],
                        },
                    }),
                    1 => ConsensusMessage::ProposalPol {
                        height,
                        proposal_pol_round: round,
                        proposal_pol: bits(usize::from(a >> 4)),
                    },
                    _ => match setup
                        .parts
                        .get(usize::from(a >> 3) % setup.parts.len().max(1))
                    {
                        Some((h, r, part)) if a & 4 == 0 => ConsensusMessage::BlockPart {
                            height: *h,
                            round: *r,
                            part: part.clone(),
                        },
                        Some((_, _, part)) => ConsensusMessage::BlockPart {
                            height,
                            round,
                            part: Part {
                                index: part.index + u32::from(c >> 4),
                                ..part.clone()
                            },
                        },
                        None => ConsensusMessage::BlockPart {
                            height,
                            round,
                            part: Part::default(),
                        },
                    },
                },
            )),
            5 => Some((
                VOTE_CHANNEL,
                ConsensusMessage::Vote(Vote {
                    vote_type,
                    height,
                    round,
                    block_id: if c & 2 == 0 {
                        block.clone()
                    } else {
                        BlockId::default()
                    },
                    timestamp: Time::from_unix(START, 0),
                    validator_address: vec![c; 20],
                    // Also indexes outside the validator set.
                    validator_index: i32::from(c >> 2) % 7 - 1,
                    signature: vec![a; 64],
                    ..Default::default()
                }),
            )),
            6 => Some((
                VOTE_SET_BITS_CHANNEL,
                ConsensusMessage::VoteSetBits {
                    height,
                    round,
                    vote_type,
                    block_id: block.clone(),
                    votes: bits(usize::from(a >> 4)),
                },
            )),
            _ => None,
        };
        if let Some((channel, message)) = message {
            // Some messages come on a channel they do not belong to.
            let channel = if a & 0x08 != 0 && kind & 0x80 != 0 {
                CHANNELS[usize::from(c) % 4]
            } else {
                channel
            };
            let result = reactor.receive(Envelope {
                src: peer.clone(),
                channel_id: channel,
                message: message.encode(),
            });
            let forwarded: Vec<Input> = received.try_iter().collect();
            if message.validate_basic().is_err() || !connected[from] {
                assert!(result.is_err(), "took an invalid message");
            }
            if result.is_err() {
                assert!(forwarded.is_empty(), "a refused message reached consensus");
            }
            for input in &forwarded {
                match input {
                    Input::Peer {
                        msg, peer: sender, ..
                    } => {
                        assert!(!wait_sync, "a message reached consensus during sync");
                        assert_eq!(*msg, message, "the message was changed");
                        assert_eq!(*sender, peer.id().to_string());
                        assert!(matches!(
                            msg,
                            ConsensusMessage::Vote(_)
                                | ConsensusMessage::Proposal(_)
                                | ConsensusMessage::BlockPart { .. }
                        ));
                    }
                    Input::PeerMaj23 {
                        height: claimed, ..
                    } => assert_eq!(*claimed, ours, "a +2/3 claim for another height"),
                    other => panic!("unexpected input {other:?}"),
                }
            }
            // A vote, proposal or block part on its channel goes on.
            let goes_on = match (&message, channel) {
                (ConsensusMessage::Vote(_), VOTE_CHANNEL)
                | (
                    ConsensusMessage::Proposal(_) | ConsensusMessage::BlockPart { .. },
                    DATA_CHANNEL,
                ) => true,
                _ => false,
            };
            if goes_on && result.is_ok() && !wait_sync {
                assert_eq!(
                    forwarded.len(),
                    1,
                    "a valid message did not reach consensus"
                );
            }
        } else {
            match kind % 10 {
                // Bytes on a channel.
                7 => {
                    let start = usize::from(b) % data.len();
                    let end = (start + usize::from(c)).min(data.len());
                    let channel = if a & 0x80 == 0 {
                        CHANNELS[usize::from(a) % 4]
                    } else {
                        a
                    };
                    let _ = reactor.receive(Envelope {
                        src: peer.clone(),
                        channel_id: channel,
                        message: data[start..end].to_vec(),
                    });
                    for input in received.try_iter() {
                        if let Input::Peer { msg, .. } = input {
                            assert!(msg.validate_basic().is_ok());
                            assert!(!wait_sync);
                        }
                    }
                }
                // What the node itself does.
                8 => match a % 8 {
                    0 => {
                        snapshot = usize::from(b) % setup.snapshots.len();
                        reactor.set_snapshot(setup.snapshots[snapshot].clone());
                    }
                    1 => {
                        wait_sync = b & 1 == 1;
                        reactor.set_wait_sync(wait_sync);
                        assert_eq!(reactor.wait_sync(), wait_sync);
                    }
                    2 => {
                        if connected[from] {
                            reactor.remove_peer(peer, "fuzz");
                        } else {
                            reactor.init_peer(peer).expect("init peer");
                            reactor.add_peer(peer);
                        }
                        connected[from] = !connected[from];
                    }
                    3 => {
                        for _ in 0..c {
                            reactor.record_peer_contribution(&peer.id().to_string(), b & 1 == 1);
                        }
                    }
                    4 => reactor.send_vote_set_bits(
                        &peer.id(),
                        height,
                        round,
                        vote_type,
                        block,
                        bits(usize::from(c % 9)),
                    ),
                    5 => {
                        reactor.broadcast_new_round_step(NewRoundStep {
                            height,
                            round,
                            step: STEPS[usize::from(c % 8)],
                            seconds_since_start_time: i64::from(c),
                            last_commit_round: round - 1,
                        });
                        reactor.broadcast_current_round_step();
                    }
                    6 => {
                        reactor.broadcast_has_vote(height, round, vote_type, i32::from(c % 5));
                        reactor.broadcast_new_valid_block(
                            height,
                            round,
                            &block.part_set_header,
                            &bits(block.part_set_header.total as usize),
                            c & 4 != 0,
                        );
                    }
                    _ => {
                        if let Some(state) = reactor.peer_state(&peer.id()) {
                            let _ = state.round_state_and_stats();
                            let _ = state.height();
                        }
                    }
                },
                // Time for the gossip routines.
                _ => {
                    if pauses < 3 {
                        pauses += 1;
                        std::thread::sleep(Duration::from_micros(300 + u64::from(c) * 8));
                    }
                }
            }
        }
        for (_, state) in reactor.peer_round_states() {
            for (name, array) in [
                ("prevotes", &state.prevotes),
                ("precommits", &state.precommits),
                ("last commit", &state.last_commit),
                ("catch-up commit", &state.catchup_commit),
            ] {
                assert!(
                    array.size() == 0 || array.size() == validators,
                    "{name} of a peer have {} bits",
                    array.size()
                );
            }
            let parts = state.proposal_block_parts.size();
            assert!(
                parts == 0 || parts == state.proposal_block_part_set_header.total as usize,
                "{parts} block part bits for {} parts",
                state.proposal_block_part_set_header.total
            );
            assert!(state.round >= -1);
            assert!(state.height >= 0);
        }
    }
    reactor.on_stop();
}

fuzz_target!(|data: &[u8]| run(data));
