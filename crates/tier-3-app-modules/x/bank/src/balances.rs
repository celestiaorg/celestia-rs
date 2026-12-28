//! A balance may still use the Coin value stored before the SDK migration.

use super::parse_balance;
use celestia_proto::cosmos::base::v1beta1::Coin;
use prost::Message as _;
use sdk::error::sdk as errs;

fn legacy(amount: &str) -> Vec<u8> {
    Coin {
        denom: "utia".into(),
        amount: amount.into(),
    }
    .encode_to_vec()
}

/// Keep the legacy integer parser on both sides of the migration.
#[test]
fn reads_current_and_legacy_values() -> sdk::Result<()> {
    for (raw, expected) in [("123", "123"), ("010", "8"), ("0x10", "16")] {
        assert_eq!(parse_balance(raw.as_bytes())?.to_string(), expected);
        assert_eq!(parse_balance(&legacy(raw))?.to_string(), expected);
    }
    Ok(())
}

/// Avoid collapsing a malformed protobuf and an invalid amount into one ABCI code.
#[test]
fn preserves_the_keepers_error_codes() {
    let invalid = parse_balance(&legacy("invalid"));
    assert!(invalid.is_err_and(|error| error.code == errs::invalid_coins("").code));
    let truncated = parse_balance(&[10, 9, 1]);
    assert!(truncated.is_err_and(|error| error.code == errs::logic("").code));
}
