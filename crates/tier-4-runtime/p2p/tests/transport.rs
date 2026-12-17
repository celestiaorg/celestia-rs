//! The transport is where a TCP connection becomes an authenticated peer.
//! These tests connect transports over loopback TCP and check each reason
//! to refuse a connection: a key that is not the dialed one, a NodeInfo
//! for another key, a connection to ourselves, another network, a second
//! connection from one IP, and a peer that stays silent.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::net::{IpAddr, Ipv4Addr};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use p2p::secret_connection::{ByteWrite, SecretConnection, put_uvarint};
use p2p::transport::{RejectReason, UpgradedConn};
use p2p::{
    NetAddress, NodeInfo, NodeKey, ProtocolVersion, Resolver, Transport, TransportConfig,
    TransportError,
};
use tokio::net::{TcpListener, TcpStream};

const LOCALHOST: IpAddr = IpAddr::V4(Ipv4Addr::LOCALHOST);

fn key(seed: u8) -> NodeKey {
    NodeKey::from_seed(&[seed; 32])
}

fn info(seed: u8) -> NodeInfo {
    NodeInfo {
        protocol_version: ProtocolVersion {
            p2p: 8,
            block: 11,
            app: 0,
        },
        id: key(seed).id().to_string(),
        listen_addr: "127.0.0.1:26656".into(),
        network: "test-chain".into(),
        version: "0.38.17".into(),
        channels: vec![0x40],
        moniker: format!("node{seed}"),
        ..NodeInfo::default()
    }
}

fn config() -> TransportConfig {
    TransportConfig {
        handshake_timeout: Duration::from_secs(5),
        ..TransportConfig::default()
    }
}

fn transport(seed: u8) -> Transport {
    Transport::new(key(seed), info(seed), config())
}

async fn listener() -> (TcpListener, u16) {
    let l = TcpListener::bind((LOCALHOST, 0)).await.unwrap();
    let port = l.local_addr().unwrap().port();
    (l, port)
}

type Upgrade = Result<UpgradedConn, TransportError>;

/// `dialer` dials `listener_side`, expecting the key of seed `expected`.
/// Returns what each side got.
async fn connect(
    dialer: &Transport,
    listener_side: &Transport,
    expected: u8,
) -> (Upgrade, Upgrade) {
    connect_on(&listener().await, dialer, listener_side, expected).await
}

/// As [`connect`], on a listener the caller keeps. A test that holds one
/// connection open and makes another must use one listener, as a node
/// does: the transport tells connections apart by the remote address, and
/// the kernel can give two dials the same source port when they go to
/// different listening ports.
async fn connect_on(
    (l, port): &(TcpListener, u16),
    dialer: &Transport,
    listener_side: &Transport,
    expected: u8,
) -> (Upgrade, Upgrade) {
    let addr = NetAddress::with_id(key(expected).id(), LOCALHOST, *port);
    tokio::join!(dialer.dial(&addr), async {
        let (stream, _) = l.accept().await.unwrap();
        listener_side.accept(stream).await
    })
}

fn reason(res: Upgrade) -> RejectReason {
    match res {
        Err(TransportError::Rejected(r)) => r,
        other => panic!("expected a rejection, got {other:?}"),
    }
}

#[tokio::test]
async fn both_sides_learn_the_authenticated_peer() {
    let (a, b) = (transport(1), transport(2));
    let (dialed, accepted) = connect(&a, &b, 2).await;
    let (dialed, accepted) = (dialed.unwrap(), accepted.unwrap());
    assert_eq!(dialed.id, key(2).id());
    assert!(dialed.outbound);
    assert_eq!(dialed.node_info, info(2));
    assert_eq!(dialed.socket_addr.id, Some(key(2).id()));
    assert_eq!(accepted.id, key(1).id());
    assert!(!accepted.outbound);
    assert_eq!(accepted.node_info, info(1));
    assert_eq!(accepted.socket_addr.id, Some(key(1).id()));
    assert_eq!(accepted.socket_addr.socket_addr(), accepted.remote_addr);
}

/// The dialer expects the key of node 3, but node 2 answers (a hijacked
/// address or a stale address book entry).
#[tokio::test]
async fn dial_refuses_a_peer_that_has_another_key() {
    let (a, b) = (transport(1), transport(2));
    let (dialed, _) = connect(&a, &b, 3).await;
    assert_eq!(
        reason(dialed),
        RejectReason::AuthFailure(format!(
            "conn.ID ({}) dialed ID ({}) mismatch",
            key(2).id(),
            key(3).id()
        ))
    );
}

/// A peer cannot claim another node's ID in its NodeInfo: the ID must be
/// the one of the key that signed the SecretConnection challenge.
#[tokio::test]
async fn node_info_for_another_key_is_refused_on_both_sides() {
    let a = transport(1);
    let liar = Transport::new(key(2), info(3), config());
    let (dialed, _) = connect(&a, &liar, 2).await;
    let want = RejectReason::AuthFailure(format!(
        "conn.ID ({}) NodeInfo.ID ({}) mismatch",
        key(2).id(),
        key(3).id()
    ));
    assert_eq!(reason(dialed), want);

    // The liar dials: the accepting side refuses it too.
    let liar = Transport::new(key(2), info(3), config());
    let b = transport(4);
    let (_, accepted) = connect(&liar, &b, 4).await;
    assert_eq!(reason(accepted), want);
}

#[tokio::test]
async fn a_connection_to_ourselves_is_refused_and_forgotten() {
    let a = transport(1);
    let also_a = transport(1);
    let (dialed, accepted) = connect(&a, &also_a, 1).await;
    let err = dialed.unwrap_err();
    assert!(err.is_self(), "{err}");
    assert!(
        err.to_string()
            .starts_with(&format!("self ID<{}@127.0.0.1:", key(1).id()))
    );
    assert!(accepted.unwrap_err().is_self());

    // The failed connection does not count as a connection from that IP.
    let b = transport(2);
    let (dialed, accepted) = connect(&a, &b, 2).await;
    dialed.unwrap();
    accepted.unwrap();
}

#[tokio::test]
async fn incompatible_and_invalid_node_infos_are_refused() {
    type Change = fn(&mut NodeInfo);
    let cases: Vec<(Change, RejectReason)> = vec![
        (
            |ni| ni.network = "other-chain".into(),
            RejectReason::Incompatible(
                "peer is on a different network. Got other-chain, expected test-chain".into(),
            ),
        ),
        (
            |ni| ni.protocol_version.block = 12,
            RejectReason::Incompatible(
                "peer is on a different Block version. Got 12, expected 11".into(),
            ),
        ),
        (
            |ni| ni.channels = vec![0x41],
            RejectReason::Incompatible(
                "peer has no common channels. Our channels: [64] ; Peer channels: [65]".into(),
            ),
        ),
        (
            |ni| ni.moniker = String::new(),
            RejectReason::NodeInfoInvalid(
                "info.Moniker must be valid non-empty ASCII text without tabs, but got ".into(),
            ),
        ),
        (
            |ni| ni.channels = vec![0x40, 0x40],
            RejectReason::NodeInfoInvalid("info.Channels contains duplicate channel id 64".into()),
        ),
    ];
    for (change, want) in cases {
        let a = transport(1);
        let mut theirs = info(2);
        change(&mut theirs);
        let b = Transport::new(key(2), theirs, config());
        let (dialed, _) = connect(&a, &b, 2).await;
        assert_eq!(reason(dialed), want);
    }
}

/// One IP gets one connection unless the operator allows more. The slot
/// is free again after `cleanup`.
#[tokio::test]
async fn a_second_connection_from_one_ip_is_filtered_unless_allowed() {
    let b = transport(2);
    let on_b = listener().await;
    let (first, accepted) = connect_on(&on_b, &transport(1), &b, 2).await;
    let (_first, accepted) = (first.unwrap(), accepted.unwrap());

    let (second, refused) = connect_on(&on_b, &transport(3), &b, 2).await;
    assert_eq!(
        reason(refused),
        RejectReason::Filtered("ip<127.0.0.1> already connected".into())
    );
    assert!(second.is_err());

    b.cleanup(accepted.remote_addr);
    let (third, accepted) = connect_on(&on_b, &transport(4), &b, 2).await;
    third.unwrap();
    assert_eq!(accepted.unwrap().id, key(4).id());

    let open = Transport::new(
        key(5),
        info(5),
        TransportConfig {
            allow_duplicate_ip: true,
            ..config()
        },
    );
    let on_open = listener().await;
    let (c1, a1) = connect_on(&on_open, &transport(6), &open, 5).await;
    let (c2, a2) = connect_on(&on_open, &transport(7), &open, 5).await;
    for r in [c1, a1, c2, a2] {
        r.unwrap();
    }
}

fn impatient(seed: u8) -> Transport {
    Transport::new(
        key(seed),
        info(seed),
        TransportConfig {
            handshake_timeout: Duration::from_millis(300),
            ..TransportConfig::default()
        },
    )
}

/// A peer that accepts the TCP connection and then says nothing must not
/// hold a dial (and its connection slot) for longer than the handshake
/// timeout.
#[tokio::test]
async fn a_silent_peer_is_dropped_after_the_handshake_timeout() {
    let a = impatient(1);
    let (l, port) = listener().await;
    let addr = NetAddress::with_id(key(2).id(), LOCALHOST, port);
    let started = Instant::now();
    let (dialed, _held) = tokio::join!(a.dial(&addr), async { l.accept().await.unwrap() });
    assert_eq!(
        reason(dialed),
        RejectReason::AuthFailure("secret conn failed: i/o timeout".into())
    );
    assert!(started.elapsed() < Duration::from_secs(3));
}

/// The peer completes the SecretConnection handshake and then `after`
/// runs on its side of the connection. The peer keeps its side open until
/// the dial returns, however long the dialer takes: what the dial returns
/// then comes from what the peer sent, never from the peer's close.
async fn dial_scripted_peer<F, Fut, T>(a: &Transport, after: F) -> Upgrade
where
    F: FnOnce(SecretConnection<TcpStream>) -> Fut,
    Fut: Future<Output = T>,
{
    let (l, port) = listener().await;
    let addr = NetAddress::with_id(key(2).id(), LOCALHOST, port);
    let dial_returned = tokio::sync::Notify::new();
    let (dialed, _held) = tokio::join!(
        async {
            let dialed = a.dial(&addr).await;
            dial_returned.notify_one();
            dialed
        },
        async {
            let (stream, _) = l.accept().await.unwrap();
            let sc = SecretConnection::handshake(stream, &key(2)).await.unwrap();
            let held = after(sc).await;
            dial_returned.notified().await;
            held
        }
    );
    dialed
}

#[tokio::test]
async fn a_peer_that_sends_no_node_info_is_dropped_after_the_timeout() {
    let a = impatient(1);
    let started = Instant::now();
    let dialed = dial_scripted_peer(&a, |sc| async move { sc }).await;
    assert_eq!(
        reason(dialed),
        RejectReason::AuthFailure("handshake failed: i/o timeout".into())
    );
    assert!(started.elapsed() < Duration::from_secs(3));
}

#[tokio::test]
async fn an_oversized_or_malformed_node_info_is_refused() {
    // A length prefix above the NodeInfo limit: refused before any of the
    // body is read.
    let a = transport(1);
    let dialed = dial_scripted_peer(&a, |sc| async move {
        let (r, mut w) = sc.into_split();
        let mut frame = Vec::new();
        put_uvarint(&mut frame, 10_241);
        w.write_all_bytes(&frame).await.unwrap();
        (r, w)
    })
    .await;
    assert_eq!(
        reason(dialed),
        RejectReason::AuthFailure(
            "handshake failed: message exceeds max size (10241 > 10240)".into()
        )
    );

    // Bytes that are not a NodeInfo message.
    let a = transport(1);
    let dialed = dial_scripted_peer(&a, |sc| async move {
        let (r, mut w) = sc.into_split();
        w.write_all_bytes(&[3, 0xff, 0xff, 0xff]).await.unwrap();
        (r, w)
    })
    .await;
    match reason(dialed) {
        RejectReason::AuthFailure(e) => assert!(e.starts_with("handshake failed: "), "{e}"),
        other => panic!("{other:?}"),
    }
}

#[tokio::test]
async fn dial_to_a_closed_port_is_an_io_error() {
    // A port that refuses connections for the whole test: the socket is
    // bound and never listens. A listener bound and then dropped would let
    // any other process take the port before the dial.
    let closed = tokio::net::TcpSocket::new_v4().unwrap();
    closed.bind((LOCALHOST, 0).into()).unwrap();
    let port = closed.local_addr().unwrap().port();
    let a = transport(1);
    let addr = NetAddress::with_id(key(2).id(), LOCALHOST, port);
    match a.dial(&addr).await {
        Err(TransportError::Io(e)) => {
            assert!(
                e.starts_with(&format!("dial tcp 127.0.0.1:{port}: ")),
                "{e}"
            );
        }
        other => panic!("{other:?}"),
    }
    // Nothing is left that would filter the next dial to that address.
    let (l, port) = listener().await;
    let addr = NetAddress::with_id(key(2).id(), LOCALHOST, port);
    let b = transport(2);
    let (dialed, accepted) = tokio::join!(a.dial(&addr), async {
        let (stream, _) = l.accept().await.unwrap();
        b.accept(stream).await
    });
    dialed.unwrap();
    accepted.unwrap();
}

/// A NodeInfo for `seed` that reports a host name as its listen address.
fn named(seed: u8, host: &str) -> NodeInfo {
    NodeInfo {
        listen_addr: format!("{host}:26656"),
        ..info(seed)
    }
}

/// A transport that looks up host names with `lookup`.
fn resolving(
    seed: u8,
    handshake_timeout: Duration,
    lookup: impl Fn(&str) -> std::io::Result<Vec<IpAddr>> + Send + Sync + 'static,
) -> Transport {
    Transport::new(
        key(seed),
        info(seed),
        TransportConfig {
            handshake_timeout,
            resolver: Resolver::with_lookup(lookup),
            ..TransportConfig::default()
        },
    )
}

/// Holds lookups until it is opened (or dropped).
#[derive(Clone, Default)]
struct Gate(Arc<(Mutex<bool>, Condvar)>);

impl Gate {
    /// Block until the gate opens. Gives up after 20 s, so that a lookup
    /// which holds a runtime worker fails the test and does not hang it.
    fn wait(&self) {
        let (open, cv) = &*self.0;
        let guard = open.lock().unwrap();
        drop(
            cv.wait_timeout_while(guard, Duration::from_secs(20), |open| !*open)
                .unwrap(),
        );
    }
}

impl Drop for Gate {
    fn drop(&mut self) {
        let (open, cv) = &*self.0;
        *open.lock().unwrap() = true;
        cv.notify_all();
    }
}

/// The peer chooses the host name in its listen address, and so chooses
/// how long the lookup takes. The lookup must not hold a runtime worker,
/// and the handshake timeout must end it. This runtime has one worker: a
/// lookup on the worker would stop the ticker and the timeout too.
#[tokio::test]
async fn a_slow_lookup_of_the_reported_listen_address_does_not_hold_the_runtime() {
    let gate = Gate::default();
    let held = gate.clone();
    let server = resolving(2, Duration::from_millis(300), move |_| {
        held.wait();
        Ok(vec![LOCALHOST])
    });
    let client = Transport::new(key(1), named(1, "slow.example"), config());

    let ticks = Arc::new(AtomicUsize::new(0));
    let heartbeat = tokio::spawn({
        let ticks = ticks.clone();
        async move {
            loop {
                tokio::time::sleep(Duration::from_millis(10)).await;
                ticks.fetch_add(1, Ordering::SeqCst);
            }
        }
    });

    let start = Instant::now();
    let before = ticks.load(Ordering::SeqCst);
    let (_, accepted) = connect(&client, &server, 2).await;
    let took = start.elapsed();
    let ticked = ticks.load(Ordering::SeqCst) - before;
    heartbeat.abort();

    match reason(accepted) {
        RejectReason::NodeInfoInvalid(e) => assert!(e.contains("timeout"), "{e}"),
        other => panic!("expected an invalid NodeInfo, got {other:?}"),
    }
    assert!(took < Duration::from_secs(5), "the handshake took {took:?}");
    assert!(ticked >= 5, "other tasks ran {ticked} times in {took:?}");
    drop(gate);
}

/// A peer that reports a DNS name is accepted when the name resolves, as
/// Go does, and refused when it does not. The address is resolved one
/// time; an IP literal needs no lookup.
#[tokio::test]
async fn a_name_in_the_listen_address_is_resolved_once_in_the_handshake() {
    let lookups = Arc::new(Mutex::new(Vec::new()));
    let seen = lookups.clone();
    let server = resolving(2, Duration::from_secs(5), move |host| {
        seen.lock().unwrap().push(host.to_string());
        match host {
            "node.example" => Ok(vec!["192.0.2.7".parse().unwrap()]),
            _ => Err(std::io::Error::other("no such host")),
        }
    });
    let on_server = listener().await;

    let literal = transport(1);
    let (_, accepted) = connect_on(&on_server, &literal, &server, 2).await;
    let accepted = accepted.unwrap();
    assert_eq!(
        accepted.net_address,
        NetAddress::with_id(key(1).id(), LOCALHOST, 26656)
    );
    assert!(lookups.lock().unwrap().is_empty());
    server.cleanup(accepted.remote_addr);

    let good = Transport::new(key(3), named(3, "node.example"), config());
    let (_, accepted) = connect_on(&on_server, &good, &server, 2).await;
    let accepted = accepted.unwrap();
    assert_eq!(
        accepted.net_address,
        NetAddress::with_id(key(3).id(), "192.0.2.7".parse().unwrap(), 26656)
    );
    assert_eq!(*lookups.lock().unwrap(), ["node.example"]);
    // The debug form names the connection, not the address the peer reports.
    let shown = format!("{accepted:?}");
    assert!(shown.contains("outbound: false"), "{shown}");
    assert!(!shown.contains("192.0.2.7"), "{shown}");
    server.cleanup(accepted.remote_addr);

    let bad = Transport::new(key(4), named(4, "missing.example"), config());
    let (_, accepted) = connect_on(&on_server, &bad, &server, 2).await;
    let refused = accepted.unwrap_err();
    assert!(
        refused
            .to_string()
            .starts_with("node info invalid: error looking up host: missing.example"),
        "{refused}"
    );
    assert!(matches!(
        refused,
        TransportError::Rejected(RejectReason::NodeInfoInvalid(_))
    ));
}
