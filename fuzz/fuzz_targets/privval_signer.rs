//! The node side of the remote signer protocol (`RemotePv`) with a hostile
//! signer. The signer dials the node on a Unix socket, gives its consensus
//! public key, then answers the node's sign requests as the input says:
//! honestly, with a changed timestamp, a bad signature, a signature by
//! another key or for another message, an error, another response type,
//! missing fields, a frame of fuzz bytes, two responses to one request,
//! garbage and a closed connection, or a reconnect with another key.
//!
//! Input: `[startup, (operation, behaviour, a, b)...]`.
//!
//! Checked beyond "does not panic" (and does not hang):
//! - the pinned consensus key never changes;
//! - a vote, proposal or raw-bytes request that returns `Ok` carries a
//!   signature of the pinned key over the content the node asked for, and
//!   only the timestamp and the signatures of the message changed;
//! - a request for another chain fails and never reaches the signer;
//! - an honest answer on a connection with no earlier fault succeeds;
//! - once the raw-bytes handle is disabled, it stays disabled and sends
//!   nothing to the signer.
#![no_main]

use std::io::{Read as _, Write as _};
use std::os::unix::net::UnixStream;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use ctypes::PubKey;
use ctypes::canonical::{
    proposal_sign_bytes, raw_bytes_message_sign_bytes, vote_extension_sign_bytes, vote_sign_bytes,
};
use ctypes::proto::privval::{self as wire, message::Sum};
use ctypes::proto::types;
use libfuzzer_sys::fuzz_target;
use privval::{FilePvKey, PrivValidator as _, RemotePv};
use prost::Message as _;

const CHAIN: &str = "fuzz-signer";
const MAX_OPS: usize = 12;
const START: i64 = 1_800_000_000;

type Priv = crypto::ed25519::PrivateKeyBytes;

/// What the signer does with the next sign request.
#[derive(Clone, Default)]
struct Plan {
    behaviour: u8,
    a: u8,
    b: u8,
    garbage: Vec<u8>,
}

struct Shared {
    plan: Mutex<Plan>,
    startup: u8,
    /// Set by the node side before it drops the client.
    done: AtomicBool,
    /// Sign requests the signer received.
    seen: AtomicUsize,
    /// The signer answered a reconnect with the other key once already.
    lied: AtomicBool,
}

fn keys() -> (Priv, PubKey, Priv, PubKey) {
    let honest = crypto::ed25519::private_key_from_seed(&[7; 32]);
    let other = crypto::ed25519::private_key_from_seed(&[8; 32]);
    let pk = |k: &Priv| FilePvKey::from_priv_key(*k).expect("ed25519 key").pub_key();
    (honest, pk(&honest), other, pk(&other))
}

fn sign(key: &Priv, bytes: &[u8]) -> Vec<u8> {
    crypto::ed25519::sign(key, bytes)
        .expect("ed25519 signature")
        .to_vec()
}

fn frame(sum: Sum) -> Vec<u8> {
    wire::Message { sum: Some(sum) }.encode_length_delimited_to_vec()
}

fn delimited(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    prost::encoding::encode_varint(body.len() as u64, &mut out);
    out.extend_from_slice(body);
    out
}

fn read_frame(stream: &mut UnixStream) -> Option<wire::Message> {
    let mut len = 0u64;
    for shift in (0..64).step_by(7) {
        let mut byte = [0u8];
        stream.read_exact(&mut byte).ok()?;
        len |= u64::from(byte[0] & 0x7f) << shift;
        if byte[0] & 0x80 == 0 {
            break;
        }
    }
    let mut body = vec![0u8; usize::try_from(len).ok().filter(|l| *l <= 1 << 20)?];
    stream.read_exact(&mut body).ok()?;
    wire::Message::decode(body.as_slice()).ok()
}

fn remote_error(text: &str) -> Option<wire::RemoteSignerError> {
    Some(wire::RemoteSignerError {
        code: 1,
        description: text.into(),
    })
}

/// What the signer sends, and whether it then closes the connection.
enum Answer {
    Frames(Vec<u8>),
    Close(Vec<u8>),
}

fn answer(request: Sum, plan: &Plan) -> Answer {
    let (honest, _, other, _) = keys();
    let b = plan.behaviour % 16;
    let key = if b == 5 { &other } else { &honest };
    let flip = |sig: &mut Vec<u8>| {
        if b == 4 && !sig.is_empty() {
            let at = usize::from(plan.a) % sig.len();
            sig[at] ^= 1 << (plan.b % 8);
        }
    };
    let new_time = |t: &mut Option<protobuf_wkt::Timestamp>| match b {
        3 => {
            *t = Some(protobuf_wkt::Timestamp {
                seconds: START + i64::from(plan.a),
                nanos: i32::from(plan.b),
            });
        }
        14 => {
            *t = Some(protobuf_wkt::Timestamp {
                seconds: i64::from(plan.a) << 56,
                nanos: i32::from(plan.b) << 24,
            });
        }
        _ => {}
    };
    let response = match request {
        Sum::SignVoteRequest(req) => {
            let mut vote = req.vote.unwrap_or_default();
            new_time(&mut vote.timestamp);
            let mut signed = vote.clone();
            if b == 6 {
                signed.height += 1;
            }
            vote.signature = vote_sign_bytes(&req.chain_id, &signed)
                .map(|bytes| sign(key, &bytes))
                .unwrap_or_default();
            flip(&mut vote.signature);
            if b == 15 {
                vote.extension_signature = if plan.a & 1 == 0 {
                    plan.garbage.clone()
                } else {
                    sign(key, &vote_extension_sign_bytes(&req.chain_id, &vote))
                };
            }
            if b == 9 && plan.a & 1 == 0 {
                vote.timestamp = None;
            }
            Sum::SignedVoteResponse(wire::SignedVoteResponse {
                vote: (b != 9 || plan.a & 1 == 0).then_some(vote),
                error: (b == 7).then(|| remote_error("refused")).flatten(),
            })
        }
        Sum::SignProposalRequest(req) => {
            let mut proposal = req.proposal.unwrap_or_default();
            new_time(&mut proposal.timestamp);
            let mut signed = proposal.clone();
            if b == 6 {
                signed.round += 1;
            }
            proposal.signature = proposal_sign_bytes(&req.chain_id, &signed)
                .map(|bytes| sign(key, &bytes))
                .unwrap_or_default();
            flip(&mut proposal.signature);
            if b == 9 && plan.a & 1 == 0 {
                proposal.timestamp = None;
            }
            Sum::SignedProposalResponse(wire::SignedProposalResponse {
                proposal: (b != 9 || plan.a & 1 == 0).then_some(proposal),
                error: (b == 7).then(|| remote_error("refused")).flatten(),
            })
        }
        Sum::SignRawBytesRequest(req) => {
            let unique = if b == 6 { "other" } else { &req.unique_id };
            let mut signature = raw_bytes_message_sign_bytes(&req.chain_id, unique, &req.raw_bytes)
                .map(|bytes| sign(key, &bytes))
                .unwrap_or_default();
            flip(&mut signature);
            if b == 9 {
                signature.clear();
            }
            let text = if plan.a & 1 == 0 {
                "refused"
            } else {
                "SignRawBytes is not supported"
            };
            Sum::SignedRawBytesResponse(wire::SignedRawBytesResponse {
                signature,
                error: (b == 7).then(|| remote_error(text)).flatten(),
            })
        }
        _ => Sum::PingResponse(wire::PingResponse {}),
    };
    match b {
        8 => Answer::Frames(frame(if plan.a & 1 == 0 {
            Sum::PingResponse(wire::PingResponse {})
        } else {
            Sum::SignedRawBytesResponse(wire::SignedRawBytesResponse::default())
        })),
        10 => Answer::Frames(delimited(&plan.garbage)),
        11 => {
            let one = frame(response);
            Answer::Frames([one.clone(), one].concat())
        }
        12 => Answer::Close(plan.garbage.clone()),
        13 => Answer::Close(Vec::new()),
        _ => Answer::Frames(frame(response)),
    }
}

fn pub_key_answer(shared: &Shared, first: bool, garbage: &[u8]) -> Answer {
    let (_, honest, _, other) = keys();
    let key = |k: &PubKey| {
        Answer::Frames(frame(Sum::PubKeyResponse(wire::PubKeyResponse {
            pub_key: Some(k.to_proto()),
            error: None,
        })))
    };
    if !first {
        // A reconnect: the plan of the request that closed the connection
        // may ask for the other key, once.
        let plan = shared.plan.lock().expect("plan").clone();
        if plan.behaviour % 16 == 13 && plan.a & 3 == 3 && !shared.lied.swap(true, Ordering::SeqCst)
        {
            return key(&other);
        }
        return key(&honest);
    }
    match shared.startup % 16 {
        9 => key(&other),
        10 => Answer::Frames(frame(Sum::PubKeyResponse(wire::PubKeyResponse {
            pub_key: None,
            error: remote_error("no key"),
        }))),
        11 => Answer::Frames(frame(Sum::PubKeyResponse(wire::PubKeyResponse::default()))),
        12 => Answer::Frames(frame(Sum::PingResponse(wire::PingResponse {}))),
        13 => Answer::Frames(delimited(garbage)),
        14 => Answer::Close(garbage.to_vec()),
        15 => {
            // A key of the wrong length.
            let mut proto = honest.to_proto();
            if let Some(ctypes::proto::crypto::public_key::Sum::Ed25519(bytes)) = &mut proto.sum {
                bytes.truncate(garbage.len() % 32);
            }
            Answer::Frames(frame(Sum::PubKeyResponse(wire::PubKeyResponse {
                pub_key: Some(proto),
                error: None,
            })))
        }
        _ => key(&honest),
    }
}

fn signer(path: PathBuf, shared: Arc<Shared>, startup_garbage: Vec<u8>) {
    let mut first = true;
    loop {
        let mut stream = loop {
            if shared.done.load(Ordering::SeqCst) {
                return;
            }
            match UnixStream::connect(&path) {
                Ok(s) => break s,
                Err(_) => std::thread::sleep(Duration::from_micros(50)),
            }
        };
        while let Some(message) = read_frame(&mut stream) {
            let reply = match message.sum {
                Some(Sum::PubKeyRequest(_)) => {
                    let reply = pub_key_answer(&shared, first, &startup_garbage);
                    first = false;
                    reply
                }
                Some(Sum::PingRequest(_)) | None => {
                    Answer::Frames(frame(Sum::PingResponse(wire::PingResponse {})))
                }
                Some(request) => {
                    shared.seen.fetch_add(1, Ordering::SeqCst);
                    let plan = shared.plan.lock().expect("plan").clone();
                    answer(request, &plan)
                }
            };
            match reply {
                Answer::Frames(bytes) => {
                    if stream.write_all(&bytes).is_err() {
                        break;
                    }
                }
                Answer::Close(bytes) => {
                    let _ = stream.write_all(&bytes);
                    break;
                }
            }
        }
    }
}

fn vote(kind: i32, a: u8, b: u8) -> types::Vote {
    types::Vote {
        r#type: kind,
        height: 1 + i64::from(a >> 2),
        round: i32::from(a & 3),
        block_id: (b & 1 == 1).then(|| block_id(b)),
        timestamp: Some(protobuf_wkt::Timestamp {
            seconds: START,
            nanos: 0,
        }),
        validator_address: vec![0x11; 20],
        validator_index: 0,
        extension: if b & 2 == 2 { vec![b] } else { Vec::new() },
        ..types::Vote::default()
    }
}

fn block_id(b: u8) -> types::BlockId {
    types::BlockId {
        hash: vec![b; 32],
        part_set_header: Some(types::PartSetHeader {
            total: 1,
            hash: vec![b ^ 0xff; 32],
        }),
    }
}

fn run(data: &[u8]) {
    static RUN: AtomicUsize = AtomicUsize::new(0);
    let Some((&startup, script)) = data.split_first() else {
        return;
    };
    let path = std::env::temp_dir().join(format!(
        "fuzz-privval-{}-{}.sock",
        std::process::id(),
        RUN.fetch_add(1, Ordering::SeqCst)
    ));
    let _ = std::fs::remove_file(&path);
    let shared = Arc::new(Shared {
        plan: Mutex::new(Plan::default()),
        startup,
        done: AtomicBool::new(false),
        seen: AtomicUsize::new(0),
        lied: AtomicBool::new(false),
    });
    let thread = {
        let (path, shared) = (path.clone(), Arc::clone(&shared));
        let garbage = script.to_vec();
        std::thread::spawn(move || signer(path, shared, garbage))
    };
    let (_, honest, _, other) = keys();
    let listened = RemotePv::listen_without_retries(
        &format!("unix://{}", path.display()),
        CHAIN,
        p2p::NodeKey::from_seed(&[1; 32]),
    );
    match startup % 16 {
        0..=8 => assert!(listened.is_ok(), "an honest signer was refused"),
        // The input bytes can be a `PubKeyResponse` with a key.
        9 | 13 | 14 => {}
        _ => assert!(listened.is_err(), "accepted a signer without a key"),
    }
    if let Ok(mut pv) = listened {
        let pinned = pv.pub_key().expect("pinned key");
        match startup % 16 {
            9 => assert_eq!(pinned, other),
            13 | 14 => {}
            _ => assert_eq!(pinned, honest),
        }
        let raw = pv.raw_bytes_signer();
        // No fault yet: honest answers must succeed. The signer signs with
        // the honest key, so a pinned other key is a fault from the start.
        let mut clean = pinned == honest;
        // After two responses to one request, the node reads an old
        // response while the signer still works on the new request, so
        // the signer's request counter runs behind.
        let mut in_step = true;
        for op in script.chunks_exact(4).take(MAX_OPS) {
            let [kind, behaviour, a, b] = [op[0], op[1], op[2], op[3]];
            let start = usize::from(a) % data.len();
            let end = (start + usize::from(b)).min(data.len());
            *shared.plan.lock().expect("plan") = Plan {
                behaviour,
                a,
                b,
                garbage: data[start..end].to_vec(),
            };
            let honest_answer = matches!(behaviour % 16, 0..=3);
            let seen = shared.seen.load(Ordering::SeqCst);
            let ok = match kind % 7 {
                k @ (0 | 1) => {
                    let kind = if k == 0 {
                        ctypes::vote::PREVOTE_TYPE
                    } else {
                        ctypes::vote::PRECOMMIT_TYPE
                    };
                    let asked = vote(kind, a, b);
                    let mut signed = asked.clone();
                    let res = pv.sign_vote(CHAIN, &mut signed);
                    if res.is_ok() {
                        let bytes = vote_sign_bytes(CHAIN, &signed).expect("sign bytes");
                        assert!(
                            pinned.verify_signature(&bytes, &signed.signature),
                            "accepted a vote signature that does not verify"
                        );
                        if !signed.extension_signature.is_empty() {
                            assert!(pinned.verify_signature(
                                &vote_extension_sign_bytes(CHAIN, &signed),
                                &signed.extension_signature
                            ));
                        }
                        assert!(signed.timestamp.is_some());
                        let mut rest = signed.clone();
                        rest.timestamp.clone_from(&asked.timestamp);
                        rest.signature.clear();
                        rest.extension_signature.clear();
                        assert_eq!(rest, asked, "the signer changed the vote");
                    } else {
                        assert_eq!(signed, asked, "a failed request changed the vote");
                    }
                    res.is_ok()
                }
                2 => {
                    let asked = types::Proposal {
                        r#type: ctypes::vote::PROPOSAL_TYPE,
                        height: 1 + i64::from(a >> 2),
                        round: i32::from(a & 3),
                        pol_round: i32::from(b & 3) - 1,
                        block_id: Some(block_id(b)),
                        timestamp: Some(protobuf_wkt::Timestamp {
                            seconds: START,
                            nanos: 0,
                        }),
                        signature: Vec::new(),
                    };
                    let mut signed = asked.clone();
                    let res = pv.sign_proposal(CHAIN, &mut signed);
                    if res.is_ok() {
                        let bytes = proposal_sign_bytes(CHAIN, &signed).expect("sign bytes");
                        assert!(
                            pinned.verify_signature(&bytes, &signed.signature),
                            "accepted a proposal signature that does not verify"
                        );
                        let mut rest = signed.clone();
                        rest.timestamp.clone_from(&asked.timestamp);
                        rest.signature.clear();
                        assert_eq!(rest, asked, "the signer changed the proposal");
                    } else {
                        assert_eq!(signed, asked, "a failed request changed the proposal");
                    }
                    res.is_ok()
                }
                k @ (3 | 4) => {
                    let unique = format!("id-{a}");
                    let payload = [a, b, kind];
                    let was_disabled = raw.disabled().is_some();
                    let res = if k == 3 {
                        pv.sign_raw_bytes(CHAIN, &unique, &payload)
                    } else {
                        raw.sign_raw_bytes(CHAIN, &unique, &payload)
                    };
                    if let Ok(signature) = &res {
                        let bytes = raw_bytes_message_sign_bytes(CHAIN, &unique, &payload)
                            .expect("sign bytes");
                        assert!(
                            pinned.verify_signature(&bytes, signature),
                            "accepted a raw-bytes signature that does not verify"
                        );
                    }
                    if k == 4 && was_disabled {
                        assert!(res.is_err(), "a disabled raw-bytes handle signed");
                        if in_step {
                            assert_eq!(shared.seen.load(Ordering::SeqCst), seen);
                        }
                    }
                    assert!(
                        !was_disabled || raw.disabled().is_some(),
                        "the raw-bytes handle was enabled again"
                    );
                    res.is_ok()
                }
                5 => {
                    let mut v = vote(ctypes::vote::PREVOTE_TYPE, a, b);
                    assert!(pv.sign_vote("other-chain", &mut v).is_err());
                    assert!(
                        pv.sign_raw_bytes("other-chain", "id", &[a]).is_err()
                            && raw.sign_raw_bytes("other-chain", "id", &[a]).is_err()
                    );
                    if in_step {
                        assert_eq!(
                            shared.seen.load(Ordering::SeqCst),
                            seen,
                            "a request for another chain reached the signer"
                        );
                    }
                    continue;
                }
                _ => {
                    assert_eq!(pv.pub_key().expect("pinned key"), pinned);
                    assert_eq!(raw.pub_key(), pinned);
                    continue;
                }
            };
            if behaviour % 16 == 11 {
                in_step = false;
            }
            if !honest_answer {
                clean = false;
            } else if clean && !(kind % 7 == 4 && raw.disabled().is_some()) {
                assert!(ok, "an honest answer on a clean connection failed");
            }
        }
        shared.done.store(true, Ordering::SeqCst);
        drop(pv);
    }
    shared.done.store(true, Ordering::SeqCst);
    thread.join().expect("signer thread");
    assert!(!path.exists(), "the socket file was left behind");
}

fuzz_target!(|data: &[u8]| run(data));
