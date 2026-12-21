//! Evidence that `crypto::merlin` gives the answers of the code it
//! replaced (the `merlin` 3 crate) and of the code celestia-core runs
//! (curve25519-voi's `primitives/merlin`):
//!
//! - Go's answers (`conformance/fixtures/crypto/merlin.json`, regenerated
//!   and checked by `conformance/fuzzoracle/v10`): the published
//!   transcripts, the secret connection's own transcript, labels,
//!   messages and challenges ending on both sides of each STROBE block
//!   boundary, and random transcripts;
//! - property tests against `merlin` 3 over random transcripts of up to
//!   16 operations, with labels and lengths up to three STROBE blocks.
//!
//! Every Go vector is also run through `merlin` 3.

use std::path::PathBuf;

use crypto::merlin::Transcript;
use proptest::prelude::*;
use serde::Deserialize;

/// `merlin` 3 takes `&'static [u8]` labels.
fn leak(label: &[u8]) -> &'static [u8] {
    Box::leak(label.to_vec().into_boxed_slice())
}

#[derive(Debug, Clone)]
enum Op {
    Append(Vec<u8>, Vec<u8>),
    Challenge(Vec<u8>, usize),
}

/// Runs `ops` through both implementations; asserts each challenge
/// matches and returns them.
fn run(app_label: &[u8], ops: &[Op]) -> Vec<Vec<u8>> {
    let mut ours = Transcript::new(app_label);
    let mut theirs = merlin::Transcript::new(leak(app_label));
    let mut out = Vec::new();
    for op in ops {
        match op {
            Op::Append(label, msg) => {
                ours.append_message(label, msg);
                theirs.append_message(leak(label), msg);
            }
            Op::Challenge(label, n) => {
                let mut a = vec![0u8; *n];
                let mut b = vec![0u8; *n];
                ours.challenge_bytes(label, &mut a);
                theirs.challenge_bytes(leak(label), &mut b);
                assert_eq!(a, b, "challenge {} of {ops:?}", out.len());
                out.push(a);
            }
        }
    }
    out
}

#[derive(Deserialize)]
struct GoVectors {
    transcripts: Vec<GoTranscript>,
}

#[derive(Deserialize)]
struct GoTranscript {
    name: String,
    app_label: String,
    ops: Vec<GoOp>,
}

#[derive(Deserialize)]
struct GoOp {
    op: String,
    label: String,
    #[serde(default)]
    data: String,
    #[serde(default)]
    len: usize,
    #[serde(default)]
    out: String,
}

// Every Go transcript gives Go's challenges here and in merlin 3.
#[test]
fn go_vectors() {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../../../conformance/fixtures/crypto/merlin.json");
    let v: GoVectors = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let mut challenges = 0;
    let mut crossed_block = false;
    for t in &v.transcripts {
        let ops: Vec<Op> = t
            .ops
            .iter()
            .map(|o| match o.op.as_str() {
                "append" => Op::Append(o.label.clone().into_bytes(), hex::decode(&o.data).unwrap()),
                "challenge" => Op::Challenge(o.label.clone().into_bytes(), o.len),
                other => panic!("unknown op {other}"),
            })
            .collect();
        let want: Vec<&str> = t
            .ops
            .iter()
            .filter(|o| o.op == "challenge")
            .map(|o| o.out.as_str())
            .collect();
        let got = run(t.app_label.as_bytes(), &ops);
        assert_eq!(got.len(), want.len(), "{}", t.name);
        for (g, w) in got.iter().zip(&want) {
            assert_eq!(hex::encode(g), *w, "{}", t.name);
            crossed_block |= g.len() > 166;
            challenges += 1;
        }
    }
    assert!(v.transcripts.len() > 100);
    assert!(challenges > 150);
    assert!(crossed_block);
}

// A cloned transcript gives the same challenge as the original.
#[test]
fn clone_continues_identically() {
    let mut a = Transcript::new(b"clone");
    a.append_message(b"m", &[1; 300]);
    let mut b = a.clone();
    let (mut x, mut y) = ([0u8; 64], [0u8; 64]);
    a.challenge_bytes(b"c", &mut x);
    b.challenge_bytes(b"c", &mut y);
    assert_eq!(x, y);
}

// Every message, challenge and label length up to three STROBE blocks matches merlin 3.
#[test]
fn every_length_to_three_blocks() {
    // Messages and challenges of every length from 0 to 3 * 166 + 2.
    let label = b"len".to_vec();
    for n in 0..=500usize {
        run(
            b"lengths",
            &[
                Op::Append(label.clone(), vec![0xa5; n]),
                Op::Challenge(label.clone(), n),
                Op::Challenge(vec![b'x'; n], 1),
            ],
        );
    }
}

fn op() -> impl Strategy<Value = Op> {
    let label = prop::collection::vec(any::<u8>(), 0..=500);
    prop_oneof![
        (label.clone(), prop::collection::vec(any::<u8>(), 0..=600))
            .prop_map(|(l, m)| Op::Append(l, m)),
        (label, 0usize..=600).prop_map(|(l, n)| Op::Challenge(l, n)),
    ]
}

proptest! {
    // 2000 cases by default; `PROPTEST_CASES` raises it for long runs.
    #![proptest_config(ProptestConfig::with_cases(
        std::env::var("PROPTEST_CASES").ok().and_then(|v| v.parse().ok()).unwrap_or(2000)
    ))]

    // Random transcripts give merlin 3's challenges.
    #[test]
    fn transcript_matches_merlin(
        app_label in prop::collection::vec(any::<u8>(), 0..=200),
        ops in prop::collection::vec(op(), 0..=16),
    ) {
        run(&app_label, &ops);
    }
}
