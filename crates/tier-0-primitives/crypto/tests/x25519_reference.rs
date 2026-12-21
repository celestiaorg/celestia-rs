//! Evidence that `crypto::x25519` gives the answers of the code it
//! replaced (x25519-dalek 2) and of the code celestia-core runs (Go's
//! `curve25519.X25519`):
//!
//! - RFC 7748 vectors, including the iterated test (1 and 1000 rounds;
//!   1 000 000 with `--ignored`);
//! - all 518 Project Wycheproof vectors
//!   (`conformance/fixtures/crypto/wycheproof-x25519.json`): twist points,
//!   non-canonical and low-order public keys, edge-case scalars;
//! - Go's answers (`conformance/fixtures/crypto/x25519.json`, regenerated
//!   and checked by `conformance/fuzzoracle/v10`), refusals included;
//! - property tests against x25519-dalek 2 over random inputs mixed with
//!   every low-order point and every non-canonical `u`.
//!
//! Every vector is also run through x25519-dalek 2, so a vector that the
//! old crate failed would show here too.

#![expect(
    clippy::unwrap_used,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::path::PathBuf;

use crypto::x25519::{self, LowOrderPoint, SecretKey};
use proptest::prelude::*;
use serde::Deserialize;

fn fixture(name: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../conformance/fixtures/crypto")
        .join(name);
    std::fs::read_to_string(&path).unwrap()
}

fn array(h: &str) -> [u8; 32] {
    hex::decode(h).unwrap().try_into().unwrap()
}

/// x25519-dalek 2's answer: the raw value and whether it was contributory.
fn reference(scalar: [u8; 32], u: [u8; 32]) -> ([u8; 32], bool) {
    let secret = x25519_dalek::StaticSecret::from(scalar);
    let shared = secret.diffie_hellman(&x25519_dalek::PublicKey::from(u));
    assert_eq!(shared.to_bytes(), x25519_dalek::x25519(scalar, u));
    (shared.to_bytes(), shared.was_contributory())
}

/// Checks one input against x25519-dalek 2 and returns the in-house answer.
fn check(scalar: [u8; 32], u: [u8; 32]) -> [u8; 32] {
    let raw = x25519::x25519(&scalar, &u);
    let (want, contributory) = reference(scalar, u);
    assert_eq!(
        raw,
        want,
        "scalar {} u {}",
        hex::encode(scalar),
        hex::encode(u)
    );
    let checked = SecretKey::from_bytes(scalar).diffie_hellman(&u);
    assert_eq!(checked.is_ok(), contributory);
    match checked {
        Ok(shared) => assert_eq!(*shared.as_bytes(), raw),
        Err(e) => {
            assert_eq!(e, LowOrderPoint);
            assert_eq!(raw, [0u8; 32]);
        }
    }
    raw
}

// RFC 7748 section 5.2: the two scalar-multiplication vectors.
#[test]
fn rfc7748_section_5_2() {
    let cases = [
        (
            "a546e36bf0527c9d3b16154b82465edd62144c0ac1fc5a18506a2244ba449ac4",
            "e6db6867583030db3594c1a424b15f7c726624ec26b3353b10a903a6d0ab1c4c",
            "c3da55379de9c6908e94ea4df28d084f32eccf03491c71f754b4075577a28552",
        ),
        (
            "4b66e9d4d1b4673c5ad22691957d6af5c11b6421e0ea01d42ca4169e7918ba0d",
            "e5210f12786811d3f4b7959d0538ae2c31dbe7106fc03c3efc4cd549c715a493",
            "95cbde9476e8907d7aade45cb4b873f88b595a68799fa152e6f8f7647aac7957",
        ),
    ];
    for (k, u, want) in cases {
        assert_eq!(hex::encode(check(array(k), array(u))), want);
    }
}

// RFC 7748 section 6.1: Alice's and Bob's public keys and shared secret.
#[test]
fn rfc7748_section_6_1() {
    let alice = array("77076d0a7318a57d3c16c17251b26645df4c2f87ebc0992ab177fba51db92c2a");
    let bob = array("5dab087e624a8a4b79e17f8b83800ee66f3bb1292618b6fd1c2f8b27ff88e0eb");
    let alice_pub = SecretKey::from_bytes(alice).public_key();
    let bob_pub = SecretKey::from_bytes(bob).public_key();
    assert_eq!(
        hex::encode(alice_pub),
        "8520f0098930a754748b7ddcb43ef75a0dbf3a0d26381af4eba4a98eaa9b4e6a"
    );
    assert_eq!(
        hex::encode(bob_pub),
        "de9edb7d7b7dc1b4d35b61c2ece435373f8343c85b78674dadfc7e146f882b4f"
    );
    let shared = "4a5d9d5ba4ce2de1728e3bf480350f25e07e21c947d19e3376f09b3c1e161742";
    assert_eq!(hex::encode(check(alice, bob_pub)), shared);
    assert_eq!(hex::encode(check(bob, alice_pub)), shared);
}

/// RFC 7748 section 5.2's iterated test: `k, u = X25519(k, u), k`.
fn iterate(rounds: u32) -> [u8; 32] {
    let mut k = x25519_dalek::X25519_BASEPOINT_BYTES;
    let mut u = k;
    for _ in 0..rounds {
        let next = x25519::x25519(&k, &u);
        u = k;
        k = next;
    }
    k
}

// RFC 7748 section 5.2: the iterated test after 1 and 1000 rounds.
#[test]
fn rfc7748_iterated_1_and_1000() {
    assert_eq!(
        hex::encode(iterate(1)),
        "422c8e7a6227d7bca1350b3e2bb7279f7897b87bb6854b783c60e80311ae3079"
    );
    assert_eq!(
        hex::encode(iterate(1000)),
        "684cf59ba83309552800ef566f2f4d3c1c3887c49360e3875f2eb94d99532c51"
    );
}

// RFC 7748 section 5.2: the iterated test after 1 000 000 rounds.
#[test]
#[ignore = "about 90 s in release; run with --ignored"]
fn rfc7748_iterated_1000000() {
    assert_eq!(
        hex::encode(iterate(1_000_000)),
        "7c3911e0ab2586fd864497297e575e6f3bc601c0883c30df5f4dd2d24f665424"
    );
}

// The fixed-base public key equals X25519(k, 9) and x25519-dalek's public key.
#[test]
fn base_point_multiplication_matches_variable_base() {
    for i in 0..=255u8 {
        let k = [i; 32];
        let base = x25519::x25519_base(&k);
        assert_eq!(
            base,
            x25519::x25519(&k, &x25519_dalek::X25519_BASEPOINT_BYTES)
        );
        let secret = x25519_dalek::StaticSecret::from(k);
        assert_eq!(base, x25519_dalek::PublicKey::from(&secret).to_bytes());
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct Wycheproof {
    number_of_tests: usize,
    test_groups: Vec<WycheproofGroup>,
}

#[derive(Deserialize)]
struct WycheproofGroup {
    curve: String,
    tests: Vec<WycheproofTest>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct WycheproofTest {
    tc_id: u32,
    public: String,
    private: String,
    shared: String,
    result: String,
    flags: Vec<String>,
}

// All 518 Wycheproof X25519 vectors give the listed secret, here and in x25519-dalek 2.
#[test]
fn wycheproof() {
    let w: Wycheproof = serde_json::from_str(&fixture("wycheproof-x25519.json")).unwrap();
    let mut seen = 0;
    for g in &w.test_groups {
        assert_eq!(g.curve, "curve25519");
        for t in &g.tests {
            // X25519 accepts every input; "acceptable" marks the ones a
            // protocol may refuse (low-order and other special points).
            assert!(
                t.result == "valid" || t.result == "acceptable",
                "tcId {}",
                t.tc_id
            );
            let got = check(array(&t.private), array(&t.public));
            assert_eq!(hex::encode(got), t.shared, "tcId {}", t.tc_id);
            if t.flags.iter().any(|f| f == "ZeroSharedSecret") {
                assert_eq!(got, [0u8; 32], "tcId {}", t.tc_id);
            }
            seen += 1;
        }
    }
    assert_eq!(seen, w.number_of_tests);
    assert_eq!(seen, 518);
}

#[derive(Deserialize)]
struct GoVectors {
    cases: Vec<GoCase>,
}

#[derive(Deserialize)]
struct GoCase {
    label: String,
    scalar: String,
    u: String,
    shared: String,
    err: String,
}

// Every Go vector: the same secret, or a refusal exactly where Go refuses.
#[test]
fn go_vectors() {
    let v: GoVectors = serde_json::from_str(&fixture("x25519.json")).unwrap();
    let mut refused = 0;
    let mut answered = 0;
    for c in &v.cases {
        let (Ok(scalar), Ok(u)) = (
            <[u8; 32]>::try_from(hex::decode(&c.scalar).unwrap()),
            <[u8; 32]>::try_from(hex::decode(&c.u).unwrap()),
        ) else {
            // Go refuses a scalar or point that is not 32 bytes; the Rust
            // API takes `[u8; 32]`, so the input cannot be formed.
            assert!(!c.err.is_empty(), "{}", c.label);
            continue;
        };
        let raw = check(scalar, u);
        if let Ok(shared) = x25519::x25519_checked(&scalar, &u) {
            assert!(c.err.is_empty(), "{}: Go refused, Rust accepted", c.label);
            assert_eq!(hex::encode(shared.as_bytes()), c.shared, "{}", c.label);
            answered += 1;
        } else {
            assert!(c.err.contains("low order point"), "{}: {}", c.label, c.err);
            assert_eq!(raw, [0u8; 32]);
            refused += 1;
        }
    }
    // Every low-order point, with and without bit 255, for two scalars;
    // then p and p + 1 again among the non-canonical `u`.
    assert_eq!(refused, 7 * 2 * 2 + 2 * 2);
    assert!(answered > 150);
}

/// p = 2^255 - 19, little-endian, plus `i` (no carry out of byte 0 for
/// `i < 19`).
fn p_plus(i: u8) -> [u8; 32] {
    let mut b = [0xff; 32];
    b[0] = 0xed + i;
    b[31] = 0x7f;
    b
}

/// The u-coordinates of small order: 0, 1, the two of order 8, p - 1, and
/// their encodings p and p + 1.
fn low_order(i: u8) -> [u8; 32] {
    match i % 7 {
        0 => [0; 32],
        1 => {
            let mut b = [0; 32];
            b[0] = 1;
            b
        }
        2 => array("e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800"),
        3 => array("5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157"),
        4 => {
            let mut b = p_plus(0);
            b[0] -= 1;
            b
        }
        5 => p_plus(0),
        _ => p_plus(1),
    }
}

/// A u-coordinate: random, low-order, or non-canonical, with bit 255
/// flipped on request.
fn point() -> impl Strategy<Value = [u8; 32]> {
    (any::<u8>(), any::<[u8; 32]>(), any::<bool>()).prop_map(|(choice, extra, high)| {
        let mut u = match choice % 4 {
            0 => low_order(choice / 4),
            1 => p_plus((choice / 4) % 19),
            _ => extra,
        };
        if high {
            u[31] ^= 0x80;
        }
        u
    })
}

proptest! {
    // 2000 cases by default; `PROPTEST_CASES` raises it for long runs.
    #![proptest_config(ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(2000)
    ))]

    // Random, low-order and non-canonical points give x25519-dalek 2's bytes and refusals.
    #[test]
    fn x25519_matches_x25519_dalek(scalar in any::<[u8; 32]>(), u in point()) {
        check(scalar, u);
    }

    // Public keys of random scalars match x25519-dalek 2.
    #[test]
    fn public_key_matches_x25519_dalek(scalar in any::<[u8; 32]>()) {
        let secret = x25519_dalek::StaticSecret::from(scalar);
        prop_assert_eq!(
            SecretKey::from_bytes(scalar).public_key(),
            x25519_dalek::PublicKey::from(&secret).to_bytes()
        );
    }

    // Both sides of a handshake with random keys derive the same secret.
    #[test]
    fn handshake_secrets_agree(a in any::<[u8; 32]>(), b in any::<[u8; 32]>()) {
        let (a, b) = (SecretKey::from_bytes(a), SecretKey::from_bytes(b));
        let ab = a.diffie_hellman(&b.public_key()).unwrap();
        let ba = b.diffie_hellman(&a.public_key()).unwrap();
        prop_assert_eq!(ab.as_bytes(), ba.as_bytes());
    }
}
