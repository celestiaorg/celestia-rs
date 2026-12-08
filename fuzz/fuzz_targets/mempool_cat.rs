//! The CAT mempool reactor and pool with hostile peers. Three peers send
//! `SeenTx`, `WantTx` and `Txs` messages for a small set of transactions
//! (valid ones, invalid ones, with sequence gaps) and raw bytes on the
//! three mempool channels, while the node also gets transactions by RPC
//! and commits blocks.
//!
//! The app accepts a transaction `[signer, sequence, priority, ...]`
//! unless the priority byte is 255; a signer's expected sequence moves
//! when a block commits its transaction.
//!
//! Input: a list of operations, `[op, arguments...]` each (see [`step`]).
//!
//! Checked beyond "does not panic":
//! - the pool holds only transactions that the app accepted, each once,
//!   and its size and byte counters match them;
//! - a committed transaction leaves the pool;
//! - the node asks a peer for a transaction (`WantTx`) only if that peer
//!   announced it, sent it, was sent it or was told about it since it
//!   connected (the cases in which Go's reactor records `PeerHasTx`), and
//!   sends a peer only transactions the app accepted; everything it sends
//!   decodes.
#![no_main]

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use celestia_core_proto::abci::{ExecTxResult, RequestCheckTx, ResponseCheckTx};
use celestia_core_proto::tendermint::mempool::{Message, SeenTx, Txs, WantTx, message::Sum};
use libfuzzer_sys::fuzz_target;
use mempool::cat::reactor::{MEMPOOL_DATA_CHANNEL, MEMPOOL_WANTS_CHANNEL};
use mempool::cat::{MempoolPeer, PeerState};
use mempool::{
    AppConnMempool, CachedTx, MEMPOOL_CHANNEL, MempoolConfig, Reactor, ReactorOptions, TxInfo,
    TxKey, TxPool, tx_key,
};
use prost::Message as _;

const PEERS: [&str; 3] = ["peer-a", "peer-b", "peer-c"];
const CHANNELS: [u8; 3] = [MEMPOOL_CHANNEL, MEMPOOL_DATA_CHANNEL, MEMPOOL_WANTS_CHANNEL];
const MAX_OPS: usize = 64;
/// Shorter and longer than the reactor's request timeouts.
const PAUSES: [Duration; 4] = [
    Duration::from_millis(200),
    Duration::from_secs(3),
    Duration::from_secs(70),
    Duration::from_secs(4000),
];
const REJECTED_PRIORITY: u8 = 255;

#[derive(Default)]
struct App {
    /// The next sequence of each signer.
    sequences: Mutex<BTreeMap<u8, u64>>,
}

fn accepted(tx: &[u8]) -> bool {
    tx.len() >= 3 && tx[2] != REJECTED_PRIORITY
}

impl AppConnMempool for App {
    fn check_tx(&self, req: RequestCheckTx) -> Result<ResponseCheckTx, String> {
        if !accepted(&req.tx) {
            return Ok(ResponseCheckTx {
                code: 1,
                gas_wanted: 1,
                log: "rejected".into(),
                ..ResponseCheckTx::default()
            });
        }
        Ok(ResponseCheckTx {
            code: 0,
            gas_wanted: 1,
            address: vec![req.tx[0]],
            sequence: u64::from(req.tx[1]),
            priority: i64::from(req.tx[2]),
            ..ResponseCheckTx::default()
        })
    }
    fn query_sequence(&self, signer: &[u8]) -> Result<u64, String> {
        let sequences = self.sequences.lock().expect("lock");
        Ok(signer
            .first()
            .and_then(|s| sequences.get(s))
            .copied()
            .unwrap_or(0))
    }
}

/// A peer that records what the node sends to it.
struct Peer {
    id: &'static str,
    sent: Mutex<Vec<(u8, Vec<u8>)>>,
}

impl MempoolPeer for Peer {
    fn id(&self) -> String {
        self.id.to_owned()
    }
    fn is_persistent(&self) -> bool {
        self.id == PEERS[0]
    }
    fn peer_state(&self) -> Option<Arc<dyn PeerState>> {
        None
    }
    fn send(&self, ch: u8, msg: Vec<u8>) -> bool {
        self.try_send(ch, msg)
    }
    fn try_send(&self, ch: u8, msg: Vec<u8>) -> bool {
        self.sent.lock().expect("lock").push((ch, msg));
        true
    }
}

/// The transactions of a case: signers 1 to 3, sequences 0 to 3, a few
/// priorities, one rejected by the app.
fn tx(choice: u8) -> Vec<u8> {
    let signer = 1 + choice % 3;
    let sequence = (choice / 3) % 4;
    let priority = match (choice / 12) % 4 {
        0 => 1,
        1 => 9,
        2 => 200,
        _ => REJECTED_PRIORITY,
    };
    vec![signer, sequence, priority, b't', b'x', choice]
}

fn encode(sum: Sum) -> Vec<u8> {
    Message { sum: Some(sum) }.encode_to_vec()
}

struct Script<'a>(&'a [u8]);

impl<'a> Script<'a> {
    fn byte(&mut self) -> Option<u8> {
        let (&first, rest) = self.0.split_first()?;
        self.0 = rest;
        Some(first)
    }
    fn take(&mut self, len: usize) -> &'a [u8] {
        let (bytes, rest) = self.0.split_at(len.min(self.0.len()));
        self.0 = rest;
        bytes
    }
}

struct Node {
    app: Arc<App>,
    pool: Arc<TxPool>,
    reactor: Arc<Reactor>,
    peers: Vec<Arc<Peer>>,
    /// The transaction keys each peer announced, sent, was sent or was
    /// told about.
    announced: Vec<BTreeSet<TxKey>>,
    height: i64,
}

impl Node {
    fn peer(&self, index: usize) -> Arc<dyn MempoolPeer> {
        self.peers[index].clone()
    }

    /// One operation; `None` when the script ends. Returns the time that
    /// passes after it.
    fn step(&mut self, script: &mut Script<'_>) -> Option<Duration> {
        let op = script.byte()?;
        match op % 8 {
            // A peer announces a transaction.
            0 | 1 => {
                let peer = usize::from(script.byte()?) % PEERS.len();
                let tx = tx(script.byte()?);
                // Mostly the real signer and sequence.
                let lie = script.byte()?;
                let seen = SeenTx {
                    tx_key: tx_key(&tx).to_vec(),
                    sequence: u64::from(tx[1]) + u64::from(lie & 3 == 3),
                    signer: if lie & 12 == 12 {
                        Vec::new()
                    } else {
                        vec![tx[0]]
                    },
                };
                if self
                    .reactor
                    .receive(
                        &self.peer(peer),
                        MEMPOOL_CHANNEL,
                        &encode(Sum::SeenTx(seen)),
                    )
                    .is_ok()
                {
                    self.announced[peer].insert(tx_key(&tx));
                }
            }
            // A peer sends a transaction.
            2 => {
                let peer = usize::from(script.byte()?) % PEERS.len();
                let tx = tx(script.byte()?);
                self.announced[peer].insert(tx_key(&tx));
                let txs = Txs { txs: vec![tx] };
                let _ = self.reactor.receive(
                    &self.peer(peer),
                    MEMPOOL_DATA_CHANNEL,
                    &encode(Sum::Txs(txs)),
                );
            }
            // A peer asks for a transaction.
            3 => {
                let peer = usize::from(script.byte()?) % PEERS.len();
                let want = WantTx {
                    tx_key: tx_key(&tx(script.byte()?)).to_vec(),
                };
                let _ = self.reactor.receive(
                    &self.peer(peer),
                    MEMPOOL_WANTS_CHANNEL,
                    &encode(Sum::WantTx(want)),
                );
            }
            // Any bytes on any mempool channel.
            4 => {
                let peer = usize::from(script.byte()?) % PEERS.len();
                let channel = CHANNELS[usize::from(script.byte()?) % CHANNELS.len()];
                let len = usize::from(script.byte()?);
                let bytes = script.take(len);
                let received = self.reactor.receive(&self.peer(peer), channel, bytes);
                // Bytes that are a message count as the operations above.
                match Message::decode(bytes).ok().and_then(|m| m.sum) {
                    Some(Sum::SeenTx(seen)) if received.is_ok() => {
                        if let Ok(key) = TxKey::try_from(seen.tx_key.as_slice()) {
                            self.announced[peer].insert(key);
                        }
                    }
                    Some(Sum::Txs(sent)) => {
                        for tx in &sent.txs {
                            self.announced[peer].insert(tx_key(tx));
                        }
                    }
                    _ => {}
                }
            }
            // A transaction by RPC.
            5 => {
                let _ = self.pool.check_tx(&tx(script.byte()?), TxInfo::default());
            }
            // A block commits the best transactions.
            6 => {
                let count = i64::from(script.byte()? % 4);
                let block = self.pool.reap_max_txs(count);
                self.height += 1;
                {
                    let mut sequences = self.app.sequences.lock().expect("lock");
                    for tx in &block {
                        let bytes = tx.tx();
                        let next = sequences.entry(bytes[0]).or_default();
                        *next = (*next).max(u64::from(bytes[1]) + 1);
                    }
                }
                let results = vec![ExecTxResult::default(); block.len()];
                self.pool
                    .lock()
                    .update(self.height, &block, &results, None, None)
                    .expect("update");
                for tx in &block {
                    assert!(
                        !self.pool.has(&tx.key()),
                        "a committed tx stayed in the pool"
                    );
                }
            }
            // Time passes, or a peer disconnects and connects again.
            _ => {
                let choice = script.byte()?;
                if choice >= 128 {
                    return Some(PAUSES[usize::from(choice >> 4) % PAUSES.len()]);
                }
                let peer = usize::from(choice) % PEERS.len();
                self.reactor.remove_peer(PEERS[peer]);
                self.announced[peer].clear();
                self.reactor.init_peer(self.peer(peer));
            }
        }
        Some(Duration::ZERO)
    }

    fn check(&mut self) {
        let txs: Vec<CachedTx> = self.pool.reap_max_txs(-1);
        let mut keys = BTreeSet::new();
        let mut bytes = 0i64;
        for tx in &txs {
            assert!(accepted(tx.tx()), "the pool holds a tx the app rejected");
            assert!(keys.insert(tx.key()), "the pool holds a tx twice");
            assert!(self.pool.has(&tx.key()));
            bytes += i64::try_from(tx.tx().len()).expect("small");
        }
        assert_eq!(self.pool.size(), txs.len());
        assert_eq!(self.pool.size_bytes(), bytes);

        for (index, peer) in self.peers.iter().enumerate() {
            for (channel, bytes) in peer.sent.lock().expect("lock").drain(..) {
                let message = Message::decode(bytes.as_slice()).expect("the node sends a message");
                match message.sum.expect("the node sends a message") {
                    Sum::WantTx(want) => {
                        assert_eq!(channel, MEMPOOL_WANTS_CHANNEL);
                        let key = TxKey::try_from(want.tx_key.as_slice()).expect("a tx key");
                        assert!(
                            self.announced[index].contains(&key),
                            "asked a peer for a tx it did not announce"
                        );
                    }
                    Sum::Txs(sent) => {
                        assert_eq!(channel, MEMPOOL_DATA_CHANNEL);
                        for tx in &sent.txs {
                            assert!(accepted(tx), "sent a tx the app rejected");
                            // The peer has the tx now, as if it announced it.
                            self.announced[index].insert(tx_key(tx));
                        }
                    }
                    Sum::SeenTx(seen) => {
                        let key = TxKey::try_from(seen.tx_key.as_slice()).expect("a tx key");
                        assert!(self.pool.has(&key) || !self.announced[index].contains(&key));
                        // As in Go (`broadcastSeenTxWithHeight` calls
                        // `PeerHasTx`): a peer that was told about a tx
                        // counts as having it.
                        self.announced[index].insert(key);
                    }
                }
            }
        }
    }
}

async fn run(data: &[u8]) {
    let app = Arc::new(App::default());
    let pool = Arc::new(TxPool::new(MempoolConfig::celestia_app(), app.clone(), 1));
    let reactor = Reactor::new(pool.clone(), ReactorOptions::default()).expect("reactor");
    let peers: Vec<Arc<Peer>> = PEERS
        .iter()
        .map(|id| {
            Arc::new(Peer {
                id,
                sent: Mutex::new(Vec::new()),
            })
        })
        .collect();
    let mut node = Node {
        app,
        pool,
        reactor,
        announced: vec![BTreeSet::new(); peers.len()],
        peers,
        height: 1,
    };
    for index in 0..PEERS.len() {
        node.reactor.init_peer(node.peer(index));
    }
    let mut script = Script(data);
    for _ in 0..MAX_OPS {
        let Some(pause) = node.step(&mut script) else {
            break;
        };
        if !pause.is_zero() {
            tokio::time::advance(pause).await;
        }
        // Lets the reactor's tasks run: the timers that are due and the
        // refresh after a block. The paused clock moves on only when
        // these tasks and their blocking calls are done.
        tokio::time::sleep(Duration::from_millis(1)).await;
        node.check();
    }
}

fuzz_target!(|data: &[u8]| {
    // The reactor's request timers are tasks of this runtime. Its clock is
    // paused: it moves only when an operation says so.
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_time()
        .start_paused(true)
        .build()
        .expect("runtime");
    runtime.block_on(run(data));
});
