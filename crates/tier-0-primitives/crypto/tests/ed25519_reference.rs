//! Differential tests of `crypto::ed25519` against the crates it replaced:
//! `ed25519-consensus` 2.1 (ZIP-215 single and batch verification, the
//! verifier before curve25519-dalek 5) and `ed25519-dalek` 3 (RFC 8032 key
//! derivation and signing). Inputs mix real signatures with small-order
//! and mixed-order points, non-canonical encodings and out-of-range `s`.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use crypto::ed25519;
use curve25519_dalek::constants::{ED25519_BASEPOINT_POINT, EIGHT_TORSION};
use curve25519_dalek::scalar::Scalar;
use ed25519_dalek::Signer as _;
use proptest::prelude::*;

/// `p + 0..19`: the non-canonical encodings of `y = 0..19` (`i < 19`), or
/// a small `y` with the sign bit set (`x = 0` with a negative sign for
/// `y = ±1`).
fn non_canonical(i: u8) -> [u8; 32] {
    let mut b = [0u8; 32];
    if i < 0x13 {
        b.fill(0xff);
        b[0] = 0xed + i;
        b[31] = 0x7f;
    } else {
        b[0] = i - 0x13;
        b[31] = 0x80;
    }
    b
}

/// A point encoding: a real key or `R`, one with a torsion part added, a
/// small-order point (with or without the sign bit), a non-canonical
/// encoding, or 32 arbitrary bytes.
fn point(real: [u8; 32], choice: u8, extra: [u8; 32]) -> [u8; 32] {
    let t = usize::from(choice % 8);
    match choice / 8 % 6 {
        0 | 1 => real,
        2 => {
            let p = curve25519_dalek::edwards::CompressedEdwardsY(real)
                .decompress()
                .unwrap_or(ED25519_BASEPOINT_POINT);
            (p + EIGHT_TORSION[t]).compress().to_bytes()
        }
        3 => {
            let mut b = EIGHT_TORSION[t].compress().to_bytes();
            b[31] ^= extra[0] & 0x80;
            b
        }
        4 => non_canonical(extra[0] % 20),
        _ => extra,
    }
}

/// `s`: the real one, `s + l`, zero, or arbitrary bytes.
fn scalar(real: [u8; 32], choice: u8, extra: [u8; 32]) -> [u8; 32] {
    match choice % 5 {
        0 | 1 => real,
        2 => {
            // s + l, still below 2^256.
            let l = Scalar::ZERO - Scalar::ONE;
            let mut sum = [0u8; 32];
            let mut carry = 1u16; // l = (l - 1) + 1
            let lb = l.to_bytes();
            for i in 0..32 {
                let v = u16::from(real[i]) + u16::from(lb[i]) + carry;
                [sum[i], _] = v.to_le_bytes();
                carry = v >> 8;
            }
            sum
        }
        3 => [0; 32],
        _ => extra,
    }
}

#[derive(Debug, Clone)]
struct Case {
    key: [u8; 32],
    msg: Vec<u8>,
    sig: [u8; 64],
}

fn case() -> impl Strategy<Value = Case> {
    (
        any::<[u8; 32]>(),
        proptest::collection::vec(any::<u8>(), 0..64),
        any::<(u8, u8, u8, bool)>(),
        any::<([u8; 32], [u8; 32], [u8; 32])>(),
    )
        .prop_map(|(seed, msg, (ck, cr, cs, other_msg), (ek, er, es))| {
            let private_key = ed25519::private_key_from_seed(&seed);
            let real_key = ed25519::public_key_from_private_key(&private_key).unwrap();
            let real_sig = ed25519::sign(&private_key, &msg).unwrap();
            let mut r = [0u8; 32];
            r.copy_from_slice(&real_sig[..32]);
            let mut s = [0u8; 32];
            s.copy_from_slice(&real_sig[32..]);
            let mut sig = [0u8; 64];
            sig[..32].copy_from_slice(&point(r, cr, er));
            sig[32..].copy_from_slice(&scalar(s, cs, es));
            let mut msg = msg;
            if other_msg {
                msg.push(0);
            }
            Case {
                key: point(real_key, ck, ek),
                msg,
                sig,
            }
        })
}

fn reference_verify(c: &Case) -> bool {
    ed25519_consensus::VerificationKey::try_from(c.key)
        .and_then(|k| k.verify(&ed25519_consensus::Signature::from(c.sig), &c.msg))
        .is_ok()
}

fn reference_verify_all(cases: &[Case]) -> bool {
    let mut batch = ed25519_consensus::batch::Verifier::new();
    for c in cases {
        batch.queue((
            ed25519_consensus::VerificationKeyBytes::from(c.key),
            ed25519_consensus::Signature::from(c.sig),
            &c.msg,
        ));
    }
    batch.verify(rand_core_06::OsRng).is_ok()
}

proptest! {
    // 2000 cases by default; `PROPTEST_CASES` raises it for long runs.
    #![proptest_config(ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(2000)
    ))]

    #[test]
    fn verify_matches_ed25519_consensus(c in case()) {
        prop_assert_eq!(ed25519::verify(&c.key, &c.msg, &c.sig), reference_verify(&c));
    }

    #[test]
    fn verify_all_matches_ed25519_consensus(cases in proptest::collection::vec(case(), 0..6)) {
        let ours = ed25519::verify_all(cases.iter().map(|c| (&c.key, c.msg.as_slice(), &c.sig)));
        prop_assert_eq!(ours, reference_verify_all(&cases));
        // ZIP-215: the batch answers what verifying each item answers.
        prop_assert_eq!(ours, cases.iter().all(reference_verify));
    }

    #[test]
    fn keys_and_signatures_match_ed25519_dalek(
        seed in any::<[u8; 32]>(),
        msg in proptest::collection::vec(any::<u8>(), 0..256),
    ) {
        let private_key = ed25519::private_key_from_seed(&seed);
        let reference = ed25519_dalek::SigningKey::from_bytes(&seed);
        prop_assert_eq!(&private_key[..], &reference.to_keypair_bytes()[..]);
        let sig = ed25519::sign(&private_key, &msg).unwrap();
        prop_assert_eq!(sig, reference.sign(&msg).to_bytes());
        let consensus = ed25519_consensus::SigningKey::from(seed);
        prop_assert_eq!(sig, consensus.sign(&msg).to_bytes());
    }
}
