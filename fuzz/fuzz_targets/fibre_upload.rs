//! The Fibre server's `UploadShard` and `DownloadShard` handlers, which
//! any client can call. A real server (store on disk, TLS listener, health
//! checks) is started once for the process, over a scripted chain state
//! and a local signer. Each run takes the Go-generated valid upload of
//! `conformance/fixtures/fibre-server/shard-verify.json.zst` (a signed
//! payment promise and the shard of validator 0), changes it as the
//! input says, signs the promise again, and uploads it.
//!
//! Input: `[download, (change, a, b)...]` (see [`change`]).
//!
//! Checked beyond "does not panic":
//! - the unchanged upload is accepted, with a signature of the validator;
//! - the server accepts (signs for) an upload only if its rows, proofs
//!   and RLC values are the fixture's and the promise names the
//!   fixture's commitment and size: no changed shard is ever accepted;
//! - an upload with a promise that the escrow key did not sign is
//!   refused;
//! - a download after an accepted upload gives the rows that were
//!   uploaded.
#![no_main]

use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use celestia_proto::celestia::fibre::v1::{
    BlobRow, BlobShard, DownloadShardRequest, PaymentPromise, UploadShardRequest,
};
use fibre_server::params::{BlobId, Commitment};
use fibre_server::state::{
    BoxFuture, ChainState, NodeStatus, ProviderRegistration, Signer, SignerError, StateError,
    Validator, ValidatorSet, VerifiedPromise,
};
use fibre_server::tlsid::{self, Ed25519RawBytesSigner};
use fibre_server::{Server, ServerConfig};
use libfuzzer_sys::fuzz_target;
use serde::Deserialize;

const CHAIN_ID: &str = "celestia";
const HEIGHT: i64 = 100;
const FIXTURE: &[u8] =
    include_bytes!("../../conformance/fixtures/fibre-server/shard-verify.json.zst");

#[derive(Deserialize)]
struct File {
    cases: Vec<Case>,
}

#[derive(Deserialize)]
struct RowJson {
    index: u32,
    data: String,
    #[serde(default)]
    proof: Option<Vec<String>>,
}

#[derive(Deserialize)]
struct ShardJson {
    rows: Vec<RowJson>,
    rlcs: String,
}

#[derive(Deserialize)]
struct Case {
    name: String,
    commitment: String,
    upload_size: u32,
    #[serde(default)]
    voting_powers: Option<Vec<i64>>,
    shard: ShardJson,
}

/// The Go-generated shard and its validator set (validator 0 of 100, with
/// keys of the seeds `[0x70 + i; 32]`).
struct Fixture {
    commitment: [u8; 32],
    upload_size: u32,
    shard: BlobShard,
    set: ValidatorSet,
    seed: [u8; 32],
}

fn fixture() -> Fixture {
    let json = zstd::decode_all(FIXTURE).expect("fixture");
    let file: File = serde_json::from_slice(&json).expect("fixture JSON");
    let case = file
        .cases
        .iter()
        .find(|c| c.name == "default_shape_validator0")
        .expect("the default case");
    let mut validators: Vec<(Validator, [u8; 32])> = case
        .voting_powers
        .clone()
        .expect("voting powers")
        .iter()
        .enumerate()
        .map(|(i, power)| {
            let seed = [0x70 + i as u8; 32];
            let key = Ed25519RawBytesSigner::from_seed(&seed).public_key();
            (Validator::new(key, *power), seed)
        })
        .collect();
    // CometBFT order: power descending, address ascending.
    validators.sort_by(|a, b| {
        b.0.voting_power
            .cmp(&a.0.voting_power)
            .then(a.0.address.cmp(&b.0.address))
    });
    let seed = validators[0].1;
    Fixture {
        commitment: hex::decode(&case.commitment)
            .expect("hex")
            .try_into()
            .expect("a commitment"),
        upload_size: case.upload_size,
        shard: BlobShard {
            rows: case
                .shard
                .rows
                .iter()
                .map(|r| BlobRow {
                    index: r.index,
                    data: hex::decode(&r.data).expect("hex"),
                    proof: r
                        .proof
                        .iter()
                        .flatten()
                        .map(|p| hex::decode(p).expect("hex"))
                        .collect(),
                })
                .collect(),
            rlcs: hex::decode(&case.shard.rlcs).expect("hex"),
        },
        set: ValidatorSet {
            validators: validators.into_iter().map(|(v, _)| v).collect(),
            height: HEIGHT as u64,
        },
        seed,
    }
}

fn escrow_key(other: bool) -> [u8; 32] {
    crypto::secp256k1::secret_key_from_secret(if other {
        b"another key".as_slice()
    } else {
        b"fibre-server fuzz escrow".as_slice()
    })
}

fn sign_promise(promise: &mut PaymentPromise, other: bool) {
    let key = escrow_key(other);
    if let Ok(bytes) = x_fibre::promise::sign_bytes(promise) {
        promise.signature = crypto::secp256k1::sign(&key, &bytes)
            .expect("signature")
            .to_vec();
    }
}

/// The chain state: one validator set, and promises that are valid for one
/// hour if the escrow key signed them.
struct Chain {
    set: ValidatorSet,
}

fn ready<T: Send + 'static>(value: T) -> BoxFuture<'static, T> {
    Box::pin(async move { value })
}

impl ChainState for Chain {
    fn chain_id(&self) -> String {
        CHAIN_ID.into()
    }
    fn validator_set(&self, _: u64) -> BoxFuture<'_, Result<ValidatorSet, StateError>> {
        ready(Ok(self.set.clone()))
    }
    fn head_validator_set(&self) -> BoxFuture<'_, Result<ValidatorSet, StateError>> {
        ready(Ok(self.set.clone()))
    }
    fn verify_promise<'a>(
        &'a self,
        promise: &'a PaymentPromise,
    ) -> BoxFuture<'a, Result<VerifiedPromise, StateError>> {
        // The chain knows one escrow account.
        let key = crypto::secp256k1::public_key_from_secret_key(&escrow_key(false))
            .expect("key")
            .to_vec();
        let known = promise.signer_public_key.as_ref().map(|k| &k.key) == Some(&key);
        let time = promise.creation_timestamp.unwrap_or_default();
        let created = UNIX_EPOCH
            + Duration::new(
                u64::try_from(time.seconds).unwrap_or(0),
                u32::try_from(time.nanos).unwrap_or(0),
            );
        let expires_at = created + Duration::from_secs(3600);
        ready(if !known {
            Err(StateError::other("no escrow account for this key"))
        } else if SystemTime::now() >= expires_at {
            Err(StateError::other("payment promise expired"))
        } else {
            Ok(VerifiedPromise {
                expires_at,
                shard_retention: Duration::ZERO,
            })
        })
    }
    fn full_stake_storage_budget(&self) -> BoxFuture<'_, Result<i64, StateError>> {
        ready(Ok(1 << 40))
    }
    fn node_status(&self) -> BoxFuture<'_, Result<NodeStatus, StateError>> {
        ready(Ok(NodeStatus {
            chain_id: CHAIN_ID.into(),
            height: 42,
            block_time: Some(SystemTime::now()),
            catching_up: false,
        }))
    }
    fn provider_registration<'a>(
        &'a self,
        _: &'a [u8; 20],
    ) -> BoxFuture<'a, Result<ProviderRegistration, StateError>> {
        ready(Ok(ProviderRegistration {
            found: true,
            host: "127.0.0.1:7980".into(),
        }))
    }
}

struct LocalSigner(Ed25519RawBytesSigner);

impl Signer for LocalSigner {
    fn public_key(&self) -> BoxFuture<'_, Result<[u8; 32], SignerError>> {
        ready(Ok(self.0.public_key()))
    }
    fn sign_raw_bytes<'a>(
        &'a self,
        chain_id: &'a str,
        unique_id: &'a str,
        raw: &'a [u8],
    ) -> BoxFuture<'a, Result<Vec<u8>, SignerError>> {
        ready(
            tlsid::RawBytesSigner::sign_raw_bytes(&self.0, chain_id, unique_id, raw)
                .map_err(SignerError),
        )
    }
}

struct Setup {
    runtime: tokio::runtime::Runtime,
    server: Server,
    fixture: Fixture,
    _dir: tempfile::TempDir,
    /// One upload at a time: the store is shared by all runs.
    lock: Mutex<()>,
}

fn setup() -> &'static Setup {
    static SETUP: OnceLock<Setup> = OnceLock::new();
    SETUP.get_or_init(|| {
        let fixture = fixture();
        let dir = tempfile::tempdir().expect("a directory");
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        let config = ServerConfig {
            server_listen_address: "127.0.0.1:0".into(),
            store: fibre_server::store::StoreConfig::new(dir.path().join("store")),
            ..ServerConfig::default()
        };
        let server = {
            let _guard = runtime.enter();
            Server::new(
                config,
                Arc::new(Chain {
                    set: fixture.set.clone(),
                }),
                Arc::new(LocalSigner(Ed25519RawBytesSigner::from_seed(&fixture.seed))),
            )
            .expect("server")
        };
        runtime.block_on(server.start()).expect("start");
        Setup {
            runtime,
            server,
            fixture,
            _dir: dir,
            lock: Mutex::new(()),
        }
    })
}

/// One change of the upload. Returns "sign with another key".
fn change(request: &mut UploadShardRequest, kind: u8, a: u8, b: u8) -> bool {
    let promise = request.promise.as_mut().expect("promise");
    let pick = usize::from(a);
    let bit = 1u8 << (b % 8);
    match kind % 24 {
        // The promise.
        0 => promise.chain_id.push('x'),
        1 => promise.height = [-1, 0, 1, 99, 101, i64::MAX][pick % 6],
        2 => {
            if let Some(byte) = promise.namespace.get_mut(pick % 29) {
                *byte ^= bit;
            }
        }
        3 => promise.namespace.truncate(pick % 29),
        4 => promise.blob_size = promise.blob_size.wrapping_add(u32::from(b) + 1),
        5 => promise.blob_size = [0, 1, u32::MAX][pick % 3],
        6 => promise.blob_version = u32::from(b) + 1,
        7 => {
            if let Some(byte) = promise.commitment.get_mut(pick % 32) {
                *byte ^= bit;
            }
        }
        8 => promise.commitment.truncate(pick % 32),
        9 => {
            // Two hours ago (expired), or in the future.
            let Some(time) = promise.creation_timestamp.as_mut() else {
                return false;
            };
            time.seconds += if b & 1 == 0 { -7200 } else { i64::from(a) * 60 };
        }
        10 => promise.creation_timestamp = None,
        11 => promise.signer_public_key = None,
        12 => return true,
        // The shard.
        13 => request.shard = None,
        _ => {
            // Nothing to change after an earlier change took it away.
            let Some(shard) = request.shard.as_mut() else {
                return false;
            };
            if shard.rows.is_empty() || shard.rlcs.is_empty() {
                return false;
            }
            let rows = shard.rows.len();
            match kind % 24 {
                14 => {
                    shard.rows.remove(pick % rows);
                }
                15 => {
                    let row = shard.rows[pick % rows].clone();
                    shard.rows.push(row);
                }
                16 => shard.rows[pick % rows].index ^= 1 << (b % 16),
                17 => {
                    let data = &mut shard.rows[pick % rows].data;
                    let at = usize::from(b) * 97 % data.len().max(1);
                    if let Some(byte) = data.get_mut(at) {
                        *byte ^= bit;
                    }
                }
                18 => {
                    let data = &mut shard.rows[pick % rows].data;
                    data.truncate(data.len().saturating_sub(1 + usize::from(b)));
                }
                19 => {
                    let proof = &mut shard.rows[pick % rows].proof;
                    let at = usize::from(b) % proof.len().max(1);
                    if let Some(node) = proof.get_mut(at) {
                        if let Some(byte) = node.get_mut(pick % 32) {
                            *byte ^= bit;
                        }
                    }
                }
                20 => {
                    shard.rows[pick % rows].proof.pop();
                }
                21 => {
                    let at = pick * 131 % shard.rlcs.len();
                    shard.rlcs[at] ^= bit;
                }
                22 => {
                    let keep = shard.rlcs.len().saturating_sub(1 + usize::from(b));
                    shard.rlcs.truncate(keep);
                }
                _ => shard.rows.swap(pick % rows, usize::from(b) % rows),
            }
        }
    }
    false
}

fn run(data: &[u8]) {
    let Some((&download, script)) = data.split_first() else {
        return;
    };
    let setup = setup();
    let fixture = &setup.fixture;
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("after 1970");
    let mut promise = PaymentPromise {
        chain_id: CHAIN_ID.into(),
        height: HEIGHT,
        namespace: [vec![0u8; 19], b"fibre-fuzz".to_vec()].concat(),
        blob_size: fixture.upload_size,
        blob_version: 0,
        commitment: fixture.commitment.to_vec(),
        creation_timestamp: Some(protobuf_wkt::Timestamp {
            seconds: now.as_secs() as i64,
            nanos: 0,
        }),
        signer_public_key: Some(celestia_proto::cosmos::crypto::secp256k1::PubKey {
            key: crypto::secp256k1::public_key_from_secret_key(&escrow_key(false))
                .expect("key")
                .to_vec(),
        }),
        signature: Vec::new(),
    };
    sign_promise(&mut promise, false);
    let mut request = UploadShardRequest {
        promise: Some(promise),
        shard: Some(fixture.shard.clone()),
    };
    let mut other_key = false;
    for op in script.chunks_exact(3).take(3) {
        other_key |= change(&mut request, op[0], op[1], op[2]);
    }
    if let Some(promise) = request.promise.as_mut() {
        sign_promise(promise, other_key);
    }

    let _one = setup
        .lock
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let sent = request.clone();
    let result = setup.runtime.block_on(setup.server.upload_shard(request));
    if script.len() < 3 {
        let response = result.as_ref().expect("the valid upload is refused");
        assert_eq!(response.validator_signature.len(), 64);
    }
    if result.is_ok() {
        assert!(!other_key, "accepted a promise of an unknown key");
        let promise = sent.promise.as_ref().expect("promise");
        let shard = sent
            .shard
            .as_ref()
            .expect("an upload with no shard was accepted");
        assert_eq!(promise.commitment, fixture.commitment);
        assert_eq!(promise.blob_size, fixture.upload_size);
        assert_eq!(shard.rlcs, fixture.shard.rlcs, "accepted other RLC values");
        // The same rows; a client may send them in another order.
        let sorted = |rows: &[BlobRow]| {
            let mut rows = rows.to_vec();
            rows.sort_by_key(|r| r.index);
            rows
        };
        assert_eq!(
            sorted(&shard.rows),
            sorted(&fixture.shard.rows),
            "accepted a changed shard"
        );
    }

    // A download: of the fixture's blob, or of what the input names.
    let id = if download & 1 == 0 {
        BlobId::new(0, &Commitment(fixture.commitment))
            .as_bytes()
            .to_vec()
    } else {
        script.to_vec()
    };
    let downloaded = setup.runtime.block_on(
        setup
            .server
            .download_shard(DownloadShardRequest { blob_id: id }),
    );
    if result.is_ok() && download & 1 == 0 {
        let shard = downloaded
            .expect("a download after an upload")
            .shard
            .expect("a shard");
        assert_eq!(shard.rows.len(), fixture.shard.rows.len());
        for row in &shard.rows {
            let original = fixture
                .shard
                .rows
                .iter()
                .find(|r| r.index == row.index)
                .expect("a row of the upload");
            assert_eq!(row.data, original.data, "the stored row differs");
        }
    }
}

fuzz_target!(|data: &[u8]| run(data));
