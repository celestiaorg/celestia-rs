//! IBC message contents that a relayer or a counterparty chain controls and
//! that are decoded during transaction execution: the first byte picks the
//! decoder, the rest is its input.
//!
//! - 0: an IBC message `Any`: `ValidateBasic` of every IBC message type.
//! - 1: a 07-tendermint / 06-solomachine client message (`MsgUpdateClient`,
//!   `MsgSubmitMisbehaviour`) with the client and consensus state it is
//!   checked against ([`ClientCase`]).
//! - 2: a client state `Any` (`MsgCreateClient`, `MsgUpgradeClient`).
//! - 3: ICS-20 packet data (JSON).
//! - 4: ICS-27 packet data (JSON) and its `CosmosTx` in both encodings.
//! - 5: packet-forward-middleware memo, both versions.
//! - 6: ICS-27 channel version metadata.
//! - 7: the Go-JSON helpers behind them.
//!
//! Checked beyond "does not panic": a JSON document that sorts re-sorts to
//! itself.
#![no_main]

use celestia_proto::Any;
use celestia_proto::ibc::lightclients::tendermint::v1 as tmpb;
use libfuzzer_sys::fuzz_target;
use prost::Message as _;
use x_ibc::client::{ClientMessage, ClientState};
use x_ibc::lightclients::{light, tendermint as tmc};
use x_packetforward::memo::{self, Pfm};

/// A client message and the state a handler would check it against.
#[derive(Clone, PartialEq, prost::Message)]
struct ClientCase {
    /// `MsgUpdateClient.client_message`.
    #[prost(message, optional, tag = "1")]
    client_message: Option<Any>,
    /// The stored client state.
    #[prost(message, optional, tag = "2")]
    client_state: Option<tmpb::ClientState>,
    /// The consensus state at the header's trusted height.
    #[prost(message, optional, tag = "3")]
    consensus_state: Option<tmpb::ConsensusState>,
    /// Block time, in seconds.
    #[prost(int64, tag = "4")]
    now: i64,
}

fn client_case(body: &[u8]) {
    let Ok(case) = ClientCase::decode(body) else {
        return;
    };
    let Ok(message) = ClientMessage::from_any(case.client_message.as_ref()) else {
        return;
    };
    // `MsgUpdateClient.ValidateBasic` runs before the handler.
    if message.validate_basic().is_err() {
        return;
    }
    let ClientMessage::Tendermint(message) = message else {
        return;
    };
    let cs = case.client_state.unwrap_or_default();
    let cons = case.consensus_state.unwrap_or_default();
    let now = i128::from(case.now) * 1_000_000_000;
    let headers: Vec<&tmpb::Header> = match &message {
        tmc::ClientMessage::Header(h) => vec![h],
        tmc::ClientMessage::Misbehaviour(m) => m.header_1.iter().chain(m.header_2.iter()).collect(),
    };
    for h in headers {
        let _ = tmc::check_misbehaviour_header(&cs, &cons, h, now);
        let _ = light::signed_header_from_proto(h.signed_header.as_ref());
        let _ = light::validate_signed_header(h.signed_header.as_ref(), &cs.chain_id);
        if let Some(header) = h.signed_header.as_ref().and_then(|s| s.header.as_ref()) {
            let _ = light::header_hash(header);
        }
        for vals in [h.validator_set.as_ref(), h.trusted_validators.as_ref()] {
            if let Ok(vals) = light::ValidatorSet::from_proto(vals) {
                let _ = vals.hash();
            }
        }
        verify_update(&cs, &cons, h, now);
    }
}

/// `verifyHeader` after its store reads: the trusted height is below the
/// header's height, as the handler requires.
fn verify_update(cs: &tmpb::ClientState, cons: &tmpb::ConsensusState, h: &tmpb::Header, now: i128) {
    let Some(sh) = h.signed_header.as_ref() else {
        return;
    };
    let Some(height) = sh.header.as_ref().map(|header| header.height) else {
        return;
    };
    let trusted_height = h.trusted_height.unwrap_or_default().revision_height;
    let Ok(trusted_height) = i64::try_from(trusted_height) else {
        return;
    };
    if trusted_height >= height {
        return;
    }
    let (Ok(trusted_vals), Ok(vals)) = (
        light::ValidatorSet::from_proto(h.trusted_validators.as_ref()),
        light::ValidatorSet::from_proto(h.validator_set.as_ref()),
    ) else {
        return;
    };
    let trusted = light::Trusted {
        chain_id: cs.chain_id.clone(),
        height: trusted_height,
        time: light::ts_nanos(cons.timestamp.as_ref()),
        next_validators_hash: cons.next_validators_hash.clone(),
    };
    let level = cs.trust_level.unwrap_or_default();
    let seconds = |d: Option<&protobuf_wkt::Duration>| {
        d.map_or(0, |d| {
            i128::from(d.seconds) * 1_000_000_000 + i128::from(d.nanos)
        })
    };
    let params = light::Params {
        trusting_period: seconds(cs.trusting_period.as_ref()),
        now,
        max_clock_drift: seconds(cs.max_clock_drift.as_ref()),
        trust_numerator: level.numerator,
        trust_denominator: level.denominator,
    };
    let _ = light::validate_trust_level(level.numerator, level.denominator);
    let _ = light::verify(&trusted, &trusted_vals, sh, &vals, &params);
}

fn registry() -> x_icahost::host::Registry {
    x_icahost::host::Registry {
        is_registered: |url| url.starts_with("/cosmos.") || url.starts_with("/ibc."),
        is_msg: |url| url.contains(".Msg"),
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&which, body)) = data.split_first() else {
        return;
    };
    match which % 8 {
        0 => {
            if let Ok(any) = Any::decode(body) {
                let _ = x_ibc::msgs::validate_basic(&any);
            }
        }
        1 => client_case(body),
        2 => {
            if let Ok(any) = Any::decode(body)
                && let Ok(state) = ClientState::from_any(&any)
            {
                let _ = state.validate();
            }
        }
        3 => {
            if let Ok(packet) = x_transfer::relay::PacketData::decode(body) {
                let _ = packet.validate_basic();
            }
        }
        4 => {
            if let Some((_, tx)) = x_icahost::host::packet_data(body) {
                for encoding in ["proto3", "proto3json"] {
                    for v9 in [false, true] {
                        let _ =
                            x_icahost::host::deserialize_cosmos_tx(&tx, encoding, registry(), v9);
                    }
                }
            }
        }
        5 => {
            let text = gostr::from_go_bytes(body);
            let _ = memo::compact(body);
            let _ = memo::unmarshal_next(&text);
            for pfm in [Pfm::Upstream, Pfm::Fork] {
                let _ = memo::classify_as(&text, pfm);
                let _ = memo::on_recv(&text, pfm);
                let _ = memo::retry_next(&text, pfm);
            }
        }
        6 => {
            let _ = x_icahost::host::metadata_from_version(&gostr::from_go_bytes(body));
        }
        _ => {
            let _ = x_ibc::gojson::first_value(body);
            let _ = x_ibc::gojson::decode_string_fields(body, &["denom", "amount"]);
            let _ = x_ibc::gojson::go_json_input(body);
            if let Ok(sorted) = x_ibc::gojson::sort_json(body) {
                // `sorted` is a Go string; its bytes are what Go would re-read.
                let again = x_ibc::gojson::sort_json(&gostr::to_go_bytes(&sorted))
                    .expect("sorted JSON is valid JSON");
                assert_eq!(again, sorted, "sort_json is not stable");
            }
        }
    }
});
