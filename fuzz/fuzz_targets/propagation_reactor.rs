//! The block propagation reactor (`Recovery`) with hostile peers. The real
//! reactor gets compact blocks, `HaveParts`, `WantParts` and recovery
//! parts from three peers through `Reactor::receive`, while consensus
//! moves the height and round, adds commitments and prunes. The peers
//! are real `p2p::Peer`s over loopback TCP, made once; what the reactor
//! sends them is read and dropped.
//!
//! A small catalogue holds proposals that the proposer signed: for two
//! heights and two rounds, two different blocks each (the proposer
//! equivocates). The input sends them honestly or changed: a changed
//! signature or part hash, a block signed by another key, parts with
//! changed bytes, parts under another index, wrong proofs, raw bytes.
//! Each block is a list of transactions that the mempool has, and the
//! proposer can sign where they are in the block (correctly, or with a
//! wrong place or key), so the reactor makes parts from the mempool.
//!
//! Input: a list of operations, `[op, a, b, c]` each (see [`run`]).
//!
//! Checked beyond "does not panic":
//! - a proposal goes to consensus only if the proposer signed it, and one
//!   time only (a commitment for another block of that height and round
//!   starts again; not checked after the reactor kept a compact block
//!   for later, because it then forwards from another thread);
//! - a part goes to consensus only if it is an original part of a block
//!   of the catalogue for that height and round, with its bytes;
//! - a valid compact block for the current height and round is forwarded
//!   at once when nothing is known for it, and when it names all its
//!   transactions, the whole block comes from the mempool;
//! - after a peer sends all parts of the accepted block, consensus has
//!   every original part (while the simple model of the reactor's state
//!   is certain);
//! - `get_proposal` gives only catalogue proposals with their parts.
#![no_main]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, OnceLock};

use ctypes::{BLOCK_PART_SIZE_BYTES, BitArray, BlockId, Part, PartSet, Proposal, PubKey, Time};
use kvdb::MemBackend;
use libfuzzer_sys::fuzz_target;
use nodestore::BlockStore;
use p2p::{
    ChannelDescriptor, Envelope, MConnConfig, NetAddress, NodeInfo, NodeInfoOther, NodeKey, Peer,
    ProtocolVersion, Reactor as _, Transport, TransportConfig,
};
use propagation::reactor::{Config, Reactor};
use propagation::types::{
    CompactBlock, HaveParts, Message, PartMetaData, RecoveryPart, TxMetaData, WantParts,
};
use propagation::{
    COMPACT_BLOCK_UID, DATA_CHANNEL, EditorHandle, NoOpEditor, Output, PEER_STATE_EDITOR_KEY,
    Propagator as _, WANT_CHANNEL,
};
use prost::Message as _;

const CHAIN_ID: &str = "fuzz-chain";
const PEERS: usize = 3;
const OPS_MAX: usize = 64;
/// Heights 1 and 2, rounds 0 and 1, blocks A and B.
const ENTRIES: usize = 8;

struct Keys {
    proposer: crypto::ed25519::PrivateKeyBytes,
    proposer_public: PubKey,
    stranger: crypto::ed25519::PrivateKeyBytes,
}

fn keys() -> Keys {
    let proposer = crypto::ed25519::private_key_from_seed(&[41; 32]);
    Keys {
        proposer,
        proposer_public: PubKey::Ed25519(
            crypto::ed25519::public_key_from_private_key(&proposer).expect("key"),
        ),
        stranger: crypto::ed25519::private_key_from_seed(&[42; 32]),
    }
}

/// One signed proposal with its block.
struct Entry {
    index: usize,
    height: i64,
    round: i32,
    compact_block: CompactBlock,
    /// Original parts, then parity parts.
    parts: Vec<Part>,
    originals: usize,
    /// The transactions the block is made of, with their place in it.
    txs: Vec<(TxMetaData, Vec<u8>)>,
}

fn sign(key: &crypto::ed25519::PrivateKeyBytes, bytes: &[u8]) -> Vec<u8> {
    crypto::ed25519::sign(key, bytes).expect("sign").to_vec()
}

fn sign_compact_block(cb: &mut CompactBlock, key: &crypto::ed25519::PrivateKeyBytes) {
    cb.proposal.signature = sign(key, &cb.proposal.sign_bytes(CHAIN_ID).expect("sign bytes"));
    let raw = ctypes::canonical::raw_bytes_message_sign_bytes(
        CHAIN_ID,
        COMPACT_BLOCK_UID,
        &cb.sign_bytes(),
    )
    .expect("sign bytes");
    cb.signature = sign(key, &raw);
}

fn build(index: usize) -> Entry {
    let (height, round) = (1 + (index / 4) as i64, (index / 2 % 2) as i32);
    // One to three original parts; the last one full or short.
    let originals = 1 + index % 3;
    let last_len = if index % 2 == 0 { 777 } else { 65_536 };
    let size = BLOCK_PART_SIZE_BYTES as usize;
    let mut seed = 0x9e37_79b9_7f4a_7c15_u64 ^ (index as u64 + 1) * 0x1234_5678_9abc;
    let mut random = |n: usize| -> Vec<u8> {
        (0..n)
            .map(|_| {
                seed ^= seed << 13;
                seed ^= seed >> 7;
                seed ^= seed << 17;
                seed.to_le_bytes()[2]
            })
            .collect()
    };
    // The block is a list of transactions, each as the mempool message
    // `Txs` encodes it, so that parts can be made from mempool
    // transactions.
    let total = (originals - 1) * size + last_len;
    let mut data = Vec::with_capacity(total);
    let mut txs = Vec::new();
    while data.len() < total {
        let left = total - data.len();
        let tx = if left > 60_000 {
            random(20_000 + txs.len() * 7_919 % 15_000)
        } else if left > 16_390 {
            random(left - 4)
        } else {
            random(left - 3)
        };
        let wrapped = ctypes::proto::mempool::Txs {
            txs: vec![tx.clone()],
        }
        .encode_to_vec();
        let mut hash = vec![0x77; 32];
        hash[0] = index as u8;
        hash[1] = txs.len() as u8;
        hash[2] = 0;
        let meta = TxMetaData {
            hash,
            start: data.len() as u32,
            end: (data.len() + wrapped.len()) as u32,
        };
        data.extend_from_slice(&wrapped);
        txs.push((meta, tx));
    }
    assert_eq!(data.len(), total);
    let original = PartSet::from_data(&data, BLOCK_PART_SIZE_BYTES).expect("part set");
    let (parity, last) =
        propagation::erasure::encode(&original, BLOCK_PART_SIZE_BYTES).expect("encode");
    let mut parts = Vec::new();
    for set in [&original, &parity] {
        for i in 0..originals {
            parts.push(set.get_part(i).expect("a complete part set"));
        }
    }
    let mut compact_block = CompactBlock::default();
    compact_block.bp_hash = parity.hash().to_vec();
    compact_block.proposal = Proposal {
        msg_type: ctypes::vote::PROPOSAL_TYPE,
        height,
        round,
        pol_round: -1,
        block_id: BlockId {
            hash: vec![index as u8 + 1; 32],
            part_set_header: original.header(),
        },
        timestamp: Time::from_unix(1_700_000_000 + index as i64, 0),
        signature: Vec::new(),
    };
    compact_block.last_len = u32::try_from(last).expect("at most a part");
    compact_block.parts_hashes = parts.iter().map(|p| p.proof.leaf_hash.clone()).collect();
    sign_compact_block(&mut compact_block, &keys().proposer);
    Entry {
        index,
        height,
        round,
        compact_block,
        parts,
        originals,
        txs,
    }
}

fn entry(index: u8) -> &'static Entry {
    static BUILT: [OnceLock<Entry>; ENTRIES] = [const { OnceLock::new() }; ENTRIES];
    let index = usize::from(index) % ENTRIES;
    BUILT[index].get_or_init(|| build(index))
}

/// The catalogue entry a proposal is, if any.
fn entry_of(proposal: &Proposal) -> Option<&'static Entry> {
    (0..ENTRIES as u8)
        .map(entry)
        .find(|e| e.compact_block.proposal == *proposal)
}

/// Real peers on loopback TCP. They live for the whole process.
struct Network {
    _runtime: tokio::runtime::Runtime,
    peers: Vec<Arc<Peer>>,
    _remotes: Vec<Arc<Peer>>,
    self_key: NodeKey,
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
        channels: vec![DATA_CHANNEL, WANT_CHANNEL],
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
        let descs: Vec<ChannelDescriptor> = [(WANT_CHANNEL, 145), (DATA_CHANNEL, 140)]
            .into_iter()
            .map(|(id, priority)| {
                ChannelDescriptor {
                    send_queue_capacity: 20_000,
                    recv_message_capacity: propagation::reactor::MAX_MSG_SIZE,
                    ..ChannelDescriptor::new(id, priority)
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
        for peer in &peers {
            peer.set(
                PEER_STATE_EDITOR_KEY,
                Arc::new(EditorHandle(Arc::new(NoOpEditor))),
            );
        }
        Network {
            _runtime: runtime,
            peers,
            _remotes: remotes,
            self_key,
        }
    })
}

/// The mempool has every transaction of the catalogue blocks. A key
/// names the block and the transaction; with the third byte set, the
/// mempool gives the transaction after it (a proposer that signs wrong
/// keys).
struct KnownTxs;

impl propagation::Mempool for KnownTxs {
    fn get_tx_by_key(&self, key: &[u8; 32]) -> Option<Vec<u8>> {
        if usize::from(key[0]) >= ENTRIES || key[3..] != [0x77; 29] {
            return None;
        }
        let txs = &entry(key[0]).txs;
        let (_, tx) = txs.get(usize::from(key[1]) + usize::from(key[2]))?;
        Some(tx.clone())
    }
}

/// What the harness knows of the reactor's state.
struct Model {
    height: i64,
    round: i32,
    proposer_set: bool,
    started: bool,
    max_bytes: i64,
    connected: [bool; PEERS],
    /// The block the reactor holds for a height and round.
    held: BTreeMap<(i64, i32), usize>,
    /// False once the reactor may hold something the model does not know
    /// (a compact block kept for later, applied on another thread).
    certain: bool,
    /// Outputs already checked.
    seen: usize,
    /// Proposals given to consensus: height, round and catalogue index.
    forwarded: BTreeSet<(i64, i32, usize)>,
    /// Original parts given to consensus since the block was taken.
    delivered: BTreeMap<(i64, i32), BTreeSet<u32>>,
}

impl Model {
    fn relevant(&self, height: i64, round: i32) -> bool {
        height >= self.height && round >= self.round
    }

    /// Checks the new outputs.
    fn check(&mut self, outputs: &Mutex<Vec<Output>>) {
        let outputs = outputs.lock().expect("outputs");
        for output in &outputs[self.seen..] {
            match output {
                Output::Proposal { proposal, .. } => {
                    let bytes = proposal.sign_bytes(CHAIN_ID).expect("sign bytes");
                    assert!(
                        keys()
                            .proposer_public
                            .verify_signature(&bytes, &proposal.signature),
                        "forwarded a proposal the proposer did not sign"
                    );
                    let e = entry_of(proposal).expect("forwarded an unknown proposal");
                    // A proposal that the reactor kept for later goes to
                    // consensus from another thread, at any time: the
                    // order of the outputs is then not known.
                    let first = self.forwarded.insert((e.height, e.round, e.index));
                    assert!(first || !self.certain, "forwarded one proposal two times");
                }
                Output::Part {
                    height,
                    round,
                    part,
                } => {
                    let known = (0..ENTRIES as u8).map(entry).any(|e| {
                        (e.height, e.round) == (*height, *round)
                            && (part.index as usize) < e.originals
                            && e.parts[part.index as usize].bytes == part.bytes
                    });
                    assert!(known, "gave consensus a part of no known block");
                    if self.certain
                        && let Some(held) = self.held.get(&(*height, *round))
                    {
                        let e = entry(*held as u8);
                        assert_eq!(
                            e.parts.get(part.index as usize).map(|p| &p.bytes),
                            Some(&part.bytes),
                            "gave consensus a part of another block"
                        );
                    }
                    self.delivered
                        .entry((*height, *round))
                        .or_default()
                        .insert(part.index);
                }
            }
        }
        self.seen = outputs.len();
    }
}

fn run(data: &[u8]) {
    let net = network();
    let reactor = Reactor::new(
        net.self_key.id(),
        Config {
            store: BlockStore::new(Arc::new(MemBackend::new())).expect("block store"),
            mempool: Arc::new(KnownTxs),
            chain_id: CHAIN_ID.into(),
            block_max_bytes: -1,
        },
    );
    let outputs: Arc<Mutex<Vec<Output>>> = Arc::default();
    {
        let outputs = Arc::clone(&outputs);
        reactor.set_output(Arc::new(move |o| outputs.lock().expect("outputs").push(o)));
    }
    for peer in &net.peers {
        reactor.init_peer(peer).expect("init peer");
        reactor.add_peer(peer);
    }
    let mut model = Model {
        height: 0,
        round: 0,
        proposer_set: false,
        started: false,
        max_bytes: -1,
        connected: [true; PEERS],
        held: BTreeMap::new(),
        certain: true,
        seen: 0,
        forwarded: BTreeSet::new(),
        delivered: BTreeMap::new(),
    };
    let receive = |peer: usize, channel: u8, message: Vec<u8>| {
        let _ = reactor.receive(Envelope {
            src: net.peers[peer].clone(),
            channel_id: channel,
            message,
        });
    };

    for op in data.chunks_exact(4).take(OPS_MAX) {
        let [kind, a, b, c] = [op[0], op[1], op[2], op[3]];
        let peer = usize::from(a) % PEERS;
        let e = entry(b);
        let index = usize::from(b) % ENTRIES;
        let at = (e.height, e.round);
        match kind % 10 {
            // A compact block.
            0 => {
                let mut cb = e.compact_block.clone();
                let honest = c % 8 < 4;
                match c % 8 {
                    // The proposer also signs where the transactions are:
                    // all of them, some of them, or with one wrong place
                    // or key.
                    1..=3 => {
                        cb.blobs = e
                            .txs
                            .iter()
                            .enumerate()
                            .filter(|(k, _)| c % 8 != 2 || (a >> (k % 8)) & 1 == 1)
                            .map(|(_, (meta, _))| meta.clone())
                            .collect();
                        if c % 8 == 3 && !cb.blobs.is_empty() {
                            let n = cb.blobs.len();
                            let blob = &mut cb.blobs[usize::from(a) % n];
                            let shift = u32::from(c >> 3) + 1;
                            match a >> 4 & 7 {
                                0 => blob.start = blob.start.wrapping_add(shift),
                                1 => blob.end = blob.end.wrapping_sub(shift),
                                2 => {
                                    blob.start = blob.start.wrapping_add(shift);
                                    blob.end = blob.end.wrapping_add(shift);
                                }
                                3 => blob.hash[2] = 1,
                                4 => std::mem::swap(&mut blob.start, &mut blob.end),
                                5 => blob.end = u32::MAX - u32::from(c),
                                6 => blob.hash.truncate(usize::from(c) % 32),
                                _ => {
                                    let copy = blob.clone();
                                    cb.blobs.push(copy);
                                }
                            }
                        }
                        let raw = ctypes::canonical::raw_bytes_message_sign_bytes(
                            CHAIN_ID,
                            COMPACT_BLOCK_UID,
                            &cb.sign_bytes(),
                        )
                        .expect("sign bytes");
                        cb.signature = sign(&keys().proposer, &raw);
                    }
                    4 => cb.signature[usize::from(a) % 64] ^= 1 << (c >> 5),
                    5 => cb.proposal.signature[usize::from(a) % 64] ^= 1 << (c >> 5),
                    6 => {
                        let n = cb.parts_hashes.len();
                        cb.parts_hashes[usize::from(a) % n][0] ^= 1;
                    }
                    7 => sign_compact_block(&mut cb, &keys().stranger),
                    _ => {}
                }
                let max = if model.max_bytes == -1 {
                    i64::MAX
                } else {
                    (model.max_bytes - 1) / i64::from(BLOCK_PART_SIZE_BYTES) + 1
                };
                // A message that fails `ValidateBasic` does not decode.
                let valid_now = honest
                    && cb.validate_basic().is_ok()
                    && model.proposer_set
                    && at == (model.height, model.round)
                    && e.originals as i64 <= max;
                let expect_forward = valid_now && model.certain && !model.held.contains_key(&at);
                if !valid_now {
                    // The reactor may keep it and apply it later, on
                    // another thread.
                    model.certain = false;
                }
                let before = outputs.lock().expect("outputs").len();
                receive(
                    peer,
                    DATA_CHANNEL,
                    Message::CompactBlock(Box::new(cb)).encode(),
                );
                if expect_forward {
                    let forwarded = matches!(
                        outputs.lock().expect("outputs").get(before),
                        Some(Output::Proposal { proposal, .. })
                            if *proposal == e.compact_block.proposal
                    );
                    assert!(forwarded, "a valid compact block was not forwarded");
                    model.held.insert(at, index);
                    model.delivered.remove(&at);
                    if c % 8 == 1 {
                        // The mempool has every transaction: the block is
                        // complete without a part from a peer.
                        model.check(&outputs);
                        assert_eq!(
                            model.delivered.get(&at).map_or(0, BTreeSet::len),
                            e.originals,
                            "the block was not made from the mempool"
                        );
                    }
                }
            }
            // Haves.
            1 => {
                let parts = (0..e.parts.len())
                    .filter(|i| (c >> (i % 8)) & 1 == 1)
                    .map(|i| PartMetaData {
                        index: i as u32 + u32::from(a >> 7),
                        hash: if a & 0x40 == 0 {
                            e.parts[i].proof.leaf_hash.clone()
                        } else {
                            vec![c; 32]
                        },
                    })
                    .collect();
                let haves = HaveParts {
                    height: e.height,
                    round: e.round,
                    parts,
                };
                receive(peer, DATA_CHANNEL, Message::HaveParts(haves).encode());
            }
            // Wants.
            2 => {
                let size = e.parts.len() + usize::from(a >> 7);
                let wants = WantParts {
                    parts: BitArray::from_fn(size, |i| (c >> (i % 8)) & 1 == 1),
                    height: e.height,
                    round: e.round,
                    prove: a & 0x40 != 0,
                    missing_parts_count: i32::from(c % 7),
                };
                receive(peer, WANT_CHANNEL, Message::WantParts(wants).encode());
            }
            // One recovery part.
            3 => {
                let i = usize::from(c) % e.parts.len();
                let honest = &e.parts[i];
                let mut part = RecoveryPart {
                    height: e.height,
                    round: e.round,
                    index: i as u32,
                    data: honest.bytes.clone(),
                    proof: (a & 0x40 != 0).then(|| honest.proof.clone()),
                };
                match a >> 3 & 7 {
                    1 => {
                        let n = part.data.len();
                        part.data[usize::from(c) * 251 % n] ^= 1 << (a % 8);
                    }
                    2 => part.index = (part.index + 1) % e.parts.len() as u32,
                    3 => part.data.truncate(part.data.len() / 2),
                    4 => part.proof = Some(e.parts[(i + 1) % e.parts.len()].proof.clone()),
                    5 => part.index = e.parts.len() as u32 + u32::from(c),
                    6 => part.proof = Some(entry(b ^ 1).parts[0].proof.clone()),
                    _ => {}
                }
                // Half of them as an answer to a want, the others unasked.
                if b & 0x80 == 0 {
                    reactor.expect_part(&net.peers[peer].id(), part.height, part.round, part.index);
                }
                receive(peer, DATA_CHANNEL, Message::RecoveryPart(part).encode());
            }
            // Bytes on one of the channels.
            4 => {
                let start = usize::from(b) % data.len();
                let end = (start + usize::from(c)).min(data.len());
                let channel = if a & 0x80 == 0 {
                    DATA_CHANNEL
                } else {
                    WANT_CHANNEL
                };
                receive(peer, channel, data[start..end].to_vec());
            }
            // Consensus enters a height and round (never an older height).
            5 => {
                model.height = model.height.max(1 + i64::from(a & 1));
                model.round = i32::from(b & 1);
                model.proposer_set = true;
                reactor.set_consensus_state(model.height, model.round, &keys().proposer_public);
                if !model.started || c & 1 == 1 {
                    reactor.start_processing();
                    model.started = true;
                }
            }
            // Consensus saw a commit for a block it does not have.
            6 => {
                if e.height >= model.height {
                    let header = e.compact_block.proposal.block_id.part_set_header.clone();
                    reactor.add_commitment(e.height, e.round, &header);
                    // A commitment for another block replaces the block
                    // the reactor holds; that block can come again later.
                    model
                        .forwarded
                        .retain(|(h, r, i)| (*h, *r) != at || *i == index);
                    if model.held.get(&at) != Some(&index) {
                        model.held.insert(at, index);
                        model.delivered.remove(&at);
                        model.height = e.height;
                        model.round = 0;
                    }
                }
            }
            // Other calls of consensus, and peers that come and go.
            7 => match a % 6 {
                0 => {
                    let committed = model.height.max(i64::from(b % 3));
                    reactor.prune(committed);
                    model.height = committed;
                    model.held.retain(|(h, _), _| *h >= committed);
                }
                1 => {
                    model.max_bytes = if b & 1 == 0 {
                        -1
                    } else {
                        1 + i64::from(c) * 1024
                    };
                    reactor.set_block_max_bytes(model.max_bytes);
                }
                2 => reactor.retry_wants(),
                3 => {
                    let _ = reactor.is_catching_up();
                    let _ = reactor.cached_parts(e.height, e.round);
                }
                4 => {
                    if model.connected[peer] {
                        reactor.remove_peer(&net.peers[peer], "fuzz");
                    } else if reactor.init_peer(&net.peers[peer]).is_ok() {
                        reactor.add_peer(&net.peers[peer]);
                    }
                    model.connected[peer] = !model.connected[peer];
                }
                _ => {
                    if let Some((proposal, parts)) = reactor.get_proposal(e.height, e.round) {
                        // A commitment holds a placeholder without a signature.
                        if let Some(held) = entry_of(&proposal) {
                            for i in 0..held.originals {
                                if let Some(part) = parts.get_part(i) {
                                    assert_eq!(part.bytes, held.parts[i].bytes);
                                }
                            }
                        } else {
                            assert!(proposal.signature.is_empty(), "an unknown proposal is held");
                        }
                    }
                }
            },
            // A peer that was asked for every part of a block sends them,
            // with proofs.
            _ => {
                let order = usize::from(c);
                for k in 0..e.parts.len() {
                    let n = e.parts.len();
                    let i = if order % 2 == 0 {
                        (k + order) % n
                    } else {
                        (n - 1 - k + order) % n
                    };
                    let honest = &e.parts[i];
                    let part = RecoveryPart {
                        height: e.height,
                        round: e.round,
                        index: i as u32,
                        data: honest.bytes.clone(),
                        proof: Some(honest.proof.clone()),
                    };
                    reactor.expect_part(&net.peers[peer].id(), e.height, e.round, part.index);
                    receive(peer, DATA_CHANNEL, Message::RecoveryPart(part).encode());
                }
                model.check(&outputs);
                if model.certain
                    && model.started
                    && model.connected[peer]
                    && model.held.get(&at) == Some(&index)
                    && model.relevant(e.height, e.round)
                {
                    let delivered = model.delivered.get(&at).map_or(0, BTreeSet::len);
                    assert_eq!(
                        delivered, e.originals,
                        "consensus does not have the block after all its parts came"
                    );
                }
            }
        }
        model.check(&outputs);
    }
    reactor.on_stop();
    model.check(&outputs);
}

fuzz_target!(|data: &[u8]| run(data));
