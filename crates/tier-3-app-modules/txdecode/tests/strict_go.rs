//! Acceptance fixtures from the Go SDK StrictTxDecoder (v0.53.8).
use serde::Deserialize;

#[derive(Deserialize)]
struct Fixtures {
    sdk_commit: String,
    vectors: Vec<Vector>,
}

#[derive(Deserialize)]
struct Vector {
    name: String,
    raw_hex: String,
    strict_ok: bool,
    legacy_ok: bool,
}

#[test]
fn strict_and_historical_decoders_match_go() {
    let fixtures: Fixtures = serde_json::from_str(include_str!(
        "../../../../conformance/fixtures/strict-txdecode.json"
    ))
    .unwrap();
    assert_eq!(
        fixtures.sdk_commit,
        "8bf1b2edb405d2d1072c4962b7d61bdb03559ded"
    );
    assert!(fixtures.vectors.len() >= 40);
    for v in fixtures.vectors {
        let raw = hex::decode(&v.raw_hex).unwrap();
        // The fixture predates cosmos-sdk `MaxMultisigDepth` (celestiaorg/
        // cosmos-sdk #335), which app version 12 takes: the "mode depth N"
        // vectors nest N >= 46 multisigs, past its limit of 4.
        let strict_ok = v.strict_ok && !v.name.starts_with("mode depth ");
        for (version, expected) in [(10, v.legacy_ok), (11, v.legacy_ok), (12, strict_ok)] {
            let result = txdecode::decode_for(version, &raw);
            assert_eq!(result.is_ok(), expected, "{} at version {version}", v.name);
            if version == 12
                && let Err(err) = result
            {
                assert_eq!((err.codespace, err.code), ("sdk", 2), "{}", v.name);
            }
        }
    }
}
