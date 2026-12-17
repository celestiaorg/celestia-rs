//! Two Rust nodes over loopback p2p: one serves a multi-chunk snapshot
//! through its statesync reactor, the other discovers it, fetches every
//! chunk (one of them is first served corrupted and refetched) and
//! restores it (cf. celestia-core `statesync/reactor_test.go`).
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::sync::{Arc, Mutex};
use std::time::Duration;

use celestia_core_proto::tendermint::abci;
use ctypes::Commit;
use p2p::{MConnConfig, NodeInfo, NodeKey, ProtocolVersion, Switch, SwitchConfig};
use statesync::syncer::Config;
use statesync::{AppConn, Reactor, State, StateProvider};

const CHUNKS: u32 = 6;
const HEIGHT: u64 = 7;

fn body(i: u32) -> Vec<u8> {
    vec![u8::try_from(i).unwrap(); 1000 + 10 * usize::try_from(i).unwrap()]
}

/// Serves one snapshot.
struct Server;

impl AppConn for Server {
    fn list_snapshots(&self) -> Result<abci::ResponseListSnapshots, String> {
        Ok(abci::ResponseListSnapshots {
            snapshots: vec![
                abci::Snapshot {
                    height: HEIGHT,
                    format: 1,
                    chunks: CHUNKS,
                    hash: vec![9; 32],
                    metadata: vec![1],
                },
                abci::Snapshot {
                    height: 3,
                    format: 1,
                    chunks: 1,
                    hash: vec![8; 32],
                    metadata: vec![],
                },
            ],
        })
    }
    fn load_snapshot_chunk(
        &self,
        req: abci::RequestLoadSnapshotChunk,
    ) -> Result<abci::ResponseLoadSnapshotChunk, String> {
        assert_eq!((req.height, req.format), (HEIGHT, 1));
        Ok(abci::ResponseLoadSnapshotChunk {
            chunk: if req.chunk < CHUNKS {
                body(req.chunk)
            } else {
                vec![]
            },
        })
    }
    fn offer_snapshot(
        &self,
        _: abci::RequestOfferSnapshot,
    ) -> Result<abci::ResponseOfferSnapshot, String> {
        Err("server only".into())
    }
    fn apply_snapshot_chunk(
        &self,
        _: abci::RequestApplySnapshotChunk,
    ) -> Result<abci::ResponseApplySnapshotChunk, String> {
        Err("server only".into())
    }
    fn info(&self, _: abci::RequestInfo) -> Result<abci::ResponseInfo, String> {
        Err("server only".into())
    }
}

/// Restores: checks every chunk, asks for chunk 2 to be refetched once.
#[derive(Default)]
struct Client {
    applied: Mutex<Vec<u32>>,
    refetched: Mutex<bool>,
}

impl AppConn for Client {
    fn list_snapshots(&self) -> Result<abci::ResponseListSnapshots, String> {
        Ok(abci::ResponseListSnapshots::default())
    }
    fn load_snapshot_chunk(
        &self,
        _: abci::RequestLoadSnapshotChunk,
    ) -> Result<abci::ResponseLoadSnapshotChunk, String> {
        Ok(abci::ResponseLoadSnapshotChunk::default())
    }
    fn offer_snapshot(
        &self,
        req: abci::RequestOfferSnapshot,
    ) -> Result<abci::ResponseOfferSnapshot, String> {
        let s = req.snapshot.unwrap();
        assert_eq!((s.height, s.chunks), (HEIGHT, CHUNKS));
        assert_eq!(req.app_hash, vec![7u8; 32]);
        Ok(abci::ResponseOfferSnapshot {
            result: abci::response_offer_snapshot::Result::Accept as i32,
        })
    }
    fn apply_snapshot_chunk(
        &self,
        req: abci::RequestApplySnapshotChunk,
    ) -> Result<abci::ResponseApplySnapshotChunk, String> {
        use abci::response_apply_snapshot_chunk::Result as R;
        assert_eq!(req.chunk, body(req.index));
        assert!(!req.sender.is_empty());
        self.applied.lock().unwrap().push(req.index);
        let mut refetched = self.refetched.lock().unwrap();
        if req.index == 2 && !*refetched {
            *refetched = true;
            return Ok(abci::ResponseApplySnapshotChunk {
                result: R::Retry as i32,
                refetch_chunks: vec![2],
                reject_senders: vec![],
            });
        }
        Ok(abci::ResponseApplySnapshotChunk {
            result: R::Accept as i32,
            ..Default::default()
        })
    }
    fn info(&self, _: abci::RequestInfo) -> Result<abci::ResponseInfo, String> {
        Ok(abci::ResponseInfo {
            app_version: 10,
            last_block_height: i64::try_from(HEIGHT).unwrap(),
            last_block_app_hash: vec![7u8; 32],
            ..Default::default()
        })
    }
}

struct Trusted;

impl StateProvider for Trusted {
    fn app_hash(&self, h: u64) -> light::Result<Vec<u8>> {
        Ok(vec![u8::try_from(h).unwrap(); 32])
    }
    fn commit(&self, h: u64) -> light::Result<Commit> {
        Ok(Commit {
            height: i64::try_from(h).unwrap(),
            ..Commit::default()
        })
    }
    fn state(&self, h: u64) -> light::Result<State> {
        let mut s = statesync::empty_state("c", ctypes::Consensus { block: 11, app: 10 }, 1);
        s.last_block_height = i64::try_from(h).unwrap();
        s.consensus_params.version.app = 10;
        Ok(s)
    }
}

fn node(
    seed: u8,
    persistent: Vec<String>,
    conn: Arc<dyn AppConn>,
    tmp: &std::path::Path,
) -> (Switch, Arc<Reactor>) {
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: "ss-test".into(),
        version: "0.38.17".into(),
        moniker: format!("node{seed}"),
        ..NodeInfo::default()
    };
    let cfg = SwitchConfig {
        listen_address: Some("tcp://127.0.0.1:0".into()),
        allow_duplicate_ip: true,
        persistent_peers: persistent,
        mconn: MConnConfig {
            flush_throttle: Duration::from_millis(5),
            ..MConnConfig::default()
        },
        ..SwitchConfig::default()
    };
    let sw = Switch::new(cfg, NodeKey::from_seed(&[seed; 32]), info).unwrap();
    let r = Arc::new(Reactor::new(
        Config {
            temp_dir: tmp.to_path_buf(),
            chunk_request_timeout: Duration::from_secs(2),
            ..Config::default()
        },
        conn,
    ));
    sw.add_reactor(r.clone()).unwrap();
    (sw, r)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn sync_between_rust_nodes() {
    let tmp = tempfile::tempdir().unwrap();
    let (server, server_r) = node(1, vec![], Arc::new(Server), tmp.path());
    server.start().await.unwrap();
    let addr = format!("{}", server.net_address().unwrap());
    let client_conn = Arc::new(Client::default());
    let (client, client_r) = node(2, vec![addr], client_conn.clone(), tmp.path());
    client.start().await.unwrap();

    // the server answers snapshot listings from its app (newest first)
    let recent = server_r.recent_snapshots(10).unwrap();
    assert_eq!(
        recent.iter().map(|s| s.height).collect::<Vec<_>>(),
        vec![HEIGHT, 3]
    );

    let (state, commit) = tokio::task::spawn_blocking(move || {
        client_r.sync(Arc::new(Trusted), Duration::from_secs(5))
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(state.last_block_height, 7);
    assert_eq!(commit.height, 7);
    let applied = client_conn.applied.lock().unwrap().clone();
    assert_eq!(applied, vec![0, 1, 2, 2, 3, 4, 5]);
    // the temp dir holds no leftover chunk files
    assert_eq!(std::fs::read_dir(tmp.path()).unwrap().count(), 0);
    client.stop();
    server.stop();
}

/// `stop_sync` (node shutdown) ends a running sync that is still
/// discovering snapshots, and makes later syncs return at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn stop_sync_interrupts_discovery() {
    let tmp = tempfile::tempdir().unwrap();
    let (_sw, r) = node(3, vec![], Arc::new(Client::default()), tmp.path());
    let r2 = Arc::clone(&r);
    let start = std::time::Instant::now();
    let task =
        tokio::task::spawn_blocking(move || r2.sync(Arc::new(Trusted), Duration::from_secs(60)));
    tokio::time::sleep(Duration::from_millis(300)).await;
    r.stop_sync();
    let got = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("sync did not stop")
        .unwrap();
    assert_eq!(got.err(), Some(statesync::SyncError::Stopped));
    assert!(start.elapsed() < Duration::from_secs(5));
    // stopped for good: a new sync does not start discovering
    let r3 = Arc::clone(&r);
    let again =
        tokio::task::spawn_blocking(move || r3.sync(Arc::new(Trusted), Duration::from_secs(60)));
    let got = tokio::time::timeout(Duration::from_secs(2), again)
        .await
        .expect("stopped reactor started a sync")
        .unwrap();
    assert_eq!(got.err(), Some(statesync::SyncError::Stopped));
}

/// While no snapshot is known, each discovery round redials the persistent
/// peers that are not connected. The switch's own redial schedule decays
/// (20 tries, then exponential backoff), so on a network where the peers
/// that serve snapshots are mostly at their inbound limit, a node that
/// only follows that schedule can wait many minutes for the next try.
/// Here the persistent peer was dropped without a reconnect loop, so only
/// the discovery round can bring it back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn discovery_round_redials_persistent_peers() {
    let tmp = tempfile::tempdir().unwrap();
    let (server, _server_r) = node(4, vec![], Arc::new(Server), tmp.path());
    server.start().await.unwrap();
    let addr = format!("{}", server.net_address().unwrap());
    let (client, client_r) = node(5, vec![addr], Arc::new(Client::default()), tmp.path());
    client.start().await.unwrap();
    for _ in 0..200 {
        if !client.peers().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let peer = client.get_peer(&server.node_id()).expect("connected");
    // A graceful stop does not start the switch's reconnect loop.
    client.stop_peer_gracefully(&peer, "STATESYNC");
    assert!(client.peers().is_empty());

    let r = Arc::clone(&client_r);
    let task =
        tokio::task::spawn_blocking(move || r.sync(Arc::new(Trusted), Duration::from_secs(5)));
    let got = tokio::time::timeout(Duration::from_secs(30), task).await;
    if got.is_err() {
        client_r.stop_sync();
    }
    let (state, _commit) = got
        .expect("no discovery round redialed the persistent peer")
        .unwrap()
        .unwrap();
    assert_eq!(state.last_block_height, 7);
    client.stop();
    server.stop();
}

/// Restore and refetch a chunk through the configured RPC server with no P2P peers.
#[test]
fn restore_over_rpc_without_peers() {
    use std::io::{BufRead as _, BufReader, Write as _};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let server = std::thread::spawn(move || {
        for _ in 0..CHUNKS + 2 {
            let (mut socket, _) = listener.accept().unwrap();
            let mut lines = BufReader::new(&socket).lines();
            let request = lines.next().unwrap().unwrap();
            for line in lines {
                if line.unwrap().is_empty() {
                    break;
                }
            }
            let path = request.split_whitespace().nth(1).unwrap();
            let reply = if path == "/snapshots" {
                serde_json::to_value(Server.list_snapshots().unwrap()).unwrap()
            } else {
                let index = path
                    .strip_prefix("/snapshot_chunk?height=7&format=1&index=")
                    .unwrap()
                    .parse::<u32>()
                    .unwrap();
                serde_json::to_value(abci::ResponseLoadSnapshotChunk { chunk: body(index) })
                    .unwrap()
            };
            let data = serde_json::json!({"jsonrpc":"2.0","id":-1,"result":reply}).to_string();
            write!(
                socket,
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{data}",
                data.len()
            )
            .unwrap();
        }
    });
    let tmp = tempfile::tempdir().unwrap();
    let client = Arc::new(Client::default());
    let r = Arc::new(Reactor::new(
        Config {
            temp_dir: tmp.path().into(),
            ..Config::default()
        },
        client.clone(),
    ));
    let stop = Arc::clone(&r);
    let (done, wait) = std::sync::mpsc::channel();
    let watchdog = std::thread::spawn(move || {
        if wait.recv_timeout(Duration::from_secs(20)).is_err() {
            stop.stop_sync();
        }
    });
    let (state, commit) = r
        .sync_with_rpc(Arc::new(Trusted), Duration::from_secs(5), &[base])
        .unwrap();
    done.send(()).unwrap();
    watchdog.join().unwrap();
    server.join().unwrap();
    assert_eq!((state.last_block_height, commit.height), (7, 7));
    assert_eq!(*client.applied.lock().unwrap(), [0, 1, 2, 2, 3, 4, 5]);
}

// ---------------------------------------------------------------------
// A serving node against a peer that speaks the protocol by hand.

use celestia_core_proto::tendermint::statesync as sspb;
use statesync::messages::Msg;
use statesync::{CHUNK_CHANNEL, SNAPSHOT_CHANNEL};

/// An app with 14 snapshots (one height has two formats), listed in no
/// order. Chunk `i` of a snapshot at height `h` is `[h, i]` repeated.
struct Archive {
    fail_chunks: bool,
}

fn archive_chunk(height: u64, index: u32) -> Vec<u8> {
    [u8::try_from(height).unwrap(), u8::try_from(index).unwrap()].repeat(50)
}

impl AppConn for Archive {
    fn list_snapshots(&self) -> Result<abci::ResponseListSnapshots, String> {
        let mut snapshots: Vec<abci::Snapshot> = [5u64, 13, 2, 9, 1, 12, 7, 3, 11, 8, 4, 10, 6]
            .into_iter()
            .map(|height| abci::Snapshot {
                height,
                format: 1,
                chunks: 3,
                hash: vec![u8::try_from(height).unwrap(); 32],
                metadata: vec![],
            })
            .collect();
        snapshots.insert(
            4,
            abci::Snapshot {
                height: 13,
                format: 2,
                chunks: 3,
                hash: vec![99; 32],
                metadata: vec![2],
            },
        );
        Ok(abci::ResponseListSnapshots { snapshots })
    }
    fn load_snapshot_chunk(
        &self,
        req: abci::RequestLoadSnapshotChunk,
    ) -> Result<abci::ResponseLoadSnapshotChunk, String> {
        if self.fail_chunks {
            return Err("disk error".into());
        }
        Ok(abci::ResponseLoadSnapshotChunk {
            chunk: if req.chunk < 3 {
                archive_chunk(req.height, req.chunk)
            } else {
                vec![]
            },
        })
    }
    fn offer_snapshot(
        &self,
        _: abci::RequestOfferSnapshot,
    ) -> Result<abci::ResponseOfferSnapshot, String> {
        Err("server only".into())
    }
    fn apply_snapshot_chunk(
        &self,
        _: abci::RequestApplySnapshotChunk,
    ) -> Result<abci::ResponseApplySnapshotChunk, String> {
        Err("server only".into())
    }
    fn info(&self, _: abci::RequestInfo) -> Result<abci::ResponseInfo, String> {
        Err("server only".into())
    }
}

/// The hand-driven peer: records what it gets.
#[derive(Default)]
struct RawSync {
    got: Mutex<Vec<(u8, Msg)>>,
}

impl p2p::Reactor for RawSync {
    fn name(&self) -> String {
        "RAWSYNC".into()
    }
    fn channels(&self) -> Vec<p2p::ChannelDescriptor> {
        [SNAPSHOT_CHANNEL, CHUNK_CHANNEL]
            .into_iter()
            .map(|ch| p2p::ChannelDescriptor {
                send_queue_capacity: 20,
                ..p2p::ChannelDescriptor::new(ch, 5)
            })
            .collect()
    }
    fn receive(&self, env: p2p::Envelope) -> Result<(), String> {
        let msg = Msg::decode(&env.message)?;
        self.got.lock().unwrap().push((env.channel_id, msg));
        Ok(())
    }
}

struct Served {
    node: Switch,
    peer_sw: Switch,
    raw: Arc<RawSync>,
    to_node: Arc<p2p::Peer>,
    _tmp: tempfile::TempDir,
}

async fn wait_until(mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("condition not reached");
}

async fn served(seed: u8, fail_chunks: bool) -> Served {
    let tmp = tempfile::tempdir().unwrap();
    let (node, _reactor) = node(seed, vec![], Arc::new(Archive { fail_chunks }), tmp.path());
    node.start().await.unwrap();
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: "ss-test".into(),
        version: "0.38.17".into(),
        moniker: "raw".into(),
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
    let peer_sw = Switch::new(cfg, NodeKey::from_seed(&[seed + 100; 32]), info).unwrap();
    let raw = Arc::new(RawSync::default());
    peer_sw.add_reactor(raw.clone()).unwrap();
    peer_sw.start().await.unwrap();
    peer_sw
        .dial_peer_with_address(&node.net_address().unwrap())
        .await
        .unwrap();
    wait_until(|| node.peers().len() == 1).await;
    let to_node = peer_sw.get_peer(&node.node_id()).unwrap();
    Served {
        node,
        peer_sw,
        raw,
        to_node,
        _tmp: tmp,
    }
}

impl Served {
    async fn send(&self, ch: u8, msg: &Msg) {
        assert!(self.to_node.send(ch, msg.encode()).await);
    }
    fn got(&self) -> Vec<(u8, Msg)> {
        self.raw.got.lock().unwrap().clone()
    }
    fn stop(&self) {
        self.node.stop();
        self.peer_sw.stop();
    }
}

fn chunk_request(height: u64, index: u32) -> Msg {
    Msg::ChunkRequest(sspb::ChunkRequest {
        height,
        format: 1,
        index,
    })
}

/// A node answers a snapshot request with its 10 newest snapshots, the
/// newest first, however many the app keeps. It serves a chunk as the
/// app has it and says so when the chunk does not exist.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_node_serves_its_newest_snapshots_and_their_chunks() {
    let s = served(40, false).await;
    s.send(SNAPSHOT_CHANNEL, &Msg::SnapshotsRequest).await;
    wait_until(|| s.got().len() >= 10).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let offers: Vec<(u64, u32, Vec<u8>)> = s
        .got()
        .into_iter()
        .map(|(ch, m)| match m {
            Msg::SnapshotsResponse(r) => {
                assert_eq!(ch, SNAPSHOT_CHANNEL);
                assert_eq!(r.chunks, 3);
                (r.height, r.format, r.hash)
            }
            other => panic!("{other:?}"),
        })
        .collect();
    assert_eq!(offers.len(), 10, "{offers:?}");
    let mut sorted = offers.clone();
    sorted.sort_by(|a, b| b.0.cmp(&a.0).then(b.1.cmp(&a.1)));
    let want: Vec<(u64, u32)> = vec![
        (13, 2),
        (13, 1),
        (12, 1),
        (11, 1),
        (10, 1),
        (9, 1),
        (8, 1),
        (7, 1),
        (6, 1),
        (5, 1),
    ];
    assert_eq!(
        sorted.iter().map(|o| (o.0, o.1)).collect::<Vec<_>>(),
        want,
        "the ten newest"
    );
    assert_eq!(sorted[0].2, vec![99; 32]);
    assert_eq!(sorted[9].2, vec![5; 32]);

    s.raw.got.lock().unwrap().clear();
    s.send(CHUNK_CHANNEL, &chunk_request(7, 2)).await;
    wait_until(|| s.got().len() == 1).await;
    s.send(CHUNK_CHANNEL, &chunk_request(7, 3)).await;
    wait_until(|| s.got().len() == 2).await;
    assert_eq!(
        s.got(),
        vec![
            (
                CHUNK_CHANNEL,
                Msg::ChunkResponse(sspb::ChunkResponse {
                    height: 7,
                    format: 1,
                    index: 2,
                    chunk: archive_chunk(7, 2),
                    missing: false,
                })
            ),
            (
                CHUNK_CHANNEL,
                Msg::ChunkResponse(sspb::ChunkResponse {
                    height: 7,
                    format: 1,
                    index: 3,
                    chunk: vec![],
                    missing: true,
                })
            ),
        ]
    );
    s.stop();
}

/// Each of these messages disconnects the sender.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn invalid_state_sync_messages_disconnect_the_peer() {
    let offer = |height: u64, chunks: u32, hash: Vec<u8>| {
        Msg::SnapshotsResponse(sspb::SnapshotsResponse {
            height,
            format: 1,
            chunks,
            hash,
            metadata: vec![],
        })
    };
    let chunk = |height: u64, chunk: Vec<u8>, missing: bool| {
        Msg::ChunkResponse(sspb::ChunkResponse {
            height,
            format: 1,
            index: 0,
            chunk,
            missing,
        })
    };
    let cases: Vec<(&str, u8, Vec<u8>)> = vec![
        ("bytes that do not decode", SNAPSHOT_CHANNEL, vec![0xff; 9]),
        ("an empty message", CHUNK_CHANNEL, vec![]),
        (
            "a chunk request for height 0",
            CHUNK_CHANNEL,
            chunk_request(0, 0).encode(),
        ),
        (
            "a missing chunk with contents",
            CHUNK_CHANNEL,
            chunk(5, vec![1], true).encode(),
        ),
        (
            "a chunk without contents",
            CHUNK_CHANNEL,
            chunk(5, vec![], false).encode(),
        ),
        (
            "a chunk for height 0",
            CHUNK_CHANNEL,
            chunk(0, vec![1], false).encode(),
        ),
        (
            "a snapshot at height 0",
            SNAPSHOT_CHANNEL,
            offer(0, 3, vec![1; 32]).encode(),
        ),
        (
            "a snapshot without a hash",
            SNAPSHOT_CHANNEL,
            offer(5, 3, vec![]).encode(),
        ),
        (
            "a snapshot without chunks",
            SNAPSHOT_CHANNEL,
            offer(5, 0, vec![1; 32]).encode(),
        ),
        (
            "a snapshot with more chunks than the limit",
            SNAPSHOT_CHANNEL,
            offer(5, 100_001, vec![1; 32]).encode(),
        ),
    ];
    for (i, (name, ch, bytes)) in cases.into_iter().enumerate() {
        let s = served(50 + u8::try_from(i).unwrap(), false).await;
        assert!(s.to_node.send(ch, bytes).await, "{name}");
        tokio::time::timeout(
            Duration::from_secs(5),
            wait_until(|| s.node.peers().is_empty()),
        )
        .await
        .unwrap_or_else(|_| panic!("still connected after {name}"));
        s.stop();
    }
}

/// Valid snapshots and chunks that arrive while the node does not sync
/// are dropped and the peer stays. An app error while loading a chunk
/// gives no answer, and the node keeps serving.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn unasked_answers_and_app_errors_change_nothing() {
    let s = served(70, true).await;
    s.send(
        SNAPSHOT_CHANNEL,
        &Msg::SnapshotsResponse(sspb::SnapshotsResponse {
            height: 5,
            format: 1,
            chunks: 100_000,
            hash: vec![1; 32],
            metadata: vec![],
        }),
    )
    .await;
    s.send(
        CHUNK_CHANNEL,
        &Msg::ChunkResponse(sspb::ChunkResponse {
            height: 5,
            format: 1,
            index: 0,
            chunk: vec![1; 100],
            missing: false,
        }),
    )
    .await;
    // The app fails to load this chunk.
    s.send(CHUNK_CHANNEL, &chunk_request(7, 1)).await;
    // The node still answers: the snapshot list arrives, and nothing
    // else did.
    s.send(SNAPSHOT_CHANNEL, &Msg::SnapshotsRequest).await;
    wait_until(|| s.got().len() >= 10).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    let got = s.got();
    assert_eq!(got.len(), 10);
    assert!(
        got.iter()
            .all(|(ch, m)| *ch == SNAPSHOT_CHANNEL && matches!(m, Msg::SnapshotsResponse(_)))
    );
    assert_eq!(s.node.peers().len(), 1);
    s.stop();
}
