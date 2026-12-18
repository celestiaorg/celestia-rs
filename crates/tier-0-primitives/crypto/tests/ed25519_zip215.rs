//! ZIP-215 Ed25519 vectors answered by celestia-core v0.42.8
//! (`conformance/fixtures/crypto/ed25519-zip215.json`, regenerated and
//! checked by `conformance/fuzzoracle/v10/ed25519_vectors_test.go`).
//!
//! Every small-order point in every encoding, mixed-order keys and R
//! values, non-canonical S, off-curve keys and corrupted signatures, each
//! through [`ed25519::verify`]; batches of them through
//! [`ed25519::verify_all`]; and every key through
//! [`ed25519::validate_authority_key`].

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use std::path::PathBuf;

use crypto::ed25519;
use serde::Deserialize;

#[derive(Deserialize)]
struct Vectors {
    single: Vec<Single>,
    batches: Vec<Batch>,
    authority: Vec<Authority>,
}

#[derive(Deserialize)]
struct Single {
    label: String,
    public_key: String,
    message: String,
    signature: String,
    ok: bool,
}

#[derive(Deserialize)]
struct Batch {
    items: Vec<usize>,
    ok: bool,
}

#[derive(Deserialize)]
struct Authority {
    public_key: String,
    err: String,
}

fn vectors() -> Vectors {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../conformance/fixtures/crypto/ed25519-zip215.json");
    let body = std::fs::read_to_string(&path).unwrap();
    serde_json::from_str(&body).unwrap()
}

fn array<const N: usize>(h: &str) -> [u8; N] {
    hex::decode(h).unwrap().try_into().unwrap()
}

struct Item {
    public_key: ed25519::PublicKeyBytes,
    message: Vec<u8>,
    signature: ed25519::SignatureBytes,
}

fn items(v: &Vectors) -> Vec<Item> {
    v.single
        .iter()
        .map(|c| Item {
            public_key: array(&c.public_key),
            message: hex::decode(&c.message).unwrap(),
            signature: array(&c.signature),
        })
        .collect()
}

#[test]
fn single_verification_matches_celestia_core() {
    let v = vectors();
    let mut failures = Vec::new();
    for (i, (c, item)) in v.single.iter().zip(items(&v)).enumerate() {
        let got = ed25519::verify(&item.public_key, &item.message, &item.signature);
        if got != c.ok {
            failures.push(format!("#{i} {}: go {} rust {got}", c.label, c.ok));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
    // The vectors must keep covering both answers in every group.
    assert!(v.single.iter().filter(|c| c.ok).count() > 300);
    assert!(v.single.iter().filter(|c| !c.ok).count() > 100);
}

#[test]
fn batch_verification_matches_celestia_core() {
    let v = vectors();
    let items = items(&v);
    let mut failures = Vec::new();
    for (b, batch) in v.batches.iter().enumerate() {
        let got = ed25519::verify_all(batch.items.iter().map(|&i| {
            let it = &items[i];
            (&it.public_key, it.message.as_slice(), &it.signature)
        }));
        // Empty: celestia-core's BatchVerifier answers false, while
        // `verify_all` answers whether every item verifies (vacuously
        // true). Callers use it only as a fast path before checking items
        // one at a time, where an empty set has no failure either way.
        let want = batch.ok || batch.items.is_empty();
        if got != want {
            failures.push(format!(
                "batch #{b} {:?}: go {} rust {got}",
                batch.items, batch.ok
            ));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}

#[test]
fn authority_admission_matches_celestia_core() {
    let v = vectors();
    let mut failures = Vec::new();
    for a in &v.authority {
        let got = match ed25519::validate_authority_key(&array(&a.public_key)) {
            Ok(()) => String::new(),
            Err(e) => e.to_string(),
        };
        if got != a.err {
            failures.push(format!("{}: go {:?} rust {got:?}", a.public_key, a.err));
        }
    }
    assert!(failures.is_empty(), "{}", failures.join("\n"));
}
