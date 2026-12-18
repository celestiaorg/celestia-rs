//! Tests of the socket signer client against fake signers.

#![expect(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use p2p::secret_connection::Plain;
use tokio::io::AsyncWriteExt as _;

use super::*;
use crate::{FilePv, FilePvKey};

const CHAIN: &str = "test-chain";

/// How the fake signer treats requests.
#[derive(Clone, Copy)]
enum Mode {
    /// Signs everything.
    Normal,
    /// Closes the connection on a `SignRawBytesRequest` (a signer
    /// without raw-bytes support), then dials again.
    HangUpOnRaw,
    /// Answers votes after this delay.
    SlowVotes(Duration),
}

#[derive(Default)]
struct Counters {
    connections: AtomicUsize,
    raw: AtomicUsize,
}

/// A socket signer over a Unix socket that signs with a [`FilePv`],
/// dials again after a disconnect (as tmkms and Horcrux do) and counts
/// its connections and the raw-bytes requests it received.
fn spawn_signer(socket: PathBuf, mode: Mode) -> (FilePvKey, Arc<Counters>) {
    let key = FilePvKey::from_priv_key(crypto::ed25519::private_key_from_seed(&[7; 32])).unwrap();
    let mut signer = FilePv::new(key.clone(), None, None);
    let counters = Arc::new(Counters::default());
    let c = Arc::clone(&counters);
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            loop {
                let stream = loop {
                    match tokio::net::UnixStream::connect(&socket).await {
                        Ok(s) => break s,
                        Err(_) if c.connections.load(Ordering::SeqCst) > 0 && !socket.exists() => {
                            return;
                        }
                        Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                    }
                };
                c.connections.fetch_add(1, Ordering::SeqCst);
                let (reader, mut writer) = stream.into_split();
                let mut reader = Plain(reader);
                loop {
                    let Ok((bytes, _)) = read_delimited(&mut reader, 1 << 20).await else {
                        break;
                    };
                    let request = wire::Message::decode(bytes.as_slice()).unwrap();
                    let response = match request.sum.unwrap() {
                        Sum::PubKeyRequest(_) => Sum::PubKeyResponse(wire::PubKeyResponse {
                            pub_key: Some(signer.pub_key().unwrap().to_proto()),
                            error: None,
                        }),
                        Sum::SignVoteRequest(req) => {
                            if let Mode::SlowVotes(d) = mode {
                                tokio::time::sleep(d).await;
                            }
                            let mut vote = req.vote.unwrap();
                            signer.sign_vote(&req.chain_id, &mut vote).unwrap();
                            Sum::SignedVoteResponse(wire::SignedVoteResponse {
                                vote: Some(vote),
                                error: None,
                            })
                        }
                        Sum::SignRawBytesRequest(req) => {
                            c.raw.fetch_add(1, Ordering::SeqCst);
                            if let Mode::HangUpOnRaw = mode {
                                break;
                            }
                            Sum::SignedRawBytesResponse(wire::SignedRawBytesResponse {
                                signature: signer
                                    .sign_raw_bytes(&req.chain_id, &req.unique_id, &req.raw_bytes)
                                    .unwrap(),
                                error: None,
                            })
                        }
                        Sum::PingRequest(_) => Sum::PingResponse(wire::PingResponse {}),
                        other => panic!("unexpected request {other:?}"),
                    };
                    let msg = wire::Message {
                        sum: Some(response),
                    };
                    if writer
                        .write_all(&msg.encode_length_delimited_to_vec())
                        .await
                        .is_err()
                    {
                        break;
                    }
                }
            }
        });
    });
    (key, counters)
}

fn listen(socket: &std::path::Path) -> RemotePv {
    RemotePv::listen_without_retries(
        &format!("unix://{}", socket.display()),
        CHAIN,
        NodeKey::from_seed(&[1; 32]),
    )
    .unwrap()
}

fn listen_retrying(socket: &std::path::Path, retry: Retry) -> RemotePv {
    RemotePv::listen_with(
        &format!("unix://{}", socket.display()),
        CHAIN,
        NodeKey::from_seed(&[1; 32]),
        Vec::new(),
        retry,
    )
    .unwrap()
}

fn prevote(height: i64) -> types::Vote {
    types::Vote {
        r#type: ctypes::vote::PREVOTE_TYPE,
        height,
        round: 0,
        timestamp: Some(protobuf_wkt::Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }),
        validator_address: vec![0; 20],
        ..Default::default()
    }
}

#[test]
fn raw_bytes_handle_shares_the_signer_connection() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let (key, counters) = spawn_signer(socket.clone(), Mode::Normal);
    let mut pv = listen(&socket);
    let handle = pv.raw_bytes_signer();
    assert_eq!(handle.pub_key(), key.pub_key());

    // Raw-bytes signing from other threads while consensus signs votes.
    // Callers beyond the small raw queue get a quick "busy" error and
    // retry here.
    let workers: Vec<_> = (0..4u8)
        .map(|i| {
            let h = handle.clone();
            thread::spawn(move || {
                for j in 0..5u8 {
                    let msg = [i, j];
                    let sig = loop {
                        match h.sign_raw_bytes(CHAIN, "fibre", &msg) {
                            Ok(sig) => break sig,
                            Err(e) if e.0.contains("busy") => {
                                thread::sleep(Duration::from_millis(1));
                            }
                            Err(e) => panic!("{e}"),
                        }
                    };
                    let sb = raw_bytes_message_sign_bytes(CHAIN, "fibre", &msg).unwrap();
                    assert!(h.pub_key().verify_signature(&sb, &sig));
                }
            })
        })
        .collect();
    for height in 1..=5 {
        let mut vote = prevote(height);
        pv.sign_vote(CHAIN, &mut vote).unwrap();
        assert_eq!(vote.signature.len(), 64);
    }
    for w in workers {
        w.join().unwrap();
    }
    assert_eq!(counters.raw.load(Ordering::SeqCst), 20);
    assert_eq!(counters.connections.load(Ordering::SeqCst), 1);
    assert_eq!(handle.disabled(), None);

    assert_eq!(
        handle
            .sign_raw_bytes("other-chain", "fibre", b"x")
            .unwrap_err()
            .0,
        "remote signer chain ID mismatch: expected \"test-chain\", got \"other-chain\""
    );

    drop(pv);
    assert_eq!(
        handle.sign_raw_bytes(CHAIN, "fibre", b"x").unwrap_err().0,
        "remote signer worker stopped"
    );
}

/// A signer that drops the connection on `SignRawBytes` costs exactly
/// one reconnect: the raw path is then disabled for good, and votes
/// keep signing.
#[test]
fn a_raw_request_that_costs_the_connection_disables_the_raw_path() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let (_, counters) = spawn_signer(socket.clone(), Mode::HangUpOnRaw);
    let mut pv = listen(&socket);
    let handle = pv.raw_bytes_signer();

    let err = handle.sign_raw_bytes(CHAIN, "fibre", b"cert").unwrap_err();
    assert!(err.0.starts_with("remote signer connection"), "{err}");
    let reason = handle.disabled().expect("raw path disabled");
    assert!(reason.contains("SignRawBytes"), "{reason}");

    // Consensus recovers after the one reconnect.
    let deadline = std::time::Instant::now() + Duration::from_secs(10);
    let mut height = 1;
    loop {
        let mut vote = prevote(height);
        match pv.sign_vote(CHAIN, &mut vote) {
            Ok(()) => break,
            Err(_) if std::time::Instant::now() < deadline => {
                height += 1;
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("{e}"),
        }
    }

    // Later raw requests fail at once without reaching the signer.
    for _ in 0..5 {
        let err = handle.sign_raw_bytes(CHAIN, "fibre", b"again").unwrap_err();
        assert!(err.0.contains("disabled"), "{err}");
    }
    for h in height + 1..height + 4 {
        pv.sign_vote(CHAIN, &mut prevote(h)).unwrap();
    }
    assert_eq!(counters.raw.load(Ordering::SeqCst), 1);
    assert_eq!(counters.connections.load(Ordering::SeqCst), 2);
}

/// With both queues non-empty the consensus request goes first.
#[test]
fn consensus_requests_are_served_before_raw_requests() {
    let rt = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let (consensus_tx, consensus) = async_mpsc::channel(QUEUED_REQUESTS_MAX);
    let (raw_tx, raw) = async_mpsc::channel(RAW_QUEUE_CAP);
    let mut queues = Queues { consensus, raw };
    let request = |message| Request {
        message,
        reply: mpsc::sync_channel(1).0,
        deadline: None,
        slot: None,
    };
    raw_tx
        .try_send(request(Sum::PingRequest(wire::PingRequest {})))
        .unwrap_or_else(|_| panic!("send"));
    consensus_tx
        .try_send(request(Sum::PubKeyRequest(wire::PubKeyRequest::default())))
        .unwrap_or_else(|_| panic!("send"));
    let first = rt.block_on(queues.next()).unwrap();
    assert!(matches!(first.message, Sum::PubKeyRequest(_)));
    let second = rt.block_on(queues.next()).unwrap();
    assert!(matches!(second.message, Sum::PingRequest(_)));
}

/// A raw request that waited past its deadline behind a slow vote is
/// dropped without reaching the signer; callers beyond the raw queue
/// cap fail at once.
#[test]
fn stale_and_excess_raw_requests_are_not_sent() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let slow = RAW_DEADLINE + Duration::from_millis(500);
    let (_, counters) = spawn_signer(socket.clone(), Mode::SlowVotes(slow));
    let mut pv = listen(&socket);
    let handle = pv.raw_bytes_signer();
    let voter = thread::spawn(move || {
        pv.sign_vote(CHAIN, &mut prevote(1)).unwrap();
        pv
    });
    thread::sleep(Duration::from_millis(100));
    let raw: Vec<_> = (0..RAW_QUEUE_CAP + 2)
        .map(|i| {
            let h = handle.clone();
            let t = thread::spawn(move || h.sign_raw_bytes(CHAIN, "fibre", &[0]).unwrap_err().0);
            if i < RAW_QUEUE_CAP {
                thread::sleep(Duration::from_millis(50));
            }
            t
        })
        .collect();
    let errors: Vec<String> = raw.into_iter().map(|t| t.join().unwrap()).collect();
    let _pv = voter.join().unwrap();
    let expired = errors.iter().filter(|e| e.contains("expired")).count();
    let busy = errors.iter().filter(|e| e.contains("busy")).count();
    assert_eq!((expired, busy), (RAW_QUEUE_CAP, 2), "{errors:?}");
    assert_eq!(counters.raw.load(Ordering::SeqCst), 0);
    assert_eq!(handle.disabled(), None);
}

/// A TCP signer with SecretConnection identity `transport` that signs
/// with the same consensus key as [`spawn_signer`]. With `hang_up`, it
/// closes the connection after the public-key exchange.
fn spawn_tcp_signer(addr: std::net::SocketAddr, transport: [u8; 32], hang_up: bool) {
    let key = FilePvKey::from_priv_key(crypto::ed25519::private_key_from_seed(&[7; 32])).unwrap();
    let mut signer = FilePv::new(key, None, None);
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            let stream = loop {
                match TcpStream::connect(addr).await {
                    Ok(s) => break s,
                    Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
                }
            };
            let Ok(mut conn) =
                SecretConnection::handshake(stream, &NodeKey::from_seed(&transport)).await
            else {
                return;
            };
            loop {
                let Ok((bytes, _)) = read_delimited(&mut conn.reader, 1 << 20).await else {
                    return;
                };
                let response = match wire::Message::decode(bytes.as_slice()).unwrap().sum {
                    Some(Sum::PubKeyRequest(_)) => Sum::PubKeyResponse(wire::PubKeyResponse {
                        pub_key: Some(signer.pub_key().unwrap().to_proto()),
                        error: None,
                    }),
                    Some(Sum::SignVoteRequest(req)) => {
                        let mut vote = req.vote.unwrap();
                        signer.sign_vote(&req.chain_id, &mut vote).unwrap();
                        Sum::SignedVoteResponse(wire::SignedVoteResponse {
                            vote: Some(vote),
                            error: None,
                        })
                    }
                    _ => Sum::PingResponse(wire::PingResponse {}),
                };
                let msg = wire::Message {
                    sum: Some(response),
                }
                .encode_length_delimited_to_vec();
                if conn.writer.write_all_bytes(&msg).await.is_err()
                    || conn.writer.flush_bytes().await.is_err()
                    || hang_up
                {
                    return;
                }
            }
        });
    });
}

fn free_tcp_address() -> std::net::SocketAddr {
    std::net::TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
}

/// Horcrux makes a new SecretConnection key on every start, and each HA
/// instance has its own. Without a configured allowlist, a reconnect is
/// accepted on the consensus key alone, as in Go.
#[test]
fn tcp_reconnect_accepts_a_new_transport_key_by_default() {
    let addr = free_tcp_address();
    spawn_tcp_signer(addr, [1; 32], true);
    let mut pv = RemotePv::listen(
        &format!("tcp://{addr}"),
        CHAIN,
        NodeKey::from_seed(&[9; 32]),
    )
    .unwrap();
    spawn_tcp_signer(addr, [2; 32], false);
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let mut vote = prevote(1);
        match pv.sign_vote(CHAIN, &mut vote) {
            Ok(()) => break,
            // Requests fail while the first signer is gone.
            Err(_) if std::time::Instant::now() < deadline => {
                thread::sleep(Duration::from_millis(20));
            }
            Err(e) => panic!("restarted signer was not accepted: {e}"),
        }
    }
}

/// With an allowlist, only the listed SecretConnection keys may connect.
#[tokio::test]
async fn tcp_allowlist_rejects_unlisted_transport_keys() {
    let addr = free_tcp_address();
    let listener = Listener::bind(&format!("tcp://{addr}")).await.unwrap();
    let node_key = NodeKey::from_seed(&[9; 32]);
    let listed = NodeKey::from_seed(&[1; 32]).public_key();
    spawn_tcp_signer(addr, [2; 32], false);
    let err = listener
        .connect(&node_key, CHAIN, &[listed])
        .await
        .err()
        .expect("unlisted signer rejected");
    assert!(err.0.contains("not in the allowed signer keys"), "{err}");
    spawn_tcp_signer(addr, [1; 32], false);
    listener.connect(&node_key, CHAIN, &[listed]).await.unwrap();
}

// ---------------------------------------------------------------------
// A scripted signer: each test decides how it answers each request.
// ---------------------------------------------------------------------

/// What a scripted signer does with one request.
enum Reply {
    /// Sends this response.
    Send(Sum),
    /// Sends these bytes as they are (the test supplies any length prefix).
    Bytes(Vec<u8>),
    /// Sends this response after a delay.
    Late(Duration, Sum),
    /// Closes the connection.
    HangUp,
}

struct Scripted {
    /// Connections made so far.
    connections: AtomicUsize,
    /// The signer connects only while `connections` is below this.
    allowed: AtomicUsize,
}

/// A signer on a Unix socket that answers request `Sum` on its n-th
/// connection (from 0) with `script(n, request)`. It dials again after a
/// disconnect and stops once the node's socket is gone.
fn spawn_scripted(
    socket: PathBuf,
    mut script: impl FnMut(usize, Sum) -> Reply + Send + 'static,
) -> Arc<Scripted> {
    let state = Arc::new(Scripted {
        connections: AtomicUsize::new(0),
        allowed: AtomicUsize::new(usize::MAX),
    });
    let s = Arc::clone(&state);
    thread::spawn(move || {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        rt.block_on(async move {
            loop {
                let connection = s.connections.load(Ordering::SeqCst);
                let stream = loop {
                    if connection > 0 && !socket.exists() {
                        return;
                    }
                    if connection < s.allowed.load(Ordering::SeqCst)
                        && let Ok(stream) = tokio::net::UnixStream::connect(&socket).await
                    {
                        break stream;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                };
                s.connections.fetch_add(1, Ordering::SeqCst);
                let (reader, mut writer) = stream.into_split();
                let mut reader = Plain(reader);
                while let Ok((bytes, _)) = read_delimited(&mut reader, 1 << 20).await {
                    let request = wire::Message::decode(bytes.as_slice()).unwrap();
                    let bytes = match script(connection, request.sum.unwrap()) {
                        Reply::Send(sum) => frame(sum),
                        Reply::Bytes(bytes) => bytes,
                        Reply::Late(delay, sum) => {
                            tokio::time::sleep(delay).await;
                            frame(sum)
                        }
                        Reply::HangUp => break,
                    };
                    if writer.write_all(&bytes).await.is_err() {
                        break;
                    }
                }
            }
        });
    });
    state
}

fn frame(sum: Sum) -> Vec<u8> {
    wire::Message { sum: Some(sum) }.encode_length_delimited_to_vec()
}

fn file_signer(seed: u8) -> FilePv {
    let key =
        FilePvKey::from_priv_key(crypto::ed25519::private_key_from_seed(&[seed; 32])).unwrap();
    FilePv::new(key, None, None)
}

fn remote_error(code: i32, description: &str) -> Option<wire::RemoteSignerError> {
    Some(wire::RemoteSignerError {
        code,
        description: description.to_owned(),
    })
}

/// The answer of an honest signer that signs with `signer` and reports its
/// refusals as remote signer errors.
fn honest(signer: &mut FilePv, request: Sum) -> Sum {
    match request {
        Sum::PubKeyRequest(_) => Sum::PubKeyResponse(wire::PubKeyResponse {
            pub_key: Some(signer.pub_key().unwrap().to_proto()),
            error: None,
        }),
        Sum::SignVoteRequest(req) => {
            let mut vote = req.vote.unwrap();
            Sum::SignedVoteResponse(match signer.sign_vote(&req.chain_id, &mut vote) {
                Ok(()) => wire::SignedVoteResponse {
                    vote: Some(vote),
                    error: None,
                },
                Err(e) => wire::SignedVoteResponse {
                    vote: None,
                    error: remote_error(1, &e.0),
                },
            })
        }
        Sum::SignProposalRequest(req) => {
            let mut proposal = req.proposal.unwrap();
            Sum::SignedProposalResponse(match signer.sign_proposal(&req.chain_id, &mut proposal) {
                Ok(()) => wire::SignedProposalResponse {
                    proposal: Some(proposal),
                    error: None,
                },
                Err(e) => wire::SignedProposalResponse {
                    proposal: None,
                    error: remote_error(1, &e.0),
                },
            })
        }
        Sum::SignRawBytesRequest(req) => Sum::SignedRawBytesResponse(
            match signer.sign_raw_bytes(&req.chain_id, &req.unique_id, &req.raw_bytes) {
                Ok(signature) => wire::SignedRawBytesResponse {
                    signature,
                    error: None,
                },
                Err(e) => wire::SignedRawBytesResponse {
                    signature: Vec::new(),
                    error: remote_error(1, &e.0),
                },
            },
        ),
        Sum::PingRequest(_) => Sum::PingResponse(wire::PingResponse {}),
        other => panic!("unexpected request {other:?}"),
    }
}

fn block_id(n: u8) -> types::BlockId {
    types::BlockId {
        hash: vec![n; 32],
        part_set_header: Some(types::PartSetHeader {
            total: 1,
            hash: vec![n; 32],
        }),
    }
}

fn precommit(height: i64, block: u8) -> types::Vote {
    types::Vote {
        r#type: ctypes::vote::PRECOMMIT_TYPE,
        block_id: Some(block_id(block)),
        ..prevote(height)
    }
}

fn proposal(height: i64, block: u8) -> types::Proposal {
    types::Proposal {
        r#type: ctypes::vote::PROPOSAL_TYPE,
        height,
        round: 0,
        pol_round: -1,
        block_id: Some(block_id(block)),
        timestamp: Some(protobuf_wkt::Timestamp {
            seconds: 1_700_000_000,
            nanos: 0,
        }),
        signature: vec![],
    }
}

fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    while !done() {
        assert!(std::time::Instant::now() < deadline, "timed out: {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

/// Proposals and consensus raw bytes go through the signer; the node checks
/// every signature against the key pinned at start, and the signer's own
/// double-sign refusal reaches the caller without changing the proposal.
#[test]
fn proposals_and_raw_bytes_are_signed_and_checked_against_the_pinned_key() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let mut signer = file_signer(7);
    let key = signer.key.pub_key();
    let requests = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&requests);
    let state = spawn_scripted(socket.clone(), move |_, request| {
        if !matches!(request, Sum::PingRequest(_)) {
            seen.fetch_add(1, Ordering::SeqCst);
        }
        Reply::Send(honest(&mut signer, request))
    });
    let mut pv = listen(&socket);
    assert_eq!(pv.pub_key().unwrap(), key);

    let mut first = proposal(5, 1);
    pv.sign_proposal(CHAIN, &mut first).unwrap();
    assert!(key.verify_signature(
        &proposal_sign_bytes(CHAIN, &first).unwrap(),
        &first.signature
    ));

    // The same proposal with a later timestamp: the signer returns its
    // stored signature and timestamp, and the node adopts both.
    let mut again = proposal(5, 1);
    again.timestamp.as_mut().unwrap().seconds += 30;
    pv.sign_proposal(CHAIN, &mut again).unwrap();
    assert_eq!(again, first);

    // A conflicting proposal: the signer's refusal is the error.
    let mut conflict = proposal(5, 2);
    let untouched = conflict.clone();
    assert_eq!(
        pv.sign_proposal(CHAIN, &mut conflict).unwrap_err().0,
        "remote signer error 1: error signing proposal: conflicting data"
    );
    assert_eq!(conflict, untouched);

    let signature = pv
        .sign_raw_bytes(CHAIN, "compact-block", b"payload")
        .unwrap();
    let sign_bytes = raw_bytes_message_sign_bytes(CHAIN, "compact-block", b"payload").unwrap();
    assert!(key.verify_signature(&sign_bytes, &signature));

    // A request for another chain never reaches the signer.
    let before = requests.load(Ordering::SeqCst);
    let mismatch = "remote signer chain ID mismatch: expected \"test-chain\", got \"other\"";
    let mut vote = prevote(6);
    assert_eq!(pv.sign_vote("other", &mut vote).unwrap_err().0, mismatch);
    assert!(vote.signature.is_empty());
    let mut other = proposal(6, 1);
    assert_eq!(
        pv.sign_proposal("other", &mut other).unwrap_err().0,
        mismatch
    );
    assert!(other.signature.is_empty());
    assert_eq!(
        pv.sign_raw_bytes("other", "id", b"x").unwrap_err().0,
        mismatch
    );
    assert_eq!(requests.load(Ordering::SeqCst), before);
    assert_eq!(state.connections.load(Ordering::SeqCst), 1);
}

/// Every wrong answer to a vote request is an error, and the caller's vote
/// stays exactly as it was: no signature, no changed timestamp.
#[test]
fn wrong_vote_responses_are_refused_and_leave_the_vote_unsigned() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let mut signer = file_signer(7);
    let mut other_key = file_signer(8);
    let mut votes = 0usize;
    let state = spawn_scripted(socket.clone(), move |_, request| {
        let Sum::SignVoteRequest(req) = &request else {
            return Reply::Send(honest(&mut signer, request));
        };
        votes += 1;
        let sign_with = |signer: &mut FilePv, mut vote: types::Vote| {
            signer.sign_vote(&req.chain_id, &mut vote).unwrap();
            vote
        };
        let asked = req.vote.clone().unwrap();
        let vote = match votes {
            1 => return Reply::Send(Sum::PingResponse(wire::PingResponse {})),
            2 => {
                return Reply::Send(Sum::SignedVoteResponse(wire::SignedVoteResponse {
                    vote: None,
                    error: remote_error(7, "boom"),
                }));
            }
            3 => None,
            4 => Some(types::Vote {
                timestamp: None,
                ..sign_with(&mut signer, asked)
            }),
            // Signed by a key that is not the pinned consensus key.
            5 => Some(sign_with(&mut other_key, asked)),
            // A valid signature of the pinned key, but for another block.
            6 => Some(sign_with(
                &mut signer,
                types::Vote {
                    block_id: Some(block_id(9)),
                    ..asked
                },
            )),
            // A valid signature, returned with a timestamp it does not cover.
            7 => {
                let mut vote = sign_with(&mut signer, asked);
                vote.timestamp.as_mut().unwrap().seconds += 1;
                Some(vote)
            }
            8 => Some(types::Vote {
                extension_signature: vec![1; 64],
                ..sign_with(&mut signer, asked)
            }),
            9 => Some(types::Vote {
                timestamp: Some(protobuf_wkt::Timestamp {
                    seconds: i64::MAX,
                    nanos: 0,
                }),
                ..sign_with(&mut signer, asked)
            }),
            _ => return Reply::Send(honest(&mut signer, request)),
        };
        Reply::Send(Sum::SignedVoteResponse(wire::SignedVoteResponse {
            vote,
            error: None,
        }))
    });
    let mut pv = listen(&socket);
    let cases = [
        "expected signed vote from remote signer",
        "remote signer error 7: boom",
        "expected vote from remote signer",
        "expected vote timestamp from remote signer",
        "invalid vote signature from remote signer",
        "invalid vote signature from remote signer",
        "invalid vote signature from remote signer",
        "invalid vote extension signature from remote signer",
        // Rejected by the decoder, so this answer also costs the connection.
        "remote signer sent an invalid response: failed to decode Protobuf message: ",
    ];
    let mut height = 0;
    for want in cases {
        height += 1;
        let mut vote = precommit(height, 1);
        vote.extension = b"extension".to_vec();
        let untouched = vote.clone();
        let error = pv.sign_vote(CHAIN, &mut vote).unwrap_err();
        assert!(error.0.starts_with(want), "{error} (want {want})");
        assert_eq!(vote, untouched, "{want}");
    }
    // Only the undecodable answer cost the connection. After the signer is
    // back, an honest answer still signs.
    let vote = loop {
        height += 1;
        let mut vote = precommit(height, 1);
        vote.extension = b"extension".to_vec();
        match pv.sign_vote(CHAIN, &mut vote) {
            Ok(()) => break vote,
            Err(e) => assert_eq!(e.0, "remote signer is disconnected"),
        }
        thread::sleep(Duration::from_millis(20));
    };
    let key = pv.pub_key().unwrap();
    assert!(key.verify_signature(&vote_sign_bytes(CHAIN, &vote).unwrap(), &vote.signature));
    assert!(key.verify_signature(
        &vote_extension_sign_bytes(CHAIN, &vote),
        &vote.extension_signature
    ));
    assert_eq!(state.connections.load(Ordering::SeqCst), 2);
}

/// The same for proposals.
#[test]
fn wrong_proposal_responses_are_refused_and_leave_the_proposal_unsigned() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let mut signer = file_signer(7);
    let mut other_key = file_signer(8);
    let mut proposals = 0usize;
    let state = spawn_scripted(socket.clone(), move |_, request| {
        let Sum::SignProposalRequest(req) = &request else {
            return Reply::Send(honest(&mut signer, request));
        };
        proposals += 1;
        let sign_with = |signer: &mut FilePv, mut proposal: types::Proposal| {
            signer.sign_proposal(&req.chain_id, &mut proposal).unwrap();
            proposal
        };
        let asked = req.proposal.clone().unwrap();
        let proposal = match proposals {
            1 => return Reply::Send(Sum::PingResponse(wire::PingResponse {})),
            2 => {
                return Reply::Send(Sum::SignedProposalResponse(wire::SignedProposalResponse {
                    proposal: None,
                    error: remote_error(7, "boom"),
                }));
            }
            3 => None,
            4 => Some(types::Proposal {
                timestamp: None,
                ..sign_with(&mut signer, asked)
            }),
            5 => Some(sign_with(&mut other_key, asked)),
            6 => Some(sign_with(
                &mut signer,
                types::Proposal {
                    block_id: Some(block_id(9)),
                    ..asked
                },
            )),
            7 => Some(types::Proposal {
                timestamp: Some(protobuf_wkt::Timestamp {
                    seconds: i64::MAX,
                    nanos: 0,
                }),
                ..sign_with(&mut signer, asked)
            }),
            _ => return Reply::Send(honest(&mut signer, request)),
        };
        Reply::Send(Sum::SignedProposalResponse(wire::SignedProposalResponse {
            proposal,
            error: None,
        }))
    });
    let mut pv = listen(&socket);
    let cases = [
        "expected signed proposal from remote signer",
        "remote signer error 7: boom",
        "expected proposal from remote signer",
        "expected proposal timestamp from remote signer",
        "invalid proposal signature from remote signer",
        "invalid proposal signature from remote signer",
        // Rejected by the decoder, so this answer also costs the connection.
        "remote signer sent an invalid response: failed to decode Protobuf message: ",
    ];
    let mut height = 0;
    for want in cases {
        height += 1;
        let mut p = proposal(height, 1);
        let untouched = p.clone();
        let error = pv.sign_proposal(CHAIN, &mut p).unwrap_err();
        assert!(error.0.starts_with(want), "{error} (want {want})");
        assert_eq!(p, untouched, "{want}");
    }
    let p = loop {
        height += 1;
        let mut p = proposal(height, 1);
        match pv.sign_proposal(CHAIN, &mut p) {
            Ok(()) => break p,
            Err(e) => assert_eq!(e.0, "remote signer is disconnected"),
        }
        thread::sleep(Duration::from_millis(20));
    };
    assert!(
        pv.pub_key()
            .unwrap()
            .verify_signature(&proposal_sign_bytes(CHAIN, &p).unwrap(), &p.signature)
    );
    assert_eq!(state.connections.load(Ordering::SeqCst), 2);
}

/// A raw-bytes answer that is wrong is refused. Only a signer that shows it
/// does not support `SignRawBytes` disables the Fibre raw path; a busy
/// signer or a bad signature does not. Votes and consensus raw bytes keep
/// working on the same connection either way.
#[test]
fn raw_bytes_refusals_disable_the_raw_path_only_when_unsupported() {
    for (unsupported, disables) in [
        (
            Sum::SignedRawBytesResponse(wire::SignedRawBytesResponse {
                signature: Vec::new(),
                error: remote_error(2, "Unknown request type"),
            }),
            "remote signer error 2: Unknown request type",
        ),
        (
            Sum::PingResponse(wire::PingResponse {}),
            "expected raw bytes signature from remote signer",
        ),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("pv.sock");
        let mut signer = file_signer(7);
        let raw_seen = Arc::new(AtomicUsize::new(0));
        let seen = Arc::clone(&raw_seen);
        let state = spawn_scripted(socket.clone(), move |_, request| {
            let Sum::SignRawBytesRequest(req) = &request else {
                return Reply::Send(honest(&mut signer, request));
            };
            seen.fetch_add(1, Ordering::SeqCst);
            Reply::Send(match req.unique_id.as_str() {
                "bad-signature" => Sum::SignedRawBytesResponse(wire::SignedRawBytesResponse {
                    signature: vec![1; 64],
                    error: None,
                }),
                "busy" => Sum::SignedRawBytesResponse(wire::SignedRawBytesResponse {
                    signature: Vec::new(),
                    error: remote_error(3, "try again later"),
                }),
                "unsupported" => unsupported.clone(),
                _ => honest(&mut signer, request),
            })
        });
        let mut pv = listen(&socket);
        let handle = pv.raw_bytes_signer();
        assert_eq!(
            format!("{handle:?}"),
            "RemoteRawBytesSigner { chain_id: \"test-chain\", .. }"
        );

        assert_eq!(
            handle
                .sign_raw_bytes(CHAIN, "bad-signature", b"x")
                .unwrap_err()
                .0,
            "invalid raw bytes signature from remote signer"
        );
        assert_eq!(
            handle.sign_raw_bytes(CHAIN, "busy", b"x").unwrap_err().0,
            "remote signer error 3: try again later"
        );
        assert_eq!(handle.disabled(), None);
        handle.sign_raw_bytes(CHAIN, "fibre", b"x").unwrap();

        // The consensus path gets the same refusal without disabling anything.
        assert_eq!(
            pv.sign_raw_bytes(CHAIN, "unsupported", b"x").unwrap_err().0,
            disables
        );
        assert_eq!(handle.disabled(), None);

        assert_eq!(
            handle
                .sign_raw_bytes(CHAIN, "unsupported", b"x")
                .unwrap_err()
                .0,
            disables
        );
        let reason = handle.disabled().expect("raw path disabled");
        assert!(reason.contains(disables), "{reason}");
        assert!(reason.contains("restart the node"), "{reason}");

        // Disabled for every clone, without another request to the signer.
        let sent = raw_seen.load(Ordering::SeqCst);
        for h in [handle.clone(), pv.raw_bytes_signer()] {
            assert_eq!(
                h.sign_raw_bytes(CHAIN, "fibre", b"x").unwrap_err().0,
                format!("remote signer raw-bytes signing is disabled: {reason}")
            );
        }
        assert_eq!(raw_seen.load(Ordering::SeqCst), sent);

        // Consensus is not affected.
        pv.sign_raw_bytes(CHAIN, "compact-block", b"x").unwrap();
        pv.sign_vote(CHAIN, &mut prevote(1)).unwrap();
        assert_eq!(state.connections.load(Ordering::SeqCst), 1);
    }
}

/// A signer that cannot give a usable consensus key fails the start at
/// once, with the cause, and the socket is removed.
#[test]
fn a_signer_without_a_usable_public_key_fails_the_start() {
    let pub_key_response =
        |pub_key, error| frame(Sum::PubKeyResponse(wire::PubKeyResponse { pub_key, error }));
    let mut oversized = Vec::new();
    prost::encoding::encode_varint(RESPONSE_BYTES_MAX as u64 + 1, &mut oversized);
    let short_key = ctypes::proto::crypto::PublicKey {
        sum: Some(ctypes::proto::crypto::public_key::Sum::Ed25519(vec![1; 31])),
    };
    for (answer, want) in [
        (
            Some(pub_key_response(None, remote_error(5, "no key"))),
            "remote signer error 5: no key",
        ),
        (
            Some(frame(Sum::PingResponse(wire::PingResponse {}))),
            "expected public key response from remote signer",
        ),
        (
            Some(pub_key_response(None, None)),
            "expected public key from remote signer",
        ),
        (
            Some(pub_key_response(Some(short_key), None)),
            "invalid size for PubKeyEd25519. Got 31, expected 32",
        ),
        (
            Some(vec![0]),
            "remote signer sent an invalid response: empty signer response",
        ),
        (
            Some(oversized),
            "remote signer sent an invalid response: message exceeds max size (10241 > 10240)",
        ),
        (
            Some(vec![2, 0xff, 0xff]),
            "remote signer sent an invalid response: ",
        ),
        (None, "remote signer connection: "),
    ] {
        let dir = tempfile::tempdir().unwrap();
        let socket = dir.path().join("pv.sock");
        let reply = answer.clone();
        spawn_scripted(socket.clone(), move |_, _| {
            reply.clone().map_or(Reply::HangUp, Reply::Bytes)
        });
        let started = std::time::Instant::now();
        let error = RemotePv::listen(
            &format!("unix://{}", socket.display()),
            CHAIN,
            NodeKey::from_seed(&[1; 32]),
        )
        .err()
        .expect("start fails");
        assert!(error.0.starts_with(want), "{error} (want {want})");
        assert!(started.elapsed() < STARTUP_TIMEOUT, "{want}");
        assert!(!socket.exists(), "{want}");
    }
}

/// An address the node cannot listen on fails the start.
#[test]
fn an_unusable_listen_address_fails_the_start() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing").join("pv.sock");
    for (address, want) in [
        (
            "http://127.0.0.1:26659".to_owned(),
            "remote signer connection: expected tcp:// or unix:// signer address",
        ),
        (
            format!("unix://{}", missing.display()),
            "remote signer connection: ",
        ),
        (
            "tcp://256.0.0.1:26659".to_owned(),
            "remote signer connection: ",
        ),
    ] {
        let error = RemotePv::listen(&address, CHAIN, NodeKey::from_seed(&[1; 32]))
            .err()
            .expect("start fails");
        assert!(error.0.starts_with(want), "{error}");
    }
    assert!(!missing.exists());
}

/// Without a signer the start gives up after the startup timeout instead of
/// blocking the node forever.
#[test]
fn start_times_out_when_no_signer_connects() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let started = std::time::Instant::now();
    let error = RemotePv::listen(
        &format!("unix://{}", socket.display()),
        CHAIN,
        NodeKey::from_seed(&[1; 32]),
    )
    .err()
    .expect("start fails");
    assert_eq!(error.0, "timed out waiting for remote validator signer");
    assert!(started.elapsed() >= STARTUP_TIMEOUT);
    assert!(started.elapsed() < STARTUP_TIMEOUT * 2);
    assert!(!socket.exists());
}

/// The consensus key is pinned at start. After a disconnect, a signer that
/// serves another key is turned away: requests fail as "disconnected"
/// until a signer with the pinned key is back. Nothing is ever signed by
/// the other key.
#[test]
fn a_reconnecting_signer_with_another_consensus_key_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let mut pinned = file_signer(7);
    let mut intruder = file_signer(8);
    let key = pinned.key.pub_key();
    let intruder_requests = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&intruder_requests);
    let state = spawn_scripted(
        socket.clone(),
        move |connection, request| match connection {
            // The pinned signer; it drops the connection on the first vote.
            0 if matches!(request, Sum::SignVoteRequest(_)) => Reply::HangUp,
            // A signer with another consensus key.
            1 => {
                seen.fetch_add(1, Ordering::SeqCst);
                Reply::Send(honest(&mut intruder, request))
            }
            _ => Reply::Send(honest(&mut pinned, request)),
        },
    );
    // The pinned signer comes back only when the test allows a third connection.
    state.allowed.store(2, Ordering::SeqCst);
    let mut pv = listen(&socket);
    let handle = pv.raw_bytes_signer();
    assert_eq!(pv.pub_key().unwrap(), key);

    let mut vote = prevote(1);
    let error = pv.sign_vote(CHAIN, &mut vote).unwrap_err();
    assert!(error.0.starts_with("remote signer connection: "), "{error}");
    assert!(vote.signature.is_empty());

    // The intruder connects and answers the public-key request.
    wait_until("intruder asked for its key", || {
        intruder_requests.load(Ordering::SeqCst) >= 1
    });
    thread::sleep(Duration::from_millis(50));
    for height in 2..5 {
        let mut vote = prevote(height);
        assert_eq!(
            pv.sign_vote(CHAIN, &mut vote).unwrap_err().0,
            "remote signer is disconnected"
        );
        assert!(vote.signature.is_empty());
    }
    let mut p = proposal(2, 1);
    assert_eq!(
        pv.sign_proposal(CHAIN, &mut p).unwrap_err().0,
        "remote signer is disconnected"
    );
    assert!(p.signature.is_empty());
    // A raw request that fails while disconnected does not disable the raw path.
    assert_eq!(
        handle.sign_raw_bytes(CHAIN, "fibre", b"x").unwrap_err().0,
        "remote signer is disconnected"
    );
    assert_eq!(handle.disabled(), None);
    // The intruder was asked for its key only, never for a signature.
    assert_eq!(intruder_requests.load(Ordering::SeqCst), 1);

    state.allowed.store(usize::MAX, Ordering::SeqCst);
    let mut height = 10;
    let vote = loop {
        let mut vote = prevote(height);
        match pv.sign_vote(CHAIN, &mut vote) {
            Ok(()) => break vote,
            Err(e) => assert_eq!(e.0, "remote signer is disconnected"),
        }
        height += 1;
        thread::sleep(Duration::from_millis(20));
    };
    assert!(key.verify_signature(&vote_sign_bytes(CHAIN, &vote).unwrap(), &vote.signature));
    handle.sign_raw_bytes(CHAIN, "fibre", b"x").unwrap();
    assert_eq!(pv.pub_key().unwrap(), key);
    assert_eq!(state.connections.load(Ordering::SeqCst), 3);
}

/// A vote request that times out fails and costs the connection, so the
/// late answer cannot be taken for the answer to the next request.
#[test]
fn a_timed_out_vote_fails_and_its_late_answer_is_never_used() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let mut signer = file_signer(7);
    let key = signer.key.pub_key();
    let state = spawn_scripted(socket.clone(), move |connection, request| {
        let late = connection == 0 && matches!(request, Sum::SignVoteRequest(_));
        let answer = honest(&mut signer, request);
        if late {
            Reply::Late(IO_TIMEOUT + Duration::from_secs(3), answer)
        } else {
            Reply::Send(answer)
        }
    });
    let mut pv = listen(&socket);
    let started = std::time::Instant::now();
    let mut slow = prevote(1);
    let untouched = slow.clone();
    assert_eq!(
        pv.sign_vote(CHAIN, &mut slow).unwrap_err().0,
        "remote signer request timed out"
    );
    assert!(started.elapsed() >= IO_TIMEOUT);
    // The late answer was not waited for.
    assert!(started.elapsed() < IO_TIMEOUT + Duration::from_secs(2));
    assert_eq!(slow, untouched);

    let mut height = 2;
    let vote = loop {
        let mut vote = prevote(height);
        match pv.sign_vote(CHAIN, &mut vote) {
            Ok(()) => break vote,
            Err(e) => assert_eq!(e.0, "remote signer is disconnected"),
        }
        height += 1;
        thread::sleep(Duration::from_millis(20));
    };
    assert_eq!(vote.height, height);
    assert!(key.verify_signature(&vote_sign_bytes(CHAIN, &vote).unwrap(), &vote.signature));
    assert_eq!(state.connections.load(Ordering::SeqCst), 2);
}

/// The node pings an idle signer. An honest signer keeps its connection; a
/// signer that answers a ping with another message is disconnected.
#[test]
fn a_wrong_ping_answer_costs_the_connection() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let mut signer = file_signer(7);
    let pings = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&pings);
    let state = spawn_scripted(socket.clone(), move |connection, request| {
        if matches!(request, Sum::PingRequest(_)) {
            let ping = seen.fetch_add(1, Ordering::SeqCst);
            // The first connection answers its second ping wrongly.
            if connection == 0 && ping == 1 {
                return Reply::Send(honest(
                    &mut signer,
                    Sum::PubKeyRequest(wire::PubKeyRequest::default()),
                ));
            }
        }
        Reply::Send(honest(&mut signer, request))
    });
    let mut pv = listen(&socket);
    wait_until("first ping", || pings.load(Ordering::SeqCst) >= 1);
    // An honest ping answer keeps the connection.
    pv.sign_vote(CHAIN, &mut prevote(1)).unwrap();
    assert_eq!(state.connections.load(Ordering::SeqCst), 1);
    wait_until("reconnect after the wrong ping answer", || {
        state.connections.load(Ordering::SeqCst) == 2
    });
    assert_eq!(pings.load(Ordering::SeqCst), 2);
    wait_until("vote after reconnect", || {
        pv.sign_vote(CHAIN, &mut prevote(2)).is_ok()
    });
    assert_eq!(state.connections.load(Ordering::SeqCst), 2);
}

/// A raw request that is still queued when the raw path is disabled gets
/// the "disabled" error, is not written to the signer, and frees its queue
/// slot.
#[tokio::test]
async fn a_queued_raw_request_is_not_sent_once_the_raw_path_is_disabled() {
    use tokio::io::AsyncReadExt as _;
    let (node, mut signer) = tokio::net::UnixStream::pair().unwrap();
    let (reader, writer) = node.into_split();
    let mut session = Session::Unix(reader, writer);
    let (consensus_tx, consensus) = async_mpsc::channel(QUEUED_REQUESTS_MAX);
    let (raw_tx, raw) = async_mpsc::channel(RAW_QUEUE_CAP);
    let mut queues = Queues { consensus, raw };

    let path = Arc::new(RawPath::default());
    let slot = RawSlot::acquire(&path).unwrap();
    assert_eq!(path.pending.load(Ordering::SeqCst), 1);
    path.disable("test");
    // A second cause does not replace the first.
    path.disable("later cause");
    let (reply, result) = mpsc::sync_channel(1);
    raw_tx
        .try_send(Request {
            message: Sum::SignRawBytesRequest(wire::SignRawBytesRequest {
                chain_id: CHAIN.to_owned(),
                unique_id: "fibre".to_owned(),
                raw_bytes: vec![1],
            }),
            reply,
            deadline: Some(std::time::Instant::now() + RAW_DEADLINE),
            slot: Some(slot),
        })
        .unwrap_or_else(|_| panic!("send"));
    // `serve` runs in this task, as under the signer thread's `block_on`.
    // A spawned `serve` future must be `Send`, which rustc
    // nightly-2026-12-18 cannot prove here (higher-ranked lifetime error).
    let serving = async move {
        let served = serve(&mut session, &mut queues, &mut Held::new()).await;
        drop(session);
        served
    };
    let checks = async move {
        let error = tokio::task::spawn_blocking(move || result.recv().unwrap().unwrap_err())
            .await
            .unwrap();
        assert!(
            error
                .0
                .starts_with("remote signer raw-bytes signing is disabled: test. "),
            "{error}"
        );
        wait_for_zero(&path.pending).await;
        // `serve` ends cleanly when the consensus queue closes.
        drop(consensus_tx);
    };
    let (served, ()) = tokio::join!(serving, checks);
    served.unwrap();
    let mut sent = Vec::new();
    signer.read_to_end(&mut sent).await.unwrap();
    assert_eq!(sent, Vec::<u8>::new());
}

async fn wait_for_zero(counter: &AtomicUsize) {
    tokio::time::timeout(Duration::from_secs(5), async {
        while counter.load(Ordering::SeqCst) != 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("queue slot released");
}

/// TCP listen addresses: `:port` listens on every interface like Go, and
/// an address without a scheme is TCP.
#[tokio::test]
async fn tcp_listen_addresses_follow_the_go_forms() {
    let local = |listener: &Listener| match listener {
        Listener::Tcp(listener) => listener.local_addr().unwrap(),
        Listener::Unix(..) => panic!("expected a TCP listener"),
    };
    let any = Listener::bind("tcp://:0").await.unwrap();
    assert!(local(&any).ip().is_unspecified());
    let bare = Listener::bind("127.0.0.1:0").await.unwrap();
    assert!(local(&bare).ip().is_loopback());
    for address in ["udp://127.0.0.1:0", "unixx:///tmp/pv.sock", "://x"] {
        let error = Listener::bind(address).await.err().expect("refused");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput, "{address}");
    }
}

/// A TCP peer that fails or stalls the SecretConnection handshake is
/// dropped with an error, and the listener then accepts a real signer.
#[tokio::test]
async fn a_failed_or_stalled_tcp_handshake_does_not_block_the_listener() {
    let addr = free_tcp_address();
    let listener = Listener::bind(&format!("tcp://{addr}")).await.unwrap();
    let node_key = NodeKey::from_seed(&[9; 32]);

    // Garbage instead of a handshake, then EOF.
    let mut garbage = TcpStream::connect(addr).await.unwrap();
    garbage.write_all(&[0xff; 64]).await.unwrap();
    garbage.shutdown().await.unwrap();
    let error = listener
        .connect(&node_key, CHAIN, &[])
        .await
        .err()
        .expect("garbage refused");
    assert!(
        error
            .0
            .starts_with("remote signer SecretConnection handshake: "),
        "{error}"
    );

    // A peer that connects and then says nothing.
    let silent = TcpStream::connect(addr).await.unwrap();
    let started = std::time::Instant::now();
    let error = listener
        .connect(&node_key, CHAIN, &[])
        .await
        .err()
        .expect("silent peer refused");
    assert_eq!(
        error.0,
        "remote signer SecretConnection handshake timed out"
    );
    assert!(started.elapsed() >= IO_TIMEOUT);
    assert!(started.elapsed() < IO_TIMEOUT * 2);
    drop(silent);

    spawn_tcp_signer(addr, [1; 32], false);
    let (_, key) = listener.connect(&node_key, CHAIN, &[]).await.unwrap();
    assert_eq!(key, file_signer(7).key.pub_key());
}

/// A signer that restarts while a vote is on the wire (it hangs up and
/// dials again a second later): with Go's retries the same `sign_vote`
/// call waits for it and gets the signature, so the node does not miss
/// the vote. Without them a single-validator chain stops for good.
#[test]
fn a_vote_waits_for_a_restarting_signer() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let mut signer = file_signer(7);
    let key = signer.key.pub_key();
    let state = spawn_scripted(socket.clone(), move |connection, request| {
        if connection == 0 && matches!(request, Sum::SignVoteRequest(_)) {
            Reply::HangUp
        } else {
            Reply::Send(honest(&mut signer, request))
        }
    });
    let mut pv = listen_retrying(&socket, GO_RETRY);
    // The signer is back only after a second.
    state.allowed.store(1, Ordering::SeqCst);
    let back = Arc::clone(&state);
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(1));
        back.allowed.store(usize::MAX, Ordering::SeqCst);
    });
    let started = std::time::Instant::now();
    let mut vote = prevote(1);
    pv.sign_vote(CHAIN, &mut vote).unwrap();
    assert!(started.elapsed() >= Duration::from_secs(1));
    assert!(key.verify_signature(&vote_sign_bytes(CHAIN, &vote).unwrap(), &vote.signature));
    let mut p = proposal(2, 1);
    pv.sign_proposal(CHAIN, &mut p).unwrap();
    assert_eq!(state.connections.load(Ordering::SeqCst), 2);
}

/// A signer that stays away fails the request once the tries are used up,
/// each try having waited for it to come back.
#[test]
fn a_signer_that_stays_away_fails_the_request_after_the_retries() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let mut signer = file_signer(7);
    let state = spawn_scripted(socket.clone(), move |connection, request| {
        if connection == 0 && matches!(request, Sum::SignVoteRequest(_)) {
            Reply::HangUp
        } else {
            Reply::Send(honest(&mut signer, request))
        }
    });
    let retry = Retry {
        attempts: 3,
        pause: Duration::from_millis(50),
        reconnect_wait: Duration::from_millis(200),
    };
    let mut pv = listen_retrying(&socket, retry);
    state.allowed.store(1, Ordering::SeqCst);
    let started = std::time::Instant::now();
    let mut vote = prevote(1);
    let error = pv.sign_vote(CHAIN, &mut vote).unwrap_err();
    // Try 1 loses the connection; tries 2 and 3 each wait 200 ms for it.
    assert_eq!(error.0, "remote signer is disconnected");
    assert!(
        started.elapsed() >= Duration::from_millis(500),
        "{:?}",
        started.elapsed()
    );
    assert!(
        started.elapsed() < Duration::from_secs(3),
        "{:?}",
        started.elapsed()
    );
    assert!(vote.signature.is_empty());
    assert_eq!(state.connections.load(Ordering::SeqCst), 1);
}

/// What the signer reports (a double-sign refusal, say) is its answer:
/// it is not retried. Raw-bytes requests of the Fibre handle do not wait
/// for a disconnected signer, so they cannot hold up consensus.
#[test]
fn signer_errors_and_raw_handle_requests_are_not_retried() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let votes = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&votes);
    let mut signer = file_signer(7);
    let state = spawn_scripted(socket.clone(), move |connection, request| match request {
        Sum::SignVoteRequest(_) if connection == 0 => {
            seen.fetch_add(1, Ordering::SeqCst);
            Reply::Send(Sum::SignedVoteResponse(wire::SignedVoteResponse {
                vote: None,
                error: remote_error(2, "double sign"),
            }))
        }
        Sum::SignProposalRequest(_) => Reply::HangUp,
        request => Reply::Send(honest(&mut signer, request)),
    });
    let mut pv = listen_retrying(&socket, GO_RETRY);
    let handle = pv.raw_bytes_signer();
    let started = std::time::Instant::now();
    let mut vote = prevote(1);
    assert_eq!(
        pv.sign_vote(CHAIN, &mut vote).unwrap_err().0,
        "remote signer error 2: double sign"
    );
    assert_eq!(votes.load(Ordering::SeqCst), 1);
    assert!(started.elapsed() < Duration::from_secs(1));

    // The proposal costs the connection; the signer stays away.
    state.allowed.store(1, Ordering::SeqCst);
    let p = std::thread::spawn(move || pv.sign_proposal(CHAIN, &mut proposal(1, 1)).map(|()| pv));
    wait_until("the signer hung up", || {
        handle
            .sign_raw_bytes(CHAIN, "fibre", b"x")
            .is_err_and(|e| e.0 == "remote signer is disconnected")
    });
    let started = std::time::Instant::now();
    assert_eq!(
        handle.sign_raw_bytes(CHAIN, "fibre", b"x").unwrap_err().0,
        "remote signer is disconnected"
    );
    assert!(started.elapsed() < Duration::from_millis(500));
    assert_eq!(handle.disabled(), None);
    // Let the proposal through so the test ends quickly.
    state.allowed.store(usize::MAX, Ordering::SeqCst);
    drop(p);
}

/// The node's own compact-block signature (`SignRawBytes` through
/// [`PrivValidator`]) also waits for a restarting signer, as Go's
/// `RetrySignerClient.SignRawBytes` does.
#[test]
fn a_compact_block_signature_waits_for_a_restarting_signer() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let mut signer = file_signer(7);
    let key = signer.key.pub_key();
    let state = spawn_scripted(socket.clone(), move |connection, request| {
        if connection == 0 && matches!(request, Sum::SignRawBytesRequest(_)) {
            Reply::HangUp
        } else {
            Reply::Send(honest(&mut signer, request))
        }
    });
    let pv = listen_retrying(&socket, GO_RETRY);
    let signature = pv.sign_raw_bytes(CHAIN, "compactBlock", b"block").unwrap();
    let bytes = raw_bytes_message_sign_bytes(CHAIN, "compactBlock", b"block").unwrap();
    assert!(key.verify_signature(&bytes, &signature));
    assert_eq!(state.connections.load(Ordering::SeqCst), 2);
}

/// A malformed answer is the signer's fault, not a lost connection: it is
/// not retried (cosmos/kms answers `SignRawBytes` with an empty message;
/// 50 tries would cost 50 reconnects for every proposal).
#[test]
fn a_malformed_answer_is_not_retried() {
    let dir = tempfile::tempdir().unwrap();
    let socket = dir.path().join("pv.sock");
    let raw = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&raw);
    let mut signer = file_signer(7);
    spawn_scripted(socket.clone(), move |_, request| match request {
        Sum::SignRawBytesRequest(_) => {
            seen.fetch_add(1, Ordering::SeqCst);
            Reply::Bytes(vec![0])
        }
        request => Reply::Send(honest(&mut signer, request)),
    });
    let pv = listen_retrying(&socket, GO_RETRY);
    assert_eq!(
        pv.sign_raw_bytes(CHAIN, "compactBlock", b"block")
            .unwrap_err()
            .0,
        "remote signer sent an invalid response: empty signer response"
    );
    assert_eq!(raw.load(Ordering::SeqCst), 1);
}

/// The request queue to the connection worker is bounded (docs/style.md,
/// "Bound every loop and queue"): a request that finds it full fails at
/// once with a queue-full error, and does not wait or grow the queue.
#[test]
fn a_request_to_a_full_queue_fails_at_once() {
    let (requests, _incoming) = async_mpsc::channel(1);
    let filler = Request {
        message: Sum::PingRequest(wire::PingRequest {}),
        reply: mpsc::sync_channel(1).0,
        deadline: None,
        slot: None,
    };
    requests
        .try_send(filler)
        .unwrap_or_else(|_| panic!("the first request fits"));

    let message = Sum::PingRequest(wire::PingRequest {});
    let error = send_request(CHAIN, &requests, CHAIN, message, None).unwrap_err();

    assert_eq!(error.0, QUEUE_FULL);
}

/// The consensus queue holds at least one request per signing caller, so
/// a full queue means a caller is stuck, never ordinary load.
#[test]
fn queue_limits_fit_their_callers() {
    const _: () = assert!(QUEUED_REQUESTS_MAX >= RAW_QUEUE_CAP);
    const _: () = assert!(QUEUED_REQUESTS_MAX > 0);
}
