//! ICS-04 packet and acknowledgement commitments.

use celestia_proto::ibc::core::channel::v1::Packet;

/// `CommitPacket`.
#[must_use]
pub fn commit_packet(p: &Packet) -> Vec<u8> {
    let th = p.timeout_height.unwrap_or_default();
    let mut buf = p.timeout_timestamp.to_be_bytes().to_vec();
    buf.extend_from_slice(&th.revision_number.to_be_bytes());
    buf.extend_from_slice(&th.revision_height.to_be_bytes());
    buf.extend_from_slice(&hash::sha256(&p.data));
    hash::sha256(&buf).to_vec()
}

/// `CommitAcknowledgement`.
#[must_use]
pub fn commit_acknowledgement(data: &[u8]) -> Vec<u8> {
    hash::sha256(data).to_vec()
}
