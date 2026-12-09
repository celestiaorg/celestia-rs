//! Evidence of misbehaviour, as a peer gossips it on the evidence channel
//! or a proposer puts it in a block: decoding, `ValidateBasic` and
//! verification against the node's state, block store and validator sets
//! (CometBFT `evidence.Pool.CheckEvidence`).
//!
//! Input: a protobuf [`Case`]: the evidence list bytes and the node's
//! side (state values, headers, commits and validator sets by height), in
//! the layout of `conformance/fixtures/evidence/vectors.json`. The seeds are
//! those vectors, so signed evidence that verifies is in the corpus.
//!
//! Checked beyond "does not panic":
//! - evidence that decodes re-encodes to an equal value with the same hash;
//! - duplicate-vote evidence that `verify` accepts also passes
//!   `verify_duplicate_vote` with the validator set of its height.
#![no_main]

use std::collections::HashMap;

use ctypes::proto::types as pb;
use ctypes::{BlockMeta, Commit, Evidence, Header, SignedHeader, Time, ValidatorSet};
use evidence::verify::{BlockSource, ValidatorSource, verify};
use libfuzzer_sys::fuzz_target;
use prost::Message as _;

#[derive(Clone, PartialEq, prost::Message)]
struct HeaderEntry {
    #[prost(int64, tag = "1")]
    height: i64,
    #[prost(message, optional, tag = "2")]
    header: Option<pb::Header>,
    #[prost(message, optional, tag = "3")]
    commit: Option<pb::Commit>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ValsEntry {
    #[prost(int64, tag = "1")]
    height: i64,
    #[prost(message, optional, tag = "2")]
    vals: Option<pb::ValidatorSet>,
}

/// One evidence message and the node that receives it.
#[derive(Clone, PartialEq, prost::Message)]
struct Case {
    /// `tendermint.types.EvidenceList`, as on the evidence channel.
    #[prost(bytes = "vec", tag = "1")]
    evidence: Vec<u8>,
    #[prost(message, repeated, tag = "2")]
    headers: Vec<HeaderEntry>,
    #[prost(message, repeated, tag = "3")]
    vals: Vec<ValsEntry>,
    #[prost(int64, tag = "4")]
    last_block_height: i64,
    #[prost(int64, tag = "5")]
    last_block_time_unix_ns: i64,
    #[prost(int64, tag = "6")]
    max_age_num_blocks: i64,
    #[prost(int64, tag = "7")]
    max_age_duration_ns: i64,
    #[prost(int64, tag = "8")]
    store_height: i64,
    #[prost(string, tag = "9")]
    chain_id: String,
}

#[derive(Default)]
struct Store {
    metas: HashMap<i64, BlockMeta>,
    commits: HashMap<i64, Commit>,
    height: i64,
    vals: HashMap<i64, ValidatorSet>,
}

impl BlockSource for Store {
    fn load_block_meta(&self, height: i64) -> Option<BlockMeta> {
        self.metas.get(&height).cloned()
    }
    fn load_block_commit(&self, height: i64) -> Option<Commit> {
        self.commits.get(&height).cloned()
    }
    fn height(&self) -> i64 {
        self.height
    }
}

impl ValidatorSource for Store {
    fn load_validators(&self, height: i64) -> Result<ValidatorSet, String> {
        self.vals
            .get(&height)
            .cloned()
            .ok_or_else(|| format!("could not find validator set for height #{height}"))
    }
}

/// The node's own data: what its stores hold was validated when it was
/// written, so entries that do not decode are left out.
fn store(case: &Case) -> Store {
    let mut store = Store {
        height: case.store_height,
        ..Store::default()
    };
    for entry in &case.headers {
        let Some(Ok(header)) = entry.header.as_ref().map(Header::from_proto) else {
            continue;
        };
        if header.height != entry.height || header.validate_basic().is_err() {
            continue;
        }
        store.metas.insert(
            entry.height,
            BlockMeta {
                header,
                ..BlockMeta::default()
            },
        );
        if let Some(Ok(commit)) = entry.commit.as_ref().map(Commit::from_proto)
            && commit.height == entry.height
        {
            store.commits.insert(entry.height, commit);
        }
    }
    for entry in &case.vals {
        if let Some(Ok(vals)) = entry.vals.as_ref().map(ValidatorSet::from_proto) {
            store.vals.insert(entry.height, vals);
        }
    }
    store
}

fn state(case: &Case) -> nodestore::State {
    let mut params = ctypes::ConsensusParams::default_params();
    params.evidence.max_age_num_blocks = case.max_age_num_blocks;
    params.evidence.max_age_duration = case.max_age_duration_ns;
    let ns = case.last_block_time_unix_ns;
    nodestore::State {
        version: ctypes::Consensus::default(),
        software: String::new(),
        chain_id: case.chain_id.clone(),
        initial_height: 1,
        last_block_height: case.last_block_height,
        last_block_id: ctypes::BlockId::default(),
        last_block_time: Time::from_unix(
            ns.div_euclid(1_000_000_000),
            i32::try_from(ns.rem_euclid(1_000_000_000)).expect("below 1e9"),
        ),
        next_validators: ValidatorSet::default(),
        validators: ValidatorSet::default(),
        last_validators: ValidatorSet::default(),
        last_height_validators_changed: 0,
        consensus_params: params,
        last_height_consensus_params_changed: 0,
        last_results_hash: Vec::new(),
        app_hash: Vec::new(),
        timeouts: nodestore::Timeouts::default(),
    }
}

fn check_reencode(ev: &Evidence) {
    let hash = ev.hash();
    let _ = ev.abci();
    let _ = ev.bytes();
    let _ = ev.time();
    let proto = ev.to_proto().expect("decoded evidence encodes");
    let again = Evidence::from_proto(&proto).expect("encoded evidence decodes");
    assert_eq!(&again, ev, "evidence changed in an encode / decode");
    assert_eq!(again.hash(), hash);
}

fuzz_target!(|data: &[u8]| {
    let Ok(case) = Case::decode(data) else {
        return;
    };
    let Ok(list) = pb::EvidenceList::decode(case.evidence.as_slice()) else {
        return;
    };
    let Ok(list) = evidence::reactor::evidence_list_from_proto(&list) else {
        return;
    };
    let _ = ctypes::evidence::evidence_list_hash(&list);
    let state = state(&case);
    let store = store(&case);
    for ev in &list {
        check_reencode(ev);
        let verified = verify(&state, ev, &store, &store).is_ok();
        match ev {
            Evidence::DuplicateVote(dve) => {
                if let Some(vals) = store.vals.get(&dve.height()) {
                    let direct = evidence::verify_duplicate_vote(dve, &case.chain_id, vals);
                    assert!(
                        !verified || direct.is_ok(),
                        "verify accepted what verify_duplicate_vote rejects: {direct:?}"
                    );
                }
            }
            Evidence::LightClientAttack(lca) => {
                // The pure check, with every stored header as the common
                // and the trusted header.
                for (height, meta) in &store.metas {
                    let Some(commit) = store.commits.get(height) else {
                        continue;
                    };
                    let Some(vals) = store.vals.get(height) else {
                        continue;
                    };
                    let signed = SignedHeader {
                        header: Some(meta.header.clone()),
                        commit: Some(commit.clone()),
                    };
                    let _ = evidence::verify_light_client_attack(
                        lca,
                        &signed,
                        &signed,
                        vals,
                        state.last_block_time,
                        state.consensus_params.evidence.max_age_duration,
                    );
                    let _ = lca.get_byzantine_validators(vals, &signed);
                    let _ = evidence::verify::validate_abci_evidence(lca, vals, &signed);
                    let _ = lca.conflicting_header_is_invalid(&meta.header);
                }
            }
        }
    }
});
