//! Fibre server and client inputs from untrusted parties. The first byte
//! picks the input, the rest is its bytes.
//!
//! - 0: a TLS certificate with the validator identity extension, as a
//!   Fibre server presents it to a client ([`CertCase`]).
//! - 1: a certificate built here from the case's keys and times
//!   ([`BuildCase`]), then verified.
//! - 2: an `UploadShardRequest` as a client sends it: the size checks that
//!   run on the raw bytes before the message is decoded, the payment
//!   promise, the shard's shape checks.
//! - 3: RLC values and row indices.
//!
//! Checked beyond "does not panic":
//! - a certificate that verifies does not verify for another validator
//!   key or another chain;
//! - a certificate this code builds verifies inside its validity window
//!   and not for another validator or chain;
//! - the raw-bytes row and proof counts agree with the decoded message:
//!   a request that passes them is within the limits, and a request they
//!   refuse for a limit is over it.
#![no_main]

use celestia_proto::celestia::fibre::v1 as pb;
use fibre_server::codec::{CodecLimits, validate_upload_shard};
use fibre_server::params::{BlobConfig, DEFAULT_PROTOCOL_PARAMS, ProtocolParams};
use fibre_server::tlsid::{self, Ed25519ConsensusKey, Ed25519RawBytesSigner};
use fibre_server::verify::{ShardRow, ShardVerifier};
use libfuzzer_sys::fuzz_target;
use prost::Message as _;

#[derive(Clone, PartialEq, prost::Message)]
struct CertCase {
    #[prost(bytes = "vec", tag = "1")]
    cert_der: Vec<u8>,
    /// The validator's Ed25519 consensus key.
    #[prost(bytes = "vec", tag = "2")]
    consensus_key: Vec<u8>,
    #[prost(string, tag = "3")]
    chain_id: String,
    /// Unix seconds.
    #[prost(int64, tag = "4")]
    now: i64,
}

#[derive(Clone, PartialEq, prost::Message)]
struct BuildCase {
    #[prost(bytes = "vec", tag = "1")]
    consensus_seed: Vec<u8>,
    #[prost(bytes = "vec", tag = "2")]
    tls_seed: Vec<u8>,
    #[prost(string, tag = "3")]
    chain_id: String,
    #[prost(int64, tag = "4")]
    now: i64,
    #[prost(int64, tag = "5")]
    validity_secs: i64,
    #[prost(bytes = "vec", tag = "6")]
    serial: Vec<u8>,
    /// Seconds after `now` at which the certificate is verified.
    #[prost(int64, tag = "7")]
    verify_after: i64,
}

fn seed(bytes: &[u8]) -> [u8; 32] {
    let mut seed = [0x42; 32];
    for (to, from) in seed.iter_mut().zip(bytes) {
        *to = *from;
    }
    seed
}

fn other_chain(chain_id: &str) -> String {
    format!("{chain_id}-other")
}

fn cert_case(body: &[u8]) -> Option<()> {
    let case = CertCase::decode(body).ok()?;
    let key = Ed25519ConsensusKey(seed(&case.consensus_key));
    let _ = tlsid::verify_peer(&[], &key, &case.chain_id, case.now);
    if tlsid::verify_cert(&case.cert_der, &key, &case.chain_id, case.now).is_ok() {
        let mut other = key;
        other.0[0] ^= 1;
        assert!(
            tlsid::verify_cert(&case.cert_der, &other, &case.chain_id, case.now).is_err(),
            "certificate verifies for another validator key"
        );
        assert!(
            tlsid::verify_cert(&case.cert_der, &key, &other_chain(&case.chain_id), case.now)
                .is_err(),
            "certificate verifies for another chain"
        );
    }
    Some(())
}

fn build_case(body: &[u8]) -> Option<()> {
    let case = BuildCase::decode(body).ok()?;
    let signer = Ed25519RawBytesSigner::from_seed(&seed(&case.consensus_seed));
    let key = Ed25519ConsensusKey(signer.public_key());
    // Real certificates are issued at the current time for a year.
    let now = case.now.clamp(0, 4_000_000_000);
    let validity = case.validity_secs.clamp(1, tlsid::CERT_VALIDITY_SECS);
    let cert = tlsid::build_server_cert_with(
        &signer,
        &case.chain_id,
        now,
        validity,
        &seed(&case.tls_seed),
        &case.serial,
    )
    .ok()?;
    let at = now + case.verify_after.rem_euclid(validity);
    tlsid::verify_cert(&cert.cert_der, &key, &case.chain_id, at)
        .expect("a certificate built here verifies inside its window");
    assert!(
        tlsid::verify_cert(
            &cert.cert_der,
            &key,
            &case.chain_id,
            cert.not_after + tlsid::CLOCK_SKEW_SECS + 1
        )
        .is_err(),
        "certificate verifies after it expired"
    );
    let mut other = key;
    other.0[31] ^= 0x40;
    assert!(tlsid::verify_cert(&cert.cert_der, &other, &case.chain_id, at).is_err());
    assert!(tlsid::verify_cert(&cert.cert_der, &key, &other_chain(&case.chain_id), at).is_err());
    Some(())
}

/// Small limits, so that the fuzzer reaches them.
const LIMITS: CodecLimits = CodecLimits {
    max_shard_rows: 6,
    max_proof_segments: 4,
};

fn upload(body: &[u8]) {
    let checked = validate_upload_shard(body, &LIMITS);
    let Ok(request) = pb::UploadShardRequest::decode(body) else {
        return;
    };
    let rows = request.shard.as_ref().map_or(&[][..], |s| &s.rows);
    let within = rows.len() <= LIMITS.max_shard_rows
        && rows
            .iter()
            .all(|row| row.proof.len() <= LIMITS.max_proof_segments);
    match &checked {
        Ok(()) => assert!(
            within,
            "the raw-bytes check passed a request over the limits"
        ),
        Err(e) if e.limit => assert!(!within, "the raw-bytes check refused: {}", e.message),
        Err(_) => {}
    }
    if let Some(promise) = &request.promise {
        let _ = x_fibre::promise::from_proto_check(promise);
        let _ = x_fibre::promise::validate(promise);
        let _ = x_fibre::promise::sign_bytes(promise);
        let _ = x_fibre::promise::promise_hash(promise);
    }
    if let Some(shard) = &request.shard {
        let rows: Vec<ShardRow<'_>> = shard
            .rows
            .iter()
            .map(|row| ShardRow {
                index: row.index,
                data: &row.data,
                proof: &row.proof,
            })
            .collect();
        let size = request.promise.as_ref().map_or(0, |p| p.blob_size);
        // The real configuration wants 65 536 bytes of RLC values, more
        // than an input holds. A configuration of four rows (64 bytes of
        // RLC values, proofs of four nodes) lets inputs pass the shape
        // check and reach the proof code.
        for config in [BlobConfig::default_v0(), small_config()] {
            let verifier = ShardVerifier::new(&config).with_merkle_workers(1);
            if let Ok(rlcs) = verifier.check_shape(size, &rows, &shard.rlcs) {
                // The proofs of a few small rows are cheap to check.
                if rows.len() <= 8 && rows.iter().all(|row| row.data.len() <= 4096) {
                    let _ = fibre_server::verify::verify_row_proofs(
                        config.original_rows,
                        config.parity_rows,
                        &[7; 32],
                        &rows,
                        &rlcs,
                        1,
                    );
                }
            }
        }
    }
}

fn small_config() -> BlobConfig {
    BlobConfig::from_params(
        0,
        ProtocolParams {
            rows: 4,
            max_blob_size: 1 << 16,
            ..DEFAULT_PROTOCOL_PARAMS
        },
    )
    .expect("version 0")
}

fn values(body: &[u8]) {
    let _ = fibre_server::verify::unmarshal_rlcs(body);
    let split = body.len() / 2;
    let indices = |bytes: &[u8]| -> Vec<u32> { bytes.iter().map(|b| u32::from(*b)).collect() };
    let _ =
        fibre_server::assignment::verify_rows(&indices(&body[..split]), &indices(&body[split..]));
}

fuzz_target!(|data: &[u8]| {
    let Some((&which, body)) = data.split_first() else {
        return;
    };
    match which % 4 {
        0 => {
            let _ = cert_case(body);
        }
        1 => {
            let _ = build_case(body);
        }
        2 => upload(body),
        _ => values(body),
    }
});
