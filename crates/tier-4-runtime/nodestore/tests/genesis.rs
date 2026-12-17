//! Loading and checking the genesis file (`GenesisDocFromJSON` and
//! `ValidateAndComplete`). The genesis document gives a node its chain
//! ID, its first validators and its consensus params, so a document
//! with a wrong or missing value must be refused at start, with Go's
//! message, and the defaults must be the ones Go fills in.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    reason = "test code: a failed unwrap, expect or panic is a test failure"
)]

use base64::Engine as _;
use ctypes::{ConsensusParams, PubKey, Time};
use nodestore::GenesisDoc;
use serde_json::{Value, json};

fn now() -> Time {
    Time::from_unix(1_800_000_000, 42)
}

fn b64(bytes: &[u8]) -> String {
    base64::engine::general_purpose::STANDARD.encode(bytes)
}

fn ed25519_key(seed: u8) -> (PubKey, Value) {
    let private = crypto::ed25519::private_key_from_seed(&[seed; 32]);
    let public = crypto::ed25519::public_key_from_private_key(&private).unwrap();
    (
        PubKey::Ed25519(public),
        json!({"type": "tendermint/PubKeyEd25519", "value": b64(&public)}),
    )
}

/// A CometBFT genesis document with two validators.
fn document() -> Value {
    let (key_a, json_a) = ed25519_key(1);
    let (_, json_b) = ed25519_key(2);
    json!({
        "genesis_time": "2026-12-08T10:00:00.5Z",
        "chain_id": "genesis-test",
        "initial_height": "7",
        "consensus_params": {
            "block": {"max_bytes": "2000000", "max_gas": "-1"},
            "evidence": {
                "max_age_num_blocks": "1000",
                "max_age_duration": "3600000000000",
                "max_bytes": "10000",
            },
            "validator": {"pub_key_types": ["ed25519"]},
            "version": {"app": "9"},
            "abci": {"vote_extensions_enable_height": "0"},
        },
        "validators": [
            {
                "address": hex::encode_upper(key_a.address()),
                "pub_key": json_a,
                "power": "10",
                "name": "alice",
            },
            {"address": "", "pub_key": json_b, "power": 5, "name": "bob"},
        ],
        "app_hash": "0A0B",
        "app_state": {"bank": {"supply": []}},
    })
}

fn load(doc: &Value) -> Result<GenesisDoc, String> {
    GenesisDoc::from_json(doc.to_string().as_bytes(), now()).map_err(|e| e.to_string())
}

/// Loads the document after `edit` and returns the error.
fn refused(edit: impl Fn(&mut Value)) -> String {
    let mut doc = document();
    edit(&mut doc);
    match load(&doc) {
        Err(e) => e,
        Ok(loaded) => panic!("the genesis document was accepted: {loaded:?}"),
    }
}

#[test]
fn complete_document_loads_with_all_its_values() {
    let doc = load(&document()).unwrap();
    assert_eq!(doc.chain_id, "genesis-test");
    assert_eq!(doc.initial_height, 7);
    assert_eq!(
        doc.genesis_time,
        Time::from_unix(1_796_724_000, 500_000_000)
    );
    assert_eq!(doc.app_hash, vec![0x0a, 0x0b]);
    assert_eq!(doc.app_state, br#"{"bank":{"supply":[]}}"#);

    let params = &doc.consensus_params;
    assert_eq!(params.block.max_bytes, 2_000_000);
    assert_eq!(params.block.max_gas, -1);
    assert_eq!(params.evidence.max_age_num_blocks, 1000);
    assert_eq!(params.evidence.max_age_duration, 3_600_000_000_000);
    assert_eq!(params.evidence.max_bytes, 10_000);
    assert_eq!(params.validator.pub_key_types, vec!["ed25519".to_owned()]);
    assert_eq!(params.version.app, 9);
    assert_eq!(params.abci.vote_extensions_enable_height, 0);

    let (key_a, _) = ed25519_key(1);
    let (key_b, _) = ed25519_key(2);
    assert_eq!(doc.validators.len(), 2);
    assert_eq!(doc.validators[0].pub_key, key_a);
    assert_eq!(doc.validators[0].address, key_a.address());
    assert_eq!(doc.validators[0].power, 10);
    assert_eq!(doc.validators[0].name, "alice");
    // An empty address is filled in from the key.
    assert_eq!(doc.validators[1].pub_key, key_b);
    assert_eq!(doc.validators[1].address, key_b.address());
    assert_eq!(doc.validators[1].power, 5);
}

#[test]
fn missing_values_get_gos_defaults() {
    // Only the chain ID is required.
    let doc = load(&json!({"chain_id": "minimal"})).unwrap();
    assert_eq!(doc.initial_height, 1);
    assert_eq!(doc.genesis_time, now());
    assert_eq!(doc.consensus_params, ConsensusParams::default_params());
    assert!(doc.validators.is_empty());
    assert!(doc.app_hash.is_empty());
    assert!(doc.app_state.is_empty());

    // Height 0 means 1. An empty time means now.
    let mut zero = document();
    zero["initial_height"] = json!("0");
    zero["genesis_time"] = json!("");
    zero["app_hash"] = json!("");
    zero["app_state"] = Value::Null;
    let doc = load(&zero).unwrap();
    assert_eq!(doc.initial_height, 1);
    assert_eq!(doc.genesis_time, now());
    assert!(doc.app_hash.is_empty());
    assert!(doc.app_state.is_empty());

    // Params sections that are not in the file get the default section.
    let mut partial = document();
    partial["consensus_params"] = json!({"version": {"app": "3"}});
    let doc = load(&partial).unwrap();
    let defaults = ConsensusParams::default_params();
    assert_eq!(doc.consensus_params.block, defaults.block);
    assert_eq!(doc.consensus_params.evidence, defaults.evidence);
    assert_eq!(doc.consensus_params.validator, defaults.validator);
    assert_eq!(doc.consensus_params.version.app, 3);

    // `"consensus": null` is not the SDK layout: the top level is read.
    let mut top = document();
    top["consensus"] = Value::Null;
    assert_eq!(load(&top).unwrap().validators.len(), 2);
}

#[test]
fn sdk_layout_reads_params_and_validators_under_consensus() {
    let mut cometbft = document();
    let params = cometbft["consensus_params"].take();
    let validators = cometbft["validators"].take();
    let mut sdk = cometbft.clone();
    sdk.as_object_mut().unwrap().remove("consensus_params");
    sdk.as_object_mut().unwrap().remove("validators");
    sdk["consensus"] = json!({"params": params, "validators": validators});
    let doc = load(&sdk).unwrap();
    assert_eq!(doc, load(&document()).unwrap());
    assert_eq!(doc.validators.len(), 2);
    assert_eq!(doc.consensus_params.version.app, 9);
}

#[test]
fn chain_id_must_be_present_and_at_most_50_bytes() {
    assert_eq!(
        refused(|d| d["chain_id"] = json!("")),
        "genesis doc must include non-empty chain_id"
    );
    assert_eq!(
        refused(|d| {
            d.as_object_mut().unwrap().remove("chain_id");
        }),
        "genesis doc must include non-empty chain_id"
    );
    assert_eq!(
        refused(|d| d["chain_id"] = json!("c".repeat(51))),
        "chain_id in genesis doc is too long (max: 50)"
    );
    let mut longest = document();
    longest["chain_id"] = json!("c".repeat(50));
    assert_eq!(load(&longest).unwrap().chain_id.len(), 50);
}

#[test]
fn initial_height_must_be_a_number_that_is_not_negative() {
    assert_eq!(
        refused(|d| d["initial_height"] = json!("-1")),
        "initial_height cannot be negative (got -1)"
    );
    assert_eq!(
        refused(|d| d["initial_height"] = json!(-3)),
        "initial_height cannot be negative (got -3)"
    );
    let err = refused(|d| d["initial_height"] = json!("seven"));
    assert!(
        err.starts_with("genesis: invalid initial_height \"seven\""),
        "{err}"
    );
    assert_eq!(
        refused(|d| d["initial_height"] = json!(1.5)),
        "genesis: invalid initial_height 1.5"
    );
    assert_eq!(
        refused(|d| d["initial_height"] = json!(true)),
        "genesis: invalid initial_height true"
    );
    let err = refused(|d| d["initial_height"] = json!("9223372036854775808"));
    assert!(err.starts_with("genesis: invalid initial_height"), "{err}");
}

#[test]
fn validators_need_power_and_an_address_that_matches_the_key() {
    assert_eq!(
        refused(|d| d["validators"][1]["power"] = json!("0")),
        "the genesis file cannot contain validators with no voting power: bob"
    );
    // A validator with no power field has no voting power.
    assert_eq!(
        refused(|d| {
            d["validators"][0].as_object_mut().unwrap().remove("power");
        }),
        "the genesis file cannot contain validators with no voting power: alice"
    );
    // The address of another key.
    let (key_a, _) = ed25519_key(1);
    let (key_b, _) = ed25519_key(2);
    assert_eq!(
        refused(|d| d["validators"][1]["address"] = json!(hex::encode(key_a.address()))),
        format!(
            "incorrect address for validator #1 in the genesis file, should be {}",
            hex::encode_upper(key_b.address())
        )
    );
    let err = refused(|d| d["validators"][0]["address"] = json!("not hex"));
    assert!(err.starts_with("genesis: address: "), "{err}");
    let err = refused(|d| d["validators"][0]["power"] = json!("ten"));
    assert!(
        err.starts_with("genesis: invalid validator power \"ten\""),
        "{err}"
    );
}

#[test]
fn validator_keys_must_have_a_known_type_and_the_right_length() {
    assert_eq!(
        refused(|d| d["validators"][0]["pub_key"]["type"] = json!("tendermint/PubKeyBn254")),
        "genesis: unsupported key type Some(\"tendermint/PubKeyBn254\")"
    );
    assert_eq!(
        refused(|d| {
            d["validators"][0]["pub_key"]
                .as_object_mut()
                .unwrap()
                .remove("type");
        }),
        "genesis: unsupported key type None"
    );
    assert_eq!(
        refused(|d| d["validators"][0]["pub_key"]["value"] = json!(b64(&[1; 31]))),
        "genesis: invalid ed25519 key length"
    );
    assert_eq!(
        refused(|d| {
            d["validators"][0]["pub_key"] =
                json!({"type": "tendermint/PubKeySecp256k1", "value": b64(&[2; 32])});
        }),
        "genesis: invalid secp256k1 key length"
    );
    let err = refused(|d| d["validators"][0]["pub_key"]["value"] = json!("***"));
    assert!(err.starts_with("genesis: pub_key: "), "{err}");

    // A secp256k1 key of the right length loads, and its address is filled in.
    let mut doc = document();
    let mut compressed = vec![2u8];
    compressed.extend_from_slice(&[7; 32]);
    doc["validators"][1] = json!({
        "pub_key": {"type": "tendermint/PubKeySecp256k1", "value": b64(&compressed)},
        "power": "3",
    });
    let loaded = load(&doc).unwrap();
    let key = PubKey::Secp256k1(<[u8; 33]>::try_from(compressed.as_slice()).unwrap());
    assert_eq!(loaded.validators[1].pub_key, key);
    assert_eq!(loaded.validators[1].address, key.address());
    assert_eq!(loaded.validators[1].name, "");
}

/// celestia-core v0.42 has no ML-DSA-65 amino type; celestia-core#3891
/// (`ctypes/mldsa65-consensus`) registers it.
#[test]
fn mldsa65_validator_keys_follow_the_core_release() {
    let on = usize::from(ctypes::pubkey::MLDSA65_CONSENSUS);
    let unsupported = "genesis: unsupported key type Some(\"cometbft/PubKeyMlDsa65\")";
    let short = refused(|d| {
        d["validators"][0]["pub_key"] =
            json!({"type": "cometbft/PubKeyMlDsa65", "value": b64(&[3; 32])});
    });
    assert_eq!(
        short,
        [unsupported, "genesis: invalid ml_dsa_65 key length"][on]
    );

    let pk = [3u8; ctypes::pubkey::MLDSA65_PUB_KEY_SIZE];
    let mut doc = document();
    doc["validators"][1] = json!({
        "pub_key": {"type": "cometbft/PubKeyMlDsa65", "value": b64(&pk)},
        "power": "3",
    });
    let loaded = load(&doc).map(|g| {
        (
            g.validators[1].pub_key.clone(),
            g.validators[1].address.clone(),
        )
    });
    let key = PubKey::new_mldsa65(pk);
    let want = [
        Err(unsupported.to_string()),
        Ok((key.clone(), key.address())),
    ];
    assert_eq!(loaded, want[on].clone());
}

#[test]
fn consensus_params_that_fail_their_checks_are_refused() {
    assert_eq!(
        refused(|d| d["consensus_params"]["block"]["max_bytes"] = json!("0")),
        "block.MaxBytes cannot be 0"
    );
    assert_eq!(
        refused(|d| d["consensus_params"]["block"]["max_gas"] = json!("-2")),
        "block.MaxGas must be greater or equal to -1. Got -2"
    );
    assert_eq!(
        refused(|d| d["consensus_params"]["evidence"]["max_age_num_blocks"] = json!("0")),
        "evidence.MaxAgeNumBlocks must be greater than 0. Got 0"
    );
    assert_eq!(
        refused(|d| d["consensus_params"]["evidence"]["max_bytes"] = json!("2000001")),
        "evidence.MaxBytesEvidence is greater than upper bound, 2000001 > 2000000"
    );
    let err = refused(|d| d["consensus_params"]["block"]["max_bytes"] = json!([1]));
    assert_eq!(err, "genesis: invalid block.max_bytes [1]");
    let err = refused(|d| d["consensus_params"]["version"]["app"] = json!("nine"));
    assert!(
        err.starts_with("genesis: invalid version.app \"nine\""),
        "{err}"
    );
}

#[test]
fn malformed_time_hash_and_json_are_refused() {
    let err = refused(|d| d["genesis_time"] = json!("8 December 2026"));
    assert!(err.contains("8 December 2026"), "{err}");
    let err = refused(|d| d["app_hash"] = json!("XYZ"));
    assert!(err.starts_with("genesis: app_hash: "), "{err}");
    let err = GenesisDoc::from_json(b"{\"chain_id\": \"cut", now())
        .unwrap_err()
        .to_string();
    assert!(err.starts_with("genesis: "), "{err}");
    let err = GenesisDoc::from_json(b"", now()).unwrap_err().to_string();
    assert!(err.starts_with("genesis: "), "{err}");
}

#[test]
fn negative_app_version_is_refused() {
    // The app version is unsigned in Go, so `GenesisDocFromJSON` fails on
    // a negative value. It must not load as version 0.
    assert_eq!(
        refused(|d| d["consensus_params"]["version"]["app"] = json!("-1")),
        "genesis: invalid version.app -1"
    );
    assert_eq!(
        refused(|d| d["consensus_params"]["version"] = json!({"app_version": "-4"})),
        "genesis: invalid version.app_version -4"
    );
    // Zero and the largest signed value load.
    for (text, want) in [("0", 0), ("9223372036854775807", u64::MAX / 2)] {
        let mut doc = document();
        doc["consensus_params"]["version"]["app"] = json!(text);
        assert_eq!(load(&doc).unwrap().consensus_params.version.app, want);
    }
}
