//! ICS-24 keys for the IBC store. Callers validate identifiers separately.

use celestia_proto::ibc::core::client::v1::Height;

/// `KeyClientStorePrefix`.
pub const KEY_CLIENT_STORE_PREFIX: &str = "clients";
/// `KeyClientState`.
pub const KEY_CLIENT_STATE: &str = "clientState";
/// `KeyConsensusStatePrefix`.
pub const KEY_CONSENSUS_STATE_PREFIX: &str = "consensusStates";
/// `KeyConnectionPrefix`.
pub const KEY_CONNECTION_PREFIX: &str = "connections";
/// `KeyChannelEndPrefix`.
pub const KEY_CHANNEL_END_PREFIX: &str = "channelEnds";
/// `KeyChannelPrefix`.
pub const KEY_CHANNEL_PREFIX: &str = "channels";
/// `KeyPortPrefix`.
pub const KEY_PORT_PREFIX: &str = "ports";
/// `KeySequencePrefix`.
pub const KEY_SEQUENCE_PREFIX: &str = "sequences";
/// `KeyNextSeqSendPrefix`.
pub const KEY_NEXT_SEQ_SEND_PREFIX: &str = "nextSequenceSend";
/// `KeyNextSeqRecvPrefix`.
pub const KEY_NEXT_SEQ_RECV_PREFIX: &str = "nextSequenceRecv";
/// `KeyNextSeqAckPrefix`.
pub const KEY_NEXT_SEQ_ACK_PREFIX: &str = "nextSequenceAck";
/// `KeyPacketCommitmentPrefix`.
pub const KEY_PACKET_COMMITMENT_PREFIX: &str = "commitments";
/// `KeyPacketAckPrefix`.
pub const KEY_PACKET_ACK_PREFIX: &str = "acks";
/// `KeyPacketReceiptPrefix`.
pub const KEY_PACKET_RECEIPT_PREFIX: &str = "receipts";

/// `Height.String()`: `<revision_number>-<revision_height>`.
#[must_use]
pub fn height_string(h: &Height) -> String {
    format!("{}-{}", h.revision_number, h.revision_height)
}

/// Prefix of a client's isolated store: `clients/<client_id>/`.
#[must_use]
pub fn client_store_prefix(client_id: &str) -> String {
    format!("{KEY_CLIENT_STORE_PREFIX}/{client_id}/")
}

/// `FullClientStateKey`: `clients/<client_id>/clientState`.
#[must_use]
pub fn full_client_state_key(client_id: &str) -> Vec<u8> {
    format!("{KEY_CLIENT_STORE_PREFIX}/{client_id}/{KEY_CLIENT_STATE}").into_bytes()
}

/// `FullConsensusStateKey`: `clients/<client_id>/consensusStates/<height>`.
#[must_use]
pub fn full_consensus_state_key(client_id: &str, height: &Height) -> Vec<u8> {
    format!(
        "{KEY_CLIENT_STORE_PREFIX}/{client_id}/{KEY_CONSENSUS_STATE_PREFIX}/{}",
        height_string(height)
    )
    .into_bytes()
}

/// `ClientConnectionsKey`: `clients/<client_id>/connections`.
#[must_use]
pub fn client_connections_key(client_id: &str) -> Vec<u8> {
    format!("{KEY_CLIENT_STORE_PREFIX}/{client_id}/{KEY_CONNECTION_PREFIX}").into_bytes()
}

/// `ConnectionKey`: `connections/<connection_id>`.
#[must_use]
pub fn connection_key(connection_id: &str) -> Vec<u8> {
    format!("{KEY_CONNECTION_PREFIX}/{connection_id}").into_bytes()
}

/// `PortPath`: `ports/<port_id>`.
#[must_use]
pub fn port_path(port_id: &str) -> String {
    format!("{KEY_PORT_PREFIX}/{port_id}")
}

fn channel_path(port_id: &str, channel_id: &str) -> String {
    format!("{KEY_PORT_PREFIX}/{port_id}/{KEY_CHANNEL_PREFIX}/{channel_id}")
}

/// `ChannelKey`: `channelEnds/ports/<port>/channels/<channel>`.
#[must_use]
pub fn channel_key(port_id: &str, channel_id: &str) -> Vec<u8> {
    format!(
        "{KEY_CHANNEL_END_PREFIX}/{}",
        channel_path(port_id, channel_id)
    )
    .into_bytes()
}

/// `ChannelCapabilityPath`: `capabilities/ports/<port>/channels/<channel>`.
#[must_use]
pub fn channel_capability_path(port_id: &str, channel_id: &str) -> String {
    format!("capabilities/{}", channel_path(port_id, channel_id))
}

/// `NextSequenceSendKey`.
#[must_use]
pub fn next_sequence_send_key(port_id: &str, channel_id: &str) -> Vec<u8> {
    format!(
        "{KEY_NEXT_SEQ_SEND_PREFIX}/{}",
        channel_path(port_id, channel_id)
    )
    .into_bytes()
}

/// `NextSequenceRecvKey`.
#[must_use]
pub fn next_sequence_recv_key(port_id: &str, channel_id: &str) -> Vec<u8> {
    format!(
        "{KEY_NEXT_SEQ_RECV_PREFIX}/{}",
        channel_path(port_id, channel_id)
    )
    .into_bytes()
}

/// `NextSequenceAckKey`.
#[must_use]
pub fn next_sequence_ack_key(port_id: &str, channel_id: &str) -> Vec<u8> {
    format!(
        "{KEY_NEXT_SEQ_ACK_PREFIX}/{}",
        channel_path(port_id, channel_id)
    )
    .into_bytes()
}

/// `PacketCommitmentKey`: `commitments/ports/<p>/channels/<c>/sequences/<n>`.
#[must_use]
pub fn packet_commitment_key(port_id: &str, channel_id: &str, sequence: u64) -> Vec<u8> {
    format!(
        "{KEY_PACKET_COMMITMENT_PREFIX}/{}/{KEY_SEQUENCE_PREFIX}/{sequence}",
        channel_path(port_id, channel_id)
    )
    .into_bytes()
}

/// `PacketAcknowledgementKey`: `acks/ports/<p>/channels/<c>/sequences/<n>`.
#[must_use]
pub fn packet_acknowledgement_key(port_id: &str, channel_id: &str, sequence: u64) -> Vec<u8> {
    format!(
        "{KEY_PACKET_ACK_PREFIX}/{}/{KEY_SEQUENCE_PREFIX}/{sequence}",
        channel_path(port_id, channel_id)
    )
    .into_bytes()
}

/// `PacketReceiptKey`: `receipts/ports/<p>/channels/<c>/sequences/<n>`.
#[must_use]
pub fn packet_receipt_key(port_id: &str, channel_id: &str, sequence: u64) -> Vec<u8> {
    format!(
        "{KEY_PACKET_RECEIPT_PREFIX}/{}/{KEY_SEQUENCE_PREFIX}/{sequence}",
        channel_path(port_id, channel_id)
    )
    .into_bytes()
}
