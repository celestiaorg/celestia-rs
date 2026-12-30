//! Field-level description of two differing `SimulateResponse`s (for the
//! execution differential's reports).

use celestia_proto::cosmos::tx::v1beta1::SimulateResponse;
use prost::Message as _;
use x_ante::setup::SIMULATION_GAS_LIMIT;

/// The first differing part of two `SimulateResponse` encodings.
#[must_use]
pub fn describe(go: &[u8], rust: &[u8]) -> String {
    let (Ok(g), Ok(r)) = (SimulateResponse::decode(go), SimulateResponse::decode(rust)) else {
        return "undecodable".into();
    };
    if g.gas_info != r.gas_info {
        return format!("gas_info: go={:?} rust={:?}", g.gas_info, r.gas_info);
    }
    let (g, r) = (g.result.unwrap_or_default(), r.result.unwrap_or_default());
    #[expect(
        deprecated,
        reason = "Result.data is deprecated, but Go still fills it and simulate returns it"
    )]
    if g.data != r.data {
        return format!(
            "data: go={} rust={}",
            hex::encode(&g.data),
            hex::encode(&r.data)
        );
    }
    if g.log != r.log {
        return format!("log: go={:?} rust={:?}", g.log, r.log);
    }
    if g.msg_responses != r.msg_responses {
        return format!(
            "msg_responses: go={:?} rust={:?}",
            g.msg_responses, r.msg_responses
        );
    }
    if g.events.len() != r.events.len() {
        return format!(
            "events: go {} rust {}: go={:?} rust={:?}",
            g.events.len(),
            r.events.len(),
            g.events.iter().map(|e| &e.r#type).collect::<Vec<_>>(),
            r.events.iter().map(|e| &e.r#type).collect::<Vec<_>>()
        );
    }
    for (i, (a, b)) in g.events.iter().zip(&r.events).enumerate() {
        if a != b {
            return format!("event {i}: go={a:?} rust={b:?}");
        }
    }
    "encoding only".into()
}

/// The gas a `SimulateResponse` reports.
#[must_use]
pub fn response_gas_used(response: &[u8]) -> Option<u64> {
    let gas = SimulateResponse::decode(response).ok()?.gas_info?;
    Some(gas.gas_used)
}

/// The `with gas used: 'N'` Go and Rust append to a failed simulation.
#[must_use]
pub fn error_gas_used(log: &str) -> Option<u64> {
    number_after(log, "with gas used: '")
}

fn number_after(log: &str, label: &str) -> Option<u64> {
    let i = log.rfind(label)? + label.len();
    let digits = log[i..].split(|c: char| !c.is_ascii_digit()).next()?;
    digits.parse().ok()
}

/// Whether two simulations differ only because Rust meters a simulated tx
/// up to [`SIMULATION_GAS_LIMIT`], while Go's meter is infinite: Rust ran
/// out of gas past that limit, and Go used at least as much gas.
#[must_use]
pub fn capped_by_rust(go_gas_used: Option<u64>, rust_log: &str) -> bool {
    let (Some(go), Some(rust)) = (go_gas_used, error_gas_used(rust_log)) else {
        return false;
    };
    rust_log.contains("out of gas in location: ")
        && number_after(rust_log, "gasWanted: ") == Some(SIMULATION_GAS_LIMIT)
        && rust > SIMULATION_GAS_LIMIT
        && go >= rust
}

#[cfg(test)]
mod tests {
    use super::*;
    use celestia_proto::cosmos::base::abci::v1beta1::GasInfo;

    /// Nightly fuzz-exec 123 (`exec-strings-blob-s123020`): a
    /// `MsgPayForBlobs` of a 20 975 725 byte blob.
    const RUST_CAPPED: &str = "out of gas in location: pay for blob; gasWanted: 100000000, gasUsed: 178303003: out of gas with gas used: '178303003'";

    fn response(gas_used: u64) -> Vec<u8> {
        SimulateResponse {
            gas_info: Some(GasInfo {
                gas_wanted: u64::MAX,
                gas_used,
            }),
            result: None,
        }
        .encode_to_vec()
    }

    /// Go's meter has no limit, so Go passes the charge that stops Rust.
    #[test]
    fn go_past_the_cap_is_expected() {
        assert!(capped_by_rust(
            response_gas_used(&response(178_303_003)),
            RUST_CAPPED
        ));
        // Go ran on past the charge that stopped Rust.
        assert!(capped_by_rust(Some(200_000_000), RUST_CAPPED));
        // Go ran on and failed for another reason.
        let go = "insufficient funds with gas used: '178303004'";
        assert!(capped_by_rust(error_gas_used(go), RUST_CAPPED));
    }

    /// Only a stop at the simulation limit that Go also passed is excused.
    #[test]
    fn other_out_of_gas_differences_stay_mismatches() {
        // Go did not reach the charge that stopped Rust.
        assert!(!capped_by_rust(Some(99_000_000), RUST_CAPPED));
        assert!(!capped_by_rust(Some(178_303_002), RUST_CAPPED));
        assert!(!capped_by_rust(None, RUST_CAPPED));
        // Not the simulation cap.
        let other = RUST_CAPPED.replace("gasWanted: 100000000,", "gasWanted: 1000000000,");
        assert!(!capped_by_rust(Some(178_303_003), &other));
        // Rust stopped below the cap.
        let below = RUST_CAPPED.replace("178303003", "99999999");
        assert!(!capped_by_rust(Some(178_303_003), &below));
        assert!(!capped_by_rust(Some(178_303_003), "insufficient funds"));
    }
}
