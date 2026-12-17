//! ML-DSA-65 (FIPS 204) known-answer tests: NIST ACVP signature
//! verification vectors and CometBFT (circl) cross-implementation vectors.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use crypto::mldsa65;
use serde::Deserialize;
use std::path::PathBuf;

fn fixture_path(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../conformance/fixtures/crypto")
        .join(name)
}

fn load<T: for<'de> Deserialize<'de>>(name: &str) -> T {
    let path = fixture_path(name);
    let body =
        std::fs::read_to_string(&path).unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
    serde_json::from_str(&body).unwrap_or_else(|e| panic!("parse {}: {e}", path.display()))
}

fn array<const N: usize>(hex_str: &str) -> [u8; N] {
    let bytes = hex::decode(hex_str).expect("hex");
    bytes
        .try_into()
        .unwrap_or_else(|b: Vec<u8>| panic!("expected {N} bytes, got {}", b.len()))
}

#[derive(Deserialize)]
struct AcvpFixture {
    parameter_set: String,
    tests: Vec<AcvpTest>,
}

#[derive(Deserialize)]
struct AcvpTest {
    tc_id: u32,
    test_passed: bool,
    reason: String,
    pk: String,
    message: String,
    context: String,
    signature: String,
}

#[test]
fn sizes_match_fips_204() {
    assert_eq!(mldsa65::PUBLIC_KEY_LENGTH, 1952);
    assert_eq!(mldsa65::SIGNATURE_LENGTH, 3309);
    assert_eq!(mldsa65::SEED_LENGTH, 32);
    assert_eq!(mldsa65::ADDRESS_LENGTH, 20);
}

#[test]
fn acvp_sigver_external_pure() {
    let fixture: AcvpFixture = load("mldsa65_acvp_sigver.json");
    assert_eq!(fixture.parameter_set, "ML-DSA-65");
    assert!(fixture.tests.iter().any(|t| t.test_passed));
    assert!(fixture.tests.iter().any(|t| !t.test_passed));
    for t in &fixture.tests {
        let pk = array::<{ mldsa65::PUBLIC_KEY_LENGTH }>(&t.pk);
        let sig = array::<{ mldsa65::SIGNATURE_LENGTH }>(&t.signature);
        let msg = hex::decode(&t.message).unwrap();
        let ctx = hex::decode(&t.context).unwrap();
        assert_eq!(
            mldsa65::verify_with_context(&pk, &msg, &ctx, &sig),
            t.test_passed,
            "tcId {} ({})",
            t.tc_id,
            t.reason
        );
        if ctx.is_empty() {
            assert_eq!(mldsa65::verify(&pk, &msg, &sig), t.test_passed);
        } else if t.test_passed {
            // CometBFT signs with an empty context, so a signature made
            // under any other context must not verify.
            assert!(!mldsa65::verify(&pk, &msg, &sig), "tcId {}", t.tc_id);
        }
    }
}

#[test]
fn context_longer_than_255_bytes_is_rejected() {
    let fixture: AcvpFixture = load("mldsa65_acvp_sigver.json");
    let t = fixture.tests.iter().find(|t| t.test_passed).unwrap();
    let pk = array::<{ mldsa65::PUBLIC_KEY_LENGTH }>(&t.pk);
    let sig = array::<{ mldsa65::SIGNATURE_LENGTH }>(&t.signature);
    assert!(!mldsa65::verify_with_context(&pk, b"m", &[0; 256], &sig));
}

#[derive(Deserialize)]
struct CometFixture {
    cases: Vec<CometCase>,
}

#[derive(Deserialize)]
struct CometCase {
    label: String,
    seed_hex: String,
    public_key_hex: String,
    message_hex: String,
    signature_hex: String,
    address_hex: String,
}

#[test]
fn cometbft_circl_vectors() {
    let fixture: CometFixture = load("mldsa65.json");
    assert!(!fixture.cases.is_empty());
    for case in &fixture.cases {
        let seed = array::<{ mldsa65::SEED_LENGTH }>(&case.seed_hex);
        let pk = array::<{ mldsa65::PUBLIC_KEY_LENGTH }>(&case.public_key_hex);
        let sig = array::<{ mldsa65::SIGNATURE_LENGTH }>(&case.signature_hex);
        let address = array::<{ mldsa65::ADDRESS_LENGTH }>(&case.address_hex);
        let msg = hex::decode(&case.message_hex).unwrap();

        assert_eq!(mldsa65::public_key_from_seed(&seed), pk, "{}", case.label);
        assert_eq!(mldsa65::sign(&seed, &msg).unwrap(), sig, "{}", case.label);
        assert_eq!(mldsa65::address(&pk), address, "{}", case.label);
        assert!(mldsa65::verify(&pk, &msg, &sig), "{}", case.label);

        let mut bad_msg = msg.clone();
        bad_msg.push(0);
        assert!(!mldsa65::verify(&pk, &bad_msg, &sig), "{}", case.label);
        let mut bad_sig = sig;
        bad_sig[0] ^= 1;
        assert!(!mldsa65::verify(&pk, &msg, &bad_sig), "{}", case.label);
        let mut bad_pk = pk;
        bad_pk[100] ^= 1;
        assert!(!mldsa65::verify(&bad_pk, &msg, &sig), "{}", case.label);
    }
}

#[test]
fn malformed_signature_hint_encoding_is_rejected() {
    // An all-0xff signature has an invalid hint encoding; it must be
    // rejected, not panic.
    let fixture: CometFixture = load("mldsa65.json");
    let pk = array::<{ mldsa65::PUBLIC_KEY_LENGTH }>(&fixture.cases[0].public_key_hex);
    assert!(!mldsa65::verify(
        &pk,
        b"",
        &[0xff; mldsa65::SIGNATURE_LENGTH]
    ));
    assert!(!mldsa65::verify(&pk, b"", &[0; mldsa65::SIGNATURE_LENGTH]));
}

#[test]
fn parsed_public_key_verifies_and_compares_by_bytes() {
    let fixture: CometFixture = load("mldsa65.json");
    let case = &fixture.cases[1];
    let pk_bytes = array::<{ mldsa65::PUBLIC_KEY_LENGTH }>(&case.public_key_hex);
    let sig = array::<{ mldsa65::SIGNATURE_LENGTH }>(&case.signature_hex);
    let msg = hex::decode(&case.message_hex).unwrap();

    let pk = mldsa65::PublicKey::new(pk_bytes);
    assert_eq!(pk.as_bytes(), &pk_bytes);
    // The first call expands the key; later calls and clones reuse it.
    for _ in 0..2 {
        assert!(pk.verify(&msg, &sig));
        assert!(!pk.verify(b"other", &sig));
    }
    let copy = pk.clone();
    assert!(copy.verify(&msg, &sig));
    assert_eq!(copy, mldsa65::PublicKey::new(pk_bytes));
    let mut other = pk_bytes;
    other[0] ^= 1;
    assert_ne!(pk, mldsa65::PublicKey::new(other));
    assert!(!mldsa65::PublicKey::new(other).verify(&msg, &sig));
}
