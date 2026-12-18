//! The light-client state provider. A node that state-syncs takes the
//! app hash, the validator sets and the consensus params for the
//! snapshot height from here, so everything must come from headers that
//! the light client verified from the operator's trust root.
//!
//! The tests build a chain of signed headers with three validators and
//! serve it (or a forged version) through mock providers.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use celestia_core_proto::tendermint::abci;
use celestia_core_proto::tendermint::statesync as pbss;
use ctypes::light::SignedHeader;
use ctypes::{
    BLOCK_ID_FLAG_COMMIT, BlockId, Commit, CommitSig, ConsensusParams, Header, LightBlock,
    PartSetHeader, PubKey, Time, Validator, ValidatorSet, Vote,
};
use light::{MockProvider, Provider, TrustOptions};
use statesync::messages::{Msg, validate_msg};
use statesync::snapshots::MAX_SNAPSHOT_HEIGHT;
use statesync::syncer::{Config, SyncError, Syncer};
use statesync::{
    AppConn, LightClientStateProvider, ParamsSource, PeerHandle, PeerRef, Snapshot, StateProvider,
};

const CHAIN: &str = "sp-chain";
const T0: i64 = 1_800_000_000;
const HEIGHTS: i64 = 12;
const WEEK_NS: i64 = 7 * 24 * 3600 * 1_000_000_000;
/// The snapshot height of the tests.
const SNAPSHOT: u64 = 5;

fn now() -> Time {
    Time::from_unix(T0 + 1000, 0)
}

fn long_after() -> Time {
    Time::from_unix(T0 + 30 * 24 * 3600, 0)
}

type Key = crypto::ed25519::PrivateKeyBytes;

fn keys() -> Vec<Key> {
    (1..=3u8)
        .map(|i| crypto::ed25519::private_key_from_seed(&[i; 32]))
        .collect()
}

fn pub_key(k: &Key) -> PubKey {
    PubKey::Ed25519(crypto::ed25519::public_key_from_private_key(k).unwrap())
}

fn validators() -> ValidatorSet {
    let vals: Vec<Validator> = keys()
        .iter()
        .map(|k| Validator::new(pub_key(k), 10))
        .collect();
    ValidatorSet::new(&vals).unwrap()
}

fn params() -> ConsensusParams {
    ConsensusParams::default_params()
}

/// The commit of all validators for `header`.
fn commit_for(header: &Header) -> Commit {
    let vals = validators();
    let block_id = BlockId {
        hash: header.hash().unwrap(),
        part_set_header: PartSetHeader {
            total: 1,
            hash: vec![u8::try_from(header.height).unwrap(); 32],
        },
    };
    let signatures = vals
        .validators
        .iter()
        .enumerate()
        .map(|(i, v)| {
            let key = keys()
                .into_iter()
                .find(|k| pub_key(k).address() == v.address)
                .unwrap();
            let vote = Vote {
                vote_type: ctypes::vote::PRECOMMIT_TYPE,
                height: header.height,
                round: 0,
                block_id: block_id.clone(),
                timestamp: Time::from_unix(header.time.seconds + 1, 0),
                validator_address: v.address.clone(),
                validator_index: i32::try_from(i).unwrap(),
                ..Default::default()
            };
            let bytes = ctypes::canonical::vote_sign_bytes(CHAIN, &vote.to_proto()).unwrap();
            CommitSig {
                block_id_flag: BLOCK_ID_FLAG_COMMIT,
                validator_address: v.address.clone(),
                timestamp: vote.timestamp,
                signature: crypto::ed25519::sign(&key, &bytes).unwrap().to_vec(),
            }
        })
        .collect();
    Commit {
        height: header.height,
        round: 0,
        block_id,
        signatures,
    }
}

/// A chain of `HEIGHTS` light blocks. `change` edits a header before it
/// is hashed; `sign` says whether the validators sign the changed header
/// (a fork that they signed) or the commit of the honest header stays.
fn chain(change: impl Fn(&mut Header), sign: bool) -> BTreeMap<i64, LightBlock> {
    let vals = validators();
    let mut blocks = BTreeMap::new();
    let mut last_block_id = BlockId::default();
    let mut last_commit_hash = Vec::new();
    for height in 1..=HEIGHTS {
        let mark = u8::try_from(height).unwrap();
        let honest = Header {
            version: ctypes::Consensus {
                block: ctypes::header::BLOCK_PROTOCOL,
                app: 10,
            },
            chain_id: CHAIN.into(),
            height,
            time: Time::from_unix(T0 + height, 0),
            last_block_id: last_block_id.clone(),
            last_commit_hash: last_commit_hash.clone(),
            data_hash: vec![mark; 32],
            validators_hash: vals.hash(),
            next_validators_hash: vals.hash(),
            consensus_hash: params().hash(),
            app_hash: vec![0xa0 + mark; 32],
            last_results_hash: vec![0x50 + mark; 32],
            evidence_hash: vec![0; 32],
            proposer_address: vals.validators[0].address.clone(),
        };
        let honest_commit = commit_for(&honest);
        let mut header = honest.clone();
        change(&mut header);
        let commit = if sign {
            commit_for(&header)
        } else {
            honest_commit.clone()
        };
        // The honest chain goes on below the changed header.
        last_block_id = honest_commit.block_id.clone();
        last_commit_hash = honest_commit.hash();
        blocks.insert(
            height,
            LightBlock {
                signed_header: Some(SignedHeader {
                    header: Some(header),
                    commit: Some(commit),
                }),
                validator_set: Some(vals.clone()),
            },
        );
    }
    blocks
}

fn honest_chain() -> BTreeMap<i64, LightBlock> {
    chain(|_| {}, false)
}

fn provider(blocks: &BTreeMap<i64, LightBlock>) -> Arc<MockProvider> {
    let headers = blocks
        .iter()
        .map(|(h, b)| (*h, b.signed_header.clone().unwrap()))
        .collect();
    let vals = blocks
        .iter()
        .map(|(h, b)| (*h, b.validator_set.clone().unwrap()))
        .collect();
    Arc::new(MockProvider::new(CHAIN, headers, vals))
}

/// What the primary's RPC answers for the consensus params.
#[derive(Clone)]
struct RpcAnswer {
    params: ConsensusParams,
    /// Added to the height in the answer.
    height_shift: i64,
    error: Option<String>,
}

impl RpcAnswer {
    fn honest() -> Self {
        Self {
            params: params(),
            height_shift: 0,
            error: None,
        }
    }
}

impl ParamsSource for RpcAnswer {
    fn consensus_params(&self, height: i64) -> Result<(i64, ConsensusParams), String> {
        match &self.error {
            Some(e) => Err(e.clone()),
            None => Ok((height + self.height_shift, self.params.clone())),
        }
    }
}

fn header_of(blocks: &BTreeMap<i64, LightBlock>, height: i64) -> Header {
    blocks[&height].header().unwrap().clone()
}

fn commit_of(blocks: &BTreeMap<i64, LightBlock>, height: i64) -> Commit {
    blocks[&height]
        .signed_header
        .as_ref()
        .unwrap()
        .commit
        .clone()
        .unwrap()
}

/// A state provider with the trust root at height 2 of the honest chain.
fn state_provider(
    primary: &Arc<MockProvider>,
    witness: &Arc<MockProvider>,
    params: RpcAnswer,
) -> light::Result<LightClientStateProvider> {
    state_provider_of(&[primary.clone(), witness.clone()], &params)
}

/// The first provider is the primary, the others are witnesses.
fn state_provider_of(
    providers: &[Arc<MockProvider>],
    params: &RpcAnswer,
) -> light::Result<LightClientStateProvider> {
    let root = header_of(&honest_chain(), 2);
    let pairs: Vec<(Arc<dyn Provider>, Arc<dyn ParamsSource>)> = providers
        .iter()
        .map(|p| {
            (
                p.clone() as Arc<dyn Provider>,
                Arc::new(params.clone()) as Arc<dyn ParamsSource>,
            )
        })
        .collect();
    LightClientStateProvider::with_providers(
        CHAIN,
        ctypes::Consensus {
            block: ctypes::header::BLOCK_PROTOCOL,
            app: 10,
        },
        1,
        pairs,
        &TrustOptions {
            period: WEEK_NS,
            height: 2,
            hash: root.hash().unwrap(),
        },
        light::Options::default(),
    )
    .map(|sp| sp.with_clock(now))
}

/// With honest providers: the app hash of the snapshot height is in the
/// next header, and the state is built from the three headers around it.
#[test]
fn state_for_a_snapshot_comes_from_verified_headers() {
    let blocks = honest_chain();
    let sp = state_provider(&provider(&blocks), &provider(&blocks), RpcAnswer::honest()).unwrap();
    assert_eq!(sp.minimum_snapshot_height(), 2);
    let h = i64::try_from(SNAPSHOT).unwrap();

    assert_eq!(
        sp.app_hash(SNAPSHOT).unwrap(),
        header_of(&blocks, h + 1).app_hash
    );
    assert_eq!(sp.commit(SNAPSHOT).unwrap(), commit_of(&blocks, h));

    let state = sp.state(SNAPSHOT).unwrap();
    let next = header_of(&blocks, h + 1);
    assert_eq!(state.chain_id, CHAIN);
    assert_eq!(state.initial_height, 1);
    assert_eq!(state.version, next.version);
    assert_eq!(state.last_block_height, h);
    assert_eq!(state.last_block_time, header_of(&blocks, h).time);
    assert_eq!(state.last_block_id, commit_of(&blocks, h).block_id);
    assert_eq!(state.app_hash, next.app_hash);
    assert_eq!(state.last_results_hash, next.last_results_hash);
    for set in [
        &state.last_validators,
        &state.validators,
        &state.next_validators,
    ] {
        assert_eq!(set.hash(), validators().hash());
    }
    assert_eq!(state.consensus_params, params());
    assert_eq!(state.last_height_consensus_params_changed, h + 1);
    assert_eq!(state.last_height_validators_changed, h + 2);

    // The commit that a node saved for the snapshot height must be the
    // one the next header points to.
    sp.verify_commit_link(&commit_of(&blocks, h)).unwrap();
    let mut other_block = commit_of(&blocks, h);
    other_block.block_id.hash = vec![9; 32];
    assert_eq!(
        sp.verify_commit_link(&other_block).unwrap_err().to_string(),
        "commit does not match the successor header"
    );
    let mut fewer_signatures = commit_of(&blocks, h);
    fewer_signatures.signatures[0] = CommitSig::absent();
    assert_eq!(
        sp.verify_commit_link(&fewer_signatures)
            .unwrap_err()
            .to_string(),
        "commit does not match the successor header"
    );
    // A height whose successor the light client did not verify.
    assert!(sp.verify_commit_link(&commit_of(&blocks, 9)).is_err());
}

/// The primary changes the app hash of the header after the snapshot
/// height. It cannot sign the changed header, so the header does not
/// verify and the primary is dropped. With two honest witnesses the node
/// gets the true app hash and state. With one, nothing is left to
/// compare the new primary with, and the node gets no app hash. With no
/// honest provider it gets none either.
#[test]
fn a_forged_header_without_signatures_gives_no_app_hash() {
    let honest = honest_chain();
    let h = i64::try_from(SNAPSHOT).unwrap();
    let forged = chain(
        |header| {
            if header.height == h + 1 {
                header.app_hash = vec![0xee; 32];
            }
        },
        false,
    );
    assert_ne!(
        header_of(&forged, h + 1).app_hash,
        header_of(&honest, h + 1).app_hash
    );

    let sp = state_provider_of(
        &[provider(&forged), provider(&honest), provider(&honest)],
        &RpcAnswer::honest(),
    )
    .unwrap();
    assert_eq!(
        sp.app_hash(SNAPSHOT).unwrap(),
        header_of(&honest, h + 1).app_hash
    );
    let state = sp.state(SNAPSHOT).unwrap();
    assert_eq!(state.app_hash, header_of(&honest, h + 1).app_hash);

    let sp = state_provider(&provider(&forged), &provider(&honest), RpcAnswer::honest()).unwrap();
    assert!(matches!(
        sp.app_hash(SNAPSHOT),
        Err(light::Error::NoWitnesses)
    ));

    let sp = state_provider(&provider(&forged), &provider(&forged), RpcAnswer::honest()).unwrap();
    assert!(sp.app_hash(SNAPSHOT).is_err());
    assert!(sp.state(SNAPSHOT).is_err());
}

/// The validators sign a second header for one height (a fork). The
/// primary serves the fork and the witness the other header: the light
/// client sees the conflict, gives no app hash, and reports evidence.
#[test]
fn a_fork_that_the_validators_signed_is_detected_by_the_witness() {
    let honest = honest_chain();
    let h = i64::try_from(SNAPSHOT).unwrap();
    let fork = chain(
        |header| {
            if header.height == h + 1 {
                header.app_hash = vec![0xee; 32];
            }
        },
        true,
    );
    let (primary, witness) = (provider(&fork), provider(&honest));
    let sp = state_provider(&primary, &witness, RpcAnswer::honest()).unwrap();
    let err = sp.app_hash(SNAPSHOT).unwrap_err();
    assert!(
        err.to_string().contains("attempted attack"),
        "unexpected error: {err}"
    );
    assert!(
        !primary.reported_evidence().is_empty() || !witness.reported_evidence().is_empty(),
        "evidence of the fork is reported"
    );
}

/// Consensus params come from the primary's RPC, not from a header. They
/// are used only if their hash is the consensus hash of the verified
/// header of that height.
#[test]
fn consensus_params_must_hash_to_the_verified_header() {
    let blocks = honest_chain();
    let h = i64::try_from(SNAPSHOT).unwrap();
    let with = |p: RpcAnswer| state_provider(&provider(&blocks), &provider(&blocks), p).unwrap();

    let mut bigger_blocks = RpcAnswer::honest();
    bigger_blocks.params.block.max_bytes += 1;
    let err = with(bigger_blocks).state(SNAPSHOT).unwrap_err().to_string();
    assert!(
        err.starts_with(&format!(
            "unable to fetch consensus parameters for height {}: params hash ",
            h + 1
        )),
        "{err}"
    );
    assert!(err.contains(" does not match trusted hash "), "{err}");

    let mut other_height = RpcAnswer::honest();
    other_height.height_shift = 1;
    let err = with(other_height).state(SNAPSHOT).unwrap_err().to_string();
    assert!(
        err.ends_with(&format!(
            "params height {} does not match requested height {}",
            h + 2,
            h + 1
        )),
        "{err}"
    );

    let mut zero_height = RpcAnswer::honest();
    zero_height.height_shift = -(h + 1);
    let err = with(zero_height).state(SNAPSHOT).unwrap_err().to_string();
    assert!(err.ends_with("negative or zero height"), "{err}");

    let mut down = RpcAnswer::honest();
    down.error = Some("rpc is down".into());
    let err = with(down.clone()).state(SNAPSHOT).unwrap_err().to_string();
    assert!(err.ends_with("rpc is down"), "{err}");
    // The app hash does not need the params.
    assert_eq!(
        with(down).app_hash(SNAPSHOT).unwrap(),
        header_of(&blocks, h + 1).app_hash
    );
}

/// The trust root is the operator's choice. A provider whose chain does
/// not have that header at that height is refused at once, and a trust
/// root older than the trusting period verifies nothing.
#[test]
fn the_trust_root_must_match_and_must_not_be_expired() {
    let blocks = honest_chain();
    let other_chain = chain(|header| header.data_hash = vec![0x77; 32], true);
    assert_ne!(
        header_of(&other_chain, 2).hash(),
        header_of(&blocks, 2).hash()
    );
    let err = state_provider(
        &provider(&other_chain),
        &provider(&other_chain),
        RpcAnswer::honest(),
    )
    .unwrap_err()
    .to_string();
    assert!(err.starts_with("expected header's hash "), "{err}");

    let sp = state_provider(&provider(&blocks), &provider(&blocks), RpcAnswer::honest())
        .unwrap()
        .with_clock(long_after);
    assert!(sp.app_hash(SNAPSHOT).is_err());
    assert!(sp.state(SNAPSHOT).is_err());

    // One provider is not enough: there is no witness to compare with.
    let only: Vec<(Arc<dyn Provider>, Arc<dyn ParamsSource>)> =
        vec![(provider(&blocks), Arc::new(RpcAnswer::honest()))];
    let root = header_of(&blocks, 2);
    assert!(
        LightClientStateProvider::with_providers(
            CHAIN,
            ctypes::Consensus {
                block: ctypes::header::BLOCK_PROTOCOL,
                app: 10,
            },
            1,
            only,
            &TrustOptions {
                period: WEEK_NS,
                height: 2,
                hash: root.hash().unwrap(),
            },
            light::Options::default(),
        )
        .is_err()
    );
}

/// The heights above [`MAX_SNAPSHOT_HEIGHT`] that the tests use.
const TOO_HIGH: [u64; 3] = [u64::MAX, i64::MAX as u64, i64::MAX as u64 - 1];

/// A snapshot height whose successor heights do not fit a block height
/// gives an error from every state provider call, as in Go, where the
/// wrapped height fails in the light client.
#[test]
fn a_snapshot_height_without_valid_successors_is_an_error() {
    let blocks = honest_chain();
    for height in TOO_HIGH {
        let sp =
            state_provider(&provider(&blocks), &provider(&blocks), RpcAnswer::honest()).unwrap();
        assert!(sp.app_hash(height).is_err(), "app_hash({height})");
        assert!(sp.state(height).is_err(), "state({height})");
    }
    // A height that is not a block height at all has no commit either.
    let sp = state_provider(&provider(&blocks), &provider(&blocks), RpcAnswer::honest()).unwrap();
    for height in [u64::MAX, i64::MAX as u64 + 1] {
        let err = sp.commit(height).unwrap_err();
        assert!(err.to_string().contains("out of range"), "{err}");
    }
    // The provider still works for a real height afterwards.
    assert_eq!(
        sp.app_hash(SNAPSHOT).unwrap(),
        header_of(&blocks, i64::try_from(SNAPSHOT).unwrap() + 1).app_hash
    );
}

/// An app that fails every call that a rejected snapshot must not reach.
struct NoApp;

impl AppConn for NoApp {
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
        _: abci::RequestOfferSnapshot,
    ) -> Result<abci::ResponseOfferSnapshot, String> {
        Err("not reached".into())
    }
    fn apply_snapshot_chunk(
        &self,
        _: abci::RequestApplySnapshotChunk,
    ) -> Result<abci::ResponseApplySnapshotChunk, String> {
        Err("not reached".into())
    }
    fn info(&self, _: abci::RequestInfo) -> Result<abci::ResponseInfo, String> {
        Err("not reached".into())
    }
}

struct OfferingPeer(Mutex<Vec<(u8, Vec<u8>)>>);

impl PeerHandle for OfferingPeer {
    fn id(&self) -> String {
        "offering".into()
    }
    fn send(&self, ch: u8, msg: Vec<u8>) -> bool {
        self.0.lock().unwrap().push((ch, msg));
        true
    }
}

/// A syncer over the real light-client state provider.
fn syncer() -> Syncer {
    let blocks = honest_chain();
    let sp = state_provider(&provider(&blocks), &provider(&blocks), RpcAnswer::honest()).unwrap();
    Syncer::new(
        Config {
            temp_dir: tempfile::tempdir().unwrap().keep(),
            ..Config::default()
        },
        Arc::new(NoApp),
        Arc::new(sp),
    )
}

/// What the reactor does with a snapshot offer from a peer: decode,
/// `validate_msg`, `Syncer::add_snapshot`. Returns whether the pool took
/// the offer.
fn deliver_offer(syncer: &Syncer, height: u64) -> bool {
    let wire = Msg::SnapshotsResponse(pbss::SnapshotsResponse {
        height,
        format: 3,
        chunks: 1,
        hash: vec![0xee; 32],
        metadata: Vec::new(),
    })
    .encode();
    let msg = Msg::decode(&wire).unwrap();
    // Go's `validateMsg` has no upper limit for the height, so the peer
    // is not stopped for the message.
    validate_msg(&msg, Config::default().max_snapshot_chunks).unwrap();
    let Msg::SnapshotsResponse(m) = msg else {
        panic!("not a snapshot offer")
    };
    let peer: PeerRef = Arc::new(OfferingPeer(Mutex::new(Vec::new())));
    syncer.add_snapshot(
        &peer,
        Snapshot {
            height: m.height,
            format: m.format,
            chunks: m.chunks,
            hash: m.hash,
            metadata: m.metadata,
            ..Snapshot::default()
        },
    )
}

/// A peer's offer above the largest usable snapshot height does not
/// enter the pool, and state sync goes on without it.
#[test]
fn an_offer_above_the_largest_snapshot_height_is_not_tried() {
    for height in TOO_HIGH {
        let s = syncer();
        assert!(!deliver_offer(&s, height), "offer at {height}");
        assert!(s.snapshots().best().is_none());
        // An honest offer from the same sync is still the one to restore.
        assert!(deliver_offer(&s, SNAPSHOT));
        assert_eq!(s.snapshots().best().map(|b| b.height), Some(SNAPSHOT));
        s.snapshots().reject(&s.snapshots().best().unwrap());
        assert_eq!(
            s.sync_any(Duration::ZERO, &|| {}).err(),
            Some(SyncError::NoSnapshots)
        );
    }
}

/// The largest usable height is an ordinary offer: the light client
/// cannot verify it, so the snapshot is rejected and sync continues.
#[test]
fn an_offer_at_the_largest_snapshot_height_is_rejected_by_verification() {
    let s = syncer();
    assert!(deliver_offer(&s, MAX_SNAPSHOT_HEIGHT));
    assert_eq!(
        s.snapshots().best().map(|b| b.height),
        Some(MAX_SNAPSHOT_HEIGHT)
    );
    assert_eq!(
        s.sync_any(Duration::ZERO, &|| {}).err(),
        Some(SyncError::NoSnapshots)
    );
    assert!(s.snapshots().best().is_none());
}
