//! Light client verification of headers, commits and validator sets from
//! untrusted RPC providers (state sync uses it to get the trusted app
//! hash). `light_json` covers the JSON decoding; this target covers what
//! happens with the decoded light blocks.
//!
//! Input: `[mode, body...]`.
//!
//! - `mode` even: a protobuf [`VerifierCase`]: one trusted and one
//!   untrusted light block for `verify`, `verify_adjacent`,
//!   `verify_non_adjacent` and `verify_backwards`.
//! - `mode` odd: a protobuf [`ClientCase`]: a primary and witnesses with
//!   their chains, and the client calls to make (sequential or skipping
//!   verification, bisection, witness comparison, evidence of an attack).
//!
//! The seeds are the Go vectors of `conformance/fixtures/light`, so signed
//! chains that verify are in the corpus.
//!
//! Checked beyond "does not panic":
//! - `verify` returns what `verify_adjacent` (next height) or
//!   `verify_non_adjacent` (any other height) returns;
//! - a light block the client returns has the requested height, passes
//!   `validate_basic` and is the block the trusted store then holds.
#![no_main]

use std::collections::BTreeMap;
use std::sync::Arc;

use ctypes::proto::types as pb;
use ctypes::{Fraction, LightBlock, Time, ValidatorSet};
use libfuzzer_sys::fuzz_target;
use light::{Client, DbStore, MockProvider, Mode, Options, Provider, TrustOptions};
use prost::Message as _;

#[derive(Clone, PartialEq, prost::Message)]
struct VerifierCase {
    #[prost(message, optional, tag = "1")]
    trusted: Option<pb::LightBlock>,
    #[prost(message, optional, tag = "2")]
    untrusted: Option<pb::LightBlock>,
    #[prost(message, optional, tag = "3")]
    trusted_vals: Option<pb::ValidatorSet>,
    #[prost(int64, tag = "4")]
    trusting_period: i64,
    #[prost(int64, tag = "5")]
    now_seconds: i64,
    #[prost(int32, tag = "6")]
    now_nanos: i32,
    #[prost(int64, tag = "7")]
    max_clock_drift: i64,
    #[prost(uint64, tag = "8")]
    trust_numerator: u64,
    #[prost(uint64, tag = "9")]
    trust_denominator: u64,
}

fn time(seconds: i64, nanos: i32) -> Time {
    Time::from_unix(seconds, nanos.rem_euclid(1_000_000_000))
}

fn verifier(body: &[u8]) -> Option<()> {
    let case = VerifierCase::decode(body).ok()?;
    let trusted = LightBlock::from_proto(case.trusted.as_ref()?).ok()?;
    let untrusted = LightBlock::from_proto(case.untrusted.as_ref()?).ok()?;
    let trusted_vals = ValidatorSet::from_proto(case.trusted_vals.as_ref()?).ok()?;
    // The client only verifies against a light block of its trusted store,
    // and only stores blocks that passed `validate_basic`.
    let chain_id = trusted.header()?.chain_id.clone();
    trusted.validate_basic(&chain_id).ok()?;
    let tsh = trusted.signed_header.as_ref()?;
    let ush = untrusted.signed_header.as_ref()?;
    let (th, uh) = (tsh.header.as_ref()?, ush.header.as_ref()?);
    let uvals = untrusted.validator_set.as_ref()?;
    let now = time(case.now_seconds, case.now_nanos);
    let level = Fraction {
        numerator: case.trust_numerator,
        denominator: case.trust_denominator,
    };
    let (period, drift) = (case.trusting_period, case.max_clock_drift);

    let _ = light::header_expired(th, period, now);
    let _ = light::validate_trust_level(level);
    let _ = light::verify_backwards(uh, th);
    let adjacent = light::verify_adjacent(tsh, ush, uvals, period, now, drift);
    let non_adjacent =
        light::verify_non_adjacent(tsh, &trusted_vals, ush, uvals, period, now, drift, level);
    let either = light::verify(tsh, &trusted_vals, ush, uvals, period, now, drift, level);
    let expected = if th.height.checked_add(1) == Some(uh.height) {
        adjacent
    } else {
        non_adjacent
    };
    assert_eq!(
        either.map_err(|e| e.to_string()),
        expected.map_err(|e| e.to_string()),
        "verify and the function it should pick differ"
    );
    Some(())
}

#[derive(Clone, PartialEq, prost::Message)]
struct ProviderSpec {
    #[prost(bool, tag = "1")]
    dead: bool,
    #[prost(message, repeated, tag = "2")]
    blocks: Vec<pb::LightBlock>,
}

#[derive(Clone, PartialEq, prost::Message)]
struct Op {
    /// 0: `verify_light_block_at_height`, 1: `update`, other:
    /// `verify_header` with the primary's header of `height`.
    #[prost(uint32, tag = "1")]
    kind: u32,
    #[prost(int64, tag = "2")]
    height: i64,
    #[prost(int64, tag = "3")]
    now_seconds: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct ClientCase {
    #[prost(string, tag = "1")]
    chain_id: String,
    /// The primary, then the witnesses.
    #[prost(message, repeated, tag = "2")]
    providers: Vec<ProviderSpec>,
    #[prost(int64, tag = "3")]
    trust_period: i64,
    #[prost(int64, tag = "4")]
    trust_height: i64,
    /// Empty: the hash of the primary's header at `trust_height`.
    #[prost(bytes = "vec", tag = "5")]
    trust_hash: Vec<u8>,
    #[prost(bool, tag = "6")]
    sequential: bool,
    #[prost(uint64, tag = "7")]
    trust_numerator: u64,
    #[prost(uint64, tag = "8")]
    trust_denominator: u64,
    #[prost(uint32, tag = "9")]
    pruning_size: u32,
    #[prost(int64, tag = "10")]
    max_clock_drift: i64,
    #[prost(int64, tag = "11")]
    max_block_lag: i64,
    #[prost(message, repeated, tag = "12")]
    ops: Vec<Op>,
}

const MAX_PROVIDERS: usize = 4;
const MAX_BLOCKS: usize = 48;
const MAX_OPS: usize = 8;

fn chain(spec: &ProviderSpec) -> BTreeMap<i64, LightBlock> {
    spec.blocks
        .iter()
        .take(MAX_BLOCKS)
        .filter_map(|b| LightBlock::from_proto(b).ok())
        .filter_map(|b| Some((b.header()?.height, b)))
        .collect()
}

fn provider(chain_id: &str, spec: &ProviderSpec) -> Arc<dyn Provider> {
    if spec.dead {
        return Arc::new(light::DeadMock::new(chain_id));
    }
    let mut headers = BTreeMap::new();
    let mut vals = BTreeMap::new();
    for (height, block) in chain(spec) {
        if let (Some(header), Some(set)) = (block.signed_header, block.validator_set) {
            headers.insert(height, header);
            vals.insert(height, set);
        }
    }
    Arc::new(MockProvider::new(chain_id, headers, vals))
}

fn client(body: &[u8]) -> Option<()> {
    let case = ClientCase::decode(body).ok()?;
    let (primary_spec, witness_specs) = case.providers.split_first()?;
    let primary_chain = chain(primary_spec);
    let trust_hash = if case.trust_hash.is_empty() {
        light::lightblock_hash(primary_chain.get(&case.trust_height)?)
    } else {
        case.trust_hash.clone()
    };
    let pruning_size = u16::try_from(case.pruning_size).unwrap_or(u16::MAX);
    let options = Options {
        mode: if case.sequential {
            Mode::Sequential
        } else {
            Mode::Skipping
        },
        trust_level: if case.sequential {
            light::DEFAULT_TRUST_LEVEL
        } else {
            Fraction {
                numerator: case.trust_numerator,
                denominator: case.trust_denominator,
            }
        },
        pruning_size,
        max_clock_drift: case.max_clock_drift,
        max_block_lag: case.max_block_lag,
        // The detector waits for lagging witnesses: do not really sleep.
        sleep: Arc::new(|_| {}),
        ..Options::default()
    };
    let witnesses = witness_specs
        .iter()
        .take(MAX_PROVIDERS - 1)
        .map(|spec| provider(&case.chain_id, spec))
        .collect();
    let mut client = Client::new(
        case.chain_id.clone(),
        &TrustOptions {
            period: case.trust_period,
            height: case.trust_height,
            hash: trust_hash,
        },
        provider(&case.chain_id, primary_spec),
        witnesses,
        Box::new(DbStore::in_memory()),
        options,
    )
    .ok()?;
    for op in case.ops.iter().take(MAX_OPS) {
        let now = time(op.now_seconds, 0);
        match op.kind {
            0 => {
                if let Ok(block) = client.verify_light_block_at_height(op.height, now) {
                    assert_eq!(light::lightblock_height(&block), op.height);
                    block
                        .validate_basic(&case.chain_id)
                        .expect("a verified light block is valid");
                    match client.trusted_light_block(op.height) {
                        Ok(stored) => assert_eq!(
                            light::lightblock_hash(&stored),
                            light::lightblock_hash(&block)
                        ),
                        // Pruning keeps the newest blocks, so a block below
                        // them goes at once (as in Go).
                        Err(e) => {
                            let first = client.first_trusted_height().expect("a trusted block");
                            assert!(
                                pruning_size > 0,
                                "a verified light block is not stored: {e:?}"
                            );
                            assert!(
                                op.height < first,
                                "a verified light block is not stored: {e:?}"
                            );
                        }
                    }
                }
            }
            1 => {
                if let Ok(Some(block)) = client.update(now) {
                    block
                        .validate_basic(&case.chain_id)
                        .expect("a verified light block is valid");
                }
            }
            _ => {
                if let Some(header) = primary_chain.get(&op.height).and_then(LightBlock::header) {
                    let _ = client.verify_header(header, now);
                }
            }
        }
        let _ = client.last_trusted_height();
        let _ = client.first_trusted_height();
    }
    let _ = client.cleanup();
    Some(())
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, body)) = data.split_first() else {
        return;
    };
    if mode & 1 == 0 {
        let _ = verifier(body);
    } else {
        let _ = client(body);
    }
});
