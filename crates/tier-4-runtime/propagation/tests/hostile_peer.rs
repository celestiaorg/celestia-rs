//! The propagation reactor against a hostile peer, over loopback TCP
//! between two switches. Block propagation is how a validator gets the
//! proposal and the block: a compact block signed by the proposer, then
//! the block parts, checked against the hashes in the compact block.
//!
//! The node under test runs the real reactor. The peer is a reactor on
//! the same channels that sends what a test tells it to and records what
//! it gets.
#![expect(
    clippy::unwrap_used,
    clippy::panic,
    clippy::too_many_lines,
    reason = "test code: failures panic; each test keeps one hostile-peer scenario together"
)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ctypes::proto::propagation as pp;
use ctypes::{
    BLOCK_PART_SIZE_BYTES, BitArray, BlockId, PartSet, PartSetHeader, Proposal, PubKey, Time,
};
use kvdb::MemBackend;
use nodestore::BlockStore;
use p2p::{
    ChannelDescriptor, Envelope, MConnConfig, NodeInfo, NodeKey, ProtocolVersion, Switch,
    SwitchConfig,
};
use propagation::types::{HaveParts, Message, PartMetaData, RecoveryPart, WantParts};
use propagation::{
    COMPACT_BLOCK_UID, CompactBlock, Config, DATA_CHANNEL, Output, Propagator, Reactor, TxMetaData,
    WANT_CHANNEL,
};
use prost::Message as _;

const CHAIN_ID: &str = "prop-chain";
const HEIGHT: i64 = 7;
const ROUND: i32 = 1;
/// Original parts of the test block. There are as many parity parts.
const PARTS: u32 = 4;

type Key = crypto::ed25519::PrivateKeyBytes;

fn key(seed: u8) -> Key {
    crypto::ed25519::private_key_from_seed(&[seed; 32])
}

fn pub_key(k: &Key) -> PubKey {
    PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(k).unwrap())
}

/// The proposer of the node's height and round.
fn proposer() -> Key {
    key(1)
}

fn sign(k: &Key, bytes: &[u8]) -> Vec<u8> {
    crypto::ed25519::sign(k, bytes).unwrap().to_vec()
}

/// The block: its original parts, its parity parts, and the length of
/// the last original part.
fn block() -> (PartSet, PartSet, u32) {
    let len = (PARTS as usize - 1) * BLOCK_PART_SIZE_BYTES as usize + 1000;
    let data: Vec<u8> = (0..len).map(|i| u8::try_from(i % 251).unwrap()).collect();
    let original = PartSet::from_data(&data, BLOCK_PART_SIZE_BYTES).unwrap();
    assert_eq!(original.total(), PARTS);
    let (parity, last_len) =
        propagation::erasure::encode(&original, BLOCK_PART_SIZE_BYTES).unwrap();
    (original, parity, u32::try_from(last_len).unwrap())
}

/// The bytes of part `index` of the combined (original, then parity) set.
fn part_bytes(index: u32) -> Vec<u8> {
    let (original, parity, _) = block();
    let (set, i) = if index < PARTS {
        (&original, index)
    } else {
        (&parity, index - PARTS)
    };
    set.get_part(i as usize).unwrap().bytes
}

/// The compact block of `block()` after `change`, with the proposal
/// signed by `proposal_key` and the compact block by `block_key`.
fn compact_block_signed_by(
    change: impl FnOnce(&mut CompactBlock),
    proposal_key: &Key,
    block_key: &Key,
) -> CompactBlock {
    let (original, parity, last_len) = block();
    let mut parts_hashes = Vec::new();
    for set in [&original, &parity] {
        for i in 0..set.total() as usize {
            parts_hashes.push(set.get_part(i).unwrap().proof.leaf_hash);
        }
    }
    // `CompactBlock` has a private cache field: fill a default one.
    let mut cb = CompactBlock::default();
    cb.bp_hash = parity.hash().to_vec();
    cb.last_len = last_len;
    cb.parts_hashes = parts_hashes;
    cb.proposal = Proposal::new(
        HEIGHT,
        ROUND,
        -1,
        BlockId {
            hash: vec![4; 32],
            part_set_header: original.header(),
        },
        Time::from_unix(1_800_000_000, 0),
    );
    change(&mut cb);
    cb.proposal.signature = sign(proposal_key, &cb.proposal.sign_bytes(CHAIN_ID).unwrap());
    let raw = ctypes::canonical::raw_bytes_message_sign_bytes(
        CHAIN_ID,
        COMPACT_BLOCK_UID,
        &cb.sign_bytes(),
    )
    .unwrap();
    cb.signature = sign(block_key, &raw);
    cb
}

/// A compact block that the proposer signed, after `change`.
fn compact_block(change: impl FnOnce(&mut CompactBlock)) -> CompactBlock {
    compact_block_signed_by(change, &proposer(), &proposer())
}

fn recovery_part(index: u32) -> RecoveryPart {
    RecoveryPart {
        height: HEIGHT,
        round: ROUND,
        index,
        data: part_bytes(index),
        proof: None,
    }
}

#[derive(Debug)]
struct EmptyMempool;

impl propagation::Mempool for EmptyMempool {
    fn get_tx_by_key(&self, _: &[u8; 32]) -> Option<Vec<u8>> {
        None
    }
}

/// The hostile peer: records what it gets.
#[derive(Default)]
struct Hostile {
    got: Mutex<Vec<(u8, Message)>>,
}

impl p2p::Reactor for Hostile {
    fn name(&self) -> String {
        "HOSTILE".into()
    }
    fn channels(&self) -> Vec<ChannelDescriptor> {
        [DATA_CHANNEL, WANT_CHANNEL]
            .into_iter()
            .map(|ch| ChannelDescriptor {
                send_queue_capacity: 100,
                recv_message_capacity: propagation::reactor::MAX_MSG_SIZE,
                ..ChannelDescriptor::new(ch, 5)
            })
            .collect()
    }
    fn receive(&self, env: Envelope) -> Result<(), String> {
        let msg = Message::decode(&env.message)?;
        self.got.lock().unwrap().push((env.channel_id, msg));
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
    Switch::new(cfg, NodeKey::from_seed(&[seed; 32]), info).unwrap()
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

/// The node under test and one connected hostile peer.
struct Pair {
    node: Switch,
    reactor: Arc<Reactor>,
    /// What the reactor handed to consensus.
    outputs: Arc<Mutex<Vec<Output>>>,
    peer_switch: Switch,
    hostile: Arc<Hostile>,
    to_node: Arc<p2p::Peer>,
}

/// A node at `HEIGHT` and `ROUND` that expects `proposer()`. `prepare`
/// runs before the peer connects.
async fn pair_with(prepare: impl FnOnce(&Arc<Reactor>)) -> Pair {
    pair_with_mempool(Arc::new(EmptyMempool), prepare).await
}

async fn pair_with_mempool(
    mempool: Arc<dyn propagation::Mempool>,
    prepare: impl FnOnce(&Arc<Reactor>),
) -> Pair {
    let store = BlockStore::new(Arc::new(MemBackend::new())).unwrap();
    pair_on(store, mempool, prepare).await
}

async fn pair_on(
    store: BlockStore,
    mempool: Arc<dyn propagation::Mempool>,
    prepare: impl FnOnce(&Arc<Reactor>),
) -> Pair {
    let node = switch(1);
    let reactor = Reactor::new(
        node.node_id(),
        Config {
            store,
            mempool,
            chain_id: CHAIN_ID.into(),
            block_max_bytes: -1,
        },
    );
    let outputs = Arc::new(Mutex::new(Vec::new()));
    let sink = outputs.clone();
    reactor.set_output(Arc::new(move |o| sink.lock().unwrap().push(o)));
    reactor.set_consensus_state(HEIGHT, ROUND, &pub_key(&proposer()));
    reactor.start_processing();
    prepare(&reactor);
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
    wait_for(|| reactor.peer_ids().contains(&peer_id)).await;
    let to_node = peer_switch.get_peer(&node.node_id()).unwrap();
    Pair {
        node,
        reactor,
        outputs,
        peer_switch,
        hostile,
        to_node,
    }
}

async fn pair() -> Pair {
    pair_with(|_| {}).await
}

impl Pair {
    /// Sends `msg`. A part of a proposal the node holds goes as an answer
    /// to an earlier want; see [`Self::push`] for a part nobody asked for.
    async fn send(&self, ch: u8, msg: &Message) {
        if let Message::RecoveryPart(part) = msg {
            self.reactor.expect_part(
                &self.peer_switch.node_id(),
                part.height,
                part.round,
                part.index,
            );
        }
        assert!(self.to_node.send(ch, msg.encode()).await);
    }

    /// Sends a compact block and waits until the node holds its proposal,
    /// so that the node can ask for parts of it.
    async fn send_block_and_wait(&self, cb: &CompactBlock) {
        self.send_block(cb).await;
        let (height, round) = (cb.proposal.height, cb.proposal.round);
        wait_for(|| self.reactor.cached_parts(height, round).is_some()).await;
    }

    /// Sends a part that the node did not ask for.
    async fn push(&self, part: RecoveryPart) {
        let msg = Message::RecoveryPart(part).encode();
        assert!(self.to_node.send(DATA_CHANNEL, msg).await);
    }

    async fn send_block(&self, cb: &CompactBlock) {
        self.send(DATA_CHANNEL, &Message::CompactBlock(Box::new(cb.clone())))
            .await;
    }

    fn outputs(&self) -> Vec<Output> {
        self.outputs.lock().unwrap().clone()
    }

    fn proposals(&self) -> Vec<(Proposal, String)> {
        self.outputs()
            .into_iter()
            .filter_map(|o| match o {
                Output::Proposal { proposal, from } => Some((proposal, from)),
                Output::Part { .. } => None,
            })
            .collect()
    }

    /// The indexes of the parts handed to consensus, in order.
    fn parts(&self) -> Vec<u32> {
        self.outputs()
            .into_iter()
            .filter_map(|o| match o {
                Output::Part { part, .. } => Some(part.index),
                Output::Proposal { .. } => None,
            })
            .collect()
    }

    /// What the peer got since the last call.
    fn take_received(&self) -> Vec<(u8, Message)> {
        std::mem::take(&mut *self.hostile.got.lock().unwrap())
    }

    async fn wait_disconnected(&self) {
        wait_for(|| self.node.peers().is_empty()).await;
    }

    fn stop(&self) {
        self.node.stop();
        self.peer_switch.stop();
    }
}

/// A compact block signed by the proposer is handed to consensus once,
/// with its sender. Parts that match its hashes are accepted, and when
/// half of the combined parts are there the node rebuilds the rest.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_signed_compact_block_and_its_parts_reach_consensus() {
    let p = pair().await;
    let cb = compact_block(|_| {});
    p.send_block_and_wait(&cb).await;
    p.send_block(&cb).await;
    p.send(DATA_CHANNEL, &Message::RecoveryPart(recovery_part(0)))
        .await;
    p.send(DATA_CHANNEL, &Message::RecoveryPart(recovery_part(0)))
        .await;
    wait_for(|| p.parts() == vec![0]).await;
    assert_eq!(
        p.proposals(),
        vec![(cb.proposal.clone(), p.peer_switch.node_id().to_string())],
        "one proposal, from the peer that sent it"
    );
    let (original, _, _) = block();
    match &p.outputs()[1] {
        Output::Part {
            height,
            round,
            part,
        } => {
            assert_eq!((*height, *round), (HEIGHT, ROUND));
            assert_eq!(*part, original.get_part(0).unwrap());
        }
        other @ Output::Proposal { .. } => panic!("{other:?}"),
    }

    // Three parity parts: with the one original part, half of the eight.
    for index in [PARTS, PARTS + 1, PARTS + 3] {
        p.send(DATA_CHANNEL, &Message::RecoveryPart(recovery_part(index)))
            .await;
    }
    wait_for(|| p.parts().len() == PARTS as usize).await;
    let mut parts = p.parts();
    parts.sort_unstable();
    assert_eq!(parts, vec![0, 1, 2, 3]);
    for o in p.outputs() {
        if let Output::Part { part, .. } = o {
            assert_eq!(part, original.get_part(part.index as usize).unwrap());
        }
    }
    assert!(p.reactor.cached_parts(HEIGHT, ROUND).unwrap().is_full());
    let (proposal, held) = p.reactor.get_proposal(HEIGHT, ROUND).unwrap();
    assert_eq!(proposal, cb.proposal);
    assert!(held.is_complete());
    assert_eq!(held.header(), original.header());
    assert_eq!(p.proposals().len(), 1);
    p.stop();
}

/// A compact block that fails a check is not handed to consensus. The
/// node keeps working: the proposer's block is accepted afterwards.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn compact_blocks_that_fail_a_check_do_not_reach_consensus() {
    let p = pair().await;
    let other = key(66);
    let rejected: Vec<(&str, CompactBlock)> = vec![
        (
            "a past height",
            compact_block(|cb| cb.proposal.height = HEIGHT - 1),
        ),
        (
            "another round",
            compact_block(|cb| cb.proposal.round = ROUND - 1),
        ),
        (
            "a last part longer than a part",
            compact_block(|cb| cb.last_len = BLOCK_PART_SIZE_BYTES + 1),
        ),
        (
            "a POL round that is not before the round",
            compact_block(|cb| cb.proposal.pol_round = ROUND),
        ),
        (
            "a proposal signed by another key",
            compact_block_signed_by(|_| {}, &other, &proposer()),
        ),
        (
            "a compact block signed by another key",
            compact_block_signed_by(|_| {}, &proposer(), &other),
        ),
        ("a block ID that the proposer did not sign", {
            let mut cb = compact_block(|_| {});
            cb.proposal.block_id.hash = vec![5; 32];
            cb
        }),
        ("a part count that the proposer did not sign", {
            let mut cb = compact_block(|_| {});
            cb.last_len -= 1;
            cb
        }),
    ];
    for (_, cb) in &rejected {
        p.send_block(cb).await;
    }
    // The data channel keeps the order: when the good block is through,
    // the others were handled before it.
    let good = compact_block(|cb| cb.proposal.pol_round = 0);
    p.send_block(&good).await;
    wait_for(|| !p.proposals().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        p.proposals(),
        vec![(good.proposal.clone(), p.peer_switch.node_id().to_string())]
    );
    assert_eq!(p.node.peers().len(), 1);
    for (name, cb) in rejected {
        assert_ne!(cb.proposal, good.proposal, "{name}");
    }
    p.stop();
}

/// A block with more parts than the block size limit allows is refused
/// while the limit holds. The limit follows the consensus params.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_compact_block_over_the_block_size_limit_waits_for_the_limit() {
    let p = pair_with(|r| r.set_block_max_bytes(2 * i64::from(BLOCK_PART_SIZE_BYTES))).await;
    let cb = compact_block(|_| {});
    p.send_block(&cb).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(p.outputs().is_empty(), "four parts where two are allowed");
    // A higher limit and a new look at what the peer sent.
    p.reactor.set_block_max_bytes(-1);
    p.reactor
        .set_consensus_state(HEIGHT, ROUND, &pub_key(&proposer()));
    wait_for(|| !p.proposals().is_empty()).await;
    assert_eq!(p.proposals()[0].0, cb.proposal);
    p.stop();
}

/// A compact block for a later round is kept, not passed on. When the
/// node enters that round (with the same proposer here), it is checked
/// and handed to consensus.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_compact_block_for_a_later_round_waits_for_that_round() {
    let p = pair().await;
    let later = compact_block(|cb| cb.proposal.round = ROUND + 1);
    let forged = compact_block_signed_by(|cb| cb.proposal.round = ROUND + 1, &key(66), &key(66));
    p.send_block(&later).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(p.outputs().is_empty());
    p.reactor
        .set_consensus_state(HEIGHT, ROUND + 1, &pub_key(&proposer()));
    wait_for(|| !p.proposals().is_empty()).await;
    assert_eq!(p.proposals()[0].0, later.proposal);
    p.stop();

    // The same with a block that the proposer of that round did not sign.
    let p = pair().await;
    p.send_block(&forged).await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    p.reactor
        .set_consensus_state(HEIGHT, ROUND + 1, &pub_key(&proposer()));
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(p.outputs().is_empty());
    p.stop();
}

/// The proposer's signature covers the part hashes. If they do not give
/// the part-set root of the proposal or the parity root, the block is
/// inconsistent: nothing reaches consensus and the sender is
/// disconnected.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn part_hashes_that_do_not_match_the_roots_disconnect_the_sender() {
    type Change = fn(&mut CompactBlock);
    let cases: [(&str, Change); 3] = [
        ("an original part hash", |cb| {
            cb.parts_hashes[1] = vec![9; 32];
        }),
        ("a parity part hash", |cb| {
            cb.parts_hashes[PARTS as usize + 2] = vec![9; 32];
        }),
        ("the parity root", |cb| {
            cb.bp_hash = vec![9; 32];
        }),
    ];
    for (name, change) in cases {
        let p = pair().await;
        p.send_block(&compact_block(change)).await;
        tokio::time::timeout(Duration::from_secs(5), p.wait_disconnected())
            .await
            .unwrap_or_else(|_| panic!("still connected after {name}"));
        assert!(p.outputs().is_empty(), "{name}");
        p.stop();
    }
}

/// A part must hash to its entry in the compact block. Other data, an
/// index outside the block, and a part for another round are dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parts_that_do_not_match_the_compact_block_are_dropped() {
    let p = pair().await;
    p.send_block_and_wait(&compact_block(|_| {})).await;
    let mut forged = recovery_part(1);
    forged.data[100] ^= 1;
    // The data of another part of the same size.
    let mut swapped = recovery_part(2);
    swapped.data = part_bytes(0);
    let mut outside = recovery_part(0);
    outside.index = 2 * PARTS;
    let mut other_round = recovery_part(3);
    other_round.round = ROUND + 1;
    let mut other_height = recovery_part(3);
    other_height.height = HEIGHT + 1;
    for bad in [forged, swapped, outside, other_round, other_height] {
        p.send(DATA_CHANNEL, &Message::RecoveryPart(bad)).await;
    }
    p.send(DATA_CHANNEL, &Message::RecoveryPart(recovery_part(1)))
        .await;
    wait_for(|| !p.parts().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(p.parts(), vec![1]);
    // The part that reached consensus is the real one, not the forged
    // one that came first.
    let (original, _, _) = block();
    assert!(p.outputs().contains(&Output::Part {
        height: HEIGHT,
        round: ROUND,
        part: original.get_part(1).unwrap(),
    }));
    assert_eq!(
        p.reactor
            .cached_parts(HEIGHT, ROUND)
            .unwrap()
            .true_indices(),
        vec![1]
    );
    p.stop();
}

/// An in-memory signer for the node's own proposal.
struct Signer(Key);

impl privval::PrivValidator for Signer {
    fn pub_key(&self) -> privval::Result<PubKey> {
        Ok(pub_key(&self.0))
    }
    fn sign_vote(&mut self, _: &str, _: &mut ctypes::proto::types::Vote) -> privval::Result<()> {
        unreachable!()
    }
    fn sign_proposal(
        &mut self,
        _: &str,
        _: &mut ctypes::proto::types::Proposal,
    ) -> privval::Result<()> {
        unreachable!()
    }
    fn sign_raw_bytes(
        &self,
        chain_id: &str,
        unique_id: &str,
        raw: &[u8],
    ) -> privval::Result<Vec<u8>> {
        let bytes =
            ctypes::canonical::raw_bytes_message_sign_bytes(chain_id, unique_id, raw).unwrap();
        Ok(sign(&self.0, &bytes))
    }
}

fn want(indexes: &[usize], size: usize, missing: i32, prove: bool) -> Message {
    let mut parts = BitArray::new(size);
    for i in indexes {
        parts.set(*i, true);
    }
    Message::WantParts(WantParts {
        parts,
        height: HEIGHT,
        round: ROUND,
        prove,
        missing_parts_count: missing,
    })
}

/// The node proposed the block itself. A new peer gets the signed
/// compact block, and then the parts it asks for: not more than it says
/// it is missing, and nothing for a request of the wrong size.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proposer_serves_its_compact_block_and_the_parts_a_peer_wants() {
    let (original, _, _) = block();
    let mut proposal = compact_block(|_| {}).proposal;
    proposal.signature = sign(&proposer(), &proposal.sign_bytes(CHAIN_ID).unwrap());
    let own = proposal.clone();
    let parts = original.clone();
    let p = pair_with(move |r| {
        r.propose_block(&own, &parts, Vec::new(), &Signer(proposer()))
            .unwrap();
    })
    .await;

    wait_for(|| !p.hostile.got.lock().unwrap().is_empty()).await;
    let got = p.take_received();
    let (ch, Message::CompactBlock(cb)) = &got[0] else {
        panic!("{:?}", got[0]);
    };
    assert_eq!(*ch, DATA_CHANNEL);
    assert_eq!(**cb, compact_block(|_| {}), "the block the proposer signs");
    assert!(
        p.outputs().is_empty(),
        "the node's own block is not an input"
    );

    let full = 2 * PARTS as usize;
    // A request of the wrong size, then one that asks for three parts and
    // is missing one, then one for two parts with proofs.
    p.send(WANT_CHANNEL, &want(&[0, 1], PARTS as usize, 2, false))
        .await;
    p.send(WANT_CHANNEL, &want(&[1, 2, 6], full, 1, false))
        .await;
    wait_for(|| p.hostile.got.lock().unwrap().len() == 1).await;
    p.send(WANT_CHANNEL, &want(&[0, 5], full, 2, true)).await;
    wait_for(|| p.hostile.got.lock().unwrap().len() == 3).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let served: Vec<RecoveryPart> = p
        .take_received()
        .into_iter()
        .map(|(ch, m)| match m {
            Message::RecoveryPart(r) => {
                assert_eq!(ch, DATA_CHANNEL);
                r
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(served.len(), 3);
    assert!([1, 2, 6].contains(&served[0].index));
    assert!(served[0].proof.is_none());
    let mut proved: Vec<u32> = served[1..].iter().map(|r| r.index).collect();
    proved.sort_unstable();
    assert_eq!(proved, vec![0, 5]);
    for r in &served {
        assert_eq!((r.height, r.round), (HEIGHT, ROUND));
        assert_eq!(r.data, part_bytes(r.index), "part {}", r.index);
    }
    for r in &served[1..] {
        let proof = r.proof.as_ref().unwrap();
        assert_eq!(proof.leaf_hash, cb.parts_hashes[r.index as usize]);
    }
    p.stop();
}

/// A message that does not decode or fails its own checks disconnects
/// the sender.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_messages_disconnect_the_sender() {
    let wrap = |sum: pp::message::Sum| pp::Message { sum: Some(sum) }.encode_to_vec();
    let hash = vec![1u8; 32];
    let mut short_hashes = compact_block(|_| {}).to_proto();
    short_hashes.parts_hashes.pop();
    let mut overlapping = compact_block(|_| {}).to_proto();
    overlapping.blobs = vec![
        pp::TxMetaData {
            hash: hash.clone(),
            start: 0,
            end: 10,
        },
        pp::TxMetaData {
            hash: hash.clone(),
            start: 9,
            end: 20,
        },
    ];
    let mut no_signature = compact_block(|_| {}).to_proto();
    no_signature.proposal.as_mut().unwrap().signature.clear();
    let mut empty_range = compact_block(|_| {}).to_proto();
    empty_range.blobs = vec![pp::TxMetaData {
        hash: hash.clone(),
        start: 10,
        end: 10,
    }];
    let mut short_tx_hash = compact_block(|_| {}).to_proto();
    short_tx_hash.blobs = vec![pp::TxMetaData {
        hash: vec![1; 31],
        start: 0,
        end: 10,
    }];
    let mut short_parity_root = compact_block(|_| {}).to_proto();
    short_parity_root.bp_hash = vec![1; 31];
    let mut long_signature = compact_block(|_| {}).to_proto();
    // One byte over `MaxSignatureSize` (64, or 3,309 with `mldsa65-consensus`).
    long_signature.signature = vec![1; ctypes::commit::MAX_SIGNATURE_SIZE + 1];
    let mut short_part_hash = compact_block(|_| {}).to_proto();
    short_part_hash.parts_hashes[0] = vec![1; 31];
    let wrong_leaf = {
        let (original, _, _) = block();
        let mut r = recovery_part(0).to_proto();
        r.proof = Some(original.get_part(1).unwrap().proof.to_proto());
        r
    };
    let cases: Vec<(&str, u8, Vec<u8>)> = vec![
        ("bytes that do not decode", DATA_CHANNEL, vec![0xff; 12]),
        ("an empty message", WANT_CHANNEL, Vec::new()),
        (
            "a compact block with a missing part hash",
            DATA_CHANNEL,
            wrap(pp::message::Sum::CompactBlock(short_hashes)),
        ),
        (
            "a compact block with overlapping tx ranges",
            DATA_CHANNEL,
            wrap(pp::message::Sum::CompactBlock(overlapping)),
        ),
        (
            "a compact block whose proposal has no signature",
            DATA_CHANNEL,
            wrap(pp::message::Sum::CompactBlock(no_signature)),
        ),
        (
            "a compact block with an empty tx range",
            DATA_CHANNEL,
            wrap(pp::message::Sum::CompactBlock(empty_range)),
        ),
        (
            "a compact block with a short tx hash",
            DATA_CHANNEL,
            wrap(pp::message::Sum::CompactBlock(short_tx_hash)),
        ),
        (
            "a compact block with a short parity root",
            DATA_CHANNEL,
            wrap(pp::message::Sum::CompactBlock(short_parity_root)),
        ),
        (
            "a compact block with a signature over MaxSignatureSize",
            DATA_CHANNEL,
            wrap(pp::message::Sum::CompactBlock(long_signature)),
        ),
        (
            "a compact block with a short part hash",
            DATA_CHANNEL,
            wrap(pp::message::Sum::CompactBlock(short_part_hash)),
        ),
        (
            "haves without parts",
            DATA_CHANNEL,
            wrap(pp::message::Sum::HaveParts(pp::HaveParts {
                height: HEIGHT,
                round: ROUND,
                parts: vec![],
            })),
        ),
        (
            "haves with a short hash",
            DATA_CHANNEL,
            wrap(pp::message::Sum::HaveParts(pp::HaveParts {
                height: HEIGHT,
                round: ROUND,
                parts: vec![pp::PartMetaData {
                    index: 0,
                    hash: vec![1; 31],
                }],
            })),
        ),
        (
            "wants that miss nothing",
            WANT_CHANNEL,
            want(&[0], 8, 0, false).encode(),
        ),
        (
            "wants that miss more parts than they ask for",
            WANT_CHANNEL,
            want(&[0], 8, 9, false).encode(),
        ),
        (
            "wants for a negative height",
            WANT_CHANNEL,
            Message::WantParts(WantParts {
                parts: BitArray::new(8),
                height: -1,
                round: ROUND,
                prove: true,
                missing_parts_count: 1,
            })
            .encode(),
        ),
        (
            "wants for a negative round",
            WANT_CHANNEL,
            Message::WantParts(WantParts {
                parts: BitArray::new(8),
                height: HEIGHT,
                round: -2,
                prove: true,
                missing_parts_count: 1,
            })
            .encode(),
        ),
        (
            "a part without data",
            DATA_CHANNEL,
            wrap(pp::message::Sum::RecoveryPart(pp::RecoveryPart {
                height: HEIGHT,
                round: ROUND,
                index: 0,
                data: vec![],
                proof: None,
            })),
        ),
        (
            "a part with the proof of another part",
            DATA_CHANNEL,
            wrap(pp::message::Sum::RecoveryPart(wrong_leaf)),
        ),
    ];
    for (name, ch, bytes) in cases {
        let p = pair().await;
        assert!(p.to_node.send(ch, bytes).await, "{name}");
        tokio::time::timeout(Duration::from_secs(5), p.wait_disconnected())
            .await
            .unwrap_or_else(|_| panic!("still connected after {name}"));
        assert!(p.outputs().is_empty(), "{name}");
        p.stop();
    }
}

/// Haves for parts that are not in the compact block (a wrong hash, an
/// index outside the block) make the node ask for nothing. Haves that
/// match make it ask the peer for those parts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_node_asks_only_for_parts_that_match_the_compact_block() {
    let p = pair().await;
    let cb = compact_block(|_| {});
    p.send_block(&cb).await;
    wait_for(|| !p.proposals().is_empty()).await;
    let haves = |parts: Vec<PartMetaData>| {
        Message::HaveParts(HaveParts {
            height: HEIGHT,
            round: ROUND,
            parts,
        })
    };
    p.send(
        DATA_CHANNEL,
        &haves(vec![PartMetaData {
            index: 2,
            hash: vec![7; 32],
        }]),
    )
    .await;
    p.send(
        DATA_CHANNEL,
        &haves(vec![PartMetaData {
            index: 2 * PARTS,
            hash: cb.parts_hashes[0].clone(),
        }]),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(400)).await;
    assert!(
        p.take_received()
            .iter()
            .all(|(_, m)| !matches!(m, Message::WantParts(_))),
        "no request for parts the block does not have"
    );

    p.send(
        DATA_CHANNEL,
        &haves(vec![
            PartMetaData {
                index: 2,
                hash: cb.parts_hashes[2].clone(),
            },
            PartMetaData {
                index: 5,
                hash: cb.parts_hashes[5].clone(),
            },
        ]),
    )
    .await;
    wait_for(|| {
        p.hostile
            .got
            .lock()
            .unwrap()
            .iter()
            .any(|(_, m)| matches!(m, Message::WantParts(_)))
    })
    .await;
    let wanted: Vec<usize> = p
        .take_received()
        .into_iter()
        .filter_map(|(ch, m)| match m {
            Message::WantParts(w) => {
                assert_eq!(ch, WANT_CHANNEL);
                assert_eq!((w.height, w.round), (HEIGHT, ROUND));
                assert_eq!(w.parts.size(), 2 * PARTS as usize);
                Some(w.parts.true_indices())
            }
            _ => None,
        })
        .flatten()
        .collect();
    assert!(!wanted.is_empty());
    assert!(wanted.iter().all(|i| [2, 5].contains(i)), "{wanted:?}");
    p.stop();
}

/// A mempool with one transaction under one key.
#[derive(Debug)]
struct OneTx {
    key: [u8; 32],
    tx: Vec<u8>,
}

impl propagation::Mempool for OneTx {
    fn get_tx_by_key(&self, key: &[u8; 32]) -> Option<Vec<u8>> {
        (*key == self.key).then(|| self.tx.clone())
    }
}

const TX_KEY: [u8; 32] = [3; 32];

fn big_tx() -> Vec<u8> {
    (0..200_000usize)
        .map(|i| u8::try_from(i % 239).unwrap())
        .collect()
}

/// A block whose data is one transaction, as the proposer encodes it,
/// and its signed compact block. `blob` says where the transaction is in
/// the block; `honest_blob()` is the truth.
fn tx_block(blob: TxMetaData) -> (CompactBlock, PartSet) {
    let wrapped = ctypes::proto::mempool::Txs {
        txs: vec![big_tx()],
    }
    .encode_to_vec();
    let original = PartSet::from_data(&wrapped, BLOCK_PART_SIZE_BYTES).unwrap();
    let (parity, last_len) =
        propagation::erasure::encode(&original, BLOCK_PART_SIZE_BYTES).unwrap();
    let mut parts_hashes = Vec::new();
    for set in [&original, &parity] {
        for i in 0..set.total() as usize {
            parts_hashes.push(set.get_part(i).unwrap().proof.leaf_hash);
        }
    }
    let cb = compact_block(|cb| {
        cb.bp_hash = parity.hash().to_vec();
        cb.last_len = u32::try_from(last_len).unwrap();
        cb.parts_hashes = parts_hashes;
        cb.proposal.block_id.part_set_header = original.header();
        cb.blobs = vec![blob];
    });
    (cb, original)
}

fn honest_blob() -> TxMetaData {
    let wrapped_len = ctypes::proto::mempool::Txs {
        txs: vec![big_tx()],
    }
    .encoded_len();
    TxMetaData {
        hash: TX_KEY.to_vec(),
        start: 0,
        end: u32::try_from(wrapped_len).unwrap(),
    }
}

/// The compact block says where each transaction is in the block. The
/// node builds the parts it can from its own mempool, so they need not
/// travel. Each built part must still match its hash in the compact
/// block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parts_are_rebuilt_from_the_mempool_only_when_they_match() {
    let mempool = || -> Arc<dyn propagation::Mempool> {
        Arc::new(OneTx {
            key: TX_KEY,
            tx: big_tx(),
        })
    };

    // The truth: every part comes from the mempool.
    let (cb, original) = tx_block(honest_blob());
    let total = original.total();
    assert!(total > 1);
    let p = pair_with_mempool(mempool(), |_| {}).await;
    p.send_block(&cb).await;
    wait_for(|| p.parts().len() == total as usize).await;
    assert_eq!(p.proposals().len(), 1);
    for o in p.outputs() {
        if let Output::Part { part, .. } = o {
            assert_eq!(part, original.get_part(part.index as usize).unwrap());
        }
    }
    assert!(
        p.reactor
            .get_proposal(HEIGHT, ROUND)
            .unwrap()
            .1
            .is_complete()
    );
    p.stop();

    // A proposer that lies about the position: the parts built from the
    // mempool do not match the hashes and are not used. The right parts
    // from a peer are still accepted.
    let mut shifted = honest_blob();
    shifted.start += 1;
    shifted.end += 1;
    let (cb, original) = tx_block(shifted);
    let p = pair_with_mempool(mempool(), |_| {}).await;
    p.send_block(&cb).await;
    wait_for(|| !p.proposals().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(p.parts(), Vec::<u32>::new());
    let first = original.get_part(0).unwrap();
    p.send(
        DATA_CHANNEL,
        &Message::RecoveryPart(RecoveryPart {
            height: HEIGHT,
            round: ROUND,
            index: 0,
            data: first.bytes.clone(),
            proof: None,
        }),
    )
    .await;
    wait_for(|| p.parts() == vec![0]).await;
    p.stop();

    // Another transaction under that key in the mempool.
    let (cb, _) = tx_block(honest_blob());
    let mut other = big_tx();
    other[1000] ^= 1;
    let p = pair_with_mempool(
        Arc::new(OneTx {
            key: TX_KEY,
            tx: other,
        }),
        |_| {},
    )
    .await;
    p.send_block(&cb).await;
    wait_for(|| !p.proposals().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    // Only the part with the changed byte is missing.
    let mut built = p.parts();
    built.sort_unstable();
    assert_eq!(built, (1..total).collect::<Vec<u32>>());
    p.stop();
}

/// Catch-up: consensus saw a commit for a block that the node does not
/// have, and gives the reactor the part-set header. There is no compact
/// block, so the node asks peers for the parts with proofs, and each
/// part must prove itself against that header.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_that_catches_up_accepts_only_parts_proven_against_the_commit() {
    // The stand-in for the consensus peer state says the peer is at
    // height 1, so the node asks it for a block at height 2.
    const BEHIND: i64 = 2;
    let (original, _, _) = block();
    let p = pair().await;
    p.reactor.add_commitment(BEHIND, 0, &original.header());

    wait_for(|| {
        p.hostile
            .got
            .lock()
            .unwrap()
            .iter()
            .any(|(_, m)| matches!(m, Message::WantParts(_)))
    })
    .await;
    let asked: Vec<WantParts> = p
        .take_received()
        .into_iter()
        .filter_map(|(ch, m)| match m {
            Message::WantParts(w) => {
                assert_eq!(ch, WANT_CHANNEL);
                Some(w)
            }
            _ => None,
        })
        .collect();
    let w = &asked[0];
    assert!(w.prove, "a catch-up request asks for proofs");
    assert_eq!((w.height, w.round), (BEHIND, 0));
    assert_eq!(w.parts.true_indices(), vec![0, 1, 2, 3]);
    assert_eq!(w.missing_parts_count, i32::try_from(PARTS).unwrap());

    let proven = |set: &PartSet, index: u32| {
        let part = set.get_part(index as usize).unwrap();
        Message::RecoveryPart(RecoveryPart {
            height: BEHIND,
            round: 0,
            index,
            data: part.bytes,
            proof: Some(part.proof),
        })
    };
    // No proof: the part cannot be checked.
    let mut unproven = recovery_part(0);
    unproven.height = BEHIND;
    unproven.round = 0;
    p.send(DATA_CHANNEL, &Message::RecoveryPart(unproven)).await;
    // A part of another block, with a proof that is right for that
    // block.
    let other_data: Vec<u8> = vec![7; 4 * BLOCK_PART_SIZE_BYTES as usize];
    let other = PartSet::from_data(&other_data, BLOCK_PART_SIZE_BYTES).unwrap();
    p.send(DATA_CHANNEL, &proven(&other, 2)).await;
    // The right part.
    p.send(DATA_CHANNEL, &proven(&original, 1)).await;
    wait_for(|| !p.parts().is_empty()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(p.parts(), vec![1]);

    for index in [0, 2, 3] {
        p.send(DATA_CHANNEL, &proven(&original, index)).await;
    }
    wait_for(|| p.parts().len() == PARTS as usize).await;
    for o in p.outputs() {
        match o {
            Output::Part {
                height,
                round,
                part,
            } => {
                assert_eq!((height, round), (BEHIND, 0));
                assert_eq!(part, original.get_part(part.index as usize).unwrap());
            }
            other @ Output::Proposal { .. } => panic!("{other:?}"),
        }
    }
    assert_eq!(
        p.reactor.cached_parts(BEHIND, 0).unwrap().true_indices(),
        vec![0, 1, 2, 3]
    );
    p.stop();
}

/// A proposer can sign a compact block whose parity parts do not encode
/// its block. Each parity part then matches its signed hash, but what
/// they decode to is not the block. The node must not hand such data to
/// consensus, and must still take the real parts.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parity_parts_that_do_not_encode_the_block_give_no_block_data() {
    let (original, _, _) = block();
    // The parity parts of another block of the same shape.
    let len = (PARTS as usize - 1) * BLOCK_PART_SIZE_BYTES as usize + 1000;
    let other = PartSet::from_data(&vec![0x5a; len], BLOCK_PART_SIZE_BYTES).unwrap();
    let (wrong_parity, _) = propagation::erasure::encode(&other, BLOCK_PART_SIZE_BYTES).unwrap();
    let cb = compact_block(|cb| {
        cb.bp_hash = wrong_parity.hash().to_vec();
        for i in 0..PARTS as usize {
            cb.parts_hashes[PARTS as usize + i] = wrong_parity.get_part(i).unwrap().proof.leaf_hash;
        }
    });
    let p = pair().await;
    p.send_block_and_wait(&cb).await;
    p.send(DATA_CHANNEL, &Message::RecoveryPart(recovery_part(0)))
        .await;
    for i in [0, 1, 3] {
        p.send(
            DATA_CHANNEL,
            &Message::RecoveryPart(RecoveryPart {
                height: HEIGHT,
                round: ROUND,
                index: PARTS + i,
                data: wrong_parity.get_part(i as usize).unwrap().bytes,
                proof: None,
            }),
        )
        .await;
    }
    // The node has half of the parts now and tries to decode. The decode
    // fails, and the node drops the parity parts.
    wait_for(|| {
        p.reactor
            .cached_parts(HEIGHT, ROUND)
            .is_some_and(|b| b.true_indices() == vec![0])
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(p.parts(), vec![0], "only the part that was sent");
    // Incomplete: not a complete block (#1059, asked for every part).
    assert!(
        !p.reactor
            .has_complete_block(HEIGHT, ROUND, &original.header())
    );

    for index in 1..PARTS {
        p.send(DATA_CHANNEL, &Message::RecoveryPart(recovery_part(index)))
            .await;
    }
    wait_for(|| p.parts().len() == PARTS as usize).await;
    for o in p.outputs() {
        if let Output::Part { part, .. } = o {
            assert_eq!(part, original.get_part(part.index as usize).unwrap());
        }
    }
    let (_, held) = p.reactor.get_proposal(HEIGHT, ROUND).unwrap();
    assert!(held.is_complete());
    assert_eq!(held.header(), original.header());
    // `has_complete_block` agrees, for this header and round only.
    assert!(
        p.reactor
            .has_complete_block(HEIGHT, ROUND, &original.header())
    );
    let other = PartSetHeader {
        total: original.header().total,
        hash: vec![0xa5; 32],
    };
    assert!(!p.reactor.has_complete_block(HEIGHT, ROUND, &other));
    assert!(
        !p.reactor
            .has_complete_block(HEIGHT, ROUND + 1, &original.header())
    );
    p.stop();
}

/// A compact block of `block()` at `height` whose parity parts are those
/// of another block of the same shape, and those parity parts.
fn compact_block_with_wrong_parity(height: i64) -> (CompactBlock, PartSet) {
    let len = (PARTS as usize - 1) * BLOCK_PART_SIZE_BYTES as usize + 1000;
    let other = PartSet::from_data(&vec![0x5a; len], BLOCK_PART_SIZE_BYTES).unwrap();
    let (wrong_parity, _) = propagation::erasure::encode(&other, BLOCK_PART_SIZE_BYTES).unwrap();
    let cb = compact_block(|cb| {
        cb.proposal.height = height;
        cb.bp_hash = wrong_parity.hash().to_vec();
        for i in 0..PARTS as usize {
            cb.parts_hashes[PARTS as usize + i] = wrong_parity.get_part(i).unwrap().proof.leaf_hash;
        }
    });
    (cb, wrong_parity)
}

fn wrong_parity_part(height: i64, parity: &PartSet, i: u32) -> Message {
    Message::RecoveryPart(RecoveryPart {
        height,
        round: ROUND,
        index: PARTS + i,
        data: parity.get_part(i as usize).unwrap().bytes,
        proof: None,
    })
}

/// The `WantParts` the peer got since the last call.
fn take_wants(p: &Pair) -> Vec<WantParts> {
    p.take_received()
        .into_iter()
        .filter_map(|(_, m)| match m {
            Message::WantParts(w) => Some(w),
            _ => None,
        })
        .collect()
}

/// Waits up to `tries` times 25 ms for a `WantParts` that `pick` accepts.
async fn wait_for_want(
    p: &Pair,
    tries: usize,
    pick: impl Fn(&WantParts) -> bool,
) -> Option<WantParts> {
    for _ in 0..tries {
        if let Some(w) = take_wants(p).into_iter().find(|w| pick(w)) {
            return Some(w);
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    None
}

/// When the parity parts of a compact block do not encode its block, the
/// decode fails once the node holds enough of them. The node must then
/// drop the parity parts, take no more of them, and get the block from
/// its original parts: it asks for the originals a peer announces and
/// completes the block when they arrive (celestia-core v0.42.11
/// `FallBackToOriginals`, `TakesPart`). Before, the node kept the parity
/// parts, counted the block as needing no more parts and asked nobody.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_failed_decode_falls_back_to_the_original_parts() {
    let (original, _, _) = block();
    let (cb, wrong_parity) = compact_block_with_wrong_parity(HEIGHT);
    let p = pair().await;
    p.send_block_and_wait(&cb).await;
    for i in 0..PARTS {
        p.send(DATA_CHANNEL, &wrong_parity_part(HEIGHT, &wrong_parity, i))
            .await;
    }
    // A peer that has the block announces every original part.
    let haves = (0..PARTS)
        .map(|index| PartMetaData {
            index,
            hash: cb.parts_hashes[index as usize].clone(),
        })
        .collect();
    p.send(
        DATA_CHANNEL,
        &Message::HaveParts(HaveParts {
            height: HEIGHT,
            round: ROUND,
            parts: haves,
        }),
    )
    .await;
    let w = wait_for_want(&p, 80, |_| true)
        .await
        .expect("no request for the original parts after the failed decode");
    assert_eq!((w.height, w.round), (HEIGHT, ROUND));
    // The peer's share of the four missing originals (#1027 item 14); it
    // is asked for the rest as its parts arrive.
    assert_eq!(w.parts.true_indices(), vec![0, 1]);
    assert_eq!(w.missing_parts_count, i32::try_from(PARTS).unwrap());
    assert!(p.parts().is_empty(), "no block data from the parity parts");
    assert!(
        p.reactor
            .cached_parts(HEIGHT, ROUND)
            .unwrap()
            .true_indices()
            .is_empty(),
        "the parity parts are dropped"
    );

    // A parity part and an announcement of one are not taken any more.
    p.send(DATA_CHANNEL, &wrong_parity_part(HEIGHT, &wrong_parity, 0))
        .await;
    p.send(
        DATA_CHANNEL,
        &Message::HaveParts(HaveParts {
            height: HEIGHT,
            round: ROUND,
            parts: vec![PartMetaData {
                index: PARTS + 1,
                hash: cb.parts_hashes[PARTS as usize + 1].clone(),
            }],
        }),
    )
    .await;
    p.send(DATA_CHANNEL, &Message::RecoveryPart(recovery_part(0)))
        .await;
    wait_for(|| p.parts() == vec![0]).await;
    assert_eq!(
        p.reactor
            .cached_parts(HEIGHT, ROUND)
            .unwrap()
            .true_indices(),
        vec![0]
    );
    let later = take_wants(&p);
    assert!(
        later
            .iter()
            .all(|w| w.parts.true_indices().iter().all(|&i| i < PARTS as usize)),
        "a parity part was requested: {later:?}"
    );

    for index in 1..PARTS {
        p.send(DATA_CHANNEL, &Message::RecoveryPart(recovery_part(index)))
            .await;
    }
    wait_for(|| p.parts().len() == PARTS as usize).await;
    for o in p.outputs() {
        if let Output::Part { part, .. } = o {
            assert_eq!(part, original.get_part(part.index as usize).unwrap());
        }
    }
    let (_, held) = p.reactor.get_proposal(HEIGHT, ROUND).unwrap();
    assert!(held.is_complete());
    assert_eq!(held.header(), original.header());
    assert!(!p.reactor.is_catching_up());
    p.stop();
}

/// After a failed decode the catch-up retry asks for the missing original
/// parts with proofs, also when no peer announces them, and the block
/// completes when they arrive. A commitment for the same part-set header
/// keeps the entry, as in celestia-core v0.42.11. Before, the retry
/// counted the held parity parts as enough and asked for nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_catch_up_retry_after_a_failed_decode_asks_for_the_original_parts() {
    // The stand-in for the consensus peer state says the peer is at
    // height 1: the node asks it for parts up to height 2.
    const AT: i64 = 2;
    let (original, _, _) = block();
    let (cb, wrong_parity) = compact_block_with_wrong_parity(AT);
    let p = pair().await;
    p.reactor
        .set_consensus_state(AT, ROUND, &pub_key(&proposer()));
    p.send_block_and_wait(&cb).await;
    p.send(
        DATA_CHANNEL,
        &Message::RecoveryPart(RecoveryPart {
            height: AT,
            ..recovery_part(0)
        }),
    )
    .await;
    for i in [0, 1, 3] {
        p.send(DATA_CHANNEL, &wrong_parity_part(AT, &wrong_parity, i))
            .await;
    }
    // The decode fails: only the original part is left.
    wait_for(|| {
        p.reactor
            .cached_parts(AT, ROUND)
            .is_some_and(|b| b.true_indices() == vec![0])
    })
    .await;
    assert!(p.reactor.is_catching_up());

    // The network commits the block. The entry and its part stay.
    p.reactor.add_commitment(AT, ROUND, &original.header());
    assert_eq!(
        p.reactor.cached_parts(AT, ROUND).unwrap().true_indices(),
        vec![0]
    );

    // The retry runs every 2.5 s.
    let w = wait_for_want(&p, 240, |w| w.prove)
        .await
        .expect("no catch-up request for the original parts after the failed decode");
    assert_eq!((w.height, w.round), (AT, ROUND));
    assert_eq!(w.parts.true_indices(), vec![1, 2, 3]);
    assert_eq!(w.missing_parts_count, 3);

    for index in 1..PARTS {
        let part = original.get_part(index as usize).unwrap();
        p.send(
            DATA_CHANNEL,
            &Message::RecoveryPart(RecoveryPart {
                height: AT,
                round: ROUND,
                index,
                data: part.bytes,
                proof: Some(part.proof),
            }),
        )
        .await;
    }
    wait_for(|| p.parts().len() == PARTS as usize).await;
    let (_, held) = p.reactor.get_proposal(AT, ROUND).unwrap();
    assert!(held.is_complete());
    assert_eq!(held.header(), original.header());
    p.stop();
}

/// A block store with one committed block of several parts at `height`.
fn store_with_block(height: i64) -> (BlockStore, PartSet) {
    store_with_block_on(Arc::new(MemBackend::new()), height)
}

fn store_with_block_on(backend: Arc<dyn kvdb::KvBackend>, height: i64) -> (BlockStore, PartSet) {
    let store = BlockStore::new(backend).unwrap();
    let parts = save_test_block(&store, height);
    (store, parts)
}

/// Saves the test block of `height` to `store`; returns its parts.
fn save_test_block(store: &BlockStore, height: i64) -> PartSet {
    let (mut block, parts) = test_block(height);
    let seen = ctypes::Commit {
        height,
        ..ctypes::Commit::default()
    };
    store.save_block(&mut block, &parts, &seen).unwrap();
    parts
}

/// The test block of `height` (the same for every call) and its parts.
fn test_block(height: i64) -> (ctypes::Block, PartSet) {
    let data = ctypes::Data {
        txs: vec![ctypes::Tx(
            (0..150_000usize)
                .map(|i| u8::try_from(i % 233).unwrap())
                .collect(),
        )],
        ..ctypes::Data::default()
    };
    let last_commit = ctypes::Commit {
        height: height - 1,
        block_id: BlockId {
            hash: vec![1; 32],
            part_set_header: ctypes::PartSetHeader {
                total: 1,
                hash: vec![1; 32],
            },
        },
        signatures: vec![ctypes::CommitSig::absent()],
        ..ctypes::Commit::default()
    };
    let mut block = ctypes::Block::make(height, data, Some(last_commit), Vec::new());
    block.header.version.block = ctypes::header::BLOCK_PROTOCOL;
    block.header.chain_id = CHAIN_ID.into();
    block.header.proposer_address = vec![1; 20];
    let parts = block.make_part_set(BLOCK_PART_SIZE_BYTES).unwrap();
    assert!(parts.total() > 1);
    (block, parts)
}

/// A peer that is behind asks for a committed block. The node serves the
/// original parts from its block store with proofs against the block's
/// part-set header. A request without `prove`, for parity parts, or for
/// a height that the node does not have gets nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_serves_a_committed_block_with_proofs() {
    const COMMITTED: i64 = HEIGHT - 1;
    let (store, parts) = store_with_block(COMMITTED);
    let total = parts.total() as usize;
    let p = pair_on(store, Arc::new(EmptyMempool), |_| {}).await;
    let ask = |height: i64, indexes: Vec<usize>, prove: bool| {
        let mut bits = BitArray::new(2 * total);
        for i in &indexes {
            bits.set(*i, true);
        }
        Message::WantParts(WantParts {
            parts: bits,
            height,
            round: 0,
            prove,
            missing_parts_count: i32::try_from(total).unwrap(),
        })
    };
    let everything: Vec<usize> = (0..2 * total).collect();
    // Requests that get nothing.
    p.send(WANT_CHANNEL, &ask(COMMITTED, everything.clone(), false))
        .await;
    p.send(WANT_CHANNEL, &ask(COMMITTED - 1, everything.clone(), true))
        .await;
    p.send(
        WANT_CHANNEL,
        &ask(COMMITTED, (total..2 * total).collect(), true),
    )
    .await;
    // The request of a peer that catches up.
    p.send(WANT_CHANNEL, &ask(COMMITTED, everything, true))
        .await;
    wait_for(|| p.hostile.got.lock().unwrap().len() >= total).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let served: Vec<RecoveryPart> = p
        .take_received()
        .into_iter()
        .map(|(ch, m)| match m {
            Message::RecoveryPart(r) => {
                assert_eq!(ch, DATA_CHANNEL);
                r
            }
            other => panic!("{other:?}"),
        })
        .collect();
    let mut indexes: Vec<u32> = served.iter().map(|r| r.index).collect();
    indexes.sort_unstable();
    assert_eq!(
        indexes,
        (0..u32::try_from(total).unwrap()).collect::<Vec<u32>>(),
        "each original part once"
    );
    let header = parts.header();
    for r in served {
        assert_eq!((r.height, r.round), (COMMITTED, 0));
        let want = parts.get_part(r.index as usize).unwrap();
        assert_eq!(r.data, want.bytes);
        let proof = r.proof.expect("a proof for a catch-up part");
        proof.verify(Some(&header.hash), &r.data).unwrap();
        assert_eq!(proof, want.proof);
    }
    assert!(p.outputs().is_empty());
    p.stop();
}

/// #986: the node asked a peer for parts after its haves, but the peer
/// had already committed the height and moved on, so it dropped the
/// request (a request without proofs is only served for the peer's
/// current height). The node must ask that peer again, with proofs, once
/// the request is old (celestia-core v0.43 `ExpireRequests`). Before, the
/// node never asked the same peer for the same part again and stalled.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_dropped_request_is_asked_again_with_proofs() {
    // The stand-in for the consensus peer state says the peer is at
    // height 1: the node asks it for parts up to height 2.
    const AT: i64 = 2;
    let (original, _, _) = block();
    let p = pair().await;
    p.reactor
        .set_consensus_state(AT, ROUND, &pub_key(&proposer()));
    let cb = compact_block(|cb| cb.proposal.height = AT);
    p.send_block(&cb).await;
    wait_for(|| !p.proposals().is_empty()).await;
    let haves = (0..PARTS)
        .map(|index| PartMetaData {
            index,
            hash: cb.parts_hashes[index as usize].clone(),
        })
        .collect();
    p.send(
        DATA_CHANNEL,
        &Message::HaveParts(HaveParts {
            height: AT,
            round: ROUND,
            parts: haves,
        }),
    )
    .await;
    let wants = |p: &Pair| -> Vec<WantParts> {
        p.take_received()
            .into_iter()
            .filter_map(|(_, m)| match m {
                Message::WantParts(w) => Some(w),
                _ => None,
            })
            .collect()
    };
    // The first request, without proofs: the peer drops it.
    let mut asked = Vec::new();
    for _ in 0..40 {
        asked.extend(wants(&p));
        if !asked.is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    assert!(!asked.is_empty(), "no request after the haves");
    assert!(asked.iter().all(|w| !w.prove), "{asked:?}");

    // Retries run every 2.5 s; a request is old after 3.75 s. The first
    // live request was the peer's share (#1027 item 14): the retry asks
    // for the parts held back, then again for the dropped ones once their
    // requests are old.
    let mut retried: Vec<usize> = Vec::new();
    for _ in 0..60 {
        for w in wants(&p).into_iter().filter(|w| w.prove) {
            assert_eq!((w.height, w.round), (AT, ROUND));
            retried.extend(w.parts.true_indices());
        }
        retried.sort_unstable();
        retried.dedup();
        if retried == vec![0, 1, 2, 3] {
            break;
        }
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
    assert_eq!(
        retried,
        vec![0, 1, 2, 3],
        "the node never asked again for every dropped part"
    );

    for index in 0..PARTS {
        let part = original.get_part(index as usize).unwrap();
        p.send(
            DATA_CHANNEL,
            &Message::RecoveryPart(RecoveryPart {
                height: AT,
                round: ROUND,
                index,
                data: part.bytes,
                proof: Some(part.proof),
            }),
        )
        .await;
    }
    wait_for(|| p.parts().len() == PARTS as usize).await;
    p.stop();
}

/// A backend that counts the reads of block parts and of block metas.
#[derive(Debug, Default)]
struct CountingBackend {
    inner: MemBackend,
    part_reads: AtomicUsize,
    meta_reads: Mutex<Vec<Vec<u8>>>,
    /// Delay of each block-part read, in milliseconds (a slow disk).
    part_delay_ms: std::sync::atomic::AtomicU64,
}

impl kvdb::KvBackend for CountingBackend {
    fn get(&self, key: &[u8]) -> kvdb::Result<Option<Vec<u8>>> {
        if key.starts_with(b"P:") {
            self.part_reads.fetch_add(1, Ordering::SeqCst);
            let ms = self.part_delay_ms.load(Ordering::SeqCst);
            if ms > 0 {
                std::thread::sleep(Duration::from_millis(ms));
            }
        }
        if key.starts_with(b"H:") {
            self.meta_reads.lock().unwrap().push(key.to_vec());
        }
        self.inner.get(key)
    }
    fn range(
        &self,
        start: Option<&[u8]>,
        end: Option<&[u8]>,
        reverse: bool,
    ) -> kvdb::Result<kvdb::KvIter> {
        self.inner.range(start, end, reverse)
    }
    fn write(&self, batch: kvdb::WriteBatch) -> kvdb::Result<()> {
        self.inner.write(batch)
    }
    fn sync(&self) -> kvdb::Result<()> {
        self.inner.sync()
    }
}

/// A node with one committed block below its height, on a store that
/// counts reads.
struct Committed {
    p: Pair,
    backend: Arc<CountingBackend>,
    /// Original parts of the committed block.
    total: usize,
}

const COMMITTED: i64 = HEIGHT - 1;

impl Committed {
    async fn new(prepare: impl FnOnce(&Arc<Reactor>)) -> Self {
        let backend = Arc::new(CountingBackend::default());
        let (store, parts) = store_with_block_on(backend.clone(), COMMITTED);
        let p = pair_on(store, Arc::new(EmptyMempool), prepare).await;
        backend.part_reads.store(0, Ordering::SeqCst);
        Self {
            p,
            backend,
            total: parts.total() as usize,
        }
    }

    /// A catch-up request for the committed block.
    fn ask(&self, round: i32, indexes: &[usize], missing: usize) -> Message {
        let mut bits = BitArray::new(2 * self.total);
        for i in indexes {
            bits.set(*i, true);
        }
        Message::WantParts(WantParts {
            parts: bits,
            height: COMMITTED,
            round,
            prove: true,
            missing_parts_count: i32::try_from(missing).unwrap(),
        })
    }

    fn part_reads(&self) -> usize {
        self.backend.part_reads.load(Ordering::SeqCst)
    }

    /// Waits until the node has handled every request sent so far. The
    /// node handles its messages in order, so a last request for a height
    /// without a block marks the end: the node looks that height up.
    async fn wait_handled(&self) {
        const UNKNOWN: i64 = COMMITTED - 1;
        let mut end = self.ask(0, &[0], 1);
        if let Message::WantParts(w) = &mut end {
            w.height = UNKNOWN;
        }
        self.backend.meta_reads.lock().unwrap().clear();
        self.p.send(WANT_CHANNEL, &end).await;
        let key = format!("H:{UNKNOWN}").into_bytes();
        wait_for(|| self.backend.meta_reads.lock().unwrap().contains(&key)).await;
    }
}

/// A request for parts of a committed block reads from the block store
/// only the parts that it sends, not the whole block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_request_for_a_committed_block_reads_only_the_parts_it_sends() {
    let c = Committed::new(|_| {}).await;
    assert!(c.total > 2);
    for _ in 0..20 {
        c.p.send(WANT_CHANNEL, &c.ask(0, &[1], 1)).await;
    }
    c.wait_handled().await;
    assert_eq!(c.part_reads(), 20, "one read for each part sent");

    // A request that misses two parts gets two parts, whatever it asks for.
    let everything: Vec<usize> = (0..2 * c.total).collect();
    c.p.send(WANT_CHANNEL, &c.ask(0, &everything, 2)).await;
    c.wait_handled().await;
    assert_eq!(c.part_reads(), 22);

    // The block store has no parity parts.
    let parity: Vec<usize> = (c.total..2 * c.total).collect();
    c.p.send(WANT_CHANNEL, &c.ask(0, &parity, c.total)).await;
    c.wait_handled().await;
    assert_eq!(c.part_reads(), 22);

    wait_for(|| c.p.hostile.got.lock().unwrap().len() == 22).await;
    c.p.stop();
}

/// Requests for a committed block keep no state for the peer, whatever
/// round they name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn requests_for_a_committed_block_keep_no_peer_state() {
    let c = Committed::new(|_| {}).await;
    let peer = c.p.peer_switch.node_id();
    for round in 0..40 {
        c.p.send(WANT_CHANNEL, &c.ask(round, &[0], 1)).await;
    }
    c.wait_handled().await;
    assert_eq!(c.part_reads(), 40);
    assert_eq!(c.p.reactor.tracked_rounds(&peer), Some(0));
    c.p.stop();
}

/// One part of a proposal is sent to one peer at most
/// `MAX_SERVES_PER_PART` times.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_part_of_a_proposal_is_sent_to_a_peer_a_limited_number_of_times() {
    let (original, _, _) = block();
    let mut proposal = compact_block(|_| {}).proposal;
    proposal.signature = sign(&proposer(), &proposal.sign_bytes(CHAIN_ID).unwrap());
    let p = pair_with(move |r| {
        r.propose_block(&proposal, &original, Vec::new(), &Signer(proposer()))
            .unwrap();
    })
    .await;
    let full = 2 * PARTS as usize;
    for _ in 0..6 {
        p.send(WANT_CHANNEL, &want(&[1], full, 1, false)).await;
    }
    // The node handles requests in order: when part 2 is there, the
    // requests for part 1 are done.
    p.send(WANT_CHANNEL, &want(&[2], full, 1, false)).await;
    let indexes = || -> Vec<u32> {
        p.hostile
            .got
            .lock()
            .unwrap()
            .iter()
            .filter_map(|(_, m)| match m {
                Message::RecoveryPart(r) => Some(r.index),
                _ => None,
            })
            .collect()
    };
    wait_for(|| indexes().contains(&2)).await;
    let served = indexes();
    assert_eq!(
        served.iter().filter(|i| **i == 1).count(),
        propagation::peer_state::MAX_SERVES_PER_PART as usize
    );
    assert_eq!(served.iter().filter(|i| **i == 2).count(), 1);
    assert_eq!(p.reactor.tracked_rounds(&p.peer_switch.node_id()), Some(1));
    p.stop();
}

/// All peers share one budget for parts loaded from the block store. A
/// request over the budget is cut short and the peer asks again later.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn parts_of_committed_blocks_are_loaded_within_a_budget() {
    // Five parts and no refill.
    let c = Committed::new(|r| r.set_stored_parts_budget(0.0, 5.0)).await;
    let originals: Vec<usize> = (0..c.total).collect();
    for _ in 0..10 {
        c.p.send(WANT_CHANNEL, &c.ask(0, &originals, c.total)).await;
    }
    c.wait_handled().await;
    assert_eq!(c.part_reads(), 5, "no read without budget");
    wait_for(|| c.p.hostile.got.lock().unwrap().len() == 5).await;

    // With budget again, the same request is served in full.
    c.p.reactor
        .set_stored_parts_budget(0.0, f64::from(u32::try_from(c.total).unwrap()));
    c.p.send(WANT_CHANNEL, &c.ask(0, &originals, c.total)).await;
    c.wait_handled().await;
    assert_eq!(c.part_reads(), 5 + c.total);
    assert_eq!(
        c.p.reactor.tracked_rounds(&c.p.peer_switch.node_id()),
        Some(0)
    );
    c.p.stop();
}

/// The node's compact block at height `AT` (the stand-in for the
/// consensus peer state says the peer is at height 1, so the node asks it
/// for parts up to height 2) and the indexes of the parts it then holds.
async fn proposal_at_2_with_parts(p: &Pair, indexes: &[u32]) -> CompactBlock {
    const AT: i64 = 2;
    p.reactor
        .set_consensus_state(AT, ROUND, &pub_key(&proposer()));
    let cb = compact_block(|cb| cb.proposal.height = AT);
    p.send_block(&cb).await;
    wait_for(|| !p.proposals().is_empty()).await;
    for &index in indexes {
        let mut part = recovery_part(index);
        part.height = AT;
        p.send(DATA_CHANNEL, &Message::RecoveryPart(part)).await;
    }
    wait_for(|| p.parts().len() == indexes.len()).await;
    cb
}

/// The `WantParts` the peer got within `within`.
async fn wants_within(p: &Pair, within: Duration) -> Vec<WantParts> {
    let end = std::time::Instant::now() + within;
    let mut out = Vec::new();
    while std::time::Instant::now() < end {
        out.extend(p.take_received().into_iter().filter_map(|(_, m)| match m {
            Message::WantParts(w) => Some(w),
            _ => None,
        }));
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    out
}

/// #1025, celestia-core v0.43 `AddCommitment`: the commit of a proposal
/// the node holds only in part marks it for catch-up and asks for the
/// missing parts with proofs at once. The parts it has are kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_for_a_proposal_held_in_part_asks_for_the_rest_at_once() {
    let (original, _, _) = block();
    let p = pair().await;
    let cb = proposal_at_2_with_parts(&p, &[0]).await;
    let at = cb.proposal.height;
    assert_eq!(p.reactor.cached_is_catchup(at, ROUND), Some(false));
    p.take_received();

    p.reactor.add_commitment(at, ROUND, &original.header());
    assert_eq!(p.reactor.cached_is_catchup(at, ROUND), Some(true));
    assert_eq!(
        p.reactor.cached_parts(at, ROUND).unwrap().true_indices(),
        vec![0]
    );
    // Well before the next retry (every 2.5 s).
    let asked = wants_within(&p, Duration::from_millis(1000)).await;
    let w = asked
        .iter()
        .find(|w| w.prove)
        .unwrap_or_else(|| panic!("no request with proofs: {asked:?}"));
    assert_eq!((w.height, w.round), (at, ROUND));
    assert_eq!(w.parts.true_indices(), vec![1, 2, 3]);
    p.stop();
}

/// The commit of a proposal the node holds in full changes nothing: no
/// catch-up mark, no request, and the parts stay.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_for_a_complete_proposal_changes_nothing() {
    let (original, _, _) = block();
    let p = pair().await;
    let cb = proposal_at_2_with_parts(&p, &[0, 1, 2, 3]).await;
    let at = cb.proposal.height;
    let before = p.reactor.cached_parts(at, ROUND).unwrap();
    p.take_received();

    p.reactor.add_commitment(at, ROUND, &original.header());
    assert_eq!(p.reactor.cached_is_catchup(at, ROUND), Some(false));
    assert_eq!(p.reactor.cached_parts(at, ROUND).unwrap(), before);
    // Longer than a retry period.
    let asked = wants_within(&p, Duration::from_secs(3)).await;
    assert!(asked.is_empty(), "{asked:?}");
    p.stop();
}

/// The parts of round `round` at height `height` handed to consensus.
fn parts_of(p: &Pair, height: i64, round: i32) -> Vec<u32> {
    p.outputs()
        .into_iter()
        .filter_map(|o| match o {
            Output::Part {
                height: h,
                round: r,
                part,
            } if (h, r) == (height, round) => Some(part.index),
            _ => None,
        })
        .collect()
}

/// Items 1 and 2 of #1027 (celestia-core v0.43 `unfinishedHeights` and
/// `handleRecoveryPart`): the node holds round 1's proposal in part and
/// has moved on to round 2's proposal when the commit for round 1 comes.
/// The node asks for round 1's missing parts with proofs, and takes the
/// proven parts that come back although it has left round 1. Before, the
/// catch-up retry looked only at the latest round of a height, and parts
/// of a round the node had left were dropped.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_commit_for_an_older_round_fetches_and_takes_its_parts() {
    const LATER: i32 = ROUND + 1;
    let (original, _, _) = block();
    let p = pair().await;
    let cb = proposal_at_2_with_parts(&p, &[0]).await;
    let at = cb.proposal.height;
    // The node moves on to round 2, and gets its proposal.
    p.reactor
        .set_consensus_state(at, LATER, &pub_key(&proposer()));
    let later = compact_block(|cb| {
        cb.proposal.height = at;
        cb.proposal.round = LATER;
    });
    p.send_block(&later).await;
    wait_for(|| p.reactor.cached_parts(at, LATER).is_some()).await;
    p.take_received();

    p.reactor.add_commitment(at, ROUND, &original.header());
    assert_eq!(p.reactor.cached_is_catchup(at, ROUND), Some(true));
    // Well before the next retry (every 2.5 s).
    let asked = wants_within(&p, Duration::from_millis(1000)).await;
    let w = asked
        .iter()
        .find(|w| (w.height, w.round) == (at, ROUND))
        .unwrap_or_else(|| panic!("no request for round {ROUND}: {asked:?}"));
    assert!(w.prove, "a catch-up request asks for proofs");
    assert_eq!(w.parts.true_indices(), vec![1, 2, 3]);

    // Unchanged path: a part without a proof, for a round the node has
    // left, is dropped.
    let mut unproven = recovery_part(1);
    unproven.height = at;
    p.send(DATA_CHANNEL, &Message::RecoveryPart(unproven)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(parts_of(&p, at, ROUND), vec![0]);

    for index in 1..PARTS {
        let part = original.get_part(index as usize).unwrap();
        let msg = Message::RecoveryPart(RecoveryPart {
            height: at,
            round: ROUND,
            index,
            data: part.bytes,
            proof: Some(part.proof),
        });
        p.send(DATA_CHANNEL, &msg).await;
    }
    wait_for(|| parts_of(&p, at, ROUND).len() == PARTS as usize).await;
    let mut got = parts_of(&p, at, ROUND);
    got.sort_unstable();
    assert_eq!(got, vec![0, 1, 2, 3]);
    p.stop();
}

/// The original part set the node holds for `HEIGHT` and `ROUND`.
fn held_header(p: &Pair) -> Option<ctypes::PartSetHeader> {
    p.reactor
        .get_proposal(HEIGHT, ROUND)
        .map(|(_, parts)| parts.header())
}

/// The parts the peer got, by index, after `n` of them came.
async fn served_parts(p: &Pair, n: usize) -> Vec<RecoveryPart> {
    wait_for(|| {
        p.hostile
            .got
            .lock()
            .unwrap()
            .iter()
            .filter(|(_, m)| matches!(m, Message::RecoveryPart(_)))
            .count()
            >= n
    })
    .await;
    let mut got: Vec<RecoveryPart> = p
        .take_received()
        .into_iter()
        .filter_map(|(_, m)| match m {
            Message::RecoveryPart(r) => Some(r),
            _ => None,
        })
        .collect();
    got.sort_by_key(|r| r.index);
    got
}

/// Item 6 of #1027 (celestia-core v0.43 `AddBlock`): a complete block
/// that consensus holds, but the propagation reactor does not (a locked
/// or valid block after a restart), is served to a peer that wants it,
/// with proofs.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_added_by_consensus_is_served_to_a_peer() {
    let (original, _, _) = block();
    let p = pair().await;
    p.reactor.add_block(HEIGHT, ROUND, &original);
    assert_eq!(held_header(&p), Some(original.header()));
    p.take_received();

    p.send(
        WANT_CHANNEL,
        &want(&[0, 1, 2, 3], 2 * PARTS as usize, 4, true),
    )
    .await;
    let served = served_parts(&p, PARTS as usize).await;
    assert_eq!(
        served.iter().map(|r| r.index).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    for r in &served {
        assert_eq!((r.height, r.round), (HEIGHT, ROUND));
        assert_eq!(r.data, part_bytes(r.index));
        let proof = r.proof.as_ref().expect("a proof");
        assert_eq!(*proof, original.get_part(r.index as usize).unwrap().proof);
    }
    assert!(p.outputs().is_empty(), "consensus already has the block");
    p.stop();
}

/// Item 6 of #1027: wants a peer parked on an incomplete entry are
/// answered once consensus hands over the complete block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn wants_parked_on_an_incomplete_entry_are_answered_by_an_added_block() {
    let (original, _, _) = block();
    let p = pair().await;
    p.reactor.add_commitment(HEIGHT, ROUND, &original.header());
    p.send(
        WANT_CHANNEL,
        &want(&[0, 1, 2, 3], 2 * PARTS as usize, 4, true),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !p.take_received()
            .iter()
            .any(|(_, m)| matches!(m, Message::RecoveryPart(_)))
    );

    p.reactor.add_block(HEIGHT, ROUND, &original);
    let served = served_parts(&p, PARTS as usize).await;
    assert_eq!(
        served.iter().map(|r| r.index).collect::<Vec<_>>(),
        [0, 1, 2, 3]
    );
    assert!(served.iter().all(|r| r.proof.is_some()));
    p.stop();
}

/// Item 6 of #1027: `add_block` (a polka or commit) replaces an entry for
/// another block; `add_proposed_block` (the node's own proposal) keeps it.
/// Neither replaces a complete entry.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn only_an_added_block_with_a_polka_replaces_another_block() {
    let (original, _, _) = block();
    let other = PartSet::from_data(&[9; 1000], BLOCK_PART_SIZE_BYTES).unwrap();
    let p = pair().await;
    p.reactor.add_commitment(HEIGHT, ROUND, &other.header());
    p.reactor.add_proposed_block(HEIGHT, ROUND, &original);
    assert_eq!(held_header(&p), Some(other.header()));
    p.reactor.add_block(HEIGHT, ROUND, &original);
    assert_eq!(held_header(&p), Some(original.header()));
    assert!(
        p.reactor
            .get_proposal(HEIGHT, ROUND)
            .unwrap()
            .1
            .is_complete()
    );
    // A complete entry stays as it is.
    p.reactor.add_block(HEIGHT, ROUND, &other);
    p.reactor.add_proposed_block(HEIGHT, ROUND, &other);
    assert_eq!(held_header(&p), Some(other.header()));
    p.stop();
}

/// #1027 item 9 (celestia-core v0.43.2 `getCachedStateAndRound`: committed is
/// `height < p.height || (catchup && height <= store.Height())`): a
/// catch-up want for the height the node has just committed, which is not
/// below its working height yet, is served from the block store at once.
/// A want without `prove`, or for a height above the store, still gets
/// nothing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_catch_up_want_for_the_height_just_committed_is_served_from_the_store() {
    let (store, parts) = store_with_block(HEIGHT);
    let total = parts.total() as usize;
    let p = pair_on(store, Arc::new(EmptyMempool), |_| {}).await;
    let ask = |height: i64, prove: bool| {
        let mut bits = BitArray::new(2 * total);
        for i in 0..total {
            bits.set(i, true);
        }
        Message::WantParts(WantParts {
            parts: bits,
            height,
            round: 0,
            prove,
            missing_parts_count: i32::try_from(total).unwrap(),
        })
    };
    // Unchanged paths: no `prove`, or a height the store does not have.
    p.send(WANT_CHANNEL, &ask(HEIGHT, false)).await;
    p.send(WANT_CHANNEL, &ask(HEIGHT + 1, true)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(p.take_received().len(), 0, "nothing served");

    p.send(WANT_CHANNEL, &ask(HEIGHT, true)).await;
    wait_for(|| p.hostile.got.lock().unwrap().len() >= total).await;
    let mut indexes: Vec<u32> = p
        .take_received()
        .into_iter()
        .map(|(ch, m)| match m {
            Message::RecoveryPart(r) => {
                assert_eq!((ch, r.height, r.round), (DATA_CHANNEL, HEIGHT, 0));
                assert_eq!(r.data, parts.get_part(r.index as usize).unwrap().bytes);
                r.index
            }
            other => panic!("{other:?}"),
        })
        .collect();
    indexes.sort_unstable();
    assert_eq!(
        indexes,
        (0..u32::try_from(total).unwrap()).collect::<Vec<_>>()
    );
    p.stop();
}

/// #1027 item 16 (celestia-core v0.43.2 `DataChannelSendQueueBytes`): a
/// peer's data channel send queue holds at most 80 MiB, room for two 32 MiB
/// blocks with proofs. The want channel has no byte limit.
#[test]
fn the_data_channel_send_queue_is_capped_at_80_mib() {
    use p2p::Reactor as _;
    let reactor = Reactor::new(
        p2p::NodeKey::generate().id(),
        Config {
            store: BlockStore::new(Arc::new(MemBackend::new())).unwrap(),
            mempool: Arc::new(EmptyMempool),
            chain_id: CHAIN_ID.into(),
            block_max_bytes: -1,
        },
    );
    let channels = reactor.channels();
    let bytes = |id: u8| {
        channels
            .iter()
            .find(|c| c.id == id)
            .unwrap()
            .send_queue_capacity_bytes
    };
    assert_eq!(propagation::DATA_CHANNEL_SEND_QUEUE_BYTES, 80 * 1024 * 1024);
    assert_eq!(
        bytes(DATA_CHANNEL),
        propagation::DATA_CHANNEL_SEND_QUEUE_BYTES
    );
    assert_eq!(bytes(WANT_CHANNEL), 0);
}

/// A catch-up want for every original part of `parts` at `HEIGHT`/`ROUND`.
fn want_all(parts: &PartSet) -> Message {
    let total = parts.total() as usize;
    let all: Vec<usize> = (0..total).collect();
    want(&all, 2 * total, i32::try_from(total).unwrap(), true)
}

/// #1027 item 8 (celestia-core v0.43.2 `serveCommitted`,
/// `TestPruneServesCommittedBlockToParkedWants`): the node holds only an
/// empty stub of a block, so it parks a peer's want. When it commits that
/// block (it got it some other way, e.g. block sync) and prunes, it fills
/// the stub from its block store and answers the parked want at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prune_serves_the_committed_block_to_parked_wants() {
    let store = BlockStore::new(Arc::new(MemBackend::new())).unwrap();
    let p = pair_on(store.clone(), Arc::new(EmptyMempool), |_| {}).await;
    let (_, parts) = test_block(HEIGHT);
    p.reactor.add_commitment(HEIGHT, ROUND, &parts.header());
    p.send(WANT_CHANNEL, &want_all(&parts)).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(
        !p.take_received()
            .iter()
            .any(|(_, m)| matches!(m, Message::RecoveryPart(_))),
        "parked on the stub"
    );

    assert_eq!(save_test_block(&store, HEIGHT).header(), parts.header());
    p.reactor.prune(HEIGHT);
    let served = served_parts(&p, parts.total() as usize).await;
    assert_eq!(
        served.iter().map(|r| r.index).collect::<Vec<_>>(),
        (0..parts.total()).collect::<Vec<_>>()
    );
    assert!(served.iter().all(|r| r.proof.is_some()));
    assert!(
        p.reactor
            .get_proposal(HEIGHT, ROUND)
            .is_some_and(|(_, held)| held.is_complete())
    );
    p.stop();
}

/// The unchanged path: a stub for another block at the committed height is
/// left alone (still incomplete, nothing served).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prune_leaves_a_stub_of_another_block_alone() {
    let store = BlockStore::new(Arc::new(MemBackend::new())).unwrap();
    let p = pair_on(store.clone(), Arc::new(EmptyMempool), |_| {}).await;
    let other = PartSet::from_data(&vec![9; 200_000], BLOCK_PART_SIZE_BYTES).unwrap();
    p.reactor.add_commitment(HEIGHT, ROUND, &other.header());
    p.send(WANT_CHANNEL, &want_all(&other)).await;
    save_test_block(&store, HEIGHT);
    p.reactor.prune(HEIGHT);
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(
        !p.take_received()
            .iter()
            .any(|(_, m)| matches!(m, Message::RecoveryPart(_)))
    );
    let (_, held) = p.reactor.get_proposal(HEIGHT, ROUND).unwrap();
    assert_eq!(held.header(), other.header());
    assert!(!held.is_complete());
    p.stop();
}

/// `TestPruneAfterStopDoesNotReadStore`: a commit that lands after the
/// reactor stopped does not read the block store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prune_after_stop_does_not_read_the_store() {
    let backend = Arc::new(CountingBackend::default());
    let store = BlockStore::new(backend.clone()).unwrap();
    let p = pair_on(store.clone(), Arc::new(EmptyMempool), |_| {}).await;
    let (_, parts) = test_block(HEIGHT);
    p.reactor.add_commitment(HEIGHT, ROUND, &parts.header());
    save_test_block(&store, HEIGHT);
    let reactor = p.reactor.clone();
    p.stop();
    let metas = backend.meta_reads.lock().unwrap().len();
    reactor.prune(HEIGHT);
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(backend.part_reads.load(Ordering::SeqCst), 0);
    assert_eq!(backend.meta_reads.lock().unwrap().len(), metas);
}

/// A catch-up want for every original part of `parts` at `height`/`round`.
fn want_all_at(parts: &PartSet, height: i64, round: i32) -> Message {
    let total = parts.total() as usize;
    let mut bits = BitArray::new(2 * total);
    for i in 0..total {
        bits.set(i, true);
    }
    Message::WantParts(WantParts {
        parts: bits,
        height,
        round,
        prove: true,
        missing_parts_count: i32::try_from(total).unwrap(),
    })
}

/// #1062 review: one prune reads the committed block's parts at most once,
/// however many rounds at that height hold an incomplete entry of it and
/// however many wants a peer parked on them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_prune_reads_the_committed_parts_once() {
    const ROUNDS: i32 = 4;
    let backend = Arc::new(CountingBackend::default());
    let store = BlockStore::new(backend.clone()).unwrap();
    let p = pair_on(store.clone(), Arc::new(EmptyMempool), |_| {}).await;
    let (_, parts) = test_block(HEIGHT);
    let total = parts.total() as usize;
    for r in 0..ROUNDS {
        p.reactor.add_commitment(HEIGHT, r, &parts.header());
    }
    for _ in 0..3 {
        for r in 0..ROUNDS {
            p.send(WANT_CHANNEL, &want_all_at(&parts, HEIGHT, r)).await;
        }
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    save_test_block(&store, HEIGHT);
    let before = backend.part_reads.load(Ordering::SeqCst);
    p.reactor.prune(HEIGHT);
    wait_for(|| {
        (0..ROUNDS).all(|r| {
            p.reactor
                .get_proposal(HEIGHT, r)
                .is_some_and(|(_, held)| held.is_complete())
        })
    })
    .await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(
        backend.part_reads.load(Ordering::SeqCst) - before,
        total,
        "each part read once, not once per round or per want"
    );
    p.stop();
}

/// #1062 review: a prune with no incomplete entry at the committed height
/// (the usual case, and block sync's hundreds of heights per second)
/// starts no work and reads nothing from the store.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prunes_without_an_incomplete_entry_read_nothing() {
    let backend = Arc::new(CountingBackend::default());
    let store = BlockStore::new(backend.clone()).unwrap();
    let p = pair_on(store.clone(), Arc::new(EmptyMempool), |_| {}).await;
    for h in HEIGHT..HEIGHT + 20 {
        save_test_block(&store, h);
    }
    let metas = backend.meta_reads.lock().unwrap().len();
    let parts = backend.part_reads.load(Ordering::SeqCst);
    for h in HEIGHT..HEIGHT + 20 {
        p.reactor.prune(h);
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert_eq!(backend.meta_reads.lock().unwrap().len(), metas);
    assert_eq!(backend.part_reads.load(Ordering::SeqCst), parts);
    p.stop();
}

/// #1062 review: prunes that come faster than the store serves them do not
/// pile up. At most one serve runs; while it runs, only the latest pruned
/// height waits, and earlier waiting heights are dropped (their entries
/// are pruned anyway). The latest height is still served.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn prunes_faster_than_serves_coalesce() {
    const N: i64 = 20;
    let backend = Arc::new(CountingBackend::default());
    let store = BlockStore::new(backend.clone()).unwrap();
    let p = pair_on(store.clone(), Arc::new(EmptyMempool), |_| {}).await;
    let mut total = 0;
    for h in HEIGHT..HEIGHT + N {
        let parts = save_test_block(&store, h);
        total = parts.total() as usize;
        p.reactor.add_commitment(h, ROUND, &parts.header());
    }
    backend.part_delay_ms.store(50, Ordering::SeqCst);
    let before = backend.part_reads.load(Ordering::SeqCst);
    for h in HEIGHT..HEIGHT + N {
        p.reactor.prune(h);
    }
    let last = HEIGHT + N - 1;
    wait_for(|| {
        p.reactor
            .get_proposal(last, ROUND)
            .is_some_and(|(_, held)| held.is_complete())
    })
    .await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    let reads = backend.part_reads.load(Ordering::SeqCst) - before;
    assert!(
        reads <= 2 * total,
        "{reads} part reads for {N} prunes: the first serve and the latest height only"
    );
    p.stop();
}

/// The `HaveParts` for `indexes` of `cb`, with their hashes.
fn haves(cb: &CompactBlock, indexes: impl IntoIterator<Item = u32>) -> Message {
    Message::HaveParts(HaveParts {
        height: HEIGHT,
        round: ROUND,
        parts: indexes
            .into_iter()
            .map(|index| PartMetaData {
                index,
                hash: cb.parts_hashes[index as usize].clone(),
            })
            .collect(),
    })
}

/// The part indexes asked for in `wants`, sorted, without repeats.
fn asked(wants: &[WantParts]) -> Vec<usize> {
    let mut out: Vec<usize> = wants.iter().flat_map(|w| w.parts.true_indices()).collect();
    out.sort_unstable();
    out.dedup();
    out
}

impl Pair {
    /// Connects one more hostile peer to the node.
    async fn add_hostile(&self, seed: u8) -> (Switch, Arc<Hostile>, Arc<p2p::Peer>) {
        let sw = switch(seed);
        let hostile = Arc::new(Hostile::default());
        sw.add_reactor(hostile.clone()).unwrap();
        sw.start().await.unwrap();
        sw.dial_peer_with_address(&self.node.net_address().unwrap())
            .await
            .unwrap();
        let id = sw.node_id();
        wait_for(|| self.reactor.peer_ids().contains(&id)).await;
        let to_node = sw.get_peer(&self.node.node_id()).unwrap();
        (sw, hostile, to_node)
    }
}

/// #1027 item 14 (celestia-core v0.43.2 `requestLimits`,
/// `trimAndSendWants`): a peer that announces every part is asked for at
/// most its share of the missing parts, here 4 / 2 = 2. Announcing the
/// parts again gets it no other part: it must first send what it was
/// asked for. (As in Go, a part already asked for may be asked again, up
/// to `ReqLimit`, without using the budget.) Before, the node asked one
/// peer for up to its concurrency limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn one_peer_is_asked_for_at_most_its_share_of_the_missing_parts() {
    let p = pair().await;
    let cb = compact_block(|_| {});
    p.send_block(&cb).await;
    wait_for(|| p.proposals().len() == 1).await;
    let (max_per_peer, _) = propagation::request_limits(PARTS as usize, 2 * PARTS as usize);
    assert_eq!(max_per_peer, 2);

    p.send(DATA_CHANNEL, &haves(&cb, 0..2 * PARTS)).await;
    let first = wants_within(&p, Duration::from_millis(500)).await;
    assert_eq!(asked(&first), vec![0, 1], "its share, original parts first");
    for _ in 0..5 {
        p.send(DATA_CHANNEL, &haves(&cb, 0..2 * PARTS)).await;
    }
    let again = wants_within(&p, Duration::from_millis(500)).await;
    let live: Vec<WantParts> = again.into_iter().filter(|w| !w.prove).collect();
    assert!(
        asked(&live).iter().all(|i| *i < 2),
        "asked for parts beyond its share before its parts arrived: {live:?}"
    );
    p.stop();
}

/// A peer that takes its share and sends nothing, and announces its parts
/// again and again, does not use up the request budget: a second peer is
/// still asked for every original part the node misses
/// (`TestSilentPeersLeaveEnoughBudget`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_peer_leaves_the_budget_to_the_other_peers() {
    let p = pair().await;
    let cb = compact_block(|_| {});
    p.send_block(&cb).await;
    wait_for(|| p.proposals().len() == 1).await;
    for _ in 0..5 {
        p.send(DATA_CHANNEL, &haves(&cb, 0..2 * PARTS)).await;
    }
    let silent = wants_within(&p, Duration::from_millis(500)).await;
    let silent_live: Vec<WantParts> = silent.into_iter().filter(|w| !w.prove).collect();
    assert_eq!(asked(&silent_live), vec![0, 1]);

    let (sw, other, to_node) = p.add_hostile(3).await;
    assert!(
        to_node
            .send(DATA_CHANNEL, haves(&cb, 0..2 * PARTS).encode())
            .await
    );
    let mut got = Vec::new();
    for _ in 0..20 {
        got.extend(
            std::mem::take(&mut *other.got.lock().unwrap())
                .into_iter()
                .filter_map(|(_, m)| match m {
                    Message::WantParts(w) if !w.prove => Some(w),
                    _ => None,
                }),
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    let honest = asked(&got);
    for index in 0..PARTS as usize {
        assert!(
            honest.contains(&index),
            "original part {index} not asked of the second peer: {honest:?}"
        );
    }
    sw.stop();
    p.stop();
}

/// The Rust request routine has no wake-up of its own: a part that
/// arrives from a peer makes the node ask that peer for more of the parts
/// it announced. One peer that answers every request serves the whole
/// block well before the retry (`TestSinglePeerServesWholeBlock`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_single_peer_serves_the_whole_block_before_the_retry() {
    let p = pair().await;
    let cb = compact_block(|_| {});
    p.send_block(&cb).await;
    wait_for(|| p.proposals().len() == 1).await;
    let start = std::time::Instant::now();
    p.send(DATA_CHANNEL, &haves(&cb, 0..2 * PARTS)).await;
    let mut retried = false;
    while !p
        .reactor
        .get_proposal(HEIGHT, ROUND)
        .is_some_and(|(_, held)| held.is_complete())
    {
        assert!(
            start.elapsed() < propagation::reactor::RETRY_TIME / 2,
            "the block was not complete before the retry"
        );
        for w in take_wants(&p) {
            retried |= w.prove;
            for index in w.parts.true_indices() {
                let index = u32::try_from(index).unwrap();
                p.send(DATA_CHANNEL, &Message::RecoveryPart(recovery_part(index)))
                    .await;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!retried, "the retry was needed");
    p.stop();
}

/// A peer that is asked for its share and then goes silent keeps the
/// parts the node did not ask it for yet. The retry, at its usual
/// interval, still asks for every missing original part: nothing waits on
/// the silent peer for longer than that.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_silent_peer_does_not_strand_the_parts_it_was_not_asked_for() {
    // At height 2 the retry asks the stand-in peer, whose consensus
    // peer state is at height 1 (see `a_dropped_request_is_asked_again_with_proofs`).
    const AT: i64 = 2;
    assert_eq!(
        propagation::reactor::RETRY_TIME,
        Duration::from_millis(2500)
    );
    let p = pair().await;
    p.reactor
        .set_consensus_state(AT, ROUND, &pub_key(&proposer()));
    let cb = compact_block(|cb| cb.proposal.height = AT);
    p.send_block(&cb).await;
    wait_for(|| p.proposals().len() == 1).await;
    let mut haves_at = haves(&cb, 0..2 * PARTS);
    if let Message::HaveParts(h) = &mut haves_at {
        h.height = AT;
    }
    p.send(DATA_CHANNEL, &haves_at).await;
    let wants = wants_within(
        &p,
        propagation::reactor::RETRY_TIME + Duration::from_millis(1500),
    )
    .await;
    let all = asked(&wants);
    for index in 0..PARTS as usize {
        assert!(
            all.contains(&index),
            "original part {index} never asked for: {wants:?}"
        );
    }
    p.stop();
}

/// A peer whose requested parts came from another peer first is asked for
/// the parts of the next proposal it announces. Codex review of #1073: a
/// wait on the old parts blocked every later request to that peer, while
/// celestia-core v0.43.2 handles new haves (`RequestsReady`) whatever the
/// request routine waits for.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_whose_parts_came_from_elsewhere_is_asked_for_the_next_proposal() {
    let p = pair().await;
    let cb = compact_block(|_| {});
    p.send_block(&cb).await;
    wait_for(|| p.proposals().len() == 1).await;
    p.send(DATA_CHANNEL, &haves(&cb, 0..2 * PARTS)).await;
    let first = wants_within(&p, Duration::from_millis(500)).await;
    assert_eq!(asked(&first), vec![0, 1]);

    // Another peer sends the whole block.
    let (sw, _other, to_node) = p.add_hostile(3).await;
    for index in 0..PARTS {
        assert!(p.reactor.expect_part(&sw.node_id(), HEIGHT, ROUND, index));
        assert!(
            to_node
                .send(
                    DATA_CHANNEL,
                    Message::RecoveryPart(recovery_part(index)).encode()
                )
                .await
        );
    }
    wait_for(|| {
        p.reactor
            .get_proposal(HEIGHT, ROUND)
            .is_some_and(|(_, held)| held.is_complete())
    })
    .await;

    // The next round's proposal: the first peer announces its parts.
    p.reactor
        .set_consensus_state(HEIGHT, ROUND + 1, &pub_key(&proposer()));
    let next = compact_block(|cb| cb.proposal.round = ROUND + 1);
    p.send_block(&next).await;
    wait_for(|| p.proposals().len() == 2).await;
    let mut next_haves = haves(&next, 0..2 * PARTS);
    if let Message::HaveParts(h) = &mut next_haves {
        h.round = ROUND + 1;
    }
    p.send(DATA_CHANNEL, &next_haves).await;
    let later = wants_within(&p, Duration::from_millis(500)).await;
    let live: Vec<WantParts> = later
        .into_iter()
        .filter(|w| w.round == ROUND + 1 && !w.prove)
        .collect();
    assert_eq!(
        asked(&live),
        vec![0, 1],
        "the peer was not asked for the next proposal"
    );
    sw.stop();
    p.stop();
}

/// A seeded generator for the simulation (SplitMix64), so a failure can
/// be replayed from its seed.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % n as u64).unwrap()
    }

    fn shuffle<T>(&mut self, v: &mut [T]) {
        for i in (1..v.len()).rev() {
            v.swap(i, self.below(i + 1));
        }
    }
}

/// The consensus peer state of every simulated peer: at the node's
/// height, so the retry asks it.
struct AtHeight(Arc<std::sync::atomic::AtomicI64>);

impl propagation::PeerStateEditor for AtHeight {
    fn set_has_proposal(&self, _: &Proposal) {}
    fn set_has_proposal_block_part(&self, _: i64, _: i32, _: usize) {}
    fn get_height(&self) -> i64 {
        self.0.load(Ordering::SeqCst)
    }
}

/// Gives each peer an [`AtHeight`] editor before the propagation reactor
/// sees it, as the consensus reactor does.
struct Editors(Arc<std::sync::atomic::AtomicI64>);

impl p2p::Reactor for Editors {
    fn name(&self) -> String {
        "EDITORS".into()
    }
    fn channels(&self) -> Vec<ChannelDescriptor> {
        Vec::new()
    }
    fn init_peer(&self, peer: &Arc<p2p::Peer>) -> Result<(), String> {
        peer.set(
            propagation::PEER_STATE_EDITOR_KEY,
            Arc::new(propagation::EditorHandle(Arc::new(AtHeight(
                self.0.clone(),
            )))),
        );
        Ok(())
    }
    fn receive(&self, _: Envelope) -> Result<(), String> {
        Ok(())
    }
}

/// How the simulated peers behave.
#[derive(Clone, Copy, Debug)]
struct SimConfig {
    peers: usize,
    heights: usize,
    /// Up to this many peers per height never send a part.
    max_silent: usize,
    /// Peers answer after 0 to this many ms.
    max_delay_ms: u64,
}

/// What a simulation run saw.
#[derive(Debug, Default)]
struct SimResult {
    /// Heights where the node sent a catch-up (retry) request.
    retried: Vec<i64>,
    /// Heights that went to round 1.
    later_rounds: usize,
    /// In a round left unserved: the peers that announced every part and
    /// were never asked for one, as (height, peer).
    starved: Vec<(i64, usize)>,
    /// The slowest height, in ms.
    slowest_ms: u128,
}

struct SimPeer {
    sw: Switch,
    hostile: Arc<Hostile>,
    to_node: Arc<p2p::Peer>,
}

/// The part `index` of the test block at `height`/`round`.
fn recovery_part_at(height: i64, round: i32, index: u32) -> RecoveryPart {
    RecoveryPart {
        height,
        round,
        ..recovery_part(index)
    }
}

/// Runs one proposal at `height`/`round` until the node holds the whole
/// block. When `abandon` is set, the peers answer nothing and the function
/// returns once every peer was asked for parts: consensus moves on before
/// the block arrives, and each peer is left with open requests.
/// Returns whether a catch-up request was sent, and the peers never asked
/// for a part (only counted in a round left unserved, where nothing
/// completes the block early).
async fn sim_proposal(
    reactor: &Arc<Reactor>,
    peers: &[SimPeer],
    rng: &mut Rng,
    cfg: SimConfig,
    (height, round): (i64, i32),
    abandon: bool,
) -> (bool, Vec<usize>) {
    let cb = compact_block(|cb| {
        cb.proposal.height = height;
        cb.proposal.round = round;
    });
    let sender = &peers[rng.below(peers.len())];
    assert!(
        sender
            .to_node
            .send(
                DATA_CHANNEL,
                Message::CompactBlock(Box::new(cb.clone())).encode()
            )
            .await
    );
    wait_for(|| reactor.get_proposal(height, round).is_some()).await;

    // Who is silent, and how slow each peer is, at this proposal.
    let mut order: Vec<usize> = (0..peers.len()).collect();
    rng.shuffle(&mut order);
    let silent_count = rng.below(cfg.max_silent + 1).min(peers.len() - 1);
    let silent: Vec<bool> = (0..peers.len())
        .map(|i| order[..silent_count].contains(&i))
        .collect();
    let delay: Vec<u64> = (0..peers.len())
        .map(|_| rng.next() % (cfg.max_delay_ms + 1))
        .collect();

    // Each peer announces every part, in random order and chunks.
    rng.shuffle(&mut order);
    for &i in &order {
        let mut indexes: Vec<u32> = (0..2 * PARTS).collect();
        rng.shuffle(&mut indexes);
        let chunks = 1 + rng.below(3);
        for chunk in indexes.chunks(indexes.len().div_ceil(chunks)) {
            let mut msg = haves(&cb, chunk.iter().copied());
            if let Message::HaveParts(h) = &mut msg {
                h.height = height;
                h.round = round;
            }
            assert!(peers[i].to_node.send(DATA_CHANNEL, msg.encode()).await);
        }
    }

    let start = std::time::Instant::now();
    let mut pending: Vec<(std::time::Instant, usize, u32)> = Vec::new();
    let mut retried = false;
    let mut asked_peers = vec![false; peers.len()];
    loop {
        if !abandon
            && reactor
                .get_proposal(height, round)
                .is_some_and(|(_, held)| held.is_complete())
        {
            return (retried, Vec::new());
        }
        assert!(
            start.elapsed() < Duration::from_secs(10),
            "height {height} round {round} not complete after 10 s"
        );
        for (i, p) in peers.iter().enumerate() {
            let got = std::mem::take(&mut *p.hostile.got.lock().unwrap());
            for (_, m) in got {
                let Message::WantParts(w) = m else { continue };
                if (w.height, w.round) != (height, round) {
                    continue;
                }
                retried |= w.prove;
                asked_peers[i] = true;
                if silent[i] || abandon {
                    continue;
                }
                let mut idx = w.parts.true_indices();
                rng.shuffle(&mut idx);
                for index in idx {
                    let due = std::time::Instant::now() + Duration::from_millis(delay[i]);
                    pending.push((due, i, u32::try_from(index).unwrap()));
                }
            }
        }
        rng.shuffle(&mut pending);
        let now = std::time::Instant::now();
        let (due, later): (Vec<_>, Vec<_>) = pending.into_iter().partition(|(t, _, _)| *t <= now);
        pending = later;
        for (_, i, index) in due {
            let part = Message::RecoveryPart(recovery_part_at(height, round, index));
            assert!(peers[i].to_node.send(DATA_CHANNEL, part.encode()).await);
        }
        if abandon && (asked_peers.iter().all(|a| *a) || start.elapsed() > Duration::from_secs(1)) {
            let starved = (0..peers.len()).filter(|&i| !asked_peers[i]).collect();
            return (retried, starved);
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Runs `cfg.heights` heights with one seed. About one height in four
/// first gets a round 0 proposal that is left half served, then a round 1
/// proposal: the peers asked in round 0 still have open requests then.
/// For each of `heights` heights, whether it has a round 1 (about one in
/// four). It uses its own `Rng`, so the poll loop's draws cannot change it.
fn round_one_heights(seed: u64, heights: usize) -> Vec<bool> {
    let mut rng = Rng(seed ^ 0x524F_554E_4431);
    (0..heights).map(|_| rng.below(4) == 0).collect()
}

async fn simulate(seed: u64, cfg: SimConfig) -> SimResult {
    let mut rng = Rng(seed);
    let height_now = Arc::new(std::sync::atomic::AtomicI64::new(0));
    let node = switch(1);
    let reactor = Reactor::new(
        node.node_id(),
        Config {
            store: BlockStore::new(Arc::new(MemBackend::new())).unwrap(),
            mempool: Arc::new(EmptyMempool),
            chain_id: CHAIN_ID.into(),
            block_max_bytes: -1,
        },
    );
    reactor.set_output(Arc::new(|_| {}));
    reactor.start_processing();
    node.add_reactor(Arc::new(Editors(height_now.clone())))
        .unwrap();
    node.add_reactor(reactor.clone()).unwrap();
    node.start().await.unwrap();
    let mut peers = Vec::new();
    for i in 0..cfg.peers {
        let sw = switch(u8::try_from(10 + i).unwrap());
        let hostile = Arc::new(Hostile::default());
        sw.add_reactor(hostile.clone()).unwrap();
        sw.start().await.unwrap();
        sw.dial_peer_with_address(&node.net_address().unwrap())
            .await
            .unwrap();
        let id = sw.node_id();
        wait_for(|| reactor.peer_ids().contains(&id)).await;
        let to_node = sw.get_peer(&node.node_id()).unwrap();
        peers.push(SimPeer {
            sw,
            hostile,
            to_node,
        });
    }

    // The retry ticker runs since the reactor was created. On a busy
    // machine the connections above take about as long as its period, and
    // it then fires during the first height. A commit restarts it.
    reactor.prune(9);
    let mut out = SimResult::default();
    for (step, has_round_one) in round_one_heights(seed, cfg.heights).into_iter().enumerate() {
        let height = 10 + i64::try_from(step).unwrap();
        height_now.store(height, Ordering::SeqCst);
        let start = std::time::Instant::now();
        let mut retried = false;
        if has_round_one {
            reactor.set_consensus_state(height, 0, &pub_key(&proposer()));
            let (r0, starved) =
                sim_proposal(&reactor, &peers, &mut rng, cfg, (height, 0), true).await;
            retried |= r0;
            out.starved.extend(starved.into_iter().map(|i| (height, i)));
            reactor.set_consensus_state(height, 1, &pub_key(&proposer()));
            retried |= sim_proposal(&reactor, &peers, &mut rng, cfg, (height, 1), false)
                .await
                .0;
            out.later_rounds += 1;
        } else {
            reactor.set_consensus_state(height, 0, &pub_key(&proposer()));
            retried |= sim_proposal(&reactor, &peers, &mut rng, cfg, (height, 0), false)
                .await
                .0;
        }
        if retried {
            out.retried.push(height);
        }
        out.slowest_ms = out.slowest_ms.max(start.elapsed().as_millis());
        // Consensus commits the block: prune, which also restarts the
        // retry ticker, as in celestia-core.
        reactor.prune(height);
        for p in &peers {
            p.hostile.got.lock().unwrap().clear();
        }
    }
    for p in &peers {
        p.sw.stop();
    }
    node.stop();
    out
}

/// The heights with a round 1 depend only on the seed: the poll loop's
/// shuffles take a timing-dependent number of draws, so a shared `Rng` made
/// seed 3 run without a round 1 height now and then (main run 50350391649).
#[test]
fn round_one_heights_are_fixed_by_the_seed() {
    for seed in [1, 2, 3] {
        let plan = round_one_heights(seed, 20);
        assert_eq!(plan, round_one_heights(seed, 20));
        assert!(plan.contains(&true), "seed {seed}: no round 1 height");
    }
}

/// #1027 item 14, multi-proposal simulation (coordinator review of
/// #1073): with every peer honest and answering, every block of 20
/// heights completes without the retry, also after a round that was left
/// unserved, and every peer that announces the parts of a proposal is
/// asked for some. A wait that outlives its proposal (the Codex finding
/// on #1073) leaves peers that are never asked again and fails this.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn honest_peers_serve_every_height_without_the_retry() {
    let cfg = SimConfig {
        peers: 5,
        heights: 20,
        max_silent: 0,
        max_delay_ms: 30,
    };
    for seed in [1, 2, 3] {
        let r = simulate(seed, cfg).await;
        assert!(r.later_rounds > 0, "seed {seed}: no round 1 height: {r:?}");
        assert!(
            r.starved.is_empty(),
            "seed {seed}: peers never asked, as (height, peer): {:?}",
            r.starved
        );
        assert!(
            r.retried.is_empty(),
            "seed {seed}: the retry was needed at heights {:?}",
            r.retried
        );
    }
}

/// The same with up to two silent peers per height (`silentPeersTolerated`)
/// and slow peers: every block still completes. The heights that needed
/// the retry are printed for the record (`--nocapture`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[expect(clippy::print_stderr, reason = "the run is reported, not asserted")]
async fn every_height_completes_with_silent_and_slow_peers() {
    let cfg = SimConfig {
        peers: 5,
        heights: 20,
        max_silent: propagation::SILENT_PEERS_TOLERATED,
        max_delay_ms: 300,
    };
    for seed in [11, 12] {
        let r = simulate(seed, cfg).await;
        eprintln!("silent/slow seed {seed}: {r:?}");
    }
}

/// A compact block with a transaction that covers parts 1 and 2 of 4, so
/// parts 0 and 3 hold bytes no mempool has.
fn compact_block_with_two_uncovered_parts(change: impl FnOnce(&mut CompactBlock)) -> CompactBlock {
    compact_block(|cb| {
        cb.blobs = vec![uncovering_blob()];
        change(cb);
    })
}

fn uncovering_blob() -> TxMetaData {
    TxMetaData {
        hash: vec![9; 32],
        start: BLOCK_PART_SIZE_BYTES - 10,
        end: 3 * BLOCK_PART_SIZE_BYTES + 10,
    }
}

/// #1027 item 15 (celestia-core `TestUnrequestedParts`): the peer that
/// sent the compact block may push the parts no mempool can rebuild, each
/// once. Any other part that the node did not ask for is dropped, and the
/// peer stays connected. The other peers learn about a pushed part.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sender_of_a_compact_block_may_push_only_the_uncovered_parts() {
    let p = pair().await;
    let (other_switch, other, other_to_node) = p.add_hostile(3).await;
    let cb = compact_block_with_two_uncovered_parts(|_| {});
    p.send_block(&cb).await;
    wait_for(|| p.proposals().len() == 1).await;

    // A peer that sent no compact block may push nothing.
    let from_other = Message::RecoveryPart(recovery_part(0)).encode();
    assert!(other_to_node.send(DATA_CHANNEL, from_other).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(p.parts().is_empty());

    // A covered part, then the two uncovered ones.
    for index in [1, 0, 3] {
        p.push(recovery_part(index)).await;
    }
    wait_for(|| p.parts() == vec![0, 3]).await;
    let announced = || -> Vec<u32> {
        let got = other.got.lock().unwrap();
        got.iter()
            .filter_map(|(_, m)| match m {
                Message::HaveParts(h) => Some(h.parts.iter().map(|part| part.index)),
                _ => None,
            })
            .flatten()
            .collect()
    };
    wait_for(|| announced() == vec![0, 3]).await;

    // The compact block again does not let the peer push more.
    p.send_block(&cb).await;
    p.push(recovery_part(2)).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(p.parts(), vec![0, 3]);
    assert_eq!(p.node.peers().len(), 2, "no peer is disconnected");
    other_switch.stop();
    p.stop();
}

/// A block with more uncovered parts than a proposer pushes gives no
/// allowance at all, and neither does a commit without a compact block.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unrequested_parts_are_dropped_without_an_allowance() {
    let p = pair().await;
    // No transactions: all four parts are uncovered.
    p.send_block(&compact_block(|_| {})).await;
    wait_for(|| p.proposals().len() == 1).await;
    for index in 0..PARTS {
        p.push(recovery_part(index)).await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(p.parts().is_empty());
    p.stop();

    let p = pair().await;
    let (original, _, _) = block();
    p.reactor.add_commitment(HEIGHT, ROUND, &original.header());
    let mut proven = recovery_part(0);
    proven.proof = Some(original.get_part(0).unwrap().proof);
    p.push(proven.clone()).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(p.parts().is_empty());
    // The same part as an answer to a want is taken.
    p.send(DATA_CHANNEL, &Message::RecoveryPart(proven)).await;
    wait_for(|| p.parts() == vec![0]).await;
    p.stop();
}

/// `TestCachedCompactBlockGrantsPushAllowance`: a compact block that
/// arrived before its round lets its sender push once it is applied. A
/// peer that sent the same block ID with a bad signature may not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_cached_compact_block_lets_only_its_honest_senders_push() {
    let p = pair().await;
    let (forger_switch, _, forger_to_node) = p.add_hostile(3).await;
    let later = compact_block_with_two_uncovered_parts(|cb| cb.proposal.round = ROUND + 1);
    let mut forged = later.clone();
    forged.signature = vec![7; 64];
    p.send_block(&later).await;
    let forged = Message::CompactBlock(Box::new(forged)).encode();
    assert!(forger_to_node.send(DATA_CHANNEL, forged).await);
    tokio::time::sleep(Duration::from_millis(400)).await;
    p.reactor
        .set_consensus_state(HEIGHT, ROUND + 1, &pub_key(&proposer()));
    wait_for(|| p.proposals().len() == 1).await;

    let part_at = |index| recovery_part_at(HEIGHT, ROUND + 1, index);
    let by_forger = Message::RecoveryPart(part_at(0)).encode();
    assert!(forger_to_node.send(DATA_CHANNEL, by_forger).await);
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert!(p.parts().is_empty());
    p.push(part_at(0)).await;
    wait_for(|| p.parts() == vec![0]).await;
    forger_switch.stop();
    p.stop();
}

/// What a peer gets when the node proposes the test block with `blobs`.
async fn messages_of_a_proposal(blobs: Vec<TxMetaData>) -> Vec<Message> {
    let (original, _, _) = block();
    let mut proposal = compact_block(|_| {}).proposal;
    proposal.signature = sign(&proposer(), &proposal.sign_bytes(CHAIN_ID).unwrap());
    let p = pair().await;
    p.reactor
        .propose_block(&proposal, &original, blobs, &Signer(proposer()))
        .unwrap();
    wait_for(|| {
        let got = p.hostile.got.lock().unwrap();
        got.iter().any(|(_, m)| matches!(m, Message::HaveParts(_)))
    })
    .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    p.stop();
    p.take_received().into_iter().map(|(_, m)| m).collect()
}

/// `TestProposePushesUncoveredParts`: the proposer sends the compact
/// block, then the uncovered parts with their proofs, then its haves, so
/// a peer takes the parts and does not ask for them.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proposer_pushes_the_uncovered_parts_before_its_haves() {
    let (original, _, _) = block();
    let got = messages_of_a_proposal(vec![uncovering_blob()]).await;
    assert_eq!(got.len(), 4, "{got:?}");
    assert!(matches!(got[0], Message::CompactBlock(_)));
    for (msg, index) in got[1..3].iter().zip([0_u32, 3]) {
        let Message::RecoveryPart(part) = msg else {
            panic!("{msg:?}");
        };
        let want = original.get_part(index as usize).unwrap();
        assert_eq!(part.index, index);
        assert_eq!(part.data, want.bytes);
        assert_eq!(part.proof.as_ref(), Some(&want.proof));
    }
    let Message::HaveParts(haves) = &got[3] else {
        panic!("{:?}", got[3]);
    };
    let indexes: Vec<u32> = haves.parts.iter().map(|m| m.index).collect();
    assert_eq!(indexes, vec![0, 3, 4, 5, 6, 7]);
}

/// `TestProposeAdvertisesFirstAndLastWhenNothingIsPushed`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proposer_that_pushes_nothing_announces_the_first_and_last_part() {
    // A gap between two transactions.
    let mut second = uncovering_blob();
    second.start = second.end + 5;
    second.end = second.start + 5;
    let got = messages_of_a_proposal(vec![uncovering_blob(), second]).await;
    assert_eq!(got.len(), 2, "{got:?}");
    assert!(matches!(got[0], Message::CompactBlock(_)));
    let Message::HaveParts(haves) = &got[1] else {
        panic!("{:?}", got[1]);
    };
    let indexes: Vec<u32> = haves.parts.iter().map(|m| m.index).collect();
    assert_eq!(indexes, vec![0, 3, 4, 5, 6, 7]);
}
