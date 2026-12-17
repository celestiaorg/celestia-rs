//! Switch-level tests between Rust nodes over loopback TCP.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use p2p::pex::{AddrBook, PexConfig, PexReactor};
use p2p::{
    ChannelDescriptor, Envelope, MConnConfig, NodeInfo, NodeKey, ProtocolVersion, Reactor, Switch,
    SwitchConfig, WeakSwitch,
};

const ECHO: u8 = 0x70;

#[derive(Default)]
struct Echo {
    got: Mutex<Vec<Vec<u8>>>,
    peers: Mutex<Vec<String>>,
    sw: Mutex<WeakSwitch>,
}

impl Reactor for Echo {
    fn name(&self) -> String {
        "ECHO".into()
    }
    fn channels(&self) -> Vec<ChannelDescriptor> {
        vec![ChannelDescriptor {
            send_queue_capacity: 10,
            ..ChannelDescriptor::new(ECHO, 5)
        }]
    }
    fn set_switch(&self, sw: WeakSwitch) {
        *self.sw.lock().unwrap() = sw;
    }
    fn add_peer(&self, peer: &Arc<p2p::Peer>) {
        self.peers.lock().unwrap().push(peer.id().to_string());
    }
    fn receive(&self, env: Envelope) -> Result<(), String> {
        if env.message == b"bad" {
            return Err("bad message".into());
        }
        assert!(env.message != b"panic", "reactor bug");
        self.got.lock().unwrap().push(env.message);
        Ok(())
    }
}

/// A switch with the echo and PEX reactors. The PEX reactor keeps its
/// default period (30 s): it runs the round at start and asks a peer it
/// dials for addresses, and no round comes during a test.
///
/// Two nodes with short rounds ask each other for addresses in every
/// round. A node bans a peer whose requests come closer together than a
/// third of its own period, and on a busy machine two requests sent 300 ms
/// apart can arrive less than 100 ms apart.
fn node(seed: u8, persistent: Vec<String>) -> (Switch, Arc<Echo>, Arc<PexReactor>) {
    node_with_pex(seed, persistent, PexConfig::default())
}

fn node_with_pex(
    seed: u8,
    persistent: Vec<String>,
    config: PexConfig,
) -> (Switch, Arc<Echo>, Arc<PexReactor>) {
    let (sw, echo) = echo_node(seed, persistent);
    let book = Arc::new(AddrBook::new(None, false));
    let pex = PexReactor::new(book.clone(), config);
    sw.set_addr_book(book);
    sw.add_reactor(pex.clone()).unwrap();
    (sw, echo, pex)
}

/// A switch with the echo reactor only: no PEX reactor, so nothing but the
/// switch itself dials.
fn echo_node(seed: u8, persistent: Vec<String>) -> (Switch, Arc<Echo>) {
    let key = NodeKey::from_seed(&[seed; 32]);
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: "test-chain".into(),
        version: "0.38.17".into(),
        moniker: format!("node{seed}"),
        ..NodeInfo::default()
    };
    let cfg = SwitchConfig {
        listen_address: Some("tcp://127.0.0.1:0".into()),
        allow_duplicate_ip: true,
        persistent_peers: persistent,
        // The ping settings stay at their defaults (60 s, 45 s). A short
        // pong timeout would close a healthy connection whenever a busy
        // machine answers late; `mconnection.rs` tests pings on a paused
        // clock.
        mconn: MConnConfig {
            flush_throttle: Duration::from_millis(5),
            ..MConnConfig::default()
        },
        ..SwitchConfig::default()
    };
    let sw = Switch::new(cfg, key, info).unwrap();
    let echo = Arc::new(Echo::default());
    sw.add_reactor(echo.clone()).unwrap();
    (sw, echo)
}

async fn wait_for(mut f: impl FnMut() -> bool) {
    for _ in 0..200 {
        if f() {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("condition not reached");
}

/// A loopback port that refuses connections for as long as the socket
/// lives: the socket is bound and never listens. The usual trick, bind
/// port 0 and drop the listener, lets any other process take the port
/// before the test uses it.
fn refusing_port() -> (tokio::net::TcpSocket, u16) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let port = socket.local_addr().unwrap().port();
    (socket, port)
}

/// A loopback port that the test holds from start to end, in front of a
/// node that is not reachable yet. While the gate is closed it hangs up on
/// every connection, so a dial fails. Once open, it relays each connection
/// to the node. The port is never released, so no other process can take
/// it between "the node is down" and "the node is up".
struct Gate {
    port: u16,
    hung_up: Arc<AtomicUsize>,
    target: Arc<Mutex<Option<std::net::SocketAddr>>>,
    relay: tokio::task::JoinHandle<()>,
}

impl Gate {
    async fn closed() -> Self {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let hung_up = Arc::new(AtomicUsize::new(0));
        let target = Arc::new(Mutex::new(None::<std::net::SocketAddr>));
        let relay = tokio::spawn({
            let (hung_up, target) = (hung_up.clone(), target.clone());
            async move {
                while let Ok((mut inbound, _)) = listener.accept().await {
                    let to = *target.lock().unwrap();
                    let Some(to) = to else {
                        drop(inbound);
                        hung_up.fetch_add(1, Ordering::SeqCst);
                        continue;
                    };
                    tokio::spawn(async move {
                        if let Ok(mut outbound) = tokio::net::TcpStream::connect(to).await {
                            let _ =
                                tokio::io::copy_bidirectional(&mut inbound, &mut outbound).await;
                        }
                    });
                }
            }
        });
        Self {
            port,
            hung_up,
            target,
            relay,
        }
    }

    /// Connections the gate has hung up on.
    fn hung_up(&self) -> usize {
        self.hung_up.load(Ordering::SeqCst)
    }

    fn open(&self, to: std::net::SocketAddr) {
        *self.target.lock().unwrap() = Some(to);
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        self.relay.abort();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn dial_exchange_pex_and_reconnect() {
    let (a, echo_a, _pex_a) = node(1, vec![]);
    a.start().await.unwrap();
    let a_addr = a.net_address().unwrap();
    let (b, echo_b, pex_b) = node(2, vec![a_addr.to_string()]);
    b.start().await.unwrap();

    wait_for(|| a.peers().len() == 1 && b.peers().len() == 1).await;
    let pa = b.get_peer(&a.node_id()).unwrap();
    assert!(pa.is_outbound());
    assert!(pa.is_persistent());
    assert!(!a.get_peer(&b.node_id()).unwrap().is_outbound());
    assert_eq!(a.node_info().channels, vec![ECHO, 0x00]);

    // Messages both ways, and broadcast. A broadcast goes only to the
    // peers the switch has finished adding, and `peers()` lists a peer
    // before that. A hands a peer's messages to its reactors only after it
    // has finished, so B's message comes first and A broadcasts after it.
    let big = vec![9u8; 50_000];
    assert!(pa.send(ECHO, big.clone()).await);
    wait_for(|| echo_a.got.lock().unwrap().len() == 1).await;
    assert_eq!(echo_a.got.lock().unwrap()[0], big);
    let mut rx = a.broadcast(ECHO, b"hello".to_vec());
    assert_eq!(rx.recv().await, Some(true));
    wait_for(|| echo_b.got.lock().unwrap().len() == 1).await;
    assert_eq!(echo_b.got.lock().unwrap()[0], b"hello");

    // PEX: B (outbound) asked A for addresses on connect.
    wait_for(|| pex_b.stats().addrs_received >= 1).await;
    assert!(pex_b.stats().requests_sent >= 1);

    // B still has the connection it made.
    assert!(
        b.get_peer(&a.node_id())
            .is_some_and(|p| Arc::ptr_eq(&p, &pa))
    );

    // A reactor error disconnects; B redials its persistent peer A.
    assert!(pa.send(ECHO, b"bad".to_vec()).await);
    wait_for(|| a.peers().is_empty() || !pa.is_running()).await;
    // `peers()` lists the new peer before A's reactors hear of it.
    wait_for(|| {
        b.get_peer(&a.node_id())
            .is_some_and(|p| !Arc::ptr_eq(&p, &pa))
            && a.peers().len() == 1
            && echo_a.peers.lock().unwrap().len() >= 2
    })
    .await;

    a.stop();
    b.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn rejects_self_wrong_network_and_duplicates() {
    let (a, _, _) = node(3, vec![]);
    a.start().await.unwrap();
    let a_addr = a.net_address().unwrap();
    // Self-dial is rejected.
    assert!(a.dial_peer_with_address(&a_addr).await.is_err());
    assert!(a.peers().is_empty());

    // Different network.
    let key = NodeKey::from_seed(&[4; 32]);
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: "other-chain".into(),
        moniker: "x".into(),
        ..NodeInfo::default()
    };
    let c = Switch::new(
        SwitchConfig {
            listen_address: Some("tcp://127.0.0.1:0".into()),
            ..SwitchConfig::default()
        },
        key,
        info,
    )
    .unwrap();
    c.add_reactor(Arc::new(Echo::default())).unwrap();
    c.start().await.unwrap();
    let err = c.dial_peer_with_address(&a_addr).await.unwrap_err();
    assert!(err.to_string().contains("different network"), "{err}");

    // Wrong ID for the address.
    let mut wrong = a_addr.clone();
    wrong.id = Some(NodeKey::from_seed(&[5; 32]).id());
    let err = c.dial_peer_with_address(&wrong).await.unwrap_err();
    assert!(err.to_string().contains("mismatch"), "{err}");

    // Duplicate dial of a connected peer.
    let (d, _, _) = node(6, vec![]);
    d.start().await.unwrap();
    d.dial_peer_with_address(&a_addr).await.unwrap();
    assert!(matches!(
        d.dial_peer_with_address(&a_addr).await,
        Err(p2p::SwitchError::CurrentlyDialingOrExistingAddress(_))
    ));
    a.stop();
    c.stop();
    d.stop();
}

/// `redial_persistent_peers` dials a disconnected persistent peer at once,
/// without waiting for the reconnect loop's next try, and leaves connected
/// peers alone.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn redial_persistent_peers_dials_now() {
    // No PEX reactors: their address-book dials (B's first ensure-peers
    // pass at start, A's later ones) would race the switch's own dials,
    // and the loser could reconnect the nodes after the stop below.
    let (a, _echo_a) = echo_node(9, vec![]);
    a.start().await.unwrap();
    let a_addr = a.net_address().unwrap();
    let (b, _echo_b) = echo_node(10, vec![a_addr.to_string()]);
    b.start().await.unwrap();
    wait_for(|| b.peers().len() == 1).await;

    // Connected: nothing to redial.
    assert_eq!(b.redial_persistent_peers(), 0);

    // A graceful stop starts no reconnect loop, so B stays disconnected.
    let pa = b.get_peer(&a.node_id()).unwrap();
    b.stop_peer_gracefully(&pa, "ECHO");
    assert!(b.peers().is_empty());
    wait_for(|| a.peers().is_empty()).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    assert!(
        a.peers().is_empty(),
        "A and B reconnected before redial_persistent_peers"
    );
    assert!(
        b.peers().is_empty(),
        "A and B reconnected before redial_persistent_peers"
    );

    assert_eq!(b.redial_persistent_peers(), 1);
    wait_for(|| b.get_peer(&a.node_id()).is_some_and(|p| p.is_persistent())).await;

    a.stop();
    b.stop();
}

const SLOW: u8 = 0x71;

/// Records the order of `receive` and `remove_peer`; `receive` is slow, as
/// a busy reactor task is.
#[derive(Default)]
struct Slow {
    events: Mutex<Vec<String>>,
}

impl Reactor for Slow {
    fn name(&self) -> String {
        "SLOW".into()
    }
    fn channels(&self) -> Vec<ChannelDescriptor> {
        vec![ChannelDescriptor::new(SLOW, 5)]
    }
    fn receive(&self, env: Envelope) -> Result<(), String> {
        std::thread::sleep(Duration::from_millis(300));
        self.events
            .lock()
            .unwrap()
            .push(format!("receive {}", String::from_utf8_lossy(&env.message)));
        Ok(())
    }
    fn remove_peer(&self, _peer: &Arc<p2p::Peer>, _reason: &str) {
        self.events.lock().unwrap().push("remove_peer".into());
    }
}

/// As in Go, where the connection's receive routine calls `Receive` before
/// the switch stops the peer: a message that arrived before the remote
/// closed reaches the reactor before `remove_peer`. A seed sends its
/// PexAddrs and then closes, so the reply and the close arrive together.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn messages_before_a_close_reach_reactors_before_remove_peer() {
    let (a, _echo_a, _pex_a) = node(11, vec![]);
    let slow = Arc::new(Slow::default());
    a.add_reactor(slow.clone()).unwrap();
    a.start().await.unwrap();
    let a_addr = a.net_address().unwrap();
    let (b, _echo_b, _pex_b) = node(12, vec![]);
    b.add_reactor(Arc::new(Slow::default())).unwrap();
    b.start().await.unwrap();
    b.dial_peer_with_address(&a_addr).await.unwrap();
    wait_for(|| a.peers().len() == 1).await;

    let pa = b.get_peer(&a.node_id()).unwrap();
    // As a seed does after its PexAddrs: send, then flush and close.
    assert!(pa.send(SLOW, b"last".to_vec()).await);
    pa.flush_stop();

    wait_for(|| slow.events.lock().unwrap().len() == 2).await;
    assert_eq!(
        *slow.events.lock().unwrap(),
        vec!["receive last".to_owned(), "remove_peer".to_owned()]
    );
    a.stop();
}

/// A switch with a PEX reactor of `config` and its address book.
fn pex_node(seed: u8, config: PexConfig) -> (Switch, Arc<AddrBook>, Arc<PexReactor>) {
    let key = NodeKey::from_seed(&[seed; 32]);
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: "test-chain".into(),
        version: "0.38.17".into(),
        moniker: format!("node{seed}"),
        ..NodeInfo::default()
    };
    let cfg = SwitchConfig {
        listen_address: Some("tcp://127.0.0.1:0".into()),
        allow_duplicate_ip: true,
        ..SwitchConfig::default()
    };
    let sw = Switch::new(cfg, key, info).unwrap();
    let book = Arc::new(AddrBook::new(None, false));
    let pex = PexReactor::new(book.clone(), config);
    sw.set_addr_book(book.clone());
    sw.add_reactor(pex.clone()).unwrap();
    (sw, book, pex)
}

/// A fresh node whose only source is a seed fills its address book from
/// the seed, which answers the PexRequest and hangs up at once, as a Go
/// seed-mode node does.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_fresh_node_gets_addresses_from_a_seed_that_hangs_up() {
    let (seed, seed_book, _) = pex_node(
        21,
        PexConfig {
            seed_mode: true,
            ..PexConfig::default()
        },
    );
    let src = p2p::NetAddress::parse(&format!(
        "{}@10.0.0.1:26656",
        NodeKey::from_seed(&[30; 32]).id()
    ))
    .unwrap();
    for i in 0..20u8 {
        let a = p2p::NetAddress::parse(&format!(
            "{}@10.1.{i}.1:26656",
            NodeKey::from_seed(&[40 + i; 32]).id()
        ))
        .unwrap();
        seed_book.add_address(&a, &src).unwrap();
    }
    seed.start().await.unwrap();

    let (client, book, pex) = pex_node(
        22,
        PexConfig {
            seeds: vec![seed.net_address().unwrap().to_string()],
            ensure_peers_period: Duration::from_millis(300),
            ..PexConfig::default()
        },
    );
    client.start().await.unwrap();
    wait_for(|| pex.stats().addrs_received >= 1 && book.size() >= 10).await;
    client.stop();
    seed.stop();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_disconnected_node_consults_seeds_with_an_unreachable_persistent_peer() {
    let (seed, _, _) = pex_node(23, PexConfig::default());
    seed.start().await.unwrap();
    let (client, book, _) = pex_node(
        24,
        PexConfig {
            seeds: vec![seed.net_address().unwrap().to_string()],
            ensure_peers_period: Duration::from_millis(300),
            ..PexConfig::default()
        },
    );
    let stale =
        p2p::NetAddress::with_id(NodeKey::from_seed(&[25; 32]).id(), [127, 0, 0, 1].into(), 1);
    client.add_persistent_peers(&[stale.to_string()]).unwrap();
    book.add_address(&stale, &stale).unwrap();
    client.start().await.unwrap();
    wait_for(|| client.get_peer(&seed.node_id()).is_some()).await;
    client.stop();
    seed.stop();
}

/// A node that block-syncs and has a full book in which every address
/// pruned the height it needs keeps looking: it consults the seeds even
/// while it has a peer, instead of dialing nothing for good.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_block_syncing_node_with_only_pruned_addresses_consults_seeds() {
    // The node reaches the seed through a gate that opens only once the
    // node has a peer, so the node's first seed round (while it has none)
    // cannot reach it.
    let gate = Gate::closed().await;
    let (seed, _, _) = pex_node(26, PexConfig::default());
    seed.start().await.unwrap();
    let seed_addr = format!("{}@127.0.0.1:{}", seed.node_id(), gate.port);
    // The peer has no PEX reactor. A peer with one would see an address
    // request in each of the node's short rounds, ban the node for asking
    // too often and leave it without a peer: the node would then consult
    // the seed as any disconnected node does.
    let (other, _) = configured_node(27, |_| {});
    other.start().await.unwrap();
    let (client, _) = configured_node(28, |_| {});
    let book = Arc::new(AddrBook::new(None, false));
    let pex = PexReactor::new(
        book.clone(),
        PexConfig {
            seeds: vec![seed_addr],
            ensure_peers_period: Duration::from_millis(300),
            ..PexConfig::default()
        },
    );
    client.set_addr_book(book.clone());
    client.add_reactor(pex).unwrap();
    // Distinct /16 groups, each its own source, so the book keeps them.
    let mut i = 0u64;
    while book.need_more_addrs() {
        let mut b = [0xA0; 20];
        b[..8].copy_from_slice(&i.to_be_bytes());
        let id = p2p::NodeId(b);
        let [_, _, _, _, _, _, hi, lo] = i.to_be_bytes();
        let addr = p2p::NetAddress::with_id(id, [11 + hi, lo, 1, 1].into(), 26656);
        book.add_address(&addr, &addr).unwrap();
        book.set_block_range(&id, 5_000, 9_000);
        i += 1;
        assert!(i < 5_000, "the book does not fill");
    }
    assert!(!book.need_more_addrs());
    book.set_wanted_height(100);
    client
        .add_persistent_peers(&[other.net_address().unwrap().to_string()])
        .unwrap();
    client.start().await.unwrap();
    wait_for(|| client.get_peer(&other.node_id()).is_some()).await;
    let peer = client.get_peer(&other.node_id()).unwrap();
    // Rounds run one at a time and each dials the seed at most once. The
    // next dial may come from a round that began before the node had its
    // peer; the one after it cannot.
    let before = gate.hung_up();
    wait_for(|| gate.hung_up() >= before + 2).await;
    assert!(
        client
            .get_peer(&other.node_id())
            .is_some_and(|p| Arc::ptr_eq(&p, &peer)),
        "the node lost its peer, so its seed rounds prove nothing"
    );
    assert!(client.get_peer(&seed.node_id()).is_none());
    gate.open(seed.net_address().unwrap().socket_addr());
    wait_for(|| client.get_peer(&seed.node_id()).is_some()).await;
    client.stop();
    other.stop();
    seed.stop();
}

const BLOCK: u8 = 0x72;

/// A reactor whose `receive` blocks until the test releases it, as a stuck
/// reactor task does.
#[derive(Default)]
struct Blocked {
    released: Mutex<bool>,
    wake: std::sync::Condvar,
}

impl Blocked {
    fn release(&self) {
        *self.released.lock().unwrap() = true;
        self.wake.notify_all();
    }
}

/// Releases the reactor when dropped, so a failed assertion does not leave
/// a worker thread blocked and the runtime unable to shut down.
struct ReleaseOnDrop(Arc<Blocked>);

impl Drop for ReleaseOnDrop {
    fn drop(&mut self) {
        self.0.release();
    }
}

impl Reactor for Blocked {
    fn name(&self) -> String {
        "BLOCK".into()
    }
    fn channels(&self) -> Vec<ChannelDescriptor> {
        vec![ChannelDescriptor::new(BLOCK, 5)]
    }
    fn receive(&self, _env: Envelope) -> Result<(), String> {
        let mut released = self.released.lock().unwrap();
        while !*released {
            released = self.wake.wait(released).unwrap();
        }
        Ok(())
    }
}

/// The wait for a closing peer's messages is bounded: when a reactor never
/// finishes, the switch still removes the peer after the drain limit (5 s),
/// and other peers keep exchanging messages during the wait.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stuck_reactor_delays_peer_removal_by_at_most_the_drain_limit() {
    let (a, echo_a, _) = node(13, vec![]);
    let blocked = Arc::new(Blocked::default());
    a.add_reactor(blocked.clone()).unwrap();
    let _release = ReleaseOnDrop(blocked);
    a.start().await.unwrap();
    let a_addr = a.net_address().unwrap();
    let (b, _, _) = node(14, vec![]);
    b.add_reactor(Arc::new(Blocked::default())).unwrap();
    b.start().await.unwrap();
    let (c, _, _) = node(15, vec![]);
    c.start().await.unwrap();
    b.dial_peer_with_address(&a_addr).await.unwrap();
    c.dial_peer_with_address(&a_addr).await.unwrap();
    wait_for(|| a.peers().len() == 2).await;

    // B's last message sticks in A's reactor; then B closes.
    let pb = b.get_peer(&a.node_id()).unwrap();
    assert!(pb.send(BLOCK, b"stuck".to_vec()).await);
    // Taken before the close, so the wait measured below cannot come out
    // shorter than the wait A really made.
    let closed = tokio::time::Instant::now();
    pb.flush_stop();

    // C is served while A waits for B's messages.
    let pc = c.get_peer(&a.node_id()).unwrap();
    assert!(pc.send(ECHO, b"from c".to_vec()).await);
    wait_for(|| echo_a.got.lock().unwrap().contains(&b"from c".to_vec())).await;
    assert!(
        a.get_peer(&b.node_id()).is_some(),
        "B removed before the limit"
    );

    // B is removed after the limit even though the reactor never returns.
    wait_for(|| a.get_peer(&b.node_id()).is_none()).await;
    let waited = closed.elapsed();
    assert!(waited >= Duration::from_secs(4), "{waited:?}");
    assert!(waited < Duration::from_secs(8), "{waited:?}");
    assert!(a.get_peer(&c.node_id()).is_some());

    a.stop();
    b.stop();
    c.stop();
}

const BULK: u8 = 0x73;

/// Counts the bytes of every message on [`BULK`].
#[derive(Default)]
struct Bulk {
    bytes: AtomicUsize,
}

impl Reactor for Bulk {
    fn name(&self) -> String {
        "BULK".into()
    }
    fn channels(&self) -> Vec<ChannelDescriptor> {
        vec![ChannelDescriptor {
            send_queue_capacity: 1000,
            recv_buffer_capacity: 50 * 4096,
            recv_message_capacity: 4 << 20,
            ..ChannelDescriptor::new(BULK, 30)
        }]
    }
    fn receive(&self, env: Envelope) -> Result<(), String> {
        self.bytes.fetch_add(env.message.len(), Ordering::SeqCst);
        Ok(())
    }
}

/// A switch with the node's connection settings: rates of 200 MiB/s,
/// 1024-byte packet payloads, a 10 ms flush throttle.
fn bulk_node(seed: u8) -> (Switch, Arc<Bulk>) {
    let key = NodeKey::from_seed(&[seed; 32]);
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: "test-chain".into(),
        version: "0.38.17".into(),
        moniker: format!("node{seed}"),
        ..NodeInfo::default()
    };
    let cfg = SwitchConfig {
        listen_address: Some("tcp://127.0.0.1:0".into()),
        allow_duplicate_ip: true,
        mconn: MConnConfig {
            send_rate: BULK_RATE,
            recv_rate: BULK_RATE,
            flush_throttle: Duration::from_millis(10),
            ..MConnConfig::default()
        },
        ..SwitchConfig::default()
    };
    let sw = Switch::new(cfg, key, info).unwrap();
    let bulk = Arc::new(Bulk::default());
    sw.add_reactor(bulk.clone()).unwrap();
    (sw, bulk)
}

/// The rate of the node's connection settings, bytes/s.
const BULK_RATE: i64 = 200 * 1_048_576;

/// With the node's configured rates, a connection carries block-sized
/// messages without the limiter holding them back, in both directions (the
/// dialer's outbound and the listener's inbound side). A connection held to
/// the old 512,000 B/s default would make these 8 MB wait about 16 s less
/// the time the machine needs to move them.
///
/// The test reads the limiters' own accounts and no clock: how fast the
/// machine moves the bytes depends on its load, how long a limiter makes
/// them wait does not.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_connection_carries_block_sized_messages_at_the_configured_rate() {
    const MSG: usize = 80 * 1024;
    const COUNT: usize = 100;
    let (a, bulk_a) = bulk_node(31);
    a.start().await.unwrap();
    let (b, bulk_b) = bulk_node(32);
    b.start().await.unwrap();
    b.dial_peer_with_address(&a.net_address().unwrap())
        .await
        .unwrap();
    wait_for(|| a.peers().len() == 1).await;
    let to_a = b.get_peer(&a.node_id()).unwrap();
    let to_b = a.get_peer(&b.node_id()).unwrap();

    for (from, to, bulk, side) in [
        (&to_a, &to_b, &bulk_a, "outbound"),
        (&to_b, &to_a, &bulk_b, "inbound"),
    ] {
        for _ in 0..COUNT {
            assert!(from.send(BULK, vec![7u8; MSG]).await);
        }
        let want = MSG * COUNT;
        // The transfer may be slow, but it must not stop.
        let mut seen = 0;
        while seen < want {
            let mut idle = 0;
            while bulk.bytes.load(Ordering::SeqCst) == seen {
                idle += 1;
                assert!(idle < 6_000, "{side}: stalled at {seen} of {want} bytes");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            seen = bulk.bytes.load(Ordering::SeqCst);
        }
        assert_eq!(seen, want, "{side}");

        // `from` is the sender's end of the connection and `to` the
        // receiver's end: one limiter each for this direction.
        let limiters = [
            (from.status().send_monitor, "send"),
            (to.status().recv_monitor, "receive"),
        ];
        #[allow(
            clippy::cast_precision_loss,
            reason = "test code: byte counts are small enough for f64"
        )]
        for (limiter, which) in limiters {
            let bytes = limiter.bytes as f64;
            let rate = BULK_RATE as f64;
            // Every byte of the messages went through the limiter.
            assert!(bytes >= want as f64, "{side} {which}: {limiter:?}");
            // The limit holds: no more than the rate allows for the life
            // of the connection, plus what one unlimited step may overdraw.
            let allowed = rate * limiter.duration.as_secs_f64() + 1_048_576.0;
            assert!(bytes <= allowed, "{side} {which}: {limiter:?}");
            // The limiter held the bytes back for no longer than the
            // configured rate needs for them (about 40 ms here). A lower
            // rate would show as a longer wait: 512,000 B/s makes every
            // byte that the machine moves faster than that wait.
            let owed = Duration::from_secs_f64(bytes / rate) + Duration::from_millis(1);
            assert!(limiter.throttled <= owed, "{side} {which}: {limiter:?}");
        }
    }
    a.stop();
    b.stop();
}

/// Evicting drops an ordinary outbound peer and bans its address so PEX
/// dials someone else; persistent and inbound peers are kept.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn evict_peer_drops_and_bans_only_an_ordinary_outbound_peer() {
    let (a, _echo_a) = echo_node(31, vec![]);
    a.start().await.unwrap();
    let a_addr = a.net_address().unwrap();

    // B dials A as an ordinary (PEX-style) outbound peer.
    let (b, _echo_b, pex_b) = node(32, vec![]);
    let book = pex_b.book().clone();
    b.start().await.unwrap();
    // The address goes into the book after the dial: a PEX round that
    // found it there first would dial it too, and this dial would then be
    // refused as a duplicate.
    b.dial_peer_with_address(&a_addr).await.unwrap();
    book.add_address(&a_addr, &a_addr).unwrap();
    // C keeps A as a persistent peer.
    let (c, _echo_c) = echo_node(33, vec![a_addr.to_string()]);
    c.start().await.unwrap();
    wait_for(|| a.peers().len() == 2 && b.peers().len() == 1 && c.peers().len() == 1).await;

    let ban = Duration::from_secs(600);
    let inbound = a.get_peer(&b.node_id()).unwrap();
    assert!(!a.evict_peer(&inbound, "cannot serve", ban));
    let persistent = c.get_peer(&a.node_id()).unwrap();
    assert!(!c.evict_peer(&persistent, "cannot serve", ban));
    assert_eq!((a.peers().len(), c.peers().len()), (2, 1));

    let outbound = b.get_peer(&a.node_id()).unwrap();
    assert!(b.evict_peer(&outbound, "cannot serve", ban));
    assert!(b.peers().is_empty());
    assert!(book.is_banned(&a_addr));
    assert!(!book.has_address(&a_addr));
    // An evicted peer is gone: a second call has nothing to evict.
    assert!(!b.evict_peer(&outbound, "cannot serve", ban));
    // An `ensurePeers` round that selected the address before the ban must
    // not dial it into the slot the eviction just freed.
    let err = pex_b.dial_peer(&b, &a_addr).await.unwrap_err();
    assert!(err.contains("banned"), "{err}");
    assert!(b.peers().is_empty());

    a.stop();
    b.stop();
    c.stop();
}

/// Evicting without a ban drops the peer but keeps its address in the
/// book: block sync relies on the peer's recorded range instead, which
/// lets PEX dial it again once the node reaches its base.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn evict_peer_without_a_ban_keeps_the_address() {
    let (a, _echo_a) = echo_node(41, vec![]);
    a.start().await.unwrap();
    let a_addr = a.net_address().unwrap();
    let (b, _echo_b, pex_b) = node(42, vec![]);
    let book = pex_b.book().clone();
    b.start().await.unwrap();
    // As above: the dial first, then the address.
    b.dial_peer_with_address(&a_addr).await.unwrap();
    book.add_address(&a_addr, &a_addr).unwrap();
    wait_for(|| b.peers().len() == 1).await;

    let outbound = b.get_peer(&a.node_id()).unwrap();
    assert!(b.evict_peer(&outbound, "cannot serve", Duration::ZERO));
    assert!(b.peers().is_empty());
    assert!(!book.is_banned(&a_addr));
    assert!(book.has_address(&a_addr));

    a.stop();
    b.stop();
}

/// While the node block-syncs from a height, PEX dials only addresses that
/// hold it or whose range is unknown. A peer known to have pruned it gets
/// no slot until the node reaches its base, and no ban: near the tip it
/// is a useful peer again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pex_skips_peers_that_pruned_the_wanted_height_until_the_node_reaches_their_base() {
    let (pruned, _) = echo_node(51, vec![]);
    pruned.start().await.unwrap();
    let (unknown, _) = echo_node(52, vec![]);
    unknown.start().await.unwrap();
    // The peers have no PEX reactor, so the short rounds send no requests.
    let (client, _echo, pex) = node_with_pex(
        53,
        vec![],
        PexConfig {
            ensure_peers_period: Duration::from_millis(300),
            ..PexConfig::default()
        },
    );
    let book = pex.book().clone();
    let pruned_addr = pruned.net_address().unwrap();
    let unknown_addr = unknown.net_address().unwrap();
    book.add_address(&pruned_addr, &pruned_addr).unwrap();
    book.add_address(&unknown_addr, &unknown_addr).unwrap();
    book.set_block_range(&pruned.node_id(), 5_000, 9_000);
    book.set_wanted_height(100);

    client.start().await.unwrap();
    wait_for(|| client.get_peer(&unknown.node_id()).is_some()).await;
    // Several ensurePeers rounds (300 ms each) leave the pruned peer alone,
    // and a dial chosen before the range was known is refused.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    assert!(client.get_peer(&pruned.node_id()).is_none());
    let err = pex.dial_peer(&client, &pruned_addr).await.unwrap_err();
    assert!(err.contains("pruned"), "{err}");
    assert!(!book.is_banned(&pruned_addr));

    // The node reached the peer's base: PEX dials it.
    book.set_wanted_height(5_000);
    wait_for(|| client.get_peer(&pruned.node_id()).is_some()).await;

    client.stop();
    pruned.stop();
    unknown.stop();
}

/// While block sync says it lacks peers that can serve it, PEX looks for
/// peers at once and then on its short period instead of the regular one.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_starved_node_looks_for_peers_on_the_short_period() {
    let (first, _) = echo_node(61, vec![]);
    first.start().await.unwrap();
    let (second, _) = echo_node(63, vec![]);
    second.start().await.unwrap();
    let (client, _echo) = echo_node(62, vec![]);
    let book = Arc::new(AddrBook::new(None, false));
    let pex = PexReactor::new(
        book.clone(),
        PexConfig {
            ensure_peers_period: Duration::from_secs(60),
            starved_ensure_peers_period: Duration::from_millis(100),
            ..PexConfig::default()
        },
    );
    client.set_addr_book(book.clone());
    client.add_reactor(pex.clone()).unwrap();
    // The first round runs at start and dials the one address in the book,
    // which refuses. Its failed dial shows that the round is over; the
    // next regular one is a minute away.
    let (_refusing, port) = refusing_port();
    let dead = p2p::NetAddress::with_id(
        NodeKey::from_seed(&[64; 32]).id(),
        [127, 0, 0, 1].into(),
        port,
    );
    book.add_address(&dead, &dead).unwrap();
    client.start().await.unwrap();
    wait_for(|| pex.attempts_to_dial(&dead) == 1).await;
    let addr = first.net_address().unwrap();
    book.add_address(&addr, &addr).unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert!(client.get_peer(&first.node_id()).is_none());

    // Starved: a round at once ...
    client.set_discovery_starved(true);
    assert!(client.discovery_starved());
    wait_for(|| client.get_peer(&first.node_id()).is_some()).await;
    // ... and then every 100 ms.
    let addr = second.net_address().unwrap();
    book.add_address(&addr, &addr).unwrap();
    wait_for(|| client.get_peer(&second.node_id()).is_some()).await;

    client.stop();
    first.stop();
    second.stop();
}

/// A starved node asks each new outbound peer for addresses even when its
/// book holds enough: the book may hold no address worth dialing.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_starved_node_asks_new_peers_for_addresses_with_a_full_book() {
    let (target, _echo_t, _pex_t) = node(71, vec![]);
    target.start().await.unwrap();
    let mut requests = Vec::new();
    for (seed, starved) in [(72u8, false), (73u8, true)] {
        let (client, _echo, pex) = node(seed, vec![]);
        let book = pex.book().clone();
        let src = p2p::NetAddress::parse(&format!(
            "{}@10.0.0.1:26656",
            NodeKey::from_seed(&[30; 32]).id()
        ))
        .unwrap();
        for i in 0..1_200u32 {
            let [_, _, hi, lo] = i.to_be_bytes();
            let mut key = [seed; 32];
            key[..2].copy_from_slice(&[hi, lo]);
            let id = NodeKey::from_seed(&key).id();
            let ip = [
                1 + u8::try_from(i % 200).unwrap(),
                u8::try_from(i / 200).unwrap(),
                7,
                7,
            ];
            let addr = p2p::NetAddress::with_id(id, ip.into(), 26656);
            let _ = book.add_address(&addr, &src);
        }
        assert!(!book.need_more_addrs(), "{}", book.size());
        client.set_discovery_starved(starved);
        client.start().await.unwrap();
        client
            .dial_peer_with_address(&target.net_address().unwrap())
            .await
            .unwrap();
        tokio::time::sleep(Duration::from_millis(300)).await;
        requests.push(pex.stats().requests_sent);
        client.stop();
    }
    assert_eq!(requests[0], 0);
    assert!(requests[1] >= 1, "{requests:?}");
    target.stop();
}

/// A starved node keeps many more dials in flight than the regular round
/// budget (4 x max outbound): on mainnet about one address in a hundred
/// answers, and fewer hold old blocks, so the dial rate decides how soon
/// block sync finds a peer.
/// The extra dials of a starved node do not leave it with more outbound
/// peers than twice the limit, even when every dial succeeds.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_starved_node_keeps_at_most_twice_the_outbound_limit() {
    let mut peers = Vec::new();
    for i in 0..12u8 {
        let (sw, _) = echo_node(110 + i, vec![]);
        sw.start().await.unwrap();
        peers.push(sw);
    }
    let key = NodeKey::from_seed(&[109; 32]);
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: "test-chain".into(),
        version: "0.38.17".into(),
        moniker: "node109".into(),
        ..NodeInfo::default()
    };
    let client = Switch::new(
        SwitchConfig {
            listen_address: Some("tcp://127.0.0.1:0".into()),
            allow_duplicate_ip: true,
            max_num_outbound_peers: 2,
            ..SwitchConfig::default()
        },
        key,
        info,
    )
    .unwrap();
    client.add_reactor(Arc::new(Echo::default())).unwrap();
    let book = Arc::new(AddrBook::new(None, false));
    for p in &peers {
        let a = p.net_address().unwrap();
        book.add_address(&a, &a).unwrap();
    }
    let pex = PexReactor::new(
        book.clone(),
        PexConfig {
            ensure_peers_period: Duration::from_millis(100),
            starved_ensure_peers_period: Duration::from_millis(100),
            ..PexConfig::default()
        },
    );
    client.set_addr_book(book);
    client.add_reactor(pex).unwrap();
    client.set_discovery_starved(true);
    client.start().await.unwrap();
    wait_for(|| client.num_peers().0 >= 4).await;
    // The node drops the excess after a dial returns, so a dial that
    // completes with others can put it over the ceiling for a moment. It
    // must come back under it and stay there: 20 looks in a row, 100 ms
    // apart, while the starved rounds go on.
    let mut calm = 0;
    let mut looks = 0;
    while calm < 20 {
        tokio::time::sleep(Duration::from_millis(100)).await;
        let out = client.num_peers().0;
        calm = if out <= 4 { calm + 1 } else { 0 };
        looks += 1;
        assert!(
            looks < 200,
            "{out} outbound peers, limit 2 (4 while starved)"
        );
    }
    client.stop();
    for p in &peers {
        p.stop();
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_starved_node_keeps_more_dials_in_flight() {
    // Listeners that accept and never answer the handshake: each dial
    // stays in flight for the handshake timeout, which outlasts the test.
    let mut silent = Vec::new();
    let mut addrs = Vec::new();
    for i in 0..40u8 {
        let l = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = l.local_addr().unwrap().port();
        let mut key = [91; 32];
        key[0] = i;
        let id = NodeKey::from_seed(&key).id();
        addrs.push(p2p::NetAddress::with_id(id, [127, 0, 0, 1].into(), port));
        silent.push(tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((s, _)) = l.accept().await {
                held.push(s);
            }
        }));
    }
    let mut most = Vec::new();
    for (seed, starved) in [(92u8, false), (93u8, true)] {
        let key = NodeKey::from_seed(&[seed; 32]);
        let info = NodeInfo {
            protocol_version: ProtocolVersion {
                p2p: 8,
                block: 11,
                app: 0,
            },
            network: "test-chain".into(),
            version: "0.38.17".into(),
            moniker: format!("node{seed}"),
            ..NodeInfo::default()
        };
        let client = Switch::new(
            SwitchConfig {
                listen_address: Some("tcp://127.0.0.1:0".into()),
                allow_duplicate_ip: true,
                max_num_outbound_peers: 2,
                transport: p2p::TransportConfig {
                    handshake_timeout: Duration::from_secs(600),
                    ..p2p::TransportConfig::default()
                },
                ..SwitchConfig::default()
            },
            key,
            info,
        )
        .unwrap();
        client.add_reactor(Arc::new(Echo::default())).unwrap();
        let book = Arc::new(AddrBook::new(None, false));
        for a in &addrs {
            book.add_address(a, a).unwrap();
        }
        // The regular node runs the one round at start. A later round
        // counts the dials in flight to find its budget, and a dial counts
        // only once its task runs: on a busy machine a round 100 ms later
        // could find none and dial again.
        let pex = PexReactor::new(
            book.clone(),
            PexConfig {
                ensure_peers_period: if starved {
                    Duration::from_millis(100)
                } else {
                    Duration::from_secs(3_600)
                },
                starved_ensure_peers_period: Duration::from_millis(100),
                ..PexConfig::default()
            },
        );
        client.set_addr_book(book);
        client.add_reactor(pex).unwrap();
        client.set_discovery_starved(starved);
        client.start().await.unwrap();
        // No dial ends before the test does, so the count only grows.
        let reach = if starved { 32 } else { 8 };
        wait_for(|| client.num_peers().2 >= reach).await;
        let mut peak = 0;
        for _ in 0..10 {
            peak = peak.max(client.num_peers().2);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        most.push(peak);
        client.stop();
    }
    assert_eq!(most[0], 8, "{most:?}");
    assert!(most[1] >= 32, "{most:?}");
    for s in silent {
        s.abort();
    }
}

/// An echo node (no PEX) with a changed configuration.
fn configured_node(seed: u8, change: impl FnOnce(&mut SwitchConfig)) -> (Switch, Arc<Echo>) {
    let key = NodeKey::from_seed(&[seed; 32]);
    let info = NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        network: "test-chain".into(),
        version: "0.38.17".into(),
        moniker: format!("node{seed}"),
        ..NodeInfo::default()
    };
    let mut cfg = SwitchConfig {
        listen_address: Some("tcp://127.0.0.1:0".into()),
        allow_duplicate_ip: true,
        ..SwitchConfig::default()
    };
    change(&mut cfg);
    let sw = Switch::new(cfg, key, info).unwrap();
    let echo = Arc::new(Echo::default());
    sw.add_reactor(echo.clone()).unwrap();
    (sw, echo)
}

/// A peer that reports a host name as its listen address: the handshake
/// resolves the name one time, and the switch and the PEX reactor use that
/// address. They do no lookup of their own.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_listen_address_of_a_peer_is_resolved_one_time() {
    let lookups = Arc::new(AtomicUsize::new(0));
    let counted = lookups.clone();
    let (server, _) = configured_node(1, |cfg| {
        cfg.transport.resolver = p2p::Resolver::with_lookup(move |host| {
            counted.fetch_add(1, Ordering::SeqCst);
            assert_eq!(host, "localhost");
            Ok(vec!["127.0.0.1".parse().unwrap()])
        });
    });
    let book = Arc::new(AddrBook::new(None, false));
    server.set_addr_book(book.clone());
    server
        .add_reactor(PexReactor::new(book.clone(), PexConfig::default()))
        .unwrap();
    server.start().await.unwrap();

    let (client, _) = configured_node(2, |cfg| {
        cfg.external_address = Some("localhost:26656".into());
    });
    client.start().await.unwrap();
    client
        .dial_peer_with_address(&server.net_address().unwrap())
        .await
        .unwrap();
    wait_for(|| !server.peers().is_empty()).await;

    let reported = p2p::NetAddress::with_id(client.node_id(), [127, 0, 0, 1].into(), 26656);
    let peer = server.peers().remove(0);
    assert_eq!(peer.net_address(), &reported);
    wait_for(|| book.has_address(&reported)).await;
    assert_eq!(lookups.load(Ordering::SeqCst), 1);
    client.stop();
    server.stop();
}

fn id_of(seed: u8) -> String {
    NodeKey::from_seed(&[seed; 32]).id().to_string()
}

/// The inbound limit holds against a peer that completes the handshake:
/// the connection is dropped and no reactor sees the peer. A peer on the
/// unconditional list is accepted over the limit.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn inbound_peers_over_the_limit_are_dropped_unless_unconditional() {
    let (server, echo) = configured_node(40, |c| {
        c.max_num_inbound_peers = 1;
        c.unconditional_peer_ids = vec![id_of(43)];
    });
    server.start().await.unwrap();
    let addr = server.net_address().unwrap();

    let (first, _) = configured_node(41, |_| {});
    first.start().await.unwrap();
    first.dial_peer_with_address(&addr).await.unwrap();
    // `peers()` lists a peer before the reactors hear of it.
    wait_for(|| *echo.peers.lock().unwrap() == vec![id_of(41)]).await;

    // The second peer authenticates, then the server hangs up.
    let (second, _) = configured_node(42, |_| {});
    second.start().await.unwrap();
    second.dial_peer_with_address(&addr).await.unwrap();
    wait_for(|| second.peers().is_empty()).await;
    assert!(server.get_peer(&second.node_id()).is_none());
    assert_eq!(server.num_peers().1, 1);
    assert_eq!(*echo.peers.lock().unwrap(), vec![id_of(41)]);

    let (vip, _) = configured_node(43, |_| {});
    vip.start().await.unwrap();
    vip.dial_peer_with_address(&addr).await.unwrap();
    // `peers()` lists a peer before the reactors hear of it.
    wait_for(|| *echo.peers.lock().unwrap() == vec![id_of(41), id_of(43)]).await;
    tokio::time::sleep(Duration::from_millis(300)).await;
    assert!(server.get_peer(&vip.node_id()).is_some());
    assert_eq!(vip.peers().len(), 1);
    assert_eq!(*echo.peers.lock().unwrap(), vec![id_of(41), id_of(43)]);

    for sw in [server, first, vip] {
        sw.stop();
    }

    // A dropped connection frees its slot in the transport. This server
    // takes no inbound peer and one connection per IP: the second try
    // still completes the handshake (and is dropped for the limit); it
    // is not refused as a second connection from that IP.
    let (full, echo) = configured_node(47, |c| {
        c.max_num_inbound_peers = 0;
        c.allow_duplicate_ip = false;
    });
    full.start().await.unwrap();
    let addr = full.net_address().unwrap();
    for _ in 0..2 {
        second.dial_peer_with_address(&addr).await.unwrap();
        wait_for(|| second.peers().is_empty()).await;
    }
    assert!(full.peers().is_empty());
    assert!(echo.peers.lock().unwrap().is_empty());
    full.stop();
    second.stop();
}

/// celestia-core accepts only peers with a block propagation channel and
/// both CAT mempool channels. A peer without them is dropped after the
/// handshake and no reactor sees it.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_celestia_peer_filter_drops_peers_without_the_required_channels() {
    let with = |channels: &[u8]| NodeInfo {
        channels: channels.to_vec(),
        ..NodeInfo::default()
    };
    for ok in [
        &[0x50, 0x31, 0x32][..],
        &[0x51, 0x31, 0x32],
        &[0x32, 0x31, 0x50, 0x51, 0x70],
    ] {
        p2p::switch::celestia_peer_filter(&with(ok)).unwrap();
    }
    for legacy in [
        &[][..],
        &[0x31, 0x32],
        &[0x20, 0x21, 0x22, 0x23, 0x31, 0x32],
    ] {
        assert_eq!(
            p2p::switch::celestia_peer_filter(&with(legacy)).unwrap_err(),
            "peer is only using legacy propagation"
        );
    }
    for no_cat in [&[0x50][..], &[0x50, 0x31], &[0x51, 0x32], &[0x50, 0x30]] {
        assert_eq!(
            p2p::switch::celestia_peer_filter(&with(no_cat)).unwrap_err(),
            "peer is not using CAT mempool"
        );
    }

    let (server, echo) = configured_node(44, |_| {});
    server.add_peer_filter(Arc::new(p2p::switch::celestia_peer_filter));
    server.start().await.unwrap();
    let addr = server.net_address().unwrap();
    let (peer, _) = configured_node(45, |_| {});
    peer.start().await.unwrap();
    peer.dial_peer_with_address(&addr).await.unwrap();
    wait_for(|| peer.peers().is_empty()).await;
    assert!(server.peers().is_empty());
    assert!(echo.peers.lock().unwrap().is_empty());

    // The filter also applies to the peers we dial.
    let err = server
        .dial_peer_with_address(&peer.net_address().unwrap())
        .await
        .unwrap_err();
    assert_eq!(
        err,
        p2p::SwitchError::Filtered(format!(
            "filtered ID<{}>: peer is only using legacy propagation",
            id_of(45)
        ))
    );
    assert!(server.peers().is_empty());
    server.stop();
    peer.stop();
}

#[tokio::test]
async fn switch_configuration_errors_name_the_bad_entry() {
    let (sw, _) = configured_node(46, |_| {});
    let err = sw.add_reactor(Arc::new(Echo::default())).unwrap_err();
    assert_eq!(
        err,
        p2p::SwitchError::Config("Channel 70 has multiple reactors".into())
    );
    assert_eq!(sw.node_info().channels, vec![ECHO]);

    let err = sw
        .add_unconditional_peer_ids(&[id_of(1), "not-an-id".into()])
        .unwrap_err();
    assert!(err.to_string().starts_with("wrong ID #1: "), "{err}");
    let err = sw.add_private_peer_ids(&["zz".into()]).unwrap_err();
    assert!(err.to_string().starts_with("wrong ID #0: "), "{err}");
}

/// A peer that speaks PEX by hand: it records the messages it gets and
/// sends what a test tells it to.
#[derive(Default)]
struct RawPex {
    got: Mutex<Vec<celestia_core_proto::tendermint::p2p::Message>>,
}

impl Reactor for RawPex {
    fn name(&self) -> String {
        "RAWPEX".into()
    }
    fn channels(&self) -> Vec<ChannelDescriptor> {
        vec![ChannelDescriptor {
            send_queue_capacity: 10,
            recv_message_capacity: p2p::pex::reactor::MAX_MSG_SIZE,
            ..ChannelDescriptor::new(p2p::pex::PEX_CHANNEL, 1)
        }]
    }
    fn receive(&self, env: Envelope) -> Result<(), String> {
        use prost::Message as _;
        let msg = celestia_core_proto::tendermint::p2p::Message::decode(env.message.as_slice())
            .map_err(|e| e.to_string())?;
        self.got.lock().unwrap().push(msg);
        Ok(())
    }
}

impl RawPex {
    fn requests(&self) -> usize {
        self.count(|m| matches!(m, pex_pb::message::Sum::PexRequest(_)))
    }
    fn replies(&self) -> usize {
        self.count(|m| matches!(m, pex_pb::message::Sum::PexAddrs(_)))
    }
    fn count(&self, f: impl Fn(&pex_pb::message::Sum) -> bool) -> usize {
        self.got
            .lock()
            .unwrap()
            .iter()
            .filter(|m| m.sum.as_ref().is_some_and(&f))
            .count()
    }
}

use celestia_core_proto::tendermint::p2p as pex_pb;

fn pex_request() -> pex_pb::Message {
    pex_pb::Message {
        sum: Some(pex_pb::message::Sum::PexRequest(pex_pb::PexRequest {})),
    }
}

fn pex_addrs(addrs: Vec<pex_pb::NetAddress>) -> pex_pb::Message {
    pex_pb::Message {
        sum: Some(pex_pb::message::Sum::PexAddrs(pex_pb::PexAddrs { addrs })),
    }
}

/// A node with the PEX reactor (request interval: `period / 3`) and its
/// address book.
fn pex_node_with_period(seed: u8, period: Duration) -> (Switch, Arc<AddrBook>) {
    let (sw, book, _) = pex_node(
        seed,
        PexConfig {
            ensure_peers_period: period,
            ..PexConfig::default()
        },
    );
    (sw, book)
}

/// The hand-driven peer: its switch and reactor.
fn raw_pex_peer(seed: u8) -> (Switch, Arc<RawPex>) {
    let (sw, _) = configured_node(seed, |_| {});
    let raw = Arc::new(RawPex::default());
    sw.add_reactor(raw.clone()).unwrap();
    (sw, raw)
}

fn some_addr(n: u8) -> p2p::NetAddress {
    p2p::NetAddress::with_id(
        NodeKey::from_seed(&[200 + n; 32]).id(),
        std::net::IpAddr::from([8, 8, n, 1]),
        26656,
    )
}

/// A peer may ask for addresses, but not faster than the node itself
/// would. A peer that asks too soon is disconnected and banned, so it
/// cannot use the node to map the network or to keep it busy.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_peer_that_asks_for_addresses_too_often_is_banned() {
    // The minimum interval between requests is a third of the period. The
    // first node has a short one, which the test waits out. The second has
    // one that no slow machine outlasts, so its third request is too soon
    // however late it comes.
    let periods = [Duration::from_millis(300), Duration::from_secs(3_600)];
    for (i, period) in periods.into_iter().enumerate() {
        let patient = i == 0;
        let seed = 50 + 2 * u8::try_from(i).unwrap();
        let (node, book) = pex_node_with_period(seed, period);
        node.start().await.unwrap();
        book.add_address(&some_addr(1), &some_addr(2)).unwrap();
        let (peer_sw, raw) = raw_pex_peer(seed + 1);
        peer_sw.start().await.unwrap();
        let addr = node.net_address().unwrap();
        peer_sw.dial_peer_with_address(&addr).await.unwrap();
        let to_node = peer_sw.get_peer(&node.node_id()).unwrap();
        let peer_addr = peer_sw.net_address().unwrap();
        let request = pex_request();
        let ask = || to_node.send_msg(p2p::pex::PEX_CHANNEL, &request);

        // The first two requests may come at once (as in Go).
        assert!(ask().await);
        assert!(ask().await);
        wait_for(|| raw.replies() == 2).await;
        // Each reply has the address the node knows.
        let reply = raw
            .got
            .lock()
            .unwrap()
            .iter()
            .find_map(|m| match &m.sum {
                Some(pex_pb::message::Sum::PexAddrs(a)) => Some(a.clone()),
                _ => None,
            })
            .unwrap();
        assert!(reply.addrs.contains(&some_addr(1).to_proto()), "{reply:?}");

        if patient {
            // A third request after the interval (100 ms) is fine too.
            tokio::time::sleep(period / 3 + Duration::from_millis(50)).await;
            assert!(ask().await);
            wait_for(|| raw.replies() == 3).await;
            assert_eq!(node.peers().len(), 1);
            assert!(!book.is_banned(&peer_addr));
        } else {
            // The third comes too soon.
            assert!(ask().await);
            wait_for(|| node.peers().is_empty()).await;
            assert_eq!(raw.replies(), 2);
            wait_for(|| book.is_banned(&peer_addr)).await;
            assert!(!book.has_address(&peer_addr));
        }
        node.stop();
        peer_sw.stop();
    }
}

/// Addresses that the node did not ask for are not taken, and the sender
/// is disconnected and banned: a peer cannot push addresses into the
/// book.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn addresses_the_node_did_not_ask_for_are_refused() {
    let (node, book) = pex_node_with_period(52, Duration::from_secs(600));
    node.start().await.unwrap();
    let (peer_sw, _raw) = raw_pex_peer(53);
    peer_sw.start().await.unwrap();
    peer_sw
        .dial_peer_with_address(&node.net_address().unwrap())
        .await
        .unwrap();
    let to_node = peer_sw.get_peer(&node.node_id()).unwrap();
    wait_for(|| node.peers().len() == 1).await;

    let pushed: Vec<pex_pb::NetAddress> = (1..=5).map(|n| some_addr(n).to_proto()).collect();
    assert!(
        to_node
            .send_msg(p2p::pex::PEX_CHANNEL, &pex_addrs(pushed))
            .await
    );
    wait_for(|| node.peers().is_empty()).await;
    for n in 1..=5 {
        assert!(!book.has_address(&some_addr(n)));
    }
    node.stop();
    peer_sw.stop();
}

/// A node that dialed a hand-driven peer from its book and asked it for
/// addresses.
struct Asked {
    node: Switch,
    book: Arc<AddrBook>,
    peer_sw: Switch,
    peer_addr: p2p::NetAddress,
    to_node: Arc<p2p::Peer>,
}

async fn asked(node_seed: u8, peer_seed: u8) -> Asked {
    let (peer_sw, raw) = raw_pex_peer(peer_seed);
    peer_sw.start().await.unwrap();
    let peer_addr = peer_sw.net_address().unwrap();
    // The peer's address is in the book: the node's first PEX round
    // dials it and asks it for more addresses.
    let (node, book) = pex_node_with_period(node_seed, Duration::from_secs(600));
    book.add_address(&peer_addr, &peer_addr).unwrap();
    node.start().await.unwrap();
    wait_for(|| raw.requests() == 1).await;
    let to_node = peer_sw.get_peer(&node.node_id()).unwrap();
    Asked {
        node,
        book,
        peer_sw,
        peer_addr,
        to_node,
    }
}

impl Asked {
    async fn reply(&self, addrs: Vec<pex_pb::NetAddress>) {
        assert!(
            self.to_node
                .send_msg(p2p::pex::PEX_CHANNEL, &pex_addrs(addrs))
                .await
        );
    }
    async fn wait_banned(&self) {
        wait_for(|| self.node.peers().is_empty()).await;
        wait_for(|| self.book.is_banned(&self.peer_addr)).await;
    }
    fn stop(&self) {
        self.node.stop();
        self.peer_sw.stop();
    }
}

/// The node asks a peer it dialed for addresses. A good reply fills the
/// book. A second reply to the one request is unsolicited: the peer is
/// disconnected and banned. So is a peer whose reply has an IP address or
/// port that does not decode, and nothing of that reply is kept. As in
/// Go, an address with a malformed ID is only left out.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn replies_to_an_address_request() {
    let good: Vec<pex_pb::NetAddress> = (1..=3).map(|n| some_addr(n).to_proto()).collect();
    let with = |extra: pex_pb::NetAddress| {
        let mut v = good.clone();
        v.push(extra);
        v
    };

    // A good reply with one malformed ID, then one more reply.
    let a = asked(54, 55).await;
    a.reply(with(pex_pb::NetAddress {
        id: "not-a-node-id".into(),
        ip: "8.8.8.8".into(),
        port: 26656,
    }))
    .await;
    wait_for(|| (1..=3).all(|n| a.book.has_address(&some_addr(n)))).await;
    assert_eq!(a.book.size(), 4, "the three good addresses and the peer");
    assert_eq!(a.node.peers().len(), 1);
    a.reply(vec![some_addr(9).to_proto()]).await;
    a.wait_banned().await;
    assert!(!a.book.has_address(&some_addr(9)));
    a.stop();

    // A reply with an IP address or a port that does not decode.
    let broken = [
        pex_pb::NetAddress {
            id: some_addr(8).id.unwrap().to_string(),
            ip: "not-an-ip".into(),
            port: 26656,
        },
        pex_pb::NetAddress {
            id: some_addr(8).id.unwrap().to_string(),
            ip: "8.8.8.8".into(),
            port: 65536,
        },
    ];
    for (i, bad) in broken.into_iter().enumerate() {
        let seed = 56 + 2 * u8::try_from(i).unwrap();
        let a = asked(seed, seed + 1).await;
        a.reply(with(bad)).await;
        a.wait_banned().await;
        for n in 1..=3 {
            assert!(!a.book.has_address(&some_addr(n)));
        }
        assert!(a.book.is_empty());
        a.stop();
    }
}

/// As Go's peer goroutine recovers a reactor's panic: a message that
/// panics the reactor stops only the peer that sent it. The reactor keeps
/// serving the other peers.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reactor_panic_stops_only_the_sending_peer() {
    let (a, echo_a) = echo_node(81, vec![]);
    a.start().await.unwrap();
    let a_addr = a.net_address().unwrap();
    let (b, _echo_b) = echo_node(82, vec![]);
    b.start().await.unwrap();
    let (c, _echo_c) = echo_node(83, vec![]);
    c.start().await.unwrap();
    b.dial_peer_with_address(&a_addr).await.unwrap();
    c.dial_peer_with_address(&a_addr).await.unwrap();
    wait_for(|| a.peers().len() == 2).await;

    let pb = b.get_peer(&a.node_id()).unwrap();
    assert!(pb.send(ECHO, b"panic".to_vec()).await);
    wait_for(|| a.get_peer(&b.node_id()).is_none()).await;

    let pc = c.get_peer(&a.node_id()).unwrap();
    assert!(pc.send(ECHO, b"after".to_vec()).await);
    wait_for(|| echo_a.got.lock().unwrap().contains(&b"after".to_vec())).await;
    assert!(a.get_peer(&c.node_id()).is_some());
    a.stop();
    b.stop();
    c.stop();
}
