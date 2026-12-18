//! 06-solomachine clients at app version 1 against the Go oracle
//! (`conformance/v1-oracle -synthetic -chain solomachine-v1`, fixture
//! `conformance/fixtures/synthetic/solomachine-v1`).
//!
//! celestia-app v3.13.0 (ibc-go v6.3.0) creates a solo machine client,
//! opens a connection and a transfer channel to it with signature proofs,
//! sends a packet and receives one (blocks 2 to 9). Block 10 has one
//! failing transaction per proof check (bad signature, stale sequence,
//! revision 1, an early timestamp, garbage bytes, multisig data for a
//! secp256k1 key, no signature data) and per `MsgCreateClient` check
//! (sequence 0, a 07-tendermint consensus state, a blank diversifier,
//! timestamp 0), then clients with a multisig key and an ed25519 key.
//! Block 11 fails a ConnectionOpenAck at its client state proof after
//! its connection proof verified; block 12 receives packet 2. Blocks 13
//! to 16 update clients (a key rotation, a multisig signature), submit
//! misbehaviour (freezing a client), refuse upgrades, acknowledge the
//! transfer of block 8, and fail two timeouts, each with failing cases.

#![allow(
    clippy::expect_used,
    clippy::unwrap_used,
    reason = "test code: a failed unwrap is a test failure"
)]

mod common;

use common::fixture::Fixture;

fn fix() -> Fixture {
    Fixture::synthetic("solomachine-v1")
}

/// The fixture files are the ones the oracle wrote.
#[test]
fn solomachine_fixture_files_match_their_record() {
    let f = fix();
    let r = f.roots();
    let sha = |b: &[u8]| hex::encode(hash::sha256(b));
    assert_eq!(r["chain_id"], "test");
    assert_eq!(r["upgrade_height_v2"], 1000);
    assert_eq!(r["genesis_sha256"], sha(&f.read("genesis.json")));
    assert_eq!(r["blocks_sha256"], sha(&f.gunzip("blocks.jsonl.gz")));
    assert_eq!(
        r["tx_results_sha256"],
        sha(&f.gunzip("tx-results.jsonl.gz"))
    );
    assert_eq!(
        r["kv"]["kv-height-0.jsonl"],
        sha(&f.gunzip("kv-height-0.jsonl.gz"))
    );
    assert_eq!(
        r["kv"]["kv-diffs.jsonl"],
        sha(&f.gunzip("kv-diffs.jsonl.gz"))
    );
    assert_eq!(f.last_height(), 16);
}

/// celestia-rs commits every block with the oracle's app hash, results
/// hash and KV writes.
#[test]
fn solomachine_blocks_match_the_oracle() {
    fix().run_blocks(16);
}
