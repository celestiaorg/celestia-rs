//! Check the exact keys and values shared across SDK applications.

use celestia_proto::ibc::{
    applications::transfer::v1::DenomTrace,
    core::{channel::v1::Packet, client::v1::Height},
};
use ibc_types::{height, host, packet, tendermint, transfer};

#[test]
fn returning_voucher_matches_the_packet_on_osmosis() {
    // osmosis-1, height 79255111. Compare the bytes in the send_packet
    // event to the commitment in the IBC store at that height.
    let trace = DenomTrace {
        path: "transfer/channel-0".to_owned(),
        base_denom: "uatom".to_owned(),
    };
    assert_eq!(
        transfer::full_denom_path(&trace),
        "transfer/channel-0/uatom"
    );
    assert_eq!(
        transfer::ibc_denom(&trace),
        "ibc/27394FB092D2ECCD56123C74F36E4C1F926001CEADA9CA97EA622B25F41E5EB2"
    );
    let packet = Packet {
        sequence: 4_667_860,
        source_port: transfer::PORT_ID.to_owned(),
        source_channel: "channel-0".to_owned(),
        destination_port: transfer::PORT_ID.to_owned(),
        destination_channel: "channel-141".to_owned(),
        data: concat!(
            r#"{"denom":"transfer/channel-0/uatom","amount":"4299408","#,
            r#""sender":"osmo1m8wg4vxkefhs374qxmmqpyusgz289wmulex5qdwpfx7jnrxzer5s9cv83q","#,
            r#""receiver":"cosmos1m50uqddrhnkjv2gna5h6yxwhns8churry0udkf"}"#,
        )
        .as_bytes()
        .to_vec(),
        timeout_height: Some(Height::default()),
        timeout_timestamp: 1_798_466_495_198_840_600,
    };
    assert_eq!(
        host::packet_commitment_key(&packet.source_port, &packet.source_channel, packet.sequence),
        b"commitments/ports/transfer/channels/channel-0/sequences/4667860"
    );
    assert_eq!(
        hex::encode(packet::commit_packet(&packet)),
        "a818af6a4f667e9243f1f7d838a5fdd4ea497b4a57287bcd9a4ecc580161bff0"
    );
}

#[test]
fn timeout_compares_revisions_before_heights() {
    // A higher revision wins even when its height is smaller. Zero disables a timeout.
    let height = Height {
        revision_number: 4,
        revision_height: 10,
    };
    let previous = Height {
        revision_number: 3,
        revision_height: u64::MAX,
    };
    assert!(!height::timeout_elapsed(&height, 50, &previous, 49));
    assert!(height::timeout_elapsed(&height, 50, &previous, 50));
    assert!(height::timeout_elapsed(&height, 0, &height, 0));
    assert!(!height::timeout_elapsed(
        &Height::default(),
        0,
        &height,
        u64::MAX
    ));
    assert_eq!(
        host::full_consensus_state_key("07-tendermint-1", &height),
        b"clients/07-tendermint-1/consensusStates/4-10"
    );
}

#[test]
fn tendermint_index_points_to_the_relative_consensus_key() {
    // The index stores a relative key while queries use the full client path.
    let client = "07-tendermint-1";
    let height = Height {
        revision_number: 4,
        revision_height: 10,
    };
    let suffix = tendermint::consensus_state_key(&height);
    assert_eq!(suffix, b"consensusStates/4-10");
    assert_eq!(
        tendermint::client_key(client, &suffix),
        host::full_consensus_state_key(client, &height)
    );
    assert_eq!(
        tendermint::processed_time_key(&height),
        b"consensusStates/4-10/processedTime"
    );
    assert_eq!(
        tendermint::processed_height_key(&height),
        b"consensusStates/4-10/processedHeight"
    );
    assert_eq!(
        tendermint::iteration_key(&height),
        [
            b"iterateConsensusStates".as_slice(),
            &4_u64.to_be_bytes(),
            &10_u64.to_be_bytes()
        ]
        .concat()
    );
}
