//! The evidence reactor on real p2p connections. Evidence of a double
//! sign must reach other nodes so that it gets into a block, and a peer
//! that sends evidence that does not verify must be disconnected and
//! must leave nothing in the pool.
//!
//! Each node is a `p2p::Switch` on a loopback socket with the evidence
//! reactor and a small reactor that sets the consensus height of each
//! peer (the consensus reactor does this in a full node).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use ctypes::evidence::DuplicateVoteEvidence;
use ctypes::{
    BlockId, Commit, Evidence, PartSetHeader, PubKey, Time, Validator, ValidatorSet, Vote,
};
use evidence::{EVIDENCE_CHANNEL, Pool, Reactor};
use kvdb::MemBackend;
use mempool::cat::{PEER_STATE_KEY, PeerState, PeerStateHandle};
use nodestore::{BlockStore, State, StateStore};
use p2p::{MConnConfig, NodeInfo, NodeKey, ProtocolVersion, Switch, SwitchConfig};

const CHAIN: &str = "evidence-wire";
/// The height of the node's state and stores.
const HEIGHT: i64 = 20;
/// The height of the double sign.
const EVIDENCE_HEIGHT: i64 = 10;

struct Key {
    private: crypto::ed25519::PrivateKeyBytes,
    public: PubKey,
}

fn key(i: u8) -> Key {
    let private = crypto::ed25519::private_key_from_seed(&[i + 7; 32]);
    let public = crypto::ed25519::public_key_from_private_key(&private).unwrap();
    Key {
        private,
        public: PubKey::Ed25519(public),
    }
}

fn time_of(height: i64) -> Time {
    Time::from_unix(1_700_000_000 + height * 60, 0)
}

fn validators() -> ValidatorSet {
    ValidatorSet::new(&[
        Validator::new(key(0).public, 10),
        Validator::new(key(1).public, 10),
    ])
    .unwrap()
}

fn state_at(height: i64) -> State {
    let vals = validators();
    let mut state = nodestore::state::make_genesis_state(&nodestore::GenesisDoc {
        genesis_time: time_of(0),
        chain_id: CHAIN.into(),
        initial_height: 1,
        consensus_params: ctypes::ConsensusParams::default_params(),
        validators: Vec::new(),
        app_hash: Vec::new(),
        app_state: Vec::new(),
    })
    .unwrap();
    state.last_block_height = height;
    state.last_block_time = time_of(height);
    state.validators = vals.clone();
    state.next_validators = vals.clone();
    state.last_validators = vals;
    state
}

/// An evidence pool on stores with blocks 1 to `HEIGHT`.
fn pool() -> Pool {
    let ss = StateStore::new(Arc::new(MemBackend::new()));
    let bs = BlockStore::new(Arc::new(MemBackend::new())).unwrap();
    let vals = validators();
    for height in 1..=HEIGHT {
        ss.bootstrap(&state_at(height)).unwrap();
        let mut block = ctypes::Block::make(
            height,
            ctypes::Data::default(),
            Some(Commit::default()),
            Vec::new(),
        );
        block.header.time = time_of(height);
        block.header.chain_id = CHAIN.into();
        block
            .header
            .proposer_address
            .clone_from(&vals.validators[0].address);
        block.header.validators_hash = vals.hash();
        block.header.next_validators_hash = vals.hash();
        let parts = block.make_part_set(ctypes::BLOCK_PART_SIZE_BYTES).unwrap();
        bs.save_block(
            &mut block,
            &parts,
            &Commit {
                height,
                ..Commit::default()
            },
        )
        .unwrap();
    }
    ss.save(&state_at(HEIGHT)).unwrap();
    Pool::new(Arc::new(MemBackend::new()), ss, bs).unwrap()
}

fn vote(signer: &Key, index: i32, height: i64, block: &[u8]) -> Vote {
    let mut vote = Vote {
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
        timestamp: time_of(height),
        validator_address: signer.public.address(),
        validator_index: index,
        ..Vote::default()
    };
    let bytes = ctypes::canonical::vote_sign_bytes(CHAIN, &vote.to_proto()).unwrap();
    vote.signature = crypto::ed25519::sign(&signer.private, &bytes)
        .unwrap()
        .to_vec();
    vote
}

/// Two votes of validator 0 for different blocks at `height`.
fn double_sign(height: i64) -> DuplicateVoteEvidence {
    let signer = key(0);
    let vals = validators();
    let index = vals.get_by_address(&signer.public.address()).unwrap().0;
    DuplicateVoteEvidence::new(
        vote(&signer, index, height, b"a"),
        vote(&signer, index, height, b"b"),
        time_of(height),
        &vals,
    )
    .unwrap()
}

fn list_bytes(evidence: &[Evidence]) -> Vec<u8> {
    use prost::Message as _;
    evidence::reactor::evidence_list_to_proto(evidence)
        .unwrap()
        .encode_to_vec()
}

struct FixedHeight(i64);

impl PeerState for FixedHeight {
    fn get_height(&self) -> i64 {
        self.0
    }
}

/// Tells the other reactors that each peer is at consensus height `0`.
struct PeerHeights(i64);

impl p2p::Reactor for PeerHeights {
    fn name(&self) -> String {
        "PEERHEIGHTS".into()
    }
    fn channels(&self) -> Vec<p2p::ChannelDescriptor> {
        vec![p2p::ChannelDescriptor::new(0x7f, 1)]
    }
    fn init_peer(&self, peer: &Arc<p2p::Peer>) -> Result<(), String> {
        peer.set(
            PEER_STATE_KEY,
            Arc::new(PeerStateHandle(Arc::new(FixedHeight(self.0)))),
        );
        Ok(())
    }
    fn receive(&self, _: p2p::Envelope) -> Result<(), String> {
        Ok(())
    }
}

/// The hand-driven peer: records the evidence messages it gets.
#[derive(Default)]
struct RawEvidence {
    got: Mutex<Vec<Vec<u8>>>,
}

impl p2p::Reactor for RawEvidence {
    fn name(&self) -> String {
        "RAWEVIDENCE".into()
    }
    fn channels(&self) -> Vec<p2p::ChannelDescriptor> {
        vec![p2p::ChannelDescriptor {
            send_queue_capacity: 10,
            recv_message_capacity: evidence::reactor::MAX_MSG_SIZE,
            ..p2p::ChannelDescriptor::new(EVIDENCE_CHANNEL, 6)
        }]
    }
    fn receive(&self, envelope: p2p::Envelope) -> Result<(), String> {
        self.got.lock().unwrap().push(envelope.message);
        Ok(())
    }
}

fn switch(seed: u8) -> Switch {
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: CHAIN.into(),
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
    Switch::new(cfg, NodeKey::from_seed(&[seed; 32]), info).unwrap()
}

/// A node with the evidence reactor. It sees each peer at `peer_height`.
async fn node(seed: u8, peer_height: i64) -> (Switch, Arc<Reactor>) {
    let sw = switch(seed);
    let reactor = Arc::new(Reactor::new(pool()));
    sw.add_reactor(Arc::new(PeerHeights(peer_height))).unwrap();
    sw.add_reactor(reactor.clone()).unwrap();
    sw.start().await.unwrap();
    (sw, reactor)
}

/// A hand-driven peer that is connected to `node`.
async fn raw_peer(seed: u8, node: &Switch) -> (Switch, Arc<RawEvidence>, Arc<p2p::Peer>) {
    let sw = switch(seed);
    let raw = Arc::new(RawEvidence::default());
    sw.add_reactor(Arc::new(PeerHeights(HEIGHT))).unwrap();
    sw.add_reactor(raw.clone()).unwrap();
    sw.start().await.unwrap();
    sw.dial_peer_with_address(&node.net_address().unwrap())
        .await
        .unwrap();
    let id = sw.node_id();
    wait_until(|| node.get_peer(&id).is_some()).await;
    let to_node = sw.get_peer(&node.node_id()).unwrap();
    (sw, raw, to_node)
}

async fn wait_until(mut f: impl FnMut() -> bool) {
    for _ in 0..400 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("condition not reached in 10 s");
}

fn pending(reactor: &Reactor) -> Vec<Evidence> {
    reactor.pool().pending_evidence(-1).0
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn evidence_goes_to_a_peer_that_is_past_its_height() {
    let ev = Evidence::DuplicateVote(double_sign(EVIDENCE_HEIGHT));
    let (a, reactor_a) = node(1, HEIGHT).await;
    let (b, reactor_b) = node(2, HEIGHT).await;
    reactor_a.pool().add_evidence(ev.clone()).unwrap();
    assert!(pending(&reactor_b).is_empty());

    b.dial_peer_with_address(&a.net_address().unwrap())
        .await
        .unwrap();
    // B verifies the evidence against its own stores and keeps it.
    wait_until(|| pending(&reactor_b) == vec![ev.clone()]).await;
    // Both nodes stay connected.
    assert_eq!(a.peers().len(), 1);
    assert_eq!(b.peers().len(), 1);

    // A hand-driven peer gets one evidence list with that evidence.
    let (raw_sw, raw, _) = raw_peer(3, &a).await;
    wait_until(|| !raw.got.lock().unwrap().is_empty()).await;
    assert_eq!(
        raw.got.lock().unwrap()[0],
        list_bytes(std::slice::from_ref(&ev))
    );

    a.stop();
    b.stop();
    raw_sw.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn evidence_is_not_sent_to_a_peer_that_is_not_past_its_height() {
    // The node sees its peers at the height of the evidence: a peer there
    // cannot verify it yet.
    let ev = Evidence::DuplicateVote(double_sign(EVIDENCE_HEIGHT));
    let (a, reactor_a) = node(11, EVIDENCE_HEIGHT).await;
    reactor_a.pool().add_evidence(ev).unwrap();
    let (raw_sw, raw, _) = raw_peer(12, &a).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    assert!(raw.got.lock().unwrap().is_empty());
    assert_eq!(a.peers().len(), 1);
    a.stop();
    raw_sw.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn peer_that_sends_evidence_that_does_not_verify_is_disconnected() {
    // A double sign with a signature of another validator.
    let mut forged = double_sign(EVIDENCE_HEIGHT);
    let other = key(1);
    let bytes =
        ctypes::canonical::vote_sign_bytes(CHAIN, &forged.vote_b.as_ref().unwrap().to_proto())
            .unwrap();
    forged.vote_b.as_mut().unwrap().signature = crypto::ed25519::sign(&other.private, &bytes)
        .unwrap()
        .to_vec();
    // A double sign at a height that the node does not have.
    let future = double_sign(HEIGHT + 5);
    // The two votes are the same vote.
    let mut same = double_sign(EVIDENCE_HEIGHT);
    same.vote_b = same.vote_a.clone();

    let cases: Vec<(&str, Vec<u8>)> = vec![
        (
            "a forged signature",
            list_bytes(&[Evidence::DuplicateVote(forged)]),
        ),
        (
            "evidence from the future",
            list_bytes(&[Evidence::DuplicateVote(future)]),
        ),
        (
            "the same vote twice",
            list_bytes(&[Evidence::DuplicateVote(same)]),
        ),
        ("bytes that are not an evidence list", vec![0xff; 40]),
    ];
    for (i, (name, bytes)) in cases.into_iter().enumerate() {
        let seed = 20 + 2 * u8::try_from(i).unwrap();
        let (a, reactor_a) = node(seed, HEIGHT).await;
        let (raw_sw, _raw, to_node) = raw_peer(seed + 1, &a).await;
        assert!(to_node.send(EVIDENCE_CHANNEL, bytes).await, "{name}");
        tokio::time::timeout(Duration::from_secs(10), wait_until(|| a.peers().is_empty()))
            .await
            .unwrap_or_else(|_| panic!("still connected after {name}"));
        assert!(pending(&reactor_a).is_empty(), "{name}");
        assert_eq!(reactor_a.pool().size(), 0, "{name}");
        a.stop();
        raw_sw.stop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn valid_evidence_from_a_peer_is_kept_and_sent_on() {
    let ev = Evidence::DuplicateVote(double_sign(EVIDENCE_HEIGHT));
    let (a, reactor_a) = node(41, HEIGHT).await;
    let (b, reactor_b) = node(42, HEIGHT).await;
    b.dial_peer_with_address(&a.net_address().unwrap())
        .await
        .unwrap();
    wait_until(|| a.peers().len() == 1).await;

    // The hand-driven peer gives the evidence to A, twice.
    let (raw_sw, _raw, to_node) = raw_peer(43, &a).await;
    let bytes = list_bytes(std::slice::from_ref(&ev));
    assert!(to_node.send(EVIDENCE_CHANNEL, bytes.clone()).await);
    assert!(to_node.send(EVIDENCE_CHANNEL, bytes).await);
    wait_until(|| pending(&reactor_a) == vec![ev.clone()]).await;
    // A sends it on to B, and the sender of a duplicate stays connected.
    wait_until(|| pending(&reactor_b) == vec![ev.clone()]).await;
    assert_eq!(reactor_a.pool().size(), 1);
    assert_eq!(a.peers().len(), 2);

    a.stop();
    b.stop();
    raw_sw.stop();
}
