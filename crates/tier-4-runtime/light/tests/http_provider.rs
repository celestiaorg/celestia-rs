//! The HTTP light-block provider against an RPC server that the node does
//! not trust. State sync and the light client take headers and validator
//! sets from such servers, so a wrong, oversized, slow or malformed answer
//! must become an error and never a light block.
//!
//! A small HTTP server on a loopback socket serves a generated chain of
//! signed headers. Each test replaces some of its answers.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use ctypes::light::SignedHeader;
use ctypes::{
    BLOCK_ID_FLAG_COMMIT, BlockId, Commit, CommitSig, ConsensusParams, Header, LightBlock,
    PartSetHeader, PubKey, Time, Validator, ValidatorSet, Vote,
};
use light::{HttpProvider, Provider, ProviderError, RpcClient};
use serde_json::{Value, json};

const CHAIN: &str = "http-chain";
const T0: i64 = 1_800_000_000;
const LATEST: i64 = 6;

type Key = crypto::ed25519::PrivateKeyBytes;

fn keys(first_seed: u8) -> Vec<Key> {
    (first_seed..first_seed + 3)
        .map(|i| crypto::ed25519::private_key_from_seed(&[i; 32]))
        .collect()
}

fn pub_key(k: &Key) -> PubKey {
    PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(k).unwrap())
}

fn validators(first_seed: u8) -> ValidatorSet {
    let vals: Vec<Validator> = keys(first_seed)
        .iter()
        .map(|k| Validator::new(pub_key(k), 10))
        .collect();
    ValidatorSet::new(&vals).unwrap()
}

/// The light block of `height` on chain `chain_id`, signed by all
/// validators.
fn light_block_on(chain_id: &str, height: i64) -> LightBlock {
    let vals = validators(1);
    let mark = u8::try_from(height).unwrap();
    let header = Header {
        version: ctypes::Consensus {
            block: ctypes::header::BLOCK_PROTOCOL,
            app: 10,
        },
        chain_id: chain_id.into(),
        height,
        time: Time::from_unix(T0 + height, 123_456_789),
        last_block_id: BlockId {
            hash: vec![mark; 32],
            part_set_header: PartSetHeader {
                total: 3,
                hash: vec![mark + 1; 32],
            },
        },
        last_commit_hash: vec![mark + 2; 32],
        data_hash: vec![mark + 3; 32],
        validators_hash: vals.hash(),
        next_validators_hash: vals.hash(),
        consensus_hash: ConsensusParams::default_params().hash(),
        app_hash: vec![0xa0 + mark; 32],
        last_results_hash: vec![0x50 + mark; 32],
        evidence_hash: vec![0; 32],
        proposer_address: vals.validators[0].address.clone(),
    };
    let block_id = BlockId {
        hash: header.hash().unwrap(),
        part_set_header: PartSetHeader {
            total: 1,
            hash: vec![mark; 32],
        },
    };
    let signatures = vals
        .validators
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let key = keys(1)
                .into_iter()
                .find(|k| pub_key(k).address() == v.address)
                .unwrap();
            let vote = Vote {
                vote_type: ctypes::vote::PRECOMMIT_TYPE,
                height,
                round: 1,
                block_id: block_id.clone(),
                timestamp: Time::from_unix(T0 + height + 1, 5),
                validator_address: v.address.clone(),
                validator_index: i32::try_from(i).unwrap(),
                ..Default::default()
            };
            let bytes = ctypes::canonical::vote_sign_bytes(chain_id, &vote.to_proto()).unwrap();
            CommitSig {
                block_id_flag: BLOCK_ID_FLAG_COMMIT,
                validator_address: v.address.clone(),
                timestamp: vote.timestamp,
                signature: crypto::ed25519::sign(&key, &bytes).unwrap().to_vec(),
            }
        })
        .collect();
    LightBlock {
        signed_header: Some(SignedHeader {
            header: Some(header),
            commit: Some(Commit {
                height,
                round: 1,
                block_id,
                signatures,
            }),
        }),
        validator_set: Some(vals),
    }
}

fn light_block(height: i64) -> LightBlock {
    light_block_on(CHAIN, height)
}

// ---- CometBFT JSON, as a Go node writes it ----------------------------------

fn hex_upper(b: &[u8]) -> String {
    hex::encode_upper(b)
}

fn b64(b: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(b)
}

fn block_id_json(id: &BlockId) -> Value {
    json!({
        "hash": hex_upper(&id.hash),
        "parts": {"total": id.part_set_header.total, "hash": hex_upper(&id.part_set_header.hash)},
    })
}

fn header_json(h: &Header) -> Value {
    json!({
        "version": {"block": h.version.block.to_string(), "app": h.version.app.to_string()},
        "chain_id": h.chain_id,
        "height": h.height.to_string(),
        "time": h.time.canonical_string(),
        "last_block_id": block_id_json(&h.last_block_id),
        "last_commit_hash": hex_upper(&h.last_commit_hash),
        "data_hash": hex_upper(&h.data_hash),
        "validators_hash": hex_upper(&h.validators_hash),
        "next_validators_hash": hex_upper(&h.next_validators_hash),
        "consensus_hash": hex_upper(&h.consensus_hash),
        "app_hash": hex_upper(&h.app_hash),
        "last_results_hash": hex_upper(&h.last_results_hash),
        "evidence_hash": hex_upper(&h.evidence_hash),
        "proposer_address": hex_upper(&h.proposer_address),
    })
}

fn commit_json(c: &Commit) -> Value {
    let signatures: Vec<Value> = c
        .signatures
        .iter()
        .map(|s| {
            json!({
                "block_id_flag": s.block_id_flag,
                "validator_address": hex_upper(&s.validator_address),
                "timestamp": s.timestamp.canonical_string(),
                "signature": b64(&s.signature),
            })
        })
        .collect();
    json!({
        "height": c.height.to_string(),
        "round": c.round,
        "block_id": block_id_json(&c.block_id),
        "signatures": signatures,
    })
}

fn commit_result(lb: &LightBlock) -> Value {
    let sh = lb.signed_header.as_ref().unwrap();
    json!({
        "signed_header": {
            "header": header_json(sh.header.as_ref().unwrap()),
            "commit": commit_json(sh.commit.as_ref().unwrap()),
        },
        "canonical": true,
    })
}

fn validator_json(v: &Validator) -> Value {
    let PubKey::Ed25519(key) = &v.pub_key else {
        panic!("the tests use ed25519 keys");
    };
    json!({
        "address": hex_upper(&v.address),
        "pub_key": {"type": "tendermint/PubKeyEd25519", "value": b64(key)},
        "voting_power": v.voting_power.to_string(),
        "proposer_priority": v.proposer_priority.to_string(),
    })
}

fn validators_result(height: i64, vals: &[Validator], total: i64) -> Value {
    json!({
        "block_height": height.to_string(),
        "validators": vals.iter().map(validator_json).collect::<Vec<_>>(),
        "count": vals.len().to_string(),
        "total": total.to_string(),
    })
}

// ---- the server -------------------------------------------------------------

/// What the server does with one request.
enum Reply {
    /// A JSON-RPC result.
    Result(Value),
    /// A JSON-RPC error with `data`.
    RpcError(&'static str),
    /// These bytes as the HTTP body.
    Body(Vec<u8>),
    /// These bytes as the complete HTTP response.
    Raw(Vec<u8>),
    /// No answer for this long, then the connection closes.
    Hang(Duration),
}

type Handler = dyn Fn(&str, usize) -> Option<Reply> + Send + Sync;

struct Server {
    addr: String,
    paths: Arc<Mutex<Vec<String>>>,
}

impl Server {
    /// Starts a server. `special(path, n)` can replace the honest answer
    /// to request number `n` (from 0).
    fn start(special: impl Fn(&str, usize) -> Option<Reply> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap().to_string();
        let paths = Arc::new(Mutex::new(Vec::new()));
        let seen = paths.clone();
        let special: Arc<Handler> = Arc::new(special);
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut request = Vec::new();
                let mut buf = [0u8; 1024];
                while !request.windows(4).any(|w| w == b"\r\n\r\n") {
                    match stream.read(&mut buf) {
                        Ok(n) if n > 0 => request.extend_from_slice(&buf[..n]),
                        _ => break,
                    }
                }
                let request = String::from_utf8_lossy(&request).into_owned();
                let path = request.split(' ').nth(1).unwrap_or("").to_owned();
                let n = {
                    let mut seen = seen.lock().unwrap();
                    seen.push(path.clone());
                    seen.len() - 1
                };
                let reply = special(&path, n).unwrap_or_else(|| honest(&path));
                let body = match reply {
                    Reply::Result(v) => json!({"jsonrpc": "2.0", "id": -1, "result": v})
                        .to_string()
                        .into_bytes(),
                    Reply::RpcError(data) => json!({
                        "jsonrpc": "2.0",
                        "id": -1,
                        "error": {"code": -32603, "message": "Internal error", "data": data},
                    })
                    .to_string()
                    .into_bytes(),
                    Reply::Body(b) => b,
                    Reply::Raw(raw) => {
                        let _ = stream.write_all(&raw);
                        continue;
                    }
                    Reply::Hang(d) => {
                        std::thread::sleep(d);
                        continue;
                    }
                };
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&body);
            }
        });
        Self { addr, paths }
    }

    fn honest() -> Self {
        Self::start(|_, _| None)
    }

    fn provider(&self) -> HttpProvider {
        HttpProvider::new(CHAIN, &self.addr)
    }

    fn paths(&self) -> Vec<String> {
        self.paths.lock().unwrap().clone()
    }
}

fn query(path: &str, key: &str) -> Option<i64> {
    let (_, q) = path.split_once('?')?;
    q.split('&')
        .filter_map(|kv| kv.split_once('='))
        .find(|(k, _)| *k == key)
        .and_then(|(_, v)| v.parse().ok())
}

/// The answer of an honest node. It serves two validators per page, so
/// the three validators need two pages.
fn honest(path: &str) -> Reply {
    let height = query(path, "height").unwrap_or(LATEST);
    if height > LATEST {
        return Reply::RpcError(
            "height 7 must be less than or equal to the current blockchain height 6",
        );
    }
    let lb = light_block(height);
    if path.starts_with("/commit") {
        return Reply::Result(commit_result(&lb));
    }
    if path.starts_with("/validators") {
        let vals = lb.validator_set.unwrap().validators;
        let page = usize::try_from(query(path, "page").unwrap()).unwrap();
        let from = (page - 1) * 2;
        let to = (from + 2).min(vals.len());
        return Reply::Result(validators_result(height, &vals[from..to], 3));
    }
    Reply::RpcError("unknown path")
}

fn bad_light_block(result: Result<LightBlock, ProviderError>) -> String {
    match result {
        Err(ProviderError::BadLightBlock(reason)) => reason,
        other => panic!("expected a bad light block, got {other:?}"),
    }
}

fn other_error(result: Result<LightBlock, ProviderError>) -> String {
    match result {
        Err(ProviderError::Other(reason)) => reason,
        other => panic!("expected an error, got {other:?}"),
    }
}

// ---- tests ------------------------------------------------------------------

#[test]
fn honest_server_gives_the_signed_header_and_all_validator_pages() {
    let server = Server::honest();
    let provider = server.provider();
    assert_eq!(provider.chain_id(), CHAIN);

    let got = provider.light_block(3).unwrap();
    let want = light_block(3);
    assert_eq!(got.signed_header, want.signed_header);
    let (got_vals, want_vals) = (got.validator_set.unwrap(), want.validator_set.unwrap());
    assert_eq!(got_vals.validators, want_vals.validators);
    assert_eq!(got_vals.hash(), want_vals.hash());
    assert_eq!(
        server.paths(),
        vec![
            "/commit?height=3",
            "/validators?height=3&page=1&per_page=100",
            "/validators?height=3&page=2&per_page=100",
        ]
    );

    // Height 0 is the latest block: the validators are asked for the
    // height of the header that came back.
    let latest = provider.light_block(0).unwrap();
    assert_eq!(latest.signed_header, light_block(LATEST).signed_header);
    assert_eq!(
        server.paths()[3..],
        [
            "/commit".to_owned(),
            format!("/validators?height={LATEST}&page=1&per_page=100"),
            format!("/validators?height={LATEST}&page=2&per_page=100"),
        ]
    );
}

#[test]
fn a_negative_height_is_refused_without_a_request() {
    let server = Server::honest();
    let reason = bad_light_block(server.provider().light_block(-1));
    assert_eq!(reason, "expected height >= 0, got height -1");
    assert!(server.paths().is_empty());
}

#[test]
fn a_header_of_another_height_or_chain_is_a_bad_light_block() {
    // The header of height 4 for a request of height 3.
    let server = Server::start(|path, _| {
        path.starts_with("/commit")
            .then(|| Reply::Result(commit_result(&light_block(4))))
    });
    let reason = bad_light_block(server.provider().light_block(3));
    assert_eq!(
        reason,
        "height 4 responded doesn't match height 3 requested"
    );
    // The validators are not asked for.
    assert_eq!(server.paths(), vec!["/commit?height=3"]);

    // A correctly signed header of another chain.
    let server = Server::start(|path, _| {
        path.starts_with("/commit")
            .then(|| Reply::Result(commit_result(&light_block_on("other-chain", 3))))
    });
    let reason = bad_light_block(server.provider().light_block(3));
    assert!(reason.contains("other-chain"), "{reason}");

    // A header without its commit.
    let server = Server::start(|path, _| {
        path.starts_with("/commit").then(|| {
            let mut result = commit_result(&light_block(3));
            result["signed_header"]["commit"] = Value::Null;
            Reply::Result(result)
        })
    });
    let reason = bad_light_block(server.provider().light_block(3));
    assert!(reason.contains("missing commit"), "{reason}");
}

#[test]
fn validators_that_do_not_hash_to_the_header_are_a_bad_light_block() {
    // Another validator set (other keys) with the honest header.
    let server = Server::start(|path, _| {
        path.starts_with("/validators")
            .then(|| Reply::Result(validators_result(3, &validators(50).validators, 3)))
    });
    let reason = bad_light_block(server.provider().light_block(3));
    assert!(
        reason.contains("expected validator hash of header to match validator set hash"),
        "{reason}"
    );

    // Only the first page: one validator is missing.
    let server = Server::start(|path, _| {
        path.starts_with("/validators").then(|| {
            let vals = validators(1).validators;
            Reply::Result(validators_result(3, &vals[..2], 2))
        })
    });
    let reason = bad_light_block(server.provider().light_block(3));
    assert!(
        reason.contains("expected validator hash of header to match validator set hash"),
        "{reason}"
    );
}

#[test]
fn empty_or_miscounted_validator_pages_are_a_bad_light_block() {
    let server = Server::start(|path, _| {
        path.starts_with("/validators")
            .then(|| Reply::Result(validators_result(3, &[], 3)))
    });
    assert_eq!(
        bad_light_block(server.provider().light_block(3)),
        "validator set is empty (height: 3, page: 1, per_page: 100)"
    );

    for total in [0, -5] {
        let server = Server::start(move |path, _| {
            path.starts_with("/validators")
                .then(|| Reply::Result(validators_result(3, &validators(1).validators, total)))
        });
        assert_eq!(
            bad_light_block(server.provider().light_block(3)),
            format!("total number of vals is <= 0: {total} (height: 3, page: 1, per_page: 100)")
        );
    }
}

#[test]
fn a_server_that_never_ends_the_validator_pages_is_stopped_at_100_pages() {
    // Each page has one new validator and the total is always more than
    // the client has. The client must not ask forever.
    let server = Server::start(|path, _| {
        path.starts_with("/validators").then(|| {
            let page = u8::try_from(query(path, "page").unwrap()).unwrap();
            let key = crypto::ed25519::private_key_from_seed(&[page; 32]);
            let val = Validator::new(pub_key(&key), 10);
            Reply::Result(validators_result(3, &[val], 1_000_000))
        })
    });
    let reason = bad_light_block(server.provider().light_block(3));
    assert!(
        reason.contains("expected validator hash of header to match validator set hash"),
        "{reason}"
    );
    let paths = server.paths();
    assert_eq!(paths.len(), 1 + 100);
    assert_eq!(paths[100], "/validators?height=3&page=100&per_page=100");
}

#[test]
fn rpc_errors_about_the_height_are_benign_and_others_are_not() {
    // A height above the latest block.
    let server = Server::honest();
    assert_eq!(
        server.provider().light_block(LATEST + 1),
        Err(ProviderError::HeightTooHigh)
    );
    assert_eq!(server.paths().len(), 1);

    // An empty signed header is also "too high".
    let server = Server::start(|path, _| {
        path.starts_with("/commit").then(|| {
            Reply::Result(
                json!({"signed_header": {"header": null, "commit": null}, "canonical": false}),
            )
        })
    });
    assert_eq!(
        server.provider().light_block(3),
        Err(ProviderError::HeightTooHigh)
    );

    // A pruned height, at the header and at the validators.
    for stage in ["/commit", "/validators"] {
        let server = Server::start(move |path, _| {
            path.starts_with(stage).then_some(Reply::RpcError(
                "height 3 is not available, lowest height is 5",
            ))
        });
        let err = server.provider().light_block(3).unwrap_err();
        assert_eq!(err, ProviderError::LightBlockNotFound);
        assert!(err.is_benign());
    }
    let server = Server::start(|path, _| {
        path.starts_with("/validators").then_some(Reply::RpcError(
            "height 3 must be less than or equal to the current blockchain height 2",
        ))
    });
    assert_eq!(
        server.provider().light_block(3),
        Err(ProviderError::HeightTooHigh)
    );

    // Any other RPC error is not benign: the light client drops the
    // provider. There is one request and no retry.
    for stage in ["/commit", "/validators"] {
        let server = Server::start(move |path, _| {
            path.starts_with(stage)
                .then_some(Reply::RpcError("the height is not a number"))
        });
        let err = server.provider().light_block(3).unwrap_err();
        assert_eq!(
            err,
            ProviderError::Other(
                "RPC error -32603 - Internal error: the height is not a number".into()
            )
        );
        assert!(!err.is_benign());
        assert_eq!(
            server
                .paths()
                .iter()
                .filter(|p| p.starts_with(stage))
                .count(),
            1
        );
    }
}

#[test]
fn malformed_answers_are_errors() {
    let reply_with = |reply: fn() -> Reply| {
        let server = Server::start(move |path, _| path.starts_with("/commit").then(reply));
        other_error(server.provider().light_block(3))
    };

    // Not JSON (for example the HTML page of a gateway).
    let reason = reply_with(|| Reply::Body(b"<html>502 Bad Gateway</html>".to_vec()));
    assert!(reason.starts_with("error unmarshalling: "), "{reason}");

    // JSON with no result and no error.
    let reason = reply_with(|| Reply::Body(br#"{"jsonrpc":"2.0","id":-1}"#.to_vec()));
    assert_eq!(reason, "missing result");

    // An error without data.
    let reason = reply_with(|| {
        Reply::Body(br#"{"error":{"code":-32601,"message":"Method not found"}}"#.to_vec())
    });
    assert_eq!(reason, "RPC error -32601 - Method not found");

    // Bytes that are not an HTTP response, and no bytes at all.
    let reason = reply_with(|| Reply::Raw(b"SSH-2.0-OpenSSH_9.6\r\n".to_vec()));
    assert_eq!(reason, "malformed HTTP response");
    let reason = reply_with(|| Reply::Raw(Vec::new()));
    assert_eq!(reason, "malformed HTTP response");

    // A chunked body that ends before the chunk is complete.
    let reason = reply_with(|| {
        Reply::Raw(
            b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nff\r\n{\"result\"".to_vec(),
        )
    });
    assert_eq!(reason, "truncated chunk");
    let reason = reply_with(|| {
        Reply::Raw(b"HTTP/1.1 200 OK\r\nTransfer-Encoding: chunked\r\n\r\nzz\r\n{}".to_vec())
    });
    assert_eq!(reason, "malformed chunk size");

    // Fields of the wrong type or with bad encodings.
    let broken = |edit: fn(&mut Value)| {
        let server = Server::start(move |path, _| {
            path.starts_with("/commit").then(|| {
                let mut result = commit_result(&light_block(3));
                edit(&mut result["signed_header"]);
                Reply::Result(result)
            })
        });
        other_error(server.provider().light_block(3))
    };
    let reason = broken(|sh| sh["header"]["height"] = json!("three"));
    assert!(
        reason.starts_with("field height: invalid integer \"three\""),
        "{reason}"
    );
    let reason = broken(|sh| sh["header"]["height"] = json!(true));
    assert_eq!(reason, "field height: expected integer, got true");
    let reason = broken(|sh| sh["header"]["chain_id"] = json!(7));
    assert_eq!(reason, "field chain_id: expected string, got 7");
    let reason = broken(|sh| sh["header"]["app_hash"] = json!("XYZ"));
    assert!(
        reason.starts_with("field app_hash: invalid hex"),
        "{reason}"
    );
    let reason = broken(|sh| sh["header"]["time"] = json!("yesterday"));
    assert_eq!(reason, "invalid time \"yesterday\"");
    let reason = broken(|sh| sh["header"]["version"]["block"] = json!(-1));
    assert_eq!(reason, "field block: invalid integer -1");
    let reason = broken(|sh| sh["commit"]["round"] = json!("4294967296"));
    assert_eq!(reason, "round out of range");
    let reason = broken(|sh| sh["commit"]["block_id"]["parts"]["total"] = json!("4294967296"));
    assert_eq!(reason, "parts.total out of range");
    let reason = broken(|sh| sh["commit"]["signatures"][0]["block_id_flag"] = json!(256));
    assert_eq!(reason, "block_id_flag out of range");
    let reason = broken(|sh| sh["commit"]["signatures"][1]["signature"] = json!("***"));
    assert!(
        reason.starts_with("field signature: invalid base64"),
        "{reason}"
    );
}

#[test]
fn malformed_validators_are_errors() {
    let broken = |edit: fn(&mut Value)| {
        let server = Server::start(move |path, _| {
            path.starts_with("/validators").then(|| {
                let mut result = validators_result(3, &validators(1).validators, 3);
                edit(&mut result);
                Reply::Result(result)
            })
        });
        other_error(server.provider().light_block(3))
    };
    let reason =
        broken(|r| r["validators"][0]["pub_key"]["type"] = json!("tendermint/PubKeyBn254"));
    assert_eq!(reason, "unsupported pubkey type \"tendermint/PubKeyBn254\"");
    let reason = broken(|r| r["validators"][0]["pub_key"]["value"] = json!("AAAA"));
    assert_eq!(reason, "invalid ed25519 key size");
    let reason = broken(|r| {
        r["validators"][0]["pub_key"] =
            json!({"type": "tendermint/PubKeySecp256k1", "value": "AAAA"});
    });
    assert_eq!(reason, "invalid secp256k1 key size");
    let reason = broken(|r| r["validators"][2]["voting_power"] = json!("9223372036854775808"));
    assert!(
        reason.starts_with("field voting_power: invalid integer"),
        "{reason}"
    );
    let reason = broken(|r| r["total"] = json!([3]));
    assert_eq!(reason, "field total: expected integer, got [3]");

    // A validator with no voting power decodes, but it cannot be in a set.
    let server = Server::start(|path, _| {
        path.starts_with("/validators").then(|| {
            let mut result = validators_result(3, &validators(1).validators, 3);
            result["validators"][0]["voting_power"] = json!("-10");
            Reply::Result(result)
        })
    });
    let reason = bad_light_block(server.provider().light_block(3));
    assert!(reason.contains("negative voting power"), "{reason}");
}

#[test]
fn an_answer_above_the_size_limit_is_refused() {
    // 16 MiB is the limit for all answers but blocks. The server sends
    // one byte more: the client stops reading and gives an error.
    const LIMIT: usize = 16 * 1024 * 1024;
    let server = Server::start(|path, _| {
        path.starts_with("/commit").then(|| {
            let mut raw = b"HTTP/1.1 200 OK\r\n\r\n\"".to_vec();
            raw.resize(LIMIT + 1, b'a');
            Reply::Raw(raw)
        })
    });
    let reason = other_error(server.provider().light_block(3));
    assert_eq!(
        reason,
        format!("post failed: RPC response exceeds {LIMIT} bytes")
    );
}

#[test]
fn a_slow_answer_is_asked_again_and_a_closed_port_is_an_error() {
    // The server does not answer the first header request and the first
    // validators request in time. The provider asks again.
    // The timeout is 500 ms and the first retry comes 500 ms or more
    // after it, when the server (one thread, 700 ms pause) is free again.
    let server =
        Server::start(|_, n| (n == 0 || n == 2).then_some(Reply::Hang(Duration::from_millis(700))));
    let provider = HttpProvider::with_client(
        CHAIN,
        RpcClient::new(
            &format!("tcp://{}/", server.addr),
            Duration::from_millis(500),
        ),
    );
    assert_eq!(
        provider.client().remote(),
        format!("tcp://{}/", server.addr)
    );
    let got = provider.light_block(3).unwrap();
    assert_eq!(got.signed_header, light_block(3).signed_header);
    assert_eq!(
        server.paths(),
        vec![
            "/commit?height=3",
            "/commit?height=3",
            "/validators?height=3&page=1&per_page=100",
            "/validators?height=3&page=1&per_page=100",
            "/validators?height=3&page=2&per_page=100",
        ]
    );

    // Nothing listens on the port.
    let addr = {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.local_addr().unwrap().to_string()
    };
    let reason = other_error(HttpProvider::new(CHAIN, &addr).light_block(3));
    assert!(
        reason.starts_with(&format!("post failed: dial tcp {addr}: ")),
        "{reason}"
    );

    // Evidence cannot be reported over HTTP yet: the caller gets an error,
    // not a silent success.
    let ev = ctypes::Evidence::DuplicateVote(ctypes::DuplicateVoteEvidence::default());
    assert!(
        HttpProvider::new(CHAIN, &addr)
            .report_evidence(&ev)
            .is_err()
    );
}

#[test]
fn status_and_consensus_params_decode_what_a_go_node_writes() {
    let params = ConsensusParams::default_params();
    let wire = params.clone();
    let server = Server::start(move |path, n| {
        if path == "/status" {
            return Some(Reply::Result(json!({
                "node_info": {"id": "abcdef0123", "network": CHAIN},
                "sync_info": {
                    "latest_block_hash": "0A0B",
                    "latest_block_height": "6",
                    "earliest_block_height": "2",
                    "catching_up": true,
                },
            })));
        }
        path.starts_with("/consensus_params").then(|| {
            let mut result = json!({
                "block_height": "4",
                "consensus_params": {
                    "block": {
                        "max_bytes": wire.block.max_bytes.to_string(),
                        "max_gas": wire.block.max_gas.to_string(),
                    },
                    "evidence": {
                        "max_age_num_blocks": wire.evidence.max_age_num_blocks.to_string(),
                        "max_age_duration": wire.evidence.max_age_duration.to_string(),
                        "max_bytes": wire.evidence.max_bytes.to_string(),
                    },
                    "validator": {"pub_key_types": wire.validator.pub_key_types},
                    "version": {"app": wire.version.app.to_string()},
                    "abci": {
                        "vote_extensions_enable_height":
                            wire.abci.vote_extensions_enable_height.to_string(),
                    },
                },
            });
            if n > 1 {
                result["consensus_params"]["block"]["max_bytes"] = json!({});
            }
            Reply::Result(result)
        })
    });
    let client = RpcClient::new(&server.addr, Duration::from_secs(5));
    let status = client.status().unwrap();
    assert_eq!(status.network, CHAIN);
    assert_eq!(status.node_id, "abcdef0123");
    assert_eq!(status.latest_block_height, 6);
    assert_eq!(status.latest_block_hash, vec![0x0a, 0x0b]);
    assert_eq!(status.earliest_block_height, 2);
    assert!(status.catching_up);

    // The decoded params hash to the same value: state sync compares this
    // hash with the verified header.
    let (height, got) = client.consensus_params(Some(4)).unwrap();
    assert_eq!(height, 4);
    assert_eq!(got, params);
    assert_eq!(got.hash(), params.hash());
    assert_eq!(server.paths()[1], "/consensus_params?height=4");

    let err = client.consensus_params(None).unwrap_err();
    assert_eq!(err.0, "field max_bytes: expected integer, got {}");
    assert_eq!(server.paths()[2], "/consensus_params");
}

#[test]
fn a_block_decodes_with_its_txs_and_last_commit() {
    let lb = light_block(4);
    let sh = lb.signed_header.unwrap();
    let (header, commit) = (sh.header.unwrap(), sh.commit.unwrap());
    let last_commit = light_block(3).signed_header.unwrap().commit.unwrap();
    let wire = (header.clone(), commit.clone(), last_commit.clone());
    let server = Server::start(move |path, n| {
        path.starts_with("/block").then(|| {
            let mut result = json!({
                "block_id": block_id_json(&wire.1.block_id),
                "block": {
                    "header": header_json(&wire.0),
                    "data": {"txs": [b64(b"first tx"), b64(&[0xff, 0x00])], "square_size": "2"},
                    "evidence": {"evidence": []},
                    "last_commit": commit_json(&wire.2),
                },
            });
            match n {
                1 => result["block"]["data"]["txs"][1] = json!("not base64!"),
                2 => result["block"]["data"]["txs"][0] = json!(17),
                _ => {}
            }
            Reply::Result(result)
        })
    });
    let client = RpcClient::new(&server.addr, Duration::from_secs(5));
    let (block_id, block) = client.block(4).unwrap();
    assert_eq!(server.paths(), vec!["/block?height=4"]);
    assert_eq!(block_id, commit.block_id);
    assert_eq!(block.header, header);
    assert_eq!(
        block.data.txs,
        vec![
            ctypes::Tx(b"first tx".to_vec()),
            ctypes::Tx(vec![0xff, 0x00])
        ]
    );
    assert_eq!(block.data.square_size, 2);
    assert_eq!(block.last_commit, Some(last_commit));
    assert!(block.evidence.evidence.is_empty());

    let err = client.block(4).unwrap_err();
    assert!(err.0.starts_with("data.txs: invalid base64"), "{err}");
    let err = client.block(4).unwrap_err();
    assert_eq!(err.0, "data.txs: expected string");
}
